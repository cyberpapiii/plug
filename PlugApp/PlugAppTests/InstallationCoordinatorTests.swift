import Foundation
import PlugIPC
import XCTest
@testable import Plug

@MainActor
final class InstallationCoordinatorTests: XCTestCase {
    private let canonical = makeTestInstallation()

    func testRoutineReconciliationRunsOrderedProofAndPublishesHealthy() async {
        let events = EventLog()
        let cargo = URL(fileURLWithPath: "/Users/me/.cargo/bin/plug")
        let initialLegacy = LegacyInstallSnapshot(
            formulaInstalled: true,
            cargoBinary: cargo,
            shellLink: .repairable(cargo),
            recognizedPaths: [cargo],
            unknownPaths: []
        )
        let finalLegacy = LegacyInstallSnapshot(
            formulaInstalled: false,
            cargoBinary: nil,
            shellLink: .canonical(canonical.executableURL),
            recognizedPaths: [],
            unknownPaths: []
        )
        let service = healthyService()
        let app = RecordingAppInspector(events: events, values: [canonical, canonical])
        let legacy = RecordingLegacyMigrator(events: events, values: [initialLegacy, finalLegacy])
        let clients = RecordingClientRepairer(events: events, values: [true, false])
        let daemon = RecordingDaemonManager(
            events: events,
            inspections: [service, service],
            handshakes: [handshake(version: canonical.appVersion)]
        )
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: legacy,
            clientRepairer: clients,
            daemonManager: daemon
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        let eventValues = await events.values
        for step in ["legacy.removeFormula", "legacy.repairShell", "clients.repair", "legacy.removeCargo"] {
            XCTAssertTrue(eventValues.contains(step), "\(step) did not run")
        }
        // Nothing changes before the daemon's owner is known, and the old
        // binary stays until the app's own daemon is proven.
        let first = { (step: String) in eventValues.firstIndex(of: step)! }
        XCTAssertLessThan(first("daemon.inspect"), first("legacy.removeFormula"))
        XCTAssertLessThan(first("daemon.ensureRunning"), first("legacy.removeCargo"))
        XCTAssertEqual(eventValues.last, "daemon.inspect", "the healthy state comes from a final inspection")
        guard case let .healthy(snapshot) = coordinator.state else {
            return XCTFail("Expected healthy state, got \(coordinator.state)")
        }
        XCTAssertEqual(snapshot.app, canonical)
        XCTAssertEqual(snapshot.shellLink, .canonical(canonical.executableURL))
        XCTAssertEqual(snapshot.service.daemonVersion, canonical.appVersion)
        XCTAssertFalse(snapshot.clientRepairNeeded)
    }

    /// A launch that finds everything already in place changes nothing, so it
    /// already holds the evidence a final inspection would gather again. Every
    /// inspection runs subprocesses (the app's signature and version, one
    /// `launchctl` per job), and doing each one two or three times on every
    /// launch delayed the first refresh.
    func testHealthyLaunchInspectsEachThingOnceAndTrustsItsOwnEvidence() async {
        let events = EventLog()
        let service = healthyService()
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical]),
            legacyMigrator: RecordingLegacyMigrator(
                events: events,
                values: [LegacyInstallSnapshot(
                    formulaInstalled: false,
                    cargoBinary: nil,
                    shellLink: .canonical(canonical.executableURL),
                    recognizedPaths: [],
                    unknownPaths: []
                )]
            ),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: RecordingDaemonManager(
                events: events,
                inspections: [service],
                handshakes: [handshake(version: canonical.appVersion)]
            )
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        let eventValues = await events.values
        XCTAssertEqual(
            eventValues,
            ["app.inspect", "legacy.inspect", "clients.inspect", "daemon.inspect", "daemon.ensureRunning"]
        )
        guard case let .healthy(snapshot) = coordinator.state else {
            return XCTFail("Expected healthy state, got \(coordinator.state)")
        }
        XCTAssertEqual(snapshot.service, service)
        XCTAssertEqual(snapshot.service.daemonVersion, canonical.appVersion)
        XCTAssertTrue(snapshot.shadowInstalls.isEmpty)
    }

    func testLegacyDaemonRequiresExplicitAdoptionAndDoesNotMutateDuringLaunch() async {
        let events = EventLog()
        let legacyRecord = LaunchdJobRecord(
            label: "local.claude-rc.plug",
            programURL: URL(fileURLWithPath: "/Users/me/.cargo/bin/plug"),
            parentBundleIdentifier: nil,
            parentBundleVersion: nil
        )
        let service = DaemonServiceSnapshot(
            ownership: .recognizedLegacy([legacyRecord]),
            daemonVersion: "0.6.4",
            daemonExecutable: legacyRecord.programURL
        )
        let app = RecordingAppInspector(events: events, values: [canonical])
        let legacy = RecordingLegacyMigrator(events: events, values: [emptyLegacy()])
        let clients = RecordingClientRepairer(events: events, values: [false])
        let daemon = RecordingDaemonManager(events: events, inspections: [service])
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: legacy,
            clientRepairer: clients,
            daemonManager: daemon
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case .adoptionRequired = coordinator.state else {
            return XCTFail("Expected adoptionRequired, got \(coordinator.state)")
        }
        let eventValues = await events.values
        XCTAssertFalse(eventValues.contains("daemon.adopt"))
    }

    func testEnabledAppServiceAutomaticallyReclaimsLegacyDaemon() async {
        let events = EventLog()
        let legacyRecord = LaunchdJobRecord(
            label: "com.plug.daemon",
            programURL: URL(fileURLWithPath: "/Users/me/.local/bin/plug"),
            parentBundleIdentifier: nil,
            parentBundleVersion: nil
        )
        let legacyService = DaemonServiceSnapshot(
            ownership: .recognizedLegacy([legacyRecord]),
            daemonVersion: canonical.appVersion,
            daemonExecutable: legacyRecord.programURL
        )
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical, canonical]),
            legacyMigrator: RecordingLegacyMigrator(
                events: events,
                values: [emptyLegacy(), emptyLegacy()]
            ),
            clientRepairer: RecordingClientRepairer(events: events, values: [false, false]),
            daemonManager: RecordingDaemonManager(
                events: events,
                inspections: [legacyService, healthyService()],
                handshakes: [handshake(version: canonical.appVersion)],
                appServiceEnabled: true
            )
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case .healthy = coordinator.state else {
            return XCTFail("Expected automatic recovery after prior app-service consent, got \(coordinator.state)")
        }
        let eventValues = await events.values
        XCTAssertTrue(eventValues.contains("daemon.adopt"))
    }

    func testEnabledAppServiceAutomaticallyRecoversMissingJob() async {
        let events = EventLog()
        let unmanaged = DaemonServiceSnapshot(
            ownership: .unmanaged,
            daemonVersion: nil,
            daemonExecutable: nil
        )
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical, canonical]),
            legacyMigrator: RecordingLegacyMigrator(
                events: events,
                values: [emptyLegacy(), emptyLegacy()]
            ),
            clientRepairer: RecordingClientRepairer(events: events, values: [false, false]),
            daemonManager: RecordingDaemonManager(
                events: events,
                inspections: [unmanaged, healthyService()],
                handshakes: [handshake(version: canonical.appVersion)],
                appServiceEnabled: true
            )
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case .healthy = coordinator.state else {
            return XCTFail("Expected automatic recovery for enabled app service, got \(coordinator.state)")
        }
        let eventValues = await events.values
        XCTAssertTrue(eventValues.contains("daemon.adopt"))
    }

    func testExplicitAdoptionConvergesAfterRequiredState() async {
        let events = EventLog()
        let legacyRecord = LaunchdJobRecord(
            label: "local.claude-rc.plug",
            programURL: URL(fileURLWithPath: "/Users/me/.cargo/bin/plug"),
            parentBundleIdentifier: nil,
            parentBundleVersion: nil
        )
        let legacyService = DaemonServiceSnapshot(
            ownership: .recognizedLegacy([legacyRecord]),
            daemonVersion: "0.6.4",
            daemonExecutable: legacyRecord.programURL
        )
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical, canonical]),
            legacyMigrator: RecordingLegacyMigrator(
                events: events,
                values: [emptyLegacy(), emptyLegacy()]
            ),
            clientRepairer: RecordingClientRepairer(events: events, values: [false, false]),
            daemonManager: RecordingDaemonManager(
                events: events,
                inspections: [legacyService, legacyService, healthyService()],
                handshakes: [handshake(version: canonical.appVersion)]
            )
        )

        await coordinator.reconcile(trigger: .applicationLaunch)
        await coordinator.reconcile(trigger: .explicitAdoption)

        guard case .healthy = coordinator.state else {
            return XCTFail("Expected explicit adoption to converge, got \(coordinator.state)")
        }
        let eventValues = await events.values
        XCTAssertTrue(eventValues.contains("daemon.adopt"))
    }

    func testStaleAppServiceUsesAutomaticReplacement() async {
        let events = EventLog()
        let staleRecord = self.staleRecord()
        let staleService = DaemonServiceSnapshot(
            ownership: .appManagedStale(staleRecord),
            daemonVersion: "0.6.4",
            daemonExecutable: canonical.executableURL
        )
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical, canonical]),
            legacyMigrator: RecordingLegacyMigrator(
                events: events,
                values: [emptyLegacy(), emptyLegacy()]
            ),
            clientRepairer: RecordingClientRepairer(events: events, values: [false, false]),
            daemonManager: RecordingDaemonManager(
                events: events,
                inspections: [staleService, healthyService()],
                handshakes: [handshake(version: canonical.appVersion)]
            )
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case .healthy = coordinator.state else {
            return XCTFail("Expected stale service replacement to converge, got \(coordinator.state)")
        }
        let eventValues = await events.values
        XCTAssertTrue(eventValues.contains("daemon.replaceStale"))
        XCTAssertFalse(eventValues.contains("daemon.ensureRunning"))
    }

    func testWrongHandshakeStopsBeforeFinalHealthyPublication() async {
        let events = EventLog()
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical, canonical]),
            legacyMigrator: RecordingLegacyMigrator(
                events: events,
                values: [emptyLegacy(), emptyLegacy()]
            ),
            clientRepairer: RecordingClientRepairer(events: events, values: [false, false]),
            daemonManager: RecordingDaemonManager(
                events: events,
                inspections: [healthyService()],
                handshakes: [handshake(version: "0.6.4")]
            )
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        if case .healthy = coordinator.state {
            XCTFail("Wrong daemon handshake must not report healthy")
        }
        let eventValues = await events.values
        XCTAssertEqual(eventValues.filter { $0 == "app.inspect" }.count, 1)
    }

    func testHandshakeOwnershipMismatchPreservesCargoAndDoesNotReportHealthy() async {
        let events = EventLog()
        let cargo = URL(fileURLWithPath: "/Users/me/.cargo/bin/plug")
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical, canonical]),
            legacyMigrator: RecordingLegacyMigrator(
                events: events,
                values: [
                    LegacyInstallSnapshot(
                        formulaInstalled: false,
                        cargoBinary: cargo,
                        shellLink: .canonical(canonical.executableURL),
                        recognizedPaths: [cargo],
                        unknownPaths: []
                    ),
                    emptyLegacy(),
                ]
            ),
            clientRepairer: RecordingClientRepairer(events: events, values: [false, false]),
            daemonManager: RecordingDaemonManager(
                events: events,
                inspections: [healthyService(), healthyService()],
                handshakes: [handshake(version: canonical.appVersion, ownership: .cliManaged)]
            )
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        if case .healthy = coordinator.state {
            XCTFail("A non-app-managed handshake must not report healthy")
        }
        let eventValues = await events.values
        XCTAssertFalse(eventValues.contains("legacy.removeCargo"))
    }

    /// A daemon that cannot read its own launchd registration proves nothing.
    /// Repairable drift retries adoption on every trigger, so it has to block
    /// and wait to be asked instead.
    func testUnknownHandshakeOwnershipBlocksInsteadOfRetryingAdoption() async {
        let events = EventLog()
        let cargo = URL(fileURLWithPath: "/Users/me/.cargo/bin/plug")
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical, canonical]),
            legacyMigrator: RecordingLegacyMigrator(
                events: events,
                values: [
                    LegacyInstallSnapshot(
                        formulaInstalled: false,
                        cargoBinary: cargo,
                        shellLink: .canonical(canonical.executableURL),
                        recognizedPaths: [cargo],
                        unknownPaths: []
                    ),
                    emptyLegacy(),
                ]
            ),
            clientRepairer: RecordingClientRepairer(events: events, values: [false, false]),
            daemonManager: RecordingDaemonManager(
                events: events,
                inspections: [healthyService(), healthyService()],
                handshakes: [handshake(version: canonical.appVersion, ownership: .unknown)]
            )
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .blocked(failure) = coordinator.state else {
            return XCTFail("Unknown handshake ownership must block, got \(coordinator.state)")
        }
        XCTAssertEqual(failure.detail, "Plug could not confirm that the running copy belongs to this app.")
        let eventValues = await events.values
        XCTAssertFalse(eventValues.contains("legacy.removeCargo"))
    }

    func testConcurrentReconciliationCallsShareOneInFlightOperation() async {
        let events = EventLog()
        let gate = AsyncGate()
        let app = BlockingAppInspector(events: events, value: canonical, gate: gate)
        let daemon = RecordingDaemonManager(
            events: events,
            inspections: [healthyService(), healthyService()]
        )
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: daemon
        )
        let lane = makeLane(coordinator)

        let first = Task { await lane.reconcile(trigger: .applicationLaunch) }
        await gate.waitUntilEntered()
        let second = Task { await lane.reconcile(trigger: .retry) }
        await Task.yield()
        let callsWhileBlocked = await app.calls
        XCTAssertEqual(callsWhileBlocked, 1)
        await gate.release()
        await first.value
        await second.value

        // One pass, and a pass with nothing to change inspects the app once.
        let callsAfterCoalescing = await app.calls
        XCTAssertEqual(callsAfterCoalescing, 1)
    }

    func testTimedOutCommandRetriesOnItsOwnAndConvergesHealthy() async {
        let events = EventLog()
        let service = healthyService()
        let app = FlakyAppInspector(
            events: events,
            failures: 2,
            error: ProcessRunnerError.timedOut,
            value: canonical
        )
        var phases: [InstallationState] = []
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: RecordingDaemonManager(events: events, inspections: [service]),
            retryDelay: .zero,
            transientRetryLimit: 3
        )
        let lane = makeLane(coordinator)

        await lane.reconcile(trigger: .applicationLaunch)
        phases.append(coordinator.state)
        while let retry = lane.queuedRetry {
            await retry.value
            phases.append(coordinator.state)
        }

        XCTAssertEqual(phases.first, .reconcilingUpdate(.waitingToRetry))
        guard case .healthy = coordinator.state else {
            return XCTFail("Expected healthy state after retries, got \(coordinator.state)")
        }
        let calls = await app.calls
        XCTAssertEqual(calls, 3, "two timeouts, then one pass with nothing to change")
    }

    func testAFailedCheckIsTriedAgainLaterWithoutBeingAsked() async {
        let events = EventLog()
        let service = healthyService()
        let app = FlakyAppInspector(
            events: events,
            failures: 1,
            error: TestFailure.operational,
            value: canonical
        )
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: RecordingDaemonManager(events: events, inspections: [service])
        )
        let lane = makeLane(coordinator)

        await lane.reconcile(trigger: .applicationLaunch)
        guard case .blocked = coordinator.state else {
            return XCTFail("Expected blocked state, got \(coordinator.state)")
        }
        while let retry = lane.queuedRetry {
            await retry.value
        }

        guard case .healthy = coordinator.state else {
            return XCTFail("Expected healthy state after the later retry, got \(coordinator.state)")
        }
    }

    func testTimeoutsBeyondTheBudgetBlockWithAReadableDetailAndALog() async throws {
        let events = EventLog()
        let logURL = FileManager.default.temporaryDirectory
            .appending(path: "plug-tests-\(UUID().uuidString)/reconciliation.log")
        defer { try? FileManager.default.removeItem(at: logURL.deletingLastPathComponent()) }
        let app = FailingAppInspector(events: events, error: ProcessRunnerError.timedOut)
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: RecordingDaemonManager(events: events),
            logURL: logURL,
            retryDelay: .zero,
            transientRetryLimit: 2,
            logWriter: ReconciliationLog.append
        )
        let lane = makeLane(coordinator) { delay in
            // Only the follow-ups to a timeout are due at once.
            if delay > .zero { try? await Task.sleep(for: delay) }
        }

        await lane.reconcile(trigger: .applicationLaunch)
        while case .reconcilingUpdate = coordinator.state, let retry = lane.queuedRetry {
            await retry.value
        }

        guard case let .blocked(failure) = coordinator.state else {
            return XCTFail("Expected blocked state, got \(coordinator.state)")
        }
        XCTAssertEqual(failure.logURL, logURL)
        XCTAssertEqual(failure.detail, "Plug is taking too long to check itself. Try again in a minute.")
        XCTAssertFalse(failure.detail.contains("timedOut"), "raw case name must not reach the panel")
        let calls = await app.calls
        XCTAssertEqual(calls, 3)
        let log = try String(contentsOf: logURL, encoding: .utf8)
        XCTAssertTrue(log.contains("timed out (attempt 1 of 2)"), log)
        XCTAssertTrue(log.contains("giving up"), log)

        // Try Again starts the budget over instead of failing on the first
        // timeout because the old count is still standing.
        await lane.reconcile(trigger: .retry)
        XCTAssertEqual(coordinator.state, .reconcilingUpdate(.waitingToRetry))
        while case .reconcilingUpdate = coordinator.state, let retry = lane.queuedRetry {
            await retry.value
        }
    }

    /// Turned off by its owner, Plug stays off: no launch, wake or retry
    /// starts the service again or changes anything on the way.
    func testTheOffSwitchKeepsEveryReconcileFromStartingTheService() async throws {
        let events = EventLog()
        let home = makeTestHome()
        let marker = ServiceDisabledMarker(home: home)
        try marker.set()
        let coordinator = makeCoordinator(
            serviceDisabled: marker,
            appInspector: RecordingAppInspector(events: events, values: [canonical]),
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: RecordingDaemonManager(events: events, inspections: [healthyService()])
        )

        for trigger in [ReconciliationTrigger.applicationLaunch, .retry, .automaticRetry, .laterRetry] {
            await coordinator.reconcile(trigger: trigger)
        }

        let eventValues = await events.values
        XCTAssertEqual(eventValues, [])
        XCTAssertEqual(coordinator.state, .reconcilingUpdate(.inspecting))
    }

    /// A retry queued before the owner turned Plug off would start the
    /// service again a moment after it stopped.
    func testStoppingDropsAQueuedRetry() async throws {
        let events = EventLog()
        let app = FailingAppInspector(events: events, error: ProcessRunnerError.timedOut)
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: RecordingDaemonManager(events: events),
            retryDelay: .seconds(30)
        )
        let lane = makeLane(coordinator) { try? await Task.sleep(for: $0) }

        await lane.reconcile(trigger: .applicationLaunch)
        let retry = try XCTUnwrap(lane.queuedRetry, "a timeout queues a retry")
        _ = try await lane.setServiceEnabled(false) {}
        await retry.value

        XCTAssertNil(lane.queuedRetry)
        let calls = await app.calls
        XCTAssertEqual(calls, 1, "the queued retry ran after the stop")
        let eventValues = await events.values
        XCTAssertEqual(eventValues.last, "daemon.stop")
    }

    /// Plug's own retry is an installation change like any other, so a
    /// Restart pressed during one waits for it instead of running alongside.
    func testRestartWaitsForPlugsOwnRetry() async throws {
        let events = EventLog()
        let gate = AsyncGate()
        let app = FlakyAppInspector(
            events: events,
            failures: 1,
            error: ProcessRunnerError.timedOut,
            value: canonical,
            gate: gate
        )
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: RecordingDaemonManager(events: events, inspections: [healthyService()])
        )
        let lane = makeLane(coordinator)

        await lane.reconcile(trigger: .applicationLaunch)
        await gate.waitUntilEntered()
        let restart = Task { await lane.restart { _ in } }
        try await Task.sleep(for: .milliseconds(50))
        let during = await events.values
        XCTAssertFalse(during.contains("daemon.restart"), "restarted while the retry was still running")
        await gate.release()
        let accepted = await restart.value

        XCTAssertTrue(accepted)
        let eventValues = await events.values
        XCTAssertEqual(eventValues.last, "daemon.restart")
    }

    func testOperationalFailureDetailUsesTheErrorDescription() async {
        let events = EventLog()
        let coordinator = makeCoordinator(
            appInspector: FailingAppInspector(
                events: events,
                error: DescribedFailure()
            ),
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: RecordingDaemonManager(events: events)
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .blocked(failure) = coordinator.state else {
            return XCTFail("Expected blocked state, got \(coordinator.state)")
        }
        XCTAssertEqual(failure.detail, DescribedFailure().errorDescription)
    }

    func testBlockedStateDoesNotSelfRetryUntilExplicitRetry() async {
        let events = EventLog()
        let app = FailingAppInspector(events: events, error: TestFailure.operational)
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: RecordingDaemonManager(events: events)
        )

        await coordinator.reconcile(trigger: .applicationLaunch)
        await coordinator.reconcile(trigger: .applicationLaunch)
        let callsBeforeRetry = await app.calls
        XCTAssertEqual(callsBeforeRetry, 1)
        guard case .blocked = coordinator.state else {
            return XCTFail("Expected blocked state, got \(coordinator.state)")
        }

        await coordinator.reconcile(trigger: .retry)
        let callsAfterRetry = await app.calls
        XCTAssertEqual(callsAfterRetry, 2)
    }

    func testUnrelatedShellFileBecomesRepairableDriftWithoutMutation() async {
        let events = EventLog()
        let unrelated = URL(fileURLWithPath: "/Users/me/.local/bin/plug")
        let app = RecordingAppInspector(events: events, values: [canonical])
        let legacy = RecordingLegacyMigrator(
            events: events,
            values: [LegacyInstallSnapshot(
                formulaInstalled: false,
                cargoBinary: nil,
                shellLink: .unrelated(unrelated),
                recognizedPaths: [],
                unknownPaths: [unrelated]
            )]
        )
        let daemon = RecordingDaemonManager(events: events)
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: legacy,
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: daemon
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .repairableDrift(drift) = coordinator.state else {
            return XCTFail("Expected repairable drift, got \(coordinator.state)")
        }
        XCTAssertTrue(drift.detail.contains(unrelated.path))
        let eventValues = await events.values
        XCTAssertFalse(eventValues.contains("legacy.repairShell"))
        XCTAssertFalse(eventValues.contains("daemon.inspect"))
    }

    func testFinalDisagreementNeverReportsHealthy() async {
        // A client repair makes this pass change something, so the final
        // inspection runs; a pass that changes nothing skips it.
        let events = EventLog()
        let current = healthyService()
        let staleRecord = self.staleRecord()
        let stale = DaemonServiceSnapshot(
            ownership: .appManagedStale(staleRecord),
            daemonVersion: canonical.appVersion,
            daemonExecutable: canonical.executableURL
        )
        let app = RecordingAppInspector(events: events, values: [canonical, canonical])
        let legacy = RecordingLegacyMigrator(events: events, values: [emptyLegacy(), emptyLegacy()])
        let clients = RecordingClientRepairer(events: events, values: [true, false])
        let daemon = RecordingDaemonManager(
            events: events,
            inspections: [current, stale],
            handshakes: [handshake(version: canonical.appVersion)]
        )
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: legacy,
            clientRepairer: clients,
            daemonManager: daemon
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        if case .healthy = coordinator.state {
            XCTFail("Final launchd disagreement must not report healthy")
        }
    }

    func testCanonicalShellLinkInRecognizedPathsStillConvergesHealthy() async {
        // `LegacyInstallMigrator` keeps the repaired shell link in
        // `recognizedPaths` so legacy launchd jobs can be adopted. That link is
        // the canonical command, not a competing install.
        let events = EventLog()
        let shellLink = URL(fileURLWithPath: "/Users/me/.local/bin/plug")
        let legacySnapshot = LegacyInstallSnapshot(
            formulaInstalled: false,
            cargoBinary: nil,
            shellLink: .canonical(canonical.executableURL),
            recognizedPaths: [shellLink],
            unknownPaths: []
        )
        let service = healthyService()
        let app = RecordingAppInspector(events: events, values: [canonical, canonical])
        let legacy = RecordingLegacyMigrator(events: events, values: [legacySnapshot, legacySnapshot])
        let clients = RecordingClientRepairer(events: events, values: [false, false])
        let daemon = RecordingDaemonManager(
            events: events,
            inspections: [service, service],
            handshakes: [handshake(version: canonical.appVersion)]
        )
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: legacy,
            clientRepairer: clients,
            daemonManager: daemon
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .healthy(snapshot) = coordinator.state else {
            return XCTFail("Canonical shell link must not block convergence, got \(coordinator.state)")
        }
        XCTAssertTrue(snapshot.shadowInstalls.isEmpty)
        XCTAssertEqual(snapshot.shellLink, .canonical(canonical.executableURL))
    }

    func testRepairableShellLinkInRecognizedPathsRemainsShadowInstall() async {
        let events = EventLog()
        let log = LogLines()
        let shellLink = URL(fileURLWithPath: "/Users/me/.local/bin/plug")
        let cargo = URL(fileURLWithPath: "/Users/me/.cargo/bin/plug")
        let legacySnapshot = LegacyInstallSnapshot(
            formulaInstalled: false,
            cargoBinary: nil,
            shellLink: .repairable(cargo),
            recognizedPaths: [shellLink],
            unknownPaths: []
        )
        let service = healthyService()
        let app = RecordingAppInspector(events: events, values: [canonical, canonical])
        let legacy = RecordingLegacyMigrator(events: events, values: [legacySnapshot, legacySnapshot])
        let clients = RecordingClientRepairer(events: events, values: [false, false])
        let daemon = RecordingDaemonManager(
            events: events,
            inspections: [service, service],
            handshakes: [handshake(version: canonical.appVersion)]
        )
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: legacy,
            clientRepairer: clients,
            daemonManager: daemon,
            logWriter: { _, line in log.lines.append(line) }
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .repairableDrift(drift) = coordinator.state else {
            return XCTFail("Unrepaired shell link must not report healthy, got \(coordinator.state)")
        }
        // The person reads one plain sentence; the path goes to the log.
        XCTAssertEqual(drift.detail, "Plug's parts are out of step with each other. Repair puts them back in line.")
        XCTAssertTrue(log.text.contains(shellLink.path), log.text)
    }

    func testFinalDisagreementLogNamesTheFailedCheck() async {
        // A client repair makes this pass change something, so the final
        // inspection runs; a pass that changes nothing skips it.
        let events = EventLog()
        let log = LogLines()
        let current = healthyService()
        let staleRecord = self.staleRecord()
        let stale = DaemonServiceSnapshot(
            ownership: .appManagedStale(staleRecord),
            daemonVersion: "0.0.1",
            daemonExecutable: canonical.executableURL
        )
        let app = RecordingAppInspector(events: events, values: [canonical, canonical])
        let legacy = RecordingLegacyMigrator(events: events, values: [emptyLegacy(), emptyLegacy()])
        let clients = RecordingClientRepairer(events: events, values: [true, false])
        let daemon = RecordingDaemonManager(
            events: events,
            inspections: [current, stale],
            handshakes: [handshake(version: canonical.appVersion)]
        )
        let coordinator = makeCoordinator(
            appInspector: app,
            legacyMigrator: legacy,
            clientRepairer: clients,
            daemonManager: daemon,
            logWriter: { _, line in log.lines.append(line) }
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .repairableDrift(drift) = coordinator.state else {
            return XCTFail("Expected repairable drift, got \(coordinator.state)")
        }
        // The person reads one plain sentence; the failed check goes to the log.
        XCTAssertEqual(drift.detail, "Plug's parts are out of step with each other. Repair puts them back in line.")
        XCTAssertTrue(log.text.contains("not owned by this app build"), log.text)
        XCTAssertTrue(log.text.contains("0.0.1"), log.text)
        XCTAssertFalse(log.text.contains("shell command"), log.text)
    }

    func testFinalHandshakeExecutableMismatchNeverReportsHealthy() async {
        // A client repair makes this pass change something, so the final
        // inspection runs; a pass that changes nothing skips it.
        let events = EventLog()
        let wrongExecutable = URL(fileURLWithPath: "/Applications/Other Plug.app/Contents/Resources/plug")
        let finalRecord = currentRecord()
        let finalService = DaemonServiceSnapshot(
            ownership: .appManagedCurrent(finalRecord),
            daemonVersion: canonical.appVersion,
            daemonExecutable: wrongExecutable
        )
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical, canonical]),
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [emptyLegacy(), emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [true, false]),
            daemonManager: RecordingDaemonManager(
                events: events,
                inspections: [healthyService(), finalService]
            )
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        if case .healthy = coordinator.state {
            XCTFail("Final handshake executable mismatch must not report healthy")
        }
    }

    func testFinalUnknownDaemonOwnershipBlocksInsteadOfReportingRepairableDrift() async {
        // A client repair makes this pass change something, so the final
        // inspection runs; a pass that changes nothing skips it.
        let events = EventLog()
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical, canonical]),
            legacyMigrator: RecordingLegacyMigrator(
                events: events,
                values: [emptyLegacy(), emptyLegacy()]
            ),
            clientRepairer: RecordingClientRepairer(events: events, values: [true, false]),
            daemonManager: RecordingDaemonManager(
                events: events,
                inspections: [
                    healthyService(),
                    DaemonServiceSnapshot(
                        ownership: .unknown([
                            LaunchdJobRecord(
                                label: "com.plug.daemon",
                                programURL: URL(fileURLWithPath: "/Applications/Other.app/plug"),
                                parentBundleIdentifier: "com.example.other",
                                parentBundleVersion: "1"
                            ),
                        ]),
                        daemonVersion: nil,
                        daemonExecutable: nil
                    ),
                ],
                handshakes: [handshake(version: canonical.appVersion)]
            )
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .blocked(failure) = coordinator.state else {
            return XCTFail("Unknown final ownership must block, got \(coordinator.state)")
        }
        XCTAssertEqual(failure.detail, "Plug could not confirm that the running copy belongs to this app.")
    }

    func testLaunchWithHomebrewDaemonOffersAdoptWithoutStoppingItOrUninstalling() async {
        let events = EventLog()
        let cellar = cellarJob()
        let leftover = leftoverService(cellar)
        let initialLegacy = LegacyInstallSnapshot(
            formulaInstalled: true,
            cargoBinary: nil,
            shellLink: .canonical(canonical.executableURL),
            recognizedPaths: [URL(fileURLWithPath: "/opt/homebrew/opt/plug/bin/plug")],
            unknownPaths: []
        )
        let daemon = RecordingDaemonManager(
            events: events,
            inspections: [leftover, leftover]
        )
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical]),
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [initialLegacy, emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: daemon
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .adoptionRequired(snapshot) = coordinator.state else {
            return XCTFail("Expected leftover Cellar adopt offer, got \(coordinator.state)")
        }
        XCTAssertEqual(snapshot.service.ownership, .recognizedLegacy([cellar]))
        let eventValues = await events.values
        XCTAssertFalse(eventValues.contains("daemon.bootOutLegacy"))
        XCTAssertFalse(eventValues.contains("legacy.removeFormula"))
        XCTAssertFalse(eventValues.contains("daemon.adopt"))
    }

    func testBrewBinLeftoverWithEmptyRecognizedPathsIsRecognizedLegacyAndOffersAdopt() async {
        let events = EventLog()
        let brewBin = leftoverJob(path: "/opt/homebrew/bin/plug")
        let leftover = leftoverService(brewBin)
        let initialLegacy = LegacyInstallSnapshot(
            formulaInstalled: true,
            cargoBinary: nil,
            shellLink: .canonical(canonical.executableURL),
            recognizedPaths: [],
            unknownPaths: []
        )
        let daemon = RecordingDaemonManager(
            events: events,
            inspections: [leftover, leftover]
        )
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical]),
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [initialLegacy, emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: daemon
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .adoptionRequired(snapshot) = coordinator.state else {
            return XCTFail("Expected leftover brew-bin adopt offer, got \(coordinator.state)")
        }
        XCTAssertEqual(snapshot.service.ownership, .recognizedLegacy([brewBin]))
        XCTAssertEqual(daemon.inspectedLegacyPaths.first, [])
        XCTAssertTrue(daemon.inspectedLegacyPaths.contains { $0.contains(brewBin.programURL!) })
    }

    func testUnknownTmpProgramOnPlugDaemonStaysUnknown() async {
        let events = EventLog()
        let unknown = leftoverJob(path: "/tmp/not-plug")
        let unknownService = DaemonServiceSnapshot(
            ownership: .unknown([unknown]),
            daemonVersion: nil,
            daemonExecutable: unknown.programURL
        )
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical]),
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: RecordingDaemonManager(events: events, inspections: [unknownService])
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .blocked(failure) = coordinator.state else {
            return XCTFail("Unknown leftover must stay blocked, got \(coordinator.state)")
        }
        XCTAssertEqual(failure.detail, "Plug could not confirm that the running copy belongs to this app.")
        let eventValues = await events.values
        XCTAssertFalse(eventValues.contains("daemon.adopt"))
        XCTAssertFalse(eventValues.contains("daemon.bootOutLegacy"))
    }

    func testFormulaAndCellarJobUninstallDoesNotLeaveLoadedCellarProgramAfterAdopt() async {
        let events = EventLog()
        let cellar = cellarJob()
        let daemon = CellarLeftoverDaemonManager(
            events: events,
            cellar: cellar,
            healthy: healthyService(),
            handshake: handshake(version: canonical.appVersion),
            appServiceEnabled: true
        )
        let initialLegacy = LegacyInstallSnapshot(
            formulaInstalled: true,
            cargoBinary: nil,
            shellLink: .canonical(canonical.executableURL),
            recognizedPaths: [URL(fileURLWithPath: "/opt/homebrew/opt/plug/bin/plug")],
            unknownPaths: []
        )
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical, canonical]),
            legacyMigrator: RecordingLegacyMigrator(
                events: events,
                values: [initialLegacy, emptyLegacy()]
            ),
            clientRepairer: RecordingClientRepairer(events: events, values: [false, false]),
            daemonManager: daemon
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .healthy(snapshot) = coordinator.state else {
            return XCTFail("Expected healthy after Cellar adopt replace, got \(coordinator.state)")
        }
        XCTAssertFalse(daemon.leftoverLoaded)
        XCTAssertNotEqual(snapshot.service.ownership, .recognizedLegacy([cellar]))
        if case let .appManagedCurrent(record) = snapshot.service.ownership {
            XCTAssertNotEqual(record.programURL, cellar.programURL)
        } else {
            XCTFail("Expected app-managed current service, got \(snapshot.service.ownership)")
        }
        let eventValues = await events.values
        XCTAssertLessThan(
            eventValues.firstIndex(of: "daemon.inspect")!,
            eventValues.firstIndex(of: "legacy.removeFormula")!
        )
        XCTAssertLessThan(
            eventValues.firstIndex(of: "daemon.bootOutLegacy")!,
            eventValues.firstIndex(of: "legacy.removeFormula")!
        )
        XCTAssertTrue(eventValues.contains("daemon.adopt"))
        XCTAssertTrue(daemon.inspectedLegacyPaths.contains { $0.contains(cellar.programURL!) })
    }

    func testFormulaUninstallUnloadingCellarJobAdoptsFromPreUninstallSnapshot() async {
        let events = EventLog()
        let cellar = cellarJob()
        let leftover = leftoverService(cellar)
        let unloaded = DaemonServiceSnapshot(
            ownership: .unmanaged,
            daemonVersion: nil,
            daemonExecutable: nil
        )
        let initialLegacy = LegacyInstallSnapshot(
            formulaInstalled: true,
            cargoBinary: nil,
            shellLink: .canonical(canonical.executableURL),
            recognizedPaths: [URL(fileURLWithPath: "/opt/homebrew/opt/plug/bin/plug")],
            unknownPaths: []
        )
        let daemon = RecordingDaemonManager(
            events: events,
            inspections: [leftover, unloaded, healthyService()],
            handshakes: [handshake(version: canonical.appVersion)],
            appServiceEnabled: true
        )
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical, canonical]),
            legacyMigrator: RecordingLegacyMigrator(
                events: events,
                values: [initialLegacy, emptyLegacy()]
            ),
            clientRepairer: RecordingClientRepairer(events: events, values: [false, false]),
            daemonManager: daemon
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .healthy(snapshot) = coordinator.state else {
            return XCTFail("Unloaded leftover must still adopt from the pre-uninstall snapshot, got \(coordinator.state)")
        }
        XCTAssertEqual(snapshot.service.ownership, healthyService().ownership)
        XCTAssertEqual(daemon.adoptedSnapshots.map(\.ownership), [.recognizedLegacy([cellar])])
        let eventValues = await events.values
        XCTAssertLessThan(
            eventValues.firstIndex(of: "daemon.inspect")!,
            eventValues.firstIndex(of: "legacy.removeFormula")!
        )
    }

    func testFormulaInstalledWithoutLaunchdJobWaitsForAdoptionBeforeUninstalling() async {
        let events = EventLog()
        let unmanaged = DaemonServiceSnapshot(
            ownership: .unmanaged,
            daemonVersion: nil,
            daemonExecutable: nil
        )
        let initialLegacy = LegacyInstallSnapshot(
            formulaInstalled: true,
            cargoBinary: nil,
            shellLink: .canonical(canonical.executableURL),
            recognizedPaths: [URL(fileURLWithPath: "/opt/homebrew/opt/plug/bin/plug")],
            unknownPaths: []
        )
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical]),
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [initialLegacy]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: RecordingDaemonManager(events: events, inspections: [unmanaged])
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .adoptionRequired(snapshot) = coordinator.state else {
            return XCTFail("Expected unmanaged adopt offer after formula-only uninstall, got \(coordinator.state)")
        }
        XCTAssertEqual(snapshot.service.ownership, .unmanaged)
        let eventValues = await events.values
        XCTAssertFalse(eventValues.contains("legacy.removeFormula"))
        XCTAssertFalse(eventValues.contains("daemon.bootOutLegacy"))
        XCTAssertFalse(eventValues.contains("daemon.adopt"))
    }

    func testHomebrewLegacyBootoutFailureStaysBlockedAndDoesNotUninstall() async {
        let events = EventLog()
        let cellar = cellarJob()
        let leftover = leftoverService(cellar)
        let initialLegacy = LegacyInstallSnapshot(
            formulaInstalled: true,
            cargoBinary: nil,
            shellLink: .canonical(canonical.executableURL),
            recognizedPaths: [URL(fileURLWithPath: "/opt/homebrew/opt/plug/bin/plug")],
            unknownPaths: []
        )
        let daemon = RecordingDaemonManager(
            events: events,
            inspections: [leftover],
            appServiceEnabled: true,
            bootOutError: DaemonServiceError.commandFailed("bootout denied")
        )
        let coordinator = makeCoordinator(
            appInspector: RecordingAppInspector(events: events, values: [canonical]),
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [initialLegacy]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: daemon
        )

        await coordinator.reconcile(trigger: .applicationLaunch)

        guard case let .blocked(failure) = coordinator.state else {
            return XCTFail("Bootout failure must stay blocked, got \(coordinator.state)")
        }
        XCTAssertTrue(failure.detail.contains("bootout denied"), failure.detail)
        let eventValues = await events.values
        XCTAssertTrue(eventValues.contains("daemon.bootOutLegacy"))
        XCTAssertFalse(eventValues.contains("legacy.removeFormula"))
    }

    func testOpenLogUsesBlockedFailureLogURL() async {
        let events = EventLog()
        let opened = OpenedURL()
        let logURL = URL(fileURLWithPath: "/tmp/plug-reconciliation.log")
        let coordinator = makeCoordinator(
            appInspector: FailingAppInspector(events: events, error: TestFailure.operational),
            legacyMigrator: RecordingLegacyMigrator(events: events, values: [emptyLegacy()]),
            clientRepairer: RecordingClientRepairer(events: events, values: [false]),
            daemonManager: RecordingDaemonManager(events: events),
            logURL: logURL,
            openURL: { url in opened.value = url }
        )

        await coordinator.reconcile(trigger: .applicationLaunch)
        coordinator.openLog()

        XCTAssertEqual(opened.value, logURL)
    }

    /// A coordinator over these fakes, with the service turned on, nothing
    /// opened and nothing logged unless a test asks.
    private func makeCoordinator(
        serviceDisabled: ServiceDisabledMarker? = nil,
        appInspector: any AppInstallationInspecting,
        legacyMigrator: any LegacyInstallMigrating,
        clientRepairer: any ClientRepairing,
        daemonManager: any DaemonServiceManaging,
        logURL: URL = InstallationCoordinator.defaultLogURL,
        openURL: @escaping (URL) -> Void = { _ in },
        retryDelay: Duration = .seconds(5),
        transientRetryLimit: Int = 6,
        logWriter: @escaping (URL, String) -> Void = { _, _ in }
    ) -> InstallationCoordinator {
        InstallationCoordinator(
            serviceDisabled: serviceDisabled ?? ServiceDisabledMarker(home: makeTestHome()),
            appInspector: appInspector,
            legacyMigrator: legacyMigrator,
            clientRepairer: clientRepairer,
            daemonManager: daemonManager,
            logURL: logURL,
            openURL: openURL,
            retryDelay: retryDelay,
            transientRetryLimit: transientRetryLimit,
            logWriter: logWriter
        )
    }

    /// What runs the coordinator's passes, with its retries due at once.
    private func makeLane(
        _ coordinator: InstallationCoordinator,
        sleep: @escaping @Sendable (Duration) async -> Void = { _ in }
    ) -> ReconciliationGate {
        ReconciliationGate(
            coordinator: coordinator, marker: ServiceDisabledMarker(home: makeTestHome()), sleep: sleep
        )
    }

    private func cellarJob() -> LaunchdJobRecord {
        leftoverJob(path: "/opt/homebrew/Cellar/plug/0.6.3/bin/plug")
    }

    private func leftoverJob(path: String) -> LaunchdJobRecord {
        LaunchdJobRecord(
            label: "com.plug.daemon",
            programURL: URL(fileURLWithPath: path),
            parentBundleIdentifier: nil,
            parentBundleVersion: nil
        )
    }

    private func leftoverService(_ record: LaunchdJobRecord) -> DaemonServiceSnapshot {
        DaemonServiceSnapshot(
            ownership: .recognizedLegacy([record]),
            daemonVersion: "0.6.3",
            daemonExecutable: record.programURL
        )
    }

    private func emptyLegacy() -> LegacyInstallSnapshot {
        LegacyInstallSnapshot(
            formulaInstalled: false,
            cargoBinary: nil,
            shellLink: .canonical(canonical.executableURL),
            recognizedPaths: [],
            unknownPaths: []
        )
    }

    /// The job of this app's own service, registered by this build.
    private func currentRecord() -> LaunchdJobRecord {
        LaunchdJobRecord(
            label: PlugPaths.daemonLabel,
            programURL: canonical.executableURL,
            parentBundleIdentifier: AppInstallationInspector.bundleIdentifier,
            parentBundleVersion: canonical.buildVersion
        )
    }

    /// The job of this app's own service, registered by an earlier build.
    private func staleRecord() -> LaunchdJobRecord {
        LaunchdJobRecord(
            label: PlugPaths.daemonLabel,
            programURL: canonical.executableURL,
            parentBundleIdentifier: AppInstallationInspector.bundleIdentifier,
            parentBundleVersion: "19"
        )
    }

    private func healthyService() -> DaemonServiceSnapshot {
        DaemonServiceSnapshot(
            ownership: .appManagedCurrent(currentRecord()),
            daemonVersion: canonical.appVersion,
            daemonExecutable: canonical.executableURL
        )
    }

    private func handshake(version: String, ownership: DaemonOwnership = .appManaged) -> OperatorHandshake {
        makeTestHandshake(version: version, executable: canonical.executableURL, ownership: ownership)
    }
}

/// What the coordinator wrote to its log, for tests that check the technical
/// detail stays there.
private final class LogLines {
    var lines: [String] = []
    var text: String { lines.joined(separator: "\n") }
}

private actor EventLog {
    private(set) var values: [String] = []

    func append(_ value: String) { values.append(value) }
}

private actor RecordingAppInspector: AppInstallationInspecting {
    private let events: EventLog
    private var values: [VerifiedAppInstallation]
    private(set) var calls = 0

    init(events: EventLog, values: [VerifiedAppInstallation]) {
        self.events = events
        self.values = values
    }

    func inspectCurrentApp() async throws -> VerifiedAppInstallation {
        await events.append("app.inspect")
        calls += 1
        return values.count > 1 ? values.removeFirst() : values[0]
    }
}

private actor BlockingAppInspector: AppInstallationInspecting {
    private let events: EventLog
    private let value: VerifiedAppInstallation
    private let gate: AsyncGate
    private(set) var calls = 0

    init(events: EventLog, value: VerifiedAppInstallation, gate: AsyncGate) {
        self.events = events
        self.value = value
        self.gate = gate
    }

    func inspectCurrentApp() async throws -> VerifiedAppInstallation {
        calls += 1
        await events.append("app.inspect")
        await gate.enter()
        return value
    }
}

private actor FailingAppInspector: AppInstallationInspecting {
    private let events: EventLog
    private let error: Error
    private(set) var calls = 0

    init(events: EventLog, error: Error) {
        self.events = events
        self.error = error
    }

    func inspectCurrentApp() async throws -> VerifiedAppInstallation {
        calls += 1
        await events.append("app.inspect")
        throw error
    }
}

private actor FlakyAppInspector: AppInstallationInspecting {
    private let events: EventLog
    private var failures: Int
    private let error: Error
    private let value: VerifiedAppInstallation
    /// Holds the first inspection that does not fail.
    private let gate: AsyncGate?
    private(set) var calls = 0

    init(events: EventLog, failures: Int, error: Error, value: VerifiedAppInstallation, gate: AsyncGate? = nil) {
        self.gate = gate
        self.events = events
        self.failures = failures
        self.error = error
        self.value = value
    }

    func inspectCurrentApp() async throws -> VerifiedAppInstallation {
        calls += 1
        await events.append("app.inspect")
        if failures > 0 {
            failures -= 1
            throw error
        }
        await gate?.enter()
        return value
    }
}

private actor RecordingLegacyMigrator: LegacyInstallMigrating {
    private let events: EventLog
    private var values: [LegacyInstallSnapshot]

    init(events: EventLog, values: [LegacyInstallSnapshot]) {
        self.events = events
        self.values = values
    }

    func inspect(canonical: VerifiedAppInstallation) async throws -> LegacyInstallSnapshot {
        await events.append("legacy.inspect")
        return values.count > 1 ? values.removeFirst() : values[0]
    }

    func removeRecognizedFormula(_ snapshot: LegacyInstallSnapshot) async throws {
        await events.append("legacy.removeFormula")
    }

    func repairShellLink(to executable: URL) async throws -> ShellLinkState {
        await events.append("legacy.repairShell")
        return .canonical(executable)
    }

    func removeVerifiedCargoBinary(
        _ snapshot: LegacyInstallSnapshot,
        proof: OwnDaemonProof
    ) async throws {
        await events.append("legacy.removeCargo")
    }
}

private actor RecordingClientRepairer: ClientRepairing {
    private let events: EventLog
    private var values: [Bool]

    init(events: EventLog, values: [Bool]) {
        self.events = events
        self.values = values
    }

    func inspect(canonicalExecutable: URL) async throws -> Bool {
        await events.append("clients.inspect")
        return values.count > 1 ? values.removeFirst() : values[0]
    }

    func repairAll(canonicalExecutable: URL) async throws {
        await events.append("clients.repair")
    }
}

@MainActor
private final class RecordingDaemonManager: DaemonServiceManaging {
    private let events: EventLog
    private var inspections: [DaemonServiceSnapshot]
    private var handshakes: [OperatorHandshake]
    let appServiceEnabled: Bool
    private let bootOutError: Error?
    private(set) var inspectedLegacyPaths: [Set<URL>] = []
    private(set) var adoptedSnapshots: [DaemonServiceSnapshot] = []

    init(
        events: EventLog,
        inspections: [DaemonServiceSnapshot] = [],
        handshakes: [OperatorHandshake] = [],
        appServiceEnabled: Bool = false,
        bootOutError: Error? = nil
    ) {
        self.events = events
        self.inspections = inspections
        self.handshakes = handshakes
        self.appServiceEnabled = appServiceEnabled
        self.bootOutError = bootOutError
    }

    func inspect(
        canonical: VerifiedAppInstallation,
        legacyPaths: Set<URL>
    ) async throws -> DaemonServiceSnapshot {
        await events.append("daemon.inspect")
        inspectedLegacyPaths.append(legacyPaths)
        if inspections.count > 1 { return inspections.removeFirst() }
        return inspections.first ?? DaemonServiceSnapshot(ownership: .unmanaged, daemonVersion: nil, daemonExecutable: nil)
    }

    func bootOutRecognizedLegacy(_ snapshot: DaemonServiceSnapshot) async throws {
        await events.append("daemon.bootOutLegacy")
        if let bootOutError { throw bootOutError }
    }

    func adopt(
        snapshot: DaemonServiceSnapshot,
        expectedVersion: String
    ) async throws -> OperatorHandshake {
        await events.append("daemon.adopt")
        adoptedSnapshots.append(snapshot)
        return handshakes.removeFirst()
    }

    func replaceStaleAppService(
        snapshot: DaemonServiceSnapshot,
        expectedVersion: String
    ) async throws -> OperatorHandshake {
        await events.append("daemon.replaceStale")
        return handshakes.removeFirst()
    }

    func ensureRunning(
        canonical: VerifiedAppInstallation,
        inspected: DaemonServiceSnapshot
    ) async throws -> OperatorHandshake {
        await events.append("daemon.ensureRunning")
        return handshakes.isEmpty
            ? makeTestHandshake(version: canonical.appVersion)
            : handshakes.removeFirst()
    }

    func restart() async throws {
        await events.append("daemon.restart")
    }

    func stop() async throws { await events.append("daemon.stop") }
}

@MainActor
private final class CellarLeftoverDaemonManager: DaemonServiceManaging {
    private let events: EventLog
    private let cellar: LaunchdJobRecord
    private let healthy: DaemonServiceSnapshot
    private let handshake: OperatorHandshake
    let appServiceEnabled: Bool
    private(set) var leftoverLoaded: Bool
    private(set) var adopted = false
    private(set) var inspectedLegacyPaths: [Set<URL>] = []
    private(set) var adoptedSnapshots: [DaemonServiceSnapshot] = []

    init(
        events: EventLog,
        cellar: LaunchdJobRecord,
        healthy: DaemonServiceSnapshot,
        handshake: OperatorHandshake,
        appServiceEnabled: Bool
    ) {
        self.events = events
        self.cellar = cellar
        self.healthy = healthy
        self.handshake = handshake
        self.appServiceEnabled = appServiceEnabled
        leftoverLoaded = true
    }

    func inspect(
        canonical: VerifiedAppInstallation,
        legacyPaths: Set<URL>
    ) async throws -> DaemonServiceSnapshot {
        await events.append("daemon.inspect")
        inspectedLegacyPaths.append(legacyPaths)
        if leftoverLoaded {
            return DaemonServiceSnapshot(
                ownership: .recognizedLegacy([cellar]),
                daemonVersion: "0.6.3",
                daemonExecutable: cellar.programURL
            )
        }
        if adopted {
            return healthy
        }
        return DaemonServiceSnapshot(ownership: .unmanaged, daemonVersion: nil, daemonExecutable: nil)
    }

    func bootOutRecognizedLegacy(_ snapshot: DaemonServiceSnapshot) async throws {
        await events.append("daemon.bootOutLegacy")
        leftoverLoaded = false
    }

    func adopt(
        snapshot: DaemonServiceSnapshot,
        expectedVersion: String
    ) async throws -> OperatorHandshake {
        await events.append("daemon.adopt")
        adoptedSnapshots.append(snapshot)
        leftoverLoaded = false
        adopted = true
        return handshake
    }

    func replaceStaleAppService(
        snapshot: DaemonServiceSnapshot,
        expectedVersion: String
    ) async throws -> OperatorHandshake {
        await events.append("daemon.replaceStale")
        return handshake
    }

    func ensureRunning(
        canonical: VerifiedAppInstallation,
        inspected: DaemonServiceSnapshot
    ) async throws -> OperatorHandshake {
        await events.append("daemon.ensureRunning")
        return handshake
    }

    func restart() async throws {
        await events.append("daemon.restart")
    }

    func stop() async throws { await events.append("daemon.stop") }
}

private actor AsyncGate {
    private var entered = false
    private var released = false
    private var enteredWaiters: [CheckedContinuation<Void, Never>] = []
    private var releaseWaiters: [CheckedContinuation<Void, Never>] = []

    func enter() async {
        entered = true
        enteredWaiters.forEach { $0.resume() }
        enteredWaiters.removeAll()
        if !released {
            await withCheckedContinuation { continuation in
                releaseWaiters.append(continuation)
            }
        }
    }

    func waitUntilEntered() async {
        if entered { return }
        await withCheckedContinuation { continuation in
            enteredWaiters.append(continuation)
        }
    }

    func release() {
        released = true
        releaseWaiters.forEach { $0.resume() }
        releaseWaiters.removeAll()
    }
}

private final class OpenedURL: @unchecked Sendable {
    var value: URL?
}

private struct DescribedFailure: LocalizedError {
    var errorDescription: String? { "The app bundle could not be read." }
}

private enum TestFailure: Error {
    case operational
}
