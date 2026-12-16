//! The SDK owns MCP discovery, conversations, polling and cancellation. Each `executeQuery`
//! carries one HTTP exchange, including the upstream status even when Fabric IQ refuses it.

use std::time::Duration;

use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use rl_tokens::TokenSource;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{ConnectorDef, invoke::service_error};

const PROTOCOL: &str = "2026-07-28";
// The app SDK's toolset includes AskPowerBI. The default public MCP toolset does not.
const VARIANTS: &str = "Fabric.Routing.M365.V1,Fabric.DisableMsitRedirect";
const CONVERSATION: &str = "x-microsoft-ai-conversationid";
const MAX_OUTPUT: usize = 5 * 1024 * 1024;

pub(crate) fn validate_connector(def: &ConnectorDef) -> Result<(), &'static str> {
    if def
        .auth_type
        .as_deref()
        .is_some_and(|auth| auth != "delegated")
    {
        return Err("Fabric IQ requires `auth.type: delegated` in rayfin/rayfin.yml.");
    }
    if !def.config.is_empty() || def.version.as_deref().is_some_and(|v| v != "1") {
        return Err(
            "Use `version: '1'` and `config: {}` for Fabric IQ in rayfin/rayfin.yml. \
                    Pass the Power BI item ID to `ask()` instead.",
        );
    }
    Ok(())
}

pub(crate) struct FabricIq {
    client: reqwest::Client,
    endpoint: String,
    scope: String,
}

impl FabricIq {
    pub(crate) fn new(endpoint: String, scope: String) -> Result<Self, &'static str> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("rayfin-local/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(300))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| "Couldn't create the Fabric IQ HTTP client. Restart rayfin-local.")?;
        Ok(Self {
            client,
            endpoint,
            scope,
        })
    }

    pub(crate) async fn execute(&self, tokens: &dyn TokenSource, input: &Value) -> Response {
        let headers = match request_headers(input) {
            Ok(headers) => headers,
            Err(message) => {
                return service_error(StatusCode::BAD_REQUEST, "INVALID_INPUT", message.to_owned());
            }
        };
        let Ok(token) = tokens.token(&self.scope).await else {
            return service_error(
                StatusCode::UNAUTHORIZED,
                "FABRIC_SIGN_IN_REQUIRED",
                "Couldn't sign in to Fabric IQ. Run `az login` with your work or school account and reconnect.".to_owned(),
            );
        };
        let result = self
            .client
            .post(&self.endpoint)
            .bearer_auth(&token.token)
            .headers(headers)
            .json(&input["message"])
            .send()
            .await;
        match result {
            Ok(response) => envelope(response).await,
            Err(error) => network_error(&error),
        }
    }
}

fn within_depth(value: &Value, remaining: usize) -> bool {
    remaining > 0
        && match value {
            Value::Object(map) => map.values().all(|v| within_depth(v, remaining - 1)),
            Value::Array(items) => items.iter().all(|v| within_depth(v, remaining - 1)),
            _ => true,
        }
}

fn request_headers(input: &Value) -> Result<HeaderMap, &'static str> {
    let message = &input["message"];
    let params = &message["params"];
    if input["protocolVersion"] != PROTOCOL
        || params["_meta"]["io.modelcontextprotocol/protocolVersion"] != PROTOCOL
    {
        return Err("Use the Rayfin Fabric IQ connector with MCP protocol 2026-07-28.");
    }
    if message["jsonrpc"] != "2.0"
        || !(message["id"].is_string() || message["id"].is_number())
        || !within_depth(input, 64)
    {
        return Err("Expected one JSON-RPC 2.0 request with an ID and at most 64 levels of JSON.");
    }

    // Only SDK routing and correlation metadata cross from the app. The host owns the
    // destination and authentication; MCP transport headers mirror the JSON-RPC body.
    let public = input["headers"]
        .as_object()
        .ok_or("Expected Fabric IQ request headers.")?;
    let mut headers = HeaderMap::new();
    for (name, value) in public {
        let value = value
            .as_str()
            .ok_or("Expected a string-valued Fabric IQ header.")?;
        let key = if name.eq_ignore_ascii_case("x-variants") && value == VARIANTS {
            "x-variants"
        } else if name.eq_ignore_ascii_case(CONVERSATION)
            && Uuid::try_parse(value).is_ok_and(|uuid| !uuid.is_nil())
        {
            CONVERSATION
        } else {
            return Err("Use the Fabric IQ SDK's routing and conversation headers only.");
        };
        let value = HeaderValue::from_str(value).map_err(|_| "Invalid Fabric IQ header value.")?;
        if headers.insert(key, value).is_some() {
            return Err("Duplicate Fabric IQ header.");
        }
    }
    if !headers.contains_key(CONVERSATION) || !headers.contains_key("x-variants") {
        return Err("Use `createFabricIqMcpConnectorClient` to set the Fabric IQ request headers.");
    }
    let method = match message["method"].as_str() {
        Some("server/discover") => "server/discover",
        Some("tools/list") => "tools/list",
        Some("tools/call") => {
            let name = params["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("A Fabric IQ tool call needs a tool name.")?;
            let name = HeaderValue::from_str(name).map_err(|_| "Invalid Fabric IQ tool name.")?;
            headers.insert("mcp-name", name);
            "tools/call"
        }
        Some(method @ ("tasks/get" | "tasks/cancel")) => {
            if params["taskId"].as_str().is_none_or(str::is_empty) {
                return Err("A Fabric IQ task request needs a task ID.");
            }
            method
        }
        _ => return Err("Unsupported Fabric IQ MCP method. Use the Rayfin Fabric IQ SDK."),
    };
    headers.insert(
        "mcp-method",
        HeaderValue::from_str(method).map_err(|_| "Invalid MCP method.")?,
    );
    headers.insert("mcp-protocol-version", HeaderValue::from_static(PROTOCOL));
    headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    Ok(headers)
}

fn network_error(error: &reqwest::Error) -> Response {
    if error.is_timeout() {
        service_error(
            StatusCode::GATEWAY_TIMEOUT,
            "FABRIC_IQ_TIMEOUT",
            "Fabric IQ timed out. Try a narrower question.".into(),
        )
    } else {
        service_error(
            StatusCode::BAD_GATEWAY,
            "FABRIC_IQ_UNREACHABLE",
            "Couldn't reach Fabric IQ. Check your connection.".into(),
        )
    }
}

fn oversized() -> Response {
    service_error(
        StatusCode::BAD_GATEWAY,
        "FABRIC_IQ_RESPONSE_TOO_LARGE",
        "The Fabric IQ response exceeds the SDK's 5 MiB limit. Try a narrower question.".into(),
    )
}

async fn envelope(mut response: reqwest::Response) -> Response {
    if response
        .content_length()
        .is_some_and(|n| n > MAX_OUTPUT as u64)
    {
        return oversized();
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if chunk.len() <= MAX_OUTPUT - bytes.len() => {
                bytes.extend_from_slice(&chunk)
            }
            Ok(Some(_)) => return oversized(),
            Ok(None) => break,
            Err(error) => return network_error(&error),
        }
    }
    let Ok(message) = String::from_utf8(bytes) else {
        return service_error(
            StatusCode::BAD_GATEWAY,
            "FABRIC_IQ_INVALID_RESPONSE",
            "Fabric IQ returned a response that wasn't UTF-8.".into(),
        );
    };
    let mut headers = Map::new();
    for key in [
        "content-type",
        "retry-after",
        "requestid",
        "x-ms-request-id",
    ] {
        if let Some(value) = response.headers().get(key).and_then(|v| v.to_str().ok()) {
            headers.insert(key.to_owned(), Value::String(value.to_owned()));
        }
    }
    // JSON and SSE both travel as opaque UTF-8. The limit includes escaping and metadata.
    let body = json!({
        "status": response.status().as_u16(), "headers": headers, "message": message,
    })
    .to_string();
    if body.len() > MAX_OUTPUT {
        return oversized();
    }
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}
