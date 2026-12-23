import AppKit
import SwiftUI

extension AppSection {
    var icon: PlugIcon.Kind {
        switch self {
        case .servers: .servers
        case .clients: .clients
        case .events: .events
        case .activity: .activity
        case .settings: .settings
        }
    }

    var tint: Color {
        switch self {
        case .servers: TileColor.servers
        case .clients: TileColor.clients
        case .events: TileColor.events
        case .activity: TileColor.activity
        case .settings: TileColor.settings
        }
    }
}

/// A section in the sidebar: its tile and its name, and an orange dot on
/// the tile's corner when something in it needs the person, as Rex marks a
/// tab with news. The number is in the list's own header, not here.
private struct SidebarItem: View {
    let section: AppSection
    /// Rex sets the open place's name in bold, so where you are reads even
    /// when the list does not have the focus and its highlight is grey.
    let selected: Bool
    var needsYou = 0

    private static let dot: CGFloat = 8

    var body: some View {
        Label {
            Text(section.rawValue)
                .fontWeight(selected ? .semibold : .regular)
        } icon: {
            PlaceTile(section.icon, color: section.tint, size: Metric.rowGlyph)
                // The gap around the dot is cut out of the tile, so it is
                // right on any sidebar background.
                .mask {
                    Rectangle()
                        .overlay(alignment: .topTrailing) {
                            if needsYou > 0 {
                                Circle()
                                    .frame(width: Self.dot + 3, height: Self.dot + 3)
                                    .offset(x: 4, y: -4)
                                    .blendMode(.destinationOut)
                            }
                        }
                        .compositingGroup()
                }
                .overlay(alignment: .topTrailing) {
                    if needsYou > 0 {
                        Circle()
                            .fill(StatusColor.needsYou.gradient)
                            .frame(width: Self.dot, height: Self.dot)
                            .offset(x: 2.5, y: -2.5)
                            .transition(.scale.combined(with: .opacity))
                    }
                }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(needsYou > 0 ? "\(section.rawValue), \(needsYou) need you" : section.rawValue)
        .help(needsYou > 0 ? "\(section.rawValue): \(needsYou) need you" : "")
    }
}

/// The window, laid out the way a Mac window is: the sections down a sidebar,
/// and each section a list beside the row that is selected. Settings is the
/// last section, apart from the others, and still opens on Command-comma.
struct RootView: View {
    let model: AppModel
    @Bindable var router: Router
    let run: (PlugIntent) -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var search = ""
    let settings: SettingsState
    @AppStorage(RootView.guideSeenKey) private var guideSeen = false

    static let guideSeenKey = "guideSeen"

    @AppStorage("firstMoments") private var storedFirsts: String?
    @State private var firstMoment: FirstRunGuide.Step?
    /// Goes up each time something is added, so the character cheers.
    @State private var cheers = 0

    /// Whether the window is on screen, and whether the model was told so.
    @State private var windowSeen = false
    @State private var isWatching = false
    @State private var subtitle: String?

    var body: some View {
        // The sidebar always shows: it is four places and Plug, and the
        // window has room for it. Nothing can hide it, not even dragging
        // the divider.
        NavigationSplitView(columnVisibility: .constant(.all)) {
            List(selection: sidebarSelection) {
                ForEach(AppSection.content) { section in
                    SidebarItem(section: section, selected: router.section == section, needsYou: badge(for: section))
                        .tag(section)
                }
            }
            .safeAreaInset(edge: .top, spacing: 0) { sidebarTop }
            .navigationSplitViewColumnWidth(ColumnPin.sidebar)
            .toolbar(removing: .sidebarToggle)
        } content: {
            section
                .environment(\.splitPane, .list)
                .navigationSplitViewColumnWidth(ColumnPin.list)
                .navigationTitle(router.section.rawValue)
                .toolbar { titleItem }
                // The bar's own title keeps room for a second line it is not
                // showing. With the sidebar hidden that pushed the divider
                // between the columns out into the bar, away from the columns.
                .withoutBarTitle()
                .onPreferenceChange(PageSubtitleKey.self) { subtitle = $0 }
        } detail: {
            section
                .environment(\.splitPane, .detail)
                .toolbar {
                    // Back and Forward lead the page, as in Rex's settings.
                    // Before the flexible space, so they sit at the page's
                    // leading edge; the list's title owns the bar's navigation
                    // slot and draws its second line past its own width.
                    ToolbarItem(placement: .automatic) {
                        ControlGroup {
                            Button { router.goBack() } label: {
                                Label("Back", systemImage: "chevron.left")
                            }
                            .help("Back")
                            .keyboardShortcut("[", modifiers: .command)
                            .disabled(!router.canGoBack)
                            Button { router.goForward() } label: {
                                Label("Forward", systemImage: "chevron.right")
                            }
                            .help("Forward")
                            .keyboardShortcut("]", modifiers: .command)
                            .disabled(!router.canGoForward)
                        }
                        .controlGroupStyle(.navigation)
                    }
                    trailingSpace
                    // Settings has four pages and nothing to search.
                    if router.section != .settings {
                        searchItem
                    }
                }
            .topBanner(
                isShown: showsBanner,
                transition: reduceMotion ? .opacity : .move(edge: .top).combined(with: .opacity)
            ) {
                VerdictView(verdict: model.verdict, run: run)
                    .padding(.horizontal, Metric.roomy)
                    .padding(.vertical, Metric.snug)
            }
            .overlay(alignment: .bottom) {
                // Any verdict: a press that failed while Plug is unwell still
                // deserves its own sentence, and the verdict never says it.
                if let error = model.actions.actionError {
                    ErrorToast(error: error) { run(.dismissActionError) }
                        .id(error.id)
                        .transition(reduceMotion ? .opacity : .move(edge: .bottom).combined(with: .opacity))
                } else if let firstMoment, router.sheet == nil {
                    FirstMomentToast(step: firstMoment) { self.firstMoment = nil }
                        .id(firstMoment)
                        .transition(reduceMotion ? .opacity : .move(edge: .bottom).combined(with: .opacity))
                }
            }
            .animation(reduceMotion ? nil : .snappy(duration: 0.3), value: firstMoment)
            .animation(reduceMotion ? nil : .snappy(duration: 0.3), value: router.sheet)
            .animation(reduceMotion ? nil : .snappy(duration: 0.2), value: showsBanner)
            .animation(reduceMotion ? nil : .snappy(duration: 0.2), value: model.actions.actionError?.id)
        }
        .plainWindowBar()
        .onChange(of: router.section) {
            search = ""
        }
        .onChange(of: router.place) { old, new in router.didMove(from: old, to: new) }
        .background(ColumnPin())
        // The window shows one sheet at a time. Setting another replaces it.
        .sheet(item: $router.sheet) { sheet in
            switch sheet {
            case .guide:
                GuideView(model: model) { intent in
                    guideSeen = true
                    if let intent { run(intent) }
                    // An intent that opens a sheet has already replaced the guide.
                    if router.sheet == .guide { router.sheet = nil }
                }
            case .addServer:
                AddServerView(model: model, router: router)
            case .addClient:
                AddClientView(model: model)
            case .importServers:
                ImportServersView(model: model, router: router)
            case .addWatch:
                AddWatchView(model: model)
            case let .editServer(name):
                EditServerView(model: model, name: name)
            case let .renameServer(name):
                RenameServerView(model: model, router: router, server: name)
            case let .addAccount(server):
                AddAccountView(model: model, router: router, server: server)
            }
        }
        .onChange(of: router.sheet) { old, _ in
            // However the guide was closed, it has been seen.
            if old == .guide { guideSeen = true }
        }
        .onChange(of: guideOpensByItself, initial: true) {
            if guideOpensByItself, router.sheet == nil { router.sheet = .guide }
        }
        .onChange(of: firstsToLookAt, initial: true) { lookForFirsts() }
        .onChange(of: addedSoFar) { earlier, now in
            // The first look is not an addition.
            if let earlier, let now, now.grew(from: earlier) { cheers += 1 }
        }
        // The character also cheers the two other good moments the person
        // waits for: Plug back up after a restart, and a clean checkup.
        .onChange(of: model.situation.runtime) { earlier, now in
            if earlier == .restarting, now == .running { cheers += 1 }
        }
        .onChange(of: settings.checking) { wasChecking, checking in
            if wasChecking, !checking, settings.checkup?.troubled.isEmpty == true { cheers += 1 }
        }
        .task { await model.actions.loadConnectableApps() }
        .background(WindowSeenReader(seen: $windowSeen))
        .environment(\.windowSeen, windowSeen)
        .onChange(of: windowSeen) { watch(windowSeen) }
        .onDisappear { watch(false) }
    }

    /// Plug checks the daemon briskly only while this window can be read.
    /// Covered, minimized or on another desktop, it waits like a closed one.
    private func watch(_ now: Bool) {
        guard now != isWatching else { return }
        isWatching = now
        model.setWatching(now)
    }

    private var pageTitle: some View {
        PageTitle(title: router.section.rawValue, subtitle: subtitle)
    }

    /// The page's title, beside the sidebar button, with no glass behind it.
    @ToolbarContentBuilder private var titleItem: some ToolbarContent {
#if compiler(>=6.2)
        if #available(macOS 26.0, *) {
            ToolbarItem(placement: .navigation) { pageTitle }
                .sharedBackgroundVisibility(.hidden)
        } else if #available(macOS 15.0, *) {
            ToolbarItem(placement: .navigation) { pageTitle }
        }
#else
        if #available(macOS 15.0, *) {
            ToolbarItem(placement: .navigation) { pageTitle }
        }
#endif
    }

    /// Pushes search to the far end of the bar. A plain spacer in an item of
    /// its own is drawn as an empty piece of glass beside it.
    @ToolbarContentBuilder private var trailingSpace: some ToolbarContent {
#if compiler(>=6.2)
        if #available(macOS 26.0, *) {
            ToolbarSpacer(.flexible)
        } else {
            ToolbarItem { Spacer() }
        }
#else
        ToolbarItem { Spacer() }
#endif
    }

    /// The search control draws its own glass, so the bar's is turned off
    /// behind it.
    @ToolbarContentBuilder private var searchItem: some ToolbarContent {
#if compiler(>=6.2)
        if #available(macOS 26.0, *) {
            ToolbarItem(placement: .primaryAction) {
                SearchControl(text: $search, prompt: searchPrompt)
                    .disabled(nothingToSearch && search.isEmpty)
            }
            .sharedBackgroundVisibility(.hidden)
        } else {
            ToolbarItem(placement: .primaryAction) {
                SearchControl(text: $search, prompt: searchPrompt)
                    .disabled(nothingToSearch && search.isEmpty)
            }
        }
#else
        ToolbarItem(placement: .primaryAction) {
            SearchControl(text: $search, prompt: searchPrompt)
                .disabled(nothingToSearch && search.isEmpty)
        }
#endif
    }

    /// Plug itself at the top of the sidebar, as Rex puts its server at the
    /// top of its settings: the character, the name over the one line Plug
    /// says about itself. It is the way into Settings, and stays highlighted
    /// while Settings is open, so Plug is named once here and once on its
    /// page, never a third time in between.
    private var sidebarTop: some View {
        let verdict = model.verdict
        let selected = router.section == .settings
        return Button {
            if !selected { router.settingsPage = .general }
            router.section = .settings
        } label: {
            HStack(alignment: .center, spacing: Metric.snug) {
                PlugCharacter(mood: verdict.mood, cheers: cheers, mark: verdict.markColor)
                    .foregroundStyle(.tint)
                    .frame(width: 28, height: 28)
                VStack(alignment: .leading, spacing: 0) {
                    Text("Plug")
                        .fontWeight(.semibold)
                    Text(verdict.title)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Spacer(minLength: 0)
            }
        }
        .buttonStyle(SidebarHeadStyle(selected: selected))
        .help("Plug's status and settings (⌘,)")
        .accessibilityLabel("Plug, \(verdict.title)")
        .accessibilityHint("Opens Settings")
        .accessibilityAddTraits(selected ? .isSelected : [])
        // The highlight has the edges of the sidebar's own selection, and the
        // character lines up with the section tiles under it.
        .padding(.horizontal, 9)
        .padding(.bottom, Metric.tight)
    }

    /// The section in view. The window draws it in two columns, the rows in
    /// the middle one and the selected row in the last, and the section's
    /// views pick their half from the environment.
    @ViewBuilder private var section: some View {
        switch router.section {
        case .servers:
            ServersView(model: model, router: router, search: $search, run: run)
        case .clients:
            ClientsView(model: model, router: router, search: $search, run: run)
        case .events:
            EventsView(model: model, router: router, search: $search, run: run)
        case .activity:
            ActivityView(model: model, router: router, search: $search, run: run)
        case .settings:
            SettingsView(model: model, router: router, settings: settings, run: run)
        }
    }

    /// The banner keeps quiet while the page itself is saying the same thing:
    /// a page that is loading or unavailable shows the verdict, and an empty
    /// page already offers Add Server.
    private var showsBanner: Bool {
        if model.isLoadingInitialData || model.initialDataUnavailable { return false }
        let verdict = model.verdict
        if verdict.tone == .good || verdict.tone == .busy { return false }
        return verdict.primary?.intent != .present(.addServer)
    }

    /// The sidebar always has one section selected.
    /// Settings is opened from Plug at the top, so no row of the list is
    /// selected while it is open.
    private var sidebarSelection: Binding<AppSection?> {
        Binding(
            get: { router.section == .settings ? nil : router.section },
            set: { if let section = $0 { router.section = section } }
        )
    }

    /// A section with no rows has nothing to search, so its search is
    /// dimmed, as its filter is.
    private var nothingToSearch: Bool {
        switch router.section {
        case .servers: model.situation.servers.isEmpty
        case .events: (model.snapshot.events ?? []).isEmpty
        case .activity: model.activities.isEmpty
        case .clients, .settings: false
        }
    }

    /// The one number worth carrying in the sidebar: servers that need the
    /// owner. Zero shows nothing.
    private func badge(for section: AppSection) -> Int {
        section == .servers ? model.situation.troubledServers.count : 0
    }

    private var guideOpensByItself: Bool {
        FirstRunGuide.opensByItself(
            seen: guideSeen,
            loaded: !model.isLoadingInitialData && !model.initialDataUnavailable,
            serverCount: model.snapshot.configuredServers.count
        )
    }

    /// Where the setup is, once both halves of it have been read. Before
    /// that an empty list does not mean nothing is there.
    private var firstsToLookAt: FirstRunGuide? {
        model.hasLoadedSnapshot && model.actions.hasLoadedConnectableApps ? model.firstRunGuide : nil
    }

    /// What has been added, once both halves of the setup have been read.
    private var addedSoFar: SetupCount? {
        model.hasLoadedSnapshot && model.actions.hasLoadedConnectableApps ? model.setupCount : nil
    }

    private func lookForFirsts() {
        guard let guide = firstsToLookAt else { return }
        var firsts = FirstMoments(stored: storedFirsts)
        if let step = firsts.observe(guide) { firstMoment = step }
        if firsts.stored != storedFirsts { storedFirsts = firsts.stored }
    }

    /// Tools are searched from Servers, so its field says so.
    private var searchPrompt: String {
        switch router.section {
        case .servers: "Search servers and tools"
        case .clients: "Search clients"
        case .events: "Search events"
        case .activity: "Search activity"
        case .settings: "Search"
        }
    }
}

/// Search in the window's bar: a magnifying glass until it is pressed, then
/// a field, the way Finder shows it. It is one capsule that grows, inside a
/// slot of fixed width, so the bar itself never has to lay out again. It
/// folds away once it is empty and the click or the cursor goes elsewhere.
private struct SearchControl: View {
    @Binding var text: String
    let prompt: String
    @State private var open = false
    @State private var clicks = ClickAway()
    @FocusState private var focused: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private static let fieldWidth: CGFloat = 170
    private static let height: CGFloat = 36

    var body: some View {
        HStack(spacing: Metric.tight) {
            Button(action: show) {
                PlugIcon(.search)
                    .frame(width: open ? 18 : Self.height, height: Self.height)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .keyboardShortcut("f")
            .help("Search")
            .accessibilityLabel("Search")
            if open {
                TextField(prompt, text: $text)
                    .textFieldStyle(.plain)
                    .focused($focused)
                    .frame(width: Self.fieldWidth)
                    .onExitCommand(perform: close)
                    .transition(.opacity)
                Button(action: close) {
                    PlugIcon(.dismiss, size: 14)
                }
                .buttonStyle(.plain)
                .foregroundStyle(.secondary)
                .opacity(text.isEmpty ? 0 : 1)
                .help("Clear")
                .accessibilityLabel("Clear")
                .accessibilityHidden(text.isEmpty)
            }
        }
        .padding(.horizontal, open ? Metric.snug : 0)
        .frame(height: Self.height)
        .barCapsule()
        .background(ClickAwayAnchor(clicks: clicks))
        .frame(width: Self.fieldWidth + 80, alignment: .trailing)
        .onChange(of: open) {
            clicks.onOutside = open ? { leave() } : nil
        }
        .onChange(of: focused) { if !focused, text.isEmpty { fold() } }
        // A section change empties the search.
        .onChange(of: text) { if text.isEmpty, !focused { fold() } }
        .onDisappear { clicks.onOutside = nil }
    }

    private var motion: Animation? { reduceMotion ? nil : .snappy(duration: 0.28, extraBounce: 0.05) }

    private func show() {
        withAnimation(motion) { open = true }
        focused = true
    }

    private func fold() {
        withAnimation(motion) { open = false }
    }

    /// A click elsewhere: the cursor leaves, and an empty field folds.
    private func leave() {
        focused = false
        if text.isEmpty { fold() }
    }

    private func close() {
        text = ""
        focused = false
        fold()
    }
}

/// Watches for a click outside one view while it is asked to. A text field
/// on the Mac keeps the cursor when the click lands on something that takes
/// no keyboard, so nothing else says the person has moved on.
@MainActor
private final class ClickAway {
    weak var view: NSView?
    private var monitor: Any?

    var onOutside: (() -> Void)? {
        didSet {
            if let monitor { NSEvent.removeMonitor(monitor) }
            monitor = nil
            guard onOutside != nil else { return }
            monitor = NSEvent.addLocalMonitorForEvents(matching: .leftMouseDown) { [weak self] event in
                MainActor.assumeIsolated {
                    guard let self, let view = self.view, event.window == view.window else { return }
                    if !view.bounds.contains(view.convert(event.locationInWindow, from: nil)) {
                        self.onOutside?()
                    }
                }
                return event
            }
        }
    }
}

private struct ClickAwayAnchor: NSViewRepresentable {
    let clicks: ClickAway

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        clicks.view = view
        return view
    }

    func updateNSView(_ view: NSView, context: Context) {
        clicks.view = view
    }
}


/// Holds the sidebar and the list at one width each, as Rex holds its
/// sidebar: nothing to drag, nothing to fold away, and the page takes what
/// the window has left. SwiftUI's fixed widths alone did not hold: a drag on
/// a divider still folded the sidebar or pushed it past its width, and a
/// width saved by an older build won over the one asked for. So the split
/// view is told directly, and told again after every resize, since SwiftUI
/// sets its columns up afresh. A press on a divider is not passed on: with
/// the widths held, a drag there widened the whole window instead.
private struct ColumnPin: NSViewRepresentable {
    static let sidebar: CGFloat = 215
    static let list: CGFloat = Metric.listWidth

    func makeNSView(context: Context) -> ColumnPinView { ColumnPinView() }
    func updateNSView(_ view: ColumnPinView, context: Context) { view.pin() }
}

private final class ColumnPinView: NSView {
    private weak var split: NSSplitView?
    private var pressWatch: Any?
    /// How far either side of a divider a press is held back, about the
    /// reach AppKit gives a thin divider.
    private static let reach: CGFloat = 3

    override func hitTest(_ point: NSPoint) -> NSView? { nil }

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        super.viewWillMove(toWindow: newWindow)
        if newWindow == nil, let pressWatch {
            NSEvent.removeMonitor(pressWatch)
            self.pressWatch = nil
        }
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        guard window != nil else { return }
        // The split view finishes setting up after this view arrives.
        DispatchQueue.main.async { [weak self] in self?.pin() }
    }

    func pin() {
        guard let split = split ?? findSplit() else { return }
        if pressWatch == nil {
            pressWatch = NSEvent.addLocalMonitorForEvents(matching: .leftMouseDown) { [weak self] event in
                guard let self, self.isOnDivider(event) else { return event }
                return nil
            }
        }
        if self.split !== split {
            self.split = split
            NotificationCenter.default.addObserver(
                self, selector: #selector(splitResized),
                name: NSSplitView.didResizeSubviewsNotification, object: split
            )
        }
        hold(split)
    }

    @objc private func splitResized(_ note: Notification) {
        guard let split else { return }
        hold(split)
    }

    private func hold(_ split: NSSplitView) {
        guard let items = (split.delegate as? NSSplitViewController)?.splitViewItems,
              items.count == 3, items[0].behavior == .sidebar
        else { return }
        fix(items[0], at: ColumnPin.sidebar)
        fix(items[1], at: ColumnPin.list)
    }

    private func fix(_ item: NSSplitViewItem, at width: CGFloat) {
        item.canCollapse = false
        item.canCollapseFromWindowResize = false
        if item.minimumThickness != width { item.minimumThickness = width }
        if item.maximumThickness != width { item.maximumThickness = width }
        if item.isCollapsed { item.isCollapsed = false }
    }

    private func isOnDivider(_ event: NSEvent) -> Bool {
        guard let split, event.window === split.window else { return false }
        let point = split.convert(event.locationInWindow, from: nil)
        guard split.bounds.contains(point) else { return false }
        // Each column but the last ends at a divider. From macOS 26 the
        // sidebar floats over the list, whose frame starts under it, so the
        // edge is the column's own end, not the gap before the next one.
        return split.arrangedSubviews.dropLast().contains { pane in
            abs(point.x - pane.frame.maxX) <= Self.reach
        }
    }

    /// The window's split view: the one whose first column is a sidebar.
    private func findSplit() -> NSSplitView? {
        guard let content = window?.contentView else { return nil }
        var queue: [NSView] = [content]
        while !queue.isEmpty {
            let view = queue.removeFirst()
            if let split = view as? NSSplitView,
               let controller = split.delegate as? NSSplitViewController,
               controller.splitViewItems.first?.behavior == .sidebar {
                return split
            }
            queue.append(contentsOf: view.subviews)
        }
        return nil
    }
}

/// The page's title in the window's bar, with the count under it.
private struct PageTitle: View {
    let title: String
    let subtitle: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Text(title)
                .font(.headline)
            if let subtitle, !subtitle.isEmpty {
                Text(subtitle)
                    .font(.subheadline)
                    .foregroundStyle(.secondary)
            }
        }
        .lineLimit(1)
        .fixedSize()
        // In line with the rows of the list under it.
        .padding(.leading, Metric.snug + 2)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isHeader)
    }
}

private extension View {
    /// The bar's own glass, as a capsule.
    @ViewBuilder
    func barCapsule() -> some View {
#if compiler(>=6.2)
        if #available(macOS 26.0, *) {
            glassEffect(.regular.interactive(), in: .capsule)
        } else {
            background(.quaternary, in: Capsule())
        }
#else
        background(.quaternary, in: Capsule())
#endif
    }


    /// Takes the bar's own title away where Plug draws it. Before macOS 15
    /// the bar keeps its own.
    @ViewBuilder func withoutBarTitle() -> some View {
        if #available(macOS 15.0, *) {
            toolbar(removing: .title)
        } else {
            self
        }
    }

    /// No bar background behind the window's toolbar. With one, macOS fades
    /// a line in under each column's bar whenever the pointer is over it.
    @ViewBuilder
    func plainWindowBar() -> some View {
        if #available(macOS 15.0, *) {
            toolbarBackgroundVisibility(.hidden, for: .windowToolbar)
        } else {
            self
        }
    }

    /// The verdict banner above a section. On macOS 26 it is a safe area bar,
    /// so the toolbar's scroll edge effect carries on under it; before that it
    /// is an inset on the bar material with its own divider.
    @ViewBuilder
    func topBanner<Banner: View>(
        isShown: Bool,
        transition: AnyTransition,
        @ViewBuilder _ banner: () -> Banner
    ) -> some View {
#if compiler(>=6.2)
        if #available(macOS 26.0, *) {
            safeAreaBar(edge: .top, spacing: 0) {
                if isShown { banner().transition(transition) }
            }
        } else {
            legacyTopBanner(isShown: isShown, transition: transition, banner)
        }
#else
        legacyTopBanner(isShown: isShown, transition: transition, banner)
#endif
    }

    func legacyTopBanner<Banner: View>(
        isShown: Bool,
        transition: AnyTransition,
        @ViewBuilder _ banner: () -> Banner
    ) -> some View {
        safeAreaInset(edge: .top, spacing: 0) {
            if isShown {
                VStack(spacing: 0) {
                    banner()
                    Divider()
                }
                .background(.bar)
                .transition(transition)
            }
        }
    }
}

/// Plug at the top of the sidebar, drawn as a sidebar row: a quiet fill under
/// the pointer, and the sidebar's own grey selection while Settings is open.
private struct SidebarHeadStyle: ButtonStyle {
    let selected: Bool
    @State private var hovering = false

    func makeBody(configuration: Configuration) -> some View {
        let shape = RoundedRectangle(cornerRadius: Metric.smallCorner + 2, style: .continuous)
        configuration.label
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, 7)
            .padding(.vertical, Metric.tight)
            .background {
                if selected {
                    shape.fill(Color(nsColor: .unemphasizedSelectedContentBackgroundColor))
                } else {
                    shape.fill(Color.primary.opacity(configuration.isPressed ? 0.12 : (hovering ? 0.06 : 0)))
                }
            }
            .contentShape(shape)
            .onHover { hovering = $0 }
    }
}
