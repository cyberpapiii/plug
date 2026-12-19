use super::error::HttpError;
use super::identity::AuthStatus;
use super::response::json_response_for_era;
use super::server::HttpState;
use crate::downstream_oauth::AccessTokenClaims;
use crate::downstream_oauth::paths;
use crate::events::{EVENT_SCOPE, EventSource};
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

fn audience_server(state: &HttpState, claims: &AccessTokenClaims) -> Option<String> {
    let base = state.downstream_oauth()?.resource();
    claims
        .resource
        .strip_prefix(&format!("{base}/"))
        .and_then(crate::config::server_from_segment)
}

/// The asking client and the event sources it can see, when there are any.
pub(super) fn event_sources_for<'a>(
    state: &'a HttpState,
    auth: &'a AuthStatus,
) -> Option<(&'a AccessTokenClaims, Vec<&'a Arc<dyn EventSource>>)> {
    let AuthStatus::Authenticated(Some(claims)) = auth else {
        return None;
    };
    if !claims.principal_lifecycle.is_active() {
        return None;
    }
    let server = audience_server(state, claims);
    let sources: Vec<_> = state
        .event_sources
        .iter()
        .filter(|source| {
            source.discoverable_to(&claims.client_id)
                && server.as_deref().is_none_or(|server| {
                    source.catalog(&claims.client_id).iter().any(|item| {
                        item["name"]
                            .as_str()
                            .is_some_and(|name| source.belongs_to(name, server))
                    })
                })
        })
        .collect();
    (!sources.is_empty()).then_some((claims, sources))
}

pub(super) fn events_discoverable(state: &HttpState, auth: &AuthStatus) -> bool {
    event_sources_for(state, auth).is_some()
}

/// MCP Events: an HTTP-only, modern-only surface whose callers are OAuth
/// grants. See `crate::events`.
pub(super) async fn event_request(
    state: &Arc<HttpState>,
    auth_status: &AuthStatus,
    custom: &CustomRequest,
    request_id: RequestId,
) -> Result<Response, HttpError> {
    let subscription_method = match custom.method.as_str() {
        "events/subscribe" => Some("events/subscribe"),
        "events/unsubscribe" => Some("events/unsubscribe"),
        _ => None,
    };
    if let Some(method) = subscription_method {
        tracing::debug!(method, "MCP Events subscription request");
    }
    let sources = event_sources_for(state, auth_status);
    let server = sources
        .as_ref()
        .and_then(|(claims, _)| audience_server(state, claims));
    let has_scope = sources
        .as_ref()
        .is_some_and(|(claims, _)| claims.scopes.iter().any(|s| s == EVENT_SCOPE));
    // Advertise a scope challenge only to an active client that can see
    // events. This is incremental consent, never a grant or an event
    // subscription.
    if let Some(method) = subscription_method
        && sources.is_some()
        && !has_scope
        && let Some(manager) = state.downstream_oauth()
    {
        tracing::debug!(
            method,
            missing_scope = EVENT_SCOPE,
            "MCP Events subscription refused"
        );
        return Err(HttpError::InsufficientScopeWithMetadata {
            metadata_url: server
                .as_deref()
                .and_then(crate::config::server_segment)
                .map(|part| {
                    format!(
                        "{}/{part}",
                        manager.url(paths::PROTECTED_RESOURCE_METADATA_FOR_MCP)
                    )
                })
                .unwrap_or_else(|| manager.url(paths::PROTECTED_RESOURCE_METADATA)),
            scope: EVENT_SCOPE.to_string(),
        });
    }
    let params = custom.params.clone().unwrap_or_else(|| json!({}));
    // Static catalog discovery must precede incremental subscription consent.
    let result = match sources.filter(|_| subscription_method.is_none() || has_scope) {
        None => Err(crate::events::denied()),
        Some((claims, sources)) => match custom.method.as_str() {
            "events/list" => {
                if params
                    .as_object()
                    .is_none_or(|p| p.keys().any(|k| k != "_meta" && k != "cursor"))
                    || params.get("cursor").is_some_and(|v| !v.is_null())
                {
                    Err(crate::events::invalid("invalid event list parameters"))
                } else {
                    let events: Vec<_> = sources
                        .iter()
                        .flat_map(|source| {
                            source
                                .catalog(&claims.client_id)
                                .into_iter()
                                .filter(|item| {
                                    server.as_deref().is_none_or(|s| {
                                        item["name"]
                                            .as_str()
                                            .is_some_and(|name| source.belongs_to(name, s))
                                    })
                                })
                        })
                        .collect();
                    Ok(json!({ "events": events }))
                }
            }
            method => match params["name"].as_str().and_then(|name| {
                sources.iter().find(|source| {
                    source.owns(name)
                        && server.as_deref().is_none_or(|s| source.belongs_to(name, s))
                })
            }) {
                None => Err(crate::events::invalid("unsupported event")),
                Some(source) if method == "events/subscribe" => {
                    source.subscribe(&claims.client_id, &params).await
                }
                Some(source) => source.unsubscribe(&claims.client_id, &params).await,
            },
        },
    };
    if let Some(method) = subscription_method {
        tracing::debug!(
            method,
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
