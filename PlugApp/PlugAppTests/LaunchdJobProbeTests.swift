import Foundation
import XCTest
@testable import Plug

final class LaunchdJobProbeTests: XCTestCase {
    private let record = LaunchdJobRecord(
        label: "local.plug.legacy",
        programURL: URL(fileURLWithPath: "/opt/homebrew/opt/plug/bin/plug"),
        parentBundleIdentifier: nil,
        parentBundleVersion: nil
    )

    func testReportsUnchangedWhenTheLabelStillNamesTheSameProgram() async throws {
        let runner = StubProcessRunner(
            result: ProcessResult(
                status: 0,
                stdout: Data("program = /opt/homebrew/opt/plug/bin/plug\nstate = running\n".utf8),
                stderr: Data()
            )
        )

        let outcome = try await LaunchdJobProbe(runner: runner, userID: 501).verify(record)

        XCTAssertEqual(outcome, .unchanged)
        let calls = await runner.arguments
        XCTAssertEqual(calls, [["print", "gui/501/local.plug.legacy"]])
    }

    func testReportsReplacedWhenTheLabelNowNamesADifferentProgram() async throws {
        let runner = StubProcessRunner(
            result: ProcessResult(
                status: 0,
                stdout: Data("program = /usr/local/bin/something-else\nstate = running\n".utf8),
                stderr: Data()
            )
        )

        let outcome = try await LaunchdJobProbe(runner: runner, userID: 501).verify(record)

        XCTAssertEqual(outcome, .replaced(URL(fileURLWithPath: "/usr/local/bin/something-else")))
    }

    /// A job that reports no program path cannot be matched against the record
    /// that authorized removing it, so it is not removed.
    func testReportsReplacedWhenTheProgramPathCannotBeRead() async throws {
        let runner = StubProcessRunner(
            result: ProcessResult(status: 0, stdout: Data("state = running\n".utf8), stderr: Data())
        )

        let outcome = try await LaunchdJobProbe(runner: runner, userID: 501).verify(record)

        XCTAssertEqual(outcome, .replaced(nil))
    }

    /// launchd names no program for a job SMAppService registered; the
    /// inspector filled it in on the record.
    func testAnAppServiceJobIsMatchedByWhatLaunchdSaysOfIt() async throws {
        let sample = try String(contentsOf: testDataURL("launchd/app_service_job.txt"), encoding: .utf8)
        let printed = LaunchdJobInspector.parseRecord(label: "com.plug.daemon", output: sample)
        XCTAssertNil(printed.programURL)
        let proved = LaunchdJobRecord(
            label: printed.label,
            programURL: URL(fileURLWithPath: "/Applications/Plug.app/Contents/Resources/plug"),
            parentBundleIdentifier: printed.parentBundleIdentifier,
            parentBundleVersion: printed.parentBundleVersion,
            programIdentifier: printed.programIdentifier,
            arguments: printed.arguments,
            managedBy: printed.managedBy
        )
        func outcome(_ output: String) async throws -> LaunchdJobProbe.Outcome {
            let runner = StubProcessRunner(result: ProcessResult(status: 0, stdout: Data(output.utf8), stderr: Data()))
            return try await LaunchdJobProbe(runner: runner, userID: 501).verify(proved)
        }

        let same = try await outcome(sample)
        XCTAssertEqual(same, .unchanged)
        let version = try XCTUnwrap(printed.parentBundleVersion)
        let newer = try await outcome(sample.replacingOccurrences(of: version, with: version + "1"))
        XCTAssertEqual(newer, .replaced(nil))
    }

    func testReportsVanishedWhenTheJobIsAlreadyGone() async throws {
        let runner = StubProcessRunner(
            result: ProcessResult(
                status: 113,
                stdout: Data(),
                stderr: Data("Could not find service".utf8)
            )
        )

        let outcome = try await LaunchdJobProbe(runner: runner, userID: 501).verify(record)

        XCTAssertEqual(outcome, .vanished)
    }

    func testRejectsARecordWithNoProgramEvidence() async {
        let runner = StubProcessRunner(
            result: ProcessResult(status: 0, stdout: Data(), stderr: Data())
        )
        let unproven = LaunchdJobRecord(
            label: "local.plug.legacy",
            programURL: nil,
            parentBundleIdentifier: nil,
            parentBundleVersion: nil
        )

        do {
            _ = try await LaunchdJobProbe(runner: runner, userID: 501).verify(unproven)
            XCTFail("Expected a failure")
        } catch {
            XCTAssertEqual(error as? DaemonServiceError, .invalidJobEvidence)
        }
        let calls = await runner.arguments
        XCTAssertTrue(calls.isEmpty)
    }
}
