import Foundation
import Observation
import UserNotifications

/// What Settings knows about this Mac and the last checkup. It lives with the
/// window, not with a page, so the list of pages can say how each one stands
/// and a checkup's answer is still there after a look at another section.
@MainActor @Observable
final class SettingsState {
    /// The login item lives in macOS, not in this app's defaults, so the
    /// switch starts from what macOS last said and is read again on each
    /// visit. The first answer is read as the app opens, so the page never
    /// opens showing a guess.
    var loginItems = LoginItems.read()
    var notifications = SystemAllowance.notAsked
    /// Goes up when the login switch is used, so an answer asked for before
    /// then does not undo it.
    private(set) var loginItemEdits = 0
    var loginItemFailed = false
    /// macOS refused notifications when the switch asked. Kept here so the
    /// hint under the switch is still there on the next visit.
    var notificationsDenied = false

    var checkup: CheckupReport?
    var checking = false
    var checkupError: String?
    var configURL: URL?

    private let checkups: any CheckupRunning

    init(checkups: any CheckupRunning = CheckupService()) {
        self.checkups = checkups
    }

    /// Asks macOS where the login items and notifications stand. Each answer
    /// is a round trip to another process, so none of it waits on the main
    /// thread.
    func readSystem() async {
        let edits = loginItemEdits
        let items = await Task.detached(priority: .userInitiated) { LoginItems.read() }.value
        // The settings object cannot cross to the main actor; only what it
        // says does.
        let allowance = await withCheckedContinuation { done in
            UNUserNotificationCenter.current().getNotificationSettings {
                done.resume(returning: SystemAllowance($0.authorizationStatus))
            }
        }
        // Something newer has been asked for, and its answer is on the way.
        guard !Task.isCancelled else { return }
        if edits == loginItemEdits {
            if items != loginItems { loginItems = items }
            if items.opensAtLogin, loginItemFailed { loginItemFailed = false }
        }
        if allowance != notifications { notifications = allowance }
        if configURL == nil { configURL = await checkups.configPath() }
    }

    /// The switch only moves when macOS agrees. When it does not, the row
    /// under it says where to allow it; System Settings is not opened for the
    /// person.
    func setLoginItem(_ enabled: Bool) {
        do {
            try DaemonServiceManager.shared.setMainAppAtLogin(enabled)
            loginItems.opensAtLogin = enabled
            loginItemEdits += 1
            loginItemFailed = false
        } catch {
            loginItemFailed = true
        }
    }

    func runCheckup() async {
        guard !checking else { return }
        checking = true
        checkupError = nil
        do {
            let result = try await checkups.run()
            // A checkup that checked nothing did not run.
            if result.checks.isEmpty { throw PlugCommandError.unreadable }
            checkup = CheckupReport(result)
        } catch {
            checkup = nil
            checkupError = error.localizedDescription
        }
        checking = false
    }

    /// Where each permission Plug can use stands, or nil while Plug is not
    /// using it. The Permissions page draws these and the Settings list
    /// counts them, so the two cannot disagree. A permission someone turned
    /// off in System Settings always shows: macOS reports the login item as
    /// turned off only while it is not open at login, so "only while on"
    /// would never show it.
    func permissions(serviceEnabled: Bool, notify: Bool) -> Permissions {
        Permissions(
            background: serviceEnabled ? loginItems.background : nil,
            login: loginItems.login == .turnedOff || loginItems.opensAtLogin ? loginItems.login : nil,
            notifications: notifications == .turnedOff || notify ? notifications : nil
        )
    }

    /// How many of those someone turned off in System Settings.
    func permissionsTurnedOff(serviceEnabled: Bool, notify: Bool) -> Int {
        permissions(serviceEnabled: serviceEnabled, notify: notify).turnedOff
    }

    struct Permissions: Equatable {
        let background: SystemAllowance?
        let login: SystemAllowance?
        let notifications: SystemAllowance?

        var turnedOff: Int {
            [background, login, notifications].filter { $0 == .turnedOff }.count
        }
    }
}

/// A finished checkup with its rows already split into what needs a person
/// and what passed, so drawing the page does not sort them again.
struct CheckupReport {
    let checkup: Checkup
    /// Problems, then warnings.
    let troubled: [Check]
    let passed: [Check]

    init(_ checkup: Checkup) {
        let ordered = checkup.ordered
        self.checkup = checkup
        troubled = ordered.filter { $0.result != .pass }
        passed = ordered.filter { $0.result == .pass }
    }
}
