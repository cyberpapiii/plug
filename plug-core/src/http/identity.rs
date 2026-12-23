use super::server::HttpState;
use crate::downstream_identity::HttpCredential;
use crate::downstream_oauth::{AccessTokenClaims, DownstreamOauthManager};
use crate::proxy::{DownstreamCallContext, ToolRouter};
use crate::session::SessionStore;
use rmcp::ErrorData as McpError;
use rmcp::model::*;
use std::sync::Arc;

/// Who sent a request, as the auth middleware proved it. Nothing else makes
/// one, and every name Plug gives an HTTP caller comes from here.
#[derive(Debug, Clone)]
pub(super) enum Caller {
    /// The listener asks for no credential, which only a loopback one may.
    Loopback,
    /// It presented the configured bearer token.
    SharedBearer,
    /// It presented an access token `issuer` gave it.
    Grant {
        issuer: Arc<str>,
        claims: AccessTokenClaims,
    },
}

impl Caller {
    pub(super) fn grant(manager: &DownstreamOauthManager, claims: AccessTokenClaims) -> Self {
        Self::Grant {
            issuer: Arc::from(manager.base_url()),
            claims,
        }
    }

    pub(super) fn claims(&self) -> Option<&AccessTokenClaims> {
        match self {
            Self::Grant { claims, .. } => Some(claims),
            Self::Loopback | Self::SharedBearer => None,
        }
    }

    pub(super) fn credential(&self) -> HttpCredential<'_> {
        match self {
            Self::Loopback => HttpCredential::Loopback,
            Self::SharedBearer => HttpCredential::SharedBearer,
            Self::Grant { issuer, claims } => HttpCredential::Grant {
                issuer,
                client_id: &claims.client_id,
                resource: &claims.resource,
            },
        }
    }

    /// Attach the caller to a call context.
    ///
    /// An OAuth token carries its granted scopes and principal lifecycle. The
    /// other two are local principals: the trust comes from the credential or
    /// the listener, not from client-provided metadata, and holds in both
    /// protocol eras.
    pub(super) fn attach_to(&self, context: DownstreamCallContext) -> DownstreamCallContext {
        let credential = self.credential();
        let context = context.with_client_key(Some(credential.client_key()));
        match self.claims() {
            Some(claims) => context
                .with_authorization(credential.principal(), claims.scopes.clone())
                .with_principal_lifecycle(claims.principal_lifecycle.clone()),
            None => context.with_local_principal(credential.principal()),
        }
    }
}

/// One HTTP request as the dispatcher sees it: a legacy request inside its
/// session, or a stateless modern request identified by its credential.
pub(super) struct HttpDownstreamContext {
    pub(super) session_id: Arc<str>,
    pub(super) request_id: RequestId,
    pub(super) client_type: crate::types::ClientType,
    pub(super) trace_id: Arc<str>,
    pub(super) sessions: Arc<SessionStore>,
    pub(super) caller: Caller,
    pub(super) protocol_era: crate::protocol::ProtocolEra,
    pub(super) client_metadata: Option<crate::protocol::ClientMetadata>,
    /// What a modern request declared in `_meta`. HTTP serves the modern
    /// tasks extension, so a modern request always has one.
    pub(super) modern_task_client: Option<ClientCapabilities>,
    pub(super) events_discoverable: bool,
    /// See [`DownstreamCallContext::exchange`]. Set for a modern request
    /// that carries a call; a modern cancel arrives in an exchange of its
    /// own and names the call by request id.
    exchange: Option<u64>,
}

static NEXT_EXCHANGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl HttpDownstreamContext {
    /// `session` is the legacy session the request belongs to; a modern
    /// request has none and goes by its credential's owner key instead.
    pub(super) fn new(
        state: &HttpState,
        caller: Caller,
        session: Option<&str>,
        request_id: RequestId,
        trace_id: Arc<str>,
        request_meta: Option<&RequestMetaObject>,
    ) -> Self {
        let (session_id, client_type, client_metadata, modern_task_client, protocol_era) =
            match session {
                Some(session_id) => (
                    Arc::<str>::from(session_id),
                    state
                        .sessions
                        .get_client_type(session_id)
                        .unwrap_or(crate::types::ClientType::Unknown),
                    None,
                    None,
                    crate::protocol::ProtocolEra::Legacy,
                ),
                None => {
                    let client_info = request_meta.and_then(RequestMetaObject::client_info);
                    (
                        Arc::<str>::from(caller.credential().principal().owner_key()),
                        client_info
                            .as_ref()
                            .map(|info| crate::client_detect::detect_client(&info.name))
                            .unwrap_or(crate::types::ClientType::Unknown),
                        client_info.map(|info| crate::protocol::ClientMetadata {
                            name: Arc::from(info.name),
                            version: Arc::from(info.version),
                        }),
                        Some(
                            request_meta
                                .and_then(RequestMetaObject::client_capabilities)
                                .unwrap_or_default(),
                        ),
                        crate::protocol::ProtocolEra::Modern,
                    )
                }
            };
        let events_discoverable = protocol_era == crate::protocol::ProtocolEra::Modern
            && super::events::events_discoverable(state, &caller);
        Self {
            session_id,
            request_id,
            client_type,
            trace_id,
            sessions: Arc::clone(&state.sessions),
            caller,
            protocol_era,
            client_metadata,
            modern_task_client,
            events_discoverable,
            exchange: None,
        }
    }

    /// Mark a stateless request as the only one its exchange carries.
    pub(super) fn with_progress_stream(mut self) -> Self {
        self.exchange = Some(NEXT_EXCHANGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        self
    }

    pub(super) fn in_own_exchange(mut self) -> Self {
        if self.protocol_era == crate::protocol::ProtocolEra::Modern {
            self.exchange = Some(NEXT_EXCHANGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        }
        self
    }
}

/// Who owns the tasks `client_id`'s grant for `resource` creates.
pub(super) fn grant_task_owner(
    manager: &DownstreamOauthManager,
    client_id: &str,
    resource: &str,
) -> crate::tasks::TaskOwner {
    HttpCredential::Grant {
        issuer: manager.base_url(),
        client_id,
        resource,
    }
    .task_owner(None)
}

impl crate::dispatch::DownstreamContext for HttpDownstreamContext {
    fn downstream_call_context(&self) -> DownstreamCallContext {
        let mut context = DownstreamCallContext::http(
            Arc::clone(&self.session_id),
            self.request_id.clone(),
            self.client_type,
        )
        .with_trace_id(Arc::clone(&self.trace_id))
        .with_protocol(self.protocol_era, self.protocol_era.version_str());
        if let Some(metadata) = &self.client_metadata {
            context = context
                .with_client_metadata(Arc::clone(&metadata.name), Arc::clone(&metadata.version));
        }
        if let Some(exchange) = self.exchange {
            if self.protocol_era == crate::protocol::ProtocolEra::Modern {
                context = context.in_exchange(exchange);
            } else {
                context.progress_exchange = Some(exchange);
            }
        }
        self.caller.attach_to(context)
    }

    fn session_bound(&self) -> bool {
        self.protocol_era == crate::protocol::ProtocolEra::Legacy
    }

    fn task_owner(&self) -> Result<crate::tasks::TaskOwner, McpError> {
        let session_id = self.session_bound().then_some(self.session_id.as_ref());
        Ok(self.caller.credential().task_owner(session_id))
    }

    /// A session leaves the store before what it holds is released, so one
    /// still in the store has not begun to end.
    fn owner_liveness_probe(&self) -> Option<crate::tasks::OwnerLivenessProbe> {
        if !self.session_bound() {
            return None;
        }
        let sessions = Arc::clone(&self.sessions);
        let session_id = Arc::clone(&self.session_id);
        Some(Arc::new(move || sessions.validate(&session_id).is_ok()))
    }

    fn modern_task_client(&self) -> Option<&ClientCapabilities> {
        self.modern_task_client.as_ref()
    }

    fn events_discoverable(&self) -> bool {
        self.events_discoverable
    }
}

pub(super) struct HttpRequestCancellationGuard {
    pub(super) router: Arc<ToolRouter>,
    pub(super) context: DownstreamCallContext,
    pub(super) armed: bool,
}

impl HttpRequestCancellationGuard {
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for HttpRequestCancellationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.router.cancel_downstream_request(
                &self.context,
                Some("downstream HTTP request ended".to_string()),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::DownstreamContext as _;
    use crate::http::test_support::test_state;

    #[tokio::test]
    async fn each_stateless_request_is_its_own_exchange() {
        let state = test_state();
        let context = |session: Option<&str>| {
            HttpDownstreamContext::new(
                &state,
                Caller::Loopback,
                session,
                RequestId::Number(1),
                Arc::from("trace"),
                None,
            )
            .in_own_exchange()
            .downstream_call_context()
        };
        let (first, second) = (context(None), context(None));
        assert_eq!(first.client_id, second.client_id);
        assert_ne!(first.exchange, second.exchange);
        assert_ne!(first.notification_target(), second.notification_target());

        // A legacy request is told apart by its session already.
        assert_eq!(context(Some("legacy-session")).exchange, None);
    }
}
