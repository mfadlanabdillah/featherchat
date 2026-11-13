//! Feather Link: a tiny message hub plus the client both the desktop app and
//! the phone web app talk to. No cloud, no accounts beyond a name and a PIN.
//! Everything is kept in one JSON file on the hub.
//!
//! The hub listens on plain HTTP so it stays small and dependency-free. On a
//! server you put a TLS proxy (Caddy, nginx) in front of it; the desktop client
//! understands `https://` addresses as well.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ring::signature::KeyPair;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The version the health endpoint reports and the server logs on start.
pub const VERSION: &str = "1.4.0";

// ---------------------------------------------------------------- data model

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub name: String,
    pub pin: String,
    pub color: u32,
    pub created: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reaction {
    pub user: String,
    pub emoji: String,
}

/// One browser or phone that agreed to receive Web Push. The keys come from
/// the push subscription the browser created; the hub cannot read them back
/// into anything else.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PushSub {
    pub user: String,
    pub endpoint: String,
    pub p256dh: String,
    pub auth: String,
    #[serde(default)]
    pub created: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredMessage {
    pub id: u64,
    pub conv: u64,
    pub from: String,
    pub text: String,
    pub at: i64,
    #[serde(default)]
    pub reply_to: Option<u64>,
    #[serde(default)]
    pub reactions: Vec<Reaction>,
    #[serde(default)]
    pub blob: Option<BlobRef>,
    #[serde(default)]
    pub thumb: Option<BlobRef>,
}

/// A photo, voice note or video that travels with one message.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlobRef {
    pub id: String,
    pub mime: String,
    pub size: u64,
    #[serde(default)]
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlobMeta {
    pub id: String,
    pub mime: String,
    pub size: u64,
    pub created: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlobView {
    pub url: String,
    pub mime: String,
    pub size: u64,
    pub name: String,
    #[serde(default)]
    pub thumb_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Conversation {
    pub id: u64,
    pub title: String,
    pub group: bool,
    pub members: Vec<String>,
    pub created: i64,
    #[serde(default)]
    pub last_read: HashMap<String, u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub users: Vec<User>,
    #[serde(default)]
    pub convs: Vec<Conversation>,
    #[serde(default)]
    pub msgs: Vec<StoredMessage>,
    #[serde(default)]
    pub tokens: HashMap<String, String>,
    #[serde(default)]
    pub next_id: u64,
    #[serde(default)]
    pub next_msg: u64,
    #[serde(default)]
    pub rev: u64,
    /// Web Push subscriptions, one entry per browser or phone.
    #[serde(default)]
    pub push_subs: Vec<PushSub>,
    /// VAPID signing key, generated on the first subscription. Kept in the
    /// data file so an existing subscription keeps working after a restart.
    #[serde(default)]
    pub vapid_private: String,
    #[serde(default)]
    pub vapid_public: String,
    /// Photo, voice and video files, content addressed on disk.
    #[serde(default)]
    pub blobs: Vec<BlobMeta>,
    /// Signs short-lived blob URLs. Generated once per hub.
    #[serde(default)]
    pub blob_secret: String,
}

impl Store {
    fn new() -> Self {
        Self {
            next_id: 1,
            next_msg: 1,
            rev: 1,
            ..Default::default()
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Me {
    pub id: String,
    pub name: String,
    pub color: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub color: u32,
    pub online: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReactionView {
    pub user: String,
    pub name: String,
    pub emoji: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MsgView {
    pub id: u64,
    pub conv: u64,
    pub from: String,
    pub from_name: String,
    pub text: String,
    pub at: i64,
    pub reply_to: Option<u64>,
    pub reply_name: Option<String>,
    pub reply_text: Option<String>,
    pub reactions: Vec<ReactionView>,
    pub read: bool,
    #[serde(default)]
    pub blob: Option<BlobView>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConvView {
    pub id: u64,
    pub title: String,
    pub group: bool,
    pub members: Vec<Person>,
    pub messages: Vec<MsgView>,
    pub unread: u32,
    pub typing: Vec<String>,
    pub last_at: i64,
    /// True when older messages exist beyond the snapshot window.
    pub has_more: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub rev: u64,
    pub me: Option<Me>,
    pub people: Vec<Person>,
    pub convs: Vec<ConvView>,
    pub hub_name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AuthReply {
    pub token: String,
    pub me: Me,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ErrorReply {
    pub error: Option<String>,
}

// ------------------------------------------------------------------- helpers

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ------------------------------------------------------------- PIN hashing
//
// Version 1 stored a bare 64-bit digest, which is far too cheap to guess if a
// hub's data file ever leaked. Version 2 uses a random salt and many rounds of
// SHA-256. Old records still sign in and are upgraded in place on first use, so
// an existing hub keeps working after an update.

const PIN_ROUNDS: u32 = 200_000;
const PIN_MIN: usize = 6;
const MAX_FAILS: u32 = 10;
const FAIL_WINDOW: Duration = Duration::from_secs(10 * 60);
// A session is a random 32-byte token. It expires quietly so a stolen copy of
// the data file or an old browser does not stay valid forever.
const TOKEN_TTL: i64 = 90 * 24 * 60 * 60;
const MSG_GAP: Duration = Duration::from_millis(800);
const MSG_PER_MIN: u32 = 30;
const MSG_KEEP_PER_CONV: usize = 2_000;
const SNAPSHOT_MSGS: usize = 50;
const MAX_UPLOAD: usize = 4 * 1024 * 1024;
const MAX_BLOB_BYTES: u64 = 512 * 1024 * 1024;
const SIGNUPS_PER_HOUR: u32 = 5;
const LONG_POLL: Duration = Duration::from_secs(25);
const MAX_CONNECTIONS: usize = 256;
const PUSH_SUBS_PER_USER: usize = 5;
const PUSH_TTL: u32 = 3600;

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
        i += 2;
    }
    Some(out)
}

fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// The old, weak digest, kept only so existing accounts still work.
fn legacy_digest(name: &str, pin: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in name.to_lowercase().bytes().chain(pin.bytes()) {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{:016x}", h)
}

fn new_salt() -> [u8; 16] {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut out = [0u8; 16];
    for chunk in out.chunks_mut(8) {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        chunk.copy_from_slice(&h.finish().to_le_bytes());
    }
    out
}

fn hash_pin(name: &str, salt: &[u8], pin: &str) -> String {
    let mut first = Sha256::new();
    first.update(b"feather-pin-v2");
    first.update(salt);
    first.update(name.to_lowercase().as_bytes());
    first.update(pin.as_bytes());
    let mut h = first.finalize();
    for round in 0..PIN_ROUNDS {
        let mut d = Sha256::new();
        d.update(h);
        d.update(salt);
        d.update(pin.as_bytes());
        d.update(round.to_le_bytes());
        h = d.finalize();
    }
    hex(&h)
}

fn pin_record(name: &str, pin: &str) -> String {
    let salt = new_salt();
    format!("s2${}${}", hex(&salt), hash_pin(name, &salt, pin))
}

fn pin_matches(stored: &str, name: &str, pin: &str) -> bool {
    if let Some(rest) = stored.strip_prefix("s2$") {
        let Some((salt_hex, want)) = rest.split_once('$') else {
            return false;
        };
        let Some(salt) = unhex(salt_hex) else {
            return false;
        };
        let got = hash_pin(name, &salt, pin);
        same_bytes(want.as_bytes(), got.as_bytes())
    } else {
        same_bytes(stored.as_bytes(), legacy_digest(name, pin).as_bytes())
    }
}

fn token_key(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

/// One small bucket per address so a stranger cannot guess PINs all day.
fn too_many_fails(inner: &Inner, peer: &str) -> bool {
    inner
        .fails
        .get(peer)
        .map(|(count, at)| *count >= MAX_FAILS && at.elapsed() < FAIL_WINDOW)
        .unwrap_or(false)
}

fn note_fail(inner: &mut Inner, peer: &str) {
    let entry = inner
        .fails
        .entry(peer.to_owned())
        .or_insert((0, Instant::now()));
    if entry.1.elapsed() >= FAIL_WINDOW {
        *entry = (0, Instant::now());
    }
    entry.0 += 1;
    entry.1 = Instant::now();
}

fn clear_fails(inner: &mut Inner, peer: &str) {
    inner.fails.remove(peer);
}

// One bucket per name as well, so a caller who rotates addresses still cannot
// guess one account's PIN all day.
fn too_many_name_fails(inner: &Inner, name: &str) -> bool {
    inner
        .name_fails
        .get(&name.to_ascii_lowercase())
        .map(|(count, at)| *count >= MAX_FAILS && at.elapsed() < FAIL_WINDOW)
        .unwrap_or(false)
}

fn note_name_fail(inner: &mut Inner, name: &str) {
    let key = name.to_ascii_lowercase();
    let entry = inner
        .name_fails
        .entry(key)
        .or_insert((0, Instant::now()));
    if entry.1.elapsed() >= FAIL_WINDOW {
        *entry = (0, Instant::now());
    }
    entry.0 += 1;
    entry.1 = Instant::now();
}

fn clear_name_fails(inner: &mut Inner, name: &str) {
    inner.name_fails.remove(&name.to_ascii_lowercase());
}

fn rate_allowed(map: &mut HashMap<String, Rate>, key: &str, per_window: u32, window: Duration) -> bool {
    let entry = map.entry(key.to_owned()).or_insert(Rate {
        count: 0,
        window: Instant::now(),
        last: Instant::now(),
    });
    if entry.window.elapsed() >= window {
        entry.count = 0;
        entry.window = Instant::now();
    }
    if entry.count >= per_window {
        return false;
    }
    entry.count += 1;
    true
}

fn message_allowed(inner: &mut Inner, user: &str) -> bool {
    let entry = inner.msg_rate.entry(user.to_owned()).or_insert(Rate {
        count: 0,
        window: Instant::now(),
        last: Instant::now() - MSG_GAP,
    });
    if entry.window.elapsed() >= Duration::from_secs(60) {
        entry.count = 0;
        entry.window = Instant::now();
    }
    if entry.last.elapsed() < MSG_GAP || entry.count >= MSG_PER_MIN {
        return false;
    }
    entry.count += 1;
    entry.last = Instant::now();
    true
}

fn clean_name(name: &str) -> String {
    name.trim().chars().take(28).collect()
}

fn color_for(index: usize) -> u32 {
    const COLORS: [u32; 8] = [
        0x347868, 0x5b8dd6, 0xd47a5a, 0x8a6fc4, 0xc99a3e, 0x4a9b8e, 0xc4668a, 0x6c8f4a,
    ];
    COLORS[index % COLORS.len()]
}

pub fn default_data_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata).join("Feather").join("hub.json");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("feather")
            .join("hub.json");
    }
    PathBuf::from("feather-hub.json")
}

pub fn local_addresses() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                let ip = addr.ip();
                if !ip.is_loopback() && ip.is_ipv4() {
                    out.push(ip.to_string());
                }
            }
        }
    }
    if out.is_empty() {
        out.push("127.0.0.1".to_owned());
    }
    out
}

pub fn share_host(port: u16) -> String {
    format!("{}:{}", local_addresses()[0], port)
}

/// The Windows Firewall rule Feather adds when the host asks for it. Keeping
/// the port in the name means a second hub on another port gets its own rule.
pub fn firewall_rule_name(port: u16) -> String {
    format!("Feather Chat hub {port}")
}

/// True when Windows already has the inbound rule for this hub port. On other
/// systems there is no equivalent step, so the answer is always true.
#[cfg(target_os = "windows")]
pub fn firewall_rule_exists(port: u16) -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let name = format!("name=\"{}\"", firewall_rule_name(port));
    let out = std::process::Command::new("netsh")
        .args(["advfirewall", "firewall", "show", "rule", &name, "dir=in"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match out {
        Ok(o) => {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout)
                    .to_lowercase()
                    .contains("feather chat hub")
        }
        Err(_) => false,
    }
}

#[cfg(not(target_os = "windows"))]
pub fn firewall_rule_exists(_port: u16) -> bool {
    true
}

/// Asks Windows (through its own UAC prompt) to let phones reach this hub
/// port. Only that TCP port is opened, on every network profile, so the same
/// rule still works when Windows treats the Wi-Fi as public.
#[cfg(target_os = "windows")]
pub fn allow_firewall(port: u16) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let add = format!(
        "advfirewall firewall add rule name=\"{}\" dir=in action=allow protocol=TCP localport={} profile=any",
        firewall_rule_name(port),
        port
    );
    let script = format!(
        "$ErrorActionPreference='Stop'; try {{ $p = Start-Process -FilePath 'netsh.exe' -ArgumentList '{add}' -Verb RunAs -PassThru -Wait -WindowStyle Hidden; exit $p.ExitCode }} catch {{ exit 1 }}"
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Could not reach Windows Firewall: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        Err(if err.is_empty() {
            "Windows did not allow the change. If a prompt appeared, choose Yes.".to_owned()
        } else {
            format!("Windows did not allow the change: {err}")
        })
    }
}

#[cfg(not(target_os = "windows"))]
pub fn allow_firewall(_port: u16) -> Result<(), String> {
    Ok(())
}

/// Accepts "192.168.1.5:8777", "https://chat.example.com" or a bare host and
/// returns a full address with its scheme. A bare address keeps the original
/// same-Wi-Fi default of port 8777; `https://` means the usual 443.
pub fn normalize_code(input: &str) -> String {
    let mut s = input.trim().to_owned();
    let mut secure = false;
    if let Some(rest) = s.strip_prefix("http://") {
        s = rest.to_owned();
    } else if let Some(rest) = s.strip_prefix("https://") {
        s = rest.to_owned();
        secure = true;
    }
    if let Some(i) = s.find('/') {
        s.truncate(i);
    }
    s.retain(|c| c != ' ');
    if s.is_empty() {
        return s;
    }
    if !address_has_port(&s) && !secure {
        s.push_str(":8777");
    }
    if secure {
        format!("https://{s}")
    } else {
        format!("http://{s}")
    }
}

fn address_has_port(address: &str) -> bool {
    if address.starts_with('[') {
        return address.rfind("]:").is_some();
    }
    match address.rfind(':') {
        Some(i) => address[i + 1..].chars().all(|c| c.is_ascii_digit()),
        None => false,
    }
}

// ------------------------------------------------------------------ hub side

struct Inner {
    store: Store,
    seen: HashMap<String, Instant>,
    typing: HashMap<String, i64>,
    fails: HashMap<String, (u32, Instant)>,
    name_fails: HashMap<String, (u32, Instant)>,
    msg_rate: HashMap<String, Rate>,
    signup_rate: HashMap<String, Rate>,
    blob_secret: String,
}

/// A small fixed window counter. One per user or address, dropped from memory
/// when the process restarts.
struct Rate {
    count: u32,
    window: Instant,
    last: Instant,
}

struct Shared {
    inner: Mutex<Inner>,
    data_path: PathBuf,
    started: Instant,
    signup_open: bool,
    invite: String,
    /// Threads currently serving a request. A long poll holds one for 25s, so
    /// a hard cap keeps a burst from spawning thousands of threads.
    open: std::sync::atomic::AtomicUsize,
    /// Fire-and-forget queue for Web Push. Sending never blocks a message.
    push_tx: std::sync::mpsc::Sender<PushJob>,
}

#[derive(Clone, Debug)]
struct PushJob {
    conv: u64,
    from: String,
    from_name: String,
    text: String,
}

pub struct Hub {
    pub port: u16,
    pub data_path: PathBuf,
    _shared: Arc<Shared>,
    shutdown: Arc<AtomicBool>,
}

/// How the server should run. The desktop app keeps the friendly fallback to
/// the next free port; a server run takes the exact port so a supervisor can
/// see immediately when the port is already busy.
#[derive(Clone, Debug)]
pub struct HubConfig {
    pub bind: String,
    pub port: u16,
    pub data_path: PathBuf,
    pub strict_port: bool,
    pub signup_open: bool,
    /// When set, a new account must present this code. Empty means open.
    pub invite: String,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0".to_owned(),
            port: 8777,
            data_path: default_data_path(),
            strict_port: false,
            signup_open: true,
            invite: String::new(),
        }
    }
}

impl HubConfig {
    /// Reads the same names the deployment files use, so `docker run`,
    /// systemd and a shell all configure the hub the same way.
    pub fn from_env() -> Self {
        let mut cfg = HubConfig::default();
        if let Ok(bind) = std::env::var("FEATHER_BIND") {
            if !bind.trim().is_empty() {
                cfg.bind = bind.trim().to_owned();
            }
        }
        if let Some(port) = std::env::var("FEATHER_PORT")
            .ok()
            .and_then(|p| p.trim().parse::<u16>().ok())
        {
            cfg.port = port;
        }
        if let Ok(path) = std::env::var("FEATHER_DATA") {
            if !path.trim().is_empty() {
                cfg.data_path = PathBuf::from(path.trim());
            }
        }
        if let Ok(mode) = std::env::var("FEATHER_SIGNUP") {
            cfg.signup_open = !matches!(
                mode.trim().to_ascii_lowercase().as_str(),
                "closed" | "off" | "false" | "0" | "invite"
            );
        }
        if let Ok(code) = std::env::var("FEATHER_INVITE") {
            cfg.invite = code.trim().to_owned();
        }
        cfg
    }
}

impl Hub {
    /// Starts the hub on `port` (or the next free port) and returns once it is
    /// accepting connections.
    pub fn start(port: u16, data_path: PathBuf) -> Result<Hub, String> {
        Hub::start_with(HubConfig {
            port,
            data_path,
            ..HubConfig::default()
        })
    }

    /// Server entry point: exact port, chosen bind address, configurable
    /// signups. Returns once the listener is accepting connections.
    pub fn start_with(cfg: HubConfig) -> Result<Hub, String> {
        ensure_storage(&cfg.data_path)?;
        let mut store = load_store(&cfg.data_path)?;
        let new_secret = store.blob_secret.is_empty();
        if new_secret {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes)
                .map_err(|_| "No randomness for file links.".to_owned())?;
            store.blob_secret = hex(&bytes);
        }
        let blob_secret = store.blob_secret.clone();
        let (push_tx, push_rx) = std::sync::mpsc::channel();
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                store,
                seen: HashMap::new(),
                typing: HashMap::new(),
                fails: HashMap::new(),
                name_fails: HashMap::new(),
                msg_rate: HashMap::new(),
                signup_rate: HashMap::new(),
                blob_secret,
            }),
            data_path: cfg.data_path.clone(),
            started: Instant::now(),
            signup_open: cfg.signup_open,
            invite: cfg.invite.clone(),
            open: std::sync::atomic::AtomicUsize::new(0),
            push_tx,
        });
        if new_secret {
            save_store(&shared);
        }
        {
            let worker = shared.clone();
            std::thread::spawn(move || push_worker(worker, push_rx));
        }

        let mut chosen = None;
        let mut last_err = String::new();
        let attempts = if cfg.strict_port { 1 } else { 12 };
        for p in cfg.port..cfg.port.saturating_add(attempts) {
            let addr = format!("{}:{p}", cfg.bind);
            match TcpListener::bind(&addr) {
                Ok(listener) => {
                    // Port 0 asks the system for a free port; report the real one.
                    let actual = listener.local_addr().map(|a| a.port()).unwrap_or(p);
                    chosen = Some((actual, listener));
                    break;
                }
                Err(e) => last_err = e.to_string(),
            }
        }
        let (port, listener) =
            chosen.ok_or_else(|| format!("Could not listen on {}:{}: {last_err}", cfg.bind, cfg.port))?;

        let _ = listener.set_nonblocking(true);
        let shared_for_thread = shared.clone();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_for_thread = shutdown.clone();
        std::thread::spawn(move || {
            while !shutdown_for_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, peer)) => {
                        if shared_for_thread.open.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
                            // Close at once rather than queue a thousand threads.
                            drop(stream);
                            continue;
                        }
                        let _ = stream.set_nonblocking(false);
                        let shared = shared_for_thread.clone();
                        let ip = peer.ip();
                        shared.open.fetch_add(1, Ordering::Relaxed);
                        std::thread::spawn(move || {
                            let _ = serve_one(stream, &shared, ip);
                            shared.open.fetch_sub(1, Ordering::Relaxed);
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(40));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(120)),
                }
            }
        });

        Ok(Hub {
            port,
            data_path: cfg.data_path,
            _shared: shared,
            shutdown,
        })
    }

    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Fails early, with a plain sentence, when the data folder cannot be written.
/// A server that starts and only then fails to save would lose messages.
fn ensure_storage(path: &Path) -> Result<(), String> {
    let Some(dir) = path.parent() else {
        return Ok(());
    };
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("Could not create the data folder {}: {e}", dir.display()))?;
    let probe = dir.join(".feather-write-test");
    std::fs::write(&probe, b"ok")
        .map_err(|e| format!("The data folder {} is not writable: {e}", dir.display()))?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

fn load_store(path: &Path) -> Result<Store, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Store::new()),
        Err(e) => return Err(format!("Could not read {}: {e}", path.display())),
    };
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(format!(
            "The message file {} is empty. Restore a backup before starting the hub, so history is not replaced.",
            path.display()
        ));
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        let bad = path.with_extension(format!("corrupt-{}.json", now()));
        let moved = std::fs::rename(path, &bad).is_ok();
        if moved {
            format!(
                "The message file {} was not valid JSON ({e}). It was moved to {} so nothing is overwritten. Restore a backup, then start the hub again.",
                path.display(),
                bad.display()
            )
        } else {
            format!(
                "The message file {} is not valid JSON ({e}) and could not be moved aside. Fix or restore it before starting the hub.",
                path.display()
            )
        }
    })
}

fn save_store(shared: &Shared) {
    let text = {
        let inner = shared.inner.lock().unwrap();
        match serde_json::to_string_pretty(&inner.store) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("feather: could not serialise the store: {e}");
                return;
            }
        }
    };
    if let Some(parent) = shared.data_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = shared.data_path.with_extension("tmp");
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, &shared.data_path)?;
        // Make the rename itself durable, not just the bytes inside the file.
        if let Some(dir) = shared.data_path.parent() {
            if let Ok(handle) = std::fs::File::open(dir) {
                let _ = handle.sync_all();
            }
        }
        Ok(())
    })();
    if let Err(e) = written {
        eprintln!(
            "feather: could not save {}: {e}. The last change is still in memory.",
            shared.data_path.display()
        );
    }
}

struct Request {
    method: String,
    path: String,
    token: Option<String>,
    body: Vec<u8>,
    /// Address reported by the tunnel. Only trusted when the TCP peer is
    /// loopback, which is how the hub listens behind Cloudflare.
    client_ip: Option<String>,
    /// `Range: bytes=...` for media playback. Only one range is supported.
    range: Option<String>,
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    stream.set_read_timeout(Some(Duration::from_secs(6))).ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    }

    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();

    let mut content_length = 0usize;
    let mut token = None;
    let mut client_ip = None;
    let mut range = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if k == "content-length" {
                content_length = v.parse().unwrap_or(0);
            } else if k == "authorization" {
                token = v
                    .strip_prefix("Bearer ")
                    .or_else(|| v.strip_prefix("bearer "))
                    .map(|s| s.trim().to_owned());
            } else if k == "range" {
                range = Some(v.to_owned());
            } else if k == "cf-connecting-ip" || k == "x-forwarded-for" {
                let first = v.split(',').next().unwrap_or("").trim();
                if !first.is_empty() && first.len() <= 45 {
                    client_ip = Some(first.to_owned());
                }
            }
        }
    }
    let body_limit = if path.starts_with("/api/upload") {
        MAX_UPLOAD
    } else {
        512 * 1024
    };
    if content_length > body_limit {
        return None;
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
        if body.len() > body_limit {
            return None;
        }
    }
    body.truncate(content_length);

    Some(Request {
        method,
        path,
        token,
        body,
        client_ip,
        range,
    })
}

fn find_bytes(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn serve_one(mut stream: TcpStream, shared: &Shared, peer: IpAddr) -> std::io::Result<()> {
    let req = match read_request(&mut stream) {
        Some(r) => r,
        None => return Ok(()),
    };
    // Behind the Cloudflare tunnel every TCP peer is loopback, so the real
    // address comes from the header the tunnel sets. Direct callers cannot
    // forge it because their peer is not loopback.
    let peer = client_address(peer, req.client_ip.as_deref());

    let path = req.path.split('?').next().unwrap_or("/").to_owned();
    let query = req.path.split('?').nth(1).unwrap_or("");
    let body_text = String::from_utf8_lossy(&req.body).to_string();
    if req.method == "OPTIONS" {
        return write_response(&mut stream, "204 No Content", "text/plain", b"");
    }

    if req.method == "GET" && path.starts_with("/api/blob/") {
        let (status, ctype, body, extra) =
            api_blob(shared, &path, query, req.range.as_deref());
        return write_response_with(&mut stream, status, ctype, &body, &extra);
    }

    let (status, ctype, body) = match (req.method.as_str(), path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            ("200 OK", "text/html; charset=utf-8", web_index().as_bytes().to_vec())
        }
        ("GET", "/terms") => (
            "200 OK",
            "text/html; charset=utf-8",
            web_terms().as_bytes().to_vec(),
        ),
        ("GET", "/privacy") => (
            "200 OK",
            "text/html; charset=utf-8",
            web_privacy().as_bytes().to_vec(),
        ),
        ("GET", "/mobile.css") => (
            "200 OK",
            "text/css; charset=utf-8",
            web_css().as_bytes().to_vec(),
        ),
        ("GET", "/mobile.js") => (
            "200 OK",
            "application/javascript; charset=utf-8",
            web_js().as_bytes().to_vec(),
        ),
        ("GET", "/manifest.webmanifest") => (
            "200 OK",
            "application/manifest+json; charset=utf-8",
            web_manifest().as_bytes().to_vec(),
        ),
        ("GET", "/sw.js") => (
            "200 OK",
            "application/javascript; charset=utf-8",
            web_sw().as_bytes().to_vec(),
        ),
        ("GET", "/icon.svg") => (
            "200 OK",
            "image/svg+xml",
            web_icon().as_bytes().to_vec(),
        ),
        ("GET", "/favicon.ico") => ("204 No Content", "image/x-icon", Vec::new()),
        ("GET", "/api/health") | ("GET", "/healthz") => api_health(shared),
        ("GET", "/api/state") => api_state(shared, req.token.as_deref()),
        ("GET", "/api/wait") => api_wait(shared, req.token.as_deref(), query_value(query, "rev")),
        ("GET", "/api/messages") => api_messages(
            shared,
            req.token.as_deref(),
            query_value(query, "conv"),
            query_value(query, "before"),
        ),
        ("GET", "/api/search") => {
            api_search(shared, req.token.as_deref(), query_value(query, "q"))
        }
        ("POST", "/api/upload") => {
            api_upload(shared, req.token.as_deref(), query, &req.body)
        }
        ("GET", "/api/push/key") => api_push_key(shared),
        ("POST", "/api/push/subscribe") => {
            api_push_subscribe(shared, req.token.as_deref(), &body_text)
        }
        ("POST", "/api/push/unsubscribe") => {
            api_push_unsubscribe(shared, req.token.as_deref(), &body_text)
        }
        ("POST", "/api/signup") => api_signup(shared, &body_text, &peer),
        ("POST", "/api/login") => api_login(shared, &body_text, &peer),
        ("POST", "/api/logout") => api_logout(shared, req.token.as_deref()),
        ("POST", "/api/message") => api_message(shared, req.token.as_deref(), &body_text),
        ("POST", "/api/read") => api_read(shared, req.token.as_deref(), &body_text),
        ("POST", "/api/typing") => api_typing(shared, req.token.as_deref(), &body_text),
        ("POST", "/api/conversation") => {
            api_conversation(shared, req.token.as_deref(), &body_text)
        }
        ("POST", "/api/react") => api_react(shared, req.token.as_deref(), &body_text),
        ("POST", "/api/lookup") => api_lookup(shared, req.token.as_deref(), &body_text),
        ("POST", "/api/delete-message") => {
            api_delete_message(shared, req.token.as_deref(), &body_text)
        }
        ("POST", "/api/delete-account") => {
            api_delete_account(shared, req.token.as_deref(), &body_text)
        }
        _ => (
            "404 Not Found",
            "application/json",
            br#"{"error":"Not found"}"#.to_vec(),
        ),
    };

    write_response(&mut stream, status, ctype, &body)
}

fn query_value(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == name).then(|| v.to_owned())
    })
}

/// The address a rate limit should charge. A tunnel puts every request on
/// loopback, so only then is the forwarded header believed.
fn client_address(peer: IpAddr, forwarded: Option<&str>) -> String {
    match forwarded {
        Some(ip) if peer.is_loopback() && !ip.trim().is_empty() => ip.trim().to_owned(),
        _ => peer.to_string(),
    }
}

/// Keeps the newest page of one chat. Message ids are monotonic, so the id of
/// the first message to drop marks the cut for the whole chat.
fn trim_conversation(store: &mut Store, conv_id: u64) {
    let ids: Vec<u64> = store
        .msgs
        .iter()
        .filter(|m| m.conv == conv_id)
        .map(|m| m.id)
        .collect();
    if ids.len() > MSG_KEEP_PER_CONV {
        let cutoff = ids[ids.len() - MSG_KEEP_PER_CONV - 1];
        store.msgs.retain(|m| m.conv != conv_id || m.id > cutoff);
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    ctype: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write_response_with(stream, status, ctype, body, &[])
}

fn write_response_with(
    stream: &mut TcpStream,
    status: &str,
    ctype: &str,
    body: &[u8],
    extra: &[(String, String)],
) -> std::io::Result<()> {
    let mut extra_headers = String::new();
    for (name, value) in extra {
        extra_headers.push_str(name);
        extra_headers.push_str(": ");
        extra_headers.push_str(value);
        extra_headers.push_str("\r\n");
    }
    // No wildcard CORS: the phone page is served from this same origin, and
    // the desktop client is not a browser. A stranger's web page should not be
    // able to read a local hub's answers.
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nStrict-Transport-Security: max-age=31536000\r\nContent-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'\r\n{extra_headers}\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn json_ok(body: &str) -> (&'static str, &'static str, Vec<u8>) {
    ("200 OK", "application/json", body.as_bytes().to_vec())
}

fn json_err(message: &str) -> (&'static str, &'static str, Vec<u8>) {
    (
        "400 Bad Request",
        "application/json",
        serde_json::json!({ "error": message })
            .to_string()
            .into_bytes(),
    )
}

fn json_error_value(message: &str) -> Vec<u8> {
    serde_json::json!({ "error": message })
        .to_string()
        .into_bytes()
}

fn auth_user(inner: &mut Inner, token: Option<&str>) -> Option<String> {
    let token = token?;
    // New tokens are stored only as a digest, so a copied data file does not
    // hand over live sessions. The raw lookup keeps older hubs working.
    let key = token_key(token);
    let record = inner
        .store
        .tokens
        .get(&key)
        .or_else(|| inner.store.tokens.get(token))?
        .clone();
    let (user, expired) = match record.split_once(':') {
        Some((user, stamp)) => (
            user.to_owned(),
            stamp.parse::<i64>().map(|t| t < now()).unwrap_or(false),
        ),
        None => (record, false),
    };
    if expired || !inner.store.users.iter().any(|u| u.id == user) {
        inner.store.tokens.remove(&key);
        inner.store.tokens.remove(token);
        return None;
    }
    inner.seen.insert(user.clone(), Instant::now());
    Some(user)
}

/// Drops sessions that are past their date. Called when a session is created,
/// so the token table cannot grow without limit.
fn prune_tokens(store: &mut Store) {
    let deadline = now();
    store.tokens.retain(|_, value| match value.split_once(':') {
        Some((_, stamp)) => stamp.parse::<i64>().map(|t| t > deadline).unwrap_or(true),
        None => true,
    });
}

fn me_of(inner: &Inner, id: &str) -> Option<Me> {
    inner.store.users.iter().find(|u| u.id == id).map(|u| Me {
        id: u.id.clone(),
        name: u.name.clone(),
        color: u.color,
    })
}

fn display_name(inner: &Inner, id: &str) -> String {
    inner
        .store
        .users
        .iter()
        .find(|u| u.id == id)
        .map(|u| u.name.clone())
        .unwrap_or_else(|| "Someone".to_owned())
}

fn build_snapshot(inner: &Inner, me: &str) -> Snapshot {
    let now = Instant::now();
    let my_convs: Vec<Conversation> = inner
        .store
        .convs
        .iter()
        .filter(|c| c.members.iter().any(|m| m == me))
        .cloned()
        .collect();

    // The directory is limited to people this account already shares a chat
    // with. A stranger who joins cannot read the whole member list.
    let mut visible: Vec<String> = vec![me.to_owned()];
    for conv in &my_convs {
        for m in &conv.members {
            if !visible.contains(m) {
                visible.push(m.clone());
            }
        }
    }
    let people: Vec<Person> = inner
        .store
        .users
        .iter()
        .filter(|u| visible.contains(&u.id))
        .map(|u| Person {
            id: u.id.clone(),
            name: u.name.clone(),
            color: u.color,
            online: inner
                .seen
                .get(&u.id)
                .map(|t| now.duration_since(*t).as_secs() < 30)
                .unwrap_or(false),
        })
        .collect();

    let mut convs = Vec::new();
    for conv in &my_convs {
        let mut msgs: Vec<&StoredMessage> = inner
            .store
            .msgs
            .iter()
            .filter(|m| m.conv == conv.id)
            .collect();
        msgs.sort_by_key(|m| m.id);

        // Unread is counted over the whole history, the page only carries the
        // newest window. Older pages come from /api/messages.
        let last_read = conv.last_read.get(me).copied().unwrap_or(0);
        let unread = msgs
            .iter()
            .filter(|m| m.from != me && m.id > last_read)
            .count() as u32;

        let start = msgs.len().saturating_sub(SNAPSHOT_MSGS);
        let has_more = start > 0;

        let members: Vec<Person> = conv
            .members
            .iter()
            .filter_map(|id| people.iter().find(|p| &p.id == id).cloned())
            .collect();

        let title = if conv.group {
            conv.title.clone()
        } else {
            conv.members
                .iter()
                .find(|id| id.as_str() != me)
                .map(|id| display_name(inner, id))
                .unwrap_or_else(|| "Saved notes".to_owned())
        };

        let typing: Vec<String> = inner
            .typing
            .iter()
            .filter(|(k, t)| {
                k.starts_with(&format!("{}:", conv.id))
                    && now_ms() - **t < 4500
                    && !k.ends_with(&format!(":{me}"))
            })
            .map(|(k, _)| {
                let uid = k.split(':').nth(1).unwrap_or("");
                display_name(inner, uid)
            })
            .collect();

        let views: Vec<MsgView> = msgs[start..]
            .iter()
            .map(|m| message_view(inner, conv, m, me))
            .collect();

        convs.push(ConvView {
            id: conv.id,
            title,
            group: conv.group,
            members,
            last_at: views.last().map(|m| m.at).unwrap_or(conv.created),
            unread,
            typing,
            has_more,
            messages: views,
        });
    }
    convs.sort_by(|a, b| b.last_at.cmp(&a.last_at));

    Snapshot {
        rev: inner.store.rev,
        me: me_of(inner, me),
        people,
        convs,
        hub_name: "Feather Hub".to_owned(),
    }
}

fn message_view(inner: &Inner, conv: &Conversation, m: &StoredMessage, me: &str) -> MsgView {
    let reply = m.reply_to.and_then(|rid| {
        inner
            .store
            .msgs
            .iter()
            .find(|r| r.id == rid)
            .map(|r| (display_name(inner, &r.from), r.text.clone()))
    });
    let read = m.from == me
        && conv
            .members
            .iter()
            .all(|id| id == me || conv.last_read.get(id).copied().unwrap_or(0) >= m.id);
    MsgView {
        id: m.id,
        conv: m.conv,
        from: m.from.clone(),
        from_name: display_name(inner, &m.from),
        text: m.text.clone(),
        at: m.at,
        reply_to: m.reply_to,
        reply_name: reply.as_ref().map(|r| r.0.clone()),
        reply_text: reply.as_ref().map(|r| r.1.clone()),
        reactions: m
            .reactions
            .iter()
            .map(|r| ReactionView {
                user: r.user.clone(),
                name: display_name(inner, &r.user),
                emoji: r.emoji.clone(),
            })
            .collect(),
        read,
        blob: m.blob.as_ref().map(|b| {
            let expires = now() + 3600;
            BlobView {
                url: format!(
                    "/api/blob/{}?e={}&s={}",
                    b.id,
                    expires,
                    blob_sign(&inner.blob_secret, &b.id, expires)
                ),
                mime: b.mime.clone(),
                size: b.size,
                name: b.name.clone(),
                thumb_url: m.thumb.as_ref().map(|t| {
                    let expires = now() + 3600;
                    format!(
                        "/api/blob/{}?e={}&s={}",
                        t.id,
                        expires,
                        blob_sign(&inner.blob_secret, &t.id, expires)
                    )
                }),
            }
        }),
    }
}

fn blob_sign(secret: &str, id: &str, expires: i64) -> String {
    hex(&hmac(secret.as_bytes(), format!("{id}:{expires}").as_bytes()))
}

fn blob_path(shared: &Shared, id: &str) -> PathBuf {
    shared
        .data_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("blobs")
        .join(id)
}

// --------------------------------------------------------------- web push
//
// RFC 8291 payload encryption and RFC 8292 VAPID, written against ring so the
// hub keeps its "one small program" shape. No secret of the browser is ever
// sent back to the hub; only the public key and the auth secret are stored.

fn b64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4 + 2) / 3);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    fn value(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a') as u32 + 26,
            b'0'..=b'9' => (c - b'0') as u32 + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        })
    }
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for byte in text.bytes() {
        if byte == b'=' {
            break;
        }
        buffer = (buffer << 6) | value(byte)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    ring::hmac::sign(&key, data).as_ref().to_vec()
}

fn hkdf_expand(prk: &[u8], info: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut block: Vec<u8> = Vec::new();
    let mut counter = 1u8;
    while out.len() < len {
        let mut message = block.clone();
        message.extend_from_slice(info);
        message.push(counter);
        block = hmac(prk, &message);
        out.extend_from_slice(&block);
        counter = counter.saturating_add(1);
    }
    out.truncate(len);
    out
}

/// Creates the hub's VAPID signing key once and keeps it in the data file.
fn ensure_vapid(store: &mut Store) -> Result<(Vec<u8>, String), String> {
    if !store.vapid_private.is_empty() && !store.vapid_public.is_empty() {
        if let Some(pkcs8) = b64url_decode(&store.vapid_private) {
            return Ok((pkcs8, store.vapid_public.clone()));
        }
    }
    let rng = ring::rand::SystemRandom::new();
    let document = ring::signature::EcdsaKeyPair::generate_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &rng,
    )
    .map_err(|_| "Could not create a push signing key.".to_owned())?;
    let pkcs8 = document.as_ref().to_vec();
    let pair = ring::signature::EcdsaKeyPair::from_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &pkcs8,
        &rng,
    )
    .map_err(|_| "Could not load the new push signing key.".to_owned())?;
    let public = b64url(pair.public_key().as_ref());
    store.vapid_private = b64url(&pkcs8);
    store.vapid_public = public.clone();
    Ok((pkcs8, public))
}

fn vapid_subject() -> String {
    std::env::var("FEATHER_VAPID_SUBJECT")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "mailto:feather@localhost".to_owned())
}

/// `Authorization: vapid t=<jwt>,k=<public key>` for one push service origin.
fn vapid_authorization(
    pkcs8: &[u8],
    public_key: &str,
    audience: &str,
) -> Option<String> {
    let header = serde_json::json!({ "typ": "JWT", "alg": "ES256" });
    let claims = serde_json::json!({
        "aud": audience,
        "exp": now() + 12 * 60 * 60,
        "sub": vapid_subject(),
    });
    let signing_input = format!(
        "{}.{}",
        b64url(header.to_string().as_bytes()),
        b64url(claims.to_string().as_bytes())
    );
    let rng = ring::rand::SystemRandom::new();
    let pair = ring::signature::EcdsaKeyPair::from_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        pkcs8,
        &rng,
    )
    .ok()?;
    let signature = pair.sign(&rng, signing_input.as_bytes()).ok()?;
    let token = format!("{signing_input}.{}", b64url(signature.as_ref()));
    Some(format!("vapid t={token},k={public_key}"))
}

/// RFC 8291 / RFC 8188 single-record body: salt, record size, key id,
/// AES-128-GCM ciphertext.
fn encrypt_push(
    payload: &[u8],
    p256dh: &str,
    auth_secret: &str,
) -> Result<Vec<u8>, String> {
    let user_public = b64url_decode(p256dh).ok_or_else(|| "Bad push key.".to_owned())?;
    let auth = b64url_decode(auth_secret).ok_or_else(|| "Bad push secret.".to_owned())?;
    if user_public.len() != 65 || auth.is_empty() {
        return Err("Bad push keys.".to_owned());
    }
    let rng = ring::rand::SystemRandom::new();
    let ephemeral = ring::agreement::EphemeralPrivateKey::generate(
        &ring::agreement::ECDH_P256,
        &rng,
    )
    .map_err(|_| "Could not create a push key.".to_owned())?;
    let our_public = ephemeral
        .compute_public_key()
        .map_err(|_| "Could not create a push key.".to_owned())?;
    let peer = ring::agreement::UnparsedPublicKey::new(
        &ring::agreement::ECDH_P256,
        &user_public,
    );
    let shared = ring::agreement::agree_ephemeral(ephemeral, &peer, |secret| secret.to_vec())
        .map_err(|_| "Could not agree a push secret.".to_owned())?;

    let mut key_info = b"WebPush: info\x00".to_vec();
    key_info.extend_from_slice(&user_public);
    key_info.extend_from_slice(our_public.as_ref());

    let prk_key = hmac(&auth, &shared);
    let ikm = hkdf_expand(&prk_key, &key_info, 32);

    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|_| "No randomness for push.".to_owned())?;
    let prk = hmac(&salt, &ikm);
    let cek = hkdf_expand(&prk, b"Content-Encoding: aes128gcm\x00", 16);
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&hkdf_expand(&prk, b"Content-Encoding: nonce\x00", 12));

    let mut plain = payload.to_vec();
    plain.push(0x02);
    let unbound = ring::aead::UnboundKey::new(&ring::aead::AES_128_GCM, &cek)
        .map_err(|_| "Could not set up push encryption.".to_owned())?;
    let key = ring::aead::LessSafeKey::new(unbound);
    key.seal_in_place_append_tag(
        ring::aead::Nonce::assume_unique_for_key(nonce),
        ring::aead::Aad::empty(),
        &mut plain,
    )
    .map_err(|_| "Could not encrypt the push message.".to_owned())?;

    let mut body = Vec::with_capacity(16 + 4 + 1 + 65 + plain.len());
    body.extend_from_slice(&salt);
    body.extend_from_slice(&4096u32.to_be_bytes());
    body.push(our_public.as_ref().len() as u8);
    body.extend_from_slice(our_public.as_ref());
    body.extend_from_slice(&plain);
    Ok(body)
}

/// A minimal HTTPS POST, because a push request carries a binary body and its
/// own headers. The TLS path is the same one the desktop client already uses.
fn post_push(endpoint: &str, headers: &[(String, String)], body: &[u8]) -> Result<u16, String> {
    let rest = endpoint
        .strip_prefix("https://")
        .ok_or_else(|| "Push endpoints must be https.".to_owned())?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let ep = endpoint_of(&format!("https://{authority}"))?;
    let addr = (ep.host.as_str(), ep.port)
        .to_socket_addrs()
        .map_err(|_| "Bad push endpoint host.".to_owned())?
        .next()
        .ok_or_else(|| "Bad push endpoint host.".to_owned())?;
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
        .map_err(|e| format!("push connect: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let mut request = Vec::new();
    request.extend_from_slice(
        format!(
            "POST {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        )
        .as_bytes(),
    );
    for (name, value) in headers {
        request.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    request.extend_from_slice(b"\r\n");
    request.extend_from_slice(body);

    let raw = tls_exchange(stream, &request, &ep.host)?;
    let head = String::from_utf8_lossy(&raw);
    Ok(head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0))
}

fn push_worker(shared: Arc<Shared>, jobs: std::sync::mpsc::Receiver<PushJob>) {
    while let Ok(job) = jobs.recv() {
        let (keys, subscriptions) = {
            let mut inner = shared.inner.lock().unwrap();
            let keys = ensure_vapid(&mut inner.store).ok();
            let mut subscriptions = Vec::new();
            if let Some(conv) = inner.store.convs.iter().find(|c| c.id == job.conv) {
                for member in &conv.members {
                    if member == &job.from {
                        continue;
                    }
                    subscriptions.extend(
                        inner
                            .store
                            .push_subs
                            .iter()
                            .filter(|s| &s.user == member)
                            .cloned(),
                    );
                }
            }
            (keys, subscriptions)
        };
        let Some((pkcs8, public_key)) = keys else {
            continue;
        };
        for sub in subscriptions {
            let rest = match sub.endpoint.strip_prefix("https://") {
                Some(r) => r,
                None => continue,
            };
            let audience = match rest.find('/') {
                Some(i) => format!("https://{}", &rest[..i]),
                None => format!("https://{rest}"),
            };
            let body_text: String = job.text.chars().take(120).collect();
            let payload = serde_json::json!({
                "title": job.from_name,
                "body": body_text,
                "conv": job.conv,
                "tag": format!("feather-{}", job.conv),
            })
            .to_string();
            let Ok(encrypted) = encrypt_push(payload.as_bytes(), &sub.p256dh, &sub.auth) else {
                continue;
            };
            let Some(authorization) = vapid_authorization(&pkcs8, &public_key, &audience) else {
                continue;
            };
            let headers = vec![
                ("Content-Type".to_owned(), "application/octet-stream".to_owned()),
                ("Content-Encoding".to_owned(), "aes128gcm".to_owned()),
                ("TTL".to_owned(), PUSH_TTL.to_string()),
                ("Urgency".to_owned(), "normal".to_owned()),
                ("Authorization".to_owned(), authorization),
            ];
            match post_push(&sub.endpoint, &headers, &encrypted) {
                Ok(code) if (200..300).contains(&code) => {}
                Ok(404) | Ok(410) => {
                    let mut inner = shared.inner.lock().unwrap();
                    inner.store.push_subs.retain(|s| s.endpoint != sub.endpoint);
                    drop(inner);
                    save_store(&shared);
                }
                Ok(code) => eprintln!("feather: push endpoint answered {code}"),
                Err(e) => eprintln!("feather: push failed: {e}"),
            }
        }
    }
}

fn api_push_key(shared: &Shared) -> (&'static str, &'static str, Vec<u8>) {
    let mut inner = shared.inner.lock().unwrap();
    let key = match ensure_vapid(&mut inner.store) {
        Ok((_, public)) => public,
        Err(e) => return json_err(&e),
    };
    drop(inner);
    save_store(shared);
    json_ok(&serde_json::json!({ "key": key }).to_string())
}

#[derive(Deserialize)]
struct PushSubReq {
    endpoint: String,
    p256dh: String,
    auth: String,
}

fn api_push_subscribe(
    shared: &Shared,
    token: Option<&str>,
    body: &str,
) -> (&'static str, &'static str, Vec<u8>) {
    let req: PushSubReq = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(_) => return json_err("That subscription did not look right."),
    };
    if !req.endpoint.starts_with("https://") || req.endpoint.len() > 1000 {
        return json_err("Push endpoints must be https.");
    }
    if req.p256dh.chars().count() > 200 || req.auth.chars().count() > 100 {
        return json_err("That subscription did not look right.");
    }
    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => return json_err("Please sign in again."),
    };
    if let Err(e) = ensure_vapid(&mut inner.store) {
        return json_err(&e);
    }
    inner
        .store
        .push_subs
        .retain(|s| !(s.user == me && s.endpoint == req.endpoint));
    while inner.store.push_subs.iter().filter(|s| s.user == me).count() >= PUSH_SUBS_PER_USER {
        let oldest = inner
            .store
            .push_subs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.user == me)
            .min_by_key(|(_, s)| s.created)
            .map(|(i, _)| i);
        match oldest {
            Some(i) => {
                inner.store.push_subs.remove(i);
            }
            None => break,
        }
    }
    inner.store.push_subs.push(PushSub {
        user: me,
        endpoint: req.endpoint,
        p256dh: req.p256dh,
        auth: req.auth,
        created: now(),
    });
    inner.store.rev += 1;
    drop(inner);
    save_store(shared);
    json_ok(r#"{"ok":true}"#)
}

fn api_push_unsubscribe(
    shared: &Shared,
    token: Option<&str>,
    body: &str,
) -> (&'static str, &'static str, Vec<u8>) {
    #[derive(Deserialize)]
    struct EndpointReq {
        endpoint: String,
    }
    let Ok(req) = serde_json::from_str::<EndpointReq>(body) else {
        return json_err("No endpoint given.");
    };
    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => return json_err("Please sign in again."),
    };
    inner
        .store
        .push_subs
        .retain(|s| !(s.user == me && s.endpoint == req.endpoint));
    drop(inner);
    save_store(shared);
    json_ok(r#"{"ok":true}"#)
}

// ------------------------------------------------------------------ blobs

fn allowed_blob_mime(mime: &str) -> bool {
    matches!(
        mime,
        "image/jpeg"
            | "image/png"
            | "image/webp"
            | "image/gif"
            | "audio/webm"
            | "audio/ogg"
            | "audio/mpeg"
            | "audio/mp4"
            | "video/mp4"
            | "video/webm"
    )
}

/// Trust the bytes, not the extension. A file that claims to be a PNG but is
/// not one never reaches the blob folder.
fn blob_magic_ok(mime: &str, body: &[u8]) -> bool {
    match mime {
        "image/jpeg" => body.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/png" => body.starts_with(&[0x89, b'P', b'N', b'G']),
        "image/webp" => {
            body.len() > 12 && &body[0..4] == b"RIFF" && &body[8..12] == b"WEBP"
        }
        "image/gif" => body.starts_with(b"GIF8"),
        "audio/webm" | "video/webm" => body.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]),
        "audio/ogg" => body.starts_with(b"OggS"),
        "audio/mpeg" => {
            body.starts_with(&[0xFF, 0xF1])
                || body.starts_with(&[0xFF, 0xFB])
                || body.starts_with(b"ID3")
        }
        "audio/mp4" | "video/mp4" => body.len() > 12 && &body[4..8] == b"ftyp",
        _ => false,
    }
}

/// Phones put GPS and device data in JPEG APP1/APP2 segments. Drop them before
/// the file is stored, so a photo does not leak where it was taken. If the
/// structure is not understood, keep the original bytes rather than corrupt it.
fn strip_jpeg_metadata(bytes: &[u8]) -> Vec<u8> {
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return bytes.to_vec();
    }
    let mut out = vec![0xFF, 0xD8];
    let mut i = 2usize;
    while i + 4 <= bytes.len() {
        if bytes[i] != 0xFF {
            return bytes.to_vec();
        }
        let marker = bytes[i + 1];
        if marker == 0xDA {
            out.extend_from_slice(&bytes[i..]);
            return out;
        }
        let length = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
        if length < 2 || i + 2 + length > bytes.len() {
            return bytes.to_vec();
        }
        if !(0xE1..=0xEF).contains(&marker) {
            out.extend_from_slice(&bytes[i..i + 2 + length]);
        }
        i += 2 + length;
    }
    bytes.to_vec()
}

/// PNG text/EXIF/time chunks are metadata, not pixels. Drop them so a photo
/// cannot carry a location or a device name. Unknown structure means the file
/// is left alone rather than damaged.
fn strip_png_metadata(bytes: &[u8]) -> Vec<u8> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if !bytes.starts_with(&SIGNATURE) {
        return bytes.to_vec();
    }
    let mut out = SIGNATURE.to_vec();
    let mut i = 8usize;
    while i + 12 <= bytes.len() {
        let length = u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
        if i + 12 + length > bytes.len() {
            return bytes.to_vec();
        }
        let kind = &bytes[i + 4..i + 8];
        let drop = matches!(kind, b"eXIf" | b"tEXt" | b"iTXt" | b"zTXt" | b"tIME");
        if !drop {
            out.extend_from_slice(&bytes[i..i + 12 + length]);
        }
        i += 12 + length;
        if kind == b"IEND" {
            return out;
        }
    }
    bytes.to_vec()
}

/// WebP keeps EXIF and XMP in their own chunks. Rebuild the RIFF container
/// without them.
fn strip_webp_metadata(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return bytes.to_vec();
    }
    let mut body: Vec<u8> = Vec::new();
    let mut i = 12usize;
    while i + 8 <= bytes.len() {
        let length = u32::from_le_bytes(bytes[i + 4..i + 8].try_into().unwrap()) as usize;
        let padded = length + (length & 1);
        if i + 8 + padded > bytes.len() {
            return bytes.to_vec();
        }
        let kind = &bytes[i..i + 4];
        if kind != b"EXIF" && kind != b"XMP " {
            body.extend_from_slice(&bytes[i..i + 8 + padded]);
        }
        i += 8 + padded;
    }
    if body.is_empty() {
        return bytes.to_vec();
    }
    let mut out = Vec::with_capacity(body.len() + 12);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(&body);
    out
}

fn dead_blobs(store: &Store) -> Vec<String> {
    use std::collections::HashSet;
    let referenced: HashSet<&str> = store
        .msgs
        .iter()
        .flat_map(|m| [m.blob.as_ref(), m.thumb.as_ref()])
        .filter_map(|b| b.map(|b| b.id.as_str()))
        .collect();
    store
        .blobs
        .iter()
        .filter(|b| !referenced.contains(b.id.as_str()))
        .map(|b| b.id.clone())
        .collect()
}

fn forget_dead_blobs(store: &mut Store) -> Vec<String> {
    let dead = dead_blobs(store);
    if !dead.is_empty() {
        store.blobs.retain(|b| !dead.contains(&b.id));
    }
    dead
}

fn remove_blob_files(shared: &Shared, ids: &[String]) {
    for id in ids {
        let _ = std::fs::remove_file(blob_path(shared, id));
    }
}

fn api_upload(
    shared: &Shared,
    token: Option<&str>,
    query: &str,
    body: &[u8],
) -> (&'static str, &'static str, Vec<u8>) {
    let mime = query_value(query, "mime").unwrap_or_default().to_lowercase();
    let name: String = url_decode(&query_value(query, "name").unwrap_or_default())
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    if !allowed_blob_mime(&mime) {
        return json_err("Only photos, voice notes and short videos are allowed.");
    }
    if body.is_empty() || body.len() > MAX_UPLOAD {
        return json_err("That file is empty or larger than 4 MB.");
    }
    if !blob_magic_ok(&mime, body) {
        return json_err("Those bytes are not the file type they claim to be.");
    }
    let stored = match mime.as_str() {
        "image/jpeg" => strip_jpeg_metadata(body),
        "image/png" => strip_png_metadata(body),
        "image/webp" => strip_webp_metadata(body),
        _ => body.to_vec(),
    };
    let id = hex(&Sha256::digest(&stored));
    let mut inner = shared.inner.lock().unwrap();
    if auth_user(&mut inner, token).is_none() {
        return json_err("Please sign in again.");
    }
    let existing = inner.store.blobs.iter().find(|b| b.id == id).cloned();
    let total: u64 = inner.store.blobs.iter().map(|b| b.size).sum();
    if existing.is_none() && total + stored.len() as u64 > MAX_BLOB_BYTES {
        return json_err("The space is out of room for files. Delete some media first.");
    }
    if existing.is_none() {
        inner.store.blobs.push(BlobMeta {
            id: id.clone(),
            mime: mime.clone(),
            size: stored.len() as u64,
            created: now(),
        });
        inner.store.rev += 1;
    }
    drop(inner);

    if existing.is_none() {
        let path = blob_path(shared, &id);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let written = (|| -> std::io::Result<()> {
            let mut file = std::fs::File::create(&path)?;
            file.write_all(&stored)?;
            file.sync_all()
        })();
        if let Err(e) = written {
            eprintln!("feather: could not store a file: {e}");
            return json_err("Could not store that file.");
        }
    }
    save_store(shared);
    let reply = serde_json::json!({
        "blob": { "id": id, "mime": mime, "size": stored.len(), "name": name }
    });
    json_ok(&reply.to_string())
}

fn api_blob(
    shared: &Shared,
    path: &str,
    query: &str,
    range: Option<&str>,
) -> (&'static str, &'static str, Vec<u8>, Vec<(String, String)>) {
    let ranges = vec![("Accept-Ranges".to_owned(), "bytes".to_owned())];
    let id = path.trim_start_matches("/api/blob/");
    if id.len() != 64 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return ("404 Not Found", "application/json", br#"{"error":"Not found"}"#.to_vec(), ranges);
    }
    let expires: i64 = match query_value(query, "e").and_then(|v| v.parse().ok()) {
        Some(v) => v,
        None => return ("403 Forbidden", "text/plain", b"Bad link".to_vec(), ranges),
    };
    let signature = query_value(query, "s").unwrap_or_default();
    let (secret, meta) = {
        let inner = shared.inner.lock().unwrap();
        (
            inner.blob_secret.clone(),
            inner.store.blobs.iter().find(|b| b.id == id).cloned(),
        )
    };
    if expires < now() {
        return ("403 Forbidden", "text/plain", b"Link expired".to_vec(), ranges);
    }
    let want = blob_sign(&secret, id, expires);
    if !same_bytes(want.as_bytes(), signature.as_bytes()) {
        return ("403 Forbidden", "text/plain", b"Bad link".to_vec(), ranges);
    }
    let Some(meta) = meta else {
        return ("404 Not Found", "application/json", br#"{"error":"Not found"}"#.to_vec(), ranges);
    };
    let bytes = match std::fs::read(blob_path(shared, id)) {
        Ok(b) => b,
        Err(_) => {
            return ("404 Not Found", "application/json", br#"{"error":"Not found"}"#.to_vec(), ranges)
        }
    };
    let ctype = blob_mime_static(&meta.mime);
    let total = bytes.len();
    let Some(spec) = range.and_then(|value| value.strip_prefix("bytes=")) else {
        return ("200 OK", ctype, bytes, ranges);
    };
    if spec.contains(',') {
        return ("200 OK", ctype, bytes, ranges);
    }
    let (start, end) = match spec.split_once('-') {
        Some((a, b)) if a.is_empty() => {
            let tail: usize = b.trim().parse().unwrap_or(0);
            (total.saturating_sub(tail), total.saturating_sub(1))
        }
        Some((a, b)) => {
            let start: usize = a.trim().parse().unwrap_or(0);
            let end = if b.trim().is_empty() {
                total.saturating_sub(1)
            } else {
                b.trim()
                    .parse::<usize>()
                    .unwrap_or(total.saturating_sub(1))
                    .min(total.saturating_sub(1))
            };
            (start, end)
        }
        None => return ("200 OK", ctype, bytes, ranges),
    };
    if start >= total || start > end {
        let mut extra = ranges;
        extra.push(("Content-Range".to_owned(), format!("bytes */{total}")));
        return ("416 Range Not Satisfiable", ctype, Vec::new(), extra);
    }
    let slice = bytes[start..=end].to_vec();
    let mut extra = ranges;
    extra.push((
        "Content-Range".to_owned(),
        format!("bytes {start}-{end}/{total}"),
    ));
    ("206 Partial Content", ctype, slice, extra)
}

fn blob_mime_static(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "image/jpeg",
        "image/png" => "image/png",
        "image/webp" => "image/webp",
        "image/gif" => "image/gif",
        "audio/webm" => "audio/webm",
        "audio/ogg" => "audio/ogg",
        "audio/mpeg" => "audio/mpeg",
        "audio/mp4" => "audio/mp4",
        "video/mp4" => "video/mp4",
        "video/webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

fn api_health(shared: &Shared) -> (&'static str, &'static str, Vec<u8>) {


    let inner = shared.inner.lock().unwrap();
    let body = serde_json::json!({
        "ok": true,
        "name": "Feather Hub",
        "version": VERSION,
        "uptime_seconds": shared.started.elapsed().as_secs(),
        "users": inner.store.users.len(),
        "chats": inner.store.convs.len(),
        "messages": inner.store.msgs.len(),
        "signup": if shared.signup_open { "open" } else { "closed" }
    });
    json_ok(&body.to_string())
}

fn api_state(shared: &Shared, token: Option<&str>) -> (&'static str, &'static str, Vec<u8>) {
    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => {
            return (
                "401 Unauthorized",
                "application/json",
                json_error_value("Please sign in again."),
            )
        }
    };
    let snap = build_snapshot(&inner, &me);
    let body = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_owned());
    json_ok(&body)
}

/// Long poll: answer as soon as the store changes, or with 204 after a quiet
/// spell. Replaces the old 1.6 second full snapshot poll, so a message shows
/// up immediately and an idle client costs one request per 25 seconds.
fn api_wait(
    shared: &Shared,
    token: Option<&str>,
    rev: Option<String>,
) -> (&'static str, &'static str, Vec<u8>) {
    let seen_rev = rev.and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    {
        let mut inner = shared.inner.lock().unwrap();
        if auth_user(&mut inner, token).is_none() {
            return (
                "401 Unauthorized",
                "application/json",
                json_error_value("Please sign in again."),
            );
        }
    }
    let deadline = Instant::now() + LONG_POLL;
    loop {
        {
            let mut inner = shared.inner.lock().unwrap();
            if inner.store.rev > seen_rev {
                let me = match auth_user(&mut inner, token) {
                    Some(m) => m,
                    None => {
                        return (
                            "401 Unauthorized",
                            "application/json",
                            json_error_value("Please sign in again."),
                        )
                    }
                };
                let snap = build_snapshot(&inner, &me);
                let body = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_owned());
                return json_ok(&body);
            }
        }
        if Instant::now() >= deadline {
            return ("204 No Content", "text/plain", Vec::new());
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

/// One older page of a conversation, for the "load earlier" button.
fn api_messages(
    shared: &Shared,
    token: Option<&str>,
    conv: Option<String>,
    before: Option<String>,
) -> (&'static str, &'static str, Vec<u8>) {
    let conv_id: u64 = match conv.and_then(|v| v.parse().ok()) {
        Some(id) => id,
        None => return json_err("No chat given."),
    };
    let before_id: u64 = before.and_then(|v| v.parse().ok()).unwrap_or(u64::MAX);
    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => return json_err("Please sign in again."),
    };
    let conversation = match inner
        .store
        .convs
        .iter()
        .find(|c| c.id == conv_id && c.members.contains(&me))
    {
        Some(c) => c.clone(),
        None => return json_err("That chat isn't available."),
    };
    let mut msgs: Vec<&StoredMessage> = inner
        .store
        .msgs
        .iter()
        .filter(|m| m.conv == conv_id && m.id < before_id)
        .collect();
    msgs.sort_by_key(|m| m.id);
    let has_more = msgs.len() > SNAPSHOT_MSGS;
    let start = msgs.len().saturating_sub(SNAPSHOT_MSGS);
    let views: Vec<MsgView> = msgs[start..]
        .iter()
        .map(|m| message_view(&inner, &conversation, m, &me))
        .collect();
    let body = serde_json::json!({ "messages": views, "has_more": has_more });
    json_ok(&body.to_string())
}

fn url_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

/// Search across the whole history the account can see, not just the page the
/// phone happens to hold.
fn api_search(
    shared: &Shared,
    token: Option<&str>,
    q: Option<String>,
) -> (&'static str, &'static str, Vec<u8>) {
    let needle = url_decode(&q.unwrap_or_default()).trim().to_lowercase();
    if needle.chars().count() < 2 {
        return json_err("Type at least 2 letters to search.");
    }
    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => return json_err("Please sign in again."),
    };
    let my_convs: Vec<Conversation> = inner
        .store
        .convs
        .iter()
        .filter(|c| c.members.contains(&me))
        .cloned()
        .collect();
    let mut hits: Vec<serde_json::Value> = Vec::new();
    for m in inner.store.msgs.iter().rev() {
        if hits.len() >= 50 {
            break;
        }
        let Some(conv) = my_convs.iter().find(|c| c.id == m.conv) else {
            continue;
        };
        if !m.text.to_lowercase().contains(&needle) {
            continue;
        }
        let title = if conv.group {
            conv.title.clone()
        } else {
            conv.members
                .iter()
                .find(|id| id.as_str() != me)
                .map(|id| display_name(&inner, id))
                .unwrap_or_else(|| "Saved notes".to_owned())
        };
        hits.push(serde_json::json!({
            "conv": conv.id,
            "title": title,
            "from": m.from,
            "from_name": display_name(&inner, &m.from),
            "text": m.text,
            "at": m.at,
        }));
    }
    let body = serde_json::json!({ "results": hits });
    json_ok(&body.to_string())
}

fn api_logout(shared: &Shared, token: Option<&str>) -> (&'static str, &'static str, Vec<u8>) {
    if let Some(token) = token {
        {
            let mut inner = shared.inner.lock().unwrap();
            inner.store.tokens.remove(&token_key(token));
            inner.store.tokens.remove(token);
        }
        save_store(shared);
    }
    json_ok(r#"{"ok":true}"#)
}

#[derive(Deserialize)]
struct LookupReq {
    name: String,
}

/// Exact-name lookup, so a new chat can start without handing every account
/// to every member.
fn api_lookup(
    shared: &Shared,
    token: Option<&str>,
    body: &str,
) -> (&'static str, &'static str, Vec<u8>) {
    let req: LookupReq = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(_) => return json_err("Type a name to look for."),
    };
    let name = clean_name(&req.name);
    if name.len() < 2 {
        return json_err("Type at least 2 letters of the name.");
    }
    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => return json_err("Please sign in again."),
    };
    let found: Vec<Person> = inner
        .store
        .users
        .iter()
        .filter(|u| u.id != me && u.name.to_lowercase().contains(&name.to_lowercase()))
        .take(5)
        .map(|u| Person {
            id: u.id.clone(),
            name: u.name.clone(),
            color: u.color,
            online: inner
                .seen
                .get(&u.id)
                .map(|t| t.elapsed().as_secs() < 30)
                .unwrap_or(false),
        })
        .collect();
    let body = serde_json::json!({ "people": found });
    json_ok(&body.to_string())
}

#[derive(Deserialize)]
struct Creds {
    name: String,
    pin: String,
    #[serde(default)]
    invite: String,
}

/// A session token must be unguessable: 32 random bytes from the OS, stored
/// only as a digest. The old "user-time-counter" format was predictable.
fn new_token(store: &mut Store, user: &str) -> Option<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    store.next_id += 1;
    let token = hex(&bytes);
    store
        .tokens
        .insert(token_key(&token), format!("{user}:{}", now() + TOKEN_TTL));
    Some(token)
}

/// A PIN is the only password this app has, so a four-character one is not
/// enough: six is the floor, and repeated characters are refused.
fn pin_problem(pin: &str) -> Option<&'static str> {
    if pin.chars().count() < PIN_MIN {
        return Some("Your PIN needs at least 6 characters.");
    }
    let first = pin.chars().next();
    if pin.chars().all(|c| Some(c) == first) {
        return Some("Pick a PIN that is not one character repeated.");
    }
    None
}

fn api_signup(shared: &Shared, body: &str, peer: &str) -> (&'static str, &'static str, Vec<u8>) {
    let creds: Creds = match serde_json::from_str(body) {
        Ok(c) => c,
        Err(_) => return json_err("That didn't look like a name and PIN."),
    };
    let name = clean_name(&creds.name);
    let pin = creds.pin.trim().to_owned();
    if name.len() < 2 {
        return json_err("Pick a name with at least 2 letters.");
    }
    if let Some(problem) = pin_problem(&pin) {
        return json_err(problem);
    }
    if !shared.invite.is_empty() && creds.invite.trim() != shared.invite {
        return json_err("This space needs an invite code. Ask the host for the link.");
    }

    let mut inner = shared.inner.lock().unwrap();
    if too_many_fails(&inner, peer) {
        return (
            "429 Too Many Requests",
            "application/json",
            json_error_value("Too many tries. Wait ten minutes and try again."),
        );
    }
    if !rate_allowed(
        &mut inner.signup_rate,
        peer,
        SIGNUPS_PER_HOUR,
        Duration::from_secs(3600),
    ) {
        return (
            "429 Too Many Requests",
            "application/json",
            json_error_value("Too many new accounts from this address. Try again later."),
        );
    }
    if !shared.signup_open && !inner.store.users.is_empty() {
        return json_err("This space isn't taking new accounts. Ask the host.");
    }
    if inner
        .store
        .users
        .iter()
        .any(|u| u.name.eq_ignore_ascii_case(&name))
    {
        return json_err("That name is taken. Try signing in instead.");
    }

    let id = format!("u{}", inner.store.next_id);
    inner.store.next_id += 1;
    let color = color_for(inner.store.users.len());
    let user = User {
        id: id.clone(),
        name: name.clone(),
        pin: pin_record(&name, &pin),
        color,
        created: now(),
    };
    inner.store.users.push(user);
    let token = match new_token(&mut inner.store, &id) {
        Some(t) => t,
        None => return json_err("Could not create a session. Try again."),
    };
    clear_fails(&mut inner, peer);
    inner.store.rev += 1;
    let reply = serde_json::json!({
        "token": token,
        "me": { "id": id, "name": name, "color": color }
    });
    drop(inner);
    save_store(shared);
    json_ok(&reply.to_string())
}

fn api_login(shared: &Shared, body: &str, peer: &str) -> (&'static str, &'static str, Vec<u8>) {
    let creds: Creds = match serde_json::from_str(body) {
        Ok(c) => c,
        Err(_) => return json_err("That didn't look like a name and PIN."),
    };
    let name = clean_name(&creds.name);
    let pin = creds.pin.trim().to_owned();

    let mut inner = shared.inner.lock().unwrap();
    if too_many_fails(&inner, peer) || too_many_name_fails(&inner, &name) {
        return (
            "429 Too Many Requests",
            "application/json",
            json_error_value("Too many tries. Wait ten minutes and try again."),
        );
    }
    let found = inner
        .store
        .users
        .iter()
        .find(|u| u.name.eq_ignore_ascii_case(&name))
        .cloned();
    let mut user = match found {
        Some(u) if pin_matches(&u.pin, &u.name, &pin) => u,
        _ => {
            note_fail(&mut inner, peer);
            note_name_fail(&mut inner, &name);
            return json_err("That name and PIN didn't match.");
        }
    };
    clear_fails(&mut inner, peer);
    clear_name_fails(&mut inner, &name);

    // Quietly move an old, weak PIN record to the modern one.
    let upgraded = !user.pin.starts_with("s2$");
    if upgraded {
        let fresh = pin_record(&user.name, &pin);
        if let Some(stored) = inner.store.users.iter_mut().find(|u| u.id == user.id) {
            stored.pin = fresh.clone();
        }
        user.pin = fresh;
    }

    let token = match new_token(&mut inner.store, &user.id) {
        Some(t) => t,
        None => return json_err("Could not create a session. Try again."),
    };
    prune_tokens(&mut inner.store);
    inner.seen.insert(user.id.clone(), Instant::now());
    let reply = serde_json::json!({
        "token": token,
        "me": { "id": user.id, "name": user.name, "color": user.color }
    });
    drop(inner);
    save_store(shared);
    json_ok(&reply.to_string())
}

#[derive(Deserialize)]
struct SendReq {
    conv: u64,
    text: String,
    #[serde(default)]
    reply_to: Option<u64>,
    #[serde(default)]
    blob: Option<BlobRef>,
    #[serde(default)]
    thumb: Option<BlobRef>,
}

fn api_message(shared: &Shared, token: Option<&str>, body: &str) -> (&'static str, &'static str, Vec<u8>) {
    let req: SendReq = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(_) => return json_err("The message was empty."),
    };
    let text = req.text.trim().to_owned();
    if text.is_empty() && req.blob.is_none() {
        return json_err("Write something first.");
    }
    if text.len() > 4000 {
        return json_err("That message is too long.");
    }

    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => return json_err("Please sign in again."),
    };
    if !message_allowed(&mut inner, &me) {
        return (
            "429 Too Many Requests",
            "application/json",
            json_error_value("Slow down: one message per second, 30 per minute."),
        );
    }
    let conv = match inner.store.convs.iter().find(|c| c.id == req.conv) {
        Some(c) if c.members.contains(&me) => c.clone(),
        _ => return json_err("That chat isn't available."),
    };

    let blob = match &req.blob {
        Some(b) => {
            let known = inner.store.blobs.iter().any(|m| m.id == b.id);
            if !known || !allowed_blob_mime(&b.mime) {
                return json_err("That attachment is not available.");
            }
            Some(b.clone())
        }
        None => None,
    };
    let thumb = match &req.thumb {
        Some(t) => {
            let known = inner.store.blobs.iter().any(|m| m.id == t.id);
            if !known || !t.mime.starts_with("image/") {
                return json_err("That thumbnail is not available.");
            }
            Some(t.clone())
        }
        None => None,
    };
    let label = match blob.as_ref().map(|b| b.mime.as_str()) {
        Some(m) if m.starts_with("image/") => "[photo]",
        Some(m) if m.starts_with("audio/") => "[voice note]",
        Some(m) if m.starts_with("video/") => "[video]",
        _ => "",
    };
    let preview: String = if text.is_empty() {
        label.to_owned()
    } else {
        text.chars().take(120).collect()
    };
    let from_name = display_name(&inner, &me);
    let id = inner.store.next_msg;
    inner.store.next_msg += 1;
    inner.store.msgs.push(StoredMessage {
        id,
        conv: conv.id,
        from: me.clone(),
        text,
        at: now(),
        reply_to: req.reply_to,
        reactions: Vec::new(),
        blob,
        thumb,
    });
    // Keep the newest page per chat. The old global cap let one busy chat
    // push another chat's history out.
    trim_conversation(&mut inner.store, conv.id);
    let dead = forget_dead_blobs(&mut inner.store);
    if let Some(c) = inner.store.convs.iter_mut().find(|c| c.id == conv.id) {
        c.last_read.insert(me.clone(), id);
    }
    inner.store.rev += 1;
    drop(inner);
    save_store(shared);
    remove_blob_files(shared, &dead);
    let _ = shared.push_tx.send(PushJob {
        conv: conv.id,
        from: me,
        from_name,
        text: preview,
    });
    json_ok(r#"{"ok":true}"#)
}

#[derive(Deserialize)]
struct ConvReq {
    #[serde(default)]
    members: Vec<String>,
    #[serde(default)]
    title: String,
}

fn api_conversation(
    shared: &Shared,
    token: Option<&str>,
    body: &str,
) -> (&'static str, &'static str, Vec<u8>) {
    let req: ConvReq = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(_) => return json_err("Pick someone to message."),
    };
    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => return json_err("Please sign in again."),
    };

    let mut members = vec![me.clone()];
    for m in req.members {
        if m != me && inner.store.users.iter().any(|u| u.id == m) && !members.contains(&m) {
            members.push(m);
        }
    }
    if members.len() < 2 {
        return json_err("Pick at least one person.");
    }
    let group = members.len() > 2;

    // Reuse an existing direct chat instead of making duplicates.
    if !group {
        if let Some(existing) = inner.store.convs.iter().find(|c| {
            !c.group
                && c.members.len() == 2
                && members.iter().all(|m| c.members.contains(m))
        }) {
            let reply = serde_json::json!({ "id": existing.id });
            return json_ok(&reply.to_string());
        }
    }

    let title = if group {
        let t = req.title.trim();
        if t.is_empty() {
            members
                .iter()
                .filter(|m| *m != &me)
                .map(|m| display_name(&inner, m))
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            t.chars().take(40).collect()
        }
    } else {
        String::new()
    };

    let id = inner.store.next_id;
    inner.store.next_id += 1;
    inner.store.convs.push(Conversation {
        id,
        title,
        group,
        members,
        created: now(),
        last_read: HashMap::new(),
    });
    inner.store.rev += 1;
    let reply = serde_json::json!({ "id": id });
    drop(inner);
    save_store(shared);
    json_ok(&reply.to_string())
}

#[derive(Deserialize)]
struct ConvId {
    conv: u64,
}

fn api_read(shared: &Shared, token: Option<&str>, body: &str) -> (&'static str, &'static str, Vec<u8>) {
    let req: ConvId = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(_) => return json_err("No chat given."),
    };
    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => return json_err("Please sign in again."),
    };
    let latest = inner
        .store
        .msgs
        .iter()
        .filter(|m| m.conv == req.conv)
        .map(|m| m.id)
        .max()
        .unwrap_or(0);
    let mut changed = false;
    if let Some(c) = inner
        .store
        .convs
        .iter_mut()
        .find(|c| c.id == req.conv && c.members.contains(&me))
    {
        let current = c.last_read.get(&me).copied().unwrap_or(0);
        if latest > current {
            c.last_read.insert(me, latest);
            inner.store.rev += 1;
            changed = true;
        }
    }
    drop(inner);
    if changed {
        save_store(shared);
    }
    json_ok(r#"{"ok":true}"#)
}

fn api_typing(shared: &Shared, token: Option<&str>, body: &str) -> (&'static str, &'static str, Vec<u8>) {
    let req: ConvId = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(_) => return json_err("No chat given."),
    };
    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => return json_err("Please sign in again."),
    };
    if inner
        .store
        .convs
        .iter()
        .any(|c| c.id == req.conv && c.members.contains(&me))
    {
        inner.typing.insert(format!("{}:{}", req.conv, me), now_ms());
        // Nudge long-poll clients so the typing line appears without a reload.
        inner.store.rev += 1;
    }
    json_ok(r#"{"ok":true}"#)
}

#[derive(Deserialize)]
struct MessageId {
    id: u64,
}

fn api_delete_message(
    shared: &Shared,
    token: Option<&str>,
    body: &str,
) -> (&'static str, &'static str, Vec<u8>) {
    let req: MessageId = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(_) => return json_err("No message given."),
    };
    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => return json_err("Please sign in again."),
    };
    let allowed = inner
        .store
        .msgs
        .iter()
        .any(|m| m.id == req.id && m.from == me);
    if !allowed {
        return json_err("You can only delete your own messages.");
    }
    inner.store.msgs.retain(|m| m.id != req.id);
    let dead = forget_dead_blobs(&mut inner.store);
    inner.store.rev += 1;
    drop(inner);
    save_store(shared);
    remove_blob_files(shared, &dead);
    json_ok(r#"{"ok":true}"#)
}

#[derive(Deserialize)]
struct DeleteAccountReq {
    pin: String,
}

fn api_delete_account(
    shared: &Shared,
    token: Option<&str>,
    body: &str,
) -> (&'static str, &'static str, Vec<u8>) {
    let req: DeleteAccountReq = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(_) => return json_err("Type your PIN to delete the account."),
    };
    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => return json_err("Please sign in again."),
    };
    let user = match inner.store.users.iter().find(|u| u.id == me) {
        Some(u) => u.clone(),
        None => return json_err("Please sign in again."),
    };
    if !pin_matches(&user.pin, &user.name, req.pin.trim()) {
        return json_err("That PIN is not right.");
    }

    inner
        .store
        .tokens
        .retain(|_, v| v.split(':').next() != Some(me.as_str()));
    for conv in inner.store.convs.iter_mut() {
        conv.members.retain(|m| m != &me);
        conv.last_read.remove(&me);
    }
    inner.store.convs.retain(|c| c.members.len() >= 2);
    inner.store.msgs.retain(|m| m.from != me);
    let dead = forget_dead_blobs(&mut inner.store);
    inner.store.users.retain(|u| u.id != me);
    inner.seen.remove(&me);
    inner.typing.retain(|k, _| !k.ends_with(&format!(":{me}")));
    inner.store.rev += 1;
    drop(inner);
    save_store(shared);
    remove_blob_files(shared, &dead);
    json_ok(r#"{"ok":true}"#)
}

#[derive(Deserialize)]
struct ReactReq {
    message: u64,
    emoji: String,
}

fn api_react(shared: &Shared, token: Option<&str>, body: &str) -> (&'static str, &'static str, Vec<u8>) {
    let req: ReactReq = match serde_json::from_str(body) {
        Ok(r) => r,
        Err(_) => return json_err("No message given."),
    };
    let emoji: String = req.emoji.chars().take(4).collect();
    if emoji.trim().is_empty() {
        return json_err("No reaction given.");
    }
    let mut inner = shared.inner.lock().unwrap();
    let me = match auth_user(&mut inner, token) {
        Some(m) => m,
        None => return json_err("Please sign in again."),
    };
    let allowed = inner.store.msgs.iter().find(|m| m.id == req.message).map(|m| {
        inner
            .store
            .convs
            .iter()
            .any(|c| c.id == m.conv && c.members.contains(&me))
    });
    if allowed != Some(true) {
        return json_err("That message isn't available.");
    }
    if let Some(msg) = inner.store.msgs.iter_mut().find(|m| m.id == req.message) {
        if let Some(pos) = msg
            .reactions
            .iter()
            .position(|r| r.user == me && r.emoji == emoji)
        {
            msg.reactions.remove(pos);
        } else {
            msg.reactions.retain(|r| r.user != me);
            msg.reactions.push(Reaction {
                user: me,
                emoji,
            });
        }
        inner.store.rev += 1;
    }
    drop(inner);
    save_store(shared);
    json_ok(r#"{"ok":true}"#)
}

// ------------------------------------------------------------------- client

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedLink {
    pub base: String,
    pub token: String,
    pub me: Me,
    #[serde(default)]
    pub host_port: Option<u16>,
}

pub fn saved_link_path() -> PathBuf {
    default_data_path().with_file_name("client.json")
}

pub fn load_saved_link() -> Option<SavedLink> {
    let text = std::fs::read_to_string(saved_link_path()).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn save_saved_link(saved: &SavedLink) {
    let path = saved_link_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(saved) {
        let _ = std::fs::write(path, text);
    }
}

pub fn clear_saved_link() {
    let _ = std::fs::remove_file(saved_link_path());
}

#[derive(Clone, Debug)]
pub struct HubClient {
    pub base: String,
    pub token: String,
    pub me: Me,
}

impl HubClient {
    pub fn from_saved(saved: &SavedLink) -> Result<HubClient, String> {
        let client = HubClient {
            base: saved.base.clone(),
            token: saved.token.clone(),
            me: saved.me.clone(),
        };
        client.snapshot()?;
        Ok(client)
    }

    pub fn signup(base: &str, name: &str, pin: &str) -> Result<HubClient, String> {
        let base = normalize_code(base);
        let body = serde_json::json!({ "name": name, "pin": pin }).to_string();
        let (status, text) = request(&base, "POST", "/api/signup", None, Some(&body))?;
        parse_auth(status, &text, base)
    }

    pub fn login(base: &str, name: &str, pin: &str) -> Result<HubClient, String> {
        let base = normalize_code(base);
        let body = serde_json::json!({ "name": name, "pin": pin }).to_string();
        let (status, text) = request(&base, "POST", "/api/login", None, Some(&body))?;
        parse_auth(status, &text, base)
    }

    /// Sign up, falling back to sign in when the name already exists.
    pub fn connect(base: &str, name: &str, pin: &str) -> Result<HubClient, String> {
        match HubClient::signup(base, name, pin) {
            Ok(c) => Ok(c),
            Err(e) => {
                if e.contains("taken") {
                    HubClient::login(base, name, pin)
                } else {
                    Err(e)
                }
            }
        }
    }

    pub fn snapshot(&self) -> Result<Snapshot, String> {
        let (status, text) = request(&self.base, "GET", "/api/state", Some(&self.token), None)?;
        if status != 200 {
            return Err(error_text(&text, "Could not reach the space."));
        }
        serde_json::from_str(&text).map_err(|_| "The space sent something unexpected.".to_owned())
    }

    pub fn send(&self, conv: u64, text: &str, reply_to: Option<u64>) -> Result<(), String> {
        let body = serde_json::json!({ "conv": conv, "text": text, "reply_to": reply_to }).to_string();
        let (status, text) = request(&self.base, "POST", "/api/message", Some(&self.token), Some(&body))?;
        if status != 200 {
            return Err(error_text(&text, "The message did not send."));
        }
        Ok(())
    }

    pub fn read(&self, conv: u64) -> Result<(), String> {
        let body = serde_json::json!({ "conv": conv }).to_string();
        let (status, text) = request(&self.base, "POST", "/api/read", Some(&self.token), Some(&body))?;
        if status != 200 {
            return Err(error_text(&text, "Could not mark the chat read."));
        }
        Ok(())
    }

    pub fn typing(&self, conv: u64) -> Result<(), String> {
        let body = serde_json::json!({ "conv": conv }).to_string();
        let _ = request(&self.base, "POST", "/api/typing", Some(&self.token), Some(&body))?;
        Ok(())
    }

    pub fn create_conv(&self, members: &[String], title: &str) -> Result<u64, String> {
        let body = serde_json::json!({ "members": members, "title": title }).to_string();
        let (status, text) = request(
            &self.base,
            "POST",
            "/api/conversation",
            Some(&self.token),
            Some(&body),
        )?;
        if status != 200 {
            return Err(error_text(&text, "Could not start that chat."));
        }
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|_| "The space sent something unexpected.".to_owned())?;
        value
            .get("id")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| "The space sent something unexpected.".to_owned())
    }

    pub fn react(&self, message: u64, emoji: &str) -> Result<(), String> {
        let body = serde_json::json!({ "message": message, "emoji": emoji }).to_string();
        let (status, text) = request(&self.base, "POST", "/api/react", Some(&self.token), Some(&body))?;
        if status != 200 {
            return Err(error_text(&text, "Could not add that reaction."));
        }
        Ok(())
    }
}

fn parse_auth(status: u16, text: &str, base: String) -> Result<HubClient, String> {
    if status != 200 {
        return Err(error_text(text, "Could not connect to that space."));
    }
    let auth: AuthReply = serde_json::from_str(text)
        .map_err(|_| "The space sent something unexpected.".to_owned())?;
    Ok(HubClient {
        base,
        token: auth.token,
        me: auth.me,
    })
}

fn error_text(text: &str, fallback: &str) -> String {
    serde_json::from_str::<ErrorReply>(text)
        .ok()
        .and_then(|e| e.error)
        .filter(|e| !e.trim().is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

struct Endpoint {
    secure: bool,
    /// Host without IPv6 brackets, as DNS and TLS want it.
    host: String,
    port: u16,
    /// What goes in the Host header, brackets and port included when needed.
    authority: String,
}

fn endpoint_of(base: &str) -> Result<Endpoint, String> {
    let norm = normalize_code(base);
    let (secure, rest) = if let Some(r) = norm.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = norm.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("That space address doesn't look right.".to_owned());
    };
    if rest.is_empty() {
        return Err("That space address doesn't look right.".to_owned());
    }
    let default_port = if secure { 443 } else { 80 };
    let (host, port) = split_host_port(rest, default_port)?;
    let shown = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let authority = if port == default_port {
        shown
    } else {
        format!("{shown}:{port}")
    };
    Ok(Endpoint {
        secure,
        host,
        port,
        authority,
    })
}

fn split_host_port(authority: &str, default_port: u16) -> Result<(String, u16), String> {
    if let Some(stripped) = authority.strip_prefix('[') {
        let Some((inside, after)) = stripped.split_once(']') else {
            return Err("That space address doesn't look right.".to_owned());
        };
        let port = match after.strip_prefix(':') {
            Some(p) => p
                .parse::<u16>()
                .map_err(|_| "That space address doesn't look right.".to_owned())?,
            None => default_port,
        };
        return Ok((inside.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            let port = p
                .parse::<u16>()
                .map_err(|_| "That space address doesn't look right.".to_owned())?;
            Ok((host.to_owned(), port))
        }
        _ => Ok((authority.to_owned(), default_port)),
    }
}

fn request(
    base: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> Result<(u16, String), String> {
    let ep = endpoint_of(base)?;
    let addr = (ep.host.as_str(), ep.port)
        .to_socket_addrs()
        .map_err(|_| "That space address doesn't look right.".to_owned())?
        .next()
        .ok_or_else(|| "That space address doesn't look right.".to_owned())?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|_| {
        "Could not reach that space. Check the address and that the hub is running.".to_owned()
    })?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));

    let body = body.unwrap_or("");
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept: application/json\r\n",
        ep.authority
    );
    if let Some(t) = token {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    if !body.is_empty() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);

    let raw = if ep.secure {
        tls_exchange(stream, req.as_bytes(), &ep.host)?
    } else {
        exchange(&mut stream, req.as_bytes())
            .map_err(|_| "The connection dropped while sending.".to_owned())?
    };

    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| "That space didn't answer.".to_owned())?;
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    Ok((status, body.to_owned()))
}

fn exchange<S: Read + Write>(stream: &mut S, req: &[u8]) -> std::io::Result<Vec<u8>> {
    stream.write_all(req)?;
    stream.flush()?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(e) => {
                // Some servers close without a TLS goodbye. Keep a complete
                // answer; report an error when nothing arrived.
                if raw.is_empty() {
                    return Err(e);
                }
                break;
            }
        }
    }
    Ok(raw)
}

fn tls_exchange(stream: TcpStream, req: &[u8], host: &str) -> Result<Vec<u8>, String> {
    static INSTALL_PROVIDER: Once = Once::new();
    INSTALL_PROVIDER.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });

    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|_| "That space address doesn't look right.".to_owned())?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name)
        .map_err(|_| "Could not set up the secure link.".to_owned())?;
    let mut tls = rustls::StreamOwned::new(conn, stream);
    exchange(&mut tls, req).map_err(|e| {
        format!("The secure link to that space failed ({e}). Check its certificate or use http:// on your own network.")
    })
}

// ---------------------------------------------------------------- web assets

fn web_index() -> &'static str {
    include_str!("../../web/index.html")
}
fn web_terms() -> &'static str {
    include_str!("../../web/terms.html")
}
fn web_privacy() -> &'static str {
    include_str!("../../web/privacy.html")
}
fn web_css() -> &'static str {
    include_str!("../../web/mobile.css")
}
fn web_js() -> &'static str {
    include_str!("../../web/mobile.js")
}
fn web_manifest() -> &'static str {
    include_str!("../../web/manifest.webmanifest")
}
fn web_sw() -> &'static str {
    include_str!("../../web/sw.js")
}
fn web_icon() -> &'static str {
    include_str!("../../web/icon.svg")
}

/// Builds a ready-to-scan hub URL line for the desktop link screen.
pub fn hub_url(port: u16) -> String {
    format!("http://{}", share_host(port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_round_trip_and_old_records_still_work() {
        let rec = pin_record("Ava", "1234");
        assert!(rec.starts_with("s2$"));
        assert!(pin_matches(&rec, "Ava", "1234"));
        assert!(pin_matches(&rec, "ava", "1234"));
        assert!(!pin_matches(&rec, "Ava", "12345"));
        assert!(!pin_matches("nonsense", "Ava", "1234"));
        let legacy = legacy_digest("Ava", "1234");
        assert!(pin_matches(&legacy, "ava", "1234"));
        assert!(!pin_matches(&legacy, "Ava", "0000"));
    }

    #[test]
    fn addresses_keep_https_and_default_ports() {
        assert_eq!(
            normalize_code("chat.example.com"),
            "http://chat.example.com:8777"
        );
        assert_eq!(
            normalize_code("https://chat.example.com/"),
            "https://chat.example.com"
        );
        assert_eq!(
            normalize_code("http://192.168.1.5:9000"),
            "http://192.168.1.5:9000"
        );
        assert_eq!(
            normalize_code("https://chat.example.com:8443"),
            "https://chat.example.com:8443"
        );
        let ep = endpoint_of("https://chat.example.com").unwrap();
        assert!(ep.secure);
        assert_eq!(ep.port, 443);
        assert_eq!(ep.authority, "chat.example.com");
        let ep = endpoint_of("192.168.1.5:8777").unwrap();
        assert!(!ep.secure);
        assert_eq!(ep.port, 8777);
        assert_eq!(ep.authority, "192.168.1.5:8777");
        assert_eq!(endpoint_of("[::1]:9000").unwrap().host, "::1");
    }

    #[test]
    #[ignore = "needs internet: proves the https client path completes a real handshake"]
    fn https_request_completes() {
        let (status, body) = request("https://example.com", "GET", "/", None, None).unwrap();
        assert_eq!(status, 200);
        assert!(body.to_lowercase().contains("example"));
    }

    #[test]
    fn a_hub_and_its_clients_talk_end_to_end() {
        let dir = std::env::temp_dir().join(format!("feather-test-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let hub = Hub::start_with(HubConfig {
            bind: "127.0.0.1".to_owned(),
            port: 0,
            data_path: dir.join("hub.json"),
            strict_port: true,
            signup_open: true,
            invite: String::new(),
        })
        .unwrap();
        let base = format!("127.0.0.1:{}", hub.port);

        let ava = HubClient::signup(&base, "Ava", "123456").unwrap();
        let ben = HubClient::signup(&base, "Ben", "567890").unwrap();
        // A name is found by exact lookup; the member list is no longer global.
        let body = serde_json::json!({ "name": "Ben" }).to_string();
        let (status, text) =
            request(&base, "POST", "/api/lookup", Some(&ava.token), Some(&body)).unwrap();
        assert_eq!(status, 200);
        let found: serde_json::Value = serde_json::from_str(&text).unwrap();
        let ben_id = found["people"][0]["id"].as_str().unwrap().to_owned();
        assert_eq!(ben_id, ben.me.id);
        let conv = ava.create_conv(&[ben_id], "").unwrap();
        ava.send(conv, "Hello over the hub", None).unwrap();

        let seen = ben.snapshot().unwrap();
        assert_eq!(seen.convs[0].messages.last().unwrap().text, "Hello over the hub");
        assert_eq!(seen.convs[0].unread, 1);

        ben.read(conv).unwrap();
        let seen_again = ben.snapshot().unwrap();
        assert_eq!(seen_again.convs[0].unread, 0);

        let again = HubClient::login(&base, "Ava", "123456").unwrap();
        assert_eq!(again.me.name, "Ava");

        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------- new tests

    fn test_hub(name: &str, signup_open: bool, invite: &str) -> (Hub, String, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("feather-{name}-{}", now_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hub = Hub::start_with(HubConfig {
            bind: "127.0.0.1".to_owned(),
            port: 0,
            data_path: dir.join("hub.json"),
            strict_port: true,
            signup_open,
            invite: invite.to_owned(),
        })
        .unwrap();
        let base = format!("127.0.0.1:{}", hub.port);
        (hub, base, dir)
    }

    fn inner_with(store: Store) -> Inner {
        Inner {
            store,
            seen: HashMap::new(),
            typing: HashMap::new(),
            fails: HashMap::new(),
            name_fails: HashMap::new(),
            msg_rate: HashMap::new(),
            signup_rate: HashMap::new(),
            blob_secret: "test-secret".to_owned(),
        }
    }

    #[test]
    fn sessions_are_random_not_the_old_guessable_format() {
        let (hub, base, dir) = test_hub("tokens", true, "");
        let ava = HubClient::signup(&base, "Ava", "123456").unwrap();
        let again = HubClient::login(&base, "Ava", "123456").unwrap();
        assert_eq!(ava.token.len(), 64);
        assert!(ava.token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(ava.token, again.token);
        assert!(!ava.token.contains("u1-"), "old predictable format is gone");
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_short_or_repeated_pin_is_refused() {
        assert!(pin_problem("12345").is_some());
        assert!(pin_problem("000000").is_some());
        assert!(pin_problem("123456").is_none());
        let (hub, base, dir) = test_hub("pin", true, "");
        let err = HubClient::signup(&base, "Ava", "1234").unwrap_err();
        assert!(err.contains("6 characters"), "got: {err}");
        let err = HubClient::signup(&base, "Ava", "999999").unwrap_err();
        assert!(err.contains("one character repeated"), "got: {err}");
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn login_is_throttled_by_name_even_with_a_new_address() {
        let mut inner = inner_with(Store::new());
        for _ in 0..MAX_FAILS {
            assert!(!too_many_name_fails(&inner, "Ava"));
            note_name_fail(&mut inner, "ava");
        }
        assert!(too_many_name_fails(&inner, "AVA"));
        // A different address does not reset the name bucket.
        assert!(too_many_fails(&inner, "198.51.100.7") == false);
        clear_name_fails(&mut inner, "Ava");
        assert!(!too_many_name_fails(&inner, "Ava"));
    }

    #[test]
    fn only_tunnel_loopback_may_set_the_client_address() {
        assert_eq!(
            client_address(IpAddr::from([127, 0, 0, 1]), Some("203.0.113.9".into())),
            "203.0.113.9"
        );
        assert_eq!(
            client_address(IpAddr::from([10, 0, 0, 7]), Some("203.0.113.9".into())),
            "10.0.0.7"
        );
        assert_eq!(client_address(IpAddr::from([10, 0, 0, 7]), None), "10.0.0.7");
    }

    #[test]
    fn messages_are_rate_limited() {
        let (hub, base, dir) = test_hub("throttle", true, "");
        let ava = HubClient::signup(&base, "Ava", "123456").unwrap();
        let ben = HubClient::signup(&base, "Ben", "567890").unwrap();
        let conv = ava.create_conv(&[ben.me.id.clone()], "").unwrap();
        ava.send(conv, "one", None).unwrap();
        let err = ava.send(conv, "two", None).unwrap_err();
        assert!(err.contains("Slow down"), "got: {err}");
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_or_empty_store_refuses_to_start_and_is_kept() {
        let dir = std::env::temp_dir().join(format!("feather-corrupt-{}", now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let err = Hub::start_with(HubConfig {
            bind: "127.0.0.1".to_owned(),
            port: 0,
            data_path: path.clone(),
            strict_port: true,
            signup_open: true,
            invite: String::new(),
        })
        .err()
        .expect("must refuse to start");
        assert!(err.contains("not valid JSON"), "got: {err}");
        let kept = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().contains("corrupt"));
        assert!(kept, "the bad file must be moved aside, not deleted");

        std::fs::write(&path, b"").unwrap();
        let err = Hub::start_with(HubConfig {
            bind: "127.0.0.1".to_owned(),
            port: 0,
            data_path: path,
            strict_port: true,
            signup_open: true,
            invite: String::new(),
        })
        .err()
        .expect("an empty file must not be treated as a fresh hub");
        assert!(err.contains("empty"), "got: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sent_message_is_on_disk_before_the_reply() {
        let (hub, base, dir) = test_hub("durable", true, "");
        let ava = HubClient::signup(&base, "Ava", "123456").unwrap();
        let ben = HubClient::signup(&base, "Ben", "567890").unwrap();
        let conv = ava.create_conv(&[ben.me.id.clone()], "").unwrap();
        ava.send(conv, "durable words", None).unwrap();
        let saved = std::fs::read_to_string(dir.join("hub.json")).unwrap();
        assert!(saved.contains("durable words"));
        assert!(!saved.contains(".tmp"));
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_message_cap_is_per_chat_not_global() {
        let mut store = Store::new();
        store.msgs = (1..=MSG_KEEP_PER_CONV as u64 + 100)
            .map(|id| StoredMessage {
                id,
                conv: 7,
                from: "u1".to_owned(),
                text: "x".to_owned(),
                at: 0,
                reply_to: None,
                reactions: Vec::new(),
                blob: None,
                thumb: None,
            })
            .collect();
        store.msgs.push(StoredMessage {
            id: 99_999,
            conv: 8,
            from: "u1".to_owned(),
            text: "other chat".to_owned(),
            at: 0,
            reply_to: None,
            reactions: Vec::new(),
            blob: None,
            thumb: None,
        });
        trim_conversation(&mut store, 7);
        assert_eq!(
            store.msgs.iter().filter(|m| m.conv == 7).count(),
            MSG_KEEP_PER_CONV
        );
        assert_eq!(
            store.msgs.iter().filter(|m| m.conv == 8).count(),
            1,
            "another chat keeps its history"
        );
    }

    #[test]
    fn the_snapshot_window_and_pagination_agree() {
        let mut store = Store::new();
        store.users.push(User {
            id: "u1".to_owned(),
            name: "Ava".to_owned(),
            pin: "x".to_owned(),
            color: 1,
            created: 0,
        });
        store.convs.push(Conversation {
            id: 1,
            title: String::new(),
            group: false,
            members: vec!["u1".to_owned(), "u2".to_owned()],
            created: 0,
            last_read: HashMap::new(),
        });
        store.msgs = (1..=60)
            .map(|id| StoredMessage {
                id,
                conv: 1,
                from: "u2".to_owned(),
                text: format!("m{id}"),
                at: id as i64,
                reply_to: None,
                reactions: Vec::new(),
                blob: None,
                thumb: None,
            })
            .collect();
        let inner = inner_with(store);
        let snap = build_snapshot(&inner, "u1");
        let conv = &snap.convs[0];
        assert_eq!(conv.messages.len(), SNAPSHOT_MSGS);
        assert!(conv.has_more);
        assert_eq!(conv.messages.first().unwrap().id, 11);
        assert_eq!(conv.unread, 60, "unread counts the whole history");
    }

    #[test]
    fn the_snapshot_hides_people_with_no_shared_chat() {
        let (hub, base, dir) = test_hub("directory", true, "");
        let ava = HubClient::signup(&base, "Ava", "123456").unwrap();
        let ben = HubClient::signup(&base, "Ben", "567890").unwrap();
        let cid = HubClient::signup(&base, "Cid", "112233").unwrap();
        let conv = ava.create_conv(&[ben.me.id.clone()], "").unwrap();
        ava.send(conv, "hi", None).unwrap();
        let snap = ava.snapshot().unwrap();
        let names: Vec<&str> = snap.people.iter().map(|p| p.name.as_str()).collect();
        assert!(names.contains(&"Ava") && names.contains(&"Ben"));
        assert!(!names.contains(&"Cid"), "strangers stay hidden: {names:?}");
        // Cid can still find a name to start a chat, if it is typed exactly.
        let body = serde_json::json!({ "name": "Ben" }).to_string();
        let (status, text) = request(&base, "POST", "/api/lookup", Some(&cid.token), Some(&body)).unwrap();
        assert_eq!(status, 200);
        assert!(text.contains("Ben"));
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logout_revokes_the_session() {
        let (hub, base, dir) = test_hub("logout", true, "");
        let ava = HubClient::signup(&base, "Ava", "123456").unwrap();
        let (status, _) = request(&base, "POST", "/api/logout", Some(&ava.token), None).unwrap();
        assert_eq!(status, 200);
        let (status, _) = request(&base, "GET", "/api/state", Some(&ava.token), None).unwrap();
        assert_eq!(status, 401);
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_invite_is_required_when_the_hub_has_one() {
        let (hub, base, dir) = test_hub("invite", true, "sesame");
        let err = HubClient::signup(&base, "Ava", "123456").unwrap_err();
        assert!(err.contains("invite"), "got: {err}");
        let body = serde_json::json!({ "name": "Ava", "pin": "123456", "invite": "sesame" }).to_string();
        let (status, text) = request(&base, "POST", "/api/signup", None, Some(&body)).unwrap();
        assert_eq!(status, 200, "{text}");
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_user_can_delete_their_own_message_only() {
        let (hub, base, dir) = test_hub("delete", true, "");
        let ava = HubClient::signup(&base, "Ava", "123456").unwrap();
        let ben = HubClient::signup(&base, "Ben", "567890").unwrap();
        let conv = ava.create_conv(&[ben.me.id.clone()], "").unwrap();
        ava.send(conv, "mine", None).unwrap();
        let id = ava.snapshot().unwrap().convs[0].messages.last().unwrap().id;
        let body = serde_json::json!({ "id": id }).to_string();
        let (status, text) = request(&base, "POST", "/api/delete-message", Some(&ben.token), Some(&body)).unwrap();
        assert_eq!(status, 400);
        assert!(text.contains("your own"), "{text}");
        let (status, _) = request(&base, "POST", "/api/delete-message", Some(&ava.token), Some(&body)).unwrap();
        assert_eq!(status, 200);
        assert!(ava.snapshot().unwrap().convs[0].messages.is_empty());
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_an_account_removes_its_messages_and_sessions() {
        let (hub, base, dir) = test_hub("delete-account", true, "");
        let ava = HubClient::signup(&base, "Ava", "123456").unwrap();
        let ben = HubClient::signup(&base, "Ben", "567890").unwrap();
        let conv = ava.create_conv(&[ben.me.id.clone()], "").unwrap();
        ava.send(conv, "gone soon", None).unwrap();
        let body = serde_json::json!({ "pin": "123456" }).to_string();
        let (status, text) = request(&base, "POST", "/api/delete-account", Some(&ava.token), Some(&body)).unwrap();
        assert_eq!(status, 200, "{text}");
        let (status, _) = request(&base, "GET", "/api/state", Some(&ava.token), None).unwrap();
        assert_eq!(status, 401);
        let snap = ben.snapshot().unwrap();
        assert!(snap.convs.is_empty(), "the empty chat is gone too");
        let saved = std::fs::read_to_string(dir.join("hub.json")).unwrap();
        assert!(!saved.contains("gone soon"));
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn responses_carry_security_headers() {
        let (hub, base, dir) = test_hub("headers", true, "");
        let mut stream = TcpStream::connect(&base).unwrap();
        write!(stream, "GET / HTTP/1.1\r\nHost: {base}\r\nConnection: close\r\n\r\n").unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).unwrap();
        assert!(text.contains("Content-Security-Policy"), "{text}");
        assert!(text.contains("frame-ancestors 'none'"));
        assert!(text.contains("X-Frame-Options: DENY"));
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_spans_history_and_respects_membership() {
        assert_eq!(url_decode("hello+world%21"), "hello world!");
        let (hub, base, dir) = test_hub("search", true, "");
        let ava = HubClient::signup(&base, "Ava", "123456").unwrap();
        let ben = HubClient::signup(&base, "Ben", "567890").unwrap();
        let cid = HubClient::signup(&base, "Cid", "112233").unwrap();
        let conv = ava.create_conv(&[ben.me.id.clone()], "").unwrap();
        ava.send(conv, "the pineapple plan", None).unwrap();

        let (status, text) = request(
            &base,
            "GET",
            "/api/search?q=pineapple",
            Some(&ava.token),
            None,
        )
        .unwrap();
        assert_eq!(status, 200);
        assert!(text.contains("pineapple"), "{text}");

        let (status, text) = request(
            &base,
            "GET",
            "/api/search?q=pineapple",
            Some(&cid.token),
            None,
        )
        .unwrap();
        assert_eq!(status, 200);
        assert!(!text.contains("pineapple"), "outsider sees nothing: {text}");
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_older_page_can_be_loaded_backwards() {
        let (hub, base, dir) = test_hub("pages", true, "");
        let ava = HubClient::signup(&base, "Ava", "123456").unwrap();
        let ben = HubClient::signup(&base, "Ben", "567890").unwrap();
        let conv = ava.create_conv(&[ben.me.id.clone()], "").unwrap();
        ava.send(conv, "first", None).unwrap();
        std::thread::sleep(Duration::from_millis(900));
        ava.send(conv, "second", None).unwrap();
        let snap = ava.snapshot().unwrap();
        let last_id = snap.convs[0].messages.last().unwrap().id;
        assert!(!snap.convs[0].has_more, "two messages fit on one page");
        let (status, text) = request(
            &base,
            "GET",
            &format!("/api/messages?conv={conv}&before={last_id}"),
            Some(&ava.token),
            None,
        )
        .unwrap();
        assert_eq!(status, 200);
        assert!(text.contains("first") && !text.contains("second"), "{text}");
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------ web push

    #[test]
    fn a_push_payload_survives_the_rfc8291_round_trip() {
        let rng = ring::rand::SystemRandom::new();
        let ua_private =
            ring::agreement::EphemeralPrivateKey::generate(&ring::agreement::ECDH_P256, &rng)
                .unwrap();
        let ua_public = ua_private.compute_public_key().unwrap();

        let mut auth = [0u8; 16];
        getrandom::fill(&mut auth).unwrap();
        let payload = br#"{"title":"Ava","body":"hello phone","conv":7}"#;

        let body = encrypt_push(
            payload,
            &b64url(ua_public.as_ref()),
            &b64url(&auth),
        )
        .unwrap();

        let salt = &body[0..16];
        let record_size = u32::from_be_bytes(body[16..20].try_into().unwrap());
        assert_eq!(record_size, 4096);
        let id_len = body[20] as usize;
        let as_public = &body[21..21 + id_len];
        let ciphertext = &body[21 + id_len..];

        let peer = ring::agreement::UnparsedPublicKey::new(
            &ring::agreement::ECDH_P256,
            as_public,
        );
        let shared = ring::agreement::agree_ephemeral(ua_private, &peer, |secret| secret.to_vec())
            .unwrap();
        let mut info = b"WebPush: info\x00".to_vec();
        info.extend_from_slice(ua_public.as_ref());
        info.extend_from_slice(as_public);
        let ikm = hkdf_expand(&hmac(&auth, &shared), &info, 32);
        let prk = hmac(salt, &ikm);
        let cek = hkdf_expand(&prk, b"Content-Encoding: aes128gcm\x00", 16);
        let mut nonce = [0u8; 12];
        nonce.copy_from_slice(&hkdf_expand(&prk, b"Content-Encoding: nonce\x00", 12));

        let mut plain = ciphertext.to_vec();
        let key = ring::aead::LessSafeKey::new(
            ring::aead::UnboundKey::new(&ring::aead::AES_128_GCM, &cek).unwrap(),
        );
        let opened = key
            .open_in_place(
                ring::aead::Nonce::assume_unique_for_key(nonce),
                ring::aead::Aad::empty(),
                &mut plain,
            )
            .unwrap();
        assert_eq!(opened.last(), Some(&0x02), "last-record delimiter");
        assert_eq!(&opened[..opened.len() - 1], payload);
    }

    #[test]
    fn a_vapid_token_verifies_with_the_public_key() {
        let mut store = Store::new();
        let (pkcs8, public) = ensure_vapid(&mut store).unwrap();
        assert_eq!(b64url_decode(&public).unwrap().len(), 65);
        let authorization =
            vapid_authorization(&pkcs8, &public, "https://push.example.com").unwrap();
        let token = authorization
            .strip_prefix("vapid t=")
            .and_then(|rest| rest.split(',').next())
            .expect("vapid header shape");
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let signature = b64url_decode(parts[2]).unwrap();
        assert_eq!(signature.len(), 64, "ES256 raw signature");
        let key = ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_FIXED,
            b64url_decode(&public).unwrap(),
        );
        key.verify(signing_input.as_bytes(), &signature)
            .expect("VAPID signature must verify");
        let claims: serde_json::Value = serde_json::from_slice(
            &b64url_decode(parts[1]).unwrap(),
        )
        .unwrap();
        assert_eq!(claims["aud"], "https://push.example.com");
        assert!(claims["exp"].as_i64().unwrap() > now());
    }

    #[test]
    fn a_browser_can_subscribe_and_unsubscribe() {
        let (hub, base, dir) = test_hub("push", true, "");
        let ava = HubClient::signup(&base, "Ava", "123456").unwrap();
        let (status, text) = request(&base, "GET", "/api/push/key", None, None).unwrap();
        assert_eq!(status, 200);
        let key = serde_json::from_str::<serde_json::Value>(&text).unwrap()["key"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(b64url_decode(&key).unwrap().len(), 65);

        let subscription = serde_json::json!({
            "endpoint": "https://push.example.com/send/abc",
            "p256dh": key,
            "auth": "AAAAAAAAAAAAAAAAAAAAAA",
        })
        .to_string();
        let (status, text) = request(
            &base,
            "POST",
            "/api/push/subscribe",
            None,
            Some(&subscription),
        )
        .unwrap();
        assert_eq!(status, 400, "an anonymous subscribe must fail: {text}");

        let (status, _) = request(
            &base,
            "POST",
            "/api/push/subscribe",
            Some(&ava.token),
            Some(&subscription),
        )
        .unwrap();
        assert_eq!(status, 200);
        let saved = std::fs::read_to_string(dir.join("hub.json")).unwrap();
        assert!(saved.contains("push.example.com"));
        assert!(saved.contains("vapid_private"));

        let body = serde_json::json!({ "endpoint": "https://push.example.com/send/abc" }).to_string();
        let (status, _) = request(
            &base,
            "POST",
            "/api/push/unsubscribe",
            Some(&ava.token),
            Some(&body),
        )
        .unwrap();
        assert_eq!(status, 200);
        let saved = std::fs::read_to_string(dir.join("hub.json")).unwrap();
        assert!(!saved.contains("push.example.com"));
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---------------------------------------------------------------- media

    fn raw_post(base: &str, path: &str, token: &str, body: &[u8]) -> (u16, String) {
        let mut stream = TcpStream::connect(base).unwrap();
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nHost: {base}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(body).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).to_string();
        let status = text
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (status, text)
    }

    fn raw_get(base: &str, path: &str, extra: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(base).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {base}\r\nConnection: close\r\n{extra}\r\n"
        )
        .unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).to_string();
        let status = text
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        (status, text)
    }

    #[test]
    fn a_photo_round_trips_through_a_signed_link() {
        let (hub, base, dir) = test_hub("media", true, "");
        let ava = HubClient::signup(&base, "Ava", "123456").unwrap();
        let ben = HubClient::signup(&base, "Ben", "567890").unwrap();
        let conv = ava.create_conv(&[ben.me.id.clone()], "").unwrap();

        let png: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
        let (status, text) = raw_post(
            &base,
            "/api/upload?mime=image/png&name=tiny.png",
            &ava.token,
            &png,
        );
        assert_eq!(status, 200, "{text}");
        let payload = text.split_once("\r\n\r\n").unwrap().1;
        let uploaded: serde_json::Value = serde_json::from_str(payload).unwrap();
        let id = uploaded["blob"]["id"].as_str().unwrap().to_owned();
        assert!(dir.join("blobs").join(&id).exists());

        let (status, thumb_text) = raw_post(
            &base,
            "/api/upload?mime=image/png&name=thumb.png",
            &ava.token,
            &png,
        );
        assert_eq!(status, 200, "{thumb_text}");
        let thumb: serde_json::Value =
            serde_json::from_str(thumb_text.split_once("\r\n\r\n").unwrap().1).unwrap();

        let message = serde_json::json!({
            "conv": conv,
            "text": "",
            "blob": { "id": id, "mime": "image/png", "size": png.len(), "name": "tiny.png" },
            "thumb": thumb["blob"].clone()
        })
        .to_string();
        let (status, text) = request(
            &base,
            "POST",
            "/api/message",
            Some(&ava.token),
            Some(&message),
        )
        .unwrap();
        assert_eq!(status, 200, "{text}");

        let snap = ava.snapshot().unwrap();
        let view = snap.convs[0].messages[0]
            .blob
            .as_ref()
            .expect("the snapshot carries the blob");
        assert_eq!(view.mime, "image/png");
        assert!(view.url.starts_with("/api/blob/"));

        let (status, _) = request(&base, "GET", &view.url, None, None).unwrap();
        assert_eq!(status, 200, "a signed link loads without a token");
        let thumb_url = view.thumb_url.as_ref().expect("the thumbnail link is present");
        let (status, _) = request(&base, "GET", thumb_url, None, None).unwrap();
        assert_eq!(status, 200, "the thumbnail loads");

        let (status, head) = raw_get(&base, &view.url, "Range: bytes=0-3\r\n");
        assert_eq!(status, 206, "{head}");
        assert!(head.contains("Content-Range: bytes 0-3/12"), "{head}");
        assert!(head.contains("Accept-Ranges: bytes"), "{head}");
        let (status, head) = raw_get(&base, &view.url, "Range: bytes=99-\r\n");
        assert_eq!(status, 416, "{head}");
        assert!(head.contains("Content-Range: bytes */12"), "{head}");
        let tampered = view.url.replace("s=", "s=00");
        let (status, _) = request(&base, "GET", &tampered, None, None).unwrap();
        assert_eq!(status, 403, "a changed signature is refused");

        // The file type must be honest, and unrelated files are refused.
        let (status, _) = raw_post(&base, "/api/upload?mime=image/png", &ava.token, b"not a png");
        assert_eq!(status, 400);
        let (status, _) = raw_post(
            &base,
            "/api/upload?mime=application/zip",
            &ava.token,
            &png,
        );
        assert_eq!(status, 400);

        // Deleting the message deletes the file too.
        let message_id = snap.convs[0].messages[0].id;
        let body = serde_json::json!({ "id": message_id }).to_string();
        let (status, _) = request(
            &base,
            "POST",
            "/api/delete-message",
            Some(&ava.token),
            Some(&body),
        )
        .unwrap();
        assert_eq!(status, 200);
        assert!(!dir.join("blobs").join(&id).exists(), "blob file is gone");
        drop(hub);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn png_and_webp_metadata_are_stripped() {
        fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0, 0, 0, 0]);
            out
        }
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&chunk(b"IHDR", &[0; 13]));
        png.extend_from_slice(&chunk(b"tEXt", b"GPS=-6.2,106.8"));
        png.extend_from_slice(&chunk(b"IDAT", &[1, 2, 3]));
        png.extend_from_slice(&chunk(b"IEND", &[]));
        let cleaned = strip_png_metadata(&png);
        assert!(!cleaned.windows(3).any(|w| w == b"GPS"), "GPS text chunk is gone");
        assert!(cleaned.windows(4).any(|w| w == b"IHDR"));
        assert!(cleaned.windows(4).any(|w| w == b"IDAT"));

        let mut webp = b"RIFF\x00\x00\x00\x00WEBP".to_vec();
        webp.extend_from_slice(b"EXIF");
        webp.extend_from_slice(&4u32.to_le_bytes());
        webp.extend_from_slice(b"GPS!");
        webp.extend_from_slice(b"VP8 ");
        webp.extend_from_slice(&2u32.to_le_bytes());
        webp.extend_from_slice(&[9, 9]);
        let cleaned = strip_webp_metadata(&webp);
        assert!(!cleaned.windows(4).any(|w| w == b"EXIF"));
        assert!(cleaned.windows(4).any(|w| w == b"VP8 "));
    }

    #[test]
    fn jpeg_metadata_is_stripped_before_storage() {
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend_from_slice(&[0xFF, 0xE1, 0x00, 0x08]); // APP1 / EXIF
        jpeg.extend_from_slice(b"Exif\x00\x00");
        jpeg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00]); // APP0 / JFIF
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02, 0x01, 0x02, 0xFF, 0xD9]);
        let cleaned = strip_jpeg_metadata(&jpeg);
        assert!(
            !cleaned.windows(4).any(|w| w == b"Exif"),
            "EXIF block must be gone"
        );
        assert!(cleaned.windows(2).any(|w| w == [0xFF, 0xE0]), "JFIF is kept");
        assert_eq!(&cleaned[cleaned.len() - 2..], &[0xFF, 0xD9]);
    }
}

