#!/usr/bin/env python3
"""Fake Claude Code for UI fixtures: writes a Claude-format transcript under $CLAUDE_CONFIG_DIR and
answers each line typed into the session with an echo (so the chat view round trip can be tested).
Never calls a model."""
import json, os, re, sys, time, uuid

args = sys.argv[1:]
sid = args[args.index("--session-id") + 1] if "--session-id" in args else (args[args.index("--resume") + 1] if "--resume" in args else str(uuid.uuid4()))
cfg = os.environ.get("CLAUDE_CONFIG_DIR", os.path.expanduser("/tmp/fake-claude"))
d = os.path.join(cfg, "projects", "-" + os.getcwd().strip("/").replace("/", "-"))
os.makedirs(d, exist_ok=True)
path = os.path.join(d, sid + ".jsonl")
resumed = os.path.exists(path)

def w(entry):
    entry.setdefault("uuid", str(uuid.uuid4()))
    entry.setdefault("timestamp", time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
    entry["sessionId"] = sid
    with open(path, "a") as f:
        f.write(json.dumps(entry) + "\n")

def status(s):
    sys.stdout.write("\x1b]7501;state=%s:app=fake-claude\x07" % s); sys.stdout.flush()

O, G, D, B, N = "\x1b[38;5;209m", "\x1b[32m", "\x1b[90m", "\x1b[1m", "\x1b[0m"
sys.stdout.write("\x1b]2;Refactor holder snapshot\x07")
print(f"{O}✻ {B}Fake Claude{N}{D}  {os.getcwd()}  session {sid[:8]}{N}\n")
if not resumed and os.environ.get("FAKE_CLAUDE_RICH") == "1":
    # Every case the chat view draws (tools/chat-fixture.py), instead of the short default conversation.
    import subprocess
    subprocess.run([sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "chat-fixture.py"), path, os.getcwd()], check=True)
    with open(path) as f:
        rows = [json.loads(l) for l in f if l.strip()]
    with open(path, "w") as f:
        for r in rows:
            r["sessionId"] = sid
            f.write(json.dumps(r) + "\n")
elif not resumed:
    w({"type": "user", "message": {"role": "user", "content": "snapshot should replay the main screen before the alt screen"}})
    w({"type": "assistant", "message": {"role": "assistant", "content": [
        {"type": "thinking", "thinking": "The holder must capture the main screen when the program switches to the alternate screen, then replay it first on attach."},
        {"type": "text", "text": "I'll look at how the holder builds its snapshot."},
        {"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": os.path.join(os.getcwd(), "core/crates/octomux/src/holder.rs")}}]}})
    w({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "pub fn snapshot_bytes(...) {\n    // replay history, then the screen\n}"}]}})
    w({"type": "assistant", "message": {"role": "assistant", "content": [
        {"type": "tool_use", "id": "t2", "name": "Edit", "input": {"file_path": os.path.join(os.getcwd(), "core/crates/octomux/src/holder.rs")}}]}})
    w({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t2", "content": "Updated with 18 additions and 4 removals"}]}})
    w({"type": "assistant", "message": {"role": "assistant", "content": [
        {"type": "tool_use", "id": "t3", "name": "Bash", "input": {"command": "cargo test -p octomux", "description": "Run tests"}}]}})
    w({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t3", "content": "test result: ok. 26 passed; 0 failed"}]}})
    w({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text":
        "Done. The holder now **captures the main screen** right before the alternate screen is entered and replays it first, so reattaching while `vim` runs keeps your shell history.\n\nTests: `cargo test -p octomux` — 26 passed."}]}})
print(f"{G}⏺{N} Done. The holder now captures the main screen before the alt screen.\n")
print(f"{D}(type a message; this fake echoes it){N}")
status("blocked" if os.environ.get("FAKE_CLAUDE_PENDING") == "1" and not resumed else "done")

import select, termios, tty
fd = sys.stdin.fileno()

def read_line():
    buf = b""
    while True:
        b = os.read(fd, 1024)
        if not b:
            return None
        buf += b
        if b"\n" in buf or b"\r" in buf:
            return buf.decode(errors="ignore")

def read_key():
    b = os.read(fd, 1)
    if b == b"\x1b":
        if select.select([fd], [], [], 0.05)[0]:
            return "\x1b" + os.read(fd, 2).decode(errors="ignore")
        return "ESC"
    return b.decode(errors="ignore")

def ask_permission(target):
    """A message with "edit" in it: the agent asks to edit a file, as Claude's permission menu (arrows, Enter, Esc)."""
    tid = "perm-" + uuid.uuid4().hex[:8]
    w({"type": "assistant", "message": {"role": "assistant", "content": [
        {"type": "text", "text": "I'll update the pairing window."},
        {"type": "tool_use", "id": tid, "name": "Edit", "input": {"file_path": target, "old_string": "// TODO pairing",
            "new_string": "pub struct PairingWindow {\n    token: [u8; 16],\n    expires: Instant,\n}"}}]}})
    options = ["Yes", "Yes, allow all edits during this session (shift+tab)", "No, and tell Claude what to do differently (esc)"]
    sel = 0
    def draw():
        sys.stdout.write("\x1b[2K\r")
        print(f"{O}⏺ Update{N}({target})\n\n Do you want to make this edit to {os.path.basename(target)}?")
        for i, o in enumerate(options):
            print(f" {B}❯ {i + 1}. {o}{N}" if i == sel else f"   {i + 1}. {o}")
        sys.stdout.flush()
    draw()
    sys.stdout.write("\x1b]7501;state=blocked:kind=permission:app=fake-claude\x07"); sys.stdout.flush()
    old = termios.tcgetattr(fd)
    tty.setcbreak(fd)
    try:
        while True:
            k = read_key()
            if k in ("\x1b[B", "\x1b[A"):
                sel = min(sel + 1, 2) if k == "\x1b[B" else max(sel - 1, 0)
                sys.stdout.write("\x1b[3A")
                for i, o in enumerate(options):
                    sys.stdout.write("\x1b[2K" + (f" {B}❯ {i + 1}. {o}{N}" if i == sel else f"   {i + 1}. {o}") + "\n")
                sys.stdout.flush()
            elif k in ("\r", "\n"): break
            elif k == "ESC": sel = 2; break
            elif k in ("1", "2", "3"): sel = int(k) - 1; break
    finally:
        termios.tcsetattr(fd, termios.TCSADRAIN, old)
    status("working")
    if sel < 2:
        w({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tid, "content": "Updated " + target + " with 4 additions and 1 removal"}]}})
        time.sleep(0.4)
        reply = "Done: the pairing window is in place (" + ("allowed for this session" if sel == 1 else "approved") + ")."
    else:
        w({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tid, "is_error": True,
            "content": "The user doesn't want to proceed with this tool use. The tool use was rejected."}]}})
        reply = "Understood, I left the file as it was."
    w({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": reply}]}})
    print(f"{G}⏺{N} {reply}")
    status("done")

def command(text):
    """A slash command, written down as Claude does: /compact leaves a boundary and its summary first, then the
    command line and what it printed (with the colors and a hook's line Claude keeps)."""
    name, _, args = text.partition(" ")
    if name == "/compact":
        status("working")
        time.sleep(1.5)
        w({"type": "system", "subtype": "compact_boundary", "content": None,
           "compactMetadata": {"trigger": "manual", "preTokens": 779389, "postTokens": 26303}})
        w({"type": "user", "isCompactSummary": True, "isVisibleInTranscriptOnly": True, "message": {"role": "user", "content":
           "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n"
           "Summary:\n1. **Primary Request and Intent**\n   The user asked to refactor the holder snapshot so reattaching keeps the shell history.\n"
           "2. **Pending Tasks**\n   - Run the tests again."}})
        out = "\x1b[2mCompacted (ctrl+o to see full summary)\x1b[22m\n\x1b[2mPostCompact [sh hook.sh] completed successfully: {}\x1b[22m"
    else:
        out = "Context Usage · fake-claude · 42k/200k tokens (21%)"
    w({"type": "user", "isMeta": True, "message": {"role": "user", "content": "<local-command-caveat>The command below was run directly.</local-command-caveat>"}})
    w({"type": "user", "message": {"role": "user", "content": f"<command-name>{name}</command-name>\n            <command-message>{name[1:]}</command-message>\n            <command-args>{args}</command-args>"}})
    w({"type": "user", "message": {"role": "user", "content": f"<local-command-stdout>{out}</local-command-stdout>"}})
    print(f"{D}{out}{N}")
    status("done")

def handle(text):
    if text.startswith("/"):
        command(text)
        return
    # As Claude: it says it works a moment before the message is in its transcript.
    status("working")
    time.sleep(2.5)
    w({"type": "user", "message": {"role": "user", "content": text}})
    time.sleep(0.6)
    if "edit" in text.lower():
        ask_permission(os.path.join(os.getcwd(), "src/pair.rs"))
        return
    m = re.search(r"run (\d+) steps", text.lower())
    if m:
        # Commands one after another, a second apart (the chat's last row grows while you type).
        taken = []
        n = int(m.group(1))
        for i in range(n):
            # A message typed meanwhile: taken into this turn, as Claude does (an attachment, not a user line),
            # at its last step (Claude takes it between tool calls; till then the phone shows it queued).
            if i == n - 1 and select.select([fd], [], [], 0)[0]:
                line = read_line() or ""
                t = re.sub(r"\x1b\[20[01]~", "", line).strip()
                if t:
                    w({"type": "attachment", "attachment": {"type": "queued_command", "prompt": t, "commandMode": "prompt", "humanTurn": True}})
                    taken.append(t)
            tid = "step-" + uuid.uuid4().hex[:8]
            w({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "tool_use", "id": tid, "name": "Bash", "input": {"command": f"echo step {i + 1}"}}]}})
            time.sleep(0.5)
            w({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": tid, "content": f"step {i + 1}"}]}})
            print(f"{G}⏺{N} Bash(echo step {i + 1})")
            time.sleep(0.5)
    reply = f"Echo from the fake agent: **{text}**"
    w({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": reply}]}})
    print(f"{G}⏺{N} {reply}")
    status("done")

# A first message on the command line (as Claude takes it): the last argument, after a flag's value.
if len(args) >= 2 and not args[-1].startswith("-") and not args[-2].startswith("-") and not resumed:
    handle(args[-1])

while True:
    line = read_line()
    if line is None:
        break
    text = re.sub(r"\x1b\[20[01]~", "", line).strip()
    if text:
        handle(text)
