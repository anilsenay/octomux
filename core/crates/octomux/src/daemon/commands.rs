//! Slash commands an agent understands, for the phone's `/` list: built-ins, and for Claude the user's and the
//! project's commands and skills and enabled plugins'; for Codex its saved prompts. Read from files only (names
//! and descriptions), as the Mac app's chat does (`SlashCommands` in ChatCompletion.swift).

use octomux_proto::control::AgentKind;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Command {
    pub name: String,
    pub detail: String,
    /// "built-in", "user", "project", "skill", "prompt" or a plugin's name.
    pub kind: String,
    /// It opens a menu or a picker in the agent's terminal: from the phone it's typed there, not sent.
    pub terminal: bool,
}

fn builtin(list: &[(&str, &str, bool)]) -> Vec<Command> {
    list.iter().map(|(n, d, t)| Command { name: (*n).into(), detail: (*d).into(), kind: "built-in".into(), terminal: *t }).collect()
}

const CLAUDE: &[(&str, &str, bool)] = &[
    ("compact", "Summarize the conversation to free context", false),
    ("clear", "Start over with an empty conversation", false),
    ("context", "Show what fills the context", false),
    ("cost", "Token usage and cost", false),
    ("todos", "Current todo list", false),
    ("init", "Write a CLAUDE.md for this project", false),
    ("review", "Review a pull request", false),
    ("model", "Switch the model", true),
    ("usage", "Plan usage limits", true),
    ("resume", "Open an earlier conversation", true),
    ("rewind", "Go back to an earlier point", true),
    ("memory", "Edit memory files", true),
    ("permissions", "Allow or deny tools", true),
    ("mcp", "MCP servers", true),
    ("agents", "Subagents", true),
    ("hooks", "Hooks", true),
    ("config", "Settings", true),
    ("export", "Export the conversation", true),
    ("add-dir", "Add a working directory", true),
    ("doctor", "Check the installation", true),
    ("help", "All commands", true),
];

const CODEX: &[(&str, &str, bool)] = &[
    ("compact", "Summarize the conversation to free context", false),
    ("new", "Start a new chat", false),
    ("review", "Review the current changes", false),
    ("diff", "Show the git diff", false),
    ("status", "Session settings and token usage", false),
    ("init", "Write an AGENTS.md", false),
    ("mcp", "MCP tools", false),
    ("model", "Choose the model and reasoning effort", true),
    ("approvals", "Choose what Codex may do without asking", true),
    ("mention", "Mention a file", true),
];

/// agy's (Antigravity CLI 1.5) own commands, as its `/` menu lists them; its built-in skills that read as commands
/// (/plan, /goal…) with them.
const ANTIGRAVITY: &[(&str, &str, bool)] = &[
    ("compact", "Summarize the conversation to free context", false),
    ("clear", "Start a new conversation", false),
    ("plan", "Plan carefully before executing a task", false),
    ("goal", "Run until the goal is completely finished", false),
    ("btw", "Ask a side question without interrupting the task", false),
    ("grill-me", "Interview me to align on a plan", false),
    ("schedule", "Run an instruction on a schedule or a timer", false),
    ("browser", "A browser agent for web tasks", false),
    ("teamwork", "A team of agents for a large project", false),
    ("swarm", "Several agents in parallel on one task", false),
    ("learn", "Capture reusable skills or rules", false),
    ("rename", "Rename the conversation", false),
    ("context", "Show what fills the context", true),
    ("diff", "Uncommitted changes and per-turn diffs", true),
    ("model", "Switch the model", true),
    ("effort", "Set the reasoning effort", true),
    ("usage", "Model quota usage", true),
    ("resume", "Open an earlier conversation", true),
    ("rewind", "Go back to an earlier message", true),
    ("fork", "Branch the conversation here", true),
    ("permissions", "Allow or deny tools", true),
    ("mcp", "MCP servers", true),
    ("skills", "Available skills", true),
    ("agents", "Custom agents", true),
    ("tasks", "Background tasks", true),
    ("hooks", "Hooks", true),
    ("config", "Settings", true),
    ("add-dir", "Add a directory to the workspace", true),
    ("help", "All commands", true),
];

/// The agent's config folder: the profile's `CLAUDE_CONFIG_DIR` / `CODEX_HOME`, else the default (agy's is fixed).
pub fn config_dir(kind: AgentKind, env: &BTreeMap<String, String>, home: &Path) -> PathBuf {
    let expand = |s: &str| if let Some(rest) = s.strip_prefix("~/") { home.join(rest) } else { PathBuf::from(s) };
    match kind {
        AgentKind::Codex => env.get("CODEX_HOME").map(|s| expand(s)).unwrap_or_else(|| home.join(".codex")),
        AgentKind::Antigravity => home.join(".gemini/antigravity-cli"),
        _ => env.get("CLAUDE_CONFIG_DIR").map(|s| expand(s)).unwrap_or_else(|| home.join(".claude")),
    }
}

pub fn list(kind: AgentKind, config: &Path, home: &Path, project: Option<&Path>) -> Vec<Command> {
    let mut out = match kind {
        AgentKind::Codex => {
            let mut v = builtin(CODEX);
            for (name, detail) in md_files(&config.join("prompts"), false) {
                v.push(Command { name: format!("prompts:{name}"), detail, kind: "prompt".into(), terminal: false });
            }
            v
        }
        AgentKind::Claude => {
            let mut v = builtin(CLAUDE);
            let mut dirs = vec![(config.to_path_buf(), "user")];
            if let Some(p) = project {
                dirs.push((p.join(".claude"), "project"));
            }
            for (d, scope) in dirs {
                for (name, detail) in md_files(&d.join("commands"), true) {
                    v.push(Command { name, detail, kind: scope.into(), terminal: false });
                }
                for (name, detail) in skills(&d.join("skills")) {
                    v.push(Command { name, detail, kind: "skill".into(), terminal: false });
                }
            }
            v.extend(plugins(config));
            v
        }
        // agy: its own skills, the ones shared with other agents (`~/.agents`), Claude's, and the project's.
        AgentKind::Antigravity => {
            let mut v = builtin(ANTIGRAVITY);
            let mut dirs = vec![config.join("skills"), home.join(".agents/skills"), home.join(".claude/skills")];
            if let Some(p) = project {
                dirs.push(p.join(".agents/skills"));
            }
            for d in dirs {
                for (name, detail) in skills(&d) {
                    v.push(Command { name, detail, kind: "skill".into(), terminal: false });
                }
            }
            v
        }
        _ => Vec::new(),
    };
    // A later source wins over a built-in of the same name (a custom /review), keeping the first position.
    let mut merged: Vec<Command> = Vec::new();
    for c in out.drain(..) {
        if let Some(i) = merged.iter().position(|m| m.name == c.name) { merged[i] = c } else { merged.push(c) }
    }
    merged
}

/// `name` (subfolders joined with `:`) and the description of each `.md` file.
fn md_files(dir: &Path, recursive: bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    fn walk(base: &Path, dir: &Path, recursive: bool, out: &mut Vec<(String, String)>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || out.len() > 400 {
                continue;
            }
            if p.is_dir() {
                if recursive {
                    walk(base, &p, recursive, out);
                }
            } else if let Some(stem) = name.strip_suffix(".md") {
                let rel = p.parent().and_then(|par| par.strip_prefix(base).ok()).map(|r| r.to_string_lossy().replace('/', ":")).unwrap_or_default();
                let full = if rel.is_empty() { stem.to_string() } else { format!("{rel}:{stem}") };
                out.push((full, describe(&p).1));
            }
        }
    }
    walk(dir, dir, recursive, &mut out);
    out.sort();
    out
}

fn skills(dir: &Path) -> Vec<(String, String)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<(String, String)> = rd
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|e| {
            let f = e.path().join("SKILL.md");
            (f.exists() && !hidden(&f)).then(|| {
                let (name, detail) = describe(&f);
                (name.unwrap_or_else(|| e.file_name().to_string_lossy().into_owned()), detail)
            })
        })
        .collect();
    out.sort();
    out
}

/// Enabled plugins' commands and skills, named `plugin:command`.
fn plugins(config: &Path) -> Vec<Command> {
    let read = |p: PathBuf| std::fs::read(p).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let Some(installed) = read(config.join("plugins/installed_plugins.json")) else { return Vec::new() };
    let enabled = read(config.join("settings.json")).and_then(|s| s.get("enabledPlugins").cloned()).unwrap_or_default();
    let mut out = Vec::new();
    let Some(map) = installed.get("plugins").and_then(|p| p.as_object()) else { return out };
    for (key, v) in map {
        if enabled.get(key).and_then(|b| b.as_bool()) != Some(true) {
            continue;
        }
        let Some(root) = v.as_array().and_then(|a| a.first()).and_then(|o| o.get("installPath")).and_then(|p| p.as_str()) else { continue };
        let plugin = key.split('@').next().unwrap_or(key);
        let root = Path::new(root);
        for (name, detail) in md_files(&root.join("commands"), true) {
            out.push(Command { name: format!("{plugin}:{name}"), detail, kind: plugin.into(), terminal: false });
        }
        for (name, detail) in skills(&root.join("skills")) {
            out.push(Command { name: format!("{plugin}:{name}"), detail, kind: plugin.into(), terminal: false });
        }
    }
    out
}

/// A skill that says it isn't a `/` command (agy's `disable-slash-command`, Claude's `user-invocable: false`).
fn hidden(p: &Path) -> bool {
    use std::io::Read;
    let mut buf = vec![0u8; 4096];
    let n = std::fs::File::open(p).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
    String::from_utf8_lossy(&buf[..n]).lines().map(str::trim).any(|l| l == "disable-slash-command: true" || l == "user-invocable: false")
}

/// Frontmatter `name` / `description` (first 4 KB), else the first line of text.
fn describe(p: &Path) -> (Option<String>, String) {
    use std::io::Read;
    let mut buf = vec![0u8; 4096];
    let n = std::fs::File::open(p).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
    let text = String::from_utf8_lossy(&buf[..n]);
    let mut lines: Vec<&str> = text.lines().collect();
    let (mut name, mut detail) = (None, String::new());
    if lines.first().map(|l| l.trim()) == Some("---") {
        lines.remove(0);
        while let Some(l) = lines.first().copied() {
            lines.remove(0);
            if l.trim() == "---" {
                break;
            }
            let value = |k: &str| l.strip_prefix(&format!("{k}:")).map(|v| v.trim().trim_matches(|c| c == '"' || c == '\'').to_string());
            if let Some(v) = value("name") {
                name = Some(v);
            }
            if let Some(v) = value("description") {
                detail = v;
            }
        }
    }
    if detail.is_empty() {
        detail = lines.iter().find(|l| !l.trim().is_empty() && !l.starts_with('#')).map(|l| l.to_string()).unwrap_or_default();
    }
    (name, detail.trim().chars().take(160).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_lists_builtins_files_and_skills() {
        let d = std::env::temp_dir().join(format!("octomux-cmds-{}", std::process::id()));
        let cfg = d.join("cfg");
        let proj = d.join("proj");
        std::fs::create_dir_all(cfg.join("commands/git")).unwrap();
        std::fs::create_dir_all(cfg.join("skills/twg")).unwrap();
        std::fs::create_dir_all(proj.join(".claude/commands")).unwrap();
        std::fs::write(cfg.join("commands/cimri-task-worker.md"), "input: task name like \"DC-2472\"\n\nDo it.").unwrap();
        std::fs::write(cfg.join("commands/git/sync.md"), "---\ndescription: Pull and push\n---\nbody").unwrap();
        std::fs::write(cfg.join("skills/twg/SKILL.md"), "---\nname: twg\ndescription: \"Atlassian context\"\n---\n").unwrap();
        std::fs::write(proj.join(".claude/commands/review.md"), "Our own review").unwrap();
        let l = list(AgentKind::Claude, &cfg, &d, Some(&proj));
        let get = |n: &str| l.iter().find(|c| c.name == n).cloned().unwrap_or_else(|| panic!("{n} in {l:?}"));
        assert!(!get("compact").terminal);
        assert!(get("model").terminal, "a picker: in the terminal");
        assert_eq!(get("cimri-task-worker").detail, "input: task name like \"DC-2472\"");
        assert_eq!((get("git:sync").detail.as_str(), get("git:sync").kind.as_str()), ("Pull and push", "user"));
        assert_eq!((get("twg").detail.as_str(), get("twg").kind.as_str()), ("Atlassian context", "skill"));
        let review = l.iter().position(|c| c.name == "review").unwrap();
        assert_eq!((l[review].kind.as_str(), review), ("project", CLAUDE.iter().position(|c| c.0 == "review").unwrap()), "the project's own, in the built-in's place");
        assert!(list(AgentKind::Generic, &cfg, &d, None).is_empty());
        assert!(list(AgentKind::Codex, &cfg, &d, None).iter().any(|c| c.name == "approvals" && c.terminal));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn antigravity_lists_its_commands_and_the_skills_it_reads() {
        let home = std::env::temp_dir().join(format!("octomux-agy-cmds-{}", std::process::id()));
        let cfg = config_dir(AgentKind::Antigravity, &BTreeMap::new(), &home);
        assert_eq!(cfg, home.join(".gemini/antigravity-cli"));
        let skill = |dir: PathBuf, front: &str| {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("SKILL.md"), format!("---\n{front}\n---\nbody")).unwrap();
        };
        skill(cfg.join("skills/runwork"), "name: runwork\ndescription: Team infrastructure");
        skill(home.join(".agents/skills/xirp"), "name: xirp\ndescription: Sessions");
        skill(home.join(".claude/skills/twg"), "name: twg\ndescription: Atlassian context");
        skill(home.join(".agents/skills/pane"), "name: swarm_pane\ndescription: Internal\ndisable-slash-command: true");
        let l = list(AgentKind::Antigravity, &cfg, &home, None);
        let get = |n: &str| l.iter().find(|c| c.name == n);
        assert!(get("compact").is_some_and(|c| !c.terminal && c.kind == "built-in"));
        assert!(get("model").is_some_and(|c| c.terminal));
        for n in ["runwork", "xirp", "twg"] {
            assert_eq!(get(n).map(|c| c.kind.as_str()), Some("skill"), "{n} in {l:?}");
        }
        assert!(get("swarm_pane").is_none(), "not a / command");
        let _ = std::fs::remove_dir_all(&home);
    }
}
