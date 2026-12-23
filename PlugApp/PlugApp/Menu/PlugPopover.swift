import AppKit
import PlugIPC
import SwiftUI

/// The app.
///
/// Plug is background infrastructure, so almost every visit is one of two
/// questions: "is it working?" and "what do I press to fix it?". This panel
/// answers both without opening a window. The window exists for the rare work —
/// adding a server, auditing connections, reading history — and nothing that
/// belongs here has been moved there.
///
/// Shape of the panel, top to bottom: Plug's character with the one line Plug
/// says and the switch; a card for whatever needs you, with its fix at the end
/// of its row; the servers that are fine, as a shelf of icons; who is
/// connected; the last tool call; and the controls. When Plug is off, stopped,
/// or has no servers, everything under the card folds away.
struct PlugPopover: View {
    let model: AppModel
    let run: (PlugIntent) -> Void
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        let latest = Self.latestCall(model.activities)
        PanelView(
            facts: PanelFacts(
                situation: model.situation,
                serviceEnabled: model.serviceEnabled,
                stale: model.dataIsStale,
                canFix: model.canMutate,
                events: (model.snapshot.events ?? []).map(EventFacts.init(_:)),
                call: latest.map(model.call),
                callID: latest?.sequence
            ),
            error: model.actions.actionError,
            send: send,
            quit: { run(.quit) }
        )
        .onAppear { model.setWatching(true) }
        .onDisappear { model.setWatching(false) }
        // Which sign-in an app on this Mac uses decides who counts as one
        // client, so it is read once even when the window never opens.
        .task {
            if !model.actions.hasLoadedConnectableApps { await model.actions.loadConnectableApps() }
        }
    }

    /// The newest tool call, which is all the panel shows. One pass over the
    /// list, with nothing copied or sorted, each time the panel is drawn.
    static func latestCall(_ activities: [ActivityEvent]) -> ActivityEvent? {
        var latest: Int?
        for index in activities.indices where activities[index].tool?.isEmpty == false {
            if let kept = latest, activities[kept].sequence >= activities[index].sequence { continue }
            latest = index
        }
        return latest.map { activities[$0] }
    }

    /// Window-opening actions close the menu panel first. Otherwise its
    /// floating window can remain above the sheet or inspector it opened.
    private func send(_ intent: PlugIntent) {
        if intent.opensWindow || intent == .showRepairLog || isSignIn(intent) {
            dismiss()
        }
        run(intent)
    }

    private func isSignIn(_ intent: PlugIntent) -> Bool {
        if case .signIn = intent { return true }
        return false
    }
}

/// Everything the panel shows, as plain values, so it can be drawn and
/// checked without a running Plug.
struct PanelFacts: Equatable {
    var situation: PlugSituation
    var serviceEnabled = true
    /// The rows are what Plug said last, not what it says now.
    var stale = false
    var canFix = true
    var events: [EventFacts] = []
    /// The last tool call, and what tells one call from the next.
    var call: CallFacts?
    var callID: UInt64?

    var verdict: Verdict { PlugVerdict.verdict(for: situation) }
}

struct PanelView: View {
    let facts: PanelFacts
    var error: ActionError?
    let send: (PlugIntent) -> Void
    let quit: () -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var situation: PlugSituation { facts.situation }
    private var trouble: PanelTrouble? {
        facts.serviceEnabled ? PanelTrouble.trouble(for: situation) : nil
    }

    /// Off, stopped, or with no servers, there is nothing under the card to
    /// show.
    private var showsBody: Bool {
        facts.serviceEnabled && situation.setup == .ready && situation.runtime != .stopped
            && situation.runtime != .off && !situation.activeServers.isEmpty
    }

    var body: some View {
        let trouble = trouble
        VStack(alignment: .leading, spacing: 0) {
            header(trouble)
            if let error {
                ProblemNote(error) { send(.dismissActionError) }
                    .padding(.horizontal, Metric.panelInset)
                    .padding(.bottom, Metric.snug)
            }
            if let trouble {
                TroubleCard(trouble: trouble, canFix: facts.canFix, run: send)
                    .padding(.horizontal, Metric.tight + Metric.hairline)
                    .padding(.bottom, Metric.panelGap)
                    .transition(.opacity)
            }
            if showsBody {
                VStack(alignment: .leading, spacing: Metric.panelInset) {
                    serversSection
                    clientsSection
                    eventsSection
                    activitySection
                }
                .opacity(facts.stale ? 0.55 : 1)
                .padding(.top, Metric.rowGap)
                .padding(.bottom, Metric.panelInset)
                .transition(.opacity)
            }
            Divider()
            footer
        }
        .frame(width: Metric.popoverWidth)
        .animation(reduceMotion ? nil : .snappy(duration: 0.25), value: facts.verdict)
        .animation(reduceMotion ? nil : .snappy(duration: 0.25), value: trouble)
        .animation(reduceMotion ? nil : .snappy(duration: 0.25), value: situation.settledServers)
        .animation(reduceMotion ? nil : .snappy(duration: 0.3), value: facts.callID)
    }

    // MARK: - Header

    /// Plug's own row, as a Mac app's menu bar extra shows itself: Plug, its
    /// name, and how it is beside a coloured dot. The row is one button
    /// into Settings, as Plug is at the top of the window's sidebar. Turned
    /// off, the row offers to turn Plug on instead of the chevron.
    private func header(_ trouble: PanelTrouble?) -> some View {
        let verdict = facts.verdict
        let more = showsBody || trouble != nil || error != nil
        return VStack(spacing: 0) {
            HStack(spacing: Metric.tight) {
                Button { send(.openWindow(.settings)) } label: {
                    headerLabel(verdict)
                }
                .buttonStyle(QuietRowButtonStyle())
                .help("Open Settings")
                .accessibilityLabel("Plug, \(verdict.title)")
                .accessibilityHint("Opens Plug's settings")
                if !facts.serviceEnabled {
                    Button("Turn On") { send(.setServiceEnabled(true)) }
                        .buttonStyle(.borderedProminent)
                        .buttonBorderShape(.capsule)
                        .padding(.trailing, Metric.snug)
                }
            }
            // The row's own padding holds its hover fill, so the icon and the
            // chevron line up with the sections under them.
            .padding(.horizontal, Metric.panelInset - Metric.snug)
            .padding(.top, Metric.tight)
            .padding(.bottom, more ? Metric.rowGap : Metric.tight)
            if more {
                Divider()
                    .padding(.horizontal, Metric.panelInset)
                    .padding(.bottom, Metric.tight)
            }
        }
    }

    private func headerLabel(_ verdict: Verdict) -> some View {
        HStack(spacing: Metric.snug) {
            PlugCharacter(mood: verdict.mood, mark: verdict.markColor)
                .foregroundStyle(.tint)
                .frame(width: characterSize, height: characterSize)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Metric.hairline) {
                Text("Plug")
                    .font(PanelType.title)
                HStack(spacing: Metric.rowGap + 1) {
                    Circle()
                        .fill(verdict.tone.color)
                        .frame(width: 8, height: 8)
                    Text(verdict.title)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                        .contentTransition(.numericText())
                }
                .font(PanelType.line)
                .foregroundStyle(.secondary)
                if let detail = headerDetail {
                    Text(detail)
                        .font(PanelType.small)
                        .foregroundStyle(.tertiary)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: Metric.tight)
            if facts.serviceEnabled {
                Image(systemName: "chevron.right")
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.tertiary)
            }
        }
    }

    private var characterSize: CGFloat { 32 }

    /// A second line only while Plug itself is on its way up. Trouble says
    /// more in its card, and all-is-well needs no more said.
    private var headerDetail: String? {
        let verdict = facts.verdict
        guard verdict.tone == .busy, situation.setup != .ready || situation.runtime != .running else { return nil }
        return verdict.detail
    }

    // MARK: - Servers

    /// Every server that needs nothing from you, as icons: the ones running,
    /// then the ones turned off, dimmed. Past two rows the rest are a number:
    /// the window lists them all.
    private var serversSection: some View {
        let servers = situation.settledServers + situation.offServers
        let shown = servers.count > shelfLimit ? Array(servers.prefix(shelfLimit - 1)) : servers
        return PanelSection(
            title: "Servers", detail: situation.runningSummary(stale: facts.stale),
            open: { send(.openWindow(.servers)) }
        ) {
            if !servers.isEmpty {
                LazyVGrid(
                    columns: [GridItem(.adaptive(minimum: Metric.panelTile, maximum: Metric.panelTile), spacing: Metric.panelTileGap)],
                    alignment: .leading,
                    spacing: Metric.panelTileGap
                ) {
                    ForEach(shown) { server in
                        Button { send(.reveal(server: server.name)) } label: {
                            ShelfTile(server: server)
                        }
                        .buttonStyle(.plain)
                        .help("\(server.name) · \(server.shelfNote)")
                        .accessibilityLabel("\(server.name), \(server.shelfNote)")
                        .transition(.scale(scale: 0.6).combined(with: .opacity))
                    }
                    if shown.count < servers.count {
                        Text("+\(servers.count - shown.count)")
                            .font(PanelType.small.weight(.semibold).monospacedDigit())
                            .foregroundStyle(.secondary)
                            .frame(width: Metric.panelTile, height: Metric.panelTile)
                            .background(.quaternary, in: RoundedRectangle(cornerRadius: Metric.smallCorner, style: .continuous))
                            .accessibilityLabel("\(servers.count - shown.count) more servers")
                    }
                }
            }
        }
    }

    /// Two rows of the panel's width.
    private var shelfLimit: Int { 16 }

    // MARK: - Clients

    private var clientsSection: some View {
        PanelSection(title: "Clients", open: { send(.openWindow(.clients)) }) {
            HStack(spacing: Metric.snug) {
                if !situation.connectedClients.isEmpty {
                    AppIconStack(clients: situation.connectedClients)
                }
                ViewThatFits(in: .horizontal) {
                    ForEach(situation.connectedSummaries, id: \.self) { summary in
                        Text(summary).lineLimit(1)
                    }
                }
                .font(PanelType.line)
                .foregroundStyle(situation.connectedApps == 0 ? Color.secondary : Color.primary)
                .accessibilityLabel(situation.connectedSummary)
            }
            .frame(minHeight: AppIconStack.size)
        }
    }

    // MARK: - Events

    /// Shown only once there is an event to speak of.
    @ViewBuilder private var eventsSection: some View {
        let events = facts.events
        if !events.isEmpty {
            let failing = events.filter(\.needsAttention).count
            PanelSection(title: "Events", open: { send(.openWindow(.events)) }) {
                HStack(spacing: Metric.snug) {
                    Circle()
                        .fill(failing > 0 ? StatusColor.needsYou : StatusColor.working)
                        .frame(width: 8, height: 8)
                        .frame(width: AppIconStack.size)
                    Text(PlugSituation.eventsSummary(count: events.count, failing: failing))
                        .font(PanelType.line)
                        .lineLimit(1)
                }
                .frame(minHeight: AppIconStack.size)
            }
        }
    }

    // MARK: - Activity

    /// The last tool call, on one line. A new one rolls in from below.
    private var activitySection: some View {
        PanelSection(title: "Activity", open: { send(.openWindow(.activity)) }) {
            Group {
                if let call = facts.call {
                    LatestCallLine(call: call)
                        .id(facts.callID)
                        .transition(.push(from: .bottom))
                } else {
                    LatestCallLine(call: nil)
                }
            }
            .frame(maxWidth: .infinity, minHeight: AppIconStack.size, alignment: .leading)
            .clipped()
        }
    }

    // MARK: - Footer

    private var footer: some View {
        HStack(spacing: Metric.tight) {
            Button { send(.openCurrentWindow) } label: {
                Label("Open Plug", icon: .show)
            }
            Spacer(minLength: 0)
            Button { send(.openWindow(.settings)) } label: {
                Label("Settings…", icon: .settings)
            }
            .labelStyle(.iconOnly)
            .keyboardShortcut(",", modifiers: .command)
            .help("Settings (⌘,)")
            Button(action: quit) {
                Label("Quit Plug", icon: .quit)
            }
            .labelStyle(.iconOnly)
            .keyboardShortcut("q", modifiers: .command)
            .help("Quit Plug (⌘Q)")
        }
        .buttonStyle(.accessoryBar)
        .font(PanelType.line)
        .padding(Metric.tight + Metric.hairline)
    }
}

// MARK: - Trouble

/// What the panel's card says: the servers that need something, and one plain
/// line with the thing to press. Worked out from the situation alone, so tests
/// can pin it.
struct PanelTrouble: Equatable {
    /// A row each for this many servers; the rest are counted.
    static let visibleServers = 3

    var servers: [ServerFacts] = []
    var note: String?
    var icon: PlugIcon.Kind?
    /// The one button to press, in Plug blue.
    var primary: Verdict.Button?
    var secondary: Verdict.Button?
    /// The colour washed behind the card: how bad the worst thing in it is.
    /// Nil for a card that only invites, such as adding a first server.
    var wash: Verdict.Tone?

    /// One server in trouble is the one thing to press, so its fix is blue.
    /// With several, no fix outranks another.
    var fixIsPrimary: Bool { servers.count == 1 && primary == nil }

    static func trouble(for situation: PlugSituation) -> PanelTrouble? {
        let verdict = PlugVerdict.verdict(for: situation)
        guard situation.setup == .ready else { return general(verdict) }
        switch situation.runtime {
        case .running:
            return servers(situation, verdict: verdict)
        case .stopped:
            return PanelTrouble(
                note: "Clients cannot reach servers", icon: .start, primary: verdict.primary, wash: .blocked
            )
        default:
            return general(verdict)
        }
    }

    private static func servers(_ situation: PlugSituation, verdict: Verdict) -> PanelTrouble? {
        if situation.activeServers.isEmpty {
            return PanelTrouble(note: "Add your first one", icon: .addServer, primary: verdict.primary)
        }
        let troubled = situation.troubledServers
        guard !troubled.isEmpty else { return nil }
        let stopped = troubled.contains { $0.health == .down }
        var card = PanelTrouble(
            servers: Array(troubled.prefix(visibleServers)), wash: stopped ? .blocked : .attention
        )
        guard troubled.count > 1 else { return card }
        let running = "\(situation.workingServers.count) of \(situation.activeServers.count) servers running"
        let hidden = troubled.count - card.servers.count
        card.note = hidden > 0 ? "and \(hidden) more · \(running)" : running
        card.icon = .checkup
        card.secondary = .init("Run Checkup", .checkup)
        return card
    }

    /// Plug itself needs something: permission, repair, a restart.
    private static func general(_ verdict: Verdict) -> PanelTrouble? {
        guard let primary = verdict.primary, verdict.tone == .attention || verdict.tone == .blocked else {
            return nil
        }
        return PanelTrouble(
            note: verdict.detail,
            icon: primary.intent == .repairInstallation ? .checkup : .start,
            primary: primary,
            secondary: verdict.secondary,
            wash: verdict.tone
        )
    }
}

private struct TroubleCard: View {
    let trouble: PanelTrouble
    let canFix: Bool
    let run: (PlugIntent) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(trouble.servers) { server in
                TroubleRow(server: server, prominent: trouble.fixIsPrimary, canFix: canFix, run: run)
            }
            if trouble.note != nil || trouble.primary != nil {
                if !trouble.servers.isEmpty {
                    Divider().padding(.vertical, Metric.rowGap)
                }
                summary
            }
        }
        .padding(.leading, Metric.tight + Metric.hairline)
        .padding(.trailing, Metric.snug)
        .padding(.vertical, Metric.rowGap)
        .background(
            RoundedRectangle(cornerRadius: Metric.corner, style: .continuous)
                .fill(trouble.wash.map { $0.color.opacity(StatusColor.wash) } ?? .clear)
        )
    }

    /// One plain line: a small picture, a few words, and what to press.
    private var summary: some View {
        HStack(spacing: Metric.snug) {
            if let icon = trouble.icon {
                PlugIcon(icon)
                    .foregroundStyle(.secondary)
                    .frame(width: Metric.panelTile, height: Metric.panelTile)
            }
            if let note = trouble.note {
                Text(note)
                    .font(PanelType.small)
                    .foregroundStyle(.secondary)
                    .lineLimit(3)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
            } else {
                Spacer(minLength: Metric.tight)
            }
            if let secondary = trouble.secondary {
                Button(secondary.title) { run(secondary.intent) }
            }
            if let primary = trouble.primary {
                Button(primary.title) { run(primary.intent) }
                    .buttonStyle(.borderedProminent)
            }
        }
        .frame(minHeight: TroubleRow.height)
    }
}

/// One server that needs something: what it is, what is wrong in a few words,
/// and its fix at the end of the row.
private struct TroubleRow: View {
    let server: ServerFacts
    let prominent: Bool
    let canFix: Bool
    let run: (PlugIntent) -> Void

    var body: some View {
        HStack(spacing: Metric.tight) {
            Button { run(.reveal(server: server.name)) } label: {
                HStack(spacing: Metric.snug) {
                    ServerGlyph(name: server.name, size: Metric.panelTile, status: server.health.color)
                    VStack(alignment: .leading, spacing: 1) {
                        Text(server.name)
                            .font(PanelType.line.weight(.medium))
                            .lineLimit(1)
                        Text(server.reason)
                            .font(PanelType.small)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                    Spacer(minLength: 0)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityElement(children: .ignore)
            .accessibilityLabel("\(server.name), \(server.reason)")
            .help(server.reason)

            fixControl
        }
        .frame(minHeight: Self.height)
    }

    static let height: CGFloat = 44

    @ViewBuilder private var fixControl: some View {
        if let cancel = server.cancelSignIn {
            WaitingDots()
            Button(cancel.title) { run(cancel.intent) }
                .accessibilityLabel("\(cancel.title), \(server.name)")
        } else if let fix = server.fix {
            Group {
                if prominent {
                    Button(fix.title) { run(fix.intent) }.buttonStyle(.borderedProminent)
                } else {
                    Button(fix.title) { run(fix.intent) }
                }
            }
            .disabled(!canFix)
            .accessibilityLabel("\(fix.title), \(server.name)")
        }
    }
}

// MARK: - Sections

/// One group in the panel: its name, which opens its page in the window, and
/// what it has to show.
private struct PanelSection<Content: View>: View {
    let title: String
    var detail: String?
    let open: () -> Void
    @ViewBuilder var content: Content

    var body: some View {
        VStack(alignment: .leading, spacing: Metric.tight) {
            Button(action: open) {
                HStack(spacing: Metric.rowGap) {
                    Text(title)
                        .fontWeight(.semibold)
                    Spacer(minLength: Metric.tight)
                    if let detail {
                        Text(detail)
                            .lineLimit(1)
                            .contentTransition(.numericText())
                    }
                    Image(systemName: "chevron.right")
                        .font(.system(size: 10, weight: .semibold))
                        .foregroundStyle(.tertiary)
                }
                .font(PanelType.small)
                .foregroundStyle(.secondary)
                .contentShape(Rectangle())
            }
            .buttonStyle(QuietRowButtonStyle())
            .padding(.horizontal, Metric.tight)
            .help("Show \(title)")
            content
                .padding(.horizontal, Metric.panelInset)
        }
    }
}

// MARK: - Lines

/// One server on the shelf. Off is the same tile with the colour taken away.
/// The section's line already says how many are running, so only a server
/// still on its way up carries a dot, as in the window's list.
private struct ShelfTile: View {
    let server: ServerFacts

    var body: some View {
        ServerGlyph(
            name: server.name, size: Metric.panelTile,
            status: server.enabled && server.health != .working ? server.health.color : nil
        )
        .saturation(server.enabled ? 1 : 0)
        .opacity(server.enabled ? (server.health == .working ? 1 : 0.5) : 0.45)
    }
}

extension ServerFacts {
    /// What the shelf says about a server when you point at it.
    var shelfNote: String {
        guard enabled else { return "Off" }
        return health == .working ? toolCountText : health.label
    }
}

/// The last tool call: a dot for whether it worked, what ran, where, and how
/// long it took. Nil is a panel that has seen no calls yet.
private struct LatestCallLine: View {
    let call: CallFacts?

    var body: some View {
        HStack(spacing: Metric.snug) {
            Circle()
                .fill(dot)
                .frame(width: 8, height: 8)
                .frame(width: AppIconStack.size)
            if let call {
                ToolName(call.tool, failed: call.failed, boxed: true)
                if let server = call.server {
                    Text(server)
                        .font(PanelType.small)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .layoutPriority(1)
                }
                Spacer(minLength: Metric.tight)
                Text(call.failed ? call.result : call.duration)
                    .font(PanelType.small.monospacedDigit())
                    .foregroundStyle(.tertiary)
                    .fixedSize()
            } else {
                Text("No activity yet")
                    .font(PanelType.line)
                    .foregroundStyle(.secondary)
                Spacer(minLength: 0)
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(spoken)
    }

    private var dot: Color {
        guard let call else { return StatusColor.quiet.opacity(0.5) }
        if call.failed { return StatusColor.stopped }
        return call.cancelled ? StatusColor.quiet : StatusColor.working
    }

    private var spoken: String {
        guard let call else { return "No activity yet" }
        return "\(call.tool)\(call.server.map { ", \($0)" } ?? ""), \(call.result), \(call.spokenDuration)"
    }
}

/// Up to three connected clients as one stack, each icon over the edge of
/// the next, the way a row of faces shows who liked a post. They are the
/// size of a server's tile.
private struct AppIconStack: View {
    static let size = Metric.panelTile
    private static let overlap: CGFloat = 11
    private static let gap: CGFloat = 1

    let clients: [ConnectedClient]

    var body: some View {
        let shown = Array(clients.prefix(3).enumerated())
        HStack(spacing: -Self.overlap) {
            ForEach(shown, id: \.offset) { index, client in
                AppGlyph(target: client.target, name: client.name, appPath: client.appPath, size: Self.size)
                    .mask { if index == 0 { Rectangle() } else { cutout } }
                    .zIndex(Double(shown.count - index))
            }
        }
        .accessibilityHidden(true)
    }

    /// Everything but the corner the icon in front covers, and a sliver
    /// more. The gap between two icons is the panel itself showing through,
    /// so it is right on any background, glass included.
    private var cutout: some View {
        Rectangle()
            .overlay(alignment: .leading) {
                RoundedRectangle(cornerRadius: Self.size * 0.26, style: .continuous)
                    .frame(width: Self.size + Self.gap * 2, height: Self.size + Self.gap * 2)
                    .offset(x: Self.overlap - Self.size - Self.gap)
                    .blendMode(.destinationOut)
            }
            .compositingGroup()
    }
}
