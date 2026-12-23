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
    var selectedClient: ClientRoster.Client.ID?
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
    enum Sheet: Identifiable, Hashable, Sendable {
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

        var id: Self { self }

        /// The section it opens over. The guide opens over any.
        var section: AppSection? {
            switch self {
            case .guide: nil
            case .addServer, .importServers, .editServer, .renameServer, .addAccount: .servers
            case .addClient: .clients
            case .addWatch: .events
            }
        }

        /// The server it is about, which is selected behind it.
        var server: String? {
            switch self {
            case let .editServer(name), let .renameServer(name), let .addAccount(name): name
            case .guide, .addServer, .addClient, .importServers, .addWatch: nil
            }
        }
    }

    func present(_ sheet: Sheet) {
        if let section = sheet.section { self.section = section }
        if let server = sheet.server { selectedServer = server }
        self.sheet = sheet
    }

    // MARK: Back and forward

    /// Where the window points: the section, the row selected in each, and
    /// the Settings page. Back and Forward move between these, as they do in
    /// Rex and in a browser.
    struct Place: Equatable {
        var section: AppSection
        var server: String?
        var client: ClientRoster.Client.ID?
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
        selectedClient = .grant(clientID)
    }
}
