// Protocol: client↔server message protocol (encode/decode).
//
// Wire format: [4 bytes length (u32 LE)] [1 byte type] [payload]
// Length = 1 (type) + payload length.

use std::io::{self, Read, Write};
use std::sync::OnceLock;

use crate::grid::{Attr, Cell, Color};

// ── Protocol version ────────────────────────────────────────────────
//
// Docker-style version negotiation: the client advertises a supported
// range in Identify/IdentifyControl, the server replies with the
// negotiated version in IdentifyAck (`min(client_max, server_max)` when
// it satisfies both minimums). Peers that send no version fields are
// assumed to speak PROTO_LEGACY.
//
// INVARIANT: the first-flight handshake messages (Identify,
// IdentifyControl, IdentifyAck) may only ever grow by appending
// optional trailing fields — changing their existing layout would break
// version negotiation itself. Lightweight probe messages (bare
// ListSessions/KillServer without an Identify) cannot negotiate and
// must stay wire-stable.

/// Oldest wire protocol version this build can still speak.
pub const PROTO_MIN: u16 = 1;
/// Newest wire protocol version this build speaks. Bump when the wire
/// format changes in a way trailing optional fields can't cover.
pub const PROTO_MAX: u16 = 7;
/// Version assumed for peers that send no proto fields
/// (pre-versioning builds).
pub const PROTO_LEGACY: u16 = 1;
/// First version that speaks application-level Ping/Pong keepalive.
pub const PROTO_KEEPALIVE: u16 = 2;
/// First version with combining-mark cells + Kitty GraphicsTransmit.
pub const PROTO_GRAPHICS: u16 = 3;
/// First version with outer-TTY pixel geometry (`TermPixelGeometry`) for
/// XTWINOPS 14t/16t answers (terminal-browser cell sizing).
pub const PROTO_PIXEL_GEO: u16 = 4;
/// First version with pull/credit graphics (`GraphicsReady` / `GraphicsWant`)
/// so huge frames (TB RGBA) are paced by the client instead of push+drop.
pub const PROTO_GRAPHICS_PULL: u16 = 5;
/// First version that reports the focused pane's Kitty keyboard flags
/// (`KeyboardFlags`) so the client can enable the same mode on the outer TTY.
pub const PROTO_KITTY_KEYS: u16 = 6;
/// First version with stable window/pane ids on capture/send and
/// `ListWindows` / `WindowTree` (proto ≥ 7).
pub const PROTO_PANE_IDS: u16 = 7;

thread_local! {
    /// When encoding/decoding grid cells, include combining-mark trailer
    /// (proto ≥ [`PROTO_GRAPHICS`]).
    static CELL_MARKS: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Run `f` with cell mark encoding matching `proto`.
pub fn with_cell_marks<R>(proto: u16, f: impl FnOnce() -> R) -> R {
    CELL_MARKS.with(|c| {
        let prev = c.replace(proto >= PROTO_GRAPHICS);
        let out = f();
        c.set(prev);
        out
    })
}

fn cell_marks_enabled() -> bool {
    CELL_MARKS.with(|c| c.get())
}

/// A peer's advertised protocol-version range (inclusive).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtoRange {
    pub min: u16,
    pub max: u16,
}

impl ProtoRange {
    /// Range attributed to pre-versioning peers and to non-hello
    /// messages (probe clients never negotiate).
    pub const LEGACY: ProtoRange = ProtoRange {
        min: PROTO_LEGACY,
        max: PROTO_LEGACY,
    };
}

/// Highest protocol version two ranges have in common: the smaller max,
/// provided it satisfies both minimums. `None` = no common version.
pub fn negotiate_range(a: ProtoRange, b: ProtoRange) -> Option<u16> {
    let v = a.max.min(b.max);
    (v >= a.min.max(b.min)).then_some(v)
}

/// This build's advertised protocol range. `LRMUX_PROTO_MIN` /
/// `LRMUX_PROTO_MAX` env vars clamp it (test/debug escape hatch, like
/// Docker's DOCKER_API_VERSION); values outside the compiled range are
/// ignored.
pub fn proto_range() -> ProtoRange {
    static RANGE: OnceLock<ProtoRange> = OnceLock::new();
    *RANGE.get_or_init(|| {
        let parse = |key: &str, default: u16| -> u16 {
            std::env::var(key)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        };
        let min = parse("LRMUX_PROTO_MIN", PROTO_MIN).clamp(PROTO_MIN, PROTO_MAX);
        let max = parse("LRMUX_PROTO_MAX", PROTO_MAX).clamp(min, PROTO_MAX);
        ProtoRange { min, max }
    })
}

/// Write the protocol range trailer appended to Identify/IdentifyControl.
fn push_proto_range(payload: &mut Vec<u8>) {
    let range = proto_range();
    payload.extend_from_slice(&range.min.to_le_bytes());
    payload.extend_from_slice(&range.max.to_le_bytes());
}

/// One pane in a [`WindowTree`] response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowTreePane {
    pub id: u32,
    pub index: u16,
    pub cols: u16,
    pub rows: u16,
    pub active: bool,
    pub exited: bool,
    /// Foreground command (`zsh`, `vim`, …), or empty when unknown.
    pub command: String,
}

/// One window in a [`WindowTree`] response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowTreeWindow {
    pub id: u32,
    pub index: u16,
    pub name: String,
    pub cols: u16,
    pub rows: u16,
    pub zoomed: bool,
    pub activity: bool,
    /// True when an attached client is viewing this window.
    pub viewed: bool,
    pub panes: Vec<WindowTreePane>,
}

/// One session in a [`WindowTree`] response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowTreeSession {
    pub id: u32,
    pub name: String,
    pub windows: Vec<WindowTreeWindow>,
}

/// One live attachment reported in a `SessionList` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionAttachment {
    /// Client origin: hostname, peer IP, or `local` for Unix sockets.
    pub origin: String,
    /// True when this is a tmux control-mode (`-CC`) client.
    pub is_control: bool,
}

/// Metadata for one session in a `SessionList` response.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub name: String,
    /// Number of attached clients (TUI + long-lived `-CC`).
    pub attached: u16,
    /// Unix epoch seconds when the session was created.
    pub created: u64,
    /// Unix epoch seconds of the last PTY output in any window.
    pub last_activity: u64,
    /// True if any window has output the user may not have seen.
    pub has_activity: bool,
    /// Per-client attachment descriptors for display (`attached@host -CC`).
    pub attachments: Vec<SessionAttachment>,
}

impl SessionInfo {
    /// Human-readable attach status for `ls` / selector / discover.
    ///
    /// Examples: `detached`, `attached@local`, `attached@mbp -CC`,
    /// `attached@local, 10.0.0.5 -CC`, `attached@a, b, c +2`.
    pub fn status_label(&self) -> String {
        if self.attachments.is_empty() {
            return "detached".to_string();
        }
        const CAP: usize = 3;
        let parts: Vec<String> = self
            .attachments
            .iter()
            .take(CAP)
            .map(|a| {
                if a.is_control {
                    format!("{} -CC", a.origin)
                } else {
                    a.origin.clone()
                }
            })
            .collect();
        let mut label = format!("attached@{}", parts.join(", "));
        let extra = self.attachments.len().saturating_sub(CAP);
        if extra > 0 {
            label.push_str(&format!(" +{extra}"));
        }
        label
    }
}

/// One peer in a `PeerList` response — a flattened view of the
/// directory's cache entry.
#[derive(Debug, Clone)]
pub struct PeerInfo {
    /// Stable UUID (empty for v1-only peers that never sent one).
    pub server_id: String,
    pub name: String,
    /// "host:port" connect string for the peer's TCP listener.
    pub addr: String,
    pub tls: bool,
    pub fingerprint: String,
    /// "announced" | "verified" | "stale"
    pub state: String,
    /// The directory could authenticate to this peer with our PSK.
    pub psk_ok: bool,
    /// Session names from the last verified poll.
    pub sessions: Vec<String>,
}

// ── Message types ───────────────────────────────────────────────────

/// Client → Server messages.
#[derive(Debug)]
pub enum ClientMsg {
    /// Initial handshake: client terminal size.
    /// `attach: false` for CLI commands (no snapshot needed).
    /// `auth_token` is required on TCP when the server has one configured;
    /// ignored for Unix-socket clients.
    /// On the wire the encoder appends the client's protocol-version
    /// range after `env` (see the "Protocol version" section).
    Identify {
        rows: u16,
        cols: u16,
        attach: bool,
        auth_token: String,
        /// Terminal-identity vars from the attaching client's env
        /// (COLORTERM, TERM_PROGRAM, …). The server applies them so
        /// panes spawned later inherit the freshest terminal identity —
        /// tmux's `update-environment` equivalent. Empty for probes.
        env: Vec<(String, String)>,
    },
    /// Raw keystrokes from the client's stdin → forward to PTY.
    PaneInput { data: Vec<u8> },
    /// Client terminal resized.
    Resize { rows: u16, cols: u16 },
    /// Client disconnecting.
    Detach,
    /// Create a new window.
    NewWindow,
    /// Switch to next window.
    NextWindow,
    /// Switch to previous window.
    PrevWindow,
    /// Select window by index.
    SelectWindow { index: u8 },
    /// Kill the active pane/window.
    KillPane,
    /// Create a new session and switch to it. Optional name, optional CWD.
    NewSession {
        name: Option<String>,
        cwd: Option<String>,
        command: Option<String>,
    },
    /// Switch to next session.
    NextSession,
    /// Switch to previous session.
    PrevSession,
    /// Select a session by name.
    SelectSession { name: String },
    /// Kill the current session (and all its windows).
    KillSession,
    /// Rename the current session.
    RenameSession { name: String },
    /// Request list of sessions on this server (for the selector).
    ListSessions,
    /// Kill the server entirely (used by `lrmux kill-server`).
    KillServer,
    /// Create a new window in a specific session (CLI: new-window).
    /// If session is None, uses the first session.
    /// If command is None, spawns the default shell.
    NewWindowIn {
        session: Option<String>,
        command: Option<String>,
    },
    /// Capture the content of a specific window (CLI: capture-window).
    /// If session is None, uses the first session.
    /// If window is None, uses the active window.
    /// `format`: 0=ascii, 1=ansi, 2=html, 3=markdown.
    /// `colors`: include fg/bg/attrs when the format supports them.
    /// Optional `term_fg` / `term_bg` override the pane's cached defaults.
    /// Prefer leaving these unset so HTML uses the captured pane's palette.
    /// History/header options trail the palette block so older peers ignore them.
    /// `history_mode`: 0 = visible only, 1 = line range over scrollback+grid.
    /// `line_start`/`line_end`: tmux `-S`/`-E` (`i32::MIN`/`MAX` = `-`).
    CaptureWindow {
        session: Option<String>,
        window: Option<u8>,
        format: u8,
        colors: bool,
        term_fg: Option<(u8, u8, u8)>,
        term_bg: Option<(u8, u8, u8)>,
        history_mode: u8,
        line_start: i32,
        line_end: i32,
        include_headers: bool,
        /// Stable window id (`@N`). Proto ≥ [`PROTO_PANE_IDS`]. Wins over `window`.
        window_id: Option<u32>,
        /// Stable pane id (`%N`). Proto ≥ [`PROTO_PANE_IDS`]. Selects that pane.
        pane_id: Option<u32>,
    },
    /// Send keys to a specific window's PTY (CLI: send-keys).
    /// If session is None, uses the first session.
    /// If window is None, uses the active window.
    SendKeys {
        session: Option<String>,
        window: Option<u8>,
        keys: Vec<u8>,
        /// Stable window id (`@N`). Proto ≥ [`PROTO_PANE_IDS`].
        window_id: Option<u32>,
        /// Stable pane id (`%N`). Proto ≥ [`PROTO_PANE_IDS`].
        pane_id: Option<u32>,
    },
    /// Inject synthetic input events into a window's PTY (CLI: send-event).
    /// Mouse reports are encoded server-side in the pane's negotiated
    /// format (X10/UTF-8/SGR). If session is None, uses the first session.
    /// If window is None, uses the active window.
    SendEvent {
        session: Option<String>,
        window: Option<u8>,
        events: Vec<InputEvent>,
        /// Stable window id (`@N`). Proto ≥ [`PROTO_PANE_IDS`].
        window_id: Option<u32>,
        /// Stable pane id (`%N`). Proto ≥ [`PROTO_PANE_IDS`].
        pane_id: Option<u32>,
    },
    /// List sessions, windows, and panes with stable ids (CLI: list-windows).
    /// `session` filters by name or `$id`. None lists every session.
    ListWindows { session: Option<String> },
    /// Request the server's in-memory ring log.
    GetLog,
    /// Control mode client identifies itself.
    /// The server will send text notifications instead of grid updates.
    /// `attach` is true for a long-lived `-CC` session (iTerm); false for
    /// short-lived CLI/tmux-shim command connections.
    /// `hostname` is optional client-reported identity for session lists.
    IdentifyControl {
        rows: u16,
        cols: u16,
        auth_token: String,
        hostname: String,
        attach: bool,
    },
    /// Control mode client sends a tmux-style command line.
    /// The server parses it using the cmd module and executes it.
    ControlCommand { line: String },
    /// Request a fresh grid snapshot from the server.
    Refresh,
    /// Reply to a proxied OSC 10/11 color query (bytes from the real TTY).
    TermOscReply { pane_id: u32, data: Vec<u8> },
    /// Attached client's own default fg/bg (probed via OSC 10/11 on attach).
    /// Used so HTML capture has a page background even before vim asks.
    TermPalette {
        fg: Option<(u8, u8, u8)>,
        bg: Option<(u8, u8, u8)>,
    },
    /// Outer TTY pixel geometry from CSI 14t/16t (proto ≥ [`PROTO_PIXEL_GEO`]).
    /// Server answers pane XTWINOPS queries from this cache.
    TermPixelGeometry {
        cell_w: u16,
        cell_h: u16,
        win_w: u16,
        win_h: u16,
    },
    /// Set / replace the server PSK (hot-apply + persist). Scaffolding for
    /// in-session network setup; fullscreen config editor comes later.
    SetPsk { psk: String },
    /// Request the peer table from a directory node (SessionManager).
    /// Requires an authenticated connection.
    ListPeers,
    /// Register this server with a directory node. Peers announce over
    /// UDP too, but registration works where broadcast can't reach.
    Register {
        server_id: String,
        name: String,
        tcp_port: u16,
        tls: bool,
        fingerprint: String,
    },
    /// Ask this node to open a raw byte pipe to `addr` (a peer's
    /// host:port). After RelayAck{ok} the connection carries opaque
    /// bytes — the client typically runs a fresh TLS + Identify to the
    /// target through it. Requires an authenticated connection and
    /// relay enabled on the node.
    RelayOpen { addr: String },
    /// Split the active pane. `dir`: 0 = top/bottom (`SplitDir::Vertical`),
    /// 1 = left/right (`SplitDir::Horizontal`).
    SplitPane { dir: u8 },
    /// Focus the next pane in the active window (wrap).
    FocusNext,
    /// Focus the previous pane in the active window (wrap).
    FocusPrev,
    /// Focus the adjacent pane. `dir`: 0=up, 1=down, 2=left, 3=right.
    FocusDir { dir: u8 },
    /// Toggle zoom on the active pane (no-op with a single pane).
    ToggleZoom,
    /// Cycle the window layout (even-horizontal → even-vertical → tiled → …).
    NextLayout,
    /// Focus pane by id (display-panes / click).
    FocusPane { pane_id: u32 },
    /// Keepalive probe (proto ≥ [`PROTO_KEEPALIVE`]). Peer replies with Pong.
    Ping,
    /// Keepalive reply to a server Ping.
    Pong,
    /// Client finished (or can accept) a graphics frame and returns credit
    /// (proto ≥ [`PROTO_GRAPHICS_PULL`]). `image_id == 0` means “any / latest
    /// for this pane”. Server may reply with another `GraphicsTransmit`.
    GraphicsWant { pane_id: u32, image_id: u32 },
}

/// Geometry of one pane inside a window (cells, origin top-left).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneRect {
    pub pane_id: u32,
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
}

/// Server → Client messages.
#[derive(Debug)]
pub enum ServerMsg {
    /// Acknowledge identify, send initial grid dimensions, version, and address.
    /// `proto` is the negotiated protocol version and `proto_min`/`proto_max`
    /// the server's supported range (see the "Protocol version" section);
    /// absent on pre-versioning servers → PROTO_LEGACY.
    IdentifyAck {
        rows: u16,
        cols: u16,
        version: String,
        address: String,
        proto: u16,
        proto_min: u16,
        proto_max: u16,
    },
    /// Full grid snapshot (sent on first connect, window switch, or after resize).
    /// With multi-pane, one snapshot is sent per pane after [`WindowLayout`].
    GridSnapshot {
        rows: u16,
        cols: u16,
        cells: Vec<Cell>,
        cursor_row: u16,
        cursor_col: u16,
        cursor_visible: bool,
        /// Packed mouse state (`Grid::mouse_flags`). Missing on messages
        /// from an older server (pre-mouse): decode as 0.
        mouse_flags: u8,
        /// Pane this snapshot belongs to. `None` = legacy single-pane
        /// (entire window). Present on multi-pane-capable servers.
        pane_id: Option<u32>,
    },
    /// Dirty rows update (sent after PTY output is parsed into the grid).
    GridUpdate {
        dirty: Vec<(u16, Vec<Cell>)>,
        cursor_row: u16,
        cursor_col: u16,
        cursor_visible: bool,
        /// Packed mouse state (`Grid::mouse_flags`). Missing on messages
        /// from an older server: decode as 0.
        mouse_flags: u8,
        /// Pane this update belongs to. `None` = legacy / sole pane.
        pane_id: Option<u32>,
    },
    /// Scrollback rows that scrolled off the top since the last update.
    /// Sent before GridUpdate so the client can push them to scrollback.
    ScrollbackUpdate {
        rows: Vec<Vec<Cell>>,
        /// True when this is a history replay after a GridSnapshot (window
        /// switch / attach); false for live scroll lines. The client uses
        /// it to decide whether to scroll the host terminal.
        replay: bool,
        /// Pane this history belongs to. `None` = legacy / sole pane.
        pane_id: Option<u32>,
    },
    /// Window geometry + per-pane rectangles + focused pane.
    /// Sent before a burst of per-pane [`GridSnapshot`]s whenever the
    /// layout or focus changes.
    WindowLayout {
        rows: u16,
        cols: u16,
        active_pane: u32,
        panes: Vec<PaneRect>,
        /// Active pane fills the window; omitted/0 from older servers = false.
        zoomed: bool,
    },
    /// Child process exited.
    PaneExit { code: u8 },
    /// Error message.
    Error { msg: String },
    /// Status bar content (session name, window list, active window, session count).
    StatusBarUpdate {
        session: String,
        windows: Vec<String>,
        active: u16,
        session_count: u16,
        high_output: bool,
        /// Server name. Empty on messages from an older server.
        server: String,
        /// Per-window pending-activity flags (same length as `windows`).
        /// Empty on messages from an older server.
        activity: Vec<bool>,
        /// Per-window "pane wants mouse" flags (same length as `windows`).
        /// Empty on messages from an older server.
        mouse: Vec<bool>,
    },
    /// List of sessions + server address (response to ListSessions).
    SessionList {
        sessions: Vec<SessionInfo>,
        address: String,
    },
    /// Captured window content (response to CaptureWindow).
    WindowCapture { content: String },
    /// Server ring log (response to GetLog).
    LogContent { lines: Vec<String> },
    /// Control mode notification: a text line to print to the control client's stdout.
    /// Format: "%window-add @1", "%output %0 hello", "%session-changed $1 name", etc.
    ControlNotify { line: String },
    /// Ask the client to query its real TTY for OSC 10/11 and reply with
    /// `TermOscReply` (so we don't invent palette colors).
    TermOscQuery {
        pane_id: u32,
        code: u8,
        bell_terminated: bool,
    },
    /// Acknowledge SetPsk (PSK was applied on the server).
    PskUpdated,
    /// Peer table (response to ListPeers).
    PeerList { peers: Vec<PeerInfo> },
    /// Acknowledge Register (response to Register).
    RegisterAck { ok: bool, reason: String },
    /// Acknowledge RelayOpen. On `ok` the connection becomes a raw byte
    /// pipe to the requested address — no more framed messages.
    RelayAck { ok: bool, reason: String },
    /// Acknowledge SendKeys — `ok=false` when the target session/window
    /// did not resolve or the PTY write failed (`reason` explains).
    /// Missing from older servers; clients should bound the wait.
    SendKeysAck { ok: bool, reason: String },
    /// Acknowledge SendEvent — same contract as SendKeysAck.
    /// Missing from older servers; clients should bound the wait.
    SendEventAck { ok: bool, reason: String },
    /// Kitty image blob for a pane (proto ≥ [`PROTO_GRAPHICS`]).
    GraphicsTransmit {
        pane_id: u32,
        image_id: u32,
        width: u32,
        height: u32,
        format: u8,
        zlib: bool,
        place_cols: u32,
        place_rows: u32,
        data: Vec<u8>,
    },
    /// Delete a Kitty image (proto ≥ [`PROTO_GRAPHICS`]).
    GraphicsDelete { pane_id: u32, image_id: u32 },
    /// Newer image available but not pushed (proto ≥ [`PROTO_GRAPHICS_PULL`]).
    /// No blob — client sends `GraphicsWant` when it has credit.
    GraphicsReady {
        pane_id: u32,
        image_id: u32,
        width: u32,
        height: u32,
        format: u8,
        zlib: bool,
        place_cols: u32,
        place_rows: u32,
        bytes: u32,
        fingerprint: u64,
    },
    /// Keepalive probe (proto ≥ [`PROTO_KEEPALIVE`]). Peer replies with Pong.
    Ping,
    /// Keepalive reply to a client Ping.
    Pong,
    /// Focused pane's Kitty keyboard flags (proto ≥ [`PROTO_KITTY_KEYS`]).
    /// The client applies `CSI = flags u` on the outer terminal so chords
    /// with no legacy byte (Ctrl-., Ctrl-], …) reach the pane.
    KeyboardFlags { flags: u16 },
    /// Ordered session/window/pane tree (response to ListWindows, proto ≥ [`PROTO_PANE_IDS`]).
    WindowTree { sessions: Vec<WindowTreeSession> },
}

/// A synthetic input event carried by `ClientMsg::SendEvent`.
/// `kind` selects the encoding on the server:
///   EV_MOUSE (0)     — mouse report; `cb` is the X10/SGR button byte
///                      (button | shift<<2 | alt<<3 | ctrl<<4 | motion<<5 |
///                      wheel<<6), `x`/`y` are 1-based (0 = pane cursor),
///                      `release` picks the SGR 'm' terminator.
///   EV_FOCUS_IN (1)  — focus gained report (ESC [ I); cb/x/y unused.
///   EV_FOCUS_OUT (2) — focus lost report (ESC [ O); cb/x/y unused.
pub const EV_MOUSE: u8 = 0;
pub const EV_FOCUS_IN: u8 = 1;
pub const EV_FOCUS_OUT: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputEvent {
    pub kind: u8,
    pub cb: u8,
    pub x: u16,
    pub y: u16,
    pub release: bool,
}

// ── Type tags ───────────────────────────────────────────────────────

const C_IDENTIFY: u8 = 0x01;
const C_PANE_INPUT: u8 = 0x02;
const C_RESIZE: u8 = 0x03;
const C_DETACH: u8 = 0x04;
const C_NEW_WINDOW: u8 = 0x05;
const C_NEXT_WINDOW: u8 = 0x06;
const C_PREV_WINDOW: u8 = 0x07;
const C_SELECT_WINDOW: u8 = 0x08;
const C_KILL_PANE: u8 = 0x09;
const C_NEW_SESSION: u8 = 0x0a;
const C_NEXT_SESSION: u8 = 0x0b;
const C_PREV_SESSION: u8 = 0x0c;
const C_SELECT_SESSION: u8 = 0x0f;
const C_KILL_SESSION: u8 = 0x0e;
const C_LIST_SESSIONS: u8 = 0x0d;
const C_KILL_SERVER: u8 = 0x10;
const C_RENAME_SESSION: u8 = 0x11;
const C_NEW_WINDOW_IN: u8 = 0x12;
const C_CAPTURE_WINDOW: u8 = 0x13;
const C_SEND_KEYS: u8 = 0x14;
const C_GET_LOG: u8 = 0x15;
const C_IDENTIFY_CONTROL: u8 = 0x16;
const C_CONTROL_COMMAND: u8 = 0x17;
const C_REFRESH: u8 = 0x18;
const C_TERM_OSC_REPLY: u8 = 0x19;
const C_TERM_PALETTE: u8 = 0x1a;
const C_SET_PSK: u8 = 0x1b;
const C_LIST_PEERS: u8 = 0x1c;
const C_REGISTER: u8 = 0x1d;
const C_RELAY_OPEN: u8 = 0x1e;
const C_SEND_EVENT: u8 = 0x1f;
const C_SPLIT_PANE: u8 = 0x20;
const C_FOCUS_NEXT: u8 = 0x21;
const C_FOCUS_PREV: u8 = 0x22;
const C_FOCUS_DIR: u8 = 0x23;
const C_TOGGLE_ZOOM: u8 = 0x24;
const C_NEXT_LAYOUT: u8 = 0x25;
const C_FOCUS_PANE: u8 = 0x26;
const C_PING: u8 = 0x27;
const C_PONG: u8 = 0x28;
const C_TERM_PIXEL_GEO: u8 = 0x29;
const C_GRAPHICS_WANT: u8 = 0x2a;
const C_LIST_WINDOWS: u8 = 0x2b;

const S_IDENTIFY_ACK: u8 = 0x10;
const S_GRID_SNAPSHOT: u8 = 0x11;
const S_GRID_UPDATE: u8 = 0x12;
const S_SCROLLBACK_UPDATE: u8 = 0x17;
const S_PANE_EXIT: u8 = 0x13;
const S_ERROR: u8 = 0x14;
const S_STATUS_BAR: u8 = 0x15;
const S_SESSION_LIST: u8 = 0x16;
const S_WINDOW_CAPTURE: u8 = 0x18;
const S_LOG_CONTENT: u8 = 0x19;
const S_CONTROL_NOTIFY: u8 = 0x1a;
const S_TERM_OSC_QUERY: u8 = 0x1b;
const S_PSK_UPDATED: u8 = 0x1c;
const S_PEER_LIST: u8 = 0x1d;
const S_REGISTER_ACK: u8 = 0x1e;
const S_RELAY_ACK: u8 = 0x1f;
const S_SEND_KEYS_ACK: u8 = 0x20;
const S_SEND_EVENT_ACK: u8 = 0x21;
const S_WINDOW_LAYOUT: u8 = 0x22;
const S_PING: u8 = 0x23;
const S_PONG: u8 = 0x24;
const S_GRAPHICS_TRANSMIT: u8 = 0x25;
const S_GRAPHICS_DELETE: u8 = 0x26;
const S_GRAPHICS_READY: u8 = 0x27;
const S_KEYBOARD_FLAGS: u8 = 0x28;
const S_WINDOW_TREE: u8 = 0x29;

// ── Encode ──────────────────────────────────────────────────────────

/// Encode a client message into a byte buffer.
pub fn encode_client(msg: &ClientMsg) -> Vec<u8> {
    let mut payload = Vec::new();
    match msg {
        ClientMsg::Identify {
            rows,
            cols,
            attach,
            auth_token,
            env,
        } => {
            payload.push(C_IDENTIFY);
            payload.extend_from_slice(&rows.to_le_bytes());
            payload.extend_from_slice(&cols.to_le_bytes());
            payload.push(if *attach { 1 } else { 0 });
            payload.extend_from_slice(&(auth_token.len() as u32).to_le_bytes());
            payload.extend_from_slice(auth_token.as_bytes());
            payload.extend_from_slice(&(env.len() as u32).to_le_bytes());
            for (k, v) in env {
                payload.extend_from_slice(&(k.len() as u32).to_le_bytes());
                payload.extend_from_slice(k.as_bytes());
                payload.extend_from_slice(&(v.len() as u32).to_le_bytes());
                payload.extend_from_slice(v.as_bytes());
            }
            // Trailing protocol-version range — ignored by older servers.
            push_proto_range(&mut payload);
        }
        ClientMsg::PaneInput { data } => {
            payload.push(C_PANE_INPUT);
            payload.extend_from_slice(data);
        }
        ClientMsg::Resize { rows, cols } => {
            payload.push(C_RESIZE);
            payload.extend_from_slice(&rows.to_le_bytes());
            payload.extend_from_slice(&cols.to_le_bytes());
        }
        ClientMsg::Detach => {
            payload.push(C_DETACH);
        }
        ClientMsg::NewWindow => {
            payload.push(C_NEW_WINDOW);
        }
        ClientMsg::NextWindow => {
            payload.push(C_NEXT_WINDOW);
        }
        ClientMsg::PrevWindow => {
            payload.push(C_PREV_WINDOW);
        }
        ClientMsg::SelectWindow { index } => {
            payload.push(C_SELECT_WINDOW);
            payload.push(*index);
        }
        ClientMsg::KillPane => {
            payload.push(C_KILL_PANE);
        }
        ClientMsg::NewSession { name, cwd, command } => {
            payload.push(C_NEW_SESSION);
            match name {
                Some(n) => {
                    payload.push(1);
                    payload.extend_from_slice(&(n.len() as u32).to_le_bytes());
                    payload.extend_from_slice(n.as_bytes());
                }
                None => payload.push(0),
            }
            match cwd {
                Some(c) => {
                    payload.push(1);
                    payload.extend_from_slice(&(c.len() as u32).to_le_bytes());
                    payload.extend_from_slice(c.as_bytes());
                }
                None => payload.push(0),
            }
            match command {
                Some(c) => {
                    payload.push(1);
                    payload.extend_from_slice(&(c.len() as u32).to_le_bytes());
                    payload.extend_from_slice(c.as_bytes());
                }
                None => payload.push(0),
            }
        }
        ClientMsg::NextSession => {
            payload.push(C_NEXT_SESSION);
        }
        ClientMsg::PrevSession => {
            payload.push(C_PREV_SESSION);
        }
        ClientMsg::SelectSession { name } => {
            payload.push(C_SELECT_SESSION);
            payload.extend_from_slice(&(name.len() as u32).to_le_bytes());
            payload.extend_from_slice(name.as_bytes());
        }
        ClientMsg::KillSession => {
            payload.push(C_KILL_SESSION);
        }
        ClientMsg::RenameSession { name } => {
            payload.push(C_RENAME_SESSION);
            payload.extend_from_slice(&(name.len() as u32).to_le_bytes());
            payload.extend_from_slice(name.as_bytes());
        }
        ClientMsg::ListSessions => {
            payload.push(C_LIST_SESSIONS);
        }
        ClientMsg::KillServer => {
            payload.push(C_KILL_SERVER);
        }
        ClientMsg::NewWindowIn { session, command } => {
            payload.push(C_NEW_WINDOW_IN);
            match session {
                Some(s) => {
                    payload.push(1);
                    payload.extend_from_slice(&(s.len() as u32).to_le_bytes());
                    payload.extend_from_slice(s.as_bytes());
                }
                None => payload.push(0),
            }
            match command {
                Some(c) => {
                    payload.push(1);
                    payload.extend_from_slice(&(c.len() as u32).to_le_bytes());
                    payload.extend_from_slice(c.as_bytes());
                }
                None => payload.push(0),
            }
        }
        ClientMsg::CaptureWindow {
            session,
            window,
            format,
            colors,
            term_fg,
            term_bg,
            history_mode,
            line_start,
            line_end,
            include_headers,
            window_id,
            pane_id,
        } => {
            payload.push(C_CAPTURE_WINDOW);
            match session {
                Some(s) => {
                    payload.push(1);
                    payload.extend_from_slice(&(s.len() as u32).to_le_bytes());
                    payload.extend_from_slice(s.as_bytes());
                }
                None => payload.push(0),
            }
            match window {
                Some(w) => {
                    payload.push(1);
                    payload.push(*w);
                }
                None => payload.push(0),
            }
            payload.push(*format);
            payload.push(if *colors { 1 } else { 0 });
            // Optional outer-TTY palette (older peers ignore/omit trailing bytes).
            if term_fg.is_none() && term_bg.is_none() {
                payload.push(0);
            } else {
                payload.push(1);
                match term_fg {
                    Some((r, g, b)) => {
                        payload.push(1);
                        payload.extend_from_slice(&[*r, *g, *b]);
                    }
                    None => payload.push(0),
                }
                match term_bg {
                    Some((r, g, b)) => {
                        payload.push(1);
                        payload.extend_from_slice(&[*r, *g, *b]);
                    }
                    None => payload.push(0),
                }
            }
            // Trailing capture options (omit when defaults for older servers):
            //   kind 1: full history, no headers (first scrollback commit)
            //   kind 2: flags + start/end i32 (bit0 = headers, bit1 = history range)
            let want_history = *history_mode != 0;
            let want_headers = *include_headers;
            if want_history && !want_headers && *line_start == i32::MIN && *line_end == i32::MAX {
                payload.push(1);
            } else if want_history || want_headers {
                payload.push(2);
                let mut flags = 0u8;
                if want_headers {
                    flags |= 0x01;
                }
                if want_history {
                    flags |= 0x02;
                }
                payload.push(flags);
                payload.extend_from_slice(&line_start.to_le_bytes());
                payload.extend_from_slice(&line_end.to_le_bytes());
            }
            // Kind 3 follows the history trailer so a positional capture
            // stays byte-identical for older servers. Clients must not
            // send kind 3 unless the negotiated proto is ≥ PROTO_PANE_IDS:
            // older decoders treat any unknown non-zero kind as full history.
            if window_id.is_some() || pane_id.is_some() {
                payload.push(3);
                push_stable_ids(&mut payload, *window_id, *pane_id);
            }
        }
        ClientMsg::SendKeys {
            session,
            window,
            keys,
            window_id,
            pane_id,
        } => {
            payload.push(C_SEND_KEYS);
            match session {
                Some(s) => {
                    payload.push(1);
                    payload.extend_from_slice(&(s.len() as u32).to_le_bytes());
                    payload.extend_from_slice(s.as_bytes());
                }
                None => payload.push(0),
            }
            match window {
                Some(w) => {
                    payload.push(1);
                    payload.push(*w);
                }
                None => payload.push(0),
            }
            payload.extend_from_slice(&(keys.len() as u32).to_le_bytes());
            payload.extend_from_slice(keys);
            if window_id.is_some() || pane_id.is_some() {
                push_stable_ids(&mut payload, *window_id, *pane_id);
            }
        }
        ClientMsg::SendEvent {
            session,
            window,
            events,
            window_id,
            pane_id,
        } => {
            payload.push(C_SEND_EVENT);
            match session {
                Some(s) => {
                    payload.push(1);
                    payload.extend_from_slice(&(s.len() as u32).to_le_bytes());
                    payload.extend_from_slice(s.as_bytes());
                }
                None => payload.push(0),
            }
            match window {
                Some(w) => {
                    payload.push(1);
                    payload.push(*w);
                }
                None => payload.push(0),
            }
            payload.push(events.len().min(255) as u8);
            for ev in events.iter().take(255) {
                payload.push(ev.kind);
                payload.push(ev.cb);
                payload.extend_from_slice(&ev.x.to_le_bytes());
                payload.extend_from_slice(&ev.y.to_le_bytes());
                payload.push(if ev.release { 1 } else { 0 });
            }
            if window_id.is_some() || pane_id.is_some() {
                push_stable_ids(&mut payload, *window_id, *pane_id);
            }
        }
        ClientMsg::ListWindows { session } => {
            payload.push(C_LIST_WINDOWS);
            match session {
                Some(s) => {
                    payload.push(1);
                    payload.extend_from_slice(&(s.len() as u32).to_le_bytes());
                    payload.extend_from_slice(s.as_bytes());
                }
                None => payload.push(0),
            }
        }
        ClientMsg::GetLog => {
            payload.push(C_GET_LOG);
        }
        ClientMsg::IdentifyControl {
            rows,
            cols,
            auth_token,
            hostname,
            attach,
        } => {
            payload.push(C_IDENTIFY_CONTROL);
            payload.extend_from_slice(&rows.to_le_bytes());
            payload.extend_from_slice(&cols.to_le_bytes());
            payload.extend_from_slice(&(auth_token.len() as u32).to_le_bytes());
            payload.extend_from_slice(auth_token.as_bytes());
            payload.extend_from_slice(&(hostname.len() as u32).to_le_bytes());
            payload.extend_from_slice(hostname.as_bytes());
            payload.push(if *attach { 1 } else { 0 });
            // Trailing protocol-version range — ignored by older servers.
            push_proto_range(&mut payload);
        }
        ClientMsg::ControlCommand { line } => {
            payload.push(C_CONTROL_COMMAND);
            payload.extend_from_slice(&(line.len() as u32).to_le_bytes());
            payload.extend_from_slice(line.as_bytes());
        }
        ClientMsg::Refresh => {
            payload.push(C_REFRESH);
        }
        ClientMsg::TermOscReply { pane_id, data } => {
            payload.push(C_TERM_OSC_REPLY);
            payload.extend_from_slice(&pane_id.to_le_bytes());
            payload.extend_from_slice(&(data.len() as u32).to_le_bytes());
            payload.extend_from_slice(data);
        }
        ClientMsg::TermPalette { fg, bg } => {
            payload.push(C_TERM_PALETTE);
            match fg {
                Some((r, g, b)) => {
                    payload.push(1);
                    payload.extend_from_slice(&[*r, *g, *b]);
                }
                None => payload.push(0),
            }
            match bg {
                Some((r, g, b)) => {
                    payload.push(1);
                    payload.extend_from_slice(&[*r, *g, *b]);
                }
                None => payload.push(0),
            }
        }
        ClientMsg::SetPsk { psk } => {
            payload.push(C_SET_PSK);
            payload.extend_from_slice(&(psk.len() as u32).to_le_bytes());
            payload.extend_from_slice(psk.as_bytes());
        }
        ClientMsg::ListPeers => {
            payload.push(C_LIST_PEERS);
        }
        ClientMsg::Register {
            server_id,
            name,
            tcp_port,
            tls,
            fingerprint,
        } => {
            payload.push(C_REGISTER);
            payload.extend_from_slice(&(server_id.len() as u32).to_le_bytes());
            payload.extend_from_slice(server_id.as_bytes());
            payload.extend_from_slice(&(name.len() as u32).to_le_bytes());
            payload.extend_from_slice(name.as_bytes());
            payload.extend_from_slice(&tcp_port.to_le_bytes());
            payload.push(if *tls { 1 } else { 0 });
            payload.extend_from_slice(&(fingerprint.len() as u32).to_le_bytes());
            payload.extend_from_slice(fingerprint.as_bytes());
        }
        ClientMsg::RelayOpen { addr } => {
            payload.push(C_RELAY_OPEN);
            payload.extend_from_slice(&(addr.len() as u32).to_le_bytes());
            payload.extend_from_slice(addr.as_bytes());
        }
        ClientMsg::SplitPane { dir } => {
            payload.push(C_SPLIT_PANE);
            payload.push(*dir);
        }
        ClientMsg::FocusNext => {
            payload.push(C_FOCUS_NEXT);
        }
        ClientMsg::FocusPrev => {
            payload.push(C_FOCUS_PREV);
        }
        ClientMsg::FocusDir { dir } => {
            payload.push(C_FOCUS_DIR);
            payload.push(*dir);
        }
        ClientMsg::ToggleZoom => {
            payload.push(C_TOGGLE_ZOOM);
        }
        ClientMsg::NextLayout => {
            payload.push(C_NEXT_LAYOUT);
        }
        ClientMsg::FocusPane { pane_id } => {
            payload.push(C_FOCUS_PANE);
            payload.extend_from_slice(&pane_id.to_le_bytes());
        }
        ClientMsg::Ping => {
            payload.push(C_PING);
        }
        ClientMsg::Pong => {
            payload.push(C_PONG);
        }
        ClientMsg::TermPixelGeometry {
            cell_w,
            cell_h,
            win_w,
            win_h,
        } => {
            payload.push(C_TERM_PIXEL_GEO);
            payload.extend_from_slice(&cell_w.to_le_bytes());
            payload.extend_from_slice(&cell_h.to_le_bytes());
            payload.extend_from_slice(&win_w.to_le_bytes());
            payload.extend_from_slice(&win_h.to_le_bytes());
        }
        ClientMsg::GraphicsWant { pane_id, image_id } => {
            payload.push(C_GRAPHICS_WANT);
            payload.extend_from_slice(&pane_id.to_le_bytes());
            payload.extend_from_slice(&image_id.to_le_bytes());
        }
    }
    frame(payload)
}

/// Encode a server message into a byte buffer.
pub fn encode_server(msg: &ServerMsg) -> Vec<u8> {
    let mut payload = Vec::new();
    match msg {
        ServerMsg::IdentifyAck {
            rows,
            cols,
            version,
            address,
            proto,
            proto_min,
            proto_max,
        } => {
            payload.push(S_IDENTIFY_ACK);
            payload.extend_from_slice(&rows.to_le_bytes());
            payload.extend_from_slice(&cols.to_le_bytes());
            payload.extend_from_slice(&(version.len() as u32).to_le_bytes());
            payload.extend_from_slice(version.as_bytes());
            payload.extend_from_slice(&(address.len() as u32).to_le_bytes());
            payload.extend_from_slice(address.as_bytes());
            // Trailing negotiated protocol version + server range —
            // ignored by older clients.
            payload.extend_from_slice(&proto.to_le_bytes());
            payload.extend_from_slice(&proto_min.to_le_bytes());
            payload.extend_from_slice(&proto_max.to_le_bytes());
        }
        ServerMsg::GridSnapshot {
            rows,
            cols,
            cells,
            cursor_row,
            cursor_col,
            cursor_visible,
            mouse_flags,
            pane_id,
        } => {
            payload.push(S_GRID_SNAPSHOT);
            payload.extend_from_slice(&rows.to_le_bytes());
            payload.extend_from_slice(&cols.to_le_bytes());
            payload.extend_from_slice(&(cells.len() as u32).to_le_bytes());
            for cell in cells {
                encode_cell(&mut payload, cell);
            }
            payload.extend_from_slice(&cursor_row.to_le_bytes());
            payload.extend_from_slice(&cursor_col.to_le_bytes());
            payload.push(*cursor_visible as u8);
            payload.push(*mouse_flags);
            if let Some(pid) = pane_id {
                payload.extend_from_slice(&pid.to_le_bytes());
            }
        }
        ServerMsg::GridUpdate {
            dirty,
            cursor_row,
            cursor_col,
            cursor_visible,
            mouse_flags,
            pane_id,
        } => {
            payload.push(S_GRID_UPDATE);
            payload.extend_from_slice(&(dirty.len() as u32).to_le_bytes());
            for (row, cells) in dirty {
                payload.extend_from_slice(&row.to_le_bytes());
                payload.extend_from_slice(&(cells.len() as u32).to_le_bytes());
                for cell in cells {
                    encode_cell(&mut payload, cell);
                }
            }
            payload.extend_from_slice(&cursor_row.to_le_bytes());
            payload.extend_from_slice(&cursor_col.to_le_bytes());
            payload.push(*cursor_visible as u8);
            payload.push(*mouse_flags);
            if let Some(pid) = pane_id {
                payload.extend_from_slice(&pid.to_le_bytes());
            }
        }
        ServerMsg::ScrollbackUpdate {
            rows,
            replay,
            pane_id,
        } => {
            payload.push(S_SCROLLBACK_UPDATE);
            payload.push(*replay as u8);
            payload.extend_from_slice(&(rows.len() as u32).to_le_bytes());
            for row in rows {
                payload.extend_from_slice(&(row.len() as u32).to_le_bytes());
                for cell in row {
                    encode_cell(&mut payload, cell);
                }
            }
            if let Some(pid) = pane_id {
                payload.extend_from_slice(&pid.to_le_bytes());
            }
        }
        ServerMsg::WindowLayout {
            rows,
            cols,
            active_pane,
            panes,
            zoomed,
        } => {
            payload.push(S_WINDOW_LAYOUT);
            payload.extend_from_slice(&rows.to_le_bytes());
            payload.extend_from_slice(&cols.to_le_bytes());
            payload.extend_from_slice(&active_pane.to_le_bytes());
            payload.extend_from_slice(&(panes.len() as u32).to_le_bytes());
            for p in panes {
                payload.extend_from_slice(&p.pane_id.to_le_bytes());
                payload.extend_from_slice(&p.x.to_le_bytes());
                payload.extend_from_slice(&p.y.to_le_bytes());
                payload.extend_from_slice(&p.cols.to_le_bytes());
                payload.extend_from_slice(&p.rows.to_le_bytes());
            }
            payload.push(if *zoomed { 1 } else { 0 });
        }
        ServerMsg::PaneExit { code } => {
            payload.push(S_PANE_EXIT);
            payload.push(*code);
        }
        ServerMsg::Error { msg } => {
            payload.push(S_ERROR);
            payload.extend_from_slice(&(msg.len() as u32).to_le_bytes());
            payload.extend_from_slice(msg.as_bytes());
        }
        ServerMsg::StatusBarUpdate {
            session,
            windows,
            active,
            session_count,
            high_output,
            server,
            activity,
            mouse,
        } => {
            payload.push(S_STATUS_BAR);
            payload.extend_from_slice(&(session.len() as u32).to_le_bytes());
            payload.extend_from_slice(session.as_bytes());
            payload.extend_from_slice(&(windows.len() as u32).to_le_bytes());
            for name in windows {
                payload.extend_from_slice(&(name.len() as u32).to_le_bytes());
                payload.extend_from_slice(name.as_bytes());
            }
            payload.extend_from_slice(&active.to_le_bytes());
            payload.extend_from_slice(&session_count.to_le_bytes());
            payload.push(*high_output as u8);
            payload.extend_from_slice(&(server.len() as u32).to_le_bytes());
            payload.extend_from_slice(server.as_bytes());
            for &flag in activity {
                payload.push(flag as u8);
            }
            for &flag in mouse {
                payload.push(flag as u8);
            }
        }
        ServerMsg::SessionList { sessions, address } => {
            payload.push(S_SESSION_LIST);
            payload.extend_from_slice(&(sessions.len() as u32).to_le_bytes());
            for info in sessions {
                payload.extend_from_slice(&(info.name.len() as u32).to_le_bytes());
                payload.extend_from_slice(info.name.as_bytes());
                payload.extend_from_slice(&info.attached.to_le_bytes());
                payload.extend_from_slice(&info.created.to_le_bytes());
                payload.extend_from_slice(&info.last_activity.to_le_bytes());
                payload.push(info.has_activity as u8);
                payload.extend_from_slice(&(info.attachments.len() as u32).to_le_bytes());
                for a in &info.attachments {
                    payload.extend_from_slice(&(a.origin.len() as u32).to_le_bytes());
                    payload.extend_from_slice(a.origin.as_bytes());
                    payload.push(a.is_control as u8);
                }
            }
            payload.extend_from_slice(&(address.len() as u32).to_le_bytes());
            payload.extend_from_slice(address.as_bytes());
        }
        ServerMsg::WindowCapture { content } => {
            payload.push(S_WINDOW_CAPTURE);
            payload.extend_from_slice(&(content.len() as u32).to_le_bytes());
            payload.extend_from_slice(content.as_bytes());
        }
        ServerMsg::LogContent { lines } => {
            payload.push(S_LOG_CONTENT);
            payload.extend_from_slice(&(lines.len() as u32).to_le_bytes());
            for line in lines {
                payload.extend_from_slice(&(line.len() as u32).to_le_bytes());
                payload.extend_from_slice(line.as_bytes());
            }
        }
        ServerMsg::ControlNotify { line } => {
            payload.push(S_CONTROL_NOTIFY);
            payload.extend_from_slice(&(line.len() as u32).to_le_bytes());
            payload.extend_from_slice(line.as_bytes());
        }
        ServerMsg::TermOscQuery {
            pane_id,
            code,
            bell_terminated,
        } => {
            payload.push(S_TERM_OSC_QUERY);
            payload.extend_from_slice(&pane_id.to_le_bytes());
            payload.push(*code);
            payload.push(if *bell_terminated { 1 } else { 0 });
        }
        ServerMsg::PskUpdated => {
            payload.push(S_PSK_UPDATED);
        }
        ServerMsg::PeerList { peers } => {
            payload.push(S_PEER_LIST);
            payload.extend_from_slice(&(peers.len() as u32).to_le_bytes());
            for p in peers {
                payload.extend_from_slice(&(p.server_id.len() as u32).to_le_bytes());
                payload.extend_from_slice(p.server_id.as_bytes());
                payload.extend_from_slice(&(p.name.len() as u32).to_le_bytes());
                payload.extend_from_slice(p.name.as_bytes());
                payload.extend_from_slice(&(p.addr.len() as u32).to_le_bytes());
                payload.extend_from_slice(p.addr.as_bytes());
                payload.push(if p.tls { 1 } else { 0 });
                payload.extend_from_slice(&(p.fingerprint.len() as u32).to_le_bytes());
                payload.extend_from_slice(p.fingerprint.as_bytes());
                payload.extend_from_slice(&(p.state.len() as u32).to_le_bytes());
                payload.extend_from_slice(p.state.as_bytes());
                payload.push(if p.psk_ok { 1 } else { 0 });
                payload.extend_from_slice(&(p.sessions.len() as u32).to_le_bytes());
                for s in &p.sessions {
                    payload.extend_from_slice(&(s.len() as u32).to_le_bytes());
                    payload.extend_from_slice(s.as_bytes());
                }
            }
        }
        ServerMsg::RegisterAck { ok, reason } => {
            payload.push(S_REGISTER_ACK);
            payload.push(if *ok { 1 } else { 0 });
            payload.extend_from_slice(&(reason.len() as u32).to_le_bytes());
            payload.extend_from_slice(reason.as_bytes());
        }
        ServerMsg::RelayAck { ok, reason } => {
            payload.push(S_RELAY_ACK);
            payload.push(if *ok { 1 } else { 0 });
            payload.extend_from_slice(&(reason.len() as u32).to_le_bytes());
            payload.extend_from_slice(reason.as_bytes());
        }
        ServerMsg::SendKeysAck { ok, reason } => {
            payload.push(S_SEND_KEYS_ACK);
            payload.push(if *ok { 1 } else { 0 });
            payload.extend_from_slice(&(reason.len() as u32).to_le_bytes());
            payload.extend_from_slice(reason.as_bytes());
        }
        ServerMsg::SendEventAck { ok, reason } => {
            payload.push(S_SEND_EVENT_ACK);
            payload.push(if *ok { 1 } else { 0 });
            payload.extend_from_slice(&(reason.len() as u32).to_le_bytes());
            payload.extend_from_slice(reason.as_bytes());
        }
        ServerMsg::GraphicsTransmit {
            pane_id,
            image_id,
            width,
            height,
            format,
            zlib,
            place_cols,
            place_rows,
            data,
        } => {
            payload.push(S_GRAPHICS_TRANSMIT);
            payload.extend_from_slice(&pane_id.to_le_bytes());
            payload.extend_from_slice(&image_id.to_le_bytes());
            payload.extend_from_slice(&width.to_le_bytes());
            payload.extend_from_slice(&height.to_le_bytes());
            payload.push(*format);
            payload.push(if *zlib { 1 } else { 0 });
            payload.extend_from_slice(&place_cols.to_le_bytes());
            payload.extend_from_slice(&place_rows.to_le_bytes());
            payload.extend_from_slice(&(data.len() as u32).to_le_bytes());
            payload.extend_from_slice(data);
        }
        ServerMsg::GraphicsDelete { pane_id, image_id } => {
            payload.push(S_GRAPHICS_DELETE);
            payload.extend_from_slice(&pane_id.to_le_bytes());
            payload.extend_from_slice(&image_id.to_le_bytes());
        }
        ServerMsg::GraphicsReady {
            pane_id,
            image_id,
            width,
            height,
            format,
            zlib,
            place_cols,
            place_rows,
            bytes,
            fingerprint,
        } => {
            payload.push(S_GRAPHICS_READY);
            payload.extend_from_slice(&pane_id.to_le_bytes());
            payload.extend_from_slice(&image_id.to_le_bytes());
            payload.extend_from_slice(&width.to_le_bytes());
            payload.extend_from_slice(&height.to_le_bytes());
            payload.push(*format);
            payload.push(if *zlib { 1 } else { 0 });
            payload.extend_from_slice(&place_cols.to_le_bytes());
            payload.extend_from_slice(&place_rows.to_le_bytes());
            payload.extend_from_slice(&bytes.to_le_bytes());
            payload.extend_from_slice(&fingerprint.to_le_bytes());
        }
        ServerMsg::Ping => {
            payload.push(S_PING);
        }
        ServerMsg::Pong => {
            payload.push(S_PONG);
        }
        ServerMsg::KeyboardFlags { flags } => {
            payload.push(S_KEYBOARD_FLAGS);
            payload.extend_from_slice(&flags.to_le_bytes());
        }
        ServerMsg::WindowTree { sessions } => {
            payload.push(S_WINDOW_TREE);
            payload.extend_from_slice(&(sessions.len() as u32).to_le_bytes());
            for session in sessions {
                payload.extend_from_slice(&session.id.to_le_bytes());
                push_len_string(&mut payload, &session.name);
                payload.extend_from_slice(&(session.windows.len() as u32).to_le_bytes());
                for window in &session.windows {
                    payload.extend_from_slice(&window.id.to_le_bytes());
                    payload.extend_from_slice(&window.index.to_le_bytes());
                    push_len_string(&mut payload, &window.name);
                    payload.extend_from_slice(&window.cols.to_le_bytes());
                    payload.extend_from_slice(&window.rows.to_le_bytes());
                    payload.push(window.zoomed as u8);
                    payload.push(window.activity as u8);
                    payload.push(window.viewed as u8);
                    payload.extend_from_slice(&(window.panes.len() as u32).to_le_bytes());
                    for pane in &window.panes {
                        payload.extend_from_slice(&pane.id.to_le_bytes());
                        payload.extend_from_slice(&pane.index.to_le_bytes());
                        payload.extend_from_slice(&pane.cols.to_le_bytes());
                        payload.extend_from_slice(&pane.rows.to_le_bytes());
                        payload.push(pane.active as u8);
                        payload.push(pane.exited as u8);
                        push_len_string(&mut payload, &pane.command);
                    }
                }
            }
        }
    }
    frame(payload)
}

/// Wrap payload with a 4-byte length header.
fn frame(payload: Vec<u8>) -> Vec<u8> {
    let len = payload.len() as u32;
    let mut out = len.to_le_bytes().to_vec();
    out.extend_from_slice(&payload);
    out
}

/// Encode a single cell into a buffer.
fn encode_cell(buf: &mut Vec<u8>, cell: &Cell) {
    encode_cell_for(buf, cell, cell_marks_enabled());
}

fn encode_cell_for(buf: &mut Vec<u8>, cell: &Cell, with_marks: bool) {
    buf.extend_from_slice(&(cell.ch as u32).to_le_bytes());
    encode_color(buf, cell.fg);
    encode_color(buf, cell.bg);
    encode_attr(buf, cell.attrs);
    if with_marks {
        buf.push(cell.mark_len.min(2));
        for i in 0..cell.mark_len.min(2) {
            buf.extend_from_slice(&(cell.marks[i as usize] as u32).to_le_bytes());
        }
    }
}

fn encode_color(buf: &mut Vec<u8>, color: Color) {
    match color {
        Color::Default => buf.push(0),
        Color::Indexed(n) => {
            buf.push(1);
            buf.push(n);
        }
        Color::Rgb(r, g, b) => {
            buf.push(2);
            buf.push(r);
            buf.push(g);
            buf.push(b);
        }
    }
}

fn encode_attr(buf: &mut Vec<u8>, attrs: Attr) {
    let mut bits = 0u8;
    if attrs.bold {
        bits |= 0x01;
    }
    if attrs.italic {
        bits |= 0x02;
    }
    if attrs.underline {
        bits |= 0x04;
    }
    if attrs.reverse {
        bits |= 0x08;
    }
    buf.push(bits);
}

// ── Decode ──────────────────────────────────────────────────────────

/// Read one framed message from a stream. Returns the type tag + payload.
fn read_frame<R: Read + ?Sized>(reader: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "zero-length frame",
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    let msg_type = payload[0];
    Ok((msg_type, payload[1..].to_vec()))
}

/// Optional trailing protocol-version range (absent → PROTO_LEGACY).
fn read_proto_range(r: &mut &[u8]) -> io::Result<ProtoRange> {
    if r.len() >= 4 {
        Ok(ProtoRange {
            min: read_u16(r)?,
            max: read_u16(r)?,
        })
    } else {
        Ok(ProtoRange::LEGACY)
    }
}

/// Decode an Identify payload, including the trailing protocol range.
fn decode_identify(r: &mut &[u8]) -> io::Result<(ClientMsg, ProtoRange)> {
    let rows = read_u16(r)?;
    let cols = read_u16(r)?;
    let attach = r.first().copied().unwrap_or(1) != 0;
    if !r.is_empty() {
        *r = &r[1..];
    }
    let auth_token = read_optional_string(r)?;
    // Trailing env pairs (newer clients; absent on old ones).
    let mut env: Vec<(String, String)> = Vec::new();
    if r.len() >= 4 {
        let count = read_u32(r)? as usize;
        for _ in 0..count.min(64) {
            let k = read_optional_string(r)?;
            let v = read_optional_string(r)?;
            env.push((k, v));
        }
    }
    // Trailing protocol range (newest; absent on pre-versioning clients).
    let range = read_proto_range(r)?;
    Ok((
        ClientMsg::Identify {
            rows,
            cols,
            attach,
            auth_token,
            env,
        },
        range,
    ))
}

/// Decode an IdentifyControl payload, including the trailing protocol range.
fn decode_identify_control(r: &mut &[u8]) -> io::Result<(ClientMsg, ProtoRange)> {
    let rows = read_u16(r)?;
    let cols = read_u16(r)?;
    let auth_token = read_optional_string(r)?;
    // Trailing fields are optional for older clients.
    let hostname = read_optional_string(r)?;
    let attach = if r.is_empty() {
        false
    } else {
        read_u8(r)? != 0
    };
    let range = read_proto_range(r)?;
    Ok((
        ClientMsg::IdentifyControl {
            rows,
            cols,
            auth_token,
            hostname,
            attach,
        },
        range,
    ))
}

/// Read and decode a client message from a stream.
///
/// Protocol-version fields on Identify/IdentifyControl are parsed but
/// dropped — mid-connection code never renegotiates. Handshake paths
/// use [`decode_client_hello`] to see the client's advertised range.
pub fn decode_client<R: Read + ?Sized>(reader: &mut R) -> io::Result<ClientMsg> {
    let (tag, data) = read_frame(reader)?;
    decode_client_body(tag, &data)
}

/// Handshake decode: like [`decode_client`], but also returns the
/// client's advertised protocol-version range. Pre-versioning clients
/// and non-hello messages (bare ListSessions/KillServer probes) decode
/// as [`ProtoRange::LEGACY`].
pub fn decode_client_hello<R: Read + ?Sized>(
    reader: &mut R,
) -> io::Result<(ClientMsg, ProtoRange)> {
    let (tag, data) = read_frame(reader)?;
    let mut r = &data[..];
    match tag {
        C_IDENTIFY => decode_identify(&mut r),
        C_IDENTIFY_CONTROL => decode_identify_control(&mut r),
        _ => decode_client_body(tag, &data).map(|m| (m, ProtoRange::LEGACY)),
    }
}

fn decode_client_body(tag: u8, data: &[u8]) -> io::Result<ClientMsg> {
    let mut r = data;
    match tag {
        C_IDENTIFY => decode_identify(&mut r).map(|(m, _)| m),
        C_PANE_INPUT => Ok(ClientMsg::PaneInput { data: r.to_vec() }),
        C_RESIZE => {
            let rows = read_u16(&mut r)?;
            let cols = read_u16(&mut r)?;
            Ok(ClientMsg::Resize { rows, cols })
        }
        C_DETACH => Ok(ClientMsg::Detach),
        C_NEW_WINDOW => Ok(ClientMsg::NewWindow),
        C_NEXT_WINDOW => Ok(ClientMsg::NextWindow),
        C_PREV_WINDOW => Ok(ClientMsg::PrevWindow),
        C_SELECT_WINDOW => {
            let index = read_u8(&mut r)?;
            Ok(ClientMsg::SelectWindow { index })
        }
        C_KILL_PANE => Ok(ClientMsg::KillPane),
        C_NEW_SESSION => {
            let has_name = read_u8(&mut r)?;
            let name = if has_name != 0 {
                let len = read_u32(&mut r)? as usize;
                Some(String::from_utf8_lossy(&r[..len]).into_owned())
            } else {
                None
            };
            let has_cwd = read_u8(&mut r)?;
            let cwd = if has_cwd != 0 {
                let len = read_u32(&mut r)? as usize;
                Some(String::from_utf8_lossy(&r[..len]).into_owned())
            } else {
                None
            };
            let has_cmd = read_u8(&mut r)?;
            let command = if has_cmd != 0 {
                let len = read_u32(&mut r)? as usize;
                Some(String::from_utf8_lossy(&r[..len]).into_owned())
            } else {
                None
            };
            Ok(ClientMsg::NewSession { name, cwd, command })
        }
        C_NEXT_SESSION => Ok(ClientMsg::NextSession),
        C_PREV_SESSION => Ok(ClientMsg::PrevSession),
        C_SELECT_SESSION => {
            let len = read_u32(&mut r)? as usize;
            let name = String::from_utf8_lossy(&r[..len]).into_owned();
            Ok(ClientMsg::SelectSession { name })
        }
        C_KILL_SESSION => Ok(ClientMsg::KillSession),
        C_RENAME_SESSION => {
            let len = read_u32(&mut r)? as usize;
            let name = String::from_utf8_lossy(&r[..len]).into_owned();
            Ok(ClientMsg::RenameSession { name })
        }
        C_LIST_SESSIONS => Ok(ClientMsg::ListSessions),
        C_KILL_SERVER => Ok(ClientMsg::KillServer),
        C_NEW_WINDOW_IN => {
            let session = if r.first() == Some(&1) {
                r = &r[1..];
                let len = read_u32(&mut r)? as usize;
                let s = String::from_utf8_lossy(&r[..len]).into_owned();
                r = &r[len..];
                Some(s)
            } else {
                r = &r[1..];
                None
            };
            let command = if r.first() == Some(&1) {
                r = &r[1..];
                let len = read_u32(&mut r)? as usize;
                let c = String::from_utf8_lossy(&r[..len]).into_owned();
                Some(c)
            } else {
                None
            };
            Ok(ClientMsg::NewWindowIn { session, command })
        }
        C_CAPTURE_WINDOW => {
            let session = if r.first() == Some(&1) {
                r = &r[1..];
                let len = read_u32(&mut r)? as usize;
                if r.len() < len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "CaptureWindow session name truncated",
                    ));
                }
                let s = String::from_utf8_lossy(&r[..len]).into_owned();
                r = &r[len..];
                Some(s)
            } else {
                r = &r[1..];
                None
            };
            let window = if r.first() == Some(&1) {
                if r.len() < 2 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "CaptureWindow window index truncated",
                    ));
                }
                let w = r[1];
                r = &r[2..];
                Some(w)
            } else {
                r = &r[1..];
                None
            };
            // Optional trailing format/colors (older clients omit → ascii, no colors).
            let (format, colors) = if r.len() >= 2 {
                let f = r[0];
                let c = r[1] != 0;
                r = &r[2..];
                (f, c)
            } else {
                (0, false)
            };
            // Optional outer-TTY palette (OSC 10/11). Consume the present /
            // absent marker so a trailing include_scrollback byte is readable.
            let (term_fg, term_bg) = if r.first() == Some(&1) {
                r = &r[1..];
                let fg = if r.first() == Some(&1) {
                    if r.len() < 4 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "CaptureWindow term_fg truncated",
                        ));
                    }
                    let rgb = (r[1], r[2], r[3]);
                    r = &r[4..];
                    Some(rgb)
                } else if !r.is_empty() {
                    r = &r[1..];
                    None
                } else {
                    None
                };
                let bg = if r.first() == Some(&1) {
                    if r.len() < 4 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "CaptureWindow term_bg truncated",
                        ));
                    }
                    let rgb = (r[1], r[2], r[3]);
                    r = &r[4..];
                    Some(rgb)
                } else if !r.is_empty() {
                    r = &r[1..];
                    None
                } else {
                    None
                };
                (fg, bg)
            } else if r.first() == Some(&0) {
                r = &r[1..];
                (None, None)
            } else {
                (None, None)
            };
            let trailer = decode_capture_trailer(r);
            Ok(ClientMsg::CaptureWindow {
                session,
                window,
                format,
                colors,
                term_fg,
                term_bg,
                history_mode: trailer.history_mode,
                line_start: trailer.line_start,
                line_end: trailer.line_end,
                include_headers: trailer.include_headers,
                window_id: trailer.window_id,
                pane_id: trailer.pane_id,
            })
        }
        C_SEND_KEYS => {
            let session = if r.first() == Some(&1) {
                r = &r[1..];
                let len = read_u32(&mut r)? as usize;
                let s = String::from_utf8_lossy(&r[..len]).into_owned();
                r = &r[len..];
                Some(s)
            } else {
                r = &r[1..];
                None
            };
            let window = if r.first() == Some(&1) {
                let w = r[1];
                r = &r[2..];
                Some(w)
            } else {
                r = &r[1..];
                None
            };
            let klen = read_u32(&mut r)? as usize;
            if r.len() < klen {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SendKeys keys truncated",
                ));
            }
            let keys = r[..klen].to_vec();
            r = &r[klen..];
            let (window_id, pane_id) = decode_stable_ids(&mut r)?;
            Ok(ClientMsg::SendKeys {
                session,
                window,
                keys,
                window_id,
                pane_id,
            })
        }
        C_SEND_EVENT => {
            let session = if r.first() == Some(&1) {
                r = &r[1..];
                let len = read_u32(&mut r)? as usize;
                let s = String::from_utf8_lossy(&r[..len]).into_owned();
                r = &r[len..];
                Some(s)
            } else {
                r = &r[1..];
                None
            };
            let window = if r.first() == Some(&1) {
                let w = r[1];
                r = &r[2..];
                Some(w)
            } else {
                r = &r[1..];
                None
            };
            let count = read_u8(&mut r)? as usize;
            let mut events = Vec::with_capacity(count);
            for _ in 0..count {
                let kind = read_u8(&mut r)?;
                let cb = read_u8(&mut r)?;
                let x = read_u16(&mut r)?;
                let y = read_u16(&mut r)?;
                let release = read_u8(&mut r)? != 0;
                events.push(InputEvent {
                    kind,
                    cb,
                    x,
                    y,
                    release,
                });
            }
            let (window_id, pane_id) = decode_stable_ids(&mut r)?;
            Ok(ClientMsg::SendEvent {
                session,
                window,
                events,
                window_id,
                pane_id,
            })
        }
        C_LIST_WINDOWS => {
            let session = if r.first() == Some(&1) {
                r = &r[1..];
                Some(read_len_string(&mut r)?)
            } else {
                None
            };
            Ok(ClientMsg::ListWindows { session })
        }
        C_GET_LOG => Ok(ClientMsg::GetLog),
        C_IDENTIFY_CONTROL => decode_identify_control(&mut r).map(|(m, _)| m),
        C_CONTROL_COMMAND => {
            let len = read_u32(&mut r)? as usize;
            let line = String::from_utf8_lossy(&r[..len]).into_owned();
            Ok(ClientMsg::ControlCommand { line })
        }
        C_REFRESH => Ok(ClientMsg::Refresh),
        C_TERM_OSC_REPLY => {
            let pane_id = read_u32(&mut r)?;
            let len = read_u32(&mut r)? as usize;
            if r.len() < len {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "TermOscReply truncated",
                ));
            }
            let data = r[..len].to_vec();
            Ok(ClientMsg::TermOscReply { pane_id, data })
        }
        C_TERM_PALETTE => {
            let fg = if r.first() == Some(&1) {
                if r.len() < 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "TermPalette fg truncated",
                    ));
                }
                let rgb = (r[1], r[2], r[3]);
                r = &r[4..];
                Some(rgb)
            } else {
                r = &r[1..];
                None
            };
            let bg = if r.first() == Some(&1) {
                if r.len() < 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "TermPalette bg truncated",
                    ));
                }
                Some((r[1], r[2], r[3]))
            } else {
                None
            };
            Ok(ClientMsg::TermPalette { fg, bg })
        }
        C_SET_PSK => {
            let len = read_u32(&mut r)? as usize;
            let psk = String::from_utf8_lossy(&r[..len]).into_owned();
            Ok(ClientMsg::SetPsk { psk })
        }
        C_LIST_PEERS => Ok(ClientMsg::ListPeers),
        C_REGISTER => {
            let server_id = read_len_string(&mut r)?;
            let name = read_len_string(&mut r)?;
            let tcp_port = read_u16(&mut r)?;
            let tls = read_u8(&mut r)? != 0;
            let fingerprint = read_len_string(&mut r)?;
            Ok(ClientMsg::Register {
                server_id,
                name,
                tcp_port,
                tls,
                fingerprint,
            })
        }
        C_RELAY_OPEN => {
            let addr = read_len_string(&mut r)?;
            Ok(ClientMsg::RelayOpen { addr })
        }
        C_SPLIT_PANE => {
            let dir = read_u8(&mut r)?;
            Ok(ClientMsg::SplitPane { dir })
        }
        C_FOCUS_NEXT => Ok(ClientMsg::FocusNext),
        C_FOCUS_PREV => Ok(ClientMsg::FocusPrev),
        C_FOCUS_DIR => {
            let dir = read_u8(&mut r)?;
            Ok(ClientMsg::FocusDir { dir })
        }
        C_TOGGLE_ZOOM => Ok(ClientMsg::ToggleZoom),
        C_NEXT_LAYOUT => Ok(ClientMsg::NextLayout),
        C_FOCUS_PANE => {
            let pane_id = read_u32(&mut r)?;
            Ok(ClientMsg::FocusPane { pane_id })
        }
        C_PING => Ok(ClientMsg::Ping),
        C_PONG => Ok(ClientMsg::Pong),
        C_TERM_PIXEL_GEO => {
            let cell_w = read_u16(&mut r)?;
            let cell_h = read_u16(&mut r)?;
            let win_w = read_u16(&mut r)?;
            let win_h = read_u16(&mut r)?;
            Ok(ClientMsg::TermPixelGeometry {
                cell_w,
                cell_h,
                win_w,
                win_h,
            })
        }
        C_GRAPHICS_WANT => {
            let pane_id = read_u32(&mut r)?;
            let image_id = read_u32(&mut r)?;
            Ok(ClientMsg::GraphicsWant { pane_id, image_id })
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown client msg type: {tag}"),
        )),
    }
}

/// Read and decode a server message from a stream.
pub fn decode_server<R: Read + ?Sized>(reader: &mut R) -> io::Result<ServerMsg> {
    let (tag, data) = read_frame(reader)?;
    let mut r = &data[..];
    match tag {
        S_IDENTIFY_ACK => {
            let rows = read_u16(&mut r)?;
            let cols = read_u16(&mut r)?;
            let version = if r.is_empty() {
                "unknown".to_string()
            } else {
                let len = read_u32(&mut r)? as usize;
                let s = String::from_utf8_lossy(&r[..len]).into_owned();
                r = &r[len..];
                s
            };
            let address = if r.is_empty() {
                "unknown".to_string()
            } else {
                let len = read_u32(&mut r)? as usize;
                let s = String::from_utf8_lossy(&r[..len]).into_owned();
                r = &r[len..];
                s
            };
            // Trailing negotiated protocol version + server range —
            // absent on older servers.
            let proto = if r.len() >= 2 {
                read_u16(&mut r)?
            } else {
                PROTO_LEGACY
            };
            let (proto_min, proto_max) = if r.len() >= 4 {
                (read_u16(&mut r)?, read_u16(&mut r)?)
            } else {
                (PROTO_LEGACY, PROTO_LEGACY)
            };
            Ok(ServerMsg::IdentifyAck {
                rows,
                cols,
                version,
                address,
                proto,
                proto_min,
                proto_max,
            })
        }
        S_GRID_SNAPSHOT => {
            let rows = read_u16(&mut r)?;
            let cols = read_u16(&mut r)?;
            let count = read_u32(&mut r)? as usize;
            let mut cells = Vec::with_capacity(count);
            for _ in 0..count {
                cells.push(decode_cell(&mut r)?);
            }
            let cursor_row = read_u16(&mut r)?;
            let cursor_col = read_u16(&mut r)?;
            let cursor_visible = read_u8(&mut r)? != 0;
            // Trailing fields — absent on older servers.
            let mouse_flags = if r.is_empty() { 0 } else { read_u8(&mut r)? };
            let pane_id = if r.len() >= 4 {
                Some(read_u32(&mut r)?)
            } else {
                None
            };
            Ok(ServerMsg::GridSnapshot {
                rows,
                cols,
                cells,
                cursor_row,
                cursor_col,
                cursor_visible,
                mouse_flags,
                pane_id,
            })
        }
        S_GRID_UPDATE => {
            let dirty_count = read_u32(&mut r)? as usize;
            let mut dirty = Vec::with_capacity(dirty_count);
            for _ in 0..dirty_count {
                let row = read_u16(&mut r)?;
                let cell_count = read_u32(&mut r)? as usize;
                let mut cells = Vec::with_capacity(cell_count);
                for _ in 0..cell_count {
                    cells.push(decode_cell(&mut r)?);
                }
                dirty.push((row, cells));
            }
            let cursor_row = read_u16(&mut r)?;
            let cursor_col = read_u16(&mut r)?;
            let cursor_visible = read_u8(&mut r)? != 0;
            // Trailing fields — absent on older servers.
            let mouse_flags = if r.is_empty() { 0 } else { read_u8(&mut r)? };
            let pane_id = if r.len() >= 4 {
                Some(read_u32(&mut r)?)
            } else {
                None
            };
            Ok(ServerMsg::GridUpdate {
                dirty,
                cursor_row,
                cursor_col,
                cursor_visible,
                mouse_flags,
                pane_id,
            })
        }
        S_SCROLLBACK_UPDATE => {
            let replay = read_u8(&mut r)? != 0;
            let row_count = read_u32(&mut r)? as usize;
            let mut rows = Vec::with_capacity(row_count);
            for _ in 0..row_count {
                let cell_count = read_u32(&mut r)? as usize;
                let mut row = Vec::with_capacity(cell_count);
                for _ in 0..cell_count {
                    row.push(decode_cell(&mut r)?);
                }
                rows.push(row);
            }
            let pane_id = if r.len() >= 4 {
                Some(read_u32(&mut r)?)
            } else {
                None
            };
            Ok(ServerMsg::ScrollbackUpdate {
                rows,
                replay,
                pane_id,
            })
        }
        S_WINDOW_LAYOUT => {
            let rows = read_u16(&mut r)?;
            let cols = read_u16(&mut r)?;
            let active_pane = read_u32(&mut r)?;
            let count = read_u32(&mut r)? as usize;
            let mut panes = Vec::with_capacity(count);
            for _ in 0..count {
                panes.push(PaneRect {
                    pane_id: read_u32(&mut r)?,
                    x: read_u16(&mut r)?,
                    y: read_u16(&mut r)?,
                    cols: read_u16(&mut r)?,
                    rows: read_u16(&mut r)?,
                });
            }
            let zoomed = if r.is_empty() {
                false
            } else {
                read_u8(&mut r)? != 0
            };
            Ok(ServerMsg::WindowLayout {
                rows,
                cols,
                active_pane,
                panes,
                zoomed,
            })
        }
        S_PANE_EXIT => {
            let code = read_u8(&mut r)?;
            Ok(ServerMsg::PaneExit { code })
        }
        S_ERROR => {
            let len = read_u32(&mut r)? as usize;
            let bytes = r[..len].to_vec();
            let msg = String::from_utf8_lossy(&bytes).into_owned();
            Ok(ServerMsg::Error { msg })
        }
        S_STATUS_BAR => {
            let session_len = read_u32(&mut r)? as usize;
            let session = String::from_utf8_lossy(&r[..session_len]).into_owned();
            r = &r[session_len..];
            let count = read_u32(&mut r)? as usize;
            let mut windows = Vec::with_capacity(count);
            for _ in 0..count {
                let len = read_u32(&mut r)? as usize;
                let bytes = r[..len].to_vec();
                r = &r[len..];
                windows.push(String::from_utf8_lossy(&bytes).into_owned());
            }
            let active = read_u16(&mut r)?;
            let session_count = read_u16(&mut r)?;
            let high_output = !r.is_empty() && r[0] != 0;
            if !r.is_empty() {
                r = &r[1..];
            }
            // Optional: older servers stop after `high_output`.
            let server = read_optional_string(&mut r)?;
            // Optional: per-window activity flags (one byte each).
            let mut activity = Vec::with_capacity(windows.len());
            for _ in 0..windows.len() {
                if r.is_empty() {
                    break;
                }
                activity.push(read_u8(&mut r)? != 0);
            }
            while activity.len() < windows.len() {
                activity.push(false);
            }
            // Optional: per-window mouse-request flags (one byte each).
            let mut mouse = Vec::with_capacity(windows.len());
            for _ in 0..windows.len() {
                if r.is_empty() {
                    break;
                }
                mouse.push(read_u8(&mut r)? != 0);
            }
            while mouse.len() < windows.len() {
                mouse.push(false);
            }
            Ok(ServerMsg::StatusBarUpdate {
                session,
                windows,
                active,
                session_count,
                high_output,
                server,
                activity,
                mouse,
            })
        }
        S_SESSION_LIST => {
            let count = read_u32(&mut r)? as usize;
            let mut sessions = Vec::with_capacity(count);
            for _ in 0..count {
                let len = read_u32(&mut r)? as usize;
                if r.len() < len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated session name",
                    ));
                }
                let name = String::from_utf8_lossy(&r[..len]).into_owned();
                r = &r[len..];
                let attached = read_u16(&mut r)?;
                let created = read_u64(&mut r)?;
                let last_activity = read_u64(&mut r)?;
                let has_activity = read_u8(&mut r)? != 0;
                // Trailing per-attachment list — absent on pre-attachment
                // servers, where the next field (another session's name
                // len, or the final address len) sits where n_att would.
                // Ambiguity is resolved by trial: if the attachment parse
                // fails, rewind and treat the session as having none.
                let save = r;
                let parsed: io::Result<Vec<SessionAttachment>> = (|| {
                    let n_att = read_u32(&mut r)? as usize;
                    if n_att > 1024 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "implausible attachment count",
                        ));
                    }
                    let mut atts = Vec::with_capacity(n_att.min(16));
                    for _ in 0..n_att {
                        let olen = read_u32(&mut r)? as usize;
                        if r.len() < olen + 1 {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "truncated session attachment",
                            ));
                        }
                        let origin = String::from_utf8_lossy(&r[..olen]).into_owned();
                        r = &r[olen..];
                        let is_control = read_u8(&mut r)? != 0;
                        atts.push(SessionAttachment { origin, is_control });
                    }
                    Ok(atts)
                })();
                let attachments = match parsed {
                    Ok(a) => a,
                    Err(_) => {
                        r = save;
                        Vec::new()
                    }
                };
                sessions.push(SessionInfo {
                    name,
                    attached,
                    created,
                    last_activity,
                    has_activity,
                    attachments,
                });
            }
            let address = if r.is_empty() {
                "unknown".to_string()
            } else {
                let len = read_u32(&mut r)? as usize;
                if r.len() < len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated address",
                    ));
                }
                String::from_utf8_lossy(&r[..len]).into_owned()
            };
            Ok(ServerMsg::SessionList { sessions, address })
        }
        S_WINDOW_CAPTURE => {
            let len = read_u32(&mut r)? as usize;
            let content = String::from_utf8_lossy(&r[..len]).into_owned();
            Ok(ServerMsg::WindowCapture { content })
        }
        S_LOG_CONTENT => {
            let count = read_u32(&mut r)? as usize;
            let mut lines = Vec::with_capacity(count);
            for _ in 0..count {
                let len = read_u32(&mut r)? as usize;
                lines.push(String::from_utf8_lossy(&r[..len]).into_owned());
                r = &r[len..];
            }
            Ok(ServerMsg::LogContent { lines })
        }
        S_CONTROL_NOTIFY => {
            let len = read_u32(&mut r)? as usize;
            let line = String::from_utf8_lossy(&r[..len]).into_owned();
            Ok(ServerMsg::ControlNotify { line })
        }
        S_TERM_OSC_QUERY => {
            let pane_id = read_u32(&mut r)?;
            if r.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "TermOscQuery truncated",
                ));
            }
            let code = r[0];
            let bell_terminated = r.get(1).copied().unwrap_or(1) != 0;
            Ok(ServerMsg::TermOscQuery {
                pane_id,
                code,
                bell_terminated,
            })
        }
        S_PSK_UPDATED => Ok(ServerMsg::PskUpdated),
        S_PEER_LIST => {
            let count = read_u32(&mut r)? as usize;
            let mut peers = Vec::with_capacity(count.min(1024));
            for _ in 0..count {
                let server_id = read_len_string(&mut r)?;
                let name = read_len_string(&mut r)?;
                let addr = read_len_string(&mut r)?;
                let tls = read_u8(&mut r)? != 0;
                let fingerprint = read_len_string(&mut r)?;
                let state = read_len_string(&mut r)?;
                let psk_ok = read_u8(&mut r)? != 0;
                let n = read_u32(&mut r)? as usize;
                let mut sessions = Vec::with_capacity(n.min(256));
                for _ in 0..n {
                    sessions.push(read_len_string(&mut r)?);
                }
                peers.push(PeerInfo {
                    server_id,
                    name,
                    addr,
                    tls,
                    fingerprint,
                    state,
                    psk_ok,
                    sessions,
                });
            }
            Ok(ServerMsg::PeerList { peers })
        }
        S_REGISTER_ACK => {
            let ok = read_u8(&mut r)? != 0;
            let reason = read_len_string(&mut r)?;
            Ok(ServerMsg::RegisterAck { ok, reason })
        }
        S_RELAY_ACK => {
            let ok = read_u8(&mut r)? != 0;
            let reason = read_len_string(&mut r)?;
            Ok(ServerMsg::RelayAck { ok, reason })
        }
        S_SEND_KEYS_ACK => {
            let ok = read_u8(&mut r)? != 0;
            let reason = read_len_string(&mut r)?;
            Ok(ServerMsg::SendKeysAck { ok, reason })
        }
        S_SEND_EVENT_ACK => {
            let ok = read_u8(&mut r)? != 0;
            let reason = read_len_string(&mut r)?;
            Ok(ServerMsg::SendEventAck { ok, reason })
        }
        S_GRAPHICS_TRANSMIT => {
            let pane_id = read_u32(&mut r)?;
            let image_id = read_u32(&mut r)?;
            let width = read_u32(&mut r)?;
            let height = read_u32(&mut r)?;
            let format = read_u8(&mut r)?;
            let zlib = read_u8(&mut r)? != 0;
            let place_cols = read_u32(&mut r)?;
            let place_rows = read_u32(&mut r)?;
            let len = read_u32(&mut r)? as usize;
            if r.len() < len {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "GraphicsTransmit data truncated",
                ));
            }
            let data = r[..len].to_vec();
            Ok(ServerMsg::GraphicsTransmit {
                pane_id,
                image_id,
                width,
                height,
                format,
                zlib,
                place_cols,
                place_rows,
                data,
            })
        }
        S_GRAPHICS_DELETE => {
            let pane_id = read_u32(&mut r)?;
            let image_id = read_u32(&mut r)?;
            Ok(ServerMsg::GraphicsDelete { pane_id, image_id })
        }
        S_GRAPHICS_READY => {
            let pane_id = read_u32(&mut r)?;
            let image_id = read_u32(&mut r)?;
            let width = read_u32(&mut r)?;
            let height = read_u32(&mut r)?;
            let format = read_u8(&mut r)?;
            let zlib = read_u8(&mut r)? != 0;
            let place_cols = read_u32(&mut r)?;
            let place_rows = read_u32(&mut r)?;
            let bytes = read_u32(&mut r)?;
            let fingerprint = read_u64(&mut r)?;
            Ok(ServerMsg::GraphicsReady {
                pane_id,
                image_id,
                width,
                height,
                format,
                zlib,
                place_cols,
                place_rows,
                bytes,
                fingerprint,
            })
        }
        S_PING => Ok(ServerMsg::Ping),
        S_PONG => Ok(ServerMsg::Pong),
        S_KEYBOARD_FLAGS => {
            let flags = read_u16(&mut r)?;
            Ok(ServerMsg::KeyboardFlags { flags })
        }
        S_WINDOW_TREE => decode_window_tree(&mut r),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown server msg type: {tag}"),
        )),
    }
}

fn decode_cell(r: &mut &[u8]) -> io::Result<Cell> {
    decode_cell_for(r, cell_marks_enabled())
}

fn decode_cell_for(r: &mut &[u8], with_marks: bool) -> io::Result<Cell> {
    let ch_u = read_u32(r)?;
    let ch = char::from_u32(ch_u).unwrap_or('\0');
    let fg = decode_color(r)?;
    let bg = decode_color(r)?;
    let attrs = decode_attr(r)?;
    let mut marks = ['\0', '\0'];
    let mut mark_len = 0u8;
    if with_marks {
        let n = read_u8(r)?.min(2);
        for i in 0..n {
            let mu = read_u32(r)?;
            marks[i as usize] = char::from_u32(mu).unwrap_or('\0');
        }
        mark_len = n;
    }
    Ok(Cell {
        ch,
        fg,
        bg,
        attrs,
        marks,
        mark_len,
    })
}

fn decode_color(r: &mut &[u8]) -> io::Result<Color> {
    let tag = read_u8(r)?;
    match tag {
        0 => Ok(Color::Default),
        1 => Ok(Color::Indexed(read_u8(r)?)),
        2 => {
            let red = read_u8(r)?;
            let green = read_u8(r)?;
            let blue = read_u8(r)?;
            Ok(Color::Rgb(red, green, blue))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unknown color tag: {tag}"),
        )),
    }
}

fn decode_attr(r: &mut &[u8]) -> io::Result<Attr> {
    let bits = read_u8(r)?;
    Ok(Attr {
        bold: bits & 0x01 != 0,
        italic: bits & 0x02 != 0,
        underline: bits & 0x04 != 0,
        reverse: bits & 0x08 != 0,
    })
}

// ── Helpers ─────────────────────────────────────────────────────────

/// Mandatory u32-length-prefixed string (fails on truncation).
fn read_len_string(r: &mut &[u8]) -> io::Result<String> {
    let len = read_u32(r)? as usize;
    if r.len() < len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated string",
        ));
    }
    let s = String::from_utf8_lossy(&r[..len]).into_owned();
    *r = &r[len..];
    Ok(s)
}

/// Read a length-prefixed UTF-8 string if enough bytes remain; else empty.
/// Used for optional trailing auth_token on Identify (backward compatible).
fn read_optional_string(r: &mut &[u8]) -> io::Result<String> {
    if r.len() < 4 {
        return Ok(String::new());
    }
    let len = read_u32(r)? as usize;
    if len == 0 {
        return Ok(String::new());
    }
    if r.len() < len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated string",
        ));
    }
    let s = String::from_utf8_lossy(&r[..len]).into_owned();
    *r = &r[len..];
    Ok(s)
}

/// CaptureWindow trailer: history/header options plus optional stable ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CaptureTrailer {
    pub history_mode: u8,
    pub line_start: i32,
    pub line_end: i32,
    pub include_headers: bool,
    pub window_id: Option<u32>,
    pub pane_id: Option<u32>,
}

/// Decode CaptureWindow trailing history/header options.
/// Returns `(history_mode, line_start, line_end, include_headers)`.
pub(crate) fn decode_capture_window_trailer(r: &[u8]) -> (u8, i32, i32, bool) {
    let t = decode_capture_trailer(r);
    (t.history_mode, t.line_start, t.line_end, t.include_headers)
}

/// Decode the CaptureWindow trailer, including proto ≥ 7 stable ids.
///
/// Kind 3 is stable ids and must not be treated as history. Older servers
/// still map any unknown non-zero kind to full history, so clients only
/// emit kind 3 after negotiating [`PROTO_PANE_IDS`].
pub(crate) fn decode_capture_trailer(r: &[u8]) -> CaptureTrailer {
    let mut rest = r;
    let (history_mode, line_start, line_end, include_headers) = match rest.first().copied() {
        Some(3) => {
            rest = &rest[1..];
            let (window_id, pane_id) = decode_stable_ids_bytes(rest);
            return CaptureTrailer {
                history_mode: 0,
                line_start: 0,
                line_end: 0,
                include_headers: false,
                window_id,
                pane_id,
            };
        }
        // kind 2: flags + start/end i32.
        Some(2) if rest.len() >= 10 => {
            let flags = rest[1];
            let start = i32::from_le_bytes([rest[2], rest[3], rest[4], rest[5]]);
            let end = i32::from_le_bytes([rest[6], rest[7], rest[8], rest[9]]);
            rest = &rest[10..];
            let headers = flags & 0x01 != 0;
            let history = if flags & 0x02 != 0 { 1 } else { 0 };
            (history, start, end, headers)
        }
        Some(2) => {
            let flags = rest.get(1).copied().unwrap_or(0);
            return CaptureTrailer {
                history_mode: if flags & 0x02 != 0 { 1 } else { 0 },
                line_start: i32::MIN,
                line_end: i32::MAX,
                include_headers: flags & 0x01 != 0,
                window_id: None,
                pane_id: None,
            };
        }
        // kind 1: full history, no headers.
        Some(1) => {
            rest = &rest[1..];
            (1, i32::MIN, i32::MAX, false)
        }
        // Any other non-zero kind: historical "full history" fallback.
        Some(b) if b != 0 => {
            rest = &rest[1..];
            (1, i32::MIN, i32::MAX, false)
        }
        Some(_) => {
            rest = &rest[1..];
            (0, 0, 0, false)
        }
        None => (0, 0, 0, false),
    };
    let (window_id, pane_id) = if rest.first() == Some(&3) {
        decode_stable_ids_bytes(&rest[1..])
    } else {
        (None, None)
    };
    CaptureTrailer {
        history_mode,
        line_start,
        line_end,
        include_headers,
        window_id,
        pane_id,
    }
}

fn push_len_string(payload: &mut Vec<u8>, s: &str) {
    payload.extend_from_slice(&(s.len() as u32).to_le_bytes());
    payload.extend_from_slice(s.as_bytes());
}

/// Trailing stable ids: flags (bit0 = window, bit1 = pane) then optional u32s.
fn push_stable_ids(payload: &mut Vec<u8>, window_id: Option<u32>, pane_id: Option<u32>) {
    let mut flags = 0u8;
    if window_id.is_some() {
        flags |= 0x01;
    }
    if pane_id.is_some() {
        flags |= 0x02;
    }
    payload.push(flags);
    if let Some(id) = window_id {
        payload.extend_from_slice(&id.to_le_bytes());
    }
    if let Some(id) = pane_id {
        payload.extend_from_slice(&id.to_le_bytes());
    }
}

fn decode_stable_ids(r: &mut &[u8]) -> io::Result<(Option<u32>, Option<u32>)> {
    if r.is_empty() {
        return Ok((None, None));
    }
    let flags = read_u8(r)?;
    let window_id = if flags & 0x01 != 0 {
        Some(read_u32(r)?)
    } else {
        None
    };
    let pane_id = if flags & 0x02 != 0 {
        Some(read_u32(r)?)
    } else {
        None
    };
    Ok((window_id, pane_id))
}

fn decode_stable_ids_bytes(r: &[u8]) -> (Option<u32>, Option<u32>) {
    let mut r = r;
    decode_stable_ids(&mut r).unwrap_or((None, None))
}

fn decode_window_tree(r: &mut &[u8]) -> io::Result<ServerMsg> {
    let session_count = read_u32(r)? as usize;
    let mut sessions = Vec::with_capacity(session_count);
    for _ in 0..session_count {
        let id = read_u32(r)?;
        let name = read_len_string(r)?;
        let window_count = read_u32(r)? as usize;
        let mut windows = Vec::with_capacity(window_count);
        for _ in 0..window_count {
            let wid = read_u32(r)?;
            let index = read_u16(r)?;
            let wname = read_len_string(r)?;
            let cols = read_u16(r)?;
            let rows = read_u16(r)?;
            let zoomed = read_u8(r)? != 0;
            let activity = read_u8(r)? != 0;
            let viewed = read_u8(r)? != 0;
            let pane_count = read_u32(r)? as usize;
            let mut panes = Vec::with_capacity(pane_count);
            for _ in 0..pane_count {
                panes.push(WindowTreePane {
                    id: read_u32(r)?,
                    index: read_u16(r)?,
                    cols: read_u16(r)?,
                    rows: read_u16(r)?,
                    active: read_u8(r)? != 0,
                    exited: read_u8(r)? != 0,
                    command: read_len_string(r)?,
                });
            }
            windows.push(WindowTreeWindow {
                id: wid,
                index,
                name: wname,
                cols,
                rows,
                zoomed,
                activity,
                viewed,
                panes,
            });
        }
        sessions.push(WindowTreeSession { id, name, windows });
    }
    Ok(ServerMsg::WindowTree { sessions })
}

fn read_u8(r: &mut &[u8]) -> io::Result<u8> {
    if r.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "expected 1 byte",
        ));
    }
    let val = r[0];
    *r = &r[1..];
    Ok(val)
}

fn read_u16(r: &mut &[u8]) -> io::Result<u16> {
    if r.len() < 2 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "expected 2 bytes",
        ));
    }
    let val = u16::from_le_bytes([r[0], r[1]]);
    *r = &r[2..];
    Ok(val)
}

fn read_u32(r: &mut &[u8]) -> io::Result<u32> {
    if r.len() < 4 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "expected 4 bytes",
        ));
    }
    let val = u32::from_le_bytes([r[0], r[1], r[2], r[3]]);
    *r = &r[4..];
    Ok(val)
}

fn read_u64(r: &mut &[u8]) -> io::Result<u64> {
    if r.len() < 8 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "expected 8 bytes",
        ));
    }
    let val = u64::from_le_bytes([r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]]);
    *r = &r[8..];
    Ok(val)
}

/// Write a framed message to a stream.
pub fn send<W: Write + ?Sized>(writer: &mut W, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(bytes)?;
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_bar_roundtrip_includes_server_name() {
        let msg = ServerMsg::StatusBarUpdate {
            session: "lrmux".into(),
            windows: vec!["zsh".into(), "vim".into()],
            active: 0,
            session_count: 1,
            high_output: false,
            server: "infra".into(),
            activity: vec![false, true],
            mouse: vec![true, false],
        };
        let bytes = encode_server(&msg);
        match decode_server(&mut &bytes[..]).unwrap() {
            ServerMsg::StatusBarUpdate {
                session,
                server,
                activity,
                mouse,
                ..
            } => {
                assert_eq!(session, "lrmux");
                assert_eq!(server, "infra");
                assert_eq!(activity, vec![false, true]);
                assert_eq!(mouse, vec![true, false]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn session_list_roundtrip_includes_metadata() {
        let msg = ServerMsg::SessionList {
            sessions: vec![SessionInfo {
                name: "dev".into(),
                attached: 2,
                created: 1_700_000_000,
                last_activity: 1_700_000_100,
                has_activity: true,
                attachments: vec![
                    SessionAttachment {
                        origin: "local".into(),
                        is_control: false,
                    },
                    SessionAttachment {
                        origin: "10.0.0.5".into(),
                        is_control: true,
                    },
                ],
            }],
            address: "/tmp/lrmux-1/default".into(),
        };
        let bytes = encode_server(&msg);
        match decode_server(&mut &bytes[..]).unwrap() {
            ServerMsg::SessionList { sessions, address } => {
                assert_eq!(address, "/tmp/lrmux-1/default");
                assert_eq!(sessions.len(), 1);
                assert_eq!(sessions[0].name, "dev");
                assert_eq!(sessions[0].attached, 2);
                assert!(sessions[0].has_activity);
                assert_eq!(sessions[0].status_label(), "attached@local, 10.0.0.5 -CC");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn session_info_status_label_caps_and_detached() {
        let detached = SessionInfo {
            name: "x".into(),
            attached: 0,
            created: 0,
            last_activity: 0,
            has_activity: false,
            attachments: vec![],
        };
        assert_eq!(detached.status_label(), "detached");

        let many = SessionInfo {
            name: "x".into(),
            attached: 5,
            created: 0,
            last_activity: 0,
            has_activity: false,
            attachments: (0..5)
                .map(|i| SessionAttachment {
                    origin: format!("h{i}"),
                    is_control: i % 2 == 1,
                })
                .collect(),
        };
        assert_eq!(many.status_label(), "attached@h0, h1 -CC, h2 +2");
    }

    #[test]
    fn peer_messages_roundtrip() {
        let reg = encode_client(&ClientMsg::Register {
            server_id: "8b2f0a1e-4c3d-4e5f-9a0b-1c2d3e4f5a6b".into(),
            name: "work".into(),
            tcp_port: 17280,
            tls: true,
            fingerprint: "ab00".into(),
        });
        match decode_client(&mut &reg[..]).unwrap() {
            ClientMsg::Register {
                server_id,
                name,
                tcp_port,
                tls,
                fingerprint,
            } => {
                assert_eq!(server_id, "8b2f0a1e-4c3d-4e5f-9a0b-1c2d3e4f5a6b");
                assert_eq!(name, "work");
                assert_eq!(tcp_port, 17280);
                assert!(tls);
                assert_eq!(fingerprint, "ab00");
            }
            other => panic!("unexpected {other:?}"),
        }

        let bytes = encode_client(&ClientMsg::ListPeers);
        assert!(matches!(
            decode_client(&mut &bytes[..]).unwrap(),
            ClientMsg::ListPeers
        ));

        let list = encode_server(&ServerMsg::PeerList {
            peers: vec![PeerInfo {
                server_id: "id".into(),
                name: "work".into(),
                addr: "10.0.0.7:17280".into(),
                tls: true,
                fingerprint: "ff".into(),
                state: "verified".into(),
                psk_ok: true,
                sessions: vec!["main".into(), "music".into()],
            }],
        });
        match decode_server(&mut &list[..]).unwrap() {
            ServerMsg::PeerList { peers } => {
                assert_eq!(peers.len(), 1);
                assert_eq!(peers[0].addr, "10.0.0.7:17280");
                assert_eq!(peers[0].sessions, vec!["main", "music"]);
                assert!(peers[0].psk_ok);
            }
            other => panic!("unexpected {other:?}"),
        }

        let ack = encode_server(&ServerMsg::RegisterAck {
            ok: false,
            reason: "registrations disabled".into(),
        });
        match decode_server(&mut &ack[..]).unwrap() {
            ServerMsg::RegisterAck { ok, reason } => {
                assert!(!ok);
                assert_eq!(reason, "registrations disabled");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn relay_messages_roundtrip() {
        let open = encode_client(&ClientMsg::RelayOpen {
            addr: "10.0.0.7:17280".into(),
        });
        match decode_client(&mut &open[..]).unwrap() {
            ClientMsg::RelayOpen { addr } => assert_eq!(addr, "10.0.0.7:17280"),
            other => panic!("unexpected {other:?}"),
        }

        for (ok, reason) in [(true, ""), (false, "relay disabled")] {
            let ack = encode_server(&ServerMsg::RelayAck {
                ok,
                reason: reason.into(),
            });
            match decode_server(&mut &ack[..]).unwrap() {
                ServerMsg::RelayAck { ok: got, reason: r } => {
                    assert_eq!(got, ok);
                    assert_eq!(r, reason);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn send_keys_ack_roundtrip() {
        for (ok, reason) in [
            (true, "wrote 5 bytes to session 'main' window 0"),
            (false, "no session 'nope' on server 'default'"),
        ] {
            let bytes = encode_server(&ServerMsg::SendKeysAck {
                ok,
                reason: reason.into(),
            });
            match decode_server(&mut &bytes[..]).unwrap() {
                ServerMsg::SendKeysAck { ok: got, reason: r } => {
                    assert_eq!(got, ok);
                    assert_eq!(r, reason);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn send_event_roundtrip() {
        let msg = encode_client(&ClientMsg::SendEvent {
            session: Some("work".into()),
            window: Some(2),
            window_id: None,
            pane_id: None,
            events: vec![
                InputEvent {
                    kind: EV_MOUSE,
                    cb: 0x43, // wheel-up | ctrl
                    x: 10,
                    y: 5,
                    release: false,
                },
                InputEvent {
                    kind: EV_MOUSE,
                    cb: 0,
                    x: 10,
                    y: 5,
                    release: true,
                },
                InputEvent {
                    kind: EV_FOCUS_IN,
                    cb: 0,
                    x: 0,
                    y: 0,
                    release: false,
                },
            ],
        });
        match decode_client(&mut &msg[..]).unwrap() {
            ClientMsg::SendEvent {
                session,
                window,
                events,
                ..
            } => {
                assert_eq!(session.as_deref(), Some("work"));
                assert_eq!(window, Some(2));
                assert_eq!(events.len(), 3);
                assert_eq!(events[0].cb, 0x43);
                assert_eq!((events[0].x, events[0].y), (10, 5));
                assert!(!events[0].release);
                assert!(events[1].release);
                assert_eq!(events[2].kind, EV_FOCUS_IN);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Defaults (no session/window) round-trip too.
        let msg = encode_client(&ClientMsg::SendEvent {
            session: None,
            window: None,
            window_id: None,
            pane_id: None,
            events: vec![],
        });
        match decode_client(&mut &msg[..]).unwrap() {
            ClientMsg::SendEvent {
                session,
                window,
                events,
                ..
            } => {
                assert!(session.is_none());
                assert!(window.is_none());
                assert!(events.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }

        for (ok, reason) in [(true, "sent 2 event(s)"), (false, "no window 9")] {
            let ack = encode_server(&ServerMsg::SendEventAck {
                ok,
                reason: reason.into(),
            });
            match decode_server(&mut &ack[..]).unwrap() {
                ServerMsg::SendEventAck { ok: got, reason: r } => {
                    assert_eq!(got, ok);
                    assert_eq!(r, reason);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn grid_messages_carry_mouse_flags() {
        let snap = encode_server(&ServerMsg::GridSnapshot {
            rows: 24,
            cols: 80,
            cells: vec![],
            cursor_row: 1,
            cursor_col: 2,
            cursor_visible: true,
            mouse_flags: 0x4e, // tracking 1002|1003, SGR fmt, altscroll, app cur
            pane_id: Some(7),
        });
        match decode_server(&mut &snap[..]).unwrap() {
            ServerMsg::GridSnapshot {
                mouse_flags,
                pane_id,
                ..
            } => {
                assert_eq!(mouse_flags, 0x4e);
                assert_eq!(pane_id, Some(7));
            }
            other => panic!("unexpected {other:?}"),
        }

        let upd = encode_server(&ServerMsg::GridUpdate {
            dirty: vec![],
            cursor_row: 0,
            cursor_col: 0,
            cursor_visible: false,
            mouse_flags: 0x12,
            pane_id: Some(3),
        });
        match decode_server(&mut &upd[..]).unwrap() {
            ServerMsg::GridUpdate {
                mouse_flags,
                pane_id,
                ..
            } => {
                assert_eq!(mouse_flags, 0x12);
                assert_eq!(pane_id, Some(3));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn grid_messages_without_flags_decode_zero() {
        // A pre-mouse server sends no trailing byte — decode as 0.
        let mut snap = encode_server(&ServerMsg::GridSnapshot {
            rows: 24,
            cols: 80,
            cells: vec![],
            cursor_row: 0,
            cursor_col: 0,
            cursor_visible: true,
            mouse_flags: 0x55,
            pane_id: None,
        });
        snap.pop(); // strip the trailing mouse_flags byte
        // Fix the length prefix so the frame stays well-formed.
        let len = u32::from_le_bytes([snap[0], snap[1], snap[2], snap[3]]) - 1;
        snap[..4].copy_from_slice(&len.to_le_bytes());
        match decode_server(&mut &snap[..]).unwrap() {
            ServerMsg::GridSnapshot {
                mouse_flags,
                pane_id,
                ..
            } => {
                assert_eq!(mouse_flags, 0);
                assert_eq!(pane_id, None);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn window_layout_and_split_roundtrip() {
        let layout = encode_server(&ServerMsg::WindowLayout {
            rows: 24,
            cols: 80,
            active_pane: 2,
            panes: vec![
                PaneRect {
                    pane_id: 1,
                    x: 0,
                    y: 0,
                    cols: 80,
                    rows: 12,
                },
                PaneRect {
                    pane_id: 2,
                    x: 0,
                    y: 13,
                    cols: 80,
                    rows: 11,
                },
            ],
            zoomed: true,
        });
        match decode_server(&mut &layout[..]).unwrap() {
            ServerMsg::WindowLayout {
                rows,
                cols,
                active_pane,
                panes,
                zoomed,
            } => {
                assert_eq!((rows, cols, active_pane), (24, 80, 2));
                assert_eq!(panes.len(), 2);
                assert_eq!(panes[1].y, 13);
                assert!(zoomed);
            }
            other => panic!("unexpected {other:?}"),
        }

        for (dir, msg) in [
            (0u8, ClientMsg::SplitPane { dir: 0 }),
            (1u8, ClientMsg::SplitPane { dir: 1 }),
        ] {
            let bytes = encode_client(&msg);
            match decode_client(&mut &bytes[..]).unwrap() {
                ClientMsg::SplitPane { dir: d } => assert_eq!(d, dir),
                other => panic!("unexpected {other:?}"),
            }
        }
        for msg in [ClientMsg::FocusNext, ClientMsg::FocusPrev] {
            let bytes = encode_client(&msg);
            let got = decode_client(&mut &bytes[..]).unwrap();
            match (&msg, &got) {
                (ClientMsg::FocusNext, ClientMsg::FocusNext) => {}
                (ClientMsg::FocusPrev, ClientMsg::FocusPrev) => {}
                _ => panic!("unexpected {got:?}"),
            }
        }
        for dir in 0u8..=3 {
            let bytes = encode_client(&ClientMsg::FocusDir { dir });
            match decode_client(&mut &bytes[..]).unwrap() {
                ClientMsg::FocusDir { dir: d } => assert_eq!(d, dir),
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn identify_roundtrip_carries_proto_range() {
        let bytes = encode_client(&ClientMsg::Identify {
            rows: 24,
            cols: 80,
            attach: true,
            auth_token: "tok".into(),
            env: vec![("TERM_PROGRAM".into(), "lrmux".into())],
        });
        let (msg, range) = decode_client_hello(&mut &bytes[..]).unwrap();
        match msg {
            ClientMsg::Identify {
                rows,
                cols,
                attach,
                auth_token,
                env,
            } => {
                assert_eq!((rows, cols, attach), (24, 80, true));
                assert_eq!(auth_token, "tok");
                assert_eq!(env.len(), 1);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(range, proto_range());
        // The plain decoder drops the range but still parses.
        match decode_client(&mut &bytes[..]).unwrap() {
            ClientMsg::Identify { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn legacy_identify_decodes_as_legacy_range() {
        // A pre-versioning client: Identify ends after the env count.
        let mut payload = vec![C_IDENTIFY];
        payload.extend_from_slice(&24u16.to_le_bytes());
        payload.extend_from_slice(&80u16.to_le_bytes());
        payload.push(1);
        payload.extend_from_slice(&0u32.to_le_bytes()); // auth_token
        payload.extend_from_slice(&0u32.to_le_bytes()); // env count
        let bytes = frame(payload);
        let (msg, range) = decode_client_hello(&mut &bytes[..]).unwrap();
        assert_eq!(range, ProtoRange::LEGACY);
        match msg {
            ClientMsg::Identify { rows, cols, .. } => assert_eq!((rows, cols), (24, 80)),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn identify_control_roundtrip_carries_proto_range() {
        let bytes = encode_client(&ClientMsg::IdentifyControl {
            rows: 24,
            cols: 80,
            auth_token: String::new(),
            hostname: "host".into(),
            attach: true,
        });
        let (msg, range) = decode_client_hello(&mut &bytes[..]).unwrap();
        assert_eq!(range, proto_range());
        match msg {
            ClientMsg::IdentifyControl {
                hostname, attach, ..
            } => {
                assert_eq!(hostname, "host");
                assert!(attach);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn non_hello_messages_decode_as_legacy_range() {
        let bytes = encode_client(&ClientMsg::ListSessions);
        let (msg, range) = decode_client_hello(&mut &bytes[..]).unwrap();
        assert_eq!(range, ProtoRange::LEGACY);
        match msg {
            ClientMsg::ListSessions => {}
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn identify_ack_proto_roundtrip_and_legacy() {
        let bytes = encode_server(&ServerMsg::IdentifyAck {
            rows: 24,
            cols: 80,
            version: "v1".into(),
            address: "/tmp/x".into(),
            proto: 7,
            proto_min: 5,
            proto_max: 9,
        });
        match decode_server(&mut &bytes[..]).unwrap() {
            ServerMsg::IdentifyAck {
                proto,
                proto_min,
                proto_max,
                address,
                ..
            } => {
                assert_eq!((proto, proto_min, proto_max), (7, 5, 9));
                assert_eq!(address, "/tmp/x");
            }
            other => panic!("unexpected {other:?}"),
        }

        // Legacy ack: no trailing proto field.
        let mut payload = vec![S_IDENTIFY_ACK];
        payload.extend_from_slice(&24u16.to_le_bytes());
        payload.extend_from_slice(&80u16.to_le_bytes());
        payload.extend_from_slice(&2u32.to_le_bytes());
        payload.extend_from_slice(b"v1");
        payload.extend_from_slice(&3u32.to_le_bytes());
        payload.extend_from_slice(b"/x/");
        let legacy = frame(payload);
        match decode_server(&mut &legacy[..]).unwrap() {
            ServerMsg::IdentifyAck { proto, address, .. } => {
                assert_eq!(proto, PROTO_LEGACY);
                assert_eq!(address, "/x/");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn legacy_session_list_without_attachments_decodes() {
        // Pre-attachments server: each session ends at has_activity and
        // the message ends with the address string.
        let mut payload = vec![S_SESSION_LIST];
        payload.extend_from_slice(&2u32.to_le_bytes()); // count
        for name in ["dev", "ops"] {
            payload.extend_from_slice(&(name.len() as u32).to_le_bytes());
            payload.extend_from_slice(name.as_bytes());
            payload.extend_from_slice(&0u16.to_le_bytes()); // attached
            payload.extend_from_slice(&1_700_000_000u64.to_le_bytes());
            payload.extend_from_slice(&1_700_000_100u64.to_le_bytes());
            payload.push(0); // has_activity
        }
        let addr = "/tmp/lrmux-1/old";
        payload.extend_from_slice(&(addr.len() as u32).to_le_bytes());
        payload.extend_from_slice(addr.as_bytes());
        let bytes = frame(payload);
        match decode_server(&mut &bytes[..]).unwrap() {
            ServerMsg::SessionList { sessions, address } => {
                assert_eq!(address, addr);
                assert_eq!(sessions.len(), 2);
                assert_eq!(sessions[0].name, "dev");
                assert_eq!(sessions[1].name, "ops");
                assert!(sessions.iter().all(|s| s.attachments.is_empty()));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn ping_pong_roundtrip() {
        match decode_client(&mut &encode_client(&ClientMsg::Ping)[..]).unwrap() {
            ClientMsg::Ping => {}
            other => panic!("unexpected {other:?}"),
        }
        match decode_client(&mut &encode_client(&ClientMsg::Pong)[..]).unwrap() {
            ClientMsg::Pong => {}
            other => panic!("unexpected {other:?}"),
        }
        match decode_server(&mut &encode_server(&ServerMsg::Ping)[..]).unwrap() {
            ServerMsg::Ping => {}
            other => panic!("unexpected {other:?}"),
        }
        match decode_server(&mut &encode_server(&ServerMsg::Pong)[..]).unwrap() {
            ServerMsg::Pong => {}
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(PROTO_KEEPALIVE, 2);
        const {
            assert!(PROTO_MAX >= PROTO_KEEPALIVE);
            assert!(PROTO_MAX >= PROTO_PIXEL_GEO);
            assert!(PROTO_MAX >= PROTO_GRAPHICS_PULL);
            assert!(PROTO_MAX >= PROTO_KITTY_KEYS);
            assert!(PROTO_MAX >= PROTO_PANE_IDS);
        }
    }

    #[test]
    fn graphics_want_ready_roundtrip() {
        let want = ClientMsg::GraphicsWant {
            pane_id: 7,
            image_id: 0,
        };
        match decode_client(&mut &encode_client(&want)[..]).unwrap() {
            ClientMsg::GraphicsWant { pane_id, image_id } => {
                assert_eq!((pane_id, image_id), (7, 0));
            }
            other => panic!("unexpected {other:?}"),
        }
        let ready = ServerMsg::GraphicsReady {
            pane_id: 3,
            image_id: 9,
            width: 100,
            height: 50,
            format: 32,
            zlib: false,
            place_cols: 10,
            place_rows: 5,
            bytes: 20_000,
            fingerprint: 0xdead_beef_cafe_u64,
        };
        match decode_server(&mut &encode_server(&ready)[..]).unwrap() {
            ServerMsg::GraphicsReady {
                pane_id,
                image_id,
                width,
                height,
                format,
                zlib,
                place_cols,
                place_rows,
                bytes,
                fingerprint,
            } => {
                assert_eq!(pane_id, 3);
                assert_eq!(image_id, 9);
                assert_eq!((width, height, format, zlib), (100, 50, 32, false));
                assert_eq!((place_cols, place_rows, bytes), (10, 5, 20_000));
                assert_eq!(fingerprint, 0xdead_beef_cafe_u64);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn term_pixel_geometry_roundtrip() {
        let msg = ClientMsg::TermPixelGeometry {
            cell_w: 9,
            cell_h: 18,
            win_w: 1440,
            win_h: 900,
        };
        match decode_client(&mut &encode_client(&msg)[..]).unwrap() {
            ClientMsg::TermPixelGeometry {
                cell_w,
                cell_h,
                win_w,
                win_h,
            } => {
                assert_eq!((cell_w, cell_h, win_w, win_h), (9, 18, 1440, 900));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn negotiate_range_picks_highest_common_version() {
        let r = |min, max| ProtoRange { min, max };
        // Docker's example: server 10–20, client 15–25 → 20.
        assert_eq!(negotiate_range(r(15, 25), r(10, 20)), Some(20));
        // Equal ranges.
        assert_eq!(negotiate_range(r(1, 1), r(1, 1)), Some(1));
        // Client newer, server caps it.
        assert_eq!(negotiate_range(r(1, 9), r(1, 3)), Some(3));
        assert_eq!(negotiate_range(r(1, 3), r(1, 9)), Some(3));
        // No overlap in either direction.
        assert_eq!(negotiate_range(r(1, 2), r(3, 5)), None); // client too old
        assert_eq!(negotiate_range(r(3, 5), r(1, 2)), None); // server too old
        // Touching boundary counts as overlap.
        assert_eq!(negotiate_range(r(1, 3), r(3, 5)), Some(3));
    }

    #[test]
    fn capture_window_scrollback_trailing_compatible() {
        let with_sb = encode_client(&ClientMsg::CaptureWindow {
            session: Some("main".into()),
            window: Some(0),
            format: 0,
            colors: false,
            term_fg: None,
            term_bg: None,
            history_mode: 1,
            line_start: i32::MIN,
            line_end: i32::MAX,
            include_headers: false,
            window_id: None,
            pane_id: None,
        });
        match decode_client(&mut &with_sb[..]).unwrap() {
            ClientMsg::CaptureWindow {
                history_mode,
                line_start,
                line_end,
                include_headers,
                ..
            } => {
                assert_eq!(history_mode, 1);
                assert_eq!((line_start, line_end), (i32::MIN, i32::MAX));
                assert!(!include_headers);
            }
            other => panic!("unexpected {other:?}"),
        }

        let ranged = encode_client(&ClientMsg::CaptureWindow {
            session: None,
            window: None,
            format: 1,
            colors: true,
            term_fg: None,
            term_bg: None,
            history_mode: 1,
            line_start: -100,
            line_end: i32::MAX,
            include_headers: true,
            window_id: None,
            pane_id: None,
        });
        match decode_client(&mut &ranged[..]).unwrap() {
            ClientMsg::CaptureWindow {
                history_mode,
                line_start,
                line_end,
                include_headers,
                colors,
                ..
            } => {
                assert_eq!(history_mode, 1);
                assert_eq!(line_start, -100);
                assert_eq!(line_end, i32::MAX);
                assert!(include_headers);
                assert!(colors);
            }
            other => panic!("unexpected {other:?}"),
        }

        let headers_only = encode_client(&ClientMsg::CaptureWindow {
            session: None,
            window: None,
            format: 0,
            colors: false,
            term_fg: None,
            term_bg: None,
            history_mode: 0,
            line_start: 0,
            line_end: 0,
            include_headers: true,
            window_id: None,
            pane_id: None,
        });
        match decode_client(&mut &headers_only[..]).unwrap() {
            ClientMsg::CaptureWindow {
                history_mode,
                include_headers,
                ..
            } => {
                assert_eq!(history_mode, 0);
                assert!(include_headers);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Legacy payload: no trailer → visible only.
        let mut payload = vec![C_CAPTURE_WINDOW, 0, 0, 0, 0, 0];
        let legacy = frame(payload.clone());
        match decode_client(&mut &legacy[..]).unwrap() {
            ClientMsg::CaptureWindow { history_mode, .. } => assert_eq!(history_mode, 0),
            other => panic!("unexpected {other:?}"),
        }
        // kind 1 trailer → full history.
        payload.push(1);
        let kind1 = frame(payload);
        match decode_client(&mut &kind1[..]).unwrap() {
            ClientMsg::CaptureWindow {
                history_mode,
                line_start,
                line_end,
                ..
            } => {
                assert_eq!(history_mode, 1);
                assert_eq!((line_start, line_end), (i32::MIN, i32::MAX));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn capture_and_send_stable_ids_roundtrip() {
        let cap = encode_client(&ClientMsg::CaptureWindow {
            session: Some("main".into()),
            window: None,
            format: 0,
            colors: false,
            term_fg: None,
            term_bg: None,
            history_mode: 1,
            line_start: -20,
            line_end: i32::MAX,
            include_headers: true,
            window_id: Some(300),
            pane_id: Some(62),
        });
        match decode_client(&mut &cap[..]).unwrap() {
            ClientMsg::CaptureWindow {
                history_mode,
                line_start,
                include_headers,
                window_id,
                pane_id,
                ..
            } => {
                assert_eq!(history_mode, 1);
                assert_eq!(line_start, -20);
                assert!(include_headers);
                assert_eq!(window_id, Some(300));
                assert_eq!(pane_id, Some(62));
            }
            other => panic!("unexpected {other:?}"),
        }

        // Kind 3 alone is ids, not the historical "unknown kind = full history".
        let ids_only = encode_client(&ClientMsg::CaptureWindow {
            session: None,
            window: None,
            format: 0,
            colors: false,
            term_fg: None,
            term_bg: None,
            history_mode: 0,
            line_start: 0,
            line_end: 0,
            include_headers: false,
            window_id: None,
            pane_id: Some(7),
        });
        match decode_client(&mut &ids_only[..]).unwrap() {
            ClientMsg::CaptureWindow {
                history_mode,
                pane_id,
                window_id,
                ..
            } => {
                assert_eq!(history_mode, 0);
                assert_eq!(pane_id, Some(7));
                assert_eq!(window_id, None);
            }
            other => panic!("unexpected {other:?}"),
        }

        let keys = encode_client(&ClientMsg::SendKeys {
            session: Some("main".into()),
            window: None,
            keys: b"hi".to_vec(),
            window_id: Some(4),
            pane_id: Some(8),
        });
        match decode_client(&mut &keys[..]).unwrap() {
            ClientMsg::SendKeys {
                keys,
                window_id,
                pane_id,
                ..
            } => {
                assert_eq!(keys, b"hi");
                assert_eq!(window_id, Some(4));
                assert_eq!(pane_id, Some(8));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn list_windows_tree_roundtrip() {
        let req = encode_client(&ClientMsg::ListWindows {
            session: Some("lrmux".into()),
        });
        match decode_client(&mut &req[..]).unwrap() {
            ClientMsg::ListWindows { session } => {
                assert_eq!(session.as_deref(), Some("lrmux"));
            }
            other => panic!("unexpected {other:?}"),
        }

        let tree = ServerMsg::WindowTree {
            sessions: vec![WindowTreeSession {
                id: 1,
                name: "lrmux".into(),
                windows: vec![WindowTreeWindow {
                    id: 4,
                    index: 0,
                    name: "zsh".into(),
                    cols: 120,
                    rows: 40,
                    zoomed: false,
                    activity: true,
                    viewed: true,
                    panes: vec![
                        WindowTreePane {
                            id: 7,
                            index: 0,
                            cols: 60,
                            rows: 40,
                            active: true,
                            exited: false,
                            command: "zsh".into(),
                        },
                        WindowTreePane {
                            id: 8,
                            index: 1,
                            cols: 60,
                            rows: 40,
                            active: false,
                            exited: false,
                            command: "vim".into(),
                        },
                    ],
                }],
            }],
        };
        match decode_server(&mut &encode_server(&tree)[..]).unwrap() {
            ServerMsg::WindowTree { sessions } => {
                assert_eq!(sessions.len(), 1);
                assert_eq!(sessions[0].windows[0].id, 4);
                assert_eq!(sessions[0].windows[0].panes.len(), 2);
                assert_eq!(sessions[0].windows[0].panes[1].command, "vim");
                assert_eq!(sessions[0].windows[0].panes[1].id, 8);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
