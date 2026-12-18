// Config: TOML config loading + keybinding map + network settings.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::Deserialize;

#[derive(Debug, Deserialize, Default, Clone)]
pub struct Config {
    #[serde(default)]
    pub prefix: PrefixConfig,
    #[serde(default)]
    pub keys: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub fkeys: FkeyConfig,
    #[serde(default)]
    pub statusbar: StatusbarConfig,
    #[serde(default)]
    pub colors: ColorsConfig,
    #[serde(default)]
    pub behavior: BehaviorConfig,
    #[serde(default)]
    pub network: NetworkConfig,
    #[serde(default)]
    pub peers: PeersConfig,
}

#[derive(Debug, Deserialize, Clone)]
pub struct PrefixConfig {
    #[serde(default = "default_prefix_key")]
    pub key: String,
    #[serde(default = "default_true")]
    pub double_send: bool,
}

fn default_prefix_key() -> String {
    "ctrl-a".to_string()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct FkeyConfig {
    pub enabled: bool,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct StatusbarConfig {
    pub enabled: bool,
    #[serde(default)]
    pub position: String,
    #[serde(default)]
    pub elements: Vec<String>,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct ColorsConfig {
    #[serde(default)]
    pub statusbar_fg: String,
    #[serde(default)]
    pub statusbar_bg: String,
    #[serde(default)]
    pub active_window_fg: String,
    #[serde(default)]
    pub active_window_bg: String,
    #[serde(default)]
    pub filler_bg: String,
    #[serde(default)]
    pub filler_border: String,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct BehaviorConfig {
    #[serde(default)]
    pub default_shell: String,
    #[serde(default)]
    pub scrollback_lines: usize,
    pub confirm_kill: bool,
    pub renumber_windows: bool,
    #[serde(default)]
    pub clipboard_cmd: String,
    /// Export tmux-compatible env vars (`TMUX`, `TMUX_PANE`) to pane
    /// children so tools that detect a multiplexer by env keep working.
    #[serde(default)]
    pub tmux_compat: bool,
    /// Outer-terminal mouse reporting policy.
    #[serde(default)]
    pub mouse: MouseMode,
    /// How `-CC` / iTerm paints Kitty raw RGB/RGBA (TB): re-encode to
    /// JPEG or PNG for OSC 1337, or skip (`off`). Native PNG/JPEG (icat)
    /// always paint. Default `jpeg`.
    #[serde(default)]
    pub cc_raw_images: CcRawImages,
}

/// Re-encode policy for Kitty raw frames on iTerm control-mode (`-CC`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CcRawImages {
    /// Lossy JPEG (fits the OSC/`%output` budget more easily).
    #[default]
    Jpeg,
    /// Lossless PNG (may downscale harder to stay ≤ ~1.5 MiB).
    Png,
    /// Skip raw RGB/RGBA on `-CC` (icat PNG/JPEG still work).
    Off,
}

impl<'de> Deserialize<'de> for CcRawImages {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        match s.to_ascii_lowercase().as_str() {
            "jpeg" | "jpg" | "" => Ok(CcRawImages::Jpeg),
            "png" => Ok(CcRawImages::Png),
            "off" | "false" | "0" | "no" | "none" => Ok(CcRawImages::Off),
            other => Err(serde::de::Error::custom(format!(
                "invalid cc_raw_images '{other}', expected jpeg|png|off"
            ))),
        }
    }
}

/// `-CC` raw-image re-encode mode from `[behavior] cc_raw_images`.
pub fn cc_raw_images() -> CcRawImages {
    global().behavior.cc_raw_images
}

/// When to enable mouse reporting on the outer terminal.
///
/// Reporting on means the terminal sends lrmux every click/drag/wheel —
/// its native scrollback wheel and drag-select stop working (lrmux
/// re-implements them: wheel → copy-mode scroll, drag → copy-mode
/// select). Reporting off keeps the terminal fully native but pane apps
/// get no mouse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MouseMode {
    /// Reporting always on — pane apps get the mouse, lrmux handles
    /// wheel/drag locally for panes that don't track it.
    AlwaysOn,
    /// Sticky: off until some pane first requests mouse tracking, then
    /// on for the rest of the attach (fixes "clicked a window entry in a
    /// mouse app and couldn't click back").
    AutoEnable,
    /// On only while the focused window's pane asked for it (plus copy
    /// mode / altscroll). The historical behavior.
    #[default]
    OnlyRequired,
    /// Never enable reporting — the mouse is the terminal's own.
    Off,
}

impl<'de> Deserialize<'de> for MouseMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        match s.to_ascii_lowercase().as_str() {
            "always_on" | "always" | "on" => Ok(MouseMode::AlwaysOn),
            "auto_enable" | "auto" => Ok(MouseMode::AutoEnable),
            "only_required" | "required" | "" => Ok(MouseMode::OnlyRequired),
            "off" | "false" | "0" | "no" => Ok(MouseMode::Off),
            other => Err(serde::de::Error::custom(format!(
                "invalid mouse mode '{other}', expected always_on|auto_enable|only_required|off"
            ))),
        }
    }
}

impl Default for PrefixConfig {
    fn default() -> Self {
        Self {
            key: default_prefix_key(),
            double_send: true,
        }
    }
}

/// TLS mode for network connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TlsMode {
    /// Never use TLS (insecure; only for explicitly trusted networks).
    Off,
    /// Always require TLS.
    On,
    /// Require TLS unless the peer IP falls in `safe_networks`.
    /// With an empty `safe_networks` list (the default), this equals `On`.
    #[default]
    Auto,
}

impl<'de> Deserialize<'de> for TlsMode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        match s.to_ascii_lowercase().as_str() {
            "off" | "false" | "0" | "no" => Ok(TlsMode::Off),
            "on" | "true" | "1" | "yes" => Ok(TlsMode::On),
            "auto" | "" => Ok(TlsMode::Auto),
            other => Err(serde::de::Error::custom(format!(
                "invalid tls mode '{other}', expected off|on|auto"
            ))),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct NetworkConfig {
    /// TCP listen address. Empty = no TCP listener.
    /// `"auto"` or `"0.0.0.0:17280+"` binds the first free port from 17280.
    /// `"0.0.0.0:17280"` binds that port only.
    #[serde(default)]
    pub tcp_listen: String,
    /// Respond to UDP discovery probes.
    #[serde(default)]
    pub discovery: bool,
    /// UDP discovery port (clients broadcast here; servers listen).
    #[serde(default = "default_discovery_port")]
    pub discovery_port: u16,
    /// Extra discovery targets: "a.b.c.d" / "host:port" / hostname (UDP
    /// unicast + TCP ListSessions for inventory), or "a.b.c.d/n" (UDP subnet
    /// scan only). Needed where broadcast is unavailable (iSH, AP client
    /// isolation) or off-subnet.
    #[serde(default)]
    pub scan: Vec<String>,
    /// Actively announce this server on startup, periodically, and on
    /// shutdown (broadcast best-effort + unicast to `scan` hosts).
    /// Only does anything when a TCP listener is configured.
    #[serde(default = "default_true")]
    pub announce: bool,
    /// TLS policy for TCP connections.
    #[serde(default)]
    pub tls: TlsMode,
    /// Pre-shared key required on TCP Identify when non-empty.
    /// Preferred name; `auth_token` is accepted as a deprecated alias.
    #[serde(default)]
    pub psk: String,
    /// Deprecated alias for `psk` (still read for backward compatibility).
    #[serde(default)]
    pub auth_token: String,
    /// CIDR list where plaintext is allowed when `tls = "auto"`.
    /// Empty by default (safe): every peer requires TLS under `auto`.
    /// Example for a classic home/office LAN:
    /// `safe_networks = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "127.0.0.0/8"]`
    #[serde(default)]
    pub safe_networks: Vec<String>,
    /// Optional PEM certificate path (default: ~/.config/lrmux/certs/server.crt).
    #[serde(default)]
    pub tls_cert: String,
    /// Optional PEM private key path (default: ~/.config/lrmux/certs/server.key).
    #[serde(default)]
    pub tls_key: String,
    /// WebSocket listen address for browser clients, e.g. "127.0.0.1:17282".
    /// Empty = disabled. Same binary protocol as TCP, carried in WS binary frames.
    /// For remote/HTTPS pages put a reverse proxy in front for WSS (Caddy/nginx).
    #[serde(default)]
    pub ws_listen: String,
    /// Seconds between application keepalive Ping probes when a connection
    /// is idle. `0` disables keepalive. Requires negotiated proto ≥
    /// [`crate::proto::PROTO_KEEPALIVE`].
    #[serde(default = "default_keepalive_secs")]
    pub keepalive_secs: u64,
    /// After sending a Ping, disconnect (server) or enter reconnect
    /// overlay (client) if no traffic arrives within this many seconds.
    /// Default is 15 minutes so VPN/DNS flaps and dynamic-IP churn do not
    /// kill long-lived attaches mid-reconnect.
    #[serde(default = "default_keepalive_timeout_secs")]
    pub keepalive_timeout_secs: u64,
}

fn default_keepalive_secs() -> u64 {
    60
}

fn default_keepalive_timeout_secs() -> u64 {
    15 * 60
}

fn default_discovery_port() -> u16 {
    17280
}

fn default_peer_ttl() -> u64 {
    600
}

/// Peer directory / SessionManager knobs.
#[derive(Debug, Deserialize, Clone)]
pub struct PeersConfig {
    /// Hold a peer cache and answer ListPeers (directory role).
    /// `lrmux manager` implies this.
    #[serde(default)]
    pub directory: bool,
    /// Verify/refresh announced and registered peers over TCP.
    #[serde(default = "default_true")]
    pub poll: bool,
    /// Peer entry TTL in seconds. Entries not refreshed within the TTL
    /// are evicted; refresh polls are jittered inside [0.5, 0.9] * ttl.
    #[serde(default = "default_peer_ttl")]
    pub ttl_secs: u64,
    /// Managers to Register with on startup, "host:port" entries.
    #[serde(default)]
    pub managers: Vec<String>,
    /// Accept Register messages from other nodes on this server.
    #[serde(default)]
    pub accept_registrations: bool,
    /// Allow authenticated RelayOpen byte pipes through this node.
    #[serde(default)]
    pub relay: bool,
}

impl Default for PeersConfig {
    fn default() -> Self {
        Self {
            directory: false,
            poll: true,
            ttl_secs: default_peer_ttl(),
            managers: Vec::new(),
            accept_registrations: false,
            relay: false,
        }
    }
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            tcp_listen: String::new(),
            discovery: false,
            discovery_port: default_discovery_port(),
            scan: Vec::new(),
            announce: true,
            tls: TlsMode::Auto,
            psk: String::new(),
            auth_token: String::new(),
            safe_networks: Vec::new(),
            tls_cert: String::new(),
            tls_key: String::new(),
            ws_listen: String::new(),
            keepalive_secs: default_keepalive_secs(),
            keepalive_timeout_secs: default_keepalive_timeout_secs(),
        }
    }
}

impl NetworkConfig {
    pub fn tcp_listen_addr(&self) -> Option<&str> {
        let s = self.tcp_listen.trim();
        if s.is_empty() { None } else { Some(s) }
    }

    pub fn ws_listen_addr(&self) -> Option<&str> {
        let s = self.ws_listen.trim();
        if s.is_empty() { None } else { Some(s) }
    }

    /// Effective PSK (`psk`, falling back to deprecated `auth_token`).
    pub fn psk_value(&self) -> &str {
        if !self.psk.is_empty() {
            &self.psk
        } else {
            &self.auth_token
        }
    }

    pub fn has_psk(&self) -> bool {
        !self.psk_value().is_empty()
    }
}

/// Directory for user config: `~/.config/lrmux`.
pub fn config_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("lrmux");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".config").join("lrmux")
}

/// Path to the main config file.
pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// Default directory for auto-generated TLS certs.
pub fn certs_dir() -> PathBuf {
    config_dir().join("certs")
}

/// Load config from `~/.config/lrmux/config.toml` (or `$XDG_CONFIG_HOME/lrmux`).
/// Missing file → defaults (network disabled). Invalid TOML → defaults + stderr warning.
pub fn load() -> Config {
    let path = config_path();
    match fs::read_to_string(&path) {
        Ok(contents) => match toml::from_str::<Config>(&contents) {
            Ok(cfg) => cfg,
            Err(e) => {
                eprintln!("lrmux: warning: failed to parse {}: {e}", path.display());
                Config::default()
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Config::default(),
        Err(e) => {
            eprintln!("lrmux: warning: failed to read {}: {e}", path.display());
            Config::default()
        }
    }
}

/// Process-wide config snapshot, loaded once on first access.
static CONFIG: std::sync::OnceLock<Config> = std::sync::OnceLock::new();

/// Optional CLI / in-session override for the client PSK (`--psk` / `LRMUX_PSK`).
static PSK_OVERRIDE: Mutex<Option<String>> = Mutex::new(None);

/// CLI override for `--tmux-compat` (checked before the config file).
static TMUX_COMPAT_OVERRIDE: Mutex<Option<bool>> = Mutex::new(None);

pub fn global() -> &'static Config {
    CONFIG.get_or_init(load)
}

/// Override the global config (tests / early CLI). Call before `global()`.
#[allow(clippy::result_large_err)]
pub fn set_global(cfg: Config) -> Result<(), Config> {
    CONFIG.set(cfg)
}

/// Set a process-local PSK override (does not rewrite the config file).
pub fn set_psk_override(psk: Option<String>) {
    *PSK_OVERRIDE.lock().unwrap() = psk;
}

/// Set a process-local tmux-compat override (`--tmux-compat`).
pub fn set_tmux_compat(enabled: bool) {
    *TMUX_COMPAT_OVERRIDE.lock().unwrap() = Some(enabled);
}

/// Whether pane children get tmux-compatible env vars:
/// CLI `--tmux-compat` → `[behavior] tmux_compat`.
pub fn tmux_compat() -> bool {
    if let Some(v) = *TMUX_COMPAT_OVERRIDE.lock().unwrap() {
        return v;
    }
    global().behavior.tmux_compat
}

/// Resolve the PSK the client should present: override → env → config.
pub fn effective_psk() -> String {
    if let Some(p) = PSK_OVERRIDE.lock().unwrap().clone() {
        return p;
    }
    if let Ok(p) = std::env::var("LRMUX_PSK")
        && !p.is_empty()
    {
        return p;
    }
    global().network.psk_value().to_string()
}

/// Persist `network.psk` (and drop deprecated `auth_token`) into config.toml.
/// Creates the file / `[network]` section as needed. Also updates the in-memory
/// override so the current process uses the new value immediately.
pub fn persist_psk(psk: &str) -> io::Result<()> {
    set_psk_override(Some(psk.to_string()));
    let path = config_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }

    let mut root: toml::Value = match fs::read_to_string(&path) {
        Ok(s) => toml::from_str(&s).unwrap_or_else(|_| toml::Value::Table(toml::map::Map::new())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => toml::Value::Table(toml::map::Map::new()),
        Err(e) => return Err(e),
    };

    let table = root
        .as_table_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "config root is not a table"))?;
    let network = table
        .entry("network".to_string())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    let net = network
        .as_table_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "[network] is not a table"))?;
    net.insert("psk".to_string(), toml::Value::String(psk.to_string()));
    net.remove("auth_token");

    let serialized = toml::to_string_pretty(&root)
        .map_err(|e| io::Error::other(format!("serialize config: {e}")))?;
    fs::write(&path, serialized)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Generate a URL-safe random PSK (~160 bits of entropy).
pub fn generate_psk() -> io::Result<String> {
    let mut buf = [0u8; 20];
    fill_random(&mut buf)?;
    Ok(base64url(&buf))
}

/// Stable server identity (UUID v4), generated once and persisted at
/// `~/.config/lrmux/server.id`. Peers dedup on this id — TCP ports are
/// auto-assigned and change across restarts.
pub fn server_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(load_or_create_server_id)
}

fn load_or_create_server_id() -> String {
    let path = config_dir().join("server.id");
    if let Ok(s) = fs::read_to_string(&path) {
        let s = s.trim();
        if is_uuid(s) {
            return s.to_string();
        }
    }
    let id = uuid_v4();
    let _ = fs::create_dir_all(config_dir());
    if let Err(e) = fs::write(&path, format!("{id}\n")) {
        eprintln!("lrmux: warning: cannot persist {}: {e}", path.display());
    }
    id
}

fn is_uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// UUID string ("8b2f0a1e-…") to its 16 raw bytes.
pub fn uuid_to_bytes(s: &str) -> Option<[u8; 16]> {
    if !is_uuid(s) {
        return None;
    }
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Raw 16 bytes to hyphenated UUID string.
pub fn uuid_from_bytes(b: &[u8; 16]) -> String {
    let mut s = String::with_capacity(36);
    for (i, byte) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        s.push_str(&format!("{byte:02x}"));
    }
    s
}

fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    if fill_random(&mut b).is_err() {
        // Last-resort entropy: mixer of time and pid. Still unique in
        // practice; only reachable when /dev/urandom is unavailable.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut h = sha2::Sha256::new();
        use sha2::Digest;
        h.update(nanos.to_le_bytes());
        h.update(std::process::id().to_le_bytes());
        b.copy_from_slice(&h.finalize()[..16]);
    }
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // variant 1
    uuid_from_bytes(&b)
}

pub(crate) fn fill_random(buf: &mut [u8]) -> io::Result<()> {
    use std::io::Read;
    let mut f = fs::File::open("/dev/urandom")?;
    f.read_exact(buf)
}

fn base64url(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= data.len() {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8) | data[i + 2] as u32;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(T[((n >> 6) & 63) as usize] as char);
        out.push(T[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = data.len() - i;
    if rem == 1 {
        let n = (data[i] as u32) << 16;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
    } else if rem == 2 {
        let n = ((data[i] as u32) << 16) | ((data[i + 1] as u32) << 8);
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(T[((n >> 6) & 63) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_v4_is_valid_and_versioned() {
        let id = uuid_v4();
        assert!(is_uuid(&id), "bad uuid: {id}");
        assert_eq!(id.as_bytes()[14], b'4');
        assert!(matches!(id.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    }

    #[test]
    fn is_uuid_rejects_malformed() {
        assert!(!is_uuid(""));
        assert!(!is_uuid("not-a-uuid"));
        assert!(!is_uuid("8b2f0a1e4c3d4e5f9a0b1c2d3e4f5a6b")); // no dashes
    }

    #[test]
    fn tmux_compat_defaults_off_and_parses() {
        let cfg: Config = toml::from_str("").unwrap();
        assert!(!cfg.behavior.tmux_compat);
        let cfg: Config = toml::from_str(
            "[behavior]\ndefault_shell = \"\"\nscrollback_lines = 1000\nconfirm_kill = true\nrenumber_windows = true\nclipboard_cmd = \"\"\ntmux_compat = true\n",
        )
        .unwrap();
        assert!(cfg.behavior.tmux_compat);
    }

    #[test]
    fn cc_raw_images_defaults_jpeg_and_parses() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.behavior.cc_raw_images, CcRawImages::Jpeg);
        let behavior = |v: &str| {
            format!(
                "[behavior]\ndefault_shell = \"\"\nscrollback_lines = 1000\nconfirm_kill = true\nrenumber_windows = true\nclipboard_cmd = \"\"\ncc_raw_images = \"{v}\"\n"
            )
        };
        let cfg: Config = toml::from_str(&behavior("png")).unwrap();
        assert_eq!(cfg.behavior.cc_raw_images, CcRawImages::Png);
        let cfg: Config = toml::from_str(&behavior("off")).unwrap();
        assert_eq!(cfg.behavior.cc_raw_images, CcRawImages::Off);
        let cfg: Config = toml::from_str(&behavior("jpg")).unwrap();
        assert_eq!(cfg.behavior.cc_raw_images, CcRawImages::Jpeg);
    }

    #[test]
    fn tmux_compat_override_beats_config() {
        // The mutex-backed override is process-global; set and restore
        // it inside the test so parallel tests see their own default.
        let prev = TMUX_COMPAT_OVERRIDE.lock().unwrap().replace(true);
        assert!(tmux_compat());
        *TMUX_COMPAT_OVERRIDE.lock().unwrap() = prev;
    }
}
