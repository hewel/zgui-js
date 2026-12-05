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
    pub pixels: Arc<[u8]>,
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
    /// # Errors
    /// Returns `InvalidInput` for invalid dimensions or byte count, or an error if handle
    /// identifiers are exhausted.
    pub fn register_raw_rgba(
        &self,
        width: u32,
        height: u32,
        pixels: Arc<[u8]>,
        premultiplied: bool,
    ) -> io::Result<String> {
        if Self::raw_rgba_len(width, height) != Some(pixels.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "RGBA8 requires dimensions from 1 to 8192 and exactly four bytes per pixel",
            ));
        }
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

    pub(crate) fn revocations(&self) -> u64 {
        self.0.revocations.load(Ordering::Acquire)
    }

    pub(crate) fn prefix(&self) -> &str {
        &self.0.prefix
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
                .register_raw_rgba(width, height, vec![0; len].into(), false)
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
                .register_raw_rgba(8192, 1, vec![0; 8192 * 4].into(), false)
                .is_ok()
        );
    }
}
