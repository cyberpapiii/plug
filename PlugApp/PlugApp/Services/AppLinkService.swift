@preconcurrency import Foundation

/// One AI app Plug can be wired into, as reported by `plug clients`.
struct LinkableApp: Identifiable, Equatable, Sendable {
    var id: String { target }
    /// Stable identifier the link and unlink commands take (`claude-desktop`).
    let target: String
    /// Name a person recognizes ("Claude Desktop").
    let name: String
    /// Plug is written into this app's MCP configuration.
    let linked: Bool
    let detected: Bool
    let live: Bool
    let sessions: Int
    /// How a linked app reaches Plug: on this Mac, or over the network.
    let transport: String?
    var linkedServers: [String] = []

    /// The app is linked to reach Plug over the network.
    var overNetwork: Bool { transport?.lowercased() == "http" }

    private enum CodingKeys: String, CodingKey {
        case target, name, linked, detected, live
        case sessions = "live_sessions"
        case transport = "linked_transport"
        case linkedServers = "linked_servers"
    }
}

extension LinkableApp: Decodable {
    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        target = try container.decode(String.self, forKey: .target)
        name = try container.decodeIfPresent(String.self, forKey: .name) ?? target
        linked = try container.decodeIfPresent(Bool.self, forKey: .linked) ?? false
        detected = try container.decodeIfPresent(Bool.self, forKey: .detected) ?? false
        live = try container.decodeIfPresent(Bool.self, forKey: .live) ?? false
        sessions = try container.decodeIfPresent(Int.self, forKey: .sessions) ?? 0
        transport = try container.decodeIfPresent(String.self, forKey: .transport)
        linkedServers = try container.decodeIfPresent([String].self, forKey: .linkedServers) ?? []
    }
}

/// Reads and edits which AI apps are wired into Plug.
///
/// This is the one part of the operator surface the daemon does not own: the
/// wiring lives in each client's own configuration file on disk, and the CLI
/// already knows where those are. Running the bundled binary keeps a single
/// implementation rather than a second copy of that knowledge in Swift.
protocol AppLinking: Sendable {
    func apps() async throws -> [LinkableApp]
    /// Over the network writes Plug's address; otherwise the client runs
    /// Plug's own command on this Mac.
    func link(target: String, overNetwork: Bool, servers: [String]) async throws
    func unlink(target: String) async throws
}

struct AppLinkService: AppLinking {
    private let plug: PlugCommand

    init(runner: any ProcessRunning = ProcessRunner(), executable: URL? = BundledPlug.executable) {
        plug = PlugCommand(runner: runner, executable: executable)
    }

    func apps() async throws -> [LinkableApp] {
        struct Listing: Decodable { let clients: [LinkableApp] }
        return try PlugCommand.read(Listing.self, from: await run(["clients", "--output", "json"])).clients
    }

    func link(target: String, overNetwork: Bool, servers: [String] = []) async throws {
        let transport = overNetwork ? "http" : "stdio"
        try await run(["link", target, "--yes", "--transport", transport, "--output", "json"] + servers.flatMap { ["--server", $0] })
    }

    func unlink(target: String) async throws {
        try await run(["unlink", target, "--yes", "--output", "json"])
    }

    @discardableResult
    private func run(_ arguments: [String]) async throws -> ProcessResult {
        let result = try await plug.run(arguments, timeout: .seconds(30))
        guard result.status == 0 else { throw result.failure(or: "Plug could not update that client.") }
        return result
    }
}
