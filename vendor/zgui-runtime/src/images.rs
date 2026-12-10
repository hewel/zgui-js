//! Loading the pictures `image` elements name, and owning what was decoded.
//!
//! This is the wiring the content cache deliberately does not have: it hears `src` change through
//! the backend's attribute hook, decodes off the frame thread through
//! [`blocking`](zgui_reactive::blocking), and lands the result in the one frame step that may
//! mutate the document — [`ImageLoader::settle`]. Everything is keyed by *source*, not by node:
//! ten elements showing one file cost one decode, one buffer and one atlas tile.
//!
//! # How a picture travels
//!
//! 1. A view writes `src`. The attribute hook queues `(node, value)`; nothing else happens where
//!    the write happened.
//! 2. `settle` drains the queue. A source seen for the first time claims the node in the
//!    intrinsics table — known and unsized — and kicks a *probe*: a header read that reports the
//!    extent without decoding a pixel. The probe's completion files the intrinsic, and layout
//!    sizes the box from it.
//! 3. After layout, [`ImageLoader::observe_demand`] reads each shown node's content box and
//!    records how many device pixels the picture actually needs. A source whose demand has no
//!    decoded variant yet kicks a decode *at that size*: a photo shown as a thumbnail is decoded
//!    to the thumbnail. The decode does not wait for the probe — a box with a styled size has a
//!    demand before the extent is known, and the two reads run side by side.
//! 4. A later `settle` lands the decode and attaches the texels to every element showing the
//!    source. Layout and paint then treat it like any other replaced content.
//!
//! # Variants
//!
//! One source may be decoded at several sizes over its life — a panel grew, the window moved to a
//! denser display. Each decode target is a *class*: a long-edge figure from a small ladder, so a
//! box oscillating by a pixel does not oscillate the decode. A grown demand decodes a larger
//! class while the smaller stays attached, and the swap happens when the better one lands; a
//! shrunken demand re-attaches a smaller class that still exists and decodes nothing.
//!
//! # What eviction means here
//!
//! The loader is the one owner of decoded texels that *can* produce them again, so these bytes
//! are honestly evictable: variants no element is attached to go first, then entries no live
//! element shows, and a forgotten entry that is still shown is re-kicked from its source on the
//! next settle. The intrinsics survive eviction on purpose — a page must not reflow because a
//! cache was trimmed.

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};
use zgui_dom::host::replaced::{Intrinsic, ReplacedId};
use zgui_dom::{Document, NodeKey};
use zgui_geom::{CssPx, Device, Size};
use zgui_layout::metrics::image_demand as demand_of;
use zgui_layout::tree::store::LayoutStore;
use zgui_paint::ContentCache;

use crate::replaced::IntrinsicTable;

mod input;
pub use input::probe_dynamic_image;
mod paint;
mod policy;
mod tasks;
pub(crate) use paint::PaintImages;
mod visibility;
use crate::image_policy::{ImageResource, ImageResources, ImageState};
use tasks::Tasks;
pub(crate) use visibility::ImageVisibility;

/// Loads the image a `src` names, where a file system cannot.
///
/// Without a loader a `src` is a path on disk, read and decoded on the blocking pool. A platform
/// with no file system sets one: in a browser a `src` is a URL, and the browser reads and decodes
/// it off the thread the interface runs on. Both answers arrive later, on the UI thread.
pub trait SourceLoader {
    /// The pixel extent of the image `src` names, as width and height.
    fn size(&self, src: String) -> Loading<(u32, u32)>;

    /// The image `src` names, scaled down until its long edge fits `long_edge`.
    fn pixels(&self, src: String, long_edge: u32) -> Loading<LoadedPixels>;
}

/// One answer of a [`SourceLoader`] in flight: the result, or why there is none.
pub type Loading<T> = Pin<Box<dyn Future<Output = Result<T, String>>>>;

/// A decoded image from a [`SourceLoader`].
#[derive(Clone, Debug)]
pub struct LoadedPixels {
    /// The width in pixels.
    pub width: u32,
    /// The height in pixels.
    pub height: u32,
    /// The texels: premultiplied, gamma-encoded sRGB, RGBA, four bytes per texel, tightly
    /// packed, top row first.
    pub texels: Vec<u8>,
}

thread_local! {
    /// The loader every window of this thread loads an image `src` through, once one is set.
    static LOADER: RefCell<Option<Rc<dyn SourceLoader>>> = const { RefCell::new(None) };
}

/// Routes every image `src` that is not registered bytes through `loader`.
///
/// The loader serves every window made on this thread afterwards.
pub fn set_source_loader(loader: Rc<dyn SourceLoader>) {
    LOADER.with(|held| *held.borrow_mut() = Some(loader));
}

/// The loader that is set, if one is.
fn source_loader() -> Option<Rc<dyn SourceLoader>> {
    LOADER.with(|held| held.borrow().clone())
}

/// The error of a loader that could not produce the image.
fn unloaded(reason: String) -> zgui_image::DecodeError {
    zgui_image::DecodeError::Io(std::io::Error::other(reason))
}

/// What one `src` string names.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum SourceKey {
    /// A file on disk, decoded through [`zgui_image::decode_file_scaled`].
    Path(String),
    /// Registered in-memory bytes, resolved through [`zgui_image::bytes_for_url`].
    Bytes(String),
    /// An explicitly granted external file URI.
    File(String),
    /// An opaque handle backed by session-owned bytes.
    Blob(String),
}

impl SourceKey {
    /// Classifies one `src` value.
    fn of(src: &str) -> Self {
        if src.starts_with("zgui-bytes:") {
            Self::Bytes(src.to_owned())
        } else if src.starts_with("file://") {
            Self::File(src.to_owned())
        } else if src.starts_with("zgui-blob://") {
            Self::Blob(src.to_owned())
        } else {
            Self::Path(src.to_owned())
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Path(name) | Self::Bytes(name) | Self::File(name) | Self::Blob(name) => name,
        }
    }
}

/// A decode target: the long edge a variant is decoded to, in device pixels.
type Class = u32;

/// One finished decode: the texels, and their levels of detail when the variant is large.
struct DecodedVariant {
    /// The texels at the variant's own size.
    decoded: zgui_image::Decoded,
    /// Levels of detail below them; empty for a variant small enough to share an atlas page.
    mips: Vec<zgui_image::Decoded>,
}

impl DecodedVariant {
    /// How many decoded bytes this holds, levels included.
    fn held_bytes(&self) -> u64 {
        self.decoded.texels.len() as u64
            + self
                .mips
                .iter()
                .map(|level| level.texels.len() as u64)
                .sum::<u64>()
    }
}

/// Texels below this threshold keep their host copy after the tile is resident.
///
/// A small picture costs almost nothing to hold and a visible blink to re-decode after a lost
/// device; a large one is the other way round. Sixty-four kibibytes is a 128-square RGBA image.
pub(crate) const RETAIN_SMALL_BYTES: u64 = 64 * 1024;

/// Where one variant's decode is.
enum VariantState {
    /// The decode is in flight.
    Pending,
    /// Decoded, held, and attachable.
    Ready(DecodedVariant),
    /// Decoded, uploaded, and the host copy given back; the tile alone serves it.
    ///
    /// The steady state of a large picture. A frame that finds the tile gone reports it, and
    /// [`ImageLoader::redecode_missing`] runs the decode again from the source.
    Uploaded {
        /// The extent the variant was decoded at.
        size: Size<u32, Device>,
    },
    /// The decode failed; the memo is what stops a broken source being retried every frame.
    Failed,
}

/// One decoded size of one source.
struct Variant {
    /// The atlas handle every node showing this variant shares.
    handle: u64,
    /// Where the decode is.
    state: VariantState,
    uploaded: bool,
}

impl Variant {
    /// How many decoded bytes this variant holds.
    fn held_bytes(&self) -> u64 {
        match &self.state {
            VariantState::Ready(decoded) => decoded.held_bytes(),
            _ => 0,
        }
    }
}

/// Where one source's header probe is.
enum Probe {
    /// The header read is in flight.
    Pending,
    /// The extent is known and filed.
    Done,
    /// The probe failed; the nodes stay blank and unsized.
    Failed,
}

/// Spatial and paint visibility of a live source across all nodes currently showing it,
/// as last observed by [`ImageLoader::observe_demand`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryVisibility {
    /// At least one live node is paint-visible (or visibility has not been observed yet).
    Visible,
    /// No node is paint-visible, but at least one live node is geometrically inside the viewport
    /// and clip chain with `opacity <= 0`. Eligible to pre-decode for blink-free fade-in unless
    /// evicted under budget pressure while hidden.
    Transparent { since: u64, evicted: bool },
    /// No live node intersects the viewport and clip chain (`display: none`, `visibility: hidden`,
    /// clipped out, or scrolled/panned off-screen). New pixel decodes are deferred until visible,
    /// and any unuploaded CPU texels are evictable.
    Offscreen { since: u64 },
}

/// One source and everything showing it.
struct Entry {
    /// The source's own extent, once the probe has reported it.
    intrinsic: Option<Size<u32, Device>>,
    /// Whether the source is resolution-independent vector content (SVG).
    scalable: bool,
    /// Where the header probe is.
    probe: Probe,
    /// Every size this source has been decoded at.
    variants: FxHashMap<Class, Variant>,
    /// The class currently attached to the nodes.
    active: Option<Class>,
    /// The long edge layout most recently asked for, in device pixels.
    demanded: Option<u32>,
    /// Strongest visibility observed across `nodes`.
    visibility: EntryVisibility,
    /// The nodes currently showing this source.
    nodes: FxHashSet<NodeKey>,
    /// Whether some of `nodes` still have to be attached to the best variant.
    attach_owed: bool,
    /// When the last node left, from the loader's clock; meaningful while `nodes` is empty.
    ///
    /// What makes "coldest first" true rather than a doc comment about hash order: eviction sorts
    /// the orphans by it and takes the oldest.
    orphaned_at: u64,
    generation: u64,
    failure: Option<String>,
}

impl Entry {
    /// A fresh entry with its probe in flight.
    fn probing() -> Self {
        Self {
            intrinsic: None,
            scalable: false,
            probe: Probe::Pending,
            variants: FxHashMap::default(),
            active: None,
            demanded: None,
            visibility: EntryVisibility::Visible,
            nodes: FxHashSet::default(),
            attach_owed: false,
            orphaned_at: 0,
            generation: 0,
            failure: None,
        }
    }

    /// How many decoded bytes this entry holds, over every variant.
    fn held_bytes(&self) -> u64 {
        self.variants.values().map(Variant::held_bytes).sum()
    }

    /// Whether an already-decoded `class` satisfies `target` without kicking another decode.
    fn satisfies(&self, class: Class, target: Class) -> bool {
        if self.scalable {
            class == target
        } else {
            class >= target
        }
    }

    /// The class the current demand asks to have decoded, or `None` before there is a demand.
    ///
    /// For raster sources, the extent caps the class once the probe has reported it, so a huge
    /// box over a small picture does not name a class the source cannot fill. Scalable vector
    /// sources (SVG) instead target the exact demanded device-pixel long edge capped by
    /// `max_dimension` so crisp edges never pay raster-upscale limits or downsampling blur.
    fn target_class(&self, max_dimension: u32) -> Option<Class> {
        let demand = self.demanded?;
        let native = self.intrinsic.map(|size| size.width.max(size.height));
        Some(zgui_static_core::image_decode_class(
            demand,
            native,
            self.scalable,
            max_dimension,
        ))
    }

    /// The class that should be attached: the smallest attachable one that satisfies the target,
    /// or the largest attachable one (nearest for scalable vectors) when none does.
    ///
    /// Attachable means decoded and held, or uploaded with the tile standing in for the texels.
    fn best_attachable(&self, max_dimension: u32) -> Option<Class> {
        let attachable = |class: &Class| {
            matches!(
                self.variants.get(class).map(|variant| &variant.state),
                Some(VariantState::Ready(_) | VariantState::Uploaded { .. })
            )
        };
        let target = self.target_class(max_dimension);
        if self.scalable {
            if let Some(target) = target {
                if attachable(&target) {
                    return Some(target);
                }
                return self
                    .variants
                    .keys()
                    .filter(|class| attachable(class))
                    .copied()
                    .min_by_key(|&class| {
                        (
                            class.abs_diff(target),
                            usize::from(Some(class) != self.active),
                            std::cmp::Reverse(class),
                        )
                    });
            }
            return self
                .variants
                .keys()
                .filter(|class| attachable(class))
                .max()
                .copied();
        }
        let sufficient = self
            .variants
            .keys()
            .filter(|class| attachable(class))
            .filter(|&&class| target.is_some_and(|target| class >= target))
            .min()
            .copied();
        sufficient.or_else(|| {
            self.variants
                .keys()
                .filter(|class| attachable(class))
                .max()
                .copied()
        })
    }
}

/// What one background task delivered.
enum Arrival {
    /// A header probe's answer.
    Probe(Result<input::Probed, zgui_image::DecodeError>),
    /// One variant's decode.
    Variant(Class, u64, Result<DecodedVariant, zgui_image::DecodeError>),
}

/// The `src` writes the attribute hook heard, waiting for the settle that applies them.
///
/// Shared rather than owned because the hook that fills it and the loader that drains it are
/// installed at different moments and neither outlives the other.
type SourceWrites = RefCell<Vec<(NodeKey, Option<String>)>>;
type SourceQueue = Rc<SourceWrites>;

/// A single-use marker for the beginning of a staged mount's source writes.
#[derive(Debug)]
#[must_use]
pub struct ImageSourceCheckpoint {
    queue: Weak<SourceWrites>,
    epoch: u64,
    start: usize,
}

/// The source writes made by a completed staged mount.
#[derive(Debug)]
#[must_use]
pub struct ImageSourceMountWrites {
    checkpoint: ImageSourceCheckpoint,
    end: usize,
}

/// The probes and decodes that finished, waiting for the same settle.
type DecodeQueue = Rc<Tasks>;

/// The loader: every source an `image` element of one window has named, and what became of it.
pub(crate) struct ImageLoader {
    /// Everything by source.
    entries: FxHashMap<SourceKey, Entry>,
    /// Which source each node shows.
    by_node: FxHashMap<NodeKey, SourceKey>,
    /// The shared atlas handle currently attached in `ContentCache` for each node.
    ///
    /// Preserved across async `src` swaps until the replacement attaches, fails, clears, or the
    /// node detaches, preventing blank-frame flashes while keeping retired tile lifetimes exact.
    attached_handles: FxHashMap<NodeKey, u64>,
    /// Retired shared atlas handles whose tiles were still referenced by the previous frame's
    /// replay cache during `settle`, retried on post-paint `retain` once paint drops those holds.
    retired_tiles: FxHashSet<u64>,
    /// The images slot of the window's replaced-content mux.
    intrinsics: Arc<IntrinsicTable>,
    /// What the attribute hook heard since the last settle.
    pending: SourceQueue,
    source_epoch: u64,
    /// What the background tasks produced since the last settle.
    completed: DecodeQueue,
    /// The bound every decode is held to, from the atlas's own limit.
    limits: zgui_image::Limits,
    /// The next atlas handle, allocated per variant and never reused.
    next_handle: u64,
    /// How many background tasks have ever been kicked; a step that moved it owes a frame.
    kicked: u64,
    /// How many header probe tasks have ever been kicked (`set_source -> kick_probe`).
    probes_kicked: u64,
    /// How many pixel decode tasks have ever been kicked (`ensure_variant` + `redecode_missing`).
    decodes_kicked: u64,
    /// A monotonic tick, moved by every settle and retain, for stamping when an entry orphaned.
    clock: u64,
    /// Decoded bytes held across all sources, recounted whenever a state changes.
    held_bytes: u64,
    /// The subset of [`ImageLoader::held_bytes`] nothing pins: variants that are not attached,
    /// and every variant of a source no node shows.
    evictable_bytes: u64,
    /// Count of entries in [`ImageLoader::entries`] with `demanded.is_some()`, kept in sync for
    /// O(1) [`ImageLoader::is_demand_idle`] checks.
    demanded_entries: usize,
    requests: FxHashMap<NodeKey, ImageResource>,
    retired: std::collections::VecDeque<ImageResource>,
    next_request: u64,
    next_generation: u64,
    revision: u64,
    dropped: u64,
    failures: Vec<String>,
    graphics_failure: Option<String>,
    audited_inline_generation: Option<u64>,
}

impl ImageLoader {
    /// A loader writing intrinsics into `intrinsics`, decoding no larger than `max_dimension`.
    pub(crate) fn new(intrinsics: Arc<IntrinsicTable>, max_dimension: u32) -> Self {
        Self {
            entries: FxHashMap::default(),
            by_node: FxHashMap::default(),
            attached_handles: FxHashMap::default(),
            retired_tiles: FxHashSet::default(),
            intrinsics,
            pending: Rc::new(RefCell::new(Vec::new())),
            source_epoch: 0,
            completed: Tasks::new(crate::ImagePolicy::default()),
            limits: zgui_image::Limits { max_dimension },
            next_handle: 0,
            kicked: 0,
            probes_kicked: 0,
            decodes_kicked: 0,
            clock: 0,
            held_bytes: 0,
            evictable_bytes: 0,
            demanded_entries: 0,
            requests: FxHashMap::default(),
            retired: std::collections::VecDeque::new(),
            next_request: 0,
            next_generation: 0,
            revision: 0,
            dropped: 0,
            failures: Vec::new(),
            graphics_failure: None,
            audited_inline_generation: None,
        }
    }

    /// The queue the attribute hook pushes `src` changes into.
    pub(crate) fn source_queue(&self) -> SourceQueue {
        Rc::clone(&self.pending)
    }

    pub(crate) fn image_source_checkpoint(&mut self) -> ImageSourceCheckpoint {
        self.advance_source_epoch();
        ImageSourceCheckpoint {
            queue: Rc::downgrade(&self.pending),
            epoch: self.source_epoch,
            start: self.pending.borrow().len(),
        }
    }

    pub(crate) fn seal_image_source_writes(
        &self,
        checkpoint: ImageSourceCheckpoint,
    ) -> ImageSourceMountWrites {
        self.validate_checkpoint(&checkpoint);
        ImageSourceMountWrites {
            checkpoint,
            end: self.pending.borrow().len(),
        }
    }

    pub(crate) fn discard_image_source_writes(&mut self, checkpoint: ImageSourceCheckpoint) {
        self.validate_checkpoint(&checkpoint);
        self.pending.borrow_mut().truncate(checkpoint.start);
        self.advance_source_epoch();
    }

    fn validate_checkpoint(&self, checkpoint: &ImageSourceCheckpoint) {
        assert!(
            checkpoint.queue.as_ptr() == Rc::as_ptr(&self.pending)
                && checkpoint.epoch == self.source_epoch,
            "image-source checkpoint is stale or belongs to another window",
        );
    }

    fn advance_source_epoch(&mut self) {
        self.source_epoch = self
            .source_epoch
            .checked_add(1)
            .expect("image-source checkpoint epoch exhausted");
    }

    /// Whether anything is waiting for a settle: `src` writes, or finished background work.
    pub(crate) fn has_arrivals(&self) -> bool {
        !self.pending.borrow().is_empty() || self.completed.has_ready()
    }

    /// Whether `observe_demand` has zero live nodes and zero stale `demanded` entries to clear.
    pub(crate) fn is_demand_idle(&self) -> bool {
        debug_assert_eq!(
            self.demanded_entries,
            self.entries
                .values()
                .filter(|entry| entry.demanded.is_some())
                .count()
        );
        self.by_node.is_empty() && self.demanded_entries == 0
    }

    /// Number of live `<image>` nodes currently tracked by this loader.
    pub(crate) fn live_node_count(&self) -> usize {
        self.by_node.len()
    }

    /// Cumulative count of header probe tasks kicked by this loader.
    pub(crate) fn probes_kicked(&self) -> u64 {
        self.probes_kicked
    }

    /// Cumulative count of pixel decode tasks kicked by this loader.
    pub(crate) fn decodes_kicked(&self) -> u64 {
        self.decodes_kicked
    }

    /// Applies everything that arrived since the last frame: `src` writes, finished probes and
    /// finished decodes.
    ///
    /// Runs in the frame after the reactive flush and before the restyle, which is what lets a
    /// decode that landed during the flush be *shown* by the same frame. Every node whose content
    /// or intrinsic changed is marked through
    /// [`Document::replaced_content_changed`], so the steps below this one rebuild exactly the
    /// boxes that need it.
    ///
    /// Returns whether live executor tasks need a polling frame. Strict package workers start
    /// immediately and return false here: only `poll_barrier` publishes their complete batch and
    /// requests the next frame. Waiting for those workers must not dispatch arbitrary RAF turns.
    #[must_use = "a settle that kicked work is owed the frame that will poll it"]
    pub(crate) fn settle(
        &mut self,
        document: &Rc<RefCell<Document>>,
        content: &mut ContentCache,
    ) -> bool {
        let kicked_before = self.kicked;
        self.clock += 1;
        let mut touched: Vec<NodeKey> = Vec::new();

        // Drain source writes before blob revocation so a same-turn swap + old-handle release
        // moves the node onto the replacement source before the old blob retires.
        self.advance_source_epoch();
        let mut pending = std::mem::take(&mut *self.pending.borrow_mut());
        if let Some((_, earlier)) = pending.split_last()
            && earlier.iter().any(|(_, src)| is_blob_source(src))
        {
            // Keep legacy source accounting and the order of surviving writes.
            let mut seen = FxHashSet::default();
            pending.reverse();
            pending.retain(|(node, src)| seen.insert(*node) || !is_blob_source(src));
            pending.reverse();
        }
        if !pending.is_empty() || self.completed.has_ready() {
            self.revision += 1;
        }
        for (node, src) in pending {
            self.set_source(node, src.as_deref(), content, &mut touched);
        }

        self.retire_released_blobs(content, &mut touched);

        let completed = self.completed.take();
        for (key, generation, arrival) in completed {
            self.land(key, generation, arrival, content, &mut touched);
        }

        self.ensure_and_attach(content, &mut touched);
        self.recount();

        if !touched.is_empty() {
            self.revision += 1;
            {
                let document = document.borrow();
                document
                    .edit(&zgui_dom::EverythingMatters, |edit| {
                        for &node in &touched {
                            let Some(index) = document.store().index_of(node) else {
                                continue;
                            };
                            let broken = self
                                .by_node
                                .get(&node)
                                .and_then(|key| self.entries.get(key))
                                .is_some_and(|entry| {
                                    matches!(entry.probe, Probe::Failed) || entry.failure.is_some()
                                });
                            edit.set_state(index, zgui_vocab::UiState::BROKEN, broken);
                            edit.set_custom_state(
                                index,
                                zgui_interned::Ident::new("zgui-image-broken"),
                                broken,
                            );
                        }
                    })
                    .expect("image state updates require a live document");
            }
            let mut document = document.borrow_mut();
            for node in touched {
                if let Some(index) = document.store().index_of(node) {
                    document.replaced_content_changed(index);
                }
            }
        }
        !self.completed.strict() && self.kicked != kicked_before
    }

    /// Reads what layout decided each picture's box is, and kicks the decodes visible boxes need.
    ///
    /// Off-screen, clipped, `display: none`, and `visibility: hidden` nodes keep their header
    /// probes for accurate layout sizing but defer pixel decoding until they intersect the
    /// viewport and clip chain. In-viewport `opacity: 0` nodes still pre-decode for blink-free
    /// fade-in unless previously evicted under budget pressure while hidden.
    ///
    /// Returns whether live tasks or a pending attachment need a follow-up frame, under
    /// [`ImageLoader::settle`]'s contract.
    #[must_use = "a demand that kicked decodes is owed the frame that will poll them"]
    pub(crate) fn observe_demand(
        &mut self,
        layout: &LayoutStore,
        scale: f32,
        visibility: Option<&ImageVisibility<'_>>,
    ) -> bool {
        let kicked_before = self.kicked;
        let mut demands: FxHashMap<SourceKey, u32> = FxHashMap::default();
        let mut strongest_vis: FxHashMap<SourceKey, visibility::NodeVisibility> =
            FxHashMap::default();
        for (node, key) in &self.by_node {
            let entry_ref = self.entries.get(key);
            let native = entry_ref.and_then(|entry| entry.intrinsic);
            let demand = demand_of(layout, *node, native, scale);
            let node_vis = match visibility {
                Some(view) => view.classify(layout, *node, native.is_none()),
                None => {
                    let visible = demand > 0
                        || (native.is_none()
                            && layout.boxes_of(*node).iter().any(|box_| {
                                layout.node(*box_).style.get_inherited_box().visibility
                                    == zgui_css::values::size::VisibilityValue::Visible
                            }));
                    if visible {
                        visibility::NodeVisibility::Visible
                    } else {
                        visibility::NodeVisibility::Offscreen
                    }
                }
            };
            let paint_visible = matches!(node_vis, visibility::NodeVisibility::Visible);
            if let Some(request) = self.requests.get_mut(node) {
                if request.visible != paint_visible {
                    self.revision += 1;
                }
                request.visible = paint_visible;
            }
            strongest_vis
                .entry(key.clone())
                .and_modify(|prev| *prev = (*prev).max(node_vis))
                .or_insert(node_vis);
            let eligible_for_demand = match node_vis {
                visibility::NodeVisibility::Visible => true,
                visibility::NodeVisibility::Transparent => !matches!(
                    entry_ref.map(|entry| entry.visibility),
                    Some(EntryVisibility::Transparent { evicted: true, .. })
                ),
                visibility::NodeVisibility::Offscreen => false,
            };
            if demand > 0 && eligible_for_demand {
                let entry = demands.entry(key.clone()).or_insert(0);
                *entry = (*entry).max(demand);
            }
        }
        let mut visibility_changed = false;
        let mut needs_attach_frame = false;
        for (key, entry) in &mut self.entries {
            if !entry.nodes.is_empty() {
                let next_vis = match strongest_vis
                    .get(key)
                    .copied()
                    .unwrap_or(visibility::NodeVisibility::Offscreen)
                {
                    visibility::NodeVisibility::Visible => EntryVisibility::Visible,
                    visibility::NodeVisibility::Transparent => match entry.visibility {
                        EntryVisibility::Transparent { since, evicted } => {
                            EntryVisibility::Transparent { since, evicted }
                        }
                        _ => EntryVisibility::Transparent {
                            since: self.clock,
                            evicted: false,
                        },
                    },
                    visibility::NodeVisibility::Offscreen => match entry.visibility {
                        EntryVisibility::Offscreen { since } => {
                            EntryVisibility::Offscreen { since }
                        }
                        _ => EntryVisibility::Offscreen { since: self.clock },
                    },
                };
                if entry.visibility != next_vis {
                    entry.visibility = next_vis;
                    visibility_changed = true;
                }
            }
            if !demands.contains_key(key) && entry.demanded.take().is_some() {
                self.demanded_entries -= 1;
                self.revision += 1;
            }
        }
        for (key, demand) in demands {
            let Some(entry) = self.entries.get_mut(&key) else {
                continue;
            };
            if entry.demanded != Some(demand) {
                self.revision += 1;
            }
            if entry.demanded.replace(demand).is_none() {
                self.demanded_entries += 1;
            }
            ensure_variant(
                entry,
                &key,
                &self.completed,
                self.limits,
                &mut self.next_handle,
                &mut self.kicked,
                &mut self.decodes_kicked,
            );
            if entry.attach_owed && entry.best_attachable(self.limits.max_dimension).is_some() {
                needs_attach_frame = true;
            }
        }
        if visibility_changed {
            self.recount();
        }
        (!self.completed.strict() && self.kicked != kicked_before) || needs_attach_frame
    }

    /// Whether any live attachment (including a swap placeholder) or cached variant still names `handle`.
    fn handle_in_use(&self, handle: u64) -> bool {
        self.attached_handles.values().any(|&held| held == handle)
            || self.entries.values().any(|entry| {
                entry
                    .variants
                    .values()
                    .any(|variant| variant.handle == handle)
            })
    }

    /// Drops `handle`'s shared tile once no attachment or cached variant names it, deferring to
    /// post-paint `retain` when the previous frame's replay cache still holds the tile.
    pub(super) fn retire_handle(&mut self, handle: u64, content: &mut ContentCache) {
        if self.handle_in_use(handle) {
            return;
        }
        content.remove_shared_tile(handle);
        if content.image_tile_resident(handle) {
            self.retired_tiles.insert(handle);
        } else {
            self.retired_tiles.remove(&handle);
        }
    }

    /// Retries freeing deferred handles whose replay holds have been dropped by paint or cache
    /// resets.
    pub(super) fn sweep_retired_tiles(&mut self, content: &mut ContentCache) {
        self.retired_tiles.retain(|&handle| {
            content.remove_shared_tile(handle);
            content.image_tile_resident(handle)
        });
    }

    /// Removes `node`'s attachment from `content` and frees its shared tile once no holder remains.
    fn detach_node_image(&mut self, node: NodeKey, content: &mut ContentCache) {
        content.remove_image(ReplacedId::new(node));
        if let Some(handle) = self.attached_handles.remove(&node) {
            self.retire_handle(handle, content);
        }
    }

    /// Points `node` at `src`, or at nothing.
    fn set_source(
        &mut self,
        node: NodeKey,
        src: Option<&str>,
        content: &mut ContentCache,
        touched: &mut Vec<NodeKey>,
    ) {
        // Frame stream sources are owned by the session's embed host, not the image resolver.
        let next = src
            .filter(|src| !src.starts_with("zgui-frame://"))
            .map(SourceKey::of);
        let previous = self.by_node.get(&node).cloned();
        if next == previous {
            return;
        }

        let id = ReplacedId::new(node);
        if let Some(previous) = previous {
            if let Some(entry) = self.entries.get_mut(&previous) {
                entry.nodes.remove(&node);
                if entry.nodes.is_empty() {
                    entry.orphaned_at = self.clock;
                }
            }
            self.by_node.remove(&node);
            self.retire_request(node);
            touched.push(node);
        }

        let Some(key) = next else {
            self.detach_node_image(node, content);
            self.intrinsics.remove(id);
            return;
        };
        self.by_node.insert(node, key.clone());
        let policy_error = self
            .completed
            .policy_error(&key)
            .map(|error| error.to_string());
        let had_policy_error = policy_error.is_some();
        if let Some(error) = &policy_error {
            self.policy_failure(error);
        }
        self.next_request += 1;
        self.requests.insert(
            node,
            ImageResource {
                id: format!("image-{}", self.next_request),
                source: key.name().to_owned(),
                generation: self.next_request,
                visible: false,
                requested_variant: None,
                attached_variant: None,
                state: ImageState::Requested,
                failure: None,
                uploaded: false,
            },
        );

        let entry = self.entries.entry(key.clone()).or_insert_with(|| {
            if let Some(error) = policy_error {
                return Entry {
                    probe: Probe::Failed,
                    failure: Some(error),
                    ..Entry::probing()
                };
            }
            if matches!(key, SourceKey::Blob(_))
                && let input::Input::RawRgba(blob) = self.completed.input(&key)
            {
                // Raw RGBA blobs are already decoded in memory: attach synchronously in this
                // settle pass so swapping viewport raster crops never flashes a blank frame.
                self.next_generation += 1;
                self.next_handle += 1;
                let decoded = input::decode_raw_rgba(blob);
                let size = decoded.size;
                let class = size.width.max(size.height).max(1);
                let mips = zgui_static_core::image_mips(&decoded);
                let mut variants = FxHashMap::default();
                variants.insert(
                    class,
                    Variant {
                        handle: self.next_handle,
                        uploaded: false,
                        state: VariantState::Ready(DecodedVariant { decoded, mips }),
                    },
                );
                return Entry {
                    intrinsic: Some(size),
                    scalable: false,
                    probe: Probe::Done,
                    variants,
                    active: None,
                    demanded: None,
                    visibility: EntryVisibility::Visible,
                    nodes: FxHashSet::default(),
                    attach_owed: true,
                    orphaned_at: 0,
                    generation: self.next_generation,
                    failure: None,
                };
            }
            self.kicked += 1;
            self.probes_kicked += 1;
            self.next_generation += 1;
            let scalable = self.completed.looks_scalable(&key);
            kick_probe(
                key.clone(),
                self.next_generation,
                &self.completed,
                self.limits,
            );
            let mut entry = Entry::probing();
            entry.scalable = scalable;
            entry.generation = self.next_generation;
            entry
        });
        entry.nodes.insert(node);
        let failed = had_policy_error
            || matches!(entry.probe, Probe::Failed)
            || (entry.failure.is_some() && entry.active.is_none());
        let entry_intrinsic = entry.intrinsic;
        entry.attach_owed = true;
        if failed {
            self.detach_node_image(node, content);
            self.intrinsics.set(id, Intrinsic::default());
        } else {
            // Retain any already-attached image (and its intrinsic while unprobed) until the
            // replacement finishes decoding or fails, avoiding blank-frame flashes on src swaps.
            match entry_intrinsic {
                Some(native) => self.intrinsics.set(id, intrinsic_of(native)),
                None if !self.attached_handles.contains_key(&node) => {
                    self.intrinsics.set(id, Intrinsic::default());
                }
                None => {}
            }
        }
        touched.push(node);
    }

    fn retire_released_blobs(&mut self, content: &mut ContentCache, touched: &mut Vec<NodeKey>) {
        if !self.completed.blobs_were_revoked() {
            return;
        }
        let mut detached_nodes = Vec::new();
        let mut drained_handles = Vec::new();
        for (key, entry) in &mut self.entries {
            let SourceKey::Blob(uri) = key else {
                continue;
            };
            if self.completed.owns_blob(uri) {
                continue;
            }
            detached_nodes.extend(entry.nodes.iter().copied());
            for variant in entry.variants.drain().map(|(_, variant)| variant) {
                drained_handles.push(variant.handle);
            }
            // An in-flight worker may still own bytes; its result must never reattach them.
            self.next_generation += 1;
            entry.generation = self.next_generation;
            entry.intrinsic = None;
            entry.scalable = false;
            entry.active = None;
            entry.attach_owed = false;
            entry.probe = Probe::Failed;
            entry.failure = Some(tasks::missing_blob(uri).to_string());
        }
        for node in detached_nodes {
            self.detach_node_image(node, content);
            self.intrinsics
                .set(ReplacedId::new(node), Intrinsic::default());
            touched.push(node);
        }
        for handle in drained_handles {
            self.retire_handle(handle, content);
        }
    }

    /// Files what one background task produced.
    fn land(
        &mut self,
        key: SourceKey,
        generation: u64,
        arrival: Arrival,
        content: &mut ContentCache,
        touched: &mut Vec<NodeKey>,
    ) {
        let Some(entry) = self.entries.get_mut(&key) else {
            return;
        };
        if entry.generation != generation {
            return;
        }
        let mut detach_nodes = Vec::new();
        match arrival {
            Arrival::Probe(Ok(probed)) => {
                entry.probe = Probe::Done;
                entry.intrinsic = Some(probed.size);
                entry.scalable = probed.scalable;
                for &node in &entry.nodes {
                    self.intrinsics
                        .set(ReplacedId::new(node), intrinsic_of(probed.size));
                    touched.push(node);
                }
            }
            Arrival::Probe(Err(error)) => {
                tracing::warn!(target: "zgui::images", src = ?key, "an image failed to probe: {error}");
                entry.probe = Probe::Failed;
                entry.failure = Some(error.to_string());
                // The nodes stay claimed and unsized: a broken picture is a blank box, not a
                // relayout. Clear any placeholder retained from a previous source.
                detach_nodes.extend(entry.nodes.iter().copied());
                touched.extend(entry.nodes.iter().copied());
            }
            Arrival::Variant(class, handle, Ok(decoded)) => {
                if let Some(variant) = entry.variants.get_mut(&class) {
                    if variant.handle != handle {
                        return;
                    }
                    variant.state = VariantState::Ready(decoded);
                    entry.attach_owed = true;
                }
            }
            Arrival::Variant(class, handle, Err(error)) => {
                tracing::warn!(target: "zgui::images", src = ?key, "an image failed to decode: {error}");
                if let Some(variant) = entry.variants.get_mut(&class) {
                    if variant.handle != handle {
                        return;
                    }
                    entry.failure = Some(error.to_string());
                    variant.state = VariantState::Failed;
                }
                if entry.active.is_none() {
                    detach_nodes.extend(entry.nodes.iter().copied());
                }
                touched.extend(entry.nodes.iter().copied());
            }
        }
        for node in detach_nodes {
            self.detach_node_image(node, content);
            if self
                .by_node
                .get(&node)
                .and_then(|source| self.entries.get(source))
                .is_none_or(|entry| entry.intrinsic.is_none())
            {
                self.intrinsics
                    .set(ReplacedId::new(node), Intrinsic::default());
            }
        }
    }

    /// Kicks the decodes current demands are missing, and attaches the best decoded variant
    /// wherever attachment is owed or a better one has landed.
    fn ensure_and_attach(&mut self, content: &mut ContentCache, touched: &mut Vec<NodeKey>) {
        let mut retired_handles = Vec::new();
        {
            let Self {
                entries,
                attached_handles,
                completed,
                limits,
                next_handle,
                kicked,
                decodes_kicked,
                intrinsics,
                ..
            } = self;
            for (key, entry) in entries.iter_mut() {
                if entry.nodes.is_empty() {
                    continue;
                }
                ensure_variant(
                    entry,
                    key,
                    completed,
                    *limits,
                    next_handle,
                    kicked,
                    decodes_kicked,
                );
                let Some(best) = entry.best_attachable(limits.max_dimension) else {
                    continue;
                };
                if !entry.attach_owed && entry.active == Some(best) {
                    continue;
                }
                let variant = entry.variants.get(&best).expect("best_attachable chose it");
                let variant_handle = variant.handle;
                for &node in &entry.nodes {
                    let id = ReplacedId::new(node);
                    match &variant.state {
                        VariantState::Ready(ready) => {
                            let mips = ready
                                .mips
                                .iter()
                                .map(|level| zgui_paint::MipLevel {
                                    size: level.size,
                                    texels: Arc::clone(&level.texels),
                                })
                                .collect();
                            if content
                                .set_image_shared_mipped(
                                    id,
                                    variant_handle,
                                    ready.decoded.size,
                                    entry.intrinsic.unwrap_or(ready.decoded.size),
                                    Arc::clone(&ready.decoded.texels),
                                    mips,
                                )
                                .is_err()
                            {
                                debug_assert!(false, "a decode checked its own byte count");
                            }
                        }
                        // The tile stands in for the texels: a node joining a settled picture costs
                        // no host bytes at all.
                        VariantState::Uploaded { size } => {
                            content.set_image_uploaded(
                                id,
                                variant_handle,
                                entry.intrinsic.unwrap_or(*size),
                            );
                        }
                        VariantState::Pending | VariantState::Failed => {
                            unreachable!("best_attachable checked the state")
                        }
                    }
                    if let Some(previous_handle) = attached_handles.insert(node, variant_handle)
                        && previous_handle != variant_handle
                    {
                        retired_handles.push(previous_handle);
                    }
                    if let Some(native) = entry.intrinsic {
                        intrinsics.set(id, intrinsic_of(native));
                    }
                    touched.push(node);
                }
                entry.active = Some(best);
                entry.attach_owed = false;
                if entry.scalable {
                    entry.variants.retain(|&class, variant| {
                        if class == best
                            || matches!(variant.state, VariantState::Pending | VariantState::Failed)
                        {
                            return true;
                        }
                        retired_handles.push(variant.handle);
                        false
                    });
                }
            }
        }
        for handle in retired_handles {
            self.retire_handle(handle, content);
        }
    }

    /// Gives back the host texels of every variant whose tile `resident` vouches for.
    ///
    /// Call after the frame's uploads have flushed, with `resident` answering from the content
    /// cache's atlas by shared handle. Variants at or under [`RETAIN_SMALL_BYTES`] keep their
    /// texels — see the constant. Returns how many bytes were given back.
    pub(crate) fn release_uploaded(&mut self, resident: impl Fn(u64) -> bool) -> u64 {
        let mut freed = 0;
        let mut residency_changed = false;
        for entry in self.entries.values_mut() {
            for variant in entry.variants.values_mut() {
                let held = variant.held_bytes();
                let resident = resident(variant.handle);
                if variant.uploaded != resident {
                    variant.uploaded = resident;
                    residency_changed = true;
                }
                if held <= RETAIN_SMALL_BYTES || !resident {
                    continue;
                }
                let VariantState::Ready(ready) = &variant.state else {
                    continue;
                };
                let size = ready.decoded.size;
                variant.state = VariantState::Uploaded { size };
                freed += held;
            }
        }
        if residency_changed {
            self.revision += 1;
        }
        if freed > 0 {
            self.recount();
        }
        freed
    }

    /// Decodes again the pictures whose tiles a frame found gone.
    ///
    /// `missing` is what [`ContentCache::take_missing_images`] drained: uploaded attachments
    /// whose tile was evicted or lost with the device. Each one's attached variant goes back to
    /// pending and its decode is kicked from the source the loader kept.
    ///
    /// Returns whether live tasks need a polling frame, under [`ImageLoader::settle`]'s contract.
    #[must_use = "a re-decode that was kicked is owed the frame that will poll it"]
    pub(crate) fn redecode_missing(&mut self, missing: &[ReplacedId]) -> bool {
        let kicked_before = self.kicked;
        let Self {
            entries,
            by_node,
            completed,
            limits,
            kicked,
            decodes_kicked,
            revision,
            ..
        } = self;
        for id in missing {
            let Some(key) = by_node.get(&id.node()) else {
                continue;
            };
            let Some(entry) = entries.get_mut(key) else {
                continue;
            };
            let Some(active) = entry.active else {
                continue;
            };
            let Some(variant) = entry.variants.get_mut(&active) else {
                continue;
            };
            if matches!(variant.state, VariantState::Uploaded { .. }) {
                variant.state = VariantState::Pending;
                variant.uploaded = false;
                entry.attach_owed = true;
                *kicked += 1;
                *decodes_kicked += 1;
                *revision += 1;
                kick_decode(
                    key.clone(),
                    entry.generation,
                    active,
                    variant.handle,
                    Rc::clone(completed),
                    *limits,
                );
            }
        }
        !self.completed.strict() && self.kicked != kicked_before
    }

    /// Forgets the nodes that are gone, and the entries nothing shows any more.
    ///
    /// Runs after document reclamation, even when painting was skipped. Entry removal here is
    /// what bounds the map: an entry's texels are separately the budget's to trim.
    pub(crate) fn retain(&mut self, live: impl Fn(NodeKey) -> bool, content: &mut ContentCache) {
        self.clock += 1;
        let dead: Vec<NodeKey> = self
            .by_node
            .keys()
            .copied()
            .filter(|&node| !live(node))
            .collect();
        for node in dead {
            self.retire_request(node);
            let key = self.by_node.remove(&node).expect("was just iterated");
            if let Some(entry) = self.entries.get_mut(&key) {
                entry.nodes.remove(&node);
                if entry.nodes.is_empty() {
                    entry.orphaned_at = self.clock;
                }
            }
            self.detach_node_image(node, content);
            self.intrinsics.remove(ReplacedId::new(node));
        }
        // An orphaned entry is a cache while anything of it remains: held texels a re-shown
        // picture attaches without decoding, or a resident tile it attaches without even an
        // upload. One with neither goes, and any tiles its handles still name go with it,
        // because the handles leave with the entry and nothing can ever ask for them again.
        // The atlas budget bounds the tiles, and through the residency check here, the tiles
        // bound this map.
        let mut dropped_handles = Vec::new();
        self.entries.retain(|_, entry| {
            if !entry.nodes.is_empty() {
                return true;
            }
            let worth_keeping = entry.variants.values().any(|variant| {
                variant.held_bytes() > 0
                    || (matches!(variant.state, VariantState::Uploaded { .. })
                        && content.image_tile_resident(variant.handle))
            });
            if !worth_keeping {
                for variant in entry.variants.values() {
                    dropped_handles.push(variant.handle);
                }
            }
            worth_keeping
        });
        for handle in dropped_handles {
            self.retire_handle(handle, content);
        }
        self.sweep_retired_tiles(content);
        self.recount();
    }

    /// How many decoded bytes the loader holds, over every entry.
    pub(crate) fn held_bytes(&self) -> u64 {
        self.held_bytes
    }

    /// How many decoded bytes are held with nothing pinning them.
    pub(crate) fn evictable_bytes(&self) -> u64 {
        self.evictable_bytes
    }

    /// Read-only structured snapshot of policy-held encoded buffers, decoded texels, and in-flight work.
    pub(crate) fn memory_snapshot(&self) -> crate::budget::ImageMemorySnapshot {
        use crate::budget::{
            BufferIdentity, BytesPartition, DecodedBufferSnapshot, EncodedSourceKind,
            EncodedSourceSnapshot, ImageMemorySnapshot,
        };

        let policy = self.completed.policy();
        let mut live_paths: FxHashSet<&str> = FxHashSet::default();
        let mut live_blob_ids: FxHashSet<u64> = FxHashSet::default();
        let mut live_sources = 0usize;
        let mut orphaned_sources = 0usize;
        let mut in_flight_pending_probes = 0usize;
        let mut in_flight_pending_decodes = 0usize;
        let mut in_flight_estimated_decoded_bytes = 0u64;
        let mut ready_variants = 0usize;
        let mut uploaded_variants = 0usize;
        let mut decoded_buffers = Vec::new();

        let placeholders = self.placeholder_handles();
        for (key, entry) in &self.entries {
            if entry.nodes.is_empty() {
                orphaned_sources += 1;
            } else {
                live_sources += 1;
                match key {
                    SourceKey::Path(name) | SourceKey::File(name) => {
                        live_paths.insert(name.as_str());
                    }
                    SourceKey::Blob(uri) => {
                        if let Some(id) = policy.blobs.as_ref().and_then(|blobs| blobs.id(uri)) {
                            live_blob_ids.insert(id);
                        }
                    }
                    SourceKey::Bytes(_) => {}
                }
            }
            if matches!(entry.probe, Probe::Pending) {
                in_flight_pending_probes += 1;
            }
            for (&class, variant) in &entry.variants {
                match &variant.state {
                    VariantState::Pending => {
                        in_flight_pending_decodes += 1;
                        in_flight_estimated_decoded_bytes = in_flight_estimated_decoded_bytes
                            .saturating_add(estimate_pending_decoded_bytes(entry, class));
                    }
                    VariantState::Ready(ready) => {
                        ready_variants += 1;
                        let pinned = Self::is_variant_pinned(entry, class, variant, &placeholders);
                        decoded_buffers.push(DecodedBufferSnapshot {
                            identity: BufferIdentity::of_slice(ready.decoded.texels.as_slice()),
                            pinned,
                        });
                        for mip in &ready.mips {
                            decoded_buffers.push(DecodedBufferSnapshot {
                                identity: BufferIdentity::of_slice(mip.texels.as_slice()),
                                pinned,
                            });
                        }
                    }
                    VariantState::Uploaded { .. } => {
                        uploaded_variants += 1;
                    }
                    VariantState::Failed => {}
                }
            }
        }

        let mut encoded_sources = Vec::new();
        if let Some(assets) = &policy.assets {
            for (name, bytes) in assets.iter() {
                encoded_sources.push(EncodedSourceSnapshot {
                    kind: EncodedSourceKind::PackageAsset,
                    identity: BufferIdentity::of_slice(bytes),
                    bytes: bytes.len() as u64,
                    referenced_by_surface: live_paths.contains(name.as_str()),
                });
            }
        }
        if let crate::image_policy::files::FileAccess::Fixture(files) = &policy.files {
            for (uri, bytes) in files.iter() {
                encoded_sources.push(EncodedSourceSnapshot {
                    kind: EncodedSourceKind::FixtureFile,
                    identity: BufferIdentity::of_slice(bytes),
                    bytes: bytes.len() as u64,
                    referenced_by_surface: live_paths.contains(uri.as_str()),
                });
            }
        }
        if let Some(blobs) = &policy.blobs {
            blobs.for_each_memory_entry(|id, entry| {
                let (kind, bytes): (EncodedSourceKind, &[u8]) = match entry {
                    crate::image_policy::BlobEntry::Encoded(bytes) => {
                        (EncodedSourceKind::BlobEncoded, bytes.as_ref())
                    }
                    crate::image_policy::BlobEntry::RawRgba(raw) => {
                        (EncodedSourceKind::BlobRawRgba, raw.pixels.as_slice())
                    }
                };
                encoded_sources.push(EncodedSourceSnapshot {
                    kind,
                    identity: BufferIdentity::of_slice(bytes),
                    bytes: bytes.len() as u64,
                    referenced_by_surface: live_blob_ids.contains(&id),
                });
            });
        }

        let mut legacy_registered_bytes = 0u64;
        let mut legacy_registered_buffers = Vec::new();
        if !self.completed.restricted() {
            zgui_image::for_each_registered_slice(|slice| {
                legacy_registered_bytes =
                    legacy_registered_bytes.saturating_add(slice.len() as u64);
                legacy_registered_buffers.push(BufferIdentity::of_slice(slice));
            });
        }
        let resident_bytes = self.held_bytes;
        let evictable_bytes = self.evictable_bytes.min(resident_bytes);
        let pinned_bytes = resident_bytes.saturating_sub(evictable_bytes);
        let in_flight_queued_decoded_bytes = self.completed.queued_decoded_bytes();
        let in_flight_queued_buffers = self.completed.queued_decoded_buffers();

        debug_assert_eq!(
            decoded_buffers
                .iter()
                .map(|b| b.identity.len as u64)
                .sum::<u64>(),
            resident_bytes,
        );
        debug_assert_eq!(
            decoded_buffers
                .iter()
                .filter(|b| b.pinned)
                .map(|b| b.identity.len as u64)
                .sum::<u64>(),
            pinned_bytes,
        );
        debug_assert_eq!(
            decoded_buffers
                .iter()
                .filter(|b| !b.pinned)
                .map(|b| b.identity.len as u64)
                .sum::<u64>(),
            evictable_bytes,
        );
        debug_assert_eq!(
            in_flight_queued_buffers
                .iter()
                .map(|b| b.len as u64)
                .sum::<u64>(),
            in_flight_queued_decoded_bytes,
        );

        ImageMemorySnapshot {
            encoded_sources,
            legacy_registered_bytes,
            legacy_registered_buffers,
            decoded: BytesPartition {
                resident_bytes,
                pinned_bytes,
                evictable_bytes,
                soft_limit_bytes: None,
            },
            decoded_buffers,
            in_flight_queued_decoded_bytes,
            in_flight_queued_buffers,
            in_flight_estimated_decoded_bytes,
            in_flight_pending_decodes,
            in_flight_pending_probes,
            live_sources,
            orphaned_sources,
            ready_variants,
            uploaded_variants,
        }
    }

    /// Returns physical buffer identities of active `Ready` variants that [`ImageLoader::evict`]
    /// can release together with their `ContentCache` attachments.
    pub(crate) fn evictable_attached_buffer_ids(
        &self,
    ) -> FxHashSet<crate::budget::BufferIdentity> {
        use crate::budget::BufferIdentity;

        let placeholders = self.placeholder_handles();
        let mut pinned_ids = FxHashSet::default();
        let mut evictable_active_ids = FxHashSet::default();
        for entry in self.entries.values() {
            for (&class, variant) in &entry.variants {
                let VariantState::Ready(ready) = &variant.state else {
                    continue;
                };
                let pinned = Self::is_variant_pinned(entry, class, variant, &placeholders);
                let target = if pinned {
                    &mut pinned_ids
                } else if !entry.nodes.is_empty() && entry.active == Some(class) {
                    &mut evictable_active_ids
                } else {
                    continue;
                };
                let base = BufferIdentity::of_slice(ready.decoded.texels.as_slice());
                if base.len > 0 {
                    target.insert(base);
                }
                for mip in &ready.mips {
                    let id = BufferIdentity::of_slice(mip.texels.as_slice());
                    if id.len > 0 {
                        target.insert(id);
                    }
                }
            }
        }
        evictable_active_ids.retain(|id| !pinned_ids.contains(id));
        evictable_active_ids
    }

    /// Returns handles currently pinned as swap placeholders on nodes whose current source does
    /// not own that handle as its active variant.
    fn placeholder_handles(&self) -> FxHashSet<u64> {
        let mut held = FxHashSet::default();
        for (&node, &handle) in &self.attached_handles {
            let owned_as_active = self
                .by_node
                .get(&node)
                .and_then(|key| self.entries.get(key))
                .and_then(|entry| entry.active.and_then(|class| entry.variants.get(&class)))
                .is_some_and(|variant| variant.handle == handle);
            if !owned_as_active {
                held.insert(handle);
            }
        }
        held
    }

    /// Whether `variant` of `entry` is pinned against budget eviction.
    fn is_variant_pinned(
        entry: &Entry,
        class: Class,
        variant: &Variant,
        placeholders: &FxHashSet<u64>,
    ) -> bool {
        (!entry.nodes.is_empty()
            && entry.active == Some(class)
            && matches!(entry.visibility, EntryVisibility::Visible))
            || placeholders.contains(&variant.handle)
    }

    /// Drops `class` (the active `Ready` variant) from `key`, detaching any `entry.nodes`
    /// attached to its handle (or transitioning to `Uploaded` / re-attaching a surviving
    /// fallback variant when a GPU tile is already resident) and retiring any dropped handle.
    fn evict_active_variant(
        &mut self,
        key: &SourceKey,
        class: Class,
        content: &mut ContentCache,
    ) -> u64 {
        let Some(entry) = self.entries.get_mut(key) else {
            return 0;
        };
        if entry.active != Some(class) {
            return 0;
        }
        let Some(variant) = entry.variants.get_mut(&class) else {
            return 0;
        };
        let freed = variant.held_bytes();
        if freed == 0 {
            return 0;
        }
        let evicted_handle = variant.handle;
        let nodes: Vec<NodeKey> = entry.nodes.iter().copied().collect();
        let intrinsic = entry.intrinsic;

        // If this small variant already has a resident GPU tile, drop only its host CPU copy
        // while keeping the tile attached so scrolling back is instant.
        if variant.uploaded && content.image_tile_resident(evicted_handle) {
            let VariantState::Ready(ready) = &variant.state else {
                return 0;
            };
            let size = ready.decoded.size;
            variant.state = VariantState::Uploaded { size };
            for node in nodes {
                if self.attached_handles.get(&node) == Some(&evicted_handle) {
                    content.set_image_uploaded(
                        ReplacedId::new(node),
                        evicted_handle,
                        intrinsic.unwrap_or(size),
                    );
                }
            }
            self.revision += 1;
            return freed;
        }

        let _ = entry.variants.remove(&class);

        let fallback = entry
            .best_attachable(self.limits.max_dimension)
            .and_then(|fb_class| {
                let fb = entry.variants.get(&fb_class)?;
                match &fb.state {
                    VariantState::Uploaded { size } => Some((fb_class, fb.handle, *size, None)),
                    VariantState::Ready(ready) => Some((
                        fb_class,
                        fb.handle,
                        ready.decoded.size,
                        Some((
                            Arc::clone(&ready.decoded.texels),
                            ready
                                .mips
                                .iter()
                                .map(|level| zgui_paint::MipLevel {
                                    size: level.size,
                                    texels: Arc::clone(&level.texels),
                                })
                                .collect::<Vec<_>>(),
                        )),
                    )),
                    VariantState::Pending | VariantState::Failed => None,
                }
            });

        match &fallback {
            Some((fb_class, _, _, _)) => {
                entry.active = Some(*fb_class);
                entry.attach_owed = false;
            }
            None => {
                entry.active = None;
                entry.attach_owed = true;
            }
        }
        if let EntryVisibility::Transparent { since, .. } = entry.visibility {
            entry.visibility = EntryVisibility::Transparent {
                since,
                evicted: true,
            };
            if entry.demanded.take().is_some() {
                self.demanded_entries -= 1;
            }
        }

        for node in nodes {
            if self.attached_handles.get(&node) != Some(&evicted_handle) {
                continue;
            }
            let id = ReplacedId::new(node);
            match &fallback {
                Some((_, fb_handle, size, None)) => {
                    content.set_image_uploaded(id, *fb_handle, intrinsic.unwrap_or(*size));
                    self.attached_handles.insert(node, *fb_handle);
                }
                Some((_, fb_handle, size, Some((texels, mips)))) => {
                    if content
                        .set_image_shared_mipped(
                            id,
                            *fb_handle,
                            *size,
                            intrinsic.unwrap_or(*size),
                            Arc::clone(texels),
                            mips.clone(),
                        )
                        .is_err()
                    {
                        debug_assert!(false, "a decode checked its own byte count");
                    }
                    self.attached_handles.insert(node, *fb_handle);
                }
                None => {
                    self.detach_node_image(node, content);
                }
            }
        }
        self.retire_handle(evicted_handle, content);
        self.revision += 1;
        freed
    }

    /// Drops decoded texels until `want` bytes have been freed.
    ///
    /// Eviction order:
    /// 1. Unattached non-active variants of live sources.
    /// 2. Orphaned sources nothing shows, coldest first by when their last node left.
    /// 3. Unuploaded active variants of non-visible live sources (`Offscreen` first, then
    ///    in-viewport `opacity: 0`), coldest first, detaching their `ContentCache` copies so
    ///    the backing CPU buffers are actually freed.
    ///
    /// Active variants of visible sources and tiles held as swap placeholders are never evicted.
    pub(crate) fn evict(&mut self, want: u64, content: &mut ContentCache) -> u64 {
        let placeholders = self.placeholder_handles();
        let mut freed = 0;
        let mut evicted_handles = Vec::new();
        for entry in self.entries.values_mut() {
            if freed >= want {
                break;
            }
            if entry.nodes.is_empty() {
                continue;
            }
            let active = entry.active;
            entry.variants.retain(|class, variant| {
                if freed >= want || Some(*class) == active || placeholders.contains(&variant.handle)
                {
                    return true;
                }
                let held = variant.held_bytes();
                if held == 0 {
                    // A pending decode is about to be worth what it cost, and a failure memo is
                    // what stops a broken source being retried every frame.
                    return true;
                }
                freed += held;
                evicted_handles.push(variant.handle);
                false
            });
        }
        if freed < want {
            let mut orphans: Vec<(SourceKey, u64)> = self
                .entries
                .iter()
                .filter(|(_, entry)| {
                    entry.nodes.is_empty()
                        && entry
                            .variants
                            .values()
                            .any(|variant| {
                                variant.held_bytes() > 0 && !placeholders.contains(&variant.handle)
                            })
                })
                .map(|(key, entry)| (key.clone(), entry.orphaned_at))
                .collect();
            orphans.sort_unstable_by_key(|(_, orphaned_at)| *orphaned_at);
            for (key, _) in orphans {
                if freed >= want {
                    break;
                }
                let has_placeholder = self.entries.get(&key).is_some_and(|entry| {
                    entry
                        .variants
                        .values()
                        .any(|variant| placeholders.contains(&variant.handle))
                });
                if has_placeholder {
                    if let Some(entry) = self.entries.get_mut(&key) {
                        entry.variants.retain(|_, variant| {
                            if freed >= want || placeholders.contains(&variant.handle) {
                                return true;
                            }
                            let held = variant.held_bytes();
                            if held == 0 {
                                return true;
                            }
                            freed += held;
                            evicted_handles.push(variant.handle);
                            false
                        });
                    }
                } else if let Some(entry) = self.entries.remove(&key) {
                    freed += entry.held_bytes();
                    for variant in entry.variants.values() {
                        evicted_handles.push(variant.handle);
                    }
                }
            }
        }
        for handle in evicted_handles {
            self.retire_handle(handle, content);
        }
        if freed < want {
            let mut hidden_active: Vec<(u8, u64, SourceKey, Class)> = self
                .entries
                .iter()
                .filter_map(|(key, entry)| {
                    if entry.nodes.is_empty() {
                        return None;
                    }
                    let (rank, since) = match entry.visibility {
                        EntryVisibility::Visible => return None,
                        EntryVisibility::Offscreen { since } => (0u8, since),
                        EntryVisibility::Transparent { since, .. } => (1u8, since),
                    };
                    let active = entry.active?;
                    let variant = entry.variants.get(&active)?;
                    if variant.held_bytes() == 0 || placeholders.contains(&variant.handle) {
                        return None;
                    }
                    Some((rank, since, key.clone(), active))
                })
                .collect();
            hidden_active.sort_unstable_by_key(|(rank, since, _, _)| (*rank, *since));
            for (_, _, key, class) in hidden_active {
                if freed >= want {
                    break;
                }
                freed += self.evict_active_variant(&key, class, content);
            }
        }
        self.recount();
        freed
    }

    /// Releases unuploaded large (`> RETAIN_SMALL_BYTES`) decoded CPU buffers for live sources
    /// that are currently off-screen, once the window has gone idle.
    ///
    /// Visible sources, in-viewport `opacity: 0` fade-in candidates, swap placeholders, small
    /// `<= RETAIN_SMALL_BYTES` pictures, and already-uploaded GPU tiles are left intact.
    pub(crate) fn trim_idle_offscreen(&mut self, content: &mut ContentCache) -> u64 {
        let placeholders = self.placeholder_handles();
        let mut freed = 0u64;
        let mut evicted_handles = Vec::new();
        let mut active_victims: Vec<(SourceKey, Class)> = Vec::new();

        for (key, entry) in &mut self.entries {
            if entry.nodes.is_empty()
                || !matches!(entry.visibility, EntryVisibility::Offscreen { .. })
            {
                continue;
            }
            let active = entry.active;
            entry.variants.retain(|&class, variant| {
                if Some(class) == active {
                    return true;
                }
                let held = variant.held_bytes();
                if held <= RETAIN_SMALL_BYTES
                    || variant.uploaded
                    || content.image_tile_resident(variant.handle)
                    || placeholders.contains(&variant.handle)
                {
                    return true;
                }
                freed += held;
                evicted_handles.push(variant.handle);
                false
            });
            if let Some(active_class) = active
                && let Some(variant) = entry.variants.get(&active_class)
                && variant.held_bytes() > RETAIN_SMALL_BYTES
                && !variant.uploaded
                && !content.image_tile_resident(variant.handle)
                && !placeholders.contains(&variant.handle)
            {
                active_victims.push((key.clone(), active_class));
            }
        }

        for handle in evicted_handles {
            self.retire_handle(handle, content);
        }
        for (key, class) in active_victims {
            freed += self.evict_active_variant(&key, class, content);
        }
        if freed > 0 {
            self.recount();
        }
        freed
    }

    /// Drops every decoded byte, shown or not.
    ///
    /// The shown ones come back: their entries keep their names and demands, and the next settle
    /// re-decodes from the source. What this costs is the decode, which is the honest price of "a
    /// window with every cache empty".
    pub(crate) fn forget(&mut self, content: &mut ContentCache) {
        self.revision += 1;
        for (node, handle) in self.attached_handles.drain() {
            content.remove_image(ReplacedId::new(node));
            self.retired_tiles.insert(handle);
        }
        self.entries.retain(|_, entry| {
            for variant in entry.variants.values() {
                self.retired_tiles.insert(variant.handle);
            }
            if entry.nodes.is_empty() {
                return false;
            }
            for &node in &entry.nodes {
                content.remove_image(ReplacedId::new(node));
            }
            entry.variants.clear();
            entry.active = None;
            entry.attach_owed = true;
            true
        });
        self.sweep_retired_tiles(content);
        self.recount();
    }

    /// Recomputes the byte totals from the entries.
    ///
    /// One walk at each state change rather than increments threaded through every transition,
    /// because the walk is over a handful of sources and the increments were the part that could
    /// silently drift.
    fn recount(&mut self) {
        let placeholders = self.placeholder_handles();
        let mut held = 0;
        let mut evictable = 0;
        let mut demanded = 0;
        for entry in self.entries.values() {
            if entry.demanded.is_some() {
                demanded += 1;
            }
            for (class, variant) in &entry.variants {
                let bytes = variant.held_bytes();
                held += bytes;
                if !Self::is_variant_pinned(entry, *class, variant, &placeholders) {
                    evictable += bytes;
                }
            }
        }
        self.held_bytes = held;
        self.evictable_bytes = evictable;
        self.demanded_entries = demanded;
    }
}

fn is_blob_source(src: &Option<String>) -> bool {
    src.as_deref()
        .is_some_and(|src| src.starts_with("zgui-blob://"))
}

#[cfg(test)]
impl ImageLoader {
    pub(crate) fn decoded_texels_for_tests(&self, src: &str) -> Option<Arc<Vec<u8>>> {
        let entry = self.entries.get(&SourceKey::of(src))?;
        match &entry.variants.get(&entry.active?)?.state {
            VariantState::Ready(decoded) => Some(Arc::clone(&decoded.decoded.texels)),
            _ => None,
        }
    }

    pub(crate) fn attached_handle_for_tests(&self, node: NodeKey) -> Option<u64> {
        self.attached_handles.get(&node).copied()
    }

    pub(crate) fn hold_next_for_tests(&self) -> std::sync::mpsc::Sender<()> {
        self.completed.hold_next()
    }

    /// Files a source as already probed, decoded at its own size, shown by `nodes` and attached,
    /// bypassing the async path.
    ///
    /// The budget tests need entries in known states without an executor to run decodes through;
    /// everything downstream of the state — reports, eviction, forget — is what they assert.
    pub(crate) fn insert_ready_for_tests(
        &mut self,
        src: &str,
        nodes: &[NodeKey],
        decoded: zgui_image::Decoded,
    ) {
        let key = SourceKey::of(src);
        if let Some(previous) = self.entries.remove(&key) {
            for node in previous.nodes {
                self.by_node.remove(&node);
                self.attached_handles.remove(&node);
            }
        }
        self.next_handle += 1;
        let class = decoded.size.width.max(decoded.size.height).max(1);
        let mut variants = FxHashMap::default();
        variants.insert(
            class,
            Variant {
                handle: self.next_handle,
                uploaded: false,
                state: VariantState::Ready(DecodedVariant {
                    decoded: decoded.clone(),
                    mips: Vec::new(),
                }),
            },
        );
        self.clock += 1;
        let entry = Entry {
            intrinsic: Some(decoded.size),
            scalable: false,
            probe: Probe::Done,
            variants,
            active: Some(class),
            demanded: Some(class),
            visibility: EntryVisibility::Visible,
            nodes: nodes.iter().copied().collect(),
            attach_owed: false,
            orphaned_at: if nodes.is_empty() { self.clock } else { 0 },
            generation: 0,
            failure: None,
        };
        for &node in nodes {
            self.by_node.insert(node, key.clone());
            self.attached_handles.insert(node, self.next_handle);
        }
        self.entries.insert(key, entry);
        self.recount();
    }

    /// Whether `src`'s entry currently holds texels.
    pub(crate) fn holds_texels_for_tests(&self, src: &str) -> bool {
        self.entries
            .get(&SourceKey::of(src))
            .is_some_and(|entry| entry.held_bytes() > 0)
    }
}

/// The class `entry`'s demand asks to have decoded, or `None` when nothing has to happen.
///
/// A variant at or above the target, decoded or in flight, satisfies the demand: a bigger picture
/// downscales in the sampler, and decoding a smaller one to save memory is eviction's decision
/// rather than a reflex. This is also the hysteresis — a box oscillating across a class boundary
/// keeps both variants and decodes nothing. A target that already failed stays failed; without
/// the memo a broken source would decode once per frame for ever.
fn wanted_kick(entry: &Entry, max_dimension: u32) -> Option<Class> {
    if matches!(entry.probe, Probe::Failed)
        || matches!(
            entry.visibility,
            EntryVisibility::Offscreen { .. } | EntryVisibility::Transparent { evicted: true, .. }
        )
    {
        return None;
    }
    let target = entry.target_class(max_dimension)?;
    let satisfied = entry.variants.iter().any(|(class, variant)| {
        entry.satisfies(*class, target)
            && matches!(
                variant.state,
                VariantState::Ready(_) | VariantState::Pending | VariantState::Uploaded { .. }
            )
    });
    if satisfied {
        return None;
    }
    if matches!(
        entry.variants.get(&target).map(|variant| &variant.state),
        Some(VariantState::Failed)
    ) {
        return None;
    }
    Some(target)
}

/// Kicks the decode `entry`'s demand asks for, when [`wanted_kick`] says one is missing.
///
/// Free-standing rather than a method so the loader can call it while iterating its own entries.
fn ensure_variant(
    entry: &mut Entry,
    key: &SourceKey,
    completed: &DecodeQueue,
    limits: zgui_image::Limits,
    next_handle: &mut u64,
    kicked: &mut u64,
    decodes_kicked: &mut u64,
) {
    let Some(target) = wanted_kick(entry, limits.max_dimension) else {
        return;
    };
    *next_handle += 1;
    *kicked += 1;
    *decodes_kicked += 1;
    entry.variants.insert(
        target,
        Variant {
            handle: *next_handle,
            uploaded: false,
            state: VariantState::Pending,
        },
    );
    kick_decode(
        key.clone(),
        entry.generation,
        target,
        *next_handle,
        Rc::clone(completed),
        limits,
    );
}

/// Estimates CPU RGBA8 (+ mipchain above 512 px) bytes for an in-flight `VariantState::Pending` job.
fn estimate_pending_decoded_bytes(entry: &Entry, class: Class) -> u64 {
    let (long_edge, short_edge) = match entry.intrinsic {
        Some(native) if native.width > 0 && native.height > 0 => {
            let native_long = native.width.max(native.height);
            let native_short = native.width.min(native.height);
            let long_edge = if entry.scalable {
                class.max(1)
            } else {
                class.min(native_long).max(1)
            };
            let short_edge = ((u64::from(native_short) * u64::from(long_edge))
                .div_ceil(u64::from(native_long)))
            .max(1);
            (u64::from(long_edge), short_edge)
        }
        _ => {
            let side = u64::from(class.max(1));
            (side, side)
        }
    };
    let base = long_edge.saturating_mul(short_edge).saturating_mul(4);
    if long_edge > 512 {
        base.saturating_add(base / 3)
    } else {
        base
    }
}

/// The intrinsic one probe reports: the source's pixel count, read as CSS pixels.
///
/// The 1× reading is deliberate and documented on the element: density descriptors are a
/// vocabulary this framework does not have yet, and guessing from the window's scale would make
/// an image's layout size depend on which monitor it first decoded on.
fn intrinsic_of(native: Size<u32, Device>) -> Intrinsic {
    let size = Size::new(CssPx(native.width as f32), CssPx(native.height as f32));
    Intrinsic {
        size: Some(size),
        ratio: (native.height != 0).then(|| native.width as f32 / native.height as f32),
        baseline: None,
    }
}

/// Starts one header probe off the frame thread, landing its result in `completed`.
///
/// The task is spawned on the UI thread and owns nothing but the queue; the read itself runs on
/// the blocking pool. The wake edge when it finishes is what requests the frame whose settle will
/// apply the result.
fn kick_probe(
    key: SourceKey,
    generation: u64,
    completed: &DecodeQueue,
    limits: zgui_image::Limits,
) {
    if !completed.restricted()
        && let SourceKey::Path(src) = &key
        && let Some(loader) = source_loader()
    {
        let measuring = loader.size(src.clone());
        completed.start_local(key, generation, async move {
            let result = match measuring.await {
                Ok((0, _) | (_, 0)) => Err(zgui_image::DecodeError::Empty),
                Ok((width, height)) => Ok(input::Probed {
                    size: Size::new(width, height),
                    scalable: false,
                }),
                Err(reason) => Err(unloaded(reason)),
            };
            Arrival::Probe(result)
        });
        return;
    }
    let input = completed.input(&key);
    let svg_fonts = completed.svg_fonts();
    completed.start(key, generation, move |key| {
        Arrival::Probe(input.probe(key.name(), limits, svg_fonts.as_deref()))
    });
}

/// Starts one decode off the frame thread, landing its result in `completed`.
///
/// Mip levels for large variants are built on the worker, not on the frame thread.
fn kick_decode(
    key: SourceKey,
    generation: u64,
    class: Class,
    handle: u64,
    completed: DecodeQueue,
    limits: zgui_image::Limits,
) {
    let with_levels = |decoded: zgui_image::Decoded| {
        let mips = zgui_static_core::image_mips(&decoded);
        DecodedVariant { decoded, mips }
    };
    if !completed.restricted()
        && let SourceKey::Path(src) = &key
        && let Some(loader) = source_loader()
    {
        let loading = loader.pixels(src.clone(), class.min(limits.max_dimension));
        completed.start_local(key, generation, async move {
            let result = match loading.await {
                Ok(loaded) if loaded.width == 0 || loaded.height == 0 => {
                    Err(zgui_image::DecodeError::Empty)
                }
                Ok(loaded) => {
                    let decoded = zgui_image::Decoded {
                        size: Size::new(loaded.width, loaded.height),
                        texels: Arc::new(loaded.texels),
                    };
                    // The levels of detail are the one part still filtered here.
                    Ok(zgui_reactive::blocking(move || with_levels(decoded)).await)
                }
                Err(reason) => Err(unloaded(reason)),
            };
            Arrival::Variant(class, handle, result)
        });
        return;
    }
    let input = completed.input(&key);
    let svg_fonts = completed.svg_fonts();
    completed.start(key, generation, move |key| {
        let decoded = input
            .decode(key.name(), class, limits, svg_fonts.as_deref())
            .map(with_levels);
        Arrival::Variant(class, handle, decoded)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A ready variant of `long` texels on its long edge, one texel high.
    fn ready(long: u32) -> Variant {
        Variant {
            handle: u64::from(long),
            uploaded: false,
            state: VariantState::Ready(DecodedVariant {
                decoded: zgui_image::Decoded {
                    size: Size::new(long, 1),
                    texels: Arc::new(vec![0; (long * 4) as usize]),
                },
                mips: Vec::new(),
            }),
        }
    }

    /// An entry for a 3000×2000 source with `demand` device pixels of long edge.
    fn entry(demand: u32) -> Entry {
        let mut entry = Entry::probing();
        entry.probe = Probe::Done;
        entry.intrinsic = Some(Size::new(3000, 2000));
        entry.demanded = Some(demand);
        entry
    }

    #[test]
    fn a_thumbnail_demand_decodes_the_thumbnail_class_and_never_the_source() {
        assert_eq!(entry(64).target_class(4096), Some(64));
        assert_eq!(entry(65).target_class(4096), Some(128));
        assert_eq!(
            entry(2500).target_class(4096),
            Some(3000),
            "a demand past the ladder decodes the source's own long edge"
        );
        assert_eq!(
            entry(2500).target_class(2048),
            Some(2048),
            "and the decode limit caps it"
        );
        let mut small = entry(500);
        small.intrinsic = Some(Size::new(96, 64));
        assert_eq!(
            small.target_class(4096),
            Some(96),
            "a source smaller than its box is decoded once, at its own size"
        );
    }

    #[test]
    fn a_demand_kicks_before_the_probe_answers_and_no_layout_kicks_nothing() {
        let mut unprobed = entry(64);
        unprobed.intrinsic = None;
        assert_eq!(
            wanted_kick(&unprobed, 4096),
            Some(64),
            "the probe and the decode run side by side: a decode never upscales, so the \
             demanded class is safe to kick before the extent is known"
        );
        let mut unmeasured = entry(64);
        unmeasured.demanded = None;
        assert_eq!(
            wanted_kick(&unmeasured, 4096),
            None,
            "the box sizes the class"
        );
    }

    #[test]
    fn a_larger_variant_satisfies_a_smaller_demand_so_oscillation_decodes_nothing() {
        let mut entry = entry(129);
        entry.variants.insert(128, ready(128));
        entry.variants.insert(256, ready(256));
        assert_eq!(
            wanted_kick(&entry, 4096),
            None,
            "256 covers a demand of 129"
        );
        entry.demanded = Some(128);
        assert_eq!(wanted_kick(&entry, 4096), None, "and 128 covers 128 again");
        entry.demanded = Some(300);
        assert_eq!(
            wanted_kick(&entry, 4096),
            Some(512),
            "only a demand nothing covers decodes"
        );
    }

    #[test]
    fn an_in_flight_or_failed_target_is_not_kicked_again() {
        let mut waiting = entry(100);
        waiting.variants.insert(
            128,
            Variant {
                handle: 1,
                uploaded: false,
                state: VariantState::Pending,
            },
        );
        assert_eq!(wanted_kick(&waiting, 4096), None, "the decode is coming");
        let mut broken = entry(100);
        broken.variants.insert(
            128,
            Variant {
                handle: 1,
                uploaded: false,
                state: VariantState::Failed,
            },
        );
        assert_eq!(wanted_kick(&broken, 4096), None, "a failure is a memo");
    }

    #[test]
    fn the_attached_variant_is_the_smallest_sufficient_one_or_the_largest_there_is() {
        let mut entry = entry(200);
        entry.variants.insert(128, ready(128));
        entry.variants.insert(256, ready(256));
        entry.variants.insert(1024, ready(1024));
        assert_eq!(
            entry.best_attachable(4096),
            Some(256),
            "256 is the smallest that covers a demand of 200"
        );
        entry.demanded = Some(2000);
        assert_eq!(
            entry.best_attachable(4096),
            Some(1024),
            "nothing covers 2000, so the largest stands in while the decode runs"
        );
    }

    #[test]
    fn release_gives_back_large_resident_texels_and_keeps_small_or_unuploaded_ones() {
        let node = zgui_dom::NodeKey::new(
            7,
            zgui_arena::Generation::FIRST,
            zgui_arena::DomainId::FIRST,
        );
        let mut loader = ImageLoader::new(IntrinsicTable::new(), 4096);

        // A large picture whose tile is resident, and a small one likewise.
        loader.insert_ready_for_tests(
            "large.png",
            &[node],
            zgui_image::Decoded {
                size: Size::new(512, 512),
                texels: Arc::new(vec![0; 512 * 512 * 4]),
            },
        );
        loader.insert_ready_for_tests(
            "small.png",
            &[],
            zgui_image::Decoded {
                size: Size::new(4, 4),
                texels: Arc::new(vec![0; 64]),
            },
        );

        let freed = loader.release_uploaded(|_| false);
        assert_eq!(freed, 0, "a tile nobody vouches for keeps its texels");

        let freed = loader.release_uploaded(|_| true);
        assert_eq!(
            freed,
            512 * 512 * 4,
            "the large picture settles into its tile"
        );
        assert!(
            !loader.holds_texels_for_tests("large.png"),
            "its host copy is gone"
        );
        assert!(
            loader.holds_texels_for_tests("small.png"),
            "a small picture keeps its copy: re-decoding it costs more than holding it"
        );
    }

    #[test]
    fn eviction_takes_unattached_variants_first_and_never_the_attached_one() {
        let node = zgui_dom::NodeKey::new(
            7,
            zgui_arena::Generation::FIRST,
            zgui_arena::DomainId::FIRST,
        );
        let mut loader = ImageLoader::new(IntrinsicTable::new(), 4096);
        let key = SourceKey::of("photo.png");
        let mut shown = entry(200);
        shown.variants.insert(128, ready(128));
        shown.variants.insert(1024, ready(1024));
        shown.active = Some(1024);
        shown.nodes.insert(node);
        loader.by_node.insert(node, key.clone());
        loader.entries.insert(key.clone(), shown);
        loader.recount();
        assert_eq!(loader.held_bytes(), (128 + 1024) * 4);
        assert_eq!(
            loader.evictable_bytes(),
            128 * 4,
            "the unattached variant is the evictable part"
        );

        let mut content = ContentCache::new(zgui_atlas::AtlasLimits::default());
        let freed = loader.evict(u64::MAX, &mut content);
        assert_eq!(freed, 128 * 4, "the attached variant is never touched");
        assert_eq!(loader.held_bytes(), 1024 * 4);
        assert_eq!(loader.evictable_bytes(), 0);
    }

    #[test]
    fn orphans_are_evicted_coldest_first() {
        let mut loader = ImageLoader::new(IntrinsicTable::new(), 4096);
        let picture = |side: u32| zgui_image::Decoded {
            size: Size::new(side, side),
            texels: Arc::new(vec![0; (side * side * 4) as usize]),
        };
        // Orphaned in this order, so "coldest" has a defined meaning.
        loader.insert_ready_for_tests("first.png", &[], picture(4));
        loader.insert_ready_for_tests("second.png", &[], picture(4));
        loader.insert_ready_for_tests("third.png", &[], picture(4));

        let mut content = ContentCache::new(zgui_atlas::AtlasLimits::default());
        let freed = loader.evict(1, &mut content);
        assert_eq!(freed, 4 * 4 * 4, "one entry was enough for one byte");
        assert!(
            !loader.holds_texels_for_tests("first.png"),
            "the coldest orphan goes first"
        );
        assert!(loader.holds_texels_for_tests("second.png"));
        assert!(loader.holds_texels_for_tests("third.png"));

        loader.evict(1, &mut content);
        assert!(
            !loader.holds_texels_for_tests("second.png"),
            "and then the next coldest"
        );
        assert!(loader.holds_texels_for_tests("third.png"));
    }

    #[test]
    fn scalable_entries_target_exact_demand_above_intrinsic_and_cap_at_limit() {
        let mut svg = entry(1280);
        svg.intrinsic = Some(Size::new(640, 150));
        svg.scalable = true;
        assert_eq!(
            svg.target_class(4096),
            Some(1280),
            "2x HiDPI SVG supersedes its 640px intrinsic extent without LADDER overshoot"
        );

        svg.demanded = Some(460);
        assert_eq!(
            svg.target_class(4096),
            Some(460),
            "fractional pane widths keep exact device demand rather than 512px downsampling"
        );
        svg.variants.insert(640, ready(640));
        assert_eq!(
            wanted_kick(&svg, 4096),
            Some(460),
            "scalable entries re-rasterize to exact demand instead of reusing a mismatched class"
        );
        svg.variants.insert(300, ready(300));
        assert_eq!(
            svg.best_attachable(4096),
            Some(300),
            "closest attachable variant stands in while exact 460px variant decodes (|460-300| < |460-640|)"
        );
        svg.variants.insert(460, ready(460));
        assert_eq!(svg.best_attachable(4096), Some(460));

        svg.demanded = Some(8192);
        assert_eq!(
            svg.target_class(2048),
            Some(2048),
            "max_dimension still bounds scalable rasterization"
        );
    }

    #[test]
    fn raw_rgba_blobs_attach_synchronously_in_a_single_settle_without_blank_frames() {
        let blobs = crate::ImageBlobs::new(1);
        let first = blobs
            .register_raw_rgba(2, 2, Arc::new([255, 0, 0, 255].repeat(4)), true)
            .unwrap();
        let second = blobs
            .register_raw_rgba(3, 2, Arc::new([0, 0, 255, 255].repeat(6)), true)
            .unwrap();

        let document = Rc::new(RefCell::new(Document::new()));
        let node = {
            let doc = document.borrow();
            let index = doc
                .edit(&zgui_dom::EverythingMatters, |edit| {
                    let root = edit.create_element(zgui_interned::ElementName::new("box"));
                    edit.insert_before(doc.document_index(), root, None);
                    let img = edit.create_element(zgui_interned::ElementName::new("image"));
                    edit.insert_before(root, img, None);
                    img
                })
                .unwrap();
            doc.store().key_of(index)
        };

        let mut loader = ImageLoader::new(IntrinsicTable::new(), 4096);
        loader.configure(crate::ImagePolicy::package_assets([]).with_blobs(blobs.clone()));
        let mut content = ContentCache::new(zgui_atlas::AtlasLimits::default());

        loader
            .pending
            .borrow_mut()
            .push((node, Some(first.clone())));
        assert!(
            !loader.settle(&document, &mut content),
            "RawRgba must settle synchronously without kicking background tasks"
        );
        assert_eq!(loader.kicked, 0);
        assert_eq!(
            &loader.decoded_texels_for_tests(&first).unwrap()[..4],
            &[255, 0, 0, 255]
        );
        let first_entry = loader.entries.get(&SourceKey::of(&first)).unwrap();
        assert_eq!(first_entry.active, Some(2));
        assert!(!first_entry.attach_owed);
        assert_eq!(content.image_bytes(), 16);

        // Swapping to a new RawRgba crop attaches immediately in the same settle pass.
        loader
            .pending
            .borrow_mut()
            .push((node, Some(second.clone())));
        assert!(!loader.settle(&document, &mut content));
        assert_eq!(loader.kicked, 0);
        assert_eq!(
            &loader.decoded_texels_for_tests(&second).unwrap()[..4],
            &[0, 0, 255, 255]
        );
        let second_entry = loader.entries.get(&SourceKey::of(&second)).unwrap();
        assert_eq!(second_entry.active, Some(3));
        assert!(!second_entry.attach_owed);
        assert_eq!(content.image_bytes(), 24);
    }

    #[test]
    fn demand_idle_clears_orphaned_demanded_entries_before_skipping() {
        let mut loader = ImageLoader::new(IntrinsicTable::new(), 4096);
        assert!(loader.is_demand_idle());

        let node = zgui_dom::NodeKey::new(
            9,
            zgui_arena::Generation::FIRST,
            zgui_arena::DomainId::FIRST,
        );
        loader.insert_ready_for_tests(
            "shown.png",
            &[node],
            zgui_image::Decoded {
                size: Size::new(4, 4),
                texels: Arc::new(vec![0; 64]),
            },
        );
        assert!(!loader.is_demand_idle());
        assert_eq!(loader.live_node_count(), 1);

        // Detach the node while leaving an orphaned entry whose `demanded` is still `Some`.
        let mut content = ContentCache::new(zgui_atlas::AtlasLimits::default());
        loader.retain(|_| false, &mut content);
        assert_eq!(loader.live_node_count(), 0);
        assert!(
            !loader.is_demand_idle(),
            "an orphaned entry with stale `demanded` still needs one observe_demand pass to clear"
        );

        let layout = LayoutStore::new(zgui_arena::DocumentId::FIRST);
        let rev_before = loader.revision();
        assert!(!loader.observe_demand(&layout, 1.0, None));
        assert!(loader.revision() > rev_before);
        assert!(loader.is_demand_idle());
    }

    #[test]
    fn memory_snapshot_tracks_sources_in_flight_progression_and_release_uploaded() {
        use crate::budget::{BufferIdentity, EncodedSourceKind};

        let png: Arc<[u8]> = Arc::from(include_bytes!("../tests/fixtures/red2x2.png").as_slice());
        let unused_png: Arc<[u8]> = Arc::from(vec![1u8, 2, 3, 4, 5]);
        let fixture_bytes: Arc<[u8]> = Arc::from(vec![9u8, 8, 7]);
        let blobs = crate::ImageBlobs::new(7);
        let encoded_blob_bytes: Arc<[u8]> = Arc::from(vec![4u8, 5, 6, 7]);
        let _encoded_blob_uri = blobs
            .register(Arc::clone(&encoded_blob_bytes))
            .expect("blob registers");
        let raw_pixels: Arc<Vec<u8>> = Arc::new([255u8, 0, 0, 255].repeat(4));
        let raw_blob_uri = blobs
            .register_raw_rgba(2, 2, Arc::clone(&raw_pixels), true)
            .expect("raw blob registers");

        let document = Rc::new(RefCell::new(Document::new()));
        let (node_asset, node_raw) = {
            let doc = document.borrow();
            let (n1, n2) = doc
                .edit(&zgui_dom::EverythingMatters, |edit| {
                    let root = edit.create_element(zgui_interned::ElementName::new("box"));
                    edit.insert_before(doc.document_index(), root, None);
                    let a = edit.create_element(zgui_interned::ElementName::new("image"));
                    let b = edit.create_element(zgui_interned::ElementName::new("image"));
                    edit.insert_before(root, a, None);
                    edit.insert_before(root, b, None);
                    (a, b)
                })
                .unwrap();
            (doc.store().key_of(n1), doc.store().key_of(n2))
        };

        let mut loader = ImageLoader::new(IntrinsicTable::new(), 4096);
        loader.configure(
            crate::ImagePolicy::package_only([
                ("red.png".to_owned(), Arc::clone(&png)),
                ("unused.png".to_owned(), Arc::clone(&unused_png)),
            ])
            .with_fixture_files(
                &["/fixtures".to_owned()],
                [(
                    "file:///fixtures/f.png".to_owned(),
                    Arc::clone(&fixture_bytes),
                )],
            )
            .with_blobs(blobs.clone()),
        );
        let mut content = ContentCache::new(zgui_atlas::AtlasLimits::default());

        // Stage 0: hold the header probe on red.png; attach raw_blob synchronously.
        let release_probe = loader.hold_next_for_tests();
        loader
            .pending
            .borrow_mut()
            .push((node_asset, Some("red.png".to_owned())));
        loader
            .pending
            .borrow_mut()
            .push((node_raw, Some(raw_blob_uri.clone())));
        assert!(!loader.settle(&document, &mut content));
        assert_eq!(loader.probes_kicked(), 1);
        assert_eq!(loader.decodes_kicked(), 0);

        let snap = loader.memory_snapshot();
        assert_eq!(snap.legacy_registered_bytes, 0);
        assert_eq!(snap.in_flight_pending_probes, 1);
        assert_eq!(snap.in_flight_pending_decodes, 0);
        assert_eq!(snap.live_sources, 2);
        assert_eq!(snap.orphaned_sources, 0);
        assert_eq!(
            snap.ready_variants, 1,
            "raw RGBA blob attached synchronously"
        );
        assert_eq!(snap.decoded.resident_bytes, 16);
        assert_eq!(snap.decoded.pinned_bytes, 16);
        assert_eq!(snap.decoded.evictable_bytes, 0);

        // Verify exact BufferIdentity & referenced_by_surface for all 4 source kinds.
        let find = |kind: EncodedSourceKind, buf: &[u8]| {
            snap.encoded_sources
                .iter()
                .find(|s| s.kind == kind && s.identity == BufferIdentity::of_slice(buf))
                .copied()
                .expect("expected encoded source in snapshot")
        };
        let s_red = find(EncodedSourceKind::PackageAsset, &png);
        assert_eq!(s_red.bytes, png.len() as u64);
        assert!(s_red.referenced_by_surface);
        let s_unused = find(EncodedSourceKind::PackageAsset, &unused_png);
        assert!(!s_unused.referenced_by_surface);
        let s_fixture = find(EncodedSourceKind::FixtureFile, &fixture_bytes);
        assert!(!s_fixture.referenced_by_surface);
        let s_enc_blob = find(EncodedSourceKind::BlobEncoded, &encoded_blob_bytes);
        assert!(!s_enc_blob.referenced_by_surface);
        let s_raw_blob = find(EncodedSourceKind::BlobRawRgba, &raw_pixels);
        assert!(s_raw_blob.referenced_by_surface);

        // Release probe and settle it so intrinsic (2x2) is known.
        release_probe.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !loader.poll_barrier() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(!loader.settle(&document, &mut content));
        assert_eq!(loader.memory_snapshot().in_flight_pending_probes, 0);

        // Stage 1: kick decode while held behind `hold_next_for_tests()`.
        let release_decode = loader.hold_next_for_tests();
        let red_key = SourceKey::of("red.png");
        loader.entries.get_mut(&red_key).unwrap().demanded = Some(64);
        loader.recount();
        assert!(!loader.settle(&document, &mut content));
        assert_eq!(loader.probes_kicked(), 1);
        assert_eq!(loader.decodes_kicked(), 1);

        let snap_pending = loader.memory_snapshot();
        assert_eq!(snap_pending.in_flight_pending_decodes, 1);
        assert_eq!(
            snap_pending.in_flight_estimated_decoded_bytes, 16,
            "2x2 intrinsic caps class 64 at 2x2 RGBA8 (16 bytes)"
        );
        assert_eq!(snap_pending.in_flight_queued_decoded_bytes, 0);
        assert_eq!(snap_pending.decoded.resident_bytes, 16);

        // Stage 2: release decode and publish to `Tasks::ready`, BEFORE `settle()`.
        release_decode.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !loader.poll_barrier() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let snap_queued = loader.memory_snapshot();
        assert_eq!(
            snap_queued.in_flight_queued_decoded_bytes, 16,
            "decoded texels queued in Tasks::ready are reported before settle"
        );
        assert_eq!(snap_queued.decoded.resident_bytes, 16);
        assert_eq!(snap_queued.in_flight_queued_buffers.len(), 1);
        assert_eq!(snap_queued.in_flight_queued_buffers[0].len, 16);

        // Stage 3: settle moves queued bytes into decoded resident bytes.
        assert!(!loader.settle(&document, &mut content));
        let snap_settled = loader.memory_snapshot();
        assert_eq!(snap_settled.in_flight_pending_decodes, 0);
        assert_eq!(snap_settled.in_flight_estimated_decoded_bytes, 0);
        assert_eq!(snap_settled.in_flight_queued_decoded_bytes, 0);
        assert!(snap_settled.in_flight_queued_buffers.is_empty());
        assert_eq!(snap_settled.decoded.resident_bytes, 32);
        assert_eq!(snap_settled.decoded.pinned_bytes, 32);
        assert_eq!(snap_settled.ready_variants, 2);
        assert_eq!(snap_settled.uploaded_variants, 0);
        assert_eq!(snap_settled.decoded_buffers.len(), 2);
        assert!(snap_settled.decoded_buffers.iter().all(|b| b.pinned));
        assert!(snap_settled.decoded_buffers.iter().any(|b| {
            b.identity == BufferIdentity::of_slice(raw_pixels.as_slice()) && b.pinned
        }));

        // Check mipchain estimate above 512 px on a pending 1024x512 job.
        let mut big = entry(1024);
        big.intrinsic = Some(Size::new(1024, 512));
        assert_eq!(
            estimate_pending_decoded_bytes(&big, 1024),
            1024 * 512 * 4 + (1024 * 512 * 4) / 3
        );
    }

    #[test]
    fn demanded_entries_counter_stays_exact_across_evict_forget_and_replace_policy() {
        let picture = |side: u32| zgui_image::Decoded {
            size: Size::new(side, side),
            texels: Arc::new(vec![0; (side * side * 4) as usize]),
        };
        let node = zgui_dom::NodeKey::new(
            11,
            zgui_arena::Generation::FIRST,
            zgui_arena::DomainId::FIRST,
        );
        let mut content = ContentCache::new(zgui_atlas::AtlasLimits::default());

        // 1. Evicting orphaned demanded entries decrements demanded_entries until idle.
        let mut loader = ImageLoader::new(IntrinsicTable::new(), 4096);
        loader.insert_ready_for_tests("orphan_a.png", &[], picture(4));
        loader.insert_ready_for_tests("orphan_b.png", &[], picture(4));
        assert_eq!(loader.demanded_entries, 2);
        assert!(!loader.is_demand_idle());

        assert_eq!(loader.evict(1, &mut content), 4 * 4 * 4);
        assert_eq!(loader.demanded_entries, 1);
        assert!(!loader.is_demand_idle());

        assert_eq!(loader.evict(u64::MAX, &mut content), 4 * 4 * 4);
        assert_eq!(loader.demanded_entries, 0);
        assert!(loader.is_demand_idle());

        // 2. `forget` drops orphaned entries while preserving live entries' demanded count.
        loader.insert_ready_for_tests("live.png", &[node], picture(4));
        loader.insert_ready_for_tests("orphan_c.png", &[], picture(4));
        assert_eq!(loader.demanded_entries, 2);
        assert!(!loader.is_demand_idle());

        loader.forget(&mut content);
        assert_eq!(loader.demanded_entries, 1);
        assert!(!loader.is_demand_idle());

        // 3. `replace_policy` drains all entries and returns demanded_entries to zero.
        let document = Rc::new(RefCell::new(Document::new()));
        loader.replace_policy(crate::ImagePolicy::default(), &document, &mut content);
        assert_eq!(loader.demanded_entries, 0);
        assert!(loader.is_demand_idle());
    }

    #[test]
    fn premultiplied_raw_rgba_shares_arc_allocation_and_reports_decoded_buffer_identities() {
        use crate::budget::{BufferIdentity, DecodedBufferSnapshot};

        let blobs = crate::ImageBlobs::new(31);
        // > 512 px wide and > RETAIN_SMALL_BYTES (64 KiB) so mip levels are built and
        // `release_uploaded` clears the loader's CPU copy.
        let premul_pixels = Arc::new([128u8, 64, 32, 128].repeat(520 * 64));
        let premul_uri = blobs
            .register_raw_rgba(520, 64, Arc::clone(&premul_pixels), true)
            .unwrap();

        let straight_bytes = vec![255u8, 2, 0, 128, 23, 45, 67, 0, 12, 34, 56, 255];
        let straight_pixels = Arc::new(straight_bytes.clone());
        let straight_uri = blobs
            .register_raw_rgba(3, 1, Arc::clone(&straight_pixels), false)
            .unwrap();

        let document = Rc::new(RefCell::new(Document::new()));
        let (node_premul, node_straight) = {
            let doc = document.borrow();
            let (n1, n2) = doc
                .edit(&zgui_dom::EverythingMatters, |edit| {
                    let root = edit.create_element(zgui_interned::ElementName::new("box"));
                    edit.insert_before(doc.document_index(), root, None);
                    let a = edit.create_element(zgui_interned::ElementName::new("image"));
                    let b = edit.create_element(zgui_interned::ElementName::new("image"));
                    edit.insert_before(root, a, None);
                    edit.insert_before(root, b, None);
                    (a, b)
                })
                .unwrap();
            (doc.store().key_of(n1), doc.store().key_of(n2))
        };

        let mut loader = ImageLoader::new(IntrinsicTable::new(), 4096);
        loader.configure(crate::ImagePolicy::package_assets([]).with_blobs(blobs.clone()));
        let mut content = ContentCache::new(zgui_atlas::AtlasLimits::default());

        loader
            .pending
            .borrow_mut()
            .push((node_premul, Some(premul_uri.clone())));
        loader
            .pending
            .borrow_mut()
            .push((node_straight, Some(straight_uri.clone())));
        assert!(!loader.settle(&document, &mut content));

        let decoded_premul = loader.decoded_texels_for_tests(&premul_uri).unwrap();
        assert!(
            Arc::ptr_eq(&premul_pixels, &decoded_premul),
            "premultiplied RawRgbaBlob must share the exact Arc<Vec<u8>> allocation with zero copy"
        );

        let decoded_straight = loader.decoded_texels_for_tests(&straight_uri).unwrap();
        assert!(
            !Arc::ptr_eq(&straight_pixels, &decoded_straight),
            "non-premultiplied RawRgbaBlob must allocate fresh premultiplied texels"
        );
        assert_eq!(
            decoded_straight.as_slice(),
            &[128, 1, 0, 128, 0, 0, 0, 0, 12, 34, 56, 255]
        );
        assert_eq!(
            straight_pixels.as_slice(),
            straight_bytes.as_slice(),
            "non-premultiplied conversion must never mutate the registered blob buffer"
        );

        let premul_id = BufferIdentity::of_slice(premul_pixels.as_slice());
        let straight_id = BufferIdentity::of_slice(decoded_straight.as_slice());

        let snap = loader.memory_snapshot();
        assert!(snap.decoded_buffers.contains(&DecodedBufferSnapshot {
            identity: premul_id,
            pinned: true,
        }));
        assert!(snap.decoded_buffers.contains(&DecodedBufferSnapshot {
            identity: straight_id,
            pinned: true,
        }));
        assert!(
            snap.decoded_buffers.len() > 2,
            "520x64 image must also report generated mip buffer identities"
        );

        // Detaching node_straight makes its small decoded buffer unpinned (evictable).
        loader.retain(|node| node == node_premul, &mut content);
        let snap_orphaned = loader.memory_snapshot();
        assert!(snap_orphaned.decoded_buffers.contains(&DecodedBufferSnapshot {
            identity: premul_id,
            pinned: true,
        }));
        assert!(snap_orphaned.decoded_buffers.contains(&DecodedBufferSnapshot {
            identity: straight_id,
            pinned: false,
        }));

        // Releasing uploaded tiles (> 64 KiB) drops premul_uri's base and mip decoded buffers
        // while keeping the <= 64 KiB straight_uri buffer.
        let freed = loader.release_uploaded(|_| true);
        assert!(freed > RETAIN_SMALL_BYTES);
        let snap_after_release = loader.memory_snapshot();
        assert!(!snap_after_release.decoded_buffers.iter().any(|b| b.identity == premul_id));
        assert_eq!(
            snap_after_release.decoded_buffers,
            vec![DecodedBufferSnapshot {
                identity: straight_id,
                pinned: false,
            }]
        );
    }

    #[test]
    fn evict_drops_offscreen_and_transparent_active_variants_coldest_first_and_protects_placeholders()
    {
        let node = |idx: u32| {
            zgui_dom::NodeKey::new(
                idx,
                zgui_arena::Generation::FIRST,
                zgui_arena::DomainId::FIRST,
            )
        };
        let n_vis = node(1);
        let n_off_old = node(2);
        let n_off_new = node(3);
        let n_trans = node(4);
        let n_swap = node(5);
        let n_off_shared = node(6);

        let mut loader = ImageLoader::new(IntrinsicTable::new(), 4096);
        let mut content = ContentCache::new(zgui_atlas::AtlasLimits::default());

        let mk_decoded = |side: u32, byte: u8| zgui_image::Decoded {
            size: Size::new(side, side),
            texels: Arc::new(vec![byte; (side * side * 4) as usize]),
        };
        // 160x160 RGBA8 == 102,400 B (> RETAIN_SMALL_BYTES).
        let tex_vis = mk_decoded(160, 1);
        let tex_off_old = mk_decoded(160, 2);
        let tex_off_new = mk_decoded(160, 3);
        let tex_trans = mk_decoded(160, 4);
        let tex_placeholder = mk_decoded(160, 5);
        let single_bytes = 160 * 160 * 4u64;

        let off_old_arc = Arc::clone(&tex_off_old.texels);
        let placeholder_arc = Arc::clone(&tex_placeholder.texels);

        loader.insert_ready_for_tests("vis.png", &[n_vis], tex_vis.clone());
        loader.insert_ready_for_tests("off_old.png", &[n_off_old], tex_off_old.clone());
        loader.insert_ready_for_tests("off_new.png", &[n_off_new], tex_off_new.clone());
        loader.insert_ready_for_tests("trans.png", &[n_trans], tex_trans.clone());
        loader.insert_ready_for_tests("holder.png", &[n_off_shared], tex_placeholder.clone());

        // Attach all five to ContentCache as normal active attachments.
        for (n, dec) in [
            (n_vis, &tex_vis),
            (n_off_old, &tex_off_old),
            (n_off_new, &tex_off_new),
            (n_trans, &tex_trans),
            (n_off_shared, &tex_placeholder),
        ] {
            let h = loader.attached_handle_for_tests(n).unwrap();
            content
                .set_image_shared_mipped(
                    ReplacedId::new(n),
                    h,
                    dec.size,
                    dec.size,
                    Arc::clone(&dec.texels),
                    Vec::new(),
                )
                .unwrap();
        }
        // Visible node `n_swap` is swapping to a new unready source while retaining `holder.png`'s
        // handle as its swap placeholder.
        let holder_handle = loader.attached_handle_for_tests(n_off_shared).unwrap();
        loader
            .by_node
            .insert(n_swap, SourceKey::of("next_swap.png"));
        loader.entries.insert(
            SourceKey::of("next_swap.png"),
            Entry {
                nodes: [n_swap].into_iter().collect(),
                ..Entry::probing()
            },
        );
        loader.attached_handles.insert(n_swap, holder_handle);
        content
            .set_image_shared_mipped(
                ReplacedId::new(n_swap),
                holder_handle,
                tex_placeholder.size,
                tex_placeholder.size,
                Arc::clone(&tex_placeholder.texels),
                Vec::new(),
            )
            .unwrap();

        // Mark visibility tiers: off_old (oldest), off_new (newer), trans (opacity 0), holder (offscreen).
        loader
            .entries
            .get_mut(&SourceKey::of("off_old.png"))
            .unwrap()
            .visibility = EntryVisibility::Offscreen { since: 10 };
        loader
            .entries
            .get_mut(&SourceKey::of("off_new.png"))
            .unwrap()
            .visibility = EntryVisibility::Offscreen { since: 20 };
        loader
            .entries
            .get_mut(&SourceKey::of("trans.png"))
            .unwrap()
            .visibility = EntryVisibility::Transparent {
            since: 5,
            evicted: false,
        };
        loader
            .entries
            .get_mut(&SourceKey::of("holder.png"))
            .unwrap()
            .visibility = EntryVisibility::Offscreen { since: 1 };
        loader.recount();

        // Drop local test clones except the two Arc probes so strong_count reflects only loader + content.
        drop(tex_vis);
        drop(tex_off_old);
        drop(tex_off_new);
        drop(tex_trans);
        drop(tex_placeholder);

        assert_eq!(
            loader.evictable_bytes(),
            single_bytes * 3,
            "off_old, off_new, and trans are evictable; vis and placeholder-pinned holder stay pinned"
        );
        assert_eq!(
            Arc::strong_count(&off_old_arc),
            3,
            "test probe + ImageLoader + ContentCache"
        );

        // Evicting 1 byte must take `off_old` (coldest Offscreen, ahead of older Transparent `trans`).
        let freed = loader.evict(1, &mut content);
        assert_eq!(freed, single_bytes);
        assert!(!loader.holds_texels_for_tests("off_old.png"));
        assert_eq!(
            Arc::strong_count(&off_old_arc),
            1,
            "evicting off_old must detach ContentCache so CPU backing allocation is actually freed"
        );
        assert!(loader.holds_texels_for_tests("off_new.png"));
        assert!(loader.holds_texels_for_tests("trans.png"));
        assert!(loader.holds_texels_for_tests("holder.png"));

        // Idle off-screen trim drops remaining large off-screen `off_new` while sparing `trans`,
        // `vis`, and placeholder-pinned `holder`.
        let idle_freed = loader.trim_idle_offscreen(&mut content);
        assert_eq!(idle_freed, single_bytes);
        assert!(!loader.holds_texels_for_tests("off_new.png"));
        assert!(
            loader.holds_texels_for_tests("trans.png"),
            "idle off-screen trim spares in-viewport opacity:0 fade-in candidates"
        );
        assert!(loader.holds_texels_for_tests("vis.png"));
        assert!(loader.holds_texels_for_tests("holder.png"));

        // Aggressive eviction takes `trans` (setting `evicted: true`) and leaves `vis` and `holder` intact.
        let rest_freed = loader.evict(u64::MAX, &mut content);
        assert_eq!(rest_freed, single_bytes);
        assert!(!loader.holds_texels_for_tests("trans.png"));
        assert_eq!(
            loader
                .entries
                .get(&SourceKey::of("trans.png"))
                .unwrap()
                .visibility,
            EntryVisibility::Transparent {
                since: 5,
                evicted: true,
            }
        );
        assert_eq!(
            wanted_kick(loader.entries.get(&SourceKey::of("trans.png")).unwrap(), 4096),
            None,
            "evicted transparent entry must not thrash by re-kicking while still hidden"
        );
        assert!(loader.holds_texels_for_tests("vis.png"));
        assert!(
            loader.holds_texels_for_tests("holder.png"),
            "swap placeholder held by n_swap must never be evicted"
        );
        assert!(Arc::strong_count(&placeholder_arc) >= 3);
    }
}
