use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rustc_hash::FxHashMap;

/// The session-owned images behind opaque `zgui-blob://` handles.
#[derive(Clone)]
pub struct ImageBlobs(Arc<Registry>);

/// An immutable image source retained by the session's handle table.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum BlobEntry {
    /// Encoded image bytes, interpreted by the ordinary image decoders.
    Encoded(Arc<[u8]>),
    /// Tightly packed, top-row-first RGBA8 pixels.
    RawRgba(RawRgbaBlob),
}

/// Raw RGBA8 with gamma-encoded sRGB color channels and linear alpha.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RawRgbaBlob {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Exactly four bytes per pixel, with no row padding.
    pub pixels: Arc<Vec<u8>>,
    /// Whether alpha has already been multiplied into the encoded RGB channels.
    pub premultiplied: bool,
}

struct Registry {
    prefix: String,
    assets: Mutex<FxHashMap<u64, BlobEntry>>,
    revocations: AtomicU64,
}

static NEXT_BLOB: AtomicU64 = AtomicU64::new(1);
const MAX_RAW_RGBA_DIMENSION: u32 = 8192;

impl ImageBlobs {
    /// Creates an empty and independent table for a session generation.
    pub fn new(generation: u64) -> Self {
        Self(Arc::new(Registry {
            prefix: format!("zgui-blob://{generation:x}-"),
            assets: Mutex::new(FxHashMap::default()),
            revocations: AtomicU64::new(0),
        }))
    }

    /// Registers immutable encoded bytes without copying them into the JavaScript heap.
    ///
    /// # Errors
    /// Returns an error if the process has exhausted its handle identifiers.
    pub fn register(&self, bytes: Arc<[u8]>) -> io::Result<String> {
        self.register_entry(BlobEntry::Encoded(bytes))
    }

    /// Returns the packed RGBA8 byte count, or `None` for an axis outside `1..=8192`.
    #[must_use]
    pub fn raw_rgba_len(width: u32, height: u32) -> Option<usize> {
        if !(1..=MAX_RAW_RGBA_DIMENSION).contains(&width)
            || !(1..=MAX_RAW_RGBA_DIMENSION).contains(&height)
        {
            return None;
        }
        usize::try_from(width.checked_mul(height)?.checked_mul(4)?).ok()
    }

    /// Registers immutable, tightly packed RGBA8 in top-row-first order.
    ///
    /// Tightly sized `Arc<Vec<u8>>` buffers (`capacity == len`) are stored zero-copy. Buffers with
    /// spare capacity are normalized to exact length at admission so retained handles and decoded
    /// caches cannot hold uncounted heap capacity beyond `pixels.len()`.
    ///
    /// # Errors
    /// Returns `InvalidInput` for invalid dimensions or byte count, or an error if handle
    /// identifiers are exhausted.
    pub fn register_raw_rgba(
        &self,
        width: u32,
        height: u32,
        pixels: Arc<Vec<u8>>,
        premultiplied: bool,
    ) -> io::Result<String> {
        let Some(expected) = Self::raw_rgba_len(width, height) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "RGBA8 requires dimensions from 1 to 8192 and exactly four bytes per pixel",
            ));
        };
        if pixels.len() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "RGBA8 requires dimensions from 1 to 8192 and exactly four bytes per pixel",
            ));
        }
        let pixels = if pixels.capacity() == expected {
            pixels
        } else {
            match Arc::try_unwrap(pixels) {
                Ok(mut owned) => {
                    owned.shrink_to_fit();
                    Arc::new(owned)
                }
                Err(shared) => Arc::new(shared.as_slice().to_vec()),
            }
        };
        debug_assert_eq!(pixels.capacity(), expected);
        self.register_entry(BlobEntry::RawRgba(RawRgbaBlob {
            width,
            height,
            pixels,
            premultiplied,
        }))
    }

    fn register_entry(&self, entry: BlobEntry) -> io::Result<String> {
        let mut id = NEXT_BLOB.load(Ordering::Relaxed);
        loop {
            let next = id
                .checked_add(1)
                .ok_or_else(|| io::Error::other("image handle identifiers exhausted"))?;
            match NEXT_BLOB.compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(current) => id = current,
            }
        }
        self.assets().insert(id, entry);
        Ok(format!("{}{id:x}", self.0.prefix))
    }

    /// Unregisters one handle idempotently; the next native settle retires its decoded pixels.
    /// Returns `true` only on the first release of a handle owned by this table.
    pub fn release(&self, src: &str) -> bool {
        let Some(id) = self.id(src) else {
            return false;
        };
        let removed = self.assets().remove(&id);
        if removed.is_some() {
            self.0.revocations.fetch_add(1, Ordering::Release);
        }
        removed.is_some()
    }

    /// Returns how many images remain registered in this session.
    pub fn len(&self) -> usize {
        self.assets().len()
    }

    /// Returns whether every handle has been released.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Unregisters every handle from this session and all its table clones.
    pub fn clear(&self) {
        // Drop potentially large buffers without holding the table lock.
        let removed = std::mem::take(&mut *self.assets());
        if !removed.is_empty() {
            self.0.revocations.fetch_add(1, Ordering::Release);
        }
    }

    pub(crate) fn contains(&self, src: &str) -> bool {
        self.id(src)
            .is_some_and(|id| self.assets().contains_key(&id))
    }

    /// Returns the encoded bytes registered for `src`, if still owned by this session.
    pub fn lookup(&self, src: &str) -> Option<Arc<[u8]>> {
        match self.assets().get(&self.id(src)?)? {
            BlobEntry::Encoded(bytes) => Some(Arc::clone(bytes)),
            BlobEntry::RawRgba(_) => None,
        }
    }

    /// Returns the registered source, sharing its immutable bytes without copying them.
    pub fn lookup_entry(&self, src: &str) -> Option<BlobEntry> {
        self.assets().get(&self.id(src)?).cloned()
    }

    /// Monotonic counter incremented whenever a live blob handle is released.
    pub fn revocations(&self) -> u64 {
        self.0.revocations.load(Ordering::Acquire)
    }

    pub(crate) fn prefix(&self) -> &str {
        &self.0.prefix
    }

    /// Returns read-only backing-buffer snapshots for every live handle owned by this table.
    pub fn memory_sources(&self) -> Vec<crate::budget::EncodedSourceSnapshot> {
        let mut sources = Vec::new();
        self.for_each_memory_entry(|_, entry| {
            let (kind, bytes): (crate::budget::EncodedSourceKind, &[u8]) = match entry {
                BlobEntry::Encoded(bytes) => {
                    (crate::budget::EncodedSourceKind::BlobEncoded, bytes.as_ref())
                }
                BlobEntry::RawRgba(raw) => (
                    crate::budget::EncodedSourceKind::BlobRawRgba,
                    raw.pixels.as_slice(),
                ),
            };
            sources.push(crate::budget::EncodedSourceSnapshot {
                kind,
                identity: crate::budget::BufferIdentity::of_slice(bytes),
                bytes: bytes.len() as u64,
                referenced_by_surface: false,
            });
        });
        sources
    }

    pub(crate) fn for_each_memory_entry(&self, mut visit: impl FnMut(u64, &BlobEntry)) {
        let guard = self.assets();
        for (&id, entry) in guard.iter() {
            visit(id, entry);
        }
    }

    pub(crate) fn id(&self, src: &str) -> Option<u64> {
        let id = src.strip_prefix(self.prefix())?;
        if id.starts_with('0') || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        u64::from_str_radix(id, 16).ok()
    }

    fn assets(&self) -> MutexGuard<'_, FxHashMap<u64, BlobEntry>> {
        self.0.assets.lock().expect("image handle table poisoned")
    }
}

impl fmt::Debug for ImageBlobs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageBlobs")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_rgba_rejects_invalid_dimensions_and_byte_counts() {
        let blobs = ImageBlobs::new(1);
        for (width, height, len) in [
            (0, 1, 0),
            (1, 0, 0),
            (8193, 1, 8193 * 4),
            (1, 8193, 8193 * 4),
            (u32::MAX, u32::MAX, 4),
            (1, 1, 3),
            (1, 1, 5),
        ] {
            let error = blobs
                .register_raw_rgba(width, height, Arc::new(vec![0; len]), false)
                .expect_err("invalid RGBA8 must not register");
            assert_eq!(
                error.kind(),
                io::ErrorKind::InvalidInput,
                "{width}×{height}, {len} bytes"
            );
        }
        assert!(blobs.is_empty());
        assert!(
            blobs
                .register_raw_rgba(8192, 1, Arc::new(vec![0; 8192 * 4]), false)
                .is_ok()
        );
    }

    #[test]
    fn raw_rgba_normalizes_oversized_capacity_and_preserves_exact_zero_copy() {
        let blobs = ImageBlobs::new(2);

        // Exact-capacity Arc<Vec<u8>> stays zero-copy (pointer identity preserved).
        let exact = Arc::new(vec![128, 0, 0, 128]);
        let exact_src = blobs
            .register_raw_rgba(1, 1, Arc::clone(&exact), true)
            .expect("exact-capacity blob registers");
        let Some(BlobEntry::RawRgba(stored_exact)) = blobs.lookup_entry(&exact_src) else {
            panic!("expected RawRgba entry");
        };
        assert!(Arc::ptr_eq(&exact, &stored_exact.pixels));
        assert_eq!(stored_exact.pixels.capacity(), 4);

        // Unshared oversized-capacity Vec is shrunk to exact length at admission.
        let mut oversized_unshared = Vec::with_capacity(8 * 1024 * 1024);
        oversized_unshared.extend_from_slice(&[10, 20, 30, 255]);
        assert!(oversized_unshared.capacity() >= 8 * 1024 * 1024);
        let unshared_src = blobs
            .register_raw_rgba(1, 1, Arc::new(oversized_unshared), true)
            .expect("unshared oversized-capacity blob registers");
        let Some(BlobEntry::RawRgba(stored_unshared)) = blobs.lookup_entry(&unshared_src) else {
            panic!("expected RawRgba entry");
        };
        assert_eq!(stored_unshared.pixels.as_slice(), &[10, 20, 30, 255]);
        assert_eq!(stored_unshared.pixels.capacity(), 4);

        // Shared oversized-capacity Arc<Vec<u8>> is copied into a tightly sized allocation so
        // ImageBlobs never retains the caller's 8 MiB backing capacity.
        let mut oversized_shared_vec = Vec::with_capacity(8 * 1024 * 1024);
        oversized_shared_vec.extend_from_slice(&[40, 50, 60, 255]);
        let oversized_shared = Arc::new(oversized_shared_vec);
        let shared_src = blobs
            .register_raw_rgba(1, 1, Arc::clone(&oversized_shared), true)
            .expect("shared oversized-capacity blob registers");
        let Some(BlobEntry::RawRgba(stored_shared)) = blobs.lookup_entry(&shared_src) else {
            panic!("expected RawRgba entry");
        };
        assert!(!Arc::ptr_eq(&oversized_shared, &stored_shared.pixels));
        assert_eq!(stored_shared.pixels.as_slice(), &[40, 50, 60, 255]);
        assert_eq!(stored_shared.pixels.capacity(), 4);
    }
}
