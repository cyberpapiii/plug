/// The window's sections. Accounts and tools live on the server they belong to,
/// because that is where they are found and fixed.
enum AppSection: String, CaseIterable, Identifiable, Sendable {
    case servers = "Servers"
    case clients = "Clients"
    case events = "Events"
    case activity = "Activity"
    case settings = "Settings"

    var id: Self { self }

    /// The sections that hold what Plug serves, in the sidebar's first group
    /// and on Command-1 to Command-4. Settings sits apart, on Command-comma.
    static let content: [AppSection] = [.servers, .clients, .events, .activity]

    var searchPrompt: String {
        switch self {
        case .servers: "Search servers and tools"
        case .clients: "Search clients"
        case .events: "Search events"
        case .activity: "Search activity"
        case .settings: "Search"
        }
    }

    /// Whether the section has no rows, which leaves nothing to search. An
    /// empty Clients page is one its search emptied, so that one never says so.
    @MainActor func isEmpty(in model: AppModel) -> Bool {
        switch self {
        case .servers: model.situation.servers.isEmpty
        case .events: (model.snapshot.events ?? []).isEmpty
        case .activity: model.activities.isEmpty
        case .clients, .settings: false
        }
    }
}

enum SettingsPage: String, CaseIterable, Identifiable, Sendable {
    case general = "General"
    case permissions = "Permissions"
    case checkup = "Checkup"
    case advanced = "Advanced"

    var id: Self { self }
}
