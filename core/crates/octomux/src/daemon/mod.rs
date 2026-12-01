//! The Octomux daemon: owns the catalog (workspaces, projects, sessions, tabs,
//! profiles, settings), spawns and watches session holders, restores sessions
//! after crashes/reboots, turns hook/OSC signals into activity + notifications,
//! and serves the control API.

pub mod agents;
pub mod commands;
pub mod integration;
pub mod mobile;
pub mod perms;
pub mod power;
pub mod resources;
pub mod events;
pub mod store;
pub mod tasks;

use crate::holder::HolderClient;
use crate::util;
use octomux_proto::control::*;
use octomux_proto::{Frame, HolderEvent, HolderRequest, Kind, Paths, Role};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use store::Store;

pub const PROJECT_COLORS: &[&str] = &["#459CF7", "#F4BF25", "#39C363", "#E45A9F", "#B168D4", "#37BEB4", "#EF8C39", "#EA603E", "#8B949C"];

pub struct Daemon {
    paths: Paths,
    state: Mutex<State>,
    store: Mutex<Store>,
    subs: Mutex<Vec<Sender<String>>>,
    monitored: Mutex<HashSet<String>>,
    /// Sessions whose holder predates `screen_activity` (it reports any output): their visible text as last seen,
    /// so a repaint of the same screen isn't activity there either. Gone once those holders are.
    legacy_screens: Mutex<HashMap<String, Option<u64>>>,
    spawning: Mutex<HashSet<String>>,
    /// First message for agent sessions about to be spawned (`session.create` `prompt`).
    prompts: Mutex<HashMap<String, String>>,
    /// Paired phones and their connections (mobile.rs).
    mobile: mobile::Mobile,
    claude_usage_running: std::sync::atomic::AtomicBool,
    /// Set when a Claude session finished a turn: the usage loop probes `/usage` shortly after.
    usage_poke: Mutex<Option<(Instant, Vec<String>)>>,
    /// CPU time per pid at the last `sessions.resources` (for CPU since then).
    resource_prev: Mutex<HashMap<i32, (f64, Instant)>>,
    /// Recent hooks, status reports and activity changes (Settings → Advanced → Agent events).
    pub events: events::EventLog,
    /// Keep the Mac awake (settings `power.*`).
    pub power: power::Keeper,
    cmd_started: Mutex<HashMap<String, Instant>>,
    dirty: Sender<()>,
    login_path: Mutex<Option<String>>,
    aliases: Mutex<Vec<(String, String)>>,
    /// Per session: transcript path, bytes already scanned, titles seen so far (custom, ai).
    title_scan: Mutex<HashMap<String, TitleScan>>,
    /// Per session: when its activity last changed (ms), so an interrupt marker older than that is ignored.
    activity_at: Mutex<HashMap<String, u64>>,
    /// Per session: the process of the program reporting its state (OSC 7501), to notice it dying without
    /// its `clear` (killed, crashed). -1 = an app we can't find by name: only its own `clear` counts.
    program_pid: Mutex<HashMap<String, i32>>,
    /// Per session: when find_claude_conversation last ran.
    resume_scan: Mutex<HashMap<String, Instant>>,
    /// Per terminal tab: when we typed the command reopening its agent conversation (restore). Until that agent
    /// is up (a shell's rc files can take seconds) its not running yet doesn't mean it exited.
    resuming: Mutex<HashMap<String, Instant>>,
    /// Per session running Codex: its process (0 = not found yet) and when its open rollout was last read.
    codex_scan: Mutex<HashMap<String, (i32, Instant)>>,
    /// Sessions we marked as waiting because Codex shows a startup dialog (see agents::codex_startup_dialog).
    codex_dialog: Mutex<HashSet<String>>,
    /// Claude sessions → their claude process, for counting its background shells.
    claude_pid: Mutex<HashMap<String, i32>>,
    /// Per CODEX_HOME: `session_index.jsonl`'s mtime and the conversation names in it.
    codex_names: Mutex<HashMap<std::path::PathBuf, (std::time::SystemTime, HashMap<String, String>)>>,
    /// `daemon.stop_all` is taking everything down: sessions that die now are restored on the next start.
    stopping_all: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct TitleScan {
    path: String,
    offset: u64,
    custom: Option<String>,
    ai: Option<String>,
}

/// Title records in a Claude transcript chunk: the last `custom-title` (set by /rename) and `ai-title`.
pub(crate) fn scan_titles(chunk: &str, custom: &mut Option<String>, ai: &mut Option<String>) {
    for line in chunk.lines() {
        if !line.contains("-title\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        match v.get("type").and_then(|t| t.as_str()) {
            Some("custom-title") => {
                if let Some(t) = v.get("customTitle").and_then(|t| t.as_str()).filter(|t| !t.trim().is_empty()) {
                    *custom = Some(t.trim().to_string());
                }
            }
            Some("ai-title") => {
                if let Some(t) = v.get("aiTitle").and_then(|t| t.as_str()).filter(|t| !t.trim().is_empty()) {
                    *ai = Some(t.trim().to_string());
                }
            }
            _ => {}
        }
    }
}

/// The newest turn record in a Claude transcript chunk: `Some((true, ts))` when it is the marker Claude writes
/// when you press Esc (`[Request interrupted by user]`, `… for tool use]`), `Some((false, ts))` for any other
/// prompt, reply or tool result. Esc runs no hook (Stop is skipped on an interrupt), so this is how we see it.
/// `ts` is the record's time in ms. Subagent (sidechain) and meta records are not turns.
pub(crate) fn last_turn_record(chunk: &str) -> Option<(bool, Option<u64>)> {
    let mut last = None;
    for line in chunk.lines() {
        if !(line.contains("\"type\":\"user\"") || line.contains("\"type\":\"assistant\"")) {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if !matches!(ty, "user" | "assistant") || v.get("isSidechain").and_then(|b| b.as_bool()) == Some(true) || v.get("isMeta").and_then(|b| b.as_bool()) == Some(true) {
            continue;
        }
        let content = v.pointer("/message/content");
        let texts: Vec<&str> = match content {
            Some(Value::String(t)) => vec![t.as_str()],
            Some(Value::Array(items)) => items.iter().filter_map(|i| i.get("text").and_then(|t| t.as_str())).collect(),
            _ => vec![],
        };
        let interrupted = ty == "user" && texts.iter().any(|t| t.trim_start().starts_with("[Request interrupted by user"));
        let ts = v.get("timestamp").and_then(|t| t.as_str()).and_then(util::parse_iso_millis);
        last = Some((interrupted, ts));
    }
    last
}

/// The `sessionId` in a Claude `sessions/<pid>.json` record, if it belongs to this process: same pid, and
/// started within a minute of the process (`started`, seconds).
pub(crate) fn claude_session_record(text: &str, pid: i32, started: i64) -> Option<String> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v.get("pid")?.as_i64()? != pid as i64 {
        return None;
    }
    let at = v.get("startedAt")?.as_i64()? / 1000;
    if (at - started).abs() > 60 {
        return None;
    }
    v.get("sessionId")?.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

/// OSC 7501 `app` names of coding agents (others, like build tools, also report but aren't agents).
fn is_agent_app(app: &str) -> bool {
    matches!(app, "claude-code" | "claude" | "codex" | "antigravity" | "gemini" | "opencode" | "pi" | "amp" | "cursor-agent" | "copilot" | "kimi" | "kiro" | "grok")
}

/// A message for Claude Code as keystrokes, not a paste: Claude folds a long paste into "[Pasted text]" and hands
/// it to the model as pasted content (someone else's words), not as what you wrote. Each line break is
/// Option+Enter (a new line in its prompt), tabs are spaces (Tab completes). None when the first key means
/// something else in an empty prompt (`!` shell, `?` shortcuts, `#` memory): sent as a paste as before.
fn typed_for_claude(text: &str) -> Option<String> {
    if text.starts_with(['!', '?', '#']) || text.contains('\x1b') {
        return None;
    }
    Some(text.replace('\t', "    ").replace('\n', "\x1b\r"))
}

/// Display name for an OSC 7501 `app` ("claude-code" → "Claude Code").
fn app_label(app: &str) -> String {
    match app {
        "claude-code" | "claude" => "Claude Code".into(),
        "codex" => "Codex".into(),
        "antigravity" => "Antigravity".into(),
        other => other
            .split(['-', '_'])
            .filter(|w| !w.is_empty())
            .map(|w| {
                let mut c = w.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Our binary as it was when this daemon started (inode, mtime); `hello` reports `stale` once the file at
/// that path is a different one (an app update replaced the bundle; it keeps the archive's mtimes, so only
/// "changed", not "newer", tells it).
static STARTED_EXE: std::sync::OnceLock<Option<(u64, std::time::SystemTime)>> = std::sync::OnceLock::new();

fn exe_identity() -> Option<(u64, std::time::SystemTime)> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(std::env::current_exe().ok()?).ok()?;
    Some((m.ino(), m.modified().ok()?))
}

/// The binary at our path was replaced after we started (an app update): the app restarts us into it.
fn binary_replaced() -> bool {
    match (STARTED_EXE.get(), exe_identity()) {
        (Some(Some(then)), Some(now)) => *then != now,
        _ => false,
    }
}

/// Takes the daemon lock (`flock`, exclusive), retrying until `wait` passes. The file is opened close-on-exec, so
/// holders and agents started by the daemon don't inherit it; the lock goes away with the process.
fn acquire_lock(path: &std::path::Path, wait: Duration) -> Result<std::fs::File> {
    use std::os::unix::io::AsRawFd;
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)
        .with_context(|| format!("open {}", path.display()))?;
    let until = Instant::now() + wait;
    loop {
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(f);
        }
        if Instant::now() >= until {
            bail!("daemon already running");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A daemon whose socket path now points at another daemon's socket can't be reached any more: it exits instead
/// of running on unseen (left over by older versions that could start twice). A missing socket is left alone.
fn watch_socket(sock: std::path::PathBuf, lock: std::fs::File) {
    use std::os::unix::fs::MetadataExt;
    let Ok(ours) = std::fs::metadata(&sock).map(|m| (m.dev(), m.ino())) else {
        std::mem::forget(lock); // keep the lock for the process's life
        return;
    };
    std::thread::spawn(move || {
        let _lock = lock;
        loop {
            std::thread::sleep(Duration::from_secs(20));
            if let Ok(m) = std::fs::metadata(&sock) {
                if (m.dev(), m.ino()) != ours {
                    eprintln!("[ade-daemon] pid {}: {} belongs to another daemon now; exiting", std::process::id(), sock.display());
                    std::process::exit(0);
                }
            }
        }
    });
}

pub fn run(paths: Paths) -> Result<()> {
    let _ = STARTED_EXE.set(exe_identity());
    util::ensure_dir_0700(&paths.home)?;
    util::ensure_dir_0700(&paths.run_dir())?;
    util::ensure_dir_0700(&paths.logs_dir())?;
    let sock = paths.daemon_socket();
    // One daemon per home: an exclusive lock held for the process's life. Checking the socket alone raced when
    // two starts came at once (the app and an `octomux ctl` both spawning): both bound and published, and the
    // one whose socket got replaced kept running unreachable. While an old daemon hands over (exits after an
    // update), wait a little for its lock.
    let lock = acquire_lock(&paths.run_dir().join("daemon.lock"), Duration::from_secs(3))?;
    if UnixStream::connect(&sock).is_ok() {
        bail!("daemon already running");
    }

    if !paths.db().exists() && paths.legacy_db().exists() {
        // Pre-rename database: VACUUM INTO writes a consistent copy (WAL included); the old file stays as a backup.
        let old = rusqlite::Connection::open(paths.legacy_db())?;
        old.execute("VACUUM INTO ?1", [paths.db().to_string_lossy()])?;
    }
    let store = Store::open(&paths.db())?;
    let mut state = store.load()?;
    let first_run = state.workspaces.is_empty();
    if first_run {
        state.workspaces.push(Workspace { id: util::short_id(), name: "Personal".into(), color: "#E8704A".into(), sort: 0, icon: None });
        state.profiles = agents::default_profiles();
        store.save_all(&state)?;
    }
    agents::write_hook_settings(&paths)?;

    let (dirty_tx, dirty_rx) = channel();
    let d = Arc::new(Daemon {
        paths: paths.clone(),
        state: Mutex::new(state),
        store: Mutex::new(store),
        subs: Mutex::new(Vec::new()),
        monitored: Mutex::new(HashSet::new()),
        legacy_screens: Mutex::new(HashMap::new()),
        spawning: Mutex::new(HashSet::new()),
        prompts: Mutex::new(HashMap::new()),
        mobile: mobile::Mobile::default(),
        claude_usage_running: std::sync::atomic::AtomicBool::new(false),
        usage_poke: Mutex::new(None),
        resource_prev: Mutex::new(HashMap::new()),
        events: events::EventLog::default(),
        power: power::Keeper::default(),
        cmd_started: Mutex::new(HashMap::new()),
        dirty: dirty_tx,
        login_path: Mutex::new(None),
        aliases: Mutex::new(Vec::new()),
        title_scan: Mutex::new(HashMap::new()),
        activity_at: Mutex::new(HashMap::new()),
        program_pid: Mutex::new(HashMap::new()),
        resume_scan: Mutex::new(HashMap::new()),
        resuming: Mutex::new(HashMap::new()),
        codex_scan: Mutex::new(HashMap::new()),
        codex_names: Mutex::new(HashMap::new()),
        codex_dialog: Mutex::new(HashSet::new()),
        claude_pid: Mutex::new(HashMap::new()),
        stopping_all: std::sync::atomic::AtomicBool::new(false),
    });

    // Bind under a private name, then atomically publish (never unlink a live socket).
    let tmp = paths.run_dir().join(format!("d{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let listener = UnixListener::bind(&tmp).with_context(|| format!("bind {}", tmp.display()))?;
    util::set_mode_0600(&tmp);
    std::fs::rename(&tmp, &sock)?;
    eprintln!("[ade-daemon] pid {} listening on {}", std::process::id(), sock.display());
    watch_socket(sock.clone(), lock);
    // Hook events sent while we were down. One that is older than a state change seen since (a live hook
    // that got here first) is stale and skipped.
    for (ts, id, event, payload) in crate::hook_spool::take(&paths) {
        let since = d.activity_at.lock().unwrap().get(&id).copied().unwrap_or(0);
        if ts >= since {
            d.on_hook(&id, &event, &payload);
        }
    }

    {
        let d = d.clone();
        std::thread::spawn(move || broadcaster(d, dirty_rx));
    }
    d.mobile_start();
    {
        // The user's login environment must be known before sessions are restored
        // (after a reboot the daemon starts from launchd with a minimal PATH).
        let d = d.clone();
        std::thread::spawn(move || {
            d.refresh_shell_env();
            d.reconcile();
        });
    }
    {
        let d = d.clone();
        // Claude `/usage` a few seconds after a Claude session finishes a turn, for that session's profile
        // (turns close together share one probe). The periodic refresh comes from the app, which asks
        // only for the profiles its status bar shows (`usage.refresh` with `profile_ids`).
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(3));
            let due = {
                let mut poke = d.usage_poke.lock().unwrap();
                match &*poke {
                    Some((t, _)) if t.elapsed() >= Duration::from_secs(6) => poke.take().map(|(_, ids)| ids),
                    _ => None,
                }
            };
            if let Some(ids) = due {
                d.poll_codex_usage(Some(&ids));
                d.poll_claude_usage(Some(&ids));
            }
        });
    }
    {
        let d = d.clone();
        std::thread::spawn(move || loop {
            // Also notices Esc interrupts (see last_turn_record): kept short so the state follows quickly.
            std::thread::sleep(Duration::from_secs(1));
            d.poll_agent_titles();
            d.check_reporting_programs();
            d.track_codex();
            d.track_background_shells();
        });
    }
    {
        // Keep awake: a crash may have left the lid setting on; then follow the settings and the agents.
        power::recover(&d.paths.run_dir().join("lid-awake"));
        let d = d.clone();
        std::thread::spawn(move || loop {
            d.apply_power();
            std::thread::sleep(Duration::from_secs(5));
        });
    }
    {
        let d = d.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(30));
            d.stop_idle_agents();
            d.close_stopped_agents();
        });
    }

    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let d = d.clone();
        std::thread::spawn(move || {
            let _ = d.serve(stream);
        });
    }
    Ok(())
}

fn broadcaster(d: Arc<Daemon>, rx: Receiver<()>) {
    while rx.recv().is_ok() {
        std::thread::sleep(Duration::from_millis(30));
        while rx.try_recv().is_ok() {}
        let line = {
            let s = d.state.lock().unwrap();
            serde_json::to_string(&json!({ "event": "state", "data": &*s })).unwrap()
        };
        d.subs.lock().unwrap().retain(|tx| tx.send(line.clone()).is_ok());
    }
}

fn holder_alive(paths: &Paths, id: &str) -> bool {
    UnixStream::connect(paths.holder_socket(id)).is_ok()
}

fn strip_title(t: &str) -> String {
    t.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '~' && c != '/' && c != '.' && c != '(').trim().to_string()
}

/// An agent's title without the parts that only name its folder or project: Codex titles its terminal with the
/// folder (with a spinner, optionally its thread title), which says nothing the sidebar doesn't already show and
/// replaced the agent's name. None when nothing else is left (the session keeps the title it has).
fn agent_title(t: &str, folders: &[&str]) -> Option<String> {
    let names: Vec<String> = folders.iter().filter(|f| !f.is_empty()).map(|f| f.to_lowercase()).collect();
    let mut parts: Vec<&str> = vec![t];
    for sep in [" · ", " | ", " — ", " – ", " - "] {
        parts = parts.iter().flat_map(|p| p.split(sep)).collect();
    }
    let kept: Vec<String> = parts
        .iter()
        .map(|p| strip_title(p))
        .filter(|p| !p.is_empty() && !names.contains(&p.to_lowercase()))
        .collect();
    (!kept.is_empty()).then(|| kept.join(" · "))
}

impl Daemon {
    fn refresh_shell_env(&self) {
        if let Some(p) = agents::login_shell_path() {
            *self.login_path.lock().unwrap() = Some(p);
        }
        *self.aliases.lock().unwrap() = agents::login_aliases();
    }

    fn changed(&self) {
        let _ = self.dirty.send(());
    }

    fn persist_session(&self, s: &Session) {
        let store = self.store.lock().unwrap();
        let _ = store.put("session", &s.id, s);
        // Agent sessions also go to the history (kept after the session is removed, to resume later).
        if s.kind == SessionKind::Agent {
            let _ = store.put_history(s);
        }
    }

    /// Stores a notification (notification center) and tells the clients.
    fn notify(&self, n: Notification) {
        self.mobile_notify(&n);
        let stored = self.store.lock().unwrap().add_notification(&n);
        match stored {
            Ok(st) => self.emit("notify", serde_json::to_value(st).unwrap()),
            Err(_) => self.emit("notify", serde_json::to_value(n).unwrap()),
        }
    }

    fn notifications_changed(&self) {
        self.emit("notifications_changed", json!({}));
    }

    fn emit(&self, event: &str, data: Value) {
        let line = serde_json::to_string(&json!({ "event": event, "data": data })).unwrap();
        self.subs.lock().unwrap().retain(|tx| tx.send(line.clone()).is_ok());
    }

    fn put_tasks(&self, list: &[Task]) -> Result<()> {
        let store = self.store.lock().unwrap();
        for t in list {
            store.put("task", &t.id, t)?;
        }
        Ok(())
    }

    /// The slash commands of a session's agent (its profile's kind and config folder, its project's own).
    pub fn session_commands(&self, id: &str) -> Result<Vec<commands::Command>> {
        let (kind, env, project) = {
            let st = self.state.lock().unwrap();
            let s = st.sessions.iter().find(|s| s.id == id).ok_or_else(|| anyhow!("no session {id}"))?;
            let p = s.profile_id.as_ref().and_then(|pid| st.profiles.iter().find(|p| &p.id == pid));
            let kind = match s.agent_app.as_deref() {
                Some("claude-code") => AgentKind::Claude,
                Some("codex") => AgentKind::Codex,
                Some("antigravity") => AgentKind::Antigravity,
                _ => p.map(|p| p.kind).unwrap_or(AgentKind::Generic),
            };
            let project = st.projects.iter().find(|pr| pr.id == s.project_id).map(|pr| std::path::PathBuf::from(&pr.path));
            (kind, p.map(|p| p.env.clone()).unwrap_or_default(), project)
        };
        let home = util::home_dir();
        let config = commands::config_dir(kind, &env, &home);
        Ok(commands::list(kind, &config, &home, project.as_deref()))
    }

    /// Types `text` into a session and presses Enter, the way the app sends a message: as a paste when the
    /// program takes bracketed paste (an agent's prompt), then Enter a moment later so it isn't part of it.
    /// Claude Code gets it typed instead (see `typed_for_claude`). A space ends it: Enter right after an `@file`
    /// (an image the phone attached) picked the file in Claude's completion menu and the message stayed unsent.
    fn type_text(&self, id: &str, text: &str) -> Result<()> {
        let screen = HolderClient::request(&self.paths, id, &HolderRequest::ScreenText)?;
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let text = if text.ends_with(char::is_whitespace) { text } else { format!("{text} ") };
        // Claude Code: what it reported itself as, or else the profile the session was started with (a session
        // started from a Claude profile doesn't always report its app).
        let claude = {
            let st = self.state.lock().unwrap();
            st.sessions.iter().find(|s| s.id == id).is_some_and(|s| match s.agent_app.as_deref() {
                Some(app) => app == "claude-code",
                None => s.profile_id.as_ref().and_then(|pid| st.profiles.iter().find(|p| &p.id == pid))
                    .is_some_and(|p| p.kind == octomux_proto::control::AgentKind::Claude),
            })
        };
        let data = match typed_for_claude(&text) {
            Some(typed) if claude => typed,
            _ if screen["bracketed_paste"].as_bool() == Some(true) => format!("\x1b[200~{text}\x1b[201~"),
            _ => text,
        };
        let mut c = HolderClient::connect(&self.paths, id, Role::Control, 0, 0)?;
        c.send(&Frame::new(Kind::Input, data.into_bytes()))?;
        std::thread::sleep(Duration::from_millis(120));
        c.send(&Frame::new(Kind::Input, b"\r".to_vec()))?;
        Ok(())
    }

    fn with_session<R>(&self, id: &str, f: impl FnOnce(&mut Session) -> R) -> Option<R> {
        let mut st = self.state.lock().unwrap();
        let s = st.sessions.iter_mut().find(|s| s.id == id)?;
        let r = f(s);
        let copy = s.clone();
        drop(st);
        self.persist_session(&copy);
        Some(r)
    }

    /// Stores (or with null removes) a setting and tells the clients.
    pub fn put_setting(&self, scope: String, key: String, value: Value) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        st.settings.retain(|x| !(x.scope == scope && x.key == key));
        let skey = format!("{scope}|{key}");
        if value.is_null() {
            self.store.lock().unwrap().delete("setting", &skey)?;
        } else {
            let setting = Setting { scope, key, value };
            self.store.lock().unwrap().put("setting", &skey, &setting)?;
            st.settings.push(setting);
        }
        drop(st);
        self.changed();
        Ok(())
    }

    /// A closed-lid time limit setting in hours (0 = none), as a duration.
    fn lid_hours(&self, key: &str, default: u64) -> Option<Duration> {
        match self.setting(key, None).and_then(|v| v.as_u64()).unwrap_or(default) {
            0 => None,
            h => Some(Duration::from_secs(h * 3600)),
        }
    }

    /// Keep-awake from the `power.*` settings and how many agents are working now.
    pub fn apply_power(&self) -> Value {
        // A timed keep-awake (`power.until`, unix seconds) ends by going back to `power.after`.
        if let Some(until) = self.setting("power.until", None).and_then(|v| v.as_i64()) {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
            if now >= until {
                let after = self.setting("power.after", None).filter(|v| v.as_str().is_some_and(|m| m != "off"));
                let _ = self.put_setting("global".into(), "power.keep_awake".into(), after.unwrap_or(Value::Null));
                let _ = self.put_setting("global".into(), "power.until".into(), Value::Null);
                let _ = self.put_setting("global".into(), "power.after".into(), Value::Null);
            }
        }
        let working = {
            let st = self.state.lock().unwrap();
            st.sessions.iter().filter(|s| s.activity == Activity::Working).count()
        };
        let b = |k: &str| self.setting(k, None).and_then(|v| v.as_bool()).unwrap_or(false);
        let inputs = power::Inputs {
            mode: power::Mode::parse(self.setting("power.keep_awake", None).as_ref()),
            working,
            display: b("power.display"),
            lid: b("power.lid"),
            lid_on_battery: b("power.lid_on_battery"),
            lid_max: self.lid_hours("power.lid_max_hours", power::DEFAULT_LID_HOURS),
            lid_max_battery: self.lid_hours("power.lid_max_hours_battery", power::DEFAULT_LID_HOURS_BATTERY),
        };
        let (mut st, tripped) = self.power.apply(inputs, &self.paths.run_dir().join("lid-awake"));
        if let Some(t) = tripped {
            self.events.push(util::now_millis(), "", "power", t.reason, "closed-lid keep-awake stopped");
            self.notify(Notification {
                session_id: String::new(),
                project_id: String::new(),
                kind: "power".into(),
                title: "Octomux let your Mac sleep".into(),
                body: power::trip_message(t.reason, t.hours),
            });
        }
        if let Some(until) = self.setting("power.until", None) {
            st["until"] = until;
        }
        st
    }

    pub fn setting(&self, key: &str, project_id: Option<&str>) -> Option<Value> {
        let st = self.state.lock().unwrap();
        let mut scopes = Vec::new();
        if let Some(pid) = project_id {
            scopes.push(format!("project:{pid}"));
            if let Some(p) = st.projects.iter().find(|p| p.id == pid) {
                scopes.push(format!("workspace:{}", p.workspace_id));
            }
        }
        scopes.push("global".into());
        for sc in scopes {
            if let Some(s) = st.settings.iter().find(|s| s.scope == sc && s.key == key) {
                return Some(s.value.clone());
            }
        }
        None
    }

    /// Startup: re-attach to live holders, restore sessions whose holders vanished.
    fn reconcile(self: &Arc<Self>) {
        let ids: Vec<(String, SessionState)> =
            self.state.lock().unwrap().sessions.iter().map(|s| (s.id.clone(), s.state)).collect();
        let boot = util::boot_time();
        let last_boot = self.store.lock().unwrap().get_meta("boot_time").and_then(|v| v.parse::<u64>().ok());
        let rebooted = last_boot.is_some_and(|b| b.abs_diff(boot) > 2);
        let _ = self.store.lock().unwrap().set_meta("boot_time", &boot.to_string());
        for (id, st) in ids {
            match st {
                SessionState::Running | SessionState::Interrupted => {
                    if holder_alive(&self.paths, &id) {
                        self.with_session(&id, |s| s.state = SessionState::Running);
                        self.start_monitor(&id);
                    } else {
                        // Exited while we were away?
                        let exited = std::fs::read(self.paths.holder_exit(&id)).ok().and_then(|b| serde_json::from_slice::<octomux_proto::ExitInfo>(&b).ok());
                        if let (Some(info), false) = (exited, rebooted) {
                            self.with_session(&id, |s| {
                                s.state = SessionState::Exited;
                                s.exit_code = info.code;
                            });
                        } else {
                            self.with_session(&id, |s| s.state = SessionState::Interrupted);
                            if let Err(e) = self.spawn_session(&id, true) {
                                eprintln!("[ade-daemon] restore {id} failed: {e:#}");
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        self.changed();
    }

    fn spawn_session(self: &Arc<Self>, id: &str, restoring: bool) -> Result<()> {
        if !self.spawning.lock().unwrap().insert(id.to_string()) {
            return Ok(()); // already being spawned
        }
        let r = self.spawn_session_inner(id, restoring, 120, 40);
        self.spawning.lock().unwrap().remove(id);
        r
    }

    fn spawn_session_inner(self: &Arc<Self>, id: &str, restoring: bool, cols: u16, rows: u16) -> Result<()> {
        if holder_alive(&self.paths, id) {
            self.start_monitor(id);
            return Ok(());
        }
        let (session, profile) = {
            let st = self.state.lock().unwrap();
            let s = st.sessions.iter().find(|s| s.id == id).cloned().ok_or_else(|| anyhow!("no such session {id}"))?;
            let p = s.profile_id.as_ref().and_then(|pid| st.profiles.iter().find(|p| &p.id == pid).cloned());
            (s, p)
        };
        if session.kind == SessionKind::Agent && profile.is_none() {
            bail!("agent profile for session {id} no longer exists");
        }
        let aliases = self.aliases.lock().unwrap().clone();
        let prompt = self.prompts.lock().unwrap().remove(id);
        // Settings → MCP → Octomux browser: Off keeps the tools out of new sessions (Ask and On add them; the app
        // asks); "Claude in Chrome for Claude" leaves Claude sessions only the task tools.
        let browser = agents::BrowserMcp::from_settings(
            self.setting("browser.access", None).as_ref().and_then(|v| v.as_str()),
            self.setting("browser.agent_tools", None).and_then(|v| v.as_bool()),
            self.setting("browser.prefer_claude_chrome", None).and_then(|v| v.as_bool()).unwrap_or(false),
        );
        let mut spec = agents::build_launch_with_prompt(&self.paths, &session, profile.as_ref(), restoring, &aliases, prompt.as_deref(), browser);
        if let Some(p) = self.login_path.lock().unwrap().clone() {
            spec.env.push(("PATH".into(), p));
        }
        let exe = std::env::current_exe()?;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("holder").args(["--id", id, "--cwd", &spec.cwd, "--cols", &cols.to_string(), "--rows", &rows.to_string()]);
        for (k, v) in &spec.env {
            cmd.arg("--env").arg(format!("{k}={v}"));
        }
        cmd.arg("--").args(&spec.argv);
        let log = std::fs::OpenOptions::new().create(true).append(true).open(self.paths.logs_dir().join("holders.log"))?;
        cmd.env(octomux_proto::HOME_VAR, &self.paths.home).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(log);
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }
        let mut child = cmd.spawn().context("spawn holder")?;
        // Reap the holder's direct parent link in the background (it runs on its own).
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !holder_alive(&self.paths, id) {
            if Instant::now() > deadline {
                bail!("holder for {id} did not come up");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let now = util::now_secs();
        self.with_session(id, |s| {
            s.state = SessionState::Running;
            s.exit_code = None;
            s.activity = Activity::Idle;
            // A new process: whatever reported before is gone, until the new one reports itself.
            s.reports_status = false;
            s.last_activity_at = now;
            if spec.agent_session_id.is_some() {
                s.agent_session_id = spec.agent_session_id.clone();
            }
        });
        self.start_monitor(id);
        // A terminal tab that had an agent conversation open when it was stopped (or crashed): reopen it in
        // the new shell, typed as the user would, so leaving the agent lands in the shell again.
        if session.kind == SessionKind::Terminal {
            if let Some(r) = session.resume_agent.as_ref().filter(|r| matches!(r.app.as_str(), "claude-code" | "codex")) {
                let (var, cmd) = if r.app == "codex" { ("CODEX_HOME", "codex resume") } else { ("CLAUDE_CONFIG_DIR", "claude --resume") };
                let flags: String = r.args.iter().map(|a| format!(" {}", util::shell_quote(a))).collect();
                let line = match &r.config_dir {
                    Some(d) => format!("{var}={} {cmd} {}{flags}\r", util::shell_quote(d), util::shell_quote(&r.session_id)),
                    None => format!("{cmd} {}{flags}\r", util::shell_quote(&r.session_id)),
                };
                if let Ok(mut c) = HolderClient::connect(&self.paths, id, Role::Control, 0, 0) {
                    let _ = c.send(&Frame::new(Kind::Input, line.into_bytes()));
                }
                self.resuming.lock().unwrap().insert(id.to_string(), Instant::now());
                self.with_session(id, |s| s.agent_app = Some(r.app.clone()));
            }
        }
        self.changed();
        Ok(())
    }

    fn start_monitor(self: &Arc<Self>, id: &str) {
        if !self.monitored.lock().unwrap().insert(id.to_string()) {
            return;
        }
        let legacy = std::fs::read_to_string(self.paths.holder_info(id)).ok()
            .and_then(|t| serde_json::from_str::<octomux_proto::HolderInfo>(&t).ok())
            .is_some_and(|i| !i.screen_activity);
        if legacy {
            self.legacy_screens.lock().unwrap().insert(id.to_string(), None);
        }
        let d = self.clone();
        let id = id.to_string();
        std::thread::spawn(move || {
            let mut exited = None;
            if let Ok(mut c) = HolderClient::connect(&d.paths, &id, Role::Monitor, 0, 0) {
                loop {
                    match c.recv() {
                        Ok(Some(f)) if f.kind == Kind::Event => {
                            if let Ok(ev) = f.parse_json::<HolderEvent>() {
                                d.on_holder_event(&id, ev);
                            }
                        }
                        Ok(Some(f)) if f.kind == Kind::Exited => {
                            exited = f.parse_json::<octomux_proto::ExitInfo>().ok();
                        }
                        Ok(Some(_)) => {}
                        _ => break,
                    }
                }
            }
            d.monitored.lock().unwrap().remove(&id);
            d.legacy_screens.lock().unwrap().remove(&id);
            d.on_holder_gone(&id, exited);
        });
    }

    fn on_holder_gone(self: &Arc<Self>, id: &str, exited: Option<octomux_proto::ExitInfo>) {
        let exited = exited.or_else(|| std::fs::read(self.paths.holder_exit(id)).ok().and_then(|b| serde_json::from_slice(&b).ok()));
        let stopping_all = self.stopping_all.load(std::sync::atomic::Ordering::SeqCst);
        let profile_id = self.with_session(id, |s| {
            match (s.state, &exited) {
                (SessionState::Stopped, _) => {}
                (_, _) if stopping_all => s.state = SessionState::Interrupted,
                (_, Some(info)) => {
                    s.state = SessionState::Exited;
                    s.exit_code = info.code;
                }
                (_, None) => s.state = SessionState::Interrupted,
            }
            s.activity = Activity::Idle;
            s.profile_id.clone()
        });
        if profile_id.is_none() {
            return; // session removed
        }
        // Remember Codex conversation ids for later resume.
        if let Some(Some(pid)) = profile_id {
            let (prof, sess) = {
                let st = self.state.lock().unwrap();
                (st.profiles.iter().find(|p| p.id == pid).cloned(), st.sessions.iter().find(|s| s.id == id).cloned())
            };
            if let (Some(p), Some(s)) = (prof, sess) {
                if s.agent_session_id.is_none() {
                    let found = match p.kind {
                        AgentKind::Codex => agents::discover_codex_session(&p, &s.cwd, s.created_at),
                        AgentKind::Antigravity => agents::discover_antigravity_session(&s.cwd, s.created_at),
                        _ => None,
                    };
                    if let Some(cid) = found {
                        self.with_session(id, |s| s.agent_session_id = Some(cid));
                    }
                }
            }
        }
        self.changed();
    }

    /// Saves rate-limit readings for a profile (replacing the same windows).
    fn store_usage(&self, profile_id: &str, readings: Vec<(String, f64, Option<i64>)>) -> usize {
        if readings.is_empty() {
            return 0;
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let n = readings.len();
        let mut crossed: Vec<(String, f64, f64, Option<i64>)> = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            let store = self.store.lock().unwrap();
            for (window, pct, resets_at) in readings {
                let r = UsageReading { profile_id: profile_id.to_string(), window, used_percent: pct, resets_at, observed_at: now };
                if let Some(old) = st.usage.iter().find(|x| x.profile_id == r.profile_id && x.window == r.window) {
                    crossed.push((r.window.clone(), old.used_percent, r.used_percent, r.resets_at));
                }
                st.usage.retain(|x| !(x.profile_id == r.profile_id && x.window == r.window));
                let _ = store.put("usage", &format!("{}:{}", r.profile_id, r.window), &r);
                st.usage.push(r);
            }
        }
        for (window, before, after, resets_at) in crossed {
            self.mobile_usage_changed(profile_id, &window, before, after, resets_at);
        }
        self.changed();
        n
    }

    /// Claude limits from `claude -p /usage` (a local command: no model call), per Claude profile, so the
    /// numbers are current even when no Claude session in Octomux ran a turn lately (usage from other
    /// terminals or apps counts too). One run at a time; each is cut off after 30 s.
    fn poll_claude_usage(self: &Arc<Self>, only: Option<&[String]>) {
        if octomux_proto::env_var_os("NO_USAGE_PROBE").is_some() || self.claude_usage_running.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let profiles: Vec<Profile> = {
            let st = self.state.lock().unwrap();
            st.profiles
                .iter()
                .filter(|p| p.kind == AgentKind::Claude && p.enabled && only.is_none_or(|ids| ids.iter().any(|i| i == &p.id)))
                .cloned()
                .collect()
        };
        let aliases = self.aliases.lock().unwrap().clone();
        let path = self.login_path.lock().unwrap().clone();
        for p in profiles {
            let argv = agents::claude_usage_argv(&p, &aliases);
            let Some((exe, rest)) = argv.split_first() else { continue };
            let mut cmd = std::process::Command::new(exe);
            cmd.args(rest).current_dir(&self.paths.home).stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
            if let Some(path) = &path {
                cmd.env("PATH", path);
            }
            for (k, v) in &p.env {
                cmd.env(k, util::expand_tilde(v));
            }
            let Ok(mut child) = cmd.spawn() else { continue };
            let deadline = Instant::now() + Duration::from_secs(30);
            let ok = loop {
                match child.try_wait() {
                    Ok(Some(st)) => break st.success(),
                    Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break false;
                    }
                }
            };
            if !ok {
                continue;
            }
            let mut out = String::new();
            if let Some(mut so) = child.stdout.take() {
                use std::io::Read;
                let _ = so.read_to_string(&mut out);
            }
            let text = serde_json::from_str::<Value>(out.trim()).ok().and_then(|v| v["result"].as_str().map(String::from)).unwrap_or_default();
            let readings = agents::parse_claude_usage(&text, util::now_secs() as i64);
            self.store_usage(&p.id, readings);
        }
        self.claude_usage_running.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Codex rate limits from its rollout files (profiles with a running session), on `usage.refresh`.
    fn poll_codex_usage(&self, only: Option<&[String]>) {
        let profiles: Vec<(Profile, Vec<String>)> = {
            let st = self.state.lock().unwrap();
            st.profiles
                .iter()
                .filter(|p| p.kind == AgentKind::Codex && only.is_none_or(|ids| ids.iter().any(|i| i == &p.id)))
                .filter_map(|p| {
                    let running: Vec<&Session> = st.sessions.iter().filter(|s| s.profile_id.as_deref() == Some(&p.id) && s.state == SessionState::Running).collect();
                    (!running.is_empty()).then(|| (p.clone(), running.iter().filter_map(|s| s.transcript_path.clone()).collect()))
                })
                .collect()
        };
        for (p, rollouts) in profiles {
            let r = agents::codex_rate_limits(&p, &rollouts);
            self.store_usage(&p.id, r);
        }
    }

    /// Picks up conversation titles agents write to their transcripts (only the new bytes each time).
    pub(crate) fn poll_agent_titles(&self) {
        let targets: Vec<(String, String)> = {
            let st = self.state.lock().unwrap();
            st.sessions
                .iter()
                .filter(|s| s.state == SessionState::Running)
                .filter_map(|s| s.transcript_path.clone().map(|p| (s.id.clone(), p)))
                .collect()
        };
        let mut updates = Vec::new();
        let mut interrupted = Vec::new();
        let mut codex_turns = Vec::new();
        {
            let mut scans = self.title_scan.lock().unwrap();
            scans.retain(|id, _| targets.iter().any(|(t, _)| t == id));
            for (id, path) in targets {
                let sc = scans.entry(id.clone()).or_default();
                if sc.path != path {
                    *sc = TitleScan { path: path.clone(), ..Default::default() };
                }
                // Codex keeps conversation names apart from the rollout (renames don't touch it).
                let codex = agents::parse_rollout_path(&path);
                if let Some(name) = codex.as_ref().and_then(|c| self.codex_thread_name(c)) {
                    updates.push((id.clone(), name));
                }
                let Ok(mut f) = std::fs::File::open(&path) else { continue };
                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                if len < sc.offset {
                    *sc = TitleScan { path: path.clone(), ..Default::default() };
                }
                if len == sc.offset {
                    continue;
                }
                use std::io::{Read, Seek, SeekFrom};
                if f.seek(SeekFrom::Start(sc.offset)).is_err() {
                    continue;
                }
                let mut buf = Vec::new();
                if f.take(len - sc.offset).read_to_end(&mut buf).is_err() {
                    continue;
                }
                // Only whole lines; a partial last line is read again next time.
                let Some(end) = buf.iter().rposition(|b| *b == b'\n') else { continue };
                let first = sc.offset == 0;
                sc.offset += end as u64 + 1;
                let (mut c, mut a) = (sc.custom.take(), sc.ai.take());
                let chunk = String::from_utf8_lossy(&buf[..end]);
                scan_titles(&chunk, &mut c, &mut a);
                if let Some((true, ts)) = last_turn_record(&chunk) {
                    interrupted.push((id.clone(), ts));
                }
                // A resumed conversation's file starts with its old turns: only a fresh one counts there.
                if let Some((turn, ts)) = codex.as_ref().and_then(|_| agents::codex_last_turn_event(&chunk)) {
                    if !first || ts.is_some_and(|t| t + 5_000 >= util::now_millis()) {
                        codex_turns.push((id.clone(), turn));
                    }
                }
                sc.custom = c;
                sc.ai = a;
                if let Some(t) = sc.custom.clone().or_else(|| sc.ai.clone()) {
                    updates.push((id, t));
                }
            }
        }
        for (id, ts) in interrupted {
            self.on_interrupt(&id, ts);
        }
        for (id, turn) in codex_turns {
            self.on_codex_turn(&id, turn);
        }
        let mut any = false;
        for (id, t) in updates {
            if self.with_session(&id, |s| {
                let changed = s.agent_title != t;
                s.agent_title = t.clone();
                changed
            }) == Some(true)
            {
                any = true;
            }
        }
        if any {
            self.changed();
        }
    }

    /// A program that reported its state (OSC 7501), or a claude a terminal tab learned about from hooks, sends
    /// no `clear` / SessionEnd when killed: find its process once, then treat its exit as that `clear`.
    pub(crate) fn check_reporting_programs(&self) {
        let reporting: Vec<(String, Option<String>)> = {
            let st = self.state.lock().unwrap();
            st.sessions
                .iter()
                // Terminal tabs only: a launched agent that dies ends its session anyway. `agent_app` is set
                // there both by reports (OSC 7501 `app`) and by hooks; a non-agent program that reports
                // (`cargo`) has an app we don't know by name and is left to its own `clear`.
                .filter(|s| s.state == SessionState::Running && s.kind != SessionKind::Agent && (s.reports_status || s.agent_app.is_some()))
                .map(|s| (s.id.clone(), s.agent_app.clone()))
                .collect()
        };
        // Only while the tab itself lives: a dead holder (crash, reboot; the daemon starting up still lists it
        // as running) is the restore's business, and must keep what it resumes.
        let reporting: Vec<(String, Option<String>)> = reporting.into_iter().filter(|(id, _)| holder_alive(&self.paths, id)).collect();
        let mut pids = self.program_pid.lock().unwrap();
        pids.retain(|id, _| reporting.iter().any(|(r, _)| r == id));
        let mut gone = Vec::new();
        let mut resuming = self.resuming.lock().unwrap();
        resuming.retain(|_, t| t.elapsed() < Duration::from_secs(60));
        for (id, app) in reporting {
            let pid = match pids.get(&id) {
                Some(p) => *p,
                None => match self.find_program_pid(&id, app.as_deref()) {
                    Some(Some(p)) => {
                        resuming.remove(&id);
                        *pids.entry(id.clone()).or_insert(p)
                    }
                    // Typed for a restore a moment ago: still starting.
                    Some(None) if resuming.contains_key(&id) => continue,
                    Some(None) => {
                        gone.push(id); // a known app no longer running (e.g. reported before a daemon restart)
                        continue;
                    }
                    None => *pids.entry(id.clone()).or_insert(-1),
                },
            };
            if pid > 0 && unsafe { libc::kill(pid, 0) } != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                pids.remove(&id);
                gone.push(id);
            }
        }
        let alive: Vec<(String, i32)> = pids.iter().filter(|(_, p)| **p > 0).map(|(i, p)| (i.clone(), *p)).collect();
        drop(resuming);
        drop(pids);
        for id in gone {
            self.on_holder_event(&id, HolderEvent::ProgramStatus { state: "clear".into(), app: String::new(), kind: String::new() });
        }
        // Without hooks a terminal tab's claude doesn't tell us its conversation: read Claude's own record of it
        // now and then (it changes on /clear and /resume).
        for (id, pid) in alive {
            let due = {
                let mut last = self.resume_scan.lock().unwrap();
                let t = last.entry(id.clone()).or_insert(Instant::now() - Duration::from_secs(60));
                (t.elapsed() >= Duration::from_secs(2)).then(|| *t = Instant::now()).is_some()
            };
            let Some((claude, hooked)) = self.with_session(&id, |s| (s.agent_app.as_deref() == Some("claude-code"), s.resume_agent.as_ref().is_some_and(|r| r.from_hook))) else { continue };
            if !due || !claude {
                continue;
            }
            // The hook tells the conversation, not the flags claude was started with.
            let found = if hooked {
                let args = agents::running_resume_flags("claude-code", pid);
                self.with_session(&id, |s| s.resume_agent.clone()).flatten().zip(args).map(|(r, args)| ResumeAgent { args, ..r })
            } else {
                self.find_claude_conversation(&id, pid)
            };
            if let Some(r) = found {
                let changed = self.with_session(&id, |s| {
                    let c = s.resume_agent.as_ref() != Some(&r);
                    s.resume_agent = Some(r.clone());
                    c
                });
                if changed == Some(true) {
                    if let Some(copy) = self.with_session(&id, |s| s.clone()) {
                        self.persist_session(&copy);
                    }
                }
            }
        }
    }

    /// The conversation a claude process works on, as Claude itself records it: `<config>/sessions/<pid>.json`
    /// (`pid`, `sessionId`, `startedAt` ms; rewritten on /clear and /resume). The start time must match the
    /// process's, so a reused pid never picks up another claude's record. No record (an older Claude): None —
    /// no resume beats resuming the wrong conversation.
    fn find_claude_conversation(&self, _id: &str, pid: i32) -> Option<ResumeAgent> {
        let started = crate::procs::start_time(pid)? as i64;
        let home = util::home_dir();
        let mut configs = vec![home.join(".claude")];
        if let Ok(rd) = std::fs::read_dir(&home) {
            configs.extend(rd.flatten().filter(|e| e.file_name().to_string_lossy().starts_with(".claude-") && e.path().is_dir()).map(|e| e.path()));
        }
        for cfg in configs {
            let Ok(text) = std::fs::read_to_string(cfg.join("sessions").join(format!("{pid}.json"))) else { continue };
            let Some(r) = claude_session_record(&text, pid, started) else { continue };
            return Some(ResumeAgent { app: "claude-code".into(), session_id: r, config_dir: (cfg != home.join(".claude")).then(|| cfg.to_string_lossy().into_owned()), from_hook: false, args: agents::running_resume_flags("claude-code", pid).unwrap_or_default() });
        }
        None
    }

    /// Running sessions and the pid their holder started (the shell, or the agent itself).
    fn session_roots(&self) -> Vec<(String, i32)> {
        let ids: Vec<String> = self.state.lock().unwrap().sessions.iter().filter(|s| s.state == SessionState::Running).map(|s| s.id.clone()).collect();
        ids.into_iter()
            .filter_map(|id| {
                let info: Value = serde_json::from_str(&std::fs::read_to_string(self.paths.holder_info(&id)).ok()?).ok()?;
                let pid = info.get("child_pid")?.as_i64()? as i32;
                Some((id, pid))
            })
            .collect()
    }

    /// Settings → Sessions → "Stop idle agents": a launched agent that finished (or sits idle) with nothing left
    /// running and no output for that many minutes is stopped. Its conversation resumes with Resume.
    fn stop_idle_agents(&self) {
        let mins = self.setting("sessions.auto_stop_idle_mins", None).and_then(|v| v.as_f64()).unwrap_or(0.0);
        if mins <= 0.0 {
            return;
        }
        let now = util::now_secs();
        let idle: Vec<String> = {
            let st = self.state.lock().unwrap();
            st.sessions
                .iter()
                .filter(|s| {
                    s.state == SessionState::Running
                        && s.kind == SessionKind::Agent
                        && matches!(s.activity, Activity::Done | Activity::Idle)
                        && s.background_shells == 0
                        && now.saturating_sub(s.last_activity_at) as f64 >= mins * 60.0
                })
                .map(|s| s.id.clone())
                .collect()
        };
        for id in idle {
            eprintln!("[sessions] stopping {id}: idle for {mins} min");
            self.with_session(&id, |s| {
                s.state = SessionState::Stopped;
                s.activity = Activity::Idle;
            });
            let _ = HolderClient::request(&self.paths, &id, &HolderRequest::Kill);
            self.changed();
        }
    }

    /// Settings → Sessions → "Close stopped agent tabs": an agent tab that has been stopped or ended for that many
    /// hours is closed. The session stays in the sidebar (Resume there opens it again). Pinned tabs stay.
    fn close_stopped_agents(&self) {
        let hours = self.setting("sessions.close_stopped_after_hours", None).and_then(|v| v.as_f64()).unwrap_or(0.0);
        if hours <= 0.0 {
            return;
        }
        let now = util::now_secs();
        let old: Vec<(String, String)> = {
            let st = self.state.lock().unwrap();
            st.sessions
                .iter()
                .filter(|s| {
                    s.kind == SessionKind::Agent
                        && matches!(s.state, SessionState::Stopped | SessionState::Exited)
                        && st.tabs.iter().any(|t| t.layout.sessions().contains(&s.id))
                        && now.saturating_sub(s.last_activity_at) as f64 >= hours * 3600.0
                })
                .map(|s| (s.id.clone(), s.project_id.clone()))
                .collect()
        };
        let mut closed = false;
        for (id, project) in old {
            let pinned: Vec<String> = self
                .setting("tabs.pinned", Some(&project))
                .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
                .unwrap_or_default();
            let in_pinned = self.state.lock().unwrap().tabs.iter().any(|t| pinned.contains(&t.id) && t.layout.sessions().contains(&id));
            if in_pinned {
                continue;
            }
            eprintln!("[sessions] closing the tab of {id}: stopped for {hours} h");
            self.detach_from_tabs(&id);
            closed = true;
        }
        if closed {
            self.changed();
        }
    }

    /// The reporting program among the session's processes: the shallowest descendant of its shell named
    /// like the app (`claude` for claude-code; Claude's binary lives in `…/claude/versions/<v>`).
    /// None: can't tell (unknown app, no holder info, ps failed); Some(None): a known app that is not running.
    fn find_program_pid(&self, id: &str, app: Option<&str>) -> Option<Option<i32>> {
        let names: &[&str] = match app? {
            "claude-code" | "claude" => &["claude"],
            "codex" => &["codex"],
            _ => return None,
        };
        let info: Value = serde_json::from_str(&std::fs::read_to_string(self.paths.holder_info(id)).ok()?).ok()?;
        let root = info.get("child_pid")?.as_i64()? as i32;
        let out = std::process::Command::new("ps").args(["-A", "-o", "pid=,ppid=,comm="]).output().ok()?;
        let rows: Vec<(i32, i32, String)> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.collect::<Vec<_>>().join(" ")))
            })
            .collect();
        let matches = |comm: &str| {
            let base = comm.rsplit('/').next().unwrap_or(comm);
            names.contains(&base) || (names.contains(&"claude") && comm.contains("/claude/versions/"))
        };
        // Breadth-first from the shell, so an agent's own nested `claude -p` (deeper) is never picked.
        let mut level = vec![root];
        for _ in 0..8 {
            if let Some(p) = rows.iter().find(|(pid, _, c)| level.contains(pid) && matches(c)) {
                return Some(Some(p.0));
            }
            level = rows.iter().filter(|(_, pp, _)| level.contains(pp)).map(|(pid, _, _)| *pid).collect();
            if level.is_empty() {
                break;
            }
        }
        Some(None)
    }

    /// A turn event from the rollout of a Codex that doesn't report its state (older than 0.164). Codex that
    /// reports is left to its reports, which also know when it waits for an approval.
    fn on_codex_turn(&self, id: &str, turn: agents::CodexTurn) {
        if self.with_session(id, |s| s.reports_status) != Some(false) {
            return;
        }
        match turn {
            agents::CodexTurn::Started => self.set_activity(id, Activity::Working),
            agents::CodexTurn::Complete => self.set_activity(id, Activity::Done),
            agents::CodexTurn::Aborted => self.on_interrupt(id, None),
        }
    }

    /// The conversation's name in `<CODEX_HOME>/session_index.jsonl`, read again only when that file changes.
    fn codex_thread_name(&self, c: &agents::CodexConversation) -> Option<String> {
        let file = c.codex_home.join("session_index.jsonl");
        let mtime = std::fs::metadata(&file).and_then(|m| m.modified()).ok()?;
        let mut names = self.codex_names.lock().unwrap();
        if names.get(&c.codex_home).is_none_or(|(t, _)| *t != mtime) {
            let map = agents::parse_session_index(&std::fs::read_to_string(&file).unwrap_or_default());
            names.insert(c.codex_home.clone(), (mtime, map));
        }
        names.get(&c.codex_home)?.1.get(&c.id).cloned()
    }

    /// The conversation of every running Codex: launched Codex agents, and a `codex` running in a terminal tab
    /// (it reports `app=codex`). Read from the rollout file the process keeps open, every 2 s (it changes on
    /// /new and /resume). Gives the chat view and the title scan their transcript, a launched session the id it
    /// resumes with, and a terminal tab the conversation to reopen (`codex resume`) when it is restored.
    pub(crate) fn track_codex(&self) {
        let targets: Vec<(String, bool)> = {
            let st = self.state.lock().unwrap();
            st.sessions
                .iter()
                .filter(|s| s.state == SessionState::Running)
                .filter_map(|s| {
                    let launched = s.kind == SessionKind::Agent
                        && s.profile_id.as_ref().is_some_and(|pid| st.profiles.iter().any(|p| &p.id == pid && p.kind == AgentKind::Codex));
                    let typed = s.kind != SessionKind::Agent && s.agent_app.as_deref() == Some("codex");
                    (launched || typed).then(|| (s.id.clone(), launched))
                })
                .collect()
        };
        let targets: Vec<(String, bool)> = targets.into_iter().filter(|(id, _)| holder_alive(&self.paths, id)).collect();
        self.codex_startup_dialogs(&targets);
        let mut found = Vec::new();
        {
            let mut scans = self.codex_scan.lock().unwrap();
            scans.retain(|id, _| targets.iter().any(|(t, _)| t == id));
            for (id, launched) in targets {
                let e = scans.entry(id.clone()).or_insert((0, Instant::now() - Duration::from_secs(60)));
                if e.1.elapsed() < Duration::from_secs(2) {
                    continue;
                }
                e.1 = Instant::now();
                if e.0 <= 0 || unsafe { libc::kill(e.0, 0) } != 0 {
                    e.0 = match self.find_program_pid(&id, Some("codex")) {
                        Some(Some(p)) => p,
                        _ => 0,
                    };
                }
                if e.0 > 0 {
                    if let Some(c) = agents::codex_conversation_of(e.0) {
                        found.push((id, launched, e.0, c));
                    }
                }
            }
        }
        let default_home = util::home_dir().join(".codex");
        for (id, launched, pid, c) in found {
            let changed = self.with_session(&id, |s| {
                let before = (s.transcript_path.clone(), s.agent_session_id.clone(), s.resume_agent.clone());
                // Another conversation in the same tab (/new, /resume): its first message is not ours.
                if s.transcript_path.is_some() && s.transcript_path.as_deref() != Some(c.path.as_str()) {
                    s.first_prompt = None;
                }
                s.transcript_path = Some(c.path.clone());
                if launched {
                    s.agent_session_id = Some(c.id.clone());
                } else {
                    let config_dir = (c.codex_home != default_home).then(|| c.codex_home.to_string_lossy().into_owned());
                    let args = agents::running_resume_flags("codex", pid)
                        .or_else(|| s.resume_agent.as_ref().filter(|r| r.app == "codex").map(|r| r.args.clone()))
                        .unwrap_or_default();
                    s.resume_agent = Some(ResumeAgent { app: "codex".into(), session_id: c.id.clone(), config_dir, from_hook: false, args });
                }
                before != (s.transcript_path.clone(), s.agent_session_id.clone(), s.resume_agent.clone())
            });
            // The first message typed into it, for "Tab titles from your first message" (Claude's comes with
            // its UserPromptSubmit hook).
            let mut prompt_found = false;
            if self.with_session(&id, |s| s.first_prompt.is_none()) == Some(true) {
                if let Some(p) = agents::codex_first_prompt(&c.path).map(|t| first_prompt_line(&t)).filter(|t| !t.is_empty()) {
                    prompt_found = self.with_session(&id, |s| s.first_prompt.is_none().then(|| s.first_prompt = Some(p)).is_some()) == Some(true);
                }
            }
            if changed == Some(true) || prompt_found {
                if let Some(copy) = self.with_session(&id, |s| s.clone()) {
                    self.persist_session(&copy);
                }
                self.changed();
            }
        }
    }

    /// Before its main view Codex can stop at a dialog (trust this folder, review new hooks, update) without
    /// reporting anything: the session would look idle while it waits for you. Until Codex reports by itself,
    /// such a screen counts as needing input; its first report takes over.
    fn codex_startup_dialogs(&self, targets: &[(String, bool)]) {
        let mut marked = self.codex_dialog.lock().unwrap();
        marked.retain(|id| targets.iter().any(|(t, _)| t == id));
        for (id, _) in targets {
            if self.with_session(id, |s| s.reports_status) != Some(false) {
                marked.remove(id);
                continue;
            }
            let Ok(v) = HolderClient::request(&self.paths, id, &HolderRequest::ScreenText) else { continue };
            let dialog = v.get("text").and_then(|t| t.as_str()).is_some_and(agents::codex_startup_dialog);
            if dialog && marked.insert(id.clone()) {
                self.set_activity(id, Activity::NeedsInput);
            } else if !dialog && marked.remove(id) && self.with_session(id, |s| s.activity == Activity::NeedsInput) == Some(true) {
                self.set_activity(id, Activity::Idle);
            }
        }
    }

    /// You pressed Esc in a Claude session (its transcript says so): it is no longer working or waiting for you.
    /// A marker from before the last state change (an old turn, or one read late) changes nothing.
    fn on_interrupt(&self, id: &str, ts: Option<u64>) {
        let since = self.activity_at.lock().unwrap().get(id).copied().unwrap_or(0);
        if ts.is_some_and(|t| t + 500 < since) {
            return;
        }
        let busy = self.with_session(id, |s| !s.reports_status && matches!(s.activity, Activity::Working | Activity::NeedsInput)) == Some(true);
        if busy {
            self.set_activity(id, Activity::Idle);
            // You were there to press Esc: nothing to come back to.
            if self.with_session(id, |s| std::mem::replace(&mut s.unread, false)) == Some(true) {
                self.changed();
            }
        }
    }

    /// Claude's Bash commands still running (`Session::background_shells`), for every live Claude session. A
    /// command running while Claude works is just the current tool; the count matters once the turn is done.
    pub(crate) fn track_background_shells(&self) {
        let targets: Vec<String> = {
            let st = self.state.lock().unwrap();
            st.sessions
                .iter()
                .filter(|s| s.state == SessionState::Running)
                .filter(|s| {
                    s.agent_app.as_deref() == Some("claude-code")
                        || (s.kind == SessionKind::Agent && s.profile_id.as_ref().is_some_and(|pid| st.profiles.iter().any(|p| &p.id == pid && p.kind == AgentKind::Claude)))
                })
                .map(|s| s.id.clone())
                .collect()
        };
        let counts: HashMap<String, u32> = if targets.is_empty() {
            HashMap::new()
        } else {
            let table = process_table();
            let mut pids = self.claude_pid.lock().unwrap();
            pids.retain(|id, _| targets.contains(id));
            targets
                .iter()
                .map(|id| {
                    let pid = pids.get(id).copied().filter(|p| unsafe { libc::kill(*p, 0) } == 0).or_else(|| match self.find_program_pid(id, Some("claude-code")) {
                        Some(Some(p)) => Some(p),
                        _ => None,
                    });
                    match pid {
                        Some(p) => {
                            pids.insert(id.clone(), p);
                            (id.clone(), agents::claude_shells(p, &table))
                        }
                        None => (id.clone(), 0),
                    }
                })
                .collect()
        };
        let mut changed = false;
        {
            let mut st = self.state.lock().unwrap();
            for s in st.sessions.iter_mut() {
                let n = counts.get(&s.id).copied().unwrap_or(0);
                if s.background_shells != n {
                    s.background_shells = n;
                    changed = true;
                }
            }
        }
        if changed {
            self.changed();
        }
    }

    /// For a holder that reports any output as activity (started by an older build): whether its visible text
    /// changed since the last report. The first report only takes the picture to compare with. Newer holders
    /// compare themselves: always true for them.
    fn legacy_screen_changed(&self, id: &str) -> bool {
        if !self.legacy_screens.lock().unwrap().contains_key(id) {
            return true;
        }
        let Ok(v) = HolderClient::request(&self.paths, id, &HolderRequest::ScreenText) else { return true };
        let h = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            v["text"].as_str().unwrap_or("").hash(&mut h);
            v["alt"].as_bool().hash(&mut h);
            h.finish()
        };
        let mut m = self.legacy_screens.lock().unwrap();
        let Some(last) = m.get_mut(id) else { return true };
        let changed = last.is_some_and(|l| l != h);
        *last = Some(h);
        changed
    }

    fn set_activity(&self, id: &str, new: Activity) {
        if new == Activity::Done {
            // Fresh, for the notification: the count from a second ago could still hold the turn's last command.
            self.track_background_shells();
        }
        let info = {
            let mut st = self.state.lock().unwrap();
            let Some(s) = st.sessions.iter_mut().find(|s| s.id == id) else { return };
            if s.activity == new {
                return;
            }
            let name = |a: Activity| serde_json::to_value(a).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
            self.events.push(util::now_millis(), id, "state", &format!("{} → {}", name(s.activity), name(new)), "");
            let was = s.activity;
            s.activity = new;
            s.last_activity_at = util::now_secs();
            if was == Activity::NeedsInput {
                // Answered (here, in the terminal or from the phone): the phone's notification about it goes.
                self.mobile_waiting_ended(id);
            }
            self.activity_at.lock().unwrap().insert(id.to_string(), util::now_millis());
            if matches!(new, Activity::Done | Activity::NeedsInput | Activity::Error) {
                s.unread = true;
                if let (SessionKind::Agent, Some(pid)) = (s.kind, s.profile_id.clone()) {
                    let mut poke = self.usage_poke.lock().unwrap();
                    let mut ids = poke.take().map(|(_, ids)| ids).unwrap_or_default();
                    if !ids.contains(&pid) {
                        ids.push(pid);
                    }
                    *poke = Some((Instant::now(), ids));
                }
            }
            let copy = s.clone();
            let project = st.projects.iter().find(|p| p.id == copy.project_id).map(|p| p.name.clone()).unwrap_or_default();
            let profile = copy.profile_id.as_ref().and_then(|pid| st.profiles.iter().find(|p| &p.id == pid)).map(|p| p.name.clone());
            drop(st);
            self.persist_session(&copy);
            (copy, project, profile)
        };
        let (s, project, profile) = info;
        let name = if !s.custom_title.is_empty() { s.custom_title.clone() } else if !s.agent_title.is_empty() { s.agent_title.clone() } else if !s.title.is_empty() { s.title.clone() } else { profile.clone().unwrap_or("Session".into()) };
        let agent = profile.or_else(|| s.agent_app.as_deref().map(app_label)).unwrap_or_else(|| "Terminal".into());
        let note = match new {
            Activity::Done => {
                let bg = match s.background_shells {
                    0 => String::new(),
                    1 => " · 1 shell still running".into(),
                    n => format!(" · {n} shells still running"),
                };
                Some(("done", format!("{agent} finished{bg}"), format!("{project} · {name}")))
            }
            Activity::NeedsInput => Some(("needs_input", format!("{agent} needs your input"), format!("{project} · {name}"))),
            Activity::Error => Some(("error", format!("{agent} hit an error"), format!("{project} · {name}"))),
            _ => None,
        };
        if let Some((kind, title, body)) = note {
            if self.notifications_enabled(&s.project_id, kind) {
                self.notify(Notification { session_id: s.id.clone(), project_id: s.project_id.clone(), kind: kind.into(), title, body });
            }
        }
        self.changed();
    }

    fn notifications_enabled(&self, project_id: &str, kind: &str) -> bool {
        if self.setting("notifications.enabled", Some(project_id)).and_then(|v| v.as_bool()) == Some(false) {
            return false;
        }
        self.setting(&format!("notifications.{kind}"), Some(project_id)).and_then(|v| v.as_bool()) != Some(false)
    }

    fn on_holder_event(&self, id: &str, ev: HolderEvent) {
        match ev {
            HolderEvent::Title { title } => {
                let mut t = strip_title(&title);
                let folders = {
                    let st = self.state.lock().unwrap();
                    st.sessions.iter().find(|s| s.id == id).filter(|s| s.kind == SessionKind::Agent).map(|s| {
                        let p = st.projects.iter().find(|p| p.id == s.project_id);
                        let base = |x: &str| std::path::Path::new(x).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        let profile = st.profiles.iter().find(|p| Some(&p.id) == s.profile_id.as_ref()).map(|p| p.name.clone()).unwrap_or_default();
                        ([base(&s.cwd), p.map(|p| base(&p.path)).unwrap_or_default(), p.map(|p| p.name.clone()).unwrap_or_default()], profile, s.title.clone())
                    })
                };
                if let Some((f, profile, current)) = &folders {
                    let f: Vec<&str> = f.iter().map(String::as_str).collect();
                    t = agent_title(&t, &f).unwrap_or_default();
                    // A title that only named the folder (set before this was dropped) goes back to the agent's name.
                    if t.is_empty() && !current.is_empty() && agent_title(current, &f).is_none() {
                        t = profile.clone();
                    }
                }
                let changed = self.with_session(id, |s| {
                    // Actions keep their name; the shell inside would otherwise rename them.
                    if s.kind != SessionKind::Action && s.title != t && !t.is_empty() {
                        s.title = t.clone();
                        true
                    } else {
                        false
                    }
                });
                if changed == Some(true) {
                    self.changed();
                }
            }
            // OSC 7501 from the program itself (Claude Code 2.1.296+ once we answer its probe): the most exact
            // source, so it takes over from hooks/transcript/Enter. `clear` = the program exited.
            HolderEvent::ProgramStatus { state, app, kind } => {
                self.events.push(util::now_millis(), id, "program", &state, &[app.as_str(), kind.as_str()].iter().filter(|x| !x.is_empty()).copied().collect::<Vec<_>>().join(" "));
                if std::env::var_os("OCTOMUX_TRACE_STATUS").is_some() {
                    eprintln!("[status] {} {id} {state} {app} {kind}", util::now_millis());
                }
                let a = match state.as_str() {
                    "working" => Activity::Working,
                    "blocked" => Activity::NeedsInput,
                    "done" => Activity::Done,
                    "error" => Activity::Error,
                    _ => Activity::Idle,
                };
                let gone = state == "clear";
                if gone {
                    self.program_pid.lock().unwrap().remove(id);
                }
                let changed = self.with_session(id, |s| {
                    let before = (s.reports_status, s.agent_app.clone());
                    s.reports_status = !gone;
                    // Only agents make a terminal tab an agent; a build tool reporting progress just sets its state.
                    // A `clear` while the tab is being stopped or restarted (the agent dies with the shell) keeps
                    // it an agent, to resume on restore; one while it runs means the agent exited (`/exit`).
                    if s.kind != SessionKind::Agent {
                        if !gone {
                            s.agent_app = is_agent_app(&app).then(|| app.clone());
                        } else if s.state == SessionState::Running {
                            // Its transcript and conversation title go with it (the tab is a shell again).
                            s.agent_app = None;
                            s.resume_agent = None;
                            s.transcript_path = None;
                            s.agent_title.clear();
                        }
                    }
                    before != (s.reports_status, s.agent_app.clone())
                });
                if changed == Some(true) {
                    if let Some(copy) = self.with_session(id, |s| s.clone()) {
                        self.persist_session(&copy);
                    }
                    self.changed();
                }
                self.set_activity(id, a);
                // agy records a conversation once its first turn ends: remember it for resume (Copy Session ID,
                // History, restore) without waiting for the session to exit.
                if app == "antigravity" && matches!(state.as_str(), "done" | "idle") {
                    let want = self.with_session(id, |s| (s.kind == SessionKind::Agent && s.agent_session_id.is_none()).then(|| (s.cwd.clone(), s.created_at))).flatten();
                    if let Some(cid) = want.and_then(|(cwd, since)| agents::discover_antigravity_session(&cwd, since)) {
                        self.with_session(id, |s| s.agent_session_id = Some(cid));
                        self.changed();
                    }
                }
            }
            HolderEvent::Notify { title, body } => {
                let (pid, name) = {
                    let st = self.state.lock().unwrap();
                    let s = st.sessions.iter().find(|s| s.id == id);
                    (s.map(|s| s.project_id.clone()).unwrap_or_default(), s.map(|s| s.title.clone()).unwrap_or_default())
                };
                if self.notifications_enabled(&pid, "program") {
                    let title = if title.is_empty() { name } else { title };
                    self.notify(Notification { session_id: id.into(), project_id: pid, kind: "program".into(), title, body });
                }
            }
            HolderEvent::Command { phase, exit_code } => match phase.as_str() {
                "start" => {
                    self.cmd_started.lock().unwrap().insert(id.to_string(), Instant::now());
                }
                "end" => {
                    let started = self.cmd_started.lock().unwrap().remove(id);
                    let Some(t0) = started else { return };
                    let secs = t0.elapsed().as_secs();
                    let (pid, kind, title) = {
                        let st = self.state.lock().unwrap();
                        let Some(s) = st.sessions.iter().find(|s| s.id == id) else { return };
                        (s.project_id.clone(), s.kind, s.title.clone())
                    };
                    let threshold = self.setting("notifications.command_threshold_secs", Some(&pid)).and_then(|v| v.as_u64()).unwrap_or(10);
                    if kind != SessionKind::Agent && secs >= threshold && self.notifications_enabled(&pid, "command_done") {
                        let ok = exit_code.unwrap_or(0) == 0;
                        self.notify(Notification {
                                session_id: id.into(),
                                project_id: pid,
                                kind: "command_done".into(),
                                title: if ok { "Command finished".into() } else { format!("Command failed (exit {})", exit_code.unwrap_or(-1)) },
                                body: format!("{title} · {secs}s"),
                            });
                    }
                }
                _ => {}
            },
            HolderEvent::Cwd { path } => {
                let changed = self.with_session(id, |s| {
                    if s.kind == SessionKind::Terminal && s.cwd != path {
                        s.cwd = path.clone();
                        true
                    } else {
                        false
                    }
                });
                if changed == Some(true) {
                    self.changed();
                }
            }
            HolderEvent::Activity => {
                if !self.legacy_screen_changed(id) {
                    return;
                }
                let now = util::now_secs();
                let mut st = self.state.lock().unwrap();
                if let Some(s) = st.sessions.iter_mut().find(|s| s.id == id) {
                    s.last_activity_at = now;
                }
            }
            HolderEvent::Bell => {}
            // Enter while an agent waits on a permission or question dialog: you answered it, so it works on.
            // (Answering "No" makes Claude write an interrupt marker; the transcript scan then sets it idle.)
            HolderEvent::Submit => {
                if self.with_session(id, |s| s.is_agent() && !s.reports_status && s.activity == Activity::NeedsInput) == Some(true) {
                    self.set_activity(id, Activity::Working);
                }
            }
            // Only viewers get these; the daemon's monitor never does.
            HolderEvent::Resized { .. } => {}
        }
    }

    fn on_hook(self: &Arc<Self>, id: &str, event: &str, payload: &Value) {
        self.events.push(util::now_millis(), id, "hook", event, &events::hook_detail(event, payload));
        if std::env::var_os("OCTOMUX_TRACE_STATUS").is_some() {
            eprintln!("[hook] {} {id} {event} {}", util::now_millis(), payload.get("session_id").and_then(|v| v.as_str()).unwrap_or(""));
        }
        // (Nested claudes an agent runs are filtered out by the hook command itself, see procs::claude_ancestors.)
        let cid = payload.get("session_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let launched = self.with_session(id, |s| s.kind == SessionKind::Agent).unwrap_or(false);
        if let Some(tp) = payload.get("transcript_path").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            let tp = tp.to_string();
            if self.with_session(id, |s| {
                let changed = s.transcript_path.as_deref() != Some(&tp);
                // Another conversation in the same tab (/clear, /resume): its first message is not ours.
                if changed && s.transcript_path.is_some() {
                    s.first_prompt = None;
                }
                s.transcript_path = Some(tp.clone());
                changed
            }) == Some(true)
            {
                self.changed();
            }
        }
        if event == "UserPromptSubmit" {
            if let Some(p) = payload.get("prompt").and_then(|v| v.as_str()).map(first_prompt_line).filter(|p| !p.is_empty()) {
                if self.with_session(id, |s| s.first_prompt.is_none().then(|| s.first_prompt = Some(p.clone())).is_some()) == Some(true) {
                    self.changed();
                }
            }
        }
        // A claude typed in a terminal tab (hooks installed globally): the tab shows as an agent until it exits.
        if !launched && matches!(event, "SessionStart" | "SessionEnd") {
            let start = event == "SessionStart";
            // A SessionEnd from a claude that died with its tab (killed holder, crash; often replayed from the
            // spool once we're back) is not the user leaving claude: keep it to resume on restore.
            if !start && !holder_alive(&self.paths, id) {
                return;
            }
            let changed = self.with_session(id, |s| {
                let before = s.agent_app.clone();
                if start {
                    s.agent_app.get_or_insert_with(|| "claude-code".into());
                    if !cid.is_empty() {
                        // <config>/projects/<cwd>/<id>.jsonl → <config>, kept only when not ~/.claude.
                        let cfg = s.transcript_path.as_deref().and_then(|t| std::path::Path::new(t).ancestors().nth(3)).map(|p| p.to_path_buf());
                        let cfg = cfg.filter(|c| *c != util::home_dir().join(".claude")).map(|c| c.to_string_lossy().into_owned());
                        // Same claude (a /clear or /resume): keep the flags it was started with.
                        let args = s.resume_agent.as_ref().filter(|r| r.app == "claude-code").map(|r| r.args.clone()).unwrap_or_default();
                        s.resume_agent = Some(ResumeAgent { app: "claude-code".into(), session_id: cid.clone(), config_dir: cfg, from_hook: true, args });
                    }
                } else if s.state == SessionState::Running {
                    s.agent_app = None;
                    s.resume_agent = None;
                    s.transcript_path = None;
                    s.agent_title.clear();
                }
                before != s.agent_app
            });
            if changed == Some(true) {
                if let Some(copy) = self.with_session(id, |s| s.clone()) {
                    self.persist_session(&copy);
                }
                self.changed();
            }
        }
        if event == "SessionStart" && launched && !cid.is_empty() {
            let changed = self.with_session(id, |s| {
                if s.agent_session_id.as_deref() != Some(&cid) {
                    s.agent_session_id = Some(cid.clone());
                    true
                } else {
                    false
                }
            });
            if changed == Some(true) {
                self.changed();
            }
        }
        // The program reports its own state (OSC 7501): hooks then only carry identity, with one exception.
        // Claude reports `done` only after every Stop hook has finished (a slow one, like a `say`, delays it
        // by seconds), while our Stop hook runs alongside them: let it mark the turn done early. A Stop hook
        // that makes Claude go on (decision: block) leaves Claude's own state at working, so no new report
        // comes; a tool hook after such an early done puts it back to working.
        if let Some(cur) = self.with_session(id, |s| s.reports_status.then_some(s.activity)).flatten() {
            match (event, cur) {
                ("Stop", Activity::Working) => self.set_activity(id, Activity::Done),
                ("PreToolUse" | "PostToolUse", Activity::Done) => self.set_activity(id, Activity::Working),
                _ => {}
            }
            return;
        }
        match event {
            "SessionStart" => self.set_activity(id, Activity::Idle),
            // PostToolUse: a tool you approved has run, so the agent is working again (no hook marks the approval).
            "UserPromptSubmit" | "PreToolUse" | "PostToolUse" => self.set_activity(id, Activity::Working),
            "PermissionRequest" => self.set_activity(id, Activity::NeedsInput),
            "Notification" => {
                let ty = payload.get("notification_type").and_then(|v| v.as_str()).unwrap_or("");
                let msg = payload.get("message").and_then(|v| v.as_str()).unwrap_or("");
                if matches!(ty, "permission_prompt" | "elicitation_dialog") || (ty.is_empty() && msg.to_lowercase().contains("permission")) {
                    self.set_activity(id, Activity::NeedsInput);
                }
            }
            "Stop" => self.set_activity(id, Activity::Done),
            "SessionEnd" => self.set_activity(id, Activity::Idle),
            _ => {}
        }
    }

    fn serve(self: Arc<Self>, stream: UnixStream) -> Result<()> {
        let reader = BufReader::new(stream.try_clone()?);
        let (tx, rx) = channel::<String>();
        let mut w = stream.try_clone()?;
        std::thread::spawn(move || {
            for line in rx {
                if w.write_all(line.as_bytes()).is_err() || w.write_all(b"\n").is_err() {
                    break;
                }
            }
        });
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let req: Request = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(serde_json::to_string(&json!({ "id": 0, "error": format!("bad request: {e}") }))?);
                    continue;
                }
            };
            if req.method == "subscribe" {
                self.subs.lock().unwrap().push(tx.clone());
                let s = serde_json::to_value(&*self.state.lock().unwrap())?;
                let _ = tx.send(serde_json::to_string(&json!({ "id": req.id, "result": s }))?);
                continue;
            }
            let resp = match self.dispatch(&req.method, &req.params) {
                Ok(v) => json!({ "id": req.id, "result": v }),
                Err(e) => json!({ "id": req.id, "error": format!("{e:#}") }),
            };
            let _ = tx.send(serde_json::to_string(&resp)?);
            if req.method == "daemon.shutdown" || req.method == "daemon.stop_all" {
                self.power.release(&self.paths.run_dir().join("lid-awake"));
                std::thread::sleep(Duration::from_millis(100));
                let _ = std::fs::remove_file(self.paths.daemon_socket());
                std::process::exit(0);
            }
        }
        Ok(())
    }

    fn dispatch(self: &Arc<Self>, method: &str, p: &Value) -> Result<Value> {
        let s = |k: &str| p.get(k).and_then(|v| v.as_str()).map(|v| v.to_string());
        let req = |k: &str| s(k).ok_or_else(|| anyhow!("missing param {k}"));
        match method {
            "hello" => Ok(json!({ "version": octomux_proto::PROTOCOL_VERSION, "pid": std::process::id(), "home": self.paths.home,
                "daemon_version": env!("CARGO_PKG_VERSION"), "stale": binary_replaced() })),
            "state.get" => Ok(serde_json::to_value(&*self.state.lock().unwrap())?),
            m if m.starts_with("mobile.") => self.mobile_control(m, p),
            "daemon.shutdown" => Ok(json!({ "ok": true })),
            // Stop Octomux entirely (Settings): every session's program, then the daemon (it exits after the
            // reply; launchd leaves a clean exit alone). The sessions stay listed as interrupted and their exit
            // files go, so the next start restores them all (agents and a terminal's claude resume).
            "daemon.stop_all" => {
                use std::sync::atomic::Ordering;
                self.stopping_all.store(true, Ordering::SeqCst);
                let ids: Vec<String> = {
                    let st = self.state.lock().unwrap();
                    st.sessions.iter().filter(|s| matches!(s.state, SessionState::Running | SessionState::Interrupted)).map(|s| s.id.clone()).collect()
                };
                let live: Vec<String> = ids.iter().filter(|id| holder_alive(&self.paths, id)).cloned().collect();
                for id in &ids {
                    self.with_session(id, |s| {
                        s.state = SessionState::Interrupted;
                        s.activity = Activity::Idle;
                    });
                }
                for id in &live {
                    let _ = HolderClient::request(&self.paths, id, &HolderRequest::Kill);
                }
                let deadline = Instant::now() + Duration::from_secs(8);
                while live.iter().any(|id| holder_alive(&self.paths, id)) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(50));
                }
                // Let the monitors see the holders go (they would mark sessions exited otherwise).
                std::thread::sleep(Duration::from_millis(300));
                for id in &ids {
                    let _ = std::fs::remove_file(self.paths.holder_exit(id));
                    self.with_session(id, |s| s.state = SessionState::Interrupted);
                }
                let left = live.iter().filter(|id| holder_alive(&self.paths, id)).count();
                Ok(json!({ "stopped": live.len() - left, "still_running": left }))
            }

            "workspace.create" => {
                let mut st = self.state.lock().unwrap();
                let w = Workspace {
                    id: util::short_id(),
                    name: s("name").unwrap_or("Workspace".into()),
                    color: s("color").unwrap_or_else(|| PROJECT_COLORS[st.workspaces.len() % PROJECT_COLORS.len()].into()),
                    sort: st.workspaces.iter().map(|w| w.sort).max().unwrap_or(-1) + 1,
                    icon: s("icon").filter(|s| !s.is_empty()),
                };
                st.workspaces.push(w.clone());
                self.store.lock().unwrap().put("workspace", &w.id, &w)?;
                drop(st);
                self.changed();
                Ok(serde_json::to_value(w)?)
            }
            "workspace.update" => {
                let id = req("id")?;
                let mut st = self.state.lock().unwrap();
                let w = st.workspaces.iter_mut().find(|w| w.id == id).ok_or_else(|| anyhow!("no workspace"))?;
                if let Some(v) = s("name") {
                    w.name = v;
                }
                if let Some(v) = s("color") {
                    w.color = v;
                }
                if let Some(v) = p.get("sort").and_then(|v| v.as_i64()) {
                    w.sort = v;
                }
                if let Some(v) = p.get("icon") {
                    w.icon = v.as_str().filter(|s| !s.is_empty()).map(String::from);
                }
                let w = w.clone();
                st.workspaces.sort_by_key(|w| w.sort);
                self.store.lock().unwrap().put("workspace", &w.id, &w)?;
                drop(st);
                self.changed();
                Ok(serde_json::to_value(w)?)
            }
            "workspace.delete" => {
                let id = req("id")?;
                let projects: Vec<String> = {
                    let st = self.state.lock().unwrap();
                    if st.workspaces.len() <= 1 {
                        bail!("cannot delete the last workspace");
                    }
                    st.projects.iter().filter(|p| p.workspace_id == id).map(|p| p.id.clone()).collect()
                };
                for pid in projects {
                    self.delete_project(&pid)?;
                }
                self.state.lock().unwrap().workspaces.retain(|w| w.id != id);
                self.store.lock().unwrap().delete("workspace", &id)?;
                self.changed();
                Ok(json!({ "ok": true }))
            }

            "project.create" => {
                let ws = req("workspace_id")?;
                let path = util::expand_tilde(&req("path")?);
                let pb = std::path::PathBuf::from(&path);
                if !pb.is_dir() {
                    bail!("not a directory: {path}");
                }
                let path = pb.canonicalize().unwrap_or(pb).to_string_lossy().into_owned();
                let mut st = self.state.lock().unwrap();
                if !st.workspaces.iter().any(|w| w.id == ws) {
                    bail!("no workspace {ws}");
                }
                let name = s("name").unwrap_or_else(|| std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(path.clone()));
                let pr = Project {
                    id: util::short_id(),
                    workspace_id: ws,
                    name,
                    path,
                    color: s("color").unwrap_or_else(|| PROJECT_COLORS[st.projects.len() % PROJECT_COLORS.len()].into()),
                    icon: p.get("icon").cloned().unwrap_or(json!({ "kind": "folder" })),
                    sort: st.projects.iter().map(|p| p.sort).max().unwrap_or(-1) + 1,
                    archived: false,
                };
                st.projects.push(pr.clone());
                self.store.lock().unwrap().put("project", &pr.id, &pr)?;
                drop(st);
                self.changed();
                Ok(serde_json::to_value(pr)?)
            }
            "project.update" => {
                let id = req("id")?;
                let mut st = self.state.lock().unwrap();
                let pr = st.projects.iter_mut().find(|x| x.id == id).ok_or_else(|| anyhow!("no project"))?;
                if let Some(v) = s("name") {
                    pr.name = v;
                }
                if let Some(v) = s("color") {
                    pr.color = v;
                }
                if let Some(v) = p.get("icon") {
                    pr.icon = v.clone();
                }
                if let Some(v) = s("workspace_id") {
                    pr.workspace_id = v;
                }
                if let Some(v) = p.get("sort").and_then(|v| v.as_i64()) {
                    pr.sort = v;
                }
                if let Some(v) = p.get("archived").and_then(|v| v.as_bool()) {
                    pr.archived = v;
                }
                let pr = pr.clone();
                st.projects.sort_by_key(|p| p.sort);
                self.store.lock().unwrap().put("project", &pr.id, &pr)?;
                drop(st);
                self.changed();
                Ok(serde_json::to_value(pr)?)
            }
            "project.delete" => {
                self.delete_project(&req("id")?)?;
                self.changed();
                Ok(json!({ "ok": true }))
            }

            "profile.create" | "profile.update" => {
                let mut prof: Profile = if method == "profile.create" {
                    let mut v = p.clone();
                    let obj = v.as_object_mut().ok_or_else(|| anyhow!("params must be an object"))?;
                    obj.insert("id".into(), json!(util::short_id()));
                    obj.entry("icon").or_insert(json!("terminal"));
                    obj.entry("kind").or_insert(json!("generic"));
                    obj.entry("enabled").or_insert(json!(true));
                    obj.entry("pinned").or_insert(json!(false));
                    obj.entry("via_login_shell").or_insert(json!(true));
                    let sort = self.state.lock().unwrap().profiles.iter().map(|p| p.sort).max().unwrap_or(-1) + 1;
                    obj.entry("sort").or_insert(json!(sort));
                    serde_json::from_value(v)?
                } else {
                    let id = req("id")?;
                    let st = self.state.lock().unwrap();
                    let cur = st.profiles.iter().find(|x| x.id == id).ok_or_else(|| anyhow!("no profile"))?;
                    let mut merged = serde_json::to_value(cur)?;
                    for (k, v) in p.as_object().into_iter().flatten() {
                        merged[k] = v.clone();
                    }
                    serde_json::from_value(merged)?
                };
                prof.name = prof.name.trim().to_string();
                if prof.name.is_empty() {
                    prof.name = prof.command.clone();
                }
                prof.badge = prof.badge.trim().chars().take(2).collect();
                let mut st = self.state.lock().unwrap();
                st.profiles.retain(|x| x.id != prof.id);
                st.profiles.push(prof.clone());
                st.profiles.sort_by_key(|p| p.sort);
                self.store.lock().unwrap().put("profile", &prof.id, &prof)?;
                drop(st);
                self.changed();
                Ok(serde_json::to_value(prof)?)
            }
            // The optional Claude integration per Claude profile (Settings → Agents): status, install, uninstall.
            "integration.status" => {
                let aliases = self.aliases.lock().unwrap().clone();
                let script = integration::script_path(&self.paths);
                let st = self.state.lock().unwrap();
                let mut list: Vec<Value> = st
                    .profiles
                    .iter()
                    .filter(|p| p.kind == AgentKind::Claude)
                    .map(|p| {
                        let dir = agents::claude_config_dir_resolved(p, &aliases);
                        json!({ "profile_id": p.id, "config_dir": dir, "status": integration::status(&dir, &script) })
                    })
                    .collect();
                // Codex needs no hooks: from 0.164 on it reports its state itself, in launched sessions and in
                // terminal tabs alike. Older ones only show working and done (from their rollout).
                let codex: Vec<Profile> = st.profiles.iter().filter(|p| p.kind == AgentKind::Codex).cloned().collect();
                drop(st);
                for p in codex {
                    let version = agents::codex_version(&p, &aliases);
                    let status = match &version {
                        Some(v) if agents::codex_reports_status(v) => "reports",
                        Some(_) => "old",
                        None => "unknown",
                    };
                    list.push(json!({ "profile_id": p.id, "kind": "codex", "version": version, "status": status }));
                }
                Ok(json!({ "profiles": list, "version": integration::VERSION }))
            }
            "integration.install" | "integration.uninstall" => {
                let pid = req("profile_id")?;
                let aliases = self.aliases.lock().unwrap().clone();
                let profile = self.state.lock().unwrap().profiles.iter().find(|p| p.id == pid).cloned().ok_or_else(|| anyhow!("no profile {pid}"))?;
                if profile.kind != AgentKind::Claude {
                    bail!("only Claude profiles have an integration");
                }
                let dir = agents::claude_config_dir_resolved(&profile, &aliases);
                let script = integration::script_path(&self.paths);
                let backup = if method == "integration.install" { integration::install(&dir, &script)? } else { integration::uninstall(&dir, &script)? };
                Ok(json!({ "config_dir": dir, "status": integration::status(&dir, &script), "backup": backup }))
            }
            "profile.delete" => {
                let id = req("id")?;
                self.state.lock().unwrap().profiles.retain(|x| x.id != id);
                self.store.lock().unwrap().delete("profile", &id)?;
                self.changed();
                Ok(json!({ "ok": true }))
            }
            "profile.detect" => {
                let path = self.login_path.lock().unwrap().clone().or_else(agents::login_shell_path).unwrap_or_default();
                let mut found: Vec<Value> = agents::KNOWN_AGENTS
                    .iter()
                    .map(|(cmd, icon, kind)| {
                        let at = agents::which(cmd, &path);
                        json!({ "command": cmd, "icon": icon, "kind": kind, "installed": at.is_some(), "path": at })
                    })
                    .collect();
                // Shell aliases that start an agent, e.g. a second Claude account.
                let aliases = agents::login_aliases();
                *self.aliases.lock().unwrap() = aliases.clone();
                for (name, value) in aliases {
                    if let Some((kind, icon)) = agents::alias_agent(&value) {
                        found.push(json!({ "command": name, "icon": icon, "kind": kind, "installed": true, "path": format!("alias: {value}"), "alias": true }));
                    }
                }
                Ok(json!(found))
            }
            "profile.check" => {
                let cmd = req("command")?;
                let path = self.login_path.lock().unwrap().clone().unwrap_or_default();
                Ok(json!({ "path": agents::which(&cmd, &path) }))
            }

            "settings.set" => {
                let scope = s("scope").unwrap_or("global".into());
                let key = req("key")?;
                let value = p.get("value").cloned().unwrap_or(Value::Null);
                self.put_setting(scope, key, value)?;
                Ok(json!({ "ok": true }))
            }

            "session.create" => self.create_session(p),

            "session.ensure" => {
                let id = req("id")?;
                let state = self.state.lock().unwrap().sessions.iter().find(|s| s.id == id).map(|s| s.state);
                match state {
                    None => bail!("no such session"),
                    Some(SessionState::Stopped) => bail!("session is stopped"),
                    _ => {
                        if !holder_alive(&self.paths, &id) {
                            let restoring = state != Some(SessionState::Exited);
                            self.spawn_session(&id, restoring)?;
                        }
                        Ok(json!({ "ok": true }))
                    }
                }
            }
            "session.stop" => {
                let id = req("id")?;
                self.with_session(&id, |s| {
                    s.state = SessionState::Stopped;
                    s.activity = Activity::Idle;
                })
                .ok_or_else(|| anyhow!("no such session"))?;
                let _ = HolderClient::request(&self.paths, &id, &HolderRequest::Kill);
                self.changed();
                Ok(json!({ "ok": true }))
            }
            "session.restart" => {
                let id = req("id")?;
                // "Resume with Flags…": the agent's extra flags from now on (kept for later resumes and restores).
                if let Some(args) = p.get("extra_args").and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok()) {
                    let copy = self.with_session(&id, |s| {
                        s.extra_args = args;
                        s.clone()
                    });
                    if let Some(copy) = copy {
                        self.persist_session(&copy);
                    }
                }
                // Marked before the kill: what the dying program reports (an agent's `clear`) is not an exit.
                self.with_session(&id, |s| s.state = SessionState::Interrupted).ok_or_else(|| anyhow!("no such session"))?;
                if holder_alive(&self.paths, &id) {
                    let _ = HolderClient::request(&self.paths, &id, &HolderRequest::Kill);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while holder_alive(&self.paths, &id) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                self.with_session(&id, |s| s.state = SessionState::Interrupted).ok_or_else(|| anyhow!("no such session"))?;
                self.spawn_session(&id, true)?;
                Ok(json!({ "ok": true }))
            }
            "session.detach" => {
                // Out of its tab, still a session (closing an agent's pane: it stays in the sidebar).
                let id = req("id")?;
                self.detach_from_tabs(&id);
                self.changed();
                Ok(json!({ "ok": true }))
            }
            "session.remove" => {
                let id = req("id")?;
                self.remove_session(&id)?;
                self.changed();
                Ok(json!({ "ok": true }))
            }
            "session.rename" => {
                let id = req("id")?;
                let t = s("title").unwrap_or_default();
                self.with_session(&id, |s| s.custom_title = t).ok_or_else(|| anyhow!("no such session"))?;
                self.changed();
                Ok(json!({ "ok": true }))
            }
            "session.mark_read" => {
                let id = req("id")?;
                let changed = self.with_session(&id, |s| {
                    let was = s.unread;
                    s.unread = false;
                    if s.activity == Activity::Done {
                        s.activity = Activity::Idle;
                    }
                    was
                });
                if changed == Some(true) {
                    self.changed();
                }
                if self.store.lock().unwrap().mark_notifications_read(None, Some(&id)).unwrap_or(0) > 0 {
                    self.notifications_changed();
                }
                Ok(json!({ "ok": true }))
            }
            "notifications.list" => {
                let limit = p.get("limit").and_then(|v| v.as_i64()).unwrap_or(200);
                Ok(json!({ "notifications": self.store.lock().unwrap().notifications(limit)? }))
            }
            "notifications.read" => {
                // ids: [..] | session_id | nothing = all
                let ids: Option<Vec<i64>> = p.get("ids").and_then(|v| serde_json::from_value(v.clone()).ok());
                let sid = s("session_id");
                let n = self.store.lock().unwrap().mark_notifications_read(ids.as_deref(), sid.as_deref())?;
                if n > 0 {
                    self.notifications_changed();
                }
                Ok(json!({ "ok": true, "changed": n }))
            }
            "notifications.clear" => {
                self.store.lock().unwrap().clear_notifications()?;
                self.notifications_changed();
                Ok(json!({ "ok": true }))
            }
            "history.list" => {
                let limit = p.get("limit").and_then(|v| v.as_i64()).unwrap_or(300);
                let pid = s("project_id");
                let items = self.store.lock().unwrap().history(pid.as_deref(), limit)?;
                Ok(json!({ "sessions": items }))
            }
            "history.delete" => {
                let id = req("id")?;
                self.store.lock().unwrap().delete_history(&id)?;
                Ok(json!({ "ok": true }))
            }
            "session.move" => {
                // Move between tab and dock placement.
                let id = req("id")?;
                let placement: Placement = serde_json::from_value(p.get("placement").cloned().unwrap_or(json!("tab")))?;
                let project_id = self.with_session(&id, |s| {
                    s.placement = placement;
                    s.project_id.clone()
                });
                let Some(project_id) = project_id else { bail!("no such session") };
                self.detach_from_tabs(&id);
                if placement == Placement::Tab {
                    self.new_tab(&project_id, &id);
                }
                self.changed();
                Ok(json!({ "ok": true }))
            }
            "session.set_project" => {
                // Shows the session under another project. Its process and folder stay as they are: agents
                // resume in the folder they started in (Claude and Codex keep conversations per folder).
                let id = req("id")?;
                let project_id = req("project_id")?;
                {
                    let st = self.state.lock().unwrap();
                    if !st.projects.iter().any(|x| x.id == project_id) {
                        bail!("no project {project_id}");
                    }
                    let s = st.sessions.iter().find(|s| s.id == id).ok_or_else(|| anyhow!("no such session"))?;
                    if s.worktree.is_some() {
                        bail!("a worktree session stays with the project whose repository holds the worktree");
                    }
                    if s.project_id == project_id {
                        return Ok(json!({ "ok": true }));
                    }
                }
                let placement = self.with_session(&id, |s| {
                    s.project_id = project_id.clone();
                    s.placement
                });
                let Some(placement) = placement else { bail!("no such session") };
                self.detach_from_tabs(&id);
                let tab_id = (placement == Placement::Tab).then(|| self.new_tab(&project_id, &id).id);
                self.changed();
                Ok(json!({ "ok": true, "tab_id": tab_id }))
            }
            "session.input" => {
                let id = req("id")?;
                let data = req("data")?;
                let mut c = HolderClient::connect(&self.paths, &id, Role::Control, 0, 0)?;
                c.send(&Frame::new(Kind::Input, data.into_bytes()))?;
                Ok(json!({ "ok": true }))
            }
            "task.list" => {
                let st = self.state.lock().unwrap();
                Ok(json!({ "tasks": tasks::list(&st, p)? }))
            }
            "task.get" => {
                let id = req("id")?;
                let st = self.state.lock().unwrap();
                let t = st.tasks.iter().find(|t| t.id == id).ok_or_else(|| anyhow!("no task {id}"))?;
                Ok(serde_json::to_value(t)?)
            }
            "task.create" => {
                let mut st = self.state.lock().unwrap();
                let t = tasks::create(&st, p, util::now_secs())?;
                st.tasks.push(t.clone());
                self.store.lock().unwrap().put("task", &t.id, &t)?;
                drop(st);
                self.changed();
                Ok(serde_json::to_value(t)?)
            }
            "task.update" => {
                let id = req("id")?;
                let mut st = self.state.lock().unwrap();
                let changed = tasks::update(&mut st, &id, p, util::now_secs())?;
                self.put_tasks(&changed)?;
                drop(st);
                self.changed();
                Ok(serde_json::to_value(&changed[0])?)
            }
            "task.delete" => {
                let id = req("id")?;
                let gone = tasks::delete(&mut self.state.lock().unwrap(), &id)?;
                let store = self.store.lock().unwrap();
                for t in &gone {
                    store.delete("task", t)?;
                }
                drop(store);
                self.changed();
                Ok(json!({ "ok": true, "deleted": gone }))
            }
            "task.add_session" | "task.remove_session" => {
                let id = req("id")?;
                let sid = req("session_id")?;
                let mut st = self.state.lock().unwrap();
                let t = tasks::set_session(&mut st, &id, &sid, method == "task.add_session", util::now_secs())?;
                self.store.lock().unwrap().put("task", &t.id, &t)?;
                drop(st);
                self.changed();
                Ok(serde_json::to_value(t)?)
            }
            // A task/session tool call from `octomux mcp`, made by the agent running in `session`.
            "mcp.call" => {
                let caller = req("session")?;
                let tool = req("tool")?;
                let args = p.get("args").cloned().unwrap_or_else(|| json!({}));
                let out = tasks::agent_call(&mut self.state.lock().unwrap(), &caller, &tool, &args, util::now_secs())?;
                if !out.changed.is_empty() {
                    self.put_tasks(&out.changed)?;
                    self.changed();
                }
                if let Some((id, text)) = &out.send {
                    self.type_text(id, text)?;
                }
                if let Some((event, data)) = out.event {
                    self.emit(&event, data);
                }
                Ok(out.reply)
            }
            // Types a message and presses Enter, as the phone sends one (`octomux ctl session.send`).
            "session.send" => {
                let id = req("id")?;
                let text = req("text")?;
                self.type_text(&id, &text)?;
                Ok(json!({ "ok": true }))
            }
            "session.commands" => {
                let id = req("id")?;
                Ok(json!({ "commands": self.session_commands(&id)? }))
            }
            "session.screen_text" => {
                let id = req("id")?;
                Ok(HolderClient::request(&self.paths, &id, &HolderRequest::ScreenText)?)
            }
            "session.info" => {
                let id = req("id")?;
                Ok(HolderClient::request(&self.paths, &id, &HolderRequest::Info)?)
            }
            "events.list" => {
                let session = p.get("session_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
                Ok(json!({ "events": self.events.list(session) }))
            }
            "sessions.resources" => {
                let table = resources::process_table();
                let roots = self.session_roots();
                let usage = resources::usage(&table, &roots, &mut self.resource_prev.lock().unwrap());
                Ok(json!({ "sessions": usage }))
            }

            "tab.update" => {
                let id = req("id")?;
                let mut st = self.state.lock().unwrap();
                let t = st.tabs.iter_mut().find(|t| t.id == id).ok_or_else(|| anyhow!("no tab"))?;
                if let Some(l) = p.get("layout") {
                    t.layout = serde_json::from_value(l.clone())?;
                }
                if let Some(a) = p.get("active_session_id") {
                    t.active_session_id = a.as_str().map(String::from);
                }
                if let Some(v) = p.get("sort").and_then(|v| v.as_i64()) {
                    t.sort = v;
                }
                let t = t.clone();
                st.tabs.sort_by_key(|t| t.sort);
                self.store.lock().unwrap().put("tab", &t.id, &t)?;
                drop(st);
                self.changed();
                Ok(serde_json::to_value(t)?)
            }
            "pane.move" => {
                // Moves a tab session next to another pane (edge left/right/top/bottom), or into a tab of its own
                // (`new_tab`). The session keeps running; tabs left empty disappear.
                let sid = req("session_id")?;
                let project_id = {
                    let st = self.state.lock().unwrap();
                    let s = st.sessions.iter().find(|s| s.id == sid).ok_or_else(|| anyhow!("no session"))?;
                    if s.placement != Placement::Tab {
                        bail!("only tab sessions can be moved between panes");
                    }
                    s.project_id.clone()
                };
                if p.get("new_tab").and_then(|v| v.as_bool()).unwrap_or(false) {
                    self.detach_from_tabs(&sid);
                    let t = self.new_tab(&project_id, &sid);
                    self.changed();
                    return Ok(serde_json::to_value(t)?);
                }
                let target = req("target_session_id")?;
                if target == sid {
                    return Ok(json!({ "ok": true }));
                }
                let edge = p.get("edge").and_then(|v| v.as_str()).unwrap_or("right");
                let (dir, before) = match edge {
                    "left" => (SplitDir::Right, true),
                    "top" => (SplitDir::Down, true),
                    "bottom" => (SplitDir::Down, false),
                    _ => (SplitDir::Right, false),
                };
                {
                    let st = self.state.lock().unwrap();
                    let tt = st.tabs.iter().find(|t| t.layout.sessions().contains(&target)).ok_or_else(|| anyhow!("target is not in a tab"))?;
                    if tt.project_id != project_id {
                        bail!("panes can only move within a project");
                    }
                }
                self.detach_from_tabs(&sid);
                let mut st = self.state.lock().unwrap();
                let t = st.tabs.iter_mut().find(|t| t.layout.sessions().contains(&target)).ok_or_else(|| anyhow!("target is not in a tab"))?;
                let (layout, done) = t.layout.clone().insert(&target, &sid, dir, before);
                if !done {
                    bail!("target pane not found");
                }
                t.layout = layout;
                t.active_session_id = Some(sid.clone());
                let t = t.clone();
                drop(st);
                self.store.lock().unwrap().put("tab", &t.id, &t)?;
                self.changed();
                Ok(serde_json::to_value(t)?)
            }
            "tab.close" => {
                let id = req("id")?;
                // A tab is a view: its sessions outlive it (they stay in the sidebar, running or stopped, until
                // removed there). Settings → Sessions can make terminals end with their tab instead.
                if self.setting("sessions.close_tab_ends_terminals", None).and_then(|v| v.as_bool()).unwrap_or(false) {
                    let terminals: Vec<String> = {
                        let st = self.state.lock().unwrap();
                        let in_tab = st.tabs.iter().find(|t| t.id == id).map(|t| t.layout.sessions()).unwrap_or_default();
                        st.sessions.iter().filter(|s| s.kind == SessionKind::Terminal && in_tab.contains(&s.id)).map(|s| s.id.clone()).collect()
                    };
                    for sid in terminals {
                        self.remove_session(&sid)?;
                    }
                }
                self.state.lock().unwrap().tabs.retain(|t| t.id != id);
                self.store.lock().unwrap().delete("tab", &id)?;
                self.changed();
                Ok(json!({ "ok": true }))
            }
            "git.run" => {
                // Git for clients on other machines (remote hosts): `git -C <cwd> <args…>`, allowlisted.
                const ALLOWED: &[&str] = &["status", "diff", "log", "show", "ls-files", "rev-parse", "worktree", "add", "commit", "push", "branch", "restore", "checkout", "switch", "for-each-ref", "merge-base", "remote", "clean"];
                let cwd = util::expand_tilde(&req("cwd")?);
                let args: Vec<String> = p.get("args").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
                let sub = args.first().cloned().unwrap_or_default();
                if !ALLOWED.contains(&sub.as_str()) {
                    bail!("git {sub} is not allowed");
                }
                let out = std::process::Command::new("git").arg("-C").arg(&cwd).args(&args).stdin(std::process::Stdio::null()).output()?;
                let mut stdout = String::from_utf8_lossy(&out.stdout).into_owned();
                if stdout.len() > 2_000_000 {
                    stdout.truncate(2_000_000);
                }
                Ok(json!({ "ok": out.status.success(), "code": out.status.code(), "stdout": stdout, "stderr": String::from_utf8_lossy(&out.stderr) }))
            }
            "fs.read" => {
                // File preview for remote clients: first `max` bytes (default 512 KiB).
                let path = util::expand_tilde(&req("path")?);
                let max = p.get("max").and_then(|v| v.as_u64()).unwrap_or(512 * 1024).min(4 * 1024 * 1024) as usize;
                let offset = p.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
                use std::io::{Read, Seek};
                let mut f = std::fs::File::open(&path)?;
                let size = f.metadata()?.len();
                if offset > 0 {
                    f.seek(std::io::SeekFrom::Start(offset.min(size)))?;
                }
                let mut buf = Vec::new();
                f.take(max as u64).read_to_end(&mut buf)?;
                let binary = buf.iter().take(8000).any(|b| *b == 0);
                let read = buf.len() as u64;
                Ok(json!({ "size": size, "binary": binary, "text": if binary { String::new() } else { String::from_utf8_lossy(&buf).into_owned() }, "truncated": (size as usize) > max, "next_offset": offset + read }))
            }
            "fs.find_rollout" => {
                // Codex transcript for a running session: by conversation id, else the newest rollout for `cwd`
                // touched after `since`. Returns { path } or { path: null }.
                let codex_home = p.get("codex_home").and_then(|v| v.as_str()).map(util::expand_tilde).map(std::path::PathBuf::from)
                    .unwrap_or_else(|| util::home_dir().join(".codex"));
                let id = p.get("id").and_then(|v| v.as_str()).unwrap_or("");
                let cwd = p.get("cwd").and_then(|v| v.as_str()).unwrap_or("");
                let since = p.get("since").and_then(|v| v.as_u64()).unwrap_or(0);
                Ok(json!({ "path": agents::find_rollout(&codex_home, id, cwd, since) }))
            }
            "power.status" => Ok(self.apply_power()),
            "power.probe" => Ok(power::probe()),
            // After installing or removing the sudoers rule for the closed-lid option.
            "power.rule_changed" => {
                power::forget_rule_cache();
                power::lid_rule_installed();
                Ok(self.apply_power())
            }
            // macOS permissions of programs run in sessions (checked against the daemon's app).
            "permissions.status" => Ok(perms::status()),
            "permissions.request" => {
                let granted = match p.get("kind").and_then(|v| v.as_str()) {
                    Some("screen_recording") => perms::request_screen_recording(),
                    _ => bail!("unknown permission"),
                };
                Ok(json!({ "granted": granted }))
            }
            "usage.refresh" => {
                // Re-reads what can be read on demand now (Codex rollouts); Claude readings arrive with its status line.
                // profile_ids: only these (the app's status bar); none = every profile (Refresh button).
                let ids: Option<Vec<String>> = p.get("profile_ids").and_then(|v| serde_json::from_value(v.clone()).ok());
                self.poll_codex_usage(ids.as_deref());
                let d = self.clone();
                std::thread::spawn(move || d.poll_claude_usage(ids.as_deref()));
                self.changed();
                Ok(json!({ "ok": true }))
            }
            "agent.report" => {
                // From `octomux statusline` (agy): the conversation a session works on, and its transcript.
                let sid = req("session_id")?;
                let conv = req("agent_session_id")?;
                let transcript = p.get("transcript_path").and_then(|v| v.as_str()).map(agents::antigravity_transcript);
                let changed = self.with_session(&sid, |s| {
                    let before = (s.agent_session_id.clone(), s.transcript_path.clone());
                    s.agent_session_id = Some(conv.clone());
                    if transcript.is_some() {
                        s.transcript_path = transcript.clone();
                    }
                    before != (s.agent_session_id.clone(), s.transcript_path.clone())
                });
                if changed == Some(true) {
                    self.changed();
                }
                Ok(json!({ "ok": changed.is_some() }))
            }
            "usage.report" => {
                // { session_id, rate_limits: { five_hour: {used_percentage, resets_at}, ... } }
                let sid = req("session_id")?;
                let profile_id = {
                    let st = self.state.lock().unwrap();
                    st.sessions.iter().find(|x| x.id == sid).and_then(|x| x.profile_id.clone())
                };
                let Some(profile_id) = profile_id else { return Ok(json!({ "ok": false })) };
                let mut readings = Vec::new();
                if let Some(obj) = p.get("rate_limits").and_then(|v| v.as_object()) {
                    for (window, w) in obj {
                        let Some(pct) = w.get("used_percentage").and_then(|v| v.as_f64()) else { continue };
                        readings.push((window.clone(), pct, w.get("resets_at").and_then(|v| v.as_i64())));
                    }
                }
                let n = self.store_usage(&profile_id, readings);
                Ok(json!({ "ok": true, "stored": n }))
            }
            "hook" => {
                let id = req("session_id")?;
                let event = req("event")?;
                let payload = p.get("payload").cloned().unwrap_or(Value::Null);
                self.on_hook(&id, &event, &payload);
                Ok(json!({ "ok": true }))
            }
            _ => bail!("unknown method {method}"),
        }
    }

    fn new_tab(&self, project_id: &str, session_id: &str) -> Tab {
        let mut st = self.state.lock().unwrap();
        let tab = Tab {
            id: util::short_id(),
            project_id: project_id.to_string(),
            sort: st.tabs.iter().map(|t| t.sort).max().unwrap_or(-1) + 1,
            layout: PaneNode::Leaf { session_id: session_id.to_string() },
            active_session_id: Some(session_id.to_string()),
        };
        st.tabs.push(tab.clone());
        let _ = self.store.lock().unwrap().put("tab", &tab.id, &tab);
        tab
    }

    fn create_session(self: &Arc<Self>, p: &Value) -> Result<Value> {
        let project_id = p.get("project_id").and_then(|v| v.as_str()).ok_or_else(|| anyhow!("missing project_id"))?.to_string();
        let profile_id = p.get("profile_id").and_then(|v| v.as_str()).map(String::from);
        let command = p.get("command").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let placement: Placement = serde_json::from_value(p.get("placement").cloned().unwrap_or(json!("tab"))).unwrap_or(Placement::Tab);
        let worktree = p.get("worktree").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(util::expand_tilde);
        // Resume an earlier agent conversation (session history) instead of starting a new one.
        let resume = p.get("resume_agent_session_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(String::from);
        if let Some(w) = &worktree {
            if !std::path::Path::new(w).is_dir() {
                bail!("worktree not found: {w}");
            }
        }
        let (cwd, kind, title) = {
            let st = self.state.lock().unwrap();
            let pr = st.projects.iter().find(|x| x.id == project_id).ok_or_else(|| anyhow!("no project {project_id}"))?;
            let cwd = p.get("cwd").and_then(|v| v.as_str()).map(util::expand_tilde).or_else(|| worktree.clone()).unwrap_or(pr.path.clone());
            if let Some(pid) = &profile_id {
                let prof = st.profiles.iter().find(|x| &x.id == pid).ok_or_else(|| anyhow!("no profile {pid}"))?;
                (cwd, SessionKind::Agent, prof.name.clone())
            } else if !command.is_empty() {
                (cwd, SessionKind::Action, p.get("title").and_then(|v| v.as_str()).unwrap_or(&command).to_string())
            } else {
                (cwd, SessionKind::Terminal, "Terminal".to_string())
            }
        };
        // Started from the chat screen: the first message names the session until the agent titles it.
        let title = match p.get("prompt").and_then(|v| v.as_str()).map(|t| t.trim()).filter(|t| !t.is_empty()) {
            Some(t) if kind == SessionKind::Agent => {
                let line = t.lines().next().unwrap_or(t);
                if line.chars().count() > 60 { format!("{}…", line.chars().take(59).collect::<String>()) } else { line.to_string() }
            }
            _ => title,
        };
        let now = util::now_secs();
        let session = Session {
            id: util::short_id(),
            project_id: project_id.clone(),
            kind,
            profile_id,
            title,
            custom_title: String::new(),
            cwd,
            state: SessionState::Interrupted,
            activity: Activity::Idle,
            unread: false,
            agent_session_id: resume.clone(),
            created_at: now,
            last_activity_at: now,
            exit_code: None,
            placement,
            command,
            worktree,
            transcript_path: None,
            agent_title: String::new(),
            first_prompt: p.get("prompt").and_then(|v| v.as_str()).map(first_prompt_line).filter(|t| !t.is_empty()),
            extra_args: p.get("extra_args").and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok()).unwrap_or_default(),
            agent_app: None,
            reports_status: false,
            background_shells: 0,
            resume_agent: None,
        };
        {
            let mut st = self.state.lock().unwrap();
            st.sessions.push(session.clone());
        }
        self.persist_session(&session);

        // Place it: split an existing pane, or a new tab.
        let mut tab_id = None;
        if placement == Placement::Tab {
            let split_target = p.get("split_target").and_then(|v| v.as_str());
            let dir: SplitDir = serde_json::from_value(p.get("split_dir").cloned().unwrap_or(json!("right"))).unwrap_or(SplitDir::Right);
            if let Some(target) = split_target {
                let mut st = self.state.lock().unwrap();
                if let Some(t) = st.tabs.iter_mut().find(|t| t.layout.sessions().iter().any(|s| s == target)) {
                    let (mut layout, ok) = t.layout.clone().split(target, &session.id, dir);
                    if ok {
                        // The app sizes the panes (it knows their pixels): ratios for the new tree, pre-order.
                        if let Some(rs) = p.get("split_ratios").and_then(|v| v.as_array()) {
                            let rs: Vec<f64> = rs.iter().filter_map(|v| v.as_f64()).collect();
                            layout.set_ratios(&rs);
                        }
                        t.layout = layout;
                        t.active_session_id = Some(session.id.clone());
                        tab_id = Some(t.id.clone());
                        let t = t.clone();
                        let _ = self.store.lock().unwrap().put("tab", &t.id, &t);
                    }
                }
            }
            if tab_id.is_none() {
                tab_id = Some(self.new_tab(&project_id, &session.id).id);
            }
        }

        let cols = p.get("cols").and_then(|v| v.as_u64()).unwrap_or(120) as u16;
        let rows = p.get("rows").and_then(|v| v.as_u64()).unwrap_or(40) as u16;
        if let Some(prompt) = p.get("prompt").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()) {
            self.prompts.lock().unwrap().insert(session.id.clone(), prompt.to_string());
        }
        self.spawning.lock().unwrap().insert(session.id.clone());
        let r = self.spawn_session_inner(&session.id, resume.is_some(), cols, rows);
        self.spawning.lock().unwrap().remove(&session.id);
        r?;
        let s = self.state.lock().unwrap().sessions.iter().find(|s| s.id == session.id).cloned();
        Ok(json!({ "session": s, "tab_id": tab_id }))
    }

    fn detach_from_tabs(&self, id: &str) {
        let mut st = self.state.lock().unwrap();
        let mut removed_tabs = Vec::new();
        let mut updated = Vec::new();
        for t in st.tabs.iter_mut() {
            if !t.layout.sessions().iter().any(|s| s == id) {
                continue;
            }
            match t.layout.clone().remove_balanced(id) {
                Some(l) => {
                    t.layout = l;
                    if t.active_session_id.as_deref() == Some(id) {
                        t.active_session_id = t.layout.sessions().first().cloned();
                    }
                    updated.push(t.clone());
                }
                None => removed_tabs.push(t.id.clone()),
            }
        }
        st.tabs.retain(|t| !removed_tabs.contains(&t.id));
        drop(st);
        let store = self.store.lock().unwrap();
        for t in updated {
            let _ = store.put("tab", &t.id, &t);
        }
        for t in removed_tabs {
            let _ = store.delete("tab", &t);
        }
    }

    fn remove_session(&self, id: &str) -> Result<()> {
        // Mark first so the monitor does not record an exit for it.
        self.state.lock().unwrap().sessions.retain(|s| s.id != id);
        self.store.lock().unwrap().delete("session", id)?;
        if holder_alive(&self.paths, id) {
            let _ = HolderClient::request(&self.paths, id, &HolderRequest::Kill);
        }
        self.detach_from_tabs(id);
        let _ = std::fs::remove_file(self.paths.holder_exit(id));
        Ok(())
    }

    fn delete_project(&self, id: &str) -> Result<()> {
        let sessions: Vec<String> = self.state.lock().unwrap().sessions.iter().filter(|s| s.project_id == id).map(|s| s.id.clone()).collect();
        for s in sessions {
            self.remove_session(&s)?;
        }
        let mut st = self.state.lock().unwrap();
        let tabs: Vec<String> = st.tabs.iter().filter(|t| t.project_id == id).map(|t| t.id.clone()).collect();
        st.tabs.retain(|t| t.project_id != id);
        st.projects.retain(|p| p.id != id);
        let gone_tasks = tasks::remove_project(&mut st, id);
        drop(st);
        let store = self.store.lock().unwrap();
        for t in tabs {
            store.delete("tab", &t)?;
        }
        for t in gone_tasks {
            store.delete("task", &t)?;
        }
        store.delete("project", id)?;
        Ok(())
    }
}

#[cfg(test)]
mod turn_tests {
    use super::last_turn_record;
    use crate::util::parse_iso_millis;

    fn rec(ty: &str, content: &str, ts: &str) -> String {
        format!(r#"{{"type":"{ty}","timestamp":"{ts}","message":{{"role":"{ty}","content":{content}}}}}"#)
    }

    #[test]
    fn claude_session_records() {
        use super::claude_session_record as r;
        let rec = r#"{"pid":4242,"sessionId":"abc-1","cwd":"/x","startedAt":1793652278556,"kind":"interactive"}"#;
        assert_eq!(r(rec, 4242, 1793652278), Some("abc-1".into()));
        assert_eq!(r(rec, 4242, 1793652278 + 30), Some("abc-1".into()));
        assert_eq!(r(rec, 4242, 1793652278 + 3600), None); // the pid was reused by a later process
        assert_eq!(r(rec, 4243, 1793652278), None);
        assert_eq!(r(r#"{"pid":4242,"startedAt":1793652278556}"#, 4242, 1793652278), None);
        assert_eq!(r("not json", 4242, 0), None);
    }

    #[test]
    fn iso_times() {
        assert_eq!(parse_iso_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso_millis("2026-11-03T16:47:52.541Z"), Some(1_793_724_472_541));
        assert_eq!(parse_iso_millis("2000-02-29T12:00:00.5Z"), Some(951_825_600_500));
        assert_eq!(parse_iso_millis("nope"), None);
    }

    #[test]
    fn esc_while_working_is_the_last_record() {
        let chunk = [
            rec("user", r#""fix the test""#, "2026-11-03T10:00:00.000Z"),
            rec("assistant", r#"[{"type":"text","text":"Looking"}]"#, "2026-11-03T10:00:01.000Z"),
            rec("user", r#"[{"type":"text","text":"[Request interrupted by user]"}]"#, "2026-11-03T10:00:02.000Z"),
        ]
        .join("\n");
        assert_eq!(last_turn_record(&chunk), Some((true, parse_iso_millis("2026-11-03T10:00:02.000Z"))));
    }

    #[test]
    fn esc_at_a_permission_prompt() {
        let chunk = [
            rec("assistant", r#"[{"type":"tool_use","id":"t1","name":"Bash","input":{}}]"#, "2026-11-03T10:00:01.000Z"),
            rec("user", r#"[{"type":"tool_result","tool_use_id":"t1","content":"The user doesn't want to proceed","is_error":true}]"#, "2026-11-03T10:00:05.000Z"),
            rec("user", r#"[{"type":"text","text":"[Request interrupted by user for tool use]"}]"#, "2026-11-03T10:00:05.001Z"),
        ]
        .join("\n");
        assert_eq!(last_turn_record(&chunk).map(|r| r.0), Some(true));
    }

    #[test]
    fn a_new_prompt_after_the_interrupt_wins() {
        let chunk = [
            rec("user", r#"[{"type":"text","text":"[Request interrupted by user]"}]"#, "2026-11-03T10:00:02.000Z"),
            rec("user", r#""try again""#, "2026-11-03T10:00:09.000Z"),
        ]
        .join("\n");
        assert_eq!(last_turn_record(&chunk).map(|r| r.0), Some(false));
    }

    #[test]
    fn titles_sidechains_and_meta_are_not_turns() {
        let chunk = [
            rec("user", r#"[{"type":"text","text":"[Request interrupted by user]"}]"#, "2026-11-03T10:00:02.000Z"),
            r#"{"type":"ai-title","aiTitle":"Fix test"}"#.to_string(),
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"sub"}]}}"#.to_string(),
            r#"{"type":"user","isMeta":true,"message":{"content":"<command-name>/model</command-name>"}}"#.to_string(),
        ]
        .join("\n");
        assert_eq!(last_turn_record(&chunk).map(|r| r.0), Some(true));
        assert_eq!(last_turn_record(r#"{"type":"ai-title","aiTitle":"x"}"#), None);
    }

    #[test]
    fn quoting_the_marker_mid_message_is_not_an_interrupt() {
        let chunk = rec("user", r#""why did I see [Request interrupted by user] earlier?""#, "2026-11-03T10:00:02.000Z");
        assert_eq!(last_turn_record(&chunk).map(|r| r.0), Some(false));
    }
}

/// A prompt as a title: its first non-empty line, at most 200 characters.
fn first_prompt_line(t: &str) -> String {
    let line = t.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    if line.chars().count() > 200 { format!("{}…", line.chars().take(199).collect::<String>()) } else { line.to_string() }
}

/// `(pid, ppid)` of every process.
fn process_table() -> Vec<(i32, i32)> {
    let Ok(out) = std::process::Command::new("ps").args(["-A", "-o", "pid=,ppid="]).output() else { return vec![] };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .collect()
}

#[cfg(test)]
mod lock_tests {
    use super::acquire_lock;
    use std::time::Duration;

    #[test]
    fn one_daemon_lock_per_home() {
        let dir = std::env::temp_dir().join(format!("octomux-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("daemon.lock");
        let first = acquire_lock(&path, Duration::from_millis(0)).expect("first daemon gets the lock");
        assert!(acquire_lock(&path, Duration::from_millis(250)).is_err(), "a second daemon must not start");
        drop(first);
        assert!(acquire_lock(&path, Duration::from_millis(250)).is_ok(), "the lock is free once the first one goes");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod title_tests {
    use super::agent_title;

    #[test]
    fn folder_only_agent_titles_are_dropped() {
        let f = ["storefront", "storefront", "Storefront"];
        // Codex's default: a spinner and the folder.
        assert_eq!(agent_title("storefront", &f), None);
        assert_eq!(agent_title("⠋ storefront", &f), None);
        // With its thread title the thread title stays.
        assert_eq!(agent_title("storefront · Fix the checkout test", &f).as_deref(), Some("Fix the checkout test"));
        assert_eq!(agent_title("⠙ storefront | Fix it", &f).as_deref(), Some("Fix it"));
        // Claude's own titles are untouched, also when they mention the project.
        assert_eq!(agent_title("Fix storefront checkout", &f).as_deref(), Some("Fix storefront checkout"));
        assert_eq!(agent_title("Claude Code", &f).as_deref(), Some("Claude Code"));
    }
}

#[cfg(test)]
mod typing_tests {
    use super::typed_for_claude;

    #[test]
    fn claude_gets_a_message_typed() {
        // Line breaks are Option+Enter (ESC CR), so they stay in the prompt and the message isn't a paste.
        assert_eq!(typed_for_claude("first\nsecond ").as_deref(), Some("first\x1b\rsecond "));
        assert_eq!(typed_for_claude("Türkçe: şığüöç\tİı ").as_deref(), Some("Türkçe: şığüöç    İı "));
        // An image the phone attached, typed like the rest.
        assert_eq!(typed_for_claude("look @/tmp/a.png ").as_deref(), Some("look @/tmp/a.png "));
        // Keys that change the prompt's mode when typed first: a paste, as before.
        for t in ["!ls ", "? ", "# note "] {
            assert_eq!(typed_for_claude(t), None, "{t}");
        }
        assert_eq!(typed_for_claude("a\x1b[Bb "), None, "escape sequences in the text are never typed as keys");
    }
}
