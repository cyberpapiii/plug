import Foundation

struct AuthFlowService: Sendable {
    /// `plug auth login` bounds its own wait for the browser at 120 seconds. This
    /// cap sits above that, so it only ends a sign-in the CLI has stopped bounding.
    private static let timeout = Duration.seconds(180)

    private let plug: PlugCommand

    init(runner: any ProcessRunning = ProcessRunner(), executable: URL? = BundledPlug.executable) {
        plug = PlugCommand(runner: runner, executable: executable)
    }

    func signIn(server: String) async throws {
        try Self.check(
            await plug.run(["auth", "login", "--server", server], timeout: Self.timeout),
            failure: "Sign-in did not complete."
        )
    }

    /// The daemon reloads the server, so it goes back to asking for a sign-in
    /// without a restart.
    func signOut(server: String) async throws {
        try Self.check(
            await plug.run(["auth", "logout", "--server", server], timeout: Self.timeout),
            failure: "Signing out did not complete."
        )
    }

    /// Runs a client's own sign-in command. It goes through the owner's
    /// shell, since that is where the client's command is found.
    func signInClient(command: String) async throws {
        try Self.check(
            await plug.runner.run(
                executable: URL(fileURLWithPath: "/bin/zsh"),
                arguments: ["-lic", command],
                timeout: Self.timeout
            ),
            failure: "Sign-in did not complete."
        )
    }

    /// The CLI reports failures on standard error, but a few paths explain
    /// themselves on standard output and still exit non-zero, so read both
    /// before settling for the generic message.
    private static func check(_ result: ProcessResult, failure: String) throws {
        guard result.status != 0 else { return }
        throw result.failure(or: result.stdoutText.isEmpty ? failure : result.stdoutText)
    }
}
