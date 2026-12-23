use super::*;

use rmcp::service::ServiceError;

use crate::legacy_tasks::{
    CancelTaskResult, CreateTaskResult, GetTaskPayloadResult, GetTaskResult, ListTasksResult,
};
use crate::tasks::{OwnerLivenessProbe, UpstreamRecordOutcome, owner_closed_during_create_error};

/// Ask a task-native upstream about one of its tasks, waiting at most `bound`.
async fn ask_task_upstream(
    server: &crate::server::UpstreamServer,
    bound: Duration,
    method: &str,
    params: serde_json::Value,
) -> Result<rmcp::model::ServerResult, McpError> {
    answer_within(
        bound,
        server
            .client
            .peer()
            .send_request(crate::legacy_tasks::request(method, Some(params))),
    )
    .await
}

/// The connection to cancel `upstream` on, and how long to wait: its
/// server's call timeout. `None` when the server is gone, which leaves
/// nothing to cancel.
fn cancel_route(
    server_manager: &ServerManager,
    upstream: &TaskUpstreamRef,
) -> Option<(Peer<RoleClient>, Duration)> {
    let server = server_manager.get_upstream(upstream.server_id())?;
    Some((
        server.client.peer().clone(),
        server_manager.call_timeout(upstream.server_id()),
    ))
}

/// Stop a task's upstream half: the task its server runs itself, by id, or
/// the request still running for it. Waits at most `bound`, since rmcp
/// waits for an answer forever. A failure is logged.
async fn cancel_upstream(
    peer: &Peer<RoleClient>,
    upstream: &TaskUpstreamRef,
    reason: &str,
    bound: Duration,
) {
    match upstream {
        TaskUpstreamRef::Task { server_id, task_id } => {
            let params =
                serde_json::to_value(crate::legacy_tasks::CancelTaskParams::new(task_id.clone()))
                    .expect("legacy task cancel params serialize");
            let send =
                peer.send_request(crate::legacy_tasks::request("tasks/cancel", Some(params)));
            match tokio::time::timeout(bound, send).await {
                Err(_) => tracing::warn!(
                    server = %server_id,
                    upstream_task_id = %task_id,
                    reason,
                    timeout_secs = bound.as_secs(),
                    "upstream tasks/cancel timed out"
                ),
                Ok(Err(error)) => tracing::debug!(
                    server = %server_id,
                    upstream_task_id = %task_id,
                    reason,
                    %error,
                    "upstream tasks/cancel failed"
                ),
                Ok(Ok(_)) => {}
            }
        }
        TaskUpstreamRef::Request { request_id, .. } => {
            cancel_upstream_request(peer, request_id.clone(), reason, bound).await;
        }
    }
}

async fn finish_cancels(cancels: Vec<tokio::task::JoinHandle<()>>) {
    for cancel in cancels {
        if let Err(error) = cancel.await {
            tracing::warn!(%error, "upstream cancel did not finish");
        }
    }
}

/// After a task create timed out, wait one more `window` for its answer and
/// cancel the task if one still arrives.
///
/// rmcp 3.16.0 (`service.rs`) answers the pending request with
/// `ServiceError::Cancelled` once the cancel is through and drops any later
/// response, so a `CreateTaskResult` reaches this only when it beat the cancel.
pub(super) fn spawn_late_task_reaper(
    rx: tokio::sync::oneshot::Receiver<Result<ServerResult, ServiceError>>,
    server_manager: Arc<ServerManager>,
    window: Duration,
    server_id: String,
    trace_id: Arc<str>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        match tokio::time::timeout(window, rx).await {
            Ok(Ok(Ok(response))) => {
                // A late answer without a task created nothing to cancel.
                let Ok(result) = crate::legacy_tasks::parse_create_result(response) else {
                    return;
                };
                tracing::warn!(
                    trace_id = %trace_id,
                    server = %server_id,
                    task_id = %result.task.task_id,
                    "native task created after its create timed out; cancelling upstream task"
                );
                let upstream = TaskUpstreamRef::Task {
                    server_id,
                    task_id: result.task.task_id,
                };
                if let Some((peer, bound)) = cancel_route(&server_manager, &upstream) {
                    cancel_upstream(
                        &peer,
                        &upstream,
                        "task created after its create timed out",
                        bound,
                    )
                    .await;
                }
            }
            // `ServiceError::Cancelled` once the request-level cancel went
            // through, or a dropped responder once the connection is gone.
            Ok(_) => {}
            Err(_elapsed) => {
                tracing::warn!(
                    trace_id = %trace_id,
                    server = %server_id,
                    window_secs = window.as_secs(),
                    "native create reaper window expired; upstream task may be orphaned"
                );
            }
        }
    })
}

/// Cancels an upstream request if the future that sent it is aborted before the
/// request id is on the task's record, where a teardown would find it.
struct UpstreamRequestCancelGuard {
    peer: Peer<RoleClient>,
    request_id: RequestId,
    bound: Duration,
    armed: bool,
}

impl UpstreamRequestCancelGuard {
    fn new(peer: Peer<RoleClient>, request_id: RequestId, bound: Duration) -> Self {
        Self {
            peer,
            request_id,
            bound,
            armed: true,
        }
    }

    /// The task record, or a cancel already sent, now covers the request.
    fn defuse(&mut self) {
        self.armed = false;
    }
}

impl Drop for UpstreamRequestCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let peer = self.peer.clone();
        let request_id = self.request_id.clone();
        let bound = self.bound;
        // Drop can't await. With no runtime left the process is ending, and
        // there is nothing worth cancelling.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                cancel_upstream_request(
                    &peer,
                    request_id,
                    "task aborted before upstream request was recorded",
                    bound,
                )
                .await;
            });
        }
    }
}

impl super::ToolRouter {
    pub async fn enqueue_tool_task(
        self: &Arc<Self>,
        tool_name: &str,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        progress_token: Option<ProgressToken>,
        owner: TaskOwner,
        owner_liveness: Option<OwnerLivenessProbe>,
        downstream: Option<DownstreamCallContext>,
    ) -> Result<CreateTaskResult, McpError> {
        // Authorize the task and reserve its queue slot and its record before
        // anything else sees the call.
        let (_queued_task_lease, task_quota_lease) = if let Some(context) = downstream.as_ref() {
            context.authorize(crate::admission::MethodFamily::Tasks)?;
            let principal = context
                .principal
                .as_ref()
                .ok_or(ProtocolOutcome::AuthorizationRequired)?;
            let queued = self.admission_quotas.try_acquire(
                principal,
                crate::admission::QuotaResource::QueuedTaskCreations,
                1,
            )?;
            let task = self.admission_quotas.try_acquire(
                principal,
                crate::admission::QuotaResource::Tasks,
                1,
            )?;
            (Some(queued), Some(task))
        } else {
            (None, None)
        };

        // Registered before anything else, so a teardown
        // (`cleanup_tasks_for_owner`) that runs during this create marks the
        // owner closed and the create below is refused.
        let create_guard = self
            .with_task_store(|store| store.begin_owner_create(&owner))
            .await;

        // Must come after the guard above. A teardown that finished before the
        // guard was registered left no mark, so only this probe refuses the
        // create.
        //
        // Every teardown removes the session before it calls
        // `cleanup_tasks_for_owner`. If the probe sees the session alive, a
        // later cleanup sees the guard and marks the owner; if it sees the
        // session gone, the create is refused here.
        //
        // IPC client ids recur when a client reconnects. A probe that sees the
        // new registration accepts the create, which is right: the same owner
        // is live again.
        if let Some(owner_is_live) = owner_liveness
            && !owner_is_live()
        {
            return Err(owner_closed_during_create_error());
        }

        // The client may have been revoked since its bearer was validated. Must
        // come after the guard above: a revocation that follows this check
        // still marks the owner closed.
        if let Some(context) = downstream.as_ref() {
            context.ensure_principal_lifecycle_active()?;
        }

        if PlugTool::named(tool_name).is_some() {
            return Err(McpError::from(ProtocolError::InvalidRequest {
                detail:
                    "plug meta-tools do not support task-wrapped calls; call the meta-tool directly"
                        .to_string(),
            }));
        }

        self.ensure_client_may_use_tool(downstream.as_ref(), tool_name)?;
        let source = self
            .cache
            .load()
            .tools
            .resolve(tool_name)
            .map(|tool| tool.source());
        let Some((source, server_id)) = source.and_then(|source| {
            let server = source.behind.as_ref()?.server.clone();
            Some((source, server))
        }) else {
            return Err(super::tool_not_found(tool_name));
        };

        self.ensure_lazy_tool_loaded_for_direct_call(downstream.as_ref(), tool_name)?;
        let trace_id = downstream
            .as_ref()
            .map(|context| Arc::clone(&context.trace_id))
            .unwrap_or_else(|| Arc::from(new_trace_id()));

        let modern_downstream = downstream
            .as_ref()
            .is_some_and(|context| context.protocol_era == crate::protocol::ProtocolEra::Modern);
        if !modern_downstream
            && self
                .server_manager
                .get_upstream(&server_id)
                .is_some_and(|upstream| {
                    crate::protocol::legacy_tasks_capability(&upstream.capabilities)
                })
        {
            // The round trip runs on a task of its own that owns the create
            // guard. axum drops the handler when the client disconnects, and
            // that must not release the guard early or orphan the task the
            // server makes.
            let router = Arc::clone(self);
            let tool_name = tool_name.to_string();
            let round_trip = tokio::spawn(async move {
                let _queued_task_lease = _queued_task_lease;
                let _create_guard = create_guard;
                let answer = router
                    .call_tool_inner(
                        &tool_name,
                        ToolRoundInput::of(arguments),
                        progress_token,
                        downstream,
                        CallKind::CreateTask,
                        None,
                    )
                    .await?;
                let CallToolResponse::Task(created) = answer else {
                    return Err(McpError::internal_error(
                        "upstream task-capable server returned an invalid legacy task response",
                        None,
                    ));
                };
                let task = crate::legacy_tasks::Task::from(&created.task);
                let upstream = TaskUpstreamRef::Task {
                    server_id: server_id.clone(),
                    task_id: task.task_id.clone(),
                };
                let recorded = router
                    .with_task_store(|store| {
                        store.create_passthrough(
                            owner,
                            source,
                            &task,
                            upstream.clone(),
                            task_quota_lease,
                        )
                    })
                    .await;
                match recorded {
                    Ok(record) => Ok(CreateTaskResult::new(record)),
                    Err(error) => {
                        tracing::info!(
                            trace_id = %trace_id,
                            server = %server_id,
                            task_id = %task.task_id,
                            "owner torn down during native task creation; cancelling upstream task"
                        );
                        if let Some((peer, bound)) = cancel_route(&router.server_manager, &upstream)
                        {
                            cancel_upstream(&peer, &upstream, "task owner disconnected", bound)
                                .await;
                        }
                        Err(error)
                    }
                }
            });
            return match round_trip.await {
                Ok(result) => result,
                Err(join_error) => Err(McpError::internal_error(
                    format!("native task creation round trip failed: {join_error}"),
                    None,
                )),
            };
        }

        // Create, spawn and attach under one lock, so no teardown falls between
        // the record and its abort handle. A record drained without its handle
        // would leave the call running and holding a slot of its server.
        let task = self
            .with_task_store(|store| {
                let task = store.create(owner, source, task_quota_lease)?;
                let task_id = task.task_id.clone();
                let router = Arc::clone(self);
                let tool_name = tool_name.to_string();
                let handle = tokio::spawn(async move {
                    router
                        .execute_tool_task(
                            task_id,
                            tool_name,
                            arguments,
                            progress_token,
                            downstream,
                        )
                        .await;
                });
                store.attach_abort_handle(&task.task_id, handle);
                Ok::<_, McpError>(task)
            })
            .await?;

        Ok(CreateTaskResult::new(task))
    }

    pub async fn list_tasks_for_owner(
        &self,
        owner: &TaskOwner,
        request: Option<PaginatedRequestParams>,
    ) -> Result<ListTasksResult, McpError> {
        let tasks = self
            .with_task_store(|store| store.list_for_owner(owner))
            .await;
        catalog::paginated_result("tasks/list", &tasks, request, |tasks, next_cursor| {
            let mut result = ListTasksResult::new(tasks);
            result.next_cursor = next_cursor;
            result
        })
    }

    pub async fn get_task_info_for_owner(
        &self,
        owner: &TaskOwner,
        task_id: &str,
    ) -> Result<GetTaskResult, McpError> {
        let upstream = self
            .with_task_store(|store| store.upstream_for_owner(owner, task_id))
            .await;
        let upstream = upstream?;
        if let Some(TaskUpstreamRef::Task {
            server_id,
            task_id: upstream_task_id,
        }) = upstream
            && let Some(server) = self.server_manager.get_upstream(&server_id)
        {
            let params =
                serde_json::to_value(crate::legacy_tasks::GetTaskParams::new(upstream_task_id))
                    .map_err(|error| McpError::internal_error(error.to_string(), None))?;
            let bound = self.server_manager.call_timeout(&server_id);
            let response = ask_task_upstream(&server, bound, "tasks/get", params).await?;
            if let Ok(result) = crate::legacy_tasks::parse_get_result(response) {
                let synced = self
                    .with_task_store(|store| {
                        store.sync_from_upstream_for_owner(owner, task_id, &result.task)
                    })
                    .await;
                return Ok(GetTaskResult::new(synced?));
            }
            return Err(McpError::internal_error(
                "unexpected upstream tasks/get response".to_string(),
                None,
            ));
        }
        self.with_task_store(|store| store.get_info_for_owner(owner, task_id))
            .await
    }

    /// The same task as a modern client sees it.
    pub async fn get_modern_task_for_owner(
        &self,
        owner: &TaskOwner,
        task_id: &str,
    ) -> Result<rmcp::model::GetTaskResult, McpError> {
        let info = self.get_task_info_for_owner(owner, task_id).await?;
        if info.task.status == crate::legacy_tasks::TaskStatus::Completed {
            // A legacy server's `tasks/get` carries only the status. Fetch the
            // result too, which the modern shape includes.
            let _ = self.get_task_result_for_owner(owner, task_id).await?;
        }
        self.with_task_store(|store| store.get_modern_for_owner(owner, task_id))
            .await
    }

    pub async fn validate_task_owner(
        &self,
        owner: &TaskOwner,
        task_id: &str,
    ) -> Result<(), McpError> {
        self.with_task_store(|store| store.validate_owner(owner, task_id))
            .await
    }

    pub async fn get_task_result_for_owner(
        &self,
        owner: &TaskOwner,
        task_id: &str,
    ) -> Result<GetTaskPayloadResult, McpError> {
        let upstream = self
            .with_task_store(|store| store.upstream_for_owner(owner, task_id))
            .await;
        let upstream = upstream?;
        if let Some(TaskUpstreamRef::Task {
            server_id,
            task_id: upstream_task_id,
        }) = upstream
            && let Some(server) = self.server_manager.get_upstream(&server_id)
        {
            let params = serde_json::to_value(crate::legacy_tasks::GetTaskPayloadParams::new(
                upstream_task_id,
            ))
            .map_err(|error| McpError::internal_error(error.to_string(), None))?;
            let bound = self.server_manager.call_timeout(&server_id);
            let response = ask_task_upstream(&server, bound, "tasks/result", params).await?;
            let mut payload = crate::legacy_tasks::parse_payload_result(response)
                .map_err(|error| McpError::internal_error(error.to_string(), None))?
                .0;
            // The upstream ran the tool itself, so its result is sanitized
            // here as `call_tool_inner` sanitizes a call's.
            if let Ok(mut result) = serde_json::from_value::<CallToolResult>(payload.clone()) {
                super::outward_tool_result(&server_id, &mut result);
                payload = serde_json::to_value(result)
                    .map_err(|error| McpError::internal_error(error.to_string(), None))?;
            }
            let (cached, source) = self
                .with_task_store(|store| {
                    let cached = store.cache_result_for_owner(owner, task_id, payload.clone());
                    (cached, store.source_of(task_id))
                })
                .await;
            cached?;
            return self.task_payload(source, task_id, payload).await;
        }
        let (payload, source) = self
            .with_task_store(|store| {
                let payload = store.get_result_for_owner(owner, task_id);
                (payload, store.source_of(task_id))
            })
            .await;
        self.task_payload(source, task_id, payload?.0).await
    }

    /// A task's result as `tasks/result` sends it. A tool result too large
    /// to send is kept as an artifact with the tool the task ran; one whose
    /// task no longer says which is kept with no tool, and is withheld from a
    /// client with a block.
    async fn task_payload(
        &self,
        source: Option<ToolSource>,
        task_id: &str,
        payload: serde_json::Value,
    ) -> Result<GetTaskPayloadResult, McpError> {
        let Ok(result) = serde_json::from_value::<CallToolResult>(payload.clone()) else {
            return Ok(GetTaskPayloadResult::new(payload));
        };
        let source = source.unwrap_or_else(|| ToolSource {
            listed: format!("task_result:{task_id}"),
            behind: None,
        });
        let spilled = self
            .artifact_store
            .maybe_spill_result_of(&source, result)
            .await?;
        serde_json::to_value(spilled)
            .map(GetTaskPayloadResult::new)
            .map_err(|error| McpError::internal_error(error.to_string(), None))
    }

    /// Stop every task `owner` has and forget it. Every way a session ends
    /// comes here.
    ///
    /// Local calls are aborted first, then every upstream is asked to cancel,
    /// all at once and each within its own bound. The daemon's idle-session
    /// loop waits for this, so a hang here would stop idle cleanup for every
    /// client.
    pub async fn cleanup_tasks_for_owner(&self, owner: &TaskOwner) {
        // Before any upstream can hold this up. The key matches a
        // continuation's owner only for a principal-owned task, so a session's
        // teardown also revokes by its principal (`sessions.rs`).
        self.continuation_registry.revoke_owner_key(owner.as_key());
        let drained = self
            .with_task_store(|store| store.cleanup_owner(owner))
            .await;

        // Before any upstream await, so one unresponsive upstream cannot delay
        // stopping the others' local calls.
        let mut upstreams = Vec::new();
        for (upstream, handle) in drained {
            if let Some(handle) = handle {
                handle.abort();
            }
            if let Some(upstream) = upstream {
                upstreams.push(upstream);
            }
        }

        // On tasks of their own: a cancel outlives a caller that is aborted.
        let cancellations = upstreams
            .into_iter()
            .filter_map(|upstream| self.spawn_upstream_cancel(upstream, "task owner disconnected"))
            .collect();
        finish_cancels(cancellations).await;
    }

    /// Run `op` on the task store. Every store operation drops the records
    /// that expired; their upstream halves are cancelled and their quota
    /// released here, after the lock is let go.
    async fn with_task_store<T>(&self, op: impl FnOnce(&mut TaskStore) -> T) -> T {
        let (out, expired) = {
            let mut store = self.task_store.lock().await;
            let out = op(&mut store);
            (out, store.take_expired_cleanup())
        };
        self.finish_expired_task_cleanup(expired).await;
        out
    }

    async fn finish_expired_task_cleanup(&self, cleanup: Vec<crate::tasks::ExpiredTaskCleanup>) {
        let cancellations = cleanup
            .iter()
            .filter_map(|item| item.upstream.clone())
            .filter_map(|upstream| self.spawn_upstream_cancel(upstream, "task expired"))
            .collect();
        finish_cancels(cancellations).await;
        // Releases the quota, after the cancels.
        drop(cleanup);
    }

    /// Cancel `upstream` on a task of its own, so the cancel finishes even
    /// when the caller is dropped. `None` when its server is gone.
    fn spawn_upstream_cancel(
        &self,
        upstream: TaskUpstreamRef,
        reason: &'static str,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let (peer, bound) = cancel_route(&self.server_manager, &upstream)?;
        Some(tokio::spawn(async move {
            cancel_upstream(&peer, &upstream, reason, bound).await;
        }))
    }

    /// How many task records `owner` has.
    #[cfg(any(test, feature = "test-helpers"))]
    pub async fn task_count_for_owner(&self, owner: &TaskOwner) -> usize {
        self.with_task_store(|store| store.list_for_owner(owner).len())
            .await
    }

    /// A task record for `owner` with `handle` attached, without an upstream
    /// call.
    #[cfg(test)]
    pub(crate) async fn attach_test_task_with_abort_handle(
        &self,
        owner: TaskOwner,
        name: &str,
        handle: tokio::task::JoinHandle<()>,
    ) -> crate::legacy_tasks::Task {
        let mut store = self.task_store.lock().await;
        let task = store
            .create(owner, ToolSource::unknown(name), None)
            .expect("test task owner must not be tombstoned");
        store.attach_abort_handle(&task.task_id, handle);
        task
    }

    pub async fn cancel_task_for_owner(
        &self,
        owner: &TaskOwner,
        task_id: &str,
    ) -> Result<CancelTaskResult, McpError> {
        let cancelled = self
            .with_task_store(|store| store.mark_cancelled(owner, task_id))
            .await;
        let (task, upstream, handle) = cancelled?;
        if let Some(upstream) = upstream
            && let Some((peer, bound)) = cancel_route(&self.server_manager, &upstream)
        {
            cancel_upstream(&peer, &upstream, "task cancelled", bound).await;
        }
        if let Some(handle) = handle {
            handle.abort();
        }
        Ok(CancelTaskResult::new(task))
    }

    async fn execute_tool_task(
        self: Arc<Self>,
        task_id: String,
        tool_name: String,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        progress_token: Option<ProgressToken>,
        downstream: Option<DownstreamCallContext>,
    ) {
        let outcome = self
            .call_tool_inner(
                &tool_name,
                ToolRoundInput::of(arguments),
                progress_token,
                downstream,
                CallKind::Task(task_id.clone()),
                None,
            )
            .await;
        self.with_task_store(|store| match outcome {
            Ok(CallToolResponse::Complete(result)) => match serde_json::to_value(&result) {
                Ok(payload) => store.complete(&task_id, payload),
                Err(error) => store.fail(
                    &task_id,
                    format!("failed to serialize task result: {error}"),
                ),
            },
            Ok(other) => store.fail(
                &task_id,
                format!("unexpected upstream task response: {other:?}"),
            ),
            Err(error) => store.fail(&task_id, error.message.into_owned()),
        })
        .await;
    }

    /// Hand a running task's upstream request to its record, where a cancel
    /// or a teardown finds it. When the record is already gone, its owner
    /// was torn down while the request was sent and nothing else will
    /// cancel it, so this does.
    pub(super) async fn record_task_request(
        &self,
        task_id: &str,
        server_id: &str,
        peer: &Peer<RoleClient>,
        request_id: &RequestId,
        bound: Duration,
    ) -> Result<(), McpError> {
        let mut abort_guard =
            UpstreamRequestCancelGuard::new(peer.clone(), request_id.clone(), bound);
        let recorded = self
            .with_task_store(|store| {
                store.set_upstream_request(
                    task_id,
                    TaskUpstreamRef::Request {
                        server_id: server_id.to_string(),
                        request_id: request_id.clone(),
                    },
                )
            })
            .await;
        match recorded {
            UpstreamRecordOutcome::Recorded { pending_cancel } => {
                abort_guard.defuse();
                // A cancel that arrived before the request id was recorded.
                if let Some(reason) = pending_cancel {
                    cancel_upstream_request(peer, request_id.clone(), &reason, bound).await;
                }
                Ok(())
            }
            UpstreamRecordOutcome::Missing => {
                tracing::info!(
                    task_id = %task_id,
                    server = %server_id,
                    "task record gone before upstream request was recorded; cancelling upstream request"
                );
                // Defused only after this cancel, so an abort during it still
                // cancels. Cancelling twice is harmless.
                cancel_upstream_request(peer, request_id.clone(), "task owner disconnected", bound)
                    .await;
                abort_guard.defuse();
                Err(McpError::internal_error(
                    format!("task {task_id} ended before its call was recorded"),
                    None,
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::legacy_tasks::{Task, TaskStatus};
    use crate::proxy::tests::TestGate;
    use rmcp::model::PingRequest;

    /// Sets a flag when the future holding it stops.
    struct AbortObserver(Arc<AtomicBool>);

    impl Drop for AbortObserver {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// A task that never ends by itself, and a flag set once it is dropped.
    fn spawn_until_aborted() -> (Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
        let dropped = Arc::new(AtomicBool::new(false));
        let observer = AbortObserver(Arc::clone(&dropped));
        let handle = tokio::spawn(async move {
            let _observer = observer;
            std::future::pending::<()>().await;
        });
        (dropped, handle)
    }

    /// `JoinHandle::abort()` only asks: the future is dropped when the runtime
    /// next polls it.
    async fn assert_flag_eventually(flag: &Arc<AtomicBool>, what: &str) {
        for _ in 0..200 {
            if flag.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{what} did not stop within the bounded poll window");
    }

    async fn assert_owner_teardown_aborts_long_running_local_task(owner: TaskOwner) {
        let sm = Arc::new(ServerManager::new());
        let router = ToolRouter::new(sm, RouterConfig::default());

        let (dropped, handle) = spawn_until_aborted();

        {
            let mut store = router.task_store.lock().await;
            let task = store
                .create(
                    owner.clone(),
                    ToolSource::unknown("long_running_tool"),
                    None,
                )
                .expect("create task");
            store.attach_abort_handle(&task.task_id, handle);
        }

        assert_eq!(router.task_count_for_owner(&owner).await, 1);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "task must still be running before teardown"
        );

        router.cleanup_tasks_for_owner(&owner).await;

        assert_eq!(
            router.task_count_for_owner(&owner).await,
            0,
            "teardown must remove the task record"
        );
        assert_flag_eventually(&dropped, "aborted local task future").await;
    }

    /// An IPC disconnect and an HTTP teardown differ only in the owner key.
    #[tokio::test]
    async fn cleanup_tasks_for_owner_aborts_long_running_local_task() {
        for owner in [
            crate::downstream_identity::http_session_task_owner("session-abort-http"),
            crate::downstream_identity::ipc_task_owner("client-abort-ipc"),
        ] {
            assert_owner_teardown_aborts_long_running_local_task(owner).await;
        }
    }

    #[tokio::test]
    async fn cleanup_tasks_for_owner_ignores_other_owners_running_tasks() {
        let sm = Arc::new(ServerManager::new());
        let router = ToolRouter::new(sm, RouterConfig::default());
        let owner_a = crate::downstream_identity::http_session_task_owner("session-a");
        let owner_b = crate::downstream_identity::http_session_task_owner("session-b");

        let (dropped, handle) = spawn_until_aborted();

        {
            let mut store = router.task_store.lock().await;
            let task = store
                .create(
                    owner_b.clone(),
                    ToolSource::unknown("long_running_tool"),
                    None,
                )
                .expect("create task");
            store.attach_abort_handle(&task.task_id, handle);
        }

        router.cleanup_tasks_for_owner(&owner_a).await;

        assert!(
            !yield_until(&dropped).await,
            "teardown for a different owner must not touch this task"
        );
        assert_eq!(router.task_count_for_owner(&owner_b).await, 1);
    }

    use rmcp::ServiceExt as _;
    use rmcp::handler::server::ServerHandler;
    use rmcp::service::{RequestContext, RoleServer};

    use crate::server::{UpstreamClientHandler, UpstreamServer};

    /// What a `GatedTaskUpstreamHandler` was asked, and the gate that parks its
    /// `enqueue_task`.
    struct GatedTaskUpstreamState {
        enqueue_gate: TestGate,
        enqueue_entered: AtomicBool,
        /// Set when the parked `enqueue_task` is cancelled. rmcp cancels the
        /// request's `context.ct` and never aborts the handler, so the handler
        /// has to look.
        enqueue_cancelled: AtomicBool,
        enqueue_cancel_reason: std::sync::Mutex<Option<String>>,
        enqueue_cancel_notify: tokio::sync::Notify,
        hang_task_requests: bool,
        cancel_log: std::sync::Mutex<Vec<String>>,
    }

    impl GatedTaskUpstreamState {
        fn new(hang_task_requests: bool, enqueue_gate_open: bool) -> Arc<Self> {
            Arc::new(Self {
                enqueue_gate: TestGate::new(enqueue_gate_open),
                enqueue_entered: AtomicBool::new(false),
                enqueue_cancelled: AtomicBool::new(false),
                enqueue_cancel_reason: std::sync::Mutex::new(None),
                enqueue_cancel_notify: tokio::sync::Notify::new(),
                hang_task_requests,
                cancel_log: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn cancel_received_for(&self, upstream_task_id: &str) -> bool {
            self.cancel_log
                .lock()
                .unwrap()
                .iter()
                .any(|logged| logged == upstream_task_id)
        }

        async fn wait_for_enqueue_cancel(&self) {
            loop {
                if self.enqueue_cancelled.load(Ordering::SeqCst) {
                    return;
                }
                let notified = self.enqueue_cancel_notify.notified();
                if self.enqueue_cancelled.load(Ordering::SeqCst) {
                    return;
                }
                notified.await;
            }
        }
    }

    fn gated_legacy_task_capabilities() -> ServerCapabilities {
        let mut capabilities = ServerCapabilities::default();
        capabilities
            .experimental
            .get_or_insert_with(Default::default)
            .insert(
                crate::protocol::LEGACY_TASKS_CAPABILITY_KEY.to_string(),
                serde_json::Map::new(),
            );
        capabilities
    }

    async fn write_gated_legacy_response(
        write: &tokio::sync::Mutex<tokio::io::WriteHalf<tokio::io::DuplexStream>>,
        response: serde_json::Value,
    ) {
        use tokio::io::AsyncWriteExt;
        let mut encoded = serde_json::to_vec(&response).expect("encode gated legacy response");
        encoded.push(b'\n');
        let mut write = write.lock().await;
        write
            .write_all(&encoded)
            .await
            .expect("write gated legacy response");
        write.flush().await.expect("flush gated legacy response");
    }

    async fn serve_gated_legacy_task_upstream(
        stream: tokio::io::DuplexStream,
        state: Arc<GatedTaskUpstreamState>,
    ) {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let (read, write) = tokio::io::split(stream);
        let write = Arc::new(tokio::sync::Mutex::new(write));
        let mut lines = BufReader::new(read).lines();

        while let Some(line) = lines.next_line().await.expect("read gated legacy request") {
            let request: serde_json::Value =
                serde_json::from_str(&line).expect("valid gated legacy JSON-RPC");
            let method = request["method"].as_str().unwrap_or_default();
            let Some(id) = request.get("id").cloned() else {
                if method == "notifications/cancelled" {
                    *state.enqueue_cancel_reason.lock().unwrap() =
                        request["params"]["reason"].as_str().map(str::to_string);
                    state.enqueue_cancelled.store(true, Ordering::SeqCst);
                    state.enqueue_cancel_notify.notify_waiters();
                }
                continue;
            };

            match method {
                "initialize" => {
                    write_gated_legacy_response(
                        write.as_ref(),
                        serde_json::json!({"jsonrpc":"2.0","id":id,"result":{
                            "protocolVersion":crate::protocol::SUPPORTED_PROTOCOL_VERSION,
                            "capabilities":{"tasks":{"list":{},"cancel":{},"requests":{"tools":{"call":{}}}}},
                            "serverInfo":{"name":"gated-legacy-task","version":"1.0.0"}
                        }}),
                    )
                    .await;
                }
                "tools/call" => {
                    state.enqueue_entered.store(true, Ordering::SeqCst);
                    let state = Arc::clone(&state);
                    let write = Arc::clone(&write);
                    tokio::spawn(async move {
                        tokio::select! {
                            _ = state.wait_for_enqueue_cancel() => {
                                write_gated_legacy_response(
                                    write.as_ref(),
                                    serde_json::json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":"task-wrapped call cancelled by client"}}),
                                ).await;
                            }
                            _ = state.enqueue_gate.wait() => {
                                let now = rmcp::task_manager::current_timestamp();
                                let task = Task::new("upstream-task-1".to_string(), TaskStatus::Working, now.clone(), now);
                                write_gated_legacy_response(
                                    write.as_ref(),
                                    serde_json::json!({"jsonrpc":"2.0","id":id,"result":{"task":task}}),
                                ).await;
                            }
                        }
                    });
                }
                "tasks/cancel" => {
                    let task_id = request["params"]["taskId"]
                        .as_str()
                        .expect("legacy cancel task id")
                        .to_string();
                    state.cancel_log.lock().unwrap().push(task_id);
                    if !state.hang_task_requests {
                        write_gated_legacy_response(
                            write.as_ref(),
                            serde_json::json!({"jsonrpc":"2.0","id":id,"result":{}}),
                        )
                        .await;
                    }
                }
                "tasks/get" | "tasks/result" if state.hang_task_requests => {}
                "tasks/get" => {
                    let now = rmcp::task_manager::current_timestamp();
                    let task = Task::new(
                        "upstream-task-1".to_string(),
                        TaskStatus::Completed,
                        now.clone(),
                        now,
                    );
                    write_gated_legacy_response(
                        write.as_ref(),
                        serde_json::json!({"jsonrpc":"2.0","id":id,"result":task}),
                    )
                    .await;
                }
                "tasks/result" => {
                    write_gated_legacy_response(
                        write.as_ref(),
                        serde_json::json!({"jsonrpc":"2.0","id":id,"result":{
                            "content":[
                                {"type":"text","text":"done"},
                                {"type":"resource_link","uri":"skill://refunds/SKILL.md","name":"SKILL.md"}
                            ],
                            "isError":false
                        }}),
                    )
                    .await;
                }
                _ => {
                    write_gated_legacy_response(
                        write.as_ref(),
                        serde_json::json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":method}}),
                    )
                    .await;
                }
            }
        }
    }

    fn gated_task_server_config(call_timeout_secs: u64) -> crate::config::ServerConfig {
        crate::config::ServerConfig {
            command: Some("fake".to_string()),
            call_timeout_secs,
            circuit_breaker_enabled: false,
            ..Default::default()
        }
    }

    async fn connect_gated_task_upstream(
        name: &str,
        state: Arc<GatedTaskUpstreamState>,
    ) -> UpstreamServer {
        let (server_transport, client_transport) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            serve_gated_legacy_task_upstream(server_transport, state).await;
        });

        let tools = Arc::new(arc_swap::ArcSwap::from_pointee(Vec::<Tool>::new()));
        let handler = Arc::new(UpstreamClientHandler::new_for_tests(
            Arc::from(name.to_string()),
            Arc::clone(&tools),
            crate::server::no_events(),
        ));
        let client = handler
            .serve(client_transport)
            .await
            .expect("connect gated task upstream test client");

        let capabilities = gated_legacy_task_capabilities();

        UpstreamServer {
            capabilities,
            ..UpstreamServer::for_tests(name.to_string(), client, tools)
        }
    }

    /// The parked runtime of `connect_frozen_task_upstream`, released even when
    /// an assertion panics.
    struct FrozenUpstreamRuntime {
        thaw: Option<std::sync::mpsc::Sender<()>>,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl FrozenUpstreamRuntime {
        /// Poll the service loops again, until this is dropped.
        fn thaw(&self) {
            let _ = self.thaw.as_ref().map(|thaw| thaw.send(()));
        }
    }

    impl Drop for FrozenUpstreamRuntime {
        fn drop(&mut self) {
            self.thaw.take();
            self.stop.take();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// A router with `server` connected to a gated task upstream.
    async fn gated_task_router(
        server: &str,
        state: &Arc<GatedTaskUpstreamState>,
        call_timeout_secs: u64,
    ) -> Arc<ToolRouter> {
        let sm = Arc::new(ServerManager::new());
        sm.replace_server(
            server,
            &gated_task_server_config(call_timeout_secs),
            connect_gated_task_upstream(server, Arc::clone(state)).await,
        )
        .await;
        Arc::new(ToolRouter::new(sm, RouterConfig::default()))
    }

    /// Connect a real rmcp client and server, then stop polling the runtime
    /// that owns their service loops, so the client's bounded peer queue can be
    /// filled.
    fn connect_frozen_task_upstream(
        name: &str,
        state: Arc<GatedTaskUpstreamState>,
    ) -> (UpstreamServer, FrozenUpstreamRuntime) {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let (thaw_tx, thaw_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let name = name.to_string();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build frozen upstream runtime");
            let upstream = runtime.block_on(connect_gated_task_upstream(&name, state));
            ready_tx.send(upstream).expect("publish frozen upstream");
            if thaw_rx.recv().is_ok() {
                let _ = runtime.block_on(stop_rx);
            }
        });
        let upstream = ready_rx.recv().expect("receive frozen upstream");
        (
            upstream,
            FrozenUpstreamRuntime {
                thaw: Some(thaw_tx),
                stop: Some(stop_tx),
                thread: Some(thread),
            },
        )
    }

    fn upstream_working_task(task_id: &str) -> Task {
        Task::new(
            task_id.to_string(),
            TaskStatus::Working,
            rmcp::task_manager::current_timestamp(),
            rmcp::task_manager::current_timestamp(),
        )
    }

    /// Yields until `flag` is set, without sleeping, so paused time stays
    /// frozen. Returns whether it was seen.
    async fn yield_until(flag: &AtomicBool) -> bool {
        for _ in 0..1000 {
            tokio::task::yield_now().await;
            if flag.load(Ordering::SeqCst) {
                return true;
            }
        }
        false
    }

    /// An upstream whose `tasks/cancel` never answers must neither delay the
    /// abort of later records nor hang the teardown.
    #[tokio::test(start_paused = true)]
    async fn cleanup_is_bounded_and_aborts_local_tasks_before_hung_upstream_cancel() {
        let state = GatedTaskUpstreamState::new(true, true);
        let router = gated_task_router("hung", &state, 5).await;

        let owner = crate::downstream_identity::http_session_task_owner("session-hung-teardown");

        let (dropped, handle) = spawn_until_aborted();
        {
            let mut store = router.task_store.lock().await;
            store
                .create_passthrough(
                    owner.clone(),
                    ToolSource::unknown("hung_tool"),
                    &upstream_working_task("upstream-task-hung"),
                    TaskUpstreamRef::Task {
                        server_id: "hung".to_string(),
                        task_id: "upstream-task-hung".to_string(),
                    },
                    None,
                )
                .expect("create passthrough record");
            let local = store
                .create(
                    owner.clone(),
                    ToolSource::unknown("long_running_tool"),
                    None,
                )
                .expect("create local record");
            store.attach_abort_handle(&local.task_id, handle);
        }
        assert_eq!(router.task_count_for_owner(&owner).await, 2);

        let cleanup_router = Arc::clone(&router);
        let cleanup_owner = owner.clone();
        let cleanup = tokio::spawn(async move {
            cleanup_router.cleanup_tasks_for_owner(&cleanup_owner).await;
        });

        // Paused time has not moved, so the cancel's timeout cannot have
        // unblocked this.
        assert!(
            yield_until(&dropped).await,
            "local record must be aborted before the hung upstream cancel resolves"
        );
        assert!(
            !cleanup.is_finished(),
            "cleanup must still be parked on the hung upstream cancel at this point"
        );

        tokio::time::timeout(Duration::from_secs(60), cleanup)
            .await
            .expect("cleanup_tasks_for_owner must return within the per-upstream bound")
            .expect("cleanup task must not panic");

        assert_eq!(router.task_count_for_owner(&owner).await, 0);
        assert!(
            state.cancel_received_for("upstream-task-hung"),
            "the hung upstream must have received the forwarded cancel request"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stale_live_task_expiry_sends_bounded_upstream_cancellation() {
        let state = GatedTaskUpstreamState::new(true, false);
        let router = gated_task_router("expiry-upstream", &state, 5).await;

        let owner = crate::downstream_identity::http_session_task_owner("session-expired-upstream");
        {
            let mut store = router.task_store.lock().await;
            store
                .create_passthrough(
                    owner.clone(),
                    ToolSource::unknown("slow"),
                    &upstream_working_task("upstream-expired-1"),
                    TaskUpstreamRef::Task {
                        server_id: "expiry-upstream".to_string(),
                        task_id: "upstream-expired-1".to_string(),
                    },
                    None,
                )
                .expect("create stale passthrough task");
        }

        tokio::time::advance(Duration::from_millis(
            crate::tasks::DEFAULT_STALE_IN_FLIGHT_TTL_MS + 1,
        ))
        .await;
        let listed = router
            .list_tasks_for_owner(&owner, None)
            .await
            .expect("expiry cleanup remains best effort");
        assert!(listed.tasks.is_empty());
        assert_eq!(
            state.cancel_log.lock().unwrap().as_slice(),
            ["upstream-expired-1"]
        );
    }

    /// On timeout the caller still gets the locally cancelled task.
    #[tokio::test(start_paused = true)]
    async fn cancel_task_for_owner_is_bounded_when_upstream_cancel_hangs() {
        let state = GatedTaskUpstreamState::new(true, true);
        let router = gated_task_router("hung", &state, 5).await;

        let owner = crate::downstream_identity::http_session_task_owner("session-hung-cancel");
        let task = router
            .task_store
            .lock()
            .await
            .create_passthrough(
                owner.clone(),
                ToolSource::unknown("hung_tool"),
                &upstream_working_task("upstream-task-hung"),
                TaskUpstreamRef::Task {
                    server_id: "hung".to_string(),
                    task_id: "upstream-task-hung".to_string(),
                },
                None,
            )
            .expect("create passthrough record");

        let cancelled = tokio::time::timeout(
            Duration::from_secs(60),
            router.cancel_task_for_owner(&owner, &task.task_id),
        )
        .await
        .expect("cancel_task_for_owner must return within the per-upstream bound")
        .expect("cancel must succeed locally even when the upstream never answers");

        assert_eq!(cancelled.task.status, TaskStatus::Cancelled);
        assert!(
            state.cancel_received_for("upstream-task-hung"),
            "the hung upstream must have received the forwarded cancel request"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn task_status_and_result_are_bounded_when_upstream_hangs() {
        let state = GatedTaskUpstreamState::new(true, true);
        let router = gated_task_router("hung", &state, 5).await;

        let owner = crate::downstream_identity::http_session_task_owner("session-hung-get");
        let task = router
            .task_store
            .lock()
            .await
            .create_passthrough(
                owner.clone(),
                ToolSource::unknown("hung_tool"),
                &upstream_working_task("upstream-task-hung"),
                TaskUpstreamRef::Task {
                    server_id: "hung".to_string(),
                    task_id: "upstream-task-hung".to_string(),
                },
                None,
            )
            .expect("create passthrough record");

        let started = tokio::time::Instant::now();
        let status = tokio::time::timeout(
            Duration::from_secs(60),
            router.get_task_info_for_owner(&owner, &task.task_id),
        )
        .await
        .expect("tasks/get must give up within the call timeout");
        assert!(status.is_err());
        let result = tokio::time::timeout(
            Duration::from_secs(60),
            router.get_task_result_for_owner(&owner, &task.task_id),
        )
        .await
        .expect("tasks/result must give up within the call timeout");
        assert!(result.is_err());
        assert_eq!(started.elapsed(), Duration::from_secs(10));
    }

    /// A teardown during the upstream round trip sees no record yet. The create
    /// must then fail, leave no record, and cancel the task the upstream made.
    #[tokio::test]
    async fn native_enqueue_racing_teardown_cancels_upstream_and_returns_error() {
        let state = GatedTaskUpstreamState::new(false, false);
        let router = gated_task_router("mock", &state, 5).await;

        let mut routes = HashMap::new();
        routes.insert(
            "Mock__hang".to_string(),
            ("mock".to_string(), "hang".to_string()),
        );
        router.replace_snapshot(RouterSnapshot::for_test(routes, Vec::new()));

        let owner = crate::downstream_identity::http_session_task_owner("session-native-race");
        let enqueue_router = Arc::clone(&router);
        let enqueue_owner = owner.clone();
        let enqueue = tokio::spawn(async move {
            enqueue_router
                .enqueue_tool_task("Mock__hang", None, None, enqueue_owner, None, None)
                .await
        });

        assert!(
            yield_until(&state.enqueue_entered).await,
            "upstream enqueue handler must have been entered"
        );

        router.cleanup_tasks_for_owner(&owner).await;

        state.enqueue_gate.open();
        let result = tokio::time::timeout(Duration::from_secs(10), enqueue)
            .await
            .expect("enqueue must resolve once the gate opens")
            .expect("enqueue task must not panic");

        let error =
            result.expect_err("a create landing after teardown must error, not orphan a record");
        assert_eq!(error.code, ErrorCode::INVALID_REQUEST);
        assert_eq!(
            router.task_count_for_owner(&owner).await,
            0,
            "no record may exist for the torn-down owner"
        );
        assert!(
            state.cancel_received_for("upstream-task-1"),
            "the upstream must be told to cancel the native task it created"
        );

        // The owner can create again once the create has ended.
        router
            .task_store
            .lock()
            .await
            .create(owner.clone(), ToolSource::unknown("fresh_tool"), None)
            .expect("fresh create after the tombstone cleared");
        assert_eq!(router.task_count_for_owner(&owner).await, 1);
    }

    /// Fill the 1,024 slots of a frozen upstream's peer channel, so the next
    /// send waits.
    async fn fill_peer_queue(peer: &rmcp::service::Peer<rmcp::RoleClient>) {
        for index in 0..1024 {
            tokio::time::timeout(
                Duration::from_secs(1),
                peer.send_cancellable_request(
                    ClientRequest::PingRequest(PingRequest::default()),
                    PeerRequestOptions::default(),
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("peer queue filled before slot {index}"))
            .expect("queue ping request");
        }
    }

    /// rmcp's bounded peer channel can hold a request back before it has an id
    /// to cancel, so the call timeout must cover sending too.
    #[tokio::test(start_paused = true)]
    async fn native_enqueue_bounds_request_handle_acquisition() {
        let state = GatedTaskUpstreamState::new(false, true);
        let sm = Arc::new(ServerManager::new());
        let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
        let (upstream, _frozen_runtime) = connect_frozen_task_upstream("mock", Arc::clone(&state));
        let peer = upstream.client.peer().clone();
        sm.replace_server("mock", &gated_task_server_config(2), upstream)
            .await;

        fill_peer_queue(&peer).await;

        let mut routes = HashMap::new();
        routes.insert(
            "Mock__echo".to_string(),
            ("mock".to_string(), "echo".to_string()),
        );
        router.replace_snapshot(RouterSnapshot::for_test(routes, Vec::new()));

        let owner = crate::downstream_identity::http_session_task_owner("session-full-peer-queue");
        let result = tokio::time::timeout(
            Duration::from_secs(60),
            router.enqueue_tool_task("Mock__echo", None, None, owner.clone(), None, None),
        )
        .await
        .expect("request-handle acquisition must respect the configured timeout");

        let error = result.expect_err("a full peer queue must time out task creation");
        assert!(error.message.contains("timed out"), "{error:?}");
        assert_eq!(router.task_count_for_owner(&owner).await, 0);
    }

    /// A snapshot with the one tool `exposed`, routed to (`server_id`,
    /// `original`).
    fn install_single_route(router: &ToolRouter, exposed: &str, server_id: &str, original: &str) {
        let mut routes = HashMap::new();
        routes.insert(
            exposed.to_string(),
            (server_id.to_string(), original.to_string()),
        );
        router.replace_snapshot(RouterSnapshot::for_test(routes, Vec::new()));
    }

    fn authorized_task_context(
        principal: crate::types::PrincipalId,
        request_id: i64,
    ) -> DownstreamCallContext {
        DownstreamCallContext::http(
            format!("quota-session-{request_id}"),
            RequestId::from(NumberOrString::Number(request_id)),
            ClientType::Unknown,
        )
        .with_trace_id(Arc::<str>::from(format!("{request_id:032x}")))
        .with_authorization(
            principal,
            std::collections::BTreeSet::from(["tools:read".to_string(), "tasks:use".to_string()]),
        )
    }

    fn authorized_modern_task_context(
        principal: crate::types::PrincipalId,
        request_id: i64,
    ) -> DownstreamCallContext {
        authorized_task_context(principal, request_id).with_protocol(
            crate::protocol::ProtocolEra::Modern,
            crate::protocol::MODERN_PROTOCOL_VERSION,
        )
    }

    /// The call is still waiting for a slot in rmcp's queue when the client
    /// cancels it, so there is no request id to cancel yet.
    #[tokio::test]
    async fn a_cancel_before_the_request_has_an_id_reaches_the_server_with_its_reason() {
        let state = GatedTaskUpstreamState::new(false, false);
        let sm = Arc::new(ServerManager::new());
        let router = ToolRouter::new(Arc::clone(&sm), RouterConfig::default());
        let (upstream, frozen_runtime) = connect_frozen_task_upstream("mock", Arc::clone(&state));
        fill_peer_queue(upstream.client.peer()).await;
        sm.replace_server("mock", &gated_task_server_config(30), upstream)
            .await;
        install_single_route(&router, "Mock__hang", "mock", "hang");

        let context =
            DownstreamCallContext::ipc("client", RequestId::Number(1), ClientType::Unknown, None);
        let mut call = Box::pin(router.call_tool_with_context(
            "Mock__hang",
            None,
            None,
            Some(context.clone()),
        ));
        assert!(futures::poll!(&mut call).is_pending());
        router.cancel_downstream_request(&context, Some("user stopped it".to_string()));

        frozen_runtime.thaw();
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(call, state.wait_for_enqueue_cancel())
        })
        .await
        .expect("the server hears of the cancel")
        .0
        .expect_err("a cancelled call has no result");
        assert_eq!(
            state.enqueue_cancel_reason.lock().unwrap().as_deref(),
            Some("user stopped it")
        );
    }

    #[tokio::test]
    async fn modern_downstream_forces_local_wrapper_around_legacy_native_upstream() {
        let state = GatedTaskUpstreamState::new(false, false);
        let router = gated_task_router("mock", &state, 5).await;
        install_single_route(&router, "Mock__echo", "mock", "echo");

        let principal = crate::types::PrincipalId::downstream_oauth(
            "https://issuer.example",
            "modern-client",
            "https://plug.example/mcp",
        );
        let owner = TaskOwner::new(principal.owner_key());
        let created = router
            .enqueue_tool_task(
                "Mock__echo",
                None,
                None,
                owner.clone(),
                None,
                Some(authorized_modern_task_context(principal, 77)),
            )
            .await
            .expect("create Plug-owned modern task");

        assert_ne!(created.task.task_id, "upstream-task-1");
        assert!(
            yield_until(&state.enqueue_entered).await,
            "ordinary upstream call must start inside the local wrapper"
        );
        let upstream = router
            .task_store
            .lock()
            .await
            .upstream_for_owner(&owner, &created.task.task_id)
            .expect("task ownership");
        assert!(
            matches!(upstream, Some(TaskUpstreamRef::Request { .. })),
            "modern task must track an ordinary request, never a legacy native task"
        );

        router.cleanup_tasks_for_owner(&owner).await;
    }

    #[tokio::test]
    async fn modern_get_inlines_result_for_legacy_passthrough_completed_in_same_process() {
        let state = GatedTaskUpstreamState::new(false, true);
        let router = gated_task_router("mock", &state, 5).await;
        let owner = TaskOwner::new(Arc::<str>::from("shared-durable-principal"));
        let local = router
            .task_store
            .lock()
            .await
            .create_passthrough(
                owner.clone(),
                ToolSource::unknown("Mock__echo"),
                &upstream_working_task("upstream-task-1"),
                TaskUpstreamRef::Task {
                    server_id: "mock".to_string(),
                    task_id: "upstream-task-1".to_string(),
                },
                None,
            )
            .expect("legacy passthrough record");

        let modern = router
            .get_modern_task_for_owner(&owner, &local.task_id)
            .await
            .expect("modern projection fetches separate legacy result");
        let rmcp::model::TaskPayload::Completed { result } = modern.task.payload else {
            panic!("expected completed task payload");
        };
        assert_eq!(result["content"][0]["text"], "done");
        assert_eq!(result["isError"], false);
        // The upstream ran the tool, and its skill link still names it.
        assert_eq!(result["content"][1]["uri"], "skill://mock/refunds/SKILL.md");
    }

    async fn enqueue_quota_test_task(
        router: &Arc<ToolRouter>,
        principal: crate::types::PrincipalId,
        request_id: i64,
    ) -> Result<CreateTaskResult, McpError> {
        let owner = TaskOwner::new(principal.owner_key());
        router
            .enqueue_tool_task(
                "Mock__echo",
                None,
                None,
                owner,
                None,
                Some(authorized_task_context(principal, request_id)),
            )
            .await
    }

    #[tokio::test]
    async fn durable_task_quota_is_principal_isolated_and_released_on_cleanup() {
        let quotas =
            crate::admission::AdmissionQuotas::new(crate::admission::AdmissionQuotaConfig {
                tasks: 2,
                queued_task_creations: 8,
                per_principal_divisor: 2,
                ..Default::default()
            });
        let sm = Arc::new(ServerManager::new());
        let router = Arc::new(ToolRouter::new_with_quotas(
            sm,
            RouterConfig::default(),
            quotas,
        ));
        install_single_route(&router, "Mock__echo", "missing", "echo");
        let principal_a = crate::types::PrincipalId::downstream_oauth(
            "https://issuer.example",
            "client-a",
            "https://plug.example/mcp",
        );
        let principal_b = crate::types::PrincipalId::downstream_oauth(
            "https://issuer.example",
            "client-b",
            "https://plug.example/mcp",
        );
        let owner_a = TaskOwner::new(principal_a.owner_key());

        enqueue_quota_test_task(&router, principal_a.clone(), 1)
            .await
            .expect("principal A first task");
        let error = enqueue_quota_test_task(&router, principal_a.clone(), 2)
            .await
            .expect_err("principal A must not exceed its retained task quota");
        assert_eq!(error.code, rmcp::model::ErrorCode(-32007));
        enqueue_quota_test_task(&router, principal_b, 3)
            .await
            .expect("principal B retains an independent share");

        router.cleanup_tasks_for_owner(&owner_a).await;
        enqueue_quota_test_task(&router, principal_a, 4)
            .await
            .expect("cleanup must release the retained task lease");
    }

    #[tokio::test]
    async fn durable_task_quota_enforces_global_limit_and_releases_on_cleanup() {
        let quotas =
            crate::admission::AdmissionQuotas::new(crate::admission::AdmissionQuotaConfig {
                tasks: 1,
                queued_task_creations: 8,
                per_principal_divisor: 1,
                ..Default::default()
            });
        let sm = Arc::new(ServerManager::new());
        let router = Arc::new(ToolRouter::new_with_quotas(
            sm,
            RouterConfig::default(),
            quotas,
        ));
        install_single_route(&router, "Mock__echo", "missing", "echo");
        let principal_a = crate::types::PrincipalId::downstream_oauth(
            "https://issuer.example",
            "client-a",
            "https://plug.example/mcp",
        );
        let principal_b = crate::types::PrincipalId::downstream_oauth(
            "https://issuer.example",
            "client-b",
            "https://plug.example/mcp",
        );
        let owner_a = TaskOwner::new(principal_a.owner_key());

        enqueue_quota_test_task(&router, principal_a, 10)
            .await
            .expect("first global task slot");
        let error = enqueue_quota_test_task(&router, principal_b.clone(), 11)
            .await
            .expect_err("global quota must reject another principal while full");
        assert_eq!(error.code, rmcp::model::ErrorCode(-32007));

        router.cleanup_tasks_for_owner(&owner_a).await;
        enqueue_quota_test_task(&router, principal_b, 12)
            .await
            .expect("cleanup must release global capacity");
    }

    /// A create for a session that is already gone is refused before any
    /// upstream traffic and leaves nothing behind.
    #[tokio::test]
    async fn enqueue_refuses_when_owner_liveness_probe_reports_closed() {
        let sm = Arc::new(ServerManager::new());
        let router = Arc::new(ToolRouter::new(sm, RouterConfig::default()));
        let owner = crate::downstream_identity::http_session_task_owner("session-already-gone");

        let probe: OwnerLivenessProbe = Arc::new(|| false);
        let error = router
            .enqueue_tool_task("Mock__echo", None, None, owner.clone(), Some(probe), None)
            .await
            .expect_err("a probe reporting the owner closed must refuse the create");

        assert_eq!(error.code, ErrorCode::INVALID_REQUEST);
        assert!(
            error
                .message
                .contains("session closed during task creation"),
            "unexpected refusal message: {}",
            error.message
        );
        assert_eq!(router.task_count_for_owner(&owner).await, 0);

        let mut store = router.task_store.lock().await;
        assert!(
            !store.owner_has_lifecycle_entry(&owner),
            "the create guard must be released — ledger back at zero for this owner"
        );
        store
            .create(owner.clone(), ToolSource::unknown("fresh_tool"), None)
            .expect("fresh create after a probe refusal");
    }

    /// A create the upstream never answers ends at the server's call timeout,
    /// is cancelled upstream, and leaves nothing behind.
    #[tokio::test(start_paused = true)]
    async fn hung_native_create_is_bounded_and_cancels_upstream_request() {
        let state = GatedTaskUpstreamState::new(false, false);
        let router = gated_task_router("mock", &state, 2).await;
        install_single_route(&router, "Mock__hang", "mock", "hang");

        let owner =
            crate::downstream_identity::http_session_task_owner("session-hung-native-create");
        let enqueue_router = Arc::clone(&router);
        let enqueue_owner = owner.clone();
        let enqueue = tokio::spawn(async move {
            enqueue_router
                .enqueue_tool_task("Mock__hang", None, None, enqueue_owner, None, None)
                .await
        });

        assert!(
            yield_until(&state.enqueue_entered).await,
            "upstream enqueue handler must have been entered"
        );

        let result = tokio::time::timeout(Duration::from_secs(60), enqueue)
            .await
            .expect("hung native create must resolve within the per-upstream bound")
            .expect("enqueue task must not panic");
        let error = result.expect_err("a never-answering upstream must surface an error");
        assert!(
            error.message.contains("timed out"),
            "unexpected error message: {}",
            error.message
        );

        assert!(
            yield_until(&state.enqueue_cancelled).await,
            "the upstream must receive a request-level cancel for the timed-out create"
        );

        assert_eq!(
            router.task_count_for_owner(&owner).await,
            0,
            "a timed-out create must not leave a record"
        );
        let mut store = router.task_store.lock().await;
        assert!(
            !store.owner_has_lifecycle_entry(&owner),
            "the create guard must be released after the timeout"
        );
        store
            .create(owner.clone(), ToolSource::unknown("fresh_tool"), None)
            .expect("fresh create after the timed-out enqueue resolved");
    }

    /// Driven through the response channel itself: through the whole stack rmcp
    /// answers `Cancelled` once the cancel is sent, so the late result cannot
    /// be timed.
    #[tokio::test]
    async fn native_create_reaper_cancels_late_created_upstream_task() {
        let state = GatedTaskUpstreamState::new(false, true);
        let sm = Arc::new(ServerManager::new());
        sm.replace_server(
            "mock",
            &gated_task_server_config(5),
            connect_gated_task_upstream("mock", Arc::clone(&state)).await,
        )
        .await;

        let (tx, rx) = tokio::sync::oneshot::channel();
        let reaper = spawn_late_task_reaper(
            rx,
            Arc::clone(&sm),
            Duration::from_secs(5),
            "mock".to_string(),
            Arc::from("trace-reaper-test"),
        );
        let task = upstream_working_task("late-task");
        tx.send(Ok(ServerResult::CreateTaskResult(
            rmcp::model::CreateTaskResult::new((&task).into()),
        )))
        .expect("deliver the late create result to the reaper");

        tokio::time::timeout(Duration::from_secs(10), reaper)
            .await
            .expect("reaper must resolve once the late result lands")
            .expect("reaper task must not panic");
        assert!(
            state.cancel_received_for("late-task"),
            "the reaper must cancel a late-created upstream task by id"
        );
    }

    /// axum drops its POST handler when the HTTP client disconnects. The task
    /// the upstream makes must still be recorded for its live owner.
    #[tokio::test]
    async fn dropped_enqueue_caller_does_not_orphan_native_create() {
        let state = GatedTaskUpstreamState::new(false, false);
        let router = gated_task_router("mock", &state, 5).await;
        install_single_route(&router, "Mock__hang", "mock", "hang");

        let owner = crate::downstream_identity::http_session_task_owner("session-caller-drop");
        let enqueue_router = Arc::clone(&router);
        let enqueue_owner = owner.clone();
        let enqueue = tokio::spawn(async move {
            enqueue_router
                .enqueue_tool_task("Mock__hang", None, None, enqueue_owner, None, None)
                .await
        });

        assert!(
            yield_until(&state.enqueue_entered).await,
            "upstream enqueue handler must have been entered"
        );

        enqueue.abort();
        let _ = enqueue.await;

        state.enqueue_gate.open();
        let mut recorded = false;
        for _ in 0..200 {
            if router.task_count_for_owner(&owner).await == 1 {
                recorded = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            recorded,
            "the detached round trip must record the created task for the live owner"
        );
        assert!(
            !state.cancel_received_for("upstream-task-1"),
            "a live owner's recorded task must not be cancelled"
        );

        let mut released = false;
        for _ in 0..200 {
            if !router
                .task_store
                .lock()
                .await
                .owner_has_lifecycle_entry(&owner)
            {
                released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            released,
            "the create guard must be released once the detached round trip completes"
        );
    }

    /// What a `GatedCallUpstreamHandler`, a server without tasks, was asked.
    /// rmcp cancels the request's `context.ct` and never aborts the handler, so
    /// the handler has to look.
    struct GatedCallUpstreamState {
        call_gate: TestGate,
        call_entered: AtomicBool,
        call_cancelled: AtomicBool,
    }

    impl GatedCallUpstreamState {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                call_gate: TestGate::new(false),
                call_entered: AtomicBool::new(false),
                call_cancelled: AtomicBool::new(false),
            })
        }
    }

    struct GatedCallUpstreamHandler {
        state: Arc<GatedCallUpstreamState>,
    }

    impl ServerHandler for GatedCallUpstreamHandler {
        fn get_info(&self) -> ServerInfo {
            ServerInfo::new(ServerCapabilities::default())
        }

        fn call_tool(
            &self,
            _request: CallToolRequestParams,
            context: RequestContext<RoleServer>,
        ) -> impl Future<Output = Result<CallToolResponse, McpError>> + Send + '_ {
            let state = Arc::clone(&self.state);
            async move {
                state.call_entered.store(true, Ordering::SeqCst);
                tokio::select! {
                    _ = context.ct.cancelled() => {
                        state.call_cancelled.store(true, Ordering::SeqCst);
                        Err(McpError::internal_error("call cancelled by client", None))
                    }
                    _ = state.call_gate.wait() => {
                        Ok(CallToolResult::success(vec![ContentBlock::text("done")]).into())
                    }
                }
            }
        }
    }

    async fn connect_gated_call_upstream(
        name: &str,
        state: Arc<GatedCallUpstreamState>,
    ) -> UpstreamServer {
        connect_call_upstream(name, GatedCallUpstreamHandler { state }).await
    }

    /// A router with `mock` connected to a gated call upstream.
    async fn gated_call_router(state: &Arc<GatedCallUpstreamState>) -> Arc<ToolRouter> {
        let sm = Arc::new(ServerManager::new());
        sm.replace_server(
            "mock",
            &gated_task_server_config(5),
            connect_gated_call_upstream("mock", Arc::clone(state)).await,
        )
        .await;
        Arc::new(ToolRouter::new(sm, RouterConfig::default()))
    }

    async fn connect_call_upstream(name: &str, upstream: impl ServerHandler) -> UpstreamServer {
        let (server_transport, client_transport) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let server = upstream
                .serve(server_transport)
                .await
                .expect("start gated call upstream test server");
            let _ = server.waiting().await;
        });

        let tools = Arc::new(arc_swap::ArcSwap::from_pointee(Vec::<Tool>::new()));
        let handler = Arc::new(UpstreamClientHandler::new_for_tests(
            Arc::from(name.to_string()),
            Arc::clone(&tools),
            crate::server::no_events(),
        ));
        let client = handler
            .serve(client_transport)
            .await
            .expect("connect gated call upstream test client");

        UpstreamServer {
            ..UpstreamServer::for_tests(name.to_string(), client, tools)
        }
    }

    /// The owner is torn down after the request was sent and before it is on
    /// the record. Only the executor still knows the request, so it must cancel
    /// it and give its call slot back.
    #[tokio::test]
    async fn record_vanishing_between_send_and_record_cancels_upstream_request() {
        let state = GatedCallUpstreamState::new();
        let router = gated_call_router(&state).await;
        let sm = router.server_manager();
        sm.apply_live_settings("mock", &one_call_at_a_time());
        install_single_route(&router, "Mock__hang", "mock", "hang");

        let owner = crate::downstream_identity::http_session_task_owner("session-record-vanish");
        let created = router
            .enqueue_tool_task("Mock__hang", None, None, owner.clone(), None, None)
            .await
            .expect("enqueue local wrapper task");

        // Held before the executor can reach `set_upstream_request`, so it
        // parks there with the request sent.
        let mut store = router.task_store.lock().await;
        assert!(
            yield_until(&state.call_entered).await,
            "upstream call_tool must have been entered"
        );
        assert!(
            store
                .upstream_for_owner(&owner, &created.task.task_id)
                .expect("record must still exist while the lock is held")
                .is_none(),
            "the upstream request must not be recorded yet — this test targets the gap"
        );

        // Drained without the abort, as the executor would see it.
        let drained = store.cleanup_owner(&owner);
        assert_eq!(drained.len(), 1, "exactly the one wrapper record");
        drop(drained);
        drop(store);

        assert!(
            yield_until(&state.call_cancelled).await,
            "the executor must send an explicit request-level cancel when its record is gone"
        );

        let semaphore = sm
            .call_slots("mock")
            .expect("mock semaphore installed above");
        let mut permit_released = false;
        for _ in 0..200 {
            if semaphore.available_permits() == 1 {
                permit_released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            permit_released,
            "the Missing branch must release the per-server concurrency permit"
        );
        assert_eq!(
            router.task_count_for_owner(&owner).await,
            0,
            "nothing may be re-inserted for the torn-down owner"
        );
    }

    /// The same gap, with the executor aborted in it: the dropped guard sends
    /// the cancel.
    #[tokio::test]
    async fn abort_between_send_and_record_fires_cancel_guard() {
        let state = GatedCallUpstreamState::new();
        let router = gated_call_router(&state).await;
        let sm = router.server_manager();
        sm.apply_live_settings("mock", &one_call_at_a_time());
        install_single_route(&router, "Mock__hang", "mock", "hang");

        let owner = crate::downstream_identity::http_session_task_owner("session-abort-in-gap");
        let created = router
            .enqueue_tool_task("Mock__hang", None, None, owner.clone(), None, None)
            .await
            .expect("enqueue local wrapper task");

        let mut store = router.task_store.lock().await;
        assert!(
            yield_until(&state.call_entered).await,
            "upstream call_tool must have been entered"
        );
        assert!(
            store
                .upstream_for_owner(&owner, &created.task.task_id)
                .expect("record must still exist while the lock is held")
                .is_none(),
            "the upstream request must not be recorded yet — this test targets the gap"
        );

        let drained = store.cleanup_owner(&owner);
        assert_eq!(drained.len(), 1, "exactly the one wrapper record");
        for (upstream, handle) in drained {
            assert!(
                upstream.is_none(),
                "pre-record teardown must observe no upstream ref — nothing for it to cancel"
            );
            if let Some(handle) = handle {
                handle.abort();
            }
        }
        drop(store);

        assert!(
            yield_until(&state.call_cancelled).await,
            "the abort-cancel guard must fire a request-level cancel for the in-flight call"
        );

        let semaphore = sm
            .call_slots("mock")
            .expect("mock semaphore installed above");
        let mut permit_released = false;
        for _ in 0..200 {
            if semaphore.available_permits() == 1 {
                permit_released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            permit_released,
            "aborting the executor must release the per-server concurrency permit"
        );
        assert_eq!(router.task_count_for_owner(&owner).await, 0);
    }

    fn one_call_at_a_time() -> crate::config::ServerConfig {
        crate::config::ServerConfig {
            max_concurrent: 1,
            ..Default::default()
        }
    }

    /// The task's record once it is no longer working.
    async fn settled_task(router: &Arc<ToolRouter>, owner: &TaskOwner, task_id: &str) -> Task {
        for _ in 0..500 {
            let task = router
                .get_task_info_for_owner(owner, task_id)
                .await
                .expect("task info")
                .task;
            if task.status != TaskStatus::Working {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("task {task_id} is still working");
    }

    #[tokio::test]
    async fn a_task_on_a_server_waiting_for_sign_in_fails_without_calling_it() {
        let state = GatedCallUpstreamState::new();
        let router = gated_call_router(&state).await;
        let sm = router.server_manager();
        sm.mark_auth_required("mock");
        install_single_route(&router, "Mock__hang", "mock", "hang");

        let owner = crate::downstream_identity::http_session_task_owner("session-sign-in");
        let created = router
            .enqueue_tool_task("Mock__hang", None, None, owner.clone(), None, None)
            .await
            .expect("enqueue");

        let task = settled_task(&router, &owner, &created.task.task_id).await;
        assert_eq!(task.status, TaskStatus::Failed);
        assert!(!state.call_entered.load(Ordering::SeqCst));
    }

    /// A server that runs tasks itself is asked to create one the way any
    /// tool is called: not while it waits for sign-in, and counted as a
    /// call when it answers.
    #[tokio::test]
    async fn a_native_task_create_is_a_tool_call() {
        let owner = crate::downstream_identity::http_session_task_owner("session-native-call");
        let connect = |state: Arc<GatedTaskUpstreamState>| async move {
            let sm = Arc::new(ServerManager::new());
            let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
            sm.replace_server(
                "mock",
                &gated_task_server_config(5),
                connect_gated_task_upstream("mock", state).await,
            )
            .await;
            install_single_route(&router, "Mock__echo", "mock", "echo");
            (sm, router)
        };

        let state = GatedTaskUpstreamState::new(false, true);
        let (sm, router) = connect(Arc::clone(&state)).await;
        sm.mark_auth_required("mock");
        router
            .enqueue_tool_task("Mock__echo", None, None, owner.clone(), None, None)
            .await
            .expect_err("a server waiting for sign-in is not asked");
        assert!(!state.enqueue_entered.load(Ordering::SeqCst));

        let (sm, router) = connect(GatedTaskUpstreamState::new(false, true)).await;
        let created = router
            .enqueue_tool_task("Mock__echo", None, None, owner.clone(), None, None)
            .await
            .expect("the server creates the task");
        assert_ne!(created.task.task_id, "upstream-task-1");
        assert_eq!(
            sm.metrics_snapshot("mock")
                .map(|metrics| metrics.call_count),
            Some(1)
        );
        router.cleanup_tasks_for_owner(&owner).await;
    }

    struct SkillLinkUpstream;

    impl ServerHandler for SkillLinkUpstream {
        fn get_info(&self) -> ServerInfo {
            ServerInfo::new(ServerCapabilities::default())
        }

        async fn call_tool(
            &self,
            _request: CallToolRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> Result<CallToolResponse, McpError> {
            Ok(CallToolResult::success(vec![ContentBlock::resource_link(
                rmcp::model::Resource::new("skill://refunds/SKILL.md", "SKILL.md"),
            )])
            .into())
        }
    }

    #[tokio::test]
    async fn a_task_result_names_its_server_in_skill_links_and_counts_as_a_call() {
        let sm = Arc::new(ServerManager::new());
        let router = Arc::new(ToolRouter::new(Arc::clone(&sm), RouterConfig::default()));
        sm.replace_server(
            "mock",
            &gated_task_server_config(5),
            connect_call_upstream("mock", SkillLinkUpstream).await,
        )
        .await;
        install_single_route(&router, "Mock__skill", "mock", "skill");

        let owner = crate::downstream_identity::http_session_task_owner("session-skill");
        let created = router
            .enqueue_tool_task("Mock__skill", None, None, owner.clone(), None, None)
            .await
            .expect("enqueue");
        let task = settled_task(&router, &owner, &created.task.task_id).await;
        assert_eq!(task.status, TaskStatus::Completed);

        let payload = router
            .get_task_result_for_owner(&owner, &created.task.task_id)
            .await
            .expect("task result");
        let result: CallToolResult = serde_json::from_value(payload.0).expect("tool result");
        let link = result.content[0]
            .as_resource_link()
            .expect("the skill link");
        assert_eq!(link.uri, "skill://mock/refunds/SKILL.md");
        assert_eq!(
            sm.metrics_snapshot("mock")
                .map(|metrics| metrics.call_count),
            Some(1)
        );
    }

    #[tokio::test]
    async fn a_task_whose_server_dies_with_the_call_is_not_sent_again() {
        let mut config = crate::config::Config::default();
        let mut mock = crate::test_helpers::mock_server("echo");
        mock.args
            .extend(["--fail-mode".to_string(), "crash".to_string()]);
        config.servers.insert("mock".to_string(), mock);
        let engine = crate::engine::Engine::new(config);
        engine.start().await;
        let router = Arc::clone(engine.tool_router());

        let owner = crate::downstream_identity::http_session_task_owner("session-crash");
        let created = router
            .enqueue_tool_task("Mock__echo", None, None, owner.clone(), None, None)
            .await
            .expect("enqueue");
        let task = settled_task(&router, &owner, &created.task.task_id).await;

        assert_eq!(task.status, TaskStatus::Failed);
        let message = task.status_message.unwrap_or_default();
        assert!(
            message.contains("may or may not have completed"),
            "unexpected status: {message}"
        );
        engine.shutdown().await;
    }

    #[tokio::test]
    async fn a_tasks_cursor_plug_never_gave_out_is_refused_not_restarted() {
        let router = Arc::new(ToolRouter::new(
            Arc::new(ServerManager::new()),
            RouterConfig::default(),
        ));
        let owner = TaskOwner::new(Arc::<str>::from("cursor-owner"));
        router
            .task_store
            .lock()
            .await
            .create(owner.clone(), ToolSource::unknown("Mock__echo"), None)
            .expect("task");
        let page = |cursor: &str| {
            let mut request = PaginatedRequestParams::default();
            request.cursor = Some(cursor.to_string());
            router.list_tasks_for_owner(&owner, Some(request))
        };

        let error = page("not-a-cursor").await.expect_err("an unknown cursor");
        assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
        // Past the end, as tasks expiring between pages leave it: the last
        // page, empty, not the first one again.
        let past_end = page("7").await.expect("a cursor past the end");
        assert!(past_end.tasks.is_empty());
        assert!(past_end.next_cursor.is_none());
    }
}
