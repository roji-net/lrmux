//! Re-encode Kitty raw RGB/RGBA for iTerm `-CC` OSC 1337.
//!
//! Control-mode panes only paint PNG/JPEG via OSC 1337. TB ships huge
//! `f=24`/`f=32` frames; we downscale + encode until the blob fits the
//! `%output` budget (~1.5 MiB), gated by [`crate::config::CcRawImages`].

use crate::config::CcRawImages;
use crate::graphics::placeholder::{ITERM2_INLINE_MAX_BYTES, emit_iterm2_inline};

/// JPEG quality for `-CC` re-encode (1–100). Fixed for now; tune via config later.
const JPEG_QUALITY: u8 = 70;
/// Stop shrinking below this short edge (pixels).
const MIN_EDGE: u32 = 64;
/// Max downscale attempts (each ~¾ linear).
const MAX_SCALES: usize = 12;

/// How the OSC payload was produced (for logs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CcEncodeKind {
    /// Blob was already PNG/JPEG under the size cap.
    Native,
    Jpeg {
        width: u32,
        height: u32,
    },
    Png {
        width: u32,
        height: u32,
    },
}

impl CcEncodeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Jpeg { .. } => "jpeg",
            Self::Png { .. } => "png",
        }
    }
}

/// Build an OSC 1337 sequence for a control client.
///
/// Prefers a native PNG/JPEG blob. Otherwise, when `mode` is Jpeg/Png and
/// `format` is Kitty raw RGB/RGBA, re-encodes (inflating zlib first).
#[allow(clippy::too_many_arguments)]
pub fn iterm2_seq_for_cc(
    cols: u32,
    rows: u32,
    width: u32,
    height: u32,
    format: u8,
    zlib: bool,
    data: &[u8],
    mode: CcRawImages,
) -> Option<(Vec<u8>, CcEncodeKind)> {
    if let Some(seq) = emit_iterm2_inline(cols, rows, data) {
        return Some((seq, CcEncodeKind::Native));
    }
    if mode == CcRawImages::Off || data.is_empty() {
        return None;
    }
    // Only re-encode Kitty raw pixel formats.
    if format != 24 && format != 32 {
        return None;
    }
    let raw = if zlib {
        crate::graphics::compress::inflate_zlib(data)?
    } else {
        data.to_vec()
    };
    let (encoded, kind) = encode_raw_for_cc(width, height, format, &raw, mode)?;
    let seq = emit_iterm2_inline(cols, rows, &encoded)?;
    Some((seq, kind))
}

/// Downscale + encode raw RGB/RGBA until ≤ [`ITERM2_INLINE_MAX_BYTES`].
fn encode_raw_for_cc(
    width: u32,
    height: u32,
    format: u8,
    raw: &[u8],
    mode: CcRawImages,
) -> Option<(Vec<u8>, CcEncodeKind)> {
    let bpp = match format {
        24 => 3usize,
        32 => 4usize,
        _ => return None,
    };
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(bpp)?;
    if raw.len() < expected || width == 0 || height == 0 {
        return None;
    }

    let mut w = width;
    let mut h = height;
    let mut pixels = raw[..expected].to_vec();

    for _ in 0..MAX_SCALES {
        let encoded = match mode {
            CcRawImages::Jpeg => encode_jpeg(&pixels, w, h, format),
            CcRawImages::Png => encode_png(&pixels, w, h, format),
            CcRawImages::Off => return None,
        };
        if let Some(buf) = encoded
            && buf.len() <= ITERM2_INLINE_MAX_BYTES
        {
            let kind = match mode {
                CcRawImages::Jpeg => CcEncodeKind::Jpeg {
                    width: w,
                    height: h,
                },
                CcRawImages::Png => CcEncodeKind::Png {
                    width: w,
                    height: h,
                },
                CcRawImages::Off => unreachable!(),
            };
            return Some((buf, kind));
        }

        // Shrink ~¾ linear (~½ area). Bail if already tiny.
        if w <= MIN_EDGE || h <= MIN_EDGE {
            break;
        }
        let nw = (w * 3 / 4).max(MIN_EDGE);
        let nh = (h * 3 / 4).max(MIN_EDGE);
        if nw == w && nh == h {
            break;
        }
        pixels = nearest_downsample(&pixels, w, h, bpp, nw, nh);
        w = nw;
        h = nh;
    }
    None
}

fn encode_jpeg(pixels: &[u8], w: u32, h: u32, format: u8) -> Option<Vec<u8>> {
    if w > u16::MAX as u32 || h > u16::MAX as u32 {
        return None;
    }
    let color = match format {
        24 => jpeg_encoder::ColorType::Rgb,
        32 => jpeg_encoder::ColorType::Rgba,
        _ => return None,
    };
    let mut out = Vec::with_capacity((w as usize * h as usize).min(512 * 1024));
    let enc = jpeg_encoder::Encoder::new(&mut out, JPEG_QUALITY);
    enc.encode(pixels, w as u16, h as u16, color).ok()?;
    Some(out)
}

fn encode_png(pixels: &[u8], w: u32, h: u32, format: u8) -> Option<Vec<u8>> {
    let color = match format {
        24 => png::ColorType::Rgb,
        32 => png::ColorType::Rgba,
        _ => return None,
    };
    let mut out = Vec::with_capacity((w as usize * h as usize).min(512 * 1024));
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(color);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc.write_header().ok()?;
        writer.write_image_data(pixels).ok()?;
    }
    Some(out)
}

/// Nearest-neighbor downsample; `bpp` is 3 (RGB) or 4 (RGBA).
fn nearest_downsample(src: &[u8], sw: u32, sh: u32, bpp: usize, dw: u32, dh: u32) -> Vec<u8> {
    let mut out = vec![0u8; dw as usize * dh as usize * bpp];
    for y in 0..dh {
        let sy = (y as u64 * sh as u64 / dh as u64) as u32;
        for x in 0..dw {
            let sx = (x as u64 * sw as u64 / dw as u64) as u32;
            let si = (sy as usize * sw as usize + sx as usize) * bpp;
            let di = (y as usize * dw as usize + x as usize) * bpp;
            out[di..di + bpp].copy_from_slice(&src[si..si + bpp]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_rgba(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            v.extend_from_slice(&rgba);
        }
        v
    }

    #[test]
    fn jpeg_small_rgba() {
        let raw = solid_rgba(32, 24, [200, 40, 40, 255]);
        let (buf, kind) =
            encode_raw_for_cc(32, 24, 32, &raw, CcRawImages::Jpeg).expect("jpeg encode");
        assert!(matches!(kind, CcEncodeKind::Jpeg { .. }));
        assert_eq!(buf[0], 0xff);
        assert_eq!(buf[1], 0xd8);
        assert!(buf.len() < ITERM2_INLINE_MAX_BYTES);
    }

    #[test]
    fn png_small_rgba() {
        let raw = solid_rgba(32, 24, [40, 200, 40, 255]);
        let (buf, kind) =
            encode_raw_for_cc(32, 24, 32, &raw, CcRawImages::Png).expect("png encode");
        assert!(matches!(kind, CcEncodeKind::Png { .. }));
        assert!(buf.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]));
        assert!(buf.len() < ITERM2_INLINE_MAX_BYTES);
    }

    #[test]
    fn off_returns_none() {
        let raw = solid_rgba(8, 8, [1, 2, 3, 4]);
        assert!(encode_raw_for_cc(8, 8, 32, &raw, CcRawImages::Off).is_none());
    }

    #[test]
    fn iterm2_seq_native_png() {
        // Minimal valid-looking PNG header + padding under size cap.
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(&[0u8; 64]);
        let (seq, kind) =
            iterm2_seq_for_cc(10, 5, 0, 0, 100, false, &png, CcRawImages::Off).expect("native");
        assert_eq!(kind, CcEncodeKind::Native);
        let s = String::from_utf8_lossy(&seq);
        assert!(s.contains("1337;File="), "{s}");
        assert!(s.contains("doNotMoveCursor=1"), "{s}");
    }

    #[test]
    fn iterm2_seq_reencodes_rgba() {
        let raw = solid_rgba(16, 12, [10, 20, 30, 255]);
        let (seq, kind) =
            iterm2_seq_for_cc(8, 6, 16, 12, 32, false, &raw, CcRawImages::Jpeg).expect("reenc");
        assert!(matches!(kind, CcEncodeKind::Jpeg { .. }));
        let s = String::from_utf8_lossy(&seq);
        assert!(s.contains("lrmux.jpg"), "{s}");
    }

    #[test]
    fn huge_flat_fits_after_downscale_or_compress() {
        // ~2K×1K RGBA (~8 MiB) solid — JPEG should compress under the cap
        // without needing many scales; PNG may need shrink.
        let w = 2048u32;
        let h = 1024u32;
        let raw = solid_rgba(w, h, [80, 80, 90, 255]);
        let (buf, _) = encode_raw_for_cc(w, h, 32, &raw, CcRawImages::Jpeg).expect("jpeg huge");
        assert!(buf.len() <= ITERM2_INLINE_MAX_BYTES, "{}", buf.len());
        let (buf, _) = encode_raw_for_cc(w, h, 32, &raw, CcRawImages::Png).expect("png huge");
        assert!(buf.len() <= ITERM2_INLINE_MAX_BYTES, "{}", buf.len());
    }
}
