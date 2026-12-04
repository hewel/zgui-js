//! Decode bounded shell toplevel window requests independently of any live native surface.
use js_runtime::{
    JsResult,
    v8::{self, Function, Global, Local, Object, PinScope, Value},
    v8_helpers::{get_prop, throw_range_error, throw_reference_error, throw_type_error},
};
use std::{collections::BTreeMap, ops::RangeInclusive, rc::Rc};
use zgui::{geom::{Css, CssPx, Size}, platform::Decorations};

use super::{DesiredBlur, Lifecycle, MAX_LAYERS, Shell, call, function, host_method, layer_id, number, number_prop, object, owner, popup::duplicate_name, string, valid_name};

const MAX_TITLE_BYTES: usize = 4096;
const MAX_APP_ID_BYTES: usize = 256;
const EXTENT_RANGE: RangeInclusive<f64> = 1.0..=16_384.0;

/// A named compositor-managed toplevel window owned by a shell session.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ShellWindowSpec {
    pub(crate) name: String,
    pub(crate) title: String,
    pub(crate) app_id: Option<String>,
    pub(crate) size: Size<CssPx, Css>,
    pub(crate) min_size: Option<Size<CssPx, Css>>,
    pub(crate) max_size: Option<Size<CssPx, Css>>,
    pub(crate) resizable: bool,
    pub(crate) decorations: Decorations,
    pub(crate) transparent: bool,
    pub(crate) blur: DesiredBlur,
}

pub(super) struct WantedWindow {
    pub(super) spec: ShellWindowSpec,
    pub(super) attach: Global<Function>,
    close: Global<Function>,
}

impl Shell {
    /// Snapshot desired toplevel windows in deterministic identifier order.
    #[must_use]
    pub(crate) fn window_specs(&self) -> BTreeMap<u32, ShellWindowSpec> {
        self.windows.borrow().iter().map(|(&id, window)| (id, window.spec.clone())).collect()
    }

    /// Whether the owner still wants this toplevel window.
    #[must_use]
    pub(crate) fn owns_window(&self, id: u32) -> bool { self.windows.borrow().contains_key(&id) }

    /// Snapshot one desired toplevel window spec by ID, if owned.
    #[must_use]
    pub(crate) fn window_spec(&self, id: u32) -> Option<ShellWindowSpec> {
        self.windows.borrow().get(&id).map(|window| window.spec.clone())
    }

    /// Invoke the window close handler only if its owning declaration still exists.
    pub(crate) fn dispatch_window_close(&self, s: &mut PinScope<'_, '_>, id: u32) -> JsResult<()> {
        let callback = self.windows.borrow().get(&id).map(|window| Local::new(s, &window.close));
        if let Some(callback) = callback { call(s, callback, &[])?; }
        Ok(())
    }

    pub(super) fn install_window<'s>(self: &Rc<Self>, s: &mut PinScope<'s, '_>, api: Local<'s, Object>) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        host_method(s, api, "openWindow", move |s, args, mut rv| {
            let shell = owner(&weak, s)?;
            shell.require_window_authority(s)?;
            shell.require_creation(s)?;
            let name = window_name(s, args.get(0))?;
            let spec = parse(s, name, args.get(1))?;
            let attach = function(s, args.get(2), "window content must be a function")?;
            let close = function(s, args.get(3), "window close handler must be a function")?;
            if shell.layers.borrow().len() + shell.popups.borrow().len() + shell.windows.borrow().len() >= MAX_LAYERS {
                return Err(throw_range_error(s, "shell surface limit reached"));
            }
            if shell.name_is_taken(&spec.name) { return Err(duplicate_name(s)); }
            let id = shell.id(s)?;
            shell.windows.borrow_mut().insert(id, WantedWindow {
                spec,
                attach: Global::new(s, attach),
                close: Global::new(s, close),
            });
            shell.changed();
            rv.set(v8::Integer::new_from_unsigned(s, id).into());
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "updateWindow", move |s, args, _| {
            let shell = owner(&weak, s)?;
            shell.require_window_authority(s)?;
            shell.require_active(s)?;
            let id = layer_id(s, args.get(0))?;
            let name = shell.windows.borrow().get(&id).map(|window| window.spec.name.clone());
            let name = name.ok_or_else(|| throw_reference_error(s, "window is no longer owned"))?;
            // Getter-bearing options can close this window or update its blur registration.
            let mut spec = parse(s, name, args.get(1))?;
            let mut windows = shell.windows.borrow_mut();
            let Some(window) = windows.get_mut(&id) else {
                drop(windows);
                return Err(throw_reference_error(s, "window is no longer owned"));
            };
            if window.spec.app_id != spec.app_id {
                drop(windows);
                return Err(throw_type_error(s, "changing window appId requires a new shell surface"));
            }
            if window.spec.transparent != spec.transparent {
                drop(windows);
                return Err(throw_type_error(s, "changing window transparency requires a new shell surface"));
            }
            spec.blur = window.spec.blur.clone();
            if window.spec != spec {
                window.spec = spec;
                drop(windows);
                shell.changed();
            }
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "closeWindow", move |s, args, _| {
            let shell = owner(&weak, s)?;
            shell.require_window_authority(s)?;
            if shell.life.get() != Lifecycle::Stopping { shell.require_active(s)?; }
            let id = layer_id(s, args.get(0))?;
            if shell.windows.borrow_mut().remove(&id).is_some() { shell.changed(); }
            Ok(())
        })
    }
}

fn window_name(s: &mut PinScope<'_, '_>, value: Local<'_, Value>) -> JsResult<String> {
    let name = string(s, value, "window surface name")?;
    if name == "main" || !valid_name(&name) {
        return Err(throw_type_error(s, "invalid or reserved window surface name"));
    }
    Ok(name)
}

fn parse<'s>(s: &mut PinScope<'s, '_>, name: String, data: Local<'s, Value>) -> JsResult<ShellWindowSpec> {
    let data = object(s, data, "window options require an object")?;
    let title = get_prop(s, data, "title")?;
    let title = string(s, title, "title")?;
    if title.len() > MAX_TITLE_BYTES {
        return Err(throw_range_error(s, "window title exceeds 4096 UTF-8 bytes"));
    }
    let app_id = optional_string(s, data, "appId", MAX_APP_ID_BYTES)?;
    let width = required_extent(s, data, "width")?;
    let height = required_extent(s, data, "height")?;
    let min_width = optional_extent(s, data, "minWidth")?;
    let min_height = optional_extent(s, data, "minHeight")?;
    let max_width = optional_extent(s, data, "maxWidth")?;
    let max_height = optional_extent(s, data, "maxHeight")?;
    if let (Some(min), Some(max)) = (min_width, max_width)
        && min.0 > max.0
    {
        return Err(throw_range_error(s, "window minWidth cannot exceed maxWidth"));
    }
    if let (Some(min), Some(max)) = (min_height, max_height)
        && min.0 > max.0
    {
        return Err(throw_range_error(s, "window minHeight cannot exceed maxHeight"));
    }
    let min_size = (min_width.is_some() || min_height.is_some())
        .then(|| Size::new(min_width.unwrap_or(CssPx(0.0)), min_height.unwrap_or(CssPx(0.0))));
    let max_size = (max_width.is_some() || max_height.is_some())
        .then(|| Size::new(max_width.unwrap_or(CssPx(0.0)), max_height.unwrap_or(CssPx(0.0))));
    let resizable = optional_flag(s, data, "resizable", true)?;
    let decorations = decorations(s, data)?;
    let transparent = optional_flag(s, data, "transparent", false)?;
    Ok(ShellWindowSpec {
        name,
        title,
        app_id,
        size: Size::new(width, height),
        min_size,
        max_size,
        resizable,
        decorations,
        transparent,
        blur: DesiredBlur::None,
    })
}

fn required_extent<'s>(s: &mut PinScope<'s, '_>, data: Local<'s, Object>, key: &str) -> JsResult<CssPx> {
    let value = number_prop(s, data, key, key)?;
    if !EXTENT_RANGE.contains(&value) {
        return Err(throw_range_error(s, &format!("window {key} out of range")));
    }
    Ok(CssPx(value as f32))
}

fn optional_extent<'s>(s: &mut PinScope<'s, '_>, data: Local<'s, Object>, key: &str) -> JsResult<Option<CssPx>> {
    let value = get_prop(s, data, key)?;
    if value.is_null_or_undefined() { return Ok(None); }
    let value = number(s, value, key)?;
    if !EXTENT_RANGE.contains(&value) {
        return Err(throw_range_error(s, &format!("window {key} out of range")));
    }
    Ok(Some(CssPx(value as f32)))
}

fn optional_string<'s>(s: &mut PinScope<'s, '_>, data: Local<'s, Object>, key: &str, max_bytes: usize) -> JsResult<Option<String>> {
    let value = get_prop(s, data, key)?;
    if value.is_null_or_undefined() { return Ok(None); }
    let text = string(s, value, key)?;
    if text.is_empty() || text.len() > max_bytes {
        return Err(throw_range_error(s, &format!("window {key} must be 1..={max_bytes} UTF-8 bytes")));
    }
    Ok(Some(text))
}

fn optional_flag<'s>(s: &mut PinScope<'s, '_>, data: Local<'s, Object>, key: &str, default: bool) -> JsResult<bool> {
    let value = get_prop(s, data, key)?;
    if value.is_null_or_undefined() { return Ok(default); }
    Local::<v8::Boolean>::try_from(value).map(|v| v.is_true())
        .map_err(|_| throw_type_error(s, &format!("window {key} must be a boolean")))
}

fn decorations<'s>(s: &mut PinScope<'s, '_>, data: Local<'s, Object>) -> JsResult<Decorations> {
    let value = get_prop(s, data, "decorations")?;
    if value.is_null_or_undefined() { return Ok(Decorations::Full); }
    Ok(match string(s, value, "decorations")?.as_str() {
        "full" => Decorations::Full,
        "none" => Decorations::None,
        "no-title-bar" => Decorations::NoTitleBar,
        _ => return Err(throw_type_error(s, "invalid window decorations")),
    })
}
