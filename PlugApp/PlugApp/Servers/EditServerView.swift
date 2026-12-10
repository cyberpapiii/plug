import PlugIPC
import SwiftUI

/// Changing a server that already exists.
///
/// The same form Add Server ends on, filled in from the daemon's complete
/// definition, so the one thing that is wrong can be changed without retyping
/// the rest.
struct EditServerView: View {
    let model: AppModel
    let name: String
    @Environment(\.dismiss) private var dismiss
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    @State private var form: ServerForm?
    @State private var saving = false
    @State private var failure: SheetFailure?

    var body: some View {
        SheetFrame(
            title: "Edit \(name)",
            subtitle: form != nil ? "Changes apply when you save." : nil,
            icon: AnyView(ServerGlyph(name: name, size: Metric.glyphSlot)),
            failure: form == nil ? nil : failure,
            busy: saving,
            // With no settings to edit there is nothing to save, only Done.
            confirmTitle: form == nil ? nil : "Save",
            confirmDisabled: !(form?.isComplete ?? false) || saving,
            confirm: save
        ) {
            if let form {
                ServerFormFields(form: Binding(
                    get: { self.form ?? form },
                    set: { self.form = $0 }
                ))
                .transition(.opacity)
            } else if let failure {
                // The settings could not be read, so there is nothing to
                // edit. Say why and offer the one thing that can help.
                ProblemNote(
                    title: "Plug could not read this server's settings.",
                    reason: failure.reason,
                    advice: failure.advice,
                    actionTitle: "Try Again",
                    action: { Task { await load() } },
                    failed: true
                )
                .padding(.horizontal, Metric.roomy)
            } else {
                SheetLoading(label: "Loading server settings")
            }
        }
        // The form arrives where the dots were; it does not pop in.
        .animation(reduceMotion ? nil : .snappy(duration: 0.25), value: form != nil)
        .task { await load() }
    }

    /// Load the daemon's complete definition once. Saving starts from this
    /// value, so settings the form does not show stay intact.
    private func load() async {
        guard form == nil else { return }
        failure = nil
        do {
            form = ServerForm(config: try await model.serverConfig(name: name))
        } catch {
            failure = SheetFailure(error)
        }
    }

    private func save() {
        guard let form else { return }
        let saved = form.config
        let store = form.keyStore.sent
        saving = true
        failure = nil
        Task {
            do {
                try await model.actions.updateServer(name, saved, secretStore: store)
                saving = false
                dismiss()
            } catch {
                failure = SheetFailure(error)
                saving = false
            }
        }
    }
}
