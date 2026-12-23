import Foundation

enum PlugCommandError: LocalizedError, AdvisedError, Equatable {
    case missing
    /// What the command said about its failure, or the caller's words for it.
    case failed(String)
    case unreadable

    var errorDescription: String? {
        switch self {
        case .missing: "Plug is damaged. Download it again and replace this copy."
        case let .failed(message): message
        case .unreadable: "Plug gave an answer it could not read. Try again."
        }
    }

    var advice: String {
        if case let .failed(message) = self { return Explain.advice(forOutside: message) }
        return Explain.fallback
    }
}

/// Runs the `plug` binary shipped inside the app and reads what it prints.
struct PlugCommand: Sendable {
    var runner: any ProcessRunning = ProcessRunner()
    var executable: URL? = BundledPlug.executable

    /// The exit status is the caller's to judge: `plug doctor` exits nonzero
    /// for a checkup that worked and found problems.
    func run(_ arguments: [String], timeout: Duration) async throws -> ProcessResult {
        guard let executable else { throw PlugCommandError.missing }
        return try await runner.run(executable: executable, arguments: arguments, timeout: timeout)
    }

    static func read<Report: Decodable>(
        _ report: Report.Type,
        from result: ProcessResult,
        decoder: JSONDecoder = JSONDecoder()
    ) throws -> Report {
        do { return try decoder.decode(report, from: result.stdout) } catch { throw PlugCommandError.unreadable }
    }
}

extension ProcessResult {
    /// The failure of a command that explains itself on standard error, or
    /// `fallback` for one that said nothing.
    func failure(or fallback: String) -> PlugCommandError {
        .failed(stderrText.isEmpty ? fallback : stderrText)
    }
}
