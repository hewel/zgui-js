use std::{
    any::Any,
    collections::HashMap,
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
    next: u64,
    templates: HashMap<Brand, Global<ObjectTemplate>>,
    entries: HashMap<u64, BrandEntry>,
    keys: Vec<u64>,
    gc_epoch: Arc<AtomicU64>,
    last_gc_epoch: u64,
    // Some(0) is an unfinished pass if every inspected entry was removed.
    sweep_cursor: Option<usize>,
}

impl BrandRegistry {
    pub(crate) fn install(isolate: &mut v8::Isolate, gc_epoch: Arc<AtomicU64>) {
        isolate.set_slot(Self {
            next: 0,
            templates: HashMap::new(),
            entries: HashMap::new(),
            keys: Vec::new(),
            gc_epoch,
            last_gc_epoch: 0,
            sweep_cursor: None,
        });
    }

    pub(crate) fn uninstall(isolate: &mut v8::Isolate) {
        if let Some(registry) = isolate.remove_slot::<Self>() {
            for entry in registry.entries.into_values() {
                catch_and_absorb(|| drop(entry));
            }
            drop(registry.templates);
        }
    }

    pub(crate) fn sweep(s: &mut PinScope<'_, '_>) {
        let mut removed = Vec::new();
        if let Some(registry) = s.get_slot_mut::<Self>() {
            let epoch = registry.gc_epoch.load(Ordering::Relaxed);
            // A newer GC can clear weak handles in the portion already visited.
            let mut cursor = if registry.last_gc_epoch != epoch {
                registry.last_gc_epoch = epoch;
                0
            } else if let Some(cursor) = registry.sweep_cursor {
                cursor
            } else {
                return;
            };
            for _ in 0..SWEEP_BUDGET {
                let Some(&id) = registry.keys.get(cursor) else {
                    break;
                };
                if registry.entries[&id].object.is_empty() {
                    registry.keys.swap_remove(cursor);
                    removed.push(registry.entries.remove(&id).expect("brand key is indexed"));
                } else {
                    cursor += 1;
                }
            }
            registry.sweep_cursor = (cursor < registry.keys.len()).then_some(cursor);
        }
        for entry in removed {
            catch_and_absorb(|| drop(entry));
        }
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
    let Some(next) = registry.next.checked_add(1) else {
        return Err(throw_range_error(s, "native brand IDs exhausted"));
    };
    let id = std::mem::replace(&mut registry.next, next);
    if id.is_multiple_of(SWEEP_BUDGET as u64) {
        BrandRegistry::sweep(s);
    }
    let registry = s
        .get_slot::<BrandRegistry>()
        .expect("brand registry installed");
    let template = if let Some(template) = registry.templates.get(&brand) {
        Local::new(s, template)
    } else {
        let template = ObjectTemplate::new(s);
        if !template.set_internal_field_count(2) {
            return Err(throw_error(s, "could not configure native object template"));
        }
        let global = Global::new(s, template);
        s.get_slot_mut::<BrandRegistry>()
            .expect("brand registry installed")
            .templates
            .insert(brand, global);
        template
    };
    let object = template.new_instance(s).ok_or(PendingException)?;
    let tag = v8::Integer::new(s, brand as i32);
    let value_id = BigInt::new_from_u64(s, id);
    if !object.set_internal_field(0, tag.into()) || !object.set_internal_field(1, value_id.into()) {
        return Err(throw_error(s, "could not initialize native object fields"));
    }
    let weak = Weak::new(s, object);
    let registry = s
        .get_slot_mut::<BrandRegistry>()
        .expect("brand registry installed");
    registry.entries.insert(
        id,
        BrandEntry {
            brand,
            value: Rc::new(value),
            object: weak,
        },
    );
    registry.keys.push(id);
    Ok(object)
}

/// Verify the wrapper, its exact identity, and its Rust payload type.
pub fn read_brand<T: 'static>(
    s: &mut PinScope<'_, '_>,
    value: Local<'_, Value>,
    brand: Brand,
) -> JsResult<Rc<T>> {
    find_brand(s, value, brand).ok_or_else(|| throw_type_error(s, "invalid native object receiver"))
}

fn find_brand<T: 'static>(
    s: &PinScope<'_, '_>,
    value: Local<'_, Value>,
    brand: Brand,
) -> Option<Rc<T>> {
    let object = Local::<Object>::try_from(value).ok()?;
    if object.internal_field_count() < 2 {
        return None;
    }
    let tag = Local::<Value>::try_from(object.get_internal_field(s, 0)?).ok()?;
    if Local::<Int32>::try_from(tag).ok()?.value() != brand as i32 {
        return None;
    }
    let id = Local::<Value>::try_from(object.get_internal_field(s, 1)?).ok()?;
    let (id, lossless) = Local::<BigInt>::try_from(id).ok()?.u64_value();
    if !lossless {
        return None;
    }
    let entry = s.get_slot::<BrandRegistry>()?.entries.get(&id)?;
    if entry.brand != brand
        || !entry
            .object
            .to_local(s)
            .is_some_and(|registered| registered == object)
    {
        return None;
    }
    Rc::clone(&entry.value).downcast().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JsRuntime, RuntimeLimits};

    #[test]
    fn brands_compare_exact_wrapper_identity_and_lossless_u64_ids() {
        let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
        runtime
            .with_context(|s| {
                let start = (1u64 << 60) + 7;
                s.get_slot_mut::<BrandRegistry>().unwrap().next = start;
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
                    assert_eq!(
                        Local::<BigInt>::try_from(id).unwrap().u64_value(),
                        (start + index as u64, true)
                    );
                    let template = ObjectTemplate::new(s);
                    assert!(template.set_internal_field_count(2));
                    let forged = template.new_instance(s).unwrap();
                    for slot in 0..2 {
                        let field = value.get_internal_field(s, slot).unwrap();
                        assert!(forged.set_internal_field(slot, field));
                    }
                    assert!(find_brand::<usize>(s, forged.into(), brand).is_none());
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn checkpoint_reclaims_brands_in_bounded_passes_only_after_gc() {
        let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let dead = Rc::new(());
        let live = Rc::new(());
        runtime
            .with_context(|s| {
                let retained = v8::Array::new(s, 300);
                for i in 0..900 {
                    let keep = (300..600).contains(&i);
                    let payload = if keep { &live } else { &dead };
                    let object = new_branded(s, Brand::NativeNode, Rc::clone(payload))?;
                    if keep {
                        assert_eq!(retained.set_index(s, i - 300, object.into()), Some(true));
                    }
                }
                let global = s.get_current_context().global(s);
                crate::v8_helpers::set_prop(s, global, "retained", retained.into())
            })
            .unwrap();
        let epoch = runtime
            .with_context(|s| {
                let epoch = Arc::clone(&s.get_slot::<BrandRegistry>().unwrap().gc_epoch);
                let before = epoch.load(Ordering::Relaxed);
                s.low_memory_notification();
                let after = epoch.load(Ordering::Relaxed);
                assert!(after > before, "V8 GC did not advance the epoch");
                Ok(after)
            })
            .unwrap();
        let mut remaining = 600;
        assert_eq!(Rc::strong_count(&dead), remaining + 1);
        for pass in 0..6 {
            let report = runtime.pump_jobs();
            assert!(report.ran_checkpoint && report.diagnostics.is_empty());
            let after = Rc::strong_count(&dead) - 1;
            assert!((after..=after + SWEEP_BUDGET).contains(&remaining));
            if pass == 0 {
                // Swap-removing only dead entries spends the budget without moving the cursor.
                assert_eq!(after, remaining - SWEEP_BUDGET);
            }
            remaining = after;
            runtime
                .with_context(|s| {
                    let registry = s.get_slot::<BrandRegistry>().unwrap();
                    assert_eq!(registry.gc_epoch.load(Ordering::Relaxed), epoch);
                    if pass >= 3 {
                        assert_eq!(remaining, 0);
                        assert_eq!(registry.sweep_cursor, None, "restarted a pass without GC");
                    }
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(Rc::strong_count(&live), 301);
    }
}
