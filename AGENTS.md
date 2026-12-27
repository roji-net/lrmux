# lrmux

A modern, fast, minimal-dependency terminal multiplexer written in Rust.

## Build commands

```sh
cargo build              # debug build
cargo build --release    # release build (LTO enabled)
cargo fmt                # format code
cargo fmt --check        # check formatting without modifying
cargo clippy             # lint
cargo clippy --all-targets -- -D warnings  # lint, treat warnings as errors
cargo test               # run tests
```

## Project structure

See `docs/DESIGN.md` for the full design document.

Module layout (per §5.7 of the design doc):
- `src/main.rs` — entry, arg parsing, client/server fork decision
- `src/server/` — server process: event loop, state, session/window/pane mgmt
- `src/client/` — client process: raw mode, input relay, output render
- `src/pty/` — PTY spawn/resize/read/write over nix
- `src/term/` — termios raw mode, escape-sequence writer, truecolor SGR
- `src/vt/` — VT parser (vte wrapper) → grid updates
- `src/grid/` — screen grid + scrollback ring buffer, cell/attr types
- `src/proto/` — client↔server message protocol (encode/decode)
- `src/ipc/` — Unix socket transport (abstracted for future TCP)
- `src/config/` — TOML config loading + keybinding map
- `src/keys/` — key input parsing, prefix detection, command dispatch
- `src/statusbar/` — status line rendering
- `src/layout/` — pane split/resize layout algorithms
- `src/graphics/` — Kitty graphics parse/store/placeholders

## Conventions

- Minimal dependencies: `nix` + `libc` for the system layer, `vte` for VT parsing, `toml` + `serde` for config. No async runtime (manual poll/kqueue/epoll event loop).
- Passthrough invariant: lrmux intercepts only the prefix key (default Ctrl-A) and optionally F-key shortcuts. Everything else — keyboard and mouse — passes through to the child process untouched.
- Rust edition 2024.
- Target platforms: macOS + Linux (v1).

## Known issues (Phase 2)

- **Cursor jump on Enter (cosmetic)**: When pressing Enter in zsh, the cursor briefly appears to jump to the end of the line before settling at the new prompt position. This is because the diff renderer writes changed cells sequentially (cursor follows along) and then repositions. The cursor-hide/show around render helps but doesn't fully eliminate the effect. Potential fixes to explore later: (a) batch all cursor movements and only emit one final positioning, (b) track the grid cursor more aggressively so the renderer knows the final position before writing, (c) skip repositioning when the cursor is already at the right spot after sequential writes.
- **CSI private mode handling**: The VT parser checks `intermediates.contains(b'?')` but in `vte` the private marker may be in the parameter structure, not intermediates. Needs validation.
- **No SIGWINCH handling**: Terminal resize is not propagated to the PTY or grid at runtime.
- **iSH / emulated Linux**: UDP discovery does not work; put a reachable seed in `network.scan` (TCP ListSessions + ListPeers pivot). For the seed to expand the mesh it needs `[peers] directory = true` (and other nodes Register to it, or LAN announce into its cache). iSH's i386 table lacks `clock_nanosleep` (#267) — sleeps use `compat::sleep` (`poll` nfds=0). Pane exit: PTY hangup is handled on POLLHUP as well as POLLIN.

## Phase 3 status

- **Server/client split implemented**: The binary forks a server process (child) on first use, then connects as a client over a Unix socket at `/tmp/lrmux-<UID>/<server>` (auto-name = CWD basename, e.g. `lrmux`; no magic `default`).
- **Protocol**: Length-prefixed binary messages (4-byte LE u32 length + 1-byte type + payload). Client→Server: Identify, PaneInput, Resize, Detach. Server→Client: IdentifyAck, GridSnapshot, GridUpdate, PaneExit, Error.
- **Protocol versioning**: Docker-style negotiation. `Identify`/`IdentifyControl` carry a trailing `proto_min`/`proto_max` range (auto-appended by `encode_client`); `IdentifyAck` carries the negotiated version (`min(client_max, server_max)` when it satisfies both minimums, else an Error frame). Peers without the trailer are v1 (`proto::PROTO_LEGACY`). `proto::PROTO_MIN`/`PROTO_MAX` bound this build's range; `LRMUX_PROTO_MIN`/`LRMUX_PROTO_MAX` env vars clamp it for testing. `ClientConn::proto` holds the negotiated version for feature gating. Invariant: handshake messages may only grow by appending optional trailing fields — changing their existing layout would break negotiation itself.
- **Architecture**: Server owns PTY + grid + VT parser. After each PTY read, sends dirty rows + cursor to client. Client maintains its own grid copy, applies updates, and renders locally using the diff-based renderer.
- **Single session/window/pane**: Phase 3 proves the architecture with one session, one window, one pane. Multi-pane/multi-window is deferred.
- **Server lifecycle**: Server exits when the client disconnects or the child process exits. Socket file is cleaned up on exit.
- **Graphics capture**: `lrmux capture-pane -t <target> --format graphics` (aliases `gfx`/`kitty`) dumps placeholder ids on the grid vs ImageStore (IN_STORE / MISSING_FROM_STORE, size, place c×r, child→outer map). In `-CC`, the same `--format graphics` also logs lines prefixed `gfx-capture:` to the server log.
- **Keepalive (proto ≥ 2)**: Idle connections get an application Ping every `network.keepalive_secs` (default 60; `0` disables). After a Ping, the peer has `network.keepalive_timeout_secs` (default **900** / 15 min) to send any traffic before the server drops them or the client enters reconnect — long enough for VPN/DNS flaps and dynamic-IP churn.
- **Reconnect overlay (proto ≥ 2)**: On unexpected transport loss / keepalive timeout the attached client dims the last frame and retries with exponential backoff (q/Esc/Ctrl-C quit). Brief connect→kick streaks (e.g. graphics outbuf flood) escalate backoff and give up after ~12 instant disconnects instead of spinning. A graceful `PaneExit` (last session closed / KillServer) exits cleanly without entering reconnect. Overlay shows up to 5 timestamped recent errors at a fixed height. Huge graphics use pull/credit (proto ≥ 5) instead of flooding the outbuf; a hard outbuf cap still drops rather than disconnecting if a frame cannot queue.
- **No SIGWINCH yet**: Resize messages are handled in the protocol but not triggered by signal handling.

## Phase 4 status

- **Multiple sessions**: Server holds `Vec<Session>`, each session owns windows. Clients track their own `session_idx` + `active_window`.
- **Session commands**: `Ctrl-A C` (new session, uppercase), `Ctrl-A N` (next session), `Ctrl-A P` (previous session). Session names derived from CWD basename (e.g. `lrmux`), with `-2`, `-3` suffixes on collision.
- **Multiple windows**: `Ctrl-A c` (new window), `Ctrl-A n`/`Space` (next), `Ctrl-A p` (prev), `Ctrl-A 0-9` (select), `Ctrl-A x` (kill), `Ctrl-A k` (kill with y/n confirmation).
- **Automatic window rename**: window names track the pane's foreground command (the fg process-group leader's comm, checked on a ~1s server sweep — `sleep`, `vim`, `zsh`, `devin`, …). An explicit name (`new-window -n` or control `rename-window`) locks the window against auto-rename. Renames broadcast `%window-renamed` to control clients and refresh status bars + the iTerm title.
- **Kill session**: `Ctrl-A K` (kill current session with typed-name confirmation, shows window count).
- **Child exit behavior**: Exit codes 0, 130 (128+SIGINT, common when exiting shells with Ctrl-D after Ctrl-C), and -2 (direct SIGINT signal) auto-close the pane/window. Other non-zero exits keep the pane open with a red `[process exited, code N]` message so the user can read the output before closing with `Prefix x`. Signal exits show `[process exited, signal N]`.
- **Copy/scrollback mode**: `Ctrl-A [` enters vi-style copy mode. Navigate scrollback with `h`/`j`/`k`/`l`, `g`/`G` (top/bottom), `Ctrl-u`/`Ctrl-d` (half-page), `Ctrl-b`/`Ctrl-f` (full page), `0`/`^`/`$` (line start/end), arrow keys, Home/End, Page Up/Down. `Space` begins selection, `Enter` copies to internal paste buffer + system clipboard (auto-detects `pbcopy`/`xclip`/`wl-copy`). `q`/`Esc` quits. `Ctrl-A ]` pastes from internal buffer. Scrollback is synchronized from server to client via `ScrollbackUpdate` protocol messages. Cursor is visible in copy mode (shown with `\x1b[?25h`, hidden on exit).
- **Mouse reporting policy**: configurable via `behavior.mouse` in the TOML config (`always_on` | `auto_enable` | `only_required` | `off`; default `only_required`). `only_required` enables the outer terminal's reporting only while something uses it — the child's tracking mask, alternate scroll (1007), or an active copy mode; otherwise the wheel and selection stay native. `always_on` keeps reporting on permanently (lrmux re-implements wheel→copy-mode scroll and drag→copy-mode select for panes that don't track the mouse). `auto_enable` latches on once any pane first requests tracking. `off` never enables reporting. `Ctrl-A m` cycles a runtime override (auto → forced ON → forced OFF) that beats the configured mode; a click on the `[M]`/`[m]` indicator at the status bar's right edge forces reporting off (`Ctrl-A m` re-enables — with reporting off, clicks can't reach lrmux). Windows whose pane requested mouse tracking show a cyan `[M]` marker in the status bar (fed by the `mouse` field of `StatusBarUpdate`). Inside copy mode the wheel scrolls and exits at the bottom.
- **Native terminal scrollback**: lrmux does NOT use the alternate screen (`\x1b[?1049h`). Instead, it renders on the main screen with a scroll region (`\x1b[1;<content>r`) that excludes the status bar and a one-row IME/compose margin (macOS dead keys). Pane PTY / XTWINOPS sizes use only those content rows. When the grid scrolls, `\x1b[<N>S` is sent to scroll the terminal, pushing content into the terminal's native scrollback buffer. This allows the user to scroll up with the terminal's scrollbar or mouse wheel and see output from inside lrmux. This matches tmux's `smcup@:rmcup@` behavior. The internal scrollback is still maintained for copy mode.
- **Per-client views**: Each client has its own active session and active window. Grid updates are routed only to clients viewing the relevant window.
- **Status bar**: Blue background, identity as `server:session` (cyan session name), window list with active window highlighted in bold yellow. `*` marks the active window. Positioned at the bottom of the terminal. Inactive windows with unseen output get a red `●` prefix (server tracks per-window activity, cleared when viewed).
- **Terminal title**: The attached client sets the outer terminal's tab/window title via OSC 0 to `lrmux - <server>:<session>:<window>`, prefixed with `● ` when any window has unseen output. Updated on each `StatusBarUpdate`.
- **OSC palette probing**: On attach the client probes the outer terminal's fg/bg (OSC 10/11) and reports them via `TermPalette`; the server caches them and answers pane OSC queries locally (ordered reply batching preserves query order — terminals/apps like colorsaurus read replies positionally). Probing is bounded: 300ms per channel (stdio, then `/dev/tty`), both queries in one write, and a channel that times out is marked dead and never retried — silent terminals cost ~600ms once at attach instead of freezing on every query.
- **Viewport model**: Canonical grid size set by the first client. SIGWINCH does NOT resize panes — the client renders a viewport (crop if smaller, filler if larger). `Ctrl-A F` sends an explicit canonical resize to the server. Filler region uses dim background with thin border lines.
- **Server lifecycle**: Server persists until all sessions are closed. Last window in a session removes the session. Last session shuts down the server.
- **Concurrent clients**: Multiple clients can connect to the same server simultaneously.
- **CLI commands**: `lrmux` (default: selector or auto-join), `lrmux <command> --help` for that command. `lrmux new-session [--headless]`, `lrmux new-server [-s name] [--tcp addr] [--headless]` (attaches unless `--headless`), `lrmux attach [host:port]`, `lrmux send-keys -t <target> <keys>`, `lrmux send-event -t <target> <event> [<x> <y>]` (synthetic mouse/focus: click, hover, drag, wheel-up|down|left|right, focus-in|out), `lrmux capture-pane`, `lrmux list-windows` / `lsw`, `lrmux ls`, `lrmux list-servers`, `lrmux kill-server`, `lrmux -v`. `attach-session` is an alias of `attach`. `start-server` is an alias of `new-server --headless`. A `host:port` target connects over TCP instead of a local Unix socket.
- **CLI targeting**: `lrmux lsw` prints stable `$session`, `@window`, and `%pane` ids plus visible names, including split panes. `capture-pane`, `send-keys`, and `send-event` accept `@N` and `%N`; `session:N` is a position and renumbers when a tab closes. From inside a pane, `-t +1` / `-t -1` step to the next / previous pane in `lsw` order (`$TMUX_PANE`). Ends error. Proto 7; restart the server.
- **Cooked-tty reply deferral**: replies to child terminal queries (DA/CPR/DSR, OSC color) are held while the pane tty is still cooked (ICANON|ECHO) — writing then echoes "^[…" and canonical-buffers past the app's read window. They flush once the child goes raw or a deadline expires (`Pane::write_reply` / `flush_deferred_replies`; the event loop clamps poll to 10ms while any are pending).
- **Server discovery**: Scans `/tmp/lrmux-<UID>/` for socket files and probes each to find running servers.
- **Session queries**: `ListSessions` protocol message (lightweight: connect, query, disconnect). Server responds with `SessionList`.
- **Selector**: Interactive TUI with fuzzy filter, j/k navigation, Enter to join, n for new session, N for new server. `SelectSession` protocol message switches to the chosen session after handshake.
- **Kitty graphics (proto ≥ 3 cells; pull ≥ 5)**: Server parses Kitty APC `_G` (and DCS `tmux;` unwrap), stores image blobs per pane, writes Unicode placeholders (`U+10EEEE` + diacritics, id in fg RGB). TUI viewers use **pull/credit** (`GraphicsReady` / `GraphicsWant` / `GraphicsTransmit`, proto ≥ 5) — no FS/`t=f`, no push-flood (local client→TTY may use POSIX shm `t=s`; child `a=q` for `t=s` still fails under the mux): credit is 1 in flight (Want after TTY emit is too early to free a second huge frame while the kernel socket still drains), huge Transmit paces on idle outbuf only; client sockets boost SO_SNDBUF/RCVBUF (~8MiB — macOS AF_UNIX defaults to 8KiB which capped TB at ~2fps); huge raw RGB/RGBA is zlib-compressed on the mux wire (UI frames ~15MiB→~0.1MiB); the client inflates then emits to the outer TTY: local Unix attach uses POSIX shm Kitty t=s (RAM, no SSD); remote TCP stays inline t=d; never t=f/FS (SSD wear). o=z on t=f painted a stretched corner on Ghostty so outer emit is always raw pixels; snapshot/resync never push-floods Transmit (Ready only) and suppress catch-up skips GridSnapshot while a frame drains (avoids scrollback↔2J thrash), server coalesces to latest blob, Ready signals a newer frame when credit is exhausted, client Wants after each TTY emit (and on Ready). Graphics work is deferred until after client input in the same poll tick so Prefix is not stuck behind a large encode. Clients coalesce/rate-limit emits (~5 ms / ~200 fps ceiling), skip identical fingerprints, re-emit via shm `t=s` locally or inline `t=d` remotely (never `t=f`/FS), and only for ids visible on the current grid. Chunked `m=1`…`m=0` frames keep a per-pane assembler across PTY reads. Cursor placements (`a=T` without `U=1`) are normalized to virtual (cell size from pixel geo when `c`/`r` omitted; missing `i=` gets an allocated id). Child `i=` is remapped to a fresh outer id per new blob (icat/TB both reuse `i=1`) so placeholders never resolve to stale pixels; the previous outer is not auto-Deleted (Delete was racing dropped Transmits into permanent black). Control-mode `%output` strips raw APC (title thrash). For iTerm `-CC`, paints PNG/JPEG via OSC 1337 (`kitten icat`; Kitty `t=f` never paints in iTerm's control emulator). Live/reinject OSC 1337 uses absolute CUP onto placeholder cells with `doNotMoveCursor=1` (relative CUU stacked images). TB raw RGB/RGBA on `-CC` is re-encoded to JPEG or PNG for OSC 1337 (`behavior.cc_raw_images = jpeg|png|off`, default `jpeg`, downscaled to ≤~1.5 MiB); full-fidelity TB still prefers a normal attach. gfx-timing logs `input_to_gfx=Nms` (keystroke→frame) to separate TB reaction from mux hops. Reinject runs after each `capture-pane` only (identify-time OSC is wiped by iTerm's capture rebuild); multi-PNG replay bypasses the 2 MiB `%output` fast-forward suppress and flushes between images so logs match what was actually queued. `t=d`/`t=f`/`t=t`/`t=s` are loaded into direct blobs; `a=q` for `t=s` always fails under the mux (slot reuse races) so TB falls back to file/inline. Feature queries (`e=T,U=1`) advertise unicode placeholders. Reattach/Refresh retransmits referenced images. For `terminal-browser`, enable `tmux_compat` (or `--tmux-compat`) so TB prefers the mux placeholder/passthrough path; the shim accepts `set`/`show` `allow-passthrough` as success. Bootstrap commands re-prepend the shim on PATH after shell rc (otherwise Homebrew's real `tmux` hits the lrmux `$TMUX` socket and prints tmux's `server exited unexpectedly`). Outer terminal must speak Kitty graphics (Ghostty/Kitty/iTerm2). Sixel/OSC 1337 are out of scope.
- **XTWINOPS + SGR-Pixels (proto ≥ 4)**: On attach the client probes outer pixel size (`TIOCGWINSZ`, else CSI 14t/16t) and sends `TermPixelGeometry`. The server answers pane `14t`/`16t`/`18t` from that cache and fills every pane PTY's `ws_xpixel`/`ws_ypixel` (kitten icat aborts when those are 0). `new-server` forks with `LRMUX_INIT_PIXELS` from the parent's ioctl (or keeps a pre-set `cell_w,cell_h` env when the ioctl is unavailable) so the first pane already has pixels; attach refreshes all PTYs. DECSET 1016 is enabled on the outer TTY when the child requests it.
- **Not yet implemented**: Pane splits, layout engine, window auto-renumber (already works via Vec), search in copy mode, TOML config loading, F-key shortcuts.

## Crash recovery and state persistence

- **State file**: `/tmp/lrmux-<UID>/logs/<server-name>.state` — saved every ~10s and on shutdown. Contains session names, window names, child PIDs, CWDs, and process status.
- **Crash detection**: On startup, if a state file exists, the previous server crashed. lrmux logs a warning and prints the previous state to stderr.
- **Clean shutdown**: On graceful shutdown (all sessions closed, KillServer), the state file is removed. On error/panic shutdown, the state file is kept for crash analysis.
- **Panic handling**: The event loop is wrapped in `catch_unwind`. If the event loop panics, the panic is logged, state is saved, and the server exits with an error message instead of crashing silently.
- **SIGHUP on shutdown**: All living child processes receive SIGHUP before the server exits, so they can clean up instead of being orphaned.
- **Logging**: File log at `/tmp/lrmux-<UID>/logs/<server-name>.log`, optional remote syslog via `LRMUX_SYSLOG=host:port`, in-memory ring log (500 entries) viewable with `Ctrl-A \`.
- **Log levels**: `LRMUX_LOG_LEVEL=debug|info|warn|error` (default: info).
- **Graphics timings**: `LRMUX_GFX_TIMING=1` appends per-frame spans + a 2s summary to `/tmp/lrmux-<UID>/logs/gfx-timing.log` (or set the env to a custom path). Never writes to the session TTY. Also mirrored to the server log. Summary includes drop% and inter-frame `gap_p95`/`gap_max`; stalls ≥1.5s, huge busy-drops, and high client `defer`/`tty` promote to info. For TB lag: restart server with `LRMUX_GFX_TIMING=1 LRMUX_LOG_LEVEL=info`, scroll the page ~15s, then `grep -E 'gfx (summary|server|client)'` the timing file — high `drop%` + multi-second `gap_max` with large MiB frames points at outbuf busy-gate; high client `tty_ms` points at the outer terminal.

<!-- BEGIN BEADS INTEGRATION v:1 profile:minimal hash:46cd31e7 -->
## Beads Issue Tracker

This project uses **bd (beads)** for issue tracking. Run `bd prime` to see full workflow context and commands.

### Quick Reference

```bash
bd ready              # Find available work
bd show <id>          # View issue details
bd update <id> --claim  # Claim work
bd close <id>         # Complete work
```

### Rules

- Use `bd` for ALL task tracking — do NOT use TodoWrite, TaskCreate, or markdown TODO lists
- Run `bd prime` for detailed command reference and session close protocol
- Use `bd remember` for persistent knowledge — do NOT use MEMORY.md files

**Architecture in one line:** issues live in a local Dolt DB; sync uses `refs/dolt/data` on your git remote; `.beads/issues.jsonl` is a passive export. See https://github.com/gastownhall/beads/blob/main/docs/core-concepts/sync-concepts.md for details and anti-patterns.

## Agent Context Profiles

The managed Beads block is task-tracking guidance, not permission to override repository, user, or orchestrator instructions.

- **Conservative (default)**: Use `bd` for task tracking. Do not run git commits, git pushes, or Dolt remote sync unless explicitly asked. At handoff, report changed files, validation, and suggested next commands.
- **Minimal**: Keep tool instruction files as pointers to `bd prime`; use the same conservative git policy unless active instructions say otherwise.
- **Team-maintainer**: Only when the repository explicitly opts in, agents may close beads, run quality gates, commit, and push as part of session close. A current "do not commit" or "do not push" instruction still wins.

## Session Completion

This protocol applies when ending a Beads implementation workflow. It is subordinate to explicit user, repository, and orchestrator instructions.

1. **File issues for remaining work** - Create beads for anything that needs follow-up
2. **Run quality gates** (if code changed) - Tests, linters, builds
3. **Update issue status** - Close finished work, update in-progress items
4. **Handle git/sync by active profile**:
   ```bash
   # Conservative/minimal/default: report status and proposed commands; wait for approval.
   git status

   # Team-maintainer opt-in only, unless current instructions forbid it:
   git pull --rebase
   bd dolt push
   git push
   git status
   ```
5. **Hand off** - Summarize changes, validation, issue status, and any blocked sync/commit/push step

**Critical rules:**
- Explicit user or orchestrator instructions override this Beads block.
- Do not commit or push without clear authority from the active profile or the current user request.
- If a required sync or push is blocked, stop and report the exact command and error.
<!-- END BEADS INTEGRATION -->

<!-- BEGIN BEADS CODEX SETUP: generated by bd setup codex -->
## Beads Issue Tracker

Use Beads (`bd`) for durable task tracking in repositories that include it. Use the `beads` skill at `.agents/skills/beads/SKILL.md` (project install) or `~/.agents/skills/beads/SKILL.md` (global install) for Beads workflow guidance, then use the `bd` CLI for issue operations.

### Quick Reference

```bash
bd ready                # Find available work
bd show <id>            # View issue details
bd update <id> --claim  # Claim work
bd close <id>           # Complete work
bd prime                # Refresh Beads context
```

### Rules

- Use `bd` for all task tracking; do not create markdown TODO lists.
- Run `bd prime` when Beads context is missing or stale. Codex 0.129.0+ can load Beads context automatically through native hooks; use `/hooks` to inspect or toggle them.
- Keep persistent project memory in Beads via `bd remember`; do not create ad hoc memory files.

**Architecture in one line:** issues live in a local Dolt DB; sync uses `refs/dolt/data` on your git remote; `.beads/issues.jsonl` is a passive export. See https://github.com/gastownhall/beads/blob/main/docs/core-concepts/sync-concepts.md for details and anti-patterns.
<!-- END BEADS CODEX SETUP -->
