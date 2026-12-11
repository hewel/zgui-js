//! Bounded concurrent-readable cache of pure-text [`LineBox`] slices shared across boxes.
//!
//! In tables, lists and badge columns, hundreds or thousands of inline formatting contexts carry
//! identical pure text (`generated.items.is_empty()` and no floats) and break under identical width
//! constraints, font struts and scale. While [`InlineResolution`](crate::inline::resolved::InlineResolution)
//! itself carries box-local state (`sources` naming this box's `TextRun` keys, box-local
//! `ParagraphId` / variant `ParagraphKey`, and `text-overflow` `EllipsisSource`), the broken
//! `[LineBox]` geometry before any ellipsis cut is purely a function of the shaped paragraph's
//! content key, the exact float-bit width constraint, basis height, root strut, per-run extents,
//! and device scale.
//!
//! Sharing `Arc<[LineBox]>` across matching pure-text contexts lets every worker in an 8-thread
//! layout batch read the computed line slice without re-running `lines::compute` or allocating a
//! duplicate `Vec<LineBox>` per cell. Contexts that actually annotate a `text-overflow` ellipsis
//! copy-on-write a private `Arc<[LineBox]>` and never write the annotated slice back here.

use core::hash::{Hash, Hasher};
use std::sync::{Arc, PoisonError, RwLock};

use rustc_hash::{FxHashMap, FxHasher};
use zgui_text::{ParagraphKey, StrutMetrics};
use zgui_text_style::{BreakingKey, Digest};

use crate::inline::lines::LineBox;
use crate::inline::strut::RunExtents;
use crate::measure::Measured;

/// Number of independent `RwLock` shards so 8 layout workers rarely contend on a miss.
const SHARDS: usize = 16;

/// Maximum cached entries per shard (`16 * 256 = 4,096` entries total across the store).
const MAX_PER_SHARD: usize = 256;

/// Exact bit-level key for a pure-text line-box computation.
///
/// Widths and metrics are stored as raw IEEE-754 `to_bits()` values (never rounded), preserving
/// sub-pixel `BREAK_TOLERANCE` boundaries across fractional display scales, while `breaking_key`
/// distinguishes breaking-only CSS properties (`text-align`, `text-align-last`, `text-justify`,
/// `text-indent`, and `line-break`) that share one shaped `ParagraphKey`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PureLinesKey {
    /// Content hash of the pure-text paragraph (`ParagraphKey::of`).
    pub(crate) base: ParagraphKey,
    /// Hash of all breaking-side style and width/indent inputs (`BreakRequest::key()`).
    pub(crate) breaking_key: BreakingKey,
    /// Discriminant of `measure::Constraint`: `0` = `Definite`, `1` = `MinContent`, `2` = `MaxContent`.
    pub(crate) constraint_tag: u8,
    /// Exact `f32::to_bits()` of the definite width, or `0` for intrinsic constraints.
    pub(crate) constraint_bits: u32,
    /// Exact `f32::to_bits()` of all five `StrutMetrics` fields.
    pub(crate) root_strut: [u32; 5],
    /// Digest of `run_extents` length and every run's four `f32::to_bits()` extents.
    pub(crate) run_extents_digest: u64,
    /// Exact `f32::to_bits()` of the device scale.
    pub(crate) scale_bits: u32,
}

impl PureLinesKey {
    /// Builds a cache key from the exact inputs of a pure-text line break and line-box stack.
    pub(crate) fn new(
        base: ParagraphKey,
        breaking_key: BreakingKey,
        constraint_tag: u8,
        constraint_bits: u32,
        root_strut: &StrutMetrics,
        run_extents: &[RunExtents],
        scale: f32,
    ) -> Self {
        let mut digest = Digest::new();
        digest.push(run_extents.len());
        for extent in run_extents {
            digest.push(extent.line.above.to_bits());
            digest.push(extent.line.below.to_bits());
            digest.push(extent.content.above.to_bits());
            digest.push(extent.content.below.to_bits());
        }
        Self {
            base,
            breaking_key,
            constraint_tag,
            constraint_bits,
            root_strut: [
                root_strut.font_ascent.0.to_bits(),
                root_strut.font_descent.0.to_bits(),
                root_strut.line_height.0.to_bits(),
                root_strut.x_height.0.to_bits(),
                root_strut.font_size.0.to_bits(),
            ],
            run_extents_digest: digest.finish(),
            scale_bits: scale.to_bits(),
        }
    }
}

/// Cached pure-text line slice and break metadata, never carrying ellipsis annotations.
#[derive(Clone, Debug)]
pub(crate) struct PureLinesEntry {
    /// Un-annotated CSS line boxes, shared across every matching pure-text box.
    pub(crate) lines: Arc<[LineBox]>,
    /// Resolved base paragraph direction from the shaper.
    pub(crate) is_rtl: bool,
    /// Size and baselines computed from the un-annotated line stack.
    pub(crate) measured: Measured,
}

/// Sharded, bounded concurrent-readable table of pure-text `Arc<[LineBox]>` slices.
#[derive(Debug)]
pub(crate) struct PureLinesCache {
    shards: [RwLock<FxHashMap<PureLinesKey, PureLinesEntry>>; SHARDS],
}

impl Default for PureLinesCache {
    fn default() -> Self {
        Self {
            shards: core::array::from_fn(|_| RwLock::new(FxHashMap::default())),
        }
    }
}

impl PureLinesCache {
    fn shard_of(base: ParagraphKey) -> usize {
        let mut hasher = FxHasher::default();
        base.hash(&mut hasher);
        (hasher.finish() as usize) & (SHARDS - 1)
    }

    /// Looks up a previously computed pure-text line slice.
    pub(crate) fn get(&self, key: &PureLinesKey) -> Option<PureLinesEntry> {
        let shard = self.shards[Self::shard_of(key.base)]
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        shard.get(key).cloned()
    }

    /// Publishes a result only if no other worker has already filled this key.
    pub(crate) fn intern(&self, key: PureLinesKey, entry: PureLinesEntry) -> PureLinesEntry {
        debug_assert!(
            entry.lines.iter().all(|line| line.ellipsis.is_none()),
            "ellipsis-annotated lines must never enter PureLinesCache"
        );
        let mut shard = self.shards[Self::shard_of(key.base)]
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(published) = shard.get(&key) {
            return published.clone();
        }
        if shard.len() >= MAX_PER_SHARD {
            let mut keep = false;
            shard.retain(|_, _| {
                keep = !keep;
                keep
            });
        }
        shard.insert(key, entry.clone());
        entry
    }

    /// Clears every cached line slice (called on scale or font invalidation via `mark_all_dirty`).
    pub(crate) fn clear(&self) {
        for lock in &self.shards {
            lock.write().unwrap_or_else(PoisonError::into_inner).clear();
        }
    }

    /// Drops every cached entry whose base paragraph key is in `bases`, locking each touched shard
    /// at most once.
    pub(crate) fn evict_bases(&self, bases: &[ParagraphKey]) {
        use rustc_hash::FxHashSet;
        match bases {
            [] => {}
            &[base] => {
                let mut shard = self.shards[Self::shard_of(base)]
                    .write()
                    .unwrap_or_else(PoisonError::into_inner);
                shard.retain(|key, _| key.base != base);
            }
            many => {
                let mut touched_mask = 0u16;
                let mut drop_set: FxHashSet<ParagraphKey> =
                    FxHashSet::with_capacity_and_hasher(many.len(), Default::default());
                for &base in many {
                    touched_mask |= 1u16 << Self::shard_of(base);
                    drop_set.insert(base);
                }
                while touched_mask != 0 {
                    let shard_idx = touched_mask.trailing_zeros() as usize;
                    touched_mask &= touched_mask - 1;
                    let mut shard = self.shards[shard_idx]
                        .write()
                        .unwrap_or_else(PoisonError::into_inner);
                    shard.retain(|key, _| !drop_set.contains(&key.base));
                }
            }
        }
    }

    /// Heap bytes of the `LineBox` slices held in this cache whose `Arc` is also shared outside
    /// any single exclusive `BoxLayout` (`strong_count > 1` or cache-only `strong_count == 1`).
    pub(crate) fn heap_bytes(&self) -> usize {
        let mut total = 0usize;
        for lock in &self.shards {
            let shard = lock.read().unwrap_or_else(PoisonError::into_inner);
            for entry in shard.values() {
                total += entry.lines.len() * core::mem::size_of::<LineBox>();
            }
        }
        total
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use zgui_text::{ParagraphKey, StrutMetrics};
    use zgui_text_style::BreakingKey;

    use super::{PureLinesCache, PureLinesEntry, PureLinesKey};
    use crate::inline::lines::LineBox;
    use crate::measure::Measured;

    #[test]
    fn concurrent_publishers_all_receive_the_winning_allocation() {
        const WORKERS: usize = 8;
        let cache = PureLinesCache::default();
        let barrier = Barrier::new(WORKERS);
        let key = PureLinesKey::new(
            ParagraphKey(1),
            BreakingKey(2),
            0,
            80.0_f32.to_bits(),
            &StrutMetrics::default(),
            &[],
            1.0,
        );
        let published = std::thread::scope(|scope| {
            let workers = std::array::from_fn::<_, WORKERS, _>(|_| {
                scope.spawn(|| {
                    assert!(cache.get(&key).is_none());
                    let extents = crate::inline::strut::Extents {
                        above: 10.0,
                        below: 4.0,
                    };
                    let entry = PureLinesEntry {
                        lines: Arc::new([LineBox {
                            text: 0..5,
                            top: 0.0,
                            extents,
                            ink: extents,
                            width: 40.0,
                            offset: 0.0,
                            ellipsis: None,
                        }]),
                        is_rtl: false,
                        measured: Measured::sized(40.0, 14.0).with_baseline(10.0),
                    };
                    // Every contender has independently computed its answer before any publishes.
                    barrier.wait();
                    cache.intern(key, entry)
                })
            });
            workers.map(|worker| worker.join().expect("publisher completed"))
        });
        let held = cache.get(&key).expect("one entry was published");
        for entry in published {
            assert!(Arc::ptr_eq(&held.lines, &entry.lines));
            assert_eq!(held.measured, entry.measured);
        }
    }
}
