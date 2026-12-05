//! Read-only structured memory snapshot types for a [`Window`](crate::Window).
//!
//! These types partition a window's resident memory into non-overlapping domains so
//! inspectors and preview telemetry can aggregate CPU caches, logical atlas sub-attribution,
//! and physical GPU device allocations without double-counting.

/// Allocation identity of an immutable backing byte buffer for cross-surface deduplication.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BufferIdentity {
    /// Start address of the backing byte slice.
    pub ptr: usize,
    /// Length of the backing byte slice in bytes.
    pub len: usize,
}

impl BufferIdentity {
    /// Returns the `(ptr, len)` allocation identity of `bytes`.
    pub fn of_slice(bytes: &[u8]) -> Self {
        Self {
            ptr: bytes.as_ptr() as usize,
            len: bytes.len(),
        }
    }
}

/// Authority category of an in-memory encoded or raw image backing buffer held by a policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodedSourceKind {
    /// Immutable asset declared in the package manifest.
    PackageAsset,
    /// In-memory preview fixture file bound under a granted file prefix.
    FixtureFile,
    /// Encoded bytes registered via session-scoped `ImageBlobs` (`zgui-blob://`).
    BlobEncoded,
    /// Pre-decoded raw RGBA8 pixels registered via session-scoped `ImageBlobs` (`zgui-blob://`).
    BlobRawRgba,
}

/// One policy-held image backing buffer visible to a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EncodedSourceSnapshot {
    /// Backing storage kind.
    pub kind: EncodedSourceKind,
    /// Allocation identity of the immutable buffer slice.
    pub identity: BufferIdentity,
    /// Backing buffer length in bytes.
    pub bytes: u64,
    /// Whether at least one live `<image>` node in this window currently references this source.
    pub referenced_by_surface: bool,
}

/// Allocation identity and pinning status of one decoded CPU texel or mip buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedBufferSnapshot {
    /// Allocation identity `(ptr, len)` of the backing pixel slice (`texels.as_slice()`).
    pub identity: BufferIdentity,
    /// `true` when the owning variant belongs to a live source's active class and cannot be evicted.
    pub pinned: bool,
}

/// Pinned vs. evictable breakdown for a byte-accounted cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BytesPartition {
    /// Total resident bytes currently held.
    pub resident_bytes: u64,
    /// Resident bytes pinned by the live scene or active attachments.
    pub pinned_bytes: u64,
    /// Resident bytes eligible for budget eviction (`resident_bytes - pinned_bytes`).
    pub evictable_bytes: u64,
    /// Configured soft limit in bytes, if the cache has one.
    pub soft_limit_bytes: Option<u64>,
}

/// Pinned vs. evictable breakdown for an entry-counted cache.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EntriesPartition {
    /// Total resident entries currently held.
    pub resident_entries: u64,
    /// Resident entries pinned by active layout or scene state.
    pub pinned_entries: u64,
    /// Resident entries eligible for budget eviction (`resident_entries - pinned_entries`).
    pub evictable_entries: u64,
    /// Configured entry limit, if the cache has one.
    pub limit_entries: Option<u64>,
}

/// Structured CPU image memory snapshot for one window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImageMemorySnapshot {
    /// Policy-held in-memory backing buffers (`Arc<[u8]>` or `Arc<Vec<u8>>`) visible to this surface,
    /// carrying allocation identity `(ptr, len)` for exact cross-surface physical-RAM dedup.
    pub encoded_sources: Vec<EncodedSourceSnapshot>,
    /// Legacy `zgui-bytes:` registry bytes (always 0 under restricted package policies).
    pub legacy_registered_bytes: u64,
    /// Allocation identities of live legacy `zgui-bytes:` registry buffers visible to this
    /// unrestricted window (empty under restricted package policies). Never serialized.
    pub legacy_registered_buffers: Vec<BufferIdentity>,
    /// Decoded CPU texel and mipchain bytes held by the loader (`VariantState::Ready`) and any
    /// retained `ContentCache` image attachments not already present in the loader.
    pub decoded: BytesPartition,
    /// Decoded CPU texel and mipchain buffer identities for every `VariantState::Ready` variant
    /// and retained `ContentCache` image attachment.
    ///
    /// The sum of `identity.len` matches `decoded.resident_bytes`; pinned/evictable subsets match
    /// `decoded.pinned_bytes` / `decoded.evictable_bytes`. Never serialized to external telemetry.
    pub decoded_buffers: Vec<DecodedBufferSnapshot>,
    /// Exact CPU texel+mip bytes already decoded and queued in `Tasks::ready` / `Batch::arrived`.
    pub in_flight_queued_decoded_bytes: u64,
    /// Allocation identities of decoded CPU texel and mipchain buffers queued in
    /// `Tasks::ready` and strict-mode `Batch::arrived`.
    ///
    /// The sum of `len` matches `in_flight_queued_decoded_bytes`. Never serialized to external telemetry.
    pub in_flight_queued_buffers: Vec<BufferIdentity>,
    /// Aspect-aware RGBA8 (+ mip factor above 512 px) estimate for `VariantState::Pending` jobs.
    pub in_flight_estimated_decoded_bytes: u64,
    /// Number of variant decode tasks currently in `VariantState::Pending`.
    pub in_flight_pending_decodes: usize,
    /// Number of source header probe tasks currently in `Probe::Pending`.
    pub in_flight_pending_probes: usize,
    /// Number of tracked sources with at least one live `<image>` node.
    pub live_sources: usize,
    /// Number of cached sources with zero live `<image>` nodes.
    pub orphaned_sources: usize,
    /// Number of variants holding decoded CPU texels (`VariantState::Ready`).
    pub ready_variants: usize,
    /// Number of variants whose CPU texels were released after GPU tile upload (`VariantState::Uploaded`).
    pub uploaded_variants: usize,
}

/// Logical sub-attribution of resident atlas allocations.
///
/// This is a sub-attribution of [`GpuDeviceSnapshot::atlases_bytes`] ONLY;
/// callers MUST NEVER add these figures to [`GpuDeviceSnapshot::total_device_bytes`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AtlasLogicalSnapshot {
    /// Logical glyph and image tile bytes (total atlas resident minus vector layers).
    pub glyph_and_image: BytesPartition,
    /// Logical cached vector-layer bytes inside the atlas.
    pub vector_layers: BytesPartition,
    /// Vector-layer bytes currently held by retained paint records.
    pub vector_layers_held_bytes: u64,
    /// Total logical bytes resident across all atlas pools.
    pub total_logical_bytes: u64,
    /// Atlas upload bytes staged on the CPU and awaiting flush to the GPU.
    pub pending_upload_bytes: u64,
    /// Number of atlas textures allocated.
    pub textures: usize,
    /// Total number of resident tiles across all atlas pools.
    pub tiles: usize,
    /// Number of atlas tiles currently referenced by retained records or live attachments.
    pub referenced_tiles: usize,
    /// Number of glyph cache entries currently retained in `ContentCache`.
    pub glyphs_held_entries: usize,
}

/// Physical GPU device memory snapshot for one window's renderer and embeds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuDeviceSnapshot {
    /// Fixed renderer/rasteriser device allocations.
    pub fixed_bytes: u64,
    /// Render target allocations (composed target and group targets).
    pub targets_bytes: u64,
    /// Scratch target allocations (marks scratch, shift scratch, raster scratch).
    pub scratch_bytes: u64,
    /// Physical GPU atlas textures backing [`AtlasLogicalSnapshot`].
    pub atlases_bytes: u64,
    /// Vertex, index, uniform, and staging buffers.
    pub buffers_bytes: u64,
    /// Sub-breakdown of pooled render targets (`pinned = lent`); NOT added again to `total_device_bytes`.
    pub pooled_targets: BytesPartition,
    /// Cumulative leases served from the render target pool.
    pub pooled_target_leases: u64,
    /// Embedded surface textures allocated by callback/software presentation on our device.
    pub embed_callback_owned_bytes: u64,
    /// Diagnostic only (external producer DMA-BUF textures); NOT included in `total_device_bytes`.
    pub embed_producer_owned_bytes: u64,
    /// Total device bytes owned by this window (`fixed + targets + scratch + atlases + buffers + embed_callback_owned`).
    pub total_device_bytes: u64,
}

/// Complete live, read-only memory snapshot of one [`Window`](crate::Window).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowMemorySnapshot {
    /// Current budget epoch (`Window::budget_epoch().get()`).
    pub budget_epoch: u64,
    /// CPU encoded, decoded, and in-flight image memory.
    pub images: ImageMemorySnapshot,
    /// Retained display-list paint chunks.
    pub paint_chunks: BytesPartition,
    /// Shaped paragraph cache entries.
    pub shaped_paragraphs: EntriesPartition,
    /// Placed vector drawing cache entries.
    pub placed_vector_drawings: EntriesPartition,
    /// Logical atlas sub-attribution of `gpu.atlases_bytes`.
    pub atlas_logical: AtlasLogicalSnapshot,
    /// Physical GPU device allocations.
    pub gpu: GpuDeviceSnapshot,
}
