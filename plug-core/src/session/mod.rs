mod stateful;

use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub(crate) use stateful::SessionEnd;
pub use stateful::SessionStore;

/// What a session store call can fail with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("session not found")]
    NotFound,
    #[error("too many sessions")]
    TooMany,
}

/// Server-to-client notification payload queued or delivered via SSE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseMessage {
    serialized: Arc<str>,
    replay_key: Option<SseReplayKey>,
}

/// Optional key used to remove replay-buffer events whose lifecycle is shorter
/// than the session, such as reverse requests once a response arrives.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SseReplayKey {
    ReverseRequest(i64),
}

/// Session-owned SSE event with a stable per-session event id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub id: u64,
    pub message: SseMessage,
}

impl SseMessage {
    pub fn from_json_value(value: serde_json::Value) -> Result<Self, serde_json::Error> {
        serde_json::to_string(&value).map(|serialized| Self {
            serialized: Arc::from(serialized),
            replay_key: None,
        })
    }

    pub fn from_json_value_with_replay_key(
        value: serde_json::Value,
        replay_key: SseReplayKey,
    ) -> Result<Self, serde_json::Error> {
        serde_json::to_string(&value).map(|serialized| Self {
            serialized: Arc::from(serialized),
            replay_key: Some(replay_key),
        })
    }

    pub fn as_str(&self) -> &str {
        &self.serialized
    }

    pub fn replay_key(&self) -> Option<&SseReplayKey> {
        self.replay_key.as_ref()
    }

    #[cfg(test)]
    pub fn to_json_value(&self) -> serde_json::Value {
        serde_json::from_str(self.as_str()).expect("valid serialized SSE payload")
    }
}

/// Which class of broadcast a notification belongs to.
///
/// Targeted notifications (progress, cancellation, resource updates) are not
/// listed: those answer a request the session already made, so the gate that
/// admitted the request has already authorized the reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroadcastKind {
    ToolList,
    ResourceList,
    PromptList,
    /// Log output: upstream `notifications/message`, plug's own auth
    /// telemetry, and fan-out lag warnings. Upstream log lines carry whatever
    /// the upstream server chose to log, from servers the receiving principal
    /// may hold no scope for at all, so this is gated like any other family.
    Logging,
}

impl BroadcastKind {
    /// The broadcast class of `notification`, or `None` for one that names
    /// its client.
    pub(crate) fn of(notification: &crate::notifications::ProtocolNotification) -> Option<Self> {
        use crate::notifications::ProtocolNotification as N;
        match notification {
            N::ToolListChanged => Some(Self::ToolList),
            N::ResourceListChanged => Some(Self::ResourceList),
            N::PromptListChanged => Some(Self::PromptList),
            N::LoggingMessage { .. }
            | N::TokenRefreshExchanged { .. }
            | N::AuthStateChanged { .. } => Some(Self::Logging),
            N::ToolListChangedFor { .. }
            | N::Progress { .. }
            | N::Cancelled { .. }
            | N::ResourceUpdated { .. } => None,
        }
    }
}

/// Which broadcast notifications a session's principal may observe.
///
/// Recorded when the session is bound to its caller, at `initialize` or when
/// a lost session is reopened, because only the request has the principal and
/// its scopes; the fan-out task is shared by every session and has none of it.
///
/// The default denies everything, and deliberately so. `create_session` makes a
/// session visible to the fan-out task — which runs on another worker thread —
/// before the session is bound. A notification arriving inside that window
/// would be buffered by `enqueue_pending` and replayed once the SSE stream
/// opens, so an admit-by-default would hand it to a client that never
/// qualified for it. Denying by default makes that window silent instead of
/// leaky. A loopback listener with no scopes to narrow gets
/// [`BroadcastAudience::unrestricted`] the moment the session is bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BroadcastAudience {
    pub tools: bool,
    pub resources: bool,
    pub prompts: bool,
    pub logging: bool,
}

impl BroadcastAudience {
    /// Every broadcast admitted — what an unscoped or fully-granted principal
    /// resolves to. Never a default; always the result of an explicit decision.
    pub fn unrestricted() -> Self {
        Self {
            tools: true,
            resources: true,
            prompts: true,
            logging: true,
        }
    }

    pub fn admits(&self, kind: BroadcastKind) -> bool {
        match kind {
            BroadcastKind::ToolList => self.tools,
            BroadcastKind::ResourceList => self.resources,
            BroadcastKind::PromptList => self.prompts,
            BroadcastKind::Logging => self.logging,
        }
    }
}

/// Whether a session's client still has the access it opened the session with.
pub type AccessCheck = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

/// Who a session answers to, recorded once when it opens.
pub struct SessionBinding {
    /// The OAuth grant whose token opened the session, when one did.
    pub grant: Option<GrantBinding>,
    pub broadcast_audience: BroadcastAudience,
}

pub struct GrantBinding {
    pub client_id: String,
    /// Asked of the grant itself, so the session ends however the grant does.
    pub still_allowed: AccessCheck,
}

/// Read-only snapshot of a downstream HTTP session for operator inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownstreamSessionSnapshot {
    pub session_id: String,
    pub client_type: crate::types::ClientType,
    /// The OAuth client whose token opened the session, when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
    /// Seconds since the session was created.
    pub connected_seconds: u64,
    /// Seconds since the session was last active.
    pub idle_seconds: u64,
    /// Configured inactivity timeout in seconds.
    pub timeout_seconds: u64,
}
