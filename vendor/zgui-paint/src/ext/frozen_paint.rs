//! Paint values detached from live layout, scene space IDs and clip chains.

use std::ops::Range;
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};
use zgui_dom::NodeKey;
use zgui_geom::{Device, DevicePx, Matrix4, Point};
use zgui_scene::clip::link::ClipNode;
use zgui_scene::group::filter::Filter;
use zgui_scene::paint::{Paint, PaintRef};
use zgui_scene::prim::{
    ColorSprite, Decoration, MarkItem, MarkPayload, MonoSprite, PrimitiveKind, Quad, Shadow,
};
use zgui_scene::spatial::{Anchoring, SpatialNode};
use zgui_scene::{
    ClipId, ClipLink, GroupBoundary, PaintId, PropertyOwner, Scene, SpatialId, VectorItem,
};

#[derive(Debug)]
enum PaintOp {
    Quad(Quad),
    Shadow(Shadow),
    Decoration(Decoration),
    Mono(MonoSprite),
    Color(ColorSprite),
    Marks(MarkItem, Arc<MarkPayload>),
    Vector(VectorItem),
    Group(GroupBoundary),
}

#[derive(Debug)]
struct Operation {
    source: usize,
    space: usize,
    clip: Option<usize>,
    paint: PaintOp,
}

#[derive(Debug)]
struct Clip {
    parent: Option<usize>,
    space: usize,
    link: ClipLink,
}

/// The complete emission of a potential shared root, including both ends of any groups it opens.
#[derive(Debug)]
pub(super) struct TaggedRange {
    pub(super) node: NodeKey,
    pub(super) ops: Range<usize>,
}

pub(super) struct CaptureRange<'a> {
    pub(super) ops: Range<usize>,
    pub(super) holes: &'a [Range<usize>],
    pub(super) tags: Vec<TaggedRange>,
}

struct Exclusions<I: Iterator> {
    ranges: std::iter::Peekable<I>,
    until: usize,
}

impl<'a, I: Iterator<Item = &'a Range<usize>>> Exclusions<I> {
    fn new(ranges: I) -> Self {
        Self {
            ranges: ranges.peekable(),
            until: 0,
        }
    }

    fn skips(&mut self, source: usize) -> bool {
        while let Some(range) = self.ranges.next_if(|range| range.start <= source) {
            self.until = self.until.max(range.end);
        }
        source < self.until
    }
}

/// A frame's actual paint, excluding the slot's shell. No live nodes or allocations of a
/// transient render target are referenced. Immutable paint slots have explicit table leases.
#[derive(Debug, Default)]
pub(super) struct FrozenPaint {
    ops: Vec<Operation>,
    tags: Vec<TaggedRange>,
    spaces: Vec<Matrix4>,
    clips: Vec<Clip>,
    paints: FxHashSet<PaintId>,
    samples_atlas: bool,
}

/// Frame-local spatial names reused across submissions to avoid allocating new slots at vsync.
#[derive(Debug, Default)]
pub(super) struct ReplaySpaces {
    used: usize,
    held: usize,
    ids: Vec<SpatialId>,
    clips: Vec<ClipId>,
}

impl ReplaySpaces {
    fn owner(index: usize) -> PropertyOwner {
        // Generation zero cannot name a layout box (or its scrolling content).
        PropertyOwner::new(u64::try_from(index).expect("spatial index fits in u64") + 1)
            .expect("a replay spatial owner is nonzero")
    }

    pub(super) fn begin(&mut self) {
        self.used = 0;
    }

    pub(super) fn trim(&mut self, scene: &mut Scene) {
        for index in self.used..self.held {
            scene.spatial.release(Self::owner(index));
        }
        self.held = self.used;
    }
}

impl FrozenPaint {
    pub(super) fn capture(
        scene: &mut Scene,
        mut range: CaptureRange<'_>,
        shell_clip: ClipId,
        content_clip: ClipId,
        space: SpatialId,
        origin: Point<DevicePx, Device>,
        has_atlas_leases: bool,
    ) -> Option<Self> {
        if range.ops.is_empty() {
            return None;
        }
        let inverse = Matrix4::translation(origin.x.0, origin.y.0, 0.0)
            .then(&scene.spatial.resolve(space)?)
            .invert()?;
        let mut capture = Capture {
            scene,
            inverse,
            shell_clip,
            content_clip,
            spaces: FxHashMap::default(),
            clips: FxHashMap::default(),
            result: Self::default(),
        };
        let mut skip = Exclusions::new(range.holes.iter());
        for index in range.ops {
            if !skip.skips(index) {
                capture.operation(index)?;
            }
        }
        if !capture.result.has_ink(&[]) || capture.result.samples_atlas && !has_atlas_leases {
            return None;
        }
        range.tags.sort_unstable_by_key(|tag| tag.ops.start);
        capture.result.tags = range.tags;
        for &paint in &capture.result.paints {
            capture.scene.paints.retain(paint);
        }
        Some(capture.result)
    }

    fn skipped_ranges<'a>(
        tags: &'a [TaggedRange],
        departing: &'a [NodeKey],
    ) -> impl Iterator<Item = &'a Range<usize>> {
        tags.iter()
            .filter_map(|tag| departing.contains(&tag.node).then_some(&tag.ops))
    }

    pub(super) fn has_ink(&self, departing: &[NodeKey]) -> bool {
        let mut skip = Exclusions::new(Self::skipped_ranges(&self.tags, departing));
        self.ops
            .iter()
            .any(|op| !skip.skips(op.source) && !matches!(op.paint, PaintOp::Group(_)))
    }

    pub(super) fn exclude(&mut self, departing: &[NodeKey]) {
        if departing.is_empty() {
            return;
        }
        {
            let mut skip = Exclusions::new(Self::skipped_ranges(&self.tags, departing));
            if skip.ranges.peek().is_none() {
                return;
            }
            self.ops.retain(|op| !skip.skips(op.source));
        }
        self.tags.retain(|tag| !departing.contains(&tag.node));
    }

    pub(super) fn release(self, scene: &mut Scene) {
        for paint in self.paints {
            scene.paints.release(paint);
        }
    }

    pub(super) fn replay(
        &self,
        scene: &mut Scene,
        workspace: &mut ReplaySpaces,
        parent: SpatialId,
        origin: Point<DevicePx, Device>,
        outer_clip: ClipId,
        departing: &[NodeKey],
    ) -> usize {
        workspace.ids.clear();
        workspace.clips.clear();
        let base = Matrix4::translation(origin.x.0, origin.y.0, 0.0);
        for transform in &self.spaces {
            workspace.ids.push(scene.spatial.establish(
                ReplaySpaces::owner(workspace.used),
                SpatialNode {
                    parent: Some(parent),
                    local: transform.then(&base),
                    anchoring: Anchoring::Scrolling,
                },
            ));
            workspace.used += 1;
        }
        workspace.held = workspace.held.max(workspace.used);
        for clip in &self.clips {
            let ClipLink::RoundedRect {
                rect, radii, shape, ..
            } = clip.link
            else {
                unreachable!("only geometry clips are captured");
            };
            workspace.clips.push(scene.clips.push(
                clip.parent.map_or(outer_clip, |slot| workspace.clips[slot]),
                ClipLink::shaped(rect, radii, shape, workspace.ids[clip.space]),
            ));
        }
        let start = scene.ops().len();
        let mut skip = Exclusions::new(Self::skipped_ranges(&self.tags, departing));
        for op in &self.ops {
            if skip.skips(op.source) {
                continue;
            }
            let space = workspace.ids[op.space];
            let clip = op.clip.map_or(outer_clip, |slot| workspace.clips[slot]);
            macro_rules! push {
                ($primitive:expr, $method:ident $(, $extra:expr)?) => {{
                    let mut value = *$primitive;
                    value.transform = space.index();
                    value.clip = clip.0;
                    scene.$method(value $(, $extra)?);
                }};
            }
            match &op.paint {
                PaintOp::Quad(p) => push!(p, push_quad),
                PaintOp::Shadow(p) => push!(p, push_shadow),
                PaintOp::Decoration(p) => push!(p, push_decoration),
                PaintOp::Mono(p) => push!(p, push_mono_sprite),
                PaintOp::Color(p) => push!(p, push_color_sprite),
                PaintOp::Marks(p, payload) => push!(p, push_marks, Arc::clone(payload)),
                PaintOp::Vector(p) => {
                    let mut p = p.clone();
                    p.transform = Some(space);
                    p.clip = clip;
                    scene.push_vector(p);
                }
                PaintOp::Group(p) => {
                    let mut p = p.clone();
                    p.transform = Some(space);
                    p.clip = clip;
                    scene.push_group(p);
                }
            }
        }
        scene.ops().len() - start
    }
}

struct Capture<'a> {
    scene: &'a mut Scene,
    inverse: Matrix4,
    shell_clip: ClipId,
    content_clip: ClipId,
    spaces: FxHashMap<u32, usize>,
    clips: FxHashMap<ClipId, usize>,
    result: FrozenPaint,
}

impl Capture<'_> {
    fn space(&mut self, slot: u32) -> Option<usize> {
        if let Some(&index) = self.spaces.get(&slot) {
            return Some(index);
        }
        let relative = self.scene.spatial.resolve_at(slot)?.then(&self.inverse);
        let index = self.result.spaces.len();
        self.result.spaces.push(relative);
        self.spaces.insert(slot, index);
        Some(index)
    }

    fn clip(&mut self, id: ClipId) -> Option<Option<usize>> {
        if id == ClipId::ROOT || id == self.shell_clip || id == self.content_clip {
            return Some(None);
        }
        if let Some(&index) = self.clips.get(&id) {
            return Some(Some(index));
        }
        let &ClipNode::Link { link, parent, .. } = self.scene.clips.get(id)? else {
            return None;
        };
        // A raster mask's allocation is not leased by the clip chain itself.
        let ClipLink::RoundedRect { space, .. } = link else {
            return None;
        };
        let space = self.space(space.index())?;
        let parent = self.clip(parent)?;
        let index = self.result.clips.len();
        self.result.clips.push(Clip {
            parent,
            space,
            link,
        });
        self.clips.insert(id, index);
        Some(Some(index))
    }

    fn paint(&mut self, reference: PaintRef) -> Option<PaintRef> {
        let Some(id) = reference.id() else {
            return Some(reference);
        };
        if matches!(self.scene.paints.get(id)?, Paint::Image { .. }) {
            return None;
        }
        let reference = self.scene.paints.freeze(reference)?;
        self.result.paints.insert(reference.id()?);
        Some(reference)
    }

    fn operation(&mut self, index: usize) -> Option<()> {
        let op = self.scene.ops()[index];
        let at = op.index as usize;
        let frame = &self.scene.primitives;
        macro_rules! copy {
            ($lane:ident, $variant:ident) => {{
                let p = frame.$lane[at];
                (p.transform, ClipId(p.clip), PaintOp::$variant(p))
            }};
        }
        let (space, clip, paint) = match op.kind {
            PrimitiveKind::Quad => {
                let mut p = frame.quads[at];
                p.fill = self.paint(p.fill)?;
                p.stroke = self.paint(p.stroke)?;
                (p.transform, ClipId(p.clip), PaintOp::Quad(p))
            }
            PrimitiveKind::Shadow => copy!(shadows, Shadow),
            PrimitiveKind::Decoration => copy!(decorations, Decoration),
            PrimitiveKind::MonoSprite => {
                if frame.mono_sprites[at].tile.is_unresolved() {
                    return None;
                }
                self.result.samples_atlas = true;
                copy!(mono_sprites, Mono)
            }
            PrimitiveKind::ColorSprite => {
                if frame.color_sprites[at].tile.is_unresolved() {
                    return None;
                }
                self.result.samples_atlas = true;
                copy!(color_sprites, Color)
            }
            PrimitiveKind::Marks => {
                let mut p = frame.marks[at];
                let payload = Arc::clone(&frame.mark_payloads[at]);
                p.paint = self.paint(p.paint)?;
                (p.transform, ClipId(p.clip), PaintOp::Marks(p, payload))
            }
            PrimitiveKind::Vector => {
                let mut p = frame.vectors[at].clone();
                if let Some(fill) = &mut p.fill {
                    *fill = self.paint(*fill)?;
                }
                if let Some(stroke) = &mut p.stroke {
                    stroke.paint = self.paint(stroke.paint)?;
                }
                (
                    p.transform.unwrap_or(SpatialId::VIEWPORT).index(),
                    p.clip,
                    PaintOp::Vector(p),
                )
            }
            PrimitiveKind::GroupStart | PrimitiveKind::GroupEnd => {
                let p = frame.groups[at].clone();
                if p.filters
                    .iter()
                    .any(|filter| matches!(filter, Filter::Custom { .. }))
                {
                    return None;
                }
                (
                    p.transform.unwrap_or(SpatialId::VIEWPORT).index(),
                    p.clip,
                    PaintOp::Group(p),
                )
            }
            // A backdrop reads other content, not the isolated page. Omit the read rather
            // than replaying a stale backdrop or throwing away the surrounding ordinary ink.
            PrimitiveKind::Backdrop => return Some(()),
            // LCD coverage needs an opaque destination; shader parameters can change and
            // external textures independently return their producer credit.
            PrimitiveKind::SubpixelSprite | PrimitiveKind::Shaded | PrimitiveKind::External => {
                return None;
            }
        };
        let space = self.space(space)?;
        let clip = self.clip(clip)?;
        self.result.ops.push(Operation {
            source: index,
            space,
            clip,
            paint,
        });
        Some(())
    }
}
