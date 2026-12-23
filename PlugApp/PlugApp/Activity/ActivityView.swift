import PlugIPC
import SwiftUI

/// What Plug has been doing. A log table answered "what fields exist"; this
/// answers "what happened, and is anything going wrong repeatedly?" — so
/// failures are countable and grouped by day, every row has a real time on
/// it, and the selected row says what happened and what to do about it.
struct ActivityView: View {
    let model: AppModel
    @Bindable var router: Router
    @Binding var search: String
    let run: (PlugIntent) -> Void
    @Environment(\.splitPane) private var pane

    /// Kept on the router, because the list column filters by it and the
    /// detail column holds its control.
    private var scope: Router.ActivityScope { router.activityScope }

    var body: some View {
        // Filtered and sorted once for each time the page is drawn; the
        // list, its groups and the selection all read the same result.
        let visible = self.visible
        let selected = visible.first { $0.sequence == router.place.call }
        return SectionPage(
            model: model,
            loading: "Loading activity",
            isEmpty: AppSection.activity.isEmpty(in: model),
            hasNoMatches: visible.isEmpty,
            run: run
        ) {
            EmptyPage(
                title: "No Activity",
                message: "Every tool call a client makes shows up here."
            )
        } noMatches: {
            if scope == .problems, search.trimmingCharacters(in: .whitespaces).isEmpty {
                EmptyPage(
                    title: "No Problems",
                    message: "No recent call failed.",
                    mood: .awake
                )
            } else {
                NoSearchResults(text: search)
            }
        } content: {
            ListDetail {
                List(selection: $router.place.call) {
                    ForEach(Self.groups(of: visible), id: \.title) { group in
                        ListGroupHeader(group.title)
                        ForEach(group.events) { event in
                            ActivityRow(call: model.call(event))
                                .equatable()
                                .tag(event.sequence)
                        }
                        .listRowSeparator(.hidden)
                    }
                }
            } detail: {
                if let selected {
                    CallDetail(
                        call: model.call(selected),
                        canShowServer: serverNames.contains(selected.server ?? ""),
                        run: run
                    )
                    .id(selected.sequence)
                } else {
                    NoSelection(item: "Call", icon: .activity)
                }
            }
        }
        .pageSubtitle(model.activitySummary)
        .toolbar {
            // The window draws a section once per column; the filter sits
            // beside the search field.
            if pane != .list {
                ToolbarItem(placement: .primaryAction) {
                    Picker("Show", selection: $router.activityScope) {
                        ForEach(Router.ActivityScope.allCases) { scope in
                            Text(scope.rawValue).tag(scope)
                        }
                    }
                    .pickerStyle(.segmented)
                    .disabled(AppSection.activity.isEmpty(in: model))
                    .help("Show every call, or only the ones that failed")
                }
            }
        }
        .keepSelectionVisible(in: visible.map(\.sequence), selection: $router.place.call)
    }

    private var selected: ActivityEvent? {
        visible.first { $0.sequence == router.place.call }
    }

    private var serverNames: Set<String> { Set(model.situation.servers.map(\.name)) }

    private var visible: [ActivityEvent] {
        let query = search.trimmingCharacters(in: .whitespaces)
        return model.activities
            .filter { scope == .everything || CallFacts($0).failed }
            .filter { query.isEmpty || model.call($0).matches(query) }
            .sorted { $0.sequence > $1.sequence }
    }

    private struct DayGroup {
        let title: String
        let events: [ActivityEvent]
    }

    /// Grouped by day so a long list stays legible without a date column.
    private static func groups(of visible: [ActivityEvent]) -> [DayGroup] {
        let calendar = Calendar.current
        var order: [String] = []
        var buckets: [String: [ActivityEvent]] = [:]
        for event in visible {
            let date = Date(timeIntervalSince1970: Double(event.occurredAtMs) / 1_000)
            let title: String
            if calendar.isDateInToday(date) {
                title = "Today"
            } else if calendar.isDateInYesterday(date) {
                title = "Yesterday"
            } else {
                title = date.formatted(.dateTime.weekday(.wide).month().day())
            }
            if buckets[title] == nil {
                order.append(title)
                buckets[title] = []
            }
            buckets[title]?.append(event)
        }
        return order.map { DayGroup(title: $0, events: buckets[$0] ?? []) }
    }
}

/// Equal while the call is the same, so a new call at the top of the list
/// does not redraw the rows under it.
private struct ActivityRow: View, Equatable {
    let call: CallFacts

    nonisolated static func == (lhs: Self, rhs: Self) -> Bool { lhs.call == rhs.call }

    /// The tool has the first line to itself, in the same face as the
    /// detail's title; where it ran, who asked and when go under it. The list
    /// column can be 200 points wide, and a name set in code type beside the
    /// time came out as four letters.
    var body: some View {
        HStack(alignment: .top, spacing: Metric.tight) {
            // Who called what, as two pictures: the server's icon, with the
            // client's on its corner. A long list can be scanned without
            // reading it.
            ZStack(alignment: .bottomTrailing) {
                if let server = call.server {
                    ServerGlyph(name: server, size: Metric.rowGlyph)
                    AppGlyph(target: call.callerTarget, name: call.caller, size: Metric.rowGlyph * 0.6)
                        .offset(x: 4, y: 4)
                } else {
                    AppGlyph(target: call.callerTarget, name: call.caller, size: Metric.rowGlyph)
                }
            }
            .frame(width: Metric.rowGlyph + 4, height: Metric.rowGlyph + 4, alignment: .topLeading)
            .padding(.top, 1)
            .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Metric.hairline) {
                Text(call.tool)
                    .foregroundStyle(call.failed ? AnyShapeStyle(StatusColor.stopped) : AnyShapeStyle(.primary))
                    .lineLimit(1)
                    .truncationMode(.middle)
                HStack(alignment: .firstTextBaseline, spacing: Metric.tight) {
                    Text(context)
                        .lineLimit(1)
                        // Or the stack shares the room with the spacer.
                        .layoutPriority(1)
                    Spacer(minLength: Metric.tight)
                    // A failure is marked beside the time, so it shows at a
                    // glance. A call the client stopped is not a failure.
                    if call.failed {
                        PlugIcon(.stopped, size: 12)
                            .foregroundStyle(StatusColor.stopped)
                    }
                    Text(time)
                        .monospacedDigit()
                        .fixedSize()
                }
                .font(.callout)
                .foregroundStyle(.secondary)
            }
        }
        .padding(.vertical, Metric.hairline)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(
            "\(call.result). \(call.tool)\(call.server.map { ", \($0)" } ?? ""), \(call.caller), \(time), \(call.spokenDuration)"
        )
    }

    /// Which server, then who called.
    private var context: String {
        [call.server, call.callerAndPlace].compactMap { $0 }.joined(separator: " · ")
    }

    private var time: String {
        call.date.formatted(date: .omitted, time: .shortened)
    }
}

/// One call in full: what ran, who asked, when, how long, and the result. A
/// failure says why and what to do next.
private struct CallDetail: View {
    let call: CallFacts
    let canShowServer: Bool
    let run: (PlugIntent) -> Void

    var body: some View {
        DetailForm {
            Section {
                DetailHeader(title: call.tool, subtitle: call.result) {
                    glyph
                        .accessibilityHidden(true)
                } controls: {
                    EmptyView()
                }
                if call.failed {
                    ProblemNote(
                        title: call.reason == nil ? "No reason was recorded" : "The server reported an error",
                        reason: call.reason,
                        advice: call.advice,
                        failed: true
                    )
                }
            } footer: {
                if call.cancelled, let advice = call.advice {
                    Text(advice)
                }
            }
            Section(heading: "Details") {
                LabeledContent("Client") {
                    HStack(spacing: Metric.tight) {
                        AppGlyph(target: call.callerTarget, name: call.caller, size: Metric.inlineGlyph)
                        Text(call.callerAndPlace).textSelection(.enabled)
                    }
                }
                if let server = call.server {
                    LabeledContent("Server") {
                        HStack(spacing: Metric.tight) {
                            ServerGlyph(name: server, size: Metric.inlineGlyph)
                            Text(server).textSelection(.enabled)
                            if canShowServer {
                                Button { run(.reveal(server: server)) } label: {
                                    PlugIcon(.show)
                                }
                                .buttonStyle(.borderless)
                                .foregroundStyle(.secondary)
                                .help("Show Server")
                                .accessibilityLabel("Show Server")
                            }
                        }
                    }
                }
                LabeledContent("Time", value: call.date.formatted(date: .abbreviated, time: .standard))
                LabeledContent("Duration", value: call.duration)
                LabeledContent("Full name") {
                    Text(fullName)
                        .font(.body.monospaced())
                        .textSelection(.enabled)
                }
            }
        }
    }

    /// The name as the client called it, server half included.
    private var fullName: String {
        if let tool = call.event.tool, !tool.isEmpty { return tool }
        return call.event.method
    }

    @ViewBuilder private var glyph: some View {
        // The call's outcome as a state disc, the size of any header's picture.
        if call.succeeded {
            StatusDisc(.worked, color: StatusColor.working, size: Metric.glyphSlot)
        } else if call.cancelled {
            StatusDisc(.skipped, color: .gray, size: Metric.glyphSlot)
        } else {
            StatusDisc(.stopped, color: StatusColor.stopped, size: Metric.glyphSlot)
        }
    }
}
