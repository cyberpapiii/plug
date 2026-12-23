import Foundation
import PlugIPC

/// A server's config and what it said about itself, joined by name.
struct ServerOrigin: Equatable, Sendable {
    var config: ServerConfig?
    var upstream: UpstreamInfo?
}

/// How the app asks the daemon anything. An operator request carries the
/// daemon's token, read from its file per request so a token the daemon
/// rotated is picked up without a restart.
@MainActor
struct DaemonClient {
    var clientVersion: String { ipc.clientVersion }
    private let ipc: PlugIPCClient
    private let tokenURL: URL

    init(ipc: PlugIPCClient, tokenURL: URL) {
        self.ipc = ipc
        self.tokenURL = tokenURL
    }

    /// How long a change may take. The daemon answers once the servers the
    /// change starts are up, and one may take 30 s (`timeout_secs`).
    /// `REQUEST_TIMEOUT` in `plug/src/ipc_client.rs` is the same limit.
    private static let changeTimeout: TimeInterval = 60

    /// This daemon over a connection of its own, for requests that outlast a
    /// poll: polls neither wait behind them nor lend them their short limit.
    func forChanges() -> Self {
        Self(
            ipc: PlugIPCClient(
                socketURL: ipc.socketURL, clientVersion: clientVersion, requestTimeout: Self.changeTimeout
            ),
            tokenURL: tokenURL
        )
    }

    func handshake() async throws -> OperatorHandshake { try await ipc.connect() }

    func disconnect() async { await ipc.disconnect() }

    func send(_ request: OperatorRequest) async throws -> IPCResponse {
        try await ipc.request(.operator(token: token(), request))
    }

    func snapshot() async throws -> OperatorSnapshot {
        guard case let .snapshot(value) = try await send(.snapshot) else {
            throw PlugIPCError.unexpectedResponse("OperatorSnapshot")
        }
        return value
    }

    /// Nil when the daemon answered with something other than calls.
    func activity(after cursor: UInt64, limit: Int) async throws -> [ActivityEvent]? {
        guard case let .activity(events) = try await send(
            .activity(afterSequence: cursor, limit: limit, failuresOnly: false)
        ) else { return nil }
        return events
    }

    /// Nil when the daemon answered with something other than tools.
    func tools() async throws -> [ToolInfo]? {
        guard case let .tools(tools) = try await ipc.request(.listTools) else { return nil }
        return tools
    }

    func serverConfig(name: String) async throws -> ServerConfig {
        guard case let .serverConfig(returnedName, config) = try await send(.serverConfig(name: name)),
              returnedName == name else {
            throw PlugIPCError.unexpectedResponse("ServerConfig")
        }
        return config
    }

    /// What every server said about itself, with the configs of the servers
    /// named. There is no request for every config at once, so each named
    /// server costs one request; a failed read leaves that part out.
    func origins(configsFor names: [String]) async -> [String: ServerOrigin] {
        var origins: [String: ServerOrigin] = [:]
        if case let .status(servers)? = try? await ipc.request(.status) {
            for server in servers where origins[server.serverId] == nil {
                origins[server.serverId] = ServerOrigin(upstream: server.upstream)
            }
        }
        for name in names {
            origins[name, default: ServerOrigin()].config = try? await serverConfig(name: name)
        }
        return origins
    }

    /// The operations of the OpenAPI document at `spec`, which the daemon may
    /// have to fetch.
    func describeAPI(_ spec: String) async throws -> APISummary {
        guard case let .apiDescribed(api) = try await send(.describeAPI(spec: spec)) else {
            throw PlugIPCError.unexpectedResponse("ApiDescribed")
        }
        return api
    }

    private func token() throws -> String {
        try String(contentsOf: tokenURL, encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines)
    }
}
