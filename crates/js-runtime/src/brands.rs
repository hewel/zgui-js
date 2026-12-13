use crate::{
    JsResult,
    helpers::{throw_range_error, throw_type_error},
    js::{Local, Object, Scope, Value},
    state::Arena,
};
use ibex_value::Value as Raw;
use ibex_vm::{object, shape};
use std::{any::Any, rc::Rc};

/// Native object families with independent identity and payload type checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Brand {
    Url,
    TextDecoder,
    NativeNode,
    CanvasLease,
    SystemDir,
    FileHandle,
}

pub(crate) const BRAND_KEY: &str = "\0@zgui.brand";
pub(crate) struct BrandEntry {
    brand: Brand,
    value: Rc<dyn Any>,
}

/// Attach a host record without exposing the tag or slot in JavaScript. Ibex
/// internal atoms are distinct from user strings (even identical NUL-prefixed ones).
pub fn new_branded<'s, T: 'static>(
    s: &mut Scope<'s, '_>,
    brand: Brand,
    value: T,
) -> JsResult<Local<'s, Object>> {
    let index = s.state.brands.borrow_mut().next(s.vm);
    let id =
        u32::try_from(index).map_err(|_| throw_range_error(s, "native brand IDs exhausted"))?;
    let object = Object::new(s)?;
    let atom = s.vm.roots.atoms.intern_internal(BRAND_KEY);
    object::put_own_prop_with_attrs(
        s.vm,
        object.ptr(s),
        atom,
        Raw::from_f64(f64::from(id)),
        shape::PROP_FROZEN_HIDDEN,
    )
    .map_err(|_| s.oom())?;
    let weak = s.weak_root(object)?;
    s.state.brands.borrow_mut().insert(
        index,
        weak,
        BrandEntry {
            brand,
            value: Rc::new(value),
        },
    );
    Ok(object)
}

fn verified<'a>(
    s: &Scope<'_, '_>,
    value: Local<'_, Value>,
    brand: Brand,
    entries: &'a Arena<BrandEntry>,
) -> Option<(usize, &'a BrandEntry)> {
    let id = value.internal(s, BRAND_KEY)?.as_f64()? as usize;
    let entry = entries.get(id)?;
    // An invalidated wrapper must not inherit a recycled slot's authority.
    (entry.brand == brand && entries.target(s.vm, id)? == value.raw(s)).then_some((id, entry))
}

pub fn read_brand<T: 'static>(
    s: &mut Scope<'_, '_>,
    value: Local<'_, Value>,
    brand: Brand,
) -> JsResult<Rc<T>> {
    try_read_brand(s, value, brand)
        .ok_or_else(|| throw_type_error(s, "invalid native object receiver"))
}

pub fn try_read_brand<T: 'static>(
    s: &Scope<'_, '_>,
    value: Local<'_, Value>,
    brand: Brand,
) -> Option<Rc<T>> {
    let entries = s.state.brands.borrow();
    let (_, entry) = verified(s, value, brand, &entries)?;
    Rc::clone(&entry.value).downcast().ok()
}

pub fn read_brand_with<T: 'static, R>(
    s: &mut Scope<'_, '_>,
    value: Local<'_, Value>,
    brand: Brand,
    f: impl FnOnce(&T) -> R,
) -> JsResult<R> {
    try_read_brand_with(s, value, brand, f)?
        .ok_or_else(|| throw_type_error(s, "invalid native object receiver"))
}

pub fn try_read_brand_with<T: 'static, R>(
    s: &mut Scope<'_, '_>,
    value: Local<'_, Value>,
    brand: Brand,
    f: impl FnOnce(&T) -> R,
) -> JsResult<Option<R>> {
    let entries = s.state.brands.borrow();
    Ok(verified(s, value, brand, &entries)
        .and_then(|(_, entry)| entry.value.downcast_ref::<T>())
        .map(f))
}

pub fn release_brand(s: &mut Scope<'_, '_>, object: Local<'_, Object>, brand: Brand) -> bool {
    let mut entries = s.state.brands.borrow_mut();
    let Some((index, _)) = verified(s, object.into(), brand, &entries) else {
        return false;
    };
    entries.remove(s.vm, index);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JsRuntime, RuntimeLimits, helpers::set_prop, js::Array, state::SWEEP_BUDGET};

    #[test]
    fn brands_compare_exact_wrapper_identity() {
        let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
        runtime
            .with_context(|s| {
                let global = s.global();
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
                    set_prop(s, global, "handle", value.into())?;
                    for source in [
                        "Object.create(handle)",
                        "new Proxy(handle,{})",
                        "Object.defineProperties({}, Object.getOwnPropertyDescriptors(handle))",
                        "({'\\0@zgui.brand': 0})",
                    ] {
                        let forged = s.eval(source, "brand.js")?;
                        assert_eq!(try_read_brand_with(s, forged, brand, |n: &usize| *n)?, None);
                        assert!(!release_brand(s, forged.try_into().unwrap(), brand));
                    }
                }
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
                s.low_memory_notification();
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
    fn weak_collections_retain_live_entries_across_compaction() {
        let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let result = runtime
            .evaluate_script(
                r#"
            const keys = Array.from({length: 257}, () => ({}));
            const map = new WeakMap(), set = new WeakSet();
            for (let i = 0; i < keys.length; ++i) {
                map.set(keys[i], i);
                set.add(keys[i]);
                if (i % 3 === 0) { map.delete(keys[i]); set.delete(keys[i]); }
            }
            if (!keys.every((k, i) => map.get(k) === (i % 3 ? i : undefined)
                && set.has(k) === (i % 3 !== 0))) throw Error('lost live entry');
            'ok'
        "#,
            )
            .unwrap();
        assert_eq!(result, "ok");
    }
    #[test]
    fn checkpoint_reclaims_brands_in_bounded_passes_only_after_gc() {
        let mut runtime = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let dead = Rc::new(());
        let live = Rc::new(());
        let early = Rc::new(());
        runtime
            .with_context(|s| {
                let retained = Array::new(s, 301)?;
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
                let global = s.global();
                set_prop(s, global, "retained", retained.into())
            })
            .unwrap();
        assert_eq!(Rc::strong_count(&dead), 600);
        runtime
            .with_context(|s| {
                s.low_memory_notification();
                Ok(())
            })
            .unwrap();
        for pass in 0..10 {
            let before = Rc::strong_count(&dead);
            let report = runtime.pump_jobs();
            assert!(report.ran_checkpoint && report.diagnostics.is_empty());
            assert!(before - Rc::strong_count(&dead) <= SWEEP_BUDGET);
            if pass == 0 {
                runtime
                    .evaluate_script("retained[300] = null; 'released'")
                    .unwrap();
            }
            runtime
                .with_context(|s| {
                    if pass == 0 {
                        s.low_memory_notification();
                    }
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(Rc::strong_count(&early), 1);
        assert_eq!(Rc::strong_count(&dead), 1);
        assert_eq!(Rc::strong_count(&live), 301);
    }
}
