import Foundation
import OctomuxKit

// A phone on the command line, for testing the Mac side without a simulator:
//   octomux-phone pair '<octomux://pair?d=…>' host.json
//   octomux-phone call host.json <method> ['{"json":"params"}']
//   octomux-phone watch host.json <seconds>                 (subscribe and print events)
//   octomux-phone term host.json <session-id> <seconds> ['text to type']
//   octomux-phone open-push <push key> payload.json      (a notification as the phone's extension opens it)

func fail(_ s: String) -> Never { FileHandle.standardError.write(Data((s + "\n").utf8)); exit(1) }
func json(_ v: Any) -> String {
    guard JSONSerialization.isValidJSONObject(v), let d = try? JSONSerialization.data(withJSONObject: v, options: [.sortedKeys, .prettyPrinted]) else { return "\(v)" }
    return String(decoding: d, as: UTF8.self)
}
func load(_ path: String) -> PairedHost {
    guard let d = FileManager.default.contents(atPath: path), let h = try? JSONDecoder().decode(PairedHost.self, from: d) else { fail("can't read \(path)") }
    return h
}

let a = CommandLine.arguments
guard a.count >= 3 else { fail("usage: octomux-phone pair|call|watch|term …") }
let sem = DispatchSemaphore(value: 0)
Task {
    do {
        switch a[1] {
        case "pair":
            guard let link = PairingLink.parse(a[2]), a.count >= 4 else { fail("bad link") }
            print("code on this side:", link.emoji.joined(separator: " "))
            let (c, host) = try await MobileConnection.pair(link, deviceName: "Test phone")
            try JSONEncoder().encode(host).write(to: URL(fileURLWithPath: a[3]))
            print("paired as", host.deviceId, "via", c.address ?? "?")
            c.close()
        case "call":
            let (c, _) = try await MobileConnection.connect(load(a[2]))
            let params = a.count > 4 ? (try JSONSerialization.jsonObject(with: Data(a[4].utf8)) as? [String: Any] ?? [:]) : [:]
            print(json(try await c.call(a[3], params)))
            c.close()
        case "watch":
            let (c, w) = try await MobileConnection.connect(load(a[2]))
            c.onClose = { r in print("closed:", r ?? "") }
            print("connected to", w.host.name, "via", c.address ?? "?", "capabilities", w.capabilities)
            c.onEvent = { name, data in
                if name == "state", let d = try? JSONSerialization.data(withJSONObject: data), let s = try? MobileJSON.decoder.decode(MState.self, from: d) {
                    print("state:", s.sessions.map { "\($0.displayTitle)=\($0.activity.rawValue)" }.joined(separator: ", "))
                } else { print("event", name, json(data)) }
            }
            let st = try await c.call("subscribe")
            let s = try MobileJSON.decoder.decode(MState.self, from: JSONSerialization.data(withJSONObject: st))
            print("sessions:", s.sessions.count, "projects:", s.projects.map(\.name), "profiles:", s.profiles.map(\.name))
            try await Task.sleep(nanoseconds: UInt64((Double(a[3]) ?? 3) * 1e9))
            c.close()
        case "term":
            let (c, _) = try await MobileConnection.connect(load(a[2]))
            let bytes = Counter()
            c.onBinary = { stream, kind, data in bytes.add(kind, data.count) }
            c.onEvent = { name, data in print("event", name, json(data)) }
            let r = try await c.call("term.attach", ["id": a[3]]) as? [String: Any]
            let stream = (r?["stream"] as? NSNumber)?.uint32Value ?? 0
            print("stream", stream)
            if a.count > 5 { c.sendBinary(stream: stream, kind: 2, Data(a[5].utf8)) }
            try await Task.sleep(nanoseconds: UInt64((Double(a[4]) ?? 2) * 1e9))
            print("received", bytes.summary)
            c.close()
        case "open-push":
            // octomux-phone open-push <push key base64> <payload.json from mobile.push_preview>
            guard a.count >= 4, let key = Data(base64Encoded: a[2]), let d = FileManager.default.contents(atPath: a[3]),
                  let o = try JSONSerialization.jsonObject(with: d) as? [String: Any], let e = o["e"] as? String else { fail("usage: open-push <key> <payload.json>") }
            guard let n = PushCrypto.open(e, key: key) else { fail("can't open it") }
            print("title:", n.title, "| body:", n.body, "| session:", n.sessionId, "| kind:", n.kind)
        default: fail("unknown command \(a[1])")
        }
    } catch { fail("error: \(error.localizedDescription)") }
    sem.signal()
}
sem.wait()

final class Counter: @unchecked Sendable {
    private let l = NSLock(); private var m: [UInt8: Int] = [:]
    func add(_ k: UInt8, _ n: Int) { l.lock(); m[k, default: 0] += n; l.unlock() }
    var summary: String { l.lock(); defer { l.unlock() }; return m.sorted { $0.key < $1.key }.map { "kind \($0.key): \($0.value) bytes" }.joined(separator: ", ") }
}
