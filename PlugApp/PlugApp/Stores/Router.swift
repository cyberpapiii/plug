import Observation
import SwiftUI

/// Where the window is pointed. Kept outside `AppModel` so navigation never
/// mixes with runtime state.
@MainActor @Observable
final class Router {
    var place = Place()
    /// The tool whose details are open, by its merged name.
    var selectedTool: String?
    /// The one sheet the window is showing, if any.
    var sheet: Sheet?
    var activityScope: ActivityScope = .everything

    enum ActivityScope: String, CaseIterable, Identifiable {
        case everything = "All"
        case problems = "Problems"
        var id: Self { self }
    }

    /// Every sheet the window can show. The window shows one at a time, so
    /// asking for another replaces the one that is up.
    enum Sheet: Identifiable, Hashable, Sendable {
        case guide
        case addServer
        case addClient
        case importServers
        case addWatch
        case editServer(String)
        case renameServer(String)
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
        if let section = sheet.section { place.section = section }
        if let server = sheet.server { place.server = server }
        self.sheet = sheet
    }

    /// Where the window points. Back and Forward move between these.
    struct Place: Equatable {
        var section: AppSection = .servers
        var server: String?
        var client: ClientRoster.Client.ID?
        var event: String?
        var call: UInt64?
        var settingsPage: SettingsPage = .general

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
        place.section = .servers
        place.server = server
    }

    func reveal(clientID: String) {
        place.section = .clients
        place.client = .grant(clientID)
    }
}
