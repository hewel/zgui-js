//! JSON transport for the experimental Ibex renderer on an existing native mount region.

mod event;
mod property;
#[cfg(test)]
mod tests;

use std::{cell::RefCell, error::Error, rc::Rc};

use rustc_hash::FxHashMap;
use serde_json::{Value, json};
use zgui::view::{NodeId, OverlayLayer};

use crate::{UiBridge, registry::Handle};

// Transport errors are converted to JS exceptions by the session at the outer boundary.
type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;
type Dispatch = dyn Fn(u32, Value) -> std::result::Result<Value, String>;

#[derive(Default)]
struct Nodes {
    by_id: FxHashMap<u32, Handle>,
    by_handle: FxHashMap<Handle, u32>,
    next: u32,
}

impl Nodes {
    fn insert(&mut self, handle: Handle) -> Result<u32> {
        let id = self.next;
        self.next = id.checked_add(1).ok_or("native node IDs exhausted")?;
        self.by_id.insert(id, handle);
        self.by_handle.insert(handle, id);
        Ok(id)
    }
}

/// Owns the node identities and native listener registrations for one Ibex session.
pub struct Port {
    bridge: Rc<UiBridge>,
    dispatch: Rc<Dispatch>,
    nodes: Rc<RefCell<Nodes>>,
    listeners: RefCell<event::Listeners>,
}

impl Port {
    /// Binds the existing mount root to ID zero. The dispatcher must not own the session.
    pub fn new(bridge: Rc<UiBridge>, dispatch: Rc<Dispatch>) -> Self {
        let mut nodes = Nodes::default();
        nodes
            .insert(bridge.registry.borrow().root())
            .expect("the first node ID is zero");
        Self {
            bridge,
            dispatch,
            nodes: Rc::new(RefCell::new(nodes)),
            listeners: RefCell::default(),
        }
    }

    /// Executes `[operation, ...args]` during the session's current structural turn.
    ///
    /// # Errors
    /// Rejects unsupported operations, malformed arguments, stale nodes, and native validation errors.
    pub fn call(&self, args: &[Value]) -> std::result::Result<Value, String> {
        self.operation(args).map_err(|e| e.to_string())
    }

    /// Releases invalidated node identities and listeners after the outer structural turn ends.
    pub fn retire(&self) -> Vec<u32> {
        let registry = self.bridge.registry.borrow();
        let mut nodes = self.nodes.borrow_mut();
        let Nodes {
            by_id, by_handle, ..
        } = &mut *nodes;
        let mut retired = Vec::new();
        by_id.retain(|id, handle| {
            if registry.native(*handle).is_ok() {
                return true;
            }
            by_handle.remove(handle);
            retired.push(*id);
            false
        });
        if !retired.is_empty() {
            self.listeners
                .borrow_mut()
                .retain(|(id, _, _), _| by_id.contains_key(id));
        }
        retired
    }

    /// Number of live native callbacks owned by the interpreter port.
    pub fn callback_count(&self) -> usize {
        self.listeners.borrow().len()
    }

    fn handle(&self, value: &Value) -> Result<Handle> {
        let id = uint(value)?;
        self.nodes
            .borrow()
            .by_id
            .get(&id)
            .copied()
            .ok_or_else(|| format!("unknown or retired native node {id}").into())
    }

    fn native(&self, value: &Value) -> Result<NodeId> {
        Ok(self.bridge.registry.borrow().native(self.handle(value)?)?)
    }

    fn creating(&self) -> Result<()> {
        if self.bridge.stopping.get() {
            Err("native session is stopping".into())
        } else {
            Ok(())
        }
    }

    fn operation(&self, args: &[Value]) -> Result<Value> {
        let (name, args) = args.split_first().ok_or("expected a native operation")?;
        let op = string(name)?;
        let b = &self.bridge;
        b.record_bridge_call();
        if b.is_disposed() {
            return Err("native session is disposed".into());
        }
        if !b.is_turn_active() {
            return Err("native call outside a structural turn".into());
        }
        match (op, args) {
            ("createElement" | "createTextNode" | "createPortal", [arg]) => {
                self.creating()?;
                let arg = string(arg)?;
                b.enter_if_turn_active();
                let mut registry = b.registry.borrow_mut();
                let handle = match op {
                    "createElement" => registry.create_element(arg)?,
                    "createTextNode" => registry.create_text(arg)?,
                    _ => registry.create_portal(match arg {
                        "content" => OverlayLayer::Content,
                        "popover" => OverlayLayer::Popover,
                        "modal" => OverlayLayer::Modal,
                        "toast" => OverlayLayer::Toast,
                        _ => return Err("unsupported native overlay layer".into()),
                    })?,
                };
                drop(registry);
                let id = self
                    .nodes
                    .borrow_mut()
                    .insert(handle)
                    .inspect_err(|_| b.discard_unpublished(handle))?;
                return Ok(id.into());
            }
            ("replaceText", [node, text]) => {
                b.enter_if_turn_active();
                b.registry
                    .borrow_mut()
                    .replace_text(self.handle(node)?, string(text)?)?;
            }
            ("setProperty", [node, name, value]) => {
                b.enter_if_turn_active();
                self.property(self.handle(node)?, string(name)?, value)?;
            }
            ("insertNode", [parent, child] | [parent, child, _]) => {
                self.creating()?;
                let anchor = args
                    .get(2)
                    .filter(|v| !v.is_null())
                    .map(|v| self.handle(v))
                    .transpose()?;
                b.enter_if_turn_active();
                b.registry.borrow_mut().insert(
                    self.handle(parent)?,
                    self.handle(child)?,
                    anchor,
                )?;
                b.record_topology_mutation();
            }
            ("removeNode", [parent, child]) => {
                b.enter_if_turn_active();
                b.registry
                    .borrow_mut()
                    .remove(self.handle(parent)?, self.handle(child)?)?;
                b.record_topology_mutation();
            }
            ("clearRoot", [root]) => {
                let root = self.handle(root)?;
                b.enter_if_turn_active();
                let mut registry = b.registry.borrow_mut();
                if root != registry.root() {
                    return Err("clearRoot requires the mount root".into());
                }
                while let Some(child) = registry.first_child(root)? {
                    registry.remove(root, child)?;
                }
                b.record_topology_mutation();
            }
            ("isTextNode", [node]) => {
                return Ok(b.registry.borrow().is_text(self.handle(node)?)?.into());
            }
            ("getParentNode" | "getFirstChild" | "getNextSibling", [node]) => {
                let registry = b.registry.borrow();
                let handle = self.handle(node)?;
                let node = match op {
                    "getParentNode" => registry.parent(handle)?,
                    "getFirstChild" => registry.first_child(handle)?,
                    _ => registry.next_sibling(handle)?,
                };
                if let Some(node) = node {
                    let id = self
                        .nodes
                        .borrow()
                        .by_handle
                        .get(&node)
                        .copied()
                        .ok_or("unregistered native node")?;
                    return Ok(id.into());
                }
            }
            ("getTextContent", [node]) => {
                let registry = b.registry.borrow();
                return Ok(registry
                    .dom_handle()
                    .text_content(registry.native(self.handle(node)?)?)
                    .into());
            }
            ("precedes", [a, c]) => {
                return Ok(b.host.precedes(self.native(a)?, self.native(c)?).into());
            }
            ("focus", [node] | [node, _]) => {
                let reveal = args
                    .get(1)
                    .filter(|v| !v.is_null())
                    .map(boolean)
                    .transpose()?
                    .unwrap_or(false);
                b.enter_if_turn_active();
                b.host.focus_with_reveal(self.native(node)?, reveal);
            }
            ("getWindowRect", [node]) => {
                if let Some(bounds) = b.host.window_box(self.native(node)?) {
                    let scale = f64::from(b.host.scale());
                    if !scale.is_finite() || scale <= 0.0 {
                        return Err("invalid native window scale".into());
                    }
                    let [x, y, width, height] = [
                        bounds.origin.x.0,
                        bounds.origin.y.0,
                        bounds.size.width.0,
                        bounds.size.height.0,
                    ]
                    .map(|v| f64::from(v) / scale);
                    if ![x, y, width, height].iter().all(|v| v.is_finite()) {
                        return Err("invalid native window bounds".into());
                    }
                    return Ok(json!({"x": x, "y": y, "width": width, "height": height}));
                }
            }
            ("isAnimating", [node]) => {
                return Ok((b.host.running_animations(self.native(node)?) != 0).into());
            }
            ("getReducedMotion", []) => return Ok(b.reduced_motion.get().into()),
            ("getCapsLock", []) => return Ok(b.caps_lock().into()),
            ("getBackgroundBlurSupported", []) => {
                return Ok(b.background_blur_mode.get().is_supported().into());
            }
            ("getBackgroundBlurMode", []) => {
                return Ok(b.background_blur_mode.get().as_str().into());
            }
            ("installStylesheet", [key, css] | [key, css, _]) => {
                self.creating()?;
                if let Some(target) = args.get(2).filter(|v| !v.is_null()) {
                    let registry = b.registry.borrow();
                    let target = self.handle(target)?;
                    registry.native(target)?;
                    if !registry.attached(target.token()) {
                        return Err("native stylesheet target is detached".into());
                    }
                }
                let key = self.stylesheet_name(string(key)?)?;
                let css = string(css)?;
                b.enter_if_turn_active();
                let mut sheets = b.stylesheets.borrow_mut();
                let old = sheets.iter_mut().find(|(name, _)| name == &key);
                if old.as_ref().is_some_and(|(_, old)| old == css) {
                    return Ok(Value::Null);
                }
                zgui_static_core::audit_stylesheet_image_urls(css)?;
                zgui_style::preflight_stylesheet(css)
                    .map_err(|details| format!("stylesheet {key} rejected: {details:?}"))?;
                if let Some((_, old)) = old {
                    css.clone_into(old);
                } else {
                    sheets.push((key.clone(), css.to_owned()));
                }
                drop(sheets);
                b.stylesheets_revision
                    .set(b.stylesheets_revision.get().wrapping_add(1));
                if !b.stylesheet_install_deferred.get() {
                    b.host.install_stylesheet(&key, css);
                }
            }
            ("removeStylesheet", [key]) => {
                let key = self.stylesheet_name(string(key)?)?;
                b.enter_if_turn_active();
                let index = b
                    .stylesheets
                    .borrow()
                    .iter()
                    .position(|(name, _)| name == &key);
                if let Some(index) = index {
                    b.stylesheets.borrow_mut().remove(index);
                    b.stylesheets_revision
                        .set(b.stylesheets_revision.get().wrapping_add(1));
                    b.host.remove_stylesheet(&key);
                }
            }
            _ => {
                return Err(format!(
                    "unsupported Ibex native operation or arguments: {op} ({} arguments)",
                    args.len()
                )
                .into());
            }
        }
        Ok(Value::Null)
    }

    fn stylesheet_name(&self, key: &str) -> Result<String> {
        if key.is_empty()
            || key.len() > 128
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
        {
            return Err("invalid native stylesheet name".into());
        }
        Ok(format!(
            "{}{key}",
            self.bridge.registry.borrow().stylesheet_prefix()
        ))
    }
}

fn string(v: &Value) -> Result<&str> {
    v.as_str().ok_or_else(|| "expected a string".into())
}
fn boolean(v: &Value) -> Result<bool> {
    v.as_bool().ok_or_else(|| "expected a boolean".into())
}
fn uint(v: &Value) -> Result<u32> {
    v.as_u64()
        .and_then(|n| n.try_into().ok())
        .ok_or_else(|| "expected an unsigned 32-bit integer".into())
}
