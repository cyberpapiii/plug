mod stateful;

use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub(crate) use stateful::SessionEnd;
pub use stateful::SessionStore;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("session not found")]
    NotFound,
    #[error("too many sessions")]
    TooMany,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseMessage {
    serialized: Arc<str>,
    replay_key: Option<SseReplayKey>,
}

/// Names an event that is withdrawn before its session ends, such as a reverse
/// request once its response arrives.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SseReplayKey {
    ReverseRequest(i64),
}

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

/// Which class of broadcast a notification belongs to. A targeted notification
/// has none: it answers a request the session made, and the gate that admitted
/// the request authorized the reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroadcastKind {
    ToolList,
    ResourceList,
    PromptList,
    /// Log output. It carries whatever an upstream server chose to log, from
    /// servers the receiver may hold no scope for, so it is gated like the
    /// rest.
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
/// Recorded when the session opens, because only the request has the
/// principal and its scopes; the fan-out task is shared by every session and
/// has none of it. The default denies everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BroadcastAudience {
    pub tools: bool,
    pub resources: bool,
    pub prompts: bool,
    pub logging: bool,
}

impl BroadcastAudience {
    /// What a caller with no scopes to limit it, or with all of them, may hear.
    /// Never a default.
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

/// Everything a session is opened with. A session is never in the store
/// without it.
#[derive(Default)]
pub struct OpenSession {
    /// The one server it reaches, or `None` for all of them.
    pub server: Option<String>,
    pub client_type: crate::types::ClientType,
    /// What its client declared at `initialize`.
    pub capabilities: rmcp::model::ClientCapabilities,
    pub caller: SessionCaller,
}

/// Who a session answers to.
#[derive(Default)]
pub struct SessionCaller {
    /// The OAuth grant whose token opened the session, when one did.
    pub grant: Option<GrantBinding>,
    pub broadcast_audience: BroadcastAudience,
}

pub struct GrantBinding {
    pub client_id: String,
    /// Asked of the grant itself, so the session ends however the grant does.
    pub still_allowed: AccessCheck,
}

/// A session as the operator is shown it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownstreamSessionSnapshot {
    pub session_id: String,
    pub client_type: crate::types::ClientType,
    /// The OAuth client whose token opened the session, when one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
    pub connected_seconds: u64,
    pub idle_seconds: u64,
    pub timeout_seconds: u64,
}
