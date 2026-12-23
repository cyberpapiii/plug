import PlugIPC

/// Every client Plug has, each with the connections it has open. The Clients
/// list, the count above it and the menu bar panel all read this, so a number
/// is always the number of rows.
struct ClientRoster: Equatable {
    struct Client: Identifiable, Equatable {
        enum ID: Hashable, Sendable {
            case app(String)
            case session(String)
            case grant(String)
            case recent(String)
        }

        enum Kind: Equatable {
            /// An app on this Mac that Plug knows how to set up.
            case app(LinkableApp)
            /// Something connected that Plug has no entry for, by
            /// `ClientNames.client(of:)`.
            case session(String)
            /// Allowed in over the network by a sign-in.
            case grant(DownstreamClient)
            /// Not connected, and known only by its last call.
            case recent(ActivityEvent)
        }

        let kind: Kind
        var sessions: [LiveSession] = []

        var id: ID {
            switch kind {
            case let .app(app): .app(app.target)
            case let .session(client): .session(client)
            case let .grant(grant): .grant(grant.clientId)
            case let .recent(call): .recent(call.clientKey ?? "")
            }
        }

        var isConnected: Bool { !sessions.isEmpty }
    }

    /// Connected from this Mac.
    private let connectedHere: [Client]
    /// Apps on this Mac with nothing open.
    private let idle: [Client]
    private let overNetwork: [Client]
    /// The keys of the clients above, so a call of one of them adds no row.
    private let shownKeys: Set<String>
    /// The clients with a connection open, first seen first.
    let connected: [Client]

    init(snapshot: OperatorSnapshot, names: ClientNames, apps: [LinkableApp]) {
        let sessions = snapshot.liveSessions
        let grants = snapshot.downstreamClients
        let apps = apps.filter { $0.detected || $0.linked || $0.live }
        let placed = AppRoster(apps: apps, sessions: sessions) {
            ClientIdentity.knownTarget(named: names.name(forKey: $0.key))
        }

        // An app linked over the network is its sign-in's row, not one of
        // its own. Its sessions on this Mac go there too when only one
        // sign-in can be its; a session no sign-in takes keeps the app's row.
        let grantTargets = grants.map(names.target(ofGrant:))
        let hasGrant = { ClientStatus.hasNetworkRepresentation($0, grantTargets: grantTargets) }
        var moved: [String: [LiveSession]] = [:]
        var here: [Client] = []
        for place in placed.connected {
            var own = place.sessions
            if hasGrant(place.app) {
                let takers = grants.filter { !$0.isUnfinished && names.target(ofGrant: $0) == place.app.target }
                if takers.count == 1 {
                    moved[takers[0].clientId] = own.filter { !$0.isRemote }
                    own.removeAll { !$0.isRemote }
                }
                if own.isEmpty { continue }
            }
            here.append(Client(kind: .app(place.app), sessions: own))
        }

        let grantKeys = Set(grants.map(\.clientKey))
        var unclaimed: [Client] = []
        var index: [String: Int] = [:]
        for session in placed.other {
            if let key = session.key, grantKeys.contains(key) { continue }
            let client = names.client(of: session)
            if let at = index[client] {
                unclaimed[at].sessions.append(session)
            } else {
                index[client] = unclaimed.count
                unclaimed.append(Client(kind: .session(client), sessions: [session]))
            }
        }

        connectedHere = here + unclaimed.filter { !$0.sessions[0].isRemote }
        idle = placed.idle.filter { !hasGrant($0) }.map { Client(kind: .app($0)) }
        overNetwork = unclaimed.filter { $0.sessions[0].isRemote } + grants.map { grant in
            Client(
                kind: .grant(grant),
                sessions: sessions.filter { $0.key == grant.clientKey } + (moved[grant.clientId] ?? [])
            )
        }
        shownKeys = Set(apps.map(\.target))
            .union(sessions.compactMap(\.key))
            .union(grants.filter { !$0.isUnfinished }.map(\.clientKey))

        let seen = Dictionary(
            sessions.enumerated().map { ($0.element.sessionId, $0.offset) }, uniquingKeysWith: { first, _ in first }
        )
        func firstSeen(_ client: Client) -> Int { client.sessions.compactMap { seen[$0.sessionId] }.min() ?? 0 }
        connected = (connectedHere + overNetwork).filter(\.isConnected).sorted { firstSeen($0) < firstSeen($1) }
    }

    /// Every client in the order the list shows them. A client that
    /// connects, calls, and is gone again is listed by its last call.
    func clients(calls: [ActivityEvent]) -> [Client] {
        let recent = RecentCallers.latest(calls, excluding: shownKeys)
        return connectedHere
            + recent.filter { !$0.remote }.map { Client(kind: .recent($0)) }
            + idle
            + overNetwork
            + recent.filter(\.remote).map { Client(kind: .recent($0)) }
    }

    /// The connected clients as the panel draws them.
    func connectedClients(names: ClientNames) -> [ConnectedClient] {
        connected.map { client in
            let session = client.sessions[0]
            var owned: String?
            if case let .grant(grant) = client.kind { owned = names.name(forKey: grant.clientKey) }
            return ConnectedClient(
                target: names.target(of: session),
                name: owned ?? names.displayName(session),
                appPath: session.host?.app
            )
        }
    }
}
