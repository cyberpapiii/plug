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

/// Rename an existing server while preserving its OAuth credentials, client
/// rules, disabled tools, watches, and custom icon.
struct RenameServerView: View {
    let model: AppModel
    let router: Router
    let server: String
    @Environment(\.dismiss) private var dismiss
    @State private var typed: String
    @State private var saving = false
    @State private var failure: SheetFailure?

    init(model: AppModel, router: Router, server: String) {
        self.model = model
        self.router = router
        self.server = server
        _typed = State(initialValue: server)
    }

    private var trimmed: String { typed.trimmingCharacters(in: .whitespacesAndNewlines) }

    private var taken: Bool {
        !trimmed.isEmpty && trimmed != server
            && model.situation.servers.contains { $0.name == trimmed }
    }

    private var canSave: Bool {
        !trimmed.isEmpty && trimmed != server && trimmed != "plug" && !taken && !saving
    }

    var body: some View {
        SheetFrame(
            title: "Rename \(server)",
            subtitle: "Sign-ins, client rules, and watches move with it. Reconnect clients using its individual address or command after renaming.",
            icon: AnyView(ServerGlyph(name: server, size: Metric.glyphSlot)),
            failure: failure,
            busy: saving,
            confirmTitle: "Rename",
            confirmDisabled: !canSave,
            confirm: rename
        ) {
            Form {
                Section {
                    TextField("Name", text: $typed, prompt: Text(server))
                } footer: {
                    if taken {
                        InlineWarning("\(trimmed) already exists.")
                    } else if trimmed == "plug" {
                        InlineWarning("A server cannot be named plug.")
                    } else {
                        Text("Tools from this server will use the new name as their prefix.")
                    }
                }
            }
            .formStyle(.grouped)
        }
    }

    private func rename() {
        let target = trimmed
        saving = true
        failure = nil
        Task {
            do {
                let renamed = try await model.actions.renameServer(from: server, to: target)
                IconStore.shared.renameChosenIcon(
                    from: IconStore.key(server: server),
                    to: IconStore.key(server: renamed)
                )
                saving = false
                router.reveal(server: renamed)
                dismiss()
            } catch {
                failure = SheetFailure(error)
                saving = false
            }
        }
    }
}
