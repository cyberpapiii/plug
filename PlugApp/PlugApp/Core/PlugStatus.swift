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

// MARK: - Facts

/// Everything the interface knows about one server, in one flat value.
struct ServerFacts: Identifiable, Equatable, Sendable {
    var id: String { name }
    let name: String
    let enabled: Bool
    let transport: String
    let usesOAuth: Bool
    let health: ServerHealth
    let toolCount: Int
    let error: String?
    let isSigningIn: Bool
    let tokenExpiresInSecs: UInt64?
    let authWarnings: [String]
    var selectedProtocolVersion: String?
    var protocolNote: String?

    init(
        name: String,
        enabled: Bool,
        transport: String,
        usesOAuth: Bool = false,
        health: ServerHealth,
        toolCount: Int = 0,
        error: String? = nil,
        isSigningIn: Bool = false,
        tokenExpiresInSecs: UInt64? = nil,
        authWarnings: [String] = []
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

    var toolCountText: String {
        toolCount == 1 ? "1 tool" : "\(toolCount) tools"
    }

    var transportLabel: String {
        switch transport.lowercased() {
        case "stdio": "On this Mac"
        case "http", "sse": "Over the network"
        case "openapi": "Web API"
        default: transport.capitalized
        }
    }
}

/// What the menu bar icon is made of: Plug's mark, awake or asleep, whether
/// it is busy looking around, and the badge on its corner, if any.
struct MenuBarMark: Hashable, Sendable {
    let awake: Bool
    var working = false
    let badge: String?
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
        case blocked(detail: String, hasLog: Bool)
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
    let version: String

    init(
        setup: Setup = .ready,
        runtime: Runtime = .stopped,
        servers: [ServerFacts] = [],
        connectedClients: [ConnectedClient] = [],
        version: String = ""
    ) {
        self.setup = setup
        self.runtime = runtime
        self.servers = servers
        self.connectedClients = connectedClients
        self.version = version
    }

    var connectedApps: Int { connectedClients.count }
    var activeServers: [ServerFacts] { servers.filter(\.enabled) }
    var troubledServers: [ServerFacts] { activeServers.filter(\.health.needsAttention) }
    var workingServers: [ServerFacts] { activeServers.filter { $0.health == .working } }
    var totalTools: Int { activeServers.reduce(0) { $0 + $1.toolCount } }

    /// The servers with nothing wrong: running, or on their way up.
    var settledServers: [ServerFacts] { activeServers.filter { !$0.health.needsAttention } }

    /// The servers that are turned off. The panel still shows them, dimmed,
    /// so a server someone is looking for is never missing.
    var offServers: [ServerFacts] { servers.filter { !$0.enabled } }

    /// The line under the menu bar panel's servers: how many are up and what
    /// they offer, or how far along they are while they start.
    func runningSummary(stale: Bool) -> String {
        let running = workingServers.count
        var summary = activeServers.contains(where: \.health.isSettling)
            ? "\(running) of \(activeServers.count) ready"
            : "\(running) running · \(totalTools) \(totalTools == 1 ? "tool" : "tools")"
        if !offServers.isEmpty { summary += " · \(offServers.count) off" }
        return lastKnown(summary, stale: stale)
    }

    /// The one line the panel says about events.
    static func eventsSummary(count: Int, failing: Int) -> String {
        let events = "\(count) \(count == 1 ? "event" : "events")"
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
            let count = connectedApps - shown
            return "\(count) \(count == 1 ? "other" : "others")"
        }
        let counted = connectedApps == 1 ? "1 client connected" : "\(connectedApps) clients connected"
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
        let count = activeServers.count
        let tools = totalTools
        let summary = "\(count) \(count == 1 ? "server" : "servers") · \(tools) \(tools == 1 ? "tool" : "tools")"
        return lastKnown(summary, stale: stale)
    }
}

// MARK: - Intents

/// Every press the interface can make, in one list. Views name an intent and
/// `PlugIntentRunner` performs it. A sheet that waits for its answer calls a
/// named action on `AppModel.actions` instead; neither builds a request.
enum PlugIntent: Equatable, Sendable {
    case allowBackgroundRunning
    case repairInstallation
    case showRepairLog
    case reconnect
    case signIn(server: String)
    case cancelSignIn(server: String)
    /// Runs a client's own command for signing in to Plug.
    case signInClient(name: String, command: String)
    case restartServer(String)
    case setServerEnabled(String, Bool)
    case editServer(String)
    case renameServer(String)
    case removeServer(String)
    /// Open the sheet that adds a server again for a second account.
    case addAccount(server: String)
    case setToolEnabled(String, Bool)
    case linkApp(String)
    case unlinkApp(String)
    case revokeClient(id: String)
    case renameClient(key: String, name: String)
    /// A client signed in again under a new id: it takes over the settings
    /// of the sign-in it replaces, and that one loses its access.
    case replaceClient(old: DownstreamClient, new: DownstreamClient)
    case setClientPlace(key: String, place: String)
    case setClientServerBlocked(key: String, server: String, blocked: Bool)
    case setClientToolBlocked(key: String, tool: String, blocked: Bool)
    case setClientServerAllowed(key: String, server: String, allowed: Bool)
    case setClientToolAllowed(key: String, tool: String, allowed: Bool)
    case setClientAllowList(key: String, on: Bool)
    /// How a kind of client is given its tools: `auto`, `standard`,
    /// `native` or `bridge`.
    case setToolLoading(target: String, setting: String)
    /// The address a tunnel gives Plug, nil for none, and how clients on
    /// other devices sign in.
    case setRemoteAccess(publicURL: String?, authMode: String)
    case setModernProtocol(clients: Bool, servers: Bool)
    case moveKeysToKeychain
    /// Open the browser where a new owner passkey is made.
    case addOwnerPasskey
    case removeOwnerPasskey(id: String, last: Bool)
    case addServer
    case addClient
    case addWatch
    case removeWatch(event: String)
    case setEventExpiration(event: String, setting: String)
    case openWindow(AppSection)
    case openSettings
    case showGuide
    /// Open Settings and check everything.
    case checkup
    case openCurrentWindow
    case reveal(server: String)
    /// Open the Clients page on one client allowed in over the network.
    case revealClient(id: String)
    case checkForUpdates
    /// Restart the background service through the same path the installer
    /// uses. Nothing in the app ever kills it directly.
    case restartService
    case setServiceEnabled(Bool)
    /// Read everything again now, the tool list included.
    case refresh
    case reloadConfiguration
    /// Copy servers over from the other clients on this Mac.
    case importServers
    case signOut(server: String)
    case openLogs
    case dismissActionError
    case quit

    /// Whether running this intent brings the main window to the front.
    var opensWindow: Bool {
        switch self {
        case .addServer, .addClient, .addWatch, .importServers, .editServer, .renameServer, .addAccount,
             .openWindow, .openSettings, .showGuide, .checkup, .openCurrentWindow,
             .reveal, .revealClient:
            true
        default:
            false
        }
    }
}

// MARK: - Verdict

/// The one sentence Plug says about itself, everywhere it speaks. The menu bar
/// icon, the popover headline, and the window banner all render this value, so
/// the app can never contradict itself.
struct Verdict: Equatable, Sendable {
    enum Tone: Equatable, Sendable {
        case good
        case quiet
        case busy
        case attention
        case blocked
    }

    struct Button: Equatable, Sendable {
        let title: String
        let intent: PlugIntent

        init(_ title: String, _ intent: PlugIntent) {
            self.title = title
            self.intent = intent
        }
    }

    let tone: Tone
    let title: String
    let detail: String?
    let primary: Button?
    let secondary: Button?
    /// The face Plug's character wears while it says this.
    let mood: PlugMood

    init(
        tone: Tone,
        mood: PlugMood? = nil,
        title: String,
        detail: String? = nil,
        primary: Button? = nil,
        secondary: Button? = nil
    ) {
        self.tone = tone
        self.mood = mood ?? PlugMood(tone)
        self.title = title
        self.detail = detail
        self.primary = primary
        self.secondary = secondary
    }
}

// MARK: - Builder

/// Turns a situation into the single verdict.
/// The order of the checks below is the product: the most blocking, most
/// specific, most actionable thing wins, and only one thing ever speaks.
enum PlugVerdict {
    static func verdict(for situation: PlugSituation) -> Verdict {
        if let setupVerdict = setupVerdict(for: situation.setup) { return setupVerdict }
        if let runtimeVerdict = runtimeVerdict(for: situation.runtime) { return runtimeVerdict }
        return serverVerdict(for: situation)
    }

    private static func setupVerdict(for setup: PlugSituation.Setup) -> Verdict? {
        switch setup {
        case .ready:
            return nil
        case .settingUp:
            return Verdict(
                tone: .busy,
                title: "Setting up…",
                detail: "Finishing installation."
            )
        case .needsPermission:
            // Leftover launchd still lands here. CLI leftover copy is
            // LEFTOVER_LAUNCHD_ADOPT_SENTENCE, not this verdict.
            return Verdict(
                tone: .attention,
                title: "Plug needs permission to run in the background",
                detail: "Without it, your clients cannot reach any servers.",
                primary: .init("Allow", .allowBackgroundRunning)
            )
        case let .needsRepair(detail):
            return Verdict(
                tone: .attention,
                mood: .worried,
                title: "Plug needs repair",
                detail: detail,
                primary: .init("Repair", .repairInstallation)
            )
        case let .blocked(detail, hasLog):
            return Verdict(
                tone: .blocked,
                title: "Setup incomplete",
                detail: detail,
                primary: .init("Try Again", .repairInstallation),
                secondary: hasLog ? .init("Show Logs", .showRepairLog) : nil
            )
        }
    }

    private static func runtimeVerdict(for runtime: PlugSituation.Runtime) -> Verdict? {
        switch runtime {
        case .running:
            return nil
        case .starting:
            return Verdict(
                tone: .busy,
                title: "Starting…",
                detail: "Connecting to servers."
            )
        case .reconnecting:
            return Verdict(
                tone: .busy,
                title: "Reconnecting…",
                detail: "Waiting for Plug to start."
            )
        case .restarting:
            return Verdict(
                tone: .busy,
                title: "Restarting…",
                detail: "Connected clients pick Plug back up on their own."
            )
        case .unresponsive:
            return Verdict(
                tone: .blocked,
                mood: .worried,
                title: "Plug is not responding",
                detail: "The background service is still running, but stopped answering.",
                primary: .init("Restart Plug", .restartService),
                secondary: .init("Try Again", .reconnect)
            )
        case .stopped:
            return Verdict(
                tone: .blocked,
                mood: .out,
                title: "Plug is not running",
                detail: "Your clients cannot reach any servers until Plug starts.",
                primary: .init("Start Plug", .reconnect),
                secondary: .init("Run Checkup", .checkup)
            )
        case .off:
            return Verdict(
                tone: .quiet,
                title: "Plug is off",
                detail: "Turn Plug on to make tools available to your clients.",
                primary: .init("Turn On", .setServiceEnabled(true))
            )
        case .versionMismatch:
            return Verdict(
                tone: .attention,
                title: "Restart Plug to finish updating",
                detail: "The new version is installed.",
                primary: .init("Restart Plug", .reconnect)
            )
        }
    }

    private static func serverVerdict(for situation: PlugSituation) -> Verdict {
        let troubled = situation.troubledServers
        let active = situation.activeServers

        if active.isEmpty {
            return Verdict(
                tone: .attention,
                mood: .curious,
                title: "No servers yet",
                detail: "Add a server to make tools available.",
                primary: .init("Add Server…", .addServer)
            )
        }

        if troubled.count == 1, let only = troubled.first {
            switch only.health {
            case .signInNeeded:
                return Verdict(
                    tone: .attention,
                    title: "\(only.name) needs sign-in",
                    detail: only.isSigningIn
                        ? "Finish signing in with your browser."
                        : "All other servers are running.",
                    primary: only.fix,
                    secondary: only.cancelSignIn
                )
            default:
                return Verdict(
                    tone: .attention,
                    mood: .worried,
                    title: "\(only.name) is \(only.health.label.lowercased())",
                    detail: only.health == .notLoaded
                        ? only.problem
                        : only.error ?? "All other servers are running.",
                    primary: only.fix
                )
            }
        }

        if troubled.count > 1 {
            let signIns = troubled.filter { $0.health == .signInNeeded }.count
            let detail: String = signIns == troubled.count
                ? "All are waiting for sign-in."
                : "\(situation.workingServers.count) of \(active.count) servers running."
            return Verdict(
                tone: .attention,
                mood: signIns == troubled.count ? .needsYou : .dizzy,
                title: "\(troubled.count) servers need attention",
                detail: detail,
                secondary: .init("Run Checkup", .checkup)
            )
        }

        if active.contains(where: \.health.isSettling) {
            return Verdict(
                tone: .busy,
                title: "Starting servers…",
                detail: "\(situation.workingServers.count) of \(active.count) ready."
            )
        }

        return Verdict(
            tone: .good,
            title: "All servers running",
            detail: readyDetail(for: situation)
        )
    }

    private static func readyDetail(for situation: PlugSituation) -> String {
        let servers = situation.activeServers.count
        let serverWord = servers == 1 ? "server" : "servers"
        let tools = situation.totalTools
        guard tools > 0 else { return "\(servers) \(serverWord)" }
        let toolWord = tools == 1 ? "tool" : "tools"
        return "\(servers) \(serverWord) · \(tools) \(toolWord)"
    }

    /// The menu bar icon: Plug's mark, asleep when Plug is off, and a badge on
    /// its corner when something is happening or wrong. Shape carries the state, not colour, so it
    /// stays readable in a monochrome menu bar and for colour-blind eyes.
    static func menuBarMark(for verdict: Verdict) -> MenuBarMark {
        switch verdict.tone {
        case .good: MenuBarMark(awake: true, badge: nil)
        case .quiet: MenuBarMark(awake: false, badge: nil)
        case .busy: MenuBarMark(awake: true, working: true, badge: "ellipsis.circle.fill")
        case .attention: MenuBarMark(awake: true, badge: "exclamationmark.circle.fill")
        case .blocked: MenuBarMark(awake: true, badge: "xmark.circle.fill")
        }
    }
}
