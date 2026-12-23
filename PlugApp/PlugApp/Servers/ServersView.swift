import PlugIPC
import SwiftUI

/// The workbench. Servers that need something come first, because that is why
/// the window is open; everything healthy sits underneath, quiet.
struct ServersView: View {
    let model: AppModel
    @Bindable var router: Router
    @Binding var search: String
    let run: (PlugIntent) -> Void
    /// The server being removed, while the app asks first.
    @State private var removing: String?
    /// Its name, kept so the question still reads right while it closes.
    @State private var removingName = ""

    var body: some View {
        SectionPage(
            model: model,
            loading: "Loading servers",
            isEmpty: AppSection.servers.isEmpty(in: model),
            hasNoMatches: visibleNames.isEmpty,
            search: search,
            run: run
        ) {
            EmptyPage(
                title: "No Servers",
                message: "Add one and every connected client can use it.",
                actionTitle: "Add Server…",
                actionIntent: .present(.addServer),
                secondaryTitle: "Import Servers…",
                secondaryIntent: .present(.importServers),
                run: run
            )
        } content: {
            list
        }
        .pageSubtitle(serverSummary)
        .sectionAddButton("Add Server", help: "Add a server", disabled: !model.canMutate) {
            run(.present(.addServer))
        }
        .keepSelectionVisible(in: visibleNames, selection: $router.place.server)
        .confirmationDialog(
            "Remove \(removingName)?",
            isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } }),
            titleVisibility: .visible,
            presenting: removing
        ) { name in
            Button("Remove", role: .destructive) {
                if router.place.server == name { router.place.server = nil }
                run(.removeServer(name))
            }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text("Your clients lose its tools. Add it again to get them back.")
        }
    }

    private func askToRemove(_ name: String) {
        removingName = name
        removing = name
    }

    private var selected: ServerFacts? {
        model.situation.servers.first { $0.name == router.place.server }
    }

    /// Servers on the left, the selected one in full on the right. A server is
    /// always selected, so the right side is never an empty placeholder.
    private var list: some View {
        ListDetail {
            List(selection: $router.place.server) {
                ForEach(groups, id: \.title) { group($0.title, servers: $0.servers) }
            }
            .onDeleteCommand {
                if model.canMutate, let name = router.place.server { askToRemove(name) }
            }
        } detail: {
            if let selected {
                ServerDetailView(
                    model: model,
                    server: selected,
                    query: search,
                    router: router,
                    run: run,
                    onRemove: { askToRemove(selected.name) }
                )
                .id(selected.name)
            } else {
                NoSelection(item: "Server", icon: .servers)
            }
        }
    }

    /// The groups the list shows, in its order, without the empty ones.
    private var groups: [(title: String, servers: [ServerFacts])] {
        let situation = model.situation
        return [
            ("Needs Attention", matching(situation.troubledServers)),
            ("Starting", matching(situation.startingServers)),
            ("Running", matching(situation.workingServers)),
            ("Off", matching(situation.offServers)),
        ].filter { !$0.servers.isEmpty }
    }

    private var visibleNames: [String] { groups.flatMap(\.servers).map(\.name) }

    @ViewBuilder
    private func group(_ title: String, servers: [ServerFacts]) -> some View {
        ListGroupHeader(title)
        ForEach(servers) { server in
            ServerListRow(server: server)
                .tag(server.name)
                .contextMenu {
                    if model.canMutate {
                        ServerActions(server: server, run: run)
                        Divider()
                    }
                    IconMenu(key: IconStore.key(server: server.name))
                    if model.canMutate {
                        Divider()
                        Button("Rename…") { run(.present(.renameServer(server.name))) }
                        Button("Remove Server…", role: .destructive) { askToRemove(server.name) }
                    }
                }
        }
        .listRowSeparator(.hidden)
    }

    private var serverSummary: String? {
        guard model.hasLoadedSnapshot else { return nil }
        return model.situation.countsSummary(stale: model.dataIsStale)
    }

    /// A search keeps a server whose name matches, and one that has a tool
    /// matching, so a tool can be found without knowing which server has it.
    private func matching(_ servers: [ServerFacts]) -> [ServerFacts] {
        let query = search.trimmingCharacters(in: .whitespaces)
        guard !query.isEmpty else { return servers }
        let withTools = model.toolCatalog.servers(withToolsMatching: query)
        return servers.filter {
            $0.name.localizedCaseInsensitiveContains(query) || withTools.contains($0.name)
        }
    }
}

/// A server as a row: its icon, its name, and what it offers. The group it
/// sits in already says whether it is running, so only a server that is not
/// running as it should carries a state glyph.
private struct ServerListRow: View {
    let server: ServerFacts

    var body: some View {
        HStack(spacing: Metric.tight) {
            ServerGlyph(name: server.name)
                .opacity(server.enabled ? 1 : 0.4)
            Text(server.name)
                .lineLimit(2)
                .fixedSize(horizontal: false, vertical: true)
                .foregroundStyle(server.enabled ? .primary : .secondary)
            Spacer(minLength: Metric.tight)
            if server.enabled, server.health != .working {
                StatusGlyph(health: server.health)
            }
            if let trailing {
                Text(trailing)
                    .font(.callout.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .layoutPriority(1)
            }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(
            server.health == .working
                ? "\(server.name), \(server.health.label), \(server.toolCountText)"
                : "\(server.name), \(server.health.label)"
        )
    }

    private var trailing: String? {
        if server.health == .working { return server.toolCountText }
        if server.health.needsAttention { return server.health.label }
        return nil
    }
}

/// The same verbs everywhere a server can be acted on.
struct ServerActions: View {
    let server: ServerFacts
    let run: (PlugIntent) -> Void

    var body: some View {
        if server.health == .signInNeeded {
            Button("Sign In") { run(.signIn(server: server.name)) }
        }
        if server.enabled {
            Button("Restart") { run(.restartServer(server.name)) }
            Button("Turn Off") { run(.setServerEnabled(server.name, false)) }
        } else {
            Button("Turn On") { run(.setServerEnabled(server.name, true)) }
        }
        Button("Edit…") { run(.present(.editServer(server.name))) }
    }
}
