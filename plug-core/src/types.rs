use serde::{Deserialize, Serialize};
use std::fmt;
use uuid::Uuid;

use rmcp::model::Icon;

pub use crate::extension_envelope::{ExtensionEnvelope, ExtensionEnvelopeError};

/// Stable, authorization-grade identity for a downstream caller.
///
/// The enum tag is part of the identity boundary: values from different trust
/// domains can never compare equal even when their display strings match.
/// Self-reported MCP client metadata and session ids are deliberately absent.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PrincipalId {
    DownstreamOauth {
        issuer: String,
        client_id: String,
        resource: String,
    },
    ConfiguredCredential {
        config_id: String,
        generation: u64,
    },
    /// A caller that proved nothing, counted only for quotas.
    Anonymous {
        instance_id: Uuid,
    },
    DaemonIpc {
        registry_id: Uuid,
    },
}

impl PrincipalId {
    pub fn downstream_oauth(
        issuer: impl Into<String>,
        client_id: impl Into<String>,
        resource: impl Into<String>,
    ) -> Self {
        Self::DownstreamOauth {
            issuer: issuer.into(),
            client_id: client_id.into(),
            resource: resource.into(),
        }
    }

    pub fn configured_credential(config_id: impl Into<String>, generation: u64) -> Self {
        Self::ConfiguredCredential {
            config_id: config_id.into(),
            generation,
        }
    }

    pub fn anonymous(instance_id: Uuid) -> Self {
        Self::Anonymous { instance_id }
    }

    pub fn daemon_ipc(registry_id: Uuid) -> Self {
        Self::DaemonIpc { registry_id }
    }

    /// Stable opaque key suitable for ownership indexes and logs. The
    /// canonical principal fields themselves are never exposed.
    pub fn owner_key(&self) -> String {
        use sha2::{Digest, Sha256};
        let encoded = serde_json::to_vec(self).expect("PrincipalId serialization cannot fail");
        let digest = Sha256::digest(encoded);
        format!("principal:{digest:x}")
    }
}

/// A string that `Debug` and `Display` redact.
///
/// `Serialize` writes the plain value, since `config.toml` is saved through
/// it. Never serialize a `Config`, or anything else holding a `SecretString`,
/// into logs, IPC diagnostics or status output.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[REDACTED]")
    }
}

impl From<String> for SecretString {
    fn from(s: String) -> Self {
        Self(s)
    }
}

#[cfg(test)]
mod tests {
    use super::{PrincipalId, SecretString};
    use uuid::Uuid;
    #[test]
    fn principal_tags_prevent_cross_domain_collisions() {
        let id = Uuid::from_u128(7);
        assert_ne!(PrincipalId::anonymous(id), PrincipalId::daemon_ipc(id));
    }

    #[test]
    fn credential_rotation_rules_are_explicit_in_identity() {
        assert_eq!(
            PrincipalId::downstream_oauth("issuer", "client", "resource"),
            PrincipalId::downstream_oauth("issuer", "client", "resource")
        );
        assert_ne!(
            PrincipalId::configured_credential("key", 1),
            PrincipalId::configured_credential("key", 2)
        );
    }

    #[test]
    fn secret_string_display_is_redacted() {
        let secret = SecretString::from("super-secret".to_string());
        assert_eq!(format!("{secret}"), "[REDACTED]");
    }

    /// Saving the config depends on `Serialize` writing the plain value.
    #[test]
    fn secret_string_serialize_is_plaintext_but_debug_is_redacted() {
        let secret = SecretString::from("value".to_string());
        assert_eq!(serde_json::to_string(&secret).unwrap(), "\"value\"");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
    }

    #[test]
    fn three_failed_checks_degrade_six_fail_and_successes_climb_back() {
        use super::{HealthState, ServerHealth};
        let mut state = HealthState::new();
        let after: Vec<ServerHealth> = (0..6)
            .map(|_| {
                state.record_failure();
                state.health
            })
            .collect();
        use ServerHealth::{Degraded, Failed, Healthy};
        assert_eq!(
            after,
            [Healthy, Healthy, Degraded, Degraded, Degraded, Failed]
        );
        assert_eq!(
            state.consecutive_failures,
            HealthState::failed().consecutive_failures
        );
        state.record_success();
        assert_eq!(state.health, Degraded);
        state.record_success();
        assert_eq!(state.health, Healthy);
    }

    #[test]
    fn auth_required_is_sticky_on_success() {
        use super::{HealthState, ServerHealth};
        let mut state = HealthState {
            health: ServerHealth::AuthRequired,
            consecutive_failures: 0,
        };
        let changed = state.record_success();
        assert!(!changed);
        assert_eq!(state.health, ServerHealth::AuthRequired);
    }

    #[test]
    fn auth_required_is_sticky_on_failure() {
        use super::{HealthState, ServerHealth};
        let mut state = HealthState {
            health: ServerHealth::AuthRequired,
            consecutive_failures: 0,
        };
        let changed = state.record_failure();
        assert!(!changed);
        assert_eq!(state.health, ServerHealth::AuthRequired);
    }

    #[test]
    fn auth_required_is_not_routable() {
        use super::ServerHealth;
        assert!(!ServerHealth::AuthRequired.is_routable());
    }

    #[test]
    fn availability_serializes_lowercase() {
        use super::Availability;
        assert_eq!(
            serde_json::to_value(Availability::Healthy).unwrap(),
            serde_json::json!("healthy")
        );
        assert_eq!(
            serde_json::to_value(Availability::Degraded).unwrap(),
            serde_json::json!("degraded")
        );
        assert_eq!(
            serde_json::to_value(Availability::Absent).unwrap(),
            serde_json::json!("absent")
        );
    }

    #[test]
    fn server_status_missing_availability_deserializes_as_healthy() {
        use super::{Availability, ServerHealth, ServerStatus};
        // An older daemon's JSON without the `availability` key must still
        // deserialize (schema stability), defaulting to healthy.
        let json = serde_json::json!({
            "server_id": "legacy",
            "health": "Healthy",
            "tool_count": 3,
            "auth_status": "none"
        });
        let status: ServerStatus = serde_json::from_value(json).unwrap();
        assert_eq!(status.availability, Availability::Healthy);
        assert_eq!(status.health, ServerHealth::Healthy);
    }

    #[test]
    fn server_status_roundtrips_degraded_availability() {
        use super::{Availability, ServerHealth, ServerStatus};
        let status = ServerStatus {
            server_id: "imessage".to_string(),
            health: ServerHealth::Healthy,
            tool_count: 1,
            auth_status: "none".to_string(),
            upstream: None,
            metrics: None,
            availability: Availability::Degraded,
            protocol_note: None,
            selected_protocol_era: None,
            selected_protocol_version: None,
            error: None,
            last_seen: None,
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["availability"], serde_json::json!("degraded"));
        let back: ServerStatus = serde_json::from_value(value).unwrap();
        assert_eq!(back.availability, Availability::Degraded);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClientType {
    ClaudeCode,
    ClaudeDesktop,
    Cursor,
    /// Devin Desktop and the Devin CLI, formerly Windsurf. Cascade, the
    /// desktop app's legacy agent, still introduces itself as
    /// `windsurf-client`.
    Devin,
    VSCodeCopilot,
    /// GitHub's terminal agent. It shares a config file with VS Code but
    /// not VS Code's tool ceiling in `clients::TOOL_LIMITS`.
    CopilotCli,
    GeminiCli,
    CodexCli,
    /// xAI's coding agent CLI.
    GrokBuild,
    /// xAI's desktop agent. It reaches Plug over the public internet only, so
    /// it has no link target and shows up as a remote client.
    GrokBot,
    OpenCode,
    Zed,
    #[default]
    Unknown,
}

/// Operator-facing lazy discovery setting stored in config.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LazyToolSetting {
    /// Let plug choose from the client capability matrix.
    #[default]
    Auto,
    /// Expose the full normal routed tool catalog, subject to existing client limits.
    Standard,
    /// Let the downstream client use its own native lazy/deferred tool mechanism.
    Native,
    /// Use plug's bridge tools to search, load, evict, then direct-call loaded tools.
    Bridge,
}

impl LazyToolSetting {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Standard => "standard",
            Self::Native => "native",
            Self::Bridge => "bridge",
        }
    }
}

/// Concrete lazy discovery mode after defaults and overrides are resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LazyToolMode {
    Standard,
    Native,
    Bridge,
}

impl LazyToolMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Native => "native",
            Self::Bridge => "bridge",
        }
    }
}

/// Why a lazy discovery mode was selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LazyToolModeOrigin {
    ClientOverride,
    GlobalOverride,
    LegacyMetaToolMode,
    AutoDefault,
}

impl LazyToolModeOrigin {
    pub fn label(&self) -> &'static str {
        match self {
            Self::ClientOverride => "client_override",
            Self::GlobalOverride => "global_override",
            Self::LegacyMetaToolMode => "legacy_meta_tool_mode",
            Self::AutoDefault => "auto_default",
        }
    }
}

/// Resolved lazy discovery policy for a client target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedLazyToolPolicy {
    pub mode: LazyToolMode,
    pub origin: LazyToolModeOrigin,
    pub reason: String,
}

impl ResolvedLazyToolPolicy {
    pub fn new(mode: LazyToolMode, origin: LazyToolModeOrigin, reason: impl Into<String>) -> Self {
        Self {
            mode,
            origin,
            reason: reason.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerHealth {
    Healthy,
    /// Server is responding but with degraded performance (timeouts, partial failures).
    Degraded,
    Failed,
    /// OAuth credentials missing or refresh failed. Server awaits re-auth.
    AuthRequired,
}

impl ServerHealth {
    pub fn is_routable(&self) -> bool {
        matches!(self, ServerHealth::Healthy | ServerHealth::Degraded)
    }
}

/// What the merged catalog serves for an upstream. [`ServerHealth`] is about
/// the connection, so the two can differ: a routable server whose listing
/// timed out is `Healthy` there and `Degraded` here.
///
/// `Degraded` keeps the entries last listed, if any, and resource
/// subscriptions. `Absent` is a server that was removed, failed, or awaits
/// sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Availability {
    #[default]
    Healthy,
    Degraded,
    Absent,
}

/// Health, moved by a run of failed checks and by single successes.
/// `AuthRequired` stays until something else clears it.
#[derive(Debug, Clone)]
pub struct HealthState {
    pub health: ServerHealth,
    pub consecutive_failures: u32,
}

impl HealthState {
    const DEGRADED_AFTER: u32 = 3;
    const FAILED_AFTER: u32 = 6;

    pub fn new() -> Self {
        Self {
            health: ServerHealth::Healthy,
            consecutive_failures: 0,
        }
    }

    /// The state of a server that is down: what a run of failed checks
    /// would have reached.
    pub fn failed() -> Self {
        Self {
            health: ServerHealth::Failed,
            consecutive_failures: Self::FAILED_AFTER,
        }
    }

    pub fn auth_required() -> Self {
        Self {
            health: ServerHealth::AuthRequired,
            consecutive_failures: 0,
        }
    }

    /// Returns whether the health changed.
    pub fn record_success(&mut self) -> bool {
        self.consecutive_failures = 0;
        let old = self.health;
        self.health = match old {
            ServerHealth::Healthy => ServerHealth::Healthy,
            ServerHealth::Degraded => ServerHealth::Healthy,
            ServerHealth::Failed => ServerHealth::Degraded,
            ServerHealth::AuthRequired => ServerHealth::AuthRequired,
        };
        old != self.health
    }

    /// Returns whether the health changed.
    pub fn record_failure(&mut self) -> bool {
        self.consecutive_failures += 1;
        let old = self.health;
        self.health = match old {
            ServerHealth::Healthy => {
                if self.consecutive_failures >= Self::DEGRADED_AFTER {
                    ServerHealth::Degraded
                } else {
                    ServerHealth::Healthy
                }
            }
            ServerHealth::Degraded => {
                if self.consecutive_failures >= Self::FAILED_AFTER {
                    ServerHealth::Failed
                } else {
                    ServerHealth::Degraded
                }
            }
            ServerHealth::Failed => ServerHealth::Failed,
            ServerHealth::AuthRequired => ServerHealth::AuthRequired,
        };
        old != self.health
    }
}

impl Default for HealthState {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-upstream operability metrics, surfaced to operators via
/// `plug status --output json`. Read-side only — nothing acts on these.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct UpstreamMetricsSnapshot {
    pub call_count: u64,
    pub error_count: u64,
    pub last_latency_ms: u64,
    /// Since when this upstream has been failing, in Unix seconds; `null` when
    /// the last call succeeded.
    #[serde(default)]
    pub degraded_since_epoch_secs: Option<u64>,
    /// Circuit-breaker state: `"closed"`, `"open"`, or `"half-open"`.
    pub circuit_state: String,
    /// Restarts since start, by recovery or supervision.
    #[serde(default)]
    pub restart_count: u64,
    /// The most recent supervised restart, in Unix seconds.
    #[serde(default)]
    pub last_restart_epoch_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerStatus {
    pub server_id: String,
    pub health: ServerHealth,
    pub tool_count: usize,
    /// Auth mechanism in use: `"bearer"`, `"oauth"`, `"auth-required"`, or `"none"`.
    #[serde(default = "default_auth_status")]
    pub auth_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<UpstreamServerMetadata>,
    /// `null` only for a server no longer routed.
    #[serde(default)]
    pub metrics: Option<UpstreamMetricsSnapshot>,
    /// `healthy` when an older daemon does not say.
    #[serde(default)]
    pub availability: Availability,
    /// Explanation of a legacy selection, without server-provided error text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_note: Option<String>,
    /// Protocol selected by the current live upstream connection. Both values
    /// are absent when no connection exists, so configured intent is never
    /// mistaken for runtime truth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_protocol_era: Option<crate::protocol::ProtocolEra>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_protocol_version: Option<String>,
    /// Why the server is not healthy: the error from its last failed start
    /// or reconnect, on one line with secrets redacted. Absent while healthy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip)]
    pub last_seen: Option<std::time::Instant>,
}

fn default_auth_status() -> String {
    "none".to_string()
}

/// Sanitized upstream implementation metadata captured from MCP initialize.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UpstreamServerMetadata {
    pub name: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icons: Option<Vec<Icon>>,
    /// Protocol selected by the live upstream connection. Additive so older
    /// daemon/operator JSON remains readable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_protocol_version: Option<String>,
}
