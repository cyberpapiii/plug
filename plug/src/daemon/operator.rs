use std::time::Duration;

use plug_core::http::server::ClientRevocation;
use plug_core::ipc::{IpcResponse, OperatorRequest};
use plug_core::proxy::ToolRouter;

use super::Daemon;
use super::auth_status::auth_status_from_statuses;

/// How long reading an OpenAPI document for the app may take.
const API_DESCRIBE_TIMEOUT: Duration = Duration::from_secs(10);

fn server_config(path: &std::path::Path, name: &str) -> IpcResponse {
    // Editing must preserve environment references and avoid writing PLUG_ overrides to disk.
    let config = match plug_core::config::load_editable_config(path) {
        Ok(config) => config,
        Err(error) => {
            return IpcResponse::error("CONFIG_READ_FAILED", error.to_string());
        }
    };
    match config.servers.get(name) {
        // Credentials never cross the socket. The client saves the
        // placeholders back and `apply_operator_mutation` restores the
        // stored values, so an edit round-trips without them.
        Some(server) => IpcResponse::ServerConfig {
            name: name.to_owned(),
            server: Box::new(server.redacted()),
        },
        None => IpcResponse::error("UNKNOWN_SERVER", format!("unknown server `{name}`")),
    }
}

/// Drop upstream branding icons from an operator snapshot's server statuses.
///
/// An icon is a base64 data URI, and a server that advertises a large one makes
/// its status entry dwarf every other server in the snapshot combined. The
/// snapshot is polled every couple of seconds to show health, tool counts and
/// live sessions; branding is not part of that and no operator client reads it
/// here. Tool listings still carry icons, which is where a client renders them,
/// and `plug servers --output json` reads the unmodified statuses from the
/// separate `Status` request.
fn strip_upstream_icons(statuses: &mut [plug_core::types::ServerStatus]) {
    for status in statuses {
        if let Some(upstream) = status.upstream.as_mut() {
            upstream.icons = None;
        }
    }
}

/// A value that changes whenever `ListTools` would answer differently.
///
/// The router's own revision covers the merged upstream catalog. It does not
/// cover `disabled_tools`, which the operator tool list reads straight from the
/// live configuration and which the CLI can edit without any catalog refresh,
/// so hash that in as well.
fn tool_catalog_revision(daemon: &Daemon) -> u64 {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    daemon
        .engine
        .tool_router()
        .catalog_revision()
        .hash(&mut hasher);
    daemon.engine.config().disabled_tools.hash(&mut hasher);
    hasher.finish()
}

/// What each client is kept from: the owner's lists, by the names the app and
/// the command line show, and what the daemon enforces of them.
fn client_blocks(
    config: &plug_core::config::Config,
    configured: &[plug_core::operator::OperatorServerSummary],
    router: &ToolRouter,
) -> Vec<plug_core::ipc::ClientBlocks> {
    let limited: Vec<_> = config
        .clients
        .iter()
        .filter(|(_, settings)| {
            !settings.blocked_servers.is_empty()
                || !settings.blocked_tools.is_empty()
                || settings.has_allow_list()
        })
        .collect();
    if limited.is_empty() {
        return Vec::new();
    }
    let listed: Vec<(String, String)> = router
        .list_all_tools_with_risk()
        .into_iter()
        .map(|(server, tool, _)| (tool.name.to_string(), server))
        .collect();
    limited
        .into_iter()
        .map(|(key, settings)| {
            let key_ref = Some(key.as_str());
            // By the name each tool is listed under now, which is how the
            // app and the command line know a tool.
            let tools: Vec<String> = settings
                .blocked_tools
                .iter()
                .map(|block| match block {
                    plug_core::config::ToolBlock::Of { server, tool } => router
                        .listed_name(server, tool)
                        .unwrap_or_else(|| block.to_string()),
                    plug_core::config::ToolBlock::Named(name) => name.clone(),
                })
                .collect();
            let off_servers: Vec<String> = configured
                .iter()
                .map(|server| &server.name)
                .filter(|server| !router.client_may_use_server(key_ref, server))
                .cloned()
                .collect();
            let off_tools = listed
                .iter()
                .filter(|(_, server)| !off_servers.contains(server))
                .filter(|(name, _)| !router.client_may_use_tool(key_ref, name))
                .map(|(name, _)| plug_core::ipc::OffTool {
                    name: name.clone(),
                    rule: tools
                        .iter()
                        .filter(|rule| rule.contains('*'))
                        .find(|rule| {
                            plug_core::tool_patterns::is_disabled_tool(
                                std::slice::from_ref(*rule),
                                name,
                            )
                        })
                        .cloned(),
                })
                .collect();
            plug_core::ipc::ClientBlocks {
                key: key.clone(),
                servers: settings.blocked_servers.clone(),
                tools,
                only_allowed: settings.has_allow_list(),
                allowed_servers: settings.allowed_servers.clone(),
                allowed_tools: settings
                    .allowed_tools
                    .iter()
                    .map(|allowed| {
                        router
                            .listed_name(&allowed.server, &allowed.tool)
                            // The form `plug clients only --remove` takes for
                            // a tool Plug no longer lists.
                            .unwrap_or_else(|| format!("{}/{}", allowed.server, allowed.tool))
                    })
                    .collect(),
                off_servers,
                off_tools,
            }
        })
        .collect()
}

/// How each kind of client the file knows is given its tools, and what
/// `auto` would give it.
fn tool_loading(config: &plug_core::config::Config) -> Vec<plug_core::ipc::ClientToolLoading> {
    use plug_core::clients::ClientTarget;
    let automatic = plug_core::config::LazyToolsConfig {
        mode: config.lazy_tools.mode,
        clients: Default::default(),
    };
    ClientTarget::listed()
        .map(|target| {
            let setting = config
                .lazy_tools
                .clients
                .iter()
                .find(|(key, _)| key.parse::<ClientTarget>().ok() == Some(target))
                .map(|(_, setting)| *setting)
                .unwrap_or_default();
            plug_core::ipc::ClientToolLoading {
                target: target.slug().to_string(),
                setting,
                automatic: plug_core::clients::lazy_tool_policy(
                    config.meta_tool_mode,
                    &automatic,
                    target.slug(),
                )
                .mode,
            }
        })
        .collect()
}

/// How clients on other devices reach Plug and sign in, `auto` worked out.
fn remote_access(http: &plug_core::config::HttpConfig) -> plug_core::ipc::RemoteAccess {
    let sign_in = if http.auth_mode == plug_core::config::DownstreamAuthMode::Oauth {
        "oauth"
    } else if http.requires_bearer() {
        "bearer"
    } else {
        "none"
    };
    plug_core::ipc::RemoteAccess {
        public_base_url: http.public_base_url.clone(),
        auth_mode: http.auth_mode.clone(),
        sign_in: sign_in.to_string(),
    }
}

async fn snapshot(daemon: &Daemon) -> IpcResponse {
    // The configured servers come from the file, so the app can see a
    // server the daemon has not loaded. A file that does not parse,
    // often one saved mid-edit, must not blank the app while the
    // daemon keeps serving its last good config: list that instead.
    let config = match plug_core::config::load_editable_config(&daemon.config_path) {
        Ok(config) => std::sync::Arc::new(config),
        Err(_) => std::sync::Arc::clone(&daemon.engine.config()),
    };
    let mut configured_servers = config
        .servers
        .iter()
        .map(|(name, server)| {
            plug_core::operator::OperatorServerSummary::from_config(name.clone(), server)
        })
        .collect::<Vec<_>>();
    configured_servers.sort_by(|a, b| a.name.cmp(&b.name));
    let live_sessions = plug_core::ipc::live_sessions(
        daemon.client_registry.list_live_sessions(),
        &daemon.http.sessions,
    );
    let client_names = config
        .clients
        .iter()
        .filter_map(|(key, settings)| {
            Some(plug_core::ipc::ClientName {
                key: key.clone(),
                name: settings.name.clone()?,
            })
        })
        .collect();
    let client_places = config
        .clients
        .iter()
        .filter_map(|(key, settings)| {
            Some(plug_core::ipc::ClientPlace {
                key: key.clone(),
                place: settings.place.clone()?,
            })
        })
        .collect();
    let client_blocks = client_blocks(&config, &configured_servers, daemon.engine.tool_router());
    let mut events = daemon.engine.event_statuses(&config).await;
    let mut server_statuses = daemon.engine.server_manager().server_statuses();
    strip_upstream_icons(&mut server_statuses);
    let upstream_auth = auth_status_from_statuses(daemon, &server_statuses).await;
    let (downstream_clients, owner_passkeys) = match daemon.http.downstream_oauth() {
        Some(manager) => (
            manager.list_clients().await,
            manager.list_owner_credentials().await,
        ),
        None => (Vec::new(), Vec::new()),
    };
    for listener in events.iter_mut().flat_map(|event| &mut event.listeners) {
        listener.client = downstream_clients
            .iter()
            .find(|client| client.client_id == listener.client)
            .map_or_else(
                || "Unknown client".into(),
                |client| client.client_name.clone(),
            );
    }
    // Compared as Plug loads it at start, so an environment override
    // or a `$NAME` in the file does not look like a pending change.
    let restart_pending = plug_core::config::load_config(Some(&daemon.config_path))
        .map(|loaded| {
            daemon
                .engine
                .restart_pending(&loaded)
                .into_iter()
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let stores = daemon.engine.server_manager().secret_stores();
    let mut keys_in_file: Vec<String> = config
        .servers
        .iter()
        .filter(|(_, server)| !stores.plaintext(server).is_empty())
        .map(|(name, _)| name.clone())
        .collect();
    keys_in_file.sort();
    IpcResponse::OperatorSnapshot {
        snapshot: Box::new(plug_core::ipc::OperatorSnapshot {
            runtime_version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_secs: daemon.engine.uptime().as_secs(),
            started_id: daemon.started_id,
            tool_catalog_revision: tool_catalog_revision(daemon),
            ownership: daemon.ownership,
            configured_servers,
            servers: server_statuses,
            live_sessions,
            upstream_auth,
            downstream_clients,
            client_names,
            client_places,
            client_blocks,
            events,
            client_address: Some(config.http.mcp_url()),
            prefix_delimiter: config.prefix_delimiter.clone(),
            restart_pending,
            tool_loading: tool_loading(&config),
            remote: remote_access(&config.http),
            modern_protocol: plug_core::ipc::ModernProtocol {
                clients: config.http.modern_downstream_enabled,
                servers: config.modern_upstream_enabled,
            },
            keys_in_file,
            owner_passkeys,
        }),
    }
}

/// The answer to a passkey request while passkey sign-in is not running.
fn passkeys_off() -> IpcResponse {
    IpcResponse::error(
        "DOWNSTREAM_OAUTH_DISABLED",
        "Passkey sign-in is not on. Turn it on and restart Plug first.",
    )
}

/// Answer a request that came with the daemon token.
pub(super) async fn dispatch_operator(request: &OperatorRequest, daemon: &Daemon) -> IpcResponse {
    match request {
        OperatorRequest::Activity {
            after_sequence,
            limit,
            failures_only,
        } => IpcResponse::ActivitySnapshot {
            events: daemon.engine.tool_router().activity_snapshot(
                &plug_core::activity::ActivityFilter {
                    after_sequence: *after_sequence,
                    failures_only: *failures_only,
                    limit: *limit,
                },
            ),
        },
        OperatorRequest::Snapshot => snapshot(daemon).await,
        OperatorRequest::GetServerConfig { name } => server_config(&daemon.config_path, name),
        OperatorRequest::MoveKeysToKeychain => {
            match daemon
                .engine
                .move_keys_to_keychain(&daemon.config_path)
                .await
            {
                Ok((moved, left)) => IpcResponse::KeysMoved { moved, left },
                Err(error) => IpcResponse::error("KEY_MOVE_FAILED", format!("{error:#}")),
            }
        }
        OperatorRequest::EnrollOwnerPasskey => {
            let Some(manager) = daemon.http.downstream_oauth() else {
                return passkeys_off();
            };
            match manager.create_owner_bootstrap().await {
                Ok(bootstrap) => IpcResponse::OwnerEnrollment {
                    url: format!(
                        "{}#bootstrap={bootstrap}",
                        manager.url(plug_core::downstream_oauth::paths::OWNER_ENROLL)
                    ),
                },
                Err(error) => IpcResponse::error("OWNER_ENROLL_FAILED", error.to_string()),
            }
        }
        OperatorRequest::RemoveOwnerPasskey {
            credential_id,
            allow_last,
        } => {
            let Some(manager) = daemon.http.downstream_oauth() else {
                return passkeys_off();
            };
            use plug_core::downstream_oauth::RemoveOwnerCredentialOutcome as Outcome;
            match manager
                .remove_owner_credential(credential_id, *allow_last)
                .await
            {
                Ok(Outcome::Removed) => IpcResponse::Ok,
                Ok(Outcome::NotFound) => {
                    IpcResponse::error("UNKNOWN_OWNER_PASSKEY", "That passkey is already gone.")
                }
                Ok(Outcome::FinalCredentialConfirmationRequired) => IpcResponse::error(
                    "LAST_OWNER_PASSKEY",
                    "This is the last passkey. Without one, no other device can sign in.",
                ),
                Err(error) => IpcResponse::error("OWNER_PASSKEY_REMOVE_FAILED", error.to_string()),
            }
        }
        OperatorRequest::RevokeDownstreamClient { client_id } => {
            match daemon.http.revoke_downstream_client(client_id).await {
                ClientRevocation::Revoked => IpcResponse::DownstreamClientRevoked {
                    client_id: client_id.clone(),
                },
                ClientRevocation::UnknownClient => IpcResponse::error(
                    "UNKNOWN_DOWNSTREAM_CLIENT",
                    format!("registered client `{client_id}` was not found"),
                ),
                ClientRevocation::OauthDisabled => IpcResponse::error(
                    "DOWNSTREAM_OAUTH_DISABLED",
                    "downstream OAuth is not enabled",
                ),
                ClientRevocation::SaveFailed(error) => {
                    IpcResponse::error("DOWNSTREAM_CLIENT_REVOKE_FAILED", error.to_string())
                }
            }
        }
        OperatorRequest::ValidateServer {
            name,
            server,
            replacing,
        } => match daemon
            .engine
            .validate_server_draft(name, server, *replacing)
        {
            Ok(server) => IpcResponse::ServerValidated { server },
            Err(error) => IpcResponse::error(
                plug_core::operator::NameTaken::code_or(&error, "INVALID_SERVER"),
                error.to_string(),
            ),
        },
        OperatorRequest::DescribeApi { spec } => {
            match plug_core::openapi::describe(spec, API_DESCRIBE_TIMEOUT).await {
                Ok(api) => IpcResponse::ApiDescribed { api },
                Err(error) => IpcResponse::error("API_UNREADABLE", error.to_string()),
            }
        }
        OperatorRequest::Mutate {
            mutation,
            secret_store,
        } => {
            match daemon
                .engine
                .apply_operator_mutation_keeping(
                    &daemon.config_path,
                    (**mutation).clone(),
                    secret_store.as_deref(),
                )
                .await
            {
                Ok((result, reload)) => IpcResponse::OperatorMutation { result, reload },
                Err(error) => IpcResponse::error(
                    plug_core::operator::NameTaken::code_or(&error, "OPERATOR_MUTATION_FAILED"),
                    error.to_string(),
                ),
            }
        }
        OperatorRequest::RestartServer { server_id } => {
            match daemon.engine.restart_server(server_id).await {
                Ok(()) => IpcResponse::Ok,
                Err(e) => IpcResponse::error("RESTART_FAILED", format!("{e:#}")),
            }
        }
        OperatorRequest::Reload => {
            match plug_core::config::load_config(Some(&daemon.config_path)) {
                Ok(new_config) => {
                    let report = daemon.engine.reload_config(new_config).await;
                    tracing::info!(
                        added = report.added.len(),
                        removed = report.removed.len(),
                        changed = report.changed.len(),
                        "config reloaded via IPC"
                    );
                    IpcResponse::Reloaded { report }
                }
                Err(e) => IpcResponse::error("CONFIG_LOAD_FAILED", e.to_string()),
            }
        }
        OperatorRequest::Shutdown => IpcResponse::Ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::dispatch;
    use crate::daemon::test_support::*;
    use plug_core::engine::Engine;
    use plug_core::http::server::HttpState;
    use plug_core::ipc::IpcRequest;
    use plug_core::test_helpers::mock_server;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn a_device_signs_in_the_way_the_file_works_out() {
        use plug_core::config::{DownstreamAuthMode, HttpConfig};
        let mut http = HttpConfig::default();
        assert_eq!(remote_access(&http).sign_in, "none");
        // A public address makes Plug reachable, so Automatic asks for the key.
        http.public_base_url = Some("https://plug.example.com".to_string());
        assert_eq!(remote_access(&http).sign_in, "bearer");
        http.auth_mode = DownstreamAuthMode::Oauth;
        let remote = remote_access(&http);
        assert_eq!(remote.sign_in, "oauth");
        assert_eq!(
            remote.public_base_url.as_deref(),
            Some("https://plug.example.com")
        );
    }

    #[test]
    fn each_kind_of_client_says_what_automatic_gives_it() {
        use plug_core::types::{LazyToolMode, LazyToolSetting};
        let mut config = plug_core::config::Config::default();
        // Set under an alias, as a hand-edited file may.
        config
            .lazy_tools
            .clients
            .insert("codex".to_string(), LazyToolSetting::Bridge);
        let loading = tool_loading(&config);
        let codex = loading
            .iter()
            .find(|client| client.target == "codex-cli")
            .unwrap();
        assert_eq!(codex.setting, LazyToolSetting::Bridge);
        assert_eq!(codex.automatic, LazyToolMode::Native);
        let opencode = loading
            .iter()
            .find(|client| client.target == "opencode")
            .unwrap();
        assert_eq!(opencode.setting, LazyToolSetting::Auto);
        assert_eq!(opencode.automatic, LazyToolMode::Bridge);
    }

    /// One server advertising a large icon can outweigh every other server in
    /// the snapshot, and the snapshot is polled every couple of seconds.
    #[test]
    fn operator_server_statuses_carry_no_upstream_icons() {
        let icon = rmcp::model::Icon::new(format!("data:image/png;base64,{}", "A".repeat(8192)))
            .with_mime_type("image/png");
        let mut statuses = vec![plug_core::types::ServerStatus {
            server_id: "branded".to_string(),
            health: plug_core::types::ServerHealth::Healthy,
            tool_count: 1,
            auth_status: "none".to_string(),
            upstream: Some(plug_core::types::UpstreamServerMetadata {
                name: "branded".to_string(),
                version: "1.0.0".to_string(),
                title: Some("Branded".to_string()),
                description: None,
                website_url: None,
                icons: Some(vec![icon]),
                selected_protocol_version: None,
            }),
            metrics: None,
            availability: plug_core::types::Availability::Healthy,
            protocol_note: None,
            selected_protocol_era: None,
            selected_protocol_version: None,
            error: None,
            last_seen: None,
        }];

        strip_upstream_icons(&mut statuses);

        let upstream = statuses[0].upstream.as_ref().expect("metadata is kept");
        assert!(upstream.icons.is_none(), "icons must not ride the snapshot");
        assert_eq!(upstream.title.as_deref(), Some("Branded"));
    }

    /// The snapshot says which servers each limited client gets nothing of,
    /// as the router enforces its lists, so the app need not work it out.
    #[tokio::test]
    async fn operator_snapshot_says_what_each_client_is_kept_from() {
        let config_path = temp_config_path("snapshot-client-blocks");
        std::fs::write(
            &config_path,
            r#"
[servers.git]
command = "git-mcp"
[servers.slack]
command = "slack-mcp"
[servers.notes]
command = "notes-mcp"

[clients.cursor]
blocked_servers = ["git"]

[clients.pi]
allowed_servers = ["slack"]
"#,
        )
        .unwrap();
        let daemon = auth_status_test_daemon(config_path);

        let response = dispatch(
            &daemon,
            None,
            &IpcRequest::Operator {
                auth_token: "test-token".to_string().into(),
                request: OperatorRequest::Snapshot,
            },
        )
        .await;
        let IpcResponse::OperatorSnapshot { snapshot } = response else {
            panic!("expected a snapshot, got {response:?}");
        };

        let off: Vec<(&str, Vec<&str>)> = snapshot
            .client_blocks
            .iter()
            .map(|blocks| {
                (
                    blocks.key.as_str(),
                    blocks.off_servers.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            off,
            vec![("cursor", vec!["git"]), ("pi", vec!["git", "notes"])]
        );
    }

    /// The app polls this snapshot every few seconds. A config.toml saved
    /// mid-edit used to fail the whole snapshot and blank the app while the
    /// daemon kept serving its last good config.
    #[tokio::test]
    async fn operator_snapshot_survives_an_unparsable_config_file() {
        let config_path = temp_config_path("snapshot-bad-config");
        let server_name = format!("oauth-snapshot-{}", std::process::id());
        write_oauth_config(&config_path, &[server_name.as_str()]);
        clear_store(&server_name).await;
        let daemon = auth_status_test_daemon(config_path);
        std::fs::write(
            &daemon.config_path,
            "[servers.broken]\nauth_token = \"sk-secret-value\n",
        )
        .unwrap();

        let response = dispatch(
            &daemon,
            None,
            &IpcRequest::Operator {
                auth_token: "test-token".to_string().into(),
                request: OperatorRequest::Snapshot,
            },
        )
        .await;
        let IpcResponse::OperatorSnapshot { snapshot } = response else {
            panic!("expected a snapshot, got {response:?}");
        };

        let configured: Vec<_> = snapshot
            .configured_servers
            .iter()
            .map(|server| server.name.as_str())
            .collect();
        assert_eq!(configured, vec![server_name.as_str()]);
        assert_eq!(snapshot.upstream_auth.len(), 1);
        assert_eq!(snapshot.upstream_auth[0].name, server_name);

        clear_store(&server_name).await;
    }

    /// The app and `plug auth clients revoke` revoke over the socket. That
    /// used to end the client's sessions but leave the tasks it owned.
    #[tokio::test]
    async fn revoking_a_client_over_ipc_ends_its_sessions_and_its_tasks() {
        let mut config = plug_core::config::Config::default();
        config
            .servers
            .insert("mock".to_string(), mock_server("echo"));
        let engine = Engine::new(config);
        engine.start().await;
        let oauth_path = plug_core::paths::test::scratch("daemon-revoke").join("state.json");
        let manager = plug_core::downstream_oauth::DownstreamOauthManager::new_with_state_path(
            plug_core::downstream_oauth::DownstreamOauthConfig {
                public_base_url: "https://plug.example.com".to_string(),
                oauth_scopes: vec!["tools:read".to_string()],
            },
            oauth_path.clone(),
        )
        .expect("OAuth manager");
        let client = manager
            .register_client(
                plug_core::downstream_oauth::ClientRegistrationRequest {
                    redirect_uris: vec!["https://client.example/callback".to_string()],
                    client_name: Some("revoked client".to_string()),
                    token_endpoint_auth_method: Some("none".to_string()),
                    grant_types: Some(vec!["authorization_code".to_string()]),
                    response_types: Some(vec!["code".to_string()]),
                    scope: None,
                },
                "daemon-revoke-test",
            )
            .await
            .expect("register client");
        let mut daemon = test_daemon(&engine, plug_core::paths::default_config_path());
        daemon.http = Arc::new(
            HttpState::new(
                Arc::clone(engine.tool_router()),
                Arc::new(plug_core::session::SessionStore::new(1800, 100)),
                CancellationToken::new(),
            )
            .with_auth(plug_core::http::server::HttpAuth::Oauth(manager.clone())),
        );
        let session_id = daemon.http.sessions.create_session().expect("session");
        daemon
            .http
            .sessions
            .bind(
                &session_id,
                plug_core::session::SessionBinding {
                    grant: Some(plug_core::session::GrantBinding {
                        client_id: client.client_id.clone(),
                        still_allowed: Arc::new(|| true),
                    }),
                    broadcast_audience: plug_core::session::BroadcastAudience::unrestricted(),
                },
            )
            .expect("bind session");
        let resource = manager.resource();
        let owner = plug_core::downstream_identity::HttpCredential::Grant {
            issuer: manager.base_url(),
            client_id: &client.client_id,
            resource: &resource,
        }
        .task_owner(None);
        let router = Arc::clone(engine.tool_router());
        router
            .enqueue_tool_task("Mock__echo", None, None, owner.clone(), None, None)
            .await
            .expect("enqueue a task for the client");

        let response = dispatch(
            &daemon,
            None,
            &IpcRequest::Operator {
                auth_token: "test-token".to_string().into(),
                request: OperatorRequest::RevokeDownstreamClient {
                    client_id: client.client_id.clone(),
                },
            },
        )
        .await;

        assert!(
            matches!(response, IpcResponse::DownstreamClientRevoked { .. }),
            "{response:?}"
        );
        assert!(daemon.http.sessions.validate(&session_id).is_err());
        assert_eq!(router.task_count_for_owner(&owner).await, 0);
        engine.shutdown().await;
    }
}
