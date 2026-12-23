//! Cross-transport parity matrix.
//!
//! Drives identical scenarios through the real HTTP and IPC downstream
//! transports and asserts identical decoded results and error codes, so a
//! change to one transport's adapter that the other does not share fails here.
//!
//! Each transport drives its own engine + mock upstream so the only variable is
//! the downstream transport. Envelopes (HTTP 200-with-error-body, IPC
//! McpResponse frame) are normalized to a transport-agnostic outcome first.

use super::test_support::*;
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParityOutcome {
    Success { text: String, is_error: bool },
    Error { code: i64 },
}

/// A `tools/call` result JSON is either a `CallToolResult` ({content, isError})
/// or a serialized `McpError`, decoded the way the proxy decodes it.
fn parity_from_result_json(payload: &serde_json::Value) -> ParityOutcome {
    match plug_core::ipc::mcp_result(payload.clone()) {
        Err(error) => ParityOutcome::Error {
            code: i64::from(error.code.0),
        },
        Ok(result) => ParityOutcome::Success {
            text: result["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            is_error: result["isError"].as_bool().unwrap_or(false),
        },
    }
}

/// Full-capability mock upstream for the cross-transport parity matrix: tools,
/// resources, resource templates, prompts, and completion, so every method
/// family has real routed content to compare across transports. Both
/// transport drivers build their engine from this identical config so the
/// only variable in a parity row is the downstream transport.
fn parity_mock_config() -> plug_core::config::ServerConfig {
    ipc_harness_mock_config_with(
        "echo",
        &[
            "--resources",
            "--resource-templates",
            "--prompts",
            "--completions",
        ],
    )
}

fn parity_mock_engine() -> Arc<Engine> {
    let mut config = plug_core::config::Config::default();
    config
        .servers
        .insert("mock".to_string(), parity_mock_config());
    Engine::new(config)
}

/// HTTP: drive a `tools/call` through the real axum router and return the raw
/// JSON-RPC response. Thin wrapper over `http_method_response` preserved for
/// the task-augmentation tests that pass a `task` field in `params`.
async fn http_tools_call_response(params: serde_json::Value) -> serde_json::Value {
    http_method_response("tools/call", params).await
}

/// HTTP: drive an arbitrary MCP method through the real axum router (tower
/// oneshot, no real port) with the given `params` value and return the raw
/// JSON-RPC response. The method-generic driver used by the parity matrix.
async fn http_method_response(method: &str, params: serde_json::Value) -> serde_json::Value {
    use tower::ServiceExt as _;

    let engine = parity_mock_engine();
    engine.start().await;
    let state = Arc::new(plug_core::http::server::HttpState::new(
        engine.tool_router().clone(),
        Arc::new(plug_core::session::SessionStore::new(1800, 100)),
        CancellationToken::new(),
    ));
    let app = plug_core::http::server::build_router(state);

    let init_body = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "parity", "version": "1.0" }
        }
    });
    let init_req = axum::http::Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(
            serde_json::to_vec(&init_body).unwrap(),
        ))
        .unwrap();
    let init_resp = app.clone().oneshot(init_req).await.unwrap();
    let session_id = init_resp
        .headers()
        .get("Mcp-Session-Id")
        .expect("session id header")
        .to_str()
        .unwrap()
        .to_string();

    let call_body = serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": method,
        "params": params
    });
    let call_req = axum::http::Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("Mcp-Session-Id", &session_id)
        .header("MCP-Protocol-Version", "2025-11-25")
        .body(axum::body::Body::from(
            serde_json::to_vec(&call_body).unwrap(),
        ))
        .unwrap();
    let call_resp = app.clone().oneshot(call_req).await.unwrap();
    let bytes = axum::body::to_bytes(call_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

    engine.shutdown().await;
    json
}

/// HTTP: drive a plain (non-task) tools/call and normalize to a ParityOutcome.
async fn parity_http(tool: &str, arguments: serde_json::Value) -> ParityOutcome {
    let json =
        http_tools_call_response(serde_json::json!({ "name": tool, "arguments": arguments })).await;
    if let Some(err) = json.get("error") {
        ParityOutcome::Error {
            code: err["code"].as_i64().unwrap_or(0),
        }
    } else {
        parity_from_result_json(&json["result"])
    }
}

/// IPC: drive tools/call through the real daemon socket loop.
async fn parity_ipc(tool: &str, arguments: serde_json::Value) -> ParityOutcome {
    // The same full-capability upstream as `parity_mock_engine`, so the only
    // variable in a parity row is the transport.
    let mut harness = IpcTestHarness::start_with_config(parity_mock_config()).await;
    let resp = harness.call_tool(tool, arguments).await;
    harness.shutdown().await;
    match resp {
        IpcResponse::McpResponse { payload } => parity_from_result_json(&payload),
        other => panic!("unexpected IPC response: {other:?}"),
    }
}

// ── Method-generic parity drivers ────────────────────────────────────────
//
// The `tools/call` drivers above stay as the characterization guard. These
// generic drivers extend the matrix to every other method family: each takes
// a JSON-RPC `method` + `params`, drives it through the real transport against
// the shared full-capability mock upstream, and normalizes to a transport-
// agnostic `MethodOutcome` (a result JSON, or an error code).

/// Normalized cross-transport outcome for any MCP method: either a result
/// object or an error code. JSON object equality ignores key order.
#[derive(Debug, Clone, PartialEq)]
enum MethodOutcome {
    Result(serde_json::Value),
    Error { code: i64 },
}

/// Normalize a bare result payload, which IPC uses for both a result and
/// a serialized `McpError`, the way the proxy decodes it.
fn method_outcome_from_payload(payload: &serde_json::Value) -> MethodOutcome {
    match plug_core::ipc::mcp_result(payload.clone()) {
        Ok(result) => MethodOutcome::Result(result),
        Err(error) => MethodOutcome::Error {
            code: i64::from(error.code.0),
        },
    }
}

/// HTTP: drive an arbitrary method through the real axum router and normalize.
async fn parity_http_call(method: &str, params: serde_json::Value) -> MethodOutcome {
    let json = http_method_response(method, params).await;
    if let Some(err) = json.get("error") {
        MethodOutcome::Error {
            code: err["code"].as_i64().unwrap_or(0),
        }
    } else {
        MethodOutcome::Result(json["result"].clone())
    }
}

/// IPC: drive an arbitrary method through the real daemon socket loop.
async fn parity_ipc_call(method: &str, params: serde_json::Value) -> MethodOutcome {
    let mut harness = IpcTestHarness::start_with_config(parity_mock_config()).await;
    let resp = harness.call(method, params).await;
    harness.shutdown().await;
    match resp {
        IpcResponse::McpResponse { payload } => method_outcome_from_payload(&payload),
        other => panic!("unexpected IPC response: {other:?}"),
    }
}

/// Drive `method`+`params` through both transports and assert the normalized
/// outcomes are identical, returning the agreed outcome for any further
/// method-specific assertions. The core parity gate for a method.
async fn assert_parity(method: &str, params: serde_json::Value) -> MethodOutcome {
    let http = parity_http_call(method, params.clone()).await;
    let ipc = parity_ipc_call(method, params.clone()).await;
    assert_eq!(http, ipc, "{method}: http vs ipc divergence");
    http
}

#[tokio::test]
async fn parity_tools_call_success_matches_across_transports() {
    let args = serde_json::json!({ "input": "parity" });
    let http = parity_http("Mock__echo", args.clone()).await;
    let ipc = parity_ipc("Mock__echo", args.clone()).await;

    assert_eq!(http, ipc, "http vs ipc success divergence");
    // And it must actually be the echo success, not a coincidental match.
    match &http {
        ParityOutcome::Success { text, is_error } => {
            assert!(!is_error, "echo should not be an error result");
            assert!(
                text.contains("Called echo with") && text.contains("parity"),
                "unexpected echo text: {text}"
            );
        }
        other => panic!("expected success, got {other:?}"),
    }
}

#[tokio::test]
async fn parity_tools_call_unknown_tool_matches_across_transports() {
    let args = serde_json::json!({});
    let http = parity_http("Mock__missing", args.clone()).await;
    let ipc = parity_ipc("Mock__missing", args.clone()).await;

    // ToolNotFound -> METHOD_NOT_FOUND (-32601) on both.
    assert_eq!(http, ParityOutcome::Error { code: -32601 }, "http");
    assert_eq!(ipc, ParityOutcome::Error { code: -32601 }, "ipc");
}

/// An empty tool name is just another unknown tool.
#[tokio::test]
async fn parity_tools_call_empty_name_matches_across_transports() {
    let args = serde_json::json!({});
    let http = parity_http("", args.clone()).await;
    let ipc = parity_ipc("", args.clone()).await;

    assert_eq!(http, ParityOutcome::Error { code: -32601 }, "http");
    assert_eq!(ipc, ParityOutcome::Error { code: -32601 }, "ipc");
}

/// A legacy task-augmented call to a tool creates a plug-side passthrough
/// task on both transports.
#[tokio::test]
async fn parity_task_augmented_call_creates_a_task_on_http_and_ipc() {
    // HTTP: the direct path also creates a plug-side passthrough task.
    let http_json = http_tools_call_response(serde_json::json!({
        "name": "Mock__echo",
        "arguments": {},
        "task": {}
    }))
    .await;
    // A CreateTaskResult is carried under result.task with a taskId.
    assert!(
        http_json["result"].get("task").is_some(),
        "http task-augmented call should create a task, got {http_json}"
    );

    // IPC: the direct path creates a plug-side passthrough task.
    let mut harness = IpcTestHarness::start("echo").await;
    let ipc_resp = harness
        .call_tool_params(serde_json::json!({
            "name": "Mock__echo",
            "arguments": {},
            "task": {}
        }))
        .await;
    harness.shutdown().await;
    let IpcResponse::McpResponse { payload } = ipc_resp else {
        panic!("expected IPC McpResponse, got {ipc_resp:?}");
    };
    // CreateTaskResult carries a `task` object with a taskId.
    assert!(
        payload.get("task").is_some(),
        "ipc task-augmented call should create a task, got {payload}"
    );
}

// ── Method-family parity rows ────────────────────────────────────────────
//
// Each row drives one method through HTTP and IPC against the shared
// full-capability mock and asserts the decoded results agree, plus a light
// content check so a coincidental error on both can't pass as success.
// Routed names use the "Mock" server prefix (server "mock" -> "Mock__name").
// The fixtures fit in one page (PAGE_SIZE = 500), so list results carry no
// cursor; first-page parity still asserts nextCursor agreement.

/// Collect `name`-field values from a result array at `key`.
fn result_names(json: &serde_json::Value, key: &str) -> Vec<String> {
    json[key]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// A downstream client's `ping` is answered by RMCP inside `plug connect`
/// and reaches the daemon only from a raw IPC speaker or the `plug/legacy/`
/// escape hatch; it still answers like HTTP.
#[tokio::test]
async fn parity_ping_matches_across_transports() {
    match assert_parity("ping", serde_json::json!({})).await {
        MethodOutcome::Result(json) => {
            assert!(
                json.as_object().is_some_and(|obj| obj.is_empty()),
                "ping must return an empty result, got {json}"
            );
        }
        other => panic!("expected empty ping result, got {other:?}"),
    }
}

#[tokio::test]
async fn parity_tools_list_matches_across_transports() {
    match assert_parity("tools/list", serde_json::json!({})).await {
        MethodOutcome::Result(json) => {
            let names = result_names(&json, "tools");
            assert!(
                names.iter().any(|n| n == "Mock__echo"),
                "expected Mock__echo in tools/list, got {names:?}"
            );
            assert!(
                json.get("nextCursor").is_none() || json["nextCursor"].is_null(),
                "single-page fixture should carry no cursor: {json}"
            );
        }
        other => panic!("expected tools/list result, got {other:?}"),
    }
}

#[tokio::test]
async fn parity_resources_list_matches_across_transports() {
    match assert_parity("resources/list", serde_json::json!({})).await {
        MethodOutcome::Result(json) => {
            let names = result_names(&json, "resources");
            assert!(
                names.iter().any(|n| n == "Mock__mock-resource.txt"),
                "expected routed mock resource, got {names:?}"
            );
        }
        other => panic!("expected resources/list result, got {other:?}"),
    }
}

#[tokio::test]
async fn parity_resource_templates_list_matches_across_transports() {
    match assert_parity("resources/templates/list", serde_json::json!({})).await {
        MethodOutcome::Result(json) => {
            let names = result_names(&json, "resourceTemplates");
            assert!(
                names.iter().any(|n| n == "Mock__mock_template"),
                "expected routed mock template, got {names:?}"
            );
        }
        other => panic!("expected templates result, got {other:?}"),
    }
}

#[tokio::test]
async fn parity_resources_read_matches_across_transports() {
    let params = serde_json::json!({ "uri": "file:///tmp/mock-resource.txt" });
    match assert_parity("resources/read", params).await {
        MethodOutcome::Result(json) => {
            let text = json["contents"][0]["text"].as_str().unwrap_or_default();
            assert!(
                text.contains("mock resource contents"),
                "unexpected resource contents: {json}"
            );
        }
        other => panic!("expected resources/read result, got {other:?}"),
    }
}

#[tokio::test]
async fn parity_resources_read_unknown_uri_matches_across_transports() {
    // Unknown URI is rejected by the shared router before any upstream call,
    // so both transports must surface the identical error code.
    let params = serde_json::json!({ "uri": "file:///does/not/exist" });
    // assert_parity already proves the transports agree on the code;
    // pin the absolute value too (InvalidRequest -> -32600) so a uniform
    // drift to a different-but-equal code can't pass silently.
    match assert_parity("resources/read", params).await {
        MethodOutcome::Error { code } => assert_eq!(code, -32600, "unknown-uri error code"),
        other => panic!("expected resources/read error, got {other:?}"),
    }
}

#[tokio::test]
async fn parity_prompts_list_matches_across_transports() {
    match assert_parity("prompts/list", serde_json::json!({})).await {
        MethodOutcome::Result(json) => {
            let names = result_names(&json, "prompts");
            assert!(
                names.iter().any(|n| n == "Mock__mock_prompt"),
                "expected routed mock prompt, got {names:?}"
            );
        }
        other => panic!("expected prompts/list result, got {other:?}"),
    }
}

#[tokio::test]
async fn parity_prompts_get_matches_across_transports() {
    let params = serde_json::json!({ "name": "Mock__mock_prompt" });
    match assert_parity("prompts/get", params).await {
        MethodOutcome::Result(json) => {
            let text = json["messages"][0]["content"]["text"]
                .as_str()
                .unwrap_or_default();
            assert!(
                text.contains("mock prompt body"),
                "unexpected prompt body: {json}"
            );
        }
        other => panic!("expected prompts/get result, got {other:?}"),
    }
}

#[tokio::test]
async fn parity_prompts_get_unknown_matches_across_transports() {
    let params = serde_json::json!({ "name": "Mock__nonexistent" });
    // Pin the absolute code (InvalidRequest -> -32600) in addition to the
    // cross-transport agreement assert_parity enforces.
    match assert_parity("prompts/get", params).await {
        MethodOutcome::Error { code } => assert_eq!(code, -32600, "unknown-prompt error code"),
        other => panic!("expected prompts/get error, got {other:?}"),
    }
}

#[tokio::test]
async fn parity_completion_complete_matches_across_transports() {
    let params = serde_json::json!({
        "ref": { "type": "ref/prompt", "name": "Mock__mock_prompt" },
        "argument": { "name": "topic", "value": "mo" }
    });
    match assert_parity("completion/complete", params).await {
        MethodOutcome::Result(json) => {
            let values = json["completion"]["values"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            assert!(
                values.iter().any(|v| v == "mock_completion"),
                "unexpected completion values: {json}"
            );
        }
        other => panic!("expected completion result, got {other:?}"),
    }
}

// ── Subscribe/unsubscribe lifecycle parity ───────────────────────────────
//
// Each call is a fresh session, so the unsubscribe row also exercises the
// idempotent (not-currently-subscribed) path.

fn assert_empty_ok(outcome: MethodOutcome, label: &str) {
    match outcome {
        MethodOutcome::Result(json) => assert!(
            json.as_object().is_some_and(|o| o.is_empty()),
            "{label} should be empty-ok ({{}}), got {json}"
        ),
        other => panic!("{label} expected empty-ok, got {other:?}"),
    }
}

#[tokio::test]
async fn parity_resources_subscribe_matches_across_transports() {
    let params = serde_json::json!({ "uri": "file:///tmp/mock-resource.txt" });
    let outcome = assert_parity("resources/subscribe", params).await;
    assert_empty_ok(outcome, "subscribe");
}

#[tokio::test]
async fn parity_resources_unsubscribe_matches_across_transports() {
    let params = serde_json::json!({ "uri": "file:///tmp/mock-resource.txt" });
    let outcome = assert_parity("resources/unsubscribe", params).await;
    assert_empty_ok(outcome, "unsubscribe");
}
