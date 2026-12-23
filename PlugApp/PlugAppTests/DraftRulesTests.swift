import XCTest
import PlugIPC
@testable import Plug

/// `testdata/draft_rules.json` holds the daemon's rules for what the app
/// checks before sending a draft; `plug-core/tests/draft_rules_golden.rs`
/// checks the daemon against the same file.
final class DraftRulesTests: XCTestCase {
    private struct Rules: Decodable {
        struct Account: Decodable {
            let server: String
            let account: String
            let name: String?
        }
        struct CustomClient: Decodable {
            let named: String
            let target: String?
        }
        struct Segment: Decodable {
            let server: String
            let segment: String?
        }
        struct Rename: Decodable {
            let from: String
            let to: String
            let accepted: Bool
        }
        struct Connect: Decodable {
            let client: String?
            let server: String?
            let arguments: [String]
        }
        struct Words: Decodable {
            let toolLoading: [ToolLoading]
            let signIn: [DeviceSignIn]
            let serverTransport: [ServerTransport]
            let sessionTransport: [SessionTransport]
        }
        struct WatchName: Decodable {
            let tool: String
            let name: String
        }
        struct Expiration: Decodable {
            let setting: String
            let accepted: Bool
        }
        let serverSegments: [Segment]
        let renames: [Rename]
        let connectArguments: [Connect]
        let watchNames: [WatchName]
        let expirations: [Expiration]
        let words: Words
        let toolLoadingRestartKey: String
        let apiCallsAtOnce: Int
        let apiOperationLimit: Int
        let accounts: [Account]
        let customClientPrefix: String
        let customClients: [CustomClient]
    }

    private func rules() throws -> Rules {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(Rules.self, from: Data(contentsOf: testDataURL("draft_rules.json")))
    }

    func testAnAPIServerTakesTheDaemonsNumberOfOperations() throws {
        XCTAssertEqual(try rules().apiOperationLimit, APISummary.operationLimit)
        XCTAssertEqual(try rules().apiCallsAtOnce, ServerConfig.api("spec.json").maxConcurrent)
    }

    func testAnAccountIsNamedTheWayTheDaemonNamesIt() throws {
        for account in try rules().accounts {
            let label = AccountDraft.label(from: account.account)
            XCTAssertEqual(
                label.map { AccountDraft.serverName(server: account.server, label: $0) },
                account.name,
                account.account
            )
        }
    }

    func testANamedClientGetsAKeyTheDaemonAccepts() throws {
        let rules = try rules()
        XCTAssertEqual(rules.customClientPrefix, AddClient.customPrefix)
        for client in rules.customClients {
            XCTAssertEqual(AddClient.customTarget(named: client.named), client.target, client.named)
        }
    }

    func testAServersAddressIsTheOneTheDaemonAnswersAt() throws {
        for rule in try rules().serverSegments {
            XCTAssertEqual(ServerName.segment(rule.server), rule.segment, rule.server)
            XCTAssertEqual(
                ServerName.address(of: rule.server, under: "https://plug.example.com/mcp"),
                rule.segment.map { "https://plug.example.com/mcp/\($0)" },
                rule.server
            )
        }
    }

    func testARenameIsRefusedWhenTheDaemonRefusesIt() throws {
        for rename in try rules().renames {
            let typed = rename.to.trimmingCharacters(in: .whitespacesAndNewlines)
            let refusal = ServerName.refusal(renaming: rename.from, to: typed, among: ["workspace", "gmail"])
            XCTAssertEqual(refusal == nil, rename.accepted, rename.to)
        }
    }

    func testAPastedCommandHasTheArgumentsPlugKnows() throws {
        for connect in try rules().connectArguments {
            XCTAssertEqual(AddClient.arguments(target: connect.client, server: connect.server), connect.arguments)
        }
    }

    func testAWatchIsNamedTheWayTheDaemonAccepts() throws {
        for watch in try rules().watchNames {
            XCTAssertEqual(WatchDraft.name(fromTool: watch.tool), watch.name)
        }
    }

    func testAnExpirationIsOfferedOnlyWhenTheDaemonTakesIt() throws {
        for expiration in try rules().expirations {
            let offered = EventExpiration(rawValue: expiration.setting) != nil
                || EventExpiration.maximum(expiration.setting, unit: 1) != nil
            XCTAssertEqual(offered, expiration.accepted, expiration.setting)
        }
    }

    func testToolLoadingWaitsUnderTheDaemonsKey() throws {
        XCTAssertEqual(try rules().toolLoadingRestartKey, ClientToolLoading.restartKey)
    }

    /// Decoding refuses a word the app has no case for.
    func testTheAppHasEveryWordTheDaemonUses() throws {
        let words = try rules().words
        XCTAssertEqual(words.toolLoading, ToolLoading.allCases)
        XCTAssertEqual(words.signIn, DeviceSignIn.allCases)
        XCTAssertEqual(words.serverTransport, ServerTransport.allCases)
        XCTAssertEqual(words.sessionTransport, SessionTransport.allCases)
    }
}
