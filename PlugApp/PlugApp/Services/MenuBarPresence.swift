import Foundation
import PlugIPC

/// Whether Plug's menu bar icon comes back after something else closed the
/// app. The daemon does the reopening and reads one file to know whether it
/// may: `menu-bar-hidden` beside its socket means the owner wants the app
/// left closed.
struct MenuBarPresence {
    static let preferenceKey = "keepInMenuBar"
    static var standard: MenuBarPresence {
        MenuBarPresence(
            marker: PlugPaths.marker(PlugPaths.menuBarHiddenMarker),
            preferences: UserDefaults.standard
        )
    }

    let marker: URL
    let preferences: any PreferenceStore

    var keeps: Bool {
        get { preferences.object(forKey: Self.preferenceKey) as? Bool ?? true }
        nonmutating set {
            preferences.set(newValue, forKey: Self.preferenceKey)
            appDidOpen()
        }
    }

    func appDidOpen() {
        if keeps { try? FileManager.default.removeItem(at: marker) } else { hide() }
    }

    func ownerDidQuit() { hide() }

    private func hide() {
        try? FileManager.default.createDirectory(
            at: marker.deletingLastPathComponent(), withIntermediateDirectories: true
        )
        try? Data().write(to: marker, options: .atomic)
    }
}
