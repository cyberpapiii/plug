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

    /// What the verdict is about, for a surface that says it its own way.
    enum Cause: Equatable, Sendable {
        /// Nothing to act on: all is well, on its way, or turned off.
        case nothing
        /// Plug's own installation needs work.
        case installation
        /// The background service needs a push.
        case service
        case stopped
        case noServers
        /// There are servers, and every one is turned off.
        case serversOff
        /// These servers need something.
        case servers([ServerFacts])
    }

    let tone: Tone
    let cause: Cause
    let title: String
    let detail: String?
    let primary: Button?
    let secondary: Button?
    /// The face Plug's character wears while it says this.
    let mood: PlugMood

    init(
        tone: Tone,
        cause: Cause = .nothing,
        mood: PlugMood? = nil,
        title: String,
        detail: String? = nil,
        primary: Button? = nil,
        secondary: Button? = nil
    ) {
        self.tone = tone
        self.cause = cause
        self.mood = mood ?? PlugMood(tone)
        self.title = title
        self.detail = detail
        self.primary = primary
        self.secondary = secondary
    }
}

/// What the menu bar icon is made of: Plug's mark, awake or asleep, whether
/// it is busy looking around, and the badge on its corner, if any.
struct MenuBarMark: Hashable, Sendable {
    let awake: Bool
    var working = false
    let badge: String?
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
                cause: .service,
                title: "Plug needs permission to run in the background",
                detail: "Without it, your clients cannot reach any servers.",
                primary: .init("Allow", .allowBackgroundRunning)
            )
        case let .needsRepair(detail):
            return Verdict(
                tone: .attention,
                cause: .installation,
                mood: .worried,
                title: "Plug needs repair",
                detail: detail,
                primary: .init("Repair", .repairInstallation)
            )
        case let .blocked(detail, hasLog):
            return Verdict(
                tone: .blocked,
                cause: .installation,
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
                cause: .service,
                mood: .worried,
                title: "Plug is not responding",
                detail: "The background service is still running, but stopped answering.",
                primary: .init("Restart Plug", .restartService),
                secondary: .init("Try Again", .reconnect)
            )
        case .stopped:
            return Verdict(
                tone: .blocked,
                cause: .stopped,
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
                cause: .service,
                title: "Restart Plug to finish updating",
                detail: "The new version is installed.",
                primary: .init("Restart Plug", .reconnect)
            )
        }
    }

    private static func serverVerdict(for situation: PlugSituation) -> Verdict {
        let troubled = situation.troubledServers
        let active = situation.activeServers

        if situation.servers.isEmpty {
            return Verdict(
                tone: .attention,
                cause: .noServers,
                mood: .curious,
                title: "No servers yet",
                detail: "Add a server to make tools available.",
                primary: .init("Add Server…", .present(.addServer))
            )
        }

        if active.isEmpty {
            return Verdict(
                tone: .attention,
                cause: .serversOff,
                mood: .curious,
                title: "All servers are off",
                detail: "Turn one on to make tools available."
            )
        }

        if troubled.count == 1, let only = troubled.first {
            switch only.health {
            case .signInNeeded:
                return Verdict(
                    tone: .attention,
                    cause: .servers(troubled),
                    title: "\(only.name) needs sign-in",
                    detail: only.isSigningIn
                        ? "Finish signing in with your browser."
                        : othersDetail(for: situation),
                    primary: only.fix,
                    secondary: only.cancelSignIn
                )
            default:
                return Verdict(
                    tone: .attention,
                    cause: .servers(troubled),
                    mood: .worried,
                    title: "\(only.name) is \(only.health.label.lowercased())",
                    detail: only.health == .notLoaded
                        ? only.problem
                        : only.error ?? othersDetail(for: situation),
                    primary: only.fix
                )
            }
        }

        if troubled.count > 1 {
            let signIns = troubled.filter { $0.health == .signInNeeded }.count
            let detail: String = signIns == troubled.count
                ? "All are waiting for sign-in."
                : "\(situation.runningCount)."
            return Verdict(
                tone: .attention,
                cause: .servers(troubled),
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

    /// How the servers beside the one in trouble are doing.
    private static func othersDetail(for situation: PlugSituation) -> String? {
        let others = situation.settledServers
        if others.isEmpty { return nil }
        return others.contains(where: \.health.isSettling)
            ? "Other servers are still starting."
            : "All other servers are running."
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
