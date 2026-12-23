import AppKit
import PlugIPC
import SwiftUI

extension SettingsPage {
    var icon: PlugIcon.Kind {
        switch self {
        case .general: .settings
        case .permissions: .locked
        case .checkup: .checkup
        case .advanced: .advanced
        }
    }

    var tint: Color {
        switch self {
        case .general: TileColor.settings
        case .permissions: TileColor.permissions
        case .checkup: TileColor.checkup
        case .advanced: TileColor.advanced
        }
    }
}

/// Everything a person owns about Plug, opened from Plug at the top of the
/// sidebar. The pages are one line each with a coloured tile, as in Rex; a
/// page that needs the person says so with a mark at the end of its line.
/// Plug's own status is on General, so it is not said again in this list.
struct SettingsView: View {
    let model: AppModel
    @Bindable var router: Router
    let settings: SettingsState
    let run: (PlugIntent) -> Void
    @AppStorage(NotificationService.preferenceKey) private var notify = false
    @Environment(\.splitPane) private var pane
    @Environment(\.windowSeen) private var windowSeen

    var body: some View {
        ListDetail {
            List(selection: Binding(
                get: { router.place.settingsPage },
                set: { if let page = $0 { router.place.settingsPage = page } }
            )) {
                ForEach(SettingsPage.allCases) { page in
                    SettingsPageRow(page: page, mark: mark(for: page))
                        .tag(page)
                        .listRowSeparator(.hidden)
                }
            }
        } detail: {
            Group {
                switch router.place.settingsPage {
                case .general:
                    GeneralPage(model: model, settings: settings, run: run)
                case .permissions:
                    PermissionsPage(model: model, settings: settings, notify: notify)
                case .checkup:
                    CheckupPage(settings: settings)
                case .advanced:
                    AdvancedPage(model: model, run: run)
                }
            }
            .id(router.place.settingsPage)
        }
        .pageSubtitle(nil)
        // Read when the section is opened or comes back on screen, when Plug
        // is turned on or off, and when the person comes back from System
        // Settings, where the login item is allowed. Only the list does it,
        // so it is asked once and not once per column.
        .task(id: pane == .detail ? nil : SystemRead(seen: windowSeen, serviceEnabled: model.serviceEnabled)) {
            guard pane != .detail, windowSeen else { return }
            await settings.readSystem()
        }
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            guard pane != .detail, windowSeen else { return }
            Task { await settings.readSystem() }
        }
    }

    private struct SystemRead: Equatable {
        let seen: Bool
        let serviceEnabled: Bool
    }

    /// What a page's line ends with, if anything: a page that needs the
    /// person, or a checkup that came back clean.
    private func mark(for page: SettingsPage) -> SettingsPageRow.Mark? {
        switch page {
        case .permissions:
            let off = settings.permissionsTurnedOff(serviceEnabled: model.serviceEnabled, notify: notify)
            return off > 0 ? .needsYou(off == 1 ? "1 permission turned off" : "\(off) permissions turned off") : nil
        case .checkup:
            if settings.checking { return .working }
            if let error = settings.checkupError { return .needsYou(error) }
            guard let report = settings.checkup else { return nil }
            return report.troubled.isEmpty ? .passed(report.checkup.headline) : .needsYou(report.checkup.headline)
        case .advanced:
            return (model.snapshot.restartPending ?? []).isEmpty ? nil : .needsYou("Restart Plug to use your changes")
        case .general:
            return nil
        }
    }
}

/// One page of Settings in the list: its tile and its name on one line, and
/// at the end a mark when the page has news.
private struct SettingsPageRow: View {
    enum Mark: Equatable {
        case needsYou(String)
        case passed(String)
        case working
    }

    let page: SettingsPage
    let mark: Mark?

    var body: some View {
        HStack(spacing: Metric.snug) {
            PlaceTile(page.icon, color: page.tint, size: Metric.rowGlyph)
            Text(page.rawValue)
            Spacer(minLength: Metric.tight)
            switch mark {
            case let .needsYou(why):
                StatusDisc(.needsYou, color: StatusColor.needsYou, size: Metric.inlineGlyph)
                    .help(why)
            case let .passed(why):
                StatusDisc(.worked, color: StatusColor.working, size: Metric.inlineGlyph)
                    .help(why)
            case .working:
                ProgressView().controlSize(.small)
            case nil:
                EmptyView()
            }
        }
        .frame(minHeight: 24)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(spoken)
    }

    private var spoken: String {
        switch mark {
        case let .needsYou(why), let .passed(why): "\(page.rawValue), \(why)"
        case .working: "\(page.rawValue), checking"
        case nil: page.rawValue
        }
    }
}

/// How Plug is doing, in the words the Settings list and the Plug page share.
enum PlugStatusLine {
    static func text(runtime: PlugSituation.Runtime, uptime: UInt64) -> String {
        switch runtime {
        case .running: Uptime.short(uptime).map { "Running for \($0)" } ?? "Running"
        case .starting: "Connecting"
        case .reconnecting: "Reconnecting"
        case .restarting: "Restarting"
        case .versionMismatch: "Restart needed"
        case .unresponsive: "Not responding"
        case .stopped: "Not running"
        case .off: "Off"
        }
    }
}

/// The top of the Checkup page: its tile, its name, and one line about it.
private struct PageHeader<Controls: View>: View {
    let page: SettingsPage
    let subtitle: String
    @ViewBuilder var controls: Controls

    var body: some View {
        DetailHeader(title: page.rawValue, subtitle: subtitle) {
            PlaceTile(page.icon, color: page.tint, size: Metric.glyphSlot)
        } controls: {
            controls
        }
    }
}

// MARK: - General

/// Plug itself first, as Rex opens its settings on its server: whether it
/// runs and for how long, Restart and Turn Off, and the address other
/// clients use. Then how Plug starts and speaks up, its updates, and its files.
private struct GeneralPage: View {
    let model: AppModel
    let settings: SettingsState
    let run: (PlugIntent) -> Void
    @AppStorage(NotificationService.preferenceKey) private var notify = false
    @State private var keepsInMenuBar = MenuBarPresence.standard.keeps
    @State private var automaticUpdates = UpdateService.shared.checksAutomatically

    var body: some View {
        DetailForm {
            Section {
                ServiceHero(model: model, run: run)
            } footer: {
                Text("Plug keeps serving your clients after you close the window or quit.")
            }
            ClientAddressSection(model: model)
            Section(heading: "Startup") {
                Toggle("Open at login", isOn: Binding(
                    get: { settings.loginItems.opensAtLogin },
                    set: { settings.setLoginItem($0) }
                ))
                if settings.loginItemFailed {
                    LabeledContent {
                        Button("Open Login Items…") { DaemonServiceManager.shared.openLoginItemSettings() }
                    } label: {
                        Text("macOS needs you to allow this in System Settings.")
                            .foregroundStyle(.secondary)
                    }
                }
                Toggle(isOn: $keepsInMenuBar) {
                    Text("Keep in menu bar")
                    Text("Keeps the icon there while Plug serves, even if something hides it.")
                }
                .onChange(of: keepsInMenuBar) { _, keeps in
                    MenuBarPresence.standard.keeps = keeps
                }
            }
            Section(heading: "Notifications") {
                Toggle(isOn: $notify) {
                    Text("Show notifications")
                    Text(settings.notificationsDenied
                        ? "Allow Plug in System Settings > Notifications."
                        : "When a server needs sign-in or a new client connects.")
                }
                .onChange(of: notify) { _, enabled in
                    guard enabled else { return }
                    Task {
                        let allowed = await NotificationService.shared.requestAuthorization()
                        settings.notificationsDenied = !allowed
                        if !allowed { notify = false }
                        await settings.readSystem()
                    }
                }
            }
            Section(heading: "Updates") {
                Toggle("Check for updates automatically", isOn: $automaticUpdates)
                    .onChange(of: automaticUpdates) { _, enabled in
                        UpdateService.shared.checksAutomatically = enabled
                    }
                LabeledContent("Version") {
                    HStack(spacing: Metric.tight) {
                        VersionText(model: model)
                        Button("Check Now…") { run(.checkForUpdates) }
                            .disabled(!UpdateService.shared.canCheckForUpdates)
                    }
                }
            }
            FilesSection(model: model, settings: settings, run: run)
        }
    }
}

/// Plug at the top of its page, as Rex puts its server: the app's icon, its
/// name, whether it is running and for how long with the details a click
/// away, and its two actions, Restart and a red Turn Off. It reads the model
/// itself, so Plug's state redraws this card and not the page.
private struct ServiceHero: View {
    let model: AppModel
    let run: (PlugIntent) -> Void
    @Environment(\.windowSeen) private var windowSeen
    @State private var showsDetails = false
    @State private var confirmingOff = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        let runtime = model.situation.runtime
        HStack(spacing: Metric.snug) {
            Image(nsImage: NSApp.applicationIconImage)
                .resizable()
                .interpolation(.high)
                .frame(width: Metric.glyphSlot, height: Metric.glyphSlot)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Metric.hairline) {
                Text("Plug")
                    .font(.title3.weight(.semibold))
                    .accessibilityAddTraits(.isHeader)
                HStack(spacing: Metric.rowGap) {
                    Text(subtitle(runtime))
                        .foregroundStyle(.secondary)
                        .contentTransition(reduceMotion ? .identity : .numericText())
                        .animation(reduceMotion ? nil : .snappy, value: subtitle(runtime))
                    if runtime != .off {
                        Button { showsDetails.toggle() } label: {
                            Image(systemName: "info.circle")
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                        .help("Details")
                        .accessibilityLabel("Plug details")
                        .popover(isPresented: $showsDetails, arrowEdge: .bottom) {
                            ServiceDetails(model: model)
                        }
                    }
                }
            }
            .layoutPriority(1)
            Spacer(minLength: Metric.tight)
            HStack(spacing: Metric.tight) {
            if Self.isSettling(runtime), windowSeen {
                WaitingDots()
            }
            if runtime == .off {
                // The menu bar panel has the same switch; this is the window's.
                Button("Turn On") { run(.setServiceEnabled(true)) }
                    .buttonStyle(.borderedProminent)
                    .disabled(model.gate.isChangingService)
            } else {
                Button("Restart") { run(.restartService) }
                    .help("Reconnects every server. Clients pick Plug back up on their own.")
                    .disabled(runtime == .restarting || model.gate.isChangingService)
                Button("Turn Off…") { confirmingOff = true }
                    .buttonStyle(DestructiveCapsuleStyle())
                    .disabled(model.gate.isChangingService || model.gate.isRestartingService)
            }
            }
            // The buttons keep their width; a long status wraps instead.
            .fixedSize()
        }
        .padding(.vertical, Metric.hairline)
        .confirmationDialog("Turn off Plug?", isPresented: $confirmingOff, titleVisibility: .visible) {
            Button("Turn Off", role: .destructive) { run(.setServiceEnabled(false)) }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("Connected clients lose access to every server until you turn Plug on again. Your settings stay saved.")
        }
    }

    private func subtitle(_ runtime: PlugSituation.Runtime) -> String {
        runtime == .off
            ? "Off. Clients cannot reach any server."
            : PlugStatusLine.text(runtime: runtime, uptime: model.snapshot.uptimeSecs)
    }

    private static func isSettling(_ runtime: PlugSituation.Runtime) -> Bool {
        switch runtime {
        case .starting, .reconnecting, .restarting: true
        case .running, .versionMismatch, .unresponsive, .stopped, .off: false
        }
    }
}

// MARK: - Checkup

private struct CheckupPage: View {
    let settings: SettingsState
    @State private var showsPassingChecks = false

    var body: some View {
        DetailForm {
            Section {
                PageHeader(page: .checkup, subtitle: subtitle) {
                    HStack(spacing: Metric.tight) {
                        if settings.checking { WaitingDots() }
                        Button(settings.checkup == nil ? "Run Checkup" : "Run Again") {
                            Task { await settings.runCheckup() }
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(settings.checking)
                    }
                }
                if let error = settings.checkupError {
                    ProblemNote(title: "The checkup could not run", reason: error, failed: true)
                }
            }
            if let report = settings.checkup {
                if !report.troubled.isEmpty {
                    Section(heading: "Needs You") {
                        ForEach(report.troubled) { CheckRow(check: $0) }
                    }
                }
                if !report.passed.isEmpty {
                    Section {
                        DisclosureGroup(passedTitle(report), isExpanded: $showsPassingChecks) {
                            ForEach(report.passed) { CheckRow(check: $0) }
                        }
                    }
                }
            }
        }
    }

    private var subtitle: String {
        if settings.checking { return "Checking Plug, its servers, and this Mac…" }
        if let report = settings.checkup { return report.checkup.headline }
        return "Finds problems with Plug, its servers, and this Mac."
    }

    private func passedTitle(_ report: CheckupReport) -> String {
        report.passed.count == 1 ? "1 check passed" : "\(report.passed.count) checks passed"
    }
}

/// One checked thing: a glyph for the outcome, a plain title, the detail,
/// and what to do when it did not pass.
private struct CheckRow: View {
    let check: Check

    var body: some View {
        // A state disc leading the row, as Rex lists its states.
        HStack(alignment: .firstTextBaseline, spacing: Metric.snug) {
            StatusDisc(icon, color: color, size: Metric.rowGlyph)
                .alignmentGuide(.firstTextBaseline) { $0[VerticalAlignment.center] + 4 }
            VStack(alignment: .leading, spacing: Metric.hairline) {
                Text(check.title)
                Text(check.message)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                if let fix {
                    // The fix can carry a command in backticks.
                    Text((try? AttributedString(markdown: fix)) ?? AttributedString(fix))
                        .font(.subheadline)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
            }
            Spacer(minLength: 0)
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("\(check.title), \(spokenResult). \(check.message)\(fix.map { " \($0)" } ?? "")")
    }

    /// What to do about it, for a check that did not pass.
    private var fix: String? {
        check.result == .pass ? nil : check.fix
    }

    private var icon: PlugIcon.Kind {
        switch check.result {
        case .pass: .worked
        case .warn: .needsYou
        case .fail: .stopped
        }
    }

    private var color: Color {
        switch check.result {
        case .pass: StatusColor.working
        case .warn: StatusColor.needsYou
        case .fail: StatusColor.stopped
        }
    }

    private var spokenResult: String {
        switch check.result {
        case .pass: "passed"
        case .warn: "warning"
        case .fail: "problem"
        }
    }
}

// MARK: - Permissions

/// What Plug itself needs from macOS, and whether it has it. A row with
/// nothing to fix says so and offers nothing.
private struct PermissionsPage: View {
    let model: AppModel
    let settings: SettingsState
    let notify: Bool

    var body: some View {
        let permissions = settings.permissions(serviceEnabled: model.serviceEnabled, notify: notify)
        DetailForm {
            Section {
                PermissionRow(
                    title: "Run in the background",
                    detail: "Keeps Plug serving when its window is closed.",
                    icon: .servers,
                    tint: TileColor.servers,
                    allowance: permissions.background,
                    idle: "Not needed while Plug is off",
                    fix: "Open Login Items…"
                ) { DaemonServiceManager.shared.openLoginItemSettings() }
                PermissionRow(
                    title: "Open at login",
                    detail: "Puts Plug in the menu bar when you log in.",
                    icon: .start,
                    tint: .purple,
                    allowance: permissions.login,
                    idle: "Off",
                    fix: "Open Login Items…"
                ) { DaemonServiceManager.shared.openLoginItemSettings() }
                PermissionRow(
                    title: "Notifications",
                    detail: "Tells you when a server needs sign-in or a new client connects.",
                    icon: .events,
                    tint: TileColor.events,
                    allowance: permissions.notifications,
                    idle: "Off",
                    fix: "Open Notifications…"
                ) {
                    if let url = URL(string: "x-apple.systempreferences:com.apple.Notifications-Settings.extension") {
                        NSWorkspace.shared.open(url)
                    }
                }
            } footer: {
                Text("Sign-ins and keys stay in your Keychain; when macOS asks, choose Always Allow. Servers that read your Mac's data have their own permissions in Privacy & Security.")
            }
        }
    }
}

/// One thing Plug needs from macOS: what it is for, where it stands, and the
/// way to System Settings when the person has turned it off there.
private struct PermissionRow: View {
    let title: String
    let detail: String
    let icon: PlugIcon.Kind
    let tint: Color
    /// Nil while Plug is not using it.
    let allowance: SystemAllowance?
    let idle: String
    let fix: String
    let open: () -> Void

    var body: some View {
        HStack(spacing: Metric.snug) {
            PlaceTile(icon, color: tint, size: Metric.rowGlyph)
            VStack(alignment: .leading, spacing: Metric.hairline) {
                Text(title)
                Text(detail)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .layoutPriority(1)
            Spacer(minLength: Metric.tight)
            switch allowance {
            case .allowed:
                Text("Allowed").foregroundStyle(.secondary)
                StatusDisc(.worked, color: StatusColor.working, size: Metric.inlineGlyph)
            case .turnedOff:
                Button(fix, action: open)
                StatusDisc(.needsYou, color: StatusColor.needsYou, size: Metric.inlineGlyph)
            case .notAsked:
                Text("Not asked yet").foregroundStyle(.secondary)
            case nil:
                Text(idle).foregroundStyle(.secondary)
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("\(title), \(spokenState)")
    }

    private var spokenState: String {
        switch allowance {
        case .allowed: "allowed"
        case .turnedOff: "turned off"
        case .notAsked: "not asked yet"
        case nil: idle
        }
    }
}

// MARK: - Files

/// What sits behind the ⓘ beside Plug's status: the few facts someone
/// checking on Plug asks for, as Rex shows its server's.
private struct ServiceDetails: View {
    let model: AppModel

    var body: some View {
        let snapshot = model.snapshot
        let situation = model.situation
        Grid(alignment: .leadingFirstTextBaseline, horizontalSpacing: Metric.regular, verticalSpacing: Metric.tight) {
            row("Version", model.displayVersion)
            if snapshot.uptimeSecs > 0 {
                row("Started", Date(timeIntervalSinceNow: -TimeInterval(snapshot.uptimeSecs))
                    .formatted(date: .abbreviated, time: .shortened))
            }
            row("Servers", "\(situation.workingServers.count) running of \(situation.activeServers.count)")
            row("Tools", "\(situation.totalTools)")
            row("Clients connected", "\(situation.connectedApps)")
        }
        .padding(Metric.regular)
        .frame(minWidth: 240, alignment: .leading)
    }

    private func row(_ label: String, _ value: String) -> some View {
        GridRow {
            Text(label).foregroundStyle(.secondary)
            Text(value).textSelection(.enabled)
        }
    }
}

/// The address a client without a switch here is given, with a button that
/// copies it, as Rex shows its remote address.
private struct ClientAddressSection: View {
    let model: AppModel
    @State private var copied = false

    var body: some View {
        if let address = model.snapshot.clientAddress, !address.isEmpty {
            Section {
                LabeledContent {
                    Button {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(address, forType: .string)
                        copied = true
                        AccessibilityNotification.Announcement("Address copied").post()
                    } label: {
                        Label(copied ? "Copied" : "Copy", icon: copied ? .worked : .copy)
                    }
                    .help("Copy the address")
                    .task(id: copied) {
                        guard copied else { return }
                        try? await Task.sleep(for: .seconds(1.5))
                        copied = false
                    }
                } label: {
                    Text("Address for other clients")
                    Text(address)
                        .textSelection(.enabled)
                        .truncationMode(.middle)
                }
            }
        }
    }
}

/// Plug's version. A view of its own, so a new answer from Plug redraws this
/// line and not the page around it.
private struct VersionText: View {
    let model: AppModel

    var body: some View {
        Text(model.displayVersion)
            .textSelection(.enabled)
    }
}

/// Where Plug keeps its settings and its logs.
private struct FilesSection: View {
    let model: AppModel
    let settings: SettingsState
    let run: (PlugIntent) -> Void

    var body: some View {
        Section {
            LabeledContent {
                HStack(spacing: Metric.tight) {
                    Button("Reload") { run(.reloadConfiguration) }
                        .help("Reload after you edit the settings file by hand")
                        .disabled(!model.canMutate)
                    Button("Show in Finder") {
                        if let url = settings.configURL {
                            NSWorkspace.shared.activateFileViewerSelecting([url])
                        }
                    }
                    .disabled(settings.configURL == nil)
                }
            } label: {
                Text("Settings file")
                Text(settings.configURL.map { ($0.path as NSString).abbreviatingWithTildeInPath } ?? "Looking…")
                    .truncationMode(.middle)
                    .textSelection(.enabled)
            }
            LabeledContent {
                Button("Show in Finder") { run(.openLogs) }
            } label: {
                Text("Logs")
                Text((PlugPaths.logs.path as NSString).abbreviatingWithTildeInPath)
                    .truncationMode(.middle)
                    .textSelection(.enabled)
            }
        } header: {
            SectionLabel(text: "Files")
        } footer: {
            Text("Reload after editing the settings file by hand.")
        }
    }
}

/// How long Plug has run, as Rex says how long its server has: "24m",
/// "3h 5m", "2d 4h". Nothing before the first minute, while Plug settles.
enum Uptime {
    static func short(_ seconds: UInt64) -> String? {
        let minutes = seconds / 60
        guard minutes > 0 else { return nil }
        if minutes < 60 { return "\(minutes)m" }
        let hours = minutes / 60
        if hours < 24 { return minutes % 60 == 0 ? "\(hours)h" : "\(hours)h \(minutes % 60)m" }
        return hours % 24 == 0 ? "\(hours / 24)d" : "\(hours / 24)d \(hours % 24)h"
    }
}

// MARK: - Advanced

/// What most people never need, each in one plain line: reaching Plug from
/// other devices, where keys are kept, and what is still being tried. A
/// change that waits for Plug to start again says so at the top.
private struct AdvancedPage: View {
    let model: AppModel
    let run: (PlugIntent) -> Void

    var body: some View {
        let snapshot = model.snapshot
        let remote = snapshot.remote ?? RemoteAccess(publicBaseUrl: nil, authMode: .automatic, signIn: .nothing)
        DetailForm {
            if !(snapshot.restartPending ?? []).isEmpty {
                Section {
                    RestartNote(run: run)
                        .disabled(!model.canMutate)
                }
            }
            OtherDevicesSection(remote: remote, canMutate: model.canMutate, run: run)
            if remote.signIn == .oauth {
                PasskeysSection(passkeys: snapshot.ownerPasskeys ?? [], canMutate: model.canMutate, run: run)
            }
            KeysSection(servers: snapshot.keysInFile ?? [], canMutate: model.canMutate, run: run)
            ExperimentalSection(
                modern: snapshot.modernProtocol ?? ModernProtocol(clients: false, servers: false),
                canMutate: model.canMutate,
                run: run
            )
        }
    }
}

/// The address a tunnel gives Plug, and what a device has to show to use it.
private struct OtherDevicesSection: View {
    let remote: RemoteAccess
    let canMutate: Bool
    let run: (PlugIntent) -> Void
    /// The address as it is being typed.
    @State private var draft = ""
    @FocusState private var typing: Bool

    var body: some View {
        Section {
            LabeledContent("Public address") {
                TextField("Public address", text: $draft, prompt: Text("https://plug.example.com"))
                    .labelsHidden()
                    .multilineTextAlignment(.trailing)
                    .focused($typing)
                    .onSubmit(save)
                    .onChange(of: typing) { if !typing { save() } }
            }
            Picker(selection: Binding(
                get: { remote.authMode },
                set: { run(.setRemoteAccess(publicURL: remote.publicBaseUrl, authMode: $0)) }
            )) {
                Text("Automatic").tag(DeviceSignIn.automatic)
                Text("Passkey").tag(DeviceSignIn.oauth)
                Text("Key").tag(DeviceSignIn.bearer)
                // Never offered, only shown when the file already says so.
                if remote.authMode == .nothing {
                    Text("Nothing").tag(DeviceSignIn.nothing)
                }
            } label: {
                Text("Devices sign in with")
                Text(Self.note(remote))
            }
        } header: {
            SectionLabel(text: "Other Devices")
        } footer: {
            Text("To use Plug from another computer or a cloud app, reach this Mac through a tunnel such as Cloudflare Tunnel, and enter the tunnel's address.")
        }
        .disabled(!canMutate)
        .onAppear { draft = remote.publicBaseUrl ?? "" }
        .onChange(of: remote.publicBaseUrl) { if !typing { draft = remote.publicBaseUrl ?? "" } }
    }

    private func save() {
        let typed = draft.trimmingCharacters(in: .whitespaces)
        guard typed != (remote.publicBaseUrl ?? "") else { return }
        run(.setRemoteAccess(publicURL: typed.isEmpty ? nil : typed, authMode: remote.authMode))
    }

    /// What a device is asked for, once Automatic is worked out.
    static func note(_ remote: RemoteAccess) -> String {
        switch remote.signIn {
        case .oauth: "You approve each new device with your passkey."
        case .bearer: "Each device uses Plug's key."
        case .nothing, .automatic:
            remote.authMode == .nothing
                ? "Anyone who can reach Plug can use it."
                : "Only this Mac can reach Plug, so nothing is asked."
        }
    }
}

/// The passkeys that approve new devices. Adding one happens in the
/// browser, where the Mac or a phone makes it.
private struct PasskeysSection: View {
    let passkeys: [OwnerPasskey]
    let canMutate: Bool
    let run: (PlugIntent) -> Void
    @State private var removing: OwnerPasskey?

    var body: some View {
        Section {
            if passkeys.isEmpty {
                Text("No passkey yet. Add one before a device signs in.")
                    .foregroundStyle(.secondary)
            }
            ForEach(passkeys) { passkey in
                LabeledContent {
                    Button("Remove…") { removing = passkey }
                } label: {
                    Text(passkey.label)
                    Text(Self.note(passkey))
                }
            }
            Button("Add Passkey…") { run(.addOwnerPasskey) }
        } header: {
            SectionLabel(text: "Passkeys")
        } footer: {
            Text("Adding one opens your browser, where this Mac or your phone makes the passkey.")
        }
        .disabled(!canMutate)
        .confirmationDialog(
            "Remove this passkey?",
            isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } }),
            titleVisibility: .visible,
            presenting: removing
        ) { passkey in
            Button("Remove", role: .destructive) {
                run(.removeOwnerPasskey(id: passkey.credentialId, last: passkeys.count == 1))
            }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text(passkeys.count == 1
                ? "It is your only passkey. Until you add another, no new device can sign in."
                : "Devices you approved stay signed in.")
        }
    }

    static func note(_ passkey: OwnerPasskey) -> String {
        let added = Date(timeIntervalSince1970: TimeInterval(passkey.createdAt))
            .formatted(date: .abbreviated, time: .omitted)
        guard let used = passkey.lastUsedAt else { return "Added \(added), not used yet" }
        let ago = RelativeDateTimeFormatter().localizedString(
            for: Date(timeIntervalSince1970: TimeInterval(used)), relativeTo: .now
        )
        return "Added \(added), last used \(ago)"
    }
}

/// Whether any key is still written in the settings file, and the button
/// that moves them all to the Keychain.
private struct KeysSection: View {
    let servers: [String]
    let canMutate: Bool
    let run: (PlugIntent) -> Void

    var body: some View {
        Section {
            if servers.isEmpty {
                HStack(spacing: Metric.snug) {
                    StatusDisc(.worked, color: StatusColor.working, size: Metric.inlineGlyph)
                    Text("No keys are written in the settings file.")
                }
            } else {
                LabeledContent {
                    Button("Move to Keychain") { run(.moveKeysToKeychain) }
                        .disabled(!canMutate)
                } label: {
                    Text(servers.count == 1
                        ? "1 server keeps its key in the settings file"
                        : "\(servers.count) servers keep their keys in the settings file")
                    Text(ListFormatter.localizedString(byJoining: servers))
                }
            }
        } header: {
            SectionLabel(text: "Keys")
        } footer: {
            Text("In the Keychain, a key can't be read by anyone who opens the settings file.")
        }
    }
}

/// The newer MCP version, for clients and for servers apart, since either
/// side may be the one that misbehaves.
private struct ExperimentalSection: View {
    let modern: ModernProtocol
    let canMutate: Bool
    let run: (PlugIntent) -> Void

    var body: some View {
        Section {
            Toggle(isOn: Binding(
                get: { modern.clients },
                set: { run(.setModernProtocol(clients: $0, servers: modern.servers)) }
            )) {
                Text("Newest MCP for clients")
                Text("Clients that speak the July 2026 version of MCP may use it.")
            }
            Toggle(isOn: Binding(
                get: { modern.servers },
                set: { run(.setModernProtocol(clients: modern.clients, servers: $0)) }
            )) {
                Text("Newest MCP for servers")
                Text("Servers that speak it may use it too.")
            }
        } header: {
            SectionLabel(text: "Experimental")
        } footer: {
            Text("Still being tried. If a client or server stops working, turn these off.")
        }
        .disabled(!canMutate)
    }
}
