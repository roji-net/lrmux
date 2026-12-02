// Pane capture rendering: ascii / ansi / html / markdown, with optional colors.

use crate::client::render::emit_sgr;
use crate::grid::cell::{Attr, Cell, Color};

use super::pane::Pane;

/// Output container for `capture-pane --format`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureFormat {
    /// Plain text, one row per line (default).
    #[default]
    Ascii,
    /// Terminal stream (SGR escapes when colors are enabled).
    Ansi,
    /// HTML `<pre>` document (inline CSS spans when colors are enabled).
    Html,
    /// Markdown fenced block. Colors aren't expressible in markdown, so
    /// `--format markdown -c` emits HTML instead (same as `--format html -c`).
    Markdown,
    /// Diagnostic dump of Kitty graphics state (placeholder ids on the
    /// grid vs ImageStore). For debugging blank icat/TB — not for iTerm
    /// screen restore.
    Graphics,
}

impl CaptureFormat {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "ascii" | "text" | "plain" => Ok(Self::Ascii),
            "ansi" | "sgr" => Ok(Self::Ansi),
            "html" => Ok(Self::Html),
            "markdown" | "md" => Ok(Self::Markdown),
            "graphics" | "gfx" | "kitty" => Ok(Self::Graphics),
            other => Err(format!(
                "unknown capture format '{other}' (expected ascii|ansi|html|markdown|graphics)"
            )),
        }
    }

    /// Wire value for the CaptureWindow protocol (u8).
    pub fn as_u8(self) -> u8 {
        match self {
            Self::Ascii => 0,
            Self::Ansi => 1,
            Self::Html => 2,
            Self::Markdown => 3,
            Self::Graphics => 4,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Ansi,
            2 => Self::Html,
            3 => Self::Markdown,
            4 => Self::Graphics,
            _ => Self::Ascii,
        }
    }
}

/// Default fg/bg of the *captured pane* (OSC 10/11 answered for that PTY).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalPalette {
    pub fg: Option<(u8, u8, u8)>,
    pub bg: Option<(u8, u8, u8)>,
}

impl TerminalPalette {
    pub fn merge(self, other: Self) -> Self {
        Self {
            fg: other.fg.or(self.fg),
            bg: other.bg.or(self.bg),
        }
    }
}

/// Which lines of the pane history to capture (tmux `-S`/`-E`).
///
/// Line indexes span scrollback (oldest = 0) then the visible grid.
/// `i32::MIN` / `i32::MAX` mean start / end of history (`-`). Negative
/// values count back from the end (`-1` = last line).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureHistory {
    /// Visible grid only (default when `-S`/`-E`/`--scrollback` omitted).
    #[default]
    Visible,
    /// Inclusive range over scrollback + visible.
    Range { start: i32, end: i32 },
}

impl CaptureHistory {
    pub fn full() -> Self {
        Self::Range {
            start: i32::MIN,
            end: i32::MAX,
        }
    }

    pub fn is_visible_only(self) -> bool {
        matches!(self, Self::Visible)
    }
}

/// Optional metadata prepended when `-H` / `--include-headers` is set.
#[derive(Clone, Debug, Default)]
pub struct CaptureHeaderInfo {
    pub server: String,
    pub session: String,
    pub window_index: usize,
    pub window_name: String,
    pub pane_id: u32,
    pub cols: u16,
    pub rows: u16,
    pub scrollback_len: usize,
}

/// Render a pane for `capture-pane`.
///
/// `colors` (`-c` / `--colors`) includes per-cell fg/bg/attrs when the
/// chosen format can express them. Without `colors`, only the characters
/// are emitted (still wrapped as html/markdown when those formats are used).
///
/// `palette` is an optional override; normally the pane's cached OSC 10/11
/// colors (from an attached viewer of that pane) are used so HTML matches
/// the captured terminal, not whoever ran `capture-pane`.
///
/// When `include_headers` is set, a `#`-comment metadata block is prepended
/// (skipped for HTML/graphics, which already have their own chrome/report).
pub fn render_pane(
    pane: &Pane,
    format: CaptureFormat,
    colors: bool,
    history: CaptureHistory,
    include_headers: bool,
    header: Option<&CaptureHeaderInfo>,
    palette: TerminalPalette,
) -> String {
    let palette = pane.terminal_palette().merge(palette);
    let rows = collect_rows(pane, history);
    let body = match format {
        // ascii never carries styles — `-c` is a no-op here.
        CaptureFormat::Ascii => render_plain(&rows),
        CaptureFormat::Ansi => {
            if colors {
                render_ansi(&rows)
            } else {
                render_plain(&rows)
            }
        }
        CaptureFormat::Html => render_html(&rows, colors, palette),
        // Markdown has no color model. With `-c`, emit HTML so the capture
        // actually preserves the terminal look (not a ```html fence cheat).
        CaptureFormat::Markdown => {
            if colors {
                render_html(&rows, true, palette)
            } else {
                render_markdown_plain(&rows)
            }
        }
        CaptureFormat::Graphics => render_graphics_report(pane),
    };
    if include_headers
        && !matches!(format, CaptureFormat::Html | CaptureFormat::Graphics)
        && let Some(info) = header
    {
        let mut out = format_capture_header(info, history, rows.len());
        if !body.is_empty() {
            out.push_str(&body);
            if !body.ends_with('\n') {
                out.push('\n');
            }
        }
        return out;
    }
    body
}

fn format_capture_header(
    info: &CaptureHeaderInfo,
    history: CaptureHistory,
    captured_lines: usize,
) -> String {
    let mode = match history {
        CaptureHistory::Visible => "visible".to_string(),
        CaptureHistory::Range { start, end } => {
            let s = if start == i32::MIN {
                "-".into()
            } else {
                start.to_string()
            };
            let e = if end == i32::MAX {
                "-".into()
            } else {
                end.to_string()
            };
            format!("range:{s}:{e}")
        }
    };
    let win = if info.window_name.is_empty() {
        info.window_index.to_string()
    } else {
        format!("{}:{}", info.window_index, info.window_name)
    };
    format!(
        "# lrmux capture-pane\n\
         # server={} session={} window={} pane=%{}\n\
         # grid={}x{} scrollback={} captured_lines={} mode={}\n\
         # time={}\n",
        info.server,
        info.session,
        win,
        info.pane_id,
        info.cols,
        info.rows,
        info.scrollback_len,
        captured_lines,
        mode,
        capture_timestamp_utc(),
    )
}

fn capture_timestamp_utc() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86400, secs % 86400);
    let (hours, rem) = (rem / 3600, rem % 3600);
    let (mins, secs) = (rem / 60, rem % 60);
    let (year, month, day) = epoch_days_to_ymd(days as i64);
    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{mins:02}:{secs:02}Z")
}

fn epoch_days_to_ymd(days: i64) -> (i64, u32, u32) {
    // Civil from days (Howard Hinnant), UTC.
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

/// Text report: Kitty placeholders on the grid vs blobs in ImageStore.
///
/// Use with `lrmux capture-pane --format graphics` (or control-mode
/// `capture-pane --format graphics`) when diagnosing blank icat/TB cells.
pub fn render_graphics_report(pane: &Pane) -> String {
    use crate::grid::Color;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Hit {
        cells: usize,
        min_r: usize,
        max_r: usize,
        min_c: usize,
        max_c: usize,
    }

    let mut hits: BTreeMap<u32, Hit> = BTreeMap::new();
    for row in 0..pane.grid.rows() {
        let Some(cells) = pane.grid.row(row) else {
            continue;
        };
        for (col, cell) in cells.iter().enumerate() {
            if !cell.is_kitty_placeholder() {
                continue;
            }
            let Color::Rgb(r, g, b) = cell.fg else {
                continue;
            };
            let id = ((r as u32) << 16) | ((g as u32) << 8) | (b as u32);
            let h = hits.entry(id).or_insert(Hit {
                cells: 0,
                min_r: row,
                max_r: row,
                min_c: col,
                max_c: col,
            });
            h.cells += 1;
            h.min_r = h.min_r.min(row);
            h.max_r = h.max_r.max(row);
            h.min_c = h.min_c.min(col);
            h.max_c = h.max_c.max(col);
        }
    }

    let mut out = String::new();
    out.push_str(&format!(
        "# lrmux graphics capture  pane=%{}  grid={}x{}  store_ids={}  next_outer_id={}\n",
        pane.id,
        pane.cols,
        pane.rows,
        pane.images.ids_in_order().len(),
        pane.next_image_id_for_diag(),
    ));
    out.push_str(&format!(
        "# child→outer map: {}\n",
        pane.child_to_outer_for_diag()
    ));
    out.push_str(&format!(
        "# placeholders on grid: {} distinct id(s)\n",
        hits.len()
    ));
    if hits.is_empty() {
        out.push_str("(no Kitty placeholders on the visible grid)\n");
    }
    for (id, h) in &hits {
        let bbox = format!(
            "r{}-{} c{}-{} ({} cells)",
            h.min_r, h.max_r, h.min_c, h.max_c, h.cells
        );
        match pane.images.get(*id) {
            Some(img) => {
                let kind = match img.format {
                    100 => "PNG/JPEG".to_string(),
                    24 => "RGB".to_string(),
                    32 => "RGBA".to_string(),
                    f => format!("f={f}"),
                };
                let place = format!(
                    "{}x{}",
                    img.place_cols.unwrap_or(0),
                    img.place_rows.unwrap_or(0)
                );
                out.push_str(&format!(
                    "id={id}  ON_GRID  IN_STORE  {kind}  {}x{}px  place={place}  blob={}  zlib={}  {bbox}\n",
                    img.width,
                    img.height,
                    crate::graphics::timing::fmt_bytes(img.data.len()),
                    img.zlib,
                ));
            }
            None => {
                out.push_str(&format!(
                    "id={id}  ON_GRID  MISSING_FROM_STORE  {bbox}  ← blank placeholder\n"
                ));
            }
        }
    }
    // Orphans in the store not referenced by current placeholders.
    let on_grid: std::collections::HashSet<u32> = hits.keys().copied().collect();
    let mut orphans = Vec::new();
    for id in pane.images.ids_in_order() {
        if !on_grid.contains(id) {
            orphans.push(*id);
        }
    }
    if !orphans.is_empty() {
        out.push_str(&format!(
            "# store orphans (not on grid): {}\n",
            orphans
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        for id in orphans {
            if let Some(img) = pane.images.get(id) {
                out.push_str(&format!(
                    "id={id}  OFF_GRID  IN_STORE  {}x{}px  blob={}\n",
                    img.width,
                    img.height,
                    crate::graphics::timing::fmt_bytes(img.data.len()),
                ));
            }
        }
    }
    out
}

fn collect_rows(pane: &Pane, history: CaptureHistory) -> Vec<Vec<Cell>> {
    let cols = pane.cols as usize;
    let mut out = match history {
        CaptureHistory::Visible => {
            let mut rows = Vec::with_capacity(pane.rows as usize);
            for row in 0..pane.rows as usize {
                if let Some(r) = pane.grid.row(row) {
                    rows.push(trim_row(r, cols));
                } else {
                    rows.push(Vec::new());
                }
            }
            rows
        }
        CaptureHistory::Range { start, end } => {
            let mut all = Vec::new();
            for r in pane.scrollback_rows() {
                all.push(trim_row(&r, cols));
            }
            for row in 0..pane.rows as usize {
                if let Some(r) = pane.grid.row(row) {
                    all.push(trim_row(r, cols));
                } else {
                    all.push(Vec::new());
                }
            }
            let (lo, hi) = resolve_line_range(all.len(), start, end);
            all.into_iter()
                .skip(lo)
                .take(hi.saturating_sub(lo))
                .collect()
        }
    };
    while out.last().map(|r| r.is_empty()).unwrap_or(false) {
        out.pop();
    }
    out
}

/// Resolve tmux-style inclusive start/end into a half-open `[lo, hi)` slice.
pub fn resolve_line_range(total: usize, start: i32, end: i32) -> (usize, usize) {
    if total == 0 {
        return (0, 0);
    }
    let lo = resolve_line_index(total, start);
    let hi_incl = resolve_line_index(total, end);
    let hi = hi_incl.saturating_add(1).min(total);
    if lo >= hi {
        (lo.min(total), lo.min(total))
    } else {
        (lo, hi)
    }
}

fn resolve_line_index(total: usize, spec: i32) -> usize {
    if total == 0 {
        return 0;
    }
    if spec == i32::MIN {
        return 0;
    }
    if spec == i32::MAX {
        return total - 1;
    }
    if spec < 0 {
        let from_end = (-spec) as usize;
        total.saturating_sub(from_end)
    } else {
        (spec as usize).min(total - 1)
    }
}

fn trim_row(r: &[Cell], cols: usize) -> Vec<Cell> {
    let blank = Cell::blank();
    let mut cells: Vec<Cell> = r.iter().take(cols).cloned().collect();
    while cells
        .last()
        .map(|c| {
            (c.ch == '\0' || c.ch == ' ')
                && c.fg == blank.fg
                && c.bg == blank.bg
                && c.attrs == blank.attrs
        })
        .unwrap_or(false)
    {
        cells.pop();
    }
    for c in &mut cells {
        if c.ch == '\0' {
            c.ch = ' ';
        }
        // Kitty unicode placeholders are server-grid only. In -CC, images
        // were painted via OSC 1337 and never bind to these cells — leaving
        // them in capture-pane shows empty tinted blocks after reattach.
        if c.is_kitty_placeholder() {
            *c = Cell::blank();
        }
    }
    cells
}

fn render_plain(rows: &[Vec<Cell>]) -> String {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(|c| c.ch)
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_ansi(rows: &[Vec<Cell>]) -> String {
    let mut lines = Vec::with_capacity(rows.len());
    for row in rows {
        let mut line = String::with_capacity(row.len() * 2);
        let mut last: Option<(Color, Color, Attr)> = None;
        let mut styled = false;
        for c in row {
            if last != Some((c.fg, c.bg, c.attrs)) {
                emit_sgr(&mut line, c.fg, c.bg, c.attrs);
                last = Some((c.fg, c.bg, c.attrs));
                styled = true;
            }
            line.push(c.ch);
        }
        if styled {
            line.push_str("\x1b[0m");
        }
        lines.push(line.trim_end().to_string());
    }
    lines.join("\n")
}

fn render_html(rows: &[Vec<Cell>], colors: bool, palette: TerminalPalette) -> String {
    // Page chrome mirrors the *pane*'s default colors when known (OSC 10/11
    // answered for that PTY), even without `-c` (cell spans still need colors).
    let mut pre_style = String::from(
        "font-family:ui-monospace,Menlo,Consolas,monospace;line-height:1.25;white-space:pre",
    );
    let mut body_style = String::new();
    if let Some((r, g, b)) = palette.bg {
        let css = format!("background-color:#{r:02x}{g:02x}{b:02x}");
        pre_style.push(';');
        pre_style.push_str(&css);
        body_style = format!(" style=\"margin:0;{css}\"");
    }
    if let Some((r, g, b)) = palette.fg {
        pre_style.push_str(&format!(";color:#{r:02x}{g:02x}{b:02x}"));
    }
    let mut body = String::new();
    body.push_str("<pre style=\"");
    body.push_str(&pre_style);
    body.push_str("\">\n");
    for (i, row) in rows.iter().enumerate() {
        if colors {
            emit_html_row(&mut body, row, palette);
        } else {
            for c in row {
                push_html_char(&mut body, c.ch);
            }
        }
        if i + 1 < rows.len() {
            body.push('\n');
        }
    }
    body.push_str("\n</pre>\n");
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>lrmux capture</title></head><body{body_style}>\n{body}</body></html>\n"
    )
}

fn emit_html_row(out: &mut String, row: &[Cell], palette: TerminalPalette) {
    let mut i = 0;
    while i < row.len() {
        let style = (row[i].fg, row[i].bg, row[i].attrs);
        let mut j = i + 1;
        while j < row.len() && (row[j].fg, row[j].bg, row[j].attrs) == style {
            j += 1;
        }
        let css = css_style(style.0, style.1, style.2, palette);
        if css.is_empty() {
            for c in &row[i..j] {
                push_html_char(out, c.ch);
            }
        } else {
            out.push_str("<span style=\"");
            out.push_str(&css);
            out.push_str("\">");
            for c in &row[i..j] {
                push_html_char(out, c.ch);
            }
            out.push_str("</span>");
        }
        i = j;
    }
}

fn render_markdown_plain(rows: &[Vec<Cell>]) -> String {
    let mut out = String::from("```\n");
    out.push_str(&render_plain(rows));
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("```\n");
    out
}

fn push_html_char(out: &mut String, ch: char) {
    match ch {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        _ => out.push(ch),
    }
}

fn css_style(fg: Color, bg: Color, attrs: Attr, palette: TerminalPalette) -> String {
    let mut parts = Vec::new();
    if attrs.bold {
        parts.push("font-weight:bold".to_string());
    }
    if attrs.italic {
        parts.push("font-style:italic".to_string());
    }
    if attrs.underline {
        parts.push("text-decoration:underline".to_string());
    }
    let (mut fg, mut bg) = (fg, bg);
    if attrs.reverse {
        std::mem::swap(&mut fg, &mut bg);
    }
    if let Some(c) = color_css(fg, palette.fg) {
        parts.push(format!("color:{c}"));
    }
    if let Some(c) = color_css(bg, palette.bg) {
        parts.push(format!("background-color:{c}"));
    }
    parts.join(";")
}

fn color_css(c: Color, default_rgb: Option<(u8, u8, u8)>) -> Option<String> {
    match c {
        Color::Default => default_rgb.map(|(r, g, b)| format!("#{r:02x}{g:02x}{b:02x}")),
        Color::Rgb(r, g, b) => Some(format!("#{r:02x}{g:02x}{b:02x}")),
        Color::Indexed(n) => {
            let (r, g, b) = indexed_rgb(n);
            Some(format!("#{r:02x}{g:02x}{b:02x}"))
        }
    }
}

/// xterm 256-color → approximate sRGB.
fn indexed_rgb(n: u8) -> (u8, u8, u8) {
    const ANSI16: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (205, 0, 0),
        (0, 205, 0),
        (205, 205, 0),
        (0, 0, 238),
        (205, 0, 205),
        (0, 205, 205),
        (229, 229, 229),
        (127, 127, 127),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (92, 92, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    if n < 16 {
        return ANSI16[n as usize];
    }
    if n < 232 {
        let i = n - 16;
        let r = i / 36;
        let g = (i % 36) / 6;
        let b = i % 6;
        let ramp = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
        return (ramp(r), ramp(g), ramp(b));
    }
    let v = 8 + 10 * (n - 232);
    (v, v, v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(s: &str, fg: Color) -> Vec<Cell> {
        s.chars()
            .map(|ch| Cell {
                ch,
                fg,
                bg: Color::Default,
                attrs: Attr::default(),
                marks: ['\0', '\0'],
                mark_len: 0,
            })
            .collect()
    }

    #[test]
    fn format_parse() {
        assert_eq!(CaptureFormat::parse("html").unwrap(), CaptureFormat::Html);
        assert_eq!(CaptureFormat::parse("MD").unwrap(), CaptureFormat::Markdown);
        assert_eq!(
            CaptureFormat::parse("graphics").unwrap(),
            CaptureFormat::Graphics
        );
        assert_eq!(
            CaptureFormat::parse("gfx").unwrap(),
            CaptureFormat::Graphics
        );
        assert!(CaptureFormat::parse("pdf").is_err());
    }

    #[test]
    fn ansi_colors_optional() {
        let rows = vec![cells("hi", Color::Indexed(1))];
        assert_eq!(render_plain(&rows), "hi");
        let colored = render_ansi(&rows);
        assert!(colored.contains('\x1b'));
        assert!(colored.contains("hi"));
    }

    #[test]
    fn html_escapes_and_optional_color() {
        let rows = vec![cells("<&>", Color::Rgb(255, 0, 0))];
        let plain = render_html(&rows, false, TerminalPalette::default());
        assert!(plain.contains("&lt;&amp;&gt;"));
        assert!(!plain.contains("color:#"));
        let colored = render_html(&rows, true, TerminalPalette::default());
        assert!(colored.contains("color:#ff0000"));
    }

    #[test]
    fn html_applies_terminal_background() {
        let rows = vec![cells("hi", Color::Default)];
        let pal = TerminalPalette {
            fg: Some((0xcc, 0xcc, 0xcc)),
            bg: Some((0x1e, 0x1e, 0x2e)),
        };
        let html = render_html(&rows, true, pal);
        assert!(html.contains("background-color:#1e1e2e"));
        assert!(html.contains("color:#cccccc"));
        // Default cell colors resolve against the palette (incl. reverse).
        assert!(html.contains("<body style=\"margin:0;background-color:#1e1e2e\">"));
    }

    #[test]
    fn markdown_fence_without_colors() {
        let rows = vec![cells("hello", Color::Default)];
        let md = render_markdown_plain(&rows);
        assert!(md.starts_with("```\n"));
        assert!(md.contains("hello"));
        assert!(md.ends_with("```\n"));
    }

    #[test]
    fn markdown_with_colors_emits_html() {
        let rows = vec![cells("hi", Color::Rgb(0, 255, 0))];
        // Exercise via the public entry by building a minimal path: render_html
        // is what markdown+colors uses.
        let html = render_html(&rows, true, TerminalPalette::default());
        assert!(html.contains("<!DOCTYPE html>"));
        assert!(html.contains("color:#00ff00"));
        assert!(!html.contains("```"));
    }

    #[test]
    fn line_range_tmux_semantics() {
        // 10 lines: indexes 0..9
        assert_eq!(resolve_line_range(10, i32::MIN, i32::MAX), (0, 10));
        assert_eq!(resolve_line_range(10, -3, i32::MAX), (7, 10)); // last 3
        assert_eq!(resolve_line_range(10, 0, 2), (0, 3));
        assert_eq!(resolve_line_range(10, -1, -1), (9, 10));
        assert_eq!(resolve_line_range(0, i32::MIN, i32::MAX), (0, 0));
    }
}
