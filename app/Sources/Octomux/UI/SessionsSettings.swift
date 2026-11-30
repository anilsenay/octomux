import SwiftUI

/// Settings → Sessions: every running session with the CPU and memory of its processes, and the idle-agent stop.
struct SessionsSettings: View {
    @EnvironmentObject var model: AppModel
    @State private var usage: [String: SessionUsage] = [:]
    @State private var timer: Timer?
    @State private var loaded = false

    var body: some View {
        let running = model.state.sessions.filter { $0.state == .running }
            .sorted { (usage[$0.id]?.rssBytes ?? 0) > (usage[$1.id]?.rssBytes ?? 0) }
        let totalRSS = running.compactMap { usage[$0.id]?.rssBytes }.reduce(0, +)
        let totalCPU = running.compactMap { usage[$0.id]?.cpuPercent }.reduce(0, +)
        SettingsGroup("Running", desc: "Each session with everything it started (shell, agent, dev servers). Updated every 2 seconds while this page is open.", trailing: {
            if loaded {
                Text("\(Self.bytes(totalRSS)) · \(Self.cpu(totalCPU)) CPU").font(T.mono(12)).foregroundStyle(T.text2)
            }
        }) {
            if running.isEmpty {
                Text("Nothing is running.").font(.system(size: T.k * 13)).foregroundStyle(T.text2).padding(14)
            }
            ForEach(running) { s in row(s) }
        }
        let fromPrompt = model.settingValue("sessions.title_source", scope: "global")?.string == "prompt"
        SettingsGroup("Tab titles") {
            SettingRow("Agent tabs are named after", desc: fromPrompt
                       ? "Your first message to the agent. A name you give a tab yourself always wins."
                       : "The title the agent gives its conversation (Claude names it after a few turns), else your first message. A name you give a tab yourself always wins.") {
                Picker("", selection: Binding(get: { fromPrompt ? "prompt" : "agent" }, set: { model.setSetting("sessions.title_source", $0 == "prompt" ? "prompt" : nil) })) {
                    Text("The agent's title").tag("agent")
                    Text("Your first message").tag("prompt")
                }
                .labelsHidden().fixedSize()
            }
        }
        let ends = model.settingValue("sessions.close_tab_ends_terminals", scope: "global")?.bool ?? false
        SettingsGroup("Tabs") {
            SettingRow("Closing a terminal tab", desc: ends
                       ? "Ends the terminal, as in other terminal apps (it asks first when a program runs in it). Agents still stay in the sidebar."
                       : "Leaves the terminal in the sidebar, still running, like an agent; click it to open it again. Stop and Remove there end it.") {
                Picker("", selection: Binding(get: { ends }, set: { model.setSetting("sessions.close_tab_ends_terminals", $0 ? true : nil) })) {
                    Text("Keeps it in the sidebar").tag(false)
                    Text("Ends the terminal").tag(true)
                }
                .labelsHidden().fixedSize()
            }
        }
        let mins = Int(model.settingValue("sessions.auto_stop_idle_mins", scope: "global")?.number ?? 0)
        KeepAwakeSettings()
        SettingsGroup("Idle agents") {
            SettingRow("Stop idle agents", desc: mins == 0
                       ? "Agents keep running until you stop them."
                       : "An agent that finished its turn, has nothing running in the background and showed no output for \(Self.duration(mins)) is stopped. Resume picks up the same conversation.") {
                DurationPicker(value: mins, presets: [15, 30, 60, 120, 240], units: [("minutes", 1), ("hours", 60)],
                               label: { "After \(Self.duration($0))" }) {
                    model.setSetting("sessions.auto_stop_idle_mins", $0 == 0 ? nil : $0)
                }
            }
            let hours = model.settingValue("sessions.close_stopped_after_hours", scope: "global")?.number ?? 0
            SettingRow("Close stopped agent tabs", desc: hours == 0
                       ? "Stopped agents keep their tab until you close it."
                       : "An agent tab that has been stopped or ended that long is closed; pinned tabs stay. The session stays in the sidebar, where Resume opens it again.") {
                DurationPicker(value: Int(hours), presets: [1, 8, 24, 168], units: [("hours", 1), ("days", 24)],
                               label: { "After \(Self.hoursText($0))" }) {
                    model.setSetting("sessions.close_stopped_after_hours", $0 == 0 ? nil : $0)
                }
            }
        }
        SettingsFootnote(model.host.isRemote ? "Terminals are never stopped for being idle. These are the sessions on \(model.host.name)." : "Terminals are never stopped for being idle.")
            .onAppear(perform: start)
            .onDisappear { timer?.invalidate(); timer = nil }
    }

    private func row(_ s: Session) -> some View {
        let u = usage[s.id]
        return HStack(spacing: 10) {
            AgentIcon(icon: iconName(for: s, model: model), size: 14).frame(width: 18)
            VStack(alignment: .leading, spacing: 2) {
                Text(s.displayTitle).font(.system(size: T.k * 13, weight: .medium)).lineLimit(1)
                Text([model.project(s.projectId)?.name, Self.status(s), (u?.processes ?? 0) > 1 ? u.flatMap { u in u.top.map { "\(u.processes) processes, largest \($0)" } } : nil]
                    .compactMap { $0 }.joined(separator: " · "))
                    .font(.system(size: T.k * 12)).foregroundStyle(T.text3).lineLimit(1)
            }
            .frame(minWidth: 0, maxWidth: .infinity, alignment: .leading)
            Text(u.map { Self.cpu($0.cpuPercent) } ?? "–").font(T.mono(12)).foregroundStyle((u?.cpuPercent ?? 0) >= 50 ? T.amber : T.text2)
                .frame(width: 60, alignment: .trailing)
            Text(u.map { Self.bytes($0.rssBytes) } ?? "–").font(T.mono(12)).foregroundStyle(T.text)
                .frame(width: 72, alignment: .trailing)
                .help(u.map { "\($0.processes) process\($0.processes == 1 ? "" : "es")" } ?? "")
            Button("Open") {
                (NSApp.delegate as? AppDelegate)?.openMainWindow()
                model.selectSession(s.id)
            }
            .buttonStyle(SecondaryButtonStyle())
            Button("Stop") { model.stop(s.id) }.buttonStyle(SecondaryButtonStyle())
                .help(s.isAgent ? "Stops the agent; Resume continues the conversation" : "Ends the shell and what runs in it")
        }
        .padding(.horizontal, 14).frame(height: 48)
    }

    private func start() {
        refresh()
        timer?.invalidate()
        timer = Timer.scheduledTimer(withTimeInterval: 2, repeats: true) { _ in refresh() }
    }

    private func refresh() {
        model.client.call("sessions.resources") { r in
            guard case .success(let v) = r, let d = (v as? [String: Any])?["sessions"] as? [String: [String: Any]] else { return }
            usage = d.mapValues(SessionUsage.init)
            loaded = true
        }
    }

    static func status(_ s: Session) -> String {
        switch s.activity {
        case .working: return "working"
        case .needsInput: return "waiting for you"
        case .done: return "finished"
        case .error: return "error"
        case .idle: return s.isAgent ? "idle" : s.kind == .action ? "action" : "terminal"
        }
    }

    static func bytes(_ b: UInt64) -> String {
        let f = ByteCountFormatter()
        f.countStyle = .memory
        f.allowedUnits = b >= 1 << 30 ? [.useGB] : [.useMB]
        return f.string(fromByteCount: Int64(b))
    }

    static func cpu(_ p: Double) -> String {
        (p / 100).formatted(.percent.precision(.fractionLength(p < 10 ? 1 : 0)))
    }

    static func duration(_ mins: Int) -> String {
        if mins < 60 { return "\(mins) min" }
        let h = mins / 60, m = mins % 60
        let hours = h == 1 ? "1 hour" : "\(h) hours"
        return m == 0 ? hours : "\(hours) \(m) min"
    }

    static func hoursText(_ h: Int) -> String {
        if h == 168 { return "1 week" }
        if h % 24 == 0 { return h == 24 ? "1 day" : "\(h / 24) days" }
        return h == 1 ? "1 hour" : "\(h) hours"
    }
}

/// "Never", a few presets and "Custom…" for a duration setting kept as a whole number of `units[0]`.
/// Custom shows a number field and a unit picker beside the menu; a value that is no preset opens as custom.
private struct DurationPicker: View {
    let value: Int
    let presets: [Int]
    let units: [(name: String, factor: Int)]
    let label: (Int) -> String
    let set: (Int) -> Void

    @State private var custom = false
    @State private var amount = ""
    @State private var unit = 0

    private static let customTag = -1
    private var isCustom: Bool { custom || (value != 0 && !presets.contains(value)) }

    var body: some View {
        HStack(spacing: 6) {
            if isCustom {
                TextField("", text: $amount, prompt: Text("0"))
                    .textFieldStyle(.roundedBorder).multilineTextAlignment(.trailing).frame(width: 52)
                    .onChange(of: amount) { _, _ in commit() }
                Picker("", selection: $unit) {
                    ForEach(units.indices, id: \.self) { Text(units[$0].name).tag($0) }
                }
                .labelsHidden().fixedSize()
                .onChange(of: unit) { _, _ in commit() }
            }
            Picker("", selection: Binding(get: { isCustom ? Self.customTag : value }, set: choose)) {
                Text("Never").tag(0)
                ForEach(presets, id: \.self) { Text(label($0)).tag($0) }
                Divider()
                Text("Custom…").tag(Self.customTag)
            }
            .labelsHidden().fixedSize()
        }
        .onAppear { if isCustom { seed(value) } }
    }

    private func choose(_ v: Int) {
        if v == Self.customTag {
            seed(value)
            custom = true
        } else {
            custom = false
            set(v)
        }
    }

    /// Fills the field from `v`, in the largest unit that divides it evenly.
    private func seed(_ v: Int) {
        guard v > 0 else { amount = ""; unit = 0; return }
        let i = units.indices.last { v % units[$0].factor == 0 } ?? 0
        unit = i
        amount = String(v / units[i].factor)
    }

    private func commit() {
        let digits = amount.filter(\.isNumber)
        if digits != amount { amount = digits; return }
        guard let n = Int(digits), n > 0 else { return }
        let v = n * units[unit].factor
        if v != value { set(v) }
    }
}

struct SessionUsage: Equatable {
    var rssBytes: UInt64
    var cpuPercent: Double
    var processes: Int
    var top: String?

    init(_ d: [String: Any]) {
        rssBytes = (d["rss_bytes"] as? NSNumber)?.uint64Value ?? 0
        cpuPercent = (d["cpu_percent"] as? NSNumber)?.doubleValue ?? 0
        processes = (d["processes"] as? Int) ?? 0
        top = d["top"] as? String
    }
}
