import SwiftUI

/// One tool in full: its server, the name a client calls it by, and, when a rule
/// holds it off, what else that rule takes with it.
struct ToolDetailView: View {
    let tool: ToolFacts
    let catalog: ToolCatalog
    let canManage: Bool
    let isBusy: Bool
    let run: (PlugIntent) -> Void

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Metric.roomy) {
                header
                state
                details
                if tool.lockedByPattern != nil { covered }
            }
            .padding(Metric.roomy)
        }
        .scrollBounceBehavior(.basedOnSize)
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: Metric.hairline) {
            Text(tool.shortName)
                .font(.headline)
                .textSelection(.enabled)
            HStack(spacing: Metric.rowGap) {
                ServerGlyph(name: tool.server, size: Metric.inlineGlyph)
                Text(tool.server).font(.callout).foregroundStyle(.secondary)
            }
        }
    }

    @ViewBuilder private var state: some View {
        VStack(alignment: .leading, spacing: Metric.snug) {
            if let summary = tool.summary, !summary.isEmpty {
                Text(summary)
                    .font(.callout)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let pattern = tool.lockedByPattern {
                Text("The settings rule \(pattern) keeps this tool off. Remove it to turn the tool on.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            } else {
                HStack(spacing: Metric.tight) {
                    Toggle(
                        "Available to clients",
                        isOn: Binding(
                            get: { tool.isOn },
                            set: { run(.setToolEnabled(tool.name, $0)) }
                        )
                    )
                    .toggleStyle(.switch)
                    .controlSize(.mini)
                    .disabled(isBusy || !canManage)
                    Spacer(minLength: 0)
                    if isBusy {
                        Text("Updating…")
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(Metric.regular)
        .nativeInsetSurface(.insetFill)
    }

    private var details: some View {
        VStack(alignment: .leading, spacing: Metric.snug) {
            SectionLabel(text: "Details")
            LabeledContent {
                Text(tool.server).font(.callout).textSelection(.enabled)
            } label: {
                Text("Server")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            // The name a client sends, so it is the value worth copying.
            VStack(alignment: .leading, spacing: Metric.hairline) {
                Text("Full name")
                    .font(PanelType.small)
                    .foregroundStyle(.secondary)
                Text(tool.name)
                    .font(.callout.monospaced())
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private var siblings: [ToolFacts] {
        guard let pattern = tool.lockedByPattern else { return [] }
        return catalog.tools(coveredBy: pattern).filter { $0.name != tool.name }
    }

    @ViewBuilder private var covered: some View {
        if !siblings.isEmpty {
            VStack(alignment: .leading, spacing: Metric.tight) {
                SectionLabel(
                    text: "Also Off by This Rule",
                    trailing: siblings.count.counted("tool")
                )
                ForEach(siblings.prefix(8)) { sibling in
                    Text(sibling.shortName)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if siblings.count > 8 {
                    Text("and \(siblings.count - 8) more")
                        .font(PanelType.small)
                        .foregroundStyle(.tertiary)
                }
            }
        }
    }
}
