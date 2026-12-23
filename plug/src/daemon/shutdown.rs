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
