//! What `/mcp` answers, status, headers and body, pinned in
//! `testdata/http/answers.txt`: every way a request can declare its protocol
//! version, every refusal, and each shape of a successful answer.
//!
//! A change to the wire fails this test. When the change is meant, run it
//! with `PLUG_REGENERATE_GOLDENS=1` to rewrite the file.

use super::test_support::*;
use axum::body::Body;
use http::Request as HttpRequest;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;
use tower::ServiceExt;

const MODERN: &str = crate::protocol::MODERN_PROTOCOL_VERSION;

/// Status, the headers that matter, and the body up to any result, on one
/// line. A stream shows its headers only.
async fn shown(response: Response) -> String {
    let mut line = response.status().as_u16().to_string();
    let mut streams = false;
    for name in [
        "content-type",
        "cache-control",
        "x-content-type-options",
        "x-accel-buffering",
        "mcp-protocol-version",
        "mcp-session-id",
        "www-authenticate",
    ] {
        if let Some(value) = response.headers().get(name) {
            let value = value.to_str().unwrap();
            streams |= value == "text/event-stream";
            let value = if name == "mcp-session-id" {
                "<session>"
            } else {
                value
            };
            write!(line, " | {name}: {value}").unwrap();
        }
    }
    if !streams {
        let body = axum::body::to_bytes(response.into_body(), 100_000);
        let body = body.await.unwrap();
        let body = String::from_utf8_lossy(&body);
        let body = body.split_inclusive(r#""result":"#).next().unwrap_or("");
        write!(line, " | {body}").unwrap();
    }
    line
}

fn request(method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> HttpRequest<Body> {
    let mut request = HttpRequest::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1");
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(Body::from(body.to_string())).unwrap()
}

/// Every combination of what a request can say about its version, grouped by
/// the answer it gets.
async fn version_answers() -> BTreeMap<String, Vec<String>> {
    let versions = [
        ("none", None),
        ("legacy", Some(SUPPORTED_PROTOCOL_VERSION)),
        ("modern", Some(MODERN)),
        ("other", Some("2099-01-01")),
    ];
    let mut answers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for enabled in [false, true] {
        let state = test_state();
        state.router.set_modern_downstream_enabled(enabled);
        let session = open_for_tests(&state.sessions, None);
        let app = build_router(state);
        for (header_name, header_version) in versions {
            for (meta_name, meta_version) in versions {
                for (method, id, asked) in [
                    ("ping", Some(1), None),
                    ("server/discover", Some(1), None),
                    ("notifications/cancelled", None, None),
                    ("initialize", Some(1), Some(SUPPORTED_PROTOCOL_VERSION)),
                    ("initialize", Some(1), Some(MODERN)),
                ] {
                    let mut body = json!({"jsonrpc": "2.0", "method": method, "params": {}});
                    if let Some(id) = id {
                        body["id"] = json!(id);
                    }
                    if let Some(version) = asked {
                        body["params"] = json!({
                            "protocolVersion": version,
                            "capabilities": {},
                            "clientInfo": {"name": "x", "version": "1"},
                        });
                    }
                    if let Some(version) = meta_version {
                        body["params"]["_meta"] = json!({
                            "io.modelcontextprotocol/protocolVersion": version,
                            "io.modelcontextprotocol/clientCapabilities": {},
                        });
                    }
                    let mut headers =
                        vec![("content-type", "application/json"), ("mcp-method", method)];
                    if let Some(version) = header_version {
                        headers.push(("mcp-protocol-version", version));
                    }
                    if header_version != Some(MODERN) {
                        headers.push(("mcp-session-id", &session));
                    }
                    let request = request("POST", "/mcp", &headers, &body.to_string());
                    let answer = shown(app.clone().oneshot(request).await.unwrap()).await;
                    let modern = if enabled { "on" } else { "off" };
                    answers.entry(answer).or_default().push(format!(
                        "modern {modern}, header {header_name}, metadata {meta_name}, {method}{}",
                        asked
                            .map(|version| format!(" {version}"))
                            .unwrap_or_default()
                    ));
                }
            }
        }
    }
    answers
}

/// One row per refusal and per shape of answer.
async fn answers() -> Vec<(&'static str, String)> {
    let state = test_state();
    state.router.set_modern_downstream_enabled(true);
    let session = open_for_tests(&state.sessions, None);
    let foreign = open_for_tests(&state.sessions, Some("another-client"));
    let open = build_router(state);
    let bearer = build_router(test_state_with_auth("secret"));
    let manager = isolated_oauth_manager(vec!["tools:read".to_string()]);
    let oauth = build_router(oauth_test_state_with_manager(manager));

    let json_type = ("content-type", "application/json");
    let own = ("mcp-session-id", session.as_str());
    let theirs = ("mcp-session-id", foreign.as_str());
    let modern = ("mcp-protocol-version", MODERN);
    let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let meta = format!(
        r#""_meta":{{"io.modelcontextprotocol/protocolVersion":"{MODERN}","io.modelcontextprotocol/clientCapabilities":{{}}}}"#
    );
    let modern_ping =
        format!(r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{{meta}}}}}"#);
    let call = |params: &str| {
        format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{{"name":"missing"{params}}}}}"#
        )
    };
    let listen = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"subscriptions/listen","params":{{"notifications":{{}},{meta}}}}}"#
    );
    let initialize = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"x","version":"1"}}}"#;
    let unknown = ("mcp-session-id", "00000000-0000-4000-8000-000000000000x");
    let events = ("accept", "application/json, text/event-stream");

    let mut rows = Vec::new();
    let mut row = async |name, app: &Router, method, path, headers: &[(&str, &str)], body: &str| {
        let request = request(method, path, headers, body);
        rows.push((
            name,
            shown(app.clone().oneshot(request).await.unwrap()).await,
        ));
    };
    row("no bearer", &bearer, "POST", "/mcp", &[json_type], ping).await;
    row("no token", &oauth, "POST", "/mcp", &[json_type], ping).await;
    row(
        "no token, one server",
        &oauth,
        "POST",
        "/mcp/mail",
        &[json_type],
        ping,
    )
    .await;
    row(
        "foreign page",
        &open,
        "POST",
        "/mcp",
        &[json_type, ("origin", "https://a.example")],
        ping,
    )
    .await;
    row("not JSON", &open, "POST", "/mcp", &[own], ping).await;
    row(
        "foreign session",
        &open,
        "POST",
        "/mcp",
        &[json_type, theirs],
        ping,
    )
    .await;
    row("foreign session, GET", &open, "GET", "/mcp", &[theirs], "").await;
    row(
        "foreign session, DELETE",
        &open,
        "DELETE",
        "/mcp",
        &[theirs],
        "",
    )
    .await;
    row(
        "foreign session, not JSON",
        &open,
        "POST",
        "/mcp",
        &[theirs],
        ping,
    )
    .await;
    row(
        "repeated session header",
        &open,
        "POST",
        "/mcp",
        &[json_type, own, own],
        ping,
    )
    .await;
    row(
        "malformed JSON",
        &open,
        "POST",
        "/mcp",
        &[json_type, own],
        "{",
    )
    .await;
    row(
        "not JSON-RPC",
        &open,
        "POST",
        "/mcp",
        &[json_type, own],
        "[]",
    )
    .await;
    row("no session", &open, "POST", "/mcp", &[json_type], ping).await;
    row(
        "unknown session",
        &open,
        "POST",
        "/mcp",
        &[json_type, unknown],
        ping,
    )
    .await;
    row(
        "session at another address",
        &open,
        "POST",
        "/mcp/mail",
        &[json_type, own],
        ping,
    )
    .await;
    row(
        "an error from the client",
        &open,
        "POST",
        "/mcp",
        &[json_type, own],
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":1,"message":"x"}}"#,
    )
    .await;
    row(
        "a notification",
        &open,
        "POST",
        "/mcp",
        &[json_type, own],
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    )
    .await;
    row(
        "method header disagrees",
        &open,
        "POST",
        "/mcp",
        &[json_type, own, ("mcp-method", "tools/list")],
        ping,
    )
    .await;
    row(
        "modern, method header missing",
        &open,
        "POST",
        "/mcp",
        &[json_type, modern],
        &modern_ping,
    )
    .await;
    row(
        "modern, with a session",
        &open,
        "POST",
        "/mcp",
        &[json_type, modern, own],
        &modern_ping,
    )
    .await;
    row(
        "modern, unsupported notification",
        &open,
        "POST",
        "/mcp",
        &[
            json_type,
            modern,
            ("mcp-method", "notifications/initialized"),
        ],
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    )
    .await;
    row(
        "modern, a response",
        &open,
        "POST",
        "/mcp",
        &[json_type, modern],
        r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
    )
    .await;
    row("GET without event-stream", &open, "GET", "/mcp", &[own], "").await;
    row("GET stream", &open, "GET", "/mcp", &[own, events], "").await;
    row("GET without a session", &open, "GET", "/mcp", &[events], "").await;
    row("ping", &open, "POST", "/mcp", &[json_type, own], ping).await;
    row(
        "initialize",
        &open,
        "POST",
        "/mcp",
        &[json_type],
        initialize,
    )
    .await;
    row(
        "a call that fails",
        &open,
        "POST",
        "/mcp",
        &[json_type, own],
        &call(""),
    )
    .await;
    row(
        "a call that may stream",
        &open,
        "POST",
        "/mcp",
        &[json_type, own, events],
        &call(r#","_meta":{"progressToken":1}"#),
    )
    .await;
    row(
        "modern call that fails",
        &open,
        "POST",
        "/mcp",
        &[
            json_type,
            modern,
            ("mcp-method", "tools/call"),
            ("mcp-name", "missing"),
        ],
        &call(&format!(",{meta}")),
    )
    .await;
    row(
        "modern listener",
        &open,
        "POST",
        "/mcp",
        &[json_type, modern, ("mcp-method", "subscriptions/listen")],
        &listen,
    )
    .await;
    row("DELETE", &open, "DELETE", "/mcp", &[own], "").await;
    row("DELETE again", &open, "DELETE", "/mcp", &[own], "").await;

    for (name, error) in [
        ("too many sessions", HttpError::TooManySessions),
        ("an internal error", HttpError::Internal("a secret".into())),
        (
            "an event scope is missing",
            HttpError::InsufficientScopeWithMetadata {
                metadata_url: "https://plug.example.com/m".into(),
                scope: "events:read".into(),
            },
        ),
    ] {
        rows.push((name, shown(error.into_response()).await));
    }

    // Streams, by the function that opens each.
    let pong = || async {
        tokio::time::sleep(Duration::from_secs(60)).await;
        ServerJsonRpcMessage::response(ServerResult::empty(()), RequestId::Number(1))
    };
    let held = answer_or_keep_open(pong(), Duration::ZERO).await.unwrap();
    rows.push(("a long call", shown(held).await));
    for (name, era) in [
        (
            "a long call with progress",
            crate::protocol::ProtocolEra::Legacy,
        ),
        ("a long modern call", crate::protocol::ProtocolEra::Modern),
    ] {
        let target = NotificationTarget::Http {
            session_id: Arc::from("s"),
        };
        let (progress, received) = tokio::sync::broadcast::channel(4);
        progress
            .send(ProtocolNotification::Progress {
                target: target.clone(),
                params: ProgressNotificationParam::new(
                    ProgressToken(NumberOrString::Number(1)),
                    1.0,
                ),
            })
            .unwrap();
        let response = request_stream_response(pong(), received, target, era).await;
        rows.push((name, shown(response.unwrap()).await));
    }
    rows
}

#[tokio::test]
async fn every_answer_is_the_one_on_file() {
    let mut actual = String::new();
    for (name, answer) in answers().await {
        writeln!(actual, "{name}\n    {answer}").unwrap();
    }
    for (answer, requests) in version_answers().await {
        writeln!(actual, "\n{answer}").unwrap();
        for request in requests {
            writeln!(actual, "    {request}").unwrap();
        }
    }
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../testdata/http/answers.txt");
    if std::env::var_os("PLUG_REGENERATE_GOLDENS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &actual).unwrap();
    }
    let expected = std::fs::read_to_string(&path).expect("testdata/http/answers.txt");
    assert_eq!(actual, expected);
}
