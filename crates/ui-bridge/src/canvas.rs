//! Session-owned canvas handles, vector bindings, and JavaScript command decoding.

use std::{borrow::Cow, collections::HashMap, f64::consts::TAU};

use js_runtime::helpers::{
    get_prop, read_float32_array, set_readonly_prop, throw_range_error, throw_reference_error,
    throw_type_error, with_uint8_array,
};
use js_runtime::{Brand, JsResult, PendingException, js as engine, new_branded};
use zgui::{
    canvas::{Brush, CanvasToken, SceneHandle, Shape, ShapeBuilder, zgui_color::Color},
    scene::kurbo::{
        Affine, Arc, BezPath, Cap, Circle, Join, PathEl, Point, Rect, RoundedRect, Shape as _,
        Stroke,
    },
    view::{DomHandle, NodeId, PropKey, PropValue},
    vocab::prop::drawing,
};

use crate::js::{self, Array, L, Object, S, ToValue, Value, bounded_array_len, closure, index};
use crate::{Handle, UiBridge, host_error, owner};

// A scene holds native resources even when it is not bound to any node.
const MAX_SCENES: usize = 256;
// Bound per-update paint items and the allocation made from the command array.
const MAX_SHAPES: usize = 4096;
// Bound JS path decoding, even when a single command holds the entire path.
const MAX_PATH_SEGMENTS: usize = 16_384;
// Cap retained native geometry outside the JS heap, including generated path elements.
const MAX_RETAINED_SHAPES: usize = 8192;
const MAX_RETAINED_SEGMENTS: usize = 32_768;
// Bound gradient stop tables per brush, per update, and across retained scenes.
const MAX_GRADIENT_STOPS: usize = 64;
const MAX_UPDATE_GRADIENT_STOPS: usize = 4096;
const MAX_RETAINED_STOPS: usize = 16_384;
// Bound stroke dash patterns and their effective expansion along stroked geometry.
const MAX_DASH_PATTERN: usize = 32;
const MAX_DASH_SUBSEGMENTS: usize = 8192;
const MAX_UPDATE_DASH_SUBSEGMENTS: usize = 16_384;
// Use sub-unit curve error at normal scale; larger radii use a relative floor.
const PATH_TOLERANCE: f64 = 0.1;
// Leave room for view transforms and derived points in the painter's f32 coordinates.
const MAX_MAGNITUDE: f64 = 1.0e9;
// Maximum packed ZCV1 binary command buffer accepted per update (1 MiB).
const MAX_BINARY_CANVAS_BYTES: usize = 1024 * 1024;
const BINARY_MAGIC: &[u8; 4] = b"ZCV1";

struct CanvasLease {
    token: CanvasToken,
}

struct Scene {
    handle: SceneHandle,
    nodes: HashMap<Handle, NodeId>,
    shape_count: usize,
    segment_count: usize,
    stop_count: usize,
}

struct Geometry {
    shapes: Vec<Shape>,
    segments: usize,
    stops: usize,
}

pub(super) struct CanvasScenes {
    dom: DomHandle,
    scenes: HashMap<CanvasToken, Scene>,
    bindings: HashMap<Handle, CanvasToken>,
    retained_shapes: usize,
    retained_segments: usize,
    retained_stops: usize,
}

impl CanvasScenes {
    pub(super) fn new(dom: DomHandle) -> Self {
        Self {
            dom,
            scenes: HashMap::new(),
            bindings: HashMap::new(),
            retained_shapes: 0,
            retained_segments: 0,
            retained_stops: 0,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.scenes.len()
    }

    fn require_scene(&self, ctx: &mut S<'_, '_>, token: CanvasToken) -> JsResult<()> {
        if self.scenes.contains_key(&token) {
            Ok(())
        } else {
            Err(unknown_scene(ctx))
        }
    }

    fn bind(
        &mut self,
        ctx: &mut S<'_, '_>,
        node: Handle,
        native: NodeId,
        token: Option<CanvasToken>,
    ) -> JsResult<()> {
        if let Some(token) = token {
            self.require_scene(ctx, token)?;
        }
        if self.bindings.get(&node).copied() == token {
            return Ok(());
        }
        self.unlink(node);
        if let Some(token) = token {
            let scene = self.scenes.get_mut(&token).unwrap_or_else(|| {
                panic!("validated canvas is missing: token={token:?}, node={node:?}")
            });
            scene.nodes.insert(node, native);
            self.bindings.insert(node, token);
            write_revision(&self.dom, native, token, scene.handle.revision());
            write_view(&self.dom, native, scene.handle.view());
        } else {
            clear_binding(&self.dom, native);
        }
        Ok(())
    }

    fn update(
        &mut self,
        ctx: &mut S<'_, '_>,
        token: CanvasToken,
        geometry: Option<Geometry>,
        transform: Option<Affine>,
    ) -> JsResult<()> {
        let scene = self
            .scenes
            .get_mut(&token)
            .ok_or_else(|| unknown_scene(ctx))?;
        if let Some(Geometry {
            shapes,
            segments,
            stops,
        }) = geometry
        {
            let retained_shapes = self.retained_shapes - scene.shape_count + shapes.len();
            let retained_segments = self.retained_segments - scene.segment_count + segments;
            let retained_stops = self.retained_stops - scene.stop_count + stops;
            if retained_shapes > MAX_RETAINED_SHAPES
                || retained_segments > MAX_RETAINED_SEGMENTS
                || retained_stops > MAX_RETAINED_STOPS
            {
                return Err(throw_range_error(
                    ctx,
                    "retained canvas geometry limit reached",
                ));
            }
            self.retained_shapes = retained_shapes;
            self.retained_segments = retained_segments;
            self.retained_stops = retained_stops;
            scene.shape_count = shapes.len();
            scene.segment_count = segments;
            scene.stop_count = stops;
            scene.handle.edit(|canvas| canvas.replace(shapes));
            if !scene.nodes.is_empty() {
                let revision = scene.handle.revision();
                for &node in scene.nodes.values() {
                    write_revision(&self.dom, node, token, revision);
                }
            }
        }
        if let Some(transform) = transform
            && scene.handle.set_transform(transform)
            && !scene.nodes.is_empty()
        {
            let view = scene.handle.view();
            for &node in scene.nodes.values() {
                write_view(&self.dom, node, view);
            }
        }
        Ok(())
    }

    fn dispose(&mut self, token: CanvasToken) {
        if let Some(scene) = self.scenes.remove(&token) {
            self.retained_shapes -= scene.shape_count;
            self.retained_segments -= scene.segment_count;
            self.retained_stops -= scene.stop_count;
            for (handle, node) in scene.nodes {
                self.bindings.remove(&handle);
                clear_binding(&self.dom, node);
            }
        }
    }

    fn unlink(&mut self, node: Handle) {
        if let Some(token) = self.bindings.remove(&node) {
            self.scenes
                .get_mut(&token)
                .unwrap_or_else(|| {
                    panic!("bound vector has no live canvas: token={token:?}, node={node:?}")
                })
                .nodes
                .remove(&node);
        }
    }

    pub(super) fn remove_nodes(&mut self, nodes: &[Handle]) {
        for &node in nodes {
            self.unlink(node);
        }
    }

    pub(super) fn clear(&mut self) {
        self.bindings.clear();
        self.scenes.clear();
        self.retained_shapes = 0;
        self.retained_segments = 0;
        self.retained_stops = 0;
    }
}

fn write_revision(dom: &DomHandle, node: NodeId, token: CanvasToken, revision: u64) {
    dom.set_property(
        node,
        PropKey::new(drawing::CANVAS),
        PropValue::Integer(drawing::canvas_value(token.0, revision)),
    );
}

fn write_view(dom: &DomHandle, node: NodeId, view: u64) {
    // The DOM decodes this signed slot as u64; preserve every revision bit.
    dom.set_property(
        node,
        PropKey::new(drawing::CANVAS_VIEW),
        PropValue::Integer(i64::from_ne_bytes(view.to_ne_bytes())),
    );
}

fn clear_binding(dom: &DomHandle, node: NodeId) {
    dom.set_property(node, PropKey::new(drawing::CANVAS), PropValue::Unset);
    dom.set_property(node, PropKey::new(drawing::CANVAS_VIEW), PropValue::Unset);
}

fn unknown_scene(ctx: &mut S<'_, '_>) -> PendingException {
    throw_reference_error(
        ctx,
        "canvas scene does not belong to this session or is disposed",
    )
}

pub(super) fn bind<'js>(
    bridge: &UiBridge,
    ctx: &mut S<'js, '_>,
    node: Handle,
    value: Value<'js>,
) -> JsResult<()> {
    let native = {
        let registry = bridge.registry.borrow();
        registry
            .require_vector(node)
            .map_err(|error| host_error(ctx, error))?;
        registry
            .native(node)
            .map_err(|error| host_error(ctx, error))?
    };
    let token = if value.is_null() || value.is_undefined() {
        None
    } else {
        Some(
            js::brand_with_message::<CanvasLease>(
                ctx,
                value,
                Brand::CanvasLease,
                "canvas requires a native canvas scene",
            )?
            .token,
        )
    };
    bridge
        .canvas_scenes
        .borrow_mut()
        .bind(ctx, node, native, token)
}

pub(super) fn create<'js>(bridge: &UiBridge, ctx: &mut S<'js, '_>) -> JsResult<Object<'js>> {
    bridge.require_creation(ctx)?;
    if bridge.canvas_scenes.borrow().len() >= MAX_SCENES {
        return Err(throw_range_error(ctx, "native canvas scene limit reached"));
    }
    let handle = SceneHandle::new();
    let token = handle.token();
    if bridge.canvas_scenes.borrow().scenes.contains_key(&token) {
        return Err(throw_range_error(
            ctx,
            "native canvas scene token is already live",
        ));
    }
    let lease = new_branded(ctx, Brand::CanvasLease, CanvasLease { token })?;
    let update_owner = bridge.self_weak.clone();
    let update = closure(ctx, move |ctx, args| {
        let bridge = owner(&update_owner, ctx)?;
        bridge.record_bridge_call();
        bridge.require_turn(ctx)?;
        bridge.canvas_scenes.borrow().require_scene(ctx, token)?;
        // Getters may dispose the scene; update resolves the token again at commit.
        let geometry = parse_geometry(ctx, args.get(0))?;
        let transform = parse_transform(ctx, args.get(1))?;
        bridge
            .canvas_scenes
            .borrow_mut()
            .update(ctx, token, geometry, transform)
    })?;
    let dispose_owner = bridge.self_weak.clone();
    let dispose = closure(ctx, move |ctx, _| {
        if let Some(bridge) = dispose_owner.upgrade()
            && bridge.canvas_scenes.borrow().scenes.contains_key(&token)
        {
            bridge.record_bridge_call();
            bridge.require_turn(ctx)?;
            bridge.canvas_scenes.borrow_mut().dispose(token);
        }
        Ok(())
    })?;
    let token_value = token.0.to_value(ctx)?;
    set_readonly_prop(ctx, lease, "token", token_value)?;
    set_readonly_prop(ctx, lease, "update", update.into())?;
    set_readonly_prop(ctx, lease, "dispose", dispose.into())?;
    bridge.canvas_scenes.borrow_mut().scenes.insert(
        token,
        Scene {
            handle,
            nodes: HashMap::new(),
            shape_count: 0,
            segment_count: 0,
            stop_count: 0,
        },
    );
    Ok(lease)
}

struct ParseBudget {
    segments_left: usize,
    stops_left: usize,
    dashes_left: usize,
}

struct ParsedShape {
    shape: Shape,
    segments: usize,
    stops: usize,
}

fn parse_geometry<'js>(ctx: &mut S<'js, '_>, value: Value<'js>) -> JsResult<Option<Geometry>> {
    if value.is_null() {
        return Ok(None);
    }
    if let Ok(view) = L::<engine::Uint8Array>::try_from(value) {
        let geometry = with_uint8_array(
            ctx,
            view,
            MAX_BINARY_CANVAS_BYTES,
            "canvas binary command",
            |bytes| Ok(parse_binary_geometry(bytes)),
        )?;
        return geometry.map(Some).map_err(|error| error.throw(ctx));
    }
    let array = Array::try_from(value).map_err(|_| {
        throw_type_error(ctx, "canvas commands must be an array, Uint8Array, or null")
    })?;
    let len = bounded_array_len(ctx, array, MAX_SHAPES, "too many canvas commands")?;
    let mut shapes = Vec::with_capacity(len as usize);
    let mut segments = 0usize;
    let mut stops = 0usize;
    let mut budget = ParseBudget {
        segments_left: MAX_PATH_SEGMENTS,
        stops_left: MAX_UPDATE_GRADIENT_STOPS,
        dashes_left: MAX_UPDATE_DASH_SUBSEGMENTS,
    };
    for i in 0..len {
        let value = index(ctx, array, i)?;
        let command = js::object(ctx, value, "canvas command must be an object")?;
        let parsed = parse_shape(ctx, command, &mut budget)?;
        segments = segments.saturating_add(parsed.segments);
        stops = stops.saturating_add(parsed.stops);
        shapes.push(parsed.shape);
    }
    Ok(Some(Geometry {
        shapes,
        segments,
        stops,
    }))
}

type BinaryResult<T> = Result<T, BinaryError>;

enum BinaryError {
    Type(Cow<'static, str>),
    Range(Cow<'static, str>),
}

impl BinaryError {
    fn type_error(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Type(message.into())
    }
    fn range_error(message: impl Into<Cow<'static, str>>) -> Self {
        Self::Range(message.into())
    }

    fn throw(self, ctx: &mut S<'_, '_>) -> PendingException {
        match self {
            Self::Type(message) => throw_type_error(ctx, &message),
            Self::Range(message) => throw_range_error(ctx, &message),
        }
    }
}

struct BinCursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> BinCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn take(&mut self, n: usize) -> BinaryResult<&'a [u8]> {
        let end = self
            .offset
            .checked_add(n)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(|| BinaryError::type_error("truncated binary canvas command buffer"))?;
        let slice = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn u8(&mut self) -> BinaryResult<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> BinaryResult<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn f32(&mut self, field: &str) -> BinaryResult<f64> {
        let b = self.take(4)?;
        let v = f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        if !v.is_finite() || v.abs() > MAX_MAGNITUDE {
            return Err(BinaryError::type_error(format!(
                "canvas {field} must be a finite number with magnitude at most {MAX_MAGNITUDE}"
            )));
        }
        Ok(v)
    }

    fn pos_f32(&mut self, field: &str) -> BinaryResult<f64> {
        let v = self.f32(field)?;
        if v > 0.0 {
            Ok(v)
        } else {
            Err(BinaryError::range_error(format!(
                "canvas {field} must be positive"
            )))
        }
    }

    fn color(&mut self) -> BinaryResult<Color> {
        let b = self.take(4)?;
        Ok(Color::srgb_u8(b[0], b[1], b[2], b[3]))
    }

    fn brush(&mut self, stops_left: &mut usize) -> BinaryResult<(Brush, usize)> {
        let kind = self.u8()?;
        match kind {
            0 => Ok((Brush::Solid(self.color()?), 0)),
            1 | 2 => {
                let repeating = self.u8()? != 0;
                let count = usize::from(self.u8()?);
                if count < 2 {
                    return Err(BinaryError::range_error(
                        "canvas gradient requires at least two stops",
                    ));
                }
                if count > MAX_GRADIENT_STOPS {
                    return Err(BinaryError::range_error(
                        "canvas gradient has too many stops",
                    ));
                }
                if count > *stops_left {
                    return Err(BinaryError::range_error(
                        "too many canvas gradient stops in update",
                    ));
                }
                *stops_left -= count;
                let (p0, p1, p2, p3) = (
                    self.f32("gradient")?,
                    self.f32("gradient")?,
                    if kind == 2 {
                        self.pos_f32("radiusX")?
                    } else {
                        self.f32("gradient")?
                    },
                    if kind == 2 {
                        self.pos_f32("radiusY")?
                    } else {
                        self.f32("gradient")?
                    },
                );
                let mut stops = Vec::with_capacity(count);
                let mut prev_offset = -1.0f64;
                for _ in 0..count {
                    let offset = self.f32("gradient stop offset")?;
                    if !(0.0..=1.0).contains(&offset) {
                        return Err(BinaryError::range_error(
                            "canvas gradient stop offset must be between 0 and 1",
                        ));
                    }
                    if offset < prev_offset {
                        return Err(BinaryError::range_error(
                            "canvas gradient stop offsets must be in non-decreasing order",
                        ));
                    }
                    prev_offset = offset;
                    let color = self.color()?;
                    stops.push((offset as f32, color));
                }
                let brush = if kind == 1 {
                    Brush::Linear {
                        start: Point::new(p0, p1),
                        end: Point::new(p2, p3),
                        stops,
                        repeating,
                    }
                } else {
                    Brush::Radial {
                        center: Point::new(p0, p1),
                        radius_x: p2,
                        radius_y: p3,
                        stops,
                        repeating,
                    }
                };
                Ok((brush, count))
            }
            _ => Err(BinaryError::type_error(
                "unsupported binary canvas brush kind",
            )),
        }
    }
}

fn parse_binary_geometry(bytes: &[u8]) -> BinaryResult<Geometry> {
    let mut cur = BinCursor::new(bytes);
    if cur.take(4)? != BINARY_MAGIC {
        return Err(BinaryError::type_error(
            "binary canvas buffer must start with ZCV1 magic",
        ));
    }
    let count = cur.u32()? as usize;
    if count > MAX_SHAPES {
        return Err(BinaryError::range_error("too many canvas commands"));
    }
    let mut shapes = Vec::with_capacity(count);
    let mut segments = 0usize;
    let mut stops = 0usize;
    let mut budget = ParseBudget {
        segments_left: MAX_PATH_SEGMENTS,
        stops_left: MAX_UPDATE_GRADIENT_STOPS,
        dashes_left: MAX_UPDATE_DASH_SUBSEGMENTS,
    };
    for _ in 0..count {
        let kind = cur.u8()?;
        let flags = cur.u8()?;
        let has_fill = (flags & 0x01) != 0;
        let has_stroke = (flags & 0x02) != 0;
        let has_dash = (flags & 0x04) != 0;
        if !has_fill && !has_stroke {
            return Err(BinaryError::type_error(
                "canvas command requires a fill or stroke",
            ));
        }
        let path = match kind {
            0 => {
                let x = cur.f32("x")?;
                let y = cur.f32("y")?;
                let w = cur.pos_f32("width")?;
                let h = cur.pos_f32("height")?;
                Rect::from_origin_size((x, y), (w, h)).to_path(PATH_TOLERANCE)
            }
            1 => {
                let x = cur.f32("x")?;
                let y = cur.f32("y")?;
                let w = cur.pos_f32("width")?;
                let h = cur.pos_f32("height")?;
                let r = cur.pos_f32("radius")?.min(w.min(h) * 0.5);
                RoundedRect::from_rect(Rect::from_origin_size((x, y), (w, h)), r)
                    .to_path(curve_tolerance(r))
            }
            2 => {
                let x = cur.f32("x")?;
                let y = cur.f32("y")?;
                let r = cur.pos_f32("radius")?;
                Circle::new((x, y), r).to_path(curve_tolerance(r))
            }
            3 => {
                let x = cur.f32("x")?;
                let y = cur.f32("y")?;
                let r = cur.pos_f32("radius")?;
                let start = cur.f32("startAngle")?.rem_euclid(TAU);
                let sweep = cur.f32("sweepAngle")?;
                if sweep == 0.0 || sweep.abs() > TAU {
                    return Err(BinaryError::range_error(
                        "canvas arc sweep must be nonzero and at most one turn",
                    ));
                }
                let mut path =
                    Arc::new((x, y), (r, r), start, sweep, 0.0).to_path(curve_tolerance(r));
                if sweep.abs() == TAU {
                    path.close_path();
                }
                path
            }
            4 => {
                let seg_count = cur.u32()? as usize;
                if seg_count == 0 {
                    return Err(BinaryError::type_error(
                        "canvas path requires a moveTo segment",
                    ));
                }
                if seg_count > budget.segments_left {
                    return Err(BinaryError::range_error("too many canvas path segments"));
                }
                budget.segments_left -= seg_count;
                let mut elements = Vec::with_capacity(seg_count);
                let mut open = false;
                for _ in 0..seg_count {
                    let op = cur.u8()?;
                    let el = match op {
                        0 => {
                            open = true;
                            PathEl::MoveTo(Point::new(cur.f32("x")?, cur.f32("y")?))
                        }
                        _ if !open => {
                            return Err(BinaryError::type_error(
                                "canvas subpath must begin with moveTo",
                            ));
                        }
                        1 => PathEl::LineTo(Point::new(cur.f32("x")?, cur.f32("y")?)),
                        2 => PathEl::QuadTo(
                            Point::new(cur.f32("cx")?, cur.f32("cy")?),
                            Point::new(cur.f32("x")?, cur.f32("y")?),
                        ),
                        3 => PathEl::CurveTo(
                            Point::new(cur.f32("c1x")?, cur.f32("c1y")?),
                            Point::new(cur.f32("c2x")?, cur.f32("c2y")?),
                            Point::new(cur.f32("x")?, cur.f32("y")?),
                        ),
                        4 => {
                            open = false;
                            PathEl::ClosePath
                        }
                        _ => {
                            return Err(BinaryError::type_error(
                                "unsupported canvas path segment kind",
                            ));
                        }
                    };
                    elements.push(el);
                }
                BezPath::from_vec(elements)
            }
            _ => {
                return Err(BinaryError::type_error("unsupported canvas command kind"));
            }
        };
        let base_segments = path.elements().len();
        let fill_brush = if has_fill {
            let (b, count) = cur.brush(&mut budget.stops_left)?;
            stops += count;
            Some(b)
        } else {
            None
        };
        let mut dash_segments = 0usize;
        let stroke_spec = if has_stroke {
            let width = cur.pos_f32("width")?;
            let cap = match (flags >> 3) & 0x03 {
                0 => Cap::Butt,
                1 => Cap::Round,
                2 => Cap::Square,
                _ => {
                    return Err(BinaryError::type_error(
                        "canvas stroke lineCap must be \"butt\", \"round\", or \"square\"",
                    ));
                }
            };
            let join = match (flags >> 5) & 0x03 {
                0 => Join::Miter,
                1 => Join::Round,
                2 => Join::Bevel,
                _ => {
                    return Err(BinaryError::type_error(
                        "canvas stroke lineJoin must be \"miter\", \"round\", or \"bevel\"",
                    ));
                }
            };
            let mut style = Stroke::new(width).with_caps(cap).with_join(join);
            let (stroke_brush, count) = cur.brush(&mut budget.stops_left)?;
            stops += count;
            if has_dash {
                let offset = cur.f32("lineDashOffset")?;
                let dash_len = usize::from(cur.u8()?);
                if dash_len > MAX_DASH_PATTERN {
                    return Err(BinaryError::range_error(
                        "canvas stroke lineDash pattern is too long",
                    ));
                }
                let mut pattern = Vec::with_capacity(dash_len);
                let mut period = 0.0f64;
                for _ in 0..dash_len {
                    let v = cur.f32("lineDash")?;
                    if v < 0.0 {
                        return Err(BinaryError::range_error(
                            "canvas stroke lineDash lengths must be non-negative",
                        ));
                    }
                    period += v;
                    pattern.push(v);
                }
                if !pattern.is_empty() && period > 0.0 {
                    let path_len = path_length_upper_bound(&path);
                    let cycles = (path_len / period).ceil();
                    let expanded = (cycles * pattern.len() as f64).min(usize::MAX as f64) as usize;
                    if expanded > MAX_DASH_SUBSEGMENTS || expanded > budget.dashes_left {
                        return Err(BinaryError::range_error(
                            "canvas stroke lineDash expands into too many subsegments",
                        ));
                    }
                    budget.dashes_left -= expanded;
                    dash_segments = expanded;
                    let repeat_period = if pattern.len().is_multiple_of(2) {
                        period
                    } else {
                        period * 2.0
                    };
                    let norm = if repeat_period.is_finite() && repeat_period > 0.0 {
                        offset.rem_euclid(repeat_period)
                    } else {
                        0.0
                    };
                    style = style.with_dashes(norm, pattern);
                }
            }
            Some((stroke_brush, style))
        } else {
            None
        };
        let mut builder = ShapeBuilder::new(path);
        if let Some(fill_brush) = fill_brush {
            builder = builder.fill(fill_brush);
        }
        if let Some((stroke_brush, style)) = stroke_spec {
            builder = builder.stroke_styled(stroke_brush, style);
        }
        segments = segments.saturating_add(base_segments.saturating_add(dash_segments));
        shapes.push(builder.build());
    }
    if cur.offset != bytes.len() {
        return Err(BinaryError::type_error(
            "trailing bytes in binary canvas command buffer",
        ));
    }
    Ok(Geometry {
        shapes,
        segments,
        stops,
    })
}

fn parse_shape<'js>(
    ctx: &mut S<'js, '_>,
    command: Object<'js>,
    budget: &mut ParseBudget,
) -> JsResult<ParsedShape> {
    let fill = get_prop(ctx, command, "fill")?;
    let stroke = get_prop(ctx, command, "stroke")?;
    if fill.is_undefined() && stroke.is_undefined() {
        return Err(throw_type_error(
            ctx,
            "canvas command requires a fill or stroke",
        ));
    }
    let kind = get_prop(ctx, command, "kind")?;
    let kind = js::string(ctx, kind, "canvas command kind must be a string")?;
    let path = match kind.as_str() {
        "rect" => rect(ctx, command)?.to_path(PATH_TOLERANCE),
        "roundedRect" => {
            let rect = rect(ctx, command)?;
            let radius =
                positive(ctx, command, "radius")?.min(rect.width().min(rect.height()) * 0.5);
            RoundedRect::from_rect(rect, radius).to_path(curve_tolerance(radius))
        }
        "circle" => {
            let radius = positive(ctx, command, "radius")?;
            Circle::new(point(ctx, command, "x", "y")?, radius).to_path(curve_tolerance(radius))
        }
        "arc" => {
            let radius = positive(ctx, command, "radius")?;
            let start = number_field(ctx, command, "startAngle", "startAngle")?.rem_euclid(TAU);
            let sweep = number_field(ctx, command, "sweepAngle", "sweepAngle")?;
            if sweep == 0.0 || sweep.abs() > TAU {
                return Err(throw_range_error(
                    ctx,
                    "canvas arc sweep must be nonzero and at most one turn",
                ));
            }
            let mut path = Arc::new(
                point(ctx, command, "x", "y")?,
                (radius, radius),
                start,
                sweep,
                0.0,
            )
            .to_path(curve_tolerance(radius));
            if sweep.abs() == TAU {
                path.close_path();
            }
            path
        }
        "path" => {
            let segments = get_prop(ctx, command, "segments")?;
            parse_path(ctx, segments, &mut budget.segments_left)?
        }
        _ => {
            return Err(throw_type_error(ctx, "unsupported canvas command kind"));
        }
    };
    let mut stops = 0usize;
    let mut dash_segments = 0usize;
    let base_segments = path.elements().len();
    let fill_brush = if !fill.is_undefined() {
        let (parsed, count) = brush(ctx, fill, &mut budget.stops_left)?;
        stops += count;
        Some(parsed)
    } else {
        None
    };
    let stroke_spec = if !stroke.is_undefined() {
        let stroke = js::object(ctx, stroke, "canvas stroke must be an object")?;
        let width = positive(ctx, stroke, "width")?;
        let cap = get_prop(ctx, stroke, "lineCap")?;
        let cap = line_cap(ctx, cap)?;
        let join = get_prop(ctx, stroke, "lineJoin")?;
        let join = line_join(ctx, join)?;
        let mut style = Stroke::new(width).with_caps(cap).with_join(join);
        if let Some(dash) = parse_dash(ctx, stroke, &path, &mut budget.dashes_left)? {
            dash_segments = dash.expanded;
            style = style.with_dashes(dash.offset, dash.pattern);
        }
        let color = get_prop(ctx, stroke, "color")?;
        let (stroke_brush, count) = brush(ctx, color, &mut budget.stops_left)?;
        stops += count;
        Some((stroke_brush, style))
    } else {
        None
    };
    let mut builder = ShapeBuilder::new(path);
    if let Some(fill_brush) = fill_brush {
        builder = builder.fill(fill_brush);
    }
    if let Some((stroke_brush, style)) = stroke_spec {
        builder = builder.stroke_styled(stroke_brush, style);
    }
    Ok(ParsedShape {
        shape: builder.build(),
        segments: base_segments.saturating_add(dash_segments),
        stops,
    })
}

fn line_cap<'js>(ctx: &mut S<'js, '_>, value: Value<'js>) -> JsResult<Cap> {
    if value.is_undefined() || value.is_null() {
        return Ok(Cap::Butt);
    }
    let text = js::string(
        ctx,
        value,
        "canvas stroke lineCap must be \"butt\", \"round\", or \"square\"",
    )?;
    match text.as_str() {
        "butt" => Ok(Cap::Butt),
        "round" => Ok(Cap::Round),
        "square" => Ok(Cap::Square),
        _ => Err(throw_type_error(
            ctx,
            "canvas stroke lineCap must be \"butt\", \"round\", or \"square\"",
        )),
    }
}

fn line_join<'js>(ctx: &mut S<'js, '_>, value: Value<'js>) -> JsResult<Join> {
    if value.is_undefined() || value.is_null() {
        return Ok(Join::Miter);
    }
    let text = js::string(
        ctx,
        value,
        "canvas stroke lineJoin must be \"miter\", \"round\", or \"bevel\"",
    )?;
    match text.as_str() {
        "miter" => Ok(Join::Miter),
        "round" => Ok(Join::Round),
        "bevel" => Ok(Join::Bevel),
        _ => Err(throw_type_error(
            ctx,
            "canvas stroke lineJoin must be \"miter\", \"round\", or \"bevel\"",
        )),
    }
}

fn parse_path<'js>(
    ctx: &mut S<'js, '_>,
    value: Value<'js>,
    segments_left: &mut usize,
) -> JsResult<BezPath> {
    let array = Array::try_from(value)
        .map_err(|_| throw_type_error(ctx, "canvas path segments must be an array"))?;
    let len = bounded_array_len(ctx, array, *segments_left, "too many canvas path segments")?;
    if len == 0 {
        return Err(throw_type_error(
            ctx,
            "canvas path requires a moveTo segment",
        ));
    }
    *segments_left -= len as usize;
    let mut elements = Vec::with_capacity(len as usize);
    let mut open = false;
    for i in 0..len {
        let value = index(ctx, array, i)?;
        let segment = js::object(ctx, value, "canvas path segment must be an object")?;
        let kind = get_prop(ctx, segment, "kind")?;
        let kind = js::string(ctx, kind, "canvas path segment kind must be a string")?;
        let element = match kind.as_str() {
            "moveTo" => {
                open = true;
                PathEl::MoveTo(point(ctx, segment, "x", "y")?)
            }
            _ if !open => {
                return Err(throw_type_error(
                    ctx,
                    "canvas subpath must begin with moveTo",
                ));
            }
            "lineTo" => PathEl::LineTo(point(ctx, segment, "x", "y")?),
            "quadTo" => PathEl::QuadTo(
                point(ctx, segment, "cx", "cy")?,
                point(ctx, segment, "x", "y")?,
            ),
            "cubicTo" => PathEl::CurveTo(
                point(ctx, segment, "c1x", "c1y")?,
                point(ctx, segment, "c2x", "c2y")?,
                point(ctx, segment, "x", "y")?,
            ),
            "close" => {
                open = false;
                PathEl::ClosePath
            }
            _ => {
                return Err(throw_type_error(
                    ctx,
                    "unsupported canvas path segment kind",
                ));
            }
        };
        elements.push(element);
    }
    Ok(BezPath::from_vec(elements))
}

fn parse_transform<'js>(ctx: &mut S<'js, '_>, value: Value<'js>) -> JsResult<Option<Affine>> {
    if value.is_undefined() {
        return Ok(None);
    }
    if let Ok(view) = L::<engine::Float32Array>::try_from(value) {
        let coeffs = read_float32_array::<6>(ctx, view, "canvas transform")?;
        let mut out = [0.0f64; 6];
        for (slot, coeff) in out.iter_mut().zip(coeffs) {
            let v = f64::from(coeff);
            if !v.is_finite() || v.abs() > MAX_MAGNITUDE {
                return Err(throw_type_error(
                    ctx,
                    &format!(
                        "canvas transform coefficient must be a finite number with magnitude at most {MAX_MAGNITUDE}"
                    ),
                ));
            }
            *slot = v;
        }
        return Ok(Some(Affine::new(out)));
    }
    let array = Array::try_from(value).map_err(|_| {
        throw_type_error(
            ctx,
            "canvas transform must be a six-number array or Float32Array",
        )
    })?;
    let mut coefficients = [0.0; 6];
    let error = "canvas transform must have six coefficients";
    if array.length(ctx) as usize != coefficients.len() {
        return Err(throw_range_error(ctx, error));
    }
    for (i, coefficient) in coefficients.iter_mut().enumerate() {
        let value = index(ctx, array, i as u32)?;
        *coefficient = number(ctx, value, "transform coefficient")?;
    }
    Ok(Some(Affine::new(coefficients)))
}

fn number(ctx: &mut S<'_, '_>, value: Value<'_>, field: &str) -> JsResult<f64> {
    js::as_number(value)
        .filter(|value| value.abs() <= MAX_MAGNITUDE)
        .ok_or_else(|| {
            throw_type_error(
                ctx,
                &format!(
                    "canvas {field} must be a finite number with magnitude at most {MAX_MAGNITUDE}"
                ),
            )
        })
}

fn positive_value(ctx: &mut S<'_, '_>, value: Value<'_>, field: &str) -> JsResult<f64> {
    let value = number(ctx, value, field)?;
    if value > 0.0 {
        Ok(value)
    } else {
        Err(throw_range_error(
            ctx,
            &format!("canvas {field} must be positive"),
        ))
    }
}

fn positive<'js>(ctx: &mut S<'js, '_>, record: Object<'js>, field: &str) -> JsResult<f64> {
    let value = get_prop(ctx, record, field)?;
    positive_value(ctx, value, field)
}

fn optional_bool(ctx: &mut S<'_, '_>, value: Value<'_>, field: &str) -> JsResult<bool> {
    if value.is_undefined() || value.is_null() {
        return Ok(false);
    }
    js::as_bool(value)
        .ok_or_else(|| throw_type_error(ctx, &format!("canvas {field} must be a boolean")))
}

fn number_field<'js>(
    ctx: &mut S<'js, '_>,
    record: Object<'js>,
    key: &str,
    label: &str,
) -> JsResult<f64> {
    let value = get_prop(ctx, record, key)?;
    number(ctx, value, label)
}

fn point<'js>(ctx: &mut S<'js, '_>, record: Object<'js>, x: &str, y: &str) -> JsResult<Point> {
    Ok(Point::new(
        number_field(ctx, record, x, x)?,
        number_field(ctx, record, y, y)?,
    ))
}

fn rect<'js>(ctx: &mut S<'js, '_>, record: Object<'js>) -> JsResult<Rect> {
    Ok(Rect::from_origin_size(
        point(ctx, record, "x", "y")?,
        (
            positive(ctx, record, "width")?,
            positive(ctx, record, "height")?,
        ),
    ))
}

fn curve_tolerance(radius: f64) -> f64 {
    PATH_TOLERANCE.max(radius * 1e-6)
}

fn path_length_upper_bound(path: &BezPath) -> f64 {
    let mut total = 0.0;
    let mut start = Point::ORIGIN;
    let mut current = Point::ORIGIN;
    for el in path.elements() {
        match *el {
            PathEl::MoveTo(p) => {
                start = p;
                current = p;
            }
            PathEl::LineTo(p) => {
                total += current.distance(p);
                current = p;
            }
            PathEl::QuadTo(c, p) => {
                total += current.distance(c) + c.distance(p);
                current = p;
            }
            PathEl::CurveTo(c1, c2, p) => {
                total += current.distance(c1) + c1.distance(c2) + c2.distance(p);
                current = p;
            }
            PathEl::ClosePath => {
                total += current.distance(start);
                current = start;
            }
        }
    }
    total
}

struct ParsedDash {
    offset: f64,
    pattern: Vec<f64>,
    expanded: usize,
}

fn parse_dash<'js>(
    ctx: &mut S<'js, '_>,
    stroke: Object<'js>,
    path: &BezPath,
    dashes_left: &mut usize,
) -> JsResult<Option<ParsedDash>> {
    let offset_val = get_prop(ctx, stroke, "lineDashOffset")?;
    let offset = if offset_val.is_undefined() || offset_val.is_null() {
        0.0
    } else {
        number(ctx, offset_val, "lineDashOffset")?
    };

    let dash_val = get_prop(ctx, stroke, "lineDash")?;
    if dash_val.is_undefined() || dash_val.is_null() {
        return Ok(None);
    }
    let array = Array::try_from(dash_val).map_err(|_| {
        throw_type_error(
            ctx,
            "canvas stroke lineDash must be an array of non-negative numbers",
        )
    })?;
    let len = bounded_array_len(
        ctx,
        array,
        MAX_DASH_PATTERN,
        "canvas stroke lineDash exceeds maximum pattern length",
    )?;
    if len == 0 {
        return Ok(None);
    }

    let mut pattern = Vec::with_capacity(len as usize);
    let mut period = 0.0;
    for i in 0..len {
        let value = index(ctx, array, i)?;
        let entry = number(ctx, value, "lineDash entry")?;
        if entry < 0.0 {
            return Err(throw_range_error(
                ctx,
                "canvas stroke lineDash entries must be non-negative",
            ));
        }
        period += entry;
        pattern.push(entry);
    }
    if !period.is_finite() || period <= 0.0 {
        return Err(throw_range_error(
            ctx,
            "canvas stroke lineDash sum must be positive",
        ));
    }

    let path_len = path_length_upper_bound(path);
    let estimated = ((path_len / period).ceil() + 1.0) * (pattern.len() as f64);
    if !estimated.is_finite() || estimated > MAX_DASH_SUBSEGMENTS as f64 {
        return Err(throw_range_error(
            ctx,
            "canvas dashed stroke exceeds maximum dash expansion limit",
        ));
    }
    let expanded = estimated as usize;
    if expanded > *dashes_left {
        return Err(throw_range_error(
            ctx,
            "canvas dashed strokes exceed update dash expansion limit",
        ));
    }
    *dashes_left -= expanded;

    let repeat_period = if pattern.len().is_multiple_of(2) {
        period
    } else {
        period * 2.0
    };
    let normalized_offset = if repeat_period.is_finite() && repeat_period > 0.0 {
        offset.rem_euclid(repeat_period)
    } else {
        0.0
    };

    Ok(Some(ParsedDash {
        offset: normalized_offset,
        pattern,
        expanded,
    }))
}

fn hex_color<'js>(ctx: &mut S<'js, '_>, value: Value<'js>) -> JsResult<Color> {
    const MESSAGE: &str = "canvas colors must use #rgb, #rgba, #rrggbb, or #rrggbbaa";
    let text = js::string(ctx, value, MESSAGE)?;
    let mut invalid = || throw_type_error(ctx, MESSAGE);
    let hex = text.strip_prefix('#').ok_or_else(&mut invalid)?;
    if !matches!(hex.len(), 3 | 4 | 6 | 8) || hex.starts_with('+') {
        return Err(invalid());
    }
    let bits = u32::from_str_radix(hex, 16).map_err(|_| invalid())?;
    let short = |shift: u32| ((bits >> shift) as u8 & 0xf) * 17;
    let byte = |shift: u32| (bits >> shift) as u8;
    let [r, g, b, a] = match hex.len() {
        3 => [short(8), short(4), short(0), 255],
        4 => [short(12), short(8), short(4), short(0)],
        6 => [byte(16), byte(8), byte(0), 255],
        _ => [byte(24), byte(16), byte(8), byte(0)],
    };
    Ok(Color::srgb_u8(r, g, b, a))
}

fn parse_gradient_stops<'js>(
    ctx: &mut S<'js, '_>,
    value: Value<'js>,
    stops_left: &mut usize,
) -> JsResult<Vec<(f32, Color)>> {
    let array = Array::try_from(value)
        .map_err(|_| throw_type_error(ctx, "canvas gradient stops must be an array"))?;
    let len = bounded_array_len(
        ctx,
        array,
        MAX_GRADIENT_STOPS,
        "canvas gradient has too many stops",
    )?;
    if len < 2 {
        return Err(throw_range_error(
            ctx,
            "canvas gradient requires at least two stops",
        ));
    }
    if len as usize > *stops_left {
        return Err(throw_range_error(
            ctx,
            "too many canvas gradient stops in update",
        ));
    }
    *stops_left -= len as usize;

    let mut stops = Vec::with_capacity(len as usize);
    let mut prev_offset = -1.0f64;
    for i in 0..len {
        let value = index(ctx, array, i)?;
        let stop = js::object(ctx, value, "canvas gradient stop must be an object")?;
        let offset = number_field(ctx, stop, "offset", "gradient stop offset")?;
        if !(0.0..=1.0).contains(&offset) {
            return Err(throw_range_error(
                ctx,
                "canvas gradient stop offset must be between 0 and 1",
            ));
        }
        if offset < prev_offset {
            return Err(throw_range_error(
                ctx,
                "canvas gradient stop offsets must be in non-decreasing order",
            ));
        }
        prev_offset = offset;
        let color = get_prop(ctx, stop, "color")?;
        let color = hex_color(ctx, color)?;
        stops.push((offset as f32, color));
    }
    Ok(stops)
}

fn brush<'js>(
    ctx: &mut S<'js, '_>,
    value: Value<'js>,
    stops_left: &mut usize,
) -> JsResult<(Brush, usize)> {
    if value.is_string() {
        return Ok((Brush::Solid(hex_color(ctx, value)?), 0));
    }
    let obj = js::object(
        ctx,
        value,
        "canvas brush must be a hex color string or gradient object",
    )?;
    let kind = get_prop(ctx, obj, "kind")?;
    let kind = js::string(
        ctx,
        kind,
        "canvas gradient kind must be \"linear\" or \"radial\"",
    )?;
    let repeating = get_prop(ctx, obj, "repeating")?;
    let repeating = optional_bool(ctx, repeating, "gradient repeating")?;
    let stops = get_prop(ctx, obj, "stops")?;
    let stops = parse_gradient_stops(ctx, stops, stops_left)?;
    let stop_count = stops.len();
    match kind.as_str() {
        "linear" => Ok((
            Brush::Linear {
                start: point(ctx, obj, "x0", "y0")?,
                end: point(ctx, obj, "x1", "y1")?,
                stops,
                repeating,
            },
            stop_count,
        )),
        "radial" => {
            let center = point(ctx, obj, "cx", "cy")?;
            let radius_val = get_prop(ctx, obj, "radius")?;
            let rx_val = get_prop(ctx, obj, "radiusX")?;
            let ry_val = get_prop(ctx, obj, "radiusY")?;
            let (radius_x, radius_y) = if !radius_val.is_undefined() {
                if !rx_val.is_undefined() || !ry_val.is_undefined() {
                    return Err(throw_type_error(
                        ctx,
                        "canvas radial gradient cannot combine radius with radiusX or radiusY",
                    ));
                }
                let radius = positive_value(ctx, radius_val, "radius")?;
                (radius, radius)
            } else {
                (
                    positive_value(ctx, rx_val, "radiusX")?,
                    positive_value(ctx, ry_val, "radiusY")?,
                )
            };
            Ok((
                Brush::Radial {
                    center,
                    radius_x,
                    radius_y,
                    stops,
                    repeating,
                },
                stop_count,
            ))
        }
        _ => Err(throw_type_error(
            ctx,
            "canvas gradient kind must be \"linear\" or \"radial\"",
        )),
    }
}
