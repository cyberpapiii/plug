import AppKit
import SwiftUI

/// Xcode runs the unit tests inside Plug.app, and it sets
/// `XCTestConfigurationFilePath` in the environment of a test host (an Xcode
/// behavior). A host started that way must leave the owner's install alone:
/// it starts no updater, connects to no daemon and writes no marker.
enum TestHost {
    static let isActive = ProcessInfo.processInfo.environment["XCTestConfigurationFilePath"] != nil
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    var showWindow: (() -> Void)?

    func applicationDidFinishLaunching(_ notification: Notification) {
        guard !TestHost.isActive else { return }
        NSApp.setActivationPolicy(.accessory)
        // The daemon opens Plug hidden so no window comes up. A hidden app
        // cannot show its menu bar panel either, so it is hidden only until
        // it has finished opening.
        if NSApp.isHidden { NSApp.unhide(nil) }
        NotificationService.shared.install()
        UpdateService.shared.start()
        MenuBarPresence.standard.appDidOpen()
        installSnapshotHook()
    }

    /// A developer aid, off unless `defaults write com.cyberpapiii.plug
    /// snapshotDirectory <path>` names a folder. Posting the distributed
    /// notification `com.cyberpapiii.plug.snapshot` then makes Plug draw each
    /// of its own windows into a PNG there, so a screen can be reviewed
    /// without screen recording. Plug only ever draws its own views.
    private func installSnapshotHook() {
        guard UserDefaults.standard.string(forKey: "snapshotDirectory") != nil else { return }
        DistributedNotificationCenter.default().addObserver(
            forName: Notification.Name("com.cyberpapiii.plug.snapshot"), object: nil, queue: .main
        ) { _ in
            MainActor.assumeIsolated {
                guard let path = UserDefaults.standard.string(forKey: "snapshotDirectory") else { return }
                let directory = URL(fileURLWithPath: path, isDirectory: true)
                for (index, window) in NSApp.windows.filter(\.isVisible).enumerated() {
                    // The frame view, so the toolbar and sidebar are in the picture.
                    guard let view = window.contentView?.superview ?? window.contentView,
                          let bitmap = view.bitmapImageRepForCachingDisplay(in: view.bounds) else { continue }
                    view.cacheDisplay(in: view.bounds, to: bitmap)
                    let name = "window-\(index)-\(Int(view.bounds.width))x\(Int(view.bounds.height)).png"
                    try? bitmap.representation(using: .png, properties: [:])?
                        .write(to: directory.appending(path: name))
                }
            }
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }

    func applicationShouldHandleReopen(
        _ sender: NSApplication,
        hasVisibleWindows flag: Bool
    ) -> Bool {
        if !flag { showWindow?() }
        return true
    }
}

@main
struct PlugApplication: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @State private var model: AppModel
    @State private var router = Router()
    /// Lives as long as the app, so a checkup's answer survives the window
    /// closing, and macOS is asked about the login item once, not per window.
    @State private var settings = SettingsState()
    @Environment(\.openWindow) private var openWindow

    init() {
        let model = AppModel(home: .standard)
        model.snapshotDidLoad = { [weak model] snapshot in
            NotificationService.shared.observe(snapshot)
            guard let model else { return }
            IconStore.shared.observe(snapshot) { await model.origins(configsFor: $0) }
        }
        _model = State(initialValue: model)
    }

    var body: some Scene {
        // The menu bar panel is the app. It answers "is Plug working?" and
        // carries the fix for whatever it just said, so most visits never open
        // a window at all.
        MenuBarExtra {
            PlugPopover(model: model, run: runner.run)
        } label: {
            // The label is the one view that exists from launch, so the
            // runtime connection starts here rather than in a window that may
            // never be opened. Nothing in this scene reads the model's state:
            // a scene that did would be rebuilt on every refresh, and the
            // system redraws the whole menu bar item each time that happens.
            MenuBarStatus(model: model)
                .task {
                    guard !TestHost.isActive else { return }
                    appDelegate.showWindow = { runner.run(.openCurrentWindow) }
                    NotificationService.shared.perform = { runner.run($0) }
                    await model.start()
                }
        }
        .menuBarExtraStyle(.window)

        // The window is for the rare, deliberate work: adding a server,
        // auditing who is connected, reading history.
        Window("Plug", id: Self.windowID) {
            RootView(model: model, router: router, run: runner.run, settings: settings)
                .frame(minWidth: 860, minHeight: 520)
                .task {
                    guard !TestHost.isActive else { return }
                    await model.start()
                }
        }
        .defaultSize(width: 1000, height: 730)
        .windowResizability(.contentMinSize)
        .commands {
            CommandGroup(after: .appInfo) {
                Button("Check for Updates…") { runner.run(.checkForUpdates) }
            }
            // Settings is a section of the window, still on Command-comma.
            CommandGroup(replacing: .appSettings) {
                Button("Settings…") { runner.run(.openWindow(.settings)) }
                    .keyboardShortcut(",", modifiers: .command)
            }
            CommandGroup(replacing: .newItem) {
                // One sheet at a time: these wait while another is open.
                SheetCommand(
                    title: "Add Server…", shortcut: KeyboardShortcut("n", modifiers: .command),
                    model: model, router: router
                ) { runner.run(.present(.addServer)) }
                SheetCommand(title: "Add Client…", mutates: false, model: model, router: router) {
                    runner.run(.present(.addClient))
                }
                SheetCommand(
                    title: "Import Servers…", shortcut: KeyboardShortcut("i", modifiers: [.command, .shift]),
                    model: model, router: router
                ) { runner.run(.present(.importServers)) }
                SheetCommand(
                    title: "Watch a Tool…", shortcut: KeyboardShortcut("n", modifiers: [.command, .shift]),
                    model: model, router: router
                ) { runner.run(.present(.addWatch)) }
            }
            CommandGroup(replacing: .appTermination) {
                Button("Quit Plug") { runner.run(.quit) }
                    .keyboardShortcut("q", modifiers: .command)
            }
            CommandGroup(after: .sidebar) {
                ForEach(Array(AppSection.content.enumerated()), id: \.element) { index, section in
                    Button(section.rawValue) { runner.run(.openWindow(section)) }
                        .keyboardShortcut(KeyEquivalent(Character("\(index + 1)")), modifiers: .command)
                }
                Divider()
                // Plug refreshes itself, so a refresh button would be visual
                // weight for something the app already does. The shortcut
                // people reach for out of habit still works.
                Button("Refresh") { runner.run(.refresh) }
                    .keyboardShortcut("r", modifiers: .command)
            }
            CommandGroup(replacing: .help) {
                Button("How Plug Works") { runner.run(.present(.guide)) }
                Button("Run Checkup") { runner.run(.checkup) }
                Button("Show Logs in Finder") { runner.run(.openLogs) }
            }
        }
    }

    private static let windowID = "main"

    private var runner: PlugIntentRunner {
        PlugIntentRunner(
            model: model,
            router: router,
            showWindow: {
                openWindow(id: Self.windowID)
                NSApp.activate(ignoringOtherApps: true)
            },
            startCheckup: { [settings] in
                Task { await settings.runCheckup() }
            }
        )
    }
}

/// A menu command that opens a sheet. It reads the model and the router here,
/// in its own body, so a change to either redraws this one menu item and not
/// the whole scene.
private struct SheetCommand: View {
    let title: LocalizedStringKey
    var shortcut: KeyboardShortcut?
    /// Whether the command changes Plug's setup, which needs a ready runtime.
    var mutates = true
    let model: AppModel
    let router: Router
    let action: () -> Void

    var body: some View {
        Button(title, action: action)
            .keyboardShortcut(shortcut)
            .disabled((mutates && !model.canMutate) || router.sheet != nil)
    }
}

/// Reads what the menu bar icon shows out of the model. The model changes far
/// more often than the icon does, so the label below is compared before it is
/// rebuilt.
private struct MenuBarStatus: View {
    let model: AppModel

    var body: some View {
        MenuBarLabel(mark: model.menuBarMark, title: model.verdict.title)
            .equatable()
    }
}

/// The menu bar icon. Awake, it blinks now and then; while Plug is busy it
/// looks from side to side. With Reduce Motion on it holds still.
private struct MenuBarLabel: View, Equatable {
    private enum Motion { case still, blinking, looking }

    let mark: MenuBarMark
    /// What VoiceOver reads for the icon.
    let title: String
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var blinking = false
    @State private var gaze = 0

    nonisolated static func == (lhs: MenuBarLabel, rhs: MenuBarLabel) -> Bool {
        lhs.mark == rhs.mark && lhs.title == rhs.title
    }

    private var motion: Motion {
        guard mark.awake, !reduceMotion else { return .still }
        return mark.working ? .looking : .blinking
    }

    var body: some View {
        Image(nsImage: MenuBarIcon.image(for: mark, blinking: blinking, gaze: gaze))
            .task(id: motion) {
                blinking = false
                gaze = 0
                do {
                    switch motion {
                    case .still:
                        return
                    case .blinking:
                        while true {
                            try await Task.sleep(for: .seconds(.random(in: 6...14)))
                            blinking = true
                            try await Task.sleep(for: .seconds(0.13))
                            blinking = false
                        }
                    case .looking:
                        while true {
                            for side in [1, -1] {
                                gaze = side
                                try await Task.sleep(for: .seconds(0.8))
                            }
                        }
                    }
                } catch {
                    blinking = false
                    gaze = 0
                }
            }
            .accessibilityLabel("Plug: \(title)")
    }
}

/// Draws the menu bar icon: Plug's own mark, the plug with a face. A gap is
/// cut from it around the badge, the way the system's badged symbols are made.
enum MenuBarIcon {
    private struct Drawing: Hashable {
        let mark: MenuBarMark
        let blinking: Bool
        let gaze: Int
    }

    @MainActor private static var drawn: [Drawing: NSImage] = [:]

    @MainActor
    /// `gaze` is -1, 0 or 1: looking left, ahead, or right.
    static func image(for mark: MenuBarMark, blinking: Bool = false, gaze: Int = 0) -> NSImage {
        let drawing = Drawing(mark: mark, blinking: blinking, gaze: gaze)
        if let image = drawn[drawing] { return image }
        // A plain plug takes no more room than it needs.
        let size = NSSize(width: mark.badge == nil ? 18 : 27, height: 18)
        let rect = CGRect(origin: .zero, size: size)
        // The picture is drawn once, as finished bitmaps for ordinary and
        // Retina displays. An image that draws itself on demand is drawn
        // again whenever the menu bar asks for another display's scale, and
        // with two displays the menu bar keeps asking.
        let image = NSImage(size: size)
        for scale in 1...2 {
            guard let bitmap = NSBitmapImageRep(
                bitmapDataPlanes: nil,
                pixelsWide: Int(size.width) * scale, pixelsHigh: Int(size.height) * scale,
                bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
            ) else { continue }
            // Sized in points before drawing, so the drawing is scaled to fit.
            bitmap.size = size
            guard let graphics = NSGraphicsContext(bitmapImageRep: bitmap) else { continue }
            NSGraphicsContext.saveGraphicsState()
            NSGraphicsContext.current = graphics
            draw(mark, blinking: blinking, gaze: gaze, in: rect, context: graphics.cgContext)
            NSGraphicsContext.restoreGraphicsState()
            image.addRepresentation(bitmap)
        }
        // A template takes the menu bar's own colour, light or dark.
        image.isTemplate = true
        drawn[drawing] = image
        return image
    }

    /// The plug and its badge, drawn into the current graphics context.
    @MainActor
    private static func draw(
        _ mark: MenuBarMark, blinking: Bool, gaze: Int, in rect: CGRect, context: CGContext
    ) {
        // A badged plug sits at the left, so the badge clears its eyes. The
        // plug's prongs make it look smaller and further left than it is, so
        // it is drawn a touch large and a point to the right.
        let middle: CGFloat = mark.badge == nil ? rect.midX + 1 : 10
        drawPlug(
            awake: mark.awake, eyesOpen: mark.awake && !blinking, gaze: gaze,
            centre: CGPoint(x: middle, y: rect.midY), in: context
        )
        guard let name = mark.badge, let badge = symbol(name, points: 8.5, weight: .bold) else { return }
        let size = badge.size
        let origin = NSPoint(x: rect.width - 5.5 - size.width / 2, y: 5 - size.height / 2)
        context.setBlendMode(.destinationOut)
        context.fillEllipse(in: CGRect(origin: origin, size: size).insetBy(dx: -1.2, dy: -1.2))
        context.setBlendMode(.normal)
        badge.draw(at: origin, from: .zero, operation: .sourceOver, fraction: 1)
    }

    /// Awake the mark is solid; asleep it is an outline with its eyes shut.
    private static func drawPlug(
        awake: Bool, eyesOpen: Bool, gaze: Int, centre: CGPoint, in context: CGContext
    ) {
        let scale = 17 / PlugMark.height
        var placement = PlugMark.placement(centre: centre, scale: scale, yUp: true)
        func add(_ path: Path) {
            if let placed = path.cgPath.copy(using: &placement) { context.addPath(placed) }
        }
        context.setFillColor(.black)
        add(PlugMark.silhouette)
        context.fillPath()

        let line = 1.3 / scale
        context.setBlendMode(.destinationOut)
        if !awake {
            add(Path(
                roundedRect: PlugMark.body.insetBy(dx: line, dy: line),
                cornerRadius: PlugMark.bodyCorner - line
            ))
            context.fillPath()
            context.setBlendMode(.normal)
        }
        add(PlugMark.eyes(open: eyesOpen ? 1 : 0, gaze: CGFloat(gaze) * 5, lid: line))
        context.fillPath()
        context.setBlendMode(.normal)
    }

    private static func symbol(_ name: String, points: CGFloat, weight: NSFont.Weight) -> NSImage? {
        NSImage(systemSymbolName: name, accessibilityDescription: nil)?
            .withSymbolConfiguration(.init(pointSize: points, weight: weight))
    }
}
