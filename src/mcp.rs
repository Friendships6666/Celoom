use crate::{
    agent::Engine,
    models::{AppConfig, McpConfig},
    store::Store,
    tools::{Call, mcp_schemas, validate},
};
use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::Arc,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

const PROTOCOL_LATEST: &str = "2025-03-26";
const PROTOCOL_COMPAT: &str = "2024-11-05";

#[derive(Clone)]
pub struct McpContext {
    pub store: Store,
    pub engine: Engine,
    pub workspace: PathBuf,
    pub sessions: Arc<Mutex<HashSet<String>>>,
}

impl McpContext {
    pub fn new(store: Store, engine: Engine, workspace: PathBuf) -> Self {
        Self {
            store,
            engine,
            workspace,
            sessions: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}

pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = auth.trim();
        if let Some(rest) = trimmed.strip_prefix("Bearer ").or_else(|| trimmed.strip_prefix("bearer ")) {
            let token = rest.trim();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let token = key.trim();
        if !token.is_empty() {
            return Some(token);
        }
    }
    None
}

fn verify_mcp_auth(headers: &HeaderMap, path_token: Option<&str>, mcp: &McpConfig) -> bool {
    let Some(expected) = mcp.token.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if let Some(pt) = path_token.map(str::trim).filter(|s| !s.is_empty())
        && mcp.allow_url_token
        && constant_time_eq(pt, expected)
    {
        return true;
    }
    extract_bearer_token(headers).is_some_and(|provided| constant_time_eq(provided, expected))
}

fn with_cors(mut response: Response) -> Response {
    let h = response.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(
            "Content-Type, Authorization, x-api-key, Mcp-Session-Id, Mcp-Protocol-Version",
        ),
    );
    h.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Mcp-Session-Id"),
    );
    response
}

fn unauthorized_response() -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "jsonrpc": "2.0",
            "error": {
                "code": -32001,
                "message": "Unauthorized: valid Bearer token required"
            }
        })),
    )
        .into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"celoom-mcp\""),
    );
    with_cors(response)
}

pub async fn oauth_protected_resource_handler(
    State(ctx): State<McpContext>,
    headers: HeaderMap,
) -> Response {
    let Ok(cfg) = ctx.store.config().await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if !cfg.mcp.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let resource = if !cfg.mcp.public_url.trim().is_empty() {
        format!("{}/mcp", cfg.mcp.public_url.trim_end_matches('/'))
    } else if let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        format!("https://{host}/mcp")
    } else {
        "/mcp".to_owned()
    };
    with_cors(
        Json(json!({
            "resource": resource,
            "bearer_methods_supported": ["header"]
        }))
        .into_response(),
    )
}

pub async fn mcp_handler(
    State(ctx): State<McpContext>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_mcp_request(ctx, method, headers, None, body).await
}

pub async fn mcp_path_token_handler(
    State(ctx): State<McpContext>,
    Path(path_token): Path<String>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_mcp_request(ctx, method, headers, Some(&path_token), body).await
}

async fn handle_mcp_request(
    ctx: McpContext,
    method: Method,
    headers: HeaderMap,
    path_token: Option<&str>,
    body: Bytes,
) -> Response {
    if method == Method::OPTIONS {
        return with_cors(StatusCode::NO_CONTENT.into_response());
    }
    let Ok(cfg) = ctx.store.config().await else {
        return with_cors(StatusCode::INTERNAL_SERVER_ERROR.into_response());
    };
    if !cfg.mcp.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    if path_token.is_some() && !cfg.mcp.allow_url_token {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !verify_mcp_auth(&headers, path_token, &cfg.mcp) {
        return unauthorized_response();
    }
    match method {
        Method::GET => {
            let mut resp = StatusCode::METHOD_NOT_ALLOWED.into_response();
            resp.headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("POST, DELETE, OPTIONS"));
            with_cors(resp)
        }
        Method::DELETE => {
            if let Some(sid) = headers
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ctx.sessions.lock().await.remove(sid);
            }
            with_cors(StatusCode::NO_CONTENT.into_response())
        }
        Method::POST => {
            let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
                return with_cors(
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": Value::Null,
                            "error": { "code": -32700, "message": "Parse error: invalid JSON" }
                        })),
                    )
                        .into_response(),
                );
            };
            let session_header = headers
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);

            if let Some(items) = payload.as_array() {
                if items.is_empty() {
                    return with_cors(
                        (
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "jsonrpc": "2.0",
                                "id": Value::Null,
                                "error": { "code": -32600, "message": "Invalid Request: empty batch" }
                            })),
                        )
                            .into_response(),
                    );
                }
                let mut responses = Vec::new();
                let mut created_session: Option<String> = None;
                for item in items {
                    let (resp, new_sid) =
                        dispatch_jsonrpc(&ctx, &cfg, session_header.as_deref(), item).await;
                    if let Some(sid) = new_sid {
                        created_session = Some(sid);
                    }
                    if let Some(r) = resp {
                        responses.push(r);
                    }
                }
                let mut http_resp = if responses.is_empty() {
                    StatusCode::ACCEPTED.into_response()
                } else {
                    Json(Value::Array(responses)).into_response()
                };
                if let Some(sid) = created_session
                    && let Ok(hv) = HeaderValue::from_str(&sid)
                {
                    http_resp.headers_mut().insert("mcp-session-id", hv);
                }
                with_cors(http_resp)
            } else {
                let (resp, created_session) =
                    dispatch_jsonrpc(&ctx, &cfg, session_header.as_deref(), &payload).await;
                let mut http_resp = match resp {
                    Some(r) => Json(r).into_response(),
                    None => StatusCode::ACCEPTED.into_response(),
                };
                if let Some(sid) = created_session
                    && let Ok(hv) = HeaderValue::from_str(&sid)
                {
                    http_resp.headers_mut().insert("mcp-session-id", hv);
                }
                with_cors(http_resp)
            }
        }
        _ => with_cors(StatusCode::METHOD_NOT_ALLOWED.into_response()),
    }
}

fn inner_tool_allowed(name: &str, mcp: &McpConfig) -> bool {
    match name {
        "read" | "glob" | "grep" | "web_search" | "web_fetch" => true,
        "write" | "edit" => mcp.allow_write_tools,
        "bash" | "job" => mcp.allow_bash,
        "computer" => mcp.allow_computer,
        _ => false,
    }
}

fn tool_allowed(name: &str, mcp: &McpConfig) -> bool {
    if mcp.allow_dag {
        match name {
            "dag" | "read_image" => true,
            "subagent" => mcp.allow_subagent,
            _ => false,
        }
    } else {
        match name {
            "read_image" => true,
            "subagent" => mcp.allow_subagent,
            other => inner_tool_allowed(other, mcp),
        }
    }
}

async fn dispatch_jsonrpc(
    ctx: &McpContext,
    cfg: &AppConfig,
    session_id: Option<&str>,
    req: &Value,
) -> (Option<Value>, Option<String>) {
    let id = req.get("id").cloned();
    let Some(method) = req.get("method").and_then(Value::as_str) else {
        return (
            Some(json!({
                "jsonrpc": "2.0",
                "id": id.unwrap_or(Value::Null),
                "error": { "code": -32600, "message": "Invalid Request: missing method" }
            })),
            None,
        );
    };
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    if id.is_none() {
        // Notification (e.g. notifications/initialized, notifications/cancelled)
        return (None, None);
    }
    let id = id.unwrap();

    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_LATEST);
            let protocol_version = if requested == PROTOCOL_COMPAT {
                PROTOCOL_COMPAT
            } else {
                PROTOCOL_LATEST
            };
            let new_sid = uuid::Uuid::new_v4().to_string();
            ctx.sessions.lock().await.insert(new_sid.clone());
            (
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": protocol_version,
                        "capabilities": {
                            "tools": { "listChanged": false }
                        },
                        "serverInfo": {
                            "name": "celoom",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }
                })),
                Some(new_sid),
            )
        }
        "ping" => (
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            })),
            None,
        ),
        "tools/list" => (
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": mcp_schemas(&cfg.mcp)
                }
            })),
            None,
        ),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return (
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32602, "message": "Invalid params: missing tool name" }
                    })),
                    None,
                );
            };
            if !tool_allowed(name, &cfg.mcp) {
                return (
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": format!("Tool '{name}' is disabled in Celoom MCP settings.")
                            }],
                            "isError": true
                        }
                    })),
                    None,
                );
            }
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let call = match validate(name, &args) {
                Ok(c) => c,
                Err(err) => {
                    return (
                        Some(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{
                                    "type": "text",
                                    "text": format!("Invalid arguments for '{name}': {err:#}")
                                }],
                                "isError": true
                            }
                        })),
                        None,
                    );
                }
            };
            if let Call::Dag(ref dag_args) = call
                && let Some(denied) = dag_args
                    .nodes
                    .iter()
                    .find(|n| !inner_tool_allowed(&n.tool, &cfg.mcp))
            {
                return (
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": format!("DAG inner tool '{}' is disabled in Celoom MCP settings.", denied.tool)
                            }],
                            "isError": true
                        }
                    })),
                    None,
                );
            }
            let owner = session_id
                .map(|s| format!("mcp:{s}"))
                .unwrap_or_else(|| "mcp".to_owned());
            let cancel = CancellationToken::new();
            let outcome = execute_mcp_call(ctx, &owner, call, cancel).await;
            let result = match outcome {
                Ok(content) => json!({
                    "content": content,
                    "isError": false
                }),
                Err(err) => json!({
                    "content": [{ "type": "text", "text": format!("{err:#}") }],
                    "isError": true
                }),
            };
            (
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result
                })),
                None,
            )
        }
        other => (
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("Method not found: {other}")
                }
            })),
            None,
        ),
    }
}

fn push_data_image(content: &mut Vec<Value>, url: &str) {
    if let Some((meta, b64)) = url
        .strip_prefix("data:")
        .and_then(|s| s.split_once(";base64,"))
    {
        content.push(json!({
            "type": "image",
            "data": b64,
            "mimeType": meta
        }));
    }
}

async fn execute_mcp_call(
    ctx: &McpContext,
    owner: &str,
    call: Call,
    cancel: CancellationToken,
) -> anyhow::Result<Vec<Value>> {
    let (text, context) = ctx
        .engine
        .execute_mcp_tool(&ctx.workspace, owner, call, cancel)
        .await?;
    let mut content = vec![json!({ "type": "text", "text": text })];
    for item in context {
        if let Some(url) = item.get("image_url").and_then(Value::as_str) {
            push_data_image(&mut content, url);
        }
        if let Some(parts) = item.get("content").and_then(Value::as_array) {
            for part in parts {
                if let Some(url) = part.get("image_url").and_then(Value::as_str) {
                    push_data_image(&mut content, url);
                }
            }
        }
    }
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{agent::Engine, store::Store};
    use tempfile::TempDir;

    fn test_ctx(dir: &TempDir) -> McpContext {
        let store = Store::open(&dir.path().join("celoom.sqlite3")).unwrap();
        let engine = Engine::new(store.clone(), dir.path().to_path_buf());
        McpContext::new(store, engine, dir.path().to_path_buf())
    }

    #[test]
    fn mcp_schemas_respect_permissions_and_clean_types() {
        let full = McpConfig::default();
        let full_tools = mcp_schemas(&full);
        let full_names: Vec<&str> = full_tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(full_names, vec!["read_image", "subagent", "dag"]);

        let dag_tool = full_tools.iter().find(|t| t["name"] == "dag").unwrap();
        let dag_inner: Vec<&str> = dag_tool["inputSchema"]["properties"]["nodes"]["items"]
            ["properties"]["tool"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for expected in [
            "read",
            "write",
            "edit",
            "glob",
            "grep",
            "bash",
            "job",
            "web_search",
            "web_fetch",
            "computer",
        ] {
            assert!(dag_inner.contains(&expected), "missing dag inner {expected}");
        }
        assert_eq!(
            dag_tool["inputSchema"]["properties"]["nodes"]["items"]["properties"]["on"]["enum"],
            json!(["success", "failure", "always"])
        );

        let no_dag = McpConfig {
            allow_dag: false,
            allow_write_tools: false,
            allow_bash: false,
            allow_computer: false,
            allow_subagent: false,
            ..McpConfig::default()
        };
        let ro_tools = mcp_schemas(&no_dag);
        let ro_names: Vec<&str> = ro_tools
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(ro_names.contains(&"read"));
        assert!(!ro_names.contains(&"write"));
        assert!(!ro_names.contains(&"bash"));
        assert!(!ro_names.contains(&"dag"));
        assert!(!ro_names.contains(&"subagent"));
    }

    #[tokio::test]
    async fn mcp_handler_requires_auth_and_executes_tools_including_dag() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("hello.txt"), "hello mcp\n").unwrap();
        let ctx = test_ctx(&dir);

        let mut cfg = ctx.store.config().await.unwrap();
        cfg.mcp.enabled = true;
        cfg.mcp.token = Some("secret-mcp-token-123".into());
        let saved = ctx.store.save_config(cfg).await.unwrap();
        assert!(saved.mcp.has_token);

        // Missing token -> 401
        let resp = mcp_handler(
            State(ctx.clone()),
            Method::POST,
            HeaderMap::new(),
            Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // Initialize with valid Bearer token
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret-mcp-token-123"),
        );
        let resp = mcp_handler(
            State(ctx.clone()),
            Method::POST,
            headers.clone(),
            Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().contains_key("mcp-session-id"));

        // Direct `read` is blocked when forced-DAG mode (allow_dag=true) is active
        let resp = mcp_handler(
            State(ctx.clone()),
            Method::POST,
            headers.clone(),
            Bytes::from_static(br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read","arguments":{"path":"hello.txt"}}}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["isError"], json!(true));

        // Call `dag` tool (parallel read + bash + computer status)
        let resp = mcp_handler(
            State(ctx.clone()),
            Method::POST,
            headers.clone(),
            Bytes::from_static(br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"dag","arguments":{"nodes":[{"tool":"read","path":"hello.txt"},{"tool":"bash","command":"echo dag_ok"},{"tool":"computer","action":"status"}]}}}"#),
        )
        .await;
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["isError"], json!(false));
        let dag_text = v["result"]["content"][0]["text"].as_str().unwrap();
        assert!(dag_text.contains("hello mcp"));
        assert!(dag_text.contains("dag_ok"));
        assert!(dag_text.contains("current_session"));

        // Call `subagent` models
        let resp = mcp_handler(
            State(ctx.clone()),
            Method::POST,
            headers.clone(),
            Bytes::from_static(br#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"subagent","arguments":{"action":"models"}}}"#),
        )
        .await;
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["isError"], json!(false));

        // URL-embedded path token (/mcp/{token}) succeeds without Authorization header
        let resp = mcp_path_token_handler(
            State(ctx.clone()),
            Path("secret-mcp-token-123".to_owned()),
            Method::POST,
            HeaderMap::new(),
            Bytes::from_static(br#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        // Wrong URL-embedded path token returns 401
        let resp = mcp_path_token_handler(
            State(ctx.clone()),
            Path("wrong-token".to_owned()),
            Method::POST,
            HeaderMap::new(),
            Bytes::from_static(br#"{"jsonrpc":"2.0","id":6,"method":"ping"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // `read_image` returns an MCP image block alongside text summary
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        image::DynamicImage::ImageRgba8(img)
            .save(dir.path().join("dot.png"))
            .unwrap();
        let resp = mcp_handler(
            State(ctx.clone()),
            Method::POST,
            headers.clone(),
            Bytes::from_static(br#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"read_image","arguments":{"path":"dot.png"}}}"#),
        )
        .await;
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["result"]["isError"], json!(false));
        let blocks = v["result"]["content"].as_array().unwrap();
        assert!(
            blocks
                .iter()
                .any(|b| b["type"] == "image" && b["mimeType"] == "image/png" && !b["data"].as_str().unwrap_or("").is_empty()),
            "expected MCP image block in {blocks:?}"
        );

        // Disabling allow_url_token makes /mcp/{token} return 404
        let mut cfg = ctx.store.config().await.unwrap();
        cfg.mcp.allow_url_token = false;
        ctx.store.save_config(cfg).await.unwrap();
        let resp = mcp_path_token_handler(
            State(ctx),
            Path("secret-mcp-token-123".to_owned()),
            Method::POST,
            HeaderMap::new(),
            Bytes::from_static(br#"{"jsonrpc":"2.0","id":7,"method":"ping"}"#),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}
