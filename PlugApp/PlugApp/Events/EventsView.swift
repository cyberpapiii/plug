import PlugIPC
import SwiftUI

/// What Plug can tell a client without being asked. Each row is one event a
/// remote client can subscribe to, with how it is doing in a sentence.
struct EventsView: View {
    let model: AppModel
    @Bindable var router: Router
    @Binding var search: String
    let run: (PlugIntent) -> Void
    @Environment(\.splitPane) private var pane
    @State private var stopping: EventFacts?
    /// Kept apart from `stopping` so the title still names the event while
    /// the dialog closes.
    @State private var stoppingName = ""

    private var all: [EventFacts] { (model.snapshot.events ?? []).map(EventFacts.init(_:)) }
    /// The events the search leaves.
    private func matching(in all: [EventFacts]) -> [EventFacts] {
        let query = search.trimmingCharacters(in: .whitespaces)
        guard !query.isEmpty else { return all }
        return all.filter {
            $0.name.localizedCaseInsensitiveContains(query)
                || ($0.tool?.localizedCaseInsensitiveContains(query) ?? false)
        }
    }

    private static func summary(of all: [EventFacts]) -> String? {
        guard !all.isEmpty else { return nil }
        return PlugSituation.eventsSummary(count: all.count, failing: all.filter(\.needsAttention).count)
    }

    private var serverNames: Set<String> { Set(model.situation.servers.map(\.name)) }

    var body: some View {
        // Read once for each time the page is drawn; the list, the detail
        // and the count line all use the same result.
        let all = self.all
        let events = matching(in: all)
        let selected = events.first { $0.name == router.selectedEvent }
        return SectionPage(
            model: model,
            loading: "Loading events",
            isEmpty: all.isEmpty,
            hasNoMatches: events.isEmpty,
            search: search,
            run: run
        ) {
            EmptyPage(
                title: "No Events",
                message: "Watch a tool and tell clients when its result changes.",
                actionTitle: model.canMutate ? "Watch a Tool…" : nil,
                actionIntent: model.canMutate ? .present(.addWatch) : nil,
                run: run
            )
        } content: {
            // The detail says "5 min ago", so a tick a minute keeps it
            // true between two changes of the snapshot.
            TimelineView(.periodic(from: .now, by: 60)) { context in
                let now = UInt64(max(0, context.date.timeIntervalSince1970))
                ListDetail {
                    List(selection: $router.selectedEvent) {
                        ForEach(events) { event in
                            EventRow(event: event)
                                .equatable()
                                .tag(event.name)
                                .listRowSeparator(.hidden)
                                .contextMenu {
                                    Button("Copy Event Name") { copy(event.name) }
                                    if event.canRemove, model.canMutate {
                                        Button("Stop Watching…", role: .destructive) { askToStop(event) }
                                    }
                                }
                        }
                    }
                    .onDeleteCommand {
                        if model.canMutate, let selected, selected.canRemove { askToStop(selected) }
                    }
                } detail: {
                    if let selected {
                        EventDetail(
                            event: selected,
                            now: now,
                            canMutate: model.canMutate,
                            save: { run(.setEventExpiration(event: selected.name, setting: $0)) },
                            showServer: serverNames.contains(selected.server)
                                ? { run(.reveal(server: selected.server)) }
                                : nil
                        ) {
                            askToStop(selected)
                        }
                        .id(selected.name)
                    } else {
                        NoSelection(item: "Event", icon: .events)
                    }
                }
            }
        }
        .pageSubtitle(Self.summary(of: all))
        .toolbar {
            // The window draws a section once per column; the button sits
            // beside search. Above the list it did not fit once the sidebar
            // was hidden, and the bar moved it about.
            if pane != .list {
                ToolbarItem(placement: .primaryAction) {
                    Button { run(.present(.addWatch)) } label: {
                        Label("Watch a Tool", icon: .add)
                    }
                    .help("Send an event when a tool's result changes")
                    .disabled(!model.canMutate)
                }
            }
        }
        .keepSelectionVisible(in: events.map(\.name), selection: $router.selectedEvent)
        .confirmationDialog(
            "Stop watching \(stoppingName)?",
            isPresented: Binding(get: { stopping != nil }, set: { if !$0 { stopping = nil } }),
            titleVisibility: .visible,
            presenting: stopping
        ) { event in
            Button("Stop Watching", role: .destructive) { run(.removeWatch(event: event.name)) }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text("Plug stops calling the tool and sending this event.")
        }
    }

    private func askToStop(_ event: EventFacts) {
        stoppingName = event.name
        stopping = event
    }

    private func copy(_ text: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
    }
}

/// An event's state as one glyph, in the same symbols a server's state uses.
/// The words beside it say the same thing, so it is hidden from VoiceOver.
private struct EventGlyph: View {
    let event: EventFacts
    var large = false

    var body: some View {
        Group {
            if event.needsAttention {
                PlugIcon(.needsYou, size: size).foregroundStyle(StatusColor.needsYou)
            } else if event.health == .waiting || event.listeners == 0 {
                PlugIcon(.starting, size: size).foregroundStyle(StatusColor.quiet)
            } else {
                PlugIcon(.working, size: size).foregroundStyle(StatusColor.working)
            }
        }
        .frame(width: large ? Metric.glyphSlot : Metric.rowGlyph, height: large ? Metric.glyphSlot : Metric.rowGlyph)
        .accessibilityHidden(true)
    }

    private var size: CGFloat { large ? 28 : 18 }
}

/// Equal while the event is the same, so one event changing does not redraw
/// the others.
private struct EventRow: View, Equatable {
    let event: EventFacts

    nonisolated static func == (lhs: Self, rhs: Self) -> Bool { lhs.event == rhs.event }

    var body: some View {
        HStack(spacing: Metric.tight) {
            EventGlyph(event: event)
            VStack(alignment: .leading, spacing: Metric.hairline) {
                Text(event.name)
                    .lineLimit(2)
                    .fixedSize(horizontal: false, vertical: true)
                Text(event.stateWord)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            Spacer(minLength: 0)
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(event.name), \(event.stateWord)")
    }
}

/// One event in full: where it comes from, how it is doing, and who hears it.
private struct EventDetail: View {
    let event: EventFacts
    let now: UInt64
    let canMutate: Bool
    let save: (String) -> Void
    /// Nil when the server is not one Plug can show.
    let showServer: (() -> Void)?
    let stop: () -> Void

    var body: some View {
        DetailForm {
            Section {
                DetailHeader(title: event.name, subtitle: event.stateWord) {
                    EventGlyph(event: event, large: true)
                } controls: {
                    if event.canRemove {
                        Button("Stop Watching…", role: .destructive, action: stop)
                            .disabled(!canMutate)
                    }
                }
                if let problem = event.problem { ProblemNote(title: problem) }
                if event.health.needsAttention {
                    ProblemNote(title: event.healthLine(now: now))
                }
            }
            Section {
                if event.subscriptions.isEmpty {
                    if event.problem == nil {
                        Text(event.listeners == 0
                             ? "No active subscription. Ask the receiving app to start a trigger for this event."
                             : event.listenerLine)
                    } else {
                        Text("Delivery status unavailable.")
                    }
                }
                ForEach(event.subscriptions.indices, id: \.self) { index in
                    let listener = event.subscriptions[index]
                    VStack(alignment: .leading, spacing: Metric.tight) {
                        Text(listener.client).font(.headline)
                        if let request = listener.clientRequest {
                            LabeledContent("Client requested", value: request)
                            LabeledContent("Renewals", value: String(listener.renewals ?? 0))
                        }
                        LabeledContent("Expires", value: listener.expires.map {
                            Date(timeIntervalSince1970: TimeInterval($0)).formatted(date: .abbreviated, time: .shortened)
                        } ?? "Never")
                        LabeledContent("Registered or renewed", value: listener.renewed.map {
                            EventFacts.ago($0, now: now)
                        } ?? "Unknown")
                        LabeledContent("Last accepted", value: listener.delivered.map {
                            EventFacts.ago($0, now: now)
                        } ?? "No receipt yet")
                        if listener.queued > 0 { LabeledContent("Queued", value: String(listener.queued)) }
                        if let failure = listener.failure { ProblemNote(title: failure) }
                    }
                }
            } header: {
                SectionLabel(text: "Delivery")
            } footer: {
                Text("Accepted means the receiving app acknowledged the event. Its task may still be running.")
            }
            if let policy = event.expiration {
                ExpirationEditor(policy: policy, save: save)
                    .id([event.name, policy])
                    .disabled(!canMutate)
            }
            if event.tool != nil, !event.health.needsAttention {
                Section {
                    LabeledContent("Last checked", value: EventFacts.ago(event.lastChecked, now: now).capitalizedFirst)
                    LabeledContent(
                        "Last changed",
                        value: event.lastChanged == nil
                            ? "Not yet"
                            : EventFacts.ago(event.lastChanged, now: now).capitalizedFirst
                    )
                }
            }
            Section {
                if let tool = event.tool {
                    LabeledContent("Tool", value: tool)
                }
                LabeledContent("Server") {
                    HStack(spacing: Metric.tight) {
                        Text(event.server)
                        if let showServer {
                            Button(action: showServer) {
                                PlugIcon(.show)
                            }
                            .buttonStyle(.borderless)
                            .foregroundStyle(.secondary)
                            .help("Show Server")
                            .accessibilityLabel("Show Server")
                        }
                    }
                }
                if let everySecs = event.everySecs {
                    LabeledContent("Checks", value: EventFacts.interval(everySecs).capitalizedFirst)
                }
                LabeledContent("Full name") {
                    Text(event.name)
                        .font(.body.monospaced())
                        .textSelection(.enabled)
                }
            } header: {
                SectionLabel(text: "Details")
            } footer: {
                if event.tool == nil {
                    Text("Public Slack mentions of your Dot and human replies in tracked threads. Excludes your own messages, bots and DMs.")
                }
            }
        }
    }
}

private struct ExpirationEditor: View {
    let policy: String
    let save: (String) -> Void
    @State private var mode: String
    @State private var amount: String
    @State private var unit: UInt64

    init(policy: String, save: @escaping (String) -> Void) {
        self.policy = policy
        self.save = save
        let custom = UInt64(policy) != nil
        _mode = State(initialValue: custom ? "custom" : policy)
        let seconds: UInt64 = UInt64(policy) ?? 86400
        let scales: [UInt64] = [86400, 3600, 60]
        let scale: UInt64 = scales.first(where: { seconds.isMultiple(of: $0) }) ?? 1
        _unit = State(initialValue: scale)
        _amount = State(initialValue: String(seconds / scale))
    }

    private var setting: String? {
        mode == "custom" ? EventExpiration.maximum(amount, unit: unit) : mode
    }

    var body: some View {
        Section {
            Picker("Expiration", selection: $mode) {
                Text("Automatic").tag(EventExpiration.automatic.rawValue)
                Text("Never expire when requested").tag(EventExpiration.never.rawValue)
                Text("Never expire by default").tag(EventExpiration.permanent.rawValue)
                Text("Custom maximum").tag("custom")
            }
            if mode == "custom" {
                TextField("Maximum", text: $amount)
                Picker("Unit", selection: $unit) {
                    Text("Days").tag(UInt64(86400))
                    Text("Hours").tag(UInt64(3600))
                    Text("Minutes").tag(UInt64(60))
                    Text("Seconds").tag(UInt64(1))
                }
                if setting == nil { Text("Enter a whole number from 1 to \(EventExpiration.longestSecs / unit).").foregroundStyle(.secondary) }
            }
            Button("Save expiration") {
                if let setting { save(setting) }
            }
            .disabled(setting == nil || setting == policy)
        } header: {
            SectionLabel(text: "Subscription policy")
        } footer: {
            Text("Applies at registration or renewal. A shorter client request always wins.")
            switch EventExpiration(rawValue: mode) {
            case .permanent:
                Text("A blank duration keeps delivery active until unsubscribe or loss of access. Some clients require a deadline.")
            case .never, .automatic: Text("A blank duration grants one day.")
            case nil: EmptyView()
            }
        }
    }
}
