//! What Plug knows about one server besides its connection.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use rmcp::model::{Prompt, Resource, ResourceTemplate};
use tokio::sync::Semaphore;

use super::UpstreamServer;
use crate::circuit::{CircuitBreaker, CircuitBreakerConfig};
use crate::config::ServerConfig;
use crate::types::{
    Availability, HealthState, ServerHealth, ServerStatus, UpstreamMetricsSnapshot,
};

/// One server's state. It outlives the server's connections: a reconnect
/// replaces what it names and keeps the rest.
#[derive(Default)]
pub(super) struct ServerState {
    /// The settings it runs with, or was last started with. Unlike the config
    /// an `UpstreamServer` connected with, this follows a reload.
    pub(super) config: Option<Arc<ServerConfig>>,
    pub(super) health: HealthState,
    /// Why it last failed to start or reconnect, already redacted.
    pub(super) last_error: Option<String>,
    /// The slots that bound how many of its calls run at once.
    pub(super) slots: Option<Arc<Semaphore>>,
    pub(super) breaker: Option<Arc<CircuitBreaker>>,
    pub(super) metrics: UpstreamMetrics,
    pub(super) listed: Listings,
    /// What the catalog serves for it, as of the last refresh.
    pub(super) availability: Option<Availability>,
}

/// The last good listing of each kind, carried forward when a live listing
/// times out or errors so a transient stall does not prune the catalog (and
/// its active subscriptions). Tools are kept on `UpstreamServer.tools`.
#[derive(Default)]
pub(super) struct Listings {
    pub(super) resources: Option<Arc<Vec<Resource>>>,
    pub(super) resource_templates: Option<Arc<Vec<ResourceTemplate>>>,
    pub(super) prompts: Option<Arc<Vec<Prompt>>>,
}

impl ServerState {
    /// Give it `config`, and the call guards that asks for. Guards that still
    /// fit are kept, with the permits running calls hold and the breaker's
    /// count.
    pub(super) fn configure(&mut self, config: &ServerConfig) {
        let limit = config.max_concurrent;
        let same_limit = self
            .config
            .as_ref()
            .is_some_and(|previous| previous.max_concurrent == limit);
        if self.slots.is_none() || !same_limit {
            self.slots = Some(Arc::new(Semaphore::new(limit)));
        }
        if !config.circuit_breaker_enabled {
            self.breaker = None;
        } else if self.breaker.is_none() {
            self.breaker = Some(Arc::new(CircuitBreaker::new(
                CircuitBreakerConfig::default(),
            )));
        }
        self.config = Some(Arc::new(config.clone()));
    }

    pub(super) fn status(
        &self,
        name: &str,
        upstream: Option<&Arc<UpstreamServer>>,
    ) -> ServerStatus {
        let health = self.health.health;
        let config = upstream
            .map(|upstream| &upstream.config)
            .or(self.config.as_deref());
        let auth_status = if health == ServerHealth::AuthRequired {
            "auth-required"
        } else {
            config.map_or("none", ServerConfig::auth_label)
        };
        ServerStatus {
            server_id: name.to_string(),
            health,
            tool_count: upstream.map_or(0, |upstream| upstream.tools.load().len()),
            auth_status: auth_status.to_string(),
            upstream: upstream.and_then(|upstream| upstream.upstream.clone()),
            // A connected server always carries one, so the shape of
            // `plug status --output json` does not depend on its calls.
            metrics: match upstream {
                Some(_) => Some(self.metrics_snapshot()),
                None => self.metrics_if_used(),
            },
            availability: self.current_availability(),
            protocol_note: upstream.and_then(|upstream| upstream.protocol_note.clone()),
            selected_protocol_era: upstream.map(|upstream| upstream.protocol_era),
            selected_protocol_version: upstream
                .map(|upstream| upstream.selected_protocol_version.clone()),
            // A server that recovered on its own has nothing to explain.
            error: self
                .last_error
                .clone()
                .filter(|_| health != ServerHealth::Healthy),
            last_seen: None,
        }
    }

    /// Until a refresh records it, what the health implies.
    pub(super) fn current_availability(&self) -> Availability {
        self.availability
            .unwrap_or(if self.health.health.is_routable() {
                Availability::Healthy
            } else {
                Availability::Absent
            })
    }

    pub(super) fn metrics_snapshot(&self) -> UpstreamMetricsSnapshot {
        self.metrics.snapshot(
            self.breaker
                .as_ref()
                .map_or("closed", |breaker| breaker.state().label()),
        )
    }

    /// [`Self::metrics_snapshot`], once there was a call or a restart.
    pub(super) fn metrics_if_used(&self) -> Option<UpstreamMetricsSnapshot> {
        Some(self.metrics_snapshot())
            .filter(|metrics| metrics.call_count > 0 || metrics.restart_count > 0)
    }
}

/// Per-upstream call metrics for status output. Nothing decides on them.
#[derive(Debug, Default)]
pub(super) struct UpstreamMetrics {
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
    pub(super) fn record_restart(&self) {
        self.restart_count.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_secs().max(1))
            .unwrap_or(1);
        self.last_restart_epoch.store(now, Ordering::Relaxed);
    }

    pub(super) fn record(&self, ok: bool, latency_ms: u64) {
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

    fn snapshot(&self, circuit_state: &str) -> UpstreamMetricsSnapshot {
        let degraded = self.degraded_since_epoch.load(Ordering::Relaxed);
        let last_restart = self.last_restart_epoch.load(Ordering::Relaxed);
        UpstreamMetricsSnapshot {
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
