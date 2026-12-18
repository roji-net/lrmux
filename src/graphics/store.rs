//! Per-pane Kitty image blob store with a simple size cap.

use std::collections::HashMap;

/// Soft cap on total stored image bytes per pane. TB can push multi‑MiB
/// RGBA frames; keep only a couple so attach/retransmit stays bounded.
const MAX_BYTES: usize = 48 * 1024 * 1024;
/// Hard cap on distinct image ids retained (newest wins).
const MAX_IMAGES: usize = 8;

#[derive(Debug, Clone)]
pub struct StoredImage {
    pub width: u32,
    pub height: u32,
    pub format: u8,
    pub zlib: bool,
    pub data: Vec<u8>,
    pub place_cols: Option<u32>,
    pub place_rows: Option<u32>,
}

/// Content fingerprint so we can skip resending an unchanged blob.
///
/// Must be sensitive to **local** edits: TB full-screen RGBA frames keep the
/// same size/dims, and typing in a web input only flips a small region. A
/// previous first/last/mid sample stayed identical until a window-move
/// forced a broader repaint — caret updates were silently dropped.
pub fn image_fingerprint(width: u32, height: u32, format: u8, zlib: bool, data: &[u8]) -> u64 {
    let mut h = width as u64;
    h = h
        .wrapping_mul(0x9e3779b97f4a7c15)
        .wrapping_add(height as u64);
    h = h
        .wrapping_mul(0x9e3779b97f4a7c15)
        .wrapping_add(((format as u64) << 8) | u64::from(zlib));
    h = h
        .wrapping_mul(0x9e3779b97f4a7c15)
        .wrapping_add(data.len() as u64);
    // Full FNV-1a over the payload. Stride sampling still missed single-byte
    // caret edits between sample points; 15 MiB is fine (µs–low ms).
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[derive(Debug, Default)]
pub struct ImageStore {
    images: HashMap<u32, StoredImage>,
    total_bytes: usize,
    /// Insertion order for crude eviction.
    order: Vec<u32>,
}

impl ImageStore {
    pub fn insert(&mut self, id: u32, img: StoredImage) {
        if img.data.is_empty() && img.width == 0 {
            // Placement-only update: merge onto existing.
            if let Some(existing) = self.images.get_mut(&id) {
                if img.place_cols.is_some() {
                    existing.place_cols = img.place_cols;
                }
                if img.place_rows.is_some() {
                    existing.place_rows = img.place_rows;
                }
            }
            return;
        }
        self.remove(id);
        while (self.total_bytes + img.data.len() > MAX_BYTES || self.order.len() >= MAX_IMAGES)
            && !self.order.is_empty()
        {
            let old = self.order.remove(0);
            self.remove(old);
        }
        self.total_bytes += img.data.len();
        self.order.push(id);
        self.images.insert(id, img);
    }

    pub fn get(&self, id: u32) -> Option<&StoredImage> {
        self.images.get(&id)
    }

    pub fn remove(&mut self, id: u32) -> Option<StoredImage> {
        if let Some(img) = self.images.remove(&id) {
            self.total_bytes = self.total_bytes.saturating_sub(img.data.len());
            self.order.retain(|x| *x != id);
            Some(img)
        } else {
            None
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (u32, &StoredImage)> {
        self.images.iter().map(|(k, v)| (*k, v))
    }

    pub fn ids_in_order(&self) -> &[u32] {
        &self.order
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_differs_on_local_edit() {
        let mut a = vec![7u8; 1_000_000];
        let mut b = a.clone();
        // Simulate a caret/glyph change far from the corners.
        b[123_456] ^= 0xff;
        let fa = image_fingerprint(100, 50, 32, false, &a);
        let fb = image_fingerprint(100, 50, 32, false, &b);
        assert_ne!(fa, fb, "local mid-buffer edit must change fingerprint");
        a[0] ^= 1;
        assert_ne!(
            image_fingerprint(100, 50, 32, false, &a),
            fa,
            "leading-byte edit must change fingerprint"
        );
    }

    #[test]
    fn fingerprint_stable_for_identical() {
        let data = vec![42u8; 50_000];
        let f1 = image_fingerprint(10, 20, 24, true, &data);
        let f2 = image_fingerprint(10, 20, 24, true, &data);
        assert_eq!(f1, f2);
    }
}
