import CryptoKit
import Foundation
import Security

/// What a phone keeps about a paired Mac (in the Keychain on the phone).
public struct PairedHost: Codable, Equatable, Sendable {
    public var name: String
    public var fingerprint: String
    public var addresses: [String]
    public var port: Int
    public var deviceId: String
    public var secret: String
    /// AES-256 key (base64) the Mac seals notifications with.
    public var pushKey: String
    public var pairedAt: Date

    public init(name: String, fingerprint: String, addresses: [String], port: Int, deviceId: String, secret: String, pushKey: String, pairedAt: Date = Date()) {
        (self.name, self.fingerprint, self.addresses, self.port) = (name, fingerprint, addresses, port)
        (self.deviceId, self.secret, self.pushKey, self.pairedAt) = (deviceId, secret, pushKey, pairedAt)
    }
}

public struct MobileError: Error, LocalizedError, Equatable {
    public var message: String
    public init(_ m: String) { message = m }
    public var errorDescription: String? { message }
}

/// The Mac's reply to `pair` / `auth`.
public struct Welcome: Sendable {
    public var version: Int
    public var capabilities: [String]
    public var deviceId: String
    public var host: MHost
    public var secret: String?
    public var pushKey: String?
}

/// One WebSocket connection to Octomux on a Mac: TLS pinned to the certificate from the pairing code, JSON
/// requests and events, binary terminal frames. Thread-safe; callbacks arrive on an internal queue.
public final class MobileConnection: NSObject, URLSessionWebSocketDelegate, @unchecked Sendable {
    public let fingerprint: String
    public private(set) var address: String?
    public var onEvent: (@Sendable (String, Any) -> Void)?
    /// stream, kind (10 snapshot, 11 output, 14 exited), bytes
    public var onBinary: (@Sendable (UInt32, UInt8, Data) -> Void)?
    public var onClose: (@Sendable (String?) -> Void)?

    private let lock = NSLock()
    private var session: URLSession!
    private var task: URLSessionWebSocketTask?
    private var nextId = 1
    private var pending: [Int: CheckedContinuation<Any, Error>] = [:]
    private var closed = false
    /// Set when the connection can never work (the certificate isn't the paired one): requests fail with it.
    private var fatal: MobileError?
    private var pingTimer: DispatchSourceTimer?
    private let queue = DispatchQueue(label: "octomux.mobile.connection")

    public init(fingerprint: String) {
        self.fingerprint = fingerprint.lowercased()
        super.init()
        let cfg = URLSessionConfiguration.ephemeral
        cfg.timeoutIntervalForRequest = 20
        cfg.waitsForConnectivity = false
        let q = OperationQueue()
        q.maxConcurrentOperationCount = 1
        session = URLSession(configuration: cfg, delegate: self, delegateQueue: q)
    }

    /// Opens the socket to one address. The first request (`pair` or `auth`) tells whether it works.
    public func open(address: String, port: Int) {
        let host = address.contains(":") ? "[\(address)]" : address
        guard let url = URL(string: "wss://\(host):\(port)/") else { return }
        lock.lock()
        self.address = address
        let t = session.webSocketTask(with: url)
        t.maximumMessageSize = 32 << 20
        task = t
        lock.unlock()
        t.resume()
        receive(t)
        startPings(t)
    }

    public func close() {
        lock.lock()
        let t = task
        closed = true
        task = nil
        pingTimer?.cancel()
        pingTimer = nil
        lock.unlock()
        t?.cancel(with: .goingAway, reason: nil)
        failAll(MobileError("closed"))
    }

    public var isOpen: Bool { lock.lock(); defer { lock.unlock() }; return task != nil && !closed }

    /// A request; throws the Mac's error text.
    @discardableResult
    public func call(_ method: String, _ params: [String: Any] = [:], timeout: TimeInterval = 20) async throws -> Any {
        if let f = lock.withLock({ fatal }) { throw f }
        let next: (URLSessionWebSocketTask, Int)? = lock.withLock {
            guard let t = task, !closed else { return nil }
            nextId += 1
            return (t, nextId - 1)
        }
        guard let (t, id) = next else { throw MobileError("not connected") }
        let body: [String: Any] = ["id": id, "method": method, "params": params]
        let data = try JSONSerialization.data(withJSONObject: body)
        let text = String(decoding: data, as: UTF8.self)
        return try await withCheckedThrowingContinuation { (c: CheckedContinuation<Any, Error>) in
            if let f = lock.withLock({ () -> MobileError? in
                if fatal == nil { pending[id] = c }
                return fatal
            }) { c.resume(throwing: f); return }
            t.send(.string(text)) { [weak self] err in
                if let err { self?.resolve(id, .failure(MobileError(err.localizedDescription))) }
            }
            queue.asyncAfter(deadline: .now() + timeout) { [weak self] in
                self?.resolve(id, .failure(MobileError("\(method): no answer from the Mac")))
            }
        }
    }

    public func sendBinary(stream: UInt32, kind: UInt8, _ payload: Data) {
        lock.lock()
        let t = task
        lock.unlock()
        var b = Data()
        withUnsafeBytes(of: stream.bigEndian) { b.append(contentsOf: $0) }
        b.append(kind)
        b.append(payload)
        t?.send(.data(b)) { _ in }
    }

    private func resolve(_ id: Int, _ r: Result<Any, Error>) {
        lock.lock()
        let c = pending.removeValue(forKey: id)
        lock.unlock()
        switch r {
        case .success(let v): c?.resume(returning: v)
        case .failure(let e): c?.resume(throwing: e)
        }
    }

    private func failAll(_ e: Error) {
        lock.lock()
        let all = pending
        pending = [:]
        lock.unlock()
        all.values.forEach { $0.resume(throwing: e) }
    }

    private func receive(_ t: URLSessionWebSocketTask) {
        t.receive { [weak self] r in
            guard let self else { return }
            switch r {
            case .success(let m):
                switch m {
                case .string(let s): self.onText(s)
                case .data(let d):
                    if d.count >= 5 {
                        let stream = d.prefix(4).reduce(UInt32(0)) { ($0 << 8) | UInt32($1) }
                        let kind = d[d.startIndex + 4]
                        self.onBinary?(stream, kind, d.dropFirst(5))
                    }
                @unknown default: break
                }
                self.receive(t)
            case .failure(let e):
                self.ended(t, reason: e.localizedDescription)
            }
        }
    }

    private func ended(_ t: URLSessionWebSocketTask, reason: String?) {
        lock.lock()
        guard task === t else { lock.unlock(); return }
        task = nil
        let wasClosed = closed
        pingTimer?.cancel()
        pingTimer = nil
        lock.unlock()
        failAll(MobileError(reason ?? "connection closed"))
        if !wasClosed { onClose?(reason) }
    }

    private func onText(_ s: String) {
        guard let o = try? JSONSerialization.jsonObject(with: Data(s.utf8)) as? [String: Any] else { return }
        if let id = (o["id"] as? NSNumber)?.intValue, o["event"] == nil {
            if let e = o["error"] as? String { resolve(id, .failure(MobileError(e))) } else { resolve(id, .success(o["result"] ?? NSNull())) }
        } else if let ev = o["event"] as? String {
            onEvent?(ev, o["data"] ?? NSNull())
        }
    }

    /// A ping every 10 s: a socket the network dropped (Wi-Fi gone, Mac asleep) is noticed within ~20 s.
    private func startPings(_ t: URLSessionWebSocketTask) {
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + 10, repeating: 10)
        timer.setEventHandler { [weak self, weak t] in
            guard let t else { return }
            var answered = false
            t.sendPing { err in
                answered = true
                if err != nil { self?.ended(t, reason: "the Mac stopped answering") }
            }
            self?.queue.asyncAfter(deadline: .now() + 8) {
                if !answered { self?.ended(t, reason: "the Mac stopped answering"); t.cancel() }
            }
        }
        lock.lock()
        pingTimer?.cancel()
        pingTimer = timer
        lock.unlock()
        timer.resume()
    }

    // MARK: URLSessionWebSocketDelegate

    public func urlSession(_ session: URLSession, task: URLSessionTask, didReceive challenge: URLAuthenticationChallenge,
                           completionHandler: @escaping (URLSession.AuthChallengeDisposition, URLCredential?) -> Void) {
        // Only the certificate from the pairing code: no CA, no host name check (it is an IP on your network).
        guard challenge.protectionSpace.authenticationMethod == NSURLAuthenticationMethodServerTrust,
              let trust = challenge.protectionSpace.serverTrust,
              let chain = SecTrustCopyCertificateChain(trust) as? [SecCertificate], let leaf = chain.first else {
            completionHandler(.cancelAuthenticationChallenge, nil)
            return
        }
        let der = SecCertificateCopyData(leaf) as Data
        let fp = SHA256.hash(data: der).map { String(format: "%02x", $0) }.joined()
        if fp == fingerprint {
            completionHandler(.useCredential, URLCredential(trust: trust))
        } else {
            completionHandler(.cancelAuthenticationChallenge, nil)
            // Someone else answers at this address (or the Mac's identity was reset): never talk to it.
            let e = MobileError("This isn't the Mac you paired with (its certificate changed). Pair again.")
            lock.withLock { fatal = e }
            failAll(e)
        }
    }

    public func urlSession(_ session: URLSession, webSocketTask: URLSessionWebSocketTask, didCloseWith closeCode: URLSessionWebSocketTask.CloseCode, reason: Data?) {
        ended(webSocketTask, reason: "closed by the Mac")
    }

    public func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        if let t = task as? URLSessionWebSocketTask { ended(t, reason: error?.localizedDescription) }
    }
}

extension MobileConnection {
    static func welcome(_ v: Any) throws -> Welcome {
        guard let o = v as? [String: Any], let dev = o["device_id"] as? String else { throw MobileError("unexpected reply") }
        let h = o["host"] as? [String: Any] ?? [:]
        return Welcome(version: (o["version"] as? NSNumber)?.intValue ?? 0, capabilities: o["capabilities"] as? [String] ?? [], deviceId: dev,
                       host: MHost(name: h["name"] as? String ?? "Mac", home: h["home"] as? String ?? ""),
                       secret: o["secret"] as? String, pushKey: o["push_key"] as? String)
    }

    /// Tries each address in turn (local network first, then VPN) until one answers `first`.
    public static func connect(fingerprint: String, addresses: [String], port: Int,
                               first: (MobileConnection) async throws -> Welcome) async throws -> (MobileConnection, Welcome) {
        var lastError: Error = MobileError("no address to try")
        for a in addresses {
            let c = MobileConnection(fingerprint: fingerprint)
            c.open(address: a, port: port)
            do {
                let w = try await first(c)
                return (c, w)
            } catch {
                c.close()
                lastError = error
                // The Mac said no (an expired code, an unknown device): other addresses would say the same.
                if let m = error as? MobileError, ["not paired", "not valid", "certificate", "didn't allow"].contains(where: m.message.contains) { throw m }
            }
        }
        throw lastError
    }

    /// Pairs with the Mac in a scanned code; the Mac asks you to allow the phone first (up to two minutes).
    /// Returns what to keep.
    public static func pair(_ link: PairingLink, deviceName: String) async throws -> (MobileConnection, PairedHost) {
        let (c, w) = try await connect(fingerprint: link.fp, addresses: link.addrs, port: link.port) { c in
            try welcome(try await c.call("pair", ["token": link.token, "name": deviceName], timeout: 130))
        }
        guard let secret = w.secret, let key = w.pushKey else { c.close(); throw MobileError("the Mac sent no credentials") }
        let host = PairedHost(name: link.name, fingerprint: link.fp, addresses: link.addrs, port: link.port, deviceId: w.deviceId, secret: secret, pushKey: key)
        return (c, host)
    }

    public static func connect(_ h: PairedHost) async throws -> (MobileConnection, Welcome) {
        try await connect(fingerprint: h.fingerprint, addresses: h.addresses, port: h.port) { c in
            try welcome(try await c.call("auth", ["device_id": h.deviceId, "secret": h.secret], timeout: 6))
        }
    }
}
