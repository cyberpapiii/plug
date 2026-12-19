use super::error::HttpError;
use super::server::{PROTOCOL_VERSION_HEADER, SESSION_ID_HEADER};
use crate::mcp_http_headers::{HEADER_MISMATCH_CODE, HeaderMismatch};
use crate::notifications::{NotificationTarget, ProtocolNotification};
use crate::protocol::SUPPORTED_PROTOCOL_VERSION;
use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use rmcp::model::*;
use serde_json::json;
use std::convert::Infallible;
use std::future::Future;
use std::time::Duration;

pub(super) fn header_mismatch_response(
    message: &ClientJsonRpcMessage,
    err: HeaderMismatch,
    era: crate::protocol::ProtocolEra,
) -> Response {
    let id = match message {
        JsonRpcMessage::Request(request) => serde_json::to_value(&request.id).unwrap_or_default(),
        _ => serde_json::Value::Null,
    };
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": HEADER_MISMATCH_CODE,
            "message": err.message,
        }
    });
    let mut response = (StatusCode::BAD_REQUEST, Json(body)).into_response();
    if era == crate::protocol::ProtocolEra::Modern {
        response.headers_mut().insert(
            PROTOCOL_VERSION_HEADER,
            HeaderValue::from_static(crate::protocol::MODERN_PROTOCOL_VERSION),
        );
    }
    response
}

/// An `/mcp` answer is the caller's alone: never cached or sniffed. A
/// stream also asks proxies not to buffer it.
pub(super) fn mark_private(response: &mut Response, stream: bool) {
    let headers = response.headers_mut();
    headers.insert(
        "X-Content-Type-Options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if stream {
        headers.insert("X-Accel-Buffering", HeaderValue::from_static("no"));
    }
}

pub(super) fn json_response_for_era(
    msg: &ServerJsonRpcMessage,
    era: crate::protocol::ProtocolEra,
) -> Result<Response, HttpError> {
    let status = if era == crate::protocol::ProtocolEra::Modern {
        match msg {
            JsonRpcMessage::Error(error) if error.error.code == ErrorCode::METHOD_NOT_FOUND => {
                StatusCode::NOT_FOUND
            }
            JsonRpcMessage::Error(error)
                if matches!(
                    error.error.code,
                    ErrorCode::HEADER_MISMATCH
                        | ErrorCode::UNSUPPORTED_PROTOCOL_VERSION
                        | ErrorCode::MISSING_REQUIRED_CLIENT_CAPABILITY
                        | ErrorCode::INVALID_PARAMS
                ) =>
            {
                StatusCode::BAD_REQUEST
            }
            _ => StatusCode::OK,
        }
    } else {
        StatusCode::OK
    };
    let body = serde_json::to_vec(msg)
        .map_err(|e| HttpError::Internal(format!("failed to serialize response: {e}")))?;

    let mut response = (status, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    mark_private(&mut response, false);
    if era == crate::protocol::ProtocolEra::Modern {
        response.headers_mut().insert(
            PROTOCOL_VERSION_HEADER,
            HeaderValue::from_static(crate::protocol::MODERN_PROTOCOL_VERSION),
        );
    }

    Ok(response)
}

/// How long a legacy tool call may run before its reply becomes an event
/// stream. Tunnels and proxies drop a request that is silent for about a
/// hundred seconds.
pub(super) const LONG_CALL_AFTER: Duration = Duration::from_secs(45);

/// How often a held-open reply says it is still there.
pub(super) const LONG_CALL_KEEP_ALIVE: Duration = Duration::from_secs(15);

/// Answer a legacy request with plain JSON when it finishes within `patience`.
/// Past that the reply becomes an event stream that carries keep-alives until
/// the one message is ready, so nothing between Plug and the client gives up
/// on a call that is still running.
pub(super) async fn answer_or_keep_open(
    call: impl Future<Output = ServerJsonRpcMessage> + Send + 'static,
    patience: Duration,
) -> Result<Response, HttpError> {
    use axum::response::sse::{Event, KeepAlive, Sse};

    let mut call = Box::pin(call);
    tokio::select! {
        message = &mut call => return json_response_for_era(&message, crate::protocol::ProtocolEra::Legacy),
        _ = tokio::time::sleep(patience) => {}
    }
    let stream = futures::stream::once(async move {
        let message = call.await;
        let data = serde_json::to_string(&message).unwrap_or_else(|_| "null".to_string());
        Ok::<Event, Infallible>(Event::default().data(data))
    });
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(LONG_CALL_KEEP_ALIVE))
        .into_response();
    mark_private(&mut response, true);
    Ok(response)
}

/// Return modern server notifications and the final JSON-RPC response on one
/// finite SSE stream. Streamable HTTP has no session-wide GET channel in the
/// modern era, so request-scoped progress must travel on the POST response.
pub(super) async fn request_stream_response(
    call: impl Future<Output = ServerJsonRpcMessage> + Send + 'static,
    mut notifications: tokio::sync::broadcast::Receiver<ProtocolNotification>,
    target: NotificationTarget,
    era: crate::protocol::ProtocolEra,
) -> Result<Response, HttpError> {
    use axum::response::sse::{Event, KeepAlive, Sse};
    use futures::StreamExt;
    use tokio::sync::broadcast::error::RecvError;

    // The body owns the call. Dropping it also drops its cancellation guard.
    let stream = async_stream::stream! {
        tokio::pin!(call);
        let patience = tokio::time::sleep(LONG_CALL_AFTER);
        tokio::pin!(patience);
        let mut opened = false;
        let mut listening = true;
        let reply = loop {
            tokio::select! {
                biased;
                reply = &mut call => break reply,
                _ = &mut patience, if !opened => {
                    opened = true;
                    yield None;
                }
                received = notifications.recv(), if listening => match received {
                    Ok(n) if n.target() == Some(&target) => {
                        opened = true;
                        yield Some(n.to_server_jsonrpc_message());
                    }
                    Ok(_) => {}
                    Err(RecvError::Closed) => listening = false,
                    Err(RecvError::Lagged(skipped)) => tracing::warn!(skipped, "HTTP progress receiver lagged"),
                }
            }
        };
        // A final poll can publish progress and complete at once. Drain only
        // the bounded snapshot so other clients cannot delay this answer.
        for _ in 0..notifications.len().min(1024) {
            if let Ok(n) = notifications.try_recv()
                && n.target() == Some(&target) {
                yield Some(n.to_server_jsonrpc_message());
            }
        }
        yield Some(reply);
    };
    let mut stream = Box::pin(stream);
    let first = stream.next().await.flatten();
    if let Some(message) = &first
        && !matches!(message, JsonRpcMessage::Notification(_))
    {
        return json_response_for_era(message, era);
    }
    let events = futures::stream::iter(first)
        .chain(stream.filter_map(futures::future::ready))
        .map(|message| Event::default().json_data(message));
    let mut response = Sse::new(events)
        .keep_alive(KeepAlive::new().interval(LONG_CALL_KEEP_ALIVE))
        .into_response();
    mark_private(&mut response, true);
    response.headers_mut().insert(
        PROTOCOL_VERSION_HEADER,
        HeaderValue::from_static(era.version_str()),
    );
    Ok(response)
}

pub(super) fn json_response_with_session(
    session_id: &str,
    msg: &ServerJsonRpcMessage,
) -> Result<Response, HttpError> {
    let mut response = json_response_for_era(msg, crate::protocol::ProtocolEra::Legacy)?;
    response.headers_mut().insert(
        SESSION_ID_HEADER,
        HeaderValue::from_str(session_id)
            .map_err(|_| HttpError::Internal("invalid session ID".into()))?,
    );
    response.headers_mut().insert(
        PROTOCOL_VERSION_HEADER,
        HeaderValue::from_static(SUPPORTED_PROTOCOL_VERSION),
    );

    Ok(response)
}

#[cfg(test)]
mod tests {

    use super::*;

    use std::time::Duration;

    async fn pong(after: Duration) -> ServerJsonRpcMessage {
        tokio::time::sleep(after).await;
        ServerJsonRpcMessage::response(
            ServerResult::EmptyResult(EmptyObject {}),
            RequestId::Number(7),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn progress_precedes_completion_and_is_private_to_one_exchange() {
        use futures::StreamExt;
        let (tx, rx) = tokio::sync::broadcast::channel(4);
        let target = NotificationTarget::Http {
            session_id: "mine".into(),
        };
        let mine = target.clone();
        let call = async move {
            for (id, target) in [
                (
                    9,
                    NotificationTarget::Http {
                        session_id: "other".into(),
                    },
                ),
                (7, mine),
            ] {
                tx.send(ProtocolNotification::Progress {
                    target,
                    params: ProgressNotificationParam::new(
                        ProgressToken(NumberOrString::Number(id)),
                        0.5,
                    ),
                })
                .unwrap();
            }
            pong(Duration::from_secs(30)).await
        };
        let start = tokio::time::Instant::now();
        let response =
            request_stream_response(call, rx, target, crate::protocol::ProtocolEra::Modern)
                .await
                .unwrap();
        let mut body = response.into_body().into_data_stream();
        let progress = String::from_utf8(body.next().await.unwrap().unwrap().to_vec()).unwrap();
        assert!(
            progress.contains("notifications/progress") && progress.contains("Token\":7"),
            "{progress}"
        );
        assert!(start.elapsed() < Duration::from_secs(1));
        let mut replies = 0;
        while let Some(frame) = body.next().await {
            if String::from_utf8_lossy(&frame.unwrap()).contains("\"id\":7") {
                replies += 1;
            }
        }
        assert_eq!(replies, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_quick_call_is_answered_with_plain_json() {
        let resp = answer_or_keep_open(pong(Duration::from_secs(1)), LONG_CALL_AFTER)
            .await
            .unwrap();
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/json");
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_call_is_held_open_and_still_answered() {
        let resp = answer_or_keep_open(pong(Duration::from_secs(600)), LONG_CALL_AFTER)
            .await
            .unwrap();
        assert_eq!(resp.headers()[header::CONTENT_TYPE], "text/event-stream");
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        // Keep-alives while it ran, then the one answer.
        assert!(body.matches(":\n").count() >= 30, "{body}");
        assert!(
            body.contains("data: {") && body.contains("\"id\":7"),
            "{body}"
        );
    }
}
