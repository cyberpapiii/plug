@preconcurrency import Foundation

struct Check: Identifiable, Equatable, Sendable, Decodable {
    enum Result: String, Equatable, Sendable {
        case pass, warn, fail
    }

    var id: String { name }
    let name: String
    /// What the row says. The runtime owns these words, so the app and
    /// `plug doctor` name every check the same way.
    let title: String
    let result: Result
    let message: String
    let fix: String?

    private enum CodingKeys: String, CodingKey {
        case name, title, status, message
        case fix = "fix_suggestion"
    }

    init(name: String, title: String? = nil, result: Result, message: String, fix: String? = nil) {
        self.name = name
        self.title = title ?? Self.readable(name)
        self.result = result
        self.message = message
        self.fix = fix
    }

    /// As `CheckResult` serializes. A status Plug does not know is a
    /// problem, never a pass.
    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        name = try container.decode(String.self, forKey: .name)
        title = try container.decode(String.self, forKey: .title)
        message = try container.decode(String.self, forKey: .message)
        fix = try container.decodeIfPresent(String.self, forKey: .fix)
        result = switch try container.decode(String.self, forKey: .status) {
        case "Pass": .pass
        case "Warn": .warn
        default: .fail
        }
    }

    private static func readable(_ name: String) -> String {
        name.replacingOccurrences(of: "_", with: " ")
    }
}

struct Checkup: Equatable, Sendable, Decodable {
    let checks: [Check]

    var problems: [Check] { checks.filter { $0.result == .fail } }
    var warnings: [Check] { checks.filter { $0.result == .warn } }
    var isClean: Bool { problems.isEmpty && warnings.isEmpty }

    var headline: String {
        if checks.isEmpty { return "Nothing was checked" }
        if isClean { return "All \(checks.count) checks passed" }
        var parts: [String] = []
        if !problems.isEmpty {
            parts.append(problems.count.counted("problem"))
        }
        if !warnings.isEmpty {
            parts.append(warnings.count.counted("warning"))
        }
        return parts.joined(separator: ", ")
    }

    var ordered: [Check] {
        problems + warnings + checks.filter { $0.result == .pass }
    }
}

protocol CheckupRunning: Sendable {
    func run() async throws -> Checkup
    func configPath() async -> URL?
}

/// The checks live in the CLI, where they can see the config, the port, the
/// launchd jobs and the servers.
struct CheckupService: CheckupRunning {
    private let plug: PlugCommand

    init(runner: any ProcessRunning = ProcessRunner(), executable: URL? = BundledPlug.executable) {
        plug = PlugCommand(runner: runner, executable: executable)
    }

    func run() async throws -> Checkup {
        try PlugCommand.read(
            Checkup.self, from: await plug.run(["doctor", "--output", "json"], timeout: .seconds(60))
        )
    }

    func configPath() async -> URL? {
        guard let result = try? await plug.run(["config", "path"], timeout: .seconds(15)) else { return nil }
        return result.stdoutText.isEmpty ? nil : URL(filePath: result.stdoutText)
    }
}
