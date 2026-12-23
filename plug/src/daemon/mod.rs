//! The daemon's Unix socket: local connectors, the app and the CLI send
//! length-prefixed JSON requests here and receive replies and pushes.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use rmcp::ErrorData as McpError;
use rmcp::model::{
    CreateMessageRequestParams, CreateMessageResult, ElicitRequestParams, ElicitResult,
};
use tokio_util::sync::CancellationToken;

use plug_core::engine::Engine;
use plug_core::http::server::HttpState;
use plug_core::ipc::{
    self, IpcClientRequest, IpcClientResponse, IpcRequest, IpcResponse, OperatorRequest,
};
use plug_core::proxy::{ConnectorAfter, EndedSession};
use plug_core::proxy::{DownstreamBridge, ReverseRequest, ToolRouter};

mod framing;
use framing::FrameReader;

/// Create a directory, and any missing parents, readable by this user only.
fn ensure_dir(path: &std::path::Path) -> anyhow::Result<()> {
    plug_core::fs_perm::ensure_dir_0700(path)
        .with_context(|| format!("failed to create directory: {}", path.display()))
}

mod runtime_files;
pub(crate) use runtime_files::{Endpoint, RuntimeLock};

mod shutdown;
#[cfg(test)]
pub(crate) use shutdown::CALL_DRAIN_TIMEOUT;
pub(crate) use shutdown::{CLOSE_GRACE, SHUTDOWN_LIMIT, shutdown_on, termination_signal};

mod registry;
use registry::ClientRegistry;

mod auth_status;
use auth_status::dispatch_auth_status;

mod logging;
pub(crate) use logging::setup_file_logging;

mod operator;
use operator::dispatch_operator;

#[cfg(target_os = "macos")]
mod menu_bar;
mod notify;
use notify::send_ipc_control_notification;

mod mcp_dispatch;
use mcp_dispatch::dispatch_mcp_request;

/// Idle timeout for short-lived IPC connections (status queries, admin commands).
/// Proxy connections (those that have called Register) are exempt from this timeout.
const CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

// ─────────────────────────── Daemon entry point ──────────────────────────────

/// Claim the daemon's files and `serve`, with HTTP sessions but no
/// downstream OAuth.
#[cfg(test)]
pub async fn run_daemon(engine: Arc<Engine>, config_path: PathBuf) -> anyhow::Result<()> {
    let lock = RuntimeLock::acquire()?;
    let endpoint = Endpoint::bind(&lock).await?;
    let http = Arc::new(HttpState::new(
        Arc::clone(engine.tool_router()),
        Arc::new(plug_core::session::SessionStore::new(1800, 100)),
        engine.cancel_token().clone(),
    ));
    serve(
        endpoint,
        engine,
        config_path,
        http,
        ipc::DaemonOwnershipMode::Unknown,
        CancellationToken::new(),
    )
    .await;
    Ok(())
}

/// Serve local connectors on the daemon socket until the engine is cancelled.
/// `http` is the downstream HTTP state the same process serves, whose sessions
/// the daemon lists and whose clients it revokes. An operator's `Shutdown`
/// triggers `stop`.
pub(crate) async fn serve(
    endpoint: Endpoint,
    engine: Arc<Engine>,
    config_path: PathBuf,
    http: Arc<HttpState>,
    ownership: ipc::DaemonOwnershipMode,
    stop: CancellationToken,
) {
    let cancel = engine.cancel_token().clone();
    let daemon = Arc::new(Daemon {
        auth_token: Arc::from(endpoint.token()),
        engine,
        config_path,
        client_registry: Arc::new(ClientRegistry::new()),
        http,
        ownership,
        started_id: uuid::Uuid::new_v4().as_u64_pair().0,
        stop,
    });

    #[cfg(target_os = "macos")]
    menu_bar::spawn(cancel.clone());

    loop {
        tokio::select! {
            biased;

            _ = cancel.cancelled() => break,

            result = endpoint.accept() => {
                match result {
                    Ok(stream) => {
                        let connection = Connection::new(Arc::clone(&daemon));
                        tokio::spawn(async move {
                            if let Err(e) = handle_ipc_connection(stream, connection).await {
                                tracing::debug!(error = %e, "IPC connection ended");
                            }
                        });
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "failed to accept IPC connection");
                        // Out of file handles is the usual cause, and it does
                        // not clear by asking again at once.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }

    tracing::info!("daemon shutting down, closing its socket");
}

// ──────────────────────── Daemon Bridge ────────────────────────────────────────

/// Forwards reverse requests (elicitation, sampling) from upstream MCP servers
/// to the IPC proxy client that initiated the tool call. The proxy side listens
/// on the `reverse_request_rx` end of the channel.
struct DaemonBridge {
    session_id: Arc<str>,
    reverse_request_tx: tokio::sync::mpsc::Sender<(
        IpcClientRequest,
        tokio::sync::oneshot::Sender<IpcClientResponse>,
    )>,
    client_registry: Arc<ClientRegistry>,
}

impl DaemonBridge {
    async fn send_and_await(
        &self,
        request: IpcClientRequest,
    ) -> Result<IpcClientResponse, McpError> {
        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        self.reverse_request_tx
            .send((request, resp_tx))
            .await
            .map_err(|_| {
                McpError::internal_error(
                    format!("IPC connection lost for session {}", self.session_id),
                    None,
                )
            })?;
        resp_rx.await.map_err(|_| {
            McpError::internal_error(
                format!(
                    "IPC response channel closed for session {}",
                    self.session_id
                ),
                None,
            )
        })
    }
}

impl DownstreamBridge for DaemonBridge {
    fn create_elicitation(
        &self,
        request: ElicitRequestParams,
    ) -> Pin<Box<dyn Future<Output = Result<ElicitResult, McpError>> + Send + '_>> {
        let caps = self.client_registry.capabilities(&self.session_id);
        if let Err(error) = ReverseRequest::Elicitation.check_declared(caps.as_ref()) {
            return Box::pin(async { Err(error) });
        }
        Box::pin(async move {
            match self
                .send_and_await(IpcClientRequest::CreateElicitation { params: request })
                .await?
            {
                IpcClientResponse::CreateElicitation { result } => Ok(result),
                IpcClientResponse::Error { message } => {
                    Err(McpError::internal_error(message, None))
                }
                other => Err(McpError::internal_error(
                    format!("unexpected IPC response: {other:?}"),
                    None,
                )),
            }
        })
    }

    fn create_message(
        &self,
        request: CreateMessageRequestParams,
    ) -> Pin<Box<dyn Future<Output = Result<CreateMessageResult, McpError>> + Send + '_>> {
        let caps = self.client_registry.capabilities(&self.session_id);
        if let Err(error) = ReverseRequest::Sampling.check_declared(caps.as_ref()) {
            return Box::pin(async { Err(error) });
        }
        Box::pin(async move {
            match self
                .send_and_await(IpcClientRequest::CreateMessage { params: request })
                .await?
            {
                IpcClientResponse::CreateMessage { result } => Ok(result),
                IpcClientResponse::Error { message } => {
                    Err(McpError::internal_error(message, None))
                }
                other => Err(McpError::internal_error(
                    format!("unexpected IPC response: {other:?}"),
                    None,
                )),
            }
        })
    }
}

// ──────────────────────── Daemon and connections ─────────────────────────────

/// What every request is answered from, whichever connection it came on.
struct Daemon {
    auth_token: Arc<str>,
    engine: Arc<Engine>,
    config_path: PathBuf,
    client_registry: Arc<ClientRegistry>,
    http: Arc<HttpState>,
    /// Who started this daemon, read once when it started.
    ownership: ipc::DaemonOwnershipMode,
    /// [`ipc::OperatorSnapshot::started_id`].
    started_id: u64,
    /// Triggered to stop the daemon once running calls finish.
    stop: CancellationToken,
}

/// One IPC connection. Only `Register` changes it.
struct Connection {
    daemon: Arc<Daemon>,
    /// Session ID assigned during Register (for auto-deregister on disconnect).
    session_id: Option<String>,
    /// Receiver for reverse requests from the daemon bridge. Created during
    /// Register, consumed by the IPC loop to forward reverse requests to the
    /// proxy client. See `DaemonBridge` for the sender side.
    reverse_request_rx: Option<ReverseRequestRx>,
}

impl Connection {
    fn new(daemon: Arc<Daemon>) -> Self {
        Self {
            daemon,
            session_id: None,
            reverse_request_rx: None,
        }
    }

    /// Register this connection's client, ending the session it had before.
    async fn register(
        &mut self,
        protocol_version: u16,
        client_id: &str,
        client_info: &Option<String>,
        adapter_version: &Option<String>,
        host: &Option<plug_core::downstream_identity::ClientHost>,
        link_target: &Option<String>,
    ) -> IpcResponse {
        let daemon = Arc::clone(&self.daemon);
        if protocol_version != plug_core::ipc::IPC_PROTOCOL_VERSION {
            return IpcResponse::error(
                ipc::IpcErrorCode::ProtocolVersionUnsupported,
                format!(
                    "daemon supports IPC protocol v{}, got v{}",
                    plug_core::ipc::IPC_PROTOCOL_VERSION,
                    protocol_version
                ),
            );
        }
        let previous_session_id = self.session_id.take();
        let registration = daemon.client_registry.register_hosted(
            client_id.to_string(),
            client_info.clone(),
            adapter_version.clone(),
            host.clone(),
        );
        daemon
            .client_registry
            .set_link_target(&registration.session_id, link_target.as_deref());
        if let Some(ref replaced_session_id) = registration.replaced_session_id {
            tracing::info!(
                client_id = %client_id,
                replaced_session_id = %replaced_session_id,
                new_session_id = %registration.session_id,
                "client transport session replaced"
            );
            daemon
                .engine
                .tool_router()
                .end_downstream_session(EndedSession::Ipc {
                    session_id: replaced_session_id,
                    // The new registration holds the same client id.
                    connector: ConnectorAfter::StillRegistered,
                })
                .await;
        }
        // One registration per connection: one this connection made
        // earlier for another client id ends now.
        if let Some(previous) = previous_session_id
            && registration.replaced_session_id.as_ref() != Some(&previous)
        {
            end_ipc_session(&daemon, &previous).await;
        }
        let session_id = registration.session_id;
        self.session_id = Some(session_id.clone());

        // Create reverse-request channel and register the daemon bridge
        // so upstream servers can forward elicitation/sampling requests
        // to this IPC proxy client.
        let (reverse_tx, reverse_rx) = tokio::sync::mpsc::channel(8);
        let bridge = Arc::new(DaemonBridge {
            session_id: Arc::from(session_id.as_str()),
            reverse_request_tx: reverse_tx,
            client_registry: Arc::clone(&daemon.client_registry),
        });
        daemon.engine.tool_router().register_downstream_bridge(
            plug_core::notifications::NotificationTarget::Ipc {
                client_id: Arc::from(session_id.as_str()),
            },
            bridge,
        );
        self.reverse_request_rx = Some(reverse_rx);

        IpcResponse::Registered {
            protocol_version: plug_core::ipc::IPC_PROTOCOL_VERSION,
            client_id: client_id.to_string(),
            session_id,
            modern_downstream_enabled: daemon.engine.tool_router().modern_downstream_enabled(),
            cancellation_capability: plug_core::ipc::IpcCancellationCapability::new(
                registration.cancellation_capability,
            ),
            request_ceiling_ms: plug_core::ipc::proxy_request_ceiling(&daemon.engine.config())
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        }
    }
}

/// Requests tagged with `ipc_id` on a registered connection, dispatching on
/// their own tasks. Each task returns the response for the loop to write.
#[derive(Default)]
struct InFlight {
    tasks: tokio::task::JoinSet<IpcResponse>,
    ids: std::collections::HashMap<tokio::task::Id, u64>,
}

/// Reverse requests written to the proxy and awaiting its reply, by id. The
/// proxy tags each reply with the id as `reverse_id`.
type PendingReverse =
    std::collections::HashMap<u64, tokio::sync::oneshot::Sender<IpcClientResponse>>;

/// Handle a single IPC connection: read requests, dispatch, send responses.
///
/// Auto-deregisters any session created via `Register` when the connection closes
/// (clean EOF, error, or idle timeout).
async fn handle_ipc_connection(
    stream: tokio::net::UnixStream,
    mut connection: Connection,
) -> anyhow::Result<()> {
    // Plug.app stops connectors with SIGSTOP while it swaps the daemon, so
    // a reply that finishes during the shutdown drain has to fit in the
    // kernel buffer; the macOS default of 8 KB is smaller than most replies.
    if let Err(error) = socket2::SockRef::from(&stream).set_send_buffer_size(IPC_SEND_BUFFER) {
        tracing::debug!(%error, "could not enlarge the IPC send buffer");
    }
    let (reader, mut writer) = stream.into_split();
    let mut reader = FrameReader::new(reader);
    let mut in_flight = InFlight::default();
    let daemon = Arc::clone(&connection.daemon);

    let result = handle_ipc_loop(&mut reader, &mut writer, &mut connection, &mut in_flight).await;

    // Requests still dispatching have nowhere to send a reply. Cancel any
    // upstream calls owned by this session so dropping a local client stops
    // upstream work instead of waiting for its full timeout, then drain the
    // tasks before releasing the session. Dropping the reverse-request receiver
    // first makes any elicitation or sampling they start fail at once instead
    // of waiting on a proxy that is gone. On daemon shutdown they are aborted.
    connection.reverse_request_rx = None;
    if let Some(session_id) = connection.session_id.as_deref() {
        daemon.engine.tool_router().cancel_calls_for_session(
            session_id,
            Some("downstream IPC client disconnected".to_string()),
        );
    }
    loop {
        tokio::select! {
            biased;
            _ = daemon.engine.cancel_token().cancelled() => {
                in_flight.tasks.abort_all();
                while in_flight.tasks.join_next().await.is_some() {}
                break;
            }
            joined = in_flight.tasks.join_next() => {
                if joined.is_none() {
                    break;
                }
            }
        }
    }

    if let Some(session_id) = connection.session_id.take() {
        end_ipc_session(&daemon, &session_id).await;
    }

    result
}

/// Take `session_id` out of the registry and release what the router holds
/// for it. A session a newer registration already replaced was released
/// then; what is released again here is only what it picked up since.
async fn end_ipc_session(daemon: &Daemon, session_id: &str) {
    let last_of_client = daemon.client_registry.deregister(session_id);
    let connector = match last_of_client.as_deref() {
        Some(client_id) => ConnectorAfter::Gone { client_id },
        None => ConnectorAfter::StillRegistered,
    };
    daemon
        .engine
        .tool_router()
        .end_downstream_session(EndedSession::Ipc {
            session_id,
            connector,
        })
        .await;
}

type BroadcastRecv = Result<
    plug_core::notifications::ProtocolNotification,
    tokio::sync::broadcast::error::RecvError,
>;

/// Something a connection writes without the proxy asking for it.
enum Push {
    /// The reply of a request that dispatched on its own task.
    Reply(Result<(tokio::task::Id, IpcResponse), tokio::task::JoinError>),
    Logging(BroadcastRecv),
    Control(BroadcastRecv),
    /// The modern downstream gate may have changed.
    ModernGate,
    Reverse(
        IpcClientRequest,
        tokio::sync::oneshot::Sender<IpcClientResponse>,
    ),
}

type NotificationRx =
    tokio::sync::broadcast::Receiver<plug_core::notifications::ProtocolNotification>;

/// Every source of [`Push`]es on one connection. Notifications and gate
/// changes start once the connection registers; a connection that never
/// registers is sent only its replies.
struct Pushes {
    log_rx: Option<NotificationRx>,
    ctrl_rx: Option<NotificationRx>,
    /// The router outlives the connection, so the sender never closes under it.
    gate_rx: tokio::sync::watch::Receiver<bool>,
    last_modern_gate: bool,
    pending_reverse: PendingReverse,
}

impl Pushes {
    fn new(router: &ToolRouter) -> Self {
        let mut gate_rx = router.watch_modern_downstream();
        let last_modern_gate = *gate_rx.borrow_and_update();
        Self {
            log_rx: None,
            ctrl_rx: None,
            gate_rx,
            last_modern_gate,
            pending_reverse: PendingReverse::new(),
        }
    }

    fn subscribed(&self) -> bool {
        self.log_rx.is_some()
    }

    fn subscribe(&mut self, router: &ToolRouter) {
        self.log_rx = Some(router.subscribe_logging());
        self.ctrl_rx = Some(router.subscribe_notifications());
    }

    /// The next push. Cancellation-safe, so it can sit in a `select!` beside
    /// the frame reader. A reverse-request channel that closes is set to
    /// `None`: its bridge is gone.
    async fn next(
        &mut self,
        in_flight: &mut InFlight,
        reverse_rx: &mut Option<ReverseRequestRx>,
    ) -> Push {
        let mut gate_open = self.subscribed();
        loop {
            tokio::select! {
                biased;
                reverse = recv_reverse(reverse_rx) => match reverse {
                    Some((request, reply)) => return Push::Reverse(request, reply),
                    None => *reverse_rx = None,
                },
                Some(joined) = in_flight.tasks.join_next_with_id(), if !in_flight.tasks.is_empty() => {
                    return Push::Reply(joined);
                }
                recv = recv_if_subscribed(&mut self.log_rx) => return Push::Logging(recv),
                recv = recv_if_subscribed(&mut self.ctrl_rx) => return Push::Control(recv),
                changed = self.gate_rx.changed(), if gate_open => match changed {
                    Ok(()) => return Push::ModernGate,
                    Err(_) => gate_open = false,
                },
            }
        }
    }

    /// A notification already queued, logging first, or `None` when nothing is.
    fn queued(&mut self) -> Option<Push> {
        if let Some(recv) = self.log_rx.as_mut().and_then(queued) {
            return Some(Push::Logging(recv));
        }
        self.ctrl_rx.as_mut().and_then(queued).map(Push::Control)
    }

    /// Write `push`, unless it is a notification `listener` may not be told.
    async fn deliver(
        &mut self,
        push: Push,
        writer: &mut tokio::net::unix::OwnedWriteHalf,
        in_flight_ids: &mut std::collections::HashMap<tokio::task::Id, u64>,
        listener: Listener<'_>,
    ) -> anyhow::Result<()> {
        match push {
            Push::Reply(joined) => write_in_flight_reply(writer, in_flight_ids, joined).await,
            Push::Logging(recv) if may_tell(listener, &recv) => {
                send_ipc_logging_notification(writer, recv).await
            }
            Push::Control(recv) if may_tell(listener, &recv) => {
                send_ipc_control_notification(writer, recv, listener.1).await
            }
            Push::Logging(_) | Push::Control(_) => Ok(()),
            Push::ModernGate => {
                let enabled = *self.gate_rx.borrow_and_update();
                if enabled != self.last_modern_gate {
                    ipc::send_response(
                        writer,
                        &IpcResponse::ModernDownstreamGateChanged { enabled },
                    )
                    .await?;
                    self.last_modern_gate = enabled;
                }
                Ok(())
            }
            Push::Reverse(request, reply) => {
                send_reverse_request(writer, &mut self.pending_reverse, request, reply).await
            }
        }
    }
}

/// Inner loop for IPC connection handling.
///
/// Untagged requests run one at a time: the loop
/// dispatches each inline and writes its reply before taking the next. On a
/// registered connection, a request tagged with `ipc_id` dispatches on its own
/// task (see `InFlight`) and the loop keeps reading, so one slow call does not
/// hold up the proxy's other requests. Every frame is still written by this
/// loop, so a chunked reply goes out whole and never interleaves.
async fn handle_ipc_loop(
    reader: &mut FrameReader,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    connection: &mut Connection,
    in_flight: &mut InFlight,
) -> anyhow::Result<()> {
    let daemon = Arc::clone(&connection.daemon);
    let cancel = daemon.engine.cancel_token();
    let mut pushes = Pushes::new(daemon.engine.tool_router());
    // Frames read while an inline request was dispatching, in arrival order.
    let mut deferred: std::collections::VecDeque<anyhow::Result<Option<Vec<u8>>>> =
        std::collections::VecDeque::new();
    let permits = Arc::new(tokio::sync::Semaphore::new(
        ipc::MAX_CONCURRENT_REQUESTS_PER_CONNECTION,
    ));

    loop {
        // After registration, subscribe to notification channels for push
        // delivery and move frame reads onto the cancellation-safe reader.
        if connection.session_id.is_some() && !pushes.subscribed() {
            pushes.subscribe(daemon.engine.tool_router());
            reader.ensure_multiplexed();
        }

        // Proxy connections (those that have Registered) are long-lived and should
        // not be subject to the idle timeout. Short-lived admin/query connections use
        // the timeout to reclaim resources.
        let frame = if let Some(deferred_frame) = deferred.pop_front() {
            deferred_frame
        } else if pushes.subscribed() {
            'select: loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        flush_finished_replies(writer, in_flight).await;
                        return Ok(());
                    }
                    push = pushes.next(in_flight, &mut connection.reverse_request_rx) => {
                        pushes.deliver(push, writer, &mut in_flight.ids, connection.listener()).await?;
                    }
                    result = reader.next() => break 'select result,
                }
            }
        } else {
            tokio::select! {
                _ = cancel.cancelled() => break,
                result = tokio::time::timeout(CONNECTION_IDLE_TIMEOUT, reader.next()) => {
                    match result {
                        Ok(result) => result,
                        Err(_) => {
                            tracing::debug!("IPC connection idle timeout");
                            break;
                        }
                    }
                }
            }
        };

        let frame = match frame {
            Ok(Some(data)) => data,
            Ok(None) => break, // clean EOF
            Err(e) => {
                tracing::debug!(error = %e, "IPC frame read error");
                let resp = IpcResponse::error("FRAME_ERROR", "malformed frame");
                ipc::send_response(writer, &resp).await.ok();
                break;
            }
        };

        let ids = ipc::FrameIds::peek(&frame);
        if let Some(reverse_id) = ids.reverse_id {
            deliver_reverse_reply(&mut pushes.pending_reverse, reverse_id, &frame);
            continue;
        }

        let request: IpcRequest = match serde_json::from_slice(&frame) {
            Ok(req) => req,
            Err(e) => {
                tracing::debug!(error = %e, "IPC parse error");
                let resp = protocol_parse_error_response(&frame).unwrap_or_else(|| {
                    IpcResponse::error(ipc::IpcErrorCode::ParseError, "invalid request format")
                });
                ipc::send_chunked_response_with_id(writer, ids.ipc_id, &resp)
                    .await
                    .ok();
                break;
            }
        };

        if let Some(provided) = request.auth_token()
            && !plug_core::auth::verify_auth_token(provided, &daemon.auth_token)
        {
            let resp = IpcResponse::error("AUTH_FAILED", "invalid auth token");
            ipc::send_chunked_response_with_id(writer, ids.ipc_id, &resp).await?;
            continue;
        }

        if let Some(ipc_id) = ids.ipc_id
            && connection.session_id.is_some()
            && !request.runs_inline()
        {
            let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                let busy = IpcResponse::error(
                    ipc::IpcErrorCode::Busy,
                    format!(
                        "this connection already has {} requests running; retry",
                        ipc::MAX_CONCURRENT_REQUESTS_PER_CONNECTION
                    ),
                );
                ipc::send_chunked_response_with_id(writer, Some(ipc_id), &busy).await?;
                continue;
            };
            let daemon = Arc::clone(&daemon);
            let session_id = connection.session_id.clone();
            let handle = in_flight.tasks.spawn(async move {
                let _permit = permit;
                dispatch(&daemon, session_id.as_deref(), &request).await
            });
            in_flight.ids.insert(handle.id(), ipc_id);
            continue;
        }

        let response = if let IpcRequest::Register {
            protocol_version,
            client_id,
            client_info,
            adapter_version,
            host,
            link_target,
        } = &request
        {
            connection
                .register(
                    *protocol_version,
                    client_id,
                    client_info,
                    adapter_version,
                    host,
                    link_target,
                )
                .await
        } else {
            // A tools/call may make the upstream send reverse requests
            // (elicitation, sampling) through the DaemonBridge, which are
            // serviced while it runs. Keep reading too, once reads are
            // cancellation-safe: replies to reverse requests are routed at
            // once, everything else waits in `deferred` for its turn. Without
            // this an inline request that triggers elicitation could never
            // read its reply.
            let mut read_ahead = pushes.subscribed();
            let session_id = connection.session_id.as_deref();
            let mut dispatching = std::pin::pin!(dispatch(&daemon, session_id, &request));
            loop {
                tokio::select! {
                    biased;
                    response = &mut dispatching => break response,
                    push = pushes.next(in_flight, &mut connection.reverse_request_rx) => {
                        pushes
                            .deliver(push, writer, &mut in_flight.ids, (&daemon, session_id))
                            .await?;
                    }
                    next = reader.next(), if read_ahead => match next {
                        Ok(Some(frame)) => match ipc::FrameIds::peek(&frame).reverse_id {
                            Some(reverse_id) => {
                                deliver_reverse_reply(&mut pushes.pending_reverse, reverse_id, &frame);
                            }
                            None => deferred.push_back(Ok(Some(frame))),
                        },
                        end => {
                            read_ahead = false;
                            deferred.push_back(end);
                        }
                    },
                }
            }
        };

        ipc::send_chunked_response_with_id(writer, ids.ipc_id, &response).await?;

        if matches!(
            request,
            IpcRequest::Operator {
                request: OperatorRequest::Shutdown,
                ..
            }
        ) {
            // This connection stays up, like every other, while calls drain.
            daemon.stop.cancel();
        }

        // Send what queued while the request dispatched.
        while let Some(push) = pushes.queued() {
            pushes
                .deliver(push, writer, &mut in_flight.ids, connection.listener())
                .await?;
        }
    }

    Ok(())
}

/// Send buffer for an IPC connection. Memory is only committed as data
/// queues, and macOS caps socket buffers at 8 MB.
const IPC_SEND_BUFFER: usize = 4 * 1024 * 1024;

/// How long a cancelled connection waits for request tasks to finish and
/// their replies to be written.
const REPLY_FLUSH_WINDOW: Duration = Duration::from_millis(250);

/// Shutdown cancels only after running tool calls drain, so a request task can
/// hold a finished reply, or be a moment from one, when the connection is
/// cancelled. Write those replies before the connection closes. Tasks still
/// running after the window are aborted by the caller.
async fn flush_finished_replies(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    in_flight: &mut InFlight,
) {
    let _ = tokio::time::timeout(REPLY_FLUSH_WINDOW, async {
        while let Some(joined) = in_flight.tasks.join_next_with_id().await {
            write_in_flight_reply(writer, &mut in_flight.ids, joined).await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await;
}

/// Write the reply of a request that dispatched on its own task, tagged with
/// the `ipc_id` it arrived with. A task that panicked answers with an error,
/// so the proxy's waiter never hangs on it.
async fn write_in_flight_reply(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    ids: &mut std::collections::HashMap<tokio::task::Id, u64>,
    joined: Result<(tokio::task::Id, IpcResponse), tokio::task::JoinError>,
) -> anyhow::Result<()> {
    let (task_id, response) = match joined {
        Ok((task_id, response)) => (task_id, response),
        Err(error) => {
            tracing::error!(error = %error, "IPC request task failed");
            (
                error.id(),
                IpcResponse::error("INTERNAL_ERROR", "request handler failed"),
            )
        }
    };
    let Some(ipc_id) = ids.remove(&task_id) else {
        return Ok(());
    };
    ipc::send_chunked_response_with_id(writer, Some(ipc_id), &response).await
}

type ReverseRequestRx = tokio::sync::mpsc::Receiver<(
    IpcClientRequest,
    tokio::sync::oneshot::Sender<IpcClientResponse>,
)>;

/// The next notification once subscribed; pends forever before then.
async fn recv_if_subscribed<T: Clone>(
    rx: &mut Option<tokio::sync::broadcast::Receiver<T>>,
) -> Result<T, tokio::sync::broadcast::error::RecvError> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// The next reverse request once the session has a bridge; pends forever
/// without one. `None` means the bridge is gone.
async fn recv_reverse(
    rx: &mut Option<ReverseRequestRx>,
) -> Option<(
    IpcClientRequest,
    tokio::sync::oneshot::Sender<IpcClientResponse>,
)> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// A notification already queued, as `recv` would have returned it, or
/// `None` when nothing is.
fn queued<T: Clone>(
    rx: &mut tokio::sync::broadcast::Receiver<T>,
) -> Option<Result<T, tokio::sync::broadcast::error::RecvError>> {
    use tokio::sync::broadcast::error::{RecvError, TryRecvError};
    match rx.try_recv() {
        Ok(value) => Some(Ok(value)),
        Err(TryRecvError::Lagged(skipped)) => Some(Err(RecvError::Lagged(skipped))),
        Err(TryRecvError::Empty | TryRecvError::Closed) => None,
    }
}

/// Whose connection a push is written to: the daemon and the session.
type Listener<'a> = (&'a Daemon, Option<&'a str>);

/// Whether this connection's client may be sent what `recv` holds. See
/// [`plug_core::proxy::ToolRouter::client_may_be_told`].
fn may_tell((daemon, session_id): Listener<'_>, recv: &BroadcastRecv) -> bool {
    let Ok(notification) = recv else {
        return true;
    };
    let key = session_id.and_then(|session_id| daemon.client_registry.client_key(session_id));
    daemon
        .engine
        .tool_router()
        .client_may_be_told(key.as_deref(), notification)
}

impl Connection {
    /// Who [`may_tell`] is asked about on this connection.
    fn listener(&self) -> Listener<'_> {
        (&self.daemon, self.session_id.as_deref())
    }
}

/// Send a logging notification to the IPC client, handling broadcast
/// errors. A failed write is returned, so a dead connection ends at once.
async fn send_ipc_logging_notification(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    recv: BroadcastRecv,
) -> anyhow::Result<()> {
    use plug_core::notifications::ProtocolNotification;
    use tokio::sync::broadcast::error::RecvError;

    let params = match recv {
        Ok(ProtocolNotification::LoggingMessage { params }) => serde_json::to_value(params),
        // Only logging is sent on this channel.
        Ok(_) | Err(RecvError::Closed) => return Ok(()),
        Err(RecvError::Lagged(skipped)) => {
            tracing::warn!(skipped, "IPC logging notification lagged");
            serde_json::to_value(ProtocolNotification::lagged_logging_params(skipped))
        }
    };
    let notification = IpcResponse::LoggingNotification {
        params: params.unwrap_or_default(),
    };
    ipc::send_response(writer, &notification).await?;
    Ok(())
}

/// Forward a reverse request from the `DaemonBridge` to the proxy.
///
/// Writes it as a `DaemonToProxyMessage::ReverseRequest` and parks the
/// bridge's reply channel under the request id. The proxy answers with an
/// `IpcClientResponse` carrying that id as `reverse_id`, which the connection
/// loop hands to `deliver_reverse_reply`; other requests keep flowing while
/// the proxy works on it.
async fn send_reverse_request(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    pending: &mut PendingReverse,
    request: IpcClientRequest,
    response_tx: tokio::sync::oneshot::Sender<IpcClientResponse>,
) -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static REVERSE_REQUEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    let id = REVERSE_REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    let msg = ipc::DaemonToProxyMessage::ReverseRequest {
        id,
        request: Box::new(request),
    };

    // A caller that gave up has no use for its reply.
    pending.retain(|_, waiter| !waiter.is_closed());
    pending.insert(id, response_tx);
    tracing::debug!(
        reverse_request_id = id,
        "sending reverse request to IPC proxy"
    );
    ipc::send_daemon_message(writer, &msg).await
}

/// Hand the proxy's reply for reverse request `reverse_id` to its waiter.
fn deliver_reverse_reply(pending: &mut PendingReverse, reverse_id: u64, frame: &[u8]) {
    let response = match serde_json::from_slice::<IpcClientResponse>(frame) {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "invalid IPC reverse-request response");
            IpcClientResponse::Error {
                message: format!("invalid reverse-request response: {e}"),
            }
        }
    };
    match pending.remove(&reverse_id) {
        Some(tx) => {
            let _ = tx.send(response);
        }
        None => tracing::debug!(
            reverse_request_id = reverse_id,
            "late reverse-request reply"
        ),
    }
}

fn current_daemon_executable() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|path| std::fs::canonicalize(path).ok())
}

/// Answer one request from `session`, the session its connection registered.
async fn dispatch(daemon: &Daemon, session: Option<&str>, request: &IpcRequest) -> IpcResponse {
    if let Some(session_id) = request.connection_session_id()
        && let Some(refusal) = reject_unowned_session(daemon, session, session_id)
    {
        return refusal;
    }
    match request {
        IpcRequest::Status => {
            let servers = daemon.engine.server_manager().server_statuses();
            IpcResponse::Status {
                servers,
                clients: daemon.client_registry.count(),
                uptime_secs: daemon.engine.uptime().as_secs(),
                runtime_version: env!("CARGO_PKG_VERSION").to_string(),
                resource_subscriptions: daemon.engine.tool_router().active_subscription_count(),
            }
        }
        IpcRequest::OperatorHandshake { .. } => IpcResponse::OperatorHandshake {
            handshake: plug_core::ipc::OperatorHandshake::new(
                env!("CARGO_PKG_VERSION").to_string(),
                current_daemon_executable(),
                daemon.ownership,
            ),
        },
        IpcRequest::Operator { request, .. } => dispatch_operator(request, daemon).await,
        IpcRequest::Register { .. } => unreachable!("the connection answers its own Register"),

        IpcRequest::UpdateSession {
            session_id,
            client_info,
        } => {
            if daemon
                .client_registry
                .update_client_info(session_id, client_info.clone())
            {
                tracing::info!(
                    session_id = %session_id,
                    client_info = %client_info,
                    "session updated with client info"
                );
                IpcResponse::Ok
            } else {
                IpcResponse::error("UNKNOWN_SESSION", "session not found")
            }
        }

        IpcRequest::Ping { .. } => IpcResponse::Pong,

        IpcRequest::ListTools => {
            let tool_router = daemon.engine.tool_router();
            let tools = tool_router.list_all_tools_with_risk();
            let config = daemon.engine.config();
            let ipc_tools = tools
                .into_iter()
                .map(|(server_id, tool, risk)| {
                    let upstream = tool_router
                        .server_manager()
                        .get_upstream_metadata(&server_id);
                    let own = tool_router.own_tool(tool.name.as_ref());
                    plug_core::ipc::IpcToolInfo {
                        own_name: own.as_ref().map(|(name, _)| name.clone()),
                        read_only: own.is_some_and(|(_, read_only)| read_only),
                        source: config
                            .servers
                            .get(&server_id)
                            .map(plug_core::ipc::IpcServerSourceInfo::from_config),
                        trust: plug_core::ipc::IpcTrustInfo::for_server(
                            &server_id,
                            config.servers.get(&server_id),
                        ),
                        risk: plug_core::ipc::IpcToolRiskInfo::from_annotations(
                            risk.upstream_declared.as_ref(),
                            risk.plug_inferred.as_ref(),
                            risk.effective.as_ref(),
                        ),
                        disabled: plug_core::tool_patterns::is_disabled_tool(
                            &config.disabled_tools,
                            tool.name.as_ref(),
                        ),
                        disabled_by_pattern: plug_core::tool_patterns::disabling_wildcard(
                            &config.disabled_tools,
                            tool.name.as_ref(),
                        ),
                        name: tool.name.to_string(),
                        server_id,
                        description: tool.description.map(|d| d.to_string()),
                        title: tool.title.clone(),
                        icons: tool.icons.clone(),
                        upstream,
                    }
                })
                .collect();
            IpcResponse::Tools { tools: ipc_tools }
        }
        IpcRequest::ListLiveSessions => IpcResponse::LiveSessions {
            sessions: plug_core::ipc::live_sessions(
                daemon.client_registry.list_live_sessions(),
                &daemon.http.sessions,
            ),
        },
        IpcRequest::Capabilities { session_id } => {
            // Capabilities are negotiated once per session and never
            // revisited, so answering from a catalog that is still filling
            // would tell a client the daemon has no tools and leave it with no
            // way to learn otherwise. This is the one answer that must not be
            // partial.
            daemon.engine.wait_until_ready().await;
            let caps = plug_core::dispatch::server_capabilities(
                daemon.engine.tool_router(),
                &mcp_dispatch::ipc_context(daemon, session_id, None),
            );
            match serde_json::to_value(caps) {
                Ok(capabilities) => IpcResponse::Capabilities { capabilities },
                Err(error) => {
                    IpcResponse::error(ipc::IpcErrorCode::SerializeError, error.to_string())
                }
            }
        }

        IpcRequest::ModernDownstreamGate { .. } => IpcResponse::ModernDownstreamGate {
            enabled: daemon.engine.tool_router().modern_downstream_enabled(),
        },

        IpcRequest::UpdateRoots { session_id, roots } => {
            match serde_json::from_value::<Vec<rmcp::model::Root>>(roots.clone()) {
                Ok(parsed_roots) => {
                    let target = plug_core::notifications::NotificationTarget::Ipc {
                        client_id: std::sync::Arc::from(session_id.as_str()),
                    };
                    if daemon
                        .engine
                        .tool_router()
                        .set_roots_for_target(target, parsed_roots)
                    {
                        daemon
                            .engine
                            .tool_router()
                            .forward_roots_list_changed_to_upstreams()
                            .await;
                    }
                    IpcResponse::Ok
                }
                Err(error) => IpcResponse::error("INVALID_ROOTS", error.to_string()),
            }
        }

        IpcRequest::UpdateCapabilities {
            session_id,
            capabilities,
        } => {
            if daemon
                .client_registry
                .update_capabilities(session_id, *capabilities.clone())
            {
                tracing::info!(
                    session_id = %session_id,
                    "session capabilities updated"
                );
                IpcResponse::Ok
            } else {
                IpcResponse::error("UNKNOWN_SESSION", "session not found")
            }
        }

        IpcRequest::RestoreResourceSubscriptions { session_id, uris } => {
            if uris.len() > ipc::MAX_RESTORED_SUBSCRIPTIONS {
                return IpcResponse::error(
                    "RESTORE_SUBSCRIPTIONS_TOO_LARGE",
                    format!(
                        "refusing to restore {} subscriptions (max {})",
                        uris.len(),
                        ipc::MAX_RESTORED_SUBSCRIPTIONS
                    ),
                );
            }
            let failures = daemon
                .engine
                .tool_router()
                .restore_subscriptions(
                    uris,
                    &plug_core::notifications::NotificationTarget::Ipc {
                        client_id: Arc::from(session_id.as_str()),
                    },
                    daemon.client_registry.client_key(session_id).as_deref(),
                )
                .await;
            if failures.is_empty() {
                IpcResponse::Ok
            } else {
                let preview: Vec<_> = failures.into_iter().take(8).collect();
                IpcResponse::error("RESTORE_SUBSCRIPTIONS_PARTIAL", preview.join("; "))
            }
        }

        IpcRequest::McpRequest {
            session_id,
            method,
            params,
            context,
        } => {
            dispatch_mcp_request(
                daemon,
                session_id,
                method,
                params.as_ref(),
                context.as_ref(),
            )
            .await
        }

        IpcRequest::CancelMcpRequest {
            session_id,
            client_id,
            cancellation_capability,
            request_id,
            reason,
        } => {
            // Cancellation intentionally arrives on a short-lived auxiliary
            // socket: the primary socket may be blocked waiting for the call
            // being cancelled. Authorize it against the active registry
            // binding instead of this connection's session field.
            if let Some(response) = reject_invalid_cancellation_identity(
                &daemon.client_registry,
                session_id,
                client_id,
                cancellation_capability,
            ) {
                return response;
            }

            let downstream = plug_core::proxy::DownstreamCallContext::ipc(
                session_id.as_str(),
                request_id.clone(),
                daemon.client_registry.client_type(session_id),
                Some(client_id),
            )
            .with_client_key(daemon.client_registry.client_key(session_id));
            daemon
                .engine
                .tool_router()
                .cancel_downstream_request(&downstream, reason.clone());
            IpcResponse::Ok
        }

        IpcRequest::AuthStatus => dispatch_auth_status(daemon).await,
    }
}

/// Reject a request naming a session this connection does not own
/// (`SESSION_MISMATCH`) or one a newer registration has replaced
/// (`SESSION_REPLACED`).
fn reject_unowned_session(
    daemon: &Daemon,
    session: Option<&str>,
    session_id: &str,
) -> Option<IpcResponse> {
    if session != Some(session_id) {
        return Some(IpcResponse::error(
            ipc::IpcErrorCode::SessionMismatch,
            "session_id does not match this connection",
        ));
    }
    if !daemon.client_registry.session_exists(session_id) {
        return Some(IpcResponse::error(
            ipc::IpcErrorCode::SessionReplaced,
            "session is no longer active for this client",
        ));
    }
    None
}

fn reject_invalid_cancellation_identity(
    registry: &ClientRegistry,
    session_id: &str,
    client_id: &str,
    cancellation_capability: &plug_core::ipc::IpcCancellationCapability,
) -> Option<IpcResponse> {
    if !registry.session_exists(session_id) {
        return Some(IpcResponse::error(
            ipc::IpcErrorCode::SessionReplaced,
            "session is no longer active for this client",
        ));
    }
    if registry.client_id(session_id).as_deref() != Some(client_id) {
        return Some(IpcResponse::error(
            "CLIENT_MISMATCH",
            "session_id is not owned by client_id",
        ));
    }
    if !registry
        .cancellation_capability_matches(session_id, cancellation_capability.expose_secret())
    {
        return Some(IpcResponse::error(
            "INVALID_CANCELLATION_CAPABILITY",
            "cancellation capability is invalid",
        ));
    }
    None
}

fn protocol_parse_error_response(frame: &[u8]) -> Option<IpcResponse> {
    let value: serde_json::Value = serde_json::from_slice(frame).ok()?;
    match value.get("type").and_then(serde_json::Value::as_str) {
        Some("Register")
            if value.get("protocol_version").is_none() || value.get("client_id").is_none() =>
        {
            Some(IpcResponse::error(
                ipc::IpcErrorCode::ProtocolVersionUnsupported,
                format!(
                    "daemon requires IPC protocol v{} registration fields",
                    plug_core::ipc::IPC_PROTOCOL_VERSION
                ),
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod parity_tests;
#[cfg(test)]
mod test_support;

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixListener;

    #[test]
    fn reported_daemon_executable_is_canonical() {
        let expected = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(current_daemon_executable(), Some(expected));
    }

    #[test]
    fn cancellation_identity_cannot_cross_client_boundary() {
        let registry = ClientRegistry::new();
        let first = registry.register("first-client".to_string(), Some("client".to_string()), None);
        let second = registry.register(
            "second-client".to_string(),
            Some("client".to_string()),
            None,
        );

        assert!(
            reject_invalid_cancellation_identity(
                &registry,
                &first.session_id,
                "first-client",
                &plug_core::ipc::IpcCancellationCapability::new(
                    first.cancellation_capability.clone(),
                ),
            )
            .is_none()
        );
        let error = reject_invalid_cancellation_identity(
            &registry,
            &first.session_id,
            "second-client",
            &plug_core::ipc::IpcCancellationCapability::new(second.cancellation_capability.clone()),
        )
        .expect("second client must not cancel first client's request");
        assert!(matches!(
            error,
            IpcResponse::Error { ref code, .. } if code == "CLIENT_MISMATCH"
        ));
        assert!(
            reject_invalid_cancellation_identity(
                &registry,
                &second.session_id,
                "second-client",
                &plug_core::ipc::IpcCancellationCapability::new(second.cancellation_capability,),
            )
            .is_none()
        );

        let forged = reject_invalid_cancellation_identity(
            &registry,
            &first.session_id,
            "first-client",
            &plug_core::ipc::IpcCancellationCapability::new("forged".to_string()),
        )
        .expect("enumerated ids without capability must fail");
        assert!(matches!(
            forged,
            IpcResponse::Error { ref code, .. } if code == "INVALID_CANCELLATION_CAPABILITY"
        ));
    }

    #[tokio::test]
    async fn list_live_sessions_includes_http_sessions_when_daemon_owns_http() {
        let temp = plug_core::paths::test::scratch("daemon-test");
        let config_path = temp.join("config.toml");
        std::fs::write(&config_path, "").expect("write config");
        let daemon = auth_status_test_daemon(config_path);
        let session_id = daemon.http.sessions.create_session().expect("session");
        daemon
            .http
            .sessions
            .set_client_type(&session_id, plug_core::types::ClientType::ClaudeDesktop)
            .expect("set client type");

        let response = dispatch(&daemon, None, &IpcRequest::ListLiveSessions).await;
        let IpcResponse::LiveSessions { sessions } = response else {
            panic!("expected live sessions response");
        };

        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].transport,
            plug_core::ipc::LiveSessionTransport::Http
        );
        assert_eq!(
            sessions[0].client_type,
            plug_core::types::ClientType::ClaudeDesktop
        );
    }

    #[test]
    fn parse_error_for_legacy_register_maps_to_protocol_error() {
        let frame = serde_json::to_vec(&serde_json::json!({
            "type": "Register",
            "client_info": "claude-code"
        }))
        .unwrap();

        let response = protocol_parse_error_response(&frame).unwrap();
        assert!(matches!(
            response,
            IpcResponse::Error { ref code, .. } if code == "PROTOCOL_VERSION_UNSUPPORTED"
        ));
    }

    #[test]
    fn ping_includes_the_session_id_on_the_wire() {
        let request = IpcRequest::Ping {
            session_id: "session-123".to_string(),
        };
        let json = serde_json::to_value(request).unwrap();
        assert_eq!(json["type"], "Ping");
        assert_eq!(json["session_id"], "session-123");
    }

    #[tokio::test]
    async fn reverse_requests_require_the_matching_capability() {
        let registry = Arc::new(ClientRegistry::new());
        let registration =
            registry.register("test-client".to_string(), Some("test".to_string()), None);
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let bridge = DaemonBridge {
            session_id: Arc::from(registration.session_id.as_str()),
            reverse_request_tx: tx,
            client_registry: Arc::clone(&registry),
        };
        let elicitation: ElicitRequestParams = serde_json::from_value(serde_json::json!({
            "message": "test",
            "requestedSchema": {"type": "object", "properties": {}}
        }))
        .unwrap();
        let sampling: CreateMessageRequestParams = serde_json::from_value(serde_json::json!({
            "messages": [{"role": "user", "content": {"type": "text", "text": "hello"}}],
            "maxTokens": 100
        }))
        .unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            let err = bridge
                .create_elicitation(elicitation.clone())
                .await
                .unwrap_err();
            assert!(err.message.contains("does not support elicitation"));
            let err = bridge.create_message(sampling.clone()).await.unwrap_err();
            assert!(err.message.contains("does not support sampling"));
            assert!(rx.try_recv().is_err());

            registry.update_capabilities(
                &registration.session_id,
                serde_json::from_value(serde_json::json!({"elicitation": {}})).unwrap(),
            );
            let err = bridge.create_message(sampling.clone()).await.unwrap_err();
            assert!(err.message.contains("does not support sampling"));
            let (result, ()) =
                tokio::join!(bridge.create_elicitation(elicitation.clone()), async {
                    let (request, reply) = rx.recv().await.unwrap();
                    assert!(matches!(
                        request,
                        IpcClientRequest::CreateElicitation { .. }
                    ));
                    reply
                        .send(IpcClientResponse::Error {
                            message: "elicitation declined".into(),
                        })
                        .unwrap();
                });
            assert_eq!(result.unwrap_err().message, "elicitation declined");

            registry.update_capabilities(
                &registration.session_id,
                serde_json::from_value(serde_json::json!({"sampling": {}})).unwrap(),
            );
            let err = bridge.create_elicitation(elicitation).await.unwrap_err();
            assert!(err.message.contains("does not support elicitation"));
            let (result, ()) = tokio::join!(bridge.create_message(sampling), async {
                let (request, reply) = rx.recv().await.unwrap();
                assert!(matches!(request, IpcClientRequest::CreateMessage { .. }));
                reply
                    .send(IpcClientResponse::Error {
                        message: "sampling declined".into(),
                    })
                    .unwrap();
            });
            assert_eq!(result.unwrap_err().message, "sampling declined");
        })
        .await
        .expect("reverse requests should complete");
    }

    #[tokio::test]
    async fn ipc_tools_call_echo_round_trips() {
        let mut harness = IpcTestHarness::start("echo").await;
        let resp = harness
            .call_tool("Mock__echo", serde_json::json!({ "input": "ipc-hello" }))
            .await;
        // Tear down before asserting so a failed assertion can't orphan the engine
        // or mock subprocess (Drop is the backstop; this is the clean path).
        harness.shutdown().await;
        let IpcResponse::McpResponse { payload } = resp else {
            panic!("expected McpResponse, got {resp:?}");
        };
        let text = payload["content"][0]["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("Called") && text.contains("ipc-hello"),
            "unexpected echo payload: {payload}"
        );
    }

    /// An elicitation or sampling request arriving while a registered
    /// connection is idle reaches the client without the client sending
    /// another frame first. The request goes straight into the connection's
    /// reverse-request channel, so the test covers only the idle loop's arm.
    #[tokio::test]
    async fn idle_registered_connection_services_reverse_request_without_new_client_frame() {
        let config = plug_core::config::Config::default();
        let engine = Engine::new(config);
        engine.start().await;

        let socket_path = plug_core::paths::test::scratch("idle-reverse").join("s.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind temp socket");
        let cancel = engine.cancel_token().clone();

        let session_id = "idle-reverse-session".to_string();

        // Pre-seed `session_id` and a hand-built reverse-request channel
        // directly on the initial context, bypassing a real `Register` call
        // (whose handler would create its own channel and discard ours).
        let (reverse_tx, reverse_rx) = tokio::sync::mpsc::channel(8);
        let mut connection = test_connection(&engine);
        connection.session_id = Some(session_id.clone());
        connection.reverse_request_rx = Some(reverse_rx);

        let server_task = tokio::spawn(async move {
            if let Ok((stream, _addr)) = listener.accept().await {
                let _ = handle_ipc_connection(stream, connection).await;
            }
        });

        let mut stream = tokio::net::UnixStream::connect(&socket_path)
            .await
            .expect("client connect");

        // One throwaway request: `log_rx`/`ctrl_rx` only get subscribed right
        // after a request completes while `connection.session_id` is already
        // `Some`, which is what routes the connection into the labeled
        // select loop this bug lives in for subsequent idling.
        write_ipc(&mut stream, &IpcRequest::Status).await;
        let status = read_ipc_response(&mut stream).await;
        assert!(
            matches!(status, IpcResponse::Status { .. }),
            "expected Status, got {status:?}"
        );

        // Inject a reverse request directly into the connection's channel.
        // No further client frame is sent before reading the pushed frame
        // below — that's the crux of the regression.
        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        let request = plug_core::ipc::IpcClientRequest::CreateElicitation {
            params: serde_json::from_value(serde_json::json!({
                "message": "idle test",
                "requestedSchema": { "type": "object", "properties": {} }
            }))
            .unwrap(),
        };
        reverse_tx
            .send((request, resp_tx))
            .await
            .expect("send reverse request into idle connection");

        let frame = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            plug_core::ipc::read_frame(&mut stream),
        )
        .await
        .expect("timed out waiting for the idle-time reverse request")
        .expect("read frame")
        .expect("unexpected EOF waiting for reverse request");

        let msg: plug_core::ipc::DaemonToProxyMessage =
            serde_json::from_slice(&frame).expect("decode DaemonToProxyMessage");
        let reverse_id = match msg {
            plug_core::ipc::DaemonToProxyMessage::ReverseRequest { id, request } => {
                assert!(
                    matches!(
                        *request,
                        plug_core::ipc::IpcClientRequest::CreateElicitation { .. }
                    ),
                    "expected CreateElicitation, got {request:?}"
                );
                id
            }
            other => panic!("expected ReverseRequest envelope, got {other:?}"),
        };

        // The reply carries the request's id and reaches the bridge waiter.
        let reply = IpcClientResponse::Error {
            message: "test reply".to_string(),
        };
        plug_core::ipc::write_frame(
            &mut stream,
            &plug_core::ipc::encode_reverse_response(reverse_id, &reply).unwrap(),
        )
        .await
        .expect("write reverse-request reply");
        let delivered = tokio::time::timeout(std::time::Duration::from_secs(10), resp_rx)
            .await
            .expect("reverse reply routed in time")
            .expect("reverse reply delivered");
        assert!(
            matches!(delivered, IpcClientResponse::Error { ref message } if message == "test reply"),
            "got {delivered:?}"
        );

        cancel.cancel();
        drop(stream);
        let _ = server_task.await;
        engine.shutdown().await;
    }

    /// A registered connection hears about a modern downstream gate change
    /// without sending another request.
    #[tokio::test]
    async fn registered_connection_is_pushed_modern_gate_changes() {
        let engine = Engine::new(plug_core::config::Config::default());
        engine.start().await;

        let socket_path = plug_core::paths::test::scratch("gate-push").join("s.sock");
        let listener = UnixListener::bind(&socket_path).expect("bind temp socket");
        let cancel = engine.cancel_token().clone();
        let mut connection = test_connection(&engine);
        connection.session_id = Some("gate-push-session".to_string());
        let server_task = tokio::spawn(async move {
            if let Ok((stream, _addr)) = listener.accept().await {
                let _ = handle_ipc_connection(stream, connection).await;
            }
        });

        let mut stream = tokio::net::UnixStream::connect(&socket_path)
            .await
            .expect("client connect");
        write_ipc(&mut stream, &IpcRequest::Status).await;
        let status = read_ipc_response(&mut stream).await;
        assert!(matches!(status, IpcResponse::Status { .. }), "{status:?}");

        for expected in [true, false] {
            engine.tool_router().set_modern_downstream_enabled(expected);
            let pushed = loop {
                let frame = tokio::time::timeout(
                    Duration::from_secs(5),
                    plug_core::ipc::read_frame(&mut stream),
                )
                .await
                .expect("timed out waiting for the gate push")
                .expect("read frame")
                .expect("unexpected EOF");
                let response: IpcResponse = serde_json::from_slice(&frame).expect("decode frame");
                if let IpcResponse::ModernDownstreamGateChanged { enabled } = response {
                    break enabled;
                }
            };
            assert_eq!(pushed, expected);
        }

        cancel.cancel();
        drop(stream);
        let _ = server_task.await;
        engine.shutdown().await;
    }

    /// An operator connection reads one reply per request, so a gate push
    /// before the reply would be taken for it. Only a registered connection
    /// is told.
    #[tokio::test]
    async fn only_a_registered_connection_is_pushed_gate_changes() {
        let engine = Engine::new(plug_core::config::Config::default());
        let router = engine.tool_router();
        let mut pushes = Pushes::new(router);
        let mut in_flight = InFlight::default();

        router.set_modern_downstream_enabled(true);
        let unregistered = tokio::time::timeout(
            Duration::from_millis(50),
            pushes.next(&mut in_flight, &mut None),
        )
        .await;
        assert!(unregistered.is_err(), "unregistered connection was pushed");

        pushes.subscribe(router);
        let push = tokio::time::timeout(
            Duration::from_secs(5),
            pushes.next(&mut in_flight, &mut None),
        )
        .await
        .expect("registered connection is pushed the change");
        assert!(matches!(push, Push::ModernGate));
    }

    /// Regression test for the frame-reader cancellation-safety fix.
    ///
    /// Writes a request frame in two pieces (with a deliberate gap between
    /// them) while flooding the daemon's logging broadcast channel, so the
    /// registered-client `select!` races several ready notification arms
    /// against a not-yet-complete frame read. Before the fix, `ipc::read_frame`
    /// was polled directly inside that `select!`; when a notification arm won
    /// the race while `read_frame` was parked mid-frame (e.g. having consumed
    /// only part of the 4-byte length prefix), the future was dropped and the
    /// already-consumed bytes were lost — the next read started mid-frame,
    /// desyncing the length-prefixed protocol and killing the connection with
    /// a spurious frame error. After the fix, frame reads go through a
    /// dedicated reader task feeding an `mpsc` channel, whose `recv()` is
    /// cancellation-safe, so this should round-trip cleanly. Without it the
    /// test fails with `frame too large`.
    #[tokio::test]
    async fn ipc_registered_client_survives_notification_flood_during_fragmented_frame() {
        let mut harness = IpcTestHarness::start("echo").await;

        let request = IpcRequest::McpRequest {
            session_id: harness.session_id.clone(),
            method: "tools/call".to_string(),
            params: Some(serde_json::json!({
                "name": "Mock__echo",
                "arguments": { "input": "fragmented-hello" }
            })),
            context: None,
        };
        let payload = serde_json::to_vec(&request).expect("serialize ipc request");
        let len = u32::try_from(payload.len()).expect("payload fits in u32");
        let len_bytes = len.to_be_bytes();

        harness
            .stream
            .write_all(&len_bytes[..2])
            .await
            .expect("write partial length prefix");
        harness.stream.flush().await.expect("flush partial write");

        // Give the daemon's connection task a chance to actually poll
        // `read_frame` and consume the 2 bytes already on the wire (parking
        // mid length-prefix, pending the remaining 2). Without this delay,
        // the notifications below could win the very first `select!` poll
        // before `read_frame` ever touches the socket, which would not
        // exercise the bug (nothing consumed yet, so nothing to lose).
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        // Flood the logging broadcast channel while the frame is mid-flight.
        // Each send makes the registered client's notification arm ready,
        // racing it against the still-incomplete frame read in the daemon's
        // `select!`. Uses `Error` level: the engine's default effective log
        // level is `Warning`, so anything below that is filtered out before
        // ever reaching the broadcast channel (see
        // `ToolRouter::route_upstream_logging_message`) and would not
        // actually race the frame read at all.
        for i in 0..5 {
            harness.engine.tool_router().route_upstream_logging_message(
                "test-server",
                rmcp::model::LoggingMessageNotificationParam::new(
                    rmcp::model::LoggingLevel::Error,
                    serde_json::json!(format!("flood-{i}")),
                ),
            );
        }

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        harness
            .stream
            .write_all(&len_bytes[2..])
            .await
            .expect("write remaining length prefix");
        harness
            .stream
            .write_all(&payload)
            .await
            .expect("write frame body");
        harness.stream.flush().await.expect("flush frame body");

        let resp = read_ipc_response(&mut harness.stream).await;
        harness.shutdown().await;

        let IpcResponse::McpResponse { payload } = resp else {
            panic!(
                "expected McpResponse after fragmented frame + notification flood, got: {resp:?}"
            );
        };
        let text = payload["content"][0]["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("Called") && text.contains("fragmented-hello"),
            "unexpected echo payload: {payload}"
        );
    }

    #[tokio::test]
    async fn ipc_tools_call_unknown_tool_returns_method_not_found() {
        let mut harness = IpcTestHarness::start("echo").await;
        let resp = harness
            .call_tool("Mock__does_not_exist", serde_json::json!({}))
            .await;
        harness.shutdown().await;
        // IPC encodes McpError as McpResponse-with-error payload.
        let IpcResponse::McpResponse { payload } = resp else {
            panic!("expected McpResponse error payload, got {resp:?}");
        };
        // ToolNotFound -> METHOD_NOT_FOUND (-32601).
        assert_eq!(
            payload["code"].as_i64(),
            Some(-32601),
            "unexpected error payload: {payload}"
        );
    }

    #[tokio::test]
    async fn tagged_requests_on_one_connection_run_concurrently() {
        let mut harness = IpcTestHarness::start_with_servers(slow_and_fast_servers()).await;
        let session_id = harness.session_id.clone();

        // The slow call goes first; the big (chunked) and small calls behind
        // it must not wait for it.
        write_tagged_ipc(
            &mut harness.stream,
            1,
            &tool_call_request(&session_id, "Slow__echo"),
        )
        .await;
        write_tagged_ipc(
            &mut harness.stream,
            2,
            &tool_call_request(&session_id, "Fast__chunked_text"),
        )
        .await;
        write_tagged_ipc(
            &mut harness.stream,
            3,
            &tool_call_request(&session_id, "Fast__echo"),
        )
        .await;

        let mut order = Vec::new();
        for _ in 0..3 {
            let (ipc_id, response) = read_tagged_reply(&mut harness.stream).await;
            let IpcResponse::McpResponse { payload } = response else {
                panic!("request {ipc_id} failed: {response:?}");
            };
            let text = payload["content"][0]["text"]
                .as_str()
                .expect("text content")
                .to_string();
            match ipc_id {
                1 => assert!(text.contains("\"Slow__echo\""), "{text}"),
                2 => assert_eq!(text.len(), 6 * 1024 * 1024),
                3 => assert!(text.contains("\"Fast__echo\""), "{text}"),
                other => panic!("unknown ipc_id {other}"),
            }
            order.push(ipc_id);
        }
        assert_eq!(
            order.last(),
            Some(&1),
            "the slow call finishes last: {order:?}"
        );

        // An untagged request on the same connection still gets a plain reply.
        let reply = harness
            .call_tool("Fast__echo", serde_json::json!({ "input": "untagged" }))
            .await;
        assert!(
            matches!(reply, IpcResponse::McpResponse { .. }),
            "{reply:?}"
        );

        harness.shutdown().await;
    }

    #[tokio::test]
    async fn client_disconnect_with_requests_in_flight_ends_the_connection() {
        let mut harness = IpcTestHarness::start_with_servers(slow_and_fast_servers()).await;
        let session_id = harness.session_id.clone();

        for (ipc_id, tool) in [(1, "Slow__echo"), (2, "Slow__echo"), (3, "Fast__echo")] {
            write_tagged_ipc(
                &mut harness.stream,
                ipc_id,
                &tool_call_request(&session_id, tool),
            )
            .await;
        }
        tokio::io::AsyncWriteExt::shutdown(&mut harness.stream)
            .await
            .expect("close client side");

        let server_task = harness.server_task.take().expect("server task");
        tokio::time::timeout(std::time::Duration::from_secs(10), server_task)
            .await
            .expect("the connection handler hung on its in-flight requests")
            .expect("server task join");

        harness.shutdown().await;
    }

    #[tokio::test]
    async fn register_rejects_versions_outside_the_supported_range() {
        for version in [
            plug_core::ipc::IPC_PROTOCOL_VERSION - 1,
            plug_core::ipc::IPC_PROTOCOL_VERSION + 1,
        ] {
            let engine = Engine::new(plug_core::config::Config::default());
            let mut connection = test_connection(&engine);
            let response = connection
                .register(version, "client", &None, &None, &None, &None)
                .await;
            assert!(
                matches!(response, IpcResponse::Error { ref code, .. } if code == "PROTOCOL_VERSION_UNSUPPORTED"),
                "v{version}: {response:?}"
            );
        }
    }

    /// With every request slot taken by long calls, one more call is refused
    /// at once and a heartbeat still answers. Shutdown then aborts the calls
    /// instead of waiting them out.
    #[tokio::test]
    async fn full_connection_refuses_more_calls_but_still_answers_pings() {
        let mut harness = IpcTestHarness::start_with_servers(vec![(
            "slow",
            ipc_harness_mock_config_with("echo", &["--delay-ms", "3000"]),
        )])
        .await;
        let session_id = harness.session_id.clone();

        let limit = ipc::MAX_CONCURRENT_REQUESTS_PER_CONNECTION as u64;
        for ipc_id in 1..=limit + 1 {
            write_tagged_ipc(
                &mut harness.stream,
                ipc_id,
                &tool_call_request(&session_id, "Slow__echo"),
            )
            .await;
        }
        write_tagged_ipc(
            &mut harness.stream,
            limit + 2,
            &IpcRequest::Ping {
                session_id: session_id.clone(),
            },
        )
        .await;

        let (ipc_id, busy) = read_tagged_reply(&mut harness.stream).await;
        assert_eq!(ipc_id, limit + 1);
        assert!(
            matches!(busy, IpcResponse::Error { ref code, .. } if code == "BUSY"),
            "{busy:?}"
        );
        let (ipc_id, pong) = read_tagged_reply(&mut harness.stream).await;
        assert_eq!(ipc_id, limit + 2);
        assert!(matches!(pong, IpcResponse::Pong), "{pong:?}");

        // The calls are still running; shutdown must not wait for them.
        harness.cancel.cancel();
        let server_task = harness.server_task.take().expect("server task");
        tokio::time::timeout(std::time::Duration::from_secs(2), server_task)
            .await
            .expect("shutdown waited on in-flight calls")
            .expect("server task join");
        harness.shutdown().await;
    }
}
