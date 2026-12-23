import Foundation
import PlugIPC

// MARK: - Server health

/// Health of one upstream server as the interface tells it, from the daemon's
/// health and whether the server is on.
enum ServerHealth: Equatable, Sendable {
    case working
    case starting
    case signInNeeded
    case down
    /// Configured, but the daemon has been up for a while and still reports
    /// nothing about it. Usually a server added to the file without a reload.
    case notLoaded
    case off

    /// How long a running daemon may say nothing about a configured server
    /// before that silence stops meaning "still starting".
    static let notLoadedAfterSecs: UInt64 = 60

    init(daemonValue: DaemonHealth?, enabled: Bool, daemonUptimeSecs: UInt64 = 0) {
        guard enabled else {
            self = .off
            return
        }
        switch daemonValue {
        // Degraded still routes calls, so it reads as running rather than
        // as an unknown state that asks for attention.
        case .healthy, .degraded: self = .working
        case nil where daemonUptimeSecs > Self.notLoadedAfterSecs: self = .notLoaded
        case nil: self = .starting
        case .authRequired: self = .signInNeeded
        case .failed: self = .down
        }
    }

    /// Words a person reads. Never protocol vocabulary.
    var label: String {
        switch self {
        case .working: "Running"
        case .starting: "Starting"
        case .signInNeeded: "Sign-in needed"
        case .down: "Down"
        case .notLoaded: "Not loaded"
        case .off: "Off"
        }
    }

    /// True when this server is the reason someone opened Plug.
    var needsAttention: Bool {
        switch self {
        case .signInNeeded, .down, .notLoaded: true
        case .working, .starting, .off: false
        }
    }

    var isSettling: Bool { self == .starting }
}

/// A line made from rows read before the daemon went away says so.
func lastKnown(_ line: String, stale: Bool) -> String {
    stale ? "Last known · \(line)" : line
}

extension BinaryInteger {
    /// "1 tool", "2 tools".
    func counted(_ noun: String) -> String { "\(self) \(noun)\(self == 1 ? "" : "s")" }
}

// MARK: - Facts

/// Everything the interface knows about one server, in one flat value.
struct ServerFacts: Identifiable, Equatable, Sendable {
    var id: String { name }
    let name: String
    let enabled: Bool
    let transport: ServerTransport
    let usesOAuth: Bool
    let health: ServerHealth
    let toolCount: Int
    let error: String?
    let isSigningIn: Bool
    let tokenExpiresInSecs: UInt64?
    let authWarnings: [String]
    let selectedProtocolVersion: String?
    let protocolNote: String?

    init(
        name: String,
        enabled: Bool,
        transport: ServerTransport,
        usesOAuth: Bool = false,
        health: ServerHealth,
        toolCount: Int = 0,
        error: String? = nil,
        isSigningIn: Bool = false,
        tokenExpiresInSecs: UInt64? = nil,
        authWarnings: [String] = [],
        selectedProtocolVersion: String? = nil,
        protocolNote: String? = nil
    ) {
        self.name = name
        self.enabled = enabled
        self.transport = transport
        self.usesOAuth = usesOAuth
        self.health = health
        self.toolCount = toolCount
        self.error = error
        self.isSigningIn = isSigningIn
        self.tokenExpiresInSecs = tokenExpiresInSecs
        self.authWarnings = authWarnings
        self.selectedProtocolVersion = selectedProtocolVersion
        self.protocolNote = protocolNote
    }

    /// A server from the settings, with what the daemon says of it. `status`
    /// is nil until the daemon has loaded the server.
    init(
        configured: ConfiguredServer,
        status: ServerStatus?,
        account: AuthServer? = nil,
        daemonUptimeSecs: UInt64 = 0,
        isSigningIn: Bool = false
    ) {
        self.init(
            name: configured.name,
            enabled: configured.enabled,
            transport: configured.transport,
            usesOAuth: configured.oauth,
            health: ServerHealth(
                daemonValue: status?.health,
                enabled: configured.enabled,
                daemonUptimeSecs: daemonUptimeSecs
            ),
            toolCount: status?.toolCount ?? 0,
            error: status?.error,
            isSigningIn: isSigningIn,
            tokenExpiresInSecs: account?.tokenExpiresInSecs,
            authWarnings: account?.warnings ?? [],
            selectedProtocolVersion: status?.selectedProtocolVersion,
            protocolNote: status?.protocolNote
        )
    }

    /// The one button that fixes this server, or nil when nothing needs
    /// fixing. Every surface that offers a fix asks this, so the verb never
    /// differs between them. A sign-in already open offers Try Again, because
    /// a closed browser tab otherwise leaves nothing to press until the
    /// command gives up minutes later.
    var fix: Verdict.Button? {
        switch health {
        case .signInNeeded: .init(isSigningIn ? "Try Again" : "Sign In", .signIn(server: name))
        case .down: .init("Restart", .restartServer(name))
        case .notLoaded: .init("Reload", .reloadConfiguration)
        case .working, .starting, .off: nil
        }
    }

    /// What is wrong, for a server whose fix is not a sign-in.
    var problem: String {
        health == .notLoaded
            ? "This server is in the settings file, but Plug has not loaded it yet."
            : "Plug could not reach this server."
    }

    /// What is wrong, in a few words under the server's name.
    var reason: String {
        switch health {
        case .signInNeeded: isSigningIn ? "Finish signing in with your browser" : "Needs sign-in"
        case .down: error ?? "Stopped"
        case .notLoaded: "Not loaded yet"
        case .working, .starting, .off: health.label
        }
    }

    /// Stops a sign-in that is open in the browser.
    var cancelSignIn: Verdict.Button? {
        isSigningIn ? .init("Cancel", .cancelSignIn(server: name)) : nil
    }

    var toolCountText: String { toolCount.counted("tool") }

    var transportLabel: String {
        switch transport {
        case .stdio: "On this Mac"
        case .http, .sse: "Over the network"
        case .openapi: "Web API"
        }
    }
}

/// One connected client as the menu bar panel draws it.
struct ConnectedClient: Equatable, Sendable {
    let target: String
    let name: String
    /// The app bundle that started it, when it has no icon of its own.
    var appPath: String?
}

/// The complete input to every status decision the interface makes. Keeping it
/// a plain value means the verdict below is a pure function that tests can pin.
struct PlugSituation: Equatable, Sendable {
    /// Whether Plug itself is installed and permitted to run in the background.
    enum Setup: Equatable, Sendable {
        case ready
        case needsPermission
        case settingUp
        case needsRepair(detail: String)
        case blocked(detail: String)
    }

    /// Whether the background runtime is reachable and speaking our version.
    enum Runtime: Equatable, Sendable {
        case running
        case starting
        /// A working connection dropped moments ago, as it does for about a
        /// second whenever the daemon is swapped.
        case reconnecting
        /// The person asked for a restart and it is under way.
        case restarting
        /// The daemon socket did not answer before the read timed out.
        case unresponsive
        case stopped
        case off
        case versionMismatch
    }

    let setup: Setup
    let runtime: Runtime
    let servers: [ServerFacts]
    /// The connected clients, with the name and picture the Clients list
    /// gives each, so the panel shows them the same way.
    let connectedClients: [ConnectedClient]

    init(
        setup: Setup = .ready,
        runtime: Runtime = .stopped,
        servers: [ServerFacts] = [],
        connectedClients: [ConnectedClient] = []
    ) {
        self.setup = setup
        self.runtime = runtime
        self.servers = servers
        self.connectedClients = connectedClients
    }

    var connectedApps: Int { connectedClients.count }
    var activeServers: [ServerFacts] { servers.filter(\.enabled) }
    var troubledServers: [ServerFacts] { activeServers.filter(\.health.needsAttention) }
    var workingServers: [ServerFacts] { activeServers.filter { $0.health == .working } }
    var startingServers: [ServerFacts] { activeServers.filter(\.health.isSettling) }
    var totalTools: Int { activeServers.reduce(0) { $0 + $1.toolCount } }

    /// The servers with nothing wrong: running, or on their way up.
    var settledServers: [ServerFacts] { activeServers.filter { !$0.health.needsAttention } }

    /// The servers that are turned off. The panel still shows them, dimmed,
    /// so a server someone is looking for is never missing.
    var offServers: [ServerFacts] { servers.filter { !$0.enabled } }

    var runningCount: String { "\(workingServers.count) of \(activeServers.count) servers running" }

    /// The line under the menu bar panel's servers: how many are up and what
    /// they offer, or how far along they are while they start.
    func runningSummary(stale: Bool) -> String {
        let running = workingServers.count
        var summary = activeServers.contains(where: \.health.isSettling)
            ? "\(running) of \(activeServers.count) ready"
            : "\(running) running · \(totalTools.counted("tool"))"
        if !offServers.isEmpty { summary += " · \(offServers.count) off" }
        return lastKnown(summary, stale: stale)
    }

    /// The one line the panel says about events.
    static func eventsSummary(count: Int, failing: Int) -> String {
        let events = count.counted("event")
        guard failing > 0 else { return events }
        return "\(events) · \(failing) \(failing == 1 ? "needs" : "need") attention"
    }

    /// Who is connected, said from the fullest way to the shortest. The panel
    /// uses the first that fits, so a name is never cut short.
    var connectedSummaries: [String] {
        var names: [String] = []
        for name in connectedClients.map(\.name) where !name.isEmpty && !names.contains(name) {
            names.append(name)
        }
        func others(after shown: Int) -> String {
            (connectedApps - shown).counted("other")
        }
        let counted = "\(connectedApps.counted("client")) connected"
        switch (names.count, connectedApps) {
        case (_, 0): return ["No clients connected"]
        case (0, _): return [counted]
        case (1, 1): return ["\(names[0]) connected", counted]
        case (1, _): return ["\(names[0]) and \(others(after: 1)) connected", counted]
        case (2, 2):
            return ["\(names[0]) and \(names[1]) connected", "\(names[0]) and \(others(after: 1)) connected", counted]
        default:
            return [
                "\(names[0]), \(names[1]) and \(others(after: 2)) connected",
                "\(names[0]) and \(others(after: 1)) connected",
                counted,
            ]
        }
    }

    var connectedSummary: String { connectedSummaries[0] }

    /// The count line under the Servers title. Rows read before the daemon
    /// went away say so.
    func countsSummary(stale: Bool) -> String {
        lastKnown(
            "\(activeServers.count.counted("server")) · \(totalTools.counted("tool"))", stale: stale
        )
    }
}
