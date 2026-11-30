<p align="center">
  <img src="docs/assets/icon.png" alt="Octomux" width="112" />
</p>

<h1 align="center">Octomux</h1>

<p align="center">
  <b>A native macOS home for your terminals and coding agents.</b><br/>
  Sessions live in a background daemon — quit the app, crash, or reboot, and your work is still there.
</p>

<p align="center">
  <a href="https://github.com/anilsenay/octomux/releases/latest"><b>Download</b></a> · <a href="docs/GUIDE.md">Guide</a> · <a href="#supported-agents">Agents</a> · <a href="docs/DEVELOPMENT.md">Build from source</a> · <a href="CONTRIBUTING.md">Contributing</a>
</p>

<p align="center">
  <img src="docs/assets/screenshot-dark.png" alt="Octomux in dark mode: projects and agents on the left, a Claude Code session in the middle, Changes and History on the right" width="900" />
</p>

---

- **Sessions that outlive the app.** Every terminal runs in its own holder process under a launchd daemon. Close the
  window, quit, update, or crash — reopen and you are exactly where you were. After a reboot, Claude Code,
  Codex and Antigravity sessions come back and continue the same conversation.
- **Know which agent needs you.** Each agent is marked *working*, *needs input* or *done* in the sidebar, the tab
  and the menu bar. Notifications take you straight to the right pane; ⌘⇧U jumps to the next one waiting.
- **Built for parallel agents.** Workspaces and projects, tabs, splits, a dock, and one-click git worktrees so
  several agents can work on the same repo without stepping on each other.
- **Git without leaving the window.** The right panel follows the focused session: changed files, commit &
  push, history with diffs, and a file tree with a code viewer.
- **Your agents, unwrapped.** Claude Code, Codex, Antigravity and any other CLI agent run as themselves, with your
  own config and login. Octomux owns the terminal, not the agent. Optional chat view for Claude, Codex and
  Antigravity sessions.
- **Your agents, in your pocket.** Octomux for iPhone pairs with your Mac by QR code: see which agent needs you,
  read its chat, answer a permission prompt (even from the lock screen), review changes and start new sessions.
  Live Activity, widgets and Apple Watch too. [More below.](#iphone)
- **Usage at a glance.** 5-hour and weekly limits for Claude, Codex and Antigravity in the status bar.
- **Remote hosts.** Run the daemon on a Linux box over SSH and keep its sessions next to your local ones.
- **Fast and native.** Swift + AppKit, GPU-rendered terminals by [libghostty](https://github.com/ghostty-org/ghostty),
  a small Rust daemon. No Electron.
- **Make it yours.** Theme presets, light and dark, animated pixel-art scenes behind your terminals (the octopus
  ones are the house favorites), rebindable shortcuts and a ⌘K command palette.

## Themes and scenes

Plain dark and light, three theme presets, or one of more than twenty animated pixel-art scenes that show
through translucent terminals. Pick them in Settings → Appearance or with ⌘K "Theme".

<p align="center">
  <img src="docs/assets/scenes.gif" alt="Switching between scenes: Octo Deep, Kraken, Midnight Coral, Aurora, Sakura Night, Tide Pool, Lavender" width="880" />
</p>

<p align="center">
  <img src="docs/assets/dark-light.png" alt="The default theme without a scene, dark on the left and light on the right" width="880" />
</p>

## iPhone

<p align="center">
  <img src="docs/assets/iphone.png" alt="Octomux for iPhone: Home with two agents waiting, an agent asking to edit a file with Allow, Always and Deny, and the session's changes" width="760" />
</p>

Octomux for iPhone is a remote control for the Mac you're working on. It talks to your Mac directly, over your
network or a VPN such as Tailscale: no account, no server holding your sessions.

- **Who needs you**: agents waiting, working and done across workspaces, with your usage limits.
- **Answer from anywhere**: the agent's question or the command it wants to run, with Allow / Always / Deny, in
  the app or right on the notification. Not while you're at your Mac, unless you want it.
- **Chat, changes, terminal**: read a session as a chat, send it a message (with screenshots), see its changes
  and diffs, or open its real terminal.
- **Start sessions**: pick a workspace, project and agent, or share a link, text or images to Octomux.
- **On your lock screen and wrist**: a Live Activity, home and lock screen widgets, and an Apple Watch app.

Get the iPhone app from the [TestFlight beta](https://testflight.apple.com/join/M7g8QgQ9) (needs Octomux 0.7.4 or later on the Mac). To pair: Settings → Mobile → **Show Code** on the Mac, scan it with the
phone, check the four emoji match and **Allow** the phone on the Mac. See [the guide](docs/GUIDE.md#iphone) for
the details.

## Install

1. Download **Octomux.dmg** from the [latest release](https://github.com/anilsenay/octomux/releases/latest).
2. Open it and drag **Octomux** into **Applications**.
3. Open Octomux. It installs its background service (a launchd agent) on first launch and asks for
   notification permission.

Or with Homebrew:

```sh
brew install --cask anilsenay/tap/octomux
```

macOS 14 or later, Apple Silicon or Intel. Signed and notarized, so it opens without a Gatekeeper prompt. If you open it
straight from the disk image or Downloads, Octomux offers to move itself to Applications first (its background
service needs a fixed place).

Octomux updates itself: when a new version is out, a small card in the corner offers to install it, and your
sessions keep running through the update.

## Supported agents

Any CLI agent runs in Octomux, since it is just a terminal. Some get more:

| Agent | Keeps running when the app quits | Working / needs-input status | Resume after reboot | Usage limits | Chat view |
|---|:-:|:-:|:-:|:-:|:-:|
| Claude Code | ✓ | ✓ | ✓ | ✓ | ✓ |
| Codex | ✓ | ✓ (0.164+) | ✓ | ✓ | ✓ |
| Antigravity (`agy`) | ✓ | ✓ | ✓ | ✓ | ✓ |
| Gemini, Amp, OpenCode, Cursor, Kiro, Copilot, your own | ✓ | — | — | — | — |

Installed agents are detected in Settings → Agents, including shell aliases (a second Claude account, say).
Want deeper support for another agent?
[Open an agent request](https://github.com/anilsenay/octomux/issues/new?template=agent_request.yml).

## Getting started

- **Add a project:** ⌘⇧O and pick a folder.
- **Start an agent:** the agent buttons next to **+** at the bottom of the sidebar, or ⌘⇧T for the first pinned one.
  Installed CLIs are listed in Settings → Agents.
- **New terminal / split:** ⌘T, ⌘D (right), ⌘⇧D (down).
- **Find anything:** ⌘K opens the command palette (sessions, projects, commands, themes, settings).

The [guide](docs/GUIDE.md) covers worktrees, the right panel, the chat view, usage limits, remote hosts,
keyboard shortcuts and uninstalling.

## How it works

```
Octomux.app (Swift, AppKit + SwiftUI)
  ├─ each pane = a libghostty surface attached to a session
  └─ control connection ──▶ octomux daemon (Rust, launchd agent)
                               ├─ SQLite catalog: workspaces, projects, tabs, sessions, agents, settings
                               ├─ agent hooks → activity, notifications, usage
                               └─ one `octomux holder` per session (PTY + headless terminal state)
                                    └─ survives app quits, daemon restarts and updates
```

## Privacy

Octomux is local-first: no account, no analytics, no telemetry. Your sessions, projects and settings live in a
SQLite database in `~/Library/Application Support/Octomux/`. Octomux itself only goes online to check for
updates (a plain download of the update feed, no system profile) and when you import a scene from a URL. Your agents talk to
their own providers exactly as they would in any other terminal.

With phone connections on (off by default), the Mac talks to your paired iPhone over TLS with a certificate pinned
at pairing. Notifications are encrypted for your phone before they leave the Mac and pass through a small relay
to Apple; the Live Activity on the lock screen carries only counts unless you turn titles on. See
[octomux.dev/privacy](https://octomux.dev/privacy).

## Build from source

You need Xcode (with the Metal toolchain), Rust stable and Zig 0.17.

```sh
git clone https://github.com/anilsenay/octomux && cd octomux
tools/build-ghostty.sh        # libghostty at the pinned commit, once
tools/build-app.sh            # → build/Octomux.app
open build/Octomux.app
```

Tests, the debug harness, the UI fixture and the release process are in [docs/DEVELOPMENT.md](docs/DEVELOPMENT.md).

## Contributing

Bug reports and ideas are very welcome. Please read [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request.

## Thanks

Octomux stands on [Ghostty](https://github.com/ghostty-org/ghostty) (terminal engine),
[Sparkle](https://sparkle-project.org) (updates), [CodeMirror](https://codemirror.net) (code viewer) and
[Simple Icons](https://simpleicons.org) (agent marks). See [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## License

Octomux is released under the [MIT License](LICENSE).
