//! Decode bounded popup requests independently of any live native surface.
use js_runtime::{
    JsResult, PendingException,
    v8::{self, Function, Global, Local, Object, PinScope, Value},
    v8_helpers::{get_prop, throw_range_error, throw_reference_error, throw_type_error},
};
use std::{cell::Cell, collections::{BTreeMap, VecDeque}, ops::RangeInclusive, rc::Rc};
use zgui::{geom::{Css, CssPx, Edges, Point, Rect, Size}, platform::{Anchor, Constrain, InputSerial, PopupPlacement, SurfaceId}, runtime::Window, view::DocumentId};
use zgui_dom::NodeKey;

use super::{DesiredBlur, DesiredInput, Lifecycle, MAX_LAYERS, Shell, call, function, host_method, layer_id, number, number_prop, object, owner, resolve_region_node, string, valid_name};

/// A named popup and its parent-independent configuration.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PopupSpec {
    pub(crate) name: String,
    pub(crate) parent: String,
    geometry: PopupGeometry,
    pub(crate) input: DesiredInput,
    pub(crate) blur: DesiredBlur,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PopupHeight {
    Fixed(CssPx),
    Auto { min: CssPx, max: CssPx },
}

#[derive(Clone, Debug, PartialEq)]
enum PopupAnchor {
    Rect(Rect<CssPx, Css>),
    Node(Rc<NodeAnchor>),
}

type AnchorRect = Rect<CssPx, Css>;

struct NodeAnchor {
    document: DocumentId,
    node: NodeKey,
    rect: Rc<Cell<Option<AnchorRect>>>,
    changed: Rc<dyn Fn(Option<AnchorRect>)>,
}

impl std::fmt::Debug for NodeAnchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeAnchor").field("document", &self.document).field("node", &self.node).finish_non_exhaustive()
    }
}

impl PartialEq for NodeAnchor {
    fn eq(&self, other: &Self) -> bool {
        self.document == other.document && self.node == other.node
    }
}

#[derive(Clone, Debug, PartialEq)]
struct PopupGeometry {
    width: CssPx,
    height: PopupHeight,
    anchor_target: PopupAnchor,
    anchor: Anchor,
    gravity: Anchor,
    offset: Point<CssPx, Css>,
    constrain: Constrain,
    grab: bool,
    reactive: bool,
    geometry_insets: Edges<CssPx>,
}

impl PopupSpec {
    /// Requested visual extent in logical pixels (uses `max_height` as initial budget for auto-height).
    #[must_use]
    pub(crate) fn size(&self) -> Size<CssPx, Css> {
        let height = match self.geometry.height {
            PopupHeight::Fixed(height) => height,
            PopupHeight::Auto { max, .. } => max,
        };
        Size::new(self.geometry.width, height)
    }

    /// Validated outer drawable bleed around the visual popup geometry, in CSS pixels.
    #[must_use]
    pub(crate) fn geometry_insets(&self) -> Edges<CssPx> {
        self.geometry.geometry_insets
    }

    /// Whether this popup sizes its height from its laid-out content.
    #[must_use]
    pub(crate) fn is_auto_height(&self) -> bool {
        matches!(self.geometry.height, PopupHeight::Auto { .. })
    }

    /// Whether two popup specs share identical placement and size geometry.
    #[must_use]
    pub(crate) fn geometry_eq(&self, other: &Self) -> bool {
        self.geometry == other.geometry
    }

    /// Whether this popup requested a seat grab on open.
    #[must_use]
    pub(crate) fn wants_grab(&self) -> bool {
        self.geometry.grab
    }

    /// Binds this request's anchor to its exact mounted parent and obtains its last visible bounds.
    pub(crate) fn resolve_anchor(&self, parent_window: &mut Window) -> Option<AnchorRect> {
        match &self.geometry.anchor_target {
            PopupAnchor::Rect(rect) => Some(*rect),
            PopupAnchor::Node(anchor) if parent_window.document_id() == anchor.document => {
                parent_window.watch_popup_anchor(anchor.node, &anchor.changed);
                anchor.rect.get()
            }
            PopupAnchor::Node(_) => None,
        }
    }

    /// Native auto-height policy for the runtime, if `height: "auto"` is active.
    #[must_use]
    pub(crate) fn auto_height(&self, placement: &PopupPlacement) -> Option<zgui::runtime::PopupAutoHeight> {
        let PopupHeight::Auto { min, max } = self.geometry.height else {
            return None;
        };
        Some(zgui::runtime::PopupAutoHeight {
            placement: placement.clone(),
            width: self.geometry.width,
            min_height: min,
            max_height: max,
        })
    }

    /// Resolve the placement against a live parent in the same generation.
    #[must_use]
    pub(crate) fn placement(&self, parent: SurfaceId, grab: Option<InputSerial>, anchor_rect: AnchorRect) -> PopupPlacement {
        let PopupGeometry { anchor, gravity, offset, constrain, reactive, geometry_insets, .. } = self.geometry;
        PopupPlacement { parent, anchor_rect, anchor, gravity, offset, constrain, grab, reactive, geometry_insets }
    }
}

pub(super) struct WantedPopup {
    pub(super) spec: PopupSpec,
    pub(super) attach: Global<Function>,
    dismiss: Global<Function>,
}

impl Shell {
    fn node_anchor<'s>(
        self: &Rc<Self>,
        s: &mut PinScope<'s, '_>,
        parent: &str,
        raw: Local<'s, Value>,
    ) -> JsResult<PopupAnchor> {
        let target = self.named_surface(parent).and_then(|id| self.blur_target(id)).ok_or_else(|| {
            throw_reference_error(s, "popup anchorNode requires a mounted parent surface")
        })?;
        let node = resolve_region_node(s, raw, &target)?;
        // Placement edits must not make a mounted anchor appear to disappear. An observer
        // belongs to the node in its document, not to a particular popup configuration.
        for popup in self.popups.borrow().values() {
            if let PopupAnchor::Node(anchor) = &popup.spec.geometry.anchor_target
                && anchor.document == target.document && anchor.node == node
            {
                return Ok(PopupAnchor::Node(Rc::clone(anchor)));
            }
        }
        let rect = Rc::new(Cell::new(None));
        let output = Rc::clone(&rect);
        let owner = Rc::downgrade(self);
        let changed = Rc::new(move |next| {
            if output.replace(next) != next
                && let Some(shell) = owner.upgrade()
            {
                shell.anchor_changed();
            }
        });
        Ok(PopupAnchor::Node(Rc::new(NodeAnchor { document: target.document, node, rect, changed })))
    }

    /// Snapshot desired popups while resolving their named live parents.
    #[must_use]
    pub(crate) fn popup_specs(&self) -> VecDeque<(u32, PopupSpec)> {
        self.popups.borrow().iter().map(|(&id, popup)| (id, popup.spec.clone())).collect()
    }

    /// Whether the owner still wants this popup, including a dormant request.
    #[must_use]
    pub(crate) fn owns_popup(&self, id: u32) -> bool { self.popups.borrow().contains_key(&id) }

    /// Invoke the dismissal handler only if its owning declaration still exists.
    pub(crate) fn dispatch_popup_dismiss(&self, s: &mut PinScope<'_, '_>, id: u32) -> JsResult<()> {
        let callback = self.popups.borrow().get(&id).map(|popup| Local::new(s, &popup.dismiss));
        if let Some(callback) = callback { call(s, callback, &[])?; }
        Ok(())
    }

    pub(super) fn install_popup<'s>(self: &Rc<Self>, s: &mut PinScope<'s, '_>, api: Local<'s, Object>) -> JsResult<()> {
        let weak = Rc::downgrade(self);
        host_method(s, api, "openPopup", move |s, args, mut rv| {
            let shell = owner(&weak, s)?;
            shell.require_authority(s)?;
            shell.require_creation(s)?;
            let name = popup_name(s, args.get(0))?;
            let (parent, geometry) = parse(s, args.get(1), &shell)?;
            let acyclic = check_acyclic_parent(&shell.popups.borrow(), &name, &parent);
            acyclic.map_err(|message| throw_type_error(s, message))?;
            let spec = PopupSpec { name, parent, geometry, input: DesiredInput::default(), blur: DesiredBlur::None };
            let attach = function(s, args.get(2), "popup content must be a function")?;
            let dismiss = function(s, args.get(3), "popup dismissal handler must be a function")?;
            if shell.layers.borrow().len() + shell.popups.borrow().len() + shell.windows.borrow().len() >= MAX_LAYERS {
                return Err(throw_range_error(s, "shell surface limit reached"));
            }
            if shell.name_is_taken(&spec.name) { return Err(duplicate_name(s)); }
            let id = shell.id(s)?;
            shell.popups.borrow_mut().insert(id, WantedPopup { spec, attach: Global::new(s, attach), dismiss: Global::new(s, dismiss) });
            shell.changed();
            rv.set(v8::Integer::new_from_unsigned(s, id).into());
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "updatePopup", move |s, args, _| {
            let shell = owner(&weak, s)?;
            shell.require_authority(s)?;
            shell.require_active(s)?;
            let id = layer_id(s, args.get(0))?;
            let (parent, geometry) = parse(s, args.get(1), &shell)?;
            let mut popups = shell.popups.borrow_mut();
            let Some(popup) = popups.get_mut(&id) else {
                drop(popups);
                return Err(throw_reference_error(s, "popup is no longer owned"));
            };
            if popup.spec.parent != parent {
                let error = check_acyclic_parent(&popups, &popups[&id].spec.name, &parent)
                    .err().unwrap_or("changing a popup parent requires a new shell surface");
                drop(popups);
                return Err(throw_type_error(s, error));
            }
            if popup.spec.geometry != geometry {
                popup.spec.geometry = geometry;
                drop(popups);
                shell.changed();
            }
            Ok(())
        })?;
        let weak = Rc::downgrade(self);
        host_method(s, api, "closePopup", move |s, args, _| {
            let shell = owner(&weak, s)?;
            shell.require_authority(s)?;
            if shell.life.get() != Lifecycle::Stopping { shell.require_active(s)?; }
            let id = layer_id(s, args.get(0))?;
            if shell.popups.borrow_mut().remove(&id).is_some() { shell.changed(); }
            Ok(())
        })
    }
}

fn check_acyclic_parent(popups: &BTreeMap<u32, WantedPopup>, name: &str, parent: &str) -> Result<(), &'static str> {
    if name == parent { return Err("a popup cannot parent itself"); }
    let mut ancestor = parent;
    while let Some(popup) = popups.values().find(|popup| popup.spec.name == ancestor) {
        ancestor = &popup.spec.parent;
        // Check the name even if its declaration is still missing.
        if ancestor == name { return Err("popup parent chain contains a cycle"); }
    }
    Ok(())
}

pub(super) fn duplicate_name(s: &mut PinScope<'_, '_>) -> PendingException {
    throw_type_error(s, "duplicate shell surface name")
}

fn popup_name(s: &mut PinScope<'_, '_>, value: Local<'_, Value>) -> JsResult<String> {
    let name = string(s, value, "popup surface name")?;
    if name == "main" || !valid_name(&name) { return Err(throw_type_error(s, "invalid or reserved popup surface name")); }
    Ok(name)
}

fn parse<'s>(s: &mut PinScope<'s, '_>, data: Local<'s, Value>, shell: &Rc<Shell>) -> JsResult<(String, PopupGeometry)> {
    let data = object(s, data, "popup placement requires an object")?;
    let parent = get_prop(s, data, "parent")?;
    let parent = popup_name(s, parent)?;
    let rect = get_prop(s, data, "anchorRect")?;
    let anchor_target = if rect.is_undefined() {
        let raw = get_prop(s, data, "anchorNode")?;
        shell.node_anchor(s, &parent, raw)?
    } else {
        let rect = object(s, rect, "popup anchorRect must be an object")?;
        PopupAnchor::Rect(Rect::new(
            position(s, rect)?,
            Size::new(
                css(s, rect, "width", f64::from(f32::MIN_POSITIVE)..=MAX_EXACT_CSS)?,
                css(s, rect, "height", f64::from(f32::MIN_POSITIVE)..=MAX_EXACT_CSS)?,
            ),
        ))
    };
    let offset = get_prop(s, data, "offset")?;
    let offset = object(s, offset, "popup offset must be an object")?;
    let width = css(s, data, "width", 1.0..=MAX_POPUP_EXTENT)?;
    let height = parse_height(s, data)?;
    let geometry_insets = parse_geometry_insets(s, data)?;
    let budget_height = match height {
        PopupHeight::Fixed(value) => f64::from(value.0),
        PopupHeight::Auto { max, .. } => f64::from(max.0),
    };
    let expanded_width =
        f64::from(width.0) + f64::from(geometry_insets.left.0) + f64::from(geometry_insets.right.0);
    let expanded_height =
        budget_height + f64::from(geometry_insets.top.0) + f64::from(geometry_insets.bottom.0);
    if expanded_width > MAX_POPUP_EXTENT || expanded_height > MAX_POPUP_EXTENT {
        return Err(throw_range_error(
            s,
            "popup expanded logical extent with geometryInsets exceeds 16384 CSS pixels",
        ));
    }
    Ok((parent, PopupGeometry {
        width,
        height,
        anchor_target,
        anchor: anchor(s, data, "anchor")?, gravity: anchor(s, data, "gravity")?,
        offset: position(s, offset)?,
        constrain: Constrain { slide: flag(s, data, "slide")?, flip: flag(s, data, "flip")?, resize: flag(s, data, "resize")? },
        grab: flag(s, data, "grab")?, reactive: flag(s, data, "reactive")?,
        geometry_insets,
    }))
}

const MAX_POPUP_EXTENT: f64 = 16_384.0;
const DEFAULT_MIN_AUTO_HEIGHT: f64 = 1.0;
const DEFAULT_MAX_AUTO_HEIGHT: f64 = 600.0;

fn position<'s>(s: &mut PinScope<'s, '_>, value: Local<'s, Object>) -> JsResult<Point<CssPx, Css>> {
    Ok(Point::new(
        css(s, value, "x", -MAX_EXACT_CSS..=MAX_EXACT_CSS)?,
        css(s, value, "y", -MAX_EXACT_CSS..=MAX_EXACT_CSS)?,
    ))
}

fn parse_geometry_insets<'s>(s: &mut PinScope<'s, '_>, data: Local<'s, Object>) -> JsResult<Edges<CssPx>> {
    let raw = get_prop(s, data, "geometryInsets")?;
    if raw.is_undefined() || raw.is_null() {
        return Ok(Edges::new(CssPx(0.0), CssPx(0.0), CssPx(0.0), CssPx(0.0)));
    }
    if raw.is_array() {
        return Err(throw_type_error(s, "popup geometryInsets must be an object"));
    }
    let obj = object(s, raw, "popup geometryInsets must be an object")?;
    let mut edge = |side: &str| -> JsResult<CssPx> {
        let value = get_prop(s, obj, side)?;
        if value.is_undefined() {
            return Ok(CssPx(0.0));
        }
        let value = number(s, value, &format!("geometryInsets.{side}"))?;
        if !(0.0..=MAX_POPUP_EXTENT).contains(&value) || value.fract() != 0.0 {
            return Err(throw_range_error(
                s,
                &format!("popup geometryInsets.{side} must be a nonnegative whole CSS pixel integer"),
            ));
        }
        Ok(CssPx(value as f32))
    };
    Ok(Edges::new(edge("top")?, edge("right")?, edge("bottom")?, edge("left")?))
}

fn parse_height<'s>(s: &mut PinScope<'s, '_>, data: Local<'s, Object>) -> JsResult<PopupHeight> {
    let raw = get_prop(s, data, "height")?;
    let min = optional_css(s, data, "minHeight", 1.0..=16_384.0)?;
    let max = optional_css(s, data, "maxHeight", 1.0..=16_384.0)?;
    if raw.is_undefined() || raw.is_null() {
        return auto_height_bounds(s, min, max);
    }
    if let Ok(text) = Local::<v8::String>::try_from(raw) {
        if text.to_rust_string_lossy(s) == "auto" {
            return auto_height_bounds(s, min, max);
        }
        return Err(throw_type_error(s, "popup height must be a number or \"auto\""));
    }
    let value = number(s, raw, "height")?;
    if !(1.0..=16_384.0).contains(&value) {
        return Err(throw_range_error(s, "popup height out of range"));
    }
    if let (Some(min), Some(max)) = (min, max)
        && min.0 > max.0
    {
        return Err(throw_range_error(s, "popup minHeight cannot exceed maxHeight"));
    }
    Ok(PopupHeight::Fixed(CssPx(value as f32)))
}

fn auto_height_bounds(
    s: &mut PinScope<'_, '_>,
    min: Option<CssPx>,
    max: Option<CssPx>,
) -> JsResult<PopupHeight> {
    let min = min.unwrap_or(CssPx(DEFAULT_MIN_AUTO_HEIGHT as f32));
    let max = max.unwrap_or(CssPx(DEFAULT_MAX_AUTO_HEIGHT as f32));
    if min.0 > max.0 {
        return Err(throw_range_error(s, "popup minHeight cannot exceed maxHeight"));
    }
    Ok(PopupHeight::Auto { min, max })
}

fn optional_css<'s>(
    s: &mut PinScope<'s, '_>,
    data: Local<'s, Object>,
    key: &str,
    range: RangeInclusive<f64>,
) -> JsResult<Option<CssPx>> {
    let raw = get_prop(s, data, key)?;
    if raw.is_undefined() || raw.is_null() {
        return Ok(None);
    }
    let value = number(s, raw, key)?;
    if !range.contains(&value) {
        return Err(throw_range_error(s, &format!("popup {key} out of range")));
    }
    Ok(Some(CssPx(value as f32)))
}

const MAX_EXACT_CSS: f64 = 16_777_216.0;

fn css<'s>(s: &mut PinScope<'s, '_>, data: Local<'s, Object>, key: &str, range: RangeInclusive<f64>) -> JsResult<CssPx> {
    let value = number_prop(s, data, key, key)?;
    if !range.contains(&value) { return Err(throw_range_error(s, &format!("popup {key} out of range"))); }
    Ok(CssPx(value as f32))
}

fn flag<'s>(s: &mut PinScope<'s, '_>, data: Local<'s, Object>, key: &str) -> JsResult<bool> {
    let value = get_prop(s, data, key)?;
    Local::<v8::Boolean>::try_from(value).map(|v| v.is_true())
        .map_err(|_| throw_type_error(s, &format!("popup {key} must be a boolean")))
}

fn anchor<'s>(s: &mut PinScope<'s, '_>, data: Local<'s, Object>, key: &str) -> JsResult<Anchor> {
    let value = get_prop(s, data, key)?;
    Ok(match string(s, value, key)?.as_str() {
        "center" => Anchor::Center,
        "top" => Anchor::Top,
        "bottom" => Anchor::Bottom,
        "left" => Anchor::Left,
        "right" => Anchor::Right,
        "top-left" => Anchor::TopLeft,
        "top-right" => Anchor::TopRight,
        "bottom-left" => Anchor::BottomLeft,
        "bottom-right" => Anchor::BottomRight,
        _ => return Err(throw_type_error(s, &format!("invalid popup {key}"))),
    })
}
