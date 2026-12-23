mod discovery;
use std::collections::{BTreeSet, HashMap};
use std::ffi::OsStr;
use std::future::Future;
#[cfg(target_os = "macos")]
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use arc_swap::ArcSwap;
use dashmap::DashMap;
use futures::future::join_all;
use futures::stream::BoxStream;
use rmcp::ErrorData as McpError;
use rmcp::handler::client::ClientHandler;
use rmcp::model::{
    CancelledNotificationParam, ClientInfo, CreateMessageRequestParams, CreateMessageResult,
    ElicitRequestParams, ElicitResult, ElicitationCapability, FormElicitationCapability,
    Implementation, InitializedNotification, ListRootsResult, LoggingLevel,
    LoggingMessageNotificationParam, ProgressNotificationParam, Prompt, RequestId, Resource,
    ResourceTemplate, ResourceUpdatedNotificationParam, RootsCapabilities, SamplingCapability,
    ServerCapabilities, SetLevelRequestParams, Tool, UrlElicitationCapability,
};
use rmcp::service::{NotificationContext, RequestContext};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClient, StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
    StreamableHttpError, StreamableHttpPostResponse,
};
use rmcp::{ClientLifecycleMode, ClientServiceExt as _, ServiceExt as _};
use sse_stream::{Error as SseError, Sse};

use crate::circuit::{CircuitBreaker, CircuitBreakerConfig};
use crate::config::{Config, ServerConfig, TransportType, UpstreamProtocolMode};
use crate::transport::sse_client::{LegacySseClientTransport, LegacySseTransportConfig};
use crate::types::{Availability, HealthState, ServerHealth, ServerStatus, UpstreamServerMetadata};

mod failure;
pub(crate) mod path;
mod promotion;
use failure::StderrTail;
use path::{resolve_stdio_command, spawn_error, stdio_path};

type McpClient = rmcp::service::RunningService<rmcp::RoleClient, Arc<UpstreamClientHandler>>;
const UPSTREAM_REPLACEMENT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a replaced upstream stays open for the calls still using it.
const REPLACEMENT_GRACE: Duration = Duration::from_secs(30);

fn upstream_metadata_from_implementation(
    implementation: &Implementation,
    selected_protocol_version: &str,
) -> Option<UpstreamServerMetadata> {
    let icons = crate::icons::normalize_icons(implementation.icons.as_deref());
    Some(UpstreamServerMetadata {
        name: implementation.name.clone(),
        version: implementation.version.clone(),
        title: implementation.title.clone(),
        description: implementation.description.clone(),
        website_url: implementation.website_url.clone(),
        icons,
        selected_protocol_version: Some(selected_protocol_version.to_string()),
    })
}

fn effective_upstream_protocol_mode(
    configured: UpstreamProtocolMode,
    modern_upstream_enabled: bool,
) -> UpstreamProtocolMode {
    if modern_upstream_enabled {
        configured
    } else {
        UpstreamProtocolMode::Legacy
    }
}

fn client_lifecycle_mode(mode: UpstreamProtocolMode) -> ClientLifecycleMode {
    match mode {
        UpstreamProtocolMode::Legacy => ClientLifecycleMode::Initialize,
        UpstreamProtocolMode::Auto => ClientLifecycleMode::Auto {
            preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
            legacy_version: Some(rmcp::model::ProtocolVersion::V_2025_11_25),
        },
        UpstreamProtocolMode::Modern => ClientLifecycleMode::Discover {
            preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
        },
    }
}

/// The HTTP status an upstream refused a streamable-HTTP request with.
///
/// rmcp 3.1.0 turns a 401 or 403 that carries `WWW-Authenticate` into
/// `AuthRequired` / `InsufficientScope`, and any other refusal into
/// `UnexpectedServerResponse("HTTP {status}: {body}")` (its reqwest client's
/// `post_message`), where the status exists only as text. This is the one
/// place that reads that text.
fn refused_with(error: &StreamableHttpError<reqwest::Error>) -> Option<u16> {
    match error {
        StreamableHttpError::AuthRequired(_) => Some(401),
        StreamableHttpError::InsufficientScope(_) => Some(403),
        StreamableHttpError::UnexpectedServerResponse(message) => {
            message.strip_prefix("HTTP ")?.get(..3)?.parse().ok()
        }
        _ => None,
    }
}

/// The streamable-HTTP error behind a failed `initialize`.
fn initialize_http_error(
    error: &rmcp::service::ClientInitializeError,
) -> Option<&StreamableHttpError<reqwest::Error>> {
    let rmcp::service::ClientInitializeError::TransportError { error, .. } = error else {
        return None;
    };
    error
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()
}

/// [`refused_with`] for a failed `initialize` over streamable HTTP.
fn initialize_refused_with(error: &rmcp::service::ClientInitializeError) -> Option<u16> {
    initialize_http_error(error).and_then(refused_with)
}

/// [`crate::transport::refusal_needs_sign_in`] on a streamable-HTTP refusal;
/// `None` when `error` is not one.
fn http_refusal_needs_sign_in(error: &StreamableHttpError<reqwest::Error>) -> Option<bool> {
    let status = refused_with(error)?;
    Some(crate::transport::refusal_needs_sign_in(
        status,
        error.auth_challenge(),
    ))
}

/// [`crate::transport::refusal_needs_sign_in`] on a cause that carries the
/// HTTP status it was refused with; `None` for any other cause.
fn status_refusal_needs_sign_in(cause: &(dyn std::error::Error + 'static)) -> Option<bool> {
    use crate::transport::sse_client::LegacySseError;
    use rmcp::service::{ClientInitializeError, ServiceError};
    // rmcp names neither error's transport error as its source, so the
    // chain stops at them.
    let transport = match (
        cause.downcast_ref::<ClientInitializeError>(),
        cause.downcast_ref::<ServiceError>(),
    ) {
        (Some(ClientInitializeError::TransportError { error, .. }), _)
        | (_, Some(ServiceError::TransportSend(error))) => Some(&*error.error),
        _ => None,
    };
    let cause: &(dyn std::error::Error + 'static) = match transport {
        Some(error) => error,
        None => cause,
    };
    if let Some(error) = cause.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
        return http_refusal_needs_sign_in(error);
    }
    match cause.downcast_ref::<LegacySseError>()? {
        error @ LegacySseError::UnexpectedStatus { .. } => Some(error.refuses_credentials()),
        _ => None,
    }
}

/// Whether `error` means the server refused Plug's credentials. A refusal
/// that carries its HTTP status is judged by that status; only an error
/// without one has its words read, as [`crate::oauth::is_auth_rejection`]
/// does for rmcp's text-only OAuth failures.
fn refuses_credentials(error: &anyhow::Error) -> bool {
    match error.chain().find_map(status_refusal_needs_sign_in) {
        Some(needs_sign_in) => needs_sign_in,
        None => crate::oauth::is_auth_rejection(error),
    }
}

/// Whether `error`, from starting `config`, means its owner has to sign in
/// again: the server signs in with OAuth and refused the credentials. Any
/// other failure is retried.
pub(crate) fn start_needs_sign_in(config: &ServerConfig, error: &anyhow::Error) -> bool {
    config.is_oauth() && refuses_credentials(error)
}

/// Whether a legacy-mode HTTP upstream that refused `initialize` is an old
/// SSE server: those answer the streamable-HTTP POST with 405.
fn should_fallback_to_legacy_sse(
    mode: UpstreamProtocolMode,
    error: &rmcp::service::ClientInitializeError,
) -> bool {
    mode == UpstreamProtocolMode::Legacy && initialize_refused_with(error) == Some(405)
}

/// RMCP 3.x intentionally dropped SEP-1686's top-level `capabilities.tasks`,
/// so serde cannot retain that bit from a legacy initialize response. Probe
/// the legacy read-only `tasks/list` method through RMCP's raw custom-request
/// escape hatch and restore the capability into Plug's private extension
/// namespace when the server proves it implements the old task surface.
async fn restore_legacy_task_capability(
    peer: &rmcp::service::Peer<rmcp::RoleClient>,
    capabilities: &mut ServerCapabilities,
    timeout: Duration,
) {
    if crate::protocol::legacy_tasks_capability(capabilities) {
        return;
    }
    let request = crate::legacy_tasks::request("tasks/list", Some(serde_json::json!({})));
    let Ok(Ok(response)) = tokio::time::timeout(timeout, peer.send_request(request)).await else {
        return;
    };
    if crate::legacy_tasks::parse_list_result(response).is_err() {
        return;
    }

    capabilities
        .experimental
        .get_or_insert_with(Default::default)
        .insert(
            crate::protocol::LEGACY_TASKS_CAPABILITY_KEY.to_string(),
            serde_json::Map::new(),
        );
}

#[derive(Clone)]
struct InitializedNotificationCompatHttpClient {
    inner: crate::upstream_http::Client,
    server_name: Arc<str>,
    /// Shared with the `UpstreamServer` this client backs.
    connection: ConnectionGeneration,
    events: Weak<dyn UpstreamEvents>,
    /// The `Mcp-Session-Id` most recently seen on the wire.
    ///
    /// rmcp keeps the live session id private to its transport worker and
    /// offers no accessor or event for it, but it passes the id into every
    /// client call — so this wrapper is the one place in the process that can
    /// watch it. When it changes, the upstream session was replaced (rmcp
    /// re-runs `initialize` and takes a new id when a server answers an
    /// expired session with 404), and every subscription the old session held
    /// is gone.
    last_session_id: Arc<std::sync::Mutex<Option<Arc<str>>>>,
}

/// Bound on the legacy `tasks/list` capability probe. A legacy server that
/// implements the old task surface answers a read-only list at once; one that
/// ignores the method would otherwise hold the start open for its whole
/// `call_timeout_secs`, which is longer than the start timeout itself.
const LEGACY_TASKS_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Bound on pushing the effective log level to a newly registered upstream.
/// It runs in the background, so this only caps how long a server that never
/// answers `logging/setLevel` keeps the request open.
const INITIAL_LOG_LEVEL_TIMEOUT: Duration = Duration::from_secs(5);

impl InitializedNotificationCompatHttpClient {
    fn new(
        server_name: Arc<str>,
        connection: ConnectionGeneration,
        events: Weak<dyn UpstreamEvents>,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            inner: crate::upstream_http::client(crate::upstream_http::Redirects::AnyHost)?,
            server_name,
            connection,
            events,
            last_session_id: Arc::new(std::sync::Mutex::new(None)),
        })
    }

    /// Record the session id carried by an outbound call and advance the
    /// connection generation if it differs from the last one seen.
    ///
    /// Deliberately ignores `None`. A missing id means either a
    /// pre-session call (the `initialize` that is about to establish one) or a
    /// stateless server that never issues one; treating either as a change
    /// would advance the generation on every stateless request forever.
    fn observe_session(&self, session_id: Option<&Arc<str>>) {
        let Some(session_id) = session_id else {
            return;
        };
        let mut last = match self.last_session_id.lock() {
            Ok(last) => last,
            // A poisoned lock here would mean a panic inside this tiny
            // critical section. Session tracking is an observation, never a
            // correctness gate, so recover rather than propagate.
            Err(poisoned) => poisoned.into_inner(),
        };
        match last.as_ref() {
            Some(previous) if previous == session_id => {}
            Some(previous) => {
                tracing::info!(
                    server = %self.server_name,
                    previous_session = %previous,
                    new_session = %session_id,
                    "upstream HTTP session replaced; treating as a new connection"
                );
                *last = Some(Arc::clone(session_id));
                on_upstream_session_replaced(&self.connection, &self.events);
            }
            None => *last = Some(Arc::clone(session_id)),
        }
    }
}

fn blocked(error: crate::upstream_http::Blocked) -> StreamableHttpError<reqwest::Error> {
    StreamableHttpError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        error,
    ))
}

fn is_initialized_notification_message(message: &rmcp::model::ClientJsonRpcMessage) -> bool {
    matches!(
        message,
        rmcp::model::ClientJsonRpcMessage::Notification(notification)
            if matches!(notification.notification, rmcp::model::ClientNotification::InitializedNotification(InitializedNotification { .. }))
    )
}

fn build_stdio_command(
    command: &str,
    args: &[String],
    config: &ServerConfig,
    login_path: Option<&OsStr>,
) -> Result<tokio::process::Command, anyhow::Error> {
    let resolved_command = resolve_stdio_command(command, login_path);
    let sandbox = config.sandbox.as_ref().filter(|sandbox| sandbox.enabled);
    let Some(sandbox) = sandbox else {
        let mut cmd = tokio::process::Command::new(&resolved_command);
        cmd.args(args);
        apply_stdio_environment(&mut cmd, login_path);
        return Ok(cmd);
    };

    #[cfg(target_os = "macos")]
    {
        let mut cmd = tokio::process::Command::new("/usr/bin/sandbox-exec");
        if let Some(profile_path) = &sandbox.profile_path {
            cmd.arg("-f").arg(profile_path);
        } else {
            cmd.arg("-p").arg(build_macos_sandbox_profile(
                resolved_command.to_string_lossy().as_ref(),
                sandbox,
            )?);
        }
        cmd.arg(&resolved_command);
        cmd.args(args);
        apply_stdio_environment(&mut cmd, login_path);
        Ok(cmd)
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = command;
        let _ = args;
        let _ = sandbox;
        anyhow::bail!("stdio sandboxing is currently implemented only on macOS")
    }
}

/// What a stdio server is given on top of Plug's own environment: the `.env`
/// variables that environment lacks, then the PATH a terminal would have.
fn apply_stdio_environment(command: &mut tokio::process::Command, login_path: Option<&OsStr>) {
    command.envs(crate::config::env::dotenv_to_apply(
        &crate::paths::default_config_path(),
    ));
    if let Some(path) = login_path {
        command.env("PATH", path);
    }
}

#[cfg(target_os = "macos")]
fn build_macos_sandbox_profile(
    command: &str,
    sandbox: &crate::config::StdioSandboxConfig,
) -> Result<String, anyhow::Error> {
    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process*)\n\
         (allow sysctl-read)\n\
         (allow file-read-metadata)\n\
         (allow file-read* (subpath \"/System\") (subpath \"/Library\") (subpath \"/usr\") (subpath \"/bin\") (subpath \"/opt/homebrew\") (literal \"/dev/null\"))\n",
    );

    if Path::new(command).is_absolute() {
        profile.push_str(&format!(
            "(allow file-read* (literal {}))\n",
            sandbox_literal(command)?
        ));
    }
    for path in &sandbox.allow_read {
        profile.push_str(&format!(
            "(allow file-read* (subpath {}))\n",
            sandbox_literal_path(path)?
        ));
    }
    for path in &sandbox.allow_write {
        profile.push_str(&format!(
            "(allow file-write* (subpath {}))\n",
            sandbox_literal_path(path)?
        ));
    }
    if sandbox.allow_network {
        profile.push_str("(allow network*)\n");
    }
    Ok(profile)
}

#[cfg(target_os = "macos")]
fn sandbox_literal_path(path: &Path) -> Result<String, anyhow::Error> {
    let path = path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("sandbox paths must be valid UTF-8"))?;
    sandbox_literal(path)
}

#[cfg(target_os = "macos")]
fn sandbox_literal(value: &str) -> Result<String, anyhow::Error> {
    if value.contains('\0') {
        anyhow::bail!("sandbox values must not contain NUL bytes");
    }
    Ok(format!("{:?}", value))
}

impl StreamableHttpClient for InitializedNotificationCompatHttpClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: rmcp::model::ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        mut custom_headers: HashMap<http::HeaderName, http::HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.observe_session(session_id.as_ref());
        let is_initialized = is_initialized_notification_message(&message);
        custom_headers.extend(crate::mcp_http_headers::mirrored_headers_for_message(
            &message,
        ));
        let result = <reqwest::Client as StreamableHttpClient>::post_message(
            self.inner.sending_to(&uri).map_err(blocked)?,
            uri,
            message,
            session_id.clone(),
            auth_header,
            custom_headers,
        )
        .await;

        if is_initialized
            && result
                .as_ref()
                .err()
                .is_some_and(|error| refused_with(error) == Some(400))
        {
            tracing::warn!(
                server = %self.server_name,
                "ignoring notifications/initialized failure for HTTP upstream; continuing with compatibility fallback"
            );
            return Ok(StreamableHttpPostResponse::Accepted);
        }

        result
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_header: Option<String>,
        custom_headers: HashMap<http::HeaderName, http::HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        <reqwest::Client as StreamableHttpClient>::delete_session(
            self.inner.sending_to(&uri).map_err(blocked)?,
            uri,
            session_id,
            auth_header,
            custom_headers,
        )
        .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<http::HeaderName, http::HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, StreamableHttpError<Self::Error>> {
        // Also observed here, not just on POST: after rmcp re-initializes it
        // respawns the GET stream with the new session id, and that can reach
        // the wire before any request does.
        self.observe_session(session_id.as_ref());
        <reqwest::Client as StreamableHttpClient>::get_stream(
            self.inner.sending_to(&uri).map_err(blocked)?,
            uri,
            session_id,
            last_event_id,
            auth_header,
            custom_headers,
        )
        .await
    }
}

/// What an upstream connection tells the downstream side, and the requests
/// a server sends back to its client. Weak everywhere it is held: the
/// downstream side owns the server manager.
#[allow(
    clippy::double_must_use,
    reason = "async_trait generates redundant must_use on boxed futures"
)]
#[async_trait::async_trait]
pub trait UpstreamEvents: Send + Sync {
    /// The roots of every downstream client, as one list.
    fn list_roots(&self) -> ListRootsResult;
    async fn elicit(
        &self,
        server: &str,
        request_id: RequestId,
        request: ElicitRequestParams,
    ) -> Result<ElicitResult, McpError>;
    async fn create_message(
        &self,
        server: &str,
        request_id: RequestId,
        request: CreateMessageRequestParams,
    ) -> Result<CreateMessageResult, McpError>;
    fn catalog_changed(self: Arc<Self>);
    fn progress(&self, server: &str, params: ProgressNotificationParam);
    fn cancelled(&self, server: &str, params: CancelledNotificationParam);
    fn resource_updated(&self, server: &str, params: ResourceUpdatedNotificationParam);
    fn logging_message(&self, server: &str, params: LoggingMessageNotificationParam);
    /// `server` now waits for the owner to sign in.
    fn auth_required(&self, server: &str);
    /// The level a newly connected server should log at.
    fn log_level(&self) -> LoggingLevel;
}

/// An `UpstreamEvents` that is never there: events go nowhere.
pub(crate) fn no_events() -> Weak<dyn UpstreamEvents> {
    enum Absent {}
    #[async_trait::async_trait]
    impl UpstreamEvents for Absent {
        fn list_roots(&self) -> ListRootsResult {
            match *self {}
        }
        async fn elicit(
            &self,
            _: &str,
            _: RequestId,
            _: ElicitRequestParams,
        ) -> Result<ElicitResult, McpError> {
            match *self {}
        }
        async fn create_message(
            &self,
            _: &str,
            _: RequestId,
            _: CreateMessageRequestParams,
        ) -> Result<CreateMessageResult, McpError> {
            match *self {}
        }
        fn catalog_changed(self: Arc<Self>) {
            match *self {}
        }
        fn progress(&self, _: &str, _: ProgressNotificationParam) {
            match *self {}
        }
        fn cancelled(&self, _: &str, _: CancelledNotificationParam) {
            match *self {}
        }
        fn resource_updated(&self, _: &str, _: ResourceUpdatedNotificationParam) {
            match *self {}
        }
        fn logging_message(&self, _: &str, _: LoggingMessageNotificationParam) {
            match *self {}
        }
        fn auth_required(&self, _: &str) {
            match *self {}
        }
        fn log_level(&self) -> LoggingLevel {
            match *self {}
        }
    }
    Weak::<Absent>::new()
}

/// Where a new connection reports: the downstream side, and the manager's
/// check-now signal for a stdio server whose process stops.
#[derive(Clone)]
struct Reporting {
    events: Weak<dyn UpstreamEvents>,
    check_now: Arc<tokio::sync::Notify>,
}

/// Per connection. A listing covers every notification received before it
/// started. Mid-flight changes share the next listing, even after cancellation.
#[derive(Default)]
struct ToolRelist {
    requested: std::sync::atomic::AtomicU64,
    covered: tokio::sync::Mutex<u64>,
}

impl ToolRelist {
    async fn run(&self, list: impl Future<Output = ()>) {
        use std::sync::atomic::Ordering;
        let ticket = self.requested.fetch_add(1, Ordering::Relaxed) + 1;
        let mut covered = self.covered.lock().await;
        if ticket <= *covered {
            return;
        }
        let through = self.requested.load(Ordering::Relaxed);
        list.await;
        *covered = through;
    }
}

pub(crate) struct UpstreamClientHandler {
    relist: ToolRelist,
    server_id: Arc<str>,
    tools: Arc<ArcSwap<Vec<Tool>>>,
    events: Weak<dyn UpstreamEvents>,
    /// Bound on the re-list a `tools/list_changed` notification triggers: the
    /// server's `call_timeout_secs`, the same bound every other listing uses.
    list_timeout: Duration,
    /// The protocol version offered in `initialize`.
    protocol_version: rmcp::model::ProtocolVersion,
}

impl UpstreamClientHandler {
    pub(crate) fn new(
        server_id: &str,
        tools: Arc<ArcSwap<Vec<Tool>>>,
        events: Weak<dyn UpstreamEvents>,
        list_timeout: Duration,
    ) -> Self {
        Self {
            server_id: Arc::from(server_id),
            tools,
            events,
            relist: ToolRelist::default(),
            list_timeout,
            protocol_version: crate::protocol::supported_protocol_version(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_tests(
        server_id: Arc<str>,
        tools: Arc<ArcSwap<Vec<Tool>>>,
        events: Weak<dyn UpstreamEvents>,
    ) -> Self {
        Self::new(&server_id, tools, events, Duration::from_secs(300))
    }

    #[cfg(test)]
    pub(crate) fn new_for_tests_with_protocol(
        server_id: Arc<str>,
        tools: Arc<ArcSwap<Vec<Tool>>>,
        events: Weak<dyn UpstreamEvents>,
        protocol_version: rmcp::model::ProtocolVersion,
    ) -> Self {
        Self {
            protocol_version,
            ..Self::new_for_tests(server_id, tools, events)
        }
    }
}

const MCP_APPS_EXTENSION_ID: &str = "io.modelcontextprotocol/ui";
const MCP_APPS_MIME_TYPE: &str = "text/html;profile=mcp-app";

impl ClientHandler for UpstreamClientHandler {
    fn get_info(&self) -> ClientInfo {
        let mut info = ClientInfo::new(
            rmcp::model::ClientCapabilities::default(),
            rmcp::model::Implementation::new("plug", env!("CARGO_PKG_VERSION")),
        );
        let mut roots = RootsCapabilities::default();
        roots.list_changed = Some(true);
        info.capabilities.roots = Some(roots);
        info.capabilities.sampling = Some(SamplingCapability::default());
        info.capabilities.elicitation = Some(
            ElicitationCapability::new()
                .with_form(FormElicitationCapability::default())
                .with_url(UrlElicitationCapability::default()),
        );
        // MCP Apps (SEP-1865). A server links a tool to its UI only for a
        // client that says it supports the extension. Plug renders nothing,
        // but a client behind it may, and every such tool has to work as
        // plain text for the ones that do not.
        let mut apps = serde_json::Map::new();
        apps.insert(
            "mimeTypes".to_string(),
            serde_json::json!([MCP_APPS_MIME_TYPE]),
        );
        info.capabilities
            .extensions
            .get_or_insert_with(Default::default)
            .insert(MCP_APPS_EXTENSION_ID.to_string(), apps);
        info.with_protocol_version(self.protocol_version.clone())
    }

    fn list_roots(
        &self,
        _context: RequestContext<rmcp::RoleClient>,
    ) -> impl Future<Output = Result<rmcp::model::ListRootsResult, rmcp::ErrorData>> + Send + '_
    {
        let roots = self
            .events
            .upgrade()
            .map(|events| events.list_roots())
            .unwrap_or_default();
        std::future::ready(Ok(roots))
    }

    fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        context: RequestContext<rmcp::RoleClient>,
    ) -> impl Future<Output = Result<ElicitResult, McpError>> + Send + '_ {
        let events = self.events.clone();
        let server_id = Arc::clone(&self.server_id);
        let request_id = context.id.clone();
        async move {
            if let Some(events) = events.upgrade() {
                events.elicit(server_id.as_ref(), request_id, request).await
            } else {
                Err(McpError::internal_error(
                    "router unavailable during upstream elicitation".to_string(),
                    None,
                ))
            }
        }
    }

    fn create_message(
        &self,
        request: CreateMessageRequestParams,
        context: RequestContext<rmcp::RoleClient>,
    ) -> impl Future<Output = Result<CreateMessageResult, McpError>> + Send + '_ {
        let events = self.events.clone();
        let server_id = Arc::clone(&self.server_id);
        let request_id = context.id.clone();
        async move {
            if let Some(events) = events.upgrade() {
                events
                    .create_message(server_id.as_ref(), request_id, request)
                    .await
            } else {
                Err(McpError::internal_error(
                    "router unavailable during upstream sampling".to_string(),
                    None,
                ))
            }
        }
    }

    fn on_tool_list_changed(
        &self,
        context: NotificationContext<rmcp::RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let tools = Arc::clone(&self.tools);
        let events = self.events.clone();
        let peer = context.peer.clone();
        let server_id = Arc::clone(&self.server_id);
        let list_timeout = self.list_timeout;

        self.relist.run(async move {
            match tokio::time::timeout(list_timeout, peer.list_all_tools()).await {
                Ok(Ok(fresh_tools)) => {
                    if **tools.load() == fresh_tools {
                        return;
                    }
                    tools.store(Arc::new(fresh_tools));

                    if let Some(events) = events.upgrade() {
                        events.catalog_changed();
                    }
                }
                Ok(Err(error)) => {
                    tracing::warn!(
                        server = %server_id,
                        error = %error,
                        "failed to refresh tools after tools/list_changed"
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        server = %server_id,
                        timeout_secs = list_timeout.as_secs(),
                        "timed out refreshing tools after tools/list_changed"
                    );
                }
            }
        })
    }

    fn on_resource_list_changed(
        &self,
        _context: NotificationContext<rmcp::RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let events = self.events.clone();
        let server_id = Arc::clone(&self.server_id);
        async move {
            if let Some(events) = events.upgrade() {
                tracing::debug!(
                    server = %server_id,
                    "received resources/list_changed from upstream"
                );
                events.catalog_changed();
            }
        }
    }

    fn on_prompt_list_changed(
        &self,
        _context: NotificationContext<rmcp::RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let events = self.events.clone();
        let server_id = Arc::clone(&self.server_id);
        async move {
            if let Some(events) = events.upgrade() {
                tracing::debug!(
                    server = %server_id,
                    "received prompts/list_changed from upstream"
                );
                events.catalog_changed();
            }
        }
    }

    fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<rmcp::RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        if let Some(events) = self.events.upgrade() {
            events.progress(&self.server_id, params);
        }
        std::future::ready(())
    }

    fn on_cancelled(
        &self,
        params: CancelledNotificationParam,
        _context: NotificationContext<rmcp::RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        if let Some(events) = self.events.upgrade() {
            events.cancelled(&self.server_id, params);
        }
        std::future::ready(())
    }

    fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParam,
        _context: NotificationContext<rmcp::RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        if let Some(events) = self.events.upgrade() {
            events.resource_updated(&self.server_id, params);
        }
        std::future::ready(())
    }

    fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        _context: NotificationContext<rmcp::RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        if let Some(events) = self.events.upgrade() {
            events.logging_message(&self.server_id, params);
        }
        std::future::ready(())
    }
}

/// A connected upstream MCP server with its client handle and discovered tools.
pub struct UpstreamServer {
    pub name: String,
    pub config: ServerConfig,
    pub(crate) client: McpClient,
    pub(crate) tools: Arc<ArcSwap<Vec<rmcp::model::Tool>>>,
    pub capabilities: ServerCapabilities,
    pub upstream: Option<UpstreamServerMetadata>,
    /// Protocol era and version selected by this live connection.
    pub protocol_era: crate::protocol::ProtocolEra,
    pub selected_protocol_version: String,
    pub(crate) protocol_note: Option<String>,
    /// The modern-upstream gate when this connection began. Commit
    /// validation uses it to reject a connection made stale by a concurrent
    /// gate flip.
    pub(crate) protocol_gate: ProtocolGate,
    /// Monotonic identity of this concrete connection. Unlike an `Arc`
    /// address, this cannot be recycled after a reconnect and is stable for
    /// every clone of the published connection. Read it with
    /// [`UpstreamServer::generation`] — it moves without the `UpstreamServer`
    /// being rebuilt when a transport re-establishes the upstream session
    /// underneath us. See [`ConnectionGeneration`].
    pub(crate) connection: ConnectionGeneration,
    /// Process id of a stdio server, so retirement can send SIGTERM to a
    /// server that does not exit when its stdin closes.
    pub(crate) child_pid: Option<u32>,
    /// What a stdio server has written to stderr recently.
    pub(crate) stderr_tail: Option<Arc<StderrTail>>,
}

/// The modern-upstream gate as one connection saw it: whether it was on, and
/// which flip of it this is. Two readings are equal only if the gate did not
/// flip between them, so a connection can tell it was made under a gate that
/// has since changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ProtocolGate(u64);

impl ProtocolGate {
    /// Bit 0 is the gate; the bits above count its flips.
    pub(crate) fn enabled(self) -> bool {
        self.0 & 1 == 1
    }

    fn flipped(self) -> Self {
        Self(self.0.wrapping_add(2) ^ 1)
    }
}

#[cfg(test)]
impl UpstreamServer {
    /// A connected upstream with the test defaults: a placeholder stdio
    /// config, no capabilities, the legacy protocol and a fresh connection.
    /// Tests set other fields with struct update syntax.
    pub(crate) fn for_tests(
        name: String,
        client: McpClient,
        tools: Arc<ArcSwap<Vec<rmcp::model::Tool>>>,
    ) -> Self {
        Self {
            name,
            config: ServerConfig {
                command: Some("fake".to_string()),
                call_timeout_secs: 30,
                circuit_breaker_enabled: false,
                ..Default::default()
            },
            client,
            tools,
            capabilities: ServerCapabilities::default(),
            upstream: None,
            protocol_era: crate::protocol::ProtocolEra::Legacy,
            protocol_note: None,
            selected_protocol_version: crate::protocol::SUPPORTED_PROTOCOL_VERSION.to_string(),
            protocol_gate: ProtocolGate::default(),
            connection: ConnectionGeneration::new(),
            child_pid: None,
            stderr_tail: None,
        }
    }
}

impl UpstreamServer {
    /// Current identity of the connection behind this handle.
    ///
    /// Not a constant for the lifetime of the `UpstreamServer`: a transport
    /// that re-establishes the upstream session on its own advances this
    /// without anything above it being rebuilt. Always read it fresh rather
    /// than caching it alongside the handle.
    pub(crate) fn generation(&self) -> u64 {
        self.connection.get()
    }
}

/// The identity of one concrete upstream connection, as a value that can be
/// advanced in place.
///
/// It exists because "the connection" is not the same thing as "the
/// `UpstreamServer`". Both upstream transports can re-establish the underlying
/// MCP session by themselves — rmcp's streamable-HTTP client re-runs
/// `initialize` and takes a new `Mcp-Session-Id` when a server answers 404, and
/// the legacy SSE client reopens its stream and adopts whatever POST endpoint
/// the server then advertises. Neither rebuilds `UpstreamServer`, so anything
/// keyed to the handle's identity would never notice that every piece of
/// session-scoped state the upstream was holding — `resources/subscribe` above
/// all — had just been discarded.
///
/// Sharing this `Arc` with the transport client lets the layer that *sees* the
/// session change tell the layers that *own* state established on it.
#[derive(Clone, Debug)]
pub(crate) struct ConnectionGeneration(Arc<AtomicU64>);

impl ConnectionGeneration {
    /// A fresh connection identity, distinct from every one issued before it.
    pub(crate) fn new() -> Self {
        Self(Arc::new(AtomicU64::new(next_upstream_generation())))
    }

    pub(crate) fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// Publish a brand-new identity for the same `UpstreamServer`, because the
    /// session underneath it was replaced. Takes a fresh value from the same
    /// global counter as `new()`, so an advanced generation can never collide
    /// with another connection's.
    pub(crate) fn advance(&self) {
        self.0.store(next_upstream_generation(), Ordering::Relaxed);
    }
}

/// React to a transport that replaced the upstream session underneath us.
///
/// Two things have to happen, and only the first is obvious. Advancing the
/// generation is what lets the subscription registry *recognize* that the
/// upstream `resources/subscribe` went away with the old session. But nothing
/// re-examines the registry on its own — route reconciliation is purely
/// event-driven, so on an otherwise quiet system the stale entry would sit
/// unnoticed until some unrelated refresh happened to run. Kicking a resource
/// refresh runs the post-publish sweep, which classifies entries against the
/// current snapshot and re-issues the subscribe. The scheduler coalesces, so a
/// flapping upstream costs one refresh, not one per flap.
fn on_upstream_session_replaced(
    connection: &ConnectionGeneration,
    events: &Weak<dyn UpstreamEvents>,
) {
    connection.advance();
    if let Some(events) = events.upgrade() {
        events.catalog_changed();
    }
}

static NEXT_UPSTREAM_GENERATION: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_upstream_generation() -> u64 {
    NEXT_UPSTREAM_GENERATION
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |generation| {
            generation.checked_add(1)
        })
        .expect("upstream connection generation exhausted")
}

/// Per-upstream call metrics for status output. Nothing decides on them.
#[derive(Debug, Default)]
pub(crate) struct UpstreamMetrics {
    call_count: AtomicU64,
    error_count: AtomicU64,
    last_latency_ms: AtomicU64,
    /// Unix epoch seconds since which calls have been failing; 0 = healthy.
    degraded_since_epoch: AtomicU64,
    /// Recovery episodes and supervised restarts since this server started.
    restart_count: AtomicU64,
    /// Unix epoch seconds of the most recent of them; 0 = never.
    last_restart_epoch: AtomicU64,
}

impl UpstreamMetrics {
    fn record_restart(&self) {
        self.restart_count.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs().max(1))
            .unwrap_or(1);
        self.last_restart_epoch.store(now, Ordering::Relaxed);
    }

    fn record(&self, ok: bool, latency_ms: u64) {
        self.call_count.fetch_add(1, Ordering::Relaxed);
        self.last_latency_ms.store(latency_ms, Ordering::Relaxed);
        if ok {
            self.degraded_since_epoch.store(0, Ordering::Relaxed);
        } else {
            self.error_count.fetch_add(1, Ordering::Relaxed);
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs().max(1))
                .unwrap_or(1);
            // Record the start of the degraded streak only on the first failure.
            let _ = self.degraded_since_epoch.compare_exchange(
                0,
                now,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
    }

    fn snapshot(&self, circuit_state: &str) -> crate::types::UpstreamMetricsSnapshot {
        let degraded = self.degraded_since_epoch.load(Ordering::Relaxed);
        let last_restart = self.last_restart_epoch.load(Ordering::Relaxed);
        crate::types::UpstreamMetricsSnapshot {
            call_count: self.call_count.load(Ordering::Relaxed),
            error_count: self.error_count.load(Ordering::Relaxed),
            last_latency_ms: self.last_latency_ms.load(Ordering::Relaxed),
            degraded_since_epoch_secs: (degraded != 0).then_some(degraded),
            circuit_state: circuit_state.to_string(),
            restart_count: self.restart_count.load(Ordering::Relaxed),
            last_restart_epoch_secs: (last_restart != 0).then_some(last_restart),
        }
    }
}

/// Outcome of a single per-server listing call during catalog refresh.
///
/// The distinction is the seam the degraded-vs-absent model hinges on: a timeout
/// or transport error is `Unavailable` (carry last-known-good forward), while a
/// successful call — even one returning an empty vec — is `Fresh` (apply it,
/// pruning anything genuinely removed).
enum ListingOutcome<T> {
    Fresh(Vec<T>),
    Unavailable,
}

/// Aggregated result of listing one catalog dimension (resources / templates /
/// prompts) across all routable upstreams.
///
/// `items` already has last-known-good carried forward for any upstream whose live
/// listing was `Unavailable`, so the caller's catalog rebuild and subscription
/// prune logic see an unchanged URI set for a degraded server and leave it alone.
/// `degraded` names the upstreams that were served from cache this cycle.
pub(crate) struct ListingResult<T> {
    pub items: Vec<(String, T)>,
    pub degraded: BTreeSet<String>,
}

/// Owns the connected upstream servers and the per-server state every call
/// path reads: health, call guards, metrics and the last-known-good catalog.
///
/// The server map is an `ArcSwap`, so the many concurrent readers on the
/// call path never wait; the rare writers serialize on a lock.
pub struct ServerManager {
    servers: ArcSwap<HashMap<String, Arc<UpstreamServer>>>,
    /// Serializes every writer to `servers` (RCU: lock, load, clone, mutate,
    /// store, drop the guard). Never hold this across an `await`.
    server_map_write_lock: std::sync::Mutex<()>,
    slack_activity: std::sync::Mutex<promotion::SlackActivity>,
    health: DashMap<String, HealthState>,
    configured_auth: DashMap<String, ConfiguredAuth>,
    /// Each running server's current settings. Unlike the config an
    /// `UpstreamServer` connected with, this follows a reload.
    settings: DashMap<String, Arc<ServerConfig>>,
    circuit_breakers: DashMap<String, Arc<CircuitBreaker>>,
    metrics: DashMap<String, Arc<UpstreamMetrics>>,
    /// Last-known-good resource/template/prompt listings per server, carried
    /// forward when a live listing times out or errors so a transient stall does
    /// not prune the catalog (and its active subscriptions). Tools already cache
    /// on `UpstreamServer.tools`; these give resources/templates/prompts parity.
    last_resources: DashMap<String, Arc<Vec<Resource>>>,
    last_resource_templates: DashMap<String, Arc<Vec<ResourceTemplate>>>,
    last_prompts: DashMap<String, Arc<Vec<Prompt>>>,
    /// Current per-server catalog availability, recomputed each refresh cycle.
    availability: DashMap<String, Availability>,
    /// Why each server last failed to start or reconnect, already redacted.
    /// Cleared when it starts; shown in status while it is unhealthy.
    last_errors: DashMap<String, String>,
    semaphores: DashMap<String, Arc<tokio::sync::Semaphore>>,
    events: Weak<dyn UpstreamEvents>,
    /// Grace-period retirement tasks spawned by `replace_server` for
    /// old-generation upstreams still held by in-flight requests. Tracked so
    /// `shutdown_all` can force them to retire immediately instead of leaving
    /// them to complete their sleep up to `replacement_grace`
    /// after the engine reports shutdown complete. Otherwise self-cleaning.
    retire_tasks: tokio::sync::Mutex<tokio::task::JoinSet<()>>,
    replacement_grace: Duration,
    /// Set to `true` by `shutdown_all` to tell every pending grace-period
    /// retirement task to skip its sleep and retire now. Normal operation
    /// (no shutdown) never observes a `true` value, so the grace period is
    /// unaffected.
    shutdown_signal: tokio::sync::watch::Sender<bool>,
    /// Live, reloadable safety gate for modern upstream negotiation.
    /// A [`ProtocolGate`], stored as its bits.
    modern_upstream_gate: AtomicU64,
    /// The stores a server start follows secret references with. Set from
    /// the config when it loads; the built-in ones until then.
    secret_stores: ArcSwap<crate::secrets::Stores>,
    /// Plug's own HTTP settings, which say which servers are Plug itself.
    /// A start refuses one. Set from the config when it loads.
    own_http: ArcSwap<crate::config::HttpConfig>,
    /// Wakes every health task and every waiting recovery at once. Signalled
    /// when a server's process stops and when the Mac wakes or its network
    /// changes, the moments a wait until the next tick is wasted time.
    check_now: Arc<tokio::sync::Notify>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfiguredAuth {
    None,
    Bearer,
    Oauth,
}

impl ServerManager {
    fn configured_auth_for_server(config: &ServerConfig) -> ConfiguredAuth {
        if config.is_oauth() {
            ConfiguredAuth::Oauth
        } else if config.auth_token.is_some() {
            ConfiguredAuth::Bearer
        } else {
            ConfiguredAuth::None
        }
    }

    fn auth_status_from_configured_auth(auth: ConfiguredAuth, health: ServerHealth) -> String {
        match auth {
            ConfiguredAuth::Oauth => {
                if health == ServerHealth::AuthRequired {
                    "auth-required".to_string()
                } else {
                    "oauth".to_string()
                }
            }
            ConfiguredAuth::Bearer => "bearer".to_string(),
            ConfiguredAuth::None => "none".to_string(),
        }
    }

    pub(crate) fn record_start_failure(
        &self,
        name: &str,
        config: &ServerConfig,
        error: &anyhow::Error,
    ) {
        self.configured_auth
            .insert(name.to_string(), Self::configured_auth_for_server(config));
        if start_needs_sign_in(config, error) {
            self.mark_auth_required(name);
        } else {
            self.mark_start_failure(name);
        }
    }

    /// A manager whose servers report to no one, for running upstreams
    /// without a router.
    pub fn new() -> Self {
        Self::reporting_to(no_events())
    }

    /// A manager whose servers report to `events`.
    pub fn reporting_to(events: Weak<dyn UpstreamEvents>) -> Self {
        let (shutdown_signal, _shutdown_signal_rx) = tokio::sync::watch::channel(false);
        Self {
            servers: ArcSwap::from_pointee(HashMap::new()),
            server_map_write_lock: std::sync::Mutex::new(()),
            slack_activity: Default::default(),
            health: DashMap::new(),
            configured_auth: DashMap::new(),
            settings: DashMap::new(),
            circuit_breakers: DashMap::new(),
            metrics: DashMap::new(),
            last_resources: DashMap::new(),
            last_resource_templates: DashMap::new(),
            last_prompts: DashMap::new(),
            availability: DashMap::new(),
            last_errors: DashMap::new(),
            semaphores: DashMap::new(),
            events,
            retire_tasks: tokio::sync::Mutex::new(tokio::task::JoinSet::new()),
            replacement_grace: REPLACEMENT_GRACE,
            shutdown_signal,
            check_now: Arc::new(tokio::sync::Notify::new()),
            modern_upstream_gate: AtomicU64::new(ProtocolGate::default().0),
            secret_stores: ArcSwap::from_pointee(crate::secrets::Stores::builtin()),
            own_http: ArcSwap::from_pointee(crate::config::HttpConfig::default()),
        }
    }

    pub fn set_own_http(&self, http: crate::config::HttpConfig) {
        self.own_http.store(Arc::new(http));
    }

    /// Use `stores` from now on. A store made as before keeps the values
    /// it gave.
    pub fn set_secret_stores(&self, stores: crate::secrets::Stores) {
        let stores = stores.keeping_values_of(&self.secret_stores.load());
        self.secret_stores.store(Arc::new(stores));
    }

    pub fn secret_stores(&self) -> Arc<crate::secrets::Stores> {
        self.secret_stores.load_full()
    }

    pub fn set_modern_upstream_enabled(&self, enabled: bool) {
        let mut current = self.protocol_gate();
        loop {
            if current.enabled() == enabled {
                return;
            }
            match self.modern_upstream_gate.compare_exchange_weak(
                current.0,
                current.flipped().0,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(observed) => current = ProtocolGate(observed),
            }
        }
    }

    pub(crate) fn protocol_gate(&self) -> ProtocolGate {
        ProtocolGate(self.modern_upstream_gate.load(Ordering::Acquire))
    }

    /// Record the outcome and latency of a tool call to an upstream. Read-side
    /// observability only — surfaced via `plug status --output json`.
    pub fn record_call(&self, server_id: &str, ok: bool, latency_ms: u64) {
        self.metrics
            .entry(server_id.to_string())
            .or_default()
            .record(ok, latency_ms);
    }

    /// Count a restart of `server_id` for status output.
    pub(crate) fn record_restart(&self, server_id: &str) {
        self.metrics
            .entry(server_id.to_string())
            .or_default()
            .record_restart();
    }

    pub(crate) fn health(&self, server_id: &str) -> Option<ServerHealth> {
        self.health.get(server_id).map(|entry| entry.health)
    }

    /// Count one health check of `server_id`, returning its health before and
    /// after.
    pub(crate) fn record_check(&self, server_id: &str, ok: bool) -> (ServerHealth, ServerHealth) {
        let mut entry = self.health.entry(server_id.to_string()).or_default();
        let before = entry.health;
        if ok {
            entry.record_success();
        } else {
            entry.record_failure();
        }
        (before, entry.health)
    }

    /// Whether `server_id`'s circuit breaker is currently open.
    pub(crate) fn circuit_open(&self, server_id: &str) -> bool {
        self.circuit_breakers
            .get(server_id)
            .is_some_and(|cb| matches!(cb.state(), crate::circuit::CircuitState::Open))
    }

    /// Current `(health, consecutive_failures)` for `server_id`, defaulting to
    /// healthy/0 when the server has no recorded health state.
    pub(crate) fn health_streak(&self, server_id: &str) -> (crate::types::ServerHealth, u32) {
        self.health
            .get(server_id)
            .map(|h| (h.health, h.consecutive_failures))
            .unwrap_or((crate::types::ServerHealth::Healthy, 0))
    }

    fn circuit_state_for(&self, server_id: &str) -> &'static str {
        self.circuit_breakers
            .get(server_id)
            .map(|cb| cb.state().label())
            .unwrap_or("closed")
    }

    /// Snapshot per-upstream metrics for status reporting, folding in the
    /// current circuit-breaker state. `None` when the server has no recorded calls.
    pub(crate) fn metrics_snapshot(
        &self,
        server_id: &str,
    ) -> Option<crate::types::UpstreamMetricsSnapshot> {
        let metrics = self.metrics.get(server_id)?;
        Some(metrics.snapshot(self.circuit_state_for(server_id)))
    }

    /// Like `metrics_snapshot` but returns a zero-valued snapshot (with live
    /// circuit state) for a known server that has had no calls yet, so the
    /// `plug status --output json` schema stays stable — every configured
    /// server always carries a `metrics` object, never a missing key.
    pub(crate) fn metrics_snapshot_or_default(
        &self,
        server_id: &str,
    ) -> crate::types::UpstreamMetricsSnapshot {
        let circuit = self.circuit_state_for(server_id);
        match self.metrics.get(server_id) {
            Some(metrics) => metrics.snapshot(circuit),
            None => crate::types::UpstreamMetricsSnapshot {
                circuit_state: circuit.to_string(),
                ..Default::default()
            },
        }
    }

    /// Recompute per-server catalog availability after a refresh cycle.
    ///
    /// `degraded` is the union of upstreams whose live listing was `Unavailable`
    /// this cycle (whether or not last-known-good was carried forward). A configured,
    /// routable server in that set is `Degraded`; a routable server not in it is
    /// `Healthy`; a non-routable server (failed/auth-required) is `Absent`.
    /// State for servers no longer in the config — availability and any lingering
    /// last-known-good cache — is dropped.
    pub(crate) fn update_availability(&self, degraded: &BTreeSet<String>) {
        let servers = self.servers.load();
        for name in servers.keys() {
            let availability = if !self.is_routable(name) {
                Availability::Absent
            } else if degraded.contains(name) {
                Availability::Degraded
            } else {
                Availability::Healthy
            };
            self.availability.insert(name.clone(), availability);
        }
        // Drop state for servers no longer configured. This also reclaims any
        // last-known-good cache that a Fresh listing could have resurrected after a
        // concurrent stop_server, so an unconfigured name cannot leak stale entries.
        self.availability
            .retain(|name, _| servers.contains_key(name));
        self.last_resources
            .retain(|name, _| servers.contains_key(name));
        self.last_resource_templates
            .retain(|name, _| servers.contains_key(name));
        self.last_prompts
            .retain(|name, _| servers.contains_key(name));
    }

    /// Current catalog availability for a server. Falls back to a health-derived
    /// default when no refresh has recorded it yet: routable ⇒ `Healthy`,
    /// otherwise `Absent`.
    fn availability_for(&self, name: &str, health: ServerHealth) -> Availability {
        if let Some(entry) = self.availability.get(name) {
            *entry
        } else if health.is_routable() {
            Availability::Healthy
        } else {
            Availability::Absent
        }
    }

    fn reporting(&self) -> Reporting {
        Reporting {
            events: self.events.clone(),
            check_now: Arc::clone(&self.check_now),
        }
    }

    /// Tell the downstream side the merged catalog may have changed.
    pub(crate) fn catalog_changed(&self) {
        if let Some(events) = self.events.upgrade() {
            events.catalog_changed();
        }
    }

    fn insert_upstream(
        &self,
        name: String,
        upstream: Arc<UpstreamServer>,
    ) -> Option<Arc<UpstreamServer>> {
        let _guard = self
            .server_map_write_lock
            .lock()
            .expect("server map write mutex poisoned");
        let mut new_map = HashMap::clone(&self.servers.load());
        let previous = new_map.insert(name, upstream);
        self.servers.store(Arc::new(new_map));
        previous
    }

    fn remove_upstream(&self, name: &str) -> Option<Arc<UpstreamServer>> {
        let _guard = self
            .server_map_write_lock
            .lock()
            .expect("server map write mutex poisoned");
        let mut new_map = HashMap::clone(&self.servers.load());
        let removed = new_map.remove(name);
        if removed.is_some() {
            self.servers.store(Arc::new(new_map));
        }
        removed
    }

    /// Start all enabled servers from config, at most `config.startup_concurrency` at once.
    ///
    /// `on_settled` is called with each server's name the moment that server's own
    /// start attempt resolves, whether it succeeded or failed. The caller uses it to
    /// begin per-server background work without waiting for the slowest upstream:
    /// one server that takes a minute to spawn must not delay the health task that
    /// would otherwise be reconnecting an upstream that is already back.
    pub async fn start_all(&self, config: &Config, on_settled: impl Fn(&str)) {
        let enabled: Vec<(String, ServerConfig)> = config
            .servers
            .iter()
            .filter(|(_, sc)| sc.enabled)
            .map(|(name, sc)| (name.clone(), sc.clone()))
            .collect();

        if enabled.is_empty() {
            tracing::info!("no servers configured");
            return;
        }

        tracing::info!(
            count = enabled.len(),
            concurrency = config.startup_concurrency,
            "starting upstream servers"
        );

        // A permit pool rather than fixed batches. Batching makes every server
        // in a batch wait for the slowest one before the next batch may start,
        // so one slow upstream idles the rest of the pool. A permit freed by a
        // finished start goes straight to the next server in line.
        let permits = Arc::new(tokio::sync::Semaphore::new(
            config.startup_concurrency.max(1),
        ));
        let mut join_set = tokio::task::JoinSet::new();

        for (name, server_config) in &enabled {
            let permits = Arc::clone(&permits);
            let name_clone = name.clone();
            let sc = server_config.clone();
            let reporting = self.reporting();
            let protocol_gate = self.protocol_gate();
            let stores = self.secret_stores();
            let own_http = self.own_http.load_full();
            join_set.spawn(async move {
                let _permit = permits.acquire_owned().await;
                let result = Self::connect(
                    &name_clone,
                    &sc,
                    &stores,
                    &own_http,
                    reporting,
                    protocol_gate,
                )
                .await;
                (name_clone, result)
            });
        }

        while let Some(join_result) = join_set.join_next().await {
            match join_result {
                Ok((name, Ok(upstream))) => {
                    tracing::info!(
                        server = %name,
                        tools = upstream.tools.load().len(),
                        "server started"
                    );

                    self.register_started(&name, upstream);
                    on_settled(&name);
                }
                Ok((name, Err(e))) => {
                    // A warning: recovery retries it straight away, and at
                    // boot a local upstream is often just not listening yet.
                    tracing::warn!(server = %name, error = %e, "server failed to start");
                    if let Some(server_config) = config.servers.get(&name) {
                        self.record_error(&name, server_config, &e);
                        self.record_start_failure(&name, server_config, &e);
                    }
                    on_settled(&name);
                }
                Err(e) => {
                    tracing::error!(error = %e, "server start task panicked");
                }
            }
        }

        let servers = self.servers.load();
        tracing::info!(started = servers.len(), "server startup complete");
    }

    pub async fn start_server(
        &self,
        name: &str,
        config: &ServerConfig,
    ) -> Result<UpstreamServer, anyhow::Error> {
        let result = self.stage_server(name, config).await;
        if let Err(error) = &result {
            self.record_error(name, config, error);
        }
        result
    }

    /// An unpublished candidate's failure must not change the live server's status.
    pub(crate) async fn stage_server(
        &self,
        name: &str,
        config: &ServerConfig,
    ) -> Result<UpstreamServer, anyhow::Error> {
        Self::connect(
            name,
            config,
            &self.secret_stores(),
            &self.own_http.load(),
            self.reporting(),
            self.protocol_gate(),
        )
        .await
    }

    /// Remember why `name` failed, for status output.
    fn record_error(&self, name: &str, config: &ServerConfig, error: &anyhow::Error) {
        let secrets = failure::config_secrets(config);
        self.last_errors
            .insert(name.to_string(), failure::summarize_error(error, &secrets));
    }

    /// Follow the secret references in `config`, then start the server.
    ///
    /// This is the only place a reference becomes a value. The value goes to
    /// the transport and nowhere else: the server keeps the config as the
    /// person wrote it, and an error that quotes the value is redacted here,
    /// while the value is still known.
    async fn connect(
        name: &str,
        config: &ServerConfig,
        stores: &crate::secrets::Stores,
        own_http: &crate::config::HttpConfig,
        reporting: Reporting,
        protocol_gate: ProtocolGate,
    ) -> Result<UpstreamServer, anyhow::Error> {
        own_http.refuse_plug_itself(name, config)?;
        // A store that is a command finds its tool on the PATH a terminal
        // would have.
        let path = if stores.refers(config) {
            stdio_path().await.0
        } else {
            None
        };
        let resolved = stores.resolve_server(config, path).await?;
        let result = Self::start_resolved(name, &resolved, reporting, protocol_gate).await;
        if matches!(resolved, std::borrow::Cow::Borrowed(_)) {
            return result;
        }
        match result {
            Ok(mut upstream) => {
                upstream.config = config.clone();
                Ok(upstream)
            }
            Err(error) => {
                let secrets = failure::config_secrets(&resolved);
                let text = format!("{error:#}");
                if secrets.iter().any(|secret| text.contains(secret.as_str())) {
                    let redacted = failure::redact(&text, &secrets);
                    Err(if refuses_credentials(&error) {
                        anyhow::Error::new(crate::oauth::AuthRejected(redacted))
                    } else {
                        anyhow::anyhow!(redacted)
                    })
                } else {
                    Err(error)
                }
            }
        }
    }

    async fn start_resolved(
        name: &str,
        config: &ServerConfig,
        reporting: Reporting,
        protocol_gate: ProtocolGate,
    ) -> Result<UpstreamServer, anyhow::Error> {
        let Reporting { events, check_now } = reporting;

        let timeout_duration = Duration::from_secs(config.timeout_secs);
        let discovery = discovery::Discovery::default();
        let effective_protocol_mode =
            effective_upstream_protocol_mode(config.protocol_mode, protocol_gate.enabled());

        // Set once a stdio server is spawned, so a start that fails or times
        // out afterwards can say what the server wrote to stderr.
        let stderr_slot: std::sync::OnceLock<Arc<StderrTail>> = std::sync::OnceLock::new();

        let result = tokio::time::timeout(timeout_duration, async {
            match config.transport {
                TransportType::Stdio => {
                    let command = config
                        .command
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("stdio transport requires a command"))?;

                    let (login_path, path_source) = stdio_path().await;
                    let mut cmd = build_stdio_command(command, &config.args, config, login_path)?;

                    for (key, value) in &config.env {
                        cmd.env(key, value);
                    }

                    // Args are not logged: some servers take their API token
                    // as a command-line argument.
                    tracing::info!(
                        server = %name,
                        command = %command,
                        arg_count = config.args.len(),
                        sandbox = config.sandbox.as_ref().is_some_and(|sandbox| sandbox.enabled),
                        "spawning server process"
                    );

                    let (transport, stderr) =
                        rmcp::transport::child_process::TokioChildProcess::builder(cmd)
                            // Local tools return large artifacts before Plug spills them to disk.
                            .max_line_length(32 * 1024 * 1024)
                            .stderr(std::process::Stdio::piped())
                            .spawn()
                            .map_err(|e| spawn_error(command, &e, path_source))?;
                    let child_pid = transport.id();
                    let stderr_tail = stderr.map(|stderr| {
                        StderrTail::capture(
                            name,
                            stderr,
                            failure::config_secrets(config),
                            check_now,
                        )
                    });
                    if let Some(tail) = &stderr_tail {
                        let _ = stderr_slot.set(Arc::clone(tail));
                    }

                    let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
                    let handler = Arc::new(UpstreamClientHandler::new(
                        name,
                        Arc::clone(&tools),
                        events.clone(),
                        Duration::from_secs(config.call_timeout_secs),
                    ));

                    let client: McpClient = handler
                        .serve_with_lifecycle(
                            discovery.observe(transport),
                            client_lifecycle_mode(effective_protocol_mode),
                        )
                        .await
                        .map_err(|e| anyhow::anyhow!("failed to initialize client: {e}"))?;

                    Self::finish_upstream_connection(
                        name,
                        config,
                        client,
                        tools,
                        "stdio upstream",
                        discovery,
                        effective_protocol_mode,
                        protocol_gate,
                        ConnectionGeneration::new(),
                    )
                    .await
                    .map(|upstream| UpstreamServer {
                        child_pid,
                        stderr_tail,
                        ..upstream
                    })
                }
                TransportType::Http => {
                    let url = config
                        .url
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("HTTP transport requires a URL"))?;

                    let mut transport_config = StreamableHttpClientTransportConfig::with_uri(url);
                    transport_config.retry_config = Arc::new(crate::backoff::Backoff::STREAM);

                    // RMCP's auth_header accepts a raw token and adds the Bearer prefix.
                    if let Some(token) = resolve_upstream_auth(name, url, config).await? {
                        transport_config = transport_config.auth_header(token);
                    }

                    tracing::info!(
                        server = %name,
                        url = %url,
                        "connecting to HTTP upstream"
                    );

                    // Created before the transport so the client wrapper and
                    // the eventual `UpstreamServer` share one identity: the
                    // wrapper is the only thing that ever sees rmcp swap the
                    // upstream session, and it has to be able to say so.
                    let connection = ConnectionGeneration::new();
                    let transport = StreamableHttpClientTransport::with_client(
                        InitializedNotificationCompatHttpClient::new(
                            Arc::from(name),
                            connection.clone(),
                            events.clone(),
                        )?,
                        transport_config,
                    );

                    let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
                    let handler = Arc::new(UpstreamClientHandler::new(
                        name,
                        Arc::clone(&tools),
                        events.clone(),
                        Duration::from_secs(config.call_timeout_secs),
                    ));

                    match handler
                        .serve_with_lifecycle(
                            discovery.observe(transport),
                            client_lifecycle_mode(effective_protocol_mode),
                        )
                        .await
                    {
                        Ok(client) => {
                            Self::finish_upstream_connection(
                                name,
                                config,
                                client,
                                tools,
                                "HTTP upstream",
                                discovery,
                                effective_protocol_mode,
                                protocol_gate,
                                connection,
                            )
                            .await
                        }
                        Err(e) => {
                            let fall_back =
                                should_fallback_to_legacy_sse(effective_protocol_mode, &e);
                            let error = anyhow::Error::new(e)
                                .context("failed to connect to HTTP upstream");
                            if fall_back {
                                tracing::info!(
                                    server = %name,
                                    error = %error,
                                    "HTTP upstream looks legacy-SSE compatible; falling back"
                                );
                                Self::connect_sse_upstream(
                                    name,
                                    config,
                                    events,
                                    protocol_gate,
                                )
                                .await
                            } else {
                                Err(error)
                            }
                        }
                    }
                }
                TransportType::Sse => {
                    if effective_protocol_mode != UpstreamProtocolMode::Legacy {
                        anyhow::bail!(
                            "legacy SSE transport does not support {:?} MCP lifecycle negotiation",
                            effective_protocol_mode
                        );
                    }
                    Self::connect_sse_upstream(name, config, events, protocol_gate)
                        .await
                }
                TransportType::OpenApi => {
                    let document = crate::openapi::load(name, config).await?;

                    // The adapter is a real MCP server on the far end of an
                    // in-process pipe. It stops when the client side drops.
                    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
                    let adapter = crate::openapi::OpenApiServer::new(document, config)?;
                    let server_name = name.to_string();
                    tokio::spawn(async move {
                        let ended = match adapter.serve(server_io).await {
                            Ok(service) => service.waiting().await.map(|_| ()).map_err(|e| e.to_string()),
                            Err(error) => Err(error.to_string()),
                        };
                        if let Err(error) = ended {
                            tracing::debug!(server = %server_name, %error, "OpenAPI adapter stopped");
                        }
                    });

                    let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
                    let handler = Arc::new(UpstreamClientHandler::new(
                        name,
                        Arc::clone(&tools),
                        events.clone(),
                        Duration::from_secs(config.call_timeout_secs),
                    ));
                    let client: McpClient = handler
                        .serve(client_io)
                        .await
                        .map_err(|e| anyhow::anyhow!("failed to initialize client: {e}"))?;

                    Self::finish_upstream_connection(
                        name,
                        config,
                        client,
                        tools,
                        "OpenAPI upstream",
                        discovery::Discovery::default(),
                        UpstreamProtocolMode::Legacy,
                        protocol_gate,
                        ConnectionGeneration::new(),
                    )
                    .await
                }
            }
        })
        .await;

        // Not logged here: every caller logs a failure once, with the server
        // name and what it will do next, or returns it to the operator.
        match result {
            Ok(Ok(server)) => {
                if let Some(tail) = &server.stderr_tail {
                    tail.mark_running();
                }
                Ok(server)
            }
            Ok(Err(e)) => Err(match stderr_slot.get() {
                Some(tail) => tail.explain(name, e).await,
                None => e,
            }),
            Err(_) => {
                let e = anyhow::anyhow!(
                    "server '{name}' timed out after {}s during startup",
                    config.timeout_secs
                );
                Err(match stderr_slot.get() {
                    Some(tail) => tail.explain(name, e).await,
                    None => e,
                })
            }
        }
    }

    async fn connect_sse_upstream(
        name: &str,
        config: &ServerConfig,
        events: Weak<dyn UpstreamEvents>,
        protocol_gate: ProtocolGate,
    ) -> Result<UpstreamServer, anyhow::Error> {
        let url = config
            .url
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("SSE transport requires a URL"))?;

        let auth_token = resolve_upstream_auth(name, url, config).await?;
        let mut transport_config = LegacySseTransportConfig::with_uri(url)
            .endpoint_wait_timeout(Duration::from_secs(config.timeout_secs))
            .post_timeout(Duration::from_secs(config.timeout_secs));
        if let Some(token) = auth_token {
            transport_config = transport_config.auth_token(token.as_str());
        }

        tracing::info!(
            server = %name,
            url = %url,
            "connecting to legacy SSE upstream"
        );

        // Created before the transport so the retry loop and the eventual
        // `UpstreamServer` share one identity: the loop reconnects underneath
        // without anything above it being rebuilt, and advancing the shared
        // value is the only way that reaches the subscription registry.
        let connection = ConnectionGeneration::new();
        let transport_config = transport_config.session_observer({
            let connection = connection.clone();
            let events = events.clone();
            Arc::new(move || on_upstream_session_replaced(&connection, &events))
        });

        let transport = LegacySseClientTransport::connect(transport_config)
            .await
            .context("failed to connect to legacy SSE upstream")?;

        let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
        let handler = Arc::new(UpstreamClientHandler::new(
            name,
            Arc::clone(&tools),
            events,
            Duration::from_secs(config.call_timeout_secs),
        ));

        let client: McpClient = handler
            .serve(transport)
            .await
            .context("failed to connect to legacy SSE upstream")?;

        Self::finish_upstream_connection(
            name,
            config,
            client,
            tools,
            "legacy SSE upstream",
            discovery::Discovery::default(),
            UpstreamProtocolMode::Legacy,
            protocol_gate,
            connection,
        )
        .await
    }

    /// Every transport ends here, so the start paths cannot drift apart.
    #[allow(clippy::too_many_arguments)]
    async fn finish_upstream_connection(
        name: &str,
        config: &ServerConfig,
        client: McpClient,
        tools: Arc<ArcSwap<Vec<Tool>>>,
        transport_label: &str,
        discovery: discovery::Discovery,
        effective_protocol_mode: UpstreamProtocolMode,
        protocol_gate: ProtocolGate,
        connection: ConnectionGeneration,
    ) -> Result<UpstreamServer, anyhow::Error> {
        let server_info = client.peer().peer_info();
        let selected_protocol_version = server_info
            .as_ref()
            .map(|info| info.protocol_version.to_string())
            .unwrap_or_else(|| crate::protocol::SUPPORTED_PROTOCOL_VERSION.to_string());
        let protocol_era = crate::protocol::ProtocolEra::from_version(
            &server_info
                .as_ref()
                .map(|info| info.protocol_version.clone())
                .unwrap_or(rmcp::model::ProtocolVersion::V_2025_11_25),
        );
        let upstream = server_info.as_ref().and_then(|info| {
            info.server_info.as_ref().and_then(|implementation| {
                upstream_metadata_from_implementation(implementation, &selected_protocol_version)
            })
        });
        if let Some(info) = server_info.as_ref() {
            let implementation = info.server_info.as_ref();
            tracing::info!(
                server = %name,
                server_name = implementation.map(|value| value.name.as_ref()).unwrap_or("unknown"),
                server_version = implementation.map(|value| value.version.as_ref()).unwrap_or("unknown"),
                configured_protocol = ?config.protocol_mode,
                effective_protocol = ?effective_protocol_mode,
                selected_protocol = %info.protocol_version,
                "connected to {transport_label}"
            );
        }

        let mut capabilities = server_info
            .map(|info| info.capabilities.clone())
            .unwrap_or_default();
        let legacy = protocol_era == crate::protocol::ProtocolEra::Legacy;
        if !legacy {
            capabilities.extensions = None;
            capabilities.experimental = None;
        }

        // The legacy task probe runs beside the tool listing rather than after
        // it, and on its own short bound, so a legacy server that ignores
        // `tasks/list` costs at most the probe bound instead of its whole
        // start timeout.
        let probe_timeout =
            LEGACY_TASKS_PROBE_TIMEOUT.min(Duration::from_secs(config.call_timeout_secs));
        let (tools_result, ()) = tokio::join!(client.peer().list_all_tools(), async {
            if legacy {
                restore_legacy_task_capability(client.peer(), &mut capabilities, probe_timeout)
                    .await;
            }
        });
        let tools_result = tools_result.context("failed to list tools")?;
        tools.store(Arc::new(tools_result));

        Ok(UpstreamServer {
            name: name.to_string(),
            config: config.clone(),
            client,
            tools,
            capabilities,
            upstream,
            protocol_era,
            selected_protocol_version,
            protocol_note: if !legacy {
                None
            } else if config.protocol_mode == UpstreamProtocolMode::Legacy {
                Some("Configured for legacy MCP".into())
            } else if !protocol_gate.enabled() {
                Some("Modern upstream negotiation is disabled".into())
            } else {
                discovery.explanation()
            },
            protocol_gate,
            connection,
            child_pid: None,
            stderr_tail: None,
        })
    }

    /// Whether calls may be routed to `name`. A server not checked yet may.
    fn is_routable(&self, name: &str) -> bool {
        self.health
            .get(name)
            .is_none_or(|entry| entry.health.is_routable())
    }

    /// The running servers calls may be routed to, sorted by name.
    pub fn healthy_upstreams(&self) -> Vec<(String, Arc<UpstreamServer>)> {
        let mut routable: Vec<_> = self
            .servers
            .load()
            .iter()
            .filter(|(name, _)| self.is_routable(name))
            .map(|(name, upstream)| (name.clone(), Arc::clone(upstream)))
            .collect();
        routable.sort_by(|a, b| a.0.cmp(&b.0));
        routable
    }

    /// Every tool of every routable server, with its server's name.
    pub fn get_tools(&self) -> Vec<(String, rmcp::model::Tool)> {
        let mut result = Vec::new();
        for (server_name, upstream) in self.healthy_upstreams() {
            let tools = upstream.tools.load();
            result.extend(tools.iter().map(|tool| (server_name.clone(), tool.clone())));
        }
        result
    }

    pub(crate) async fn get_resources(&self) -> ListingResult<Resource> {
        self.list_all(
            "resources",
            |caps| caps.resources.is_some(),
            &self.last_resources,
            |upstream| async move { upstream.client.peer().list_all_resources().await },
        )
        .await
    }

    pub(crate) async fn get_resource_templates(&self) -> ListingResult<ResourceTemplate> {
        self.list_all(
            "resource templates",
            |caps| caps.resources.is_some(),
            &self.last_resource_templates,
            |upstream| async move { upstream.client.peer().list_all_resource_templates().await },
        )
        .await
    }

    pub(crate) async fn get_prompts(&self) -> ListingResult<Prompt> {
        self.list_all(
            "prompts",
            |caps| caps.prompts.is_some(),
            &self.last_prompts,
            |upstream| async move { upstream.client.peer().list_all_prompts().await },
        )
        .await
    }

    /// List one catalog dimension from every routable server that offers it,
    /// all at once, each bounded by its server's `call_timeout_secs` (the
    /// rmcp `list_all_*` calls carry no timeout of their own), so one stalled
    /// server cannot hold the whole refresh.
    async fn list_all<T, Fut>(
        &self,
        what: &str,
        offers: impl Fn(&ServerCapabilities) -> bool,
        last_known_good: &DashMap<String, Arc<Vec<T>>>,
        list: impl Fn(Arc<UpstreamServer>) -> Fut,
    ) -> ListingResult<T>
    where
        T: Clone,
        Fut: Future<Output = Result<Vec<T>, rmcp::service::ServiceError>>,
    {
        let targets: Vec<_> = self
            .healthy_upstreams()
            .into_iter()
            .filter(|(_, upstream)| offers(&upstream.capabilities))
            .collect();
        let results = join_all(targets.into_iter().map(|(server_name, upstream)| {
            let timeout_secs = upstream.config.call_timeout_secs;
            let listing = list(upstream);
            async move {
                let outcome =
                    match tokio::time::timeout(Duration::from_secs(timeout_secs), listing).await {
                        Ok(Ok(items)) => ListingOutcome::Fresh(items),
                        // A server without this list has an empty one. It is
                        // not a failure, and warning on every refresh buried
                        // the real ones.
                        Ok(Err(rmcp::service::ServiceError::McpError(error)))
                            if error.code == rmcp::model::ErrorCode::METHOD_NOT_FOUND =>
                        {
                            ListingOutcome::Fresh(Vec::new())
                        }
                        Ok(Err(error)) => {
                            tracing::warn!(server = %server_name, error = %error, "failed to list {what}; carrying last-known-good");
                            ListingOutcome::Unavailable
                        }
                        Err(_) => {
                            tracing::warn!(
                                server = %server_name,
                                timeout_secs,
                                "timed out listing {what}; carrying last-known-good"
                            );
                            ListingOutcome::Unavailable
                        }
                    };
                (server_name, outcome)
            }
        }))
        .await;

        let mut items = Vec::new();
        let mut degraded = BTreeSet::new();
        for (server_name, outcome) in results {
            let listed = match outcome {
                ListingOutcome::Fresh(fresh) => {
                    let fresh = Arc::new(fresh);
                    last_known_good.insert(server_name.clone(), Arc::clone(&fresh));
                    Some(fresh)
                }
                ListingOutcome::Unavailable => {
                    // Degraded whether or not there is a last-known-good to
                    // serve, its first listing included: marking it only when
                    // a cache exists would report a failing server healthy.
                    degraded.insert(server_name.clone());
                    last_known_good
                        .get(&server_name)
                        .map(|cached| Arc::clone(cached.value()))
                }
            };
            for item in listed.iter().flat_map(|listed| listed.iter()) {
                items.push((server_name.clone(), item.clone()));
            }
        }
        ListingResult { items, degraded }
    }

    pub fn healthy_capabilities(&self) -> Vec<ServerCapabilities> {
        self.healthy_upstreams()
            .into_iter()
            .map(|(_, upstream)| upstream.capabilities.clone())
            .collect()
    }

    /// Returns an Arc clone for wait-free access — no lock held.
    pub fn get_upstream(&self, server_name: &str) -> Option<Arc<UpstreamServer>> {
        let servers = self.servers.load();
        servers.get(server_name).cloned()
    }

    pub fn get_upstream_metadata(&self, server_name: &str) -> Option<UpstreamServerMetadata> {
        let servers = self.servers.load();
        servers
            .get(server_name)
            .and_then(|upstream| upstream.upstream.clone())
    }

    /// Swaps in an empty map (serialized with `server_map_write_lock`, like
    /// every other writer to `self.servers`), then retires every server that
    /// was in it and clears its state.
    pub async fn shutdown_all(&self) {
        // Tell every pending grace-period retirement task (from replace_server)
        // to skip its sleep and retire now, then wait for them so no
        // old-generation upstream (child process, HTTP connection, OAuth
        // refresh timer) outlives the engine reporting shutdown complete.
        // Bounded: a wedged retirement must not hang shutdown forever.
        // send_replace (not send): watch's send fails and does NOT store the
        // value when no receivers exist — the common case, since receivers
        // only exist while grace tasks are pending. The latch must still be
        // observable by a grace task spawned by a replace_server racing us.
        self.shutdown_signal.send_replace(true);
        {
            let mut retire_tasks = self.retire_tasks.lock().await;
            let bounded_join = tokio::time::timeout(Duration::from_secs(5), async {
                while retire_tasks.join_next().await.is_some() {}
            })
            .await;
            if bounded_join.is_err() {
                tracing::warn!(
                    "grace-period retirement tasks did not finish within the 5s shutdown \
                     bound; a retirement may be stuck on a dead resource"
                );
            }
        }

        // Swap in empty map — after this, no new code can access the servers.
        // Serialize under the same lock insert_upstream/remove_upstream use so a
        // concurrent RCU update can't clone the pre-swap map and store() after us.
        let old = {
            let _guard = self
                .server_map_write_lock
                .lock()
                .expect("server map write mutex poisoned");
            self.servers.swap(Arc::new(HashMap::new()))
        };

        // Owning the entries lets each retirement take its server whole; a map
        // someone else still holds keeps its own references.
        let entries: Vec<(String, Arc<UpstreamServer>)> =
            Arc::unwrap_or_clone(old).into_iter().collect();

        if !entries.is_empty() {
            tracing::info!(count = entries.len(), "shutting down upstream servers");
            join_all(entries.into_iter().map(|(name, upstream_arc)| async move {
                // A request still in flight on this connection holds a clone:
                // the daemon forwards roots/list_changed to every upstream as
                // its clients disconnect, which races this. Cancelling fails
                // that request, so its holder lets go within moments.
                upstream_arc.client.cancellation_token().cancel();
                let deadline = tokio::time::Instant::now() + RETIRE_OWNERSHIP_WAIT;
                while Arc::strong_count(&upstream_arc) > 1 && tokio::time::Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                retire_upstream_owned(name, upstream_arc, "shutdown_all").await;
            }))
            .await;
        }

        self.health.clear();
        self.configured_auth.clear();
        self.settings.clear();
        self.circuit_breakers.clear();
        self.metrics.clear();
        self.last_resources.clear();
        self.last_resource_templates.clear();
        self.last_prompts.clear();
        self.availability.clear();
        self.last_errors.clear();
        self.semaphores.clear();
    }

    /// Return health/status information for all servers.
    pub fn server_statuses(&self) -> Vec<ServerStatus> {
        let servers = self.servers.load();
        let mut statuses: Vec<ServerStatus> = servers
            .values()
            .map(|upstream| {
                let health = self
                    .health
                    .get(&upstream.name)
                    .map_or(ServerHealth::Healthy, |h| h.health);
                let auth_status = Self::auth_status_from_configured_auth(
                    Self::configured_auth_for_server(&upstream.config),
                    health,
                );
                ServerStatus {
                    server_id: upstream.name.clone(),
                    health,
                    tool_count: upstream.tools.load().len(),
                    auth_status,
                    upstream: upstream.upstream.clone(),
                    metrics: Some(self.metrics_snapshot_or_default(&upstream.name)),
                    availability: self.availability_for(&upstream.name, health),
                    protocol_note: upstream.protocol_note.clone(),
                    selected_protocol_era: Some(upstream.protocol_era),
                    selected_protocol_version: Some(upstream.selected_protocol_version.clone()),
                    error: self.error_for(&upstream.name, health),
                    last_seen: None,
                }
            })
            .collect();

        for entry in &self.health {
            if servers.contains_key(entry.key()) {
                continue;
            }
            let configured_auth = self
                .configured_auth
                .get(entry.key())
                .map(|value| *value)
                .unwrap_or(ConfiguredAuth::None);
            let auth_status = Self::auth_status_from_configured_auth(configured_auth, entry.health);
            statuses.push(ServerStatus {
                server_id: entry.key().clone(),
                health: entry.health,
                tool_count: 0,
                auth_status,
                upstream: None,
                metrics: self.metrics_snapshot(entry.key()),
                availability: self.availability_for(entry.key(), entry.health),
                protocol_note: None,
                selected_protocol_era: None,
                selected_protocol_version: None,
                error: self.error_for(entry.key(), entry.health),
                last_seen: None,
            });
        }

        statuses.sort_by(|a, b| a.server_id.cmp(&b.server_id));
        statuses
    }

    /// The last failure reason for `name`, only while it is unhealthy: a
    /// server that recovered on its own has nothing to explain.
    fn error_for(&self, name: &str, health: ServerHealth) -> Option<String> {
        if health == ServerHealth::Healthy {
            return None;
        }
        self.last_errors.get(name).map(|error| error.clone())
    }

    /// Whether every call slot of `name` is taken by a running call.
    pub(crate) fn busy_with_a_call(&self, name: &str) -> bool {
        self.semaphores
            .get(name)
            .is_some_and(|semaphore| semaphore.available_permits() == 0)
    }

    /// Have every server checked now, and every server that is down retried
    /// now from the shortest wait.
    pub fn check_servers_now(&self) {
        self.check_now.notify_waiters();
    }

    pub(crate) fn check_now_signal(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.check_now)
    }

    /// Mark `name` down, so status shows it and recovery takes it on.
    pub fn mark_start_failure(&self, name: &str) {
        self.health.insert(name.to_string(), HealthState::failed());
    }

    /// Mark a server as requiring OAuth authentication, and say so to
    /// clients. Every path that finds a server needs sign-in comes here.
    /// AuthRequired is sticky — it persists until explicit credential provision + reconnect.
    pub fn mark_auth_required(&self, name: &str) {
        self.configured_auth
            .insert(name.to_string(), ConfiguredAuth::Oauth);
        self.health
            .insert(name.to_string(), HealthState::auth_required());
        if let Some(events) = self.events.upgrade() {
            events.auth_required(name);
        }
    }

    /// Start a single server and register it in the manager.
    pub async fn start_and_register(
        &self,
        name: &str,
        config: &ServerConfig,
    ) -> Result<(), anyhow::Error> {
        let upstream = self.start_server(name, config).await?;
        self.register_started(name, upstream);
        Ok(())
    }

    /// Register a freshly started upstream: a clean health entry, fresh call
    /// guards, and the effective log level.
    fn register_started(&self, name: &str, upstream: UpstreamServer) {
        let upstream = Arc::new(upstream);
        self.install_call_guards(name, &upstream.config, true);
        self.insert_upstream(name.to_string(), Arc::clone(&upstream));
        self.health.insert(name.to_string(), HealthState::new());
        self.last_errors.remove(name);
        self.spawn_initial_log_level(name, &upstream);
    }

    /// Give `name` the per-server concurrency limit and circuit breaker every
    /// call path expects, plus its configured auth kind.
    ///
    /// `fresh` (a new start) installs new guards. Otherwise (a reconnect) an
    /// existing semaphore is kept so in-flight permits stay accounted for, an
    /// existing breaker is reset, and whichever is missing is created: a
    /// server that failed at boot has neither until it first recovers.
    fn install_call_guards(&self, name: &str, config: &ServerConfig, fresh: bool) {
        self.configured_auth
            .insert(name.to_string(), Self::configured_auth_for_server(config));
        self.settings
            .insert(name.to_string(), Arc::new(config.clone()));
        let new_semaphore = || Arc::new(tokio::sync::Semaphore::new(config.max_concurrent));
        let new_breaker = || Arc::new(CircuitBreaker::new(CircuitBreakerConfig::default()));
        if fresh {
            self.semaphores.insert(name.to_string(), new_semaphore());
            if config.circuit_breaker_enabled {
                self.circuit_breakers
                    .insert(name.to_string(), new_breaker());
            }
            return;
        }
        // Read-only check first: a queued call holds a read guard on this
        // map while it waits for a permit, and `entry()` would block on the
        // shard write lock until that call finishes.
        if !self.semaphores.contains_key(name) {
            self.semaphores.insert(name.to_string(), new_semaphore());
        }
        if let Some(cb) = self.circuit_breakers.get(name) {
            cb.reset();
        } else if config.circuit_breaker_enabled {
            self.circuit_breakers
                .insert(name.to_string(), new_breaker());
        }
    }

    /// Apply to running `name` the settings that need no restart: its call
    /// limit, its circuit breaker, and how its tools are named. Calls already
    /// holding a slot finish under the old limit.
    pub(crate) fn apply_live_settings(&self, name: &str, config: &ServerConfig) {
        let previous = self.settings(name);
        if previous
            .as_ref()
            .is_none_or(|previous| previous.max_concurrent != config.max_concurrent)
        {
            self.semaphores.insert(
                name.to_string(),
                Arc::new(tokio::sync::Semaphore::new(config.max_concurrent)),
            );
        }
        if !config.circuit_breaker_enabled {
            self.circuit_breakers.remove(name);
        } else if !self.circuit_breakers.contains_key(name) {
            self.circuit_breakers.insert(
                name.to_string(),
                Arc::new(CircuitBreaker::new(CircuitBreakerConfig::default())),
            );
        }
        self.settings
            .insert(name.to_string(), Arc::new(config.clone()));
    }

    /// The circuit breaker every call to `name` goes through, if it has one.
    pub(crate) fn circuit_breaker(&self, name: &str) -> Option<Arc<CircuitBreaker>> {
        self.circuit_breakers
            .get(name)
            .map(|entry| Arc::clone(entry.value()))
    }

    /// The slots that bound how many calls to `name` run at once.
    pub(crate) fn call_slots(&self, name: &str) -> Option<Arc<tokio::sync::Semaphore>> {
        self.semaphores
            .get(name)
            .map(|entry| Arc::clone(entry.value()))
    }

    /// `name`'s current settings, while it runs.
    pub(crate) fn settings(&self, name: &str) -> Option<Arc<ServerConfig>> {
        self.settings
            .get(name)
            .map(|entry| Arc::clone(entry.value()))
    }

    /// Push the router's effective log level to a newly registered upstream so
    /// every upstream converges on the same level whichever way it came up:
    /// boot, reload, or reconnect. Runs in the background on a short bound so
    /// a server that never answers `logging/setLevel` holds up nothing.
    fn spawn_initial_log_level(&self, name: &str, upstream: &UpstreamServer) {
        if upstream.capabilities.logging.is_none() {
            return;
        }
        let Some(events) = self.events.upgrade() else {
            return;
        };
        let params = SetLevelRequestParams::new(events.log_level());
        let peer = upstream.client.peer().clone();
        let name = name.to_string();
        tokio::spawn(async move {
            match tokio::time::timeout(INITIAL_LOG_LEVEL_TIMEOUT, peer.set_level(params)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::debug!(
                    server = %name,
                    error = %error,
                    "failed to apply initial log level"
                ),
                Err(_) => tracing::debug!(
                    server = %name,
                    "timed out applying initial log level"
                ),
            }
        });
    }

    /// Stop and remove a single upstream server.
    pub async fn stop_server(&self, name: &str) {
        self.last_errors.remove(name);
        // A server that never connected, one waiting for sign-in or one that
        // failed to start, has a status but no upstream. Forget it too, or a
        // removed server stays in the list.
        self.health.remove(name);
        self.configured_auth.remove(name);
        self.settings.remove(name);
        self.circuit_breakers.remove(name);
        self.metrics.remove(name);
        self.last_resources.remove(name);
        self.last_resource_templates.remove(name);
        self.last_prompts.remove(name);
        self.availability.remove(name);
        self.semaphores.remove(name);
        if let Some(upstream_arc) = self.remove_upstream(name) {
            retire_upstream_owned(name.to_string(), upstream_arc, "stop").await;
        }
    }

    /// Swap in a reconnected upstream and reset its health and breaker.
    ///
    /// Only for an upstream connected against the live config: use
    /// `Engine::commit_replacement`, which checks that, or a removed server
    /// comes back.
    ///
    /// Unlike [`stop_server`], the last-known-good listing caches (`last_resources`,
    /// `last_resource_templates`, `last_prompts`) and `availability` are intentionally
    /// preserved across replacement: the same logical upstream is reconnecting, so
    /// carrying its catalog forward keeps subscriptions and routes stable until its
    /// first post-reconnect listing succeeds. They are overwritten on the next Fresh
    /// listing and reclaimed by `stop_server`/`update_availability` if the server is
    /// removed from config.
    pub(crate) async fn replace_server(&self, name: &str, upstream: UpstreamServer) {
        self.install_call_guards(name, &upstream.config, false);
        self.spawn_initial_log_level(name, &upstream);
        let old_upstream = self.insert_upstream(name.to_string(), Arc::new(upstream));

        self.finish_replacement(name, old_upstream).await;
    }

    async fn finish_replacement(&self, name: &str, old_upstream: Option<Arc<UpstreamServer>>) {
        if let Some(mut entry) = self.health.get_mut(name) {
            *entry = HealthState::new();
        }
        self.last_errors.remove(name);

        tracing::info!(server = %name, "server replaced after reconnection");

        if let Some(old_upstream) = old_upstream {
            if Arc::strong_count(&old_upstream) > 1 {
                let name = name.to_string();
                let mut shutdown_rx = self.shutdown_signal.subscribe();
                let grace = self.replacement_grace;
                let mut retire_tasks = self.retire_tasks.lock().await;
                retire_tasks.spawn(async move {
                    tokio::select! {
                        _ = tokio::time::sleep(grace) => {}
                        // Engine is shutting down: skip the rest of the grace
                        // period and retire immediately.
                        _ = shutdown_rx.wait_for(|v| *v) => {}
                    }
                    retire_upstream_owned(name, old_upstream, "replace_after_grace").await;
                });
                // Reap already-finished grace tasks so the set doesn't grow
                // unboundedly across many replacements.
                while retire_tasks.try_join_next().is_some() {}
            } else {
                retire_upstream_owned(name.to_string(), old_upstream, "replace").await;
            }
        }
    }
}

pub(crate) async fn retire_upstream_owned(
    name: String,
    upstream_arc: Arc<UpstreamServer>,
    reason: &str,
) {
    if let Some(tail) = &upstream_arc.stderr_tail {
        tail.mark_retiring();
    }
    upstream_arc.client.cancellation_token().cancel();

    match Arc::try_unwrap(upstream_arc) {
        Ok(mut upstream) => {
            let child_pid = upstream.child_pid;
            let close = upstream
                .client
                .close_with_timeout(UPSTREAM_REPLACEMENT_SHUTDOWN_TIMEOUT);
            tokio::pin!(close);
            // Closing stdin is the polite stop. A server that keeps running
            // after it (Figma holds a WebSocket server open) gets SIGTERM, as
            // the MCP stdio lifecycle prescribes, instead of waiting out the
            // timeout and rmcp's SIGKILL after it.
            let closed = match tokio::time::timeout(STDIO_EOF_GRACE, &mut close).await {
                Ok(closed) => closed,
                Err(_) => {
                    if let Some(pid) = child_pid {
                        terminate_process(pid).await;
                    }
                    close.await
                }
            };
            match closed {
                Ok(Some(_)) => {
                    tracing::info!(server = %name, reason, "retired upstream cleanly");
                }
                Ok(None) => {
                    tracing::warn!(
                        server = %name,
                        reason,
                        timeout_secs = UPSTREAM_REPLACEMENT_SHUTDOWN_TIMEOUT.as_secs(),
                        "upstream shutdown timed out after cancellation"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        server = %name,
                        reason,
                        error = %error,
                        "upstream shutdown join failed after cancellation"
                    );
                }
            }
        }
        Err(arc) => {
            tracing::warn!(
                server = %name,
                reason,
                holders = Arc::strong_count(&arc) - 1,
                "could not take ownership of upstream; sent cancellation and dropped Arc"
            );
            drop(arc);
        }
    }
}

/// How long shutdown waits for other holders of a cancelled upstream to let go
/// before it gives up on closing it.
const RETIRE_OWNERSHIP_WAIT: Duration = Duration::from_secs(1);

/// How long a stdio server gets to exit on its own after stdin closes before
/// it is sent SIGTERM.
const STDIO_EOF_GRACE: Duration = Duration::from_millis(250);

async fn terminate_process(pid: u32) {
    // No `unsafe` in this codebase, so no direct kill(2).
    let status = tokio::process::Command::new("/bin/kill")
        .args(["-TERM", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
    if let Err(error) = status {
        tracing::debug!(pid, %error, "could not send SIGTERM to upstream process");
    }
}

impl Default for ServerManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Resolve the bearer token to send to a remote upstream: the verified OAuth
/// token for `auth = "oauth"`, the static `auth_token` otherwise. Shared by
/// the HTTP and legacy SSE paths.
async fn resolve_upstream_auth(
    name: &str,
    url: &str,
    config: &ServerConfig,
) -> Result<Option<String>, anyhow::Error> {
    reqwest::Url::parse(url).map_err(|e| anyhow::anyhow!("invalid URL '{url}': {e}"))?;

    if !config.is_oauth() {
        return Ok(config.auth_token.as_ref().map(|t| t.as_str().to_string()));
    }
    match crate::oauth::verified_access_token_for_resource(
        name,
        url,
        Duration::from_secs(config.timeout_secs),
    )
    .await
    {
        Ok(Some(token)) => Ok(Some(token)),
        Err(error) => Err(anyhow::anyhow!(
            "OAuth authority verification failed for server '{name}': {error}"
        )),
        Ok(None) => {
            tracing::info!(
                server = %name,
                "OAuth server has no available token, marking AuthRequired"
            );
            Err(anyhow::Error::new(crate::oauth::AuthRejected(format!(
                "OAuth authorization required for server '{name}'. Run `plug auth login --server {name}` to authenticate."
            ))))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::post;
    use axum::{Json, Router};

    use super::*;

    use crate::config::{ServerConfig, TransportType};
    use crate::proxy::RouterConfig;

    fn stdio_test_config(command: &str, args: &[&str], timeout_secs: u64) -> ServerConfig {
        ServerConfig {
            command: Some(command.to_string()),
            args: args.iter().map(|a| a.to_string()).collect(),
            timeout_secs,
            ..Default::default()
        }
    }

    /// `start_all` reports each server the moment that server's own start attempt
    /// resolves. Reporting only after every server settled meant one slow upstream
    /// held back the health tasks of all the others, so an upstream that failed the
    /// initial connect but came back moments later went unnoticed for that whole
    /// time.
    #[tokio::test]
    async fn start_all_reports_each_server_as_it_settles() {
        let mut config = Config::default();
        config.servers.insert(
            "fast".to_string(),
            stdio_test_config("/nonexistent/plug-start-all-test-binary", &[], 30),
        );
        config.servers.insert(
            "slow".to_string(),
            stdio_test_config("/bin/sleep", &["30"], 30),
        );

        let manager = Arc::new(ServerManager::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let starting = {
            let manager = Arc::clone(&manager);
            tokio::spawn(async move {
                manager
                    .start_all(&config, move |name| {
                        let _ = tx.send(name.to_string());
                    })
                    .await;
            })
        };

        let settled = tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("the fast server settles without waiting for the slow one")
            .expect("a settled server name is reported");
        assert_eq!(settled, "fast");
        assert!(
            !starting.is_finished(),
            "the slow server should still be starting when the fast one is reported"
        );

        starting.abort();
    }

    fn session_watcher() -> (
        InitializedNotificationCompatHttpClient,
        ConnectionGeneration,
    ) {
        let connection = ConnectionGeneration::new();
        let client = InitializedNotificationCompatHttpClient::new(
            Arc::from("watched"),
            connection.clone(),
            // Dangling: these tests exercise the generation half of the
            // reaction, and a router that cannot be upgraded simply skips the
            // refresh kick.
            no_events(),
        )
        .expect("build the HTTP client");
        (client, connection)
    }

    #[test]
    fn the_first_observed_session_is_not_a_replacement() {
        let (client, connection) = session_watcher();
        let before = connection.get();

        client.observe_session(Some(&Arc::from("session-a")));

        assert_eq!(
            connection.get(),
            before,
            "establishing the initial session must not look like losing one"
        );
    }

    #[test]
    fn repeating_a_session_id_leaves_the_connection_generation_alone() {
        let (client, connection) = session_watcher();
        client.observe_session(Some(&Arc::from("session-a")));
        let before = connection.get();

        for _ in 0..5 {
            client.observe_session(Some(&Arc::from("session-a")));
        }

        assert_eq!(connection.get(), before);
    }

    #[test]
    fn a_new_session_id_advances_the_connection_generation() {
        let (client, connection) = session_watcher();
        client.observe_session(Some(&Arc::from("session-a")));
        let before = connection.get();

        client.observe_session(Some(&Arc::from("session-b")));

        let after = connection.get();
        assert_ne!(
            after, before,
            "rmcp re-initialized under us; the subscriptions the old session held are gone"
        );

        // And the replacement is itself a stable identity, not a value that
        // keeps moving on every subsequent call.
        client.observe_session(Some(&Arc::from("session-b")));
        assert_eq!(connection.get(), after);
    }

    #[test]
    fn a_missing_session_id_is_never_a_replacement() {
        let (client, connection) = session_watcher();
        client.observe_session(Some(&Arc::from("session-a")));
        let before = connection.get();

        // Stateless upstreams answer without a session id forever. Treating
        // that as a change would resubscribe on every single request.
        for _ in 0..5 {
            client.observe_session(None);
        }

        assert_eq!(connection.get(), before);
    }

    #[test]
    fn availability_for_defaults_by_health_then_prefers_recorded_state() {
        let sm = ServerManager::new();
        // No recorded availability yet: derive from health.
        assert_eq!(
            sm.availability_for("x", ServerHealth::Healthy),
            Availability::Healthy
        );
        assert_eq!(
            sm.availability_for("x", ServerHealth::Degraded),
            Availability::Healthy,
            "degraded *health* (connection) is still routable; catalog availability defaults healthy until a refresh records otherwise"
        );
        assert_eq!(
            sm.availability_for("x", ServerHealth::Failed),
            Availability::Absent
        );
        assert_eq!(
            sm.availability_for("x", ServerHealth::AuthRequired),
            Availability::Absent
        );

        // A recorded availability takes precedence over the health-derived default.
        sm.availability
            .insert("x".to_string(), Availability::Degraded);
        assert_eq!(
            sm.availability_for("x", ServerHealth::Healthy),
            Availability::Degraded
        );
    }

    #[test]
    fn update_availability_evicts_servers_no_longer_configured() {
        let sm = ServerManager::new();
        // Seed a stale availability for a server that is not in the (empty) config.
        sm.availability
            .insert("ghost".to_string(), Availability::Degraded);
        sm.update_availability(&BTreeSet::new());
        assert!(
            sm.availability.get("ghost").is_none(),
            "availability for a server absent from config must be dropped"
        );
    }
    use rmcp::ServiceExt;
    use rmcp::handler::server::ServerHandler;
    use rmcp::model::RequestParamsMeta;
    use rmcp::model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ClientJsonRpcMessage,
        ClientRequest, ContentBlock, GetPromptResponse, GetPromptResult, Icon, Implementation,
        InitializeResult, ListPromptsResult, ListResourceTemplatesResult, ListResourcesResult,
        ListToolsResult, Prompt, PromptMessage, ReadResourceResponse, ReadResourceResult,
        RequestId, Resource, ResourceContents, ResourceTemplate, Role, ServerCapabilities,
        ServerInfo, ServerJsonRpcMessage, ServerResult, Tool,
    };
    use rmcp::service::{Peer, RequestContext, RoleServer};
    use tokio::sync::{Notify, watch};

    #[test]
    fn upstream_metrics_record_success_error_and_recovery() {
        let sm = ServerManager::new();

        // No calls yet -> no snapshot.
        assert!(sm.metrics_snapshot("s1").is_none());

        // Success: counted, no error, not degraded.
        sm.record_call("s1", true, 10);
        let snap = sm.metrics_snapshot("s1").expect("metrics after success");
        assert_eq!(snap.call_count, 1);
        assert_eq!(snap.error_count, 0);
        assert_eq!(snap.last_latency_ms, 10);
        assert!(snap.degraded_since_epoch_secs.is_none());
        assert_eq!(snap.circuit_state, "closed");

        // Failure: error counted and degraded_since set.
        sm.record_call("s1", false, 25);
        let snap = sm.metrics_snapshot("s1").expect("metrics after failure");
        assert_eq!(snap.call_count, 2);
        assert_eq!(snap.error_count, 1);
        assert_eq!(snap.last_latency_ms, 25);
        assert!(
            snap.degraded_since_epoch_secs.is_some(),
            "degraded_since should be set after a failure"
        );

        // Recovery: a subsequent success clears degraded_since.
        sm.record_call("s1", true, 5);
        let snap = sm.metrics_snapshot("s1").expect("metrics after recovery");
        assert_eq!(snap.error_count, 1, "error count is cumulative");
        assert!(
            snap.degraded_since_epoch_secs.is_none(),
            "degraded_since should clear after a success"
        );
    }

    #[test]
    fn metrics_snapshot_or_default_is_zero_filled_for_uncalled_server() {
        // Schema stability: a known server with no recorded calls still yields a
        // zero-valued snapshot (never a missing metrics object).
        let sm = ServerManager::new();
        let snap = sm.metrics_snapshot_or_default("never-called");
        assert_eq!(snap.call_count, 0);
        assert_eq!(snap.error_count, 0);
        assert_eq!(snap.last_latency_ms, 0);
        assert!(snap.degraded_since_epoch_secs.is_none());
        assert_eq!(snap.circuit_state, "closed");
    }

    #[test]
    fn upstream_metadata_normalizes_server_icons() {
        let implementation = Implementation::new("iMessage Max", "1.2.1")
            .with_title("iMessage Max")
            .with_description("Local messages")
            .with_website_url("https://example.com/imessage")
            .with_icons(vec![
                Icon::new("data:image/png;base64,aGVsbG8=").with_sizes(vec!["64x64".to_string()]),
                Icon::new("file:///tmp/icon.png").with_mime_type("image/png"),
            ]);

        let metadata = upstream_metadata_from_implementation(
            &implementation,
            crate::protocol::SUPPORTED_PROTOCOL_VERSION,
        )
        .expect("metadata present");

        assert_eq!(metadata.name, "iMessage Max");
        assert_eq!(metadata.title.as_deref(), Some("iMessage Max"));
        assert_eq!(metadata.icons.as_ref().map(Vec::len), Some(1));
        assert_eq!(
            metadata.icons.as_ref().unwrap()[0].mime_type.as_deref(),
            Some("image/png")
        );
    }

    #[test]
    fn upstream_metadata_preserves_required_identity_without_optional_fields() {
        let implementation = Implementation::new("plain-server", "0.1.0");

        let metadata = upstream_metadata_from_implementation(
            &implementation,
            crate::protocol::SUPPORTED_PROTOCOL_VERSION,
        )
        .expect("metadata present");

        assert_eq!(metadata.name, "plain-server");
        assert_eq!(metadata.version, "0.1.0");
        assert_eq!(metadata.title, None);
        assert_eq!(metadata.icons, None);
    }

    /// A streamable-HTTP `initialize` that failed with `error`.
    fn initialize_failed(
        error: StreamableHttpError<reqwest::Error>,
    ) -> rmcp::service::ClientInitializeError {
        rmcp::service::ClientInitializeError::TransportError {
            error: rmcp::transport::DynamicTransportError::from_parts(
                "test",
                std::any::TypeId::of::<()>(),
                Box::new(error),
            ),
            context: "send initialize request".into(),
        }
    }

    /// Whether an OAuth server whose `initialize` failed with `error` asks
    /// its owner to sign in again.
    fn initialize_needs_sign_in(error: rmcp::service::ClientInitializeError) -> bool {
        let mut oauth = test_server_config();
        oauth.auth = Some("oauth".to_string());
        start_needs_sign_in(
            &oauth,
            &anyhow::Error::new(error).context("failed to connect to HTTP upstream"),
        )
    }

    #[test]
    fn a_403_asking_for_more_scope_needs_sign_in_and_others_do_not() {
        let forbidden = |challenge: &str| {
            initialize_failed(StreamableHttpError::InsufficientScope(
                rmcp::transport::streamable_http_client::InsufficientScopeError::new(
                    challenge.to_string(),
                    None,
                ),
            ))
        };
        assert!(initialize_needs_sign_in(forbidden(
            r#"Bearer error="insufficient_scope", scope="files:write""#
        )));
        assert!(!initialize_needs_sign_in(forbidden(
            r#"Bearer realm="files""#
        )));
    }

    #[test]
    fn a_refusal_with_a_status_is_judged_by_it_not_by_its_words() {
        let mut oauth = test_server_config();
        oauth.auth = Some("oauth".to_string());
        let http = anyhow::Error::new(initialize_failed(
            StreamableHttpError::UnexpectedServerResponse(
                "HTTP 403 Forbidden: Unauthorized (401)".into(),
            ),
        ))
        .context("failed to connect to HTTP upstream");
        assert!(!start_needs_sign_in(&oauth, &http), "{http:#}");
        let sse = anyhow::Error::new(
            crate::transport::sse_client::LegacySseError::UnexpectedStatus {
                status: reqwest::StatusCode::FORBIDDEN,
                challenge: None,
                body: "Unauthorized".into(),
            },
        )
        .context("failed to connect to legacy SSE upstream");
        assert!(!start_needs_sign_in(&oauth, &sse), "{sse:#}");
        let forbidden = || crate::transport::sse_client::LegacySseError::UnexpectedStatus {
            status: reqwest::StatusCode::FORBIDDEN,
            challenge: None,
            body: "Unauthorized".into(),
        };
        let list_tools = |error: Box<dyn std::error::Error + Send + Sync>| {
            anyhow::Error::new(rmcp::service::ServiceError::TransportSend(
                rmcp::transport::DynamicTransportError::from_parts(
                    "test",
                    std::any::TypeId::of::<()>(),
                    error,
                ),
            ))
            .context("failed to list tools")
        };
        let http_list = list_tools(Box::new(
            StreamableHttpError::<reqwest::Error>::UnexpectedServerResponse(
                "HTTP 403 Forbidden: Unauthorized (401)".into(),
            ),
        ));
        assert!(!start_needs_sign_in(&oauth, &http_list), "{http_list:#}");
        let sse_list = list_tools(Box::new(forbidden()));
        assert!(!start_needs_sign_in(&oauth, &sse_list), "{sse_list:#}");
        let refused = list_tools(Box::new(
            StreamableHttpError::<reqwest::Error>::UnexpectedServerResponse(
                "HTTP 401 Unauthorized: expired".into(),
            ),
        ));
        assert!(start_needs_sign_in(&oauth, &refused), "{refused:#}");
        // rmcp reports its OAuth failures only as text.
        let text = anyhow::anyhow!("OAuth authorization required");
        assert!(start_needs_sign_in(&oauth, &text));
        assert!(!start_needs_sign_in(&test_server_config(), &text));
    }

    #[test]
    fn only_a_405_to_a_legacy_mode_initialize_falls_back_to_sse() {
        let refused = |message: &'static str| {
            initialize_failed(StreamableHttpError::UnexpectedServerResponse(
                message.into(),
            ))
        };
        let method_not_allowed = refused("HTTP 405 Method Not Allowed: ");
        assert!(should_fallback_to_legacy_sse(
            UpstreamProtocolMode::Legacy,
            &method_not_allowed
        ));
        for mode in [UpstreamProtocolMode::Auto, UpstreamProtocolMode::Modern] {
            assert!(!should_fallback_to_legacy_sse(mode, &method_not_allowed));
        }
        for message in [
            "HTTP 401 Unauthorized: ",
            "HTTP 404 Not Found: ",
            "HTTP 500 Internal Server Error: ",
        ] {
            assert!(!should_fallback_to_legacy_sse(
                UpstreamProtocolMode::Legacy,
                &refused(message)
            ));
        }
        assert_eq!(
            initialize_refused_with(&refused("HTTP 401 Unauthorized: ")),
            Some(401)
        );
        assert!(initialize_needs_sign_in(refused("HTTP 401 Unauthorized: ")));
        assert!(!initialize_needs_sign_in(refused("HTTP 403 Forbidden: ")));
    }

    #[test]
    fn a_stdio_server_gets_the_dotenv_variables_plug_lacks() {
        let env_file = crate::config::env::env_file_path(&crate::paths::default_config_path());
        std::fs::create_dir_all(env_file.parent().unwrap()).unwrap();
        std::fs::write(
            &env_file,
            "PLUG_TEST_ONLY_IN_DOTENV=from-dotenv\nHOME=/not/home\nPATH=/from/dotenv\n",
        )
        .unwrap();
        let cmd = build_stdio_command(
            "/bin/echo",
            &[],
            &test_server_config(),
            Some(OsStr::new("/login/path")),
        )
        .unwrap();
        let envs: HashMap<_, _> = cmd.as_std().get_envs().collect();
        assert_eq!(
            envs[OsStr::new("PLUG_TEST_ONLY_IN_DOTENV")],
            Some(OsStr::new("from-dotenv"))
        );
        assert_eq!(envs[OsStr::new("PATH")], Some(OsStr::new("/login/path")));
        assert!(!envs.contains_key(OsStr::new("HOME")));
    }

    #[tokio::test]
    async fn a_server_that_is_plug_itself_does_not_start() {
        let manager = ServerManager::new();
        let config = ServerConfig {
            transport: TransportType::Http,
            url: Some("http://localhost:3282/mcp".to_string()),
            ..test_server_config()
        };
        let error = manager
            .start_server("loop", &config)
            .await
            .err()
            .expect("Plug must not connect to itself");
        assert!(error.to_string().contains("Plug itself"), "{error}");
    }

    #[tokio::test]
    async fn a_server_whose_secret_is_missing_says_so_and_does_not_start() {
        let mut config = test_server_config();
        config
            .env
            .insert("API_KEY".to_string(), "keychain:start-absent".to_string());
        let manager = ServerManager::new();
        let error = manager
            .start_server("needs-key", &config)
            .await
            .err()
            .expect("a missing secret must stop the start");
        assert_eq!(
            error.to_string(),
            "no secret named `start-absent` in keychain; run `plug secret set start-absent`"
        );
        assert_eq!(
            manager
                .last_errors
                .get("needs-key")
                .map(|error| error.clone())
                .as_deref(),
            Some("no secret named `start-absent` in keychain; run `plug secret set start-absent`")
        );
    }

    #[tokio::test]
    async fn a_resolved_secret_reaches_the_server_and_never_the_error() {
        use crate::secrets::SecretStore;
        let value = "resolved-secret-value-0123";
        crate::secrets::memory::keychain()
            .set("start-present", &value.to_string().into())
            .unwrap();
        let mut config = test_server_config();
        config.command = Some("sh".to_string());
        config.args = vec![
            "-c".to_string(),
            "echo \"got $API_KEY\" >&2; exit 3".to_string(),
        ];
        config.timeout_secs = 10;
        config
            .env
            .insert("API_KEY".to_string(), "keychain:start-present".to_string());
        let error = ServerManager::new()
            .start_server("has-key", &config)
            .await
            .err()
            .expect("the command exits before it speaks MCP");
        let text = format!("{error:#}");
        assert!(text.contains("got "), "the server ran with its env: {text}");
        assert!(!text.contains(value), "the value leaked: {text}");
    }

    fn test_server_config() -> ServerConfig {
        ServerConfig {
            command: Some("fake".to_string()),
            call_timeout_secs: 30,
            circuit_breaker_enabled: false,
            ..Default::default()
        }
    }

    #[derive(Clone)]
    struct StreamableHttpAuthTestState {
        authorization_headers: Arc<Mutex<Vec<String>>>,
    }

    async fn streamable_http_auth_handler(
        State(state): State<StreamableHttpAuthTestState>,
        headers: HeaderMap,
        Json(message): Json<serde_json::Value>,
    ) -> Response {
        let authorization = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        state
            .authorization_headers
            .lock()
            .expect("authorization header lock")
            .push(authorization.clone());

        if authorization != "Bearer static-token" {
            return StatusCode::UNAUTHORIZED.into_response();
        }

        match message.get("method").and_then(serde_json::Value::as_str) {
            Some("initialize") => Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {
                        "tools": { "listChanged": false },
                        "tasks": { "list": {}, "cancel": {}, "requests": { "tools": { "call": {} } } }
                    },
                    "serverInfo": { "name": "auth-test", "version": "1.0.0" }
                }
            }))
            .into_response(),
            Some("tools/list") => Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": { "tools": [] }
            }))
            .into_response(),
            Some("tasks/list") => Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": { "tasks": [] }
            }))
            .into_response(),
            Some("notifications/initialized") => StatusCode::ACCEPTED.into_response(),
            _ => StatusCode::BAD_REQUEST.into_response(),
        }
    }

    #[tokio::test]
    async fn streamable_http_static_bearer_token_has_one_prefix() {
        let authorization_headers = Arc::new(Mutex::new(Vec::new()));
        let state = StreamableHttpAuthTestState {
            authorization_headers: Arc::clone(&authorization_headers),
        };
        let app = Router::new()
            .route("/mcp", post(streamable_http_auth_handler))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind streamable HTTP auth test server");
        let addr = listener.local_addr().expect("streamable HTTP auth address");
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("serve streamable HTTP auth test server");
        });

        let mut config = test_server_config();
        config.transport = TransportType::Http;
        config.command = None;
        config.url = Some(format!("http://{addr}/mcp"));
        config.auth_token = Some(crate::types::SecretString::from("static-token".to_string()));

        let result = ServerManager::new()
            .start_server("auth-test", &config)
            .await;
        let headers = authorization_headers
            .lock()
            .expect("authorization header lock");
        assert_eq!(
            headers.first().map(String::as_str),
            Some("Bearer static-token")
        );
        let upstream = result.expect("streamable HTTP upstream should accept static bearer token");
        assert!(
            crate::protocol::legacy_tasks_capability(&upstream.capabilities),
            "raw legacy tasks/list must restore the capability RMCP 3 drops from initialize"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn generated_stdio_sandbox_profile_applies_allowlists() {
        let sandbox = crate::config::StdioSandboxConfig {
            enabled: true,
            allow_network: false,
            allow_read: vec!["/tmp/read-only".into()],
            allow_write: vec!["/tmp/write".into()],
            profile_path: None,
        };

        let profile =
            build_macos_sandbox_profile("/usr/bin/env", &sandbox).expect("profile should render");

        assert!(profile.contains("(deny default)"));
        assert!(profile.contains("(allow file-read* (literal \"/usr/bin/env\"))"));
        assert!(profile.contains("(allow file-read* (subpath \"/tmp/read-only\"))"));
        assert!(profile.contains("(allow file-write* (subpath \"/tmp/write\"))"));
        assert!(!profile.contains("(allow network*)"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn generated_stdio_sandbox_profile_can_allow_network() {
        let sandbox = crate::config::StdioSandboxConfig {
            enabled: true,
            allow_network: true,
            allow_read: Vec::new(),
            allow_write: Vec::new(),
            profile_path: None,
        };

        let profile = build_macos_sandbox_profile("node", &sandbox).expect("profile should render");

        assert!(profile.contains("(allow network*)"));
    }

    fn make_tool(name: &str) -> Tool {
        Tool::new(
            std::borrow::Cow::Owned(name.to_string()),
            std::borrow::Cow::Borrowed("test tool"),
            Arc::new(serde_json::Map::new()),
        )
    }

    fn make_tool_with_description(name: &str, description: &str) -> Tool {
        Tool::new(
            std::borrow::Cow::Owned(name.to_string()),
            std::borrow::Cow::Owned(description.to_string()),
            Arc::new(serde_json::Map::new()),
        )
    }

    #[derive(Clone)]
    struct MutableToolServer {
        tools_tx: watch::Sender<Vec<Tool>>,
        peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
    }

    impl MutableToolServer {
        fn new(initial_tools: Vec<Tool>) -> (Self, watch::Receiver<Vec<Tool>>) {
            let (tools_tx, tools_rx) = watch::channel(initial_tools);
            (
                Self {
                    tools_tx,
                    peer: Arc::new(Mutex::new(None)),
                },
                tools_rx,
            )
        }

        async fn wait_for_peer(&self) -> Peer<RoleServer> {
            let mut attempts = 0usize;
            loop {
                let peer = { self.peer.lock().unwrap().clone() };
                if let Some(peer) = peer {
                    return peer;
                }

                attempts += 1;
                assert!(attempts < 50, "server peer should be ready before notify");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        async fn notify_tool_list_changed(&self) {
            let peer = self.wait_for_peer().await;
            peer.notify_tool_list_changed()
                .await
                .expect("notify tool list changed");
        }

        async fn set_tools_and_notify(&self, tools: Vec<Tool>) {
            self.tools_tx.send(tools).expect("update tool list");
            self.notify_tool_list_changed().await;
        }
    }

    struct MutableToolServerHandler {
        tools_rx: watch::Receiver<Vec<Tool>>,
        peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
    }

    impl ServerHandler for MutableToolServerHandler {
        fn get_info(&self) -> ServerInfo {
            let mut capabilities = ServerCapabilities::builder().enable_tasks().build();
            let mut tools = rmcp::model::ToolsCapability::default();
            tools.list_changed = Some(true);
            capabilities.tools = Some(tools);
            ServerInfo::new(capabilities)
        }

        async fn on_initialized(&self, context: rmcp::service::NotificationContext<RoleServer>) {
            *self.peer.lock().unwrap() = Some(context.peer.clone());
        }

        fn list_tools(
            &self,
            _request: Option<rmcp::model::PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ListToolsResult, rmcp::ErrorData>> + Send + '_ {
            let tools = self.tools_rx.borrow().clone();
            std::future::ready(Ok(ListToolsResult::with_all_items(tools)))
        }

        fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<CallToolResponse, rmcp::ErrorData>> + Send + '_ {
            let content = format!("called {}", request.name);
            std::future::ready(Ok(CallToolResult::success(vec![ContentBlock::text(
                content,
            )])
            .into()))
        }
    }

    /// Count the `tools/list_changed` broadcasts every downstream client is sent.
    fn watch_tool_list_changed(
        router: &Arc<crate::proxy::ToolRouter>,
    ) -> (Arc<Notify>, Arc<AtomicUsize>) {
        let signal = Arc::new(Notify::new());
        let notifications = Arc::new(AtomicUsize::new(0));
        let mut receiver = router.subscribe_notifications();
        let (task_signal, task_notifications) = (Arc::clone(&signal), Arc::clone(&notifications));
        tokio::spawn(async move {
            loop {
                match receiver.recv().await {
                    Ok(crate::notifications::ProtocolNotification::ToolListChanged) => {
                        task_notifications.fetch_add(1, Ordering::SeqCst);
                        task_signal.notify_one();
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        (signal, notifications)
    }

    /// A `plug connect` session asking the dispatcher.
    fn downstream_caller(request_id: i64) -> crate::dispatch::IpcContext {
        crate::dispatch::IpcContext::new("downstream", RequestId::Number(request_id))
    }

    async fn dispatch_tools_call(
        router: &Arc<crate::proxy::ToolRouter>,
        ctx: &crate::dispatch::IpcContext,
        params: CallToolRequestParams,
    ) -> Result<CallToolResult, McpError> {
        let value = crate::dispatch::handle(
            router,
            ctx,
            "tools/call",
            Some(serde_json::to_value(params).expect("params serialize")),
            None,
        )
        .await?
        .into_value()?;
        Ok(serde_json::from_value(value).expect("tool result"))
    }

    async fn dispatch_tools_list(router: &Arc<crate::proxy::ToolRouter>) -> Vec<Tool> {
        let value =
            crate::dispatch::handle(router, &downstream_caller(0), "tools/list", None, None)
                .await
                .and_then(crate::dispatch::Reply::into_value)
                .expect("list tools");
        serde_json::from_value::<ListToolsResult>(value)
            .expect("tool list")
            .tools
    }

    #[derive(Clone)]
    struct ProgressCancelServer {
        cancel_signal: Arc<Notify>,
        cancelled_request: Arc<Mutex<Option<rmcp::model::RequestId>>>,
    }

    impl ProgressCancelServer {
        fn new() -> Self {
            Self {
                cancel_signal: Arc::new(Notify::new()),
                cancelled_request: Arc::new(Mutex::new(None)),
            }
        }
    }

    impl ServerHandler for ProgressCancelServer {
        fn get_info(&self) -> ServerInfo {
            let mut capabilities = ServerCapabilities::default();
            let mut tools = rmcp::model::ToolsCapability::default();
            tools.list_changed = Some(true);
            capabilities.tools = Some(tools);
            ServerInfo::new(capabilities)
        }

        fn list_tools(
            &self,
            _request: Option<rmcp::model::PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ListToolsResult, rmcp::ErrorData>> + Send + '_ {
            std::future::ready(Ok(ListToolsResult::with_all_items(vec![make_tool("echo")])))
        }

        fn call_tool(
            &self,
            request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<CallToolResponse, rmcp::ErrorData>> + Send + '_ {
            let cancel_signal = Arc::clone(&self.cancel_signal);
            async move {
                let _ = request.progress_token();
                cancel_signal.notified().await;
                Ok(CallToolResult::success(vec![ContentBlock::text("cancelled upstream")]).into())
            }
        }

        fn on_cancelled(
            &self,
            notification: rmcp::model::CancelledNotificationParam,
            _context: rmcp::service::NotificationContext<RoleServer>,
        ) -> impl Future<Output = ()> + Send + '_ {
            let cancel_signal = Arc::clone(&self.cancel_signal);
            let cancelled_request = Arc::clone(&self.cancelled_request);
            async move {
                if let Some(request_id) = notification.request_id {
                    *cancelled_request.lock().unwrap() = Some(request_id);
                    cancel_signal.notify_one();
                }
            }
        }
    }

    async fn serve_raw_legacy_task_upstream(
        stream: tokio::io::DuplexStream,
        result_requests: Arc<AtomicUsize>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (read, mut write) = tokio::io::split(stream);
        let mut lines = BufReader::new(read).lines();
        let mut next_id = 0usize;
        let mut tasks = HashMap::<String, (crate::legacy_tasks::Task, serde_json::Value)>::new();

        while let Some(line) = lines.next_line().await.expect("read legacy task request") {
            let request: serde_json::Value = serde_json::from_str(&line).expect("valid JSON-RPC");
            let Some(id) = request.get("id").cloned() else {
                continue;
            };
            let method = request["method"].as_str().expect("request method");
            let response = match method {
                "initialize" => serde_json::json!({
                    "jsonrpc":"2.0", "id":id,
                    "result": {
                        "protocolVersion": crate::protocol::SUPPORTED_PROTOCOL_VERSION,
                        "capabilities": {
                            "tools":{"listChanged":false},
                            "tasks":{"list":{},"cancel":{},"requests":{"tools":{"call":{}}}}
                        },
                        "serverInfo":{"name":"raw-legacy-task-upstream","version":"1.0.0"}
                    }
                }),
                "tools/list" => serde_json::json!({
                    "jsonrpc":"2.0", "id":id,
                    "result":{"tools":[{"name":"echo","description":"echo","inputSchema":{"type":"object"}}]}
                }),
                "tasks/list" => serde_json::json!({
                    "jsonrpc":"2.0", "id":id,
                    "result":{"tasks":tasks.values().map(|entry| entry.0.clone()).collect::<Vec<_>>()}
                }),
                "tools/call" => {
                    assert!(
                        request["params"].get("task").is_some(),
                        "legacy task marker must be params.task"
                    );
                    assert!(
                        request["params"]
                            .get("_meta")
                            .and_then(|meta| meta.get(crate::protocol::LEGACY_TASK_REQUEST_KEY))
                            .is_none(),
                        "private marker must not cross upstream wire"
                    );
                    next_id += 1;
                    let task_id = format!("upstream-task-{next_id}");
                    let now = rmcp::task_manager::current_timestamp();
                    let task = crate::legacy_tasks::Task::new(
                        task_id.clone(),
                        crate::legacy_tasks::TaskStatus::Working,
                        now.clone(),
                        now,
                    )
                    .with_status_message("Working")
                    .with_ttl(60_000)
                    .with_poll_interval(25);
                    let input = request["params"]["arguments"]["input"]
                        .as_str()
                        .unwrap_or_default();
                    let payload = serde_json::json!({
                        "content":[{"type":"text","text":format!("task-native {input}")}],
                        "isError":false
                    });
                    tasks.insert(task_id, (task.clone(), payload));
                    serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"task":task}})
                }
                "tasks/get" => {
                    let task_id = request["params"]["taskId"].as_str().expect("task id");
                    let entry = tasks.get_mut(task_id).expect("known task");
                    if entry.0.status == crate::legacy_tasks::TaskStatus::Working {
                        entry.0.status = crate::legacy_tasks::TaskStatus::Completed;
                        entry.0.status_message = Some("Completed".to_string());
                        entry.0.last_updated_at = rmcp::task_manager::current_timestamp();
                    }
                    serde_json::json!({"jsonrpc":"2.0","id":id,"result":entry.0})
                }
                "tasks/result" => {
                    result_requests.fetch_add(1, Ordering::SeqCst);
                    let task_id = request["params"]["taskId"].as_str().expect("task id");
                    let payload = &tasks.get(task_id).expect("known task").1;
                    serde_json::json!({"jsonrpc":"2.0","id":id,"result":payload})
                }
                "tasks/cancel" => {
                    let task_id = request["params"]["taskId"].as_str().expect("task id");
                    let entry = tasks.get_mut(task_id).expect("known task");
                    entry.0.status = crate::legacy_tasks::TaskStatus::Cancelled;
                    entry.0.status_message = Some("Cancelled".to_string());
                    entry.0.last_updated_at = rmcp::task_manager::current_timestamp();
                    serde_json::json!({"jsonrpc":"2.0","id":id,"result":entry.0})
                }
                other => serde_json::json!({
                    "jsonrpc":"2.0", "id":id,
                    "error":{"code":-32601,"message":other}
                }),
            };
            let mut encoded = serde_json::to_vec(&response).expect("encode response");
            encoded.push(b'\n');
            write.write_all(&encoded).await.expect("write response");
            write.flush().await.expect("flush response");
        }
    }

    async fn make_connected_test_upstream(name: &str) -> UpstreamServer {
        connect_mutable_tool_upstream(name, vec![make_tool("echo")], no_events())
            .await
            .0
    }

    /// An upstream named `name` connected over a duplex pipe to a
    /// [`MutableToolServer`] serving `tools`, reporting to `events`. The
    /// server is returned so a test can change its tools.
    async fn connect_mutable_tool_upstream(
        name: &str,
        tools: Vec<Tool>,
        events: Weak<dyn UpstreamEvents>,
    ) -> (UpstreamServer, MutableToolServer) {
        let (upstream_server, tools_rx) = MutableToolServer::new(tools);
        let upstream_peer = Arc::clone(&upstream_server.peer);
        let (server_transport, client_transport) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let handler = MutableToolServerHandler {
                tools_rx,
                peer: upstream_peer,
            };
            let server = handler
                .serve(server_transport)
                .await
                .expect("start upstream test server");
            let _ = server.waiting().await;
        });

        let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
        let upstream_handler = Arc::new(UpstreamClientHandler::new_for_tests(
            Arc::from(name.to_string()),
            Arc::clone(&tools),
            events,
        ));
        let client: McpClient = upstream_handler
            .serve(client_transport)
            .await
            .expect("connect upstream test client");
        let initial_tools = client.peer().list_all_tools().await.expect("initial tools");
        tools.store(Arc::new(initial_tools));

        (
            UpstreamServer::for_tests(name.to_string(), client, tools),
            upstream_server,
        )
    }

    /// A stdio server that ignores stdin EOF (Figma keeps a WebSocket server
    /// open) is stopped with SIGTERM shortly after stdin closes, rather than
    /// holding retirement for the whole shutdown timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn retirement_terminates_a_stdio_server_that_ignores_stdin_eof() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("terminated");
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args([
            "-c",
            "trap 'echo term > \"$0\"; exit 0' TERM; while :; do sleep 0.05; done",
            marker.to_str().expect("utf-8 path"),
        ]);
        // The shell must not hold the test's output pipe if it outlives a failure.
        command.stderr(std::process::Stdio::null());
        let transport =
            rmcp::transport::child_process::TokioChildProcess::new(command).expect("spawn");
        let child_pid = transport.id();
        struct KillOnExit(Option<u32>);
        impl Drop for KillOnExit {
            fn drop(&mut self) {
                if let Some(pid) = self.0 {
                    let _ = std::process::Command::new("/bin/kill")
                        .args(["-KILL", &pid.to_string()])
                        .stderr(std::process::Stdio::null())
                        .status();
                }
            }
        }
        let _cleanup = KillOnExit(child_pid);
        let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
        let handler = Arc::new(UpstreamClientHandler::new_for_tests(
            Arc::from("eof-ignorer"),
            Arc::clone(&tools),
            no_events(),
        ));
        let client: McpClient = rmcp::service::serve_directly(handler, transport, None);
        let upstream = UpstreamServer {
            child_pid,
            ..UpstreamServer::for_tests("eof-ignorer".to_string(), client, tools)
        };

        let started = std::time::Instant::now();
        retire_upstream_owned("eof-ignorer".to_string(), Arc::new(upstream), "test").await;
        assert!(
            started.elapsed() < UPSTREAM_REPLACEMENT_SHUTDOWN_TIMEOUT,
            "retirement waited out the timeout: {:?}",
            started.elapsed()
        );
        assert!(marker.exists(), "the server never received SIGTERM");
    }

    async fn make_connected_task_native_upstream(
        name: &str,
        router: &Arc<crate::proxy::ToolRouter>,
    ) -> (UpstreamServer, Arc<AtomicUsize>) {
        let result_request_count = Arc::new(AtomicUsize::new(0));
        let (server_transport, client_transport) = tokio::io::duplex(4096);
        let result_request_count_for_server = Arc::clone(&result_request_count);
        tokio::spawn(async move {
            serve_raw_legacy_task_upstream(server_transport, result_request_count_for_server).await;
        });

        let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
        let upstream_handler = Arc::new(UpstreamClientHandler::new_for_tests(
            Arc::from(name.to_string()),
            Arc::clone(&tools),
            Arc::downgrade(router) as Weak<dyn UpstreamEvents>,
        ));
        let client: McpClient = upstream_handler
            .serve(client_transport)
            .await
            .expect("connect task-native upstream test client");
        let initial_tools = client.peer().list_all_tools().await.expect("initial tools");
        tools.store(Arc::new(initial_tools));

        let mut capabilities = client
            .peer()
            .peer_info()
            .map(|info| info.capabilities.clone())
            .unwrap_or_default();
        restore_legacy_task_capability(client.peer(), &mut capabilities, Duration::from_secs(1))
            .await;
        assert!(crate::protocol::legacy_tasks_capability(&capabilities));

        (
            UpstreamServer {
                capabilities,
                ..UpstreamServer::for_tests(name.to_string(), client, tools)
            },
            result_request_count,
        )
    }

    struct CatalogServer;

    impl ServerHandler for CatalogServer {
        fn get_info(&self) -> ServerInfo {
            let mut capabilities = ServerCapabilities::default();
            let mut resources = rmcp::model::ResourcesCapability::default();
            resources.list_changed = Some(false);
            capabilities.resources = Some(resources);
            let mut prompts = rmcp::model::PromptsCapability::default();
            prompts.list_changed = Some(false);
            capabilities.prompts = Some(prompts);
            let mut tools = rmcp::model::ToolsCapability::default();
            tools.list_changed = Some(true);
            capabilities.tools = Some(tools);
            ServerInfo::new(capabilities)
        }

        fn list_tools(
            &self,
            _request: Option<rmcp::model::PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ListToolsResult, rmcp::ErrorData>> + Send + '_ {
            std::future::ready(Ok(ListToolsResult::with_all_items(vec![make_tool("echo")])))
        }

        fn list_resources(
            &self,
            _request: Option<rmcp::model::PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ListResourcesResult, rmcp::ErrorData>> + Send + '_
        {
            std::future::ready(Ok(ListResourcesResult::with_all_items(vec![
                Resource::new("memory://notes", "notes"),
                Resource::new("skill://refunds/SKILL.md", "refunds"),
            ])))
        }

        fn list_resource_templates(
            &self,
            _request: Option<rmcp::model::PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ListResourceTemplatesResult, rmcp::ErrorData>> + Send + '_
        {
            std::future::ready(Ok(ListResourceTemplatesResult::with_all_items(vec![
                ResourceTemplate::new("memory://notes/{id}", "notes_template"),
            ])))
        }

        fn read_resource(
            &self,
            request: rmcp::model::ReadResourceRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ReadResourceResponse, rmcp::ErrorData>> + Send + '_
        {
            // This server knows its skills by their own URIs, never by the
            // name Plug gives it.
            std::future::ready(if request.uri.starts_with("skill://catalog/") {
                Err(rmcp::ErrorData::invalid_params("unknown resource", None))
            } else {
                Ok(
                    ReadResourceResult::new(vec![ResourceContents::text("hello", request.uri)])
                        .into(),
                )
            })
        }

        fn list_prompts(
            &self,
            _request: Option<rmcp::model::PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<ListPromptsResult, rmcp::ErrorData>> + Send + '_ {
            std::future::ready(Ok(ListPromptsResult::with_all_items(vec![Prompt::new(
                "summarize",
                Some("Summarize text"),
                None,
            )])))
        }

        fn get_prompt(
            &self,
            request: rmcp::model::GetPromptRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<GetPromptResponse, rmcp::ErrorData>> + Send + '_ {
            std::future::ready(Ok(GetPromptResult::new(vec![PromptMessage::new(
                Role::User,
                ContentBlock::text(format!("prompt: {}", request.name)),
            )])
            .into()))
        }
    }

    #[tokio::test]
    async fn concurrent_insert_upstream_preserves_all_servers() {
        let mgr = Arc::new(ServerManager::new());
        let upstream_a = make_connected_test_upstream("alpha").await;
        let upstream_b = make_connected_test_upstream("beta").await;

        let mgr_a = Arc::clone(&mgr);
        let mgr_b = Arc::clone(&mgr);

        let task_a = tokio::spawn(async move {
            mgr_a.insert_upstream("alpha".to_string(), Arc::new(upstream_a));
        });
        let task_b = tokio::spawn(async move {
            mgr_b.insert_upstream("beta".to_string(), Arc::new(upstream_b));
        });

        task_a.await.expect("alpha insert task");
        task_b.await.expect("beta insert task");

        let servers = mgr.servers.load();
        assert!(servers.contains_key("alpha"));
        assert!(servers.contains_key("beta"));
        assert_eq!(servers.len(), 2);
    }

    #[tokio::test]
    async fn reconnect_publishes_a_new_monotonic_connection_generation() {
        let mgr = ServerManager::new();
        let first = make_connected_test_upstream("generation-test").await;
        let first_generation = first.generation();
        mgr.replace_server("generation-test", first).await;
        assert_eq!(
            mgr.get_upstream("generation-test").unwrap().generation(),
            first_generation
        );

        let replacement = make_connected_test_upstream("generation-test").await;
        let replacement_generation = replacement.generation();
        assert!(replacement_generation > first_generation);
        mgr.replace_server("generation-test", replacement).await;
        assert_eq!(
            mgr.get_upstream("generation-test").unwrap().generation(),
            replacement_generation
        );
    }

    #[tokio::test]
    async fn shutdown_all_retires_entries_even_when_map_arc_is_shared() {
        let mgr = ServerManager::new();
        let upstream = make_connected_test_upstream("shared-shutdown").await;
        mgr.insert_upstream("shared-shutdown".to_string(), Arc::new(upstream));
        mgr.record_call("shared-shutdown", true, 5);

        // Something else still holds the old map while shutdown runs.
        let held_map = mgr.servers.load_full();

        mgr.shutdown_all().await;

        let upstream_arc = held_map
            .get("shared-shutdown")
            .expect("entry still reachable via held map Arc");
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if upstream_arc.client.is_closed() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("upstream should be cancelled even with the map Arc held");

        assert!(
            mgr.health.is_empty(),
            "health must be cleared while the old map is held"
        );
        assert!(
            mgr.metrics.is_empty(),
            "metrics must be cleared while the old map is held"
        );
        assert!(
            mgr.circuit_breakers.is_empty(),
            "circuit breakers must be cleared while the old map is held"
        );
    }

    #[tokio::test]
    async fn shutdown_all_is_idempotent() {
        let mgr = ServerManager::new();
        let upstream = make_connected_test_upstream("idempotent-shutdown").await;
        mgr.insert_upstream("idempotent-shutdown".to_string(), Arc::new(upstream));

        mgr.shutdown_all().await;
        // Calling it again on an already-empty map must not panic and must
        // leave all state empty.
        mgr.shutdown_all().await;

        assert!(mgr.servers.load().is_empty());
        assert!(mgr.health.is_empty());
        assert!(mgr.metrics.is_empty());
        assert!(mgr.circuit_breakers.is_empty());
    }

    #[tokio::test]
    async fn insert_after_shutdown_all_is_not_resurrected_over() {
        let mgr = ServerManager::new();
        let upstream = make_connected_test_upstream("pre-shutdown").await;
        mgr.insert_upstream("pre-shutdown".to_string(), Arc::new(upstream));

        mgr.shutdown_all().await;

        let fresh = make_connected_test_upstream("post-shutdown").await;
        mgr.insert_upstream("post-shutdown".to_string(), Arc::new(fresh));

        let servers = mgr.servers.load();
        assert_eq!(servers.len(), 1);
        assert!(servers.contains_key("post-shutdown"));
        assert!(!servers.contains_key("pre-shutdown"));
    }

    #[tokio::test]
    async fn replace_server_cancels_replaced_upstream_when_old_arc_is_still_held() {
        let mgr = ServerManager {
            replacement_grace: Duration::from_millis(50),
            ..ServerManager::new()
        };

        let (upstream_a, _upstream_server_a) =
            connect_mutable_tool_upstream("replace-test", vec![make_tool("echo")], no_events())
                .await;

        mgr.replace_server("replace-test", upstream_a).await;

        let old_upstream = mgr.get_upstream("replace-test").expect("old upstream");
        assert!(
            !old_upstream.client.is_closed(),
            "old upstream should start open"
        );

        let (upstream_b, _upstream_server_b) =
            connect_mutable_tool_upstream("replace-test", vec![make_tool("echo")], no_events())
                .await;

        mgr.replace_server("replace-test", upstream_b).await;

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if old_upstream.client.is_closed() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("replaced upstream should be cancelled even with lingering Arc");
    }

    // Grace-period retirement tasks are tracked so `shutdown_all` can retire
    // them at once instead of leaving replaced upstreams alive for the rest
    // of their grace after shutdown returns.

    #[tokio::test]
    async fn replace_grace_still_waits_in_normal_operation() {
        let mgr = ServerManager {
            replacement_grace: Duration::from_millis(50),
            ..ServerManager::new()
        };
        let upstream = make_connected_test_upstream("grace-normal").await;
        mgr.insert_upstream("grace-normal".to_string(), Arc::new(upstream));

        // Hold a second reference so replace_server takes the grace-period
        // path (strong_count > 1) instead of retiring inline.
        let old_upstream = mgr.get_upstream("grace-normal").expect("initial upstream");

        let replacement = make_connected_test_upstream("grace-normal").await;
        mgr.replace_server("grace-normal", replacement).await;

        // Immediately after replace_server returns, the 50ms grace has not
        // elapsed yet — normal operation must not
        // retire the old upstream early.
        assert!(
            !old_upstream.client.is_closed(),
            "old upstream must not be retired before the grace period elapses"
        );

        // Once the grace period elapses, it must be retired as before.
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if old_upstream.client.is_closed() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("old upstream should be retired after the grace period elapses");
    }

    #[tokio::test]
    async fn shutdown_all_retires_pending_grace_immediately() {
        let mgr = ServerManager::new();
        let upstream = make_connected_test_upstream("grace-shutdown").await;
        mgr.insert_upstream("grace-shutdown".to_string(), Arc::new(upstream));

        // Hold a second reference so replace_server takes the grace-period
        // path, leaving a pending retirement task asleep for
        // the 30s grace.
        let old_upstream = mgr
            .get_upstream("grace-shutdown")
            .expect("initial upstream");

        let replacement = make_connected_test_upstream("grace-shutdown").await;
        mgr.replace_server("grace-shutdown", replacement).await;
        assert!(
            !old_upstream.client.is_closed(),
            "grace task should still be pending immediately after replace_server"
        );

        // shutdown_all must force the pending grace task to retire now
        // rather than waiting out the remaining grace period. A tight outer
        // timeout well under the grace period proves shutdown_all didn't
        // simply get lucky waiting the sleep out.
        tokio::time::timeout(Duration::from_millis(30), mgr.shutdown_all())
            .await
            .expect("shutdown_all must not wait out the grace period for pending retirements");

        assert!(
            old_upstream.client.is_closed(),
            "old upstream must be retired by the time shutdown_all returns"
        );
    }

    #[tokio::test]
    async fn stacked_replacements_all_retire_on_shutdown() {
        let mgr = ServerManager::new();
        let upstream = make_connected_test_upstream("stacked").await;
        mgr.insert_upstream("stacked".to_string(), Arc::new(upstream));

        // First replacement: hold gen1 so it gets a pending grace task.
        let gen1 = mgr.get_upstream("stacked").expect("gen1");
        let replacement2 = make_connected_test_upstream("stacked").await;
        mgr.replace_server("stacked", replacement2).await;

        // Second replacement: hold gen2 so it ALSO gets a pending grace
        // task, stacking two pending retirements for the same server name.
        let gen2 = mgr.get_upstream("stacked").expect("gen2");
        let replacement3 = make_connected_test_upstream("stacked").await;
        mgr.replace_server("stacked", replacement3).await;

        assert!(
            !gen1.client.is_closed(),
            "gen1 grace task should be pending"
        );
        assert!(
            !gen2.client.is_closed(),
            "gen2 grace task should be pending"
        );

        tokio::time::timeout(Duration::from_millis(30), mgr.shutdown_all())
            .await
            .expect("shutdown_all must not wait out the grace period for stacked retirements");

        assert!(
            gen1.client.is_closed(),
            "first replaced generation must be retired by shutdown_all"
        );
        assert!(
            gen2.client.is_closed(),
            "second replaced generation must be retired by shutdown_all"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_all_bounded_when_retirement_wedges() {
        let mgr = ServerManager::new();

        // Inject a grace-period task that never completes, simulating a
        // retirement wedged on a dead resource (the mock seam: retire_tasks
        // is a private field reachable from this child module).
        {
            let mut retire_tasks = mgr.retire_tasks.lock().await;
            retire_tasks.spawn(std::future::pending::<()>());
        }

        // shutdown_all's internal 5s bound must fire (paused time
        // auto-advances to it) rather than hanging forever on the wedged
        // task; shutdown must still complete and return.
        tokio::time::timeout(Duration::from_secs(20), mgr.shutdown_all())
            .await
            .expect("shutdown_all must return once its 5s bound elapses, not hang forever");
    }

    #[tokio::test]
    async fn shutdown_signal_latches_even_with_no_pending_retirements() {
        let mgr = ServerManager::new();

        // No grace tasks pending, so no watch receivers exist. watch's plain
        // send() fails and does NOT store the value in that state; the latch
        // must use send_replace so a grace task spawned by a replace_server
        // racing shutdown (subscribing after this point) still observes true.
        mgr.shutdown_all().await;

        assert!(
            *mgr.shutdown_signal.subscribe().borrow(),
            "shutdown latch must read true for late subscribers even when no \
             receivers existed at shutdown time"
        );
    }

    #[test]
    fn server_statuses_include_failed_startups_without_upstreams() {
        let mgr = ServerManager::new();
        mgr.mark_start_failure("workspace");

        let statuses = mgr.server_statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].server_id, "workspace");
        assert_eq!(statuses[0].health, ServerHealth::Failed);
        assert_eq!(statuses[0].tool_count, 0);
    }

    #[test]
    fn oauth_start_failure_with_auth_error_chain_marks_auth_required() {
        let mgr = ServerManager::new();
        let config = ServerConfig {
            transport: TransportType::Http,
            url: Some("https://example.com/mcp".to_string()),
            auth: Some("oauth".to_string()),
            oauth_client_id: Some("test-client".to_string()),
            ..Default::default()
        };

        let err = anyhow::anyhow!(
            "worker quit with fatal: Transport channel closed, when AuthRequired(AuthRequiredError {{ www_authenticate_header: \"Bearer resource_metadata=\\\"https://example.com/.well-known/oauth-protected-resource/mcp\\\"\" }})"
        )
        .context("failed to connect to HTTP upstream");

        mgr.record_start_failure("supabase", &config, &err);

        let statuses = mgr.server_statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].server_id, "supabase");
        assert_eq!(statuses[0].health, ServerHealth::AuthRequired);
        assert_eq!(statuses[0].auth_status, "auth-required");
    }

    #[test]
    fn mark_auth_required_without_upstream_preserves_oauth_status() {
        let mgr = ServerManager::new();

        mgr.mark_auth_required("todoist");

        let statuses = mgr.server_statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].server_id, "todoist");
        assert_eq!(statuses[0].health, ServerHealth::AuthRequired);
        assert_eq!(statuses[0].auth_status, "auth-required");
    }

    #[tokio::test]
    async fn a_removed_server_that_never_connected_leaves_the_list() {
        let mgr = ServerManager::new();
        mgr.mark_auth_required("todoist");
        mgr.mark_start_failure("broken");

        mgr.stop_server("todoist").await;
        mgr.stop_server("broken").await;

        assert!(mgr.server_statuses().is_empty());
    }

    /// Every client with a published ceiling is served no more tools than
    /// it accepts, and the rest the whole catalog.
    #[tokio::test]
    async fn each_capped_client_gets_its_ceiling() {
        let router = crate::proxy::ToolRouter::linked(RouterConfig {
            tool_filter_enabled: true,
            ..RouterConfig::default()
        });
        let ceiling = crate::clients::TOOL_LIMITS
            .iter()
            .map(|entry| entry.limit)
            .max()
            .expect("some client has a ceiling");
        let tools = (0..ceiling + 10)
            .map(|i| make_tool(&format!("tool_{i:03}")))
            .collect();
        let (upstream, _server) = connect_mutable_tool_upstream("big", tools, no_events()).await;
        router
            .server_manager()
            .replace_server("big", upstream)
            .await;
        router.refresh_tools().await;

        for entry in crate::clients::TOOL_LIMITS {
            assert_eq!(
                router.list_tools_for_client(entry.client).len(),
                entry.limit,
                "{}",
                entry.client
            );
        }
        assert!(
            router
                .list_tools_for_client(crate::types::ClientType::ClaudeCode)
                .len()
                > ceiling
        );
    }

    #[tokio::test]
    async fn upstream_tool_list_changed_refreshes_router_and_notifies_downstream() {
        let router = crate::proxy::ToolRouter::linked(RouterConfig::default());
        let server_manager = Arc::clone(router.server_manager());

        let (upstream, upstream_server) = connect_mutable_tool_upstream(
            "upstream",
            vec![make_tool("echo")],
            Arc::downgrade(&router) as Weak<dyn UpstreamEvents>,
        )
        .await;

        server_manager.replace_server("upstream", upstream).await;
        router.refresh_tools().await;
        assert_eq!(router.list_all_tools_with_risk().len(), 1);

        let (signal, notifications) = watch_tool_list_changed(&router);

        upstream_server
            .set_tools_and_notify(vec![make_tool("echo"), make_tool("extra")])
            .await;

        tokio::time::timeout(Duration::from_secs(5), signal.notified())
            .await
            .expect("downstream should be told tools/list_changed");

        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        assert_eq!(router.list_all_tools_with_risk().len(), 2);

        let exposed_tool_name = router
            .list_tools_for_client_session(crate::types::ClientType::Unknown, None, None)
            .first()
            .expect("tool exists")
            .name
            .to_string();
        let result = dispatch_tools_call(
            &router,
            &downstream_caller(1),
            CallToolRequestParams::new(exposed_tool_name),
        )
        .await
        .expect("tool call succeeds");
        assert!(!result.content.is_empty());
        assert_eq!(router.active_call_count(), 0);
    }

    #[tokio::test]
    async fn a_burst_during_one_listing_needs_only_one_more_listing() {
        let refresh = ToolRelist::default();
        let listings = std::sync::atomic::AtomicUsize::new(0);
        let gate = tokio::sync::Notify::new();
        let mut first = Box::pin(refresh.run(async {
            listings.fetch_add(1, Ordering::Relaxed);
            gate.notified().await;
        }));
        assert!(futures::poll!(&mut first).is_pending());
        let mut burst = Box::pin(futures::future::join_all((0..99).map(|_| {
            refresh.run(async {
                listings.fetch_add(1, Ordering::Relaxed);
            })
        })));
        assert!(futures::poll!(&mut burst).is_pending());
        gate.notify_one();
        first.await;
        burst.await;
        assert_eq!(listings.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn rapid_upstream_tool_list_changed_notifications_coalesce_before_downstream_delivery() {
        let router = crate::proxy::ToolRouter::linked(RouterConfig::default());
        let server_manager = Arc::clone(router.server_manager());

        let (upstream, upstream_server) = connect_mutable_tool_upstream(
            "upstream",
            vec![make_tool("echo")],
            Arc::downgrade(&router) as Weak<dyn UpstreamEvents>,
        )
        .await;

        server_manager.replace_server("upstream", upstream).await;
        router.refresh_tools().await;
        assert_eq!(router.list_all_tools_with_risk().len(), 1);

        let (signal, notifications) = watch_tool_list_changed(&router);

        upstream_server
            .tools_tx
            .send(vec![make_tool("echo"), make_tool("extra")])
            .expect("update tool list");
        upstream_server.notify_tool_list_changed().await;
        upstream_server.notify_tool_list_changed().await;
        upstream_server.notify_tool_list_changed().await;

        tokio::time::timeout(Duration::from_secs(5), signal.notified())
            .await
            .expect("downstream should be told tools/list_changed");
        tokio::time::sleep(Duration::from_secs(1)).await;

        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        assert_eq!(router.list_all_tools_with_risk().len(), 2);
    }

    #[tokio::test]
    async fn task_native_upstream_pass_through_proxies_task_lifecycle() {
        let router = crate::proxy::ToolRouter::linked(RouterConfig::default());
        let server_manager = Arc::clone(router.server_manager());

        let (upstream, task_result_request_count) = tokio::time::timeout(
            Duration::from_secs(5),
            make_connected_task_native_upstream("upstream", &router),
        )
        .await
        .expect("connect task-native upstream");
        server_manager.replace_server("upstream", upstream).await;
        tokio::time::timeout(Duration::from_secs(5), router.refresh_tools())
            .await
            .expect("refresh routed tools");

        let tool_name = router
            .list_tools_for_client_session(crate::types::ClientType::Unknown, None, None)
            .first()
            .expect("task-native tool should be exposed")
            .name
            .to_string();
        let owner = crate::tasks::TaskOwner::new(Arc::<str>::from("stdio:test-task-pass-through"));

        let create = tokio::time::timeout(
            Duration::from_secs(5),
            router.enqueue_tool_task(
                &tool_name,
                Some(
                    serde_json::json!({"input": "pass-through"})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                None,
                owner.clone(),
                None,
                None,
            ),
        )
        .await
        .expect("create passthrough task timed out")
        .expect("create passthrough task");
        assert_eq!(create.task.task_id, "task_1");
        assert_eq!(create.task.status, crate::legacy_tasks::TaskStatus::Working);

        let info = tokio::time::timeout(
            Duration::from_secs(5),
            router.get_task_info_for_owner(&owner, &create.task.task_id),
        )
        .await
        .expect("fetch passthrough task info timed out")
        .expect("fetch passthrough task info");
        assert_eq!(info.task.task_id, "task_1");
        assert_eq!(info.task.status, crate::legacy_tasks::TaskStatus::Completed);

        let payload = tokio::time::timeout(
            Duration::from_secs(5),
            router.get_task_result_for_owner(&owner, &create.task.task_id),
        )
        .await
        .expect("fetch passthrough task result timed out")
        .expect("fetch passthrough task result");
        assert!(payload.0.to_string().contains("task-native pass-through"));
        assert_eq!(task_result_request_count.load(Ordering::SeqCst), 1);

        let cached_payload = tokio::time::timeout(
            Duration::from_secs(5),
            router.get_task_result_for_owner(&owner, &create.task.task_id),
        )
        .await
        .expect("fetch cached passthrough task result timed out")
        .expect("fetch cached passthrough task result");
        assert!(
            cached_payload
                .0
                .to_string()
                .contains("task-native pass-through")
        );
        assert_eq!(
            task_result_request_count.load(Ordering::SeqCst),
            1,
            "second result read should come from local cache"
        );

        let second = tokio::time::timeout(
            Duration::from_secs(5),
            router.enqueue_tool_task(
                &tool_name,
                Some(
                    serde_json::json!({"input": "cancel-me"})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                None,
                owner.clone(),
                None,
                None,
            ),
        )
        .await
        .expect("create second passthrough task timed out")
        .expect("create second passthrough task");
        let cancelled = tokio::time::timeout(
            Duration::from_secs(5),
            router.cancel_task_for_owner(&owner, &second.task.task_id),
        )
        .await
        .expect("cancel passthrough task timed out")
        .expect("cancel passthrough task");
        assert_eq!(cancelled.task.task_id, second.task.task_id);
        assert_eq!(
            cancelled.task.status,
            crate::legacy_tasks::TaskStatus::Cancelled
        );
        assert!(
            tokio::time::timeout(
                Duration::from_secs(5),
                router.get_task_result_for_owner(&owner, &second.task.task_id),
            )
            .await
            .expect("fetch cancelled passthrough task result timed out")
            .is_err(),
            "cancelled passthrough task should not expose a result"
        );
    }

    #[tokio::test]
    async fn cleanup_tasks_for_owner_forwards_cancel_to_task_native_upstream() {
        // Owner teardown (HTTP DELETE, idle expiry, IPC disconnect) must not
        // just forget the local record for a passthrough task backed by a
        // task-capable upstream — it must also tell the upstream to stop, or
        // the upstream keeps the task running for a result nobody will ever
        // collect. This proves the forwarded `CancelTaskRequest` lands by
        // querying the upstream mock directly (bypassing the router, whose
        // record is gone after cleanup).
        let router = crate::proxy::ToolRouter::linked(RouterConfig::default());
        let server_manager = Arc::clone(router.server_manager());

        let (upstream, _task_result_request_count) = tokio::time::timeout(
            Duration::from_secs(5),
            make_connected_task_native_upstream("upstream", &router),
        )
        .await
        .expect("connect task-native upstream");
        server_manager.replace_server("upstream", upstream).await;
        tokio::time::timeout(Duration::from_secs(5), router.refresh_tools())
            .await
            .expect("refresh routed tools");

        let tool_name = router
            .list_tools_for_client_session(crate::types::ClientType::Unknown, None, None)
            .first()
            .expect("task-native tool should be exposed")
            .name
            .to_string();
        let owner =
            crate::tasks::TaskOwner::new(Arc::<str>::from("http:test-teardown-cancel-upstream"));

        let create = tokio::time::timeout(
            Duration::from_secs(5),
            router.enqueue_tool_task(
                &tool_name,
                Some(
                    serde_json::json!({"input": "teardown-me"})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                None,
                owner.clone(),
                None,
                None,
            ),
        )
        .await
        .expect("create passthrough task timed out")
        .expect("create passthrough task");
        assert_eq!(create.task.status, crate::legacy_tasks::TaskStatus::Working);
        assert_eq!(router.task_count_for_owner(&owner).await, 1);

        router.cleanup_tasks_for_owner(&owner).await;
        assert_eq!(
            router.task_count_for_owner(&owner).await,
            0,
            "teardown must remove the local task record"
        );

        // Ask the upstream mock directly for the task it created — the
        // router's own record is gone, so this is the only way left to
        // observe whether cleanup actually forwarded the cancel.
        let upstream_handle = server_manager
            .get_upstream("upstream")
            .expect("upstream still registered after teardown");
        let info = tokio::time::timeout(
            Duration::from_secs(5),
            upstream_handle
                .client
                .peer()
                .send_request(crate::legacy_tasks::request(
                    "tasks/get",
                    Some(
                        serde_json::to_value(crate::legacy_tasks::GetTaskParams::new(
                            "upstream-task-1",
                        ))
                        .expect("serialize legacy task params"),
                    ),
                )),
        )
        .await
        .expect("query upstream task info timed out")
        .expect("query upstream task info");

        let result =
            crate::legacy_tasks::parse_get_result(info).expect("parse legacy tasks/get response");
        assert_eq!(
            result.task.status,
            crate::legacy_tasks::TaskStatus::Cancelled,
            "owner teardown must forward CancelTaskRequest to the task-native upstream"
        );
    }

    #[tokio::test]
    async fn bridge_lazy_mode_exposes_search_and_loaded_direct_tool_calls() {
        let mut config = RouterConfig::default();
        config.lazy_tools.mode = crate::types::LazyToolSetting::Bridge;
        let router = crate::proxy::ToolRouter::linked(config);
        let server_manager = Arc::clone(router.server_manager());

        let (upstream, _upstream_server) = connect_mutable_tool_upstream(
            "upstream",
            vec![make_tool_with_description("echo", "Echo input")],
            Arc::downgrade(&router) as Weak<dyn UpstreamEvents>,
        )
        .await;

        server_manager.replace_server("upstream", upstream).await;
        router.refresh_tools().await;

        let visible_tools = dispatch_tools_list(&router).await;
        let visible_names = visible_tools
            .iter()
            .map(|tool| tool.name.to_string())
            .collect::<Vec<_>>();
        assert_eq!(visible_names, vec!["plug__search_tools"]);

        let mut search_args = serde_json::Map::new();
        search_args.insert(
            "query".to_string(),
            serde_json::Value::String("echo".to_string()),
        );
        dispatch_tools_call(
            &router,
            &downstream_caller(1),
            CallToolRequestParams::new("plug__search_tools").with_arguments(search_args),
        )
        .await
        .expect("search and load hidden tool");

        let visible_tools = dispatch_tools_list(&router).await;
        assert!(
            visible_tools
                .iter()
                .any(|tool| tool.name.as_ref() == "Upstream__echo"),
            "loaded tool should be visible under its routed name"
        );

        let mut call_args = serde_json::Map::new();
        call_args.insert(
            "message".to_string(),
            serde_json::Value::String("hello".to_string()),
        );
        let result = dispatch_tools_call(
            &router,
            &downstream_caller(2),
            CallToolRequestParams::new("Upstream__echo").with_arguments(call_args),
        )
        .await
        .expect("call loaded tool directly");

        let rendered = format!("{result:?}");
        assert!(
            rendered.contains("called echo"),
            "unexpected direct call result: {rendered}"
        );
        assert_eq!(router.active_call_count(), 0);
    }

    #[tokio::test]
    async fn downstream_cancellation_reaches_the_upstream() {
        let router = crate::proxy::ToolRouter::linked(RouterConfig::default());
        let server_manager = Arc::clone(router.server_manager());

        let upstream_server = ProgressCancelServer::new();
        let cancelled_request = Arc::clone(&upstream_server.cancelled_request);
        let (server_transport, client_transport) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let server = upstream_server
                .serve(server_transport)
                .await
                .expect("start upstream progress server");
            let _ = server.waiting().await;
        });

        let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
        let upstream_handler = Arc::new(UpstreamClientHandler::new_for_tests(
            Arc::from("upstream"),
            Arc::clone(&tools),
            Arc::downgrade(&router) as Weak<dyn UpstreamEvents>,
        ));
        let client: McpClient = upstream_handler
            .serve(client_transport)
            .await
            .expect("connect upstream test client");
        let initial_tools = client.peer().list_all_tools().await.expect("initial tools");
        tools.store(Arc::new(initial_tools));

        server_manager
            .replace_server(
                "upstream",
                UpstreamServer::for_tests("upstream".to_string(), client, tools),
            )
            .await;
        router.refresh_tools().await;

        let prefixed_tool_name = router
            .list_tools_for_client_session(crate::types::ClientType::Unknown, None, None)
            .first()
            .expect("tool exists")
            .name
            .to_string();
        let call = {
            let router = Arc::clone(&router);
            tokio::spawn(async move {
                dispatch_tools_call(
                    &router,
                    &downstream_caller(41),
                    CallToolRequestParams::new(prefixed_tool_name),
                )
                .await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while router.active_call_count() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the call reaches the upstream");

        router.cancel_downstream_request(
            &crate::proxy::DownstreamCallContext::ipc(
                "downstream",
                RequestId::Number(41),
                crate::types::ClientType::Unknown,
                None,
            ),
            Some("user cancelled".to_string()),
        );
        let _ = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("the cancelled call ends");

        let _cancelled = cancelled_request
            .lock()
            .unwrap()
            .clone()
            .expect("upstream cancellation captured");
        assert_eq!(router.active_call_count(), 0);
    }

    #[tokio::test]
    async fn router_refreshes_resources_and_prompts_and_routes_reads() {
        let router = crate::proxy::ToolRouter::linked(RouterConfig::default());
        let server_manager = Arc::clone(router.server_manager());

        let (server_transport, client_transport) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let server = CatalogServer
                .serve(server_transport)
                .await
                .expect("start catalog server");
            let _ = server.waiting().await;
        });

        let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
        let upstream_handler = Arc::new(UpstreamClientHandler::new_for_tests(
            Arc::from("catalog"),
            Arc::clone(&tools),
            Arc::downgrade(&router) as Weak<dyn UpstreamEvents>,
        ));
        let client: McpClient = upstream_handler
            .serve(client_transport)
            .await
            .expect("connect catalog upstream");
        let initial_tools = client.peer().list_all_tools().await.expect("initial tools");
        let capabilities = client
            .peer()
            .peer_info()
            .map(|info| info.capabilities.clone())
            .unwrap_or_default();
        tools.store(Arc::new(initial_tools));

        server_manager
            .replace_server(
                "catalog",
                UpstreamServer {
                    capabilities,
                    ..UpstreamServer::for_tests("catalog".to_string(), client, tools)
                },
            )
            .await;

        router.refresh_tools().await;

        // A skill carries its server's name; any other resource is as sent.
        let mut listed: Vec<String> = router
            .list_resources_for_client(None)
            .iter()
            .map(|resource| resource.uri.clone())
            .collect();
        listed.sort();
        assert_eq!(
            listed,
            ["memory://notes", "skill://catalog/refunds/SKILL.md"]
        );
        // Listed, unlisted, and written without the server's name: each
        // reaches the server as its own URI and comes back named.
        for (asked, answered) in [
            (
                "skill://catalog/refunds/SKILL.md",
                "skill://catalog/refunds/SKILL.md",
            ),
            (
                "skill://catalog/refunds/notes.md",
                "skill://catalog/refunds/notes.md",
            ),
            (
                "skill://refunds/SKILL.md",
                "skill://catalog/refunds/SKILL.md",
            ),
        ] {
            let read = router.read_resource(asked, None).await.expect(asked);
            match &read.contents[0] {
                ResourceContents::TextResourceContents { uri, .. } => assert_eq!(uri, answered),
                other => panic!("unexpected contents: {other:?}"),
            }
        }
        assert!(
            router
                .read_resource("skill://nobody/refunds/SKILL.md", None)
                .await
                .is_err()
        );
        assert_eq!(router.list_resource_templates_for_client(None).len(), 1);
        assert_eq!(router.list_prompts_for_client(None).len(), 1);

        let capabilities =
            router.synthesized_capabilities_for_client(crate::types::ClientType::Unknown);
        assert!(capabilities.resources.is_some());
        assert!(capabilities.prompts.is_some());

        let read = router
            .read_resource("memory://notes", None)
            .await
            .expect("read resource");
        assert_eq!(read.contents.len(), 1);

        let prompt_name = router.list_prompts_for_client(None)[0].name.clone();
        let prompt = router
            .get_prompt(prompt_name.as_str(), None, None)
            .await
            .expect("get prompt");
        assert_eq!(prompt.messages.len(), 1);
    }

    /// A legacy SSE upstream with a tool list, recording the `Mcp-*` headers
    /// of the last message it received.
    struct LegacySseTestServer {
        server: crate::transport::sse_client::mock::LegacySse,
        tools: Arc<Mutex<Vec<Tool>>>,
        last_message_headers: Arc<Mutex<HashMap<String, String>>>,
    }

    impl LegacySseTestServer {
        async fn spawn(initial_tools: Vec<Tool>, bearer: Option<&str>) -> (Self, String) {
            let tools = Arc::new(Mutex::new(initial_tools));
            let last_message_headers = Arc::new(Mutex::new(HashMap::new()));
            let (server, url) = crate::transport::sse_client::mock::LegacySse::spawn(bearer, {
                let tools = Arc::clone(&tools);
                let last_message_headers = Arc::clone(&last_message_headers);
                move |server, headers, message| {
                    {
                        let mut last = last_message_headers.lock().unwrap();
                        last.clear();
                        for name in ["Mcp-Method", "Mcp-Name"] {
                            if let Some(value) =
                                headers.get(name).and_then(|value| value.to_str().ok())
                            {
                                last.insert(name.to_string(), value.to_string());
                            }
                        }
                    }
                    let ClientJsonRpcMessage::Request(request) = message else {
                        return;
                    };
                    let result = match request.request {
                        ClientRequest::InitializeRequest(_) => {
                            let mut caps = ServerCapabilities::default();
                            let mut tools = rmcp::model::ToolsCapability::default();
                            tools.list_changed = Some(true);
                            caps.tools = Some(tools);
                            ServerResult::InitializeResult(
                                InitializeResult::new(caps)
                                    .with_protocol_version(
                                        rmcp::model::ProtocolVersion::V_2025_11_25,
                                    )
                                    .with_server_info(Implementation::new(
                                        "legacy-sse-server",
                                        "1.0",
                                    )),
                            )
                        }
                        ClientRequest::ListToolsRequest(_) => ServerResult::ListToolsResult(
                            ListToolsResult::with_all_items(tools.lock().unwrap().clone()),
                        ),
                        ClientRequest::CallToolRequest(call) => {
                            ServerResult::CallToolResult(CallToolResult::success(vec![
                                ContentBlock::text(format!(
                                    "legacy sse called {}",
                                    call.params.name
                                )),
                            ]))
                        }
                        ClientRequest::CustomRequest(custom) if custom.method == "tasks/list" => {
                            ServerResult::CustomResult(rmcp::model::CustomResult::new(
                                serde_json::json!({"tasks": []}),
                            ))
                        }
                        _ => return,
                    };
                    server.respond(request.id, result);
                }
            })
            .await;
            (
                Self {
                    server,
                    tools,
                    last_message_headers,
                },
                url,
            )
        }

        fn set_tools_and_notify(&self, tools: Vec<Tool>) {
            *self.tools.lock().unwrap() = tools;
            self.server.send(&ServerJsonRpcMessage::notification(
                rmcp::model::ServerNotification::ToolListChangedNotification(
                    rmcp::model::ToolListChangedNotification::default(),
                ),
            ));
        }

        fn last_message_headers(&self) -> HashMap<String, String> {
            self.last_message_headers.lock().unwrap().clone()
        }
    }

    #[tokio::test]
    async fn explicit_sse_upstream_connects_and_routes_tool_calls() {
        let router = crate::proxy::ToolRouter::linked(RouterConfig::default());
        let server_manager = Arc::clone(router.server_manager());

        let (legacy_server, url) =
            LegacySseTestServer::spawn(vec![make_tool("echo")], Some("sse-token")).await;

        let mut config = test_server_config();
        config.transport = TransportType::Sse;
        config.command = None;
        config.url = Some(url);
        config.auth_token = Some(crate::types::SecretString::from("sse-token".to_string()));

        server_manager
            .start_and_register("legacy-sse", &config)
            .await
            .expect("start legacy SSE upstream");
        assert!(crate::protocol::legacy_tasks_capability(
            &server_manager
                .get_upstream("legacy-sse")
                .expect("legacy SSE upstream registered")
                .capabilities
        ));
        router.refresh_tools().await;

        let tool_name = router
            .list_tools_for_client_session(crate::types::ClientType::Unknown, None, None)
            .iter()
            .find(|tool| tool.name.ends_with("__echo"))
            .map(|tool| tool.name.to_string())
            .expect("legacy SSE tool should exist");

        let result = router
            .call_tool(&tool_name, None)
            .await
            .expect("legacy SSE tool call");
        assert!(format!("{result:?}").contains("legacy sse called echo"));
        let headers = legacy_server.last_message_headers();
        assert_eq!(
            headers.get("Mcp-Method").map(String::as_str),
            Some("tools/call")
        );
        assert_eq!(headers.get("Mcp-Name").map(String::as_str), Some("echo"));
    }

    /// A legacy SSE server that refuses Plug's token when the stream opens
    /// says so at once. The start used to redial quietly until it timed out.
    #[tokio::test]
    async fn a_legacy_sse_server_refusing_the_token_says_so_at_once() {
        let (_legacy_server, url) =
            LegacySseTestServer::spawn(vec![make_tool("echo")], Some("sse-token")).await;
        let mut config = test_server_config();
        config.transport = TransportType::Sse;
        config.command = None;
        config.url = Some(url);
        config.timeout_secs = 30;
        config.auth_token = Some(crate::types::SecretString::from("stale".to_string()));
        let manager = ServerManager::new();

        let error = manager
            .start_and_register("legacy-sse", &config)
            .await
            .expect_err("the server refuses the token");

        let mut oauth = config.clone();
        oauth.auth = Some("oauth".to_string());
        assert!(start_needs_sign_in(&oauth, &error), "{error:#}");
        assert!(format!("{error:#}").contains("401"), "{error:#}");
    }

    /// The refusal reaches the sign-in judgment with its status when the
    /// stream opens but the `initialize` message is refused.
    #[tokio::test]
    async fn a_legacy_sse_server_refusing_initialize_is_judged_by_its_status() {
        let mut oauth = test_server_config();
        oauth.auth = Some("oauth".to_string());
        for (status, needs_sign_in) in [
            (axum::http::StatusCode::UNAUTHORIZED, true),
            (axum::http::StatusCode::FORBIDDEN, false),
        ] {
            let url =
                crate::transport::sse_client::mock::LegacySse::refusing_messages(status).await;
            let mut config = test_server_config();
            config.transport = TransportType::Sse;
            config.command = None;
            config.url = Some(url);

            let error = ServerManager::new()
                .start_and_register("legacy-sse", &config)
                .await
                .expect_err("the server refuses initialize");

            assert_eq!(
                start_needs_sign_in(&oauth, &error),
                needs_sign_in,
                "{status}: {error:#}"
            );
            assert!(
                format!("{error:#}").contains(status.as_str()),
                "{status}: {error:#}"
            );
        }
    }

    /// An OAuth server that refuses its token when recovery reconnects it
    /// waits for its owner to sign in again. Recovery used to count it as
    /// down and redial it every minute forever.
    #[tokio::test]
    async fn an_oauth_server_refusing_its_token_at_recovery_needs_sign_in() {
        use rmcp::transport::auth::CredentialStore as _;

        let (_legacy_server, url) =
            LegacySseTestServer::spawn(vec![make_tool("echo")], Some("sse-token")).await;
        let name = format!("refused-at-recovery-{}", uuid::Uuid::new_v4());
        let store = crate::oauth::get_or_create_store(&name);
        let mut metadata = rmcp::transport::auth::AuthorizationMetadata::default();
        metadata.token_endpoint = url.replace("/mcp", "/token");
        store
            .bind_verified_authority(
                &crate::oauth::VerifiedOAuthAuthority::verify(&url, &metadata).unwrap(),
            )
            .unwrap();
        let token = |access: &str| {
            let mut token = oauth2::StandardTokenResponse::new(
                oauth2::AccessToken::new(access.to_string()),
                oauth2::basic::BasicTokenType::Bearer,
                rmcp::transport::auth::VendorExtraTokenFields::default(),
            );
            token.set_expires_in(Some(&Duration::from_secs(3600)));
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            rmcp::transport::auth::StoredCredentials::new(
                "test-client".to_string(),
                Some(token),
                vec![],
                Some(now),
            )
        };
        store.save(token("sse-token")).await.unwrap();

        let mut server = test_server_config();
        server.transport = TransportType::Sse;
        server.command = None;
        server.url = Some(url);
        server.auth = Some("oauth".to_string());
        let mut config = crate::config::Config::default();
        config.servers.insert(name.clone(), server);
        let engine = crate::engine::Engine::new(config);
        engine.start().await;
        assert!(engine.server_manager().get_upstream(&name).is_some());

        store.save(token("revoked")).await.unwrap();
        engine.recover_server(&name);
        tokio::time::timeout(Duration::from_secs(15), async {
            while engine.server_manager().health(&name) != Some(ServerHealth::AuthRequired) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the refused server needs sign-in");

        engine.shutdown().await;
        store.clear().await.unwrap();
    }

    #[tokio::test]
    async fn http_upstream_falls_back_to_legacy_sse() {
        let router = crate::proxy::ToolRouter::linked(RouterConfig::default());
        let server_manager = Arc::clone(router.server_manager());

        // The mock refuses a POST to /mcp with 405, which tells the HTTP
        // transport it is a legacy SSE server. No auth here, so the POST gets
        // 405, not 401.
        let (_legacy_server, url) = LegacySseTestServer::spawn(vec![make_tool("echo")], None).await;

        let mut config = test_server_config();
        config.transport = TransportType::Http;
        config.command = None;
        config.url = Some(url);

        server_manager
            .start_and_register("legacy-fallback", &config)
            .await
            .expect("fallback HTTP -> legacy SSE upstream");
        router.refresh_tools().await;

        let tool_name = router
            .list_tools_for_client_session(crate::types::ClientType::Unknown, None, None)
            .iter()
            .find(|tool| tool.name.ends_with("__echo"))
            .map(|tool| tool.name.to_string())
            .expect("fallback SSE tool should exist");

        let result = router
            .call_tool(&tool_name, None)
            .await
            .expect("fallback SSE tool call");
        assert!(format!("{result:?}").contains("legacy sse called echo"));
    }

    #[tokio::test]
    async fn legacy_sse_tool_list_changed_reaches_downstream() {
        let router = crate::proxy::ToolRouter::linked(RouterConfig::default());
        let server_manager = Arc::clone(router.server_manager());

        let (legacy_server, url) = LegacySseTestServer::spawn(vec![make_tool("echo")], None).await;

        let mut config = test_server_config();
        config.transport = TransportType::Sse;
        config.command = None;
        config.url = Some(url);

        server_manager
            .start_and_register("legacy-notify", &config)
            .await
            .expect("start legacy SSE upstream");
        router.refresh_tools().await;

        let (signal, notifications) = watch_tool_list_changed(&router);

        // Trigger a tool list changed notification from the legacy SSE server.
        legacy_server.set_tools_and_notify(vec![make_tool("echo"), make_tool("extra")]);

        tokio::time::timeout(Duration::from_secs(5), signal.notified())
            .await
            .expect("downstream should be told tools/list_changed");

        assert_eq!(notifications.load(Ordering::SeqCst), 1);
        assert_eq!(router.list_all_tools_with_risk().len(), 2);
    }

    /// A server that failed at boot has no semaphore and no breaker. When it
    /// recovers through a reconnect it must get both, or it runs with no
    /// concurrency limit and no circuit breaker for the rest of the process.
    #[tokio::test]
    async fn replace_server_installs_call_guards_for_a_server_that_failed_at_boot() {
        let mgr = ServerManager::new();
        mgr.mark_start_failure("recovered");
        assert!(mgr.semaphores.get("recovered").is_none());
        assert!(mgr.circuit_breakers.get("recovered").is_none());

        let mut upstream = make_connected_test_upstream("recovered").await;
        upstream.config.max_concurrent = 3;
        upstream.config.circuit_breaker_enabled = true;
        mgr.replace_server("recovered", upstream).await;

        let semaphore = mgr
            .semaphores
            .get("recovered")
            .map(|entry| Arc::clone(entry.value()))
            .expect("a recovered server has a concurrency limit");
        assert_eq!(semaphore.available_permits(), 3);
        assert!(
            mgr.circuit_breakers.get("recovered").is_some(),
            "a recovered server has a circuit breaker"
        );

        // A later reconnect keeps the same semaphore so permits held by
        // in-flight calls stay accounted for.
        let mut again = make_connected_test_upstream("recovered").await;
        again.config.max_concurrent = 3;
        again.config.circuit_breaker_enabled = true;
        mgr.replace_server("recovered", again).await;
        let after = mgr
            .semaphores
            .get("recovered")
            .map(|entry| Arc::clone(entry.value()))
            .expect("semaphore survives reconnect");
        assert!(Arc::ptr_eq(&semaphore, &after));
    }

    struct LogLevelServer {
        seen: Arc<Mutex<Option<rmcp::model::LoggingLevel>>>,
        signal: Arc<Notify>,
    }

    impl ServerHandler for LogLevelServer {
        fn get_info(&self) -> ServerInfo {
            ServerInfo::new(
                ServerCapabilities::builder()
                    .enable_tools()
                    .enable_logging()
                    .build(),
            )
        }

        async fn set_level(
            &self,
            request: SetLevelRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<(), rmcp::ErrorData> {
            *self.seen.lock().unwrap() = Some(request.level);
            self.signal.notify_one();
            Ok(())
        }
    }

    /// Reconnect used to skip the initial log-level push, so an upstream that
    /// came back after a failure logged at its own default forever.
    #[tokio::test]
    async fn replace_server_applies_the_effective_log_level() {
        let router = crate::proxy::ToolRouter::linked(RouterConfig::default());
        let server_manager = Arc::clone(router.server_manager());
        router.set_client_log_level("client", rmcp::model::LoggingLevel::Debug);

        let seen = Arc::new(Mutex::new(None));
        let signal = Arc::new(Notify::new());
        let (server_transport, client_transport) = tokio::io::duplex(4096);
        let server_handler = LogLevelServer {
            seen: Arc::clone(&seen),
            signal: Arc::clone(&signal),
        };
        tokio::spawn(async move {
            let server = server_handler
                .serve(server_transport)
                .await
                .expect("start upstream test server");
            let _ = server.waiting().await;
        });
        let client: McpClient = Arc::new(UpstreamClientHandler::new_for_tests(
            Arc::from("logging"),
            Arc::new(ArcSwap::from_pointee(Vec::new())),
            Arc::downgrade(&router) as Weak<dyn UpstreamEvents>,
        ))
        .serve(client_transport)
        .await
        .expect("connect upstream test client");
        let capabilities = client
            .peer()
            .peer_info()
            .map(|info| info.capabilities.clone())
            .unwrap_or_default();
        assert!(capabilities.logging.is_some());

        let notified = signal.notified();
        server_manager
            .replace_server(
                "logging",
                UpstreamServer {
                    capabilities,
                    ..UpstreamServer::for_tests(
                        "logging".to_string(),
                        client,
                        Arc::new(ArcSwap::from_pointee(Vec::new())),
                    )
                },
            )
            .await;

        tokio::time::timeout(Duration::from_secs(5), notified)
            .await
            .expect("the reconnected upstream receives logging/setLevel");
        assert_eq!(
            *seen.lock().unwrap(),
            Some(rmcp::model::LoggingLevel::Debug)
        );
    }

    async fn serve_silent_legacy_upstream(
        stream: tokio::io::DuplexStream,
        ping_received: Arc<tokio::sync::Notify>,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (read, mut write) = tokio::io::split(stream);
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let request: serde_json::Value = serde_json::from_str(&line).expect("valid JSON-RPC");
            let Some(id) = request.get("id").cloned() else {
                continue;
            };
            let response = match request["method"].as_str().unwrap_or_default() {
                "initialize" => serde_json::json!({
                    "jsonrpc":"2.0", "id":id,
                    "result": {
                        "protocolVersion": crate::protocol::SUPPORTED_PROTOCOL_VERSION,
                        "capabilities": {"tools":{"listChanged":false}},
                        "serverInfo":{"name":"silent-legacy","version":"1.0.0"}
                    }
                }),
                "tools/list" => serde_json::json!({
                    "jsonrpc":"2.0", "id":id,
                    "result":{"tools":[{"name":"echo","description":"echo","inputSchema":{"type":"object"}}]}
                }),
                "ping" => {
                    ping_received.notify_one();
                    continue;
                }
                _ => continue,
            };
            let mut encoded = serde_json::to_vec(&response).expect("encode response");
            encoded.push(b'\n');
            write.write_all(&encoded).await.expect("write response");
            write.flush().await.expect("flush response");
        }
    }

    async fn silent_legacy_client() -> (McpClient, Arc<ArcSwap<Vec<Tool>>>, Arc<tokio::sync::Notify>)
    {
        let (server_transport, client_transport) = tokio::io::duplex(4096);
        let ping_received = Arc::new(tokio::sync::Notify::new());
        tokio::spawn(serve_silent_legacy_upstream(
            server_transport,
            Arc::clone(&ping_received),
        ));
        let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
        let client: McpClient = Arc::new(UpstreamClientHandler::new_for_tests(
            Arc::from("silent"),
            Arc::clone(&tools),
            no_events(),
        ))
        .serve(client_transport)
        .await
        .expect("connect upstream test client");
        (client, tools, ping_received)
    }

    /// Shutdown races the daemon's per-client cleanup, which forwards
    /// `roots/list_changed` to every upstream. An HTTP upstream is still
    /// borrowed by that notification when shutdown reaches it, and shutdown
    /// used to give up on it at once, so its close was never awaited.
    #[tokio::test]
    async fn shutdown_waits_for_a_request_in_flight_on_the_upstream() {
        let (client, tools, ping_received) = silent_legacy_client().await;
        let upstream = Arc::new(UpstreamServer::for_tests(
            "silent".to_string(),
            client,
            tools,
        ));

        // The server never answers ping, so this request holds the upstream
        // until retirement cancels the connection.
        let in_flight = {
            let upstream = Arc::clone(&upstream);
            tokio::spawn(async move {
                let _ = upstream
                    .client
                    .peer()
                    .send_request(rmcp::model::ClientRequest::PingRequest(Default::default()))
                    .await;
            })
        };
        tokio::time::timeout(Duration::from_secs(5), ping_received.notified())
            .await
            .expect("the upstream must receive the ping before shutdown");
        assert!(!in_flight.is_finished(), "the ping should still be pending");

        let weak = Arc::downgrade(&upstream);
        let mgr = ServerManager::new();
        mgr.insert_upstream("silent".to_string(), upstream);
        mgr.shutdown_all().await;
        assert!(
            weak.upgrade().is_none(),
            "shutdown returned without taking ownership of the upstream"
        );
        in_flight.await.expect("in-flight request task");
    }

    /// The legacy task probe used to wait out the whole `call_timeout_secs`
    /// (300s by default) inside a 30s start timeout, so a legacy server that
    /// ignores `tasks/list` failed to start at all.
    #[tokio::test]
    async fn legacy_server_ignoring_tasks_list_still_starts_promptly() {
        let (client, tools, _) = silent_legacy_client().await;

        let mut config = test_server_config();
        config.call_timeout_secs = 300;
        let started = std::time::Instant::now();
        let upstream = ServerManager::finish_upstream_connection(
            "silent",
            &config,
            client,
            tools,
            "test upstream",
            discovery::Discovery::default(),
            UpstreamProtocolMode::Legacy,
            ProtocolGate::default(),
            ConnectionGeneration::new(),
        )
        .await
        .expect("a silent tasks/list probe is not a start failure");

        assert!(
            started.elapsed() < LEGACY_TASKS_PROBE_TIMEOUT + Duration::from_secs(2),
            "start took {:?}",
            started.elapsed()
        );
        assert_eq!(upstream.tools.load().len(), 1);
        assert!(!crate::protocol::legacy_tasks_capability(
            &upstream.capabilities
        ));
    }

    fn sh_server(script: &str, env: &[(&str, &str)]) -> ServerConfig {
        ServerConfig {
            command: Some("/bin/sh".to_string()),
            args: vec!["-c".to_string(), script.to_string()],
            env: env
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            timeout_secs: 10,
            ..Default::default()
        }
    }

    /// A local server that exits during startup used to show only "Failed":
    /// its stderr went nowhere and status carried no reason. Status now says
    /// why, including the last line the server printed, with its own env
    /// values redacted.
    #[tokio::test]
    async fn failed_start_reports_why_in_status() {
        let mgr = ServerManager::new();
        let mut config = Config::default();
        config.servers.insert(
            "broken".to_string(),
            sh_server(
                "echo \"missing module, key was $SECRET_KEY\" >&2; exit 3",
                &[("SECRET_KEY", "hunter2hunter2")],
            ),
        );

        mgr.start_all(&config, |_| {}).await;

        let statuses = mgr.server_statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].health, ServerHealth::Failed);
        let error = statuses[0]
            .error
            .as_deref()
            .expect("a failed server says why");
        assert!(
            error.contains("stderr: missing module, key was <redacted>"),
            "{error}"
        );
        assert!(!error.contains("hunter2hunter2"), "{error}");
        assert!(!error.contains('\n'), "{error}");
    }

    #[tokio::test]
    async fn successful_reconnect_clears_the_reason() {
        let mgr = ServerManager::new();
        let config = sh_server("exit 3", &[]);
        let error = mgr
            .start_server("flaky", &config)
            .await
            .err()
            .expect("the server exits before initializing");
        mgr.record_start_failure("flaky", &config, &error);
        assert!(mgr.server_statuses()[0].error.is_some());

        mgr.replace_server("flaky", make_connected_test_upstream("flaky").await)
            .await;

        let statuses = mgr.server_statuses();
        assert_eq!(statuses[0].health, ServerHealth::Healthy);
        assert_eq!(statuses[0].error, None);
    }

    #[test]
    fn status_hides_a_stale_reason_while_healthy() {
        let mgr = ServerManager::new();
        mgr.mark_start_failure("recovering");
        mgr.last_errors
            .insert("recovering".to_string(), "old failure".to_string());
        assert_eq!(
            mgr.server_statuses()[0].error.as_deref(),
            Some("old failure")
        );

        if let Some(mut entry) = mgr.health.get_mut("recovering") {
            *entry = HealthState::new();
        }
        assert_eq!(mgr.server_statuses()[0].error, None);
    }
}
