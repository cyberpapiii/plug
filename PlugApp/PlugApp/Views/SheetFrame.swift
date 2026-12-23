import SwiftUI

/// The one frame every sheet in Plug uses: a title, a sentence under it, the
/// content, what went wrong, and a footer with Cancel and the one button that
/// finishes the sheet. A sheet with nothing to confirm shows only Done.
///
/// The frame insets its header and footer and leaves the content's sides
/// alone, so a grouped form in the content runs on its own margins. Content
/// that is not a form adds `Metric.roomy` at its sides.
///
/// Each sheet used to retype this, and they drifted: four widths, and an error
/// that was orange in one sheet and missing in another.
struct SheetFrame<Content: View, Extra: View>: View {
    static var width: CGFloat { Metric.sheetWidth }

    let title: String
    var subtitle: String?
    /// A picture of what the sheet is about, beside the title.
    var icon: AnyView?
    /// What went wrong and what to do about it. Stays until the next attempt.
    var failure: SheetFailure?
    /// True while the sheet is saving; it cannot be closed half way.
    var busy = false
    var cancelTitle = "Cancel"
    /// Nil when the sheet has nothing to confirm, only something to close.
    var confirmTitle: String?
    var confirmDisabled = false
    var confirm: () -> Void = {}
    /// A quieter button at the leading edge of the footer, such as Back.
    @ViewBuilder var extra: Extra
    @ViewBuilder var content: Content
    @Environment(\.dismiss) private var dismiss
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        VStack(alignment: .leading, spacing: Metric.regular) {
            HStack(spacing: Metric.snug) {
                if let icon {
                    icon.accessibilityHidden(true)
                }
                VStack(alignment: .leading, spacing: Metric.hairline) {
                    Text(title)
                        .font(.title2.weight(.semibold))
                        .accessibilityAddTraits(.isHeader)
                    if let subtitle {
                        Text(subtitle)
                            .font(.callout)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            }
            .padding(.horizontal, Metric.roomy)

            content

            if let failure {
                ProblemNote(failure)
                    .padding(.horizontal, Metric.roomy)
                    .transition(.opacity.combined(with: .move(edge: .bottom)))
            }

            HStack(spacing: Metric.snug) {
                extra
                Spacer(minLength: 0)
                if busy {
                    WaitingDots()
                }
                if let confirmTitle {
                    Button(cancelTitle) { dismiss() }
                        .keyboardShortcut(.cancelAction)
                        .disabled(busy)
                    Button(confirmTitle, action: confirm)
                        .buttonStyle(.borderedProminent)
                        .keyboardShortcut(.defaultAction)
                        .disabled(confirmDisabled || busy)
                } else {
                    Button("Done") { dismiss() }
                        .keyboardShortcut(.defaultAction)
                        .disabled(busy)
                }
            }
            .padding(.horizontal, Metric.roomy)
        }
        .padding(.vertical, Metric.roomy)
        .frame(width: Self.width)
        // Capsule buttons, as on every page.
        .buttonBorderShape(.capsule)
        // What went wrong arrives and leaves; it does not pop.
        .animation(reduceMotion ? nil : .snappy(duration: 0.25), value: failure)
        .interactiveDismissDisabled(busy)
        .onExitCommand {
            if confirmTitle == nil, !busy { dismiss() }
        }
    }
}

extension SheetFrame where Extra == EmptyView {
    init(
        title: String,
        subtitle: String? = nil,
        icon: AnyView? = nil,
        failure: SheetFailure? = nil,
        busy: Bool = false,
        cancelTitle: String = "Cancel",
        confirmTitle: String? = nil,
        confirmDisabled: Bool = false,
        confirm: @escaping () -> Void = {},
        @ViewBuilder content: () -> Content
    ) {
        self.init(
            title: title,
            subtitle: subtitle,
            icon: icon,
            failure: failure,
            busy: busy,
            cancelTitle: cancelTitle,
            confirmTitle: confirmTitle,
            confirmDisabled: confirmDisabled,
            confirm: confirm,
            extra: { EmptyView() },
            content: content
        )
    }
}

/// The save a sheet is making: busy until it ends, then either the next step
/// or a failure that stays until the next try.
@MainActor @Observable
final class SheetWork {
    private(set) var busy = false
    private(set) var failure: SheetFailure?

    func run<Saved>(
        _ save: @escaping () async throws -> Saved,
        then finish: @escaping (Saved) -> Void
    ) {
        busy = true
        failure = nil
        Task {
            do {
                let saved = try await save()
                busy = false
                finish(saved)
            } catch {
                failure = SheetFailure(error)
                busy = false
            }
        }
    }

    func clearFailure() { failure = nil }
}

/// A failure inside a sheet: the error's words, and the advice the error
/// carries. The sheet keeps this, not the error's text, so the app's own
/// errors keep the advice chosen with them.
struct SheetFailure: Equatable {
    let reason: String
    let advice: String

    init(_ error: any Error) {
        self.init(reason: error.localizedDescription, advice: Explain.advice(for: error))
    }

    init(reason: String, advice: String) {
        self.reason = reason
        self.advice = advice
    }
}
