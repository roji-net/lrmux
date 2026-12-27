// Server event loop: poll over listener, all window PTY fds, and all client sockets.
//
// Supports multiple sessions, multiple windows per session, multiple concurrent clients.
// Each client has its own active session and active window within that session.
// Grid updates are sent only to clients viewing the relevant window.
// Status bar + IME margin are reserved at the bottom of the client terminal
// (see term::reserved_bottom); pane grids use only the remaining content rows.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;

use crate::ipc;
use crate::proto::{self, ClientMsg, ServerMsg, SessionAttachment, SessionInfo};
use crate::pty;
use crate::server::pane::Pane;
use crate::server::session::{Session, unix_now};
use crate::server::state;
use crate::server::window::Window;

/// A connected client.
struct ClientConn {
    stream: crate::ipc::ConnStream,
    fd: i32,
    buf: Vec<u8>,
    /// Which session this client is attached to.
    session_idx: usize,
    /// This client's active window index within its session (per-client, not shared).
    active_window: usize,
    /// Whether this is an interactive (attached) client or a short-lived CLI client.
    attach: bool,
    /// Whether this is a control mode client (tmux -CC).
    /// Control clients receive text notifications instead of grid updates.
    is_control: bool,
    /// Client-reported hostname (from Identify env / IdentifyControl).
    /// Used with peer_addr to label attachments in session lists.
    hostname: String,
    /// Buffered outbound data. Client sockets are non-blocking: when a
    /// client stops reading, sends accumulate here and are flushed on
    /// POLLOUT. If the buffer exceeds CLIENT_OUTBUF_CAP the client is
    /// disconnected — a stalled client must never freeze the event loop.
    outbuf: Vec<u8>,
    /// Command sequence counter for control-mode %begin/%end blocks.
    /// tmux numbers each command response; iTerm2 expects real values.
    control_seq: u64,
    /// Disconnect this client once its outbuf has fully drained.
    /// Used by control-mode `detach-client`: tmux exits the client after
    /// sending the response, so the lrmux -CC process can terminate and
    /// iTerm2 sees the detach.
    close_when_idle: bool,
    /// Backpressure: when output arrives faster than this client drains,
    /// incremental grid/scrollback updates are skipped once outbuf passes
    /// CLIENT_SUPPRESS_HIGH. The server grid is authoritative, so instead
    /// of disconnecting we freeze the client and send a fresh snapshot +
    /// paced scrollback replay once outbuf drains below CLIENT_SUPPRESS_LOW.
    /// Control clients stay suppressed until they send a command *after*
    /// draining — auto-resume re-floods iTerm2.
    suppressed: bool,
    /// Outer TTY default colors (OSC 10/11), probed by the client on attach.
    palette: super::capture::TerminalPalette,
    /// Outer TTY cell/window pixels (CSI 14t/16t), probed on attach.
    pixel_geo: Option<super::pane::PixelGeometry>,
    /// True when connected over TCP (plain or TLS). Unix clients skip
    /// auth_token checks (filesystem permissions are the gate).
    is_tcp: bool,
    /// Relay mode: after a RelayAck{ok} this connection is a raw byte
    /// pipe to `relay_peer` — framed messages stop being parsed.
    relay_peer: Option<std::net::TcpStream>,
    /// Client→peer bytes pending a peer POLLOUT.
    relay_in: Vec<u8>,
    /// Negotiated client↔server protocol version (set at Identify).
    /// Gate version-dependent behavior with `conn.proto >= N`.
    proto: u16,
    /// Application keepalive (None when disabled or proto too old).
    keepalive: Option<crate::keepalive::Keepalive>,
    /// Image id → content fingerprint of the last GraphicsTransmit we
    /// successfully queued for this client. Snapshot retransmit skips
    /// blobs the client already has (TB frames are ~10–20 MiB; resending
    /// on every window switch caused multi-second black screens).
    graphics_sent: std::collections::HashMap<u32, u64>,
    /// Set when a GraphicsTransmit was DroppedBusy/Cap — retry on POLLOUT
    /// once the outbuf drains. Without this, icat #4+ stayed blank until
    /// Ctrl-L (same-tick retransmit always saw a still-full outbuf).
    graphics_retry: bool,
    /// Pull/credit (proto ≥ [`proto::PROTO_GRAPHICS_PULL`]): max concurrent
    /// GraphicsTransmit before the client must `GraphicsWant`.
    gfx_credit_max: u8,
    /// Transmits sent and not yet acknowledged with Want.
    gfx_in_flight: u8,
    /// Latest Ready advertised: (pane_id, image_id, fingerprint).
    gfx_pending: Option<(u32, u32, u64)>,
    /// Last successful `-CC` OSC 1337 paint (rate-limits TB re-encodes).
    cc_gfx_last_emit: Option<std::time::Instant>,
    /// Last Kitty keyboard flags sent to this client (`KeyboardFlags`).
    /// `u16::MAX` so the first sync always emits, including flags=0 after
    /// a pane that had disambiguate on.
    kitty_sent: u16,
}

/// Pull-mode graphics credit. Stay at 1: Want fires after the client TTY
/// emit (Kitty `t=f` is nearly free), while a prior huge frame may still sit
/// in the kernel socket buffer with `outbuf` looking empty — credit=2 queued
/// a second 15 MiB Transmit and then spent every tick in `pull-busy`.
const GFX_CREDIT: u8 = 1;
/// Outbuf level that blocks another *huge* graphics enqueue (same as
/// [`client_send_droppable`] busy gate).
const GFX_OUTBUF_BUSY: usize = 64 * 1024;
/// Frames at/above this size require an idle outbuf before enqueue.
const GFX_HUGE: usize = 2 * 1024 * 1024;
/// Cap `-CC` OSC 1337 re-paints for huge/raw frames. TB can push ~10–20
/// distinct fingerprints/sec; each OSC tear-down flashes black in iTerm.
const CC_RAW_MIN_EMIT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(200);

/// Maximum bytes buffered for a slow client before disconnecting it.
/// Per-client outbound buffer cap. Terminal-browser frames are often a full
/// window of RGBA (~10–20 MiB); 8 MiB made a single GraphicsTransmit kill the
/// client and trip a reconnect death spiral.
const CLIENT_OUTBUF_CAP: usize = 64 * 1024 * 1024;
/// Outbuf level at which incremental updates to a normal client are
/// suspended (well below the hard cap — the client freezes instead of
/// being disconnected).
const CLIENT_SUPPRESS_HIGH: usize = 2 * 1024 * 1024;
/// Outbuf level at which a suppressed client is resynced with a snapshot.
const CLIENT_SUPPRESS_LOW: usize = 256 * 1024;

impl ClientConn {
    fn new(stream: crate::ipc::ConnStream, attach: bool) -> Self {
        let fd = stream.as_raw_fd();
        let is_tcp = stream.is_tcp();
        Self {
            stream,
            fd,
            buf: Vec::new(),
            session_idx: 0,
            active_window: 0,
            attach,
            is_control: false,
            hostname: String::new(),
            outbuf: Vec::new(),
            control_seq: 0,
            close_when_idle: false,
            suppressed: false,
            palette: super::capture::TerminalPalette::default(),
            pixel_geo: None,
            is_tcp,
            relay_peer: None,
            relay_in: Vec::new(),
            proto: crate::proto::PROTO_LEGACY,
            keepalive: None,
            graphics_sent: std::collections::HashMap::new(),
            graphics_retry: false,
            gfx_credit_max: GFX_CREDIT,
            gfx_in_flight: 0,
            gfx_pending: None,
            cc_gfx_last_emit: None,
            // MAX so the first snapshot always publishes the real flags,
            // including 0 (legacy). A later change to 0 must still be sent.
            kitty_sent: u16::MAX,
        }
    }

    fn gfx_pull(&self) -> bool {
        self.proto >= proto::PROTO_GRAPHICS_PULL
    }

    fn gfx_has_credit(&self) -> bool {
        self.gfx_in_flight < self.gfx_credit_max
    }

    /// True when the socket can accept another graphics frame of `msg_len`.
    fn gfx_socket_ready_for(&self, msg_len: usize) -> bool {
        if msg_len >= GFX_HUGE {
            self.outbuf.len() <= GFX_OUTBUF_BUSY
        } else {
            true
        }
    }

    /// Origin label for session lists: hostname, else peer IP, else `local`.
    fn origin_label(&self) -> String {
        let host = self.hostname.trim();
        if !host.is_empty() {
            return host.split('.').next().unwrap_or(host).to_string();
        }
        if let Some(addr) = self.stream.peer_addr() {
            return addr.ip().to_string();
        }
        "local".to_string()
    }

    /// Arm or clear application keepalive from config + negotiated proto.
    fn arm_keepalive(&mut self) {
        let net = crate::server::network();
        self.keepalive = crate::keepalive::Keepalive::maybe(
            net.keepalive_secs,
            net.keepalive_timeout_secs,
            self.proto,
        );
    }
}

/// Cap on client→peer relay bytes buffered for a slow upstream.
const RELAY_IN_CAP: usize = 1024 * 1024;

/// The relay peer is gone (EOF or error). Half-close the pipe: drop the
/// peer, discard undelivered client→peer bytes, and let outbuf drain to
/// the client before disconnecting it. The peer may have finished a
/// request/response exchange — e.g. ListSessions — and closed cleanly,
/// so the buffered response must still reach the client.
fn relay_teardown(client: &mut ClientConn) {
    client.relay_peer = None;
    client.relay_in.clear();
    client.close_when_idle = true;
}

/// Copy as much pending client→peer relay data as the peer accepts.
/// Returns false when the peer socket broke (drop the client).
fn flush_relay_in(client: &mut ClientConn) -> bool {
    let Some(peer) = client.relay_peer.as_mut() else {
        return true;
    };
    while !client.relay_in.is_empty() {
        match peer.write(&client.relay_in) {
            Ok(0) => return false,
            Ok(n) => {
                client.relay_in.drain(..n);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
            Err(_) => return false,
        }
    }
    true
}

/// Read peer bytes into the client's outbound buffer (relayed back).
/// Returns false when the client is too far behind (outbuf cap).
fn pump_relay_peer(client: &mut ClientConn) -> bool {
    let Some(peer) = client.relay_peer.as_mut() else {
        return true;
    };
    let mut buf = [0u8; 64 * 1024];
    loop {
        match peer.read(&mut buf) {
            Ok(0) => {
                relay_teardown(client);
                return true;
            }
            Ok(n) => {
                if client.outbuf.len().saturating_add(n) > CLIENT_OUTBUF_CAP {
                    return false;
                }
                client.outbuf.extend_from_slice(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
            Err(_) => {
                relay_teardown(client);
                return true;
            }
        }
    }
}

/// Terminal-identity vars an attached client may refresh in the
/// server's environment. Server-side allowlist: clients only send
/// these anyway, but a hand-rolled TCP client must not be able to
/// rewrite arbitrary server env (PATH, HOME, …) for future panes.
const CLIENT_ENV_KEYS: &[&str] = &[
    "COLORTERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "LC_TERMINAL",
    "TERMINAL_EMULATOR",
    "WEZTERM_EXECUTABLE",
    "KITTY_WINDOW_ID",
];

fn apply_client_env(env: &[(String, String)]) {
    for (k, v) in env {
        if CLIENT_ENV_KEYS.contains(&k.as_str()) {
            // Safety: the event loop is single-threaded.
            unsafe { std::env::set_var(k, v) };
        }
    }
}

/// TCP clients must present a matching auth_token when the server has one.
fn check_tcp_auth(client: &ClientConn, token: &str) -> bool {
    tcp_auth_ok(client.is_tcp, token)
}

/// Queue bytes for a client and flush what can be written without blocking.
/// Returns false if the client should be disconnected (write error, or the
/// buffer would grow past CLIENT_OUTBUF_CAP because the client stopped reading).
fn client_send(client: &mut ClientConn, bytes: &[u8]) -> bool {
    // Refuse before extending — otherwise a single oversized enqueue (e.g.
    // scrollback replay after a burst) trips the cap and kills the client.
    if client.outbuf.len().saturating_add(bytes.len()) > CLIENT_OUTBUF_CAP {
        crate::log::warn(&format!(
            "client fd {} outbuf exceeded {CLIENT_OUTBUF_CAP} bytes, disconnecting",
            client.fd
        ));
        return false;
    }
    client.outbuf.extend_from_slice(bytes);
    flush_client_outbuf(client)
}

/// Result of trying to queue a droppable (graphics) frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DroppableSend {
    /// Bytes were queued (and a non-blocking flush was attempted).
    Sent { flush_ms: u64 },
    /// Frame skipped because the client is still draining prior data —
    /// caller must NOT mark the image as delivered.
    DroppedBusy,
    /// Frame skipped because it would exceed the hard outbuf cap.
    DroppedCap,
    /// Write error — disconnect the client.
    Dead,
}

/// Like [`client_send`], but if the message does not fit, **drop it** and keep
/// the client. Used for Kitty graphics — losing a frame is better than
/// disconnecting into a reconnect storm (terminal-browser).
fn client_send_droppable(client: &mut ClientConn, bytes: &[u8]) -> DroppableSend {
    // Realtime path for *huge* frames (TB ~10–20 MiB): if anything is still
    // draining, skip — queuing another blob adds multi-second input latency.
    // Modest frames (kitten icat PNG ~0.5 MiB) must still queue: a 64 KiB
    // "busy" gate after the first transmit made icat #4+ permanently blank
    // (DroppedBusy, same-tick retransmit also busy, no POLLOUT retry).
    if bytes.len() >= GFX_HUGE && client.outbuf.len() > GFX_OUTBUF_BUSY {
        let alive = flush_client_outbuf(client);
        if !alive {
            return DroppableSend::Dead;
        }
        if client.outbuf.len() > GFX_OUTBUF_BUSY {
            return DroppableSend::DroppedBusy;
        }
    } else if client.outbuf.len() > GFX_OUTBUF_BUSY {
        // Best-effort drain before queuing a modest frame.
        let alive = flush_client_outbuf(client);
        if !alive {
            return DroppableSend::Dead;
        }
    }
    if client.outbuf.len().saturating_add(bytes.len()) > CLIENT_OUTBUF_CAP {
        crate::log::warn(&format!(
            "client fd {} outbuf full — dropping {} byte graphics/frame message",
            client.fd,
            bytes.len()
        ));
        // Still try to drain whatever is queued so we catch up.
        let alive = flush_client_outbuf(client);
        return if alive {
            DroppableSend::DroppedCap
        } else {
            DroppableSend::Dead
        };
    }
    client.outbuf.extend_from_slice(bytes);
    let t0 = std::time::Instant::now();
    if !flush_client_outbuf(client) {
        return DroppableSend::Dead;
    }
    DroppableSend::Sent {
        flush_ms: t0.elapsed().as_millis() as u64,
    }
}

/// Write as much buffered data to the client socket as possible without
/// blocking. Returns false on write error (client should be disconnected).
/// Leftover data stays in outbuf and is retried when POLLOUT fires.
///
/// TLS and WebSocket must go through `ConnStream`. A raw `send` on those
/// fds writes plaintext (or unframed bytes) and the peer's handshake blows up
/// on the next grid update.
fn flush_client_outbuf(client: &mut ClientConn) -> bool {
    if client.stream.is_framed() {
        while !client.outbuf.is_empty() {
            match client.stream.write(&client.outbuf) {
                Ok(0) => return false,
                Ok(n) => {
                    client.outbuf.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                Err(_) => return false,
            }
        }
        return match client.stream.flush() {
            Ok(()) => true,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::Interrupted =>
            {
                true
            }
            Err(_) => false,
        };
    }
    while !client.outbuf.is_empty() {
        let n = unsafe {
            libc::send(
                client.fd,
                client.outbuf.as_ptr() as *const _,
                client.outbuf.len(),
                0,
            )
        };
        if n > 0 {
            client.outbuf.drain(..n as usize);
        } else if n == 0 {
            return false;
        } else {
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => return true,
                _ => return false,
            }
        }
    }
    true
}

/// Append bytes currently available on the client socket to `client.buf`.
///
/// `Ok(true)` means at least one byte was appended. `Ok(false)` is EOF.
/// `WouldBlock` means nothing was ready.
fn read_into_client_buf(client: &mut ClientConn) -> io::Result<bool> {
    let mut buf = [0u8; 8192];
    let framed = client.stream.is_framed();
    let mut got = false;
    loop {
        if framed {
            match client.stream.read(&mut buf) {
                Ok(0) => return Ok(got),
                Ok(n) => {
                    got = true;
                    client.buf.extend_from_slice(&buf[..n]);
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    return if got { Ok(true) } else { Err(e) };
                }
                Err(e) => return Err(e),
            }
        }
        let n = unsafe { libc::read(client.fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        if n > 0 {
            client.buf.extend_from_slice(&buf[..n as usize]);
            return Ok(true);
        }
        if n == 0 {
            return Ok(false);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

/// Run the server event loop.
///
/// Phase 4: multiple sessions, multiple windows, multiple clients, prefix-key commands.
/// Each client has its own active session and active window. The server persists until
/// all sessions are closed.
pub fn run(
    listeners: Vec<crate::ipc::ConnListener>,
    socket_path: &std::path::Path,
    headless: bool,
    manager: bool,
    discovery_sock: Option<std::net::UdpSocket>,
) -> io::Result<()> {
    // Capture once at startup. Probes (ListSessions) and failed first
    // handshakes must not consume / lose `new-server -- cmd` options.
    let boot = take_bootstrap();
    // Seed PTY pixel dims before any pane spawn (kitten icat / TIOCGWINSZ).
    if let Some(geo) = boot.pixels {
        super::pane::set_server_pixel_geo(geo);
        crate::log::info(&format!(
            "bootstrap pixel geo cell={}x{}",
            geo.cell_w, geo.cell_h
        ));
    }

    let (mut grid_rows, mut grid_cols, mut sessions, mut clients) = if manager {
        // Manager role: pure directory/broker, no sessions, no waiting
        // for a first client. Stays up until killed.
        crate::log::info("server started in manager mode (no sessions)");
        (24u16, 80u16, Vec::new(), Vec::new())
    } else if headless {
        // Headless mode: create a default session (24x80) without waiting
        // for the first client. Used by `lrmux new-server --headless`
        // (`start-server` is the same) for testing and remote management.
        let session_name = boot.session_name.clone().unwrap_or_else(|| {
            std::env::current_dir()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "session".to_string())
        });
        let session = make_bootstrap_session(session_name, 24, 80, &boot);
        crate::log::info("server started in headless mode (24x80)");
        (24u16, 80u16, vec![session], vec![])
    } else {
        // Normal mode: wait for the first client to determine terminal size.
        // Retry on bad connections (e.g. ListSessions queries from the selector,
        // or connections that send unexpected data).
        loop {
            // Accept from any listener (Unix or TCP).
            let stream = accept_from_any(&listeners)?;
            match handshake_first_client(stream, &boot) {
                Ok(result) => break result,
                Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {
                    crate::log::info("KillServer during initial handshake, shutting down");
                    ipc::cleanup(socket_path);
                    return Ok(());
                }
                Err(e) => {
                    eprintln!(
                        "lrmux server: initial handshake failed ({e}), waiting for next client..."
                    );
                    continue;
                }
            }
        }
    };

    // Set all listeners to non-blocking so we can poll them alongside clients.
    for l in &listeners {
        l.set_nonblocking(true)?;
    }
    let listener_fds: Vec<i32> = listeners.iter().map(|l| l.as_raw_fd()).collect();

    // Our own TCP listen addresses — RelayOpen targets pointing back at
    // us are refused: the synchronous accept handshake cannot make
    // progress on a connection the event loop itself must forward.
    // Wildcard listeners additionally match loopback targets on the
    // same port (127.0.0.1:P is us when we listen on 0.0.0.0:P).
    let mut self_tcp_addrs = std::collections::HashSet::new();
    let mut self_tcp_ports_wildcard = std::collections::HashSet::new();
    for l in &listeners {
        let t = match l {
            crate::ipc::stream::ConnListener::Tcp(t) | crate::ipc::stream::ConnListener::Ws(t) => t,
            crate::ipc::stream::ConnListener::Unix(_) => continue,
        };
        if let Ok(sa) = t.local_addr() {
            if sa.ip().is_unspecified() {
                self_tcp_ports_wildcard.insert(sa.port());
            } else {
                self_tcp_addrs.insert(sa);
            }
        }
    }
    let self_relay_target = |sa: &std::net::SocketAddr| {
        self_tcp_addrs.contains(sa)
            || (sa.ip().is_loopback() && self_tcp_ports_wildcard.contains(&sa.port()))
    };

    // Client sockets are non-blocking in the main loop: a slow or hung
    // client must never stall the event loop. Outbound data goes through
    // each client's outbuf and is flushed on POLLOUT.
    for c in &mut clients {
        let _ = c.stream.set_nonblocking(true);
    }

    // Periodic state save counter (save every ~1000 iterations ≈ 10s).
    let mut iter_count: u32 = 0;

    // Set by control-mode `kill-server` — break out of the loop and run
    // the normal graceful shutdown (SIGHUP children, save state, cleanup).
    let mut shutdown = false;

    // TCP listen port for discovery Announce (0 if no TCP).
    let announce_tcp_port: u16 = listeners
        .iter()
        .find_map(|l| match l {
            crate::ipc::ConnListener::Tcp(t) => t.local_addr().ok().map(|a| a.port()),
            _ => None,
        })
        .unwrap_or(0);
    let announce_tls = crate::server::tls_server_config().is_some()
        && !matches!(crate::server::network().tls, crate::config::TlsMode::Off);

    // Active announces (startup + heartbeat + leaving) when the config
    // knob is on and a TCP port exists to point peers at. The deadline
    // bounds poll() so heartbeats fire even on an idle server.
    let announce_on = crate::server::network().announce && announce_tcp_port != 0;
    let mut next_announce = announce_on.then(std::time::Instant::now);

    // Automatic-rename cadence: the poll timeout is capped at this
    // interval so window names track the foreground command even when
    // nothing else wakes the loop.
    let mut last_name_sweep = std::time::Instant::now();

    // Peer directory: held when this node is a manager, a directory, or
    // accepts registrations. Fed by UDP announces and Register messages,
    // and verified over TCP when [peers] poll = true.
    let peers_cfg = &crate::config::global().peers;
    let mut peer_cache = (manager || peers_cfg.directory || peers_cfg.accept_registrations)
        .then(|| crate::peers::PeerCache::load(peers_cfg.ttl_secs));

    // Register ourselves with configured managers (bounded, best-effort).
    // Skip entries that resolve to our own listener — registering with
    // ourselves would just wait out the timeout.
    let own_tcp_addr = listeners.iter().find_map(|l| match l {
        crate::ipc::ConnListener::Tcp(t) => t.local_addr().ok(),
        _ => None,
    });
    if announce_tcp_port != 0 {
        for m in &peers_cfg.managers {
            if std::net::ToSocketAddrs::to_socket_addrs(m.as_str())
                .ok()
                .is_some_and(|mut it| {
                    it.any(|a| {
                        Some(a) == own_tcp_addr
                            || (a.port() == announce_tcp_port
                                && (a.ip().is_loopback()
                                    || own_tcp_addr
                                        .map(|o| o.ip().is_unspecified() || o.ip() == a.ip())
                                        .unwrap_or(false)))
                    })
                })
            {
                crate::log::info(&format!("skipping self manager entry {m}"));
                continue;
            }
            match crate::peers::register(m, announce_tcp_port, announce_tls) {
                Ok(()) => crate::log::info(&format!("registered with manager {m}")),
                Err(e) => crate::log::warn(&format!("register with manager {m} failed: {e}")),
            }
        }
    }

    loop {
        // Build pollfd array: listeners + discovery + all window PTY fds + all client fds.
        let mut pty_map: Vec<(usize, usize, usize)> = Vec::new();
        let mut fds = Vec::with_capacity(listener_fds.len() + 64 + clients.len() + 1);
        for &lfd in &listener_fds {
            fds.push(libc::pollfd {
                fd: lfd,
                events: libc::POLLIN,
                revents: 0,
            });
        }
        let discovery_idx = if let Some(ref ds) = discovery_sock {
            fds.push(libc::pollfd {
                fd: ds.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            });
            Some(fds.len() - 1)
        } else {
            None
        };
        // Deferred query replies: a child going raw produces no poll event,
        // so while any pane holds one we bound poll() to retry promptly.
        let mut replies_deferred = false;
        for (si, session) in sessions.iter().enumerate() {
            for (wi, w) in session.windows.iter().enumerate() {
                for (pi, p) in w.panes.iter().enumerate() {
                    if p.is_exited() {
                        continue;
                    }
                    replies_deferred |= p.has_deferred_replies();
                    pty_map.push((si, wi, pi));
                    let pending = !p.pending_input.is_empty();
                    fds.push(libc::pollfd {
                        fd: p.pty_fd(),
                        events: libc::POLLIN | if pending { libc::POLLOUT } else { 0 },
                        revents: 0,
                    });
                }
            }
        }
        let num_pty_fds = pty_map.len();
        let pty_base = listener_fds.len() + if discovery_idx.is_some() { 1 } else { 0 };
        for c in &clients {
            fds.push(libc::pollfd {
                fd: c.fd,
                // POLLOUT is needed while outbuf has pending data, and also
                // for suppressed clients — the level-triggered writable
                // event is what triggers their snapshot resync.
                events: libc::POLLIN
                    | if c.outbuf.is_empty() && !c.stream.wants_write() && !c.suppressed {
                        0
                    } else {
                        libc::POLLOUT
                    },
                revents: 0,
            });
        }
        // Relay peers: one extra fd per relayed client. POLLOUT only
        // while client→peer bytes are queued in relay_in.
        let relay_base = fds.len();
        let mut relay_map: Vec<usize> = Vec::new();
        for (ci, c) in clients.iter().enumerate() {
            if let Some(ref peer) = c.relay_peer {
                relay_map.push(ci);
                fds.push(libc::pollfd {
                    fd: peer.as_raw_fd(),
                    events: libc::POLLIN
                        | if c.relay_in.is_empty() {
                            0
                        } else {
                            libc::POLLOUT
                        },
                    revents: 0,
                });
            }
        }

        let mut timeout_ms = match next_announce {
            Some(t) => t
                .saturating_duration_since(std::time::Instant::now())
                .as_millis()
                .clamp(0, i32::MAX as u128) as i32,
            None => -1,
        };
        // Bound idle waits by the rename sweep cadence.
        if timeout_ms < 0 || timeout_ms > NAME_SWEEP_INTERVAL.as_millis() as i32 {
            timeout_ms = NAME_SWEEP_INTERVAL.as_millis() as i32;
        }
        if replies_deferred && !(0..=10).contains(&timeout_ms) {
            timeout_ms = 10;
        }
        // Bound idle waits by the soonest keepalive ping/timeout.
        let now_ka = std::time::Instant::now();
        for c in &clients {
            if let Some(ref ka) = c.keepalive {
                let ms = ka.poll_timeout_ms(now_ka);
                if timeout_ms < 0 || ms < timeout_ms {
                    timeout_ms = ms;
                }
            }
        }
        let ret = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout_ms) };
        if ret < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }

        // Announce heartbeat: broadcast (best-effort) + unicast to
        // configured scan hosts. Errors inside announce() are ignored.
        if let Some(t) = next_announce
            && std::time::Instant::now() >= t
        {
            send_announce(
                discovery_sock.as_ref(),
                announce_tcp_port,
                announce_tls,
                false,
            );
            next_announce = Some(std::time::Instant::now() + ANNOUNCE_INTERVAL);
        }

        let polled_clients = clients.len();

        // Discovery UDP: respond to Discover probes with Announce, and
        // feed incoming Announces into the peer cache (skip our own).
        if let (Some(di), Some(ds)) = (discovery_idx, discovery_sock.as_ref())
            && fds[di].revents & libc::POLLIN != 0
        {
            let mut buf = [0u8; 1500];
            while let Ok((n, from)) = ds.recv_from(&mut buf) {
                match crate::ipc::discovery::parse_packet(&buf[..n], from) {
                    Some(crate::ipc::discovery::ParsedPacket::Discover)
                        if announce_tcp_port != 0 =>
                    {
                        let pkt = crate::ipc::discovery::encode_announce(
                            crate::server::server_name(),
                            announce_tcp_port,
                            announce_tls,
                            crate::version::VERSION,
                            crate::server::tls_fingerprint(),
                            crate::config::server_id(),
                            false,
                        );
                        let _ = ds.send_to(&pkt, from);
                    }
                    Some(crate::ipc::discovery::ParsedPacket::Announce(ann)) => {
                        if ann.server_id.as_deref() != Some(crate::config::server_id())
                            && let Some(cache) = peer_cache.as_mut()
                        {
                            cache.upsert_announce(&ann, crate::peers::PeerSource::Broadcast);
                        }
                    }
                    _ => {}
                }
            }
        }

        // Peer polling: verify/refresh due entries over TCP. Synchronous
        // but bounded (connect_timeout + read deadlines per stage).
        if crate::config::global().peers.poll
            && let Some(cache) = peer_cache.as_mut()
        {
            for key in cache.due_for_poll() {
                let addr = cache
                    .get(&key)
                    .and_then(|e| e.addrs.first().map(|a| format!("{a}:{}", e.tcp_port)));
                let Some(addr) = addr else { continue };
                match crate::peers::poll_peer(&addr) {
                    Ok((sessions, psk_ok)) => {
                        cache.mark_verified(&key, sessions, "", psk_ok);
                        crate::log::info(&format!("peer {addr} verified"));
                    }
                    Err(e) => {
                        cache.mark_stale(&key);
                        crate::log::info(&format!("peer {addr} poll failed: {e}"));
                    }
                }
            }
        }

        // Window PTY output → grid → send only to clients viewing that window.
        // First pass: read all PTYs, collect grid updates and child exits.
        // We must NOT modify sessions/windows during this pass because
        // pty_map indices would become stale for subsequent PTYs.
        let mut pty_exits: Vec<(usize, usize, usize, i32)> = Vec::new();
        let mut pty_activity: Vec<(usize, usize)> = Vec::new();
        // Panes whose Kitty keyboard flags changed this tick. Synced to
        // viewers after the PTY borrow ends.
        let mut kitty_dirty: Vec<(usize, usize)> = Vec::new();
        // Defer GraphicsTransmit until after client input in this tick so
        // Prefix / keys are not stuck behind encoding a 17 MiB TB frame.
        let mut pending_gfx: Vec<(
            usize,
            usize,
            u32,
            Vec<crate::graphics::GraphicsEvent>,
            std::time::Duration,
        )> = Vec::new();
        let mut need_status_bar_all = false;
        for pty_i in 0..num_pty_fds {
            let pf = &fds[pty_base + pty_i];
            // POLLIN = data. POLLHUP/POLLERR = slave closed / child gone —
            // on some platforms (iSH) hangup arrives *without* POLLIN, and
            // skipping it leaves the pane hung until an explicit kill.
            if pf.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                let (si, wi, pi) = pty_map[pty_i];
                // Bounds-check against current sessions/windows (safety: a
                // previous exit in this same poll iteration may have removed
                // a session/window, making this index stale).
                if si >= sessions.len()
                    || wi >= sessions[si].windows.len()
                    || pi >= sessions[si].windows[wi].panes.len()
                {
                    continue;
                }
                let session = &mut sessions[si];
                let pane = &mut session.windows[wi].panes[pi];
                // OSC 10/11 color queries get answered inside the pane from
                // its cached palette or the clients' probed colors — a
                // real-TTY roundtrip takes ~10-20ms and lands in the child's
                // input queue after apps with a short read window already
                // moved on (the reply then echoes as typed garbage). Only
                // queries without a known answer come back for proxying.
                let palette_fallback = super::capture::TerminalPalette {
                    fg: clients.iter().find_map(|c| c.palette.fg),
                    bg: clients.iter().find_map(|c| c.palette.bg),
                };
                // Prefer a viewer of this window; else any attached client's
                // probed cell size. TB's CSI 14t/16t answers come from here.
                let pixel_geo = clients
                    .iter()
                    .find(|c| {
                        c.attach
                            && !c.is_control
                            && c.session_idx == si
                            && c.active_window == wi
                            && c.pixel_geo.is_some_and(|g| g.is_usable())
                    })
                    .or_else(|| {
                        clients
                            .iter()
                            .find(|c| c.attach && c.pixel_geo.is_some_and(|g| g.is_usable()))
                    })
                    .and_then(|c| c.pixel_geo);
                let mouse_before = pane.grid.mouse_flags();
                let kitty_before = pane.grid.kitty_kbd;
                match pane.process_pty_output(palette_fallback, pixel_geo) {
                    Ok((true, raw, osc_queries)) => {
                        let pane_id = pane.id;
                        let (gfx, gfx_ingest) = pane.take_graphics_events();
                        // TB redraws cells every frame; forwarding that %output
                        // to iTerm -CC destroys the previous OSC 1337 image
                        // (black/brown flash) before our next paint. Skip the
                        // cell stream when this tick already carries a raw /
                        // huge graphics Transmit — OSC alone is the picture.
                        let suppress_cc_cells = gfx.iter().any(|ev| match ev {
                            crate::graphics::GraphicsEvent::Transmit { format, data, .. } => {
                                *format == 24 || *format == 32 || data.len() >= GFX_HUGE
                            }
                            _ => false,
                        });
                        if !gfx.is_empty() {
                            pending_gfx.push((si, wi, pane_id, gfx, gfx_ingest));
                        }
                        let _ = send_grid_update_to_window_viewers(&mut clients, si, wi, pane);
                        // Forward raw output to control clients viewing this window.
                        let cc_bytes = pane.take_cc_forward_bytes(&raw);
                        if !cc_bytes.is_empty() && !suppress_cc_cells {
                            forward_output_to_control_clients(&mut clients, pane_id, &cc_bytes);
                        }
                        for q in osc_queries {
                            if !proxy_osc_color_query(&mut clients, si, wi, pane_id, &q) {
                                pane.drop_waiting_reply();
                            }
                        }
                        pty_activity.push((si, wi));
                    }
                    Ok((false, raw, osc_queries)) => {
                        let pane_id = pane.id;
                        // Child exited — forward any remaining bytes (including
                        // a flushed incomplete UTF-8 tail) before reaping.
                        let mut cc_bytes = pane.take_cc_forward_bytes(&raw);
                        cc_bytes.extend(pane.flush_cc_forward_bytes());
                        if !cc_bytes.is_empty() {
                            forward_output_to_control_clients(&mut clients, pane_id, &cc_bytes);
                        }
                        for q in osc_queries {
                            if !proxy_osc_color_query(&mut clients, si, wi, pane_id, &q) {
                                pane.drop_waiting_reply();
                            }
                        }
                        let exit_code = pane.reap_child().unwrap_or(0);
                        pane.trace_event(&format!("child exited, code {exit_code}"));
                        pty_exits.push((si, wi, pi, exit_code));
                    }
                    Err(e) => {
                        crate::log::error(&format!("pty read error: {e}"));
                        broadcast_to_all(
                            &mut clients,
                            &proto::encode_server(&ServerMsg::Error {
                                msg: format!("pty read error: {e}"),
                            }),
                        );
                    }
                }
                // A pane toggling mouse tracking changes the [M] marker —
                // refresh status bars.
                if pane.grid.mouse_flags() != mouse_before {
                    need_status_bar_all = true;
                }
                if pane.grid.kitty_kbd != kitty_before {
                    kitty_dirty.push((si, wi));
                }
            }
        }

        for &(si, wi) in &kitty_dirty {
            if si >= sessions.len() || wi >= sessions[si].windows.len() {
                continue;
            }
            for client in clients.iter_mut() {
                if client.attach
                    && !client.is_control
                    && client.session_idx == si
                    && client.active_window == wi
                {
                    sync_kitty_flags(client, &sessions);
                }
            }
        }

        // Mark unseen activity on windows that produced output with no viewer.
        for &(si, wi) in &pty_activity {
            if si < sessions.len()
                && wi < sessions[si].windows.len()
                && note_window_output(&mut sessions, &clients, si, wi)
            {
                need_status_bar_all = true;
            }
        }

        // Automatic-rename sweep (bounded cadence): rename unlocked
        // windows to their pane's foreground command. Same tick does an
        // opportunistic waitpid — defense when PTY poll never reports
        // hangup after the child exits (iSH).
        if last_name_sweep.elapsed() >= NAME_SWEEP_INTERVAL {
            last_name_sweep = std::time::Instant::now();
            for (si, session) in sessions.iter_mut().enumerate() {
                for (wi, window) in session.windows.iter_mut().enumerate() {
                    for pi in 0..window.panes.len() {
                        if let Some(code) = window.panes[pi].try_reap_child() {
                            window.panes[pi]
                                .trace_event(&format!("child exited (waitpid sweep), code {code}"));
                            pty_exits.push((si, wi, pi, code));
                        }
                    }
                    if let Some(name) = auto_rename_window(window) {
                        need_status_bar_all = true;
                        broadcast_control_notify(
                            &mut clients,
                            &format!("%window-renamed {} {}", window.id_str(), name),
                        );
                    }
                }
            }
        }

        // Drain pending stdin for PTYs that are now writable. This completes
        // writes that couldn't be done in one shot (e.g., a burst of arrow keys
        // while the child is busy), keeping escape sequences intact.
        for pty_i in 0..num_pty_fds {
            let pf = &fds[pty_base + pty_i];
            if pf.revents & libc::POLLOUT != 0 {
                let (si, wi, pi) = pty_map[pty_i];
                if si < sessions.len()
                    && wi < sessions[si].windows.len()
                    && pi < sessions[si].windows[wi].panes.len()
                {
                    let _ = sessions[si].windows[wi].panes[pi].flush_pending_input();
                }
            }
        }

        // Deliver query replies deferred while the pane tty was cooked —
        // flushed every pass since the child's tcsetattr wakes no fd.
        for session in sessions.iter_mut() {
            for w in session.windows.iter_mut() {
                for p in w.panes.iter_mut() {
                    let _ = p.flush_deferred_replies();
                }
            }
        }

        // Second pass: process child exits.
        // Sort in reverse order (highest si first, then highest wi/pi) so
        // removals don't invalidate lower indices.
        pty_exits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(b.2.cmp(&a.2)));
        for (si, wi, pi, exit_code) in pty_exits {
            // Bounds-check again (a previous removal in this loop may have shifted indices).
            if si >= sessions.len() {
                continue;
            }
            let session = &mut sessions[si];
            if wi >= session.windows.len() || pi >= session.windows[wi].panes.len() {
                continue;
            }
            let session_name = session.name.clone();
            let pane_id = session.windows[wi].panes[pi].id;
            crate::log::info(&format!(
                "child exited in session '{session_name}' window {wi} pane %{pane_id}: code {exit_code}"
            ));
            // Treat 0 and 130 (128+SIGINT, common when exiting shells
            // with Ctrl-D after a Ctrl-C) and -2 (direct SIGINT signal)
            // as success — auto-close the pane (and the window if it was
            // the last pane). When a control client (iTerm2) is attached
            // to this session, use tmux semantics: close on ANY exit code
            // (remain-on-exit off).
            let control_attached = clients.iter().any(|c| c.is_control && c.session_idx == si);
            // tmux remain-on-exit: `set-window-option -t @N remain-on-exit on`
            // keeps the pane on ANY exit code, even with a control client.
            let remain = session.windows[wi].remain_on_exit;
            if !remain
                && (exit_code == 0 || exit_code == 130 || exit_code == -2 || control_attached)
            {
                use crate::server::window::Removed;
                let wid = session.windows[wi].id_str();
                let removed = session.windows[wi].remove_pane(pane_id);
                match removed {
                    Some(Removed::Pane) => {
                        broadcast_control_notify(
                            &mut clients,
                            &layout_change_notify(&session.windows[wi]),
                        );
                        broadcast_control_notify(
                            &mut clients,
                            &window_pane_changed_notify(&session.windows[wi]),
                        );
                        let _ = send_all_snapshots(&mut clients, &sessions);
                        broadcast_status_bar(&mut clients, &sessions);
                        continue;
                    }
                    Some(Removed::WindowEmpty) | None => {
                        // Fall through to window removal below.
                    }
                }
                // Last pane (or remove failed): close the window.
                session.windows.remove(wi);
                let windows_left = session.windows.len();
                // Tell control clients (iTerm2) the window is gone.
                broadcast_control_notify(&mut clients, &format!("%window-close {}", wid));
                if windows_left == 0 {
                    // Last window in this session closed — remove the session.
                    crate::log::info(&format!(
                        "last window in session '{session_name}' closed, removing session"
                    ));
                    sessions.remove(si);
                    refresh_affinity_options(&mut sessions);
                    broadcast_control_notify(&mut clients, "%sessions-changed");
                    if sessions.is_empty() {
                        // Last session closed — shut down the server.
                        crate::log::info("last session closed, shutting down server");
                        broadcast_to_all(
                            &mut clients,
                            &proto::encode_server(&ServerMsg::PaneExit { code: 0 }),
                        );
                        shutdown_flush(&mut clients);
                        ipc::cleanup(socket_path);
                        return Ok(());
                    }
                    // Fix up all clients' session indices.
                    for c in &mut clients {
                        if c.session_idx == si {
                            // Client was in the removed session — move to session 0.
                            c.session_idx = 0;
                            c.active_window = 0;
                        } else if c.session_idx > si {
                            c.session_idx -= 1;
                        }
                    }
                    // All clients need a snapshot + status bar (their view changed).
                    let _ = send_all_snapshots(&mut clients, &sessions);
                    broadcast_status_bar(&mut clients, &sessions);
                } else {
                    // Fix up all clients' active_window indices in this session.
                    for c in &mut clients {
                        if c.session_idx == si {
                            if c.active_window == wi {
                                c.active_window = wi.min(windows_left - 1);
                            } else if c.active_window > wi {
                                c.active_window -= 1;
                            }
                        }
                    }
                    refresh_affinity_options(&mut sessions);
                    // Send snapshots to affected clients + status bar to all.
                    let _ = send_all_snapshots(&mut clients, &sessions);
                    broadcast_status_bar(&mut clients, &sessions);
                }
            } else {
                // Exit code ≠ 0: keep the pane open with an exit message.
                // The user can read the output and close manually with Prefix x.
                let pane = &mut sessions[si].windows[wi].panes[pi];
                pane.write_exit_message(exit_code);
                let _ = send_grid_update_to_window_viewers(&mut clients, si, wi, pane);
            }
        }

        // Client input → parse frames → dispatch.
        let mut to_remove: Vec<usize> = Vec::new();
        let mut need_snapshot: Vec<usize> = Vec::new();
        // need_status_bar_all may already be set by PTY activity marking.

        // Application keepalive: ping idle clients; drop those that miss.
        {
            let now = std::time::Instant::now();
            let mut actions: Vec<(usize, crate::keepalive::Action)> = Vec::new();
            for (i, c) in clients.iter().enumerate() {
                if let Some(ref ka) = c.keepalive
                    && let Some(action) = ka.poll(now)
                {
                    actions.push((i, action));
                }
            }
            for (i, action) in actions {
                match action {
                    crate::keepalive::Action::SendPing => {
                        let msg = proto::encode_server(&ServerMsg::Ping);
                        if client_send(&mut clients[i], &msg) {
                            if let Some(ref mut ka) = clients[i].keepalive {
                                ka.note_ping_sent();
                            }
                        } else if !to_remove.contains(&i) {
                            to_remove.push(i);
                        }
                    }
                    crate::keepalive::Action::TimedOut => {
                        crate::log::warn(&format!(
                            "client fd {} keepalive timeout — disconnecting",
                            clients[i].fd
                        ));
                        if !to_remove.contains(&i) {
                            to_remove.push(i);
                        }
                    }
                }
            }
        }

        for client_idx in 0..polled_clients {
            // Clients may have been removed during PTY processing (write
            // failures). Bounds-check before indexing.
            if client_idx >= clients.len() {
                break;
            }
            let pf = &fds[pty_base + num_pty_fds + client_idx];
            crate::log::debug(&format!(
                "client {} poll revents=0x{:x} fd={}",
                client_idx, pf.revents, pf.fd
            ));
            if pf.revents & libc::POLLIN != 0 {
                match read_into_client_buf(&mut clients[client_idx]) {
                    Ok(true) => {
                        crate::log::debug(&format!("read from client {client_idx}"));
                        if clients[client_idx].relay_peer.is_some() {
                            // Relay mode: raw bytes, no framing. Queue for
                            // the peer and drop the client on overflow.
                            let c = &mut clients[client_idx];
                            c.relay_in.extend_from_slice(&c.buf);
                            c.buf.clear();
                            if c.relay_in.len() > RELAY_IN_CAP {
                                to_remove.push(client_idx);
                            } else if !flush_relay_in(c) {
                                relay_teardown(c);
                            }
                            continue;
                        }
                        loop {
                            match try_parse_frame(&mut clients[client_idx].buf) {
                                Ok(Some(msg)) => {
                                    if let Some(ka) = clients[client_idx].keepalive.as_mut() {
                                        ka.note_rx();
                                    }
                                    match msg {
                                        ClientMsg::Ping => {
                                            let msg = proto::encode_server(&ServerMsg::Pong);
                                            if !client_send(&mut clients[client_idx], &msg) {
                                                to_remove.push(client_idx);
                                                break;
                                            }
                                        }
                                        ClientMsg::Pong => {
                                            // note_rx already recorded liveness.
                                        }
                                        ClientMsg::GraphicsWant { pane_id, image_id } => {
                                            handle_graphics_want(
                                                &mut clients,
                                                client_idx,
                                                &mut sessions,
                                                pane_id,
                                                image_id,
                                            );
                                        }
                                        ClientMsg::PaneInput { data } => {
                                            let si = clients[client_idx].session_idx;
                                            let aw = clients[client_idx].active_window;
                                            if si < sessions.len()
                                                && aw < sessions[si].windows.len()
                                            {
                                                let pane = sessions[si].windows[aw].pane_mut();
                                                let translated = translate_cursor_keys(
                                                    &data,
                                                    pane.grid.app_cursor_keys,
                                                );
                                                let _ = pane.write_input(&translated);
                                            }
                                        }
                                        ClientMsg::Resize { rows, cols } => {
                                            // Explicit canonical resize (Prefix F).
                                            // Only resize the current session's panes, not all sessions.
                                            let si = clients[client_idx].session_idx;
                                            // Exclude status bar + IME margin (see term::reserved_bottom).
                                            let new_grid_rows = crate::term::content_rows_u16(rows);
                                            let new_grid_cols = cols;
                                            if si < sessions.len() {
                                                for w in &mut sessions[si].windows {
                                                    w.resize(new_grid_rows, new_grid_cols);
                                                }
                                            }
                                            // Update global grid size if the first session was resized
                                            // (used for new windows/sessions created after this point).
                                            if si == 0 {
                                                grid_rows = new_grid_rows;
                                                grid_cols = new_grid_cols;
                                            }
                                            // Send snapshots to all clients viewing this session.
                                            for (ci, client) in clients.iter().enumerate() {
                                                if client.session_idx == si
                                                    && !need_snapshot.contains(&ci)
                                                {
                                                    need_snapshot.push(ci);
                                                }
                                            }
                                            need_status_bar_all = true;
                                        }
                                        ClientMsg::Refresh => {
                                            // Ctrl-A r: force a full resync of the current view
                                            // and exit high-output suppression for this client.
                                            let ci = client_idx;
                                            clients[ci].suppressed = false;
                                            if !need_snapshot.contains(&ci) {
                                                need_snapshot.push(ci);
                                            }
                                            need_status_bar_all = true;
                                            crate::log::info(&format!(
                                                "client fd {} requested refresh",
                                                clients[ci].fd
                                            ));
                                        }
                                        ClientMsg::TermOscReply { pane_id, data } => {
                                            // Real TTY answered OSC 10/11 — cache palette
                                            // and splice the reply into its queue slot so
                                            // it stays ordered vs. sibling query replies.
                                            if let Some((si, wi, _pi)) =
                                                find_pane_by_id(&sessions, pane_id)
                                                && let Some(p) =
                                                    sessions[si].windows[wi].pane_by_id_mut(pane_id)
                                            {
                                                p.note_osc_color_reply(&data);
                                                let _ = p.fill_osc_reply(&data);
                                            }
                                        }
                                        ClientMsg::TermPalette { fg, bg } => {
                                            let pal = super::capture::TerminalPalette { fg, bg };
                                            clients[client_idx].palette = pal;
                                            seed_pane_palette(
                                                &mut sessions,
                                                clients[client_idx].session_idx,
                                                clients[client_idx].active_window,
                                                pal,
                                            );
                                        }
                                        ClientMsg::TermPixelGeometry {
                                            cell_w,
                                            cell_h,
                                            win_w,
                                            win_h,
                                        } => {
                                            let geo = super::pane::PixelGeometry {
                                                cell_w,
                                                cell_h,
                                                win_w,
                                                win_h,
                                            };
                                            clients[client_idx].pixel_geo = Some(geo);
                                            super::pane::set_server_pixel_geo(geo);
                                            crate::log::info(&format!(
                                                "client fd {} pixel geo cell={cell_w}x{cell_h} win={win_w}x{win_h}",
                                                clients[client_idx].fd
                                            ));
                                            // Resolve XTWINOPS held while geometry was racing
                                            // attach (`new-server -- kitten icat …`), and push
                                            // pixel dims into every pane PTY (TIOCSWINSZ).
                                            for session in &mut sessions {
                                                for window in &mut session.windows {
                                                    for pane in &mut window.panes {
                                                        let _ = pane.resolve_waiting_xtwinops(geo);
                                                        super::pane::apply_pixel_geo_to_pty(pane);
                                                    }
                                                }
                                            }
                                        }
                                        ClientMsg::Detach => {
                                            to_remove.push(client_idx);
                                            break;
                                        }
                                        ClientMsg::NewWindow => {
                                            let si = clients[client_idx].session_idx;
                                            if si < sessions.len() {
                                                // Get the CWD of the active window's child
                                                // process so the new window opens in the
                                                // same directory.
                                                let aw = clients[client_idx].active_window;
                                                let cwd = if aw < sessions[si].windows.len() {
                                                    let pane = sessions[si].windows[aw].pane();
                                                    if !pane.exited {
                                                        pty::child_cwd_full(pane.pty.child_pid)
                                                    } else {
                                                        None
                                                    }
                                                } else {
                                                    None
                                                };
                                                let win = match cwd {
                                                    Some(ref dir) => Window::new_in_cwd(
                                                        grid_rows,
                                                        grid_cols,
                                                        default_window_name(),
                                                        dir,
                                                        sessions[si].id,
                                                    ),
                                                    None => Window::new(
                                                        grid_rows,
                                                        grid_cols,
                                                        default_window_name(),
                                                        sessions[si].id,
                                                    ),
                                                };
                                                sessions[si].windows.push(win);
                                                let new_wi = sessions[si].windows.len() - 1;
                                                let wid = sessions[si].windows[new_wi].id_str();
                                                let sname = sessions[si].name.clone();
                                                crate::log::info(&format!(
                                                    "new window {new_wi} in session '{sname}'"
                                                ));
                                                refresh_affinity_options(&mut sessions);
                                                broadcast_control_notify(
                                                    &mut clients,
                                                    &format!("%window-add {wid}"),
                                                );
                                                clients[client_idx].active_window = new_wi;
                                                seed_client_focus_palette(
                                                    &mut sessions,
                                                    &clients,
                                                    client_idx,
                                                );
                                                if !need_snapshot.contains(&client_idx) {
                                                    need_snapshot.push(client_idx);
                                                }
                                                need_status_bar_all = true;
                                            }
                                        }
                                        ClientMsg::NextWindow => {
                                            let si = clients[client_idx].session_idx;
                                            if si < sessions.len()
                                                && !sessions[si].windows.is_empty()
                                            {
                                                let aw = clients[client_idx].active_window;
                                                clients[client_idx].active_window =
                                                    (aw + 1) % sessions[si].windows.len();
                                                seed_client_focus_palette(
                                                    &mut sessions,
                                                    &clients,
                                                    client_idx,
                                                );
                                                let new_aw = clients[client_idx].active_window;
                                                if clear_window_activity(&mut sessions[si], new_aw)
                                                {
                                                    need_status_bar_all = true;
                                                }
                                                if !need_snapshot.contains(&client_idx) {
                                                    need_snapshot.push(client_idx);
                                                }
                                            }
                                        }
                                        ClientMsg::PrevWindow => {
                                            let si = clients[client_idx].session_idx;
                                            if si < sessions.len()
                                                && !sessions[si].windows.is_empty()
                                            {
                                                let aw = clients[client_idx].active_window;
                                                let len = sessions[si].windows.len();
                                                clients[client_idx].active_window =
                                                    if aw == 0 { len - 1 } else { aw - 1 };
                                                seed_client_focus_palette(
                                                    &mut sessions,
                                                    &clients,
                                                    client_idx,
                                                );
                                                let new_aw = clients[client_idx].active_window;
                                                if clear_window_activity(&mut sessions[si], new_aw)
                                                {
                                                    need_status_bar_all = true;
                                                }
                                                if !need_snapshot.contains(&client_idx) {
                                                    need_snapshot.push(client_idx);
                                                }
                                            }
                                        }
                                        ClientMsg::SelectWindow { index } => {
                                            let si = clients[client_idx].session_idx;
                                            if si < sessions.len()
                                                && (index as usize) < sessions[si].windows.len()
                                            {
                                                clients[client_idx].active_window = index as usize;
                                                seed_client_focus_palette(
                                                    &mut sessions,
                                                    &clients,
                                                    client_idx,
                                                );
                                                if clear_window_activity(
                                                    &mut sessions[si],
                                                    index as usize,
                                                ) {
                                                    need_status_bar_all = true;
                                                }
                                                if !need_snapshot.contains(&client_idx) {
                                                    need_snapshot.push(client_idx);
                                                }
                                            }
                                        }
                                        ClientMsg::KillPane => {
                                            let si = clients[client_idx].session_idx;
                                            let wi = clients[client_idx].active_window;
                                            if si >= sessions.len() {
                                                continue;
                                            }
                                            let session = &mut sessions[si];
                                            if wi >= session.windows.len() {
                                                continue;
                                            }
                                            let session_name = session.name.clone();
                                            crate::log::info(&format!(
                                                "kill pane: session '{session_name}' window {wi}"
                                            ));
                                            use crate::server::window::Removed;
                                            match session.windows[wi].kill_active_pane() {
                                                Some(Removed::Pane) => {
                                                    for ci in 0..clients.len() {
                                                        if !need_snapshot.contains(&ci) {
                                                            need_snapshot.push(ci);
                                                        }
                                                    }
                                                    need_status_bar_all = true;
                                                    continue;
                                                }
                                                Some(Removed::WindowEmpty) | None => {}
                                            }
                                            if session.windows.len() > 1 {
                                                session.windows.remove(wi);
                                                let windows_left = session.windows.len();
                                                // Fix up all clients' active_window in this session.
                                                for c in &mut clients {
                                                    if c.session_idx == si {
                                                        if c.active_window == wi {
                                                            c.active_window =
                                                                wi.min(windows_left - 1);
                                                        } else if c.active_window > wi {
                                                            c.active_window -= 1;
                                                        }
                                                    }
                                                }
                                                refresh_affinity_options(&mut sessions);
                                                for ci in 0..clients.len() {
                                                    if !need_snapshot.contains(&ci) {
                                                        need_snapshot.push(ci);
                                                    }
                                                }
                                                need_status_bar_all = true;
                                            } else {
                                                // Last window in this session — remove the session.
                                                crate::log::info(&format!(
                                                    "last window in session '{session_name}' killed, removing session"
                                                ));
                                                sessions.remove(si);
                                                refresh_affinity_options(&mut sessions);
                                                if sessions.is_empty() {
                                                    crate::log::info(
                                                        "last session closed, shutting down server",
                                                    );
                                                    broadcast_to_all(
                                                        &mut clients,
                                                        &proto::encode_server(
                                                            &ServerMsg::PaneExit { code: 0 },
                                                        ),
                                                    );
                                                    shutdown_flush(&mut clients);
                                                    ipc::cleanup(socket_path);
                                                    return Ok(());
                                                }
                                                // Fix up all clients' session indices.
                                                for c in &mut clients {
                                                    if c.session_idx == si {
                                                        c.session_idx = 0;
                                                        c.active_window = 0;
                                                    } else if c.session_idx > si {
                                                        c.session_idx -= 1;
                                                    }
                                                }
                                                for ci in 0..clients.len() {
                                                    if !need_snapshot.contains(&ci) {
                                                        need_snapshot.push(ci);
                                                    }
                                                }
                                                need_status_bar_all = true;
                                            }
                                        }
                                        ClientMsg::NewSession { name, cwd, command } => {
                                            // Use the CWD from the client message if provided
                                            // (e.g. from `lrmux new-session` CLI). Otherwise,
                                            // fall back to the CWD of the active window's child.
                                            let si = clients[client_idx].session_idx;
                                            let wi = clients[client_idx].active_window;
                                            let cwd_full = cwd.or_else(|| {
                                                if si < sessions.len()
                                                    && wi < sessions[si].windows.len()
                                                {
                                                    let pane = sessions[si].windows[wi].pane();
                                                    if !pane.exited {
                                                        pty::child_cwd_full(pane.pty.child_pid)
                                                    } else {
                                                        None
                                                    }
                                                } else {
                                                    None
                                                }
                                            });
                                            let session_name =
                                                name.unwrap_or_else(|| match &cwd_full {
                                                    Some(cwd) => {
                                                        let base = std::path::Path::new(cwd)
                                                            .file_name()
                                                            .map(|n| {
                                                                n.to_string_lossy().into_owned()
                                                            })
                                                            .unwrap_or_else(|| {
                                                                "session".to_string()
                                                            });
                                                        ensure_unique_session_name(&base, &sessions)
                                                    }
                                                    None => default_session_name(&sessions),
                                                });
                                            let session = match &cwd_full {
                                                Some(cwd) => Session::new_in_cwd(
                                                    session_name,
                                                    grid_rows,
                                                    grid_cols,
                                                    cwd,
                                                ),
                                                None => {
                                                    Session::new(session_name, grid_rows, grid_cols)
                                                }
                                            };
                                            sessions.push(session);
                                            let new_si = sessions.len() - 1;
                                            let new_name = sessions[new_si].name.clone();
                                            crate::log::info(&format!(
                                                "new session '{new_name}' created (index {new_si})"
                                            ));
                                            // If a command was specified, replace the
                                            // default shell window with a window running
                                            // that command.
                                            if let Some(ref cmd) = command {
                                                let win = Window::new_with_command(
                                                    grid_rows,
                                                    grid_cols,
                                                    default_window_name(),
                                                    cmd,
                                                    cwd_full.as_deref(),
                                                    sessions[new_si].id,
                                                    &[],
                                                );
                                                // Replace the first window (default shell)
                                                // with the command window.
                                                sessions[new_si].windows[0] = win;
                                            }
                                            refresh_affinity_options(&mut sessions);
                                            // Switch the sending client to the new session.
                                            if clients[client_idx].attach {
                                                clients[client_idx].session_idx = new_si;
                                                clients[client_idx].active_window = 0;
                                                if !need_snapshot.contains(&client_idx) {
                                                    need_snapshot.push(client_idx);
                                                }
                                            }
                                            // Also switch all other attached clients
                                            // (auto-switch to new session).
                                            for (ci, c) in clients.iter_mut().enumerate() {
                                                if ci != client_idx
                                                    && c.attach
                                                    && !need_snapshot.contains(&ci)
                                                {
                                                    c.session_idx = new_si;
                                                    c.active_window = 0;
                                                    need_snapshot.push(ci);
                                                }
                                            }
                                            need_status_bar_all = true;
                                        }
                                        ClientMsg::NextSession => {
                                            if sessions.len() > 1 {
                                                let si = clients[client_idx].session_idx;
                                                clients[client_idx].session_idx =
                                                    (si + 1) % sessions.len();
                                                clients[client_idx].active_window = 0;
                                                let new_si = clients[client_idx].session_idx;
                                                let _ =
                                                    clear_window_activity(&mut sessions[new_si], 0);
                                                if !need_snapshot.contains(&client_idx) {
                                                    need_snapshot.push(client_idx);
                                                }
                                                need_status_bar_all = true;
                                            }
                                        }
                                        ClientMsg::PrevSession => {
                                            if sessions.len() > 1 {
                                                let si = clients[client_idx].session_idx;
                                                clients[client_idx].session_idx = if si == 0 {
                                                    sessions.len() - 1
                                                } else {
                                                    si - 1
                                                };
                                                clients[client_idx].active_window = 0;
                                                let new_si = clients[client_idx].session_idx;
                                                let _ =
                                                    clear_window_activity(&mut sessions[new_si], 0);
                                                if !need_snapshot.contains(&client_idx) {
                                                    need_snapshot.push(client_idx);
                                                }
                                                need_status_bar_all = true;
                                            }
                                        }
                                        ClientMsg::SelectSession { name } => {
                                            if let Some(idx) =
                                                sessions.iter().position(|s| s.name == name)
                                            {
                                                if clients[client_idx].attach {
                                                    // Interactive client: switch just this one.
                                                    clients[client_idx].session_idx = idx;
                                                    clients[client_idx].active_window = 0;
                                                    if clear_window_activity(&mut sessions[idx], 0)
                                                    {
                                                        // cleared; status bar broadcast follows
                                                    }
                                                    if !need_snapshot.contains(&client_idx) {
                                                        need_snapshot.push(client_idx);
                                                    }
                                                } else {
                                                    // CLI client: switch all attached clients.
                                                    for (ci, c) in clients.iter_mut().enumerate() {
                                                        if c.attach {
                                                            c.session_idx = idx;
                                                            c.active_window = 0;
                                                            if !need_snapshot.contains(&ci) {
                                                                need_snapshot.push(ci);
                                                            }
                                                        }
                                                    }
                                                    let _ = clear_window_activity(
                                                        &mut sessions[idx],
                                                        0,
                                                    );
                                                }
                                                need_status_bar_all = true;
                                            } else {
                                                crate::log::warn(&format!(
                                                    "SelectSession: session '{name}' not found"
                                                ));
                                            }
                                        }
                                        ClientMsg::KillSession => {
                                            let si = clients[client_idx].session_idx;
                                            if si >= sessions.len() {
                                                continue;
                                            }
                                            let name = sessions[si].name.clone();
                                            crate::log::info(&format!(
                                                "session '{name}' killed by client, removing"
                                            ));
                                            sessions.remove(si);
                                            if sessions.is_empty() {
                                                crate::log::info(
                                                    "last session closed, shutting down server",
                                                );
                                                kill_all_children(&sessions);
                                                broadcast_to_all(
                                                    &mut clients,
                                                    &proto::encode_server(&ServerMsg::PaneExit {
                                                        code: 0,
                                                    }),
                                                );
                                                shutdown_flush(&mut clients);
                                                ipc::cleanup(socket_path);
                                                return Ok(());
                                            }
                                            // Fix up all clients' session indices.
                                            for c in &mut clients {
                                                if c.session_idx == si {
                                                    c.session_idx = 0;
                                                    c.active_window = 0;
                                                } else if c.session_idx > si {
                                                    c.session_idx -= 1;
                                                }
                                            }
                                            for ci in 0..clients.len() {
                                                if !need_snapshot.contains(&ci) {
                                                    need_snapshot.push(ci);
                                                }
                                            }
                                            need_status_bar_all = true;
                                        }
                                        ClientMsg::RenameSession { name } => {
                                            let si = clients[client_idx].session_idx;
                                            if si < sessions.len() {
                                                sessions[si].name = name;
                                                need_status_bar_all = true;
                                            }
                                        }
                                        ClientMsg::SplitPane { dir } => {
                                            let si = clients[client_idx].session_idx;
                                            let wi = clients[client_idx].active_window;
                                            if si < sessions.len()
                                                && wi < sessions[si].windows.len()
                                            {
                                                let split_dir = if dir == 1 {
                                                    crate::layout::SplitDir::Horizontal
                                                } else {
                                                    crate::layout::SplitDir::Vertical
                                                };
                                                let session_id = sessions[si].id;
                                                let cwd = {
                                                    let p = sessions[si].windows[wi].pane();
                                                    if p.exited {
                                                        None
                                                    } else {
                                                        crate::pty::child_cwd_full(p.pty.child_pid)
                                                    }
                                                };
                                                if sessions[si].windows[wi]
                                                    .split(
                                                        split_dir,
                                                        session_id,
                                                        None,
                                                        cwd.as_deref(),
                                                    )
                                                    .is_some()
                                                {
                                                    // Control clients get layout notifies.
                                                    let w = &sessions[si].windows[wi];
                                                    broadcast_control_notify(
                                                        &mut clients,
                                                        &layout_change_notify(w),
                                                    );
                                                    broadcast_control_notify(
                                                        &mut clients,
                                                        &window_pane_changed_notify(w),
                                                    );
                                                    resync_window_viewers(
                                                        &mut clients,
                                                        &sessions,
                                                        si,
                                                        wi,
                                                        &mut need_snapshot,
                                                    );
                                                    // Also resync other windows' viewers?
                                                    // Only this window changed.
                                                    need_status_bar_all = true;
                                                }
                                            }
                                        }
                                        ClientMsg::FocusNext => {
                                            let si = clients[client_idx].session_idx;
                                            let wi = clients[client_idx].active_window;
                                            if si < sessions.len()
                                                && wi < sessions[si].windows.len()
                                                && sessions[si].windows[wi].panes.len() > 1
                                            {
                                                sessions[si].windows[wi].focus_next();
                                                let w = &sessions[si].windows[wi];
                                                broadcast_control_notify(
                                                    &mut clients,
                                                    &window_pane_changed_notify(w),
                                                );
                                                resync_window_viewers(
                                                    &mut clients,
                                                    &sessions,
                                                    si,
                                                    wi,
                                                    &mut need_snapshot,
                                                );
                                            }
                                        }
                                        ClientMsg::FocusPrev => {
                                            let si = clients[client_idx].session_idx;
                                            let wi = clients[client_idx].active_window;
                                            if si < sessions.len()
                                                && wi < sessions[si].windows.len()
                                                && sessions[si].windows[wi].panes.len() > 1
                                            {
                                                sessions[si].windows[wi].focus_prev();
                                                let w = &sessions[si].windows[wi];
                                                broadcast_control_notify(
                                                    &mut clients,
                                                    &window_pane_changed_notify(w),
                                                );
                                                resync_window_viewers(
                                                    &mut clients,
                                                    &sessions,
                                                    si,
                                                    wi,
                                                    &mut need_snapshot,
                                                );
                                            }
                                        }
                                        ClientMsg::FocusDir { dir } => {
                                            let si = clients[client_idx].session_idx;
                                            let wi = clients[client_idx].active_window;
                                            if si < sessions.len()
                                                && wi < sessions[si].windows.len()
                                                && sessions[si].windows[wi].panes.len() > 1
                                            {
                                                let focus_dir = match dir {
                                                    0 => crate::layout::FocusDir::Up,
                                                    1 => crate::layout::FocusDir::Down,
                                                    2 => crate::layout::FocusDir::Left,
                                                    _ => crate::layout::FocusDir::Right,
                                                };
                                                if sessions[si].windows[wi]
                                                    .focus_dir(focus_dir)
                                                    .is_some()
                                                {
                                                    let w = &sessions[si].windows[wi];
                                                    broadcast_control_notify(
                                                        &mut clients,
                                                        &window_pane_changed_notify(w),
                                                    );
                                                    resync_window_viewers(
                                                        &mut clients,
                                                        &sessions,
                                                        si,
                                                        wi,
                                                        &mut need_snapshot,
                                                    );
                                                }
                                            }
                                        }
                                        ClientMsg::ToggleZoom => {
                                            let si = clients[client_idx].session_idx;
                                            let wi = clients[client_idx].active_window;
                                            if si < sessions.len()
                                                && wi < sessions[si].windows.len()
                                                && sessions[si].windows[wi].toggle_zoom()
                                            {
                                                let w = &sessions[si].windows[wi];
                                                broadcast_control_notify(
                                                    &mut clients,
                                                    &layout_change_notify(w),
                                                );
                                                broadcast_control_notify(
                                                    &mut clients,
                                                    &window_pane_changed_notify(w),
                                                );
                                                resync_window_viewers(
                                                    &mut clients,
                                                    &sessions,
                                                    si,
                                                    wi,
                                                    &mut need_snapshot,
                                                );
                                                need_status_bar_all = true;
                                            }
                                        }
                                        ClientMsg::NextLayout => {
                                            let si = clients[client_idx].session_idx;
                                            let wi = clients[client_idx].active_window;
                                            if si < sessions.len()
                                                && wi < sessions[si].windows.len()
                                                && sessions[si].windows[wi].next_layout()
                                            {
                                                let w = &sessions[si].windows[wi];
                                                broadcast_control_notify(
                                                    &mut clients,
                                                    &layout_change_notify(w),
                                                );
                                                broadcast_control_notify(
                                                    &mut clients,
                                                    &window_pane_changed_notify(w),
                                                );
                                                resync_window_viewers(
                                                    &mut clients,
                                                    &sessions,
                                                    si,
                                                    wi,
                                                    &mut need_snapshot,
                                                );
                                            }
                                        }
                                        ClientMsg::FocusPane { pane_id } => {
                                            let si = clients[client_idx].session_idx;
                                            let wi = clients[client_idx].active_window;
                                            if si < sessions.len()
                                                && wi < sessions[si].windows.len()
                                                && sessions[si].windows[wi].focus_pane(pane_id)
                                            {
                                                let w = &sessions[si].windows[wi];
                                                broadcast_control_notify(
                                                    &mut clients,
                                                    &window_pane_changed_notify(w),
                                                );
                                                resync_window_viewers(
                                                    &mut clients,
                                                    &sessions,
                                                    si,
                                                    wi,
                                                    &mut need_snapshot,
                                                );
                                            }
                                        }
                                        ClientMsg::Identify { .. } => {}
                                        ClientMsg::ListSessions => {
                                            let list = build_session_list(&sessions, &clients);
                                            let msg =
                                                proto::encode_server(&ServerMsg::SessionList {
                                                    sessions: list,
                                                    address: crate::server::server_address()
                                                        .to_string(),
                                                });
                                            let _ = client_send(&mut clients[client_idx], &msg);
                                        }
                                        ClientMsg::ListPeers => {
                                            let peers = peer_cache
                                                .as_ref()
                                                .map(|c| c.iter().map(peer_to_info).collect())
                                                .unwrap_or_default();
                                            let msg = proto::encode_server(&ServerMsg::PeerList {
                                                peers,
                                            });
                                            let _ = client_send(&mut clients[client_idx], &msg);
                                        }
                                        ClientMsg::RelayOpen { addr } => {
                                            // Raw TCP pipe — the client runs
                                            // its own TLS/Identify through it
                                            // (end-to-end to the target).
                                            let result = if !(manager
                                                || crate::config::global().peers.relay)
                                            {
                                                Err(io::Error::new(
                                                    io::ErrorKind::PermissionDenied,
                                                    "relay disabled",
                                                ))
                                            } else {
                                                use std::net::ToSocketAddrs;
                                                addr.to_socket_addrs()
                                                    .ok()
                                                    .and_then(|mut it| it.next())
                                                    .ok_or_else(|| {
                                                        io::Error::other(format!(
                                                            "no address for {addr}"
                                                        ))
                                                    })
                                                    .and_then(|sa| {
                                                        if self_relay_target(&sa) {
                                                            Err(io::Error::new(
                                                                io::ErrorKind::InvalidInput,
                                                                "refusing to relay to own listener",
                                                            ))
                                                        } else {
                                                            std::net::TcpStream::connect_timeout(
                                                                &sa,
                                                                std::time::Duration::from_secs(3),
                                                            )
                                                        }
                                                    })
                                            };
                                            match result {
                                                Ok(peer) => {
                                                    let _ = peer.set_nonblocking(true);
                                                    let msg = proto::encode_server(
                                                        &ServerMsg::RelayAck {
                                                            ok: true,
                                                            reason: String::new(),
                                                        },
                                                    );
                                                    let _ =
                                                        client_send(&mut clients[client_idx], &msg);
                                                    clients[client_idx].relay_peer = Some(peer);
                                                }
                                                Err(e) => {
                                                    let msg = proto::encode_server(
                                                        &ServerMsg::RelayAck {
                                                            ok: false,
                                                            reason: e.to_string(),
                                                        },
                                                    );
                                                    let _ =
                                                        client_send(&mut clients[client_idx], &msg);
                                                }
                                            }
                                        }
                                        ClientMsg::Register {
                                            server_id,
                                            name,
                                            tcp_port,
                                            tls,
                                            fingerprint,
                                        } => {
                                            let from = clients[client_idx].stream.peer_addr();
                                            let (ok, reason) = handle_register(
                                                manager,
                                                peer_cache.as_mut(),
                                                from,
                                                crate::ipc::discovery::Announcement {
                                                    name,
                                                    addr: std::net::SocketAddr::new(
                                                        from.map(|a| a.ip()).unwrap_or(
                                                            std::net::IpAddr::V4(
                                                                std::net::Ipv4Addr::UNSPECIFIED,
                                                            ),
                                                        ),
                                                        tcp_port,
                                                    ),
                                                    tcp_port,
                                                    tls,
                                                    version: String::new(),
                                                    fingerprint,
                                                    server_id: Some(server_id),
                                                    leaving: false,
                                                },
                                            );
                                            let msg =
                                                proto::encode_server(&ServerMsg::RegisterAck {
                                                    ok,
                                                    reason,
                                                });
                                            let _ = client_send(&mut clients[client_idx], &msg);
                                        }
                                        ClientMsg::KillServer => {
                                            eprintln!("lrmux: KillServer received, shutting down.");
                                            send_announce(
                                                discovery_sock.as_ref(),
                                                announce_tcp_port,
                                                announce_tls,
                                                true,
                                            );
                                            broadcast_to_all(
                                                &mut clients,
                                                &proto::encode_server(&ServerMsg::PaneExit {
                                                    code: 0,
                                                }),
                                            );
                                            shutdown_flush(&mut clients);
                                            ipc::cleanup(socket_path);
                                            eprintln!("lrmux: server stopped.");
                                            return Ok(());
                                        }
                                        ClientMsg::NewWindowIn { session, command } => {
                                            // "$N" = session id (what
                                            // LRMUX_SESSION exports), else
                                            // name. None = the requesting
                                            // client's session.
                                            let si = match session {
                                                Some(ref spec) => {
                                                    resolve_newwin_session(&sessions, spec)
                                                }
                                                None => {
                                                    let si = clients[client_idx].session_idx;
                                                    (si < sessions.len()).then_some(si)
                                                }
                                            };
                                            if let Some(si) = si {
                                                let win = match command {
                                                    Some(ref cmd) => Window::new_with_command(
                                                        grid_rows,
                                                        grid_cols,
                                                        default_window_name(),
                                                        cmd,
                                                        None,
                                                        sessions[si].id,
                                                        &[],
                                                    ),
                                                    None => Window::new(
                                                        grid_rows,
                                                        grid_cols,
                                                        default_window_name(),
                                                        sessions[si].id,
                                                    ),
                                                };
                                                let wid = win.id_str();
                                                sessions[si].windows.push(win);
                                                refresh_affinity_options(&mut sessions);
                                                broadcast_control_notify(
                                                    &mut clients,
                                                    &format!("%window-add {wid}"),
                                                );
                                                need_status_bar_all = true;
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
                                            let fmt =
                                                super::capture::CaptureFormat::from_u8(format);
                                            let history = if history_mode != 0 {
                                                super::capture::CaptureHistory::Range {
                                                    start: line_start,
                                                    end: line_end,
                                                }
                                            } else {
                                                super::capture::CaptureHistory::Visible
                                            };
                                            let reply: Result<String, String> =
                                                match resolve_pane_cli(
                                                    &sessions,
                                                    clients[client_idx].active_window,
                                                    &session,
                                                    window,
                                                    window_id,
                                                    pane_id,
                                                ) {
                                                    Ok((si, wi, pi)) => {
                                                        let palette = resolve_capture_palette(
                                                            &sessions, &clients, si, wi, pi,
                                                            term_fg, term_bg,
                                                        );
                                                        let pane =
                                                            &sessions[si].windows[wi].panes[pi];
                                                        let header =
                                                            super::capture::CaptureHeaderInfo {
                                                                server: crate::server::server_name(
                                                                )
                                                                .to_string(),
                                                                session: sessions[si].name.clone(),
                                                                window_index: wi,
                                                                window_name: sessions[si].windows
                                                                    [wi]
                                                                    .name
                                                                    .clone(),
                                                                pane_id: pane.id,
                                                                cols: pane.cols,
                                                                rows: pane.rows,
                                                                scrollback_len: pane
                                                                    .grid
                                                                    .scrollback
                                                                    .len(),
                                                            };
                                                        Ok(super::capture::render_pane(
                                                            pane,
                                                            fmt,
                                                            colors,
                                                            history,
                                                            include_headers,
                                                            Some(&header),
                                                            palette,
                                                        ))
                                                    }
                                                    Err(msg) => Err(msg),
                                                };
                                            let msg = match reply {
                                                Ok(content) => proto::encode_server(
                                                    &ServerMsg::WindowCapture { content },
                                                ),
                                                Err(msg) => {
                                                    proto::encode_server(&ServerMsg::Error { msg })
                                                }
                                            };
                                            let _ = client_send(&mut clients[client_idx], &msg);
                                        }
                                        ClientMsg::SendKeys {
                                            session,
                                            window,
                                            keys,
                                            window_id,
                                            pane_id,
                                        } => {
                                            let (ok, reason) = handle_send_keys(
                                                &mut sessions,
                                                clients[client_idx].active_window,
                                                &session,
                                                window,
                                                window_id,
                                                pane_id,
                                                &keys,
                                            );
                                            crate::log::info(&format!(
                                                "SendKeys: session={session:?} window={window:?} keys_len={} ok={ok} {reason}",
                                                keys.len()
                                            ));
                                            let msg =
                                                proto::encode_server(&ServerMsg::SendKeysAck {
                                                    ok,
                                                    reason,
                                                });
                                            let _ = client_send(&mut clients[client_idx], &msg);
                                        }
                                        ClientMsg::SendEvent {
                                            session,
                                            window,
                                            events,
                                            window_id,
                                            pane_id,
                                        } => {
                                            let (ok, reason) = handle_send_event(
                                                &mut sessions,
                                                clients[client_idx].active_window,
                                                &session,
                                                window,
                                                window_id,
                                                pane_id,
                                                &events,
                                            );
                                            crate::log::info(&format!(
                                                "SendEvent: session={session:?} window={window:?} events={} ok={ok} {reason}",
                                                events.len()
                                            ));
                                            let msg =
                                                proto::encode_server(&ServerMsg::SendEventAck {
                                                    ok,
                                                    reason,
                                                });
                                            let _ = client_send(&mut clients[client_idx], &msg);
                                        }
                                        ClientMsg::ListWindows { session } => {
                                            let msg = match build_window_tree(
                                                &sessions, &clients, &session,
                                            ) {
                                                Ok(tree) => {
                                                    proto::encode_server(&ServerMsg::WindowTree {
                                                        sessions: tree,
                                                    })
                                                }
                                                Err(msg) => {
                                                    proto::encode_server(&ServerMsg::Error { msg })
                                                }
                                            };
                                            let _ = client_send(&mut clients[client_idx], &msg);
                                        }
                                        ClientMsg::GetLog => {
                                            let lines = crate::log::get_ring_log();
                                            let msg =
                                                proto::encode_server(&ServerMsg::LogContent {
                                                    lines,
                                                });
                                            let _ = client_send(&mut clients[client_idx], &msg);
                                        }
                                        ClientMsg::SetPsk { psk } => {
                                            if !clients[client_idx].attach
                                                && !clients[client_idx].is_control
                                            {
                                                let msg = proto::encode_server(&ServerMsg::Error {
                                                    msg: "SetPsk requires an attached client"
                                                        .into(),
                                                });
                                                let _ = client_send(&mut clients[client_idx], &msg);
                                            } else {
                                                crate::server::set_runtime_psk(psk.clone());
                                                if let Err(e) = crate::config::persist_psk(&psk) {
                                                    crate::log::warn(&format!(
                                                        "failed to persist PSK to config: {e}"
                                                    ));
                                                }
                                                crate::log::info("PSK updated via SetPsk");
                                                let msg =
                                                    proto::encode_server(&ServerMsg::PskUpdated);
                                                let _ = client_send(&mut clients[client_idx], &msg);
                                            }
                                        }
                                        ClientMsg::IdentifyControl {
                                            rows,
                                            cols,
                                            auth_token,
                                            hostname,
                                            attach,
                                        } => {
                                            if !check_tcp_auth(&clients[client_idx], &auth_token) {
                                                let msg = proto::encode_server(&ServerMsg::Error {
                                                    msg: "authentication failed".into(),
                                                });
                                                let _ = client_send(&mut clients[client_idx], &msg);
                                                to_remove.push(client_idx);
                                                break;
                                            }
                                            // Control mode client: mark as control
                                            // and emit the initial state right away,
                                            // like real tmux -CC does after the DCS.
                                            // `attach` distinguishes long-lived -CC
                                            // from short-lived tmux-shim commands.
                                            clients[client_idx].is_control = true;
                                            clients[client_idx].attach = attach;
                                            if !hostname.is_empty() {
                                                clients[client_idx].hostname = hostname;
                                            }
                                            // Send IdentifyAck with the requested grid size.
                                            let ours = proto::proto_range();
                                            let msg =
                                                proto::encode_server(&ServerMsg::IdentifyAck {
                                                    rows,
                                                    cols,
                                                    version: crate::version::VERSION.to_string(),
                                                    address: crate::server::server_address()
                                                        .to_string(),
                                                    proto: clients[client_idx].proto,
                                                    proto_min: ours.min,
                                                    proto_max: ours.max,
                                                });
                                            let _ = client_send(&mut clients[client_idx], &msg);
                                            send_control_initial_state(
                                                &mut clients[client_idx],
                                                &sessions,
                                            );
                                        }
                                        ClientMsg::ControlCommand { line } => {
                                            // Resume fast-forward only once the client
                                            // has drained enough that a new flood won't
                                            // immediately re-trip the cap. Clearing on
                                            // every select-pane/send while still behind
                                            // oscillates and freezes iTerm2.
                                            if clients[client_idx].suppressed
                                                && clients[client_idx].outbuf.len()
                                                    <= CLIENT_SUPPRESS_LOW
                                            {
                                                clients[client_idx].suppressed = false;
                                                crate::log::info(&format!(
                                                    "control client fd {} resumed after fast-forward",
                                                    clients[client_idx].fd
                                                ));
                                                send_control_notify(
                                                    &mut clients[client_idx],
                                                    "%message lrmux: output resumed",
                                                );
                                            }
                                            // Parse and execute a tmux-style command.
                                            let mut pending_affinities = None;
                                            let mut pending_notifies = Vec::new();
                                            let mut pending_status_bar = false;
                                            let mut pending_resync: Vec<(usize, usize)> =
                                                Vec::new();
                                            if handle_control_command(
                                                &mut clients[client_idx],
                                                &mut sessions,
                                                &line,
                                                socket_path,
                                                &mut pending_affinities,
                                                &mut pending_notifies,
                                                &mut pending_status_bar,
                                                &mut pending_resync,
                                            ) {
                                                shutdown = true;
                                            }
                                            for line in &pending_notifies {
                                                broadcast_control_notify(&mut clients, line);
                                            }
                                            if pending_status_bar {
                                                need_status_bar_all = true;
                                            }
                                            for (si, wi) in pending_resync {
                                                resync_window_viewers(
                                                    &mut clients,
                                                    &sessions,
                                                    si,
                                                    wi,
                                                    &mut need_snapshot,
                                                );
                                            }
                                            if let Some((si, value)) = pending_affinities {
                                                if migrate_affinity_sessions(
                                                    &mut sessions,
                                                    si,
                                                    &value,
                                                    &mut clients,
                                                ) {
                                                    refresh_affinity_options(&mut sessions);
                                                    broadcast_control_notify(
                                                        &mut clients,
                                                        "%sessions-changed",
                                                    );
                                                } else {
                                                    // Atomizing / no-op set: rewrite stored
                                                    // options from the live tree so the next
                                                    // show stays consistent.
                                                    refresh_affinity_options(&mut sessions);
                                                }
                                            }
                                        }
                                    }
                                }
                                Ok(None) => break,
                                Err(_) => {
                                    to_remove.push(client_idx);
                                    break;
                                }
                            }
                        }
                    }
                    Ok(false) => to_remove.push(client_idx),
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => to_remove.push(client_idx),
                }
            }
            if pf.revents & (libc::POLLHUP | libc::POLLERR) != 0 && !to_remove.contains(&client_idx)
            {
                // On POLLHUP, try one more read — the peer may have sent data
                // before closing (e.g. CLI commands that send a message and exit).
                if matches!(read_into_client_buf(&mut clients[client_idx]), Ok(true)) {
                    crate::log::debug(&format!("read from client {client_idx} on POLLHUP"));
                    // Process any complete frames before removing the client.
                    while let Ok(Some(msg)) = try_parse_frame(&mut clients[client_idx].buf) {
                        crate::log::debug(&format!(
                            "client {} POLLHUP frame processed: {:?}",
                            client_idx, msg
                        ));
                        // Handle simple non-attach messages that don't need
                        // the full client context.
                        match msg {
                            ClientMsg::NewWindowIn { session, command } => {
                                let si = match session {
                                    Some(ref spec) => resolve_newwin_session(&sessions, spec),
                                    None => {
                                        let si = clients[client_idx].session_idx;
                                        (si < sessions.len()).then_some(si)
                                    }
                                };
                                if let Some(si) = si {
                                    let win = match command {
                                        Some(ref cmd) => Window::new_with_command(
                                            grid_rows,
                                            grid_cols,
                                            default_window_name(),
                                            cmd,
                                            None,
                                            sessions[si].id,
                                            &[],
                                        ),
                                        None => Window::new(
                                            grid_rows,
                                            grid_cols,
                                            default_window_name(),
                                            sessions[si].id,
                                        ),
                                    };
                                    let wid = win.id_str();
                                    sessions[si].windows.push(win);
                                    refresh_affinity_options(&mut sessions);
                                    broadcast_control_notify(
                                        &mut clients,
                                        &format!("%window-add {wid}"),
                                    );
                                    need_status_bar_all = true;
                                    crate::log::info(&format!(
                                        "new window {} in session '{}' (from POLLHUP)",
                                        sessions[si].windows.len() - 1,
                                        sessions[si].name
                                    ));
                                }
                            }
                            ClientMsg::NewSession { name, cwd, command } => {
                                let cwd_full = cwd.or_else(|| {
                                    let si = clients[client_idx].session_idx;
                                    let wi = clients[client_idx].active_window;
                                    if si < sessions.len() && wi < sessions[si].windows.len() {
                                        let pane = sessions[si].windows[wi].pane();
                                        if !pane.exited {
                                            pty::child_cwd_full(pane.pty.child_pid)
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    }
                                });
                                let session_name = name.unwrap_or_else(|| match &cwd_full {
                                    Some(cwd) => {
                                        let base = std::path::Path::new(cwd)
                                            .file_name()
                                            .map(|n| n.to_string_lossy().into_owned())
                                            .unwrap_or_else(|| "session".to_string());
                                        ensure_unique_session_name(&base, &sessions)
                                    }
                                    None => default_session_name(&sessions),
                                });
                                let session = match &cwd_full {
                                    Some(cwd) => {
                                        Session::new_in_cwd(session_name, grid_rows, grid_cols, cwd)
                                    }
                                    None => Session::new(session_name, grid_rows, grid_cols),
                                };
                                sessions.push(session);
                                let new_si = sessions.len() - 1;
                                // If a command was specified, replace the default
                                // shell window with a command window.
                                if let Some(ref cmd) = command {
                                    let win = Window::new_with_command(
                                        grid_rows,
                                        grid_cols,
                                        default_window_name(),
                                        cmd,
                                        cwd_full.as_deref(),
                                        sessions[new_si].id,
                                        &[],
                                    );
                                    sessions[new_si].windows[0] = win;
                                }
                                refresh_affinity_options(&mut sessions);
                                // Auto-switch all attached clients to the new session.
                                for c in &mut *clients {
                                    if c.attach {
                                        c.session_idx = new_si;
                                        c.active_window = 0;
                                    }
                                }
                                need_status_bar_all = true;
                                crate::log::info(&format!(
                                    "new session '{}' created (index {}, from POLLHUP)",
                                    sessions.last().unwrap().name,
                                    new_si
                                ));
                            }
                            ClientMsg::SendKeys {
                                session,
                                window,
                                keys,
                                window_id,
                                pane_id,
                            } => {
                                let (ok, reason) = handle_send_keys(
                                    &mut sessions,
                                    clients[client_idx].active_window,
                                    &session,
                                    window,
                                    window_id,
                                    pane_id,
                                    &keys,
                                );
                                crate::log::info(&format!(
                                    "SendKeys: session={session:?} window={window:?} keys_len={} ok={ok} (from POLLHUP) {reason}",
                                    keys.len()
                                ));
                                let msg =
                                    proto::encode_server(&ServerMsg::SendKeysAck { ok, reason });
                                let _ = client_send(&mut clients[client_idx], &msg);
                            }
                            ClientMsg::SendEvent {
                                session,
                                window,
                                events,
                                window_id,
                                pane_id,
                            } => {
                                let (ok, reason) = handle_send_event(
                                    &mut sessions,
                                    clients[client_idx].active_window,
                                    &session,
                                    window,
                                    window_id,
                                    pane_id,
                                    &events,
                                );
                                crate::log::info(&format!(
                                    "SendEvent: session={session:?} window={window:?} events={} ok={ok} (from POLLHUP) {reason}",
                                    events.len()
                                ));
                                let msg =
                                    proto::encode_server(&ServerMsg::SendEventAck { ok, reason });
                                let _ = client_send(&mut clients[client_idx], &msg);
                            }
                            ClientMsg::SelectSession { name } => {
                                if let Some(idx) = sessions.iter().position(|s| s.name == name) {
                                    for c in &mut *clients {
                                        if c.attach {
                                            c.session_idx = idx;
                                            c.active_window = 0;
                                        }
                                    }
                                    need_status_bar_all = true;
                                    crate::log::info(&format!(
                                        "SelectSession: switched to '{name}' (from POLLHUP)"
                                    ));
                                } else {
                                    crate::log::warn(&format!(
                                        "SelectSession: session '{name}' not found (from POLLHUP)"
                                    ));
                                }
                            }
                            _ => {
                                // Other messages are ignored on POLLHUP.
                            }
                        }
                    }
                }
                to_remove.push(client_idx);
            }
            // Client socket writable → drain its outbound buffer.
            if pf.revents & libc::POLLOUT != 0
                && client_idx < clients.len()
                && !to_remove.contains(&client_idx)
            {
                if !flush_client_outbuf(&mut clients[client_idx]) {
                    to_remove.push(client_idx);
                } else if clients[client_idx].suppressed
                    && !clients[client_idx].is_control
                    && clients[client_idx].outbuf.len() <= CLIENT_SUPPRESS_LOW
                {
                    // Interactive client caught up. A huge GraphicsTransmit
                    // alone trips SUPPRESS_HIGH (~15 MiB ≫ 2 MiB); snapshot
                    // resync then push-sends another frame + scrollback,
                    // re-suppresses, and the client's `\x1b[2J` on every
                    // GridSnapshot re-emits the *cached* image → freeze-frame
                    // UX with 99% snapshot-busy. Resume without snapshot
                    // while pull graphics are in flight / pending.
                    clients[client_idx].suppressed = false;
                    let gfx_drain = clients[client_idx].gfx_pull()
                        && (clients[client_idx].gfx_in_flight > 0
                            || clients[client_idx].graphics_retry
                            || clients[client_idx].gfx_pending.is_some());
                    if gfx_drain {
                        crate::log::debug(&format!(
                            "client fd {} caught up after graphics drain, resume",
                            clients[client_idx].fd
                        ));
                    } else {
                        crate::log::info(&format!(
                            "client fd {} caught up after output burst, resyncing",
                            clients[client_idx].fd
                        ));
                        if !need_snapshot.contains(&client_idx) {
                            need_snapshot.push(client_idx);
                        }
                    }
                } else if !clients[client_idx].is_control
                    && clients[client_idx].attach
                    && clients[client_idx].proto >= proto::PROTO_GRAPHICS
                    && clients[client_idx].outbuf.len() <= GFX_OUTBUF_BUSY
                    && (clients[client_idx].graphics_retry
                        || clients[client_idx].gfx_pending.is_some()
                        || clients[client_idx].gfx_in_flight > 0)
                {
                    // Outbuf handed the prior frame to the kernel — free the
                    // drain flag and immediately pull the next coalesced blob
                    // (do not wait for Want; that serialized 15 MiB to ~2fps).
                    clients[client_idx].gfx_in_flight = 0;
                    if clients[client_idx].graphics_retry
                        || clients[client_idx].gfx_pending.is_some()
                    {
                        let si = clients[client_idx].session_idx;
                        let wi = clients[client_idx].active_window;
                        if si < sessions.len() && wi < sessions[si].windows.len() {
                            let pane_id = sessions[si].windows[wi].active_pane_id();
                            if let Some(pi) = sessions[si].windows[wi]
                                .panes
                                .iter()
                                .position(|p| p.id == pane_id)
                            {
                                clients[client_idx].graphics_retry = false;
                                retransmit_pane_graphics(
                                    &mut clients,
                                    client_idx,
                                    &sessions[si].windows[wi].panes[pi],
                                );
                            }
                        } else {
                            clients[client_idx].graphics_retry = false;
                        }
                    }
                }
            }
        }

        // Graphics after client input: Prefix/keys already dispatched this
        // tick; now ship any Kitty frames collected from PTY reads.
        let mut gfx_panes: Vec<(usize, usize, u32)> = Vec::new();
        for (si, wi, pane_id, gfx, ingest) in pending_gfx {
            if si < sessions.len()
                && wi < sessions[si].windows.len()
                && let Some(pi) = sessions[si].windows[wi]
                    .panes
                    .iter()
                    .position(|p| p.id == pane_id)
            {
                // Peek (don't clear): TB reaction (key→frame) vs mux hops.
                // Cleared only after a successful Transmit/OSC so pull-busy
                // drops keep the stamp for the next attempt.
                let input_to_gfx_ms = sessions[si].windows[wi].panes[pi].peek_input_to_gfx_ms();
                if send_graphics_to_window_viewers(
                    &mut clients,
                    si,
                    wi,
                    &sessions[si].windows[wi].panes[pi],
                    &gfx,
                    ingest,
                    input_to_gfx_ms,
                )
                .unwrap_or(false)
                {
                    sessions[si].windows[wi].panes[pi].clear_input_to_gfx();
                }
            }
            if !gfx_panes.contains(&(si, wi, pane_id)) {
                gfx_panes.push((si, wi, pane_id));
            }
        }
        // Retry referenced blobs that were DroppedBusy earlier this tick
        // (or a prior one) — otherwise placeholders stay black forever.
        for (si, wi, pane_id) in gfx_panes {
            if si >= sessions.len() || wi >= sessions[si].windows.len() {
                continue;
            }
            let Some(pi) = sessions[si].windows[wi]
                .panes
                .iter()
                .position(|p| p.id == pane_id)
            else {
                continue;
            };
            for ci in 0..clients.len() {
                if clients[ci].attach
                    && !clients[ci].is_control
                    && clients[ci].session_idx == si
                    && clients[ci].active_window == wi
                    && clients[ci].proto >= proto::PROTO_GRAPHICS
                {
                    retransmit_pane_graphics(&mut clients, ci, &sessions[si].windows[wi].panes[pi]);
                }
            }
        }

        // Relay peer fds: peer→client reads fill outbuf (flushed on the
        // client's POLLOUT); client→peer queued bytes drain on POLLOUT.
        for (ri, rpf) in fds[relay_base..].iter().enumerate() {
            let client_idx = relay_map[ri];
            if client_idx >= clients.len() || to_remove.contains(&client_idx) {
                continue;
            }
            if rpf.revents & libc::POLLOUT != 0 && !flush_relay_in(&mut clients[client_idx]) {
                relay_teardown(&mut clients[client_idx]);
                continue;
            }
            if rpf.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0
                && !pump_relay_peer(&mut clients[client_idx])
            {
                to_remove.push(client_idx);
            }
        }

        // Listeners readable → accept new client from any listener.
        // Runs after client/relay I/O: accept_new_client's synchronous
        // handshake would otherwise stall the loop ahead of work that
        // ready clients are waiting on — including relay forwarding that
        // the new connection itself may depend on (self-relay).
        for (li, _lfd) in listener_fds.iter().enumerate() {
            if fds[li].revents & libc::POLLIN != 0 {
                match accept_new_client(
                    &listeners[li],
                    &mut sessions,
                    grid_rows,
                    grid_cols,
                    &mut clients,
                    peer_cache.as_ref(),
                ) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {
                        // KillServer received — shut down gracefully.
                        crate::log::info("KillServer received, shutting down");
                        send_announce(
                            discovery_sock.as_ref(),
                            announce_tcp_port,
                            announce_tls,
                            true,
                        );
                        kill_all_children(&sessions);
                        state::save_state(socket_path, &sessions);
                        broadcast_to_all(
                            &mut clients,
                            &proto::encode_server(&ServerMsg::PaneExit { code: 0 }),
                        );
                        shutdown_flush(&mut clients);
                        ipc::cleanup(socket_path);
                        return Ok(());
                    }
                    Err(_) => {}
                }
            }
        }

        // Send snapshots + status bar to clients that need them.
        // Handle send failures gracefully — remove the client instead of killing the server.
        let mut snapshot_failures: Vec<usize> = Vec::new();
        for &ci in &need_snapshot {
            if ci < clients.len() {
                if send_snapshot_to_client(&mut clients[ci], &sessions).is_err() {
                    snapshot_failures.push(ci);
                } else {
                    send_status_bar_to_client(&mut clients[ci], &sessions);
                }
            }
        }
        // Mark failed clients for removal.
        for ci in snapshot_failures {
            if !to_remove.contains(&ci) {
                to_remove.push(ci);
            }
        }

        // Clients flagged close_when_idle (control-mode detach) are removed
        // once their outbound buffer has fully drained.
        for (ci, c) in clients.iter().enumerate() {
            if c.close_when_idle && c.outbuf.is_empty() && !to_remove.contains(&ci) {
                to_remove.push(ci);
            }
        }

        // Broadcast status bar to all clients if session/window list changed.
        if need_status_bar_all {
            broadcast_status_bar(&mut clients, &sessions);
        }

        // Remove disconnected clients (in reverse order to preserve indices).
        for &idx in to_remove.iter().rev() {
            if idx < clients.len() {
                crate::log::info(&format!(
                    "client {idx} disconnected, {} remaining",
                    clients.len() - 1
                ));
                clients.remove(idx);
            }
        }

        // If no sessions and no clients, or kill-server was requested, exit.
        // A manager stays up with no sessions and no clients — it is the
        // rendezvous point other nodes register with and clients query.
        if shutdown || (sessions.is_empty() && clients.is_empty() && !manager) {
            break;
        }

        // Periodic state save (every ~1000 iterations ≈ 10s).
        iter_count = iter_count.wrapping_add(1);
        if iter_count.is_multiple_of(1000) && !sessions.is_empty() {
            state::save_state(socket_path, &sessions);
        }
        if let Some(cache) = peer_cache.as_mut() {
            cache.evict_expired();
            cache.save_if_dirty();
        }
    }

    crate::log::info("no sessions and no clients remaining, server exiting");
    send_announce(
        discovery_sock.as_ref(),
        announce_tcp_port,
        announce_tls,
        true,
    );
    // Send SIGHUP to all remaining child processes before cleanup.
    kill_all_children(&sessions);
    state::save_state(socket_path, &sessions);
    ipc::cleanup(socket_path);
    Ok(())
}

/// Announce heartbeat cadence.
const ANNOUNCE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// How often the automatic-rename sweep checks each pane's foreground
/// process. The poll timeout is capped at this so it fires even on an
/// idle server.
const NAME_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1000);

/// Send an Announce (v2) to every well-known destination. No-op when
/// `[network] announce` is off or there is no TCP port to advertise.
/// `leaving` marks the graceful-shutdown flag.
fn send_announce(sock: Option<&std::net::UdpSocket>, tcp_port: u16, tls: bool, leaving: bool) {
    let net = &crate::config::global().network;
    if !net.announce || tcp_port == 0 {
        return;
    }
    let pkt = crate::ipc::discovery::encode_announce(
        crate::server::server_name(),
        tcp_port,
        tls,
        crate::version::VERSION,
        crate::server::tls_fingerprint(),
        crate::config::server_id(),
        leaving,
    );
    crate::ipc::discovery::announce(sock, net.discovery_port, &net.scan, &pkt);
}

/// Flatten a cache entry for the wire (`PeerList`).
fn peer_to_info(e: &crate::peers::PeerEntry) -> proto::PeerInfo {
    let state = match e.state {
        crate::peers::PeerState::Announced => "announced",
        crate::peers::PeerState::Verified => "verified",
        crate::peers::PeerState::Stale => "stale",
    };
    proto::PeerInfo {
        server_id: e.server_id.clone(),
        name: e.name.clone(),
        addr: e
            .addrs
            .first()
            .map(|a| format!("{a}:{}", e.tcp_port))
            .unwrap_or_default(),
        tls: e.tls,
        fingerprint: e.fingerprint.clone(),
        state: state.to_string(),
        psk_ok: e.psk_ok,
        sessions: e.sessions.clone(),
    }
}

/// Handle a Register message: record the peer when registrations are
/// accepted. The peer is verified asynchronously by the poll scheduler
/// (new entries start with poll_at = now).
fn handle_register(
    manager: bool,
    cache: Option<&mut crate::peers::PeerCache>,
    peer_addr: Option<std::net::SocketAddr>,
    ann: crate::ipc::discovery::Announcement,
) -> (bool, String) {
    if !manager && !crate::config::global().peers.accept_registrations {
        return (false, "registrations disabled".to_string());
    }
    if peer_addr.is_none() {
        return (false, "no remote address (unix client)".to_string());
    }
    let Some(cache) = cache else {
        return (false, "directory not enabled".to_string());
    };
    cache.upsert_announce(&ann, crate::peers::PeerSource::Register);
    (true, String::new())
}

/// Send SIGHUP to all living child processes across all sessions.
/// This ensures children (shells, AI CLIs, etc.) are notified when the
/// server is shutting down, rather than being orphaned silently.
fn kill_all_children(sessions: &[Session]) {
    for session in sessions {
        for w in &session.windows {
            for p in &w.panes {
                if !p.exited {
                    crate::log::info(&format!(
                        "SIGHUP child pid {} in session '{}' window pane %{}",
                        p.pty.child_pid, session.name, p.id
                    ));
                    crate::pty::kill_child(p.pty.child_pid, libc::SIGHUP);
                }
            }
        }
    }
}

/// Default name for a new window.
fn default_window_name() -> String {
    "shell".to_string()
}

/// Rewrite cursor / Home / End sequences for the pane.
///
/// iTerm `-CC` treats us as `screen` and injects Home/End as `\x1b[1~` /
/// `\x1b[4~`. The pane's TERM is the outer terminal (xterm), whose shell
/// bindings are `\x1b[H` / `\x1b[F`, or `\x1bOH` / `\x1bOF` once the child
/// has turned on DECCKM. Arrows get the same `[` → `O` rewrite.
fn translate_cursor_keys(data: &[u8], app_cursor_keys: bool) -> Vec<u8> {
    let mut result = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        // screen/tmux Home and End: ESC [ 1 ~ / ESC [ 4 ~
        if i + 3 < data.len()
            && data[i] == 0x1b
            && data[i + 1] == b'['
            && data[i + 3] == b'~'
            && matches!(data[i + 2], b'1' | b'4')
        {
            let final_byte = if data[i + 2] == b'1' { b'H' } else { b'F' };
            push_cursor_key(&mut result, final_byte, app_cursor_keys);
            i += 4;
            continue;
        }
        if i + 2 < data.len()
            && data[i] == 0x1b
            && data[i + 1] == b'['
            && matches!(data[i + 2], b'A' | b'B' | b'C' | b'D' | b'H' | b'F')
        {
            push_cursor_key(&mut result, data[i + 2], app_cursor_keys);
            i += 3;
            continue;
        }
        result.push(data[i]);
        i += 1;
    }
    result
}

fn push_cursor_key(out: &mut Vec<u8>, final_byte: u8, app_cursor_keys: bool) {
    out.push(0x1b);
    if app_cursor_keys {
        out.push(b'O');
    } else {
        out.push(b'[');
    }
    out.push(final_byte);
}

/// Generate a default session name based on the current directory.
/// Uses the directory basename; if that's taken, appends -2, -3, etc.
fn default_session_name(sessions: &[Session]) -> String {
    let base = std::env::current_dir()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "session".to_string());
    ensure_unique_session_name(&base, sessions)
}

/// Bootstrap options passed from the parent via env before `fork_server`.
struct Bootstrap {
    command: Option<String>,
    session_name: Option<String>,
    cwd: Option<String>,
    /// `cell_w,cell_h` from the forking client's `TIOCGWINSZ`.
    pixels: Option<super::pane::PixelGeometry>,
}

/// Read and clear `LRMUX_INIT_*` so a later pane spawn does not see them.
fn take_bootstrap() -> Bootstrap {
    let command = std::env::var("LRMUX_INIT_COMMAND")
        .ok()
        .filter(|s| !s.is_empty());
    let session_name = std::env::var("LRMUX_INIT_SESSION")
        .ok()
        .filter(|s| !s.is_empty());
    let cwd = std::env::var("LRMUX_INIT_CWD")
        .ok()
        .filter(|s| !s.is_empty());
    let pixels = std::env::var("LRMUX_INIT_PIXELS").ok().and_then(|s| {
        let mut it = s.split(',');
        let cell_w: u16 = it.next()?.parse().ok()?;
        let cell_h: u16 = it.next()?.parse().ok()?;
        (cell_w > 0 && cell_h > 0).then_some(super::pane::PixelGeometry {
            cell_w,
            cell_h,
            win_w: 0,
            win_h: 0,
        })
    });
    // Safety: server is single-threaded at startup.
    unsafe {
        std::env::remove_var("LRMUX_INIT_COMMAND");
        std::env::remove_var("LRMUX_INIT_SESSION");
        std::env::remove_var("LRMUX_INIT_CWD");
        std::env::remove_var("LRMUX_INIT_PIXELS");
    }
    Bootstrap {
        command,
        session_name,
        cwd,
        pixels,
    }
}

fn make_bootstrap_session(name: String, rows: u16, cols: u16, boot: &Bootstrap) -> Session {
    // `new-server -- cmd` uses `$SHELL -ci …` (see Pane::new_with_command) so
    // interactive rc files load — plain `-c` skips `.zshrc` and breaks
    // truecolor for tools like vim. No command → default interactive shell.
    match (&boot.command, &boot.cwd) {
        (Some(cmd), cwd) => Session::new_with_command(name, rows, cols, cmd, cwd.as_deref()),
        (None, Some(cwd)) => Session::new_in_cwd(name, rows, cols, cwd),
        (None, None) => Session::new(name, rows, cols),
    }
}

/// Render a pane's grid as plain text (for capture-window).
/// Each row is trimmed of trailing whitespace and joined with newlines.
fn render_grid_text(pane: &crate::server::pane::Pane) -> String {
    render_pane_text(pane, false, false)
}

/// Render a pane (optionally including scrollback) as text.
/// `with_escapes` (`capture-pane -e`) emits SGR sequences preserving
/// colors and attributes; `include_scrollback` (`capture-pane -S -<n>`)
/// prepends the scrollback history so iTerm2 can rebuild its buffer.
fn render_pane_text(
    pane: &crate::server::pane::Pane,
    with_escapes: bool,
    include_scrollback: bool,
) -> String {
    let rows = pane.rows as usize;
    let cols = pane.cols as usize;
    let scrollback = if include_scrollback {
        pane.scrollback_rows()
    } else {
        Vec::new()
    };
    let mut lines = Vec::with_capacity(scrollback.len() + rows);
    fn emit_row(
        lines: &mut Vec<String>,
        r: &[crate::grid::cell::Cell],
        cols: usize,
        with_escapes: bool,
    ) {
        let mut line = String::with_capacity(cols);
        let mut last: Option<(
            crate::grid::cell::Color,
            crate::grid::cell::Color,
            crate::grid::cell::Attr,
        )> = None;
        let mut styled = false;
        for c in r.iter().take(cols) {
            if with_escapes && last != Some((c.fg, c.bg, c.attrs)) {
                crate::client::render::emit_sgr(&mut line, c.fg, c.bg, c.attrs);
                last = Some((c.fg, c.bg, c.attrs));
                styled = true;
            }
            line.push(if c.ch == '\0' { ' ' } else { c.ch });
        }
        let mut line = line.trim_end().to_string();
        if styled {
            line.push_str("\x1b[0m");
        }
        lines.push(line);
    }
    for r in &scrollback {
        emit_row(&mut lines, r, cols, with_escapes);
    }
    for row in 0..rows {
        if let Some(r) = pane.grid.row(row) {
            emit_row(&mut lines, r, cols, with_escapes);
        } else {
            lines.push(String::new());
        }
    }
    // Trim trailing empty lines.
    while lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    lines.join("\n")
}

/// Ensure a session name is unique by appending -2, -3, etc. if needed.
fn ensure_unique_session_name(base: &str, sessions: &[Session]) -> String {
    if sessions.iter().all(|s| s.name != base) {
        return base.to_string();
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}-{n}");
        if sessions.iter().all(|s| s.name != candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// Collect window names for the status bar from a client's session.
fn window_names(session: &Session) -> Vec<String> {
    session
        .windows
        .iter()
        .map(|w| {
            if w.zoomed {
                format!("{}Z", w.name)
            } else {
                w.name.clone()
            }
        })
        .collect()
}

fn window_activity_flags(session: &Session) -> Vec<bool> {
    session.windows.iter().map(|w| w.activity).collect()
}

/// Per-window "pane asked for mouse tracking" flags — the client shows
/// an [M] marker on those window entries in the status bar.
fn window_mouse_flags(session: &Session) -> Vec<bool> {
    session
        .windows
        .iter()
        .map(|w| w.pane().grid.mouse_tracking != 0)
        .collect()
}

/// tmux automatic-rename: rename an unlocked window to its pane's
/// foreground command when it changed. Returns the new name on rename.
fn auto_rename_window(window: &mut Window) -> Option<String> {
    if window.name_locked {
        return None;
    }
    let name = crate::pty::pty_foreground_command(window.pane().pty_fd())?;
    if name != window.name {
        window.name = name.clone();
        Some(name)
    } else {
        None
    }
}

/// Build SessionList payload from current server state.
fn build_session_list(sessions: &[Session], clients: &[ClientConn]) -> Vec<SessionInfo> {
    sessions
        .iter()
        .enumerate()
        .map(|(si, s)| {
            // Long-lived attachments only: interactive TUI (`attach && !control`)
            // or -CC (`attach && control`). Transient tmux-shim commands use
            // IdentifyControl with attach=false and must not appear here.
            let attachments: Vec<SessionAttachment> = clients
                .iter()
                .filter(|c| c.attach && c.session_idx == si)
                .map(|c| SessionAttachment {
                    origin: c.origin_label(),
                    is_control: c.is_control,
                })
                .collect();
            let attached = attachments.len() as u16;
            SessionInfo {
                name: s.name.clone(),
                attached,
                created: s.created_at,
                last_activity: s.last_activity,
                has_activity: s.has_activity(),
                attachments,
            }
        })
        .collect()
}

/// Record PTY output on a window: bump last_activity, and mark unseen
/// activity when no interactive client is viewing that window.
/// Returns true if a new activity flag was set (status bar should refresh).
fn note_window_output(
    sessions: &mut [Session],
    clients: &[ClientConn],
    si: usize,
    wi: usize,
) -> bool {
    let now = unix_now();
    sessions[si].last_activity = now;
    let has_viewer = clients
        .iter()
        .any(|c| c.attach && !c.is_control && c.session_idx == si && c.active_window == wi);
    if has_viewer {
        return false;
    }
    let flag = &mut sessions[si].windows[wi].activity;
    if !*flag {
        *flag = true;
        true
    } else {
        false
    }
}

/// Clear unseen-activity on a window. Returns true if it was set.
fn clear_window_activity(session: &mut Session, wi: usize) -> bool {
    if wi < session.windows.len() && session.windows[wi].activity {
        session.windows[wi].activity = false;
        true
    } else {
        false
    }
}

fn encode_status_bar(
    session: &Session,
    active: u16,
    session_count: u16,
    high_output: bool,
) -> Vec<u8> {
    proto::encode_server(&ServerMsg::StatusBarUpdate {
        session: session.name.clone(),
        windows: window_names(session),
        active,
        session_count,
        high_output,
        server: crate::server::server_name().to_string(),
        activity: window_activity_flags(session),
        mouse: window_mouse_flags(session),
    })
}

/// Broadcast status bar to all clients (per-client, using each client's session + active window).
fn broadcast_status_bar(clients: &mut Vec<ClientConn>, sessions: &[Session]) {
    let mut i = 0;
    while i < clients.len() {
        let si = clients[i].session_idx;
        if si >= sessions.len() || clients[i].is_control {
            i += 1;
            continue;
        }
        let msg = encode_status_bar(
            &sessions[si],
            clients[i].active_window as u16,
            sessions.len() as u16,
            clients[i].suppressed,
        );
        if !client_send(&mut clients[i], &msg) {
            clients.remove(i);
        } else {
            i += 1;
        }
    }
}

/// Send a status bar update to a single client (using its session + active window).
fn send_status_bar_to_client(client: &mut ClientConn, sessions: &[Session]) {
    let si = client.session_idx;
    if si >= sessions.len() || client.is_control {
        return;
    }
    let msg = encode_status_bar(
        &sessions[si],
        client.active_window as u16,
        sessions.len() as u16,
        client.suppressed,
    );
    let _ = client_send(client, &msg);
}

/// Send window layout + per-pane grid snapshots (+ scrollback) to a client.
/// Publish the focused pane's Kitty keyboard flags when they differ from
/// the last value this client was told. Interactive clients only — control
/// mode delivers keys by name, and the server rewrites those at write time.
fn sync_kitty_flags(client: &mut ClientConn, sessions: &[Session]) {
    if client.is_control || !client.attach || client.proto < proto::PROTO_KITTY_KEYS {
        return;
    }
    let flags = focused_kitty_flags(sessions, client);
    if flags == client.kitty_sent {
        return;
    }
    let msg = proto::encode_server(&ServerMsg::KeyboardFlags { flags });
    if client_send(client, &msg) {
        client.kitty_sent = flags;
    }
}

fn focused_kitty_flags(sessions: &[Session], client: &ClientConn) -> u16 {
    let si = client.session_idx;
    let wi = client.active_window;
    if si >= sessions.len() || wi >= sessions[si].windows.len() {
        return 0;
    }
    sessions[si].windows[wi].pane().grid.kitty_kbd
}

/// Cursor-key rewrite plus, when the pane enabled Kitty disambiguate,
/// promotion of C0 chords to `CSI u` (Ctrl-] → `CSI 93;5u`).
fn deliver_keys(pane: &mut Pane, keys: &[u8]) -> io::Result<()> {
    let recoded = crate::keys::kitty::recode_ctrl(keys, pane.grid.kitty_kbd);
    let translated = translate_cursor_keys(&recoded, pane.grid.app_cursor_keys);
    pane.write_input(&translated)
}

fn send_snapshot_to_client(client: &mut ClientConn, sessions: &[Session]) -> io::Result<()> {
    let si = client.session_idx;
    let aw = client.active_window;
    if client.is_control {
        // Control clients don't consume binary grid frames.
        return Ok(());
    }
    if si >= sessions.len() || aw >= sessions[si].windows.len() {
        return Ok(());
    }
    let window = &sessions[si].windows[aw];
    if !send_window_layout(client, window) {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "client gone",
        ));
    }
    // Snapshot every pane so the client can composite. Active pane last
    // so its cursor/mouse flags win if anything races.
    let mut order: Vec<usize> = (0..window.panes.len()).collect();
    if let Some(pos) = order.iter().position(|&i| i == window.active_pane) {
        let last = order.remove(pos);
        order.push(last);
    }
    for &pi in &order {
        let pane = &window.panes[pi];
        // Retransmit only images referenced by current placeholders — a full
        // store dump of TB frames can be tens of MiB and used to abort attach.
        // Skip blobs this client already has: window-switch snapshots used to
        // resend ~17 MiB and leave the pane black for seconds while the
        // client drained the outbuf (the following `\x1b[2J` also wiped the
        // just-emitted Kitty image; the client re-emits from its cache).
        if client.proto >= proto::PROTO_GRAPHICS {
            // Newest first — under pull credit=1 only the latest TB frame
            // matters; older ids stay on the client cache for a=p.
            let mut ids = pane.referenced_image_ids();
            ids.reverse();
            for id in ids {
                let Some(img) = pane.images.get(id) else {
                    continue;
                };
                if img.data.is_empty() {
                    continue;
                }
                let fp = crate::graphics::store::image_fingerprint(
                    img.width, img.height, img.format, img.zlib, &img.data,
                );
                if client.graphics_sent.get(&id) == Some(&fp) {
                    continue;
                }
                let place_c = img.place_cols.unwrap_or(0);
                let place_r = img.place_rows.unwrap_or(0);
                // Pull clients: never push a multi-MiB Transmit from snapshot
                // (that raced suppress↔resync into permanent snapshot-busy).
                // Advertise Ready and let Want/POLLOUT deliver.
                if client.gfx_pull() {
                    offer_graphics_ready(
                        client,
                        pane.id,
                        id,
                        img.width,
                        img.height,
                        img.format,
                        img.zlib,
                        place_c,
                        place_r,
                        img.data.len() as u32,
                        fp,
                    );
                    client.graphics_retry = true;
                    break;
                }
                let gmsg = proto::encode_server(&ServerMsg::GraphicsTransmit {
                    pane_id: pane.id,
                    image_id: id,
                    width: img.width,
                    height: img.height,
                    format: img.format,
                    zlib: img.zlib,
                    place_cols: place_c,
                    place_rows: place_r,
                    data: img.data.clone(),
                });
                match client_send_droppable(client, &gmsg) {
                    DroppableSend::Sent { .. } => {
                        client.graphics_sent.insert(id, fp);
                    }
                    DroppableSend::DroppedBusy | DroppableSend::DroppedCap => {
                        client.graphics_retry = true;
                        crate::graphics::timing::record_drop(
                            "server",
                            id,
                            gmsg.len(),
                            "snapshot-busy",
                        );
                    }
                    DroppableSend::Dead => {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "client gone",
                        ));
                    }
                }
            }
        }
        let (cursor_row, cursor_col, cursor_visible) = pane.cursor();
        let snapshot = proto::with_cell_marks(client.proto, || {
            proto::encode_server(&ServerMsg::GridSnapshot {
                rows: pane.rows,
                cols: pane.cols,
                cells: pane.snapshot(),
                cursor_row,
                cursor_col,
                cursor_visible,
                mouse_flags: pane.grid.mouse_flags(),
                pane_id: Some(pane.id),
            })
        });
        if !client_send(client, &snapshot) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "client gone",
            ));
        }
        // Skip scrollback replay when the outbuf is already warm — a paced
        // "newest 1000 rows" still refills ~3 MiB, re-trips suppress, and
        // loops with GridSnapshot's client-side `\x1b[2J`. Attach with an
        // empty outbuf still gets the full paced replay.
        let sb_rows = pane.scrollback_rows();
        if !sb_rows.is_empty()
            && client.outbuf.len() <= CLIENT_SUPPRESS_LOW
            && !send_scrollback_replay_paced(client, &sb_rows, Some(pane.id))
        {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "client gone",
            ));
        }
    }
    sync_kitty_flags(client, sessions);
    Ok(())
}

/// Encode and send `WindowLayout` for an interactive client.
fn send_window_layout(client: &mut ClientConn, window: &Window) -> bool {
    let msg = proto::encode_server(&ServerMsg::WindowLayout {
        rows: window.rows,
        cols: window.cols,
        active_pane: window.active_pane_id(),
        panes: window.pane_rects(),
        zoomed: window.zoomed,
    });
    client_send(client, &msg)
}

/// Notify every interactive client viewing `(si, wi)` with a fresh
/// layout + snapshots (after split / focus / kill-pane).
fn resync_window_viewers(
    clients: &mut [ClientConn],
    _sessions: &[Session],
    si: usize,
    wi: usize,
    need_snapshot: &mut Vec<usize>,
) {
    for (ci, c) in clients.iter().enumerate() {
        if c.attach
            && !c.is_control
            && c.session_idx == si
            && c.active_window == wi
            && !need_snapshot.contains(&ci)
        {
            need_snapshot.push(ci);
        }
    }
}

/// Best-effort scrollback replay that never pushes a client to the hard
/// outbuf cap. A fast client (outbuf drains each send) gets the full
/// history; a slow/post-burst client gets recent history only.
fn send_scrollback_replay_paced(
    client: &mut ClientConn,
    sb_rows: &[Vec<crate::grid::Cell>],
    pane_id: Option<u32>,
) -> bool {
    // When already behind (typical after burst resync), prefer the newest
    // rows that fit under CLIENT_SUPPRESS_HIGH. Quiet attaches start at 0
    // and stream the full buffer while the client keeps up.
    let start = if client.outbuf.len() > CLIENT_SUPPRESS_LOW {
        let cols = sb_rows.first().map(|r| r.len()).unwrap_or(80).max(1);
        let approx_row = cols * 10;
        let room = CLIENT_SUPPRESS_HIGH.saturating_sub(client.outbuf.len());
        let max_rows = (room / approx_row).max(1);
        let s = sb_rows.len().saturating_sub(max_rows);
        if s > 0 {
            crate::log::info(&format!(
                "client fd {}: scrollback replay truncated (sending newest {}/{} rows)",
                client.fd,
                sb_rows.len() - s,
                sb_rows.len()
            ));
        }
        s
    } else {
        0
    };

    let mut sent = 0usize;
    for chunk in sb_rows[start..].chunks(500) {
        let sb_msg = proto::encode_server(&ServerMsg::ScrollbackUpdate {
            rows: chunk.to_vec(),
            replay: true,
            pane_id,
        });
        // Stop if the client isn't draining — don't climb toward the hard cap.
        if client.outbuf.len() > CLIENT_SUPPRESS_HIGH
            || client.outbuf.len().saturating_add(sb_msg.len()) > CLIENT_OUTBUF_CAP
        {
            crate::log::info(&format!(
                "client fd {}: stopping scrollback replay at {sent} rows (outbuf {})",
                client.fd,
                client.outbuf.len()
            ));
            break;
        }
        if !client_send(client, &sb_msg) {
            return false;
        }
        sent += chunk.len();
    }
    true
}

/// Send each client a snapshot of its own active window.
fn send_all_snapshots(clients: &mut Vec<ClientConn>, sessions: &[Session]) -> io::Result<()> {
    let mut i = 0;
    while i < clients.len() {
        if send_snapshot_to_client(&mut clients[i], sessions).is_err() {
            clients.remove(i);
        } else {
            i += 1;
        }
    }
    Ok(())
}

/// Handshake with the first client: read Identify, create first session, send ack + snapshot.
/// Returns Err if the connection is not an Identify (e.g. ListSessions query or bad data).
/// The caller should retry by accepting the next connection.
fn handshake_first_client(
    stream: crate::ipc::ConnStream,
    boot: &Bootstrap,
) -> io::Result<(u16, u16, Vec<Session>, Vec<ClientConn>)> {
    let mut client = passthrough_non_tcp(stream);
    let is_tcp = client.is_tcp();
    // Same sniff-then-TLS policy as accept_new_client.
    let first = if is_tcp {
        let sniffed = sniff_prefix(&mut client, std::time::Duration::from_secs(5))?;
        let (wrapped, prefix) = ipc::wrap_accepted_tcp_after_sniff(
            client,
            sniffed,
            crate::server::network(),
            crate::server::tls_server_config(),
        )?;
        client = wrapped;
        if prefix.is_empty() {
            crate::ipc::stream::decode_with_deadline(
                &mut client,
                std::time::Duration::from_secs(5),
                |r| proto::decode_client_hello(r),
            )
        } else {
            decode_client_prefixed(&mut client, prefix, std::time::Duration::from_secs(5))
        }
    } else {
        crate::ipc::stream::decode_with_deadline(
            &mut client,
            std::time::Duration::from_secs(5),
            |r| proto::decode_client_hello(r),
        )
    };
    // Bound the handshake read: a client that connects and stays silent
    // must not stall server startup forever. decode_with_deadline polls
    // the fd, which works where SO_RCVTIMEO is unavailable.
    let (client_rows, client_cols, auth_token, client_range) = match first {
        Ok((
            ClientMsg::Identify {
                rows,
                cols,
                auth_token,
                ..
            },
            range,
        )) => (rows, cols, auth_token, range),
        Ok((ClientMsg::ListSessions, _)) => {
            // Respond with empty session list (no sessions yet) and signal retry.
            let msg = proto::encode_server(&ServerMsg::SessionList {
                sessions: vec![],
                address: crate::server::server_address().to_string(),
            });
            let _ = proto::send(&mut client, &msg);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ListSessions query during initial handshake",
            ));
        }
        Ok((ClientMsg::KillServer, _)) => {
            eprintln!("lrmux: KillServer received during initial handshake, shutting down.");
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "KillServer",
            ));
        }
        _ => {
            let _ = proto::send(
                &mut client,
                &proto::encode_server(&ServerMsg::Error {
                    msg: "expected Identify".into(),
                }),
            );
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected Identify",
            ));
        }
    };

    if !tcp_auth_ok(is_tcp, &auth_token) {
        let _ = proto::send(
            &mut client,
            &proto::encode_server(&ServerMsg::Error {
                msg: "authentication failed".into(),
            }),
        );
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "authentication failed",
        ));
    }

    let negotiated = match negotiate_proto(&mut client, client_range)? {
        Some(v) => v,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "protocol version mismatch",
            ));
        }
    };

    // Reserve status bar + IME margin (see term::reserved_bottom).
    let grid_rows = crate::term::content_rows_u16(client_rows);
    let grid_cols = client_cols;

    // Create the first session. Prefer LRMUX_INIT_* from `new-server -- cmd`
    // / fresh `new-session` so we don't leave an empty shell session and
    // then add a second one for the command.
    let session_name = boot.session_name.clone().unwrap_or_else(|| {
        std::env::current_dir()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "session".to_string())
    });
    let mut session = make_bootstrap_session(session_name, grid_rows, grid_cols, boot);
    let window = &mut session.windows[0];

    // Send IdentifyAck with grid dimensions (not client dimensions).
    let ours = proto::proto_range();
    let ack = proto::encode_server(&ServerMsg::IdentifyAck {
        rows: grid_rows,
        cols: grid_cols,
        version: crate::version::VERSION.to_string(),
        address: crate::server::server_address().to_string(),
        proto: negotiated,
        proto_min: ours.min,
        proto_max: ours.max,
    });
    proto::send(&mut client, &ack)?;

    // Layout + GridSnapshot (same path as NewWindow / window switch) so the
    // client resets its outer scroll region and renderer — a bare
    // GridUpdate left the first pane looking "cursed" vs Ctrl-A c.
    let layout_msg = proto::encode_server(&ServerMsg::WindowLayout {
        rows: window.rows,
        cols: window.cols,
        active_pane: window.active_pane_id(),
        panes: window.pane_rects(),
        zoomed: window.zoomed,
    });
    proto::send(&mut client, &layout_msg)?;
    let (cursor_row, cursor_col, cursor_visible) = window.pane().cursor();
    let pane_id = window.pane().id;
    let snapshot = proto::encode_server(&ServerMsg::GridSnapshot {
        rows: window.pane().rows,
        cols: window.pane().cols,
        cells: window.pane().snapshot(),
        cursor_row,
        cursor_col,
        cursor_visible,
        mouse_flags: window.pane().grid.mouse_flags(),
        pane_id: Some(pane_id),
    });
    proto::send(&mut client, &snapshot)?;
    let _ = window.pane_mut().take_dirty_rows(); // snapshot already has full state

    // Send status bar.
    let status = encode_status_bar(&session, 0, 1, false);
    proto::send(&mut client, &status)?;

    let mut conn = ClientConn::new(client, true);
    conn.session_idx = 0;
    conn.active_window = 0;
    conn.proto = negotiated;
    conn.arm_keepalive();

    Ok((grid_rows, grid_cols, vec![session], vec![conn]))
}

/// Non-TCP listeners (Unix / WebSocket) need no TLS wrap. TCP is left plain
/// until [`accept_new_client`] sniffs the first bytes and decides.
fn passthrough_non_tcp(stream: crate::ipc::ConnStream) -> crate::ipc::ConnStream {
    stream
}

fn tcp_auth_ok(is_tcp: bool, token: &str) -> bool {
    let required = crate::server::runtime_psk();
    if required.is_empty() || !is_tcp {
        return true;
    }
    token == required
}

/// Pick the highest protocol version both sides support
/// (`min(client_max, server_max)` when ≥ both minimums). On mismatch,
/// send an explanatory Error frame and return `Ok(None)` — the caller
/// should drop the connection.
fn negotiate_proto(
    client: &mut crate::ipc::ConnStream,
    client_range: proto::ProtoRange,
) -> io::Result<Option<u16>> {
    let ours = proto::proto_range();
    match proto::negotiate_range(client_range, ours) {
        Some(v) => Ok(Some(v)),
        None => {
            let _ = proto::send(
                client,
                &proto::encode_server(&ServerMsg::Error {
                    msg: format!(
                        "protocol version mismatch: client supports v{}–v{}, \
                         server supports v{}–v{} — upgrade lrmux",
                        client_range.min, client_range.max, ours.min, ours.max
                    ),
                }),
            );
            Ok(None)
        }
    }
}

/// Read the first bytes of a connection to classify the protocol: binary
/// client frames start with a u32-LE length under 16 MiB (byte 3 == 0),
/// while the ASCII line protocol (telnet/nc) starts with printable text.
/// Waits for up to 4 bytes, returning early on a newline (a complete ASCII
/// line cannot be a binary frame). Bounded by `timeout`.
fn sniff_prefix(
    stream: &mut crate::ipc::ConnStream,
    timeout: std::time::Duration,
) -> io::Result<Vec<u8>> {
    stream.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + timeout;
    let mut buf = Vec::with_capacity(4);
    let res = (|| {
        while buf.len() < 4 && !buf.contains(&b'\n') {
            let mut b = [0u8; 64];
            match stream.read(&mut b) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&b[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let now = std::time::Instant::now();
                    if now >= deadline || !stream.wait_readable(deadline - now)? {
                        break;
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    })();
    let _ = stream.set_nonblocking(false);
    res.map(|_| buf)
}

/// Decode the first client frame when `prefix` bytes were already consumed
/// by sniffing. Equivalent to `decode_with_deadline` with the prefix
/// replayed ahead of the stream.
fn decode_client_prefixed(
    stream: &mut crate::ipc::ConnStream,
    prefix: Vec<u8>,
    timeout: std::time::Duration,
) -> io::Result<(ClientMsg, proto::ProtoRange)> {
    stream.set_nonblocking(true)?;
    let res = {
        let rd = crate::ipc::stream::DeadlineReader::new(stream, timeout);
        let mut chain = io::Cursor::new(prefix).chain(rd);
        proto::decode_client_hello(&mut chain)
    };
    let _ = stream.set_nonblocking(false);
    res
}

/// ASCII line protocol: a minimal command interface reachable via
/// `nc`/`telnet`. Sniffed when a connection's first bytes are not a binary
/// frame. Same rules as the binary protocol: on TCP with a configured PSK
/// the session requires `auth <psk>` first; read-only commands only.
fn ascii_session(
    stream: &mut crate::ipc::ConnStream,
    buffered: Vec<u8>,
    sessions: &[Session],
    clients: &[ClientConn],
    peer_cache: Option<&crate::peers::PeerCache>,
) -> io::Result<()> {
    let is_tcp = stream.is_tcp();
    let psk = crate::server::runtime_psk();
    let mut authed = !is_tcp || psk.is_empty();
    let mut buf = buffered;

    let banner = format!(
        "lrmux {} — 'help' for commands\r\n> ",
        crate::version::VERSION
    );
    if stream.write_all(banner.as_bytes()).is_err() || stream.flush().is_err() {
        return Ok(());
    }
    stream.set_nonblocking(true)?;

    // Per-command idle bound: the accept handshake is synchronous, so an
    // idle ASCII client must not stall the event loop indefinitely.
    let line_timeout = std::time::Duration::from_secs(15);
    loop {
        let deadline = std::time::Instant::now() + line_timeout;
        let line = loop {
            if let Some(p) = buf.iter().position(|&b| b == b'\n') {
                break buf.drain(..=p).collect::<Vec<u8>>();
            }
            if buf.len() > 4096 {
                return Ok(()); // absurd line — drop the connection
            }
            let mut b = [0u8; 512];
            match stream.read(&mut b) {
                Ok(0) => return Ok(()),
                Ok(n) => buf.extend_from_slice(&b[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let now = std::time::Instant::now();
                    if now >= deadline || !stream.wait_readable(deadline - now).unwrap_or(false) {
                        let _ = stream.write_all(b"idle timeout\r\n");
                        let _ = stream.flush();
                        return Ok(());
                    }
                }
                Err(_) => return Ok(()),
            }
        };
        let line = String::from_utf8_lossy(&line).trim().to_string();
        let mut it = line.split_whitespace();
        let resp = match it.next().unwrap_or("") {
            "" => None,
            "help" => Some(
                "commands: help, version, ls, peers, auth <psk>, quit\r\n\
                 ls = sessions, peers = known servers (manager cache)"
                    .to_string(),
            ),
            "version" => Some(format!("lrmux {}", crate::version::VERSION)),
            "quit" | "exit" => {
                let _ = stream.write_all(b"bye\r\n");
                let _ = stream.flush();
                return Ok(());
            }
            "auth" => {
                let tok = it.next().unwrap_or("");
                if authed || (!is_tcp || psk.is_empty()) || (!psk.is_empty() && tok == psk) {
                    authed = true;
                    Some("ok".to_string())
                } else {
                    Some("auth failed".to_string())
                }
            }
            "ls" | "list-sessions" => {
                if !authed {
                    Some("authentication required — send: auth <psk>".to_string())
                } else {
                    let list = build_session_list(sessions, clients);
                    if list.is_empty() {
                        Some("no sessions".to_string())
                    } else {
                        Some(
                            list.iter()
                                .map(|s| {
                                    format!(
                                        "{}\tattached={}\tactivity={}",
                                        s.name, s.attached, s.has_activity
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\r\n"),
                        )
                    }
                }
            }
            "peers" | "list-peers" => {
                if !authed {
                    Some("authentication required — send: auth <psk>".to_string())
                } else {
                    match peer_cache {
                        Some(cache) if !cache.is_empty() => Some(
                            cache
                                .iter()
                                .map(|p| {
                                    format!(
                                        "{}\t{:?}\t{}:{}\tsessions={}",
                                        p.name,
                                        p.state,
                                        p.addrs.join(","),
                                        p.tcp_port,
                                        p.sessions.join(",")
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\r\n"),
                        ),
                        _ => Some("no peers".to_string()),
                    }
                }
            }
            other => Some(format!("unknown command '{other}' — try 'help'")),
        };
        let out = match resp {
            Some(r) => format!("{r}\r\n> "),
            None => "> ".to_string(),
        };
        if stream.write_all(out.as_bytes()).is_err() || stream.flush().is_err() {
            return Ok(());
        }
    }
}

/// Accept a new client, do the handshake, and add it to the clients list.
/// New clients default to session 0, window 0.
fn accept_new_client(
    listener: &crate::ipc::ConnListener,
    sessions: &mut [Session],
    grid_rows: u16,
    grid_cols: u16,
    clients: &mut Vec<ClientConn>,
    peer_cache: Option<&crate::peers::PeerCache>,
) -> io::Result<()> {
    match listener.accept() {
        Ok(stream) => {
            let mut stream = passthrough_non_tcp(stream);
            let is_tcp = stream.is_tcp();
            // Sniff the first bytes before any TLS wrap so a ClientHello
            // (0x16) from a client that wants encryption is honoured even
            // when the peer IP is in safe_networks (plaintext otherwise OK).
            let sniffed = match sniff_prefix(&mut stream, std::time::Duration::from_secs(2)) {
                Ok(s) => s,
                Err(_) => return Ok(()),
            };
            let sniffed = if matches!(stream, crate::ipc::ConnStream::Tcp(_)) {
                match ipc::wrap_accepted_tcp_after_sniff(
                    stream,
                    sniffed,
                    crate::server::network(),
                    crate::server::tls_server_config(),
                ) {
                    Ok((s, prefix)) => {
                        stream = s;
                        prefix
                    }
                    Err(e) => {
                        let line = format!("{e}");
                        crate::log::warn(&format!("TCP accept: {line}"));
                        eprintln!("lrmux: {line}");
                        return Ok(());
                    }
                }
            } else {
                sniffed
            };
            // Binary client frames start with a u32-LE length under 16 MiB
            // (top byte always 0x00); anything else is the ASCII line
            // protocol (telnet/nc). After a TLS wrap, prefix is empty and
            // the first frame is read from the decrypted stream.
            if !sniffed.is_empty() && (sniffed.len() < 4 || sniffed[3] != 0) {
                return ascii_session(&mut stream, sniffed, sessions, clients, peer_cache);
            }
            // Bound the handshake read: a client that connects and stays
            // silent must not freeze the whole event loop.
            let first = if sniffed.is_empty() {
                stream.set_nonblocking(true).ok();
                let r = ipc::stream::decode_with_deadline(
                    &mut stream,
                    std::time::Duration::from_secs(2),
                    |r| proto::decode_client_hello(r),
                );
                let _ = stream.set_nonblocking(false);
                r
            } else {
                decode_client_prefixed(&mut stream, sniffed, std::time::Duration::from_secs(2))
            };
            let (attach, is_control, auth_token, hostname, client_range) = match first {
                Ok((
                    ClientMsg::Identify {
                        attach: a,
                        auth_token,
                        env,
                        ..
                    },
                    range,
                )) => {
                    // tmux `update-environment`: an interactive attach
                    // refreshes terminal-identity vars in the server's
                    // env, so panes spawned later inherit the freshest
                    // capabilities (e.g. a server started under an old
                    // terminal gains COLORTERM on the next attach).
                    if a {
                        apply_client_env(&env);
                    }
                    let hostname = env
                        .iter()
                        .find(|(k, _)| k == "HOSTNAME")
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default();
                    (a, false, auth_token, hostname, range)
                }
                Ok((
                    ClientMsg::IdentifyControl {
                        auth_token,
                        hostname,
                        attach,
                        ..
                    },
                    range,
                )) => (attach, true, auth_token, hostname, range),
                Ok((ClientMsg::ListSessions, _)) => {
                    // Lightweight query: respond with session list and close.
                    let list = build_session_list(sessions, clients);
                    let msg = proto::encode_server(&ServerMsg::SessionList {
                        sessions: list,
                        address: crate::server::server_address().to_string(),
                    });
                    let _ = proto::send(&mut stream, &msg);
                    return Ok(());
                }
                Ok((ClientMsg::KillServer, _)) => {
                    crate::log::info("KillServer received, shutting down");
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "KillServer",
                    ));
                }
                _ => {
                    let _ = proto::send(
                        &mut stream,
                        &proto::encode_server(&ServerMsg::Error {
                            msg: "expected Identify or ListSessions".into(),
                        }),
                    );
                    return Ok(());
                }
            };

            if !tcp_auth_ok(is_tcp, &auth_token) {
                let _ = proto::send(
                    &mut stream,
                    &proto::encode_server(&ServerMsg::Error {
                        msg: "authentication failed".into(),
                    }),
                );
                return Ok(());
            }

            let Some(negotiated) = negotiate_proto(&mut stream, client_range)? else {
                return Ok(());
            };

            // Send IdentifyAck with grid dimensions.
            let ours = proto::proto_range();
            let ack = proto::encode_server(&ServerMsg::IdentifyAck {
                rows: grid_rows,
                cols: grid_cols,
                version: crate::version::VERSION.to_string(),
                address: crate::server::server_address().to_string(),
                proto: negotiated,
                proto_min: ours.min,
                proto_max: ours.max,
            });
            if proto::send(&mut stream, &ack).is_err() {
                return Ok(());
            }

            // New client defaults to session 0, window 0.
            let session_idx = 0usize;
            let active = 0usize;
            // Viewing a window clears its unseen-activity marker.
            if attach
                && !is_control
                && session_idx < sessions.len()
                && active < sessions[session_idx].windows.len()
            {
                let _ = clear_window_activity(&mut sessions[session_idx], active);
            }
            let mut conn = ClientConn::new(stream, attach);
            conn.session_idx = session_idx;
            conn.active_window = active;
            conn.is_control = is_control;
            conn.hostname = hostname;
            conn.proto = negotiated;
            conn.arm_keepalive();
            crate::log::info(&format!(
                "client connected: session_idx={session_idx}, window={active}, proto=v{negotiated}, total clients={}",
                clients.len() + 1
            ));
            // Non-blocking from here on: sends go through the client's
            // outbuf so a stalled client can't freeze the event loop.
            let _ = conn.stream.set_nonblocking(true);
            clients.push(conn);
            let ci = clients.len() - 1;
            // Snapshot + status bar only for interactive TUI clients.
            // Control-mode (`-CC`) uses attach=true for session-list
            // accounting but speaks %notifications, not grid updates.
            // CLI commands (attach=false) only need the IdentifyAck.
            if attach && !is_control {
                if send_snapshot_to_client(&mut clients[ci], sessions).is_err() {
                    clients.remove(ci);
                    return Ok(());
                }
                send_status_bar_to_client(&mut clients[ci], sessions);
            }
            // Like real tmux -CC, emit the initial state right away —
            // silence after the DCS makes iTerm2 think tmux is hung.
            // Graphics reinject waits for capture-pane: identify-time OSC
            // is wiped when iTerm rebuilds the pane from the capture.
            if is_control {
                let ci = clients.len() - 1;
                send_control_initial_state(&mut clients[ci], sessions);
            }
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Find (session_idx, window_idx, pane_idx) for a pane id.
fn find_pane_by_id(sessions: &[Session], pane_id: u32) -> Option<(usize, usize, usize)> {
    for (si, s) in sessions.iter().enumerate() {
        for (wi, w) in s.windows.iter().enumerate() {
            if let Some(pi) = w.pane_index_by_id(pane_id) {
                return Some((si, wi, pi));
            }
        }
    }
    None
}

/// Apply an attached client's OSC 10/11 palette onto a pane.
fn seed_pane_palette(
    sessions: &mut [Session],
    session_idx: usize,
    window_idx: usize,
    pal: super::capture::TerminalPalette,
) {
    if session_idx >= sessions.len() || window_idx >= sessions[session_idx].windows.len() {
        return;
    }
    let pane = sessions[session_idx].windows[window_idx].pane_mut();
    if let Some(rgb) = pal.fg {
        pane.default_fg = Some(rgb);
    }
    if let Some(rgb) = pal.bg {
        pane.default_bg = Some(rgb);
    }
    // Cold-start race: the app's query may already be sitting in a Waiting
    // slot for a proxied answer — resolve it from the palette that just
    // landed so the reply isn't hostage to the client roundtrip.
    let _ = pane.resolve_waiting_from_palette(super::capture::TerminalPalette::default());
}

fn seed_client_focus_palette(sessions: &mut [Session], clients: &[ClientConn], client_idx: usize) {
    let Some(c) = clients.get(client_idx) else {
        return;
    };
    seed_pane_palette(sessions, c.session_idx, c.active_window, c.palette);
}

/// Error text for a CaptureWindow session lookup miss, listing the
/// sessions that do exist and suggesting a close name when one matches.
fn no_session_error(session: &Option<String>, sessions: &[Session]) -> String {
    let avail = session_names(sessions);
    let mut msg = match session {
        Some(name) => format!(
            "no session '{name}' on server '{}' (sessions: {avail})",
            crate::server::server_name()
        ),
        None => format!("server '{}' has no sessions", crate::server::server_name()),
    };
    if let Some(name) = session
        && let Some(guess) = closest_name(name, sessions.iter().map(|s| s.name.as_str()))
    {
        msg.push_str(&format!(" — did you mean '{guess}'?"));
    }
    msg
}

fn session_names(sessions: &[Session]) -> String {
    if sessions.is_empty() {
        return "none".to_string();
    }
    sessions
        .iter()
        .map(|s| s.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn session_window_names(session: &Session) -> String {
    session
        .windows
        .iter()
        .enumerate()
        .map(|(i, w)| format!("{i}:{}", w.name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolve a CLI capture/send target to `(session, window, pane)`.
///
/// `%pane` and `@window` are stable ids and win over the positional
/// `window` index. A missing id is an error — it does not fall through
/// to an index. `@window` uses that window's active pane unless `%pane`
/// is also set.
fn resolve_pane_cli(
    sessions: &[Session],
    active_window: usize,
    session: &Option<String>,
    window: Option<u8>,
    window_id: Option<u32>,
    pane_id: Option<u32>,
) -> Result<(usize, usize, usize), String> {
    if let Some(pid) = pane_id {
        let Some((si, wi, pi)) = find_pane_by_id(sessions, pid) else {
            return Err(format!("no pane %{pid}"));
        };
        if let Some(name) = session
            && sessions[si].name != *name
            && sessions[si].id_str() != *name
        {
            return Err(format!(
                "pane %{pid} is not in session '{name}' (it is in '{}')",
                sessions[si].name
            ));
        }
        if let Some(wid) = window_id
            && sessions[si].windows[wi].id != wid
        {
            return Err(format!("pane %{pid} is not in window @{wid}"));
        }
        return Ok((si, wi, pi));
    }
    if let Some(wid) = window_id {
        for (si, sess) in sessions.iter().enumerate() {
            if let Some(wi) = sess.windows.iter().position(|w| w.id == wid) {
                if let Some(name) = session
                    && sess.name != *name
                    && sess.id_str() != *name
                {
                    return Err(format!(
                        "window @{wid} is not in session '{name}' (it is in '{}')",
                        sess.name
                    ));
                }
                let pi = sess.windows[wi]
                    .active_pane
                    .min(sess.windows[wi].panes.len().saturating_sub(1));
                return Ok((si, wi, pi));
            }
        }
        return Err(format!("no window @{wid}"));
    }
    let si = match find_session(sessions, session).filter(|&i| i < sessions.len()) {
        Some(i) => i,
        None => return Err(no_session_error(session, sessions)),
    };
    let wi = match window {
        Some(w) => w as usize,
        None => active_window,
    };
    let sess = &sessions[si];
    if wi >= sess.windows.len() {
        return Err(format!(
            "session '{}' has no window {}; windows: {}",
            sess.name,
            wi,
            session_window_names(sess)
        ));
    }
    let pi = sess.windows[wi]
        .active_pane
        .min(sess.windows[wi].panes.len().saturating_sub(1));
    Ok((si, wi, pi))
}

/// Build the ordered session/window/pane tree for `list-windows`.
fn build_window_tree(
    sessions: &[Session],
    clients: &[ClientConn],
    filter: &Option<String>,
) -> Result<Vec<proto::WindowTreeSession>, String> {
    let indexes = list_window_sessions(sessions, filter)?;
    let mut out = Vec::with_capacity(indexes.len());
    for si in indexes {
        let sess = &sessions[si];
        let mut windows = Vec::with_capacity(sess.windows.len());
        for (wi, window) in sess.windows.iter().enumerate() {
            let viewed = clients
                .iter()
                .any(|c| c.attach && !c.is_control && c.session_idx == si && c.active_window == wi);
            let mut panes = Vec::with_capacity(window.panes.len());
            for (pi, pane) in window.panes.iter().enumerate() {
                let command = if pane.exited {
                    "exited".to_string()
                } else {
                    crate::pty::pty_foreground_command(pane.pty_fd()).unwrap_or_default()
                };
                panes.push(proto::WindowTreePane {
                    id: pane.id,
                    index: pi as u16,
                    cols: pane.cols,
                    rows: pane.rows,
                    active: pi == window.active_pane,
                    exited: pane.exited,
                    command,
                });
            }
            windows.push(proto::WindowTreeWindow {
                id: window.id,
                index: wi as u16,
                name: window.name.clone(),
                cols: window.cols,
                rows: window.rows,
                zoomed: window.zoomed,
                activity: window.activity,
                viewed,
                panes,
            });
        }
        out.push(proto::WindowTreeSession {
            id: sess.id,
            name: sess.name.clone(),
            windows,
        });
    }
    Ok(out)
}

fn list_window_sessions(
    sessions: &[Session],
    filter: &Option<String>,
) -> Result<Vec<usize>, String> {
    let Some(spec) = filter.as_deref().filter(|s| !s.is_empty()) else {
        return Ok((0..sessions.len()).collect());
    };
    if let Some(pid) = spec.strip_prefix('%').and_then(|s| s.parse::<u32>().ok()) {
        return find_pane_by_id(sessions, pid)
            .map(|(si, _, _)| vec![si])
            .ok_or_else(|| format!("no pane %{pid}"));
    }
    if let Some(wid) = spec.strip_prefix('@').and_then(|s| s.parse::<u32>().ok()) {
        for (si, sess) in sessions.iter().enumerate() {
            if sess.windows.iter().any(|w| w.id == wid) {
                return Ok(vec![si]);
            }
        }
        return Err(format!("no window @{wid}"));
    }
    find_session(sessions, &Some(spec.to_string()))
        .filter(|&i| i < sessions.len())
        .map(|si| vec![si])
        .ok_or_else(|| no_session_error(&Some(spec.to_string()), sessions))
}

/// Resolve a SendKeys target and write the keys (translated for the
/// pane's cursor-key mode) to the pane's PTY. Returns `(ok, reason)`
/// for the `SendKeysAck` reply — `ok=false` covers unknown session,
/// window index out of range, and PTY write failure.
fn handle_send_keys(
    sessions: &mut [Session],
    active_window: usize,
    session: &Option<String>,
    window: Option<u8>,
    window_id: Option<u32>,
    pane_id: Option<u32>,
    keys: &[u8],
) -> (bool, String) {
    let (si, wi, pi) =
        match resolve_pane_cli(sessions, active_window, session, window, window_id, pane_id) {
            Ok(t) => t,
            Err(e) => return (false, e),
        };
    let sess = &mut sessions[si];
    let n = keys.len();
    let pane = &mut sess.windows[wi].panes[pi];
    let pane_label = pane.id_str();
    match deliver_keys(pane, keys) {
        Ok(()) => (
            true,
            format!(
                "wrote {n} bytes to session '{}' window {wi} pane {pane_label}",
                sess.name
            ),
        ),
        Err(e) => (false, format!("pty write failed: {e}")),
    }
}

/// Resolve a SendEvent target, encode each event and write the bytes to
/// the pane's PTY. Mouse reports are encoded in the pane's negotiated
/// format (X10/UTF-8/SGR) — a pane that never enabled mouse tracking gets
/// SGR-encoded bytes anyway, so a debugger can inject events blindly.
/// x/y == 0 means "the pane's current cursor cell".
fn handle_send_event(
    sessions: &mut [Session],
    active_window: usize,
    session: &Option<String>,
    window: Option<u8>,
    window_id: Option<u32>,
    pane_id: Option<u32>,
    events: &[proto::InputEvent],
) -> (bool, String) {
    if events.is_empty() {
        return (false, "no events".into());
    }
    let (si, wi, pi) =
        match resolve_pane_cli(sessions, active_window, session, window, window_id, pane_id) {
            Ok(t) => t,
            Err(e) => return (false, e),
        };
    let pane = &mut sessions[si].windows[wi].panes[pi];
    let data = match encode_input_events(pane, events) {
        Ok(d) => d,
        Err(e) => return (false, e),
    };
    match pane.write_input(&data) {
        Ok(()) => {
            let mut reason = format!(
                "sent {} event(s) ({} bytes) to pane {}",
                events.len(),
                data.len(),
                pane.id_str()
            );
            let has_mouse = events.iter().any(|e| e.kind == proto::EV_MOUSE);
            if has_mouse && !pane.grid.wants_mouse() {
                reason.push_str(" — warning: pane has not enabled mouse tracking");
            }
            (true, reason)
        }
        Err(e) => (false, format!("pty write failed: {e}")),
    }
}

/// Encode a SendEvent list into bytes for a pane: mouse reports in the
/// pane's negotiated format (SGR when none was negotiated), focus reports
/// as raw CSI sequences. x/y == 0 resolve to the pane's cursor cell.
fn encode_input_events(
    pane: &crate::server::pane::Pane,
    events: &[proto::InputEvent],
) -> Result<Vec<u8>, String> {
    let fmt = if pane.grid.mouse_tracking == 0 {
        6
    } else {
        pane.grid.mouse_fmt
    };
    let (cur_x, cur_y) = (
        pane.grid.cursor_col as u16 + 1,
        pane.grid.cursor_row as u16 + 1,
    );
    let mut data = Vec::new();
    for ev in events {
        match ev.kind {
            proto::EV_MOUSE => {
                let report = crate::client::mouse::Event {
                    cb: ev.cb,
                    x: if ev.x == 0 { cur_x } else { ev.x },
                    y: if ev.y == 0 { cur_y } else { ev.y },
                    release: ev.release,
                };
                data.extend_from_slice(&crate::client::mouse::encode_report(fmt, &report));
            }
            proto::EV_FOCUS_IN => data.extend_from_slice(b"\x1b[I"),
            proto::EV_FOCUS_OUT => data.extend_from_slice(b"\x1b[O"),
            other => return Err(format!("unknown event kind {other}")),
        }
    }
    Ok(data)
}

/// Closest candidate by edit distance; also accepts a prefix match so
/// e.g. `web` suggests `web-server`.
fn closest_name<'a>(want: &str, candidates: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let mut best: Option<(&'a str, usize)> = None;
    for c in candidates {
        let prefix = want.len() >= 3 && (c.starts_with(want) || want.starts_with(c));
        let d = if prefix {
            want.len().abs_diff(c.len())
        } else {
            edit_distance(want, c)
        };
        let acceptable = d <= 3 || prefix;
        if acceptable && best.is_none_or(|(_, bd)| d < bd) {
            best = Some((c, d));
        }
    }
    best.map(|(c, _)| c)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push(
                (prev[j] + usize::from(ca != *cb))
                    .min(prev[j + 1] + 1)
                    .min(cur[j] + 1),
            );
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Palette for HTML capture: pane cache, then viewers of that window, then
/// any attached client, then an explicit override from the request.
fn resolve_capture_palette(
    sessions: &[Session],
    clients: &[ClientConn],
    session_idx: usize,
    window_idx: usize,
    pane_idx: usize,
    term_fg: Option<(u8, u8, u8)>,
    term_bg: Option<(u8, u8, u8)>,
) -> super::capture::TerminalPalette {
    let mut pal = sessions
        .get(session_idx)
        .and_then(|s| s.windows.get(window_idx))
        .and_then(|w| w.panes.get(pane_idx))
        .map(|p| p.terminal_palette())
        .unwrap_or_default();
    for c in clients {
        if c.attach
            && !c.is_control
            && c.session_idx == session_idx
            && c.active_window == window_idx
        {
            pal = pal.merge(c.palette);
        }
    }
    for c in clients {
        if (c.attach || c.is_control) && (c.palette.fg.is_some() || c.palette.bg.is_some()) {
            pal = pal.merge(c.palette);
        }
    }
    pal.merge(super::capture::TerminalPalette {
        fg: term_fg,
        bg: term_bg,
    })
}

/// Ask an attached client to query its real TTY for OSC 10/11.
/// Prefer a viewer of this window; fall back to any attached client
/// (including control-mode) so we still answer when `active_window` is
/// briefly wrong or the only client is `-CC`. Leaving these unanswered
/// triggers vim E1568 and wrong `background` / colorscheme detection.
fn proxy_osc_color_query(
    clients: &mut [ClientConn],
    session_idx: usize,
    window_idx: usize,
    pane_id: u32,
    query: &crate::vt::OscColorQuery,
) -> bool {
    let msg = proto::encode_server(&ServerMsg::TermOscQuery {
        pane_id,
        code: query.code,
        bell_terminated: query.bell_terminated,
    });
    // Pass 1: interactive client viewing this window.
    for c in clients.iter_mut() {
        if c.attach
            && !c.is_control
            && c.session_idx == session_idx
            && c.active_window == window_idx
            && client_send(c, &msg)
        {
            return true;
        }
    }
    // Pass 2: any interactive attached client (same outer palette for a
    // local tty client; better than silence).
    for c in clients.iter_mut() {
        if c.attach && !c.is_control && client_send(c, &msg) {
            return true;
        }
    }
    // Pass 3: control-mode clients — may still have a usable /dev/tty or
    // stdout connected to iTerm.
    for c in clients.iter_mut() {
        if c.attach && c.is_control && client_send(c, &msg) {
            return true;
        }
    }
    crate::log::info(&format!(
        "OSC {} query from pane %{pane_id}: no client to proxy to",
        query.code
    ));
    false
}

/// Send dirty rows + cursor to clients viewing a specific window in a specific session.
/// Ship Kitty graphics events to interactive viewers (proto ≥ GRAPHICS).
/// Returns `true` when the keystroke stamp was attached to a successful
/// Transmit/OSC and the caller should [`Pane::clear_input_to_gfx`].
fn send_graphics_to_window_viewers(
    clients: &mut Vec<ClientConn>,
    session_idx: usize,
    window_idx: usize,
    pane: &crate::server::pane::Pane,
    events: &[crate::graphics::GraphicsEvent],
    ingest: std::time::Duration,
    input_to_gfx_ms: Option<f64>,
) -> io::Result<bool> {
    if events.is_empty() {
        return Ok(false);
    }
    let pane_id = pane.id;
    let ingest_ms = crate::graphics::timing::duration_ms(ingest);
    // Belt-and-suspenders with pane::take_graphics_events coalescing.
    let events = coalesce_transmit_events(events);
    let mut consumed_input = false;
    for ev in &events {
        match ev {
            crate::graphics::GraphicsEvent::Transmit {
                image_id,
                width,
                height,
                format,
                zlib,
                data,
                place_cols,
                place_rows,
                need_placeholders: _,
            } => {
                if data.is_empty() && *width == 0 {
                    // Placement-only — clients already have the blob.
                    continue;
                }
                let fp = crate::graphics::store::image_fingerprint(
                    *width, *height, *format, *zlib, data,
                );
                let enc_t0 = std::time::Instant::now();
                let (wire_zlib, wire_data) =
                    crate::graphics::compress::maybe_zlib_for_wire(*format, *zlib, data);
                let msg = proto::encode_server(&ServerMsg::GraphicsTransmit {
                    pane_id,
                    image_id: *image_id,
                    width: *width,
                    height: *height,
                    format: *format,
                    zlib: wire_zlib,
                    place_cols: place_cols.unwrap_or(0),
                    place_rows: place_rows.unwrap_or(0),
                    data: wire_data,
                });
                let encode_ms = crate::graphics::timing::duration_ms(enc_t0.elapsed());
                let place_c = place_cols.unwrap_or(0);
                let place_r = place_rows.unwrap_or(0);
                // -CC / iTerm: OSC 1337 (Kitty APC never paints in the
                // control-mode emulator). Native PNG/JPEG as-is; raw
                // RGB/RGBA (TB) re-encoded per `behavior.cc_raw_images`.
                let cc_mode = crate::config::cc_raw_images();
                let cc_rate_limit = *format == 24 || *format == 32 || data.len() >= GFX_HUGE;
                let cc_needs_paint = clients.iter().any(|c| {
                    c.is_control
                        && c.graphics_sent.get(image_id) != Some(&fp)
                        && !(cc_rate_limit
                            && c.cc_gfx_last_emit
                                .is_some_and(|t| t.elapsed() < CC_RAW_MIN_EMIT_INTERVAL))
                });
                if cc_needs_paint {
                    if let Some((seq, kind)) = crate::graphics::cc_encode::iterm2_seq_for_cc(
                        place_c.max(1),
                        place_r.max(1),
                        *width,
                        *height,
                        *format,
                        *zlib,
                        data,
                        cc_mode,
                    ) {
                        let kind_note = match kind {
                            crate::graphics::cc_encode::CcEncodeKind::Jpeg { width, height }
                            | crate::graphics::cc_encode::CcEncodeKind::Png { width, height } => {
                                format!(" ({} {width}x{height})", kind.label())
                            }
                            crate::graphics::cc_encode::CcEncodeKind::Native => String::new(),
                        };
                        // Mirror grid scroll then CUP onto the placeholder.
                        // Full-screen TB must not CSI S (black flash); small
                        // icat images still need it to avoid bottom stacking.
                        let mut cc_seq = Vec::with_capacity(seq.len() + 32);
                        let place = pane.recent_placement(*image_id);
                        if let Some(p) = place
                            && p.scrolls_before > 0
                        {
                            let pane_rows = pane.rows.max(1) as usize;
                            let is_fullscreen = p.rows >= pane_rows;
                            if !is_fullscreen {
                                let _ = write!(cc_seq, "\x1b[{}S", p.scrolls_before);
                            }
                        }
                        if let Some((row, col)) = pane.placeholder_origin(*image_id) {
                            let _ = write!(
                                cc_seq,
                                "\x1b[{};{}H",
                                row.saturating_add(1),
                                col.saturating_add(1)
                            );
                        } else if let Some(p) = place {
                            if p.rows > 0 {
                                let _ = write!(cc_seq, "\x1b[{}A", p.rows);
                            }
                            let _ = write!(cc_seq, "\x1b[{}G", p.start_col.saturating_add(1));
                        } else if place_r > 0 {
                            let _ = write!(cc_seq, "\x1b[{}A", place_r);
                        }
                        cc_seq.extend_from_slice(&seq);
                        let sent = forward_cc_graphics_to_control_clients(
                            clients,
                            pane_id,
                            *image_id,
                            fp,
                            &cc_seq,
                            cc_rate_limit,
                        );
                        if sent > 0 {
                            crate::log::info(&format!(
                                "cc gfx pane=%{pane_id} id={} {} → OSC 1337{kind_note}",
                                image_id,
                                crate::graphics::timing::fmt_bytes(data.len()),
                            ));
                            crate::graphics::timing::record_server(
                                crate::graphics::timing::ServerRecord {
                                    image_id: *image_id,
                                    bytes: data.len(),
                                    zlib: *zlib,
                                    place_cols: place_c,
                                    place_rows: place_r,
                                    ingest_ms,
                                    encode_ms: 0.0,
                                    out_ms: 0.0,
                                    dropped: false,
                                    input_to_gfx_ms,
                                },
                            );
                            if input_to_gfx_ms.is_some() {
                                consumed_input = true;
                            }
                        }
                    } else if clients.iter().any(|c| c.is_control) {
                        crate::log::info(&format!(
                            "cc gfx pane=%{pane_id} id={} {} skipped (need PNG/JPEG ≤1.5MiB or cc_raw_images={:?})",
                            image_id,
                            crate::graphics::timing::fmt_bytes(data.len()),
                            cc_mode,
                        ));
                        crate::graphics::timing::record_drop_input(
                            "server",
                            *image_id,
                            data.len(),
                            "cc-not-iterm-png",
                            input_to_gfx_ms,
                        );
                    }
                }
                // TUI viewers: pull/credit only (graphics branch never shipped
                // push-to-all). -CC already handled via OSC 1337 above.
                // Stamp stays until a successful send; drops still log it.
                let mut i = 0;
                let mut stamped = !consumed_input;
                while i < clients.len() {
                    if clients[i].session_idx == session_idx
                        && clients[i].active_window == window_idx
                        && !clients[i].is_control
                        && clients[i].proto >= proto::PROTO_GRAPHICS_PULL
                    {
                        let sample = if stamped { input_to_gfx_ms } else { None };
                        let (result, used) = deliver_graphics_pull(
                            &mut clients[i],
                            pane_id,
                            *image_id,
                            *width,
                            *height,
                            *format,
                            wire_zlib,
                            place_c,
                            place_r,
                            // Pace/drop accounting uses uncompressed size so a
                            // zlib'd 0.1 MiB wire frame still counts as "huge".
                            data,
                            fp,
                            &msg,
                            ingest_ms,
                            encode_ms,
                            sample,
                        );
                        if used {
                            consumed_input = true;
                            stamped = false;
                        }
                        if result == DroppableSend::Dead {
                            clients.remove(i);
                            continue;
                        }
                    }
                    i += 1;
                }
            }
            crate::graphics::GraphicsEvent::Delete { image_id } => {
                let msg = proto::encode_server(&ServerMsg::GraphicsDelete {
                    pane_id,
                    image_id: *image_id,
                });
                let del = crate::graphics::placeholder::emit_delete(*image_id);
                forward_output_to_control_clients(clients, pane_id, &del);
                let mut i = 0;
                while i < clients.len() {
                    if clients[i].is_control {
                        clients[i].graphics_sent.remove(image_id);
                    } else if clients[i].session_idx == session_idx
                        && clients[i].active_window == window_idx
                        && clients[i].proto >= proto::PROTO_GRAPHICS
                    {
                        clients[i].graphics_sent.remove(image_id);
                        if client_send_droppable(&mut clients[i], &msg) == DroppableSend::Dead {
                            clients.remove(i);
                            continue;
                        }
                    }
                    i += 1;
                }
            }
            crate::graphics::GraphicsEvent::QueryReply { .. } => {}
        }
    }
    Ok(consumed_input)
}

/// Pull/credit delivery for one TUI client.
///
/// Modest frames: credit + socket room, client `GraphicsWant` returns credit.
/// Huge frames (≥[`GFX_HUGE`]): pace on socket room only — waiting for Want
/// after the client read+emit serialized each 15 MiB blob to ~2 fps. POLLOUT
/// drains `gfx_in_flight` and pulls the next coalesced Ready blob.
#[allow(clippy::too_many_arguments)]
/// Second return value is `true` when `input_to_gfx_ms` was logged on a
/// successful Transmit (caller should clear the pane stamp).
fn deliver_graphics_pull(
    client: &mut ClientConn,
    pane_id: u32,
    image_id: u32,
    width: u32,
    height: u32,
    format: u8,
    zlib: bool,
    place_cols: u32,
    place_rows: u32,
    data: &[u8],
    fp: u64,
    transmit_msg: &[u8],
    ingest_ms: f64,
    encode_ms: f64,
    input_to_gfx_ms: Option<f64>,
) -> (DroppableSend, bool) {
    if client.graphics_sent.get(&image_id) == Some(&fp) {
        return (DroppableSend::Sent { flush_ms: 0 }, false);
    }
    let already_pending = client.gfx_pending == Some((pane_id, image_id, fp));
    // Pace on *uncompressed* size: after zlib a TB frame is ~0.1 MiB on the
    // wire but still one logical frame — don't Want-serialize or flood.
    let content_huge = data.len() >= GFX_HUGE;
    let can_send = if content_huge {
        client.outbuf.len() <= GFX_OUTBUF_BUSY && client.gfx_in_flight == 0
    } else {
        client.gfx_has_credit() && client.gfx_socket_ready_for(transmit_msg.len())
    };
    if can_send {
        match client_send_droppable(client, transmit_msg) {
            DroppableSend::Sent { flush_ms } => {
                client.graphics_sent.insert(image_id, fp);
                // Mark draining so suppress skips snapshot thrash. Cleared on
                // POLLOUT when outbuf is idle (Want also saturating-subs).
                client.gfx_in_flight = 1;
                if client.gfx_pending == Some((pane_id, image_id, fp)) {
                    client.gfx_pending = None;
                }
                crate::graphics::timing::record_server(crate::graphics::timing::ServerRecord {
                    image_id,
                    // Wire size (post-zlib) so timing reflects what we shipped.
                    bytes: transmit_msg.len(),
                    zlib,
                    place_cols,
                    place_rows,
                    ingest_ms,
                    encode_ms,
                    out_ms: flush_ms as f64,
                    dropped: false,
                    input_to_gfx_ms,
                });
                (DroppableSend::Sent { flush_ms }, input_to_gfx_ms.is_some())
            }
            DroppableSend::DroppedBusy | DroppableSend::DroppedCap => {
                client.graphics_retry = true;
                offer_graphics_ready(
                    client,
                    pane_id,
                    image_id,
                    width,
                    height,
                    format,
                    zlib,
                    place_cols,
                    place_rows,
                    data.len() as u32,
                    fp,
                );
                if !already_pending {
                    crate::graphics::timing::record_drop_input(
                        "server",
                        image_id,
                        data.len(),
                        "pull-busy",
                        input_to_gfx_ms,
                    );
                }
                (DroppableSend::DroppedBusy, false)
            }
            DroppableSend::Dead => (DroppableSend::Dead, false),
        }
    } else {
        if content_huge && (client.outbuf.len() > GFX_OUTBUF_BUSY || client.gfx_in_flight > 0) {
            client.graphics_retry = true;
        }
        offer_graphics_ready(
            client,
            pane_id,
            image_id,
            width,
            height,
            format,
            zlib,
            place_cols,
            place_rows,
            data.len() as u32,
            fp,
        );
        if !already_pending {
            let reason = if content_huge
                && (client.outbuf.len() > GFX_OUTBUF_BUSY || client.gfx_in_flight > 0)
            {
                "pull-busy"
            } else if !client.gfx_has_credit() {
                "pull-no-credit"
            } else {
                "pull-busy"
            };
            crate::graphics::timing::record_drop_input(
                "server",
                image_id,
                data.len(),
                reason,
                input_to_gfx_ms,
            );
        }
        (DroppableSend::DroppedBusy, false)
    }
}

#[allow(clippy::too_many_arguments)]
fn offer_graphics_ready(
    client: &mut ClientConn,
    pane_id: u32,
    image_id: u32,
    width: u32,
    height: u32,
    format: u8,
    zlib: bool,
    place_cols: u32,
    place_rows: u32,
    bytes: u32,
    fp: u64,
) {
    if client.gfx_pending == Some((pane_id, image_id, fp)) {
        return; // already told the client about this exact blob
    }
    let msg = proto::encode_server(&ServerMsg::GraphicsReady {
        pane_id,
        image_id,
        width,
        height,
        format,
        zlib,
        place_cols,
        place_rows,
        bytes,
        fingerprint: fp,
    });
    if !client_send(client, &msg) {
        return;
    }
    client.gfx_pending = Some((pane_id, image_id, fp));
}

/// Client returned credit — maybe ship the pending / requested blob.
fn handle_graphics_want(
    clients: &mut [ClientConn],
    client_idx: usize,
    sessions: &mut [Session],
    pane_id: u32,
    image_id: u32,
) {
    if client_idx >= clients.len() || !clients[client_idx].gfx_pull() {
        return;
    }
    clients[client_idx].gfx_in_flight = clients[client_idx].gfx_in_flight.saturating_sub(1);
    if !clients[client_idx].gfx_has_credit() {
        return;
    }
    let Some((si, wi, pi)) = find_pane_by_id(sessions, pane_id) else {
        return;
    };
    if clients[client_idx].session_idx != si || clients[client_idx].active_window != wi {
        return;
    }
    // TB's steady state ships almost every frame here (PTY path often
    // pull-busy → Ready → Want). Peek the keystroke stamp so input_to_gfx
    // still shows under continuous animation.
    let input_to_gfx_ms = sessions[si].windows[wi].panes[pi].peek_input_to_gfx_ms();
    let pane = &sessions[si].windows[wi].panes[pi];
    let id = if image_id != 0 {
        image_id
    } else if let Some((_, id, _)) = clients[client_idx].gfx_pending {
        id
    } else {
        // Latest referenced image on the grid.
        pane.referenced_image_ids()
            .into_iter()
            .next_back()
            .unwrap_or(0)
    };
    if id == 0 {
        return;
    }
    let Some(img) = pane.images.get(id) else {
        return;
    };
    if img.data.is_empty() {
        return;
    }
    let fp = crate::graphics::store::image_fingerprint(
        img.width, img.height, img.format, img.zlib, &img.data,
    );
    if clients[client_idx].graphics_sent.get(&id) == Some(&fp) {
        clients[client_idx].gfx_pending = None;
        return;
    }
    let place_c = img.place_cols.unwrap_or(0);
    let place_r = img.place_rows.unwrap_or(0);
    let enc_t0 = std::time::Instant::now();
    let (wire_zlib, wire_data) =
        crate::graphics::compress::maybe_zlib_for_wire(img.format, img.zlib, &img.data);
    let msg = proto::encode_server(&ServerMsg::GraphicsTransmit {
        pane_id,
        image_id: id,
        width: img.width,
        height: img.height,
        format: img.format,
        zlib: wire_zlib,
        place_cols: place_c,
        place_rows: place_r,
        data: wire_data,
    });
    let encode_ms = crate::graphics::timing::duration_ms(enc_t0.elapsed());
    let (_result, consumed) = deliver_graphics_pull(
        &mut clients[client_idx],
        pane_id,
        id,
        img.width,
        img.height,
        img.format,
        wire_zlib,
        place_c,
        place_r,
        &img.data,
        fp,
        &msg,
        0.0,
        encode_ms,
        input_to_gfx_ms,
    );
    if consumed {
        sessions[si].windows[wi].panes[pi].clear_input_to_gfx();
    }
}

/// Drop superseded blob transmits (same image id) so we only ship the latest.
fn coalesce_transmit_events(
    events: &[crate::graphics::GraphicsEvent],
) -> Vec<crate::graphics::GraphicsEvent> {
    use crate::graphics::GraphicsEvent;
    use std::collections::HashSet;
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(events.len());
    for ev in events.iter().rev() {
        match ev {
            GraphicsEvent::Transmit { image_id, data, .. } if !data.is_empty() => {
                if seen.insert(*image_id) {
                    out.push(ev.clone());
                } else {
                    crate::graphics::timing::record_drop(
                        "server",
                        *image_id,
                        data.len(),
                        "coalesce-send",
                    );
                }
            }
            _ => out.push(ev.clone()),
        }
    }
    out.reverse();
    out
}

/// Retransmit images referenced by the pane grid (attach / Refresh / reconnect).
fn retransmit_pane_graphics(
    clients: &mut [ClientConn],
    client_idx: usize,
    pane: &crate::server::pane::Pane,
) {
    if client_idx >= clients.len() || !clients[client_idx].gfx_pull() {
        return;
    }
    // Newest first: only the latest TB frame matters under credit=1.
    let mut ids = pane.referenced_image_ids();
    ids.reverse();
    for id in ids {
        let Some(img) = pane.images.get(id) else {
            continue;
        };
        if img.data.is_empty() {
            continue;
        }
        let fp = crate::graphics::store::image_fingerprint(
            img.width, img.height, img.format, img.zlib, &img.data,
        );
        if clients[client_idx].graphics_sent.get(&id) == Some(&fp) {
            continue;
        }
        let place_c = img.place_cols.unwrap_or(0);
        let place_r = img.place_rows.unwrap_or(0);
        let (wire_zlib, wire_data) =
            crate::graphics::compress::maybe_zlib_for_wire(img.format, img.zlib, &img.data);
        let msg = proto::encode_server(&ServerMsg::GraphicsTransmit {
            pane_id: pane.id,
            image_id: id,
            width: img.width,
            height: img.height,
            format: img.format,
            zlib: wire_zlib,
            place_cols: place_c,
            place_rows: place_r,
            data: wire_data,
        });
        let (result, _) = deliver_graphics_pull(
            &mut clients[client_idx],
            pane.id,
            id,
            img.width,
            img.height,
            img.format,
            wire_zlib,
            place_c,
            place_r,
            &img.data,
            fp,
            &msg,
            0.0,
            0.0,
            None,
        );
        // One in-flight (or Ready) is enough — Want will pull the rest.
        if matches!(
            result,
            DroppableSend::Sent { .. } | DroppableSend::DroppedBusy | DroppableSend::DroppedCap
        ) {
            break;
        }
    }
}

fn send_grid_update_to_window_viewers(
    clients: &mut Vec<ClientConn>,
    session_idx: usize,
    window_idx: usize,
    pane: &mut crate::server::pane::Pane,
) -> io::Result<()> {
    // Take pending scrollback rows and send them first. Chunk them — a
    // burst that scrolls thousands of lines at once would otherwise build
    // a single frame larger than the client outbuf cap and get the client
    // disconnected.
    let pane_id = pane.id;
    let scrolled = pane.take_pending_scrollback();
    for chunk in scrolled.chunks(500) {
        let sb_msg = proto::encode_server(&ServerMsg::ScrollbackUpdate {
            rows: chunk.to_vec(),
            replay: false,
            pane_id: Some(pane_id),
        });
        let mut i = 0;
        while i < clients.len() {
            if clients[i].session_idx == session_idx
                && clients[i].active_window == window_idx
                && !clients[i].is_control
            {
                if clients[i].suppressed || clients[i].outbuf.len() > CLIENT_SUPPRESS_HIGH {
                    // Behind: skip incr. Pull/graphics clients never arm
                    // suppress→snapshot (15 MiB frames + GridSnapshot's
                    // client `\x1b[2J` were a multi-second FPS killer).
                    if !clients[i].gfx_pull() {
                        clients[i].suppressed = true;
                    }
                } else if !client_send(&mut clients[i], &sb_msg) {
                    clients.remove(i);
                    continue;
                }
            }
            i += 1;
        }
    }

    let dirty = pane.take_dirty_rows();
    let (cursor_row, cursor_col, cursor_visible) = pane.cursor();
    let mouse_flags = pane.grid.mouse_flags();
    // Always send a GridUpdate when the PTY produced output, even if no
    // rows are dirty. The cursor may have moved (e.g., shell echoing a space
    // to an already-blank cell, or cursor-positioning escape sequences).
    // Without this, the client's cursor would not update until the next
    // dirty row — making it look like keypresses are ignored.
    // Encode per-client so proto < GRAPHICS gets cells without mark trailers.
    let mut i = 0;
    while i < clients.len() {
        if clients[i].session_idx == session_idx
            && clients[i].active_window == window_idx
            && !clients[i].is_control
        {
            if clients[i].suppressed || clients[i].outbuf.len() > CLIENT_SUPPRESS_HIGH {
                if !clients[i].gfx_pull() {
                    clients[i].suppressed = true;
                }
                i += 1;
            } else {
                let proto_v = clients[i].proto;
                let msg = proto::with_cell_marks(proto_v, || {
                    proto::encode_server(&ServerMsg::GridUpdate {
                        dirty: dirty.clone(),
                        cursor_row,
                        cursor_col,
                        cursor_visible,
                        mouse_flags,
                        pane_id: Some(pane_id),
                    })
                });
                if !client_send(&mut clients[i], &msg) {
                    clients.remove(i);
                } else {
                    i += 1;
                }
            }
        } else {
            i += 1;
        }
    }
    Ok(())
}

/// Broadcast a raw encoded message to all clients. Removes clients that fail.
fn broadcast_to_all(clients: &mut Vec<ClientConn>, msg: &[u8]) {
    let mut i = 0;
    while i < clients.len() {
        if !client_send(&mut clients[i], msg) {
            clients.remove(i);
        } else {
            i += 1;
        }
    }
}

/// Send a GridUpdate message to a single client (used during handshake).
fn send_grid_update<W: Write>(
    writer: &mut W,
    pane: &mut crate::server::pane::Pane,
) -> io::Result<()> {
    let dirty = pane.take_dirty_rows();
    if dirty.is_empty() {
        return Ok(());
    }
    let (cursor_row, cursor_col, cursor_visible) = pane.cursor();
    let msg = proto::encode_server(&ServerMsg::GridUpdate {
        dirty,
        cursor_row,
        cursor_col,
        cursor_visible,
        mouse_flags: pane.grid.mouse_flags(),
        pane_id: Some(pane.id),
    });
    proto::send(writer, &msg)
}

/// Trailing stable ids on SendKeys/SendEvent: flags then optional u32s.
fn decode_legacy_stable_ids(data: &[u8]) -> io::Result<(Option<u32>, Option<u32>)> {
    if data.is_empty() {
        return Ok((None, None));
    }
    let flags = data[0];
    let mut off = 1usize;
    let take = |off: &mut usize| -> io::Result<u32> {
        if data.len() < *off + 4 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "stable id truncated",
            ));
        }
        let id = u32::from_le_bytes([data[*off], data[*off + 1], data[*off + 2], data[*off + 3]]);
        *off += 4;
        Ok(id)
    };
    let window_id = if flags & 0x01 != 0 {
        Some(take(&mut off)?)
    } else {
        None
    };
    let pane_id = if flags & 0x02 != 0 {
        Some(take(&mut off)?)
    } else {
        None
    };
    Ok((window_id, pane_id))
}

/// Try to parse a complete frame from the buffer.
fn try_parse_frame(buf: &mut Vec<u8>) -> io::Result<Option<ClientMsg>> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let frame: Vec<u8> = buf.drain(..4 + len).collect();
    let payload = &frame[4..];
    if payload.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty frame payload",
        ));
    }
    let msg_type = payload[0];
    let data = &payload[1..];
    let msg = match msg_type {
        0x01 => {
            if data.len() < 4 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Identify needs 4 bytes",
                ));
            }
            let rows = u16::from_le_bytes([data[0], data[1]]);
            let cols = u16::from_le_bytes([data[2], data[3]]);
            let attach = data.get(4).copied().unwrap_or(1) != 0;
            let auth_token = if data.len() >= 9 {
                let len = u32::from_le_bytes([data[5], data[6], data[7], data[8]]) as usize;
                if data.len() >= 9 + len {
                    String::from_utf8_lossy(&data[9..9 + len]).into_owned()
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            // Optional trailing env pairs (newer clients).
            let mut env: Vec<(String, String)> = Vec::new();
            let tok_end = 9 + auth_token.len();
            if data.len() >= tok_end + 4 {
                let mut r = &data[tok_end + 4..];
                let count = u32::from_le_bytes([
                    data[tok_end],
                    data[tok_end + 1],
                    data[tok_end + 2],
                    data[tok_end + 3],
                ]) as usize;
                for _ in 0..count.min(64) {
                    if r.len() < 4 {
                        break;
                    }
                    let kl = u32::from_le_bytes([r[0], r[1], r[2], r[3]]) as usize;
                    r = &r[4..];
                    if r.len() < kl {
                        break;
                    }
                    let k = String::from_utf8_lossy(&r[..kl]).into_owned();
                    r = &r[kl..];
                    if r.len() < 4 {
                        break;
                    }
                    let vl = u32::from_le_bytes([r[0], r[1], r[2], r[3]]) as usize;
                    r = &r[4..];
                    if r.len() < vl {
                        break;
                    }
                    let v = String::from_utf8_lossy(&r[..vl]).into_owned();
                    r = &r[vl..];
                    env.push((k, v));
                }
            }
            ClientMsg::Identify {
                rows,
                cols,
                attach,
                auth_token,
                env,
            }
        }
        0x02 => ClientMsg::PaneInput {
            data: data.to_vec(),
        },
        0x03 => {
            if data.len() < 4 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Resize needs 4 bytes",
                ));
            }
            let rows = u16::from_le_bytes([data[0], data[1]]);
            let cols = u16::from_le_bytes([data[2], data[3]]);
            ClientMsg::Resize { rows, cols }
        }
        0x04 => ClientMsg::Detach,
        0x05 => ClientMsg::NewWindow,
        0x06 => ClientMsg::NextWindow,
        0x07 => ClientMsg::PrevWindow,
        0x08 => {
            if data.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SelectWindow needs 1 byte",
                ));
            }
            ClientMsg::SelectWindow { index: data[0] }
        }
        0x09 => ClientMsg::KillPane,
        0x0a => {
            // NewSession: name flag + optional name, then cwd flag + optional cwd,
            // then command flag + optional command.
            if data.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "NewSession needs at least 1 byte",
                ));
            }
            let has_name = data[0];
            let mut pos = 1;
            let name = if has_name != 0 {
                if data.len() < pos + 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "NewSession name needs 4-byte length",
                    ));
                }
                let len =
                    u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                        as usize;
                pos += 4;
                if data.len() < pos + len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "NewSession name truncated",
                    ));
                }
                let n = String::from_utf8_lossy(&data[pos..pos + len]).into_owned();
                pos += len;
                Some(n)
            } else {
                None
            };
            let cwd = if pos < data.len() && data[pos] != 0 {
                pos += 1;
                if data.len() < pos + 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "NewSession cwd needs 4-byte length",
                    ));
                }
                let len =
                    u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                        as usize;
                pos += 4;
                if data.len() < pos + len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "NewSession cwd truncated",
                    ));
                }
                let c = String::from_utf8_lossy(&data[pos..pos + len]).into_owned();
                pos += len;
                Some(c)
            } else {
                pos += 1; // skip the 0 flag
                None
            };
            let command = if pos < data.len() && data[pos] != 0 {
                pos += 1;
                if data.len() < pos + 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "NewSession command needs 4-byte length",
                    ));
                }
                let len =
                    u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                        as usize;
                pos += 4;
                if data.len() < pos + len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "NewSession command truncated",
                    ));
                }
                Some(String::from_utf8_lossy(&data[pos..pos + len]).into_owned())
            } else {
                None
            };
            ClientMsg::NewSession { name, cwd, command }
        }
        0x0b => ClientMsg::NextSession,
        0x0c => ClientMsg::PrevSession,
        0x0f => {
            // SelectSession: 4-byte length + name
            if data.len() < 4 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SelectSession needs 4-byte length",
                ));
            }
            let len = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
            if data.len() < 4 + len {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SelectSession name truncated",
                ));
            }
            let name = String::from_utf8_lossy(&data[4..4 + len]).into_owned();
            ClientMsg::SelectSession { name }
        }
        0x0e => ClientMsg::KillSession,
        0x0d => ClientMsg::ListSessions,
        0x10 => ClientMsg::KillServer,
        0x11 => {
            // RenameSession: 4-byte length + name
            if data.len() < 4 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "RenameSession needs 4-byte length",
                ));
            }
            let len = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
            if data.len() < 4 + len {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "RenameSession name truncated",
                ));
            }
            let name = String::from_utf8_lossy(&data[4..4 + len]).into_owned();
            ClientMsg::RenameSession { name }
        }
        0x12 => {
            // NewWindowIn: session (1-byte flag + optional name) + command (1-byte flag + optional string)
            if data.len() < 2 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "NewWindowIn needs at least 2 bytes",
                ));
            }
            let mut off = 0;
            let session = if data[off] != 0 {
                off += 1;
                if data.len() < off + 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "NewWindowIn session name needs 4-byte length",
                    ));
                }
                let len =
                    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
                        as usize;
                off += 4;
                if data.len() < off + len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "NewWindowIn session name truncated",
                    ));
                }
                let s = String::from_utf8_lossy(&data[off..off + len]).into_owned();
                off += len;
                Some(s)
            } else {
                off += 1;
                None
            };
            let command = if data.len() > off && data[off] != 0 {
                off += 1;
                if data.len() < off + 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "NewWindowIn command needs 4-byte length",
                    ));
                }
                let len =
                    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
                        as usize;
                off += 4;
                if data.len() < off + len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "NewWindowIn command truncated",
                    ));
                }
                let c = String::from_utf8_lossy(&data[off..off + len]).into_owned();
                Some(c)
            } else {
                None
            };
            ClientMsg::NewWindowIn { session, command }
        }
        0x13 => {
            // CaptureWindow: session (1-byte flag + optional name) + window (1-byte flag + optional u8)
            if data.len() < 2 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "CaptureWindow needs at least 2 bytes",
                ));
            }
            let mut off = 0;
            let session = if data[off] != 0 {
                off += 1;
                if data.len() < off + 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "CaptureWindow session name needs 4-byte length",
                    ));
                }
                let len =
                    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
                        as usize;
                off += 4;
                if data.len() < off + len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "CaptureWindow session name truncated",
                    ));
                }
                let s = String::from_utf8_lossy(&data[off..off + len]).into_owned();
                off += len;
                Some(s)
            } else {
                off += 1;
                None
            };
            let window = if data.len() > off && data[off] != 0 {
                off += 1;
                if data.len() < off + 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "CaptureWindow window index truncated",
                    ));
                }
                let w = data[off];
                off += 1;
                Some(w)
            } else {
                off += 1;
                None
            };
            let (format, colors) = if data.len() >= off + 2 {
                let f = data[off];
                let c = data[off + 1] != 0;
                off += 2;
                (f, c)
            } else {
                (0, false)
            };
            let (term_fg, term_bg) = if data.get(off) == Some(&1) {
                off += 1;
                let fg = if data.get(off) == Some(&1) {
                    if data.len() < off + 4 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "CaptureWindow term_fg truncated",
                        ));
                    }
                    let rgb = (data[off + 1], data[off + 2], data[off + 3]);
                    off += 4;
                    Some(rgb)
                } else {
                    off += 1;
                    None
                };
                let bg = if data.get(off) == Some(&1) {
                    if data.len() < off + 4 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "CaptureWindow term_bg truncated",
                        ));
                    }
                    let rgb = (data[off + 1], data[off + 2], data[off + 3]);
                    off += 4;
                    Some(rgb)
                } else {
                    off += 1;
                    None
                };
                (fg, bg)
            } else if data.get(off) == Some(&0) {
                off += 1;
                (None, None)
            } else {
                (None, None)
            };
            let trailer = &data[off.min(data.len())..];
            let trailer = proto::decode_capture_trailer(trailer);
            ClientMsg::CaptureWindow {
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
            }
        }
        0x14 => {
            // SendKeys: session (1-byte flag + optional name) + window (1-byte flag + optional u8) + 4-byte length + keys
            if data.len() < 2 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SendKeys needs at least 2 bytes",
                ));
            }
            let mut off = 0;
            let session = if data[off] != 0 {
                off += 1;
                if data.len() < off + 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "SendKeys session name needs 4-byte length",
                    ));
                }
                let len =
                    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
                        as usize;
                off += 4;
                if data.len() < off + len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "SendKeys session name truncated",
                    ));
                }
                let s = String::from_utf8_lossy(&data[off..off + len]).into_owned();
                off += len;
                Some(s)
            } else {
                off += 1;
                None
            };
            let window = if data.len() > off && data[off] != 0 {
                off += 1;
                if data.len() < off + 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "SendKeys window index truncated",
                    ));
                }
                Some(data[off])
            } else {
                None
            };
            let keys = if let Some(start) = off.checked_add(1) {
                if data.len() < start + 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "SendKeys needs 4-byte key length",
                    ));
                }
                let klen = u32::from_le_bytes([
                    data[start],
                    data[start + 1],
                    data[start + 2],
                    data[start + 3],
                ]) as usize;
                let kstart = start + 4;
                if data.len() < kstart + klen {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "SendKeys keys truncated",
                    ));
                }
                off = kstart + klen;
                data[kstart..kstart + klen].to_vec()
            } else {
                Vec::new()
            };
            let (window_id, pane_id) = decode_legacy_stable_ids(&data[off.min(data.len())..])?;
            ClientMsg::SendKeys {
                session,
                window,
                keys,
                window_id,
                pane_id,
            }
        }
        0x1f => {
            // SendEvent: same session/window header as SendKeys, then a
            // u8 count of 7-byte InputEvent records
            // (kind, cb, x u16le, y u16le, release).
            if data.len() < 2 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SendEvent needs at least 2 bytes",
                ));
            }
            let mut off = 0;
            let session = if data[off] != 0 {
                off += 1;
                if data.len() < off + 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "SendEvent session name needs 4-byte length",
                    ));
                }
                let len =
                    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
                        as usize;
                off += 4;
                if data.len() < off + len {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "SendEvent session name truncated",
                    ));
                }
                let s = String::from_utf8_lossy(&data[off..off + len]).into_owned();
                off += len;
                Some(s)
            } else {
                off += 1;
                None
            };
            let window = if data.len() > off && data[off] != 0 {
                off += 1;
                if data.len() < off + 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "SendEvent window index truncated",
                    ));
                }
                Some(data[off])
            } else {
                None
            };
            off += 1;
            if data.len() < off + 1 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SendEvent event count missing",
                ));
            }
            let count = data[off] as usize;
            off += 1;
            if data.len() < off + count * 7 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SendEvent events truncated",
                ));
            }
            let mut events = Vec::with_capacity(count);
            for _ in 0..count {
                let e = &data[off..off + 7];
                events.push(crate::proto::InputEvent {
                    kind: e[0],
                    cb: e[1],
                    x: u16::from_le_bytes([e[2], e[3]]),
                    y: u16::from_le_bytes([e[4], e[5]]),
                    release: e[6] != 0,
                });
                off += 7;
            }
            let (window_id, pane_id) = decode_legacy_stable_ids(&data[off.min(data.len())..])?;
            ClientMsg::SendEvent {
                session,
                window,
                events,
                window_id,
                pane_id,
            }
        }
        0x15 => ClientMsg::GetLog,
        0x16 => {
            // IdentifyControl: rows + cols + auth_token [+ hostname + attach]
            if data.len() < 4 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "IdentifyControl needs 4 bytes",
                ));
            }
            let rows = u16::from_le_bytes([data[0], data[1]]);
            let cols = u16::from_le_bytes([data[2], data[3]]);
            let mut off = 4usize;
            let take_str = |d: &[u8], off: &mut usize| -> String {
                if d.len() < *off + 4 {
                    return String::new();
                }
                let len =
                    u32::from_le_bytes([d[*off], d[*off + 1], d[*off + 2], d[*off + 3]]) as usize;
                *off += 4;
                if d.len() < *off + len {
                    return String::new();
                }
                let s = String::from_utf8_lossy(&d[*off..*off + len]).into_owned();
                *off += len;
                s
            };
            let auth_token = take_str(data, &mut off);
            let hostname = take_str(data, &mut off);
            let attach = off < data.len() && data[off] != 0;
            ClientMsg::IdentifyControl {
                rows,
                cols,
                auth_token,
                hostname,
                attach,
            }
        }
        0x17 => {
            // ControlCommand: 4-byte length + string
            if data.len() < 4 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "ControlCommand needs 4-byte length",
                ));
            }
            let clen = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
            if data.len() < 4 + clen {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "ControlCommand data truncated",
                ));
            }
            let line = String::from_utf8_lossy(&data[4..4 + clen]).into_owned();
            ClientMsg::ControlCommand { line }
        }
        0x18 => ClientMsg::Refresh,
        0x19 => {
            // TermOscReply: pane_id u32 + len u32 + data
            if data.len() < 8 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "TermOscReply needs pane_id + length",
                ));
            }
            let pane_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
            let dlen = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
            if data.len() < 8 + dlen {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "TermOscReply data truncated",
                ));
            }
            ClientMsg::TermOscReply {
                pane_id,
                data: data[8..8 + dlen].to_vec(),
            }
        }
        0x1a => {
            // TermPalette: optional fg + optional bg
            let mut off = 0;
            let fg = if data.get(off) == Some(&1) {
                if data.len() < off + 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "TermPalette fg truncated",
                    ));
                }
                let rgb = (data[off + 1], data[off + 2], data[off + 3]);
                off += 4;
                Some(rgb)
            } else {
                off += 1;
                None
            };
            let bg = if data.get(off) == Some(&1) {
                if data.len() < off + 4 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "TermPalette bg truncated",
                    ));
                }
                Some((data[off + 1], data[off + 2], data[off + 3]))
            } else {
                None
            };
            ClientMsg::TermPalette { fg, bg }
        }
        0x1b => {
            // SetPsk: 4-byte length + string
            if data.len() < 4 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SetPsk needs 4-byte length",
                ));
            }
            let plen = u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
            if data.len() < 4 + plen {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SetPsk data truncated",
                ));
            }
            let psk = String::from_utf8_lossy(&data[4..4 + plen]).into_owned();
            ClientMsg::SetPsk { psk }
        }
        _ => {
            // Newer messages (peer directory, relay, …) are not spelled
            // out above — decode them with the shared proto decoder by
            // re-prefixing the payload with its frame length.
            let mut framed = Vec::with_capacity(4 + payload.len());
            framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            framed.extend_from_slice(payload);
            proto::decode_client(&mut &framed[..])?
        }
    };
    Ok(Some(msg))
}

/// Accept a connection from any of the given listeners (blocking).
/// Used during the initial handshake to wait for the first client
/// from either a Unix or TCP listener.
fn accept_from_any(listeners: &[crate::ipc::ConnListener]) -> io::Result<crate::ipc::ConnStream> {
    if listeners.len() == 1 {
        return listeners[0].accept();
    }
    // Poll all listener fds and accept from the first ready one.
    let mut fds: Vec<libc::pollfd> = listeners
        .iter()
        .map(|l| libc::pollfd {
            fd: l.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    let ret = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
    if ret < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "interrupted"));
        }
        return Err(err);
    }
    for (i, fd) in fds.iter().enumerate() {
        if fd.revents & libc::POLLIN != 0 {
            return listeners[i].accept();
        }
    }
    Err(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "no listener ready",
    ))
}

// ── Control mode support ────────────────────────────────────────────

/// Forward raw PTY output to all control clients viewing the given window.
/// The output is escaped and sent as %output notifications.
fn forward_output_to_control_clients(clients: &mut [ClientConn], pane_id: u32, raw: &[u8]) {
    let pane_id_str = format!("%{}", pane_id);
    // Chunk large bursts into multiple %output lines — a single escaped
    // notification for a multi-MB read could exceed the client outbuf cap.
    // Split on UTF-8 character boundaries so a multi-byte glyph is never
    // torn across notifications (defense in depth alongside pane buffering).
    let mut offset = 0;
    while offset < raw.len() {
        let mut end = (offset + 256 * 1024).min(raw.len());
        if end < raw.len() {
            let tail = super::pane::incomplete_utf8_tail_len(&raw[offset..end]);
            if tail > 0 && tail < end - offset {
                end -= tail;
            }
        }
        let chunk = &raw[offset..end];
        offset = end;
        let line = format!("%output {} {}", pane_id_str, escape_output(chunk));
        for client in clients.iter_mut() {
            // iTerm2 routes %output by pane id to the right tab, so send to
            // every control client — a window may live in a session other
            // than the client's attached session (affinity migration maps
            // each iTerm2 window to its own lrmux session).
            if !client.is_control {
                continue;
            }
            if client.suppressed {
                // Fast-forward mode: the client is behind, drop intermediate
                // output until it drains or sends a new command (any key).
                continue;
            }
            if client.outbuf.len() + line.len() > CLIENT_SUPPRESS_HIGH {
                client.suppressed = true;
                crate::log::info(&format!(
                    "control client fd {} entering fast-forward mode",
                    client.fd
                ));
                send_control_notify(
                    client,
                    "%message lrmux: high output detected — press any key to resume",
                );
                continue;
            }
            send_control_notify(client, &line);
        }
    }
}

/// Send a control notification line to a control client.
fn send_control_notify(client: &mut ClientConn, line: &str) {
    let msg = proto::encode_server(&ServerMsg::ControlNotify {
        line: line.to_string(),
    });
    let _ = client_send(client, &msg);
}

/// Send a control notification line to every control client.
fn broadcast_control_notify(clients: &mut [ClientConn], line: &str) {
    for c in clients.iter_mut() {
        if c.is_control {
            send_control_notify(c, line);
        }
    }
}

/// On server shutdown, send `%exit` to control clients and give every
/// client a short window to drain its outbuf before the socket closes.
/// Without the drain, a queued `%exit`/`PaneExit` is lost when the fd
/// closes — iTerm2 then keeps writing queued tmux commands (e.g.
/// `refresh-client -B ...`) into the shell the control session ran in.
fn shutdown_flush(clients: &mut [ClientConn]) {
    for c in clients.iter_mut() {
        if c.is_control {
            send_control_notify(c, "%exit");
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
    loop {
        let mut pending = false;
        for c in clients.iter_mut() {
            if !c.outbuf.is_empty() {
                let _ = flush_client_outbuf(c);
                pending |= !c.outbuf.is_empty();
            }
        }
        if !pending || std::time::Instant::now() >= deadline {
            break;
        }
        crate::compat::sleep(std::time::Duration::from_millis(5));
    }
}

/// Build `@affinities` from live sessions: one class per session containing
/// all of that session's window ids, in the `ids;` format iTerm2 writes.
///
/// The session↔window tree is source of truth — one session maps to one
/// macOS window (tabs = windows, splits = panes). Stored `@affinities` from
/// an earlier -CC attach can be stale (e.g. windows created in the TUI
/// after the last `set`), so callers that *show* affinities always use this
/// rather than the cached option value.
fn synthesize_affinities(sessions: &[Session]) -> String {
    synthesize_affinity_classes(
        &sessions
            .iter()
            .filter(|s| !s.windows.is_empty())
            .map(|s| s.windows.iter().map(|w| w.id).collect())
            .collect::<Vec<_>>(),
    )
}

fn synthesize_affinity_classes(session_window_ids: &[Vec<u32>]) -> String {
    session_window_ids
        .iter()
        .filter(|ids| !ids.is_empty())
        .map(|ids| {
            ids.iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",")
                + ";"
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Keep every session's stored `@affinities` in sync with the live grouping
/// so a later attach never re-reads a stale partition.
fn refresh_affinity_options(sessions: &mut [Session]) {
    let synth = synthesize_affinities(sessions);
    for s in sessions.iter_mut() {
        if s.windows.is_empty() {
            s.options.remove("@affinities");
        } else {
            s.options.insert("@affinities".to_string(), synth.clone());
        }
    }
}

/// True when `classes` fully partitions some multi-window session into
/// singleton (or otherwise non-co-located) classes — the typical stale
/// iTerm2 open-each-window-as-OS-window pattern.
fn affinities_would_atomize(session_window_ids: &[Vec<u32>], classes: &[Vec<u32>]) -> bool {
    for ids in session_window_ids {
        if ids.len() < 2 {
            continue;
        }
        let set: HashSet<u32> = ids.iter().copied().collect();
        let mut max_together = 0usize;
        let mut touching = 0usize;
        for c in classes {
            let n = c.iter().filter(|id| set.contains(id)).count();
            if n > 0 {
                touching += 1;
                max_together = max_together.max(n);
            }
        }
        if touching > 1 && max_together < 2 {
            return true;
        }
    }
    false
}

/// True when `classes` would split any live multi-window session across
/// more than one affinity class (siblings no longer co-located).
///
/// After `%window-add` / control `new-window`, iTerm often opens the new
/// window as its own macOS window and `set`s `@affinities` with that id
/// alone — the same shape as a user ⌘N peel. Honoring it moves the window
/// into a brand-new session (blank OS chrome, missing tab). Session tree
/// is source of truth: one session = one OS window (tabs = windows).
/// Merges across sessions and rearranging singleton sessions stay allowed.
fn affinities_would_peel_siblings(session_window_ids: &[Vec<u32>], classes: &[Vec<u32>]) -> bool {
    for ids in session_window_ids {
        if ids.len() < 2 {
            continue;
        }
        let set: HashSet<u32> = ids.iter().copied().collect();
        let mut class_idxs: HashSet<usize> = HashSet::new();
        for (ci, c) in classes.iter().enumerate() {
            if c.iter().any(|id| set.contains(id)) {
                class_idxs.insert(ci);
            }
        }
        if class_idxs.len() > 1 {
            return true;
        }
    }
    false
}

/// Decode an iTerm2-encoded user option value: `<prefix>` + hex of UTF-8.
/// e.g. `a_312c32` → "1,2". Returns the value unchanged if not encoded.
fn decode_iterm_encoded(value: &str, prefix: &str) -> String {
    let Some(hex) = value.strip_prefix(prefix) else {
        return value.to_string();
    };
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect();
    bytes
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_else(|| value.to_string())
}

/// Reconcile sessions with iTerm2 affinity classes.
///
/// iTerm2 groups tmux windows into "affinity classes" — one class per macOS
/// window (each member becomes a tab) — and persists them in the session
/// user option `@affinities` as `a_<hex>`. Decoded, the value is a
/// space-separated list of `id1,id2,...,GUID;opts` classes.
///
/// lrmux maps one iTerm2 window to one session. A window dragged into
/// another class joins that class's session; sessions left empty are
/// removed. Sibling peels (new window alone after `%window-add`) are
/// refused — a new OS window is a new session (`new-session` / Ctrl-A C),
/// not an affinity echo.
///
/// Returns true if any window changed session (callers should emit
/// %sessions-changed).
fn migrate_affinity_sessions(
    sessions: &mut Vec<Session>,
    _target_si: usize,
    raw_value: &str,
    clients: &mut [ClientConn],
) -> bool {
    let raw = decode_iterm_encoded(raw_value, "a_");
    // Classes in written order; keep only numeric tokens (window ids —
    // GUIDs contain '-' and letters).
    let classes: Vec<Vec<u32>> = raw
        .split(' ')
        .map(|cls| {
            cls.split(';')
                .next()
                .unwrap_or("")
                .split(',')
                .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                .filter_map(|t| t.parse::<u32>().ok())
                .collect()
        })
        .filter(|c: &Vec<u32>| !c.is_empty())
        .collect();
    if classes.is_empty() {
        return false;
    }

    // Refuse updates that would split a multi-window session across OS
    // windows. Full atomize = stale iTerm open-each-as-window; sibling
    // peel = iTerm's post-%window-add echo (looks like ⌘N but orphans the
    // new tab into another session).
    let session_ids: Vec<Vec<u32>> = sessions
        .iter()
        .map(|s| s.windows.iter().map(|w| w.id).collect())
        .collect();
    if affinities_would_atomize(&session_ids, &classes) {
        crate::log::info("affinities: ignoring atomizing update (keeping session windows as tabs)");
        return false;
    }
    if affinities_would_peel_siblings(&session_ids, &classes) {
        crate::log::info("affinities: ignoring sibling peel (keeping session windows as tabs)");
        return false;
    }

    // window id -> (session idx, window idx)
    let mut win_loc: HashMap<u32, (usize, usize)> = HashMap::new();
    for (si, s) in sessions.iter().enumerate() {
        for (wi, w) in s.windows.iter().enumerate() {
            win_loc.insert(w.id, (si, wi));
        }
    }

    // Assign each class to the session of its first member that doesn't
    // already own a class; if all member sessions own earlier classes, the
    // class gets a brand-new session. Then move any member windows whose
    // session isn't the class owner into it.
    let mut used: HashMap<usize, ()> = HashMap::new(); // session idx already owns a class
    let mut moves: Vec<(u32, usize, usize)> = Vec::new(); // (window id, from si, to si)
    for ids in &classes {
        let members: Vec<(u32, usize, usize)> = ids
            .iter()
            .filter_map(|id| win_loc.get(id).map(|&(si, wi)| (*id, si, wi)))
            .collect();
        if members.is_empty() {
            continue;
        }
        let owner_si = match members
            .iter()
            .map(|m| m.1)
            .find(|si| !used.contains_key(si))
        {
            Some(si) => si,
            None => {
                let (si0, wi0) = (members[0].1, members[0].2);
                let base = sessions[si0].windows[wi0].name.clone();
                let name = ensure_unique_session_name(&base, sessions);
                sessions.push(Session::new_empty(name));
                sessions.len() - 1
            }
        };
        used.insert(owner_si, ());
        for (id, si, _wi) in members {
            if si != owner_si {
                moves.push((id, si, owner_si));
            }
        }
    }
    if moves.is_empty() {
        return false;
    }

    crate::log::info(&format!(
        "affinities: moving windows {:?} between sessions",
        moves.iter().map(|m| m.0).collect::<Vec<_>>()
    ));

    // Apply moves: remove from source sessions (highest window idx first)
    // and push into destination sessions.
    let mut detached: Vec<(u32, usize, Window)> = Vec::new();
    for (id, from_si, to_si) in &moves {
        if let Some(pos) = sessions[*from_si].windows.iter().position(|w| w.id == *id) {
            let w = sessions[*from_si].windows.remove(pos);
            detached.push((*id, *to_si, w));
        }
    }
    for (_, to_si, w) in detached {
        sessions[to_si].windows.push(w);
    }

    // Remove sessions left without windows (fix up client session_idx).
    let empty: Vec<usize> = (0..sessions.len())
        .filter(|&si| sessions[si].windows.is_empty())
        .collect();
    for si in empty.into_iter().rev() {
        crate::log::info(&format!(
            "session '{}' emptied by affinity migration, removing",
            sessions[si].name
        ));
        sessions.remove(si);
        for c in clients.iter_mut() {
            if c.session_idx == si {
                c.session_idx = 0;
                c.active_window = 0;
            } else if c.session_idx > si {
                c.session_idx -= 1;
            }
        }
    }
    true
}

/// Escape binary data for %output notifications (tmux control mode format).
/// Characters < 0x20 and backslash are replaced with \nnn octal escapes.
/// Complete UTF-8 sequences are kept raw. Incomplete or invalid bytes are
/// also octal-escaped — never replaced with U+FFFD — so a multi-byte
/// character split across reads still reassembles correctly in iTerm2.
fn escape_output(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        if b < 0x20 || b == b'\\' {
            out.push_str(&format!("\\{:03o}", b));
            i += 1;
            continue;
        }
        if b < 0x80 {
            out.push(b as char);
            i += 1;
            continue;
        }
        let width = match b {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 0,
        };
        if width > 0
            && i + width <= data.len()
            && let Ok(s) = std::str::from_utf8(&data[i..i + width])
        {
            out.push_str(s);
            i += width;
            continue;
        }
        // Invalid or incomplete — emit as octal so the raw byte survives.
        out.push_str(&format!("\\{:03o}", b));
        i += 1;
    }
    out
}

/// Current unix time in seconds (for %begin/%end blocks).
fn unix_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Send a %begin/%end response block with a real timestamp, an
/// incrementing command sequence number, and the given flags.
/// iTerm2's TmuxGateway requires flags&1 on responses to client-issued
/// commands: with flags=0 it treats the block as server-originated and
/// never pops its command queue, so callbacks (e.g. version detection)
/// never run and no windows open.
fn control_respond_flags(client: &mut ClientConn, lines: &[&str], flags: u8) {
    client.control_seq += 1;
    let ts = unix_ts();
    let seq = client.control_seq;
    send_control_notify(client, &format!("%begin {ts} {seq} {flags}"));
    for l in lines {
        send_control_notify(client, l);
    }
    send_control_notify(client, &format!("%end {ts} {seq} {flags}"));
}

/// Response to a client-issued command (flags=1).
fn control_respond(client: &mut ClientConn, lines: &[&str]) {
    control_respond_flags(client, lines, 1);
}

/// Error response to a client-issued command: %begin/%error block
/// (flags=1) carrying a single message line, like real tmux sends for
/// "can't find window" and friends.
fn control_respond_error(client: &mut ClientConn, msg: &str) {
    client.control_seq += 1;
    let ts = unix_ts();
    let seq = client.control_seq;
    send_control_notify(client, &format!("%begin {ts} {seq} 1"));
    send_control_notify(client, msg);
    send_control_notify(client, &format!("%error {ts} {seq} 1"));
}

/// Split a control-command arg string honoring shell quoting:
/// 'literal', "escaped \" inside", and \-escapes. Args arriving via
/// the tmux shim are already argv-split; this preserves that intent.
fn split_args_shell(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut started = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                started = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    cur.push(c);
                }
            }
            '"' => {
                started = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => {
                            if let Some(n) = chars.next() {
                                cur.push(n);
                            }
                        }
                        _ => cur.push(c),
                    }
                }
            }
            '\\' => {
                started = true;
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            c if c.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            _ => {
                started = true;
                cur.push(c);
            }
        }
    }
    if started {
        out.push(cur);
    }
    out
}

/// Send initial state notifications to a control client.
/// Mirrors what real `tmux -CC` emits right after the DCS: an empty
/// %begin/%end block, then %window-add for each window, then
/// %sessions-changed / %session-changed. Sending these immediately is
/// required — iTerm2 treats silence after the DCS as a hung tmux.
fn send_control_initial_state(client: &mut ClientConn, sessions: &[Session]) {
    // Empty %begin/%end block, like tmux emits first. Server-originated,
    // so flags=0 — iTerm2 uses this first block to kick off its command
    // queue and does not expect a queued command for it.
    control_respond_flags(client, &[], 0);

    if sessions.is_empty() {
        return;
    }

    let session = &sessions[client.session_idx];

    // %window-add for each window in the current session (tmux order).
    for window in &session.windows {
        send_control_notify(client, &format!("%window-add {}", window.id_str()));
    }

    send_control_notify(client, "%sessions-changed");
    send_control_notify(
        client,
        &format!("%session-changed {} {}", session.id_str(), session.name),
    );

    // Per-window metadata: name + layout.
    for window in &session.windows {
        send_control_notify(
            client,
            &format!("%window-renamed {} {}", window.id_str(), window.name),
        );
        // %layout-change @N layout visible-layout flags
        send_control_notify(client, &layout_change_notify(window));
        send_control_notify(client, &window_pane_changed_notify(window));
    }
}

/// Replay OSC 1337 for panes deferred across a compound control command list.
fn flush_pending_cc_reinject(client: &mut ClientConn, sessions: &[Session], pending: &[u32]) {
    if pending.is_empty() || !client.is_control {
        return;
    }
    for &pid in pending {
        for session in sessions {
            for window in &session.windows {
                if let Some(pane) = window.panes.iter().find(|p| p.id == pid) {
                    reinject_cc_graphics_pane(client, pane);
                    break;
                }
            }
        }
    }
}

fn reinject_cc_graphics_pane(client: &mut ClientConn, pane: &crate::server::pane::Pane) {
    if !client.is_control {
        return;
    }
    // Intentional post-capture paint — clear fast-forward so a prior scroll
    // burst cannot swallow the OSC 1337 replay.
    client.suppressed = false;
    let mut painted = 0usize;
    for id in pane.referenced_image_ids() {
        let Some(img) = pane.images.get(id) else {
            continue;
        };
        if img.data.is_empty() {
            continue;
        }
        let fp = crate::graphics::store::image_fingerprint(
            img.width, img.height, img.format, img.zlib, &img.data,
        );
        // Never skip on graphics_sent here: iTerm attach runs several
        // capture-pane rebuilds in one compound command. The first reinject
        // used to mark fp "sent", later captures blanked the pane, and the
        // final reinject was skipped → empty placeholders on -CC attach.
        let (cols, rows) = match pane.placeholder_extent(id) {
            Some((_, _, r, c)) => (c as u32, r as u32),
            None => (
                img.place_cols.unwrap_or(0).max(1),
                img.place_rows.unwrap_or(0).max(1),
            ),
        };
        let cc_mode = crate::config::cc_raw_images();
        let Some((osc, kind)) = crate::graphics::cc_encode::iterm2_seq_for_cc(
            cols.max(1),
            rows.max(1),
            img.width,
            img.height,
            img.format,
            img.zlib,
            &img.data,
            cc_mode,
        ) else {
            crate::log::info(&format!(
                "cc gfx reinject pane=%{} id={id} {} skipped (need PNG/JPEG ≤1.5MiB or cc_raw_images={:?})",
                pane.id,
                crate::graphics::timing::fmt_bytes(img.data.len()),
                cc_mode,
            ));
            continue;
        };
        let kind_note = match kind {
            crate::graphics::cc_encode::CcEncodeKind::Jpeg { width, height }
            | crate::graphics::cc_encode::CcEncodeKind::Png { width, height } => {
                format!(" ({} {width}x{height})", kind.label())
            }
            crate::graphics::cc_encode::CcEncodeKind::Native => String::new(),
        };
        let mut seq = Vec::with_capacity(osc.len() + 16);
        let origin = pane.placeholder_origin(id);
        if let Some((row, col)) = origin {
            let _ = write!(
                seq,
                "\x1b[{};{}H",
                row.saturating_add(1),
                col.saturating_add(1)
            );
        }
        seq.extend_from_slice(&osc);
        // Drain before each image so 3×554KiB PNGs don't trip the 2 MiB
        // suppress mid-burst (logs used to claim "→ OSC 1337" then drop).
        let _ = flush_client_outbuf(client);
        if !forward_cc_graphics_to_one(client, pane.id, &seq) {
            crate::log::warn(&format!(
                "cc gfx reinject pane=%{} id={id} {} failed (outbuf full)",
                pane.id,
                crate::graphics::timing::fmt_bytes(img.data.len()),
            ));
            continue;
        }
        let _ = flush_client_outbuf(client);
        let origin_note = match origin {
            Some((r, c)) => format!(" at {},{} {cols}x{rows}", r + 1, c + 1),
            None => format!(" (no origin; {cols}x{rows})"),
        };
        crate::log::info(&format!(
            "cc gfx reinject pane=%{} id={id} {} → OSC 1337{kind_note}{origin_note}",
            pane.id,
            crate::graphics::timing::fmt_bytes(img.data.len()),
        ));
        client.graphics_sent.insert(id, fp);
        client.cc_gfx_last_emit = Some(std::time::Instant::now());
        painted += 1;
    }
    // CUP-to-placeholder + doNotMoveCursor leaves the cursor on the last
    // image; put it back on the real prompt cell after attach reinject.
    if painted > 0 {
        let (cr, cc, _) = pane.cursor();
        let mut restore = Vec::with_capacity(16);
        let _ = write!(
            restore,
            "\x1b[{};{}H",
            (cr as usize).saturating_add(1),
            (cc as usize).saturating_add(1)
        );
        let _ = flush_client_outbuf(client);
        if forward_cc_graphics_to_one(client, pane.id, &restore) {
            let _ = flush_client_outbuf(client);
            crate::log::info(&format!(
                "cc gfx reinject pane=%{} cursor → {},{}",
                pane.id,
                cr + 1,
                cc + 1
            ));
        }
    }
}

/// Returns how many control clients actually received the OSC payload.
fn forward_cc_graphics_to_control_clients(
    clients: &mut Vec<ClientConn>,
    pane_id: u32,
    image_id: u32,
    fp: u64,
    raw: &[u8],
    rate_limit: bool,
) -> usize {
    let mut sent = 0usize;
    let mut i = 0;
    while i < clients.len() {
        if !clients[i].is_control {
            i += 1;
            continue;
        }
        if clients[i].graphics_sent.get(&image_id) == Some(&fp) {
            i += 1;
            continue;
        }
        if rate_limit
            && clients[i]
                .cc_gfx_last_emit
                .is_some_and(|t| t.elapsed() < CC_RAW_MIN_EMIT_INTERVAL)
        {
            i += 1;
            continue;
        }
        if !forward_cc_graphics_to_one(&mut clients[i], pane_id, raw) {
            clients.remove(i);
            continue;
        }
        clients[i].graphics_sent.insert(image_id, fp);
        clients[i].cc_gfx_last_emit = Some(std::time::Instant::now());
        sent += 1;
        i += 1;
    }
    sent
}

/// Queue OSC/APC graphics onto one control client without entering
/// fast-forward suppress. Still respects [`CLIENT_OUTBUF_CAP`].
fn forward_cc_graphics_to_one(client: &mut ClientConn, pane_id: u32, raw: &[u8]) -> bool {
    if !client.is_control {
        return false;
    }
    let pane_id_str = format!("%{pane_id}");
    let mut offset = 0;
    while offset < raw.len() {
        let mut end = (offset + 256 * 1024).min(raw.len());
        if end < raw.len() {
            let tail = super::pane::incomplete_utf8_tail_len(&raw[offset..end]);
            if tail > 0 && tail < end - offset {
                end -= tail;
            }
        }
        let chunk = &raw[offset..end];
        offset = end;
        let line = format!("%output {} {}", pane_id_str, escape_output(chunk));
        if client.outbuf.len().saturating_add(line.len()) > CLIENT_OUTBUF_CAP {
            return false;
        }
        send_control_notify(client, &line);
    }
    true
}

/// Extract the -F format argument from a command line.
/// Handles `-F "..."`, `-F '...'`, and `-F ...` forms, anywhere in args
/// (iTerm2 sends e.g. `list-panes -t "%1" -F "..."`).
fn extract_format_arg(args: &str) -> Option<String> {
    // Find a whitespace-delimited token that is exactly "-F"; the format
    // is the next token (possibly quoted, possibly containing spaces).
    let bytes = args.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Skip whitespace.
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        // Find end of this token (respecting quotes).
        let start = i;
        let mut end = i;
        while end < bytes.len() && !bytes[end].is_ascii_whitespace() {
            end += 1;
        }
        let token = &args[start..end];
        if token == "-F" {
            // Next token is the format string.
            let mut j = end;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= bytes.len() {
                return None;
            }
            if bytes[j] == b'"' || bytes[j] == b'\'' {
                let q = bytes[j];
                if let Some(close) = args[j + 1..].find(q as char) {
                    return Some(args[j + 1..j + 1 + close].to_string());
                }
                return Some(args[j + 1..].to_string());
            }
            let mut k = j;
            while k < bytes.len() && !bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            return Some(args[j..k].to_string());
        }
        i = end;
    }
    None
}

/// `display-message -p <fmt>`: the format is the positional argument
/// (shell-split tokens re-joined so quoted formats stay one string).
fn positional_format(positional: &[String]) -> Option<String> {
    if positional.is_empty() {
        None
    } else {
        Some(positional.join(" "))
    }
}

/// Expand a tmux -F format string for a session/window[/pane].
/// Supports #{...} variables used by iTerm2 plus common ones, and \t / \n escapes.
/// When `pane` is `None`, pane_* vars use the window's active pane.
fn expand_format(
    fmt: &str,
    session: Option<&Session>,
    window: Option<&Window>,
    socket_path: &std::path::Path,
    pane: Option<&Pane>,
) -> String {
    let mut out = String::with_capacity(fmt.len() * 2);
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else if c == '#' && chars.peek() == Some(&'{') {
            chars.next(); // consume '{'
            let mut var = String::new();
            for c in chars.by_ref() {
                if c == '}' {
                    break;
                }
                var.push(c);
            }
            out.push_str(&format_var(&var, session, window, pane, socket_path));
        } else if c == '#' {
            // tmux shorthand variables: ## is a literal '#', the rest
            // map to their #{long} form.
            let long = match chars.next() {
                Some('#') => {
                    out.push('#');
                    continue;
                }
                Some('S') => "session_name",
                Some('I') => "window_index",
                Some('W') => "window_name",
                Some('P') => "pane_id",
                Some(other) => {
                    out.push('#');
                    out.push(other);
                    continue;
                }
                None => {
                    out.push('#');
                    continue;
                }
            };
            out.push_str(&format_var(long, session, window, pane, socket_path));
        } else {
            out.push(c);
        }
    }
    out
}

/// tmux layout string for a window (single- or multi-pane).
/// iTerm2's TmuxLayoutParser expects width=columns first, height=rows second.
fn window_layout_str(window: &Window) -> String {
    window.layout_str()
}

/// Resolve a single #{...} format variable.
/// `pane` overrides the window's active pane for pane_* / cursor fields.
fn format_var(
    var: &str,
    session: Option<&Session>,
    window: Option<&Window>,
    pane: Option<&Pane>,
    socket_path: &std::path::Path,
) -> String {
    // Prefer explicit pane; else the window's active pane.
    let p = pane.or_else(|| window.map(|w| w.pane()));
    match var {
        "socket_path" => socket_path.to_string_lossy().into_owned(),
        "pid" => std::process::id().to_string(),
        "version" => "3.4".to_string(),
        "session_id" => session.map(|s| s.id_str()).unwrap_or_default(),
        "session_name" => session.map(|s| s.name.clone()).unwrap_or_default(),
        "session_windows" => session
            .map(|s| s.windows.len().to_string())
            .unwrap_or_default(),
        "window_id" => window.map(|w| w.id_str()).unwrap_or_default(),
        "window_name" => window.map(|w| w.name.clone()).unwrap_or_default(),
        "window_index" => session
            .and_then(|s| window.and_then(|w| s.windows.iter().position(|x| x.id == w.id)))
            .map(|i| i.to_string())
            .unwrap_or_default(),
        "window_width" | "window_height" => window
            .map(|w| {
                if var == "window_width" {
                    w.cols.to_string()
                } else {
                    w.rows.to_string()
                }
            })
            .unwrap_or_default(),
        "pane_id" => p.map(|p| format!("%{}", p.id)).unwrap_or_default(),
        "pane_width" => p.map(|p| p.cols.to_string()).unwrap_or_default(),
        "pane_height" => p.map(|p| p.rows.to_string()).unwrap_or_default(),
        "pane_pid" => p.map(|p| p.pty.child_pid.to_string()).unwrap_or_default(),
        "window_panes" => window
            .map(|w| w.panes.len().to_string())
            .unwrap_or_else(|| "0".to_string()),
        "pane_active" => window
            .map(|w| {
                if p.map(|x| x.id == w.pane().id).unwrap_or(true) {
                    "1".to_string()
                } else {
                    "0".to_string()
                }
            })
            .unwrap_or_else(|| "1".to_string()),
        "window_active" | "session_attached" => "1".to_string(),
        "window_layout" => window.map(window_layout_str).unwrap_or_default(),
        "window_visible_layout" => window.map(|w| w.visible_layout_str()).unwrap_or_default(),
        "window_flags" => window
            .map(|w| w.flags_str())
            .unwrap_or_else(|| "*".to_string()),
        "window_zoomed_flag" => window
            .map(|w| if w.zoomed { "1" } else { "0" }.to_string())
            .unwrap_or_else(|| "0".to_string()),
        "pane_border_status" | "pane-border-status" => "off".to_string(),
        // Fields requested by iTerm2's TmuxStateParser via
        // `list-panes -F "key=#{key}..."`. Values we don't track are
        // reported as 0 — iTerm2 parses them as booleans/ints.
        //
        // wrap_flag is DECAWM: if we report 0, iTerm2's -CC emulator
        // stops wrapping at the right margin and long lines overwrite
        // the last column (server grid still wraps; capture-pane looks
        // fine, live %output does not).
        "alternate_on"
        | "insert_flag"
        | "keypad_flag"
        | "mouse_standard_flag"
        | "mouse_button_flag"
        | "mouse_any_flag"
        | "mouse_utf8_flag"
        | "mouse_sgr_flag"
        | "bracket_paste_flag"
        | "pane_key_mode" => "0".to_string(),
        "wrap_flag" => p
            .map(|p| if p.grid.auto_wrap { "1" } else { "0" }.to_string())
            .unwrap_or_else(|| "1".to_string()),
        // DECCKM. iTerm uses this to choose `\eOH` vs `\e[H` for Home.
        "keypad_cursor_flag" => p
            .map(|p| if p.grid.app_cursor_keys { "1" } else { "0" }.to_string())
            .unwrap_or_else(|| "0".to_string()),
        "cursor_flag" => p
            .map(|p| {
                if p.grid.cursor_visible {
                    "1".to_string()
                } else {
                    "0".to_string()
                }
            })
            .unwrap_or_else(|| "1".to_string()),
        "cursor_x" => p
            .map(|p| p.grid.cursor_col.to_string())
            .unwrap_or_else(|| "0".to_string()),
        "cursor_y" => p
            .map(|p| p.grid.cursor_row.to_string())
            .unwrap_or_else(|| "0".to_string()),
        "alternate_saved_x" | "alternate_saved_y" => "0".to_string(),
        "scroll_region_upper" => "0".to_string(),
        "scroll_region_lower" => p.map(|p| (p.rows - 1).to_string()).unwrap_or_default(),
        "pane_tabs" => p
            .map(|p| {
                // tmux reports comma-separated tab stops (every 8 cols).
                // A single value equal to pane width makes iTerm2 treat the
                // right margin as the only stop — tabs in live %output then
                // jump there (e.g. red git-status text appears as one char
                // on the right edge). capture-pane expands tabs in the grid,
                // which is why detach/reattach looked fine.
                let cols = p.cols as usize;
                (8..cols)
                    .step_by(8)
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default(),
        _ => {
            // Conditional format: #{?condition,true-value,false-value}
            if let Some(rest) = var.strip_prefix('?') {
                let parts: Vec<&str> = rest.splitn(3, ',').collect();
                if parts.len() == 3 {
                    let truthy = !format_var(parts[0], session, window, pane, socket_path)
                        .is_empty()
                        && format_var(parts[0], session, window, pane, socket_path) != "0";
                    return if truthy {
                        parts[1].to_string()
                    } else {
                        parts[2].to_string()
                    };
                }
            }
            String::new()
        }
    }
}

/// Split a control-mode line into individual commands on unquoted `;`
/// separators (tmux command-list syntax). iTerm2 batches whole init
/// sequences this way (`sendCommandList` joins dicts with "; "), and each
/// sub-command must produce its own %begin/%end block — one per queued
/// commandDict.
fn split_command_list(line: &str) -> Vec<&str> {
    let mut cmds = Vec::new();
    let mut start = 0;
    let mut in_single = false;
    let mut in_double = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if !in_single => i += 1, // skip escaped char
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b';' if !in_single && !in_double => {
                let part = line[start..i].trim();
                if !part.is_empty() {
                    cmds.push(part);
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = line[start..].trim();
    if !tail.is_empty() {
        cmds.push(tail);
    }
    cmds
}

/// Handle a tmux-style command line from a control-mode client.
/// The line may be a `;`-separated command list; each sub-command gets its
/// own %begin/%end block. Returns true if the server should shut down.
///
/// Consecutive `send`/`send-keys` targeting the same pane are coalesced into
/// a single PTY `write_input` so iTerm2's split arrow-key lists
/// (`send -H 1b; send 0x5b; send -lt D`) arrive as one ESC [ D sequence,
/// while still emitting one %begin/%end per sub-command for the command queue.
#[allow(clippy::too_many_arguments)]
fn handle_control_command(
    client: &mut ClientConn,
    sessions: &mut Vec<Session>,
    line: &str,
    socket_path: &std::path::Path,
    pending_affinities: &mut Option<(usize, String)>,
    // %notify lines to broadcast to all control clients (the handler
    // only sees one client), and a flag requesting status-bar updates.
    pending_notifies: &mut Vec<String>,
    pending_status_bar: &mut bool,
    pending_resync: &mut Vec<(usize, usize)>,
) -> bool {
    crate::log::log(crate::log::Level::Info, &format!("control cmd: {}", line));
    let line = line.trim();
    if line.is_empty() {
        return false;
    }
    let cmds = split_command_list(line);
    // iTerm attach fires several capture-pane rebuilds in one `;`-joined
    // line. Reinject once after the whole list so the final OSC isn't
    // wiped by a later capture (and we don't JPEG-encode TB N times).
    let mut pending_cc_reinject: Vec<u32> = Vec::new();
    let mut i = 0;
    while i < cmds.len() {
        let cmd = cmds[i].trim();
        if cmd.is_empty() {
            i += 1;
            continue;
        }
        let parts: Vec<&str> = cmd.splitn(2, ' ').collect();
        let cmd_name = crate::cmd::canonical_name(parts[0]);

        if cmd_name == "send-keys" {
            // Gather consecutive send-keys to the same target pane.
            let mut coalesced: Vec<u8> = Vec::new();
            let mut n_respond = 0;
            let mut group_loc: Option<(usize, usize, usize)> = None;
            while i < cmds.len() {
                let c = cmds[i].trim();
                if c.is_empty() {
                    i += 1;
                    continue;
                }
                let p: Vec<&str> = c.splitn(2, ' ').collect();
                if crate::cmd::canonical_name(p[0]) != "send-keys" {
                    break;
                }
                let args_str = p.get(1).unwrap_or(&"");
                let (keys, target_str) = parse_send_keys_args(args_str);
                let loc = resolve_pane_target(sessions, client, target_str.as_deref());
                if n_respond == 0 {
                    group_loc = loc;
                } else if loc != group_loc {
                    // Different pane — flush this group first.
                    break;
                }
                coalesced.extend_from_slice(&keys);
                n_respond += 1;
                i += 1;
            }
            if let Some((si, wi, pi)) = group_loc {
                let window = &mut sessions[si].windows[wi];
                if pi < window.panes.len() && !window.panes[pi].exited && !coalesced.is_empty() {
                    let _ = deliver_keys(&mut window.panes[pi], &coalesced);
                }
            }
            for _ in 0..n_respond {
                control_respond(client, &[]);
            }
            continue;
        }

        if handle_single_control_command(
            client,
            sessions,
            cmd,
            socket_path,
            pending_affinities,
            pending_notifies,
            pending_status_bar,
            pending_resync,
            &mut pending_cc_reinject,
        ) {
            flush_pending_cc_reinject(client, sessions, &pending_cc_reinject);
            return true;
        }
        i += 1;
    }
    flush_pending_cc_reinject(client, sessions, &pending_cc_reinject);
    false
}

#[allow(clippy::too_many_arguments)]
fn handle_single_control_command(
    client: &mut ClientConn,
    sessions: &mut Vec<Session>,
    line: &str,
    socket_path: &std::path::Path,
    pending_affinities: &mut Option<(usize, String)>,
    pending_notifies: &mut Vec<String>,
    pending_status_bar: &mut bool,
    pending_resync: &mut Vec<(usize, usize)>,
    pending_cc_reinject: &mut Vec<u32>,
) -> bool {
    let line = line.trim();
    if line.is_empty() {
        return false;
    }

    // Split into command name and args.
    let parts: Vec<&str> = line.splitn(2, ' ').collect();
    let cmd_name = crate::cmd::canonical_name(parts[0]);
    let args_str = parts.get(1).unwrap_or(&"");

    // Helper: send a %begin/%end response with optional output lines.
    let respond = |client: &mut ClientConn, lines: &[&str]| control_respond(client, lines);

    match cmd_name {
        "refresh-client" => {
            // iTerm2 sends: refresh-client -fpause-after=0,wait-exit
            //               refresh-client -C <cols>,<rows>   (client size)
            //               refresh-client -C @N:<cols>x<rows> (per-window)
            let args: Vec<String> = args_str.split_whitespace().map(|s| s.to_string()).collect();
            let parsed = crate::cmd::parse_flags(&args);
            if let Some(sz) = parsed.get("C").or_else(|| parsed.get("size")) {
                // Parse "@N:WxH" or "W,H".
                let (win_target, dims) = match sz.split_once(':') {
                    Some((w, d)) => (Some(w.to_string()), d.to_string()),
                    None => (None, sz.to_string()),
                };
                let (cols, rows) = dims
                    .split_once('x')
                    .or_else(|| dims.split_once(','))
                    .map(|(a, b)| (a.parse::<u16>(), b.parse::<u16>()))
                    .map(|(a, b)| (a.ok(), b.ok()))
                    .unwrap_or((None, None));
                if let (Some(cols), Some(rows)) = (cols, rows) {
                    // iTerm -CC always sends a bare `-C W,H` client size
                    // (often taller by the status row, e.g. 180,50) and then
                    // the real per-window `-C @N:WxH` (e.g. 180x48). Applying
                    // the bare size reflows the PTY before capture/reinject
                    // and the follow-up shrink clips OSC — skip bare on
                    // control clients; @N form still resizes (and new-window
                    // paths send @N sizes right after).
                    if client.is_control && win_target.is_none() {
                        // ignore client-size-only refresh
                    } else {
                        let loc = resolve_target(sessions, client, win_target.as_deref());
                        if let Some((si, wi)) = loc {
                            let window = &mut sessions[si].windows[wi];
                            if cols > 0 && rows > 0 && (window.cols != cols || window.rows != rows)
                            {
                                window.resize(rows, cols);
                                send_control_notify(client, &layout_change_notify(window));
                                // Attach/capture may have reinjected at the
                                // old size; re-paint after the grid moves.
                                if client.is_control {
                                    for p in &window.panes {
                                        if !p.referenced_image_ids().is_empty()
                                            && !pending_cc_reinject.contains(&p.id)
                                        {
                                            pending_cc_reinject.push(p.id);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            respond(client, &[]);
        }
        "show-option" | "show-options" => {
            // iTerm2 queries various options. Respond with empty/default values.
            // Examples: show-option -g -v status, show-option -q -g -v focus-events
            //           show-options -v -s default-terminal, show-options -g message-style
            //           show -v -q -t $N @affinities (session user options)
            let args: Vec<String> = args_str.split_whitespace().map(|s| s.to_string()).collect();
            let parsed = crate::cmd::parse_flags(&args);
            let t = parsed
                .get("t")
                .or_else(|| parsed.get("target"))
                .map(|s| s.to_string());
            // Last positional starting with '@' = session user option.
            let user_opt = parsed
                .positional
                .iter()
                .find(|a| a.starts_with('@'))
                .map(|s| s.to_string());
            if let Some(key) = user_opt {
                let si = resolve_session_target(sessions, client, t.as_deref());
                let stored = si
                    .and_then(|i| sessions.get(i))
                    .and_then(|s| s.options.get(&key))
                    .cloned();
                // Always synthesize @affinities from the live session tree.
                // A stored value from a prior -CC attach can omit windows
                // created later in the TUI and would make iTerm open each
                // missing window as its own OS window.
                let val = if key == "@affinities" {
                    synthesize_affinities(sessions)
                } else {
                    stored.unwrap_or_default()
                };
                if val.is_empty() {
                    respond(client, &[]);
                } else {
                    respond(client, &[val.as_str()]);
                }
            } else if args_str.contains("default-terminal") {
                // The pane inherits the outer TERM (xterm-256color from
                // iTerm). Advertising `screen` makes iTerm's -CC emulator
                // screen-like, so Home/End become `\e[1~` / `\e[4~` — which
                // an xterm shell does not bind (beep, stray `~`).
                respond(client, &["xterm-256color"]);
            } else if args_str.contains("focus-events") {
                respond(client, &["off"]);
            } else if args_str.contains("status") {
                respond(client, &["on"]);
            } else {
                respond(client, &[]);
            }
        }
        "set-option" => {
            // iTerm2 sends: set -t $N @affinities "...", set -t $N @hidden ...
            // Store session user options so they survive reattach.
            let args: Vec<String> = args_str.split_whitespace().map(|s| s.to_string()).collect();
            let parsed = crate::cmd::parse_flags(&args);
            let t = parsed
                .get("t")
                .or_else(|| parsed.get("target"))
                .map(|s| s.to_string());
            if parsed.positional.len() >= 2 && parsed.positional[0].starts_with('@') {
                let key = parsed.positional[0].clone();
                let val = unquote(&parsed.positional[1]).to_string();
                if let Some(si) = resolve_session_target(sessions, client, t.as_deref())
                    && let Some(s) = sessions.get_mut(si)
                {
                    s.options.insert(key.clone(), val.clone());
                    if key == "@affinities" {
                        // iTerm2 assigns each OS window an affinity class of
                        // window ids; windows in a new class belong to a new
                        // session (handled by the caller, which owns `clients`).
                        *pending_affinities = Some((si, val));
                    }
                }
            }
            respond(client, &[]);
        }
        "show-window-options" => {
            // iTerm2 queries: show-window-options -g aggressive-resize
            //                  show-window-options pane-border-format
            respond(client, &[]);
        }
        "set-window-option" => {
            // tmux tools send: set-window-option -t @N remain-on-exit on
            let args = split_args_shell(args_str);
            let parsed = crate::cmd::parse_flags(&args);
            let t = parsed
                .get("t")
                .or_else(|| parsed.get("target"))
                .map(|s| s.to_string());
            if parsed.positional.len() >= 2 {
                let key = unquote(&parsed.positional[0]).to_string();
                let val = unquote(&parsed.positional[1]).to_string();
                if key == "remain-on-exit"
                    && let Some((si, wi)) = resolve_target(sessions, client, t.as_deref())
                    && let Some(w) = sessions.get_mut(si).and_then(|s| s.windows.get_mut(wi))
                {
                    w.remain_on_exit = val != "off";
                }
            }
            // Other window options are accepted as no-ops (lrmux has no
            // per-window option table to store them in).
            respond(client, &[]);
        }
        "set-environment" => {
            // tmux: set-environment [-g] [-u] <name> [value]
            // lrmux applies to the server's process env directly, so
            // `show-environment` and future pane spawns both see it.
            let args = split_args_shell(args_str);
            let mut positional: Vec<String> = Vec::new();
            let mut unset = false;
            for a in &args {
                if a == "-u" {
                    unset = true;
                } else if !a.starts_with('-') {
                    positional.push(a.clone());
                }
            }
            if let Some(name) = positional.first() {
                // Safety: the event loop is single-threaded.
                unsafe {
                    if unset {
                        std::env::remove_var(name);
                    } else if let Some(val) = positional.get(1) {
                        std::env::set_var(name, val);
                    }
                }
            }
            respond(client, &[]);
        }
        "unset-environment" => {
            let args = split_args_shell(args_str);
            if let Some(name) = args.iter().find(|a| !a.starts_with('-')) {
                // Safety: the event loop is single-threaded.
                unsafe { std::env::remove_var(name) };
            }
            respond(client, &[]);
        }
        "show-environment" => {
            // tmux's "server environment": the env the server started with,
            // which new panes inherit. Format: one KEY=value per line.
            let lines: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
            let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
            respond(client, &refs);
        }
        "list-sessions" => {
            // iTerm2 sends: list-sessions -F "<format>"
            let lines: Vec<String> = if let Some(fmt) = extract_format_arg(args_str) {
                sessions
                    .iter()
                    .map(|s| expand_format(&fmt, Some(s), None, socket_path, None))
                    .collect()
            } else {
                sessions
                    .iter()
                    .map(|s| format!("{}: {} (1 windows) [{}x{}]", s.id_str(), s.name, 24, 80))
                    .collect()
            };
            let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
            respond(client, &refs);
        }
        "list-windows" => {
            // iTerm2 sends: list-windows -F "#{socket_path}", -F "#{pid}", etc.
            //               list-windows -F "<window TSV>" -t "$N" (per-session)
            // Without -t, return windows of ALL sessions: lrmux maps each
            // iTerm2 window to its own session, and iTerm2 groups the listed
            // windows into OS windows via their saved affinities.
            let args: Vec<String> = args_str.split_whitespace().map(|s| s.to_string()).collect();
            let parsed = crate::cmd::parse_flags(&args);
            let t = parsed
                .get("t")
                .or_else(|| parsed.get("target"))
                .map(|s| s.to_string());
            let targets: Vec<&Session> = match t.as_deref() {
                Some(t) => resolve_session_target(sessions, client, Some(t))
                    .and_then(|si| sessions.get(si))
                    .into_iter()
                    .collect(),
                None => sessions.iter().collect(),
            };
            let mut lines: Vec<String> = Vec::new();
            if let Some(fmt) = extract_format_arg(args_str) {
                for session in &targets {
                    for w in &session.windows {
                        lines.push(expand_format(
                            &fmt,
                            Some(session),
                            Some(w),
                            socket_path,
                            None,
                        ));
                    }
                }
            } else {
                for session in &targets {
                    for (i, w) in session.windows.iter().enumerate() {
                        lines.push(format!(
                            "{}: {} [{}x{}] (0 panes) {}",
                            i,
                            w.name,
                            24,
                            80,
                            w.id_str()
                        ));
                    }
                }
            }
            let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
            respond(client, &refs);
        }
        "list-panes" => {
            // iTerm2 sends: list-panes -t "%N" -F "key=#{key}..." (per-pane
            // state dump when opening a window — cursor pos, modes, etc.)
            //               list-panes -s -t $N -F "#{pane_id}" (all panes
            //               in session $N)
            // The -t target MUST resolve to the requested pane — iTerm2
            // filters the state dump by pane_id and discards mismatches.
            let args: Vec<String> = args_str.split_whitespace().map(|s| s.to_string()).collect();
            let parsed = crate::cmd::parse_flags(&args);
            let t = parsed
                .get("t")
                .or_else(|| parsed.get("target"))
                .map(|s| s.to_string());
            let session_wide = parsed.get("s").is_some() || args.iter().any(|a| a == "-s");

            if session_wide {
                // -s: list all panes in the target session (or client's).
                let si = resolve_session_target(sessions, client, t.as_deref());
                let lines: Vec<String> = match si.and_then(|i| sessions.get(i)) {
                    Some(s) => {
                        if let Some(fmt) = extract_format_arg(args_str) {
                            let mut lines = Vec::new();
                            for w in &s.windows {
                                for p in &w.panes {
                                    lines.push(expand_format(
                                        &fmt,
                                        Some(s),
                                        Some(w),
                                        socket_path,
                                        Some(p),
                                    ));
                                }
                            }
                            lines
                        } else {
                            s.windows
                                .iter()
                                .enumerate()
                                .flat_map(|(i, w)| {
                                    w.panes.iter().enumerate().map(move |(pi, p)| {
                                        let active =
                                            if pi == w.active_pane { " (active)" } else { "" };
                                        format!(
                                            "{i}.{pi}: [{}x{}] [history 0/0] %{}{active}",
                                            p.cols, p.rows, p.id
                                        )
                                    })
                                })
                                .collect()
                        }
                    }
                    None => Vec::new(),
                };
                let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
                respond(client, &refs);
            } else {
                // -t %N: iTerm2 dumps that specific pane (pane_id must match).
                // -t @N / empty: list every pane in the window.
                let pane_specific = t
                    .as_deref()
                    .map(|s| unquote(s).starts_with('%'))
                    .unwrap_or(false);
                let loc = resolve_pane_target(sessions, client, t.as_deref());
                let lines: Vec<String> = match loc {
                    Some((si, wi, pi)) => {
                        let session = sessions.get(si);
                        let window = session.and_then(|s| s.windows.get(wi));
                        if let (Some(fmt), Some(w)) = (extract_format_arg(args_str), window) {
                            if pane_specific {
                                let p = w.panes.get(pi);
                                vec![expand_format(&fmt, session, Some(w), socket_path, p)]
                            } else {
                                w.panes
                                    .iter()
                                    .map(|p| {
                                        expand_format(&fmt, session, Some(w), socket_path, Some(p))
                                    })
                                    .collect()
                            }
                        } else if let Some(w) = window {
                            w.panes
                                .iter()
                                .enumerate()
                                .map(|(i, p)| {
                                    let active = if i == w.active_pane { " (active)" } else { "" };
                                    format!(
                                        "{i}: [{}x{}] [history 0/0] %{}{active}",
                                        p.cols, p.rows, p.id
                                    )
                                })
                                .collect()
                        } else {
                            Vec::new()
                        }
                    }
                    None => Vec::new(),
                };
                let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
                respond(client, &refs);
            }
        }
        "capture-pane" => {
            // iTerm2 sends: capture-pane -peqJN -t "%N" -S -<n> (history)
            //               capture-pane -p -P -C -t "%N" (pending output)
            // -e requests SGR escapes (colors/attrs), -S -<n> includes scrollback.
            let args: Vec<String> = args_str.split_whitespace().map(|s| s.to_string()).collect();
            // -P asks only for output received since the last %output send.
            // We forward all pane output as %output immediately, so there is
            // never pending output — returning the grid here would make
            // iTerm2 append the whole screen as duplicate B&W history.
            if args.iter().any(|a| {
                a.len() >= 2 && a.starts_with('-') && !a.starts_with("--") && a[1..].contains('P')
            }) {
                respond(client, &[]);
                return false;
            }
            let parsed = crate::cmd::parse_flags(&args);
            let t = parsed
                .get("t")
                .or_else(|| parsed.get("target"))
                .map(|s| s.to_string());
            let caps = crate::cmd::parse_capture_opts(&args, &parsed);
            // tmux `-e` = include SGR; `-c` / `--colors` = include styles in
            // the chosen --format. Without colors, formats emit text only.
            let tmux_e = args.iter().any(|a| {
                a.len() >= 2
                    && a.starts_with('-')
                    && !a.starts_with("--")
                    && a[1..]
                        .chars()
                        .next()
                        .map(|c| c.is_ascii_alphabetic())
                        .unwrap_or(false)
                    && a[1..].contains('e')
            });
            let colors = tmux_e || parsed.has("colors") || parsed.flags.contains_key("c");
            let format = parsed
                .get("format")
                .and_then(|s| super::capture::CaptureFormat::parse(s).ok())
                .unwrap_or(if tmux_e {
                    super::capture::CaptureFormat::Ansi
                } else {
                    super::capture::CaptureFormat::Ascii
                });
            let target =
                resolve_pane_target(sessions, client, t.as_deref()).and_then(|(si, wi, pi)| {
                    sessions
                        .get(si)
                        .and_then(|s| s.windows.get(wi))
                        .and_then(|w| w.panes.get(pi))
                        .map(|p| (si, wi, p))
                });
            let reinject_pane_id = target.as_ref().map(|(_, _, p)| p.id);
            let text = target
                .map(|(si, wi, p)| {
                    let header = super::capture::CaptureHeaderInfo {
                        server: crate::server::server_name().to_string(),
                        session: sessions[si].name.clone(),
                        window_index: wi,
                        window_name: sessions[si].windows[wi].name.clone(),
                        pane_id: p.id,
                        cols: p.cols,
                        rows: p.rows,
                        scrollback_len: p.grid.scrollback.len(),
                    };
                    super::capture::render_pane(
                        p,
                        format,
                        colors,
                        caps.history,
                        caps.include_headers,
                        Some(&header),
                        super::capture::TerminalPalette::default(),
                    )
                })
                .unwrap_or_default();
            if format == super::capture::CaptureFormat::Graphics {
                // Mirror to the server log so we can diagnose without
                // scraping the control-mode %begin block.
                for line in text.lines() {
                    crate::log::info(&format!("gfx-capture: {line}"));
                }
            }
            let lines: Vec<&str> = if text.is_empty() {
                Vec::new()
            } else {
                text.lines().collect()
            };
            respond(client, &lines);
            // Defer OSC reinject until the end of this compound command
            // list — see `pending_cc_reinject` at the top of the handler.
            if format != super::capture::CaptureFormat::Graphics
                && let Some(pid) = reinject_pane_id
                && !pending_cc_reinject.contains(&pid)
            {
                pending_cc_reinject.push(pid);
            }
        }
        "display-message" => {
            // iTerm2 sends: display-message -p "#{version}", "#{pid}", and
            //   display -p -F "<window TSV>" -t @N  (window opener query)
            // tmux tools send: display-message -t @N -p "#W"
            // Resolve -t so the format expands for the requested window;
            // an explicitly bad -t is an error like real tmux.
            let args = split_args_shell(args_str);
            let parsed = crate::cmd::parse_flags(&args);
            let t = parsed
                .get("t")
                .or_else(|| parsed.get("target"))
                .map(|s| s.to_string());
            let loc = resolve_target(sessions, client, t.as_deref());
            if t.is_some() && loc.is_none() {
                control_respond_error(
                    client,
                    &format!("can't find window: {}", unquote(t.as_deref().unwrap_or(""))),
                );
                return false;
            }
            let (si, wi) = loc.unwrap_or((client.session_idx, client.active_window));
            let (session, window) = (
                sessions.get(si),
                sessions.get(si).and_then(|s| s.windows.get(wi)),
            );
            // Format comes from -F "<fmt>" or, with -p, the positional arg.
            let fmt = extract_format_arg(args_str).or_else(|| {
                if parsed.get("p").is_some() {
                    positional_format(&parsed.positional)
                } else {
                    None
                }
            });
            if let Some(fmt) = fmt {
                let text = expand_format(&fmt, session, window, socket_path, None);
                respond(client, &[&text]);
            } else {
                respond(client, &[]);
            }
        }
        "list-keys" => {
            // iTerm2 sends: list-keys (to get key bindings)
            respond(client, &[]);
        }
        "copy-mode" => {
            // iTerm2 sends: copy-mode -q
            respond(client, &[]);
        }
        "new-session" => {
            let args: Vec<String> = args_str.split_whitespace().map(|s| s.to_string()).collect();
            let parsed = crate::cmd::parse_flags(&args);
            let name = parsed
                .get("s")
                .or_else(|| parsed.get("session"))
                .map(|s| s.to_string());
            let cwd = parsed
                .get("c")
                .or_else(|| parsed.get("cwd"))
                .map(|s| s.to_string());

            // Create the session. Default name: basename of -c if given
            // (matches lrmux's cwd-derived session naming), else "session".
            let session_name = name
                .map(|n| unquote(&n).to_string())
                .or_else(|| {
                    cwd.as_deref().and_then(|c| {
                        std::path::Path::new(unquote(c))
                            .file_name()
                            .map(|f| f.to_string_lossy().into_owned())
                    })
                })
                .unwrap_or_else(|| "session".to_string());
            let session_name = ensure_unique_session_name(&session_name, sessions);

            let new_session = if let Some(ref c) = cwd {
                Session::new_in_cwd(session_name, 24, 80, unquote(c))
            } else {
                Session::new(session_name, 24, 80)
            };
            let sid = new_session.id_str();
            let sname = new_session.name.clone();
            sessions.push(new_session);
            let si = sessions.len() - 1;
            client.session_idx = si;
            refresh_affinity_options(sessions);

            send_control_notify(client, "%sessions-changed");
            send_control_notify(client, &format!("%session-changed {} {}", sid, sname));
            let win = &sessions[si].windows[0];
            send_control_notify(client, &format!("%window-add {}", win.id_str()));
            send_control_notify(
                client,
                &format!("%window-renamed {} {}", win.id_str(), win.name),
            );

            respond(client, &[]);
        }
        "send-keys" => {
            let (keys, target_str) = parse_send_keys_args(args_str);
            let loc = resolve_pane_target(sessions, client, target_str.as_deref());
            let Some((si, wi, pi)) = loc else {
                respond(client, &[]);
                return false;
            };
            let window = &mut sessions[si].windows[wi];
            if pi < window.panes.len() && !window.panes[pi].exited {
                let _ = deliver_keys(&mut window.panes[pi], &keys);
            }
            respond(client, &[]);
        }
        "send-event" => {
            // lrmux extension (tmux has no analog): inject synthetic
            // mouse/focus events — same arg syntax as the CLI.
            let args = split_args_shell(args_str);
            let parsed = crate::cmd::parse_flags(&args);
            match crate::cmd::build_input_events(&parsed) {
                Ok(events) => {
                    let target_str = parsed
                        .get("t")
                        .or_else(|| parsed.get("target"))
                        .map(|s| s.to_string());
                    if let Some((si, wi, pi)) =
                        resolve_pane_target(sessions, client, target_str.as_deref())
                    {
                        let window = &mut sessions[si].windows[wi];
                        if pi < window.panes.len()
                            && !window.panes[pi].exited
                            && let Ok(data) = encode_input_events(&window.panes[pi], &events)
                        {
                            let _ = window.panes[pi].write_input(&data);
                        }
                    }
                }
                Err(e) => crate::log::warn(&format!("control send-event: {e}")),
            }
            respond(client, &[]);
        }
        "kill-server" => {
            respond(client, &[]);
            send_control_notify(client, "%exit");
            // Signal the event loop to shut down gracefully (SIGHUP
            // children, save state, remove the socket) instead of
            // exit(0), which would orphan shells and skip cleanup.
            return true;
        }
        "new-window" => {
            // iTerm2 sends: new-window -PF '#{window_id}' -c '#{pane_current_path}'
            // tmux tools send:  new-window -d -P -F '#{window_id}' -n <name>
            //                   [-e K=V]... [shell-command]
            // -P means "print": the response expands -F (default
            // #{window_id}) so callers can register the @N id.
            let args = split_args_shell(args_str);
            let mut name: Option<String> = None;
            let mut target: Option<String> = None;
            let mut cwd: Option<String> = None;
            let mut fmt: Option<String> = None;
            let mut print = false;
            let mut env: Vec<(String, String)> = Vec::new();
            let mut positional: Vec<String> = Vec::new();
            let mut i = 0;
            while i < args.len() {
                let a = &args[i];
                if a.starts_with('-') && a.len() > 1 && a != "-" {
                    // Combined short flags: -dP, -PF — boolean flags consume
                    // a char, value flags take the rest or the next arg.
                    let mut chars = a[1..].chars().peekable();
                    while let Some(f) = chars.next() {
                        match f {
                            'd' | 'a' | 'k' => {}
                            'P' => print = true,
                            'n' | 't' | 'c' | 'F' | 'e' => {
                                let rest: String = chars.collect();
                                let v = if !rest.is_empty() {
                                    rest
                                } else {
                                    i += 1;
                                    args.get(i).cloned().unwrap_or_default()
                                };
                                match f {
                                    'n' => name = Some(v),
                                    't' => target = Some(v),
                                    'c' => cwd = Some(v),
                                    'F' => fmt = Some(v),
                                    'e' => {
                                        if let Some((k, val)) = v.split_once('=') {
                                            env.push((k.to_string(), val.to_string()));
                                        }
                                    }
                                    _ => {}
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                } else {
                    positional.push(a.clone());
                }
                i += 1;
            }

            // Create the window in the -t session ("$N" or "$N:+"), else
            // the client's session.
            let si = target
                .as_deref()
                .map(|t| t.split(':').next().unwrap_or(t).to_string())
                .and_then(|t| resolve_session_target(sessions, client, Some(&t)))
                .unwrap_or(client.session_idx);
            let mut wid_str = String::new();
            if si < sessions.len() {
                // iTerm sizes the OS window to the new tab's reported
                // width/height. Copy the focused window, not whichever
                // window happens to be first in the session — that first
                // window is often another iTerm window that was never
                // resized, and the tab the user just shrank jumps back.
                let prefer = (si == client.session_idx).then_some(client.active_window);
                let sizes: Vec<(u16, u16)> = sessions[si]
                    .windows
                    .iter()
                    .map(|w| (w.rows, w.cols))
                    .collect();
                let (rows, cols) = pick_new_window_size(&sizes, prefer);
                let session = &mut sessions[si];
                let command = positional.join(" ");
                // An explicit -n name is user intent — automatic-rename
                // must not overwrite it.
                let name_locked = name.is_some();
                let wname = name.unwrap_or_else(|| {
                    if command.is_empty() {
                        "shell".to_string()
                    } else {
                        crate::server::session::default_window_name_for_command(&command)
                    }
                });
                let mut win = if command.is_empty() {
                    match cwd.as_deref() {
                        Some(c) => Window::new_in_cwd(rows, cols, wname, c, session.id),
                        None => Window::new(rows, cols, wname, session.id),
                    }
                } else {
                    Window::new_with_command(
                        rows,
                        cols,
                        wname,
                        &command,
                        cwd.as_deref(),
                        session.id,
                        &env,
                    )
                };
                win.name_locked = name_locked;
                wid_str = win.id_str();
                let wname = win.name.clone();
                let layout_notify = layout_change_notify(&win);
                let pane_notify = window_pane_changed_notify(&win);
                session.windows.push(win);
                // Broadcast so a long-lived -CC client learns about windows
                // created by a transient tmux/CLI control connection.
                pending_notifies.push(format!("%window-add {wid_str}"));
                pending_notifies.push(format!("%window-renamed {wid_str} {wname}"));
                pending_notifies.push(layout_notify);
                pending_notifies.push(pane_notify);
            }
            if !wid_str.is_empty() {
                refresh_affinity_options(sessions);
            }
            if print && !wid_str.is_empty() {
                let fmt = fmt.unwrap_or_else(|| "#{window_id}".to_string());
                let text = expand_format(
                    &fmt,
                    sessions.get(si),
                    sessions
                        .get(si)
                        .and_then(|s| s.windows.iter().find(|w| w.id_str() == wid_str)),
                    socket_path,
                    None,
                );
                respond(client, &[text.as_str()]);
            } else {
                respond(client, &[]);
            }
        }
        "kill-window" => {
            let args = split_args_shell(args_str);
            let parsed = crate::cmd::parse_flags(&args);
            let t = parsed
                .get("t")
                .or_else(|| parsed.get("target"))
                .map(|s| s.to_string());
            let loc = resolve_target(sessions, client, t.as_deref());
            if t.is_some() && loc.is_none() {
                control_respond_error(
                    client,
                    &format!("can't find window: {}", unquote(t.as_deref().unwrap_or(""))),
                );
                return false;
            }
            if let Some((si, wi)) = loc
                && si < sessions.len()
                && wi < sessions[si].windows.len()
            {
                let window = &mut sessions[si].windows[wi];
                for p in &window.panes {
                    if !p.exited {
                        unsafe {
                            libc::kill(p.pty.child_pid.into(), libc::SIGHUP);
                        }
                    }
                }
                let wid = window.id_str();
                sessions[si].windows.remove(wi);
                refresh_affinity_options(sessions);
                pending_notifies.push(format!("%window-close {wid}"));
                if client.session_idx == si && client.active_window >= sessions[si].windows.len() {
                    client.active_window = sessions[si].windows.len().saturating_sub(1);
                }
            }
            respond(client, &[]);
        }
        "kill-pane" => {
            let args = split_args_shell(args_str);
            let parsed = crate::cmd::parse_flags(&args);
            let t = parsed
                .get("t")
                .or_else(|| parsed.get("target"))
                .map(|s| s.to_string());
            let loc = resolve_pane_target(sessions, client, t.as_deref());
            if t.is_some() && loc.is_none() {
                control_respond_error(
                    client,
                    &format!("can't find pane: {}", unquote(t.as_deref().unwrap_or(""))),
                );
                return false;
            }
            if let Some((si, wi, pi)) = loc
                && si < sessions.len()
                && wi < sessions[si].windows.len()
                && pi < sessions[si].windows[wi].panes.len()
            {
                use crate::server::window::Removed;
                let pane_id = sessions[si].windows[wi].panes[pi].id;
                if !sessions[si].windows[wi].panes[pi].exited {
                    let pid = sessions[si].windows[wi].panes[pi].pty.child_pid;
                    crate::pty::kill_child(pid, libc::SIGHUP);
                }
                let wid = sessions[si].windows[wi].id_str();
                match sessions[si].windows[wi].remove_pane(pane_id) {
                    Some(Removed::Pane) => {
                        let w = &sessions[si].windows[wi];
                        pending_notifies.push(layout_change_notify(w));
                        pending_notifies.push(window_pane_changed_notify(w));
                    }
                    Some(Removed::WindowEmpty) | None => {
                        sessions[si].windows.remove(wi);
                        refresh_affinity_options(sessions);
                        pending_notifies.push(format!("%window-close {wid}"));
                        if client.session_idx == si
                            && client.active_window >= sessions[si].windows.len()
                        {
                            client.active_window = sessions[si].windows.len().saturating_sub(1);
                        }
                    }
                }
            }
            respond(client, &[]);
        }
        "select-window" => {
            let args: Vec<String> = args_str.split_whitespace().map(|s| s.to_string()).collect();
            let parsed = crate::cmd::parse_flags(&args);
            let t = parsed
                .get("t")
                .or_else(|| parsed.get("target"))
                .map(|s| s.to_string());
            if let Some((si, wi)) = resolve_target(sessions, client, t.as_deref()) {
                client.session_idx = si;
                client.active_window = wi;
            }
            respond(client, &[]);
        }
        "select-pane" => {
            // Focus a pane inside its window; iTerm2 tracks via
            // %window-pane-changed.
            let args = split_args_shell(args_str);
            let parsed = crate::cmd::parse_flags(&args);
            let t = parsed
                .get("t")
                .or_else(|| parsed.get("target"))
                .map(|s| s.to_string());
            if let Some((si, wi, pi)) = resolve_pane_target(sessions, client, t.as_deref())
                && si < sessions.len()
                && wi < sessions[si].windows.len()
                && pi < sessions[si].windows[wi].panes.len()
            {
                client.session_idx = si;
                client.active_window = wi;
                let pane_id = sessions[si].windows[wi].panes[pi].id;
                sessions[si].windows[wi].focus_pane(pane_id);
                send_control_notify(
                    client,
                    &window_pane_changed_notify(&sessions[si].windows[wi]),
                );
            }
            respond(client, &[]);
        }
        "split-window" => {
            // iTerm2: split-window -h|-v -t %N [-c path] [-P -F '#{pane_id}']
            // tmux -h = left|right (Horizontal); -v = top/bottom (Vertical).
            let args = split_args_shell(args_str);
            let mut horizontal = false;
            let mut vertical = false;
            let mut target: Option<String> = None;
            let mut cwd: Option<String> = None;
            let mut fmt: Option<String> = None;
            let mut print = false;
            let mut positional: Vec<String> = Vec::new();
            let mut i = 0;
            while i < args.len() {
                let a = &args[i];
                if a.starts_with('-') && a.len() > 1 && a != "-" {
                    let mut chars = a[1..].chars().peekable();
                    while let Some(f) = chars.next() {
                        match f {
                            'h' => horizontal = true,
                            'v' => vertical = true,
                            'd' | 'b' | 'f' | 'I' | 'l' => {}
                            'P' => print = true,
                            't' | 'c' | 'F' | 'e' => {
                                let rest: String = chars.collect();
                                let v = if !rest.is_empty() {
                                    rest
                                } else {
                                    i += 1;
                                    args.get(i).cloned().unwrap_or_default()
                                };
                                match f {
                                    't' => target = Some(v),
                                    'c' => cwd = Some(v),
                                    'F' => fmt = Some(v),
                                    _ => {}
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                } else {
                    positional.push(a.clone());
                }
                i += 1;
            }
            let dir = if horizontal && !vertical {
                crate::layout::SplitDir::Horizontal
            } else {
                // Default matches tmux: vertical (top/bottom).
                crate::layout::SplitDir::Vertical
            };
            let loc = resolve_pane_target(sessions, client, target.as_deref());
            let mut new_pane_id: Option<u32> = None;
            if let Some((si, wi, pi)) = loc
                && si < sessions.len()
                && wi < sessions[si].windows.len()
                && pi < sessions[si].windows[wi].panes.len()
            {
                let session_id = sessions[si].id;
                let target_pane = sessions[si].windows[wi].panes[pi].id;
                // Prefer explicit -c; else inherit the target pane's cwd.
                let split_cwd = cwd.or_else(|| {
                    let p = &sessions[si].windows[wi].panes[pi];
                    if p.exited {
                        None
                    } else {
                        crate::pty::child_cwd_full(p.pty.child_pid)
                    }
                });
                // Custom command: not common from iTerm2; spawn shell for now
                // when positional command is empty (usual case).
                let _cmd = positional.join(" ");
                new_pane_id = sessions[si].windows[wi].split(
                    dir,
                    session_id,
                    Some(target_pane),
                    split_cwd.as_deref(),
                );
                if new_pane_id.is_some() {
                    let w = &sessions[si].windows[wi];
                    send_control_notify(client, &layout_change_notify(w));
                    send_control_notify(client, &window_pane_changed_notify(w));
                    pending_resync.push((si, wi));
                    *pending_status_bar = true;
                }
            }
            if print {
                if let Some(pid) = new_pane_id {
                    let fmt = fmt.unwrap_or_else(|| "#{pane_id}".to_string());
                    let text = fmt.replace("#{pane_id}", &format!("%{pid}"));
                    respond(client, &[text.as_str()]);
                } else {
                    control_respond_error(client, "split-window failed");
                    return false;
                }
            } else {
                respond(client, &[]);
            }
        }
        "resize-pane" => {
            // iTerm2 drag: resize-pane -L|-R|-U|-D -t "%N" <cells>
            // Also: resize-pane -Z -t "%N" (zoom).
            let args = split_args_shell(args_str);
            let mut dir: Option<crate::layout::FocusDir> = None;
            let mut zoom = false;
            let mut target: Option<String> = None;
            let mut amount: u16 = 1;
            let mut i = 0;
            while i < args.len() {
                let a = &args[i];
                if a.starts_with('-') && a.len() > 1 && a != "-" {
                    let mut chars = a[1..].chars().peekable();
                    while let Some(f) = chars.next() {
                        match f {
                            'L' => dir = Some(crate::layout::FocusDir::Left),
                            'R' => dir = Some(crate::layout::FocusDir::Right),
                            'U' => dir = Some(crate::layout::FocusDir::Up),
                            'D' => dir = Some(crate::layout::FocusDir::Down),
                            'Z' => zoom = true,
                            't' => {
                                let rest: String = chars.collect();
                                target = Some(if !rest.is_empty() {
                                    rest
                                } else {
                                    i += 1;
                                    args.get(i).cloned().unwrap_or_default()
                                });
                                break;
                            }
                            // -x/-y absolute sizes: ignored for now (drag uses -L/R/U/D).
                            'x' | 'y' => {
                                let rest: String = chars.collect();
                                if rest.is_empty() {
                                    i += 1;
                                }
                                break;
                            }
                            _ => {}
                        }
                    }
                } else if let Ok(n) = a.parse::<u16>() {
                    amount = n.max(1);
                }
                i += 1;
            }
            let loc = resolve_pane_target(sessions, client, target.as_deref());
            if let Some((si, wi, pi)) = loc
                && si < sessions.len()
                && wi < sessions[si].windows.len()
                && pi < sessions[si].windows[wi].panes.len()
            {
                let pane_id = sessions[si].windows[wi].panes[pi].id;
                let changed = if zoom {
                    // Must focus the -t pane (not whatever iTerm had
                    // selected) and emit %window-pane-changed — otherwise
                    // iTerm keeps the old active pane and appears to zoom
                    // the focused one / fails to unzoom on the next -Z.
                    sessions[si].windows[wi].zoom_pane(pane_id)
                } else if let Some(d) = dir {
                    sessions[si].windows[wi].resize_pane_border(pane_id, d, amount)
                } else {
                    false
                };
                if changed {
                    client.session_idx = si;
                    client.active_window = wi;
                    let w = &sessions[si].windows[wi];
                    // Emit before the chained `list-windows` in the same
                    // control line so iTerm adopts the new active pane
                    // (and Z flag) before it parses the window list.
                    send_control_notify(client, &layout_change_notify(w));
                    send_control_notify(client, &window_pane_changed_notify(w));
                    pending_resync.push((si, wi));
                    *pending_status_bar = true;
                }
            }
            respond(client, &[]);
        }
        "select-layout" => {
            // iTerm2 / tmux: select-layout -t @N even-horizontal|tiled|…
            // Raw layout strings (checksum,WxH,…) are ignored — drag uses resize-pane.
            let args = split_args_shell(args_str);
            let mut target: Option<String> = None;
            let mut name: Option<String> = None;
            let mut i = 0;
            while i < args.len() {
                let a = &args[i];
                if a == "-t" || a == "-target" {
                    target = args.get(i + 1).cloned();
                    i += 1;
                } else if let Some(rest) = a.strip_prefix("-t") {
                    if !rest.is_empty() {
                        target = Some(rest.to_string());
                    } else {
                        target = args.get(i + 1).cloned();
                        i += 1;
                    }
                } else if a.starts_with('-') && a.len() > 1 {
                    // -E etc. ignored
                } else {
                    name = Some(a.clone());
                }
                i += 1;
            }
            let loc = resolve_target(sessions, client, target.as_deref());
            if let (Some((si, wi)), Some(name)) = (loc, name.as_deref())
                && si < sessions.len()
                && wi < sessions[si].windows.len()
                && !name.contains(',')
                && sessions[si].windows[wi].select_layout_named(name)
            {
                let w = &sessions[si].windows[wi];
                send_control_notify(client, &layout_change_notify(w));
                pending_resync.push((si, wi));
                *pending_status_bar = true;
            }
            respond(client, &[]);
        }
        "rename-window" => {
            // rename-window [-t target] <name>. An explicit rename locks
            // the name: automatic-rename must not overwrite it.
            let mut name: Option<String> = None;
            let mut target: Option<String> = None;
            let rargs: Vec<String> = args_str.split_whitespace().map(|s| s.to_string()).collect();
            let mut i = 0;
            while i < rargs.len() {
                let a = &rargs[i];
                if a == "-t" {
                    target = rargs.get(i + 1).cloned();
                    i += 1;
                } else if !a.starts_with('-') {
                    name = Some(a.clone());
                }
                i += 1;
            }
            if let Some(n) = name {
                let loc = target
                    .as_deref()
                    .map(|t| resolve_target(sessions, client, Some(t)))
                    .unwrap_or(Some((client.session_idx, client.active_window)));
                if let Some((si, wi)) = loc
                    && si < sessions.len()
                    && wi < sessions[si].windows.len()
                {
                    let w = &mut sessions[si].windows[wi];
                    w.name = n;
                    w.name_locked = true;
                    pending_notifies.push(format!("%window-renamed {} {}", w.id_str(), w.name));
                    *pending_status_bar = true;
                }
            }
            respond(client, &[]);
        }
        "detach-client" => {
            // Real tmux -CC on detach: %begin/%end (flags=1), then %exit,
            // then the client process exits. %client-detached is only sent
            // to *other* control clients.
            respond(client, &[]);
            send_control_notify(client, "%exit");
            client.close_when_idle = true;
        }
        _ => {
            // Unknown command — respond with empty %begin/%end (not error)
            // so iTerm2 doesn't give up and exit tmux mode.
            respond(client, &[]);
        }
    }
    false
}

/// Parse send-keys flags: -H (hex args), -l (literal), -t <target>.
/// Combined forms like "-lt" / "-H" come from iTerm2.
///
/// Args are shell-split so iTerm2's quoted key names under
/// modifyOtherKeys (`send -t %N 'C-d'`) decode to control bytes instead
/// of writing the literal text `C-d` into the pane (Claude Code path).
/// Returns (key bytes, optional target string).
fn parse_send_keys_args(args_str: &str) -> (Vec<u8>, Option<String>) {
    let args = split_args_shell(args_str);
    let mut hex_mode = false;
    let mut literal_mode = false;
    let mut target_str: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.starts_with('-') && a.len() > 1 {
            let flags = &a[1..];
            if flags == "t" || (flags.ends_with('t') && flags.len() > 1) {
                // -t or -Xt: takes next arg as target.
                if i + 1 < args.len() {
                    target_str = Some(args[i + 1].clone());
                    i += 1;
                }
            }
            if flags.contains('H') {
                hex_mode = true;
            }
            if flags.contains('l') {
                literal_mode = true;
            }
        } else {
            positionals.push(a.clone());
        }
        i += 1;
    }
    let keys = if hex_mode {
        // -H: each positional is hex-encoded bytes ("0d", "1b", "0d0a").
        let mut out = Vec::new();
        for h in &positionals {
            let h = h.trim();
            let mut j = 0;
            while j + 2 <= h.len() {
                if let Ok(b) = u8::from_str_radix(&h[j..j + 2], 16) {
                    out.push(b);
                }
                j += 2;
            }
        }
        out
    } else if literal_mode {
        let mut out = Vec::new();
        for p in &positionals {
            out.extend_from_slice(p.as_bytes());
        }
        out
    } else {
        crate::cmd::parse_tmux_keys(&positionals)
    };
    (keys, target_str)
}

/// Find a session by name (or return the first if name is None).
fn find_session(sessions: &[Session], name: &Option<String>) -> Option<usize> {
    match name {
        Some(n) => sessions
            .iter()
            .position(|s| s.name == *n || s.id_str() == *n),
        None => Some(0),
    }
}

/// Resolve a NewWindowIn session spec: session name or "$id" (the form
/// `LRMUX_SESSION` exports to panes so nested `lrmux` commands target
/// the pane's own session).
fn resolve_newwin_session(sessions: &[Session], spec: &str) -> Option<usize> {
    find_session(sessions, &Some(spec.to_string()))
}

/// Size for a control-mode `new-window`.
///
/// `prefer` is the client's active window when the new window is created
/// in the session that client is viewing. A missing or stale index falls
/// back to the last window, then to 24×80.
fn pick_new_window_size(sizes: &[(u16, u16)], prefer: Option<usize>) -> (u16, u16) {
    prefer
        .and_then(|i| sizes.get(i).copied())
        .or_else(|| sizes.last().copied())
        .unwrap_or((24, 80))
}

/// Find a window by index (or return the first if index is None).
fn find_window(session: &Session, index: &Option<String>) -> Option<usize> {
    match index {
        Some(i) => {
            if let Some(id) = i.strip_prefix('@') {
                // Window id @N.
                session
                    .windows
                    .iter()
                    .position(|w| w.id_str() == *i || w.id.to_string() == id)
                    .or_else(|| i.parse::<usize>().ok())
            } else {
                i.parse::<usize>().ok()
            }
        }
        None => Some(0),
    }
}

/// Strip one layer of surrounding quotes — iTerm2 sends -t "%1" / -t @5
/// with literal quotes that must not confuse target parsing.
fn unquote(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\''))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Resolve a tmux -t target to (session_idx, window_idx).
/// Pane ids (`%N`) resolve to the containing window (active pane unchanged).
/// Prefer [`resolve_pane_target`] when the specific pane matters.
fn resolve_target(
    sessions: &[Session],
    client: &ClientConn,
    target: Option<&str>,
) -> Option<(usize, usize)> {
    resolve_pane_target(sessions, client, target).map(|(si, wi, _)| (si, wi))
}

/// Resolve a tmux -t target to (session_idx, window_idx, pane_idx).
/// "%N" = exact pane; "@N"/session forms use that window's active pane;
/// empty = client's session + active window + that window's active pane.
fn resolve_pane_target(
    sessions: &[Session],
    client: &ClientConn,
    target: Option<&str>,
) -> Option<(usize, usize, usize)> {
    let t = unquote(target.unwrap_or(""));
    if t.is_empty() {
        let si = client.session_idx;
        let wi = client.active_window.min(
            sessions
                .get(si)
                .map(|s| s.windows.len().saturating_sub(1))
                .unwrap_or(0),
        );
        let pi = sessions.get(si)?.windows.get(wi)?.active_pane;
        return Some((si, wi, pi));
    }
    if let Some(pid) = t.strip_prefix('%') {
        let pid = pid.parse::<u32>().ok()?;
        return find_pane_by_id(sessions, pid);
    }
    if t.starts_with('@') {
        for (si, s) in sessions.iter().enumerate() {
            if let Some(wi) = find_window(s, &Some(t.to_string())) {
                let pi = s.windows[wi].active_pane;
                return Some((si, wi, pi));
            }
        }
        return None;
    }
    if t.starts_with('$') {
        let si = resolve_session_target(sessions, client, Some(t))?;
        if sessions[si].windows.is_empty() {
            return None;
        }
        let pi = sessions[si].windows[0].active_pane;
        return Some((si, 0, pi));
    }
    let parsed = crate::cmd::Target::parse(t);
    let si = find_session(sessions, &parsed.session).or(Some(client.session_idx))?;
    let wi = find_window(&sessions[si], &parsed.window)?;
    let pi = sessions[si].windows[wi].active_pane;
    Some((si, wi, pi))
}

/// `%layout-change` notification in the form iTerm2 expects:
/// `%layout-change window-id layout visible-layout flags`
fn layout_change_notify(window: &Window) -> String {
    format!(
        "%layout-change {} {} {} {}",
        window.id_str(),
        window.layout_str(),
        window.visible_layout_str(),
        window.flags_str()
    )
}

fn window_pane_changed_notify(window: &Window) -> String {
    format!(
        "%window-pane-changed {} %{}",
        window.id_str(),
        window.pane().id
    )
}

#[cfg(test)]
mod cursor_key_tests {
    use super::translate_cursor_keys;

    #[test]
    fn screen_home_end_become_xterm_ss3_when_app_cursor() {
        assert_eq!(translate_cursor_keys(b"\x1b[1~", true), b"\x1bOH".to_vec());
        assert_eq!(translate_cursor_keys(b"\x1b[4~", true), b"\x1bOF".to_vec());
    }

    #[test]
    fn screen_home_end_become_csi_when_normal_cursor() {
        assert_eq!(
            translate_cursor_keys(b"\x1b[1~\x1b[4~", false),
            b"\x1b[H\x1b[F".to_vec()
        );
    }

    #[test]
    fn arrows_only_rewrite_in_app_cursor_mode() {
        assert_eq!(translate_cursor_keys(b"\x1b[D", false), b"\x1b[D".to_vec());
        assert_eq!(translate_cursor_keys(b"\x1b[D", true), b"\x1bOD".to_vec());
    }
}

#[cfg(test)]
mod layout_change_tests {
    #[test]
    fn layout_change_line_shape_with_zoom_flag() {
        // Mirrors layout_change_notify: visible layout + Z when zoomed.
        let layout = "aaaa,80x24,0,0,1{40x24,0,0,1,40x24,41,0,2}";
        let visible = "bbbb,80x24,0,0,1";
        let line = format!("%layout-change @7 {layout} {visible} *Z");
        let parts: Vec<_> = line.split_whitespace().collect();
        assert_eq!(parts[0], "%layout-change");
        assert_eq!(parts[1], "@7");
        assert_eq!(parts[2], layout);
        assert_eq!(parts[3], visible);
        assert_eq!(parts[4], "*Z");
        assert_ne!(parts[2], parts[3]);
    }

    #[test]
    fn zoom_action_matrix_matches_tmux() {
        // (zoomed, active, target) → stay zoomed? same active?
        // not zoomed + target → zoom target
        // zoomed + same → unzoom
        // zoomed + other → stay zoomed, active=other
        fn decide(zoomed: bool, active: u32, target: u32) -> (bool, u32) {
            if zoomed && active == target {
                (false, active)
            } else {
                // not zoomed, or zoomed onto another pane: zoom/stay zoomed
                (true, target)
            }
        }
        assert_eq!(decide(false, 0, 1), (true, 1));
        assert_eq!(decide(true, 1, 1), (false, 1));
        assert_eq!(decide(true, 1, 0), (true, 0));
    }
}

#[cfg(test)]
mod affinity_tests {
    use super::{
        affinities_would_atomize, affinities_would_peel_siblings, synthesize_affinity_classes,
    };

    #[test]
    fn synthesize_one_class_per_session() {
        assert_eq!(
            synthesize_affinity_classes(&[vec![8, 12], vec![13]]),
            "8,12; 13;"
        );
        assert_eq!(synthesize_affinity_classes(&[vec![1]]), "1;");
        assert_eq!(synthesize_affinity_classes(&[vec![]]), "");
    }

    #[test]
    fn atomize_detects_full_partition_into_singletons() {
        // Stale iTerm: two windows of one session each opened as OS windows.
        assert!(affinities_would_atomize(
            &[vec![8, 12]],
            &[vec![8], vec![12]]
        ));
        assert!(affinities_would_peel_siblings(
            &[vec![8, 12]],
            &[vec![8], vec![12]]
        ));
    }

    #[test]
    fn peel_detects_post_window_add_echo() {
        // After %window-add, iTerm parks the new id alone; siblings stay
        // together. Same shape as ⌘N — must refuse so the tab stays put.
        assert!(!affinities_would_atomize(
            &[vec![8, 12, 15]],
            &[vec![8, 12], vec![15]]
        ));
        assert!(affinities_would_peel_siblings(
            &[vec![8, 12, 15]],
            &[vec![8, 12], vec![15]]
        ));
        // Log repro: server-provisioning windows + new @7 alone.
        assert!(affinities_would_peel_siblings(
            &[vec![0, 1, 2, 7], vec![3, 4, 5], vec![8, 11]],
            &[vec![1, 2], vec![3, 4, 6], vec![7]]
        ));
    }

    #[test]
    fn peel_allows_merge_and_singleton_moves() {
        assert!(!affinities_would_atomize(
            &[vec![8], vec![12]],
            &[vec![8, 12]]
        ));
        assert!(!affinities_would_peel_siblings(
            &[vec![8], vec![12]],
            &[vec![8, 12]]
        ));
        // Singleton session relocated into another class — not a sibling peel.
        assert!(!affinities_would_peel_siblings(
            &[vec![8, 12], vec![15]],
            &[vec![8, 12, 15]]
        ));
    }
}

#[cfg(test)]
mod escape_output_tests {
    use super::{escape_output, parse_send_keys_args, split_args_shell};

    #[test]
    fn preserves_box_drawing() {
        let dash = "─".as_bytes(); // E2 94 80
        assert_eq!(escape_output(dash), "─");
        let line = "────────────────────".as_bytes();
        assert_eq!(escape_output(line), "────────────────────");
    }

    #[test]
    fn never_emits_replacement_char() {
        // Incomplete leading byte of ─ — must be octal, not U+FFFD.
        let out = escape_output(&[0xE2]);
        assert!(!out.contains('\u{FFFD}'), "got {out:?}");
        assert_eq!(out, "\\342");

        let out = escape_output(&[0xE2, 0x94]);
        assert!(!out.contains('\u{FFFD}'), "got {out:?}");
        assert_eq!(out, "\\342\\224");
    }

    #[test]
    fn split_box_drawing_reassembles_via_octal() {
        // Simulate two %output payloads after a bad split; concatenating the
        // decoded escapes yields the original UTF-8 for ─.
        let a = escape_output(&[0xE2]);
        let b = escape_output(&[0x94, 0x80]);
        let mut bytes = Vec::new();
        for part in [a.as_str(), b.as_str()] {
            let mut chars = part.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    let o1 = chars.next().unwrap().to_digit(8).unwrap();
                    let o2 = chars.next().unwrap().to_digit(8).unwrap();
                    let o3 = chars.next().unwrap().to_digit(8).unwrap();
                    bytes.push(((o1 << 6) | (o2 << 3) | o3) as u8);
                } else {
                    let mut buf = [0u8; 4];
                    bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
            }
        }
        assert_eq!(std::str::from_utf8(&bytes).unwrap(), "─");
    }

    #[test]
    fn escapes_controls_and_backslash() {
        assert_eq!(escape_output(b"a\nb\\c"), "a\\012b\\134c");
    }

    #[test]
    fn split_args_shell_quotes() {
        assert_eq!(
            split_args_shell("-d -P -F '#{window_id}' -n 'my name' run --all"),
            vec![
                "-d",
                "-P",
                "-F",
                "#{window_id}",
                "-n",
                "my name",
                "run",
                "--all"
            ]
        );
        assert_eq!(
            split_args_shell("-e A=1 -e 'B=x y' \"cmd \\\"q\\\"\""),
            vec!["-e", "A=1", "-e", "B=x y", "cmd \"q\""]
        );
        assert_eq!(split_args_shell(""), Vec::<String>::new());
    }

    #[test]
    fn send_keys_quoted_ctrl_names_from_iterm2() {
        // Claude / modifyOtherKeys: iTerm2 sends `send -t %N 'C-d'`.
        let (keys, target) = parse_send_keys_args("-t %1 'C-d'");
        assert_eq!(keys, vec![0x04]);
        assert_eq!(target.as_deref(), Some("%1"));

        let (keys, _) = parse_send_keys_args("-t '%2' 'C-Space'");
        assert_eq!(keys, vec![0x00]);

        // Shift-Tab / Ctrl-Backspace arrive quoted the same way.
        let (keys, _) = parse_send_keys_args("-t %0 'S-Tab'");
        assert_eq!(keys, b"\x1b[Z".to_vec());
        let (keys, _) = parse_send_keys_args("-t %0 'C-BSpace'");
        assert_eq!(keys, b"\x1b[27;5;127~".to_vec());

        // Unquoted forms still work (shell path / older iTerm2).
        let (keys, _) = parse_send_keys_args("-t %0 C-d");
        assert_eq!(keys, vec![0x04]);
        let (keys, _) = parse_send_keys_args("-t %0 C-Space");
        assert_eq!(keys, vec![0x00]);

        // -l skips key-name lookup.
        let (keys, _) = parse_send_keys_args("-lt %0 C-d");
        assert_eq!(keys, b"C-d".to_vec());

        // -H hex path unchanged.
        let (keys, _) = parse_send_keys_args("-t %0 -H 04");
        assert_eq!(keys, vec![0x04]);
    }
}

/// Resolve a session target: "$N" = session id, "name" = session name,
/// None = the client's current session.
fn resolve_session_target(
    sessions: &[Session],
    client: &ClientConn,
    target: Option<&str>,
) -> Option<usize> {
    match unquote(target.unwrap_or("")) {
        "" => Some(client.session_idx),
        t if t.starts_with('$') => {
            let id = t.strip_prefix('$')?.parse::<u32>().ok()?;
            sessions.iter().position(|s| s.id == id)
        }
        t => find_session(sessions, &Some(t.to_string())),
    }
}

#[cfg(test)]
mod new_window_size_tests {
    use super::pick_new_window_size;

    #[test]
    fn new_tab_keeps_the_focused_window_size() {
        // First window is another iTerm window still at 238×54. The user
        // shrank the focused window to 144×48, then opened a tab there.
        let sizes = [(54, 238), (48, 151), (48, 144)];
        assert_eq!(pick_new_window_size(&sizes, Some(2)), (48, 144));
        // The old behavior copied the first window and iTerm grew the
        // OS window back to 238 columns.
        assert_ne!(pick_new_window_size(&sizes, Some(2)), sizes[0]);
    }

    #[test]
    fn stale_active_index_falls_back_to_the_last_window() {
        let sizes = [(54, 238), (48, 144)];
        assert_eq!(pick_new_window_size(&sizes, Some(9)), (48, 144));
        assert_eq!(pick_new_window_size(&[], Some(0)), (24, 80));
    }
}

#[cfg(test)]
mod osc_color_reply_tests {
    use crate::term::format_osc_color_reply;

    #[test]
    fn preserves_code_and_bell_terminator() {
        assert_eq!(
            format_osc_color_reply(10, (0xc7, 0xf1, 0xc7), true),
            "\x1b]10;rgb:c7c7/f1f1/c7c7\x07"
        );
    }

    #[test]
    fn preserves_st_terminator() {
        assert_eq!(
            format_osc_color_reply(11, (0, 0, 0), false),
            "\x1b]11;rgb:0000/0000/0000\x1b\\"
        );
    }
}
