//! What the daemon's tests share.

use super::*;
use plug_core::test_helpers::mock_server;
use rmcp::transport::auth::CredentialStore as _;
use tokio::net::UnixListener;

pub(super) fn temp_config_path(name: &str) -> std::path::PathBuf {
    plug_core::paths::test::scratch(name).join("config.toml")
}

pub(super) async fn clear_store(server_name: &str) {
    let store = plug_core::oauth::get_or_create_store(server_name);
    store.clear().await.unwrap();
}

pub(super) fn write_oauth_config(path: &std::path::Path, servers: &[&str]) {
    write_oauth_config_with_enabled(path, servers, true);
}

pub(super) fn write_oauth_config_with_enabled(
    path: &std::path::Path,
    servers: &[&str],
    enabled: bool,
) {
    let mut config = plug_core::config::Config::default();
    for name in servers {
        config.servers.insert(
            (*name).to_string(),
            plug_core::config::ServerConfig {
                enabled,
                transport: plug_core::config::TransportType::Http,
                url: Some("https://example.com/mcp".to_string()),
                auth: Some("oauth".to_string()),
                oauth_client_id: Some("test-client".to_string()),
                oauth_scopes: Some(vec!["read".to_string()]),
                call_timeout_secs: 30,
                max_concurrent: 4,
                circuit_breaker_enabled: false,
                ..Default::default()
            },
        );
    }
    std::fs::write(path, toml::to_string(&config).unwrap()).unwrap();
}

pub(super) fn auth_status_test_daemon(config_path: std::path::PathBuf) -> Daemon {
    let config = plug_core::config::load_config(Some(&config_path)).unwrap();
    test_daemon(&Engine::new(config), config_path)
}

/// A daemon holding the token `test-token`, with no clients.
pub(super) fn test_daemon(
    engine: &Arc<Engine>,
    config_path: impl Into<std::path::PathBuf>,
) -> Daemon {
    Daemon {
        auth_token: Arc::from("test-token"),
        engine: Arc::clone(engine),
        config_path: config_path.into(),
        client_registry: Arc::new(ClientRegistry::new()),
        ownership: ipc::DaemonOwnershipMode::Unknown,
        started_id: 1,
        stop: CancellationToken::new(),
        http: Arc::new(HttpState::new(
            Arc::clone(engine.tool_router()),
            Arc::new(plug_core::session::SessionStore::new(1800, 100)),
            CancellationToken::new(),
        )),
    }
}

/// A connection that has not registered yet.
pub(super) fn test_connection(engine: &Arc<Engine>) -> Connection {
    Connection::new(Arc::new(test_daemon(
        engine,
        plug_core::paths::default_config_path(),
    )))
}

// ── IPC end-to-end test harness ─────────────────────────────────────
//
// Boots a daemon-backed engine with a stdio mock upstream over a TEMPORARY
// Unix socket and drives real `tools/call` round-trips through the actual
// `handle_ipc_connection` server loop. This is the only end-to-end IPC test
// path in the workspace — daemon internals are private to this binary crate,
// so it (and the cross-transport parity matrix that builds on it) must live
// here rather than in plug-core's integration tests.
//
// Each harness binds a unique temp socket. The engine keeps its other files
// under the test thread's own Plug folder (`plug_core::paths::test`).

/// `mock_server` with extra mock-server flags appended (e.g. to enable
/// the resources / prompts / completions capability fixtures).
pub(super) fn ipc_harness_mock_config_with(
    tools: &str,
    extra_args: &[&str],
) -> plug_core::config::ServerConfig {
    let mut server = mock_server(tools);
    server.args.extend(extra_args.iter().map(|a| a.to_string()));
    server
}

/// A connected, registered IPC client wired to a real daemon connection loop
/// over a temporary socket, with a mock upstream named `mock`.
pub(super) struct IpcTestHarness {
    pub(super) engine: Arc<Engine>,
    pub(super) cancel: CancellationToken,
    pub(super) server_task: Option<tokio::task::JoinHandle<()>>,
    pub(super) stream: tokio::net::UnixStream,
    pub(super) session_id: String,
}

impl IpcTestHarness {
    pub(super) async fn start(tools: &str) -> Self {
        Self::start_with_config(mock_server(tools)).await
    }

    pub(super) async fn start_with_config(mock: plug_core::config::ServerConfig) -> Self {
        Self::start_with_servers(vec![("mock", mock)]).await
    }

    pub(super) async fn start_with_servers(
        servers: Vec<(&str, plug_core::config::ServerConfig)>,
    ) -> Self {
        let mut config = plug_core::config::Config::default();
        for (name, server) in servers {
            config.servers.insert(name.to_string(), server);
        }
        let engine = Engine::new(config);
        engine.start().await;

        let socket_path = plug_core::paths::test::scratch("ipc").join("s.sock");

        let listener = UnixListener::bind(&socket_path).expect("bind temp socket");
        let cancel = engine.cancel_token().clone();

        // Server side: accept exactly one connection and run the real handler.
        let connection = test_connection(&engine);
        let server_task = tokio::spawn(async move {
            if let Ok((stream, _addr)) = listener.accept().await {
                let _ = handle_ipc_connection(stream, connection).await;
            }
        });

        let (stream, session_id) = register_client(&socket_path).await;

        Self {
            engine,
            cancel,
            server_task: Some(server_task),
            stream,
            session_id,
        }
    }

    /// Issue an arbitrary MCP request over IPC and return the raw decoded
    /// `IpcResponse`. The method-generic entry point used by the parity matrix.
    pub(super) async fn call(&mut self, method: &str, params: serde_json::Value) -> IpcResponse {
        write_ipc(
            &mut self.stream,
            &IpcRequest::McpRequest {
                session_id: self.session_id.clone(),
                method: method.to_string(),
                params: Some(params),
                context: None,
            },
        )
        .await;
        read_ipc_response(&mut self.stream).await
    }

    /// Issue a `tools/call` and return the raw decoded `IpcResponse`.
    pub(super) async fn call_tool(
        &mut self,
        name: &str,
        arguments: serde_json::Value,
    ) -> IpcResponse {
        self.call_tool_params(serde_json::json!({ "name": name, "arguments": arguments }))
            .await
    }

    /// Issue a `tools/call` with caller-provided params (so a `task` field can
    /// be included) and return the raw decoded `IpcResponse`.
    pub(super) async fn call_tool_params(&mut self, params: serde_json::Value) -> IpcResponse {
        write_ipc(
            &mut self.stream,
            &IpcRequest::McpRequest {
                session_id: self.session_id.clone(),
                method: "tools/call".to_string(),
                params: Some(params),
                context: None,
            },
        )
        .await;
        read_ipc_response(&mut self.stream).await
    }

    /// Graceful async teardown: cancel the connection loop, join the server
    /// task, and shut the engine down (killing the mock subprocess).
    /// Idempotent with `Drop` so a test that asserts before calling this
    /// still cleans up on panic (via `Drop`), just without the async engine
    /// shutdown.
    pub(super) async fn shutdown(&mut self) {
        self.cancel.cancel();
        if let Some(task) = self.server_task.take() {
            let _ = task.await;
        }
        self.engine.shutdown().await;
    }
}

impl Drop for IpcTestHarness {
    fn drop(&mut self) {
        // Best-effort synchronous cleanup so a panicking test (e.g. a parity
        // assertion that fires before `shutdown().await`) does not orphan the
        // server task. The engine's async shutdown can only run in
        // `shutdown()`; here we cancel + abort to release the task's engine
        // handle.
        self.cancel.cancel();
        if let Some(task) = self.server_task.take() {
            task.abort();
        }
    }
}

/// Connect to `socket` and register, as a proxy does.
pub(super) async fn register_client(socket: &std::path::Path) -> (tokio::net::UnixStream, String) {
    let mut stream = tokio::net::UnixStream::connect(socket)
        .await
        .expect("client connect");
    write_ipc(
        &mut stream,
        &IpcRequest::Register {
            protocol_version: ipc::IPC_PROTOCOL_VERSION,
            client_id: uuid::Uuid::new_v4().to_string(),
            client_info: Some("plug-test".to_string()),
            adapter_version: Some(env!("CARGO_PKG_VERSION").to_string()),
            host: None,
            link_target: None,
        },
    )
    .await;
    match read_ipc_response(&mut stream).await {
        IpcResponse::Registered {
            session_id,
            protocol_version,
            ..
        } => {
            assert_eq!(protocol_version, ipc::IPC_PROTOCOL_VERSION);
            (stream, session_id)
        }
        other => panic!("expected Registered, got {other:?}"),
    }
}

pub(super) async fn write_ipc(stream: &mut tokio::net::UnixStream, req: &IpcRequest) {
    let payload = serde_json::to_vec(req).expect("serialize ipc request");
    plug_core::ipc::write_frame(stream, &payload)
        .await
        .expect("write frame");
}

/// Read the next non-push `IpcResponse`, skipping any interleaved
/// notification frames the daemon may push after registration. Bounded by a
/// timeout so a stalled or push-only stream fails the test fast instead of
/// hanging indefinitely.
pub(super) async fn read_ipc_response(stream: &mut tokio::net::UnixStream) -> IpcResponse {
    let deadline = std::time::Duration::from_secs(10);
    loop {
        let frame = tokio::time::timeout(deadline, plug_core::ipc::read_frame(stream))
            .await
            .expect("timed out waiting for an IPC response frame")
            .expect("read frame")
            .expect("unexpected EOF before response");
        let resp: IpcResponse = serde_json::from_slice(&frame).expect("decode ipc response frame");
        if resp.is_push() {
            continue;
        }
        return resp;
    }
}

/// Send `request` tagged with `ipc_id`, as the proxy does.
pub(super) async fn write_tagged_ipc(
    stream: &mut tokio::net::UnixStream,
    ipc_id: u64,
    req: &IpcRequest,
) {
    let payload = plug_core::ipc::encode_tagged(Some(ipc_id), req).expect("encode request");
    plug_core::ipc::write_frame(stream, &payload)
        .await
        .expect("write frame");
}

/// Read the next reply that carries an `ipc_id`, reassembling a chunked
/// one. Fails if another frame lands between the chunks of a response.
pub(super) async fn read_tagged_reply(stream: &mut tokio::net::UnixStream) -> (u64, IpcResponse) {
    let mut decoder = plug_core::ipc::DaemonFrameDecoder::default();
    loop {
        let frame = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            plug_core::ipc::read_frame(stream),
        )
        .await
        .expect("timed out waiting for a tagged reply")
        .expect("read frame")
        .expect("unexpected EOF before reply");
        match decoder.decode(&frame).expect("decode frame") {
            None => {}
            Some(plug_core::ipc::DaemonFrame::Reply { response, .. }) if response.is_push() => {}
            Some(plug_core::ipc::DaemonFrame::Reply { ipc_id, response }) => {
                let ipc_id = ipc_id.expect("a tagged request gets a tagged reply");
                return (ipc_id, response);
            }
            Some(other) => panic!("unexpected frame {other:?}"),
        }
    }
}

pub(super) fn slow_and_fast_servers() -> Vec<(&'static str, plug_core::config::ServerConfig)> {
    vec![
        (
            "slow",
            ipc_harness_mock_config_with("echo", &["--delay-ms", "1500"]),
        ),
        ("fast", mock_server("echo,chunked_text")),
    ]
}

pub(super) async fn wait_for_a_running_call(router: &ToolRouter) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while router.calls_running() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the call never started");
}

pub(super) fn tool_call_request(session_id: &str, name: &str) -> IpcRequest {
    IpcRequest::McpRequest {
        session_id: session_id.to_string(),
        method: "tools/call".to_string(),
        params: Some(serde_json::json!({ "name": name, "arguments": { "input": name } })),
        context: None,
    }
}
