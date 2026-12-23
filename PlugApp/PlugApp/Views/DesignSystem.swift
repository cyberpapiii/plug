import SwiftUI

/// A place in the app as a small coloured tile. Each colour means one place
/// everywhere it appears.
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
            // So a dark tile still reads against a dark sidebar.
            .overlay(shape.strokeBorder(.white.opacity(0.16), lineWidth: 0.5))
            .accessibilityHidden(true)
    }
}

/// Never by colour alone: the glyph says the state too.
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

struct DestructiveCapsuleStyle: ButtonStyle {
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .foregroundStyle(StatusColor.stopped)
            .padding(.horizontal, Metric.snug)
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

/// Every gap in Plug is one of these.
enum Metric {
    static let hairline: CGFloat = 2
    static let rowGap: CGFloat = 4
    static let tight: CGFloat = 6
    static let snug: CGFloat = 10
    static let regular: CGFloat = 14
    static let roomy: CGFloat = 20
    static let corner: CGFloat = 10
    static let smallCorner: CGFloat = 7
    /// The one left edge every line of text in the menu bar panel shares.
    static let panelInset: CGFloat = tight + snug
    /// The picture at the start of a detail header.
    static let glyphSlot: CGFloat = 32
    /// The picture leading any row. One size everywhere, so the window's columns
    /// and cards line up.
    static let rowGlyph: CGFloat = 20
    /// A picture inside a line of words, and a small state mark at a row's end.
    static let inlineGlyph: CGFloat = 16
    static let popoverWidth: CGFloat = 340
    static let panelGap: CGFloat = 12
    /// A server's tile in the menu bar panel, and the gap between two.
    static let panelTile: CGFloat = 28
    static let panelTileGap: CGFloat = 8
    static let listWidth: CGFloat = 270
    static let detailMaxWidth: CGFloat = 680
    static let sheetWidth: CGFloat = 520
}

/// The three sizes of text in the menu bar panel. Nothing in it is smaller
/// than `small`.
enum PanelType {
    static let title = Font.system(size: 15, weight: .semibold)
    static let line = Font.system(size: 13)
    static let small = Font.system(size: 12)
    static let code = Font.system(size: 12, design: .monospaced)
}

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

    /// Motion means "wait, this is changing", so a server that is simply up is
    /// still.
    var pulses: Bool { isSettling }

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

/// `dimmed` is for a tool that is off. The menu bar panel's small lines box it in
/// code type, where it sits among words.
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

/// Carries its own accessibility wording, so the meaning never lives in colour
/// alone. The large one fills a detail header's glyph slot.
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
    init(heading: String, @ViewBuilder content: () -> Content) {
        self.init(content: content, header: { SectionLabel(text: heading) })
    }
}

/// The window's banner. The menu bar panel says the same words in its own top
/// row, so the app cannot contradict itself.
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

extension ShapeStyle where Self == AnyShapeStyle {
    static var insetFill: AnyShapeStyle {
        AnyShapeStyle(HierarchicalShapeStyle.quaternary.opacity(0.3))
    }
}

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

/// The label sets its own height, so nothing in it is cut off.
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
