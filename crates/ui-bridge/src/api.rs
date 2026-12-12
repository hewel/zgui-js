use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

use js_runtime::v8_helpers::{
    get_prop, set_method, throw_range_error, throw_reference_error, throw_type_error,
};
use js_runtime::{JsResult, PendingException, register_teardown_hook, set_tracked_slot, v8};
use zgui::view::{NodeId, ScrollTarget};
use zgui::vocab::EventKind;

use crate::js::{self, Args, Function, Global, L, Object, Return, S, ToValue, Value, closure, put};
use crate::{
    BlurSubscriptionKind, BridgeError, Handle, NodeRegistry, UiBridge, canvas, css_to_device,
    decode_native_node_handle, dismiss, events, geometry, host_error, overlay_layer,
    parse_scroll_behavior, parse_selection_offset, prop_name_from_id, stylesheet_name,
    try_decode_native_node_handle, valid_host_scale,
};

// An exact JS number holds a 32-bit generation and a 21-bit slot index.
const SLOT_BITS: u32 = 21;
const SLOT_MASK: u32 = (1 << SLOT_BITS) - 1;

struct BridgeSlot {
    generation: u32,
    owner: Option<Weak<UiBridge>>,
}

#[derive(Default)]
struct BridgeTable {
    entries: Vec<BridgeSlot>,
    free: Vec<u32>,
}

impl BridgeTable {
    fn insert(&mut self, owner: Weak<UiBridge>) -> Option<u64> {
        if let Some(index) = self.free.pop() {
            let slot = &mut self.entries[index as usize];
            slot.generation += 1;
            slot.owner = Some(owner);
            return Some((u64::from(slot.generation) << SLOT_BITS) | u64::from(index));
        }
        let index = u32::try_from(self.entries.len())
            .ok()
            .filter(|&i| i <= SLOT_MASK)?;
        self.entries.push(BridgeSlot {
            generation: 0,
            owner: Some(owner),
        });
        Some(u64::from(index))
    }

    fn get(&self, key: u64) -> Option<&Weak<UiBridge>> {
        let slot = self.entries.get((key as u32 & SLOT_MASK) as usize)?;
        if u64::from(slot.generation) != key >> SLOT_BITS {
            return None;
        }
        slot.owner.as_ref()
    }

    fn remove(&mut self, key: u64) {
        let index = key as u32 & SLOT_MASK;
        if let Some(slot) = self.entries.get_mut(index as usize) {
            slot.owner = None;
            // Never wrap: JavaScript can retain functions from any previous generation.
            if slot.generation < u32::MAX {
                self.free.push(index);
            }
        }
    }
}

type Table = Rc<RefCell<BridgeTable>>;

pub(super) struct IsolateBinding {
    key: u64,
    table: Weak<RefCell<BridgeTable>>,
}

impl Drop for IsolateBinding {
    fn drop(&mut self) {
        if let Some(table) = self.table.upgrade() {
            table.borrow_mut().remove(self.key);
        }
    }
}

impl UiBridge {
    pub(super) fn is_bound_to(&self, s: &S<'_, '_>) -> bool {
        self.binding.get().is_some_and(|binding| {
            s.get_slot::<Table>().is_some_and(|table| {
                table
                    .borrow()
                    .get(binding.key)
                    .is_some_and(|bridge| bridge.ptr_eq(&self.self_weak))
            })
        })
    }

    pub(super) fn bind_isolate(&self, s: &mut S<'_, '_>) -> JsResult<u64> {
        if let Some(binding) = self.binding.get() {
            return if self.is_bound_to(s) {
                Ok(binding.key)
            } else {
                Err(throw_reference_error(
                    s,
                    "bridge belongs to another isolate",
                ))
            };
        }
        let table = if let Some(table) = s.get_slot::<Table>() {
            Rc::clone(table)
        } else {
            let table = Table::default();
            set_tracked_slot(s, Rc::clone(&table))?;
            let weak_table = Rc::downgrade(&table);
            register_teardown_hook(s, move || {
                if let Some(table) = weak_table.upgrade() {
                    // Native cleanup can drop bindings. Don't hold the table borrow across it.
                    let state = std::mem::take(&mut *table.borrow_mut());
                    for weak in state.entries.into_iter().filter_map(|slot| slot.owner) {
                        js::catch_cleanup(|| {
                            if let Some(bridge) = weak.upgrade() {
                                bridge.clear_v8_handles();
                            }
                        });
                    }
                }
            })?;
            table
        };
        let key = table
            .borrow_mut()
            .insert(self.self_weak.clone())
            .ok_or_else(|| throw_range_error(s, "native bridge identifiers exhausted"))?;
        self.binding.get_or_init(|| IsolateBinding {
            key,
            table: Rc::downgrade(&table),
        });
        Ok(key)
    }
}

fn lookup_owner(s: &S<'_, '_>, data: Value<'_>) -> Option<Rc<UiBridge>> {
    let key = L::<v8::Number>::try_from(data).ok()?.value() as u64;
    s.get_slot::<Table>()?.borrow().get(key)?.upgrade()
}

fn callback_owner(s: &mut S<'_, '_>, data: Value<'_>) -> JsResult<Rc<UiBridge>> {
    lookup_owner(s, data).ok_or_else(|| throw_reference_error(s, "bridge has been disposed"))
}

fn require_args(s: &mut S<'_, '_>, args: &Args<'_>, expected: i32) -> JsResult<()> {
    let given = args.length();
    if given < expected {
        return Err(throw_type_error(
            s,
            &format!(
                "Error calling function with {given} argument(s) while {expected} where expected"
            ),
        ));
    }
    Ok(())
}

// Each method has its own static trampoline. Only the bridge key travels through V8;
// the body and its return conversion are monomorphized, not CallbackArena entries.
macro_rules! api_methods {
    ($scope:lifetime; $($($mode:ident)? $name:literal => fn $fn:ident($bridge:ident, $s:ident, $args:ident) -> $ret:ty $body:block)+) => {
        impl UiBridge {
            /// Builds the private host API for this mount region without changing globals.
            pub fn api<'s>(self: &Rc<Self>, s: &mut S<'s, '_>) -> JsResult<Object<'s>> {
                let key = self.bind_isolate(s)?;
                let data = v8::Number::new(s, key as f64);
                let api = v8::Object::new(s);
                $(
                    let method = v8::Function::builder($fn).data(data.into()).build(s).ok_or(PendingException)?;
                    set_method(s, api, $name, method)?;
                )+
                Ok(api)
            }
        }
        $(
            fn $fn<$scope>(s: &mut S<$scope, '_>, args: Args<$scope>, mut rv: Return<$scope>) {
                fn run<$scope>(
                    $bridge: api_methods!(@owner_type $($mode)?),
                    $s: &mut S<$scope, '_>,
                    $args: Args<$scope>,
                ) -> JsResult<$ret> $body
                let mut owner = None;
                let panicked = js::callback_boundary(s, |s| {
                    let bridge = api_methods!(@owner_or_return s, args, owner $($mode)?);
                    api_methods!(@record_call bridge $($mode)?);
                    let result = run(bridge, s, args).and_then(|value| value.to_value(s));
                    if let Ok(value) = result { rv.set(value); }
                    drop(owner.take());
                });
                if panicked && let Some(bridge) = owner {
                    bridge.panicked.set(true);
                    js::catch_cleanup(|| drop(bridge));
                }
            }
        )+
    };
    (@owner_type) => { &UiBridge };
    (@owner_type optional) => { Option<&UiBridge> };
    (@owner_or_return $s:ident, $args:ident, $owner:ident) => {{
        let Ok(bridge) = callback_owner($s, $args.data()) else { return };
        &*$owner.insert(bridge)
    }};
    (@owner_or_return $s:ident, $args:ident, $owner:ident optional) => {{
        $owner = lookup_owner($s, $args.data());
        $owner.as_deref()
    }};
    (@record_call $bridge:ident) => {
        $bridge.record_bridge_call();
    };
    (@record_call $bridge:ident optional) => {
        if let Some(bridge) = $bridge {
            bridge.record_bridge_call();
        }
    };
}

api_methods! {
    's;
    "setProperty" => fn set_property(b, s, a) -> () {
        require_args(s, &a, 3)?;
        let node = node(s, a.get(0))?;
        let name = string(s, a.get(1))?;
        b.apply_named_property(s, node, &name, a.get(2))
    }
    "setPropertyId" => fn set_property_id(b, s, a) -> () {
        require_args(s, &a, 3)?;
        let handle = node(s, a.get(0))?;
        let prop_id = uint(s, a.get(1))?;
        let value = a.get(2);
        match prop_id {
            0 | 1 => {
                b.require_turn(s)?;
                let class = js::optional(s, value, v8_string)?;
                b.registry.borrow().native(handle).map_err(|e| host_error(s, e))?;
                let mut properties = b.properties.borrow_mut();
                if let Some(class) = class {
                    with_utf8(s, class, |class| properties.set_class_text(handle.token(), prop_id == 1, Some(class)));
                } else {
                    properties.set_class_text(handle.token(), prop_id == 1, None);
                }
                Ok(())
            }
            39 => {
                b.require_turn(s)?;
                canvas::bind(b, s, handle, value)
            }
            40..=51 => {
                b.require_turn(s)?;
                if !value.is_null_or_undefined() { b.require_creation(s)?; }
                let native = native(b, s, handle)?;
                let event = event_from_prop_id(prop_id).expect("event prop id in 40..=51");
                b.events.borrow_mut().set(s, handle, native, event, value, b.event_dispatcher.clone())
            }
            _ => {
                let name = prop_name_from_id(prop_id).ok_or_else(|| throw_range_error(s, "unsupported native property ID"))?;
                b.apply_named_property(s, handle, name, value)
            }
        }
    }
    "getReducedMotion" => fn get_reduced_motion(b, _s, _a) -> bool { Ok(b.reduced_motion.get()) }
    "subscribeReducedMotion" => fn subscribe_reduced_motion(b, s, a) -> Function<'s> {
        subscribe(b, s, a.get(0), |b| &b.reduced_motion_subscribers, &b.next_reduced_motion_id, "reduced-motion")
    }
    "getBackgroundBlurSupported" => fn get_blur_supported(b, _s, _a) -> bool {
        Ok(b.background_blur_mode.get().is_supported())
    }
    "getBackgroundBlurMode" => fn get_blur_mode(b, _s, _a) -> &'static str {
        Ok(b.background_blur_mode.get().as_str())
    }
    "subscribeBackgroundBlurSupported" => fn subscribe_blur_supported(b, s, a) -> Function<'s> {
        subscribe(b, s, a.get(0), |b| b.blur_subscribers(BlurSubscriptionKind::Supported), &b.next_background_blur_id, "background-blur")
    }
    "subscribeBackgroundBlurMode" => fn subscribe_blur_mode(b, s, a) -> Function<'s> {
        subscribe(b, s, a.get(0), |b| b.blur_subscribers(BlurSubscriptionKind::Mode), &b.next_background_blur_id, "background-blur")
    }
    "getCapsLock" => fn get_caps_lock(b, _s, _a) -> bool { Ok(b.caps_lock.get()) }
    "subscribeCapsLock" => fn subscribe_caps_lock(b, s, a) -> Function<'s> {
        subscribe(b, s, a.get(0), |b| &b.caps_lock_subscribers, &b.next_caps_lock_id, "caps-lock")
    }
    "setEventInvoker" => fn set_event_invoker(b, s, a) -> () {
        require_args(s, &a, 1)?;
        b.require_turn(s)?;
        let invoker = a.get(0);
        let invoker = js::optional(s, invoker, |s, value| {
            Function::try_from(value).map_err(|_| throw_type_error(s, "setEventInvoker requires a Function, null, or undefined"))
        })?;
        *b.event_invoker.borrow_mut() = invoker.map(|func| Global::new(s, func));
        Ok(())
    }
    "createElement" => fn create_element(b, s, a) -> Object<'s> {
        let tag = string(s, a.get(0))?;
        b.require_creation(s)?;
        let handle = b.registry.borrow_mut().create_element(&tag).map_err(|e| host_error(s, e))?;
        b.wrap_fresh(s, handle)
    }
    "createElementId" => fn create_element_id(b, s, a) -> Object<'s> {
        let tag = tag_id(s, a.get(0))?;
        b.require_creation(s)?;
        let handle = b.registry.borrow_mut().create_element_by_id(tag).map_err(|e| host_error(s, e))?;
        b.wrap_fresh(s, handle)
    }
    "createElementWithProps" => fn create_element_with_props(b, s, a) -> Object<'s> {
        let tag = tag_id(s, a.get(0))?;
        let props = object(s, a.get(1))?;
        b.require_creation(s)?;
        let (dom, handle, native) = {
            let mut registry = b.registry.borrow_mut();
            let handle = registry.create_element_by_id(tag).map_err(|e| host_error(s, e))?;
            (registry.dom_handle(), handle, registry.native(handle).map_err(|e| host_error(s, e))?)
        };
        b.finish_constructed_element(s, handle, &dom, native, Some(props))
    }
    "createElementWithText" => fn create_element_with_text(b, s, a) -> Object<'s> {
        let tag = tag_id(s, a.get(0))?;
        let props = js::optional(s, a.get(1), object)?;
        let text = string(s, a.get(2))?;
        b.require_creation(s)?;
        let (dom, handle, native) = {
            let mut registry = b.registry.borrow_mut();
            let (handle, native) = registry.create_element_with_text_by_id(tag, &text).map_err(|e| host_error(s, e))?;
            (registry.dom_handle(), handle, native)
        };
        b.finish_constructed_element(s, handle, &dom, native, props)
    }
    "compileTemplate" => fn compile_template(b, s, a) -> u32 {
        let spec = object(s, a.get(0))?;
        b.compile_template(s, spec)
    }
    "instantiateTemplate" => fn instantiate_template(b, s, a) -> Value<'s> {
        let id = uint(s, a.get(0))?;
        b.instantiate_template(s, id)
    }
    "instantiateTemplateSlots" => fn instantiate_template_slots(b, s, a) -> Value<'s> {
        require_args(s, &a, 2)?;
        let id = uint(s, a.get(0))?;
        let values = js::optional(s, a.get(1), array)?;
        let retain_slots = a.get(2).boolean_value(s);
        b.instantiate_template_slots(s, id, values, retain_slots)
    }
    "takeTemplateSlots" => fn take_template_slots(b, s, a) -> Value<'s> {
        require_args(s, &a, 1)?;
        let root = node(s, a.get(0))?;
        b.take_template_slots(s, root)
    }
    "createCanvasScene" => fn create_canvas_scene(b, s, _a) -> Object<'s> { canvas::create(b, s) }
    "createPortal" => fn create_portal(b, s, a) -> Object<'s> {
        let layer = string(s, a.get(0))?;
        b.require_creation(s)?;
        let layer = overlay_layer(s, &layer)?;
        let handle = b.registry.borrow_mut().create_portal(layer).map_err(|e| host_error(s, e))?;
        b.wrap_fresh(s, handle)
    }
    "createTextNode" => fn create_text_node(b, s, a) -> Object<'s> {
        let text = string(s, a.get(0))?;
        b.require_creation(s)?;
        let handle = b.registry.borrow_mut().create_text(&text).map_err(|e| host_error(s, e))?;
        b.wrap_fresh(s, handle)
    }
    "replaceText" => fn replace_text(b, s, a) -> () {
        let handle = node(s, a.get(0))?;
        let text = v8_string(s, a.get(1))?;
        b.require_turn(s)?;
        with_utf8(s, text, |text| b.registry.borrow_mut().replace_text(handle, text))
            .map_err(|e| host_error(s, e))
    }
    "isTextNode" => fn is_text_node(b, s, a) -> bool {
        let handle = node(s, a.get(0))?;
        b.registry.borrow().is_text(handle).map_err(|e| host_error(s, e))
    }
    "isProxy" => fn is_proxy(_b, _s, a) -> bool {
        Ok(a.get(0).is_proxy())
    }
    "insertNode" => fn insert_node(b, s, a) -> () {
        require_args(s, &a, 3)?;
        let parent = node(s, a.get(0))?;
        let child = node(s, a.get(1))?;
        let anchor = js::optional(s, a.get(2), node)?;
        b.require_creation(s)?;
        let changed = b.registry.borrow_mut().insert_tracking_attachments(parent, child, anchor).map_err(|e| host_error(s, e))?;
        b.record_topology_mutation();
        if changed { b.sync_geometry_attachment(s)?; }
        Ok(())
    }
    "removeNode" => fn remove_node(b, s, a) -> () {
        let parent = node(s, a.get(0))?;
        let child = node(s, a.get(1))?;
        b.require_turn(s)?;
        let changed = b.registry.borrow_mut().remove_tracking_attachments(parent, child).map_err(|e| host_error(s, e))?;
        b.record_topology_mutation();
        if changed { b.sync_geometry_attachment(s)?; }
        Ok(())
    }
    "installStylesheet" => fn install_stylesheet(b, s, a) -> () {
        let name = string(s, a.get(0))?;
        let css = string(s, a.get(1))?;
        b.require_creation(s)?;
        let target = a.get(2);
        if !target.is_undefined() {
            let handle = try_decode_native_node_handle(s, target)?
                .ok_or_else(|| throw_type_error(s, "invalid native stylesheet target"))?;
            let registry = b.registry.borrow();
            registry.native(handle).map_err(|error| host_error(s, error))?;
            if !registry.attached(handle.token()) { return Err(throw_reference_error(s, "native stylesheet target is detached")); }
        }
        let name = stylesheet_name(s, &b.registry.borrow().stylesheet_prefix(), &name)?;
        {
            let mut stylesheets = b.stylesheets.borrow_mut();
            if let Some((_, installed)) = stylesheets.iter_mut().find(|(candidate, _)| candidate == &name) {
                if installed != &css {
                    installed.clone_from(&css);
                    b.stylesheets_revision.set(b.stylesheets_revision.get().wrapping_add(1));
                }
            } else {
                stylesheets.push((name.clone(), css.clone()));
                b.stylesheets_revision.set(b.stylesheets_revision.get().wrapping_add(1));
            }
        }
        if !b.stylesheet_install_deferred.get() { b.host.install_stylesheet(&name, &css); }
        Ok(())
    }
    optional "removeStylesheet" => fn remove_stylesheet(b, s, a) -> () {
        let name = string(s, a.get(0))?;
        let Some(b) = b.filter(|b| !b.disposed.get()) else { return Ok(()); };
        b.require_turn(s)?;
        let name = stylesheet_name(s, &b.registry.borrow().stylesheet_prefix(), &name)?;
        let index = b.stylesheets.borrow().iter().position(|(candidate, _)| candidate == &name);
        if let Some(index) = index {
            b.stylesheets.borrow_mut().remove(index);
            b.stylesheets_revision.set(b.stylesheets_revision.get().wrapping_add(1));
            b.host.remove_stylesheet(&name);
        }
        Ok(())
    }
    "focus" => fn focus(b, s, a) -> () {
        let handle = node(s, a.get(0))?;
        let reveal = a.get(1);
        let reveal = !reveal.is_undefined() && js::bool(s, reveal)?;
        b.require_turn(s)?;
        b.host.focus_with_reveal(native(b, s, handle)?, reveal);
        Ok(())
    }
    "trapFocus" => fn trap_focus(b, s, a) -> Function<'s> {
        let handle = node(s, a.get(0))?;
        let wrap = js::bool(s, a.get(1))?;
        let auto_focus = js::bool(s, a.get(2))?;
        let restore = js::bool(s, a.get(3))?;
        b.require_creation(s)?;
        let native = native(b, s, handle)?;
        let id = b.focus_traps.borrow_mut().reserve(s)?;
        let cancel = cancellation(b, s, id, |b, id| {
            let trap = b.focus_traps.borrow_mut().take(id);
            drop(trap);
        })?;
        let mut options = zgui::view::FocusTrapOptions::default();
        options.wrap = wrap;
        options.auto_focus = auto_focus;
        options.restore = restore;
        let native_id = b.host.push_focus_trap(native, options);
        let trap = zgui::view::FocusTrap::new(b.host.clone(), native, native_id);
        b.focus_traps.borrow_mut().add(id, handle, trap);
        Ok(cancel)
    }
    "lockScroll" => fn lock_scroll(b, s, a) -> Function<'s> {
        let handle = node(s, a.get(0))?;
        b.require_creation(s)?;
        native(b, s, handle)?;
        let id = b.scroll_locks.borrow_mut().reserve(s)?;
        let cancel = cancellation(b, s, id, |b, id| { b.scroll_locks.borrow_mut().take(id); })?;
        b.scroll_locks.borrow_mut().add(id, handle);
        Ok(cancel)
    }
    "scrollTo" => fn scroll_to(b, s, a) -> () { scroll(b, s, a, false) }
    "scrollBy" => fn scroll_by(b, s, a) -> () { scroll(b, s, a, true) }
    "scrollIntoView" => fn scroll_into_view(b, s, a) -> () {
        let handle = node(s, a.get(0))?;
        let block = opt_string(s, &a, 1)?;
        let behavior = opt_string(s, &a, 2)?;
        b.require_turn(s)?;
        let native = native(b, s, handle)?;
        let target = match block.as_deref().unwrap_or("nearest") {
            "nearest" => ScrollTarget::IntoView,
            "start" => ScrollTarget::IntoViewStart,
            "center" => ScrollTarget::IntoViewCenter,
            "end" => ScrollTarget::IntoViewEnd,
            other => return Err(throw_type_error(s, &format!("unsupported scrollIntoView block: {other}"))),
        };
        let behavior = parse_scroll_behavior(s, behavior.as_deref())?;
        b.host.scroll_to(native, target, behavior);
        Ok(())
    }
    "getSelection" => fn get_selection(b, s, a) -> Option<Object<'s>> {
        let handle = node(s, a.get(0))?;
        let native = editable(b, s, handle)?;
        let Some(range) = b.host.selection(native) else { return Ok(None); };
        let text = b.host.editable_text(native).unwrap_or_default();
        let object = v8::Object::new(s);
        put!(s, object, "start", events::utf8_byte_to_utf16(&text, range.start))?;
        put!(s, object, "end", events::utf8_byte_to_utf16(&text, range.end))?;
        Ok(Some(object))
    }
    "setSelection" => fn set_selection(b, s, a) -> () {
        let handle = node(s, a.get(0))?;
        b.require_turn(s)?;
        let native = editable(b, s, handle)?;
        let start = parse_selection_offset(s, a.get(1), "start")?;
        let end = a.get(2);
        let end = if end.is_undefined() { start } else { parse_selection_offset(s, end, "end")?.max(start) };
        let text = b.host.editable_text(native).unwrap_or_default();
        let start = events::utf16_to_utf8_byte(&text, start);
        let end = events::utf16_to_utf8_byte(&text, end).max(start);
        b.host.set_selection(native, start..end);
        Ok(())
    }
    "selectAll" => fn select_all(b, s, a) -> () {
        let handle = node(s, a.get(0))?;
        b.require_turn(s)?;
        b.host.select_all(editable(b, s, handle)?);
        Ok(())
    }
    "getDocumentSelection" => fn get_document_selection(b, s, _a) -> Option<Object<'s>> {
        let Some(snapshot) = b.host.document_selection() else { return Ok(None); };
        let (container, anchor, focus) = {
            let registry = b.registry.borrow();
            let Some(container) = registry.handle_for_native(snapshot.container) else { return Ok(None); };
            let Some(anchor) = registry.handle_for_native(snapshot.anchor_node) else { return Ok(None); };
            let Some(focus) = registry.handle_for_native(snapshot.focus_node) else { return Ok(None); };
            (container, anchor, focus)
        };
        let anchor_text = b.host.node_text(snapshot.anchor_node).unwrap_or_default();
        let focus_text = b.host.node_text(snapshot.focus_node).unwrap_or_default();
        let anchor_obj = v8::Object::new(s);
        put!(s, anchor_obj, "node", b.wrap(s, anchor)?)?;
        put!(s, anchor_obj, "offset", events::utf8_byte_to_utf16(&anchor_text, snapshot.anchor_offset))?;
        let focus_obj = v8::Object::new(s);
        put!(s, focus_obj, "node", b.wrap(s, focus)?)?;
        put!(s, focus_obj, "offset", events::utf8_byte_to_utf16(&focus_text, snapshot.focus_offset))?;
        let out = v8::Object::new(s);
        put!(s, out, "container", b.wrap(s, container)?)?;
        put!(s, out, "anchor", anchor_obj)?;
        put!(s, out, "focus", focus_obj)?;
        put!(s, out, "text", snapshot.text)?;
        put!(s, out, "isCollapsed", snapshot.is_collapsed)?;
        Ok(Some(out))
    }
    "setDocumentSelection" => fn set_document_selection(b, s, a) -> () {
        let container = node(s, a.get(0))?;
        let anchor = node(s, a.get(1))?;
        let focus = a.get(3);
        let focus = if focus.is_undefined() { anchor } else { node(s, focus)? };
        b.require_turn(s)?;
        let container = native(b, s, container)?;
        let anchor = native(b, s, anchor)?;
        let focus = native(b, s, focus)?;
        let anchor_offset = parse_selection_offset(s, a.get(2), "anchor.offset")?;
        let focus_offset = a.get(4);
        let focus_offset = if focus_offset.is_undefined() { anchor_offset } else { parse_selection_offset(s, focus_offset, "focus.offset")? };
        let anchor_text = b.host.node_text(anchor).unwrap_or_default();
        let focus_text = b.host.node_text(focus).unwrap_or_default();
        let anchor_offset = events::utf16_to_utf8_byte(&anchor_text, anchor_offset);
        let focus_offset = events::utf16_to_utf8_byte(&focus_text, focus_offset);
        b.host.set_document_selection(container, (anchor, anchor_offset), (focus, focus_offset));
        Ok(())
    }
    "clearDocumentSelection" => fn clear_document_selection(b, s, _a) -> () {
        b.require_turn(s)?;
        b.host.clear_document_selection();
        Ok(())
    }
    "selectDocumentAll" => fn select_document_all(b, s, a) -> () {
        let handle = node(s, a.get(0))?;
        b.require_turn(s)?;
        b.host.select_document_all(native(b, s, handle)?);
        Ok(())
    }
    "registerDismissLayer" => fn register_dismiss_layer(b, s, a) -> Object<'s> {
        let handle = node(s, a.get(0))?;
        let callback = function(s, a.get(1))?;
        let options = object(s, a.get(2))?;
        b.require_creation(s)?;
        let options = dismiss_options(s, b, options)?;
        let native = native(b, s, handle)?;
        let id = b.dismissals.borrow_mut().reserve(s)?;
        let weak = b.self_weak.clone();
        let update = closure(s, move |s, a| {
            let bridge = crate::owner(&weak, s)?;
            bridge.record_bridge_call();
            bridge.require_creation(s)?;
            let options = object(s, a.get(0))?;
            let options = dismiss_options(s, &bridge, options)?;
            bridge.dismissals.borrow_mut().update(s, id, options)
        })?;
        let dispose = cancellation(b, s, id, |b, id| {
            b.enter_if_turn_active();
            let callback = b.dismissals.borrow_mut().take(id);
            if let Some(callback) = callback { b.events.borrow_mut().remove_callback(callback); }
        })?;
        let lease = v8::Object::new(s);
        set_method(s, lease, "update", update)?;
        set_method(s, lease, "dispose", dispose)?;
        let callback_id = b.events.borrow_mut().register_dismiss(s, callback)?;
        b.dismissals.borrow_mut().add(id, handle, native, options, callback_id, b.event_dispatcher.clone());
        Ok(lease)
    }
    "getWindowRect" => fn get_window_rect(b, s, a) -> Option<Object<'s>> {
        let handle = node(s, a.get(0))?;
        let Some(bounds) = b.host.window_box(native(b, s, handle)?) else { return Ok(None); };
        let scale = valid_host_scale(s, b.host.scale())?;
        let values = [f64::from(bounds.origin.x.0) / scale, f64::from(bounds.origin.y.0) / scale,
            f64::from(bounds.size.width.0) / scale, f64::from(bounds.size.height.0) / scale];
        if values.iter().any(|value| !value.is_finite()) {
            return Err(throw_range_error(s, "native window bounds must be finite"));
        }
        rect(s, values).map(Some)
    }
    "getLayoutMetrics" => fn get_layout_metrics(b, s, a) -> Option<Object<'s>> {
        let handle = node(s, a.get(0))?;
        let (native, kind, test_id, attached) = b.registry.borrow().node_metadata(handle).map_err(|e| host_error(s, e))?;
        if !attached { return Ok(None); }
        let Some(metrics) = b.host.layout_metrics(native) else { return Ok(None); };
        let scale = valid_host_scale(s, b.host.scale())?;
        let to_css = |px: zgui::geom::DevicePx| f64::from(px.0) / scale;
        let boxes = [metrics.border_box, metrics.content_box].map(|b| [b.origin.x, b.origin.y, b.size.width, b.size.height].map(to_css));
        let edges = [metrics.padding, metrics.border, metrics.margin].map(|e| [e.top, e.right, e.bottom, e.left].map(to_css));
        let size = [metrics.content_size.width, metrics.content_size.height].map(to_css);
        if boxes.iter().chain(&edges).flatten().chain(&size).any(|v| !v.is_finite()) {
            return Err(throw_range_error(s, "native layout metrics must be finite"));
        }
        let content_size = v8::Object::new(s);
        put!(s, content_size, "width", size[0])?;
        put!(s, content_size, "height", size[1])?;
        let out = v8::Object::new(s);
        put!(s, out, "kind", kind)?;
        put!(s, out, "testId", test_id)?;
        for (key, values) in ["borderBox", "contentBox"].into_iter().zip(boxes) {
            put!(s, out, key, rect(s, values)?)?;
        }
        for (key, values) in ["padding", "border", "margin"].into_iter().zip(edges) {
            let object = v8::Object::new(s);
            for (side, value) in ["top", "right", "bottom", "left"].into_iter().zip(values) { put!(s, object, side, value)?; }
            put!(s, out, key, object)?;
        }
        put!(s, out, "contentSize", content_size)?;
        put!(s, out, "scrollOverflowX", metrics.scroll_overflow_x)?;
        put!(s, out, "scrollOverflowY", metrics.scroll_overflow_y)?;
        put!(s, out, "textTruncated", metrics.text_truncated)?;
        put!(s, out, "visible", metrics.visible)?;
        put!(s, out, "display", metrics.display)?;
        put!(s, out, "position", metrics.position)?;
        Ok(Some(out))
    }
    "getTextContent" => fn get_text_content(b, s, a) -> String {
        let handle = node(s, a.get(0))?;
        let registry = b.registry.borrow();
        let native = registry.native(handle).map_err(|e| host_error(s, e))?;
        Ok(registry.dom_handle().text_content(native))
    }
    "isAnimating" => fn is_animating(b, s, a) -> bool {
        let handle = node(s, a.get(0))?;
        Ok(b.host.running_animations(native(b, s, handle)?) != 0)
    }
    "precedes" => fn precedes(b, s, a) -> bool {
        let first = node(s, a.get(0))?;
        let second = node(s, a.get(1))?;
        Ok(b.host.precedes(native(b, s, first)?, native(b, s, second)?))
    }
    "setTransformOverride" => fn set_transform_override(b, s, a) -> () {
        require_args(s, &a, 2)?;
        let handle = node(s, a.get(0))?;
        let value = a.get(1);
        let override_ = if value.is_null_or_undefined() { None } else {
            native(b, s, handle)?;
            let obj = js::object(s, value, "setTransformOverride requires { x, y, scale } or null")?;
            let x = transform_component(s, obj, "x")?;
            let y = transform_component(s, obj, "y")?;
            let scale = transform_component(s, obj, "scale")?;
            Some(zgui::vocab::TransformOverride::new(x, y, scale).ok_or_else(|| throw_range_error(s,
                "transform override x, y must be finite f32 numbers and scale must be a finite positive f32 number"))?)
        };
        b.require_turn(s)?;
        let (dom, native) = {
            let registry = b.registry.borrow();
            (registry.dom_handle(), registry.native(handle).map_err(|e| host_error(s, e))?)
        };
        dom.set_transform_override(native, override_);
        Ok(())
    }
    "setLayoutProjection" => fn set_layout_projection(b, s, a) -> () {
        require_args(s, &a, 2)?;
        let handle = node(s, a.get(0))?;
        let options = js::optional(s, a.get(1), crate::projection::decode)?;
        b.require_turn(s)?;
        let registry = b.registry.borrow();
        let native = match registry.native(handle) {
            Ok(native) => native,
            Err(BridgeError::StaleHandle) if options.is_none() => return Ok(()),
            Err(error) => return Err(host_error(s, error)),
        };
        if registry.is_text(handle).map_err(|error| host_error(s, error))? {
            return Err(throw_type_error(s, "layout motion requires a native element"));
        }
        registry.dom_handle().set_projection(native, options);
        Ok(())
    }
    "clearRoot" => fn clear_root(b, s, a) -> () {
        let root = node(s, a.get(0))?;
        b.require_turn(s)?;
        let mut registry = b.registry.borrow_mut();
        if root != registry.root() { return Err(throw_type_error(s, "clearRoot requires the mount root")); }
        let mut attachment_changed = false;
        while let Some(child) = registry.first_child(root).map_err(|e| host_error(s, e))? {
            attachment_changed |= registry.remove_tracking_attachments(root, child).map_err(|e| host_error(s, e))?;
        }
        drop(registry);
        b.record_topology_mutation();
        if attachment_changed { b.sync_geometry_attachment(s)?; }
        Ok(())
    }
    "observeGeometry" => fn observe_geometry(b, s, a) -> Function<'s> {
        let handle = node(s, a.get(0))?;
        let name = string(s, a.get(1))?;
        let callback = function(s, a.get(2))?;
        let on_attachment = a.get(3);
        let on_attachment = if on_attachment.is_undefined() { None } else { Some(function(s, on_attachment)?) };
        b.require_creation(s)?;
        let native = native(b, s, handle)?;
        let what = geometry::Geometry::kind(s, &name)?;
        let id = b.geometry.borrow_mut().reserve(s)?;
        let cancel = cancellation(b, s, id, cancel_geometry)?;
        b.geometry.borrow_mut().add(s, id, handle, native, what, callback, b.geometry_dispatcher.clone());
        if let Some(on_attachment) = on_attachment {
            let attached = {
                let mut registry = b.registry.borrow_mut();
                let attached = registry.attached(handle.token());
                registry.add_attachment_watch(handle.token());
                attached
            };
            b.geometry.borrow_mut().track_attachment(s, id, handle, attached, on_attachment);
            let attached = attached.to_value(s)?;
            if let Err(error) = js::call(s, on_attachment, &[attached]) {
                cancel_geometry(b, id);
                return Err(error);
            }
        }
        b.wake();
        Ok(cancel)
    }
    "getParentNode" => fn get_parent_node(b, s, a) -> Value<'s> {
        query_node(b, s, a.get(0), NodeRegistry::parent)
    }
    "getFirstChild" => fn get_first_child(b, s, a) -> Value<'s> {
        query_node(b, s, a.get(0), NodeRegistry::first_child)
    }
    "getNextSibling" => fn get_next_sibling(b, s, a) -> Value<'s> {
        query_node(b, s, a.get(0), NodeRegistry::next_sibling)
    }
    "enableNodeRetirementTracking" => fn enable_node_retirement_tracking(b, s, _a) -> L<'s, v8::Uint32Array> {
        b.enable_node_retirement_tracking(s)
    }
    "takeRetiredNodes" => fn take_retired_nodes(b, s, _a) -> L<'s, v8::Array> {
        b.take_retired_nodes(s)
    }
}

fn cancellation<'s>(
    b: &UiBridge,
    s: &mut S<'s, '_>,
    id: u64,
    cancel: fn(&UiBridge, u64),
) -> JsResult<Function<'s>> {
    let weak = b.self_weak.clone();
    closure(s, move |_, _| {
        if let Some(bridge) = weak.upgrade() {
            bridge.record_bridge_call();
            cancel(&bridge, id);
        }
        Ok(())
    })
}

fn subscribe<'s>(
    b: &UiBridge,
    s: &mut S<'s, '_>,
    value: Value<'s>,
    subscribers: fn(&UiBridge) -> &crate::Subscribers,
    next: &Cell<u64>,
    label: &str,
) -> JsResult<Function<'s>> {
    let callback = function(s, value)?;
    b.require_creation(s)?;
    if subscribers(b).borrow().len() >= 128 {
        return Err(throw_range_error(
            s,
            &format!("{label} subscription limit reached"),
        ));
    }
    let id = next.get();
    next.set(
        id.checked_add(1)
            .ok_or_else(|| throw_range_error(s, &format!("{label} subscriber IDs exhausted")))?,
    );
    let weak = b.self_weak.clone();
    let unsubscribe = closure(s, move |_, _| {
        if let Some(bridge) = weak.upgrade() {
            bridge.record_bridge_call();
            subscribers(&bridge).borrow_mut().remove(&id);
        }
        Ok(())
    })?;
    subscribers(b)
        .borrow_mut()
        .insert(id, Global::new(s, callback));
    Ok(unsubscribe)
}

fn node(s: &mut S<'_, '_>, value: Value<'_>) -> JsResult<Handle> {
    decode_native_node_handle(s, value)
}

fn native(b: &UiBridge, s: &mut S<'_, '_>, handle: Handle) -> JsResult<NodeId> {
    b.registry
        .borrow()
        .native(handle)
        .map_err(|e| host_error(s, e))
}

fn editable(b: &UiBridge, s: &mut S<'_, '_>, handle: Handle) -> JsResult<NodeId> {
    let registry = b.registry.borrow();
    registry
        .require_editable(handle)
        .map_err(|e| host_error(s, e))?;
    registry.native(handle).map_err(|e| host_error(s, e))
}

fn object<'s>(s: &mut S<'_, '_>, value: Value<'s>) -> JsResult<Object<'s>> {
    js::object(s, value, "expected an object")
}

fn array<'s>(s: &mut S<'_, '_>, value: Value<'s>) -> JsResult<L<'s, v8::Array>> {
    L::<v8::Array>::try_from(value).map_err(|_| throw_type_error(s, "expected an array"))
}

fn function<'s>(s: &mut S<'_, '_>, value: Value<'s>) -> JsResult<Function<'s>> {
    Function::try_from(value).map_err(|_| throw_type_error(s, "expected a function"))
}

fn string(s: &mut S<'_, '_>, value: Value<'_>) -> JsResult<String> {
    js::string(s, value, "expected a string")
}

pub(super) fn v8_string<'s>(s: &mut S<'_, '_>, value: Value<'s>) -> JsResult<L<'s, v8::String>> {
    L::<v8::String>::try_from(value).map_err(|_| throw_type_error(s, "expected a string"))
}

pub(super) fn with_utf8<R>(s: &S<'_, '_>, text: L<'_, v8::String>, f: impl FnOnce(&str) -> R) -> R {
    let mut bytes = [0; 256];
    let len = text.length();
    if len <= bytes.len() {
        let mut read = 0;
        let written = text.write_utf8_v2(
            s,
            &mut bytes,
            v8::WriteFlags::kReplaceInvalidUtf8,
            Some(&mut read),
        );
        if read == len {
            return f(std::str::from_utf8(&bytes[..written]).expect("V8 replaces invalid UTF-8"));
        }
    }
    f(&text.to_rust_string_lossy(s))
}

fn opt_string(s: &mut S<'_, '_>, args: &Args<'_>, i: i32) -> JsResult<Option<String>> {
    let value = args.get(i);
    if value.is_undefined() {
        Ok(None)
    } else {
        string(s, value).map(Some)
    }
}

// Matches the event subset of PROP_IDS in @hewel/zgui/renderer.
const fn event_from_prop_id(id: u32) -> Option<(EventKind, bool)> {
    let kind = match id {
        40 => EventKind::Click,
        41 => EventKind::PointerDown,
        42 => EventKind::PointerMove,
        43 => EventKind::PointerUp,
        44 => EventKind::PointerEnter,
        45 => EventKind::PointerLeave,
        46 => EventKind::KeyDown,
        47 => EventKind::KeyUp,
        48 => EventKind::FocusIn,
        49 => EventKind::FocusOut,
        50 => EventKind::Input,
        51 => EventKind::Change,
        _ => return None,
    };
    Some((kind, false))
}

fn uint(s: &mut S<'_, '_>, value: Value<'_>) -> JsResult<u32> {
    L::<v8::Uint32>::try_from(value)
        .map(|n| n.value())
        .map_err(|_| throw_type_error(s, "expected an unsigned integer"))
}

fn tag_id(s: &mut S<'_, '_>, value: Value<'_>) -> JsResult<u8> {
    u8::try_from(uint(s, value)?).map_err(|_| throw_range_error(s, "native tag ID out of range"))
}

fn scroll<'s>(b: &UiBridge, s: &mut S<'s, '_>, args: Args<'s>, relative: bool) -> JsResult<()> {
    require_args(s, &args, 3)?;
    let handle = node(s, args.get(0))?;
    let number = |s: &mut S<'_, '_>, v| {
        js::as_number(v).ok_or_else(|| throw_type_error(s, "expected a number"))
    };
    let left = js::optional(s, args.get(1), number)?;
    let top = js::optional(s, args.get(2), number)?;
    let behavior = opt_string(s, &args, 3)?;
    b.require_turn(s)?;
    let native = native(b, s, handle)?;
    let scale = valid_host_scale(s, b.host.scale())?;
    let behavior = parse_scroll_behavior(s, behavior.as_deref())?;
    let (x, y) = if relative {
        (
            css_to_device(s, left.unwrap_or(0.0), scale, "left")?,
            css_to_device(s, top.unwrap_or(0.0), scale, "top")?,
        )
    } else {
        let current =
            (left.is_none() || top.is_none()).then(|| b.host.scroll_position(native).offset);
        let x = match left {
            Some(v) => css_to_device(s, v, scale, "left")?,
            None => current.expect("current offset sampled").x.0,
        };
        let y = match top {
            Some(v) => css_to_device(s, v, scale, "top")?,
            None => current.expect("current offset sampled").y.0,
        };
        (x, y)
    };
    let point = zgui::geom::Point::new(zgui::geom::DevicePx(x), zgui::geom::DevicePx(y));
    let target = if relative {
        ScrollTarget::By(point)
    } else {
        ScrollTarget::Offset(point)
    };
    b.host.scroll_to(native, target, behavior);
    Ok(())
}

fn dismiss_options<'s>(
    s: &mut S<'s, '_>,
    b: &UiBridge,
    options: Object<'s>,
) -> JsResult<dismiss::Options> {
    let layer = get_prop(s, options, "layer")?;
    let layer = string(s, layer)?;
    let outside = get_prop(s, options, "dismissOnOutsidePress")?;
    let outside = js::bool(s, outside)?;
    let escape = get_prop(s, options, "dismissOnEscape")?;
    let escape = js::bool(s, escape)?;
    let exclude = get_prop(s, options, "exclude")?;
    let exclude = js::optional(s, exclude, node)?;
    let leaving = get_prop(s, options, "leaving")?;
    let leaving = js::bool(s, leaving)?;
    b.require_creation(s)?;
    let band = overlay_layer(s, &layer)?;
    let exclude = exclude
        .map(|h| native(b, s, h).map(|native| (h, native)))
        .transpose()?;
    Ok(dismiss::Options {
        band,
        outside,
        escape,
        exclude,
        leaving,
    })
}

fn rect<'s>(s: &mut S<'s, '_>, values: [f64; 4]) -> JsResult<Object<'s>> {
    let obj = v8::Object::new(s);
    for (key, value) in ["x", "y", "width", "height"].into_iter().zip(values) {
        put!(s, obj, key, value)?;
    }
    Ok(obj)
}

fn transform_component<'s>(s: &mut S<'s, '_>, obj: Object<'s>, key: &str) -> JsResult<f32> {
    let value = get_prop(s, obj, key)?;
    js::as_number(value)
        .map(|n| n as f32)
        .ok_or_else(|| throw_type_error(s, &format!("transform override {key} must be a number")))
}

fn cancel_geometry(b: &UiBridge, id: u64) {
    b.enter_if_turn_active();
    if let Some(owner) = b.geometry.borrow_mut().cancel(id) {
        b.registry.borrow_mut().remove_attachment_watch(owner);
    }
}

fn query_node<'s>(
    b: &UiBridge,
    s: &mut S<'s, '_>,
    value: Value<'s>,
    query: fn(&NodeRegistry, Handle) -> Result<Option<Handle>, BridgeError>,
) -> JsResult<Value<'s>> {
    let handle = node(s, value)?;
    let related = query(&b.registry.borrow(), handle).map_err(|e| host_error(s, e))?;
    match related {
        Some(handle) => b.wrap(s, handle).map(Into::into),
        None => Ok(v8::undefined(s).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostPort;
    use js_runtime::{JsRuntime, RuntimeLimits};
    use zgui::view::{DomHandle, HostHandle, stub::StubHost};
    use zgui_dom::Document;
    use zgui_view_dom::DocumentDom;

    #[test]
    fn dropped_regions_release_table_entries_without_rebinding_retained_functions() {
        let mut engine = JsRuntime::new(RuntimeLimits::default()).unwrap();
        let backend = Rc::new(DocumentDom::new(Rc::new(RefCell::new(Document::new()))));
        let root = backend.root_node();
        let dom = DomHandle::from_rc(backend);
        let region = |session| {
            UiBridge::new(
                NodeRegistry::new(dom.clone(), root, session, 1, 16),
                HostHandle::new(StubHost::default()),
                HostPort::queued(),
            )
        };
        let keeper = region(0);
        engine
            .with_context(|s| {
                keeper.root(s)?;
                Ok(())
            })
            .unwrap();
        for i in 1..=48 {
            let bridge = region(i);
            engine
                .with_context(|s| {
                    bridge.install(s)?;
                    assert_eq!(s.get_slot::<Table>().unwrap().borrow().entries.len(), 2);
                    Ok(())
                })
                .unwrap();
            if i == 1 {
                engine
                    .evaluate_script("globalThis.old = __zgui.getReducedMotion; 'saved'")
                    .unwrap();
            } else {
                assert_eq!(
                    engine
                        .evaluate_script(
                            "try { old(); throw Error('stale method reached a live region'); }
                            catch (e) {
                                if (!(e instanceof ReferenceError) || !e.message.includes('disposed')) throw e;
                            }
                            String(__zgui.getReducedMotion())"
                        )
                        .unwrap(),
                    "false"
                );
            }
            drop(bridge);
            engine
                .with_context(|s| {
                    let table = s.get_slot::<Table>().unwrap().borrow();
                    assert_eq!(table.entries.len(), 2);
                    assert!(table.entries[1].owner.is_none());
                    Ok(())
                })
                .unwrap();
        }
    }
}
