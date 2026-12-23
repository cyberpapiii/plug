import AppKit
import PlugIPC

/// Every press the interface can make, in one list. Views name an intent and
/// `PlugIntentRunner` performs it. A sheet that waits for its answer calls a
/// named action on `AppModel.actions` instead; neither builds a request.
enum PlugIntent: Equatable, Sendable {
    /// One request to the daemon. `doing` finishes the sentence "Could not
    /// …". Each has a name below, which is what a view presses.
    case change(doing: String, OperatorRequest)
    /// Open a sheet over the section it belongs to.
    case present(Router.Sheet)
    case openWindow(AppSection)
    case openCurrentWindow
    case reveal(server: String)
    /// Open the Clients page on one client allowed in over the network.
    case revealClient(id: String)
    /// Open Settings and check everything.
    case checkup
    case allowBackgroundRunning
    case repairInstallation
    case showRepairLog
    case reconnect
    /// Restart the background service through the same path the installer
    /// uses. Nothing in the app ever kills it directly.
    case restartService
    case setServiceEnabled(Bool)
    case signIn(server: String)
    case cancelSignIn(server: String)
    case signOut(server: String)
    /// Runs a client's own command for signing in to Plug.
    case signInClient(name: String, command: String)
    case setToolEnabled(String, Bool)
    case linkApp(String)
    case unlinkApp(String)
    /// A client signed in again under a new id: it takes over the settings
    /// of the sign-in it replaces, and that one loses its access.
    case replaceClient(old: DownstreamClient, new: DownstreamClient)
    case moveKeysToKeychain
    /// Open the browser where a new owner passkey is made.
    case addOwnerPasskey
    /// Read everything again now, the tool list included.
    case refresh
    case checkForUpdates
    case openLogs
    case dismissActionError
    case quit

    /// Whether running this intent brings the main window to the front.
    var opensWindow: Bool {
        switch self {
        case .present, .openWindow, .openCurrentWindow, .reveal, .revealClient, .checkup:
            true
        case .change, .allowBackgroundRunning, .repairInstallation, .showRepairLog, .reconnect,
             .restartService, .setServiceEnabled, .signIn, .cancelSignIn, .signOut, .signInClient,
             .setToolEnabled, .linkApp, .unlinkApp, .replaceClient, .moveKeysToKeychain,
             .addOwnerPasskey, .refresh, .checkForUpdates, .openLogs, .dismissActionError, .quit:
            false
        }
    }
}

// MARK: - Changes to the daemon

/// Each is one request and the words for when it fails.
extension PlugIntent {
    static func restartServer(_ name: String) -> Self {
        .change(doing: "restart \(name)", .restartServer(serverID: name))
    }

    static func setServerEnabled(_ name: String, _ enabled: Bool) -> Self {
        .change(
            doing: "turn \(name) \(enabled ? "on" : "off")",
            .mutate(.setServerEnabled(name: name, enabled: enabled))
        )
    }

    static func removeServer(_ name: String) -> Self {
        .change(doing: "remove \(name)", .mutate(.removeServer(name: name)))
    }

    static let reloadConfiguration = Self.change(doing: "reload the settings file", .reload)

    static func revokeClient(id: String) -> Self {
        .change(doing: "remove that client's access", .revokeClient(clientID: id))
    }

    static func renameClient(key: String, name: String) -> Self {
        .change(doing: "rename the client", .mutate(.renameClient(key: key, name: name)))
    }

    static func setClientPlace(key: String, place: String) -> Self {
        .change(doing: "say where the client runs", .mutate(.setClientPlace(key: key, place: place)))
    }

    static func setClientServerBlocked(key: String, server: String, blocked: Bool) -> Self {
        .change(
            doing: "\(blocked ? "turn off" : "turn on") \(server) for that client",
            .mutate(.setClientBlock(key: key, kind: .server, target: server, blocked: blocked))
        )
    }

    static func setClientToolBlocked(key: String, tool: String, blocked: Bool) -> Self {
        .change(
            doing: "\(blocked ? "turn off" : "turn on") that tool for that client",
            .mutate(.setClientBlock(key: key, kind: .tool, target: tool, blocked: blocked))
        )
    }

    static func setClientServerAllowed(key: String, server: String, allowed: Bool) -> Self {
        .change(
            doing: "\(allowed ? "turn on" : "turn off") \(server) for that client",
            .mutate(.setClientBlock(key: key, kind: .allowedServer, target: server, blocked: allowed))
        )
    }

    static func setClientToolAllowed(key: String, tool: String, allowed: Bool) -> Self {
        .change(
            doing: "\(allowed ? "turn on" : "turn off") that tool for that client",
            .mutate(.setClientBlock(key: key, kind: .allowedTool, target: tool, blocked: allowed))
        )
    }

    static func setClientAllowList(key: String, on: Bool) -> Self {
        .change(
            doing: "change what that client gets of new servers",
            .mutate(.setClientBlock(key: key, kind: .allowList, target: "*", blocked: on))
        )
    }

    static func setToolLoading(target: String, setting: ToolLoading) -> Self {
        .change(
            doing: "change how that client gets its tools",
            .mutate(.setToolLoading(client: target, setting: setting))
        )
    }

    static func setRemoteAccess(publicURL: String?, authMode: DeviceSignIn) -> Self {
        .change(
            doing: "change how other devices reach Plug",
            .mutate(.setRemoteAccess(publicBaseURL: publicURL, authMode: authMode))
        )
    }

    static func setModernProtocol(clients: Bool, servers: Bool) -> Self {
        .change(doing: "change the MCP version", .mutate(.setModernProtocol(clients: clients, servers: servers)))
    }

    static func removeOwnerPasskey(id: String, last: Bool) -> Self {
        .change(doing: "remove that passkey", .removeOwnerPasskey(credentialID: id, allowLast: last))
    }

    static func setEventExpiration(event: String, setting: String) -> Self {
        .change(
            doing: "change subscription expiration",
            .mutate(.setEventExpiration(event: event, setting: setting))
        )
    }

    static func removeWatch(event: String) -> Self {
        .change(doing: "stop watching \(event)", .mutate(.removeWatch(event: event)))
    }
}

// MARK: - Runner

/// Where a `PlugIntent` turns into work: navigation through the router,
/// everything else through the model.
@MainActor
struct PlugIntentRunner {
    let model: AppModel
    let router: Router
    var showWindow: () -> Void = {}
    /// Starts a checkup. It runs apart from any page, so leaving the page or
    /// closing the window does not stop it.
    var startCheckup: () -> Void = {}

    func run(_ intent: PlugIntent) {
        switch intent {
        case let .change(doing, request):
            Task { await model.actions.perform(doing, request) }
        case let .present(sheet):
            router.present(sheet)
        case let .openWindow(section):
            router.place.section = section
        case .openCurrentWindow:
            break
        case let .reveal(server):
            router.reveal(server: server)
        case let .revealClient(id):
            router.reveal(clientID: id)
        case .checkup:
            router.place.section = .settings
            router.place.settingsPage = .checkup
            startCheckup()
        case .allowBackgroundRunning:
            Task { await model.adopt() }
        case .repairInstallation:
            Task { await model.retry() }
        case .showRepairLog:
            model.openLog()
        case .reconnect:
            Task { await model.retryConnection() }
        case .restartService:
            Task { await model.restartService() }
        case let .setServiceEnabled(enabled):
            Task { await model.setServiceEnabled(enabled) }
        case let .signIn(server):
            Task { await model.actions.signIn(server: server) }
        case let .cancelSignIn(server):
            model.actions.cancelSignIn(server: server)
        case let .signOut(server):
            Task { await model.actions.signOut(server: server) }
        case let .signInClient(name, command):
            Task { await model.actions.signInClient(name: name, command: command) }
        case let .setToolEnabled(tool, enabled):
            Task { await model.actions.setToolEnabled(tool, enabled) }
        case let .linkApp(target):
            Task { await model.actions.setAppLinked(target, true) }
        case let .unlinkApp(target):
            Task { await model.actions.setAppLinked(target, false) }
        case let .replaceClient(old, new):
            Task { await model.actions.replaceClient(old: old, new: new) }
        case .moveKeysToKeychain:
            Task { await model.actions.moveKeysToKeychain() }
        case .addOwnerPasskey:
            Task { await model.actions.addOwnerPasskey() }
        case .refresh:
            Task { await model.refresh(forceCatalog: true) }
        case .checkForUpdates:
            UpdateService.shared.checkForUpdates()
        case .openLogs:
            NSWorkspace.shared.activateFileViewerSelecting([PlugPaths.logs])
        case .dismissActionError:
            model.actions.dismissActionError()
        case .quit:
            quit()
        }
        if intent.opensWindow {
            showWindow()
        }
    }

    /// Quitting the app does not stop Plug, which nothing on screen says once
    /// the icon is gone. So the person chooses, and the app they quit
    /// themselves stays closed.
    private func quit() {
        guard model.serviceEnabled else {
            NSApp.terminate(nil)
            return
        }
        let alert = NSAlert()
        alert.messageText = "Quit Plug?"
        alert.informativeText = "Plug keeps serving your clients. Its menu bar icon stays away until you open Plug again."
        alert.addButton(withTitle: "Quit")
        alert.addButton(withTitle: "Cancel")
        alert.addButton(withTitle: "Turn Plug Off and Quit")
        NSApp.activate(ignoringOtherApps: true)
        switch alert.runModal() {
        case .alertFirstButtonReturn:
            MenuBarPresence.standard.ownerDidQuit()
            NSApp.terminate(nil)
        case .alertThirdButtonReturn:
            Task {
                await model.setServiceEnabled(false)
                // Still on means turning off failed, and the app says why.
                if !model.serviceEnabled { NSApp.terminate(nil) }
            }
        default:
            break
        }
    }
}
