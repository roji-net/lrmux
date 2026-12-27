// Interactive startup selector: discover servers, list sessions, let the user pick.
//
// Uses the shared `inventory` module (local sockets + LAN UDP discovery).
// Renders an ASCII table grouped by Local Machine / remote servers.

use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::client::inventory::{self, ServerEntry};
use crate::client::{client_stdout, terminal};
use crate::ipc;
use crate::proto::SessionInfo;

/// What the user chose in the selector.
pub enum SelectorResult {
    /// Attach to an existing session on a server.
    /// `tcp` is set for LAN-discovered remote servers (`host:port`).
    Attach {
        server: String,
        session: String,
        tcp: Option<String>,
    },
    /// Create a new session on a server (optionally named).
    /// `tcp` is set for a LAN server; the caller must not fork a local one.
    NewSession {
        server: String,
        name: Option<String>,
        tcp: Option<String>,
    },
    /// Create a new server + session.
    NewServer { name: String },
    /// User cancelled / quit.
    Quit,
}

/// A single selectable row in the selector list.
#[derive(Clone)]
struct Entry {
    server: String,
    session: String,
    /// When set, connect via this TCP address instead of a local Unix socket.
    tcp: Option<String>,
    /// TCP listen address for display (host:port) — `None` for servers
    /// without TCP. Distinct from `tcp`: a local Unix server can still
    /// advertise a TCP listener without routing the attach through it.
    addr: Option<String>,
    /// ListSessions failed. Enter reports this and stays in the selector.
    unreachable: Option<String>,
    attached: u16,
    /// Pre-formatted attach status (`detached`, `attached@host -CC`, …).
    status: String,
    created: u64,
    last_activity: u64,
    has_activity: bool,
    /// Group key for headers: "local" or remote identity.
    group_key: String,
    /// Colored header label for this entry's group.
    group_label: String,
    /// ANSI color for the group header (empty for local).
    group_color: String,
}

impl Entry {
    fn search_text(&self) -> String {
        format!(
            "{}/{} {} {}",
            self.server,
            self.session,
            self.group_label,
            self.addr.as_deref().unwrap_or("")
        )
    }

    fn status_label(&self) -> &str {
        if self.unreachable.is_some() {
            "unreachable"
        } else if self.session == "(no sessions)" {
            "empty"
        } else {
            self.status.as_str()
        }
    }

    /// `server/session` locally, `server:port/session` on remotes.
    fn session_cell(&self) -> String {
        match self.tcp.as_deref().and_then(port_of_addr) {
            Some(port) => format!("{}:{}/{}", self.server, port, self.session),
            None => format!("{}/{}", self.server, self.session),
        }
    }
}

/// Colors cycled for remote server group headers.
const REMOTE_COLORS: &[&str] = &[
    "\x1b[1;36m", // bright cyan
    "\x1b[1;35m", // bright magenta
    "\x1b[1;32m", // bright green
    "\x1b[1;33m", // bright yellow
    "\x1b[1;34m", // bright blue
    "\x1b[1;91m", // bright red
];

/// Run the interactive selector. Returns the user's choice.
/// Auto-joins if exactly one server/session exists.
pub fn run_selector() -> io::Result<SelectorResult> {
    run_selector_impl(false, None)
}

/// Run the interactive selector, forcing the TUI even if only one session exists.
pub fn run_selector_forced() -> io::Result<SelectorResult> {
    run_selector_impl(true, None)
}

/// Like `run_selector_forced`, but pre-selects the row matching `hint`
/// (the session the user just detached from via `Ctrl-A /`).
pub fn run_selector_forced_hint(hint: crate::client::SelectHint) -> io::Result<SelectorResult> {
    run_selector_impl(true, Some(hint))
}

fn run_selector_impl(
    force: bool,
    hint: Option<crate::client::SelectHint>,
) -> io::Result<SelectorResult> {
    let servers = inventory::collect(std::time::Duration::from_millis(500))?;
    let mut entries: Vec<Entry> = Vec::new();
    push_all_entries(&mut entries, &servers);

    // Fast path: exactly one reachable session → auto-join.
    // "(no sessions)" is not a session name, and an unreachable LAN row
    // must not attach (or spawn anything) on its own.
    if !force && entries.len() == 1 {
        let e = &entries[0];
        if e.unreachable.is_none() && e.session != "(no sessions)" {
            return Ok(SelectorResult::Attach {
                server: e.server.clone(),
                session: e.session.clone(),
                tcp: e.tcp.clone(),
            });
        }
    }

    // No servers running:
    // - Default (non-forced): auto-create a CWD-based server name (no prompt).
    // - Forced: show interactive name prompt.
    if entries.is_empty() {
        if force {
            return no_servers_prompt();
        }
        return Ok(SelectorResult::NewServer {
            name: ipc::auto_server_name(),
        });
    }

    interactive_selector(entries, hint)
}

/// Does this entry match the session the user just left?
fn matches_hint(e: &Entry, hint: &crate::client::SelectHint) -> bool {
    if hint.session.as_deref() != Some(e.session.as_str()) {
        return false;
    }
    match (&hint.tcp, &e.tcp) {
        (Some(a), Some(b)) => a == b,
        (None, None) => hint.server.as_deref() == Some(e.server.as_str()),
        _ => false,
    }
}

fn push_all_entries(entries: &mut Vec<Entry>, servers: &[ServerEntry]) {
    // This machine first: Unix sockets + LAN announces whose IP is ours
    // (127.0.0.1, ::1, or a local interface — not "other computers").
    for s in servers.iter().filter(|s| s.is_this_machine()) {
        push_server_entries(
            entries,
            s,
            "local".to_string(),
            "Local Machine".to_string(),
            "\x1b[1;37m".to_string(),
        );
    }

    // Other machines, grouped by host/IP (port lives on the row, not the header).
    let mut remotes: Vec<&ServerEntry> = servers.iter().filter(|s| !s.is_this_machine()).collect();
    remotes.sort_by(|a, b| {
        let ha = a
            .tcp_addr()
            .map(inventory::host_of_addr)
            .unwrap_or_default();
        let hb = b
            .tcp_addr()
            .map(inventory::host_of_addr)
            .unwrap_or_default();
        ha.cmp(&hb).then_with(|| a.name.cmp(&b.name))
    });

    let mut last_host = String::new();
    let mut color_i = 0usize;
    let mut group_color = String::new();
    for s in remotes {
        let host = s
            .tcp_addr()
            .map(inventory::host_of_addr)
            .unwrap_or_else(|| "?".into());
        if host != last_host {
            group_color = REMOTE_COLORS[color_i % REMOTE_COLORS.len()].to_string();
            color_i += 1;
            last_host = host.clone();
        }
        push_server_entries(
            entries,
            s,
            format!("lan:{host}"),
            format!("Remote · {host}"),
            group_color.clone(),
        );
    }
}

/// Port part of `host:port` or `[ipv6]:port`, if present.
fn port_of_addr(addr: &str) -> Option<String> {
    inventory::port_of_addr(addr)
}

/// The TCP listen address to display: the LAN address for remote entries,
/// or the server-reported address when it looks like `host:port` (a local
/// server's `address` is its socket path when TCP is off).
fn display_addr(s: &ServerEntry) -> Option<String> {
    if let Some(t) = s.tcp_addr() {
        return Some(t.to_string());
    }
    if s.address.starts_with('/') {
        return None; // Unix socket path — no TCP listener.
    }
    let host = inventory::host_of_addr(&s.address);
    let ok_port = inventory::port_of_addr(&s.address).is_some_and(|p| p.parse::<u16>().is_ok());
    if !host.is_empty() && ok_port {
        Some(s.address.clone())
    } else {
        None
    }
}

fn push_server_entries(
    entries: &mut Vec<Entry>,
    s: &ServerEntry,
    group_key: String,
    group_label: String,
    group_color: String,
) {
    let tcp = s.tcp_addr().map(|a| a.to_string());
    let addr = display_addr(s);
    if let Some(err) = &s.probe_error {
        entries.push(Entry {
            server: s.name.clone(),
            session: "(unreachable)".to_string(),
            tcp,
            addr,
            unreachable: Some(err.clone()),
            attached: 0,
            status: "unreachable".into(),
            created: 0,
            last_activity: 0,
            has_activity: false,
            group_key,
            group_label,
            group_color,
        });
        return;
    }
    if s.sessions.is_empty() {
        entries.push(Entry {
            server: s.name.clone(),
            session: "(no sessions)".to_string(),
            tcp,
            addr,
            unreachable: None,
            attached: 0,
            status: "empty".into(),
            created: 0,
            last_activity: 0,
            has_activity: false,
            group_key,
            group_label,
            group_color,
        });
        return;
    }
    for info in &s.sessions {
        entries.push(entry_from_info(
            s,
            info,
            tcp.clone(),
            addr.clone(),
            group_key.clone(),
            group_label.clone(),
            group_color.clone(),
        ));
    }
}

fn entry_from_info(
    s: &ServerEntry,
    info: &SessionInfo,
    tcp: Option<String>,
    addr: Option<String>,
    group_key: String,
    group_label: String,
    group_color: String,
) -> Entry {
    Entry {
        server: s.name.clone(),
        session: info.name.clone(),
        tcp,
        addr,
        unreachable: None,
        attached: info.attached,
        status: info.status_label(),
        created: info.created,
        last_activity: info.last_activity,
        has_activity: info.has_activity,
        group_key,
        group_label,
        group_color,
    }
}

/// Default session name based on the current directory basename.
fn default_session_name() -> String {
    std::env::current_dir()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "session".to_string())
}

/// Prompt when no servers are running.
/// Shows an editable name field for the new server.
fn no_servers_prompt() -> io::Result<SelectorResult> {
    let default_name = default_session_name();
    match name_prompt(
        "lrmux — no servers running",
        "Server name",
        &default_name,
        "Enter=create  Esc=quit",
        None,
    ) {
        Some((name, _)) => Ok(SelectorResult::NewServer { name }),
        None => Ok(SelectorResult::Quit),
    }
}

/// Shared editable name prompt. Returns (name, optional extra) or None if cancelled.
fn name_prompt(
    title: &str,
    label: &str,
    default: &str,
    hint: &str,
    _extra: Option<&str>,
) -> Option<(String, ())> {
    let _raw = terminal::enter_raw_mode().ok()?;
    let mut stdout = client_stdout();
    let mut name = default.to_string();
    // The prefilled default starts "selected": the first printable key
    // replaces it entirely (Save-As dialog style).
    let mut selected_all = !default.is_empty();
    loop {
        let _ = write!(stdout, "\x1b[2J\x1b[H");
        let _ = write!(stdout, "{title}\r\n");
        let _ = write!(stdout, "\x1b[90m──────────────────────────────\x1b[0m\r\n");
        let _ = write!(stdout, "{label}: {name}\r\n");
        let _ = write!(stdout, "\x1b[90m{hint}\x1b[0m\r\n");
        let _ = stdout.flush();

        let mut buf = [0u8; 1];
        let n = unsafe { libc::read(io::stdin().as_raw_fd(), buf.as_mut_ptr() as *mut _, 1) };
        if n <= 0 {
            return None;
        }
        match buf[0] {
            b'\r' | b'\n' => {
                if name.is_empty() {
                    name = default.to_string();
                }
                return Some((name, ()));
            }
            0x03 | 0x1b => return None,
            0x7f | 0x08 => {
                if selected_all {
                    name.clear();
                    selected_all = false;
                } else {
                    name.pop();
                }
            }
            b if b.is_ascii_graphic() || b == b' ' => {
                if selected_all {
                    name.clear();
                    selected_all = false;
                }
                name.push(b as char);
            }
            _ => {}
        }
    }
}

/// Format a unix timestamp as a compact relative string.
fn format_ago(ts: u64) -> String {
    if ts == 0 {
        return "—".to_string();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(ts);
    let ago = now.saturating_sub(ts);
    if ago < 60 {
        "just now".to_string()
    } else if ago < 3600 {
        format!("{}m ago", ago / 60)
    } else if ago < 86400 {
        format!("{}h ago", ago / 3600)
    } else if ago < 86400 * 14 {
        format!("{}d ago", ago / 86400)
    } else {
        // Absolute-ish compact: days since epoch isn't helpful; show date via local.
        format_absolute(ts)
    }
}

fn format_absolute(ts: u64) -> String {
    // Manual UTC calendar (no chrono dependency). Good enough for the table.
    // Algorithm from civil_from_days (Howard Hinnant).
    let z = (ts / 86400) as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let hour = (ts / 3600) % 24;
    let min = (ts / 60) % 60;
    format!("{y:04}-{m:02}-{d:02} {hour:02}:{min:02}")
}

fn pad_visible(s: &str, width: usize) -> String {
    let vis = s.chars().count();
    if vis >= width {
        s.chars().take(width).collect()
    } else {
        format!("{s}{}", " ".repeat(width - vis))
    }
}

/// The interactive selector TUI — ASCII table grouped by server.
fn interactive_selector(
    entries: Vec<Entry>,
    hint: Option<crate::client::SelectHint>,
) -> io::Result<SelectorResult> {
    let _raw_guard = terminal::enter_raw_mode()?;
    let mut stdout = client_stdout();

    // Pre-select the session the user just detached from (Ctrl-A /).
    let mut selected: usize = hint
        .as_ref()
        .and_then(|h| entries.iter().position(|e| matches_hint(e, h)))
        .unwrap_or(0);
    let mut query: String = String::new();
    // `/` enters filter mode: while filtering, letters/digits edit the
    // query instead of firing bindings (so "fin" no longer hits `n`).
    let mut filtering = false;
    let mut flash: Option<String> = None;

    let filtered = |q: &str| -> Vec<usize> {
        if q.is_empty() {
            (0..entries.len()).collect()
        } else {
            (0..entries.len())
                .filter(|&i| fuzzy_match(&entries[i].search_text(), q))
                .collect()
        }
    };

    loop {
        let filt = filtered(&query);

        write!(stdout, "\x1b[2J\x1b[H")?;
        write!(stdout, "\x1b[1mlrmux\x1b[0m — select a session\r\n")?;

        // Column widths. The Address column only appears when at least one
        // server has TCP enabled; all-local setups keep the compact table.
        const W_NUM: usize = 3;
        const W_ACT: usize = 2;
        const W_SESS: usize = 34;
        // Wide enough for `attached@host -CC` / a couple of origins.
        const W_STAT: usize = 28;
        const W_CREATED: usize = 12;
        const W_LAST: usize = 12;
        let w_addr = if entries.iter().any(|e| e.addr.is_some()) {
            entries
                .iter()
                .filter_map(|e| e.addr.as_deref().map(str::chars).map(Iterator::count))
                .max()
                .unwrap_or(0)
                .clamp(7, 24)
        } else {
            0
        };
        let sep_w = W_NUM
            + 1
            + W_ACT
            + 1
            + W_SESS
            + 1
            + W_STAT
            + 1
            + W_CREATED
            + 1
            + W_LAST
            + if w_addr > 0 { w_addr + 1 } else { 0 };

        // Header.
        write!(
            stdout,
            "\x1b[90m{} {} {}{}{} {} {}\x1b[0m\r\n",
            pad_visible("#", W_NUM),
            pad_visible("●", W_ACT),
            pad_visible("Server/Session", W_SESS),
            if w_addr > 0 {
                format!(" {}", pad_visible("Address", w_addr))
            } else {
                String::new()
            },
            pad_visible("Status", W_STAT),
            pad_visible("Created", W_CREATED),
            pad_visible("Activity", W_LAST),
        )?;
        write!(stdout, "\x1b[90m{}\x1b[0m\r\n", "─".repeat(sep_w))?;

        if filt.is_empty() {
            write!(stdout, "\x1b[90m  (no matches)\x1b[0m\r\n")?;
        } else {
            let mut last_group: Option<&str> = None;
            for (row, &idx) in filt.iter().enumerate() {
                let e = &entries[idx];
                if last_group != Some(e.group_key.as_str()) {
                    write!(
                        stdout,
                        "{}── {} ──\x1b[0m\r\n",
                        e.group_color, e.group_label
                    )?;
                    last_group = Some(e.group_key.as_str());
                }

                let num = if row < 10 {
                    format!("{row}")
                } else {
                    String::new()
                };
                let bullet = if e.has_activity { "●" } else { " " };
                let sess = e.session_cell();
                let status = e.status_label();
                let created = format_ago(e.created);
                let activity = format_ago(e.last_activity);

                let status_cell = {
                    let plain = pad_visible(status, W_STAT);
                    if status == "detached" || status == "empty" {
                        format!("\x1b[90m{plain}\x1b[0m")
                    } else if status == "unreachable" {
                        format!("\x1b[31m{plain}\x1b[0m")
                    } else if status.starts_with("attached") {
                        format!("\x1b[32m{plain}\x1b[0m")
                    } else {
                        plain
                    }
                };

                let bullet_cell = if e.has_activity {
                    format!("\x1b[1;31m{}\x1b[0m", pad_visible(bullet, W_ACT))
                } else {
                    pad_visible(bullet, W_ACT)
                };

                let addr_cell = if w_addr > 0 {
                    format!(" {}", pad_visible(e.addr.as_deref().unwrap_or("—"), w_addr))
                } else {
                    String::new()
                };
                let line = format!(
                    "{} {} {}{} {} {} {}",
                    pad_visible(&num, W_NUM),
                    bullet_cell,
                    pad_visible(&sess, W_SESS),
                    addr_cell,
                    status_cell,
                    pad_visible(&created, W_CREATED),
                    pad_visible(&activity, W_LAST),
                );

                if row == selected {
                    write!(stdout, "\x1b[1;36m▶\x1b[0m {line}\r\n")?;
                } else {
                    write!(stdout, "  {line}\r\n")?;
                }
            }
        }

        write!(stdout, "\x1b[90m{}\x1b[0m\r\n", "─".repeat(sep_w))?;
        if let Some(msg) = &flash {
            write!(stdout, "\x1b[31m{msg}\x1b[0m\r\n")?;
        }
        if filtering {
            write!(stdout, "filter> {query}")?;
        } else {
            write!(
                stdout,
                "\x1b[90mEnter=join  /=filter  C=capture  V=view  n=new session  N=new server  q=quit\x1b[0m"
            )?;
            if !query.is_empty() {
                write!(stdout, "  \x1b[90mfilter: {query}\x1b[0m")?;
            }
        }
        write!(stdout, "\r\n")?;
        stdout.flush()?;

        let mut buf = [0u8; 1];
        let n = unsafe { libc::read(io::stdin().as_raw_fd(), buf.as_mut_ptr() as *mut _, 1) };
        if n <= 0 {
            break;
        }
        let key = buf[0];

        // In filter mode every printable key edits the query; Esc clears
        // the filter and leaves the mode; Enter picks the selection.
        if filtering {
            match key {
                b'\r' | b'\n' => {
                    if let Some(&idx) = filt.get(selected) {
                        let e = &entries[idx];
                        if let Some(err) = &e.unreachable {
                            let addr = e.tcp.as_deref().unwrap_or("?");
                            flash = Some(format!("cannot reach {} @ {addr}: {err}", e.server));
                            continue;
                        }
                        return Ok(entry_choice(e));
                    }
                }
                0x1b => {
                    let mut seq = [0u8; 2];
                    let n2 = unsafe {
                        libc::read(io::stdin().as_raw_fd(), seq.as_mut_ptr() as *mut _, 2)
                    };
                    if n2 == 2 && seq[0] == b'[' {
                        match seq[1] {
                            b'A' if selected > 0 => selected -= 1,
                            b'B' if selected + 1 < filt.len() => selected += 1,
                            _ => {}
                        }
                    } else {
                        query.clear();
                        filtering = false;
                    }
                }
                0x7f | 0x08 => {
                    query.pop();
                    selected = 0;
                }
                0x03 => return Ok(SelectorResult::Quit),
                b if b >= 0x20 => {
                    query.push(b as char);
                    selected = 0;
                }
                _ => {}
            }
            continue;
        }

        match key {
            b'\r' | b'\n' => {
                if let Some(&idx) = filt.get(selected) {
                    let e = &entries[idx];
                    if let Some(err) = &e.unreachable {
                        let addr = e.tcp.as_deref().unwrap_or("?");
                        flash = Some(format!("cannot reach {} @ {addr}: {err}", e.server));
                        continue;
                    }
                    return Ok(entry_choice(e));
                }
            }
            b'0'..=b'9' => {
                let jump = (key - b'0') as usize;
                if let Some(&idx) = filt.get(jump) {
                    let e = &entries[idx];
                    if let Some(err) = &e.unreachable {
                        let addr = e.tcp.as_deref().unwrap_or("?");
                        flash = Some(format!("cannot reach {} @ {addr}: {err}", e.server));
                        selected = jump;
                        continue;
                    }
                    return Ok(entry_choice(e));
                }
            }
            b'/' => {
                filtering = true;
            }
            b'q' | 0x03 => {
                return Ok(SelectorResult::Quit);
            }
            0x1b => {
                let mut seq = [0u8; 2];
                let n2 =
                    unsafe { libc::read(io::stdin().as_raw_fd(), seq.as_mut_ptr() as *mut _, 2) };
                if n2 == 2 && seq[0] == b'[' {
                    match seq[1] {
                        b'A' if selected > 0 => selected -= 1,
                        b'B' if selected + 1 < filt.len() => selected += 1,
                        _ => {}
                    }
                } else if !query.is_empty() {
                    query.clear();
                    selected = 0;
                } else {
                    return Ok(SelectorResult::Quit);
                }
            }
            b'j' if selected + 1 < filt.len() => selected += 1,
            b'k' => selected = selected.saturating_sub(1),
            b'C' => {
                if let Some(&idx) = filt.get(selected) {
                    capture_entry(&mut flash, &entries[idx]);
                }
            }
            b'V' => {
                if let Some(&idx) = filt.get(selected) {
                    view_entry(&mut flash, &entries[idx]);
                }
            }
            b'n' => {
                let (server, tcp) = filt
                    .get(selected)
                    .map(|&i| (entries[i].server.clone(), entries[i].tcp.clone()))
                    .unwrap_or_else(|| (ipc::auto_server_name(), None));
                if let Some(err) = filt
                    .get(selected)
                    .and_then(|&i| entries[i].unreachable.clone())
                {
                    flash = Some(format!("cannot reach {server}: {err}"));
                    continue;
                }
                let default_name = default_session_name();
                if let Some((name, _)) = name_prompt(
                    "lrmux — new session",
                    "Session name",
                    &default_name,
                    "Enter=create  Esc=cancel",
                    None,
                ) {
                    return Ok(SelectorResult::NewSession {
                        server,
                        name: Some(name),
                        tcp,
                    });
                }
            }
            b'N' => {
                let default_name = ipc::auto_server_name();
                if let Some((name, _)) = name_prompt(
                    "lrmux — new server",
                    "Server name",
                    &default_name,
                    "Enter=create  Esc=cancel",
                    None,
                ) {
                    return Ok(SelectorResult::NewServer { name });
                }
            }
            _ => {}
        }
    }

    Ok(SelectorResult::Quit)
}

/// SelectorResult for a chosen entry — attach, or new session when the
/// row is the "(no sessions)" placeholder.
fn entry_choice(e: &Entry) -> SelectorResult {
    if e.session == "(no sessions)" {
        SelectorResult::NewSession {
            server: e.server.clone(),
            name: None,
            tcp: e.tcp.clone(),
        }
    } else {
        SelectorResult::Attach {
            server: e.server.clone(),
            session: e.session.clone(),
            tcp: e.tcp.clone(),
        }
    }
}

/// `C` — prompt for a filename and save the pane's capture; the file
/// extension picks the format (.ansi/.html/.md → colored formats,
/// anything else → plain text).
fn capture_entry(flash: &mut Option<String>, e: &Entry) {
    if let Some(err) = &e.unreachable {
        *flash = Some(format!("cannot reach {}: {err}", e.server));
        return;
    }
    if e.session == "(no sessions)" {
        *flash = Some(format!("server '{}' has no sessions", e.server));
        return;
    }
    let default = format!(
        "{}-{}.ansi",
        sanitize_filename(&e.server),
        sanitize_filename(&e.session)
    );
    let Some((path, _)) = name_prompt(
        "lrmux — capture pane",
        "Save to",
        &default,
        "Enter=save (.ansi .html .md .txt pick the format)  Esc=cancel",
        None,
    ) else {
        return;
    };
    let format = capture_format_for_path(&path);
    match super::capture_pane(
        &e.server,
        e.tcp.as_deref(),
        Some(e.session.clone()),
        None,
        None,
        None,
        format.as_u8(),
        true,
        crate::cmd::CaptureOpts::default(),
    ) {
        Ok(content) => match std::fs::write(&path, &content) {
            Ok(()) => *flash = Some(format!("saved {} bytes → {path}", content.len())),
            Err(err) => *flash = Some(format!("write {path}: {err}")),
        },
        Err(err) => *flash = Some(format!("capture: {err}")),
    }
}

/// `V` — show the pane's live content in a scrollable popup without
/// attaching.
fn view_entry(flash: &mut Option<String>, e: &Entry) {
    if let Some(err) = &e.unreachable {
        *flash = Some(format!("cannot reach {}: {err}", e.server));
        return;
    }
    if e.session == "(no sessions)" {
        *flash = Some(format!("server '{}' has no sessions", e.server));
        return;
    }
    match super::capture_pane(
        &e.server,
        e.tcp.as_deref(),
        Some(e.session.clone()),
        None,
        None,
        None,
        crate::server::CaptureFormat::Ansi.as_u8(),
        true,
        crate::cmd::CaptureOpts::default(),
    ) {
        Ok(content) => {
            let title = format!("{} — {}", e.session_cell(), e.status_label());
            let _ = view_popup(&title, &content);
        }
        Err(err) => *flash = Some(format!("capture: {err}")),
    }
}

fn capture_format_for_path(path: &str) -> crate::server::CaptureFormat {
    match std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("ansi") => crate::server::CaptureFormat::Ansi,
        Some("html") | Some("htm") => crate::server::CaptureFormat::Html,
        Some("md") | Some("markdown") => crate::server::CaptureFormat::Markdown,
        _ => crate::server::CaptureFormat::Ascii,
    }
}

fn sanitize_filename(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Fullscreen scrollable viewer for an ANSI capture. j/k/↑↓ scroll,
/// d/u half-page, g/G ends, q/Esc/Enter close.
fn view_popup(title: &str, content: &str) -> io::Result<()> {
    let (rows, cols) = terminal::get_size();
    let lines: Vec<&str> = content.lines().collect();
    let view_rows = (rows as usize).saturating_sub(3);
    let mut scroll = 0usize;
    let mut stdout = client_stdout();
    let max_scroll = lines.len().saturating_sub(view_rows);
    loop {
        write!(stdout, "\x1b[2J\x1b[H")?;
        write!(stdout, "\x1b[1m{title}\x1b[0m\r\n")?;
        write!(stdout, "\x1b[90m{}\x1b[0m\r\n", "─".repeat(cols as usize))?;
        for line in lines.iter().skip(scroll).take(view_rows) {
            write!(stdout, "{}\x1b[0m\r\n", truncate_ansi(line, cols as usize))?;
        }
        let pos = if max_scroll == 0 {
            "all".to_string()
        } else {
            format!(
                "{}/{}",
                scroll + view_rows.min(lines.len() - scroll),
                lines.len()
            )
        };
        write!(
            stdout,
            "\x1b[90mj/k/↑↓ scroll  d/u half-page  g/G top/end  q/Esc close   {pos}\x1b[0m"
        )?;
        stdout.flush()?;

        let mut buf = [0u8; 1];
        let n = unsafe { libc::read(io::stdin().as_raw_fd(), buf.as_mut_ptr() as *mut _, 1) };
        if n <= 0 {
            return Ok(());
        }
        match buf[0] {
            b'q' | 0x03 | b'\r' | b'\n' => return Ok(()),
            b'j' => scroll = (scroll + 1).min(max_scroll),
            b'k' => scroll = scroll.saturating_sub(1),
            b'd' => scroll = (scroll + view_rows / 2).min(max_scroll),
            b'u' => scroll = scroll.saturating_sub(view_rows / 2),
            b'g' => scroll = 0,
            b'G' => scroll = max_scroll,
            0x1b => {
                let mut seq = [0u8; 2];
                let n2 =
                    unsafe { libc::read(io::stdin().as_raw_fd(), seq.as_mut_ptr() as *mut _, 2) };
                if n2 == 2 && seq[0] == b'[' {
                    match seq[1] {
                        b'A' => scroll = scroll.saturating_sub(1),
                        b'B' => scroll = (scroll + 1).min(max_scroll),
                        b'5' | b'6' => {
                            // PageUp/PageDown: trailing '~'
                            let mut t = [0u8; 1];
                            let _ = unsafe {
                                libc::read(io::stdin().as_raw_fd(), t.as_mut_ptr() as *mut _, 1)
                            };
                            if seq[1] == b'5' {
                                scroll = scroll.saturating_sub(view_rows);
                            } else {
                                scroll = (scroll + view_rows).min(max_scroll);
                            }
                        }
                        _ => {}
                    }
                } else {
                    return Ok(());
                }
            }
            _ => {}
        }
    }
}

/// Truncate a line that may contain ANSI escapes to `width` visible
/// characters, copying escape sequences verbatim and always ending
/// with a reset (caller appends one too — belt and suspenders).
fn truncate_ansi(line: &str, width: usize) -> String {
    let cs: Vec<char> = line.chars().collect();
    let mut out = String::new();
    let mut vis = 0usize;
    let mut i = 0;
    while i < cs.len() {
        let c = cs[i];
        i += 1;
        if c != '\x1b' {
            if vis >= width {
                break;
            }
            out.push(c);
            vis += 1;
            continue;
        }
        out.push('\x1b');
        match cs.get(i).copied() {
            Some('[') => {
                out.push('[');
                i += 1;
                // CSI: copy until the final byte (@..=~).
                while i < cs.len() {
                    let c2 = cs[i];
                    out.push(c2);
                    i += 1;
                    if ('@'..='~').contains(&c2) {
                        break;
                    }
                }
            }
            Some(']') => {
                out.push(']');
                i += 1;
                // OSC: copy until BEL or ST.
                while i < cs.len() {
                    let c2 = cs[i];
                    out.push(c2);
                    i += 1;
                    if c2 == '\x07' {
                        break;
                    }
                    if c2 == '\x1b' && cs.get(i) == Some(&'\\') {
                        out.push('\\');
                        i += 1;
                        break;
                    }
                }
            }
            Some(other) => {
                out.push(other);
                i += 1;
            }
            None => break,
        }
    }
    out
}

/// Simple subsequence fuzzy match: each char of `query` must appear in `text` in order.
fn fuzzy_match(text: &str, query: &str) -> bool {
    let mut chars = text.chars();
    for qc in query.chars() {
        if !chars.any(|c| c.eq_ignore_ascii_case(&qc)) {
            return false;
        }
    }
    true
}
