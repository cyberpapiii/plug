import Darwin
import Foundation
import UserNotifications
import XCTest
@testable import Plug
import PlugIPC

private let currentTestAppVersion = BundledPlug.clientVersion

/// Polls a condition for up to two seconds.
@MainActor
private func eventually(_ condition: () async -> Bool) async -> Bool {
    for _ in 0..<200 {
        if await condition() { return true }
        try? await Task.sleep(for: .milliseconds(10))
    }
    return await condition()
}

final class AppModelTests: XCTestCase {
    @MainActor
    private func assertPolling(_ events: LockedEvents, file: StaticString = #filePath, line: UInt = #line) async {
        let initial = events.snapshotCount
        let polling = await eventually { events.snapshotCount >= initial + 2 }
        XCTAssertTrue(polling, "expected repeated snapshots", file: file, line: line)
    }

    @MainActor
    func testTurningOffPersistsBeforeStopAndPreventsLaunchRecovery() async throws {
        let home = makeTestHome()
        let marker = ServiceDisabledMarker(home: home).url
        let events = LockedEvents()
        let coordinator = RecordingInstallationCoordinator(state: .healthy(makeInstallationSnapshot()), events: events)
        coordinator.stopOperation = { XCTAssertTrue(FileManager.default.fileExists(atPath: marker.path)) }
        let model = AppModel(home: home, coordinator: coordinator)
        await model.setServiceEnabled(false)
        XCTAssertFalse(model.serviceEnabled)
        XCTAssertEqual(model.verdict.title, "Plug is off")
        let relaunched = AppModel(home: home, coordinator: coordinator)
        await relaunched.start()
        XCTAssertFalse(relaunched.serviceEnabled)
        XCTAssertFalse(events.values.contains("coordinator.reconcile"))
        await model.setServiceEnabled(true)
        XCTAssertTrue(model.serviceEnabled)
        XCTAssertFalse(FileManager.default.fileExists(atPath: marker.path))
        XCTAssertTrue(events.values.contains("coordinator.adopt"))
    }

    @MainActor
    func testFailedStopRestoresOnPreferenceAndShowsError() async throws {
        let home = makeTestHome()
        let marker = ServiceDisabledMarker(home: home).url
        let coordinator = RecordingInstallationCoordinator(state: .healthy(makeInstallationSnapshot()), events: LockedEvents())
        coordinator.stopOperation = { throw CocoaError(.fileWriteNoPermission) }
        let model = AppModel(home: home, coordinator: coordinator)
        await model.setServiceEnabled(false)
        XCTAssertTrue(model.serviceEnabled)
        XCTAssertFalse(FileManager.default.fileExists(atPath: marker.path))
        XCTAssertNotNil(model.actions.actionError)
    }
    /// The marker can be gone by the time Plug is turned on: a second copy of
    /// the app, or a person, removed it. That is no reason to stay off.
    @MainActor
    func testTurningOnDoesNotNeedTheOffMarker() async throws {
        let home = makeTestHome()
        let marker = ServiceDisabledMarker(home: home).url
        let coordinator = RecordingInstallationCoordinator(state: .healthy(makeInstallationSnapshot()), events: LockedEvents())
        let model = AppModel(home: home, coordinator: coordinator)
        await model.setServiceEnabled(false)
        try FileManager.default.removeItem(at: marker)
        await model.setServiceEnabled(true)
        XCTAssertTrue(model.serviceEnabled)
        XCTAssertNil(model.actions.actionError)
    }

    /// The surface that starts the model can go away before launch is over.
    /// Its task is cancelled then, and Plug must still watch the daemon.
    @MainActor
    func testAStartCutShortStillWatchesTheDaemon() async throws {
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: LockedEvents()
        )
        let server = try OperatorFixtureServer(events: coordinator.events)
        defer { server.stop() }
        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator,
            backgroundPollInterval: .milliseconds(20)
        )
        let surface = Task { await model.start() }
        surface.cancel()
        await surface.value
        await assertPolling(coordinator.events)
    }

    /// A model that has not asked yet reports `.connecting`, not
    /// `.disconnected`. The difference is what the menu bar says while Plug
    /// starts: "Starting…" rather than "Plug is not running".
    @MainActor func testEmptyModelHasNotAskedYet() {
        let model = AppModel(home: makeTestHome())
        XCTAssertEqual(model.connectionState, .connecting)
        XCTAssertTrue(model.visibleServers.isEmpty)
    }

    /// The app these tests run inside must know it is a test host, or it
    /// would start acting on the owner's real install as it opens.
    func testTheHostAppKnowsItIsHostingTests() {
        XCTAssertTrue(TestHost.isActive)
    }

    /// Settings is a section of the window: asking for it from the menu bar
    /// or Command-comma brings the window forward on that section.
    @MainActor func testSettingsOpensAsASectionOfTheWindow() {
        let router = Router()
        router.place.section = .clients
        var windows = 0
        let runner = PlugIntentRunner(
            model: AppModel(home: makeTestHome()), router: router, showWindow: { windows += 1 }
        )
        runner.run(.openWindow(.settings))
        XCTAssertEqual(windows, 1)
        XCTAssertEqual(router.place.section, .settings)
    }

    /// A sheet asked for from the panel opens over its own section, with the
    /// server it is about selected, and brings the window forward.
    @MainActor func testASheetOpensOverWhatItIsAbout() {
        let router = Router()
        router.place.section = .activity
        var windows = 0
        let runner = PlugIntentRunner(
            model: AppModel(home: makeTestHome()), router: router, showWindow: { windows += 1 }
        )
        runner.run(.present(.guide))
        XCTAssertEqual(router.place.section, .activity)
        runner.run(.present(.addWatch))
        XCTAssertEqual(router.place.section, .events)
        runner.run(.present(.addAccount("notion")))
        XCTAssertEqual(router.place.section, .servers)
        XCTAssertEqual(router.place.server, "notion")
        XCTAssertEqual(router.sheet, .addAccount("notion"))
        XCTAssertEqual(windows, 3)
    }

    /// Back and Forward walk the places the person went, and a section
    /// filling in its own first selection is not a step of its own.
    @MainActor func testBackAndForwardWalkWhereThePersonWent() {
        let router = Router()
        func move(_ change: () -> Void) {
            let old = router.place
            change()
            router.didMove(from: old, to: router.place)
        }
        move { router.place.server = "notion" }
        move { router.place.section = .clients }
        move { router.place.client = .app("claude") }
        XCTAssertTrue(router.canGoBack)

        let back = router.place
        router.goBack()
        router.didMove(from: back, to: router.place)
        XCTAssertEqual(router.place.section, .servers)
        XCTAssertEqual(router.place.server, "notion")
        XCTAssertTrue(router.canGoForward)

        let forward = router.place
        router.goForward()
        router.didMove(from: forward, to: router.place)
        XCTAssertEqual(router.place.section, .clients)
        XCTAssertEqual(router.place.client, .app("claude"))

        move { router.place.section = .events }
        XCTAssertFalse(router.canGoForward, "A new move drops what was ahead")
    }

    /// A checkup asked for from a menu opens the Checkup page and starts one
    /// apart from the page, so moving away does not cancel it.
    @MainActor func testACheckupOpensItsPageAndAsksForARun() {
        let router = Router()
        var windows = 0, checkups = 0
        let runner = PlugIntentRunner(
            model: AppModel(home: makeTestHome()), router: router,
            showWindow: { windows += 1 }, startCheckup: { checkups += 1 }
        )
        runner.run(.checkup)
        XCTAssertEqual(windows, 1)
        XCTAssertEqual(checkups, 1)
        XCTAssertEqual(router.place.section, .settings)
        XCTAssertEqual(router.place.settingsPage, .checkup)
    }

    @MainActor
    func testInstallationStateAlwaysGatesOverallHealth() async {
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: LockedEvents()
        )
        let server = try! OperatorFixtureServer(events: coordinator.events)
        defer { server.stop() }

        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()
        XCTAssertEqual(model.situation.setup, .ready)
        XCTAssertEqual(model.connectionState, .ready)

        let nonHealthyStates: [InstallationState] = [
            .adoptionRequired(makeInstallationSnapshot()),
            .reconcilingUpdate(.verifying),
            .repairableDrift(InstallationDrift(summary: "drift", detail: "detail")),
            .blocked(InstallationFailure(summary: "blocked", detail: "detail", logURL: nil)),
        ]
        for state in nonHealthyStates {
            coordinator.state = state
            await model.reconcile(trigger: .retry)
            XCTAssertNotEqual(model.situation.setup, .ready, "\(state) must not report healthy")
        }
    }

    @MainActor func testLegacyConnectorDiscoveryOnlyTargetsPlugConnectProcesses() {
        let output = """
          101 /Users/me/.local/bin/plug connect
          102 /Users/me/.cargo/bin/plug --config /tmp/config.toml connect
          103 /Users/me/.local/bin/plug serve --daemon
          104 /usr/bin/python watchdog.py -- /Users/me/.local/bin/plug connect
          105 /bin/zsh -c rg 'plug connect'
        """
        XCTAssertEqual(DaemonServiceManager.connectorPIDs(psOutput: output), [101, 102])
    }

    @MainActor
    func testStartupRunsInstallationReconciliationBeforePolling() async {
        let events = LockedEvents()
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: events
        )
        let server = try! OperatorFixtureServer(events: events)
        defer { server.stop() }

        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()

        XCTAssertEqual(events.values.prefix(2), ["coordinator.reconcile", "ipc.handshake"])
    }

    /// The app opens in `.reconcilingUpdate(.inspecting)` on every launch,
    /// before it has looked at anything. That phase only reads, so a working
    /// install must not be told it is being set up; the phases that do change
    /// the install still say so.
    @MainActor
    func testLaunchInspectionSaysStartingNotInstalling() {
        let inspecting = AppModel(
            home: makeTestHome(),
            coordinator: RecordingInstallationCoordinator(
                state: .reconcilingUpdate(.inspecting),
                events: LockedEvents()
            )
        )
        XCTAssertEqual(inspecting.verdict.title, "Starting…")

        let installing = AppModel(
            home: makeTestHome(),
            coordinator: RecordingInstallationCoordinator(
                state: .reconcilingUpdate(.replacingDaemon),
                events: LockedEvents()
            )
        )
        XCTAssertEqual(installing.verdict.title, "Setting up…")
    }

    @MainActor
    func testHealthyStartupStaysQuiet() async {
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: LockedEvents()
        )
        let server = try! OperatorFixtureServer(events: coordinator.events)
        defer { server.stop() }

        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()

        XCTAssertEqual(model.situation.setup, .ready)
    }

    /// The handshake describes the daemon behind an open descriptor, so a poll
    /// that already has one is asking a question it holds the answer to. At two
    /// seconds a poll, that was a wasted round trip every two seconds.
    @MainActor
    func testPollingDoesNotRenegotiateAnOpenConnection() async {
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: LockedEvents()
        )
        let server = try! OperatorFixtureServer(events: coordinator.events)
        defer { server.stop() }

        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()
        await model.refresh()
        await model.refresh()

        let handshakes = coordinator.events.values.filter { $0 == "ipc.handshake" }
        XCTAssertEqual(handshakes.count, 1)
        let snapshots = coordinator.events.values.filter { $0 == "ipc.snapshot" }
        XCTAssertGreaterThan(snapshots.count, 1, "the polls themselves must still have happened")
    }

    /// Opening a panel switches polling to the brisk pace at once. The loop
    /// used to finish its background sleep first, so a panel opened just after
    /// a poll showed state that stayed stale for the whole background interval.
    @MainActor
    func testOpeningASurfaceDropsTheBackgroundSleep() async throws {
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: LockedEvents()
        )
        let server = try OperatorFixtureServer(events: coordinator.events)
        defer { server.stop() }

        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator,
            foregroundPollInterval: .milliseconds(20),
            backgroundPollInterval: .seconds(3600)
        )
        await model.start()
        model.setWatching(true)
        defer { model.setWatching(false) }
        await assertPolling(coordinator.events)
    }

    /// A refresh asked for while another is running usually follows a change
    /// the running one may have missed. It used to be dropped, so the view kept
    /// showing the state from before the change until the next poll.
    @MainActor
    func testRefreshRequestedDuringARefreshRunsAgainAfterIt() async throws {
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: LockedEvents()
        )
        let server = try OperatorFixtureServer(events: coordinator.events)
        defer { server.stop() }

        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()
        let before = coordinator.events.snapshotCount

        let gate = DispatchSemaphore(value: 0)
        server.snapshotGate = gate
        let first = Task { await model.refresh() }
        let reading = await eventually {
            coordinator.events.snapshotCount > before
        }
        XCTAssertTrue(reading)
        server.snapshotGate = nil
        let requests = LockedEvents()
        @MainActor func refreshAgain() async {
            requests.append("refresh")
            await model.refresh()
        }
        let second = Task { await refreshAgain() }
        let third = Task { await refreshAgain() }
        let requested = await eventually { requests.values.count == 2 }
        gate.signal()
        XCTAssertTrue(requested)
        await second.value
        let afterSecond = coordinator.events.snapshotCount
        await first.value
        await third.value

        XCTAssertEqual(afterSecond, before + 2, "a request made mid-read waits for a read that starts after it")
        let after = coordinator.events.snapshotCount
        XCTAssertEqual(after, before + 2, "requests made during one read share one extra read")
    }

    /// The tool list is by far the largest thing the daemon can be asked for.
    /// It used to be refetched on a timer; the snapshot now reports when it
    /// would answer differently, so a poll that sees the same revision must not
    /// ask for it again.
    @MainActor
    func testUnchangedCatalogRevisionSkipsTheToolList() async {
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: LockedEvents()
        )
        let server = try! OperatorFixtureServer(events: coordinator.events)
        defer { server.stop() }

        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()
        await model.refresh()
        await model.refresh()
        XCTAssertEqual(coordinator.events.values.filter { $0 == "ipc.listTools" }.count, 1)

        server.catalogRevision = 2
        await model.refresh()
        XCTAssertEqual(coordinator.events.values.filter { $0 == "ipc.listTools" }.count, 2)
    }

    /// An operation that leaves the catalog revision alone must not pull the
    /// whole tool list again. Operations that do change it move the revision.
    @MainActor
    func testOperationRefetchesToolsOnlyWhenTheRevisionMoves() async throws {
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: LockedEvents()
        )
        let server = try OperatorFixtureServer(events: coordinator.events)
        defer { server.stop() }

        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()
        XCTAssertEqual(coordinator.events.values.filter { $0 == "ipc.listTools" }.count, 1)

        await model.actions.perform("restart demo", .restartServer(serverID: "demo"))
        XCTAssertEqual(coordinator.events.values.filter { $0 == "ipc.listTools" }.count, 1)

        server.catalogRevision = 2
        await model.actions.setToolEnabled("demo__echo", false)
        XCTAssertEqual(coordinator.events.values.filter { $0 == "ipc.listTools" }.count, 2)

        await model.refresh(forceCatalog: true)
        XCTAssertEqual(
            coordinator.events.values.filter { $0 == "ipc.listTools" }.count, 3,
            "an explicit Refresh still pulls the list"
        )
    }

    /// The sheet shows the new account under the name the daemon gave it,
    /// which the fixture's reply makes different from the app's own guess.
    @MainActor
    func testAnAddedAccountIsKnownByTheDaemonsName() async throws {
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: LockedEvents()
        )
        let server = try OperatorFixtureServer(events: coordinator.events)
        defer { server.stop() }

        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()
        let added = try await model.actions.addAccount(server: "demo", label: "work")
        XCTAssertEqual(added, "workspace")
    }

    @MainActor
    func testUsePlugIsExplicitCoordinatorAction() async {
        let coordinator = RecordingInstallationCoordinator(
            state: .adoptionRequired(makeInstallationSnapshot()),
            events: LockedEvents()
        )
        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: URL(fileURLWithPath: "/tmp/plug-no-socket"), clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )

        await model.adopt()

        XCTAssertEqual(coordinator.events.values, ["coordinator.adopt", "coordinator.reconcile"])
    }

    /// Work in progress has to describe itself while it is in progress. The app
    /// used to keep its own copy of the installation state and refresh it only
    /// when reconciliation ended, so a repair spent its whole run describing the
    /// situation from before it started.
    @MainActor
    func testAReconciliationInProgressDescribesItselfAndPreservesSnapshot() async {
        let events = LockedEvents()
        let gate = AsyncGate()
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: events
        )
        let server = try! OperatorFixtureServer(events: events)
        defer { server.stop() }

        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()
        XCTAssertTrue(model.hasLoadedSnapshot, "the snapshot compared below was read")
        let originalSnapshot = model.snapshot

        coordinator.operation = {
            coordinator.state = .reconcilingUpdate(.replacingDaemon)
            await gate.wait()
        }
        let retry = Task { await model.retry() }
        let entered = await eventually { await gate.entered }
        XCTAssertTrue(entered, "operation never reached the gate")
        XCTAssertEqual(model.verdict.title, "Setting up…")
        XCTAssertEqual(model.snapshot, originalSnapshot)
        coordinator.state = .healthy(makeInstallationSnapshot())
        await gate.release()
        await retry.value
        XCTAssertNotEqual(model.verdict.title, "Setting up…")
    }

    @MainActor
    func testBlockedStateOffersRetryAndViewLogThroughCoordinator() async {
        let logURL = URL(fileURLWithPath: "/tmp/plug-reconciliation.log")
        let coordinator = RecordingInstallationCoordinator(
            state: .blocked(InstallationFailure(
                summary: "Plug needs attention",
                detail: "daemon skew",
                logURL: logURL
            )),
            events: LockedEvents()
        )
        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: URL(fileURLWithPath: "/tmp/plug-no-socket"), clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )

        XCTAssertEqual(model.situation.setup, .blocked(detail: "daemon skew", hasLog: true))
        await model.retry()
        model.openLog()

        XCTAssertEqual(coordinator.events.values, ["coordinator.retry", "coordinator.reconcile", "coordinator.openLog"])
    }

    func testIPCClientAcceptsCallerSuppliedClientVersion() async throws {
        let events = LockedEvents()
        let server = try OperatorFixtureServer(events: events)
        defer { server.stop() }
        let client = PlugIPCClient(socketURL: server.socketURL, clientVersion: "9.9.9")

        _ = try await client.connect()

        XCTAssertEqual(server.clientVersion, "9.9.9")
    }

    @MainActor
    func testDaemonVersionSkewRetriesThroughCoordinator() async {
        let events = LockedEvents()
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: events
        )
        let server = try! OperatorFixtureServer(events: events, daemonVersion: "0.6.3")
        defer { server.stop() }

        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()

        XCTAssertTrue(events.values.contains("coordinator.retry"))
        XCTAssertEqual(model.connectionState, .incompatible)
        XCTAssertEqual(model.verdict.title, "Restart Plug to finish updating")
    }

    @MainActor
    func testRetryDisconnectsStaleIPCBeforeDaemonSocketReplacement() async throws {
        let events = LockedEvents()
        let socketURL = URL(
            fileURLWithPath: "/tmp/plug-app-model-replacement-\(UUID().uuidString).sock"
        )
        let oldServer = try OperatorFixtureServer(
            events: events,
            daemonVersion: "0.6.3",
            socketURL: socketURL
        )
        var replacement: OperatorFixtureServer?
        defer {
            if let replacement {
                replacement.stop()
            } else {
                oldServer.stop()
            }
        }

        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: events
        )
        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()
        XCTAssertEqual(model.connectionState, .incompatible)

        coordinator.operation = {
            events.append("coordinator.replaceSocket")
            oldServer.stop()
            replacement = try? OperatorFixtureServer(
                events: events,
                socketURL: socketURL
            )
        }

        await model.retryConnection()

        XCTAssertEqual(model.connectionState, .ready)
        let values = events.values
        guard let replacementIndex = values.firstIndex(of: "coordinator.replaceSocket") else {
            return XCTFail("Expected coordinator to replace daemon socket")
        }
        guard let reconnectIndex = values.indices.first(where: {
            $0 > replacementIndex && values[$0] == "ipc.handshake"
        }) else {
            return XCTFail("Expected IPC handshake after daemon socket replacement")
        }
        XCTAssertGreaterThan(reconnectIndex, replacementIndex)
    }

    /// A daemon swap closes the socket the app was using. The first read after
    /// it used to fail on the dead descriptor and say "Plug is not running"
    /// until the next poll, up to 30 seconds later, while the new daemon was
    /// already listening.
    @MainActor
    func testASwappedDaemonIsPickedUpOnTheSameRead() async throws {
        let events = LockedEvents()
        let socketURL = URL(fileURLWithPath: "/tmp/plug-app-model-swap-\(UUID().uuidString).sock")
        let oldServer = try OperatorFixtureServer(events: events, socketURL: socketURL)
        defer { oldServer.stop() }
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: events
        )
        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()
        XCTAssertEqual(model.connectionState, .ready)

        oldServer.stop()
        let newServer = try OperatorFixtureServer(events: events, socketURL: socketURL)
        defer { newServer.stop() }
        await model.refresh()

        XCTAssertEqual(model.connectionState, .ready)
        XCTAssertEqual(model.situation.runtime, .running)
    }

    /// With nothing listening yet, a dropped connection reads as reconnecting
    /// for the grace period rather than as Plug being down.
    @MainActor
    func testALostConnectionReconnectsBeforeItIsCalledStopped() async throws {
        for (grace, expected) in [
            (Duration.seconds(60), AppModel.ConnectionState.reconnecting),
            (Duration.zero, AppModel.ConnectionState.disconnected),
        ] {
            let events = LockedEvents()
            let server = try OperatorFixtureServer(events: events)
            defer { server.stop() }
            let model = AppModel(
                home: makeTestHome(),
                ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
                coordinator: RecordingInstallationCoordinator(
                    state: .healthy(makeInstallationSnapshot()),
                    events: events
                ),
                reconnectGrace: grace
            )
            await model.start()
            XCTAssertEqual(model.connectionState, .ready)

            server.stop()
            await model.refresh()

            XCTAssertEqual(model.connectionState, expected)
            if expected == .reconnecting {
                XCTAssertEqual(model.verdict.title, "Reconnecting…")
                XCTAssertEqual(model.verdict.tone, .busy)
            } else {
                XCTAssertEqual(model.verdict.title, "Plug is not running")
            }
        }
    }

    /// A poll of a stopped Plug used to flip the headline to "Starting…" for
    /// the length of every attempt, so it flickered each poll.
    @MainActor
    func testPollingAStoppedPlugKeepsSayingSo() async throws {
        let events = LockedEvents()
        let socketURL = URL(fileURLWithPath: "/tmp/plug-app-model-down-\(UUID().uuidString).sock")
        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: socketURL, clientVersion: currentTestAppVersion),
            coordinator: RecordingInstallationCoordinator(
                state: .healthy(makeInstallationSnapshot()),
                events: events
            )
        )
        await model.start()
        XCTAssertEqual(model.connectionState, .disconnected)

        let server = try OperatorFixtureServer(events: events, socketURL: socketURL)
        defer { server.stop() }
        let gate = DispatchSemaphore(value: 0)
        server.snapshotGate = gate
        let read = Task { await model.refresh() }
        let reading = await eventually { events.values.contains("ipc.snapshot") }
        XCTAssertTrue(reading)
        XCTAssertEqual(model.connectionState, .disconnected, "a poll in flight must not say Starting")
        server.snapshotGate = nil
        gate.signal()
        await read.value
        XCTAssertEqual(model.connectionState, .ready)
    }

    /// Restart used to run outside the reconciliation gate, so polling went on
    /// during the swap, the headline said "not running", and pressing its
    /// Start Plug button started a second swap on top of the first.
    @MainActor
    func testRestartHoldsTheGateAndSaysRestarting() async throws {
        let events = LockedEvents()
        let gate = AsyncGate()
        let server = try OperatorFixtureServer(events: events)
        defer { server.stop() }
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: events
        )
        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )
        await model.start()
        coordinator.restartOperation = { await gate.wait() }

        let restart = Task { await model.restartService() }
        let entered = await eventually { await gate.entered }
        XCTAssertTrue(entered, "operation never reached the gate")
        XCTAssertEqual(model.verdict.title, "Restarting…")
        let snapshotsDuringRestart = events.snapshotCount
        await model.refresh()
        let start = Task { await model.retryConnection() }
        let disconnected = await eventually { events.values.contains("ipc.disconnect") }
        XCTAssertTrue(disconnected, "Start Plug should close the old connection before waiting for the swap")
        XCTAssertEqual(events.snapshotCount, snapshotsDuringRestart)
        await gate.release()
        await restart.value
        await start.value

        XCTAssertFalse(events.values.contains("coordinator.retry"), "Start Plug waited instead of swapping again")
        XCTAssertEqual(events.values.filter { $0 == "coordinator.restartService" }.count, 1)
        XCTAssertEqual(model.connectionState, .ready)
        XCTAssertFalse(model.gate.isRestartingService)
    }

    @MainActor
    func testNotificationsStaySilentInitiallyAndDeduplicateTransitions() {
        let preferences = TestPreferences()
        preferences.set(true, forKey: NotificationService.preferenceKey)
        var postedIDs: [String] = []
        let service = NotificationService(sink: { postedIDs.append($0.id) }, preferences: preferences)
        let empty = makeNotificationSnapshot()
        let authenticated = makeNotificationSnapshot(authenticated: true)
        let unauthenticated = makeNotificationSnapshot(authenticated: false)
        let newClient = makeNotificationSnapshot(authenticated: false, includeClient: true)

        service.observe(empty)
        service.observe(empty)
        XCTAssertTrue(postedIDs.isEmpty)

        service.observe(authenticated)
        service.observe(authenticated)
        XCTAssertTrue(postedIDs.isEmpty)

        service.observe(unauthenticated)
        service.observe(unauthenticated)
        XCTAssertEqual(postedIDs, ["upstream-reauth-alpha"])

        service.observe(newClient)
        service.observe(newClient)
        XCTAssertEqual(
            postedIDs,
            ["upstream-reauth-alpha", "downstream-client-client-1"]
        )

        // A sign-in that ends is said once, and only for a client seen
        // signed in before.
        let signedOut = makeNotificationSnapshot(
            authenticated: false, includeClient: true, clientSignedIn: false
        )
        service.observe(signedOut)
        service.observe(signedOut)
        XCTAssertEqual(postedIDs.last, "downstream-sign-in-client-1")
        XCTAssertEqual(postedIDs.count, 3)
    }

    /// A failed press used to be cleared by the next successful poll, two
    /// seconds later, and was shown only while every server was healthy.
    @MainActor
    func testAFailedPressOutlivesTheNextPoll() async throws {
        let coordinator = RecordingInstallationCoordinator(
            state: .healthy(makeInstallationSnapshot()),
            events: LockedEvents()
        )
        let server = try OperatorFixtureServer(events: coordinator.events)
        defer { server.stop() }
        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator,
            appLinker: FailingAppLinker()
        )
        await model.start()

        await model.actions.setAppLinked("claude-code", true)
        XCTAssertEqual(model.actions.actionError?.message, FailingAppLinker.message)

        await model.refresh()
        XCTAssertEqual(model.connectionState, .ready)
        XCTAssertEqual(model.actions.actionError?.message, FailingAppLinker.message, "a good poll is not a good press")

        model.actions.dismissActionError()
        XCTAssertNil(model.actions.actionError)
    }

    /// A message that leaves while it is being read is no message.
    @MainActor
    func testAFailedPressStaysAndSaysWhatToDo() async {
        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: URL(fileURLWithPath: "/tmp/plug-no-socket"), clientVersion: currentTestAppVersion),
            coordinator: RecordingInstallationCoordinator(state: .healthy(makeInstallationSnapshot()), events: LockedEvents()),
            appLinker: FailingAppLinker()
        )
        await model.actions.setAppLinked("claude-code", true)
        XCTAssertEqual(model.actions.actionError?.title, "Could not add Plug to Claude Code.")
        XCTAssertEqual(model.actions.actionError?.advice.isEmpty, false)
    }

    @MainActor
    func testCancelStopsAnOpenSignIn() async {
        let runner = Self.blockingSignIn()
        let model = makeSignInModel(runner: runner)

        let signIn = Task { await model.actions.signIn(server: "notion") }
        let started = await eventually { await runner.calls.count == 1 }
        XCTAssertTrue(started)
        XCTAssertTrue(model.actions.signingInServers.contains("notion"))

        model.actions.cancelSignIn(server: "notion")
        await signIn.value

        let cancellations = await runner.cancellations
        XCTAssertEqual(cancellations, 1, "the login command is stopped, not left waiting on the browser")
        XCTAssertTrue(model.actions.signingInServers.isEmpty)
        XCTAssertNil(model.actions.actionError, "a cancel is not a failure")
    }

    /// Try Again used to be a no-op while a sign-in was open: the second press
    /// returned at once and the first attempt kept waiting for minutes.
    @MainActor
    func testTryAgainReplacesAnOpenSignIn() async {
        let runner = Self.blockingSignIn()
        let model = makeSignInModel(runner: runner)

        let first = Task { await model.actions.signIn(server: "notion") }
        _ = await eventually { await runner.calls.count == 1 }
        let second = Task { await model.actions.signIn(server: "notion") }
        let restarted = await eventually { await runner.calls.count == 2 }
        XCTAssertTrue(restarted)
        let cancellations = await runner.cancellations
        XCTAssertEqual(cancellations, 1)
        XCTAssertTrue(model.actions.signingInServers.contains("notion"))

        model.actions.cancelSignIn(server: "notion")
        await first.value
        await second.value
        XCTAssertTrue(model.actions.signingInServers.isEmpty)
        XCTAssertNil(model.actions.actionError)
    }

    /// A `plug auth login` that waits on the browser until it is cancelled.
    private static func blockingSignIn() -> StubProcessRunner {
        StubProcessRunner { _, _ in
            try await Task.sleep(for: .seconds(5))
            return .exited()
        }
    }

    @MainActor
    private func makeSignInModel(runner: StubProcessRunner) -> AppModel {
        AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: URL(fileURLWithPath: "/tmp/plug-no-socket"), clientVersion: currentTestAppVersion),
            coordinator: RecordingInstallationCoordinator(state: .healthy(makeInstallationSnapshot()), events: LockedEvents()),
            authFlow: AuthFlowService(runner: runner, executable: URL(fileURLWithPath: "/usr/bin/true"))
        )
    }

    @MainActor
    func testANeedsSignInNotificationOpensItsServerOrSignsIn() {
        XCTAssertEqual(
            NotificationService.intent(forAction: UNNotificationDefaultActionIdentifier, server: "alpha"),
            .reveal(server: "alpha")
        )
        XCTAssertEqual(
            NotificationService.intent(forAction: NotificationService.signInAction, server: "alpha"),
            .signIn(server: "alpha")
        )
        XCTAssertNil(NotificationService.intent(forAction: UNNotificationDismissActionIdentifier, server: "alpha"))
        XCTAssertNil(NotificationService.intent(forAction: UNNotificationDefaultActionIdentifier, server: nil))
        // A client that signed in opens on its own page.
        XCTAssertEqual(
            NotificationService.intent(forAction: UNNotificationDefaultActionIdentifier, server: nil, client: "client-1"),
            .revealClient(id: "client-1")
        )

        let preferences = TestPreferences()
        preferences.set(true, forKey: NotificationService.preferenceKey)
        var notes: [NotificationService.Note] = []
        let service = NotificationService(sink: { notes.append($0) }, preferences: preferences)
        service.observe(makeNotificationSnapshot(authenticated: true))
        service.observe(makeNotificationSnapshot(authenticated: false, includeClient: true))
        XCTAssertEqual(notes.map(\.server), ["alpha", nil], "only the server notification is clickable")

        // The click that launches the app lands before the interface is up.
        var performed: [PlugIntent] = []
        service.handle(action: NotificationService.signInAction, server: "alpha")
        service.perform = { performed.append($0) }
        XCTAssertEqual(performed, [.signIn(server: "alpha")])
        service.handle(action: UNNotificationDefaultActionIdentifier, server: "alpha")
        XCTAssertEqual(performed, [.signIn(server: "alpha"), .reveal(server: "alpha")])
    }

    /// Launch used to wait for the whole installation pass, about four
    /// seconds, before asking a daemon that was already running anything.
    @MainActor
    func testLaunchReadsTheDaemonWhileTheInstallIsOnlyBeingInspected() async throws {
        let events = LockedEvents()
        let gate = AsyncGate()
        let coordinator = RecordingInstallationCoordinator(
            state: .reconcilingUpdate(.inspecting),
            events: events,
            operation: { await gate.wait() }
        )
        let server = try OperatorFixtureServer(events: events)
        defer { server.stop() }
        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: coordinator
        )

        let started = Task { await model.start() }
        let entered = await eventually { await gate.entered }
        XCTAssertTrue(entered, "operation never reached the gate")
        let read = await eventually { model.hasLoadedSnapshot }
        XCTAssertTrue(read, "the running daemon is read while the pass only inspects")
        XCTAssertEqual(model.connectionState, .ready)

        // A phase that changes the install still keeps reads out.
        coordinator.state = .reconcilingUpdate(.replacingDaemon)
        let snapshots = events.snapshotCount
        await model.refresh()
        XCTAssertEqual(events.snapshotCount, snapshots)

        coordinator.state = .healthy(makeInstallationSnapshot())
        await gate.release()
        await started.value
        XCTAssertEqual(model.connectionState, .ready)
    }

    /// About used to say "Version unavailable" whenever the daemon was not
    /// answering, though the app always knows its own version.
    @MainActor
    func testAboutFallsBackToTheAppVersion() {
        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: URL(fileURLWithPath: "/tmp/plug-no-socket"), clientVersion: "9.8.7"),
            coordinator: RecordingInstallationCoordinator(state: .healthy(makeInstallationSnapshot()), events: LockedEvents())
        )
        XCTAssertEqual(model.displayVersion, "9.8.7")
    }

    @MainActor
    func testNotificationsRequireExplicitOptIn() {
        let preferences = TestPreferences()

        var postedIDs: [String] = []
        let service = NotificationService(sink: { postedIDs.append($0.id) }, preferences: preferences)
        service.observe(makeNotificationSnapshot(authenticated: true))
        service.observe(makeNotificationSnapshot(authenticated: false, includeClient: true))

        XCTAssertTrue(postedIDs.isEmpty)
    }

    @MainActor
    func testServerConfigLoads() async throws {
        let events = LockedEvents()
        let server = try OperatorFixtureServer(events: events)
        defer { server.stop() }
        let model = AppModel(
            home: makeTestHome(),
            ipc: PlugIPCClient(socketURL: server.socketURL, clientVersion: currentTestAppVersion),
            coordinator: RecordingInstallationCoordinator(
                state: .healthy(makeInstallationSnapshot()),
                events: events
            )
        )
        await model.start()

        let config = try await model.serverConfig(name: "workspace")
        XCTAssertEqual(config.command, "uvx")
        XCTAssertTrue(events.values.contains("ipc.getServerConfig"))
    }

    @MainActor
    private func makeInstallationSnapshot() -> InstallationSnapshot {
        let executable = URL(fileURLWithPath: "/Applications/Plug.app/Contents/Resources/plug")
        let app = VerifiedAppInstallation(
            bundleURL: executable.deletingLastPathComponent().deletingLastPathComponent(),
            executableURL: executable,
            appVersion: currentTestAppVersion,
            buildVersion: "12"
        )
        let record = LaunchdJobRecord(
            label: "com.plug.daemon",
            programURL: executable,
            parentBundleIdentifier: AppInstallationInspector.bundleIdentifier,
            parentBundleVersion: "12"
        )
        let service = DaemonServiceSnapshot(
            ownership: .appManagedCurrent(record),
            daemonVersion: currentTestAppVersion,
            daemonExecutable: executable
        )
        return InstallationSnapshot(
            app: app,
            shellLink: .canonical(executable),
            service: service,
            daemonVersion: currentTestAppVersion,
            clientRepairNeeded: false,
            shadowInstalls: []
        )
    }

    @MainActor
    func testDegradedServerSortsWithTheWorkingOnes() throws {
        func presentation(_ name: String, health: String?, enabled: Bool = true) throws -> AppModel.ServerPresentation {
            let configured = try JSONDecoder().decode(
                ConfiguredServer.self,
                from: Data(#"{"name":"\#(name)","enabled":\#(enabled),"transport":"stdio","oauth":false}"#.utf8)
            )
            let runtime = try health.map {
                try JSONDecoder().decode(
                    ServerStatus.self,
                    from: Data(#"{"serverId":"\#(name)","health":"\#($0)","toolCount":1,"error":null}"#.utf8)
                )
            }
            return AppModel.ServerPresentation(configured: configured, runtime: runtime)
        }

        let ordered = AppModel.displayOrder([
            try presentation("healthy", health: "Healthy"),
            try presentation("degraded", health: "Degraded"),
            try presentation("failed", health: "Failed"),
            try presentation("auth", health: "AuthRequired"),
        ])

        XCTAssertEqual(ordered.map(\.id), ["failed", "auth", "healthy", "degraded"])
        XCTAssertEqual(ordered.map(\.health), [.down, .signInNeeded, .working, .working])

        var missing = try presentation("missing", health: nil)
        XCTAssertEqual(missing.health, .starting)
        missing.daemonUptimeSecs = 300
        XCTAssertEqual(missing.health, .notLoaded, "the daemon's uptime reaches the row")
    }

    /// The daemon names each server once. If it ever does not, the app shows
    /// the first and keeps running.
    @MainActor
    func testAServerNamedTwiceDoesNotStopTheApp() throws {
        func snapshot(_ signedIn: [Bool]) throws -> OperatorSnapshot {
            let auth = signedIn.map {
                """
                {"name":"alpha","url":null,"authenticated":\($0),"health":"Healthy","scopes":null,"tokenExpiresInSecs":null,"warnings":[]}
                """
            }
            let payload = """
            {
              "runtimeVersion": "\(currentTestAppVersion)", "uptimeSecs": 1, "startedId": 1, "toolCatalogRevision": 0, "prefixDelimiter": "__",
              "ownership": "app_managed", "configuredServers": [], "servers": [], "liveSessions": [],
              "upstreamAuth": [\(auth.joined(separator: ","))], "downstreamClients": []
            }
            """
            return try JSONDecoder().decode(OperatorSnapshot.self, from: Data(payload.utf8))
        }
        let preferences = TestPreferences()
        preferences.set(true, forKey: NotificationService.preferenceKey)
        var posted: [String] = []
        let service = NotificationService(sink: { posted.append($0.id) }, preferences: preferences)
        service.observe(try snapshot([true, false]))
        service.observe(try snapshot([false]))
        XCTAssertEqual(posted, ["upstream-reauth-alpha"], "the first of the two is the one read")
    }

    @MainActor
    private func makeNotificationSnapshot(
        authenticated: Bool = true,
        includeClient: Bool = false,
        clientSignedIn: Bool = true
    ) -> OperatorSnapshot {
        let clientJSON = includeClient
            ? #"[{"clientId":"client-1","clientName":"Client","redirectUris":[],"source":"test","signedIn":\#(clientSignedIn),"clientKey":"oauth:client-1","createdAt":1,"expiresAt":2}]"#
            : "[]"
        let payload = """
        {
          "runtimeVersion": "\(currentTestAppVersion)", "prefixDelimiter": "__",
          "uptimeSecs": 1, "startedId": 1,
          "toolCatalogRevision": 0,
          "ownership": "app_managed",
          "configuredServers": [],
          "servers": [],
          "liveSessions": [],
          "upstreamAuth": [{
            "name": "alpha",
            "url": null,
            "authenticated": \(authenticated),
            "health": "Healthy",
            "scopes": null,
            "tokenExpiresInSecs": null,
            "warnings": []
          }],
          "downstreamClients": \(clientJSON)
        }
        """
        return try! JSONDecoder().decode(OperatorSnapshot.self, from: Data(payload.utf8))
    }
}

@MainActor
private final class RecordingInstallationCoordinator: InstallationCoordinating {
    var stopOperation: (() async throws -> Void)?

    func stopService() async throws {
        events.append("coordinator.stopService")
        try await stopOperation?()
    }
    var state: InstallationState
    let events: LockedEvents
    var operation: (() async -> Void)?

    init(
        state: InstallationState,
        events: LockedEvents,
        operation: (() async -> Void)? = nil
    ) {
        self.state = state
        self.events = events
        self.operation = operation
    }

    func reconcile(trigger: ReconciliationTrigger) async -> ReconciliationOutcome {
        if trigger == .explicitAdoption { events.append("coordinator.adopt") }
        if trigger == .retry { events.append("coordinator.retry") }
        events.append("coordinator.reconcile")
        await operation?()
        return .finished
    }

    /// Runs while a restart is under way. Throwing makes the restart fail.
    var restartOperation: (() async throws -> Void)?

    func restartService() async throws {
        events.append("coordinator.restartService")
        try await restartOperation?()
    }

    func openLog() {
        events.append("coordinator.openLog")
    }
}

private struct FailingAppLinker: AppLinking {
    static let message = "Claude Code's settings file is read-only."

    func apps() async throws -> [LinkableApp] { [] }
    func link(target: String, overNetwork: Bool, servers: [String]) async throws {
        throw CocoaError(.fileWriteNoPermission, userInfo: [NSLocalizedDescriptionKey: Self.message])
    }
    func unlink(target: String) async throws {
        throw CocoaError(.fileWriteNoPermission, userInfo: [NSLocalizedDescriptionKey: Self.message])
    }
}

private final class LockedEvents: @unchecked Sendable {
    var snapshotCount: Int { values.filter { $0 == "ipc.snapshot" }.count }

    private let lock = NSLock()
    private var storage: [String] = []

    var values: [String] {
        lock.lock(); defer { lock.unlock() }
        return storage
    }

    func append(_ value: String) {
        lock.lock(); defer { lock.unlock() }
        storage.append(value)
    }
}

private actor AsyncGate {
    private(set) var entered = false
    private var released = false
    private var releaseWaiters: [CheckedContinuation<Void, Never>] = []

    func wait() async {
        entered = true
        if !released {
            await withCheckedContinuation { releaseWaiters.append($0) }
        }
    }

    func release() {
        released = true
        releaseWaiters.forEach { $0.resume() }
        releaseWaiters.removeAll()
    }
}

private final class OperatorFixtureServer: @unchecked Sendable {
    let socketURL: URL
    private let listener: Int32
    private let events: LockedEvents
    private let daemonVersion: String
    /// What the daemon answers, from its goldens. The fixture changes only
    /// what a test varies.
    private let replies: [String: [String: Any]]
    private let lock = NSLock()
    private let serveStopped = DispatchSemaphore(value: 0)
    private(set) var clientVersion: String?
    /// Bumped by a test to say the daemon's tool catalog would now answer
    /// differently. Read from the serve thread, written from the test thread.
    var catalogRevision: UInt64 {
        get { lock.lock(); defer { lock.unlock() }; return storedCatalogRevision }
        set { lock.lock(); storedCatalogRevision = newValue; lock.unlock() }
    }
    private var storedCatalogRevision: UInt64 = 1
    /// When set, the next snapshot request is recorded and then held until the
    /// test signals, so a test can act while a read is in flight.
    var snapshotGate: DispatchSemaphore? {
        get { lock.lock(); defer { lock.unlock() }; return storedSnapshotGate }
        set { lock.lock(); storedSnapshotGate = newValue; lock.unlock() }
    }
    private var storedSnapshotGate: DispatchSemaphore?
    private var connection: Int32 = -1
    private var didStop = false

    init(
        events: LockedEvents,
        daemonVersion: String = currentTestAppVersion,
        socketURL providedSocketURL: URL? = nil
    ) throws {
        self.events = events
        self.daemonVersion = daemonVersion
        replies = try ipcResponseGoldens()
        self.socketURL = providedSocketURL ?? TestSocket.uniquePath("plug-app-model")
        listener = try TestSocket.listen(at: self.socketURL.path)
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in self?.serve() }
    }

    func stop() {
        lock.lock()
        guard !didStop else {
            lock.unlock()
            return
        }
        didStop = true
        let connection = self.connection
        self.connection = -1
        lock.unlock()

        if connection >= 0 {
            Darwin.shutdown(connection, SHUT_RDWR)
            Darwin.close(connection)
        }
        // Closing a socket does not wake a thread blocked in `accept` on it,
        // on macOS it waits for that thread instead. A connection of its own
        // wakes it, and the loop sees `didStop` and returns.
        wakeAccept()
        Darwin.shutdown(listener, SHUT_RDWR)
        Darwin.close(listener)
        Darwin.unlink(socketURL.path)
        XCTAssertEqual(
            serveStopped.wait(timeout: .now() + 2),
            .success,
            "Fixture server did not finish before its socket path was reused"
        )
    }

    private func serve() {
        defer { serveStopped.signal() }
        while true {
            let accepted = Darwin.accept(listener, nil, nil)
            guard accepted >= 0 else { return }
            lock.lock()
            let stopping = didStop
            if !stopping { connection = accepted }
            lock.unlock()
            if stopping {
                Darwin.close(accepted)
                return
            }
            while let request = TestSocket.readRequest(accepted), let outer = request["type"] as? String {
                // An operator request names what it asks inside the envelope.
                let object = outer == "Operator" ? request["request"] as? [String: Any] ?? [:] : request
                switch object["type"] as? String ?? outer {
                case "OperatorHandshake":
                    clientVersion = object["client_version"] as? String
                    events.append("ipc.handshake")
                    send(response: reply("handshake", in: "handshake", ["daemon_version": daemonVersion]), to: accepted)
                case "GetServerConfig":
                    events.append("ipc.getServerConfig")
                    var config = replies["server_config"] ?? [:]
                    config["name"] = object["name"] as? String ?? ""
                    send(response: config, to: accepted)
                case "Snapshot":
                    let gate = snapshotGate
                    events.append("ipc.snapshot")
                    _ = gate?.wait(timeout: .now() + 5)
                    send(response: reply("snapshot", in: "snapshot", [
                        "runtime_version": currentTestAppVersion, "uptime_secs": 1,
                        "tool_catalog_revision": catalogRevision,
                    ]), to: accepted)
                case "ListTools":
                    events.append("ipc.listTools")
                    send(response: replies["tools"] ?? [:], to: accepted)
                case "Activity":
                    events.append("ipc.activity")
                    send(response: replies["activity"] ?? [:], to: accepted)
                case "Mutate":
                    send(response: replies["mutation"] ?? [:], to: accepted)
                case "Reload":
                    send(response: replies["reloaded"] ?? [:], to: accepted)
                default:
                    send(response: replies["ok"] ?? [:], to: accepted)
                }
            }
            lock.lock()
            let ownsConnection = connection == accepted
            if ownsConnection { connection = -1 }
            lock.unlock()
            if ownsConnection {
                Darwin.close(accepted)
                events.append("ipc.disconnect")
            }
        }
    }

    /// The golden reply `name` with `changes` made to its `field` object.
    private func reply(_ name: String, in field: String, _ changes: [String: Any]) -> [String: Any] {
        var reply = replies[name] ?? [:]
        var inner = reply[field] as? [String: Any] ?? [:]
        inner.merge(changes) { $1 }
        reply[field] = inner
        return reply
    }

    private func wakeAccept() {
        let wake = TestSocket.connect(to: socketURL.path)
        if wake >= 0 { Darwin.close(wake) }
    }

    private func send(response: [String: Any], to fd: Int32) {
        TestSocket.writeJSON(response, to: fd)
    }
}
