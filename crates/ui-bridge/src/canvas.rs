//! Session-owned canvas handles, vector bindings, and QuickJS command decoding.

use std::{collections::HashMap, f64::consts::TAU, rc::Rc};

use rquickjs::{
    Array, Class, Ctx, Exception, FromJs, JsLifetime, Object, TypedArray, Value,
    class::Trace,
    function::{Func, Opt},
    object::Property,
};
use zgui::{
    canvas::{Brush, CanvasToken, SceneHandle, Shape, ShapeBuilder, zgui_color::Color},
    scene::kurbo::{Affine, Arc, BezPath, Cap, Circle, Join, PathEl, Point, Rect, RoundedRect, Shape as _, Stroke},
    view::{DomHandle, NodeId, PropKey, PropValue},
    vocab::prop::drawing,
};

use crate::{Handle, UiBridge, bounded_array_len, host_error, owner};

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

#[derive(Trace, JsLifetime)]
#[rquickjs::class]
struct CanvasLease {
    #[qjs(skip_trace)]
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

    fn require_scene(&self, ctx: &Ctx<'_>, token: CanvasToken) -> rquickjs::Result<()> {
        if self.scenes.contains_key(&token) {
            Ok(())
        } else {
            Err(unknown_scene(ctx))
        }
    }

    fn bind(
        &mut self,
        ctx: &Ctx<'_>,
        node: Handle,
        native: NodeId,
        token: Option<CanvasToken>,
    ) -> rquickjs::Result<()> {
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
        ctx: &Ctx<'_>,
        token: CanvasToken,
        geometry: Option<Geometry>,
        transform: Option<Affine>,
    ) -> rquickjs::Result<()> {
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
                return Err(Exception::throw_range(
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

fn unknown_scene(ctx: &Ctx<'_>) -> rquickjs::Error {
    Exception::throw_reference(
        ctx,
        "canvas scene does not belong to this session or is disposed",
    )
}

pub(super) fn bind<'js>(
    bridge: &UiBridge,
    ctx: &Ctx<'js>,
    node: Handle,
    value: Value<'js>,
) -> rquickjs::Result<()> {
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
        let lease = Class::<CanvasLease>::from_js(ctx, value)
            .map_err(|_| Exception::throw_type(ctx, "canvas requires a native canvas scene"))?;
        Some(lease.borrow().token)
    };
    bridge
        .canvas_scenes
        .borrow_mut()
        .bind(ctx, node, native, token)
}

pub(super) fn install<'js>(bridge: &Rc<UiBridge>, api: &Object<'js>) -> rquickjs::Result<()> {
    let weak = Rc::downgrade(bridge);
    api.set(
        "createCanvasScene",
        Func::from(move |ctx: Ctx<'js>| {
            let bridge = owner(&weak, &ctx)?;
            bridge.require_creation(&ctx)?;
            if bridge.canvas_scenes.borrow().len() >= MAX_SCENES {
                return Err(Exception::throw_range(
                    &ctx,
                    "native canvas scene limit reached",
                ));
            }
            let handle = SceneHandle::new();
            let token = handle.token();
            if bridge.canvas_scenes.borrow().scenes.contains_key(&token) {
                return Err(Exception::throw_range(
                    &ctx,
                    "native canvas scene token is already live",
                ));
            }
            let lease = Class::instance(ctx.clone(), CanvasLease { token })?.into_inner();
            lease.prop("token", Property::from(token.0).enumerable())?;
            let update_owner = weak.clone();
            lease.prop(
                "update",
                Property::from(Func::from(
                    move |ctx: Ctx<'js>, commands: Value<'js>, transform: Opt<Value<'js>>| {
                        let bridge = owner(&update_owner, &ctx)?;
                        bridge.require_turn(&ctx)?;
                        bridge.canvas_scenes.borrow().require_scene(&ctx, token)?;
                        // JS getters may reenter; decode without borrowing bridge state and recheck ownership.
                        let geometry = parse_geometry(&ctx, commands)?;
                        let transform = parse_transform(&ctx, transform.0)?;
                        bridge
                            .canvas_scenes
                            .borrow_mut()
                            .update(&ctx, token, geometry, transform)
                    },
                ))
                .enumerable(),
            )?;
            let dispose_owner = weak.clone();
            lease.prop(
                "dispose",
                Property::from(Func::from(move |ctx: Ctx<'js>| {
                    if let Some(bridge) = dispose_owner.upgrade()
                        && bridge.canvas_scenes.borrow().scenes.contains_key(&token)
                    {
                        bridge.require_turn(&ctx)?;
                        bridge.canvas_scenes.borrow_mut().dispose(token);
                    }
                    Ok::<(), rquickjs::Error>(())
                }))
                .enumerable(),
            )?;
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
            Ok::<_, rquickjs::Error>(lease)
        }),
    )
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

fn parse_geometry<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<Option<Geometry>> {
    if value.is_null() {
        return Ok(None);
    }
    if let Ok(view) = TypedArray::<u8>::from_value(value.clone()) {
        return js_runtime::with_uint8_array(
            ctx,
            &view,
            MAX_BINARY_CANVAS_BYTES,
            "canvas binary command",
            |bytes| parse_binary_geometry(ctx, bytes).map(Some),
        );
    }
    let array = value
        .into_array()
        .ok_or_else(|| Exception::throw_type(ctx, "canvas commands must be an array, Uint8Array, or null"))?;
    let len = bounded_array_len(ctx, &array, MAX_SHAPES, "too many canvas commands")?;
    let mut shapes = Vec::with_capacity(len);
    let mut segments = 0usize;
    let mut stops = 0usize;
    let mut budget = ParseBudget {
        segments_left: MAX_PATH_SEGMENTS,
        stops_left: MAX_UPDATE_GRADIENT_STOPS,
        dashes_left: MAX_UPDATE_DASH_SUBSEGMENTS,
    };
    for index in 0..len {
        let command = record(ctx, array.get(index)?, "canvas command must be an object")?;
        let parsed = parse_shape(&command, &mut budget)?;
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

struct BinCursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> BinCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn take(&mut self, ctx: &Ctx<'_>, n: usize) -> rquickjs::Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(n)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(|| Exception::throw_type(ctx, "truncated binary canvas command buffer"))?;
        let slice = &self.bytes[self.offset..end];
        self.offset = end;
        Ok(slice)
    }

    fn u8(&mut self, ctx: &Ctx<'_>) -> rquickjs::Result<u8> {
        Ok(self.take(ctx, 1)?[0])
    }

    fn u32(&mut self, ctx: &Ctx<'_>) -> rquickjs::Result<u32> {
        let b = self.take(ctx, 4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn f32(&mut self, ctx: &Ctx<'_>, field: &str) -> rquickjs::Result<f64> {
        let b = self.take(ctx, 4)?;
        let v = f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        if !v.is_finite() || v.abs() > MAX_MAGNITUDE {
            return Err(Exception::throw_type(
                ctx,
                &format!(
                    "canvas {field} must be a finite number with magnitude at most {MAX_MAGNITUDE}"
                ),
            ));
        }
        Ok(v)
    }

    fn pos_f32(&mut self, ctx: &Ctx<'_>, field: &str) -> rquickjs::Result<f64> {
        let v = self.f32(ctx, field)?;
        if v > 0.0 {
            Ok(v)
        } else {
            Err(Exception::throw_range(
                ctx,
                &format!("canvas {field} must be positive"),
            ))
        }
    }

    fn color(&mut self, ctx: &Ctx<'_>) -> rquickjs::Result<Color> {
        let b = self.take(ctx, 4)?;
        Ok(Color::srgb_u8(b[0], b[1], b[2], b[3]))
    }

    fn brush(&mut self, ctx: &Ctx<'_>, stops_left: &mut usize) -> rquickjs::Result<(Brush, usize)> {
        let kind = self.u8(ctx)?;
        match kind {
            0 => Ok((Brush::Solid(self.color(ctx)?), 0)),
            1 | 2 => {
                let repeating = self.u8(ctx)? != 0;
                let count = usize::from(self.u8(ctx)?);
                if count < 2 {
                    return Err(Exception::throw_range(
                        ctx,
                        "canvas gradient requires at least two stops",
                    ));
                }
                if count > MAX_GRADIENT_STOPS {
                    return Err(Exception::throw_range(
                        ctx,
                        "canvas gradient has too many stops",
                    ));
                }
                if count > *stops_left {
                    return Err(Exception::throw_range(
                        ctx,
                        "too many canvas gradient stops in update",
                    ));
                }
                *stops_left -= count;
                let (p0, p1, p2, p3) = (
                    self.f32(ctx, "gradient")?,
                    self.f32(ctx, "gradient")?,
                    if kind == 2 {
                        self.pos_f32(ctx, "radiusX")?
                    } else {
                        self.f32(ctx, "gradient")?
                    },
                    if kind == 2 {
                        self.pos_f32(ctx, "radiusY")?
                    } else {
                        self.f32(ctx, "gradient")?
                    },
                );
                let mut stops = Vec::with_capacity(count);
                let mut prev_offset = -1.0f64;
                for _ in 0..count {
                    let offset = self.f32(ctx, "gradient stop offset")?;
                    if !(0.0..=1.0).contains(&offset) {
                        return Err(Exception::throw_range(
                            ctx,
                            "canvas gradient stop offset must be between 0 and 1",
                        ));
                    }
                    if offset < prev_offset {
                        return Err(Exception::throw_range(
                            ctx,
                            "canvas gradient stop offsets must be in non-decreasing order",
                        ));
                    }
                    prev_offset = offset;
                    let color = self.color(ctx)?;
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
            _ => Err(Exception::throw_type(
                ctx,
                "unsupported binary canvas brush kind",
            )),
        }
    }
}

fn parse_binary_geometry(ctx: &Ctx<'_>, bytes: &[u8]) -> rquickjs::Result<Geometry> {
    let mut cur = BinCursor::new(bytes);
    if cur.take(ctx, 4)? != BINARY_MAGIC {
        return Err(Exception::throw_type(
            ctx,
            "binary canvas buffer must start with ZCV1 magic",
        ));
    }
    let count = cur.u32(ctx)? as usize;
    if count > MAX_SHAPES {
        return Err(Exception::throw_range(ctx, "too many canvas commands"));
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
        let kind = cur.u8(ctx)?;
        let flags = cur.u8(ctx)?;
        let has_fill = (flags & 0x01) != 0;
        let has_stroke = (flags & 0x02) != 0;
        let has_dash = (flags & 0x04) != 0;
        if !has_fill && !has_stroke {
            return Err(Exception::throw_type(
                ctx,
                "canvas command requires a fill or stroke",
            ));
        }
        let path = match kind {
            0 => {
                let x = cur.f32(ctx, "x")?;
                let y = cur.f32(ctx, "y")?;
                let w = cur.pos_f32(ctx, "width")?;
                let h = cur.pos_f32(ctx, "height")?;
                Rect::from_origin_size((x, y), (w, h)).to_path(PATH_TOLERANCE)
            }
            1 => {
                let x = cur.f32(ctx, "x")?;
                let y = cur.f32(ctx, "y")?;
                let w = cur.pos_f32(ctx, "width")?;
                let h = cur.pos_f32(ctx, "height")?;
                let r = cur.pos_f32(ctx, "radius")?.min(w.min(h) * 0.5);
                RoundedRect::from_rect(Rect::from_origin_size((x, y), (w, h)), r)
                    .to_path(curve_tolerance(r))
            }
            2 => {
                let x = cur.f32(ctx, "x")?;
                let y = cur.f32(ctx, "y")?;
                let r = cur.pos_f32(ctx, "radius")?;
                Circle::new((x, y), r).to_path(curve_tolerance(r))
            }
            3 => {
                let x = cur.f32(ctx, "x")?;
                let y = cur.f32(ctx, "y")?;
                let r = cur.pos_f32(ctx, "radius")?;
                let start = cur.f32(ctx, "startAngle")?.rem_euclid(TAU);
                let sweep = cur.f32(ctx, "sweepAngle")?;
                if sweep == 0.0 || sweep.abs() > TAU {
                    return Err(Exception::throw_range(
                        ctx,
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
                let seg_count = cur.u32(ctx)? as usize;
                if seg_count == 0 {
                    return Err(Exception::throw_type(
                        ctx,
                        "canvas path requires a moveTo segment",
                    ));
                }
                if seg_count > budget.segments_left {
                    return Err(Exception::throw_range(ctx, "too many canvas path segments"));
                }
                budget.segments_left -= seg_count;
                let mut elements = Vec::with_capacity(seg_count);
                let mut open = false;
                for _ in 0..seg_count {
                    let op = cur.u8(ctx)?;
                    let el = match op {
                        0 => {
                            open = true;
                            PathEl::MoveTo(Point::new(cur.f32(ctx, "x")?, cur.f32(ctx, "y")?))
                        }
                        _ if !open => {
                            return Err(Exception::throw_type(
                                ctx,
                                "canvas subpath must begin with moveTo",
                            ));
                        }
                        1 => PathEl::LineTo(Point::new(cur.f32(ctx, "x")?, cur.f32(ctx, "y")?)),
                        2 => PathEl::QuadTo(
                            Point::new(cur.f32(ctx, "cx")?, cur.f32(ctx, "cy")?),
                            Point::new(cur.f32(ctx, "x")?, cur.f32(ctx, "y")?),
                        ),
                        3 => PathEl::CurveTo(
                            Point::new(cur.f32(ctx, "c1x")?, cur.f32(ctx, "c1y")?),
                            Point::new(cur.f32(ctx, "c2x")?, cur.f32(ctx, "c2y")?),
                            Point::new(cur.f32(ctx, "x")?, cur.f32(ctx, "y")?),
                        ),
                        4 => {
                            open = false;
                            PathEl::ClosePath
                        }
                        _ => {
                            return Err(Exception::throw_type(
                                ctx,
                                "unsupported canvas path segment kind",
                            ));
                        }
                    };
                    elements.push(el);
                }
                BezPath::from_vec(elements)
            }
            _ => {
                return Err(Exception::throw_type(
                    ctx,
                    "unsupported canvas command kind",
                ));
            }
        };
        let base_segments = path.elements().len();
        let fill_brush = if has_fill {
            let (b, count) = cur.brush(ctx, &mut budget.stops_left)?;
            stops += count;
            Some(b)
        } else {
            None
        };
        let mut dash_segments = 0usize;
        let stroke_spec = if has_stroke {
            let width = cur.pos_f32(ctx, "width")?;
            let cap = match (flags >> 3) & 0x03 {
                0 => Cap::Butt,
                1 => Cap::Round,
                2 => Cap::Square,
                _ => {
                    return Err(Exception::throw_type(
                        ctx,
                        "canvas stroke lineCap must be \"butt\", \"round\", or \"square\"",
                    ));
                }
            };
            let join = match (flags >> 5) & 0x03 {
                0 => Join::Miter,
                1 => Join::Round,
                2 => Join::Bevel,
                _ => {
                    return Err(Exception::throw_type(
                        ctx,
                        "canvas stroke lineJoin must be \"miter\", \"round\", or \"bevel\"",
                    ));
                }
            };
            let mut style = Stroke::new(width).with_caps(cap).with_join(join);
            let (stroke_brush, count) = cur.brush(ctx, &mut budget.stops_left)?;
            stops += count;
            if has_dash {
                let offset = cur.f32(ctx, "lineDashOffset")?;
                let dash_len = usize::from(cur.u8(ctx)?);
                if dash_len > MAX_DASH_PATTERN {
                    return Err(Exception::throw_range(
                        ctx,
                        "canvas stroke lineDash pattern is too long",
                    ));
                }
                let mut pattern = Vec::with_capacity(dash_len);
                let mut period = 0.0f64;
                for _ in 0..dash_len {
                    let v = cur.f32(ctx, "lineDash")?;
                    if v < 0.0 {
                        return Err(Exception::throw_range(
                            ctx,
                            "canvas stroke lineDash lengths must be non-negative",
                        ));
                    }
                    period += v;
                    pattern.push(v);
                }
                if !pattern.is_empty() && period > 0.0 {
                    let path_len = path_length_upper_bound(&path);
                    let cycles = (path_len / period).ceil();
                    let expanded = (cycles * pattern.len() as f64)
                        .min(usize::MAX as f64) as usize;
                    if expanded > MAX_DASH_SUBSEGMENTS || expanded > budget.dashes_left {
                        return Err(Exception::throw_range(
                            ctx,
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
        return Err(Exception::throw_type(
            ctx,
            "trailing bytes in binary canvas command buffer",
        ));
    }
    Ok(Geometry {
        shapes,
        segments,
        stops,
    })
}

fn parse_shape(command: &Object<'_>, budget: &mut ParseBudget) -> rquickjs::Result<ParsedShape> {
    let ctx = command.ctx();
    let fill = command.get::<_, Value>("fill")?;
    let stroke = command.get::<_, Value>("stroke")?;
    if fill.is_undefined() && stroke.is_undefined() {
        return Err(Exception::throw_type(
            ctx,
            "canvas command requires a fill or stroke",
        ));
    }
    let kind: String = command.get("kind")?;
    let path = match kind.as_str() {
        "rect" => rect(command)?.to_path(PATH_TOLERANCE),
        "roundedRect" => {
            let rect = rect(command)?;
            let radius = positive(command, "radius")?.min(rect.width().min(rect.height()) * 0.5);
            RoundedRect::from_rect(rect, radius).to_path(curve_tolerance(radius))
        }
        "circle" => {
            let radius = positive(command, "radius")?;
            Circle::new(point(command, "x", "y")?, radius).to_path(curve_tolerance(radius))
        }
        "arc" => {
            let radius = positive(command, "radius")?;
            let start = number(ctx, command.get("startAngle")?, "startAngle")?.rem_euclid(TAU);
            let sweep = number(ctx, command.get("sweepAngle")?, "sweepAngle")?;
            if sweep == 0.0 || sweep.abs() > TAU {
                return Err(Exception::throw_range(
                    ctx,
                    "canvas arc sweep must be nonzero and at most one turn",
                ));
            }
            let mut path = Arc::new(
                point(command, "x", "y")?,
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
        "path" => parse_path(ctx, command.get("segments")?, &mut budget.segments_left)?,
        _ => {
            return Err(Exception::throw_type(
                ctx,
                "unsupported canvas command kind",
            ));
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
        let stroke = record(ctx, stroke, "canvas stroke must be an object")?;
        let width = positive(&stroke, "width")?;
        let cap = line_cap(ctx, stroke.get("lineCap")?)?;
        let join = line_join(ctx, stroke.get("lineJoin")?)?;
        let mut style = Stroke::new(width).with_caps(cap).with_join(join);
        if let Some(dash) = parse_dash(ctx, &stroke, &path, &mut budget.dashes_left)? {
            dash_segments = dash.expanded;
            style = style.with_dashes(dash.offset, dash.pattern);
        }
        let (stroke_brush, count) = brush(ctx, stroke.get("color")?, &mut budget.stops_left)?;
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

fn line_cap<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<Cap> {
    if value.is_undefined() || value.is_null() {
        return Ok(Cap::Butt);
    }
    let text = String::from_js(ctx, value)
        .map_err(|_| Exception::throw_type(ctx, "canvas stroke lineCap must be \"butt\", \"round\", or \"square\""))?;
    match text.as_str() {
        "butt" => Ok(Cap::Butt),
        "round" => Ok(Cap::Round),
        "square" => Ok(Cap::Square),
        _ => Err(Exception::throw_type(
            ctx,
            "canvas stroke lineCap must be \"butt\", \"round\", or \"square\"",
        )),
    }
}

fn line_join<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<Join> {
    if value.is_undefined() || value.is_null() {
        return Ok(Join::Miter);
    }
    let text = String::from_js(ctx, value)
        .map_err(|_| Exception::throw_type(ctx, "canvas stroke lineJoin must be \"miter\", \"round\", or \"bevel\""))?;
    match text.as_str() {
        "miter" => Ok(Join::Miter),
        "round" => Ok(Join::Round),
        "bevel" => Ok(Join::Bevel),
        _ => Err(Exception::throw_type(
            ctx,
            "canvas stroke lineJoin must be \"miter\", \"round\", or \"bevel\"",
        )),
    }
}

fn parse_path<'js>(
    ctx: &Ctx<'js>,
    value: Value<'js>,
    segments_left: &mut usize,
) -> rquickjs::Result<BezPath> {
    let array = value
        .into_array()
        .ok_or_else(|| Exception::throw_type(ctx, "canvas path segments must be an array"))?;
    let len = bounded_array_len(ctx, &array, *segments_left, "too many canvas path segments")?;
    if len == 0 {
        return Err(Exception::throw_type(
            ctx,
            "canvas path requires a moveTo segment",
        ));
    }
    *segments_left -= len;
    let mut elements = Vec::with_capacity(len);
    let mut open = false;
    for index in 0..len {
        let segment = record(
            ctx,
            array.get(index)?,
            "canvas path segment must be an object",
        )?;
        let kind: String = segment.get("kind")?;
        let end = || point(&segment, "x", "y");
        let element = match kind.as_str() {
            "moveTo" => {
                open = true;
                PathEl::MoveTo(end()?)
            }
            _ if !open => {
                return Err(Exception::throw_type(
                    ctx,
                    "canvas subpath must begin with moveTo",
                ));
            }
            "lineTo" => PathEl::LineTo(end()?),
            "quadTo" => PathEl::QuadTo(point(&segment, "cx", "cy")?, end()?),
            "cubicTo" => PathEl::CurveTo(
                point(&segment, "c1x", "c1y")?,
                point(&segment, "c2x", "c2y")?,
                end()?,
            ),
            "close" => {
                open = false;
                PathEl::ClosePath
            }
            _ => {
                return Err(Exception::throw_type(
                    ctx,
                    "unsupported canvas path segment kind",
                ));
            }
        };
        elements.push(element);
    }
    Ok(BezPath::from_vec(elements))
}

fn parse_transform<'js>(
    ctx: &Ctx<'js>,
    value: Option<Value<'js>>,
) -> rquickjs::Result<Option<Affine>> {
    let Some(value) = value.filter(|value| !value.is_undefined()) else {
        return Ok(None);
    };
    if let Ok(view) = TypedArray::<f32>::from_value(value.clone()) {
        let coeffs = js_runtime::read_float32_array::<6>(ctx, &view, "canvas transform")?;
        let mut out = [0.0f64; 6];
        for (slot, coeff) in out.iter_mut().zip(coeffs) {
            let v = f64::from(coeff);
            if !v.is_finite() || v.abs() > MAX_MAGNITUDE {
                return Err(Exception::throw_type(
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
    let array: Array<'js> = value
        .into_array()
        .ok_or_else(|| Exception::throw_type(ctx, "canvas transform must be a six-number array or Float32Array"))?;
    let mut coefficients = [0.0; 6];
    let error = "canvas transform must have six coefficients";
    if bounded_array_len(ctx, &array, coefficients.len(), error)? != coefficients.len() {
        return Err(Exception::throw_range(ctx, error));
    }
    for (index, coefficient) in coefficients.iter_mut().enumerate() {
        *coefficient = number(ctx, array.get(index)?, "transform coefficient")?;
    }
    Ok(Some(Affine::new(coefficients)))
}

fn record<'js>(ctx: &Ctx<'js>, value: Value<'js>, error: &str) -> rquickjs::Result<Object<'js>> {
    if value.is_array() || value.is_function() {
        return Err(Exception::throw_type(ctx, error));
    }
    value
        .into_object()
        .ok_or_else(|| Exception::throw_type(ctx, error))
}

fn number(ctx: &Ctx<'_>, value: Value<'_>, field: &str) -> rquickjs::Result<f64> {
    value
        .as_number()
        .filter(|value| value.abs() <= MAX_MAGNITUDE)
        .ok_or_else(|| {
            Exception::throw_type(
                ctx,
                &format!(
                    "canvas {field} must be a finite number with magnitude at most {MAX_MAGNITUDE}"
                ),
            )
        })
}

fn positive_value(ctx: &Ctx<'_>, value: Value<'_>, field: &str) -> rquickjs::Result<f64> {
    let value = number(ctx, value, field)?;
    if value > 0.0 {
        Ok(value)
    } else {
        Err(Exception::throw_range(
            ctx,
            &format!("canvas {field} must be positive"),
        ))
    }
}

fn positive(record: &Object<'_>, field: &str) -> rquickjs::Result<f64> {
    positive_value(record.ctx(), record.get(field)?, field)
}

fn optional_bool(ctx: &Ctx<'_>, value: Value<'_>, field: &str) -> rquickjs::Result<bool> {
    if value.is_undefined() || value.is_null() {
        return Ok(false);
    }
    value
        .as_bool()
        .ok_or_else(|| Exception::throw_type(ctx, &format!("canvas {field} must be a boolean")))
}

fn point(record: &Object<'_>, x: &str, y: &str) -> rquickjs::Result<Point> {
    let ctx = record.ctx();
    Ok(Point::new(
        number(ctx, record.get(x)?, x)?,
        number(ctx, record.get(y)?, y)?,
    ))
}

fn rect(record: &Object<'_>) -> rquickjs::Result<Rect> {
    Ok(Rect::from_origin_size(
        point(record, "x", "y")?,
        (positive(record, "width")?, positive(record, "height")?),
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
    ctx: &Ctx<'js>,
    stroke: &Object<'js>,
    path: &BezPath,
    dashes_left: &mut usize,
) -> rquickjs::Result<Option<ParsedDash>> {
    let offset_val = stroke.get::<_, Value>("lineDashOffset")?;
    let offset = if offset_val.is_undefined() || offset_val.is_null() {
        0.0
    } else {
        number(ctx, offset_val, "lineDashOffset")?
    };

    let dash_val = stroke.get::<_, Value>("lineDash")?;
    if dash_val.is_undefined() || dash_val.is_null() {
        return Ok(None);
    }
    let array = dash_val.into_array().ok_or_else(|| {
        Exception::throw_type(
            ctx,
            "canvas stroke lineDash must be an array of non-negative numbers",
        )
    })?;
    let len = bounded_array_len(
        ctx,
        &array,
        MAX_DASH_PATTERN,
        "canvas stroke lineDash exceeds maximum pattern length",
    )?;
    if len == 0 {
        return Ok(None);
    }

    let mut pattern = Vec::with_capacity(len);
    let mut period = 0.0;
    for index in 0..len {
        let entry = number(ctx, array.get(index)?, "lineDash entry")?;
        if entry < 0.0 {
            return Err(Exception::throw_range(
                ctx,
                "canvas stroke lineDash entries must be non-negative",
            ));
        }
        period += entry;
        pattern.push(entry);
    }
    if !period.is_finite() || period <= 0.0 {
        return Err(Exception::throw_range(
            ctx,
            "canvas stroke lineDash sum must be positive",
        ));
    }

    let path_len = path_length_upper_bound(path);
    let estimated = ((path_len / period).ceil() + 1.0) * (pattern.len() as f64);
    if !estimated.is_finite() || estimated > MAX_DASH_SUBSEGMENTS as f64 {
        return Err(Exception::throw_range(
            ctx,
            "canvas dashed stroke exceeds maximum dash expansion limit",
        ));
    }
    let expanded = estimated as usize;
    if expanded > *dashes_left {
        return Err(Exception::throw_range(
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

fn hex_color<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<Color> {
    let invalid = || {
        Exception::throw_type(
            ctx,
            "canvas colors must use #rgb, #rgba, #rrggbb, or #rrggbbaa",
        )
    };
    let text = match value.into_string().ok_or_else(invalid)?.to_string() {
        Ok(text) => text,
        Err(rquickjs::Error::Utf8(_)) => return Err(invalid()),
        Err(error) => return Err(error),
    };
    let hex = text.as_str().strip_prefix('#').ok_or_else(invalid)?;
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
    ctx: &Ctx<'js>,
    value: Value<'js>,
    stops_left: &mut usize,
) -> rquickjs::Result<Vec<(f32, Color)>> {
    let array = value
        .into_array()
        .ok_or_else(|| Exception::throw_type(ctx, "canvas gradient stops must be an array"))?;
    let len = bounded_array_len(
        ctx,
        &array,
        MAX_GRADIENT_STOPS,
        "canvas gradient has too many stops",
    )?;
    if len < 2 {
        return Err(Exception::throw_range(
            ctx,
            "canvas gradient requires at least two stops",
        ));
    }
    if len > *stops_left {
        return Err(Exception::throw_range(
            ctx,
            "too many canvas gradient stops in update",
        ));
    }
    *stops_left -= len;

    let mut stops = Vec::with_capacity(len);
    let mut prev_offset = -1.0f64;
    for index in 0..len {
        let stop = record(
            ctx,
            array.get(index)?,
            "canvas gradient stop must be an object",
        )?;
        let offset = number(ctx, stop.get("offset")?, "gradient stop offset")?;
        if !(0.0..=1.0).contains(&offset) {
            return Err(Exception::throw_range(
                ctx,
                "canvas gradient stop offset must be between 0 and 1",
            ));
        }
        if offset < prev_offset {
            return Err(Exception::throw_range(
                ctx,
                "canvas gradient stop offsets must be in non-decreasing order",
            ));
        }
        prev_offset = offset;
        let color = hex_color(ctx, stop.get("color")?)?;
        stops.push((offset as f32, color));
    }
    Ok(stops)
}

fn brush<'js>(
    ctx: &Ctx<'js>,
    value: Value<'js>,
    stops_left: &mut usize,
) -> rquickjs::Result<(Brush, usize)> {
    if value.is_string() {
        return Ok((Brush::Solid(hex_color(ctx, value)?), 0));
    }
    let obj = record(
        ctx,
        value,
        "canvas brush must be a hex color string or gradient object",
    )?;
    let kind: String = obj.get("kind").map_err(|_| {
        Exception::throw_type(
            ctx,
            "canvas gradient kind must be \"linear\" or \"radial\"",
        )
    })?;
    let repeating = optional_bool(ctx, obj.get("repeating")?, "gradient repeating")?;
    let stops = parse_gradient_stops(ctx, obj.get("stops")?, stops_left)?;
    let stop_count = stops.len();
    match kind.as_str() {
        "linear" => Ok((
            Brush::Linear {
                start: point(&obj, "x0", "y0")?,
                end: point(&obj, "x1", "y1")?,
                stops,
                repeating,
            },
            stop_count,
        )),
        "radial" => {
            let center = point(&obj, "cx", "cy")?;
            let radius_val = obj.get::<_, Value>("radius")?;
            let rx_val = obj.get::<_, Value>("radiusX")?;
            let ry_val = obj.get::<_, Value>("radiusY")?;
            let (radius_x, radius_y) = if !radius_val.is_undefined() {
                if !rx_val.is_undefined() || !ry_val.is_undefined() {
                    return Err(Exception::throw_type(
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
        _ => Err(Exception::throw_type(
            ctx,
            "canvas gradient kind must be \"linear\" or \"radial\"",
        )),
    }
}
