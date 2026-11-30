# Octomux guide

## Workspaces, projects and sessions

- A **workspace** groups projects (Personal, Work, a client). ⌃1…⌃9, ⌃⌘← ⌃⌘→ or a two-finger swipe over the
  sidebar switches between them; each has its own color.
- A **project** is a folder. Its sessions (agents and terminals) are listed under it in the sidebar.
- Sessions run in the background daemon, one holder process each. Quitting or updating the app, or a daemon
  restart, doesn't stop them. After a reboot, agents come back with `--resume` (same conversation); plain
  terminals come back as a fresh shell in the same directory.
- The **Agents** section at the bottom of the sidebar lists every agent across workspaces by state: needs input,
  working, done.

## Agents

Settings → Agents lists the agent CLIs installed on this Mac (Claude Code, Codex and others) and lets you add
your own (any command, e.g. an alias that uses another account). Pinned agents get a button next to **+**.
Editing an agent sets its start options from lists: model, effort and permission mode for Claude Code; model,
effort, approvals and sandbox for Codex. They are written as flags into the agent's Arguments, and a new chat's
own choices go on top.

Settings → Sessions lists what runs right now with the CPU and memory of each session's processes (the shell
or agent and everything it started), with Open and Stop. "Stop idle agents" (off by default) stops an agent
that finished its turn, has nothing running in the background and showed no output for the chosen time;
Resume continues the conversation. Terminals are never stopped for being idle.

"Close stopped agent tabs" (off by default) closes an agent tab that has been stopped that long; pinned tabs stay
and the conversation is still in the Sessions panel to resume.

Settings → Advanced → Agent events lists the last hooks, agents' own status reports and state changes (no
prompt text), for when an agent shows the wrong state; a tab's right-click → Show Agent Events filters it to
that tab. Settings → Advanced → Save diagnostics writes a zip for bug reports: versions, the daemon's state, settings,
terminal.conf and the end of the logs, with tokens, keys, passwords and email addresses removed.

Settings → MCP lists the MCP servers your agents start with, read from their own config files (Claude Code's
`.claude.json` and each project's `.mcp.json`, Codex's `config.toml`), per agent config: for all projects or
one, whether a shared `.mcp.json` server is approved, and which are turned off. Check runs `claude mcp list` to
see which servers connect; Remove runs the agent's own `mcp remove`. Add servers with `claude mcp add` or
`codex mcp add`. Values of environment variables and headers are not shown.

Settings → General → Open in picks the apps in every Open in menu, their order, the default one (⌘O and the top
bar's button), and any other app you add.

Octomux doesn't wrap the agent: it runs your CLI with your config and login. For Claude Code it passes its
hooks and status line with `--settings` (your `~/.claude/settings.json` is left alone) to know when an agent is
working, waiting for input, or done.

Codex needs nothing set up: from version 0.164 on it reports its own state to the terminal (working, waiting
for your approval, done), and Octomux reads it, also when you type `codex` in a terminal tab. Octomux finds the
conversation from the file Codex keeps open, so the tab shows its name, the chat view follows it, and a restored
tab reopens it with `codex resume`. Older Codex versions show working and done only; Settings → Agents shows
which version you have.

## Notifications and the menu bar

When an agent finishes or needs input, you get a macOS notification; clicking it focuses that pane. The bell in
the top bar keeps the recent ones, and ⌘⇧U jumps to the next session waiting for input. The menu bar icon
animates while agents work, shows a dot for unread notifications, and opens a panel of recent activity.
Settings → Notifications shows whether macOS allows Octomux's notifications, sends a test one, and picks a sound
for each kind (agent finished, needs input, error, commands and programs); Settings → Appearance → Icons sets the
menu bar icon (color, monochrome or hidden). A workspace can override notification and appearance settings: pick
Workspace at the top of those pages.

## Worktrees and the right panel

Project right-click → **New Worktree…** creates a branch in `<parent>/<repo>.worktrees/<branch>` and opens it
with an agent or a terminal. Worktrees show under their project (right-click to open, reveal or remove).

The New Worktree window takes an optional task for the agent it opens. Its branch name can come from a pattern
(Settings → Projects → Branch name: `{user}`, `{date}`, `{project}`, `{n}`), or ✨ names it from the task with
the commit-message agent.

Settings → Projects (or a project's right-click → Project Settings…) holds a project's name, color and icon,
where its worktrees go (any folder, as `<folder>/<repo>/<branch>`, for one project or all), and two scripts: a
setup script that runs in the dock right after a worktree is created (install dependencies, copy `.env`) and a
teardown script that runs before one is removed. Both get `OCTOMUX_PROJECT_PATH`, `OCTOMUX_WORKTREE` and
`OCTOMUX_BRANCH`. Removing a worktree can delete its branch too; a branch that isn't merged asks first.

⌘⌥B opens the right panel, which follows the focused session's folder:

- **Files**: tree, filter, preview, Open in.
- **Changes**: changed files with diffs, commit all / commit & push. **History** sits at the bottom of Changes:
  collapsed it is a header; open it shows commits and their diffs (drag its top edge to resize).
- **Sessions**: the project's sessions.

## Chat view (Claude and Codex)

⌘⇧C (or the speech-bubble button in the top bar) shows a Claude or Codex session as a chat: its own transcript, live,
with tool calls as cards. What you type there goes into the same session, as if typed in the terminal.
Permission prompts and menus are answered in the terminal (the chat offers a one-click switch). Turn it off in
Settings → Features.

## Usage limits

Claude sessions started by Octomux get a status line command (`octomux statusline`, injected with `--settings`
like the hooks). It reports the 5-hour and weekly limits to the daemon at most every 15 s and then runs **your
own** `statusLine` command with the same input, so your status line is unchanged. Codex limits are read from
its rollout files while a Codex session runs. The status bar shows the focused agent's profile plus profiles
marked "Always show". The meters show what is used or what is left (Used / Left in their popover, or
Settings → Agents → Usage limits).

## Remote hosts

1. Build `octomux` for the server: `rustup target add x86_64-unknown-linux-gnu && tools/build-linux.sh x86_64`
   (or `aarch64`; needs `zig`). Copy `core/target/<arch>-unknown-linux-gnu/release/octomux` to the server,
   e.g. `~/.local/bin/octomux`.
2. Settings → Hosts → Add host: an SSH destination (`user@box` or a `Host` from `~/.ssh/config`; key or agent
   auth, no prompts) and the path of `octomux` there. **Test**, then **Connect**, or pick it in the workspace menu.
3. The daemon on the server starts on first use and keeps sessions running after you disconnect (run
   `octomux daemon` under systemd if it should survive server reboots).

With Settings → Features → "Hosts side by side", hosts marked "Show here" appear next to this Mac's projects.
SSH hosts share one connection per host (OpenSSH `ControlMaster`, socket in `/tmp/octomux-ssh-<uid>/`, kept
10 minutes after last use) unless your ssh options set `ControlMaster` / `ControlPath` themselves. Custom
command hosts take any prefix that reaches the other side, e.g. `docker exec -i <container>`.

## iPhone

Octomux for iPhone ([TestFlight beta](https://testflight.apple.com/join/M7g8QgQ9)) is a remote control for this Mac: which agent needs you, answering it,
its chat or its real terminal, new sessions and changes. It also brings a Live Activity, home and lock screen
widgets, an Apple Watch app and a Share extension (a link, text or images start a session).

1. Settings → Mobile → **Show Code**. This turns phone connections on: the daemon listens on port 47821 (TLS) on
   your network.
2. In the iPhone app scan the code, check that it shows the same four emoji as the Mac, and pair.
3. Back on the Mac, Settings → Mobile asks whether that phone may connect (it comes to the front if Settings is
   closed): **Allow** it if it is your phone and shows the same emoji. Holding the code alone isn't enough, so a code
   seen on a shared screen can't be used by someone else.

The phone reaches the Mac directly: on the same Wi-Fi, or anywhere when both are on the same VPN (Tailscale's
address is in the code too). The code works once, for 10 minutes; the phone accepts no other certificate than
the one in it. **Revoke** cuts a phone off at once. Phones see your workspaces, sessions, transcripts and the
uncommitted changes of a session's folder, can type into sessions and start new ones; profiles go out without
their command, arguments or environment. Notifications (needs input, finished, error) are sealed for the phone
before they leave the Mac; the push service only passes them on to Apple. Pairings and failed attempts are logged
in `mobile/audit.log` in the data folder.

If the Mac's address changes (another network, a new VPN), the phone tries every address it knows at once and
then looks for the Mac on the local network (Bonjour); the Mac also tells the phone its current addresses each
time it connects. iOS asks once for Local Network access; without it the phone can only use a VPN address.

Settings → Mobile also chooses what reaches the phone:

- **Needs input**, **Finished** and **Error** notifications. A needs-input notification shows what the agent wants
  (its question, the command or the edit) and can be answered from the lock screen.
- **Not while I'm at this Mac** (on by default): while you're using the Mac (input in the last two minutes, screen
  unlocked), a waiting agent's notification waits until you step away and is dropped if you answer first;
  finished turns and errors aren't sent.
- **Usage limits**: once when an agent's 5-hour or weekly limit passes 90%, and once when it has reset.

The Live Activity and widgets are updated by the Mac while the app is closed. The Live Activity's content can't be
encrypted for the phone, so it carries counts only; the phone's Settings → Lock Screen can add session titles.

The phone draws a terminal at the session's own size and never resizes it; your Mac's pane stays as it is.

## Appearance

Settings → Appearance → Interface size makes the window's text and rows 90–120% (this Mac; terminal text has
its own size).

Settings → Appearance (or ⌘K "Theme"): theme presets (**Ink**, **Grid**, **Glass**), Dark / Light / System, and
**scenes**: animated pixel-art backdrops (Octo Deep, Kraken, Tide Pool and more) that can show through
translucent terminals. You can make your own scene from a JSON file. Terminal colors follow the theme
(`theme.conf`, loaded after your `terminal.conf`); turn off "Use theme colors in the terminal" to use your own.

## Terminal

Settings → Terminal sets the font (any installed monospaced font, or the built-in JetBrains Mono), its size, line
height, the cursor style and blink, and how many lines of scrollback a terminal keeps. Terminals change as you
pick. These controls write single lines of `terminal.conf`; the editor under them shows the whole file, for
anything else Ghostty's config syntax offers. *Import from Ghostty* copies your Ghostty font and colors.

Closing a tab or pane asks first when something in it is still running: an agent that is working or waiting for
you, or a program other than the shell in a terminal (a dev server, vim, a build). Turn this off with "Ask before
closing a running program" or "Don't ask again" in the question.

![The Kraken scene behind translucent terminals](assets/scene-kraken.png)

## Prompts

Settings → Prompts keeps prompts you send often, for every project, a workspace's projects or one project. Pick
one from the prompt button (text bubble) in a new chat or the quick composer, or type its name in ⌘K (it opens
a new chat with it); the text goes into the message box, where you can still change it. `{project}`, `{path}`,
`{branch}`, `{clipboard}` and `{date}` are filled in when you pick it.

A prompt marked "Also in the Changes panel" shows in the Changes panel's Ask Agent menu (the stacked-sparkles
button) and in a changed file's right-click menu, where `{file}` is that file and `{base}` the branch Changes
compares with. It goes to the focused agent when that one works in the same folder and is free, else to a new
agent session.

**✨ commit messages.** The sparkles in the Changes panel's message box write a commit message from the staged
changes (or all of them): Octomux runs your agent CLI once in the background (`claude -p` or `codex exec`, no
tools, nothing saved, hooks and MCP servers off) with the diff and the repository's recent commit subjects, and
puts the answer in the box for you to edit. Settings → Projects picks the agent and model (Claude: Haiku by
default) and a style ("Conventional Commits", …) for all projects or one. The diff goes to that agent's provider
like any prompt, and each message uses a little of your plan (Codex more than Claude Haiku).

**Pull requests.** Changes panel ▾ → Create Pull Request… (or ⌘K) asks for the base branch, a title and a
description; ✨ writes both from the branch's commits and diff with the same agent as commit messages
(Settings → Projects → Pull request style adds instructions). Create pushes the branch and runs
`gh pr create`; without `gh` (or on another host) GitHub's compare page opens with both filled in.

## Quick composer

A small window over any app: pick a project and an agent, type what to do, and press Return; the session starts
in Octomux while you stay where you were, and its notification tells you when it needs you. ⌘Return also brings
Octomux forward on it, Shift-Return adds a line, Esc closes. Give it a shortcut that works everywhere in
Settings → Keyboard → Anywhere (none by default); it is also in the File menu and the menu bar icon's
right-click menu.

## Keyboard

| | |
|---|---|
| ⌘T / ⌘⇧T | New terminal tab / new tab with the first pinned agent |
| ⌘D / ⌘⇧D | Split right / down |
| ⌘W | Close pane |
| ⌘⌥ arrows | Move focus between panes |
| ⌘1…⌘9, ⌘⇧[ ⌘⇧] | Tabs |
| ⌃1…⌃9, ⌃⌘← ⌃⌘→, two-finger swipe on the sidebar | Workspaces |
| ⌘⇧U | Next session waiting for input |
| ⌘. | Stop session |
| ⌘B, ⌘O, ⌘⇧O, ⌘, | Sidebar, open project in default app, add project, settings |
| ⌘K | Command palette |
| ⌘J, ⌘⌥B, ⌘⇧C | Dock, right panel, chat view |

Every menu shortcut can be changed in Settings → Keyboard (click a shortcut, press the new keys; Delete unbinds).
*Find by Keys* shows what a key combination does, the "Acts on" column says what each command works on, and
*Reset All Shortcuts* goes back to the defaults.

## Command line

The `octomux` CLI is inside the app: `/Applications/Octomux.app/Contents/Resources/bin/octomux`.

```sh
octomux status                       # is the daemon running?
octomux attach <session>             # attach any terminal to a session
octomux ctl state.get                # the whole catalog as JSON
```

## Known limitations

- Scrollback replayed on attach is capped at 3000 lines per session.
- Notifications are posted by the app: while it is fully quit, sessions keep running but nothing is shown.
- Plain terminal sessions come back after a reboot as a fresh shell; only agents resume their conversation.

## Uninstall

Installed with Homebrew: `brew uninstall --zap --cask octomux` stops the sessions and removes the app, its
background service and all Octomux data. Otherwise:

```sh
/Applications/Octomux.app/Contents/Resources/bin/octomux uninstall-agent   # removes the launchd agent
pkill -f 'Octomux.app/Contents/Resources/bin/octomux'                       # stops the daemon and all sessions
rm -rf ~/Library/Application\ Support/Octomux                                # all Octomux data
defaults delete dev.octomux.app                                              # window and UI state
```

Then move Octomux.app to the Trash.
