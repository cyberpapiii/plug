//! Protocol-version policy shared by Plug's downstream transports.

use rmcp::ErrorData as McpError;
use rmcp::model::ProtocolVersion;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// The legacy revision: every upstream and every legacy downstream speaks it.
pub const SUPPORTED_PROTOCOL_VERSION: &str = "2025-11-25";
/// The stateless 2026-07-28 revision, served downstream only while
/// `http.modern_downstream_enabled` is on.
pub const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";
/// SEP-2322 discriminator for a fully materialized result. A proxied upstream
/// result carries no pagination or task state, so this is the value a modern
/// client would infer from an absent field on an earlier-revision server.
pub const RESULT_TYPE_COMPLETE: &str = "complete";
/// SEP-2322 discriminator for a result that asks the client for input first.
pub const RESULT_TYPE_INPUT_REQUIRED: &str = "input_required";

/// The `_meta` key a modern message declares its protocol version under.
pub const PROTOCOL_VERSION_META_KEY: &str = "io.modelcontextprotocol/protocolVersion";

/// The protocol versions a JSON-RPC message declares in its body.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeclaredVersions<'a> {
    /// Under [`PROTOCOL_VERSION_META_KEY`] in `params._meta`.
    pub meta: Option<&'a str>,
    /// An `initialize` request's `params.protocolVersion`.
    pub initialize: Option<&'a str>,
}

impl<'a> DeclaredVersions<'a> {
    pub fn of(value: &'a serde_json::Value) -> Self {
        let params = value.get("params");
        let initialize =
            value.get("method").and_then(serde_json::Value::as_str) == Some("initialize");
        Self {
            meta: params
                .and_then(|params| params.get("_meta"))
                .and_then(|meta| meta.get(PROTOCOL_VERSION_META_KEY))
                .and_then(serde_json::Value::as_str),
            initialize: params
                .filter(|_| initialize)
                .and_then(|params| params.get("protocolVersion"))
                .and_then(serde_json::Value::as_str),
        }
    }
}

/// Why the versions an HTTP request declares do not settle its era.
#[derive(Debug, Clone, PartialEq)]
pub enum EraRefusal {
    /// A JSON-RPC error, for a request while the modern era is served.
    Rpc(McpError),
    /// Plain text, for anything else.
    Text(String),
}

/// Classify an HTTP JSON-RPC envelope before any era-specific rewriting or
/// typed deserialization occurs. `modern_enabled` is whether this listener
/// serves the modern era.
pub fn classify_http_request_era(
    value: &serde_json::Value,
    header_version: Option<&str>,
    modern_enabled: bool,
) -> Result<ProtocolEra, EraRefusal> {
    const DISAGREE: &str = "MCP protocol version header and body metadata disagree";
    let method = value.get("method").and_then(serde_json::Value::as_str);
    let DeclaredVersions {
        meta: meta_version,
        initialize: initialize_version,
    } = DeclaredVersions::of(value);

    if modern_enabled
        && value.get("id").is_some()
        && let Some(header) = header_version
    {
        if meta_version.is_some_and(|meta| meta != header) {
            return Err(EraRefusal::Rpc(McpError::new(
                rmcp::model::ErrorCode::HEADER_MISMATCH,
                DISAGREE,
                None,
            )));
        }
        if meta_version.is_some()
            && header != SUPPORTED_PROTOCOL_VERSION
            && header != MODERN_PROTOCOL_VERSION
        {
            let requested = serde_json::from_value(serde_json::json!(header))
                .map_err(|_| EraRefusal::Text("invalid protocol version".to_string()))?;
            return Err(EraRefusal::Rpc(McpError::unsupported_protocol_version(
                requested,
                &supported_downstream_protocol_versions(true),
            )));
        }
        if header == MODERN_PROTOCOL_VERSION
            && (meta_version.is_none() || !has_modern_metadata(value))
        {
            return Err(EraRefusal::Rpc(McpError::invalid_params(
                "missing or invalid modern request metadata",
                None,
            )));
        }
    }

    let declared = [header_version, meta_version, initialize_version]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    if let Some(first) = declared.first()
        && declared.iter().any(|version| version != first)
    {
        return Err(EraRefusal::Text(DISAGREE.to_string()));
    }

    let modern = method == Some("server/discover")
        || declared
            .first()
            .is_some_and(|version| *version == MODERN_PROTOCOL_VERSION);
    if modern {
        if header_version != Some(MODERN_PROTOCOL_VERSION) {
            return Err(EraRefusal::Text(
                "modern requests require MCP-Protocol-Version: 2026-07-28".to_string(),
            ));
        }
        if value.get("id").is_some() && meta_version != Some(MODERN_PROTOCOL_VERSION) {
            return Err(EraRefusal::Text(
                "modern requests require matching protocolVersion in params._meta".to_string(),
            ));
        }
        return Ok(ProtocolEra::Modern);
    }
    Ok(ProtocolEra::Legacy)
}

/// Whether `params._meta` has every key a modern request must carry.
fn has_modern_metadata(value: &serde_json::Value) -> bool {
    value
        .pointer("/params/_meta")
        .and_then(|meta| {
            serde_json::from_value::<rmcp::model::RequestMetaObject>(meta.clone()).ok()
        })
        .is_some_and(|meta| {
            meta.missing_required_keys(&ProtocolEra::Modern.version())
                .is_empty()
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProtocolEra {
    Legacy,
    Modern,
}

impl ProtocolEra {
    /// The era a negotiated or declared version belongs to. Anything but the
    /// modern revision is served as legacy.
    pub fn of(version: &str) -> Self {
        if version == MODERN_PROTOCOL_VERSION {
            Self::Modern
        } else {
            Self::Legacy
        }
    }

    pub fn from_version(version: &ProtocolVersion) -> Self {
        Self::of(version.as_str())
    }

    pub fn version_str(self) -> &'static str {
        match self {
            Self::Legacy => SUPPORTED_PROTOCOL_VERSION,
            Self::Modern => MODERN_PROTOCOL_VERSION,
        }
    }

    pub fn version(self) -> ProtocolVersion {
        serde_json::from_value(serde_json::Value::String(self.version_str().to_string()))
            .expect("Plug's protocol versions must parse")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientMetadata {
    pub name: Arc<str>,
    pub version: Arc<str>,
}

impl ClientMetadata {
    /// Name and version joined for operator display. Never used for routing.
    pub fn display_label(&self) -> String {
        if self.version.is_empty() {
            self.name.to_string()
        } else {
            format!("{} {}", self.name, self.version)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolOutcome {
    AuthorizationRequired,
    UpstreamUnavailable,
    UnsupportedBridge,
    RetryableTransition,
    Cancelled,
    ExpiredContinuation,
    PermissionDenied,
    QuotaExceeded,
}

/// The JSON-RPC code for a caller that has not proved it may do this: a
/// missing or rejected credential, or an events client without a grant.
pub const AUTHORIZATION_REQUIRED_CODE: i32 = -32001;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutcomeEncoding {
    pub code: i32,
    pub kind: ProtocolOutcome,
    pub message: &'static str,
    pub retryable: bool,
}

impl ProtocolOutcome {
    pub fn encode(self, era: ProtocolEra) -> OutcomeEncoding {
        let (legacy_code, modern_code, message, retryable) = match self {
            Self::AuthorizationRequired => (
                AUTHORIZATION_REQUIRED_CODE,
                AUTHORIZATION_REQUIRED_CODE,
                "authorization required",
                false,
            ),
            Self::UpstreamUnavailable => (-32002, -32002, "upstream unavailable", true),
            Self::UnsupportedBridge => (-32601, -32601, "unsupported protocol bridge", false),
            Self::RetryableTransition => (-32003, -32003, "retryable transition", true),
            Self::Cancelled => (-32800, -32800, "request cancelled", false),
            Self::ExpiredContinuation => (-32004, -32004, "continuation expired", false),
            Self::PermissionDenied => (-32005, -32005, "permission denied", false),
            Self::QuotaExceeded => (-32007, -32007, "quota exceeded", true),
        };
        OutcomeEncoding {
            code: match era {
                ProtocolEra::Legacy => legacy_code,
                ProtocolEra::Modern => modern_code,
            },
            kind: self,
            message,
            retryable,
        }
    }

    pub fn into_error(self, era: ProtocolEra) -> McpError {
        let encoded = self.encode(era);
        McpError::new(
            rmcp::model::ErrorCode(encoded.code),
            encoded.message,
            Some(serde_json::json!({
                "kind": encoded.kind,
                "retryable": encoded.retryable,
            })),
        )
    }
}

pub fn supported_protocol_version() -> ProtocolVersion {
    ProtocolEra::Legacy.version()
}

/// Every downstream protocol revision Plug will speak, oldest first.
///
/// `plug connect` answers version negotiation and the dispatcher answers
/// `server/discover` from this one list. Legacy belongs in it: the same
/// listener still serves `2025-11-25` through `initialize`.
pub fn supported_downstream_protocol_versions(modern_enabled: bool) -> Vec<ProtocolVersion> {
    let mut versions = vec![supported_protocol_version()];
    if modern_enabled {
        versions.push(ProtocolEra::Modern.version());
    }
    versions
}

pub const LEGACY_TASKS_CAPABILITY_KEY: &str = "plug.dev/legacy-tasks";
pub const LEGACY_TASK_REQUEST_KEY: &str = "plug.dev/legacy-task";

pub fn legacy_tasks_capability(capabilities: &rmcp::model::ServerCapabilities) -> bool {
    capabilities
        .experimental
        .as_ref()
        .is_some_and(|value| value.contains_key(LEGACY_TASKS_CAPABILITY_KEY))
}

/// What [`rewrite_legacy_request`] puts before the method of a SEP-1686 task
/// request so RMCP 3.x can parse it. The dispatcher takes it off again.
pub const LEGACY_METHOD_PREFIX: &str = "plug/legacy/";

/// Rewrite removed SEP-1686 task syntax into private extension syntax before
/// RMCP 3.x performs typed deserialization. Adapter output performs the inverse.
pub fn rewrite_legacy_request(value: &mut serde_json::Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let method = object
        .get("method")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    if let Some(method) = method {
        if matches!(
            method.as_str(),
            "tasks/list" | "tasks/get" | "tasks/result" | "tasks/cancel"
        ) {
            object.insert(
                "method".into(),
                serde_json::Value::String(format!("{LEGACY_METHOD_PREFIX}{method}")),
            );
        }
        if method == "tools/call"
            && let Some(params) = object.get_mut("params")
        {
            rewrite_legacy_call_params(params);
        }
        if method == "initialize"
            && let Some(capabilities) = object
                .get_mut("params")
                .and_then(|value| value.get_mut("capabilities"))
                .and_then(serde_json::Value::as_object_mut)
            && let Some(tasks) = capabilities.remove("tasks")
        {
            capabilities
                .entry("extensions")
                .or_insert_with(|| serde_json::json!({}))[rmcp::model::TASKS_EXTENSION_ID] =
                serde_json::json!({});
            capabilities
                .entry("experimental")
                .or_insert_with(|| serde_json::json!({}))[LEGACY_TASKS_CAPABILITY_KEY] = tasks;
        }
    }
}

/// Rewrite the removed SEP-1686 `task` parameter on a bare tools/call params
/// object. HTTP calls [`rewrite_legacy_request`] on a complete JSON-RPC
/// envelope; the dispatcher sees params without one.
pub fn rewrite_legacy_call_params(value: &mut serde_json::Value) {
    let Some(params) = value.as_object_mut() else {
        return;
    };
    if let Some(task) = params.remove("task") {
        params
            .entry("_meta")
            .or_insert_with(|| serde_json::json!({}))[LEGACY_TASK_REQUEST_KEY] = task;
    }
}

/// Restore the pre-3.x wire vocabulary after RMCP has produced a response.
pub fn rewrite_legacy_response(value: &mut serde_json::Value, task_response: bool) {
    let Some(result) = value.get_mut("result") else {
        return;
    };
    rewrite_legacy_result(result, task_response);
}

/// Restore the pre-3.x vocabulary on a bare MCP result payload.
///
/// HTTP responses wrap this payload in JSON-RPC and use
/// [`rewrite_legacy_response`]. The daemon's internal IPC MCP bridge carries the
/// result object directly, so it needs the same conversion without an envelope.
pub fn rewrite_legacy_result(value: &mut serde_json::Value, task_response: bool) {
    let Some(result) = value.as_object_mut() else {
        return;
    };

    // `resultType` was introduced by the 2026 lifecycle. RMCP 3.x populates it
    // on paginated results even while Plug deliberately negotiates 2025-11-25.
    // Never expose that modern-only discriminator on a legacy connection.
    result.remove("resultType");
    // Synthesized catalog pages carry modern cache directives for 2026 clients.
    // Legacy peers must not see ttlMs / cacheScope on ordinary list results.
    result.remove("ttlMs");
    result.remove("cacheScope");

    if task_response
        && let Some(task) = result
            .get_mut("task")
            .and_then(serde_json::Value::as_object_mut)
    {
        if let Some(value) = task.remove("ttlMs") {
            task.insert("ttl".into(), value);
        }
        if let Some(value) = task.remove("pollIntervalMs") {
            task.insert("pollInterval".into(), value);
        }
    }
    if let Some(capabilities) = result
        .get_mut("capabilities")
        .and_then(serde_json::Value::as_object_mut)
    {
        let remove_extensions = capabilities
            .get_mut("extensions")
            .and_then(serde_json::Value::as_object_mut)
            .is_some_and(|extensions| {
                extensions.remove(rmcp::model::TASKS_EXTENSION_ID);
                extensions.is_empty()
            });
        if remove_extensions {
            capabilities.remove("extensions");
        }
        let (tasks, remove_experimental) = capabilities
            .get_mut("experimental")
            .and_then(serde_json::Value::as_object_mut)
            .map(|experimental| {
                let tasks = experimental.remove(LEGACY_TASKS_CAPABILITY_KEY);
                (tasks, experimental.is_empty())
            })
            .unwrap_or((None, false));
        if let Some(tasks) = tasks {
            capabilities.insert("tasks".into(), tasks);
        }
        if remove_experimental {
            capabilities.remove("experimental");
        }
    }
}

/// Complete the 2026 wire vocabulary on a response bound for a modern peer.
///
/// Protocol revision `2026-07-28` makes `resultType` mandatory on every result,
/// and the absent-means-complete bridge that clients apply is scoped to servers
/// on earlier revisions. Plug advertises `2026-07-28` downstream while
/// deliberately negotiating `2025-11-25` with its upstreams, so a proxied result
/// reaches this seam without the discriminator and a strict modern client
/// rejects the whole response. A result that carries no pagination or task state
/// is complete by definition, which is the meaning the bridge would have given
/// it anyway.
pub fn rewrite_modern_response(value: &mut serde_json::Value) {
    let Some(result) = value.get_mut("result") else {
        return;
    };
    rewrite_modern_result(result);
}

/// Same conversion as [`rewrite_modern_response`] on a bare MCP result payload,
/// for callers that hold the result without its JSON-RPC envelope.
pub fn rewrite_modern_result(value: &mut serde_json::Value) {
    let Some(result) = value.as_object_mut() else {
        return;
    };
    result
        .entry("resultType")
        .or_insert_with(|| serde_json::Value::String(RESULT_TYPE_COMPLETE.to_string()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn era_versions_are_the_revisions_rmcp_names() {
        assert_eq!(ProtocolEra::Legacy.version(), ProtocolVersion::V_2025_11_25);
        assert_eq!(ProtocolEra::Modern.version(), ProtocolVersion::V_2026_07_28);
        assert_eq!(
            ProtocolEra::from_version(&ProtocolVersion::V_2026_07_28),
            ProtocolEra::Modern
        );
        assert_eq!(ProtocolEra::of("2025-06-18"), ProtocolEra::Legacy);
    }

    #[test]
    fn outcome_error_preserves_custom_protocol_code() {
        let error = ProtocolOutcome::QuotaExceeded.into_error(ProtocolEra::Legacy);
        assert_eq!(error.code, rmcp::model::ErrorCode(-32007));
        assert_eq!(error.data.unwrap()["kind"], "quota_exceeded");
    }

    #[test]
    fn http_era_classification_requires_consistent_modern_declarations() {
        let modern = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28"
                }
            }
        });
        assert_eq!(
            classify_http_request_era(&modern, Some("2026-07-28"), false),
            Ok(ProtocolEra::Modern)
        );
        assert!(matches!(
            classify_http_request_era(&modern, Some("2025-11-25"), false),
            Err(EraRefusal::Text(reason)) if reason.contains("disagree")
        ));
    }

    #[test]
    fn legacy_http_classification_does_not_require_inline_metadata() {
        let legacy = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        });
        assert_eq!(
            classify_http_request_era(&legacy, Some(SUPPORTED_PROTOCOL_VERSION), false),
            Ok(ProtocolEra::Legacy)
        );
    }

    #[test]
    fn modern_notification_uses_transport_version_without_request_metadata() {
        let notification = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 7 }
        });
        assert_eq!(
            classify_http_request_era(&notification, Some(MODERN_PROTOCOL_VERSION), false),
            Ok(ProtocolEra::Modern)
        );
    }

    #[test]
    fn legacy_capability_rewrite_removes_modern_tasks_extension() {
        let mut value = serde_json::json!({
            "capabilities": {
                "extensions": {
                    "io.modelcontextprotocol/tasks": {}
                },
                "experimental": {
                    "plug.dev/legacy-tasks": {}
                }
            }
        });

        rewrite_legacy_result(&mut value, false);

        assert_eq!(value["capabilities"]["tasks"], serde_json::json!({}));
        assert!(value["capabilities"].get("extensions").is_none());
        assert!(value["capabilities"].get("experimental").is_none());
    }

    #[test]
    fn legacy_result_rewrite_strips_modern_catalog_cache_directives() {
        let mut value = serde_json::json!({
            "resultType": "complete",
            "ttlMs": 0,
            "cacheScope": "private",
            "tools": []
        });

        rewrite_legacy_result(&mut value, false);

        assert!(value.get("resultType").is_none());
        assert!(value.get("ttlMs").is_none());
        assert!(value.get("cacheScope").is_none());
        assert_eq!(value["tools"], serde_json::json!([]));
    }

    #[test]
    fn modern_response_rewrite_completes_a_proxied_legacy_result() {
        let mut value = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "content": [{"type": "text", "text": "ok"}],
                "isError": false
            }
        });

        rewrite_modern_response(&mut value);

        assert_eq!(value["result"]["resultType"], RESULT_TYPE_COMPLETE);
        assert_eq!(value["result"]["isError"], serde_json::json!(false));
    }

    #[test]
    fn modern_response_rewrite_preserves_a_meaningful_discriminator() {
        let mut value = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"resultType": "input_required", "message": "pick one"}
        });

        rewrite_modern_response(&mut value);

        assert_eq!(value["result"]["resultType"], "input_required");
    }

    #[test]
    fn modern_response_rewrite_leaves_errors_alone() {
        let mut value = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {"code": -32601, "message": "method not found"}
        });

        rewrite_modern_response(&mut value);

        assert!(value.get("result").is_none());
        assert!(value["error"].get("resultType").is_none());
    }
}
