//! Wire compression for huge raw Kitty frames (TB RGBA).
//!
//! Compress on the mux socket only. Outer terminals (Ghostty/Kitty via
//! `t=f`) are unreliable with `o=z` on a file payload — they treat the
//! deflated bytes as raw pixels and paint a tiny image stretched into the
//! placement (zoomed top-left corner). Clients must inflate before emit.

use std::io::{Read, Write};

/// Compress raw RGB/RGBA for the **mux wire** when it pays off.
///
/// TB full-screen frames are ~15 MiB uncompressed; zlib level-1 typically
/// shrinks UI screenshots to well under 1 MiB. Already-compressed payloads
/// (`zlib` / PNG) are returned unchanged.
pub fn maybe_zlib_for_wire(format: u8, zlib: bool, data: &[u8]) -> (bool, Vec<u8>) {
    if zlib || data.is_empty() {
        return (zlib, data.to_vec());
    }
    // Kitty f=24 (RGB) / f=32 (RGBA) only — PNG/JPEG stay as-is.
    if format != 24 && format != 32 {
        return (false, data.to_vec());
    }
    // Skip tiny blobs (icat thumbnails); compression overhead dominates.
    if data.len() < 256 * 1024 {
        return (false, data.to_vec());
    }
    match zlib_fast(data) {
        Some(z) if z.len() < data.len().saturating_mul(9) / 10 => (true, z),
        _ => (false, data.to_vec()),
    }
}

/// Inflate a Kitty `o=z` / mux-wire zlib payload back to raw pixels.
pub fn inflate_zlib(data: &[u8]) -> Option<Vec<u8>> {
    let mut dec = flate2::read::ZlibDecoder::new(data);
    let mut out = Vec::new();
    dec.read_to_end(&mut out).ok()?;
    Some(out)
}

fn zlib_fast(raw: &[u8]) -> Option<Vec<u8>> {
    let mut enc = flate2::write::ZlibEncoder::new(
        Vec::with_capacity(raw.len() / 8),
        flate2::Compression::fast(),
    );
    enc.write_all(raw).ok()?;
    enc.finish().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compresses_flat_rgba() {
        let raw = vec![0u8; 1024 * 1024]; // 1MiB flat
        let (z, out) = maybe_zlib_for_wire(32, false, &raw);
        assert!(z);
        assert!(out.len() < raw.len() / 10, "flat RGBA should shrink a lot");
    }

    #[test]
    fn leaves_png_alone() {
        let png = b"\x89PNG\r\n\x1a\nxxxxxxxx";
        let (z, out) = maybe_zlib_for_wire(100, false, png);
        assert!(!z);
        assert_eq!(out, png);
    }

    #[test]
    fn leaves_already_zlib() {
        let raw = vec![1u8; 512 * 1024];
        let (z, out) = maybe_zlib_for_wire(32, true, &raw);
        assert!(z);
        assert_eq!(out, raw);
    }

    #[test]
    fn roundtrip_inflate() {
        // UI-like: mostly flat with a little structure (above 256 KiB floor).
        let mut raw = vec![0u8; 512 * 1024];
        for (i, b) in raw.iter_mut().enumerate() {
            if i % 64 == 0 {
                *b = (i % 255) as u8;
            }
        }
        let (z, wire) = maybe_zlib_for_wire(32, false, &raw);
        assert!(z, "should compress");
        let back = inflate_zlib(&wire).expect("inflate");
        assert_eq!(back, raw);
    }
}
