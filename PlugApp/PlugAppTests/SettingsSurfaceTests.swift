import XCTest
import PlugIPC
@testable import Plug

/// The checkup is the app's version of a question people used to have to ask in
/// a terminal, so these pin what it reads and what it says about the answer.
final class CheckupTests: XCTestCase {
    private func checkup(_ json: String) throws -> Checkup {
        try JSONDecoder().decode(Checkup.self, from: Data(json.utf8))
    }

    func testAnUnknownStatusCountsAsAProblemRatherThanAPass() throws {
        let result = try checkup(
            #"{"checks":[{"name":"port_available","title":"Network port","status":"Skipped","message":"Port busy","fix_suggestion":null}]}"#
        )
        XCTAssertEqual(result.checks[0].result, .fail)
        XCTAssertNil(result.checks[0].fix)
    }

    func testACleanCheckupSaysHowMuchWasChecked() {
        let clean = Checkup(checks: [
            Check(name: "a", result: .pass, message: ""),
            Check(name: "b", result: .pass, message: ""),
        ])
        XCTAssertTrue(clean.isClean)
        XCTAssertEqual(clean.headline, "All 2 checks passed")
    }

    func testProblemsAndWarningsAreCountedSeparately() {
        let mixed = Checkup(checks: [
            Check(name: "a", result: .pass, message: ""),
            Check(name: "b", result: .warn, message: ""),
            Check(name: "c", result: .fail, message: ""),
            Check(name: "d", result: .warn, message: ""),
        ])
        XCTAssertFalse(mixed.isClean)
        XCTAssertEqual(mixed.headline, "1 problem, 2 warnings")
    }

    func testTroubleIsListedFirstBecauseThatIsWhyItWasRun() {
        let mixed = Checkup(checks: [
            Check(name: "pass", result: .pass, message: ""),
            Check(name: "warn", result: .warn, message: ""),
            Check(name: "fail", result: .fail, message: ""),
        ])
        XCTAssertEqual(mixed.ordered.map(\.name), ["fail", "warn", "pass"])
    }

    func testAnEmptyCheckupSaysNothingWasChecked() {
        XCTAssertEqual(Checkup(checks: []).headline, "Nothing was checked")
    }

    /// Settings says how long Plug has run in the fewest words, and nothing
    /// while it is still settling.
    func testUptimeIsSaidShortly() {
        XCTAssertNil(Uptime.short(59))
        XCTAssertEqual(Uptime.short(24 * 60), "24m")
        XCTAssertEqual(Uptime.short(3 * 3_600), "3h")
        XCTAssertEqual(Uptime.short(3 * 3_600 + 5 * 60), "3h 5m")
        XCTAssertEqual(Uptime.short(2 * 86_400 + 4 * 3_600 + 59), "2d 4h")
    }

    /// The Settings list and the Plug page say how Plug is doing in the same
    /// words, with how long it has run once there is a minute to say.
    func testPlugsStatusLineCarriesItsUptime() {
        XCTAssertEqual(PlugStatusLine.text(runtime: .running, uptime: 30), "Running")
        XCTAssertEqual(PlugStatusLine.text(runtime: .running, uptime: 24 * 60), "Running for 24m")
        XCTAssertEqual(PlugStatusLine.text(runtime: .restarting, uptime: 24 * 60), "Restarting")
        XCTAssertEqual(PlugStatusLine.text(runtime: .off, uptime: 0), "Off")
    }

    /// A checkup started from a menu runs in Settings' own state, apart from
    /// any page, and its answer is still there afterwards.
    @MainActor func testACheckupRunsToTheEndAndIsKept() async {
        struct Answers: CheckupRunning {
            func run() async throws -> Checkup {
                Checkup(checks: [Check(name: "a", result: .pass, message: ""), Check(name: "b", result: .warn, message: "")])
            }
            func configPath() async -> URL? { nil }
        }
        let settings = SettingsState(checkups: Answers())
        await settings.runCheckup()
        XCTAssertFalse(settings.checking)
        XCTAssertNil(settings.checkupError)
        XCTAssertEqual(settings.checkup?.troubled.map(\.name), ["b"])
        XCTAssertEqual(settings.checkup?.passed.map(\.name), ["a"])
    }

    /// The Settings list marks Permissions for exactly what the page shows as
    /// turned off. macOS reports the login item as turned off only while it
    /// is not open at login, and that must still count.
    @MainActor func testTheListCountsWhatThePermissionsPageShowsTurnedOff() {
        let settings = SettingsState()
        settings.loginItems = LoginItems(opensAtLogin: false, background: .turnedOff, login: .turnedOff)
        settings.notifications = .turnedOff
        let off = settings.permissions(serviceEnabled: false, notify: false)
        XCTAssertNil(off.background, "Not needed while Plug is off")
        XCTAssertEqual(off.login, .turnedOff)
        XCTAssertEqual(off.notifications, .turnedOff)
        XCTAssertEqual(settings.permissionsTurnedOff(serviceEnabled: false, notify: false), 2)
        XCTAssertEqual(settings.permissionsTurnedOff(serviceEnabled: true, notify: false), 3)

        settings.loginItems = LoginItems(opensAtLogin: false, background: .allowed, login: .notAsked)
        settings.notifications = .notAsked
        XCTAssertEqual(settings.permissions(serviceEnabled: true, notify: false).login, nil)
        XCTAssertEqual(settings.permissionsTurnedOff(serviceEnabled: true, notify: false), 0)
    }
}

/// Icons are the reason a row can be recognized before it is read, so the
/// fallbacks matter as much as the real thing.
final class AppIconTests: XCTestCase {
    func testCommandLineToolsGetATerminal() {
        XCTAssertEqual(AppIcons.symbol(target: "gemini-cli", name: "Gemini CLI"), "terminal")
    }

    func testClaudeAndCodexVariantsUseSharedVisualFallbacks() {
        XCTAssertEqual(
            AppIcons.symbol(target: "claude-code", name: "Claude Code"),
            AppIcons.symbol(target: "claude-desktop", name: "Claude Desktop")
        )
        XCTAssertEqual(
            AppIcons.symbol(target: "codex-cli", name: "Codex CLI"),
            AppIcons.symbol(target: "codex-cli", name: "Codex")
        )
        XCTAssertEqual(AppIcons.symbol(target: "goose", name: "Goose"), "bird")
    }

    func testEditorsGetAnEditorGlyph() {
        XCTAssertEqual(
            AppIcons.symbol(target: "vscode", name: "VS Code"),
            "chevron.left.forwardslash.chevron.right"
        )
    }

    func testRemoteClientsAndTextAgentsArePictured() {
        XCTAssertEqual(AppIcons.symbol(target: "muse"), "globe")
        XCTAssertEqual(AppIcons.symbol(target: "amp"), "terminal")
        XCTAssertEqual(AppIcons.symbol(target: "openclaw"), "terminal")
        XCTAssertEqual(AppIcons.symbol(target: "muse-code"), "terminal")
        XCTAssertEqual(SiteIcon.brandHost(forName: "LM Studio"), "lmstudio.ai")
        XCTAssertEqual(SiteIcon.brandHost(forName: "Muse Code"), "meta.ai")
        XCTAssertEqual(AppIcons.symbol(target: "poke"), "message")
        XCTAssertEqual(AppIcons.symbol(target: "le-chat"), "globe")
    }

    func testAnUnknownAppStillGetsSomethingAppShaped() {
        XCTAssertEqual(AppIcons.symbol(target: "brand-new-thing", name: "Brand New Thing"), "app")
    }

    func testAServerFindsItsAppWhateverThePunctuation() {
        XCTAssertEqual(AppIcons.lookupKey("agent-admin"), AppIcons.lookupKey("AgentAdmin"))
        XCTAssertEqual(AppIcons.lookupKey("Google Drive"), "googledrive")
        XCTAssertEqual(AppIcons.lookupKey("1password"), "1password")
    }

    func testGoogleServersShareOneIconUnlessTheirAppIsHere() {
        XCTAssertEqual(AppIcons.appName(forServer: "workspace"), "googledrive")
        XCTAssertEqual(AppIcons.appName(forServer: "Gmail"), "googledrive")
        XCTAssertEqual(AppIcons.appName(forServer: "GoogleCalendar"), "googledrive")
        XCTAssertEqual(AppIcons.appName(forServer: "GoogleDocs") { $0 == "googledocs" }, "googledocs")
        XCTAssertEqual(AppIcons.appName(forServer: "imessage"), "messages")
        XCTAssertEqual(AppIcons.appName(forServer: "slack"), "slack")
    }

    func testATileKeepsItsLetterAndItsColor() {
        XCTAssertEqual(MonogramTile.letter(for: "workspace"), "W")
        XCTAssertEqual(MonogramTile.letter(for: "-exa"), "E")
        XCTAssertEqual(MonogramTile.letter(for: ""), "?")
        XCTAssertEqual(MonogramTile.tintIndex(for: "Workspace"), MonogramTile.tintIndex(for: "workspace"))
    }

    func testAGrokBuildIsACommandLineTool() {
        XCTAssertEqual(AppIcons.symbol(target: "grok-build", name: "Grok Build"), "terminal")
    }
}

/// A server says where it runs in words.
final class ServerPlaceTests: XCTestCase {
    private func server(transport: ServerTransport) -> ServerFacts {
        ServerFacts(name: "s", enabled: true, transport: transport, health: .working)
    }

    func testLocalAndRemoteReadDifferently() {
        XCTAssertEqual(server(transport: .stdio).transportLabel, "On this Mac")
        XCTAssertEqual(server(transport: .http).transportLabel, "Over the network")
        XCTAssertEqual(server(transport: .sse).transportLabel, "Over the network")
        XCTAssertEqual(server(transport: .openapi).transportLabel, "Web API")
    }
}

/// Where an icon comes from when no app on this Mac supplies it.
final class FoundIconTests: XCTestCase {
    private func picture(side: Int = 64, fill: CGColor? = CGColor(red: 0, green: 0.4, blue: 0.9, alpha: 1)) throws -> Data {
        let rep = try XCTUnwrap(NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: side, pixelsHigh: side, bitsPerSample: 8,
            samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
        ))
        if let fill {
            let context = try XCTUnwrap(NSGraphicsContext(bitmapImageRep: rep)?.cgContext)
            context.setFillColor(fill)
            context.fill(CGRect(x: 0, y: 0, width: side, height: side))
        }
        return try XCTUnwrap(rep.representation(using: .png, properties: [:]))
    }

    func testAServerStartedFromInsideAnAppIsThatApp() {
        XCTAssertEqual(
            AppIcons.appBundle(containing: "/Applications/Foo Bar.app/Contents/MacOS/foo-mcp"),
            "/Applications/Foo Bar.app"
        )
        XCTAssertNil(AppIcons.appBundle(containing: "/usr/local/bin/foo-mcp"))
        XCTAssertNil(AppIcons.appBundle(containing: "npx"))
    }

    func testOnlyAServersOwnHTTPSSitesAreAsked() {
        XCTAssertEqual(
            SiteIcon.hosts(server: "https://mcp.example.com/mcp?key=1", website: nil),
            ["mcp.example.com", "example.com"]
        )
        XCTAssertEqual(
            SiteIcon.hosts(server: "https://mcp.example.com/mcp", website: "https://developers.example.com/docs"),
            ["mcp.example.com", "example.com", "developers.example.com"]
        )
        XCTAssertEqual(SiteIcon.hosts(server: "http://localhost:8000/mcp", website: nil), [])
        XCTAssertEqual(SiteIcon.hosts(server: "http://127.0.0.1:8080", website: "http://example.com"), [])
        XCTAssertEqual(SiteIcon.hosts(server: "https://10.0.0.12/mcp", website: nil), ["10.0.0.12"])
        XCTAssertEqual(SiteIcon.hosts(server: "https://example.com/mcp", website: nil), ["example.com"])
        XCTAssertEqual(SiteIcon.hosts(server: nil, website: nil), [])
    }

    func testAMakersSiteIsFoundFromAName() {
        XCTAssertEqual(SiteIcon.brandHost(forName: "oura"), "ouraring.com")
        XCTAssertEqual(SiteIcon.brandHost(forName: "Oura-MCP"), "ouraring.com")
        XCTAssertEqual(SiteIcon.brandHost(forName: "python3"), "python.org")
        XCTAssertEqual(SiteIcon.brandHost(forName: "Qwen Code"), "qwen.ai")
        XCTAssertNil(SiteIcon.brandHost(forName: "boxer"), "a word is matched whole")
        XCTAssertNil(SiteIcon.brandHost(forName: "cli"))
    }

    func testAPackageIsReadFromTheCommandThatRunsIt() {
        XCTAssertEqual(
            SiteIcon.package(command: "npx", args: ["-y", "@scope/thing-mcp@1.2.3", "--flag"]),
            SiteIcon.Package(registry: .npm, name: "@scope/thing-mcp")
        )
        XCTAssertEqual(
            SiteIcon.package(command: "/opt/homebrew/bin/npx", args: ["thing-mcp@latest"]),
            SiteIcon.Package(registry: .npm, name: "thing-mcp")
        )
        XCTAssertEqual(
            SiteIcon.package(command: "uvx", args: ["thing-mcp==2.0"]),
            SiteIcon.Package(registry: .pypi, name: "thing-mcp")
        )
        XCTAssertNil(SiteIcon.package(command: "node", args: ["/Users/me/thing/index.js"]))
        XCTAssertNil(SiteIcon.package(command: "npx", args: ["-y"]))
        XCTAssertNil(SiteIcon.package(command: "npx", args: ["../thing?x=1"]), "only a plain name is asked about")
        XCTAssertNil(SiteIcon.package(command: nil, args: []))
    }

    func testAPackagesLinksGiveItsSiteAndItsOwner() {
        let places = SiteIcon.places(forPackageLinks: [
            "https://thing.example.com/docs",
            "git+https://github.com/someone/thing-mcp.git",
            "https://www.npmjs.com/package/thing",
            "http://insecure.example.com",
        ])
        XCTAssertEqual(places.hosts, ["thing.example.com"])
        XCTAssertEqual(places.picture?.absoluteString, "https://github.com/someone.png")
        XCTAssertNil(SiteIcon.places(forPackageLinks: []).picture)
    }

    func testAPagesIconsComeBestFirst() throws {
        let html = """
        <html><head>
        <link rel="stylesheet" href="/site.css">
        <link rel="icon" sizes="32x32" href="/small.png">
        <LINK REL='icon' SIZES='192x192' HREF='https://cdn.example.com/big.png'>
        <link rel=apple-touch-icon href=touch.png>
        <link rel="mask-icon" href="/mask.svg">
        <link rel="icon" href="http://example.com/plain.png">
        </head></html>
        """
        let base = try XCTUnwrap(URL(string: "https://example.com/docs/"))
        XCTAssertEqual(SiteIcon.candidates(inHTML: html, base: base).map(\.absoluteString), [
            "https://example.com/docs/touch.png",
            "https://cdn.example.com/big.png",
            "https://example.com/small.png",
            "https://example.com/apple-touch-icon.png",
            "https://example.com/favicon.ico",
        ])
        XCTAssertEqual(SiteIcon.candidates(inHTML: "", base: base).map(\.path), [
            "/apple-touch-icon.png", "/favicon.ico",
        ])
    }

    func testTheLargestIconAServerOffersIsUsed() throws {
        let icons = [
            ServerIcon(src: "data:image/png;base64,AAAA", sizes: ["16x16"]),
            ServerIcon(src: "data:image/png;base64,QUJD", sizes: ["64x64"]),
            ServerIcon(src: "https://example.com/icon.png", sizes: ["32x32"]),
        ]
        let best = try XCTUnwrap(SiteIcon.best(of: icons))
        XCTAssertEqual(best.src, "data:image/png;base64,QUJD")
        XCTAssertEqual(SiteIcon.data(fromDataURI: best.src), Data("ABC".utf8))
        XCTAssertNil(SiteIcon.data(fromDataURI: "https://example.com/icon.png"))
        XCTAssertNil(SiteIcon.data(fromDataURI: "data:image/png,raw"))
        XCTAssertNil(SiteIcon.best(of: []))
    }

    /// An icon that arrives with a wide empty margin used to be taken for a
    /// bare mark and set, small, on a white tile.
    func testAnIconWithItsOwnMarginFillsTheSameSpaceAsAnyOther() throws {
        let side = 128
        let rep = try XCTUnwrap(NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: side, pixelsHigh: side, bitsPerSample: 8,
            samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
            colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
        ))
        let context = try XCTUnwrap(NSGraphicsContext(bitmapImageRep: rep)?.cgContext)
        // A green rounded square in the middle half of an empty picture.
        let square = CGRect(x: 32, y: 32, width: 64, height: 64)
        context.addPath(CGPath(roundedRect: square, cornerWidth: 14, cornerHeight: 14, transform: nil))
        context.setFillColor(CGColor(red: 0, green: 0.8, blue: 0, alpha: 1))
        context.fillPath()
        let data = try XCTUnwrap(rep.representation(using: .png, properties: [:]))

        let tiled = try XCTUnwrap(NSBitmapImageRep(data: try XCTUnwrap(IconTile.png(from: data))))
        let middle = try XCTUnwrap(tiled.colorAt(x: tiled.pixelsWide / 2, y: tiled.pixelsHigh / 2))
        XCTAssertGreaterThan(middle.greenComponent, middle.redComponent + 0.5)
        // A fifth of the way in is inside the icon, not on a tile around it.
        let near = try XCTUnwrap(tiled.colorAt(x: tiled.pixelsWide / 5, y: tiled.pixelsHigh / 2))
        XCTAssertGreaterThan(near.greenComponent, near.redComponent + 0.5)
        XCTAssertGreaterThan(near.alphaComponent, 0.9)
    }

    func testOnlyAPictureBecomesAnIcon() throws {
        XCTAssertNotNil(IconTile.png(from: try picture()))
        XCTAssertNil(IconTile.png(from: Data("<html>not found</html>".utf8)))
        XCTAssertNil(IconTile.png(from: try picture(side: 8)), "too small to show")
        XCTAssertNil(IconTile.png(from: try picture(fill: nil)), "nothing in it")
    }

    @MainActor
    func testAChosenIconIsKeptAndCanBeTakenBack() throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: "plug-icons-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: directory) }
        let key = IconStore.key(server: "No Such Server")
        XCTAssertEqual(key, "server-nosuchserver")

        let store = IconStore(chosenDirectory: directory, cacheDirectory: directory.appending(path: "cache"))
        XCTAssertNil(store.image(forServer: "No Such Server"))
        XCTAssertFalse(store.setChosenIcon(Data("nope".utf8), for: key))
        XCTAssertTrue(store.setChosenIcon(try picture(), for: key))
        XCTAssertNotNil(store.image(forServer: "no-such-server"), "the name matches whatever its punctuation")

        let reopened = IconStore(chosenDirectory: directory, cacheDirectory: directory.appending(path: "cache"))
        XCTAssertNotNil(reopened.image(forServer: "No Such Server"))
        reopened.removeChosenIcon(for: key)
        XCTAssertNil(reopened.image(forServer: "No Such Server"))
        XCTAssertNil(IconStore(chosenDirectory: directory, cacheDirectory: directory).image(forServer: "No Such Server"))
    }

    /// The servers change while icons are being looked for at launch, which
    /// cancels the search. That used to be remembered as "no icon" for a day.
    @MainActor
    func testACancelledIconSearchIsNotRememberedAsNoIcon() async throws {
        let directory = FileManager.default.temporaryDirectory.appending(path: "plug-icons-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: directory) }
        let found = directory.appending(path: "found")
        let store = IconStore(chosenDirectory: directory, cacheDirectory: found)
        let search = Task { @MainActor in
            await store.load([IconSource(name: "nowhere", address: "https://icons.invalid/mcp")])
        }
        search.cancel()
        await search.value
        let kept = (try? FileManager.default.contentsOfDirectory(atPath: found.path)) ?? []
        XCTAssertEqual(kept, [], "nothing is remembered about a search that was cut short")
    }

    func testTheStatusAnswerCarriesWhatAServerSaysAboutItself() throws {
        let json = """
        {"type":"Status","servers":[
          {"server_id":"a","health":"Healthy","tool_count":3,"auth_status":"none",
           "upstream":{"name":"a","version":"1","website_url":"https://example.com",
                       "icons":[{"src":"data:image/png;base64,QUJD","sizes":["64x64"]}]}},
          {"server_id":"b","health":"Failed","tool_count":0}
        ],"clients":0,"uptime_secs":5}
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        guard case let .status(servers) = try decoder.decode(IPCResponse.self, from: Data(json.utf8)) else {
            return XCTFail("expected a status answer")
        }
        XCTAssertEqual(servers.map(\.serverId), ["a", "b"])
        XCTAssertEqual(servers[0].upstream?.websiteUrl, "https://example.com")
        XCTAssertEqual(servers[0].upstream?.icons?.first?.sizes, ["64x64"])
        XCTAssertNil(servers[1].upstream)
    }
}

/// The daemon reopens the app unless one file says its owner wants it closed,
/// so these pin when that file exists.
final class MenuBarPresenceTests: XCTestCase {
    private var directory: URL!
    private let preferences = TestPreferences()

    override func setUp() {
        directory = FileManager.default.temporaryDirectory.appending(path: UUID().uuidString)
    }

    override func tearDown() {
        try? FileManager.default.removeItem(at: directory)
    }

    private var presence: MenuBarPresence {
        MenuBarPresence(marker: directory.appending(path: "menu-bar-hidden"), preferences: preferences)
    }

    private var hidden: Bool { FileManager.default.fileExists(atPath: presence.marker.path) }

    func testAnAppItsOwnerQuitStaysClosedUntilItIsOpenedAgain() {
        presence.ownerDidQuit()
        XCTAssertTrue(hidden)
        presence.appDidOpen()
        XCTAssertFalse(hidden)
    }

    func testTurningTheSettingOffLeavesTheAppClosedAcrossLaunches() {
        XCTAssertTrue(presence.keeps)
        presence.keeps = false
        XCTAssertTrue(hidden)
        presence.appDidOpen()
        XCTAssertTrue(hidden)
        presence.keeps = true
        XCTAssertFalse(hidden)
    }
}
