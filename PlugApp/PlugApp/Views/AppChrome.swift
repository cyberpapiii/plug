import AppKit
import SwiftUI

/// Which column of the window a section is drawing. The window shows each
/// section twice, once per column, and the section's own views pick the half
/// that belongs there.
enum SplitPane {
    /// Not in the window's columns: rows and detail side by side.
    case whole
    case list
    case detail
}

extension EnvironmentValues {
    @Entry var splitPane: SplitPane = .whole
    /// False while the window is covered, minimized or on another desktop.
    @Entry var windowSeen = true
}

extension View {
    /// The count under a section's title, when there is room for it.
    func pageSubtitle(_ text: String?) -> some View {
        modifier(PageSubtitle(text: text))
    }

    /// Keep `selection` pointing at one of `ids` (defaulting to the first).
    /// Runs only in the list pane so split columns never compete, and yields
    /// one main-actor turn because NSTableView is still finishing its update.
    func keepSelectionVisible<ID: Equatable & Sendable>(
        in ids: [ID],
        selection: Binding<ID?>
    ) -> some View {
        modifier(KeepSelectionVisible(ids: ids, selection: selection))
    }
}

private struct KeepSelectionVisible<ID: Equatable & Sendable>: ViewModifier {
    let ids: [ID]
    @Binding var selection: ID?
    @Environment(\.splitPane) private var pane

    func body(content: Content) -> some View {
        content.onChange(of: ids, initial: true) { _, latest in
            guard pane != .detail else { return }
            if let current = selection, latest.contains(current) { return }
            Task { @MainActor in
                await Task.yield()
                selection = latest.first
            }
        }
    }
}

private struct PageSubtitle: ViewModifier {
    let text: String?

    func body(content: Content) -> some View {
        content
            .navigationSubtitle(text ?? "")
            .preference(key: PageSubtitleKey.self, value: text)
    }
}

/// The count under a section's title, handed up to the window, which draws
/// the title in its bar itself.
struct PageSubtitleKey: PreferenceKey {
    static let defaultValue: String? = nil
    static func reduce(value: inout String?, nextValue: () -> String?) {
        value = value ?? nextValue()
    }
}

/// A section's rows and the selected row in full. Every section is laid out
/// by this one view. In the window the rows go in the middle column and the
/// detail in the last, so the system draws the bars and the dividers the way
/// it does in Mail.
struct ListDetail<Rows: View, Detail: View>: View {
    @ViewBuilder var rows: Rows
    @ViewBuilder var detail: Detail
    @Environment(\.splitPane) private var pane

    var body: some View {
        switch pane {
        case .list:
            rows
        case .detail:
            detail
        case .whole:
            HStack(spacing: 0) {
                rows
                    .listStyle(.inset)
                    .frame(width: Metric.listWidth)
                Divider()
                detail
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
    }
}

/// The name of a group of rows in a section's list. It is a row of its own
/// and scrolls with the rest: a pinned header draws a line across the column
/// under the bar, and the bar should read as one piece.
struct ListGroupHeader: View {
    let title: String

    init(_ title: String) { self.title = title }

    var body: some View {
        Text(title)
            .font(PanelType.small.weight(.semibold))
            .foregroundStyle(.secondary)
            .padding(.top, Metric.snug)
            .selectionDisabled()
            .listRowSeparator(.hidden)
            .accessibilityAddTraits(.isHeader)
    }
}

/// Something that fills a section instead of its rows: a wait, an empty
/// state, a failure. It belongs to the detail column, and the list column
/// stays empty beside it.
struct PagePane<Content: View>: View {
    @ViewBuilder var content: Content
    @Environment(\.splitPane) private var pane

    var body: some View {
        if pane == .list {
            Color.clear
        } else {
            content
        }
    }
}

/// A search that matched nothing. It is the list that came up empty, so the
/// list column says so.
struct NoSearchResults: View {
    let text: String
    @Environment(\.splitPane) private var pane

    var body: some View {
        if pane == .detail {
            Color.clear
        } else {
            ContentUnavailableView.search(text: text)
        }
    }
}

/// The right side of a section: one grouped form, the system's own look for
/// "everything about this one thing".
struct DetailForm<Content: View>: View {
    @ViewBuilder var content: Content

    var body: some View {
        Form { content }
            .formStyle(.grouped)
            // Every button on a page is a capsule, as in Rex.
            .buttonBorderShape(.capsule)
            .frame(maxWidth: Metric.detailMaxWidth)
            .frame(maxWidth: .infinity)
    }
}

/// The first row of every detail: a picture, the name, one line of status,
/// and the controls that act on the whole thing.
struct DetailHeader<Glyph: View, Controls: View>: View {
    let title: String
    var subtitle: String?
    @ViewBuilder var glyph: Glyph
    @ViewBuilder var controls: Controls
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        HStack(spacing: Metric.snug) {
            glyph
                .frame(width: Metric.glyphSlot, height: Metric.glyphSlot)
            VStack(alignment: .leading, spacing: Metric.hairline) {
                Text(title)
                    .font(.title3.weight(.semibold))
                    .lineLimit(3)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityAddTraits(.isHeader)
                    .textSelection(.enabled)
                    .help(title)
                if let subtitle {
                    Text(subtitle)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                        // A count or a state that changes rolls to its new
                        // value instead of swapping.
                        .contentTransition(reduceMotion ? .identity : .numericText())
                        .animation(reduceMotion ? nil : .snappy, value: subtitle)
                }
            }
            .layoutPriority(1)
            Spacer(minLength: Metric.tight)
            // The buttons keep their width; a long subtitle wraps instead.
            // Squeezed, Run Checkup came out as one letter.
            controls
                .fixedSize()
        }
        .padding(.vertical, Metric.hairline)
    }
}

/// The right side when no row is selected.
struct NoSelection: View {
    let item: String
    let icon: PlugIcon.Kind

    var body: some View {
        ContentUnavailableView {
            Label {
                Text("No \(item) Selected")
            } icon: {
                PlugIcon(icon, size: 44)
            }
        }
    }
}

/// A problem, said the same way everywhere: what happened, why, and what to
/// do. The window, the menu bar panel, and every sheet show this one view, so
/// trouble never looks like three different things.
struct ProblemNote: View {
    let title: String
    var reason: String?
    var advice: String?
    /// The one thing to press about it, under the words.
    var actionTitle: String?
    var action: (() -> Void)?
    var dismiss: (() -> Void)?
    /// Orange asks for something; red says something failed.
    var failed = false
    /// Off where the note already sits on a tinted surface.
    var washed = true

    private var tone: Color { failed ? StatusColor.stopped : StatusColor.needsYou }

    var body: some View {
        HStack(alignment: .top, spacing: Metric.snug) {
            PlugIcon(failed ? .stopped : .needsYou)
                .foregroundStyle(tone)
            VStack(alignment: .leading, spacing: Metric.hairline) {
                Text(title)
                    .font(.callout.weight(.medium))
                    .fixedSize(horizontal: false, vertical: true)
                if let reason, !reason.isEmpty, reason != title {
                    Text(reason)
                        .font(PanelType.small)
                        .foregroundStyle(.secondary)
                        .lineLimit(4)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
                if let advice, !advice.isEmpty {
                    Text(advice)
                        .font(PanelType.small)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if let actionTitle, let action {
                    Button(actionTitle, action: action)
                        .controlSize(.small)
                        .padding(.top, Metric.rowGap)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            if let dismiss {
                Button(action: dismiss) {
                    PlugIcon(.dismiss, size: 14)
                        .frame(width: 20, height: 20)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.borderless)
                .foregroundStyle(.secondary)
                .help("Dismiss")
                .accessibilityLabel("Dismiss")
            }
        }
        .padding(washed ? Metric.snug : 0)
        .background {
            if washed {
                RoundedRectangle(cornerRadius: Metric.corner, style: .continuous)
                    .fill(tone.opacity(StatusColor.wash))
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Problem. \(title) \(reason ?? "") \(advice ?? "")")
    }
}

extension ProblemNote {
    init(_ error: ActionError, washed: Bool = true, dismiss: (() -> Void)? = nil) {
        self.init(
            title: error.title, reason: error.message, advice: error.advice,
            dismiss: dismiss, failed: true, washed: washed
        )
    }

    /// A failure inside a sheet, where the sheet's title already says what
    /// was being done: the reason leads, and the next step follows.
    init(_ failure: SheetFailure) {
        self.init(title: failure.reason, advice: failure.advice, failed: true)
    }
}

/// A press that failed, floating over the window until it is dismissed.
/// Persistent trouble is the verdict's job; this is for one action.
struct ErrorToast: View {
    let error: ActionError
    let dismiss: () -> Void

    var body: some View {
        ProblemNote(error, washed: false, dismiss: dismiss)
            .frame(maxWidth: 460)
            .padding(.horizontal, Metric.regular)
            .padding(.vertical, Metric.snug)
            .nativeGlassSurface(tint: StatusColor.stopped.opacity(0.08))
            .padding(Metric.regular)
            // It appears away from where the person is working, so VoiceOver
            // says it as it comes, as the first-moment toast does.
            .task(id: error.id) {
                AccessibilityNotification.Announcement("\(error.title). \(error.message)").post()
            }
    }
}

/// A first, marked once: the character sparks and says what just became
/// true. It leaves by itself, or when clicked.
struct FirstMomentToast: View {
    let step: FirstRunGuide.Step
    let dismiss: () -> Void
    @State private var cheers = 0

    var body: some View {
        HStack(spacing: Metric.regular) {
            PlugCharacter(mood: .awake, cheers: cheers)
                .foregroundStyle(.tint)
                .frame(width: 40, height: 40)
            VStack(alignment: .leading, spacing: Metric.hairline) {
                Text(step.firstTitle).font(.callout.weight(.semibold))
                Text(step.firstDetail)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(.leading, Metric.regular)
        .padding(.trailing, Metric.roomy)
        // Room above for the sparks.
        .padding(.top, Metric.regular)
        .padding(.bottom, Metric.snug)
        .nativeGlassSurface(tint: Color.accentColor.opacity(0.08))
        .contentShape(Rectangle())
        .onTapGesture(perform: dismiss)
        .padding(Metric.regular)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isButton)
        .accessibilityHint("Dismiss")
        .task {
            AccessibilityNotification.Announcement("\(step.firstTitle). \(step.firstDetail)").post()
            try? await Task.sleep(for: .seconds(0.45))
            cheers += 1
            // The last of the three gets a second hop.
            if step == .activity {
                try? await Task.sleep(for: .seconds(0.75))
                cheers += 1
            }
            try? await Task.sleep(for: .seconds(7))
            if !Task.isCancelled { dismiss() }
        }
    }
}

extension NSPasteboard {
    /// Puts text on the clipboard, in place of what was there.
    static func copy(_ text: String) {
        general.clearContents()
        general.setString(text, forType: .string)
    }
}

extension View {
    /// The section's add button, beside search in the window's bar.
    func sectionAddButton(
        _ title: String, help: String, disabled: Bool = false, action: @escaping () -> Void
    ) -> some View {
        modifier(SectionAddButton(title: title, help: help, disabled: disabled, action: action))
    }
}

private struct SectionAddButton: ViewModifier {
    let title: String
    let help: String
    let disabled: Bool
    let action: () -> Void
    @Environment(\.splitPane) private var pane

    func body(content: Content) -> some View {
        content.toolbar {
            // The window draws a section once per column; the button sits
            // beside search. Above the list it did not fit once the sidebar
            // was hidden, and the bar moved it about.
            if pane != .list {
                ToolbarItem(placement: .primaryAction) {
                    Button(action: action) { Label(title, icon: .add) }
                        .help(help)
                        .disabled(disabled)
                }
            }
        }
    }
}

/// A page that is still loading: Plug's three parts as three dots, which
/// come back together into a face that thinks when it takes a while. The
/// words are for VoiceOver only.
struct LoadingPage: View {
    let message: String
    @State private var slow = false

    var body: some View {
        PagePane {
            PlugCharacter(mood: slow ? .thinking : .loading)
                .foregroundStyle(.secondary)
                .frame(width: 44, height: 44)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .accessibilityElement()
                .accessibilityLabel(message)
                .task {
                    try? await Task.sleep(for: .seconds(4))
                    if !Task.isCancelled { slow = true }
                }
        }
    }
}

/// What every section shows before it has rows: loading, Plug unreachable,
/// nothing there yet, or nothing matching the search, in that order.
struct SectionPage<Empty: View, NoMatches: View, Content: View>: View {
    let model: AppModel
    /// For VoiceOver while the first read is under way.
    let loading: String
    let isEmpty: Bool
    var hasNoMatches = false
    let run: (PlugIntent) -> Void
    @ViewBuilder let empty: () -> Empty
    @ViewBuilder let noMatches: () -> NoMatches
    @ViewBuilder let content: () -> Content

    var body: some View {
        if model.isLoadingInitialData {
            LoadingPage(message: loading)
        } else if model.initialDataUnavailable {
            UnavailablePage(verdict: model.verdict, run: run)
        } else if isEmpty {
            empty()
        } else if hasNoMatches {
            noMatches()
        } else {
            content()
        }
    }
}

extension SectionPage where NoMatches == NoSearchResults {
    /// A page whose only way to show no rows is a search that matched none.
    init(
        model: AppModel,
        loading: String,
        isEmpty: Bool,
        hasNoMatches: Bool = false,
        search: String,
        run: @escaping (PlugIntent) -> Void,
        @ViewBuilder empty: @escaping () -> Empty,
        @ViewBuilder content: @escaping () -> Content
    ) {
        self.init(
            model: model, loading: loading, isEmpty: isEmpty, hasNoMatches: hasNoMatches, run: run,
            empty: empty, noMatches: { NoSearchResults(text: search) }, content: content
        )
    }
}

/// A short wait beside a line of text: Plug's three dots.
struct WaitingDots: View {
    var body: some View {
        PlugCharacter(mood: .loading)
            .foregroundStyle(.secondary)
            .frame(width: 18, height: 18)
            .accessibilityHidden(true)
    }
}

/// The same wait inside a sheet, holding the height the content will take.
struct SheetLoading: View {
    let label: String
    var height: CGFloat = 160

    var body: some View {
        PlugCharacter(mood: .loading)
            .foregroundStyle(.secondary)
            .frame(width: 36, height: 36)
            .frame(maxWidth: .infinity, minHeight: height)
            .accessibilityElement()
            .accessibilityLabel(label)
    }
}

/// A page Plug cannot fill right now. It shows the verdict, so the page and
/// the banner never say two different things.
struct UnavailablePage: View {
    let verdict: Verdict
    let run: (PlugIntent) -> Void

    var body: some View {
        PagePane {
            ContentUnavailableView {
                PlugCharacterLabel(title: verdict.title, mood: verdict.mood)
            } description: {
                if let detail = verdict.detail {
                    Text(detail)
                }
            } actions: {
                if let primary = verdict.primary {
                    Button(primary.title) { run(primary.intent) }
                        .buttonStyle(.borderedProminent)
                }
                if let secondary = verdict.secondary {
                    Button(secondary.title) { run(secondary.intent) }
                }
            }
        }
    }
}

/// The empty state for a whole page: says what would be here and how to get
/// it. The character waits there, since an empty page is Plug's to explain.
struct EmptyPage: View {
    let title: String
    let message: String
    var mood = PlugMood.curious
    var actionTitle: String?
    var actionIntent: PlugIntent?
    /// A quieter second way out of an empty page, when there is more than one.
    var secondaryTitle: String?
    var secondaryIntent: PlugIntent?
    var run: (PlugIntent) -> Void = { _ in }

    var body: some View {
        PagePane {
            ContentUnavailableView {
                PlugCharacterLabel(title: title, mood: mood)
            } description: {
                Text(message)
            } actions: {
                if let actionTitle, let actionIntent {
                    Button(actionTitle) { run(actionIntent) }
                        .buttonStyle(.borderedProminent)
                }
                if let secondaryTitle, let secondaryIntent {
                    Button(secondaryTitle) { run(secondaryIntent) }
                }
            }
            .buttonBorderShape(.capsule)
        }
    }
}

/// Whether the window this sits in is on screen. Closed, covered, minimized
/// or on another desktop, it is not.
struct WindowSeenReader: NSViewRepresentable {
    @Binding var seen: Bool

    func makeNSView(context: Context) -> WindowSeenProbe {
        let probe = WindowSeenProbe()
        let seen = $seen
        probe.onSeen = { now in
            if seen.wrappedValue != now { seen.wrappedValue = now }
        }
        return probe
    }

    func updateNSView(_ probe: WindowSeenProbe, context: Context) {}
}

final class WindowSeenProbe: NSView {
    private lazy var watch = WindowSightWatch(view: self)
    var onSeen: ((Bool) -> Void)? {
        get { watch.onSeen }
        set { watch.onSeen = newValue }
    }

    override func hitTest(_ point: NSPoint) -> NSView? { nil }
    override var acceptsFirstResponder: Bool { false }

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        super.viewWillMove(toWindow: newWindow)
        watch.watch(newWindow)
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        watch.look()
    }
}

/// Tells `onSeen` whether a view's window is on screen, each time that may
/// have changed. The view calls `watch` as it moves to a window and `look`
/// once it is there.
@MainActor
final class WindowSightWatch: NSObject {
    var onSeen: ((Bool) -> Void)?
    private weak var view: NSView?

    init(view: NSView) {
        self.view = view
    }

    func watch(_ window: NSWindow?) {
        let centre = NotificationCenter.default
        centre.removeObserver(self, name: NSWindow.didChangeOcclusionStateNotification, object: nil)
        if let window {
            centre.addObserver(
                self, selector: #selector(look), name: NSWindow.didChangeOcclusionStateNotification, object: window
            )
        }
    }

    /// Closed, covered, minimized or on another desktop, the window is not
    /// on screen. Said a moment later, never in the middle of an update.
    @objc func look() {
        Task { @MainActor [weak self] in
            guard let self else { return }
            self.onSeen?(self.view?.window?.occlusionState.contains(.visible) ?? false)
        }
    }
}
