//! The runtime behind the daemon and the CLI: servers, routing, config and
//! health.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use tokio::sync::Mutex;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::config::{Config, ServerConfig};
use crate::events::{EventSource, EventStatus};
use crate::health::{Monitor, Reconnect, Recovery};
use crate::operator::KeyChange;
use crate::proxy::{RouterConfig, ToolRouter};
use crate::reload::{ReloadReport, ServerChange, server_change};
use crate::server::{ServerManager, UpstreamEvents, UpstreamServer, retire_upstream_owned};
use crate::supervision::Supervision;
use crate::tool_naming::ServerNaming;
use crate::types::ServerStatus;

const ARTIFACT_PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// For each store written to before a change is saved, each name and what it
/// held.
type StagedKeys = Vec<(String, Vec<(String, Option<crate::types::SecretString>)>)>;

/// Made with [`Engine::new`], started with [`Engine::start`], stopped with
/// [`Engine::shutdown`].
pub struct Engine {
    server_manager: Arc<ServerManager>,
    tool_router: Arc<ToolRouter>,
    config: Arc<ArcSwap<Config>>,
    /// The file `config` is read from, and every change is saved to.
    config_path: PathBuf,
    cancel: CancellationToken,
    tracker: TaskTracker,
    started_at: Instant,
    /// The config this engine started with. Settings read only at start keep
    /// these values until Plug starts again, whatever the file says now.
    started_with: Arc<Config>,
    supervision: Arc<Supervision>,
    health: Monitor,
    reload_lock: Mutex<()>,
    /// Event sources opened by the daemon. See `crate::events`.
    event_sources: std::sync::OnceLock<Vec<Arc<dyn EventSource>>>,
    /// Whether `start` has finished bringing every configured upstream up. The
    /// daemon binds its socket before that, and a client negotiates
    /// capabilities once and cannot repeat it, so it must not be answered from
    /// a half-built catalog.
    ready: watch::Sender<bool>,
}

impl crate::operator::Live for Engine {
    fn tool_behind(&self, listed: &str) -> Option<(String, String)> {
        self.tool_router.tool_behind(listed)
    }
    fn reported_name(&self, server: &str) -> Option<String> {
        self.server_manager
            .get_upstream_metadata(server)
            .map(|metadata| metadata.name)
    }
    fn tools_of(&self, server: &str) -> Option<Vec<String>> {
        let upstream = self.server_manager.get_upstream(server)?;
        let settings = self.server_manager.settings(server)?;
        let naming = ServerNaming::new(server, Some(&settings), None);
        let tools = upstream.tools.load();
        Some(
            tools
                .iter()
                .map(|tool| naming.tidy_name(&tool.name))
                .collect(),
        )
    }
    fn check_watch(&self, watch: &crate::events::WatchConfig) -> anyhow::Result<()> {
        let config = self.config.load();
        let Some(server) = config.servers.get(&watch.server) else {
            anyhow::bail!("unknown server `{}`", watch.server);
        };
        if !server.enabled {
            anyhow::bail!("server `{}` is turned off", watch.server);
        }
        match self.tool_router.watched_tool(&watch.server, &watch.tool) {
            None => anyhow::bail!(
                "`{}` has no tool named `{}` right now; see `plug tools {}`",
                watch.server,
                watch.tool,
                watch.server
            ),
            Some((_, false)) if !watch.allow_writes => anyhow::bail!(
                "`{}` is not marked read-only by its server, so calling it on a schedule could change things; add --allow-writes if you are sure it does not",
                watch.tool
            ),
            Some(_) => Ok(()),
        }
    }
}

impl Engine {
    /// An engine for `config`, read from the usual file. No server is started.
    pub fn new(config: Config) -> Arc<Self> {
        Self::for_file(config, crate::paths::default_config_path())
    }

    /// [`Engine::new`], for a `config` read from `config_path`.
    pub fn for_file(config: Config, config_path: PathBuf) -> Arc<Self> {
        Arc::new_cyclic(|engine: &Weak<Engine>| {
            let recovery: Weak<dyn Recovery> = engine.clone();
            let cancel = CancellationToken::new();
            let tracker = TaskTracker::new();
            let router_config = RouterConfig::from(&config);
            let tool_router = Arc::new_cyclic(|router: &Weak<ToolRouter>| {
                let events: Weak<dyn UpstreamEvents> = router.clone();
                ToolRouter::with_runtime(
                    Arc::new(ServerManager::reporting_to(events, config_path.clone())),
                    router_config,
                    tracker.clone(),
                    recovery.clone(),
                )
            });
            let server_manager = Arc::clone(tool_router.server_manager());
            apply_start_settings(&server_manager, &config, &config_path);
            let started_with = Arc::new(config.clone());
            tool_router.apply_config(&config);
            let config = Arc::new(ArcSwap::from_pointee(config));
            let supervision = Arc::new(Supervision::default());
            let health = Monitor::new(
                Arc::clone(&server_manager),
                Arc::clone(&supervision),
                Arc::clone(&config),
                cancel.clone(),
                tracker.clone(),
                recovery,
            );

            Self {
                server_manager,
                tool_router,
                config,
                config_path,
                cancel,
                tracker,
                started_at: Instant::now(),
                started_with,
                supervision,
                health,
                reload_lock: Mutex::new(()),
                event_sources: std::sync::OnceLock::new(),
                ready: watch::channel(false).0,
            }
        })
    }

    #[cfg(test)]
    fn is_ready(&self) -> bool {
        *self.ready.borrow()
    }

    pub async fn wait_until_ready(&self) {
        let mut ready = self.ready.subscribe();
        while !*ready.borrow_and_update() {
            if ready.changed().await.is_err() {
                return;
            }
        }
    }

    /// Start every enabled server and the background work that keeps them up.
    ///
    /// Every task goes on `self.tracker`, so shutdown can wait for them.
    pub async fn start(self: &Arc<Self>) {
        let config = self.config.load();

        // Each server's health task starts once its own start attempt settles,
        // so a slow server does not hold back the others' first checks.
        let servers = config
            .servers
            .iter()
            .filter(|(_, server_config)| server_config.enabled)
            .map(|(name, server_config)| (name.clone(), server_config.clone()))
            .collect();
        self.server_manager
            .start_many(
                servers,
                config.startup_concurrency,
                |name, server_config, _| {
                    self.health.spawn_check(name, server_config);
                },
            )
            .await;

        self.tool_router.refresh_tools().await;
        self.tool_router.prune_artifacts();

        self.health.spawn_wake_watch();

        for (name, server_config) in &config.servers {
            if server_config.enabled && server_config.is_oauth() {
                spawn_refresh_loop_for_server(Arc::clone(self), name.clone());
            }
        }

        spawn_artifact_prune_loop(self.tool_router.clone(), self.cancel.clone(), &self.tracker);

        // `send_replace` rather than `send`: the initial receiver is dropped at
        // construction, and `send` refuses to update a channel with no
        // receivers, which would leave every later subscriber waiting forever.
        self.ready.send_replace(true);
    }

    /// Bounded shutdown: cancel tasks, give background work a short drain window,
    /// then explicitly retire upstreams without spending the full caller timeout.
    pub async fn shutdown(&self) {
        // Parked multi-round requests are process-local capabilities. Revoke
        // them before waiting on background work or upstream transport
        // teardown so shutdown has an immediate, deterministic boundary.
        self.tool_router.clear_continuations();
        self.cancel.cancel();
        self.tracker.close();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.tracker.wait()).await;
        self.server_manager.shutdown_all().await;
    }

    /// Move every key written in the settings file to the Keychain, one
    /// server at a time, the way `plug secret move` does: each server is
    /// saved again with its keys typed in, and the save keeps them in the
    /// Keychain. Returns the servers whose keys moved and those whose keys
    /// the Keychain did not take.
    pub async fn move_keys_to_keychain(
        self: &Arc<Self>,
    ) -> anyhow::Result<(Vec<String>, Vec<String>)> {
        let stores = self.server_manager.secret_stores();
        let written = |config: &Config, name: &str| {
            config
                .servers
                .get(name)
                .is_some_and(|server| !stores.plaintext(server).is_empty())
        };
        let config = crate::config::load_editable_config(&self.config_path)?;
        let mut names: Vec<String> = config
            .servers
            .keys()
            .filter(|name| written(&config, name))
            .cloned()
            .collect();
        names.sort();
        let (mut moved, mut left) = (Vec::new(), Vec::new());
        for name in names {
            let Some(server) = config.servers.get(&name).cloned() else {
                continue;
            };
            self.apply_operator_mutation(
                crate::operator::OperatorMutation::UpdateServer {
                    name: name.clone(),
                    server,
                },
                None,
            )
            .await?;
            if written(
                &crate::config::load_editable_config(&self.config_path)?,
                &name,
            ) {
                left.push(name);
            } else {
                moved.push(name);
            }
        }
        Ok((moved, left))
    }

    /// The settings in `config` that differ from the ones Plug started with
    /// and wait for a restart to take effect.
    pub fn restart_pending(&self, config: &Config) -> Vec<&'static str> {
        crate::reload::restart_only_changes(&self.started_with, config)
    }

    pub fn uptime(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub fn server_statuses(&self) -> Vec<ServerStatus> {
        self.server_manager.server_statuses()
    }

    pub fn config_path(&self) -> &PathBuf {
        &self.config_path
    }

    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn tool_router(&self) -> &Arc<ToolRouter> {
        &self.tool_router
    }

    pub fn server_manager(&self) -> &Arc<ServerManager> {
        &self.server_manager
    }

    pub fn config(&self) -> arc_swap::Guard<Arc<Config>> {
        self.config.load()
    }

    pub fn tracker(&self) -> &TaskTracker {
        &self.tracker
    }

    #[cfg(test)]
    pub(crate) fn supervision(&self) -> &Supervision {
        &self.supervision
    }

    #[cfg(test)]
    pub(crate) fn health(&self) -> &Monitor {
        &self.health
    }

    fn spawn_background_tasks_for_server(
        self: &Arc<Self>,
        server_name: &str,
        server_config: &ServerConfig,
    ) {
        self.health.spawn_check(server_name, server_config);
        self.sync_refresh_loop_for_server(server_name, server_config);
    }

    fn sync_refresh_loop_for_server(
        self: &Arc<Self>,
        server_name: &str,
        server_config: &ServerConfig,
    ) {
        if server_config.enabled && server_config.is_oauth() {
            spawn_refresh_loop_for_server(Arc::clone(self), server_name.to_string());
        } else {
            self.supervision.refresh_tasks.clear(server_name);
        }
    }

    /// Whether the config still has `server_id`, to be started as it was with
    /// `started_with`. This is the test a reload restarts servers by, so a
    /// start is out of date exactly when a reload has already acted on the
    /// server. Hold `reload_lock` across it and what follows from it.
    fn still_starts_as(&self, server_id: &str, started_with: &ServerConfig) -> bool {
        self.config
            .load()
            .servers
            .get(server_id)
            .is_some_and(|now| server_change(started_with, now) != ServerChange::Restart)
    }

    /// Install a freshly connected upstream, unless the server was removed or
    /// reconfigured since `connected_with` was read.
    ///
    /// Holds `reload_lock`, so a reload is wholly before or after the commit,
    /// and must not be called with it held (tokio's `Mutex` is not
    /// reentrant).
    async fn commit_replacement(
        &self,
        server_id: &str,
        connected_with: &ServerConfig,
        upstream: UpstreamServer,
    ) -> Reconnect {
        let _guard = self.reload_lock.lock().await;
        let current = self.config.load();
        let gate_is_current = connected_with.protocol_mode
            == crate::config::UpstreamProtocolMode::Legacy
            || upstream.protocol_gate == self.server_manager.protocol_gate();
        match current.servers.get(server_id) {
            Some(cfg) if self.still_starts_as(server_id, connected_with) && gate_is_current => {
                // `cfg` and not `connected_with`: settings a reload applies
                // live may have moved meanwhile.
                self.server_manager
                    .replace_server(server_id, cfg, upstream)
                    .await;
                self.supervision.reconnected(server_id);
                Reconnect::Reconnected
            }
            _ => {
                // Never inserted into the map, so this is the only handle.
                retire_upstream_owned(
                    server_id.to_string(),
                    Arc::new(upstream),
                    "discarded: server removed or reconfigured during reconnect/restart",
                )
                .await;
                Reconnect::Abandoned
            }
        }
    }

    /// Start `server_id` from `server_config` once and swap it in, unless a
    /// start of it is already running.
    async fn start_and_commit(
        &self,
        server_id: &str,
        server_config: &ServerConfig,
    ) -> Result<Reconnect, anyhow::Error> {
        let Some(_starting) = self.supervision.starting.claim(server_id) else {
            return Ok(Reconnect::AlreadyRunning);
        };
        let upstream = match self
            .server_manager
            .start_server(server_id, server_config)
            .await
        {
            Ok(upstream) => upstream,
            Err(error) => {
                let _guard = self.reload_lock.lock().await;
                if self.still_starts_as(server_id, server_config) {
                    self.server_manager
                        .start_failed(server_id, server_config, &error);
                }
                return Err(error);
            }
        };
        let outcome = self
            .commit_replacement(server_id, server_config, upstream)
            .await;
        if outcome == Reconnect::Reconnected {
            self.tool_router.refresh_tools().await;
        }
        Ok(outcome)
    }

    /// Try a second copy of the configured Slack command, retaining the
    /// current connection unless the candidate passes every check. Library
    /// only. The caller must isolate any background writers (credentials,
    /// caches) before starting a second process. No CLI or automatic use.
    pub async fn promote_slack_candidate(&self) -> anyhow::Result<()> {
        let _starting = self
            .supervision
            .starting
            .claim("slack")
            .ok_or_else(|| anyhow::anyhow!("Slack start already in progress"))?;
        let snapshot = self.config.load_full();
        let cfg = snapshot
            .servers
            .get("slack")
            .ok_or_else(|| anyhow::anyhow!("Slack not configured"))?;
        anyhow::ensure!(
            cfg.enabled && cfg.transport == crate::config::TransportType::Stdio,
            "Slack stdio required"
        );
        let manager = &self.server_manager;
        let old = manager
            .get_upstream("slack")
            .ok_or_else(|| anyhow::anyhow!("Slack not running"))?;
        let expected = old.generation();
        manager.check_slack_idle()?;
        let candidate = manager.start_server("slack", cfg).await?;
        let mut checks = old.verify_slack_candidate(&candidate).await;
        drop(old);
        let guard = self.reload_lock.lock().await;
        if self.cancel.is_cancelled()
            || !Arc::ptr_eq(&snapshot, &self.config.load_full())
            || manager.protocol_gate() != candidate.protocol_gate
        {
            checks = Err(anyhow::anyhow!(
                "Slack configuration changed or shutting down"
            ));
        }
        manager.promote_slack(expected, candidate, checks).await?;
        self.supervision.reconnected("slack");
        drop(guard);
        self.tool_router.refresh_tools().await;
        Ok(())
    }

    /// Restart a server for its owner. At most once per server every ten
    /// seconds, and never one that is off.
    pub async fn restart_server(self: &Arc<Self>, server_id: &str) -> Result<(), anyhow::Error> {
        if let Err(remaining) = self.supervision.claim_operator_restart(server_id) {
            anyhow::bail!(
                "restart rate limited — try again in {}s",
                remaining.as_secs() + 1
            );
        }
        let server_config = self
            .config
            .load()
            .servers
            .get(server_id)
            .ok_or_else(|| anyhow::anyhow!("unknown server: {server_id}"))?
            .clone();
        anyhow::ensure!(
            server_config.enabled,
            "{server_id} is off; turn it on to start it"
        );
        match self.start_and_commit(server_id, &server_config).await {
            Ok(Reconnect::Reconnected) => {
                self.sync_refresh_loop_for_server(server_id, &server_config);
                tracing::info!(server = %server_id, "server restarted");
                Ok(())
            }
            Ok(Reconnect::AlreadyRunning) => {
                tracing::info!(server = %server_id, "restart skipped: start already in progress");
                Ok(())
            }
            Ok(Reconnect::Abandoned) => Err(anyhow::anyhow!(
                "server '{server_id}' was removed or reconfigured by a concurrent config reload; restart abandoned"
            )),
            Err(e) => {
                tracing::warn!(server = %server_id, error = %format_args!("{e:#}"), "restart failed");
                Err(e)
            }
        }
    }

    /// Reconnect a server once, without the operator cooldown. The caller
    /// logs a failure; one that should keep trying asks for
    /// [`Engine::recover_server`] instead of looping.
    pub async fn reconnect_server(&self, server_id: &str) -> Result<Reconnect, anyhow::Error> {
        let server_config = self
            .config
            .load()
            .servers
            .get(server_id)
            .ok_or_else(|| anyhow::anyhow!("unknown server: {server_id}"))?
            .clone();
        let outcome = self.start_and_commit(server_id, &server_config).await?;
        match outcome {
            Reconnect::Reconnected => tracing::info!(server = %server_id, "server reconnected"),
            Reconnect::AlreadyRunning => {
                tracing::debug!(server = %server_id, "reconnect already in progress, skipping")
            }
            Reconnect::Abandoned => tracing::info!(
                server = %server_id,
                "reconnect abandoned: server removed or reconfigured meanwhile"
            ),
        }
        Ok(outcome)
    }

    /// Ask for `server_id` to be reconnected until it works: the one recovery
    /// episode for the server, started now if none is running. For a caller
    /// that saw the connection go bad in a way health checks do not.
    pub fn recover_server(&self, server_id: &str) {
        self.health.recover(server_id);
    }

    /// Hand the engine the event sources the daemon opened, so operator
    /// requests can report on them.
    pub fn set_event_sources(&self, sources: Vec<Arc<dyn EventSource>>) {
        let _ = self.event_sources.set(sources);
    }

    pub async fn event_statuses(&self, config: &Config) -> Vec<EventStatus> {
        let mut statuses = EventStatus::configured(config);
        for status in &mut statuses {
            for source in self.event_sources.get().into_iter().flatten() {
                source.describe(status).await;
            }
        }
        statuses
    }

    /// Save one change to the config file and apply it, under the same lock as
    /// reload. The credentials typed into a server are kept in
    /// `secret_store`, one Plug can write to: its own `.env` file, or the
    /// Keychain when none is named.
    pub async fn apply_operator_mutation(
        self: &Arc<Self>,
        mutation: crate::operator::OperatorMutation,
        secret_store: Option<&str>,
    ) -> anyhow::Result<(crate::operator::OperatorMutationResult, ReloadReport)> {
        let config_path = self.config_path.as_path();
        let store = secret_store.unwrap_or(crate::secrets::KEYCHAIN);
        if !crate::secrets::WRITABLE.contains(&store) {
            anyhow::bail!(
                "Plug cannot write keys to `{store}`; choose `{}`",
                crate::secrets::WRITABLE.join("` or `")
            );
        }
        // One change at a time, from the first key stored to the last one
        // removed: two changes side by side could undo each other's keys.
        let (result, report, kept_for) = {
            let _guard = self.reload_lock.lock().await;
            let file_before = std::fs::read(config_path).ok();
            let key_change = mutation.key_change();
            let mut config = crate::config::load_editable_config(config_path)?;
            let result = crate::operator::change(&mut config, mutation, &**self)?;
            // The server as it was, so keys it stops referring to are removed.
            let before = match &key_change {
                KeyChange::Written(name) | KeyChange::Renamed(name) | KeyChange::Removed(name) => {
                    self.config
                        .load()
                        .servers
                        .get(name)
                        .map(|server| (name.clone(), server.clone()))
                }
                KeyChange::Nothing | KeyChange::Added => None,
            };
            let (config, staged) = self
                .stage_keys(config, &key_change, result.servers(), store)
                .await?;
            if let Err(error) = crate::operator::persist_config_atomic(config_path, &config) {
                // The file can be in place and the save still report a
                // failure after it. Its references then need their keys.
                if std::fs::read(config_path).ok() != file_before {
                    return Err(error.context("the change was saved, but not confirmed on disk"));
                }
                return Err(self.unstage_keys(staged, error).await);
            }
            let kept_for = match &key_change {
                KeyChange::Written(name) if staged.iter().any(|(_, keys)| !keys.is_empty()) => {
                    Some(name.clone())
                }
                _ => None,
            };
            if let KeyChange::Renamed(old_name) = &key_change
                && let Some(new_name) = result.server.as_ref().map(|s| s.name.as_str())
                && old_name != new_name
                && let Err(error) =
                    crate::oauth::rename_stored_credentials(old_name, new_name).await
            {
                tracing::warn!(
                    old = %old_name,
                    new = %new_name,
                    %error,
                    "could not move stored OAuth credentials to renamed server"
                );
            }
            // The mutation persists the raw file, `$VAR` refs and all. Reload what the
            // daemon would load at startup, or every env-ref server looks changed.
            let config = crate::config::load_config(Some(&self.config_path))?;
            let report = self.apply_reload(config).await;
            if let Some((name, server)) = before {
                let config = self.config.load_full();
                let stores = self.server_manager.secret_stores();
                let forgotten = tokio::task::spawn_blocking(move || {
                    stores.forget(&name, &server, config.servers.values());
                })
                .await;
                if let Err(error) = forgotten {
                    tracing::warn!(%error, "keys the change no longer uses stay stored");
                }
            }
            (result, report, kept_for)
        };
        // A new value under a name the config already held leaves the file as
        // it was, so the reload saw nothing to restart.
        if let Some(name) = kept_for
            && report.unchanged.contains(&name)
            && self
                .config
                .load()
                .servers
                .get(&name)
                .is_some_and(|server| server.enabled)
            && let Err(error) = self.restart_server(&name).await
        {
            tracing::warn!(server = %name, %error, "new secret is used at the next restart");
        }
        Ok((result, report))
    }

    /// Store by server and tool the tool blocks that were written by listed
    /// name before that was possible, now that the tools are known. Does
    /// nothing, and writes nothing, when there are none.
    pub async fn pin_tool_blocks(self: &Arc<Self>) {
        let waiting = self.config.load().clients.values().any(|settings| {
            settings.blocked_tools.iter().any(|block| {
                matches!(block, crate::config::ToolBlock::Named(name)
                    if !name.contains('*') && self.tool_router.tool_behind(name).is_some())
            })
        });
        if !waiting {
            return;
        }
        let _guard = self.reload_lock.lock().await;
        let saved = crate::operator::pin_tool_blocks_in_file(&self.config_path, &**self)
            .and_then(|_| Ok(crate::config::load_config(Some(&self.config_path))?));
        match saved {
            Ok(config) => {
                self.apply_reload(config).await;
            }
            Err(error) => tracing::warn!(%error, "tool blocks stay stored by listed name"),
        }
    }

    /// Before `config` is saved, move the keys typed into the servers a
    /// change `wrote` to `store`, or the stored keys of a renamed server to
    /// its new name. This runs in the service, which is the one process sure
    /// to be in the login session.
    ///
    /// Returns the config to save and what each store held before.
    async fn stage_keys(
        &self,
        mut config: Config,
        key_change: &KeyChange,
        wrote: Vec<String>,
        store: &str,
    ) -> anyhow::Result<(Config, StagedKeys)> {
        let renamed_from = match key_change {
            KeyChange::Nothing | KeyChange::Removed(_) => return Ok((config, Vec::new())),
            KeyChange::Added | KeyChange::Written(_) => None,
            KeyChange::Renamed(old) => Some(old.clone()),
        };
        let running = self.config.load_full();
        let names = wrote.join("`, `");
        let store = store.to_string();
        let stores = self.server_manager.secret_stores();
        tokio::task::spawn_blocking(move || {
            let mut staged = StagedKeys::new();
            for name in &wrote {
                let Some(mut server) = config.servers.remove(name) else {
                    continue;
                };
                let mut taken: HashSet<String> = config
                    .servers
                    .values()
                    .flat_map(ServerConfig::credentials)
                    .map(|(_, value)| value.to_string())
                    .collect();
                match &renamed_from {
                    Some(old) if old != name => {
                        for id in crate::secrets::WRITABLE {
                            let moved = stores.rename_staged(id, old, name, &mut server, &taken);
                            staged.push((id.to_string(), moved));
                        }
                    }
                    Some(_) => {}
                    None => {
                        // A key it shares already is replaced for all.
                        for (_, own) in running
                            .servers
                            .get(name)
                            .iter()
                            .flat_map(|s| s.credentials())
                        {
                            taken.remove(own);
                        }
                        let kept = stores.keep_staged(&store, name, &mut server, &taken);
                        staged.push((store.clone(), kept));
                    }
                }
                config.servers.insert(name.clone(), server);
            }
            (config, staged)
        })
        .await
        // Writing a server with its keys still typed into it would put them
        // in the file in the clear.
        .map_err(|error| anyhow::anyhow!("the keys of `{names}` could not be stored: {error}"))
    }

    /// Nothing was saved, so the stores go back to what they held: a refused
    /// change must not replace a working key. Returns `error`, with what
    /// could not be put back.
    async fn unstage_keys(&self, staged: StagedKeys, error: anyhow::Error) -> anyhow::Error {
        let stores = self.server_manager.secret_stores();
        let undone = tokio::task::spawn_blocking(move || {
            staged
                .into_iter()
                .flat_map(|(store, keys)| stores.put_back(&store, keys))
                .collect::<Vec<_>>()
        });
        match undone.await {
            Ok(failed) if failed.is_empty() => error,
            Ok(failed) => error.context(format!(
                "these stored keys could not be put back: {}",
                failed.join(", ")
            )),
            Err(join) => error.context(format!("the stored keys could not be put back: {join}")),
        }
    }

    /// Check `server` as it would go in under `name`: added, or in place of
    /// the server of that name when `replacing`.
    pub fn validate_server_draft(
        &self,
        name: &str,
        server: &crate::config::ServerConfig,
        replacing: bool,
    ) -> anyhow::Result<crate::operator::OperatorServerSummary> {
        let mut config = (**self.config.load()).clone();
        if !replacing {
            crate::operator::check_new_name(&config, name)?;
        }
        config.http.refuse_plug_itself(name, server)?;
        config.servers.insert(name.to_string(), server.clone());
        let errors = crate::config::validate_config(&config);
        if !errors.is_empty() {
            anyhow::bail!(errors.join("; "));
        }
        Ok(crate::operator::OperatorServerSummary::from_config(
            name.to_string(),
            server,
        ))
    }

    /// Read the config file again and apply it. The file is read with the
    /// lock held, so a change being saved is wholly in it or still to come.
    /// One that cannot be read changes nothing.
    pub async fn reload_from_disk(self: &Arc<Self>) -> anyhow::Result<ReloadReport> {
        let _guard = self.reload_lock.lock().await;
        let config = crate::config::load_config(Some(&self.config_path))?;
        let report = self.apply_reload(config).await;
        tracing::info!(
            added = report.added.len(),
            removed = report.removed.len(),
            changed = report.changed.len(),
            "config reloaded"
        );
        Ok(report)
    }

    /// Apply `new_config`: stop removed servers, restart changed ones, apply
    /// the rest of the changes to the servers that keep running, and swap
    /// the config in. A server that fails to start is reported in the result
    /// and left to recovery.
    pub async fn reload_config(self: &Arc<Self>, new_config: Config) -> ReloadReport {
        let _guard = self.reload_lock.lock().await;
        self.apply_reload(new_config).await
    }

    /// [`Engine::reload_config`], with `reload_lock` held by the caller.
    async fn apply_reload(self: &Arc<Self>, new_config: Config) -> ReloadReport {
        let old_config = self.config.load_full();
        let diff = crate::reload::diff_configs(&old_config, &new_config);
        let mut report = ReloadReport {
            added: diff.added.iter().map(|(n, _)| n.clone()).collect(),
            removed: diff.removed.clone(),
            changed: diff.changed.iter().map(|(n, _)| n.clone()).collect(),
            unchanged: diff.unchanged.clone(),
            settings_changed: diff.settings_changed,
            restart_required: diff.restart_required.clone(),
            errors: Vec::new(),
        };

        // Replacements start under the new gate and secret stores. Running
        // connections stay until their own restart below.
        apply_start_settings(&self.server_manager, &new_config, &self.config_path);

        for name in &diff.removed {
            tracing::info!(server = %name, "stopping removed server");
            self.server_manager.stop_server(name).await;
            self.supervision.forget(name);
        }
        for (name, _) in &diff.changed {
            tracing::info!(server = %name, "restarting changed server");
            self.server_manager.stop_server(name).await;
            self.supervision.forget(name);
        }
        for (name, server_config) in &diff.updated {
            self.server_manager.apply_live_settings(name, server_config);
        }

        // A server that is off is stopped with the rest and stays stopped.
        let starts: Vec<(String, ServerConfig)> = diff
            .changed
            .iter()
            .chain(&diff.added)
            .filter(|(_, server_config)| server_config.enabled)
            .cloned()
            .collect();
        self.server_manager
            .start_many(
                starts.clone(),
                new_config.startup_concurrency,
                |name, _, result| {
                    if let Err(error) = result {
                        report
                            .errors
                            .push(format!("failed to start server {name}: {error:#}"));
                    }
                },
            )
            .await;

        let servers_changed = !diff.added.is_empty()
            || !diff.changed.is_empty()
            || !diff.removed.is_empty()
            || !diff.updated.is_empty();

        // Swapped before the background tasks start, so they see the new
        // server set.
        let catalog_dirty = self.tool_router.apply_config(&new_config) || servers_changed;
        self.config.store(Arc::new(new_config));

        // A server that could not start gets its health task too, so it is
        // retried.
        for (name, server_config) in &starts {
            self.spawn_background_tasks_for_server(name, server_config);
        }
        for (name, server_config) in &diff.updated {
            let interval_changed = old_config.servers.get(name).is_some_and(|old| {
                old.health_check_interval_secs != server_config.health_check_interval_secs
            });
            if interval_changed {
                self.health.spawn_check(name, server_config);
            }
        }

        if catalog_dirty {
            self.tool_router.refresh_tools().await;
        }

        for warning in &diff.restart_required {
            tracing::warn!("{warning}");
        }
        report
    }
}

#[async_trait::async_trait]
impl Recovery for Engine {
    async fn reconnect_server(&self, server: &str) -> anyhow::Result<Reconnect> {
        Engine::reconnect_server(self, server).await
    }

    fn recover_server(&self, server: &str) {
        Engine::recover_server(self, server);
    }
}

pub fn spawn_artifact_prune_loop(
    tool_router: Arc<ToolRouter>,
    cancel: CancellationToken,
    tracker: &TaskTracker,
) {
    tracker.spawn(async move {
        let mut interval = tokio::time::interval(ARTIFACT_PRUNE_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    tool_router.prune_artifacts();
                }
            }
        }
    });
}

/// How often a refresh loop looks at its server's token, and how soon it
/// tries again after a refresh failed for a reason that may pass.
const REFRESH_POLL: Duration = Duration::from_secs(30);

fn spawn_refresh_loop_for_server(engine: Arc<Engine>, server_name: String) {
    let generation = engine.supervision.refresh_tasks.next(&server_name);
    let tracker = engine.tracker.clone();
    tracker.spawn(async move {
        run_refresh_loop(&engine, &server_name, generation).await;
    });
}

/// Refresh one OAuth server's token when its refresh window opens and
/// reconnect it with the new one. Ends when the token can no longer be
/// refreshed: the server then needs its owner to sign in again.
async fn run_refresh_loop(engine: &Arc<Engine>, server_name: &str, generation: u64) {
    use crate::oauth;

    let store = oauth::get_or_create_store(server_name);
    let cancel = engine.cancel.clone();
    let mut next_check = REFRESH_POLL;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                tracing::debug!(server = %server_name, "refresh loop shutting down");
                break;
            }
            _ = tokio::time::sleep(next_check) => {}
        }
        next_check = REFRESH_POLL;
        if engine.supervision.refresh_tasks.current(server_name) != Some(generation) {
            tracing::debug!(server = %server_name, "refresh loop generation superseded");
            break;
        }

        let Some(server_config) = engine.config().servers.get(server_name).cloned() else {
            engine.supervision.refresh_tasks.clear(server_name);
            break;
        };
        if !server_config.enabled || !server_config.is_oauth() {
            break;
        }

        let Some((received_at, expires_in)) = store.cached_expiry() else {
            continue;
        };
        let wait = oauth::time_until_refresh_window(received_at, expires_in);
        if !wait.is_zero() {
            next_check = wait.min(REFRESH_POLL).max(Duration::from_secs(5));
            continue;
        }

        tracing::info!(server = %server_name, "token refresh due, attempting OAuth token refresh");
        let Some(url) = server_config.url.as_deref() else {
            tracing::warn!(server = %server_name, "no server URL, cannot refresh token");
            engine.supervision.refresh_tasks.clear(server_name);
            break;
        };

        match oauth::refresh_access_token(
            server_name,
            url,
            server_config.oauth_client_id.as_deref(),
        )
        .await
        {
            oauth::RefreshResult::Refreshed => {
                publish_token_refresh_exchanged(engine, server_name);
                tracing::info!(server = %server_name, "OAuth token refreshed, reconnecting with fresh token");
            }
            oauth::RefreshResult::InjectedToken => {
                // Replaced by running `plug auth inject` again, never refreshed.
                tracing::info!(
                    server = %server_name,
                    "injected token — cannot refresh via OAuth, skipping"
                );
                continue;
            }
            oauth::RefreshResult::NoRefreshToken => {
                tracing::warn!(server = %server_name, "no refresh_token available, cannot refresh");
                require_sign_in(engine, server_name, generation).await;
                break;
            }
            oauth::RefreshResult::NoCredentials => {
                tracing::warn!(server = %server_name, "no stored credentials, marking AuthRequired");
                require_sign_in(engine, server_name, generation).await;
                break;
            }
            oauth::RefreshResult::AuthError(e) => {
                tracing::warn!(
                    server = %server_name,
                    error = %e,
                    "token refresh rejected by authorization server, marking AuthRequired"
                );
                require_sign_in(engine, server_name, generation).await;
                break;
            }
            oauth::RefreshResult::TransientError(e) => {
                tracing::warn!(
                    server = %server_name,
                    error = %e,
                    retry_in_secs = REFRESH_POLL.as_secs(),
                    "token refresh failed (transient), retrying"
                );
                continue;
            }
        }

        match engine.reconnect_server(server_name).await {
            Ok(_) => {}
            Err(_)
                if engine.server_manager().health(server_name)
                    == Some(crate::types::ServerHealth::AuthRequired) =>
            {
                tracing::warn!(
                    server = %server_name,
                    "reconnect with fresh token failed (auth error), marked AuthRequired"
                );
                break;
            }
            Err(e) => {
                // The new token is stored; recovery keeps reconnecting until
                // a connection carries it.
                tracing::warn!(
                    server = %server_name,
                    error = %format_args!("{e:#}"),
                    "reconnect after token refresh failed; recovering"
                );
                engine.recover_server(server_name);
            }
        }
    }
}

/// Say that `server_name` needs its owner to sign in, unless the refresh loop
/// of `generation` was replaced, or its server removed, while it was refreshing.
async fn require_sign_in(engine: &Engine, server_name: &str, generation: u64) {
    let _reload = engine.reload_lock.lock().await;
    if engine.supervision.refresh_tasks.current(server_name) == Some(generation) {
        engine.server_manager().mark_auth_required(server_name);
    }
}

/// The settings a server start reads that apply without a restart.
fn apply_start_settings(servers: &ServerManager, config: &Config, config_path: &Path) {
    servers.set_secret_stores(crate::secrets::Stores::from_config(
        &config.secrets,
        config_path,
    ));
    servers.set_modern_upstream_enabled(config.modern_upstream_enabled);
    servers.set_own_http(config.http.clone());
}

fn publish_token_refresh_exchanged(engine: &Engine, server_name: &str) {
    engine.tool_router().publish_protocol_notification(
        crate::notifications::ProtocolNotification::TokenRefreshExchanged {
            server_id: Arc::from(server_name),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, TransportType};
    use std::sync::atomic::Ordering;

    fn oauth_mock_stdio_config() -> Config {
        let mut config = Config::default();
        config.servers.insert(
            "oauth-mock".to_string(),
            crate::config::ServerConfig {
                auth: Some("oauth".to_string()),
                oauth_client_id: Some("test-client".to_string()),
                oauth_scopes: Some(vec!["read".to_string()]),
                ..crate::test_helpers::mock_server("echo")
            },
        );
        config
    }

    /// `tools` feeds `args`, which needs a restart when it changes;
    /// `max_concurrent` applies live.
    fn mock_stdio_server_config(tools: &str, max_concurrent: usize) -> crate::config::ServerConfig {
        crate::config::ServerConfig {
            max_concurrent,
            ..crate::test_helpers::mock_server(tools)
        }
    }

    fn mock_stdio_config(name: &str, tools: &str) -> Config {
        let mut config = Config::default();
        config
            .servers
            .insert(name.to_string(), mock_stdio_server_config(tools, 1));
        config
    }

    async fn promotion_fixture() -> Arc<Engine> {
        let config = mock_stdio_config(
            "slack",
            "slack_auth_status,echo,delayed_write,unknown_write",
        );
        let engine = Engine::new(config.clone());
        engine
            .server_manager
            .start_and_register("slack", &config.servers["slack"])
            .await
            .unwrap();
        engine.tool_router.refresh_tools().await;
        engine
    }

    #[tokio::test]
    async fn slack_promotion_keeps_old_writer_until_idle() {
        let engine = promotion_fixture().await;
        let manager = engine.server_manager();
        let old = manager.get_upstream("slack").unwrap();
        let original = Arc::downgrade(&old);
        let generation = old.generation();
        drop(old);
        let call = engine.tool_router.call_tool("slack__delayed_write", None);
        tokio::pin!(call);
        tokio::select! {
            result = &mut call => panic!("write finished before promotion: {result:?}"),
            () = async {
                while manager.call_slots("slack").unwrap().available_permits() != 0 {
                    tokio::task::yield_now().await;
                }
            } => {}
        }
        let error = engine.promote_slack_candidate().await.unwrap_err();
        assert!(error.to_string().contains("unresolved"), "{error}");
        assert!(!original.upgrade().unwrap().client.is_closed());
        assert_eq!(
            manager.get_upstream("slack").unwrap().generation(),
            generation
        );
        assert_ne!(call.await.unwrap().is_error, Some(true));
        engine
            .tool_router
            .call_tool("slack__echo", None)
            .await
            .unwrap();
        engine.promote_slack_candidate().await.unwrap();
        assert_ne!(
            manager.get_upstream("slack").unwrap().generation(),
            generation
        );
        assert!(original.upgrade().is_none());
        engine
            .tool_router
            .call_tool("slack__echo", None)
            .await
            .unwrap();
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn slack_promotion_requires_status_to_be_advertised() {
        let engine = promotion_fixture().await;
        let old = engine.server_manager.get_upstream("slack").unwrap();
        let mut tools = (**old.tools.load()).clone();
        tools.retain(|tool| tool.name == "echo");
        old.tools.store(Arc::new(tools));
        let error = engine.promote_slack_candidate().await.unwrap_err();
        assert!(error.to_string().contains("not advertised"), "{error}");
        assert!(Arc::ptr_eq(
            &old,
            &engine.server_manager.get_upstream("slack").unwrap()
        ));
        drop(old);
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn slack_promotion_rolls_back_catalog_drift() {
        let engine = promotion_fixture().await;
        let old = engine.server_manager.get_upstream("slack").unwrap();
        let mut tools = (**old.tools.load()).clone();
        tools[0].description = Some("drift".into());
        old.tools.store(Arc::new(tools));
        let error = engine.promote_slack_candidate().await.unwrap_err();
        assert!(error.to_string().contains("catalog"), "{error}");
        assert!(Arc::ptr_eq(
            &old,
            &engine.server_manager.get_upstream("slack").unwrap()
        ));
        assert!(!old.client.is_transport_closed());
        engine
            .tool_router
            .call_tool("slack__echo", None)
            .await
            .unwrap();
        drop(old);
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn slack_promotion_preserves_prepared_approvals() {
        let engine = promotion_fixture().await;
        let args = serde_json::json!({"action":" prepare "})
            .as_object()
            .unwrap()
            .clone();
        engine
            .tool_router
            .call_tool("slack__echo", Some(args))
            .await
            .unwrap();
        let error = engine.promote_slack_candidate().await.unwrap_err();
        assert!(error.to_string().contains("approval"), "{error}");
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(301)).await;
        tokio::time::resume();
        engine.promote_slack_candidate().await.unwrap();
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn slack_promotion_refuses_unknown_outcome() {
        let engine = promotion_fixture().await;
        let result = engine
            .tool_router
            .call_tool("slack__unknown_write", None)
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content.unwrap()["error"]["code"],
            "outcome_unknown"
        );
        let error = engine.promote_slack_candidate().await.unwrap_err();
        assert!(error.to_string().contains("unresolved"), "{error}");
        engine
            .tool_router
            .call_tool("slack__echo", None)
            .await
            .unwrap();
        engine.shutdown().await;
    }

    /// Each healthy server's health task first waits a random 0-10 s so
    /// checks do not fire together. Three servers make it near-certain one of
    /// those waits outlasts the 2 s shutdown gives them, so a wait that ignores
    /// shutdown leaves its task running.
    #[tokio::test]
    async fn shutdown_right_after_start_does_not_wait_for_health_checks() {
        let mut config = Config::default();
        for name in ["a", "b", "c"] {
            config
                .servers
                .insert(name.into(), mock_stdio_server_config("echo", 1));
        }
        let engine = Engine::new(config);
        engine.start().await;
        assert!(engine.server_manager().get_upstream("a").is_some());

        engine.shutdown().await;
        assert!(engine.tracker.is_empty(), "a task outlived the shutdown");
    }

    #[tokio::test]
    async fn a_reload_starts_only_the_servers_that_are_on() {
        let engine = Engine::new(Config::default());
        let mut config = Config::default();
        config
            .servers
            .insert("on".into(), mock_stdio_server_config("echo", 1));
        let mut off = mock_stdio_server_config("echo", 1);
        off.enabled = false;
        config.servers.insert("off".into(), off);

        let report = engine.reload_config(config).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(engine.server_manager().get_upstream("on").is_some());
        assert!(engine.server_manager().get_upstream("off").is_none());
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn a_reload_starts_a_server_with_the_secret_store_it_adds() {
        let engine = Engine::new(Config::default());
        let dir = tempfile::tempdir().unwrap();
        let read = dir.path().join("read");
        let mut config = Config::default();
        config.secrets.stores.insert(
            "vault".into(),
            crate::config::CommandStoreConfig {
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    format!("touch '{}'; printf value", read.display()),
                ],
                timeout_secs: 5,
            },
        );
        let mut server = mock_stdio_server_config("echo", 1);
        server.env.insert("TOKEN".into(), "vault:token".into());
        config.servers.insert("vaulted".into(), server);

        let report = engine.reload_config(config).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(
            read.exists(),
            "the start followed the reference through the new store"
        );
        engine.shutdown().await;
    }

    /// A server started before its store existed holds the reference as
    /// text; the reload that adds the store restarts it.
    #[tokio::test]
    async fn a_reload_restarts_a_running_server_whose_store_it_adds() {
        let mut config = Config::default();
        let mut server = mock_stdio_server_config("echo", 1);
        server.env.insert("TOKEN".into(), "vault:token".into());
        config.servers.insert("vaulted".into(), server);
        let engine = Engine::new(config.clone());
        engine.start().await;
        assert!(engine.server_manager().get_upstream("vaulted").is_some());

        let dir = tempfile::tempdir().unwrap();
        let read = dir.path().join("read");
        config.secrets.stores.insert(
            "vault".into(),
            crate::config::CommandStoreConfig {
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    format!("touch '{}'; printf value", read.display()),
                ],
                timeout_secs: 5,
            },
        );
        let report = engine.reload_config(config).await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.changed, vec!["vaulted"]);
        assert!(read.exists(), "the restart followed the reference");
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn clients_hear_a_reload_add_or_remove_a_servers_tools() {
        let engine = Engine::new(Config::default());
        let mut notifications = engine.tool_router().subscribe_notifications();
        let mut told_tools_changed = || {
            std::iter::from_fn(|| notifications.try_recv().ok())
                .any(|n| n == crate::notifications::ProtocolNotification::ToolListChanged)
        };

        engine.reload_config(mock_stdio_config("foo", "echo")).await;
        assert!(told_tools_changed(), "server added");

        engine.reload_config(Config::default()).await;
        assert!(told_tools_changed(), "server removed");

        engine.reload_config(Config::default()).await;
        assert!(!told_tools_changed(), "nothing changed");
        engine.shutdown().await;
    }

    /// Renames, groups, the call limit and the breaker apply to a running
    /// server.
    #[tokio::test]
    async fn settings_that_need_no_restart_apply_to_the_running_server() {
        let config = mock_stdio_config("foo", "echo");
        let engine = Engine::new(config.clone());
        engine.start().await;
        let before = engine
            .server_manager()
            .get_upstream("foo")
            .expect("foo runs");

        let mut edited = config;
        let foo = edited.servers.get_mut("foo").expect("foo configured");
        foo.tool_renames.insert("echo".into(), "say".into());
        foo.max_concurrent = 3;
        foo.circuit_breaker_enabled = false;
        let report = engine.reload_config(edited).await;

        assert!(report.unchanged.contains(&"foo".to_string()), "{report:?}");
        let after = engine
            .server_manager()
            .get_upstream("foo")
            .expect("foo runs");
        assert!(Arc::ptr_eq(&before, &after), "foo was restarted");
        let names: Vec<String> = engine
            .tool_router()
            .list_tools_for_client(crate::types::ClientType::Unknown)
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert!(names.iter().any(|name| name.ends_with("say")), "{names:?}");
        assert!(
            !names.iter().any(|name| name.ends_with("echo")),
            "{names:?}"
        );
        let slots = engine
            .server_manager()
            .call_slots("foo")
            .expect("foo has slots");
        assert_eq!(slots.available_permits(), 3);
        assert!(engine.server_manager().circuit_breaker("foo").is_none());
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn reload_updates_modern_downstream_gate_without_rebuilding_engine() {
        let engine = Engine::new(Config::default());
        assert!(!engine.tool_router().modern_downstream_enabled());

        let mut enabled = Config::default();
        enabled.http.modern_downstream_enabled = true;
        let report = engine.reload_config(enabled).await;
        assert!(report.settings_changed);
        assert!(engine.tool_router().modern_downstream_enabled());

        let report = engine.reload_config(Config::default()).await;
        assert!(report.settings_changed);
        assert!(!engine.tool_router().modern_downstream_enabled());
    }

    /// A server marked down is not called, so its tools must leave the list
    /// with it.
    #[tokio::test]
    async fn a_failed_reconnect_takes_the_servers_tools_off_the_list() {
        let engine = Engine::new(mock_stdio_config("foo", "echo"));
        engine.start().await;
        let listed = || {
            engine
                .tool_router()
                .list_tools_for_client(crate::types::ClientType::Unknown)
                .iter()
                .any(|tool| tool.name.ends_with("echo"))
        };
        assert!(listed(), "a running server's tools are listed");

        let mut config = Config::clone(&engine.config());
        let broken = config.servers.get_mut("foo").unwrap();
        broken.command = Some("/nonexistent/plug-reconnect-test-binary".to_string());
        let broken = broken.clone();
        engine.config.store(Arc::new(config));
        engine
            .start_and_commit("foo", &broken)
            .await
            .expect_err("the replacement cannot start");
        assert_eq!(
            engine.server_manager().health("foo"),
            Some(crate::types::ServerHealth::Failed)
        );

        tokio::time::timeout(Duration::from_secs(5), async {
            while listed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a failed server's tools leave the list");

        engine.shutdown().await;
    }

    // `Engine::commit_replacement` keeps a reconnect or restart from
    // bringing back a server that a concurrent reload removed or changed.

    async fn started_but_not_committed() -> (Arc<Engine>, ServerConfig, UpstreamServer) {
        let engine = Engine::new(mock_stdio_config("foo", "echo"));
        let snapshot = engine
            .config()
            .servers
            .get("foo")
            .expect("foo configured")
            .clone();

        let upstream = engine
            .server_manager()
            .start_server("foo", &snapshot)
            .await
            .expect("mock upstream connects");
        (engine, snapshot, upstream)
    }

    #[tokio::test]
    async fn commit_installs_when_config_unchanged() {
        let (engine, snapshot, upstream) = started_but_not_committed().await;

        let outcome = engine.commit_replacement("foo", &snapshot, upstream).await;
        assert!(matches!(outcome, Reconnect::Reconnected));
        assert!(
            engine.server_manager().get_upstream("foo").is_some(),
            "committed upstream should be installed"
        );

        engine.shutdown().await;
    }

    #[tokio::test]
    async fn commit_discards_connection_started_before_modern_upstream_gate_flip() {
        let mut initial = mock_stdio_config("foo", "echo");
        initial
            .servers
            .get_mut("foo")
            .expect("foo configured")
            .protocol_mode = crate::config::UpstreamProtocolMode::Auto;
        let engine = Engine::new(initial.clone());
        let snapshot = initial.servers["foo"].clone();

        // Gate-off forces this Auto server through legacy initialize.
        let stale = engine
            .server_manager()
            .start_server("foo", &snapshot)
            .await
            .expect("stale legacy connection opens");
        assert_eq!(stale.protocol_era, crate::protocol::ProtocolEra::Legacy);

        // A real reload flips the gate and installs the authoritative modern
        // replacement while the old reconnect remains parked.
        let mut enabled = initial;
        enabled.modern_upstream_enabled = true;
        engine.reload_config(enabled).await;
        let installed = engine
            .server_manager()
            .get_upstream("foo")
            .expect("reload installed replacement");
        assert_eq!(installed.protocol_era, crate::protocol::ProtocolEra::Modern);

        let outcome = engine.commit_replacement("foo", &snapshot, stale).await;
        assert!(matches!(outcome, Reconnect::Abandoned));
        assert_eq!(
            engine
                .server_manager()
                .get_upstream("foo")
                .expect("authoritative replacement remains")
                .protocol_era,
            crate::protocol::ProtocolEra::Modern
        );

        engine.shutdown().await;
    }

    /// A reconnect that finishes after its server was removed must not bring
    /// it back.
    #[tokio::test]
    async fn commit_discards_when_server_removed() {
        let (engine, snapshot, upstream) = started_but_not_committed().await;

        engine.reload_config(Config::default()).await;

        let outcome = engine.commit_replacement("foo", &snapshot, upstream).await;
        assert!(matches!(outcome, Reconnect::Abandoned));
        assert!(
            engine.server_manager().get_upstream("foo").is_none(),
            "removed server must not be resurrected by a stale commit"
        );

        engine.shutdown().await;
    }

    /// A reload restarted "foo" with new args; the stale commit is dropped
    /// and leaves the reload's instance alone.
    #[tokio::test]
    async fn commit_discards_on_material_change() {
        let (engine, snapshot, upstream) = started_but_not_committed().await;

        let mut changed_config = Config::default();
        changed_config
            .servers
            .insert("foo".to_string(), mock_stdio_server_config("echo,greet", 1));
        let report = engine.reload_config(changed_config).await;
        assert!(
            report.errors.is_empty(),
            "reload should start the changed server cleanly: {:?}",
            report.errors
        );
        assert!(report.changed.contains(&"foo".to_string()));

        let reload_installed = engine
            .server_manager()
            .get_upstream("foo")
            .expect("reload should have installed its own replacement");

        let outcome = engine.commit_replacement("foo", &snapshot, upstream).await;
        assert!(matches!(outcome, Reconnect::Abandoned));

        let still_installed = engine
            .server_manager()
            .get_upstream("foo")
            .expect("reload-installed instance must remain");
        assert!(
            Arc::ptr_eq(&reload_installed, &still_installed),
            "a stale commit must not disturb the reload-installed upstream"
        );

        engine.shutdown().await;
    }

    /// A reload changed only `max_concurrent`, which does not restart the
    /// server, so the commit must still install: comparing whole configs would
    /// throw away a working reconnection and leave the server down.
    #[tokio::test]
    async fn commit_installs_on_non_material_change() {
        let (engine, snapshot, upstream) = started_but_not_committed().await;

        let mut unchanged_config = Config::default();
        unchanged_config
            .servers
            .insert("foo".to_string(), mock_stdio_server_config("echo", 7));
        let report = engine.reload_config(unchanged_config).await;
        assert!(report.unchanged.contains(&"foo".to_string()));
        assert!(
            engine.server_manager().get_upstream("foo").is_none(),
            "reload must not have started anything for an unchanged server"
        );

        let outcome = engine.commit_replacement("foo", &snapshot, upstream).await;
        assert!(
            matches!(outcome, Reconnect::Reconnected),
            "non-material config drift must not discard a successful reconnect \
             (regression test for the whole-struct-equality bug)"
        );
        assert!(engine.server_manager().get_upstream("foo").is_some());

        engine.shutdown().await;
    }

    /// `$NAME`, `file:NAME` and what a server inherits all read one `.env`:
    /// the one beside the config the engine runs, before and after a reload.
    #[tokio::test]
    async fn a_server_reads_the_dotenv_beside_the_config_in_use() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "PLUG_TEST_KEY=a-key\nPLUG_TEST_INHERITED=beside-the-config\n",
        )
        .unwrap();
        let mut server = mock_stdio_server_config("echo", 1);
        server.command = Some("/bin/sh".to_string());
        server.args = vec![
            "-c".to_string(),
            "echo \"ran with $PLUG_TEST_INHERITED\" >&2; exit 1".to_string(),
        ];
        server
            .env
            .insert("TOKEN".to_string(), "file:PLUG_TEST_KEY".to_string());

        let engine = Engine::for_file(Config::default(), dir.path().join("config.toml"));
        for _ in 0..2 {
            let error = engine
                .server_manager()
                .start_server("foo", &server)
                .await
                .err()
                .expect("the server exits at once");
            assert!(
                format!("{error:#}").contains("ran with beside-the-config"),
                "{error:#}"
            );
            engine.reload_config(Config::default()).await;
        }
        engine.shutdown().await;
    }

    /// A failed reconnect is one attempt: the caller decides what comes next.
    #[tokio::test]
    async fn reconnect_makes_one_attempt() {
        let dial_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = axum::Router::new().route(
            "/mcp",
            axum::routing::post({
                let dial_count = Arc::clone(&dial_count);
                move || {
                    dial_count.fetch_add(1, Ordering::SeqCst);
                    async { axum::http::StatusCode::SERVICE_UNAVAILABLE }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test upstream");
        let address = listener.local_addr().expect("test upstream address");
        let upstream_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut config = Config::default();
        config.servers.insert(
            "foo".to_string(),
            crate::config::ServerConfig {
                transport: TransportType::Http,
                url: Some(format!("http://{address}/mcp")),
                ..Default::default()
            },
        );
        let engine = Engine::new(config);

        let result = engine.reconnect_server("foo").await;
        assert!(result.is_err(), "{result:?}");
        assert_eq!(dial_count.load(Ordering::SeqCst), 1);
        assert!(engine.server_manager().get_upstream("foo").is_none());

        engine.shutdown().await;
        upstream_task.abort();
    }

    #[tokio::test]
    async fn engine_restart_rate_limit() {
        let engine = Engine::new(Config::default());
        let _ = engine.restart_server("test-server").await;

        let result = engine.restart_server("test-server").await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("rate limited"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn engine_restart_unknown_server() {
        let engine = Engine::new(Config::default());
        let result = engine.restart_server("nonexistent").await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("unknown server"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn engine_restart_respawns_refresh_loop_for_oauth_server() {
        let engine = Engine::new(oauth_mock_stdio_config());
        engine.start().await;
        let refresh_tasks = &engine.supervision().refresh_tasks;
        let before = refresh_tasks.current("oauth-mock");
        assert!(before.is_some());

        engine
            .restart_server("oauth-mock")
            .await
            .expect("restart server");

        let after = refresh_tasks.current("oauth-mock");
        assert!(after.is_some() && after != before);

        engine.shutdown().await;
    }

    #[tokio::test]
    async fn a_failed_refresh_asks_for_no_sign_in_to_a_server_since_removed() {
        let engine = Engine::new(oauth_mock_stdio_config());
        let generation = engine.supervision.refresh_tasks.next("oauth-mock");
        require_sign_in(&engine, "oauth-mock", generation).await;
        assert_eq!(
            engine.server_manager().health("oauth-mock"),
            Some(crate::types::ServerHealth::AuthRequired)
        );

        engine.reload_config(Config::default()).await;
        assert_eq!(engine.server_manager().health("oauth-mock"), None);
        require_sign_in(&engine, "oauth-mock", generation).await;
        assert_eq!(engine.server_manager().health("oauth-mock"), None);
        engine.shutdown().await;
    }

    /// The app's per-tool switch and `plug tools disable` write
    /// `disabled_tools` through `SetToolEnabled`; the running daemon lists
    /// and stops listing the tool without a restart.
    #[tokio::test]
    async fn turning_a_tool_off_and_on_applies_without_a_restart() {
        let config = mock_stdio_config("foo", "echo,add");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        crate::operator::persist_config_atomic(&path, &config).unwrap();
        let engine = Engine::for_file(config, path.clone());
        engine.start().await;
        let listed = || -> Vec<String> {
            engine
                .tool_router()
                .list_tools_for_client(crate::types::ClientType::Unknown)
                .iter()
                .map(|tool| tool.name.to_string())
                .collect()
        };
        let echo = listed()
            .into_iter()
            .find(|name| name.ends_with("echo"))
            .expect("echo is listed");
        let mut notifications = engine.tool_router().subscribe_notifications();

        let (_, report) = engine
            .apply_operator_mutation(
                crate::operator::OperatorMutation::SetToolEnabled {
                    tool: echo.clone(),
                    enabled: false,
                },
                None,
            )
            .await
            .unwrap();
        assert!(report.restart_required.is_empty(), "{report:?}");
        let names = listed();
        assert!(!names.contains(&echo), "{names:?}");
        assert!(names.iter().any(|name| name.ends_with("add")), "{names:?}");
        assert!(matches!(
            notifications.try_recv(),
            Ok(crate::notifications::ProtocolNotification::ToolListChanged)
        ));

        engine
            .apply_operator_mutation(
                crate::operator::OperatorMutation::SetToolEnabled {
                    tool: echo.clone(),
                    enabled: true,
                },
                None,
            )
            .await
            .unwrap();
        assert!(listed().contains(&echo));
        engine.shutdown().await;
    }

    /// Renaming a server keeps its tools off, whichever way the new name
    /// changes the names they are listed under.
    #[tokio::test]
    async fn a_renamed_servers_tools_stay_off() {
        let mut config = mock_stdio_config("slack", "echo,slack_echo2,chat_add,greet");
        config.clients.insert(
            "stdio:cursor".into(),
            crate::config::ClientSettings {
                blocked_tools: vec!["Slack__ec*".into()],
                ..Default::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        crate::operator::persist_config_atomic(&path, &config).unwrap();
        let engine = Engine::for_file(config, path.clone());
        engine.start().await;
        let listed = || -> Vec<String> {
            engine
                .tool_router()
                .list_tools_for_client(crate::types::ClientType::Unknown)
                .iter()
                .map(|tool| tool.name.to_string())
                .collect()
        };
        assert_eq!(
            listed(),
            [
                "Slack__chat_add",
                "Slack__echo",
                "Slack__echo2",
                "Slack__greet"
            ]
        );
        let set = |tool: &str| crate::operator::OperatorMutation::SetToolEnabled {
            tool: tool.into(),
            enabled: false,
        };
        for tool in ["Slack__echo", "Slack__echo2", "Slack__chat_add"] {
            engine
                .apply_operator_mutation(set(tool), None)
                .await
                .unwrap();
        }
        assert_eq!(listed(), ["Slack__greet"]);

        engine
            .apply_operator_mutation(
                crate::operator::OperatorMutation::RenameServer {
                    old_name: "slack".into(),
                    new_name: "chat".into(),
                },
                None,
            )
            .await
            .unwrap();
        // `slack_echo2` gets its first word back and `chat_add` loses its own.
        assert_eq!(listed(), ["Chat__greet"]);
        for tool in ["Chat__echo", "Chat__slack_echo2"] {
            assert!(
                !engine
                    .tool_router()
                    .client_may_use_tool(Some("stdio:cursor"), tool),
                "{tool}"
            );
        }
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn operator_mutation_persists_and_reloads_under_engine_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let engine = Engine::for_file(Config::default(), path.clone());
        crate::operator::persist_config_atomic(&path, &Config::default()).unwrap();
        let server: crate::config::ServerConfig = serde_json::from_value(serde_json::json!({
            "command": "echo",
            "enabled": false
        }))
        .unwrap();

        let (result, report) = engine
            .apply_operator_mutation(
                crate::operator::OperatorMutation::AddServer {
                    name: "fixture".into(),
                    server,
                },
                None,
            )
            .await
            .unwrap();

        assert_eq!(result.server.unwrap().name, "fixture");
        assert!(report.added.contains(&"fixture".to_string()));
        assert!(engine.config().servers.contains_key("fixture"));
        assert!(
            crate::config::load_editable_config(&path)
                .unwrap()
                .servers
                .contains_key("fixture")
        );
    }

    #[test]
    fn a_server_edit_validates_under_its_own_name_and_an_add_does_not() {
        let mut config = mock_stdio_config("echo", "a");
        config
            .servers
            .insert("other".to_string(), mock_stdio_server_config("b", 1));
        let engine = Engine::new(config);
        let edited = mock_stdio_server_config("c", 2);

        let summary = engine
            .validate_server_draft("echo", &edited, true)
            .expect("an edit keeps its own name");
        assert_eq!(summary.name, "echo");

        for taken in ["echo", "other"] {
            let error = engine
                .validate_server_draft(taken, &edited, false)
                .unwrap_err();
            assert_eq!(
                crate::operator::NameTaken::code_or(&error, "OTHER"),
                crate::operator::NameTaken::CODE,
                "{taken}"
            );
        }
        engine
            .validate_server_draft("new", &edited, false)
            .expect("a free name is added");
    }

    #[tokio::test]
    async fn restarting_a_server_that_is_off_leaves_it_off() {
        let mut config = Config::default();
        config.servers.insert(
            "resting".into(),
            serde_json::from_value(serde_json::json!({ "command": "echo", "enabled": false }))
                .unwrap(),
        );
        let engine = Engine::new(config);
        let error = engine.restart_server("resting").await.unwrap_err();
        assert_eq!(error.to_string(), "resting is off; turn it on to start it");
        assert!(engine.server_manager.get_upstream("resting").is_none());
    }

    #[tokio::test]
    async fn a_key_typed_into_a_server_is_written_as_a_reference() {
        use crate::secrets::SecretStore;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let engine = Engine::for_file(Config::default(), path.clone());
        crate::operator::persist_config_atomic(&path, &Config::default()).unwrap();
        let server: crate::config::ServerConfig = serde_json::from_value(serde_json::json!({
            "command": "echo",
            "enabled": false,
            "env": { "API_TOKEN": "typed-engine-value", "MODE": "fast" }
        }))
        .unwrap();

        engine
            .apply_operator_mutation(
                crate::operator::OperatorMutation::AddServer {
                    name: "keeper".into(),
                    server,
                },
                None,
            )
            .await
            .unwrap();

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("typed-engine-value"), "{written}");
        let saved = crate::config::load_editable_config(&path).unwrap();
        assert_eq!(
            saved.servers["keeper"].env["API_TOKEN"],
            "keychain:keeper.API_TOKEN"
        );
        assert_eq!(saved.servers["keeper"].env["MODE"], "fast");
        let keychain = crate::secrets::Keychain;
        assert_eq!(
            keychain.get("keeper.API_TOKEN").unwrap().unwrap().as_str(),
            "typed-engine-value"
        );

        engine
            .apply_operator_mutation(
                crate::operator::OperatorMutation::RemoveServer {
                    name: "keeper".into(),
                },
                None,
            )
            .await
            .unwrap();
        assert!(keychain.get("keeper.API_TOKEN").unwrap().is_none());
    }

    /// A second account keeps using the first one's key after that server is
    /// removed. A new server of the old name must not replace it.
    #[tokio::test]
    async fn a_new_server_leaves_a_key_another_server_uses() {
        use crate::operator::OperatorMutation;
        use crate::secrets::SecretStore;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[servers.lent-work]
command = "echo"
enabled = false
auth_token = "keychain:lent.token"
"#,
        )
        .unwrap();
        let engine = Engine::for_file(
            crate::config::load_config(Some(&path)).unwrap(),
            path.clone(),
        );
        let keychain = crate::secrets::Keychain;
        keychain
            .set("lent.token", &"work".to_string().into())
            .unwrap();
        let typed = |token: &str| -> ServerConfig {
            serde_json::from_value(serde_json::json!({
                "command": "echo", "enabled": false, "auth_token": token
            }))
            .unwrap()
        };
        let held = |name: &str| {
            keychain
                .get(name)
                .unwrap()
                .map(|value| value.as_str().to_string())
        };
        let own_name = || {
            let saved = crate::config::load_editable_config(&path).unwrap();
            let token = saved.servers["lent"].auth_token.clone().unwrap();
            token
                .as_str()
                .strip_prefix("keychain:")
                .unwrap()
                .to_string()
        };

        engine
            .apply_operator_mutation(
                OperatorMutation::AddServer {
                    name: "lent".into(),
                    server: typed("new"),
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(held("lent.token").as_deref(), Some("work"));
        assert_eq!(held(&own_name()).as_deref(), Some("new"));

        engine
            .apply_operator_mutation(
                OperatorMutation::UpdateServer {
                    name: "lent".into(),
                    server: typed("newer"),
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(held("lent.token").as_deref(), Some("work"));
        let own = own_name();
        assert_eq!(held(&own).as_deref(), Some("newer"));

        engine
            .apply_operator_mutation(
                OperatorMutation::RemoveServer {
                    name: "lent".into(),
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(held(&own), None);
        assert_eq!(held("lent.token").as_deref(), Some("work"));
    }

    #[tokio::test]
    async fn a_start_that_fails_after_its_server_is_removed_leaves_no_trace() {
        let dir = tempfile::tempdir().unwrap();
        let removed = dir.path().join("removed");
        let mut config = Config::default();
        config.servers.insert(
            "leaving".into(),
            ServerConfig {
                command: Some("sh".into()),
                args: vec![
                    "-c".into(),
                    format!(
                        "until [ -e '{}' ]; do sleep 0.05; done; exit 1",
                        removed.display()
                    ),
                ],
                ..Default::default()
            },
        );
        let engine = Engine::new(config);
        let starting = tokio::spawn({
            let engine = Arc::clone(&engine);
            async move { engine.reconnect_server("leaving").await }
        });
        while engine.supervision.starting.claim("leaving").is_some() {
            tokio::task::yield_now().await;
        }
        engine.reload_config(Config::default()).await;
        std::fs::write(&removed, "").unwrap();
        assert!(!matches!(
            starting.await.unwrap(),
            Ok(Reconnect::Reconnected)
        ));
        assert!(engine.server_statuses().is_empty());
        engine.shutdown().await;
    }

    /// A renamed server's keys go by its new name, so removing it later
    /// leaves none behind. A rename that is not saved moves nothing.
    #[tokio::test]
    async fn a_renamed_server_takes_its_keys_with_it() {
        use crate::operator::OperatorMutation;
        use crate::secrets::SecretStore;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let file = r#"
[servers.before-move]
command = "echo"
enabled = false
auth_token = "keychain:before-move.token"

[servers.before-move.env]
API_KEY = "file:before-move.API_KEY"
SHARED_KEY = "keychain:my-own-name"
"#;
        std::fs::write(&path, file).unwrap();
        let engine = Engine::for_file(
            crate::config::load_config(Some(&path)).unwrap(),
            path.clone(),
        );
        let keychain = crate::secrets::Keychain;
        let stores = engine.server_manager().secret_stores();
        let env = stores.get(crate::secrets::FILE).unwrap();
        let held = |store: &dyn SecretStore, name: &str| {
            store.get(name).unwrap().map(|v| v.as_str().to_string())
        };
        keychain
            .set("before-move.token", &"bearer".to_string().into())
            .unwrap();
        keychain
            .set("my-own-name", &"mine".to_string().into())
            .unwrap();
        env.set("before-move.API_KEY", &"filed".to_string().into())
            .unwrap();
        let rename = || OperatorMutation::RenameServer {
            old_name: "before-move".into(),
            new_name: "after-move".into(),
        };

        // Refused: another server in the file has no command.
        std::fs::write(&path, format!("{file}\n[servers.broken]\nenabled = true\n")).unwrap();
        engine
            .apply_operator_mutation(rename(), None)
            .await
            .unwrap_err();
        assert_eq!(
            held(&keychain, "before-move.token").as_deref(),
            Some("bearer")
        );
        assert_eq!(
            held(&**env, "before-move.API_KEY").as_deref(),
            Some("filed")
        );
        assert_eq!(held(&keychain, "after-move.token"), None);
        assert_eq!(held(&**env, "after-move.API_KEY"), None);

        std::fs::write(&path, file).unwrap();
        engine
            .apply_operator_mutation(rename(), None)
            .await
            .unwrap();
        let saved = crate::config::load_editable_config(&path).unwrap();
        let server = &saved.servers["after-move"];
        assert_eq!(
            server.auth_token.as_ref().unwrap().as_str(),
            "keychain:after-move.token"
        );
        assert_eq!(server.env["API_KEY"], "file:after-move.API_KEY");
        assert_eq!(server.env["SHARED_KEY"], "keychain:my-own-name");
        assert_eq!(
            held(&keychain, "after-move.token").as_deref(),
            Some("bearer")
        );
        assert_eq!(held(&**env, "after-move.API_KEY").as_deref(), Some("filed"));
        assert_eq!(held(&keychain, "before-move.token"), None);
        assert_eq!(held(&**env, "before-move.API_KEY"), None);

        engine
            .apply_operator_mutation(
                OperatorMutation::RemoveServer {
                    name: "after-move".into(),
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(held(&keychain, "after-move.token"), None);
        assert_eq!(held(&**env, "after-move.API_KEY"), None);
        assert_eq!(held(&keychain, "my-own-name").as_deref(), Some("mine"));
    }

    #[tokio::test]
    async fn a_key_left_untouched_in_an_edit_leaves_the_file_too() {
        use crate::secrets::SecretStore;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[servers.older]
command = "echo"
enabled = false

[servers.older.env]
API_TOKEN = "written-in-the-clear"
FROM_ENV = "$HOME"
"#,
        )
        .unwrap();
        let config = crate::config::load_config(Some(&path)).unwrap();
        let engine = Engine::for_file(config, path.clone());
        // What a client is given to edit: every value hidden.
        let mut edited = engine.config().servers["older"].redacted();
        edited.args = vec!["hello".into()];

        engine
            .apply_operator_mutation(
                crate::operator::OperatorMutation::UpdateServer {
                    name: "older".into(),
                    server: edited,
                },
                None,
            )
            .await
            .unwrap();

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("written-in-the-clear"), "{written}");
        let saved = crate::config::load_editable_config(&path).unwrap();
        assert_eq!(
            saved.servers["older"].env["API_TOKEN"],
            "keychain:older.API_TOKEN"
        );
        assert_eq!(saved.servers["older"].env["FROM_ENV"], "$HOME");
        assert_eq!(saved.servers["older"].args, ["hello"]);
        assert_eq!(
            crate::secrets::Keychain
                .get("older.API_TOKEN")
                .unwrap()
                .unwrap()
                .as_str(),
            "written-in-the-clear"
        );
    }

    /// An imported server's key is stored under the name the server goes
    /// in under, renamed or not.
    #[tokio::test]
    async fn an_imported_key_is_kept_under_the_name_the_server_gets() {
        use crate::secrets::SecretStore;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let engine = Engine::for_file(Config::default(), path.clone());
        let mut config = Config::default();
        config.servers.insert(
            "github".into(),
            crate::config::ServerConfig {
                command: Some("gh-mcp".into()),
                enabled: false,
                ..Default::default()
            },
        );
        crate::operator::persist_config_atomic(&path, &config).unwrap();
        let server: crate::config::ServerConfig = serde_json::from_value(serde_json::json!({
            "command": "npx",
            "enabled": false,
            "env": { "GITHUB_TOKEN": "typed-into-cursor" }
        }))
        .unwrap();

        let (result, _) = engine
            .apply_operator_mutation(
                crate::operator::OperatorMutation::ImportServers {
                    servers: vec![crate::import::ImportedServer {
                        name: "github".into(),
                        source_target: "cursor".into(),
                        server,
                    }],
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(result.imported.unwrap()[0].name, "github-cursor");
        let saved = crate::config::load_editable_config(&path).unwrap();
        assert_eq!(
            saved.servers["github-cursor"].env["GITHUB_TOKEN"],
            "keychain:github-cursor.GITHUB_TOKEN"
        );
        assert_eq!(
            crate::secrets::Keychain
                .get("github-cursor.GITHUB_TOKEN")
                .unwrap()
                .unwrap()
                .as_str(),
            "typed-into-cursor"
        );
    }

    #[tokio::test]
    async fn a_key_is_kept_in_the_store_that_was_chosen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let engine = Engine::for_file(Config::default(), path.clone());
        crate::operator::persist_config_atomic(&path, &Config::default()).unwrap();
        let server = || -> crate::config::ServerConfig {
            serde_json::from_value(serde_json::json!({
                "command": "echo",
                "enabled": false,
                "env": { "API_TOKEN": "typed-for-the-file" }
            }))
            .unwrap()
        };
        let add = |name: &str| crate::operator::OperatorMutation::AddServer {
            name: name.into(),
            server: server(),
        };

        engine
            .apply_operator_mutation(add("filed"), Some(crate::secrets::FILE))
            .await
            .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(!written.contains("typed-for-the-file"), "{written}");
        let saved = crate::config::load_editable_config(&path).unwrap();
        assert_eq!(
            saved.servers["filed"].env["API_TOKEN"],
            "file:filed.API_TOKEN"
        );
        let stores = engine.server_manager().secret_stores();
        let file = stores.get(crate::secrets::FILE).unwrap();
        assert_eq!(
            file.get("filed.API_TOKEN").unwrap().unwrap().as_str(),
            "typed-for-the-file"
        );

        engine
            .apply_operator_mutation(
                crate::operator::OperatorMutation::RemoveServer {
                    name: "filed".into(),
                },
                None,
            )
            .await
            .unwrap();
        assert!(file.get("filed.API_TOKEN").unwrap().is_none());

        // A second server of the same name is refused, and the key the
        // first one works with is still the one stored.
        engine
            .apply_operator_mutation(add("twice"), Some(crate::secrets::FILE))
            .await
            .unwrap();
        let mut other = server();
        other.env.insert("API_TOKEN".into(), "typed-again".into());
        engine
            .apply_operator_mutation(
                crate::operator::OperatorMutation::AddServer {
                    name: "twice".into(),
                    server: other,
                },
                Some(crate::secrets::FILE),
            )
            .await
            .unwrap_err();
        assert_eq!(
            file.get("twice.API_TOKEN").unwrap().unwrap().as_str(),
            "typed-for-the-file"
        );

        // A refused change and an accepted one at the same moment: the
        // refused one must not undo the key the accepted one stored.
        let with = |value: &str| {
            let mut server = server();
            server.env.insert("API_TOKEN".into(), value.into());
            server
        };
        let (refused, accepted) = tokio::join!(
            engine.apply_operator_mutation(
                crate::operator::OperatorMutation::AddServer {
                    name: "twice".into(),
                    server: with("refused"),
                },
                Some(crate::secrets::FILE),
            ),
            engine.apply_operator_mutation(
                crate::operator::OperatorMutation::UpdateServer {
                    name: "twice".into(),
                    server: with("accepted"),
                },
                Some(crate::secrets::FILE),
            ),
        );
        refused.unwrap_err();
        accepted.unwrap();
        assert_eq!(
            file.get("twice.API_TOKEN").unwrap().unwrap().as_str(),
            "accepted"
        );

        // 1Password is read, never written, so it is not a place to keep a key.
        let error = engine
            .apply_operator_mutation(add("refused"), Some("op"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("cannot write keys"), "{error}");
        assert!(
            !crate::config::load_editable_config(&path)
                .unwrap()
                .servers
                .contains_key("refused")
        );
    }

    /// A reload reads the file once it is its turn. One that read it first
    /// would undo a change saved while it waited.
    #[tokio::test]
    async fn a_reload_that_waited_applies_the_file_as_it_is_now() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "tool_filter_enabled = true\n").unwrap();
        let engine = Engine::for_file(Config::default(), path.clone());

        let guard = engine.reload_lock.lock().await;
        let mut reload = std::pin::pin!(engine.reload_from_disk());
        assert!(futures::poll!(reload.as_mut()).is_pending());
        std::fs::write(&path, "tool_filter_enabled = false\n").unwrap();
        drop(guard);
        reload.await.unwrap();
        assert!(!engine.config().tool_filter_enabled);

        std::fs::write(&path, "not a config").unwrap();
        engine.reload_from_disk().await.unwrap_err();
        assert!(!engine.config().tool_filter_enabled);
    }

    #[tokio::test]
    async fn operator_mutation_reloads_with_env_refs_expanded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[servers.fixture]
command = "echo"
enabled = false

[servers.fixture.env]
HOME_DIR = "$HOME"
"#,
        )
        .unwrap();
        let config = crate::config::load_config(Some(&path)).unwrap();
        assert_ne!(config.servers["fixture"].env["HOME_DIR"], "$HOME");
        let engine = Engine::for_file(config, path.clone());

        let (_, report) = engine
            .apply_operator_mutation(
                crate::operator::OperatorMutation::SetToolEnabled {
                    tool: "fixture__noop".into(),
                    enabled: false,
                },
                None,
            )
            .await
            .unwrap();

        assert!(
            report.unchanged.contains(&"fixture".to_string()),
            "an unrelated mutation must not restart a server with $VAR env: {report:?}"
        );
        assert_ne!(engine.config().servers["fixture"].env["HOME_DIR"], "$HOME");
        let persisted = crate::config::load_editable_config(&path).unwrap();
        assert_eq!(persisted.servers["fixture"].env["HOME_DIR"], "$HOME");
    }

    #[tokio::test]
    async fn reload_preserves_failed_server_visibility_for_added_server() {
        use crate::config::ServerConfig;

        let engine = Engine::new(Config::default());
        engine.start().await;

        let mut new_config = Config::default();
        new_config.servers.insert(
            "broken".to_string(),
            ServerConfig {
                command: Some("definitely-not-a-real-command".to_string()),
                ..Default::default()
            },
        );

        let report = engine.reload_config(new_config).await;
        assert!(
            !report.errors.is_empty(),
            "expected reload failure for invalid command"
        );
        assert!(
            engine
                .supervision()
                .health_tasks
                .current("broken")
                .is_some(),
            "a server that could not start during a reload is still watched, so it is retried"
        );

        let statuses = engine.server_statuses();
        let broken = statuses
            .iter()
            .find(|status| status.server_id == "broken")
            .expect("failed server should remain visible");
        assert_eq!(broken.health, crate::types::ServerHealth::Failed);
        assert_eq!(broken.tool_count, 0);

        engine.shutdown().await;
    }

    /// The daemon binds its socket before `start` runs and gates capability
    /// negotiation on this signal, so a readiness flag that never flips would
    /// hang every MCP request instead of answering late.
    #[tokio::test]
    async fn readiness_flips_once_start_finishes() {
        let engine = Engine::new(Config::default());
        assert!(!engine.is_ready());

        let waiting = {
            let engine = engine.clone();
            tokio::spawn(async move { engine.wait_until_ready().await })
        };
        engine.start().await;

        assert!(engine.is_ready());
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .expect("waiter should resolve once start finishes")
            .expect("waiter task");

        // A subscriber created after the fact must see the same answer.
        tokio::time::timeout(Duration::from_secs(5), engine.wait_until_ready())
            .await
            .expect("a late waiter should not block");
    }
}
