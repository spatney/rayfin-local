//! Fabric IQ through the same authenticated route a Rayfin app uses.

mod common;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing,
};
use common::*;
use rl_connectors::{ConnectorDef, ConnectorsConfig, router};
use serde_json::{Value, json};
use tokio::process::Command;

const PATH: &str = "/connector-invoke/assistant";
const VARIANTS: &str = "Fabric.Routing.M365.V1,Fabric.DisableMsitRedirect";

fn assistant() -> ConnectorDef {
    ConnectorDef {
        name: "assistant".into(),
        kind: "fabriciqmcp".into(),
        version: Some("1".into()),
        auth_type: Some("delegated".into()),
        operations: vec!["executeQuery".into()],
        ..ConnectorDef::default()
    }
}

fn local(endpoint: &str, def: ConnectorDef, tokens: Arc<FakeTokens>) -> Router {
    router(
        ConnectorsConfig {
            connectors: vec![def],
            fabric_iq_endpoint: endpoint.into(),
            ..ConnectorsConfig::default()
        },
        Arc::new(FakeCallers),
        tokens,
    )
}

fn call() -> Value {
    execute_query(json!({
        "protocolVersion": "2026-07-28",
        "headers": {
            "X-Variants": VARIANTS,
            "X-Microsoft-AI-ConversationId": "480ae764-3026-4b60-98aa-a248767de344"
        },
        "message": {
            "jsonrpc": "2.0", "id": 0, "method": "tools/call",
            "params": {
                "name": "AskPowerBI", "arguments": { "query": "Total sales?" },
                "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" }
            }
        }
    }))
}

#[tokio::test]
async fn invalid_requests_do_not_use_the_developers_identity() {
    let tokens = FakeTokens::with_token(DEV_TOKEN);
    let url = closed_origin().await;
    let app = local(&url, assistant(), tokens.clone());
    for session in [None, Some("invalid")] {
        assert_eq!(post(&app, PATH, session, call()).await.0, 401);
    }
    assert_eq!(
        post(&app, "/connectors/assistant/graphql", Some(SESSION), call())
            .await
            .0,
        404
    );
    for (path, bad) in [
        ("/operation", json!("all")),
        ("/input/protocolVersion", json!("2025-11-25")),
        ("/input/message/method", json!("tasks/result")),
        ("/input/message/id", Value::Null),
        ("/input/headers/X-Variants", json!("other")),
        (
            "/input/headers/X-Microsoft-AI-ConversationId",
            json!("not-an-id"),
        ),
    ] {
        let mut body = call();
        *body.pointer_mut(path).unwrap() = bad;
        assert_eq!(post(&app, PATH, Some(SESSION), body).await.0, 400, "{path}");
    }
    for name in ["Authorization", "Host", "Mcp-Name", "x-variants"] {
        let mut body = call();
        body["input"]["headers"][name] = json!(VARIANTS);
        assert_eq!(post(&app, PATH, Some(SESSION), body).await.0, 400, "{name}");
    }
    for ops in [vec![], vec!["all".to_owned()]] {
        let app = local(
            &url,
            ConnectorDef {
                operations: ops,
                ..assistant()
            },
            tokens.clone(),
        );
        assert_eq!(post(&app, PATH, Some(SESSION), call()).await.0, 400);
    }
    let mut custom = assistant();
    custom
        .config
        .insert("endpoint".into(), json!("https://example.test"));
    for def in [
        custom,
        ConnectorDef {
            auth_type: Some("application".into()),
            ..assistant()
        },
    ] {
        let app = local(&url, def, tokens.clone());
        assert_eq!(post(&app, PATH, Some(SESSION), call()).await.0, 500);
    }
    assert!(tokens.scopes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn upstream_refusals_are_inner_statuses_and_never_replayed() {
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::TOO_MANY_REQUESTS,
    ] {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let record = calls.clone();
        let upstream = serve(Router::new().fallback(
            move |headers: HeaderMap, Json(body): Json<Value>| {
                record.lock().unwrap().push((headers, body));
                async move {
                    (
                        status,
                        [
                            (header::RETRY_AFTER, "8"),
                            (header::LOCATION, "/other"),
                            (header::SET_COOKIE, "private"),
                        ],
                        "Not available",
                    )
                }
            },
        ))
        .await;
        let tokens = FakeTokens::with_another(DEV_TOKEN, Ok("second"));
        let app = local(&upstream, assistant(), tokens.clone());
        let (outer, headers, body) = post(&app, PATH, Some(SESSION), call()).await;
        assert_eq!(outer, 200);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        let reply = json_body(&body);
        assert_eq!(reply["status"], status.as_u16());
        assert_eq!(reply["headers"]["retry-after"], "8");
        assert!(reply["headers"].get("set-cookie").is_none());
        assert_eq!(reply["message"], "Not available");
        assert_eq!(
            *tokens.scopes.lock().unwrap(),
            ["https://api.fabric.microsoft.com/.default"]
        );
        assert!(tokens.refused.lock().unwrap().is_empty());
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let (headers, body) = &calls[0];
        assert_eq!(body, &call()["input"]["message"]);
        assert_eq!(headers[header::AUTHORIZATION], "Bearer dev-token");
        assert_eq!(headers["mcp-method"], "tools/call");
        assert_eq!(headers["mcp-name"], "AskPowerBI");
        assert_eq!(headers["mcp-protocol-version"], "2026-07-28");
        assert_eq!(headers["x-variants"], VARIANTS);
        assert!(!headers.contains_key("x-publishable-key"));
    }
}

#[tokio::test]
async fn malformed_or_oversized_replies_are_not_truncated_into_answers() {
    for bytes in [
        vec![0xff],
        vec![b'x'; 5 * 1024 * 1024 + 1],
        vec![b'"'; 3 * 1024 * 1024],
    ] {
        let endpoint = serve(Router::new().fallback(move || {
            let bytes = bytes.clone();
            async move { bytes }
        }))
        .await;
        let app = local(&endpoint, assistant(), FakeTokens::with_token(DEV_TOKEN));
        let (status, _, body) = post(&app, PATH, Some(SESSION), call()).await;
        assert_eq!(status, 502);
        assert!(body.len() < 1024);
    }
}

async fn respond(Json(message): Json<Value>) -> Response {
    let params = &message["params"];
    let result = match message["method"].as_str().unwrap() {
        "server/discover" => json!({
            "supportedVersions": ["2026-07-28"],
            "capabilities": { "tools": {}, "extensions": { "io.modelcontextprotocol/tasks": {} } }
        }),
        "tools/list" => {
            json!({ "tools": [{ "name": "AskPowerBI", "inputSchema": { "type": "object" } }] })
        }
        "tools/call" => {
            let args = &params["arguments"];
            assert_eq!(params["name"], "AskPowerBI");
            assert_eq!(args["artifactId"], "11111111-1111-1111-1111-111111111111");
            match args["query"].as_str().unwrap() {
                "By region?" => {
                    let history: Value =
                        serde_json::from_str(args["context"].as_str().unwrap()).unwrap();
                    assert_eq!(history[1]["content"]["structuredContent"]["sales"], 42);
                    json!({ "content": [{ "type": "text", "text": "West: 42" }] })
                }
                "Sales?" | "Cancel?" => json!({
                    "resultType": "task", "status": "working", "pollIntervalMs": 1000,
                    "taskId": if args["query"] == "Sales?" { "first" } else { "second" }
                }),
                _ => panic!("unexpected question"),
            }
        }
        "tasks/get" => {
            assert_eq!(params["taskId"], "first");
            json!({ "taskId": "first", "status": "completed", "result": {
                "content": [{ "type": "text", "text": "Sales: 42" }], "structuredContent": { "sales": 42 }
            } })
        }
        "tasks/cancel" => {
            assert_eq!(params["taskId"], "second");
            json!({ "taskId": "second", "status": "cancelled" })
        }
        _ => panic!("unexpected MCP request"),
    };
    let mut reply = json!({
        "jsonrpc": "2.0", "id": message["id"],
        "result": { "resultType": "complete", "ttlMs": 0, "cacheScope": "private" }
    });
    reply["result"]
        .as_object_mut()
        .unwrap()
        .extend(result.as_object().unwrap().clone());
    if message["method"] == "tasks/get" {
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("event: message\ndata: {reply}\n\n"),
        )
            .into_response()
    } else {
        Json(reply).into_response()
    }
}

async fn run_sdk(api: &str, discovery_only: bool) -> bool {
    let fixture = std::env::var_os("RAYFIN_FABRIC_IQ_SDK")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/apps/sdk-v2-1")
        });
    if !fixture
        .join("node_modules/@microsoft/rayfin-connector-fabric-iq-mcp/package.json")
        .is_file()
        || Command::new("node")
            .arg("--version")
            .output()
            .await
            .is_err()
    {
        eprintln!("skipped: install Node and run npm ci in tests/fixtures/apps/sdk-v2-1");
        return false;
    }
    let output = Command::new("node")
        .current_dir(fixture)
        .args([
            "--input-type=module",
            "--eval",
            include_str!("sdk/fabric-iq.mjs"),
        ])
        .env(
            "RL_SDK_TEST",
            json!({
                "api": api, "session": SESSION, "discoveryOnly": discovery_only
            })
            .to_string(),
        )
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

#[tokio::test]
async fn sdk_discovers_asks_follows_up_and_cancels() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let record = calls.clone();
    let endpoint = serve(Router::new().route(
        "/mcp",
        routing::post(move |headers: HeaderMap, body: Json<Value>| {
            record.lock().unwrap().push((
                headers["x-microsoft-ai-conversationid"].clone(),
                body["method"].clone(),
            ));
            respond(body)
        }),
    ))
    .await;
    let api = serve(local(
        &format!("{endpoint}/mcp"),
        assistant(),
        FakeTokens::with_token(DEV_TOKEN),
    ))
    .await;
    if !run_sdk(&api, false).await {
        return;
    }
    let calls = calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .all(|(conversation, _)| *conversation == calls[0].0)
    );
    assert_eq!(
        calls
            .iter()
            .map(|(_, method)| method.as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "server/discover",
            "tools/list",
            "tools/call",
            "tasks/get",
            "tools/call",
            "tools/call",
            "tasks/cancel"
        ]
    );
}

#[tokio::test]
#[ignore = "checks Fabric IQ tool availability with the Azure CLI sign-in; no data is queried"]
async fn real_fabric_iq_discovery() {
    let config = ConnectorsConfig {
        connectors: vec![assistant()],
        ..ConnectorsConfig::default()
    };
    let api = serve(router(config, Arc::new(FakeCallers), Arc::new(AzCli))).await;
    assert!(run_sdk(&api, true).await, "Install the SDK fixture first.");
}
