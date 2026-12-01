//! Octomux for iPhone: the daemon serves paired phones directly, over TLS on the local network (or a VPN such as
//! Tailscale). No account and no server in between: the Mac shows a QR code with its certificate's fingerprint,
//! its addresses and a one-time code; the phone pins that certificate and gets a per-device secret.
//!
//! The phone speaks WebSocket. Text frames are JSON: `{id, method, params}` requests, `{id, result|error}`
//! replies, `{event, data}` events. Binary frames carry terminal streams: `[u32 BE stream][u8 kind][payload]`
//! (kinds as on the holder data plane: 2 input from the phone; 10 snapshot, 11 output, 14 exited to it).
//!
//! What a phone may do is the explicit list in `phone_call`. Profiles go out without their command, arguments
//! or environment (API keys live there), and files are only read where a session works.

use super::{Daemon, agents};
use crate::util;
use anyhow::{Context, Result, anyhow, bail};
use octomux_proto::control::{Activity, AgentKind, Notification, Session};
use octomux_proto::{Frame, HolderEvent, HolderRequest, Kind, Role};
use ring::rand::SecureRandom;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const PROTOCOL: u32 = 1;
const DEFAULT_PORT: u16 = 47821;
/// A pairing code works once, for this long.
const PAIRING_TTL: u64 = 600;
/// Phone connections at once (each a thread; a phone uses one), and of those not paired or signed in yet.
const MAX_CONNECTIONS: u32 = 32;
const MAX_UNAUTHENTICATED: u32 = 8;
/// A connection must pair or sign in this soon after it opens (TLS and WebSocket handshakes included).
const AUTH_DEADLINE: Duration = Duration::from_secs(10);
/// Largest message a phone may send (terminal input and requests are small).
const MAX_INCOMING: usize = 1 << 20;
/// Messages queued for one phone; a phone that stops reading is cut off when they fill up.
const OUT_QUEUE: usize = 4096;
const MAX_STREAMS: usize = 8;
const CAPABILITIES: &[&str] = &["chat", "terminal", "approve", "git", "new_session", "push"];
/// Same table as OctomuxKit's `PairingCode.table`: both screens show the same four.
const EMOJI: [&str; 32] = ["🐙", "🌊", "🐚", "⚓", "🦀", "🐠", "🐳", "🦑", "🌙", "⭐", "🔥", "🍀", "🍋", "🍉", "🍒", "🌵",
    "🎈", "🎲", "🎸", "🚀", "🚲", "⛵", "🏔", "🌈", "🔑", "🔔", "📦", "🧭", "🧩", "🪁", "🦉", "🐝"];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Config {
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_port")]
    port: u16,
    /// Where notifications for phones go (the push service holds the APNs key). Empty: no push.
    #[serde(default = "default_push_url")]
    push_url: String,
    #[serde(default = "yes")]
    notify_needs_input: bool,
    #[serde(default = "yes")]
    notify_done: bool,
    #[serde(default = "yes")]
    notify_error: bool,
    /// Not while you're at this Mac (input in the last two minutes, screen unlocked): a waiting agent's push waits
    /// until you leave it; finished turns and errors aren't pushed.
    #[serde(default = "yes")]
    quiet_at_mac: bool,
    /// An agent's 5-hour or weekly limit past 90%, and back after it reset.
    #[serde(default = "yes")]
    notify_usage: bool,
}

fn default_port() -> u16 {
    // Octomux Dev listens next to an installed Octomux, so on the next port.
    let base = if octomux_proto::is_dev_variant() { DEFAULT_PORT + 1 } else { DEFAULT_PORT };
    std::env::var("OCTOMUX_MOBILE_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(base)
}
fn default_push_url() -> String {
    std::env::var("OCTOMUX_PUSH_URL").unwrap_or_else(|_| "https://push.octomux.dev/v1/push".into())
}
fn yes() -> bool {
    true
}

impl Default for Config {
    fn default() -> Self {
        Config { enabled: false, port: default_port(), push_url: default_push_url(), notify_needs_input: true, notify_done: true, notify_error: true, quiet_at_mac: true, notify_usage: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Device {
    id: String,
    name: String,
    /// SHA-256 of the device's secret, hex. The secret itself is only on the phone.
    secret_hash: String,
    /// AES-256 key (base64) the phone opens its notifications with.
    push_key: String,
    #[serde(default)]
    apns_token: Option<String>,
    /// `sandbox` | `production`
    #[serde(default)]
    apns_env: Option<String>,
    paired_at: u64,
    #[serde(default)]
    last_seen: u64,
    /// The phone's Live Activity (agents on its Lock Screen) push token, while one runs.
    #[serde(default)]
    la_token: Option<String>,
    /// Session titles on it (they travel unsealed: Apple shows a Live Activity's content as sent); else counts only.
    #[serde(default)]
    la_titles: bool,
}

struct Pairing {
    token: String,
    expires: u64,
}

/// A phone that used the code and waits for you to allow it on the Mac.
struct Approval {
    id: String,
    name: String,
    ip: String,
    at: u64,
    decision: Option<bool>,
}

/// How long a phone waits for the Mac's answer.
const APPROVAL_TTL: u64 = 120;

struct Identity {
    cert: Vec<u8>,
    key: Vec<u8>,
    fingerprint: String,
}

enum Out {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

struct Conn {
    device_id: String,
    /// The session the phone has open (no push for it while it does).
    viewing: Option<String>,
    tx: SyncSender<Out>,
}

struct Running {
    port: u16,
    stop: Arc<AtomicBool>,
    /// The Bonjour record that tells phones on this network where the Mac is now (its address can change).
    bonjour: Option<bonjour::Advert>,
}

#[derive(Default)]
pub struct Mobile {
    cfg: Mutex<Option<Config>>,
    devices: Mutex<Option<Vec<Device>>>,
    pairing: Mutex<Option<Pairing>>,
    approval: Mutex<Option<Approval>>,
    identity: Mutex<Option<Arc<Identity>>>,
    running: Mutex<Option<Running>>,
    conns: Mutex<HashMap<u64, Conn>>,
    next_conn: AtomicU64,
    unauthenticated: AtomicU32,
    failures: Mutex<HashMap<IpAddr, (u32, Instant)>>,
    /// Device tokens the push service said are gone (the app was deleted): dropped at the next notification.
    stale_tokens: Arc<Mutex<Vec<String>>>,
    /// Sessions phones were told need input: when that ends, their notification is taken back.
    pushed_waiting: Mutex<std::collections::HashSet<String>>,
    /// Sessions waiting now whose push waits for you to leave the Mac: answered meanwhile, it's never sent.
    held_waiting: Arc<Mutex<std::collections::HashSet<String>>>,
    /// The Live Activity feed runs (once per daemon).
    la_started: AtomicBool,
    /// The widget feed runs (once per daemon).
    widget_started: AtomicBool,
    /// Usage windows (`profile:window`) phones heard are past 90%, until they reset.
    usage_alerted: Mutex<std::collections::HashSet<String>>,
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    ring::rand::SystemRandom::new().fill(&mut b).expect("random");
    b
}

fn b64url(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}
fn b64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}
fn b64_decode(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s).ok()
}

fn sha256_hex(b: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, b).as_ref().iter().map(|x| format!("{x:02x}")).collect()
}

fn same(a: &str, b: &str) -> bool {
    // Constant time: how much of a secret matched must not show in how long the check took.
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn pairing_emoji(fp: &str, token: &str) -> Vec<&'static str> {
    let h = ring::digest::digest(&ring::digest::SHA256, format!("{fp}:{token}").as_bytes());
    h.as_ref()[..4].iter().map(|b| EMOJI[*b as usize % EMOJI.len()]).collect()
}

/// The Mac's name as people know it ("Jane's MacBook Pro"), else its host name. `OCTOMUX_HOST_NAME` sets it
/// (screenshots of the fixture world).
pub fn host_name() -> String {
    if let Ok(n) = std::env::var("OCTOMUX_HOST_NAME") {
        if !n.is_empty() {
            return n;
        }
    }
    if let Ok(o) = std::process::Command::new("/usr/sbin/scutil").args(["--get", "ComputerName"]).output() {
        let n = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if o.status.success() && !n.is_empty() {
            return n;
        }
    }
    let mut buf = [0u8; 256];
    unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    let n = String::from_utf8_lossy(&buf).trim_end_matches('\0').to_string();
    n.trim_end_matches(".local").to_string()
}

/// IPv4 addresses a phone may reach the Mac at: the local network first, then VPN ranges (Tailscale's
/// 100.64.0.0/10), loopback and link-local left out.
pub fn addresses() -> Vec<String> {
    let mut out: Vec<(u8, String)> = Vec::new();
    unsafe {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifap) != 0 {
            return vec![];
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_addr.is_null() && (*ifa.ifa_addr).sa_family as i32 == libc::AF_INET && ifa.ifa_flags & libc::IFF_UP as u32 != 0 {
                let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                let name = std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
                // Virtual machines' and containers' bridges: a phone can't reach those.
                let virtual_if = ["bridge", "vmnet", "vboxnet", "docker", "veth", "awdl", "llw", "anpi", "ap"].iter().any(|p| name.starts_with(p));
                if !ip.is_loopback() && !ip.is_link_local() && !virtual_if {
                    let o = ip.octets();
                    let vpn = o[0] == 100 && (64..128).contains(&o[1]);
                    let rank = if name.starts_with("en") && !vpn { 0 } else if vpn { 1 } else { 2 };
                    let s = ip.to_string();
                    if !out.iter().any(|(_, x)| x == &s) {
                        out.push((rank, s));
                    }
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    out.sort_by_key(|(r, _)| *r);
    out.into_iter().map(|(_, s)| s).collect()
}

impl Daemon {
    fn mobile_dir(&self) -> PathBuf {
        self.paths.home.join("mobile")
    }

    fn mobile_cfg(&self) -> Config {
        let mut c = self.mobile.cfg.lock().unwrap();
        if c.is_none() {
            let loaded = std::fs::read(self.mobile_dir().join("config.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
            *c = Some(loaded.unwrap_or_default());
        }
        c.clone().unwrap()
    }

    fn save_mobile_cfg(&self, cfg: Config) -> Result<()> {
        util::ensure_dir_0700(&self.mobile_dir())?;
        write_private(&self.mobile_dir().join("config.json"), &serde_json::to_vec_pretty(&cfg)?)?;
        *self.mobile.cfg.lock().unwrap() = Some(cfg);
        Ok(())
    }

    fn with_devices<T>(&self, f: impl FnOnce(&mut Vec<Device>) -> T, save: bool) -> T {
        let mut g = self.mobile.devices.lock().unwrap();
        if g.is_none() {
            let loaded = std::fs::read(self.mobile_dir().join("devices.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
            *g = Some(loaded.unwrap_or_default());
        }
        let list = g.as_mut().unwrap();
        let out = f(list);
        if save {
            let _ = util::ensure_dir_0700(&self.mobile_dir());
            if let Ok(b) = serde_json::to_vec_pretty(list) {
                let _ = write_private(&self.mobile_dir().join("devices.json"), &b);
            }
        }
        out
    }

    fn audit(&self, line: &str) {
        let _ = util::ensure_dir_0700(&self.mobile_dir());
        let path = self.mobile_dir().join("audit.log");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{} {line}", util::now_secs());
        }
        util::set_mode_0600(&path);
    }

    /// The Mac's TLS identity: made once (ECDSA P-256, self-signed) and kept in the data folder, 0600.
    fn mobile_identity(&self) -> Result<Arc<Identity>> {
        let mut g = self.mobile.identity.lock().unwrap();
        if let Some(i) = g.as_ref() {
            return Ok(i.clone());
        }
        let dir = self.mobile_dir();
        util::ensure_dir_0700(&dir)?;
        let (cp, kp) = (dir.join("identity.crt"), dir.join("identity.key"));
        let (cert, key) = match (std::fs::read(&cp), std::fs::read(&kp)) {
            (Ok(c), Ok(k)) if !c.is_empty() && !k.is_empty() => (c, k),
            _ => {
                let key = rcgen::KeyPair::generate()?;
                let mut params = rcgen::CertificateParams::new(vec!["octomux.local".to_string()])?;
                // A plain name: the certificate is visible to anyone who connects, the Mac's name needn't be.
                params.distinguished_name.push(rcgen::DnType::CommonName, "Octomux");
                let cert = params.self_signed(&key)?;
                let (c, k) = (cert.der().to_vec(), key.serialize_der());
                write_private(&kp, &k)?;
                write_private(&cp, &c)?;
                (c, k)
            }
        };
        let id = Arc::new(Identity { fingerprint: sha256_hex(&cert), cert, key });
        *g = Some(id.clone());
        Ok(id)
    }

    fn tls_config(&self) -> Result<Arc<rustls::ServerConfig>> {
        let id = self.mobile_identity()?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
            .with_no_client_auth()
            .with_single_cert(
                vec![rustls::pki_types::CertificateDer::from(id.cert.clone())],
                rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(id.key.clone())),
            )?;
        Ok(Arc::new(cfg))
    }

    /// At start: listen when phones are turned on.
    pub(super) fn mobile_start(self: &Arc<Self>) {
        self.start_live_activity_feed();
        self.start_widget_feed();
        if self.mobile_cfg().enabled {
            if let Err(e) = self.mobile_listen() {
                eprintln!("[mobile] not listening: {e:#}");
            }
        }
    }

    fn mobile_listen(self: &Arc<Self>) -> Result<()> {
        let cfg = self.mobile_cfg();
        let mut running = self.mobile.running.lock().unwrap();
        if running.as_ref().is_some_and(|r| r.port == cfg.port) {
            return Ok(());
        }
        if let Some(r) = running.take() {
            stop_listener(r);
        }
        let tls = self.tls_config()?;
        let listener = TcpListener::bind(("0.0.0.0", cfg.port)).with_context(|| format!("port {}", cfg.port))?;
        let port = listener.local_addr()?.port();
        let stop = Arc::new(AtomicBool::new(false));
        let fp = self.mobile_identity().map(|i| i.fingerprint.clone()).unwrap_or_default();
        let bonjour = bonjour::Advert::new(port, &fp);
        if bonjour.is_none() {
            eprintln!("[mobile] couldn't advertise on Bonjour; phones find the Mac by its last known addresses only");
        }
        *running = Some(Running { port, stop: stop.clone(), bonjour });
        eprintln!("[mobile] listening on port {port}");
        let d = self.clone();
        let open = Arc::new(AtomicU32::new(0));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                // One thread per connection: cap them, so a flood on the network can't use up the daemon.
                if open.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                    continue;
                }
                open.fetch_add(1, Ordering::SeqCst);
                let (d, tls, open) = (d.clone(), tls.clone(), open.clone());
                std::thread::spawn(move || {
                    let peer = stream.peer_addr().ok();
                    let r = d.serve_phone(stream, tls);
                    open.fetch_sub(1, Ordering::SeqCst);
                    if let Err(e) = r {
                        if std::env::var_os("OCTOMUX_TRACE_MOBILE").is_some() {
                            eprintln!("[mobile] {peer:?}: {e:#}");
                        }
                    }
                });
            }
        });
        Ok(())
    }

    fn mobile_stop(&self) {
        if let Some(r) = self.mobile.running.lock().unwrap().take() {
            stop_listener(r);
        }
        for c in self.mobile.conns.lock().unwrap().values() {
            let _ = c.tx.try_send(Out::Close);
        }
    }

    // MARK: control methods (the Mac app, over the daemon socket)

    pub(super) fn mobile_control(self: &Arc<Self>, method: &str, p: &Value) -> Result<Value> {
        match method {
            "mobile.status" => Ok(self.mobile_status()),
            "mobile.enable" => {
                let mut cfg = self.mobile_cfg();
                cfg.enabled = p.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                if let Some(port) = p.get("port").and_then(|v| v.as_u64()) {
                    cfg.port = port as u16;
                }
                self.save_mobile_cfg(cfg.clone())?;
                if cfg.enabled { self.mobile_listen()? } else { self.mobile_stop() }
                self.emit("mobile", json!({}));
                Ok(self.mobile_status())
            }
            "mobile.configure" => {
                let mut cfg = self.mobile_cfg();
                if let Some(u) = p.get("push_url").and_then(|v| v.as_str()) {
                    cfg.push_url = u.trim().to_string();
                }
                for (k, f) in [("notify_needs_input", &mut cfg.notify_needs_input), ("notify_done", &mut cfg.notify_done), ("notify_error", &mut cfg.notify_error), ("quiet_at_mac", &mut cfg.quiet_at_mac), ("notify_usage", &mut cfg.notify_usage)] {
                    if let Some(b) = p.get(k).and_then(|v| v.as_bool()) {
                        *f = b;
                    }
                }
                self.save_mobile_cfg(cfg)?;
                self.emit("mobile", json!({}));
                Ok(self.mobile_status())
            }
            "mobile.pair_start" => {
                let mut cfg = self.mobile_cfg();
                if !cfg.enabled {
                    cfg.enabled = true;
                    self.save_mobile_cfg(cfg)?;
                }
                self.mobile_listen()?;
                let token = b64url(&random_bytes(16));
                *self.mobile.pairing.lock().unwrap() = Some(Pairing { token, expires: util::now_secs() + PAIRING_TTL });
                self.emit("mobile", json!({}));
                Ok(self.mobile_status())
            }
            // You allow (or turn away) the phone that used the code.
            "mobile.pair_decide" => {
                let allow = p.get("allow").and_then(|v| v.as_bool()).unwrap_or(false);
                if let Some(a) = self.mobile.approval.lock().unwrap().as_mut().filter(|a| a.decision.is_none()) {
                    a.decision = Some(allow);
                }
                self.emit("mobile", json!({}));
                Ok(self.mobile_status())
            }
            "mobile.pair_cancel" => {
                *self.mobile.pairing.lock().unwrap() = None;
                self.emit("mobile", json!({}));
                Ok(self.mobile_status())
            }
            "mobile.revoke" => {
                let id = p.get("id").and_then(|v| v.as_str()).ok_or_else(|| anyhow!("missing param id"))?.to_string();
                let gone = self.with_devices(|l| { let n = l.len(); l.retain(|d| d.id != id); n != l.len() }, true);
                for c in self.mobile.conns.lock().unwrap().values().filter(|c| c.device_id == id) {
                    let _ = c.tx.try_send(Out::Close);
                }
                if gone {
                    self.audit(&format!("revoked {id}"));
                }
                self.emit("mobile", json!({}));
                Ok(self.mobile_status())
            }
            // What the push service would get for a device (development: delivered by `xcrun simctl push`).
            "mobile.push_preview" => {
                let id = p.get("device_id").and_then(|v| v.as_str()).unwrap_or("");
                let n = Notification {
                    session_id: p.get("session_id").and_then(|v| v.as_str()).unwrap_or("").into(),
                    project_id: p.get("project_id").and_then(|v| v.as_str()).unwrap_or("").into(),
                    kind: p.get("kind").and_then(|v| v.as_str()).unwrap_or("needs_input").into(),
                    title: p.get("title").and_then(|v| v.as_str()).unwrap_or("Claude needs input").into(),
                    body: p.get("body").and_then(|v| v.as_str()).unwrap_or("").into(),
                };
                let dev = self.with_devices(|l| l.iter().find(|d| d.id == id || id.is_empty()).cloned(), false).ok_or_else(|| anyhow!("no such device"))?;
                // A prompt to show, for testing: `{"prompt": {"kind": "question", "text": "…", "options": […]}}`.
                // Else what the session's agent waits for now, read as a real notification reads it.
                let prompt = p.get("prompt").map(|q| PendingPrompt {
                    kind: q["kind"].as_str().unwrap_or("permission").into(),
                    text: q["text"].as_str().unwrap_or("").into(),
                    options: q["options"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
                    detail: q["detail"].as_str().unwrap_or("").into(),
                }).or_else(|| self.session_copy(&n.session_id).ok().and_then(|s| self.transcript_for(&s)).and_then(|t| pending_prompt(&t)));
                Ok(apns_payload(&seal(&phone_notification(&n, prompt.as_ref()), &dev.push_key)?, &n.session_id))
            }
            _ => bail!("unknown method {method}"),
        }
    }

    fn mobile_status(&self) -> Value {
        let cfg = self.mobile_cfg();
        let running = self.mobile.running.lock().unwrap().as_ref().map(|r| r.port);
        let fp = self.mobile_identity().map(|i| i.fingerprint.clone()).unwrap_or_default();
        let name = host_name();
        let addrs = addresses();
        let connected: Vec<String> = self.mobile.conns.lock().unwrap().values().map(|c| c.device_id.clone()).collect();
        let devices: Vec<Value> = self.with_devices(|l| l.clone(), false).iter().map(|d| json!({
            "id": d.id, "name": d.name, "paired_at": d.paired_at, "last_seen": d.last_seen,
            "push": d.apns_token.is_some(), "connected": connected.contains(&d.id),
        })).collect();
        let pairing = {
            let mut g = self.mobile.pairing.lock().unwrap();
            if g.as_ref().is_some_and(|p| p.expires <= util::now_secs()) {
                *g = None;
            }
            g.as_ref().map(|p| {
                let link = json!({ "v": 1, "name": name, "fp": fp, "addrs": addrs, "port": running.unwrap_or(cfg.port), "token": p.token, "exp": p.expires });
                let url = format!("octomux://pair?d={}", b64url(&serde_json::to_vec(&link).unwrap()));
                json!({ "url": url, "emoji": pairing_emoji(&fp, &p.token), "expires_at": p.expires })
            })
        };
        let request = {
            let g = self.mobile.approval.lock().unwrap();
            g.as_ref().filter(|a| a.decision.is_none() && a.at + APPROVAL_TTL > util::now_secs())
                .map(|a| json!({ "name": a.name, "ip": a.ip, "at": a.at, "emoji": a.id.split(':').nth(1).map(|e| e.split(',').collect::<Vec<_>>()) }))
        };
        json!({
            "request": request,
            "enabled": cfg.enabled, "listening": running.is_some(), "port": running.unwrap_or(cfg.port), "fingerprint": fp,
            "name": name, "addresses": addrs, "devices": devices, "pairing": pairing, "push_url": cfg.push_url,
            "notify_needs_input": cfg.notify_needs_input, "notify_done": cfg.notify_done, "notify_error": cfg.notify_error, "quiet_at_mac": cfg.quiet_at_mac, "notify_usage": cfg.notify_usage, "at_mac": presence::at_mac(),
        })
    }

    // MARK: notifications

    /// A notification the daemon made (an agent finished, needs input, stopped on an error): to every paired
    /// phone with push, except one that has that session open right now.
    pub(super) fn mobile_notify(&self, n: &Notification) {
        let cfg = self.mobile_cfg();
        let wanted = match n.kind.as_str() {
            "needs_input" => cfg.notify_needs_input,
            "done" => cfg.notify_done,
            "error" => cfg.notify_error,
            _ => false,
        };
        if !wanted || cfg.push_url.is_empty() {
            return;
        }
        let stale: Vec<String> = std::mem::take(&mut *self.mobile.stale_tokens.lock().unwrap());
        if !stale.is_empty() {
            self.with_devices(|l| for d in l.iter_mut() { if d.apns_token.as_ref().is_some_and(|t| stale.contains(t)) { d.apns_token = None } }, true);
        }
        // What the agent waits for (its question, or the tool it wants to run with what it would do), or for a
        // finished turn its last words: read from the end of its transcript on the sending thread.
        let transcript = if matches!(n.kind.as_str(), "needs_input" | "done") { self.session_copy(&n.session_id).ok().and_then(|s| self.transcript_for(&s)) } else { None };
        let watching: Vec<String> = self.mobile.conns.lock().unwrap().values()
            .filter(|c| c.viewing.as_deref() == Some(n.session_id.as_str())).map(|c| c.device_id.clone()).collect();
        let targets: Vec<Device> = self.with_devices(|l| l.iter().filter(|d| d.apns_token.is_some() && !watching.contains(&d.id)).cloned().collect(), false);
        if targets.is_empty() {
            return;
        }
        // At the Mac: it notifies you there. A finished turn or an error isn't pushed; a waiting agent's push waits
        // until you leave (no input for two minutes, or the screen locked), unless it's answered first.
        let hold = cfg.quiet_at_mac && presence::at_mac();
        if hold && n.kind != "needs_input" {
            return;
        }
        if n.kind == "needs_input" {
            self.mobile.pushed_waiting.lock().unwrap().insert(n.session_id.clone());
            if hold {
                self.mobile.held_waiting.lock().unwrap().insert(n.session_id.clone());
            }
        }
        let (n, url, stale, held) = (n.clone(), cfg.push_url.clone(), self.mobile.stale_tokens.clone(), self.mobile.held_waiting.clone());
        std::thread::spawn(move || {
            if hold {
                let start = Instant::now();
                loop {
                    std::thread::sleep(Duration::from_secs(10));
                    if !held.lock().unwrap().contains(&n.session_id) || start.elapsed() > Duration::from_secs(4 * 3600) {
                        return;
                    }
                    if !presence::at_mac() {
                        held.lock().unwrap().remove(&n.session_id);
                        break;
                    }
                }
            }
            let mut body = phone_notification(&n, None);
            if let Some(p) = transcript {
                if n.kind == "needs_input" {
                    // The agent's line for the call can land in its transcript a few seconds after its status says
                    // it waits (Claude writes a question's call late): look again for a while.
                    for _ in 0..14 {
                        std::thread::sleep(Duration::from_millis(300));
                        if let Some(found) = pending_prompt(&p) {
                            body = phone_notification(&n, Some(&found));
                            break;
                        }
                    }
                } else if let Some(said) = last_reply(&p) {
                    body["summary"] = json!(said);
                }
            }
            send_pushes(&url, &targets, &body, &n.session_id, false, &stale);
        });
    }

    /// What a phone's Live Activity shows: how many agents wait, work, are done; with `titles`, up to three of them
    /// (the waiting ones first, oldest first). Field names are the phone's `AgentsAttributes.ContentState`.
    fn live_activity_state(&self, titles: bool) -> Value {
        let st = self.state.lock().unwrap();
        let shown: Vec<&Session> = st.sessions.iter()
            .filter(|s| s.placement != octomux_proto::control::Placement::Dock
                && !matches!(s.state, octomux_proto::control::SessionState::Stopped | octomux_proto::control::SessionState::Exited))
            .collect();
        let count = |a: Activity| shown.iter().filter(|s| s.activity == a).count();
        let kind_of = |s: &Session| -> String {
            s.profile_id.as_ref().and_then(|id| st.profiles.iter().find(|p| &p.id == id))
                .and_then(|p| serde_json::to_value(p.kind).ok()).and_then(|v| v.as_str().map(String::from))
                .unwrap_or_else(|| if s.agent_app.is_some() { "generic".into() } else { "terminal".into() })
        };
        // Every agent as its kind and status (no titles): the Lock Screen draws each one's tile. Waiting first
        // (oldest first), then working, then done; at most eight.
        let mut agents: Vec<&&Session> = shown.iter().filter(|s| matches!(s.activity, Activity::NeedsInput | Activity::Working | Activity::Done)).collect();
        let rank = |a: Activity| match a { Activity::NeedsInput => 0, Activity::Working => 1, _ => 2 };
        agents.sort_by_key(|s| (rank(s.activity), if s.activity == Activity::NeedsInput { s.last_activity_at as i64 } else { -(s.last_activity_at as i64) }));
        let agents: Vec<Value> = agents.iter().take(8).map(|s| json!({ "kind": kind_of(s),
            "status": match s.activity { Activity::NeedsInput => "waiting", Activity::Working => "working", _ => "done" } })).collect();
        // Since when the longest-waiting agent waits: the Lock Screen counts up from it without pushes.
        let oldest = shown.iter().filter(|s| s.activity == Activity::NeedsInput).map(|s| s.last_activity_at).min();
        let mut rows: Vec<Value> = Vec::new();
        if titles {
            let mut list: Vec<&&Session> = shown.iter().filter(|s| matches!(s.activity, Activity::NeedsInput | Activity::Working)).collect();
            list.sort_by_key(|s| (s.activity != Activity::NeedsInput, if s.activity == Activity::NeedsInput { s.last_activity_at as i64 } else { -(s.last_activity_at as i64) }));
            for s in list.into_iter().take(3) {
                let title = if !s.custom_title.is_empty() { s.custom_title.clone() } else if !s.agent_title.is_empty() { s.agent_title.clone() } else { s.title.clone() };
                let kind = kind_of(s);
                let status = if s.activity == Activity::NeedsInput { "waiting" } else { "working" };
                rows.push(json!({ "title": title.chars().take(60).collect::<String>(), "kind": kind, "status": status, "since": s.last_activity_at }));
            }
        }
        json!({ "waiting": count(Activity::NeedsInput), "working": count(Activity::Working), "done": count(Activity::Done), "rows": rows,
            "agents": agents, "oldest": oldest })
    }

    /// What a phone's widgets show (sealed in a background push, so titles are fine): the agents (waiting, then
    /// working, then done), up to six rows with titles, and each agent's 5-hour and weekly usage. Field names are
    /// the phone's `WidgetSnapshot` (snake case).
    fn widget_state(&self) -> Value {
        let st = self.state.lock().unwrap();
        let shown: Vec<&Session> = st.sessions.iter()
            .filter(|s| s.placement != octomux_proto::control::Placement::Dock
                && !matches!(s.state, octomux_proto::control::SessionState::Stopped | octomux_proto::control::SessionState::Exited))
            .collect();
        let kind_of = |s: &Session| -> String {
            s.profile_id.as_ref().and_then(|id| st.profiles.iter().find(|p| &p.id == id))
                .and_then(|p| serde_json::to_value(p.kind).ok()).and_then(|v| v.as_str().map(String::from))
                .unwrap_or_else(|| if s.agent_app.is_some() { "generic".into() } else { "terminal".into() })
        };
        let rank = |a: Activity| match a { Activity::NeedsInput => 0, Activity::Working => 1, _ => 2 };
        let mut list: Vec<&&Session> = shown.iter().filter(|s| matches!(s.activity, Activity::NeedsInput | Activity::Working | Activity::Done)).collect();
        list.sort_by_key(|s| (rank(s.activity), if s.activity == Activity::NeedsInput { s.last_activity_at as i64 } else { -(s.last_activity_at as i64) }));
        let status = |s: &Session| match s.activity { Activity::NeedsInput => "waiting", Activity::Working => "working", _ => "done" };
        let agents: Vec<Value> = list.iter().take(8).map(|s| json!({ "kind": kind_of(s), "status": status(s) })).collect();
        let rows: Vec<Value> = list.iter().take(6).map(|s| {
            let title = if !s.custom_title.is_empty() { s.custom_title.clone() } else if !s.agent_title.is_empty() { s.agent_title.clone() } else { s.title.clone() };
            json!({ "id": s.id, "title": title.chars().take(60).collect::<String>(), "kind": kind_of(s), "status": status(s), "since": s.last_activity_at })
        }).collect();
        let mut profiles: Vec<_> = st.profiles.iter().collect();
        profiles.sort_by_key(|p| p.sort);
        let mut usage: Vec<Value> = Vec::new();
        for p in profiles {
            for (label, windows) in [("5h", ["five_hour", "primary"]), ("week", ["seven_day", "secondary"])] {
                if let Some(u) = st.usage.iter().find(|u| u.profile_id == p.id && windows.contains(&u.window.as_str())) {
                    let kind = serde_json::to_value(p.kind).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
                    usage.push(json!({ "name": p.name, "kind": kind, "window": label, "pct": u.used_percent, "resets_at": u.resets_at }));
                }
            }
        }
        let count = |a: Activity| shown.iter().filter(|s| s.activity == a).count();
        json!({ "mac": host_name(), "device_id": "", "updated": util::now_secs(), "waiting": count(Activity::NeedsInput), "working": count(Activity::Working),
            "done": count(Activity::Done), "agents": agents, "rows": rows, "usage": usage })
    }

    /// Keeps phones' widgets current while their app isn't open: a sealed background push when what they'd show
    /// changed, at most every five minutes per phone (iOS throttles background pushes anyway).
    fn start_widget_feed(self: &Arc<Self>) {
        if self.mobile.widget_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let d = self.clone();
        let (tx, rx): (Sender<String>, Receiver<String>) = channel();
        d.subs.lock().unwrap().push(tx);
        std::thread::spawn(move || {
            let mut sent: HashMap<String, (Value, Instant)> = HashMap::new();
            loop {
                match rx.recv_timeout(Duration::from_secs(30)) {
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    _ => while rx.try_recv().is_ok() {},
                }
                let cfg = d.mobile_cfg();
                if cfg.push_url.is_empty() {
                    continue;
                }
                let connected: Vec<String> = d.mobile.conns.lock().unwrap().values().map(|c| c.device_id.clone()).collect();
                let targets: Vec<Device> = d.with_devices(|l| l.iter().filter(|x| x.apns_token.is_some() && !connected.contains(&x.id)).cloned().collect(), false);
                if targets.is_empty() {
                    continue;
                }
                let mut snap = d.widget_state();
                let mut content = snap.clone();
                content["updated"] = json!(0);
                for dev in targets {
                    match sent.get(&dev.id) {
                        Some((last, _)) if *last == content => continue,
                        Some((_, at)) if at.elapsed() < Duration::from_secs(300) => continue,
                        _ => {}
                    }
                    snap["updated"] = json!(util::now_secs());
                    let body = json!({ "session_id": "", "project_id": "", "kind": "widget", "title": "", "body": "", "widget": snap });
                    send_pushes(&cfg.push_url, std::slice::from_ref(&dev), &body, "widget", true, &d.mobile.stale_tokens);
                    sent.insert(dev.id.clone(), (content.clone(), Instant::now()));
                }
            }
        });
    }

    /// Keeps phones' Live Activities current: on each state change (at most every 5 s per phone, at once when one
    /// more agent waits) a push to the phones not connected (an open app updates its own); once nothing waits or
    /// works for 10 minutes, the Live Activity ends.
    fn start_live_activity_feed(self: &Arc<Self>) {
        if self.mobile.la_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let d = self.clone();
        let (tx, rx): (Sender<String>, Receiver<String>) = channel();
        d.subs.lock().unwrap().push(tx);
        std::thread::spawn(move || {
            let mut sent: HashMap<String, (Value, Instant)> = HashMap::new();
            let mut quiet_since: Option<Instant> = None;
            loop {
                match rx.recv_timeout(Duration::from_secs(5)) {
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    _ => while rx.try_recv().is_ok() {},
                }
                let cfg = d.mobile_cfg();
                let devices: Vec<Device> = d.with_devices(|l| l.iter().filter(|x| x.la_token.is_some()).cloned().collect(), false);
                if cfg.push_url.is_empty() || devices.is_empty() {
                    sent.clear();
                    quiet_since = None;
                    continue;
                }
                let counts = d.live_activity_state(false);
                let busy = counts["waiting"].as_u64().unwrap_or(0) + counts["working"].as_u64().unwrap_or(0) > 0;
                if busy {
                    quiet_since = None;
                } else if quiet_since.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(600) {
                    // Quiet for a while: end them, and forget the tokens (an ended activity takes no more pushes).
                    for dev in &devices {
                        let token = dev.la_token.clone().unwrap_or_default();
                        let end = json!({ "event": "end", "content-state": counts, "timestamp": util::now_secs(), "dismissal-date": util::now_secs() });
                        send_live_activity(&cfg.push_url, &token, dev.apns_env.as_deref(), &end, false);
                        sent.remove(&token);
                    }
                    let ids: Vec<String> = devices.iter().map(|x| x.id.clone()).collect();
                    d.with_devices(|l| for x in l.iter_mut() { if ids.contains(&x.id) { x.la_token = None } }, true);
                    quiet_since = None;
                    continue;
                }
                let connected: Vec<String> = d.mobile.conns.lock().unwrap().values().map(|c| c.device_id.clone()).collect();
                let full = d.live_activity_state(true);
                for dev in devices.iter().filter(|x| !connected.contains(&x.id)) {
                    let token = dev.la_token.clone().unwrap_or_default();
                    let content = if dev.la_titles { &full } else { &counts };
                    let (urgent, due) = match sent.get(&token) {
                        Some((last, _)) if last == content => continue,
                        Some((last, at)) => (content["waiting"].as_u64() > last["waiting"].as_u64(), at.elapsed() >= Duration::from_secs(5)),
                        None => (content["waiting"].as_u64().unwrap_or(0) > 0, true),
                    };
                    if !urgent && !due {
                        continue;
                    }
                    let update = json!({ "event": "update", "content-state": content, "timestamp": util::now_secs() });
                    match send_live_activity(&cfg.push_url, &token, dev.apns_env.as_deref(), &update, urgent) {
                        Some(410) => {
                            let id = dev.id.clone();
                            d.with_devices(|l| if let Some(x) = l.iter_mut().find(|x| x.id == id) { x.la_token = None }, true);
                        }
                        _ => { sent.insert(token, (content.clone(), Instant::now())); }
                    }
                }
            }
        });
    }

    /// A usage reading moved: past 90% of a 5-hour or weekly window, phones hear it once (with when it resets);
    /// back under 50% after that (it reset), they hear that too. Not while you're at the Mac (its usage meter is
    /// in front of you).
    pub(super) fn mobile_usage_changed(&self, profile_id: &str, window: &str, before: f64, after: f64, resets_at: Option<i64>) {
        let label = match window {
            "five_hour" | "primary" => "5-hour",
            "seven_day" | "secondary" => "weekly",
            _ => return,
        };
        let key = format!("{profile_id}:{window}");
        let alerted = self.mobile.usage_alerted.lock().unwrap().contains(&key);
        let alert = usage_alert(&self.profile_name(profile_id), label, before, after, resets_at, util::now_secs() as i64, alerted);
        // Remembered whether or not it's pushed below (off, at the Mac): one alert per time past 90%, until it reset.
        {
            let mut a = self.mobile.usage_alerted.lock().unwrap();
            if after >= 90.0 { a.insert(key); } else if after < 50.0 { a.remove(&key); }
        }
        let Some((title, body)) = alert else {
            return;
        };
        let cfg = self.mobile_cfg();
        if !cfg.notify_usage || cfg.push_url.is_empty() || (cfg.quiet_at_mac && presence::at_mac()) {
            return;
        }
        let targets: Vec<Device> = self.with_devices(|l| l.iter().filter(|d| d.apns_token.is_some()).cloned().collect(), false);
        if targets.is_empty() {
            return;
        }
        let body = json!({ "session_id": "", "project_id": "", "kind": "usage", "title": title, "body": body });
        let (url, stale, collapse) = (cfg.push_url.clone(), self.mobile.stale_tokens.clone(), format!("usage-{profile_id}-{window}"));
        std::thread::spawn(move || send_pushes(&url, &targets, &body, &collapse, false, &stale));
    }

    fn profile_name(&self, id: &str) -> String {
        self.state.lock().unwrap().profiles.iter().find(|p| p.id == id).map(|p| p.name.clone()).unwrap_or_else(|| "Agent".into())
    }

    /// The agent stopped waiting (answered anywhere): phones that were told take their notification back (a
    /// silent push the app handles; nothing shows).
    pub(super) fn mobile_waiting_ended(&self, session_id: &str) {
        // A push still held for your leaving the Mac is dropped: it was answered.
        let was_held = self.mobile.held_waiting.lock().unwrap().remove(session_id);
        if !self.mobile.pushed_waiting.lock().unwrap().remove(session_id) || was_held {
            return;
        }
        let cfg = self.mobile_cfg();
        if cfg.push_url.is_empty() {
            return;
        }
        let targets: Vec<Device> = self.with_devices(|l| l.iter().filter(|d| d.apns_token.is_some()).cloned().collect(), false);
        let body = json!({ "session_id": session_id, "project_id": "", "kind": "clear", "title": "", "body": "" });
        let (url, stale, sid) = (cfg.push_url.clone(), self.mobile.stale_tokens.clone(), session_id.to_string());
        std::thread::spawn(move || send_pushes(&url, &targets, &body, &sid, true, &stale));
    }

    // MARK: phone connections

    fn serve_phone(self: &Arc<Self>, tcp: TcpStream, tls: Arc<rustls::ServerConfig>) -> Result<()> {
        let peer: SocketAddr = tcp.peer_addr()?;
        if self.blocked(peer.ip()) {
            bail!("too many failed attempts");
        }
        // Not signed in yet: counted apart, few at a time, and given a fixed time to sign in that nothing extends.
        if self.mobile.unauthenticated.fetch_add(1, Ordering::SeqCst) >= MAX_UNAUTHENTICATED {
            self.mobile.unauthenticated.fetch_sub(1, Ordering::SeqCst);
            bail!("too many connections waiting to sign in");
        }
        let counted = Arc::new(AtomicBool::new(true));
        let uncount = |d: &Daemon, c: &AtomicBool| if c.swap(false, Ordering::SeqCst) { d.mobile.unauthenticated.fetch_sub(1, Ordering::SeqCst); };
        let started = Instant::now();
        // The handshakes read with a per-read timeout; a watchdog bounds them as a whole (a byte every few seconds
        // would otherwise hold the connection for ever).
        let handshaking = Arc::new(AtomicBool::new(true));
        {
            let (h, t) = (handshaking.clone(), tcp.try_clone()?);
            std::thread::spawn(move || {
                std::thread::sleep(AUTH_DEADLINE);
                if h.load(Ordering::SeqCst) {
                    let _ = t.shutdown(std::net::Shutdown::Both);
                }
            });
        }
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(Duration::from_secs(5)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(10)))?;
        let conn = rustls::ServerConnection::new(tls)?;
        let stream = rustls::StreamOwned::new(conn, tcp);
        let config = tungstenite::protocol::WebSocketConfig {
            max_message_size: Some(MAX_INCOMING),
            max_frame_size: Some(MAX_INCOMING),
            max_write_buffer_size: 64 << 20,
            ..Default::default()
        };
        let hs = tungstenite::accept_with_config(stream, Some(config));
        handshaking.store(false, Ordering::SeqCst);
        let mut ws = match hs {
            Ok(ws) => ws,
            Err(e) => {
                uncount(self, &counted);
                bail!("handshake: {e}");
            }
        };
        ws.get_ref().sock.set_read_timeout(Some(Duration::from_millis(15)))?;

        let (tx, rx) = sync_channel::<Out>(OUT_QUEUE);
        let overloaded = Arc::new(AtomicBool::new(false));
        let conn_id = self.mobile.next_conn.fetch_add(1, Ordering::SeqCst);
        let mut session = PhoneConn { d: self.clone(), conn_id, device: None, tx: tx.clone(), streams: HashMap::new(),
            next_stream: Arc::new(AtomicU32::new(1)), peer: peer.ip(), overloaded: overloaded.clone(), subscribed: false,
            pending: None, pending_req: None };
        let mut last_rx = Instant::now();
        let mut last_ping = Instant::now();
        let r = (|| -> Result<()> {
            loop {
                match ws.read() {
                    Ok(tungstenite::Message::Text(t)) => {
                        last_rx = Instant::now();
                        if let Some(reply) = session.on_text(&t) {
                            ws.send(tungstenite::Message::Text(reply))?;
                        }
                        // Before signing in, one try per connection: anything but a good `pair` / `auth` ends it.
                        if session.device.is_none() && session.pending.is_none() {
                            return Ok(());
                        }
                        if session.device.is_some() {
                            uncount(self, &counted);
                        }
                    }
                    Ok(tungstenite::Message::Binary(b)) => {
                        if session.device.is_none() {
                            return Ok(());
                        }
                        last_rx = Instant::now();
                        session.on_binary(&b);
                    }
                    Ok(tungstenite::Message::Close(_)) => return Ok(()),
                    Ok(_) => last_rx = Instant::now(),
                    Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                    Err(e) => return Err(e.into()),
                }
                if session.pending.is_some() {
                    if let Some(reply) = session.poll_pending() {
                        ws.send(tungstenite::Message::Text(reply))?;
                        if session.device.is_none() {
                            return Ok(());
                        }
                        uncount(self, &counted);
                    }
                }
                // A pairing waiting for you on the Mac gets its two minutes; anything else must sign in at once.
                let deadline = if session.pending.is_some() { Duration::from_secs(APPROVAL_TTL + 5) } else { AUTH_DEADLINE };
                if session.device.is_none() && started.elapsed() > deadline {
                    bail!("no auth");
                }
                if overloaded.load(Ordering::SeqCst) {
                    bail!("the phone isn't reading");
                }
                let mut wrote = false;
                while let Ok(o) = rx.try_recv() {
                    match o {
                        Out::Text(t) => ws.write(tungstenite::Message::Text(t))?,
                        Out::Binary(b) => ws.write(tungstenite::Message::Binary(b))?,
                        Out::Close => {
                            let _ = ws.close(None);
                            let _ = ws.flush();
                            return Ok(());
                        }
                    }
                    wrote = true;
                }
                if last_ping.elapsed() > Duration::from_secs(15) {
                    ws.write(tungstenite::Message::Ping(Vec::new()))?;
                    last_ping = Instant::now();
                    wrote = true;
                }
                if wrote {
                    match ws.flush() {
                        Ok(()) => {}
                        Err(tungstenite::Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                if last_rx.elapsed() > Duration::from_secs(45) {
                    bail!("phone went quiet");
                }
            }
        })();
        session.close();
        uncount(self, &counted);
        r
    }

    fn blocked(&self, ip: IpAddr) -> bool {
        let f = self.mobile.failures.lock().unwrap();
        f.get(&ip).is_some_and(|(n, t)| *n >= 10 && t.elapsed() < Duration::from_secs(600))
    }

    fn failed_attempt(&self, ip: IpAddr, what: &str) {
        let mut f = self.mobile.failures.lock().unwrap();
        let e = f.entry(ip).or_insert((0, Instant::now()));
        if e.1.elapsed() > Duration::from_secs(600) {
            *e = (0, Instant::now());
        }
        e.0 += 1;
        e.1 = Instant::now();
        drop(f);
        self.audit(&format!("failed {what} from {ip}"));
        std::thread::sleep(Duration::from_millis(300));
    }

    /// What the phone lists: workspaces, projects, profiles (name and kind only), sessions and usage.
    fn phone_state(&self) -> Value {
        fn pick(v: Value, keys: &[&str]) -> Value {
            let mut m = serde_json::Map::new();
            if let Value::Object(o) = v {
                for k in keys {
                    if let Some(x) = o.get(*k) {
                        m.insert((*k).to_string(), x.clone());
                    }
                }
            }
            Value::Object(m)
        }
        let st = self.state.lock().unwrap();
        fn ser<T: Serialize>(x: &T) -> Value {
            serde_json::to_value(x).unwrap_or_default()
        }
        let workspaces: Vec<Value> = st.workspaces.iter().map(|w| pick(ser(w), &["id", "name", "color", "sort"])).collect();
        let projects: Vec<Value> = st.projects.iter().map(|p| pick(ser(p), &["id", "workspace_id", "name", "path", "color", "sort", "archived"])).collect();
        let profiles: Vec<Value> = st.profiles.iter().map(|p| pick(ser(p), &["id", "name", "icon", "kind", "enabled", "pinned", "sort"])).collect();
        let sessions: Vec<Value> = st.sessions.iter().map(|s| pick(ser(s), &["id", "project_id", "kind", "profile_id", "title", "custom_title", "cwd", "state",
            "activity", "unread", "last_activity_at", "worktree", "agent_title", "agent_app", "first_prompt", "placement"])).collect();
        let usage: Vec<Value> = st.usage.iter().map(|u| pick(ser(u), &["profile_id", "window", "used_percent", "resets_at"])).collect();
        json!({ "host": { "name": host_name(), "home": util::home_dir() }, "workspaces": workspaces, "projects": projects,
            "profiles": profiles, "sessions": sessions, "usage": usage })
    }

    fn session_copy(&self, id: &str) -> Result<Session> {
        self.state.lock().unwrap().sessions.iter().find(|s| s.id == id).cloned().ok_or_else(|| anyhow!("no such session"))
    }

    /// The folder a session works in: its worktree, else its project's folder, else its own.
    fn session_folder(&self, s: &Session) -> String {
        if let Some(w) = &s.worktree {
            return w.clone();
        }
        let st = self.state.lock().unwrap();
        st.projects.iter().find(|p| p.id == s.project_id).map(|p| p.path.clone()).unwrap_or_else(|| s.cwd.clone())
    }

    /// The session's transcript: the one the daemon follows (hooks, a running Codex's rollout), else the
    /// agent's conversation file where its profile keeps them.
    fn transcript_for(&self, s: &Session) -> Option<PathBuf> {
        if let Some(p) = &s.transcript_path {
            if Path::new(p).exists() {
                return Some(PathBuf::from(p));
            }
        }
        let prof = { self.state.lock().unwrap().profiles.iter().find(|p| Some(&p.id) == s.profile_id.as_ref()).cloned() }?;
        let id = s.agent_session_id.clone().unwrap_or_default();
        let env = |k: &str| prof.env.get(k).map(|v| PathBuf::from(util::expand_tilde(v)));
        match prof.kind {
            AgentKind::Antigravity if !id.is_empty() => {
                let f = util::home_dir().join(format!(".gemini/antigravity-cli/brain/{id}/.system_generated/logs/transcript.jsonl"));
                f.exists().then_some(f)
            }
            AgentKind::Claude if !id.is_empty() => {
                let projects = env("CLAUDE_CONFIG_DIR").unwrap_or_else(|| util::home_dir().join(".claude")).join("projects");
                std::fs::read_dir(projects).ok()?.flatten().map(|d| d.path().join(format!("{id}.jsonl"))).find(|f| f.exists())
            }
            AgentKind::Codex => {
                let home = env("CODEX_HOME").unwrap_or_else(|| util::home_dir().join(".codex"));
                agents::find_rollout(&home, &id, &s.cwd, s.created_at).map(PathBuf::from)
            }
            _ => None,
        }
    }
}

fn stop_listener(r: Running) {
    drop(r.bonjour);
    r.stop.store(true, Ordering::SeqCst);
    // Wake the accept loop so it sees the flag.
    let _ = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], r.port)), Duration::from_millis(300));
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Sends one sealed payload to each device through the push service. `background`: a silent push for the app
/// (taking a notification back), not an alert.
/// What to tell phones when a usage window moved: past 90% once (with when it resets), and back under 50% after
/// that (it reset); nothing in between, so a reading going 89 ↔ 91 doesn't repeat it.
/// `alerted`: phones were already told this window is past 90% (until it resets).
fn usage_alert(name: &str, label: &str, before: f64, after: f64, resets_at: Option<i64>, now: i64, alerted: bool) -> Option<(String, String)> {
    if before < 90.0 && after >= 90.0 && !alerted {
        let left = resets_at.map(|t| t - now).filter(|d| *d > 0).map(|d| {
            if d >= 3600 { format!(" · resets in {}h {}m", d / 3600, d % 3600 / 60) } else { format!(" · resets in {}m", (d / 60).max(1)) }
        }).unwrap_or_default();
        Some((format!("{name} {label} limit at {}%", after.round()), format!("Used {}% of its {label} window{left}.", after.round())))
    } else if (alerted || before >= 90.0) && after < 50.0 {
        Some((format!("{name} is back"), format!("Its {label} limit reset.")))
    } else {
        None
    }
}

/// One Live Activity push (its content is not sealed: Apple shows it as sent). Returns the push service's status
/// when it refused (410: the activity is gone).
fn send_live_activity(url: &str, token: &str, env: Option<&str>, activity: &Value, urgent: bool) -> Option<u16> {
    let agent = ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(10)).build();
    let req = json!({ "token": token, "env": env.unwrap_or("production"), "type": "liveactivity", "payload": "",
        "activity": activity, "priority": if urgent { 10 } else { 5 } });
    match agent.post(url).send_json(req) {
        Ok(_) => None,
        Err(ureq::Error::Status(code, _)) => Some(code),
        Err(e) => {
            eprintln!("[mobile] live activity push failed: {e}");
            None
        }
    }
}

fn send_pushes(url: &str, targets: &[Device], body: &Value, collapse: &str, background: bool, stale: &Mutex<Vec<String>>) {
    let agent = ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(10)).build();
    for dev in targets {
        let Ok(payload) = seal(body, &dev.push_key) else { continue };
        let token = dev.apns_token.clone().unwrap_or_default();
        let mut req = json!({ "token": token, "env": dev.apns_env.clone().unwrap_or_else(|| "production".into()),
            "payload": payload, "collapse_id": collapse });
        if background {
            req["type"] = json!("background");
        }
        match agent.post(url).send_json(req) {
            Ok(_) => {}
            Err(ureq::Error::Status(410, _)) => stale.lock().unwrap().push(token),
            Err(e) => eprintln!("[mobile] push failed: {e}"),
        }
    }
}

/// The agent's last words in its (Claude or Codex) transcript, one line of at most 180 characters, markdown out.
pub fn last_reply(path: &Path) -> Option<String> {
    use std::io::Seek;
    let mut f = std::fs::File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    f.seek(std::io::SeekFrom::Start(size.saturating_sub(128 * 1024))).ok()?;
    let mut text = String::new();
    f.read_to_string(&mut text).ok();
    let mut last = None;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let said = if v["type"] == "assistant" {
            v.pointer("/message/content").and_then(|c| c.as_array()).and_then(|a| {
                a.iter().rev().find(|p| p["type"] == "text").and_then(|p| p["text"].as_str()).map(String::from)
            })
        } else if v["type"] == "response_item" && v.pointer("/payload/role") == Some(&json!("assistant")) {
            v.pointer("/payload/content").and_then(|c| c.as_array()).and_then(|a| a.iter().rev().find_map(|p| p["text"].as_str()).map(String::from))
        } else {
            None
        };
        if let Some(t) = said.filter(|t| !t.trim().is_empty()) {
            last = Some(t);
        }
    }
    let mut one = last?.replace('\n', " ");
    for m in ["**", "__", "`", "### ", "## ", "# "] {
        one = one.replace(m, "");
    }
    let one = one.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(if one.chars().count() > 180 { format!("{}…", one.chars().take(179).collect::<String>()) } else { one })
}

/// What an agent waits for, read from the end of its (Claude) transcript: its newest tool call without a result.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingPrompt {
    /// `question` (AskUserQuestion: `text` and its answers) or `permission` (`text` = "Bash(git status)").
    pub kind: String,
    pub text: String,
    pub options: Vec<String>,
    /// For a permission: what it would do, in a few lines (the whole command, or the edit's first changed lines).
    pub detail: String,
}

pub fn pending_prompt(path: &Path) -> Option<PendingPrompt> {
    use std::io::Seek;
    let mut f = std::fs::File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    f.seek(std::io::SeekFrom::Start(size.saturating_sub(256 * 1024))).ok()?;
    let mut text = String::new();
    f.read_to_string(&mut text).ok();
    let mut calls: Vec<(String, String, Value)> = Vec::new();
    let mut done = std::collections::HashSet::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let Some(parts) = v.pointer("/message/content").and_then(|c| c.as_array()) else { continue };
        for p in parts {
            match p.get("type").and_then(|t| t.as_str()) {
                Some("tool_use") => calls.push((
                    p["id"].as_str().unwrap_or("").to_string(),
                    p["name"].as_str().unwrap_or("Tool").to_string(),
                    p.get("input").cloned().unwrap_or_default(),
                )),
                Some("tool_result") => { done.insert(p["tool_use_id"].as_str().unwrap_or("").to_string()); }
                _ => {}
            }
        }
    }
    let (_, name, input) = calls.into_iter().rev().find(|(id, _, _)| !done.contains(id))?;
    if name == "AskUserQuestion" {
        let q = input.pointer("/questions/0")?;
        let options = q["options"].as_array().map(|a| a.iter().filter_map(|o| o["label"].as_str().map(String::from)).collect()).unwrap_or_default();
        return Some(PendingPrompt { kind: "question".into(), text: q["question"].as_str()?.to_string(), options, detail: String::new() });
    }
    let detail = ["command", "file_path", "pattern", "url", "path", "description"].iter()
        .find_map(|k| input[*k].as_str()).map(|d| d.lines().next().unwrap_or("").chars().take(120).collect::<String>()).unwrap_or_default();
    let home = util::home_dir().to_string_lossy().to_string();
    let clip = |s: &str, n: usize| if s.chars().count() > n { format!("{}…", s.chars().take(n - 1).collect::<String>()) } else { s.to_string() };
    // More than the first line: the whole command, or the edit's first lines out and in.
    let more = if let Some(cmd) = input["command"].as_str().filter(|c| c.contains('\n') || c.chars().count() > 60) {
        clip(cmd, 400)
    } else if let (Some(old), Some(new)) = (input["old_string"].as_str(), input["new_string"].as_str()) {
        let first = |s: &str| s.lines().take(3).map(|l| clip(l, 80)).collect::<Vec<_>>();
        first(old).iter().map(|l| format!("− {l}")).chain(first(new).iter().map(|l| format!("+ {l}"))).collect::<Vec<_>>().join("\n")
    } else if let Some(content) = input["content"].as_str() {
        content.lines().take(4).map(|l| clip(l, 80)).collect::<Vec<_>>().join("\n")
    } else {
        String::new()
    };
    let text = if detail.is_empty() { name } else { format!("{name}({})", clip(&detail, 60).replace(&home, "~")) };
    Some(PendingPrompt { kind: "permission".into(), text, options: vec![], detail: more })
}

/// The notification as the phone gets it: with what the agent waits for, when known.
fn phone_notification(n: &Notification, p: Option<&PendingPrompt>) -> Value {
    let mut v = serde_json::to_value(n).unwrap_or_default();
    if let Some(p) = p {
        v["prompt_kind"] = json!(p.kind);
        v["prompt"] = json!(p.text);
        v["options"] = json!(p.options);
        if !p.detail.is_empty() {
            v["detail"] = json!(p.detail);
        }
    }
    v
}

/// `nonce(12) || ciphertext || tag(16)`, base64: OctomuxKit's `PushCrypto.open` reads it.
fn seal(n: &impl Serialize, key_b64: &str) -> Result<String> {
    use ring::aead;
    let key = b64_decode(key_b64).filter(|k| k.len() == 32).ok_or_else(|| anyhow!("bad push key"))?;
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_256_GCM, &key).map_err(|_| anyhow!("key"))?);
    let nonce_bytes: [u8; 12] = random_bytes(12).try_into().unwrap();
    let mut buf = serde_json::to_vec(n)?;
    key.seal_in_place_append_tag(aead::Nonce::assume_unique_for_key(nonce_bytes), aead::Aad::empty(), &mut buf).map_err(|_| anyhow!("seal"))?;
    let mut out = nonce_bytes.to_vec();
    out.extend_from_slice(&buf);
    Ok(b64(&out))
}

/// The APNs payload the push service sends: a placeholder the phone's notification extension replaces with
/// the opened content.
fn apns_payload(sealed: &str, session_id: &str) -> Value {
    json!({ "aps": { "alert": { "title": "Octomux", "body": "An agent needs you" }, "sound": "default", "mutable-content": 1,
        "thread-id": session_id }, "e": sealed })
}

/// One connected phone.
struct PhoneConn {
    d: Arc<Daemon>,
    conn_id: u64,
    device: Option<String>,
    tx: SyncSender<Out>,
    streams: HashMap<u32, Arc<Mutex<UnixStream>>>,
    next_stream: Arc<AtomicU32>,
    peer: IpAddr,
    /// Set when the outgoing queue filled up: the connection is closed.
    overloaded: Arc<AtomicBool>,
    subscribed: bool,
    /// A pairing waiting for the Mac's answer: (approval id, phone name), and the request's id to reply to.
    pending: Option<(String, String)>,
    pending_req: Option<Value>,
}

/// Queues a message for the phone. False when the connection is gone or the phone stopped reading (then marked
/// overloaded, which closes it).
fn push_out(tx: &SyncSender<Out>, overloaded: &AtomicBool, o: Out) -> bool {
    match tx.try_send(o) {
        Ok(()) => true,
        Err(TrySendError::Full(_)) => {
            overloaded.store(true, Ordering::SeqCst);
            false
        }
        Err(TrySendError::Disconnected(_)) => false,
    }
}

impl PhoneConn {
    fn close(&mut self) {
        self.d.mobile.conns.lock().unwrap().remove(&self.conn_id);
        for (_, s) in self.streams.drain() {
            let _ = s.lock().unwrap().shutdown(std::net::Shutdown::Both);
        }
    }

    fn on_text(&mut self, text: &str) -> Option<String> {
        let req: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(_) => return Some(json!({ "id": 0, "error": "bad request" }).to_string()),
        };
        let id = req.get("id").cloned().unwrap_or(json!(0));
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let params = req.get("params").cloned().unwrap_or(json!({}));
        let r = if self.device.is_none() { self.unauthenticated(&method, &params) } else { self.call(&method, &params) };
        if self.pending.is_some() && self.pending_req.is_none() {
            // Answered once the Mac decides (poll_pending).
            self.pending_req = Some(id);
            return None;
        }
        Some(match r {
            Ok(v) => json!({ "id": id, "result": v }).to_string(),
            Err(e) => json!({ "id": id, "error": format!("{e:#}") }).to_string(),
        })
    }

    fn welcome(&self, device_id: &str) -> Value {
        // The addresses now, so a phone learns of a VPN set up after it paired (it tries them all at once).
        json!({ "version": PROTOCOL, "capabilities": CAPABILITIES, "device_id": device_id,
            "host": { "name": host_name(), "home": util::home_dir() }, "addrs": addresses() })
    }

    fn register(&mut self, device_id: &str) {
        self.device = Some(device_id.to_string());
        self.d.mobile.conns.lock().unwrap().insert(self.conn_id, Conn { device_id: device_id.to_string(), viewing: None, tx: self.tx.clone() });
        // A revoke that ran between the check and the line above found no connection to close: check again.
        if !self.d.with_devices(|l| l.iter().any(|d| d.id == device_id), false) {
            self.device = None;
            return;
        }
        let now = util::now_secs();
        self.d.with_devices(|l| if let Some(dev) = l.iter_mut().find(|x| x.id == device_id) { dev.last_seen = now }, true);
        self.d.emit("mobile", json!({}));
    }

    fn unauthenticated(&mut self, method: &str, p: &Value) -> Result<Value> {
        let s = |k: &str| p.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        match method {
            "pair" => {
                let token = s("token");
                let ok = {
                    let mut g = self.d.mobile.pairing.lock().unwrap();
                    let ok = g.as_ref().is_some_and(|x| x.expires > util::now_secs() && same(&x.token, &token));
                    if ok {
                        *g = None; // one use
                    }
                    ok
                };
                if !ok {
                    self.d.failed_attempt(self.peer, "pair");
                    bail!("this pairing code is not valid any more: show a new one on the Mac");
                }
                // Holding the code isn't enough (it may have been seen on a shared screen): the Mac asks you.
                let name = { let n: String = s("name").chars().filter(|c| !c.is_control()).take(60).collect(); if n.trim().is_empty() { "iPhone".to_string() } else { n } };
                let fp = self.d.mobile_identity().map(|i| i.fingerprint.clone()).unwrap_or_default();
                let emoji = pairing_emoji(&fp, &token).join(",");
                let id = format!("{}:{emoji}", util::short_id());
                *self.d.mobile.approval.lock().unwrap() = Some(Approval { id: id.clone(), name: name.clone(), ip: self.peer.to_string(), at: util::now_secs(), decision: None });
                self.pending = Some((id, name));
                self.d.audit(&format!("pairing request from {}", self.peer));
                self.d.emit("mobile", json!({}));
                Ok(Value::Null)
            }
            "auth" => {
                let (id, secret) = (s("device_id"), s("secret"));
                let hash = sha256_hex(secret.as_bytes());
                let ok = self.d.with_devices(|l| l.iter().any(|d| d.id == id && same(&d.secret_hash, &hash)), false);
                if !ok {
                    self.d.failed_attempt(self.peer, "auth");
                    bail!("not paired");
                }
                self.register(&id);
                if self.device.is_none() {
                    bail!("not paired");
                }
                Ok(self.welcome(&id))
            }
            _ => {
                self.d.failed_attempt(self.peer, "request before signing in");
                bail!("not paired")
            }
        }
    }

    /// The Mac's answer to a pairing request, once there is one: the reply to send (with the new credentials, or the
    /// refusal).
    fn poll_pending(&mut self) -> Option<String> {
        let (id, name) = self.pending.clone()?;
        let decision = {
            let mut g = self.d.mobile.approval.lock().unwrap();
            match g.as_ref() {
                Some(a) if a.id == id => match a.decision {
                    Some(d) => { *g = None; Some(d) }
                    None if a.at + APPROVAL_TTL <= util::now_secs() => { *g = None; Some(false) }
                    None => None,
                },
                _ => Some(false), // replaced by another request, or cancelled
            }
        }?;
        self.pending = None;
        let req = self.pending_req.take().unwrap_or(json!(0));
        if !decision {
            self.d.audit(&format!("pairing refused for {name} from {}", self.peer));
            self.d.emit("mobile", json!({}));
            return Some(json!({ "id": req, "error": "Your Mac didn't allow this phone." }).to_string());
        }
        Some(match self.complete_pairing(&name) {
            Ok(v) => json!({ "id": req, "result": v }).to_string(),
            Err(e) => json!({ "id": req, "error": format!("{e:#}") }).to_string(),
        })
    }

    /// You allowed the phone: its device record, and what it keeps (secret, push key).
    fn complete_pairing(&mut self, name: &str) -> Result<Value> {
        let secret = b64url(&random_bytes(32));
        let push_key = b64(&random_bytes(32));
        let dev = Device { id: util::short_id(), name: name.to_string(), secret_hash: sha256_hex(secret.as_bytes()), push_key: push_key.clone(),
            apns_token: None, apns_env: None, paired_at: util::now_secs(), last_seen: util::now_secs(), la_token: None, la_titles: false };
        let id = dev.id.clone();
        self.d.with_devices(|l| l.push(dev), true);
        self.d.audit(&format!("paired {id} ({name}) from {}", self.peer));
        self.register(&id);
        let mut w = self.welcome(&id);
        w["secret"] = json!(secret);
        w["push_key"] = json!(push_key);
        Ok(w)
    }

    fn call(&mut self, method: &str, p: &Value) -> Result<Value> {
        let d = self.d.clone();
        let me = self.device.clone().unwrap_or_default();
        if !d.with_devices(|l| l.iter().any(|x| x.id == me), false) {
            let _ = self.tx.try_send(Out::Close);
            bail!("not paired");
        }
        let s = |k: &str| p.get(k).and_then(|v| v.as_str()).map(String::from);
        let req = |k: &str| s(k).ok_or_else(|| anyhow!("missing param {k}"));
        match method {
            "ping" => Ok(json!({ "ok": true })),
            "subscribe" => {
                if !self.subscribed {
                    self.subscribed = true;
                    self.start_state_feed();
                }
                Ok(d.phone_state())
            }
            "view" => {
                let v = s("session_id");
                if let Some(c) = d.mobile.conns.lock().unwrap().get_mut(&self.conn_id) {
                    c.viewing = v;
                }
                Ok(json!({ "ok": true }))
            }
            // An image the phone attaches to a message (a screenshot): kept where the Mac app keeps pasted ones;
            // the message then names its path (`@path` for Claude, as on the Mac).
            "attachment.put" => {
                use base64::Engine;
                let data = base64::engine::general_purpose::STANDARD.decode(req("data")?.as_bytes()).map_err(|_| anyhow!("bad data"))?;
                let ext = match data.get(..4) {
                    Some([0x89, b'P', b'N', b'G']) => "png",
                    Some([0xFF, 0xD8, 0xFF, _]) => "jpg",
                    _ => bail!("only PNG or JPEG images"),
                };
                let dir = std::env::temp_dir().join("octomux-attachments");
                std::fs::create_dir_all(&dir)?;
                let path = dir.join(format!("phone-{}-{}.{ext}", util::now_secs(), &util::short_id()[..6]));
                write_private(&path, &data)?;
                Ok(json!({ "path": path.to_string_lossy() }))
            }
            // The phone started a Live Activity: pushes keep it current while the app isn't open.
            "liveactivity.register" => {
                let token = req("token")?;
                if token.len() > 400 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
                    bail!("bad token");
                }
                let titles = p.get("titles").and_then(|v| v.as_bool()).unwrap_or(false);
                let me = self.device.clone().unwrap();
                d.with_devices(|l| if let Some(dev) = l.iter_mut().find(|x| x.id == me) { dev.la_token = Some(token); dev.la_titles = titles }, true);
                Ok(json!({ "ok": true }))
            }
            "liveactivity.end" => {
                let me = self.device.clone().unwrap();
                d.with_devices(|l| if let Some(dev) = l.iter_mut().find(|x| x.id == me) { dev.la_token = None }, true);
                Ok(json!({ "ok": true }))
            }
            "push.register" => {
                let token = req("token")?;
                if token.len() > 400 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
                    bail!("bad token");
                }
                let env = if s("env").as_deref() == Some("sandbox") { "sandbox" } else { "production" };
                let me = self.device.clone().unwrap();
                d.with_devices(|l| if let Some(dev) = l.iter_mut().find(|x| x.id == me) { dev.apns_token = Some(token); dev.apns_env = Some(env.into()) }, true);
                d.emit("mobile", json!({}));
                Ok(json!({ "ok": true }))
            }
            "session.create" => {
                let project_id = req("project_id")?;
                let mut params = json!({ "project_id": project_id, "placement": "tab", "cols": 120, "rows": 36 });
                if let Some(pid) = s("profile_id") {
                    params["profile_id"] = json!(pid);
                }
                if let Some(prompt) = s("prompt").filter(|t| !t.trim().is_empty()) {
                    params["prompt"] = json!(prompt);
                }
                if let Some(branch) = s("branch").map(|b| b.trim().to_string()).filter(|b| !b.is_empty()) {
                    let root = { d.state.lock().unwrap().projects.iter().find(|x| x.id == project_id).map(|x| x.path.clone()) }
                        .ok_or_else(|| anyhow!("no such project"))?;
                    params["worktree"] = json!(create_worktree(&root, &branch)?);
                }
                d.dispatch("session.create", &params)
            }
            "session.stop" | "session.restart" | "session.mark_read" => {
                let id = req("id")?;
                d.session_copy(&id)?;
                d.dispatch(method, &json!({ "id": id }))
            }
            "session.rename" => {
                let id = req("id")?;
                d.dispatch("session.rename", &json!({ "id": id, "title": s("title").unwrap_or_default() }))
            }
            // How full the agent's context is, as Claude's status line last reported it (`run/<id>.context`, the Mac
            // chat's ring); null when it hasn't (Codex, before the first reply): the phone reads the transcript then.
            "session.context" => {
                let id = req("id")?;
                d.session_copy(&id)?;
                Ok(json!({ "context": context_reading(&d.paths.run_dir().join(format!("{id}.context"))) }))
            }
            // The `/` list of the composer: the agent's commands, skills and saved prompts.
            "session.commands" => {
                let id = req("id")?;
                d.session_copy(&id)?;
                Ok(json!({ "commands": d.session_commands(&id)? }))
            }
            // A message to the agent: typed as the Mac app types it (a paste, then Enter).
            "session.send" => {
                let id = req("id")?;
                let text = req("text")?;
                d.session_copy(&id)?;
                d.type_text(&id, &text)?;
                Ok(json!({ "ok": true }))
            }
            // Answering a prompt: the keys you would press, one by one (a TUI reads each as its own key). With
            // `when_waiting`, only while the agent still waits (a late tap must not land on the next prompt).
            "session.keys" => {
                let id = req("id")?;
                let s0 = d.session_copy(&id)?;
                if p.get("when_waiting").and_then(|v| v.as_bool()) == Some(true) && s0.activity != Activity::NeedsInput {
                    bail!("the agent is not waiting any more");
                }
                let keys: Vec<String> = p.get("keys").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
                if keys.is_empty() || keys.len() > 16 || keys.iter().any(|k| k.len() > 16) {
                    bail!("bad keys");
                }
                let mut c = crate::holder::HolderClient::connect(&d.paths, &id, Role::Control, 0, 0)?;
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        std::thread::sleep(Duration::from_millis(80));
                    }
                    c.send(&Frame::new(Kind::Input, k.as_bytes().to_vec()))?;
                }
                Ok(json!({ "ok": true }))
            }
            "transcript.read" => {
                let id = req("id")?;
                let sess = d.session_copy(&id)?;
                let Some(path) = d.transcript_for(&sess) else { return Ok(json!({ "path": null })) };
                let mut offset = p.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
                let max = p.get("max").and_then(|v| v.as_u64()).unwrap_or(1 << 20).min(4 << 20);
                // `tail`: only the last bytes (what an agent waits for is at the end; the first line may be cut).
                if let Some(tail) = p.get("tail").and_then(|v| v.as_u64()) {
                    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    offset = size.saturating_sub(tail);
                }
                read_chunk(&path, offset, max)
            }
            "git.status" => {
                let sess = d.session_copy(&req("id")?)?;
                git_status(&d.session_folder(&sess))
            }
            "git.diff" => {
                let sess = d.session_copy(&req("id")?)?;
                git_diff(&d.session_folder(&sess), &req("path")?)
            }
            "term.attach" => {
                let id = req("id")?;
                d.session_copy(&id)?;
                if self.streams.len() >= MAX_STREAMS {
                    bail!("too many terminals open");
                }
                let stream = self.next_stream.fetch_add(1, Ordering::SeqCst);
                let sock = self.attach_holder(&id, stream)?;
                self.streams.insert(stream, sock);
                Ok(json!({ "stream": stream }))
            }
            "term.detach" => {
                let stream = p.get("stream").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                if let Some(s) = self.streams.remove(&stream) {
                    let _ = s.lock().unwrap().shutdown(std::net::Shutdown::Both);
                }
                Ok(json!({ "ok": true }))
            }
            "notifications.list" => d.dispatch("notifications.list", &json!({ "limit": 50 })),
            _ => bail!("unknown method {method}"),
        }
    }

    /// State to the phone: the whole list on each change, at most four times a second.
    fn start_state_feed(&self) {
        let d = self.d.clone();
        let out = self.tx.clone();
        let over = self.overloaded.clone();
        let (tx, rx): (Sender<String>, Receiver<String>) = channel();
        d.subs.lock().unwrap().push(tx);
        std::thread::spawn(move || {
            let mut last = Instant::now() - Duration::from_secs(1);
            while let Ok(line) = rx.recv() {
                let mut lines = vec![line];
                let mut state = false;
                loop {
                    for l in lines.drain(..) {
                        let Ok(v) = serde_json::from_str::<Value>(&l) else { continue };
                        match v.get("event").and_then(|e| e.as_str()) {
                            Some("state") => state = true,
                            Some("notify") => {
                                if !push_out(&out, &over, Out::Text(json!({ "event": "notify", "data": v["data"] }).to_string())) {
                                    return;
                                }
                            }
                            _ => {}
                        }
                    }
                    if !state || last.elapsed() >= Duration::from_millis(250) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(250).saturating_sub(last.elapsed()));
                    lines.extend(rx.try_iter());
                }
                if state {
                    last = Instant::now();
                    if !push_out(&out, &over, Out::Text(json!({ "event": "state", "data": d.phone_state() }).to_string())) {
                        return;
                    }
                }
            }
        });
    }

    /// A terminal stream: the holder's screen and live output, drawn on the phone at the session's own size.
    fn attach_holder(&self, id: &str, stream: u32) -> Result<Arc<Mutex<UnixStream>>> {
        let path = self.d.paths.holder_socket(id);
        let hello = |role: Role| -> Result<UnixStream> {
            let mut s = UnixStream::connect(&path).context("the session is not running")?;
            Frame::json(Kind::Hello, &octomux_proto::Hello { version: octomux_proto::PROTOCOL_VERSION, role, cols: 0, rows: 0 }).write_to(&mut s)?;
            Ok(s)
        };
        let mut sock = hello(Role::View)?;
        // A holder started by an older build doesn't know viewers and hangs up: attach without a size instead.
        sock.set_read_timeout(Some(Duration::from_secs(3)))?;
        let first = Frame::read_from(&mut sock);
        let (sock, first) = match first {
            Ok(Some(f)) => (sock, Some(f)),
            _ => {
                let mut s = hello(Role::Attach)?;
                s.set_read_timeout(Some(Duration::from_secs(3)))?;
                Frame::json(Kind::Request, &HolderRequest::Info).write_to(&mut s)?;
                (s, None)
            }
        };
        sock.set_read_timeout(None)?;
        let writer = Arc::new(Mutex::new(sock.try_clone()?));
        let out = self.tx.clone();
        let over = self.overloaded.clone();
        let mut reader = sock;
        std::thread::spawn(move || {
            let bin = |kind: u8, payload: &[u8]| {
                let mut b = Vec::with_capacity(payload.len() + 5);
                b.extend_from_slice(&stream.to_be_bytes());
                b.push(kind);
                b.extend_from_slice(payload);
                Out::Binary(b)
            };
            let event = |name: &str, data: Value| Out::Text(json!({ "event": name, "data": data }).to_string());
            let mut pending = first;
            loop {
                let f = match pending.take() {
                    Some(f) => f,
                    None => match Frame::read_from(&mut reader) {
                        Ok(Some(f)) => f,
                        _ => break,
                    },
                };
                let msg = match f.kind {
                    Kind::Snapshot | Kind::Output => bin(f.kind as u8, &f.payload),
                    Kind::Event => match f.parse_json::<HolderEvent>() {
                        Ok(HolderEvent::Resized { cols, rows }) => event("term.resized", json!({ "stream": stream, "cols": cols, "rows": rows })),
                        _ => continue,
                    },
                    Kind::Response => {
                        let info: Value = f.parse_json().unwrap_or_default();
                        match (info["cols"].as_u64(), info["rows"].as_u64()) {
                            (Some(c), Some(r)) => event("term.resized", json!({ "stream": stream, "cols": c, "rows": r })),
                            _ => continue,
                        }
                    }
                    Kind::Exited => event("term.exited", json!({ "stream": stream })),
                    _ => continue,
                };
                if !push_out(&out, &over, msg) {
                    return;
                }
            }
            push_out(&out, &over, event("term.closed", json!({ "stream": stream })));
        });
        Ok(writer)
    }

    fn on_binary(&mut self, b: &[u8]) {
        if self.device.is_none() || b.len() < 5 {
            return;
        }
        let stream = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        if b[4] != Kind::Input as u8 {
            return;
        }
        if let Some(s) = self.streams.get(&stream) {
            let _ = Frame::new(Kind::Input, b[5..].to_vec()).write_to(&mut *s.lock().unwrap());
        }
    }
}

fn read_chunk(path: &Path, offset: u64, max: u64) -> Result<Value> {
    use std::io::Seek;
    let mut f = std::fs::File::open(path)?;
    let size = f.metadata()?.len();
    let start = if offset > size { 0 } else { offset };
    f.seek(std::io::SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.take(max).read_to_end(&mut buf)?;
    // Whole lines only, so a line is never split between two reads (a line longer than `max` goes whole).
    if (start + buf.len() as u64) < size {
        if let Some(nl) = buf.iter().rposition(|b| *b == b'\n') {
            buf.truncate(nl + 1);
        }
    }
    Ok(json!({ "path": path, "size": size, "reset": offset > size, "text": String::from_utf8_lossy(&buf), "next_offset": start + buf.len() as u64 }))
}

fn git(dir: &str, args: &[&str]) -> Result<std::process::Output> {
    Ok(std::process::Command::new("git").arg("-C").arg(dir).args(args).stdin(std::process::Stdio::null()).output()?)
}

fn git_status(dir: &str) -> Result<Value> {
    let top = git(dir, &["rev-parse", "--show-toplevel"])?;
    if !top.status.success() {
        return Ok(json!({ "root": dir, "branch": "", "files": [] }));
    }
    let root = String::from_utf8_lossy(&top.stdout).trim().to_string();
    let branch = String::from_utf8_lossy(&git(&root, &["rev-parse", "--abbrev-ref", "HEAD"])?.stdout).trim().to_string();
    let mut counts: HashMap<String, (Option<u64>, Option<u64>)> = HashMap::new();
    for line in String::from_utf8_lossy(&git(&root, &["diff", "HEAD", "--numstat"])?.stdout).lines() {
        let mut it = line.splitn(3, '\t');
        let (a, r, p) = (it.next(), it.next(), it.next());
        if let (Some(a), Some(r), Some(p)) = (a, r, p) {
            counts.insert(p.to_string(), (a.parse().ok(), r.parse().ok()));
        }
    }
    let status = git(&root, &["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
    let raw = String::from_utf8_lossy(&status.stdout).into_owned();
    let mut files = Vec::new();
    let mut parts = raw.split('\0');
    while let Some(entry) = parts.next() {
        if entry.len() < 4 {
            continue;
        }
        let (xy, path) = (&entry[..2], entry[3..].to_string());
        if xy.starts_with('R') || xy.starts_with('C') {
            parts.next(); // the old name
        }
        let code = if xy == "??" { "?".to_string() } else { xy.trim().chars().next().unwrap_or('M').to_string() };
        let (added, removed) = match counts.get(&path) {
            Some(c) => *c,
            None if code == "?" && inside(&root, &path) => (std::fs::read(Path::new(&root).join(&path)).ok().filter(|b| b.len() < 2_000_000 && !b.contains(&0)).map(|b| b.iter().filter(|c| **c == b'\n').count() as u64), Some(0)),
            None => (None, None),
        };
        files.push(json!({ "path": path, "status": code, "added": added, "removed": removed }));
        if files.len() >= 500 {
            break;
        }
    }
    Ok(json!({ "root": root, "branch": branch, "files": files }))
}

/// True when `rel` resolves (symlinks followed) to a regular file inside `root`.
fn inside(root: &str, rel: &str) -> bool {
    let (Ok(r), Ok(f)) = (std::fs::canonicalize(root), std::fs::canonicalize(Path::new(root).join(rel))) else { return false };
    f.starts_with(&r) && f.is_file() && !std::fs::symlink_metadata(Path::new(root).join(rel)).map(|m| m.file_type().is_symlink()).unwrap_or(true)
}

fn git_diff(dir: &str, path: &str) -> Result<Value> {
    if path.starts_with('/') || path.split('/').any(|c| c == "..") || path.contains('\0') {
        bail!("bad path");
    }
    let top = git(dir, &["rev-parse", "--show-toplevel"])?;
    let root = String::from_utf8_lossy(&top.stdout).trim().to_string();
    if root.is_empty() {
        bail!("not a git folder");
    }
    // Only a file that is really inside the folder (a symlink could point anywhere) and that git lists as
    // changed (not an ignored `.env`).
    // (A deleted file is read from git itself.)
    let exists = std::fs::symlink_metadata(Path::new(&root).join(path)).is_ok();
    if exists && !inside(&root, path) {
        bail!("not in this folder");
    }
    let listed = git(&root, &["status", "--porcelain=v1", "-z", "--untracked-files=all", "--", path])?;
    if listed.stdout.is_empty() {
        bail!("no changes in {path}");
    }
    let tracked = git(&root, &["ls-files", "--error-unmatch", "--", path])?.status.success();
    // No external diff programs or text converters a repo's config may name.
    let out = if tracked {
        git(&root, &["diff", "HEAD", "--no-color", "--no-ext-diff", "--no-textconv", "--", path])?
    } else {
        git(&root, &["diff", "--no-color", "--no-ext-diff", "--no-textconv", "--no-index", "--", "/dev/null", path])?
    };
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    let truncated = text.len() > 400_000;
    if truncated {
        let mut cut = 400_000;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    Ok(json!({ "path": path, "diff": text, "truncated": truncated }))
}

/// A new branch in a new worktree next to the project, where the Mac app puts them:
/// `<parent>/<repo>.worktrees/<branch-slug>` (an existing branch is checked out there instead).
fn create_worktree(project: &str, branch: &str) -> Result<String> {
    if branch.starts_with('-') || branch.contains("..") || branch.contains(' ') {
        bail!("bad branch name");
    }
    let slug: String = branch.replace('/', "-").chars().filter(|c| c.is_alphanumeric() || "-_.".contains(*c)).collect();
    if slug.trim_matches('.').is_empty() {
        bail!("bad branch name");
    }
    let p = Path::new(project);
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let path = p.parent().unwrap_or(p).join(format!("{name}.worktrees")).join(slug);
    let path_s = path.to_string_lossy().into_owned();
    let exists = git(project, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])?.status.success();
    let out = if exists { git(project, &["worktree", "add", &path_s, branch])? } else { git(project, &["worktree", "add", "-b", branch, &path_s])? };
    if !out.status.success() {
        bail!("git worktree add: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(path_s)
}

/// `{percent, used, size, model}` from the status line's saved `context_window` (input tokens only, as Claude's own
/// percentage), as the Mac's `ContextReading`.
fn context_reading(path: &Path) -> Value {
    let Some(o) = std::fs::read(path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return Value::Null };
    let c = &o["context_window"];
    let int = |v: &Value| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)).unwrap_or(0);
    let size = int(&c["context_window_size"]);
    let cur = &c["current_usage"];
    let mut used = int(&cur["input_tokens"]) + int(&cur["cache_creation_input_tokens"]) + int(&cur["cache_read_input_tokens"]);
    let mut pct = c["used_percentage"].as_f64();
    if pct.is_none() && used > 0 && size > 0 {
        pct = Some(used as f64 / size as f64 * 100.0);
    }
    if used == 0 && size > 0 {
        if let Some(p) = pct {
            used = (size as f64 * p / 100.0) as u64;
        }
    }
    if pct.is_none() && used == 0 {
        return Value::Null;
    }
    let model = o["model"].as_str().map(String::from).or_else(|| o["model"]["display_name"].as_str().map(String::from));
    json!({ "percent": pct, "used": (used > 0).then_some(used), "size": (size > 0).then_some(size), "model": model })
}

#[cfg(test)]
mod tests {
    #[test]
    fn context_reading_as_the_mac() {
        let d = std::env::temp_dir().join(format!("octomux-ctx-{}", std::process::id()));
        std::fs::write(&d, r#"{"context_window":{"context_window_size":200000,"current_usage":{"input_tokens":10,"cache_creation_input_tokens":2000,"cache_read_input_tokens":60000,"output_tokens":500}},"model":"Opus 5.5"}"#).unwrap();
        let r = super::context_reading(&d);
        assert_eq!((r["used"].as_u64(), r["size"].as_u64(), r["model"].as_str()), (Some(62010), Some(200000), Some("Opus 5.5")));
        assert!((r["percent"].as_f64().unwrap() - 31.005).abs() < 0.01);
        std::fs::write(&d, r#"{"context_window":{"context_window_size":1000000,"used_percentage":12},"model":{"display_name":"Sonnet"}}"#).unwrap();
        let r = super::context_reading(&d);
        assert_eq!((r["used"].as_u64(), r["percent"].as_f64(), r["model"].as_str()), (Some(120000), Some(12.0), Some("Sonnet")));
        std::fs::write(&d, r#"{"context_window":{}}"#).unwrap();
        assert!(super::context_reading(&d).is_null());
        assert!(super::context_reading(&d.with_extension("gone")).is_null());
        let _ = std::fs::remove_file(&d);
    }

    use super::*;

    #[test]
    fn usage_alerts_once_past_90_and_once_back() {
        let now = 1_000_000;
        let (t, b) = usage_alert("Claude", "5-hour", 85.0, 91.0, Some(now + 4800), now, false).unwrap();
        assert_eq!(t, "Claude 5-hour limit at 91%");
        assert_eq!(b, "Used 91% of its 5-hour window · resets in 1h 20m.");
        assert!(usage_alert("Claude", "5-hour", 91.0, 89.0, None, now, true).is_none(), "dipping under 90 says nothing");
        assert!(usage_alert("Claude", "5-hour", 89.0, 92.0, None, now, true).is_none(), "nor going past it again: told once");
        assert!(usage_alert("Claude", "5-hour", 95.0, 60.0, None, now, true).is_none(), "not back until it reset");
        assert_eq!(usage_alert("Codex", "weekly", 95.0, 3.0, None, now, true).unwrap().0, "Codex is back");
        assert_eq!(usage_alert("Codex", "weekly", 95.0, 3.0, None, now, false).unwrap().0, "Codex is back", "after a restart too");
        assert!(usage_alert("Claude", "5-hour", 10.0, 40.0, None, now, false).is_none());
    }

    #[test]
    fn emoji_match_the_phone() {
        // OctomuxKit's KitTests checks the same pair.
        assert_eq!(pairing_emoji("ab12", "tok"), vec!["🌈", "🌊", "🍀", "🌵"]);
        assert_ne!(pairing_emoji("ab12", "tok"), pairing_emoji("ab12", "tok2"));
    }

    #[test]
    fn sealed_push_has_nonce_and_tag() {
        let key = b64(&[7u8; 32]);
        let n = Notification { session_id: "s".into(), project_id: "p".into(), kind: "done".into(), title: "t".into(), body: "b".into() };
        let a = b64_decode(&seal(&n, &key).unwrap()).unwrap();
        assert_eq!(a.len(), 12 + serde_json::to_vec(&n).unwrap().len() + 16);
        assert_ne!(seal(&n, &key).unwrap(), seal(&n, &key).unwrap(), "fresh nonce each time");
    }

    #[test]
    fn diff_paths_stay_inside() {
        assert!(git_diff("/tmp", "../etc/passwd").is_err());
        assert!(git_diff("/tmp", "/etc/passwd").is_err());
        // A symlink in the repo that points outside it, and an ignored file: neither is shown.
        let dir = std::env::temp_dir().join(format!("octomux-mobile-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_string_lossy().into_owned();
        git(&d, &["init", "-q"]).unwrap();
        std::fs::write(dir.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(dir.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
        std::os::unix::fs::symlink("/etc", dir.join("link")).unwrap();
        assert!(git_diff(&d, "link/hosts").is_err(), "through a symlink");
        assert!(git_diff(&d, ".env").is_err(), "ignored file");
        assert!(git_diff(&d, "a.txt").unwrap()["diff"].as_str().unwrap().contains("+hello"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_prompt_from_the_transcript() {
        let dir = std::env::temp_dir().join(format!("octomux-mobile-pp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t.jsonl");
        let line = |v: Value| serde_json::to_string(&v).unwrap() + "\n";
        let mut t = line(json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"a","name":"Bash","input":{"command":"ls"}}]}}));
        t += &line(json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"a","content":"ok"}]}}));
        t += &line(json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"b","name":"AskUserQuestion","input":{"questions":[{"question":"Which one?","options":[{"label":"A"},{"label":"B"},{"label":"C"}]}]}}]}}));
        std::fs::write(&f, &t).unwrap();
        assert_eq!(pending_prompt(&f), Some(PendingPrompt { kind: "question".into(), text: "Which one?".into(), options: vec!["A".into(), "B".into(), "C".into()], detail: String::new() }));
        t += &line(json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"b","content":"A"}]}}));
        t += &line(json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"c","name":"Bash","input":{"command":"git status\nmore"}}]}}));
        std::fs::write(&f, &t).unwrap();
        let p = pending_prompt(&f).unwrap();
        assert_eq!(p.text, "Bash(git status)");
        assert_eq!(p.detail, "git status\nmore", "a command over several lines shows whole");
        t += &line(json!({"type":"assistant","message":{"content":[{"type":"text","text":"Done: **3 files** changed.\nTests pass."}]}}));
        std::fs::write(&f, &t).unwrap();
        assert_eq!(last_reply(&f).as_deref(), Some("Done: 3 files changed. Tests pass."));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn chunks_end_on_a_line() {
        let dir = std::env::temp_dir().join(format!("octomux-mobile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t.jsonl");
        std::fs::write(&f, "aaaa\nbbbb\ncc").unwrap();
        let r = read_chunk(&f, 0, 7).unwrap();
        assert_eq!(r["text"], "aaaa\n");
        assert_eq!(r["next_offset"], 5);
        let r = read_chunk(&f, 5, 100).unwrap();
        assert_eq!(r["text"], "bbbb\ncc");
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Bonjour (`_octomux._tcp`): a paired phone that can't reach the Mac at the addresses it knows (a new DHCP lease, a
/// new network) finds it here, by the certificate fingerprint in the TXT record, and learns its address. The system's
/// mDNSResponder keeps the record while the registration is alive.
mod bonjour {
    use std::ffi::{c_char, c_void, CString};

    type DnsServiceRef = *mut c_void;

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        #[allow(clippy::too_many_arguments)]
        fn DNSServiceRegister(sd_ref: *mut DnsServiceRef, flags: u32, interface_index: u32, name: *const c_char, regtype: *const c_char,
                              domain: *const c_char, host: *const c_char, port: u16, txt_len: u16, txt_record: *const c_void,
                              callback: *const c_void, context: *mut c_void) -> i32;
        fn DNSServiceRefDeallocate(sd_ref: DnsServiceRef);
    }

    pub struct Advert(DnsServiceRef);
    // The ref is only handed back to dns_sd (on drop), never used from two threads at once.
    unsafe impl Send for Advert {}

    impl Advert {
        #[cfg(target_os = "macos")]
        pub fn new(port: u16, fingerprint: &str) -> Option<Advert> {
            let mut txt = Vec::new();
            for kv in [format!("fp={fingerprint}"), "v=1".to_string()] {
                txt.push(kv.len() as u8);
                txt.extend_from_slice(kv.as_bytes());
            }
            let regtype = CString::new("_octomux._tcp").ok()?;
            let mut r: DnsServiceRef = std::ptr::null_mut();
            // Name NULL: the Mac's computer name; port in network byte order.
            let err = unsafe {
                DNSServiceRegister(&mut r, 0, 0, std::ptr::null(), regtype.as_ptr(), std::ptr::null(), std::ptr::null(), port.to_be(),
                                   txt.len() as u16, txt.as_ptr() as *const c_void, std::ptr::null(), std::ptr::null_mut())
            };
            (err == 0 && !r.is_null()).then_some(Advert(r))
        }

        #[cfg(not(target_os = "macos"))]
        pub fn new(_port: u16, _fingerprint: &str) -> Option<Advert> {
            None
        }
    }

    impl Drop for Advert {
        fn drop(&mut self) {
            #[cfg(target_os = "macos")]
            unsafe { DNSServiceRefDeallocate(self.0) }
        }
    }
}

/// Whether you're at this Mac: its screen unlocked, this user on its console, and input in the last two minutes.
/// (A Mac without a login session, or asleep, counts as away.)
mod presence {
    #[cfg(target_os = "macos")]
    pub fn at_mac() -> bool {
        use std::ffi::{c_char, c_void};
        type CfRef = *const c_void;
        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFDictionaryGetValue(d: CfRef, key: CfRef) -> CfRef;
            fn CFStringCreateWithCString(alloc: CfRef, s: *const c_char, encoding: u32) -> CfRef;
            fn CFBooleanGetValue(b: CfRef) -> bool;
            fn CFGetTypeID(x: CfRef) -> usize;
            fn CFBooleanGetTypeID() -> usize;
            fn CFRelease(x: CfRef);
        }
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGSessionCopyCurrentDictionary() -> CfRef;
            fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
        }
        const UTF8: u32 = 0x0800_0100;
        unsafe {
            let d = CGSessionCopyCurrentDictionary();
            if d.is_null() {
                return false;
            }
            let flag = |name: &[u8]| -> Option<bool> {
                let key = CFStringCreateWithCString(std::ptr::null(), name.as_ptr() as *const c_char, UTF8);
                let v = CFDictionaryGetValue(d, key);
                CFRelease(key);
                (!v.is_null() && CFGetTypeID(v) == CFBooleanGetTypeID()).then(|| CFBooleanGetValue(v))
            };
            let locked = flag(b"CGSSessionScreenIsLocked\0").unwrap_or(false);
            let on_console = flag(b"kCGSSessionOnConsoleKey\0").unwrap_or(true);
            CFRelease(d);
            // HID system state, any input event.
            let idle = CGEventSourceSecondsSinceLastEventType(1, u32::MAX);
            !locked && on_console && idle < 120.0
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn at_mac() -> bool {
        false
    }
}
