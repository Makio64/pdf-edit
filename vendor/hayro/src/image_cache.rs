// Added for PDF Edit (see vendor/hayro/Cargo.toml).
//! Big raster images decoded once, then kept reduced.
//!
//! The JPEG decoder ignores the size a page needs, so a 31-megapixel photo drawn behind every page
//! of a Canva PDF was decoded and resized in full for each page, each page image and each save. An
//! image of at least [`MIN_PIXELS`] drawn at half its size or less is now first halved as many times
//! as it stays at least as large as needed, and that copy is kept, keyed by the image's own bytes.
//! The copy is the same whether it comes from the cache or from a fresh decode, so a page renders
//! the same either way.

use hayro_interpret::ImageData;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;
use std::sync::{Mutex, OnceLock, PoisonError};

/// Smaller images decode fast enough not to be kept.
const MIN_PIXELS: u64 = 2_000_000;

/// Memory the kept copies may use in all; one copy may take up to half of it. In the browser
/// that still holds a 31-megapixel photo halved once (23 MB) with its smaller copy.
#[cfg(not(target_arch = "wasm32"))]
const MAX_BYTES: usize = 256 << 20;
#[cfg(target_arch = "wasm32")]
const MAX_BYTES: usize = 64 << 20;

/// An image's encoded bytes and dictionary, and how many times it is halved.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Key {
    len: usize,
    data: u64,
    dict: u64,
    halvings: u32,
}

struct Entry {
    key: Key,
    image: ImageData,
    bytes: usize,
    last_use: u64,
}

#[derive(Default)]
struct Cache {
    entries: Vec<Entry>,
    bytes: usize,
    clock: u64,
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

/// How many times a `width` × `height` image drawn over `target_width` × `target_height` pixels
/// can be halved while staying at least that large: `None` for a small image or no halving.
pub(crate) fn halvings(width: u32, height: u32, target_width: u32, target_height: u32) -> Option<u32> {
    if u64::from(width) * u64::from(height) < MIN_PIXELS {
        return None;
    }
    let (tw, th) = (target_width.max(1), target_height.max(1));
    let mut k = 0;
    while k < 8 && width >> (k + 1) >= tw && height >> (k + 1) >= th {
        k += 1;
    }
    (k > 0).then_some(k)
}

/// The size of a `width` × `height` image halved `halvings` times.
pub(crate) fn halved(width: u32, height: u32, halvings: u32) -> (u32, u32) {
    ((width >> halvings).max(1), (height >> halvings).max(1))
}

/// Whether a `width` × `height` image of `channels` bytes per pixel, halved `halvings` times, is
/// small enough to be kept.
pub(crate) fn keeps(width: u32, height: u32, halvings: u32, channels: usize) -> bool {
    let (w, h) = halved(width, height, halvings);
    w as usize * h as usize * channels <= MAX_BYTES / 2
}

pub(crate) fn key(encoded: &[u8], dict: &[u8], halvings: u32) -> Key {
    let hash = |bytes: &[u8]| {
        let mut h = DefaultHasher::new();
        h.write(bytes);
        h.finish()
    };
    Key {
        len: encoded.len(),
        data: hash(encoded),
        dict: hash(dict),
        halvings,
    }
}

impl Key {
    /// The same image halved `halvings` times.
    pub(crate) fn with_halvings(self, halvings: u32) -> Self {
        Self { halvings, ..self }
    }
}

/// The kept copy for `key`, if any.
pub(crate) fn get(key: Key) -> Option<ImageData> {
    let mut cache = cache().lock().unwrap_or_else(PoisonError::into_inner);
    cache.clock += 1;
    let now = cache.clock;
    let entry = cache.entries.iter_mut().find(|e| e.key == key)?;
    entry.last_use = now;
    Some(entry.image.clone())
}

/// Keep `image` for `key`, forgetting the least recently used copies when memory runs short.
pub(crate) fn put(key: Key, image: &ImageData) {
    let bytes = match image {
        ImageData::Rgb(d) => d.data.len(),
        ImageData::Luma(d) => d.data.len(),
    };
    if bytes > MAX_BYTES / 2 {
        return;
    }
    let mut cache = cache().lock().unwrap_or_else(PoisonError::into_inner);
    if cache.entries.iter().any(|e| e.key == key) {
        return;
    }
    while cache.bytes + bytes > MAX_BYTES {
        let Some(oldest) = (0..cache.entries.len()).min_by_key(|&i| cache.entries[i].last_use) else {
            break;
        };
        let gone = cache.entries.swap_remove(oldest);
        cache.bytes -= gone.bytes;
    }
    cache.clock += 1;
    let last_use = cache.clock;
    cache.bytes += bytes;
    cache.entries.push(Entry {
        key,
        image: image.clone(),
        bytes,
        last_use,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_only_big_images_drawn_small() {
        // A 6716 × 4616 photo over a 72 dpi page (1253 px wide), then a 144 dpi one.
        assert_eq!(halvings(6716, 4616, 1253, 862), Some(2));
        assert_eq!(halvings(6716, 4616, 2506, 1723), Some(1));
        assert_eq!(halvings(6716, 4616, 4000, 3000), None);
        // A logo is decoded each time.
        assert_eq!(halvings(800, 600, 100, 75), None);
        assert_eq!(halved(6716, 4616, 2), (1679, 1154));
    }

    #[test]
    fn keeps_what_fits_in_half_the_memory() {
        // The 31-megapixel photo halved once: 3358 × 2308 × 3 bytes = 23 MB, kept on a Mac and in
        // the browser alike; in full it would not be.
        assert!(keeps(6716, 4616, 1, 3));
        assert!(keeps(6716, 4616, 2, 3));
        assert_eq!(keeps(6716, 4616, 0, 3), MAX_BYTES / 2 >= 6716 * 4616 * 3);
        assert!(!keeps(30000, 30000, 1, 3));
    }

    #[test]
    fn same_bytes_same_key() {
        let a = key(b"jpeg bytes", b"<< /Width 2 >>", 1);
        assert!(a == key(b"jpeg bytes", b"<< /Width 2 >>", 1));
        assert!(a != key(b"jpeg bytez", b"<< /Width 2 >>", 1));
        assert!(a != key(b"jpeg bytes", b"<< /Width 3 >>", 1));
        assert!(a != key(b"jpeg bytes", b"<< /Width 2 >>", 2));
    }
}
