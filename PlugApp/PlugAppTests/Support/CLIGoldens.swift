import Foundation
@testable import Plug

/// A report as the CLI prints it, from `testdata/cli`. `plug/src/cli_goldens.rs`
/// writes these files from the types the commands print.
func cliGolden(_ name: String) throws -> Data {
    try Data(contentsOf: testDataURL("cli/\(name)"))
}

/// The command lines the app runs, by name, from `testdata/cli/commands.json`,
/// which `plug/src/cli_goldens.rs` parses with the CLI's own parser.
func cliCommands() throws -> [String: [String]] {
    try JSONDecoder().decode([String: [String]].self, from: cliGolden("commands.json"))
}

/// The daemon's replies from `testdata/ipc/responses.json`, by the name
/// `plug-core/tests/ipc_goldens.rs` files each under.
func ipcResponseGoldens() throws -> [String: [String: Any]] {
    let data = try Data(contentsOf: testDataURL("ipc/responses.json"))
    guard let replies = try JSONSerialization.jsonObject(with: data) as? [String: [String: Any]] else {
        throw CocoaError(.fileReadCorruptFile)
    }
    return replies
}

func testDataURL(_ path: String) throws -> URL {
    var root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
    while !FileManager.default.fileExists(atPath: root.appending(path: "testdata").path) {
        let parent = root.deletingLastPathComponent()
        guard parent != root else { throw CocoaError(.fileNoSuchFile) }
        root = parent
    }
    return root.appending(path: "testdata").appending(path: path)
}

extension ProcessResult {
    static func golden(_ name: String, status: Int32 = 0) throws -> ProcessResult {
        ProcessResult(status: status, stdout: try cliGolden(name), stderr: Data())
    }
}
