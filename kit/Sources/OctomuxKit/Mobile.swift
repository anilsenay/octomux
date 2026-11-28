import CryptoKit
import Foundation

// The phone protocol: what Octomux on the Mac sends its paired phones (decode with `MobileJSON.decoder`,
// snake_case keys). Mirrors `core/crates/octomux/src/daemon/mobile.rs`.

public enum MobileJSON {
    public static var decoder: JSONDecoder {
        let d = JSONDecoder()
        d.keyDecodingStrategy = .convertFromSnakeCase
        return d
    }
    public static var encoder: JSONEncoder {
        let e = JSONEncoder()
        e.keyEncodingStrategy = .convertToSnakeCase
        return e
    }
}

/// Protocol version spoken by this build (the Mac says which it speaks in `auth`'s reply).
public let mobileProtocolVersion = 1

public struct MWorkspace: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var name: String
    public var color: String
    public var sort: Int
}

public struct MProject: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var workspaceId: String
    public var name: String
    public var path: String
    public var color: String
    public var sort: Int
    public var archived: Bool
}

public struct MProfile: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var name: String
    public var icon: String
    /// claude | codex | antigravity | generic
    public var kind: String
    public var enabled: Bool
    public var pinned: Bool
    public var sort: Int
}

public enum MActivity: String, Codable, Sendable {
    case idle, working, needsInput = "needs_input", done, error
    public init(from decoder: Decoder) throws {
        self = MActivity(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .idle
    }
}

public struct MSession: Codable, Identifiable, Equatable, Sendable {
    public var id: String
    public var projectId: String
    /// terminal | agent | action
    public var kind: String
    public var profileId: String?
    public var title: String
    public var customTitle: String
    public var cwd: String
    /// running | stopped | exited | interrupted
    public var state: String
    public var activity: MActivity
    public var unread: Bool
    public var lastActivityAt: Int
    public var worktree: String?
    public var agentTitle: String?
    public var agentApp: String?
    public var firstPrompt: String?
    /// The Mac shows the session as a tab (or in the dock); dock sessions are background actions.
    public var placement: String?

    public var isAgent: Bool { kind == "agent" || agentApp != nil }
    public var isDormant: Bool { state == "stopped" || state == "exited" }

    public var displayTitle: String {
        if !customTitle.isEmpty { return customTitle }
        if let a = agentTitle, !a.isEmpty { return a }
        if kind == "terminal" {
            if agentApp != nil {
                let t = String(title.drop { !$0.isLetter && !$0.isNumber }).trimmingCharacters(in: .whitespaces)
                if !t.isEmpty { return t }
            }
            let dir = (cwd as NSString).lastPathComponent
            return dir.isEmpty ? "Terminal" : dir
        }
        return title.isEmpty ? "Session" : title
    }
}

public struct MUsage: Codable, Equatable, Sendable {
    public var profileId: String
    public var window: String
    public var usedPercent: Double
    public var resetsAt: Int?
}

public struct MHost: Codable, Equatable, Sendable {
    public var name: String
    /// The Mac user's home folder (shown as `~` in paths).
    public var home: String
}

/// Everything the phone lists, pushed whole on every change (rate limited by the Mac).
public struct MState: Codable, Equatable, Sendable {
    public var host: MHost
    public var workspaces: [MWorkspace]
    public var projects: [MProject]
    public var profiles: [MProfile]
    public var sessions: [MSession]
    public var usage: [MUsage]

    public init(host: MHost, workspaces: [MWorkspace] = [], projects: [MProject] = [], profiles: [MProfile] = [],
                sessions: [MSession] = [], usage: [MUsage] = []) {
        (self.host, self.workspaces, self.projects, self.profiles, self.sessions, self.usage) = (host, workspaces, projects, profiles, sessions, usage)
    }

    public func project(_ id: String) -> MProject? { projects.first { $0.id == id } }
    public func profile(_ id: String?) -> MProfile? { id.flatMap { i in profiles.first { $0.id == i } } }
}

/// A `notify` event: an agent finished, needs input or stopped on an error.
public struct MNotification: Codable, Equatable, Sendable {
    public var sessionId: String
    public var projectId: String
    public var kind: String
    public var title: String
    public var body: String
    /// In a push: what the agent waits for. `question` (prompt = its text, options = its answers) or `permission`
    /// (prompt = "Bash(git status)").
    public var promptKind: String?
    public var prompt: String?
    public var options: [String]?
    /// A permission's detail (the whole command, the edit's first lines); a finished turn's last words.
    public var detail: String?
    public var summary: String?

    public init(sessionId: String, projectId: String, kind: String, title: String, body: String,
                promptKind: String? = nil, prompt: String? = nil, options: [String]? = nil) {
        (self.sessionId, self.projectId, self.kind, self.title, self.body) = (sessionId, projectId, kind, title, body)
        (self.promptKind, self.prompt, self.options) = (promptKind, prompt, options)
    }
}

/// A changed file in a session's folder (`git.status`).
public struct MFileChange: Codable, Equatable, Identifiable, Sendable {
    public var path: String
    /// Porcelain status letters: M, A, D, R, ?…
    public var status: String
    public var added: Int?
    public var removed: Int?
    public var id: String { path }
}

public struct MGitStatus: Codable, Equatable, Sendable {
    public var root: String
    public var branch: String
    public var files: [MFileChange]
}

// MARK: - Pairing

/// What the Mac's QR code carries: who it is (its certificate's SHA-256), where to reach it and a one-time code.
public struct PairingLink: Codable, Equatable, Sendable {
    public var v: Int
    public var name: String
    /// SHA-256 of the Mac's TLS certificate (DER), lowercase hex: the phone accepts no other certificate.
    public var fp: String
    public var addrs: [String]
    public var port: Int
    public var token: String
    /// Unix seconds.
    public var exp: Int

    public init(v: Int = 1, name: String, fp: String, addrs: [String], port: Int, token: String, exp: Int) {
        (self.v, self.name, self.fp, self.addrs, self.port, self.token, self.exp) = (v, name, fp, addrs, port, token, exp)
    }

    /// `octomux://pair?d=<base64url JSON>`
    public var url: String {
        let e = JSONEncoder()
        e.outputFormatting = [.sortedKeys]
        let data = (try? e.encode(self)) ?? Data()
        return "octomux://pair?d=" + Base64URL.encode(data)
    }

    public static func parse(_ text: String) -> PairingLink? {
        let s = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let comps = URLComponents(string: s), comps.scheme == "octomux", comps.host == "pair",
              let d = comps.queryItems?.first(where: { $0.name == "d" })?.value, let data = Base64URL.decode(d) else { return nil }
        return try? JSONDecoder().decode(PairingLink.self, from: data)
    }

    /// Four emoji both screens show, so you can tell you scanned your own Mac's code.
    public var emoji: [String] { PairingCode.emoji(fp: fp, token: token) }
}

public enum PairingCode {
    /// 32 easy-to-tell-apart emoji; the Mac picks the same ones (`mobile.rs`, `EMOJI`).
    public static let table = ["🐙", "🌊", "🐚", "⚓", "🦀", "🐠", "🐳", "🦑", "🌙", "⭐", "🔥", "🍀", "🍋", "🍉", "🍒", "🌵",
                               "🎈", "🎲", "🎸", "🚀", "🚲", "⛵", "🏔", "🌈", "🔑", "🔔", "📦", "🧭", "🧩", "🪁", "🦉", "🐝"]

    public static func emoji(fp: String, token: String) -> [String] {
        let h = Array(SHA256.hash(data: Data("\(fp):\(token)".utf8)))
        return (0..<4).map { table[Int(h[$0]) % table.count] }
    }
}

public enum Base64URL {
    public static func encode(_ d: Data) -> String {
        d.base64EncodedString().replacingOccurrences(of: "+", with: "-").replacingOccurrences(of: "/", with: "_").replacingOccurrences(of: "=", with: "")
    }
    public static func decode(_ s: String) -> Data? {
        var t = s.replacingOccurrences(of: "-", with: "+").replacingOccurrences(of: "_", with: "/")
        while t.count % 4 != 0 { t += "=" }
        return Data(base64Encoded: t)
    }
}

// MARK: - Push payloads

/// A notification's content, encrypted for one phone (AES-256-GCM with the key it got when pairing). The push
/// service only ever sees the ciphertext; the phone's notification extension opens it.
public enum PushCrypto {
    /// `nonce(12) || ciphertext || tag(16)`, base64.
    public static func open(_ b64: String, key: Data) -> MNotification? {
        guard let blob = Data(base64Encoded: b64), blob.count > 28, key.count == 32,
              let box = try? AES.GCM.SealedBox(combined: blob),
              let plain = try? AES.GCM.open(box, using: SymmetricKey(data: key)) else { return nil }
        return try? MobileJSON.decoder.decode(MNotification.self, from: plain)
    }

    public static func seal(_ n: MNotification, key: Data) -> String? {
        guard let plain = try? MobileJSON.encoder.encode(n),
              let box = try? AES.GCM.seal(plain, using: SymmetricKey(data: key)) else { return nil }
        return box.combined?.base64EncodedString()
    }
}
