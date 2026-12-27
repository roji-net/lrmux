// Client process: raw mode, input relay, prefix detection, output render.

pub mod composite;
pub mod control;
pub mod copy_mode;
mod input_filter;
pub mod inventory;
pub mod mouse;
pub mod render;
pub mod selector;
pub mod terminal;
pub mod tmux_shim;

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::grid::{Cell, Grid};
use crate::ipc;
use crate::proto::{self, ClientMsg, ServerMsg};
use crate::version;

/// Flash message produced by network/PSK setup (shown after confirm closes).
static NETWORK_SETUP_FLASH: Mutex<Option<String>> = Mutex::new(None);

/// Prefix key: Ctrl-A (0x01).
const PREFIX: u8 = 0x01;

/// Global flag set by SIGWINCH handler.
static WINCH: AtomicBool = AtomicBool::new(false);

/// SIGWINCH signal handler — just sets a flag.
extern "C" fn handle_winch(_: libc::c_int) {
    WINCH.store(true, Ordering::Relaxed);
}

/// Install a SIGWINCH handler.
fn install_winch_handler() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_winch as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
    }
}

/// State of the prefix-key state machine.
enum PrefixState {
    /// Normal mode: all bytes pass through except the prefix.
    Normal,
    /// Prefix was pressed; waiting for the command byte.
    Command,
    /// Prefix then Esc; waiting for `[` (CSI arrow / Shift-Tab).
    Esc,
    /// Prefix then Esc `[`; waiting for final (A/B/C/D/Z).
    Csi,
    /// Collecting an ESC sequence. Used when the focused pane has Kitty
    /// disambiguate on, so Ctrl-A arrives as `CSI 97;5u` rather than 0x01.
    /// `command` is set when the prefix was already pressed.
    Seq { buf: Vec<u8>, command: bool },
}

/// State of the confirmation dialog (for destructive actions).
enum ConfirmState {
    /// No confirmation active.
    None,
    /// "Kill this pane? (y/n)" — waiting for a single keypress.
    KillPane,
    /// "Type session name to confirm kill:" — waiting for text input + Enter.
    KillSession {
        input: String,
        target: String,
        window_count: usize,
    },
    /// "Rename session to:" — editable name prompt.
    RenameSession { input: String },
    /// Network setup scaffolding: choose generate / set PSK.
    NetworkSetupMenu,
    /// Type a PSK then Enter to apply.
    NetworkSetupSetPsk { input: String },
}

/// How an interactive client run ended.
pub enum ClientExit {
    /// Normal exit: explicit detach, stdin gone, error path.
    Done,
    /// The attached session/server went away under the client — the pane
    /// exited, the server shut down, or the socket dropped. Carries where
    /// they were attached so a selector-driven flow can reopen the picker
    /// (an explicit `lrmux attach` still exits to the prompt).
    SessionEnded(SelectHint),
    /// The user asked to leave this server and return to the session
    /// selector (`Ctrl-A /`). Carries where they were attached so the
    /// selector can pre-select that row.
    Selector(SelectHint),
}

/// Where the client was attached when it exited to the selector.
pub struct SelectHint {
    /// Server name (Unix socket) — `None` when attached over TCP.
    pub server: Option<String>,
    /// TCP address the client was attached to — `None` for Unix sockets.
    pub tcp: Option<String>,
    /// Session the client was viewing, if known.
    pub session: Option<String>,
}

/// Terminal-identity vars sent in Identify on interactive attach.
/// The server refreshes its spawn env with them (tmux
/// `update-environment`-style), so panes created later inherit the
/// freshest attaching terminal's capabilities instead of whatever env
/// the server happened to start with. `TERM` is deliberately absent:
/// the pane's TERM describes lrmux's own emulation, not the outer
/// terminal's terminfo name.
pub fn terminal_env_overlay() -> Vec<(String, String)> {
    const KEYS: &[&str] = &[
        "COLORTERM",
        "TERM_PROGRAM",
        "TERM_PROGRAM_VERSION",
        "LC_TERMINAL",
        "TERMINAL_EMULATOR",
        "WEZTERM_EXECUTABLE",
        "KITTY_WINDOW_ID",
        "HOSTNAME",
    ];
    let mut env: Vec<(String, String)> = KEYS
        .iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
        .collect();
    // Always advertise a hostname so session lists can show attached@host
    // even when HOSTNAME is unset in the client environment.
    if !env.iter().any(|(k, _)| k == "HOSTNAME") {
        env.push(("HOSTNAME".into(), crate::compat::hostname()));
    }
    env
}

/// Capture a pane's contents from a server. `tcp` overrides the local
/// Unix socket lookup of `server`. `window: None` captures the client's
/// active window (index 0 for this transient connection).
#[allow(clippy::too_many_arguments)]
pub fn capture_pane(
    server: &str,
    tcp: Option<&str>,
    session: Option<String>,
    window: Option<u8>,
    window_id: Option<u32>,
    pane_id: Option<u32>,
    format: u8,
    colors: bool,
    opts: crate::cmd::CaptureOpts,
) -> io::Result<String> {
    let mut stream = match tcp {
        Some(addr) => ipc::connect_tcp(addr)?,
        None => {
            let sock = ipc::socket_path(server);
            if !ipc::server_exists(&sock) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("server '{server}' is not running"),
                ));
            }
            ipc::ConnStream::Unix(ipc::connect(&sock)?)
        }
    };
    proto::send(
        &mut stream,
        &proto::encode_client(&ClientMsg::Identify {
            rows: 24,
            cols: 80,
            attach: false,
            auth_token: crate::config::effective_psk(),
            env: Vec::new(),
        }),
    )?;
    loop {
        match ipc::stream::decode_with_deadline(
            &mut stream,
            std::time::Duration::from_secs(5),
            |r| proto::decode_server(r),
        )? {
            ServerMsg::IdentifyAck { proto, .. } => {
                if (window_id.is_some() || pane_id.is_some()) && proto < proto::PROTO_PANE_IDS {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!(
                            "server protocol {proto} cannot resolve @window or %pane ids; restart the lrmux server"
                        ),
                    ));
                }
                break;
            }
            ServerMsg::Error { msg } => {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg));
            }
            _ => {}
        }
    }
    proto::send(
        &mut stream,
        &proto::encode_client(&ClientMsg::CaptureWindow {
            session,
            window,
            format,
            colors,
            term_fg: None,
            term_bg: None,
            history_mode: if opts.history.is_visible_only() { 0 } else { 1 },
            line_start: match opts.history {
                crate::server::CaptureHistory::Range { start, .. } => start,
                crate::server::CaptureHistory::Visible => 0,
            },
            line_end: match opts.history {
                crate::server::CaptureHistory::Range { end, .. } => end,
                crate::server::CaptureHistory::Visible => 0,
            },
            include_headers: opts.include_headers,
            window_id,
            pane_id,
        }),
    )?;
    loop {
        match ipc::stream::decode_with_deadline(
            &mut stream,
            std::time::Duration::from_secs(5),
            |r| proto::decode_server(r),
        )? {
            ServerMsg::WindowCapture { content } => return Ok(content),
            ServerMsg::Error { msg } => return Err(io::Error::other(msg)),
            _ => {}
        }
    }
}

/// Run the client: connect to server, relay stdin → server, render grid updates.
/// If `new_session` is provided, a NewSession command is sent right after the handshake.
/// If `select_session` is provided, a SelectSession command is sent to switch to that session.
pub fn run(
    socket_path: &std::path::Path,
    new_session: Option<Option<String>>,
    select_session: Option<String>,
    command: Option<String>,
    cwd: Option<String>,
) -> io::Result<ClientExit> {
    // Connect to the server (Unix socket, or TCP when --tcp is set).
    let mut stream = ipc::connect_any(socket_path)?;

    // Enter raw mode on the controlling terminal.
    let _raw_guard = terminal::enter_raw_mode()?;

    // Enter raw mode. Do NOT use alternate screen — we want the terminal's
    // native scrollback to capture content that scrolls off the top.
    // A scroll region is set (excluding the status bar) so that \x1b[S
    // scrolls only the content area, pushing lines into the terminal's
    // scrollback buffer.
    {
        let mut stdout = client_stdout();
        // Clear screen, hide cursor, set scroll region to exclude status bar.
        let view_rows = crate::term::content_rows(terminal::get_size().0 as usize);
        write!(stdout, "\x1b[2J\x1b[H\x1b[?25l\x1b[1;{}r", view_rows.max(1))?;
        stdout.flush()?;
    }

    // Get terminal size and send Identify.
    let (rows, cols) = terminal::get_size();
    let identify = proto::encode_client(&ClientMsg::Identify {
        rows,
        cols,
        attach: true,
        auth_token: crate::config::effective_psk(),
        env: terminal_env_overlay(),
    });
    proto::send(&mut stream, &identify)?;

    // Wait for IdentifyAck to get grid dimensions and server version.
    let (grid_rows, grid_cols, server_version, mut negotiated_proto, server_proto_range) =
        match proto::decode_server(&mut stream) {
            Ok(ServerMsg::IdentifyAck {
                rows,
                cols,
                version,
                address: _,
                proto: negotiated,
                proto_min,
                proto_max,
            }) => {
                if negotiated < proto::PROTO_MIN {
                    restore_terminal();
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        format!(
                            "server speaks protocol v{negotiated}, this client requires \
                             ≥v{}; upgrade the server",
                            proto::PROTO_MIN
                        ),
                    ));
                }
                if version != "unknown" && version != version::VERSION {
                    eprintln!(
                        "\rlrmux: WARNING — server is running a different version: {version}"
                    );
                }
                if negotiated < proto::PROTO_MAX {
                    eprintln!("\rlrmux: protocol downgraded to v{negotiated}");
                }
                (
                    rows as usize,
                    cols as usize,
                    version,
                    negotiated,
                    proto::ProtoRange {
                        min: proto_min,
                        max: proto_max,
                    },
                )
            }
            Ok(ServerMsg::Error { msg }) => {
                restore_terminal();
                return Err(io::Error::new(io::ErrorKind::ConnectionRefused, msg));
            }
            Ok(_) => {
                restore_terminal();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected IdentifyAck",
                ));
            }
            Err(e) => {
                restore_terminal();
                return Err(e);
            }
        };

    // Filter for terminal replies arriving on stdin — late OSC/CSI/DCS
    // responses to our probes are client-side traffic, not pane input.
    let mut input_filter = input_filter::InputFilter::new();
    // Mouse report decoder — only active while the outer terminal is in
    // a reporting mode (see sync_mouse_modes): reports feed the child
    // (when it tracks the mouse) or local copy-mode selection. Inactive
    // it is a pass-through, so keystrokes see zero added latency.
    let mut mouse_decoder = mouse::Decoder::new();
    // Tracking mask + SGR-Pixels currently applied to the outer terminal
    // (None = not yet synced).
    let mut applied_mouse: Option<(u8, bool)> = None;
    // Outer cell/window pixel size (CSI 14t/16t), used for 1016 hit-tests
    // and reported to the server for pane XTWINOPS answers.
    let mut pixel_geo: Option<PixelGeo> = None;
    // Mouse reporting policy: config mode + Ctrl-A m / [M]-click override
    // + the auto_enable sticky latch.
    let mut mouse_ctl = MouseCtl {
        mode: crate::config::global().behavior.mouse,
        ovr: MouseOverride::Auto,
        latched: false,
    };
    // Pending mouse-press position (x, y): arms a local selection — the
    // drag that follows enters copy mode anchored here. A release without
    // motion is a plain click and does nothing.
    let mut mouse_anchor: Option<(u16, u16)> = None;
    // True while copy mode was entered by a mouse drag (release copies).
    let mut mouse_auto_copy = false;

    // Probe outer TTY defaults (OSC 10/11) so the server can paint HTML
    // captures without waiting for vim to ask. Raw mode is already on —
    // replies won't echo onto the screen. Keystrokes read alongside a
    // reply come back in probe_leftover and re-enter via the filter.
    let mut probe_leftover = Vec::new();
    let mut osc_probe = OscProbe::default();
    report_outer_term_palette(&mut stream, &mut probe_leftover, &mut osc_probe)?;
    input_filter.inject(&probe_leftover);
    // CSI 14t/16t → server answers pane XTWINOPS (terminal-browser sizing).
    probe_leftover.clear();
    if let Some(geo) = probe_outer_pixel_geometry(&mut probe_leftover) {
        pixel_geo = Some(geo);
        if negotiated_proto >= proto::PROTO_PIXEL_GEO {
            let msg = proto::encode_client(&ClientMsg::TermPixelGeometry {
                cell_w: geo.cell_w,
                cell_h: geo.cell_h,
                win_w: geo.win_w,
                win_h: geo.win_h,
            });
            proto::send(&mut stream, &msg)?;
        }
    }
    input_filter.inject(&probe_leftover);

    // Create the local window view (composite grid + per-pane state) + renderer.
    let mut grid = composite::WindowView::single(grid_rows, grid_cols);
    let mut renderer = render::Renderer::new(grid_rows, grid_cols);

    // Track the actual terminal size (including status + IME margin rows).
    let (mut term_rows, mut term_cols) = {
        let (r, c) = terminal::get_size();
        (r as usize, c as usize)
    };
    // Set initial viewport from terminal size.
    update_viewport(&mut renderer, term_rows, term_cols, grid_rows, grid_cols);

    // Status bar text (updated by the server).
    let mut status_text = String::new();
    // Column spans of each window entry in the status bar (1-based,
    // start inclusive / end exclusive), for click-to-switch hit-testing.
    let mut status_spans: Vec<(u16, u16, u8)> = Vec::new();
    // Current session name (from StatusBarUpdate, used for kill-session confirmation).
    let mut current_session = String::new();
    // Number of windows in the current session (from StatusBarUpdate).
    let mut current_window_count: usize = 0;
    // Number of sessions on the server (from StatusBarUpdate).
    let mut session_count: usize = 0;
    // Last active window index (for Ctrl-A Ctrl-A toggle).
    let mut last_window: Option<u8> = None;
    // Current active window index (tracked from StatusBarUpdate).
    let mut current_window: Option<u8> = None;
    // Temporary status bar message (shown for a few seconds, then cleared).
    let mut flash_msg: Option<String> = None;
    let mut flash_deadline: Option<std::time::Instant> = None;
    let mut pending_session_chooser = false;
    // Last title written to the outer terminal (dedup — status bar updates
    // fire on every output burst but the title rarely changes).
    let mut last_title: Option<String> = None;

    // If requested, create a new session on the server right after handshake.
    // Send the client's CWD so the new session opens in the right directory.
    if let Some(name) = new_session {
        let cwd = cwd.or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        });
        let msg = proto::encode_client(&ClientMsg::NewSession {
            name,
            cwd,
            command: command.clone(),
        });
        proto::send(&mut stream, &msg)?;
    } else if let Some(ref cmd) = command {
        // Not creating a new session, but a command was specified.
        // Create a new window with that command.
        let msg = proto::encode_client(&ClientMsg::NewWindowIn {
            session: None,
            command: Some(cmd.clone()),
        });
        proto::send(&mut stream, &msg)?;
    }
    // If requested, switch to an existing session by name.
    if let Some(ref name) = select_session {
        let msg = proto::encode_client(&ClientMsg::SelectSession { name: name.clone() });
        proto::send(&mut stream, &msg)?;
    }

    // Handshake done — the relay loop drains the socket until EAGAIN, so
    // it must be nonblocking or the drain read would freeze the client.
    stream.set_nonblocking(true)?;

    // Clear screen and do initial render.
    {
        let mut stdout = client_stdout();
        stdout.write_all(b"\x1b[2J\x1b[H")?;
        stdout.flush()?;
    }

    // Relay loop: poll stdin + server socket.
    let stdin_fd = io::stdin().as_raw_fd();
    let mut server_buf: Vec<u8> = Vec::new();
    let mut prefix_state = PrefixState::Normal;
    // Kitty keyboard flags of the focused pane (0 = legacy). The outer
    // terminal is switched to match so Ctrl-. / Ctrl-] arrive as CSI u.
    let mut kitty_flags: u16 = 0;
    let mut confirm_state = ConfirmState::None;
    // Copy/scrollback mode state (None when inactive).
    let mut copy_mode: Option<copy_mode::CopyMode> = None;
    // Internal paste buffer (for Prefix ] paste).
    let mut paste_buffer = String::new();
    // Reason for exiting the relay loop, printed after terminal restoration.
    let mut exit_reason: Option<String> = None;
    let mut want_selector = false;
    // Set when the exit is the session/server going away (pane exited,
    // server down, socket dropped) rather than the user leaving.
    let mut ended = false;
    // In-process reconnect after transport loss / keepalive miss.
    let mut reconnect: Option<ReconnectState> = None;
    // Consecutive disconnects while the session lived < 3s — stops the
    // outbuf-kick → reconnect → kick death spiral (terminal-browser).
    let mut disconnect_streak: u32 = 0;
    let mut connected_since = Some(std::time::Instant::now());
    let mut keepalive = {
        let net = &crate::config::global().network;
        crate::keepalive::Keepalive::maybe(
            net.keepalive_secs,
            net.keepalive_timeout_secs,
            negotiated_proto,
        )
    };
    // stream_fd refreshed after reconnect.
    let mut stream_fd = stream.as_raw_fd();
    // Older builds wrote TB frames via Kitty t=f under /tmp/.../gfx — purge
    // any leftovers (no ongoing FS graphics path; SSD wear policy).
    crate::graphics::placeholder::purge_legacy_gfx_cache();
    // Kitty image blobs keyed by image id (from GraphicsTransmit).
    let mut graphics_images: std::collections::HashMap<u32, ClientImage> =
        std::collections::HashMap::new();
    // Ids whose cache entry changed and still need a TTY emit. Coalesced so
    // a scroll burst only paints the latest frame, and skipped entirely when
    // the id is not on the current grid (switched pane — avoids dumping a
    // late APC onto the shell as ANSI noise).
    let mut graphics_dirty: std::collections::HashSet<u32> = std::collections::HashSet::new();
    // When the oldest still-dirty id was first marked (for defer timing).
    let mut graphics_dirty_since: Option<std::time::Instant> = None;
    let mut graphics_last_emit = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(1))
        .unwrap_or_else(std::time::Instant::now);
    // Ids that already have an outer-TTY unicode placement. Retransmits for
    // these use a=t only (Kitty updates pixels in place); re-a=p every frame
    // flashed black for a few ms on Ghostty.
    let mut graphics_placed: std::collections::HashSet<u32> = std::collections::HashSet::new();
    // Local Unix attach → POSIX shm (`t=s`) to the outer TTY. Remote TCP
    // stays on inline `t=d`. Latches off for the session if shm_open fails.
    let mut graphics_use_shm = !stream.is_tcp();

    // Install SIGWINCH handler so terminal resizes are detected.
    install_winch_handler();

    loop {
        // Check if the terminal was resized.
        // With the viewport model, SIGWINCH does NOT send a resize to the server.
        // The client just re-renders its viewport (crop or filler).
        // Only Prefix F sends an explicit canonical resize to the server.
        if WINCH.swap(false, Ordering::Relaxed) {
            let (new_rows, new_cols) = terminal::get_size();
            term_rows = new_rows as usize;
            term_cols = new_cols as usize;
            client_trace_msg("EVT", &format!("sigwinch term={new_cols}x{new_rows}"));
            // Update scroll region to exclude status bar + IME margin.
            {
                let view_rows = crate::term::content_rows(term_rows).max(1);
                let mut stdout = client_stdout();
                write!(stdout, "\x1b[1;{}r", view_rows)?;
                stdout.flush()?;
            }
            update_viewport(
                &mut renderer,
                term_rows,
                term_cols,
                grid.rows(),
                grid.cols(),
            );
            if let Some(ref cm) = copy_mode {
                // In copy mode: re-render the copy mode view.
                let view_rows = crate::term::content_rows(term_rows);
                let mut stdout = client_stdout();
                cm.render(
                    &mut stdout,
                    &grid,
                    view_rows,
                    term_rows,
                    term_cols,
                    &status_text,
                )?;
            } else {
                // Clear screen and re-render everything.
                let mut stdout = client_stdout();
                stdout.write_all(b"\x1b[2J\x1b[H")?;
                graphics_placed.clear();
                for id in placeholder_ids_on_grid(&grid.composite) {
                    if graphics_images.contains_key(&id) {
                        graphics_dirty.insert(id);
                    }
                }
                renderer.invalidate();
                grid.mark_all_dirty();
                let _ = renderer.render(&mut stdout, &mut grid)?;
                render_filler(&mut stdout, grid.rows(), grid.cols(), term_rows, term_cols)?;
                render_status_bar(
                    &mut stdout,
                    &status_text,
                    term_rows,
                    term_cols,
                    &grid,
                    mouse_reporting_on(applied_mouse),
                )?;
            }
        }

        // Stable session — clear the kick streak so a later blip starts fresh.
        if let Some(t) = connected_since
            && t.elapsed() > std::time::Duration::from_secs(5)
            && disconnect_streak > 0
        {
            disconnect_streak = 0;
        }

        // ── Reconnecting: dim overlay + backoff retries ─────────────
        if let Some(ref mut rc) = reconnect {
            render_reconnect_overlay(&grid, &status_text, term_rows, term_cols, rc, socket_path)?;
            let now = std::time::Instant::now();
            let wait = rc
                .next_at
                .saturating_duration_since(now)
                .as_millis()
                .min(500) as i32;
            let mut pfd = libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ret = unsafe { libc::poll(&mut pfd, 1, wait.max(50)) };
            if ret < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(err);
            }
            if pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                // Controlling TTY gone — leave.
                break;
            }
            if pfd.revents & libc::POLLIN != 0 {
                let mut buf = [0u8; 64];
                match io::stdin().read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if reconnect_wants_quit(&buf[..n]) {
                            exit_reason = Some("disconnected (quit)".to_string());
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            if std::time::Instant::now() >= rc.next_at {
                match try_reconnect(socket_path, &current_session) {
                    Ok((new_stream, proto)) => {
                        stream = new_stream;
                        stream_fd = stream.as_raw_fd();
                        negotiated_proto = proto;
                        graphics_use_shm = !stream.is_tcp();
                        server_buf.clear();
                        keepalive = {
                            let net = &crate::config::global().network;
                            crate::keepalive::Keepalive::maybe(
                                net.keepalive_secs,
                                net.keepalive_timeout_secs,
                                negotiated_proto,
                            )
                        };
                        reconnect = None;
                        connected_since = Some(std::time::Instant::now());
                        copy_mode = None;
                        confirm_state = ConfirmState::None;
                        prefix_state = PrefixState::Normal;
                        renderer.invalidate();
                        grid.mark_all_dirty();
                        graphics_images.clear();
                        graphics_placed.clear();
                        let _ = send_cmd(&mut stream, &ClientMsg::Refresh);
                        if let Some(geo) = pixel_geo
                            && negotiated_proto >= proto::PROTO_PIXEL_GEO
                        {
                            let msg = proto::encode_client(&ClientMsg::TermPixelGeometry {
                                cell_w: geo.cell_w,
                                cell_h: geo.cell_h,
                                win_w: geo.win_w,
                                win_h: geo.win_h,
                            });
                            let _ = proto::send(&mut stream, &msg);
                        }
                        // Brief flash that we are back.
                        flash_msg = Some("reconnected".to_string());
                        flash_deadline =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
                        continue;
                    }
                    Err(e) => {
                        rc.push_error(e.to_string());
                        rc.attempt = rc.attempt.saturating_add(1);
                        let delay = crate::keepalive::reconnect_backoff(rc.attempt);
                        rc.next_at = std::time::Instant::now() + delay;
                    }
                }
            }
            continue;
        }

        let mut fds = [
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stream_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        // Poll timeout: 500ms for flash expiry, tightened while the
        // input filter holds a possible partial terminal reply; also
        // bound by keepalive so probes fire on schedule.
        let mut timeout_ms = input_filter
            .hold_remaining_ms()
            .unwrap_or(500)
            .min(mouse_decoder.hold_remaining_ms().unwrap_or(500))
            .min(500);
        if let Some(ref ka) = keepalive {
            timeout_ms = timeout_ms.min(ka.poll_timeout_ms(std::time::Instant::now()));
        }
        // Wake in time to paint a rate-limited graphics frame.
        if !graphics_dirty.is_empty() {
            let wait = GRAPHICS_MIN_EMIT_INTERVAL.saturating_sub(graphics_last_emit.elapsed());
            timeout_ms = timeout_ms.min(wait.as_millis() as i32).max(0);
        }
        let ret = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if ret < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }

        // A held partial sequence that never completed was user input —
        // release it; the staged bytes are picked up below.
        input_filter.flush_expired();
        mouse_decoder.flush_expired();

        // Rate-limited graphics flush even when the socket is quiet (a
        // dirty id arrived earlier and was deferred by the fps cap).
        if !graphics_dirty.is_empty() {
            let empty_rebind = std::collections::BTreeSet::new();
            flush_dirty_graphics_and_want(
                &mut graphics_dirty,
                &mut graphics_dirty_since,
                &graphics_images,
                &mut graphics_placed,
                &empty_rebind,
                &grid.composite,
                &mut graphics_last_emit,
                false,
                &mut graphics_use_shm,
                &mut stream,
                grid.active_pane,
                negotiated_proto,
            );
        }

        // Check if flash message expired.
        if let Some(deadline) = flash_deadline
            && std::time::Instant::now() >= deadline
        {
            flash_msg = None;
            flash_deadline = None;
            // Re-render the normal status bar.
            let mut stdout = client_stdout();
            render_status_bar(
                &mut stdout,
                &status_text,
                term_rows,
                term_cols,
                &grid,
                mouse_reporting_on(applied_mouse),
            )?;
        }

        // If we have a flash message, render it on the status bar.
        if let Some(ref msg) = flash_msg {
            let mut stdout = client_stdout();
            render_flash_status_bar(
                &mut stdout,
                msg,
                &status_text,
                term_rows,
                term_cols,
                &grid,
                mouse_reporting_on(applied_mouse),
            )?;
        }

        // stdin → prefix detection → server (as PaneInput or commands).
        // Also runs when the filter staged bytes without stdin activity —
        // probe leftovers or an expired hold.
        let mut stdin_eof = false;
        if fds[0].revents & libc::POLLIN != 0
            || input_filter.has_staged()
            || mouse_decoder.has_staged()
        {
            let mut raw = Vec::new();
            if fds[0].revents & libc::POLLIN != 0 {
                let mut buf = [0u8; 8192];
                let n = unsafe { libc::read(stdin_fd, buf.as_mut_ptr() as *mut _, buf.len()) };
                if n > 0 {
                    raw.extend_from_slice(&buf[..n as usize]);
                    client_trace("KEY", &buf[..n as usize]);
                } else if n == 0 {
                    stdin_eof = true;
                }
            }
            let filtered = input_filter.feed(&raw);
            // Split mouse reports out of the input stream: they are
            // re-encoded for the pane (or handled locally) rather than
            // reaching the child as stray escape bytes.
            let (filtered, mouse_events) = mouse_decoder.feed(&filtered);
            if !filtered.is_empty() {
                client_trace("IN", &filtered);
            }
            if !filtered.is_empty() || !mouse_events.is_empty() {
                let input = &filtered[..];

                // Route decoded mouse events: to the pane when it tracks
                // the mouse, or to local copy-mode selection otherwise
                // (and always locally while copy mode is active).
                let view_rows = crate::term::content_rows(term_rows);
                let mut mouse_copy_action: Option<copy_mode::CopyAction> = None;
                // Copy-mode view dirty: drags/wheel arrive in bursts, so
                // render once after the batch instead of per event — a full
                // repaint per motion event is what made selection flicker.
                let mut redraw_cm = false;
                for ev in &mouse_events {
                    // Map SGR-Pixels coords back to cells for UI hit-tests.
                    let (cell_x, cell_y) = match (grid.mouse_pixels, pixel_geo) {
                        (true, Some(g)) if g.cell_w > 0 && g.cell_h > 0 => {
                            let cx = ((ev.x.saturating_sub(1) as usize) / g.cell_w as usize) + 1;
                            let cy = ((ev.y.saturating_sub(1) as usize) / g.cell_h as usize) + 1;
                            (cx as u16, cy as u16)
                        }
                        _ => (ev.x, ev.y),
                    };
                    // The status bar row is lrmux's own UI — clicks there
                    // never reach the pane (the bounds check below already
                    // drops them), so handling them here is passthrough-safe.
                    if cell_y as usize == crate::term::status_bar_row(term_rows) {
                        if ev.is_wheel() {
                            // Wheel on the bar cycles windows, tmux-style.
                            let msg = if ev.is_wheel_up() {
                                ClientMsg::PrevWindow
                            } else {
                                ClientMsg::NextWindow
                            };
                            send_cmd(&mut stream, &msg)?;
                        } else if !ev.release && !ev.is_motion() && ev.cb & 3 == 0 {
                            // The [M] control occupies the last 3 columns —
                            // a click there forces reporting off (clicks
                            // then can't reach us; Ctrl-A m re-enables).
                            if cell_x as usize + 2 >= term_cols && term_cols >= 8 {
                                mouse_ctl.ovr = MouseOverride::ForceOff;
                                flash_msg = Some("mouse off — Ctrl-A m to re-enable".to_string());
                                flash_deadline = Some(
                                    std::time::Instant::now() + std::time::Duration::from_secs(3),
                                );
                                sync_mouse_modes(
                                    &mut applied_mouse,
                                    &grid,
                                    &mut mouse_decoder,
                                    copy_mode.is_some(),
                                    &mut mouse_ctl,
                                );
                                continue;
                            }
                            // Left press on a window entry switches to it.
                            if let Some(&(_, _, idx)) = status_spans
                                .iter()
                                .find(|&&(s, e, _)| cell_x >= s && cell_x < e)
                            {
                                send_cmd(&mut stream, &ClientMsg::SelectWindow { index: idx })?;
                            }
                        }
                        continue;
                    }
                    let local = copy_mode.is_some() || !grid.wants_mouse();
                    if !local {
                        // Forward to the pane in the child's encoding.
                        // Motion events only when the child asked for drag
                        // (1002) or any-motion (1003) reporting.
                        if ev.is_motion() && grid.mouse_tracking & 0b110 == 0 {
                            continue;
                        }
                        let in_pane = if grid.mouse_pixels {
                            match pixel_geo {
                                Some(g) if g.cell_w > 0 && g.cell_h > 0 => {
                                    let max_x = grid.cols() as u32 * g.cell_w as u32;
                                    let max_y = grid.rows().min(view_rows) as u32 * g.cell_h as u32;
                                    ev.x > 0
                                        && (ev.x as u32) <= max_x
                                        && ev.y > 0
                                        && (ev.y as u32) <= max_y
                                }
                                // No cell size yet — forward and let the
                                // child decide (better than dropping).
                                _ => ev.x > 0 && ev.y > 0,
                            }
                        } else {
                            ev.x > 0
                                && ev.x as usize <= grid.cols()
                                && ev.y > 0
                                && ev.y as usize <= grid.rows().min(view_rows)
                        };
                        if !in_pane {
                            continue; // status bar / filler region
                        }
                        // Outer 1016 is only enabled when the child asked
                        // for pixels, so coords already match; SGR wire
                        // shape either way (fmt 6).
                        let fmt = if grid.mouse_pixels { 6 } else { grid.mouse_fmt };
                        let data = mouse::encode_report(fmt, ev);
                        let msg = proto::encode_client(&ClientMsg::PaneInput { data });
                        proto::send(&mut stream, &msg)?;
                        continue;
                    }
                    // Local handling.
                    if ev.is_wheel() {
                        if grid.mouse_altscroll && !grid.wants_mouse() && copy_mode.is_none() {
                            // DECSET 1007 without tracking: wheel → arrows.
                            let arrow = match (ev.is_wheel_up(), grid.app_cursor_keys) {
                                (true, true) => b"\x1bOA".as_slice(),
                                (true, false) => b"\x1b[A".as_slice(),
                                (false, true) => b"\x1bOB".as_slice(),
                                (false, false) => b"\x1b[B".as_slice(),
                            };
                            // xterm emits three presses per wheel tick.
                            let mut data = Vec::with_capacity(arrow.len() * 3);
                            for _ in 0..3 {
                                data.extend_from_slice(arrow);
                            }
                            let msg = proto::encode_client(&ClientMsg::PaneInput { data });
                            proto::send(&mut stream, &msg)?;
                            continue;
                        }
                        // Inside copy mode the wheel scrolls the copy-mode
                        // view (exits when it reaches the bottom).
                        if let Some(cm) = copy_mode.as_mut() {
                            let total = grid.scrollback.len() + grid.rows();
                            if ev.is_wheel_up() {
                                cm.vrow = cm.vrow.saturating_sub(3);
                            } else {
                                if cm.vrow >= total.saturating_sub(1) {
                                    // Already at the bottom — leave copy mode.
                                    mouse_copy_action = Some(copy_mode::CopyAction::Quit);
                                    break;
                                }
                                cm.vrow = (cm.vrow + 3).min(total - 1);
                            }
                            cm.ensure_cursor_visible(view_rows);
                            redraw_cm = true;
                            continue;
                        }
                        // A wheel report still reached us, so reporting is
                        // on (always_on / auto_enable / forced on) while
                        // this pane doesn't track the mouse — translate
                        // wheel-up into copy-mode scrollback, tmux-style.
                        if ev.is_wheel_up() {
                            let cm = copy_mode.get_or_insert_with(|| {
                                copy_mode::CopyMode::new(
                                    grid.scrollback.len(),
                                    grid.cursor_row,
                                    grid.cursor_col,
                                )
                            });
                            cm.vrow = cm.vrow.saturating_sub(3);
                            cm.ensure_cursor_visible(view_rows);
                            redraw_cm = true;
                        }
                        continue;
                    }
                    if ev.is_motion() {
                        // Drag: arm/extend the local selection.
                        if let Some((ax, ay)) = mouse_anchor.take() {
                            // First motion after a press — enter copy mode
                            // anchored at the press position.
                            if copy_mode.is_none() {
                                copy_mode = Some(copy_mode::CopyMode::new(
                                    grid.scrollback.len(),
                                    grid.cursor_row,
                                    grid.cursor_col,
                                ));
                            }
                            mouse_auto_copy = true;
                            let cm = copy_mode.as_mut().unwrap();
                            cm.vrow = (grid.scrollback.len() + ay.saturating_sub(1) as usize)
                                .min(grid.scrollback.len() + grid.rows() - 1);
                            cm.vcol = (ax.saturating_sub(1) as usize).min(grid.cols() - 1);
                            cm.selection_start = Some((cm.vrow, cm.vcol));
                        }
                        if let Some(cm) = copy_mode.as_mut()
                            && cm.selection_start.is_some()
                        {
                            let before = (cm.vrow, cm.vcol, cm.viewport_top);
                            let total = grid.scrollback.len() + grid.rows();
                            cm.vrow = (cm.viewport_top + cell_y.saturating_sub(1) as usize)
                                .min(total - 1);
                            cm.vcol = (cell_x.saturating_sub(1) as usize).min(grid.cols() - 1);
                            cm.ensure_cursor_visible(view_rows);
                            // Skip the redraw when the motion stayed inside
                            // the same cell — nothing changed on screen.
                            if (cm.vrow, cm.vcol, cm.viewport_top) != before {
                                redraw_cm = true;
                            }
                        }
                        continue;
                    }
                    if ev.release {
                        if mouse_auto_copy {
                            // Drag ended — copy the selection and leave.
                            mouse_auto_copy = false;
                            if let Some(cm) = &copy_mode
                                && let Some(text) = cm.copy_selection(&grid)
                                && !text.is_empty()
                            {
                                mouse_copy_action = Some(copy_mode::CopyAction::Copy(text));
                                break;
                            }
                            mouse_copy_action = Some(copy_mode::CopyAction::Quit);
                            break;
                        }
                        // Release without a drag: plain click — cancel the
                        // pending anchor (and any selection if in copy mode).
                        if let Some(cm) = copy_mode.as_mut() {
                            cm.selection_start = None;
                            cm.vrow = (cm.viewport_top + cell_y.saturating_sub(1) as usize)
                                .min(grid.scrollback.len() + grid.rows() - 1);
                            cm.vcol = (cell_x.saturating_sub(1) as usize).min(grid.cols() - 1);
                            cm.ensure_cursor_visible(view_rows);
                            redraw_cm = true;
                        }
                        mouse_anchor = None;
                        continue;
                    }
                    // Button press: arm a selection anchor (drag enters
                    // copy mode; release without drag = plain click).
                    // Left button only.
                    if ev.cb & 3 == 0 {
                        mouse_anchor = Some((cell_x, cell_y));
                    }
                }
                // Apply copy-mode exit/copy triggered by the mouse.
                if let Some(action) = mouse_copy_action {
                    match action {
                        copy_mode::CopyAction::Quit => {
                            copy_mode = None;
                            restore_normal_view(
                                &mut renderer,
                                &mut grid,
                                &status_text,
                                term_rows,
                                term_cols,
                                mouse_reporting_on(applied_mouse),
                            )?;
                        }
                        copy_mode::CopyAction::Copy(text) => {
                            paste_buffer = text.clone();
                            let _ = copy_mode::copy_to_clipboard(&text);
                            copy_mode = None;
                            restore_normal_view(
                                &mut renderer,
                                &mut grid,
                                &status_text,
                                term_rows,
                                term_cols,
                                mouse_reporting_on(applied_mouse),
                            )?;
                        }
                        copy_mode::CopyAction::Continue => {}
                    }
                }
                // One repaint per input batch for copy-mode view changes.
                if redraw_cm && let Some(cm) = copy_mode.as_ref() {
                    let mut stdout = client_stdout();
                    cm.render(
                        &mut stdout,
                        &grid,
                        view_rows,
                        term_rows,
                        term_cols,
                        &status_text,
                    )?;
                }

                if copy_mode.is_some() {
                    // In copy mode: all input goes to copy mode key handling.
                    // Arrow keys send escape sequences (\x1b[A/B/C/D) which must
                    // be distinguished from a standalone Esc (\x1b) that quits.
                    let view_rows = crate::term::content_rows(term_rows);
                    let mut copy_action: Option<copy_mode::CopyAction> = None;
                    let mut i = 0;
                    while i < input.len() {
                        if let Some(ref mut cm) = copy_mode {
                            // Check for escape sequence (arrow keys, Home/End, Page Up/Down).
                            if input[i] == 0x1b && i + 2 < input.len() && input[i + 1] == b'[' {
                                let handled = match input[i + 2] {
                                    b'A' => {
                                        cm.move_cursor(-1, 0, &grid);
                                        cm.ensure_cursor_visible(view_rows);
                                        true
                                    }
                                    b'B' => {
                                        cm.move_cursor(1, 0, &grid);
                                        cm.ensure_cursor_visible(view_rows);
                                        true
                                    }
                                    b'C' => {
                                        cm.move_cursor(0, 1, &grid);
                                        true
                                    }
                                    b'D' => {
                                        cm.move_cursor(0, -1, &grid);
                                        true
                                    }
                                    b'H' => {
                                        cm.vcol = 0;
                                        true
                                    } // Home
                                    b'F' => {
                                        cm.vcol = cm.last_non_blank(&grid, cm.vrow);
                                        true
                                    } // End
                                    _ => false,
                                };
                                if handled {
                                    i += 3;
                                    let mut stdout = client_stdout();
                                    cm.render(
                                        &mut stdout,
                                        &grid,
                                        view_rows,
                                        term_rows,
                                        term_cols,
                                        &status_text,
                                    )?;
                                    continue;
                                }
                            }
                            // Check for Page Up/Down: \x1b[5~ or \x1b[6~
                            if input[i] == 0x1b && i + 3 < input.len() && input[i + 1] == b'[' {
                                let handled = match (input[i + 2], input[i + 3]) {
                                    (b'5', b'~') => {
                                        let page = view_rows.max(1);
                                        cm.move_cursor(-(page as i32), 0, &grid);
                                        cm.ensure_cursor_visible(view_rows);
                                        true
                                    }
                                    (b'6', b'~') => {
                                        let page = view_rows.max(1);
                                        cm.move_cursor(page as i32, 0, &grid);
                                        cm.ensure_cursor_visible(view_rows);
                                        true
                                    }
                                    _ => false,
                                };
                                if handled {
                                    i += 4;
                                    let mut stdout = client_stdout();
                                    cm.render(
                                        &mut stdout,
                                        &grid,
                                        view_rows,
                                        term_rows,
                                        term_cols,
                                        &status_text,
                                    )?;
                                    continue;
                                }
                            }
                            // Standalone Esc (not followed by [) → quit copy mode.
                            // Esc at the end of buffer is also treated as quit.
                            if input[i] == 0x1b && (i + 1 >= input.len() || input[i + 1] != b'[') {
                                copy_action = Some(copy_mode::CopyAction::Quit);
                                break;
                            }
                            // \x1b[ followed by unknown byte — skip the \x1b and let
                            // the normal byte-by-byte handler deal with the rest.
                            let action = cm.process_key(input[i], &grid, view_rows);
                            match action {
                                copy_mode::CopyAction::Continue => {
                                    let mut stdout = client_stdout();
                                    cm.render(
                                        &mut stdout,
                                        &grid,
                                        view_rows,
                                        term_rows,
                                        term_cols,
                                        &status_text,
                                    )?;
                                }
                                _ => {
                                    copy_action = Some(action);
                                    break;
                                }
                            }
                        }
                        i += 1;
                    }
                    // Handle copy mode exit (outside the borrow).
                    if let Some(action) = copy_action {
                        match action {
                            copy_mode::CopyAction::Quit => {
                                copy_mode = None;
                                restore_normal_view(
                                    &mut renderer,
                                    &mut grid,
                                    &status_text,
                                    term_rows,
                                    term_cols,
                                    mouse_reporting_on(applied_mouse),
                                )?;
                            }
                            copy_mode::CopyAction::Copy(text) => {
                                paste_buffer = text.clone();
                                let _ = copy_mode::copy_to_clipboard(&text);
                                copy_mode = None;
                                restore_normal_view(
                                    &mut renderer,
                                    &mut grid,
                                    &status_text,
                                    term_rows,
                                    term_cols,
                                    mouse_reporting_on(applied_mouse),
                                )?;
                            }
                            copy_mode::CopyAction::Continue => {}
                        }
                    }
                } else if matches!(confirm_state, ConfirmState::None) {
                    let (
                        passthrough,
                        detach,
                        to_selector,
                        confirm,
                        remaining,
                        enter_copy_mode,
                        paste,
                        mut flash,
                        show_help,
                        request_session_chooser,
                        toggle_mouse,
                        show_pane_numbers,
                    ) = process_prefix(
                        input,
                        &mut prefix_state,
                        &mut stream,
                        current_window_count,
                        session_count,
                        last_window,
                        kitty_flags,
                    )?;
                    if show_pane_numbers {
                        show_pane_numbers_overlay(&grid, &mut stream)?;
                        renderer.invalidate();
                        let view_rows = crate::term::content_rows(term_rows);
                        let mut stdout = client_stdout();
                        if grid.pane_count() > 1 && !grid.zoomed {
                            write!(stdout, "\x1b[r\x1b[2J\x1b[H")?;
                        } else {
                            write!(stdout, "\x1b[r\x1b[2J\x1b[H\x1b[1;{}r", view_rows.max(1))?;
                        }
                        graphics_placed.clear();
                        let _ = renderer.render(&mut stdout, &mut grid.composite)?;
                        render_status_bar(
                            &mut stdout,
                            &status_text,
                            term_rows,
                            term_cols,
                            &grid,
                            mouse_reporting_on(applied_mouse),
                        )?;
                        send_cmd(&mut stream, &ClientMsg::Refresh)?;
                    }
                    if toggle_mouse {
                        mouse_ctl.ovr = mouse_ctl.ovr.next();
                        flash = Some(match mouse_ctl.ovr {
                            MouseOverride::Auto => "mouse: auto (config)".to_string(),
                            MouseOverride::ForceOn => "mouse: forced ON".to_string(),
                            MouseOverride::ForceOff => {
                                "mouse: forced OFF (clicks dead — Ctrl-A m cycles)".to_string()
                            }
                        });
                        // Apply before the flash render below so the [M]
                        // button repaints in the same pass.
                        sync_mouse_modes(
                            &mut applied_mouse,
                            &grid,
                            &mut mouse_decoder,
                            copy_mode.is_some(),
                            &mut mouse_ctl,
                        );
                    }
                    if show_help {
                        show_help_overlay(&server_version, negotiated_proto, server_proto_range);
                        restore_after_overlay(
                            &mut renderer,
                            &mut grid,
                            &status_text,
                            term_rows,
                            term_cols,
                            applied_mouse,
                            &mut stream,
                        )?;
                    }
                    if request_session_chooser {
                        pending_session_chooser = true;
                    }
                    if let Some(msg) = flash {
                        flash_msg = Some(msg);
                        flash_deadline =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(2));
                        let mut stdout = client_stdout();
                        render_flash_status_bar(
                            &mut stdout,
                            flash_msg.as_ref().unwrap(),
                            &status_text,
                            term_rows,
                            term_cols,
                            &grid,
                            mouse_reporting_on(applied_mouse),
                        )?;
                    }
                    if !passthrough.is_empty() {
                        let msg = proto::encode_client(&ClientMsg::PaneInput { data: passthrough });
                        proto::send(&mut stream, &msg)?;
                    }
                    if detach {
                        let msg = proto::encode_client(&ClientMsg::Detach);
                        proto::send(&mut stream, &msg)?;
                        if to_selector {
                            want_selector = true;
                        } else {
                            exit_reason = Some("detached".to_string());
                        }
                        break;
                    }
                    if enter_copy_mode {
                        copy_mode = Some(copy_mode::CopyMode::new(
                            grid.scrollback.len(),
                            grid.cursor_row,
                            grid.cursor_col,
                        ));
                        let view_rows = crate::term::content_rows(term_rows);
                        let mut stdout = client_stdout();
                        copy_mode.as_ref().unwrap().render(
                            &mut stdout,
                            &grid,
                            view_rows,
                            term_rows,
                            term_cols,
                            &status_text,
                        )?;
                    }
                    if paste && !paste_buffer.is_empty() {
                        let msg = proto::encode_client(&ClientMsg::PaneInput {
                            data: paste_buffer.as_bytes().to_vec(),
                        });
                        proto::send(&mut stream, &msg)?;
                    }
                    if let Some(mut c) = confirm {
                        // Fill in the session name and window count for kill-session confirmation.
                        if let ConfirmState::KillSession {
                            target,
                            window_count,
                            ..
                        } = &mut c
                        {
                            target.clone_from(&current_session);
                            *window_count = current_window_count;
                        }
                        // Pre-fill rename prompt with the current session name.
                        if let ConfirmState::RenameSession { input } = &mut c {
                            input.clone_from(&current_session);
                        }
                        confirm_state = c;
                        render_confirm_prompt(&confirm_state, term_rows);
                        // Process any remaining bytes that arrived after the
                        // confirm trigger in the same read buffer.
                        if !remaining.is_empty() {
                            let action =
                                process_confirm(&remaining, &mut confirm_state, &mut stream)?;
                            match action {
                                ConfirmAction::Confirmed | ConfirmAction::Cancelled => {
                                    confirm_state = ConfirmState::None;
                                    let mut stdout = client_stdout();
                                    render_status_bar(
                                        &mut stdout,
                                        &status_text,
                                        term_rows,
                                        term_cols,
                                        &grid,
                                        mouse_reporting_on(applied_mouse),
                                    )?;
                                }
                                ConfirmAction::Continue => {
                                    render_confirm_prompt(&confirm_state, term_rows);
                                }
                            }
                        }
                    }
                } else {
                    // In confirm mode: all input goes to the confirm handler.
                    let action = process_confirm(input, &mut confirm_state, &mut stream)?;
                    match action {
                        ConfirmAction::Confirmed => {
                            confirm_state = ConfirmState::None;
                            if let Some(msg) = take_network_setup_flash() {
                                flash_msg = Some(msg);
                                flash_deadline = Some(
                                    std::time::Instant::now() + std::time::Duration::from_secs(8),
                                );
                            }
                            let mut stdout = client_stdout();
                            render_status_bar(
                                &mut stdout,
                                &status_text,
                                term_rows,
                                term_cols,
                                &grid,
                                mouse_reporting_on(applied_mouse),
                            )?;
                        }
                        ConfirmAction::Cancelled => {
                            confirm_state = ConfirmState::None;
                            let mut stdout = client_stdout();
                            render_status_bar(
                                &mut stdout,
                                &status_text,
                                term_rows,
                                term_cols,
                                &grid,
                                mouse_reporting_on(applied_mouse),
                            )?;
                        }
                        ConfirmAction::Continue => {
                            render_confirm_prompt(&confirm_state, term_rows);
                        }
                    }
                }
            }
        }
        // Copy mode toggles via input — keep outer mouse reporting in
        // sync (it backs drag-select while copy mode is active).
        if sync_mouse_modes(
            &mut applied_mouse,
            &grid,
            &mut mouse_decoder,
            copy_mode.is_some(),
            &mut mouse_ctl,
        ) {
            // The [M] indicator changed state — repaint the bar.
            let mut stdout = client_stdout();
            if let Some(ref msg) = flash_msg {
                render_flash_status_bar(
                    &mut stdout,
                    msg,
                    &status_text,
                    term_rows,
                    term_cols,
                    &grid,
                    mouse_reporting_on(applied_mouse),
                )?;
            } else {
                render_status_bar(
                    &mut stdout,
                    &status_text,
                    term_rows,
                    term_cols,
                    &grid,
                    mouse_reporting_on(applied_mouse),
                )?;
            }
        }
        if stdin_eof {
            break;
        }

        // Server → grid → renderer → stdout
        if fds[1].revents & libc::POLLIN != 0 {
            // Drain the socket fully (bounded) and render once per batch —
            // a burst arrives as many frames in one read, and rendering per
            // frame is what makes the client fall behind.
            // Large reads: TB frames are ~15 MiB; 64 KiB + 4 MiB/poll cap
            // left multi-second gaps on the default 8 KiB Unix buffers.
            let mut buf = [0u8; 1024 * 1024];
            let mut total = 0usize;
            // 0 = EOF, -1 = EAGAIN or error — checked after parsing.
            let mut last: isize = -1;
            loop {
                let n = match stream.read(&mut buf) {
                    Ok(n) => n as isize,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => -1,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => 0,
                };
                if n > 0 {
                    total += n as usize;
                    server_buf.extend_from_slice(&buf[..n as usize]);
                    if total < 32 * 1024 * 1024 {
                        continue;
                    }
                    // Keep the event loop responsive; poll refires.
                    break;
                }
                last = n;
                break;
            }
            if total > 0 {
                if let Some(ref mut ka) = keepalive {
                    ka.note_rx();
                }
                let mut needs_render = false;
                loop {
                    let next = proto::with_cell_marks(negotiated_proto, || {
                        try_parse_server_frame(&mut server_buf)
                    })?;
                    let Some(msg) = next else { break };
                    match msg {
                        ServerMsg::WindowLayout {
                            rows,
                            cols,
                            active_pane,
                            panes,
                            zoomed,
                        } => {
                            client_trace_msg(
                                "EVT",
                                &format!(
                                    "layout {rows}x{cols} panes={} active=%{active_pane} zoomed={zoomed}",
                                    panes.len()
                                ),
                            );
                            grid.apply_layout(rows, cols, active_pane, &panes, zoomed);
                            renderer.resize(grid.win_rows, grid.win_cols);
                            update_viewport(
                                &mut renderer,
                                term_rows,
                                term_cols,
                                grid.win_rows,
                                grid.win_cols,
                            );
                            renderer.invalidate();
                            let mut stdout = client_stdout();
                            let view_rows = crate::term::content_rows(term_rows);
                            if grid.pane_count() > 1 {
                                write!(stdout, "\x1b[r\x1b[2J\x1b[H")?;
                            } else {
                                write!(stdout, "\x1b[r\x1b[2J\x1b[H\x1b[1;{}r", view_rows.max(1))?;
                            }
                            graphics_placed.clear();
                            let _ = renderer.render(&mut stdout, &mut grid.composite)?;
                            render_filler(
                                &mut stdout,
                                grid.win_rows,
                                grid.win_cols,
                                term_rows,
                                term_cols,
                            )?;
                            render_status_bar(
                                &mut stdout,
                                &status_text,
                                term_rows,
                                term_cols,
                                &grid.composite,
                                mouse_reporting_on(applied_mouse),
                            )?;
                            stdout.flush()?;
                            needs_render = false;
                        }
                        ServerMsg::ScrollbackUpdate {
                            rows,
                            replay,
                            pane_id,
                        } => {
                            let n = rows.len();
                            client_trace_msg(
                                "EVT",
                                &format!("scrollback +{n}rows replay={replay} pane={pane_id:?}"),
                            );
                            grid.push_scrollback(pane_id, rows);
                            // Host CSI S only for live single-pane output.
                            if n > 0 && copy_mode.is_none() && !replay && grid.pane_count() <= 1 {
                                let mut stdout = client_stdout();
                                write!(stdout, "\x1b[{}S", n)?;
                                stdout.flush()?;
                                grid.mark_all_dirty();
                                renderer.invalidate();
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
                            grid.apply_pane_update(
                                pane_id,
                                &dirty,
                                cursor_row,
                                cursor_col,
                                cursor_visible,
                                mouse_flags,
                            );
                            client_trace_msg(
                                "EVT",
                                &format!(
                                    "grid-update pane={pane_id:?} dirty={}rows cur={cursor_row};{cursor_col}",
                                    dirty.len()
                                ),
                            );
                            needs_render = true;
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
                            grid.apply_pane_snapshot(
                                pane_id,
                                rows,
                                cols,
                                &cells,
                                cursor_row,
                                cursor_col,
                                cursor_visible,
                                mouse_flags,
                            );
                            renderer.resize(grid.win_rows, grid.win_cols);
                            update_viewport(
                                &mut renderer,
                                term_rows,
                                term_cols,
                                grid.win_rows,
                                grid.win_cols,
                            );
                            renderer.invalidate();
                            client_trace_msg(
                                "EVT",
                                &format!(
                                    "snapshot pane={pane_id:?} {rows}x{cols} win={}x{} cur={cursor_row};{cursor_col}",
                                    grid.win_rows, grid.win_cols
                                ),
                            );
                            let mut stdout = client_stdout();
                            let view_rows = crate::term::content_rows(term_rows);
                            // `\x1b[2J` clears Kitty images on the outer TTY,
                            // so a=p alone leaves empty placeholders. Mark
                            // every visible cached id dirty and force a full
                            // re-upload (covers attach after -CC, Refresh,
                            // and Transmit+Snapshot split across batches).
                            if grid.pane_count() > 1 {
                                write!(stdout, "\x1b[r\x1b[2J\x1b[H")?;
                            } else {
                                write!(stdout, "\x1b[r\x1b[2J\x1b[H\x1b[1;{}r", view_rows.max(1))?;
                            }
                            // 2J wiped every placement — force a=t+a=p again.
                            graphics_placed.clear();
                            for id in placeholder_ids_on_grid(&grid.composite) {
                                if graphics_images.contains_key(&id) {
                                    graphics_dirty.insert(id);
                                }
                            }
                            if graphics_dirty_since.is_none() && !graphics_dirty.is_empty() {
                                graphics_dirty_since = Some(std::time::Instant::now());
                            }
                            let empty_rebind = std::collections::BTreeSet::new();
                            flush_dirty_graphics_and_want(
                                &mut graphics_dirty,
                                &mut graphics_dirty_since,
                                &graphics_images,
                                &mut graphics_placed,
                                &empty_rebind,
                                &grid.composite,
                                &mut graphics_last_emit,
                                true,
                                &mut graphics_use_shm,
                                &mut stream,
                                grid.active_pane,
                                negotiated_proto,
                            );
                            let _ = renderer.render(&mut stdout, &mut grid.composite)?;
                            render_filler(
                                &mut stdout,
                                grid.win_rows,
                                grid.win_cols,
                                term_rows,
                                term_cols,
                            )?;
                            render_status_bar(
                                &mut stdout,
                                &status_text,
                                term_rows,
                                term_cols,
                                &grid.composite,
                                mouse_reporting_on(applied_mouse),
                            )?;
                            stdout.flush()?;
                            needs_render = false;
                        }
                        ServerMsg::StatusBarUpdate {
                            session,
                            windows,
                            active,
                            session_count: sc,
                            high_output: h,
                            server,
                            activity,
                            mouse,
                        } => {
                            // Track last window for Ctrl-A Ctrl-A toggle.
                            let new_active = Some(active as u8);
                            if new_active != current_window && current_window.is_some() {
                                last_window = current_window;
                            }
                            current_window = new_active;
                            current_session = session.clone();
                            current_window_count = windows.len();
                            session_count = sc as usize;
                            (status_text, status_spans) = format_status_bar(
                                &session,
                                &windows,
                                active as usize,
                                &server_version,
                                h,
                                &server,
                                &activity,
                                &mouse,
                            );
                            let mut stdout = client_stdout();
                            if let Some(ref msg) = flash_msg {
                                render_flash_status_bar(
                                    &mut stdout,
                                    msg,
                                    &status_text,
                                    term_rows,
                                    term_cols,
                                    &grid,
                                    mouse_reporting_on(applied_mouse),
                                )?;
                            } else {
                                render_status_bar(
                                    &mut stdout,
                                    &status_text,
                                    term_rows,
                                    term_cols,
                                    &grid,
                                    mouse_reporting_on(applied_mouse),
                                )?;
                            }
                            // Outer-terminal (iTerm tab/window) title:
                            // "lrmux - server:session:window", ●-prefixed
                            // while any window has unseen output.
                            let title = outer_title(
                                &server,
                                &session,
                                &windows,
                                active as usize,
                                &activity,
                            );
                            if last_title.as_deref() != Some(title.as_str()) {
                                write!(stdout, "\x1b]0;{title}\x07")?;
                                stdout.flush()?;
                                last_title = Some(title);
                            }
                        }
                        ServerMsg::PaneExit { .. } => {
                            // Graceful server/session teardown — exit cleanly;
                            // do not enter the reconnect overlay on the
                            // EOF that follows.
                            exit_reason = Some("session ended (last pane exited)".to_string());
                            ended = true;
                            break;
                        }
                        ServerMsg::KeyboardFlags { flags } => {
                            if kitty_flags != flags {
                                kitty_flags = flags;
                                // A half-parsed CSI from the previous mode
                                // is not a key in the new one.
                                if matches!(prefix_state, PrefixState::Seq { .. }) {
                                    prefix_state = PrefixState::Normal;
                                }
                                let mut stdout = client_stdout();
                                write!(stdout, "\x1b[={flags}u")?;
                                stdout.flush()?;
                            }
                        }
                        ServerMsg::IdentifyAck { .. } => {}
                        ServerMsg::SessionList {
                            sessions,
                            address: _,
                        } => {
                            if pending_session_chooser {
                                pending_session_chooser = false;
                                let names: Vec<String> =
                                    sessions.iter().map(|s| s.name.clone()).collect();
                                if let Some(name) = show_session_chooser(&names) {
                                    let msg = proto::encode_client(&ClientMsg::SelectSession {
                                        name: name.clone(),
                                    });
                                    let _ = proto::send(&mut stream, &msg);
                                }
                                restore_after_overlay(
                                    &mut renderer,
                                    &mut grid,
                                    &status_text,
                                    term_rows,
                                    term_cols,
                                    applied_mouse,
                                    &mut stream,
                                )?;
                            }
                        }
                        ServerMsg::WindowCapture { .. } => {}
                        ServerMsg::LogContent { lines } => {
                            show_log_overlay(&lines);
                            restore_after_overlay(
                                &mut renderer,
                                &mut grid,
                                &status_text,
                                term_rows,
                                term_cols,
                                applied_mouse,
                                &mut stream,
                            )?;
                        }
                        ServerMsg::Error { msg } => {
                            exit_reason = Some(format!("server error: {msg}"));
                            break;
                        }
                        ServerMsg::ControlNotify { .. } => {
                            // Control mode notifications are only for control clients.
                            // The interactive client ignores them.
                        }
                        ServerMsg::TermOscQuery {
                            pane_id,
                            code,
                            bell_terminated,
                        } => {
                            // Child asked for the real terminal's fg/bg color.
                            // Flush any pending render bytes first so the OSC
                            // query isn't stuck behind a partial stdout write.
                            let _ = client_stdout().flush();
                            let mut probe_leftover = Vec::new();
                            if let Some(reply) = query_outer_osc_color(
                                code,
                                bell_terminated,
                                &mut probe_leftover,
                                &mut osc_probe,
                            ) {
                                let msg = proto::encode_client(&ClientMsg::TermOscReply {
                                    pane_id,
                                    data: reply,
                                });
                                proto::send(&mut stream, &msg)?;
                            }
                            input_filter.inject(&probe_leftover);
                        }
                        ServerMsg::PskUpdated => {
                            flash_msg = Some("PSK updated on server".to_string());
                            flash_deadline =
                                Some(std::time::Instant::now() + std::time::Duration::from_secs(3));
                        }
                        // Directory messages are answered by CLI paths, not
                        // inside an attached session.
                        ServerMsg::PeerList { .. }
                        | ServerMsg::RegisterAck { .. }
                        | ServerMsg::RelayAck { .. }
                        | ServerMsg::SendKeysAck { .. }
                        | ServerMsg::SendEventAck { .. } => {}
                        ServerMsg::GraphicsTransmit {
                            pane_id: _,
                            image_id,
                            width,
                            height,
                            format,
                            zlib,
                            place_cols,
                            place_rows,
                            data,
                        } => {
                            // Mux wire may be zlib-compressed; inflate before
                            // caching. Never emit o=z to the outer TTY
                            // (Ghostty stretched a corner); always raw pixels.
                            let (data, zlib) = if zlib {
                                match crate::graphics::compress::inflate_zlib(&data) {
                                    Some(raw) => (raw, false),
                                    None => {
                                        crate::graphics::timing::record_drop(
                                            "client",
                                            image_id,
                                            data.len(),
                                            "zlib-inflate",
                                        );
                                        continue;
                                    }
                                }
                            } else {
                                (data, false)
                            };
                            // Cache only — emit is coalesced/rate-limited
                            // after the message batch so we never block the
                            // poll loop on a 17 MiB inline APC write.
                            let fp = crate::graphics::store::image_fingerprint(
                                width, height, format, zlib, &data,
                            );
                            let unchanged = graphics_images
                                .get(&image_id)
                                .is_some_and(|img| img.fingerprint == fp);
                            graphics_images.insert(
                                image_id,
                                ClientImage {
                                    width,
                                    height,
                                    format,
                                    zlib,
                                    place_cols,
                                    place_rows,
                                    data,
                                    fingerprint: fp,
                                },
                            );
                            // Skip re-emit when the server retransmits an
                            // identical blob (snapshot path); a=p on clear
                            // covers visibility.
                            if !unchanged
                                && graphics_dirty.insert(image_id)
                                && graphics_dirty_since.is_none()
                            {
                                graphics_dirty_since = Some(std::time::Instant::now());
                            }
                        }
                        ServerMsg::GraphicsReady {
                            pane_id,
                            image_id,
                            fingerprint,
                            ..
                        } => {
                            // Server has a newer blob but is waiting for credit.
                            // Ask for it unless we already have this fingerprint.
                            let have = graphics_images
                                .get(&image_id)
                                .is_some_and(|img| img.fingerprint == fingerprint);
                            if !have && negotiated_proto >= proto::PROTO_GRAPHICS_PULL {
                                send_graphics_want(&mut stream, pane_id, image_id);
                            }
                        }
                        ServerMsg::GraphicsDelete {
                            pane_id: _,
                            image_id,
                        } => {
                            graphics_images.remove(&image_id);
                            graphics_dirty.remove(&image_id);
                            graphics_placed.remove(&image_id);
                            if graphics_dirty.is_empty() {
                                graphics_dirty_since = None;
                            }
                            let seq = crate::graphics::placeholder::emit_delete(image_id);
                            let mut stdout = client_stdout();
                            let _ = stdout.write_all(&seq);
                            let _ = stdout.flush();
                        }
                        ServerMsg::Ping => {
                            let _ = send_cmd(&mut stream, &ClientMsg::Pong);
                        }
                        ServerMsg::Pong => {
                            // Liveness recorded via keepalive.note_rx below.
                        }
                        ServerMsg::WindowTree { .. } => {}
                    }
                }
                // GridUpdate/Snapshot carry the child's mouse flags — keep
                // the outer terminal's reporting modes in sync.
                sync_mouse_modes(
                    &mut applied_mouse,
                    &grid,
                    &mut mouse_decoder,
                    copy_mode.is_some(),
                    &mut mouse_ctl,
                );
                // Render once per socket batch instead of once per frame —
                // during a burst many GridUpdates arrive in a single read.
                //
                // Wrap cell paint + Kitty emit in synchronized update
                // (CSI ?2026) so rewriting placeholders then a=t/a=p is
                // presented atomically — otherwise Ghostty shows a few ms
                // of black between detach and rebind.
                let mut rewritten_placeholders = std::collections::BTreeSet::new();
                let sync_paint =
                    (needs_render && exit_reason.is_none() && !ended) || !graphics_dirty.is_empty();
                if sync_paint {
                    let mut stdout = client_stdout();
                    let _ = stdout.write_all(b"\x1b[?2026h");
                }
                if needs_render && exit_reason.is_none() && !ended {
                    client_trace_msg(
                        "EVT",
                        &format!("render cur={};{}", grid.cursor_row, grid.cursor_col),
                    );
                    if let Some(ref cm) = copy_mode {
                        let view_rows = crate::term::content_rows(term_rows);
                        let mut stdout = client_stdout();
                        cm.render(
                            &mut stdout,
                            &grid,
                            view_rows,
                            term_rows,
                            term_cols,
                            &status_text,
                        )?;
                    } else {
                        let mut stdout = client_stdout();
                        rewritten_placeholders = renderer.render(&mut stdout, &mut grid)?;
                        render_status_bar(
                            &mut stdout,
                            &status_text,
                            term_rows,
                            term_cols,
                            &grid,
                            mouse_reporting_on(applied_mouse),
                        )?;
                    }
                }
                // Paint coalesced Kitty frames after grid cells so
                // placeholders exist; skip ids not on this view.
                flush_dirty_graphics_and_want(
                    &mut graphics_dirty,
                    &mut graphics_dirty_since,
                    &graphics_images,
                    &mut graphics_placed,
                    &rewritten_placeholders,
                    &grid.composite,
                    &mut graphics_last_emit,
                    false,
                    &mut graphics_use_shm,
                    &mut stream,
                    grid.active_pane,
                    negotiated_proto,
                );
                if sync_paint {
                    let mut stdout = client_stdout();
                    let _ = stdout.write_all(b"\x1b[?2026l");
                    let _ = stdout.flush();
                }
            } else if last == 0 {
                // Server closed the connection (EOF).
                if ended {
                    break;
                }
                if !begin_reconnect_tracked(
                    &mut reconnect,
                    &mut copy_mode,
                    &mut confirm_state,
                    &mut prefix_state,
                    disconnect_reason(socket_path, "connection closed (EOF)"),
                    &mut disconnect_streak,
                    &mut connected_since,
                ) {
                    exit_reason = Some(reconnect_give_up_reason(socket_path));
                    ended = true;
                    break;
                }
                continue;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() != io::ErrorKind::WouldBlock {
                    if ended {
                        break;
                    }
                    if !begin_reconnect_tracked(
                        &mut reconnect,
                        &mut copy_mode,
                        &mut confirm_state,
                        &mut prefix_state,
                        format!("read error from server: {err}"),
                        &mut disconnect_streak,
                        &mut connected_since,
                    ) {
                        exit_reason = Some(reconnect_give_up_reason(socket_path));
                        ended = true;
                        break;
                    }
                    continue;
                }
            }
        }

        // PaneExit already decided we're done — leave before a trailing
        // POLLHUP/EOF can open the reconnect overlay.
        if ended {
            break;
        }

        if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            // stdin closed — terminal gone, just exit.
            break;
        }
        if fds[1].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            if !begin_reconnect_tracked(
                &mut reconnect,
                &mut copy_mode,
                &mut confirm_state,
                &mut prefix_state,
                disconnect_reason(socket_path, "connection hung up"),
                &mut disconnect_streak,
                &mut connected_since,
            ) {
                exit_reason = Some(reconnect_give_up_reason(socket_path));
                ended = true;
                break;
            }
            continue;
        }

        // Application keepalive while attached.
        if let Some(ref mut ka) = keepalive {
            let now = std::time::Instant::now();
            match ka.poll(now) {
                Some(crate::keepalive::Action::SendPing) => {
                    if send_cmd(&mut stream, &ClientMsg::Ping).is_ok() {
                        ka.note_ping_sent();
                    } else if !begin_reconnect_tracked(
                        &mut reconnect,
                        &mut copy_mode,
                        &mut confirm_state,
                        &mut prefix_state,
                        "keepalive ping failed to send".to_string(),
                        &mut disconnect_streak,
                        &mut connected_since,
                    ) {
                        exit_reason = Some(reconnect_give_up_reason(socket_path));
                        ended = true;
                        break;
                    } else {
                        continue;
                    }
                }
                Some(crate::keepalive::Action::TimedOut) => {
                    if !begin_reconnect_tracked(
                        &mut reconnect,
                        &mut copy_mode,
                        &mut confirm_state,
                        &mut prefix_state,
                        "keepalive timeout".to_string(),
                        &mut disconnect_streak,
                        &mut connected_since,
                    ) {
                        exit_reason = Some(reconnect_give_up_reason(socket_path));
                        ended = true;
                        break;
                    }
                    continue;
                }
                None => {}
            }
        }
    }

    restore_terminal();
    // Drop the raw mode guard before printing the exit reason so the
    // terminal is in cooked mode (ONLCR) and newlines work normally.
    drop(_raw_guard);
    if let Some(reason) = exit_reason
        && reason != "disconnected (quit)"
    {
        eprintln!("lrmux: {reason}");
    }
    let hint = || {
        let tcp = crate::ipc::tcp_addr();
        SelectHint {
            server: if tcp.is_none() {
                socket_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            } else {
                None
            },
            tcp,
            session: if current_session.is_empty() {
                None
            } else {
                Some(current_session)
            },
        }
    };
    Ok(if want_selector {
        ClientExit::Selector(hint())
    } else if ended {
        ClientExit::SessionEnded(hint())
    } else {
        ClientExit::Done
    })
}

/// Cached Kitty image for emission to the outer TTY.
struct ClientImage {
    width: u32,
    height: u32,
    format: u8,
    zlib: bool,
    place_cols: u32,
    place_rows: u32,
    data: Vec<u8>,
    fingerprint: u64,
}

/// Image ids encoded in placeholder fg RGB on `grid`.
fn placeholder_ids_on_grid(grid: &crate::grid::Grid) -> std::collections::BTreeSet<u32> {
    use crate::grid::Color;
    let mut ids = std::collections::BTreeSet::new();
    for row in 0..grid.rows() {
        let Some(cells) = grid.row(row) else {
            continue;
        };
        for cell in cells {
            if !cell.is_kitty_placeholder() {
                continue;
            }
            if let Color::Rgb(r, g, b) = cell.fg {
                ids.insert(((r as u32) << 16) | ((g as u32) << 8) | (b as u32));
            }
        }
    }
    ids
}

/// Cap outer-TTY graphics updates so scroll bursts stay interactive.
/// 5 ms ≈ 200 fps ceiling; was 100 ms (~10 fps) — too coarse once shm emit is cheap.
const GRAPHICS_MIN_EMIT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(5);

/// Emit dirty cached images to the outer TTY.
///
/// Local Unix attach (`*use_shm`): POSIX shm + tiny `t=s` APC (RAM, no SSD).
/// Remote / shm failure: inline `t=d` base64. Never `t=f`.
/// When `force` is false, respects [`GRAPHICS_MIN_EMIT_INTERVAL`].
///
/// `placed` tracks ids that already have a unicode placement on the outer
/// TTY — those get `a=t` only. Ids in `need_rebind` (placeholder cells
/// rewritten this tick) always get `a=p` again.
/// Returns image ids that were written (for pull-mode `GraphicsWant`).
#[allow(clippy::too_many_arguments)]
fn flush_dirty_graphics(
    dirty: &mut std::collections::HashSet<u32>,
    dirty_since: &mut Option<std::time::Instant>,
    images: &std::collections::HashMap<u32, ClientImage>,
    placed: &mut std::collections::HashSet<u32>,
    need_rebind: &std::collections::BTreeSet<u32>,
    grid: &crate::grid::Grid,
    last_emit: &mut std::time::Instant,
    force: bool,
    use_shm: &mut bool,
) -> Vec<u32> {
    // Placeholder cells rewritten without a new blob still need a=p or the
    // outer TTY stays black until the next Transmit. Do those immediately
    // (tiny APC) so we don't wait on the fps cap.
    let mut stdout = client_stdout();
    for &id in need_rebind {
        if !placed.contains(&id) || !images.contains_key(&id) {
            continue;
        }
        if dirty.contains(&id) {
            // New pixels coming below — full a=t+a=p covers rebind.
            continue;
        }
        let Some(img) = images.get(&id) else {
            continue;
        };
        let seq = crate::graphics::placeholder::emit_place_only(
            id,
            img.place_cols.max(1),
            img.place_rows.max(1),
        );
        let _ = stdout.write_all(&seq);
    }
    if dirty.is_empty() {
        let _ = stdout.flush();
        return Vec::new();
    }
    if !force && last_emit.elapsed() < GRAPHICS_MIN_EMIT_INTERVAL {
        let _ = stdout.flush();
        return Vec::new();
    }
    let defer_ms = dirty_since
        .map(|t| crate::graphics::timing::duration_ms(t.elapsed()))
        .unwrap_or(0.0);
    let visible = placeholder_ids_on_grid(grid);
    // Drop stale ids for panes we are not viewing — emitting them after a
    // Prefix window switch painted APC junk onto the shell.
    let before = dirty.len();
    dirty.retain(|id| visible.contains(id));
    for _ in 0..before.saturating_sub(dirty.len()) {
        crate::graphics::timing::record_drop("client", 0, 0, "not-visible");
    }
    if dirty.is_empty() {
        *dirty_since = None;
        return Vec::new();
    }
    let ids: Vec<u32> = dirty.drain().collect();
    *dirty_since = None;
    let mut emitted = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(img) = images.get(&id) else {
            continue;
        };
        if img.data.is_empty() {
            continue;
        }
        let prep_t0 = std::time::Instant::now();
        let cols = img.place_cols.max(1);
        let rows = img.place_rows.max(1);
        let rebind = need_rebind.contains(&id) || !placed.contains(&id);
        let seq = if *use_shm && !img.zlib {
            let shm = if rebind {
                crate::graphics::placeholder::emit_transmit_and_place_via_shm(
                    id, img.width, img.height, img.format, img.zlib, &img.data, cols, rows,
                )
            } else {
                crate::graphics::placeholder::emit_transmit_only_via_shm(
                    id, img.width, img.height, img.format, img.zlib, &img.data,
                )
            };
            match shm {
                Ok(seq) => seq,
                Err(e) => {
                    crate::log::warn(&format!(
                        "gfx shm emit failed ({e}); falling back to inline t=d for this session"
                    ));
                    *use_shm = false;
                    if rebind {
                        crate::graphics::placeholder::emit_transmit_and_place(
                            id, img.width, img.height, img.format, img.zlib, &img.data, cols, rows,
                        )
                    } else {
                        crate::graphics::placeholder::emit_transmit_only(
                            id, img.width, img.height, img.format, img.zlib, &img.data,
                        )
                    }
                }
            }
        } else if rebind {
            crate::graphics::placeholder::emit_transmit_and_place(
                id, img.width, img.height, img.format, img.zlib, &img.data, cols, rows,
            )
        } else {
            // In-place pixel update — placements stay put (no a=p flash).
            crate::graphics::placeholder::emit_transmit_only(
                id, img.width, img.height, img.format, img.zlib, &img.data,
            )
        };
        let prep_ms = crate::graphics::timing::duration_ms(prep_t0.elapsed());
        let tty_t0 = std::time::Instant::now();
        let _ = stdout.write_all(&seq);
        let _ = stdout.flush();
        let tty_ms = crate::graphics::timing::duration_ms(tty_t0.elapsed());
        crate::graphics::timing::record_client(crate::graphics::timing::ClientRecord {
            image_id: id,
            bytes: img.data.len(),
            prep_ms,
            tty_ms,
            defer_ms,
        });
        placed.insert(id);
        emitted.push(id);
    }
    *last_emit = std::time::Instant::now();
    emitted
}

fn send_graphics_want(stream: &mut ipc::ConnStream, pane_id: u32, image_id: u32) {
    let msg = proto::encode_client(&ClientMsg::GraphicsWant { pane_id, image_id });
    let _ = proto::send(stream, &msg);
}

/// Flush dirty Kitty frames, then return pull-credit via `GraphicsWant`.
#[allow(clippy::too_many_arguments)]
fn flush_dirty_graphics_and_want(
    dirty: &mut std::collections::HashSet<u32>,
    dirty_since: &mut Option<std::time::Instant>,
    images: &std::collections::HashMap<u32, ClientImage>,
    placed: &mut std::collections::HashSet<u32>,
    need_rebind: &std::collections::BTreeSet<u32>,
    grid: &crate::grid::Grid,
    last_emit: &mut std::time::Instant,
    force: bool,
    use_shm: &mut bool,
    stream: &mut ipc::ConnStream,
    pane_id: u32,
    negotiated_proto: u16,
) {
    let emitted = flush_dirty_graphics(
        dirty,
        dirty_since,
        images,
        placed,
        need_rebind,
        grid,
        last_emit,
        force,
        use_shm,
    );
    if negotiated_proto >= proto::PROTO_GRAPHICS_PULL {
        for id in emitted {
            send_graphics_want(stream, pane_id, id);
        }
    }
}

/// How many recent reconnect errors the overlay keeps (and always
/// reserves vertical space for, so the box doesn't jump).
const RECONNECT_ERROR_SLOTS: usize = 5;

/// In-process reconnect overlay state after transport loss.
struct ReconnectState {
    since: std::time::Instant,
    attempt: u32,
    next_at: std::time::Instant,
    /// Newest at the back; each entry already includes an HH:MM:SS prefix.
    last_errors: std::collections::VecDeque<String>,
    reason: String,
}

impl ReconnectState {
    fn new(reason: String) -> Self {
        let now = std::time::Instant::now();
        Self {
            since: now,
            attempt: 0,
            next_at: now, // try immediately
            last_errors: std::collections::VecDeque::new(),
            reason,
        }
    }

    fn push_error(&mut self, err: String) {
        let stamp = {
            // Local wall clock — enough to order retries visually.
            let t = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            // Approximate local HH:MM:SS via UTC offset is fine for a
            // reconnect UI; prefer libc localtime when available.
            reconnect_hhmmss(t)
        };
        if self.last_errors.len() >= RECONNECT_ERROR_SLOTS {
            self.last_errors.pop_front();
        }
        self.last_errors.push_back(format!("[{stamp}] {err}"));
    }
}

fn reconnect_hhmmss(unix_secs: u64) -> String {
    // Use local time via libc so the stamp matches the user's clock.
    let tt = crate::compat::unix_secs_as_time_t(unix_secs);
    let tm = unsafe {
        let mut out: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&tt, &mut out).is_null() {
            return format!("{unix_secs}");
        }
        out
    };
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

fn reconnect_give_up_reason(socket_path: &std::path::Path) -> String {
    let log = server_log_path(socket_path);
    format!(
        "gave up reconnecting after repeated instant disconnects \
         (server likely dropping this client — often a graphics outbuf flood). \
         Check {log}"
    )
}

/// Start / continue the reconnect overlay. Tracks brief-session disconnect
/// streaks so a server that immediately kicks us (outbuf flood) cannot spin
/// at attempt=0 forever. Returns false when the streak is exhausted — caller
/// should exit instead of looping.
fn begin_reconnect_tracked(
    reconnect: &mut Option<ReconnectState>,
    copy_mode: &mut Option<copy_mode::CopyMode>,
    confirm_state: &mut ConfirmState,
    prefix_state: &mut PrefixState,
    reason: String,
    disconnect_streak: &mut u32,
    connected_since: &mut Option<std::time::Instant>,
) -> bool {
    *copy_mode = None;
    *confirm_state = ConfirmState::None;
    *prefix_state = PrefixState::Normal;

    let brief = connected_since
        .map(|t| t.elapsed() < std::time::Duration::from_secs(3))
        .unwrap_or(true);
    *connected_since = None;
    if brief {
        *disconnect_streak = disconnect_streak.saturating_add(1);
    } else {
        *disconnect_streak = 1;
    }

    // Give up after repeated instant kicks — user can re-attach manually.
    if *disconnect_streak >= 12 {
        return false;
    }

    let attempt = disconnect_streak.saturating_sub(1);
    let delay = crate::keepalive::reconnect_backoff(attempt);
    let mut rc = match reconnect.take() {
        Some(mut existing) => {
            existing.push_error(reason.clone());
            existing.reason = reason;
            existing.attempt = attempt.max(existing.attempt);
            existing
        }
        None => {
            let mut rc = ReconnectState::new(reason.clone());
            rc.push_error(reason);
            rc.attempt = attempt;
            rc
        }
    };
    // Never retry instantly on a streak — that was the busy-loop.
    rc.next_at = std::time::Instant::now() + delay;
    *reconnect = Some(rc);
    true
}

fn disconnect_reason(socket_path: &std::path::Path, detail: &str) -> String {
    let target = crate::keepalive::connection_target(socket_path);
    if crate::ipc::tcp_addr().is_some() {
        format!("lost connection to {target}: {detail}")
    } else if !socket_path.exists() {
        format!("lost connection to {target}: server socket gone ({detail})")
    } else {
        let log_hint = server_log_path(socket_path);
        format!(
            "lost connection to {target}: {detail} (socket still present — server may have crashed or dropped this client). Check log at {log_hint}"
        )
    }
}

fn reconnect_wants_quit(input: &[u8]) -> bool {
    input
        .iter()
        .any(|&b| b == b'q' || b == b'Q' || b == 0x1b || b == 0x03)
}

fn try_reconnect(
    socket_path: &std::path::Path,
    current_session: &str,
) -> io::Result<(ipc::ConnStream, u16)> {
    let mut stream = if let Some(addr) = crate::ipc::tcp_addr() {
        ipc::connect_tcp_timeout(&addr, std::time::Duration::from_secs(5))?
    } else {
        ipc::connect_any(socket_path)?
    };
    let (rows, cols) = terminal::get_size();
    let identify = proto::encode_client(&ClientMsg::Identify {
        rows,
        cols,
        attach: true,
        auth_token: crate::config::effective_psk(),
        env: terminal_env_overlay(),
    });
    proto::send(&mut stream, &identify)?;
    let negotiated = match proto::decode_server(&mut stream)? {
        ServerMsg::IdentifyAck {
            proto: negotiated, ..
        } => {
            if negotiated < proto::PROTO_MIN {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!(
                        "server speaks protocol v{negotiated}, this client requires ≥v{}",
                        proto::PROTO_MIN
                    ),
                ));
            }
            negotiated
        }
        ServerMsg::Error { msg } => {
            return Err(io::Error::new(io::ErrorKind::ConnectionRefused, msg));
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected IdentifyAck on reconnect",
            ));
        }
    };
    if !current_session.is_empty() {
        let msg = proto::encode_client(&ClientMsg::SelectSession {
            name: current_session.to_string(),
        });
        proto::send(&mut stream, &msg)?;
    }
    stream.set_nonblocking(true)?;
    Ok((stream, negotiated))
}

fn render_reconnect_overlay(
    grid: &composite::WindowView,
    status_text: &str,
    term_rows: usize,
    term_cols: usize,
    rc: &ReconnectState,
    socket_path: &std::path::Path,
) -> io::Result<()> {
    let mut stdout = client_stdout();
    let view_rows = crate::term::content_rows(term_rows).max(1);
    // Dim the last known content in place (no alternate screen).
    write!(stdout, "\x1b[?25l\x1b[1;{}r\x1b[H\x1b[2m", view_rows)?;
    let rows = grid.rows().min(view_rows);
    let cols = grid.cols().min(term_cols);
    for r in 0..rows {
        write!(stdout, "\x1b[{};1H", r + 1)?;
        for c in 0..cols {
            let ch = grid
                .cell(r, c)
                .map(|cell| {
                    if cell.ch == '\0' || cell.ch == ' ' {
                        ' '
                    } else {
                        cell.ch
                    }
                })
                .unwrap_or(' ');
            write!(stdout, "{ch}")?;
        }
    }
    write!(stdout, "\x1b[0m")?;

    let target = crate::keepalive::connection_target(socket_path);
    let elapsed = rc.since.elapsed().as_secs();
    let next = rc
        .next_at
        .saturating_duration_since(std::time::Instant::now())
        .as_secs();
    // Fixed layout: title, target, stats, reason, N error slots, hint.
    // Empty error slots keep the box height stable across retries.
    let mut lines: Vec<String> = vec![
        "Connection lost".to_string(),
        target,
        format!(
            "elapsed {elapsed}s  ·  attempt {}  ·  retry in {next}s",
            rc.attempt + 1
        ),
        rc.reason.clone(),
    ];
    let err_start = lines.len();
    for i in 0..RECONNECT_ERROR_SLOTS {
        if let Some(e) = rc.last_errors.get(i) {
            lines.push(format!("• {e}"));
        } else {
            lines.push(String::new());
        }
    }
    let hint_idx = lines.len();
    lines.push("q / Esc / Ctrl-C to quit".to_string());

    let box_w = lines
        .iter()
        .map(|l| l.chars().count())
        .max()
        .unwrap_or(20)
        .min(term_cols.saturating_sub(4))
        .max(24);
    // Content rows + top/bottom borders.
    let box_h = lines.len() + 2;
    let top = view_rows.saturating_sub(box_h) / 2; // 0-based first row
    let left = term_cols.saturating_sub(box_w + 2) / 2;
    let horiz = "─".repeat(box_w);
    // 1-based: top border, then content, then bottom border with no gap.
    write!(
        stdout,
        "\x1b[{};{}H\x1b[0;1;37;44m┌{}┐\x1b[0m",
        top + 1,
        left + 1,
        horiz
    )?;
    for (i, line) in lines.iter().enumerate() {
        let mut padded: String = line.chars().take(box_w).collect();
        while padded.chars().count() < box_w {
            padded.push(' ');
        }
        let style = if i == 0 {
            "\x1b[1;37;44m"
        } else if i == hint_idx {
            "\x1b[0;36;44m"
        } else if i >= err_start && i < hint_idx && !line.is_empty() {
            "\x1b[0;33;44m"
        } else {
            "\x1b[0;37;44m"
        };
        write!(
            stdout,
            "\x1b[{};{}H{style}│{padded}│\x1b[0m",
            top + 2 + i,
            left + 1
        )?;
    }
    write!(
        stdout,
        "\x1b[{};{}H\x1b[0;1;37;44m└{}┘\x1b[0m",
        top + box_h, // was top+1+box_h → blank gap above the bottom border
        left + 1,
        horiz
    )?;
    // Status line reminder (IME margin stays clear below it).
    let status_row = crate::term::status_bar_row(term_rows);
    write!(
        stdout,
        "\x1b[{};1H\x1b[0;44;37m {:<width$}\x1b[0m",
        status_row,
        if status_text.is_empty() {
            "reconnecting…"
        } else {
            status_text
        },
        width = term_cols.saturating_sub(1)
    )?;
    if status_row < term_rows {
        write!(stdout, "\x1b[{};1H\x1b[2K", term_rows)?;
    }
    stdout.flush()?;
    Ok(())
}

/// Log file for a server socket at `/tmp/lrmux-<UID>/<name>` lives at
/// `/tmp/lrmux-<UID>/logs/<name>.log` (not `<socket>.log`).
fn server_log_path(socket_path: &std::path::Path) -> String {
    let name = socket_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("server");
    match socket_path.parent() {
        Some(dir) => dir
            .join("logs")
            .join(format!("{name}.log"))
            .display()
            .to_string(),
        None => format!("{name}.log"),
    }
}

/// Arrow / Shift-Tab after the prefix. Returns true when `final_byte` was one.
fn prefix_focus(stream: &mut ipc::ConnStream, final_byte: u8) -> io::Result<bool> {
    match final_byte {
        b'A' => send_cmd(stream, &ClientMsg::FocusDir { dir: 0 })?,
        b'B' => send_cmd(stream, &ClientMsg::FocusDir { dir: 1 })?,
        b'C' => send_cmd(stream, &ClientMsg::FocusDir { dir: 3 })?,
        b'D' => send_cmd(stream, &ClientMsg::FocusDir { dir: 2 })?,
        b'Z' => send_cmd(stream, &ClientMsg::FocusPrev)?,
        _ => return Ok(false),
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn prefix_command(
    byte: u8,
    stream: &mut ipc::ConnStream,
    window_count: usize,
    session_count: usize,
    last_window: Option<u8>,
    passthrough: &mut Vec<u8>,
    detach: &mut bool,
    to_selector: &mut bool,
    confirm: &mut Option<ConfirmState>,
    enter_copy_mode: &mut bool,
    paste: &mut bool,
    flash: &mut Option<String>,
    show_help: &mut bool,
    request_session_chooser: &mut bool,
    toggle_mouse: &mut bool,
    show_pane_numbers: &mut bool,
) -> io::Result<()> {
    match byte {
        // Double prefix → toggle to last focused window.
        PREFIX => {
            if let Some(idx) = last_window {
                send_cmd(stream, &ClientMsg::SelectWindow { index: idx })?;
            } else {
                passthrough.push(PREFIX);
            }
        }
        b'a' => passthrough.push(PREFIX),
        b'c' => send_cmd(stream, &ClientMsg::NewWindow)?,
        b'n' | b' ' | 0x00 | 0x0e => {
            if window_count <= 1 {
                *flash = Some("No next window".to_string());
            } else {
                send_cmd(stream, &ClientMsg::NextWindow)?;
            }
        }
        b'p' | 0x10 => {
            if window_count <= 1 {
                *flash = Some("No previous window".to_string());
            } else {
                send_cmd(stream, &ClientMsg::PrevWindow)?;
            }
        }
        b'd' | 0x04 => *detach = true,
        b'/' => {
            *detach = true;
            *to_selector = true;
        }
        b'x' | b'k' => *confirm = Some(ConfirmState::KillPane),
        b'K' => {
            *confirm = Some(ConfirmState::KillSession {
                input: String::new(),
                target: String::new(),
                window_count: 0,
            });
        }
        b'$' => {
            *confirm = Some(ConfirmState::RenameSession {
                input: String::new(),
            })
        }
        b'C' => send_cmd(
            stream,
            &ClientMsg::NewSession {
                name: None,
                cwd: None,
                command: None,
            },
        )?,
        b'N' => {
            if session_count <= 1 {
                *flash = Some("No next session".to_string());
            } else {
                send_cmd(stream, &ClientMsg::NextSession)?;
            }
        }
        b'P' => {
            if session_count <= 1 {
                *flash = Some("No previous session".to_string());
            } else {
                send_cmd(stream, &ClientMsg::PrevSession)?;
            }
        }
        b'S' => {
            send_cmd(stream, &ClientMsg::ListSessions)?;
            *request_session_chooser = true;
        }
        b'F' => {
            let (r, c) = terminal::get_size();
            send_cmd(stream, &ClientMsg::Resize { rows: r, cols: c })?;
        }
        b'-' => send_cmd(stream, &ClientMsg::SplitPane { dir: 0 })?,
        b'|' => send_cmd(stream, &ClientMsg::SplitPane { dir: 1 })?,
        b'\t' | b'o' => send_cmd(stream, &ClientMsg::FocusNext)?,
        b';' => send_cmd(stream, &ClientMsg::FocusPrev)?,
        b'z' => send_cmd(stream, &ClientMsg::ToggleZoom)?,
        b'l' => send_cmd(stream, &ClientMsg::NextLayout)?,
        b'q' => *show_pane_numbers = true,
        b'm' => *toggle_mouse = true,
        b'[' => *enter_copy_mode = true,
        b']' => *paste = true,
        b'\\' => send_cmd(stream, &ClientMsg::GetLog)?,
        b'r' => {
            send_cmd(stream, &ClientMsg::Refresh)?;
            *flash = Some("refreshing...".to_string());
        }
        b',' => *confirm = Some(ConfirmState::NetworkSetupMenu),
        b'?' => *show_help = true,
        b'0'..=b'9' => send_cmd(stream, &ClientMsg::SelectWindow { index: byte - b'0' })?,
        _ => {}
    }
    Ok(())
}

/// Process input bytes through the prefix-key state machine.
/// Returns (passthrough, detach, to_selector, confirm, remaining,
/// enter_copy_mode, paste, flash, show_help, request_session_chooser,
/// toggle_mouse, show_pane_numbers).
/// When a confirm dialog is triggered, remaining bytes after the trigger are returned
/// so the caller can process them with process_confirm.
#[allow(clippy::type_complexity)]
fn process_prefix(
    input: &[u8],
    state: &mut PrefixState,
    stream: &mut ipc::ConnStream,
    window_count: usize,
    session_count: usize,
    last_window: Option<u8>,
    kitty_flags: u16,
) -> io::Result<(
    Vec<u8>,
    bool,
    bool,
    Option<ConfirmState>,
    Vec<u8>,
    bool,
    bool,
    Option<String>,
    bool,
    bool,
    bool,
    bool,
)> {
    let mut passthrough: Vec<u8> = Vec::new();
    let mut detach = false;
    let mut to_selector = false;
    let mut confirm: Option<ConfirmState> = None;
    let mut enter_copy_mode = false;
    let mut paste = false;
    let mut flash: Option<String> = None;
    let mut show_help = false;
    let mut request_session_chooser = false;
    let mut toggle_mouse = false;
    let mut show_pane_numbers = false;
    let kitty = crate::keys::kitty::reports_modified_as_csi(kitty_flags);

    for (i, &byte) in input.iter().enumerate() {
        if confirm.is_some() {
            // Stop processing — return remaining bytes for the confirm handler.
            return Ok((
                passthrough,
                detach,
                to_selector,
                confirm,
                input[i..].to_vec(),
                enter_copy_mode,
                paste,
                flash,
                show_help,
                request_session_chooser,
                toggle_mouse,
                show_pane_numbers,
            ));
        }
        match std::mem::replace(state, PrefixState::Normal) {
            PrefixState::Normal => {
                if byte == PREFIX {
                    *state = PrefixState::Command;
                } else if kitty && byte == 0x1b {
                    *state = PrefixState::Seq {
                        buf: vec![0x1b],
                        command: false,
                    };
                } else {
                    passthrough.push(byte);
                }
            }
            PrefixState::Esc => {
                // Esc alone cancels; Esc `[` continues as CSI (arrows / Shift-Tab).
                *state = if byte == b'[' {
                    PrefixState::Csi
                } else {
                    PrefixState::Normal
                };
            }
            PrefixState::Csi => {
                match byte {
                    // Arrow keys → directional pane focus (tmux select-pane -UDLR).
                    b'A' => send_cmd(stream, &ClientMsg::FocusDir { dir: 0 })?, // up
                    b'B' => send_cmd(stream, &ClientMsg::FocusDir { dir: 1 })?, // down
                    b'C' => send_cmd(stream, &ClientMsg::FocusDir { dir: 3 })?, // right
                    b'D' => send_cmd(stream, &ClientMsg::FocusDir { dir: 2 })?, // left
                    // Shift-Tab → previous pane.
                    b'Z' => send_cmd(stream, &ClientMsg::FocusPrev)?,
                    _ => {}
                }
                *state = PrefixState::Normal;
            }
            PrefixState::Command => {
                if byte == 0x1b {
                    // Arrows arrive as Esc [ A…. With Kitty disambiguate the
                    // same keys (and Ctrl-chords) are a full CSI, so collect it.
                    if kitty {
                        *state = PrefixState::Seq {
                            buf: vec![0x1b],
                            command: true,
                        };
                    } else {
                        *state = PrefixState::Esc;
                    }
                } else {
                    prefix_command(
                        byte,
                        stream,
                        window_count,
                        session_count,
                        last_window,
                        &mut passthrough,
                        &mut detach,
                        &mut to_selector,
                        &mut confirm,
                        &mut enter_copy_mode,
                        &mut paste,
                        &mut flash,
                        &mut show_help,
                        &mut request_session_chooser,
                        &mut toggle_mouse,
                        &mut show_pane_numbers,
                    )?;
                }
            }
            PrefixState::Seq { mut buf, command } => {
                buf.push(byte);
                match crate::keys::kitty::classify_esc(&buf) {
                    crate::keys::kitty::EscSeq::Partial => {
                        *state = PrefixState::Seq { buf, command };
                    }
                    crate::keys::kitty::EscSeq::Invalid => {
                        // ESC + a plain key (or a bare ESC). In normal mode
                        // those bytes belong to the pane; after the prefix
                        // an unknown sequence just cancels command mode.
                        if !command {
                            passthrough.extend(buf);
                        }
                    }
                    crate::keys::kitty::EscSeq::Done => {
                        if command {
                            let is_key = crate::keys::kitty::parse_csi_u(&buf).is_some();
                            if !is_key
                                && let Some(fin) = crate::keys::kitty::final_byte(&buf)
                                && prefix_focus(stream, fin)?
                            {
                                // Arrow / Shift-Tab consumed.
                            } else if let Some(key) = crate::keys::kitty::parse_csi_u(&buf)
                                && let Some(cmd) = crate::keys::kitty::command_byte(key)
                            {
                                prefix_command(
                                    cmd,
                                    stream,
                                    window_count,
                                    session_count,
                                    last_window,
                                    &mut passthrough,
                                    &mut detach,
                                    &mut to_selector,
                                    &mut confirm,
                                    &mut enter_copy_mode,
                                    &mut paste,
                                    &mut flash,
                                    &mut show_help,
                                    &mut request_session_chooser,
                                    &mut toggle_mouse,
                                    &mut show_pane_numbers,
                                )?;
                            }
                        } else if crate::keys::kitty::parse_csi_u(&buf)
                            .is_some_and(crate::keys::kitty::is_prefix)
                        {
                            *state = PrefixState::Command;
                        } else {
                            passthrough.extend(buf);
                        }
                    }
                }
            }
        }
    }

    Ok((
        passthrough,
        detach,
        to_selector,
        confirm,
        Vec::new(),
        enter_copy_mode,
        paste,
        flash,
        show_help,
        request_session_chooser,
        toggle_mouse,
        show_pane_numbers,
    ))
}

/// Send a command message to the server.
fn send_cmd(stream: &mut ipc::ConnStream, msg: &ClientMsg) -> io::Result<()> {
    let encoded = proto::encode_client(msg);
    proto::send(stream, &encoded)
}

/// Result of processing input in a confirm dialog.
enum ConfirmAction {
    /// User confirmed the action (command already sent).
    Confirmed,
    /// User cancelled (n, Esc, Ctrl-C).
    Cancelled,
    /// Still typing — need more input.
    Continue,
}

/// Process input bytes during a confirmation dialog.
fn process_confirm(
    input: &[u8],
    state: &mut ConfirmState,
    stream: &mut ipc::ConnStream,
) -> io::Result<ConfirmAction> {
    match state {
        ConfirmState::None => Ok(ConfirmAction::Cancelled),
        ConfirmState::KillPane => {
            // Single-key confirmation: y = kill, anything else = cancel.
            match input.first() {
                Some(b'y' | b'Y') => {
                    send_cmd(stream, &ClientMsg::KillPane)?;
                    Ok(ConfirmAction::Confirmed)
                }
                _ => Ok(ConfirmAction::Cancelled),
            }
        }
        ConfirmState::KillSession {
            input: buf, target, ..
        } => {
            for &byte in input {
                match byte {
                    // Enter → check if typed name matches target.
                    b'\r' | b'\n' => {
                        if buf == target {
                            send_cmd(stream, &ClientMsg::KillSession)?;
                            return Ok(ConfirmAction::Confirmed);
                        }
                        return Ok(ConfirmAction::Cancelled);
                    }
                    // Esc or Ctrl-C → cancel.
                    0x1b | 0x03 => {
                        return Ok(ConfirmAction::Cancelled);
                    }
                    // Backspace → remove last char.
                    0x7f | 0x08 => {
                        buf.pop();
                    }
                    // Printable ASCII → append.
                    0x20..=0x7e => {
                        buf.push(byte as char);
                    }
                    _ => {}
                }
            }
            Ok(ConfirmAction::Continue)
        }
        ConfirmState::RenameSession { input: buf } => {
            for &byte in input {
                match byte {
                    // Enter → send rename command.
                    b'\r' | b'\n' => {
                        if !buf.is_empty() {
                            send_cmd(stream, &ClientMsg::RenameSession { name: buf.clone() })?;
                            return Ok(ConfirmAction::Confirmed);
                        }
                        return Ok(ConfirmAction::Cancelled);
                    }
                    // Esc or Ctrl-C → cancel.
                    0x1b | 0x03 => {
                        return Ok(ConfirmAction::Cancelled);
                    }
                    // Backspace → remove last char.
                    0x7f | 0x08 => {
                        buf.pop();
                    }
                    // Printable ASCII → append.
                    0x20..=0x7e => {
                        buf.push(byte as char);
                    }
                    _ => {}
                }
            }
            Ok(ConfirmAction::Continue)
        }
        ConfirmState::NetworkSetupMenu => match input.first() {
            Some(b'g' | b'G') => {
                let psk = crate::config::generate_psk()?;
                crate::config::persist_psk(&psk)?;
                send_cmd(stream, &ClientMsg::SetPsk { psk: psk.clone() })?;
                // Show the full PSK once so it can be shared with remotes.
                *state = ConfirmState::None;
                // Re-use flash via a side channel: return Confirmed and let
                // caller set flash — encode PSK in a temporary Rename? Better:
                // stash via environment-less approach: write to a static.
                NETWORK_SETUP_FLASH.lock().unwrap().replace(format!(
                    "PSK set — share once: {psk} (TLS required outside safe_networks)"
                ));
                Ok(ConfirmAction::Confirmed)
            }
            Some(b's' | b'S') => {
                *state = ConfirmState::NetworkSetupSetPsk {
                    input: String::new(),
                };
                Ok(ConfirmAction::Continue)
            }
            Some(0x1b | 0x03 | b'q' | b'Q') => Ok(ConfirmAction::Cancelled),
            _ => Ok(ConfirmAction::Continue),
        },
        ConfirmState::NetworkSetupSetPsk { input: buf } => {
            for &byte in input {
                match byte {
                    b'\r' | b'\n' => {
                        if buf.is_empty() {
                            return Ok(ConfirmAction::Cancelled);
                        }
                        let psk = buf.clone();
                        crate::config::persist_psk(&psk)?;
                        send_cmd(stream, &ClientMsg::SetPsk { psk: psk.clone() })?;
                        NETWORK_SETUP_FLASH.lock().unwrap().replace(format!(
                            "PSK set ({} chars). Remotes: --psk + --tcp",
                            psk.len()
                        ));
                        return Ok(ConfirmAction::Confirmed);
                    }
                    0x1b | 0x03 => return Ok(ConfirmAction::Cancelled),
                    0x7f | 0x08 => {
                        buf.pop();
                    }
                    0x20..=0x7e => {
                        buf.push(byte as char);
                    }
                    _ => {}
                }
            }
            Ok(ConfirmAction::Continue)
        }
    }
}

fn take_network_setup_flash() -> Option<String> {
    NETWORK_SETUP_FLASH.lock().unwrap().take()
}

/// Render the confirmation prompt on the status bar line.
fn render_confirm_prompt(state: &ConfirmState, term_rows: usize) {
    let mut stdout = client_stdout();
    let row = crate::term::status_bar_row(term_rows);
    let cols = (terminal::get_size().1 as usize).min(500);
    // Reset SGR before clear/write so reverse/underline from the pane
    // cannot bleed into the prompt (same issue as the status bar).
    // Disable DECAWM: a wrap on this row scrolls the content region on
    // Termux (auto-wrap keys off mBottomMargin even below the margin).
    write!(stdout, "\x1b[?7l\x1b[0m\x1b[{};1H\x1b[2K", row).ok();
    let text = match state {
        ConfirmState::None => String::new(),
        ConfirmState::KillPane => "\x1b[0;43;30m Kill this pane? (y/n) \x1b[0m".to_string(),
        ConfirmState::KillSession {
            input,
            target,
            window_count,
        } => {
            format!(
                "\x1b[0;41;97m Kill session '{}' ({} window{})? Type the name to confirm: {}\x1b[0m",
                target,
                window_count,
                if *window_count == 1 { "" } else { "s" },
                input
            )
        }
        ConfirmState::RenameSession { input } => {
            format!(
                "\x1b[0;44;97m Rename session: {}\x1b[0;1;44;93m_\x1b[0;44;97m  (Enter=confirm, Esc=cancel)\x1b[0m",
                input
            )
        }
        ConfirmState::NetworkSetupMenu => {
            let has = !crate::config::effective_psk().is_empty();
            format!(
                "\x1b[0;44;97m Network setup: [g]enerate PSK  [s]et PSK  [q]uit{}\x1b[0m",
                if has { " (PSK already set)" } else { "" }
            )
        }
        ConfirmState::NetworkSetupSetPsk { input } => {
            format!(
                "\x1b[0;44;97m Enter PSK: {}\x1b[0;1;44;93m_\x1b[0;44;97m  (Enter=save, Esc=cancel)\x1b[0m",
                "*".repeat(input.len())
            )
        }
    };
    if !text.is_empty() {
        let _ = stdout.write_all(truncate_ansi(&text, cols).as_bytes());
    }
    if row < term_rows {
        write!(stdout, "\x1b[{};1H\x1b[2K", term_rows).ok();
    }
    write!(stdout, "\x1b[0m\x1b[?7h").ok();
    stdout.flush().ok();
}

/// Format the status bar text with colors.
/// The bar uses a blue background; the active window is highlighted in bold yellow.
/// Inactive windows with pending activity get a red bullet prefix.
/// Identity is `server:session` (CLI target form), then the window list.
/// Also returns each window entry's 1-based column span (start, end,
/// window index) for mouse hit-testing on the status bar row.
#[allow(clippy::too_many_arguments)]
fn format_status_bar(
    session: &str,
    windows: &[String],
    active: usize,
    server_version: &str,
    high_output: bool,
    server: &str,
    activity: &[bool],
    mouse: &[bool],
) -> (String, Vec<(u16, u16, u8)>) {
    // Each sequence starts with `0;` so reverse/underline/italic from the
    // pane cannot leak into the bar (AI TUIs often leave SGR 4/7 active).
    // Blue background + white text for inactive windows.
    const BAR: &str = "\x1b[0;44;97m"; // reset, bg blue, bright white
    // Active window: bold bright yellow on blue.
    const ACTIVE: &str = "\x1b[0;1;44;93m"; // reset, bold, bg blue, bright yellow
    // Session name: bold bright cyan on blue.
    const SESSION: &str = "\x1b[0;1;44;96m"; // reset, bold, bg blue, bright cyan
    // Activity bullet: bold bright red on blue.
    const ACTIVITY: &str = "\x1b[0;1;44;91m";
    const RESET: &str = "\x1b[0m";
    const WARN: &str = "\x1b[0;1;44;31m"; // reset, bold red on blue

    let server_hash = server_version.rsplit('-').next().unwrap_or(server_version);
    let mismatch = server_version != version::VERSION;
    let version_marker = if mismatch {
        // Restore BAR after the bang so the blue background continues.
        format!("{WARN}!{BAR}")
    } else {
        String::new()
    };
    let burst_marker = if high_output {
        format!("{WARN}[BURST]{BAR} ")
    } else {
        String::new()
    };

    // Per-window mouse marker: cyan [M] on blue when that window's pane
    // requested mouse tracking.
    const MWANT: &str = "\x1b[0;44;96m";

    let mut parts: Vec<String> = Vec::new();
    for (i, name) in windows.iter().enumerate() {
        let has_act = activity.get(i).copied().unwrap_or(false);
        let m = if mouse.get(i).copied().unwrap_or(false) {
            format!("{MWANT}[M]{BAR}")
        } else {
            String::new()
        };
        if i == active {
            parts.push(format!(
                "{}{}:{}*{}{}{}",
                ACTIVE, i, name, BAR, m, burst_marker
            ));
        } else if has_act {
            parts.push(format!("{ACTIVITY}●{BAR}{}:{}{}", i, name, m));
        } else {
            parts.push(format!("{}:{}{}", i, name, m));
        }
    }
    let identity = if server.is_empty() {
        format!("{SESSION}{session}{BAR}")
    } else {
        format!("{server}:{SESSION}{session}{BAR}")
    };

    // Visible layout: "lrmux <hash><marker> | <identity> | <parts…>".
    // Track each window entry's column span while composing so mouse
    // clicks on the status bar row can be hit-tested against it.
    let head_visible = "lrmux ".chars().count()
        + server_hash.chars().count()
        + usize::from(mismatch)
        + " | ".chars().count()
        + strip_ansi(&identity).chars().count()
        + " | ".chars().count();
    let mut spans: Vec<(u16, u16, u8)> = Vec::with_capacity(windows.len());
    let mut col = head_visible as u16 + 1;
    for (i, part) in parts.iter().enumerate() {
        let w = strip_ansi(part).chars().count() as u16;
        spans.push((col, col + w, i as u8));
        col += w + 3; // entries are joined with " | "
    }

    (
        format!(
            "{}lrmux {}{}{} | {} | {}{}",
            BAR,
            version_marker,
            server_hash,
            BAR,
            identity,
            parts.join(" | "),
            RESET
        ),
        spans,
    )
}

/// Compose the outer-terminal (iTerm tab/window) title shown while
/// attached: `lrmux - server:session:window`, prefixed with `● ` when any
/// window has unseen output — the same flags that drive the status-bar
/// bullets. Names are user-controlled (rename-session/window), so control
/// characters are stripped to keep them out of the OSC payload.
fn outer_title(
    server: &str,
    session: &str,
    windows: &[String],
    active: usize,
    activity: &[bool],
) -> String {
    let clean = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>();
    let window = windows.get(active).map(String::as_str).unwrap_or("?");
    let dot = if activity.iter().any(|a| *a) {
        "● "
    } else {
        ""
    };
    format!(
        "{dot}lrmux - {}:{}:{}",
        clean(server),
        clean(session),
        clean(window)
    )
}

/// Render the status bar at the bottom of the terminal.
/// Status sits on [`crate::term::status_bar_row`] (second-to-last when an
/// IME margin is reserved). After rendering, the cursor is repositioned
/// to the grid cursor location.
fn render_status_bar(
    stdout: &mut TraceStdout,
    text: &str,
    term_rows: usize,
    term_cols: usize,
    grid: &Grid,
    mouse_on: bool,
) -> io::Result<()> {
    let row = crate::term::status_bar_row(term_rows);
    let max_cols = term_cols.min(500);
    // Truncate to the terminal width. An untruncated bar wraps on narrow
    // clients (Termux); Termux then scrolls the DECSTBM content region
    // because its auto-wrap path keys off mBottomMargin even when the
    // cursor sits on the status row below that margin — one scroll per
    // keystroke, with the diff renderer leaving the new glyph one row
    // below the scrolled prompt.
    let clipped = truncate_ansi(text, max_cols);
    let visible_len = strip_ansi(&clipped).chars().count().min(max_cols);
    // DECAWM off for the paint: last-column pad/`[M]` must not wrap.
    write!(stdout, "\x1b[?7l\x1b[0m\x1b[{};1H\x1b[2K", row)?;
    stdout.write_all(clipped.as_bytes())?;
    if visible_len < max_cols {
        // Full SGR reset + blue bg (no reverse/underline/bold).
        write!(stdout, "\x1b[0;44m{}", " ".repeat(max_cols - visible_len))?;
    }
    stdout.write_all(b"\x1b[0m")?;
    draw_mouse_button(stdout, term_rows, term_cols, mouse_on)?;
    // Keep the IME/compose margin blank so dead-key previews stay there
    // instead of shoving the status bar up.
    if row < term_rows {
        write!(stdout, "\x1b[{};1H\x1b[2K", term_rows)?;
    }
    write!(stdout, "\x1b[?7h")?;
    // Reposition cursor to the grid cursor location so the user sees
    // the cursor in the pane, not on the status bar.
    if grid.cursor_visible {
        let view_rows = grid.rows().min(crate::term::content_rows(term_rows));
        let view_cols = grid.cols().min(term_cols);
        if grid.cursor_row < view_rows && grid.cursor_col < view_cols {
            write!(
                stdout,
                "\x1b[{};{}H",
                grid.cursor_row + 1,
                grid.cursor_col + 1
            )?;
        }
    }
    stdout.flush()?;
    Ok(())
}

/// Render the status bar with a flash message appended on the right.
fn render_flash_status_bar(
    stdout: &mut TraceStdout,
    msg: &str,
    normal_text: &str,
    term_rows: usize,
    term_cols: usize,
    grid: &Grid,
    mouse_on: bool,
) -> io::Result<()> {
    let row = crate::term::status_bar_row(term_rows);
    let max_cols = term_cols.min(500);

    let normal_len = strip_ansi(normal_text).chars().count();

    // Flash message in bold yellow on blue, with a separator.
    // Leading `0;` clears reverse/underline inherited from the pane.
    const FLASH: &str = "\x1b[0;1;44;93m"; // reset, bold, bg blue, bright yellow
    const BAR: &str = "\x1b[0;44;97m"; // reset, bg blue, bright white

    let flash_text = format!("{}  ⚠ {}{}", FLASH, msg, BAR);
    let flash_len = strip_ansi(&flash_text).chars().count();

    // Prefer flash when both don't fit; always ANSI-aware truncate.
    let combined = if normal_len + flash_len <= max_cols {
        format!("{normal_text}{flash_text}")
    } else {
        flash_text
    };
    let clipped = truncate_ansi(&combined, max_cols);
    let visible_len = strip_ansi(&clipped).chars().count().min(max_cols);

    write!(stdout, "\x1b[?7l\x1b[0m\x1b[{};1H\x1b[2K", row)?;
    stdout.write_all(clipped.as_bytes())?;
    if visible_len < max_cols {
        write!(stdout, "\x1b[0;44m{}", " ".repeat(max_cols - visible_len))?;
    }
    stdout.write_all(b"\x1b[0m")?;
    draw_mouse_button(stdout, term_rows, term_cols, mouse_on)?;
    if row < term_rows {
        write!(stdout, "\x1b[{};1H\x1b[2K", term_rows)?;
    }
    write!(stdout, "\x1b[?7h")?;

    if grid.cursor_visible {
        let view_rows = grid.rows().min(crate::term::content_rows(term_rows));
        let view_cols = grid.cols().min(term_cols);
        if grid.cursor_row < view_rows && grid.cursor_col < view_cols {
            write!(
                stdout,
                "\x1b[{};{}H",
                grid.cursor_row + 1,
                grid.cursor_col + 1
            )?;
        }
    }
    stdout.flush()?;
    Ok(())
}

/// Strip ANSI escape sequences from a string to measure visible width.
fn strip_ansi(s: &str) -> String {
    let mut result = String::new();
    let mut in_esc = false;
    for ch in s.chars() {
        if in_esc {
            // End of escape sequence: letter (e.g. 'm', 'H', 'K', 'r', 'S', 'J')
            if ch.is_ascii_alphabetic() {
                in_esc = false;
            }
        } else if ch == '\x1b' {
            in_esc = true;
        } else {
            result.push(ch);
        }
    }
    result
}

/// Truncate a string that may contain ANSI escapes to `width` visible
/// characters, copying escape sequences verbatim. Used so the status bar
/// never wraps on a narrow client.
fn truncate_ansi(s: &str, width: usize) -> String {
    let cs: Vec<char> = s.chars().collect();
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
            Some(next) => {
                out.push(next);
                i += 1;
            }
            None => {}
        }
    }
    out
}

/// Update the renderer's viewport based on terminal and grid dimensions.
fn update_viewport(
    renderer: &mut render::Renderer,
    term_rows: usize,
    term_cols: usize,
    grid_rows: usize,
    grid_cols: usize,
) {
    let view_rows = grid_rows.min(crate::term::content_rows(term_rows));
    let view_cols = grid_cols.min(term_cols);
    renderer.set_viewport(view_rows, view_cols);
}

/// Restore the normal (non-copy-mode) view after exiting copy mode.
fn restore_normal_view(
    renderer: &mut render::Renderer,
    grid: &mut Grid,
    status_text: &str,
    term_rows: usize,
    term_cols: usize,
    mouse_on: bool,
) -> io::Result<()> {
    let mut stdout = client_stdout();
    // Hide cursor (copy mode shows it; normal mode hides it).
    stdout.write_all(b"\x1b[?25l")?;
    // Reset scroll region to exclude status bar, then clear and re-render.
    let view_rows = crate::term::content_rows(term_rows).max(1);
    write!(stdout, "\x1b[1;{}r\x1b[2J\x1b[H", view_rows)?;
    renderer.invalidate();
    grid.mark_all_dirty();
    renderer.render(&mut stdout, grid)?;
    render_filler(&mut stdout, grid.rows(), grid.cols(), term_rows, term_cols)?;
    render_status_bar(
        &mut client_stdout(),
        status_text,
        term_rows,
        term_cols,
        grid,
        mouse_on,
    )?;
    Ok(())
}

/// Render the filler region: the area beyond the canonical grid when the
/// terminal is larger than the grid. Uses a dim background with a thin
/// border line separating content from filler (per §2.16 of the design doc).
fn render_filler(
    stdout: &mut TraceStdout,
    grid_rows: usize,
    grid_cols: usize,
    term_rows: usize,
    term_cols: usize,
) -> io::Result<()> {
    let content_rows = crate::term::content_rows(term_rows); // minus status + IME margin
    let content_cols = term_cols;

    // Filler color: dim dark gray background.
    const FILLER_BG: &str = "\x1b[48;5;236m";
    const BORDER: &str = "\x1b[90m"; // bright black (gray)
    const RESET: &str = "\x1b[0m";

    let has_bottom_filler = grid_rows < content_rows;
    let has_right_filler = grid_cols < content_cols;

    // 1. Fill columns to the right of the grid (in visible grid rows).
    if has_right_filler {
        for row in 1..=grid_rows.min(content_rows) {
            // Filler background for the right side.
            write!(stdout, "\x1b[{};{}H{}", row, grid_cols + 1, FILLER_BG)?;
            for _ in grid_cols..content_cols {
                write!(stdout, " ")?;
            }
        }
        // Vertical border between grid and filler columns.
        if grid_cols > 0 {
            for row in 1..=grid_rows.min(content_rows) {
                write!(
                    stdout,
                    "\x1b[{};{}H{}│{}",
                    row,
                    grid_cols + 1,
                    BORDER,
                    RESET
                )?;
            }
        }
    }

    // 2. Fill rows below the grid (between grid and status bar).
    if has_bottom_filler {
        // Horizontal border row: draw ─ across the grid width.
        write!(stdout, "\x1b[{};1H{}", grid_rows + 1, BORDER)?;
        let h_border_cols = grid_cols.min(content_cols);
        for _ in 0..h_border_cols {
            write!(stdout, "─")?;
        }
        // At the corner where horizontal and vertical borders meet, draw ┘.
        // Then fill the rest of the border row with filler background.
        if has_right_filler && grid_cols > 0 && grid_cols < content_cols {
            write!(
                stdout,
                "\x1b[{};{}H{}┘{}",
                grid_rows + 1,
                grid_cols + 1,
                BORDER,
                FILLER_BG
            )?;
            for _ in (grid_cols + 1)..content_cols {
                write!(stdout, " ")?;
            }
        } else if content_cols > grid_cols {
            // No right filler border, just fill with filler background.
            write!(stdout, "{}", FILLER_BG)?;
            for _ in grid_cols..content_cols {
                write!(stdout, " ")?;
            }
        }

        // Filler rows below the border: fill full width with filler background.
        // No vertical border here — the corner ┘ already closes the border.
        for row in (grid_rows + 2)..=content_rows {
            write!(stdout, "\x1b[{};1H\x1b[2K{}", row, FILLER_BG)?;
            for _ in 0..content_cols {
                write!(stdout, " ")?;
            }
        }
    }

    stdout.write_all(RESET.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

/// Apply a row of cells to the local grid.
fn apply_row(grid: &mut Grid, row: usize, cells: &[Cell]) {
    if row >= grid.rows() {
        return;
    }
    if let Some(r) = grid.row_mut(row) {
        for (col, cell) in cells.iter().enumerate() {
            if col >= r.len() {
                break;
            }
            r[col] = cell.clone();
        }
    }
    grid.mark_dirty(row);
}

/// Restore the terminal (exit alternate screen, show cursor).
fn restore_terminal() {
    let mut stdout = client_stdout();
    // Disable mouse reporting we may have enabled, reset scroll region
    // to full screen, show cursor, clear screen.
    let _ = stdout.write_all(mouse::terminal_teardown().as_bytes());
    // Drop Kitty keyboard mode so the shell outside lrmux still sees
    // Ctrl-C as 0x03. Harmless on terminals that ignore the sequence.
    let _ = stdout.write_all(b"\x1b[=0u");
    let _ = stdout.write_all(b"\x1b[r\x1b[?25h\x1b[2J\x1b[H");
    let _ = stdout.flush();
}

/// Runtime mouse override toggled by `Ctrl-A m` or a click on the
/// status-bar [M] control (which can only disable — when reporting is
/// off, clicks never reach us).
#[derive(Clone, Copy, PartialEq, Eq)]
enum MouseOverride {
    /// Follow the configured `behavior.mouse` policy.
    Auto,
    /// Reporting on regardless of pane requests.
    ForceOn,
    /// Reporting off regardless of pane requests.
    ForceOff,
}

impl MouseOverride {
    fn next(self) -> Self {
        match self {
            Self::Auto => Self::ForceOn,
            Self::ForceOn => Self::ForceOff,
            Self::ForceOff => Self::Auto,
        }
    }
}

/// Outer-terminal mouse policy state: config mode + runtime override +
/// the auto_enable sticky latch.
struct MouseCtl {
    mode: crate::config::MouseMode,
    ovr: MouseOverride,
    latched: bool,
}

/// The effective outer-terminal mouse mask.
///
/// Base is the child's tracking mask, widened to button-events (1002)
/// when something local needs reports — copy mode selection or the
/// altscroll wheel translation. The configured mode can force that on
/// (`always_on`, or `auto_enable` after the first pane request) or fully
/// off (`off`); the runtime override always wins last.
fn desired_mouse_mask(ctl: &mut MouseCtl, grid: &Grid, local: bool) -> u8 {
    use crate::config::MouseMode;
    if ctl.mode == MouseMode::AutoEnable && grid.mouse_tracking != 0 {
        ctl.latched = true;
    }
    // Runtime override wins over the configured mode in both directions.
    if ctl.ovr == MouseOverride::ForceOff {
        return 0;
    }
    if ctl.mode == MouseMode::Off && ctl.ovr != MouseOverride::ForceOn {
        return 0;
    }
    let mut desired = grid.mouse_tracking;
    if local || (grid.mouse_altscroll && desired == 0) {
        desired |= 0b010;
    }
    if ctl.mode == MouseMode::AlwaysOn
        || (ctl.mode == MouseMode::AutoEnable && ctl.latched)
        || ctl.ovr == MouseOverride::ForceOn
    {
        desired |= 0b010;
    }
    desired
}

/// Keep the outer terminal's mouse reporting in sync with what can use
/// reports: the child's tracking mask, alternate-scroll (wheel→arrows
/// translation needs wheel reports), or copy mode (drag-select) — all
/// under the configured policy and runtime override. With none of those,
/// reporting stays off and the terminal keeps its native wheel
/// scrollback and selection — lrmux never interprets the wheel.
/// Returns true when the applied mask changed (status bar repaint).
fn sync_mouse_modes(
    applied: &mut Option<(u8, bool)>,
    grid: &Grid,
    decoder: &mut mouse::Decoder,
    local: bool,
    ctl: &mut MouseCtl,
) -> bool {
    let desired = desired_mouse_mask(ctl, grid, local);
    let pixels = desired != 0 && grid.mouse_pixels;
    if *applied == Some((desired, pixels)) {
        return false;
    }
    let mut stdout = client_stdout();
    let _ = stdout.write_all(mouse::terminal_teardown().as_bytes());
    if desired != 0 {
        let _ = stdout.write_all(mouse::terminal_setup(desired, pixels).as_bytes());
    }
    let _ = stdout.flush();
    *applied = Some((desired, pixels));
    decoder.set_active(desired != 0);
    true
}

/// Whether outer-terminal mouse reports can currently reach us.
fn mouse_reporting_on(applied: Option<(u8, bool)>) -> bool {
    applied.map(|(m, _)| m).unwrap_or(0) != 0
}

/// Outer-TTY pixel geometry from CSI 14t/16t.
#[derive(Debug, Clone, Copy)]
struct PixelGeo {
    cell_w: u16,
    cell_h: u16,
    win_w: u16,
    win_h: u16,
}

/// Paint the `[M]`/`[m]` mouse-reporting indicator at the status bar's
/// right edge: bright green while reports reach lrmux (clickable —
/// disables), dim while off (clicks can't reach us then; `Ctrl-A m`
/// re-enables).
fn draw_mouse_button(
    stdout: &mut TraceStdout,
    term_rows: usize,
    term_cols: usize,
    on: bool,
) -> io::Result<()> {
    if term_cols < 8 {
        return Ok(());
    }
    let (style, label) = if on {
        ("\x1b[0;1;44;92m", "[M]")
    } else {
        ("\x1b[0;2;44;37m", "[m]")
    };
    write!(
        stdout,
        "\x1b[{};{}H{}{}\x1b[0m",
        crate::term::status_bar_row(term_rows),
        term_cols - 2,
        style,
        label
    )?;
    Ok(())
}

/// Try to parse a complete server frame from the buffer.
fn try_parse_server_frame(buf: &mut Vec<u8>) -> io::Result<Option<ServerMsg>> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let frame: Vec<u8> = buf.drain(..4 + len).collect();
    let mut cursor = io::Cursor::new(frame);
    let msg = proto::decode_server(&mut cursor)?;
    Ok(Some(msg))
}

/// Restore the pane view after a full-screen overlay (help, server log,
/// session chooser) is dismissed. Re-establishes the scroll region,
/// forces a full repaint + status bar, then asks the server for a fresh
/// snapshot — a plain re-render can leave stale rows after the overlay
/// cleared the screen.
fn restore_after_overlay(
    renderer: &mut render::Renderer,
    grid: &mut composite::WindowView,
    status_text: &str,
    term_rows: usize,
    term_cols: usize,
    applied_mouse: Option<(u8, bool)>,
    stream: &mut ipc::ConnStream,
) -> io::Result<()> {
    renderer.invalidate();
    grid.mark_all_dirty();
    let view_rows = crate::term::content_rows(term_rows);
    let mut stdout = client_stdout();
    write!(stdout, "\x1b[1;{}r", view_rows.max(1))?;
    renderer.render(&mut stdout, &mut grid.composite)?;
    render_filler(
        &mut stdout,
        grid.win_rows,
        grid.win_cols,
        term_rows,
        term_cols,
    )?;
    render_status_bar(
        &mut stdout,
        status_text,
        term_rows,
        term_cols,
        &grid.composite,
        mouse_reporting_on(applied_mouse),
    )?;
    send_cmd(stream, &ClientMsg::Refresh)
}

/// Show the server ring log as a temporary overlay.
/// Waits for any key to dismiss.
fn show_log_overlay(lines: &[String]) {
    use std::io::Read;
    let mut stdout = client_stdout();
    let (rows, cols) = terminal::get_size();

    // Clear screen and show the log.
    write!(stdout, "\x1b[2J\x1b[H\x1b[?25h").ok();
    stdout.flush().ok();

    let title = "lrmux server log (press any key to dismiss)";
    write!(stdout, "\x1b[1;36m{title}\x1b[0m\r\n").ok();
    write!(
        stdout,
        "\x1b[90m{}\x1b[0m\r\n",
        "─".repeat(cols.saturating_sub(1) as usize)
    )
    .ok();

    let available = rows.saturating_sub(3) as usize;
    let start = if lines.len() > available {
        lines.len() - available
    } else {
        0
    };
    for line in &lines[start..] {
        // Truncate to terminal width.
        let truncated: String = line.chars().take(cols.saturating_sub(1) as usize).collect();
        write!(stdout, "{truncated}\r\n").ok();
    }

    stdout.flush().ok();

    // Wait for a single keypress to dismiss.
    let mut buf = [0u8; 1];
    let _ = std::io::stdin().read(&mut buf);

    // Clear and request a full re-render.
    write!(stdout, "\x1b[2J\x1b[H\x1b[?25l").ok();
    stdout.flush().ok();
}

/// Show a session chooser overlay.
/// Returns the selected session name, or None if cancelled.
fn show_session_chooser(sessions: &[String]) -> Option<String> {
    use std::io::Read;
    let mut stdout = client_stdout();
    let (rows, _cols) = terminal::get_size();

    write!(stdout, "\x1b[2J\x1b[H\x1b[?25h").ok();
    stdout.flush().ok();

    let title = "lrmux sessions (number to switch, any other key to cancel)";
    write!(stdout, "\x1b[1;36m{title}\x1b[0m\r\n").ok();
    write!(stdout, "\r\n").ok();

    let available = rows.saturating_sub(4) as usize;
    for (i, name) in sessions.iter().take(available).enumerate() {
        write!(stdout, "  \x1b[1;33m{i}\x1b[0m  {name}\r\n").ok();
    }

    stdout.flush().ok();

    // Wait for a single keypress.
    let mut buf = [0u8; 1];
    if std::io::stdin().read(&mut buf).is_ok() && buf[0] >= b'0' && buf[0] <= b'9' {
        let idx = (buf[0] - b'0') as usize;
        if idx < sessions.len() {
            // Clear and request a full re-render.
            write!(stdout, "\x1b[2J\x1b[H\x1b[?25l").ok();
            stdout.flush().ok();
            return Some(sessions[idx].clone());
        }
    }

    // Clear and request a full re-render.
    write!(stdout, "\x1b[2J\x1b[H\x1b[?25l").ok();
    stdout.flush().ok();
    None
}

/// Overlay pane indices (tmux display-panes). Digit focuses that pane;
/// Esc / other key / timeout dismisses.
fn show_pane_numbers_overlay(
    grid: &composite::WindowView,
    stream: &mut ipc::ConnStream,
) -> io::Result<()> {
    use std::io::Read;
    use std::os::unix::io::AsRawFd;

    if grid.pane_count() == 0 {
        return Ok(());
    }
    let mut panes: Vec<(u32, crate::proto::PaneRect)> = grid
        .panes
        .iter()
        .filter(|(_, p)| !grid.zoomed || p.rect.pane_id == grid.active_pane)
        .map(|(_, p)| (p.rect.pane_id, p.rect))
        .collect();
    panes.sort_by_key(|(_, r)| (r.y, r.x));

    let mut stdout = client_stdout();
    for (i, (_, r)) in panes.iter().enumerate() {
        if i > 9 {
            break;
        }
        let row = r.y as usize + r.rows as usize / 2;
        let col = r.x as usize + r.cols as usize / 2;
        // 1-based screen coords; bold black on yellow so it pops.
        write!(
            stdout,
            "\x1b[{};{}H\x1b[1;43;30m {} \x1b[0m",
            row + 1,
            col.saturating_add(1),
            i
        )?;
    }
    stdout.flush()?;

    // Wait up to 10s for a digit (or Esc / other key to cancel).
    let stdin = std::io::stdin();
    let fd = stdin.as_raw_fd();
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut pollfd, 1, 10_000) };
    if ready > 0 {
        let mut buf = [0u8; 1];
        if stdin.lock().read(&mut buf).is_ok()
            && let b'0'..=b'9' = buf[0]
        {
            let idx = (buf[0] - b'0') as usize;
            if let Some((pane_id, _)) = panes.get(idx) {
                send_cmd(stream, &ClientMsg::FocusPane { pane_id: *pane_id })?;
            }
        }
    }
    Ok(())
}

/// Show the keybindings help as a temporary overlay.
/// Waits for any key to dismiss.
fn show_help_overlay(
    server_version: &str,
    negotiated_proto: u16,
    server_proto_range: proto::ProtoRange,
) {
    use std::io::Read;
    let mut stdout = client_stdout();
    let (rows, _cols) = terminal::get_size();

    write!(stdout, "\x1b[2J\x1b[H\x1b[?25h").ok();
    stdout.flush().ok();

    let title = "lrmux keybindings (press any key to dismiss)";
    write!(stdout, "\x1b[1;36m{title}\x1b[0m\r\n").ok();
    let client_range = proto::proto_range();
    write!(
        stdout,
        "  client: \x1b[33m{}\x1b[0m  \x1b[36m(Proto Versions: v{}-v{})\x1b[0m\r\n",
        version::VERSION,
        client_range.min,
        client_range.max
    )
    .ok();
    write!(
        stdout,
        "  server: \x1b[33m{}\x1b[0m  \x1b[36m(Proto Versions: v{}-v{})\x1b[0m\r\n",
        server_version, server_proto_range.min, server_proto_range.max
    )
    .ok();
    write!(
        stdout,
        "  Negotiated Protocol Version: \x1b[33mv{negotiated_proto}\x1b[0m\r\n"
    )
    .ok();
    write!(stdout, "\r\n").ok();

    let bindings = [
        ("Ctrl-A c", "New window"),
        ("Ctrl-A n / Space / Ctrl-Space", "Next window"),
        ("Ctrl-A p / Ctrl-P", "Previous window"),
        ("Ctrl-A Ctrl-A", "Toggle last focused window"),
        ("Ctrl-A a", "Send Ctrl-A to pane"),
        ("Ctrl-A 0-9", "Select window by index"),
        ("Ctrl-A C", "New session"),
        ("Ctrl-A N", "Next session"),
        ("Ctrl-A P", "Previous session"),
        ("Ctrl-A $", "Rename session"),
        ("Ctrl-A K", "Kill session (confirm)"),
        ("Ctrl-A x / k", "Kill pane (confirm y/n)"),
        ("Ctrl-A -", "Split top/bottom"),
        ("Ctrl-A |", "Split left/right"),
        ("Ctrl-A ←↑↓→", "Focus pane in direction"),
        ("Ctrl-A Tab / o", "Next pane"),
        ("Ctrl-A Shift-Tab / ;", "Previous pane"),
        ("Ctrl-A z", "Zoom / unzoom pane"),
        ("Ctrl-A l", "Cycle layout (even-h/v/tiled)"),
        ("Ctrl-A q", "Show pane numbers"),
        ("Ctrl-A [", "Enter copy mode"),
        ("Ctrl-A ]", "Paste from buffer"),
        ("Ctrl-A F", "Resize to terminal size"),
        ("Ctrl-A r", "Refresh screen"),
        ("Ctrl-A ,", "Network / PSK setup"),
        ("Ctrl-A d / Ctrl-D", "Detach"),
        ("Ctrl-A /", "Detach to session selector"),
        ("Ctrl-A \\", "Show server log"),
        ("Ctrl-A ?", "Show this help"),
    ];

    for (key, desc) in &bindings {
        write!(stdout, "  \x1b[1;33m{key:<35}\x1b[0m {desc}\r\n").ok();
    }

    // Ensure we don't overflow.
    if rows as usize > bindings.len() + 4 {
        write!(stdout, "\r\n").ok();
    }

    stdout.flush().ok();

    // Wait for a single keypress to dismiss.
    let mut buf = [0u8; 1];
    let _ = std::io::stdin().read(&mut buf);

    // Clear and request a full re-render.
    write!(stdout, "\x1b[2J\x1b[H\x1b[?25l").ok();
    stdout.flush().ok();
}

/// Query OSC 10/11 on the outer TTY and send `TermPalette` to the server.
/// Non-reply bytes picked up while probing (user keystrokes read
/// alongside the reply) go into `extra_input` for the caller to re-feed
/// as input instead of dropping them.
/// How long an OSC probe waits for a reply per channel. Real terminals
/// answer in a few ms; 300ms still covers laggy SSH links while a silent
/// terminal costs a fraction of a second instead of the old 2s per
/// attempt — which stacked across channels and colors into a multi-second
/// attach freeze (e.g. on tablet terminals that don't answer OSC at all).
const OSC_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);

/// Liveness cache for the outer-TTY query channels. A channel that timed
/// out once is marked dead: a terminal that doesn't answer OSC won't
/// start answering on the next probe, and retrying would re-freeze the
/// input loop for the whole timeout on every subsequent query.
#[derive(Default)]
pub(crate) struct OscProbe {
    /// stdin/stdout channel (interactive attach only).
    stdio: Option<bool>,
    /// /dev/tty channel — fallback for the interactive client, and the
    /// only channel for -CC where stdout is the control-mode stream.
    dev_tty: Option<bool>,
}

impl OscProbe {
    fn alive(known: Option<bool>) -> bool {
        known != Some(false)
    }
}

pub(crate) fn report_outer_term_palette(
    stream: &mut impl Write,
    extra_input: &mut Vec<u8>,
    probe: &mut OscProbe,
) -> io::Result<()> {
    // Both queries go out in one write per channel — the wait covers both
    // replies, halving the worst-case block on slow or silent terminals.
    let mut fg = None;
    let mut bg = None;
    let take = |code: u8, res: &mut Vec<Option<Vec<u8>>>| {
        let i = if code == 10 { 0 } else { 1 };
        res[i]
            .take()
            .and_then(|d| crate::term::parse_osc_color_reply(&d))
            .map(|(_, rgb)| rgb)
    };
    if OscProbe::alive(probe.stdio) {
        let mut res = query_osc_colors_on_fds(
            libc::STDIN_FILENO,
            libc::STDOUT_FILENO,
            &[10, 11],
            true,
            extra_input,
        );
        probe.stdio = Some(res.iter().any(Option::is_some));
        fg = take(10, &mut res);
        bg = take(11, &mut res);
    }
    if (fg.is_none() || bg.is_none()) && OscProbe::alive(probe.dev_tty) {
        let codes: Vec<u8> = [(fg.is_none()).then_some(10), (bg.is_none()).then_some(11)]
            .into_iter()
            .flatten()
            .collect();
        let mut res = query_osc_colors_via_dev_tty(&codes, true, extra_input);
        probe.dev_tty = Some(res.iter().any(Option::is_some));
        for (code, r) in codes.iter().zip(res.iter_mut()) {
            let rgb = r
                .take()
                .and_then(|d| crate::term::parse_osc_color_reply(&d))
                .map(|(_, rgb)| rgb);
            match code {
                10 => fg = rgb,
                _ => bg = rgb,
            }
        }
    }
    if fg.is_none() && bg.is_none() {
        return Ok(());
    }
    let msg = proto::encode_client(&ClientMsg::TermPalette { fg, bg });
    proto::send(stream, &msg)
}

/// Probe outer cell/window pixels. Prefer `TIOCGWINSZ` (what `kitten icat`
/// uses); fall back to CSI 14t/16t when the ioctl reports 0×0 pixels.
fn probe_outer_pixel_geometry(extra_input: &mut Vec<u8>) -> Option<PixelGeo> {
    if let Some(ws) = crate::term::winsize::outer()
        && let Some((cell_w, cell_h)) = ws.cell_size()
    {
        return Some(PixelGeo {
            cell_w,
            cell_h,
            win_w: ws.xpixel,
            win_h: ws.ypixel,
        });
    }
    // CSI fallback for terminals that omit pixels from the ioctl.
    let query = b"\x1b[14t\x1b[16t";
    let mut buf = Vec::new();
    if write_and_read_xtwinops(libc::STDIN_FILENO, libc::STDOUT_FILENO, query, &mut buf)
        && let Some(geo) = parse_xtwinops_replies(&buf, extra_input)
    {
        return Some(geo);
    }
    let fd = unsafe { libc::open(c"/dev/tty".as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
    if fd >= 0 {
        struct TtyFd(i32);
        impl Drop for TtyFd {
            fn drop(&mut self) {
                unsafe {
                    libc::close(self.0);
                }
            }
        }
        let tty = TtyFd(fd);
        buf.clear();
        if write_and_read_xtwinops(tty.0, tty.0, query, &mut buf)
            && let Some(geo) = parse_xtwinops_replies(&buf, extra_input)
        {
            return Some(geo);
        }
    }
    None
}

fn write_and_read_xtwinops(in_fd: i32, out_fd: i32, query: &[u8], buf: &mut Vec<u8>) -> bool {
    let n = unsafe { libc::write(out_fd, query.as_ptr() as *const _, query.len()) };
    if n < 0 {
        return false;
    }
    let deadline = std::time::Instant::now() + OSC_REPLY_TIMEOUT;
    let mut tmp = [0u8; 256];
    while std::time::Instant::now() < deadline {
        let mut pfd = libc::pollfd {
            fd: in_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let remain = deadline.saturating_duration_since(std::time::Instant::now());
        let ms = remain.as_millis().min(i32::MAX as u128) as i32;
        let pr = unsafe { libc::poll(&mut pfd, 1, ms) };
        if pr <= 0 {
            break;
        }
        let rn = unsafe { libc::read(in_fd, tmp.as_mut_ptr() as *mut _, tmp.len()) };
        if rn > 0 {
            buf.extend_from_slice(&tmp[..rn as usize]);
            // Got both reply kinds or enough data to parse.
            if buf.windows(3).any(|w| w == b"[4;") && buf.windows(3).any(|w| w == b"[6;") {
                break;
            }
            if buf.len() > 128 {
                break;
            }
        } else if rn == 0 {
            break;
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::WouldBlock
                && err.kind() != std::io::ErrorKind::Interrupted
            {
                break;
            }
        }
    }
    !buf.is_empty()
}

/// Pull CSI 4;h;w t and CSI 6;ch;cw t out of a probe buffer; leftover
/// bytes (keystrokes) go to `extra_input`.
fn parse_xtwinops_replies(buf: &[u8], extra_input: &mut Vec<u8>) -> Option<PixelGeo> {
    let mut cell_w = 0u16;
    let mut cell_h = 0u16;
    let mut win_w = 0u16;
    let mut win_h = 0u16;
    let mut i = 0;
    while i < buf.len() {
        if buf[i] == 0x1b && i + 1 < buf.len() && buf[i + 1] == b'[' {
            // Scan for final `t`.
            let mut j = i + 2;
            while j < buf.len() && buf[j] != b't' {
                let b = buf[j];
                if !b.is_ascii_digit() && b != b';' {
                    break;
                }
                j += 1;
            }
            if j < buf.len() && buf[j] == b't' {
                let params = std::str::from_utf8(&buf[i + 2..j]).unwrap_or("");
                let parts: Vec<u16> = params.split(';').filter_map(|s| s.parse().ok()).collect();
                if parts.len() >= 3 {
                    match parts[0] {
                        4 => {
                            win_h = parts[1];
                            win_w = parts[2];
                        }
                        6 => {
                            cell_h = parts[1];
                            cell_w = parts[2];
                        }
                        _ => extra_input.extend_from_slice(&buf[i..=j]),
                    }
                } else {
                    extra_input.extend_from_slice(&buf[i..=j]);
                }
                i = j + 1;
                continue;
            }
        }
        extra_input.push(buf[i]);
        i += 1;
    }
    if cell_w == 0 || cell_h == 0 {
        return None;
    }
    // If 14t was missing, derive a window size from cells × terminal size.
    if win_w == 0 || win_h == 0 {
        let (rows, cols) = terminal::get_size();
        win_w = (cols as u32)
            .saturating_mul(cell_w as u32)
            .min(u32::from(u16::MAX)) as u16;
        win_h = (rows as u32)
            .saturating_mul(cell_h as u32)
            .min(u32::from(u16::MAX)) as u16;
    }
    Some(PixelGeo {
        cell_w,
        cell_h,
        win_w,
        win_h,
    })
}

/// Query the outer terminal's OSC 10 (fg) or 11 (bg) color.
///
/// Tries stdout/stdin first (the fds the interactive client already has on
/// the user's terminal), then `/dev/tty` as a fallback — unless `probe`
/// already knows that channel is dead. A failed query surfaces as vim
/// E1568 and wrong `background` / colorscheme colors.
pub(crate) fn query_outer_osc_color(
    code: u8,
    bell_terminated: bool,
    extra_input: &mut Vec<u8>,
    probe: &mut OscProbe,
) -> Option<Vec<u8>> {
    if code != 10 && code != 11 {
        return None;
    }
    if OscProbe::alive(probe.stdio) {
        let mut res = query_osc_colors_on_fds(
            libc::STDIN_FILENO,
            libc::STDOUT_FILENO,
            &[code],
            bell_terminated,
            extra_input,
        );
        probe.stdio = Some(res[0].is_some());
        if let Some(reply) = res[0].take() {
            return Some(reply);
        }
    }
    if OscProbe::alive(probe.dev_tty) {
        let mut res = query_osc_colors_via_dev_tty(&[code], bell_terminated, extra_input);
        probe.dev_tty = Some(res[0].is_some());
        if let Some(reply) = res[0].take() {
            return Some(reply);
        }
    }
    None
}

/// Control-mode variant: never write OSC to stdout (that's the tmux control
/// channel). Only query via `/dev/tty`.
pub(crate) fn query_outer_osc_color_for_control(
    code: u8,
    bell_terminated: bool,
    extra_input: &mut Vec<u8>,
    probe: &mut OscProbe,
) -> Option<Vec<u8>> {
    if code != 10 && code != 11 || !OscProbe::alive(probe.dev_tty) {
        return None;
    }
    let mut res = query_osc_colors_via_dev_tty(&[code], bell_terminated, extra_input);
    probe.dev_tty = Some(res[0].is_some());
    res[0].take()
}

fn query_osc_colors_via_dev_tty(
    codes: &[u8],
    bell_terminated: bool,
    extra_input: &mut Vec<u8>,
) -> Vec<Option<Vec<u8>>> {
    let fd = unsafe { libc::open(c"/dev/tty".as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
    if fd < 0 {
        return vec![None; codes.len()];
    }
    struct TtyFd(i32);
    impl Drop for TtyFd {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let tty = TtyFd(fd);
    query_osc_colors_on_fds(tty.0, tty.0, codes, bell_terminated, extra_input)
}

/// Returns one slot per queried code — the OSC reply bytes, or None on
/// timeout for that code. Bytes read that are not part of a reply —
/// pending input drained up front, user keystrokes arriving mid-wait,
/// trailing bytes after the last reply — are appended to `extra_input`
/// so the caller can re-feed them instead of swallowing what the user
/// typed while we were blocked probing.
fn query_osc_colors_on_fds(
    read_fd: i32,
    write_fd: i32,
    codes: &[u8],
    bell_terminated: bool,
    extra_input: &mut Vec<u8>,
) -> Vec<Option<Vec<u8>>> {
    // Disable ECHO while waiting for the reply. Interactive clients are
    // already raw, but control-mode / edge paths can still be cooked — and
    // an echoed OSC reply paints garbage on the user's screen.
    let mut saved_termios = None;
    if unsafe { libc::isatty(read_fd) } != 0 {
        let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(read_fd) };
        if let Ok(orig) = nix::sys::termios::tcgetattr(borrowed) {
            let mut quiet = orig.clone();
            quiet.local_flags.remove(
                nix::sys::termios::LocalFlags::ECHO
                    | nix::sys::termios::LocalFlags::ECHOE
                    | nix::sys::termios::LocalFlags::ECHOK
                    | nix::sys::termios::LocalFlags::ECHONL,
            );
            if nix::sys::termios::tcsetattr(borrowed, nix::sys::termios::SetArg::TCSANOW, &quiet)
                .is_ok()
            {
                saved_termios = Some(orig);
            }
        }
    }
    struct RestoreEcho(Option<(i32, nix::sys::termios::Termios)>);
    impl Drop for RestoreEcho {
        fn drop(&mut self) {
            if let Some((fd, ref orig)) = self.0 {
                let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
                let _ = nix::sys::termios::tcsetattr(
                    borrowed,
                    nix::sys::termios::SetArg::TCSANOW,
                    orig,
                );
            }
        }
    }
    let _echo_guard = RestoreEcho(saved_termios.map(|t| (read_fd, t)));

    // Drain pending input so leftover key bytes aren't mistaken for the
    // reply — but keep them: they are real user input, not garbage.
    let fl = unsafe { libc::fcntl(read_fd, libc::F_GETFL) };
    if fl >= 0 {
        unsafe {
            libc::fcntl(read_fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
    }
    {
        let mut tmp = [0u8; 256];
        loop {
            let n = unsafe { libc::read(read_fd, tmp.as_mut_ptr() as *mut _, tmp.len()) };
            if n > 0 {
                extra_input.extend_from_slice(&tmp[..n as usize]);
                client_trace("KEY", &tmp[..n as usize]);
                continue;
            }
            break;
        }
    }

    let mut query = Vec::with_capacity(16 * codes.len());
    for code in codes {
        query.extend_from_slice(b"\x1b]");
        query.extend_from_slice(code.to_string().as_bytes());
        query.extend_from_slice(b";?");
        if bell_terminated {
            query.push(0x07);
        } else {
            query.extend_from_slice(b"\x1b\\");
        }
    }
    let w = unsafe { libc::write(write_fd, query.as_ptr() as *const _, query.len()) };
    client_trace("QRY", &query);
    if w < 0 {
        if fl >= 0 {
            unsafe {
                libc::fcntl(read_fd, libc::F_SETFL, fl);
            }
        }
        return vec![None; codes.len()];
    }
    if write_fd == libc::STDOUT_FILENO {
        let _ = client_stdout().flush();
    }

    let mut replies: Vec<Option<Vec<u8>>> = vec![None; codes.len()];
    let mut buf = Vec::with_capacity(128);
    let mut tmp = [0u8; 256];
    let deadline = std::time::Instant::now() + OSC_REPLY_TIMEOUT;
    if fl >= 0 {
        unsafe {
            libc::fcntl(read_fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
    }
    loop {
        if replies.iter().all(Option::is_some) || std::time::Instant::now() >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let mut pfd = libc::pollfd {
            fd: read_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = remaining.as_millis().min(50) as i32;
        let pret = unsafe { libc::poll(&mut pfd, 1, ms) };
        if pret <= 0 {
            continue;
        }
        let n = unsafe { libc::read(read_fd, tmp.as_mut_ptr() as *mut _, tmp.len()) };
        if n <= 0 {
            continue;
        }
        buf.extend_from_slice(&tmp[..n as usize]);
        client_trace("KEY", &tmp[..n as usize]);
        // Extract every complete reply; map each to its query by OSC code.
        while let Some(start) = buf.windows(2).position(|w| w == b"\x1b]") {
            let Some(end) = osc_reply_end(&buf[start..]).map(|e| start + e) else {
                break;
            };
            extra_input.extend_from_slice(&buf[..start]);
            let reply = buf[start..end].to_vec();
            if let Some((code, _)) = crate::term::parse_osc_color_reply(&reply)
                && let Some(slot) = codes
                    .iter()
                    .zip(replies.iter_mut())
                    .find(|(c, r)| **c == code && r.is_none())
                    .map(|(_, r)| r)
            {
                *slot = Some(reply);
            }
            buf.drain(..end);
        }
        if buf.len() > 4096 {
            break;
        }
    }
    // Whatever remains — stray input raced in, or an incomplete reply
    // tail — is real bytes the caller must not lose.
    extra_input.extend_from_slice(&buf);
    if fl >= 0 {
        unsafe {
            libc::fcntl(read_fd, libc::F_SETFL, fl);
        }
    }
    replies
}

/// End index (exclusive) of a complete OSC reply in `buf`, or None if incomplete.
fn osc_reply_end(buf: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 1 < buf.len() {
        if buf[i] == 0x1b && buf[i + 1] == b']' {
            let mut j = i + 2;
            while j < buf.len() {
                if buf[j] == 0x07 {
                    return Some(j + 1);
                }
                if buf[j] == 0x1b && j + 1 < buf.len() && buf[j + 1] == b'\\' {
                    return Some(j + 2);
                }
                j += 1;
            }
            return None;
        }
        i += 1;
    }
    None
}

// --- Byte-level client trace (LRMUX_TRACE) ---
//
// `client-<pid>.trace` records, with millisecond timestamps relative to
// the client's first traced event:
//   KEY — raw bytes read from stdin (before filtering)
//   IN  — bytes that survived the input filter / mouse split (pane-bound)
//   OUT — bytes written to the outer terminal (renderer, status bar, …)
//   EVT — non-byte events (snapshot applied, resize, refresh)

/// Shared client trace file, opened lazily once per process.
fn client_trace_file() -> Option<&'static Mutex<std::fs::File>> {
    static F: std::sync::OnceLock<Option<Mutex<std::fs::File>>> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        crate::log::open_trace(&format!("client-{}.trace", std::process::id())).map(Mutex::new)
    })
    .as_ref()
}

/// Append a timestamped line to the client trace (no-op when disabled).
fn client_trace(tag: &str, data: &[u8]) {
    if let Some(f) = client_trace_file()
        && let Ok(mut g) = f.lock()
    {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let ms = START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_secs_f64()
            * 1000.0;
        let _ = writeln!(
            g,
            "[+{ms:>11.3}ms] {tag} len={:5} | {}",
            data.len(),
            crate::log::vis_bytes(data)
        );
    }
}

/// Same as `client_trace` for text events (resize, snapshot, …).
fn client_trace_msg(tag: &str, msg: &str) {
    client_trace(tag, msg.as_bytes());
}

/// stdout that tees every write into the client trace file.
/// `write_fmt` (the `write!` macro path) lands as one traced line per
/// call via the `write_all` override.
pub(crate) struct TraceStdout {
    inner: io::Stdout,
}

pub(crate) fn client_stdout() -> TraceStdout {
    TraceStdout {
        inner: io::stdout(),
    }
}

impl Write for TraceStdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        client_trace("OUT", buf);
        self.inner.write(buf)
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        client_trace("OUT", buf);
        self.inner.write_all(buf)
    }

    // `write!` would otherwise land as one line per format piece —
    // materialize the arguments so a trace line holds a whole sequence.
    fn write_fmt(&mut self, args: std::fmt::Arguments<'_>) -> io::Result<()> {
        if client_trace_file().is_some() {
            client_trace("OUT", args.to_string().as_bytes());
        }
        self.inner.write_fmt(args)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix_out(input: &[u8], kitty: u16) -> (Vec<u8>, PrefixState) {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut stream = crate::ipc::ConnStream::Unix(a);
        let mut state = PrefixState::Normal;
        let (pass, ..) = process_prefix(input, &mut state, &mut stream, 2, 1, None, kitty).unwrap();
        (pass, state)
    }

    #[test]
    fn kitty_ctrl_dot_and_bracket_pass_through() {
        let kitty = crate::keys::kitty::DISAMBIGUATE;
        let (pass, state) = prefix_out(b"\x1b[46;5u\x1b[93;5u", kitty);
        assert_eq!(pass, b"\x1b[46;5u\x1b[93;5u");
        assert!(matches!(state, PrefixState::Normal));
    }

    #[test]
    fn kitty_ctrl_a_is_still_the_prefix() {
        let kitty = crate::keys::kitty::DISAMBIGUATE;
        let (pass, state) = prefix_out(b"\x1b[97;5uc", kitty);
        // 'c' is consumed as "new window", not forwarded.
        assert!(pass.is_empty(), "{pass:?}");
        assert!(matches!(state, PrefixState::Normal));
        // Split across reads.
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut stream = crate::ipc::ConnStream::Unix(a);
        let mut state = PrefixState::Normal;
        let (pass, ..) =
            process_prefix(b"\x1b[97", &mut state, &mut stream, 1, 1, None, kitty).unwrap();
        assert!(pass.is_empty());
        assert!(matches!(state, PrefixState::Seq { command: false, .. }));
        let (pass, ..) =
            process_prefix(b";5uhello", &mut state, &mut stream, 1, 1, None, kitty).unwrap();
        // 'h' is the prefix command (unknown, discarded); the CSI is not forwarded.
        assert_eq!(pass, b"ello");
    }

    #[test]
    fn legacy_prefix_unchanged_when_kitty_off() {
        let (pass, state) = prefix_out(b"\x01chello", 0);
        assert_eq!(pass, b"hello");
        assert!(matches!(state, PrefixState::Normal));
        // CSI u still passes through for panes that didn't ask for it,
        // in case the outer terminal sends one anyway.
        let (pass, _) = prefix_out(b"\x1b[46;5u", 0);
        assert_eq!(pass, b"\x1b[46;5u");
    }

    #[test]
    fn status_bar_shows_server_next_to_session() {
        let (text, _) = format_status_bar(
            "lrmux",
            &["zsh".into()],
            0,
            "abc",
            false,
            "infra-284-letsencrypt",
            &[],
            &[],
        );
        let visible = strip_ansi(&text);
        assert!(visible.contains("infra-284-letsencrypt:lrmux"), "{visible}");
    }

    #[test]
    fn status_bar_omits_empty_server() {
        let (text, _) = format_status_bar("lrmux", &["zsh".into()], 0, "abc", false, "", &[], &[]);
        let visible = strip_ansi(&text);
        assert!(!visible.contains('@'), "{visible}");
        assert!(visible.contains("lrmux"), "{visible}");
    }

    #[test]
    fn status_bar_marks_inactive_window_activity() {
        let (text, _) = format_status_bar(
            "lrmux",
            &["zsh".into(), "vim".into()],
            0,
            "abc",
            false,
            "srv",
            &[false, true],
            &[],
        );
        let visible = strip_ansi(&text);
        assert!(visible.contains("●1:vim"), "{visible}");
        assert!(!visible.contains("●0:"), "{visible}");
    }

    #[test]
    fn status_bar_marks_windows_with_mouse_tracking() {
        let (text, _) = format_status_bar(
            "lrmux",
            &["zsh".into(), "vim".into()],
            0,
            "abc",
            false,
            "srv",
            &[],
            &[false, true],
        );
        let visible = strip_ansi(&text);
        assert!(visible.contains("1:vim[M]"), "{visible}");
        assert!(!visible.contains("0:zsh[M]"), "{visible}");
    }

    fn ctl(mode: crate::config::MouseMode) -> MouseCtl {
        MouseCtl {
            mode,
            ovr: MouseOverride::Auto,
            latched: false,
        }
    }

    #[test]
    fn mouse_mask_only_required_follows_the_pane() {
        use crate::config::MouseMode;
        let mut c = ctl(MouseMode::OnlyRequired);
        let mut grid = Grid::new(10, 40, 10);
        assert_eq!(desired_mouse_mask(&mut c, &grid, false), 0);
        grid.mouse_tracking = 0b111;
        assert_eq!(desired_mouse_mask(&mut c, &grid, false), 0b111);
        // Copy mode widens the mask to button events.
        grid.mouse_tracking = 0;
        assert_eq!(desired_mouse_mask(&mut c, &grid, true), 0b010);
    }

    #[test]
    fn mouse_mask_always_on_and_off() {
        use crate::config::MouseMode;
        let grid = Grid::new(10, 40, 10);
        let mut c = ctl(MouseMode::AlwaysOn);
        assert_eq!(desired_mouse_mask(&mut c, &grid, false), 0b010);
        let mut c = ctl(MouseMode::Off);
        assert_eq!(desired_mouse_mask(&mut c, &grid, true), 0);
    }

    #[test]
    fn mouse_mask_auto_enable_latches_after_pane_request() {
        use crate::config::MouseMode;
        let mut c = ctl(MouseMode::AutoEnable);
        let mut grid = Grid::new(10, 40, 10);
        // Off until some pane asks for tracking.
        assert_eq!(desired_mouse_mask(&mut c, &grid, false), 0);
        grid.mouse_tracking = 0b011;
        assert_eq!(desired_mouse_mask(&mut c, &grid, false), 0b011);
        assert!(c.latched);
        // Sticky: stays on (button level) after the pane drops tracking.
        grid.mouse_tracking = 0;
        assert_eq!(desired_mouse_mask(&mut c, &grid, false), 0b010);
    }

    #[test]
    fn mouse_mask_override_wins_both_ways() {
        use crate::config::MouseMode;
        let grid = Grid::new(10, 40, 10);
        let mut c = ctl(MouseMode::Off);
        c.ovr = MouseOverride::ForceOn;
        assert_eq!(desired_mouse_mask(&mut c, &grid, false), 0b010);
        let mut c = ctl(MouseMode::AlwaysOn);
        c.ovr = MouseOverride::ForceOff;
        assert_eq!(desired_mouse_mask(&mut c, &grid, true), 0);
    }

    #[test]
    fn outer_title_format_and_activity_dot() {
        assert_eq!(
            outer_title(
                "srv",
                "work",
                &["zsh".into(), "vim".into()],
                1,
                &[false, false]
            ),
            "lrmux - srv:work:vim"
        );
        // Unseen output on another window prefixes the bullet.
        assert_eq!(
            outer_title(
                "srv",
                "work",
                &["zsh".into(), "vim".into()],
                0,
                &[false, true]
            ),
            "● lrmux - srv:work:zsh"
        );
        // Older servers send no activity flags — plain title.
        assert_eq!(
            outer_title("srv", "work", &["zsh".into()], 0, &[]),
            "lrmux - srv:work:zsh"
        );
        // Control characters in names can't smuggle escapes into the OSC.
        assert_eq!(
            outer_title("s\x1b]8;;x", "we\x07ird", &["z\x1bsh".into()], 0, &[]),
            "lrmux - s]8;;x:weird:zsh"
        );
    }

    #[test]
    fn truncate_ansi_keeps_escapes_and_caps_visible_width() {
        let s = "\x1b[0;44;97mhello\x1b[0;1;44;93mWORLD\x1b[0m";
        let t = truncate_ansi(s, 7);
        assert_eq!(strip_ansi(&t).chars().count(), 7);
        assert!(t.contains("\x1b[0;44;97m"));
        assert_eq!(strip_ansi(&t), "helloWO");
        // Already short: unchanged visible content.
        assert_eq!(strip_ansi(&truncate_ansi(s, 100)), "helloWORLD");
        // Zero width keeps leading escapes until the first visible char is skipped.
        assert!(strip_ansi(&truncate_ansi(s, 0)).is_empty());
    }

    #[test]
    fn status_bar_text_fits_narrow_term_after_truncate() {
        let (text, _) = format_status_bar(
            "very-long-session-name",
            &[
                "zsh".into(),
                "vim".into(),
                "htop".into(),
                "logs".into(),
                "build".into(),
            ],
            2,
            "abcdef123456",
            true,
            "infra-284-letsencrypt",
            &[true, false, true, false, true],
            &[false, true, false, true, false],
        );
        let visible = strip_ansi(&text);
        assert!(
            visible.chars().count() > 40,
            "fixture should overflow a phone-width term: {visible}"
        );
        for width in [20usize, 40, 60, 80] {
            let clipped = truncate_ansi(&text, width);
            assert_eq!(
                strip_ansi(&clipped).chars().count(),
                width.min(visible.chars().count()),
                "width={width}"
            );
        }
    }

    #[test]
    fn status_bar_window_spans_cover_each_entry() {
        let (text, spans) = format_status_bar(
            "sess",
            &["zsh".into(), "vim".into()],
            1,
            "abc123",
            false,
            "srv",
            &[true, false],
            &[],
        );
        let visible = strip_ansi(&text);
        assert_eq!(spans.len(), 2);
        // Each span must start exactly on its "i:name" text. The activity
        // bullet is part of the entry's span. find() gives byte offsets —
        // convert to 1-based char columns (● is 3 bytes, 1 column).
        let col_of =
            |needle: &str| visible[..visible.find(needle).unwrap()].chars().count() as u16 + 1;
        let w0 = col_of("●0:zsh");
        let w1 = col_of("1:vim*");
        assert_eq!(spans[0], (w0, w0 + "●0:zsh".chars().count() as u16, 0));
        assert_eq!(spans[1], (w1, w1 + "1:vim*".chars().count() as u16, 1));
        assert_eq!(spans[1].0, spans[0].1 + 3); // joined with " | "
        assert!(visible.contains("●0:zsh | 1:vim*"), "{visible}");
    }

    fn socketpair() -> (i32, i32) {
        let mut fds = [0i32; 2];
        assert_eq!(
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) },
            0
        );
        (fds[0], fds[1])
    }

    /// Terminal-side helper: read the probe query, then write `response`.
    fn fake_terminal(fd: i32, response: &'static [u8]) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let mut q = [0u8; 128];
            unsafe {
                libc::read(fd, q.as_mut_ptr() as *mut _, q.len());
                libc::write(fd, response.as_ptr() as *const _, response.len());
            }
        })
    }

    #[test]
    fn osc_probe_collects_both_replies_in_one_roundtrip() {
        let (a, b) = socketpair();
        let term = fake_terminal(
            b,
            b"\x1b]10;rgb:aaaa/bbbb/cccc\x07\x1b]11;rgb:1111/2222/3333\x07",
        );
        let mut extra = Vec::new();
        let res = query_osc_colors_on_fds(a, a, &[10, 11], true, &mut extra);
        unsafe {
            libc::close(a);
        }
        term.join().unwrap();
        assert_eq!(
            res[0].as_deref(),
            Some(b"\x1b]10;rgb:aaaa/bbbb/cccc\x07".as_slice())
        );
        assert_eq!(
            res[1].as_deref(),
            Some(b"\x1b]11;rgb:1111/2222/3333\x07".as_slice())
        );
        assert!(extra.is_empty());
    }

    #[test]
    fn osc_probe_returns_stray_keystrokes_as_input() {
        let (a, b) = socketpair();
        // 'x' arrives before the reply, 'y' after — both are user input.
        let term = fake_terminal(b, b"x\x1b]10;rgb:aaaa/bbbb/cccc\x07y");
        let mut extra = Vec::new();
        let res = query_osc_colors_on_fds(a, a, &[10], true, &mut extra);
        unsafe {
            libc::close(a);
        }
        term.join().unwrap();
        assert!(res[0].is_some());
        assert_eq!(extra, b"xy");
    }

    #[test]
    fn osc_probe_times_out_fast_on_silent_terminal() {
        let (a, b) = socketpair();
        let term = fake_terminal(b, b"hi"); // input, but no reply
        let mut extra = Vec::new();
        let t = std::time::Instant::now();
        let res = query_osc_colors_on_fds(a, a, &[10, 11], true, &mut extra);
        unsafe {
            libc::close(a);
        }
        term.join().unwrap();
        assert!(res.iter().all(Option::is_none));
        assert_eq!(extra, b"hi");
        // Must stay well under the old 2s-per-attempt behavior.
        assert!(t.elapsed() < std::time::Duration::from_millis(900));
    }

    #[test]
    fn osc_probe_reports_partial_replies() {
        let (a, b) = socketpair();
        let term = fake_terminal(b, b"\x1b]11;rgb:1111/2222/3333\x07");
        let mut extra = Vec::new();
        let res = query_osc_colors_on_fds(a, a, &[10, 11], true, &mut extra);
        unsafe {
            libc::close(a);
        }
        term.join().unwrap();
        assert!(res[0].is_none());
        assert!(res[1].is_some());
    }
}
