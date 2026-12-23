import Foundation

protocol ClientRepairing: Sendable {
    func inspect(canonicalExecutable: URL) async throws -> Bool
    func repairAll(canonicalExecutable: URL) async throws
}

struct ClientRepairService: ClientRepairing {
    private let runner: any ProcessRunning

    init(runner: any ProcessRunning = ProcessRunner()) {
        self.runner = runner
    }

    func inspect(canonicalExecutable: URL) async throws -> Bool {
        try await repair(canonicalExecutable, ["--dry-run"]).repairNeeded
    }

    /// A report that does not parse means the repair cannot be trusted to
    /// have run, so it fails like the command did.
    func repairAll(canonicalExecutable: URL) async throws {
        _ = try await repair(canonicalExecutable, [])
    }

    private func repair(_ executable: URL, _ options: [String]) async throws -> ParsedRepairReport {
        let result = try await PlugCommand(runner: runner, executable: executable).run(
            ["repair", "--all"] + options + ["--output", "json"], timeout: .seconds(60)
        )
        guard result.status == 0 else {
            let detail = result.stderrText.isEmpty ? " (exit status \(result.status))." : ": \(result.stderrText)"
            throw PlugCommandError.failed("Plug could not update your clients' settings\(detail)")
        }
        return try PlugCommand.read(ParsedRepairReport.self, from: result)
    }
}

/// The CLI's own verdict on its report, so the rule for which links need
/// repair lives only in `PlugLinkDisposition::needs_repair`.
private struct ParsedRepairReport: Decodable {
    let repairNeeded: Bool

    private enum CodingKeys: String, CodingKey {
        case repairNeeded = "repair_needed"
    }
}
