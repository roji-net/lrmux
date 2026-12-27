// lrmux — a modern, fast, minimal-dependency terminal multiplexer

// Phase 3: client/server split. The binary tries to connect to an existing
// server; if none exists, it forks a server process and then connects as a client.

#![allow(dead_code)]

mod client;
mod cmd;
mod compat;
mod config;
mod graphics;
mod grid;
mod ipc;
mod keepalive;
mod keys;
mod layout;
mod log;
mod peers;
mod proto;
mod pty;
mod server;
mod statusbar;
mod term;
mod version;
mod vt;

use std::io;
use std::path::Path;
use std::time::Duration;

use crate::client::selector::SelectorResult;
use crate::ipc::socket_path;
use crate::proto::{ClientMsg, ServerMsg};

/// Connect to a server. Uses TCP if --tcp was set, otherwise Unix socket.
fn connect_to_server(server: &str) -> io::Result<crate::ipc::ConnStream> {
    if let Some(addr) = crate::ipc::tcp_addr() {
        return crate::ipc::connect_tcp(&addr);
    }
    // TCP-shaped `-s host:port` (no live Unix socket of that name).
    if server.contains(':') && !local_server_exists(server) {
        crate::ipc::set_tcp_addr(Some(server.to_string()));
        return crate::ipc::connect_tcp(server);
    }
    let sock = socket_path(server);
    if !crate::ipc::server_exists(&sock) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("server '{server}' is not running"),
        ));
    }
    crate::ipc::connect(&sock).map(crate::ipc::ConnStream::Unix)
}

/// Live local Unix-socket server names under `/tmp/lrmux-<uid>/`.
fn list_local_server_names() -> Vec<String> {
    let uid = unsafe { libc::getuid() };
    let dir = format!("/tmp/lrmux-{uid}");
    let mut names = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name == "logs" || name == "bin" {
                    continue;
                }
                if crate::ipc::server_exists(&path) {
                    names.push(name.to_string());
                }
            }
        }
    }
    names.sort();
    names
}

/// Resolve which server a targeting CLI command should use.
/// See [`cmd::resolve_cli_server`]. Errors on multi-server ambiguity.
fn resolve_cli_server(
    flag_server: Option<&str>,
    target_server: Option<&str>,
) -> io::Result<String> {
    let nested = std::env::var("LRMUX_SERVER").ok();
    let cli_override = std::env::var("LRMUX_CLI_SERVER").ok();
    let locals = list_local_server_names();
    cmd::resolve_cli_server(
        flag_server,
        target_server,
        nested.as_deref(),
        cli_override.as_deref(),
        &locals,
    )
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

/// Parse `-t` / positional target with live-server awareness.
fn parse_cli_target(raw: Option<&str>) -> cmd::Target {
    match raw {
        None | Some("") => cmd::Target::default(),
        Some(s) => cmd::Target::parse_with(s, local_server_exists),
    }
}

/// Resolve a local server for connect, or pick a fresh CWD-based name when
/// none are running (for create paths). Ambiguity among multiple locals
/// still errors.
fn resolve_or_create_server_name() -> io::Result<(String, bool)> {
    match resolve_cli_server(None, None) {
        Ok(s) => Ok((s, false)),
        Err(e) => {
            if list_local_server_names().is_empty()
                && std::env::var("LRMUX_SERVER").is_err()
                && std::env::var("LRMUX_CLI_SERVER").is_err()
            {
                Ok((ipc::auto_server_name(), true))
            } else {
                Err(e)
            }
        }
    }
}

fn main() {
    // tmux-compat shim: a server with tmux_compat enabled installs a
    // `tmux` symlink to this binary; invoked under that name, speak the
    // tmux command subset over control mode instead of the lrmux CLI.
    let invoked_as = std::env::args()
        .next()
        .and_then(|a| std::path::Path::new(&a).file_stem().map(|s| s.to_owned()));
    if invoked_as.is_some_and(|n| n == "tmux") {
        let args: Vec<String> = std::env::args().skip(1).collect();
        std::process::exit(client::tmux_shim::run(&args));
    }
    if let Err(e) = run() {
        eprintln!("lrmux: {e}");
        std::process::exit(1);
    }
}

/// CLI arguments.
enum CliAction {
    /// Default: show the selector (or auto-join if exactly one server/session).
    Default,
    /// `lrmux -CC [-t <target>]`: tmux control mode for iTerm2 integration.
    ControlMode { target: Option<String> },
    /// `lrmux -- <cmd>`: create a new window running <cmd> (non-interactive when nested).
    RunCommand(String),
    /// `lrmux tmux <args>`: tmux-compat command shim (same as argv[0]==tmux).
    TmuxShim(Vec<String>),
    /// `session-selector` / `ss`: force the interactive selector (no auto-join).
    SessionSelector,
    /// `new-session -s <name> -c <cwd> [-- <cmd>]`
    NewSession {
        name: Option<String>,
        cwd: Option<String>,
        command: Option<String>,
        detached: bool,
    },
    /// `attach [-s <server>] [{-t <target> | <target>}]`
    /// target: [server][:][session], or a TCP `host:port`.
    /// `tcp` is set when the target is a remote address.
    AttachSession {
        server: Option<String>,
        session: Option<String>,
        tcp: Option<String>,
    },
    /// `select-session -t <name>`: switch the interactive client to a session.
    SelectSession(String),
    /// `kill-session -t <name>`: kill a session.
    KillSession(Option<String>),
    /// `new-server -s <name> [--tcp addr] [--ws addr] [--headless] [-CC] [--] [<cmd>]`.
    /// Attaches unless `--headless` (or the `start-server` alias) is set.
    /// `--tcp` / `--ws` are listen addresses, not client connect targets.
    NewServer {
        name: String,
        /// First session name when the user passed `-s`. `None` for an
        /// auto-picked server name, which leaves the session as the cwd.
        session: Option<String>,
        control: bool,
        command: Option<String>,
        headless: bool,
        tcp: Option<String>,
        ws: Option<String>,
    },
    /// `discover`: UDP broadcast probe for LAN servers.
    Discover,
    /// `manager -s <name> [--tcp addr]`: standalone peer directory —
    /// no sessions, holds the peer cache, accepts registrations.
    Manager { name: String, tcp: Option<String> },
    /// `psk show|set|generate`: manage the TCP pre-shared key.
    Psk(Vec<String>),
    /// `list-servers`: list all running servers.
    ListServers,
    /// `list-peers [server]`: query a directory/manager's peer cache.
    ListPeers(Option<String>),
    /// `list-sessions [server]`: list sessions (all servers, or one).
    ListSessions(Option<String>),
    /// `list-windows [-s server] [-t target]`: list sessions, windows, and panes.
    ListWindows {
        server: Option<String>,
        target: Option<String>,
    },
    /// `kill-server -t <name>`: kill a named server.
    KillServer(String),
    /// `new-window -s <server> -t <target> -n <name> -c <cwd> [-- <cmd>]`
    NewWindow {
        server: Option<String>,
        target: cmd::Target,
        name: Option<String>,
        cwd: Option<String>,
        command: Option<String>,
    },
    /// `kill-window -t <target>`
    KillWindow(cmd::Target),
    /// `capture-pane -t <target> [-p] [-c|--colors] [-S/-E/--scrollback] [-H] [--format ascii|ansi|html|markdown|graphics] …`
    CapturePane {
        server: Option<String>,
        target: Option<String>,
        print: bool,
        colors: bool,
        format: crate::server::CaptureFormat,
        capture: cmd::CaptureOpts,
        clipboard: bool,
        file: Option<String>,
    },
    /// `send-keys -s <server> -t <target> <keys> -q`: send keys to a pane's PTY.
    SendKeys {
        server: Option<String>,
        target: cmd::Target,
        keys: Vec<u8>,
        quiet: bool,
    },
    /// `send-event -s <server> -t <target> <event> [<x> <y>] [-q]`:
    /// inject synthetic mouse/focus events into a pane's PTY.
    SendEvent {
        server: Option<String>,
        target: cmd::Target,
        events: Vec<proto::InputEvent>,
        quiet: bool,
    },
    /// `select-window -t <target>`
    SelectWindow(cmd::Target),
    /// `rename-window -t <target> <name>`
    RenameWindow { target: cmd::Target, name: String },
    /// `versions`: show client and all server versions.
    Versions,
    /// `-v` / `--version`: this binary's version only.
    ClientVersion,
    /// `--help` / `-h`, or `help [command]`. `Some` is the command topic.
    Help(Option<String>),
    /// Unrecognized subcommand — must not fall through to Default
    /// (inside a pane, Default creates a new window).
    Unknown(String),
}

/// Print usage information. `topic` selects one command (`attach`, an alias, …).
fn print_help(topic: Option<&str>) -> io::Result<()> {
    match topic {
        None => {
            println!("{}", cmd::format_global_help());
            Ok(())
        }
        Some(name) => match cmd::format_command_help(name) {
            Ok(text) => {
                println!("{text}");
                Ok(())
            }
            Err(e) => Err(io::Error::new(io::ErrorKind::InvalidInput, e)),
        },
    }
}

/// First positional token, skipping `--tcp`/`--psk` and their values.
fn first_subcommand(args: &[String]) -> Option<&str> {
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--tcp" | "--psk" => i += 2,
            other if other.starts_with('-') => i += 1,
            other => return Some(other),
        }
    }
    None
}

/// Parse CLI arguments into an action.
fn parse_args() -> CliAction {
    let args: Vec<String> = std::env::args().collect();
    // `new-server` / `start-server` / `manager` use `--tcp` as a listen
    // address. Every other command uses it as the client connect target.
    let owns_listen_tcp = first_subcommand(&args)
        .is_some_and(|c| matches!(cmd::canonical_name(c), "new-server" | "manager"));
    // Extract --tcp <addr> flag if present (global, for CLI commands).
    let mut tcp_addr: Option<String> = None;
    let mut filtered: Vec<String> = vec![args[0].clone()];
    let mut i = 1;
    while i < args.len() {
        if !owns_listen_tcp && args[i] == "--tcp" && i + 1 < args.len() {
            tcp_addr = Some(args[i + 1].clone());
            i += 2;
        } else if args[i] == "--psk" && i + 1 < args.len() {
            crate::config::set_psk_override(Some(args[i + 1].clone()));
            i += 2;
        } else if args[i] == "--via" && i + 1 < args.len() {
            crate::ipc::set_via_addr(Some(args[i + 1].clone()));
            i += 2;
        } else if args[i] == "--tmux-compat" {
            crate::config::set_tmux_compat(true);
            i += 1;
        } else {
            filtered.push(args[i].clone());
            i += 1;
        }
    }
    let args = filtered;
    // Store tcp_addr in a global for CLI commands and interactive clients.
    if let Some(addr) = tcp_addr {
        crate::ipc::set_tcp_addr(Some(addr));
    }

    let subcmd = args.get(1).map(|s| s.as_str());
    let subcmd_args: &[String] = if args.len() > 2 { &args[2..] } else { &[] };

    // `lrmux tmux <args>`: run the tmux-compat command shim explicitly
    // (same code path as when the binary is invoked through a `tmux`
    // symlink) — handy for testing without touching PATH.
    if subcmd == Some("tmux") {
        return CliAction::TmuxShim(subcmd_args.to_vec());
    }

    // `-h`/`--help` after a subcommand shows that command's help
    // (except after `--`, where args belong to the wrapped command).
    if subcmd != Some("--")
        && subcmd != Some("help")
        && subcmd_args.iter().any(|a| a == "-h" || a == "--help")
    {
        return CliAction::Help(subcmd.map(|s| s.to_string()));
    }

    match subcmd {
        Some("--help") | Some("-h") => CliAction::Help(None),
        Some("--version") | Some("-v") => CliAction::ClientVersion,
        Some("help") => {
            let topic = subcmd_args
                .iter()
                .find(|a| a.as_str() != "-h" && a.as_str() != "--help");
            CliAction::Help(topic.cloned())
        }
        Some("-CC") | Some("control-mode") | Some("control") => {
            let parsed = cmd::parse_flags(subcmd_args);
            CliAction::ControlMode {
                target: parsed
                    .get("s")
                    .or_else(|| parsed.get("server"))
                    .or_else(|| parsed.get("t"))
                    .or_else(|| parsed.get("target"))
                    .map(|s| s.to_string()),
            }
        }
        Some("--") => {
            // `lrmux -- <cmd> [args]` — run a command in a new window.
            let cmd = args[2..].join(" ");
            if cmd.is_empty() {
                CliAction::Help(None)
            } else {
                CliAction::RunCommand(cmd)
            }
        }
        Some("session-selector") | Some("ss") => CliAction::SessionSelector,
        Some("new-session") | Some("new") => parse_new_session(subcmd_args),
        Some("attach-session") | Some("attach") => parse_attach(subcmd_args),
        Some("select-session") => {
            let parsed = cmd::parse_flags(subcmd_args);
            CliAction::SelectSession(
                parsed
                    .get("t")
                    .or_else(|| parsed.get("target"))
                    .map(|s| s.to_string())
                    .unwrap_or_default(),
            )
        }
        Some("kill-session") => {
            let parsed = cmd::parse_flags(subcmd_args);
            CliAction::KillSession(
                parsed
                    .get("t")
                    .or_else(|| parsed.get("target"))
                    .map(|s| s.to_string()),
            )
        }
        Some("new-server") => parse_new_server(subcmd_args, false),
        Some("start-server") => parse_new_server(subcmd_args, true),
        Some("manager") => {
            let parsed = cmd::parse_flags(subcmd_args);
            CliAction::Manager {
                name: parsed
                    .get("s")
                    .or_else(|| parsed.get("server"))
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "manager".to_string()),
                tcp: parsed.get("tcp").map(|s| s.to_string()),
            }
        }
        Some("list-servers") | Some("ls-servers") => CliAction::ListServers,
        Some("list-peers") | Some("peers") => {
            let parsed = cmd::parse_flags(subcmd_args);
            CliAction::ListPeers(
                parsed
                    .get("s")
                    .or_else(|| parsed.get("server"))
                    .or_else(|| parsed.get("t"))
                    .or_else(|| parsed.get("target"))
                    .map(|s| s.to_string()),
            )
        }
        Some("discover") => CliAction::Discover,
        Some("psk") => CliAction::Psk(subcmd_args.to_vec()),
        Some("list-sessions") | Some("ls-sessions") | Some("ls") => {
            let parsed = cmd::parse_flags(subcmd_args);
            let server = parsed
                .get("s")
                .or_else(|| parsed.get("server"))
                .map(|s| s.to_string())
                .or_else(|| parsed.positional.first().cloned());
            if let Some(ref name) = server {
                note_tcp_server(name);
            }
            CliAction::ListSessions(server)
        }
        Some("list-windows") | Some("lsw") | Some("lswindow") => {
            let parsed = cmd::parse_flags(subcmd_args);
            let server = parsed
                .get("s")
                .or_else(|| parsed.get("server"))
                .map(|s| s.to_string());
            if let Some(ref name) = server {
                note_tcp_server(name);
            }
            CliAction::ListWindows {
                server,
                target: parsed
                    .get("t")
                    .or_else(|| parsed.get("target"))
                    .map(|s| s.to_string())
                    .or_else(|| parsed.positional.first().cloned()),
            }
        }
        Some("kill-server") => {
            let parsed = cmd::parse_flags(subcmd_args);
            // Accept -s/--server and -t/--target (docs/comments use both).
            // Ignoring -t used to fall through to cwd auto_server_name and
            // KillServer the wrong process (e.g. `kill-server -t pixprobe`
            // while cwd is ~/dev/lrmux → killed server `lrmux`).
            let name = kill_server_name_from(&parsed).unwrap_or_else(|| {
                resolve_cli_server(None, None).unwrap_or_else(|_| ipc::auto_server_name())
            });
            note_tcp_server(&name);
            CliAction::KillServer(name)
        }
        Some("new-window") | Some("neww") => parse_new_window(subcmd_args),
        Some("kill-window") | Some("killw") => {
            let parsed = cmd::parse_flags(subcmd_args);
            CliAction::KillWindow(parsed.target())
        }
        Some("select-window") | Some("selectw") => {
            let parsed = cmd::parse_flags(subcmd_args);
            CliAction::SelectWindow(parsed.target())
        }
        Some("rename-window") | Some("renamew") => {
            let parsed = cmd::parse_flags(subcmd_args);
            let name = parsed.positional.first().cloned().unwrap_or_default();
            CliAction::RenameWindow {
                target: parsed.target(),
                name,
            }
        }
        Some("capture-pane") | Some("capturep") | Some("capture-window") => {
            let parsed = cmd::parse_flags(subcmd_args);
            // `-c` / `--colors`: include cell styles. Independent of --format.
            // (Do not treat `-c` as boolean globally — new-session uses `-c` for cwd.)
            let colors = parsed.has("colors") || parsed.flags.contains_key("c");
            let format = match parsed.get("format") {
                Some(s) => match crate::server::CaptureFormat::parse(s) {
                    Ok(f) => f,
                    Err(e) => {
                        eprintln!("lrmux: {e}");
                        std::process::exit(1);
                    }
                },
                // tmux `-e` ⇒ ansi container with colors
                None if subcmd_args.iter().any(|a| {
                    a.len() >= 2
                        && a.starts_with('-')
                        && !a.starts_with("--")
                        && a[1..].contains('e')
                }) =>
                {
                    crate::server::CaptureFormat::Ansi
                }
                None => crate::server::CaptureFormat::Ascii,
            };
            let colors = colors
                || subcmd_args.iter().any(|a| {
                    a.len() >= 2
                        && a.starts_with('-')
                        && !a.starts_with("--")
                        && a[1..].contains('e')
                });
            CliAction::CapturePane {
                server: parsed
                    .get("s")
                    .or_else(|| parsed.get("server"))
                    .map(|s| s.to_string()),
                target: parsed
                    .get("t")
                    .or_else(|| parsed.get("target"))
                    .or_else(|| parsed.positional.first().map(|s| s.as_str()))
                    .map(|s| s.to_string()),
                print: parsed.has("p") || parsed.has("print"),
                colors,
                format,
                capture: cmd::parse_capture_opts(subcmd_args, &parsed),
                clipboard: parsed.has("clipboard"),
                file: parsed
                    .get("file")
                    .or_else(|| parsed.get("o"))
                    .map(|s| s.to_string()),
            }
        }
        Some("send-keys") | Some("send") => parse_send_keys(subcmd_args),
        Some("send-event") | Some("sende") => parse_send_event(subcmd_args),
        Some("versions") | Some("version") => CliAction::Versions,
        // Bare `lrmux` (no subcommand) → selector / attach.
        None => CliAction::Default,
        // Anything else is a hard error — never treat typos as Default,
        // because nested Default spawns a new window.
        Some(other) => CliAction::Unknown(other.to_string()),
    }
}

/// Parse `new-session` args using tmux-style flags.
///   new-session [-s name] [-c cwd] [-d] [--] [shell-command...]
///
/// The shell-command may be given after `--` or as positional args
/// (tmux-compatible). It is run via `$SHELL -ci`. Note: `-c` is the
/// *start directory*, not the command — use e.g.
///   lrmux new-session -- find /
///   lrmux new-session find /
fn parse_new_session(args: &[String]) -> CliAction {
    let parsed = cmd::parse_flags(args);
    let name = parsed
        .get("s")
        .or_else(|| parsed.get("session"))
        .map(|s| s.to_string());
    let cwd = parsed
        .get("c")
        .or_else(|| parsed.get("cwd"))
        .map(|s| s.to_string());
    let detached = cmd::session_detached(&parsed);
    let command = shell_command_from_parsed(&parsed);
    // Common mistake: `new-session -c 'find /'` (shell -c muscle memory).
    // In tmux/lrmux, -c is the start directory.
    if let Some(ref dir) = cwd
        && command.is_none()
        && looks_like_shell_command_not_cwd(dir)
    {
        eprintln!(
            "lrmux: warning: -c is the start directory, not the command.\n\
             To run a command in a new session, use:\n  \
             lrmux new-session -- {dir}\n  \
             lrmux new-session {dir}"
        );
    }
    CliAction::NewSession {
        name,
        cwd,
        command,
        detached,
    }
}

/// True when a `-c` value looks like the user meant a shell command
/// (bash/zsh `-c` habit) rather than a start directory.
fn looks_like_shell_command_not_cwd(value: &str) -> bool {
    // Warn when -c is not an existing directory and looks command-like.
    !std::path::Path::new(value).is_dir()
        && (value.contains(' ')
            || value.contains('|')
            || value.contains(';')
            || value.contains('&')
            || value.contains('>')
            || value.contains('<'))
}

/// Shell command from `-- …` (preferred) or leftover positional args.
fn shell_command_from_parsed(parsed: &cmd::ParsedCmd) -> Option<String> {
    if !parsed.after_dash.is_empty() {
        Some(parsed.after_dash.join(" "))
    } else if !parsed.positional.is_empty() {
        Some(parsed.positional.join(" "))
    } else {
        None
    }
}

/// Parse `attach` / `attach-session`.
///   attach [-s server|host:port] [-t target] [host:port] [session]
///   attach -CC [-s server]
fn parse_attach(args: &[String]) -> CliAction {
    let parsed = cmd::parse_flags(args);
    if parsed.has("CC") {
        let target = parsed
            .get("s")
            .or_else(|| parsed.get("server"))
            .or_else(|| parsed.get("t"))
            .or_else(|| parsed.get("target"))
            .map(|s| s.to_string());
        if let Some(ref t) = target {
            note_tcp_server(t);
        }
        return CliAction::ControlMode { target };
    }
    let server_flag = parsed.get("s").or_else(|| parsed.get("server"));
    let target_flag = parsed.get("t").or_else(|| parsed.get("target"));
    let first_pos = parsed.positional.first().map(|s| s.as_str());
    let second_pos = parsed.positional.get(1).map(|s| s.as_str());
    match cmd::classify_attach(server_flag, target_flag, first_pos, second_pos, |name| {
        ipc::server_exists(&socket_path(name))
    }) {
        cmd::AttachTarget::Tcp { addr, session } => CliAction::AttachSession {
            server: None,
            session,
            tcp: Some(addr),
        },
        cmd::AttachTarget::Local { server, session } => CliAction::AttachSession {
            server,
            session,
            tcp: None,
        },
    }
}

/// If `name` is a TCP endpoint, remember it as the client connect address.
fn note_tcp_server(name: &str) {
    if cmd::is_tcp_connect_target(name, |n| ipc::server_exists(&socket_path(n))) {
        crate::ipc::set_tcp_addr(Some(name.to_string()));
    }
}

/// Parse `new-server` / `start-server` args.
///   new-server [-s name] [--tcp addr] [--ws addr] [--headless] [-CC] [--] [shell-command...]
/// `force_headless` is set for the `start-server` alias.
fn parse_new_server(args: &[String], force_headless: bool) -> CliAction {
    let parsed = cmd::parse_flags(args);
    let session = parsed
        .get("s")
        .or_else(|| parsed.get("server"))
        .map(|s| s.to_string());
    let name = session.clone().unwrap_or_else(ipc::auto_server_name);
    CliAction::NewServer {
        name,
        session,
        control: parsed.has("CC"),
        command: shell_command_from_parsed(&parsed),
        headless: force_headless || parsed.has("headless"),
        tcp: parsed.get("tcp").map(|s| s.to_string()),
        ws: parsed.get("ws").map(|s| s.to_string()),
    }
}

/// Parse `new-window` args using tmux-style flags.
///   new-window [-t target] [-n name] [-c cwd] [--] [shell-command...]
fn parse_new_window(args: &[String]) -> CliAction {
    let parsed = cmd::parse_flags(args);
    let name = parsed
        .get("n")
        .or_else(|| parsed.get("name"))
        .map(|s| s.to_string());
    let cwd = parsed
        .get("c")
        .or_else(|| parsed.get("cwd"))
        .map(|s| s.to_string());
    let command = shell_command_from_parsed(&parsed);
    let raw_target = parsed.get("t").or_else(|| parsed.get("target"));
    CliAction::NewWindow {
        server: parsed
            .get("s")
            .or_else(|| parsed.get("server"))
            .map(|s| s.to_string()),
        target: parse_cli_target(raw_target),
        name,
        cwd,
        command,
    }
}

/// Parse `send-keys` args using tmux-style flags.
///   send-keys -t <target> <keys> -q
fn parse_send_keys(args: &[String]) -> CliAction {
    let parsed = cmd::parse_flags(args);
    let quiet = parsed.has("q") || parsed.has("quiet");
    let keys = cmd::parse_tmux_keys(&parsed.positional);
    let raw_target = parsed.get("t").or_else(|| parsed.get("target"));
    CliAction::SendKeys {
        server: parsed
            .get("s")
            .or_else(|| parsed.get("server"))
            .map(|s| s.to_string()),
        target: parse_cli_target(raw_target),
        keys,
        quiet,
    }
}

/// Parse `send-event` args.
///   send-event -t <target> <event> [<x> <y>] [--button b] [--shift|--alt|--ctrl] [--count n] -q
fn parse_send_event(args: &[String]) -> CliAction {
    let parsed = cmd::parse_flags(args);
    let quiet = parsed.has("q") || parsed.has("quiet");
    let events = match cmd::build_input_events(&parsed) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("lrmux: send-event: {e}");
            std::process::exit(2);
        }
    };
    let raw_target = parsed.get("t").or_else(|| parsed.get("target"));
    CliAction::SendEvent {
        server: parsed
            .get("s")
            .or_else(|| parsed.get("server"))
            .map(|s| s.to_string()),
        target: parse_cli_target(raw_target),
        events,
        quiet,
    }
}

/// Entry point: parse args, connect to or fork a server, run the client.
fn run() -> io::Result<()> {
    // Load config early so [network] applies to server fork and clients.
    let _ = crate::config::global();
    let action = parse_args();

    // Detect nested lrmux — running lrmux inside lrmux hangs because
    // the inner client competes for the same terminal/PTY.
    // Instead of erroring, redirect to non-interactive commands:
    //   lrmux           → create a new window (like Ctrl-A c)
    //   lrmux new-session → create a new session (like Ctrl-A C)
    //   lrmux new-server  → still blocked (can't start a new server from inside)
    //   lrmux ss          → still blocked (needs interactive TTY)
    let nested = std::env::var("LRMUX").is_ok();
    let nested_server = std::env::var("LRMUX_SERVER").unwrap_or_default();
    if nested {
        match &action {
            CliAction::AttachSession {
                tcp: Some(addr), ..
            } => {
                eprintln!(
                    "lrmux: cannot attach to {addr} from inside lrmux; \
                     detach first (Ctrl-A d)"
                );
                return Ok(());
            }
            CliAction::AttachSession {
                server: Some(srv), ..
            } if srv != &nested_server => {
                eprintln!(
                    "lrmux: cannot attach to server '{srv}' from inside lrmux; \
                     detach first (Ctrl-A d)"
                );
                return Ok(());
            }
            CliAction::AttachSession { session: None, .. } => {
                // `attach` with no session from inside a pane: do nothing.
                // Never invent a new window — that used to happen for typos
                // that fell through to Default, and also for bare `attach`.
                eprintln!(
                    "lrmux: already inside a session on server '{nested_server}'.\n\
                     Use `lrmux new-window` / Ctrl-A c for a window, \
                     or `lrmux new-session` / Ctrl-A C for a session."
                );
                return Ok(());
            }
            CliAction::AttachSession {
                session: Some(sess),
                ..
            } => {
                // Can't attach interactively from inside — the outer client
                // owns the terminal. A session switch on the nested server is ok.
                if sess.is_empty() {
                    eprintln!("lrmux: already attached to server '{nested_server}'");
                    return Ok(());
                }
                // Validate the session exists before claiming a switch.
                if let Ok((_, sessions)) = query_session_names(&nested_server)
                    && !sessions.iter().any(|n| n == sess)
                {
                    eprintln!("lrmux: no session '{sess}' on server '{nested_server}'");
                    return Ok(());
                }
                let sock = socket_path(&nested_server);
                let mut stream = ipc::connect(&sock)?;
                let msg = proto::encode_client(&ClientMsg::Identify {
                    rows: 24,
                    cols: 80,
                    attach: false,
                    auth_token: crate::config::effective_psk(),
                    env: Vec::new(),
                });
                proto::send(&mut stream, &msg)?;
                match proto::decode_server(&mut stream) {
                    Ok(ServerMsg::IdentifyAck { .. }) => {}
                    _ => {
                        eprintln!("lrmux: failed to connect to server");
                        return Ok(());
                    }
                }
                let msg = proto::encode_client(&ClientMsg::SelectSession { name: sess.clone() });
                proto::send(&mut stream, &msg)?;
                crate::compat::sleep(std::time::Duration::from_millis(100));
                eprintln!("lrmux: switched to session '{sess}'");
                return Ok(());
            }
            _ => {}
        }
        match action {
            CliAction::Default | CliAction::RunCommand(_) => {
                // Create a new window on the parent's server, non-interactive.
                // RunCommand passes a command to run in the new window.
                // Only these (plus explicit new-window / new-session below)
                // may spawn — never unknown commands.
                let command = match &action {
                    CliAction::RunCommand(cmd) => Some(cmd.clone()),
                    _ => None,
                };
                let sock = socket_path(&nested_server);
                if !ipc::server_exists(&sock) {
                    eprintln!("lrmux: no server running; start one from outside lrmux");
                    return Ok(());
                }
                let mut stream = ipc::connect(&sock)?;
                let msg = proto::encode_client(&ClientMsg::Identify {
                    rows: 24,
                    cols: 80,
                    attach: false,
                    auth_token: crate::config::effective_psk(),
                    env: Vec::new(),
                });
                proto::send(&mut stream, &msg)?;
                match proto::decode_server(&mut stream) {
                    Ok(ServerMsg::IdentifyAck { .. }) => {}
                    _ => {
                        eprintln!("lrmux: failed to connect to server");
                        return Ok(());
                    }
                }
                // Target the pane's own session (exported as LRMUX_SESSION
                // in "$id" form). Without it the server would pick its first
                // session, which may not be the one this pane lives in.
                let session = std::env::var("LRMUX_SESSION").ok();
                let msg = proto::encode_client(&ClientMsg::NewWindowIn { session, command });
                proto::send(&mut stream, &msg)?;
                // Give the server time to process the message before closing.
                crate::compat::sleep(std::time::Duration::from_millis(100));
                eprintln!("lrmux: new window created (use Ctrl-A n/p to switch)");
                return Ok(());
            }
            CliAction::NewSession {
                name,
                cwd,
                command,
                detached: _,
            } => {
                // Create a new session on the parent's server, non-interactive.
                let sock = socket_path(&nested_server);
                if !ipc::server_exists(&sock) {
                    eprintln!("lrmux: no server running; start one from outside lrmux");
                    return Ok(());
                }
                let mut stream = ipc::connect(&sock)?;
                let msg = proto::encode_client(&ClientMsg::Identify {
                    rows: 24,
                    cols: 80,
                    attach: false,
                    auth_token: crate::config::effective_psk(),
                    env: Vec::new(),
                });
                proto::send(&mut stream, &msg)?;
                match proto::decode_server(&mut stream) {
                    Ok(ServerMsg::IdentifyAck { .. }) => {}
                    _ => {
                        eprintln!("lrmux: failed to connect to server");
                        return Ok(());
                    }
                }
                let cwd = cwd.or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .map(|p| p.to_string_lossy().into_owned())
                });
                let msg = proto::encode_client(&ClientMsg::NewSession {
                    name: name.clone(),
                    cwd,
                    command,
                });
                proto::send(&mut stream, &msg)?;
                // Send SelectSession so the server switches the interactive client.
                if let Some(ref name) = name {
                    let msg =
                        proto::encode_client(&ClientMsg::SelectSession { name: name.clone() });
                    proto::send(&mut stream, &msg)?;
                }
                // Give the server time to process the messages before closing.
                crate::compat::sleep(std::time::Duration::from_millis(100));
                eprintln!("lrmux: new session created (use Ctrl-A N/P to switch)");
                return Ok(());
            }
            CliAction::SelectSession(name) => {
                // Switch the interactive client to a different session.
                let sock = socket_path(&nested_server);
                if !ipc::server_exists(&sock) {
                    eprintln!("lrmux: no server running; start one from outside lrmux");
                    return Ok(());
                }
                let mut stream = ipc::connect(&sock)?;
                let msg = proto::encode_client(&ClientMsg::Identify {
                    rows: 24,
                    cols: 80,
                    attach: false,
                    auth_token: crate::config::effective_psk(),
                    env: Vec::new(),
                });
                proto::send(&mut stream, &msg)?;
                match proto::decode_server(&mut stream) {
                    Ok(ServerMsg::IdentifyAck { .. }) => {}
                    _ => {
                        eprintln!("lrmux: failed to connect to server");
                        return Ok(());
                    }
                }
                let msg = proto::encode_client(&ClientMsg::SelectSession { name: name.clone() });
                proto::send(&mut stream, &msg)?;
                crate::compat::sleep(std::time::Duration::from_millis(100));
                eprintln!("lrmux: switched to session '{name}'");
                return Ok(());
            }
            CliAction::NewServer {
                name,
                session,
                control,
                command,
                headless,
                tcp,
                ws,
            } => {
                // Starting a server doesn't need a terminal — only the
                // attach does. Fork it and return; it can be attached to
                // from outside lrmux (or via the selector).
                let sock = socket_path(&name);
                if ipc::server_exists(&sock) {
                    eprintln!("lrmux: server '{name}' is already running");
                    return Ok(());
                }
                if control {
                    eprintln!("lrmux: cannot use -CC from inside lrmux; detach first");
                    return Ok(());
                }
                eprintln!("lrmux: starting server '{name}' on {}...", sock.display());
                fork_server(
                    &sock,
                    tcp.as_deref(),
                    ws.as_deref(),
                    headless,
                    false,
                    ServerInit {
                        command: command.as_deref(),
                        session: session.as_deref(),
                        cwd: None,
                    },
                )?;
                wait_for_server(&sock)?;
                if headless {
                    eprintln!("lrmux: headless server '{name}' ready.");
                } else if command.is_some() {
                    eprintln!(
                        "lrmux: server '{name}' ready with command (attach from outside lrmux)"
                    );
                } else {
                    eprintln!("lrmux: server '{name}' ready (attach from outside lrmux)");
                }
                return Ok(());
            }
            CliAction::SessionSelector => {
                eprintln!(
                    "lrmux: this command needs an interactive terminal.\n\
                     \n\
                     Use prefix commands instead:\n  \
                     Ctrl-A c    New window\n  \
                     Ctrl-A C    New session\n  \
                     Ctrl-A n/p  Next/prev window\n  \
                     Ctrl-A N/P  Next/prev session\n  \
                     Ctrl-A S    Session chooser\n  \
                     Ctrl-A $    Rename session\n  \
                     Ctrl-A d    Detach\n  \
                     Ctrl-A ?    Show keybindings\n\n\
                     Non-interactive subcommands still work:\n  \
                     lrmux list-sessions [-s <server>]\n  \
                     lrmux list-servers\n  \
                     lrmux new-window -t <target> [-- cmd]\n  \
                     lrmux capture-pane -t <target>\n  \
                     lrmux send-keys -t <target> <keys>\n  \
                     lrmux kill-server -s <name>\n  \
                     lrmux --help"
                );
                return Ok(());
            }
            // Nested -CC would emit DCS into the outer control stream /
            // pane and hang waiting for iTerm2. Refuse before silencing
            // stderr in run_control_mode.
            CliAction::ControlMode { .. } => {
                eprintln!(
                    "lrmux: cannot use -CC / attach -CC from inside lrmux; \
                     detach first (or run it from a normal iTerm2 tab)"
                );
                return Ok(());
            }
            // Non-interactive subcommands pass through.
            _ => {}
        }
    }

    match action {
        CliAction::Help(topic) => print_help(topic.as_deref()),
        CliAction::TmuxShim(args) => {
            std::process::exit(client::tmux_shim::run(&args));
        }
        CliAction::Unknown(cmd) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unknown command '{cmd}'. Try `lrmux --help`."),
        )),
        CliAction::Versions => {
            print_versions();
            Ok(())
        }
        CliAction::ClientVersion => {
            println!(
                "lrmux {} (protocol v{}–v{})",
                crate::version::VERSION,
                crate::proto::PROTO_MIN,
                crate::proto::PROTO_MAX
            );
            Ok(())
        }
        CliAction::ControlMode { target } => run_control_mode(target.as_deref()),
        CliAction::NewSession {
            name,
            cwd,
            command,
            detached,
        } => {
            let (server, creating) = resolve_or_create_server_name()?;
            let sock = socket_path(&server);
            // No server yet — start one, bootstrapping the first session with
            // the requested name/cwd/command so we don't leave an empty shell
            // session behind.
            let started_fresh = creating || !ipc::server_exists(&sock);
            if started_fresh {
                eprintln!("lrmux: no server running; starting '{server}'...");
                fork_server(
                    &sock,
                    None,
                    None,
                    detached,
                    false,
                    ServerInit {
                        command: command.as_deref(),
                        session: name.as_deref(),
                        cwd: cwd.as_deref(),
                    },
                )?;
                wait_for_server(&sock)?;
                eprintln!("lrmux: server ready.");
            }
            if detached {
                if !started_fresh {
                    // An existing server creates the session from NewSession.
                    // A fresh --headless server already did, from its bootstrap env.
                    let mut stream = ipc::connect(&sock)?;
                    let msg = proto::encode_client(&ClientMsg::Identify {
                        rows: 24,
                        cols: 80,
                        attach: false,
                        auth_token: crate::config::effective_psk(),
                        env: Vec::new(),
                    });
                    proto::send(&mut stream, &msg)?;
                    match proto::decode_server(&mut stream) {
                        Ok(ServerMsg::IdentifyAck { .. }) => {}
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::ConnectionRefused,
                                "failed to connect to server",
                            ));
                        }
                    }
                    let msg = proto::encode_client(&ClientMsg::NewSession { name, cwd, command });
                    proto::send(&mut stream, &msg)?;
                    crate::compat::sleep(std::time::Duration::from_millis(100));
                }
                eprintln!("lrmux: session created (detached)");
                Ok(())
            } else if started_fresh {
                // First Identify creates the bootstrapped session — just attach.
                match client::run(&sock, None, None, None, None) {
                    Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => Err(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "server socket is stale; try again",
                    )),
                    r => then_selector(r),
                }
            } else {
                match client::run(&sock, Some(name), None, command, cwd) {
                    Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => Err(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "server socket is stale; try again",
                    )),
                    r => then_selector(r),
                }
            }
        }
        CliAction::AttachSession {
            server,
            session,
            tcp,
        } => {
            if let Some(addr) = tcp {
                crate::ipc::set_tcp_addr(Some(addr.clone()));
            }
            // The parser already resolved [server][:][session] or host:port.
            let via_tcp = crate::ipc::tcp_addr().is_some();
            let server = match server {
                Some(s) => s,
                None => resolve_cli_server(None, None)?,
            };
            let label = crate::ipc::tcp_addr().unwrap_or_else(|| server.clone());
            let sock = socket_path(&server);
            if !via_tcp && !ipc::server_exists(&sock) {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "server '{label}' not running; start it with `lrmux new-server -s {label}`"
                    ),
                ));
            }
            // Validate the requested session exists before attaching —
            // otherwise SelectSession would fail silently and we'd land
            // on an arbitrary session. A TCP failure stays a TCP error:
            // never fall back to forking a local server.
            let (_, sessions) = query_session_names(&server).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("server '{label}' is not responding ({e})"),
                )
            })?;
            if let Some(ref s) = session
                && !sessions.iter().any(|n| n == s)
            {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no session '{s}' on server '{label}'"),
                ));
            }
            // A fresh non-headless server has no sessions yet — create one
            // so the attach isn't a blank screen. Do not invent a session
            // on a remote server that simply has none.
            let new_session = if !via_tcp && sessions.is_empty() && session.is_none() {
                Some(None)
            } else {
                None
            };
            then_selector(client::run(&sock, new_session, session, None, None))
        }
        CliAction::SelectSession(name) => {
            // Non-interactive: send SelectSession to the resolved local server.
            let server = resolve_cli_server(None, None)?;
            let sock = socket_path(&server);
            if !ipc::server_exists(&sock) {
                return Err(io::Error::new(io::ErrorKind::NotFound, "no server running"));
            }
            let mut stream = ipc::connect(&sock)?;
            let msg = proto::encode_client(&ClientMsg::Identify {
                rows: 24,
                cols: 80,
                attach: false,
                auth_token: crate::config::effective_psk(),
                env: Vec::new(),
            });
            proto::send(&mut stream, &msg)?;
            match proto::decode_server(&mut stream) {
                Ok(ServerMsg::IdentifyAck { .. }) => {}
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "failed to connect to server",
                    ));
                }
            }
            let msg = proto::encode_client(&ClientMsg::SelectSession { name });
            proto::send(&mut stream, &msg)?;
            crate::compat::sleep(std::time::Duration::from_millis(100));
            eprintln!("lrmux: switched to session");
            Ok(())
        }
        CliAction::KillSession(_name) => {
            // TODO: implement KillSession protocol message
            eprintln!("lrmux: kill-session not yet implemented (use kill-server)");
            Ok(())
        }
        CliAction::RunCommand(cmd) => {
            // Outside lrmux: start a new server if needed, create a window with the command, attach.
            let (server, creating) = resolve_or_create_server_name()?;
            let sock = socket_path(&server);
            if creating || !ipc::server_exists(&sock) {
                return then_selector(start_new_server(
                    &server,
                    Some(None),
                    None,
                    None,
                    None,
                    None,
                ));
            }
            // Server exists: create a new window with the command and attach.
            then_selector(client::run(&sock, None, None, Some(cmd), None))
        }
        CliAction::NewServer {
            name,
            session,
            control,
            command,
            headless,
            tcp,
            ws,
        } => {
            if control {
                let sock = socket_path(&name);
                if ipc::server_exists(&sock) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("server '{name}' is already running"),
                    ));
                }
                unsafe {
                    let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY);
                    if devnull >= 0 {
                        libc::dup2(devnull, libc::STDERR_FILENO);
                        libc::close(devnull);
                    }
                }
                start_headless_server(
                    &name,
                    tcp.as_deref(),
                    ws.as_deref(),
                    ServerInit {
                        command: command.as_deref(),
                        session: session.as_deref(),
                        cwd: None,
                    },
                )?;
                crate::client::control::run(&sock)
            } else if headless {
                start_headless_server(
                    &name,
                    tcp.as_deref(),
                    ws.as_deref(),
                    ServerInit {
                        command: command.as_deref(),
                        session: session.as_deref(),
                        cwd: None,
                    },
                )
            } else {
                then_selector(start_new_server(
                    &name,
                    None,
                    command,
                    tcp.as_deref(),
                    ws.as_deref(),
                    session.as_deref(),
                ))
            }
        }
        CliAction::Discover => cmd_discover(),
        CliAction::Manager { name, tcp } => start_manager(&name, tcp.as_deref()),
        CliAction::Psk(args) => cmd_psk(&args),
        CliAction::Default => run_default(),
        CliAction::SessionSelector => run_session_selector(),
        CliAction::ListServers => list_servers(),
        CliAction::ListPeers(server) => list_peers(server.as_deref()),
        CliAction::ListSessions(server) => list_sessions(server.as_deref()),
        CliAction::ListWindows { server, target } => {
            list_windows(server.as_deref(), target.as_deref())
        }
        CliAction::KillServer(name) => kill_server(&name),
        CliAction::NewWindow {
            server,
            target,
            name: _,
            cwd: _,
            command,
        } => cli_new_window(server.as_deref(), &target, command),
        CliAction::KillWindow(_target) => {
            eprintln!("lrmux: kill-window not yet implemented");
            Ok(())
        }
        CliAction::SelectWindow(_target) => {
            eprintln!("lrmux: select-window not yet implemented");
            Ok(())
        }
        CliAction::RenameWindow { target: _, name: _ } => {
            eprintln!("lrmux: rename-window not yet implemented");
            Ok(())
        }
        CliAction::CapturePane {
            server,
            target,
            print,
            colors,
            format,
            capture,
            clipboard,
            file,
        } => cli_capture_window(
            server.as_deref(),
            target.as_deref(),
            format,
            colors,
            capture,
            CaptureDest {
                print,
                clipboard,
                file: file.as_deref(),
            },
        ),
        CliAction::SendKeys {
            server,
            target,
            keys,
            quiet,
        } => cli_send_keys(server.as_deref(), &target, &keys, quiet),
        CliAction::SendEvent {
            server,
            target,
            events,
            quiet,
        } => cli_send_event(server.as_deref(), &target, &events, quiet),
    }
}

/// Default action: show the selector, then act on the user's choice.
fn run_default() -> io::Result<()> {
    dispatch_selector(client::selector::run_selector())
}

/// Force the interactive session selector (no auto-join even if only one session exists).
fn run_session_selector() -> io::Result<()> {
    dispatch_selector(client::selector::run_selector_forced())
}

/// After an interactive client exits, check for `ClientExit::Selector`
/// (`Ctrl-A /`) and re-enter the session/server selector; pass through
/// normal exits and errors.
fn then_selector(r: io::Result<client::ClientExit>) -> io::Result<()> {
    match r {
        Ok(client::ClientExit::Selector(hint)) => {
            dispatch_selector(client::selector::run_selector_forced_hint(hint))
        }
        // Direct attach/new-session: even if the session died under the
        // client, exit to the prompt — only selector-driven flows reopen
        // the picker (handled inside dispatch_selector).
        Ok(client::ClientExit::Done) | Ok(client::ClientExit::SessionEnded(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

fn dispatch_selector(result: io::Result<SelectorResult>) -> io::Result<()> {
    let mut result = result;
    loop {
        match result {
            Ok(SelectorResult::Attach {
                server,
                session,
                tcp,
            }) => {
                if let Some(addr) = tcp {
                    crate::ipc::set_tcp_addr(Some(addr));
                }
                let sock = socket_path(&server);
                match client::run(&sock, None, Some(session), None, None) {
                    // Detached back to the selector, or the session ended
                    // under us — reopen the picker.
                    Ok(client::ClientExit::Selector(hint))
                    | Ok(client::ClientExit::SessionEnded(hint)) => {
                        result = client::selector::run_selector_forced_hint(hint);
                    }
                    Ok(_) => return Ok(()),
                    Err(e) => return Err(e),
                }
            }
            Ok(SelectorResult::NewSession { server, name, tcp }) => {
                if let Some(addr) = tcp {
                    // Remote server: create the session over TCP. Never fork a
                    // local server just because the Unix socket is absent here.
                    crate::ipc::set_tcp_addr(Some(addr));
                    let sock = socket_path(&server);
                    match client::run(&sock, Some(name), None, None, None) {
                        Ok(client::ClientExit::Selector(hint))
                        | Ok(client::ClientExit::SessionEnded(hint)) => {
                            result = client::selector::run_selector_forced_hint(hint);
                        }
                        Ok(_) => return Ok(()),
                        Err(e) => return Err(e),
                    }
                    continue;
                }
                let sock = socket_path(&server);
                if !ipc::server_exists(&sock) {
                    match start_new_server(&server, None, None, None, None, None) {
                        Ok(client::ClientExit::Selector(hint))
                        | Ok(client::ClientExit::SessionEnded(hint)) => {
                            result = client::selector::run_selector_forced_hint(hint);
                            continue;
                        }
                        Ok(_) => {}
                        Err(e) => return Err(e),
                    }
                }
                match client::run(&sock, Some(name), None, None, None) {
                    Ok(client::ClientExit::Selector(hint))
                    | Ok(client::ClientExit::SessionEnded(hint)) => {
                        result = client::selector::run_selector_forced_hint(hint);
                    }
                    Ok(_) => return Ok(()),
                    Err(e) => return Err(e),
                }
            }
            Ok(SelectorResult::NewServer { name }) => {
                match start_new_server(&name, None, None, None, None, Some(&name)) {
                    Ok(client::ClientExit::Selector(hint))
                    | Ok(client::ClientExit::SessionEnded(hint)) => {
                        result = client::selector::run_selector_forced_hint(hint);
                    }
                    Ok(_) => return Ok(()),
                    Err(e) => return Err(e),
                }
            }
            Ok(SelectorResult::Quit) => return Ok(()),
            Err(e) => {
                // Selector failed (e.g. no raw mode) — fall back to a local server.
                let (server, creating) = resolve_or_create_server_name()?;
                eprintln!(
                    "lrmux: selector unavailable ({e}), {} server '{server}'...",
                    if creating { "starting" } else { "attaching to" }
                );
                let sock = socket_path(&server);
                if creating || !ipc::server_exists(&sock) {
                    fork_server(&sock, None, None, false, false, ServerInit::default())?;
                    wait_for_server(&sock)?;
                    eprintln!("lrmux: server ready.");
                }
                return then_selector(client::run(&sock, None, None, None, None));
            }
        }
    }
}

/// Start a new named server and optionally create a session / run a command,
/// then attach.
fn start_new_server(
    name: &str,
    new_session: Option<Option<String>>,
    command: Option<String>,
    tcp_listen: Option<&str>,
    ws_listen: Option<&str>,
    session: Option<&str>,
) -> io::Result<client::ClientExit> {
    let sock = socket_path(name);

    // Check if a server with this name already exists.
    if ipc::server_exists(&sock) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("server '{name}' is already running"),
        ));
    }

    eprintln!("lrmux: starting server '{name}' on {}...", sock.display());
    if let Some(addr) = tcp_listen {
        eprintln!("lrmux: TCP listener: {addr}");
    }
    if let Some(addr) = ws_listen {
        eprintln!("lrmux: WebSocket listener: {addr}");
    }
    // Bootstrap the first session with the command (if any) so we don't get
    // an empty shell session plus a second session for the app.
    // No pre-removal of the socket file: ipc::listen() only unlinks genuinely
    // stale sockets, and wait_for_server() waits for a real connection.
    // `--tcp` here is the listen address. The client attaches on the Unix socket.
    fork_server(
        &sock,
        tcp_listen,
        ws_listen,
        false,
        false,
        ServerInit {
            command: command.as_deref(),
            session,
            cwd: None,
        },
    )?;
    wait_for_server(&sock)?;
    eprintln!("lrmux: server '{name}' ready.");

    // Attach only — the first Identify creates the (already-commanded) session.
    // `new_session` is only used when the caller explicitly wants a *second*
    // session on a server that already has one; here the server is fresh.
    let _ = new_session;
    client::run(&sock, None, None, None, None).map_err(|e| {
        // On constrained platforms (iSH) the client can die after the
        // server is already listening — leave a clear retry hint.
        io::Error::new(
            e.kind(),
            format!("{e} (server '{name}' is still running — retry with `lrmux attach -s {name}`)"),
        )
    })
}

/// Start a headless server (no TTY needed). Used for testing and remote management.
/// The server creates a default session (24x80) and waits for clients.
fn start_headless_server(
    name: &str,
    tcp_addr: Option<&str>,
    ws_addr: Option<&str>,
    init: ServerInit<'_>,
) -> io::Result<()> {
    let sock = socket_path(name);

    if ipc::server_exists(&sock) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("server '{name}' is already running"),
        ));
    }

    eprintln!(
        "lrmux: starting headless server '{name}' on {}...",
        sock.display()
    );
    if let Some(ref addr) = tcp_addr {
        eprintln!("lrmux: TCP listener: {addr}");
    }
    if let Some(ref addr) = ws_addr {
        eprintln!("lrmux: WebSocket listener: {addr}");
        eprintln!("lrmux: open web/ via a static server, connect to ws://{addr}");
    }
    fork_server(&sock, tcp_addr, ws_addr, true, false, init)?;
    wait_for_server(&sock)?;
    eprintln!("lrmux: headless server '{name}' ready.");
    eprintln!("lrmux: connect with `lrmux` or use CLI commands (send-keys, capture-window, etc.)");
    Ok(())
}

/// Start a standalone session manager (directory): no sessions, a TCP
/// listener (config `network.tcp_listen`, `--tcp`, or `auto`), the peer
/// cache, and open registrations. Used for always-on rendezvous nodes.
fn start_manager(name: &str, tcp_addr: Option<&str>) -> io::Result<()> {
    let sock = socket_path(name);
    if ipc::server_exists(&sock) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("server '{name}' is already running"),
        ));
    }
    let tcp = tcp_addr
        .map(|s| s.to_string())
        .or_else(|| config::global().network.tcp_listen_addr().map(String::from))
        .unwrap_or_else(|| "auto".to_string());
    eprintln!("lrmux: starting manager '{name}' on {}...", sock.display());
    eprintln!("lrmux: TCP listener: {tcp}");
    fork_server(&sock, Some(&tcp), None, false, true, ServerInit::default())?;
    wait_for_server(&sock)?;
    eprintln!("lrmux: manager '{name}' ready (stop with `lrmux kill-server -t {name}`)");
    Ok(())
}

/// Run iTerm2 control mode against a target server.
/// With no `-t`, resolve like other CLI commands; auto-start a headless
/// CWD-named server only when no local servers are running.
fn run_control_mode(target: Option<&str>) -> io::Result<()> {
    // Nested panes export LRMUX=1. Starting -CC there emits DCS into the
    // outer session and hangs; refuse before we silence stderr.
    if std::env::var_os("LRMUX").is_some() {
        return Err(io::Error::other(
            "cannot use -CC / attach -CC from inside lrmux; detach first \
             (or run it from a normal iTerm2 tab)",
        ));
    }

    // Resolve the target and validate the server before silencing stderr,
    // so that real errors (unknown server) are still visible to the user.
    let server = resolve_control_target(target)?;
    let sock = socket_path(&server);
    let via_tcp = crate::ipc::tcp_addr().is_some();
    if !via_tcp && !ipc::server_exists(&sock) {
        // Auto-start only when this is a freshly chosen create name (no
        // locals yet). Named targets that aren't running stay hard errors.
        let creating = list_local_server_names().is_empty();
        if creating {
            fork_server(&sock, None, None, true, false, ServerInit::default())?;
            wait_for_server(&sock)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "server '{server}' not running; start it with `lrmux new-server -s {server}`"
                ),
            ));
        }
    }

    // CRITICAL: No output to stdout/stderr except DCS + % notifications.
    // iTerm2 parses everything on the PTY as tmux control protocol.
    // Redirect stderr to /dev/null so server startup messages don't leak.
    unsafe {
        let devnull = libc::open(c"/dev/null".as_ptr(), libc::O_WRONLY);
        if devnull >= 0 {
            libc::dup2(devnull, libc::STDERR_FILENO);
            libc::close(devnull);
        }
    }

    crate::client::control::run(&sock)
}

/// Resolve a -t target string to a server name for control mode.
/// `foo` → `foo`; `foo:bar` or `foo:` → `foo`; `:bar` or empty →
/// [`resolve_or_create_server_name`].
fn resolve_control_target(target: Option<&str>) -> io::Result<String> {
    let t = target.unwrap_or("");
    if t.is_empty() || t == ":" {
        return Ok(resolve_or_create_server_name()?.0);
    }
    if cmd::is_tcp_connect_target(t, |n| ipc::server_exists(&socket_path(n))) {
        crate::ipc::set_tcp_addr(Some(t.to_string()));
        return Ok(t.to_string());
    }
    let (srv, _) = t.split_once(':').unwrap_or((t, ""));
    if srv.is_empty() {
        return Ok(resolve_or_create_server_name()?.0);
    }
    Ok(srv.to_string())
}

/// List all running servers (local sockets + LAN discovery).
fn list_servers() -> io::Result<()> {
    let entries = client::inventory::collect(Duration::from_millis(500))?;
    if entries.is_empty() {
        eprintln!("(no servers running)");
        return Ok(());
    }
    for e in entries {
        println!("{}", e.display_label());
    }
    Ok(())
}

/// Broadcast a UDP Discover probe and print LAN servers (shared inventory).
fn cmd_discover() -> io::Result<()> {
    let port = crate::config::global().network.discovery_port;
    eprintln!("lrmux: probing UDP {port}...");
    let entries = client::inventory::collect(Duration::from_millis(800))?;
    let lan: Vec<_> = entries.into_iter().filter(|e| e.is_lan()).collect();
    if lan.is_empty() {
        eprintln!("(no servers answered)");
        return Ok(());
    }
    for e in lan {
        println!("{}", e.display_label());
        for s in &e.sessions {
            let status = s.status_label();
            let act = if s.has_activity { " ●" } else { "" };
            println!("  {} ({status}){act}", s.name);
        }
    }
    Ok(())
}

/// Query a server's session names and address via a lightweight connection.
/// Times out after 2s — a wedged server accepts but never responds.
fn query_session_names(server: &str) -> io::Result<(String, Vec<String>)> {
    let mut stream = connect_to_server(server)?;
    let msg = proto::encode_client(&ClientMsg::ListSessions);
    proto::send(&mut stream, &msg)?;
    let res =
        ipc::stream::decode_with_deadline(&mut stream, std::time::Duration::from_secs(2), |r| {
            proto::decode_server(r)
        });
    match res {
        Ok(ServerMsg::SessionList { sessions, address }) => {
            let names = sessions.into_iter().map(|s| s.name).collect();
            Ok((address, names))
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected SessionList",
        )),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
            Err(io::Error::new(e.kind(), "timed out"))
        }
        Err(e) => Err(e),
    }
}

/// Query a directory/manager's peer cache. With `--tcp` (or `-t <name>`)
/// queries that endpoint; otherwise the default local server.
fn list_peers(server: Option<&str>) -> io::Result<()> {
    let server = resolve_cli_server(server, None)?;
    let mut stream = connect_to_server(&server)?;
    let ident = proto::encode_client(&ClientMsg::Identify {
        rows: 0,
        cols: 0,
        attach: false,
        auth_token: crate::config::effective_psk(),
        env: Vec::new(),
    });
    proto::send(&mut stream, &ident)?;
    match ipc::stream::decode_with_deadline(&mut stream, std::time::Duration::from_secs(2), |r| {
        proto::decode_server(r)
    })? {
        ServerMsg::IdentifyAck { .. } => {}
        ServerMsg::Error { msg } => {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg));
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected IdentifyAck",
            ));
        }
    }
    proto::send(&mut stream, &proto::encode_client(&ClientMsg::ListPeers))?;
    let peers = match ipc::stream::decode_with_deadline(
        &mut stream,
        std::time::Duration::from_secs(2),
        |r| proto::decode_server(r),
    )? {
        ServerMsg::PeerList { peers } => peers,
        ServerMsg::Error { msg } => {
            return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected PeerList",
            ));
        }
    };
    if peers.is_empty() {
        eprintln!("(no peers — is this a manager or a [peers] directory server?)");
        return Ok(());
    }
    println!(
        "{:<20} {:<22} {:<10} {:<5} SESSIONS",
        "NAME", "ADDR", "STATE", "TLS"
    );
    for p in &peers {
        println!(
            "{:<20} {:<22} {:<10} {:<5} {}",
            p.name,
            p.addr,
            p.state,
            if p.tls { "yes" } else { "no" },
            p.sessions.join(", "),
        );
    }
    Ok(())
}

/// List sessions, windows, and split panes with the stable ids agents
/// should keep (`$session`, `@window`, `%pane`) and the names on screen.
fn list_windows(server_flag: Option<&str>, raw_target: Option<&str>) -> io::Result<()> {
    let target = parse_cli_target(raw_target);
    let server = resolve_cli_server(server_flag, target.server.as_deref())?;
    if target
        .window
        .as_deref()
        .is_some_and(|w| cmd::relative_pane_offset(w).is_some())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "list-windows does not take a relative target; run `lrmux lsw`",
        ));
    }
    let filter = list_windows_filter(&target);
    let tree = fetch_window_tree(&server, filter)?;
    if tree.is_empty() {
        eprintln!("(no windows)");
        return Ok(());
    }
    print!("{}", format_window_tree(&tree));
    Ok(())
}

/// `-t` filter for list-windows: session name, or a bare `@window` / `%pane`.
fn list_windows_filter(target: &cmd::Target) -> Option<String> {
    if let Some(window) = target.window.as_deref()
        && (window.starts_with('@') || window.starts_with('%'))
        && target.session.is_none()
    {
        return Some(window.to_string());
    }
    target.session.clone()
}

fn format_window_tree(sessions: &[proto::WindowTreeSession]) -> String {
    let mut out = String::new();
    for session in sessions {
        out.push_str(&format!("${}  {}\n", session.id, session.name));
        for window in &session.windows {
            let mut flags = String::new();
            if window.viewed {
                flags.push_str("  viewed");
            }
            if window.zoomed {
                flags.push_str("  zoom");
            }
            if window.activity {
                flags.push_str("  ●");
            }
            out.push_str(&format!(
                "  @{}  pos {}  {}  {}x{}{}\n",
                window.id, window.index, window.name, window.cols, window.rows, flags
            ));
            for pane in &window.panes {
                let cmd = if pane.command.is_empty() {
                    "-"
                } else {
                    pane.command.as_str()
                };
                let active = if pane.active { "  active" } else { "" };
                let exited = if pane.exited { "  exited" } else { "" };
                out.push_str(&format!(
                    "    %{}  {}  {}x{}{}{}\n",
                    pane.id, cmd, pane.cols, pane.rows, active, exited
                ));
            }
        }
    }
    out
}

/// List sessions. With a server argument, list that server's sessions as
/// `session @ <address>`. Without one, list sessions across all running
/// servers (local + LAN) using the shared inventory.
fn list_sessions(server: Option<&str>) -> io::Result<()> {
    if let Some(name) = server {
        let (address, sessions) = query_session_names(name)?;
        if sessions.is_empty() {
            eprintln!("(no sessions)");
        } else {
            for s in &sessions {
                println!("{s} @ {address}");
            }
        }
        return Ok(());
    }

    // With --tcp, query that single endpoint once.
    if crate::ipc::tcp_addr().is_some() {
        let (address, sessions) = query_session_names("tcp")?;
        if sessions.is_empty() {
            eprintln!("(no sessions)");
        } else {
            for s in &sessions {
                println!("{s} @ {address}");
            }
        }
        return Ok(());
    }

    let entries = client::inventory::collect(Duration::from_millis(500))?;
    let multi = entries.len() > 1;
    let mut any = false;
    for e in &entries {
        for s in &e.sessions {
            any = true;
            let tag = if e.is_this_machine() { "local" } else { "lan" };
            let status = s.status_label();
            let act = if s.has_activity { " ●" } else { "" };
            if multi {
                println!(
                    "{}:{} @ {} [{tag}] ({status}){act}",
                    e.name, s.name, e.address
                );
            } else {
                println!("{} @ {} [{tag}] ({status}){act}", s.name, e.address);
            }
        }
        if e.sessions.is_empty() {
            any = true;
            let tag = if e.is_this_machine() { "local" } else { "lan" };
            println!("{} @ {} [{tag}] (no sessions)", e.name, e.address);
        }
    }
    if !any {
        eprintln!("(no sessions)");
    }
    Ok(())
}

/// CLI: show / set / generate the PSK used for TCP auth.
fn cmd_psk(args: &[String]) -> io::Result<()> {
    match args.first().map(|s| s.as_str()) {
        None | Some("show") => {
            let p = crate::config::effective_psk();
            if p.is_empty() {
                println!("(no PSK configured)");
            } else {
                // Print in full so it can be copied to other servers.
                println!("{p}");
            }
            Ok(())
        }
        Some("set") => {
            let psk = args.get(1).cloned().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "usage: lrmux psk set <secret>")
            })?;
            crate::config::persist_psk(&psk)?;
            let _ = push_psk_to_running_server(&psk);
            println!("psk saved to {}", crate::config::config_path().display());
            println!("remote clients: lrmux --tcp <host:port> --psk '<secret>'");
            Ok(())
        }
        Some("generate") | Some("gen") => {
            let psk = crate::config::generate_psk()?;
            crate::config::persist_psk(&psk)?;
            let _ = push_psk_to_running_server(&psk);
            println!("{psk}");
            eprintln!(
                "lrmux: PSK saved to {}. Share this string with remote clients — do not copy config files.",
                crate::config::config_path().display()
            );
            eprintln!("lrmux: ensure the server listens on TCP (network.tcp_listen or --tcp).");
            eprintln!("lrmux: with default safe_networks=[], TLS is required for all TCP peers.");
            Ok(())
        }
        Some(other) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unknown psk subcommand '{other}' (show|set|generate)"),
        )),
    }
}

fn push_psk_to_running_server(psk: &str) -> io::Result<()> {
    let Ok(server) = resolve_cli_server(None, None) else {
        return Ok(());
    };
    let sock = socket_path(&server);
    if !ipc::server_exists(&sock) {
        return Ok(());
    }
    let mut stream = ipc::connect(&sock).map(ipc::ConnStream::Unix)?;
    let msg = proto::encode_client(&ClientMsg::Identify {
        rows: 24,
        cols: 80,
        attach: true,
        auth_token: crate::config::effective_psk(),
        env: Vec::new(),
    });
    proto::send(&mut stream, &msg)?;
    let _ = proto::decode_server(&mut stream)?;
    let msg = proto::encode_client(&ClientMsg::SetPsk {
        psk: psk.to_string(),
    });
    proto::send(&mut stream, &msg)?;
    let _ = proto::decode_server(&mut stream)?;
    Ok(())
}

/// Whether to emit ANSI color in CLI output.
fn use_color() -> bool {
    std::env::var_os("NO_COLOR").is_none()
}

/// Print the client version and the versions of all running servers.
fn print_versions() {
    let color = use_color();
    let reset = if color { "\x1b[0m" } else { "" };
    let cyan = if color { "\x1b[36m" } else { "" };
    let green = if color { "\x1b[32m" } else { "" };
    let yellow = if color { "\x1b[33m" } else { "" };
    let red = if color { "\x1b[31m" } else { "" };
    let dim = if color { "\x1b[2m" } else { "" };

    println!("{cyan}client{reset}: {}", crate::version::VERSION);

    let uid = unsafe { libc::getuid() };
    let dir = format!("/tmp/lrmux-{uid}");
    let mut servers: Vec<String> = Vec::new();
    if let Ok(read_dir) = std::fs::read_dir(&dir) {
        for entry in read_dir.flatten() {
            let path = entry.path();
            if ipc::server_exists(&path)
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
            {
                servers.push(name.to_string());
            }
        }
    }
    servers.sort();
    if servers.is_empty() {
        eprintln!("{dim}(no servers running){reset}");
        return;
    }

    println!();
    println!("{green}servers found{reset}");
    println!("{dim}-------------{reset}");

    for name in &servers {
        match query_server_version(name) {
            Ok((version, address)) => {
                println!("{yellow}{name}{reset} @ {cyan}{address}{reset}: {version}")
            }
            Err(e) => eprintln!("{red}lrmux:{reset} server '{name}' is not responding ({e})"),
        }
    }
}

/// Query a running server for its version string and address.
fn query_server_version(server: &str) -> io::Result<(String, String)> {
    let mut stream = connect_to_server(server)?;
    let identify = proto::encode_client(&ClientMsg::Identify {
        rows: 0,
        cols: 0,
        attach: false,
        auth_token: crate::config::effective_psk(),
        env: Vec::new(),
    });
    proto::send(&mut stream, &identify)?;
    let res = ipc::stream::decode_with_deadline(&mut stream, Duration::from_secs(2), |r| {
        proto::decode_server(r)
    });
    match res {
        Ok(ServerMsg::IdentifyAck {
            version, address, ..
        }) => Ok((version, address)),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected IdentifyAck",
        )),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
            Err(io::Error::new(e.kind(), "timed out"))
        }
        Err(e) => Err(e),
    }
}

/// Resolve the server name for `kill-server` from parsed flags.
/// Prefers `-s`/`--server`, then `-t`/`--target`, then a positional arg.
fn kill_server_name_from(parsed: &cmd::ParsedCmd) -> Option<String> {
    parsed
        .get("s")
        .or_else(|| parsed.get("server"))
        .or_else(|| parsed.get("t"))
        .or_else(|| parsed.get("target"))
        .map(|s| s.to_string())
        .or_else(|| parsed.positional.first().cloned())
}

/// Kill a named server by sending a KillServer message.
/// Falls back to removing the socket file if the server can't be reached.
fn kill_server(name: &str) -> io::Result<()> {
    // Try TCP first if --tcp is set.
    if crate::ipc::tcp_addr().is_some() {
        let mut stream = connect_to_server(name)?;
        let msg = proto::encode_client(&ClientMsg::KillServer);
        proto::send(&mut stream, &msg)?;
        eprintln!("lrmux: sent KillServer via TCP.");
        crate::compat::sleep(Duration::from_millis(100));
        eprintln!("lrmux: killed server '{name}'.");
        return Ok(());
    }

    let sock = socket_path(name);
    if !sock.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("server '{name}' socket not found"),
        ));
    }

    // Try to connect and send KillServer message.
    match ipc::connect(&sock) {
        Ok(mut stream) => {
            let msg = proto::encode_client(&ClientMsg::KillServer);
            if proto::send(&mut stream, &msg).is_ok() {
                eprintln!("lrmux: sent KillServer to '{name}'.");
                // Give the server a moment to clean up.
                crate::compat::sleep(Duration::from_millis(100));
            }
            // Also remove the socket file in case the server didn't clean up.
            let _ = std::fs::remove_file(&sock);
            eprintln!("lrmux: killed server '{name}'.");
            Ok(())
        }
        Err(_) => {
            // Server is not responding — just remove the stale socket file.
            std::fs::remove_file(&sock)?;
            eprintln!("lrmux: removed stale socket for '{name}'.");
            Ok(())
        }
    }
}

/// CLI: create a new window in a session.
fn cli_new_window(
    server_flag: Option<&str>,
    target: &cmd::Target,
    command: Option<String>,
) -> io::Result<()> {
    let server = resolve_cli_server(server_flag, target.server.as_deref())?;
    let session = target
        .session
        .clone()
        .or_else(|| std::env::var("LRMUX_SESSION").ok());
    let mut stream = connect_to_server(&server)?;
    // Send Identify first (required by the protocol).
    let (rows, cols) = (24u16, 80u16);
    let msg = proto::encode_client(&ClientMsg::Identify {
        rows,
        cols,
        attach: false,
        auth_token: crate::config::effective_psk(),
        env: Vec::new(),
    });
    proto::send(&mut stream, &msg)?;
    // Wait for IdentifyAck.
    match proto::decode_server(&mut stream) {
        Ok(ServerMsg::IdentifyAck { .. }) => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected IdentifyAck",
            ));
        }
        Err(e) => return Err(e),
    }
    // Send NewWindowIn.
    let msg = proto::encode_client(&ClientMsg::NewWindowIn { session, command });
    proto::send(&mut stream, &msg)?;
    Ok(())
}

/// Does `name` resolve to a live local server socket? (TCP endpoints
/// come through `-s host:port`, not bare `-t` parts.)
fn local_server_exists(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', ':']) && ipc::server_exists(&ipc::socket_path(name))
}

/// Parsed CLI pane target. Positional `N` stays an index. `@N` and `%N`
/// are stable ids and must not be rewritten as indexes.
struct CliPaneTarget {
    session: Option<String>,
    window: Option<u8>,
    window_id: Option<u32>,
    pane_id: Option<u32>,
}

impl CliPaneTarget {
    fn wants_stable_id(&self) -> bool {
        self.window_id.is_some() || self.pane_id.is_some()
    }
}

/// Fetch the ordered window tree used by `lrmux lsw` and by `+1` / `-1`.
fn fetch_window_tree(
    server: &str,
    session: Option<String>,
) -> io::Result<Vec<proto::WindowTreeSession>> {
    let mut stream = connect_to_server(server)?;
    let proto = identify_cli(&mut stream)?;
    if proto < proto::PROTO_PANE_IDS {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("server protocol {proto} has no list-windows tree; restart the lrmux server"),
        ));
    }
    proto::send(
        &mut stream,
        &proto::encode_client(&ClientMsg::ListWindows { session }),
    )?;
    match ipc::stream::decode_with_deadline(&mut stream, Duration::from_secs(3), |r| {
        proto::decode_server(r)
    })? {
        ServerMsg::WindowTree { sessions } => Ok(sessions),
        ServerMsg::Error { msg } => Err(io::Error::other(msg)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected WindowTree",
        )),
    }
}

/// Caller's pane from `$TMUX_PANE` (`%7` or `7`).
fn caller_pane_id() -> io::Result<u32> {
    let raw = std::env::var("TMUX_PANE")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "relative target needs a current pane ($TMUX_PANE); run this inside lrmux or pass %id from `lrmux lsw`",
            )
        })?;
    let digits = raw.strip_prefix('%').unwrap_or(raw.as_str());
    digits.parse::<u32>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid $TMUX_PANE '{raw}'"),
        )
    })
}

fn session_matches(session: &proto::WindowTreeSession, spec: &str) -> bool {
    session.name == spec || format!("${}", session.id) == spec
}

/// Step `offset` panes from `caller` in `lrmux lsw` order: window order,
/// then pane order, within one session. Ends error; there is no wrap.
fn neighbor_pane(
    tree: &[proto::WindowTreeSession],
    caller: u32,
    session_hint: Option<&str>,
    offset: i32,
) -> io::Result<(String, u32)> {
    if offset == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "relative target +0 / -0 is not a neighbor; use +1 or -1",
        ));
    }
    let sessions: Vec<&proto::WindowTreeSession> = if let Some(spec) = session_hint {
        let found: Vec<_> = tree.iter().filter(|s| session_matches(s, spec)).collect();
        if found.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no session {spec}"),
            ));
        }
        found
    } else {
        tree.iter().collect()
    };
    let mut located = None;
    for session in &sessions {
        let panes: Vec<u32> = session
            .windows
            .iter()
            .flat_map(|w| w.panes.iter().map(|p| p.id))
            .collect();
        if let Some(idx) = panes.iter().position(|&id| id == caller) {
            located = Some((*session, panes, idx));
            break;
        }
    }
    let Some((session, panes, idx)) = located else {
        let where_ = session_hint.unwrap_or("this server");
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("caller pane %{caller} is not in {where_}"),
        ));
    };
    let next = idx as i32 + offset;
    if next < 0 || next as usize >= panes.len() {
        let dir = if offset > 0 { "after" } else { "before" };
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no pane {dir} %{caller} at offset {offset}"),
        ));
    }
    Ok((format!("${}", session.id), panes[next as usize]))
}

/// Rewrite `+N` / `-N` to the neighbor's `%pane` using `$TMUX_PANE`.
fn rewrite_relative_pane_target(server: &str, target: &mut cmd::Target) -> io::Result<()> {
    let Some(raw) = target.window.as_deref() else {
        return Ok(());
    };
    let Some(offset) = cmd::relative_pane_offset(raw) else {
        return Ok(());
    };
    let caller = caller_pane_id()?;
    let session_hint = target
        .session
        .clone()
        .or_else(|| std::env::var("LRMUX_SESSION").ok());
    let tree = fetch_window_tree(server, session_hint.clone())?;
    let (session, pane) = neighbor_pane(&tree, caller, session_hint.as_deref(), offset)?;
    target.session = Some(session);
    target.window = Some(format!("%{pane}"));
    Ok(())
}

/// Parse a window/pane component: `N`, `@N`, or `%N`.
fn parse_cli_pane_target(target: &cmd::Target) -> io::Result<CliPaneTarget> {
    let session = resolve_cli_session(target);
    let mut out = CliPaneTarget {
        session,
        window: None,
        window_id: None,
        pane_id: None,
    };
    let Some(w) = target.window.as_deref() else {
        return Ok(out);
    };
    if let Some(id) = w.strip_prefix('%') {
        out.pane_id = Some(parse_stable_id(id, w, "pane")?);
        return Ok(out);
    }
    if let Some(id) = w.strip_prefix('@') {
        out.window_id = Some(parse_stable_id(id, w, "window")?);
        return Ok(out);
    }
    out.window = Some(w.parse::<u8>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "invalid window target '{w}' — use a window index (session:0), a window id (@N), a pane id (%N), or +1 / -1 from inside a pane; run `lrmux lsw`"
            ),
        )
    })?);
    Ok(out)
}

fn parse_stable_id(digits: &str, raw: &str, kind: &str) -> io::Result<u32> {
    digits.parse::<u32>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {kind} id '{raw}'"),
        )
    })
}

fn require_stable_id_proto(proto: u16, target: &CliPaneTarget) -> io::Result<()> {
    if target.wants_stable_id() && proto < proto::PROTO_PANE_IDS {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "server protocol {proto} cannot resolve @window or %pane ids; restart the lrmux server"
            ),
        ));
    }
    Ok(())
}

fn identify_cli(stream: &mut crate::ipc::ConnStream) -> io::Result<u16> {
    let msg = proto::encode_client(&ClientMsg::Identify {
        rows: 24,
        cols: 80,
        attach: false,
        auth_token: crate::config::effective_psk(),
        env: Vec::new(),
    });
    proto::send(stream, &msg)?;
    match proto::decode_server(stream) {
        Ok(ServerMsg::IdentifyAck { proto, .. }) => Ok(proto),
        Ok(ServerMsg::Error { msg }) => Err(io::Error::new(io::ErrorKind::PermissionDenied, msg)),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected IdentifyAck",
        )),
        Err(e) => Err(e),
    }
}

/// Session for a targeting CLI command: explicit `-t` session, else the
/// nested pane's `LRMUX_SESSION` (`$id` form).
fn resolve_cli_session(target: &cmd::Target) -> Option<String> {
    target
        .session
        .clone()
        .or_else(|| std::env::var("LRMUX_SESSION").ok())
}

/// Where `capture-pane` should emit the rendered text.
struct CaptureDest<'a> {
    print: bool,
    clipboard: bool,
    file: Option<&'a str>,
}

/// CLI: capture the content of a pane.
///
/// Output destinations:
/// - stdout when there is no `--file`/`--clipboard`, or when `-p`/`--print` is set
/// - `--file <path>` writes the capture to that file
/// - `--clipboard` copies via pbcopy / wl-copy / xclip / xsel
fn cli_capture_window(
    server_flag: Option<&str>,
    raw_target: Option<&str>,
    format: crate::server::CaptureFormat,
    colors: bool,
    capture: cmd::CaptureOpts,
    dest: CaptureDest<'_>,
) -> io::Result<()> {
    let mut target = parse_cli_target(raw_target);
    let server_name = resolve_cli_server(server_flag, target.server.as_deref())?;
    rewrite_relative_pane_target(&server_name, &mut target)?;
    let pane_target = parse_cli_pane_target(&target)?;
    let session = pane_target.session.clone();
    let window = pane_target.window;
    // `-s host:port` / three-part TCP targets connect over TCP.
    let tcp = if server_name.contains(':') && !local_server_exists(&server_name) {
        Some(server_name.as_str())
    } else {
        None
    };
    let content = client::capture_pane(
        &server_name,
        tcp,
        session.clone(),
        window,
        pane_target.window_id,
        pane_target.pane_id,
        format.as_u8(),
        colors,
        capture,
    )
    .map_err(|e| {
        // Session miss while the name matches a running server → hint `-s`.
        if let Some(s) = &session
            && e.to_string().contains("no session")
            && local_server_exists(s)
        {
            io::Error::new(
                e.kind(),
                format!("{e} — '{s}' is also a running server; try `-s {s}` or `-t {s}:<session>`"),
            )
        } else {
            e
        }
    })?;

    let to_stdout = dest.print || (dest.file.is_none() && !dest.clipboard);
    if to_stdout {
        print!("{content}");
        if !content.ends_with('\n') {
            println!();
        }
    }
    if let Some(path) = dest.file {
        std::fs::write(path, &content)?;
    }
    if dest.clipboard && !client::copy_mode::copy_to_clipboard(&content) {
        return Err(io::Error::other(
            "clipboard: no pbcopy/wl-copy/xclip/xsel found",
        ));
    }
    Ok(())
}

/// CLI: send keys to a pane's PTY.
fn cli_send_keys(
    server: Option<&str>,
    target: &cmd::Target,
    keys: &[u8],
    quiet: bool,
) -> io::Result<()> {
    let server = resolve_cli_server(server, target.server.as_deref())?;
    let mut target = target.clone();
    rewrite_relative_pane_target(&server, &mut target)?;
    let pane_target = parse_cli_pane_target(&target)?;
    let session = pane_target.session.clone();
    let window = pane_target.window;
    let mut stream = connect_to_server(&server)?;
    let proto = identify_cli(&mut stream)?;
    require_stable_id_proto(proto, &pane_target)?;
    if !quiet {
        eprintln!(
            "lrmux: send-keys: server={server} session={session:?} window={window:?} window_id={:?} pane_id={:?} keys={:?} ({} bytes)",
            pane_target.window_id,
            pane_target.pane_id,
            String::from_utf8_lossy(keys),
            keys.len()
        );
    }
    let msg = proto::encode_client(&ClientMsg::SendKeys {
        session,
        window,
        keys: keys.to_vec(),
        window_id: pane_target.window_id,
        pane_id: pane_target.pane_id,
    });
    proto::send(&mut stream, &msg)?;
    // Wait for the server's SendKeysAck — the command's exit code must
    // reflect whether the keys actually reached a pane. Bounded so an
    // older server (no ack support) fails instead of hanging.
    stream.set_nonblocking(true)?;
    let ack = {
        let mut rd =
            crate::ipc::stream::DeadlineReader::new(&mut stream, std::time::Duration::from_secs(3));
        loop {
            match proto::decode_server(&mut rd) {
                Ok(ServerMsg::SendKeysAck { ok, reason }) => break Ok((ok, reason)),
                Ok(_) => continue, // unrelated messages (e.g. status bar)
                Err(e) => break Err(e),
            }
        }
    };
    let _ = stream.set_nonblocking(false);
    match ack {
        Ok((true, reason)) => {
            if !quiet {
                eprintln!("lrmux: send-keys: {reason}");
            }
            Ok(())
        }
        Ok((false, reason)) => Err(io::Error::other(reason)),
        Err(e) if e.kind() == io::ErrorKind::TimedOut => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "send-keys: server did not acknowledge within 3s (older server?)",
        )),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("send-keys: no acknowledgment from server: {e}"),
        )),
    }
}

/// CLI: send synthetic input events (mouse reports, focus events) to a
/// pane's PTY. Same connection flow as `cli_send_keys`, waiting for the
/// server's SendEventAck so the exit code reflects delivery.
fn cli_send_event(
    server: Option<&str>,
    target: &cmd::Target,
    events: &[proto::InputEvent],
    quiet: bool,
) -> io::Result<()> {
    let server = resolve_cli_server(server, target.server.as_deref())?;
    let mut target = target.clone();
    rewrite_relative_pane_target(&server, &mut target)?;
    let pane_target = parse_cli_pane_target(&target)?;
    let session = pane_target.session.clone();
    let window = pane_target.window;
    let mut stream = connect_to_server(&server)?;
    let proto = identify_cli(&mut stream)?;
    require_stable_id_proto(proto, &pane_target)?;
    if !quiet {
        eprintln!(
            "lrmux: send-event: server={server} session={session:?} window={window:?} window_id={:?} pane_id={:?} events={events:?}",
            pane_target.window_id, pane_target.pane_id
        );
    }
    let msg = proto::encode_client(&ClientMsg::SendEvent {
        session,
        window,
        events: events.to_vec(),
        window_id: pane_target.window_id,
        pane_id: pane_target.pane_id,
    });
    proto::send(&mut stream, &msg)?;
    stream.set_nonblocking(true)?;
    let ack = {
        let mut rd =
            crate::ipc::stream::DeadlineReader::new(&mut stream, std::time::Duration::from_secs(3));
        loop {
            match proto::decode_server(&mut rd) {
                Ok(ServerMsg::SendEventAck { ok, reason }) => break Ok((ok, reason)),
                Ok(_) => continue, // unrelated messages (e.g. status bar)
                Err(e) => break Err(e),
            }
        }
    };
    let _ = stream.set_nonblocking(false);
    match ack {
        Ok((true, reason)) => {
            if !quiet {
                eprintln!("lrmux: send-event: {reason}");
            }
            Ok(())
        }
        Ok((false, reason)) => Err(io::Error::other(reason)),
        Err(e) if e.kind() == io::ErrorKind::TimedOut => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "send-event: server did not acknowledge within 3s (older server?)",
        )),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("send-event: no acknowledgment from server: {e}"),
        )),
    }
}

/// Bootstrap for a freshly forked server: first session/window options.
#[derive(Default)]
struct ServerInit<'a> {
    command: Option<&'a str>,
    session: Option<&'a str>,
    cwd: Option<&'a str>,
}

/// Fork a server process. The child binds the socket and runs the event loop.
fn fork_server(
    sock: &Path,
    tcp_addr: Option<&str>,
    ws_addr: Option<&str>,
    headless: bool,
    manager: bool,
    init: ServerInit<'_>,
) -> io::Result<()> {
    // CWD for the first session: explicit `-c`, else the client's current
    // directory (where this `lrmux` process was invoked).
    let cwd_owned = init.cwd.map(|s| s.to_string()).or_else(|| {
        std::env::current_dir()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    });

    // Pass bootstrap options to the child via env (cleared after fork in
    // both parent and by the server's take_bootstrap()).
    // Safety: single-threaded around fork.
    unsafe {
        match init.command {
            Some(cmd) => std::env::set_var("LRMUX_INIT_COMMAND", cmd),
            None => std::env::remove_var("LRMUX_INIT_COMMAND"),
        }
        match init.session {
            Some(name) => std::env::set_var("LRMUX_INIT_SESSION", name),
            None => std::env::remove_var("LRMUX_INIT_SESSION"),
        }
        match cwd_owned.as_deref() {
            Some(cwd) => std::env::set_var("LRMUX_INIT_CWD", cwd),
            None => std::env::remove_var("LRMUX_INIT_CWD"),
        }
        // Pass outer cell pixel size so the first pane's PTY reports
        // non-zero ws_xpixel/ws_ypixel (kitten icat requires this).
        // Prefer a live ioctl; otherwise keep a caller-supplied
        // LRMUX_INIT_PIXELS (headless tests / agents without a TTY).
        match crate::term::winsize::outer().and_then(|ws| ws.cell_size()) {
            Some((cw, ch)) => {
                std::env::set_var("LRMUX_INIT_PIXELS", format!("{cw},{ch}"));
            }
            None => {
                let keep = std::env::var("LRMUX_INIT_PIXELS").ok().is_some_and(|s| {
                    let mut it = s.split(',');
                    matches!(
                        (it.next(), it.next()),
                        (Some(a), Some(b))
                            if a.parse::<u16>().ok().is_some_and(|n| n > 0)
                                && b.parse::<u16>().ok().is_some_and(|n| n > 0)
                    )
                });
                if !keep {
                    std::env::remove_var("LRMUX_INIT_PIXELS");
                }
            }
        }
    }

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // Child process — become the server.
        // Inherits the client's TERM/COLORTERM as-is (never rewritten).
        unsafe {
            libc::setsid();
        }
        let sock = sock.to_path_buf();
        let tcp = tcp_addr.map(|s| s.to_string());
        let ws = ws_addr.map(|s| s.to_string());
        match server::run(&sock, tcp.as_deref(), ws.as_deref(), headless, manager) {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!("lrmux server: {e}");
                std::process::exit(1);
            }
        }
    }
    // Parent — drop init env so it doesn't leak into later client work.
    unsafe {
        std::env::remove_var("LRMUX_INIT_COMMAND");
        std::env::remove_var("LRMUX_INIT_SESSION");
        std::env::remove_var("LRMUX_INIT_CWD");
        std::env::remove_var("LRMUX_INIT_PIXELS");
    }
    Ok(())
}

/// Wait for the server to bind the socket (retry loop).
/// Just checks for socket file existence — the kernel will queue
/// the client's connect() until the server calls accept().
fn wait_for_server(sock: &Path) -> io::Result<()> {
    // Poll until the socket accepts connections — a stale socket file that
    // merely exists must not satisfy this wait (connect on it fails with
    // ECONNREFUSED until the new server rebinds).
    for _ in 0..500 {
        if ipc::server_exists(sock) {
            return Ok(());
        }
        crate::compat::sleep(Duration::from_millis(10));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "server did not start in time",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kill_server_name_accepts_t_alias() {
        let parsed = cmd::parse_flags(&["-t".into(), "pixprobe".into()]);
        assert_eq!(kill_server_name_from(&parsed).as_deref(), Some("pixprobe"));
        let parsed = cmd::parse_flags(&["--target".into(), "icat-test".into()]);
        assert_eq!(kill_server_name_from(&parsed).as_deref(), Some("icat-test"));
        let parsed = cmd::parse_flags(&["-s".into(), "explicit".into()]);
        assert_eq!(kill_server_name_from(&parsed).as_deref(), Some("explicit"));
        // -s wins over -t when both are present
        let parsed =
            cmd::parse_flags(&["-s".into(), "from-s".into(), "-t".into(), "from-t".into()]);
        assert_eq!(kill_server_name_from(&parsed).as_deref(), Some("from-s"));
    }

    #[test]
    fn cli_pane_target_keeps_stable_ids() {
        let t = cmd::Target::parse("%62");
        let parsed = parse_cli_pane_target(&t).unwrap();
        assert_eq!(parsed.pane_id, Some(62));
        assert_eq!(parsed.window, None);
        assert_eq!(parsed.window_id, None);

        let t = cmd::Target::parse("sess:@300");
        let parsed = parse_cli_pane_target(&t).unwrap();
        assert_eq!(parsed.session.as_deref(), Some("sess"));
        assert_eq!(parsed.window_id, Some(300));
        assert_eq!(parsed.window, None);

        let t = cmd::Target::parse("sess:2");
        let parsed = parse_cli_pane_target(&t).unwrap();
        assert_eq!(parsed.window, Some(2));
        assert_eq!(parsed.window_id, None);

        let t = cmd::Target::parse("+1");
        assert_eq!(t.window.as_deref(), Some("+1"));
        assert_eq!(cmd::relative_pane_offset("+1"), Some(1));
    }

    fn sample_relative_tree() -> Vec<proto::WindowTreeSession> {
        vec![proto::WindowTreeSession {
            id: 3,
            name: "work".into(),
            windows: vec![
                proto::WindowTreeWindow {
                    id: 4,
                    index: 0,
                    name: "zsh".into(),
                    cols: 80,
                    rows: 24,
                    zoomed: false,
                    activity: false,
                    viewed: true,
                    panes: vec![
                        proto::WindowTreePane {
                            id: 7,
                            index: 0,
                            cols: 40,
                            rows: 24,
                            active: true,
                            exited: false,
                            command: "zsh".into(),
                        },
                        proto::WindowTreePane {
                            id: 8,
                            index: 1,
                            cols: 40,
                            rows: 24,
                            active: false,
                            exited: false,
                            command: "vim".into(),
                        },
                    ],
                },
                proto::WindowTreeWindow {
                    id: 5,
                    index: 1,
                    name: "ssh".into(),
                    cols: 80,
                    rows: 24,
                    zoomed: false,
                    activity: false,
                    viewed: false,
                    panes: vec![proto::WindowTreePane {
                        id: 9,
                        index: 0,
                        cols: 80,
                        rows: 24,
                        active: true,
                        exited: false,
                        command: "ssh".into(),
                    }],
                },
            ],
        }]
    }

    #[test]
    fn relative_target_steps_panes_in_lsw_order() {
        let tree = sample_relative_tree();
        // Split: +1 from the first pane is the sibling, not the next tab.
        assert_eq!(
            neighbor_pane(&tree, 7, Some("$3"), 1).unwrap(),
            ("$3".into(), 8)
        );
        // Then the next window.
        assert_eq!(
            neighbor_pane(&tree, 8, Some("work"), 1).unwrap(),
            ("$3".into(), 9)
        );
        assert_eq!(neighbor_pane(&tree, 9, None, -1).unwrap(), ("$3".into(), 8));
        let end = neighbor_pane(&tree, 9, Some("$3"), 1).unwrap_err();
        assert!(end.to_string().contains("no pane after %9"), "{end}");
        let start = neighbor_pane(&tree, 7, Some("$3"), -1).unwrap_err();
        assert!(start.to_string().contains("no pane before %7"), "{start}");
        let zero = neighbor_pane(&tree, 7, Some("$3"), 0).unwrap_err();
        assert!(zero.to_string().contains("+0"), "{zero}");
        let missing = neighbor_pane(&tree, 99, Some("$3"), 1).unwrap_err();
        assert!(missing.to_string().contains("caller pane %99"), "{missing}");
    }

    #[test]
    fn window_tree_lists_split_panes_and_stable_ids() {
        let tree = vec![proto::WindowTreeSession {
            id: 1,
            name: "lrmux".into(),
            windows: vec![proto::WindowTreeWindow {
                id: 4,
                index: 0,
                name: "zsh".into(),
                cols: 120,
                rows: 40,
                zoomed: false,
                activity: false,
                viewed: true,
                panes: vec![
                    proto::WindowTreePane {
                        id: 7,
                        index: 0,
                        cols: 60,
                        rows: 40,
                        active: true,
                        exited: false,
                        command: "zsh".into(),
                    },
                    proto::WindowTreePane {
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
        }];
        let text = format_window_tree(&tree);
        assert!(text.contains("$1  lrmux"));
        assert!(text.contains("@4  pos 0  zsh"));
        assert!(text.contains("%7  zsh"));
        assert!(text.contains("%8  vim"));
        assert!(text.contains("active"));
    }
}
