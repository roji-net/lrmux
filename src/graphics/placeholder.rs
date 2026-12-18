//! Kitty Unicode placeholders: U+10EEEE + row/col diacritics, id in fg RGB.

use crate::grid::{Attr, Cell, Color, Grid};

/// Placeholder character from the Kitty graphics protocol.
pub const PLACEHOLDER: char = '\u{10EEEE}';

/// Diacritics that encode row/column indices (Kitty rowcolumn-diacritics.txt).
/// Truncated to the first 64 entries — enough for typical pane sizes; TB
/// clamps to the full 297-length table. We use the same first entries so
/// indices match for small grids.
pub const ROW_COLUMN_DIACRITICS: &[char] = &[
    '\u{0305}',
    '\u{030D}',
    '\u{030E}',
    '\u{0310}',
    '\u{0312}',
    '\u{033D}',
    '\u{033E}',
    '\u{033F}',
    '\u{0346}',
    '\u{034A}',
    '\u{034B}',
    '\u{034C}',
    '\u{0350}',
    '\u{0351}',
    '\u{0352}',
    '\u{0357}',
    '\u{035B}',
    '\u{0363}',
    '\u{0364}',
    '\u{0365}',
    '\u{0366}',
    '\u{0367}',
    '\u{0368}',
    '\u{0369}',
    '\u{036A}',
    '\u{036B}',
    '\u{036C}',
    '\u{036D}',
    '\u{036E}',
    '\u{036F}',
    '\u{0483}',
    '\u{0484}',
    '\u{0485}',
    '\u{0486}',
    '\u{0487}',
    '\u{0592}',
    '\u{0593}',
    '\u{0594}',
    '\u{0595}',
    '\u{0597}',
    '\u{0598}',
    '\u{0599}',
    '\u{059C}',
    '\u{059D}',
    '\u{059E}',
    '\u{059F}',
    '\u{05A0}',
    '\u{05A1}',
    '\u{05A8}',
    '\u{05A9}',
    '\u{05AB}',
    '\u{05AC}',
    '\u{05AF}',
    '\u{05C4}',
    '\u{0610}',
    '\u{0611}',
    '\u{0612}',
    '\u{0613}',
    '\u{0614}',
    '\u{0615}',
    '\u{0616}',
    '\u{0617}',
    '\u{0657}',
    '\u{0658}',
    '\u{0659}',
    '\u{065A}',
    '\u{065B}',
    '\u{065D}',
    '\u{065E}',
    '\u{06D6}',
    '\u{06D7}',
    '\u{06D8}',
    '\u{06D9}',
    '\u{06DA}',
    '\u{06DB}',
    '\u{06DC}',
    '\u{06DF}',
    '\u{06E0}',
    '\u{06E1}',
    '\u{06E2}',
    '\u{06E4}',
    '\u{06E7}',
    '\u{06E8}',
    '\u{06EB}',
    '\u{06EC}',
    '\u{0730}',
    '\u{0732}',
    '\u{0733}',
    '\u{0735}',
    '\u{0736}',
    '\u{073A}',
    '\u{073D}',
    '\u{073F}',
    '\u{0740}',
    '\u{0741}',
    '\u{0743}',
    '\u{0745}',
    '\u{0747}',
    '\u{0749}',
    '\u{074A}',
    '\u{07EB}',
    '\u{07EC}',
    '\u{07ED}',
    '\u{07EE}',
    '\u{07EF}',
    '\u{07F0}',
    '\u{07F1}',
    '\u{07F3}',
    '\u{0816}',
    '\u{0817}',
    '\u{0818}',
    '\u{0819}',
    '\u{081B}',
    '\u{081C}',
    '\u{081D}',
    '\u{081E}',
    '\u{081F}',
    '\u{0820}',
    '\u{0821}',
    '\u{0822}',
    '\u{0823}',
    '\u{0825}',
    '\u{0826}',
    '\u{0827}',
    '\u{0829}',
    '\u{082A}',
    '\u{082B}',
    '\u{082C}',
    '\u{082D}',
    '\u{0951}',
    '\u{0953}',
    '\u{0954}',
    '\u{0F82}',
    '\u{0F83}',
    '\u{0F86}',
    '\u{0F87}',
    '\u{135D}',
    '\u{135E}',
    '\u{135F}',
    '\u{17DD}',
    '\u{193A}',
    '\u{1A17}',
    '\u{1A75}',
    '\u{1A76}',
    '\u{1A77}',
    '\u{1A78}',
    '\u{1A79}',
    '\u{1A7A}',
    '\u{1A7B}',
    '\u{1A7C}',
    '\u{1B6B}',
    '\u{1B6D}',
    '\u{1B6E}',
    '\u{1B6F}',
    '\u{1B70}',
    '\u{1B71}',
    '\u{1B72}',
    '\u{1B73}',
    '\u{1CD0}',
    '\u{1CD1}',
    '\u{1CD2}',
    '\u{1CDA}',
    '\u{1CDB}',
    '\u{1CE0}',
    '\u{1DC0}',
    '\u{1DC1}',
    '\u{1DC3}',
    '\u{1DC4}',
    '\u{1DC5}',
    '\u{1DC6}',
    '\u{1DC7}',
    '\u{1DC8}',
    '\u{1DC9}',
    '\u{1DCB}',
    '\u{1DCC}',
    '\u{1DD1}',
    '\u{1DD2}',
    '\u{1DD3}',
    '\u{1DD4}',
    '\u{1DD5}',
    '\u{1DD6}',
    '\u{1DD7}',
    '\u{1DD8}',
    '\u{1DD9}',
    '\u{1DDA}',
    '\u{1DDB}',
    '\u{1DDC}',
    '\u{1DDD}',
    '\u{1DDE}',
    '\u{1DDF}',
    '\u{1DE0}',
    '\u{1DE1}',
    '\u{1DE2}',
    '\u{1DE3}',
    '\u{1DE4}',
    '\u{1DE5}',
    '\u{1DE6}',
    '\u{1DFE}',
    '\u{20D0}',
    '\u{20D1}',
    '\u{20D4}',
    '\u{20D5}',
    '\u{20D6}',
    '\u{20D7}',
    '\u{20DB}',
    '\u{20DC}',
    '\u{20E1}',
    '\u{20E7}',
    '\u{20E9}',
    '\u{20F0}',
    '\u{2CEF}',
    '\u{2CF0}',
    '\u{2CF1}',
    '\u{2DE0}',
    '\u{2DE1}',
    '\u{2DE2}',
    '\u{2DE3}',
    '\u{2DE4}',
    '\u{2DE5}',
    '\u{2DE6}',
    '\u{2DE7}',
    '\u{2DE8}',
    '\u{2DE9}',
    '\u{2DEA}',
    '\u{2DEB}',
    '\u{2DEC}',
    '\u{2DED}',
    '\u{2DEE}',
    '\u{2DEF}',
    '\u{2DF0}',
    '\u{2DF1}',
    '\u{2DF2}',
    '\u{2DF3}',
    '\u{2DF4}',
    '\u{2DF5}',
    '\u{2DF6}',
    '\u{2DF7}',
    '\u{2DF8}',
    '\u{2DF9}',
    '\u{2DFA}',
    '\u{2DFB}',
    '\u{2DFC}',
    '\u{2DFD}',
    '\u{2DFE}',
    '\u{2DFF}',
    '\u{A66F}',
    '\u{A67C}',
    '\u{A67D}',
    '\u{A6F0}',
    '\u{A6F1}',
    '\u{A8E0}',
    '\u{A8E1}',
    '\u{A8E2}',
    '\u{A8E3}',
    '\u{A8E4}',
    '\u{A8E5}',
    '\u{A8E6}',
    '\u{A8E7}',
    '\u{A8E8}',
    '\u{A8E9}',
    '\u{A8EA}',
    '\u{A8EB}',
    '\u{A8EC}',
    '\u{A8ED}',
    '\u{A8EE}',
    '\u{A8EF}',
    '\u{A8F0}',
    '\u{A8F1}',
    '\u{AAB0}',
    '\u{AAB2}',
    '\u{AAB3}',
    '\u{AAB7}',
    '\u{AAB8}',
    '\u{AABE}',
    '\u{AABF}',
    '\u{AAC1}',
    '\u{FE20}',
    '\u{FE21}',
    '\u{FE22}',
    '\u{FE23}',
    '\u{FE24}',
    '\u{FE25}',
    '\u{FE26}',
    '\u{10A0F}',
    '\u{10A38}',
    '\u{1D185}',
    '\u{1D186}',
    '\u{1D187}',
    '\u{1D188}',
    '\u{1D189}',
    '\u{1D1AA}',
    '\u{1D1AB}',
    '\u{1D1AC}',
    '\u{1D1AD}',
    '\u{1D242}',
    '\u{1D243}',
    '\u{1D244}',
];

/// Write a cols×rows placeholder block at the current cursor.
///
/// Cursor-placement Kitty commands (e.g. `kitten icat` without
/// `--unicode-placeholder`) are normalized to unicode placeholders. If the
/// cursor sits near the bottom of the pane, a naïve write would clip to a
/// single row — the classic "one cyan line" symptom (placeholder fg RGB,
/// no room for the rest of the image). Scroll the region up until the
/// block fits, then advance the cursor to the line below the image so the
/// Where placeholders landed and how much the grid scrolled to make room.
/// `-CC` uses `scrolls_before` + `start_col` (CSI S + CHA) so iTerm keeps
/// vertical stream order; absolute CUP caused bottom-of-screen overlaps.
#[derive(Clone, Copy, Debug)]
pub struct PlaceholderPlacement {
    pub image_id: u32,
    pub start_row: usize,
    pub start_col: usize,
    pub cols: usize,
    pub rows: usize,
    /// `scroll_up` calls before painting (must be mirrored to -CC TTY).
    pub scrolls_before: u32,
}

/// next prompt does not overwrite it.
pub fn write_placeholders(
    grid: &mut Grid,
    image_id: u32,
    cols: u32,
    rows: u32,
) -> PlaceholderPlacement {
    let max = ROW_COLUMN_DIACRITICS.len() as u32;
    let cols = cols.min(max).max(1) as usize;
    let mut rows = rows.min(max).max(1) as usize;
    // Fit within the scroll region height — never ask for more rows than
    // the pane can show at once.
    let region = grid.scroll_bottom.saturating_sub(grid.scroll_top).max(1);
    rows = rows.min(region);
    let mut scrolls_before = 0u32;

    // If the block won't fit on this line, wrap to the next row.
    if grid.cursor_col + cols > grid.cols() {
        if grid.cursor_row + 1 >= grid.scroll_bottom {
            grid.scroll_up(1);
            scrolls_before += 1;
            grid.cursor_row = grid.scroll_bottom.saturating_sub(1);
        } else {
            grid.cursor_row += 1;
        }
        grid.cursor_col = 0;
    }

    // Make room below the cursor by scrolling content up and walking the
    // start row upward until `rows` lines fit before scroll_bottom.
    while grid.cursor_row + rows > grid.scroll_bottom {
        if grid.cursor_row <= grid.scroll_top {
            rows = grid.scroll_bottom.saturating_sub(grid.cursor_row).max(1);
            break;
        }
        grid.scroll_up(1);
        scrolls_before += 1;
        grid.cursor_row -= 1;
    }

    let start_row = grid.cursor_row;
    // kitten icat defaults to align=center by printing spaces then the APC.
    // When the APC completes in an earlier PTY read than those spaces, the
    // cursor is still at col 0 and we'd paint left-aligned. If we're still
    // at col 0 and the image is narrower than the pane, center it — that
    // matches icat's default and the observed c46 vs c0 race on a 150-col
    // grid with a 57-col image.
    let start_col = if grid.cursor_col == 0 && cols < grid.cols() {
        (grid.cols() - cols) / 2
    } else {
        grid.cursor_col
    };
    let (r8, g8, b8) = (
        ((image_id >> 16) & 0xff) as u8,
        ((image_id >> 8) & 0xff) as u8,
        (image_id & 0xff) as u8,
    );
    let fg = Color::Rgb(r8, g8, b8);
    for (row, row_mark) in ROW_COLUMN_DIACRITICS.iter().enumerate().take(rows) {
        let gr = start_row + row;
        if gr >= grid.scroll_bottom {
            break;
        }
        for (col, col_mark) in ROW_COLUMN_DIACRITICS.iter().enumerate().take(cols) {
            let gc = start_col + col;
            if gc >= grid.cols() {
                break;
            }
            let mut cell = Cell {
                ch: PLACEHOLDER,
                fg,
                bg: Color::Default,
                attrs: Attr::default(),
                marks: ['\0', '\0'],
                mark_len: 0,
            };
            let _ = cell.push_mark(*row_mark);
            let _ = cell.push_mark(*col_mark);
            if let Some(dst) = grid.cell_mut(gr, gc) {
                *dst = cell;
            }
        }
    }

    // Leave the cursor on the line after the image (kitty cursor-placement
    // default without C=1). If the image only fills to the bottom but did
    // not start at the top, scroll once so a shell prompt can land under it
    // (icat at the bottom of a pane). Full-bleed placements (TB, etc.) must
    // NOT trailing-scroll: that pushes the just-painted top row into
    // scrollback, the client emits CSI S, and the title/toolbar vanish into
    // a scroll fight.
    let after = start_row + rows;
    let full_bleed = start_row <= grid.scroll_top && after >= grid.scroll_bottom;
    if after >= grid.scroll_bottom {
        if !full_bleed {
            grid.scroll_up(1);
            // iTerm OSC 1337 already advances by image height — do not mirror
            // this trailing scroll on -CC (would leave a blank gap). Only the
            // pre-placement `scrolls_before` count is mirrored there.
        }
        grid.move_cursor(grid.scroll_bottom.saturating_sub(1), 0);
    } else {
        grid.move_cursor(after, 0);
    }

    PlaceholderPlacement {
        image_id,
        start_row,
        start_col,
        cols,
        rows,
        scrolls_before,
    }
}

/// Build the APC sequences a client should emit to place `image_id` as a
/// virtual placement covering `cols`×`rows`.
///
/// `format` is Kitty's `f=` (32=RGBA, 24=RGB, 100=PNG, …) — must match `data`
/// (`kitten icat --transfer-mode=stream` sends PNG as f=100).
#[allow(clippy::too_many_arguments)]
pub fn emit_transmit_and_place(
    image_id: u32,
    width: u32,
    height: u32,
    format: u8,
    zlib: bool,
    data: &[u8],
    cols: u32,
    rows: u32,
) -> Vec<u8> {
    kitty_chunks(
        image_id,
        width,
        height,
        format,
        zlib,
        data,
        Some((cols, rows)),
    )
}

/// Replace pixels for an already-placed image (`a=t` only, inline).
///
/// Kitty keeps existing unicode placements when the same `i=` is
/// retransmitted — re-sending `a=p` after every TB frame made Ghostty
/// briefly detach the image (black flash for a few ms).
///
/// No `t=f` / disk: user policy is zero FS writes for graphics (SSD wear).
/// Local attaches prefer [`emit_transmit_only_via_shm`] instead.
#[allow(clippy::too_many_arguments)]
pub fn emit_transmit_only(
    image_id: u32,
    width: u32,
    height: u32,
    format: u8,
    zlib: bool,
    data: &[u8],
) -> Vec<u8> {
    kitty_chunks(image_id, width, height, format, zlib, data, None)
}

/// Local attach: put pixels in POSIX shm and send a tiny `t=s` APC.
/// Terminal (iTerm2/Kitty/Ghostty) reads then unlinks — RAM only, no SSD.
#[allow(clippy::too_many_arguments)]
pub fn emit_transmit_and_place_via_shm(
    image_id: u32,
    width: u32,
    height: u32,
    format: u8,
    zlib: bool,
    data: &[u8],
    cols: u32,
    rows: u32,
) -> std::io::Result<Vec<u8>> {
    emit_transmit_via_shm(
        image_id,
        width,
        height,
        format,
        zlib,
        data,
        Some((cols, rows)),
    )
}

/// Like [`emit_transmit_and_place_via_shm`] but `a=t` only (no `a=p`).
#[allow(clippy::too_many_arguments)]
pub fn emit_transmit_only_via_shm(
    image_id: u32,
    width: u32,
    height: u32,
    format: u8,
    zlib: bool,
    data: &[u8],
) -> std::io::Result<Vec<u8>> {
    emit_transmit_via_shm(image_id, width, height, format, zlib, data, None)
}

/// Re-bind unicode placeholders without re-uploading pixels (`a=p,U=1`).
pub fn emit_place_only(image_id: u32, cols: u32, rows: u32) -> Vec<u8> {
    format!("\x1b_Ga=p,U=1,i={image_id},c={cols},r={rows},q=2;\x1b\\").into_bytes()
}

/// Remove leftover `/tmp/lrmux-<uid>/gfx` from older builds that used `t=f`.
pub fn purge_legacy_gfx_cache() {
    let uid = unsafe { libc::getuid() };
    let dir = std::path::PathBuf::from(format!("/tmp/lrmux-{uid}/gfx"));
    let _ = std::fs::remove_dir_all(dir);
}

/// Keep one `%output` under the control-client suppress threshold (~2 MiB).
pub const ITERM2_INLINE_MAX_BYTES: usize = 1500 * 1024;

/// iTerm2 inline-image OSC for control-mode `%output`.
///
/// iTerm's `-CC` pane emulator does not paint Kitty graphics APCs reliably;
/// OSC 1337 is what iTerm paints. Only PNG/JPEG payloads; raw RGB/RGBA (TB)
/// returns `None` — use [`crate::graphics::cc_encode::iterm2_seq_for_cc`].
pub fn emit_iterm2_inline(cols: u32, rows: u32, data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 8 {
        return None;
    }
    let is_png = data.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    let is_jpeg = data[0] == 0xff && data[1] == 0xd8;
    if !is_png && !is_jpeg {
        return None;
    }
    if data.len() > ITERM2_INLINE_MAX_BYTES {
        return None;
    }
    let b64 = base64_encode(data);
    let name = if is_png { "lrmux.png" } else { "lrmux.jpg" };
    let cols = cols.max(1);
    let rows = rows.max(1);
    // doNotMoveCursor=1: we CUP to the placeholder origin first; without this
    // iTerm advances by the image height and the next paint / reinject stacks
    // below (or on top of) the previous inline image.
    Some(
        format!(
            "\x1b]1337;File=name={name};size={size};width={cols};height={rows};inline=1;doNotMoveCursor=1;preserveAspectRatio=1:{b64}\x07",
            size = data.len(),
        )
        .into_bytes(),
    )
}

/// Write `data` into a new POSIX shm object; return its name (not unlinked —
/// the outer terminal unlinks after reading, per Kitty graphics protocol).
fn write_posix_shm(data: &[u8]) -> std::io::Result<String> {
    use std::sync::atomic::{AtomicU32, Ordering};
    // macOS PSHMNAMLEN is 31 (incl. leading `/`); keep well under that.
    static SEQ: AtomicU32 = AtomicU32::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() & 0xffff;
    let name = format!("/lm{pid:x}{seq:x}");
    debug_assert!(name.len() < 31, "shm name too long: {name}");
    let c_name = std::ffi::CString::new(name.as_str())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "shm name"))?;
    let fd = unsafe {
        libc::shm_open(
            c_name.as_ptr(),
            libc::O_CREAT | libc::O_RDWR | libc::O_EXCL,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let len = data.len();
    if unsafe { libc::ftruncate(fd, len as libc::off_t) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(fd);
            let _ = libc::shm_unlink(c_name.as_ptr());
        }
        return Err(err);
    }
    if len == 0 {
        unsafe {
            libc::close(fd);
        }
        return Ok(name);
    }
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(fd);
            let _ = libc::shm_unlink(c_name.as_ptr());
        }
        return Err(err);
    }
    unsafe {
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, len);
        libc::munmap(ptr, len);
        libc::close(fd);
    }
    Ok(name)
}

#[allow(clippy::too_many_arguments)]
fn emit_transmit_via_shm(
    image_id: u32,
    width: u32,
    height: u32,
    format: u8,
    zlib: bool,
    data: &[u8],
    place: Option<(u32, u32)>,
) -> std::io::Result<Vec<u8>> {
    // Client already inflates mux-wire zlib; o=z here would mean the shm
    // bytes are compressed. We only shm raw/PNG payloads.
    if zlib {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "shm emit expects inflated pixels",
        ));
    }
    let name = write_posix_shm(data)?;
    let name_b64 = base64_encode(name.as_bytes());
    let mut out = format!(
        "\x1b_Ga=t,f={format},s={width},v={height},t=s,i={image_id},S={},q=2;{name_b64}\x1b\\",
        data.len(),
    )
    .into_bytes();
    if let Some((c, r)) = place {
        out.extend_from_slice(
            format!("\x1b_Ga=p,U=1,i={image_id},c={c},r={r},q=2;\x1b\\").as_bytes(),
        );
    }
    Ok(out)
}

/// Transmit-only (`a=t`) then virtual place (`a=p,U=1`).
fn kitty_chunks(
    image_id: u32,
    width: u32,
    height: u32,
    format: u8,
    zlib: bool,
    data: &[u8],
    place: Option<(u32, u32)>,
) -> Vec<u8> {
    let b64 = base64_encode(data);
    let chunk_size = 4096;
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(chunk_size).collect();
    let mut out = Vec::new();
    if chunks.is_empty() {
        return out;
    }
    let o = if zlib { ",o=z" } else { "" };
    for (i, chunk) in chunks.iter().enumerate() {
        let more = if i + 1 < chunks.len() { 1 } else { 0 };
        if i == 0 {
            // Transmit only — placement follows separately when `place` is set.
            // Preserve the source `f=` (PNG/RGB/RGBA); hardcoding 32 blanked
            // kitten stream output.
            let head = format!(
                "\x1b_Ga=t,f={format}{o},s={width},v={height},t=d,i={image_id},q=2,m={more};"
            );
            out.extend_from_slice(head.as_bytes());
        } else {
            out.extend_from_slice(format!("\x1b_Gm={more};").as_bytes());
        }
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\x1b\\");
    }
    if let Some((c, r)) = place {
        let place = format!("\x1b_Ga=p,U=1,i={image_id},c={c},r={r},q=2;\x1b\\");
        out.extend_from_slice(place.as_bytes());
    }
    out
}

pub fn emit_delete(image_id: u32) -> Vec<u8> {
    format!("\x1b_Ga=d,d=I,i={image_id},q=2\x1b\\").into_bytes()
}

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= data.len() {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | data[i + 2] as u32;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(T[((n >> 6) & 63) as usize] as char);
        out.push(T[(n & 63) as usize] as char);
        i += 3;
    }
    match data.len() - i {
        1 => {
            let n = (data[i] as u32) << 16;
            out.push(T[((n >> 18) & 63) as usize] as char);
            out.push(T[((n >> 12) & 63) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8);
            out.push(T[((n >> 18) & 63) as usize] as char);
            out.push(T[((n >> 12) & 63) as usize] as char);
            out.push(T[((n >> 6) & 63) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_writes_id_in_fg() {
        let mut grid = Grid::new(10, 20, 100);
        // Non-zero cursor col skips the col-0 auto-center heuristic.
        grid.move_cursor(0, 1);
        write_placeholders(&mut grid, 0x0a0b0c, 3, 2);
        let c = grid.cell(0, 1).unwrap();
        assert_eq!(c.ch, PLACEHOLDER);
        assert_eq!(c.fg, Color::Rgb(10, 11, 12));
        assert_eq!(c.mark_len, 2);
        assert_eq!(c.marks[0], ROW_COLUMN_DIACRITICS[0]);
        assert_eq!(c.marks[1], ROW_COLUMN_DIACRITICS[0]);
        let c2 = grid.cell(0, 2).unwrap();
        assert_eq!(c2.marks[1], ROW_COLUMN_DIACRITICS[1]);
        // Cursor advances below the block.
        assert_eq!(grid.cursor_row, 2);
        assert_eq!(grid.cursor_col, 0);
    }

    #[test]
    fn placeholder_centers_when_cursor_at_col_zero() {
        // Race: APC completes before icat's centering spaces → cursor still
        // at col 0. Auto-center to match icat's default align=center.
        let mut grid = Grid::new(10, 20, 100);
        let place = write_placeholders(&mut grid, 1, 6, 2);
        let start = (20 - 6) / 2; // 7
        assert_eq!(place.start_col, start);
        assert_eq!(place.scrolls_before, 0);
        assert!(
            grid.cell(0, start).is_some_and(|c| c.ch == PLACEHOLDER),
            "expected placeholder at centered col {start}"
        );
        assert!(
            grid.cell(0, 0).is_none_or(|c| c.ch != PLACEHOLDER),
            "col 0 must stay empty when auto-centering"
        );
    }

    #[test]
    fn placeholder_at_bottom_reports_scrolls_before() {
        let mut grid = Grid::new(10, 20, 100);
        grid.move_cursor(9, 0); // last row — 5-row image needs room
        let place = write_placeholders(&mut grid, 2, 4, 5);
        assert!(
            place.scrolls_before > 0,
            "expected scrolls_before>0 at bottom, got {}",
            place.scrolls_before
        );
        assert_eq!(place.start_col, (20 - 4) / 2);
    }

    #[test]
    fn placeholder_scrolls_when_cursor_at_bottom() {
        // kitten icat at a bottom prompt used to clip to one cyan row.
        let mut grid = Grid::new(10, 20, 100);
        grid.move_cursor(9, 0); // last row
        write_placeholders(&mut grid, 0x00bcd4, 4, 5);
        let start_col = (20 - 4) / 2; // auto-center from col 0
        let mut ph_rows = 0;
        for r in 0..10 {
            if grid.cell(r, start_col).is_some_and(|c| c.ch == PLACEHOLDER) {
                ph_rows += 1;
            }
        }
        assert_eq!(ph_rows, 5, "expected full 5-row block after scroll");
        assert!(
            grid.cursor_row >= 9,
            "cursor should sit on/after last image row"
        );
    }

    #[test]
    fn full_bleed_placeholder_does_not_trailing_scroll() {
        // terminal-browser paints a pane-sized frame at (0,0). A trailing
        // scroll would shove the top chrome into scrollback (CSI S thrash).
        let mut grid = Grid::new(10, 20, 100);
        // Put a marker on row 0 so we can detect an unwanted scroll.
        if let Some(c) = grid.cell_mut(0, 0) {
            c.ch = 'T';
        }
        grid.move_cursor(0, 0);
        let place = write_placeholders(&mut grid, 0xabcdef, 20, 10);
        assert_eq!(place.start_row, 0);
        assert_eq!(place.rows, 10);
        assert_eq!(place.scrolls_before, 0);
        assert!(
            grid.cell(0, 0).is_some_and(|c| c.ch == PLACEHOLDER),
            "top row must keep the full-bleed placeholders, not scroll away"
        );
        assert_eq!(grid.cursor_row, 9);
    }

    #[test]
    fn base64_roundtrip_len() {
        let s = base64_encode(&[0xff, 0x00, 0x00, 0xff]);
        assert_eq!(s.len() % 4, 0);
        assert!(!s.is_empty());
    }

    #[test]
    fn iterm2_inline_accepts_png_rejects_rgba() {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(&[0u8; 32]);
        let seq = emit_iterm2_inline(10, 5, &png).expect("png");
        let s = String::from_utf8_lossy(&seq);
        assert!(s.contains("1337;File="), "{s}");
        assert!(s.contains("inline=1"), "{s}");
        assert!(s.contains("doNotMoveCursor=1"), "{s}");
        assert!(s.contains("width=10"), "{s}");
        // We CUP onto the placeholder; doNotMoveCursor avoids stacking.
        assert!(!s.contains("\x1b[5E"), "{s}");
        // Raw RGBA (TB) has no PNG/JPEG magic.
        assert!(emit_iterm2_inline(10, 5, &[0u8; 64]).is_none());
    }

    #[test]
    fn emit_preserves_png_format() {
        // kitten stream mode uses f=100; hardcoding f=32 blanked the image.
        let seq = emit_transmit_and_place(3, 10, 20, 100, false, &[1, 2, 3, 4], 2, 2);
        let s = String::from_utf8_lossy(&seq);
        assert!(s.contains("a=t,f=100"), "{s}");
        assert!(!s.contains("f=32"), "{s}");
        assert!(s.contains("a=p,U=1,i=3,c=2,r=2"), "{s}");
    }

    #[test]
    fn emit_transmit_only_skips_place() {
        let data = [1u8, 2, 3, 4];
        let seq = emit_transmit_only(7, 2, 2, 32, false, &data);
        let s = String::from_utf8_lossy(&seq);
        assert!(s.contains("a=t,"), "{s}");
        assert!(s.contains("t=d"), "{s}");
        assert!(!s.contains("t=f"), "{s}");
        assert!(s.contains("i=7"), "{s}");
        assert!(!s.contains("a=p"), "{s}");
        let place = emit_place_only(7, 3, 2);
        let p = String::from_utf8_lossy(&place);
        assert!(p.contains("a=p,U=1,i=7,c=3,r=2"), "{p}");
    }

    #[test]
    fn emit_inline_has_no_file_transfer() {
        let data = vec![1u8, 2, 3, 4, 5, 6, 7, 8];
        let seq = emit_transmit_and_place(9, 2, 1, 32, false, &data, 2, 1);
        let s = String::from_utf8_lossy(&seq);
        assert!(s.contains("t=d"), "{s}");
        assert!(!s.contains("t=f"), "{s}");
        assert!(s.contains("a=p,U=1,i=9,c=2,r=1"), "{s}");
        // Inline base64 is larger than a path APC — that's intentional (no FS).
        assert!(seq.len() > 32, "expected inline payload, got {}", seq.len());
    }

    #[test]
    fn emit_via_shm_is_tiny_apc() {
        let data = vec![0x11u8, 0x22, 0x33, 0x44];
        let seq = match emit_transmit_and_place_via_shm(3, 1, 1, 32, false, &data, 2, 1) {
            Ok(s) => s,
            Err(e) => {
                // Sandbox / restricted Darwin may refuse shm_open.
                eprintln!("skip emit_via_shm_is_tiny_apc: {e}");
                return;
            }
        };
        let s = String::from_utf8_lossy(&seq);
        assert!(s.contains("t=s"), "{s}");
        assert!(!s.contains("t=d"), "{s}");
        assert!(!s.contains("t=f"), "{s}");
        assert!(s.contains("i=3"), "{s}");
        assert!(s.contains("a=p,U=1,i=3,c=2,r=1"), "{s}");
        assert!(seq.len() < 256, "expected short shm APC, got {}", seq.len());
        // Leave the tiny shm object; production terminals unlink after read.
        let _ = seq;
    }
}
