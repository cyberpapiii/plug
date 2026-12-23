//! Opt-in handoff of the local stdio Slack fork. Only Plug tools/call
//! traffic is fenced. No token, message or tool arguments are kept.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, ensure};
use rmcp::model::{CallToolRequestParams, ServerResult};
use rmcp::service::ServiceError;
use tokio::time::Instant;

use crate::config::SLACK_SERVER;

use super::{ServerManager, UpstreamServer, retire_upstream_owned};

#[derive(Default)]
pub(super) struct SlackActivity {
    active: usize,
    uncertain: bool,
    last_prepare: Option<Instant>,
}

/// One call to a server, from before its connection is looked up until it is
/// done. Whoever sends the call says when it goes out and what came back, and
/// need not know which servers are watched, or for what.
pub(crate) struct CallWatch<'a> {
    /// Set for the one server that can be handed over.
    activity: Option<&'a Mutex<SlackActivity>>,
    sent: bool,
    prepared: bool,
}

impl CallWatch<'_> {
    /// The call is about to go out, and may run from here on.
    pub(crate) fn sending(&mut self) {
        self.sent = true;
    }

    /// The call made with `arguments` ended in `answer`.
    pub(crate) fn answered(
        &mut self,
        arguments: Option<&serde_json::Map<String, serde_json::Value>>,
        answer: &Result<ServerResult, ServiceError>,
    ) {
        if self.activity.is_none() {
            return;
        }
        let Ok(ServerResult::CallToolResult(result)) = answer else {
            return;
        };
        // An MCP reply can itself report an unresolved Slack write.
        if result
            .structured_content
            .as_ref()
            .is_some_and(|content| content["error"]["code"] == "outcome_unknown")
        {
            return;
        }
        self.sent = false;
        self.prepared = arguments
            .and_then(|arguments| arguments.get("action")?.as_str())
            .is_some_and(|action| action.trim() == "prepare");
    }
}

impl Drop for CallWatch<'_> {
    fn drop(&mut self) {
        let Some(activity) = self.activity else {
            return;
        };
        let mut state = activity.lock().expect("Slack activity lock");
        state.active -= 1;
        // A lost response or cancellation cannot prove the old writer
        // stopped. Fail closed for this manager, including on future attempts.
        state.uncertain |= self.sent;
        if self.prepared {
            state.last_prepare = Some(Instant::now());
        }
    }
}

impl UpstreamServer {
    async fn slack_identity(&self) -> Result<serde_json::Value> {
        ensure!(
            self.tools
                .load()
                .iter()
                .any(|tool| tool.name == "slack_auth_status"),
            "Slack status not advertised"
        );
        let response = self
            .client
            .peer()
            .call_tool(CallToolRequestParams::new("slack_auth_status"))
            .await?;
        let data = &response
            .structured_content
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing Slack status"))?["data"];
        let identity = &data["provider_identity"];
        ensure!(
            response.is_error != Some(true)
                && data["cache_fully_ready"] == true
                && data["browser_features_available"] == true
                && data["oauth_credential"]["state"] == "live"
                && data["is_oauth"] == true
                && data["is_bot_token"] == false
                && ["team_id", "user_id"]
                    .iter()
                    .all(|key| identity[key].as_str().is_some_and(|s| !s.is_empty())),
            "Slack connection is not ready"
        );
        Ok(identity.clone())
    }

    pub(crate) async fn verify_slack_candidate(&self, candidate: &Self) -> Result<()> {
        let (current, next) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(self.slack_identity(), candidate.slack_identity())
        })
        .await??;
        ensure!(current == next, "Slack identity changed");
        Ok(())
    }
}

impl ServerManager {
    /// Count a call to `server` as running. Begin it before looking the
    /// server's connection up: a promotion then either sees the call, or has
    /// published the new connection the lookup finds.
    pub(crate) fn begin_call(&self, server: &str) -> CallWatch<'_> {
        let activity = (server == SLACK_SERVER).then_some(&self.slack_activity);
        if let Some(activity) = activity {
            activity.lock().expect("Slack activity lock").active += 1;
        }
        CallWatch {
            activity,
            sent: false,
            prepared: false,
        }
    }

    fn idle_slack(&self) -> Result<std::sync::MutexGuard<'_, SlackActivity>> {
        let activity = self.slack_activity.lock().expect("Slack activity lock");
        ensure!(
            activity.active == 0 && !activity.uncertain,
            "Slack has active or unresolved calls"
        );
        ensure!(
            activity
                .last_prepare
                .is_none_or(|at| at.elapsed() >= Duration::from_secs(300)),
            "Slack approval may still be pending"
        );
        Ok(activity)
    }

    pub(crate) fn check_slack_idle(&self) -> Result<()> {
        self.idle_slack().map(drop)
    }

    // Serialize the idle check and the map swap with dispatch. No await or
    // network I/O inside either lock. The incumbent stays published on error.
    fn publish_slack(
        &self,
        expected: u64,
        candidate: &Arc<UpstreamServer>,
    ) -> Result<Arc<UpstreamServer>> {
        let _idle = self.idle_slack()?;
        let _writer = self
            .server_map_write_lock
            .lock()
            .expect("server map write mutex poisoned");
        let servers = self.servers.load();
        let old = servers
            .get(SLACK_SERVER)
            .ok_or_else(|| anyhow::anyhow!("Slack removed"))?;
        ensure!(
            old.generation() == expected && !*self.shutdown_signal.borrow(),
            "Slack connection changed"
        );
        ensure!(
            !candidate.client.is_transport_closed() && !old.client.is_transport_closed(),
            "Slack transport closed"
        );
        ensure!(
            candidate.selected_protocol_version == old.selected_protocol_version
                && candidate.capabilities == old.capabilities,
            "Slack protocol or capabilities changed"
        );
        let tools = old.tools.load();
        ensure!(
            tools.iter().any(|tool| tool.name == "slack_auth_status")
                && **tools == **candidate.tools.load(),
            "Slack catalog changed"
        );
        let mut next = std::collections::HashMap::clone(&servers);
        next.insert(SLACK_SERVER.into(), Arc::clone(candidate));
        self.servers.store(Arc::new(next));
        Ok(Arc::clone(old))
    }

    pub(crate) async fn promote_slack(
        &self,
        expected: u64,
        candidate: UpstreamServer,
        checks: Result<()>,
    ) -> Result<()> {
        let candidate = Arc::new(candidate);
        let old = match checks.and_then(|()| self.publish_slack(expected, &candidate)) {
            Ok(old) => old,
            Err(error) => {
                retire_upstream_owned(SLACK_SERVER.into(), candidate, "candidate rejected").await;
                return Err(error);
            }
        };
        self.spawn_initial_log_level(SLACK_SERVER, &candidate);
        self.finish_replacement(SLACK_SERVER, Some(old)).await;
        Ok(())
    }
}
