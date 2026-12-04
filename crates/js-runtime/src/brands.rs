use std::{
    any::Any,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use v8::{BigInt, Global, Int32, Local, Object, ObjectTemplate, PinScope, Value, Weak};

use crate::panic_boundary::catch_and_absorb;

use crate::v8_helpers::{
    JsResult, PendingException, throw_error, throw_range_error, throw_type_error,
};

/// Native object families with independent identity and type checks.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Brand {
    Url = 1,
    TextDecoder = 2,
    NativeNode = 3,
    CanvasLease = 4,
    SystemDir = 5,
    FileHandle = 6,
}

struct BrandEntry {
    brand: Brand,
    value: Rc<dyn Any>,
    object: Weak<Object>,
}

const SWEEP_BUDGET: usize = 256;

pub(crate) struct BrandRegistry {
    template: Option<Global<ObjectTemplate>>,
    slots: Vec<Option<BrandEntry>>,
    free: Vec<u32>,
    allocations: usize,
    gc_epoch: Arc<AtomicU64>,
    last_gc_epoch: u64,
    // An unfinished pass over the slot indices, including vacant slots.
    sweep_cursor: Option<usize>,
}

impl BrandRegistry {
    pub(crate) fn install(isolate: &mut v8::Isolate, gc_epoch: Arc<AtomicU64>) {
        isolate.set_slot(Self {
            template: None,
            slots: Vec::new(),
            free: Vec::new(),
            allocations: 0,
            gc_epoch,
            last_gc_epoch: 0,
            sweep_cursor: None,
        });
    }

    pub(crate) fn uninstall(isolate: &mut v8::Isolate) {
        if let Some(registry) = isolate.remove_slot::<Self>() {
            for entry in registry.slots.into_iter().flatten() {
                catch_and_absorb(|| drop(entry));
            }
        }
    }

    pub(crate) fn sweep(s: &mut PinScope<'_, '_>) {
        let mut removed = Vec::new();
        if let Some(registry) = s.get_slot_mut::<Self>() {
            let mut cursor = if let Some(cursor) = registry.sweep_cursor {
                cursor
            } else {
                let epoch = registry.gc_epoch.load(Ordering::Relaxed);
                if registry.last_gc_epoch == epoch {
                    return;
                }
                // A GC during this pass must trigger another pass over visited slots.
                registry.last_gc_epoch = epoch;
                0
            };
            let end = cursor
                .saturating_add(SWEEP_BUDGET)
                .min(registry.slots.len());
            while cursor < end {
                if registry.slots[cursor]
                    .as_ref()
                    .is_some_and(|entry| entry.object.is_empty())
                {
                    removed.push(registry.free_slot(cursor as u32));
                }
                cursor += 1;
            }
            registry.sweep_cursor = (cursor < registry.slots.len()).then_some(cursor);
        }
        for entry in removed {
            catch_and_absorb(|| drop(entry));
        }
    }

    fn free_slot(&mut self, index: u32) -> BrandEntry {
        let entry = self.slots[index as usize]
            .take()
            .expect("occupied brand slot");
        self.free.push(index);
        entry
    }
}

/// Attach a native record to a new wrapper without exposing its ID in JS.
pub fn new_branded<'s, T: 'static>(
    s: &mut PinScope<'s, '_>,
    brand: Brand,
    value: T,
) -> JsResult<Local<'s, Object>> {
    let Some(registry) = s.get_slot_mut::<BrandRegistry>() else {
        return Err(throw_error(s, "native brand registry is unavailable"));
    };
    registry.allocations = registry.allocations.wrapping_add(1);
    if registry.allocations.is_multiple_of(SWEEP_BUDGET) {
        BrandRegistry::sweep(s);
    }
    let registry = s
        .get_slot::<BrandRegistry>()
        .expect("brand registry installed");
    let template = if let Some(template) = &registry.template {
        Local::new(s, template)
    } else {
        let template = ObjectTemplate::new(s);
        if !template.set_internal_field_count(2) {
            return Err(throw_error(s, "could not configure native object template"));
        }
        let global = Global::new(s, template);
        s.get_slot_mut::<BrandRegistry>()
            .expect("brand registry installed")
            .template = Some(global);
        template
    };
    let object = template.new_instance(s).ok_or(PendingException)?;
    let registry = s
        .get_slot::<BrandRegistry>()
        .expect("brand registry installed");
    let reused = registry.free.last().copied();
    let index = match reused.or_else(|| u32::try_from(registry.slots.len()).ok()) {
        Some(index) => index,
        None => return Err(throw_range_error(s, "native brand IDs exhausted")),
    };
    let tag = v8::Integer::new(s, brand as i32);
    let value_id = slot_value(s, index);
    if !object.set_internal_field(0, tag.into()) || !object.set_internal_field(1, value_id.into()) {
        return Err(throw_error(s, "could not initialize native object fields"));
    }
    let weak = Weak::new(s, object);
    let registry = s
        .get_slot_mut::<BrandRegistry>()
        .expect("brand registry installed");
    let entry = Some(BrandEntry {
        brand,
        value: Rc::new(value),
        object: weak,
    });
    if reused.is_some() {
        registry.free.pop();
        registry.slots[index as usize] = entry;
    } else {
        registry.slots.push(entry);
    }
    Ok(object)
}

/// Verify the wrapper, its exact identity, and its Rust payload type.
pub fn read_brand<T: 'static>(
    s: &mut PinScope<'_, '_>,
    value: Local<'_, Value>,
    brand: Brand,
) -> JsResult<Rc<T>> {
    try_read_brand(s, value, brand)
        .ok_or_else(|| throw_type_error(s, "invalid native object receiver"))
}

/// Decode an owned payload without throwing for a mismatched wrapper.
pub fn try_read_brand<T: 'static>(
    s: &PinScope<'_, '_>,
    value: Local<'_, Value>,
    brand: Brand,
) -> Option<Rc<T>> {
    Local::<Object>::try_from(value)
        .ok()
        .and_then(|object| registered_slot(s, object, brand))
        .and_then(|(_, entry)| Rc::clone(&entry.value).downcast().ok())
}

/// Borrow a verified wrapper's payload without taking an `Rc` reference.
///
/// Returns a pending TypeError for an invalid receiver, brand, or payload type.
pub fn read_brand_with<T: 'static, R>(
    s: &mut PinScope<'_, '_>,
    value: Local<'_, Value>,
    brand: Brand,
    f: impl FnOnce(&T) -> R,
) -> JsResult<R> {
    try_read_brand_with(s, value, brand, f)?
        .ok_or_else(|| throw_type_error(s, "invalid native object receiver"))
}

/// Borrow a verified payload, or return `Ok(None)` without throwing on a mismatch.
pub fn try_read_brand_with<T: 'static, R>(
    s: &mut PinScope<'_, '_>,
    value: Local<'_, Value>,
    brand: Brand,
    f: impl FnOnce(&T) -> R,
) -> JsResult<Option<R>> {
    Ok(Local::<Object>::try_from(value)
        .ok()
        .and_then(|object| registered_slot(s, object, brand))
        .and_then(|(_, entry)| entry.value.downcast_ref::<T>())
        .map(f))
}

/// Invalidate an exact branded wrapper and release the registry's payload reference.
///
/// Returns `false` for an unregistered, already released, or mismatched wrapper.
pub fn release_brand(s: &mut PinScope<'_, '_>, object: Local<'_, Object>, brand: Brand) -> bool {
    let Some((index, _)) = registered_slot(s, object, brand) else {
        return false;
    };
    let entry = s
        .get_slot_mut::<BrandRegistry>()
        .expect("brand registry installed")
        .free_slot(index);
    catch_and_absorb(|| drop(entry));
    true
}

fn slot_value<'s>(s: &PinScope<'s, '_>, index: u32) -> Local<'s, Value> {
    if let Ok(index) = i32::try_from(index) {
        v8::Integer::new(s, index).into()
    } else {
        BigInt::new_from_u64(s, u64::from(index)).into()
    }
}

fn slot_index(value: Local<'_, Value>) -> Option<u32> {
    if let Ok(index) = Local::<Int32>::try_from(value) {
        u32::try_from(index.value()).ok()
    } else {
        let (index, lossless) = Local::<BigInt>::try_from(value).ok()?.u64_value();
        u32::try_from(index)
            .ok()
            .filter(|&index| lossless && index > i32::MAX as u32)
    }
}

fn registered_slot<'a>(
    s: &'a PinScope<'_, '_>,
    object: Local<'_, Object>,
    brand: Brand,
) -> Option<(u32, &'a BrandEntry)> {
    if object.internal_field_count() < 2 {
        return None;
    }
    let tag = Local::<Value>::try_from(object.get_internal_field(s, 0)?).ok()?;
    if Local::<Int32>::try_from(tag).ok()?.value() != brand as i32 {
        return None;
    }
    let id = Local::<Value>::try_from(object.get_internal_field(s, 1)?).ok()?;
    let index = slot_index(id)?;
    let entry = s
        .get_slot::<BrandRegistry>()?
        .slots
        .get(index as usize)?
        .as_ref()?;
    (entry.brand == brand && entry.object.to_local(s) == Some(object)).then_some((index, entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JsRuntime, RuntimeLimits};

    #[test]
    fn brands_compare_exact_wrapper_identity() {
        let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
        runtime
            .with_context(|s| {
                for (index, brand) in [
                    Brand::Url,
                    Brand::TextDecoder,
                    Brand::NativeNode,
                    Brand::CanvasLease,
                    Brand::SystemDir,
                    Brand::FileHandle,
                ]
                .into_iter()
                .enumerate()
                {
                    let value = new_branded(s, brand, index)?;
                    assert_eq!(*read_brand::<usize>(s, value.into(), brand)?, index);
                    let id =
                        Local::<Value>::try_from(value.get_internal_field(s, 1).unwrap()).unwrap();
                    assert_eq!(Local::<Int32>::try_from(id).unwrap().value(), index as i32);
                    let template = ObjectTemplate::new(s);
                    assert!(template.set_internal_field_count(2));
                    let forged = template.new_instance(s).unwrap();
                    for slot in 0..2 {
                        let field = value.get_internal_field(s, slot).unwrap();
                        assert!(forged.set_internal_field(slot, field));
                    }
                    assert_eq!(
                        try_read_brand_with(s, forged.into(), brand, |n: &usize| *n)?,
                        None
                    );
                    assert!(!release_brand(s, forged, brand));
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn brand_slot_encoding_preserves_unsigned_indices() {
        let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
        runtime
            .with_context(|s| {
                for index in [0, i32::MAX as u32, i32::MAX as u32 + 1, u32::MAX] {
                    assert_eq!(slot_index(slot_value(s, index)), Some(index));
                }
                assert_eq!(slot_index(v8::Integer::new(s, -1).into()), None);
                assert_eq!(slot_index(BigInt::new_from_i64(s, -1).into()), None);
                assert_eq!(
                    slot_index(BigInt::new_from_u64(s, u64::from(u32::MAX) + 1).into()),
                    None
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn release_drops_the_payload_and_reused_slots_do_not_revive_old_wrappers() {
        let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
        runtime
            .with_context(|s| {
                let payload = Rc::new(String::from("native Node"));
                let brand = Brand::NativeNode;
                let old = new_branded(s, brand, Rc::clone(&payload))?;
                let owned = read_brand::<Rc<String>>(s, old.into(), brand)?;
                let length = read_brand_with(s, old.into(), brand, |value: &Rc<String>| {
                    assert_eq!(Rc::strong_count(&owned), 2, "borrow cloned the registry Rc");
                    value.len()
                })?;
                assert_eq!(length, 11);
                assert_eq!(
                    try_read_brand_with(s, old.into(), brand, |n: &u32| *n)?,
                    None
                );
                drop(owned);
                assert!(!release_brand(s, old, Brand::CanvasLease));
                assert!(release_brand(s, old, brand));
                assert_eq!(
                    Rc::strong_count(&payload),
                    1,
                    "registry held a released payload"
                );
                let replacement = new_branded(s, brand, 42u32)?;
                assert_eq!(
                    Local::<Value>::try_from(old.get_internal_field(s, 1).unwrap()).unwrap(),
                    Local::<Value>::try_from(replacement.get_internal_field(s, 1).unwrap())
                        .unwrap()
                );
                assert_eq!(
                    try_read_brand_with(s, old.into(), brand, |n: &u32| *n)?,
                    None
                );
                assert!(!release_brand(s, old, brand));
                assert_eq!(
                    read_brand_with(s, replacement.into(), brand, |n: &u32| *n)?,
                    42
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn checkpoint_reclaims_brands_in_bounded_passes_only_after_gc() {
        let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let dead = Rc::new(());
        let live = Rc::new(());
        let early = Rc::new(());
        runtime
            .with_context(|s| {
                let retained = v8::Array::new(s, 301);
                for i in 0..900 {
                    let keep = (300..600).contains(&i);
                    let payload = if i == 0 {
                        &early
                    } else if keep {
                        &live
                    } else {
                        &dead
                    };
                    let object = new_branded(s, Brand::NativeNode, Rc::clone(payload))?;
                    if i == 0 {
                        assert_eq!(retained.set_index(s, 300, object.into()), Some(true));
                    } else if keep {
                        assert_eq!(retained.set_index(s, i - 300, object.into()), Some(true));
                    }
                }
                let global = s.get_current_context().global(s);
                crate::v8_helpers::set_prop(s, global, "retained", retained.into())
            })
            .unwrap();
        let mut epoch = runtime
            .with_context(|s| {
                let epoch = Arc::clone(&s.get_slot::<BrandRegistry>().unwrap().gc_epoch);
                let before = epoch.load(Ordering::Relaxed);
                s.low_memory_notification();
                let after = epoch.load(Ordering::Relaxed);
                assert!(after > before, "V8 GC did not advance the epoch");
                Ok(after)
            })
            .unwrap();
        let mut remaining = 599;
        assert_eq!(Rc::strong_count(&dead), remaining + 1);
        for pass in 0..10 {
            let report = runtime.pump_jobs();
            assert!(report.ran_checkpoint && report.diagnostics.is_empty());
            let after = Rc::strong_count(&dead) - 1;
            assert!((after..=after + SWEEP_BUDGET).contains(&remaining));
            if pass == 0 {
                assert_eq!(after, remaining - (SWEEP_BUDGET - 1));
                runtime
                    .evaluate_script("retained[300] = null; 'released'")
                    .unwrap();
                epoch = runtime
                    .with_context(|s| {
                        s.low_memory_notification();
                        let after = s
                            .get_slot::<BrandRegistry>()
                            .unwrap()
                            .gc_epoch
                            .load(Ordering::Relaxed);
                        assert!(after > epoch, "V8 GC did not advance the epoch");
                        Ok(after)
                    })
                    .unwrap();
            }
            remaining = after;
            assert_eq!(Rc::strong_count(&early), if pass < 4 { 2 } else { 1 });
            runtime
                .with_context(|s| {
                    let registry = s.get_slot::<BrandRegistry>().unwrap();
                    assert_eq!(registry.gc_epoch.load(Ordering::Relaxed), epoch);
                    if pass >= 3 {
                        assert_eq!(remaining, 0);
                        if pass >= 7 {
                            assert_eq!(registry.sweep_cursor, None, "restarted a pass without GC");
                        }
                    }
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(Rc::strong_count(&live), 301);
    }
}
