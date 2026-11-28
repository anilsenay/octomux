import Foundation

/// What an agent's transcript says right now: its last words, what it waits for (a permission or a question,
/// answerable as the keys you would press in its terminal), the steps of its turn and the files it changed.
public struct AgentDigest: Equatable, Sendable {
    public enum Pending: Equatable, Sendable {
        case permission(String)                 // "Bash(git push)"
        case question(String, [String])         // text, option labels
    }
    public var summary = ""
    public var pending: Pending?
    public var steps = ""
    public var files: [String] = []
    /// The tool call the pending prompt is about (so a late answer never lands on a newer prompt).
    public var pendingToolId: String?

    public init() {}

    public static func make(_ items: [ChatItem], waiting: Bool) -> AgentDigest {
        var d = AgentDigest()
        let start = (items.lastIndex { $0.kind == .user }).map { $0 + 1 } ?? 0
        let turn = start < items.count ? Array(items[start...]) : []
        if let a = items.last(where: { $0.kind == .assistant }) {
            // One plain line: markdown marks out.
            var one = a.text.replacingOccurrences(of: "\n", with: " ")
            for m in ["**", "__", "`", "### ", "## ", "# "] { one = one.replacingOccurrences(of: m, with: "") }
            one = one.trimmingCharacters(in: .whitespaces)
            d.summary = one.count > 220 ? String(one.prefix(219)) + "…" : one
        }
        let tools = turn.filter { $0.kind == .tool }
        var reads = 0, edits = Set<String>(), runs = 0
        for t in tools {
            switch t.tool {
            case "Read", "Grep", "Glob", "LS": reads += 1
            case "Edit", "Write", "MultiEdit", "NotebookEdit", "apply_patch":
                edits.insert(t.detail)
            case "Bash", "shell", "exec_command": runs += 1
            default: break
            }
        }
        d.steps = [reads > 0 ? "Read \(reads) file\(reads == 1 ? "" : "s")" : nil, edits.isEmpty ? nil : "Edited \(edits.count) file\(edits.count == 1 ? "" : "s")",
                   runs > 0 ? "Ran \(runs) command\(runs == 1 ? "" : "s")" : nil].compactMap { $0 }.joined(separator: " · ")
        d.files = edits.map { ($0 as NSString).lastPathComponent }.sorted()
        if waiting, let t = items.last(where: { $0.kind == .tool }), t.result == nil {
            d.pendingToolId = t.id
            if t.tool == "AskUserQuestion", let data = t.input.data(using: .utf8),
               let o = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let q = (o["questions"] as? [[String: Any]])?.first, let text = q["question"] as? String {
                let opts = (q["options"] as? [[String: Any]] ?? []).compactMap { $0["label"] as? String }
                d.pending = .question(text, opts)
            } else {
                d.pending = .permission(t.detail.isEmpty ? t.tool : "\(t.tool)(\(t.detail))")
            }
        }
        return d
    }

    /// The keys that pick option `i` (0-based) of the menu the agent shows: down `i` times, then Enter.
    public static func keys(option i: Int) -> [String] { Array(repeating: "\u{1b}[B", count: max(0, i)) + ["\r"] }
    /// Esc: the agent's "no" for a permission prompt or a question.
    public static let denyKeys = ["\u{1b}"]
}
