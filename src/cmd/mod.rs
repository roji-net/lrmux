// cmd: tmux-style command parser shared by CLI and control mode.
//
// Parses commands like:
//   new-session -s <name> -c <cwd> [-- <cmd>]
//   send-keys -t <session>:<window> <keys>
//   capture-pane -t <target> -p
//
// The parser is shared between the CLI (main.rs) and the control mode
// client, so both use identical syntax.

use std::collections::HashMap;

/// A parsed target: `[server:][session][:window]` (tmux-style + optional server).
/// Empty parts mean "current" / resolve from context (`LRMUX_*`, unique server).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Target {
    pub server: Option<String>,
    pub session: Option<String>,
    pub window: Option<String>,
}

impl Target {
    /// Parse without probing live servers. Two-part forms are always
    /// `session:window`. Three-part forms are `server:session:window`.
    /// A bare number is a window index (tmux convention).
    /// `@N` is a stable window id and `%N` is a stable pane id.
    /// `+N` / `-N` is a relative pane offset from the caller's pane.
    pub fn parse(s: &str) -> Self {
        Self::parse_with(s, |_| false)
    }

    /// Like [`parse`], but when `server_exists` reports a live local server
    /// for the first component, prefer `server` / `server:session` over
    /// treating that component as a session name (matches `capture-pane`).
    pub fn parse_with(s: &str, server_exists: impl Fn(&str) -> bool) -> Self {
        if s.is_empty() {
            return Self::default();
        }
        let parts: Vec<&str> = s.split(':').collect();
        match parts.as_slice() {
            [a] => {
                if is_window_token(a) {
                    Self {
                        window: Some((*a).to_string()),
                        ..Self::default()
                    }
                } else if server_exists(a) {
                    Self {
                        server: Some((*a).to_string()),
                        ..Self::default()
                    }
                } else {
                    Self {
                        session: Some((*a).to_string()),
                        ..Self::default()
                    }
                }
            }
            [a, b] => {
                let b_is_index = is_window_token(b);
                if a.is_empty() {
                    // ":N" → window in current session
                    Self {
                        window: if b.is_empty() {
                            None
                        } else {
                            Some((*b).to_string())
                        },
                        ..Self::default()
                    }
                } else if !b_is_index && !b.is_empty() && server_exists(a) {
                    Self {
                        server: Some((*a).to_string()),
                        session: Some((*b).to_string()),
                        ..Self::default()
                    }
                } else {
                    Self {
                        session: Some((*a).to_string()),
                        window: if b.is_empty() {
                            None
                        } else {
                            Some((*b).to_string())
                        },
                        ..Self::default()
                    }
                }
            }
            [a, b, c, ..] => Self {
                server: Some((*a).to_string()),
                session: Some((*b).to_string()),
                window: Some((*c).to_string()),
            },
            [] => Self::default(),
        }
    }
}

/// Window index (`N`), stable window id (`@N`), stable pane id (`%N`),
/// or a relative pane offset (`+N` / `-N`).
fn is_window_token(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    if relative_pane_offset(s).is_some() {
        return true;
    }
    let rest = s.strip_prefix('@').or_else(|| s.strip_prefix('%'));
    matches!(rest, Some(id) if !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()))
}

/// Flag values normally cannot start with `-`. Relative pane targets
/// such as `-1` are the exception, so `capture-pane -t -1` works.
fn is_flag_value(s: &str) -> bool {
    !s.starts_with('-') || relative_pane_offset(s).is_some()
}

/// `+N` / `-N` pane offset. `+0` and `-0` parse so the CLI can reject
/// them instead of treating the token as a session name.
pub fn relative_pane_offset(s: &str) -> Option<i32> {
    let (neg, digits) = if let Some(rest) = s.strip_prefix('+') {
        (false, rest)
    } else {
        (true, s.strip_prefix('-')?)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: i32 = digits.parse().ok()?;
    Some(if neg { -n } else { n })
}

/// Pick the server for a CLI command that takes `-s` / a target with an
/// optional server component.
///
/// Order: explicit `-s` or `target.server` → nested `LRMUX_SERVER` →
/// test harness `LRMUX_CLI_SERVER` → the sole local server → error when
/// zero or multiple locals (ambiguity).
pub fn resolve_cli_server(
    flag_server: Option<&str>,
    target_server: Option<&str>,
    nested_server: Option<&str>,
    cli_server_override: Option<&str>,
    local_servers: &[String],
) -> Result<String, String> {
    if let Some(s) = flag_server.filter(|s| !s.is_empty()) {
        return Ok(s.to_string());
    }
    if let Some(s) = target_server.filter(|s| !s.is_empty()) {
        return Ok(s.to_string());
    }
    if let Some(s) = nested_server.filter(|s| !s.is_empty()) {
        return Ok(s.to_string());
    }
    if let Some(s) = cli_server_override.filter(|s| !s.is_empty()) {
        return Ok(s.to_string());
    }
    match local_servers {
        [] => Err(
            "no lrmux servers running; start one with `lrmux new-server` \
             or pass `-s <server>`"
                .into(),
        ),
        [only] => Ok(only.clone()),
        many => Err(format!(
            "ambiguous server — {} running ({}); pass `-s <server>`, \
             use `-t server:session:window`, or run from inside a pane \
             (uses $LRMUX_SERVER)",
            many.len(),
            many.join(", ")
        )),
    }
}

/// Parsed flags from a command line.
/// Stores both short (-s value) and long (--session value) flags,
/// plus positional args and everything after `--`.
#[derive(Default)]
pub struct ParsedCmd {
    /// Short flags: "-s" → "value", "-d" → "" (boolean flags have empty value).
    pub flags: HashMap<String, String>,
    /// Positional arguments (not flags, not after `--`).
    pub positional: Vec<String>,
    /// Everything after `--` (the command to run).
    pub after_dash: Vec<String>,
}

impl ParsedCmd {
    /// Get a flag value by any of its names (e.g. "s" or "session").
    pub fn get(&self, name: &str) -> Option<&str> {
        self.flags.get(name).map(|s| s.as_str())
    }

    /// Check if a boolean flag is set.
    pub fn has(&self, name: &str) -> bool {
        self.flags.contains_key(name)
    }

    /// Get the target (-t / --target).
    pub fn target(&self) -> Target {
        match self.get("t").or_else(|| self.get("target")) {
            Some(t) => Target::parse(t),
            None => Target::default(),
        }
    }
}

/// Parsed `-S`/`-E`/`--scrollback`/`-H` options for `capture-pane`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureOpts {
    pub history: crate::server::CaptureHistory,
    pub include_headers: bool,
}

/// Parse capture history/header flags (shared by CLI and control-mode).
///
/// - Default: visible grid only, no headers
/// - `--scrollback` or any `-S`/`-E`: history range (defaults `-` .. `-`)
/// - `-S -<n>` / `-E -<n>`: tmux-style indexes (negatives from end)
/// - `-H` / `--include-headers`: prepend `#` metadata block
pub fn parse_capture_opts(args: &[String], parsed: &ParsedCmd) -> CaptureOpts {
    let include_headers = parsed.has("include-headers")
        || parsed.has("H")
        || args.iter().any(|a| {
            a.len() >= 2
                && a.starts_with('-')
                && !a.starts_with("--")
                && a[1..].chars().all(|c| c.is_ascii_alphabetic())
                && a[1..].contains('H')
        });

    let start_raw = capture_line_flag(args, parsed, 'S', "S");
    let end_raw = capture_line_flag(args, parsed, 'E', "E");
    let want_history = parsed.has("scrollback") || start_raw.is_some() || end_raw.is_some();

    let history = if want_history {
        crate::server::CaptureHistory::Range {
            start: parse_capture_line(start_raw.as_deref(), true),
            end: parse_capture_line(end_raw.as_deref(), false),
        }
    } else {
        crate::server::CaptureHistory::Visible
    };

    CaptureOpts {
        history,
        include_headers,
    }
}

/// Backward-compatible helper: true when history is not visible-only.
pub fn capture_includes_scrollback(args: &[String], parsed: &ParsedCmd) -> bool {
    !parse_capture_opts(args, parsed).history.is_visible_only()
}

fn capture_line_flag(
    args: &[String],
    parsed: &ParsedCmd,
    short: char,
    key: &str,
) -> Option<String> {
    let prefix = format!("-{short}");
    // Prefer glued forms (`-S-200`) and explicit next-token values
    // (`-S -200`). `parse_flags` treats values that start with `-` as
    // new flags, so `parsed.get("S")` is often "" for `-S -200`.
    for (i, a) in args.iter().enumerate() {
        if let Some(rest) = a.strip_prefix(&prefix)
            && !rest.is_empty()
            && (rest == "-" || rest.parse::<i64>().is_ok())
        {
            return Some(rest.to_string());
        }
        if a == &prefix {
            if let Some(next) = args.get(i + 1)
                && (next.as_str() == "-" || next.parse::<i64>().is_ok())
            {
                return Some(next.clone());
            }
            // Bare `-S` / `-E` with no usable value → open end.
            return Some("-".into());
        }
    }
    if let Some(v) = parsed.get(key) {
        return Some(if v.is_empty() {
            "-".into()
        } else {
            v.to_string()
        });
    }
    None
}

fn parse_capture_line(raw: Option<&str>, is_start: bool) -> i32 {
    match raw {
        None | Some("-") | Some("") => {
            if is_start {
                i32::MIN
            } else {
                i32::MAX
            }
        }
        Some(s) => s
            .parse::<i32>()
            .unwrap_or(if is_start { i32::MIN } else { i32::MAX }),
    }
}

/// Parse a command line into a ParsedCmd.
/// Supports:
///   -s value, -s=value       (short flag with value)
///   --session value, --session=value  (long flag with value)
///   -d, -p, -q               (boolean flags, no value)
///   positional args          (non-flag args before `--`)
///   -- args                  (everything after `--` is captured)
pub fn parse_flags(args: &[String]) -> ParsedCmd {
    let mut cmd = ParsedCmd::default();
    let mut i = 0;
    let mut after_dash = false;

    while i < args.len() {
        if after_dash {
            cmd.after_dash.push(args[i].clone());
            i += 1;
            continue;
        }

        let arg = &args[i];

        if arg == "--" {
            after_dash = true;
            i += 1;
            continue;
        }

        // Long flag: --name or --name=value
        if let Some(rest) = arg.strip_prefix("--") {
            if let Some((name, value)) = rest.split_once('=') {
                cmd.flags.insert(name.to_string(), value.to_string());
            } else {
                // Could be a boolean flag or a flag with value in next arg.
                // Known boolean flags: d (detach), p (print), q (quiet), P (detached)
                if matches!(
                    rest,
                    "detach"
                        | "print"
                        | "quiet"
                        | "detached"
                        | "colors"
                        | "clipboard"
                        | "scrollback"
                        | "include-headers"
                        | "headless"
                        | "shift"
                        | "alt"
                        | "ctrl"
                ) {
                    cmd.flags.insert(rest.to_string(), String::new());
                } else if i + 1 < args.len() && is_flag_value(&args[i + 1]) {
                    cmd.flags.insert(rest.to_string(), args[i + 1].clone());
                    i += 1;
                } else {
                    cmd.flags.insert(rest.to_string(), String::new());
                }
            }
            i += 1;
            continue;
        }

        // Short flag: -s value, -s=value, -d (boolean)
        if arg.starts_with('-') && arg.len() >= 2 && arg != "-" {
            let flag_part = &arg[1..];
            if let Some((name, value)) = flag_part.split_once('=') {
                cmd.flags.insert(name.to_string(), value.to_string());
            } else {
                // Known boolean short flags: d, p, q, P, H (capture headers)
                if matches!(flag_part, "d" | "p" | "q" | "P" | "H") {
                    cmd.flags.insert(flag_part.to_string(), String::new());
                } else if i + 1 < args.len() && is_flag_value(&args[i + 1]) {
                    cmd.flags.insert(flag_part.to_string(), args[i + 1].clone());
                    i += 1;
                } else {
                    cmd.flags.insert(flag_part.to_string(), String::new());
                }
            }
            i += 1;
            continue;
        }

        // Positional argument.
        cmd.positional.push(arg.clone());
        i += 1;
    }

    cmd
}

/// One CLI command: canonical name, aliases, and its own help text.
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub summary: &'static str,
    /// Usage lines, already indented for printing under `USAGE:`.
    pub usage: &'static str,
    pub body: &'static str,
}

/// Commands shown by `lrmux --help`. Aliases share this entry's help.
pub static COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "attach",
        aliases: &["attach-session"],
        summary: "Attach to a session",
        usage: "    \
lrmux attach [-s <server>] [-t <[server:]session> | <target>]\n    \
lrmux attach <host:port> [<session>]\n    \
lrmux attach --tcp <host:port> [-t <session>]\n    \
lrmux attach -CC [-s <server>]",
        body: "\
-s, --server <name|host:port>   Local server name, or a TCP address\n\
-t, --target <session>          Session to attach\n\
--tcp <host:port>               Connect over TCP instead of a local socket\n\
-CC                             iTerm2 control mode\n\
\n\
A target shaped like <ipv4>:<port>, [<ipv6>]:<port>, or <host.domain>:<port>\n\
opens a TCP connection. It is not looked up as a Unix socket.\n\
<server>:<session> selects a session on a local server when <server> is not\n\
an address (or when a local server with that name is already running).\n\
\n\
The same PSK must be set on both sides (config network.psk, LRMUX_PSK, or --psk).\n\
Telnet and nc will connect and drop: the TCP port speaks TLS, not a text protocol.",
    },
    CommandSpec {
        name: "new-session",
        aliases: &["new"],
        summary: "Create a session and attach",
        usage: "    lrmux new-session [-s <name>] [-c <cwd>] [-d|--headless] [--] [<cmd> [args...]]",
        body: "\
-s, --session <name>       Session name\n\
-c, --cwd <dir>            Start directory (not a shell command)\n\
-d, --detach, --headless   Create the session and return to the shell.\n    \
If no server is running, start a headless one first.\n\
-- <cmd> [args...]         Command for the first window ($SHELL -ci)",
    },
    CommandSpec {
        name: "new-server",
        aliases: &["start-server"],
        summary: "Start a server and attach",
        usage: "    \
lrmux new-server [-s <name>] [--tcp <addr>] [--ws <addr>] [--headless] [-CC] [--] [<cmd> [args...]]",
        body: "\
-s, --server <name>    Server name (default: an unused local name).\n    \
The first session gets this name too.\n\
--tcp <addr>           Listen address, e.g. 0.0.0.0:17281.\n    \
A trailing + (0.0.0.0:17280+) binds the first free port from there.\n    \
This is where the server binds. The local client still\n    \
attaches on the Unix socket, not via this address.\n    \
Config: tcp_listen = \"auto\" in ~/.config/lrmux/config.toml does the same\n    \
for every server, without passing --tcp.\n\
--ws <addr>            WebSocket listen address\n\
--headless             Start the server and return. Do not attach.\n    \
`start-server` is an alias of `new-server --headless`.\n\
-CC                    iTerm2 control mode (the server does not take the terminal)\n\
-- <cmd> [args...]     Command for the first session\n\
\n\
Without --headless the server stays in the foreground client. Headless is opt-in.",
    },
    CommandSpec {
        name: "manager",
        aliases: &[],
        summary: "Start a standalone session manager (peer directory)",
        usage: "    lrmux manager [-s <name>] [--tcp <addr>]",
        body: "\
-s, --server <name>    Manager name (default: \"manager\").\n    \
The name is its Unix socket: /tmp/lrmux-<UID>/<name>\n\
--tcp <addr>           Listen address for registrations and peer queries.\n    \
Default: network.tcp_listen from config, else \"auto\"\n    \
(binds the first free port from 17280).\n\
\n\
A manager hosts no sessions. It holds the peer cache, answers\n    \
ListPeers, accepts Register announcements from other nodes, and stays\n    \
running until killed. Intended for always-on rendezvous nodes\n    \
(e.g. a home server or add-on). See docs/MESH.md.\n\
\n\
Peer nodes register by listing the manager under [peers] managers\n    \
in their config.toml. A normal server can also act as a directory\n    \
with [peers] directory = true.",
    },
    CommandSpec {
        name: "new-window",
        aliases: &["neww"],
        summary: "Create a window",
        usage: "    lrmux new-window [-t <target>] [-n <name>] [-c <cwd>] [--] [<cmd> [args...]]",
        body: "\
-t, --target <target>   Session (and optional window) to act on\n\
-n, --name <name>       Window name\n\
-c, --cwd <dir>         Start directory\n\
-- <cmd> [args...]      Command for the new window",
    },
    CommandSpec {
        name: "select-session",
        aliases: &[],
        summary: "Switch the attached client to a session",
        usage: "    lrmux select-session -t <name>",
        body: "-t, --target <name>   Session name on the current server",
    },
    CommandSpec {
        name: "kill-session",
        aliases: &["kills"],
        summary: "Kill a session",
        usage: "    lrmux kill-session -t <name>",
        body: "-t, --target <name>   Session name\n\nNot yet implemented from the CLI (use kill-server, or Ctrl-A K inside).",
    },
    CommandSpec {
        name: "kill-window",
        aliases: &["killw"],
        summary: "Kill a window",
        usage: "    lrmux kill-window -t <target>",
        body: "-t, --target <target>   Window to kill\n\nNot yet implemented from the CLI (use Ctrl-A x inside).",
    },
    CommandSpec {
        name: "select-window",
        aliases: &["selectw"],
        summary: "Select a window",
        usage: "    lrmux select-window -t <target>",
        body: "-t, --target <target>   Window to select\n\nNot yet implemented from the CLI (use Ctrl-A 0-9 or Ctrl-A n/p).",
    },
    CommandSpec {
        name: "rename-window",
        aliases: &["renamew"],
        summary: "Rename a window",
        usage: "    lrmux rename-window -t <target> <name>",
        body: "-t, --target <target>   Window to rename\n<name>                   New name\n\nNot yet implemented from the CLI.",
    },
    CommandSpec {
        name: "send-keys",
        aliases: &["send"],
        summary: "Send keys to a pane",
        usage: "    lrmux send-keys [-s <server>] -t <target> <keys> [-q]",
        body: "\
-s, --server <server|host:port>  Server (required when several are running\n\
                                 and you are not inside a pane)\n\
-t, --target <target>   session, session:N, session:@id, session:%pane,\n\
                        @id, %pane, +1, -1, server:session, or\n\
                        server:session:N. Prefer @window / %pane from\n\
                        `lrmux lsw` — those ids stay put when tabs close.\n\
                        session:N is a position and renumbers. Do not use\n\
                        the iTerm tab number. +1 / -1 are the next /\n\
                        previous pane in `lrmux lsw` order from the\n\
                        caller's pane ($TMUX_PANE); they error at the ends.\n\
-q, --quiet             Suppress stderr\n\
\n\
Special keys: C-c, C-a, F1-F12, Enter, Tab, Escape, Space, BS,\n\
Up, Down, Left, Right, Home, End, PageUp, PageDown, M-x.\n\
Anything else is sent as literal text.\n\
\n\
To type a command and press Enter, pass Enter as its own argument:\n\
  lrmux send-keys -t sess:0 ls Enter\n\
(A quoted \"ls\\n\" sends the two characters \\\\ and n, not a newline.)",
    },
    CommandSpec {
        name: "send-event",
        aliases: &["sende"],
        summary: "Send a synthetic mouse/focus event to a pane",
        usage: "    lrmux send-event -t <target> <event> [<x> <y>] [options]",
        body: "\
-t, --target <target>   Pane to write: %pane, @window, session:N,\n\
                        session:%pane, +1, or -1. Prefer ids from\n\
                        `lrmux lsw`. +1 / -1 step from the caller's pane.\n\
<x> <y>                 1-based cell position (default: pane cursor)\n\
\n\
Events:\n\
  click                 press + release (see --button, --count)\n\
  mousedown, mouseup    button press / release\n\
  mousemove, hover      pointer motion (no button)\n\
  drag                  motion with --button held\n\
  wheel-up, wheel-down, wheel-left, wheel-right\n\
  focus-in, focus-out   focus reporting (mode 1004) events\n\
\n\
--button <b>            left|middle|right for click/drag (default: left)\n\
--shift --alt --ctrl    Modifier keys\n\
--count <n>             Repeat the event n times\n\
-q, --quiet             Suppress stderr\n\
\n\
Mouse reports are encoded in the pane's negotiated format\n\
(X10/UTF-8/SGR); the server warns when the pane has not enabled\n\
mouse tracking. Useful for driving and debugging TUI apps.",
    },
    CommandSpec {
        name: "capture-pane",
        aliases: &["capturep", "capture-window"],
        summary: "Print a pane's contents",
        usage: "    \
lrmux capture-pane [-s <server|host:port>] -t <target> [-p] [-c|--colors]\n    \
                   [-S <start>] [-E <end>] [--scrollback] [-H|--include-headers]\n    \
                   [--format ascii|ansi|html|markdown] [--clipboard] [--file <path>]",
        body: "\
-s, --server <server|host:port>  Server to query (name or TCP address).\n\
                                 With several servers and no -s / nested\n\
                                 $LRMUX_SERVER, the command errors (ambiguous).\n\
-t, --target <target>          Target pane: %pane, @window, N, session,\n\
                               session:N, session:@id, session:%pane,\n\
                               +1, -1, server:session or server:session:N.\n\
                               Prefer @id / %pane from `lrmux lsw`.\n\
                               session:N is a position and changes when\n\
                               tabs close. Split panes are addressed by %id.\n\
                               +1 / -1 are the next / previous pane in\n\
                               `lrmux lsw` order from $TMUX_PANE. An\n\
                               unsplit next tab is +1; inside a split,\n\
                               +1 is the next pane, then the next window.\n\
                               Ends error; there is no wrap.\n\
-p, --print                    Print to stdout\n\
-c, --colors                   Include cell styles\n\
-S <start>, -E <end>           History line range (tmux-compatible).\n\
                               `-` = start/end of history; negatives count\n\
                               from the end (`-S -100` ≈ last 100 lines).\n\
                               Default without -S/-E is the visible grid.\n\
--scrollback                   Shortcut for `-S - -E -` (full history)\n\
-H, --include-headers          Prepend `#` metadata (server/session/pane/\n\
                               size/time) — useful for batch captures\n\
--format <ascii|ansi|html|markdown>\n\
--clipboard                    Copy to the system clipboard\n\
--file <path>                  Write to a file",
    },
    CommandSpec {
        name: "list-sessions",
        aliases: &["ls", "ls-sessions", "lss"],
        summary: "List sessions",
        usage: "    lrmux list-sessions [-s <server|host:port>]",
        body: "\
-s, --server <name|host:port>   One server, or a TCP address.\n\
                                With no -s, list local servers and LAN discovery.\n\
--tcp <host:port>               Query that endpoint.",
    },
    CommandSpec {
        name: "list-windows",
        aliases: &["lsw", "lswindow"],
        summary: "List sessions, windows, and panes with stable ids",
        usage: "    lrmux list-windows [-s <server>] [-t <session|@window|%pane>]",
        body: "\
-s, --server <server|host:port>  Server to query\n\
-t, --target <target>            Session name or $id. @window / %pane\n\
                                 lists the session that contains it.\n\
                                 With no -t, lists every session.\n\
\n\
Prints an ordered tree: session $id and name, each window's stable\n\
@id, current position, visible name, and size, then every pane with\n\
its stable %id, size, and foreground command. Split panes are included.\n\
\n\
Agents should keep @id and %id. The position column is only the current\n\
order and changes when a tab closes. Pass those ids to capture-pane,\n\
send-keys, and send-event. From inside a pane, +1 / -1 step through\n\
this same pane order.",
    },
    CommandSpec {
        name: "list-servers",
        aliases: &["ls-servers"],
        summary: "List running servers",
        usage: "    lrmux list-servers",
        body: "\
Local Unix sockets, LAN UDP discovery, TCP ListSessions to each\n    \
`network.scan` host/host:port (no UDP needed), and peers from\n    \
`[peers] managers`.",
    },
    CommandSpec {
        name: "list-peers",
        aliases: &["peers"],
        summary: "List known peers from a manager/directory",
        usage: "    lrmux list-peers [-s <name>] [--tcp <host:port>]",
        body: "\
Queries a manager (or a server with [peers] directory = true) for its\n    \
peer cache: known lrmux servers, their addresses, trust state, and\n    \
session names. With no -s, uses the nested/$LRMUX_SERVER or the sole\n    \
local server (errors if ambiguous); use --tcp for a remote manager.",
    },
    CommandSpec {
        name: "kill-server",
        aliases: &[],
        summary: "Stop a server",
        usage: "    lrmux kill-server [-s|-t] <name|host:port>",
        body: "\
-s, --server <name|host:port>   Local server, or a TCP address to send KillServer to.\n\
-t, --target <name|host:port>   Alias for -s (same as other subcommands).\n\
--tcp <host:port>               Same, as a global connect address.\n\
\n\
With no -s/-t, kills the CWD-named server (auto_server_name). Prefer an\n\
explicit name when more than one local server may be running.",
    },
    CommandSpec {
        name: "discover",
        aliases: &[],
        summary: "Probe the LAN for servers",
        usage: "    lrmux discover",
        body: "Broadcast a UDP discovery probe and print every server that answers.",
    },
    CommandSpec {
        name: "session-selector",
        aliases: &["ss"],
        summary: "Open the session selector",
        usage: "    lrmux session-selector",
        body: "Always show the selector, even when only one session exists.\nNeeds an interactive terminal (not from inside a pane).",
    },
    CommandSpec {
        name: "psk",
        aliases: &[],
        summary: "Show, set, or generate the TCP pre-shared key",
        usage: "    lrmux psk [show|set <secret>|generate]",
        body: "\
show        Print a short preview of the configured PSK\n\
set         Save a PSK to ~/.config/lrmux/config.toml\n\
generate    Create a random PSK, save it, and print it once\n\
\n\
Remote clients need the same secret via config, LRMUX_PSK, or --psk.",
    },
    CommandSpec {
        name: "versions",
        aliases: &["version"],
        summary: "Show client and server versions",
        usage: "    lrmux versions\n    lrmux -v\n    lrmux --version",
        body: "\
`lrmux -v` and `lrmux --version` print only this binary's version.\n\
`lrmux versions` also queries every running local server.",
    },
    CommandSpec {
        name: "control-mode",
        aliases: &["control"],
        summary: "tmux control mode for iTerm2",
        usage: "    lrmux -CC [-s <server|host:port>]\n    lrmux control-mode [-s <server|host:port>]",
        body: "\
-s, --server <name|host:port>   Server to control.\n\
                                A host:port connects over TCP.\n\
\n\
Also: `lrmux attach -CC -s <server>`.",
    },
];

/// Command name aliases (tmux-compatible).
/// Maps short names to canonical names.
pub fn canonical_name(name: &str) -> &str {
    if let Some(spec) = lookup(name) {
        return spec.name;
    }
    // Control-mode names that are not top-level CLI commands.
    match name {
        "splitw" => "split-window",
        "detach" => "detach-client",
        "display" | "displayp" => "display-message",
        "show" => "show-option",
        "showenv" => "show-environment",
        "setenv" => "set-environment",
        "set" => "set-option",
        "setw" | "set-window-option" => "set-window-option",
        "neww" => "new-window",
        "killw" => "kill-window",
        "resizep" => "resize-pane",
        "selectl" => "select-layout",
        other => other,
    }
}

/// Look up a command by canonical name or alias.
pub fn lookup(name: &str) -> Option<&'static CommandSpec> {
    COMMANDS
        .iter()
        .find(|c| c.name == name || c.aliases.contains(&name))
}

/// Build the wire events for `send-event` from parsed flags:
///   <event> [<x> <y>] [--button <b>] [--shift] [--alt] [--ctrl] [--count <n>]
///
/// Mouse names map to X10/SGR cb bits; "click" expands to press+release.
/// Coords are 1-based; omitted coords send 0, which the server resolves
/// to the pane's cursor cell. Shared by the CLI and control mode.
pub fn build_input_events(parsed: &ParsedCmd) -> Result<Vec<crate::proto::InputEvent>, String> {
    use crate::proto::{EV_FOCUS_IN, EV_FOCUS_OUT, EV_MOUSE, InputEvent};

    let name = parsed.positional.first().map(|s| s.as_str()).unwrap_or("");
    if name.is_empty() {
        return Err("usage: send-event <event> [<x> <y>]".into());
    }
    let mods: u8 = (parsed.has("shift") as u8) * 4
        + (parsed.has("alt") as u8) * 8
        + (parsed.has("ctrl") as u8) * 16;
    let button: u8 = match parsed
        .get("button")
        .or_else(|| parsed.get("b"))
        .unwrap_or("left")
    {
        "left" | "l" | "0" => 0,
        "middle" | "m" | "1" => 1,
        "right" | "r" | "2" => 2,
        other => return Err(format!("unknown --button '{other}' (left|middle|right)")),
    };
    let count = parsed
        .get("count")
        .or_else(|| parsed.get("n"))
        .map(|s| s.parse::<u32>())
        .transpose()
        .map_err(|_| "invalid --count".to_string())?
        .unwrap_or(1)
        .clamp(1, 255);

    let coord = |idx: usize| -> Result<u16, String> {
        match parsed.positional.get(idx) {
            Some(s) => s
                .parse::<u16>()
                .map_err(|_| format!("invalid coordinate '{s}'")),
            None => Ok(0),
        }
    };
    let (x, y) = (coord(1)?, coord(2)?);
    let mouse = |cb: u8, release: bool| InputEvent {
        kind: EV_MOUSE,
        cb: cb | mods,
        x,
        y,
        release,
    };
    let focus = |kind: u8| InputEvent {
        kind,
        cb: 0,
        x: 0,
        y: 0,
        release: false,
    };

    let mut events = Vec::new();
    for _ in 0..count {
        match name {
            "focus-in" | "focus" => events.push(focus(EV_FOCUS_IN)),
            "focus-out" | "blur" => events.push(focus(EV_FOCUS_OUT)),
            "click" | "mouseclick" => {
                events.push(mouse(button, false));
                events.push(mouse(button, true));
            }
            "mousedown" | "press" => events.push(mouse(button, false)),
            "mouseup" | "release" => events.push(mouse(button, true)),
            "mousemove" | "hover" | "motion" => events.push(mouse(0x20 | 0x03, false)),
            "drag" => events.push(mouse(0x20 | button, false)),
            "wheel-up" | "wheelup" | "wheel" => events.push(mouse(64, false)),
            "wheel-down" | "wheeldown" => events.push(mouse(65, false)),
            "wheel-left" => events.push(mouse(66, false)),
            "wheel-right" => events.push(mouse(67, false)),
            _ => {
                return Err(format!(
                    "unknown event '{name}' (click, mousedown, mouseup, mousemove, \
                     drag, wheel-up|down|left|right, focus-in, focus-out)"
                ));
            }
        }
    }
    Ok(events)
}

/// `new-session` should create the session and return, not attach.
pub fn session_detached(parsed: &ParsedCmd) -> bool {
    parsed.has("d") || parsed.has("detach") || parsed.has("detached") || parsed.has("headless")
}

/// Index of commands plus the shared environment / prefix notes.
pub fn format_global_help() -> String {
    let mut s = String::from(
        "\
lrmux — a modern, fast terminal multiplexer\n\
\n\
USAGE:\n    \
lrmux [COMMAND] [OPTIONS]\n    \
lrmux <command> --help\n    \
lrmux help <command>\n\
\n\
COMMANDS:\n",
    );
    for c in COMMANDS {
        let alias = if c.aliases.is_empty() {
            String::new()
        } else {
            format!(" ({})", c.aliases.join(", "))
        };
        s.push_str(&format!("    {:<18} {}{alias}\n", c.name, c.summary));
    }
    s.push_str(
        "\n\
    With no command, lrmux attaches via the session selector\n    \
(auto-join when exactly one reachable session exists).\n    \
lrmux -- <cmd> [args]    Create a new window running <cmd> and attach\n\
\n\
GLOBAL OPTIONS:\n    \
    --tcp <host:port>    Connect over TCP (client commands: attach, ls, kill-server, …)\n    \
--via <host:port>      Route TCP connects through that manager's relay\n    \
--psk <secret>       Pre-shared key for this process\n    \
--tmux-compat        Export tmux env vars (TMUX, TMUX_PANE) to pane children\n    \
-v, --version        Print this binary's version\n    \
-h, --help           This help, or `lrmux <command> --help` for one command\n\
\n\
On `new-server`, `--tcp` is the listen address, not a connect target.\n    \
`new-server --headless` (alias `start-server`) starts the server and returns.\n\
\n\
TARGETS (-t):\n    \
<session>             A session by name\n    \
<session>:<window>    A window by index in a session\n    \
@N / %N               Stable window or pane id from `lrmux lsw`\n    \
+1 / -1               Next / previous pane from the caller's pane\n    \
:<window>             Window in the current session\n    \
(empty)               Current session/window\n\
\n\
NESTED USAGE:\n    \
Running lrmux inside lrmux creates a new window (like Ctrl-A c).\n    \
Running `lrmux new-session` inside lrmux creates a new session.\n    \
`lrmux new-server` and `lrmux ss` need an interactive terminal to attach;\n    \
`new-server` from inside a pane still forks the server and returns.\n\
\n\
ENVIRONMENT:\n    \
LRMUX_SYSLOG=host:port   Send logs to remote syslog (UDP RFC 3164)\n    \
LRMUX_LOG_LEVEL=debug|info|warn|error   Log level (default: info)\n    \
LRMUX=1                  Set automatically inside lrmux panes\n    \
LRMUX_SERVER=name        Server name (set automatically inside lrmux panes)\n    \
LRMUX_SESSION=$id        Session id (set automatically inside lrmux panes)\n    \
LRMUX_PSK=<secret>       TCP pre-shared key override\n\
\n\
PREFIX KEY: Ctrl-A (default)\n\
\n\
COMMON PREFIX COMMANDS:\n    \
Ctrl-A c    New window\n    \
Ctrl-A n/p  Next/prev window\n    \
Ctrl-A Ctrl-A  Toggle last window\n    \
Ctrl-A a    Send Ctrl-A to pane\n    \
Ctrl-A 0-9  Select window\n    \
Ctrl-A C    New session\n    \
Ctrl-A N/P  Next/prev session\n    \
Ctrl-A S    Session chooser\n    \
Ctrl-A $    Rename session\n    \
Ctrl-A [    Enter copy mode\n    \
Ctrl-A ]    Paste\n    \
Ctrl-A d    Detach\n    \
Ctrl-A x    Kill pane\n    \
Ctrl-A F    Resize to terminal\n    \
Ctrl-A K    Kill session\n    \
Ctrl-A \\    Show server log\n    \
Ctrl-A ?    Show keybindings\n\
\n\
LOGS:\n    \
File: /tmp/lrmux-<UID>/logs/<server>.log\n    \
State: /tmp/lrmux-<UID>/logs/<server>.state\n    \
Ring log: Ctrl-A \\ (in-session, last 500 entries)\n\
\n\
TCP / remote:\n    \
lrmux new-server --tcp <addr> [--headless]   Listen on TCP\n    \
lrmux attach <host:port>                      Attach over TCP\n    \
lrmux --tcp <addr> [--psk <s>]                Attach / CLI over TCP\n    \
lrmux discover / ls / list-servers            Local + LAN inventory\n    \
lrmux psk generate|set|show                   Share one secret\n    \
Config: ~/.config/lrmux/config.toml [network]\n    \
safe_networks = [] (default) => TLS required for all TCP peers\n",
    );
    s
}

/// Help for one command. Aliases say which command they stand for.
pub fn format_command_help(invoked: &str) -> Result<String, String> {
    let spec = lookup(invoked)
        .ok_or_else(|| format!("unknown command '{invoked}'. Try `lrmux --help`."))?;
    let mut s = String::new();
    if invoked != spec.name {
        if invoked == "start-server" {
            s.push_str("`start-server` is an alias of `new-server --headless`.\n\n");
        } else {
            s.push_str(&format!("`{invoked}` is an alias of `{}`.\n\n", spec.name));
        }
    }
    s.push_str(&format!(
        "lrmux {} — {}\n\nUSAGE:\n{}\n",
        spec.name, spec.summary, spec.usage
    ));
    if !spec.aliases.is_empty() {
        s.push_str("\nALIASES:\n    ");
        s.push_str(&spec.aliases.join(", "));
        s.push('\n');
    }
    if !spec.body.is_empty() {
        s.push('\n');
        s.push_str(spec.body);
        if !spec.body.ends_with('\n') {
            s.push('\n');
        }
    }
    s.push_str("\n-h, --help    Show this help\n");
    Ok(s)
}

/// Where an `attach` argument points.
#[derive(Debug, PartialEq, Eq)]
pub enum AttachTarget {
    /// Connect to this `host:port`. `session` is optional.
    Tcp {
        addr: String,
        session: Option<String>,
    },
    /// Local Unix socket. `server` None means the default server.
    Local {
        server: Option<String>,
        session: Option<String>,
    },
}

/// True when `s` should open a TCP connection.
///
/// Matches `<ipv4>:<port>`, `[<ipv6>]:<port>`, and `<dotted-host>:<port>`.
/// A dotted host is left as a local `server:session` target when `local_name_exists`
/// reports that the host part is already a running Unix server.
pub fn is_tcp_connect_target(s: &str, local_name_exists: impl Fn(&str) -> bool) -> bool {
    let Some((host, port)) = split_host_port(s) else {
        return false;
    };
    if !is_tcp_port(port) {
        return false;
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    host.contains('.') && !host.contains('/') && !local_name_exists(host)
}

/// Resolve attach's `-s` / `-t` / positionals into a TCP endpoint or a local server.
///
/// `first_pos` / `second_pos` are positional args. When `-t` is set, the first
/// positional is an extra session name after a TCP address given as `-t` or
/// the sole target; when `-t` is absent, the first positional is the target
/// and the second is the session (`attach <host:port> <session>`).
pub fn classify_attach(
    server_flag: Option<&str>,
    target_flag: Option<&str>,
    first_pos: Option<&str>,
    second_pos: Option<&str>,
    local_name_exists: impl Fn(&str) -> bool,
) -> AttachTarget {
    if let Some(srv) = server_flag {
        let session = target_flag.or(first_pos).map(|s| s.to_string());
        if is_tcp_connect_target(srv, &local_name_exists) {
            return AttachTarget::Tcp {
                addr: srv.to_string(),
                session,
            };
        }
        return AttachTarget::Local {
            server: Some(srv.to_string()),
            session,
        };
    }

    let target = target_flag.or(first_pos);
    let extra = if target_flag.is_some() {
        first_pos
    } else {
        second_pos
    };
    let Some(t) = target else {
        return AttachTarget::Local {
            server: None,
            session: None,
        };
    };
    if is_tcp_connect_target(t, &local_name_exists) {
        return AttachTarget::Tcp {
            addr: t.to_string(),
            session: extra.map(|s| s.to_string()),
        };
    }
    if let Some((srv, sess)) = t.split_once(':') {
        return AttachTarget::Local {
            server: if srv.is_empty() {
                None
            } else {
                Some(srv.to_string())
            },
            session: if sess.is_empty() {
                None
            } else {
                Some(sess.to_string())
            },
        };
    }
    if local_name_exists(t) {
        return AttachTarget::Local {
            server: Some(t.to_string()),
            session: extra.map(|s| s.to_string()),
        };
    }
    AttachTarget::Local {
        server: None,
        session: Some(t.to_string()),
    }
}

fn split_host_port(s: &str) -> Option<(&str, &str)> {
    if let Some(rest) = s.strip_prefix('[') {
        let (host, port) = rest.split_once("]:")?;
        if host.is_empty() {
            return None;
        }
        return Some((host, port));
    }
    let (host, port) = s.rsplit_once(':')?;
    if host.is_empty() || host.contains(':') {
        return None;
    }
    Some((host, port))
}

fn is_tcp_port(s: &str) -> bool {
    matches!(s.parse::<u16>(), Ok(p) if p > 0)
}

#[derive(Clone, Copy, Default)]
struct KeyMods {
    ctrl: bool,
    meta: bool,
    shift: bool,
}

impl KeyMods {
    /// xterm/tmux modifier parameter: 1 + Shift + 2·Meta + 4·Ctrl.
    fn param(self) -> u8 {
        1 + u8::from(self.shift) + 2 * u8::from(self.meta) + 4 * u8::from(self.ctrl)
    }

    fn any(self) -> bool {
        self.ctrl || self.meta || self.shift
    }
}

/// Strip leading `C-` / `M-` / `S-` prefixes (any order, case-insensitive).
fn strip_key_mods(name: &str) -> (KeyMods, &str) {
    let mut mods = KeyMods::default();
    let mut rest = name;
    loop {
        let lower = rest.as_bytes();
        if lower.len() >= 2 && lower[1] == b'-' {
            match lower[0].to_ascii_lowercase() {
                b'c' => {
                    mods.ctrl = true;
                    rest = &rest[2..];
                    continue;
                }
                b'm' => {
                    mods.meta = true;
                    rest = &rest[2..];
                    continue;
                }
                b's' => {
                    mods.shift = true;
                    rest = &rest[2..];
                    continue;
                }
                _ => {}
            }
        }
        break;
    }
    (mods, rest)
}

/// xterm modifyOtherKeys encoding: `CSI 27 ; mod ; code ~`.
/// iTerm2 delegates these names to tmux under -CC so the pane (e.g. Claude)
/// receives the sequence it requested rather than a literal `S-Tab`.
fn encode_modify_other(mods: KeyMods, code: u32) -> Vec<u8> {
    format!("\x1b[27;{};{}~", mods.param(), code).into_bytes()
}

/// Cursor-key style with modifiers: `CSI 1 ; mod X` (X = A/B/C/D/H/F).
fn encode_mod_cursor(mods: KeyMods, final_byte: u8) -> Vec<u8> {
    if mods.any() {
        format!("\x1b[1;{}{}", mods.param(), final_byte as char).into_bytes()
    } else {
        vec![0x1b, b'[', final_byte]
    }
}

/// Numbered special with modifiers: `CSI n ~` or `CSI n ; mod ~`.
fn encode_mod_tilde(mods: KeyMods, n: u8) -> Vec<u8> {
    if mods.any() {
        format!("\x1b[{};{}~", n, mods.param()).into_bytes()
    } else {
        format!("\x1b[{n}~").into_bytes()
    }
}

fn encode_ctrl_ascii(ch: u8) -> Option<u8> {
    if ch.is_ascii_uppercase() {
        Some(ch - b'A' + 1)
    } else if ch.is_ascii_lowercase() {
        Some(ch - b'a' + 1)
    } else {
        match ch {
            b'@' | b' ' => Some(0x00),
            b'[' => Some(0x1b),
            b'\\' => Some(0x1c),
            b']' => Some(0x1d),
            b'^' => Some(0x1e),
            b'_' => Some(0x1f),
            b'?' => Some(0x7f),
            _ => None,
        }
    }
}

/// Resolve one tmux key name to bytes. Returns `None` for unknown names
/// (caller passes them through as literal UTF-8).
fn encode_tmux_key(name: &str) -> Option<Vec<u8>> {
    // Bare unicode codepoint: `0xNN` (iTerm2 non-`-H` form).
    if let Some(hex) = name.strip_prefix("0x").or_else(|| name.strip_prefix("0X")) {
        let cp = u32::from_str_radix(hex, 16).ok()?;
        let ch = char::from_u32(cp)?;
        let mut buf = [0u8; 4];
        return Some(ch.encode_utf8(&mut buf).as_bytes().to_vec());
    }

    let (mods, base) = strip_key_mods(name);
    if base.is_empty() {
        return None;
    }

    // Back-tab: tmux's canonical name is BTab; iTerm2 sends S-Tab.
    if base.eq_ignore_ascii_case("BTab")
        || (base.eq_ignore_ascii_case("Tab") && mods.shift && !mods.ctrl && !mods.meta)
    {
        return Some(b"\x1b[Z".to_vec());
    }

    // Function keys — unmodified keep SS3/CSI; with mods use CSI 1;mod / n;mod.
    let fkey = |n: u8, mods: KeyMods| -> Vec<u8> {
        match (n, mods.any()) {
            (1, false) => b"\x1bOP".to_vec(),
            (2, false) => b"\x1bOQ".to_vec(),
            (3, false) => b"\x1bOR".to_vec(),
            (4, false) => b"\x1bOS".to_vec(),
            (1..=4, true) => {
                format!("\x1b[1;{}{}", mods.param(), (b'P' + (n - 1)) as char).into_bytes()
            }
            (5, _) => encode_mod_tilde(mods, 15),
            (6, _) => encode_mod_tilde(mods, 17),
            (7, _) => encode_mod_tilde(mods, 18),
            (8, _) => encode_mod_tilde(mods, 19),
            (9, _) => encode_mod_tilde(mods, 20),
            (10, _) => encode_mod_tilde(mods, 21),
            (11, _) => encode_mod_tilde(mods, 23),
            (12, _) => encode_mod_tilde(mods, 24),
            _ => Vec::new(),
        }
    };

    // Named bases (case-insensitive for multi-char tmux names).
    let named: Option<Vec<u8>> =
        if base.eq_ignore_ascii_case("Enter") || base.eq_ignore_ascii_case("Return") {
            Some(if mods.any() {
                encode_modify_other(mods, 13)
            } else {
                vec![b'\r']
            })
        } else if base.eq_ignore_ascii_case("Tab") {
            Some(if mods.any() {
                encode_modify_other(mods, 9)
            } else {
                vec![b'\t']
            })
        } else if base.eq_ignore_ascii_case("Escape") || base.eq_ignore_ascii_case("Esc") {
            Some(if mods.any() {
                encode_modify_other(mods, 27)
            } else {
                vec![0x1b]
            })
        } else if base.eq_ignore_ascii_case("Space") {
            Some(if mods.ctrl && !mods.meta && !mods.shift {
                vec![0x00] // C-Space / C-@
            } else if mods.any() {
                encode_modify_other(mods, 32)
            } else {
                vec![b' ']
            })
        } else if base.eq_ignore_ascii_case("BSpace") || base.eq_ignore_ascii_case("BS") {
            Some(if mods.ctrl && !mods.meta && !mods.shift {
                // Ctrl-Backspace: modifyOtherKeys (Claude / iTerm2 -CC path).
                encode_modify_other(mods, 127)
            } else if mods.meta && !mods.ctrl && !mods.shift {
                vec![0x1b, 0x7f]
            } else if mods.any() {
                encode_modify_other(mods, 127)
            } else {
                vec![0x7f]
            })
        } else if base.eq_ignore_ascii_case("Up") {
            Some(encode_mod_cursor(mods, b'A'))
        } else if base.eq_ignore_ascii_case("Down") {
            Some(encode_mod_cursor(mods, b'B'))
        } else if base.eq_ignore_ascii_case("Right") {
            Some(encode_mod_cursor(mods, b'C'))
        } else if base.eq_ignore_ascii_case("Left") {
            Some(encode_mod_cursor(mods, b'D'))
        } else if base.eq_ignore_ascii_case("Home") {
            Some(encode_mod_cursor(mods, b'H'))
        } else if base.eq_ignore_ascii_case("End") {
            Some(encode_mod_cursor(mods, b'F'))
        } else if base.eq_ignore_ascii_case("PageUp") || base.eq_ignore_ascii_case("PgUp") {
            Some(encode_mod_tilde(mods, 5))
        } else if base.eq_ignore_ascii_case("PageDown") || base.eq_ignore_ascii_case("PgDn") {
            Some(encode_mod_tilde(mods, 6))
        } else if base.eq_ignore_ascii_case("IC") || base.eq_ignore_ascii_case("Insert") {
            Some(encode_mod_tilde(mods, 2))
        } else if base.eq_ignore_ascii_case("DC") || base.eq_ignore_ascii_case("Delete") {
            Some(encode_mod_tilde(mods, 3))
        } else if let Some(n) = base
            .strip_prefix('F')
            .or_else(|| base.strip_prefix('f'))
            .and_then(|s| s.parse::<u8>().ok())
        {
            let bytes = fkey(n, mods);
            if bytes.is_empty() { None } else { Some(bytes) }
        } else {
            None
        };
    if let Some(bytes) = named {
        return Some(bytes);
    }

    // Single-character base with modifiers.
    let mut chars = base.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let b = ch as u8;
    if !ch.is_ascii() {
        return None;
    }

    // Plain C-x → C0 control (keeps Ctrl-D / Ctrl-C working as raw bytes).
    // Punctuation with no C0 form (Ctrl-., Ctrl-;, Ctrl-/, …) is Kitty
    // `CSI u` — a literal `C-.` string is what the pane used to receive.
    if mods.ctrl && !mods.meta && !mods.shift {
        if let Some(c) = encode_ctrl_ascii(b) {
            return Some(vec![c]);
        }
        return Some(crate::keys::kitty::encode_csi_u(u32::from(b), mods.param()));
    }
    // M-x → ESC + x; C-M-x → ESC + C0.
    if mods.meta && !mods.shift {
        return if mods.ctrl {
            encode_ctrl_ascii(b).map(|c| vec![0x1b, c])
        } else {
            Some(vec![0x1b, b])
        };
    }
    // Anything involving Shift (C-S-J, S-a, …) needs modifyOtherKeys —
    // a raw byte can't carry Shift. Match iTerm2: use the given case.
    if mods.any() {
        return Some(encode_modify_other(mods, u32::from(b)));
    }
    Some(vec![b])
}

/// Parse tmux-style key names into byte sequences (CLI + control-mode
/// `send-keys`). Unknown names pass through as literal UTF-8 bytes.
///
/// Handles `C-`/`M-`/`S-` prefixes (including `C-BSpace`, `S-Tab`,
/// `C-S-J`), named keys, and bare `0xNN` Unicode codepoints.
pub fn parse_tmux_keys(parts: &[String]) -> Vec<u8> {
    let mut result = Vec::new();
    for part in parts {
        match encode_tmux_key(part) {
            Some(bytes) => result.extend_from_slice(&bytes),
            None => result.extend_from_slice(part.as_bytes()),
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_help_is_specific_and_aliases_share_it() {
        let global = format_global_help();
        let attach = format_command_help("attach").unwrap();
        let via_alias = format_command_help("attach-session").unwrap();
        assert!(global.contains("PREFIX KEY"));
        assert!(global.contains("attach"));
        assert!(!attach.contains("PREFIX KEY"));
        assert!(attach.contains("lrmux attach —"));
        assert!(attach.contains("<host:port>"));
        assert!(via_alias.contains("alias of `attach`"));
        assert!(via_alias.contains("lrmux attach —"));
        assert_ne!(attach, global);
        let start = format_command_help("start-server").unwrap();
        assert!(start.contains("alias of `new-server --headless`"));
        assert!(start.contains("--headless"));
        assert!(format_command_help("no-such-command").is_err());
    }

    #[test]
    fn ip_port_is_tcp_and_name_colon_stays_local() {
        let tcp = classify_attach(None, None, Some("10.17.17.16:17281"), None, |_| false);
        assert_eq!(
            tcp,
            AttachTarget::Tcp {
                addr: "10.17.17.16:17281".into(),
                session: None,
            }
        );
        let with_session =
            classify_attach(Some("10.17.17.16:17281"), Some("work"), None, None, |_| {
                false
            });
        assert_eq!(
            with_session,
            AttachTarget::Tcp {
                addr: "10.17.17.16:17281".into(),
                session: Some("work".into()),
            }
        );
        let positional_session =
            classify_attach(None, None, Some("10.17.17.16:17281"), Some("work"), |_| {
                false
            });
        assert_eq!(
            positional_session,
            AttachTarget::Tcp {
                addr: "10.17.17.16:17281".into(),
                session: Some("work".into()),
            }
        );
        let local = classify_attach(None, None, Some("nombre:sesion"), None, |_| false);
        assert_eq!(
            local,
            AttachTarget::Local {
                server: Some("nombre".into()),
                session: Some("sesion".into()),
            }
        );
        let existing = classify_attach(None, None, Some("nombre:17281"), None, |n| n == "nombre");
        assert_eq!(
            existing,
            AttachTarget::Local {
                server: Some("nombre".into()),
                session: Some("17281".into()),
            }
        );
        assert!(is_tcp_connect_target("[::1]:17281", |_| false));
        assert!(is_tcp_connect_target("host.example:17281", |_| false));
        assert!(!is_tcp_connect_target("host.example:17281", |n| {
            n == "host.example"
        }));
        assert!(!is_tcp_connect_target("nombre:sesion", |_| false));
    }

    #[test]
    fn headless_flag_does_not_swallow_the_next_argument() {
        let new_server = parse_flags(&[
            "--headless".into(),
            "--tcp".into(),
            "0.0.0.0:17281".into(),
            "-s".into(),
            "tcptest".into(),
        ]);
        assert!(new_server.has("headless"));
        assert_eq!(new_server.get("tcp"), Some("0.0.0.0:17281"));
        assert_eq!(new_server.get("s"), Some("tcptest"));

        let new_session = parse_flags(&["--headless".into(), "-s".into(), "work".into()]);
        assert!(session_detached(&new_session));
        assert_eq!(new_session.get("s"), Some("work"));

        let detached = parse_flags(&["-d".into(), "-s".into(), "work".into()]);
        assert!(session_detached(&detached));
        assert!(!detached.has("headless"));
    }

    #[test]
    fn control_mode_aliases_stay_canonical() {
        assert_eq!(canonical_name("attach"), "attach");
        assert_eq!(canonical_name("attach-session"), "attach");
        assert_eq!(canonical_name("start-server"), "new-server");
        assert_eq!(canonical_name("send"), "send-keys");
        assert_eq!(canonical_name("show"), "show-option");
        assert_eq!(canonical_name("new"), "new-session");
    }

    #[test]
    fn parse_tmux_keys_ctrl_and_named() {
        let p = |s: &str| vec![s.to_string()];
        assert_eq!(parse_tmux_keys(&p("C-d")), vec![0x04]);
        assert_eq!(parse_tmux_keys(&p("C-D")), vec![0x04]);
        assert_eq!(parse_tmux_keys(&p("C-@")), vec![0x00]);
        assert_eq!(parse_tmux_keys(&p("C-Space")), vec![0x00]);
        assert_eq!(parse_tmux_keys(&p("C-space")), vec![0x00]);
        assert_eq!(parse_tmux_keys(&p("Enter")), vec![b'\r']);
        assert_eq!(parse_tmux_keys(&p("M-a")), vec![0x1b, b'a']);
        assert_eq!(parse_tmux_keys(&p("0xf1")), "ñ".as_bytes());
        // Shift-Tab (iTerm2) and BTab (tmux) → classic back-tab.
        assert_eq!(parse_tmux_keys(&p("S-Tab")), b"\x1b[Z".to_vec());
        assert_eq!(parse_tmux_keys(&p("BTab")), b"\x1b[Z".to_vec());
        // Ctrl-Backspace → modifyOtherKeys (what Claude expects via -CC).
        assert_eq!(parse_tmux_keys(&p("C-BSpace")), b"\x1b[27;5;127~".to_vec());
        assert_eq!(parse_tmux_keys(&p("S-BSpace")), b"\x1b[27;2;127~".to_vec());
        assert_eq!(parse_tmux_keys(&p("S-Enter")), b"\x1b[27;2;13~".to_vec());
        assert_eq!(parse_tmux_keys(&p("C-Escape")), b"\x1b[27;5;27~".to_vec());
        assert_eq!(parse_tmux_keys(&p("S-Left")), b"\x1b[1;2D".to_vec());
        assert_eq!(parse_tmux_keys(&p("C-Right")), b"\x1b[1;5C".to_vec());
        assert_eq!(parse_tmux_keys(&p("C-S-J")), b"\x1b[27;6;74~".to_vec());
        // No legacy byte — Kitty CSI u, which cursor-agent actually binds.
        assert_eq!(parse_tmux_keys(&p("C-.")), b"\x1b[46;5u".to_vec());
        assert_eq!(parse_tmux_keys(&p("C-,")), b"\x1b[44;5u".to_vec());
        assert_eq!(parse_tmux_keys(&p("C-/")), b"\x1b[47;5u".to_vec());
        assert_eq!(parse_tmux_keys(&p("C-;")), b"\x1b[59;5u".to_vec());
        // Ctrl-] still has a C0 byte; the server promotes it to CSI u only
        // once the pane has enabled disambiguate.
        assert_eq!(parse_tmux_keys(&p("C-]")), vec![0x1d]);
        // Still-unknown names stay literal.
        assert_eq!(parse_tmux_keys(&p("C-NotAKey")), b"C-NotAKey".to_vec());
    }

    #[test]
    fn target_parse_three_part_and_bare_window() {
        let t = Target::parse("rabbitmq:rabbitmq:1");
        assert_eq!(t.server.as_deref(), Some("rabbitmq"));
        assert_eq!(t.session.as_deref(), Some("rabbitmq"));
        assert_eq!(t.window.as_deref(), Some("1"));

        let t = Target::parse("1");
        assert_eq!(t.server, None);
        assert_eq!(t.session, None);
        assert_eq!(t.window.as_deref(), Some("1"));

        let t = Target::parse("@63");
        assert_eq!(t.session, None);
        assert_eq!(t.window.as_deref(), Some("@63"));

        let t = Target::parse("%62");
        assert_eq!(t.session, None);
        assert_eq!(t.window.as_deref(), Some("%62"));

        let t = Target::parse("+1");
        assert_eq!(t.session, None);
        assert_eq!(t.window.as_deref(), Some("+1"));

        let t = Target::parse("-1");
        assert_eq!(t.session, None);
        assert_eq!(t.window.as_deref(), Some("-1"));

        let t = Target::parse("sess:+2");
        assert_eq!(t.session.as_deref(), Some("sess"));
        assert_eq!(t.window.as_deref(), Some("+2"));

        assert_eq!(relative_pane_offset("+1"), Some(1));
        assert_eq!(relative_pane_offset("-3"), Some(-3));
        assert_eq!(relative_pane_offset("+0"), Some(0));
        assert_eq!(relative_pane_offset("+"), None);
        assert_eq!(relative_pane_offset("1"), None);

        let parsed = parse_flags(&["-t".into(), "-1".into(), "-p".into()]);
        assert_eq!(parsed.get("t"), Some("-1"));
        assert!(parsed.has("p"));
        let parsed = parse_flags(&["--target".into(), "-2".into()]);
        assert_eq!(parsed.get("target"), Some("-2"));

        let t = Target::parse("sess:@4");
        assert_eq!(t.session.as_deref(), Some("sess"));
        assert_eq!(t.window.as_deref(), Some("@4"));

        let t = Target::parse("sess:%8");
        assert_eq!(t.session.as_deref(), Some("sess"));
        assert_eq!(t.window.as_deref(), Some("%8"));

        let t = Target::parse("sess:2");
        assert_eq!(t.server, None);
        assert_eq!(t.session.as_deref(), Some("sess"));
        assert_eq!(t.window.as_deref(), Some("2"));

        // Without a live-server probe, two non-index parts stay session:window
        // (window may be a name — CLI parse_with reclassifies when needed).
        let t = Target::parse("srv:sess");
        assert_eq!(t.server, None);
        assert_eq!(t.session.as_deref(), Some("srv"));
        assert_eq!(t.window.as_deref(), Some("sess"));
    }

    #[test]
    fn target_parse_with_live_server() {
        let exists = |n: &str| n == "rabbitmq";
        let t = Target::parse_with("rabbitmq:work", exists);
        assert_eq!(t.server.as_deref(), Some("rabbitmq"));
        assert_eq!(t.session.as_deref(), Some("work"));
        assert_eq!(t.window, None);

        // Digit second part stays session:window even if first is a server.
        let t = Target::parse_with("rabbitmq:1", exists);
        assert_eq!(t.server, None);
        assert_eq!(t.session.as_deref(), Some("rabbitmq"));
        assert_eq!(t.window.as_deref(), Some("1"));

        let t = Target::parse_with("rabbitmq:%8", exists);
        assert_eq!(t.server, None);
        assert_eq!(t.session.as_deref(), Some("rabbitmq"));
        assert_eq!(t.window.as_deref(), Some("%8"));

        let t = Target::parse_with("rabbitmq", exists);
        assert_eq!(t.server.as_deref(), Some("rabbitmq"));
        assert_eq!(t.session, None);
    }

    #[test]
    fn resolve_cli_server_nested_unique_and_ambiguous() {
        let locals = vec!["lrmux".into(), "rabbitmq".into()];
        assert_eq!(
            resolve_cli_server(Some("x"), None, None, None, &locals).unwrap(),
            "x"
        );
        assert_eq!(
            resolve_cli_server(None, Some("from-t"), None, None, &locals).unwrap(),
            "from-t"
        );
        assert_eq!(
            resolve_cli_server(None, None, Some("nested"), None, &locals).unwrap(),
            "nested"
        );
        assert_eq!(
            resolve_cli_server(None, None, None, Some("cli"), &locals).unwrap(),
            "cli"
        );
        let err = resolve_cli_server(None, None, None, None, &locals).unwrap_err();
        assert!(err.contains("ambiguous"), "{err}");
        assert!(err.contains("rabbitmq"), "{err}");

        let one = vec!["only".into()];
        assert_eq!(
            resolve_cli_server(None, None, None, None, &one).unwrap(),
            "only"
        );
        let err = resolve_cli_server(None, None, None, None, &[]).unwrap_err();
        assert!(err.contains("no lrmux servers"), "{err}");
    }

    #[test]
    fn send_event_click_expands_to_press_release() {
        use crate::proto::EV_MOUSE;
        let parsed = parse_flags(&["click".into(), "10".into(), "5".into()]);
        let events = build_input_events(&parsed).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, EV_MOUSE);
        assert_eq!(events[0].cb, 0); // left button
        assert_eq!((events[0].x, events[0].y), (10, 5));
        assert!(!events[0].release);
        assert!(events[1].release);
        assert_eq!(events[1].cb, 0);
    }

    #[test]
    fn send_event_buttons_mods_and_wheel() {
        use crate::proto::EV_MOUSE;

        let parsed = parse_flags(&[
            "--button".into(),
            "right".into(),
            "mousedown".into(),
            "3".into(),
            "2".into(),
        ]);
        let events = build_input_events(&parsed).unwrap();
        assert_eq!(events[0].cb, 2);
        assert_eq!(events[0].kind, EV_MOUSE);
        assert!(!events[0].release);

        // Modifiers fold into cb: shift=4, alt=8, ctrl=16.
        let parsed = parse_flags(&[
            "--shift".into(),
            "--ctrl".into(),
            "wheel-down".into(),
            "1".into(),
            "1".into(),
        ]);
        let events = build_input_events(&parsed).unwrap();
        assert_eq!(events[0].cb, 65 | 4 | 16);

        // Button aliases.
        for (b, want) in [("l", 0), ("middle", 1), ("r", 2), ("2", 2)] {
            let parsed = parse_flags(&["-b".into(), b.into(), "mouseup".into()]);
            let events = build_input_events(&parsed).unwrap();
            assert_eq!(events[0].cb, want, "button {b}");
            assert!(events[0].release);
        }
    }

    #[test]
    fn send_event_motion_focus_and_defaults() {
        use crate::proto::{EV_FOCUS_IN, EV_FOCUS_OUT, EV_MOUSE};

        // Omitted coords encode 0 — the server maps them to the cursor cell.
        let parsed = parse_flags(&["hover".into()]);
        let events = build_input_events(&parsed).unwrap();
        assert_eq!(events[0].kind, EV_MOUSE);
        assert_eq!(events[0].cb, 0x20 | 0x03); // motion bit, no-button
        assert_eq!((events[0].x, events[0].y), (0, 0));

        let parsed = parse_flags(&["drag".into(), "4".into(), "4".into()]);
        let events = build_input_events(&parsed).unwrap();
        assert_eq!(events[0].cb, 0x20); // motion bit + left button

        for (name, want) in [("focus-in", EV_FOCUS_IN), ("blur", EV_FOCUS_OUT)] {
            let parsed = parse_flags(&[name.into()]);
            let events = build_input_events(&parsed).unwrap();
            assert_eq!(events[0].kind, want);
            assert_eq!((events[0].cb, events[0].x, events[0].y), (0, 0, 0));
        }
    }

    #[test]
    fn send_event_count_and_errors() {
        let parsed = parse_flags(&["--count".into(), "3".into(), "click".into()]);
        assert_eq!(build_input_events(&parsed).unwrap().len(), 6);

        assert!(build_input_events(&parse_flags(&[])).is_err());
        assert!(build_input_events(&parse_flags(&["bogus".into()])).is_err());
        assert!(
            build_input_events(&parse_flags(&[
                "--button".into(),
                "pinky".into(),
                "click".into()
            ]))
            .is_err()
        );
        assert!(build_input_events(&parse_flags(&["click".into(), "notanum".into()])).is_err());
    }

    #[test]
    fn capture_scrollback_flag_parsing() {
        use crate::server::CaptureHistory;

        let args = |a: &[&str]| a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

        let vis = parse_capture_opts(&args(&["-p"]), &parse_flags(&args(&["-p"])));
        assert_eq!(vis.history, CaptureHistory::Visible);
        assert!(!vis.include_headers);

        let full = parse_capture_opts(
            &args(&["--scrollback"]),
            &parse_flags(&args(&["--scrollback"])),
        );
        assert_eq!(full.history, CaptureHistory::full());

        let last = parse_capture_opts(&args(&["-S", "-200"]), &parse_flags(&args(&["-S", "-200"])));
        assert_eq!(
            last.history,
            CaptureHistory::Range {
                start: -200,
                end: i32::MAX
            }
        );

        let range = parse_capture_opts(
            &args(&["-S", "10", "-E", "-1"]),
            &parse_flags(&args(&["-S", "10", "-E", "-1"])),
        );
        assert_eq!(range.history, CaptureHistory::Range { start: 10, end: -1 });

        let hdr = parse_capture_opts(&args(&["-H"]), &parse_flags(&args(&["-H"])));
        assert!(hdr.include_headers);
        assert_eq!(hdr.history, CaptureHistory::Visible);

        let glued = parse_capture_opts(&args(&["-S-50"]), &parse_flags(&args(&["-S-50"])));
        assert_eq!(
            glued.history,
            CaptureHistory::Range {
                start: -50,
                end: i32::MAX
            }
        );

        assert!(capture_includes_scrollback(
            &args(&["-S", "0"]),
            &parse_flags(&args(&["-S", "0"]))
        ));
        assert!(!capture_includes_scrollback(
            &args(&[]),
            &parse_flags(&args(&[]))
        ));
    }
}
