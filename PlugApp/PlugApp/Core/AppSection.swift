/// What the window is for. Signing in to a server used to be its own section,
/// and so did tools; both now live on the server they belong to, because a
/// server's account and its tools are found and fixed where the server is.
/// Settings was its own window, and is now the window's last section: it
/// repeated the sidebar's top, and five short groups did not need a window.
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

    /// Tools are searched from Servers, so its field says so.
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

/// The pages of Settings, listed beside the one that is open, as every
/// other section lists its rows. Plug at the top of the sidebar opens them;
/// General comes first and starts with Plug itself: whether it runs, and
/// Restart and Turn Off.
enum SettingsPage: String, CaseIterable, Identifiable, Sendable {
    case general = "General"
    case permissions = "Permissions"
    case checkup = "Checkup"
    case advanced = "Advanced"

    var id: Self { self }
}
