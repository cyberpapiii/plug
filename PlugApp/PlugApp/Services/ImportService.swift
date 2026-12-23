import Foundation
import PlugIPC

struct DiscoveredServer: Identifiable, Equatable, Sendable {
    var id: String { "\(source)/\(name)" }
    let name: String
    /// The client it was found in, by its link target.
    let source: String
    let sourceName: String
    let config: ServerConfig
    let detail: String
}

struct ImportScan: Equatable, Sendable {
    var servers: [DiscoveredServer] = []
    /// Apps whose settings could not be read, named so the person can see
    /// that the scan was incomplete rather than empty.
    var unreadable: [String] = []

    var isEmpty: Bool { servers.isEmpty }
}

protocol ImportScanning: Sendable {
    func scan() async throws -> ImportScan
}

/// `plug import` with JSON output only reports and writes nothing, so it is safe
/// to run the moment the sheet opens.
struct ImportService: ImportScanning {
    private let plug: PlugCommand

    init(runner: any ProcessRunning = ProcessRunner(), executable: URL? = BundledPlug.executable) {
        plug = PlugCommand(runner: runner, executable: executable)
    }

    func scan() async throws -> ImportScan {
        let result = try await plug.run(["import", "--output", "json"], timeout: .seconds(20))
        guard !result.stdout.isEmpty else {
            throw result.failure(or: "Plug could not read your other clients' settings.")
        }
        return try ImportScan(result)
    }
}

extension ImportScan {
    /// The parts of `plug import --output json` the sheet reads. Each server
    /// keeps its whole configuration, so what is imported is what was found.
    fileprivate struct Report: Decodable {
        struct Scanned: Decodable {
            let sourceName: String
            let error: String?
        }

        struct Found: Decodable {
            let name: String
            let sourceTarget: String
            let sourceName: String
            let config: ServerConfig
        }

        let scanned: [Scanned]
        let newServers: [Found]
    }

    init(_ result: ProcessResult) throws {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let report = try PlugCommand.read(Report.self, from: result, decoder: decoder)
        let unreadable = report.scanned.filter { !($0.error ?? "").isEmpty }.map(\.sourceName)
        let servers = report.newServers.compactMap(DiscoveredServer.init)
        self.init(servers: servers, unreadable: unreadable.sorted())
    }
}

private extension DiscoveredServer {
    /// Nil for an entry with no name, or nothing to run or reach.
    init?(_ found: ImportScan.Report.Found) {
        let config = found.config
        let detail: String
        if let url = config.url, !url.isEmpty {
            detail = url
        } else if let command = config.command, !command.isEmpty {
            detail = ([command] + config.args).joined(separator: " ")
        } else {
            return nil
        }
        guard !found.name.isEmpty else { return nil }
        self.init(
            name: found.name,
            source: found.sourceTarget,
            sourceName: found.sourceName,
            config: config,
            detail: detail
        )
    }
}
