import SwiftUI

// MARK: - Tiles

/// A place in the app as a small coloured tile with Plug's own glyph on it in
/// white, the way the Mac's System Settings and Rex mark theirs. The colour
/// tells the places apart before the name is read, and each colour means one
/// place everywhere it appears.
struct PlaceTile: View {
    let kind: PlugIcon.Kind
    let color: Color
    var size: CGFloat = 20

    init(_ kind: PlugIcon.Kind, color: Color, size: CGFloat = 20) {
        self.kind = kind
        self.color = color
        self.size = size
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: size * 0.26, style: .continuous)
        PlugIcon(kind, size: size * 0.68)
            .foregroundStyle(.white)
            .frame(width: size, height: size)
            .background(color.gradient, in: shape)
            // A hairline of light along the edge, so a dark tile still reads
            // against a dark sidebar.
            .overlay(shape.strokeBorder(.white.opacity(0.16), lineWidth: 0.5))
            .accessibilityHidden(true)
    }
}

/// A state as a filled disc with a white glyph, the way Rex draws working,
/// blocked, error and done. Bolder than a stroked icon, so a state reads at a
/// glance beside a line of text, and never by colour alone: the glyph says it.
struct StatusDisc: View {
    let kind: PlugIcon.Kind
    let color: Color
    var size: CGFloat = Metric.rowGlyph

    init(_ kind: PlugIcon.Kind, color: Color, size: CGFloat = Metric.rowGlyph) {
        self.kind = kind
        self.color = color
        self.size = size
    }

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        PlugIcon(Self.inner(kind), size: size * 0.62)
            .foregroundStyle(.white)
            .frame(width: size, height: size)
            .background(color.gradient, in: Circle())
            .overlay(Circle().strokeBorder(.white.opacity(0.16), lineWidth: 0.5))
            // A state that changes gives a small pop, so the change is seen
            // without being read.
            .phaseAnimator([1.0, 1.18, 1.0], trigger: kind) { disc, scale in
                disc.scaleEffect(reduceMotion ? 1 : scale)
            } animation: { _ in .snappy(duration: 0.16) }
            .accessibilityHidden(true)
    }

    /// Plug's state icons carry their own ring. On a disc the ring is the
    /// disc, so the glyph inside is drawn without one.
    private static func inner(_ kind: PlugIcon.Kind) -> PlugIcon.Kind {
        switch kind {
        case .worked: .check
        case .stopped: .dismiss
        case .needsYou: .exclaim
        case .skipped: .dash
        default: kind
        }
    }
}

/// A button that takes something away, drawn as Rex draws Stop Server: red
/// words on a red wash, so it is plainly the one to think twice about.
struct DestructiveCapsuleStyle: ButtonStyle {
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .foregroundStyle(StatusColor.stopped)
            .padding(.horizontal, Metric.snug)
            // The height of every other button on a page.
            .frame(minHeight: 24)
            .background(
                StatusColor.stopped.opacity(configuration.isPressed ? 0.26 : 0.15),
                in: Capsule()
            )
            .opacity(isEnabled ? 1 : 0.5)
            .contentShape(Capsule())
    }
}

/// The colour of each place's tile. Blue is Plug's own, so it marks servers,
/// the thing Plug is for.
enum TileColor {
    static let servers = Color.blue
    static let clients = Color.indigo
    static let events = Color.red
    static let activity = Color.green
    static let settings = Color.gray
    static let permissions = Color.blue
    static let checkup = Color.teal
    static let advanced = Color.orange
}

/// A line saying that a change waits for Plug to start again, with the
/// button that does it. Shown wherever such a change is made.
struct RestartNote: View {
    let run: (PlugIntent) -> Void

    var body: some View {
        HStack(spacing: Metric.snug) {
            StatusDisc(.needsYou, color: StatusColor.needsYou, size: Metric.inlineGlyph)
            Text("Restart Plug to use your changes.")
            Spacer(minLength: Metric.tight)
            Button("Restart") { run(.restartService) }
                .fixedSize()
        }
    }
}

// MARK: - Metrics

/// One spacing scale for the whole app. Every gap in Plug is one of these.
enum Metric {
    static let hairline: CGFloat = 2
    static let rowGap: CGFloat = 4
    static let tight: CGFloat = 6
    static let snug: CGFloat = 10
    static let regular: CGFloat = 14
    static let roomy: CGFloat = 20
    static let corner: CGFloat = 10
    /// The hover field behind a quiet row.
    static let smallCorner: CGFloat = 7
    /// The one left edge every line of text in the menu bar panel shares.
    static let panelInset: CGFloat = tight + snug
    /// The picture at the start of a detail header, the size Rex gives its
    /// server at the top of its page.
    static let glyphSlot: CGFloat = 32
    /// The picture leading any row: a sidebar place, a server, a client, a
    /// call, a permission, a check. One size everywhere, as Rex keeps it, so
    /// the window's columns and cards line up.
    static let rowGlyph: CGFloat = 20
    /// A picture inside a line of words, and a small state mark at the end
    /// of a row.
    static let inlineGlyph: CGFloat = 16
    static let popoverWidth: CGFloat = 340
    /// The space between one group and the next in the menu bar panel.
    static let panelGap: CGFloat = 12
    /// A server's tile in the menu bar panel, and the gap between two.
    static let panelTile: CGFloat = 28
    static let panelTileGap: CGFloat = 8
    /// The list beside a detail, the same width in every section.
    static let listWidth: CGFloat = 270
    /// A detail reads best as a column, not stretched across a wide window.
    static let detailMaxWidth: CGFloat = 680
    static let sheetWidth: CGFloat = 520
}

// MARK: - Type

/// The three sizes of text in the menu bar panel. Nothing in it is smaller
/// than `small`.
enum PanelType {
    /// The one line Plug says.
    static let title = Font.system(size: 15, weight: .semibold)
    /// A name, or a line you can press.
    static let line = Font.system(size: 13)
    /// What explains the line above it, and counts.
    static let small = Font.system(size: 12)
    static let code = Font.system(size: 12, design: .monospaced)
}

// MARK: - Tone

/// The colours that say how something is. Every status colour in Plug is one
/// of these, and each means one thing. Blue is not a status: it is Plug
/// itself, and the one button to press.
enum StatusColor {
    static let working = Color.green
    /// Starting, or off.
    static let quiet = Color.secondary
    static let needsYou = Color.orange
    /// Stopped, or failed.
    static let stopped = Color.red
    /// How strong the wash is behind a card that reports trouble.
    static let wash = 0.11
}

extension Verdict {
    /// The colour of the mark beside Plug's character. The character itself
    /// stays Plug blue.
    var markColor: Color { tone == .blocked ? StatusColor.stopped : StatusColor.needsYou }
}

extension Verdict.Tone {
    var color: Color {
        switch self {
        case .good: StatusColor.working
        case .quiet, .busy: StatusColor.quiet
        case .attention: StatusColor.needsYou
        case .blocked: StatusColor.stopped
        }
    }
}

extension ServerHealth {
    var color: Color {
        switch self {
        case .working: StatusColor.working
        case .starting, .off: StatusColor.quiet
        case .signInNeeded, .notLoaded: StatusColor.needsYou
        case .down: StatusColor.stopped
        }
    }

    /// Motion means "wait, this is changing". A server that is simply up is
    /// not changing, and a whole column of pulsing dots read as unsettled.
    var pulses: Bool { isSettling }

    /// Shape, not just colour, carries the state.
    var icon: PlugIcon.Kind {
        switch self {
        case .working: .working
        case .starting: .starting
        case .signInNeeded: .signIn
        case .down: .stopped
        case .notLoaded: .needsYou
        case .off: .off
        }
    }
}

// MARK: - Small parts

/// A tool's name. `dimmed` is for a tool that is off. In the window it is set like any other name, so a long list
/// of tools reads as rows and not as a wall of boxes. The menu bar panel's
/// small lines box it in code type, where it sits among words.
struct ToolName: View {
    let name: String
    var failed = false
    var dimmed = false
    var boxed = false

    init(_ name: String, failed: Bool = false, dimmed: Bool = false, boxed: Bool = false) {
        self.name = name
        self.failed = failed
        self.dimmed = dimmed
        self.boxed = boxed
    }

    var body: some View {
        let text = Text(name)
            .foregroundStyle(failed ? AnyShapeStyle(StatusColor.stopped) : AnyShapeStyle(dimmed ? .secondary : .primary))
            .lineLimit(1)
            .truncationMode(.middle)
        if boxed {
            text
                .font(PanelType.code)
                .padding(.horizontal, Metric.tight)
                .padding(.vertical, Metric.hairline)
                .background(Color.primary.opacity(0.08), in: RoundedRectangle(cornerRadius: 5, style: .continuous))
        } else {
            text
        }
    }
}

/// A server's state as one glyph. Carries its own accessibility wording so the
/// meaning never lives in colour alone. The large one fills a detail header's
/// glyph slot.
struct StatusGlyph: View {
    let health: ServerHealth
    var large = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        Group {
            if health.pulses, !reduceMotion {
                mark.phaseAnimator([1.0, 0.45]) { mark, opacity in
                    mark.opacity(opacity)
                } animation: { _ in .easeInOut(duration: 1) }
            } else {
                mark
            }
        }
        .frame(width: large ? Metric.glyphSlot : Metric.rowGlyph, height: large ? Metric.glyphSlot : Metric.rowGlyph)
        .accessibilityLabel(health.label)
    }

    private var mark: some View {
        PlugIcon(health.icon, size: large ? 28 : 18)
            .foregroundStyle(health.color)
    }
}

/// A group's name over a form's rows: bold and in the text's own colour,
/// so a page reads as a few named groups and not as one grey run.
struct SectionLabel: View {
    let text: String
    var trailing: String?

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: Metric.tight) {
            Text(text)
                .font(.headline)
                .foregroundStyle(.primary)
            Spacer(minLength: 0)
            if let trailing {
                Text(trailing)
                    .font(PanelType.small.monospacedDigit())
                    .foregroundStyle(.secondary)
            }
        }
        .accessibilityAddTraits(.isHeader)
    }
}

extension Section where Parent == SectionLabel, Content: View, Footer == EmptyView {
    /// A group in a form, named in the one heading style.
    init(heading: String, @ViewBuilder content: () -> Content) {
        self.init(content: content, header: { SectionLabel(text: heading) })
    }
}

/// The headline in the window's banner: Plug's character in the colour of
/// what it says, the one sentence, and its buttons. The menu bar panel says
/// the same words in its own top row, so the app cannot contradict itself.
struct VerdictView: View {
    let verdict: Verdict
    let run: (PlugIntent) -> Void

    var body: some View {
        HStack(spacing: Metric.snug) {
            PlugCharacter(mood: verdict.mood)
                .foregroundStyle(verdict.tone.color)
                .frame(width: 22, height: 22)
            VStack(alignment: .leading, spacing: Metric.hairline) {
                Text(verdict.title)
                    .font(.callout.weight(.medium))
                    .foregroundStyle(.primary)
                    .lineLimit(2)
                    .fixedSize(horizontal: false, vertical: true)
                if let detail = verdict.detail {
                    Text(detail)
                        .font(PanelType.small)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: Metric.tight)
            HStack(spacing: Metric.tight) {
                if let secondary = verdict.secondary {
                    Button(secondary.title) { run(secondary.intent) }
                }
                if let primary = verdict.primary {
                    Button(primary.title) { run(primary.intent) }
                        .buttonStyle(.borderedProminent)
                }
            }
            .controlSize(.small)
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("\(verdict.title). \(verdict.detail ?? "")")
    }
}

// MARK: - Fills

extension ShapeStyle where Self == AnyShapeStyle {
    /// The quiet field behind inset content in sheets and the guide.
    static var insetFill: AnyShapeStyle {
        AnyShapeStyle(HierarchicalShapeStyle.quaternary.opacity(0.3))
    }
}

// MARK: - Buttons

/// A full-width, quiet row button — the popover's footer vocabulary.
struct QuietRowButtonStyle: ButtonStyle {
    @State private var hovering = false

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(.horizontal, Metric.snug)
            .padding(.vertical, Metric.tight)
            .background(
                RoundedRectangle(cornerRadius: Metric.smallCorner, style: .continuous)
                    .fill(Color.primary.opacity(configuration.isPressed ? 0.12 : (hovering ? 0.07 : 0)))
            )
            .contentShape(RoundedRectangle(cornerRadius: Metric.smallCorner, style: .continuous))
            .onHover { hovering = $0 }
    }
}

/// A choice someone picks by clicking it, such as a server or a client in a
/// sheet: a quiet filled tile that lifts under the pointer and gives a
/// little when pressed. The label sets its own height, so nothing in it is
/// cut off.
struct TileButtonStyle: ButtonStyle {
    @State private var hovering = false

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .frame(maxWidth: .infinity, minHeight: 36, alignment: .leading)
            .padding(.horizontal, Metric.snug)
            .padding(.vertical, Metric.tight)
            .background(
                RoundedRectangle(cornerRadius: Metric.corner, style: .continuous)
                    .fill(Color.primary.opacity(configuration.isPressed ? 0.14 : (hovering ? 0.1 : 0.06)))
            )
            .contentShape(RoundedRectangle(cornerRadius: Metric.corner, style: .continuous))
            .scaleEffect(configuration.isPressed ? 0.98 : 1)
            .animation(.snappy(duration: 0.15), value: configuration.isPressed)
            .onHover { hovering = $0 }
    }
}

extension AnyTransition {
    /// One step of a sheet giving way to the next. The first step lives at
    /// the leading side and the next at the trailing side, so going forward
    /// and coming back both read as one strip sliding.
    static func step(_ side: Edge) -> AnyTransition {
        .move(edge: side).combined(with: .opacity)
    }
}

extension View {
    /// Use the system's real Liquid Glass on macOS 26 while keeping the same
    /// readable material hierarchy on the app's macOS 14–15 floor.
    @ViewBuilder
    func nativeGlassSurface(tint: Color? = nil) -> some View {
#if compiler(>=6.2)
        if #available(macOS 26.0, *) {
            glassEffect(.regular.tint(tint), in: .rect(cornerRadius: Metric.corner, style: .continuous))
        } else {
            background(.regularMaterial, in: RoundedRectangle(cornerRadius: Metric.corner))
        }
#else
        background(.regularMaterial, in: RoundedRectangle(cornerRadius: Metric.corner))
#endif
    }

    /// Quiet inset content follows its container's corner geometry on macOS 26.
    @ViewBuilder
    func nativeInsetSurface(_ fill: AnyShapeStyle) -> some View {
#if compiler(>=6.2)
        if #available(macOS 26.0, *) {
            background(fill, in: .rect(cornerRadius: Metric.corner, style: .continuous))
        } else {
            background(fill, in: RoundedRectangle(cornerRadius: Metric.corner))
        }
#else
        background(fill, in: RoundedRectangle(cornerRadius: Metric.corner))
#endif
    }
}
