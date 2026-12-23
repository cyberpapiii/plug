import AppKit
import PlugIPC
import SwiftUI

/// What the Add Client sheet offers, apart from how it is drawn.
enum AddClient {
    /// Which client is being added.
    enum Choice: Hashable {
        /// One Plug knows how to set up, by its link target.
        case app(String)
        /// One that lives on someone else's servers, by name.
        case hosted(String)
        /// Anything else.
        case other
    }

    /// How the client reaches Plug.
    enum Way: String, CaseIterable, Identifiable {
        case onThisMac = "On This Mac"
        case network = "Over the Network"

        var id: String { rawValue }

        var caption: String {
            switch self {
            case .onThisMac: "Runs Plug's command, with no sign-in. Clients on this Mac only."
            case .network: "Uses Plug's address and a sign-in you approve. Works from anywhere."
            }
        }
    }

    /// What the sheet does once a client and a way are chosen.
    enum Step: Equatable {
        /// Plug writes itself into the client's settings.
        case write(target: String)
        /// The client already reaches Plug this way.
        case done(target: String)
        /// The person pastes Plug's command into the client.
        case command
        /// The person pastes Plug's address into the client.
        case address
        /// The client is elsewhere and Plug has no address it can reach.
        case unreachable
    }

    /// Clients that run on someone else's servers.
    static let hosted = ["ChatGPT", "Claude on the web or phone"]

    /// The clients found on this Mac, by name.
    static func found(_ apps: [LinkableApp]) -> [LinkableApp] { sorted(apps.filter(\.detected)) }

    /// The clients Plug knows and did not find here.
    static func notFound(_ apps: [LinkableApp]) -> [LinkableApp] { sorted(apps.filter { !$0.detected }) }

    private static func sorted(_ apps: [LinkableApp]) -> [LinkableApp] {
        apps.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
    }

    /// A hosted client can only come in over the network.
    static func ways(for choice: Choice) -> [Way] {
        if case .hosted = choice { return [.network] }
        return Way.allCases
    }

    static func step(_ choice: Choice, way: Way, apps: [LinkableApp], address: String?) -> Step {
        switch choice {
        case let .app(target):
            guard let app = apps.first(where: { $0.target == target }), app.detected || app.linked else {
                // Plug will not write settings for a client it cannot find.
                return way == .onThisMac ? .command : .address
            }
            let linkedWay: Way? = app.linked ? (app.overNetwork ? .network : .onThisMac) : nil
            return linkedWay == way ? .done(target: target) : .write(target: target)
        case .hosted:
            return address.map(reachesBeyondThisMac) == true ? .address : .unreachable
        case .other:
            return way == .onThisMac ? .command : .address
        }
    }

    /// True when the address reaches Plug from outside this Mac.
    static func reachesBeyondThisMac(_ address: String) -> Bool {
        guard let host = URL(string: address)?.host()?.lowercased() else { return false }
        return !["localhost", "127.0.0.1", "::1", "[::1]"].contains(host)
    }

    /// What to do with the address.
    static func addressAdvice(_ address: String, name: String?) -> String {
        let place = name.map { "In \($0)" } ?? "In the client"
        let reach = reachesBeyondThisMac(address) ? "" : " It works only on this Mac."
        return "\(place), add a connector or MCP server and paste this address. Plug then opens a page asking you to approve it.\(reach)"
    }

    /// What the key of a client the owner made up starts with.
    /// `testdata/draft_rules.json` holds it and `customTarget` to the daemon.
    static let customPrefix = "custom:"

    /// The target a client the owner named connects as, which is also the
    /// key its name is stored under. Nil when the name has nothing to make
    /// one from. The daemon accepts lowercase letters, digits and hyphens.
    static func customTarget(named name: String) -> String? {
        let slug = name.lowercased().unicodeScalars
            .map { ("a"..."z").contains($0) || ("0"..."9").contains($0) ? String($0) : "-" }
            .joined()
            .split(separator: "-", omittingEmptySubsequences: true)
            .joined(separator: "-")
            .prefix(40)
        return slug.isEmpty ? nil : customPrefix + slug
    }

    /// What follows Plug's command. A target makes the client its own row;
    /// a server gives it that server alone.
    static func arguments(target: String?, server: String? = nil) -> [String] {
        ["connect"] + (target.map { ["--client", $0] } ?? []) + (server.map { ["--server", $0] } ?? [])
    }

    /// The settings entry most clients take, for pasting whole.
    static func settingsEntry(command: String, target: String? = nil, server: String? = nil) -> String {
        entry(["command": command, "args": arguments(target: target, server: server)], server: server)
    }

    static func settingsEntry(address: String, server: String? = nil) -> String {
        entry(["url": address], server: server)
    }

    private static func entry(_ plug: [String: Any], server: String?) -> String {
        let data = try? JSONSerialization.data(
            withJSONObject: ["mcpServers": [server ?? "plug": plug]],
            options: [.prettyPrinted, .sortedKeys, .withoutEscapingSlashes]
        )
        return data.flatMap { String(data: $0, encoding: .utf8) } ?? ""
    }
}

/// How a client that lost its sign-in gets it back. Only the client can start
/// one, so the app says where.
enum ClientSignIn {
    /// The command that signs a client in to Plug, for a client that has
    /// one. Plug can run it; every other client signs in from inside itself.
    static func command(target: String) -> String? {
        target == "codex-cli" ? "codex mcp login plug" : nil
    }

    static func steps(target: String, name: String) -> String {
        switch target {
        case "codex-cli": "In Terminal, run codex mcp login plug."
        case "claude-code": "In Claude Code, type /mcp, choose plug, then Authenticate."
        default: "Open \(name) and use Plug from there."
        }
    }

    static func about(target: String, name: String) -> String {
        "Its sign-in ended, so it cannot use Plug. "
            + (command(target: target) == nil ? steps(target: target, name: name) : "Press Sign In.")
            + " Then approve it in your browser, or turn this off to remove it."
    }
}

/// Adding a client is two steps: which client, shown as the apps they are,
/// then how it connects, with one button or one thing to paste.
struct AddClientView: View {
    let model: AppModel
    /// Nil while the first step is showing.
    @State private var choice: AddClient.Choice?
    var editing: LinkableApp?
    @State private var picking = false
    @State private var selected: Set<String> = []
    private var selection: [String] { picking ? selected.sorted() : [] }
    @State private var way = AddClient.Way.onThisMac
    @State private var copied: String?
    /// What the owner calls a client Plug has no entry for.
    @State private var name = ""
    @State private var failure: SheetFailure?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    /// The list of clients scrolls once it is taller than this.
    private static let listHeight: CGFloat = 340

    private var apps: [LinkableApp] { model.actions.connectableApps }
    private var address: String? { model.snapshot.clientAddress }
    private var chosen: AddClient.Choice { choice ?? .other }
    private var ways: [AddClient.Way] { AddClient.ways(for: chosen) }
    private var chosenWay: AddClient.Way { ways.contains(way) ? way : ways[0] }
    private var command: String {
        BundledPlug.executable?.path ?? "/Applications/Plug.app/\(PlugPaths.bundledBinary)"
    }

    private var chosenName: String? {
        switch chosen {
        case let .app(target): apps.first { $0.target == target }?.name
        case let .hosted(name): name
        case .other: nil
        }
    }

    var body: some View {
        SheetFrame(
            title: editing == nil ? "Add Client" : "Change Servers",
            subtitle: "An app that uses your servers, like Claude or Cursor.",
            failure: failure,
            extra: {
                if choice != nil && editing == nil {
                    Button("Back") {
                        choice = nil
                        copied = nil
                        failure = nil
                    }
                }
            }
        ) {
            ZStack(alignment: .top) {
                if choice == nil {
                    clients.transition(.step(.leading))
                } else {
                    connect.transition(.step(.trailing))
                }
            }
            .clipped()
        }
        .animation(reduceMotion ? nil : .snappy(duration: 0.32), value: choice)
        .task {
            if let editing { pick(.app(editing.target)) }
            await model.actions.loadConnectableApps()
        }
    }

    // MARK: - Step 1: which client

    private var clients: some View {
        // A short list takes only the room it needs; a long one scrolls.
        ViewThatFits(in: .vertical) {
            clientRows
            ScrollView { clientRows }
        }
        .frame(maxHeight: Self.listHeight)
        .padding(.horizontal, Metric.roomy - Metric.snug)
    }

    private var clientRows: some View {
        VStack(alignment: .leading, spacing: Metric.hairline) {
            // The ones that do not use Plug yet come first: they are why
            // someone opened this.
            let here = AddClient.found(apps)
            let found = here.filter { !$0.linked } + here.filter(\.linked)
            let notFound = AddClient.notFound(apps)
            if !found.isEmpty {
                heading("On This Mac", first: true)
                ForEach(found) { app in
                    clientRow(.app(app.target), target: app.target, name: app.name, usesPlug: app.linked)
                }
            }
            heading("On the Web", first: found.isEmpty)
            ForEach(AddClient.hosted, id: \.self) { name in
                clientRow(.hosted(name), target: name, name: name)
            }
            if !notFound.isEmpty {
                heading("Not Found on This Mac")
                ForEach(notFound) { app in
                    clientRow(.app(app.target), target: app.target, name: app.name)
                }
            }
            Divider()
                .padding(.horizontal, Metric.snug)
                .padding(.vertical, Metric.tight)
            Button { pick(.other) } label: {
                HStack(spacing: Metric.snug) {
                    PlugIcon(.add, size: Metric.rowGlyph).foregroundStyle(.secondary)
                    Text("Another Client")
                    Spacer(minLength: Metric.snug)
                    PlugIcon(.show).foregroundStyle(.tertiary)
                }
            }
            .buttonStyle(QuietRowButtonStyle())
        }
    }

    private func heading(_ text: String, first: Bool = false) -> some View {
        SectionLabel(text: text)
            .padding(.horizontal, Metric.snug)
            .padding(.top, first ? 0 : Metric.regular)
            .padding(.bottom, Metric.hairline)
    }

    private func clientRow(
        _ choice: AddClient.Choice,
        target: String,
        name: String,
        usesPlug: Bool = false
    ) -> some View {
        Button { pick(choice) } label: {
            HStack(spacing: Metric.snug) {
                AppGlyph(target: target, name: name, size: Metric.rowGlyph)
                Text(name).fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: Metric.snug)
                if usesPlug {
                    Text("Uses Plug")
                        .font(PanelType.small)
                        .foregroundStyle(.secondary)
                }
                PlugIcon(.show).foregroundStyle(.tertiary)
            }
        }
        .buttonStyle(QuietRowButtonStyle())
    }

    private func pick(_ picked: AddClient.Choice) {
        copied = nil
        failure = nil
        let current = apps.first { picked == .app($0.target) } ?? editing
        selected = Set(current?.linkedServers ?? [])
        picking = !selected.isEmpty
        way = current?.overNetwork == true ? .network : .onThisMac
        choice = picked
    }

    // MARK: - Step 2: how it connects

    private var connect: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: Metric.snug) {
                if chosen == .other {
                    if let customTarget {
                        AppGlyph(target: customTarget, name: name, size: Metric.glyphSlot)
                    } else {
                        PlugIcon(.add, size: Metric.glyphSlot).foregroundStyle(.secondary)
                    }
                    Text("Another Client").font(.title3.weight(.semibold))
                } else if let chosenName {
                    AppGlyph(target: chosenTarget, name: chosenName, size: Metric.glyphSlot)
                    Text(chosenName)
                        .font(.title3.weight(.semibold))
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            .padding(.horizontal, Metric.roomy)

            Form {
                if namesIt || ways.count > 1 {
                    Section {
                        if namesIt {
                            TextField("Name", text: $name, prompt: Text("What you call it"))
                                .onChange(of: name) { copied = nil }
                            if let customTarget {
                                LabeledContent("Icon") {
                                    Button("Choose…") {
                                        IconStore.shared.chooseIcon(for: IconStore.key(client: customTarget))
                                    }
                                }
                            }
                        }
                        if ways.count > 1 {
                            VStack(alignment: .leading, spacing: Metric.rowGap) {
                                Picker("Connects", selection: $way) {
                                    ForEach(ways) { Text($0.rawValue).tag($0) }
                                }
                                .pickerStyle(.segmented)
                                caption(chosenWay.caption)
                            }
                        }
                    }
                }
                Section {
                    Picker("Gets", selection: $picking) {
                        Text("All of Plug").tag(false)
                        Text("Pick servers").tag(true)
                    }.pickerStyle(.segmented)
                    if picking {
                        ForEach(model.situation.servers.map(\.name).sorted(), id: \.self) { name in
                            Toggle(name, isOn: Binding(
                                get: { selected.contains(name) },
                                set: { on in
                                    if on { selected.insert(name) } else { selected.remove(name) }
                                }
                            )).toggleStyle(.checkbox)
                        }
                        caption(chosenWay == .network
                            ? "Each server has its own address and sign-in."
                            : "Each server appears under its own name and shares its connection with Plug.")
                    }
                }
                Section {
                    if picking && selected.isEmpty { caption("Choose at least one server.") }
                    else { step }
                }
            }
            .formStyle(.grouped)
            .fixedSize(horizontal: false, vertical: true)
        }
    }

    private var chosenTarget: String {
        switch chosen {
        case let .app(target): target
        case let .hosted(name): name
        case .other: ""
        }
    }

    private var nextStep: AddClient.Step {
        let step = AddClient.step(chosen, way: chosenWay, apps: apps, address: address)
        if case let .done(target) = step,
           Set(apps.first(where: { $0.target == target })?.linkedServers ?? []) != Set(selection) {
            return .write(target: target)
        }
        return step
    }

    @ViewBuilder private var step: some View {
        switch nextStep {
        case let .write(target):
            let name = chosenName ?? target
            HStack(spacing: Metric.snug) {
                caption("Update \(name)'s MCP settings. Other connectors stay in place.")
                Spacer(minLength: 0)
                if model.actions.busyApps.contains(target) {
                    WaitingDots()
                } else {
                    Button(editing == nil ? "Add to \(name)" : "Save") {
                        Task { await model.actions.setAppLinked(target, true, overNetwork: chosenWay == .network, servers: selection) }
                    }
                    .buttonStyle(.borderedProminent)
                }
            }
        case let .done(target):
            let name = chosenName ?? target
            Label {
                Text(chosenWay == .network
                    ? "\(name) uses Plug. Restart it, then sign in: \(ClientSignIn.steps(target: target, name: name))"
                    : "\(name) uses Plug. Restart it to see your servers.")
                    .fixedSize(horizontal: false, vertical: true)
            } icon: {
                PlugIcon(.worked).foregroundStyle(StatusColor.working)
            }
            .transition(.opacity)
        case .command:
            ForEach(picking ? selection : [""], id: \.self) { name in
                let server = name.isEmpty ? nil : name
                let args = [command] + AddClient.arguments(target: customTarget, server: server)
                paste(label: server ?? "Command", value: args.map(Self.quote).joined(separator: " "),
                      entry: AddClient.settingsEntry(command: command, target: customTarget, server: server))
            }
            caption("\(notFoundNote)Add each command in the client's MCP settings. \(namingNote)")
        case .address:
            if let address {
                ForEach(picking ? selection : [""], id: \.self) { name in
                    let server = name.isEmpty ? nil : name
                    if let endpoint = server.map({ ServerName.address(of: $0, under: address) }) ?? address {
                        paste(label: server ?? "Address", value: endpoint, entry: AddClient.settingsEntry(address: endpoint, server: server))
                    }
                }
                caption("\(notFoundNote)\(AddClient.addressAdvice(address, name: chosenName)) \(namingNote)")
            } else {
                caption("Plug is not running. Start it, then open this again.")
            }
        case .unreachable:
            caption("\(chosenName ?? "This client") cannot reach Plug until you set up remote access.")
        }
    }

    /// Said for a client Plug knows and cannot find here.
    private var notFoundNote: String {
        if case .app = chosen, let chosenName { return "Plug cannot find \(chosenName) on this Mac, so set it up yourself. " }
        return ""
    }

    /// A client Plug has no entry for is named here when it runs Plug's
    /// command, which can carry the name. An address cannot.
    private var namesIt: Bool { chosen == .other && chosenWay == .onThisMac }

    private var customTarget: String? { namesIt ? AddClient.customTarget(named: name) : nil }

    private var namingNote: String {
        guard chosen == .other else { return "" }
        return customTarget == nil
            ? "Once it connects, name it and pick its icon in Clients."
            : "It appears in Clients with that name and icon once it connects."
    }

    /// The name is stored when the command is copied, so the client has it
    /// the first time it connects.
    private func keepName() {
        guard let customTarget else { return }
        let name = name.trimmingCharacters(in: .whitespacesAndNewlines)
        failure = nil
        Task {
            do {
                try await model.actions.nameClient(key: customTarget, name: name)
            } catch {
                failure = SheetFailure(
                    reason: "Plug could not keep the name: \(error.localizedDescription)",
                    advice: Explain.advice(for: error)
                )
            }
        }
    }

    private static func quote(_ word: String) -> String {
        if word.allSatisfy({ $0.isLetter || $0.isNumber || "-_/.".contains($0) }) { return word }
        return "'" + word.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    private func paste(label: String, value: String, entry: String) -> some View {
        VStack(alignment: .leading, spacing: Metric.tight) {
            // The whole value shows, however long: it is the thing to paste.
            Text(label)
            Text(value)
                .font(PanelType.code)
                .textSelection(.enabled)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(Metric.snug)
                .nativeInsetSurface(.insetFill)
                .accessibilityLabel(label)
                .accessibilityValue(value)
            HStack(spacing: Metric.snug) {
                Spacer(minLength: 0)
                copyButton("Copy", value)
                copyButton("Copy as Settings", entry)
            }
        }
    }

    private func copyButton(_ title: String, _ text: String) -> some View {
        Button(copied == text ? "Copied" : title) {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(text, forType: .string)
            copied = text
            keepName()
        }
    }

    private func caption(_ text: String) -> some View {
        Text(text)
            .font(.callout)
            .foregroundStyle(.secondary)
            .fixedSize(horizontal: false, vertical: true)
    }
}
