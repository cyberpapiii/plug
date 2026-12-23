import Foundation
import Observation

@MainActor
protocol InstallationCoordinating: AnyObject {
    var state: InstallationState { get }
    func reconcile(trigger: ReconciliationTrigger) async -> ReconciliationOutcome
    func restartService() async throws
    func stopService() async throws
    func openLog()
}

@MainActor
extension InstallationCoordinator: InstallationCoordinating {}

/// Everything that changes the installation or the daemon under the app:
/// reconciliation and its retries, a restart, and turning Plug on or off. One
/// runs at a time, and reads of the daemon wait while one is changing it.
@MainActor @Observable
final class ReconciliationGate {
    private let coordinator: any InstallationCoordinating
    private let marker: ServiceDisabledMarker
    private(set) var serviceEnabled: Bool
    private(set) var isChangingService = false
    private(set) var isRestartingService = false
    private var task: Task<Void, Never>?
    /// The pass the last one asked for, waiting for its time.
    private(set) var queuedRetry: Task<Void, Never>?
    private let sleep: @Sendable (Duration) async -> Void

    init(
        coordinator: any InstallationCoordinating,
        marker: ServiceDisabledMarker,
        sleep: @escaping @Sendable (Duration) async -> Void = { try? await Task.sleep(for: $0) }
    ) {
        self.sleep = sleep
        self.coordinator = coordinator
        self.marker = marker
        serviceEnabled = !marker.isSet
    }

    /// Read live rather than mirrored. A copy refreshed only when a
    /// reconciliation ends reports the state the app was in before the work
    /// started, which is how a repair in progress came to describe itself with
    /// the pre-repair situation.
    var state: InstallationState { coordinator.state }

    var isInFlight: Bool { task != nil }

    /// The installation is being looked at, not changed, so reading the
    /// daemon alongside is safe. A pass that follows a timeout looks first too.
    var isOnlyInspecting: Bool {
        switch state {
        case .reconcilingUpdate(.inspecting), .reconcilingUpdate(.waitingToRetry): true
        default: false
        }
    }

    var readsAllowed: Bool { serviceEnabled && !isChangingService && (!isInFlight || isOnlyInspecting) }

    /// A second caller waits for the operation running and does not start
    /// another.
    func reconcile(trigger: ReconciliationTrigger) async {
        guard serviceEnabled, !isChangingService else { return }
        if let task {
            await task.value
            return
        }
        await run { await $0.pass(trigger) }
    }

    func openLog() { coordinator.openLog() }

    /// Swaps the daemon for a fresh one. A failed restart is reported and
    /// then repaired by a retry. False means another operation prevented the
    /// restart.
    func restart(reporting failure: @escaping @MainActor (any Error) -> Void) async -> Bool {
        guard serviceEnabled, !isChangingService, !isRestartingService else { return false }
        isRestartingService = true
        defer { isRestartingService = false }
        await quiet()
        guard serviceEnabled, !isChangingService else { return false }
        await run { gate in
            do {
                try await gate.coordinator.restartService()
            } catch {
                failure(error)
                await gate.pass(.retry)
            }
        }
        return true
    }

    /// Turns Plug on or off once nothing else is changing it. `whenQuiet`
    /// runs first, for the caller's own reads to finish. Turning on is
    /// explicit consent to register the app's own daemon. False means no change.
    func setServiceEnabled(_ enabled: Bool, whenQuiet: () async -> Void) async throws -> Bool {
        guard enabled != serviceEnabled, !isChangingService else { return false }
        // Nothing else starts while this is set.
        isChangingService = true
        defer { isChangingService = false }
        await quiet()
        await whenQuiet()
        queuedRetry?.cancel()
        queuedRetry = nil
        if enabled {
            try marker.clear()
            serviceEnabled = true
            await pass(.explicitAdoption)
        } else {
            try marker.set()
            do { try await coordinator.stopService() } catch {
                try marker.clear()
                throw error
            }
            serviceEnabled = false
        }
        return true
    }

    /// Waits until nothing is running. An operation that waited along may
    /// have started first, so it looks again.
    private func quiet() async {
        while let task { await task.value }
    }

    /// Runs one operation as the only one. Call it with nothing running.
    private func run(_ operation: @escaping @MainActor (ReconciliationGate) async -> Void) async {
        // The operation clears its own slot in the turn it ends in, so nobody
        // finds a finished one there and waits on it for nothing.
        let task = Task { @MainActor [weak self] in
            guard let self else { return }
            await operation(self)
            self.task = nil
        }
        self.task = task
        await task.value
    }

    /// One pass, and the retry it asks for in place of any queued before it.
    private func pass(_ trigger: ReconciliationTrigger) async {
        let outcome = await coordinator.reconcile(trigger: trigger)
        guard outcome != .skipped else { return }
        queuedRetry?.cancel()
        queuedRetry = nil
        guard case let .again(trigger, delay) = outcome else { return }
        queuedRetry = Task { [weak self, sleep] in
            await sleep(delay)
            await self?.quiet()
            guard !Task.isCancelled else { return }
            await self?.reconcile(trigger: trigger)
        }
    }
}
