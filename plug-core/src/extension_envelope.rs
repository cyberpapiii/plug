//! One-way MCP `_meta` extension envelope and security validator.

use std::fmt;

use rmcp::model::MetaObject;

/// The only peer-controlled MCP `_meta` data Plug will retain or forward.
///
/// This is deliberately a one-way wire envelope, not a general map exposed to
/// policy code.  Authentication, ownership, routing, credentials, and
/// continuation state therefore cannot accidentally start consulting an
/// extension field in a later refactor.
#[derive(Clone, PartialEq)]
pub struct ExtensionEnvelope {
    meta: MetaObject,
    encoded_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionEnvelopeError {
    InvalidKey,
    ReservedNamespace,
    ControlShapedKey,
    SecretShapedValue,
    TooDeep,
    TooManyValues,
    TooLarge,
}

impl fmt::Display for ExtensionEnvelopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            Self::InvalidKey => "extension metadata contains an invalid key",
            Self::ReservedNamespace => "extension metadata uses Plug's reserved namespace",
            Self::ControlShapedKey => {
                "extension metadata uses an authentication or routing control key"
            }
            Self::SecretShapedValue => "extension metadata contains a secret-shaped value",
            Self::TooDeep => "extension metadata exceeds the nesting limit",
            Self::TooManyValues => "extension metadata exceeds the value-count limit",
            Self::TooLarge => "extension metadata exceeds the byte limit",
        };
        f.write_str(reason)
    }
}

impl std::error::Error for ExtensionEnvelopeError {}

impl fmt::Debug for ExtensionEnvelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtensionEnvelope")
            .field("field_count", &self.meta.len())
            .field("encoded_bytes", &self.encoded_bytes)
            .field("values", &"[REDACTED]")
            .finish()
    }
}

impl ExtensionEnvelope {
    pub const MAX_ENCODED_BYTES: usize = 16 * 1024;
    pub const MAX_DEPTH: usize = 8;
    pub const MAX_VALUES: usize = 128;

    /// Admit extension fields from a peer-owned `_meta` map.
    ///
    /// MCP core fields are intentionally omitted: RMCP and Plug's typed
    /// protocol adapters own them. Valid unprefixed fields are accepted but
    /// ignored; only safe vendor-prefixed extensions cross the proxy boundary.
    pub fn from_peer_meta(meta: Option<&MetaObject>) -> Result<Self, ExtensionEnvelopeError> {
        Self::from_peer_meta_with_reserved_policy(meta, false)
    }

    /// Catalog/result ingress strips peer attempts to claim Plug's namespace,
    /// while retaining other independently valid fields. Request ingress uses
    /// [`Self::from_peer_meta`] and rejects the same collision before effects.
    pub fn from_peer_catalog_meta(
        meta: Option<&MetaObject>,
    ) -> Result<Self, ExtensionEnvelopeError> {
        Self::from_peer_meta_with_reserved_policy(meta, true)
    }

    fn from_peer_meta_with_reserved_policy(
        meta: Option<&MetaObject>,
        strip_reserved: bool,
    ) -> Result<Self, ExtensionEnvelopeError> {
        let mut admitted = serde_json::Map::new();
        let Some(meta) = meta else {
            return Ok(Self {
                meta: MetaObject::new(),
                encoded_bytes: 2,
            });
        };

        let mut value_count = 0;
        for (key, value) in meta.iter() {
            if is_non_forwarded_meta_key(key) {
                if matches!(key.as_str(), "traceparent" | "tracestate" | "baggage") {
                    validate_trace_value(key, value)?;
                    admitted.insert(key.clone(), value.clone());
                }
                continue;
            }
            if strip_reserved && is_reserved_extension_key(key) {
                continue;
            }
            if validate_extension_key(key)? == ExtensionKeyDisposition::Ignore {
                continue;
            }
            // A bare `ui` that is not an object is somebody else's unprefixed
            // field, ignored like any other.
            if key == "ui" && !value.is_object() {
                continue;
            }
            if is_forwarded_mcp_extension_key(key) && !value.is_object() {
                return Err(ExtensionEnvelopeError::InvalidKey);
            }
            validate_value(value, 1, &mut value_count)?;
            admitted.insert(key.clone(), value.clone());
        }

        let encoded_bytes = serde_json::to_vec(&admitted)
            .map_err(|_| ExtensionEnvelopeError::TooLarge)?
            .len();
        if encoded_bytes > Self::MAX_ENCODED_BYTES {
            return Err(ExtensionEnvelopeError::TooLarge);
        }
        Ok(Self {
            meta: MetaObject::from(admitted),
            encoded_bytes,
        })
    }

    pub fn into_meta(self) -> Option<MetaObject> {
        (!self.meta.is_empty()).then_some(self.meta)
    }

    pub fn to_meta(&self) -> Option<MetaObject> {
        (!self.meta.is_empty()).then(|| self.meta.clone())
    }

    /// Exact serialized size used by aggregate retention budgets after the
    /// envelope has applied key, value, depth, and secret-shape policy.
    pub(crate) fn encoded_bytes(&self) -> usize {
        self.encoded_bytes
    }
}

/// Core fields that Plug must consume or ignore rather than forwarding as peer
/// extensions.
fn is_non_forwarded_meta_key(key: &str) -> bool {
    matches!(
        key,
        "progressToken"
            | "traceparent"
            | "tracestate"
            | "baggage"
            | crate::protocol::PROTOCOL_VERSION_META_KEY
            | "io.modelcontextprotocol/clientInfo"
            | "io.modelcontextprotocol/clientCapabilities"
            | "io.modelcontextprotocol/logLevel"
            | crate::protocol::LEGACY_TASK_REQUEST_KEY
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtensionKeyDisposition {
    Forward,
    Ignore,
}

/// Validate the MCP `_meta` key grammar and decide whether the value may cross
/// Plug's proxy boundary. MCP allows an optional prefix, so valid unprefixed
/// metadata is ignored rather than rejected. Third-party extensions need a
/// prefix to be forwarded.
fn validate_extension_key(key: &str) -> Result<ExtensionKeyDisposition, ExtensionEnvelopeError> {
    if is_reserved_extension_key(key) {
        return Err(ExtensionEnvelopeError::ReservedNamespace);
    }

    let Some((prefix, name)) = key.split_once('/') else {
        validate_meta_name(key)?;
        if is_forwarded_mcp_extension_key(key) {
            return Ok(ExtensionKeyDisposition::Forward);
        }
        return Ok(ExtensionKeyDisposition::Ignore);
    };
    if name.contains('/') || !valid_meta_prefix(prefix) {
        return Err(ExtensionEnvelopeError::InvalidKey);
    }
    validate_meta_name(name)?;
    if is_mcp_reserved_prefix(prefix) && !is_forwarded_mcp_extension_key(key) {
        return Ok(ExtensionKeyDisposition::Ignore);
    }
    if control_shaped_extension_name(name) {
        return Err(ExtensionEnvelopeError::ControlShapedKey);
    }
    Ok(ExtensionKeyDisposition::Forward)
}

/// MCP 2026 reserves any prefix whose second DNS label is `mcp` or
/// `modelcontextprotocol`. Unknown protocol-owned metadata must not be
/// interpreted as a vendor extension and forwarded across Plug's trust
/// boundary.
fn is_mcp_reserved_prefix(prefix: &str) -> bool {
    prefix.split('.').nth(1).is_some_and(|label| {
        label.eq_ignore_ascii_case("mcp") || label.eq_ignore_ascii_case("modelcontextprotocol")
    })
}

/// Official MCP extensions that Plug deliberately transports as opaque wire
/// metadata. Their object shape is checked at the ingress loop before they are
/// retained. MCP Apps puts its fields under the bare key `ui`, the one
/// unprefixed key that crosses.
fn is_forwarded_mcp_extension_key(key: &str) -> bool {
    matches!(
        key,
        "ui" | "io.modelcontextprotocol/ui" | "io.modelcontextprotocol/apps"
    )
}

fn valid_meta_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && prefix.split('.').all(|label| {
            let bytes = label.as_bytes();
            bytes.first().is_some_and(u8::is_ascii_alphabetic)
                && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
                && bytes
                    .iter()
                    .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        })
}

fn validate_meta_name(name: &str) -> Result<(), ExtensionEnvelopeError> {
    if name.is_empty() {
        return Ok(());
    }
    let bytes = name.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        || !bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        || !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'.' | b'_' | b'-'))
    {
        return Err(ExtensionEnvelopeError::InvalidKey);
    }
    Ok(())
}

fn control_shaped_extension_name(name: &str) -> bool {
    let mut words = Vec::new();
    let mut current = String::new();
    for character in name.chars() {
        if matches!(character, '.' | '_' | '-') {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        if character.is_ascii_uppercase() && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.push(character.to_ascii_lowercase());
    }
    if !current.is_empty() {
        words.push(current);
    }

    if words.iter().any(|word| {
        matches!(
            word.as_str(),
            "auth"
                | "authentication"
                | "authorization"
                | "authorize"
                | "oauth"
                | "token"
                | "password"
                | "secret"
                | "cookie"
                | "credential"
                | "credentials"
                | "principal"
                | "scope"
                | "scopes"
                | "route"
                | "routing"
                | "requeststate"
                | "continuation"
        )
    }) {
        return true;
    }

    let compact = words.concat();
    matches!(
        compact.as_str(),
        "accesstoken"
            | "refreshtoken"
            | "authtoken"
            | "apikey"
            | "privatekey"
            | "clientcredential"
            | "clientcredentials"
            | "requeststate"
    )
}

fn is_reserved_extension_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.starts_with("plug/")
        || lower.starts_with("plug.")
        || lower.starts_with("io.plug/")
        || lower.starts_with("com.plug/")
}

/// Check one W3C trace-context field, from MCP `_meta` or a mirrored HTTP
/// header.
pub(crate) fn validate_trace_value(
    key: &str,
    value: &serde_json::Value,
) -> Result<(), ExtensionEnvelopeError> {
    let Some(value) = value.as_str() else {
        return Err(ExtensionEnvelopeError::InvalidKey);
    };
    let limit = if key == "baggage" { 4096 } else { 512 };
    if value.len() > limit || value.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(ExtensionEnvelopeError::TooLarge);
    }
    if key == "traceparent" && !valid_traceparent(value) {
        return Err(ExtensionEnvelopeError::InvalidKey);
    }
    Ok(())
}

/// Validate the W3C trace-parent shape Plug admits from either MCP `_meta` or
/// mirrored HTTP headers.
pub(crate) fn valid_traceparent(value: &str) -> bool {
    let parts = value.split('-').collect::<Vec<_>>();
    parts.len() == 4
        && parts[0] == "00"
        && valid_trace_id(parts[1])
        && parts[2].len() == 16
        && parts[2].bytes().all(|byte| byte.is_ascii_hexdigit())
        && parts[2].bytes().any(|byte| byte != b'0')
        && parts[3].len() == 2
        && parts[3].bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A W3C trace id: 32 hex digits, not all zero.
pub(crate) fn valid_trace_id(value: &str) -> bool {
    value.len() == 32
        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        && value.bytes().any(|byte| byte != b'0')
}

fn validate_value(
    value: &serde_json::Value,
    depth: usize,
    count: &mut usize,
) -> Result<(), ExtensionEnvelopeError> {
    *count += 1;
    if *count > ExtensionEnvelope::MAX_VALUES {
        return Err(ExtensionEnvelopeError::TooManyValues);
    }
    if depth > ExtensionEnvelope::MAX_DEPTH {
        return Err(ExtensionEnvelopeError::TooDeep);
    }
    match value {
        serde_json::Value::String(value) if looks_secret_shaped(value) => {
            Err(ExtensionEnvelopeError::SecretShapedValue)
        }
        serde_json::Value::Array(values) => {
            for value in values {
                validate_value(value, depth + 1, count)?;
            }
            Ok(())
        }
        serde_json::Value::Object(values) => {
            for value in values.values() {
                validate_value(value, depth + 1, count)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn looks_secret_shaped(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.starts_with("bearer ")
        || lower.starts_with("basic ")
        || lower.starts_with("sk-")
        || lower.starts_with("ghp_")
        || lower.starts_with("github_pat_")
        || lower.starts_with("xoxb-")
        || lower.starts_with("ya29.")
        || value.contains("-----BEGIN PRIVATE KEY-----")
        || (value.split('.').count() == 3
            && value.len() >= 48
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')))
}

#[cfg(test)]
mod tests {
    use super::{ExtensionEnvelope, ExtensionEnvelopeError};
    use rmcp::model::MetaObject;

    fn meta(value: serde_json::Value) -> MetaObject {
        MetaObject::from(value.as_object().expect("object").clone())
    }

    #[test]
    fn extension_envelope_preserves_admitted_types_and_trace_context() {
        let source = meta(serde_json::json!({
            "acme.example/ui": {"enabled": true, "count": 2, "items": [null, "x"]},
            "traceparent": "00-0af7651916cd43dd8448eb211c80319c-00f067aa0ba902b7-01",
            "progressToken": "typed-core-field-is-not-forwarded"
        }));
        let admitted = ExtensionEnvelope::from_peer_meta(Some(&source))
            .unwrap()
            .into_meta()
            .unwrap();
        assert_eq!(
            admitted.get("acme.example/ui"),
            source.get("acme.example/ui")
        );
        assert_eq!(admitted.get("traceparent"), source.get("traceparent"));
        assert!(!admitted.contains_key("progressToken"));
    }

    #[test]
    fn extension_envelope_ignores_valid_unprefixed_metadata() {
        let source = meta(serde_json::json!({
            "threadId": "019fcd41-75ee-7573-a0d7-3be296f09c3a",
            "x-codex-turn-metadata": {
                "model": "gpt-5.6-sol",
                "reasoning_effort": "medium",
                "sandbox": "none",
                "session_id": "019fcd41-75ee-7573-a0d7-3be296f09c3a",
                "thread_id": "019fcd41-75ee-7573-a0d7-3be296f09c3a",
                "thread_source": "user",
                "turn_id": "019fcda7-4109-76f1-8676-c5e6417c93a1",
                "turn_started_at_unix_ms": 1785861718313_i64,
                "workspace_kind": "project",
                "workspaces": {
                    "/Users/example/project": {
                        "associated_remote_urls": {
                            "origin": "https://github.com/example/project.git"
                        },
                        "has_changes": true,
                        "latest_git_commit_hash": "01c88f16d442ee1a63d038e99da56a6f290a7cf6"
                    }
                }
            },
            "future-client-key": {"value": true},
            "": "empty names are valid and ignored"
        }));
        let admitted = ExtensionEnvelope::from_peer_meta(Some(&source))
            .expect("valid unprefixed metadata must not block a tool call");
        assert!(admitted.into_meta().is_none());
    }

    #[test]
    fn extension_envelope_ignores_unprefixed_without_dropping_namespaced_extensions() {
        let source = meta(serde_json::json!({
            "x-client-local": {"private": true},
            "acme.example/value": {"forwarded": true}
        }));
        let admitted = ExtensionEnvelope::from_peer_meta(Some(&source))
            .unwrap()
            .into_meta()
            .unwrap();
        assert_eq!(admitted.len(), 1);
        assert_eq!(
            admitted.get("acme.example/value"),
            Some(&serde_json::json!({"forwarded": true}))
        );
    }

    #[test]
    fn extension_envelope_rejects_reserved_and_control_namespaces() {
        for (value, expected) in [
            (
                serde_json::json!({"plug.dev/legacy-task-support": true}),
                ExtensionEnvelopeError::ReservedNamespace,
            ),
            (
                serde_json::json!({"evil.example/authorization": "not-even-used"}),
                ExtensionEnvelopeError::ControlShapedKey,
            ),
            (
                serde_json::json!({"bad prefix/value": true}),
                ExtensionEnvelopeError::InvalidKey,
            ),
        ] {
            assert_eq!(
                ExtensionEnvelope::from_peer_meta(Some(&meta(value))).unwrap_err(),
                expected
            );
        }
    }

    #[test]
    fn extension_envelope_enforces_spec_key_grammar() {
        for key in [
            "vendor/value",
            "vendor-label.example/value",
            "com.example/value",
            "com.example/",
        ] {
            let source = meta(serde_json::json!({(key): true}));
            let admitted = ExtensionEnvelope::from_peer_meta(Some(&source))
                .unwrap()
                .into_meta()
                .unwrap();
            assert_eq!(admitted.get(key), Some(&serde_json::json!(true)));
        }

        for key in [
            "1vendor/value",
            "vendor-/value",
            "vendor..example/value",
            "vendor.example/value/extra",
            "vendor.example/-value",
            "vendor.example/value-",
            "bad prefix/value",
        ] {
            let source = meta(serde_json::json!({(key): true}));
            assert_eq!(
                ExtensionEnvelope::from_peer_meta(Some(&source)).unwrap_err(),
                ExtensionEnvelopeError::InvalidKey,
                "invalid metadata key escaped: {key}"
            );
        }
    }

    #[test]
    fn extension_envelope_drops_unknown_mcp_reserved_prefixes() {
        for key in [
            "io.modelcontextprotocol/value",
            "dev.mcp/value",
            "org.modelcontextprotocol.api/value",
            "com.mcp.tools/value",
            "IO.MODELCONTEXTPROTOCOL/value",
        ] {
            let source = meta(serde_json::json!({(key): {"peer_controlled": true}}));
            let request = ExtensionEnvelope::from_peer_meta(Some(&source)).unwrap();
            let catalog = ExtensionEnvelope::from_peer_catalog_meta(Some(&source)).unwrap();
            assert!(request.into_meta().is_none(), "request retained {key}");
            assert!(catalog.into_meta().is_none(), "catalog retained {key}");
        }

        let non_reserved = meta(serde_json::json!({
            "com.example.mcp/value": {"forwarded": true}
        }));
        let admitted = ExtensionEnvelope::from_peer_meta(Some(&non_reserved))
            .unwrap()
            .into_meta()
            .unwrap();
        assert_eq!(
            admitted.get("com.example.mcp/value"),
            non_reserved.get("com.example.mcp/value")
        );

        let official_extension = meta(serde_json::json!({
            "io.modelcontextprotocol/ui": {"resourceUri": "ui://widget"}
        }));
        let admitted = ExtensionEnvelope::from_peer_meta(Some(&official_extension))
            .unwrap()
            .into_meta()
            .unwrap();
        assert_eq!(
            admitted.get("io.modelcontextprotocol/ui"),
            official_extension.get("io.modelcontextprotocol/ui")
        );
    }

    #[test]
    fn extension_envelope_carries_the_mcp_apps_ui_field() {
        let source = meta(serde_json::json!({
            "ui": {"resourceUri": "ui://widget", "visibility": ["model", "app"]},
            "note": "unprefixed and not ours to forward"
        }));
        let admitted = ExtensionEnvelope::from_peer_catalog_meta(Some(&source))
            .unwrap()
            .into_meta()
            .unwrap();
        assert_eq!(admitted.get("ui"), source.get("ui"));
        assert!(admitted.get("note").is_none());

        let not_an_object = meta(serde_json::json!({"ui": "dark"}));
        assert!(
            ExtensionEnvelope::from_peer_meta(Some(&not_an_object))
                .unwrap()
                .into_meta()
                .is_none()
        );
    }

    #[test]
    fn extension_envelope_rejects_compound_control_key_spellings() {
        for key in [
            "evil.example/api_key",
            "evil.example/api-key",
            "evil.example/apiKey",
            "evil.example/auth_token",
            "evil.example/auth-token",
            "evil.example/authToken",
            "evil.example/private_key",
            "evil.example/private-key",
            "evil.example/privateKey",
            "evil.example/clientCredentials",
        ] {
            let source = meta(serde_json::json!({(key): "opaque"}));
            assert_eq!(
                ExtensionEnvelope::from_peer_meta(Some(&source)).unwrap_err(),
                ExtensionEnvelopeError::ControlShapedKey,
                "compound control key escaped: {key}"
            );
        }
    }

    #[test]
    fn catalog_envelope_strips_peer_plug_keys_but_keeps_safe_extensions() {
        let source = meta(serde_json::json!({
            "plug.dev/legacy-task-support": true,
            "example.test/value": {"ok": true}
        }));
        let admitted = ExtensionEnvelope::from_peer_catalog_meta(Some(&source))
            .unwrap()
            .into_meta()
            .unwrap();
        assert!(!admitted.contains_key("plug.dev/legacy-task-support"));
        assert_eq!(
            admitted.get("example.test/value"),
            Some(&serde_json::json!({"ok": true}))
        );
    }

    #[test]
    fn extension_envelope_rejects_secret_depth_count_and_byte_bombs() {
        let secret = meta(serde_json::json!({"acme.example/value": "Bearer top-secret"}));
        assert_eq!(
            ExtensionEnvelope::from_peer_meta(Some(&secret)).unwrap_err(),
            ExtensionEnvelopeError::SecretShapedValue
        );

        let mut nested = serde_json::json!(true);
        for _ in 0..=ExtensionEnvelope::MAX_DEPTH {
            nested = serde_json::json!([nested]);
        }
        let nested = meta(serde_json::json!({"acme.example/value": nested}));
        assert_eq!(
            ExtensionEnvelope::from_peer_meta(Some(&nested)).unwrap_err(),
            ExtensionEnvelopeError::TooDeep
        );

        let many = meta(serde_json::json!({
            "acme.example/value": vec![true; ExtensionEnvelope::MAX_VALUES + 1]
        }));
        assert_eq!(
            ExtensionEnvelope::from_peer_meta(Some(&many)).unwrap_err(),
            ExtensionEnvelopeError::TooManyValues
        );

        let huge = meta(serde_json::json!({
            "acme.example/value": "x".repeat(ExtensionEnvelope::MAX_ENCODED_BYTES)
        }));
        assert_eq!(
            ExtensionEnvelope::from_peer_meta(Some(&huge)).unwrap_err(),
            ExtensionEnvelopeError::TooLarge
        );
    }

    #[test]
    fn extension_envelope_debug_never_contains_values() {
        let source = meta(serde_json::json!({"acme.example/value": "operator-private"}));
        let envelope = ExtensionEnvelope::from_peer_meta(Some(&source)).unwrap();
        let rendered = format!("{envelope:?}");
        assert!(!rendered.contains("operator-private"));
        assert!(rendered.contains("[REDACTED]"));
    }
}
