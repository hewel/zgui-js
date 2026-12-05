//! Cross-surface read-only memory ledger aggregating four strictly separated domains:
//! - `process`: OS `/proc/self/smaps_rollup` metrics (`rss`, `pss`, `uss`, etc.)
//! - `js`: V8 isolate heap / ArrayBuffer usage and compute-worker reserved heap
//! - `cpu`: host/runtime CPU caches with physical-allocation dedup of shared encoded assets
//! - `gpu`: physical GPU device allocations (with logical atlas & pooled target sub-attributions)
//!
//! Pure telemetry only: never allocates/mutates caches, never enforces eviction caps,
//! never exposes raw bytes/URIs/paths, and redacts lock-surface metadata.

use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use zgui::{
    runtime::{
        Runtime, WindowMemorySnapshot,
        budget::{
            AtlasLogicalSnapshot, BufferIdentity, BytesPartition, EncodedSourceKind,
            EntriesPartition, GpuDeviceSnapshot,
        },
    },
    view::DocumentId,
};

use crate::{
    session::{ProcessMemory, Session, sample_process_memory},
    work::ImagePoolLedgerSnapshot,
};

pub(crate) const MEMORY_LEDGER_SCHEMA_VERSION: u32 = 1;
pub(crate) const LOCK_SURFACE_REDACTED_NAME: &str = "<lock-surface>";
const UNOWNED_SURFACE_NAME: &str = "<unowned>";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProcessMemoryLedger {
    pub rss_bytes: u64,
    pub pss_bytes: u64,
    pub pss_anon_bytes: u64,
    pub pss_file_bytes: u64,
    pub private_clean_bytes: u64,
    pub private_dirty_bytes: u64,
    pub uss_bytes: u64,
}

impl From<ProcessMemory> for ProcessMemoryLedger {
    fn from(pm: ProcessMemory) -> Self {
        Self {
            rss_bytes: pm.rss_bytes,
            pss_bytes: pm.pss_bytes,
            pss_anon_bytes: pm.pss_anon_bytes,
            pss_file_bytes: pm.pss_file_bytes,
            private_clean_bytes: pm.private_clean_bytes,
            private_dirty_bytes: pm.private_dirty_bytes,
            uss_bytes: pm.uss_bytes,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionJsMemoryLedger {
    pub generation: u64,
    /// V8 managed heap + ArrayBuffer live usage (`JsRuntime::memory_usage_bytes`).
    pub used_heap_bytes: u64,
    pub peak_heap_bytes: u64,
    /// Sub-attribution of `used_heap_bytes` for live ArrayBuffer backing stores.
    pub array_buffer_live_bytes: u64,
    pub array_buffer_peak_bytes: u64,
    pub memory_limit_bytes: u64,
    pub stack_limit_bytes: u64,
    /// Separately reserved compute-worker isolate heap budget (not part of `used_heap_bytes`).
    pub worker_reserved_heap_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JsMemoryLedger {
    pub used_heap_bytes: u64,
    pub peak_heap_bytes: u64,
    pub array_buffer_live_bytes: u64,
    pub array_buffer_peak_bytes: u64,
    pub worker_reserved_heap_bytes: u64,
    pub sessions: Vec<SessionJsMemoryLedger>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BytesPartitionLedger {
    pub resident_bytes: u64,
    pub pinned_bytes: u64,
    pub evictable_bytes: u64,
    pub soft_limit_bytes: Option<u64>,
}

impl From<BytesPartition> for BytesPartitionLedger {
    fn from(part: BytesPartition) -> Self {
        Self {
            resident_bytes: part.resident_bytes,
            pinned_bytes: part.pinned_bytes,
            evictable_bytes: part.evictable_bytes,
            soft_limit_bytes: part.soft_limit_bytes,
        }
    }
}

impl BytesPartitionLedger {
    fn saturating_add_assign(&mut self, other: Self) {
        self.resident_bytes = self.resident_bytes.saturating_add(other.resident_bytes);
        self.pinned_bytes = self.pinned_bytes.saturating_add(other.pinned_bytes);
        self.evictable_bytes = self.evictable_bytes.saturating_add(other.evictable_bytes);
        self.soft_limit_bytes = sum_optional(self.soft_limit_bytes, other.soft_limit_bytes);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EntriesPartitionLedger {
    pub resident_entries: u64,
    pub pinned_entries: u64,
    pub evictable_entries: u64,
    pub limit_entries: Option<u64>,
}

impl From<EntriesPartition> for EntriesPartitionLedger {
    fn from(part: EntriesPartition) -> Self {
        Self {
            resident_entries: part.resident_entries,
            pinned_entries: part.pinned_entries,
            evictable_entries: part.evictable_entries,
            limit_entries: part.limit_entries,
        }
    }
}

impl EntriesPartitionLedger {
    fn saturating_add_assign(&mut self, other: Self) {
        self.resident_entries = self.resident_entries.saturating_add(other.resident_entries);
        self.pinned_entries = self.pinned_entries.saturating_add(other.pinned_entries);
        self.evictable_entries = self
            .evictable_entries
            .saturating_add(other.evictable_entries);
        self.limit_entries = sum_optional(self.limit_entries, other.limit_entries);
    }
}

/// Logical sub-attribution of [`GpuMemoryLedger::atlases_bytes`].
/// NEVER add these bytes to [`GpuMemoryLedger::total_device_bytes`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AtlasLogicalLedger {
    pub glyph_and_image: BytesPartitionLedger,
    pub vector_layers: BytesPartitionLedger,
    pub vector_layers_held_bytes: u64,
    pub total_logical_bytes: u64,
    pub pending_upload_bytes: u64,
    pub textures: usize,
    pub tiles: usize,
    pub referenced_tiles: usize,
    pub glyphs_held_entries: usize,
}

impl From<AtlasLogicalSnapshot> for AtlasLogicalLedger {
    fn from(atlas: AtlasLogicalSnapshot) -> Self {
        Self {
            glyph_and_image: atlas.glyph_and_image.into(),
            vector_layers: atlas.vector_layers.into(),
            vector_layers_held_bytes: atlas.vector_layers_held_bytes,
            total_logical_bytes: atlas.total_logical_bytes,
            pending_upload_bytes: atlas.pending_upload_bytes,
            textures: atlas.textures,
            tiles: atlas.tiles,
            referenced_tiles: atlas.referenced_tiles,
            glyphs_held_entries: atlas.glyphs_held_entries,
        }
    }
}

impl AtlasLogicalLedger {
    fn saturating_add_assign(&mut self, other: Self) {
        self.glyph_and_image
            .saturating_add_assign(other.glyph_and_image);
        self.vector_layers
            .saturating_add_assign(other.vector_layers);
        self.vector_layers_held_bytes = self
            .vector_layers_held_bytes
            .saturating_add(other.vector_layers_held_bytes);
        self.total_logical_bytes = self
            .total_logical_bytes
            .saturating_add(other.total_logical_bytes);
        self.pending_upload_bytes = self
            .pending_upload_bytes
            .saturating_add(other.pending_upload_bytes);
        self.textures = self.textures.saturating_add(other.textures);
        self.tiles = self.tiles.saturating_add(other.tiles);
        self.referenced_tiles = self.referenced_tiles.saturating_add(other.referenced_tiles);
        self.glyphs_held_entries = self
            .glyphs_held_entries
            .saturating_add(other.glyphs_held_entries);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CpuMemoryLedger {
    /// Deduplicated encoded buffers + legacy registry + decoded images + in-flight queued decoded
    /// texels + paint chunks + frame stream CPU buffers. Excludes pending decode estimates,
    /// diagnostic `image_handle_pools` (which overlap `blob_*`), and entry-counted caches.
    pub total_tracked_bytes: u64,
    pub encoded_unique_bytes: u64,
    pub encoded_raw_surface_sum_bytes: u64,
    pub shared_dedup_savings_bytes: u64,
    pub package_assets_bytes: u64,
    pub fixture_files_bytes: u64,
    pub blob_encoded_bytes: u64,
    pub blob_raw_rgba_bytes: u64,
    pub legacy_registered_bytes: u64,
    pub decoded_images: BytesPartitionLedger,
    pub in_flight_queued_decoded_bytes: u64,
    pub in_flight_estimated_decoded_bytes: u64,
    pub in_flight_pending_decodes: usize,
    pub in_flight_pending_probes: usize,
    pub paint_chunks: BytesPartitionLedger,
    pub frame_streams_cpu_bytes: u64,
    pub image_handle_pools: ImagePoolLedgerSnapshot,
    pub shaped_paragraphs: EntriesPartitionLedger,
    pub placed_vector_drawings: EntriesPartitionLedger,
    pub glyphs_held_entries: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GpuMemoryLedger {
    /// `fixed + targets + scratch + atlases + buffers + embed_callback_owned`.
    /// Never includes `embed_producer_owned_bytes`, `pooled_targets`, or `atlas_logical`.
    pub total_device_bytes: u64,
    pub fixed_bytes: u64,
    pub targets_bytes: u64,
    pub scratch_bytes: u64,
    pub atlases_bytes: u64,
    pub buffers_bytes: u64,
    pub embed_callback_owned_bytes: u64,
    /// Diagnostic external DMA-BUF producer memory; excluded from `total_device_bytes`.
    pub embed_producer_owned_bytes: u64,
    /// Sub-breakdown of pooled render targets (`pinned = lent`); excluded from `total_device_bytes`.
    pub pooled_targets: BytesPartitionLedger,
    pub pooled_target_leases: u64,
    /// Sub-breakdown of `atlases_bytes`; excluded from `total_device_bytes`.
    pub atlas_logical: AtlasLogicalLedger,
}

impl GpuMemoryLedger {
    fn from_window(gpu: GpuDeviceSnapshot, atlas: AtlasLogicalSnapshot) -> Self {
        Self {
            total_device_bytes: gpu.total_device_bytes,
            fixed_bytes: gpu.fixed_bytes,
            targets_bytes: gpu.targets_bytes,
            scratch_bytes: gpu.scratch_bytes,
            atlases_bytes: gpu.atlases_bytes,
            buffers_bytes: gpu.buffers_bytes,
            embed_callback_owned_bytes: gpu.embed_callback_owned_bytes,
            embed_producer_owned_bytes: gpu.embed_producer_owned_bytes,
            pooled_targets: gpu.pooled_targets.into(),
            pooled_target_leases: gpu.pooled_target_leases,
            atlas_logical: atlas.into(),
        }
    }

    fn saturating_add_assign(&mut self, other: Self) {
        self.total_device_bytes = self
            .total_device_bytes
            .saturating_add(other.total_device_bytes);
        self.fixed_bytes = self.fixed_bytes.saturating_add(other.fixed_bytes);
        self.targets_bytes = self.targets_bytes.saturating_add(other.targets_bytes);
        self.scratch_bytes = self.scratch_bytes.saturating_add(other.scratch_bytes);
        self.atlases_bytes = self.atlases_bytes.saturating_add(other.atlases_bytes);
        self.buffers_bytes = self.buffers_bytes.saturating_add(other.buffers_bytes);
        self.embed_callback_owned_bytes = self
            .embed_callback_owned_bytes
            .saturating_add(other.embed_callback_owned_bytes);
        self.embed_producer_owned_bytes = self
            .embed_producer_owned_bytes
            .saturating_add(other.embed_producer_owned_bytes);
        self.pooled_targets
            .saturating_add_assign(other.pooled_targets);
        self.pooled_target_leases = self
            .pooled_target_leases
            .saturating_add(other.pooled_target_leases);
        self.atlas_logical
            .saturating_add_assign(other.atlas_logical);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SurfaceCpuMemoryLedger {
    pub encoded_visible_bytes: u64,
    pub encoded_referenced_bytes: u64,
    pub legacy_registered_bytes: u64,
    pub decoded_images: BytesPartitionLedger,
    pub in_flight_queued_decoded_bytes: u64,
    pub in_flight_estimated_decoded_bytes: u64,
    pub in_flight_pending_decodes: usize,
    pub in_flight_pending_probes: usize,
    pub live_image_sources: usize,
    pub orphaned_image_sources: usize,
    pub ready_image_variants: usize,
    pub uploaded_image_variants: usize,
    pub paint_chunks: BytesPartitionLedger,
    pub shaped_paragraphs: EntriesPartitionLedger,
    pub placed_vector_drawings: EntriesPartitionLedger,
    pub glyphs_held_entries: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SurfaceMemoryLedger {
    pub surface_name: String,
    pub surface_id: String,
    pub document_id: String,
    pub session_generation: Option<u64>,
    pub redacted: bool,
    pub budget_epoch: u64,
    pub cpu: SurfaceCpuMemoryLedger,
    pub gpu: GpuMemoryLedger,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MemoryLedger {
    pub schema_version: u32,
    pub process: Option<ProcessMemoryLedger>,
    pub js: JsMemoryLedger,
    pub cpu: CpuMemoryLedger,
    pub gpu: GpuMemoryLedger,
    pub surfaces: Vec<SurfaceMemoryLedger>,
}

pub(crate) struct SessionSnapshotInput {
    pub js: SessionJsMemoryLedger,
    pub frame_streams_cpu_bytes: u64,
    pub image_handle_pools: ImagePoolLedgerSnapshot,
}

pub(crate) struct SurfaceSnapshotInput {
    pub surface_name: String,
    pub surface_id: String,
    pub document_id: String,
    pub session_generation: Option<u64>,
    pub is_lock_surface: bool,
    pub snapshot: WindowMemorySnapshot,
}

impl MemoryLedger {
    /// Captures a live, strictly read-only cross-surface memory ledger.
    pub(crate) fn capture(
        runtime: &Runtime,
        sessions: &[&Session],
        redact_lock_surfaces: bool,
    ) -> Self {
        let process = sample_process_memory();
        let mut seen_sessions: FxHashSet<usize> = FxHashSet::default();
        let mut unique_sessions: Vec<&Session> = Vec::with_capacity(sessions.len());
        for &session in sessions {
            if seen_sessions.insert(std::ptr::from_ref(session) as usize) {
                unique_sessions.push(session);
            }
        }

        let any_locked = redact_lock_surfaces
            || unique_sessions
                .iter()
                .any(|session| session.shell.lock_is_retained());

        let mut region_by_doc: FxHashMap<DocumentId, (String, u64, bool)> = FxHashMap::default();
        let mut session_inputs = Vec::with_capacity(unique_sessions.len());
        for session in &unique_sessions {
            for (name, region) in session.mount_regions() {
                region_by_doc.insert(
                    region.region.document,
                    (name, session.generation, region.is_lock_surface()),
                );
            }
            session_inputs.push(sample_session_input(session));
        }

        let surface_inputs = runtime
            .windows()
            .iter()
            .map(|window| {
                let doc_id = window.document_id();
                let (surface_name, session_generation, is_lock_surface) = region_by_doc
                    .get(&doc_id)
                    .map_or_else(
                        || (UNOWNED_SURFACE_NAME.to_owned(), None, false),
                        |(name, generation, is_lock)| (name.clone(), Some(*generation), *is_lock),
                    );
                SurfaceSnapshotInput {
                    surface_name,
                    surface_id: format!("{:?}", window.surface().id()),
                    document_id: format!("{doc_id:?}"),
                    session_generation,
                    is_lock_surface,
                    snapshot: window.memory_snapshot(),
                }
            })
            .collect();

        Self::from_snapshots(process, session_inputs, surface_inputs, any_locked)
    }

    /// Pure deterministic aggregator from pre-captured snapshots (used directly in unit tests).
    pub(crate) fn from_snapshots(
        process: Option<ProcessMemory>,
        sessions: Vec<SessionSnapshotInput>,
        surfaces: Vec<SurfaceSnapshotInput>,
        redact_lock_surfaces: bool,
    ) -> Self {
        let mut js = JsMemoryLedger::default();
        let mut cpu = CpuMemoryLedger::default();
        let mut gpu = GpuMemoryLedger::default();

        for session in sessions {
            js.used_heap_bytes = js
                .used_heap_bytes
                .saturating_add(session.js.used_heap_bytes);
            js.peak_heap_bytes = js
                .peak_heap_bytes
                .saturating_add(session.js.peak_heap_bytes);
            js.array_buffer_live_bytes = js
                .array_buffer_live_bytes
                .saturating_add(session.js.array_buffer_live_bytes);
            js.array_buffer_peak_bytes = js
                .array_buffer_peak_bytes
                .saturating_add(session.js.array_buffer_peak_bytes);
            js.worker_reserved_heap_bytes = js
                .worker_reserved_heap_bytes
                .saturating_add(session.js.worker_reserved_heap_bytes);
            js.sessions.push(session.js);

            cpu.frame_streams_cpu_bytes = cpu
                .frame_streams_cpu_bytes
                .saturating_add(session.frame_streams_cpu_bytes);
            add_image_pools(&mut cpu.image_handle_pools, session.image_handle_pools);
        }

        let mut seen_encoded: FxHashSet<BufferIdentity> = FxHashSet::default();
        let mut surface_ledgers = Vec::with_capacity(surfaces.len());

        for input in surfaces {
            let snap = input.snapshot;
            let mut surface_encoded_visible = 0u64;
            let mut surface_encoded_referenced = 0u64;

            for source in &snap.images.encoded_sources {
                surface_encoded_visible = surface_encoded_visible.saturating_add(source.bytes);
                if source.referenced_by_surface {
                    surface_encoded_referenced =
                        surface_encoded_referenced.saturating_add(source.bytes);
                }
                cpu.encoded_raw_surface_sum_bytes = cpu
                    .encoded_raw_surface_sum_bytes
                    .saturating_add(source.bytes);

                // Empty slices share a dangling non-null pointer in Rust; only dedup non-empty
                // physical backing allocations.
                let is_unique = source.identity.len == 0 || seen_encoded.insert(source.identity);
                if is_unique {
                    cpu.encoded_unique_bytes = cpu.encoded_unique_bytes.saturating_add(source.bytes);
                    match source.kind {
                        EncodedSourceKind::PackageAsset => {
                            cpu.package_assets_bytes =
                                cpu.package_assets_bytes.saturating_add(source.bytes);
                        }
                        EncodedSourceKind::FixtureFile => {
                            cpu.fixture_files_bytes =
                                cpu.fixture_files_bytes.saturating_add(source.bytes);
                        }
                        EncodedSourceKind::BlobEncoded => {
                            cpu.blob_encoded_bytes =
                                cpu.blob_encoded_bytes.saturating_add(source.bytes);
                        }
                        EncodedSourceKind::BlobRawRgba => {
                            cpu.blob_raw_rgba_bytes =
                                cpu.blob_raw_rgba_bytes.saturating_add(source.bytes);
                        }
                    }
                }
            }

            let decoded: BytesPartitionLedger = snap.images.decoded.into();
            let paint_chunks: BytesPartitionLedger = snap.paint_chunks.into();
            let shaped_paragraphs: EntriesPartitionLedger = snap.shaped_paragraphs.into();
            let placed_vector_drawings: EntriesPartitionLedger =
                snap.placed_vector_drawings.into();
            let surface_gpu = GpuMemoryLedger::from_window(snap.gpu, snap.atlas_logical);

            // `legacy_registered_bytes` reports the process-global `zgui-bytes:` registry on each
            // unrestricted surface; take the max rather than summing so N surfaces count it once.
            cpu.legacy_registered_bytes = cpu
                .legacy_registered_bytes
                .max(snap.images.legacy_registered_bytes);
            cpu.decoded_images.saturating_add_assign(decoded);
            cpu.in_flight_queued_decoded_bytes = cpu
                .in_flight_queued_decoded_bytes
                .saturating_add(snap.images.in_flight_queued_decoded_bytes);
            cpu.in_flight_estimated_decoded_bytes = cpu
                .in_flight_estimated_decoded_bytes
                .saturating_add(snap.images.in_flight_estimated_decoded_bytes);
            cpu.in_flight_pending_decodes = cpu
                .in_flight_pending_decodes
                .saturating_add(snap.images.in_flight_pending_decodes);
            cpu.in_flight_pending_probes = cpu
                .in_flight_pending_probes
                .saturating_add(snap.images.in_flight_pending_probes);
            cpu.paint_chunks.saturating_add_assign(paint_chunks);
            cpu.shaped_paragraphs
                .saturating_add_assign(shaped_paragraphs);
            cpu.placed_vector_drawings
                .saturating_add_assign(placed_vector_drawings);
            cpu.glyphs_held_entries = cpu
                .glyphs_held_entries
                .saturating_add(snap.atlas_logical.glyphs_held_entries);

            gpu.saturating_add_assign(surface_gpu);

            let redacted = input.is_lock_surface || redact_lock_surfaces;
            let surface_name = if redacted {
                LOCK_SURFACE_REDACTED_NAME.to_owned()
            } else {
                input.surface_name
            };

            surface_ledgers.push(SurfaceMemoryLedger {
                surface_name,
                surface_id: input.surface_id,
                document_id: input.document_id,
                session_generation: input.session_generation,
                redacted,
                budget_epoch: snap.budget_epoch,
                cpu: SurfaceCpuMemoryLedger {
                    encoded_visible_bytes: surface_encoded_visible,
                    encoded_referenced_bytes: surface_encoded_referenced,
                    legacy_registered_bytes: snap.images.legacy_registered_bytes,
                    decoded_images: decoded,
                    in_flight_queued_decoded_bytes: snap.images.in_flight_queued_decoded_bytes,
                    in_flight_estimated_decoded_bytes: snap
                        .images
                        .in_flight_estimated_decoded_bytes,
                    in_flight_pending_decodes: snap.images.in_flight_pending_decodes,
                    in_flight_pending_probes: snap.images.in_flight_pending_probes,
                    live_image_sources: snap.images.live_sources,
                    orphaned_image_sources: snap.images.orphaned_sources,
                    ready_image_variants: snap.images.ready_variants,
                    uploaded_image_variants: snap.images.uploaded_variants,
                    paint_chunks,
                    shaped_paragraphs,
                    placed_vector_drawings,
                    glyphs_held_entries: snap.atlas_logical.glyphs_held_entries,
                },
                gpu: surface_gpu,
            });
        }

        cpu.shared_dedup_savings_bytes = cpu
            .encoded_raw_surface_sum_bytes
            .saturating_sub(cpu.encoded_unique_bytes);
        cpu.total_tracked_bytes = cpu
            .encoded_unique_bytes
            .saturating_add(cpu.legacy_registered_bytes)
            .saturating_add(cpu.decoded_images.resident_bytes)
            .saturating_add(cpu.in_flight_queued_decoded_bytes)
            .saturating_add(cpu.paint_chunks.resident_bytes)
            .saturating_add(cpu.frame_streams_cpu_bytes);

        Self {
            schema_version: MEMORY_LEDGER_SCHEMA_VERSION,
            process: process.map(Into::into),
            js,
            cpu,
            gpu,
            surfaces: surface_ledgers,
        }
    }
}

fn sample_session_input(session: &Session) -> SessionSnapshotInput {
    let mut js = SessionJsMemoryLedger {
        generation: session.generation,
        worker_reserved_heap_bytes: session.work.worker_reserved_heap_bytes(),
        ..SessionJsMemoryLedger::default()
    };
    if let Ok(mut guard) = session.engine.try_borrow_mut()
        && let Some(engine) = guard.as_mut()
    {
        let used = engine.memory_usage_bytes();
        let ab_live = engine.array_buffer_live_bytes();
        js.used_heap_bytes = used;
        js.peak_heap_bytes = used.max(engine.peak_memory_usage_bytes());
        js.array_buffer_live_bytes = ab_live;
        js.array_buffer_peak_bytes = ab_live.max(engine.array_buffer_peak_bytes());
        js.memory_limit_bytes = engine.memory_limit_bytes() as u64;
        js.stack_limit_bytes = engine.stack_limit_bytes() as u64;
    }
    SessionSnapshotInput {
        js,
        frame_streams_cpu_bytes: session.frame_streams().cpu_bytes(),
        image_handle_pools: session.work.image_pool_snapshot(),
    }
}

fn sum_optional(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (None, None) => None,
        (Some(v), None) | (None, Some(v)) => Some(v),
        (Some(x), Some(y)) => Some(x.saturating_add(y)),
    }
}

fn add_image_pools(acc: &mut ImagePoolLedgerSnapshot, other: ImagePoolLedgerSnapshot) {
    acc.direct_live_bytes = acc.direct_live_bytes.saturating_add(other.direct_live_bytes);
    acc.direct_reserved_bytes = acc
        .direct_reserved_bytes
        .saturating_add(other.direct_reserved_bytes);
    acc.socket_encoded_live_bytes = acc
        .socket_encoded_live_bytes
        .saturating_add(other.socket_encoded_live_bytes);
    acc.socket_encoded_reserved_bytes = acc
        .socket_encoded_reserved_bytes
        .saturating_add(other.socket_encoded_reserved_bytes);
    acc.socket_raw_live_bytes = acc
        .socket_raw_live_bytes
        .saturating_add(other.socket_raw_live_bytes);
    acc.socket_raw_reserved_bytes = acc
        .socket_raw_reserved_bytes
        .saturating_add(other.socket_raw_reserved_bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use zgui::runtime::budget::{EncodedSourceSnapshot, ImageMemorySnapshot};

    fn make_window_snapshot(
        encoded_sources: Vec<EncodedSourceSnapshot>,
        decoded_pinned: u64,
        decoded_evictable: u64,
        gpu_fixed: u64,
        gpu_atlases: u64,
        atlas_logical_total: u64,
        producer_dmabuf: u64,
    ) -> WindowMemorySnapshot {
        WindowMemorySnapshot {
            budget_epoch: 7,
            images: ImageMemorySnapshot {
                encoded_sources,
                decoded: BytesPartition {
                    resident_bytes: decoded_pinned + decoded_evictable,
                    pinned_bytes: decoded_pinned,
                    evictable_bytes: decoded_evictable,
                    soft_limit_bytes: Some(128 * 1024 * 1024),
                },
                in_flight_queued_decoded_bytes: 2_048,
                in_flight_estimated_decoded_bytes: 8_192,
                in_flight_pending_decodes: 1,
                in_flight_pending_probes: 2,
                ..ImageMemorySnapshot::default()
            },
            paint_chunks: BytesPartition {
                resident_bytes: 3_000,
                pinned_bytes: 1_000,
                evictable_bytes: 2_000,
                soft_limit_bytes: Some(16 * 1024 * 1024),
            },
            shaped_paragraphs: EntriesPartition {
                resident_entries: 10,
                pinned_entries: 4,
                evictable_entries: 6,
                limit_entries: Some(512),
            },
            placed_vector_drawings: EntriesPartition {
                resident_entries: 5,
                pinned_entries: 2,
                evictable_entries: 3,
                limit_entries: Some(256),
            },
            atlas_logical: AtlasLogicalSnapshot {
                glyph_and_image: BytesPartition {
                    resident_bytes: atlas_logical_total / 2,
                    pinned_bytes: atlas_logical_total / 4,
                    evictable_bytes: atlas_logical_total / 4,
                    soft_limit_bytes: Some(64 * 1024 * 1024),
                },
                vector_layers: BytesPartition {
                    resident_bytes: atlas_logical_total / 2,
                    pinned_bytes: atlas_logical_total / 4,
                    evictable_bytes: atlas_logical_total / 4,
                    soft_limit_bytes: Some(16 * 1024 * 1024),
                },
                total_logical_bytes: atlas_logical_total,
                pending_upload_bytes: 512,
                glyphs_held_entries: 12,
                ..AtlasLogicalSnapshot::default()
            },
            gpu: GpuDeviceSnapshot {
                fixed_bytes: gpu_fixed,
                targets_bytes: 4_000,
                scratch_bytes: 1_000,
                atlases_bytes: gpu_atlases,
                buffers_bytes: 500,
                pooled_targets: BytesPartition {
                    resident_bytes: 4_000,
                    pinned_bytes: 2_000,
                    evictable_bytes: 2_000,
                    soft_limit_bytes: Some(32 * 1024 * 1024),
                },
                pooled_target_leases: 3,
                embed_callback_owned_bytes: 600,
                embed_producer_owned_bytes: producer_dmabuf,
                total_device_bytes: gpu_fixed + 4_000 + 1_000 + gpu_atlases + 500 + 600,
            },
        }
    }

    #[test]
    fn parse_smaps_rollup_extracts_private_clean_and_uss() {
        let sample = "\
00400000-7ffd00000000 ---p 00000000 00:00 0                              [rollup]
Rss:               64000 kB
Pss:               42000 kB
Pss_Anon:          30000 kB
Pss_File:          12000 kB
Private_Clean:      5000 kB
Private_Dirty:     28000 kB
";
        let pm = crate::session::parse_smaps_rollup(sample).expect("parsed smaps_rollup");
        assert_eq!(pm.rss_bytes, 64_000 * 1024);
        assert_eq!(pm.pss_bytes, 42_000 * 1024);
        assert_eq!(pm.pss_anon_bytes, 30_000 * 1024);
        assert_eq!(pm.pss_file_bytes, 12_000 * 1024);
        assert_eq!(pm.private_clean_bytes, 5_000 * 1024);
        assert_eq!(pm.private_dirty_bytes, 28_000 * 1024);
        assert_eq!(pm.uss_bytes, (5_000 + 28_000) * 1024);
        assert!(crate::session::parse_smaps_rollup("Pss: 100 kB\n").is_none());
    }

    #[test]
    fn shared_arc_dedups_across_three_surfaces_while_distinct_sessions_stay_isolated() {
        let shared_pkg: Arc<[u8]> = Arc::from(vec![0xAA; 10_000]);
        let session1_blob: Arc<[u8]> = Arc::from(vec![0xBB; 4_096]);
        let session2_blob: Arc<[u8]> = Arc::from(vec![0xBB; 4_096]);
        assert_ne!(
            BufferIdentity::of_slice(&session1_blob),
            BufferIdentity::of_slice(&session2_blob),
            "distinct allocations with identical content must keep distinct identities"
        );

        let shared_entry = EncodedSourceSnapshot {
            kind: EncodedSourceKind::PackageAsset,
            identity: BufferIdentity::of_slice(&shared_pkg),
            bytes: shared_pkg.len() as u64,
            referenced_by_surface: true,
        };
        let blob1_entry = EncodedSourceSnapshot {
            kind: EncodedSourceKind::BlobEncoded,
            identity: BufferIdentity::of_slice(&session1_blob),
            bytes: session1_blob.len() as u64,
            referenced_by_surface: true,
        };
        let blob2_entry = EncodedSourceSnapshot {
            kind: EncodedSourceKind::BlobEncoded,
            identity: BufferIdentity::of_slice(&session2_blob),
            bytes: session2_blob.len() as u64,
            referenced_by_surface: true,
        };
        let empty_entry = EncodedSourceSnapshot {
            kind: EncodedSourceKind::FixtureFile,
            identity: BufferIdentity { ptr: 0x1, len: 0 },
            bytes: 0,
            referenced_by_surface: false,
        };

        let pm = ProcessMemory {
            rss_bytes: 90_000_000,
            pss_bytes: 70_000_000,
            pss_anon_bytes: 50_000_000,
            pss_file_bytes: 20_000_000,
            private_clean_bytes: 10_000_000,
            private_dirty_bytes: 40_000_000,
            uss_bytes: 50_000_000,
        };

        let ledger = MemoryLedger::from_snapshots(
            Some(pm),
            vec![
                SessionSnapshotInput {
                    js: SessionJsMemoryLedger {
                        generation: 1,
                        used_heap_bytes: 2_000_000,
                        peak_heap_bytes: 3_000_000,
                        array_buffer_live_bytes: 250_000,
                        array_buffer_peak_bytes: 500_000,
                        memory_limit_bytes: 64 * 1024 * 1024,
                        stack_limit_bytes: 1024 * 1024,
                        worker_reserved_heap_bytes: 8 * 1024 * 1024,
                    },
                    frame_streams_cpu_bytes: 16_384,
                    image_handle_pools: ImagePoolLedgerSnapshot {
                        direct_live_bytes: 4_096,
                        ..ImagePoolLedgerSnapshot::default()
                    },
                },
                SessionSnapshotInput {
                    js: SessionJsMemoryLedger {
                        generation: 2,
                        used_heap_bytes: 1_500_000,
                        peak_heap_bytes: 1_800_000,
                        array_buffer_live_bytes: 100_000,
                        array_buffer_peak_bytes: 200_000,
                        memory_limit_bytes: 64 * 1024 * 1024,
                        stack_limit_bytes: 1024 * 1024,
                        worker_reserved_heap_bytes: 0,
                    },
                    frame_streams_cpu_bytes: 8_192,
                    image_handle_pools: ImagePoolLedgerSnapshot {
                        direct_live_bytes: 4_096,
                        ..ImagePoolLedgerSnapshot::default()
                    },
                },
            ],
            vec![
                SurfaceSnapshotInput {
                    surface_name: "bar".into(),
                    surface_id: "SurfaceId(1)".into(),
                    document_id: "DocumentId(1)".into(),
                    session_generation: Some(1),
                    is_lock_surface: false,
                    snapshot: make_window_snapshot(
                        vec![shared_entry, blob1_entry, empty_entry],
                        1_000,
                        3_000,
                        10_000,
                        20_000,
                        12_000,
                        99_000,
                    ),
                },
                SurfaceSnapshotInput {
                    surface_name: "dock".into(),
                    surface_id: "SurfaceId(2)".into(),
                    document_id: "DocumentId(2)".into(),
                    session_generation: Some(1),
                    is_lock_surface: false,
                    snapshot: make_window_snapshot(
                        vec![shared_entry],
                        2_000,
                        4_000,
                        10_000,
                        30_000,
                        18_000,
                        0,
                    ),
                },
                SurfaceSnapshotInput {
                    surface_name: "secret-lock-dp1".into(),
                    surface_id: "SurfaceId(3)".into(),
                    document_id: "DocumentId(3)".into(),
                    session_generation: Some(2),
                    is_lock_surface: true,
                    snapshot: make_window_snapshot(
                        vec![shared_entry, blob2_entry],
                        500,
                        500,
                        10_000,
                        40_000,
                        24_000,
                        11_000,
                    ),
                },
            ],
            false,
        );

        assert_eq!(ledger.schema_version, 1);

        // 1. Process domain strictly separate.
        let proc_ledger = ledger.process.expect("process memory present");
        assert_eq!(proc_ledger.uss_bytes, 50_000_000);
        assert_eq!(proc_ledger.pss_bytes, 70_000_000);

        // 2. JS domain aggregates sessions without mixing CPU/GPU/process or worker budget into heap.
        assert_eq!(ledger.js.used_heap_bytes, 3_500_000);
        assert_eq!(ledger.js.peak_heap_bytes, 4_800_000);
        assert_eq!(ledger.js.array_buffer_live_bytes, 350_000);
        assert_eq!(ledger.js.worker_reserved_heap_bytes, 8 * 1024 * 1024);
        assert_eq!(ledger.js.sessions.len(), 2);

        // 3. CPU domain deduplicates the 3-way shared package Arc<[u8]> (1x unique, 2x savings),
        // while keeping the two distinct sessions' identical-content blobs counted twice.
        assert_eq!(ledger.cpu.package_assets_bytes, 10_000);
        assert_eq!(ledger.cpu.blob_encoded_bytes, 8_192);
        assert_eq!(ledger.cpu.encoded_unique_bytes, 18_192);
        assert_eq!(ledger.cpu.encoded_raw_surface_sum_bytes, 38_192);
        assert_eq!(ledger.cpu.shared_dedup_savings_bytes, 20_000);
        assert_eq!(ledger.cpu.decoded_images.resident_bytes, 11_000);
        assert_eq!(ledger.cpu.decoded_images.pinned_bytes, 3_500);
        assert_eq!(ledger.cpu.decoded_images.evictable_bytes, 7_500);
        assert_eq!(ledger.cpu.in_flight_queued_decoded_bytes, 3 * 2_048);
        assert_eq!(ledger.cpu.in_flight_estimated_decoded_bytes, 3 * 8_192);
        assert_eq!(ledger.cpu.frame_streams_cpu_bytes, 24_576);
        assert_eq!(ledger.cpu.image_handle_pools.direct_live_bytes, 8_192);
        assert_eq!(ledger.cpu.shaped_paragraphs.resident_entries, 30);
        assert_eq!(ledger.cpu.placed_vector_drawings.resident_entries, 15);
        assert_eq!(ledger.cpu.glyphs_held_entries, 36);
        assert_eq!(
            ledger.cpu.total_tracked_bytes,
            18_192 + 11_000 + (3 * 2_048) + (3 * 3_000) + 24_576
        );

        // 4. GPU domain adds physical device bytes across surfaces without double-counting
        // atlas_logical, pooled_targets, or external producer DMA-BUF textures.
        let expected_gpu_total = (10_000 + 4_000 + 1_000 + 20_000 + 500 + 600)
            + (10_000 + 4_000 + 1_000 + 30_000 + 500 + 600)
            + (10_000 + 4_000 + 1_000 + 40_000 + 500 + 600);
        assert_eq!(ledger.gpu.total_device_bytes, expected_gpu_total);
        assert_eq!(ledger.gpu.atlases_bytes, 90_000);
        assert_eq!(ledger.gpu.atlas_logical.total_logical_bytes, 54_000);
        assert_eq!(ledger.gpu.pooled_targets.resident_bytes, 12_000);
        assert_eq!(ledger.gpu.embed_producer_owned_bytes, 110_000);

        // 5. Lock-surface redaction hides lock surface name even when global redact flag is false.
        assert_eq!(ledger.surfaces[0].surface_name, "bar");
        assert!(!ledger.surfaces[0].redacted);
        assert_eq!(ledger.surfaces[2].surface_name, LOCK_SURFACE_REDACTED_NAME);
        assert!(ledger.surfaces[2].redacted);
        let serialized = serde_json::to_string(&ledger).expect("serialize memory ledger");
        assert!(!serialized.contains("secret-lock-dp1"));
    }

    #[test]
    fn global_lock_redaction_redacts_all_surfaces_including_orphans() {
        let ledger = MemoryLedger::from_snapshots(
            None,
            Vec::new(),
            vec![
                SurfaceSnapshotInput {
                    surface_name: "main".into(),
                    surface_id: "SurfaceId(1)".into(),
                    document_id: "DocumentId(1)".into(),
                    session_generation: Some(1),
                    is_lock_surface: false,
                    snapshot: WindowMemorySnapshot::default(),
                },
                SurfaceSnapshotInput {
                    surface_name: UNOWNED_SURFACE_NAME.into(),
                    surface_id: "SurfaceId(2)".into(),
                    document_id: "DocumentId(2)".into(),
                    session_generation: None,
                    is_lock_surface: false,
                    snapshot: WindowMemorySnapshot::default(),
                },
            ],
            true,
        );
        assert!(ledger.surfaces.iter().all(|s| s.redacted && s.surface_name == LOCK_SURFACE_REDACTED_NAME));
        assert_eq!(ledger.surfaces[1].session_generation, None);
    }

    #[test]
    fn unrestricted_surfaces_do_not_double_count_process_global_legacy_registry() {
        let mut s1 = WindowMemorySnapshot::default();
        s1.images.legacy_registered_bytes = 12_345;
        let mut s2 = WindowMemorySnapshot::default();
        s2.images.legacy_registered_bytes = 12_345;
        let mut s3 = WindowMemorySnapshot::default();
        s3.images.legacy_registered_bytes = 0;

        let ledger = MemoryLedger::from_snapshots(
            None,
            Vec::new(),
            vec![
                SurfaceSnapshotInput {
                    surface_name: "a".into(),
                    surface_id: "SurfaceId(1)".into(),
                    document_id: "DocumentId(1)".into(),
                    session_generation: Some(1),
                    is_lock_surface: false,
                    snapshot: s1,
                },
                SurfaceSnapshotInput {
                    surface_name: "b".into(),
                    surface_id: "SurfaceId(2)".into(),
                    document_id: "DocumentId(2)".into(),
                    session_generation: Some(1),
                    is_lock_surface: false,
                    snapshot: s2,
                },
                SurfaceSnapshotInput {
                    surface_name: "c".into(),
                    surface_id: "SurfaceId(3)".into(),
                    document_id: "DocumentId(3)".into(),
                    session_generation: Some(1),
                    is_lock_surface: false,
                    snapshot: s3,
                },
            ],
            false,
        );
        assert_eq!(ledger.cpu.legacy_registered_bytes, 12_345);
        assert_eq!(ledger.cpu.total_tracked_bytes, 12_345);
    }

    #[test]
    fn process_memory_merge_keeps_peak_uss_within_observed_samples() {
        let gen1 = ProcessMemory {
            rss_bytes: 50_000,
            pss_bytes: 50_000,
            pss_anon_bytes: 10_000,
            pss_file_bytes: 40_000,
            private_clean_bytes: 40_000,
            private_dirty_bytes: 10_000,
            uss_bytes: 50_000,
        };
        let gen2 = ProcessMemory {
            rss_bytes: 50_000,
            pss_bytes: 50_000,
            pss_anon_bytes: 40_000,
            pss_file_bytes: 10_000,
            private_clean_bytes: 10_000,
            private_dirty_bytes: 40_000,
            uss_bytes: 50_000,
        };
        let merged = ProcessMemory::merge(Some(gen1), Some(gen2)).expect("merged");
        assert_eq!(merged.rss_bytes, 50_000);
        assert_eq!(merged.private_clean_bytes, 40_000);
        assert_eq!(merged.private_dirty_bytes, 40_000);
        assert_eq!(
            merged.uss_bytes, 50_000,
            "merged uss_bytes must be peak of per-sample USS, never max(clean)+max(dirty)"
        );
        assert!(merged.uss_bytes <= merged.rss_bytes);
    }
}
