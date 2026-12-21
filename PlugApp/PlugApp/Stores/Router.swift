import AppKit
import PlugIPC
import Observation
import SwiftUI

/// Where the window is pointed. Kept outside `AppModel` so navigation never
/// mixes with runtime state.
@MainActor @Observable
final class Router {
    var section: AppSection = .servers
    var selectedServer: String?
    /// The tool whose details are open, by its merged name.
    var selectedTool: String?
    /// The one sheet the window is showing, if any.
    var sheet: Sheet?
    /// The selected row in each of the other sections.
    var selectedClient: String?
    var selectedEvent: String?
    var selectedCall: UInt64?
    /// Whether Activity shows every call or only the failed ones.
    var activityScope: ActivityScope = .everything

    enum ActivityScope: String, CaseIterable, Identifiable {
        case everything = "All"
        case problems = "Problems"
        var id: Self { self }
    }
    /// The page of Settings that is open.
    var settingsPage: SettingsPage = .general

    /// Every sheet the window can show. The window shows one at a time, so
    /// asking for another replaces the one that is up.
    enum Sheet: Identifiable, Equatable, Sendable {
        case guide
        case addServer
        case addClient
        case importServers
        case addWatch
        /// A server's settings, open for editing.
        case editServer(String)
        /// A server getting a new name.
        case renameServer(String)
        /// A server getting a second account.
        case addAccount(String)

        var id: String {
            switch self {
            case .guide: "guide"
            case .addServer: "addServer"
            case .addClient: "addClient"
            case .importServers: "importServers"
            case .addWatch: "addWatch"
            case let .editServer(name): "editServer:\(name)"
            case let .renameServer(name): "renameServer:\(name)"
            case let .addAccount(server): "addAccount:\(server)"
            }
        }
    }

    // MARK: Back and forward

    /// Where the window points: the section, the row selected in each, and
    /// the Settings page. Back and Forward move between these, as they do in
    /// Rex and in a browser.
    struct Place: Equatable {
        var section: AppSection
        var server: String?
        var client: String?
        var event: String?
        var call: UInt64?
        var settingsPage: SettingsPage

        /// The selection that matters in this place's section.
        fileprivate var selection: AnyHashable? {
            switch section {
            case .servers: server
            case .clients: client
            case .events: event
            case .activity: call
            case .settings: settingsPage
            }
        }
    }

    var place: Place {
        get {
            Place(
                section: section, server: selectedServer, client: selectedClient,
                event: selectedEvent, call: selectedCall, settingsPage: settingsPage
            )
        }
        set {
            section = newValue.section
            selectedServer = newValue.server
            selectedClient = newValue.client
            selectedEvent = newValue.event
            selectedCall = newValue.call
            settingsPage = newValue.settingsPage
        }
    }

    private(set) var backStack: [Place] = []
    private(set) var forwardStack: [Place] = []
    /// Set while Back or Forward moves the window, so that move is not
    /// itself recorded.
    private var travelling = false
    private static let historyLimit = 50

    var canGoBack: Bool { !backStack.isEmpty }
    var canGoForward: Bool { !forwardStack.isEmpty }

    /// Called whenever the window has moved. A section filling in its first
    /// selection on its own is not a step of its own: Back from there goes to
    /// where the person was before.
    func didMove(from old: Place, to new: Place) {
        if travelling {
            travelling = false
            return
        }
        guard old != new else { return }
        if old.section == new.section, old.selection == nil { return }
        backStack.append(old)
        if backStack.count > Self.historyLimit { backStack.removeFirst() }
        forwardStack.removeAll()
    }

    func goBack() {
        guard let previous = backStack.popLast() else { return }
        forwardStack.append(place)
        // A move to where the window already is changes nothing, and no
        // change comes back to clear the flag.
        travelling = previous != place
        place = previous
    }

    func goForward() {
        guard let next = forwardStack.popLast() else { return }
        backStack.append(place)
        travelling = next != place
        place = next
    }

    func reveal(server: String) {
        section = .servers
        selectedServer = server
    }

    func reveal(clientID: String) {
        section = .clients
        selectedClient = ClientEntry.id(grant: clientID)
    }
}

/// Where a `PlugIntent` turns into work: navigation here, everything else
/// through the model.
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
        case .allowBackgroundRunning:
            Task { await model.adopt() }
        case .repairInstallation:
            Task { await model.retry() }
        case .showRepairLog:
            model.openLog()
        case .reconnect:
            Task { await model.retryConnection() }
        case let .signIn(server):
            Task { await model.actions.signIn(server: server) }
        case let .cancelSignIn(server):
            model.actions.cancelSignIn(server: server)
        case let .signInClient(name, command):
            Task { await model.actions.signInClient(name: name, command: command) }
        case let .restartServer(name):
            perform("restart \(name)", .restartServer(serverID: name))
        case let .setServerEnabled(name, enabled):
            perform("turn \(name) \(enabled ? "on" : "off")", .mutate(.setServerEnabled(name: name, enabled: enabled)))
        case let .editServer(name):
            router.reveal(server: name)
            router.sheet = .editServer(name)
        case let .renameServer(name):
            router.reveal(server: name)
            router.sheet = .renameServer(name)
        case let .addAccount(server):
            router.reveal(server: server)
            router.sheet = .addAccount(server)
        case let .setToolEnabled(tool, enabled):
            Task { await model.actions.setToolEnabled(tool, enabled) }
        case let .linkApp(target):
            Task { await model.actions.setAppLinked(target, true) }
        case let .unlinkApp(target):
            Task { await model.actions.setAppLinked(target, false) }
        case let .removeServer(name):
            if router.selectedServer == name { router.selectedServer = nil }
            perform("remove \(name)", .mutate(.removeServer(name: name)))
        case let .revokeClient(id):
            perform("remove that client's access", .revokeClient(clientID: id))
        case let .renameClient(key, name):
            perform("rename the client", .mutate(.renameClient(key: key, name: name)))
        case let .replaceClient(old, new):
            Task { await model.actions.replaceClient(old: old, new: new) }
        case let .setClientPlace(key, place):
            perform("say where the client runs", .mutate(.setClientPlace(key: key, place: place)))
        case let .setClientServerBlocked(key, server, blocked):
            perform(
                "\(blocked ? "turn off" : "turn on") \(server) for that client",
                .mutate(.setClientBlock(key: key, kind: .server, target: server, blocked: blocked))
            )
        case let .setClientToolBlocked(key, tool, blocked):
            perform(
                "\(blocked ? "turn off" : "turn on") that tool for that client",
                .mutate(.setClientBlock(key: key, kind: .tool, target: tool, blocked: blocked))
            )
        case let .setClientServerAllowed(key, server, allowed):
            perform(
                "\(allowed ? "turn on" : "turn off") \(server) for that client",
                .mutate(.setClientBlock(key: key, kind: .allowedServer, target: server, blocked: allowed))
            )
        case let .setClientToolAllowed(key, tool, allowed):
            perform(
                "\(allowed ? "turn on" : "turn off") that tool for that client",
                .mutate(.setClientBlock(key: key, kind: .allowedTool, target: tool, blocked: allowed))
            )
        case let .setClientAllowList(key, on):
            perform(
                "change what that client gets of new servers",
                .mutate(.setClientBlock(key: key, kind: .allowList, target: "*", blocked: on))
            )
        case let .setToolLoading(target, setting):
            perform("change how that client gets its tools", .mutate(.setToolLoading(client: target, setting: setting)))
        case let .setRemoteAccess(url, authMode):
            perform(
                "change how other devices reach Plug",
                .mutate(.setRemoteAccess(publicBaseURL: url, authMode: authMode))
            )
        case let .setModernProtocol(clients, servers):
            perform("change the MCP version", .mutate(.setModernProtocol(clients: clients, servers: servers)))
        case .moveKeysToKeychain:
            Task { await model.actions.moveKeysToKeychain() }
        case .addOwnerPasskey:
            Task { await model.actions.addOwnerPasskey() }
        case let .removeOwnerPasskey(id, last):
            perform("remove that passkey", .removeOwnerPasskey(credentialID: id, allowLast: last))
        case .addServer:
            router.section = .servers
            router.sheet = .addServer
        case .addClient:
            router.section = .clients
            router.sheet = .addClient
        case .addWatch:
            router.section = .events
            router.sheet = .addWatch
        case let .setEventExpiration(event, setting):
            perform("change subscription expiration", .mutate(.setEventExpiration(event: event, setting: setting)))
        case let .removeWatch(event):
            perform("stop watching \(event)", .mutate(.removeWatch(event: event)))
        case .importServers:
            router.section = .servers
            router.sheet = .importServers
        case let .signOut(server):
            Task { await model.actions.signOut(server: server) }
        case let .openWindow(section):
            router.section = section
        case .showGuide:
            router.sheet = .guide
        case .openSettings:
            router.section = .settings
        case .checkup:
            router.section = .settings
            router.settingsPage = .checkup
            startCheckup()
        case .openCurrentWindow:
            break
        case let .reveal(server):
            router.reveal(server: server)
        case let .revealClient(id):
            router.reveal(clientID: id)
        case .checkForUpdates:
            UpdateService.shared.checkForUpdates()
        case .restartService:
            Task { await model.restartService() }
        case let .setServiceEnabled(enabled):
            Task { await model.setServiceEnabled(enabled) }
        case .refresh:
            Task { await model.refresh(forceCatalog: true) }
        case .reloadConfiguration:
            perform("reload the settings file", .reload)
        case .openLogs:
            NSWorkspace.shared.activateFileViewerSelecting([
                PlugPaths.logs,
            ])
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

    private func perform(_ doing: String, _ request: OperatorRequest) {
        Task { await model.actions.perform(doing, request) }
    }
}
