import Foundation

struct AuthFlowService: Sendable {
    /// `plug auth login` blocks while the browser round-trips, and the CLI
    /// bounds that wait itself: the localhost callback expires after 120
    /// seconds. This cap sits above that, so it can only fire once the CLI has
    /// stopped honouring its own bound, and a wedged sign-in is torn down
    /// instead of holding a child process open for the life of the app.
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

    /// Forgets the stored account for one server. The daemon reloads it, so the
    /// server goes back to asking for a sign-in without anything being
    /// restarted by hand.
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
