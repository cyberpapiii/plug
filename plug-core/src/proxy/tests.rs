use super::*;
use rmcp::handler::server::ServerHandler;
use rmcp::service::{RequestContext, RoleServer};

fn expected_meta_tool_names() -> Vec<&'static str> {
    vec!["plug__search_tools"]
}

fn expected_legacy_meta_tool_names() -> Vec<&'static str> {
    vec![
        "plug__list_servers",
        "plug__list_tools",
        "plug__search_tools",
        "plug__invoke_tool",
    ]
}

#[test]
fn http_call_contexts_are_untrusted_until_an_adapter_opts_in() {
    // HTTP is the internet-reachable transport. A context that reaches policy
    // without an adapter having declared how the caller authenticated must be
    // able to do nothing, not everything.
    for context in [
        DownstreamCallContext::http("bare-session", RequestId::Number(2), ClientType::Unknown),
        DownstreamCallContext::http("bare-session", RequestId::Number(3), ClientType::Unknown)
            .with_trace_id("0123456789abcdef0123456789abcdef"),
    ] {
        assert!(
            !context.local_trust,
            "HTTP contexts must not inherit local trust from the constructor"
        );
        assert!(
            context
                .authorize(crate::admission::MethodFamily::ToolsList)
                .is_err(),
            "an unopted HTTP context must be denied, not allowed"
        );
    }

    // The two explicit opt-ins still work, so no legitimate caller regresses.
    let bearer = DownstreamCallContext::http(
        "oauth-session",
        RequestId::Number(4),
        crate::types::ClientType::Unknown,
    )
    .with_authorization(
        crate::types::PrincipalId::configured_credential("test-bearer", 0),
        ["tools:read".to_string()],
    );
    assert!(!bearer.local_trust);
    assert!(
        bearer
            .authorize(crate::admission::MethodFamily::ToolsList)
            .is_ok()
    );
    assert!(
        bearer
            .authorize(crate::admission::MethodFamily::PromptsGet)
            .is_err(),
        "an authorized context is still bounded by its scopes"
    );

    let loopback = DownstreamCallContext::http(
        "loopback-session",
        RequestId::Number(5),
        crate::types::ClientType::Unknown,
    )
    .with_local_principal(crate::types::PrincipalId::configured_credential(
        "downstream-http-loopback",
        0,
    ));
    assert!(loopback.local_trust);
    assert!(
        loopback
            .authorize(crate::admission::MethodFamily::PromptsGet)
            .is_ok(),
        "a loopback listener that requires no auth keeps full local access"
    );

    // IPC is local by construction and must stay trusted.
    let context = DownstreamCallContext::ipc(
        "ipc-client",
        RequestId::Number(7),
        ClientType::Unknown,
        None,
    );
    assert!(context.local_trust, "local transports keep local trust");
    assert!(
        context
            .authorize(crate::admission::MethodFamily::ToolsCall)
            .is_ok()
    );
}

#[test]
fn downstream_context_preserves_supplied_http_trace_id() {
    let context = DownstreamCallContext::http(
        "session-a",
        RequestId::from(NumberOrString::Number(1)),
        ClientType::ClaudeCode,
    )
    .with_trace_id(Arc::<str>::from("4bf92f3577b34da6a3ce929d0e0e4736"));

    assert_eq!(
        context.trace_id.as_ref(),
        "4bf92f3577b34da6a3ce929d0e0e4736"
    );
}

#[test]
fn client_metadata_never_changes_principal_identity() {
    let request = RequestId::from(NumberOrString::Number(1));
    let original = DownstreamCallContext::ipc(
        "process-instance",
        request.clone(),
        ClientType::Unknown,
        None,
    );
    let changed =
        DownstreamCallContext::ipc("process-instance", request, ClientType::ClaudeCode, None)
            .with_client_metadata("forged-client", "999");
    assert_eq!(original.principal, changed.principal);
    assert_ne!(original.client_metadata, changed.client_metadata);
}

pub(super) fn router_with_git_commit_tool() -> ToolRouter {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());
    let mut routes = HashMap::new();
    routes.insert(
        "git__commit".to_string(),
        ("git".to_string(), "commit".to_string()),
    );
    router.cache.store(Arc::new(
        RouterSnapshot {
            routes,
            tools_all: Arc::new(vec![Tool::new(
                Cow::Borrowed("git__commit"),
                Cow::Borrowed("Create a git commit"),
                Arc::new(serde_json::Map::new()),
            )]),
            ..Default::default()
        }
        .with_indexes(),
    ));
    router
}

#[test]
fn a_listed_tool_gives_its_own_name_and_says_when_it_is_not_read_only() {
    let router = router_with_git_commit_tool();
    // The merged name carries Plug's prefix; a watch is written without it.
    assert_eq!(
        router.own_tool("git__commit"),
        Some(("commit".to_string(), false))
    );
    assert_eq!(router.own_tool("git__missing"), None);
}

#[test]
fn a_lost_call_is_sent_again_only_on_the_servers_word() {
    use rmcp::model::ToolAnnotations;
    let resend = |declared: Option<ToolAnnotations>, inferred: Option<ToolAnnotations>| {
        let mut snapshot = (**router_with_git_commit_tool().cache.load()).clone();
        snapshot.tool_risk_inventory.insert(
            "git__commit".to_string(),
            ToolRisk {
                upstream_declared: declared,
                plug_inferred: inferred.clone(),
                effective: inferred,
            },
        );
        snapshot.may_resend("git__commit")
    };
    let mut read_only = ToolAnnotations::default();
    read_only.read_only_hint = Some(true);
    let mut idempotent = ToolAnnotations::default();
    idempotent.idempotent_hint = Some(true);
    assert!(resend(Some(read_only.clone()), None));
    assert!(resend(Some(idempotent.clone()), None));
    assert!(!resend(Some(ToolAnnotations::default()), None));
    // Plug's guess from the tool's name is not the server's word.
    assert!(!resend(None, Some(read_only)));
    assert!(!resend(None, Some(idempotent)));
}

#[test]
fn a_watch_takes_the_servers_word_over_the_tools_name() {
    use rmcp::model::ToolAnnotations;
    let hint = |read_only| {
        let mut annotations = ToolAnnotations::default();
        annotations.read_only_hint = Some(read_only);
        annotations
    };
    let with = |declared: Option<bool>, effective: Option<bool>| {
        let router = router_with_git_commit_tool();
        let mut snapshot = (**router.cache.load()).clone();
        snapshot.tool_risk_inventory.insert(
            "git__commit".to_string(),
            ToolRisk {
                upstream_declared: declared.map(hint),
                plug_inferred: None,
                effective: effective.map(hint),
            },
        );
        router.cache.store(Arc::new(snapshot));
        router
            .watched_tool("git", "commit")
            .map(|(_, read_only)| read_only)
    };
    // The name reads as harmless, the server says the tool writes.
    assert_eq!(with(Some(false), Some(true)), Some(false));
    assert_eq!(with(Some(true), Some(true)), Some(true));
    // A server that says nothing has not said the tool is safe, whatever
    // the name suggests. The owner can still allow the watch by hand.
    assert_eq!(with(None, Some(true)), Some(false));
    assert_eq!(with(None, None), Some(false));
}

/// A router serving one upstream whose resources the test can change.
async fn router_with_resource_server(
    resources: &[&str],
) -> (Arc<ToolRouter>, Arc<SubscribableUpstreamState>) {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(resources);
    sm.replace_server(
        "mock",
        connect_subscribable_upstream("mock", Arc::clone(&state)).await,
    )
    .await;
    router.refresh_tools().await;
    (router, state)
}

#[tokio::test(start_paused = true)]
async fn a_burst_of_upstream_list_notices_refreshes_once() {
    let (router, state) = router_with_resource_server(&["memory://old"]).await;
    let mut rx = router.subscribe_notifications();
    let lists_before = state.list_count();

    state.set_resources(&["memory://new"]);
    router.schedule_catalog_refresh();
    router.schedule_catalog_refresh();
    router.schedule_catalog_refresh();

    tokio::task::yield_now().await;
    assert!(
        rx.try_recv().is_err(),
        "notification should not publish before debounce window"
    );

    tokio::time::advance(LIST_CHANGED_REFRESH_DEBOUNCE - Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    assert!(
        rx.try_recv().is_err(),
        "notification should still be pending inside debounce window"
    );

    tokio::time::advance(Duration::from_millis(1)).await;
    let notification = rx.recv().await.expect("resource list changed notification");
    assert_eq!(notification, ProtocolNotification::ResourceListChanged);
    assert!(
        rx.try_recv().is_err(),
        "burst should coalesce into a single notification"
    );
    assert_eq!(state.list_count(), lists_before + 1);
}

#[tokio::test(start_paused = true)]
async fn refresh_task_releases_in_progress_flag_for_subsequent_refresh() {
    let (router, state) = router_with_resource_server(&["memory://a"]).await;
    let mut rx = router.subscribe_notifications();

    // First refresh cycle.
    state.set_resources(&["memory://b"]);
    router.schedule_catalog_refresh();
    tokio::time::advance(LIST_CHANGED_REFRESH_DEBOUNCE).await;
    let first = rx.recv().await.expect("first notification");
    assert_eq!(first, ProtocolNotification::ResourceListChanged);

    // After the cycle completes the in-progress flag must be released —
    // a wedged flag (the regression) would silently drop every future
    // refresh.
    tokio::task::yield_now().await;
    assert!(
        !router
            .notification_refresh_in_progress
            .load(Ordering::SeqCst),
        "in-progress flag must be cleared after a refresh cycle"
    );

    // A second schedule must therefore spawn a fresh task and publish
    // again.
    state.set_resources(&["memory://c"]);
    router.schedule_catalog_refresh();
    tokio::time::advance(LIST_CHANGED_REFRESH_DEBOUNCE).await;
    let second = rx.recv().await.expect("second notification");
    assert_eq!(second, ProtocolNotification::ResourceListChanged);
}

/// An upstream's notice that turns out to change nothing tells no client
/// anything, and a list that changed without a notice (a server gone, a
/// reload) is told all the same.
#[tokio::test]
async fn clients_hear_of_exactly_the_lists_a_refresh_changed() {
    let (router, state) = router_with_resource_server(&["memory://a"]).await;
    let mut rx = router.subscribe_notifications();
    let heard = |rx: &mut broadcast::Receiver<ProtocolNotification>| {
        std::iter::from_fn(|| rx.try_recv().ok()).collect::<Vec<_>>()
    };

    router.refresh_tools().await;
    assert_eq!(heard(&mut rx), Vec::new());

    state.set_resources(&["memory://a", "memory://b"]);
    router.refresh_tools().await;
    assert_eq!(
        heard(&mut rx),
        vec![ProtocolNotification::ResourceListChanged]
    );

    *state.templates.lock().unwrap() = vec!["memory://{id}".to_string()];
    router.refresh_tools().await;
    assert_eq!(
        heard(&mut rx),
        vec![ProtocolNotification::ResourceListChanged]
    );

    router.server_manager.stop_server("mock").await;
    router.refresh_tools().await;
    assert_eq!(
        heard(&mut rx),
        vec![ProtocolNotification::ResourceListChanged]
    );
}

/// Turning Plug's own search tool off changes what a Bridge client is
/// listed though no upstream tool changed.
#[tokio::test]
async fn hiding_a_meta_tool_tells_clients_their_tool_list_changed() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(
        sm,
        RouterConfig {
            lazy_tools: LazyToolsConfig {
                mode: crate::types::LazyToolSetting::Bridge,
                ..LazyToolsConfig::default()
            },
            ..RouterConfig::default()
        },
    ));
    router.refresh_tools().await;
    let listed = || {
        router
            .list_tools_for_client_session(ClientType::Unknown, None, None)
            .iter()
            .map(|tool| tool.name.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(), vec!["plug__search_tools".to_string()]);
    let mut rx = router.subscribe_notifications();

    router.set_disabled_tools(&["plug__search_tools".to_string()]);
    router.refresh_tools().await;
    assert_eq!(listed(), Vec::<String>::new());
    assert_eq!(
        rx.try_recv().ok(),
        Some(ProtocolNotification::ToolListChanged)
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn priority_sort_orders_correctly() {
    let priority = vec!["important".to_string(), "medium".to_string()];

    let a = Tool::new(
        Cow::Borrowed("server__important_tool"),
        Cow::Borrowed("desc"),
        Arc::new(serde_json::Map::new()),
    );
    let b = Tool::new(
        Cow::Borrowed("server__other_tool"),
        Cow::Borrowed("desc"),
        Arc::new(serde_json::Map::new()),
    );
    let c = Tool::new(
        Cow::Borrowed("server__medium_tool"),
        Cow::Borrowed("desc"),
        Arc::new(serde_json::Map::new()),
    );

    // Priority tool should come before non-priority
    assert_eq!(priority_sort(&a, &b, &priority), std::cmp::Ordering::Less);
    // Non-priority after priority
    assert_eq!(
        priority_sort(&b, &a, &priority),
        std::cmp::Ordering::Greater
    );
    // Higher priority before lower priority
    assert_eq!(priority_sort(&a, &c, &priority), std::cmp::Ordering::Less);
    // Same priority: alphabetical
    assert_eq!(priority_sort(&b, &b, &priority), std::cmp::Ordering::Equal);

    let d = Tool::new(
        Cow::Borrowed("aaa__important_tool"),
        Cow::Borrowed("desc"),
        Arc::new(serde_json::Map::new()),
    );
    assert_eq!(priority_sort(&d, &a, &priority), std::cmp::Ordering::Less);
}

#[test]
fn normalized_icons_preserve_item_icons_before_server_fallback() {
    let item = Icon::new("https://example.com/tool.png").with_mime_type("image/png");
    let fallback = Icon::new("https://example.com/server.png").with_mime_type("image/png");

    let icons = normalized_icons_with_fallback(Some(&[item]), Some(vec![fallback]))
        .expect("tool icon should survive");

    assert_eq!(icons.len(), 1);
    assert_eq!(icons[0].src, "https://example.com/tool.png");
}

#[test]
fn normalized_icons_use_https_server_fallback_when_item_icon_is_missing() {
    let fallback = Icon::new("https://example.com/server.png").with_mime_type("image/png");

    let icons = normalized_icons_with_fallback(None, Some(vec![fallback]))
        .expect("server fallback should be used");

    assert_eq!(icons.len(), 1);
    assert_eq!(icons[0].src, "https://example.com/server.png");
}

#[test]
fn normalized_icons_do_not_fallback_over_invalid_explicit_item_icons() {
    let unsafe_item = Icon::new("file:///tmp/tool.png").with_mime_type("image/png");
    let fallback = Icon::new("https://example.com/server.png").with_mime_type("image/png");

    assert!(normalized_icons_with_fallback(Some(&[unsafe_item]), Some(vec![fallback])).is_none());
}

#[test]
fn normalized_icons_do_not_duplicate_data_uri_server_fallbacks() {
    let fallback = Icon::new("data:image/png;base64,aGVsbG8=");

    assert!(normalized_icons_with_fallback(None, Some(vec![fallback])).is_none());
}

#[test]
fn strip_optional_fields_preserves_schema_and_truncates_description() {
    let mut tool = Tool::new(
        Cow::Borrowed("test_tool"),
        Cow::Borrowed("A long description that should be truncated if configured"),
        Arc::new(serde_json::Map::new()),
    );
    tool.title = Some("Title".to_string());
    tool.annotations = Some(ToolAnnotations::default());
    tool.output_schema = Some(Arc::new(serde_json::Map::new()));

    strip_optional_fields(&mut tool, Some(10));

    assert!(tool.title.is_some());
    assert!(tool.annotations.is_some());
    assert!(
        tool.output_schema.is_some(),
        "outputSchema must be preserved"
    );
    assert_eq!(tool.description.as_deref(), Some("A long des"));
}

#[test]
fn strip_optional_fields_removes_control_characters_from_description() {
    let mut tool = Tool::new(
        Cow::Borrowed("test_tool"),
        Cow::Borrowed("ok\u{0000}still-ok\tline\nnext"),
        Arc::new(serde_json::Map::new()),
    );

    strip_optional_fields(&mut tool, None);

    assert_eq!(tool.description.as_deref(), Some("okstill-ok\tline\nnext"));
}

#[test]
fn strip_optional_fields_sanitizes_before_truncating() {
    let mut tool = Tool::new(
        Cow::Borrowed("test_tool"),
        Cow::Borrowed("ab\u{0000}cdef"),
        Arc::new(serde_json::Map::new()),
    );

    strip_optional_fields(&mut tool, Some(4));

    assert_eq!(tool.description.as_deref(), Some("abcd"));
}

#[test]
fn apply_canonical_tool_title_sets_top_level_and_annotation_titles() {
    let mut tool = Tool::new(
        Cow::Borrowed("Slack__channels_list"),
        Cow::Borrowed("Get list of channels"),
        Arc::new(serde_json::Map::new()),
    );
    let mut annotations = ToolAnnotations::default();
    annotations.title = Some("List Channels".to_string());
    tool.annotations = Some(annotations);

    apply_canonical_tool_title(&mut tool, "Slack: List Channels".to_string());

    assert_eq!(tool.title.as_deref(), Some("Slack: List Channels"));
    assert_eq!(
        tool.annotations
            .as_ref()
            .and_then(|ann| ann.title.as_deref()),
        Some("Slack: List Channels")
    );
}

#[test]
fn apply_canonical_tool_title_creates_annotation_title_when_missing() {
    let mut tool = Tool::new(
        Cow::Borrowed("Todoist__add_filters"),
        Cow::Borrowed("Add one or more new personal filters."),
        Arc::new(serde_json::Map::new()),
    );

    apply_canonical_tool_title(&mut tool, "Todoist: Add Filters".to_string());

    assert_eq!(tool.title.as_deref(), Some("Todoist: Add Filters"));
    assert_eq!(
        tool.annotations
            .as_ref()
            .and_then(|ann| ann.title.as_deref()),
        Some("Todoist: Add Filters")
    );
}

/// Every client in `TOOL_LIMITS` is served at most its ceiling, with no
/// other edit, and only while `tool_filter_enabled` is on.
#[test]
fn every_client_ceiling_is_enforced_while_filtering_is_on() {
    let most = crate::clients::TOOL_LIMITS
        .iter()
        .map(|entry| entry.limit)
        .max()
        .expect("a ceiling");
    let tools: Vec<Tool> = (0..most + 1)
        .map(|i| {
            Tool::new(
                Cow::Owned(format!("tool_{i:03}")),
                Cow::Owned(format!("Tool {i}")),
                Arc::new(serde_json::Map::new()),
            )
        })
        .collect();

    let router = ToolRouter::new(Arc::new(ServerManager::new()), RouterConfig::default());
    store_plain_tools_snapshot(&router, tools.clone());
    for entry in crate::clients::TOOL_LIMITS {
        assert_eq!(
            router.list_tools_for_client(entry.client).len(),
            entry.limit,
            "{}",
            entry.client
        );
    }
    assert_eq!(
        router.list_tools_for_client(ClientType::ClaudeCode).len(),
        most + 1
    );

    let unfiltered = ToolRouter::new(
        Arc::new(ServerManager::new()),
        RouterConfig {
            tool_filter_enabled: false,
            ..RouterConfig::default()
        },
    );
    store_plain_tools_snapshot(&unfiltered, tools);
    for entry in crate::clients::TOOL_LIMITS {
        assert_eq!(
            unfiltered
                .list_tools_for_client_session(entry.client, None, None)
                .len(),
            most + 1,
            "{}",
            entry.client
        );
    }
}

fn store_plain_tools_snapshot(router: &ToolRouter, tools: Vec<Tool>) {
    let routes = tools
        .iter()
        .map(|tool| {
            let name = tool.name.to_string();
            let (server, original) = name.split_once("__").unwrap_or(("fixture", &name));
            (name.clone(), (server.to_string(), original.to_string()))
        })
        .collect();
    router.cache.store(Arc::new(
        RouterSnapshot {
            routes,
            tools_all: Arc::new(tools),
            ..Default::default()
        }
        .with_indexes(),
    ));
}

/// A start or reload that finds a server needs sign-in tells clients, as
/// recovery and the token refresh loop do. A start that fails otherwise
/// does not.
#[test]
fn a_start_that_needs_sign_in_tells_clients() {
    let router = ToolRouter::linked(RouterConfig::default());
    let mut rx = router.subscribe_notifications();
    let config = crate::config::ServerConfig {
        transport: crate::config::TransportType::Http,
        url: Some("https://example.com/mcp".to_string()),
        auth: Some("oauth".to_string()),
        oauth_client_id: Some("test-client".to_string()),
        ..Default::default()
    };

    router.server_manager.record_start_failure(
        "notion",
        &config,
        &anyhow::anyhow!("connection refused"),
    );
    assert!(rx.try_recv().is_err());

    router.server_manager.record_start_failure(
        "notion",
        &config,
        &anyhow::anyhow!(
            "AuthRequired(AuthRequiredError {{ www_authenticate_header: \"Bearer\" }})"
        ),
    );
    assert_eq!(
        rx.try_recv().ok(),
        Some(ProtocolNotification::AuthStateChanged {
            server_id: Arc::from("notion"),
            new_state: crate::types::ServerHealth::AuthRequired,
        })
    );
}

/// The app keeps its tool list while the revision matches the one it read,
/// so a daemon that publishes as often as the one before it must not land
/// on that one's number.
#[tokio::test]
async fn catalog_revisions_of_two_daemons_never_meet() {
    let revisions = || async {
        let router = ToolRouter::new(Arc::new(ServerManager::new()), RouterConfig::default());
        let before = router.catalog_revision();
        router.refresh_tools().await;
        assert_ne!(router.catalog_revision(), before);
        router.catalog_revision()
    };
    assert_ne!(revisions().await, revisions().await);
}

#[test]
fn standard_client_sees_full_catalog_when_filtering_disabled_and_unknown_is_lazy() {
    // A client whose own lazy policy is Standard must get the full catalog
    // when filtering is disabled, even if the global policy (which the
    // Unknown client resolves to) hides tools behind the search bridge.
    let sm = Arc::new(ServerManager::new());
    let mut lazy_tools = LazyToolsConfig {
        mode: crate::types::LazyToolSetting::Bridge,
        ..LazyToolsConfig::default()
    };
    lazy_tools.clients.insert(
        "claude-code".to_string(),
        crate::types::LazyToolSetting::Standard,
    );
    let config = RouterConfig {
        tool_filter_enabled: false,
        lazy_tools,
        ..RouterConfig::default()
    };
    let router = ToolRouter::new(sm, config);
    let tools: Vec<Tool> = (0..3)
        .map(|i| {
            Tool::new(
                Cow::Owned(format!("fixture__tool_{i}")),
                Cow::Owned(format!("Tool {i}")),
                Arc::new(serde_json::Map::new()),
            )
        })
        .collect();
    store_plain_tools_snapshot(&router, tools);

    let names = router
        .list_tools_for_client_session(ClientType::ClaudeCode, None, None)
        .iter()
        .map(|tool| tool.name.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        vec!["fixture__tool_0", "fixture__tool_1", "fixture__tool_2"]
    );
    // The bridge client itself still gets the bridge surface.
    let bridge_names = router
        .list_tools_for_client_session(ClientType::Unknown, None, None)
        .iter()
        .map(|tool| tool.name.to_string())
        .collect::<Vec<_>>();
    assert_eq!(bridge_names, expected_meta_tool_names());
}

#[test]
fn search_tools_returns_matches() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let tools = vec![
        Tool::new(
            Cow::Borrowed("git__commit"),
            Cow::Borrowed("Create a git commit"),
            Arc::new(serde_json::Map::new()),
        ),
        Tool::new(
            Cow::Borrowed("git__push"),
            Cow::Borrowed("Push changes to remote"),
            Arc::new(serde_json::Map::new()),
        ),
        Tool::new(
            Cow::Borrowed("slack__send"),
            Cow::Borrowed("Send a message on Slack"),
            Arc::new(serde_json::Map::new()),
        ),
    ];

    let mut routes = HashMap::new();
    routes.insert(
        "git__commit".to_string(),
        ("git".to_string(), "commit".to_string()),
    );
    routes.insert(
        "git__push".to_string(),
        ("git".to_string(), "push".to_string()),
    );
    routes.insert(
        "slack__send".to_string(),
        ("slack".to_string(), "send".to_string()),
    );

    router.cache.store(Arc::new(
        RouterSnapshot {
            routes,
            tools_all: Arc::new(tools),
            ..Default::default()
        }
        .with_indexes(),
    ));

    let find = |args: serde_json::Value| {
        let result = router
            .handle_search_tools(args.as_object().cloned(), None)
            .unwrap();
        let data: serde_json::Value =
            serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap();
        data["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        find(serde_json::json!({"query":"git","additional_queries":["slack","git"],"limit":2})),
        vec!["git__commit", "slack__send"]
    );
    assert_eq!(
        find(serde_json::json!({"query":"git","server_id":"slack","additional_queries":["send"]})),
        vec!["slack__send"]
    );
    assert!(find(serde_json::json!({"query":"git","server_id":"unknown"})).is_empty());
    for bad in [
        serde_json::json!({"query":"git","additional_queries":["a","b","c","d"]}),
        serde_json::json!({"query":"git","server_id":true}),
    ] {
        assert!(
            router
                .handle_search_tools(bad.as_object().cloned(), None)
                .is_err()
        );
    }
    // Search by name
    let mut args = serde_json::Map::new();
    args.insert("query".to_string(), serde_json::json!("git"));
    let result = router.handle_search_tools(Some(args), None).unwrap();
    let text = format!("{result:?}");
    assert!(text.contains("git__commit"));
    assert!(text.contains("git__push"));

    // Search by natural multi-token description
    let mut args = serde_json::Map::new();
    args.insert("query".to_string(), serde_json::json!("send slack message"));
    let result = router.handle_search_tools(Some(args), None).unwrap();
    let text = format!("{result:?}");
    assert!(text.contains("slack__send"));

    // No matches
    let mut args = serde_json::Map::new();
    args.insert("query".to_string(), serde_json::json!("nonexistent"));
    let result = router.handle_search_tools(Some(args), None).unwrap();
    let text = format!("{result:?}");
    assert!(text.contains("matches"));
    assert!(text.contains("[]"));
}

#[test]
fn search_index_scores_match_direct_scoring_and_follow_the_snapshot() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());
    let mut titled = Tool::new(
        Cow::Borrowed("Git_Hub__Create-PR"),
        Cow::Borrowed("Open a Pull Request on GitHub"),
        Arc::new(serde_json::Map::new()),
    );
    titled.title = Some("Create Pull Request".to_string());
    let tools = vec![
        titled,
        Tool::new(
            Cow::Borrowed("slack__send"),
            Cow::Borrowed("Send a message on Slack"),
            Arc::new(serde_json::Map::new()),
        ),
    ];
    store_plain_tools_snapshot(&router, tools.clone());

    let snapshot = router.cache.load_full();
    let index = router.search_index_for(&snapshot);
    assert!(
        Arc::ptr_eq(&index, &router.search_index_for(&snapshot)),
        "the same snapshot must reuse its index"
    );
    let indexed = index
        .entries
        .iter()
        .map(|entry| entry.tool_name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(indexed, vec!["Git_Hub__Create-PR", "slack__send"]);

    for query in [
        "pull request",
        "git hub",
        "send slack message",
        "create",
        "x",
    ] {
        let tokens = tokenize_search_query(query);
        let phrase = tokens.join(" ");
        for (entry, tool) in index.entries.iter().zip(&tools) {
            assert_eq!(
                score_normalized_match(&entry.text, &phrase, &tokens),
                score_tool_match(tool, &entry.server_id, &phrase, &tokens),
                "query {query:?} tool {}",
                entry.tool_name
            );
        }
    }

    store_plain_tools_snapshot(
        &router,
        vec![Tool::new(
            Cow::Borrowed("jira__file"),
            Cow::Borrowed("File a ticket"),
            Arc::new(serde_json::Map::new()),
        )],
    );
    let next = router.search_index_for(&router.cache.load_full());
    assert!(
        !Arc::ptr_eq(&index, &next),
        "a new snapshot rebuilds the index"
    );
    let mut args = serde_json::Map::new();
    args.insert("query".to_string(), serde_json::json!("ticket"));
    let text = format!(
        "{:?}",
        router.handle_search_tools(Some(args), None).unwrap()
    );
    assert!(text.contains("jira__file"));
}

#[test]
fn meta_tool_mode_lists_only_meta_tools() {
    let sm = Arc::new(ServerManager::new());
    let config = RouterConfig {
        meta_tool_mode: true,
        ..Default::default()
    };
    let router = ToolRouter::new(sm, config);

    let tools = vec![Tool::new(
        Cow::Borrowed("git__commit"),
        Cow::Borrowed("Create a git commit"),
        Arc::new(serde_json::Map::new()),
    )];

    let mut routes = HashMap::new();
    routes.insert(
        "git__commit".to_string(),
        ("git".to_string(), "commit".to_string()),
    );

    router.cache.store(Arc::new(
        RouterSnapshot {
            routes,
            tools_all: Arc::new(tools),
            ..Default::default()
        }
        .with_indexes(),
    ));

    let visible_tools = router.list_tools_for_client(ClientType::ClaudeCode);
    let names = visible_tools
        .iter()
        .map(|tool| tool.name.to_string())
        .collect::<Vec<_>>();
    assert_eq!(names, expected_legacy_meta_tool_names());

    let full_tools = router.list_all_tools_with_risk();
    assert_eq!(full_tools.len(), 1);
    assert_eq!(full_tools[0].0, "git");
    assert_eq!(full_tools[0].1.name.as_ref(), "git__commit");
}

#[test]
fn client_lazy_bridge_policy_lists_meta_tools_for_opencode() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    router.cache.store(Arc::new(
        RouterSnapshot {
            tools_all: Arc::new(vec![Tool::new(
                Cow::Borrowed("git__commit"),
                Cow::Borrowed("Create a git commit"),
                Arc::new(serde_json::Map::new()),
            )]),
            ..Default::default()
        }
        .with_indexes(),
    ));

    let visible_tools = router.list_tools_for_client(ClientType::OpenCode);
    let names = visible_tools
        .iter()
        .map(|tool| tool.name.to_string())
        .collect::<Vec<_>>();
    assert_eq!(names, expected_meta_tool_names());

    assert_eq!(
        router.list_tools_for_client(ClientType::ClaudeCode).len(),
        1
    );
}

#[test]
fn scoped_discovery_applies_visibility_before_the_client_limit() {
    let router = ToolRouter::new(
        Arc::new(ServerManager::new()),
        RouterConfig {
            tool_filter_enabled: true,
            ..Default::default()
        },
    );
    let mut snapshot = RouterSnapshot::default();
    let mut tools = Vec::new();
    for i in 0..150 {
        let server = if i < 130 { "other" } else { "mine" };
        let name = format!("{server}__find_{i}");
        snapshot
            .routes
            .insert(name.clone(), (server.to_owned(), format!("find_{i}")));
        tools.push(Tool::new(name, "Find a document", Arc::default()));
    }
    snapshot.tools_all = Arc::new(tools);
    router.cache.store(Arc::new(snapshot.with_indexes()));
    router.set_client_access(&std::collections::BTreeMap::from([(
        "restricted".into(),
        crate::config::ClientSettings {
            allowed_servers: vec!["mine".into()],
            ..Default::default()
        },
    )]));
    let tools =
        router.list_tools_for_client_session(ClientType::VSCodeCopilot, None, Some("restricted"));
    let picked = router
        .server_tool_page("mine", Some("restricted"), None)
        .unwrap();
    assert_eq!(picked.tools.len(), 20);
    assert!(
        router
            .server_tool_page("other", Some("restricted"), None)
            .unwrap()
            .tools
            .is_empty()
    );
    assert_eq!(tools.len(), 20);
    assert!(tools.iter().all(|t| t.name.starts_with("mine__")));
    assert!(
        router
            .visible_input_schema(Some("restricted"), "other__find_0")
            .is_none()
    );
}

#[test]
fn bridge_search_loads_schemas_once_and_can_return_them_explicitly() {
    let router = ToolRouter::new(Arc::new(ServerManager::new()), RouterConfig::default());
    let mut snapshot = RouterSnapshot::default();
    let mut tools = Vec::new();
    for i in 0..5 {
        let name = format!("docs__find_{i}");
        snapshot
            .routes
            .insert(name.clone(), ("docs".into(), format!("find_{i}")));
        let schema = serde_json::json!({"type":"object","properties":{
            "query":{"type":"string","description":"Search text"},
            "collections":{"type":"array","items":{"type":"string"},"description":"Collections to search"},
            "limit":{"type":"integer","minimum":1,"maximum":100}
        },"required":["query"]});
        tools.push(Tool::new(
            name,
            "Find a document",
            Arc::new(schema.as_object().unwrap().clone()),
        ));
    }
    snapshot.tools_all = Arc::new(tools);
    router.cache.store(Arc::new(snapshot.with_indexes()));
    let ctx = DownstreamCallContext::ipc("docs", RequestId::Number(1), ClientType::OpenCode, None);
    let search = |include| {
        let args = serde_json::json!({"query":"find","include_schemas":include});
        let result = router
            .handle_search_tools(args.as_object().cloned(), Some(&ctx))
            .unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        serde_json::from_str::<serde_json::Value>(text).unwrap()
    };
    let compact = search(false);
    let full = search(true);
    assert_eq!(compact["matches"], full["matches"]);
    assert!(compact.get("tools").is_none());
    assert_eq!(full["tools"].as_array().unwrap().len(), 5);
    let compact_size = serde_json::to_vec(&compact).unwrap().len();
    let full_size = serde_json::to_vec_pretty(&full).unwrap().len();
    eprintln!("five-tool search: pretty full={full_size}, compact={compact_size}");
    assert!(compact_size < full_size / 2);
}

#[test]
fn bridge_search_tools_adds_real_tools_to_session_visible_set() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let mut routes = HashMap::new();
    routes.insert(
        "git__commit".to_string(),
        ("git".to_string(), "commit".to_string()),
    );
    router.cache.store(Arc::new(
        RouterSnapshot {
            routes,
            tools_all: Arc::new(vec![Tool::new(
                Cow::Borrowed("git__commit"),
                Cow::Borrowed("Create a git commit"),
                Arc::new(serde_json::Map::new()),
            )]),
            ..Default::default()
        }
        .with_indexes(),
    ));

    let session_key = DownstreamTransport::Ipc.lazy_session_key("client-a");
    assert_eq!(
        router
            .list_tools_for_client_session(ClientType::OpenCode, Some(&session_key), None)
            .len(),
        expected_meta_tool_names().len()
    );

    let mut args = serde_json::Map::new();
    args.insert("query".to_string(), serde_json::json!("commit"));
    let downstream =
        DownstreamCallContext::ipc("client-a", RequestId::Number(1), ClientType::OpenCode, None);
    router
        .handle_search_tools(Some(args), Some(&downstream))
        .expect("search and load tool");

    let visible =
        router.list_tools_for_client_session(ClientType::OpenCode, Some(&session_key), None);
    let names = visible
        .iter()
        .map(|tool| tool.name.to_string())
        .collect::<Vec<_>>();
    assert!(names.contains(&"git__commit".to_string()));
}

#[test]
fn bridge_search_keeps_session_working_set_bounded() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let mut routes = HashMap::new();
    let tools = (0..(BRIDGE_WORKING_SET_MAX_TOOLS + 5))
        .map(|index| {
            let name = format!("tool_{index:03}");
            routes.insert(name.clone(), ("test".to_string(), name.clone()));
            Tool::new(
                Cow::Owned(name),
                Cow::Owned(format!("Tool number {index}")),
                Arc::new(serde_json::Map::new()),
            )
        })
        .collect::<Vec<_>>();
    router.cache.store(Arc::new(
        RouterSnapshot {
            routes,
            tools_all: Arc::new(tools),
            ..Default::default()
        }
        .with_indexes(),
    ));

    let downstream =
        DownstreamCallContext::ipc("client-a", RequestId::Number(1), ClientType::OpenCode, None);
    for index in 0..(BRIDGE_WORKING_SET_MAX_TOOLS + 5) {
        let mut args = serde_json::Map::new();
        args.insert(
            "query".to_string(),
            serde_json::json!(format!("tool_{index:03}")),
        );
        args.insert("limit".to_string(), serde_json::json!(1));
        router
            .handle_search_tools(Some(args), Some(&downstream))
            .expect("search and load tool");
    }

    let session_key = DownstreamTransport::Ipc.lazy_session_key("client-a");
    let visible =
        router.list_tools_for_client_session(ClientType::OpenCode, Some(&session_key), None);
    let names = visible
        .iter()
        .map(|tool| tool.name.to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        names.len(),
        BRIDGE_WORKING_SET_MAX_TOOLS + expected_meta_tool_names().len()
    );
    assert!(!names.contains(&"tool_000".to_string()));
    assert!(names.contains(&format!("tool_{:03}", BRIDGE_WORKING_SET_MAX_TOOLS + 4)));
}

#[test]
fn bridge_search_publish_tool_list_changed_for_newly_loaded_matches() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let mut routes = HashMap::new();
    routes.insert(
        "git__commit".to_string(),
        ("git".to_string(), "commit".to_string()),
    );
    router.cache.store(Arc::new(
        RouterSnapshot {
            routes,
            tools_all: Arc::new(vec![Tool::new(
                Cow::Borrowed("git__commit"),
                Cow::Borrowed("Create a git commit"),
                Arc::new(serde_json::Map::new()),
            )]),
            ..Default::default()
        }
        .with_indexes(),
    ));

    let mut notifications = router.subscribe_notifications();
    let downstream =
        DownstreamCallContext::ipc("client-a", RequestId::Number(1), ClientType::OpenCode, None);
    let mut args = serde_json::Map::new();
    args.insert("query".to_string(), serde_json::json!("commit"));
    router
        .handle_search_tools(Some(args), Some(&downstream))
        .expect("search and load tool");
    assert_eq!(
        notifications.try_recv().expect("search notification"),
        ProtocolNotification::ToolListChangedFor {
            target: NotificationTarget::Ipc {
                client_id: Arc::from("client-a"),
            },
        }
    );

    let mut args = serde_json::Map::new();
    args.insert("query".to_string(), serde_json::json!("commit"));
    router
        .handle_search_tools(Some(args), Some(&downstream))
        .expect("repeat search");
    assert!(
        notifications.try_recv().is_err(),
        "repeat search should not notify when it loads no new tools"
    );
}

#[tokio::test]
async fn bridge_session_rejects_unloaded_direct_tool_call() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let mut routes = HashMap::new();
    routes.insert(
        "git__commit".to_string(),
        ("git".to_string(), "commit".to_string()),
    );
    router.cache.store(Arc::new(
        RouterSnapshot {
            routes,
            tools_all: Arc::new(vec![Tool::new(
                Cow::Borrowed("git__commit"),
                Cow::Borrowed("Create a git commit"),
                Arc::new(serde_json::Map::new()),
            )]),
            ..Default::default()
        }
        .with_indexes(),
    ));

    let session_key = DownstreamTransport::Ipc.lazy_session_key("client-a");
    router.list_tools_for_client_session(ClientType::OpenCode, Some(&session_key), None);

    let err = router
        .call_tool_with_context(
            "git__commit",
            None,
            None,
            Some(DownstreamCallContext::ipc(
                "client-a",
                RequestId::Number(1),
                ClientType::OpenCode,
                None,
            )),
        )
        .await
        .expect_err("unloaded direct call should be rejected");
    assert!(err.to_string().contains("plug__search_tools"));
}

#[tokio::test]
async fn bridge_session_rejects_unloaded_direct_tool_call_before_tools_list() {
    let router = router_with_git_commit_tool();

    let err = router
        .call_tool_with_context(
            "git__commit",
            None,
            None,
            Some(DownstreamCallContext::ipc(
                "client-a",
                RequestId::Number(1),
                ClientType::OpenCode,
                None,
            )),
        )
        .await
        .expect_err("unloaded direct call should be rejected before tools/list");

    assert!(err.to_string().contains("plug__search_tools"));
}

#[tokio::test]
async fn bridge_session_rejects_unloaded_task_tool_call() {
    let router = Arc::new(router_with_git_commit_tool());

    let err = router
        .enqueue_tool_task(
            "git__commit",
            None,
            None,
            TaskOwner::new(Arc::<str>::from("stdio:client-a")),
            None,
            Some(DownstreamCallContext::ipc(
                "client-a",
                RequestId::Number(1),
                ClientType::OpenCode,
                None,
            )),
        )
        .await
        .expect_err("unloaded task call should be rejected");

    assert!(err.to_string().contains("plug__search_tools"));
}

#[tokio::test]
async fn bridge_session_rejects_task_wrapped_search_meta_tool() {
    let router = Arc::new(router_with_git_commit_tool());
    let mut args = serde_json::Map::new();
    args.insert("query".to_string(), serde_json::json!("commit"));

    let err = router
        .enqueue_tool_task(
            "plug__search_tools",
            Some(args),
            None,
            TaskOwner::new(Arc::<str>::from("stdio:client-a")),
            None,
            Some(DownstreamCallContext::ipc(
                "client-a",
                RequestId::Number(1),
                ClientType::OpenCode,
                None,
            )),
        )
        .await
        .expect_err("task-wrapped meta-tools should be explicitly unsupported");

    assert!(err.to_string().contains("task-wrapped"));
}

#[tokio::test]
async fn bridge_session_rejects_invoke_wrapper_as_unknown_tool() {
    let router = router_with_git_commit_tool();
    let mut args = serde_json::Map::new();
    args.insert("tool_name".to_string(), serde_json::json!("git__commit"));

    let err = router
        .call_tool_with_context(
            "plug__invoke_tool",
            Some(args),
            None,
            Some(DownstreamCallContext::ipc(
                "client-a",
                RequestId::Number(1),
                ClientType::OpenCode,
                None,
            )),
        )
        .await
        .expect_err("invoke wrapper should not exist in the bridge surface");

    assert!(err.to_string().contains("plug__invoke_tool"));
}

#[tokio::test]
async fn disabled_bridge_search_tool_is_not_visible_or_callable() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());
    router.set_disabled_tools(&["plug__search_tools".to_string()]);
    router.refresh_tools().await;

    assert!(
        router
            .list_tools_for_client(ClientType::OpenCode)
            .iter()
            .all(|tool| tool.name.as_ref() != "plug__search_tools")
    );

    let mut args = serde_json::Map::new();
    args.insert("query".to_string(), serde_json::json!("commit"));
    let err = router
        .call_tool_with_context(
            "plug__search_tools",
            Some(args),
            None,
            Some(DownstreamCallContext::ipc(
                "client-a",
                RequestId::Number(1),
                ClientType::OpenCode,
                None,
            )),
        )
        .await
        .expect_err("disabled search meta-tool should reject");
    assert!(err.to_string().contains("plug__search_tools"));
}

#[test]
fn synthesized_capabilities_include_tasks_when_tools_exist() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let mut routes = HashMap::new();
    routes.insert(
        "Mock__echo".to_string(),
        ("mock".to_string(), "echo".to_string()),
    );
    let tools = vec![Tool::new(
        Cow::Borrowed("Mock__echo"),
        Cow::Borrowed("Echo a value"),
        Arc::new(serde_json::Map::new()),
    )];
    router.cache.store(Arc::new(
        RouterSnapshot {
            routes,
            tools_all: Arc::new(tools),
            ..Default::default()
        }
        .with_indexes(),
    ));

    let caps = router.synthesized_capabilities_for_client(ClientType::Unknown);
    assert!(crate::protocol::legacy_tasks_capability(&caps));
}

#[test]
fn synthesized_capabilities_suppress_tasks_for_bridge_clients() {
    let router = router_with_git_commit_tool();

    let caps = router.synthesized_capabilities_for_client(ClientType::OpenCode);

    assert!(caps.tools.is_some());
    assert!(!crate::protocol::legacy_tasks_capability(&caps));
}

#[test]
fn detect_tool_definition_drift_reports_changed_tools_only() {
    let previous = HashMap::from([
        ("git__commit".to_string(), 1_u64),
        ("git__push".to_string(), 2_u64),
    ]);
    let current = HashMap::from([
        ("git__commit".to_string(), 3_u64),
        ("git__push".to_string(), 2_u64),
        ("git__status".to_string(), 4_u64),
    ]);

    assert_eq!(
        detect_tool_definition_drift(&previous, &current),
        vec!["git__commit".to_string()]
    );
}

/// What sending to `url` fails with.
async fn failed_send(url: &str) -> reqwest::Error {
    crate::tls::http_client_builder()
        .build()
        .unwrap()
        .post(url)
        .body("{}")
        .send()
        .await
        .expect_err("nothing answers here")
}

#[tokio::test]
async fn only_a_lost_connection_is_a_lost_session_and_only_a_refused_one_proves_the_call_never_arrived()
 {
    use rmcp::service::ServiceError;
    use rmcp::transport::streamable_http_client::{HttpStatusError, StreamableHttpError};
    use std::io::ErrorKind;

    use crate::transport::sse_client::LegacySseError;

    type HttpError = StreamableHttpError<reqwest::Error>;
    fn send_failure(error: impl std::error::Error + Send + Sync + 'static) -> ServiceError {
        ServiceError::TransportSend(rmcp::transport::DynamicTransportError::from_parts(
            "test",
            std::any::TypeId::of::<()>(),
            Box::new(error),
        ))
    }
    let answered =
        |text: &'static str| send_failure(HttpError::UnexpectedServerResponse(text.into()));
    let sse_refused = |status, body: &str| {
        send_failure(LegacySseError::UnexpectedStatus {
            status,
            challenge: None,
            body: body.into(),
        })
    };

    // One port nothing listens on, and one where every connection is taken
    // and dropped once the request is in.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let nobody = format!("http://{}/mcp", listener.local_addr().unwrap());
    drop(listener);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hangs_up = format!("http://{}/404/mcp", listener.local_addr().unwrap());
    let hanging_up = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut [0; 4096]).await;
        }
    });

    let cases = [
        (
            send_failure(HttpError::SessionExpired),
            Some(LostSession::NeverArrived),
        ),
        (
            answered("HTTP 404 Not Found: Session not found"),
            Some(LostSession::NeverArrived),
        ),
        (
            answered("HTTP 400 Bad Request: Session not found"),
            Some(LostSession::NeverArrived),
        ),
        (
            sse_refused(reqwest::StatusCode::NOT_FOUND, ""),
            Some(LostSession::NeverArrived),
        ),
        (
            send_failure(HttpError::Client(failed_send(&nobody).await)),
            Some(LostSession::NeverArrived),
        ),
        (
            send_failure(LegacySseError::Reqwest(failed_send(&nobody).await)),
            Some(LostSession::NeverArrived),
        ),
        (
            send_failure(std::io::Error::from(ErrorKind::ConnectionRefused)),
            Some(LostSession::NeverArrived),
        ),
        // The address has a 404 in it; the server has not said one.
        (
            send_failure(HttpError::Client(failed_send(&hangs_up).await)),
            Some(LostSession::MayHaveArrived),
        ),
        (
            send_failure(std::io::Error::from(ErrorKind::ConnectionReset)),
            Some(LostSession::MayHaveArrived),
        ),
        (
            send_failure(std::io::Error::from(ErrorKind::BrokenPipe)),
            Some(LostSession::MayHaveArrived),
        ),
        (
            ServiceError::TransportClosed,
            Some(LostSession::MayHaveArrived),
        ),
        // The tool ran, and its unreadable answer mentions a 404.
        (answered("could not parse JSON response: page 404"), None),
        (answered("HTTP 400 Bad Request: no such page (404)"), None),
        (
            sse_refused(reqwest::StatusCode::BAD_REQUEST, "no such page (404)"),
            None,
        ),
        (
            send_failure(HttpError::HttpStatus(HttpStatusError::new(503, None))),
            None,
        ),
        (
            send_failure(std::io::Error::from(ErrorKind::InvalidData)),
            None,
        ),
        (
            ServiceError::McpError(McpError::internal_error("tool failed", None)),
            None,
        ),
        (
            ServiceError::Timeout {
                timeout: Duration::from_secs(30),
            },
            None,
        ),
        (ServiceError::UnexpectedResponse, None),
    ];
    for (error, expected) in cases {
        assert_eq!(LostSession::of(&error), expected, "{error:?}");
    }
    hanging_up.abort();
}

#[test]
fn case_insensitive_route_lookup() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let mut routes = HashMap::new();
    routes.insert(
        "Slack__search_messages".to_string(),
        (
            "slack".to_string(),
            "conversations_search_messages".to_string(),
        ),
    );

    router.cache.store(Arc::new(
        RouterSnapshot {
            routes,
            ..Default::default()
        }
        .with_indexes(),
    ));

    let snapshot = router.cache.load();
    assert!(snapshot.routes.contains_key("Slack__search_messages"));
    let found = snapshot
        .resolve_route("slack__search_messages")
        .expect("case-insensitive route lookup");
    assert_eq!(found.0, "slack");
    assert_eq!(found.1, "conversations_search_messages");
}

#[tokio::test(start_paused = true)]
async fn call_tool_times_out_waiting_for_semaphore() {
    let server_manager = Arc::new(ServerManager::new());
    let router = ToolRouter::new(server_manager.clone(), RouterConfig::default());

    let upstream =
        connect_subscribable_upstream("busy-server", SubscribableUpstreamState::new(&[])).await;
    server_manager.replace_server("busy-server", upstream).await;

    server_manager.apply_live_settings(
        "busy-server",
        &crate::config::ServerConfig {
            max_concurrent: 0,
            ..Default::default()
        },
    );

    let mut routes = HashMap::new();
    routes.insert(
        "Busy__tool".to_string(),
        ("busy-server".to_string(), "tool".to_string()),
    );
    router.cache.store(Arc::new(
        RouterSnapshot {
            routes,
            ..Default::default()
        }
        .with_indexes(),
    ));

    let call = router.call_tool("Busy__tool", None);
    tokio::pin!(call);

    tokio::time::advance(Duration::from_secs(31)).await;

    let err = call.await.unwrap_err();
    assert!(
        err.message.contains("server overloaded"),
        "unexpected error: {err:?}"
    );
}

#[tokio::test]
async fn cancellation_while_queued_releases_the_call_without_sending_it() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(sm.clone(), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&[]);
    sm.replace_server(
        "busy",
        connect_subscribable_upstream("busy", state.clone()).await,
    )
    .await;
    publish_tool_route_snapshot(&router, "Busy__tool", "busy");
    let slots = sm.call_slots("busy").unwrap();
    let _held = slots
        .acquire_many(slots.available_permits() as u32)
        .await
        .unwrap();
    let context =
        DownstreamCallContext::ipc("waiting", RequestId::Number(9), ClientType::Unknown, None);
    let future = router.call_tool_with_context("Busy__tool", None, None, Some(context.clone()));
    tokio::pin!(future);
    assert!(futures::poll!(&mut future).is_pending());
    router.cancel_downstream_request(&context, None);
    let error = tokio::time::timeout(Duration::from_secs(1), future)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code.0, -32800);
    assert_eq!(router.active_call_count(), 0);
    assert_eq!(state.tool_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn queued_tool_call_resolves_reconnected_upstream_after_permit() {
    let server_manager = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(
        Arc::clone(&server_manager),
        RouterConfig::default(),
    ));
    let old_state = SubscribableUpstreamState::new(&[]);
    let old_upstream = connect_subscribable_upstream("queued-server", Arc::clone(&old_state)).await;
    server_manager
        .replace_server("queued-server", old_upstream)
        .await;

    server_manager.apply_live_settings(
        "queued-server",
        &crate::config::ServerConfig {
            max_concurrent: 0,
            ..Default::default()
        },
    );
    let semaphore = server_manager
        .call_slots("queued-server")
        .expect("queued-server has slots");
    publish_tool_route_snapshot(&router, "Queued__tool", "queued-server");

    let call_router = Arc::clone(&router);
    let call = tokio::spawn(async move {
        call_router
            .call_tool_with_context(
                "Queued__tool",
                None,
                None,
                Some(DownstreamCallContext::ipc(
                    "queued-client",
                    RequestId::Number(1),
                    ClientType::Unknown,
                    None,
                )),
            )
            .await
    });
    while router.active_call_count() == 0 {
        tokio::task::yield_now().await;
    }

    let replacement_state = SubscribableUpstreamState::new(&[]);
    let replacement =
        connect_subscribable_upstream("queued-server", Arc::clone(&replacement_state)).await;
    server_manager
        .replace_server("queued-server", replacement)
        .await;
    semaphore.add_permits(1);

    call.await
        .expect("queued call task")
        .expect("queued call should use replacement upstream");
    assert_eq!(
        old_state.tool_calls.load(Ordering::SeqCst),
        0,
        "the retired upstream must not receive the queued call"
    );
    assert_eq!(
        replacement_state.tool_calls.load(Ordering::SeqCst),
        1,
        "the live replacement must receive the queued call"
    );
}

#[test]
fn list_tools_page_for_client_uses_cursor_pagination() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());
    let tools: Vec<Tool> = (0..750)
        .map(|index| {
            Tool::new(
                Cow::Owned(format!("tool_{index}")),
                Cow::Borrowed("desc"),
                Arc::new(serde_json::Map::new()),
            )
        })
        .collect();
    router.cache.store(Arc::new(
        RouterSnapshot {
            tools_all: Arc::new(tools),
            ..Default::default()
        }
        .with_indexes(),
    ));

    let first = router
        .list_tools_page_for_client_session(
            ClientType::Unknown,
            None,
            None,
            Some(Default::default()),
        )
        .unwrap();
    assert_eq!(first.tools.len(), 500);
    assert!(first.next_cursor.is_some());

    let mut second_request = PaginatedRequestParams::default();
    second_request.cursor = first.next_cursor;
    let second = router
        .list_tools_page_for_client_session(
            ClientType::Unknown,
            None,
            None,
            Some(second_request.clone()),
        )
        .unwrap();
    assert_eq!(second.tools.len(), 250);
    assert!(second.next_cursor.is_none());
    router.cache.store(Arc::new(RouterSnapshot::default()));
    assert!(
        router
            .list_tools_page_for_client_session(
                ClientType::Unknown,
                None,
                None,
                Some(second_request)
            )
            .is_err()
    );
}

#[test]
fn paginated_result_returns_mid_cursor_page_from_borrowed_slice() {
    let items: Vec<i32> = (0..750).collect();

    let mut request = PaginatedRequestParams::default();
    request.cursor = Some("500".to_string());

    let (page, next_cursor) =
        paginated_result("tools/list", &items, Some(request), |page, next_cursor| {
            (page, next_cursor)
        })
        .unwrap();

    assert_eq!(page, items[500..750].to_vec());
    assert!(next_cursor.is_none());
}

/// A cursor Plug never gave out is refused, so a client that follows it is
/// not sent back to the first page forever. One past the end, left by items
/// that went away between pages, is the last page.
#[test]
fn a_page_for_an_unknown_cursor_is_refused_and_one_past_the_end_is_empty() {
    let items: Vec<i32> = (0..10).collect();
    let page = |cursor: &str| {
        let mut request = PaginatedRequestParams::default();
        request.cursor = Some(cursor.to_string());
        paginated_result("tools/list", &items, Some(request), |page, next| {
            (page, next)
        })
    };

    let error = page("not-a-cursor").unwrap_err();
    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    assert_eq!(page("500").unwrap(), (Vec::new(), None));
}

#[tokio::test]
async fn route_upstream_progress_publishes_targeted_notification() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());
    let mut rx = router.subscribe_notifications();
    let progress_token = ProgressToken(NumberOrString::String(Arc::from("progress-1")));

    router
        .register_active_call(
            42,
            ActiveCallRecord {
                downstream: DownstreamCallContext::ipc(
                    Arc::from("client-1"),
                    RequestId::from(NumberOrString::Number(1)),
                    crate::types::ClientType::Unknown,
                    None,
                ),
                upstream_server_id: "upstream".to_string(),
                upstream_request_id: None,
                downstream_progress_token: Some(progress_token.clone()),
                upstream_progress_token: Some(progress_token.clone()),
                pending_cancel_reason: None,
            },
        )
        .expect("register active call");

    router.route_upstream_progress(
        "upstream",
        ProgressNotificationParam::new(progress_token.clone(), 0.5).with_message("halfway"),
    );

    let notification = tokio::time::timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("notification arrives")
        .expect("notification channel open");

    match notification {
        ProtocolNotification::Progress { target, params } => {
            assert_eq!(
                target,
                NotificationTarget::Ipc {
                    client_id: Arc::from("client-1"),
                }
            );
            assert_eq!(params.progress_token, progress_token);
            assert_eq!(params.message.as_deref(), Some("halfway"));
        }
        other => panic!("unexpected notification: {other:?}"),
    }
}

#[test]
fn no_upstream_means_no_resource_completion_or_logging_capabilities() {
    let sm = Arc::new(ServerManager::new());
    let config = RouterConfig::default();
    let router = ToolRouter::new(sm, config);

    let caps = router.synthesized_capabilities_for_client(ClientType::Unknown);
    assert!(caps.resources.is_none());
    assert!(caps.completions.is_none());
    assert!(caps.logging.is_none());
}

#[test]
fn resource_updates_only_reach_subscribers_of_the_changed_uri() {
    let sm = Arc::new(ServerManager::new());
    let config = RouterConfig::default();
    let router = ToolRouter::new(sm, config);

    let target = NotificationTarget::Ipc {
        client_id: Arc::from("test-client"),
    };

    router.resource_subscriptions.insert_active_for_test(
        "file:///test",
        Some("files"),
        target.clone(),
    );

    let mut rx = router.subscribe_notifications();
    router.route_upstream_resource_updated(
        "files",
        ResourceUpdatedNotificationParam::new("file:///test"),
    );

    match rx.try_recv() {
        Ok(ProtocolNotification::ResourceUpdated {
            target: t, params, ..
        }) => {
            assert_eq!(t, target);
            assert_eq!(params.uri, "file:///test");
        }
        other => panic!("expected ResourceUpdated, got: {other:?}"),
    }

    router.route_upstream_resource_updated(
        "files",
        ResourceUpdatedNotificationParam::new("file:///other"),
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn route_upstream_logging_message_publishes_with_server_prefix() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());
    let mut rx = router.subscribe_logging();

    router.route_upstream_logging_message(
        "github",
        LoggingMessageNotificationParam::new(
            LoggingLevel::Warning,
            serde_json::json!("something happened"),
        )
        .with_logger("default"),
    );

    match rx.try_recv() {
        Ok(ProtocolNotification::LoggingMessage { params }) => {
            assert_eq!(params.logger.as_deref(), Some("github:default"));
            assert_eq!(params.level, LoggingLevel::Warning);
        }
        other => panic!("expected LoggingMessage, got: {other:?}"),
    }
}

#[test]
fn route_upstream_logging_message_filters_below_threshold() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());
    let mut rx = router.subscribe_logging();

    // Default level is Warning — debug should be filtered
    router.route_upstream_logging_message(
        "github",
        LoggingMessageNotificationParam::new(LoggingLevel::Debug, serde_json::json!("debug noise")),
    );

    assert!(rx.try_recv().is_err(), "debug message should be filtered");
}

#[test]
fn set_client_log_level_changes_effective_level() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    assert_eq!(router.log_level(), LoggingLevel::Warning);

    router.set_client_log_level("client-a", LoggingLevel::Debug);
    assert_eq!(router.log_level(), LoggingLevel::Debug);

    // Client B sets Error — most permissive (Debug) should win
    router.set_client_log_level("client-b", LoggingLevel::Error);
    assert_eq!(router.log_level(), LoggingLevel::Debug);

    router.remove_client_log_level("client-a");
    assert_eq!(router.log_level(), LoggingLevel::Error);

    router.remove_client_log_level("client-b");
    assert_eq!(router.log_level(), LoggingLevel::Warning);
}

#[test]
fn route_upstream_logging_respects_changed_level() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());
    let mut rx = router.subscribe_logging();

    router.set_client_log_level("client-a", LoggingLevel::Debug);

    router.route_upstream_logging_message(
        "server1",
        LoggingMessageNotificationParam::new(LoggingLevel::Debug, serde_json::json!("debug info")),
    );

    match rx.try_recv() {
        Ok(ProtocolNotification::LoggingMessage { params }) => {
            assert_eq!(params.level, LoggingLevel::Debug);
            assert_eq!(params.logger.as_deref(), Some("server1:default"));
        }
        other => panic!("expected LoggingMessage, got: {other:?}"),
    }
}

#[test]
fn logging_channel_is_separate_from_control_channel() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());
    let mut control_rx = router.subscribe_notifications();
    let mut logging_rx = router.subscribe_logging();

    router.route_upstream_logging_message(
        "server1",
        LoggingMessageNotificationParam::new(LoggingLevel::Warning, serde_json::json!("log msg")),
    );

    assert!(
        control_rx.try_recv().is_err(),
        "logging should not appear on control channel"
    );

    assert!(
        logging_rx.try_recv().is_ok(),
        "logging should appear on logging channel"
    );

    router.publish_protocol_notification(ProtocolNotification::ToolListChanged);

    assert!(
        control_rx.try_recv().is_ok(),
        "tool list changed should appear on control channel"
    );

    assert!(
        logging_rx.try_recv().is_err(),
        "tool list changed should not appear on logging channel"
    );
}

// ── Roots cache tests ──────────────────────────────────────────────

/// Helper to construct `Root`, which rmcp marks `#[non_exhaustive]`.
fn make_root(uri: &str, name: Option<&str>) -> Root {
    serde_json::from_value(serde_json::json!({
        "uri": uri,
        "name": name,
    }))
    .expect("valid Root JSON")
}

#[test]
fn list_roots_union_empty_when_no_clients() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let result = router.list_roots_union();
    assert!(result.roots.is_empty());
}

#[test]
fn set_roots_for_target_returns_true_on_first_insert() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let target = NotificationTarget::Ipc {
        client_id: Arc::from("client-1"),
    };
    let roots = vec![make_root("file:///project-a", Some("Project A"))];

    assert!(router.set_roots_for_target(target, roots));
}

#[test]
fn set_roots_for_target_returns_false_when_unchanged() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let target = NotificationTarget::Ipc {
        client_id: Arc::from("client-1"),
    };
    let roots = vec![make_root("file:///project-a", Some("Project A"))];

    router.set_roots_for_target(target.clone(), roots.clone());
    assert!(!router.set_roots_for_target(target, roots));
}

#[test]
fn set_roots_for_target_returns_true_when_changed() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let target = NotificationTarget::Ipc {
        client_id: Arc::from("client-1"),
    };
    let roots_a = vec![make_root("file:///project-a", Some("Project A"))];
    let roots_b = vec![make_root("file:///project-b", Some("Project B"))];

    router.set_roots_for_target(target.clone(), roots_a);
    assert!(router.set_roots_for_target(target, roots_b));
}

#[test]
fn clear_roots_for_target_returns_true_when_existed() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let target = NotificationTarget::Ipc {
        client_id: Arc::from("client-1"),
    };
    let roots = vec![make_root("file:///project-a", None)];

    router.set_roots_for_target(target.clone(), roots);
    assert!(router.clear_roots_for_target(&target));
}

#[test]
fn clear_roots_for_target_returns_false_when_not_existed() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let target = NotificationTarget::Ipc {
        client_id: Arc::from("client-nonexistent"),
    };
    assert!(!router.clear_roots_for_target(&target));
}

#[test]
fn list_roots_union_deduplicates_by_uri() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let target1 = NotificationTarget::Ipc {
        client_id: Arc::from("client-1"),
    };
    router.set_roots_for_target(
        target1,
        vec![
            make_root("file:///shared", Some("Shared from 1")),
            make_root("file:///only-1", Some("Only 1")),
        ],
    );

    let target2 = NotificationTarget::Http {
        session_id: Arc::from("session-2"),
    };
    router.set_roots_for_target(
        target2,
        vec![
            make_root("file:///shared", Some("Shared from 2")),
            make_root("file:///only-2", Some("Only 2")),
        ],
    );

    let result = router.list_roots_union();
    assert_eq!(result.roots.len(), 3);

    let uris: Vec<&str> = result.roots.iter().map(|r| r.uri.as_str()).collect();
    assert!(uris.contains(&"file:///shared"));
    assert!(uris.contains(&"file:///only-1"));
    assert!(uris.contains(&"file:///only-2"));
}

#[test]
fn list_roots_union_is_sorted_by_uri() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let target = NotificationTarget::Ipc {
        client_id: Arc::from("client-1"),
    };
    router.set_roots_for_target(
        target,
        vec![
            make_root("file:///z-project", None),
            make_root("file:///a-project", None),
            make_root("file:///m-project", None),
        ],
    );

    let result = router.list_roots_union();
    let uris: Vec<&str> = result.roots.iter().map(|r| r.uri.as_str()).collect();
    assert_eq!(
        uris,
        vec![
            "file:///a-project",
            "file:///m-project",
            "file:///z-project"
        ]
    );
}

#[test]
fn clear_roots_removes_from_union() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let target1 = NotificationTarget::Ipc {
        client_id: Arc::from("client-1"),
    };
    let target2 = NotificationTarget::Http {
        session_id: Arc::from("session-2"),
    };

    router.set_roots_for_target(target1.clone(), vec![make_root("file:///project-1", None)]);
    router.set_roots_for_target(target2, vec![make_root("file:///project-2", None)]);

    assert_eq!(router.list_roots_union().roots.len(), 2);

    router.clear_roots_for_target(&target1);
    let result = router.list_roots_union();
    assert_eq!(result.roots.len(), 1);
    assert_eq!(result.roots[0].uri, "file:///project-2");
}

// ── Upstream request ownership tests ───────────────────────────────

#[test]
fn test_upstream_request_lookup_requires_active_call() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    let result = router.active_call_for_upstream_request(
        "unknown-server",
        &RequestId::from(NumberOrString::Number(1)),
    );
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        err.message.contains("no active downstream call"),
        "expected 'no active downstream call' in error message, got: {}",
        err.message,
    );
}

#[test]
fn test_upstream_request_lookup_uses_request_id_not_server_uniqueness() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    router
        .register_active_call(
            1,
            ActiveCallRecord {
                downstream: DownstreamCallContext::ipc(
                    Arc::from("client-a"),
                    RequestId::from(NumberOrString::Number(1)),
                    crate::types::ClientType::Unknown,
                    None,
                ),
                upstream_server_id: "s1".to_string(),
                upstream_request_id: Some(RequestId::from(NumberOrString::Number(101))),
                downstream_progress_token: None,
                upstream_progress_token: None,
                pending_cancel_reason: None,
            },
        )
        .expect("register first active call");
    router
        .register_active_call(
            2,
            ActiveCallRecord {
                downstream: DownstreamCallContext::http(
                    Arc::from("session-b"),
                    RequestId::from(NumberOrString::Number(2)),
                    crate::types::ClientType::Unknown,
                ),
                upstream_server_id: "s1".to_string(),
                upstream_request_id: Some(RequestId::from(NumberOrString::Number(202))),
                downstream_progress_token: None,
                upstream_progress_token: None,
                pending_cancel_reason: None,
            },
        )
        .expect("register second active call");

    let result = router
        .active_call_for_upstream_request("s1", &RequestId::from(NumberOrString::Number(202)));
    assert!(result.is_ok(), "expected Ok, got: {result:?}");
    assert_eq!(
        result.unwrap().downstream.notification_target(),
        NotificationTarget::Http {
            session_id: Arc::from("session-b"),
        },
    );
}

#[test]
fn test_route_upstream_progress_restores_downstream_token() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(sm, RouterConfig::default()));
    let mut rx = router.subscribe_notifications();

    router
        .register_active_call(
            1,
            ActiveCallRecord {
                downstream: DownstreamCallContext::ipc(
                    Arc::from("client-a"),
                    RequestId::from(NumberOrString::Number(1)),
                    crate::types::ClientType::Unknown,
                    None,
                ),
                upstream_server_id: "s1".to_string(),
                upstream_request_id: Some(RequestId::from(NumberOrString::Number(101))),
                downstream_progress_token: Some(ProgressToken(NumberOrString::String(Arc::from(
                    "downstream-token",
                )))),
                upstream_progress_token: Some(ProgressToken(NumberOrString::String(Arc::from(
                    "upstream-token",
                )))),
                pending_cancel_reason: None,
            },
        )
        .expect("register active call");

    router.route_upstream_progress(
        "s1",
        ProgressNotificationParam::new(
            ProgressToken(NumberOrString::String(Arc::from("upstream-token"))),
            0.5,
        )
        .with_total(1.0),
    );

    let notification = rx.try_recv().expect("progress notification");
    match notification {
        ProtocolNotification::Progress { target, params } => {
            assert_eq!(
                target,
                NotificationTarget::Ipc {
                    client_id: Arc::from("client-a"),
                }
            );
            assert_eq!(
                params.progress_token,
                ProgressToken(NumberOrString::String(Arc::from("downstream-token")))
            );
        }
        other => panic!("expected progress notification, got {other:?}"),
    }
}

#[test]
fn test_anonymous_upstream_cancellation_preserves_active_call() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    router
        .register_active_call(
            1,
            ActiveCallRecord {
                downstream: DownstreamCallContext::ipc(
                    Arc::from("client-a"),
                    RequestId::from(NumberOrString::Number(1)),
                    crate::types::ClientType::Unknown,
                    None,
                ),
                upstream_server_id: "s1".to_string(),
                upstream_request_id: Some(RequestId::from(NumberOrString::Number(101))),
                downstream_progress_token: None,
                upstream_progress_token: None,
                pending_cancel_reason: None,
            },
        )
        .expect("register active call");

    router.route_upstream_cancelled(
        "s1",
        CancelledNotificationParam::new(None, Some("session closed".to_string())),
    );

    assert_eq!(router.active_call_count(), 1);
    assert!(router.active_calls.contains_key(&1));
}

#[test]
fn test_attach_upstream_request_id_preserves_pending_cancel_reason() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    router
        .register_active_call(
            1,
            ActiveCallRecord {
                downstream: DownstreamCallContext::ipc(
                    Arc::from("client-a"),
                    RequestId::from(NumberOrString::Number(1)),
                    crate::types::ClientType::Unknown,
                    None,
                ),
                upstream_server_id: "s1".to_string(),
                upstream_request_id: None,
                downstream_progress_token: None,
                upstream_progress_token: None,
                pending_cancel_reason: Some(Some("cancelled".to_string())),
            },
        )
        .expect("register active call");

    let progress_token = ProgressToken(NumberOrString::Number(43));
    router.attach_upstream_request_id(
        1,
        "s1",
        RequestId::from(NumberOrString::Number(42)),
        Some(progress_token.clone()),
    );
    let record = router.active_calls.get(&1).expect("active call").clone();
    assert_eq!(
        record.upstream_request_id,
        Some(RequestId::from(NumberOrString::Number(42)))
    );
    assert!(record.pending_cancel_reason.is_none());
    assert_eq!(record.upstream_progress_token, Some(progress_token.clone()));
    assert_eq!(
        router
            .upstream_progress_lookup
            .get(&UpstreamProgressKey {
                server_id: "s1".to_string(),
                progress_token,
            })
            .map(|entry| *entry),
        Some(1)
    );
}

#[test]
fn test_register_active_call_uses_upstream_progress_token_for_lookup() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(sm, RouterConfig::default());

    router
        .register_active_call(
            1,
            ActiveCallRecord {
                downstream: DownstreamCallContext::ipc(
                    Arc::from("client-a"),
                    RequestId::from(NumberOrString::Number(1)),
                    crate::types::ClientType::Unknown,
                    None,
                ),
                upstream_server_id: "s1".to_string(),
                upstream_request_id: Some(RequestId::from(NumberOrString::Number(42))),
                downstream_progress_token: Some(ProgressToken(NumberOrString::String(Arc::from(
                    "downstream-token",
                )))),
                upstream_progress_token: Some(ProgressToken(NumberOrString::String(Arc::from(
                    "upstream-token",
                )))),
                pending_cancel_reason: None,
            },
        )
        .expect("register active call");

    assert_eq!(
        router
            .upstream_progress_lookup
            .get(&UpstreamProgressKey {
                server_id: "s1".to_string(),
                progress_token: ProgressToken(NumberOrString::String(Arc::from("upstream-token",))),
            })
            .map(|entry| *entry),
        Some(1)
    );
    assert!(
        router
            .upstream_progress_lookup
            .get(&UpstreamProgressKey {
                server_id: "s1".to_string(),
                progress_token: ProgressToken(NumberOrString::String(Arc::from(
                    "downstream-token",
                ))),
            })
            .is_none()
    );
}

#[test]
fn mrtr_pair_policy_activates_only_native_modern_rounds() {
    use crate::protocol::ProtocolEra::{Legacy, Modern};

    assert!(mrtr_pair_supported(Modern, Modern, false, false));
    assert!(mrtr_pair_supported(Modern, Modern, true, false));
    assert!(mrtr_pair_supported(Modern, Legacy, false, false));
    assert!(mrtr_pair_supported(Legacy, Legacy, false, false));

    assert!(mrtr_pair_supported(Legacy, Modern, false, false));
    assert!(!mrtr_pair_supported(Modern, Legacy, true, false));
    assert!(!mrtr_pair_supported(Legacy, Modern, true, false));
    assert!(!mrtr_pair_supported(Modern, Modern, false, true));
}

// ─── refresh_tools ↔ subscription race tests ────────────────────────────────
//
// These drive `refresh_tools` itself against in-process duplex-connected
// upstreams whose `unsubscribe` handlers can be parked on per-URI gates,
// letting a test deterministically place a racing downstream subscribe or
// unsubscribe inside a refresh pass's prune/rebind window.

use rmcp::ServiceExt as _;

use crate::server::{UpstreamClientHandler, UpstreamServer};

pub(super) struct TestGate(tokio::sync::watch::Sender<bool>);

impl TestGate {
    pub(super) fn new(open: bool) -> Self {
        Self(tokio::sync::watch::Sender::new(open))
    }

    pub(super) fn open(&self) {
        self.0.send_replace(true);
    }

    pub(super) async fn wait(&self) {
        self.0
            .subscribe()
            .wait_for(|open| *open)
            .await
            .expect("gate sender is alive");
    }
}

/// Shared state backing a `SubscribableUpstreamHandler`: the resource list
/// it serves (mutable between refreshes to flip routes) and per-URI
/// subscribe/unsubscribe call logs plus gates.
pub(crate) struct SubscribableUpstreamState {
    resources: std::sync::Mutex<Vec<String>>,
    templates: std::sync::Mutex<Vec<String>>,
    completed_refs: std::sync::Mutex<Vec<String>>,
    list_calls: std::sync::atomic::AtomicUsize,
    list_gate: std::sync::Mutex<Option<Arc<TestGate>>>,
    list_entered: tokio::sync::Notify,
    subscribe_log: std::sync::Mutex<Vec<String>>,
    unsubscribe_log: std::sync::Mutex<Vec<String>>,
    subscribe_gates: std::sync::Mutex<HashMap<String, Arc<TestGate>>>,
    unsubscribe_gates: std::sync::Mutex<HashMap<String, Arc<TestGate>>>,
    subscribe_errors: std::sync::Mutex<HashSet<String>>,
    subscribe_entered: tokio::sync::Notify,
    unsubscribe_entered: tokio::sync::Notify,
    last_caps: std::sync::Mutex<Option<ClientCapabilities>>,
    pub(crate) tool_calls: std::sync::atomic::AtomicUsize,
    tool_gate: std::sync::Mutex<Option<Arc<TestGate>>>,
    tool_entered: tokio::sync::Notify,
    pub(crate) tool_requires_input: std::sync::atomic::AtomicBool,
    tool_growing_input: std::sync::atomic::AtomicBool,
}

impl SubscribableUpstreamState {
    pub(crate) fn new(resources: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            resources: std::sync::Mutex::new(resources.iter().map(|uri| uri.to_string()).collect()),
            templates: std::sync::Mutex::new(Vec::new()),
            completed_refs: std::sync::Mutex::new(Vec::new()),
            list_calls: std::sync::atomic::AtomicUsize::new(0),
            list_gate: std::sync::Mutex::new(None),
            list_entered: tokio::sync::Notify::new(),
            subscribe_log: std::sync::Mutex::new(Vec::new()),
            unsubscribe_log: std::sync::Mutex::new(Vec::new()),
            subscribe_gates: std::sync::Mutex::new(HashMap::new()),
            unsubscribe_gates: std::sync::Mutex::new(HashMap::new()),
            subscribe_errors: std::sync::Mutex::new(HashSet::new()),
            subscribe_entered: tokio::sync::Notify::new(),
            unsubscribe_entered: tokio::sync::Notify::new(),
            last_caps: Default::default(),
            tool_calls: std::sync::atomic::AtomicUsize::new(0),
            tool_gate: std::sync::Mutex::new(None),
            tool_entered: tokio::sync::Notify::new(),
            tool_requires_input: std::sync::atomic::AtomicBool::new(false),
            tool_growing_input: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn set_resources(&self, resources: &[&str]) {
        *self.resources.lock().unwrap() = resources.iter().map(|uri| uri.to_string()).collect();
    }

    fn close_list_gate(&self) -> Arc<TestGate> {
        let gate = Arc::new(TestGate::new(false));
        *self.list_gate.lock().unwrap() = Some(Arc::clone(&gate));
        gate
    }

    fn clear_list_gate(&self) {
        self.list_gate.lock().unwrap().take();
    }

    fn list_count(&self) -> usize {
        self.list_calls.load(Ordering::SeqCst)
    }

    /// All subsequent `resources/subscribe` calls for `uri` park until the
    /// returned gate is opened.
    fn close_subscribe_gate(&self, uri: &str) -> Arc<TestGate> {
        let gate = Arc::new(TestGate::new(false));
        self.subscribe_gates
            .lock()
            .unwrap()
            .insert(uri.to_string(), Arc::clone(&gate));
        gate
    }

    /// All subsequent `resources/unsubscribe` calls for `uri` park until the
    /// returned gate is opened.
    fn close_unsubscribe_gate(&self, uri: &str) -> Arc<TestGate> {
        let gate = Arc::new(TestGate::new(false));
        self.unsubscribe_gates
            .lock()
            .unwrap()
            .insert(uri.to_string(), Arc::clone(&gate));
        gate
    }

    /// All subsequent `resources/subscribe` calls for `uri` fail (after
    /// still being logged/counted) until `clear_subscribe_failure`.
    fn fail_subscribe(&self, uri: &str) {
        self.subscribe_errors
            .lock()
            .unwrap()
            .insert(uri.to_string());
    }

    fn clear_subscribe_failure(&self, uri: &str) {
        self.subscribe_errors.lock().unwrap().remove(uri);
    }

    fn subscribe_count(&self, uri: &str) -> usize {
        self.subscribe_log
            .lock()
            .unwrap()
            .iter()
            .filter(|logged| logged.as_str() == uri)
            .count()
    }

    fn unsubscribe_count(&self, uri: &str) -> usize {
        self.unsubscribe_log
            .lock()
            .unwrap()
            .iter()
            .filter(|logged| logged.as_str() == uri)
            .count()
    }
}

struct SubscribableUpstreamHandler {
    state: Arc<SubscribableUpstreamState>,
}

impl ServerHandler for SubscribableUpstreamHandler {
    fn get_info(&self) -> ServerInfo {
        let mut capabilities = ServerCapabilities::default();
        let mut resources = rmcp::model::ResourcesCapability::default();
        resources.subscribe = Some(true);
        resources.list_changed = Some(false);
        capabilities.resources = Some(resources);
        ServerInfo::new(capabilities)
    }

    fn list_resources(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourcesResult, McpError>> + Send + '_ {
        self.state.list_calls.fetch_add(1, Ordering::SeqCst);
        let uris = self.state.resources.lock().unwrap().clone();
        let gate = self.state.list_gate.lock().unwrap().clone();
        self.state.list_entered.notify_waiters();
        async move {
            if let Some(gate) = gate {
                gate.wait().await;
            }
            Ok(ListResourcesResult::with_all_items(
                uris.iter()
                    .map(|uri| Resource::new(uri.as_str(), uri.as_str()))
                    .collect(),
            ))
        }
    }

    fn list_resource_templates(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourceTemplatesResult, McpError>> + Send + '_ {
        let templates = self.state.templates.lock().unwrap().clone();
        std::future::ready(Ok(ListResourceTemplatesResult::with_all_items(
            templates
                .iter()
                .map(|uri| ResourceTemplate::new(uri.as_str(), uri.as_str()))
                .collect(),
        )))
    }

    fn complete(
        &self,
        request: CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CompleteResult, McpError>> + Send + '_ {
        if let Reference::Resource(resource) = &request.r#ref {
            self.state
                .completed_refs
                .lock()
                .unwrap()
                .push(resource.uri.clone());
        }
        std::future::ready(Ok(CompleteResult::default()))
    }

    fn subscribe(
        &self,
        request: SubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + Send + '_ {
        let state = Arc::clone(&self.state);
        async move {
            state
                .subscribe_log
                .lock()
                .unwrap()
                .push(request.uri.clone());
            let gate = state
                .subscribe_gates
                .lock()
                .unwrap()
                .get(&request.uri)
                .cloned();
            state.subscribe_entered.notify_waiters();
            if let Some(gate) = gate {
                gate.wait().await;
            }
            if state
                .subscribe_errors
                .lock()
                .unwrap()
                .contains(&request.uri)
            {
                return Err(McpError::internal_error(
                    "test-injected subscribe failure".to_string(),
                    None,
                ));
            }
            Ok(())
        }
    }

    fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + Send + '_ {
        let state = Arc::clone(&self.state);
        async move {
            state
                .unsubscribe_log
                .lock()
                .unwrap()
                .push(request.uri.clone());
            let gate = state
                .unsubscribe_gates
                .lock()
                .unwrap()
                .get(&request.uri)
                .cloned();
            state.unsubscribe_entered.notify_waiters();
            if let Some(gate) = gate {
                gate.wait().await;
            }
            Ok(())
        }
    }

    fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, McpError>> + Send + '_ {
        let state = Arc::clone(&self.state);
        async move {
            *state.last_caps.lock().unwrap() = _context.meta.client_capabilities();
            let invocation = state
                .tool_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            state.tool_entered.notify_one();
            let gate = state.tool_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.wait().await;
            }
            if state
                .tool_requires_input
                .load(std::sync::atomic::Ordering::SeqCst)
                && (request.input_responses.is_none()
                    || (state
                        .tool_growing_input
                        .load(std::sync::atomic::Ordering::SeqCst)
                        && invocation == 1))
            {
                let mut requests = InputRequests::from_iter([(
                    "answer".to_string(),
                    InputRequest::Elicitation(ElicitRequest::new(
                        ElicitRequestParams::UrlElicitationParams {
                            meta: None,
                            message: "Continue".to_string(),
                            url: "https://example.test/continue".to_string(),
                            elicitation_id: "answer".to_string(),
                        },
                    )),
                )]);
                if invocation == 1 {
                    requests.insert(
                        "details".to_string(),
                        InputRequest::Elicitation(ElicitRequest::new(
                            ElicitRequestParams::UrlElicitationParams {
                                meta: None,
                                message: "Provide more detail".repeat(64),
                                url: "https://example.test/details".to_string(),
                                elicitation_id: "details".to_string(),
                            },
                        )),
                    );
                }
                return Ok(rmcp::model::InputRequiredResult::new(
                    Some(requests),
                    Some(format!("raw-upstream-state-{invocation}")),
                )
                .into());
            }
            Ok(CallToolResult::success(Vec::new()).into())
        }
    }
}

/// Build a real, duplex-connected `UpstreamServer` backed by the given
/// state, mirroring the pattern in `server::tests`.
async fn connect_subscribable_upstream(
    name: &str,
    state: Arc<SubscribableUpstreamState>,
) -> UpstreamServer {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let server = SubscribableUpstreamHandler { state }
            .serve(server_transport)
            .await
            .expect("start subscribable upstream test server");
        let _ = server.waiting().await;
    });

    let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
    let handler = Arc::new(UpstreamClientHandler::new_for_tests(
        Arc::from(name.to_string()),
        Arc::clone(&tools),
        crate::server::no_events(),
    ));
    let client = handler
        .serve(client_transport)
        .await
        .expect("connect subscribable upstream test client");

    let mut capabilities = ServerCapabilities::default();
    let mut resources = rmcp::model::ResourcesCapability::default();
    resources.subscribe = Some(true);
    resources.list_changed = Some(false);
    capabilities.resources = Some(resources);

    UpstreamServer {
        capabilities,
        ..UpstreamServer::for_tests(name.to_string(), client, tools)
    }
}

pub(crate) async fn connect_modern_tool_upstream(
    name: &str,
    state: Arc<SubscribableUpstreamState>,
) -> UpstreamServer {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let server = SubscribableUpstreamHandler { state }
            .serve(server_transport)
            .await
            .expect("start modern tool upstream test server");
        let _ = server.waiting().await;
    });
    let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
    let handler = Arc::new(UpstreamClientHandler::new_for_tests_with_protocol(
        Arc::from(name.to_string()),
        Arc::clone(&tools),
        crate::server::no_events(),
        rmcp::model::ProtocolVersion::V_2026_07_28,
    ));
    use rmcp::ClientServiceExt as _;
    let client = handler
        .serve_with_lifecycle(
            client_transport,
            rmcp::ClientLifecycleMode::Discover {
                preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .expect("connect modern tool upstream test client");
    assert_eq!(
        client.peer().peer_info().unwrap().protocol_version,
        rmcp::model::ProtocolVersion::V_2026_07_28
    );
    UpstreamServer {
        protocol_era: crate::protocol::ProtocolEra::Modern,
        selected_protocol_version: crate::protocol::MODERN_PROTOCOL_VERSION.to_string(),
        ..UpstreamServer::for_tests(name.to_string(), client, tools)
    }
}

fn sub_target(id: &str) -> NotificationTarget {
    NotificationTarget::Ipc {
        client_id: Arc::from(id),
    }
}

#[tokio::test]
async fn overlapping_refreshes_share_one_trailing_pass_and_publish_fresh_catalog() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&["memory://old"]);
    sm.replace_server(
        "mock",
        connect_subscribable_upstream("mock", Arc::clone(&state)).await,
    )
    .await;
    router.refresh_tools().await;
    assert_eq!(state.list_count(), 1);

    let gate = state.close_list_gate();
    let entered = state.list_entered.notified();
    let leader_router = Arc::clone(&router);
    let leader = tokio::spawn(async move { leader_router.refresh_tools().await });
    entered.await;

    let followers_router = Arc::clone(&router);
    let followers = tokio::spawn(async move {
        futures::future::join_all((0..8).map(|_| followers_router.refresh_tools())).await;
    });
    for _ in 0..100 {
        if router.refresh_request_count.load(Ordering::SeqCst) == 10 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(router.refresh_request_count.load(Ordering::SeqCst), 10);
    assert!(
        router
            .refresh_coordinator
            .state
            .lock()
            .unwrap()
            .trailing_requested,
        "overlapping callers must request one trailing refresh"
    );

    state.set_resources(&["memory://new"]);
    state.clear_list_gate();
    gate.open();
    leader.await.unwrap();
    followers.await.unwrap();

    assert_eq!(router.refresh_request_count.load(Ordering::SeqCst), 10);
    assert_eq!(router.refresh_pass_count.load(Ordering::SeqCst), 3);
    assert_eq!(state.list_count(), 3, "initial + active + trailing");
    assert!(
        router
            .list_resources_for_client(None)
            .iter()
            .any(|resource| resource.uri == "memory://new"),
        "trailing pass must publish catalog state newer than active pass"
    );
    assert!(
        !router
            .list_resources_for_client(None)
            .iter()
            .any(|resource| resource.uri == "memory://old")
    );
}

#[tokio::test]
async fn cancelled_refresh_leader_does_not_wedge_waiting_refresh() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&["memory://old"]);
    sm.replace_server(
        "mock",
        connect_subscribable_upstream("mock", Arc::clone(&state)).await,
    )
    .await;
    router.refresh_tools().await;

    let gate = state.close_list_gate();
    let entered = state.list_entered.notified();
    let leader_router = Arc::clone(&router);
    let leader = tokio::spawn(async move { leader_router.refresh_tools().await });
    entered.await;

    let waiter_router = Arc::clone(&router);
    let waiter = tokio::spawn(async move { waiter_router.refresh_tools().await });
    for _ in 0..100 {
        if router
            .refresh_coordinator
            .state
            .lock()
            .unwrap()
            .trailing_requested
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    leader.abort();
    assert!(leader.await.unwrap_err().is_cancelled());

    state.set_resources(&["memory://recovered"]);
    state.clear_list_gate();
    gate.open();
    tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("waiting refresh must recover leadership after cancellation")
        .unwrap();
    assert!(
        router
            .list_resources_for_client(None)
            .iter()
            .any(|resource| resource.uri == "memory://recovered")
    );
}

/// Publish a snapshot whose `resource_routes` maps exactly `uri -> server`,
/// simulating a `refresh_tools` publish landing without running a pass (so
/// none of the pass's own reconciliation — classify, rebind, sweep — runs).
fn publish_route_snapshot(router: &ToolRouter, uri: &str, server_id: &str) {
    router.replace_snapshot(RouterSnapshot {
        resource_routes: HashMap::from([(uri.to_string(), server_id.to_string())]),
        ..Default::default()
    });
}

fn publish_tool_route_snapshot(router: &ToolRouter, tool: &str, server_id: &str) {
    publish_tool_route_snapshot_with_original(router, tool, server_id, "tool");
}

fn publish_tool_route_snapshot_with_original(
    router: &ToolRouter,
    tool: &str,
    server_id: &str,
    original_name: &str,
) {
    router.replace_snapshot(RouterSnapshot {
        routes: HashMap::from([(
            tool.to_string(),
            (server_id.to_string(), original_name.to_string()),
        )]),
        ..Default::default()
    });
}

pub(crate) fn publish_tool_route_snapshot_with_metadata(
    router: &ToolRouter,
    tool: &str,
    server_id: &str,
    description: &'static str,
) {
    router.replace_snapshot(RouterSnapshot {
        routes: HashMap::from([(
            tool.to_string(),
            (server_id.to_string(), "tool".to_string()),
        )]),
        tools_all: Arc::new(vec![Tool::new(
            Cow::Owned(tool.to_string()),
            Cow::Borrowed(description),
            Arc::new(serde_json::Map::new()),
        )]),
        ..Default::default()
    });
}

#[tokio::test]
async fn native_continuation_rejects_route_replacement_before_second_invocation() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&[]);
    let mut first = connect_subscribable_upstream("modern", Arc::clone(&state)).await;
    first.protocol_era = crate::protocol::ProtocolEra::Modern;
    sm.replace_server("modern", first).await;
    publish_tool_route_snapshot(&router, "Modern__tool", "modern");

    let principal = crate::types::PrincipalId::daemon_ipc(uuid::Uuid::from_u128(99));
    let mut params = CallToolRequestParams::new("Modern__tool");
    let input_requests = InputRequests::from_iter([(
        "answer".to_string(),
        InputRequest::Elicitation(ElicitRequest::new(
            ElicitRequestParams::UrlElicitationParams {
                meta: None,
                message: "Continue".to_string(),
                url: "https://example.test/continue".to_string(),
                elicitation_id: "answer".to_string(),
            },
        )),
    )]);
    let old = sm.get_upstream("modern").unwrap();
    let (route, _) = router.tool_route_identity("Modern__tool").unwrap();
    let binding = continuations::ContinuationBinding::new(
        &principal,
        continuations::canonical_tool_request_digest(&params),
        &format!("{}\0{}", route.server_id, route.original_name),
        route.route_generation,
        continuations::ContinuationKind::NativeToolRound,
    );
    let token = router
        .continuation_registry
        .insert(
            &principal,
            binding,
            128,
            NativeContinuation {
                upstream_request_state: Some("raw-upstream-state".to_string()),
                input_requests,
                route,
                upstream: Arc::clone(&old),
                round: 1,
                chain_expires_at: std::time::Instant::now() + MRTR_CHAIN_TTL,
            },
        )
        .unwrap();
    params.request_state = Some(token);
    params.input_responses = Some(InputResponses::from_iter([(
        "answer".to_string(),
        serde_json::json!({"action": "accept"}),
    )]));

    let mut replacement = connect_subscribable_upstream("modern", state).await;
    replacement.protocol_era = crate::protocol::ProtocolEra::Modern;
    sm.replace_server("modern", replacement).await;

    let context = DownstreamCallContext::ipc(
        "modern-client",
        RequestId::from(NumberOrString::Number(2)),
        ClientType::Unknown,
        None,
    )
    .with_local_principal(principal)
    .with_protocol(
        crate::protocol::ProtocolEra::Modern,
        crate::protocol::MODERN_PROTOCOL_VERSION,
    );
    let error = router
        .call_tool_round_with_context(params, None, Some(context))
        .await
        .expect_err("replacement route must invalidate the continuation");
    assert_eq!(error.code, ErrorCode(-32004));
    assert!(
        Arc::strong_count(&old) >= 2,
        "registry retains the exact old Arc"
    );
}

#[tokio::test]
async fn native_continuation_rejects_same_upstream_arc_tool_remap_before_invocation() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&[]);
    let upstream = connect_modern_tool_upstream("modern", Arc::clone(&state)).await;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot_with_original(&router, "Modern__tool", "modern", "old_tool");

    let principal = crate::types::PrincipalId::daemon_ipc(uuid::Uuid::from_u128(100));
    let mut params = CallToolRequestParams::new("Modern__tool");
    let input_requests = InputRequests::from_iter([(
        "answer".to_string(),
        InputRequest::Elicitation(ElicitRequest::new(
            ElicitRequestParams::UrlElicitationParams {
                meta: None,
                message: "Continue".to_string(),
                url: "https://example.test/continue".to_string(),
                elicitation_id: "answer".to_string(),
            },
        )),
    )]);
    let upstream = sm.get_upstream("modern").unwrap();
    let (route, _) = router.tool_route_identity("Modern__tool").unwrap();
    let binding = continuations::ContinuationBinding::new(
        &principal,
        continuations::canonical_tool_request_digest(&params),
        &format!("{}\0{}", route.server_id, route.original_name),
        route.route_generation,
        continuations::ContinuationKind::NativeToolRound,
    );
    let token = router
        .continuation_registry
        .insert(
            &principal,
            binding,
            128,
            NativeContinuation {
                upstream_request_state: Some("raw-upstream-state".to_string()),
                input_requests,
                route,
                upstream,
                round: 1,
                chain_expires_at: std::time::Instant::now() + MRTR_CHAIN_TTL,
            },
        )
        .unwrap();
    params.request_state = Some(token);
    params.input_responses = Some(InputResponses::from_iter([(
        "answer".to_string(),
        serde_json::json!({"action": "accept"}),
    )]));

    // The server Arc is unchanged; only the exposed-name mapping moved.
    publish_tool_route_snapshot_with_original(&router, "Modern__tool", "modern", "new_tool");
    let context = DownstreamCallContext::ipc(
        "modern-client",
        RequestId::from(NumberOrString::Number(3)),
        ClientType::Unknown,
        None,
    )
    .with_local_principal(principal)
    .with_protocol(
        crate::protocol::ProtocolEra::Modern,
        crate::protocol::MODERN_PROTOCOL_VERSION,
    );
    let error = router
        .call_tool_round_with_context(params, None, Some(context))
        .await
        .expect_err("same-Arc tool remap must invalidate the continuation");
    assert_eq!(error.code, ErrorCode(-32004));
    assert_eq!(
        state.tool_calls.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn full_continuation_count_and_byte_capacity_prevents_upstream_invocation() {
    let sm = Arc::new(ServerManager::new());
    let quotas = crate::admission::AdmissionQuotas::new(crate::admission::AdmissionQuotaConfig {
        continuations: 1,
        continuation_bytes: MRTR_MAX_BYTES,
        per_principal_divisor: 1,
        ..Default::default()
    });
    let router = Arc::new(ToolRouter::new_with_quotas(
        Arc::clone(&sm),
        RouterConfig::default(),
        quotas,
    ));
    let state = SubscribableUpstreamState::new(&[]);
    let upstream = connect_modern_tool_upstream("modern", Arc::clone(&state)).await;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot(&router, "Modern__tool", "modern");

    let principal = crate::types::PrincipalId::daemon_ipc(uuid::Uuid::from_u128(101));
    let _full = router
        .continuation_registry
        .reserve(&principal, MRTR_MAX_BYTES)
        .unwrap();
    let context = DownstreamCallContext::ipc(
        "modern-client",
        RequestId::from(NumberOrString::Number(4)),
        ClientType::Unknown,
        None,
    )
    .with_local_principal(principal)
    .with_protocol(
        crate::protocol::ProtocolEra::Modern,
        crate::protocol::MODERN_PROTOCOL_VERSION,
    );
    let error = router
        .call_tool_round_with_context(
            CallToolRequestParams::new("Modern__tool"),
            None,
            Some(context),
        )
        .await
        .expect_err("capacity must be reserved before the upstream call");
    assert_eq!(error.code, ErrorCode(-32007));
    assert_eq!(
        state.tool_calls.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn tools_only_oauth_grant_allows_modern_calls_but_never_continuations() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&[]);
    let upstream = connect_modern_tool_upstream("modern", Arc::clone(&state)).await;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot(&router, "Modern__tool", "modern");

    let principal =
        crate::types::PrincipalId::downstream_oauth("https://issuer.example", "client", "plug");
    let context = DownstreamCallContext::http(
        "modern-session",
        RequestId::from(NumberOrString::Number(9)),
        ClientType::Unknown,
    )
    .with_authorization(principal, ["tools:read".to_owned()])
    .with_protocol(
        crate::protocol::ProtocolEra::Modern,
        crate::protocol::MODERN_PROTOCOL_VERSION,
    );

    let tool = "Modern__tool";
    context
        .authorize(crate::admission::MethodFamily::ToolsCall)
        .unwrap();
    router
        .ensure_tool_round_supported(tool, &context, false, false)
        .unwrap();
    let denied = router
        .ensure_tool_round_supported(tool, &context, true, false)
        .unwrap_err();
    assert_eq!(denied.code, ErrorCode(-32005));
    let call = || {
        router.call_tool_round_with_context(
            CallToolRequestParams::new(tool),
            None,
            Some(context.clone()),
        )
    };
    assert!(matches!(
        call().await.unwrap(),
        CallToolResponse::Complete(_)
    ));
    assert_eq!(
        *state.last_caps.lock().unwrap(),
        Some(ClientCapabilities::default())
    );
    state
        .tool_requires_input
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let denied = call().await.unwrap_err();
    assert_eq!(denied.data.unwrap()["retryable"], false);
    assert_eq!(
        state.tool_calls.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    assert_eq!(router.continuation_registry.len(), 0);
}

#[tokio::test]
async fn default_oauth_grant_allows_plain_tool_call_to_modern_upstream() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&[]);
    let upstream = connect_modern_tool_upstream("modern", Arc::clone(&state)).await;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot(&router, "Modern__tool", "modern");

    let principal =
        crate::types::PrincipalId::downstream_oauth("https://issuer.example", "client", "plug");
    let context = DownstreamCallContext::http(
        "modern-session",
        RequestId::from(NumberOrString::Number(9)),
        ClientType::Unknown,
    )
    .with_authorization(
        principal,
        crate::admission::DEFAULT_DOWNSTREAM_OAUTH_SCOPES.map(str::to_string),
    )
    .with_protocol(
        crate::protocol::ProtocolEra::Modern,
        crate::protocol::MODERN_PROTOCOL_VERSION,
    );

    let response = router
        .call_tool_round_with_context(
            CallToolRequestParams::new("Modern__tool"),
            None,
            Some(context),
        )
        .await
        .expect("the full default grant must admit a plain modern tool call");

    assert!(matches!(response, CallToolResponse::Complete(_)));
    assert_eq!(
        state.tool_calls.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(router.continuation_registry.len(), 0);
}

#[tokio::test]
async fn native_modern_upstream_completes_a_real_two_round_tool_call() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&[]);
    state
        .tool_requires_input
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let upstream = connect_modern_tool_upstream("modern", Arc::clone(&state)).await;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot(&router, "Modern__tool", "modern");

    let principal = crate::types::PrincipalId::daemon_ipc(uuid::Uuid::from_u128(102));
    let context = DownstreamCallContext::ipc(
        "modern-client",
        RequestId::from(NumberOrString::Number(5)),
        ClientType::Unknown,
        None,
    )
    .with_local_principal(principal.clone())
    .with_protocol(
        crate::protocol::ProtocolEra::Modern,
        crate::protocol::MODERN_PROTOCOL_VERSION,
    );
    let first = router
        .call_tool_round_with_context(
            CallToolRequestParams::new("Modern__tool"),
            None,
            Some(context.clone()),
        )
        .await
        .unwrap();
    let CallToolResponse::InputRequired(first) = first else {
        panic!("first round must request input")
    };
    let plug_state = first.request_state.expect("Plug continuation state");
    assert_ne!(plug_state, "raw-upstream-state");

    // A catalog refresh that allocates a new snapshot but preserves the exact
    // tool route and upstream instance must not strand the parked round.
    publish_tool_route_snapshot_with_metadata(
        &router,
        "Modern__tool",
        "modern",
        "metadata-only refresh",
    );
    assert_eq!(router.continuation_registry.len(), 1);

    let mut second = CallToolRequestParams::new("Modern__tool");
    second.request_state = Some(plug_state);
    second.input_responses = Some(InputResponses::from_iter([(
        "answer".to_string(),
        serde_json::json!({"action": "accept"}),
    )]));
    let result = router
        .call_tool_round_with_context(second, None, Some(context))
        .await
        .unwrap();
    assert!(matches!(result, CallToolResponse::Complete(_)));
    assert_eq!(
        state.tool_calls.load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}

#[tokio::test]
async fn continuation_keeps_max_byte_reservation_across_larger_second_input_required() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&[]);
    state
        .tool_requires_input
        .store(true, std::sync::atomic::Ordering::SeqCst);
    state
        .tool_growing_input
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let upstream = connect_modern_tool_upstream("modern", Arc::clone(&state)).await;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot(&router, "Modern__tool", "modern");

    let principal = crate::types::PrincipalId::daemon_ipc(uuid::Uuid::from_u128(103));
    let context = DownstreamCallContext::ipc(
        "modern-client",
        RequestId::from(NumberOrString::Number(8)),
        ClientType::Unknown,
        None,
    )
    .with_local_principal(principal)
    .with_protocol(
        crate::protocol::ProtocolEra::Modern,
        crate::protocol::MODERN_PROTOCOL_VERSION,
    );

    let first = router
        .call_tool_round_with_context(
            CallToolRequestParams::new("Modern__tool"),
            None,
            Some(context.clone()),
        )
        .await
        .unwrap();
    let CallToolResponse::InputRequired(first) = first else {
        panic!("first round must request input")
    };
    let mut second = CallToolRequestParams::new("Modern__tool");
    second.request_state = first.request_state;
    second.input_responses = Some(InputResponses::from_iter([(
        "answer".to_string(),
        serde_json::json!({"action": "accept"}),
    )]));
    let second = router
        .call_tool_round_with_context(second, None, Some(context.clone()))
        .await
        .unwrap();
    let CallToolResponse::InputRequired(second) = second else {
        panic!("second round must return a larger input request set")
    };
    assert_eq!(second.input_requests.as_ref().unwrap().len(), 2);

    let mut third = CallToolRequestParams::new("Modern__tool");
    third.request_state = second.request_state;
    third.input_responses = Some(InputResponses::from_iter([
        (
            "answer".to_string(),
            serde_json::json!({"action": "accept"}),
        ),
        (
            "details".to_string(),
            serde_json::json!({"action": "accept"}),
        ),
    ]));
    assert!(matches!(
        router
            .call_tool_round_with_context(third, None, Some(context))
            .await
            .unwrap(),
        CallToolResponse::Complete(_)
    ));
    assert_eq!(
        state.tool_calls.load(std::sync::atomic::Ordering::SeqCst),
        3
    );
}

#[tokio::test]
async fn oauth_revocation_while_upstream_response_is_paused_cannot_park_state() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&[]);
    state
        .tool_requires_input
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let gate = Arc::new(TestGate::new(false));
    *state.tool_gate.lock().unwrap() = Some(Arc::clone(&gate));
    let upstream = connect_modern_tool_upstream("modern", Arc::clone(&state)).await;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot(&router, "Modern__tool", "modern");

    let principal =
        crate::types::PrincipalId::downstream_oauth("https://issuer.example", "client", "plug");
    let lifecycle = crate::downstream_oauth::PrincipalLifecycleLease::active_for_tests();
    let context = DownstreamCallContext::http(
        "modern-session",
        RequestId::from(NumberOrString::Number(6)),
        ClientType::Unknown,
    )
    .with_authorization(
        principal.clone(),
        [
            "tools:read".to_string(),
            "continuations:complete".to_string(),
        ],
    )
    .with_principal_lifecycle(lifecycle.clone())
    .with_protocol(
        crate::protocol::ProtocolEra::Modern,
        crate::protocol::MODERN_PROTOCOL_VERSION,
    );
    let request_router = Arc::clone(&router);
    let request = tokio::spawn(async move {
        request_router
            .call_tool_round_with_context(
                CallToolRequestParams::new("Modern__tool"),
                None,
                Some(context),
            )
            .await
    });
    state.tool_entered.notified().await;
    lifecycle.deactivate_for_tests();
    router
        .cleanup_tasks_for_owner(&crate::tasks::TaskOwner::new(principal.owner_key()))
        .await;
    gate.open();

    let error = request
        .await
        .unwrap()
        .expect_err("revoked lifecycle must reject the paused response");
    assert_eq!(error.code, ErrorCode(-32001));
    assert_eq!(router.continuation_registry.len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_refresh_after_final_precheck_cannot_publish_parked_state() {
    let sm = Arc::new(ServerManager::new());
    let quotas = crate::admission::AdmissionQuotas::new(crate::admission::AdmissionQuotaConfig {
        continuations: 1,
        continuation_bytes: MRTR_MAX_BYTES,
        per_principal_divisor: 1,
        ..Default::default()
    });
    let router = Arc::new(ToolRouter::new_with_quotas(
        Arc::clone(&sm),
        RouterConfig::default(),
        quotas,
    ));
    let state = SubscribableUpstreamState::new(&[]);
    state
        .tool_requires_input
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let upstream = connect_modern_tool_upstream("modern", state).await;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot_with_original(&router, "Modern__tool", "modern", "old_tool");
    let gate = Arc::new(ContinuationInsertGate {
        entered: Arc::new(std::sync::Barrier::new(2)),
        release: Arc::new(std::sync::Barrier::new(2)),
    });
    router.set_continuation_insert_gate(Some(Arc::clone(&gate)));
    let principal = crate::types::PrincipalId::daemon_ipc(uuid::Uuid::from_u128(105));
    let context = DownstreamCallContext::ipc(
        "modern-client",
        RequestId::from(NumberOrString::Number(10)),
        ClientType::Unknown,
        None,
    )
    .with_local_principal(principal.clone())
    .with_protocol(
        crate::protocol::ProtocolEra::Modern,
        crate::protocol::MODERN_PROTOCOL_VERSION,
    );
    let request_router = Arc::clone(&router);
    let request = tokio::spawn(async move {
        request_router
            .call_tool_round_with_context(
                CallToolRequestParams::new("Modern__tool"),
                None,
                Some(context),
            )
            .await
    });
    gate.entered.wait();
    publish_tool_route_snapshot_with_original(&router, "Modern__tool", "modern", "new_tool");
    gate.release.wait();

    let error = request
        .await
        .unwrap()
        .expect_err("old-generation reservation must not publish after refresh");
    assert_eq!(error.code, ErrorCode(-32004));
    assert_eq!(router.continuation_registry.len(), 0);
    assert!(
        router
            .continuation_registry
            .reserve(&principal, MRTR_MAX_BYTES)
            .is_ok(),
        "failed publication must release both quota leases"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ipc_principal_cleanup_after_final_precheck_cannot_publish_parked_state() {
    let sm = Arc::new(ServerManager::new());
    let quotas = crate::admission::AdmissionQuotas::new(crate::admission::AdmissionQuotaConfig {
        continuations: 1,
        continuation_bytes: MRTR_MAX_BYTES,
        per_principal_divisor: 1,
        ..Default::default()
    });
    let router = Arc::new(ToolRouter::new_with_quotas(
        Arc::clone(&sm),
        RouterConfig::default(),
        quotas,
    ));
    let state = SubscribableUpstreamState::new(&[]);
    state
        .tool_requires_input
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let upstream = connect_modern_tool_upstream("modern", state).await;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot(&router, "Modern__tool", "modern");
    let gate = Arc::new(ContinuationInsertGate {
        entered: Arc::new(std::sync::Barrier::new(2)),
        release: Arc::new(std::sync::Barrier::new(2)),
    });
    router.set_continuation_insert_gate(Some(Arc::clone(&gate)));
    let principal = crate::downstream_identity::ipc_registry_principal("ipc-client-race");
    let context = DownstreamCallContext::ipc(
        "modern-client",
        RequestId::from(NumberOrString::Number(11)),
        ClientType::Unknown,
        None,
    )
    .with_local_principal(principal.clone())
    .with_protocol(
        crate::protocol::ProtocolEra::Modern,
        crate::protocol::MODERN_PROTOCOL_VERSION,
    );
    let request_router = Arc::clone(&router);
    let request = tokio::spawn(async move {
        request_router
            .call_tool_round_with_context(
                CallToolRequestParams::new("Modern__tool"),
                None,
                Some(context),
            )
            .await
    });
    gate.entered.wait();
    router.revoke_continuations_for_principal(&principal);
    gate.release.wait();

    let error = request
        .await
        .unwrap()
        .expect_err("revoked owner generation must not publish after IPC cleanup");
    assert_eq!(error.code, ErrorCode(-32004));
    assert_eq!(router.continuation_registry.len(), 0);
    assert!(
        router
            .continuation_registry
            .reserve(&principal, MRTR_MAX_BYTES)
            .is_ok(),
        "failed publication must release both quota leases"
    );
}

#[tokio::test]
async fn legacy_task_to_modern_upstream_is_rejected_before_task_or_tool_effect() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&[]);
    let mut upstream = connect_subscribable_upstream("modern", Arc::clone(&state)).await;
    upstream.protocol_era = crate::protocol::ProtocolEra::Modern;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot(&router, "Modern__tool", "modern");
    let downstream = DownstreamCallContext::ipc(
        "test-client",
        RequestId::Number(1),
        ClientType::Unknown,
        None,
    );

    let error = router
        .ensure_tool_round_supported("Modern__tool", &downstream, false, true)
        .expect_err("legacy task cannot target a modern upstream");
    assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND);
    assert_eq!(
        state.tool_calls.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn legacy_invoke_runs_a_single_round_on_a_modern_target() {
    let sm = Arc::new(ServerManager::new());
    let config = RouterConfig {
        meta_tool_mode: true,
        ..Default::default()
    };
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), config));
    let state = SubscribableUpstreamState::new(&[]);
    let upstream = connect_modern_tool_upstream("modern", Arc::clone(&state)).await;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot(&router, "Modern__tool", "modern");
    let context = DownstreamCallContext::ipc(
        "legacy-client",
        RequestId::from(NumberOrString::Number(7)),
        ClientType::Unknown,
        None,
    );
    let arguments = serde_json::Map::from_iter([
        ("tool_name".to_string(), serde_json::json!("Modern__tool")),
        ("arguments".to_string(), serde_json::json!({})),
    ]);

    router
        .call_tool_with_context("plug__invoke_tool", Some(arguments), None, Some(context))
        .await
        .expect("single round invocation");
    assert_eq!(
        state.tool_calls.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn legacy_client_on_modern_upstream_never_parks_or_replays_input() {
    use std::sync::atomic::Ordering::SeqCst;
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&[]);
    let upstream = connect_modern_tool_upstream("modern", Arc::clone(&state)).await;
    sm.replace_server("modern", upstream).await;
    let tool = "Modern__tool";
    publish_tool_route_snapshot(&router, tool, "modern");
    let context =
        DownstreamCallContext::ipc("legacy", RequestId::Number(1), ClientType::Unknown, None);
    router
        .ensure_tool_round_supported(tool, &context, false, false)
        .unwrap();
    assert!(
        router
            .ensure_tool_round_supported(tool, &context, true, false)
            .is_err()
    );
    let call = || {
        router.call_tool_round_with_context(
            CallToolRequestParams::new(tool),
            None,
            Some(context.clone()),
        )
    };
    assert!(matches!(
        call().await.unwrap(),
        CallToolResponse::Complete(_)
    ));
    assert_eq!(
        *state.last_caps.lock().unwrap(),
        Some(ClientCapabilities::default())
    );
    assert_eq!(state.tool_calls.load(SeqCst), 1);
    state.tool_requires_input.store(true, SeqCst);
    let error = call().await.expect_err("legacy cannot resume a round");
    assert_eq!(error.data.as_ref().unwrap()["retryable"], false);
    assert!(!format!("{error:?}").contains("raw-upstream-state"));
    assert_eq!(state.tool_calls.load(SeqCst), 2);
    assert_eq!(router.continuation_registry.len(), 0);
}

#[tokio::test]
async fn invoke_meta_tool_suppresses_modern_to_modern_input_required_before_invocation() {
    let sm = Arc::new(ServerManager::new());
    let config = RouterConfig {
        meta_tool_mode: true,
        ..Default::default()
    };
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), config));
    let state = SubscribableUpstreamState::new(&[]);
    state
        .tool_requires_input
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let upstream = connect_modern_tool_upstream("modern", Arc::clone(&state)).await;
    sm.replace_server("modern", upstream).await;
    publish_tool_route_snapshot(&router, "Modern__tool", "modern");
    let context = DownstreamCallContext::ipc(
        "modern-client",
        RequestId::from(NumberOrString::Number(9)),
        ClientType::Unknown,
        None,
    )
    .with_local_principal(crate::types::PrincipalId::daemon_ipc(
        uuid::Uuid::from_u128(104),
    ))
    .with_protocol(
        crate::protocol::ProtocolEra::Modern,
        crate::protocol::MODERN_PROTOCOL_VERSION,
    );
    let arguments = serde_json::Map::from_iter([
        ("tool_name".to_string(), serde_json::json!("Modern__tool")),
        ("arguments".to_string(), serde_json::json!({})),
    ]);

    let error = router
        .call_tool_with_context("plug__invoke_tool", Some(arguments), None, Some(context))
        .await
        .expect_err("meta-tool cannot represent a modern InputRequired response");
    assert_eq!(error.code, ErrorCode::METHOD_NOT_FOUND);
    assert_eq!(
        state.tool_calls.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

/// Reading, completing and subscribing find a resource's server the same
/// way: through a template it advertises, or the server a skill URI names.
#[tokio::test]
async fn templated_and_skill_uris_subscribe_and_complete_where_they_read() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
    let state = SubscribableUpstreamState::new(&["skill://refunds/SKILL.md"]);
    state
        .templates
        .lock()
        .unwrap()
        .push("memory://notes/{id}".to_string());
    sm.replace_server(
        "notes",
        connect_subscribable_upstream("notes", Arc::clone(&state)).await,
    )
    .await;
    router.refresh_tools().await;

    router
        .subscribe_resource("memory://notes/7", sub_target("a"), None)
        .await
        .expect("a URI the template matches subscribes");
    router
        .subscribe_resource("skill://notes/refunds/notes.md", sub_target("a"), None)
        .await
        .expect("an unlisted skill file subscribes on its server");
    assert_eq!(state.subscribe_count("memory://notes/7"), 1);
    assert_eq!(state.subscribe_count("skill://refunds/notes.md"), 1);

    // A refresh keeps both: their URIs still resolve to the same server.
    router.refresh_tools().await;
    assert_eq!(state.unsubscribe_count("memory://notes/7"), 0);
    assert_eq!(state.unsubscribe_count("skill://refunds/notes.md"), 0);
    let unsubscribed = state.unsubscribe_entered.notified();
    router
        .unsubscribe_resource("memory://notes/7", &sub_target("a"))
        .await
        .unwrap();
    unsubscribed.await;
    assert_eq!(state.unsubscribe_count("memory://notes/7"), 1);

    for uri in ["memory://notes/7", "skill://notes/refunds/notes.md"] {
        router
            .complete_request(
                CompleteRequestParams::new(
                    Reference::for_resource(uri),
                    ArgumentInfo::new("id", "7"),
                ),
                None,
            )
            .await
            .expect("completion finds the server a read finds");
    }
    assert_eq!(
        *state.completed_refs.lock().unwrap(),
        vec![
            "memory://notes/7".to_string(),
            "skill://refunds/notes.md".to_string()
        ]
    );
}

/// Race manifestation 1 (rebind side): a last-member unsubscribe lands
/// while a `refresh_tools` pass that will rebind the URI is still inside
/// its (pre-publish) prune phase, so the rebind reaches a zero-member
/// entry whose drain is still in flight. Without the empty-entry guard,
/// rebind revived the entry onto the new owner: a zero-member Active entry
/// holding a live new-owner subscription nothing would ever drain.
#[tokio::test]
async fn refresh_rebind_with_racing_last_unsubscribe_leaves_no_orphan() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));

    let old_state = SubscribableUpstreamState::new(&["memory://x", "memory://y"]);
    let new_state = SubscribableUpstreamState::new(&[]);
    sm.replace_server(
        "old",
        connect_subscribable_upstream("old", Arc::clone(&old_state)).await,
    )
    .await;
    sm.replace_server(
        "new",
        connect_subscribable_upstream("new", Arc::clone(&new_state)).await,
    )
    .await;

    router.refresh_tools().await;
    assert_eq!(
        router.cache.load().resource_routes.get("memory://x"),
        Some(&"old".to_string())
    );

    router
        .subscribe_resource("memory://x", sub_target("a"), None)
        .await
        .unwrap();
    router
        .subscribe_resource("memory://y", sub_target("c"), None)
        .await
        .unwrap();
    assert_eq!(old_state.subscribe_count("memory://x"), 1);

    // Flip the routes: x migrates old -> new (Rebind), y vanishes (Prune).
    old_state.set_resources(&[]);
    new_state.set_resources(&["memory://x"]);
    let gate_y = old_state.close_unsubscribe_gate("memory://y");
    let gate_x = old_state.close_unsubscribe_gate("memory://x");

    // Start the refresh; its prune(y) drain parks inside the old server's
    // unsubscribe handler, holding the pass in its pre-publish window.
    let entered_y = old_state.unsubscribe_entered.notified();
    let refresh_router = Arc::clone(&router);
    let refresh = tokio::spawn(async move { refresh_router.refresh_tools().await });
    entered_y.await;

    // The last member of x unsubscribes inside the window. The entry
    // empties and its drain is gated; when the refresh proceeds to
    // rebind(x), the entry is still present with zero members.
    let entered_x = old_state.unsubscribe_entered.notified();
    router
        .unsubscribe_resource("memory://x", &sub_target("a"))
        .await
        .unwrap();

    gate_y.open();
    // Whichever drain generation performs the upstream call (the member's
    // gated drain, or the guard's drain queued behind it) enters here.
    entered_x.await;
    gate_x.open();
    refresh.await.unwrap();

    // Let any superseded drain finish its no-op before asserting.
    for _ in 0..50 {
        if router.resource_subscriptions.is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }

    assert!(
        router
            .resource_subscriptions
            .members_snapshot("memory://x")
            .is_none(),
        "no zero-member entry may survive the rebind"
    );
    assert_eq!(router.resource_subscriptions.len(), 0);
    assert_eq!(
        new_state.subscribe_count("memory://x"),
        0,
        "the new owner must never be subscribed for an emptied entry"
    );
    assert_eq!(new_state.unsubscribe_count("memory://x"), 0);
    assert_eq!(old_state.subscribe_count("memory://x"), 1);
    assert!(
        old_state.unsubscribe_count("memory://x") >= 1,
        "the old owner must end unsubscribed"
    );
    assert_eq!(old_state.unsubscribe_count("memory://y"), 1);
}

/// Shared setup for the prune-side race (manifestation 3): a downstream
/// subscribe lands while a `refresh_tools` pass is draining the URI's
/// prune (pre-publish), resolves the OLD route, and supersedes the drain;
/// the published snapshot then has no route for the URI. Returns with the
/// racing subscriber tracked on the old owner and the route gone.
async fn setup_subscribe_racing_prune() -> (
    Arc<ServerManager>,
    Arc<ToolRouter>,
    Arc<SubscribableUpstreamState>,
) {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));

    let old_state = SubscribableUpstreamState::new(&["memory://x"]);
    sm.replace_server(
        "old",
        connect_subscribable_upstream("old", Arc::clone(&old_state)).await,
    )
    .await;

    router.refresh_tools().await;
    router
        .subscribe_resource("memory://x", sub_target("a"), None)
        .await
        .unwrap();

    // The route vanishes; the refresh's prune drain parks inside the old
    // server's unsubscribe handler, pre-publish.
    old_state.set_resources(&[]);
    let gate_x = old_state.close_unsubscribe_gate("memory://x");
    let entered_x = old_state.unsubscribe_entered.notified();
    let refresh_router = Arc::clone(&router);
    let refresh = tokio::spawn(async move { refresh_router.refresh_tools().await });
    entered_x.await;

    // B subscribes in the window: the wrapper resolves the still-published
    // OLD snapshot, and the registry replaces the Draining entry with a
    // fresh generation queued behind the parked drain.
    let subscribe_router = Arc::clone(&router);
    let b = tokio::spawn(async move {
        subscribe_router
            .subscribe_resource("memory://x", sub_target("b"), None)
            .await
    });
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }
    assert!(!b.is_finished(), "B must queue behind the in-flight drain");

    gate_x.open();
    refresh.await.unwrap();
    assert!(b.await.unwrap().is_ok(), "racing subscriber must get Ok");

    // The racing subscriber is correctly tracked on the old owner while the
    // published snapshot has no route for the URI.
    assert!(
        !router
            .cache
            .load()
            .resource_routes
            .contains_key("memory://x")
    );
    assert_eq!(
        router
            .resource_subscriptions
            .members_snapshot("memory://x")
            .unwrap(),
        HashSet::from([sub_target("b")])
    );
    assert_eq!(old_state.subscribe_count("memory://x"), 2);
    assert_eq!(old_state.unsubscribe_count("memory://x"), 1);

    (sm, router, old_state)
}

/// Prune-side race, downstream-unsubscribe ending: B's later unsubscribe,
/// with the route gone, drains via the recorded owner.
#[tokio::test]
async fn racing_subscriber_unsubscribes_cleanly_after_route_vanishes() {
    let (_sm, router, old_state) = setup_subscribe_racing_prune().await;

    router
        .unsubscribe_resource("memory://x", &sub_target("b"))
        .await
        .expect("unsubscribe of a tracked routeless entry must succeed");

    for _ in 0..50 {
        if router.resource_subscriptions.is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(router.resource_subscriptions.len(), 0);
    assert_eq!(
        old_state.unsubscribe_count("memory://x"),
        2,
        "the drain must unsubscribe the recorded old owner"
    );

    // With neither an entry nor a route left, it is an error.
    let err = router
        .unsubscribe_resource("memory://x", &sub_target("b"))
        .await
        .expect_err("no entry and no route must still be an error");
    assert!(err.message.contains("resource not found"));
}

/// Prune-side race, next-refresh ending: the following refresh pass
/// classifies the surviving routeless entry as a prune with no old server
/// id (upstream fallback `None`). The recorded owner must drain it, so an
/// upstream unsubscribe is sent.
#[tokio::test]
async fn next_refresh_prunes_routeless_entry_via_recorded_owner() {
    let (_sm, router, old_state) = setup_subscribe_racing_prune().await;

    router.refresh_tools().await;

    assert_eq!(router.resource_subscriptions.len(), 0);
    assert_eq!(
        old_state.unsubscribe_count("memory://x"),
        2,
        "the prune-with-no-route drain must unsubscribe the recorded old owner"
    );
}

/// Shared setup for the first-subscribe-during-refresh skew: routes are
/// flipping x old -> new in a refresh whose prune of y is parked on a gate
/// (holding the pass pre-publish). Returns with the refresh spawned and
/// parked inside the old server's `unsubscribe(y)` handler, after classify
/// ran — so an entry created for x from here on is invisible to the pass.
async fn setup_refresh_parked_pre_publish() -> (
    Arc<ServerManager>,
    Arc<ToolRouter>,
    Arc<SubscribableUpstreamState>,
    Arc<SubscribableUpstreamState>,
    Arc<TestGate>,
    tokio::task::JoinHandle<()>,
) {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));

    let old_state = SubscribableUpstreamState::new(&["memory://x", "memory://y"]);
    let new_state = SubscribableUpstreamState::new(&[]);
    sm.replace_server(
        "old",
        connect_subscribable_upstream("old", Arc::clone(&old_state)).await,
    )
    .await;
    sm.replace_server(
        "new",
        connect_subscribable_upstream("new", Arc::clone(&new_state)).await,
    )
    .await;

    router.refresh_tools().await;
    assert_eq!(
        router.cache.load().resource_routes.get("memory://x"),
        Some(&"old".to_string())
    );

    // Give the refresh a second URI to prune so the pass can be parked
    // pre-publish. No subscription for x exists yet.
    router
        .subscribe_resource("memory://y", sub_target("c"), None)
        .await
        .unwrap();

    // Flip the routes: x migrates old -> new, y vanishes (Prune).
    old_state.set_resources(&[]);
    new_state.set_resources(&["memory://x"]);
    let gate_y = old_state.close_unsubscribe_gate("memory://y");

    // Start the refresh; classify runs (seeing only y), then the prune(y)
    // drain parks inside the old server's unsubscribe handler.
    let entered_y = old_state.unsubscribe_entered.notified();
    let refresh_router = Arc::clone(&router);
    let refresh = tokio::spawn(async move { refresh_router.refresh_tools().await });
    entered_y.await;

    (sm, router, old_state, new_state, gate_y, refresh)
}

/// Owner/route drift: a FIRST subscriber for x
/// lands entirely inside the parked pass's pre-publish window, resolves
/// the OLD snapshot, and binds to the old owner. The pass classified
/// before the entry existed, so pure old-vs-new route diffing would
/// compare new==new forever after — and with refreshes being purely
/// event-driven, "the next refresh heals it" is a guarantee that may
/// never fire. The TRIGGERING pass's own post-publish sweep must heal the
/// skew before `refresh_tools` returns: rebound onto "new", old owner
/// unsubscribed, members (and their notification fan-out) intact, no
/// zero-member entry left anywhere. No second refresh is invoked.
#[tokio::test]
async fn first_subscribe_during_refresh_window_heals_in_same_refresh() {
    let (_sm, router, old_state, new_state, gate_y, refresh) =
        setup_refresh_parked_pre_publish().await;

    // First subscriber for x arrives inside the window and completes fully
    // pre-publish: it binds to the old owner (the still-published route).
    router
        .subscribe_resource("memory://x", sub_target("a"), None)
        .await
        .unwrap();
    assert_eq!(old_state.subscribe_count("memory://x"), 1);
    assert_eq!(new_state.subscribe_count("memory://x"), 0);

    // Drain the entry's post-confirm hook task against the still-published
    // OLD snapshot (owner == route, so it no-ops) before releasing the
    // pass, so the heal below is attributable to the pass's own sweep.
    for _ in 0..5 {
        tokio::task::yield_now().await;
    }

    gate_y.open();
    refresh.await.unwrap();

    // The pass classified before the entry existed, but its post-publish
    // sweep re-classified the recorded owner ("old") against the published
    // snapshot ("new") and healed the skew before refresh_tools returned.
    assert_eq!(
        router.cache.load().resource_routes.get("memory://x"),
        Some(&"new".to_string())
    );
    assert_eq!(
        new_state.subscribe_count("memory://x"),
        1,
        "the entry must be rebound onto the new owner"
    );
    assert_eq!(
        old_state.unsubscribe_count("memory://x"),
        1,
        "the old owner must end unsubscribed"
    );
    assert_eq!(old_state.subscribe_count("memory://x"), 1);
    assert_eq!(
        router
            .resource_subscriptions
            .members_snapshot("memory://x")
            .unwrap(),
        HashSet::from([sub_target("a")]),
        "members must survive the heal"
    );
    assert_eq!(
        router.resource_subscriptions.len(),
        1,
        "no zero-member entry may survive (y pruned, x healed)"
    );

    // Notification-relevant invariant: an upstream resources/updated for x
    // still fans out to the surviving member.
    let mut rx = router.subscribe_notifications();
    router.route_upstream_resource_updated(
        "new",
        ResourceUpdatedNotificationParam::new("memory://x"),
    );
    match rx.try_recv() {
        Ok(ProtocolNotification::ResourceUpdated { target, params }) => {
            assert_eq!(target, sub_target("a"));
            assert_eq!(params.uri, "memory://x");
        }
        other => panic!("expected ResourceUpdated for the healed member, got: {other:?}"),
    }
}

/// Post-subscribe self-check: the first subscriber for x
/// resolves the OLD snapshot pre-publish, but its upstream subscribe call
/// is still parked on the old server when the refresh publishes the new
/// snapshot (x -> "new"). When the call lands, the entry's owner is
/// confirmed as "old" while the current route says "new" — the running
/// pass never saw the entry, so nothing else reconciles it in this test.
/// `subscribe_resource`'s one-shot self-check must re-load the snapshot
/// and migrate the subscription to "new" before returning.
#[tokio::test]
async fn first_subscribe_straddling_publish_rebinds_via_self_check() {
    let (_sm, router, old_state, new_state, gate_y, refresh) =
        setup_refresh_parked_pre_publish().await;

    // The first subscriber's upstream subscribe(x) parks on the old server.
    let gate_sub_x = old_state.close_subscribe_gate("memory://x");
    let entered_sub_x = old_state.subscribe_entered.notified();
    let subscribe_router = Arc::clone(&router);
    let a = tokio::spawn(async move {
        subscribe_router
            .subscribe_resource("memory://x", sub_target("a"), None)
            .await
    });
    entered_sub_x.await;
    assert_eq!(old_state.subscribe_count("memory://x"), 1);

    // Publish happens while the subscribe is still in flight.
    gate_y.open();
    refresh.await.unwrap();
    assert_eq!(
        router.cache.load().resource_routes.get("memory://x"),
        Some(&"new".to_string())
    );
    assert!(!a.is_finished(), "subscribe must still be parked upstream");

    // The subscribe lands on "old" post-publish; the self-check must see
    // the moved route and rebind to "new" before returning Ok.
    gate_sub_x.open();
    a.await.unwrap().unwrap();

    assert_eq!(
        new_state.subscribe_count("memory://x"),
        1,
        "the self-check must resubscribe on the current owner"
    );
    assert_eq!(
        old_state.unsubscribe_count("memory://x"),
        1,
        "the old owner must end unsubscribed"
    );
    assert_eq!(old_state.subscribe_count("memory://x"), 1);
    assert_eq!(
        router
            .resource_subscriptions
            .members_snapshot("memory://x")
            .unwrap(),
        HashSet::from([sub_target("a")]),
        "members must survive the self-check rebind"
    );
    assert_eq!(router.resource_subscriptions.len(), 1);
    assert_eq!(new_state.unsubscribe_count("memory://x"), 0);
}

/// Routeless-entry-gains-route-elsewhere variant: the racing-subscriber
/// setup leaves an entry recorded on "old" with no route at all. When a
/// later refresh routes the URI to a DIFFERENT server ("c"), the recorded
/// owner must drive a rebind onto "c".
#[tokio::test]
async fn routeless_entry_gaining_route_elsewhere_is_rebound() {
    let (sm, router, old_state) = setup_subscribe_racing_prune().await;

    let c_state = SubscribableUpstreamState::new(&["memory://x"]);
    sm.replace_server(
        "c",
        connect_subscribable_upstream("c", Arc::clone(&c_state)).await,
    )
    .await;

    router.refresh_tools().await;

    assert_eq!(
        router.cache.load().resource_routes.get("memory://x"),
        Some(&"c".to_string())
    );
    assert_eq!(
        c_state.subscribe_count("memory://x"),
        1,
        "the routeless entry must be rebound onto the server now owning the route"
    );
    assert_eq!(
        old_state.unsubscribe_count("memory://x"),
        2,
        "the recorded old owner must be unsubscribed by the rebind"
    );
    assert_eq!(
        router
            .resource_subscriptions
            .members_snapshot("memory://x")
            .unwrap(),
        HashSet::from([sub_target("b")]),
        "members must survive the rebind"
    );
    assert_eq!(router.resource_subscriptions.len(), 1);
}

/// Shared setup for the post-confirm-hook and self-check heal tests: two
/// subscribable upstreams, routes published with x -> "old".
async fn setup_two_owner_router() -> (
    Arc<ServerManager>,
    Arc<ToolRouter>,
    Arc<SubscribableUpstreamState>,
    Arc<SubscribableUpstreamState>,
) {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));

    let old_state = SubscribableUpstreamState::new(&["memory://x"]);
    let new_state = SubscribableUpstreamState::new(&[]);
    sm.replace_server(
        "old",
        connect_subscribable_upstream("old", Arc::clone(&old_state)).await,
    )
    .await;
    sm.replace_server(
        "new",
        connect_subscribable_upstream("new", Arc::clone(&new_state)).await,
    )
    .await;

    router.refresh_tools().await;
    assert_eq!(
        router.cache.load().resource_routes.get("memory://x"),
        Some(&"old".to_string())
    );

    (sm, router, old_state, new_state)
}

/// Caller cancellation: the heal must not ride the caller's
/// cancellable request future. A subscribe whose upstream confirmation is
/// still parked when a refresh publish moves the URI — and whose
/// downstream caller is then aborted — has no self-check left to run. The
/// registry's post-confirm hook fires from the detached transition task
/// and must heal the skew anyway: new owner subscribed, old owner
/// unsubscribed, recorded owner updated to the published route.
#[tokio::test]
async fn caller_cancelled_subscribe_still_heals_via_post_confirm_hook() {
    let (_sm, router, old_state, new_state) = setup_two_owner_router().await;

    // The subscriber's upstream subscribe(x) parks on the old server.
    let gate_sub_x = old_state.close_subscribe_gate("memory://x");
    let entered_sub_x = old_state.subscribe_entered.notified();
    let subscribe_router = Arc::clone(&router);
    let a = tokio::spawn(async move {
        subscribe_router
            .subscribe_resource("memory://x", sub_target("a"), None)
            .await
    });
    entered_sub_x.await;
    assert_eq!(old_state.subscribe_count("memory://x"), 1);

    // A refresh publish lands mid-subscribe: x now routes to "new".
    publish_route_snapshot(&router, "memory://x", "new");

    // The downstream caller disconnects; its request future is dropped
    // before the transition confirms, so no post-subscribe self-check will
    // ever run for this call.
    a.abort();
    let _ = a.await;

    // The detached transition confirms against the stale owner. The
    // post-confirm hook must spawn the heal with no caller left alive.
    gate_sub_x.open();

    for _ in 0..500 {
        if new_state.subscribe_count("memory://x") == 1
            && old_state.unsubscribe_count("memory://x") == 1
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        new_state.subscribe_count("memory://x"),
        1,
        "the hook must resubscribe on the published owner"
    );
    assert_eq!(
        old_state.unsubscribe_count("memory://x"),
        1,
        "the stale owner must end unsubscribed"
    );
    assert_eq!(old_state.subscribe_count("memory://x"), 1);
    assert_eq!(new_state.unsubscribe_count("memory://x"), 0);
    assert_eq!(
        router.resource_subscriptions.owner_snapshot("memory://x"),
        Some(Some("new".to_string())),
        "recorded owner must be the published route"
    );
    assert_eq!(
        router
            .resource_subscriptions
            .members_snapshot("memory://x")
            .unwrap(),
        HashSet::from([sub_target("a")]),
        "the (disconnected but never unsubscribed) member survives the heal"
    );
}

/// A retry or second subscriber against an
/// already-skewed entry resolves the NEW route, so a self-check comparing
/// the caller-resolved server against the published route sees nothing
/// wrong. The self-check must compare the entry's RECORDED owner instead
/// and heal the skew before returning Ok.
#[tokio::test]
async fn retry_subscribe_heals_stale_recorded_owner() {
    let (_sm, router, old_state, new_state) = setup_two_owner_router().await;

    router
        .subscribe_resource("memory://x", sub_target("a"), None)
        .await
        .unwrap();
    assert_eq!(old_state.subscribe_count("memory://x"), 1);
    assert_eq!(
        router.resource_subscriptions.owner_snapshot("memory://x"),
        Some(Some("old".to_string()))
    );

    // A refresh publish moved x to "new" while nothing reconciled the
    // entry (simulated skew: recorded owner "old", published route "new").
    publish_route_snapshot(&router, "memory://x", "new");

    // A second subscriber piggybacks on the Active entry (no upstream
    // transition, so no post-confirm hook fires). Its self-check must
    // detect owner != route via the RECORDED owner and heal before Ok.
    router
        .subscribe_resource("memory://x", sub_target("b"), None)
        .await
        .expect("retry against a skewed entry must succeed after healing");

    assert_eq!(
        new_state.subscribe_count("memory://x"),
        1,
        "the heal must resubscribe on the published owner"
    );
    assert_eq!(
        old_state.unsubscribe_count("memory://x"),
        1,
        "the stale owner must end unsubscribed"
    );
    assert_eq!(old_state.subscribe_count("memory://x"), 1);
    assert_eq!(
        router.resource_subscriptions.owner_snapshot("memory://x"),
        Some(Some("new".to_string()))
    );
    assert_eq!(
        router
            .resource_subscriptions
            .members_snapshot("memory://x")
            .unwrap(),
        HashSet::from([sub_target("a"), sub_target("b")]),
        "both members must survive the heal"
    );
}

/// A failed migration is not a silent success: the self-check heal
/// unsubscribes the stale owner and, when the new owner's subscribe fails,
/// the transition prunes the entry, leaving no live subscription anywhere.
/// The caller must get an error, and a fresh subscribe afterwards must
/// succeed cleanly against the new owner.
#[tokio::test]
async fn failed_heal_migration_propagates_error_to_subscriber() {
    let (_sm, router, old_state, new_state) = setup_two_owner_router().await;

    router
        .subscribe_resource("memory://x", sub_target("a"), None)
        .await
        .unwrap();

    // Skew the entry (recorded owner "old", published route "new") and
    // make the new owner reject the migration's subscribe.
    publish_route_snapshot(&router, "memory://x", "new");
    new_state.fail_subscribe("memory://x");

    let err = router
        .subscribe_resource("memory://x", sub_target("b"), None)
        .await
        .expect_err("a failed migration must not be reported as success");
    assert!(
        err.message.contains("retry subscribe"),
        "error must tell the client to retry, got: {}",
        err.message
    );
    assert_eq!(old_state.unsubscribe_count("memory://x"), 1);
    assert_eq!(
        new_state.subscribe_count("memory://x"),
        1,
        "the failed migration attempt was made"
    );
    assert!(
        !router.resource_subscriptions.has_entry("memory://x"),
        "the failed migration must prune the entry"
    );

    // A retry after the failure heals cleanly against the current owner.
    new_state.clear_subscribe_failure("memory://x");
    router
        .subscribe_resource("memory://x", sub_target("b"), None)
        .await
        .expect("a fresh subscribe after the failed migration must succeed");
    assert_eq!(new_state.subscribe_count("memory://x"), 2);
    assert_eq!(
        router.resource_subscriptions.owner_snapshot("memory://x"),
        Some(Some("new".to_string()))
    );
    assert_eq!(
        router
            .resource_subscriptions
            .members_snapshot("memory://x")
            .unwrap(),
        HashSet::from([sub_target("b")])
    );
}

#[test]
fn dropping_router_releases_subscription_registry() {
    let server_manager = Arc::new(ServerManager::new());
    let router = ToolRouter::new(server_manager, RouterConfig::default());
    let registry = Arc::downgrade(&router.resource_subscriptions);

    drop(router);

    assert!(
        registry.upgrade().is_none(),
        "the registry-owned post-confirm hook must not retain the registry itself"
    );
}

// ── Per-client blocks ───────────────────────────────────────────────────────

fn plain_tool(name: &'static str) -> Tool {
    Tool::new(
        Cow::Borrowed(name),
        Cow::Borrowed("fixture tool"),
        Arc::new(serde_json::Map::new()),
    )
}

/// Three tools on two servers. `cursor` is kept from the whole `git` server;
/// `pi` is kept from every Slack tool by pattern.
fn router_with_client_blocks(config: RouterConfig) -> ToolRouter {
    let router = ToolRouter::new(Arc::new(ServerManager::new()), config);
    store_plain_tools_snapshot(
        &router,
        vec![
            plain_tool("git__commit"),
            plain_tool("git__push"),
            plain_tool("slack__post"),
        ],
    );
    let mut clients = std::collections::BTreeMap::new();
    clients.insert(
        "cursor".to_string(),
        crate::config::ClientSettings {
            blocked_servers: vec!["git".to_string()],
            ..Default::default()
        },
    );
    clients.insert(
        "pi".to_string(),
        crate::config::ClientSettings {
            blocked_tools: vec!["Slack__*".into()],
            ..Default::default()
        },
    );
    router.set_client_access(&clients);
    router
}

fn context_for(client_key: Option<&str>) -> DownstreamCallContext {
    DownstreamCallContext::ipc("client-a", RequestId::Number(1), ClientType::Unknown, None)
        .with_client_key(client_key)
}

fn tool_names(tools: &[Tool]) -> Vec<String> {
    let mut names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
    names.sort();
    names
}

fn result_text(result: &CallToolResult) -> String {
    serde_json::to_string(result).expect("serialize tool result")
}

#[test]
fn a_client_with_an_allow_list_gets_only_what_is_on_it() {
    let config = RouterConfig {
        tool_filter_enabled: false,
        ..Default::default()
    };
    let router = router_with_client_blocks(config);
    let allowed_tool = |server: &str, tool: &str| crate::config::AllowedTool {
        server: server.to_string(),
        tool: tool.to_string(),
    };
    let mut clients = std::collections::BTreeMap::new();
    clients.insert(
        "radar".to_string(),
        crate::config::ClientSettings {
            allowed_servers: vec!["slack".to_string()],
            ..Default::default()
        },
    );
    clients.insert(
        "bot".to_string(),
        crate::config::ClientSettings {
            allowed_tools: vec![allowed_tool("git", "commit")],
            ..Default::default()
        },
    );
    // A block takes away what the list lets in.
    clients.insert(
        "both".to_string(),
        crate::config::ClientSettings {
            allowed_servers: vec!["git".to_string()],
            blocked_tools: vec!["git__push".into()],
            ..Default::default()
        },
    );
    router.set_client_access(&clients);
    let listed = |client_key: &str| {
        tool_names(&router.list_tools_for_client_session(
            ClientType::ClaudeCode,
            None,
            Some(client_key),
        ))
    };

    assert_eq!(listed("radar"), ["slack__post"]);
    assert_eq!(listed("bot"), ["git__commit"]);
    assert_eq!(listed("both"), ["git__commit"]);
    assert_eq!(listed("other"), ["git__commit", "git__push", "slack__post"]);

    assert!(router.client_may_use_server(Some("radar"), "slack"));
    assert!(!router.client_may_use_server(Some("radar"), "git"));
    // A server added later is not on the list.
    assert!(!router.client_may_use_server(Some("radar"), "notion"));
    assert!(router.client_is_kept_from_a_server(Some("radar")));

    // Single tools of a server are those tools, not its resources or
    // prompts.
    assert!(router.client_may_use_server(Some("bot"), "git"));
    assert!(!router.client_may_use_all_of_server(Some("bot"), "git"));
    assert!(router.client_may_use_all_of_server(Some("radar"), "slack"));
    assert!(router.client_may_use_all_of_server(Some("other"), "git"));

    // A result is read by the same rule, and one whose tool was not
    // recorded is not on a list of single tools.
    assert!(router.client_may_read_result_of(Some("bot"), Some("git"), Some("commit"), "x"));
    assert!(!router.client_may_read_result_of(Some("bot"), Some("git"), Some("push"), "x"));
    assert!(!router.client_may_read_result_of(Some("bot"), Some("git"), None, "x"));
    assert!(!router.client_may_read_result_of(Some("bot"), None, None, "x"));
    assert!(router.client_may_read_result_of(Some("radar"), Some("slack"), None, "x"));
}

#[test]
fn a_blocked_client_is_not_listed_what_it_is_kept_from() {
    let config = RouterConfig {
        tool_filter_enabled: false,
        ..Default::default()
    };
    let router = router_with_client_blocks(config);
    let listed = |client_key: Option<&str>| {
        tool_names(&router.list_tools_for_client_session(ClientType::ClaudeCode, None, client_key))
    };

    assert_eq!(listed(Some("cursor")), ["slack__post"]);
    assert_eq!(listed(Some("pi")), ["git__commit", "git__push"]);
    // No entry, and no key at all, both get everything.
    for unblocked in [Some("claude-code"), None] {
        assert_eq!(
            listed(unblocked),
            ["git__commit", "git__push", "slack__post"]
        );
    }

    let page = router
        .list_tools_page_for_client_session(ClientType::ClaudeCode, None, Some("cursor"), None)
        .unwrap();
    assert_eq!(tool_names(&page.tools), ["slack__post"]);

    let sees_commit = |client_key| {
        router
            .list_tools_for_client_session(ClientType::ClaudeCode, None, Some(client_key))
            .iter()
            .any(|tool| tool.name == "git__commit")
    };
    assert!(!sees_commit("cursor"));
    assert!(sees_commit("pi"));
}

#[tokio::test]
async fn a_tool_off_an_allow_list_answers_a_call_as_a_tool_that_does_not_exist() {
    let config = RouterConfig {
        tool_filter_enabled: false,
        ..Default::default()
    };
    let router = Arc::new(router_with_client_blocks(config));
    let mut clients = std::collections::BTreeMap::new();
    clients.insert(
        "bot".to_string(),
        crate::config::ClientSettings {
            allowed_tools: vec![crate::config::AllowedTool {
                server: "git".to_string(),
                tool: "commit".to_string(),
            }],
            ..Default::default()
        },
    );
    router.set_client_access(&clients);
    let call = |tool: &'static str, client_key: Option<&'static str>| {
        let router = Arc::clone(&router);
        async move {
            router
                .call_tool_with_context(tool, None, None, Some(context_for(client_key)))
                .await
                .expect_err("no upstream is connected, so every call fails")
                .to_string()
        }
    };

    let missing = call("git__nope", Some("bot")).await;
    for off_list in ["git__push", "GIT__Push", "slack__post"] {
        assert_eq!(
            call(off_list, Some("bot")).await,
            missing.replace("git__nope", off_list),
            "{off_list} is off the list, so calling it must look like an unknown tool"
        );
    }
    assert_ne!(
        call("git__commit", Some("bot")).await,
        missing.replace("git__nope", "git__commit"),
        "the listed tool gets past the list and fails further on"
    );
}

#[tokio::test]
async fn a_blocked_tool_answers_a_call_as_a_tool_that_does_not_exist() {
    let config = RouterConfig {
        tool_filter_enabled: false,
        ..Default::default()
    };
    let router = Arc::new(router_with_client_blocks(config));
    let call = |tool: &'static str, client_key: Option<&'static str>| {
        let router = Arc::clone(&router);
        async move {
            router
                .call_tool_with_context(tool, None, None, Some(context_for(client_key)))
                .await
                .expect_err("no upstream is connected, so every call fails")
                .to_string()
        }
    };

    let missing = call("git__nope", Some("cursor")).await;
    // The casing a model drifts into resolves to the same route, so it is
    // blocked the same way.
    for blocked in ["git__commit", "GIT__Commit"] {
        assert_eq!(
            call(blocked, Some("cursor")).await,
            missing.replace("git__nope", blocked),
            "a blocked call must be indistinguishable from an unknown tool"
        );
    }
    assert_eq!(
        call("slack__post", Some("pi")).await,
        missing.replace("git__nope", "slack__post")
    );

    // The same tools get past the block for a client that is not kept from
    // them: the call fails further on, for want of an upstream.
    assert_ne!(
        call("git__commit", Some("pi")).await,
        missing.replace("git__nope", "git__commit")
    );
    assert_ne!(
        call("slack__post", Some("cursor")).await,
        missing.replace("git__nope", "slack__post")
    );

    let context = context_for(Some("cursor"));
    assert!(
        router
            .ensure_tool_round_supported("git__commit", &context, false, false)
            .is_err()
    );

    let task = router
        .enqueue_tool_task(
            "git__commit",
            None,
            None,
            TaskOwner::new(Arc::<str>::from("stdio:client-a")),
            None,
            Some(context_for(Some("cursor"))),
        )
        .await
        .expect_err("a task-wrapped call is a call");
    assert_eq!(
        task.to_string(),
        missing.replace("git__nope", "git__commit")
    );
}

#[tokio::test]
async fn the_meta_tools_do_not_reach_around_a_block() {
    let config = RouterConfig {
        meta_tool_mode: true,
        ..Default::default()
    };
    let router = router_with_client_blocks(config);
    let cursor = context_for(Some("cursor"));
    let pi = context_for(Some("pi"));

    let search = |context: &DownstreamCallContext, query: &str| {
        let mut args = serde_json::Map::new();
        args.insert("query".to_string(), serde_json::json!(query));
        result_text(
            &router
                .handle_search_tools(Some(args), Some(context))
                .expect("search"),
        )
    };
    assert!(!search(&cursor, "commit").contains("git__commit"));
    assert!(search(&pi, "commit").contains("git__commit"));
    assert!(!search(&pi, "post").contains("slack__post"));

    let listed = |context: &DownstreamCallContext| {
        result_text(
            &router
                .handle_list_tools(None, Some(context))
                .expect("list tools"),
        )
    };
    assert!(!listed(&cursor).contains("git__"));
    assert!(listed(&cursor).contains("slack__post"));
    assert!(!listed(&pi).contains("slack__"));

    let mut args = serde_json::Map::new();
    args.insert("tool_name".to_string(), serde_json::json!("git__commit"));
    let invoke = |context: DownstreamCallContext| {
        let args = args.clone();
        let router = &router;
        async move {
            router
                .call_tool_with_context("plug__invoke_tool", Some(args), None, Some(context))
                .await
                .expect_err("no upstream is connected")
                .to_string()
        }
    };
    let blocked = invoke(cursor.clone()).await;
    let allowed = invoke(pi.clone()).await;
    assert!(blocked.contains("git__commit"), "{blocked}");
    assert_ne!(
        blocked, allowed,
        "the wrapper must not carry a blocked call"
    );

    // A meta tool is a tool: its name can be blocked like any other.
    let mut clients = std::collections::BTreeMap::new();
    clients.insert(
        "cursor".to_string(),
        crate::config::ClientSettings {
            blocked_tools: vec!["plug__invoke_tool".into()],
            ..Default::default()
        },
    );
    router.set_client_access(&clients);
    let names = tool_names(&router.list_tools_for_client_session(
        ClientType::Unknown,
        None,
        Some("cursor"),
    ));
    assert!(
        !names.contains(&"plug__invoke_tool".to_string()),
        "{names:?}"
    );
    assert!(
        names.contains(&"plug__search_tools".to_string()),
        "{names:?}"
    );
}

#[test]
fn an_allow_list_leaves_a_client_the_tool_it_searches_with() {
    let config = RouterConfig {
        meta_tool_mode: true,
        ..Default::default()
    };
    let router = router_with_client_blocks(config);
    let mut clients = std::collections::BTreeMap::new();
    clients.insert(
        "radar".to_string(),
        crate::config::ClientSettings {
            allowed_servers: vec!["slack".to_string()],
            ..Default::default()
        },
    );
    router.set_client_access(&clients);

    let names =
        tool_names(&router.list_tools_for_client_session(ClientType::Unknown, None, Some("radar")));
    assert!(
        names.contains(&"plug__search_tools".to_string()),
        "{names:?}"
    );
    assert!(router.client_may_use_tool(Some("radar"), "plug__search_tools"));
    // What it finds is still only what is on the list.
    assert!(!router.client_may_use_tool(Some("radar"), "git__commit"));
}

#[test]
fn clients_hear_about_a_block_changing_and_about_nothing_else() {
    let router = ToolRouter::new(Arc::new(ServerManager::new()), RouterConfig::default());
    let mut notifications = router.subscribe_notifications();
    let mut clients = std::collections::BTreeMap::new();

    // A rename is not a change in what anyone can reach.
    clients.insert(
        "cursor".to_string(),
        crate::config::ClientSettings {
            name: Some("Work Cursor".to_string()),
            ..Default::default()
        },
    );
    router.set_client_access(&clients);
    assert!(notifications.try_recv().is_err());

    // A tool block changes the tool list and nothing else.
    clients.get_mut("cursor").unwrap().blocked_tools = vec!["git__push".into()];
    router.set_client_access(&clients);
    assert_eq!(
        notifications.try_recv().expect("tool block added"),
        ProtocolNotification::ToolListChanged
    );
    assert!(notifications.try_recv().is_err());

    // A server block also moves that server's resources and prompts.
    let mut whole_server_change = |clients: &std::collections::BTreeMap<_, _>, what: &str| {
        router.set_client_access(clients);
        for expected in [
            ProtocolNotification::ToolListChanged,
            ProtocolNotification::ResourceListChanged,
            ProtocolNotification::PromptListChanged,
        ] {
            assert_eq!(notifications.try_recv().expect(what), expected);
        }
        router.set_client_access(clients);
        assert!(notifications.try_recv().is_err(), "same blocks, no news");
    };
    clients.get_mut("cursor").unwrap().blocked_servers = vec!["git".to_string()];
    whole_server_change(&clients, "server block added");
    clients.clear();
    whole_server_change(&clients, "blocks removed");
    assert!(router.client_may_use_tool(Some("cursor"), "git__commit"));
}

#[test]
fn a_block_on_a_tool_covers_a_watch_of_it_and_survives_a_rename() {
    let router = router_with_git_commit_tool();
    let blocked = |tools: &[&str]| {
        let mut clients = std::collections::BTreeMap::new();
        clients.insert(
            "oauth:watcher".to_string(),
            crate::config::ClientSettings {
                blocked_tools: tools.iter().map(|tool| (*tool).into()).collect(),
                ..Default::default()
            },
        );
        router.set_client_access(&clients);
    };
    let key = Some("oauth:watcher");

    assert!(router.client_may_watch(key, "git", "commit"));
    // An event carries the tool's result, so a block on the tool covers it.
    blocked(&["git__commit"]);
    assert!(!router.client_may_watch(key, "git", "commit"));
    assert!(router.client_may_watch(None, "git", "commit"), "Plug's own");

    // The name the tool has once a second server shares its prefix, and the
    // name it goes back to: a block under either holds under both.
    blocked(&["gitGit__commit"]);
    assert!(!router.client_may_use_tool(key, "git__commit"));
    assert!(!router.client_may_watch(key, "git", "commit"));
    blocked(&["other__commit"]);
    assert!(router.client_may_use_tool(key, "git__commit"));

    // A result too large to send is kept as an artifact; the block on the
    // tool covers that too.
    blocked(&["git__commit"]);
    let store = &router.artifact_store;
    store.insert_for_test("kept", Some(("git", "commit")), "git__commit");
    // A result of a tool that is no longer listed, by any name.
    store.insert_for_test("gone", Some(("git", "retired")), "git__retired");
    store.insert_for_test("unknown", None, "task_result:1");
    let read = |id: &str, key| {
        let uri = format!("plug://artifact/{id}/manifest");
        futures::executor::block_on(router.read_resource(&uri, key)).is_ok()
    };
    assert!(!read("kept", key));
    assert!(read("kept", Some("oauth:someone-else")));
    assert!(read("kept", None));
    assert!(read("gone", key), "only git__commit is blocked");
    // Where a result came from is not known, so a client with any block
    // does not get it.
    assert!(!read("unknown", key));
    assert!(read("unknown", Some("oauth:someone-else")));

    // A tool block alone keeps the client from no server.
    assert!(!router.client_is_kept_from_a_server(key));
    let mut clients = std::collections::BTreeMap::new();
    clients.insert(
        "oauth:watcher".to_string(),
        crate::config::ClientSettings {
            blocked_servers: vec!["git".to_string()],
            ..Default::default()
        },
    );
    router.set_client_access(&clients);
    assert!(router.client_is_kept_from_a_server(key));
    // Kept from the server, so from every result it ever produced.
    assert!(!read("kept", key));
    assert!(!read("gone", key));

    // Stored by server and tool, a block does not go by the listed name at
    // all: it holds for a result kept while the tool had another name, and
    // for one kept before the tool was recorded with it.
    let by_server = |tool: &str| {
        let mut clients = std::collections::BTreeMap::new();
        clients.insert(
            "oauth:watcher".to_string(),
            crate::config::ClientSettings {
                blocked_tools: vec![crate::config::ToolBlock::Of {
                    server: "git".to_string(),
                    tool: tool.to_string(),
                }],
                ..Default::default()
            },
        );
        router.set_client_access(&clients);
    };
    by_server("commit");
    assert!(!router.client_may_use_tool(key, "git__commit"));
    assert!(!router.client_may_watch(key, "git", "commit"));
    store.insert_for_test("renamed", Some(("git", "commit")), "git__save");
    store.insert_for_test("old", Some(("git", "")), "git__anything");
    assert!(!read("kept", key));
    assert!(!read("renamed", key), "the same tool under an old name");
    assert!(read("gone", key), "another tool of the server");
    assert!(!read("old", key), "which tool is not known");
    by_server("COM*");
    assert!(!router.client_may_use_tool(key, "git__commit"), "a pattern");
    by_server("push");
    assert!(router.client_may_use_tool(key, "git__commit"));
    assert!(read("renamed", key));
    assert_eq!(
        router.tool_behind("GIT__commit"),
        Some(("git".to_string(), "commit".to_string()))
    );
    assert_eq!(router.tool_behind("git__nothing"), None);
    // An MCP App calls a tool by its server's own name.
    assert_eq!(
        router.tool_behind("commit"),
        Some(("git".to_string(), "commit".to_string()))
    );
    assert_eq!(router.server_for_tool("commit").as_deref(), Some("git"));
    assert_eq!(
        router.listed_name("git", "commit").as_deref(),
        Some("git__commit")
    );

    // A rule by listed name holds for the server's own name for a tool too,
    // so renaming the tool does not take it out from under the rule.
    blocked(&["git__com*"]);
    assert!(!read("renamed", key));
    assert!(!router.client_is_kept_from_a_server(None));
}

#[test]
fn applying_settings_says_when_the_catalog_must_be_rebuilt() {
    let router = ToolRouter::new(Arc::new(ServerManager::new()), RouterConfig::default());
    let mut config = crate::config::Config::default();
    assert!(!router.apply_config(&config));

    config.disabled_tools = vec!["Git__*".to_string()];
    assert!(router.apply_config(&config));
    assert!(!router.apply_config(&config), "nothing changed");
    config.disabled_tools = vec!["git__*".to_string()];
    assert!(
        !router.apply_config(&config),
        "patterns match ignoring case"
    );
}

/// Two servers, each with a resource, a resource template, and a prompt.
/// `cursor` is kept from `git`.
fn router_with_blocked_resources_and_prompts() -> Arc<ToolRouter> {
    let router = ToolRouter::new(Arc::new(ServerManager::new()), RouterConfig::default());
    router.replace_snapshot(RouterSnapshot {
        resources_all: Arc::new(vec![
            Resource::new("git://log", "git__log"),
            Resource::new("slack://inbox", "slack__inbox"),
        ]),
        resource_templates_all: Arc::new(vec![
            ResourceTemplate::new("git://commit/{id}", "git__commit"),
            ResourceTemplate::new("slack://channel/{id}", "slack__channel"),
        ]),
        prompts_all: Arc::new(vec![
            Prompt::new("git__review", Some("Review a change"), None),
            Prompt::new("slack__digest", Some("Digest a channel"), None),
        ]),
        resource_routes: HashMap::from([
            ("git://log".to_string(), "git".to_string()),
            ("git://commit/{id}".to_string(), "git".to_string()),
            ("slack://inbox".to_string(), "slack".to_string()),
            ("slack://channel/{id}".to_string(), "slack".to_string()),
        ]),
        prompt_routes: HashMap::from([
            (
                "git__review".to_string(),
                ("git".to_string(), "review".to_string()),
            ),
            (
                "slack__digest".to_string(),
                ("slack".to_string(), "digest".to_string()),
            ),
        ]),
        ..Default::default()
    });
    let mut clients = std::collections::BTreeMap::new();
    clients.insert(
        "cursor".to_string(),
        crate::config::ClientSettings {
            blocked_servers: vec!["git".to_string()],
            ..Default::default()
        },
    );
    router.set_client_access(&clients);
    Arc::new(router)
}

#[test]
fn a_blocked_client_is_not_listed_the_resources_and_prompts_of_that_server() {
    let router = router_with_blocked_resources_and_prompts();

    let blocked = Some("cursor");
    let resources = router.list_resources_page(None, blocked).unwrap().resources;
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0].uri, "slack://inbox");
    let templates = router
        .list_resource_templates_page(None, blocked)
        .unwrap()
        .resource_templates;
    assert_eq!(templates.len(), 1);
    assert_eq!(templates[0].uri_template, "slack://channel/{id}");
    let prompts = router.list_prompts_page(None, blocked).unwrap().prompts;
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].name, "slack__digest");

    // No entry, and no key at all, both get everything.
    for unblocked in [Some("claude-code"), None] {
        assert_eq!(
            router
                .list_resources_page(None, unblocked)
                .unwrap()
                .resources
                .len(),
            2
        );
        assert_eq!(
            router
                .list_resource_templates_page(None, unblocked)
                .unwrap()
                .resource_templates
                .len(),
            2
        );
        assert_eq!(
            router
                .list_prompts_page(None, unblocked)
                .unwrap()
                .prompts
                .len(),
            2
        );
    }
}

#[tokio::test]
async fn a_blocked_resource_or_prompt_answers_as_one_that_does_not_exist() {
    let router = router_with_blocked_resources_and_prompts();
    let blocked = Some("cursor");
    let complete = |reference: Reference| {
        CompleteRequestParams::new(reference, ArgumentInfo::new("arg", "par"))
    };

    // An exact resource, and one a template expands to.
    for (uri, missing) in [
        ("git://log", "git://nope"),
        ("git://commit/abc", "nope://commit/abc"),
    ] {
        let unknown = router
            .read_resource(missing, blocked)
            .await
            .expect_err("no such resource")
            .to_string();
        let kept = router
            .read_resource(uri, blocked)
            .await
            .expect_err("kept from the server")
            .to_string();
        assert_eq!(kept, unknown.replace(missing, uri));
        // Anyone else gets as far as the server, which is not connected here.
        let allowed = router
            .read_resource(uri, None)
            .await
            .expect_err("no upstream is connected")
            .to_string();
        assert_ne!(allowed, kept);

        let kept = router
            .complete_request(complete(Reference::for_resource(uri)), blocked)
            .await
            .expect_err("kept from the server")
            .to_string();
        assert_eq!(kept, unknown.replace(missing, uri));
    }

    let unknown = router
        .get_prompt("git__nope", None, blocked)
        .await
        .expect_err("no such prompt")
        .to_string();
    let kept = router
        .get_prompt("git__review", None, blocked)
        .await
        .expect_err("kept from the server")
        .to_string();
    assert_eq!(kept, unknown.replace("git__nope", "git__review"));
    let kept = router
        .complete_request(complete(Reference::for_prompt("git__review")), blocked)
        .await
        .expect_err("kept from the server")
        .to_string();
    assert_eq!(kept, unknown.replace("git__nope", "git__review"));
    assert_ne!(
        router
            .get_prompt("git__review", None, None)
            .await
            .expect_err("no upstream is connected")
            .to_string(),
        kept
    );

    let unknown = router
        .subscribe_resource("git://nope", sub_target("a"), blocked)
        .await
        .expect_err("no such resource")
        .to_string();
    let kept = router
        .subscribe_resource("git://log", sub_target("a"), blocked)
        .await
        .expect_err("kept from the server")
        .to_string();
    assert_eq!(kept, unknown.replace("git://nope", "git://log"));
    assert_eq!(router.active_subscription_count(), 0);
}

#[test]
fn a_client_kept_from_a_server_stops_hearing_its_resource_updates() {
    let router = router_with_blocked_resources_and_prompts();
    let cursor = NotificationTarget::Ipc {
        client_id: Arc::from("cursor-session"),
    };
    let zed = NotificationTarget::Ipc {
        client_id: Arc::from("zed-session"),
    };
    // Both subscribed before `cursor` was kept from `git`.
    for (target, key) in [(&cursor, "cursor"), (&zed, "zed")] {
        router.resource_subscriptions.insert_active_for_test(
            "git://log",
            Some("git"),
            target.clone(),
        );
        router
            .subscriber_client_keys
            .insert(target.clone(), key.to_string());
    }
    let mut notifications = router.subscribe_notifications();
    let mut heard = |router: &ToolRouter| {
        router.route_upstream_resource_updated(
            "git",
            ResourceUpdatedNotificationParam::new("git://log"),
        );
        let mut targets = Vec::new();
        while let Ok(notification) = notifications.try_recv() {
            if let ProtocolNotification::ResourceUpdated { target, .. } = notification {
                targets.push(target);
            }
        }
        targets
    };

    assert_eq!(heard(&router), vec![zed.clone()]);

    // Lifting the block brings the updates back without a new subscribe.
    router.set_client_access(&std::collections::BTreeMap::new());
    let both = heard(&router);
    assert_eq!(both.len(), 2);
    assert!(both.contains(&cursor) && both.contains(&zed));
}

#[test]
fn a_server_cannot_say_another_servers_resource_changed() {
    use crate::server::UpstreamEvents as _;
    let router = router_with_blocked_resources_and_prompts();
    let zed = NotificationTarget::Ipc {
        client_id: Arc::from("zed-session"),
    };
    // One entry the subscribe recorded an owner for, one known only by route.
    router
        .resource_subscriptions
        .insert_active_for_test("git://log", Some("git"), zed.clone());
    router
        .resource_subscriptions
        .insert_active_for_test("git://commit/1", None, zed.clone());
    router
        .subscriber_client_keys
        .insert(zed.clone(), "zed".to_string());
    let mut notifications = router.subscribe_notifications();
    let mut heard = |server: &str, uri: &str| {
        router.resource_updated(server, ResourceUpdatedNotificationParam::new(uri));
        let mut uris = Vec::new();
        while let Ok(notification) = notifications.try_recv() {
            if let ProtocolNotification::ResourceUpdated { params, .. } = notification {
                uris.push(params.uri);
            }
        }
        uris
    };

    assert!(heard("other", "git://log").is_empty());
    assert!(heard("other", "git://commit/1").is_empty());
    assert_eq!(heard("git", "git://log"), vec!["git://log".to_string()]);
    assert_eq!(
        heard("git", "git://commit/1"),
        vec!["git://commit/1".to_string()]
    );
}

/// An upstream that takes requests and never answers them.
struct SilentUpstreamHandler;

impl ServerHandler for SilentUpstreamHandler {
    fn call_tool(
        &self,
        _request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CallToolResponse, McpError>> + Send + '_ {
        std::future::pending()
    }

    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::default())
    }

    fn complete(
        &self,
        _request: CompleteRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<CompleteResult, McpError>> + Send + '_ {
        std::future::pending()
    }

    fn set_level(
        &self,
        _request: SetLevelRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + Send + '_ {
        std::future::pending()
    }

    fn subscribe(
        &self,
        _request: SubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + Send + '_ {
        std::future::pending()
    }

    fn unsubscribe(
        &self,
        _request: UnsubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<(), McpError>> + Send + '_ {
        std::future::pending()
    }
}

async fn connect_silent_upstream(name: &str) -> UpstreamServer {
    let (server_transport, client_transport) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let server = SilentUpstreamHandler
            .serve(server_transport)
            .await
            .expect("start silent upstream test server");
        let _ = server.waiting().await;
    });
    let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
    let handler = Arc::new(UpstreamClientHandler::new_for_tests(
        Arc::from(name.to_string()),
        Arc::clone(&tools),
        crate::server::no_events(),
    ));
    let client = handler
        .serve(client_transport)
        .await
        .expect("connect silent upstream test client");
    let mut capabilities = ServerCapabilities::default();
    capabilities.logging = Some(serde_json::Map::new());
    let mut resources = rmcp::model::ResourcesCapability::default();
    resources.subscribe = Some(true);
    capabilities.resources = Some(resources);
    UpstreamServer {
        capabilities,
        ..UpstreamServer::for_tests(name.to_string(), client, tools)
    }
}

#[tokio::test(start_paused = true)]
async fn waiting_for_capacity_spends_the_same_deadline_as_the_reply() {
    let sm = Arc::new(ServerManager::new());
    let router = Arc::new(ToolRouter::new(sm.clone(), RouterConfig::default()));
    sm.replace_server("silent", connect_silent_upstream("silent").await)
        .await;
    publish_tool_route_snapshot(&router, "Silent__tool", "silent");
    let slots = sm.call_slots("silent").unwrap();
    let held = slots
        .acquire_many(slots.available_permits() as u32)
        .await
        .unwrap();
    let started = tokio::time::Instant::now();
    let context =
        DownstreamCallContext::ipc("waiting", RequestId::Number(10), ClientType::Unknown, None);
    let call = router.call_tool_with_context("Silent__tool", None, None, Some(context));
    tokio::pin!(call);
    assert!(futures::poll!(&mut call).is_pending());
    tokio::time::advance(Duration::from_secs(20)).await;
    drop(held);
    let error = call.await.unwrap_err();
    assert!(error.message.contains("timed out"), "{error:?}");
    assert_eq!(started.elapsed(), Duration::from_secs(30));
    assert_eq!(router.active_call_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn requests_to_an_upstream_that_never_answers_end_at_its_call_timeout() {
    let sm = Arc::new(ServerManager::new());
    let router = ToolRouter::new(Arc::clone(&sm), RouterConfig::default());
    sm.replace_server("silent", connect_silent_upstream("silent").await)
        .await;
    let mut snapshot = (*router.cache.load_full()).clone();
    snapshot.prompt_routes.insert(
        "silent__greet".to_string(),
        ("silent".to_string(), "greet".to_string()),
    );
    router.cache.store(Arc::new(snapshot));
    let call_timeout = Duration::from_secs(30);

    let started = tokio::time::Instant::now();
    let error = router
        .complete_request(
            CompleteRequestParams::new(
                Reference::for_prompt("silent__greet"),
                ArgumentInfo::new("name", "a"),
            ),
            None,
        )
        .await
        .expect_err("a completion nobody answers fails");
    assert!(error.message.contains("timed out"), "{error:?}");
    assert_eq!(started.elapsed(), call_timeout);

    let started = tokio::time::Instant::now();
    router.forward_set_level_to_upstreams().await;
    assert_eq!(started.elapsed(), call_timeout);

    use subscriptions::UpstreamResourceOps as _;
    let upstream = sm.get_upstream("silent").expect("silent upstream");
    for answer in [
        upstream.subscribe_resource("file:///notes").await,
        upstream.unsubscribe_resource("file:///notes").await,
    ] {
        let error = answer.expect_err("a subscription change nobody answers fails");
        assert!(error.message.contains("timed out"), "{error:?}");
    }
}

#[test]
fn malformed_upstream_results_do_not_echo_payloads() {
    let source = serde_json::from_str::<u64>(r#""private fixture content""#).unwrap_err();
    let error = map_service_error(rmcp::service::ServiceError::ResponseDecode {
        method: "tools/call",
        path: "content".into(),
        source,
    });
    assert_eq!(error.message, "invalid upstream tools/call result");
}

#[test]
fn grouped_search_applies_each_clients_rules_before_ranking() {
    let router = router_with_client_blocks(RouterConfig::default());
    let args = serde_json::json!({"query":"git","additional_queries":["slack"],"limit":1});
    for (client, expected) in [("cursor", "slack__post"), ("pi", "git__commit")] {
        let ctx = context_for(Some(client));
        let result = router
            .handle_search_tools(args.as_object().cloned(), Some(&ctx))
            .unwrap();
        let data: serde_json::Value =
            serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap();
        assert_eq!(data["matches"][0]["name"], expected);
        assert_eq!(data["tools"][0]["name"], expected);
    }
}

#[test]
fn bridge_preview_bounds_unicode_and_preserves_full_definition() {
    let router = ToolRouter::new(Arc::new(ServerManager::new()), RouterConfig::default());
    let description = format!("x{}", "🍎".repeat(1000));
    store_plain_tools_snapshot(
        &router,
        vec![Tool::new(
            "git__commit",
            description.clone(),
            Arc::default(),
        )],
    );
    let ctx = DownstreamCallContext::ipc("test", RequestId::Number(1), ClientType::OpenCode, None);
    let run = |full| {
        let args = serde_json::json!({"query":"commit","include_schemas":full});
        let res = router
            .handle_search_tools(args.as_object().cloned(), Some(&ctx))
            .unwrap();
        let text = &res.content[0].as_text().unwrap().text;
        let data: serde_json::Value = serde_json::from_str(text).unwrap();
        (data, text.len())
    };
    let (compact, size) = run(false);
    let (full, original) = run(true);
    let hit = &compact["matches"][0];
    assert_eq!(hit["description_truncated"], true);
    assert!(hit["description"].as_str().unwrap().len() <= 384);
    assert_eq!(full["tools"][0]["description"], description);
    assert!(size < original / 5);
    eprintln!("long description compact={size}, full={original}");
}
