import PlugIPC
import SwiftUI

/// Everything about one client. Its icon, its name, its switch and its two
/// settings are the first thing on the page; the servers it can use follow.
struct ClientDetail: View {
    let entry: ClientEntry
    var linkedApp: LinkableApp?
    var changeServers: (() -> Void)?
    let tools: ToolCatalog
    /// The places the Runs on menu offers.
    let places: [String]
    let canMutate: Bool
    /// How this kind of client is given its tools. Nil for a client Plug
    /// cannot link, which gets every tool.
    var toolLoading: ClientToolLoading?
    /// A change to how clients get their tools waits for a restart.
    var toolLoadingWaits = false
    let run: (PlugIntent) -> Void
    let press: (ClientEntry.Press) -> Void
    /// The name as it is being typed.
    @State private var draft: String
    @FocusState private var naming: Bool
    /// A place being typed, while the sheet that asks for it is up.
    @State private var newPlace: String?
    /// The servers whose tools are showing.
    @State private var opened: Set<String> = []

    init(
        entry: ClientEntry,
        linkedApp: LinkableApp? = nil,
        changeServers: (() -> Void)? = nil,
        tools: ToolCatalog,
        places: [String],
        canMutate: Bool,
        toolLoading: ClientToolLoading? = nil,
        toolLoadingWaits: Bool = false,
        run: @escaping (PlugIntent) -> Void,
        press: @escaping (ClientEntry.Press) -> Void
    ) {
        self.entry = entry
        self.linkedApp = linkedApp
        self.changeServers = changeServers
        self.tools = tools
        self.places = places
        self.canMutate = canMutate
        self.toolLoading = toolLoading
        self.toolLoadingWaits = toolLoadingWaits
        self.run = run
        self.press = press
        _draft = State(initialValue: entry.name)
    }

    var body: some View {
        DetailForm {
            if let asking = entry.asking {
                Section {
                    question(asking)
                }
            }

            Section {
                header
                if let linkedApp, linkedApp.linked, let changeServers {
                    LabeledContent("Gets") {
                        Text(linkedApp.linkedServers.isEmpty ? "All of Plug" : linkedApp.linkedServers.joined(separator: ", ") + ", each on its own")
                        Button("Change…", action: changeServers).disabled(!canMutate)
                    }
                }
                if let command = entry.signInCommand {
                    ProblemNote(
                        title: "\(entry.name) needs to sign in again.",
                        actionTitle: "Sign In",
                        action: { run(.signInClient(name: entry.name, command: command)) }
                    )
                    .disabled(!canMutate)
                }
                if let key = entry.placeKey, entry.group != .notUsing {
                    runsOn(key: key)
                }
                if let toolLoading, entry.group != .notUsing, linkedApp?.linkedServers.isEmpty != false {
                    loadingPicker(toolLoading)
                    if toolLoadingWaits {
                        RestartNote(run: run)
                            .disabled(!canMutate)
                    }
                }
                if let access = entry.access, !access.servers.isEmpty {
                    Toggle(isOn: Binding(
                        get: { !access.onlyAllowed },
                        set: { run(.setClientAllowList(key: access.key, on: !$0)) }
                    )) {
                        Text("Include new servers")
                        Text(access.onlyAllowed
                            ? "New servers stay off for this client until you turn them on."
                            : "New servers are on for this client right away.")
                    }
                    .disabled(!canMutate)
                }
                if let forget = entry.forget {
                    Button("Forget Now", role: .destructive) { press(forget) }
                        .disabled(!canMutate)
                }
            } footer: {
                Text(entry.about)
            }

            if let access = entry.access {
                Section {
                    if access.servers.isEmpty {
                        Text("No servers yet").foregroundStyle(.secondary)
                    } else {
                        // The servers this client can have first; the ones
                        // turned off in Plug after them, since no client can.
                        ForEach(access.servers.filter(\.enabled)) { server in
                            serverRow(server, access: access)
                        }
                        ForEach(access.servers.filter { !$0.enabled }) { server in
                            serverRow(server, access: access)
                        }
                    }
                } header: {
                    SectionLabel(text: "Servers")
                } footer: {
                    Text(Self.note(for: access))
                }
            }
        }
    }

    /// The icon is a menu and the name is a field, so both change where they
    /// are shown.
    private var header: some View {
        HStack(spacing: Metric.snug) {
            Menu {
                IconMenu(key: entry.glyph.iconKey)
            } label: {
                ClientGlyph(glyph: entry.glyph, large: true)
            }
            // A borderless menu draws its label as a template, and the icon
            // came out as a grey letter. As a plain button it keeps its colour.
            .menuStyle(.button)
            .buttonStyle(.plain)
            .menuIndicator(.hidden)
            .fixedSize()
            .frame(width: Metric.glyphSlot, height: Metric.glyphSlot)
            .help("Change the icon")
            .accessibilityLabel("Icon of \(entry.name)")
            VStack(alignment: .leading, spacing: Metric.hairline) {
                if let key = entry.renameKey {
                    HStack(spacing: Metric.tight) {
                        TextField("Name", text: $draft, prompt: Text(entry.originalName))
                            .textFieldStyle(.plain)
                            .labelsHidden()
                            .font(.title3.weight(.semibold))
                            // As wide as the name, so the pencil sits beside it.
                            .fixedSize()
                            .focused($naming)
                            .onSubmit { rename(key) }
                            .onChange(of: naming) { if !naming { rename(key) } }
                            .disabled(!canMutate)
                            .help("Click to rename. Only Plug shows this name.")
                        PlugIcon(.edit, size: 14)
                            .foregroundStyle(.tertiary)
                            .accessibilityHidden(true)
                    }
                } else {
                    Text(entry.name)
                        .font(.title3.weight(.semibold))
                        .lineLimit(3)
                        .fixedSize(horizontal: false, vertical: true)
                        .accessibilityAddTraits(.isHeader)
                }
                Text(entry.status.text)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .layoutPriority(1)
            Spacer(minLength: Metric.tight)
            ClientSwitch(entry: entry, canMutate: canMutate, press: press)
        }
        .padding(.vertical, Metric.hairline)
    }

    /// An empty name, or the client's own, goes back to the client's own.
    private func rename(_ key: String) {
        let typed = draft.trimmingCharacters(in: .whitespaces)
        let name = typed == entry.originalName ? "" : typed
        if typed.isEmpty { draft = entry.originalName }
        guard (name.isEmpty ? entry.originalName : name) != entry.name else { return }
        run(.renameClient(key: key, name: name))
    }

    /// One question, asked once: a new sign-in gave a name that earlier ones
    /// gave, and only the owner knows whether it is one of them.
    private func question(_ asking: ClientEntry.Asking) -> some View {
        VStack(alignment: .leading, spacing: Metric.tight) {
            Text("New sign-in \(asking.when). Which client is this?")
                .font(.callout.weight(.medium))
            Text("It calls itself \(entry.originalName), like others here. Pick one and this sign-in takes over its name and choices, and the old sign-in is removed.")
                .font(PanelType.small)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            HStack {
                ForEach(asking.choices) { choice in
                    Button(choice.name) { press(.replace(old: choice.signIn, new: asking.signIn)) }
                }
                Button("A New Client") { press(.keep(asking.signIn)) }
            }
            .disabled(!canMutate)
        }
    }

    /// Whether the client gets every tool at once or finds them as it needs
    /// them. Its own way is offered only to a client that has one.
    private func loadingPicker(_ loading: ClientToolLoading) -> some View {
        let now = loading.setting == .automatic ? loading.automatic : loading.setting
        return Picker(selection: Binding(
            get: { loading.setting },
            set: { run(.setToolLoading(target: loading.target, setting: $0)) }
        )) {
            Text("Automatic (\(Self.loadingName(loading.automatic)))").tag(ToolLoading.automatic)
            Divider()
            Text(Self.loadingName(.standard)).tag(ToolLoading.standard)
            Text(Self.loadingName(.bridge)).tag(ToolLoading.bridge)
            if loading.automatic == .native || loading.setting == .native {
                Text(Self.loadingName(.native)).tag(ToolLoading.native)
            }
        } label: {
            Text("Tools")
            Text(Self.loadingNote(now, client: entry.name))
        }
        .disabled(!canMutate)
        .help("Applies to every connection from this kind of client.")
    }

    static func loadingName(_ mode: ToolLoading) -> String {
        switch mode {
        case .bridge: "Search When Needed"
        case .native: "Its Own Way"
        case .standard, .automatic: "All at Once"
        }
    }

    static func loadingNote(_ mode: ToolLoading, client: String) -> String {
        switch mode {
        case .bridge: "Plug gives \(client) a search, and loads only the tools it asks for."
        case .native: "\(client) loads the tools it needs by itself."
        case .standard, .automatic: "Every tool is listed from the start."
        }
    }

    /// Where the client runs: the places already in use, or a new one.
    private func runsOn(key: String) -> some View {
        LabeledContent("Runs on") {
            Menu(entry.hasOwnPlace ? entry.place : "Not Set") {
                ForEach(places, id: \.self) { place in
                    Button(place) { run(.setClientPlace(key: key, place: place)) }
                }
                if !places.isEmpty { Divider() }
                Button("New Place…") { newPlace = "" }
                if entry.hasOwnPlace {
                    Button("Not Set") { run(.setClientPlace(key: key, place: "")) }
                }
            }
            .fixedSize()
            .disabled(!canMutate)
        }
        .alert("Where does \(entry.name) run?", isPresented: Binding(
            get: { newPlace != nil },
            set: { if !$0 { newPlace = nil } }
        )) {
            TextField("Work laptop", text: Binding(get: { newPlace ?? "" }, set: { newPlace = $0 }))
            Button("Save") {
                let place = (newPlace ?? "").trimmingCharacters(in: .whitespaces)
                if !place.isEmpty { run(.setClientPlace(key: key, place: place)) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("Clients are listed under the computer they run on.")
        }
    }

    /// One server's switch for this client, and under it, when opened, a
    /// switch for each of its tools.
    @ViewBuilder private func serverRow(_ server: ConfiguredServer, access: ClientAccess) -> some View {
        let serverOn = access.isOn(server: server.name)
        let own = tools.tools(for: server.name).filter(\.isOn)
        let off = access.offCount(among: own)
        let isOpen = opened.contains(server.name) && server.enabled && serverOn && !own.isEmpty
        HStack(spacing: Metric.tight) {
            Button {
                if isOpen { opened.remove(server.name) } else { opened.insert(server.name) }
            } label: {
                Image(systemName: "chevron.right")
                    .font(PanelType.small.weight(.semibold))
                    .rotationEffect(.degrees(isOpen ? 90 : 0))
                    .frame(width: 12)
            }
            .buttonStyle(.borderless)
            .foregroundStyle(.secondary)
            .opacity(server.enabled && serverOn && !own.isEmpty ? 1 : 0)
            // Kept for its width, so names line up; with nothing to open it
            // is not a control at all.
            .disabled(!(server.enabled && serverOn && !own.isEmpty))
            .accessibilityHidden(!(server.enabled && serverOn && !own.isEmpty))
            .accessibilityLabel(isOpen ? "Hide \(server.name) Tools" : "Show \(server.name) Tools")
            .help(isOpen ? "Hide Tools" : "Show Tools")
            ServerGlyph(name: server.name).opacity(server.enabled ? 1 : 0.4)
            Text(server.name)
            Spacer(minLength: Metric.tight)
            if !server.enabled {
                // Off in Plug, so no client can use it, and a switch here
                // would do nothing.
                Text("Off in Plug")
                    .font(.callout)
            } else {
                if serverOn, off > 0 {
                    Text(off == 1 ? "1 tool off" : "\(off) tools off")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
                serverSwitch(server, isOn: serverOn, access: access)
            }
        }
        .foregroundStyle(server.enabled ? .primary : .secondary)
        if isOpen {
            ForEach(own) { tool in
                toolRow(tool, access: access)
            }
        }
    }

    private func serverSwitch(_ server: ConfiguredServer, isOn serverOn: Bool, access: ClientAccess) -> some View {
        Toggle(
            server.name,
            isOn: Binding(
                get: { serverOn },
                set: {
                    run(
                        access.onlyAllowed
                            ? .setClientServerAllowed(key: access.key, server: server.name, allowed: $0)
                            : .setClientServerBlocked(key: access.key, server: server.name, blocked: !$0)
                    )
                }
            )
        )
        .labelsHidden()
        .toggleStyle(.switch)
        .controlSize(.mini)
        .disabled(!canMutate)
    }

    private func toolRow(_ tool: ToolFacts, access: ClientAccess) -> some View {
        let state = access.state(of: tool)
        return HStack(spacing: Metric.tight) {
            ToolName(tool.shortName, dimmed: state != .on)
                .help(tool.summary ?? tool.shortName)
            Spacer(minLength: Metric.tight)
            if case let .offByRule(rule) = state {
                Label("Off by rule", icon: .locked)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .help("A rule in the settings file (\(rule)) keeps this tool from this client. Remove the rule to turn it back on.")
            } else {
                Toggle(
                    tool.shortName,
                    isOn: Binding(
                        get: { state == .on },
                        set: {
                            run(
                                access.isListedSingly(tool)
                                    ? .setClientToolAllowed(key: access.key, tool: tool.name, allowed: $0)
                                    : .setClientToolBlocked(key: access.key, tool: tool.name, blocked: !$0)
                            )
                        }
                    )
                )
                .labelsHidden()
                .toggleStyle(.switch)
                .controlSize(.mini)
                .disabled(!canMutate)
            }
        }
        .padding(.leading, 44)
    }

    static func note(for access: ClientAccess) -> String {
        access.isRemote
            ? "Turn off a server, or open it to turn off single tools."
            : "Hides tools from this client's list. Not a security lock."
    }
}
