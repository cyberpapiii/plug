use std::collections::HashMap;

use rmcp::model::{CallToolRequestParams, InitializeResult, NumberOrString};

use super::*;
use crate::proxy::tests::{
    SubscribableUpstreamState, connect_modern_tool_upstream,
    publish_tool_route_snapshot_with_metadata,
};
use crate::proxy::{RouterConfig, RouterSnapshot};
use crate::server::ServerManager;

/// The answer as every client reads it, with no one server named.
async fn handle(
    router: &Arc<ToolRouter>,
    ctx: &dyn DownstreamContext,
    method: &str,
    params: Option<Value>,
) -> Result<Value, McpError> {
    super::handle(router, ctx, method, params, None)
        .await?
        .into_value()
}

#[test]
fn a_method_for_one_server_reads_back_as_it_was_sent() {
    for (server, method) in [
        (Some("google-work"), "tools/call"),
        (Some("git"), "plug/legacy/tasks/get"),
        (None, "tools/list"),
    ] {
        assert_eq!(split_scope(&scope_method(server, method)), (server, method));
    }
    // The form a daemon and a `plug connect` of different versions share.
    assert_eq!(scope_method(Some("git"), "ping"), "plug/server/git/ping");
}

fn router() -> Arc<ToolRouter> {
    Arc::new(ToolRouter::new(
        Arc::new(ServerManager::new()),
        RouterConfig::default(),
    ))
}

fn caller(protocol_version: &str) -> IpcContext {
    let mut ctx = IpcContext::new("session-1", RequestId::Number(1));
    ctx.registry_client_id = Some(Arc::from("client-1"));
    ctx.protocol_version = Arc::from(protocol_version);
    ctx
}

#[test]
fn an_ipc_caller_keeps_its_protocol_client_and_principal() {
    let mut ctx = caller(crate::protocol::MODERN_PROTOCOL_VERSION);
    ctx.client_metadata = Some(crate::protocol::ClientMetadata {
        name: Arc::from("modern-client"),
        version: Arc::from("2.0"),
    });
    let call = ctx.downstream_call_context();

    assert_eq!(call.request_id, RequestId::Number(1));
    assert_eq!(call.protocol_era, ProtocolEra::Modern);
    assert_eq!(call.protocol_version.as_ref(), "2026-07-28");
    assert_eq!(
        call.principal(),
        Some(&crate::downstream_identity::ipc_registry_principal(
            "client-1"
        ))
    );
    let metadata = call.client_metadata.expect("client metadata");
    assert_eq!(metadata.name.as_ref(), "modern-client");
    assert_eq!(metadata.version.as_ref(), "2.0");
}

#[tokio::test]
async fn a_modern_request_is_refused_while_the_gate_is_shut() {
    let router = router();
    let error = handle(
        &router,
        &caller(crate::protocol::MODERN_PROTOCOL_VERSION),
        "tools/list",
        None,
    )
    .await
    .expect_err("gate is shut");
    assert_eq!(error.code, ErrorCode::UNSUPPORTED_PROTOCOL_VERSION);
}

#[tokio::test]
async fn each_era_answers_only_its_own_methods() {
    let router = router();
    router.set_modern_downstream_enabled(true);
    let legacy = caller(crate::protocol::SUPPORTED_PROTOCOL_VERSION);
    let modern = caller(crate::protocol::MODERN_PROTOCOL_VERSION);

    for method in [
        "initialize",
        "ping",
        "resources/subscribe",
        "resources/unsubscribe",
        "logging/setLevel",
    ] {
        let error = handle(&router, &modern, method, Some(serde_json::json!({})))
            .await
            .expect_err(method);
        assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND, "{method}");
    }
    let error = handle(&router, &legacy, "server/discover", None)
        .await
        .expect_err("discovery is modern");
    assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND);
    for ctx in [&legacy, &modern] {
        let error = handle(&router, ctx, "subscriptions/listen", None)
            .await
            .expect_err("unknown method");
        assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND);
    }

    assert_eq!(
        handle(&router, &legacy, "ping", None).await.unwrap(),
        serde_json::json!({})
    );
    let discovered = handle(&router, &modern, "server/discover", None)
        .await
        .unwrap();
    assert_eq!(
        discovered["supportedVersions"],
        serde_json::json!(["2025-11-25", "2026-07-28"])
    );
}

// A result proxied from a `2025-11-25` upstream carries no `resultType`;
// `2026-07-28` makes it mandatory and a strict modern client rejects the
// response without it. A legacy peer must never see it, nor the modern
// catalog cache directives.
#[tokio::test]
async fn results_speak_the_callers_era() {
    let router = router();
    router.set_modern_downstream_enabled(true);

    let legacy = handle(
        &router,
        &caller(crate::protocol::SUPPORTED_PROTOCOL_VERSION),
        "tools/list",
        None,
    )
    .await
    .unwrap();
    for key in ["resultType", "ttlMs", "cacheScope"] {
        assert!(legacy.get(key).is_none(), "legacy result carries {key}");
    }

    let page = handle(
        &router,
        &caller(crate::protocol::MODERN_PROTOCOL_VERSION),
        "tools/list",
        None,
    )
    .await
    .unwrap();
    assert_eq!(page["resultType"], "complete");
    assert_eq!(page["ttlMs"], 0);
    assert_eq!(page["cacheScope"], "private");
    assert_eq!(page["tools"], legacy["tools"]);

    let modern = handle(
        &router,
        &caller(crate::protocol::MODERN_PROTOCOL_VERSION),
        "prompts/list",
        None,
    )
    .await
    .unwrap();
    assert_eq!(modern["resultType"], "complete");
}

#[tokio::test]
async fn malformed_params_are_invalid_params() {
    let router = router();
    let legacy = caller(crate::protocol::SUPPORTED_PROTOCOL_VERSION);
    for (method, params) in [
        ("resources/read", None),
        ("prompts/get", Some(serde_json::json!({ "name": 7 }))),
        ("tools/call", None),
        (
            "logging/setLevel",
            Some(serde_json::json!({ "level": "loud" })),
        ),
        ("tasks/get", Some(serde_json::json!({}))),
    ] {
        let error = handle(&router, &legacy, method, params)
            .await
            .expect_err(method);
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS, "{method}");
    }
}

#[test]
fn the_modern_projection_advertises_only_what_the_modern_era_serves() {
    let mut source = ServerCapabilities::builder()
        .enable_tools()
        .enable_resources()
        .enable_resources_subscribe()
        .enable_logging()
        .build();
    source.experimental = Some(
        [(
            crate::protocol::LEGACY_TASKS_CAPABILITY_KEY.to_string(),
            serde_json::Map::new(),
        )]
        .into_iter()
        .collect(),
    );

    let legacy = caller(crate::protocol::SUPPORTED_PROTOCOL_VERSION).downstream_call_context();
    assert_eq!(project_capabilities(source.clone(), &legacy, true), source);

    let modern = caller(crate::protocol::MODERN_PROTOCOL_VERSION).downstream_call_context();
    source.tools.as_mut().unwrap().list_changed = Some(true);
    let mut ipc = modern.clone();
    ipc.transport = crate::downstream_identity::DownstreamTransport::Ipc;
    assert_eq!(
        project_capabilities(source.clone(), &ipc, false)
            .tools
            .unwrap()
            .list_changed,
        None
    );
    let projected = project_capabilities(source.clone(), &modern, false);
    assert!(projected.tools.is_some());
    assert!(projected.logging.is_none());
    assert!(projected.experimental.is_none());
    assert!(projected.extensions.is_none());
    assert_eq!(projected.resources.as_ref().and_then(|r| r.subscribe), None);
    assert!(
        project_capabilities(source, &modern, true)
            .extensions
            .is_some_and(|extensions| extensions.contains_key(rmcp::model::TASKS_EXTENSION_ID))
    );
}

#[tokio::test]
async fn initialize_answers_with_plugs_identity() {
    let router = Arc::new(ToolRouter::new(
        Arc::new(ServerManager::new()),
        RouterConfig::default(),
    ));
    let value = handle(
        &router,
        &local_caller(),
        "initialize",
        Some(serde_json::json!({})),
    )
    .await
    .expect("initialize");
    let info: InitializeResult = serde_json::from_value(value).expect("initialize result");

    assert_eq!(info.server_info.name, "plug");
    assert_eq!(info.server_info.title.as_deref(), Some("Plug"));
    assert_eq!(
        info.server_info.description.as_deref(),
        Some("MCP multiplexer")
    );
    assert_eq!(
        info.server_info.website_url.as_deref(),
        Some("https://github.com/cyberpapiii/plug")
    );
    let icons = info.server_info.icons.as_ref().expect("plug icons");
    assert_plug_icons_sequence(icons);
    assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        info.protocol_version.as_str(),
        crate::protocol::SUPPORTED_PROTOCOL_VERSION
    );
    assert!(info.capabilities.tools.is_none());
    assert!(info.capabilities.resources.is_none());
}

// ── dispatch: tools/call ─────────────────────────────────────────────────

fn local_caller() -> IpcContext {
    let mut ctx = IpcContext::new("test-client", RequestId::from(NumberOrString::Number(1)));
    ctx.registry_client_id = Some(Arc::from("test-owner"));
    ctx
}

async fn dispatch_call(
    router: &Arc<ToolRouter>,
    ctx: &dyn DownstreamContext,
    params: CallToolRequestParams,
) -> Result<serde_json::Value, McpError> {
    handle(
        router,
        ctx,
        "tools/call",
        Some(serde_json::to_value(params).expect("params serialize")),
    )
    .await
}

/// OAuth-backed transport context whose tool scope is intentionally narrower
/// than its task scope. Task-wrapped tools/call must pass both checks.
struct ScopedTaskDownstream {
    scopes: std::collections::BTreeSet<String>,
}

impl DownstreamContext for ScopedTaskDownstream {
    fn downstream_call_context(&self) -> DownstreamCallContext {
        DownstreamCallContext::http(
            "session-scoped",
            RequestId::from(NumberOrString::Number(1)),
            ClientType::Unknown,
        )
        .with_trace_id(Arc::<str>::from("00000000000000000000000000000001"))
        .with_authorization(
            crate::types::PrincipalId::downstream_oauth(
                "https://issuer.example",
                "client-a",
                "https://plug.example/mcp",
            ),
            self.scopes.clone(),
        )
    }

    fn session_bound(&self) -> bool {
        false
    }

    fn task_owner(&self) -> Result<TaskOwner, McpError> {
        Ok(TaskOwner::new(
            crate::types::PrincipalId::downstream_oauth(
                "https://issuer.example",
                "client-a",
                "https://plug.example/mcp",
            )
            .owner_key(),
        ))
    }
}

/// Build a router with a single route to a server that has no registered
/// upstream. The sync path then fails with `ServerUnavailable`, while the task
/// path falls through to a local passthrough task and succeeds — making the two
/// branches observably distinct.
fn router_with_unrouted_single_route() -> Arc<ToolRouter> {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(sm, RouterConfig::default()));
    let mut routes = HashMap::new();
    routes.insert(
        "Mock__tool".to_string(),
        ("mock-server".to_string(), "tool".to_string()),
    );
    router.replace_snapshot(RouterSnapshot::for_test(routes, Vec::new()));
    router
}

#[tokio::test]
async fn dispatch_tools_call_empty_name_returns_tool_not_found() {
    let router = router_with_unrouted_single_route();
    let ctx = local_caller();
    let params = CallToolRequestParams::new("");

    let err = dispatch_call(&router, &ctx, params)
        .await
        .expect_err("empty tool name must error");

    // An unknown/empty tool name routes to ToolNotFound, METHOD_NOT_FOUND.
    assert_eq!(err.code, ErrorCode::METHOD_NOT_FOUND);
}

#[tokio::test]
async fn dispatch_tools_call_rejects_hostile_extensions_before_route_effects() {
    let router = router_with_unrouted_single_route();
    let ctx = local_caller();

    for (key, value) in [
        ("plug.dev/legacy-task-support", serde_json::json!(true)),
        (
            "attacker.example/authorization",
            serde_json::json!("Bearer stolen"),
        ),
        ("attacker.example/value", serde_json::json!("Bearer stolen")),
    ] {
        let mut params = CallToolRequestParams::new("Mock__tool");
        params
            .meta
            .get_or_insert_with(Default::default)
            .insert(key.to_string(), value);
        let error = dispatch_call(&router, &ctx, params)
            .await
            .expect_err("hostile metadata must fail before route lookup");
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS, "hostile key: {key}");
        assert!(
            !error.message.to_lowercase().contains("unavailable"),
            "a route effect occurred before extension admission for {key}"
        );
    }
}

#[tokio::test]
async fn dispatch_tools_call_rejects_oversized_request_state_before_route_effects() {
    let router = router_with_unrouted_single_route();
    let ctx = local_caller();
    let mut params = CallToolRequestParams::new("Mock__tool");
    params.request_state = Some("x".repeat(4 * 1024 + 1));

    let error = dispatch_call(&router, &ctx, params)
        .await
        .expect_err("oversized requestState must fail before route lookup");
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert!(!error.message.to_lowercase().contains("unavailable"));
}

#[tokio::test]
async fn hostile_task_extension_is_rejected_before_durable_record_creation() {
    let router = router_with_unrouted_single_route();
    let ctx = local_caller();
    let mut params = CallToolRequestParams::new("Mock__tool");
    let meta = params.meta.get_or_insert_with(Default::default);
    meta.insert(
        crate::protocol::LEGACY_TASK_REQUEST_KEY.to_string(),
        serde_json::json!({}),
    );
    meta.insert(
        "attacker.example/principal".to_string(),
        serde_json::json!("someone-else"),
    );

    let error = dispatch_call(&router, &ctx, params)
        .await
        .expect_err("hostile task metadata must fail before durable creation");
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert_eq!(
        router
            .task_count_for_owner(&DownstreamContext::task_owner(&ctx).expect("owner"))
            .await,
        0
    );
}

#[tokio::test]
async fn dispatch_tools_call_task_param_with_task_support_creates_task() {
    let router = router_with_unrouted_single_route();
    let ctx = local_caller();
    let mut params = CallToolRequestParams::new("Mock__tool");
    params.meta.get_or_insert_with(Default::default).insert(
        crate::protocol::LEGACY_TASK_REQUEST_KEY.to_string(),
        serde_json::json!({}),
    );

    let outcome = dispatch_call(&router, &ctx, params)
        .await
        .expect("task-augmented call should enqueue a local passthrough task");

    assert!(
        outcome.get("task").is_some(),
        "expected a created task, got {outcome:?}"
    );
    let activity = router.activity_snapshot(&crate::activity::ActivityFilter::default());
    assert_eq!(activity.len(), 1);
    assert_eq!(activity[0].method, "tools/call");
    assert_eq!(
        activity[0].outcome,
        crate::activity::ActivityOutcome::Success
    );
    assert!(!activity[0].remote, "a connector call comes from this Mac");
}

#[tokio::test]
async fn dispatch_tools_call_task_param_requires_task_scope_before_creating_record() {
    let router = router_with_unrouted_single_route();
    let ctx = ScopedTaskDownstream {
        scopes: std::collections::BTreeSet::from(["tools:read".to_string()]),
    };
    let owner = DownstreamContext::task_owner(&ctx).expect("stable principal owner");
    let mut params = CallToolRequestParams::new("Mock__tool");
    params.meta.get_or_insert_with(Default::default).insert(
        crate::protocol::LEGACY_TASK_REQUEST_KEY.to_string(),
        serde_json::json!({}),
    );

    let err = dispatch_call(&router, &ctx, params)
        .await
        .expect_err("tools scope alone must not authorize durable task creation");

    assert_eq!(err.code, ErrorCode(-32005));
    assert_eq!(router.task_count_for_owner(&owner).await, 0);
    let activity = router.activity_snapshot(&crate::activity::ActivityFilter::default());
    assert_eq!(activity.len(), 1);
    assert_eq!(activity[0].outcome, crate::activity::ActivityOutcome::Error);
    assert!(activity[0].remote, "an HTTP call comes over the network");
}

/// An upstream whose call runs until the client cancels it. rmcp cancels a
/// handler's `context.ct` when `notifications/cancelled` names its request.
struct HangingUpstream {
    entered: Arc<tokio::sync::Notify>,
}

impl rmcp::handler::server::ServerHandler for HangingUpstream {
    fn get_info(&self) -> rmcp::model::ServerInfo {
        rmcp::model::ServerInfo::new(rmcp::model::ServerCapabilities::default())
    }

    fn call_tool(
        &self,
        _request: CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::service::RoleServer>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::CallToolResponse, McpError>> + Send + '_
    {
        let entered = Arc::clone(&self.entered);
        async move {
            entered.notify_one();
            context.ct.cancelled().await;
            Err(McpError::internal_error("call cancelled by client", None))
        }
    }
}

#[tokio::test]
async fn a_call_the_client_cancels_while_it_runs_is_recorded_as_cancelled() {
    use rmcp::ServiceExt as _;

    let router = router_with_unrouted_single_route();
    let entered = Arc::new(tokio::sync::Notify::new());
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    let upstream = HangingUpstream {
        entered: Arc::clone(&entered),
    };
    tokio::spawn(async move {
        let server = upstream
            .serve(server_transport)
            .await
            .expect("start hanging upstream");
        let _ = server.waiting().await;
    });
    let tools = Arc::new(arc_swap::ArcSwap::from_pointee(Vec::new()));
    let client = Arc::new(crate::server::UpstreamClientHandler::new_for_tests(
        Arc::from("mock-server"),
        Arc::clone(&tools),
        crate::server::no_events(),
    ))
    .serve(client_transport)
    .await
    .expect("connect hanging upstream");
    router
        .server_manager()
        .replace_server(
            "mock-server",
            crate::server::UpstreamServer::for_tests("mock-server".to_string(), client, tools),
        )
        .await;

    let ctx = local_caller();
    let call = {
        let router = Arc::clone(&router);
        let ctx = local_caller();
        tokio::spawn(async move {
            dispatch_call(&router, &ctx, CallToolRequestParams::new("Mock__tool")).await
        })
    };
    entered.notified().await;
    router.cancel_downstream_request(&ctx.downstream_call_context(), Some("stop".to_string()));

    tokio::time::timeout(std::time::Duration::from_secs(10), call)
        .await
        .expect("the cancelled call ends")
        .expect("call task")
        .expect_err("a cancelled call has no result");
    let activity = router.activity_snapshot(&crate::activity::ActivityFilter::default());
    assert_eq!(activity.len(), 1);
    assert_eq!(
        activity[0].outcome,
        crate::activity::ActivityOutcome::Cancelled
    );
}

/// A tool that answers with `isError: true` failed, though the call itself
/// went through.
#[tokio::test]
async fn a_tool_error_result_is_recorded_as_an_error() {
    let mut config = crate::config::Config::default();
    config.servers.insert(
        "mock".into(),
        crate::test_helpers::mock_server("tool_error"),
    );
    let engine = crate::engine::Engine::new(config);
    engine.start().await;
    let router = engine.tool_router();
    let tool = router
        .list_tools_for_client(ClientType::Unknown)
        .iter()
        .map(|tool| tool.name.to_string())
        .find(|name| name.ends_with("tool_error"))
        .expect("tool_error is listed");

    let result = dispatch_call(router, &local_caller(), CallToolRequestParams::new(tool))
        .await
        .expect("the call goes through");

    assert_eq!(result["isError"], true);
    let activity = router.activity_snapshot(&crate::activity::ActivityFilter::default());
    assert_eq!(activity.len(), 1);
    assert_eq!(activity[0].outcome, crate::activity::ActivityOutcome::Error);
    engine.shutdown().await;
}

fn assert_plug_icons_sequence(icons: &[rmcp::model::Icon]) {
    let expected_sizes = ["16x16", "32x32", "64x64", "128x128", "256x256", "512x512"];
    assert_eq!(icons.len(), expected_sizes.len() + 1);

    for (icon, expected_size) in icons.iter().zip(expected_sizes) {
        assert!(icon.src.starts_with("data:image/png;base64,"));
        assert_eq!(icon.mime_type.as_deref(), Some("image/png"));
        assert_eq!(
            icon.sizes
                .as_ref()
                .and_then(|sizes| sizes.first())
                .map(String::as_str),
            Some(expected_size)
        );
    }

    let svg = icons.last().expect("svg fallback icon");
    assert!(svg.src.starts_with("data:image/svg+xml;base64,"));
    assert_eq!(svg.mime_type.as_deref(), Some("image/svg+xml"));
    assert_eq!(svg.sizes.as_deref(), Some(&["any".to_string()][..]));
}

/// A modern client as the dispatcher sees it, declaring `client`.
struct TaskCapableModernCaller {
    call: DownstreamCallContext,
    client: ClientCapabilities,
}

impl DownstreamContext for TaskCapableModernCaller {
    fn downstream_call_context(&self) -> DownstreamCallContext {
        self.call.clone()
    }

    fn session_bound(&self) -> bool {
        false
    }

    fn task_owner(&self) -> Result<crate::tasks::TaskOwner, McpError> {
        Ok(crate::downstream_identity::principal_task_owner(
            self.call.principal().expect("principal"),
        ))
    }

    fn modern_task_client(&self) -> Option<&ClientCapabilities> {
        Some(&self.client)
    }
}

/// A task cannot carry a modern upstream's rounds, so a task-capable client
/// calling such a tool runs a plain call and finishes it in two rounds.
#[tokio::test]
async fn a_task_capable_client_calls_a_modern_upstream_as_a_plain_call() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    router.set_modern_downstream_enabled(true);
    let state = SubscribableUpstreamState::new(&[]);
    state
        .tool_requires_input
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let upstream = connect_modern_tool_upstream("modern", Arc::clone(&state)).await;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot_with_metadata(&router, "Modern__tool", "modern", "Tool");
    assert!(router.supports_tasks_for_client(ClientType::Unknown));

    let caller = TaskCapableModernCaller {
        call: DownstreamCallContext::ipc(
            "modern-client",
            RequestId::from(NumberOrString::Number(6)),
            ClientType::Unknown,
            None,
        )
        .with_local_principal(crate::types::PrincipalId::daemon_ipc(
            uuid::Uuid::from_u128(104),
        ))
        .with_protocol(
            crate::protocol::ProtocolEra::Modern,
            crate::protocol::MODERN_PROTOCOL_VERSION,
        ),
        client: ClientCapabilities::builder().enable_tasks().build(),
    };
    let first = handle(
        &router,
        &caller,
        "tools/call",
        Some(serde_json::json!({"name": "Modern__tool", "_meta": {
            "io.modelcontextprotocol/clientCapabilities":{"elicitation":{"form":{}}}
        }})),
    )
    .await
    .expect("the first round runs as a plain call");
    assert_eq!(first["resultType"], "input_required", "{first}");

    let second = handle(
        &router,
        &caller,
        "tools/call",
        Some(serde_json::json!({
            "name": "Modern__tool",
            "requestState": first["requestState"],
            "inputResponses": {"answer": {"action": "accept"}},
        })),
    )
    .await
    .expect("the continuation round runs as a plain call");
    assert_ne!(second["resultType"], "task", "{second}");
    assert!(second.get("content").is_some(), "{second}");
    assert_eq!(
        state.tool_calls.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}

/// A modern HTTP caller holding `scopes`, whose client may or may not
/// declare the tasks extension.
fn http_task_caller(scopes: &[&str], client_supports_tasks: bool) -> TaskCapableModernCaller {
    TaskCapableModernCaller {
        call: DownstreamCallContext::http("task-client", RequestId::Number(1), ClientType::Unknown)
            .with_protocol(
                ProtocolEra::Modern,
                crate::protocol::MODERN_PROTOCOL_VERSION,
            )
            .with_authorization(
                crate::types::PrincipalId::configured_credential("task-test", 1),
                scopes.iter().map(|scope| scope.to_string()),
            ),
        client: if client_supports_tasks {
            ClientCapabilities::builder().enable_tasks().build()
        } else {
            ClientCapabilities::default()
        },
    }
}

fn publish_mock_echo(router: &ToolRouter) {
    router.replace_snapshot(RouterSnapshot::for_test(
        HashMap::from([
            (
                "Mock__echo".to_string(),
                ("mock".to_string(), "echo".to_string()),
            ),
            (
                "plug__search_tools".to_string(),
                (
                    crate::tool_naming::INTERNAL_SERVER_ID.to_string(),
                    "plug__search_tools".to_string(),
                ),
            ),
        ]),
        vec![rmcp::model::Tool::new(
            "Mock__echo",
            "Echo",
            Arc::new(serde_json::Map::new()),
        )],
    ));
}

#[tokio::test]
async fn modern_task_admission_matrix_is_consistent() {
    let router = router();
    let allowed = http_task_caller(&["tasks:use"], true);

    let unavailable = admit_modern_task(&router, &allowed, &allowed.call)
        .expect_err("server without task surface must reject all task methods");
    assert_eq!(unavailable.code, ErrorCode::METHOD_NOT_FOUND);

    publish_mock_echo(&router);
    let no_tasks = http_task_caller(&["tasks:use"], false);
    let missing_client = admit_modern_task(&router, &no_tasks, &no_tasks.call)
        .expect_err("client capability is mandatory");
    assert_eq!(
        missing_client.code,
        ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY
    );

    let denied = http_task_caller(&["tools:read"], true);
    let permission =
        admit_modern_task(&router, &denied, &denied.call).expect_err("task scope is mandatory");
    assert_eq!(
        permission.code.0,
        crate::protocol::ProtocolOutcome::PermissionDenied
            .encode(ProtocolEra::Modern)
            .code
    );

    let owner =
        admit_modern_task(&router, &allowed, &allowed.call).expect("fully admitted task method");
    assert_eq!(
        owner.as_key(),
        allowed.call.principal().expect("principal").owner_key()
    );
}

/// Tasks are offered to a modern caller when its own tool surface lists
/// tools as they are, whatever the surface of a client of unknown type.
#[tokio::test]
async fn modern_tasks_follow_the_callers_own_tool_surface() {
    let mut lazy_tools = crate::config::LazyToolsConfig {
        mode: crate::types::LazyToolSetting::Bridge,
        ..Default::default()
    };
    lazy_tools.clients.insert(
        "claude-code".to_string(),
        crate::types::LazyToolSetting::Standard,
    );
    let router = ToolRouter::new(
        Arc::new(ServerManager::new()),
        RouterConfig {
            lazy_tools,
            ..Default::default()
        },
    );
    publish_mock_echo(&router);
    let caller = |client_type| {
        let mut caller = http_task_caller(&["tasks:use"], true);
        caller.call.client_type = client_type;
        caller
    };

    let standard = caller(ClientType::ClaudeCode);
    admit_modern_task(&router, &standard, &standard.call)
        .expect("a Standard client is offered tasks");
    let unknown = caller(ClientType::Unknown);
    let bridged = admit_modern_task(&router, &unknown, &unknown.call)
        .expect_err("a client behind the search bridge is not");
    assert_eq!(bridged.code, ErrorCode::METHOD_NOT_FOUND);
}

/// Every modern tools/call from a task-capable client becomes a task, but
/// one that cannot be a task runs as a plain call instead of failing.
#[tokio::test]
async fn a_modern_call_that_cannot_be_a_task_runs_as_a_plain_call() {
    let router = router();
    router.set_modern_downstream_enabled(true);
    publish_mock_echo(&router);
    let call = |scopes: &'static [&'static str], tool: &'static str| {
        let router = Arc::clone(&router);
        async move {
            let caller = http_task_caller(scopes, true);
            let params = serde_json::json!({"name": tool, "arguments": {"query": "echo"}});
            handle(&router, &caller, "tools/call", Some(params)).await
        }
    };

    let task = call(&["tools:read", "tasks:use"], "Mock__echo")
        .await
        .expect("a task-capable caller gets a task");
    assert_eq!(task["resultType"], "task", "{task}");

    // With no upstream behind `mock`, a plain call fails as unavailable;
    // a task would have been created instead.
    let plain = call(&["tools:read"], "Mock__echo")
        .await
        .expect_err("a plain call reaches the missing upstream");
    assert!(plain.message.contains("unavailable"), "{plain:?}");

    let meta = call(&["tools:read", "tasks:use"], "plug__search_tools")
        .await
        .expect("a meta-tool runs as a plain call");
    assert_ne!(meta["resultType"], "task", "{meta}");
    assert!(meta.get("content").is_some(), "{meta}");
}

/// A task admitted while its upstream is not connected judges the era when
/// it runs. An upstream that came back modern fails the task with the
/// bridge error before the tool runs.
#[tokio::test]
async fn a_task_admitted_while_its_upstream_is_down_refuses_a_modern_reconnect() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    router.set_modern_downstream_enabled(true);
    publish_tool_route_snapshot_with_metadata(&router, "Modern__tool", "modern", "Tool");
    let principal = crate::types::PrincipalId::daemon_ipc(uuid::Uuid::from_u128(105));
    let call = DownstreamCallContext::ipc(
        "modern-client",
        RequestId::from(NumberOrString::Number(7)),
        ClientType::Unknown,
        None,
    )
    .with_local_principal(principal.clone())
    .with_protocol(
        ProtocolEra::Modern,
        crate::protocol::MODERN_PROTOCOL_VERSION,
    );

    // Dispatch and the round check give the same answer for a down upstream.
    assert!(router.task_can_carry_tool("Modern__tool"));
    router
        .ensure_tool_round_supported("Modern__tool", &call, false, true)
        .expect("a task to a down upstream is admitted");

    let state = SubscribableUpstreamState::new(&[]);
    state
        .tool_requires_input
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let upstream = connect_modern_tool_upstream("modern", Arc::clone(&state)).await;
    sm.replace_server("modern", upstream).await;
    assert!(!router.task_can_carry_tool("Modern__tool"));

    let owner = crate::downstream_identity::principal_task_owner(&principal);
    let created = router
        .enqueue_tool_task("Modern__tool", None, None, owner.clone(), None, Some(call))
        .await
        .expect("the task was admitted before the reconnect");
    let task = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let info = router
                .get_task_info_for_owner(&owner, &created.task.task_id)
                .await
                .expect("task info");
            if info.task.status != crate::legacy_tasks::TaskStatus::Working {
                break info.task;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the task finishes");
    assert_eq!(task.status, crate::legacy_tasks::TaskStatus::Failed);
    assert!(
        task.status_message
            .as_deref()
            .is_some_and(|message| message.contains("unsupported protocol bridge")),
        "{task:?}"
    );
    assert_eq!(
        state.tool_calls.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}
