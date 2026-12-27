use crate::auth::AuthCredential;
use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    middleware,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse,
    },
    routing::{get, post},
    Extension, Json, Router,
};
use base64::Engine as _;
use chrono::Utc;
use nexus_core::{AccessMode, AppConfig, ToolContext, ToolRegistry};
use nexus_tunnel_supervisor::TunnelController;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, RwLock};
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt as _;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const MCP_SESSION_HEADER: HeaderName = HeaderName::from_static("mcp-session-id");

const MAX_TRACKED_SESSIONS: usize = 256;

pub const ICON_256_PNG: &[u8] = include_bytes!("../assets/icon_256.png");
pub const APP_ICO: &[u8] = include_bytes!("../assets/app.ico");

fn icon_data_uri() -> &'static str {
    static URI: OnceLock<String> = OnceLock::new();
    URI.get_or_init(|| {
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(ICON_256_PNG)
        )
    })
}

/// 管理 Streamable HTTP 会话、在途请求取消（notifications/cancelled）与 SSE 广播
pub struct McpHub {
    sessions: Mutex<VecDeque<String>>,
    in_flight: Mutex<HashMap<String, CancellationToken>>,
    notify_tx: broadcast::Sender<String>,
}

impl McpHub {
    pub fn new() -> Self {
        let (notify_tx, _) = broadcast::channel(64);
        Self {
            sessions: Mutex::new(VecDeque::new()),
            in_flight: Mutex::new(HashMap::new()),
            notify_tx,
        }
    }

    pub fn create_session(&self) -> String {
        let mut bytes = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut bytes);
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        while guard.len() >= MAX_TRACKED_SESSIONS {
            guard.pop_front();
        }
        guard.push_back(id.clone());
        id
    }

    pub fn create_ephemeral_scope(&self) -> String {
        let mut bytes = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut bytes);
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn remove_session(&self, id: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|s| s != id);
    }

    pub fn register_in_flight(&self, req_key: String) -> CancellationToken {
        let token = CancellationToken::new();
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_key, token.clone());
        token
    }

    pub fn finish_in_flight(&self, req_key: &str) {
        self.in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(req_key);
    }

    pub fn cancel_request(&self, req_key: &str) -> bool {
        if let Some(token) = self
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(req_key)
            .cloned()
        {
            token.cancel();
            true
        } else {
            false
        }
    }

    /// 广播 `notifications/tools/list_changed`，通知已连接 SSE 客户端刷新工具列表
    pub fn notify_tools_changed(&self) {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed"
        })
        .to_string();
        let _ = self.notify_tx.send(payload);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.notify_tx.subscribe()
    }
}

#[derive(Clone)]
pub struct SharedRuntime {
    pub config_path: Arc<PathBuf>,
    pub config: Arc<RwLock<AppConfig>>,
    pub tool_ctx: Arc<RwLock<ToolContext>>,
    pub registry: Arc<ToolRegistry>,
    pub exec_plugin: Arc<nexus_plugin_exec::ExecPlugin>,
    pub external_mcp: Arc<nexus_plugin_mcp::ExternalMcpManager>,
    pub tunnel: TunnelController,
    pub oauth: Arc<crate::oauth::OAuthService>,
    pub mcp_hub: Arc<McpHub>,
}

/// MCP 端口上的完整路由：`/mcp` 需要鉴权（支持 POST JSON-RPC、GET SSE、DELETE 关闭会话），
/// 图标端点 `/icon.png`、`/favicon.ico` 与 `/healthz` 公开可用，OAuth 发现 / 注册 / 授权端点校验 Host。
pub fn build_mcp_router(runtime: SharedRuntime) -> Router {
    let protected = Router::new()
        .route(
            "/mcp",
            post(handle_mcp_post)
                .get(handle_mcp_get)
                .delete(handle_mcp_delete),
        )
        .route_layer(middleware::from_fn_with_state(
            runtime.clone(),
            crate::auth::security_middleware,
        ));
    Router::new()
        .route("/healthz", get(handle_healthz))
        .route("/icon.png", get(handle_icon_png))
        .route("/favicon.ico", get(handle_favicon_ico))
        .merge(crate::oauth::router(runtime.clone()))
        .merge(protected)
        .fallback(|| async { StatusCode::NOT_FOUND })
        .with_state(runtime)
}

#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    #[allow(dead_code)]
    pub jsonrpc: String,
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
}

pub async fn handle_healthz() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

pub async fn handle_icon_png() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        ICON_256_PNG,
    )
}

pub async fn handle_favicon_ico() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "image/x-icon"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        APP_ICO,
    )
}

/// Streamable HTTP SSE 通道：向客户端推送服务端通知（如 `notifications/tools/list_changed`）
pub async fn handle_mcp_get(State(runtime): State<SharedRuntime>) -> impl IntoResponse {
    let rx = runtime.mcp_hub.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|item| match item {
        Ok(data) => Some(Ok::<Event, Infallible>(Event::default().data(data))),
        Err(_) => None,
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    )
}

/// 终止 MCP 会话
pub async fn handle_mcp_delete(
    State(runtime): State<SharedRuntime>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Some(sid) = headers
        .get(&MCP_SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
    {
        runtime.mcp_hub.remove_session(sid);
    }
    StatusCode::NO_CONTENT
}

pub async fn handle_mcp_post(
    State(runtime): State<SharedRuntime>,
    headers: HeaderMap,
    cred: Option<Extension<AuthCredential>>,
    Json(req): Json<JsonRpcRequest>,
) -> impl IntoResponse {
    let is_init = req.method == "initialize";
    let credential = cred.map(|Extension(c)| c.0).unwrap_or("unknown");
    let session_scope = headers
        .get(&MCP_SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("http:{s}"))
        .unwrap_or_else(|| format!("http-anon:{}", runtime.mcp_hub.create_ephemeral_scope()));

    let Some(response) = dispatch_jsonrpc(&runtime, req, credential, &session_scope).await else {
        return StatusCode::ACCEPTED.into_response();
    };

    let mut resp = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        Json(response),
    )
        .into_response();

    if is_init {
        let sid = runtime.mcp_hub.create_session();
        if let Ok(val) = HeaderValue::from_str(&sid) {
            resp.headers_mut().insert(MCP_SESSION_HEADER, val);
        }
    } else if let Some(sid) = headers.get(&MCP_SESSION_HEADER).cloned() {
        resp.headers_mut().insert(MCP_SESSION_HEADER, sid);
    }
    resp
}

/// HTTP 与 stdio 共享的统一 JSON-RPC 2.0 分发器
pub async fn dispatch_jsonrpc(
    runtime: &SharedRuntime,
    req: JsonRpcRequest,
    credential: &str,
    session_scope: &str,
) -> Option<JsonRpcResponse> {
    // 通知类消息（无 id）
    if req.id.is_none() {
        if req.method == "notifications/cancelled" {
            if let Some(rid) = req.params.get("requestId") {
                let key = format!("{session_scope}:{rid}");
                let cancelled = runtime.mcp_hub.cancel_request(&key);
                info!(request_id = %key, cancelled, "收到客户端取消通知");
            }
        }
        return None;
    }
    let id = req.id.expect("checked Some");

    if req.method == "initialize" {
        info!(
            protocol_version = ?req.params.get("protocolVersion").and_then(|v| v.as_str()),
            client = ?req.params.get("clientInfo").and_then(|c| c.get("name")).and_then(|v| v.as_str()),
            "MCP initialize"
        );
    } else {
        debug!(method = %req.method, "MCP 调用");
    }

    let response = match req.method.as_str() {
        "initialize" => {
            let negotiated = req
                .params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2025-11-25");
            let (public_base, display_name, server_slug) = {
                let cfg = runtime.config.read().await;
                (
                    cfg.oauth.base_url(),
                    cfg.server.display_name(),
                    cfg.server.server_slug(),
                )
            };
            let mut icons = Vec::new();
            if let Some(base) = public_base {
                if base.starts_with("https://") {
                    icons.push(json!({
                        "src": format!("{base}/icon.png"),
                        "mimeType": "image/png",
                        "sizes": ["256x256"]
                    }));
                }
            }
            icons.push(json!({
                "src": icon_data_uri(),
                "mimeType": "image/png",
                "sizes": ["256x256"]
            }));
            JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": { "listChanged": true },
                        "resources": { "subscribe": false, "listChanged": false },
                        "prompts": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": server_slug,
                        "title": display_name,
                        "version": env!("CARGO_PKG_VERSION"),
                        "icons": icons
                    }
                })),
                error: None,
            }
        }
        "ping" => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({})),
            error: None,
        },
        "tools/list" => {
            let exec_enabled = runtime.tool_ctx.read().await.exec.enabled;
            let tools: Vec<_> = runtime
                .registry
                .list_tools()
                .into_iter()
                .filter(|t| exec_enabled || !t.name.starts_with("cmd_"))
                .collect();
            JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({ "tools": tools })),
                error: None,
            }
        }
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));

            info!(tool = name, credential, "执行 MCP 工具调用");
            let started = Instant::now();
            let req_key = format!("{session_scope}:{id}");
            let cancel_token = runtime.mcp_hub.register_in_flight(req_key.clone());

            let ctx = runtime.tool_ctx.read().await.clone();
            let call_res = tokio::select! {
                _ = cancel_token.cancelled() => Err(anyhow::anyhow!("请求已被客户端取消")),
                res = runtime.registry.call_tool(name, args.clone(), &ctx) => res,
            };
            runtime.mcp_hub.finish_in_flight(&req_key);

            let duration_ms = started.elapsed().as_millis() as u64;
            let audit_log = runtime.config.read().await.server.audit_log.clone();

            match call_res {
                Ok(tool_result) => {
                    let is_err = tool_result.is_error.unwrap_or(false);
                    write_audit_log(
                        &audit_log,
                        credential,
                        name,
                        &args,
                        !is_err,
                        duration_ms,
                        None,
                    );
                    JsonRpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: Some(serde_json::to_value(tool_result).unwrap_or_default()),
                        error: None,
                    }
                }
                Err(err) => {
                    let err_msg = format!("{err:#}");
                    warn!(tool = name, error = %err_msg, duration_ms, "工具调用异常");
                    write_audit_log(
                        &audit_log,
                        credential,
                        name,
                        &args,
                        false,
                        duration_ms,
                        Some(&err_msg),
                    );
                    JsonRpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: None,
                        error: Some(JsonRpcError {
                            code: -32602,
                            message: err_msg,
                        }),
                    }
                }
            }
        }
        "resources/list" => {
            let ctx = runtime.tool_ctx.read().await.clone();
            let mut resources = tokio::task::spawn_blocking(move || list_workspace_resources(&ctx))
                .await
                .unwrap_or_default();
            resources.extend(runtime.registry.list_plugin_resources());
            JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({ "resources": resources })),
                error: None,
            }
        }
        "resources/templates/list" => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(json!({
                "resourceTemplates": [{
                    "uriTemplate": "file:///{path}",
                    "name": "本地白名单文件",
                    "description": "按相对路径或绝对路径只读访问 allowed_roots 内的文件"
                }]
            })),
            error: None,
        },
        "resources/read" => {
            let uri = req
                .params
                .get("uri")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            match runtime.registry.read_plugin_resource(&uri).await {
                Ok(Some(contents)) => JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(json!({ "contents": contents })),
                    error: None,
                },
                Err(e) => JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32602,
                        message: format!("{e:#}"),
                    }),
                },
                Ok(None) => {
                    let ctx = runtime.tool_ctx.read().await.clone();
                    let read_res =
                        tokio::task::spawn_blocking(move || read_workspace_resource(&uri, &ctx))
                            .await
                            .unwrap_or_else(|e| Err(anyhow::anyhow!("资源读取后台任务异常: {e}")));
                    match read_res {
                        Ok(contents) => JsonRpcResponse {
                            jsonrpc: "2.0",
                            id,
                            result: Some(json!({ "contents": [contents] })),
                            error: None,
                        },
                        Err(e) => JsonRpcResponse {
                            jsonrpc: "2.0",
                            id,
                            result: None,
                            error: Some(JsonRpcError {
                                code: -32602,
                                message: format!("{e:#}"),
                            }),
                        },
                    }
                }
            }
        }
        "prompts/list" => {
            let mut prompts = builtin_prompts_list();
            prompts.extend(runtime.registry.list_plugin_prompts());
            JsonRpcResponse {
                jsonrpc: "2.0",
                id,
                result: Some(json!({ "prompts": prompts })),
                error: None,
            }
        }
        "prompts/get" => {
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match runtime.registry.get_plugin_prompt(name, args.clone()).await {
                Ok(Some(val)) => JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: Some(val),
                    error: None,
                },
                Err(e) => JsonRpcResponse {
                    jsonrpc: "2.0",
                    id,
                    result: None,
                    error: Some(JsonRpcError {
                        code: -32602,
                        message: format!("{e:#}"),
                    }),
                },
                Ok(None) => match get_builtin_prompt(name, &args) {
                    Ok(val) => JsonRpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: Some(val),
                        error: None,
                    },
                    Err(msg) => JsonRpcResponse {
                        jsonrpc: "2.0",
                        id,
                        result: None,
                        error: Some(JsonRpcError {
                            code: -32602,
                            message: msg,
                        }),
                    },
                },
            }
        }
        other => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code: -32601,
                message: format!("不支持的方法: {other}"),
            }),
        },
    };

    Some(response)
}

// ---- MCP Resources ----

fn percent_encode_uri_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/' | b':');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode_uri_path(input: &str) -> anyhow::Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(a), Some(b)) = (h1, h2) {
                out.push(((a << 4) | b) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).map_err(|e| anyhow::anyhow!("资源 URI UTF-8 解码失败: {e}"))
}

fn path_to_file_uri(path: &Path) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    let encoded = percent_encode_uri_path(&normalized);
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

fn file_uri_to_path(uri: &str) -> anyhow::Result<String> {
    let rest = if let Some(after) = uri.strip_prefix("file:///") {
        let decoded = percent_decode_uri_path(after)?;
        if decoded.as_bytes().get(1) == Some(&b':') || cfg!(windows) {
            decoded
        } else {
            format!("/{decoded}")
        }
    } else if let Some(after) = uri.strip_prefix("file://") {
        percent_decode_uri_path(after)?
    } else {
        return Err(anyhow::anyhow!("仅支持 file:// 资源 URI: {uri}"));
    };
    if rest.is_empty() {
        return Err(anyhow::anyhow!("资源 URI 路径为空"));
    }
    Ok(rest)
}

fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("rs") => "text/x-rust",
        Some("toml") => "application/toml",
        Some("json") | Some("jsonl") => "application/json",
        Some("md") | Some("markdown") => "text/markdown",
        Some("html") | Some("htm") => "text/html",
        Some("css") => "text/css",
        Some("js") | Some("mjs") => "text/javascript",
        Some("ts") | Some("tsx") => "text/typescript",
        Some("py") => "text/x-python",
        Some("yaml") | Some("yml") => "application/yaml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        _ => "text/plain",
    }
}

fn list_workspace_resources(ctx: &ToolContext) -> Vec<Value> {
    let mut out = Vec::new();
    const MAX_RESOURCES: usize = 100;
    for root in ctx.path_guard.allowed_roots() {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.len() >= MAX_RESOURCES {
                return out;
            }
            let path = entry.path();
            if !path.is_file() || ctx.path_guard.is_read_denied(&path, root) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            out.push(json!({
                "uri": path_to_file_uri(&path),
                "name": name,
                "mimeType": guess_mime(&path),
            }));
        }
    }
    out
}

fn read_workspace_resource(uri: &str, ctx: &ToolContext) -> anyhow::Result<Value> {
    let raw_path = file_uri_to_path(uri)?;
    let (abs, _) = ctx.path_guard.resolve(&raw_path, None, AccessMode::Read)?;
    let meta = std::fs::metadata(&abs)?;
    if meta.is_dir() {
        return Err(anyhow::anyhow!("资源目标是目录而非文件: {}", abs.display()));
    }
    if meta.len() > ctx.max_read_bytes as u64 {
        return Err(anyhow::anyhow!(
            "文件超过资源读取上限 {} 字节，请改用 fs_read_file 分页读取",
            ctx.max_read_bytes
        ));
    }
    let bytes = std::fs::read(&abs)?;
    let mime = guess_mime(&abs);
    if bytes.iter().take(4096).any(|&b| b == 0) {
        let blob = base64::engine::general_purpose::STANDARD.encode(&bytes);
        Ok(json!({
            "uri": uri,
            "mimeType": mime,
            "blob": blob,
        }))
    } else {
        Ok(json!({
            "uri": uri,
            "mimeType": mime,
            "text": String::from_utf8_lossy(&bytes),
        }))
    }
}

// ---- MCP Prompts ----

fn builtin_prompts_list() -> Vec<Value> {
    vec![
        json!({
            "name": "code_review",
            "description": "对指定目录或文件执行安全、并发与可维护性代码审查",
            "arguments": [
                { "name": "path", "description": "要审查的目录或文件路径", "required": true }
            ]
        }),
        json!({
            "name": "debug_error",
            "description": "根据报错信息结合本地源码定位根因并给出最小修复方案",
            "arguments": [
                { "name": "error", "description": "完整报错或异常日志", "required": true },
                { "name": "path", "description": "相关项目目录（可选）", "required": false }
            ]
        }),
        json!({
            "name": "project_overview",
            "description": "快速梳理本地项目的目录结构、入口模块与核心依赖",
            "arguments": [
                { "name": "path", "description": "项目根目录（留空默认工作区根）", "required": false }
            ]
        }),
    ]
}

fn get_builtin_prompt(name: &str, args: &Value) -> Result<Value, String> {
    let get_arg = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("").trim();
    match name {
        "code_review" => {
            let path = get_arg("path");
            if path.is_empty() {
                return Err("缺少必需参数 path".into());
            }
            Ok(json!({
                "description": "本地代码审查模板",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!("请使用 fs_list_dir / fs_read_file 检查 `{path}` 的核心源码，重点排查安全漏洞、边界条件、并发锁与资源泄漏问题，按优先级给出可落地的修复建议。")
                    }
                }]
            }))
        }
        "debug_error" => {
            let error = get_arg("error");
            if error.is_empty() {
                return Err("缺少必需参数 error".into());
            }
            let path = get_arg("path");
            let scope = if path.is_empty() {
                String::new()
            } else {
                format!("（优先排查 `{path}` 目录）")
            };
            Ok(json!({
                "description": "故障排查模板",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!("遇到以下报错{scope}：\n\n{error}\n\n请用 fs_search / fs_read_file 定位根因，并给出最小化修复方案。")
                    }
                }]
            }))
        }
        "project_overview" => {
            let path = get_arg("path");
            let target = if path.is_empty() { "." } else { path };
            Ok(json!({
                "description": "项目结构概览模板",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": format!("请使用 fs_list_dir 和 fs_read_file 浏览 `{target}`，总结项目架构、模块划分、入口文件、关键依赖以及本地构建/测试命令。")
                    }
                }]
            }))
        }
        other => Err(format!("未知 Prompt: {other}")),
    }
}

// ---- 审计日志 ----

/// 审计日志中单个字符串字段的最大保留字符数，避免 fs_write_file / fs_apply_patch 巨型正文撑爆 audit.jsonl
const MAX_AUDIT_STR_CHARS: usize = 4096;

fn truncate_audit_value(v: &Value) -> Value {
    match v {
        Value::String(s) => {
            if s.chars().count() > MAX_AUDIT_STR_CHARS {
                let head: String = s.chars().take(MAX_AUDIT_STR_CHARS).collect();
                Value::String(format!("{head}…[truncated {} bytes]", s.len()))
            } else {
                Value::String(s.clone())
            }
        }
        Value::Array(arr) => Value::Array(arr.iter().map(truncate_audit_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, val)| (k.clone(), truncate_audit_value(val)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn write_audit_log(
    log_path: &Option<PathBuf>,
    credential: &str,
    tool: &str,
    args: &Value,
    ok: bool,
    duration_ms: u64,
    error: Option<&str>,
) {
    let Some(path) = log_path.clone() else { return };
    let record = json!({
        "ts": Utc::now().to_rfc3339(),
        "credential": credential,
        "tool": tool,
        "ok": ok,
        "duration_ms": duration_ms,
        "error": error,
        "args": truncate_audit_value(args),
    });
    let line = record.to_string();

    // 卸载到阻塞线程池串行落盘，避免在 Tokio worker 上同步写磁盘或等待文件锁
    let write_op = move || {
        static AUDIT_WRITER: OnceLock<Mutex<Option<(PathBuf, crate::rolling_log::RollingFile)>>> =
            OnceLock::new();
        let cell = AUDIT_WRITER.get_or_init(|| Mutex::new(None));
        let mut guard = cell.lock().unwrap_or_else(|e| e.into_inner());
        let need_init = guard
            .as_ref()
            .map(|(cached, _)| cached != &path)
            .unwrap_or(true);
        if need_init {
            match crate::rolling_log::RollingFile::new(&path, crate::rolling_log::MAX_LOG_BYTES) {
                Ok(rf) => *guard = Some((path, rf)),
                Err(_) => return,
            }
        }
        if let Some((_, rf)) = guard.as_ref() {
            let _ = rf.append_line(&line);
        }
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(write_op);
    } else {
        write_op();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_core::config::{FilesystemConfig, ServerConfig};
    use nexus_core::{OAuthConfig, PathGuard, TrashManager};
    use nexus_tunnel_supervisor::TunnelHooks;

    fn make_test_runtime(dir: &Path) -> SharedRuntime {
        let cfg = AppConfig {
            server: ServerConfig {
                name: String::new(),
                bind: "127.0.0.1:0".into(),
                ui_bind: "127.0.0.1:0".into(),
                api_key: "test-key".into(),
                allowed_hosts: vec!["127.0.0.1".into(), "localhost".into()],
                audit_log: None,
            },
            filesystem: FilesystemConfig {
                allowed_roots: vec![dir.to_path_buf()],
                read_only: false,
                max_read_bytes: 64 * 1024,
                allow_permanent_delete: false,
                trash: Default::default(),
                security: Default::default(),
            },
            autostart: false,
            tunnel: Default::default(),
            oauth: OAuthConfig {
                token_store: dir.join("oauth_tokens.json"),
                ..Default::default()
            },
            exec: Default::default(),
            mcp_servers: Default::default(),
        };
        let guard = PathGuard::new(
            std::slice::from_ref(&dir.to_path_buf()),
            false,
            &cfg.filesystem.security,
        )
        .unwrap();
        SharedRuntime {
            config_path: Arc::new(dir.join("config.toml")),
            config: Arc::new(RwLock::new(cfg)),
            tool_ctx: Arc::new(RwLock::new(ToolContext {
                path_guard: guard,
                trash: TrashManager::new(Default::default()),
                max_read_bytes: 64 * 1024,
                allow_permanent_delete: false,
                exec: Default::default(),
            })),
            registry: Arc::new(ToolRegistry::new()),
            exec_plugin: Arc::new(nexus_plugin_exec::ExecPlugin::new()),
            external_mcp: Arc::new(nexus_plugin_mcp::ExternalMcpManager::new()),
            tunnel: TunnelController::spawn(None, CancellationToken::new(), TunnelHooks::default()),
            oauth: Arc::new(crate::oauth::OAuthService::new(dir.join("oauth_tokens.json"))),
            mcp_hub: Arc::new(McpHub::new()),
        }
    }

    #[tokio::test]
    async fn initialize_advertises_tools_resources_and_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let rt = make_test_runtime(dir.path());
        let resp = dispatch_jsonrpc(
            &rt,
            JsonRpcRequest {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: "initialize".into(),
                params: json!({ "protocolVersion": "2025-03-26" }),
            },
            "stdio",
            "stdio",
        )
        .await
        .unwrap();
        let result = resp.result.unwrap();
        let caps = &result["capabilities"];
        assert_eq!(caps["tools"]["listChanged"], json!(true));
        assert!(caps.get("resources").is_some());
        assert!(caps.get("prompts").is_some());
        assert_eq!(result["serverInfo"]["name"], json!("nexus-mcp"));
        assert_eq!(result["serverInfo"]["title"], json!("NexusMCP"));
        assert!(!result["serverInfo"]["icons"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn resources_list_and_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("测试 文档.md");
        std::fs::write(&file, "# Hello MCP\n").unwrap();
        let rt = make_test_runtime(dir.path());

        let list_resp = dispatch_jsonrpc(
            &rt,
            JsonRpcRequest {
                jsonrpc: "2.0".into(),
                id: Some(json!(2)),
                method: "resources/list".into(),
                params: json!({}),
            },
            "stdio",
            "stdio",
        )
        .await
        .unwrap();
        let resources = list_resp.result.unwrap()["resources"].as_array().unwrap().clone();
        assert_eq!(resources.len(), 1);
        let uri = resources[0]["uri"].as_str().unwrap().to_string();
        assert!(uri.contains("%20"), "空格必须被百分号编码: {uri}");

        let read_resp = dispatch_jsonrpc(
            &rt,
            JsonRpcRequest {
                jsonrpc: "2.0".into(),
                id: Some(json!(3)),
                method: "resources/read".into(),
                params: json!({ "uri": uri }),
            },
            "stdio",
            "stdio",
        )
        .await
        .unwrap();
        assert_eq!(
            read_resp.result.unwrap()["contents"][0]["text"],
            json!("# Hello MCP\n")
        );
    }

    #[tokio::test]
    async fn prompts_list_and_get_work() {
        let dir = tempfile::tempdir().unwrap();
        let rt = make_test_runtime(dir.path());
        let list_resp = dispatch_jsonrpc(
            &rt,
            JsonRpcRequest {
                jsonrpc: "2.0".into(),
                id: Some(json!(4)),
                method: "prompts/list".into(),
                params: json!({}),
            },
            "stdio",
            "stdio",
        )
        .await
        .unwrap();
        assert_eq!(
            list_resp.result.unwrap()["prompts"].as_array().unwrap().len(),
            3
        );

        let get_resp = dispatch_jsonrpc(
            &rt,
            JsonRpcRequest {
                jsonrpc: "2.0".into(),
                id: Some(json!(5)),
                method: "prompts/get".into(),
                params: json!({ "name": "code_review", "arguments": { "path": "crates/server" } }),
            },
            "stdio",
            "stdio",
        )
        .await
        .unwrap();
        let text = get_resp.result.unwrap()["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(text.contains("crates/server"));
    }

    #[tokio::test]
    async fn cancelled_notification_is_scoped_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let rt = make_test_runtime(dir.path());
        let tok_a = rt.mcp_hub.register_in_flight("http:sessA:1".into());
        let tok_b = rt.mcp_hub.register_in_flight("http:sessB:1".into());

        let resp = dispatch_jsonrpc(
            &rt,
            JsonRpcRequest {
                jsonrpc: "2.0".into(),
                id: None,
                method: "notifications/cancelled".into(),
                params: json!({ "requestId": 1 }),
            },
            "api_key",
            "http:sessA",
        )
        .await;
        assert!(resp.is_none());
        assert!(tok_a.is_cancelled(), "sessA 的 id=1 应被取消");
        assert!(!tok_b.is_cancelled(), "sessB 的 id=1 不应被误取消");
    }
}
