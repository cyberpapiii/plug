//! Connecting to one server, over whichever transport it uses.

use std::sync::OnceLock;

use rmcp::RoleClient;
use rmcp::service::ClientInitializeError;
use rmcp::transport::IntoTransport;
use rmcp::transport::child_process::TokioChildProcess;

use super::*;

/// One connection being made. Each transport builds its transport and hands
/// it to [`Connecting::serve`], so what a connection is made of is decided
/// once.
pub(super) struct Connecting<'a> {
    name: &'a str,
    config: &'a ServerConfig,
    config_path: &'a Path,
    reporting: Reporting,
    protocol_gate: ProtocolGate,
    /// Created before the transport, which is the only thing that sees the
    /// server's session replaced underneath it and has to be able to say so.
    connection: ConnectionGeneration,
    /// Set once a stdio server is spawned, so a start that fails or times out
    /// afterwards can say what the server wrote to stderr.
    child: OnceLock<Child>,
}

struct Child {
    pid: Option<u32>,
    stderr: Option<Arc<StderrTail>>,
}

impl<'a> Connecting<'a> {
    pub(super) fn new(
        name: &'a str,
        config: &'a ServerConfig,
        config_path: &'a Path,
        reporting: Reporting,
        protocol_gate: ProtocolGate,
    ) -> Self {
        Self {
            name,
            config,
            config_path,
            reporting,
            protocol_gate,
            connection: ConnectionGeneration::new(),
            child: OnceLock::new(),
        }
    }

    /// Connect within the server's start timeout.
    ///
    /// A failure is not logged here: every caller logs it once, with the
    /// server name and what it will do next, or returns it to the operator.
    pub(super) async fn run(self) -> anyhow::Result<UpstreamServer> {
        let connected = async {
            match self.config.transport {
                TransportType::Stdio => self.stdio().await,
                TransportType::Http => self.http().await,
                TransportType::Sse => {
                    let mode = self.negotiation();
                    anyhow::ensure!(
                        mode == UpstreamProtocolMode::Legacy,
                        "legacy SSE transport does not support {mode:?} MCP lifecycle negotiation"
                    );
                    self.legacy_sse().await
                }
                TransportType::OpenApi => self.openapi().await,
            }
        };
        let limit = Duration::from_secs(self.config.timeout_secs);
        let result = match tokio::time::timeout(limit, connected).await {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!(
                "server '{}' timed out after {}s during startup",
                self.name,
                self.config.timeout_secs
            )),
        };
        let Some(stderr) = self.child.get().and_then(|child| child.stderr.as_ref()) else {
            return result;
        };
        match result {
            Ok(upstream) => {
                stderr.mark_running();
                Ok(upstream)
            }
            Err(error) => Err(stderr.explain(self.name, error).await),
        }
    }

    fn negotiation(&self) -> UpstreamProtocolMode {
        effective_upstream_protocol_mode(self.config.protocol_mode, self.protocol_gate.enabled())
    }

    fn url(&self, transport: &str) -> anyhow::Result<&'a str> {
        self.config
            .url
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("{transport} transport requires a URL"))
    }

    async fn stdio(&self) -> anyhow::Result<UpstreamServer> {
        let command = self
            .config
            .command
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("stdio transport requires a command"))?;

        let (login_path, path_source) = stdio_path().await;
        let mut cmd = build_stdio_command(
            command,
            &self.config.args,
            self.config,
            self.config_path,
            login_path,
        )?;
        cmd.envs(&self.config.env);

        // Args are not logged: some servers take their API token as a
        // command-line argument.
        tracing::info!(
            server = %self.name,
            command = %command,
            arg_count = self.config.args.len(),
            sandbox = self.config.sandbox.as_ref().is_some_and(|sandbox| sandbox.enabled),
            "spawning server process"
        );

        let (transport, stderr) = TokioChildProcess::builder(cmd)
            // Local tools return large artifacts before Plug spills them to disk.
            .max_line_length(32 * 1024 * 1024)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| spawn_error(command, &e, path_source))?;
        let _ = self.child.set(Child {
            pid: transport.id(),
            stderr: stderr.map(|stderr| {
                StderrTail::capture(
                    self.name,
                    stderr,
                    failure::config_secrets(self.config),
                    Arc::clone(&self.reporting.check_now),
                )
            }),
        });
        self.serve(
            transport,
            self.negotiation(),
            "stdio upstream",
            "failed to initialize client",
        )
        .await
        .map_err(in_one_line)
    }

    /// Connect over streamable HTTP, or over SSE to a server that turns out
    /// to speak only that.
    async fn http(&self) -> anyhow::Result<UpstreamServer> {
        let url = self.url("HTTP")?;
        let mut transport_config = StreamableHttpClientTransportConfig::with_uri(url);
        transport_config.retry_config = Arc::new(crate::backoff::Backoff::STREAM);
        // RMCP's auth_header accepts a raw token and adds the Bearer prefix.
        if let Some(token) = resolve_upstream_auth(self.name, url, self.config).await? {
            transport_config = transport_config.auth_header(token);
        }
        tracing::info!(server = %self.name, url = %url, "connecting to HTTP upstream");

        let transport = StreamableHttpClientTransport::with_client(
            InitializedNotificationCompatHttpClient::new(
                Arc::from(self.name),
                self.connection.clone(),
                self.reporting.events.clone(),
            )?,
            transport_config,
        );
        let mode = self.negotiation();
        let result = self
            .serve(
                transport,
                mode,
                "HTTP upstream",
                "failed to connect to HTTP upstream",
            )
            .await;
        match result {
            Err(error)
                if error
                    .downcast_ref::<ClientInitializeError>()
                    .is_some_and(|error| should_fallback_to_legacy_sse(mode, error)) =>
            {
                tracing::info!(
                    server = %self.name,
                    error = %error,
                    "HTTP upstream looks legacy-SSE compatible; falling back"
                );
                self.legacy_sse().await
            }
            result => result,
        }
    }

    async fn legacy_sse(&self) -> anyhow::Result<UpstreamServer> {
        let url = self.url("SSE")?;
        let limit = Duration::from_secs(self.config.timeout_secs);
        let mut transport_config =
            LegacySseTransportConfig::with_uri(url, limit).session_observer({
                let connection = self.connection.clone();
                let events = self.reporting.events.clone();
                Arc::new(move || on_upstream_session_replaced(&connection, &events))
            });
        if let Some(token) = resolve_upstream_auth(self.name, url, self.config).await? {
            transport_config = transport_config.auth_token(token);
        }
        tracing::info!(server = %self.name, url = %url, "connecting to legacy SSE upstream");

        const FAILED: &str = "failed to connect to legacy SSE upstream";
        let transport = LegacySseClientTransport::connect(transport_config)
            .await
            .context(FAILED)?;
        self.serve(
            transport,
            UpstreamProtocolMode::Legacy,
            "legacy SSE upstream",
            FAILED,
        )
        .await
    }

    /// Serve the API as a real MCP server on the far end of an in-process
    /// pipe. It stops when the client side drops.
    async fn openapi(&self) -> anyhow::Result<UpstreamServer> {
        let document = crate::openapi::load(self.name, self.config).await?;
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let adapter = crate::openapi::OpenApiServer::new(document, self.config)?;
        let server_name = self.name.to_string();
        tokio::spawn(async move {
            let ended = match adapter.serve(server_io).await {
                Ok(service) => service.waiting().await.map(drop).map_err(|e| e.to_string()),
                Err(error) => Err(error.to_string()),
            };
            if let Err(error) = ended {
                tracing::debug!(server = %server_name, %error, "OpenAPI adapter stopped");
            }
        });
        self.serve(
            client_io,
            UpstreamProtocolMode::Legacy,
            "OpenAPI upstream",
            "failed to initialize client",
        )
        .await
        .map_err(in_one_line)
    }

    /// Initialize over `transport`, negotiating as `mode` says, and list the
    /// server's tools. `failed` says what an initialize that did not work
    /// was.
    pub(super) async fn serve<T, E, A>(
        &self,
        transport: T,
        mode: UpstreamProtocolMode,
        transport_label: &str,
        failed: &'static str,
    ) -> anyhow::Result<UpstreamServer>
    where
        T: IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let Self { name, config, .. } = *self;
        let call_timeout = Duration::from_secs(config.call_timeout_secs);
        let discovery = discovery::Discovery::default();
        let tools = Arc::new(ArcSwap::from_pointee(Vec::<Tool>::new()));
        let handler = Arc::new(UpstreamClientHandler::new(
            name,
            Arc::clone(&tools),
            self.reporting.events.clone(),
            call_timeout,
        ));
        let client: McpClient = handler
            .serve_with_lifecycle(
                discovery.observe(transport.into_transport()),
                client_lifecycle_mode(mode),
            )
            .await
            .context(failed)?;

        // rmcp answers a repeated request from memory for as long as the
        // server allows, and longer once the server stops answering. A health
        // check would then never reach the server, or see that it changed.
        client
            .peer()
            .set_response_cache_config(rmcp::service::ClientCacheConfig::disabled())
            .await;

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
        let upstream = server_info
            .as_ref()
            .and_then(|info| info.server_info.as_ref())
            .map(|implementation| {
                upstream_metadata_from_implementation(implementation, &selected_protocol_version)
            });
        if let Some(info) = server_info.as_ref() {
            let implementation = info.server_info.as_ref();
            tracing::info!(
                server = %name,
                server_name = implementation.map(|value| value.name.as_ref()).unwrap_or("unknown"),
                server_version = implementation.map(|value| value.version.as_ref()).unwrap_or("unknown"),
                configured_protocol = ?config.protocol_mode,
                effective_protocol = ?mode,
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

        // Beside the tool listing and on its own short bound, so a legacy
        // server that ignores `tasks/list` still starts in time.
        let probe_timeout = LEGACY_TASKS_PROBE_TIMEOUT.min(call_timeout);
        let (tools_result, ()) = tokio::join!(client.peer().list_all_tools(), async {
            if legacy {
                restore_legacy_task_capability(client.peer(), &mut capabilities, probe_timeout)
                    .await;
            }
        });
        let tools_result = tools_result.context("failed to list tools")?;
        tools.store(Arc::new(tools_result));

        let child = self.child.get();
        Ok(UpstreamServer {
            name: name.to_string(),
            transport: config.transport.clone(),
            client,
            tools,
            unconfirmed_tools: Default::default(),
            capabilities,
            upstream,
            protocol_era,
            selected_protocol_version,
            protocol_note: if !legacy {
                None
            } else if config.protocol_mode == UpstreamProtocolMode::Legacy {
                Some("Configured for legacy MCP".into())
            } else if !self.protocol_gate.enabled() {
                Some("Modern upstream negotiation is disabled".into())
            } else {
                discovery.explanation()
            },
            protocol_gate: self.protocol_gate,
            connection: self.connection.clone(),
            child_pid: child.and_then(|child| child.pid),
            stderr_tail: child.and_then(|child| child.stderr.clone()),
        })
    }
}

/// A local transport's failures have no type worth keeping, and its message is
/// read whole.
fn in_one_line(error: anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("{error:#}")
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
