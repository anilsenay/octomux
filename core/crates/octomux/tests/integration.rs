//! End-to-end tests: real daemon, real holders, real PTYs. The screen is
//! verified as text through the holder's headless VT.

use octomux_proto::{Frame, Hello, Kind, Role};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_octomux");

struct Env {
    home: PathBuf,
    daemon: Option<Child>,
    project_dir: PathBuf,
}

impl Env {
    fn new() -> Env {
        // Short path: Unix socket paths are limited to ~104 bytes on macOS.
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tag = format!("{:x}{n}{:x}", std::process::id(), rand_u16());
        let home = PathBuf::from(format!("/tmp/octomuxt-{tag}"));
        static SWEEP: std::sync::Once = std::sync::Once::new();
        SWEEP.call_once(sweep_abandoned_homes);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        // Who owns this home: a later run sweeps it if this test process died without its Drop (killed run).
        std::fs::write(home.join("owner.pid"), std::process::id().to_string()).unwrap();
        let project_dir = home.join("proj");
        std::fs::create_dir_all(&project_dir).unwrap();
        let mut e = Env { home, daemon: None, project_dir };
        e.start_daemon();
        e
    }

    fn start_daemon(&mut self) {
        self.start_daemon_with(&[]);
    }

    fn start_daemon_with(&mut self, env: &[(&str, &str)]) {
        let child = bin()
            .arg("daemon")
            .envs(env.iter().copied())
            .env("OCTOMUX_HOME", &self.home)
            .env("CLAUDE_CODE_CHILD_SESSION", "1")
            .env("CLAUDECODE", "1")
            .env("CLAUDE_CONFIG_DIR", "/should/not/leak")
            .env("OCTOMUX_NO_USAGE_PROBE", "1")
            // zsh without the developer's own .zshrc/.zprofile: a wrapper started there (a terminal assistant
            // that runs the shell in its own pty) changed exit codes and screens, so tests passed only in CI.
            .env("ZDOTDIR", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let _ = std::fs::write(self.home.join("daemon.pid"), child.id().to_string());
        self.daemon = Some(child);
        wait_until(Duration::from_secs(5), || UnixStream::connect(self.home.join("run/daemon.sock")).is_ok());
    }

    fn kill_daemon(&mut self) {
        if let Some(mut c) = self.daemon.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        // A killed daemon leaves its socket file behind; that is expected.
    }

    fn call(&self, method: &str, params: Value) -> Value {
        self.try_call(method, params).unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    fn try_call(&self, method: &str, params: Value) -> Result<Value, String> {
        let mut s = UnixStream::connect(self.home.join("run/daemon.sock")).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let line = serde_json::to_string(&json!({ "id": 1, "method": method, "params": params })).unwrap();
        s.write_all(line.as_bytes()).unwrap();
        s.write_all(b"\n").unwrap();
        let mut r = BufReader::new(s);
        loop {
            let mut buf = String::new();
            r.read_line(&mut buf).map_err(|e| e.to_string())?;
            let v: Value = serde_json::from_str(&buf).map_err(|e| format!("{e}: {buf}"))?;
            if v.get("event").is_some() {
                continue;
            }
            if let Some(e) = v.get("error") {
                return Err(e.to_string());
            }
            return Ok(v["result"].clone());
        }
    }

    fn workspace(&self) -> String {
        self.call("state.get", json!({}))["workspaces"][0]["id"].as_str().unwrap().to_string()
    }

    fn project(&self) -> String {
        let ws = self.workspace();
        self.call("project.create", json!({ "workspace_id": ws, "path": self.project_dir }))["id"].as_str().unwrap().to_string()
    }

    fn session(&self, id: &str) -> Value {
        let st = self.call("state.get", json!({}));
        st["sessions"].as_array().unwrap().iter().find(|s| s["id"] == id).cloned().unwrap_or(Value::Null)
    }

    fn screen(&self, id: &str) -> String {
        self.call("session.screen_text", json!({ "id": id }))["text"].as_str().unwrap_or("").to_string()
    }

    fn input(&self, id: &str, data: &str) {
        self.call("session.input", json!({ "id": id, "data": data }));
    }

    fn wait_screen(&self, id: &str, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let s = self.screen(id);
            if s.contains(needle) {
                return s;
            }
            if Instant::now() > deadline {
                panic!("timeout waiting for {needle:?} on screen:\n{s}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn holder_alive(&self, id: &str) -> bool {
        UnixStream::connect(self.home.join(format!("run/{id}.sock"))).is_ok()
    }

    fn holder_pids(&self, id: &str) -> (i32, Option<i32>) {
        let info: Value = serde_json::from_slice(&std::fs::read(self.home.join(format!("run/{id}.json"))).unwrap()).unwrap();
        (info["pid"].as_i64().unwrap() as i32, info["child_pid"].as_i64().map(|p| p as i32))
    }

    /// Simulates a reboot for one session: holder and child vanish without an exit record.
    fn hard_kill_holder(&self, id: &str) {
        let (pid, child) = self.holder_pids(id);
        unsafe {
            if let Some(c) = child {
                libc::kill(-c, libc::SIGKILL);
                libc::kill(c, libc::SIGKILL);
            }
            libc::kill(pid, libc::SIGKILL);
        }
        wait_until(Duration::from_secs(5), || !self.holder_alive(id));
        let _ = std::fs::remove_file(self.home.join(format!("run/{id}.exit")));
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        self.kill_daemon();
        // Kill every holder we started.
        if let Ok(rd) = std::fs::read_dir(self.home.join("run")) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) == Some("json") {
                    if let Ok(v) = serde_json::from_slice::<Value>(&std::fs::read(&p).unwrap_or_default()) {
                        unsafe {
                            if let Some(c) = v["child_pid"].as_i64() {
                                libc::kill(-(c as i32), libc::SIGKILL);
                            }
                            if let Some(h) = v["pid"].as_i64() {
                                libc::kill(h as i32, libc::SIGKILL);
                            }
                        }
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// Homes of earlier runs whose test process is gone (killed before Drop ran): their daemon and holders keep
/// running otherwise. Kills them and removes the home; homes of live runs (their owner is alive) stay.
fn sweep_abandoned_homes() {
    let alive = |pid: i32| pid > 0 && unsafe { libc::kill(pid, 0) } == 0;
    // A pid from an old file may belong to something else by now: only ours (this test's binary) gets killed.
    let ours = |pid: i32| {
        pid > 0
            && Command::new("ps").args(["-o", "command=", "-p", &pid.to_string()]).output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim_start().starts_with(BIN))
                .unwrap_or(false)
    };
    let read_pid = |p: &Path| std::fs::read_to_string(p).ok().and_then(|s| s.trim().parse::<i32>().ok());
    let Ok(rd) = std::fs::read_dir("/tmp") else { return };
    for e in rd.flatten() {
        let home = e.path();
        if !e.file_name().to_string_lossy().starts_with("octomuxt-") {
            continue;
        }
        match read_pid(&home.join("owner.pid")) {
            Some(owner) if !alive(owner) => {}
            _ => continue, // a live run, or a home from before owner.pid existed
        }
        unsafe {
            if let Some(d) = read_pid(&home.join("daemon.pid")).filter(|&d| ours(d)) {
                libc::kill(d, libc::SIGKILL);
            }
            if let Ok(run) = std::fs::read_dir(home.join("run")) {
                for f in run.flatten() {
                    if f.path().extension().and_then(|x| x.to_str()) != Some("json") {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_slice::<Value>(&std::fs::read(f.path()).unwrap_or_default()) {
                        // The holder's shell (its own group) only while the holder is still ours and alive.
                        let Some(h) = v["pid"].as_i64().map(|h| h as i32).filter(|&h| ours(h)) else { continue };
                        if let Some(c) = v["child_pid"].as_i64() {
                            libc::kill(-(c as i32), libc::SIGKILL);
                        }
                        libc::kill(h, libc::SIGKILL);
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&home);
    }
}

/// The binary, without what the developer's own session put in the environment: run inside an Octomux session,
/// `OCTOMUX_SESSION_ID` and `OCTOMUX_HOME` win over a test's `ADE_*` and reach the real daemon (a hook there
/// told it that session's conversation was the test's).
fn bin() -> Command {
    let mut c = Command::new(BIN);
    for (k, _) in std::env::vars_os() {
        let k = k.to_string_lossy().into_owned();
        if k.starts_with("OCTOMUX_") || k.starts_with("ADE_") || k == "CLAUDE_CONFIG_DIR" || k == "CODEX_HOME" {
            c.env_remove(k);
        }
    }
    c
}

fn rand_u16() -> u16 {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
    (t ^ (t >> 16)) as u16
}

fn wait_until(timeout: Duration, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !f() {
        if Instant::now() > deadline {
            panic!("condition not met within {timeout:?}");
        }
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// Attaches like `octomux attach` does, returning the stream and the snapshot bytes.
fn attach(home: &Path, id: &str, cols: u16, rows: u16) -> (UnixStream, Vec<u8>) {
    let mut s = UnixStream::connect(home.join(format!("run/{id}.sock"))).unwrap();
    Frame::json(Kind::Hello, &Hello { version: 1, role: Role::Attach, cols, rows }).write_to(&mut s).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let f = Frame::read_from(&mut s).unwrap().unwrap();
    assert_eq!(f.kind, Kind::Snapshot);
    (s, f.payload)
}

fn create_terminal(e: &Env, project: &str) -> String {
    let r = e.call("session.create", json!({ "project_id": project, "cols": 80, "rows": 24 }));
    r["session"]["id"].as_str().unwrap().to_string()
}

/// A shell prompt we can recognise, independent of the user's zsh config.
fn plain_shell(e: &Env, project: &str) -> String {
    let id = create_terminal(e, project);
    e.input(&id, "exec /bin/sh\r");
    std::thread::sleep(Duration::from_millis(300));
    e.input(&id, "PS1='ade$ '; echo READY$((40+2))\r");
    e.wait_screen(&id, "READY42");
    e.input(&id, "echo C$((1+1)); clear; echo CLEARED$((2+2))\r");
    e.wait_screen(&id, "CLEARED4");
    id
}

#[test]
fn terminal_session_runs_and_screen_is_readable() {
    let e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    e.input(&id, "echo hello-$((40+2))\r");
    e.wait_screen(&id, "hello-42");
    let s = e.session(&id);
    assert_eq!(s["state"], "running");
    assert_eq!(s["kind"], "terminal");
}

#[test]
fn turkish_text_roundtrips() {
    let e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    e.input(&id, "printf 'çğıöşü ÇĞİÖŞÜ\\n'\r");
    e.wait_screen(&id, "çğıöşü ÇĞİÖŞÜ");
}

#[test]
fn ui_detach_and_reattach_restores_screen() {
    let e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    e.input(&id, "printf '\\033[1;31mRED\\033[0m line\\n'; echo sec$((1))ond\r");
    e.wait_screen(&id, "sec1ond");

    // First "UI" attaches and gets a snapshot equal to the holder's screen.
    let (s1, snap1) = attach(&e.home, &id, 80, 24);
    let mut v = vt100::Parser::new(24, 80, 0);
    v.process(&snap1);
    assert_eq!(v.screen().contents(), e.screen(&id));
    drop(s1); // UI quits

    // Session keeps running without any client.
    e.input(&id, "echo while-$((0))detached\r");
    e.wait_screen(&id, "while-0detached");

    // Second "UI" sees everything, colours included.
    let (_s2, snap2) = attach(&e.home, &id, 80, 24);
    let mut v2 = vt100::Parser::new(24, 80, 0);
    v2.process(&snap2);
    let text = v2.screen().contents();
    assert!(text.contains("while-0detached"), "{text}");
    let rows: Vec<String> = v2.screen().rows(0, 80).collect();
    let red_row = rows.iter().position(|r| r.starts_with("RED")).unwrap_or_else(|| panic!("RED row: {rows:#?}")) as u16;
    assert_eq!(v2.screen().cell(red_row, 0).unwrap().fgcolor(), vt100::Color::Idx(1));
    assert!(v2.screen().cell(red_row, 0).unwrap().bold());
}

#[test]
fn live_output_streams_to_attached_client() {
    let e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    let (mut s, snap) = attach(&e.home, &id, 80, 24);
    let mut v = vt100::Parser::new(24, 80, 0);
    v.process(&snap);
    Frame::new(Kind::Input, b"echo streamed-$((6*7))\r".to_vec()).write_to(&mut s).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !v.screen().contents().contains("streamed-42") {
        assert!(Instant::now() < deadline, "no streamed output:\n{}", v.screen().contents());
        if let Ok(Some(f)) = Frame::read_from(&mut s) {
            if f.kind == Kind::Output {
                v.process(&f.payload);
            }
        }
    }
}

#[test]
fn resize_reaches_the_program() {
    let e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    let (mut s, _) = attach(&e.home, &id, 80, 24);
    Frame::resize(101, 33).write_to(&mut s).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    e.input(&id, "clear; stty size\r");
    e.wait_screen(&id, "33 101");
    let info = e.call("session.info", json!({ "id": id }));
    assert_eq!(info["cols"], 101);
    assert_eq!(info["rows"], 33);
}

#[test]
fn vim_alt_screen_survives_reattach() {
    let e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    e.input(&id, "vim -u NONE -N\r");
    std::thread::sleep(Duration::from_millis(500));
    e.input(&id, "ihello from vim\x1b");
    e.wait_screen(&id, "hello from vim");
    let (mut s, snap) = attach(&e.home, &id, 80, 24);
    let mut v = vt100::Parser::new(24, 80, 0);
    v.process(&snap);
    assert!(v.screen().alternate_screen(), "vim runs in the alternate screen: {:?}", e.call("session.screen_text", json!({ "id": id })));
    assert_eq!(v.screen().contents(), e.screen(&id));
    e.input(&id, ":q!\r");
    e.wait_screen(&id, "ade$");
    // A client that attached while vim was up must see the shell again after vim exits.
    let deadline = Instant::now() + Duration::from_secs(10);
    while v.screen().alternate_screen() || v.screen().contents() != e.screen(&id) {
        assert!(Instant::now() < deadline, "main screen not restored:\n{}", v.screen().contents());
        if let Ok(Some(f)) = Frame::read_from(&mut s) {
            if f.kind == Kind::Output {
                v.process(&f.payload);
            }
        }
    }
    assert!(v.screen().contents().contains("CLEARED4"), "main screen content is back");
}

#[test]
fn sessions_survive_daemon_death() {
    let mut e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    e.input(&id, "echo before-$((1))crash\r");
    e.wait_screen(&id, "before-1crash");

    e.kill_daemon();
    assert!(e.holder_alive(&id), "holder must outlive the daemon");
    e.start_daemon();

    let s = e.session(&id);
    assert_eq!(s["state"], "running");
    let text = e.wait_screen(&id, "before-1crash");
    assert!(text.contains("ade$"));
    e.input(&id, "echo after-$((1))crash\r");
    e.wait_screen(&id, "after-1crash");
}

#[test]
fn terminal_restored_as_fresh_shell_after_reboot() {
    let mut e = Env::new();
    let p = e.project();
    let id = create_terminal(&e, &p);
    std::thread::sleep(Duration::from_millis(300));
    e.kill_daemon();
    e.hard_kill_holder(&id);
    e.start_daemon();
    // The daemon brings the session back on its own.
    wait_until(Duration::from_secs(10), || e.holder_alive(&id));
    wait_until(Duration::from_secs(5), || e.session(&id)["state"] == "running");
    e.input(&id, "pwd\r");
    e.wait_screen(&id, "proj");
}

fn fake_agent(e: &Env) -> PathBuf {
    let script = e.home.join("fake-agent.sh");
    std::fs::write(&script, "#!/bin/sh\necho \"FAKE-ARGS: $*\"\necho \"CFG=$CLAUDE_CONFIG_DIR\"\nexec cat\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[test]
fn claude_profile_uses_session_id_then_resume() {
    let mut e = Env::new();
    let p = e.project();
    let script = fake_agent(&e);
    let cfg = e.home.join("claude-cfg");
    let prof = e.call(
        "profile.create",
        json!({ "name": "Claude (work)", "kind": "claude", "command": script, "args": ["--model", "opus", "--resume", "zzz"],
                "env": { "CLAUDE_CONFIG_DIR": cfg }, "via_login_shell": false }),
    );
    let r = e.call("session.create", json!({ "project_id": p, "profile_id": prof["id"] }));
    let id = r["session"]["id"].as_str().unwrap().to_string();
    let agent_id = r["session"]["agent_session_id"].as_str().unwrap().to_string();
    let text = e.wait_screen(&id, "FAKE-ARGS");
    assert!(text.contains(&format!("--session-id {agent_id}")), "{text}");
    assert!(text.contains("--model opus"), "{text}");
    assert!(!text.contains("zzz"), "user resume flags are stripped: {text}");
    assert!(text.contains("--settings"), "{text}");
    assert!(text.contains(&format!("CFG={}", cfg.display())), "{text}");

    // Claude wrote a transcript; then the machine "reboots".
    let proj_dir = cfg.join("projects/-tmp-proj");
    std::fs::create_dir_all(&proj_dir).unwrap();
    std::fs::write(proj_dir.join(format!("{agent_id}.jsonl")), "{}\n").unwrap();
    e.kill_daemon();
    e.hard_kill_holder(&id);
    e.start_daemon();
    wait_until(Duration::from_secs(10), || e.holder_alive(&id));
    let text = e.wait_screen(&id, "FAKE-ARGS");
    assert!(text.contains(&format!("--resume {agent_id}")), "{text}");
    assert_eq!(e.session(&id)["agent_session_id"], agent_id.as_str());
}

#[test]
fn session_start_hook_updates_agent_id_and_activity_flows() {
    let e = Env::new();
    let p = e.project();
    let script = fake_agent(&e);
    let prof = e.call("profile.create", json!({ "name": "c", "kind": "claude", "command": script, "via_login_shell": false }));
    let r = e.call("session.create", json!({ "project_id": p, "profile_id": prof["id"] }));
    let id = r["session"]["id"].as_str().unwrap().to_string();

    let hook = |event: &str, payload: Value| {
        let mut c = bin()
            .args(["hook", event])
            .env("OCTOMUX_HOME", &e.home)
            .env("OCTOMUX_SESSION_ID", &id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
        let out = c.wait_with_output().unwrap();
        assert!(out.status.success());
        assert!(out.stdout.is_empty(), "hooks must stay silent");
    };
    hook("SessionStart", json!({ "session_id": "new-conv-after-clear", "source": "clear", "transcript_path": "/tmp/t/new-conv-after-clear.jsonl" }));
    assert_eq!(e.session(&id)["agent_session_id"], "new-conv-after-clear");
    assert_eq!(e.session(&id)["transcript_path"], "/tmp/t/new-conv-after-clear.jsonl");
    hook("UserPromptSubmit", json!({}));
    assert_eq!(e.session(&id)["activity"], "working");
    hook("Notification", json!({ "notification_type": "permission_prompt", "message": "Claude needs your permission" }));
    assert_eq!(e.session(&id)["activity"], "needs_input");
    assert_eq!(e.session(&id)["unread"], true);
    hook("PreToolUse", json!({}));
    assert_eq!(e.session(&id)["activity"], "working");
    hook("Stop", json!({}));
    assert_eq!(e.session(&id)["activity"], "done");
    e.call("session.mark_read", json!({ "id": id }));
    let s = e.session(&id);
    assert_eq!(s["unread"], false);
    assert_eq!(s["activity"], "idle");
}

#[test]
fn osc_program_status_and_notifications() {
    let e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    // Subscribe to events.
    let mut sub = UnixStream::connect(e.home.join("run/daemon.sock")).unwrap();
    sub.write_all(b"{\"id\":1,\"method\":\"subscribe\",\"params\":{}}\n").unwrap();
    sub.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut r = BufReader::new(sub);

    e.input(&id, "printf '\\033]7501;state=working\\033\\\\'\r");
    wait_until(Duration::from_secs(5), || e.session(&id)["activity"] == "working");
    e.input(&id, "printf '\\033]7501;state=done\\033\\\\'\r");
    wait_until(Duration::from_secs(5), || e.session(&id)["activity"] == "done");
    e.input(&id, "printf '\\033]777;notify;Build;all green\\007'\r");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut kinds = Vec::new();
    while Instant::now() < deadline && !(kinds.contains(&"done".to_string()) && kinds.contains(&"program".to_string())) {
        let mut line = String::new();
        if r.read_line(&mut line).is_err() {
            break;
        }
        let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
        if v["event"] == "notify" {
            kinds.push(v["data"]["kind"].as_str().unwrap_or("").to_string());
            if v["data"]["kind"] == "program" {
                assert_eq!(v["data"]["title"], "Build");
                assert_eq!(v["data"]["body"], "all green");
            }
        }
    }
    assert!(kinds.contains(&"done".to_string()), "{kinds:?}");
    assert!(kinds.contains(&"program".to_string()), "{kinds:?}");
}

#[test]
fn title_from_osc() {
    let e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    e.input(&id, "printf '\\033]0;✳ Refactor auth\\007'\r");
    wait_until(Duration::from_secs(5), || e.session(&id)["title"] == "Refactor auth");
}

#[test]
fn stop_restart_remove_and_layout() {
    let e = Env::new();
    let p = e.project();
    let a = create_terminal(&e, &p);
    let r = e.call("session.create", json!({ "project_id": p, "split_target": a, "split_dir": "right" }));
    let b = r["session"]["id"].as_str().unwrap().to_string();
    let st = e.call("state.get", json!({}));
    let tabs = st["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 1, "split stays in the same tab");
    assert_eq!(tabs[0]["layout"]["type"], "split");

    e.call("session.stop", json!({ "id": a }));
    wait_until(Duration::from_secs(6), || !e.holder_alive(&a));
    assert_eq!(e.session(&a)["state"], "stopped", "stopped stays stopped");
    assert!(e.try_call("session.ensure", json!({ "id": a })).is_err(), "attach must not revive a stopped session");

    e.call("session.restart", json!({ "id": a }));
    assert!(e.holder_alive(&a));
    assert_eq!(e.session(&a)["state"], "running");

    e.call("session.remove", json!({ "id": b }));
    wait_until(Duration::from_secs(6), || !e.holder_alive(&b));
    let st = e.call("state.get", json!({}));
    assert_eq!(st["tabs"][0]["layout"]["type"], "leaf");
    assert!(st["sessions"].as_array().unwrap().iter().all(|s| s["id"] != b.as_str()));
}

#[test]
fn shell_exit_marks_session_exited() {
    let e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    e.input(&id, "exit 3\r");
    wait_until(Duration::from_secs(5), || e.session(&id)["state"] == "exited");
    assert_eq!(e.session(&id)["exit_code"], 3);
}

#[test]
fn settings_resolve_by_scope() {
    let e = Env::new();
    let p = e.project();
    let ws = e.workspace();
    e.call("settings.set", json!({ "scope": "global", "key": "x", "value": 1 }));
    e.call("settings.set", json!({ "scope": format!("workspace:{ws}"), "key": "x", "value": 2 }));
    let st = e.call("state.get", json!({}));
    assert_eq!(st["settings"].as_array().unwrap().len(), 2);
    e.call("settings.set", json!({ "scope": "global", "key": "x", "value": null }));
    let st = e.call("state.get", json!({}));
    assert_eq!(st["settings"].as_array().unwrap().len(), 1);
    let _ = p;
}

#[test]
fn ade_attach_binary_proxies_a_pty() {
    // Run the real `octomux attach` inside a PTY (as a libghostty surface would).
    let e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    e.input(&id, "echo attached-$((1))ok\r");
    e.wait_screen(&id, "attached-1ok");

    // Use a second Octomux session as the "outer terminal" that runs `octomux attach`.
    let outer = create_terminal(&e, &p);
    e.input(&outer, &format!("exec env OCTOMUX_HOME={} {} attach {}\r", e.home.display(), BIN, id));
    e.wait_screen(&outer, "attached-1ok");
    e.input(&outer, "echo via-$((1))proxy\r");
    e.wait_screen(&id, "via-1proxy");
}

#[test]
fn enclosing_agent_env_does_not_leak_into_sessions() {
    let e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    e.input(&id, "echo LEAK=${CLAUDECODE:-none}/${CLAUDE_CODE_CHILD_SESSION:-none}/${CLAUDE_CONFIG_DIR:-none}/$((1))\r");
    let text = e.wait_screen(&id, "/1");
    assert!(text.contains("LEAK=none/none/none/1"), "{text}");
}

#[test]
fn activity_is_the_screen_changing_not_output() {
    // A quiet session stays quiet when its program repaints the same screen (Claude Code does every half hour),
    // when it is resized (opened elsewhere, the window), and for output that shows nothing (a title).
    let e = Env::new();
    let p = e.project();
    let h = e.home.display().to_string();
    let script = e.home.join("paint.sh");
    std::fs::write(&script, format!(
        "#!/bin/sh\nwait_for() {{ while [ ! -f {h}/$1 ]; do sleep 0.05; done; }}\n\
         printf '\\033[H\\033[2Jhello\\r\\n'\nwait_for step1\nprintf '\\033[H\\033[2Jhello\\r\\n'\n\
         wait_for step2\nprintf '\\033]0;a title\\007'\nwait_for step3\nprintf 'world\\r\\n'\nsleep 60\n")).unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let r = e.call("session.create", json!({ "project_id": p, "command": script.display().to_string() }));
    let id = r["session"]["id"].as_str().unwrap().to_string();
    e.wait_screen(&id, "hello");
    let at = |e: &Env| e.session(&id)["last_activity_at"].as_u64().unwrap();
    let step = |n: u32| {
        std::thread::sleep(Duration::from_millis(1200)); // a new second, so a bump would show
        std::fs::write(e.home.join(format!("step{n}")), "").unwrap();
        std::thread::sleep(Duration::from_millis(1200));
    };
    std::thread::sleep(Duration::from_millis(800));
    let quiet = at(&e);
    step(1);
    assert_eq!(at(&e), quiet, "the same screen painted again");
    let (_s, _) = attach(&e.home, &id, 70, 20);
    std::thread::sleep(Duration::from_millis(2000));
    assert_eq!(at(&e), quiet, "a resize");
    step(2);
    assert_eq!(at(&e), quiet, "a title, after the resize");
    step(3);
    wait_until(Duration::from_secs(5), || at(&e) > quiet);
}

#[test]
fn an_older_holders_repaint_is_not_activity() {
    // A holder started by an older build reports any output: the daemon compares its screen text itself.
    let mut e = Env::new();
    e.kill_daemon();
    e.start_daemon_with(&[("OCTOMUX_HOLDER_LEGACY_ACTIVITY", "1")]);
    let p = e.project();
    let h = e.home.display().to_string();
    let script = e.home.join("paint.sh");
    std::fs::write(&script, format!(
        "#!/bin/sh\nwait_for() {{ while [ ! -f {h}/$1 ]; do sleep 0.05; done; }}\n\
         printf '\\033[H\\033[2Jhello\\r\\n'\nwait_for step1\nprintf '\\033[H\\033[2Jhello\\r\\n'\n\
         wait_for step2\nprintf 'world\\r\\n'\nsleep 60\n")).unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let r = e.call("session.create", json!({ "project_id": p, "command": script.display().to_string() }));
    let id = r["session"]["id"].as_str().unwrap().to_string();
    e.wait_screen(&id, "hello");
    let info: Value = serde_json::from_str(&std::fs::read_to_string(e.home.join(format!("run/{id}.json"))).unwrap()).unwrap();
    assert_eq!(info["screen_activity"], false, "an older holder's info");
    let at = |e: &Env| e.session(&id)["last_activity_at"].as_u64().unwrap();
    let step = |n: u32| {
        std::thread::sleep(Duration::from_millis(1200));
        std::fs::write(e.home.join(format!("step{n}")), "").unwrap();
        std::thread::sleep(Duration::from_millis(1200));
    };
    std::thread::sleep(Duration::from_millis(800));
    let quiet = at(&e);
    step(1);
    assert_eq!(at(&e), quiet, "the same screen painted again");
    step(2);
    wait_until(Duration::from_secs(5), || at(&e) > quiet);
}

#[test]
fn a_message_reaches_claude_typed() {
    // Started from a Claude profile, before Claude reported its app: the message is typed (Option+Enter between
    // lines, a space at the end), not a bracketed paste, which Claude hands to the model as pasted content.
    let e = Env::new();
    let p = e.project();
    let got = e.home.join("got");
    let script = e.home.join("claude.sh");
    std::fs::write(&script, format!(
        "#!/bin/sh\nstty raw -echo\nprintf '\\033[?2004hready\\r\\n'\nhead -c 32 > {}\nsleep 30\n", got.display())).unwrap();
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let prof = e.call("profile.create", json!({ "name": "c", "kind": "claude", "command": script, "via_login_shell": false }));
    let id = e.call("session.create", json!({ "project_id": p, "profile_id": prof["id"] }))["session"]["id"].as_str().unwrap().to_string();
    e.wait_screen(&id, "ready");
    assert!(e.session(&id)["agent_app"].is_null());
    e.call("session.send", json!({ "id": id, "text": "first line\nsecond @/tmp/a.png" }));
    // 32 bytes: the text typed, its space, and Enter.
    wait_until(Duration::from_secs(5), || std::fs::metadata(&got).map(|m| m.len() >= 32).unwrap_or(false));
    assert_eq!(std::fs::read(&got).unwrap(), b"first line\x1b\rsecond @/tmp/a.png \r");
}

#[test]
fn dock_action_runs_command_once_and_restores_as_shell() {
    let mut e = Env::new();
    let p = e.project();
    let marker = e.home.join("ran-count");
    let cmd = format!("echo run >> {} && echo ACTION-$((20+1))", marker.display());
    let r = e.call("session.create", json!({ "project_id": p, "command": cmd, "title": "Test", "placement": "dock" }));
    let id = r["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(r["session"]["kind"], "action");
    assert_eq!(r["session"]["placement"], "dock");
    assert!(r["tab_id"].is_null(), "dock sessions are not in tabs");
    e.wait_screen(&id, "ACTION-21");
    e.kill_daemon();
    e.hard_kill_holder(&id);
    e.start_daemon();
    wait_until(Duration::from_secs(10), || e.holder_alive(&id));
    std::thread::sleep(Duration::from_millis(800));
    let runs = std::fs::read_to_string(&marker).unwrap();
    assert_eq!(runs.lines().count(), 1, "restore must not re-run the action");
}

#[test]
fn statusline_reports_usage_and_passes_through_user_statusline() {
    let e = Env::new();
    let p = e.project();
    let script = fake_agent(&e);
    let prof = e.call("profile.create", json!({ "name": "c", "kind": "generic", "command": script, "via_login_shell": false }));
    let r = e.call("session.create", json!({ "project_id": p, "profile_id": prof["id"] }));
    let id = r["session"]["id"].as_str().unwrap().to_string();

    // The hook settings we inject carry our status line; the hooks-only variant does not.
    let settings: Value = serde_json::from_str(&std::fs::read_to_string(e.home.join("agent/claude-settings.json")).unwrap()).unwrap();
    assert!(settings["statusLine"]["command"].as_str().unwrap().ends_with("statusline"), "{settings}");
    let hooks_only: Value = serde_json::from_str(&std::fs::read_to_string(e.home.join("agent/claude-settings-hooks-only.json")).unwrap()).unwrap();
    assert!(hooks_only.get("statusLine").is_none() && hooks_only["hooks"].is_object(), "{hooks_only}");

    // The user's own status line lives in their config dir and must keep working.
    let cfg = e.home.join("user-cfg");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("settings.json"), r#"{"statusLine":{"type":"command","command":"python3 -c 'import sys,json; print(\"USERLINE \" + json.load(sys.stdin)[\"model\"][\"display_name\"])'"}}"#).unwrap();
    let payload = json!({
        "model": { "display_name": "Opus" },
        "workspace": { "current_dir": "/nonexistent" },
        "rate_limits": { "five_hour": { "used_percentage": 42.5, "resets_at": 1900000000 }, "seven_day": { "used_percentage": 18, "resets_at": 1900500000 } },
        "context_window": { "context_window_size": 200000, "used_percentage": 8, "current_usage": { "input_tokens": 16000 } }
    });
    let run = |cfg: &Path| {
        let mut c = bin()
            .arg("statusline")
            .env("OCTOMUX_HOME", &e.home)
            .env("OCTOMUX_SESSION_ID", &id)
            .env("CLAUDE_CONFIG_DIR", cfg)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        c.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
        String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap()
    };
    let out = run(&cfg);
    assert_eq!(out.trim(), "USERLINE Opus");
    let st = e.call("state.get", json!({}));
    let usage = st["usage"].as_array().unwrap();
    assert_eq!(usage.len(), 2, "{st}");
    let five = usage.iter().find(|u| u["window"] == "five_hour").unwrap();
    assert_eq!(five["profile_id"], prof["id"]);
    assert_eq!(five["used_percent"], 42.5);
    assert_eq!(five["resets_at"], 1900000000);

    // The context reading is left for the app's chat view.
    let ctx: Value = serde_json::from_str(&std::fs::read_to_string(e.home.join(format!("run/{id}.context"))).unwrap()).unwrap();
    assert_eq!(ctx["context_window"]["used_percentage"], 8, "{ctx}");
    assert_eq!(ctx["model"], "Opus");

    // No user status line: a short default line.
    let empty = e.home.join("empty-cfg");
    std::fs::create_dir_all(&empty).unwrap();
    assert_eq!(run(&empty).trim(), "Opus · 8% context");
}

#[test]
fn session_in_worktree_runs_there_and_is_tagged() {
    let e = Env::new();
    let p = e.project();
    let wt = e.home.join("wt-feature");
    std::fs::create_dir_all(&wt).unwrap();
    let wt = wt.canonicalize().unwrap();
    let r = e.call("session.create", json!({ "project_id": p, "worktree": wt, "cols": 100, "rows": 20 }));
    let id = r["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(r["session"]["worktree"], wt.to_string_lossy().as_ref());
    e.input(&id, "echo WT=$(pwd)/$((1))\r");
    let text = e.wait_screen(&id, "/1");
    assert!(text.contains(&format!("WT={}/1", wt.display())), "{text}");
    // A missing worktree is an error, not a session in the wrong place.
    let bad = e.try_call("session.create", json!({ "project_id": p, "worktree": "/nonexistent/wt" })).unwrap_err();
    assert!(bad.contains("worktree not found"), "{bad}");
}

#[test]
fn stdio_bridge_speaks_the_control_protocol() {
    // What `ssh host ade stdio` does on the remote side: relay NDJSON to the daemon.
    let e = Env::new();
    let p = e.project();
    let mut c = bin()
        .arg("stdio")
        .env("OCTOMUX_HOME", &e.home)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = c.stdin.take().unwrap();
    let mut out = BufReader::new(c.stdout.take().unwrap());
    let mut req = |id: u64, method: &str, params: Value| -> Value {
        writeln!(stdin, "{}", json!({ "id": id, "method": method, "params": params })).unwrap();
        loop {
            let mut line = String::new();
            out.read_line(&mut line).unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["id"] == id {
                return v;
            }
        }
    };
    assert!(req(1, "hello", json!({}))["result"].is_object());
    let r = req(2, "session.create", json!({ "project_id": p, "cols": 80, "rows": 24 }));
    let id = r["result"]["session"]["id"].as_str().unwrap().to_string();
    let st = req(3, "state.get", json!({}));
    assert!(st["result"]["sessions"].as_array().unwrap().iter().any(|s| s["id"] == id.as_str()));
    drop(stdin);
    assert!(c.wait().unwrap().success());
}

#[test]
fn git_run_and_fs_read_for_remote_clients() {
    let e = Env::new();
    let dir = e.home.join("repo");
    std::fs::create_dir_all(&dir).unwrap();
    let git = |a: &[&str]| assert!(Command::new("git").arg("-C").arg(&dir).args(a).status().unwrap().success());
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
    git(&["add", "-A"]);
    git(&["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "first"]);
    std::fs::write(dir.join("a.txt"), "hello\nworld\n").unwrap();
    let st = e.call("git.run", json!({ "cwd": dir, "args": ["status", "--porcelain=v1"] }));
    assert_eq!(st["ok"], true);
    assert!(st["stdout"].as_str().unwrap().contains("a.txt"), "{st}");
    let log = e.call("git.run", json!({ "cwd": dir, "args": ["log", "--pretty=%s"] }));
    assert_eq!(log["stdout"].as_str().unwrap().trim(), "first");
    let denied = e.try_call("git.run", json!({ "cwd": dir, "args": ["config", "--global", "x.y", "z"] })).unwrap_err();
    assert!(denied.contains("not allowed"), "{denied}");
    let f = e.call("fs.read", json!({ "path": dir.join("a.txt") }));
    assert_eq!(f["text"], "hello\nworld\n");
    assert_eq!(f["binary"], false);
}

#[test]
fn codex_rollout_lookup_and_offset_reads() {
    let e = Env::new();
    let codex = e.home.join("codex");
    let day = codex.join("sessions/2026/11/03");
    std::fs::create_dir_all(&day).unwrap();
    let proj = e.home.join("proj-codex");
    std::fs::create_dir_all(&proj).unwrap();
    let file = day.join("rollout-2026-11-03T01-00-00-abc123.jsonl");
    let meta = json!({ "type": "session_meta", "payload": { "id": "abc123", "cwd": proj } }).to_string();
    std::fs::write(&file, format!("{meta}\n")).unwrap();
    let by_id = e.call("fs.find_rollout", json!({ "codex_home": codex, "id": "abc123" }));
    assert_eq!(by_id["path"], file.to_string_lossy().as_ref());
    let by_cwd = e.call("fs.find_rollout", json!({ "codex_home": codex, "cwd": proj, "since": 0 }));
    assert_eq!(by_cwd["path"], file.to_string_lossy().as_ref());
    let first = e.call("fs.read", json!({ "path": file }));
    let off = first["next_offset"].as_u64().unwrap();
    std::fs::OpenOptions::new().append(true).open(&file).unwrap().write_all(b"{\"type\":\"x\"}\n").unwrap();
    let more = e.call("fs.read", json!({ "path": file, "offset": off }));
    assert_eq!(more["text"], "{\"type\":\"x\"}\n");
}

#[test]
fn profile_keeps_its_color_and_badge() {
    let e = Env::new();
    let prof = e.call("profile.create", json!({ "name": "claude-work", "kind": "claude", "command": "claude", "color": "#5B9CF5", "badge": " wrk " }));
    assert_eq!(prof["color"], "#5B9CF5");
    assert_eq!(prof["badge"], "wr", "trimmed, at most two letters");
    let id = prof["id"].as_str().unwrap();
    let up = e.call("profile.update", json!({ "id": id, "name": "claude-work 2" }));
    assert_eq!(up["color"], "#5B9CF5", "an update without them keeps them");
    let cleared = e.call("profile.update", json!({ "id": id, "color": "", "badge": "" }));
    assert!(cleared.get("color").is_none() && cleared.get("badge").is_none(), "{cleared}");
}

#[test]
fn profile_without_statusline_gets_hooks_only_settings() {
    let e = Env::new();
    let p = e.project();
    let script = fake_agent(&e);
    let prof = e.call("profile.create", json!({ "name": "c", "kind": "claude", "command": script, "via_login_shell": false, "statusline": false }));
    assert_eq!(prof["statusline"], false);
    let r = e.call("session.create", json!({ "project_id": p, "profile_id": prof["id"] }));
    let id = r["session"]["id"].as_str().unwrap().to_string();
    let text = e.wait_screen(&id, "FAKE-ARGS");
    assert!(text.contains("claude-settings-hooks-only.json"), "{text}");
    let on = e.call("profile.create", json!({ "name": "d", "kind": "claude", "command": script, "via_login_shell": false }));
    assert_eq!(on["statusline"], true, "default on");
}

#[test]
fn workspace_icon_is_optional_and_clearable() {
    let e = Env::new();
    let ws = e.workspace();
    assert!(e.call("state.get", json!({}))["workspaces"][0].get("icon").is_none());
    e.call("workspace.update", json!({ "id": ws, "icon": "house.fill" }));
    assert_eq!(e.call("state.get", json!({}))["workspaces"][0]["icon"], "house.fill");
    e.call("workspace.update", json!({ "id": ws, "icon": "" }));
    assert!(e.call("state.get", json!({}))["workspaces"][0].get("icon").is_none());
    let w2 = e.call("workspace.create", json!({ "name": "Work", "icon": "🛠" }));
    assert_eq!(w2["icon"], "🛠");
}

#[test]
fn agent_title_comes_from_the_transcript() {
    let e = Env::new();
    let p = e.project();
    let script = fake_agent(&e);
    let prof = e.call("profile.create", json!({ "name": "c", "kind": "claude", "command": script, "via_login_shell": false }));
    let r = e.call("session.create", json!({ "project_id": p, "profile_id": prof["id"] }));
    let id = r["session"]["id"].as_str().unwrap().to_string();
    let tp = e.home.join("conv.jsonl");
    std::fs::write(&tp, "{\"type\":\"user\",\"message\":{\"content\":\"selam\"}}\n").unwrap();
    let mut c = bin()
        .args(["hook", "SessionStart"])
        .env("ADE_HOME", &e.home)
        .env("ADE_SESSION_ID", &id) // pre-rename env names still work
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(json!({ "session_id": "conv", "transcript_path": tp }).to_string().as_bytes()).unwrap();
    assert!(c.wait().unwrap().success());
    let title = |e: &Env| e.session(&id)["agent_title"].as_str().unwrap_or("").to_string();
    // ai-title arrives (written in two parts: a partial line must not be read early).
    let mut f = std::fs::OpenOptions::new().append(true).open(&tp).unwrap();
    f.write_all(b"{\"type\":\"ai-title\",\"aiTitle\":\"Turkish Gre").unwrap();
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(title(&e), "");
    f.write_all(b"eting Discussion\",\"sessionId\":\"conv\"}\n").unwrap();
    wait_until(Duration::from_secs(10), || title(&e) == "Turkish Greeting Discussion");
    // A /rename (custom-title) wins over later ai-titles.
    f.write_all(b"{\"type\":\"custom-title\",\"customTitle\":\"Mine\"}\n{\"type\":\"ai-title\",\"aiTitle\":\"Other\"}\n").unwrap();
    wait_until(Duration::from_secs(10), || title(&e) == "Mine");
}

#[test]
fn pane_move_joins_tabs_and_splits_back_out() {
    let e = Env::new();
    let p = e.project();
    let a = e.call("session.create", json!({ "project_id": p }))["session"]["id"].as_str().unwrap().to_string();
    let b = e.call("session.create", json!({ "project_id": p }))["session"]["id"].as_str().unwrap().to_string();
    let tabs = |e: &Env| e.call("state.get", json!({}))["tabs"].as_array().unwrap().clone();
    assert_eq!(tabs(&e).len(), 2);
    // b goes left of a: one tab, Split{right, b, a}; b's old tab is gone, both sessions still run.
    let t = e.call("pane.move", json!({ "session_id": b, "target_session_id": a, "edge": "left" }));
    assert_eq!(t["layout"]["type"], "split");
    assert_eq!(t["layout"]["a"]["session_id"], b.as_str());
    assert_eq!(t["layout"]["b"]["session_id"], a.as_str());
    assert_eq!(tabs(&e).len(), 1);
    assert_eq!(e.session(&b)["state"], "running");
    // Out into its own tab again.
    e.call("pane.move", json!({ "session_id": b, "new_tab": true }));
    let ts = tabs(&e);
    assert_eq!(ts.len(), 2);
    assert!(ts.iter().all(|t| t["layout"]["type"] == "leaf"));
}

#[test]
fn notifications_are_stored_and_history_outlives_sessions() {
    let e = Env::new();
    let p = e.project();
    let id = plain_shell(&e, &p);
    e.input(&id, "printf '\\033]777;notify;Build;all green\\007'\r");
    wait_until(Duration::from_secs(5), || !e.call("notifications.list", json!({}))["notifications"].as_array().unwrap().is_empty());
    let list = e.call("notifications.list", json!({}));
    let n = &list["notifications"][0];
    assert_eq!(n["title"], "Build");
    assert_eq!(n["session_id"], id.as_str());
    assert_eq!(n["read"], false);
    assert!(n["id"].as_i64().unwrap() > 0 && n["ts"].as_i64().unwrap() > 0);
    // Looking at the session marks its notifications read.
    e.call("session.mark_read", json!({ "id": id }));
    assert_eq!(e.call("notifications.list", json!({}))["notifications"][0]["read"], true);
    e.call("notifications.clear", json!({}));
    assert!(e.call("notifications.list", json!({}))["notifications"].as_array().unwrap().is_empty());

    // Agent sessions stay in the history after removal and can be resumed by their agent id.
    let script = fake_agent(&e);
    let prof = e.call("profile.create", json!({ "name": "Claude", "kind": "claude", "command": script, "via_login_shell": false }));
    let r = e.call("session.create", json!({ "project_id": p, "profile_id": prof["id"] }));
    let sid = r["session"]["id"].as_str().unwrap().to_string();
    let agent_id = r["session"]["agent_session_id"].as_str().unwrap().to_string();
    e.call("session.remove", json!({ "id": sid }));
    let h = e.call("history.list", json!({ "project_id": p }));
    assert_eq!(h["sessions"][0]["id"], sid.as_str());
    assert_eq!(h["sessions"][0]["agent_session_id"], agent_id.as_str());
    let r2 = e.call("session.create", json!({ "project_id": p, "profile_id": prof["id"], "resume_agent_session_id": agent_id }));
    assert_eq!(r2["session"]["agent_session_id"], agent_id.as_str());
}

#[test]
fn agent_started_with_a_first_message_gets_it_as_cli_prompt() {
    let e = Env::new();
    let p = e.project();
    let script = fake_agent(&e);
    let prof = e.call("profile.create", json!({ "name": "Claude", "kind": "claude", "command": script, "via_login_shell": true }));
    let r = e.call("session.create", json!({ "project_id": p, "profile_id": prof["id"], "prompt": "explain the build, it's slow",
                                              "extra_args": ["--model", "opus", "--permission-mode", "acceptEdits", "--resume", "zzz"] }));
    let id = r["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(r["session"]["title"], "explain the build, it's slow");
    let text = e.wait_screen(&id, "FAKE-ARGS");
    assert!(text.contains("explain the build, it's slow"), "{text}");
    assert!(text.contains("--model opus --permission-mode acceptEdits"), "{text}");
    assert!(!text.contains("zzz"), "session flags in extra_args are dropped: {text}");
    // A restart resumes without repeating the first message.
    e.call("session.restart", json!({ "id": id }));
    std::thread::sleep(Duration::from_millis(800));
    let text = e.wait_screen(&id, "FAKE-ARGS");
    let last = text.lines().filter(|l| l.contains("FAKE-ARGS")).last().unwrap_or("");
    assert!(!last.contains("explain the build"), "{text}");
    assert!(last.contains("--permission-mode acceptEdits"), "flags survive a restart: {text}");
    // "Resume with Flags…": a restart can replace them, and they stay for the next one.
    e.call("session.restart", json!({ "id": id, "extra_args": ["--chrome", "--model", "sonnet"] }));
    std::thread::sleep(Duration::from_millis(800));
    let text = e.wait_screen(&id, "FAKE-ARGS");
    let last = text.lines().filter(|l| l.contains("FAKE-ARGS")).last().unwrap_or("");
    assert!(last.contains("--chrome --model sonnet") && !last.contains("acceptEdits"), "{text}");
    assert_eq!(e.session(&id)["extra_args"], json!(["--chrome", "--model", "sonnet"]));
}

#[test]
fn closing_a_tab_keeps_its_sessions() {
    let e = Env::new();
    let p = e.project();
    let script = fake_agent(&e);
    let prof = e.call("profile.create", json!({ "name": "Fake", "kind": "claude", "command": script, "via_login_shell": false }));
    let agent = e.call("session.create", json!({ "project_id": p, "profile_id": prof["id"] }))["session"]["id"].as_str().unwrap().to_string();
    e.wait_screen(&agent, "FAKE-ARGS");
    let term = e.call("session.create", json!({ "project_id": p, "split_target": agent, "split_dir": "right" }))["session"]["id"].as_str().unwrap().to_string();
    let tab = e.call("state.get", json!({}))["tabs"][0]["id"].as_str().unwrap().to_string();

    e.call("tab.close", json!({ "id": tab }));
    let st = e.call("state.get", json!({}));
    assert!(st["tabs"].as_array().unwrap().is_empty());
    let ids: Vec<&str> = st["sessions"].as_array().unwrap().iter().filter_map(|s| s["id"].as_str()).collect();
    assert!(ids.contains(&agent.as_str()) && ids.contains(&term.as_str()), "{ids:?}");
    assert!(e.holder_alive(&agent) && e.holder_alive(&term), "sessions keep running without their tab");

    // Opened again from the sidebar: a new tab for the same session.
    e.call("session.move", json!({ "id": term, "placement": "tab" }));
    let st = e.call("state.get", json!({}));
    assert_eq!(st["tabs"][0]["layout"]["session_id"], term.as_str(), "{}", st["tabs"]);
    // Closing its pane only takes it out of the tab.
    e.call("session.detach", json!({ "id": term }));
    let st = e.call("state.get", json!({}));
    assert!(st["tabs"].as_array().unwrap().is_empty());
    assert_eq!(e.session(&term)["state"], "running");
}

/// A subscribed connection: the state now, then events as they come.
struct Subscriber {
    r: BufReader<UnixStream>,
}

impl Subscriber {
    fn new(e: &Env) -> Subscriber {
        let mut s = UnixStream::connect(e.home.join("run/daemon.sock")).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        writeln!(s, "{}", json!({ "id": 1, "method": "subscribe" })).unwrap();
        let mut r = BufReader::new(s);
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        Subscriber { r }
    }

    /// The first event named `name` whose data passes `f`.
    fn wait(&mut self, name: &str, f: impl Fn(&Value) -> bool) -> Value {
        loop {
            let mut line = String::new();
            self.r.read_line(&mut line).unwrap_or_else(|e| panic!("waiting for {name}: {e}"));
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["event"] == name && f(&v["data"]) {
                return v["data"].clone();
            }
        }
    }
}

fn has_task(state: &Value, id: &str, f: impl Fn(&Value) -> bool) -> bool {
    state["tasks"].as_array().is_some_and(|ts| ts.iter().any(|t| t["id"] == id && f(t)))
}

#[test]
fn tasks_are_stored_broadcast_and_go_with_their_project() {
    let mut e = Env::new();
    let p = e.project();
    let mut sub = Subscriber::new(&e);
    let t = e.call("task.create", json!({ "project_id": p, "title": "Fix login", "source": "jira:SHOP-12" }));
    let id = t["id"].as_str().unwrap().to_string();
    assert_eq!((t["state"].as_str(), t["created_by"].as_str(), t["turns"].as_i64()), (Some("planned"), Some("user"), Some(0)));
    sub.wait("state", |s| has_task(s, &id, |_| true));

    let sid = create_terminal(&e, &p);
    let t = e.call("task.add_session", json!({ "id": id, "session_id": sid }));
    assert_eq!(t["sessions"], json!([sid]));
    let t = e.call("task.update", json!({ "id": id, "state": "working", "branch": "fix/login", "turns": 1 }));
    assert_eq!((t["state"].as_str(), t["branch"].as_str(), t["source"].as_str()), (Some("working"), Some("fix/login"), Some("jira:SHOP-12")));
    sub.wait("state", |s| has_task(s, &id, |t| t["state"] == "working"));
    let sub_task = e.call("task.create", json!({ "project_id": p, "title": "Tests", "parent_id": id }));
    let err = e.try_call("task.create", json!({ "project_id": p, "title": "Deeper", "parent_id": sub_task["id"] })).unwrap_err();
    assert!(err.contains("subtasks can't have subtasks"), "{err}");
    assert_eq!(e.call("task.list", json!({ "project_id": p, "state": "working" }))["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(e.call("task.get", json!({ "id": id }))["sessions"], json!([sid]));

    // Kept across a daemon restart.
    e.kill_daemon();
    e.start_daemon();
    let st = e.call("state.get", json!({}));
    assert!(has_task(&st, &id, |t| t["branch"] == "fix/login" && t["turns"] == 1));
    let t = e.call("task.remove_session", json!({ "id": id, "session_id": sid }));
    assert_eq!(t["sessions"], json!([]));

    // Deleting the project deletes its tasks, now and after a restart.
    e.call("project.delete", json!({ "id": p }));
    assert_eq!(e.call("state.get", json!({}))["tasks"], json!([]));
    e.kill_daemon();
    e.start_daemon();
    assert_eq!(e.call("state.get", json!({}))["tasks"], json!([]));
}

fn cli(e: &Env, args: &[&str]) -> (bool, String) {
    let o = bin().args(args).env("OCTOMUX_HOME", &e.home).output().unwrap();
    (o.status.success(), format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

#[test]
fn task_cli() {
    let e = Env::new();
    let p = e.project();
    let (ok, out) = cli(&e, &["task", "create", "--project", &p, "--title", "Ship it", "--description", "all of it", "--json"]);
    assert!(ok, "{out}");
    let id = serde_json::from_str::<Value>(&out).unwrap()["id"].as_str().unwrap().to_string();
    let (ok, out) = cli(&e, &["task", "create", "--project", &p, "--title", "Part one", "--parent", &id, "--source", "manual"]);
    assert!(ok && out.contains("Part one"), "{out}");
    let (_, out) = cli(&e, &["task", "list", "--project", &p]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{out}");
    assert!(lines[0].contains("planned") && lines[0].ends_with("Ship it") && lines[1].ends_with("└ Part one"), "{out}");
    let (ok, out) = cli(&e, &["task", "update", &id, "--state", "done", "--pr", "https://example.com/pr/1", "--json"]);
    assert!(ok, "{out}");
    let t: Value = serde_json::from_str(&out).unwrap();
    assert_eq!((t["state"].as_str(), t["state_manual"].as_bool(), t["pr_url"].as_str()), (Some("done"), Some(true), Some("https://example.com/pr/1")));
    let (_, out) = cli(&e, &["task", "show", &id]);
    assert!(out.contains("pr_url: https://example.com/pr/1") && out.contains("all of it"), "{out}");
    let (_, out) = cli(&e, &["task", "list", "--state", "done", "--json"]);
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap().as_array().unwrap().len(), 1, "{out}");
    let (ok, out) = cli(&e, &["task", "update", &id, "--state", "someday"]);
    assert!(!ok && out.contains("unknown state"), "{out}");
    let (ok, out) = cli(&e, &["task", "delete", &id]);
    assert!(ok && out.starts_with("deleted"), "{out}");
    assert_eq!(e.call("task.list", json!({}))["tasks"], json!([]), "subtasks go with their parent");
}

/// `octomux mcp` as an agent runs it: JSON-RPC lines on stdin and stdout.
struct Mcp {
    child: Child,
    out: BufReader<std::process::ChildStdout>,
    n: u64,
}

impl Mcp {
    fn new(e: &Env, session: &str) -> Mcp {
        let mut child = bin()
            .args(["mcp", "--session", session])
            .env("OCTOMUX_HOME", &e.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Mcp { child, out, n: 0 }
    }

    /// Calls a tool; returns (is error, text).
    fn tool(&mut self, name: &str, args: Value) -> (bool, String) {
        self.n += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": self.n, "method": "tools/call", "params": { "name": name, "arguments": args } });
        writeln!(self.child.stdin.as_mut().unwrap(), "{msg}").unwrap();
        let mut line = String::new();
        self.out.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["id"], self.n);
        (v["result"]["isError"] == true, v["result"]["content"][0]["text"].as_str().unwrap_or("").to_string())
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_task_tools_for_agents_and_the_assistant() {
    let e = Env::new();
    let p = e.project();
    let worker = plain_shell(&e, &p);
    let assistant = create_terminal(&e, &p);
    let mut agent = Mcp::new(&e, &worker);

    // An agent's tasks start planned and are marked as its own.
    let (err, text) = agent.tool("task_create", json!({ "title": "Write docs", "description": "README" }));
    assert!(!err, "{text}");
    let t: Value = serde_json::from_str(&text).unwrap();
    let me = format!("agent:{worker}");
    assert_eq!((t["state"].as_str(), t["created_by"].as_str(), t["project_id"].as_str()), (Some("planned"), Some(me.as_str()), Some(p.as_str())));
    let id = t["id"].as_str().unwrap().to_string();
    let (err, text) = agent.tool("task_create", json!({ "title": "x", "state": "done" }));
    assert!(err && text.contains("unknown argument state"), "{text}");
    let (err, text) = agent.tool("task_update", json!({ "id": id, "state": "ready_to_review" }));
    assert!(!err && text.contains("ready_to_review"), "{text}");
    let (err, text) = agent.tool("task_list", json!({}));
    assert!(!err && text.contains(&id), "{text}");
    let (err, _) = agent.tool("task_get", json!({ "id": "nope" }));
    assert!(err);

    // The assistant reaches the worker's session only through a task it owns.
    let mut asst = Mcp::new(&e, &assistant);
    let (err, text) = asst.tool("session_summary", json!({ "session_id": worker }));
    assert!(err && text.contains("isn't part of a task you own"), "{text}");
    let (err, _) = asst.tool("session_send", json!({ "session_id": worker, "text": "echo hi" }));
    assert!(err);
    e.call("task.update", json!({ "id": id, "assistant_session": assistant, "sessions": [worker] }));
    let (err, text) = asst.tool("session_summary", json!({ "session_id": worker }));
    assert!(!err, "{text}");
    let s: Value = serde_json::from_str(&text).unwrap();
    assert_eq!((s["state"].as_str(), s["tasks"].clone()), (Some("running"), json!([id])));
    assert!(s["last_activity_at"].as_u64().unwrap() > 0 && s["cwd"].as_str().is_some());
    let (err, text) = asst.tool("session_send", json!({ "session_id": worker, "text": "echo relayed-$((6*7))" }));
    assert!(!err && text == "sent", "{text}");
    e.wait_screen(&worker, "[from assistant] echo relayed-$((6*7))");
    // The worker agent is not an assistant of anything.
    let (err, _) = agent.tool("session_summary", json!({ "session_id": assistant }));
    assert!(err);

    // Starting is a request the app acts on.
    let planned = e.call("task.create", json!({ "project_id": p, "title": "Later", "assistant_session": assistant }));
    let mut sub = Subscriber::new(&e);
    let (err, text) = asst.tool("task_start", json!({ "id": planned["id"] }));
    assert!(!err && text == "requested", "{text}");
    let ev = sub.wait("task.start_requested", |_| true);
    assert_eq!(ev, json!({ "task_id": planned["id"], "project_id": p, "requested_by": format!("agent:{assistant}"), "caller_session": assistant }));
    let (err, text) = asst.tool("task_start", json!({ "id": id }));
    assert!(err && text.contains("only planned tasks"), "{text}");
}

#[test]
fn session_moves_to_another_project_keeping_its_folder() {
    let e = Env::new();
    let p1 = e.project();
    let sub = e.project_dir.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let ws = e.workspace();
    let p2 = e.call("project.create", json!({ "workspace_id": ws, "path": sub }))["id"].as_str().unwrap().to_string();
    let id = create_terminal(&e, &p1);
    let cwd = e.session(&id)["cwd"].clone();
    let r = e.call("session.set_project", json!({ "id": id, "project_id": p2 }));
    let s = e.session(&id);
    assert_eq!(s["project_id"], p2.as_str());
    assert_eq!(s["cwd"], cwd, "the folder stays");
    assert_eq!(s["state"], "running", "the process keeps running");
    let st = e.call("state.get", json!({}));
    let tabs: Vec<&Value> = st["tabs"].as_array().unwrap().iter()
        .filter(|t| t["layout"].to_string().contains(id.as_str())).collect();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0]["project_id"], p2.as_str());
    assert_eq!(tabs[0]["id"], r["tab_id"]);
    assert!(e.try_call("session.set_project", json!({ "id": id, "project_id": "nope" })).is_err());
}
