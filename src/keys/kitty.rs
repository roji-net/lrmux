//! Kitty keyboard protocol (progressive enhancement) on the wire.
//!
//! Cursor agent (and other TUIs) enable disambiguate mode with `CSI > 1 u`
//! and then expect modified keys that have no legacy byte — Ctrl-., Ctrl-],
//! Ctrl-;, Ctrl-Shift-letter, … — as `CSI <codepoint> ; <mods> u`.
//! Legacy C0 bytes only cover Ctrl-A..Z plus a few punctuation aliases, and
//! those aliases collide (Ctrl-. is not a distinct byte at all).

/// Disambiguate escape codes (bit 0). Ctrl/Alt/Esc become `CSI u`.
pub const DISAMBIGUATE: u16 = 1;
/// Report all keys as escape codes (bit 3). Implies disambiguate.
pub const REPORT_ALL: u16 = 8;

/// True when the pane asked the terminal to report Ctrl-chords as `CSI u`
/// instead of C0 bytes.
pub fn reports_modified_as_csi(flags: u16) -> bool {
    flags & (DISAMBIGUATE | REPORT_ALL) != 0
}

/// `CSI <codepoint> ; <modifier> u`. `modifier` is the xterm/kitty value
/// (1 = none, 5 = ctrl, …), not the raw bitfield.
pub fn encode_csi_u(codepoint: u32, modifier: u8) -> Vec<u8> {
    format!("\x1b[{codepoint};{modifier}u").into_bytes()
}

/// One decoded `CSI … u` key. `mods` is the bitfield (modifier parameter
/// minus 1): shift=1, alt=2, ctrl=4, super=8.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub code: u32,
    pub mods: u16,
    /// 1 = press, 2 = repeat, 3 = release.
    pub event: u8,
}

impl Key {
    pub fn ctrl(self) -> bool {
        self.mods & 4 != 0
    }
    pub fn shift(self) -> bool {
        self.mods & 1 != 0
    }
    pub fn alt(self) -> bool {
        self.mods & 2 != 0
    }
    pub fn super_key(self) -> bool {
        self.mods & 8 != 0
    }
}

/// Parse a complete `ESC [ … u` key. Private-marker forms (`CSI ? … u`,
/// the flags query reply) are not keys.
pub fn parse_csi_u(buf: &[u8]) -> Option<Key> {
    if buf.len() < 4 || buf[0] != 0x1b || buf[1] != b'[' || *buf.last()? != b'u' {
        return None;
    }
    let params = std::str::from_utf8(&buf[2..buf.len() - 1]).ok()?;
    if params.is_empty() || params.starts_with(['?', '>', '<', '=']) {
        return None;
    }
    if !params
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b';' || b == b':')
    {
        return None;
    }
    let mut parts = params.split(';');
    let code: u32 = parts.next()?.split(':').next()?.parse().ok()?;
    let (modifier, event) = match parts.next() {
        None => (1u16, 1u8),
        Some(field) => {
            let mut sub = field.split(':');
            let modifier: u16 = sub.next()?.parse().ok()?;
            let event: u8 = match sub.next() {
                Some(s) => s.parse().ok()?,
                None => 1,
            };
            (modifier, event)
        }
    };
    if modifier == 0 {
        return None;
    }
    Some(Key {
        code,
        mods: modifier - 1,
        event,
    })
}

/// Ctrl-A press/repeat — lrmux's prefix. Caps/num lock bits are ignored
/// so the prefix still works with caps lock on. Releases are not a prefix.
pub fn is_prefix(key: Key) -> bool {
    key.event != 3
        && key.code == u32::from(b'a')
        && key.ctrl()
        && !key.shift()
        && !key.alt()
        && !key.super_key()
}

/// Map a kitty key onto the single byte the prefix-command matcher
/// already understands (Ctrl-D → 0x04, plain `c` → `c`, …).
pub fn command_byte(key: Key) -> Option<u8> {
    if key.event == 3 || key.code > 127 {
        return None;
    }
    let b = key.code as u8;
    if key.ctrl() && !key.alt() && !key.super_key() && !key.shift() {
        return match b {
            b' ' => Some(0x00),
            b'a'..=b'z' => Some(b - b'a' + 1),
            b'A'..=b'Z' => Some(b - b'A' + 1),
            _ => None,
        };
    }
    if !key.ctrl() && !key.alt() && !key.super_key() {
        if key.shift() && b.is_ascii_lowercase() {
            return Some(b.to_ascii_uppercase());
        }
        if (0x20..=0x7e).contains(&b) || b == b'\t' {
            return Some(b);
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscSeq {
    /// Need more bytes.
    Partial,
    /// `buf` is one complete ESC sequence.
    Done,
    /// Not a CSI/SS3 sequence (bare ESC, or ESC + a plain key).
    Invalid,
}

/// Classify a buffer that starts with ESC. CSI runs until a final byte
/// in `0x40..=0x7e`; SS3 (`ESC O` / `ESC N`) is three bytes.
pub fn classify_esc(buf: &[u8]) -> EscSeq {
    if buf.is_empty() || buf[0] != 0x1b {
        return EscSeq::Invalid;
    }
    if buf.len() == 1 {
        return EscSeq::Partial;
    }
    match buf[1] {
        b'[' => {
            let mut i = 2;
            while i < buf.len() {
                let b = buf[i];
                if (0x20..=0x3f).contains(&b) {
                    i += 1;
                    if i > 64 {
                        return EscSeq::Invalid;
                    }
                    continue;
                }
                if (0x40..=0x7e).contains(&b) {
                    return EscSeq::Done;
                }
                return EscSeq::Invalid;
            }
            if buf.len() > 64 {
                EscSeq::Invalid
            } else {
                EscSeq::Partial
            }
        }
        b'O' | b'N' => {
            if buf.len() >= 3 {
                EscSeq::Done
            } else {
                EscSeq::Partial
            }
        }
        _ => EscSeq::Invalid,
    }
}

/// Final byte of a completed CSI/SS3 sequence, if it looks like one.
pub fn final_byte(buf: &[u8]) -> Option<u8> {
    let b = *buf.last()?;
    ((0x40..=0x7e).contains(&b)).then_some(b)
}

/// When `flags` request disambiguate (or report-all), rewrite lone C0
/// controls into `CSI u`. Tab, CR, LF, and Backspace stay legacy — the
/// protocol leaves them alone so a crashed app can still be `reset`.
/// Bytes that already sit inside an escape sequence are copied through.
pub fn recode_ctrl(data: &[u8], flags: u16) -> Vec<u8> {
    if !reports_modified_as_csi(flags) {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        if b == 0x1b {
            let n = esc_len(&data[i..]);
            out.extend_from_slice(&data[i..i + n]);
            i += n;
            continue;
        }
        if let Some(cp) = c0_to_codepoint(b) {
            out.extend(encode_csi_u(cp, 5));
        } else {
            out.push(b);
        }
        i += 1;
    }
    out
}

/// Codepoint of a legacy Ctrl chord, excluding the keys the protocol
/// keeps as raw bytes (Tab, Enter, LF, Backspace, and ESC itself).
fn c0_to_codepoint(b: u8) -> Option<u32> {
    match b {
        0x00 => Some(32), // Ctrl-Space
        0x01..=0x07 | 0x0b | 0x0c | 0x0e..=0x1a => Some(u32::from(b'a' + (b - 1))),
        0x1c => Some(u32::from(b'\\')),
        0x1d => Some(u32::from(b']')),
        0x1e => Some(u32::from(b'^')),
        0x1f => Some(u32::from(b'_')),
        _ => None,
    }
}

fn esc_len(data: &[u8]) -> usize {
    if data.len() <= 1 {
        return data.len();
    }
    match data[1] {
        b'[' => {
            let mut i = 2;
            while i < data.len() {
                let b = data[i];
                if (0x40..=0x7e).contains(&b) {
                    return i + 1;
                }
                if !(0x20..=0x3f).contains(&b) {
                    return i.max(2);
                }
                i += 1;
            }
            data.len()
        }
        b'O' | b'N' => data.len().min(3),
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_dot_and_bracket_roundtrip() {
        let dot = encode_csi_u(u32::from(b'.'), 5);
        assert_eq!(dot, b"\x1b[46;5u");
        let key = parse_csi_u(&dot).unwrap();
        assert!(key.ctrl());
        assert_eq!(key.code, u32::from(b'.'));
        assert!(!is_prefix(key));

        let bracket = encode_csi_u(u32::from(b']'), 5);
        assert_eq!(bracket, b"\x1b[93;5u");
        assert_eq!(parse_csi_u(&bracket).unwrap().code, u32::from(b']'));
    }

    #[test]
    fn ctrl_a_is_prefix_including_caps_lock() {
        let key = parse_csi_u(b"\x1b[97;5u").unwrap();
        assert!(is_prefix(key));
        assert_eq!(command_byte(key), Some(0x01));
        // caps lock is bit 6 of the bitfield → modifier param 1+4+64 = 69
        let caps = parse_csi_u(b"\x1b[97;69u").unwrap();
        assert!(is_prefix(caps));
        let release = parse_csi_u(b"\x1b[97;5:3u").unwrap();
        assert_eq!(release.event, 3);
        assert!(!is_prefix(release));
        let shifted = parse_csi_u(b"\x1b[97;6u").unwrap();
        assert!(!is_prefix(shifted));
    }

    #[test]
    fn query_reply_is_not_a_key() {
        assert!(parse_csi_u(b"\x1b[?0u").is_none());
        assert!(parse_csi_u(b"\x1b[?1u").is_none());
    }

    #[test]
    fn recode_turns_ctrl_bracket_into_csi_u_and_leaves_tab() {
        assert_eq!(recode_ctrl(b"\x1d", 0), b"\x1d");
        assert_eq!(recode_ctrl(b"\x1d", DISAMBIGUATE), b"\x1b[93;5u");
        assert_eq!(recode_ctrl(b"\t\r", DISAMBIGUATE), b"\t\r");
        // An arrow already encoded must not be rewritten.
        assert_eq!(recode_ctrl(b"\x1b[1;5C", DISAMBIGUATE), b"\x1b[1;5C");
        assert_eq!(recode_ctrl(&[0x03], DISAMBIGUATE), b"\x1b[99;5u");
    }

    #[test]
    fn classify_splits_csi_u_from_alt_key() {
        assert_eq!(classify_esc(b"\x1b[46;5u"), EscSeq::Done);
        assert_eq!(classify_esc(b"\x1b[46"), EscSeq::Partial);
        assert_eq!(classify_esc(b"\x1bx"), EscSeq::Invalid);
        assert_eq!(classify_esc(b"\x1b"), EscSeq::Partial);
    }
}
