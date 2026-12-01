import XCTest
@testable import OctomuxKit

final class KitTests: XCTestCase {
    private func line(_ o: [String: Any]) -> Data {
        try! JSONSerialization.data(withJSONObject: o) + Data([0x0A])
    }

    func testClaudeTranscriptAndPendingPermission() {
        let p = TranscriptParser(home: "/Users/me")
        p.feed(line(["type": "user", "message": ["role": "user", "content": "fix it"]]))
        p.feed(line(["type": "assistant", "message": ["role": "assistant", "content": [
            ["type": "text", "text": "Looking."],
            ["type": "tool_use", "id": "t1", "name": "Edit", "input": ["file_path": "/Users/me/x/a.rs"]]]]]))
        XCTAssertEqual(p.items.map(\.kind), [.user, .assistant, .tool])
        XCTAssertEqual(p.items[2].detail, "~/x/a.rs")
        let d = AgentDigest.make(p.items, waiting: true)
        XCTAssertEqual(d.pending, .permission("Edit(~/x/a.rs)"))
        XCTAssertEqual(d.pendingToolId, p.items[2].id)
        p.feed(line(["type": "user", "message": ["role": "user", "content": [["type": "tool_result", "tool_use_id": "t1", "content": "ok"]]]]))
        XCTAssertEqual(p.items[2].result, "ok")
        XCTAssertNil(AgentDigest.make(p.items, waiting: true).pending)
    }

    func testMessageSentWhileClaudeWorks() {
        // Claude takes it into the running turn and writes it as an attachment: in the chat as yours, in order.
        let p = TranscriptParser()
        p.feed(line(["type": "user", "message": ["role": "user", "content": "first"]]))
        p.feed(line(["type": "assistant", "message": ["role": "assistant", "content": [["type": "text", "text": "Working on it."]]]]))
        p.feed(line(["type": "queue-operation", "operation": "enqueue", "content": "and this"]))
        p.feed(line(["type": "attachment", "attachment": ["type": "queued_command", "prompt": "and this", "commandMode": "prompt", "humanTurn": true]]))
        p.feed(line(["type": "attachment", "attachment": ["type": "queued_command", "prompt": "/compact", "commandMode": "bash"]]))
        XCTAssertEqual(p.items.map(\.kind), [.user, .assistant, .user])
        XCTAssertEqual(p.items.last?.text, "and this")
    }

    func testCommandsAndCompaction() {
        // As Claude writes them (this session's /compact): boundary, summary, the command, what it printed.
        let p = TranscriptParser()
        p.feed(line(["type": "assistant", "message": ["role": "assistant", "content": [["type": "text", "text": "0.7.0 is out."]]]]))
        p.feed(line(["type": "system", "subtype": "compact_boundary", "content": NSNull(),
                     "compactMetadata": ["trigger": "manual", "preTokens": 779389, "postTokens": 26303]]))
        p.feed(line(["type": "user", "isCompactSummary": true, "isVisibleInTranscriptOnly": true, "message": ["role": "user", "content":
            "This session is being continued from a previous conversation that ran out of context. The summary below covers the earlier portion of the conversation.\n\n<system-reminder>\n<tools-used-before-summary>Agent, Bash</tools-used-before-summary>\n</system-reminder>\nSummary:\n1. Primary Request and Intent"]]))
        p.feed(line(["type": "user", "isMeta": true, "message": ["role": "user", "content": "<local-command-caveat>The command below was run directly</local-command-caveat>"]]))
        p.feed(line(["type": "user", "message": ["role": "user", "content":
            "<command-name>/compact</command-name>\n            <command-message>compact</command-message>\n            <command-args>Octomux: 0.7.0 is out</command-args>"]]))
        p.feed(line(["type": "user", "message": ["role": "user", "content":
            "<local-command-stdout>\u{1B}[2mCompacted (ctrl+o to see full summary)\u{1B}[22m\n\u{1B}[2mPostCompact [sh hook.sh] completed successfully: {}\u{1B}[22m</local-command-stdout>"]]))
        XCTAssertEqual(p.items.map(\.kind), [.assistant, .command, .compact])
        XCTAssertEqual(p.items[1].text, "/compact")
        XCTAssertEqual(p.items[1].detail, "Octomux: 0.7.0 is out")
        XCTAssertEqual(p.items[1].result, "Compacted (ctrl+o to see full summary)", "no colors, no hook lines")
        XCTAssertEqual(p.items[2].detail, "779k → 26k tokens")
        XCTAssertEqual(p.items[2].text, "1. Primary Request and Intent")
        // A command with no arguments, a `!` line, and Codex's summary.
        p.feed(line(["type": "user", "message": ["role": "user", "content": "<command-name>/context</command-name>\n<command-message>context</command-message>\n<command-args></command-args>"]]))
        p.feed(line(["type": "user", "message": ["role": "user", "content": "<bash-input>git status</bash-input>"]]))
        p.feed(line(["type": "user", "message": ["role": "user", "content": "<bash-stdout>On branch main</bash-stdout><bash-stderr></bash-stderr>"]]))
        p.feed(line(["type": "compacted", "payload": ["message": "Earlier: the user asked for…"]]))
        XCTAssertEqual(Array(p.items.suffix(3).map(\.text)), ["/context", "! git status", "Earlier: the user asked for…"])
        XCTAssertEqual(p.items[p.items.count - 2].result, "On branch main")
        XCTAssertEqual(p.items[p.items.count - 3].detail, "")
        // Codex 0.172 (as it wrote it): the summary is encrypted, `message` empty; what it kept isn't said again.
        let before = p.items.count
        p.feed(line(["type": "compacted", "payload": ["message": "", "window_number": 1, "replacement_history": [
            ["type": "message", "role": "user", "content": [["type": "input_text", "text": "Reply with just the word hello."]]],
            ["type": "compaction", "id": "cmp_1", "encrypted_content": "gAAAA…"]]]]))
        XCTAssertEqual(p.items.count, before + 1)
        XCTAssertEqual(p.items.last.map { [$0.kind.rawValue, $0.text, $0.detail] }, ["compact", "", ""])
    }

    func testAntigravityCommandsAndCompaction() {
        // As agy 1.5.21 wrote them: the command is the request, the summary a CHECKPOINT step.
        let p = TranscriptParser()
        let request = { (t: String) in "<USER_REQUEST>\n\(t)\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-02T01:52:52+03:00.\n</ADDITIONAL_METADATA>" }
        p.feed(line(["step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "content": request("Reply with just the word hello.")]))
        p.feed(line(["step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "content": "hello", "model": "Gemini 4 Neon"]))
        p.feed(line(["step_index": 2, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "content": request("/compact")]))
        p.feed(line(["step_index": 3, "source": "SYSTEM", "type": "CHECKPOINT", "status": "DONE", "input_tokens": 2990, "content":
            "# Resuming from a compaction\n\nYou are continuing work…\n\n<summary>\n1. **Task Overview**\n   - Reply with hello.\n</summary>\n\n# Conversation Logs\n- …"]))
        p.feed(line(["step_index": 4, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "content": request("/plan fix the build\nthen test it")]))
        p.feed(line(["step_index": 5, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "content": request("/Users/me/a.txt what is this")]))
        XCTAssertEqual(p.items.map(\.kind), [.user, .assistant, .command, .compact, .command, .user])
        XCTAssertEqual([p.items[2].text, p.items[2].detail], ["/compact", ""])
        XCTAssertEqual(p.items[3].text, "1. **Task Overview**\n   - Reply with hello.")
        XCTAssertEqual([p.items[4].text, p.items[4].detail], ["/plan", "fix the build\nthen test it"])
        XCTAssertEqual(p.items[5].text, "/Users/me/a.txt what is this", "a path isn't a command")
    }

    func testClaudesOwnLinesAreNotYours() {
        // A background task finished, a subagent's report, a notification taken mid-turn: Claude Code wrote them.
        let p = TranscriptParser()
        p.feed(line(["type": "user", "message": ["role": "user", "content": "review the repos"], "origin": ["kind": "human"], "promptSource": "typed"]))
        p.feed(line(["type": "user", "promptSource": "system", "origin": ["kind": "task-notification", "producer": "session-task"], "message": ["role": "user", "content":
            "<task-notification>\n<task-id>ae21</task-id>\n<status>completed</status>\n<summary>Agent \"Octofeed review\" finished</summary>\n<result>…</result>\n</task-notification>"]]))
        p.feed(line(["type": "user", "promptSource": "system", "origin": ["kind": "peer", "from": "ae21"], "message": ["role": "user", "content": "Another Claude session sent a message: report"]]))
        p.feed(line(["type": "attachment", "attachment": ["type": "queued_command", "prompt": "<task-notification><summary>Agent \"B\" finished</summary></task-notification>",
                                                          "commandMode": "prompt", "origin": ["kind": "task-notification"]]]))
        p.feed(line(["type": "user", "message": ["role": "user", "content": "<task-notification>\n<summary>Agent \"Old\" finished</summary>\n</task-notification>"]]))
        XCTAssertEqual(p.items.map(\.kind), [.user, .note, .note])
        XCTAssertEqual(p.items.map(\.text), ["review the repos", "Agent \"Octofeed review\" finished", "Agent \"Old\" finished"])
        p.feed(line(["type": "user", "message": ["role": "user", "content": "\n\n<pasted_content id=\"755d\">\nTest\n\nDeneme \n</pasted_content id=\"755d\">\n"]]))
        XCTAssertEqual(p.items.last?.text, "Test\n\nDeneme", "a long paste: the text, not its wrapper")
    }

    func testPartialLinesWait() {
        let p = TranscriptParser()
        let l = line(["type": "user", "message": ["role": "user", "content": "hi"]])
        XCTAssertFalse(p.feed(l.prefix(10)))
        XCTAssertTrue(p.feed(l.dropFirst(10)))
        XCTAssertEqual(p.items.first?.text, "hi")
    }

    func testPairingLinkRoundTripAndEmoji() {
        let l = PairingLink(name: "Mac", fp: "ab12", addrs: ["192.168.1.2"], port: 47321, token: "tok", exp: 99)
        XCTAssertEqual(PairingLink.parse(l.url), l)
        XCTAssertEqual(l.emoji.count, 4)
        // Same inputs as mobile.rs's test: both sides must agree.
        XCTAssertEqual(PairingCode.emoji(fp: "ab12", token: "tok"), ["🌈", "🌊", "🍀", "🌵"])
        XCTAssertNil(PairingLink.parse("https://example.com"))
    }

    func testPushSealOpen() {
        let key = Data((0..<32).map { UInt8($0) })
        let n = MNotification(sessionId: "s1", projectId: "p1", kind: "needs_input", title: "Claude needs input", body: "Edit a.rs?")
        let b = PushCrypto.seal(n, key: key)!
        XCTAssertEqual(PushCrypto.open(b, key: key), n)
        XCTAssertNil(PushCrypto.open(b, key: Data(repeating: 1, count: 32)))
    }

    func testAnswerKeys() {
        XCTAssertEqual(AgentDigest.keys(option: 0), ["\r"])
        XCTAssertEqual(AgentDigest.keys(option: 2), ["\u{1b}[B", "\u{1b}[B", "\r"])
    }

    func testStateDecodes() throws {
        let json = ##"{"host":{"name":"Mac","home":"/Users/me"},"workspaces":[{"id":"w","name":"Personal","color":"#fff","sort":0}],"projects":[{"id":"p","workspace_id":"w","name":"octomux","path":"/x","color":"#f00","sort":0,"archived":false}],"profiles":[{"id":"c","name":"Claude","icon":"claude","kind":"claude","enabled":true,"pinned":true,"sort":0}],"sessions":[{"id":"s","project_id":"p","kind":"agent","profile_id":"c","title":"Claude","custom_title":"","cwd":"/x","state":"running","activity":"needs_input","unread":true,"last_activity_at":5,"placement":"tab"}],"usage":[{"profile_id":"c","window":"five_hour","used_percent":42.5,"resets_at":100}]}"##
        let s = try MobileJSON.decoder.decode(MState.self, from: Data(json.utf8))
        XCTAssertEqual(s.sessions.first?.activity, .needsInput)
        XCTAssertEqual(s.usage.first?.usedPercent, 42.5)
    }
}
