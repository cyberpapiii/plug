//! The tool calls a downstream client can still cancel.

use super::*;

/// What is known of the request a call was sent on as. A cancel can come
/// before the request has gone out, when there is nothing yet to cancel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum UpstreamRequestSlot<T> {
    #[default]
    Unset,
    /// Cancelled before it was sent, for this reason.
    CancelledFirst(Option<String>),
    Set(T),
}

impl<T> UpstreamRequestSlot<T> {
    /// The request went out as `request`. Returns the reason to cancel it at
    /// once when a cancel came first.
    #[must_use = "a cancel that came first still has to reach the server"]
    pub(crate) fn set(&mut self, request: T) -> Option<Option<String>> {
        match std::mem::replace(self, Self::Set(request)) {
            Self::CancelledFirst(reason) => Some(reason),
            Self::Unset | Self::Set(_) => None,
        }
    }

    pub(crate) fn get(&self) -> Option<&T> {
        match self {
            Self::Set(request) => Some(request),
            Self::Unset | Self::CancelledFirst(_) => None,
        }
    }

    /// The request to cancel now. With none sent yet, `reason` waits for it.
    pub(crate) fn cancel(&mut self, reason: Option<String>) -> Option<&T> {
        if !matches!(self, Self::Set(_)) {
            *self = Self::CancelledFirst(reason);
        }
        self.get()
    }

    /// The request, forgetting it.
    pub(crate) fn take(&mut self) -> Option<T> {
        match std::mem::take(self) {
            Self::Set(request) => Some(request),
            Self::Unset | Self::CancelledFirst(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ActiveCall {
    pub(super) downstream: DownstreamCallContext,
    pub(super) downstream_progress_token: Option<ProgressToken>,
    server: String,
    request: UpstreamRequestSlot<RequestId>,
    progress_token: Option<ProgressToken>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct DownstreamCallKey {
    transport: DownstreamTransport,
    client_id: Arc<str>,
    request_id: RequestId,
    exchange: Option<u64>,
}

impl From<&DownstreamCallContext> for DownstreamCallKey {
    fn from(value: &DownstreamCallContext) -> Self {
        Self {
            transport: value.transport,
            client_id: Arc::clone(&value.client_id),
            request_id: value.request_id.clone(),
            exchange: value.exchange,
        }
    }
}

/// Every active call, found by the client's request, by the request sent to
/// its server, and by that request's progress token. The maps change only
/// here and in [`ActiveCallGuard`], so they agree.
#[derive(Debug, Default)]
pub(super) struct ActiveCalls {
    calls: DashMap<u64, ActiveCall>,
    by_downstream: DashMap<DownstreamCallKey, u64>,
    by_request: DashMap<(String, RequestId), u64>,
    by_progress: DashMap<(String, ProgressToken), u64>,
}

/// One call's place in [`ActiveCalls`], given up when dropped.
#[derive(Debug)]
pub(super) struct ActiveCallGuard<'a> {
    calls: &'a ActiveCalls,
    call_id: u64,
}

impl ActiveCalls {
    /// Take `downstream`'s place for a call to `server`. Refused while the
    /// same client request has a call here already.
    pub(super) fn register(
        &self,
        call_id: u64,
        downstream: DownstreamCallContext,
        server: &str,
        downstream_progress_token: Option<ProgressToken>,
    ) -> Result<ActiveCallGuard<'_>, McpError> {
        let key = DownstreamCallKey::from(&downstream);
        let era = downstream.protocol_era;
        self.calls.insert(
            call_id,
            ActiveCall {
                downstream,
                downstream_progress_token,
                server: server.to_string(),
                request: UpstreamRequestSlot::Unset,
                progress_token: None,
            },
        );
        match self.by_downstream.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(_) => {
                self.calls.remove(&call_id);
                Err(crate::protocol::ProtocolOutcome::RetryableTransition.into_error(era))
            }
            dashmap::mapref::entry::Entry::Vacant(entry) => {
                entry.insert(call_id);
                Ok(ActiveCallGuard {
                    calls: self,
                    call_id,
                })
            }
        }
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.calls.len()
    }

    /// The call `server` got as `request_id`.
    pub(super) fn by_request(&self, server: &str, request_id: &RequestId) -> Option<ActiveCall> {
        let key = (server.to_string(), request_id.clone());
        let call_id = *self.by_request.get(&key)?;
        self.calls.get(&call_id).map(|call| call.clone())
    }

    /// The call `server` reports progress on under `token`.
    pub(super) fn by_progress(&self, server: &str, token: &ProgressToken) -> Option<ActiveCall> {
        let key = (server.to_string(), token.clone());
        let call_id = *self.by_progress.get(&key)?;
        self.calls.get(&call_id).map(|call| call.clone())
    }

    /// The clients with a call to `server`.
    pub(super) fn waiting_on(&self, server: &str) -> HashSet<NotificationTarget> {
        self.calls
            .iter()
            .filter(|call| call.server == server)
            .map(|call| call.downstream.notification_target())
            .collect()
    }

    /// The calls of the socket session `session_id`.
    pub(super) fn of_session(&self, session_id: &str) -> Vec<DownstreamCallContext> {
        self.calls
            .iter()
            .filter(|call| {
                call.downstream.transport == DownstreamTransport::Ipc
                    && call.downstream.client_id.as_ref() == session_id
            })
            .map(|call| call.downstream.clone())
            .collect()
    }

    /// Cancel the call `context` names. Returns the server and the request
    /// to cancel there; a call not sent yet is cancelled when it is.
    pub(super) fn cancel(
        &self,
        context: &DownstreamCallContext,
        reason: Option<String>,
    ) -> Option<(String, RequestId)> {
        let Some(call_id) = self.named_by(context) else {
            tracing::debug!(
                transport = ?context.transport,
                request_id = ?context.request_id,
                "no active call found for downstream cancellation"
            );
            return None;
        };
        let mut call = self.calls.get_mut(&call_id)?;
        call.downstream.cancellation.cancel();
        let request_id = call.request.cancel(reason)?.clone();
        Some((call.server.clone(), request_id))
    }

    /// The active call `context` names. A cancel sent in an exchange of its
    /// own names a stateless call by its request id alone, which finds it
    /// only when no other caller under the same principal used that id.
    fn named_by(&self, context: &DownstreamCallContext) -> Option<u64> {
        let key = DownstreamCallKey::from(context);
        if let Some(call_id) = self.by_downstream.get(&key) {
            return Some(*call_id);
        }
        if key.exchange.is_some() {
            return None;
        }
        let mut matching = self.by_downstream.iter().filter(|entry| {
            let candidate = entry.key();
            candidate.exchange.is_some()
                && candidate.transport == key.transport
                && candidate.client_id == key.client_id
                && candidate.request_id == key.request_id
        });
        let call_id = *matching.next()?.value();
        if matching.next().is_some() {
            tracing::debug!(
                request_id = ?context.request_id,
                "a cancel names a request id two callers are using; cancelling neither"
            );
            return None;
        }
        Some(call_id)
    }
}

impl ActiveCallGuard<'_> {
    /// The call went to its server as `request_id`, reporting progress under
    /// `progress_token`. Returns the reason to cancel it at once when a
    /// cancel came first.
    #[must_use = "a cancel that came first still has to reach the server"]
    pub(super) fn sent(
        &self,
        request_id: RequestId,
        progress_token: Option<ProgressToken>,
    ) -> Option<Option<String>> {
        let mut call = self.calls.calls.get_mut(&self.call_id)?;
        let cancelled = call.request.set(request_id.clone());
        call.progress_token = progress_token.clone();
        let server = call.server.clone();
        drop(call);
        if let Some(token) = progress_token {
            self.calls
                .by_progress
                .insert((server.clone(), token), self.call_id);
        }
        self.calls
            .by_request
            .insert((server, request_id), self.call_id);
        cancelled
    }
}

impl Drop for ActiveCallGuard<'_> {
    fn drop(&mut self) {
        let Some((_, mut call)) = self.calls.calls.remove(&self.call_id) else {
            return;
        };
        // A server that restarted may have given an id of ours to a newer call.
        let ours = |registered: &u64| *registered == self.call_id;
        self.calls
            .by_downstream
            .remove_if(&DownstreamCallKey::from(&call.downstream), |_, id| ours(id));
        if let Some(request_id) = call.request.take() {
            self.calls
                .by_request
                .remove_if(&(call.server.clone(), request_id), |_, id| ours(id));
        }
        if let Some(token) = call.progress_token {
            self.calls
                .by_progress
                .remove_if(&(call.server, token), |_, id| ours(id));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: i64) -> RequestId {
        RequestId::from(NumberOrString::Number(id))
    }

    fn token(name: &str) -> ProgressToken {
        ProgressToken(NumberOrString::String(Arc::from(name)))
    }

    fn client(id: i64) -> DownstreamCallContext {
        DownstreamCallContext::ipc("client-a", request(id), ClientType::Unknown, None)
    }

    #[test]
    fn a_request_is_found_by_its_id_not_by_its_server() {
        let calls = ActiveCalls::default();
        assert!(calls.by_request("s1", &request(1)).is_none());
        let first = calls.register(1, client(1), "s1", None).unwrap();
        assert_eq!(first.sent(request(101), None), None);
        let other = DownstreamCallContext::http("session-b", request(2), ClientType::Unknown);
        let second = calls.register(2, other, "s1", None).unwrap();
        assert_eq!(second.sent(request(202), None), None);

        let found = calls.by_request("s1", &request(202)).unwrap();
        assert_eq!(
            found.downstream.notification_target(),
            NotificationTarget::Http {
                session_id: Arc::from("session-b"),
            },
        );
    }

    #[test]
    fn progress_is_found_by_the_token_the_server_was_given() {
        let calls = ActiveCalls::default();
        let call = calls
            .register(1, client(1), "s1", Some(token("downstream-token")))
            .unwrap();
        assert_eq!(call.sent(request(42), Some(token("upstream-token"))), None);
        assert!(calls.by_progress("s1", &token("upstream-token")).is_some());
        assert!(
            calls
                .by_progress("s1", &token("downstream-token"))
                .is_none()
        );
    }

    #[test]
    fn a_cancel_before_the_request_is_sent_waits_for_it() {
        let calls = ActiveCalls::default();
        let call = calls.register(1, client(1), "s1", None).unwrap();
        let reason = Some("cancelled".to_string());
        assert_eq!(calls.cancel(&client(1), reason.clone()), None);

        assert_eq!(
            call.sent(request(42), Some(token("progress"))),
            Some(reason)
        );
        assert!(calls.by_progress("s1", &token("progress")).is_some());
        // Sent, so another cancel names the request instead of waiting.
        assert_eq!(
            calls.cancel(&client(1), None),
            Some(("s1".to_string(), request(42)))
        );
    }

    #[test]
    fn a_call_that_ends_leaves_nothing_behind() {
        let calls = ActiveCalls::default();
        let call = calls.register(1, client(1), "s1", None).unwrap();
        assert_eq!(call.sent(request(42), Some(token("progress"))), None);
        // Another call now holds the id, as after a server restart.
        let newer = calls.register(2, client(2), "s1", None).unwrap();
        assert_eq!(newer.sent(request(42), None), None);
        drop(call);
        assert!(calls.by_request("s1", &request(42)).is_some());
        drop(newer);
        assert!(calls.calls.is_empty() && calls.by_downstream.is_empty());
        assert!(calls.by_request.is_empty() && calls.by_progress.is_empty());
    }

    #[test]
    fn concurrent_duplicate_downstream_key_never_evicts_the_winner() {
        let calls = ActiveCalls::default();
        let context = client(77).with_protocol(
            crate::protocol::ProtocolEra::Modern,
            crate::protocol::SUPPORTED_PROTOCOL_VERSION,
        );
        let start = std::sync::Barrier::new(2);
        let results = std::thread::scope(|scope| {
            let threads = [41_u64, 42_u64].map(|call_id| {
                let (calls, context, start) = (&calls, context.clone(), &start);
                scope.spawn(move || {
                    start.wait();
                    calls.register(call_id, context, "upstream", None)
                })
            });
            threads.map(|thread| thread.join().unwrap())
        });

        let (won, lost): (Vec<_>, Vec<_>) = results.into_iter().partition(Result::is_ok);
        assert_eq!((won.len(), lost.len()), (1, 1));
        let winner = won.into_iter().next().unwrap().unwrap();
        let loser_error = lost.into_iter().next().unwrap().unwrap_err();
        assert_eq!(
            loser_error.code,
            rmcp::model::ErrorCode(
                crate::protocol::ProtocolOutcome::RetryableTransition
                    .encode(crate::protocol::ProtocolEra::Modern)
                    .code
            )
        );

        // The rejected call took nothing of the winner's.
        assert_eq!(calls.named_by(&context), Some(winner.call_id));
        assert_eq!(calls.len(), 1);
        drop(winner);
        assert_eq!(calls.named_by(&context), None);
        assert_eq!(calls.len(), 0);
    }

    #[test]
    fn a_session_that_ends_names_only_its_own_calls() {
        let calls = ActiveCalls::default();
        let of = |session: &str, id| {
            DownstreamCallContext::ipc(session, request(id), ClientType::ClaudeCode, None)
        };
        let _held = [
            calls.register(1, of("session-a", 1), "upstream", None),
            calls.register(2, of("session-a", 2), "upstream", None),
            calls.register(3, of("session-b", 1), "upstream", None),
        ]
        .map(Result::unwrap);
        assert_eq!(calls.of_session("session-a").len(), 2);
        assert_eq!(calls.of_session("session-b").len(), 1);
    }
}
