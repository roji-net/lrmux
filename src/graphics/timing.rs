//! Graphics pipeline timing (`LRMUX_GFX_TIMING`).
//!
//! Distinguishes lrmux hops (ingest / encode / socket) from outer-TTY
//! write time so we can see whether scroll lag is us or the terminal.
//!
//! Enable with:
//! - `LRMUX_GFX_TIMING=1` → `/tmp/lrmux-<uid>/logs/gfx-timing.log`
//! - `LRMUX_GFX_TIMING=/path/to/file` → that file
//!
//! Never writes to the session TTY (stderr) — that mixed with pane output.

use std::collections::VecDeque;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const RING: usize = 64;
const SUMMARY_EVERY: Duration = Duration::from_secs(2);

static SINK: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();
static STATE: OnceLock<Mutex<TimingState>> = OnceLock::new();

/// Resolve the timing sink once. `None` = disabled.
fn sink() -> Option<&'static Mutex<std::fs::File>> {
    SINK.get_or_init(|| {
        let raw = match std::env::var("LRMUX_GFX_TIMING") {
            Ok(v) if !v.is_empty() => v,
            _ => return None,
        };
        let path = if matches!(raw.as_str(), "1" | "true" | "yes" | "on") {
            let uid = unsafe { libc::getuid() };
            let dir = PathBuf::from(format!("/tmp/lrmux-{uid}/logs"));
            let _ = std::fs::create_dir_all(&dir);
            dir.join("gfx-timing.log")
        } else {
            PathBuf::from(&raw)
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(mut f) => {
                // Announce only in the timing file / server log — never
                // the session TTY (that was mixing with pane output).
                let _ = writeln!(f, "# lrmux graphics timing → {}", path.display());
                let _ = f.flush();
                crate::log::info(&format!("graphics timing → {}", path.display()));
                Some(Mutex::new(f))
            }
            Err(e) => {
                crate::log::warn(&format!(
                    "LRMUX_GFX_TIMING could not open {}: {e}",
                    path.display()
                ));
                None
            }
        }
    })
    .as_ref()
}

fn enabled() -> bool {
    sink().is_some()
}

fn state() -> &'static Mutex<TimingState> {
    STATE.get_or_init(|| Mutex::new(TimingState::default()))
}

#[derive(Default)]
struct TimingState {
    server: SideStats,
    client: SideStats,
    last_summary: Option<Instant>,
}

#[derive(Default)]
struct SideStats {
    samples: VecDeque<SampleMs>,
    frames: u64,
    dropped: u64,
    bytes: u64,
}

#[derive(Clone, Copy, Default)]
struct SampleMs {
    ingest: f64,
    encode: f64,
    out: f64,
    prep: f64,
    tty: f64,
    defer: f64,
}

/// Format byte count for log lines (`12.4MiB`, `800KiB`, …).
pub fn fmt_bytes(n: usize) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    let n = n as f64;
    if n >= MIB {
        format!("{:.1}MiB", n / MIB)
    } else if n >= KIB {
        format!("{:.0}KiB", n / KIB)
    } else {
        format!("{n:.0}B")
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn p95(sorted: &[f64]) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() as f64 - 1.0) * 0.95).round() as usize;
    sorted[i.min(sorted.len() - 1)]
}

fn emit(level: crate::log::Level, msg: &str) {
    match level {
        crate::log::Level::Debug => crate::log::debug(msg),
        crate::log::Level::Info => crate::log::info(msg),
        crate::log::Level::Warn => crate::log::warn(msg),
        crate::log::Level::Error => crate::log::error(msg),
    }
    if let Some(file) = sink()
        && let Ok(mut f) = file.lock()
    {
        let ts = chrono_like_now();
        let _ = writeln!(f, "[{ts}] {msg}");
        let _ = f.flush();
    }
}

fn chrono_like_now() -> String {
    use std::time::SystemTime;
    let ok = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    // Local wall clock via libc localtime_r for readable logs.
    let secs = ok.as_secs() as i64;
    let mut t: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut t);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec,
        ok.subsec_millis()
    )
}

fn maybe_summary(st: &mut TimingState, force: bool) {
    let now = Instant::now();
    let due = st
        .last_summary
        .map(|t| now.duration_since(t) >= SUMMARY_EVERY)
        .unwrap_or(true);
    if !force && !due {
        return;
    }
    if st.server.frames == 0 && st.client.frames == 0 {
        return;
    }
    st.last_summary = Some(now);
    let s = summarize_side("server", &st.server);
    let c = summarize_side("client", &st.client);
    emit(crate::log::Level::Info, &format!("gfx summary | {s} | {c}"));
}

fn summarize_side(name: &str, side: &SideStats) -> String {
    let mut outs: Vec<f64> = side.samples.iter().map(|s| s.out).collect();
    let mut ttys: Vec<f64> = side.samples.iter().map(|s| s.tty).collect();
    outs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    ttys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    format!(
        "{name}: n={} drop={} bytes={} out_p95={:.1}ms tty_p95={:.1}ms",
        side.frames,
        side.dropped,
        fmt_bytes(side.bytes as usize),
        p95(&outs),
        p95(&ttys),
    )
}

fn push_sample(side: &mut SideStats, sample: SampleMs, bytes: usize, dropped: bool) {
    side.frames += 1;
    side.bytes += bytes as u64;
    if dropped {
        side.dropped += 1;
    }
    if side.samples.len() >= RING {
        side.samples.pop_front();
    }
    side.samples.push_back(sample);
}

/// Server-side timing for one GraphicsTransmit attempt.
pub fn record_server(args: ServerRecord) {
    if !enabled() {
        return;
    }
    let sample = SampleMs {
        ingest: args.ingest_ms,
        encode: args.encode_ms,
        out: args.out_ms,
        ..SampleMs::default()
    };
    let drop_s = if args.dropped { " DROPPED" } else { "" };
    emit(
        crate::log::Level::Debug,
        &format!(
            "gfx server id={} {} c={}x{} zlib={} ingest={:.1}ms enc={:.1}ms out={:.1}ms{drop_s}",
            args.image_id,
            fmt_bytes(args.bytes),
            args.place_cols,
            args.place_rows,
            args.zlib,
            args.ingest_ms,
            args.encode_ms,
            args.out_ms,
        ),
    );
    if let Ok(mut st) = state().lock() {
        push_sample(&mut st.server, sample, args.bytes, args.dropped);
        maybe_summary(&mut st, false);
    }
}

pub struct ServerRecord {
    pub image_id: u32,
    pub bytes: usize,
    pub zlib: bool,
    pub place_cols: u32,
    pub place_rows: u32,
    pub ingest_ms: f64,
    pub encode_ms: f64,
    pub out_ms: f64,
    pub dropped: bool,
}

/// Client-side timing for one outer-TTY emit.
pub fn record_client(args: ClientRecord) {
    if !enabled() {
        return;
    }
    let sample = SampleMs {
        prep: args.prep_ms,
        tty: args.tty_ms,
        defer: args.defer_ms,
        ..SampleMs::default()
    };
    emit(
        crate::log::Level::Debug,
        &format!(
            "gfx client id={} {} prep={:.1}ms tty={:.1}ms defer={:.1}ms",
            args.image_id,
            fmt_bytes(args.bytes),
            args.prep_ms,
            args.tty_ms,
            args.defer_ms,
        ),
    );
    if let Ok(mut st) = state().lock() {
        push_sample(&mut st.client, sample, args.bytes, false);
        maybe_summary(&mut st, false);
    }
}

pub struct ClientRecord {
    pub image_id: u32,
    pub bytes: usize,
    pub prep_ms: f64,
    pub tty_ms: f64,
    pub defer_ms: f64,
}

/// Note a coalesce/busy drop without a full send attempt.
pub fn record_drop(side: &str, image_id: u32, bytes: usize, why: &str) {
    if !enabled() {
        return;
    }
    emit(
        crate::log::Level::Debug,
        &format!(
            "gfx {side} id={image_id} {} DROPPED ({why})",
            fmt_bytes(bytes)
        ),
    );
    if let Ok(mut st) = state().lock() {
        match side {
            "server" => {
                st.server.dropped += 1;
                st.server.frames += 1;
            }
            "client" => {
                st.client.dropped += 1;
                st.client.frames += 1;
            }
            _ => {}
        }
        maybe_summary(&mut st, false);
    }
}

pub fn duration_ms(d: Duration) -> f64 {
    ms(d)
}

/// Force a summary line (e.g. on shutdown). No-op when timing is off.
pub fn flush_summary() {
    if !enabled() {
        return;
    }
    if let Ok(mut st) = state().lock() {
        maybe_summary(&mut st, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_bytes_scales() {
        assert_eq!(fmt_bytes(500), "500B");
        assert!(fmt_bytes(2048).contains("KiB"));
        assert!(fmt_bytes(3 * 1024 * 1024).contains("MiB"));
    }

    #[test]
    fn p95_of_sorted() {
        let v = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];
        assert!((p95(&v) - 10.0).abs() < 0.01 || (p95(&v) - 9.0).abs() < 0.01);
    }
}
