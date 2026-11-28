import AppKit
import CoreImage.CIFilterBuiltins
import SwiftUI

/// Settings → Mobile: Octomux for iPhone pairs with the daemon (daemon/mobile.rs). The QR code carries the Mac's
/// certificate fingerprint, its addresses and a one-time code; the phone then talks to the Mac directly.
struct MobileSettings: View {
    @EnvironmentObject var model: AppModel
    @State private var status: [String: Any] = [:]
    @State private var error: String?
    @State private var now = Date()
    @State private var pushURL = ""
    private let tick = Timer.publish(every: 1, on: .main, in: .common).autoconnect()

    private var enabled: Bool { status["enabled"] as? Bool ?? false }
    private var pairing: [String: Any]? { status["pairing"] as? [String: Any] }
    private var devices: [[String: Any]] { status["devices"] as? [[String: Any]] ?? [] }

    var body: some View {
        VStack(alignment: .leading, spacing: 24) {
            SettingsGroup("iPhone", desc: "Octomux for iPhone shows your agents, lets you answer them and follows them as chat or terminal. It talks to this Mac directly, on the same Wi-Fi or over a VPN such as Tailscale; nothing goes through a server.") {
                SettingRow("Let phones connect", desc: listenDesc) {
                    SettingSwitch(isOn: Binding(get: { enabled }, set: { on in call("mobile.enable", ["enabled": on]) }))
                }
            }

            SettingsGroup("Pair a phone", desc: "Open Octomux on your iPhone and scan this code. It works once, for 10 minutes.") {
                if let p = pairing, let url = p["url"] as? String {
                    HStack(alignment: .top, spacing: 20) {
                        QRCode(text: url).frame(width: 168, height: 168)
                            .padding(10).background(RoundedRectangle(cornerRadius: 10).fill(.white))
                            .accessibilityIdentifier("mobile.qr")
                        VStack(alignment: .leading, spacing: 10) {
                            Text("Check that your phone shows").font(.system(size: T.k * 12)).foregroundStyle(T.text2)
                            Text((p["emoji"] as? [String] ?? []).joined(separator: " ")).font(.system(size: 30))
                            Text(expiry(p["expires_at"])).font(T.meta).foregroundStyle(T.text3).monospacedDigit()
                            HStack(spacing: 8) {
                                Button("Copy Link") {
                                    NSPasteboard.general.clearContents()
                                    NSPasteboard.general.setString(url, forType: .string)
                                }.buttonStyle(SecondaryButtonStyle())
                                Button("Cancel") { call("mobile.pair_cancel") }.buttonStyle(SecondaryButtonStyle())
                            }
                        }
                        Spacer()
                    }
                    .padding(.vertical, 4)
                } else {
                    SettingRow("New pairing code", desc: "Turns phone connections on if they are off.") {
                        Button("Show Code") { call("mobile.pair_start") }.buttonStyle(PrimaryButtonStyle())
                    }
                }
            }

            SettingsGroup("Paired phones") {
                if devices.isEmpty {
                    Text("No phone yet.").font(.system(size: T.k * 12)).foregroundStyle(T.text3).padding(.vertical, 6)
                }
                ForEach(devices.indices, id: \.self) { i in
                    let d = devices[i]
                    HStack(spacing: 12) {
                        Image(systemName: "iphone").font(.system(size: T.k * 15)).foregroundStyle(T.text3).frame(width: 22)
                        VStack(alignment: .leading, spacing: 2) {
                            HStack(spacing: 6) {
                                Text(d["name"] as? String ?? "iPhone").font(.system(size: T.k * 13, weight: .medium))
                                if d["connected"] as? Bool == true {
                                    Text("Connected").font(.system(size: T.k * 11, weight: .semibold)).foregroundStyle(T.green)
                                        .padding(.horizontal, 6).padding(.vertical, 1).background(Capsule().fill(T.green.opacity(0.14)))
                                }
                            }
                            Text(deviceLine(d)).font(.system(size: T.k * 12)).foregroundStyle(T.text3)
                        }
                        Spacer()
                        Button("Revoke") { call("mobile.revoke", ["id": d["id"] as? String ?? ""]) }.buttonStyle(SecondaryButtonStyle())
                    }
                    .padding(.vertical, 4)
                }
            }

            SettingsGroup("Notifications on phones", desc: "Sent when this Mac makes one (Settings → Notifications), sealed so only your phone can read them, and not while the phone has that session open.") {
                SettingRow("Needs input") { SettingSwitch(isOn: flag("notify_needs_input")) }
                SettingRow("Finished") { SettingSwitch(isOn: flag("notify_done")) }
                SettingRow("Stopped on an error") { SettingSwitch(isOn: flag("notify_error")) }
                SettingRow("Push service", desc: "Delivers to Apple's push service. It only sees your phone's token and sealed content. Empty turns push off.") {
                    TextField("https://…", text: $pushURL)
                        .textFieldStyle(.roundedBorder).frame(width: 260).font(T.mono(11))
                        .onSubmit { call("mobile.configure", ["push_url": pushURL]) }
                }
            }

            if let error { Text(error).font(.system(size: T.k * 12)).foregroundStyle(T.red) }
        }
        .onAppear(perform: refresh)
        .onReceive(tick) { d in
            now = d
            // Pairing finishes on the phone; follow it while the code shows (or a phone is connected).
            if pairing != nil || Int(d.timeIntervalSince1970) % 5 == 0 { refresh() }
        }
    }

    private var listenDesc: String {
        let port = status["port"] as? Int ?? 0
        let addrs = (status["addresses"] as? [String] ?? []).joined(separator: ", ")
        if !enabled { return "Off: Octomux doesn't listen on the network." }
        if status["listening"] as? Bool != true { return "Couldn't listen on port \(port)." }
        return "Listening on port \(port)" + (addrs.isEmpty ? "." : " at \(addrs).")
    }

    private func flag(_ key: String) -> Binding<Bool> {
        Binding(get: { status[key] as? Bool ?? true }, set: { call("mobile.configure", [key: $0]) })
    }

    private func expiry(_ v: Any?) -> String {
        guard let t = (v as? NSNumber)?.doubleValue else { return "" }
        let left = max(0, Int(t - now.timeIntervalSince1970))
        return left == 0 ? "Expired" : String(format: "Expires in %d:%02d", left / 60, left % 60)
    }

    private func deviceLine(_ d: [String: Any]) -> String {
        var parts: [String] = []
        if let t = (d["paired_at"] as? NSNumber)?.doubleValue {
            parts.append("Paired " + Date(timeIntervalSince1970: t).formatted(date: .abbreviated, time: .omitted))
        }
        if d["connected"] as? Bool != true, let t = (d["last_seen"] as? NSNumber)?.doubleValue, t > 0 {
            parts.append("last seen " + Date(timeIntervalSince1970: t).formatted(.relative(presentation: .named)))
        }
        parts.append(d["push"] as? Bool == true ? "notifications on" : "no notifications")
        return parts.joined(separator: " · ")
    }

    private func refresh() { call("mobile.status") }

    private func call(_ method: String, _ params: [String: Any] = [:]) {
        model.client.call(method, params) { r in
            DispatchQueue.main.async {
                switch r {
                case .success(let v):
                    if let s = v as? [String: Any] {
                        status = s
                        if pushURL.isEmpty { pushURL = s["push_url"] as? String ?? "" }
                    }
                    error = nil
                case .failure(let e): error = e.localizedDescription
                }
            }
        }
    }
}

/// A QR code drawn with crisp pixels.
struct QRCode: View {
    let text: String
    var body: some View {
        if let img = Self.image(text) {
            Image(nsImage: img).interpolation(.none).resizable().scaledToFit()
        } else {
            Color.clear
        }
    }

    static func image(_ text: String) -> NSImage? {
        let f = CIFilter.qrCodeGenerator()
        f.message = Data(text.utf8)
        f.correctionLevel = "M"
        guard let out = f.outputImage else { return nil }
        let rep = NSCIImageRep(ciImage: out)
        let img = NSImage(size: rep.size)
        img.addRepresentation(rep)
        return img
    }
}
