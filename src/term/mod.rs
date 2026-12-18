// Terminal: termios raw mode, terminal size query, escape-sequence writer.

use std::os::fd::BorrowedFd;

use nix::sys::termios::{
    InputFlags, OutputFlags, SetArg, SpecialCharacterIndices, Termios, cfmakeraw, tcgetattr,
    tcsetattr,
};

/// Guard that restores the original terminal settings when dropped.
pub struct RawModeGuard {
    fd: std::os::fd::RawFd,
    original: Termios,
}

impl RawModeGuard {
    /// Enter raw mode on the given fd. Returns a guard that restores
    /// the original settings on drop.
    pub fn enter(fd: std::os::fd::RawFd) -> std::io::Result<Self> {
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        let original = tcgetattr(borrowed).map_err(std::io::Error::from)?;

        let mut raw = original.clone();
        cfmakeraw(&mut raw);
        tcsetattr(borrowed, SetArg::TCSANOW, &raw).map_err(std::io::Error::from)?;

        Ok(Self { fd, original })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let borrowed = unsafe { BorrowedFd::borrow_raw(self.fd) };
        let _ = tcsetattr(borrowed, SetArg::TCSANOW, &self.original);
    }
}

/// Guard for tmux control mode. Reproduces the exact termios a real
/// `tmux -CC` leaves on the PTY (verified with stty): essentially
/// cfmakeraw, but with ICRNL kept (input CR→NL) and OPOST|ONLCR kept
/// (output NL→CRNL). All control characters are NUL'd out so nothing —
/// ^C, ^T (SIGINFO), ^Y (DSUSP), ^\ — can generate signals or be
/// swallowed by the line discipline.
pub struct ControlModeGuard {
    fd: std::os::fd::RawFd,
    original: Termios,
}

impl ControlModeGuard {
    pub fn enter(fd: std::os::fd::RawFd) -> std::io::Result<Self> {
        let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
        let original = tcgetattr(borrowed).map_err(std::io::Error::from)?;

        let mut mode = original.clone();
        cfmakeraw(&mut mode);
        // Re-enable what tmux keeps: CR→NL on input, NL→CRNL on output.
        mode.input_flags |= InputFlags::ICRNL;
        mode.output_flags |= OutputFlags::OPOST | OutputFlags::ONLCR;
        // tmux clears these beyond cfmakeraw (verified on macOS).
        mode.input_flags &= !(InputFlags::IMAXBEL | InputFlags::IUTF8);
        // NUL out every control character (matches tmux: all c_cc = 0),
        // then restore VMIN=1/VTIME=0 so read() returns per byte.
        for c in mode.control_chars.iter_mut() {
            *c = 0;
        }
        mode.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
        mode.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
        tcsetattr(borrowed, SetArg::TCSANOW, &mode).map_err(std::io::Error::from)?;

        Ok(Self { fd, original })
    }
}

impl Drop for ControlModeGuard {
    fn drop(&mut self) {
        let borrowed = unsafe { BorrowedFd::borrow_raw(self.fd) };
        let _ = tcsetattr(borrowed, SetArg::TCSANOW, &self.original);
    }
}

/// Query the terminal size (rows, cols) via ioctl(TIOCGWINSZ).
pub fn get_size(fd: std::os::fd::RawFd) -> (u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    unsafe {
        if libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) < 0 {
            return (24, 80);
        }
    }
    let rows = if ws.ws_row == 0 { 24 } else { ws.ws_row };
    let cols = if ws.ws_col == 0 { 80 } else { ws.ws_col };
    (rows, cols)
}

/// Rows kept free at the bottom of the outer TTY for lrmux chrome.
///
/// On terminals ≥3 rows we reserve two:
/// - status bar on the second-to-last row
/// - last physical row left empty so macOS dead-key / IME compose
///   (Option-e → ´) does not shove the status bar up
///
/// Pane / PTY / XTWINOPS sizes use only the remaining content rows, so
/// full-screen apps (terminal-browser) do not lay out taller than the
/// DECSTBM scroll region.
pub fn reserved_bottom(term_rows: usize) -> usize {
    match term_rows {
        0 | 1 => 0,
        2 => 1,
        _ => 2,
    }
}

/// Content / DECSTBM rows available to the pane grid.
pub fn content_rows(term_rows: usize) -> usize {
    term_rows.saturating_sub(reserved_bottom(term_rows)).max(1)
}

/// [`content_rows`] for protocol / winsize `u16` paths.
pub fn content_rows_u16(term_rows: u16) -> u16 {
    content_rows(term_rows as usize) as u16
}

/// 1-based outer row for the status bar.
pub fn status_bar_row(term_rows: usize) -> usize {
    match reserved_bottom(term_rows) {
        0 => term_rows.max(1),
        1 => term_rows,
        _ => term_rows.saturating_sub(1).max(1),
    }
}

/// Write helpers for escape sequences to stdout.
pub mod escapes;

/// TIOCGWINSZ helpers (character + pixel dimensions).
pub mod winsize;

/// Parse an OSC 10/11 color reply from a real TTY.
///
/// Accepts `OSC 10 ; rgb:RRRR/GGGG/BBBB ST` (and OSC 11), plus `#RRGGBB`.
/// Returns `(code, (r, g, b))` where `code` is 10 or 11.
pub fn parse_osc_color_reply(data: &[u8]) -> Option<(u8, (u8, u8, u8))> {
    let s = std::str::from_utf8(data).ok()?;
    let start = s.find("\x1b]")?;
    let body = &s[start + 2..];
    let end = body
        .find('\x07')
        .or_else(|| body.find("\x1b\\"))
        .unwrap_or(body.len());
    let body = &body[..end];
    let (code_str, rest) = body.split_once(';')?;
    let code: u8 = code_str.parse().ok()?;
    if code != 10 && code != 11 {
        return None;
    }
    let rgb = parse_color_spec(rest.trim())?;
    Some((code, rgb))
}

fn parse_color_spec(spec: &str) -> Option<(u8, u8, u8)> {
    if let Some(hex) = spec.strip_prefix('#') {
        if hex.len() == 6 {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some((r, g, b));
        }
        return None;
    }
    let rest = spec.strip_prefix("rgb:")?;
    let mut parts = rest.split('/');
    let r = parse_osc_channel(parts.next()?)?;
    let g = parse_osc_channel(parts.next()?)?;
    let b = parse_osc_channel(parts.next()?)?;
    Some((r, g, b))
}

/// xterm-style OSC color reply: 16-bit channels (8-bit value replicated),
/// terminated the same way the child's query was.
pub fn format_osc_color_reply(code: u8, (r, g, b): (u8, u8, u8), bell: bool) -> String {
    format!(
        "\x1b]{code};rgb:{:04x}/{:04x}/{:04x}{}",
        r as u16 * 257,
        g as u16 * 257,
        b as u16 * 257,
        if bell { "\x07" } else { "\x1b\\" },
    )
}

/// xterm sends 1–4 hex digits per channel; take the high 8 bits of the 16-bit value.
fn parse_osc_channel(s: &str) -> Option<u8> {
    if s.is_empty() || s.len() > 4 {
        return None;
    }
    let v = u16::from_str_radix(s, 16).ok()?;
    let shifted = match s.len() {
        1 => v << 12,
        2 => v << 8,
        3 => v << 4,
        _ => v,
    };
    Some((shifted >> 8) as u8)
}

#[cfg(test)]
mod osc_tests {
    use super::*;

    #[test]
    fn parse_rgb_bell() {
        let d = b"\x1b]11;rgb:1e1e/1e1e/2e2e\x07";
        assert_eq!(parse_osc_color_reply(d), Some((11, (0x1e, 0x1e, 0x2e))));
    }

    #[test]
    fn parse_hash_st() {
        let d = b"\x1b]10;#cccccc\x1b\\";
        assert_eq!(parse_osc_color_reply(d), Some((10, (0xcc, 0xcc, 0xcc))));
    }
}

#[cfg(test)]
mod chrome_tests {
    use super::*;

    #[test]
    fn reserves_status_and_ime_margin() {
        assert_eq!(reserved_bottom(40), 2);
        assert_eq!(content_rows(40), 38);
        assert_eq!(status_bar_row(40), 39);
        assert_eq!(content_rows_u16(40), 38);
    }

    #[test]
    fn tiny_terminals_keep_one_status_row() {
        assert_eq!(reserved_bottom(2), 1);
        assert_eq!(content_rows(2), 1);
        assert_eq!(status_bar_row(2), 2);
        assert_eq!(reserved_bottom(1), 0);
        assert_eq!(content_rows(1), 1);
    }
}
