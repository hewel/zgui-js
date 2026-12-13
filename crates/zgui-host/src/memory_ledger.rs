//! Cross-surface read-only memory ledger aggregating four strictly separated domains:
//! - `process`: OS `/proc/self/smaps_rollup` metrics (`rss`, `pss`, `uss`, etc.)
//! - `js`: JS heap / ArrayBuffer usage and compute-worker reserved heap
//! - `cpu`: host/runtime CPU caches with physical-allocation dedup of image buffers
//! - `gpu`: physical GPU device allocations (with logical atlas & pooled target sub-attributions)
//!
//! Pure telemetry only: never allocates/mutates caches, never enforces eviction caps,
//! never exposes raw bytes/URIs/paths, and redacts lock-surface metadata.

use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use std::collections::hash_map::Entry;
use zgui::{
    runtime::{
        Runtime, WindowMemorySnapshot,
        budget::{
            AtlasLogicalSnapshot, BufferIdentity, BytesPartition, EncodedSourceKind,
            EncodedSourceSnapshot, EntriesPartition, GpuDeviceSnapshot,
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
    /// Total VM charge, including buffers, bytecode, module tables and inline caches.
    pub used_heap_bytes: u64,
    pub peak_heap_bytes: u64,
    /// Sub-attribution of `used_heap_bytes` for live ArrayBuffer backing stores.
    pub array_buffer_live_bytes: u64,
    pub bytecode_bytes: u64,
    pub module_metadata_bytes: u64,
    pub inline_cache_bytes: u64,
    pub array_buffer_peak_bytes: u64,
    pub memory_limit_bytes: u64,
    pub stack_limit_bytes: u64,
    /// Separately reserved compute-worker heap budget (not part of `used_heap_bytes`).
    pub worker_reserved_heap_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct JsMemoryLedger {
    pub used_heap_bytes: u64,
    pub peak_heap_bytes: u64,
    pub array_buffer_live_bytes: u64,
    pub bytecode_bytes: u64,
    pub module_metadata_bytes: u64,
    pub inline_cache_bytes: u64,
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
    /// Deduplicated encoded/blob buffers + unaliased legacy registry + decoded images + in-flight
    /// queued decoded texels + paint chunks + frame stream CPU buffers. Excludes pending decode
    /// estimates, diagnostic `image_handle_pools` (which overlap `blob_*`), and entry-counted caches.
    pub total_tracked_bytes: u64,
    pub encoded_unique_bytes: u64,
    pub encoded_raw_surface_sum_bytes: u64,
    pub shared_dedup_savings_bytes: u64,
    /// Logical Ready and queued texel bytes already counted under another holding.
    pub(crate) decoded_alias_dedup_savings_bytes: u64,
    pub package_assets_bytes: u64,
    pub fixture_files_bytes: u64,
    pub blob_encoded_bytes: u64,
    pub blob_raw_rgba_bytes: u64,
    /// Logical attribution for the process-global `zgui-bytes:` registry on unrestricted windows
    /// (always 0 under restricted package policies). `total_tracked_bytes` deduplicates these
    /// buffer identities against `encoded_sources` and `decoded_images`.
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
    /// Logical attribution for the process-global `zgui-bytes:` registry on unrestricted windows
    /// (always 0 under restricted package policies). `total_tracked_bytes` deduplicates these
    /// buffer identities against `encoded_sources` and `decoded_images`.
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
    pub image_blobs: Vec<EncodedSourceSnapshot>,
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
                let (surface_name, session_generation, is_lock_surface) =
                    region_by_doc.get(&doc_id).map_or_else(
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
        mut surfaces: Vec<SurfaceSnapshotInput>,
        redact_lock_surfaces: bool,
    ) -> Self {
        let mut js = JsMemoryLedger::default();
        let mut cpu = CpuMemoryLedger::default();
        let mut gpu = GpuMemoryLedger::default();

        let mut session_blobs = Vec::new();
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
            js.bytecode_bytes = js.bytecode_bytes.saturating_add(session.js.bytecode_bytes);
            js.module_metadata_bytes = js
                .module_metadata_bytes
                .saturating_add(session.js.module_metadata_bytes);
            js.inline_cache_bytes = js
                .inline_cache_bytes
                .saturating_add(session.js.inline_cache_bytes);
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
            session_blobs.extend(session.image_blobs);
        }

        let mut seen_encoded: FxHashSet<BufferIdentity> = FxHashSet::default();
        let mut surface_ledgers = Vec::with_capacity(surfaces.len());

        for input in &mut surfaces {
            let snap = &input.snapshot;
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
                    add_unique_encoded_source(&mut cpu, source);
                } else {
                    cpu.shared_dedup_savings_bytes =
                        cpu.shared_dedup_savings_bytes.saturating_add(source.bytes);
                }
            }

            let decoded: BytesPartitionLedger = snap.images.decoded.into();
            let paint_chunks: BytesPartitionLedger = snap.paint_chunks.into();
            let shaped_paragraphs: EntriesPartitionLedger = snap.shaped_paragraphs.into();
            let placed_vector_drawings: EntriesPartitionLedger = snap.placed_vector_drawings.into();
            let surface_gpu = GpuMemoryLedger::from_window(snap.gpu, snap.atlas_logical);

            // `legacy_registered_bytes` reports the process-global `zgui-bytes:` registry on each
            // unrestricted surface; take the max rather than summing so N surfaces count it once.
            cpu.legacy_registered_bytes = cpu
                .legacy_registered_bytes
                .max(snap.images.legacy_registered_bytes);
            cpu.decoded_images.soft_limit_bytes = sum_optional(
                cpu.decoded_images.soft_limit_bytes,
                decoded.soft_limit_bytes,
            );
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
                std::mem::take(&mut input.surface_name)
            };

            surface_ledgers.push(SurfaceMemoryLedger {
                surface_name,
                surface_id: std::mem::take(&mut input.surface_id),
                document_id: std::mem::take(&mut input.document_id),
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

        // Union session-owned `image_blobs` once per unique session so live handles remain
        // physically tracked even when zero surfaces are open, without inflating surface sums.
        for source in &session_blobs {
            let is_unique = source.identity.len == 0 || seen_encoded.insert(source.identity);
            if is_unique {
                add_unique_encoded_source(&mut cpu, source);
            }
        }

        // Deduplicate process-global legacy `zgui-bytes:` registry allocations against
        // `encoded_sources` and across unrestricted surfaces while keeping
        // `cpu.legacy_registered_bytes` as logical attribution.
        let mut seen_legacy: FxHashSet<BufferIdentity> = FxHashSet::default();
        let mut legacy_physical_bytes = 0u64;
        let mut unattributed_legacy_bytes = 0u64;
        for input in &surfaces {
            let images = &input.snapshot.images;
            let mut attr_legacy = 0u64;
            for &id in &images.legacy_registered_buffers {
                if id.len == 0 {
                    continue;
                }
                let bytes = id.len as u64;
                attr_legacy = attr_legacy.saturating_add(bytes);
                if seen_legacy.insert(id) && !seen_encoded.contains(&id) {
                    legacy_physical_bytes = legacy_physical_bytes.saturating_add(bytes);
                }
            }
            unattributed_legacy_bytes = unattributed_legacy_bytes
                .max(images.legacy_registered_bytes.saturating_sub(attr_legacy));
        }
        legacy_physical_bytes = legacy_physical_bytes.saturating_add(unattributed_legacy_bytes);

        // Finish each category across all surfaces before excluding it from the next category.
        let mut unique_decoded: FxHashMap<BufferIdentity, bool> = FxHashMap::default();
        for input in &surfaces {
            let images = &input.snapshot.images;
            let mut attr_pinned = 0u64;
            let mut attr_evictable = 0u64;
            for buf in &images.decoded_buffers {
                if buf.identity.len == 0 {
                    continue;
                }
                let bytes = buf.identity.len as u64;
                let attributed = if buf.pinned {
                    &mut attr_pinned
                } else {
                    &mut attr_evictable
                };
                *attributed = attributed.saturating_add(bytes);
                if !seen_encoded.contains(&buf.identity) && !seen_legacy.contains(&buf.identity) {
                    match unique_decoded.entry(buf.identity) {
                        Entry::Vacant(e) => {
                            e.insert(buf.pinned);
                            continue;
                        }
                        Entry::Occupied(mut e) => *e.get_mut() |= buf.pinned,
                    }
                }
                cpu.decoded_alias_dedup_savings_bytes =
                    cpu.decoded_alias_dedup_savings_bytes.saturating_add(bytes);
            }

            // Synthetic snapshots can report logical totals without buffer identities.
            let decoded = &images.decoded;
            cpu.decoded_images
                .saturating_add_assign(BytesPartitionLedger {
                    resident_bytes: decoded
                        .resident_bytes
                        .saturating_sub(attr_pinned.saturating_add(attr_evictable)),
                    pinned_bytes: decoded.pinned_bytes.saturating_sub(attr_pinned),
                    evictable_bytes: decoded.evictable_bytes.saturating_sub(attr_evictable),
                    soft_limit_bytes: None,
                });
        }
        for (id, pinned) in &unique_decoded {
            let bytes = id.len as u64;
            cpu.decoded_images.resident_bytes =
                cpu.decoded_images.resident_bytes.saturating_add(bytes);
            let partition = if *pinned {
                &mut cpu.decoded_images.pinned_bytes
            } else {
                &mut cpu.decoded_images.evictable_bytes
            };
            *partition = partition.saturating_add(bytes);
        }

        let mut seen_queued = FxHashSet::default();
        for input in &surfaces {
            let images = &input.snapshot.images;
            let mut attr_queued = 0u64;
            for id in &images.in_flight_queued_buffers {
                if id.len == 0 {
                    continue;
                }
                let bytes = id.len as u64;
                attr_queued = attr_queued.saturating_add(bytes);
                if seen_encoded.contains(id)
                    || seen_legacy.contains(id)
                    || unique_decoded.contains_key(id)
                    || !seen_queued.insert(*id)
                {
                    cpu.decoded_alias_dedup_savings_bytes =
                        cpu.decoded_alias_dedup_savings_bytes.saturating_add(bytes);
                } else {
                    cpu.in_flight_queued_decoded_bytes =
                        cpu.in_flight_queued_decoded_bytes.saturating_add(bytes);
                }
            }
            cpu.in_flight_queued_decoded_bytes = cpu.in_flight_queued_decoded_bytes.saturating_add(
                images
                    .in_flight_queued_decoded_bytes
                    .saturating_sub(attr_queued),
            );
        }

        cpu.total_tracked_bytes = cpu
            .encoded_unique_bytes
            .saturating_add(legacy_physical_bytes)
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
    if let Ok(guard) = session.engine.try_borrow()
        && let Some(engine) = guard.as_ref()
    {
        let memory = engine.memory_breakdown();
        js.used_heap_bytes = memory.total_charged_bytes;
        js.peak_heap_bytes = js.used_heap_bytes.max(engine.peak_memory_usage_bytes());
        js.array_buffer_live_bytes = memory.array_buffer_bytes;
        js.array_buffer_peak_bytes = memory
            .array_buffer_bytes
            .max(engine.array_buffer_peak_bytes());
        js.bytecode_bytes = memory.bytecode_bytes;
        js.module_metadata_bytes = memory.module_metadata_bytes;
        js.inline_cache_bytes = memory.inline_cache_bytes;
        js.memory_limit_bytes = engine.memory_limit_bytes() as u64;
        js.stack_limit_bytes = engine.stack_limit_bytes() as u64;
    }
    SessionSnapshotInput {
        js,
        frame_streams_cpu_bytes: session.frame_streams().cpu_bytes(),
        image_handle_pools: session.work.image_pool_snapshot(),
        image_blobs: session.image_blobs().memory_sources(),
    }
}

fn add_unique_encoded_source(cpu: &mut CpuMemoryLedger, source: &EncodedSourceSnapshot) {
    cpu.encoded_unique_bytes = cpu.encoded_unique_bytes.saturating_add(source.bytes);
    match source.kind {
        EncodedSourceKind::PackageAsset => {
            cpu.package_assets_bytes = cpu.package_assets_bytes.saturating_add(source.bytes);
        }
        EncodedSourceKind::FixtureFile => {
            cpu.fixture_files_bytes = cpu.fixture_files_bytes.saturating_add(source.bytes);
        }
        EncodedSourceKind::BlobEncoded => {
            cpu.blob_encoded_bytes = cpu.blob_encoded_bytes.saturating_add(source.bytes);
        }
        EncodedSourceKind::BlobRawRgba => {
            cpu.blob_raw_rgba_bytes = cpu.blob_raw_rgba_bytes.saturating_add(source.bytes);
        }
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
    acc.direct_live_bytes = acc
        .direct_live_bytes
        .saturating_add(other.direct_live_bytes);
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
    use zgui::runtime::budget::{
        DecodedBufferSnapshot, EncodedSourceSnapshot, ImageMemorySnapshot,
    };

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

    const RAW_BYTES: usize = 128 * 128 * 4;

    fn image_source(kind: EncodedSourceKind, bytes: &[u8]) -> EncodedSourceSnapshot {
        EncodedSourceSnapshot {
            kind,
            identity: BufferIdentity::of_slice(bytes),
            bytes: bytes.len() as u64,
            referenced_by_surface: true,
        }
    }

    fn image_surface(
        name: &str,
        source: Option<EncodedSourceSnapshot>,
        ready: &[(&[u8], bool)],
        queued: &[&[u8]],
    ) -> SurfaceSnapshotInput {
        let mut images = ImageMemorySnapshot {
            encoded_sources: source.into_iter().collect(),
            ..ImageMemorySnapshot::default()
        };
        for &(bytes, pinned) in ready {
            let identity = BufferIdentity::of_slice(bytes);
            images
                .decoded_buffers
                .push(DecodedBufferSnapshot { identity, pinned });
            images.decoded.resident_bytes += bytes.len() as u64;
            if pinned {
                images.decoded.pinned_bytes += bytes.len() as u64;
            } else {
                images.decoded.evictable_bytes += bytes.len() as u64;
            }
        }
        for &bytes in queued {
            images
                .in_flight_queued_buffers
                .push(BufferIdentity::of_slice(bytes));
            images.in_flight_queued_decoded_bytes += bytes.len() as u64;
        }
        SurfaceSnapshotInput {
            surface_name: name.into(),
            surface_id: name.into(),
            document_id: name.into(),
            session_generation: Some(1),
            is_lock_surface: false,
            snapshot: WindowMemorySnapshot {
                images,
                ..WindowMemorySnapshot::default()
            },
        }
    }

    #[test]
    fn premultiplied_blob_ready_in_two_windows_is_one_allocation() {
        let pixels = Arc::new(vec![0x80; RAW_BYTES]);
        let raw = image_source(EncodedSourceKind::BlobRawRgba, &pixels);
        let ledger = MemoryLedger::from_snapshots(
            None,
            vec![],
            vec![
                image_surface("a", Some(raw), &[(&pixels, true)], &[]),
                image_surface("b", Some(raw), &[(&pixels, true)], &[]),
            ],
            false,
        );
        assert_eq!(ledger.cpu.encoded_unique_bytes, 65_536);
        assert_eq!(ledger.cpu.blob_raw_rgba_bytes, 65_536);
        assert_eq!(ledger.cpu.shared_dedup_savings_bytes, 65_536);
        assert_eq!(ledger.cpu.decoded_images.resident_bytes, 0);
        assert_eq!(ledger.cpu.decoded_alias_dedup_savings_bytes, 131_072);
        assert_eq!(ledger.cpu.total_tracked_bytes, 65_536);
        for surface in &ledger.surfaces {
            assert_eq!(surface.cpu.encoded_visible_bytes, 65_536);
            assert_eq!(surface.cpu.decoded_images.resident_bytes, 65_536);
        }
    }

    #[test]
    fn identical_raw_bytes_in_distinct_allocations_are_not_deduplicated() {
        let a = Arc::new(vec![0x80; RAW_BYTES]);
        let b = Arc::new(vec![0x80; RAW_BYTES]);
        let a = image_surface(
            "a",
            Some(image_source(EncodedSourceKind::BlobRawRgba, &a)),
            &[],
            &[],
        );
        let b = image_surface(
            "b",
            Some(image_source(EncodedSourceKind::BlobRawRgba, &b)),
            &[],
            &[],
        );
        let ledger = MemoryLedger::from_snapshots(None, vec![], vec![a, b], false);
        assert_eq!(ledger.cpu.encoded_unique_bytes, 131_072);
        assert_eq!(ledger.cpu.shared_dedup_savings_bytes, 0);
        assert_eq!(ledger.cpu.total_tracked_bytes, 131_072);
    }

    #[test]
    fn straight_alpha_blob_and_both_converted_buffers_are_counted() {
        let pixels = Arc::new([255, 0, 0, 128].repeat(RAW_BYTES / 4));
        let converted_a = Arc::new([128, 0, 0, 128].repeat(RAW_BYTES / 4));
        let converted_b = Arc::new([128, 0, 0, 128].repeat(RAW_BYTES / 4));
        let raw = image_source(EncodedSourceKind::BlobRawRgba, &pixels);
        let ledger = MemoryLedger::from_snapshots(
            None,
            vec![],
            vec![
                image_surface("a", Some(raw), &[(&converted_a, true)], &[]),
                image_surface("b", Some(raw), &[(&converted_b, false)], &[]),
            ],
            false,
        );
        assert_eq!(ledger.cpu.encoded_unique_bytes, 65_536);
        assert_eq!(ledger.cpu.decoded_images.resident_bytes, 131_072);
        assert_eq!(ledger.cpu.decoded_images.pinned_bytes, 65_536);
        assert_eq!(ledger.cpu.decoded_images.evictable_bytes, 65_536);
        assert_eq!(ledger.cpu.decoded_alias_dedup_savings_bytes, 0);
        assert_eq!(ledger.cpu.total_tracked_bytes, 196_608);
    }

    #[test]
    fn premultiplied_blob_aliases_level_zero_but_not_its_mip_buffers() {
        let base = [0x80; 1024 * 4];
        let mip1 = [0x80; 512 * 4];
        let mip2 = [0x80; 256 * 4];
        let raw = image_source(EncodedSourceKind::BlobRawRgba, &base);
        let surface = image_surface(
            "a",
            Some(raw),
            &[(&base, true), (&mip1, true), (&mip2, true)],
            &[],
        );
        let ledger = MemoryLedger::from_snapshots(None, vec![], vec![surface], false);
        assert_eq!(ledger.cpu.decoded_images.resident_bytes, 3_072);
        assert_eq!(ledger.cpu.decoded_images.pinned_bytes, 3_072);
        assert_eq!(ledger.cpu.decoded_alias_dedup_savings_bytes, 4_096);
        assert_eq!(ledger.cpu.total_tracked_bytes, 7_168);
        assert_eq!(ledger.surfaces[0].cpu.decoded_images.resident_bytes, 7_168);
    }

    #[test]
    fn released_blob_ready_in_two_windows_is_pinned_if_either_window_pins_it() {
        let pixels = Arc::new(vec![0x80; RAW_BYTES]);
        let aggregate = |reverse| {
            let mut surfaces = vec![
                image_surface("pinned", None, &[(&pixels, true)], &[]),
                image_surface("evictable", None, &[(&pixels, false)], &[]),
            ];
            if reverse {
                surfaces.reverse();
            }
            MemoryLedger::from_snapshots(None, vec![], surfaces, false).cpu
        };
        let cpu = aggregate(false);
        assert_eq!(aggregate(true), cpu);
        assert_eq!(cpu.encoded_unique_bytes, 0);
        assert_eq!(cpu.decoded_images.resident_bytes, 65_536);
        assert_eq!(cpu.decoded_images.pinned_bytes, 65_536);
        assert_eq!(cpu.decoded_images.evictable_bytes, 0);
        assert_eq!(cpu.decoded_alias_dedup_savings_bytes, 65_536);
        assert_eq!(cpu.total_tracked_bytes, 65_536);
    }

    #[test]
    fn tile_loss_queued_buffers_count_only_when_not_encoded_or_ready() {
        let raw_pixels = [0x80; 4096];
        let ready = [0x80; 2048];
        let queued_mip = [0x80; 1024];
        let other_queued_mip = [0x80; 1024];
        let raw = image_source(EncodedSourceKind::BlobRawRgba, &raw_pixels);
        let queue = [&raw_pixels[..], &ready, &queued_mip];
        let ledger = MemoryLedger::from_snapshots(
            None,
            vec![],
            vec![
                image_surface("tile-loss", None, &[], &queue),
                image_surface(
                    "other-tile-loss",
                    None,
                    &[],
                    &[&queued_mip, &other_queued_mip],
                ),
                image_surface("retained", Some(raw), &[(&ready, false)], &[]),
            ],
            false,
        );
        assert_eq!(ledger.cpu.in_flight_queued_decoded_bytes, 2_048);
        assert_eq!(ledger.cpu.decoded_images.evictable_bytes, 2_048);
        assert_eq!(ledger.cpu.decoded_alias_dedup_savings_bytes, 7_168);
        assert_eq!(ledger.cpu.total_tracked_bytes, 8_192);
        assert_eq!(ledger.surfaces[0].cpu.in_flight_queued_decoded_bytes, 7_168);
        assert_eq!(ledger.surfaces[1].cpu.in_flight_queued_decoded_bytes, 2_048);
    }

    #[test]
    fn encoded_png_sharing_does_not_include_decoded_buffers_or_expose_identities() {
        let png = include_bytes!("../../../tests/preview/fixtures/red.png");
        let source = image_source(EncodedSourceKind::BlobEncoded, png);
        let ready = [0xff; 256];
        let queued = [0xff; 256];
        let normal = image_surface("bar", Some(source), &[(&ready, true)], &[]);
        let mut lock = image_surface("secret-lock", Some(source), &[], &[&queued]);
        lock.is_lock_surface = true;
        let ledger = MemoryLedger::from_snapshots(None, vec![], vec![normal, lock], false);
        assert_eq!(ledger.cpu.encoded_unique_bytes, png.len() as u64);
        assert_eq!(ledger.cpu.shared_dedup_savings_bytes, png.len() as u64);
        assert_eq!(ledger.cpu.decoded_alias_dedup_savings_bytes, 0);
        assert_eq!(ledger.cpu.total_tracked_bytes, png.len() as u64 + 512);
        let json = serde_json::to_value(ledger).expect("serializable ledger");
        assert_eq!(json["cpu"]["decodedAliasDedupSavingsBytes"], 0);
        assert_eq!(json["surfaces"][0]["surfaceName"], "bar");
        assert_eq!(
            json["surfaces"][1]["surfaceName"],
            LOCK_SURFACE_REDACTED_NAME
        );
        assert_eq!(json["surfaces"][1]["redacted"], true);
        let json = json.to_string();
        assert!(!json.contains("\"ptr\""));
        for bytes in [&png[..], &ready, &queued] {
            assert!(!json.contains(&BufferIdentity::of_slice(bytes).ptr.to_string()));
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
                        bytecode_bytes: 120_000,
                        module_metadata_bytes: 40_000,
                        inline_cache_bytes: 6_400,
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
                    image_blobs: vec![blob1_entry],
                },
                SessionSnapshotInput {
                    js: SessionJsMemoryLedger {
                        generation: 2,
                        used_heap_bytes: 1_500_000,
                        peak_heap_bytes: 1_800_000,
                        array_buffer_live_bytes: 100_000,
                        bytecode_bytes: 80_000,
                        module_metadata_bytes: 10_000,
                        inline_cache_bytes: 640,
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
                    image_blobs: vec![blob2_entry],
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
        let js = serde_json::to_value(&ledger.js).unwrap();
        assert_eq!(js["bytecodeBytes"], 200_000);
        assert_eq!(js["moduleMetadataBytes"], 50_000);
        assert_eq!(js["inlineCacheBytes"], 7_040);
        assert_eq!(js["sessions"][0]["bytecodeBytes"], 120_000);
        assert_eq!(js["sessions"][0]["moduleMetadataBytes"], 40_000);
        assert_eq!(js["sessions"][0]["inlineCacheBytes"], 6_400);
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
        assert!(
            ledger
                .surfaces
                .iter()
                .all(|s| s.redacted && s.surface_name == LOCK_SURFACE_REDACTED_NAME)
        );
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
    fn unrestricted_window_dedups_legacy_registry_against_raw_rgba_blob_and_decoded() {
        let shared = Arc::new(vec![0x80; RAW_BYTES]);
        let standalone = Arc::new(vec![0x11; 1_000]);
        let shared_id = BufferIdentity::of_slice(&shared);
        let standalone_id = BufferIdentity::of_slice(&standalone);
        let raw = image_source(EncodedSourceKind::BlobRawRgba, &shared);

        // Both ImageBytes and BlobRawRgba share `shared`, plus an unrelated `standalone` entry.
        let mut s1 = image_surface("unrestricted", Some(raw), &[(&shared, true)], &[]);
        s1.snapshot.images.legacy_registered_bytes = (RAW_BYTES + 1_000) as u64;
        s1.snapshot.images.legacy_registered_buffers = vec![shared_id, standalone_id];

        let ledger = MemoryLedger::from_snapshots(None, vec![], vec![s1], false);
        assert_eq!(ledger.cpu.blob_raw_rgba_bytes, 65_536);
        assert_eq!(ledger.cpu.encoded_unique_bytes, 65_536);
        assert_eq!(ledger.cpu.legacy_registered_bytes, 66_536);
        assert_eq!(ledger.cpu.decoded_images.resident_bytes, 0);
        assert_eq!(ledger.cpu.decoded_alias_dedup_savings_bytes, 65_536);
        // Physical union is 65,536 (shared) + 1,000 (standalone) = 66,536, never double-counted.
        assert_eq!(ledger.cpu.total_tracked_bytes, 66_536);

        // After releasing the RawRgbaBlob while legacy ImageBytes + Ready stay alive, legacy owns
        // the physical allocation and decoded still deduplicates against legacy.
        let mut s2 = image_surface("unrestricted-after-release", None, &[(&shared, true)], &[]);
        s2.snapshot.images.legacy_registered_bytes = (RAW_BYTES + 1_000) as u64;
        s2.snapshot.images.legacy_registered_buffers = vec![shared_id, standalone_id];
        let ledger2 = MemoryLedger::from_snapshots(None, vec![], vec![s2], false);
        assert_eq!(ledger2.cpu.encoded_unique_bytes, 0);
        assert_eq!(ledger2.cpu.legacy_registered_bytes, 66_536);
        assert_eq!(ledger2.cpu.decoded_images.resident_bytes, 0);
        assert_eq!(ledger2.cpu.decoded_alias_dedup_savings_bytes, 65_536);
        assert_eq!(ledger2.cpu.total_tracked_bytes, 66_536);
    }

    #[test]
    fn session_owned_blobs_stay_tracked_with_zero_one_and_two_windows_and_clear_on_release() {
        let pixels = Arc::new(vec![0x80; RAW_BYTES]);
        let raw = image_source(EncodedSourceKind::BlobRawRgba, &pixels);
        let session = |blobs: Vec<EncodedSourceSnapshot>| SessionSnapshotInput {
            js: SessionJsMemoryLedger {
                generation: 1,
                ..SessionJsMemoryLedger::default()
            },
            frame_streams_cpu_bytes: 0,
            image_handle_pools: ImagePoolLedgerSnapshot::default(),
            image_blobs: blobs,
        };

        // 0 windows: session-owned RawRgbaBlob is still physically tracked.
        let zero = MemoryLedger::from_snapshots(None, vec![session(vec![raw])], vec![], false);
        assert!(zero.surfaces.is_empty());
        assert_eq!(zero.cpu.blob_raw_rgba_bytes, 65_536);
        assert_eq!(zero.cpu.encoded_unique_bytes, 65_536);
        assert_eq!(zero.cpu.encoded_raw_surface_sum_bytes, 0);
        assert_eq!(zero.cpu.shared_dedup_savings_bytes, 0);
        assert_eq!(zero.cpu.total_tracked_bytes, 65_536);

        // 1 window: deduplicated against the session entry with 0 surface dedup savings.
        let one = MemoryLedger::from_snapshots(
            None,
            vec![session(vec![raw])],
            vec![image_surface("a", Some(raw), &[(&pixels, true)], &[])],
            false,
        );
        assert_eq!(one.cpu.blob_raw_rgba_bytes, 65_536);
        assert_eq!(one.cpu.encoded_unique_bytes, 65_536);
        assert_eq!(one.cpu.encoded_raw_surface_sum_bytes, 65_536);
        assert_eq!(one.cpu.shared_dedup_savings_bytes, 0);
        assert_eq!(one.cpu.decoded_images.resident_bytes, 0);
        assert_eq!(one.cpu.decoded_alias_dedup_savings_bytes, 65_536);
        assert_eq!(one.cpu.total_tracked_bytes, 65_536);

        // 2 windows: 1x physical allocation, 1x surface dedup savings (never inflated by session).
        let two = MemoryLedger::from_snapshots(
            None,
            vec![session(vec![raw])],
            vec![
                image_surface("a", Some(raw), &[(&pixels, true)], &[]),
                image_surface("b", Some(raw), &[(&pixels, true)], &[]),
            ],
            false,
        );
        assert_eq!(two.cpu.blob_raw_rgba_bytes, 65_536);
        assert_eq!(two.cpu.encoded_unique_bytes, 65_536);
        assert_eq!(two.cpu.encoded_raw_surface_sum_bytes, 131_072);
        assert_eq!(two.cpu.shared_dedup_savings_bytes, 65_536);
        assert_eq!(two.cpu.decoded_images.resident_bytes, 0);
        assert_eq!(two.cpu.decoded_alias_dedup_savings_bytes, 131_072);
        assert_eq!(two.cpu.total_tracked_bytes, 65_536);

        // After release: 0 bytes tracked.
        let released = MemoryLedger::from_snapshots(None, vec![session(vec![])], vec![], false);
        assert_eq!(released.cpu.blob_raw_rgba_bytes, 0);
        assert_eq!(released.cpu.encoded_unique_bytes, 0);
        assert_eq!(released.cpu.total_tracked_bytes, 0);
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
