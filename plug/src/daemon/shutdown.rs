//! How the daemon stops: what asks it to, and how long each part may take.

use std::future::Future;
use std::time::Duration;

use plug_core::proxy::ToolRouter;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// From the request to stop until the process ends. launchd kills the daemon
/// at the plists' `ExitTimeOut`, whatever it is doing by then, so this is
/// under it. The calls drain first, then connections close, and retiring
/// upstreams gets all the time that is left.
pub(crate) const SHUTDOWN_LIMIT: Duration = Duration::from_secs(18);

/// How much of [`SHUTDOWN_LIMIT`] running tool calls get to finish.
pub(crate) const CALL_DRAIN_TIMEOUT: Duration = Duration::from_secs(8);

/// How much of it open HTTP connections, and a cold start still in flight,
/// get to finish once the daemon cancels.
pub(crate) const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// Wait for `signal`, or for an operator to trigger `requested`, let running
/// tool calls finish, then cancel. Clients and transports stay up while the
/// calls drain, so an update or a stop does not fail a call an agent is
/// waiting on. Something else cancelling first skips the drain. Returns when
/// the process has to be gone.
pub(crate) async fn shutdown_on(
    signal: impl Future<Output = ()>,
    requested: CancellationToken,
    cancel: CancellationToken,
    router: &ToolRouter,
) -> Instant {
    let drain = tokio::select! {
        () = signal => true,
        () = requested.cancelled() => true,
        () = cancel.cancelled() => false,
    };
    let deadline = Instant::now() + SHUTDOWN_LIMIT;
    if drain {
        drain_calls(router).await;
    }
    cancel.cancel();
    deadline
}

/// SIGTERM, which launchd sends to stop the daemon, or SIGINT.
pub(crate) async fn termination_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
    let mut sigint = signal(SignalKind::interrupt()).expect("failed to install SIGINT handler");
    tokio::select! {
        _ = sigterm.recv() => tracing::info!("received SIGTERM"),
        _ = sigint.recv() => tracing::info!("received SIGINT"),
    }
}

async fn drain_calls(router: &ToolRouter) {
    let started = Instant::now();
    let remaining = router.drain_calls(CALL_DRAIN_TIMEOUT).await;
    let waited_ms = started.elapsed().as_millis() as u64;
    if remaining == 0 {
        tracing::info!(waited_ms, "tool calls drained");
    } else {
        tracing::warn!(waited_ms, remaining, "tool calls still running at shutdown");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::REPLY_FLUSH_WINDOW;
    use crate::daemon::test_support::*;
    use plug_core::ipc::{self, IpcRequest, IpcResponse, OperatorRequest};

    /// Shutdown waits for running tool calls, then cancels. A call that
    /// finished in that wait must still get its reply to the proxy before the
    /// connection closes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_call_that_finishes_during_the_shutdown_drain_still_gets_its_reply() {
        let mut harness = IpcTestHarness::start_with_servers(slow_and_fast_servers()).await;
        let session_id = harness.session_id.clone();
        write_tagged_ipc(
            &mut harness.stream,
            1,
            &tool_call_request(&session_id, "Slow__echo"),
        )
        .await;
        wait_for_a_running_call(harness.engine.tool_router()).await;
        let remaining = harness
            .engine
            .tool_router()
            .drain_calls(Duration::from_secs(5))
            .await;
        assert_eq!(remaining, 0);
        harness.cancel.cancel();

        let (ipc_id, response) = read_tagged_reply(&mut harness.stream).await;
        assert_eq!(ipc_id, 1);
        assert!(
            matches!(response, IpcResponse::McpResponse { .. }),
            "{response:?}"
        );
        harness.shutdown().await;
    }

    /// `plug stop` must not fail a call an agent is waiting on, any more than
    /// a signal from launchd may.
    #[tokio::test]
    async fn an_operator_shutdown_lets_running_calls_finish() {
        let mut config = plug_core::config::Config::default();
        for (name, server) in slow_and_fast_servers() {
            config.servers.insert(name.to_string(), server);
        }
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("reserve HTTP port");
        config.http.port = probe.local_addr().expect("HTTP address").port();
        drop(probe);
        let config_path = temp_config_path("operator-shutdown");
        std::fs::write(&config_path, toml::to_string(&config).unwrap()).unwrap();
        let mut daemon = tokio::spawn(async move {
            crate::runtime::serve_until(
                Some(&config_path),
                std::future::pending(),
                ipc::DaemonOwnershipMode::Unknown,
            )
            .await
        });
        crate::ipc_client::wait_for_daemon(&mut daemon).await;

        let (mut stream, session_id) = register_client(&plug_core::paths::socket_path()).await;
        // The slow call is under way once the fast one behind it answers.
        for (ipc_id, tool) in [(1, "Slow__echo"), (2, "Fast__echo")] {
            let request = tool_call_request(&session_id, tool);
            write_tagged_ipc(&mut stream, ipc_id, &request).await;
        }
        assert_eq!(read_tagged_reply(&mut stream).await.0, 2);

        let response = crate::ipc_client::operator(OperatorRequest::Shutdown)
            .await
            .expect("send Shutdown");
        assert!(matches!(response, IpcResponse::Ok), "{response:?}");

        let (ipc_id, response) = read_tagged_reply(&mut stream).await;
        assert_eq!(ipc_id, 1);
        let IpcResponse::McpResponse { payload } = response else {
            panic!("{response:?}");
        };
        let text = payload["content"][0]["text"].as_str().unwrap_or_default();
        assert!(text.contains("\"Slow__echo\""), "{payload}");
        daemon.await.expect("join").expect("clean stop");
    }

    /// Plug.app stops every connector with SIGSTOP while it swaps the
    /// daemon, so a proxy reads nothing during the drain. A reply larger
    /// than the 8 KB macOS default socket buffer must still be written in
    /// full before the connection closes, for the proxy to read on resume.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_drained_reply_reaches_a_proxy_that_is_not_reading() {
        let mut harness = IpcTestHarness::start_with_servers(slow_and_fast_servers()).await;
        let session_id = harness.session_id.clone();
        let input = "x".repeat(256 * 1024);
        let request = IpcRequest::McpRequest {
            session_id: session_id.clone(),
            method: "tools/call".to_string(),
            params: Some(serde_json::json!({
                "name": "Slow__echo",
                "arguments": { "input": input },
            })),
            context: None,
        };
        write_tagged_ipc(&mut harness.stream, 1, &request).await;
        wait_for_a_running_call(harness.engine.tool_router()).await;
        let remaining = harness
            .engine
            .tool_router()
            .drain_calls(Duration::from_secs(5))
            .await;
        assert_eq!(remaining, 0);
        harness.cancel.cancel();
        // The proxy stays stopped well past the daemon's flush window.
        tokio::time::sleep(REPLY_FLUSH_WINDOW * 4).await;

        let (ipc_id, response) = read_tagged_reply(&mut harness.stream).await;
        assert_eq!(ipc_id, 1);
        let IpcResponse::McpResponse { payload } = response else {
            panic!("{response:?}");
        };
        let text = payload["content"][0]["text"].as_str().expect("text");
        assert!(
            text.contains(&input),
            "reply truncated to {} bytes",
            text.len()
        );
        harness.shutdown().await;
    }
}
