import PlugIPC
import SwiftUI

/// Who can use Plug. Every client is one row: its icon, its name, and a mark
/// when it is connected or needs you. Its switch and everything else about
/// it, its servers, its name, what it has open, is beside the list when the
/// row is selected, as it is for a server.
struct ClientsView: View {
    let model: AppModel
    @Bindable var router: Router
    @Binding var search: String
    let run: (PlugIntent) -> Void
    @Environment(\.splitPane) private var pane
    @Environment(\.windowSeen) private var windowSeen

    @State private var editing: LinkableApp?
    private var names: ClientNames { model.clientNames }

    /// The network client whose access is being removed, while the app asks
    /// first.
    @State private var revoking: Revoking?
    /// The new sign-ins the owner has said which client they are, one id per
    /// line.
    @AppStorage("answeredClientSignIns") private var answeredSignIns = ""

    private var answered: Set<String> { Set(answeredSignIns.split(separator: "\n").map(String.init)) }

    /// Keeps the ids of clients that still exist, so the list cannot grow
    /// without end.
    private func answer(_ id: String) {
        let live = Set(model.snapshot.downstreamClients.map(\.clientId))
        answeredSignIns = answered.intersection(live).union([id]).sorted().joined(separator: "\n")
    }

    private func press(_ press: ClientEntry.Press) {
        switch press {
        case let .run(intent):
            run(intent)
        case let .askToRevoke(id, name):
            revoking = Revoking(id: id, name: name)
        case let .replace(old, new):
            run(.replaceClient(old: old, new: new))
            answer(new.clientId)
        case let .keep(signIn):
            answer(signIn.clientId)
        }
    }

    private struct Revoking {
        let id: String
        let name: String
    }

    private func access(key: String, name: String, isRemote: Bool = false) -> ClientAccess {
        ClientAccess(
            key: key,
            name: name,
            isRemote: isRemote,
            servers: model.snapshot.configuredServers,
            blocks: model.snapshot.clientBlocks ?? []
        )
    }

    /// Server choices for an app on this Mac, stored under the name its link
    /// was written for. An app that reaches Plug over the network sends its
    /// requests under its grant instead, and is offered them in its row under
    /// Over the Network; a choice made here would not reach it.
    private func access(to app: LinkableApp, sessions: [LiveSession]) -> ClientAccess? {
        guard app.linked || !sessions.isEmpty else { return nil }
        let overNetwork = app.overNetwork
            || sessions.contains { $0.ownAccessKey != app.target }
        guard !overNetwork else { return nil }
        return access(key: app.target, name: names.name(forKey: app.target) ?? app.name)
    }

    /// How the kind of client behind `entry` is given its tools. Plug picks
    /// it by the kind of client, on this Mac or over the network alike; a
    /// client of a kind Plug does not know has none.
    static func toolLoading(for entry: ClientEntry, in snapshot: OperatorSnapshot) -> ClientToolLoading? {
        let target = switch entry.glyph {
        case let .app(target, _, _), let .grant(target, _): target
        }
        return snapshot.toolLoading?.first { $0.target == target }
    }

    var body: some View {
        let entries = self.entries
        return SectionPage(
            model: model,
            loading: "Loading clients",
            isEmpty: entries.isEmpty,
            search: search,
            run: run
        ) {
            if model.actions.isLoadingConnectableApps {
                LoadingPage(message: "Loading clients")
            } else if let error = model.actions.connectableAppsError {
                PagePane {
                    ContentUnavailableView {
                        PlugCharacterLabel(title: "Clients Unavailable", mood: .worried)
                    } description: {
                        Text(error)
                    } actions: {
                        Button("Try Again") { Task { await model.actions.loadConnectableApps() } }
                            .buttonStyle(.borderedProminent)
                    }
                }
            } else if search.trimmingCharacters(in: .whitespaces).isEmpty {
                EmptyPage(
                    title: "No Clients",
                    message: "Apps that use your servers, like Claude or Cursor, appear here when Plug finds them.",
                    actionTitle: "Add Client…",
                    actionIntent: .present(.addClient),
                    secondaryTitle: "How Plug Works",
                    secondaryIntent: .present(.guide),
                    run: run
                )
            } else {
                NoSearchResults(text: search)
            }
        } content: {
            ListDetail {
                List(selection: $router.selectedClient) {
                    if let error = model.actions.connectableAppsError {
                        ProblemNote(title: "Plug could not look for clients on this Mac", reason: error, failed: true)
                            .selectionDisabled()
                    }
                    ForEach(ClientPlaces.ordered(entries.map(\.place)), id: \.self) { place in
                        group(place, in: entries)
                    }
                }
            } detail: {
                if let selected = entries.first(where: { $0.id == router.selectedClient }) {
                    let app = linkedApp(of: selected)
                    ClientDetail(
                        entry: selected,
                        linkedApp: app,
                        changeServers: { editing = app },
                        tools: model.toolCatalog,
                        places: names.ownerPlaces,
                        canMutate: model.canMutate,
                        toolLoading: Self.toolLoading(for: selected, in: model.snapshot),
                        toolLoadingWaits: (model.snapshot.restartPending ?? []).contains(ClientToolLoading.restartKey),
                        run: run,
                        press: press
                    )
                        .id(selected.id)
                } else {
                    NoSelection(item: "Client", icon: .clients)
                }
            }
        }
        .sheet(item: $editing) { app in AddClientView(model: model, editing: app) }
        .pageSubtitle(connectionSummary)
        .toolbar {
            // The window draws a section once per column; the button sits
            // beside search. Above the list it did not fit once the sidebar
            // was hidden, and the bar moved it about.
            if pane != .list {
                ToolbarItem(placement: .primaryAction) {
                    Button { run(.present(.addClient)) } label: {
                        Label("Add Client", icon: .add)
                    }
                    .help("Add a client")
                }
            }
        }
        .keepSelectionVisible(in: entries.map(\.id), selection: $router.selectedClient)
        .confirmationDialog(
            "Remove \(revoking?.name ?? "")'s access?",
            isPresented: Binding(get: { revoking != nil }, set: { if !$0 { revoking = nil } }),
            titleVisibility: .visible,
            presenting: revoking
        ) { client in
            Button("Remove Access", role: .destructive) { run(.revokeClient(id: client.id)) }
            Button("Cancel", role: .cancel) { }
        } message: { _ in
            Text("It loses access and has to ask you again to come back.")
        }
        // Links change outside the app too (`plug link`, another tool editing
        // a client's settings), so the list is read again while it is shown.
        // Not while the window is covered or minimized, and only in the list
        // pane so split columns never poll twice.
        .task(id: pane == .detail ? nil : windowSeen) {
            guard pane != .detail, windowSeen else { return }
            while !Task.isCancelled {
                await model.actions.loadConnectableApps()
                try? await Task.sleep(for: .seconds(5), tolerance: .seconds(1))
            }
        }
    }

    @ViewBuilder
    private func group(_ place: String, in entries: [ClientEntry]) -> some View {
        let rows = entries.filter { $0.place == place }
        if !rows.isEmpty {
            ListGroupHeader(place)
            ForEach(rows) { entry in
                ClientRow(entry: entry, canMutate: model.canMutate, press: press)
                    .equatable()
                    .tag(entry.id)
            }
            .listRowSeparator(.hidden)
        }
    }

    // MARK: - Entries

    /// Every client the search leaves, in the order the list shows them. The
    /// list and the detail beside it both read from here, so they cannot
    /// disagree.
    private var entries: [ClientEntry] {
        let all = model.clientRoster.clients(calls: model.activities)
            .filter { searched($0).contains(where: matches) }
            .map(entry)
        // Only clients that share a name need telling apart.
        let shared = Dictionary(grouping: all, by: \.name).filter { $0.value.count > 1 }
        return all.map { entry in
            guard shared[entry.name] == nil else { return entry }
            var entry = entry
            entry.disambiguator = nil
            return entry
        }
    }

    /// The words a search finds a client by.
    private func searched(_ client: ClientRoster.Client) -> [String] {
        switch client.kind {
        case let .app(app):
            [app.name, app.target]
        case .session:
            client.sessions.flatMap { [names.displayName($0), $0.transport, $0.sessionId] }
        case let .grant(grant):
            [names.name(forKey: grant.clientKey) ?? "", grant.clientName, grant.source, grant.clientId]
        case let .recent(call):
            [model.call(call).caller]
        }
    }

    private func entry(_ client: ClientRoster.Client) -> ClientEntry {
        switch client.kind {
        case let .app(app): appEntry(app, id: client.id, sessions: client.sessions)
        case .session: sessionEntry(id: client.id, sessions: client.sessions)
        case let .grant(grant): grantEntry(grant, id: client.id, sessions: client.sessions)
        case let .recent(call): recentEntry(call, id: client.id)
        }
    }

    private func linkedApp(of entry: ClientEntry) -> LinkableApp? {
        guard case let .app(target) = entry.id else { return nil }
        return model.actions.connectableApps.first { $0.target == target }
    }

    /// A client on this Mac. Its switch adds Plug to the client's settings or
    /// takes it out.
    private func appEntry(_ app: LinkableApp, id: ClientEntry.ID, sessions: [LiveSession]) -> ClientEntry {
        let name = names.name(forKey: app.target) ?? app.name
        let access = access(to: app, sessions: sessions)
        let known = app.detected || app.linked
        let about = if !app.detected {
            "Not found on this Mac."
        } else if app.linked {
            "In this client's settings. Restart the client after a change."
        } else {
            "Not in this client's settings. It may still be listed under Over the Network."
        }
        return ClientEntry(
            id: id,
            group: !app.linked && sessions.isEmpty ? .notUsing : .onThisMac,
            place: ClientPlaces.place(
                owners: names.place(forKey: app.target),
                group: !app.linked && sessions.isEmpty ? .notUsing : .onThisMac
            ),
            name: name,
            originalName: app.name,
            status: ClientStatus.app(app, connections: sessions.count, limit: access?.summary),
            isLive: !sessions.isEmpty,
            dimmed: !known && sessions.isEmpty,
            glyph: .app(target: app.target, name: app.name, appPath: nil),
            isBusy: model.actions.busyApps.contains(app.target),
            switchLabel: "Use Plug",
            isOn: known ? app.linked : nil,
            turnOn: .run(.linkApp(app.target)),
            turnOff: .run(.unlinkApp(app.target)),
            about: about,
            access: access,
            renameKey: access?.key,
            placeKey: app.target
        )
    }

    /// Something connected that Plug has no client entry for, with every
    /// session it has open. There is nothing to switch: it is here because it
    /// is connected.
    private func sessionEntry(id: ClientEntry.ID, sessions: [LiveSession]) -> ClientEntry {
        let first = sessions[0]
        let name = names.displayName(first)
        let choices = first.ownAccessKey.map { access(key: $0, name: name, isRemote: first.isRemote) }
        return ClientEntry(
            id: id,
            group: first.isRemote ? .network : .onThisMac,
            place: ClientPlaces.place(
                owners: names.place(forKey: first.key),
                group: first.isRemote ? .network : .onThisMac
            ),
            name: name,
            originalName: names.originalName(first),
            status: ClientStatus(
                state: ClientStatus.connected(sessions.count),
                limit: choices?.summary
            ),
            isLive: true,
            dimmed: false,
            glyph: .app(target: names.target(of: first), name: name, appPath: first.host?.app),
            isBusy: false,
            switchLabel: "",
            isOn: nil,
            about: "Plug does not recognize this client, so it has no switch. Shown while connected.",
            access: choices,
            renameKey: first.key,
            placeKey: first.key,
            disambiguator: String(first.sessionId.prefix(4))
        )
    }

    /// A client that is not connected now and has no entry of its own, by
    /// the last call it made. A script that runs on a timer is one.
    private func recentEntry(_ event: ActivityEvent, id: ClientEntry.ID) -> ClientEntry {
        let call = model.call(event)
        let key = event.clientKey ?? ""
        let group: ClientEntry.Group = event.remote ? .network : .onThisMac
        // Every remote client without a sign-in of its own shares one key,
        // so there are no choices to offer for one of them.
        let choices = key == ActivityEvent.sharedRemoteKey
            ? nil
            : access(key: key, name: call.caller, isRemote: event.remote)
        return ClientEntry(
            id: id,
            group: group,
            place: ClientPlaces.place(owners: names.place(forKey: key), group: group),
            name: call.caller,
            originalName: CallFacts(event, grantName: call.grantName).caller,
            status: ClientStatus(
                state: RecentCallers.lastUsed(Date(timeIntervalSince1970: Double(event.occurredAtMs) / 1000)),
                limit: choices?.summary
            ),
            isLive: false,
            dimmed: false,
            glyph: .app(target: call.callerTarget, name: call.caller, appPath: nil),
            isBusy: false,
            switchLabel: "",
            isOn: nil,
            about: "Not connected. It connects only when it has work, so it is listed by its last call while that call is in Activity.",
            access: choices,
            // Named and placed under the key its calls carry, as the row of
            // the same client is while it is connected.
            renameKey: key,
            placeKey: key
        )
    }

    /// A client allowed in over the network, with the sessions it has open.
    /// Its switch is its permission: off takes the permission away, and the
    /// client has to ask again, so the app asks first.
    private func grantEntry(_ grant: DownstreamClient, id: ClientEntry.ID, sessions: [LiveSession]) -> ClientEntry {
        let owned = names.name(forKey: grant.clientKey)
        let name = owned ?? grant.clientName
        if grant.isUnfinished { return unfinishedEntry(grant, id: id, name: name) }
        let access = access(key: grant.clientKey, name: name, isRemote: true)
        let host = URL(string: grant.clientId)?.host()
        let since = SignInFacts.day(grant.createdAt)
        // A client with a connection open is plainly signed in.
        let needsSignIn = grant.needsSignIn && sessions.isEmpty
        let target = names.target(ofGrant: grant)
        let earlier = SignInFacts.earlier(
            than: grant, among: model.snapshot.downstreamClients, ownerNamed: owned != nil, answered: answered
        )
        return ClientEntry(
            id: id,
            group: .network,
            place: ClientPlaces.place(owners: names.place(forKey: grant.clientKey), group: .network),
            name: name,
            originalName: grant.clientName,
            status: ClientStatus.grant(
                connections: sessions.count, needsSignIn: grant.needsSignIn, limit: access.summary
            ),
            isLive: !sessions.isEmpty,
            dimmed: false,
            glyph: .grant(target: target, name: ClientIdentity.displayName(forTarget: target) ?? grant.clientName),
            isBusy: false,
            switchLabel: "Access",
            isOn: true,
            turnOff: .askToRevoke(id: grant.clientId, name: name),
            about: needsSignIn
                ? ClientSignIn.about(target: target, name: name)
                : "Signed in \(since). Turn this off to remove its access.",
            access: access,
            renameKey: grant.clientKey,
            placeKey: grant.clientKey,
            disambiguator: host ?? (since == "today" ? since : "since \(since)"),
            grantID: grant.clientId,
            needsSignIn: needsSignIn,
            signInCommand: needsSignIn ? ClientSignIn.command(target: target) : nil,
            asking: earlier.isEmpty ? nil : ClientEntry.Asking(
                when: since,
                choices: earlier.map { other in
                    ClientEntry.Asking.Choice(
                        signIn: other,
                        name: names.name(forKey: other.clientKey)
                            ?? "\(other.clientName), since \(SignInFacts.day(other.createdAt))"
                    )
                },
                signIn: grant
            )
        )
    }

    /// Something asked to be let in and nobody finished the sign-in. It has
    /// no access, so there is nothing to choose for it; its switch forgets
    /// it now.
    private func unfinishedEntry(_ grant: DownstreamClient, id: ClientEntry.ID, name: String) -> ClientEntry {
        let until = Date(timeIntervalSince1970: TimeInterval(grant.expiresAt))
            .formatted(date: .omitted, time: .shortened)
        return ClientEntry(
            id: id,
            group: .unfinished,
            place: ClientEntry.Group.unfinished.rawValue,
            name: name,
            originalName: grant.clientName,
            status: ClientStatus(state: "Sign-in never finished", limit: nil),
            isLive: false,
            dimmed: true,
            glyph: .grant(target: names.target(ofGrant: grant), name: name),
            isBusy: false,
            switchLabel: "Access",
            isOn: nil,
            about: "A sign-in under this name was never finished, so it has no access. Plug forgets it at \(until).",
            access: nil,
            renameKey: nil,
            placeKey: nil,
            grantID: grant.clientId,
            note: SignInFacts.goneIn(expiresAt: grant.expiresAt),
            forget: .run(.revokeClient(id: grant.clientId))
        )
    }

    private func matches(_ value: String) -> Bool {
        let query = search.trimmingCharacters(in: .whitespaces)
        return query.isEmpty || value.localizedCaseInsensitiveContains(query)
    }

    private var connectionSummary: String? {
        guard model.hasLoadedSnapshot else { return nil }
        let count = model.situation.connectedClients.count
        let summary = count == 0 ? "None connected" : "\(count) connected"
        return lastKnown(summary, stale: model.dataIsStale)
    }
}
