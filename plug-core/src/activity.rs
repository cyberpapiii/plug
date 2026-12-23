//! Bounded, metadata-only operator activity.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const ACTIVITY_CAPACITY: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityOutcome {
    Success,
    Error,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub sequence: u64,
    pub occurred_at_ms: u64,
    /// Stable per-connection client identity. For `plug connect` this is a
    /// per-process UUID, which is what distinguishes one editor window from
    /// another; it is not meant to be shown to a person on its own.
    pub client: Option<String>,
    pub server: Option<String>,
    pub method: String,
    /// Merged tool name for `tools/call`, absent for every other method.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Detected client family (`claude-code`, `cursor`, ...) recorded at call
    /// time so an event stays attributable after its session disconnects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_type: Option<String>,
    /// Client-declared name and version from MCP initialize, when supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_label: Option<String>,
    /// The key the client's name and blocks are kept under (`oauth:<id>`,
    /// `claude-code`, ...). Two sign-ins that report the same name differ
    /// here, so this is what tells them apart afterwards.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key: Option<String>,
    /// The client Plug took the caller for, by its link target. See
    /// [`crate::downstream_identity::client_target`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The call came over the network rather than from this Mac.
    #[serde(default)]
    pub remote: bool,
    pub latency_ms: u64,
    pub outcome: ActivityOutcome,
    /// Why a call failed, in the error's own words, cut to
    /// [`ACTIVITY_REASON_LIMIT`] characters. Absent for a call that worked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The longest reason kept for a failed call. An error message can echo part
/// of what was sent, and Activity stays a record of metadata.
pub const ACTIVITY_REASON_LIMIT: usize = 240;

/// The reason stored for a failed call: one line, trimmed, and bounded.
pub fn activity_reason(message: &str) -> Option<String> {
    let line = message.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= ACTIVITY_REASON_LIMIT {
        return Some(line);
    }
    let mut cut: String = line.chars().take(ACTIVITY_REASON_LIMIT).collect();
    cut.push('…');
    Some(cut)
}

#[derive(Debug, Clone, Default)]
pub struct ActivityFilter {
    pub after_sequence: u64,
    pub failures_only: bool,
    pub limit: usize,
}

pub struct ActivityStore {
    next_sequence: AtomicU64,
    events: Mutex<VecDeque<ActivityEvent>>,
}

impl Default for ActivityStore {
    fn default() -> Self {
        Self {
            next_sequence: AtomicU64::new(1),
            events: Mutex::new(VecDeque::with_capacity(ACTIVITY_CAPACITY)),
        }
    }
}

impl ActivityStore {
    /// Keep the event `event` makes of its sequence number and of the time in
    /// milliseconds since 1970.
    pub fn record(&self, event: impl FnOnce(u64, u64) -> ActivityEvent) {
        let sequence = self.next_sequence.fetch_add(1, Ordering::Relaxed);
        let occurred_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX);
        let event = event(sequence, occurred_at_ms);
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if events.len() == ACTIVITY_CAPACITY {
            events.pop_front();
        }
        events.push_back(event);
    }

    pub fn snapshot(&self, filter: &ActivityFilter) -> Vec<ActivityEvent> {
        let limit = if filter.limit == 0 {
            ACTIVITY_CAPACITY
        } else {
            filter.limit.min(ACTIVITY_CAPACITY)
        };
        let mut events = self
            .events
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .filter(|event| event.sequence > filter.after_sequence)
            .filter(|event| !filter.failures_only || event.outcome != ActivityOutcome::Success)
            .rev()
            .take(limit)
            .cloned()
            .collect::<Vec<_>>();
        events.reverse();
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(index: usize) -> impl FnOnce(u64, u64) -> ActivityEvent {
        move |sequence, occurred_at_ms| ActivityEvent {
            sequence,
            occurred_at_ms,
            client: Some("codex".into()),
            server: Some("fixture".into()),
            method: "tools/call".to_string(),
            tool: Some(format!("fixture__tool_{index}")),
            client_type: Some("codex-cli".into()),
            client_label: Some("codex 1.0".into()),
            client_key: None,
            target: None,
            remote: false,
            latency_ms: 1,
            outcome: ActivityOutcome::Success,
            reason: None,
        }
    }

    #[test]
    fn a_failed_call_keeps_a_short_one_line_reason() {
        assert_eq!(activity_reason("  \n "), None);
        assert_eq!(
            activity_reason("upstream timed out\n  after 30s").as_deref(),
            Some("upstream timed out after 30s")
        );
        let long = activity_reason(&"é".repeat(ACTIVITY_REASON_LIMIT + 50)).unwrap();
        assert_eq!(long.chars().count(), ACTIVITY_REASON_LIMIT + 1);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn tool_calls_carry_attribution_without_payload_metadata() {
        let store = ActivityStore::default();
        store.record(event(0));
        let recorded = store.snapshot(&ActivityFilter::default()).remove(0);
        assert_eq!(recorded.tool.as_deref(), Some("fixture__tool_0"));
        assert_eq!(recorded.client_type.as_deref(), Some("codex-cli"));
        assert_eq!(recorded.client_label.as_deref(), Some("codex 1.0"));
        assert_eq!(recorded.server.as_deref(), Some("fixture"));
    }

    #[test]
    fn non_tool_events_omit_tool_attribution_from_the_wire() {
        let store = ActivityStore::default();
        store.record(|sequence, at| ActivityEvent {
            method: "resources/list".to_string(),
            tool: None,
            client_type: None,
            client_label: None,
            ..event(0)(sequence, at)
        });
        let json = serde_json::to_string(&store.snapshot(&ActivityFilter::default())).unwrap();
        assert!(!json.contains("\"tool\""), "{json}");
        assert!(!json.contains("client_type"), "{json}");
    }

    #[test]
    fn keeps_only_newest_500_metadata_events() {
        let store = ActivityStore::default();
        for index in 0..501 {
            store.record(event(index));
        }
        let events = store.snapshot(&ActivityFilter::default());
        assert_eq!(events.len(), 500);
        assert_eq!(events.first().unwrap().sequence, 2);
    }

    #[test]
    fn a_bounded_snapshot_returns_the_newest_matching_events_in_order() {
        let store = ActivityStore::default();
        for index in 0..10 {
            store.record(event(index));
        }
        let events = store.snapshot(&ActivityFilter {
            after_sequence: 0,
            failures_only: false,
            limit: 3,
        });
        assert_eq!(
            events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![8, 9, 10]
        );
    }
}
