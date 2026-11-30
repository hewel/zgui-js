//! Persistent, byte-bounded LRU store of cached container GPU surface tiles (`<= 512×512`).
//!
//! Tiles are allocated in the renderer's composed texture format so every existing pipeline draws
//! into them without extra shader compilation, and they are composited back through the existing
//! filtering `External` pipeline.

use rustc_hash::FxHashMap;
use zgui_geom::{Device, DevicePx, Rect, Size};
use zgui_render::{
    DEFAULT_SURFACE_CACHE_BUDGET_BYTES, SURFACE_TILE_SIZE, SurfaceCacheStats, SurfaceGridEpoch,
    SurfaceTileInfo, SurfaceTileSpec,
};
use zgui_scene::SurfaceTileId;

use crate::gpu::device::Gpu;

/// Texture usages required by a surface-cache tile: rendered into on capture, sampled on
/// composite, copied from by internal `backdrop-filter`, and copied into by seam-padded captures.
const TILE_USAGE: wgpu::TextureUsages = wgpu::TextureUsages::RENDER_ATTACHMENT
    .union(wgpu::TextureUsages::TEXTURE_BINDING)
    .union(wgpu::TextureUsages::COPY_SRC)
    .union(wgpu::TextureUsages::COPY_DST);

/// One resident GPU surface-cache tile.
#[derive(Debug)]
struct TileEntry {
    id: SurfaceTileId,
    surface_id: u64,
    epoch_id: u64,
    content_gen: u64,
    tx: i32,
    ty: i32,
    extent: Size<i32, Device>,
    format: wgpu::TextureFormat,
    raster_scale: [f32; 2],
    local_bounds: Rect<DevicePx, Device>,
    valid_local: Rect<DevicePx, Device>,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    bytes: u64,
    last_used_frame: u64,
    pinned_frame: u64,
    captured: bool,
    retired: bool,
}

/// Persistent GPU store of `<= 512×512` cached container surface tiles.
#[derive(Debug)]
pub struct SurfaceTileStore {
    budget: u64,
    frame: u64,
    next_id: u64,
    next_epoch_id: u64,
    epochs: FxHashMap<u64, (u64, SurfaceGridEpoch)>,
    tiles: FxHashMap<SurfaceTileId, TileEntry>,
    by_key: FxHashMap<(u64, i32, i32), SurfaceTileId>,
    bytes: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl Default for SurfaceTileStore {
    fn default() -> Self {
        Self::new(DEFAULT_SURFACE_CACHE_BUDGET_BYTES)
    }
}

impl SurfaceTileStore {
    /// Creates an empty tile store capped at `budget` bytes.
    pub fn new(budget: u64) -> Self {
        Self {
            budget,
            frame: 0,
            next_id: 1,
            next_epoch_id: 1,
            epochs: FxHashMap::default(),
            tiles: FxHashMap::default(),
            by_key: FxHashMap::default(),
            bytes: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// Advances the frame counter, unpinning previous-frame tiles while keeping them resident.
    ///
    /// Drops any stale reserved tiles that were never captured as well as any retired tiles that
    /// were kept alive only for the previous frame's in-flight command buffer, then retries budget
    /// trimming if a previous budget reduction was blocked by pinned tiles.
    pub fn begin_frame(&mut self) {
        self.frame = self.frame.wrapping_add(1).max(1);
        let stale: Vec<SurfaceTileId> = self
            .tiles
            .values()
            .filter(|entry| !entry.captured || entry.retired)
            .map(|entry| entry.id)
            .collect();
        for id in stale {
            self.remove_tile(id);
        }
        if self.bytes > self.budget {
            let _ = self.evict_for(0);
        }
    }

    /// Returns the active grid epoch for `surface_id`, if any.
    pub fn epoch(&self, surface_id: u64) -> Option<SurfaceGridEpoch> {
        self.epochs.get(&surface_id).map(|&(_, epoch)| epoch)
    }

    /// Sets a new grid epoch for `surface_id`, detaching earlier-epoch keys immediately and
    /// retiring their tiles (deferring physical drop only for tiles still pinned this frame).
    pub fn set_epoch(&mut self, surface_id: u64, epoch: SurfaceGridEpoch) {
        let same = self.epochs.get(&surface_id).map(|&(_, e)| e) == Some(epoch);
        if same {
            return;
        }
        let epoch_id = self.next_epoch_id;
        self.next_epoch_id = self.next_epoch_id.wrapping_add(1).max(1);
        self.epochs.insert(surface_id, (epoch_id, epoch));
        self.detach_surface_tiles(surface_id);
    }

    /// Probes a confirmed-captured tile for `(surface_id, content_gen, tx, ty)` matching the
    /// active epoch, without pinning it yet.
    pub fn lookup(
        &mut self,
        surface_id: u64,
        content_gen: u64,
        tx: i32,
        ty: i32,
    ) -> Option<SurfaceTileInfo> {
        let id = match self.by_key.get(&(surface_id, tx, ty)).copied() {
            Some(id) => id,
            None => {
                self.misses += 1;
                return None;
            }
        };
        let Some(entry) = self.tiles.get(&id) else {
            self.by_key.remove(&(surface_id, tx, ty));
            self.misses += 1;
            return None;
        };
        let active_epoch = self.epochs.get(&surface_id).map_or(0, |&(eid, _)| eid);
        if entry.retired
            || !entry.captured
            || entry.content_gen != content_gen
            || entry.epoch_id != active_epoch
        {
            self.misses += 1;
            return None;
        }
        Some(SurfaceTileInfo {
            tile_id: entry.id,
            raster_scale: entry.raster_scale,
            local_bounds: entry.local_bounds,
            valid_local: entry.valid_local,
        })
    }

    /// Pins a confirmed-captured, non-retired tile for the current frame and counts the hit.
    pub fn pin(&mut self, id: SurfaceTileId) -> bool {
        let Some(entry) = self.tiles.get_mut(&id) else {
            return false;
        };
        if entry.retired || !entry.captured {
            return false;
        }
        entry.last_used_frame = self.frame;
        entry.pinned_frame = self.frame;
        self.hits += 1;
        true
    }

    /// Reserves (or reuses) a GPU tile texture matching `spec` in `format`, pinning it for the
    /// current frame.
    ///
    /// Returns `None` if `spec.pixel_size` is invalid or if the soft byte budget cannot fit the
    /// tile even after evicting all unpinned tiles.
    pub fn reserve(
        &mut self,
        gpu: &Gpu,
        format: wgpu::TextureFormat,
        spec: SurfaceTileSpec,
    ) -> Option<SurfaceTileId> {
        let extent = spec.pixel_size;
        if extent.width <= 0
            || extent.height <= 0
            || extent.width > SURFACE_TILE_SIZE
            || extent.height > SURFACE_TILE_SIZE
        {
            return None;
        }
        let cost = texture_bytes_for(format, extent);
        if cost > self.budget {
            return None;
        }
        let active_epoch = self.epochs.get(&spec.surface_id).map_or(0, |&(eid, _)| eid);
        let key = (spec.surface_id, spec.tx, spec.ty);
        if let Some(existing_id) = self.by_key.get(&key).copied()
            && let Some(existing) = self.tiles.get(&existing_id)
        {
            if existing.pinned_frame == self.frame {
                // Already reserved or pinned in this frame; do not clobber an in-flight tile.
                return None;
            }
            if existing.extent == extent && existing.format == format {
                // Reuse the resident texture allocation in place under a fresh id.
                let mut reused = self.remove_tile_entry(existing_id)?;
                let id = self.mint_id();
                reused.id = id;
                reused.epoch_id = active_epoch;
                reused.content_gen = spec.content_gen;
                reused.raster_scale = spec.raster_scale;
                reused.local_bounds = spec.local_bounds;
                reused.valid_local = spec.local_bounds;
                reused.last_used_frame = self.frame;
                reused.pinned_frame = self.frame;
                reused.captured = false;
                reused.retired = false;
                self.bytes += reused.bytes;
                self.by_key.insert(key, id);
                self.tiles.insert(id, reused);
                return Some(id);
            }
            self.remove_tile(existing_id);
        }

        if self.bytes.saturating_add(cost) > self.budget && !self.evict_for(cost) {
            return None;
        }

        let texture = gpu.device().create_texture(&wgpu::TextureDescriptor {
            label: Some("zgui.surface_cache.tile"),
            size: wgpu::Extent3d {
                width: extent.width as u32,
                height: extent.height as u32,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: TILE_USAGE,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let id = self.mint_id();
        let entry = TileEntry {
            id,
            surface_id: spec.surface_id,
            epoch_id: active_epoch,
            content_gen: spec.content_gen,
            tx: spec.tx,
            ty: spec.ty,
            extent,
            format,
            raster_scale: spec.raster_scale,
            local_bounds: spec.local_bounds,
            valid_local: spec.local_bounds,
            texture,
            view,
            bytes: cost,
            last_used_frame: self.frame,
            pinned_frame: self.frame,
            captured: false,
            retired: false,
        };
        self.bytes += cost;
        self.by_key.insert(key, id);
        self.tiles.insert(id, entry);
        Some(id)
    }

    /// Marks `id` as successfully captured into GPU memory with the given valid local rectangle.
    pub fn mark_captured(&mut self, id: SurfaceTileId, valid_local: Rect<DevicePx, Device>) {
        if let Some(entry) = self.tiles.get_mut(&id) {
            entry.captured = true;
            entry.valid_local = valid_local;
        }
    }

    /// Immediately retires every tile and epoch belonging to `surface_id`, detaching all logical
    /// keys immediately and deferring physical drop only for tiles still pinned this frame.
    pub fn retire_surface(&mut self, surface_id: u64) {
        self.epochs.remove(&surface_id);
        self.detach_surface_tiles(surface_id);
    }

    /// Detaches all logical keys for `surface_id`, immediately dropping unpinned tiles and marking
    /// pinned tiles as `retired` so `begin_frame` frees them on the very next frame.
    fn detach_surface_tiles(&mut self, surface_id: u64) {
        let mut to_remove = Vec::new();
        let mut to_retire = Vec::new();
        for entry in self.tiles.values() {
            if entry.surface_id != surface_id {
                continue;
            }
            if entry.pinned_frame == self.frame {
                to_retire.push((entry.id, entry.tx, entry.ty));
            } else {
                to_remove.push(entry.id);
            }
        }
        for id in to_remove {
            self.remove_tile(id);
        }
        for (id, tx, ty) in to_retire {
            let key = (surface_id, tx, ty);
            if self.by_key.get(&key).copied() == Some(id) {
                self.by_key.remove(&key);
            }
            if let Some(entry) = self.tiles.get_mut(&id) {
                entry.retired = true;
            }
        }
    }

    /// Retires every tile whose format no longer matches `format` (e.g. after surface format change).
    pub fn retain_format(&mut self, format: wgpu::TextureFormat) {
        let wrong: Vec<SurfaceTileId> = self
            .tiles
            .values()
            .filter(|entry| entry.format != format)
            .map(|entry| entry.id)
            .collect();
        for &id in &wrong {
            self.remove_tile(id);
        }
        if !wrong.is_empty() {
            self.epochs.clear();
        }
    }

    /// Releases every tile not pinned by the current frame and reports bytes freed.
    pub fn release_unused(&mut self) -> u64 {
        let before = self.bytes;
        let ids: Vec<SurfaceTileId> = self
            .tiles
            .values()
            .filter(|entry| entry.pinned_frame != self.frame)
            .map(|entry| entry.id)
            .collect();
        for id in ids {
            self.remove_tile(id);
        }
        if self.tiles.is_empty() {
            self.epochs.clear();
        }
        before.saturating_sub(self.bytes)
    }

    /// Releases every cached tile and epoch unconditionally (used on idle trim and device recovery).
    pub fn clear(&mut self) -> u64 {
        let freed = self.bytes;
        self.tiles.clear();
        self.by_key.clear();
        self.epochs.clear();
        self.bytes = 0;
        freed
    }

    /// Updates the soft byte budget, evicting oldest unpinned tiles to fit.
    pub fn set_budget(&mut self, bytes: u64) {
        self.budget = bytes;
        if self.bytes > self.budget {
            let _ = self.evict_for(0);
        }
    }

    /// The view of a resident tile texture.
    pub fn view(&self, id: SurfaceTileId) -> Option<&wgpu::TextureView> {
        self.tiles.get(&id).map(|entry| &entry.view)
    }

    /// The underlying texture of a resident tile.
    pub fn texture(&self, id: SurfaceTileId) -> Option<&wgpu::Texture> {
        self.tiles.get(&id).map(|entry| &entry.texture)
    }

    /// The format of a resident tile.
    pub fn format(&self, id: SurfaceTileId) -> Option<wgpu::TextureFormat> {
        self.tiles.get(&id).map(|entry| entry.format)
    }

    /// The texel extent of a resident tile.
    pub fn extent(&self, id: SurfaceTileId) -> Option<Size<i32, Device>> {
        self.tiles.get(&id).map(|entry| entry.extent)
    }

    /// Total GPU memory held by resident tiles, in bytes.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Bytes currently pinned for the active frame.
    pub fn pinned_bytes(&self) -> u64 {
        self.tiles
            .values()
            .filter(|entry| entry.pinned_frame == self.frame)
            .map(|entry| entry.bytes)
            .sum()
    }

    /// Residency and eviction statistics.
    pub fn stats(&self) -> SurfaceCacheStats {
        SurfaceCacheStats {
            resident_tiles: self.tiles.len() as u32,
            resident_bytes: self.bytes,
            budget_bytes: self.budget,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }

    /// Evicts oldest unpinned tiles until `cost` more bytes fit within `self.budget`.
    fn evict_for(&mut self, cost: u64) -> bool {
        while self.bytes.saturating_add(cost) > self.budget {
            let victim = self
                .tiles
                .values()
                .filter(|entry| entry.pinned_frame != self.frame)
                .min_by_key(|entry| (entry.last_used_frame, entry.id.0))
                .map(|entry| entry.id);
            let Some(id) = victim else {
                return false;
            };
            self.remove_tile(id);
            self.evictions += 1;
        }
        true
    }

    fn remove_tile(&mut self, id: SurfaceTileId) {
        let _ = self.remove_tile_entry(id);
    }

    fn remove_tile_entry(&mut self, id: SurfaceTileId) -> Option<TileEntry> {
        let entry = self.tiles.remove(&id)?;
        self.bytes = self.bytes.saturating_sub(entry.bytes);
        let key = (entry.surface_id, entry.tx, entry.ty);
        if self.by_key.get(&key).copied() == Some(id) {
            self.by_key.remove(&key);
        }
        Some(entry)
    }

    fn mint_id(&mut self) -> SurfaceTileId {
        let id = SurfaceTileId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }
}

fn texture_bytes_for(format: wgpu::TextureFormat, extent: Size<i32, Device>) -> u64 {
    let bpp = u64::from(format.block_copy_size(None).unwrap_or(4));
    bpp * extent.width.max(1) as u64 * extent.height.max(1) as u64
}
