use super::error::HttpError;
use super::identity::Caller;
use super::response::json_response_for_era;
use super::server::HttpState;
use crate::downstream_oauth::AccessTokenClaims;
use crate::events::{EVENT_SCOPE, EventError, EventSource};
use axum::body::Bytes;
use axum::extract::DefaultBodyLimit;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use rmcp::ErrorData as McpError;
use rmcp::model::*;
use serde_json::json;
use std::sync::Arc;

/// Sources that take events pushed from outside sign those requests
/// themselves, so these routes sit outside the MCP auth layers.
pub(super) fn ingest_router(sources: &[Arc<dyn EventSource>]) -> Router {
    let mut router = Router::new();
    for source in sources {
        let Some(path) = source.ingest_path() else {
            continue;
        };
        let source = Arc::clone(source);
        router = router.merge(
            Router::new()
                .route(
                    path,
                    post(move |headers: HeaderMap, body: Bytes| async move {
                        match source.ingest(&headers, &body).await {
                            Ok(value) => Json(value).into_response(),
                            Err(error) => {
                                (error.http_status(), Json(json!({"error":error.message})))
                                    .into_response()
                            }
                        }
                    }),
                )
                .layer(DefaultBodyLimit::max(crate::events::MAX_BODY)),
        );
    }
    router
}

/// A method of MCP Events, an HTTP-only, modern-only surface whose callers are
/// OAuth grants. See `crate::events`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EventMethod {
    List,
    Subscribe,
    Unsubscribe,
}

impl EventMethod {
    pub(super) fn parse(method: &str) -> Option<Self> {
        [Self::List, Self::Subscribe, Self::Unsubscribe]
            .into_iter()
            .find(|known| known.name() == method)
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::List => "events/list",
            Self::Subscribe => "events/subscribe",
            Self::Unsubscribe => "events/unsubscribe",
        }
    }
}

/// The events one client can see at the address its token is for.
struct EventView<'a> {
    claims: &'a AccessTokenClaims,
    /// The sources that let this client know of them.
    sources: Vec<&'a Arc<dyn EventSource>>,
}

impl<'a> EventView<'a> {
    /// `None` when there is nothing the caller may know of.
    fn of(state: &'a HttpState, caller: &'a Caller) -> Option<Self> {
        let claims = caller.claims()?;
        if !claims.principal_lifecycle.is_active() {
            return None;
        }
        let mut view = Self {
            claims,
            sources: Vec::new(),
        };
        let combined = claims.audience.server().is_none();
        view.sources = state
            .event_sources
            .iter()
            .filter(|source| {
                source.discoverable_to(&claims.client_id)
                    && (combined || !view.catalog_of(source).is_empty())
            })
            .collect();
        (!view.sources.is_empty()).then_some(view)
    }

    /// Whether `source`'s event `name` is served at this address.
    fn serves(&self, source: &Arc<dyn EventSource>, name: &str) -> bool {
        self.claims
            .audience
            .server()
            .is_none_or(|server| source.belongs_to(name, server))
    }

    fn catalog_of(&self, source: &Arc<dyn EventSource>) -> Vec<serde_json::Value> {
        let mut events = source.catalog(&self.claims.client_id);
        if self.claims.audience.server().is_some() {
            events.retain(|event| {
                event["name"]
                    .as_str()
                    .is_some_and(|name| self.serves(source, name))
            });
        }
        events
    }

    fn catalog(&self) -> Vec<serde_json::Value> {
        self.sources
            .iter()
            .flat_map(|source| self.catalog_of(source))
            .collect()
    }

    fn source_of(
        &self,
        params: &serde_json::Value,
    ) -> Result<&'a Arc<dyn EventSource>, EventError> {
        params["name"]
            .as_str()
            .and_then(|name| {
                self.sources
                    .iter()
                    .copied()
                    .find(|source| source.owns(name) && self.serves(source, name))
            })
            .ok_or_else(|| crate::events::invalid("unsupported event"))
    }

    async fn answer(
        &self,
        method: EventMethod,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, EventError> {
        let client_id = &self.claims.client_id;
        match method {
            EventMethod::List => {
                if params
                    .as_object()
                    .is_none_or(|p| p.keys().any(|k| k != "_meta" && k != "cursor"))
                    || params.get("cursor").is_some_and(|v| !v.is_null())
                {
                    return Err(crate::events::invalid("invalid event list parameters"));
                }
                Ok(json!({ "events": self.catalog() }))
            }
            EventMethod::Subscribe => self.source_of(params)?.subscribe(client_id, params).await,
            EventMethod::Unsubscribe => {
                self.source_of(params)?.unsubscribe(client_id, params).await
            }
        }
    }
}

pub(super) fn events_discoverable(state: &HttpState, caller: &Caller) -> bool {
    EventView::of(state, caller).is_some()
}

/// Answer one MCP Events request.
pub(super) async fn event_request(
    state: &Arc<HttpState>,
    caller: &Caller,
    method: EventMethod,
    params: Option<&serde_json::Value>,
    request_id: RequestId,
) -> Result<Response, HttpError> {
    // The catalog can be read before the owner consents to subscriptions.
    let subscription = method != EventMethod::List;
    if subscription {
        tracing::debug!(method = method.name(), "MCP Events subscription request");
    }
    let view = EventView::of(state, caller);
    let may_subscribe = view
        .as_ref()
        .is_some_and(|view| view.claims.scopes.iter().any(|scope| scope == EVENT_SCOPE));
    // Advertise a scope challenge only to an active client that can see
    // events. This is incremental consent, never a grant or an event
    // subscription.
    if let Some(view) = &view
        && subscription
        && !may_subscribe
        && let Some(manager) = state.downstream_oauth()
    {
        tracing::debug!(
            method = method.name(),
            missing_scope = EVENT_SCOPE,
            "MCP Events subscription refused"
        );
        return Err(HttpError::InsufficientScopeWithMetadata {
            metadata_url: manager.metadata_url(&view.claims.audience),
            scope: EVENT_SCOPE.to_string(),
        });
    }
    let result = match &view {
        Some(view) if !subscription || may_subscribe => {
            view.answer(method, params.unwrap_or(&json!({}))).await
        }
        _ => Err(crate::events::denied()),
    };
    if subscription {
        tracing::debug!(
            method = method.name(),
            ok = result.is_ok(),
            "MCP Events subscription outcome"
        );
    }
    let response = match result {
        Ok(mut value) => {
            crate::protocol::rewrite_modern_result(&mut value);
            ServerJsonRpcMessage::response(
                ServerResult::CustomResult(CustomResult::new(value)),
                request_id,
            )
        }
        Err(error) => ServerJsonRpcMessage::error(
            McpError::new(
                ErrorCode(error.code),
                error.message,
                error.reason.map(|reason| json!({"reason":reason})),
            ),
            Some(request_id),
        ),
    };
    json_response_for_era(&response, crate::protocol::ProtocolEra::Modern)
}

#[cfg(test)]
mod tests;
