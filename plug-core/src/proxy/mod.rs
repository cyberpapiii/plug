use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use arc_swap::ArcSwap;
use dashmap::DashMap;
use rmcp::ErrorData as McpError;
use rmcp::model::*;
use rmcp::service::{Peer, PeerRequestOptions, RequestHandle, RoleClient};
use tokio::sync::Mutex;
use tokio::sync::broadcast;

use crate::artifacts::ArtifactStore;
use crate::circuit::CircuitBreakerError;
use crate::config::{Config, LazyToolsConfig};
use crate::downstream_identity::DownstreamTransport;
use crate::error::ProtocolError;
use crate::health::Recovery;
use crate::notifications::{ListsChanged, NotificationTarget, ProtocolNotification};
use crate::server::ServerManager;
use crate::tasks::{TaskOwner, TaskStore, TaskUpstreamRef};
use crate::tool_patterns::is_disabled_tool;
use crate::types::{
    ClientType, ExtensionEnvelope, LazyToolMode, LazyToolModeOrigin, PrincipalId,
    ResolvedLazyToolPolicy, ServerHealth,
};
use continuations::{MRTR_CHAIN_TTL, MRTR_MAX_BYTES, MRTR_MAX_ROUNDS};

const LIST_CHANGED_REFRESH_DEBOUNCE: Duration = Duration::from_millis(750);
/// Backstop timeout for a single `refresh_tools` pass inside the notification
/// refresh task. Per-server listing calls are already bounded by
/// `call_timeout_secs` (see `ServerManager::get_resources`); this is a last
/// resort so an unforeseen hang can never wedge the refresh task and silently
/// disable all future `list_changed` delivery.
const LIST_CHANGED_REFRESH_MAX: Duration = Duration::from_secs(600);
const BRIDGE_WORKING_SET_MAX_TOOLS: usize = 20;
const BRIDGE_SEARCH_RESULT_MAX: usize = 10;

/// Make a tool result from `server_id` fit to leave Plug. A call's answer
/// and a task's stored result both come through here.
fn outward_tool_result(server_id: &str, result: &mut CallToolResult) {
    admit_tool_result_meta(result);
    skills::outward_tool_result(server_id, result);
}

/// Atomically-swapped catalog, built once at `refresh_tools()` time, so a
/// listing reads it without rebuilding.
#[derive(Clone)]
pub(crate) struct RouterSnapshot {
    /// Every routed tool, priority-sorted.
    pub tools_all: Arc<Vec<Tool>>,
    /// What a Bridge client is listed before it loads any tool: Plug's
    /// search tool, unless `disabled_tools` hides it.
    pub meta_tools_all: Arc<Vec<Tool>>,
    /// What a legacy meta-tool client is listed, less what `disabled_tools`
    /// hides.
    pub legacy_meta_tools: Arc<Vec<Tool>>,
    /// Tool name → (server name, original tool name) routing table.
    pub routes: HashMap<String, (String, String)>,
    /// ASCII-lowercased route keys for O(1) case-insensitive tools/call fallback.
    pub routes_lower: HashMap<String, (String, String)>,
    /// Exact tool name → index into `tools_all`.
    pub tools_by_name: HashMap<String, usize>,
    /// Offsets in catalog order, so a named view only visits its own tools.
    pub(crate) tools_by_server: HashMap<String, Vec<usize>>,
    /// ASCII-lowercased tool name → index into `tools_all`.
    pub tools_by_name_lower: HashMap<String, usize>,
    /// Routed resources for downstream list responses.
    pub resources_all: Arc<Vec<Resource>>,
    /// Routed resource templates for downstream list responses.
    pub resource_templates_all: Arc<Vec<ResourceTemplate>>,
    /// Routed prompts for downstream list responses.
    pub prompts_all: Arc<Vec<Prompt>>,
    /// Canonical resource URI → upstream server.
    pub resource_routes: HashMap<String, String>,
    /// Routed prompt name → (server name, original prompt name).
    pub prompt_routes: HashMap<String, (String, String)>,
    /// Fingerprints for routed tool definitions to detect material drift.
    pub tool_definition_fingerprints: HashMap<String, u64>,
    /// Tool name -> where its risk annotations came from.
    pub tool_risk_inventory: HashMap<String, ToolRisk>,
}

/// A tool's annotations as its server declared them, as Plug inferred them
/// from the tool, and as Plug lists them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolRisk {
    pub upstream_declared: Option<ToolAnnotations>,
    pub plug_inferred: Option<ToolAnnotations>,
    pub effective: Option<ToolAnnotations>,
}

impl Default for RouterSnapshot {
    /// No server's tools, resources or prompts: only Plug's own meta tools.
    fn default() -> Self {
        Self {
            tools_all: Arc::default(),
            meta_tools_all: Arc::new(build_meta_tools()),
            legacy_meta_tools: Arc::new(build_legacy_meta_tools()),
            routes: HashMap::new(),
            routes_lower: HashMap::new(),
            tools_by_name: HashMap::new(),
            tools_by_server: HashMap::new(),
            tools_by_name_lower: HashMap::new(),
            resources_all: Arc::default(),
            resource_templates_all: Arc::default(),
            prompts_all: Arc::default(),
            resource_routes: HashMap::new(),
            prompt_routes: HashMap::new(),
            tool_definition_fingerprints: HashMap::new(),
            tool_risk_inventory: HashMap::new(),
        }
    }
}

impl RouterSnapshot {
    /// Which lists a client is served differ between `previous` and this
    /// snapshot, whatever surface the client lists tools through.
    fn lists_changed_since(&self, previous: &Self) -> ListsChanged {
        ListsChanged {
            tools: self.tools_all != previous.tools_all
                || self.meta_tools_all != previous.meta_tools_all
                || self.legacy_meta_tools != previous.legacy_meta_tools,
            resources: self.resources_all != previous.resources_all
                || self.resource_templates_all != previous.resource_templates_all,
            prompts: self.prompts_all != previous.prompts_all,
        }
    }

    /// Whether the tool listed as `name` only reads, so a watch may call it
    /// again and again. Only the server's own word counts. Plug's reading of
    /// a tool's name is a guess, good for sorting a list and not for calling
    /// something on a timer: `get_and_clear` reads as harmless.
    fn safe_to_repeat(&self, name: &str) -> bool {
        self.tool_risk_inventory
            .get(name)
            .and_then(|risk| risk.upstream_declared.as_ref()?.read_only_hint)
            .unwrap_or(false)
    }

    /// Whether a call to `name` that reached its server and lost the answer
    /// may be sent again: the server says the tool only reads, or that a
    /// second run has no further effect. Only the server's own word counts.
    fn may_resend(&self, name: &str) -> bool {
        self.tool_risk_inventory
            .get(name)
            .and_then(|risk| risk.upstream_declared.as_ref())
            .is_some_and(|hints| {
                hints.read_only_hint == Some(true) || hints.idempotent_hint == Some(true)
            })
    }

    /// Populate O(1) lookup indexes after routes/tools are finalized.
    pub(crate) fn with_indexes(mut self) -> Self {
        self.routes_lower = self
            .routes
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
            .collect();
        self.tools_by_server.clear();
        for (i, tool) in self.tools_all.iter().enumerate() {
            if let Some((server, _)) = self.routes.get(tool.name.as_ref()) {
                self.tools_by_server
                    .entry(server.clone())
                    .or_default()
                    .push(i);
            }
        }
        self.tools_by_name = self
            .tools_all
            .iter()
            .enumerate()
            .map(|(i, tool)| (tool.name.to_string(), i))
            .collect();
        self.tools_by_name_lower = self
            .tools_all
            .iter()
            .enumerate()
            .map(|(i, tool)| (tool.name.to_ascii_lowercase(), i))
            .collect();
        self
    }

    pub(crate) fn resolve_route(&self, tool_name: &str) -> Option<&(String, String)> {
        self.routes
            .get(tool_name)
            .or_else(|| self.routes_lower.get(&tool_name.to_ascii_lowercase()))
            .or_else(|| self.route_by_upstream_name(tool_name))
    }

    /// An MCP App calls its server's tools by the names that server gave them,
    /// which are not the names Plug lists. Such a name routes when exactly one
    /// listed tool carries it.
    fn route_by_upstream_name(&self, tool_name: &str) -> Option<&(String, String)> {
        let mut matches = self
            .routes
            .values()
            .filter(|(_, original_name)| original_name == tool_name);
        let route = matches.next()?;
        matches.next().is_none().then_some(route)
    }

    pub(crate) fn tool_by_name(&self, name: &str) -> Option<&Tool> {
        self.tools_by_name
            .get(name)
            .or_else(|| self.tools_by_name_lower.get(&name.to_ascii_lowercase()))
            .and_then(|&i| self.tools_all.get(i))
    }
}

/// What one client is kept from, in the form the request path reads.
#[derive(Debug, Default, PartialEq, Eq)]
struct ClientAccess {
    blocked_servers: HashSet<String>,
    /// A server, and a pattern over that server's own names for its tools.
    /// Patterns here and below are lowercased, as `is_disabled_tool` expects.
    blocked_tools: Vec<(String, String)>,
    /// Rules over the names Plug lists tools under.
    named_tools: Vec<String>,
    /// Whether the client gets only what the allow list names.
    only_allowed: bool,
    allowed_servers: HashSet<String>,
    /// A server, and that server's own name for a tool, lowercased.
    allowed_tools: Vec<(String, String)>,
}

impl ClientAccess {
    fn permits_tool(&self, cache: &RouterSnapshot, tool_name: &str, delimiter: &str) -> bool {
        if is_disabled_tool(&self.named_tools, tool_name) {
            return false;
        }
        let Some((server_id, own_name)) = cache.resolve_route(tool_name) else {
            return true;
        };
        // The rules are written against the listed name, and a call may use
        // another casing or the server's own name for the tool.
        let listed = cache
            .routes
            .get_key_value(tool_name)
            .or_else(|| {
                cache
                    .routes
                    .iter()
                    .find(|(_, (server, own))| server == server_id && own == own_name)
            })
            .map_or(tool_name, |(listed, _)| listed);
        // Plug's own tools are how a client finds the rest. What they hand
        // back is filtered for the client, so no list keeps them from it.
        if server_id == crate::tool_naming::INTERNAL_SERVER_ID {
            return true;
        }
        !self.keeps_from(server_id, Some(own_name), listed, delimiter)
    }

    fn has_allow_list(&self) -> bool {
        self.only_allowed
    }

    fn blocks_any_tool(&self) -> bool {
        !self.blocked_tools.is_empty() || !self.named_tools.is_empty() || self.has_allow_list()
    }

    /// Whether any server is out of this client's reach. An allow list
    /// always leaves some out: the next one to be added, if no other.
    fn keeps_from_a_server(&self) -> bool {
        !self.blocked_servers.is_empty() || self.has_allow_list()
    }

    /// Whether the client gets nothing of `server`: it is blocked, or there
    /// is an allow list and neither it nor any tool of it is on the list.
    fn keeps_from_server(&self, server: &str) -> bool {
        self.blocked_servers.contains(server)
            || (self.has_allow_list()
                && !self.allowed_servers.contains(server)
                && !self.allowed_tools.iter().any(|(of, _)| of == server))
    }

    /// The servers this client may reach among `servers`, for telling when
    /// a change of rules moved one in or out.
    fn servers_in_reach(&self) -> (bool, Vec<String>, Vec<String>) {
        let mut blocked: Vec<String> = self.blocked_servers.iter().cloned().collect();
        blocked.sort();
        let mut allowed: Vec<String> = self
            .allowed_servers
            .iter()
            .cloned()
            .chain(self.allowed_tools.iter().map(|(server, _)| server.clone()))
            .collect();
        allowed.sort();
        allowed.dedup();
        (self.has_allow_list(), blocked, allowed)
    }

    /// Whether this client is kept from `tool` on `server`, which Plug lists
    /// or listed as `listed`.
    fn keeps_from(&self, server: &str, tool: Option<&str>, listed: &str, delimiter: &str) -> bool {
        if self.keeps_from_server(server) {
            return true;
        }
        // Only some of the server's tools are on the allow list. A result
        // whose tool is not known is not one of them.
        if self.has_allow_list() && !self.allowed_servers.contains(server) {
            let allowed = tool.is_some_and(|tool| {
                let tool = tool.to_ascii_lowercase();
                self.allowed_tools
                    .iter()
                    .any(|(of, name)| of == server && *name == tool)
            });
            if !allowed {
                return true;
            }
        }
        let by_server = self
            .blocked_tools
            .iter()
            .filter(|(blocked_server, _)| blocked_server == server);
        match tool {
            Some(tool) => {
                if by_server
                    .clone()
                    .any(|(_, pattern)| is_disabled_tool(std::slice::from_ref(pattern), tool))
                {
                    return true;
                }
            }
            // Which of the server's tools this was is not known, so any
            // block on one of them covers it.
            None => {
                if by_server.clone().next().is_some() {
                    return true;
                }
            }
        }
        if self.named_tools.is_empty() {
            return false;
        }
        // A rule holds for the name the tool has, the name it has under the
        // other naming of its server, and each of those with the server's
        // own name for the tool in place of a renamed one.
        let mut names = vec![listed.to_string()];
        names.extend(crate::tool_naming::other_names(listed, server, delimiter));
        if let Some(tool) = tool {
            let unrenamed: Vec<String> = names
                .iter()
                .filter_map(|name| name.split_once(delimiter))
                .map(|(prefix, _)| format!("{prefix}{delimiter}{tool}"))
                .collect();
            names.extend(unrenamed);
        }
        names
            .iter()
            .any(|name| is_disabled_tool(&self.named_tools, name))
    }
}

/// Configuration for token efficiency and tool filtering.
#[derive(Clone, Debug)]
pub struct RouterConfig {
    pub enable_prefix: bool,
    pub prefix_delimiter: String,
    pub priority_tools: Vec<String>,
    pub tool_description_max_chars: Option<usize>,
    pub tool_search_threshold: usize,
    pub meta_tool_mode: bool,
    pub lazy_tools: LazyToolsConfig,
    pub tool_filter_enabled: bool,
}

fn merge_call_extension_meta(params: &mut CallToolRequestParams, meta: MetaObject) {
    match params.meta.as_mut() {
        Some(existing) => existing.extend(RequestMetaObject(meta)),
        None => params.meta = Some(RequestMetaObject(meta)),
    }
}

impl From<&Config> for RouterConfig {
    fn from(config: &Config) -> Self {
        Self {
            enable_prefix: config.enable_prefix,
            prefix_delimiter: config.prefix_delimiter.clone(),
            priority_tools: config.priority_tools.clone(),
            tool_description_max_chars: config.tool_description_max_chars,
            tool_search_threshold: config.tool_search_threshold,
            meta_tool_mode: config.meta_tool_mode,
            lazy_tools: config.lazy_tools.clone(),
            tool_filter_enabled: config.tool_filter_enabled,
        }
    }
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self::from(&Config::default())
    }
}

impl RouterConfig {
    fn lazy_policy_for_client(&self, client_type: ClientType) -> ResolvedLazyToolPolicy {
        let target = client_type.target_slug().unwrap_or("unknown");
        crate::clients::lazy_tool_policy(self.meta_tool_mode, &self.lazy_tools, target)
    }

    fn lazy_surface_for_client(&self, client_type: ClientType) -> LazyToolSurface {
        let policy = self.lazy_policy_for_client(client_type);
        if policy.origin == LazyToolModeOrigin::LegacyMetaToolMode {
            return LazyToolSurface::LegacyMeta;
        }
        match policy.mode {
            LazyToolMode::Standard => LazyToolSurface::Standard,
            LazyToolMode::Native => LazyToolSurface::Native,
            LazyToolMode::Bridge => LazyToolSurface::Bridge,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LazyToolSurface {
    Standard,
    Native,
    Bridge,
    LegacyMeta,
}

/// Whether a task can carry a call to an upstream of `upstream_era`. A task
/// cannot carry a modern upstream's rounds. An upstream that is not connected
/// passes: the task owns its later result, and the era is judged again
/// against the connection the task's call is sent on.
fn task_can_carry(upstream_era: Option<crate::protocol::ProtocolEra>) -> bool {
    upstream_era != Some(crate::protocol::ProtocolEra::Modern)
}

fn mrtr_pair_supported(
    downstream_era: crate::protocol::ProtocolEra,
    upstream_era: crate::protocol::ProtocolEra,
    has_continuation: bool,
    task_requested: bool,
) -> bool {
    let native_modern = downstream_era == crate::protocol::ProtocolEra::Modern
        && upstream_era == crate::protocol::ProtocolEra::Modern;
    (!has_continuation || native_modern) && (!task_requested || task_can_carry(Some(upstream_era)))
}

pub struct ToolRouter {
    server_manager: Arc<ServerManager>,
    activity_store: crate::activity::ActivityStore,
    cache: Arc<ArcSwap<RouterSnapshot>>,
    /// Last published call-routing identity. Catalog metadata may change
    /// without invalidating parked rounds; route targets and upstream
    /// instances may not.
    published_tool_routes: std::sync::Mutex<HashMap<String, MaterialToolRoute>>,
    /// Backs [`ToolRouter::catalog_revision`].
    catalog_revision: AtomicU64,
    /// Search index for the current snapshot, rebuilt lazily when the
    /// snapshot changes. See [`ToolRouter::search_index_for`].
    search_index: std::sync::Mutex<Option<Arc<ToolSearchIndex>>>,
    config: RouterConfig,
    protocol_notification_tx: broadcast::Sender<ProtocolNotification>,
    /// Separate channel for logging notifications to prevent log volume
    /// from causing Lagged errors that drop Progress/Cancelled delivery.
    logging_tx: broadcast::Sender<ProtocolNotification>,
    /// Per-client requested log levels. Effective level = most permissive (lowest severity).
    client_log_levels: DashMap<Arc<str>, LoggingLevel>,
    /// The effective (most permissive) log level across all connected clients.
    effective_log_level: ArcSwap<LoggingLevel>,
    active_calls: DashMap<u64, ActiveCallRecord>,
    active_call_lookup: DashMap<DownstreamCallKey, u64>,
    /// Tool calls running right now, from any transport. Shutdown waits on
    /// this so a daemon swap lets running calls finish instead of failing them.
    calls_in_flight: AtomicUsize,
    calls_settled: tokio::sync::Notify,
    upstream_request_lookup: DashMap<UpstreamRequestKey, u64>,
    upstream_progress_lookup: DashMap<UpstreamProgressKey, u64>,
    notification_refresh_in_progress: AtomicBool,
    notification_refresh_pending: AtomicBool,
    /// Reconnects a server whose session failed under a call. Weak: the
    /// runtime behind it owns this router.
    recovery: Weak<dyn Recovery>,
    artifact_store: ArtifactStore,
    /// Resource subscription registry: upstream URI → set of downstream subscribers.
    /// Owns the atomic subscribe/unsubscribe state machine — see
    /// `subscriptions::SubscriptionRegistry` for the invariants.
    resource_subscriptions: Arc<subscriptions::SubscriptionRegistry>,
    /// The client key each subscribed target subscribed under, so an update
    /// from a server that client has since been kept from is not sent to it.
    subscriber_client_keys: DashMap<NotificationTarget, String>,
    /// Cached downstream roots per client. Upstream servers see the union via `list_roots_union()`.
    client_roots: DashMap<NotificationTarget, Vec<Root>>,
    /// Per-client bridge for forwarding reverse requests (elicitation, sampling).
    downstream_bridges: DashMap<NotificationTarget, Arc<dyn DownstreamBridge>>,
    /// Session-scoped lazy loaded routed tool names, oldest first.
    lazy_working_sets: DashMap<String, VecDeque<String>>,
    /// What each client is kept from, by client key. Reloadable: the owner
    /// changes it while clients are connected. A client with no entry gets
    /// everything.
    client_access: ArcSwap<HashMap<String, ClientAccess>>,
    /// The `disabled_tools` patterns, lowercased. Reloadable like
    /// `client_access`.
    disabled_tools: ArcSwap<Vec<String>>,
    /// Runtime-owned mutable task state, not part of the router snapshot.
    /// Reached through `with_task_store`, which finishes the cleanup of the
    /// records each operation finds expired.
    task_store: Mutex<TaskStore>,
    /// One process-wide admission ledger shared by every downstream transport.
    admission_quotas: crate::admission::AdmissionQuotas,
    /// Process-wide, reloadable gate for the modern downstream lifecycle.
    /// It defaults off and is captured into each downstream call context.
    modern_downstream_enabled: AtomicBool,
    /// Change feed for `modern_downstream_enabled`, so long-lived IPC
    /// connections can push gate changes without polling.
    modern_downstream_watch: tokio::sync::watch::Sender<bool>,
    /// Coalesces overlapping full-catalog refresh requests. One pass runs at
    /// a time and requests arriving during that pass share one trailing pass,
    /// preserving their expectation of observing work started after they
    /// requested a refresh without multiplying upstream listings.
    refresh_coordinator: RefreshCoordinator,
    #[cfg(test)]
    refresh_request_count: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    refresh_pass_count: std::sync::atomic::AtomicUsize,
    /// One-time indirection for upstream-owned modern requestState. The raw
    /// upstream token remains server-side and is bound to the route instance.
    continuation_registry: continuations::ContinuationRegistry<NativeContinuation>,
    #[cfg(test)]
    continuation_insert_gate: std::sync::Mutex<Option<Arc<ContinuationInsertGate>>>,
}

#[derive(Default)]
struct RefreshCoordinator {
    state: std::sync::Mutex<RefreshCoordinatorState>,
    changed: tokio::sync::Notify,
}

#[derive(Default)]
struct RefreshCoordinatorState {
    completed_generation: u64,
    running_generation: Option<u64>,
    trailing_requested: bool,
}

struct RefreshLeaderGuard<'a> {
    coordinator: &'a RefreshCoordinator,
    generation: u64,
    armed: bool,
}

impl Drop for RefreshLeaderGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self
            .coordinator
            .state
            .lock()
            .expect("refresh coordinator mutex poisoned");
        if state.running_generation == Some(self.generation) {
            state.running_generation = None;
        }
        drop(state);
        self.coordinator.changed.notify_waiters();
    }
}

#[derive(Clone, Debug)]
pub struct DownstreamCallContext {
    pub transport: DownstreamTransport,
    pub client_id: Arc<str>,
    pub request_id: RequestId,
    pub client_type: ClientType,
    /// Which client this is, as the key its settings are stored under:
    /// `oauth:<client id>` for a verified grant, the shared key for any other
    /// remote caller, a link target or host program for a local one. `None`
    /// for a caller Plug cannot place and for Plug's own internal calls.
    pub client_key: Option<Arc<str>>,
    pub trace_id: Arc<str>,
    pub protocol_era: crate::protocol::ProtocolEra,
    pub protocol_version: Arc<str>,
    principal: Option<PrincipalId>,
    scopes: Arc<BTreeSet<String>>,
    local_trust: bool,
    pub client_metadata: Option<crate::protocol::ClientMetadata>,
    pub(crate) round_capabilities: Option<Arc<ClientCapabilities>>,
    /// OAuth client generation captured during bearer validation. Durable
    /// admission rechecks it after registering the TaskStore create guard.
    principal_lifecycle: Option<crate::downstream_oauth::PrincipalLifecycleLease>,
    /// Admitted peer metadata stays opaque to authorization and routing code.
    pub(crate) extension_envelope: Option<ExtensionEnvelope>,
    /// Cancelled when the client cancels this request, so a call that then
    /// fails is recorded as cancelled rather than as an error.
    pub(crate) cancellation: tokio_util::sync::CancellationToken,
    /// The one HTTP exchange a stateless request arrived in. Its client id
    /// names a whole principal, which several callers may share, so this is
    /// what keeps their calls, and the notices about them, apart.
    pub(crate) exchange: Option<u64>,
    /// Legacy POST progress is scoped independently from the session's
    /// cancellation, list notifications and reverse-request routing.
    pub(crate) progress_exchange: Option<u64>,
    pub(crate) selected_server: Option<Arc<str>>,
}

impl DownstreamCallContext {
    fn new(
        transport: DownstreamTransport,
        client_id: Arc<str>,
        request_id: RequestId,
        client_type: ClientType,
        principal: Option<PrincipalId>,
        local_trust: bool,
    ) -> Self {
        Self {
            transport,
            client_id,
            request_id,
            client_type,
            client_key: None,
            trace_id: Arc::from(new_trace_id()),
            protocol_era: crate::protocol::ProtocolEra::Legacy,
            protocol_version: Arc::from(crate::protocol::SUPPORTED_PROTOCOL_VERSION),
            principal,
            scopes: Arc::new(BTreeSet::new()),
            local_trust,
            client_metadata: None,
            round_capabilities: None,
            principal_lifecycle: None,
            extension_envelope: None,
            cancellation: tokio_util::sync::CancellationToken::new(),
            exchange: None,
            progress_exchange: None,
            selected_server: None,
        }
    }

    /// A `plug connect` session. Local by construction, so trusted; see
    /// [`crate::downstream_identity::ipc_principal`] for who it is.
    pub fn ipc(
        session_id: impl Into<Arc<str>>,
        request_id: RequestId,
        client_type: ClientType,
        registry_client_id: Option<&str>,
    ) -> Self {
        let session_id = session_id.into();
        let principal = crate::downstream_identity::ipc_principal(&session_id, registry_client_id);
        Self::new(
            DownstreamTransport::Ipc,
            session_id,
            request_id,
            client_type,
            Some(principal),
            true,
        )
    }

    /// HTTP is the only internet-reachable transport, so its contexts start
    /// untrusted and an adapter opts in — `with_authorization` for a bearer
    /// principal, `with_local_principal` for a loopback listener that requires
    /// no auth. An adapter that forgets to say which it is gets a context
    /// that can do nothing, rather than one that can do everything.
    pub fn http(
        client_id: impl Into<Arc<str>>,
        request_id: RequestId,
        client_type: ClientType,
    ) -> Self {
        Self::new(
            DownstreamTransport::Http,
            client_id.into(),
            request_id,
            client_type,
            None,
            false,
        )
    }

    pub fn with_trace_id(mut self, trace_id: impl Into<Arc<str>>) -> Self {
        self.trace_id = trace_id.into();
        self
    }

    pub fn principal(&self) -> Option<&PrincipalId> {
        self.principal.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn has_principal_lifecycle(&self) -> bool {
        self.principal_lifecycle.is_some()
    }

    pub fn with_authorization(
        mut self,
        principal: PrincipalId,
        scopes: impl IntoIterator<Item = String>,
    ) -> Self {
        self.principal = Some(principal);
        self.scopes = Arc::new(scopes.into_iter().collect());
        self.local_trust = false;
        self
    }

    pub fn with_client_key(mut self, client_key: Option<impl Into<Arc<str>>>) -> Self {
        self.client_key = client_key.map(Into::into);
        self
    }

    pub fn with_local_principal(mut self, principal: PrincipalId) -> Self {
        self.principal = Some(principal);
        self.local_trust = true;
        self
    }

    pub fn with_principal_lifecycle(
        mut self,
        lifecycle: crate::downstream_oauth::PrincipalLifecycleLease,
    ) -> Self {
        self.principal_lifecycle = Some(lifecycle);
        self
    }

    pub(crate) fn with_extension_envelope(mut self, envelope: ExtensionEnvelope) -> Self {
        self.extension_envelope = Some(envelope);
        self
    }

    pub fn with_client_metadata(
        mut self,
        name: impl Into<Arc<str>>,
        version: impl Into<Arc<str>>,
    ) -> Self {
        self.client_metadata = Some(crate::protocol::ClientMetadata {
            name: name.into(),
            version: version.into(),
        });
        self
    }

    pub fn with_protocol(
        mut self,
        era: crate::protocol::ProtocolEra,
        version: impl Into<Arc<str>>,
    ) -> Self {
        self.protocol_era = era;
        self.protocol_version = version.into();
        self
    }

    pub(crate) fn in_exchange(mut self, exchange: u64) -> Self {
        self.exchange = Some(exchange);
        self
    }

    pub fn policy_decision(
        &self,
        family: crate::admission::MethodFamily,
    ) -> crate::admission::PolicyDecision {
        self.decide(family, false)
    }

    /// `bridge_implemented` is true only where Plug itself completes a
    /// multi-round tool call, the one bridge that exists.
    fn decide(
        &self,
        family: crate::admission::MethodFamily,
        bridge_implemented: bool,
    ) -> crate::admission::PolicyDecision {
        crate::admission::decide_method(
            &crate::admission::CapabilityPolicyInput {
                principal: self.principal.as_ref(),
                scopes: self.scopes.as_ref(),
                local_trust: self.local_trust,
                bridge_implemented,
            },
            family,
        )
    }

    fn admit(&self, decision: crate::admission::PolicyDecision) -> Result<(), rmcp::ErrorData> {
        match decision {
            crate::admission::PolicyDecision::Allow => Ok(()),
            crate::admission::PolicyDecision::Deny(outcome) => {
                Err(outcome.into_error(self.protocol_era))
            }
        }
    }

    pub fn authorize(&self, family: crate::admission::MethodFamily) -> Result<(), rmcp::ErrorData> {
        self.admit(self.decide(family, false))
    }

    /// A client may speak modern MCP with a grant limited to ordinary tools.
    /// Never advertise interactive input on behalf of such a caller.
    fn single_round_tools(&self) -> bool {
        self.protocol_era == crate::protocol::ProtocolEra::Legacy
            || !self
                .decide(crate::admission::MethodFamily::Continuations, true)
                .is_allowed()
    }

    fn authorize_continuation(&self) -> Result<(), rmcp::ErrorData> {
        self.admit(self.decide(crate::admission::MethodFamily::Continuations, true))
    }

    pub(crate) fn ensure_principal_lifecycle_active(&self) -> Result<(), rmcp::ErrorData> {
        if self
            .principal_lifecycle
            .as_ref()
            .is_some_and(|lifecycle| !lifecycle.is_active())
        {
            Err(crate::protocol::ProtocolOutcome::AuthorizationRequired
                .into_error(self.protocol_era))
        } else {
            Ok(())
        }
    }

    pub(crate) fn progress_target(&self) -> NotificationTarget {
        match self.progress_exchange {
            Some(id) => self
                .transport
                .notification_target(&Arc::from(format!("{}#{id}", self.client_id))),
            None => self.notification_target(),
        }
    }

    pub fn notification_target(&self) -> NotificationTarget {
        match self.exchange {
            Some(exchange) => self
                .transport
                .notification_target(&Arc::from(format!("{}#{exchange}", self.client_id))),
            None => self.transport.notification_target(&self.client_id),
        }
    }
}

/// Correlates a call's ToolCallStarted and ToolCallCompleted events.
static NEXT_CALL_ID: AtomicU64 = AtomicU64::new(1);

fn next_call_id() -> u64 {
    NEXT_CALL_ID.fetch_add(1, Ordering::Relaxed)
}

static NEXT_TRACE_ID: AtomicU64 = AtomicU64::new(1);

/// Generate an OpenTelemetry/W3C-compatible 16-byte trace id as 32 lowercase hex chars.
pub fn new_trace_id() -> String {
    let id = NEXT_TRACE_ID.fetch_add(1, Ordering::Relaxed);
    format!("0000000000000000{id:016x}")
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct DownstreamCallKey {
    transport: DownstreamTransport,
    client_id: Arc<str>,
    request_id: RequestId,
    exchange: Option<u64>,
}

impl From<&DownstreamCallContext> for DownstreamCallKey {
    fn from(value: &DownstreamCallContext) -> Self {
        Self {
            transport: value.transport,
            client_id: Arc::clone(&value.client_id),
            request_id: value.request_id.clone(),
            exchange: value.exchange,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct UpstreamRequestKey {
    server_id: String,
    request_id: RequestId,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct UpstreamProgressKey {
    server_id: String,
    progress_token: ProgressToken,
}

#[derive(Clone, Debug)]
struct ActiveCallRecord {
    downstream: DownstreamCallContext,
    upstream_server_id: String,
    upstream_request_id: Option<RequestId>,
    downstream_progress_token: Option<ProgressToken>,
    upstream_progress_token: Option<ProgressToken>,
    pending_cancel_reason: Option<Option<String>>,
}

/// Who waits for a tool call's answer.
#[derive(Clone, Debug)]
enum CallKind {
    /// The downstream request that named the tool.
    Direct,
    /// `plug__invoke_tool`'s target, which a lazy session may call before
    /// loading it.
    Invoked,
    /// The task with this id. Its record holds the upstream request, so a
    /// cancel or a teardown reaches the call.
    Task(String),
    /// A legacy task-wrapped call to a server that runs tasks itself. Its
    /// answer is the task the server created.
    CreateTask,
}

impl CallKind {
    fn is_task(&self) -> bool {
        matches!(self, Self::Task(_))
    }

    fn task_id(&self) -> Option<&str> {
        match self {
            Self::Task(task_id) => Some(task_id),
            Self::Direct | Self::Invoked | Self::CreateTask => None,
        }
    }

    /// Whether a downstream cancel of the request reaches this call. A
    /// task's request was answered when the task was created. A task create
    /// is left to finish, so the task it makes is recorded or cancelled.
    fn downstream_cancels(&self) -> bool {
        matches!(self, Self::Direct | Self::Invoked)
    }
}

#[derive(Clone)]
struct ToolRoundInput {
    arguments: Option<serde_json::Map<String, serde_json::Value>>,
    input_responses: Option<InputResponses>,
    request_state: Option<String>,
    expected_route: Option<RouteIdentity>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RouteIdentity {
    server_id: String,
    original_name: String,
    route_generation: u64,
    upstream_generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MaterialToolRoute {
    server_id: String,
    original_name: String,
    upstream_generation: Option<u64>,
}

struct NativeRound {
    binding: Option<continuations::ContinuationBinding>,
    reservation: Option<continuations::ContinuationReservation>,
    route: RouteIdentity,
    round: usize,
    chain_expires_at: std::time::Instant,
}

struct NativeContinuation {
    upstream_request_state: Option<String>,
    input_requests: InputRequests,
    route: RouteIdentity,
    upstream: Arc<crate::server::UpstreamServer>,
    round: usize,
    chain_expires_at: std::time::Instant,
}

#[cfg(test)]
pub(crate) struct ContinuationInsertGate {
    pub entered: Arc<std::sync::Barrier>,
    pub release: Arc<std::sync::Barrier>,
}

/// A request an upstream server makes of the downstream client, which Plug
/// relays through the client's [`DownstreamBridge`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReverseRequest {
    Elicitation,
    Sampling,
}

impl ReverseRequest {
    /// Refuse a request the client did not declare at `initialize`.
    pub fn check_declared(self, capabilities: Option<&ClientCapabilities>) -> Result<(), McpError> {
        let (declared, name) = match self {
            Self::Elicitation => (
                capabilities.is_some_and(|c| c.elicitation.is_some()),
                "elicitation",
            ),
            Self::Sampling => (
                capabilities.is_some_and(|c| c.sampling.is_some()),
                "sampling",
            ),
        };
        if declared {
            Ok(())
        } else {
            Err(McpError::internal_error(
                format!("client does not support {name}"),
                None,
            ))
        }
    }
}

/// Abstraction for forwarding reverse requests (elicitation, sampling) to a downstream client.
///
/// Each transport implements this trait differently:
/// - HTTP: sends JSON-RPC request via SSE, awaits POST response via oneshot channel
/// - daemon IPC: sends `IpcClientRequest` to the proxy over Unix socket
pub trait DownstreamBridge: Send + Sync {
    fn create_elicitation(
        &self,
        request: ElicitRequestParams,
    ) -> Pin<Box<dyn Future<Output = Result<ElicitResult, McpError>> + Send + '_>>;

    fn create_message(
        &self,
        request: CreateMessageRequestParams,
    ) -> Pin<Box<dyn Future<Output = Result<CreateMessageResult, McpError>> + Send + '_>>;
}

impl ToolRouter {
    /// A router over `server_manager` that spawns its background work on
    /// `tracker` and reconnects failed sessions through `recovery`.
    pub(crate) fn with_runtime(
        server_manager: Arc<ServerManager>,
        config: RouterConfig,
        tracker: tokio_util::task::TaskTracker,
        recovery: Weak<dyn Recovery>,
    ) -> Self {
        Self::build(
            server_manager,
            config,
            crate::admission::AdmissionQuotas::new(Default::default()),
            tracker,
            recovery,
        )
    }

    /// A router with no runtime behind it: nothing reconnects its servers.
    #[cfg(test)]
    pub(crate) fn new(server_manager: Arc<ServerManager>, config: RouterConfig) -> Self {
        Self::new_with_quotas(
            server_manager,
            config,
            crate::admission::AdmissionQuotas::new(Default::default()),
        )
    }

    /// Changes whenever the merged tool catalog could look different to a
    /// reader. It starts at a random number, so a reader still holding a
    /// revision from an earlier daemon never takes this one for it.
    pub fn catalog_revision(&self) -> u64 {
        self.catalog_revision.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn new_with_quotas(
        server_manager: Arc<ServerManager>,
        config: RouterConfig,
        admission_quotas: crate::admission::AdmissionQuotas,
    ) -> Self {
        Self::build(
            server_manager,
            config,
            admission_quotas,
            tokio_util::task::TaskTracker::new(),
            crate::health::no_recovery(),
        )
    }

    fn build(
        server_manager: Arc<ServerManager>,
        config: RouterConfig,
        admission_quotas: crate::admission::AdmissionQuotas,
        tracker: tokio_util::task::TaskTracker,
        recovery: Weak<dyn Recovery>,
    ) -> Self {
        let (protocol_notification_tx, _) = broadcast::channel(128);
        let (logging_tx, _) = broadcast::channel(512);
        let cache = Arc::new(ArcSwap::from_pointee(RouterSnapshot::default()));
        let resource_subscriptions = subscriptions::SubscriptionRegistry::new(tracker);
        // Drains resolve an entry's recorded owning server to a live handle
        // at drain time — never trusting a handle resolved earlier from the
        // route cache, which can point at the wrong server on either side
        // of a refresh_tools snapshot publish.
        {
            let server_manager = Arc::clone(&server_manager);
            resource_subscriptions.set_owner_resolver(Arc::new(move |server_id: &str| {
                server_manager
                    .get_upstream(server_id)
                    .map(subscriptions::as_upstream_ops)
            }));
        }
        // Post-confirm heal: a subscribe transition can confirm against an
        // owner the published snapshot no longer routes the URI to (the
        // publish landed mid-transition, and that pass classified before
        // the entry existed). The registry invokes this hook from the
        // detached transition task, so the heal fires even when the
        // downstream caller's request future was cancelled. The hook body
        // only spawns: the rebind acquires the same per-URI transition lock
        // the confirming transition still holds, so it must never run
        // inline here.
        {
            let server_manager = Arc::clone(&server_manager);
            let cache = Arc::clone(&cache);
            // The registry stores this hook, so it must capture the registry
            // weakly. A strong capture forms registry -> hook -> registry and
            // retains the router's subscription/cache/server graph forever.
            let registry = Arc::downgrade(&resource_subscriptions);
            resource_subscriptions.set_post_confirm_hook(Arc::new(
                move |uri: String, confirmed_owner: String| {
                    let server_manager = Arc::clone(&server_manager);
                    let cache = Arc::clone(&cache);
                    let Some(registry) = registry.upgrade() else {
                        return;
                    };
                    tokio::spawn(async move {
                        let published_route =
                            completion::resolve_resource_route(&cache.load().resource_routes, &uri);
                        let Some(new_server_id) = published_route else {
                            // Route vanished entirely: the next refresh's
                            // prune plus the recorded owner drain it.
                            return;
                        };
                        if new_server_id == confirmed_owner {
                            return;
                        }
                        tracing::debug!(
                            uri = %uri,
                            old_server = %confirmed_owner,
                            new_server = %new_server_id,
                            "subscribe confirmed against stale owner; rebinding to current owner"
                        );
                        if let Err(error) = Self::rebind_subscription_route_with(
                            &server_manager,
                            &registry,
                            &uri,
                            &confirmed_owner,
                            &new_server_id,
                        )
                        .await
                        {
                            tracing::warn!(
                                uri = %uri,
                                error = %error,
                                "post-confirm subscription heal failed to rebind"
                            );
                        }
                    });
                },
            ));
        }
        let continuation_registry =
            continuations::ContinuationRegistry::new(admission_quotas.clone(), MRTR_CHAIN_TTL);
        Self {
            server_manager,
            activity_store: crate::activity::ActivityStore::default(),
            cache,
            published_tool_routes: std::sync::Mutex::new(HashMap::new()),
            catalog_revision: AtomicU64::new(rand::random()),
            search_index: std::sync::Mutex::new(None),
            config,
            protocol_notification_tx,
            logging_tx,
            client_log_levels: DashMap::new(),
            effective_log_level: ArcSwap::from_pointee(LoggingLevel::Warning),
            active_calls: DashMap::new(),
            active_call_lookup: DashMap::new(),
            calls_in_flight: AtomicUsize::new(0),
            calls_settled: tokio::sync::Notify::new(),
            upstream_request_lookup: DashMap::new(),
            upstream_progress_lookup: DashMap::new(),
            notification_refresh_in_progress: AtomicBool::new(false),
            notification_refresh_pending: AtomicBool::new(false),
            recovery,
            artifact_store: ArtifactStore::new(),
            resource_subscriptions,
            subscriber_client_keys: DashMap::new(),
            client_roots: DashMap::new(),
            downstream_bridges: DashMap::new(),
            lazy_working_sets: DashMap::new(),
            client_access: ArcSwap::from_pointee(HashMap::new()),
            disabled_tools: ArcSwap::from_pointee(Vec::new()),
            task_store: Mutex::new(TaskStore::new()),
            admission_quotas,
            modern_downstream_enabled: AtomicBool::new(false),
            modern_downstream_watch: tokio::sync::watch::Sender::new(false),
            refresh_coordinator: RefreshCoordinator::default(),
            #[cfg(test)]
            refresh_request_count: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            refresh_pass_count: std::sync::atomic::AtomicUsize::new(0),
            continuation_registry,
            #[cfg(test)]
            continuation_insert_gate: std::sync::Mutex::new(None),
        }
    }

    pub fn record_activity(&self, event: crate::activity::ActivityEvent) {
        self.activity_store.record(event);
    }

    pub fn activity_snapshot(
        &self,
        filter: &crate::activity::ActivityFilter,
    ) -> Vec<crate::activity::ActivityEvent> {
        self.activity_store.snapshot(filter)
    }

    pub fn subscribe_notifications(&self) -> broadcast::Receiver<ProtocolNotification> {
        self.protocol_notification_tx.subscribe()
    }

    pub fn publish_protocol_notification(&self, notification: ProtocolNotification) {
        let _ = self.protocol_notification_tx.send(notification);
    }

    /// Take the settings a reload changes on a running router. Returns
    /// whether the tool catalog must be rebuilt, with `refresh_tools`, for
    /// them to show.
    pub(crate) fn apply_config(&self, config: &crate::config::Config) -> bool {
        self.set_modern_downstream_enabled(config.http.modern_downstream_enabled);
        self.set_client_access(&config.clients);
        self.set_disabled_tools(&config.disabled_tools)
    }

    /// Take the owner's per-client blocks. Clients are told their tool list
    /// changed only when a block did, so a rename costs them nothing.
    pub fn set_client_access(
        &self,
        clients: &std::collections::BTreeMap<String, crate::config::ClientSettings>,
    ) {
        let next: HashMap<String, ClientAccess> = clients
            .iter()
            .filter(|(_, settings)| {
                !settings.blocked_servers.is_empty()
                    || !settings.blocked_tools.is_empty()
                    || settings.has_allow_list()
            })
            .map(|(key, settings)| {
                (
                    key.clone(),
                    ClientAccess {
                        only_allowed: settings.has_allow_list(),
                        allowed_servers: settings.allowed_servers.iter().cloned().collect(),
                        allowed_tools: settings
                            .allowed_tools
                            .iter()
                            .map(|allowed| {
                                (allowed.server.clone(), allowed.tool.to_ascii_lowercase())
                            })
                            .collect(),
                        blocked_servers: settings.blocked_servers.iter().cloned().collect(),
                        blocked_tools: settings
                            .blocked_tools
                            .iter()
                            .filter_map(|block| match block {
                                crate::config::ToolBlock::Of { server, tool } => {
                                    Some((server.clone(), tool.to_ascii_lowercase()))
                                }
                                crate::config::ToolBlock::Named(_) => None,
                            })
                            .collect(),
                        named_tools: settings
                            .blocked_tools
                            .iter()
                            .filter_map(|block| match block {
                                crate::config::ToolBlock::Named(name) => {
                                    Some(name.to_ascii_lowercase())
                                }
                                crate::config::ToolBlock::Of { .. } => None,
                            })
                            .collect(),
                    },
                )
            })
            .collect();
        let current = self.client_access.load_full();
        if *current == next {
            return;
        }
        // A tool block touches the tool list only; a server going in or out
        // of reach also moves that server's resources and prompts.
        let server_blocks = |table: &HashMap<String, ClientAccess>| {
            table
                .iter()
                .filter(|(_, access)| access.keeps_from_a_server())
                .map(|(key, access)| (key.clone(), access.servers_in_reach()))
                .collect::<HashMap<_, _>>()
        };
        let servers_changed = server_blocks(&current) != server_blocks(&next);
        self.client_access.store(Arc::new(next));
        self.publish_lists_changed(ListsChanged {
            tools: true,
            resources: servers_changed,
            prompts: servers_changed,
        });
    }

    /// Take the owner's `disabled_tools`. Returns whether they changed; the
    /// catalog they filter changes at the next `refresh_tools`.
    fn set_disabled_tools(&self, patterns: &[String]) -> bool {
        let next: Vec<String> = patterns
            .iter()
            .map(|pattern| pattern.to_ascii_lowercase())
            .collect();
        if **self.disabled_tools.load() == next {
            return false;
        }
        self.disabled_tools.store(Arc::new(next));
        true
    }

    /// Whether the client behind `client_key` is kept from any server, so the
    /// lists it is served need filtering at all.
    pub fn client_is_kept_from_a_server(&self, client_key: Option<&str>) -> bool {
        client_key.is_some_and(|key| {
            self.client_access
                .load()
                .get(key)
                .is_some_and(ClientAccess::keeps_from_a_server)
        })
    }

    pub(crate) fn visible_input_schema(
        &self,
        key: Option<&str>,
        name: &str,
    ) -> Option<Arc<serde_json::Map<String, serde_json::Value>>> {
        let snapshot = self.cache.load();
        let (server, own) = snapshot.resolve_route(name)?;
        let listed = snapshot.tool_by_name(name).or_else(|| {
            snapshot.tools_all.iter().find(|tool| {
                snapshot
                    .routes
                    .get(tool.name.as_ref())
                    .is_some_and(|(s, n)| s == server && n == own)
            })
        })?;
        if key.is_some_and(|key| {
            self.client_access.load_full().get(key).is_some_and(|a| {
                !a.permits_tool(&snapshot, &listed.name, &self.config.prefix_delimiter)
            })
        }) {
            return None;
        }
        Some(listed.input_schema.clone())
    }

    /// Whether the client behind `client_key` may see and call `tool_name`.
    /// A request with no key is Plug's own and is never blocked.
    pub fn client_may_use_tool(&self, client_key: Option<&str>, tool_name: &str) -> bool {
        let Some(client_key) = client_key else {
            return true;
        };
        let access = self.client_access.load();
        let Some(access) = access.get(client_key) else {
            return true;
        };
        access.permits_tool(&self.cache.load(), tool_name, &self.config.prefix_delimiter)
    }

    /// The server and the server's own name behind `listed`, a name a call
    /// to the tool may use. Plug's own tools have neither.
    pub fn tool_behind(&self, listed: &str) -> Option<(String, String)> {
        self.cache
            .load()
            .resolve_route(listed)
            .filter(|(server, _)| server != crate::tool_naming::INTERNAL_SERVER_ID)
            .cloned()
    }

    /// The name Plug lists `tool` on `server` under, when it lists it.
    pub fn listed_name(&self, server: &str, tool: &str) -> Option<String> {
        let snapshot = self.cache.load();
        snapshot
            .tools_by_server
            .get(server)?
            .iter()
            .find_map(|&index| {
                let name = snapshot.tools_all[index].name.as_ref();
                let (_, original) = snapshot.routes.get(name)?;
                (original == tool).then(|| name.to_owned())
            })
    }

    /// Whether the client behind `client_key` may read a result produced
    /// earlier by `tool` on `server`, listed then as `listed`. Asked of what
    /// was recorded with the result, not of today's tool list: the tool may
    /// have been renamed or its server removed since, and the block still
    /// holds. A result of unknown origin is kept from any client with a
    /// block, and one whose tool was not recorded from any client with a
    /// block on a tool of that server.
    pub fn client_may_read_result_of(
        &self,
        client_key: Option<&str>,
        server: Option<&str>,
        tool: Option<&str>,
        listed: &str,
    ) -> bool {
        let Some(client_key) = client_key else {
            return true;
        };
        let access = self.client_access.load();
        let Some(access) = access.get(client_key) else {
            return true;
        };
        if !access.blocks_any_tool() && !access.keeps_from_a_server() {
            return true;
        }
        let Some(server) = server else {
            return false;
        };
        !access.keeps_from(server, tool, listed, &self.config.prefix_delimiter)
    }

    /// Whether the client behind `client_key` may be sent what a watch of
    /// `tool` on `server` sees: it is kept from neither. An event carries
    /// the tool's result, so a block on the tool covers it.
    pub fn client_may_watch(&self, client_key: Option<&str>, server: &str, tool: &str) -> bool {
        self.client_may_use_server(client_key, server)
            && match self.watched_tool(server, tool) {
                Some((name, _)) => self.client_may_use_tool(client_key, &name),
                // Not listed now, so asked the way a kept result is, under
                // the name Plug would list it by.
                None => {
                    let listed = crate::tool_naming::build_wire_name(
                        &crate::tool_naming::format_server_prefix(server),
                        &crate::tool_naming::sanitize_tool_name(tool),
                        &self.config.prefix_delimiter,
                    );
                    self.client_may_read_result_of(client_key, Some(server), Some(tool), &listed)
                }
            }
    }

    /// Whether the client behind `client_key` may see `server_id` at all.
    pub fn client_may_use_server(&self, client_key: Option<&str>, server_id: &str) -> bool {
        let Some(client_key) = client_key else {
            return true;
        };
        self.client_access
            .load()
            .get(client_key)
            .is_none_or(|access| !access.keeps_from_server(server_id))
    }

    /// Whether the client behind `client_key` gets what `server_id` has
    /// besides tools: its resources and prompts. A list that names single
    /// tools of a server gives those tools and nothing else of it.
    pub fn client_may_use_all_of_server(&self, client_key: Option<&str>, server_id: &str) -> bool {
        let Some(client_key) = client_key else {
            return true;
        };
        self.client_access
            .load()
            .get(client_key)
            .is_none_or(|access| {
                !access.keeps_from_server(server_id)
                    && (!access.has_allow_list() || access.allowed_servers.contains(server_id))
            })
    }

    /// Whether the client behind `client_key` may be sent `notification`, by
    /// the rules as they stand now. Asked at every delivery on every path,
    /// so a block added while a client is connected applies to the next
    /// message. Word about a server's sign-in names the server and goes by
    /// that server's block. A log line does not say which server wrote it,
    /// so a client kept from any server gets none.
    pub fn client_may_be_told(
        &self,
        client_key: Option<&str>,
        notification: &crate::notifications::ProtocolNotification,
    ) -> bool {
        use crate::notifications::ProtocolNotification;
        match notification {
            ProtocolNotification::AuthStateChanged { server_id, .. }
            | ProtocolNotification::TokenRefreshExchanged { server_id } => {
                self.client_may_use_server(client_key, server_id)
            }
            ProtocolNotification::LoggingMessage { .. } => {
                !self.client_is_kept_from_a_server(client_key)
            }
            _ => true,
        }
    }

    fn ensure_client_may_use_tool(
        &self,
        downstream: Option<&DownstreamCallContext>,
        tool_name: &str,
    ) -> Result<(), McpError> {
        let client_key = downstream.and_then(|context| context.client_key.as_deref());
        if self.client_may_use_tool(client_key, tool_name) {
            return Ok(());
        }
        // The same answer a tool that does not exist gets: a blocked client
        // learns nothing about what it is kept from.
        Err(McpError::from(ProtocolError::ToolNotFound {
            tool_name: tool_name.to_string(),
        }))
    }

    pub fn set_modern_downstream_enabled(&self, enabled: bool) {
        self.modern_downstream_enabled
            .store(enabled, Ordering::Release);
        self.modern_downstream_watch.send_if_modified(|current| {
            let changed = *current != enabled;
            *current = enabled;
            changed
        });
        if !enabled {
            self.continuation_registry.clear();
        }
    }

    pub fn modern_downstream_enabled(&self) -> bool {
        self.modern_downstream_enabled.load(Ordering::Acquire)
    }

    /// Subscribe to changes of the modern downstream gate.
    pub fn watch_modern_downstream(&self) -> tokio::sync::watch::Receiver<bool> {
        self.modern_downstream_watch.subscribe()
    }

    pub fn clear_continuations(&self) {
        self.continuation_registry.clear();
    }

    pub(crate) fn revoke_continuations_for_principal(&self, principal: &PrincipalId) {
        self.continuation_registry.revoke_principal(principal);
    }

    #[cfg(test)]
    pub(crate) fn set_continuation_insert_gate(&self, gate: Option<Arc<ContinuationInsertGate>>) {
        *self
            .continuation_insert_gate
            .lock()
            .expect("continuation insert gate mutex poisoned") = gate;
    }

    /// The server behind `tool_name` and the era its connected upstream
    /// speaks. `None` for a tool with no route; an era of `None` for an
    /// upstream that is not connected.
    fn tool_upstream_era(
        &self,
        tool_name: &str,
    ) -> Option<(String, Option<crate::protocol::ProtocolEra>)> {
        let server_id = self
            .cache
            .load()
            .resolve_route(tool_name)
            .map(|(server_id, _)| server_id.clone())?;
        let era = self
            .server_manager
            .get_upstream(&server_id)
            .map(|upstream| upstream.protocol_era);
        Some((server_id, era))
    }

    /// Whether a task can carry a call to `tool_name`'s upstream as it is
    /// connected now.
    pub(crate) fn task_can_carry_tool(&self, tool_name: &str) -> bool {
        task_can_carry(self.tool_upstream_era(tool_name).and_then(|(_, era)| era))
    }

    /// Fail-closed MRTR admission before a tools/call can reach an upstream.
    /// Mixed-era ownership transfer and task input are intentionally dormant
    /// until their parked-call coordinators exist; native modern rounds may
    /// pass through without Plug retaining continuation state.
    pub fn ensure_tool_round_supported(
        &self,
        tool_name: &str,
        downstream: &DownstreamCallContext,
        has_continuation: bool,
        task_requested: bool,
    ) -> Result<(), McpError> {
        if task_requested
            && downstream.protocol_era == crate::protocol::ProtocolEra::Legacy
            && has_continuation
        {
            return Err(crate::protocol::ProtocolOutcome::UnsupportedBridge
                .into_error(downstream.protocol_era));
        }
        self.ensure_client_may_use_tool(Some(downstream), tool_name)?;
        if PlugTool::named(tool_name).is_some() {
            if has_continuation {
                return Err(crate::protocol::ProtocolOutcome::UnsupportedBridge
                    .into_error(downstream.protocol_era));
            }
            return Ok(());
        }
        let Some((server_id, upstream_era)) = self.tool_upstream_era(tool_name) else {
            return Err(McpError::from(ProtocolError::ToolNotFound {
                tool_name: tool_name.to_string(),
            }));
        };
        let Some(upstream_era) = upstream_era else {
            // The task owns its later upstream-unavailable result. Synchronous
            // calls still fail in the router before any upstream effect.
            if task_requested && task_can_carry(None) {
                return Ok(());
            }
            return Err(McpError::from(ProtocolError::ServerUnavailable {
                server_id,
            }));
        };

        if upstream_era == crate::protocol::ProtocolEra::Modern && has_continuation {
            downstream.authorize_continuation()?;
        }

        if !mrtr_pair_supported(
            downstream.protocol_era,
            upstream_era,
            has_continuation,
            task_requested,
        ) {
            return Err(crate::protocol::ProtocolOutcome::UnsupportedBridge
                .into_error(downstream.protocol_era));
        }
        Ok(())
    }

    fn tool_route_identity(&self, tool_name: &str) -> Result<(RouteIdentity, u64), McpError> {
        let (resolved, global_generation) = self
            .continuation_registry
            .capture_with_global_generation(|| -> Result<_, McpError> {
                let cache = self.cache.load_full();
                let (server_id, original_name) =
                    cache.resolve_route(tool_name).cloned().ok_or_else(|| {
                        McpError::from(ProtocolError::ToolNotFound {
                            tool_name: tool_name.to_string(),
                        })
                    })?;
                let upstream = self
                    .server_manager
                    .get_upstream(&server_id)
                    .ok_or_else(|| {
                        McpError::from(ProtocolError::ServerUnavailable {
                            server_id: server_id.clone(),
                        })
                    })?;
                Ok((server_id, original_name, upstream.generation()))
            });
        let (server_id, original_name, upstream_generation) = resolved?;
        Ok((
            RouteIdentity {
                server_id,
                original_name,
                route_generation: global_generation,
                upstream_generation,
            },
            global_generation,
        ))
    }

    /// Publish `snapshot`, built [`RouterSnapshot::with_indexes`].
    fn publish_route_snapshot(&self, snapshot: Arc<RouterSnapshot>) {
        let material_routes = snapshot
            .routes
            .iter()
            .map(|(name, (server_id, original_name))| {
                let upstream_generation = self
                    .server_manager
                    .get_upstream(server_id)
                    .map(|upstream| upstream.generation());
                (
                    name.clone(),
                    MaterialToolRoute {
                        server_id: server_id.clone(),
                        original_name: original_name.clone(),
                        upstream_generation,
                    },
                )
            })
            .collect::<HashMap<_, _>>();
        let mut published = self
            .published_tool_routes
            .lock()
            .expect("published route mutex poisoned");
        let invalidate = *published != material_routes;
        let mut changed = ListsChanged::default();
        self.continuation_registry
            .publish_with_invalidation(invalidate, || {
                *published = material_routes;
                changed = snapshot.lists_changed_since(&self.cache.load());
                self.cache.store(snapshot);
                self.catalog_revision.fetch_add(1, Ordering::Relaxed);
            });
        drop(published);
        // The one place clients hear their lists changed, whatever changed
        // them: an upstream's own notice, a reload, a server going down or
        // coming back, or a server needing sign-in.
        self.publish_lists_changed(changed);
    }

    fn publish_lists_changed(&self, changed: ListsChanged) {
        for notification in changed.notifications() {
            self.publish_protocol_notification(notification);
        }
    }

    /// Reserve one process-wide modern request slot before adapter code can
    /// trigger routing, durable state, or upstream effects. Anonymous local
    /// transports receive a stable process-scoped quota identity; durable
    /// method policy still independently requires an authenticated principal.
    pub fn admit_modern_request(
        &self,
        context: &DownstreamCallContext,
    ) -> Result<crate::admission::QuotaLease, McpError> {
        let principal = context.principal.clone().unwrap_or_else(|| {
            crate::downstream_identity::quota_principal_for_anonymous(context.client_id.as_ref())
        });
        self.admission_quotas
            .try_acquire(
                &principal,
                crate::admission::QuotaResource::ConcurrentModernRequests,
                1,
            )
            .map_err(|outcome| outcome.into_error(context.protocol_era))
    }

    // ── Logging channel ──────────────────────────────────────────────────

    pub fn subscribe_logging(&self) -> broadcast::Receiver<ProtocolNotification> {
        self.logging_tx.subscribe()
    }

    pub fn prune_artifacts(&self) {
        self.artifact_store.prune();
    }

    /// Map LoggingLevel to numeric severity (Debug=0 .. Emergency=7).
    pub fn level_severity(level: LoggingLevel) -> u8 {
        match level {
            LoggingLevel::Debug => 0,
            LoggingLevel::Info => 1,
            LoggingLevel::Notice => 2,
            LoggingLevel::Warning => 3,
            LoggingLevel::Error => 4,
            LoggingLevel::Critical => 5,
            LoggingLevel::Alert => 6,
            LoggingLevel::Emergency => 7,
        }
    }

    /// Route a logging message from an upstream server to all downstream clients.
    /// Filters by current effective log level and prefixes logger with server_id.
    pub fn route_upstream_logging_message(
        &self,
        server_id: &str,
        mut params: LoggingMessageNotificationParam,
    ) {
        let effective = **self.effective_log_level.load();
        if Self::level_severity(params.level) < Self::level_severity(effective) {
            return;
        }

        let original_logger = params.logger.as_deref().unwrap_or("default");
        params.logger = Some(format!("{server_id}:{original_logger}"));

        let _ = self
            .logging_tx
            .send(ProtocolNotification::LoggingMessage { params });
    }

    pub fn log_level(&self) -> LoggingLevel {
        **self.effective_log_level.load()
    }

    /// Set a client's requested log level and recalculate the effective level.
    pub fn set_client_log_level(&self, client_id: &str, level: LoggingLevel) {
        self.client_log_levels.insert(Arc::from(client_id), level);
        self.recalculate_effective_level();
    }

    /// Remove a client's log level (on disconnect) and recalculate.
    pub(crate) fn remove_client_log_level(&self, client_id: &str) {
        self.client_log_levels.remove(client_id);
        self.recalculate_effective_level();
    }

    pub(crate) fn clear_lazy_session(&self, session_key: &str) {
        self.lazy_working_sets.remove(session_key);
    }

    /// Recalculate effective level as the most permissive (lowest severity) across all clients.
    /// Defaults to Warning when no clients have set a level.
    fn recalculate_effective_level(&self) {
        let effective = self
            .client_log_levels
            .iter()
            .map(|entry| *entry.value())
            .min_by_key(|level| Self::level_severity(*level))
            .unwrap_or(LoggingLevel::Warning);
        self.effective_log_level.store(Arc::new(effective));
    }

    /// Forward the current effective log level to all healthy upstream servers concurrently.
    pub async fn forward_set_level_to_upstreams(&self) {
        let level = self.log_level();
        let params = SetLevelRequestParams::new(level);
        let upstreams = self.server_manager.healthy_upstreams();
        let futures: Vec<_> = upstreams
            .into_iter()
            .filter(|(_, upstream)| upstream.capabilities.logging.is_some())
            .map(|(name, upstream)| {
                let params = params.clone();
                async move {
                    if let Err(error) = self
                        .bounded_request(&upstream, upstream.client.peer().set_level(params))
                        .await
                    {
                        tracing::warn!(
                            server = %name,
                            error = %error,
                            "failed to forward setLevel to upstream"
                        );
                    }
                }
            })
            .collect();
        futures::future::join_all(futures).await;
    }

    // ── Roots cache ──────────────────────────────────────────────────────

    /// Update cached roots for a downstream client. Returns true if the roots changed.
    /// Uses `DashMap::entry()` for atomic check-and-set within a single shard lock.
    pub fn set_roots_for_target(&self, target: NotificationTarget, roots: Vec<Root>) -> bool {
        use dashmap::mapref::entry::Entry;
        match self.client_roots.entry(target) {
            Entry::Occupied(mut e) => {
                if *e.get() == roots {
                    return false;
                }
                e.insert(roots);
                true
            }
            Entry::Vacant(e) => {
                e.insert(roots);
                true
            }
        }
    }

    /// Remove cached roots for a disconnected client. Returns true if entry existed.
    pub(crate) fn clear_roots_for_target(&self, target: &NotificationTarget) -> bool {
        self.client_roots.remove(target).is_some()
    }

    /// Return the union of all connected clients' roots, deduplicated by URI.
    /// Note: DashMap iteration is not a point-in-time snapshot; the result is
    /// eventually consistent, which is acceptable for a roots list.
    pub fn list_roots_union(&self) -> ListRootsResult {
        let mut by_uri: HashMap<String, Root> = HashMap::new();
        for entry in self.client_roots.iter() {
            for root in entry.value().iter() {
                by_uri
                    .entry(root.uri.clone())
                    .or_insert_with(|| root.clone());
            }
        }
        let mut roots: Vec<Root> = by_uri.into_values().collect();
        roots.sort_by(|a, b| a.uri.cmp(&b.uri));
        let mut result = ListRootsResult::default();
        result.roots = roots;
        result
    }

    /// Notify all healthy upstream servers that roots have changed.
    pub async fn forward_roots_list_changed_to_upstreams(&self) {
        let upstreams = self.server_manager.healthy_upstreams();
        let futures: Vec<_> = upstreams
            .into_iter()
            .map(|(name, upstream)| async move {
                if let Err(error) = upstream.client.peer().notify_roots_list_changed().await {
                    tracing::debug!(
                        server = %name,
                        error = %error,
                        "failed to forward roots/list_changed to upstream"
                    );
                }
            })
            .collect();
        futures::future::join_all(futures).await;
    }

    // ── Downstream bridge management ────────────────────────────────────

    /// Register a downstream bridge for reverse-request forwarding.
    pub fn register_downstream_bridge(
        &self,
        target: NotificationTarget,
        bridge: Arc<dyn DownstreamBridge>,
    ) {
        self.downstream_bridges.insert(target, bridge);
    }

    /// Unregister a downstream bridge on client disconnect.
    pub(crate) fn unregister_downstream_bridge(&self, target: &NotificationTarget) {
        self.downstream_bridges.remove(target);
    }

    fn active_call_for_upstream_request(
        &self,
        server_id: &str,
        request_id: &RequestId,
    ) -> Result<ActiveCallRecord, McpError> {
        let key = UpstreamRequestKey {
            server_id: server_id.to_string(),
            request_id: request_id.clone(),
        };
        let Some(call_id) = self.upstream_request_lookup.get(&key).map(|entry| *entry) else {
            return Err(McpError::internal_error(
                format!(
                    "no active downstream call for upstream request {server_id}:{request_id:?}"
                ),
                None,
            ));
        };

        self.active_calls
            .get(&call_id)
            .map(|entry| entry.clone())
            .ok_or_else(|| {
                McpError::internal_error(
                    format!(
                        "active call record missing for upstream request {server_id}:{request_id:?}"
                    ),
                    None,
                )
            })
    }

    fn resolve_unique_downstream_target_for_upstream(
        &self,
        server_id: &str,
    ) -> Result<NotificationTarget, McpError> {
        let targets: HashSet<NotificationTarget> = self
            .active_calls
            .iter()
            .filter(|entry| entry.upstream_server_id == server_id)
            .map(|entry| entry.downstream.notification_target())
            .collect();

        match targets.len() {
            0 => Err(McpError::internal_error(
                format!("no active downstream call for upstream server {server_id}"),
                None,
            )),
            1 => Ok(targets.into_iter().next().unwrap()),
            _ => Err(McpError::internal_error(
                format!("ambiguous downstream ownership for upstream server {server_id}"),
                None,
            )),
        }
    }

    /// The bridge to the downstream client whose tool call made `server_id`
    /// send `upstream_request_id`: where an elicitation or sampling request
    /// from that server goes.
    fn bridge_for_upstream_request(
        &self,
        server_id: &str,
        upstream_request_id: &RequestId,
    ) -> Result<Arc<dyn DownstreamBridge>, McpError> {
        let target = match self.active_call_for_upstream_request(server_id, upstream_request_id) {
            Ok(record) => record.downstream.notification_target(),
            Err(_) => self.resolve_unique_downstream_target_for_upstream(server_id)?,
        };
        self.downstream_bridges
            .get(&target)
            .map(|entry| Arc::clone(&*entry))
            .ok_or_else(|| {
                McpError::internal_error(
                    format!("no downstream bridge registered for target {target:?}"),
                    None,
                )
            })
    }

    /// Refresh the catalog after an upstream says one of its lists changed,
    /// once for a burst of such notices. Clients hear about whatever list the
    /// refresh finds different.
    pub fn schedule_catalog_refresh(self: &Arc<Self>) {
        self.notification_refresh_pending
            .store(true, Ordering::SeqCst);

        if self
            .notification_refresh_in_progress
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let router = Arc::clone(self);
        tokio::spawn(async move {
            // If this task exits without cleanly clearing the in-progress
            // flag — a panic, or a cancellation — reset it so future
            // refreshes can still be scheduled. Without this, a single
            // abnormal exit permanently wedges `list_changed` delivery.
            struct RefreshGuard {
                router: Arc<ToolRouter>,
                armed: bool,
            }
            impl Drop for RefreshGuard {
                fn drop(&mut self) {
                    if self.armed {
                        self.router
                            .notification_refresh_in_progress
                            .store(false, Ordering::SeqCst);
                    }
                }
            }
            let mut guard = RefreshGuard {
                router: Arc::clone(&router),
                armed: true,
            };

            loop {
                router
                    .notification_refresh_pending
                    .store(false, Ordering::SeqCst);
                tokio::time::sleep(LIST_CHANGED_REFRESH_DEBOUNCE).await;

                // Bound the refresh as a backstop: per-server listing is
                // already timeout-bounded, but an unforeseen hang here must
                // not wedge the flag. On timeout, log and continue so the
                // task keeps making forward progress.
                if tokio::time::timeout(LIST_CHANGED_REFRESH_MAX, router.refresh_tools())
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        "tool refresh exceeded {}s backstop; retrying on next change",
                        LIST_CHANGED_REFRESH_MAX.as_secs()
                    );
                }

                if router
                    .notification_refresh_pending
                    .swap(false, Ordering::SeqCst)
                {
                    continue;
                }

                router
                    .notification_refresh_in_progress
                    .store(false, Ordering::SeqCst);

                if router
                    .notification_refresh_pending
                    .swap(false, Ordering::SeqCst)
                    && router
                        .notification_refresh_in_progress
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                {
                    continue;
                }

                // Clean exit: the flag was just cleared above, so disarm the
                // guard to avoid a redundant store.
                guard.armed = false;
                break;
            }
        });
    }

    fn track_call(&self) -> InFlightCall<'_> {
        self.calls_in_flight.fetch_add(1, Ordering::AcqRel);
        InFlightCall { router: self }
    }

    /// Wait until no tool call is running, or until `timeout` passes. Returns
    /// how many calls were still running when it gave up.
    pub async fn drain_calls(&self, timeout: Duration) -> usize {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let settled = self.calls_settled.notified();
            tokio::pin!(settled);
            // Register before reading the count, so a call that ends between
            // the read and the wait still wakes this loop.
            settled.as_mut().enable();
            let running = self.calls_in_flight.load(Ordering::Acquire);
            if running == 0 {
                return 0;
            }
            if tokio::time::timeout_at(deadline, settled).await.is_err() {
                return self.calls_in_flight.load(Ordering::Acquire);
            }
        }
    }

    /// How many tool calls are running, as [`Self::drain_calls`] counts them.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn calls_running(&self) -> usize {
        self.calls_in_flight.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn active_call_count(&self) -> usize {
        self.active_calls.len()
    }

    #[cfg(test)]
    pub(crate) fn replace_snapshot(&self, snapshot: RouterSnapshot) {
        self.publish_route_snapshot(Arc::new(snapshot.with_indexes()));
    }

    fn register_active_call(&self, call_id: u64, record: ActiveCallRecord) -> Result<(), McpError> {
        let downstream_key = DownstreamCallKey::from(&record.downstream);
        self.active_calls.insert(call_id, record.clone());
        match self.active_call_lookup.entry(downstream_key) {
            dashmap::mapref::entry::Entry::Occupied(_) => {
                self.active_calls.remove(&call_id);
                return Err(crate::protocol::ProtocolOutcome::RetryableTransition
                    .into_error(record.downstream.protocol_era));
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(call_id);
            }
        }
        if let Some(request_id) = record.upstream_request_id.clone() {
            self.upstream_request_lookup.insert(
                UpstreamRequestKey {
                    server_id: record.upstream_server_id.clone(),
                    request_id,
                },
                call_id,
            );
        }
        if let Some(progress_token) = record.upstream_progress_token.clone() {
            self.upstream_progress_lookup.insert(
                UpstreamProgressKey {
                    server_id: record.upstream_server_id.clone(),
                    progress_token,
                },
                call_id,
            );
        }
        Ok(())
    }

    fn attach_upstream_request_id(
        &self,
        call_id: u64,
        server_id: &str,
        request_id: RequestId,
        progress_token: Option<ProgressToken>,
    ) {
        let mut pending_cancel = None;
        if let Some(mut entry) = self.active_calls.get_mut(&call_id) {
            entry.upstream_request_id = Some(request_id.clone());
            entry.upstream_progress_token = progress_token.clone();
            pending_cancel = entry.pending_cancel_reason.take();
        }
        self.upstream_request_lookup.insert(
            UpstreamRequestKey {
                server_id: server_id.to_string(),
                request_id: request_id.clone(),
            },
            call_id,
        );
        if let Some(progress_token) = progress_token {
            self.upstream_progress_lookup.insert(
                UpstreamProgressKey {
                    server_id: server_id.to_string(),
                    progress_token,
                },
                call_id,
            );
        }
        if let Some(reason) = pending_cancel
            && let Some(upstream) = self.server_manager.get_upstream(server_id)
        {
            let peer = upstream.client.peer().clone();
            let request_id = request_id.clone();
            tokio::spawn(async move {
                if let Err(error) = peer
                    .notify_cancelled(CancelledNotificationParam::new(Some(request_id), reason))
                    .await
                {
                    tracing::warn!(error = %error, "failed to forward pending downstream cancellation upstream");
                }
            });
        }
    }

    fn remove_active_call(&self, call_id: u64) {
        if let Some((_, record)) = self.active_calls.remove(&call_id) {
            self.active_call_lookup.remove_if(
                &DownstreamCallKey::from(&record.downstream),
                |_, registered| *registered == call_id,
            );
            if let Some(request_id) = record.upstream_request_id {
                self.upstream_request_lookup.remove_if(
                    &UpstreamRequestKey {
                        server_id: record.upstream_server_id.clone(),
                        request_id,
                    },
                    |_, registered| *registered == call_id,
                );
            }
            if let Some(progress_token) = record.upstream_progress_token {
                self.upstream_progress_lookup.remove_if(
                    &UpstreamProgressKey {
                        server_id: record.upstream_server_id,
                        progress_token,
                    },
                    |_, registered| *registered == call_id,
                );
            }
        }
    }

    /// Cancel every active call owned by `session_id` and forward each
    /// cancellation to the upstream server running it.
    pub fn cancel_calls_for_session(&self, session_id: &str, reason: Option<String>) {
        let contexts: Vec<DownstreamCallContext> = self
            .active_calls
            .iter()
            .filter(|entry| {
                let downstream = &entry.value().downstream;
                downstream.transport == DownstreamTransport::Ipc
                    && downstream.client_id.as_ref() == session_id
            })
            .map(|entry| entry.value().downstream.clone())
            .collect();
        for context in contexts {
            self.cancel_downstream_request(&context, reason.clone());
        }
    }

    /// Cancel the active call `context` names, and pass the cancel on to the
    /// server running it.
    pub fn cancel_downstream_request(
        &self,
        context: &DownstreamCallContext,
        reason: Option<String>,
    ) {
        let Some(call_id) = self.active_call_for(context) else {
            tracing::debug!(
                transport = ?context.transport,
                request_id = ?context.request_id,
                "no active call found for downstream cancellation"
            );
            return;
        };

        let Some(mut record) = self.active_calls.get_mut(&call_id) else {
            return;
        };
        record.downstream.cancellation.cancel();

        let Some(upstream) = self.server_manager.get_upstream(&record.upstream_server_id) else {
            tracing::warn!(
                server = %record.upstream_server_id,
                request_id = ?record.upstream_request_id,
                "upstream missing during cancellation forward"
            );
            return;
        };

        let Some(request_id) = record.upstream_request_id.clone() else {
            tracing::debug!(
                server = %record.upstream_server_id,
                "upstream request id not attached yet for downstream cancellation"
            );
            record.pending_cancel_reason = Some(reason);
            return;
        };

        let peer = upstream.client.peer().clone();
        tokio::spawn(async move {
            if let Err(error) = peer
                .notify_cancelled(CancelledNotificationParam::new(Some(request_id), reason))
                .await
            {
                tracing::warn!(error = %error, "failed to forward downstream cancellation upstream");
            }
        });
    }

    /// The active call `context` names. A cancel sent in an exchange of its
    /// own names a stateless call by its request id alone, which finds it
    /// only when no other caller under the same principal used that id.
    fn active_call_for(&self, context: &DownstreamCallContext) -> Option<u64> {
        let key = DownstreamCallKey::from(context);
        if let Some(call_id) = self.active_call_lookup.get(&key) {
            return Some(*call_id);
        }
        if key.exchange.is_some() {
            return None;
        }
        let mut matching = self.active_call_lookup.iter().filter(|entry| {
            let candidate = entry.key();
            candidate.exchange.is_some()
                && candidate.transport == key.transport
                && candidate.client_id == key.client_id
                && candidate.request_id == key.request_id
        });
        let call_id = *matching.next()?.value();
        if matching.next().is_some() {
            tracing::debug!(
                request_id = ?context.request_id,
                "a cancel names a request id two callers are using; cancelling neither"
            );
            return None;
        }
        Some(call_id)
    }

    pub(crate) fn route_upstream_progress(
        &self,
        server_id: &str,
        params: ProgressNotificationParam,
    ) {
        let key = UpstreamProgressKey {
            server_id: server_id.to_string(),
            progress_token: params.progress_token.clone(),
        };
        let Some(call_id) = self.upstream_progress_lookup.get(&key).map(|entry| *entry) else {
            tracing::debug!(
                server = %server_id,
                progress_token = ?params.progress_token,
                "no active call found for upstream progress"
            );
            return;
        };

        let Some(record) = self.active_calls.get(&call_id).map(|entry| entry.clone()) else {
            return;
        };

        let mut downstream_params = params;
        if let Some(token) = record.downstream_progress_token.clone() {
            downstream_params.progress_token = token;
        }

        self.publish_protocol_notification(ProtocolNotification::Progress {
            target: record.downstream.progress_target(),
            params: downstream_params,
        });
    }

    pub(crate) fn route_upstream_cancelled(
        &self,
        server_id: &str,
        params: CancelledNotificationParam,
    ) {
        let Some(request_id) = params.request_id.clone() else {
            tracing::debug!(
                server = %server_id,
                reason = ?params.reason,
                "ignoring anonymous upstream cancellation"
            );
            return;
        };
        let key = UpstreamRequestKey {
            server_id: server_id.to_string(),
            request_id,
        };
        let Some(call_id) = self.upstream_request_lookup.get(&key).map(|entry| *entry) else {
            tracing::debug!(
                server = %server_id,
                request_id = ?params.request_id,
                "no active call found for upstream cancellation"
            );
            return;
        };

        let Some(record) = self.active_calls.get(&call_id).map(|entry| entry.clone()) else {
            return;
        };

        self.publish_protocol_notification(ProtocolNotification::Cancelled {
            target: record.downstream.notification_target(),
            params,
        });
    }

    /// Reconnect `server_id` once before the caller sends again. A failure
    /// hands the server to its recovery episode.
    async fn reconnect_server_now(&self, server_id: &str) -> Result<(), anyhow::Error> {
        let recovery = self.recovery.upgrade().ok_or_else(|| {
            anyhow::anyhow!("nothing can reconnect `{server_id}`: Plug is stopping")
        })?;
        if let Err(error) = recovery.reconnect_server(server_id).await {
            recovery.recover_server(server_id);
            return Err(error);
        }
        Ok(())
    }

    fn reconnect_server_in_background(&self, server_id: String) {
        if let Some(recovery) = self.recovery.upgrade() {
            recovery.recover_server(&server_id);
        }
    }

    /// Wait for `upstream`'s answer no longer than one of its tool calls may
    /// take, and reconnect it when its connection turns out to be gone.
    async fn bounded_request<T>(
        &self,
        upstream: &crate::server::UpstreamServer,
        request: impl std::future::Future<Output = Result<T, rmcp::service::ServiceError>>,
    ) -> Result<T, McpError> {
        let request = async {
            let answer = request.await;
            if matches!(answer, Err(rmcp::service::ServiceError::TransportClosed)) {
                self.reconnect_server_in_background(upstream.name.clone());
            }
            answer
        };
        answer_within(upstream_call_timeout(upstream), request).await
    }

    /// Refresh the merged tool list and routing table from all upstream servers.
    ///
    /// The whole catalog is swapped atomically to prevent torn reads. The
    /// three live catalog
    /// families (resources, resource templates, prompts) are fetched
    /// concurrently; each is already server-concurrent internally, so a
    /// refresh's upstream latency is the max of the three instead of their
    /// sum.
    pub async fn refresh_tools(&self) {
        let (target_generation, mut leader_generation) = {
            let mut state = self
                .refresh_coordinator
                .state
                .lock()
                .expect("refresh coordinator mutex poisoned");
            match state.running_generation {
                Some(running_generation) => {
                    state.trailing_requested = true;
                    (running_generation + 1, None)
                }
                None => {
                    let generation = state.completed_generation + 1;
                    state.running_generation = Some(generation);
                    (generation, Some(generation))
                }
            }
        };
        #[cfg(test)]
        self.refresh_request_count.fetch_add(1, Ordering::SeqCst);

        loop {
            if let Some(generation) = leader_generation.take() {
                let mut guard = RefreshLeaderGuard {
                    coordinator: &self.refresh_coordinator,
                    generation,
                    armed: true,
                };
                self.refresh_tools_once().await;

                let mut state = self
                    .refresh_coordinator
                    .state
                    .lock()
                    .expect("refresh coordinator mutex poisoned");
                state.completed_generation = generation;
                if state.trailing_requested {
                    state.trailing_requested = false;
                    let next_generation = generation + 1;
                    state.running_generation = Some(next_generation);
                    guard.armed = false;
                    leader_generation = Some(next_generation);
                } else {
                    state.running_generation = None;
                    guard.armed = false;
                }
                drop(state);
                self.refresh_coordinator.changed.notify_waiters();

                if leader_generation.is_some() {
                    continue;
                }
                return;
            }

            let changed = self.refresh_coordinator.changed.notified();
            let wait_action = {
                let mut state = self
                    .refresh_coordinator
                    .state
                    .lock()
                    .expect("refresh coordinator mutex poisoned");
                if state.completed_generation >= target_generation {
                    None
                } else if state.running_generation.is_none() {
                    let generation = state.completed_generation + 1;
                    state.running_generation = Some(generation);
                    Some(Some(generation))
                } else {
                    Some(None)
                }
            };
            let Some(new_leader) = wait_action else {
                return;
            };
            if let Some(generation) = new_leader {
                leader_generation = Some(generation);
                continue;
            }
            changed.await;
        }
    }

    async fn refresh_tools_once(&self) {
        #[cfg(test)]
        self.refresh_pass_count.fetch_add(1, Ordering::SeqCst);
        let upstream_tools = self.server_manager.get_tools();
        let (resources_result, resource_templates_result, prompts_result) = tokio::join!(
            self.server_manager.get_resources(),
            self.server_manager.get_resource_templates(),
            self.server_manager.get_prompts(),
        );

        // Recompute per-server availability from this cycle's listing outcomes.
        // A server served from last-known-good cache (its live listing was
        // unavailable) is degraded; its carried-forward entries below keep its
        // URI set unchanged, so the subscription prune logic leaves it untouched.
        let mut degraded_servers = std::collections::BTreeSet::new();
        degraded_servers.extend(resources_result.degraded.iter().cloned());
        degraded_servers.extend(resource_templates_result.degraded.iter().cloned());
        degraded_servers.extend(prompts_result.degraded.iter().cloned());
        self.server_manager.update_availability(&degraded_servers);

        let upstream_resources = resources_result.items;
        let upstream_resource_templates = resource_templates_result.items;
        let upstream_prompts = prompts_result.items;

        // ── Pass 1: classify, sanitize, and try keyword stripping ──
        struct Classified {
            server_name: String,
            tool: Tool,
            prefix: String,
            stripped_name: String,
            full_name: String,
        }

        // Per-server data resolved at most once per refresh — the distinct
        // server count is far smaller than the tool count, so this replaces
        // up to 3 `server_manager` lookups (and a `tool_groups` Vec clone)
        // PER TOOL with at most one lookup PER SERVER. Reused in pass 3 for
        // icons so that pass doesn't re-hit `get_upstream_metadata` either.
        struct ServerRefreshCtx {
            settings: Option<Arc<crate::config::ServerConfig>>,
            tool_group_rules: Option<Vec<crate::config::ToolGroupRule>>,
            icons: Option<Vec<Icon>>,
        }

        let mut server_ctx: HashMap<String, ServerRefreshCtx> = HashMap::new();
        let mut classified: Vec<Classified> = Vec::new();
        let mut catalog_metadata_budget = CatalogMetadataBudget::default();
        let resolve_server_icons = |server_ctx: &HashMap<String, ServerRefreshCtx>,
                                    server_name: &str|
         -> Option<Vec<Icon>> {
            server_ctx
                .get(server_name)
                .and_then(|ctx| ctx.icons.clone())
                .or_else(|| {
                    self.server_manager
                        .get_upstream_metadata(server_name)
                        .and_then(|metadata| metadata.icons)
                })
        };

        for (server_name, mut tool) in upstream_tools {
            // Peer metadata is admitted before the descriptor enters any
            // cache, fingerprint, or operator-observable path.
            catalog_metadata_budget.admit(&server_name, &mut tool.meta, "tool");
            let mut exposed_name = tool.name.to_string();

            let ctx = server_ctx.entry(server_name.clone()).or_insert_with(|| {
                let settings = self.server_manager.settings(&server_name);
                let metadata = self.server_manager.get_upstream_metadata(&server_name);
                let tool_group_rules = settings.as_ref().and_then(|settings| {
                    crate::tool_naming::group_rules(
                        &server_name,
                        settings,
                        metadata.as_ref().map(|metadata| metadata.name.as_str()),
                    )
                });
                let icons = metadata.and_then(|metadata| metadata.icons);
                ServerRefreshCtx {
                    settings,
                    tool_group_rules,
                    icons,
                }
            });

            if let Some(settings) = ctx.settings.as_ref()
                && let Some(new_name) = settings.tool_renames.get(&exposed_name)
            {
                exposed_name = new_name.clone();
            }

            let sanitized = crate::tool_naming::sanitize_tool_name(&exposed_name);

            let (prefix, full_name, stripped_name) = if let Some(ref rules) = ctx.tool_group_rules {
                match crate::tool_naming::classify_with_rules(&sanitized, rules) {
                    Some(result) => {
                        let stripped = crate::tool_naming::strip_keywords(
                            &result.name,
                            &result.strip_keywords,
                        );
                        (result.prefix, result.name, stripped)
                    }
                    None => {
                        let prefix = crate::tool_naming::format_server_prefix(&server_name);
                        (prefix, sanitized.clone(), sanitized.clone())
                    }
                }
            } else {
                let prefix = crate::tool_naming::format_server_prefix(&server_name);
                let mut name = sanitized.clone();

                // Dedup: strip server_name prefix/suffix if redundant
                if name.starts_with(&server_name) && name.len() > server_name.len() {
                    let rest = &name[server_name.len()..];
                    if rest.starts_with('_') || rest.starts_with('-') {
                        name = rest[1..].to_string();
                    }
                }
                if name.ends_with(&server_name) && name.len() > server_name.len() {
                    let prefix_len = name.len() - server_name.len();
                    let rest = &name[..prefix_len];
                    if rest.ends_with('_') || rest.ends_with('-') {
                        name = rest[..rest.len() - 1].to_string();
                    }
                }

                (prefix, name.clone(), name)
            };

            classified.push(Classified {
                server_name,
                tool,
                prefix,
                stripped_name,
                full_name,
            });
        }

        // Two servers with one name for a tool would leave one tool. Each
        // gets the prefix with its own name added instead.
        let shared = crate::tool_naming::shared_prefixes(classified.iter().flat_map(|c| {
            [&c.stripped_name, &c.full_name]
                .map(|name| (c.server_name.as_str(), c.prefix.as_str(), name.as_str()))
        }));
        if !shared.is_empty() {
            let qualified = crate::tool_naming::prefixes_for_servers(
                classified
                    .iter()
                    .filter(|c| shared.contains(&c.prefix))
                    .map(|c| (c.prefix.as_str(), c.server_name.as_str())),
                classified
                    .iter()
                    .filter(|c| !shared.contains(&c.prefix))
                    .map(|c| c.prefix.as_str()),
            );
            for c in &mut classified {
                if let Some(prefix) = qualified.get(&(c.prefix.clone(), c.server_name.clone())) {
                    c.prefix = prefix.clone();
                }
            }
        }

        let disabled_tools = self.disabled_tools.load_full();

        // ── Pass 2: detect collisions in stripped wire names ──
        // Count how many tools map to each (prefix, stripped_name) pair.
        let mut wire_name_counts: HashMap<String, usize> = HashMap::new();
        for c in &classified {
            let wire = if self.config.enable_prefix {
                crate::tool_naming::build_wire_name(
                    &c.prefix,
                    &c.stripped_name,
                    &self.config.prefix_delimiter,
                )
            } else {
                c.stripped_name.clone()
            };
            *wire_name_counts.entry(wire).or_insert(0) += 1;
        }

        // ── Pass 3: build final tools with collision-safe names ──
        let mut routes = HashMap::new();
        let mut tools = Vec::new();
        let mut tool_risk_inventory = HashMap::new();

        for c in classified {
            let stripped_wire = if self.config.enable_prefix {
                crate::tool_naming::build_wire_name(
                    &c.prefix,
                    &c.stripped_name,
                    &self.config.prefix_delimiter,
                )
            } else {
                c.stripped_name.clone()
            };

            // Use stripped name unless it would collide, then fall back to full name
            let use_stripped = wire_name_counts.get(&stripped_wire).copied().unwrap_or(1) == 1;

            let final_name = if use_stripped {
                c.stripped_name.clone()
            } else {
                c.full_name.clone()
            };

            let prefixed_name = if self.config.enable_prefix || !use_stripped {
                crate::tool_naming::build_wire_name(
                    &c.prefix,
                    &final_name,
                    &self.config.prefix_delimiter,
                )
            } else {
                final_name.clone()
            };

            // A tool switched off stays off when a second account changes
            // its name, or when the account that changed it is removed.
            if !disabled_tools.is_empty()
                && (is_disabled_tool(&disabled_tools, &prefixed_name)
                    || crate::tool_naming::other_names(
                        &prefixed_name,
                        &c.server_name,
                        &self.config.prefix_delimiter,
                    )
                    .iter()
                    .any(|name| is_disabled_tool(&disabled_tools, name)))
            {
                continue;
            }

            // One name, one tool. A second claim is dropped and said so
            // rather than sent to whichever server came last.
            if let Some((other, _)) = routes.get(&prefixed_name) {
                tracing::error!(
                    tool = %prefixed_name,
                    kept = %other,
                    dropped = %c.server_name,
                    "two servers claim one tool name; the second is left out"
                );
                continue;
            }
            routes.insert(
                prefixed_name.clone(),
                (c.server_name.clone(), c.tool.name.to_string()),
            );

            let upstream_annotations = c.tool.annotations.clone();
            let mut prefixed_tool = c.tool;
            let upstream_icons = resolve_server_icons(&server_ctx, &c.server_name);

            let inferred_annotations = {
                let mut inferred = prefixed_tool.clone();
                inferred.name = Cow::Owned(final_name.clone());
                inferred.annotations = None;
                crate::enrichment::normalize_annotations(&mut inferred, &final_name);
                inferred.annotations
            };

            crate::enrichment::normalize_annotations(&mut prefixed_tool, &final_name);

            // Display titles follow the same disambiguation path as wire names.
            let title_name = crate::tool_naming::generate_title(&c.prefix, &final_name);

            prefixed_tool.name = Cow::Owned(prefixed_name.clone());
            apply_canonical_tool_title(&mut prefixed_tool, title_name);
            prefixed_tool.icons =
                normalized_icons_with_fallback(prefixed_tool.icons.as_deref(), upstream_icons);

            strip_optional_fields(&mut prefixed_tool, self.config.tool_description_max_chars);

            tool_risk_inventory.insert(
                prefixed_name.clone(),
                ToolRisk {
                    upstream_declared: upstream_annotations.clone(),
                    plug_inferred: inferred_annotations.clone(),
                    effective: prefixed_tool.annotations.clone(),
                },
            );
            tools.push(prefixed_tool);
        }

        tools.sort_unstable_by(|a, b| priority_sort(a, b, &self.config.priority_tools));

        // Add search_tools meta-tool if tool count exceeds threshold
        if tools.len() >= self.config.tool_search_threshold
            && !is_disabled_tool(&disabled_tools, PlugTool::SearchTools.name())
        {
            let meta_tool = PlugTool::SearchTools.definition();
            routes.insert(
                meta_tool.name.to_string(),
                (
                    crate::tool_naming::INTERNAL_SERVER_ID.to_string(),
                    meta_tool.name.to_string(),
                ),
            );
            tool_risk_inventory.insert(
                meta_tool.name.to_string(),
                ToolRisk {
                    upstream_declared: None,
                    plug_inferred: meta_tool.annotations.clone(),
                    effective: meta_tool.annotations.clone(),
                },
            );
            // Insert at position 0 so it's always visible
            tools.insert(0, meta_tool);
        }

        let tool_definition_fingerprints = tools
            .iter()
            .map(|tool| (tool.name.to_string(), fingerprint_tool_definition(tool)))
            .collect::<HashMap<_, _>>();

        let previous_snapshot = self.cache.load();
        let drifted_tools = detect_tool_definition_drift(
            &previous_snapshot.tool_definition_fingerprints,
            &tool_definition_fingerprints,
        );

        if !drifted_tools.is_empty() {
            tracing::warn!(
                tools = ?drifted_tools,
                "detected material tool definition drift during refresh"
            );
        }

        tracing::info!(
            tool_count = tools.len(),
            server_count = routes
                .values()
                .map(|(s, _)| s)
                .collect::<std::collections::HashSet<_>>()
                .len(),
            "refreshed tool cache"
        );

        let tools_all = Arc::new(tools);

        let mut resource_routes = HashMap::new();
        let mut resources_vec = Vec::new();
        for (server_name, mut resource) in upstream_resources {
            catalog_metadata_budget.admit(&server_name, &mut resource.meta, "resource");
            if let std::borrow::Cow::Owned(named) = skills::outward(&server_name, &resource.uri) {
                resource.uri = named;
            }
            if let Some(existing_server) = resource_routes.get(&resource.uri)
                && existing_server != &server_name
            {
                tracing::warn!(
                    uri = %resource.uri,
                    first_server = %existing_server,
                    ignored_server = %server_name,
                    "resource URI collision detected; keeping first route"
                );
            }
            resource_routes
                .entry(resource.uri.clone())
                .or_insert_with(|| server_name.clone());

            let prefix = crate::tool_naming::format_server_prefix(&server_name);
            let original_name = resource.name.clone();
            let routed_name = if self.config.enable_prefix {
                crate::tool_naming::build_wire_name(
                    &prefix,
                    &original_name,
                    &self.config.prefix_delimiter,
                )
            } else {
                original_name.clone()
            };
            if resource.title.is_none() {
                resource.title = Some(crate::tool_naming::generate_title(&prefix, &original_name));
            }
            resource.icons = normalized_icons_with_fallback(
                resource.icons.as_deref(),
                resolve_server_icons(&server_ctx, &server_name),
            );
            resource.name = routed_name;
            resources_vec.push(resource);
        }
        resources_vec.sort_by(|a, b| a.name.cmp(&b.name));
        let resources_all = Arc::new(resources_vec);

        let mut resource_templates_vec = Vec::new();
        for (server_name, mut template) in upstream_resource_templates {
            catalog_metadata_budget.admit(&server_name, &mut template.meta, "resource-template");
            if let std::borrow::Cow::Owned(named) =
                skills::outward(&server_name, &template.uri_template)
            {
                template.uri_template = named;
            }
            let prefix = crate::tool_naming::format_server_prefix(&server_name);
            let original_name = template.name.clone();
            let routed_name = if self.config.enable_prefix {
                crate::tool_naming::build_wire_name(
                    &prefix,
                    &original_name,
                    &self.config.prefix_delimiter,
                )
            } else {
                original_name.clone()
            };
            if template.title.is_none() {
                template.title = Some(crate::tool_naming::generate_title(&prefix, &original_name));
            }
            template.icons = normalized_icons_with_fallback(
                template.icons.as_deref(),
                resolve_server_icons(&server_ctx, &server_name),
            );
            template.name = routed_name;
            // Keep template ownership beside exact resource routes. Readers
            // resolve exact URIs first, then match these RFC 6570-shaped keys.
            // This makes a template advertised by Plug actually usable rather
            // than returning `resource not found` for every expansion.
            resource_routes
                .entry(template.uri_template.clone())
                .or_insert_with(|| server_name.clone());
            resource_templates_vec.push(template);
        }
        resource_templates_vec.sort_by(|a, b| a.name.cmp(&b.name));
        let resource_templates_all = Arc::new(resource_templates_vec);

        let mut prompt_name_counts = HashMap::<String, usize>::new();
        for (_, prompt) in &upstream_prompts {
            *prompt_name_counts
                .entry(prompt.name.to_string())
                .or_insert(0) += 1;
        }
        let mut prompt_routes = HashMap::new();
        let mut prompts_vec = Vec::new();
        for (server_name, mut prompt) in upstream_prompts {
            catalog_metadata_budget.admit(&server_name, &mut prompt.meta, "prompt");
            let prefix = crate::tool_naming::format_server_prefix(&server_name);
            let original_name = prompt.name.clone();
            let routed_name = if self.config.enable_prefix
                || prompt_name_counts.get(&original_name).copied().unwrap_or(1) > 1
            {
                crate::tool_naming::build_wire_name(
                    &prefix,
                    &original_name,
                    &self.config.prefix_delimiter,
                )
            } else {
                original_name.clone()
            };
            prompt_routes
                .entry(routed_name.clone())
                .or_insert_with(|| (server_name.clone(), original_name.clone()));
            if prompt.title.is_none() {
                prompt.title = Some(crate::tool_naming::generate_title(&prefix, &original_name));
            }
            prompt.icons = normalized_icons_with_fallback(
                prompt.icons.as_deref(),
                resolve_server_icons(&server_ctx, &server_name),
            );
            prompt.name = routed_name;
            prompts_vec.push(prompt);
        }
        prompts_vec.sort_by(|a, b| a.name.cmp(&b.name));
        let prompts_all = Arc::new(prompts_vec);

        // The decide-and-mutate phase below (classify → prune execution →
        // snapshot publish → rebind execution) never interleaves with another
        // pass: `refresh_coordinator` runs one `refresh_tools_once` at a time,
        // and a cancelled leader's future is dropped whole before a waiter
        // can take over.

        // Classify every currently-tracked subscription URI against the
        // old/new route snapshots. Pure decision — no registry mutation, no
        // upstream calls yet. See `SubscriptionRegistry::classify_route_changes`
        // for the exact rebind/prune criteria.
        let reconciliation = {
            let old_snapshot = self.cache.load();
            self.resource_subscriptions
                .classify_route_changes(&old_snapshot.resource_routes, &resource_routes)
        };

        // Execute prunes for URIs that lost their route entirely
        // (best-effort upstream unsubscribe) before publishing the new
        // snapshot.
        // Distinct URIs use distinct transition locks, so parallelize them
        // (wall-clock = max RTT, not sum).
        {
            let prune_futs: Vec<_> = reconciliation
                .iter()
                .filter_map(|item| {
                    let subscriptions::RouteReconciliation::Prune { uri, old_server_id } = item
                    else {
                        return None;
                    };
                    let registry = Arc::clone(&self.resource_subscriptions);
                    let upstream = old_server_id
                        .as_deref()
                        .and_then(|server_id| self.server_manager.get_upstream(server_id))
                        .map(subscriptions::as_upstream_ops);
                    let uri = uri.clone();
                    let old_server_id = old_server_id.clone();
                    Some(async move {
                        registry
                            .prune(&uri, old_server_id.as_deref(), upstream)
                            .await;
                    })
                })
                .collect();
            futures::future::join_all(prune_futs).await;
        }

        let enabled = |tools: Vec<Tool>| -> Arc<Vec<Tool>> {
            Arc::new(
                tools
                    .into_iter()
                    .filter(|tool| !is_disabled_tool(&disabled_tools, tool.name.as_ref()))
                    .collect(),
            )
        };
        let snapshot = Arc::new(
            RouterSnapshot {
                routes,
                tools_all,
                meta_tools_all: enabled(build_meta_tools()),
                legacy_meta_tools: enabled(build_legacy_meta_tools()),
                resources_all,
                resource_templates_all,
                prompts_all,
                resource_routes,
                prompt_routes,
                tool_definition_fingerprints,
                tool_risk_inventory,
                ..Default::default()
            }
            .with_indexes(),
        );
        // Only material call-routing changes invalidate parked rounds. Tool
        // metadata, resource, or prompt refreshes publish a fresh catalog
        // without breaking a continuation whose exact tool route and upstream
        // instance remain unchanged.
        self.publish_route_snapshot(snapshot);

        // Rebind subscriptions whose URI still exists but ownership changed,
        // after publishing the new snapshot.
        Self::rebind_reconciled_routes(
            &self.server_manager,
            &self.resource_subscriptions,
            reconciliation.iter(),
            "resource subscription rebind failed during route refresh",
        )
        .await;

        // Post-publish sweep. Entries whose subscribe transition confirmed
        // inside this pass's classify→publish window were invisible to the
        // classification above, leaving their recorded owner pointing at a
        // server the published snapshot no longer routes the URI to — and
        // with refreshes being purely event-driven, nothing else guarantees
        // a healing pass ever runs. Re-run the classification against the
        // published snapshot in a DETACHED task (the notification loop's
        // refresh backstop drops this future on timeout and must not kill a
        // heal already in flight) and await it, so normal callers — and
        // tests — observe a fully-reconciled registry before returning.
        let sweep = tokio::spawn(Self::sweep_subscription_routes(
            Arc::clone(&self.cache),
            Arc::clone(&self.resource_subscriptions),
            Arc::clone(&self.server_manager),
        ));
        if sweep.await.is_err() {
            tracing::warn!("post-publish subscription sweep task failed to complete");
        }
    }

    /// Post-publish sweep body: classify every registry entry's recorded
    /// owner against the CURRENT published snapshot and execute the
    /// resulting rebinds through the same machinery `refresh_tools` uses.
    /// Route-vanished entries are intentionally left to the existing
    /// paths (recorded-owner drains and the next refresh's prune) so a
    /// subscriber racing a prune keeps its grace window. Takes the Arc'd
    /// fields it needs instead of `&self` so it can run detached from the
    /// (cancellable) refresh future.
    async fn sweep_subscription_routes(
        cache: Arc<ArcSwap<RouterSnapshot>>,
        registry: Arc<subscriptions::SubscriptionRegistry>,
        server_manager: Arc<ServerManager>,
    ) {
        let snapshot = cache.load_full();
        let reconciliation =
            registry.classify_route_changes(&snapshot.resource_routes, &snapshot.resource_routes);
        Self::rebind_reconciled_routes(
            &server_manager,
            &registry,
            reconciliation.iter(),
            "post-publish sweep failed to rebind resource subscription",
        )
        .await;
    }

    /// Execute the `Rebind` and `Resubscribe` decisions from a
    /// reconciliation pass. `Prune` is handled separately by the caller,
    /// before the new snapshot is published.
    async fn rebind_reconciled_routes<'a, I>(
        server_manager: &Arc<ServerManager>,
        registry: &Arc<subscriptions::SubscriptionRegistry>,
        items: I,
        failure_message: &'static str,
    ) where
        I: IntoIterator<Item = &'a subscriptions::RouteReconciliation>,
    {
        let rebind_futs: Vec<_> = items
            .into_iter()
            .filter_map(|item| {
                let (uri, old_server_id, new_server_id) = match item {
                    subscriptions::RouteReconciliation::Rebind {
                        uri,
                        old_server_id,
                        new_server_id,
                    } => (uri, Some(old_server_id), new_server_id),
                    // Same server, new connection: no old owner to release.
                    subscriptions::RouteReconciliation::Resubscribe { uri, server_id } => {
                        (uri, None, server_id)
                    }
                    subscriptions::RouteReconciliation::Prune { .. } => return None,
                };
                let server_manager = Arc::clone(server_manager);
                let registry = Arc::clone(registry);
                let uri = uri.clone();
                let old_server_id = old_server_id.cloned();
                let new_server_id = new_server_id.clone();
                Some(async move {
                    let new_owner = Self::resolve_rebind_owner(&server_manager, &new_server_id);
                    let outcome = match old_server_id {
                        Some(old_server_id) => {
                            let old_upstream = server_manager
                                .get_upstream(&old_server_id)
                                .map(subscriptions::as_upstream_ops);
                            registry
                                .rebind(
                                    &uri,
                                    &old_server_id,
                                    old_upstream,
                                    &new_server_id,
                                    new_owner,
                                )
                                .await
                        }
                        None => registry.resubscribe(&uri, &new_server_id, new_owner).await,
                    };
                    if let Err(error) = outcome {
                        tracing::warn!(uri = %uri, error = %error, "{failure_message}");
                    }
                })
            })
            .collect();
        futures::future::join_all(rebind_futs).await;
    }

    /// Resolve the upstream handles/capabilities for a subscription rebind
    /// and execute it, awaiting completion and returning the transition's
    /// outcome. Used by the post-subscribe owner/route self-check in
    /// `subscribe_resource` (subscriptions.rs). The old owner is resolved as
    /// a route-derived fallback (the registry prefers the entry's recorded
    /// owner at drain time) and the new owner is gated on subscribe support.
    async fn rebind_subscription_route(
        &self,
        uri: &str,
        old_server_id: &str,
        new_server_id: &str,
    ) -> Result<(), McpError> {
        Self::rebind_subscription_route_with(
            &self.server_manager,
            &self.resource_subscriptions,
            uri,
            old_server_id,
            new_server_id,
        )
        .await
    }

    /// `rebind_subscription_route` without `&self`, for the registry's
    /// post-confirm heal hook, which `build()` wires and which holds only
    /// the Arc'd fields.
    async fn rebind_subscription_route_with(
        server_manager: &Arc<ServerManager>,
        registry: &Arc<subscriptions::SubscriptionRegistry>,
        uri: &str,
        old_server_id: &str,
        new_server_id: &str,
    ) -> Result<(), McpError> {
        let old_upstream = server_manager
            .get_upstream(old_server_id)
            .map(subscriptions::as_upstream_ops);
        let new_owner = Self::resolve_rebind_owner(server_manager, new_server_id);
        registry
            .rebind(uri, old_server_id, old_upstream, new_server_id, new_owner)
            .await
    }

    /// Resolve a destination server into the handle a rebind or resubscribe
    /// should subscribe on, or the reason it isn't usable.
    fn resolve_rebind_owner(
        server_manager: &Arc<ServerManager>,
        server_id: &str,
    ) -> Result<Arc<dyn subscriptions::UpstreamResourceOps>, subscriptions::RebindSkipReason> {
        match server_manager.get_upstream(server_id) {
            None => Err(subscriptions::RebindSkipReason::NewOwnerMissing),
            Some(upstream) => {
                let supports_subscribe = upstream
                    .capabilities
                    .resources
                    .as_ref()
                    .and_then(|r| r.subscribe)
                    .unwrap_or(false);
                if supports_subscribe {
                    Ok(subscriptions::as_upstream_ops(upstream))
                } else {
                    Err(subscriptions::RebindSkipReason::NewOwnerNoSubscribeSupport)
                }
            }
        }
    }

    /// A listed tool's name on its own server, and whether that server marks
    /// it read-only.
    pub fn own_tool(&self, merged_name: &str) -> Option<(String, bool)> {
        let snapshot = self.cache.load();
        let (_, own) = snapshot.resolve_route(merged_name)?.clone();
        let read_only = snapshot.safe_to_repeat(merged_name);
        Some((own, read_only))
    }

    /// The name clients call `tool` on `server` by, and whether the server
    /// marks it read-only. Used to watch a tool for change.
    pub(crate) fn watched_tool(&self, server: &str, tool: &str) -> Option<(String, bool)> {
        let snapshot = self.cache.load();
        let name = snapshot
            .routes
            .iter()
            .find(|(_, (route_server, route_tool))| route_server == server && route_tool == tool)
            .map(|(name, _)| name.clone())?;
        let read_only = snapshot.safe_to_repeat(&name);
        Some((name, read_only))
    }

    /// Call a tool by its prefixed name, routing to the correct upstream server.
    ///
    /// Applies: health gate → circuit breaker → semaphore → timeout.
    /// On a session or transport error the server is reconnected. The call
    /// is sent again only when it cannot have reached the server, or when
    /// the server declares the tool read-only or idempotent.
    pub async fn call_tool(
        &self,
        tool_name: &str,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Result<CallToolResult, McpError> {
        self.call_tool_with_context(tool_name, arguments, None, None)
            .await
    }

    pub async fn call_tool_with_context(
        &self,
        tool_name: &str,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        progress_token: Option<ProgressToken>,
        downstream: Option<DownstreamCallContext>,
    ) -> Result<CallToolResult, McpError> {
        match self
            .call_tool_inner(
                tool_name,
                ToolRoundInput {
                    arguments,
                    input_responses: None,
                    request_state: None,
                    expected_route: None,
                },
                progress_token,
                downstream,
                CallKind::Direct,
                None,
            )
            .await?
        {
            CallToolResponse::Complete(result) => Ok(result),
            CallToolResponse::InputRequired(_) => {
                Err(crate::protocol::ProtocolOutcome::UnsupportedBridge
                    .into_error(crate::protocol::ProtocolEra::Legacy))
            }
            CallToolResponse::Task(_) => Err(McpError::internal_error(
                "unexpected task response from synchronous tool call".to_string(),
                None,
            )),
            _ => Err(McpError::internal_error(
                "unsupported response from synchronous tool call".to_string(),
                None,
            )),
        }
    }

    /// Execute one MCP 2026 tools/call round without automatically fulfilling
    /// input requests. Continuation fields are forwarded byte-for-byte to the
    /// same routed upstream; callers must enforce era and ownership policy.
    pub async fn call_tool_round_with_context(
        &self,
        mut params: CallToolRequestParams,
        progress_token: Option<ProgressToken>,
        downstream: Option<DownstreamCallContext>,
    ) -> Result<CallToolResponse, McpError> {
        let context = downstream.clone().ok_or_else(|| {
            McpError::internal_error("modern tool round requires downstream context", None)
        })?;
        if PlugTool::named(params.name.as_ref()).is_some() {
            if params.input_responses.is_some() || params.request_state.is_some() {
                return Err(crate::protocol::ProtocolOutcome::UnsupportedBridge
                    .into_error(context.protocol_era));
            }
            return self
                .call_tool_inner(
                    params.name.as_ref(),
                    ToolRoundInput {
                        arguments: params.arguments,
                        input_responses: None,
                        request_state: None,
                        expected_route: None,
                    },
                    progress_token,
                    downstream,
                    CallKind::Direct,
                    None,
                )
                .await;
        }
        let (route, _) = self.tool_route_identity(params.name.as_ref())?;
        let lease = self.begin_round(
            &context,
            route.clone(),
            continuations::canonical_tool_request_digest(&params),
            continuations::ContinuationKind::NativeToolRound,
            params.input_responses.as_ref(),
            &mut params.request_state,
        )?;
        let response = self
            .call_tool_inner(
                params.name.as_ref(),
                ToolRoundInput {
                    arguments: params.arguments,
                    input_responses: params.input_responses,
                    request_state: params.request_state,
                    expected_route: Some(route.clone()),
                },
                progress_token,
                downstream,
                CallKind::Direct,
                None,
            )
            .await?;

        let CallToolResponse::InputRequired(mut input_required) = response else {
            return Ok(response);
        };
        context.ensure_principal_lifecycle_active()?;
        let (current_route, _) = self.tool_route_identity(params.name.as_ref())?;
        if current_route != route {
            return Err(crate::protocol::ProtocolOutcome::ExpiredContinuation
                .into_error(context.protocol_era));
        }
        self.park_round(&context, lease, &mut input_required)?;
        Ok(CallToolResponse::InputRequired(input_required))
    }

    fn begin_round(
        &self,
        context: &DownstreamCallContext,
        route: RouteIdentity,
        request_digest: [u8; 32],
        kind: continuations::ContinuationKind,
        responses: Option<&InputResponses>,
        state: &mut Option<String>,
    ) -> Result<NativeRound, McpError> {
        let binding = context.principal.as_ref().map(|principal| {
            continuations::ContinuationBinding::new(
                principal,
                request_digest,
                &format!("{}\0{}", route.server_id, route.original_name),
                route.route_generation,
                kind,
            )
        });
        let mut round = 1;
        let mut chain_expires_at = std::time::Instant::now() + MRTR_CHAIN_TTL;
        let mut reservation = None;

        let single_round = context.single_round_tools()
            && matches!(kind, continuations::ContinuationKind::NativeToolRound);
        if responses.is_some() || state.is_some() {
            if single_round {
                return Err(crate::protocol::ProtocolOutcome::UnsupportedBridge
                    .into_error(context.protocol_era));
            }
            context.authorize_continuation()?;
            context.ensure_principal_lifecycle_active()?;
            let binding = binding.as_ref().ok_or_else(|| {
                crate::protocol::ProtocolOutcome::AuthorizationRequired
                    .into_error(context.protocol_era)
            })?;
            let token = state.as_deref().ok_or_else(|| {
                crate::protocol::ProtocolOutcome::ExpiredContinuation
                    .into_error(context.protocol_era)
            })?;
            let consumed = self
                .continuation_registry
                .consume(token, binding)
                .map_err(|error| error.protocol_outcome().into_error(context.protocol_era))?;
            let parked = consumed.value;
            reservation = Some(consumed.reservation);
            if parked.route != route {
                return Err(crate::protocol::ProtocolOutcome::ExpiredContinuation
                    .into_error(context.protocol_era));
            }
            if parked.round >= MRTR_MAX_ROUNDS {
                return Err(crate::protocol::ProtocolOutcome::QuotaExceeded
                    .into_error(context.protocol_era));
            }
            if parked.chain_expires_at <= std::time::Instant::now() {
                return Err(crate::protocol::ProtocolOutcome::ExpiredContinuation
                    .into_error(context.protocol_era));
            }
            round = parked.round + 1;
            chain_expires_at = parked.chain_expires_at;
            let current_upstream = self
                .server_manager
                .get_upstream(&route.server_id)
                .ok_or_else(|| {
                    crate::protocol::ProtocolOutcome::ExpiredContinuation
                        .into_error(context.protocol_era)
                })?;
            if !Arc::ptr_eq(&current_upstream, &parked.upstream) {
                return Err(crate::protocol::ProtocolOutcome::ExpiredContinuation
                    .into_error(context.protocol_era));
            }
            let responses = responses.ok_or_else(|| {
                crate::protocol::ProtocolOutcome::ExpiredContinuation
                    .into_error(context.protocol_era)
            })?;
            continuations::validate_input_responses(&parked.input_requests, responses)
                .map_err(|error| error.protocol_outcome().into_error(context.protocol_era))?;
            *state = parked.upstream_request_state;
        } else if !single_round
            && self
                .server_manager
                .get_upstream(&route.server_id)
                .is_some_and(|upstream| {
                    upstream.protocol_era == crate::protocol::ProtocolEra::Modern
                })
        {
            context.authorize_continuation()?;
            context.ensure_principal_lifecycle_active()?;
            let principal = context.principal.as_ref().ok_or_else(|| {
                crate::protocol::ProtocolOutcome::AuthorizationRequired
                    .into_error(context.protocol_era)
            })?;
            reservation = Some(
                self.continuation_registry
                    .reserve_at(principal, MRTR_MAX_BYTES, route.route_generation)
                    .map_err(|error| error.protocol_outcome().into_error(context.protocol_era))?,
            );
        }

        Ok(NativeRound {
            binding,
            reservation,
            route,
            round,
            chain_expires_at,
        })
    }

    fn park_round(
        &self,
        context: &DownstreamCallContext,
        lease: NativeRound,
        input_required: &mut InputRequiredResult,
    ) -> Result<(), McpError> {
        context.ensure_principal_lifecycle_active()?;
        let NativeRound {
            binding,
            reservation,
            route,
            round,
            chain_expires_at,
        } = lease;
        let binding = binding.ok_or_else(|| {
            crate::protocol::ProtocolOutcome::AuthorizationRequired.into_error(context.protocol_era)
        })?;
        let input_requests = input_required.input_requests.clone().unwrap_or_default();
        if input_requests.is_empty()
            || input_requests.values().any(|request| {
                !matches!(
                    request,
                    InputRequest::Elicitation(_)
                        | InputRequest::CreateMessage(_)
                        | InputRequest::ListRoots(_)
                )
            })
        {
            return Err(crate::protocol::ProtocolOutcome::UnsupportedBridge
                .into_error(context.protocol_era));
        }
        if let Some(caps) = &context.round_capabilities {
            for request in input_requests.values() {
                let mut required = ClientCapabilities::default();
                match request {
                    InputRequest::Elicitation(_) if caps.elicitation.is_none() => {
                        required.elicitation = Some(ElicitationCapability::new())
                    }
                    InputRequest::CreateMessage(_) if caps.sampling.is_none() => {
                        required.sampling = Some(SamplingCapability::default())
                    }
                    InputRequest::ListRoots(_) if caps.roots.is_none() => {
                        required.roots = Some(RootsCapabilities::default())
                    }
                    _ => continue,
                }
                return Err(McpError::missing_required_client_capability(required));
            }
        }
        if continuations::exceeds_continuation_limits(
            input_required.request_state.as_deref(),
            input_requests.len(),
            input_required,
        ) {
            return Err(McpError::invalid_request(
                "upstream multi-round response exceeds Plug's bounded continuation limits",
                None,
            ));
        }
        let reservation = reservation.ok_or_else(|| {
            crate::protocol::ProtocolOutcome::UnsupportedBridge.into_error(context.protocol_era)
        })?;
        let upstream = self
            .server_manager
            .get_upstream(&route.server_id)
            .filter(|upstream| upstream.generation() == route.upstream_generation)
            .ok_or_else(|| {
                crate::protocol::ProtocolOutcome::ExpiredContinuation
                    .into_error(context.protocol_era)
            })?;
        #[cfg(test)]
        if let Some(gate) = self
            .continuation_insert_gate
            .lock()
            .expect("continuation insert gate mutex poisoned")
            .clone()
        {
            gate.entered.wait();
            gate.release.wait();
        }
        let token = self
            .continuation_registry
            .insert_reserved(
                binding,
                NativeContinuation {
                    upstream_request_state: input_required.request_state.take(),
                    input_requests,
                    route,
                    upstream,
                    round,
                    chain_expires_at,
                },
                reservation,
            )
            .map_err(|error| error.protocol_outcome().into_error(context.protocol_era))?;
        input_required.request_state = Some(token);
        Ok(())
    }

    /// Route one tool call to its server and wait for the answer. Every
    /// tool call, a task's and a task create's included, runs through here,
    /// so the health gate, circuit breaker, call slots, timeout, metrics,
    /// result sanitizing and the resend rule apply to each the same way.
    /// A safe resend after reconnect inherits the original deadline.
    fn call_tool_inner<'a>(
        &'a self,
        tool_name: &'a str,
        round: ToolRoundInput,
        progress_token: Option<ProgressToken>,
        downstream: Option<DownstreamCallContext>,
        kind: CallKind,
        retry_deadline: Option<tokio::time::Instant>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<CallToolResponse, McpError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let started = tokio::time::Instant::now();
            let is_retry = retry_deadline.is_some();
            // A task's answer stays in this process's task store, so a daemon
            // swap gains nothing by waiting for it.
            let _in_flight = (!kind.is_task()).then(|| self.track_call());
            // Every way to call a tool ends here, the invoke wrapper included,
            // so this is where a per-client block cannot be stepped around.
            self.ensure_client_may_use_tool(downstream.as_ref(), tool_name)?;
            let selected = downstream
                .as_ref()
                .and_then(|ctx| ctx.selected_server.as_deref());
            if selected.is_none()
                && let Some(plug_tool) = PlugTool::named(tool_name)
            {
                if !self.meta_tool_visible_for_call(plug_tool, downstream.as_ref()) {
                    return Err(McpError::from(ProtocolError::ToolNotFound {
                        tool_name: tool_name.to_string(),
                    }));
                }
                return match plug_tool {
                    PlugTool::ListServers => {
                        Ok(self.handle_list_servers(downstream.as_ref()).into())
                    }
                    PlugTool::ListTools => self
                        .handle_list_tools(round.arguments.clone(), downstream.as_ref())
                        .map(Into::into),
                    PlugTool::SearchTools => self
                        .handle_search_tools(round.arguments.clone(), downstream.as_ref())
                        .map(Into::into),
                    PlugTool::InvokeTool => self
                        .handle_invoke_tool(round.arguments.clone(), progress_token, downstream)
                        .await
                        .map(Into::into),
                };
            }

            let cache = self.cache.load_full();
            let (server_id, original_name) = cache.resolve_route(tool_name).ok_or_else(|| {
                McpError::from(ProtocolError::ToolNotFound {
                    tool_name: tool_name.to_string(),
                })
            })?;

            // The route may have changed between discovery and dispatch.
            if selected.is_some_and(|server| server != server_id.as_str()) {
                return Err(McpError::invalid_params("unknown server tool", None));
            }
            let server_id = server_id.clone();
            let original_name = original_name.to_string();
            let safe_to_repeat = cache.may_resend(tool_name);
            drop(cache);

            if selected.is_none() && matches!(kind, CallKind::Direct) {
                self.ensure_lazy_tool_loaded_for_direct_call(downstream.as_ref(), tool_name)?;
            }

            let era = downstream
                .as_ref()
                .map(|context| context.protocol_era)
                .unwrap_or(crate::protocol::ProtocolEra::Legacy);

            // Health gate — auth failure is actionable and must not be
            // flattened into a generic availability failure. The existing
            // outcome encoding tells clients not to retry until they have
            // re-authorized, without returning any credential material.
            let health = self.server_manager.health(&server_id);
            if let Some(outcome) = health.and_then(health_gate_outcome) {
                return Err(outcome.into_error(era));
            }

            if let Some(cb) = self.server_manager.circuit_breaker(&server_id) {
                cb.call_allowed().map_err(|_: CircuitBreakerError| {
                    McpError::from(ProtocolError::ServerUnavailable {
                        server_id: server_id.clone(),
                    })
                })?;
            }

            let unavailable = || {
                McpError::from(ProtocolError::ServerUnavailable {
                    server_id: server_id.clone(),
                })
            };
            let slot_wait = Duration::from_secs(
                self.server_manager
                    .get_upstream(&server_id)
                    .ok_or_else(unavailable)?
                    .config
                    .call_timeout_secs,
            );

            let deadline = retry_deadline
                .or_else(|| started.checked_add(slot_wait))
                .ok_or_else(|| {
                    McpError::internal_error("configured call timeout exceeds clock range", None)
                })?;
            let timed_out = || {
                McpError::from(ProtocolError::Timeout {
                    duration: slot_wait,
                })
            };
            let cancelled = downstream
                .as_ref()
                .filter(|_| kind.downstream_cancels())
                .map(|ctx| ctx.cancellation.clone())
                .unwrap_or_default();

            let call_id = next_call_id();
            let trace_id = downstream
                .as_ref()
                .map(|context| Arc::clone(&context.trace_id))
                .unwrap_or_else(|| Arc::from(new_trace_id()));
            let extension_meta = downstream
                .as_ref()
                .and_then(|context| context.extension_envelope.as_ref())
                .and_then(ExtensionEnvelope::to_meta);

            let mut upstream_params = CallToolRequestParams::new(original_name.clone());
            if let Some(ref args) = round.arguments {
                upstream_params = upstream_params.with_arguments(args.clone());
            }
            upstream_params.input_responses = round.input_responses.clone();
            upstream_params.request_state = round.request_state.clone();
            let downstream_progress_token = progress_token.clone();
            if let Some(meta) = extension_meta.clone() {
                merge_call_extension_meta(&mut upstream_params, meta);
            }

            let request = if matches!(kind, CallKind::CreateTask) {
                upstream_params
                    .meta
                    .get_or_insert_with(Default::default)
                    .insert(
                        crate::protocol::LEGACY_TASK_REQUEST_KEY.to_string(),
                        serde_json::json!({}),
                    );
                let params =
                    crate::legacy_tasks::call_tool_params(upstream_params).map_err(|error| {
                        McpError::internal_error(
                            format!("failed to serialize legacy task-wrapped tool call: {error}"),
                            None,
                        )
                    })?;
                crate::legacy_tasks::request("tools/call", Some(params))
            } else {
                ClientRequest::CallToolRequest(CallToolRequest::new(upstream_params))
            };

            struct ActiveCallGuard<'a> {
                router: &'a ToolRouter,
                call_id: u64,
                armed: bool,
            }
            impl<'a> ActiveCallGuard<'a> {
                fn disarm(&mut self) {
                    self.armed = false;
                }
            }
            impl Drop for ActiveCallGuard<'_> {
                fn drop(&mut self) {
                    if self.armed {
                        self.router.remove_active_call(self.call_id);
                    }
                }
            }
            let mut active_call_guard = None;
            if let Some(call_context) = downstream.clone().filter(|_| kind.downstream_cancels()) {
                self.register_active_call(
                    call_id,
                    ActiveCallRecord {
                        downstream: call_context,
                        upstream_server_id: server_id.clone(),
                        upstream_request_id: None,
                        downstream_progress_token: downstream_progress_token.clone(),
                        // RMCP owns the outgoing token provider and replaces
                        // any token on the request. Record the actual token
                        // from `RequestHandle` immediately after send.
                        upstream_progress_token: None,
                        pending_cancel_reason: None,
                    },
                )?;
                active_call_guard = Some(ActiveCallGuard {
                    router: self,
                    call_id,
                    armed: true,
                });
            }

            // A server whose connection already ended (its process exited
            // between calls) is reconnected before the call is sent. Nothing
            // has left Plug yet, so this can never run a tool twice. A failed
            // reconnect falls through to the ordinary unavailable error.
            if !is_retry
                && self
                    .server_manager
                    .get_upstream(&server_id)
                    .is_some_and(|upstream| upstream.client.is_transport_closed())
            {
                tracing::info!(
                    server = %server_id,
                    tool = %original_name,
                    call_id,
                    "server connection had ended; reconnecting before the call"
                );
                if let Err(error) =
                    tokio::time::timeout_at(deadline, self.reconnect_server_now(&server_id))
                        .await
                        .map_err(|_| timed_out())?
                {
                    tracing::warn!(server = %server_id, error = %error, "reconnect before the call failed");
                }
            }

            // Reserve the downstream key before waiting for upstream
            // concurrency. A duplicate modern request must be rejected while
            // the first is queued or executing, rather than waiting for the
            // semaphore and becoming a second side effect after the first
            // call unregisters.
            let queued = tokio::time::Instant::now();
            let permit = if let Some(sem) = self.server_manager.call_slots(&server_id) {
                let busy = || {
                    McpError::from(ProtocolError::ServerBusy {
                        server_id: server_id.clone(),
                    })
                };
                let permit = match Arc::clone(&sem).try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(tokio::sync::TryAcquireError::Closed) => return Err(unavailable()),
                    Err(tokio::sync::TryAcquireError::NoPermits) => {
                        let principal = downstream
                            .as_ref()
                            .and_then(|ctx| ctx.principal.clone())
                            .unwrap_or_else(|| {
                                crate::downstream_identity::quota_principal_for_anonymous(
                                    downstream
                                        .as_ref()
                                        .map_or("local", |ctx| ctx.client_id.as_ref()),
                                )
                            });
                        let _waiting = self
                            .admission_quotas
                            .try_acquire(
                                &principal,
                                crate::admission::QuotaResource::QueuedToolCalls,
                                1,
                            )
                            .map_err(|_| busy())?;
                        // Tokio grants these permits FIFO. Cancellation drops both reservations.
                        tokio::select! {
                            biased;
                            _ = cancelled.cancelled() => return Err(crate::protocol::ProtocolOutcome::Cancelled.into_error(era)),
                            _ = tokio::time::sleep_until(deadline) => return Err(busy()),
                            result = sem.acquire_owned() => result.map_err(|_| unavailable())?,
                        }
                    }
                };
                Some(permit)
            } else {
                None
            };
            let queue_ms = queued.elapsed().as_millis() as u64;
            if cancelled.is_cancelled() {
                return Err(crate::protocol::ProtocolOutcome::Cancelled.into_error(era));
            }
            if let Some(context) = &downstream {
                context.ensure_principal_lifecycle_active()?;
            }
            self.ensure_client_may_use_tool(downstream.as_ref(), tool_name)?;

            // Resolve the live peer only after the queue wait. A reconnect may
            // replace the upstream while this call is waiting for a permit;
            // retaining the pre-wait peer would dispatch onto the retired
            // session. Continuations also need their route checked against the
            // connection that will actually receive the resumed call.
            // Reserve this generation before looking it up. A Slack promotion
            // must either see this reservation or publish before the lookup.
            let mut slack_call =
                (server_id == "slack").then(|| self.server_manager.begin_slack_call());
            let upstream = self
                .server_manager
                .get_upstream(&server_id)
                .ok_or_else(unavailable)?;
            // The upstream may have reconnected in another era since the task
            // was admitted.
            if matches!(kind, CallKind::Task(_)) && !task_can_carry(Some(upstream.protocol_era)) {
                return Err(crate::protocol::ProtocolOutcome::UnsupportedBridge.into_error(era));
            }

            if let Some(expected) = &round.expected_route {
                let (actual, _) = self.tool_route_identity(tool_name)?;
                if actual != *expected {
                    return Err(
                        crate::protocol::ProtocolOutcome::ExpiredContinuation.into_error(era)
                    );
                }
            }

            let timeout_duration = Duration::from_secs(upstream.config.call_timeout_secs);
            let transport_type = upstream.config.transport.clone();
            let peer = upstream.client.peer().clone();
            // Held until the call is answered. A server replaced meanwhile,
            // as a token refresh does, retires its old connection at once
            // when nothing else holds it, which cut this call off.
            let _held_through_the_call = upstream;

            // No `options.timeout`: rmcp's timeout path cancels through an
            // unbounded `send_notification`, so a wedged sink would hang the
            // call forever. The bounds are the `tokio::time::timeout`s below,
            // the answer's paired with a cancel bounded on its own. rmcp's
            // peer channel is bounded too, so sending can wait before a
            // request id exists to cancel.
            let mut options = PeerRequestOptions::default();
            options.meta = extension_meta.clone().map(RequestMetaObject);
            let single_round = downstream
                .as_ref()
                .is_none_or(DownstreamCallContext::single_round_tools);
            if _held_through_the_call.protocol_era == crate::protocol::ProtocolEra::Modern {
                // rmcp otherwise sends Plug's own interactive capabilities.
                let caps = if single_round {
                    Some(ClientCapabilities::default())
                } else {
                    downstream
                        .as_ref()
                        .and_then(|ctx| ctx.round_capabilities.as_deref())
                        .cloned()
                };
                if let Some(caps) = caps {
                    options
                        .meta
                        .get_or_insert_with(Default::default)
                        .set_client_capabilities(caps);
                }
            }
            // rmcp puts its own progress token on every request it sends;
            // `request_progress_token` below is the one to map back.
            let sending = tokio::time::Instant::now();
            if sending >= deadline {
                return Err(timed_out());
            }
            if let Some(call) = &mut slack_call {
                call.sending();
            }
            let RequestHandle {
                mut rx,
                id: upstream_request_id,
                peer: request_peer,
                progress_token: request_progress_token,
                ..
            } = answer_within(
                deadline - sending,
                peer.send_cancellable_request(request, options),
            )
            .await
            .inspect_err(|_| {
                if let Some(ref mut guard) = active_call_guard {
                    guard.disarm();
                }
                self.remove_active_call(call_id);
            })?;

            match &kind {
                CallKind::Task(task_id) => {
                    self.record_task_request(
                        task_id,
                        &server_id,
                        &request_peer,
                        &upstream_request_id,
                        timeout_duration,
                    )
                    .await?;
                }
                CallKind::CreateTask => {}
                CallKind::Direct | CallKind::Invoked => {
                    self.attach_upstream_request_id(
                        call_id,
                        &server_id,
                        upstream_request_id.clone(),
                        downstream_progress_token
                            .as_ref()
                            .map(|_| request_progress_token),
                    );
                }
            }
            tracing::info!(
                call_id,
                trace_id = %trace_id,
                task_id = ?kind.task_id(),
                downstream_transport = ?downstream.as_ref().map(|context| context.transport),
                downstream_client = ?downstream.as_ref().map(|context| context.client_id.as_ref()),
                downstream_request_id = ?downstream.as_ref().map(|context| &context.request_id),
                upstream_request_id = ?upstream_request_id,
                server = %server_id,
                tool = %original_name,
                retry = is_retry,
                "proxy tool call started"
            );

            let send_ms = sending.elapsed().as_millis() as u64;
            let call_start = std::time::Instant::now();

            // The oneshot maps as rmcp's `await_response` maps it: a dropped
            // responder means the transport went away.
            let answer = tokio::time::timeout_at(deadline, &mut rx).await;
            let result = match answer {
                Ok(Ok(inner)) => inner,
                Ok(Err(_recv_error)) => Err(rmcp::service::ServiceError::TransportClosed),
                Err(_elapsed) => {
                    cancel_upstream_request(
                        &request_peer,
                        upstream_request_id.clone(),
                        RequestHandle::<RoleClient>::REQUEST_TIMEOUT_REASON,
                        Duration::from_secs(1).min(timeout_duration),
                    )
                    .await;
                    if matches!(kind, CallKind::CreateTask) {
                        tasks::spawn_late_task_reaper(
                            rx,
                            Arc::clone(&self.server_manager),
                            timeout_duration,
                            server_id.clone(),
                            Arc::clone(&trace_id),
                        );
                    }
                    Err(rmcp::service::ServiceError::Timeout {
                        timeout: timeout_duration,
                    })
                }
            };

            if let Some(call) = &mut slack_call
                && let Ok(ServerResult::CallToolResult(response)) = &result
                // An MCP reply can itself report an unresolved Slack write.
                && !response.structured_content.as_ref().is_some_and(|v| v["error"]["code"] == "outcome_unknown")
            {
                let prepare = round
                    .arguments
                    .as_ref()
                    .and_then(|args| args.get("action"))
                    .and_then(|action| action.as_str())
                    .is_some_and(|action| action.trim() == "prepare");
                call.answered(prepare);
            }

            drop(permit);

            // Metrics RAII: any early exit / panic after await still records a
            // failure unless a terminal arm settles the guard first.
            struct MetricsCallGuard<'a> {
                server_manager: &'a ServerManager,
                server_id: String,
                start: std::time::Instant,
                settled: bool,
            }
            impl MetricsCallGuard<'_> {
                fn settle(&mut self, ok: bool) {
                    if self.settled {
                        return;
                    }
                    let duration_ms = self.start.elapsed().as_millis() as u64;
                    self.server_manager
                        .record_call(&self.server_id, ok, duration_ms);
                    self.settled = true;
                }
            }
            impl Drop for MetricsCallGuard<'_> {
                fn drop(&mut self) {
                    self.settle(false);
                }
            }
            let mut metrics_guard = MetricsCallGuard {
                server_manager: &self.server_manager,
                server_id: server_id.clone(),
                start: call_start,
                settled: false,
            };
            let duration_ms = call_start.elapsed().as_millis() as u64;

            let cb = self.server_manager.circuit_breaker(&server_id);

            // Close out this attempt's ledgers: record the circuit breaker
            // outcome and call metrics when given, then drop the active-call
            // registration. `None` leaves that ledger untouched.
            let mut finish = |breaker_ok: Option<bool>, metrics_ok: Option<bool>| {
                if let (Some(ok), Some(cb)) = (breaker_ok, &cb) {
                    if ok {
                        cb.on_success();
                    } else {
                        cb.on_failure();
                    }
                }
                if let Some(ok) = metrics_ok {
                    metrics_guard.settle(ok);
                }
                if let Some(guard) = active_call_guard.as_mut() {
                    guard.disarm();
                }
                self.remove_active_call(call_id);
            };

            let lost = result.as_ref().err().and_then(LostSession::of);
            match result {
                Ok(answer) if matches!(kind, CallKind::CreateTask) => {
                    match crate::legacy_tasks::parse_create_result(answer) {
                        Ok(created) => {
                            finish(Some(true), Some(true));
                            tracing::info!(
                                call_id,
                                trace_id = %trace_id,
                                server = %server_id,
                                tool = %original_name,
                                task_id = %created.task.task_id,
                                duration_ms,
                                "proxy native upstream task created"
                            );
                            Ok(CallToolResponse::Task(rmcp::model::CreateTaskResult::new(
                                (&created.task).into(),
                            )))
                        }
                        Err(error) => {
                            finish(None, Some(false));
                            tracing::warn!(
                                call_id,
                                trace_id = %trace_id,
                                server = %server_id,
                                tool = %original_name,
                                %error,
                                "upstream answered a task-wrapped call without a legacy task"
                            );
                            Err(McpError::internal_error(
                                "upstream task-capable server returned an invalid legacy task response",
                                None,
                            ))
                        }
                    }
                }
                Ok(ServerResult::CallToolResult(mut response)) => {
                    // Sanitize before artifact serialization, cache/buffer
                    // decisions, IPC conversion, or downstream encoding.
                    outward_tool_result(&server_id, &mut response);
                    finish(Some(true), Some(true));
                    tracing::info!(
                        call_id,
                        trace_id = %trace_id,
                        server = %server_id,
                        tool = %original_name,
                        duration_ms,
                        queue_ms,
                        send_ms,
                        total_ms = started.elapsed().as_millis() as u64,
                        "proxy tool call completed"
                    );
                    if kind.is_task() {
                        // A task's result is spilled when it is fetched.
                        return Ok(response.into());
                    }
                    self.artifact_store
                        .maybe_spill_result_of(
                            Some((&server_id, &original_name)),
                            tool_name,
                            response,
                        )
                        .await
                        .map(Into::into)
                }
                Ok(ServerResult::InputRequiredResult(response)) => {
                    if single_round {
                        // Never replay a possibly effectful call or expose an
                        // upstream continuation to a client that cannot resume it.
                        finish(Some(true), Some(false));
                        return Err(
                            crate::protocol::ProtocolOutcome::UnsupportedBridge.into_error(era)
                        );
                    }
                    // A modern upstream completed this round and supplied its
                    // own continuation contract. Do not retain or replay the
                    // old request handle; the downstream retry is a new round.
                    finish(Some(true), Some(true));
                    tracing::info!(
                        call_id,
                        trace_id = %trace_id,
                        server = %server_id,
                        tool = %original_name,
                        duration_ms,
                        "proxy tool call round requires input"
                    );
                    Ok(CallToolResponse::InputRequired(response))
                }
                Err(_) if lost == Some(LostSession::MayHaveArrived) && !safe_to_repeat => {
                    // The connection dropped after the call was sent. The
                    // tool may have run, so Plug does not send it again: a
                    // second message or a second record is worse than an
                    // error. The server is reconnected for the next call.
                    tracing::warn!(
                        server = %server_id,
                        tool = %original_name,
                        call_id,
                        trace_id = %trace_id,
                        "server connection dropped mid-call; not sending the call again"
                    );
                    finish(None, Some(false));
                    self.reconnect_server_in_background(server_id.clone());
                    Err(McpError::internal_error(
                        format!(
                            "{server_id} disconnected before answering. The call may or may not have completed; check before trying again."
                        ),
                        None,
                    ))
                }
                Err(e)
                    if lost.is_some()
                        && !is_retry
                        && round.input_responses.is_none()
                        && round.request_state.is_none()
                        && round.expected_route.is_none() =>
                {
                    tracing::warn!(
                        server = %server_id,
                        tool = %original_name,
                        call_id,
                        trace_id = %trace_id,
                        "session error detected, attempting reconnect"
                    );
                    finish(None, None);

                    match tokio::time::timeout_at(deadline, self.reconnect_server_now(&server_id))
                        .await
                        .map_err(|_| timed_out())?
                    {
                        Ok(()) => {
                            tracing::info!(
                                server = %server_id,
                                call_id,
                                trace_id = %trace_id,
                                "reconnected, retrying tool call"
                            );
                            // Count the transient failure that triggered the
                            // reconnect so the degradation blip is visible; the
                            // retry below records its own (terminal) outcome.
                            metrics_guard.settle(false);
                        }
                        Err(_) => {
                            tracing::error!(
                                server = %server_id,
                                call_id,
                                trace_id = %trace_id,
                                "reconnect failed, returning original error"
                            );
                            if let Some(cb) = &cb {
                                cb.on_failure();
                            }
                            metrics_guard.settle(false);
                            return Err(map_service_error(e));
                        }
                    }

                    self.call_tool_inner(
                        tool_name,
                        round,
                        progress_token,
                        downstream,
                        kind,
                        Some(deadline),
                    )
                    .await
                }
                Err(rmcp::service::ServiceError::Timeout { timeout }) => {
                    tracing::error!(
                        server = %server_id,
                        tool = %original_name,
                        call_id,
                        trace_id = %trace_id,
                        timeout_secs = timeout.as_secs(),
                        "upstream tool call timed out"
                    );
                    finish(None, Some(false));

                    if matches!(transport_type, crate::config::TransportType::Stdio) {
                        self.reconnect_server_in_background(server_id.clone());
                    }

                    Err(McpError::from(ProtocolError::Timeout { duration: timeout }))
                }
                Err(e) => {
                    let error = map_service_error(e);
                    tracing::error!(
                        server = %server_id,
                        tool = %original_name,
                        call_id,
                        trace_id = %trace_id,
                        code = error.code.0,
                        "upstream tool call failed"
                    );
                    finish(Some(false), Some(false));
                    Err(error)
                }
                Ok(_) => {
                    // An unexpected upstream response is a terminal failure —
                    // record it like the other terminal branches.
                    finish(None, Some(false));
                    Err(McpError::internal_error(
                        "unexpected response type from upstream tool call",
                        None,
                    ))
                }
            }
        })
    }

    fn meta_tool_visible_for_call(
        &self,
        plug_tool: PlugTool,
        downstream: Option<&DownstreamCallContext>,
    ) -> bool {
        if is_disabled_tool(&self.disabled_tools.load(), plug_tool.name()) {
            return false;
        }

        let surface = downstream
            .map(|context| self.config.lazy_surface_for_client(context.client_type))
            .unwrap_or_else(|| self.config.lazy_surface_for_client(ClientType::Unknown));
        match surface {
            LazyToolSurface::Bridge => plug_tool == PlugTool::SearchTools,
            LazyToolSurface::LegacyMeta => true,
            LazyToolSurface::Standard | LazyToolSurface::Native => {
                self.cache.load().resolve_route(plug_tool.name()).is_some()
            }
        }
    }

    fn handle_list_servers(&self, downstream: Option<&DownstreamCallContext>) -> CallToolResult {
        let client_key = downstream.and_then(|context| context.client_key.as_deref());
        let snapshot = self.cache.load();
        let mut tool_counts: HashMap<&str, usize> = HashMap::new();
        for (tool_name, (server_id, _)) in snapshot.routes.iter() {
            if server_id != crate::tool_naming::INTERNAL_SERVER_ID
                && self.client_may_use_tool(client_key, tool_name)
            {
                *tool_counts.entry(server_id.as_str()).or_insert(0) += 1;
            }
        }

        let mut statuses = self.server_manager.server_statuses();
        statuses.retain(|status| self.client_may_use_server(client_key, &status.server_id));
        if statuses.is_empty() {
            return CallToolResult::success(vec![ContentBlock::text(
                "No upstream servers configured.",
            )]);
        }

        let mut lines = vec![format!("Servers ({})", statuses.len())];
        for status in statuses {
            let tool_count = tool_counts
                .get(status.server_id.as_str())
                .copied()
                .unwrap_or(0);
            lines.push(format!(
                "- {} (health: {:?}, tools: {})",
                status.server_id, status.health, tool_count
            ));
        }

        CallToolResult::success(vec![ContentBlock::text(lines.join("\n"))])
    }

    fn handle_list_tools(
        &self,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        downstream: Option<&DownstreamCallContext>,
    ) -> Result<CallToolResult, McpError> {
        let client_key = downstream.and_then(|context| context.client_key.as_deref());
        let server_filter = arguments
            .as_ref()
            .and_then(|args| args.get("server_id"))
            .and_then(|value| value.as_str())
            .map(|value| value.to_lowercase());
        let query = arguments
            .as_ref()
            .and_then(|args| args.get("query"))
            .and_then(|value| value.as_str())
            .map(|value| value.to_lowercase());
        let limit = arguments
            .as_ref()
            .and_then(|args| args.get("limit"))
            .and_then(|value| value.as_u64())
            .map(|value| value.min(100) as usize)
            .unwrap_or(25);

        let snapshot = self.cache.load();
        let mut matches = Vec::new();
        for tool in snapshot.tools_all.iter() {
            let Some((server_id, _)) = snapshot.routes.get(tool.name.as_ref()) else {
                continue;
            };
            if server_id == crate::tool_naming::INTERNAL_SERVER_ID {
                continue;
            }
            if !self.client_may_use_tool(client_key, tool.name.as_ref()) {
                continue;
            }
            if let Some(filter) = server_filter.as_ref()
                && server_id.to_lowercase() != *filter
            {
                continue;
            }
            if let Some(query) = query.as_ref() {
                let name = tool.name.to_lowercase();
                let desc = tool.description.as_deref().unwrap_or("").to_lowercase();
                if !name.contains(query) && !desc.contains(query) {
                    continue;
                }
            }
            matches.push((server_id.clone(), tool.clone()));
            if matches.len() >= limit {
                break;
            }
        }

        if matches.is_empty() {
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                "No tools matched the requested filters.",
            )]));
        }

        let mut lines = vec![format!("Tools ({})", matches.len())];
        for (server_id, tool) in matches {
            lines.push(format!("- {} (server: {})", tool.name, server_id));
            if let Some(desc) = tool.description.as_deref() {
                lines.push(format!("  {desc}"));
            }
        }

        Ok(CallToolResult::success(vec![ContentBlock::text(
            lines.join("\n"),
        )]))
    }

    /// Return the search index for `snapshot`, building it on first use.
    /// A racing search against an older snapshot builds its own index
    /// without replacing the cached one for the newer snapshot.
    fn search_index_for(&self, snapshot: &Arc<RouterSnapshot>) -> Arc<ToolSearchIndex> {
        let mut cached = self
            .search_index
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(index) = cached.as_ref()
            && index.is_for(snapshot)
        {
            return Arc::clone(index);
        }
        let index = Arc::new(ToolSearchIndex::build(snapshot));
        if Arc::ptr_eq(snapshot, &*self.cache.load()) {
            *cached = Some(Arc::clone(&index));
        }
        index
    }

    /// Handle the `plug__search_tools` meta-tool call.
    fn handle_search_tools(
        &self,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        downstream: Option<&DownstreamCallContext>,
    ) -> Result<CallToolResult, McpError> {
        let query = arguments
            .as_ref()
            .and_then(|args| args.get("query"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();

        if query.is_empty() {
            return self.json_tool_result(serde_json::json!({
                "matches": [],
                "error": "query is required"
            }));
        }
        let tokens = tokenize_search_query(&query);
        if tokens.is_empty() {
            return self.json_tool_result(serde_json::json!({
                "matches": [],
                "error": "query must include searchable text"
            }));
        }
        let mut queries = vec![(tokens.join(" "), tokens)];
        if let Some(extra) = arguments.as_ref().and_then(|a| a.get("additional_queries")) {
            let items = extra.as_array().filter(|v| v.len() <= 3).ok_or_else(|| {
                McpError::invalid_params("expected up to three additional queries", None)
            })?;
            for item in items {
                let value = item
                    .as_str()
                    .filter(|s| s.chars().count() <= 256)
                    .ok_or_else(|| {
                        McpError::invalid_params("expected a query of at most 256 characters", None)
                    })?;
                let terms = tokenize_search_query(value);
                if terms.is_empty() {
                    return Err(McpError::invalid_params("empty additional query", None));
                }
                if !queries.iter().any(|(_, t)| *t == terms) {
                    queries.push((terms.join(" "), terms));
                }
            }
        }
        let scope = arguments
            .as_ref()
            .and_then(|a| a.get("server_id"))
            .map(|v| {
                v.as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| McpError::invalid_params("expected a server ID", None))
            })
            .transpose()?;

        let limit = arguments
            .as_ref()
            .and_then(|args| args.get("limit"))
            .and_then(|value| value.as_u64())
            .map(|value| value.min(BRIDGE_SEARCH_RESULT_MAX as u64) as usize)
            .unwrap_or(5);
        let client_key = downstream.and_then(|context| context.client_key.as_deref());
        let snapshot = self.cache.load_full();
        let access = self.client_access.load();
        let policy = client_key.and_then(|key| access.get(key));
        let index = self.search_index_for(&snapshot);
        let mut groups = vec![Vec::new(); queries.len()];
        for entry in &index.entries {
            if scope.is_some_and(|id| id != entry.server_id)
                || policy.is_some_and(|rules| {
                    !rules.permits_tool(&snapshot, &entry.tool_name, &self.config.prefix_delimiter)
                })
            {
                continue;
            }
            for ((phrase, terms), group) in queries.iter().zip(&mut groups) {
                if let Some(score) = score_normalized_match(&entry.text, phrase, terms) {
                    group.push((score, entry.server_id.as_str(), entry.tool_name.as_str()));
                }
            }
        }
        for group in &mut groups {
            let order = |a: &(i64, &str, &str), b: &(i64, &str, &str)| {
                b.0.cmp(&a.0).then_with(|| a.2.cmp(b.2))
            };
            if group.len() > limit {
                group.select_nth_unstable_by(limit, order);
                group.truncate(limit);
            }
            group.sort_unstable_by(order);
        }
        let mut ranked = Vec::with_capacity(limit);
        let mut groups: Vec<_> = groups.into_iter().map(Vec::into_iter).collect();
        while ranked.len() < limit {
            let before = ranked.len();
            for group in &mut groups {
                if let Some(hit) =
                    group.find(|hit| !ranked.iter().any(|&(_, _, name)| name == hit.2))
                {
                    ranked.push(hit);
                    if ranked.len() == limit {
                        break;
                    }
                }
            }
            if ranked.len() == before {
                break;
            }
        }

        let bridge = downstream.is_some_and(|ctx| {
            matches!(
                self.config.lazy_surface_for_client(ctx.client_type),
                LazyToolSurface::Bridge
            )
        });
        let include_schemas = !bridge
            || arguments
                .as_ref()
                .and_then(|args| args.get("include_schemas"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
        let mut matches = Vec::new();
        let mut tools = Vec::new();
        let mut available_tools = Vec::new();
        for (score, server_id, tool_name) in ranked {
            let Some(tool) = snapshot.tool_by_name(tool_name) else {
                continue;
            };
            let canonical_name = tool.name.to_string();
            let description = tool.description.as_deref().unwrap_or("");
            let mut hit =
                serde_json::json!({"name":canonical_name,"server_id":server_id,"score":score});
            if !include_schemas && description.len() > 384 {
                let mut end = 384;
                while !description.is_char_boundary(end) {
                    end -= 1;
                }
                hit["description"] = serde_json::json!(&description[..end]);
                hit["description_truncated"] = serde_json::json!(true);
            } else {
                hit["description"] = serde_json::json!(description);
            }
            matches.push(hit);
            available_tools.push(canonical_name);
            if include_schemas {
                tools.push(tool.clone());
            }
        }
        drop(snapshot);

        let mut newly_loaded_tools = Vec::new();
        let mut evicted_tools = Vec::new();
        let mut visible_set_changed = false;
        if let Some(downstream) = downstream
            && matches!(
                self.config.lazy_surface_for_client(downstream.client_type),
                LazyToolSurface::Bridge
            )
            && !available_tools.is_empty()
        {
            let session_key = self.lazy_session_key_from_context(Some(downstream))?;
            let mut loaded = self.lazy_working_sets.entry(session_key).or_default();

            for tool_name in &available_tools {
                if let Some(position) = loaded.iter().position(|name| name == tool_name) {
                    loaded.remove(position);
                } else {
                    newly_loaded_tools.push(tool_name.clone());
                }
                loaded.push_back(tool_name.clone());
            }
            while loaded.len() > BRIDGE_WORKING_SET_MAX_TOOLS {
                if let Some(evicted) = loaded.pop_front() {
                    evicted_tools.push(evicted);
                }
            }
            visible_set_changed = !newly_loaded_tools.is_empty() || !evicted_tools.is_empty();
            drop(loaded);
            if visible_set_changed {
                self.publish_protocol_notification(ProtocolNotification::ToolListChangedFor {
                    target: downstream.notification_target(),
                });
            }
        }

        if !include_schemas {
            return self.json_tool_result(serde_json::json!({
                "matches": matches,
                "evicted_tools": evicted_tools,
                "next_step": "Use the loaded tools directly. Request include_schemas only if your client cannot refresh tools/list."
            }));
        }
        self.json_tool_result(serde_json::json!({
            "matches": matches,
            "tools": tools,
            "available_tools": available_tools,
            "newly_loaded_tools": newly_loaded_tools,
            "evicted_tools": evicted_tools,
            "working_set_limit": BRIDGE_WORKING_SET_MAX_TOOLS,
            "visible_set_changed": visible_set_changed,
            "next_step": "Call the best matching tool directly by name.",
        }))
    }

    fn handle_invoke_tool<'a>(
        &'a self,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        progress_token: Option<ProgressToken>,
        downstream: Option<DownstreamCallContext>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<CallToolResult, McpError>> + Send + 'a>,
    > {
        Box::pin(async move {
            let args = arguments.ok_or_else(|| {
                McpError::from(ProtocolError::InvalidRequest {
                    detail: "plug__invoke_tool requires arguments".to_string(),
                })
            })?;
            let target = args
                .get("tool_name")
                .and_then(|value| value.as_str())
                .ok_or_else(|| {
                    McpError::from(ProtocolError::InvalidRequest {
                        detail: "plug__invoke_tool requires a string tool_name".to_string(),
                    })
                })?;
            if PlugTool::named(target).is_some() {
                return Err(McpError::from(ProtocolError::InvalidRequest {
                    detail: "plug__invoke_tool cannot invoke plug meta-tools".to_string(),
                }));
            }

            let forwarded_arguments = args
                .get("arguments")
                .and_then(|value| value.as_object())
                .cloned();

            if let Some(context) = downstream.as_ref() {
                self.ensure_tool_round_supported(target, context, false, false)?;
                if !context.single_round_tools() {
                    let (route, _) = self.tool_route_identity(target)?;
                    if self
                        .server_manager
                        .get_upstream(&route.server_id)
                        .is_some_and(|upstream| {
                            upstream.protocol_era == crate::protocol::ProtocolEra::Modern
                        })
                    {
                        // `plug__invoke_tool` returns a legacy-shaped complete
                        // result and has nowhere to carry requestState/inputRequests.
                        // Modern callers must use the direct route for native rounds.
                        return Err(crate::protocol::ProtocolOutcome::UnsupportedBridge
                            .into_error(context.protocol_era));
                    }
                }
            }

            self.call_tool_inner(
                target,
                ToolRoundInput {
                    arguments: forwarded_arguments,
                    input_responses: None,
                    request_state: None,
                    expected_route: None,
                },
                progress_token,
                downstream,
                CallKind::Invoked,
                None,
            )
            .await
            .and_then(|response| match response {
                CallToolResponse::Complete(result) => Ok(result),
                CallToolResponse::InputRequired(_) => {
                    Err(crate::protocol::ProtocolOutcome::UnsupportedBridge
                        .into_error(crate::protocol::ProtocolEra::Legacy))
                }
                CallToolResponse::Task(_) => Err(McpError::internal_error(
                    "unexpected task response from plug__invoke_tool".to_string(),
                    None,
                )),
                _ => Err(McpError::internal_error(
                    "unsupported response from plug__invoke_tool".to_string(),
                    None,
                )),
            })
        })
    }

    fn lazy_session_key_from_context(
        &self,
        downstream: Option<&DownstreamCallContext>,
    ) -> Result<String, McpError> {
        let Some(downstream) = downstream else {
            return Err(McpError::from(ProtocolError::InvalidRequest {
                detail: "lazy tool working-set actions require a downstream session".to_string(),
            }));
        };
        Ok(downstream
            .transport
            .lazy_session_key(downstream.client_id.as_ref()))
    }

    fn json_tool_result(&self, value: serde_json::Value) -> Result<CallToolResult, McpError> {
        let text = serde_json::to_string(&value)
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    fn ensure_lazy_tool_loaded_for_direct_call(
        &self,
        downstream: Option<&DownstreamCallContext>,
        tool_name: &str,
    ) -> Result<(), McpError> {
        let Some(downstream) = downstream else {
            return Ok(());
        };
        if !matches!(
            self.config.lazy_surface_for_client(downstream.client_type),
            LazyToolSurface::Bridge
        ) {
            return Ok(());
        }
        let session_key = downstream
            .transport
            .lazy_session_key(downstream.client_id.as_ref());
        let Some(mut loaded) = self.lazy_working_sets.get_mut(&session_key) else {
            return Err(McpError::from(ProtocolError::InvalidRequest {
                detail: format!(
                    "{tool_name} is hidden in this lazy tool session; call plug__search_tools first"
                ),
            }));
        };
        if let Some(position) = loaded
            .iter()
            .position(|loaded_name| loaded_name.eq_ignore_ascii_case(tool_name))
        {
            if let Some(loaded_name) = loaded.remove(position) {
                loaded.push_back(loaded_name);
            }
            return Ok(());
        }
        Err(McpError::from(ProtocolError::InvalidRequest {
            detail: format!(
                "{tool_name} is hidden in this lazy tool session; call plug__search_tools first"
            ),
        }))
    }

    pub fn server_manager(&self) -> &Arc<ServerManager> {
        &self.server_manager
    }

    /// A router over a new server manager whose servers report to it, with
    /// no runtime behind it.
    #[cfg(test)]
    pub(crate) fn linked(config: RouterConfig) -> Arc<Self> {
        Arc::new_cyclic(|router: &Weak<Self>| {
            let events: Weak<dyn crate::server::UpstreamEvents> = router.clone();
            Self::new(Arc::new(ServerManager::reporting_to(events)), config)
        })
    }
}

#[async_trait::async_trait]
impl crate::server::UpstreamEvents for ToolRouter {
    fn list_roots(&self) -> ListRootsResult {
        self.list_roots_union()
    }

    async fn elicit(
        &self,
        server: &str,
        request_id: RequestId,
        request: ElicitRequestParams,
    ) -> Result<ElicitResult, McpError> {
        self.bridge_for_upstream_request(server, &request_id)?
            .create_elicitation(request)
            .await
    }

    async fn create_message(
        &self,
        server: &str,
        request_id: RequestId,
        request: CreateMessageRequestParams,
    ) -> Result<CreateMessageResult, McpError> {
        self.bridge_for_upstream_request(server, &request_id)?
            .create_message(request)
            .await
    }

    fn catalog_changed(self: Arc<Self>) {
        self.schedule_catalog_refresh();
    }

    fn progress(&self, server: &str, params: ProgressNotificationParam) {
        self.route_upstream_progress(server, params);
    }

    fn cancelled(&self, server: &str, params: CancelledNotificationParam) {
        self.route_upstream_cancelled(server, params);
    }

    fn auth_required(&self, server: &str) {
        self.publish_protocol_notification(ProtocolNotification::AuthStateChanged {
            server_id: Arc::from(server),
            new_state: ServerHealth::AuthRequired,
        });
    }

    fn resource_updated(&self, server: &str, mut params: ResourceUpdatedNotificationParam) {
        self.name_skill_server(server, &mut params.uri);
        self.route_upstream_resource_updated(server, params);
    }

    fn logging_message(&self, server: &str, params: LoggingMessageNotificationParam) {
        self.route_upstream_logging_message(server, params);
    }

    fn log_level(&self) -> LoggingLevel {
        ToolRouter::log_level(self)
    }
}

/// A call that failed because the connection to its server was lost, which
/// a reconnect may fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LostSession {
    /// The server refused the connection or no longer knew the session, so
    /// the call never reached it.
    NeverArrived,
    /// The connection closed, reset or broke. The call may have arrived first.
    MayHaveArrived,
}

impl LostSession {
    /// rmcp reports transport failures only as text: an HTTP 404 "Session
    /// not found" and refused or reset connections arrive as
    /// `TransportSend` with the cause in its message. Tool errors
    /// (`McpError`), timeouts and cancels are not lost sessions.
    fn of(error: &rmcp::service::ServiceError) -> Option<Self> {
        match error {
            rmcp::service::ServiceError::TransportSend(error) => {
                let msg = error.to_string().to_lowercase();
                let has = |needles: &[&str]| needles.iter().any(|needle| msg.contains(needle));
                if has(&["404", "session not found", "connection refused"]) {
                    Some(Self::NeverArrived)
                } else if has(&["connection reset", "broken pipe"]) {
                    Some(Self::MayHaveArrived)
                } else {
                    None
                }
            }
            rmcp::service::ServiceError::TransportClosed => Some(Self::MayHaveArrived),
            _ => None,
        }
    }
}

fn map_service_error(error: rmcp::service::ServiceError) -> McpError {
    match error {
        rmcp::service::ServiceError::McpError(mcp_err) => mcp_err,
        rmcp::service::ServiceError::ResponseDecode { method, .. } => {
            McpError::internal_error(format!("invalid upstream {method} result"), None)
        }
        rmcp::service::ServiceError::TransportSend(_) => {
            McpError::internal_error("upstream transport failed", None)
        }
        other => McpError::internal_error(other.to_string(), None),
    }
}

fn upstream_call_timeout(upstream: &crate::server::UpstreamServer) -> Duration {
    Duration::from_secs(upstream.config.call_timeout_secs)
}

/// Wait at most `timeout` for an upstream's answer. rmcp waits for one
/// forever.
async fn answer_within<T>(
    timeout: Duration,
    request: impl std::future::Future<Output = Result<T, rmcp::service::ServiceError>>,
) -> Result<T, McpError> {
    match tokio::time::timeout(timeout, request).await {
        Ok(answer) => answer.map_err(map_service_error),
        Err(_) => Err(McpError::from(ProtocolError::Timeout { duration: timeout })),
    }
}

/// Ask `peer` to stop `request_id`, waiting at most `bound`: rmcp's
/// notification send waits on a full transport sink forever.
async fn cancel_upstream_request(
    peer: &Peer<RoleClient>,
    request_id: RequestId,
    reason: &str,
    bound: Duration,
) {
    let send = peer.notify_cancelled(CancelledNotificationParam::new(
        Some(request_id),
        Some(reason.to_string()),
    ));
    match tokio::time::timeout(bound, send).await {
        Err(_) => tracing::warn!(
            reason,
            timeout_secs = bound.as_secs(),
            "upstream cancellation notify timed out"
        ),
        Ok(Err(error)) => tracing::debug!(reason, %error, "upstream cancellation notify failed"),
        Ok(Ok(())) => {}
    }
}

fn health_gate_outcome(health: ServerHealth) -> Option<crate::protocol::ProtocolOutcome> {
    match health {
        ServerHealth::AuthRequired => Some(crate::protocol::ProtocolOutcome::AuthorizationRequired),
        ServerHealth::Failed => Some(crate::protocol::ProtocolOutcome::UpstreamUnavailable),
        ServerHealth::Healthy | ServerHealth::Degraded => None,
    }
}

struct InFlightCall<'a> {
    router: &'a ToolRouter,
}

impl Drop for InFlightCall<'_> {
    fn drop(&mut self) {
        if self.router.calls_in_flight.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.router.calls_settled.notify_waiters();
        }
    }
}

#[cfg(test)]
mod lifecycle_regression_tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn drain_calls_waits_for_running_calls_and_gives_up_at_the_deadline() {
        let router = Arc::new(ToolRouter::new(
            Arc::new(ServerManager::new()),
            RouterConfig::default(),
        ));
        assert_eq!(router.drain_calls(Duration::from_secs(5)).await, 0);

        let first = router.track_call();
        let second = router.track_call();
        assert_eq!(router.drain_calls(Duration::from_millis(20)).await, 2);

        drop(first);
        let started = tokio::time::Instant::now();
        let (remaining, ()) = tokio::join!(router.drain_calls(Duration::from_secs(5)), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(second);
        });
        assert_eq!(remaining, 0);
        assert_eq!(started.elapsed(), Duration::from_millis(50));
    }

    #[test]
    fn concurrent_duplicate_downstream_key_never_evicts_the_winner() {
        let router = Arc::new(ToolRouter::new(
            Arc::new(ServerManager::new()),
            RouterConfig::default(),
        ));
        let mut notifications = router.subscribe_notifications();
        let context = DownstreamCallContext::ipc(
            "same-principal",
            RequestId::from(NumberOrString::Number(77)),
            crate::types::ClientType::Unknown,
            None,
        )
        .with_protocol(
            crate::protocol::ProtocolEra::Modern,
            crate::protocol::SUPPORTED_PROTOCOL_VERSION,
        );
        let start = Arc::new(std::sync::Barrier::new(3));
        let (send, receive) = std::sync::mpsc::channel();

        std::thread::scope(|scope| {
            for call_id in [41_u64, 42_u64] {
                let router = Arc::clone(&router);
                let context = context.clone();
                let start = Arc::clone(&start);
                let send = send.clone();
                scope.spawn(move || {
                    start.wait();
                    let result = router.register_active_call(
                        call_id,
                        ActiveCallRecord {
                            downstream: context,
                            upstream_server_id: "upstream".to_string(),
                            upstream_request_id: Some(RequestId::from(NumberOrString::Number(
                                call_id as i64,
                            ))),
                            downstream_progress_token: None,
                            upstream_progress_token: None,
                            pending_cancel_reason: None,
                        },
                    );
                    send.send((call_id, result))
                        .expect("send registration result");
                });
            }
            start.wait();
        });

        let results = [receive.recv().unwrap(), receive.recv().unwrap()];
        let winner = results
            .iter()
            .find_map(|(call_id, result)| result.is_ok().then_some(*call_id))
            .expect("exactly one registration wins");
        let loser = results
            .iter()
            .find_map(|(call_id, result)| result.is_err().then_some(*call_id))
            .expect("duplicate registration is rejected");
        assert_ne!(winner, loser);
        let loser_error = results
            .iter()
            .find(|(call_id, _)| *call_id == loser)
            .unwrap()
            .1
            .as_ref()
            .unwrap_err();
        assert_eq!(
            loser_error.code,
            rmcp::model::ErrorCode(
                crate::protocol::ProtocolOutcome::RetryableTransition
                    .encode(crate::protocol::ProtocolEra::Modern)
                    .code
            )
        );

        // A losing guard/drop must not remove the winning key or record.
        router.remove_active_call(loser);
        let key = DownstreamCallKey::from(&context);
        assert_eq!(
            router.active_call_lookup.get(&key).map(|entry| *entry),
            Some(winner)
        );
        assert!(router.active_calls.contains_key(&winner));
        assert!(!router.active_calls.contains_key(&loser));

        // A cancellation carrying the rejected call's would-be upstream id
        // must not resolve to or notify the winning downstream call.
        router.route_upstream_cancelled(
            "upstream",
            CancelledNotificationParam::new(
                Some(RequestId::from(NumberOrString::Number(loser as i64))),
                Some("loser cancelled".to_string()),
            ),
        );
        assert!(matches!(
            notifications.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(router.active_calls.contains_key(&winner));

        router.remove_active_call(winner);
        assert!(!router.active_call_lookup.contains_key(&key));
        assert!(router.active_calls.is_empty());
    }

    #[test]
    fn cancel_calls_for_session_cancels_only_that_sessions_calls() {
        let router = ToolRouter::new(Arc::new(ServerManager::new()), RouterConfig::default());
        let make = |session_id: &str, id: i64| {
            let downstream = DownstreamCallContext::ipc(
                session_id,
                RequestId::from(NumberOrString::Number(id)),
                crate::types::ClientType::ClaudeCode,
                None,
            );
            let token = downstream.cancellation.clone();
            let record = ActiveCallRecord {
                downstream,
                upstream_server_id: "upstream".to_string(),
                upstream_request_id: None,
                downstream_progress_token: None,
                upstream_progress_token: None,
                pending_cancel_reason: None,
            };
            (token, record)
        };
        let (a1, rec_a1) = make("session-a", 1);
        let (a2, rec_a2) = make("session-a", 2);
        let (b1, rec_b1) = make("session-b", 1);
        router.register_active_call(1, rec_a1).unwrap();
        router.register_active_call(2, rec_a2).unwrap();
        router.register_active_call(3, rec_b1).unwrap();

        router.cancel_calls_for_session("session-a", Some("client dropped".to_string()));

        assert!(a1.is_cancelled());
        assert!(a2.is_cancelled());
        assert!(!b1.is_cancelled());
    }

    /// Two stateless callers under one principal, such as two clients on an
    /// open loopback listener, often send the same request id.
    #[test]
    fn stateless_callers_sharing_a_principal_keep_their_calls_apart() {
        let router = ToolRouter::new(Arc::new(ServerManager::new()), RouterConfig::default());
        let call = |exchange: Option<u64>| {
            let context = DownstreamCallContext::http(
                "loopback-principal",
                RequestId::from(NumberOrString::Number(1)),
                crate::types::ClientType::Unknown,
            )
            .with_protocol(
                crate::protocol::ProtocolEra::Modern,
                crate::protocol::MODERN_PROTOCOL_VERSION,
            );
            match exchange {
                Some(exchange) => context.in_exchange(exchange),
                None => context,
            }
        };
        let record = |downstream: DownstreamCallContext| ActiveCallRecord {
            downstream,
            upstream_server_id: "upstream".to_string(),
            upstream_request_id: None,
            downstream_progress_token: None,
            upstream_progress_token: None,
            pending_cancel_reason: None,
        };
        let (first, second) = (call(Some(1)), call(Some(2)));
        router
            .register_active_call(1, record(first.clone()))
            .unwrap();
        router
            .register_active_call(2, record(second.clone()))
            .expect("the same id from another exchange is another call");
        assert_ne!(first.notification_target(), second.notification_target());
        let cancelled = |call_id: u64| {
            router
                .active_calls
                .get(&call_id)
                .unwrap()
                .downstream
                .cancellation
                .is_cancelled()
        };

        // A cancel by request id alone cannot tell the two apart.
        router.cancel_downstream_request(&call(None), None);
        assert!(!cancelled(1) && !cancelled(2));
        // An exchange that ends cancels only the call it carried.
        router.cancel_downstream_request(&second, None);
        assert!(!cancelled(1) && cancelled(2));
        router.remove_active_call(2);
        // With one call left under that id, the cancel finds it.
        router.cancel_downstream_request(&call(None), None);
        assert!(cancelled(1));
    }
}

#[cfg(test)]
mod call_metadata_regression_tests {
    use super::*;

    #[test]
    fn extension_metadata_does_not_replace_progress_token() {
        let token = ProgressToken(NumberOrString::String(Arc::from("progress-7")));
        let mut params = CallToolRequestParams::new("test");
        params.set_progress_token(token.clone());

        let mut extension_meta = MetaObject::new();
        extension_meta.insert("example.dev/value".to_string(), serde_json::json!(7));
        merge_call_extension_meta(&mut params, extension_meta);

        assert_eq!(params.progress_token(), Some(token));
        assert_eq!(
            params
                .meta
                .as_ref()
                .and_then(|meta| meta.get("example.dev/value")),
            Some(&serde_json::json!(7))
        );
    }
}

mod catalog;
mod completion;
pub mod continuations;
mod sessions;
mod skills;
mod subscriptions;
mod tasks;
pub(crate) use catalog::*;
pub use sessions::{ConnectorAfter, EndedSession};

#[cfg(test)]
pub(crate) mod tests;
