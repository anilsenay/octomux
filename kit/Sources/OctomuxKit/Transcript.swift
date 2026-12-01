import Foundation

/// One row of an agent's chat, read from its own transcript (Claude, Codex or Antigravity JSONL).
public struct ChatItem: Identifiable, Equatable, Sendable {
    /// `command`: a slash command you ran (`text` "/compact", `detail` its arguments, `result` what it printed) or a
    /// `!` shell line. `compact`: the conversation was summarized (`detail` "779k → 26k tokens", `text` the summary).
    public enum Kind: String, Equatable, Sendable { case user, assistant, tool, thinking, note, command, compact }
    public let id: String
    public var kind: Kind
    public var text: String
    public var tool: String
    public var detail: String
    public var result: String?
    public var failed: Bool
    /// The tool call's input as JSON (edit snippets, todo lists, questions…), long strings cut.
    public var input: String
    /// When the transcript wrote it (ISO 8601), for turn durations and times.
    public var ts: String

    public init(id: String, kind: Kind, text: String, tool: String = "", detail: String = "", result: String? = nil,
                failed: Bool = false, input: String = "", ts: String = "") {
        (self.id, self.kind, self.text, self.tool, self.detail) = (id, kind, text, tool, detail)
        (self.result, self.failed, self.input, self.ts) = (result, failed, input, ts)
    }
}

/// How full the agent's context is, from its transcript (tokens of the last main-thread reply; Codex also
/// reports its window).
public struct ChatContext: Equatable, Sendable {
    public var used = 0
    public var window: Int?
    public var model = ""
    public init(used: Int = 0, window: Int? = nil, model: String = "") { (self.used, self.window, self.model) = (used, window, model) }
}

/// Turns transcript bytes into chat items. Feed it whatever was appended since the last read; it keeps the
/// partial last line and the tool calls still waiting for their results.
public final class TranscriptParser {
    public private(set) var items: [ChatItem] = []
    public private(set) var context = ChatContext()
    /// Home folder shown as `~` in tool summaries (the Mac's, also on the phone).
    public var home: String

    private var partial = Data()
    private var toolIndex: [String: Int] = [:]
    private var seq = 0
    private var lineTs = ""
    /// The agy tool still waiting for its result (`GENERIC` steps follow the calls in order).
    private var agyPending: [Int] = []

    public init(home: String = NSHomeDirectory()) { self.home = home }

    /// Starts over (the file was rewritten or another one is read).
    public func reset() {
        items = []; context = ChatContext(); partial = Data(); toolIndex = [:]; seq = 0; agyPending = []
    }

    /// Parses the complete lines in `data` (the rest waits for the next call). True when items or context changed.
    @discardableResult
    public func feed(_ data: Data) -> Bool {
        guard !data.isEmpty else { return false }
        partial.append(data)
        var next = items
        var ctx = context
        while let nl = partial.firstIndex(of: 0x0A) {
            ingest(partial.subdata(in: partial.startIndex..<nl), into: &next, context: &ctx)
            partial.removeSubrange(partial.startIndex...nl)
        }
        let changed = next != items || ctx != context
        items = next
        context = ctx
        return changed
    }

    public static func int(_ v: Any?) -> Int { (v as? NSNumber)?.intValue ?? (v as? Int) ?? 0 }

    private func newId() -> String { seq += 1; return "c\(seq)" }

    /// Gives the items `ingest` just added the line's timestamp.
    private func stamp(_ out: inout [ChatItem], from start: Int) {
        guard !lineTs.isEmpty, start < out.count else { return }
        for i in start..<out.count where out[i].ts.isEmpty { out[i].ts = lineTs }
    }

    private func ingest(_ line: Data, into out: inout [ChatItem], context ctx: inout ChatContext) {
        guard let o = try? JSONSerialization.jsonObject(with: line) as? [String: Any], let type = o["type"] as? String else { return }
        // agy (Antigravity CLI): numbered steps.
        if o["step_index"] != nil {
            lineTs = o["created_at"] as? String ?? ""
            let start = out.count
            ingestAntigravity(o, type: type, into: &out, context: &ctx)
            stamp(&out, from: start)
            return
        }
        lineTs = o["timestamp"] as? String ?? ""
        let start = out.count
        defer { stamp(&out, from: start) }
        if type == "response_item", let p = o["payload"] as? [String: Any] { ingestCodex(p, into: &out); return }
        // Codex summarized the conversation (/compact or on its own): its summary, as Claude's.
        if type == "compacted" {
            let p = o["payload"] as? [String: Any] ?? [:]
            out.append(ChatItem(id: newId(), kind: .compact, text: (p["message"] as? String ?? "").trimmingCharacters(in: .whitespacesAndNewlines)))
            return
        }
        if type == "event_msg", let p = o["payload"] as? [String: Any], (p["type"] as? String) == "token_count",
           let info = p["info"] as? [String: Any] {
            let last = info["last_token_usage"] as? [String: Any] ?? [:]
            let used = Self.int(last["input_tokens"]) + Self.int(last["output_tokens"])
            if used > 0 { ctx.used = used }
            if let w = info["model_context_window"] { ctx.window = Self.int(w) }
            return
        }
        if type == "turn_context", let p = o["payload"] as? [String: Any], let m = p["model"] as? String { ctx.model = m; return }
        if (o["isMeta"] as? Bool) == true || (o["isSidechain"] as? Bool) == true { return }
        // Claude summarized the conversation: a boundary with its token counts, then the summary as a user line
        // (it read as a long message of yours).
        if type == "system", (o["subtype"] as? String) == "compact_boundary" {
            let m = o["compactMetadata"] as? [String: Any] ?? [:]
            let (pre, post) = (Self.int(m["preTokens"]), Self.int(m["postTokens"]))
            out.append(ChatItem(id: newId(), kind: .compact, text: "", detail: pre > 0 && post > 0 ? "\(Self.tokens(pre)) → \(Self.tokens(post)) tokens" : ""))
            return
        }
        // A line Claude Code wrote itself (a background task finished, a subagent's report): not yours. A finished
        // task is a small note; the rest stays out of the chat.
        if type == "user", (o["promptSource"] as? String) == "system" || !Self.byYou(o["origin"]) {
            let text = Self.flatten((o["message"] as? [String: Any])?["content"])
            if let note = Self.taskNote(text) { out.append(ChatItem(id: newId(), kind: .note, text: note)) }
            return
        }
        if type == "user", (o["isCompactSummary"] as? Bool) == true {
            let text = Self.flatten((o["message"] as? [String: Any])?["content"])
            let summary = Self.compactSummary(text)
            if let i = out.indices.last(where: { out[$0].kind == .compact }), i >= out.count - 2, out[i].text.isEmpty {
                out[i].text = summary
            } else {
                out.append(ChatItem(id: newId(), kind: .compact, text: summary))
            }
            return
        }
        // A message you sent while Claude worked: it takes it into the running turn and writes it as an
        // attachment, not a user line (it was missing from the chat, and the phone kept it "Queued").
        if type == "attachment", let a = o["attachment"] as? [String: Any], (a["type"] as? String) == "queued_command",
           (a["commandMode"] as? String ?? "prompt") == "prompt", Self.byYou(a["origin"]) {
            let prompt = (a["prompt"] as? String) ?? ((a["prompt"] as? [[String: Any]]) ?? []).compactMap { $0["text"] as? String }.joined(separator: "\n")
            appendUser(prompt, &out)
            return
        }
        guard let msg = o["message"] as? [String: Any] else { return }
        switch type {
        case "user":
            if let s = msg["content"] as? String {
                appendUser(s, &out)
            } else if let parts = msg["content"] as? [[String: Any]] {
                for p in parts {
                    switch p["type"] as? String {
                    case "text": appendUser(p["text"] as? String ?? "", &out)
                    case "tool_result":
                        let id = p["tool_use_id"] as? String ?? ""
                        let text = Self.flatten(p["content"])
                        if let i = toolIndex[id], i < out.count {
                            out[i].result = text
                            out[i].failed = (p["is_error"] as? Bool) ?? false
                        }
                    default: break
                    }
                }
            }
        case "assistant":
            if let m = msg["model"] as? String, !m.hasPrefix("<") { ctx.model = m }
            if let u = msg["usage"] as? [String: Any] {
                let used = Self.int(u["input_tokens"]) + Self.int(u["cache_creation_input_tokens"]) + Self.int(u["cache_read_input_tokens"])
                if used > 0 { ctx.used = used }
            }
            for p in (msg["content"] as? [[String: Any]]) ?? [] {
                switch p["type"] as? String {
                case "text":
                    let t = (p["text"] as? String ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                    if !t.isEmpty { out.append(ChatItem(id: newId(), kind: .assistant, text: t)) }
                case "thinking":
                    let t = (p["thinking"] as? String ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
                    if !t.isEmpty { out.append(ChatItem(id: newId(), kind: .thinking, text: t)) }
                case "tool_use":
                    let name = p["name"] as? String ?? "Tool"
                    let item = ChatItem(id: newId(), kind: .tool, text: name, tool: name, detail: summary(name, p["input"] as? [String: Any] ?? [:]),
                                        input: Self.inputJSON(p["input"]))
                    toolIndex[p["id"] as? String ?? item.id] = out.count
                    out.append(item)
                default: break
                }
            }
        default: break
        }
    }

    /// agy transcript steps: the request (inside `<USER_REQUEST>`), the model's replies with thinking and tool calls,
    /// and `GENERIC` steps carrying each call's result.
    private func ingestAntigravity(_ o: [String: Any], type: String, into out: inout [ChatItem], context ctx: inout ChatContext) {
        let content = o["content"] as? String ?? ""
        switch type {
        case "USER_INPUT":
            guard (o["source"] as? String) == "USER_EXPLICIT" else { return }
            let text = Self.between(content, "<USER_REQUEST>", "</USER_REQUEST>") ?? content
            // agy writes a `/` command as the request itself ("/compact", "/plan fix the build").
            if let c = Self.slashCommand(text) {
                out.append(ChatItem(id: newId(), kind: .command, text: c.name, detail: c.args))
            } else {
                appendUser(text, &out)
            }
        case "CHECKPOINT":
            // The conversation was summarized (/compact, or agy on its own): the summary it carries on with.
            let summary = Self.between(content, "<summary>", "</summary>") ?? content
            out.append(ChatItem(id: newId(), kind: .compact, text: summary.trimmingCharacters(in: .whitespacesAndNewlines)))
        case "PLANNER_RESPONSE":
            if let m = o["model"] as? String { ctx.model = m }
            let used = Self.int(o["input_tokens"]) + Self.int(o["cache_read_tokens"]) + Self.int(o["output_tokens"])
            if used > 0 { ctx.used = used }
            let thought = (o["thinking"] as? String ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if !thought.isEmpty { out.append(ChatItem(id: newId(), kind: .thinking, text: thought)) }
            let text = content.trimmingCharacters(in: .whitespacesAndNewlines)
            if !text.isEmpty { out.append(ChatItem(id: newId(), kind: .assistant, text: text)) }
            for call in (o["tool_calls"] as? [[String: Any]]) ?? [] {
                let name = call["name"] as? String ?? "tool"
                let input = Self.antigravityArgs(call["args"] as? [String: Any] ?? [:])
                agyPending.append(out.count)
                out.append(ChatItem(id: newId(), kind: .tool, text: name, tool: name, detail: summary(name, input), input: Self.inputJSON(input)))
            }
        case "GENERIC":
            guard !agyPending.isEmpty else { return }
            let i = agyPending.removeFirst()
            guard i < out.count else { return }
            // Each result starts with its run times ("Created At: …", "Completed At: …").
            let lines = content.components(separatedBy: "\n").drop { $0.hasPrefix("Created At:") || $0.hasPrefix("Completed At:") }
            out[i].result = lines.joined(separator: "\n")
            out[i].failed = (o["status"] as? String).map { $0 != "DONE" } ?? false
        default: break
        }
    }

    /// "/compact keep the plan" → ("/compact", "keep the plan"): one line starting with a command name (not a path).
    static func slashCommand(_ text: String) -> (name: String, args: String)? {
        let t = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard t.hasPrefix("/"), let first = t.split(maxSplits: 1, whereSeparator: \.isWhitespace).first,
              first.count > 1, first.dropFirst().allSatisfy({ $0.isLetter || $0.isNumber || "-_:".contains($0) }) else { return nil }
        return (String(first), String(t.dropFirst(first.count)).trimmingCharacters(in: .whitespacesAndNewlines))
    }

    /// agy writes each argument as JSON text (`"\"/tmp/a.txt\""`); read them back, with the keys the summary knows.
    public static func antigravityArgs(_ args: [String: Any]) -> [String: Any] {
        let keys = ["Path": "file_path", "AbsolutePath": "file_path", "TargetFile": "file_path", "File": "file_path",
                    "CommandLine": "command", "Command": "command", "Query": "query", "Pattern": "pattern", "Url": "url", "URL": "url"]
        var out: [String: Any] = [:]
        for (k, v) in args {
            var value: Any = v
            if let s = v as? String, let d = s.data(using: .utf8), let parsed = try? JSONSerialization.jsonObject(with: d, options: [.fragmentsAllowed]) { value = parsed }
            out[keys[k] ?? k] = value
        }
        return out
    }

    public static func between(_ s: String, _ a: String, _ b: String) -> String? {
        guard let r1 = s.range(of: a), let r2 = s.range(of: b, range: r1.upperBound..<s.endIndex) else { return nil }
        return String(s[r1.upperBound..<r2.lowerBound])
    }

    /// Codex rollout `response_item`s: messages, function calls and their outputs, reasoning summaries.
    private func ingestCodex(_ p: [String: Any], into out: inout [ChatItem]) {
        switch p["type"] as? String {
        case "message":
            let role = p["role"] as? String ?? ""
            var parts = (p["content"] as? [[String: Any]]) ?? []
            // Codex injects context (AGENTS.md, environment) as user messages. Newer ones say where each part
            // came from: keep only what you typed. Older ones: their context blocks start with a tag.
            let meta = (p["internal_chat_message_metadata_passthrough"] as? [String: Any])?["content_item_metadata"] as? [[String: Any]]
            if role == "user", let meta, meta.count == parts.count {
                parts = zip(parts, meta).filter { (($0.1["provenance"] as? [String: Any])?["type"] as? String) == "user" }.map(\.0)
            }
            let text = parts.compactMap { $0["text"] as? String }.joined(separator: "\n")
                .trimmingCharacters(in: .whitespacesAndNewlines)
            guard !text.isEmpty else { return }
            if role == "user" {
                if text.hasPrefix("<") || text.hasPrefix("# AGENTS.md instructions") { return }
                out.append(ChatItem(id: newId(), kind: .user, text: text))
            } else if role == "assistant" {
                out.append(ChatItem(id: newId(), kind: .assistant, text: text))
            }
        case "function_call":
            let name = p["name"] as? String ?? "tool"
            var input: [String: Any] = [:]
            if let a = p["arguments"] as? String, let d = a.data(using: .utf8), let o = try? JSONSerialization.jsonObject(with: d) as? [String: Any] { input = o }
            if let cmd = input["command"] as? [String] { input["command"] = cmd.joined(separator: " ") }
            if let cmd = input["cmd"] as? String { input["command"] = cmd }
            let item = ChatItem(id: newId(), kind: .tool, text: name, tool: name, detail: summary(name, input), input: Self.inputJSON(input))
            toolIndex[p["call_id"] as? String ?? item.id] = out.count
            out.append(item)
        case "function_call_output":
            let id = p["call_id"] as? String ?? ""
            var text = ""
            if let s = p["output"] as? String {
                if let d = s.data(using: .utf8), let o = try? JSONSerialization.jsonObject(with: d) as? [String: Any], let inner = o["output"] as? String { text = inner } else { text = s }
            }
            if let i = toolIndex[id], i < out.count { out[i].result = text }
        case "custom_tool_call":
            // Codex's code mode: the call is a script (`await tools.exec_command({ cmd: "…" })`).
            let script = p["input"] as? String ?? ""
            var (name, input) = Self.codeModeCall(script, fallback: p["name"] as? String ?? "tool")
            if (p["name"] as? String) == "apply_patch" || script.hasPrefix("*** Begin Patch") { name = "apply_patch"; input = ["patch": script] }
            let item = ChatItem(id: newId(), kind: .tool, text: name, tool: name, detail: summary(name, input), input: Self.inputJSON(input))
            toolIndex[p["call_id"] as? String ?? item.id] = out.count
            out.append(item)
        case "custom_tool_call_output":
            let id = p["call_id"] as? String ?? ""
            if let i = toolIndex[id], i < out.count { out[i].result = p["output"] as? String ?? Self.flatten(p["output"]) }
        case "reasoning":
            let t = ((p["summary"] as? [[String: Any]]) ?? []).compactMap { $0["text"] as? String }.joined(separator: "\n")
            if !t.isEmpty { out.append(ChatItem(id: newId(), kind: .thinking, text: t)) }
        default: break
        }
    }

    private func appendUser(_ raw: String, _ out: inout [ChatItem]) {
        // Pasted text Claude Code wrapped (a long paste): your words, without the wrapper.
        let t = raw.replacingOccurrences(of: #"</?pasted_content( id="[^"]*")?>"#, with: "", options: .regularExpression)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        guard !t.isEmpty else { return }
        // A slash command you ran (or a `!` shell line), and what it printed.
        if let name = Self.tag(t, "command-name") ?? Self.tag(t, "bash-input").map({ "! " + $0 }) {
            let item = ChatItem(id: newId(), kind: .command, text: name, detail: Self.tag(t, "command-args") ?? "")
            // Claude writes /compact's line after the summary it made: before it, as you ran it.
            if name == "/compact", let i = out.indices.last(where: { out[$0].kind == .compact }), i >= out.count - 1 {
                out.insert(item, at: i)
            } else {
                out.append(item)
            }
            return
        }
        if let printed = Self.tag(t, "local-command-stdout") ?? Self.tag(t, "local-command-stderr") ?? Self.tag(t, "bash-stdout") ?? Self.tag(t, "bash-stderr") {
            let clean = Self.commandOutput(printed)
            if let i = out.indices.last(where: { out[$0].kind == .command }), i >= out.count - 3 {
                if !clean.isEmpty { out[i].result = [out[i].result, clean].compactMap { $0 }.filter { !$0.isEmpty }.joined(separator: "\n") }
            } else if !clean.isEmpty {
                out.append(ChatItem(id: newId(), kind: .note, text: clean))
            }
            return
        }
        if t.hasPrefix("<command-message>") || t.hasPrefix("<local-command") { return }
        if t.hasPrefix("<task-notification>") {
            if let note = Self.taskNote(t) { out.append(ChatItem(id: newId(), kind: .note, text: note)) }
            return
        }
        if t.hasPrefix("[Request interrupted") { out.append(ChatItem(id: newId(), kind: .note, text: "Interrupted")); return }
        out.append(ChatItem(id: newId(), kind: .user, text: t))
    }

    /// Written by you: no origin (older transcripts), or a human one.
    static func byYou(_ origin: Any?) -> Bool {
        guard let o = origin as? [String: Any], let kind = o["kind"] as? String else { return true }
        return kind == "human"
    }

    /// A background task's notification as a line ("Agent "Review" finished"); nil for other system lines.
    static func taskNote(_ s: String) -> String? {
        guard s.contains("<task-notification>") else { return nil }
        return tag(s, "summary") ?? "A background task finished"
    }

    /// The text between `<name>` and `</name>` (trimmed), if the tag is there.
    static func tag(_ s: String, _ name: String) -> String? {
        guard let a = s.range(of: "<\(name)>"), let b = s.range(of: "</\(name)>", range: a.upperBound..<s.endIndex) else { return nil }
        return String(s[a.upperBound..<b.lowerBound]).trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// What a command printed, for reading: no terminal colors, no lines your hooks added ("PostCompact [cmd]
    /// completed successfully: …").
    static func commandOutput(_ s: String) -> String {
        let plain = s.replacingOccurrences(of: #"\x1B\[[0-9;?]*[ -/]*[@-~]"#, with: "", options: .regularExpression)
        return plain.split(separator: "\n", omittingEmptySubsequences: false)
            .filter { !$0.contains("] completed successfully") && !$0.contains("] failed with") }
            .joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// The summary Claude wrote, without its opening ("This session is being continued…").
    static func compactSummary(_ s: String) -> String {
        var t = s.replacingOccurrences(of: #"<system-reminder>[\s\S]*?</system-reminder>"#, with: "", options: .regularExpression)
            .trimmingCharacters(in: .whitespacesAndNewlines)
        if t.hasPrefix("This session is being continued"), let r = t.range(of: "\n\n") { t = String(t[r.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines) }
        if t.hasPrefix("Summary:") { t = String(t.dropFirst("Summary:".count)) }
        return t.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    /// 779389 → "779k", 1520696 → "1.5M".
    public static func tokens(_ n: Int) -> String {
        n >= 1_000_000 ? String(format: "%.1fM", Double(n) / 1_000_000) : n >= 1000 ? "\(n / 1000)k" : "\(n)"
    }

    /// The tool a Codex code-mode script calls first and its string arguments (`cmd`, `path`, …), read from
    /// the script text; the first line of the script when it calls none.
    public static func codeModeCall(_ script: String, fallback: String) -> (String, [String: Any]) {
        let ns = script as NSString
        var name = fallback
        if let m = try? NSRegularExpression(pattern: #"tools\.([A-Za-z_][A-Za-z0-9_]*)\s*\("#).firstMatch(in: script, range: NSRange(location: 0, length: ns.length)) {
            name = ns.substring(with: m.range(at: 1))
        }
        var input: [String: Any] = [:]
        let arg = try? NSRegularExpression(pattern: #"\b(cmd|command|file_path|path|pattern|query|url)\s*:\s*"((?:[^"\\]|\\.)*)""#)
        for m in arg?.matches(in: script, range: NSRange(location: 0, length: ns.length)) ?? [] {
            let key = ns.substring(with: m.range(at: 1)) == "cmd" ? "command" : ns.substring(with: m.range(at: 1))
            guard input[key] == nil else { continue }
            let raw = "\"" + ns.substring(with: m.range(at: 2)) + "\""
            input[key] = (try? JSONSerialization.jsonObject(with: Data(raw.utf8), options: .fragmentsAllowed) as? String) ?? ns.substring(with: m.range(at: 2))
        }
        if input.isEmpty, let line = script.split(separator: "\n").first(where: { !$0.trimmingCharacters(in: .whitespaces).isEmpty }) {
            input["command"] = String(line).trimmingCharacters(in: .whitespaces)
        }
        return (name, input)
    }

    /// A tool input as JSON for the chat page; strings longer than 40k characters are cut.
    public static func inputJSON(_ v: Any?) -> String {
        func cut(_ x: Any) -> Any {
            if let s = x as? String { return s.count > 40_000 ? String(s.prefix(40_000)) + "\n…" : s }
            if let d = x as? [String: Any] { return d.mapValues(cut) }
            if let a = x as? [Any] { return a.map(cut) }
            return x
        }
        guard let v, JSONSerialization.isValidJSONObject(v),
              let data = try? JSONSerialization.data(withJSONObject: cut(v), options: [.sortedKeys]) else { return "" }
        return String(data: data, encoding: .utf8) ?? ""
    }

    public static func flatten(_ v: Any?) -> String {
        if let s = v as? String { return s }
        if let a = v as? [[String: Any]] { return a.compactMap { $0["text"] as? String }.joined(separator: "\n") }
        return ""
    }

    private func summary(_ name: String, _ input: [String: Any]) -> String { Self.summary(name, input, home: home) }

    /// One line describing a tool call: the file, command, pattern or URL it works on.
    public static func summary(_ name: String, _ input: [String: Any], home: String = NSHomeDirectory()) -> String {
        for k in ["file_path", "command", "pattern", "url", "path", "query", "description", "prompt"] {
            if let v = input[k] as? String, !v.isEmpty {
                let one = v.split(separator: "\n").first.map(String.init) ?? v
                return home.isEmpty ? one : one.replacingOccurrences(of: home, with: "~")
            }
        }
        return ""
    }
}
