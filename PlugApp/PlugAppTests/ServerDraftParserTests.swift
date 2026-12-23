import PlugIPC
import XCTest
@testable import Plug

final class ServerDraftParserTests: XCTestCase {
    /// A paste that does not parse fails the test that made it.
    private func draft(_ text: String, file: StaticString = #filePath, line: UInt = #line) throws -> ServerDraft {
        let parsed = ServerDraftParser.parse(text)
        guard case let .draft(draft) = parsed else {
            XCTFail("expected a draft, got \(parsed)", file: file, line: line)
            throw ParseFailed()
        }
        return draft
    }

    private struct ParseFailed: Error {}

    /// Every entry `plug import` reads, as `plug-core/tests/server_entries_golden.rs`
    /// pins it, is read the same way when it is pasted.
    func testAPastedEntryIsReadAsPlugImportReadsIt() throws {
        struct Case: Decodable {
            struct Server: Decodable {
                let transport: ServerTransport
                let command: String?
                let args: [String]
                let url: String?
                let env: [String: String]
                let enabled: Bool
            }
            let name: String
            let server: Server?
        }
        let data = try Data(contentsOf: testDataURL("server_entries.json"))
        let cases = try JSONDecoder().decode([Case].self, from: data)
        let entries = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [[String: Any]])
        for (testCase, raw) in zip(cases, entries) {
            let block = try JSONSerialization.data(withJSONObject: ["mcpServers": [testCase.name: raw["entry"]!]])
            let parsed = ServerDraftParser.parse(String(decoding: block, as: UTF8.self))
            guard let expected = testCase.server else {
                if case .unreadable = parsed {} else { XCTFail("\(testCase.name): \(parsed)") }
                continue
            }
            guard case let .draft(draft) = parsed else {
                XCTFail("\(testCase.name): \(parsed)")
                continue
            }
            XCTAssertEqual(draft.name, testCase.name)
            XCTAssertEqual(draft.config.transport, expected.transport, testCase.name)
            XCTAssertEqual(draft.config.command, expected.command, testCase.name)
            XCTAssertEqual(draft.config.args, expected.args, testCase.name)
            XCTAssertEqual(draft.config.url, expected.url, testCase.name)
            XCTAssertEqual(draft.config.env, expected.env, testCase.name)
            XCTAssertEqual(draft.config.enabled, expected.enabled, testCase.name)
        }
    }

    func testEmptyPasteIsNotAnError() {
        XCTAssertEqual(ServerDraftParser.parse("   \n "), .empty)
    }

    func testReadmeStyleMCPServersBlock() throws {
        let draft = try draft("""
        {
          "mcpServers": {
            "linear": {
              "command": "npx",
              "args": ["-y", "linear-mcp@latest"],
              "env": { "LINEAR_API_KEY": "secret" }
            }
          }
        }
        """)
        XCTAssertEqual(draft.name, "linear")
        XCTAssertEqual(draft.config.command, "npx")
        XCTAssertEqual(draft.config.args, ["-y", "linear-mcp@latest"])
        XCTAssertEqual(draft.config.env, ["LINEAR_API_KEY": "secret"])
        XCTAssertEqual(draft.config.transport, .stdio)
        XCTAssertTrue(draft.facts.contains { $0.label == "Variables" && $0.value == "LINEAR_API_KEY" })
    }

    func testBareEntryWithoutTheWrapper() throws {
        let draft = try draft(#"{ "figma": { "command": "figma-console-mcp" } }"#)
        XCTAssertEqual(draft.name, "figma")
        XCTAssertEqual(draft.config.command, "figma-console-mcp")
    }

    func testRemoteEntryKeepsURLAndLiftsBearerToken() throws {
        let draft = try draft("""
        {
          "notion": {
            "url": "https://mcp.notion.com/mcp",
            "headers": { "Authorization": "Bearer abc123" }
          }
        }
        """)
        XCTAssertEqual(draft.config.transport, .http)
        XCTAssertEqual(draft.config.url, "https://mcp.notion.com/mcp")
        XCTAssertEqual(draft.config.authToken, "abc123")
    }

    func testTruncatedJSONExplainsItselfInsteadOfFailingSilently() {
        guard case let .unreadable(reason) = ServerDraftParser.parse(#"{ "mcpServers": {"#) else {
            return XCTFail("expected an explanation")
        }
        XCTAssertTrue(reason.contains("braces"), reason)
    }

    func testJSONWithNoServerBodyIsRefusedClearly() {
        guard case .unreadable = ServerDraftParser.parse(#"{ "notes": "hello" }"#) else {
            return XCTFail("expected an explanation")
        }
    }

    func testPlainURLBecomesARemoteServerNamedForItsHost() throws {
        let draft = try draft("https://mcp.linear.app/sse")
        XCTAssertEqual(draft.name, "linear")
        XCTAssertEqual(draft.config.url, "https://mcp.linear.app/sse")
        XCTAssertEqual(draft.config.transport, .http)
    }

    func testAServerIsNamedForItsMakerNotForAGenericHostLabel() throws {
        XCTAssertEqual(try draft("https://mcp.notion.com/mcp").name, "notion")
        XCTAssertEqual(try draft("https://www.example.com/mcp").name, "example")
        XCTAssertEqual(try draft("https://api.mcp.example.com/mcp").name, "example")
        XCTAssertEqual(try draft("https://MCP.Example.com/mcp").name.lowercased(), "example")
        // A label that is not generic stays, and the last two labels are
        // never dropped.
        XCTAssertEqual(try draft("https://tools.example.com/mcp").name, "tools")
        XCTAssertEqual(try draft("https://mcp.com/mcp").name, "mcp")
    }

    func testAnOpenAPIDocumentAddressBecomesAnAPIServer() throws {
        let draft = try draft("https://petstore3.swagger.io/api/v3/openapi.json")
        XCTAssertEqual(draft.name, "petstore3")
        XCTAssertEqual(draft.config.transport, .openapi)
        XCTAssertEqual(draft.config.spec, "https://petstore3.swagger.io/api/v3/openapi.json")
        XCTAssertNil(draft.config.url)
        XCTAssertTrue(draft.fromAddress)
        XCTAssertTrue(draft.facts.contains { $0.label == "Kind" && $0.value.hasPrefix("Web API") })
    }

    func testThePersonCanCorrectTheGuessAboutAnAddress() throws {
        guard case let .draft(api) = ServerDraftParser.parse(
            "https://api.example.com/v1/spec", addressIsAPI: true
        ) else { return XCTFail("expected a draft") }
        XCTAssertEqual(api.config.transport, .openapi)
        XCTAssertEqual(api.config.spec, "https://api.example.com/v1/spec")

        guard case let .draft(server) = ServerDraftParser.parse(
            "https://example.com/openapi.json", addressIsAPI: false
        ) else { return XCTFail("expected a draft") }
        XCTAssertEqual(server.config.transport, .http)
        XCTAssertEqual(server.config.url, "https://example.com/openapi.json")
        XCTAssertNil(server.config.spec)
    }

    func testAnOpenAPIFileOnThisMacBecomesAnAPIServer() throws {
        let draft = try draft("~/Documents/billing.yaml")
        XCTAssertEqual(draft.name, "billing")
        XCTAssertEqual(draft.config.transport, .openapi)
        XCTAssertEqual(draft.config.spec, "~/Documents/billing.yaml")
        XCTAssertFalse(draft.fromAddress)

        // A path to a program is still a command.
        XCTAssertEqual(try self.draft("/usr/local/bin/server --flag").config.transport, .stdio)
    }

    func testShellCommandKeepsArgumentsAndLiftsEnvironmentPrefixes() throws {
        let draft = try draft("GITHUB_TOKEN=abc npx -y @modelcontextprotocol/server-github")
        XCTAssertEqual(draft.config.command, "npx")
        XCTAssertEqual(draft.config.args, ["-y", "@modelcontextprotocol/server-github"])
        XCTAssertEqual(draft.config.env, ["GITHUB_TOKEN": "abc"])
    }

    func testNameIsGuessedFromThePackageNotTheRunner() throws {
        XCTAssertEqual(try draft("npx -y linear-mcp@1.2.0").name, "linear")
        XCTAssertEqual(try draft("uvx mcp-server-fetch").name, "fetch")
        XCTAssertEqual(try draft("/usr/local/bin/my-server --stdio").name, "my-server")
    }

    func testQuotedPathsSurviveTokenizing() throws {
        let draft = try draft(#"node "/Users/me/My Servers/index.js" --stdio"#)
        XCTAssertEqual(draft.config.command, "node")
        XCTAssertEqual(draft.config.args, ["/Users/me/My Servers/index.js", "--stdio"])
    }

    func testEnvironmentOnlyPasteAsksForTheCommand() {
        guard case let .unreadable(reason) = ServerDraftParser.parse("FOO=bar BAZ=qux") else {
            return XCTFail("expected an explanation")
        }
        XCTAssertTrue(reason.contains("command"), reason)
    }

    private func api(_ count: Int) -> APISummary {
        APISummary(title: "Pets", operations: (0 ..< count).map {
            APIOperation(name: "op\($0)", method: "GET", path: "/p\($0)", summary: "", tag: $0 % 2 == 0 ? "even" : nil)
        })
    }

    func testASmallAPIStartsWholeAndSavesNoList() {
        var choice = APIOperationChoice(api: api(3))
        XCTAssertNil(choice.problem)
        XCTAssertEqual(choice.setting, [])
        choice.chosen.remove("op1")
        XCTAssertEqual(choice.setting, ["op0", "op2"])
        XCTAssertEqual(choice.groups.map(\.tag), ["even", "Other"])
    }

    func testALargeAPIMustBeNarrowedBeforeItIsAdded() {
        var choice = APIOperationChoice(api: api(APISummary.operationLimit + 1))
        XCTAssertNotNil(choice.problem)
        choice.chosen = ["op4", "op2"]
        XCTAssertNil(choice.problem)
        XCTAssertEqual(choice.setting, ["op2", "op4"])
        choice.chosen = Set(choice.api.operations.map(\.name))
        XCTAssertNotNil(choice.problem)
    }

    func testPreviewNeverInventsFactsItDoesNotHave() throws {
        let draft = try draft("my-server")
        XCTAssertEqual(draft.facts.map(\.label), ["Runs", "Where"])
    }
}

/// Add Server and Edit are one form. It starts from a whole server and gives
/// one back.
final class ServerFormTests: XCTestCase {
    func testAnUntouchedFormGivesBackTheServerItStartedFrom() {
        var config = ServerConfig.command("npx", args: ["-y", "linear mcp"])
        config.env = ["API_KEY": "abc", "REGION": "us"]
        config.callTimeoutSecs = 45
        XCTAssertEqual(ServerForm(config: config).config, config)

        var remote = ServerConfig.remote("https://example.com/mcp")
        remote.auth = "oauth"
        remote.transport = .sse
        XCTAssertEqual(ServerForm(config: remote).config, remote)
    }

    func testAnEmptyKeyFieldKeepsTheKeyTheServerHas() {
        var config = ServerConfig.remote("https://example.com/mcp")
        config.authToken = "keychain:example"
        var form = ServerForm(config: config)
        XCTAssertTrue(form.hasKey)
        XCTAssertEqual(form.config.authToken, "keychain:example")

        form.key = " new "
        XCTAssertEqual(form.config.authToken, "new")

        form.key = ""
        form.removeKey = true
        XCTAssertNil(form.config.authToken)
    }

    func testMovingAServerToThisMacDropsWhatOnlyANetworkServerHas() {
        var config = ServerConfig.remote("https://example.com/mcp")
        config.auth = "oauth"
        config.authToken = "t"
        var form = ServerForm(config: config)
        form.isRemote = false
        XCTAssertFalse(form.isComplete)
        form.command = "npx"
        form.arguments = "-y 'my server'"
        let saved = form.config
        XCTAssertEqual(saved.transport, .stdio)
        XCTAssertEqual(saved.args, ["-y", "my server"])
        XCTAssertNil(saved.url)
        XCTAssertNil(saved.auth)
        XCTAssertNil(saved.authToken)
    }

    /// The daemon refuses a sandbox on a network server, which reads no
    /// variables either.
    func testMovingAServerToTheNetworkDropsWhatOnlyALocalServerHas() throws {
        var config = ServerConfig.command("npx", args: ["-y", "linear-mcp"])
        config.env = ["API_KEY": "abc"]
        config.sandbox = try JSONDecoder().decode(StdioSandboxConfig.self, from: Data(#"{"enabled":true,"allowNetwork":false,"allowRead":[],"allowWrite":[]}"#.utf8))
        config.callTimeoutSecs = 45
        var form = ServerForm(config: config)
        form.isRemote = true
        form.address = "https://example.com/mcp"
        form.settings += "\nnonsense"
        XCTAssertTrue(form.isComplete, "a field that is not shown cannot block saving")
        var expected = ServerConfig.remote("https://example.com/mcp")
        expected.callTimeoutSecs = 45
        XCTAssertEqual(form.config, expected)
    }

    func testVariablesMustBeNameEqualsValueLines() {
        var form = ServerForm(config: .command("npx", args: []))
        XCTAssertNil(form.settingsProblem)
        XCTAssertTrue(form.isComplete)

        for good in ["A=1\n\n B = 2 ", "EMPTY=", "URL=https://example.com/?a=b"] {
            form.settings = good
            XCTAssertNil(form.settingsProblem, good)
            XCTAssertTrue(form.isComplete, good)
        }
        for bad in ["A=1\nnonsense", "=value", "  = value"] {
            form.settings = bad
            XCTAssertEqual(form.settingsProblem, "Each line needs NAME=value.", bad)
            XCTAssertFalse(form.isComplete, bad)
        }
    }

    func testAnAPIServerMayLeaveItsAddressToItsDocument() {
        let form = ServerForm(config: .api("https://example.com/openapi.json"))
        XCTAssertTrue(form.isAPI)
        XCTAssertTrue(form.isComplete)
        XCTAssertNil(form.config.url)
        XCTAssertEqual(form.config.transport, .openapi)
    }
}

final class KnownServerTests: XCTestCase {
    func testEveryKnownServerIsASecureAddressWithItsOwnName() {
        XCTAssertEqual(Set(KnownServer.all.map(\.id)).count, KnownServer.all.count)
        for server in KnownServer.all {
            XCTAssertEqual(URL(string: server.address)?.scheme, "https", server.id)
            XCTAssertEqual(server.id, server.id.lowercased())
        }
    }

    func testAServerPlugAlreadyHasIsNotOfferedAgain() {
        let offered = KnownServer.notYetAdded(names: ["Notion", "linear", "other"])
        XCTAssertFalse(offered.contains { $0.id == "notion" || $0.id == "linear" })
        XCTAssertEqual(offered.count, KnownServer.all.count - 2)
    }
}
