//! OAuth 2.1 授权服务 + 受保护资源元数据（MCP 授权规范 2025-11-25）。
//!
//! 本进程同时充当授权服务器和资源服务器，让只接受标准 OAuth 的 MCP 客户端（如 Gemini
//! 关联应用）能够接入；静态 `api_key` 的接入方式保持不变。`[oauth] public_url` 留空时
//! 整套端点返回 404、已签发的令牌也不再被接受，行为与未加 OAuth 时完全一致。

use crate::auth::{auth_scheme_value, ct_eq};
use crate::mcp_http::SharedRuntime;
use axum::{
    body::Bytes,
    extract::{Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use nexus_core::atomic_write;
use nexus_core::trash::hash_bytes_sha256;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;
use tracing::{info, warn};

const AUTHORIZE_HTML: &str = include_str!("authorize.html");

/// 本服务唯一的作用域，对应 `/mcp` 上的工具调用权限
pub const SCOPE: &str = "mcp:tools";
/// 授权码有效期（一次性）
const CODE_TTL: Duration = Duration::from_secs(60);
/// 最多保留多少个动态注册的客户端；满了就淘汰没有刷新令牌的最旧者
const MAX_CLIENTS: usize = 200;
/// `/oauth/register` 限流窗口（防脚本高频刷注册反复重写令牌库）
const REGISTER_RATE_WINDOW: Duration = Duration::from_secs(60);
const REGISTER_RATE_MAX: usize = 20;
/// Google OAuth 回调域名，路径必须是 /r/<会话> 或 /a/<会话>
const GOOGLE_REDIRECT_HOSTS: [&str; 3] = [
    "oauth-redirect.googleusercontent.com",
    "oauth-redirect-sandbox.googleusercontent.com",
    "oauth-redirect-test.googleusercontent.com",
];
const GOOGLE_REDIRECT_PATH_PREFIXES: [&str; 2] = ["/r/", "/a/"];

// ---------------------------------------------------------------------------
// 令牌库
// ---------------------------------------------------------------------------

/// 动态注册的客户端（RFC 7591），随令牌库落盘
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientRecord {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    /// 仅私有客户端有值；公开客户端（只用 PKCE）为 None
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub scope: String,
    /// 注册时间（Unix 秒）
    #[serde(default)]
    pub created_at: i64,
}

/// 刷新令牌记录；access token 与授权码只放在内存里，重启即失效
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshRecord {
    pub client_id: String,
    pub scope: String,
    /// 过期时间（Unix 秒），每次刷新时顺延
    pub expires_at: i64,
}

#[derive(Default, Serialize, Deserialize)]
struct StoreFile {
    #[serde(default)]
    clients: HashMap<String, ClientRecord>,
    #[serde(default)]
    refresh_tokens: HashMap<String, RefreshRecord>,
}

#[derive(Clone)]
struct AccessRecord {
    client_id: String,
    expires_at: Instant,
}

#[derive(Clone)]
struct AuthCodeRecord {
    client_id: String,
    scope: String,
    redirect_uri: String,
    code_challenge: String,
    expires_at: Instant,
}

#[derive(Default)]
struct Inner {
    clients: HashMap<String, ClientRecord>,
    refresh_tokens: HashMap<String, RefreshRecord>,
    access_tokens: HashMap<String, AccessRecord>,
    codes: HashMap<String, AuthCodeRecord>,
    register_hits: VecDeque<Instant>,
}

impl Inner {
    fn prune(&mut self) {
        let now = Instant::now();
        let now_unix = unix_now();
        self.codes.retain(|_, c| c.expires_at > now);
        self.access_tokens.retain(|_, a| a.expires_at > now);
        self.refresh_tokens
            .retain(|_, r| r.expires_at > now_unix);
    }
}

pub struct OAuthService {
    store_path: PathBuf,
    inner: Mutex<Inner>,
}

impl OAuthService {
    pub fn new(store_path: PathBuf) -> Self {
        let (clients, refresh_tokens) = match std::fs::read(&store_path) {
            Ok(bytes) => match serde_json::from_slice::<StoreFile>(&bytes) {
                Ok(f) => (f.clients, f.refresh_tokens),
                Err(e) => {
                    warn!(path = %store_path.display(), error = %e, "OAuth 令牌库解析失败，按空库启动");
                    Default::default()
                }
            },
            Err(_) => Default::default(),
        };
        info!(
            path = %store_path.display(),
            clients = clients.len(),
            refresh_tokens = refresh_tokens.len(),
            "OAuth 令牌库已加载"
        );
        Self {
            store_path,
            inner: Mutex::new(Inner {
                clients,
                refresh_tokens,
                ..Default::default()
            }),
        }
    }

    /// access token 是否有效（存在且未过期；热路径仅检查单条记录，不做全量 prune 降低锁竞争）
    pub fn is_valid_access(&self, token: &str) -> bool {
        let key = token_hash(token);
        let now = Instant::now();
        let mut inner = self.lock();
        match inner.access_tokens.get(&key) {
            Some(rec) if rec.expires_at > now => true,
            Some(_) => {
                inner.access_tokens.remove(&key);
                false
            }
            None => false,
        }
    }

    /// 检查并记录 `/oauth/register` 滑动窗口速率，超限返回 false
    fn allow_register(&self) -> bool {
        let now = Instant::now();
        let mut inner = self.lock();
        while let Some(&front) = inner.register_hits.front() {
            if now.duration_since(front) > REGISTER_RATE_WINDOW {
                inner.register_hits.pop_front();
            } else {
                break;
            }
        }
        if inner.register_hits.len() >= REGISTER_RATE_MAX {
            return false;
        }
        inner.register_hits.push_back(now);
        true
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 只把客户端和刷新令牌落盘（access token / 授权码重启后本来就该失效），文件里只有令牌的 SHA-256
    fn persist(&self, inner: &Inner) {
        let file = StoreFile {
            clients: inner.clients.clone(),
            refresh_tokens: inner.refresh_tokens.clone(),
        };
        let bytes = match serde_json::to_vec_pretty(&file) {
            Ok(b) => b,
            Err(e) => {
                warn!(error = %e, "OAuth 令牌库序列化失败");
                return;
            }
        };
        if let Some(parent) = self.store_path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    warn!(path = %parent.display(), error = %e, "OAuth 令牌库目录创建失败");
                    return;
                }
            }
        }
        if let Err(e) = atomic_write(&self.store_path, &bytes) {
            warn!(path = %self.store_path.display(), error = %e, "OAuth 令牌库写入失败（重启后新签发的刷新令牌会丢失）");
        }
    }

    /// access token 只有 mcp:tools 一种权限范围，所以不再逐条记录 scope
    fn insert_access(&self, inner: &mut Inner, client_id: &str, ttl: Duration) -> String {
        let token = random_token("oa_");
        inner.access_tokens.insert(
            token_hash(&token),
            AccessRecord {
                client_id: client_id.to_string(),
                expires_at: Instant::now() + ttl,
            },
        );
        token
    }

    fn insert_refresh(&self, inner: &mut Inner, client_id: &str, scope: &str, ttl: Duration) -> String {
        let token = random_token("or_");
        inner.refresh_tokens.insert(
            token_hash(&token),
            RefreshRecord {
                client_id: client_id.to_string(),
                scope: scope.to_string(),
                expires_at: unix_now() + ttl.as_secs() as i64,
            },
        );
        token
    }
}

// ---------------------------------------------------------------------------
// 路由
// ---------------------------------------------------------------------------

/// 挂在 `/mcp` 同一端口、鉴权中间件之外的一组端点；只做 Host 白名单校验（防 DNS Rebinding）
pub fn router(runtime: SharedRuntime) -> Router<SharedRuntime> {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server_metadata),
        )
        .route("/.well-known/openid-configuration", get(authorization_server_metadata))
        .route("/oauth/register", post(register))
        .route("/oauth/authorize", get(authorize_form).post(authorize_submit))
        .route("/oauth/token", post(token))
        .route("/oauth/revoke", post(revoke))
        .route_layer(middleware::from_fn_with_state(
            runtime,
            crate::auth::host_middleware,
        ))
        // 访问日志放在最外层：被 Host 白名单拒绝的请求也要记下来
        .route_layer(middleware::from_fn(trace_middleware))
}

/// 访问日志：方法、路径、参数摘要、状态码、耗时、User-Agent，用来排查客户端（如 Gemini）
/// 卡在授权流程的哪一步。query 里的值只保留前 60 个字符，请求体（含令牌、密钥、授权码）不记录。
async fn trace_middleware(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = summarize_query(req.uri().query());
    let user_agent = crate::auth::user_agent(req.headers());
    let started = Instant::now();
    let response = next.run(req).await;
    info!(
        method = %method,
        path = %path,
        query = %query,
        status = response.status().as_u16(),
        ms = started.elapsed().as_millis() as u64,
        ua = %user_agent,
        "请求"
    );
    response
}

/// query / 表单参数的摘要：`k=前 60 个字符`，不保留重复键的顺序以外的信息
fn summarize_query(query: Option<&str>) -> String {
    let Some(query) = query else {
        return String::new();
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let decoded = percent_decode(value);
            let mut shown: String = decoded.chars().take(60).collect();
            if decoded.chars().count() > 60 {
                shown.push('…');
            }
            format!("{key}={shown}")
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// OAuth 已启用时返回 (对外地址, `/mcp` 资源地址)
async fn oauth_urls(runtime: &SharedRuntime) -> Option<(String, String)> {
    let cfg = runtime.config.read().await;
    let base = cfg.oauth.base_url()?;
    Some((base.clone(), format!("{base}/mcp")))
}

fn cached_json(v: Value) -> Response {
    ([(header::CACHE_CONTROL, "max-age=60")], Json(v)).into_response()
}

async fn protected_resource_metadata(State(runtime): State<SharedRuntime>) -> Response {
    let Some((base, resource)) = oauth_urls(&runtime).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let resource_name = runtime.config.read().await.server.display_name();
    cached_json(json!({
        "resource": resource,
        "authorization_servers": [base],
        "bearer_methods_supported": ["header"],
        "scopes_supported": [SCOPE],
        "resource_name": resource_name,
    }))
}

async fn authorization_server_metadata(State(runtime): State<SharedRuntime>) -> Response {
    let Some((base, _)) = oauth_urls(&runtime).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    cached_json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "revocation_endpoint": format!("{base}/oauth/revoke"),
        "scopes_supported": [SCOPE],
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
        "revocation_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
    }))
}

// ---------------------------------------------------------------------------
// 动态客户端注册（RFC 7591）
// ---------------------------------------------------------------------------

async fn register(State(runtime): State<SharedRuntime>, body: Bytes) -> Response {
    if oauth_urls(&runtime).await.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if !runtime.oauth.allow_register() {
        warn!("OAuth 客户端注册频率超限，已拒绝");
        return OAuthError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "temporarily_unavailable",
            "客户端注册过于频繁，请一分钟后重试",
        )
        .into_response();
    }
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            warn!(error = %e, body_bytes = body.len(), "OAuth 注册请求不是合法 JSON");
            return OAuthError::bad_request(
                "invalid_client_metadata",
                format!("请求体不是合法的 JSON: {e}"),
            )
            .into_response();
        }
    };
    match register_client(&runtime, &req) {
        Ok(v) => (
            StatusCode::CREATED,
            [(header::CACHE_CONTROL, "no-store")],
            Json(v),
        )
            .into_response(),
        Err(e) => {
            warn!(error = e.error, description = %e.description, "OAuth 客户端注册被拒绝");
            e.into_response()
        }
    }
}

fn register_client(runtime: &SharedRuntime, req: &Value) -> Result<Value, OAuthError> {
    let Some(obj) = req.as_object() else {
        return Err(OAuthError::bad_request(
            "invalid_client_metadata",
            "请求体必须是 JSON 对象",
        ));
    };
    let metadata = |msg: &str| OAuthError::bad_request("invalid_client_metadata", msg);
    info!(
        fields = ?obj.keys().collect::<Vec<_>>(),
        client_name = ?single_string(obj.get("client_name")),
        grant_types = ?string_list(obj.get("grant_types")),
        response_types = ?string_list(obj.get("response_types")),
        token_endpoint_auth_method = ?single_string(obj.get("token_endpoint_auth_method")),
        scope = ?single_string(obj.get("scope")),
        "OAuth 注册请求"
    );

    let redirect_uris = string_list(obj.get("redirect_uris")).unwrap_or_default();
    if redirect_uris.is_empty() || redirect_uris.len() > 10 {
        return Err(OAuthError::bad_request(
            "invalid_redirect_uri",
            "redirect_uris 必须包含 1 到 10 个回调地址",
        ));
    }
    for uri in &redirect_uris {
        if !is_allowed_redirect(uri) {
            return Err(OAuthError::bad_request(
                "invalid_redirect_uri",
                format!("redirect_uri 不在允许范围内（仅限本机回环地址或 Google 官方回调域名）: {uri}"),
            ));
        }
    }
    if let Some(grants) = string_list(obj.get("grant_types")) {
        if !grants.iter().any(|g| g == "authorization_code") {
            return Err(metadata("仅支持 authorization_code 授权类型"));
        }
    }
    if let Some(types) = string_list(obj.get("response_types")) {
        if !types.iter().any(|t| t == "code") {
            return Err(metadata("仅支持 code 响应类型"));
        }
    }
    let auth_method = single_string(obj.get("token_endpoint_auth_method"))
        .unwrap_or_else(|| "none".to_string());
    if !matches!(
        auth_method.as_str(),
        "none" | "client_secret_post" | "client_secret_basic"
    ) {
        return Err(metadata(&format!(
            "不支持的 token_endpoint_auth_method: {auth_method}"
        )));
    }
    let client_name = single_string(obj.get("client_name"))
        .map(|s| s.trim().chars().take(120).collect::<String>())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "未命名 MCP 客户端".to_string());

    let record = ClientRecord {
        client_id: random_token("client_"),
        client_name,
        redirect_uris,
        // 只有声明要用密钥的客户端才签发密钥；公开客户端靠 PKCE 保护
        client_secret: (auth_method != "none").then(|| random_token("osec_")),
        scope: single_string(obj.get("scope")).unwrap_or_else(|| SCOPE.to_string()),
        created_at: unix_now(),
    };

    let mut inner = runtime.oauth.lock();
    if inner.clients.len() >= MAX_CLIENTS && !evict_stale_client(&mut inner) {
        return Err(metadata(&format!(
            "已注册的 OAuth 客户端达到上限 {MAX_CLIENTS} 个，请删除不再使用的关联后重试"
        )));
    }
    let mut response = json!({
        "client_id": record.client_id,
        "client_id_issued_at": record.created_at,
        "client_secret": record.client_secret,
        "client_secret_expires_at": record.client_secret.as_ref().map(|_| 0),
        "client_name": record.client_name,
        "redirect_uris": record.redirect_uris,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": auth_method,
        "scope": SCOPE,
    });
    // 公开客户端不返回密钥字段（RFC 7591 里它们是可选的，给 null 反而不规范）
    if record.client_secret.is_none() {
        if let Some(obj) = response.as_object_mut() {
            obj.remove("client_secret");
            obj.remove("client_secret_expires_at");
        }
    }
    info!(client = %record.client_name, redirect_uris = ?record.redirect_uris, "OAuth 客户端注册");
    inner.clients.insert(record.client_id.clone(), record);
    runtime.oauth.persist(&inner);
    drop(inner);
    Ok(response)
}

/// 淘汰一个没有任何刷新令牌的最旧客户端；没有可淘汰的返回 false
fn evict_stale_client(inner: &mut Inner) -> bool {
    let live: HashSet<&str> = inner
        .refresh_tokens
        .values()
        .map(|r| r.client_id.as_str())
        .collect();
    let victim = inner
        .clients
        .values()
        .filter(|c| !live.contains(c.client_id.as_str()))
        .min_by_key(|c| c.created_at)
        .map(|c| c.client_id.clone());
    match victim {
        Some(id) => {
            inner.clients.remove(&id);
            inner.access_tokens.retain(|_, a| a.client_id != id);
            true
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// 授权端点
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
struct AuthorizeParams {
    response_type: Option<String>,
    client_id: Option<String>,
    redirect_uri: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    #[serde(default)]
    resource: Option<String>,
    /// 仅授权页提交时携带
    #[serde(default)]
    api_key: Option<String>,
}

impl AuthorizeParams {
    fn from_form(form: &HashMap<String, String>) -> Self {
        let get = |k: &str| form.get(k).cloned().filter(|s| !s.is_empty());
        Self {
            response_type: get("response_type"),
            client_id: get("client_id"),
            redirect_uri: get("redirect_uri"),
            state: form.get("state").cloned(),
            scope: get("scope"),
            code_challenge: get("code_challenge"),
            code_challenge_method: get("code_challenge_method"),
            resource: get("resource"),
            api_key: get("api_key"),
        }
    }
}

/// 校验通过的授权请求
struct Authorized {
    client: ClientRecord,
    redirect_uri: String,
    state: Option<String>,
    code_challenge: String,
    params: AuthorizeParams,
}

enum AuthzError {
    /// 请求本身不合法，且还没法安全重定向（RFC 6749 §4.1.2.1），直接给用户看错误页
    Page(String),
    /// `redirect_uri` 已对照注册值校验过，可以把错误带回客户端
    Redirect {
        redirect_uri: String,
        state: Option<String>,
        error: &'static str,
        description: String,
    },
}

fn validate_authorize(
    runtime: &SharedRuntime,
    q: &AuthorizeParams,
    base: &str,
) -> Result<Authorized, AuthzError> {
    let page = AuthzError::Page;
    if q.response_type.as_deref() != Some("code") {
        return Err(page("response_type 必须为 code".to_string()));
    }
    let Some(client_id) = q.client_id.as_deref().filter(|s| !s.is_empty()) else {
        return Err(page("缺少 client_id".to_string()));
    };
    let Some(redirect_uri) = q.redirect_uri.as_deref().filter(|s| !s.is_empty()) else {
        return Err(page("缺少 redirect_uri".to_string()));
    };
    if !is_allowed_redirect(redirect_uri) {
        return Err(page("redirect_uri 不在允许范围内".to_string()));
    }
    let client = runtime
        .oauth
        .lock()
        .clients
        .get(client_id)
        .cloned()
        .ok_or_else(|| page("client_id 未注册，请先完成动态客户端注册".to_string()))?;
    if !client.redirect_uris.iter().any(|r| r == redirect_uri) {
        return Err(page("redirect_uri 与该客户端注册的地址不一致".to_string()));
    }
    let redirect_uri = redirect_uri.to_string();
    let state = q.state.clone();

    let Some(code_challenge) = q.code_challenge.as_deref().filter(|c| valid_challenge(c)) else {
        return Err(redirect_error(
            &redirect_uri,
            &state,
            "invalid_request",
            "缺少 code_challenge 或格式不合法（PKCE S256）",
        ));
    };
    if q.code_challenge_method.as_deref() != Some("S256") {
        return Err(redirect_error(
            &redirect_uri,
            &state,
            "invalid_request",
            "仅支持 PKCE S256（code_challenge_method=S256）",
        ));
    }
    if let Some(resource) = q.resource.as_deref().filter(|r| !r.is_empty()) {
        let origin = base.trim_end_matches('/');
        let resource = resource.trim_end_matches('/');
        if resource != origin && resource != format!("{origin}/mcp") {
            return Err(redirect_error(
                &redirect_uri,
                &state,
                "invalid_target",
                "resource 与本服务不匹配",
            ));
        }
    }

    Ok(Authorized {
        client,
        redirect_uri,
        state,
        code_challenge: code_challenge.to_string(),
        params: q.clone(),
    })
}

fn redirect_error(
    redirect_uri: &str,
    state: &Option<String>,
    error: &'static str,
    description: &str,
) -> AuthzError {
    AuthzError::Redirect {
        redirect_uri: redirect_uri.to_string(),
        state: state.clone(),
        error,
        description: description.to_string(),
    }
}

/// 拼出带 query 的回调地址；RFC 6749 §3.1.2 要求保留 redirect_uri 自带的 query
fn redirect_to(
    redirect_uri: &str,
    state: Option<&str>,
    code: Option<&str>,
    error: Option<(&str, &str)>,
) -> Response {
    let mut params: Vec<(String, String)> = Vec::new();
    if let Some(code) = code {
        params.push(("code".to_string(), code.to_string()));
    }
    if let Some((error, description)) = error {
        params.push(("error".to_string(), error.to_string()));
        params.push(("error_description".to_string(), description.to_string()));
    }
    if let Some(state) = state {
        params.push(("state".to_string(), state.to_string()));
    }
    let query: Vec<String> = params
        .iter()
        .map(|(k, v)| format!("{}={}", k, percent_encode(v)))
        .collect();
    let separator = if redirect_uri.contains('?') { '&' } else { '?' };
    let location = format!("{redirect_uri}{separator}{}", query.join("&"));
    match HeaderValue::from_str(&location) {
        Ok(value) => ([(header::LOCATION, value)], StatusCode::SEE_OTHER).into_response(),
        Err(_) => error_page(StatusCode::BAD_REQUEST, "无法构造重定向地址"),
    }
}

async fn authorize_form(State(runtime): State<SharedRuntime>, Query(q): Query<AuthorizeParams>) -> Response {
    let Some((base, _)) = oauth_urls(&runtime).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let server_name = runtime.config.read().await.server.display_name();
    match validate_authorize(&runtime, &q, &base) {
        Ok(req) => {
            info!(client = %req.client.client_name, redirect_uri = %req.redirect_uri, "打开 OAuth 授权页");
            authorize_page(&req, &server_name, None)
        }
        Err(AuthzError::Page(msg)) => {
            warn!(reason = %msg, client_id = ?q.client_id, "OAuth 授权请求无效，显示错误页");
            error_page(StatusCode::BAD_REQUEST, &msg)
        }
        Err(AuthzError::Redirect { redirect_uri, state, error, description }) => {
            warn!(error, description = %description, redirect_uri = %redirect_uri, "OAuth 授权请求被拒，错误带回客户端");
            redirect_to(&redirect_uri, state.as_deref(), None, Some((error, &description)))
        }
    }
}

/// 授权页表单提交：校验 API Key 后签发授权码并跳回客户端
async fn authorize_submit(State(runtime): State<SharedRuntime>, body: Bytes) -> Response {
    let Some((base, _)) = oauth_urls(&runtime).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let form = parse_urlencoded(&String::from_utf8_lossy(&body));
    let q = AuthorizeParams::from_form(&form);
    let req = match validate_authorize(&runtime, &q, &base) {
        Ok(req) => req,
        Err(AuthzError::Page(msg)) => {
            warn!(reason = %msg, client_id = ?q.client_id, "OAuth 授权页提交无效");
            return error_page(StatusCode::BAD_REQUEST, &msg);
        }
        Err(AuthzError::Redirect { redirect_uri, state, error, description }) => {
            warn!(error, description = %description, "OAuth 授权页提交被拒，错误带回客户端");
            return redirect_to(&redirect_uri, state.as_deref(), None, Some((error, &description)));
        }
    };
    info!(client = %req.client.client_name, "收到 OAuth 授权页提交");

    let (expected, server_name) = {
        let cfg = runtime.config.read().await;
        (cfg.server.api_key.clone(), cfg.server.display_name())
    };
    let provided = q.api_key.as_deref().unwrap_or("").trim();
    if provided.is_empty() || !ct_eq(provided, &expected) {
        warn!(client = %req.client.client_name, "OAuth 授权被拒绝：API Key 不正确");
        return authorize_page(
            &req,
            &server_name,
            Some("API Key 不正确，请到桌面控制台复制后重新粘贴。"),
        );
    }

    let code = random_token("oc_");
    {
        let mut inner = runtime.oauth.lock();
        inner.prune();
        inner.codes.insert(
            token_hash(&code),
            AuthCodeRecord {
                client_id: req.client.client_id.clone(),
                scope: SCOPE.to_string(),
                redirect_uri: req.redirect_uri.clone(),
                code_challenge: req.code_challenge.clone(),
                expires_at: Instant::now() + CODE_TTL,
            },
        );
    }
    info!(client = %req.client.client_name, "OAuth 授权成功，已签发授权码");
    redirect_to(&req.redirect_uri, req.state.as_deref(), Some(&code), None)
}

/// 授权页；带 error 时以 400 重新显示（表单提交失败）
fn authorize_page(req: &Authorized, server_name: &str, error: Option<&str>) -> Response {
    let status = if error.is_some() {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    let p = &req.params;
    let mut fields = String::new();
    for (name, value) in [
        ("response_type", p.response_type.as_deref()),
        ("client_id", p.client_id.as_deref()),
        ("redirect_uri", p.redirect_uri.as_deref()),
        ("state", p.state.as_deref()),
        ("scope", p.scope.as_deref()),
        ("code_challenge", p.code_challenge.as_deref()),
        ("code_challenge_method", p.code_challenge_method.as_deref()),
        ("resource", p.resource.as_deref()),
    ] {
        if let Some(value) = value {
            fields.push_str(&format!(
                "<input type=\"hidden\" name=\"{name}\" value=\"{}\" />\n",
                html_escape(value)
            ));
        }
    }
    let error_block = match error {
        Some(msg) => format!("<div class=\"error\">{}</div>\n", html_escape(msg)),
        None => String::new(),
    };
    let html = AUTHORIZE_HTML
        .replace("{{SERVER_NAME}}", &html_escape(server_name))
        .replace("{{CLIENT_NAME}}", &html_escape(&req.client.client_name))
        .replace("{{REDIRECT_URI}}", &html_escape(&req.redirect_uri))
        .replace("{{FIELDS}}", &fields)
        .replace("{{ERROR}}", &error_block);
    html_response(Html(html), status)
}

/// 注意 CSP 里不能有 `form-action`：Chromium 会用它检查表单提交之后的重定向，
/// `'self'` 会把授权完成后的 303 跳转（到客户端的回调地址，如 Google 的中转页）静默拦掉，
/// 页面上表现为"点了授权没反应"。表单提交目标由页面自身写死为 /oauth/authorize，不需要这条规则。
fn html_response(body: Html<String>, status: StatusCode) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
            ),
        ],
        body,
    )
        .into_response()
}

fn error_page(status: StatusCode, msg: &str) -> Response {
    let html = format!(
        "<!DOCTYPE html><html lang=\"zh-CN\"><head><meta charset=\"UTF-8\"><title>授权请求无效</title>\
<style>body{{font-family:'Segoe UI','Microsoft YaHei',sans-serif;background:#0f1117;color:#e6eaf2;\
margin:0;padding:60px 20px;display:flex;justify-content:center}}\
.card{{max-width:520px;background:#181c26;border:1px solid #2a3040;border-radius:12px;padding:24px}}\
h1{{font-size:18px;margin:0 0 10px}}p{{font-size:14px;line-height:1.6;color:#b8c0d0}}</style></head>\
<body><div class=\"card\"><h1>授权请求无效</h1><p>{}</p></div></body></html>",
        html_escape(msg)
    );
    html_response(Html(html), status)
}

// ---------------------------------------------------------------------------
// 令牌端点
// ---------------------------------------------------------------------------

fn token_success(v: Value) -> Response {
    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
        ],
        Json(v),
    )
        .into_response()
}

async fn token(State(runtime): State<SharedRuntime>, headers: HeaderMap, body: Bytes) -> Response {
    let Some((base, resource)) = oauth_urls(&runtime).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (access_ttl, refresh_ttl) = {
        let cfg = runtime.config.read().await;
        (
            Duration::from_secs(cfg.oauth.access_token_ttl_secs.max(60)),
            Duration::from_secs(cfg.oauth.refresh_token_ttl_secs.max(3600)),
        )
    };
    let form = match parse_body(&headers, &body) {
        Ok(f) => f,
        Err(e) => {
            warn!(error = e.error, description = %e.description, "OAuth 令牌请求体无法解析");
            return e.into_response();
        }
    };
    // 只记录请求的形状，不记录令牌 / 授权码 / 密钥本身
    let grant_type = form.get("grant_type").cloned().unwrap_or_default();
    let client_auth = if auth_scheme_value(&headers, "Basic").is_some() {
        "basic"
    } else if form.contains_key("client_secret") {
        "post"
    } else {
        "none"
    };
    let fields: Vec<&String> = form.keys().collect();
    let mut inner = runtime.oauth.lock();
    match exchange_tokens(
        &runtime.oauth,
        &mut inner,
        &headers,
        &form,
        (&base, &resource),
        (access_ttl, refresh_ttl),
    ) {
        Ok(v) => token_success(v),
        Err(e) => {
            warn!(
                grant_type = %grant_type,
                client_auth,
                fields = ?fields,
                error = e.error,
                description = %e.description,
                "OAuth 令牌请求被拒绝"
            );
            e.into_response()
        }
    }
}

fn exchange_tokens(
    svc: &OAuthService,
    inner: &mut Inner,
    headers: &HeaderMap,
    form: &HashMap<String, String>,
    (base, resource): (&str, &str),
    (access_ttl, refresh_ttl): (Duration, Duration),
) -> Result<Value, OAuthError> {
    if let Some(r) = form.get("resource").filter(|r| !r.is_empty()) {
        let r = r.trim_end_matches('/');
        if r != resource && r != base {
            return Err(OAuthError::bad_request(
                "invalid_target",
                "resource 与本服务不匹配",
            ));
        }
    }
    let client = authenticate_client(inner, headers, form)?;
    let grant = form.get("grant_type").map(String::as_str);

    match grant {
        Some("authorization_code") => {
            let code = form
                .get("code")
                .filter(|c| !c.is_empty())
                .ok_or_else(|| invalid_request("缺少 code"))?;
            // 授权码一次性：先取走，之后任何校验失败都不能重放
            let issued = inner
                .codes
                .remove(&token_hash(code))
                .ok_or_else(|| invalid_grant("授权码无效、已使用或已过期"))?;
            if issued.expires_at <= Instant::now() {
                return Err(invalid_grant("授权码已过期"));
            }
            if issued.client_id != client.client_id {
                return Err(invalid_grant("授权码不属于该客户端"));
            }
            if form.get("redirect_uri").map(String::as_str) != Some(issued.redirect_uri.as_str()) {
                return Err(invalid_grant("redirect_uri 与授权请求不一致"));
            }
            let verifier = form
                .get("code_verifier")
                .map(String::as_str)
                .filter(|v| valid_verifier(v))
                .ok_or_else(|| {
                    invalid_request("缺少 code_verifier 或格式不合法（43–128 位 [A-Za-z0-9-._~]）")
                })?;
            if !pkce_matches(verifier, &issued.code_challenge) {
                return Err(invalid_grant("PKCE 校验失败"));
            }
            inner.prune();
            let access = svc.insert_access(inner, &client.client_id, access_ttl);
            let refresh = svc.insert_refresh(inner, &client.client_id, &issued.scope, refresh_ttl);
            svc.persist(inner);
            info!(client = %client.client_name, "OAuth 授权码已换取令牌");
            Ok(json!({
                "access_token": access,
                "token_type": "Bearer",
                "expires_in": access_ttl.as_secs(),
                "refresh_token": refresh,
                "scope": issued.scope,
            }))
        }
        Some("refresh_token") => {
            let refresh = form
                .get("refresh_token")
                .filter(|t| !t.is_empty())
                .ok_or_else(|| invalid_request("缺少 refresh_token"))?;
            let key = token_hash(refresh);
            inner.prune();
            let record = inner
                .refresh_tokens
                .get(&key)
                .cloned()
                .ok_or_else(|| invalid_grant("刷新令牌无效或已过期"))?;
            if record.client_id != client.client_id {
                return Err(invalid_grant("刷新令牌不属于该客户端"));
            }
            // 不轮换：沿用同一个 refresh token，只顺延有效期（Gemini 关联应用要求"持久关联"）
            if let Some(r) = inner.refresh_tokens.get_mut(&key) {
                r.expires_at = unix_now() + refresh_ttl.as_secs() as i64;
            }
            let access = svc.insert_access(inner, &client.client_id, access_ttl);
            svc.persist(inner);
            Ok(json!({
                "access_token": access,
                "token_type": "Bearer",
                "expires_in": access_ttl.as_secs(),
                "refresh_token": refresh,
                "scope": record.scope,
            }))
        }
        Some(other) => Err(OAuthError::bad_request(
            "unsupported_grant_type",
            format!("不支持的 grant_type: {other}"),
        )),
        None => Err(invalid_request("缺少 grant_type")),
    }
}

/// 校验客户端身份：Basic 头或表单里的 client_id / client_secret；公开客户端只认 client_id
fn authenticate_client(
    inner: &Inner,
    headers: &HeaderMap,
    form: &HashMap<String, String>,
) -> Result<ClientRecord, OAuthError> {
    let rejected = || OAuthError::new(StatusCode::UNAUTHORIZED, "invalid_client", "客户端身份校验失败");
    let (client_id, secret) = if let Some(encoded) = auth_scheme_value(headers, "Basic") {
        let decoded = STANDARD
            .decode(encoded)
            .or_else(|_| URL_SAFE_NO_PAD.decode(encoded))
            .map_err(|_| rejected())?;
        let text = String::from_utf8(decoded).map_err(|_| rejected())?;
        let (id, secret) = text.split_once(':').ok_or_else(rejected)?;
        (id.to_string(), (!secret.is_empty()).then(|| secret.to_string()))
    } else {
        (
            form.get("client_id").cloned().unwrap_or_default(),
            form.get("client_secret").filter(|s| !s.is_empty()).cloned(),
        )
    };
    if client_id.is_empty() {
        return Err(rejected());
    }
    let client = inner.clients.get(&client_id).cloned().ok_or_else(rejected)?;
    let presented = secret.as_deref().unwrap_or("");
    match client.client_secret.as_deref() {
        None if presented.is_empty() => Ok(client),
        None => Err(rejected()),
        Some(stored) if ct_eq(presented, stored) => Ok(client),
        Some(_) => Err(rejected()),
    }
}

// ---------------------------------------------------------------------------
// 吊销端点（RFC 7009）
// ---------------------------------------------------------------------------

async fn revoke(State(runtime): State<SharedRuntime>, headers: HeaderMap, body: Bytes) -> Response {
    if oauth_urls(&runtime).await.is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let form = match parse_body(&headers, &body) {
        Ok(f) => f,
        Err(e) => return e.into_response(),
    };
    let mut inner = runtime.oauth.lock();
    // 先验客户端身份，令牌不属于该客户端则拒绝
    let client = match authenticate_client(&inner, &headers, &form) {
        Ok(c) => c,
        Err(e) => {
            warn!(error = e.error, description = %e.description, fields = ?form.keys().collect::<Vec<_>>(), "OAuth 吊销请求被拒绝");
            return e.into_response();
        }
    };
    let Some(token) = form.get("token").filter(|t| !t.is_empty()) else {
        warn!("OAuth 吊销请求缺少 token");
        return invalid_request("缺少 token").into_response();
    };
    let key = token_hash(token);
    let wrong_owner = || OAuthError::new(StatusCode::UNAUTHORIZED, "invalid_client", "令牌不属于该客户端");

    if let Some(record) = inner.refresh_tokens.get(&key) {
        if record.client_id != client.client_id {
            warn!(client = %client.client_name, "OAuth 吊销被拒绝：刷新令牌属于其他客户端");
            return wrong_owner().into_response();
        }
        // 吊销刷新令牌时连带作废该客户端由此签发的 access token
        inner.refresh_tokens.remove(&key);
        inner
            .access_tokens
            .retain(|_, a| a.client_id != client.client_id);
        runtime.oauth.persist(&inner);
        info!(client = %client.client_name, "OAuth 刷新令牌已吊销");
    } else if let Some(record) = inner.access_tokens.get(&key) {
        if record.client_id != client.client_id {
            warn!(client = %client.client_name, "OAuth 吊销被拒绝：access token 属于其他客户端");
            return wrong_owner().into_response();
        }
        inner.access_tokens.remove(&key);
        info!(client = %client.client_name, "OAuth access token 已吊销");
    } else {
        info!(client = %client.client_name, "OAuth 吊销：令牌未知（按 RFC 7009 仍返回 200）");
    }
    // 未知令牌也按成功处理（RFC 7009 §2.2）
    StatusCode::OK.into_response()
}

// ---------------------------------------------------------------------------
// 校验与编码辅助
// ---------------------------------------------------------------------------

struct OAuthError {
    status: StatusCode,
    error: &'static str,
    description: String,
}

impl OAuthError {
    fn new(status: StatusCode, error: &'static str, description: impl Into<String>) -> Self {
        Self {
            status,
            error,
            description: description.into(),
        }
    }

    fn bad_request(error: &'static str, description: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, error, description)
    }
}

impl IntoResponse for OAuthError {
    fn into_response(self) -> Response {
        let used_basic = self.error == "invalid_client";
        let mut response = (
            self.status,
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::PRAGMA, "no-cache"),
            ],
            Json(json!({
                "error": self.error,
                "error_description": self.description,
            })),
        )
            .into_response();
        if used_basic {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Basic realm=\"NexusMCP\", charset=\"UTF-8\""),
            );
        }
        response
    }
}

fn invalid_request(msg: &str) -> OAuthError {
    OAuthError::bad_request("invalid_request", msg)
}

fn invalid_grant(msg: &str) -> OAuthError {
    OAuthError::bad_request("invalid_grant", msg)
}

/// 回调地址白名单：本机回环地址（RFC 8252 §7.3，mcp-remote 这类本地客户端用）
/// 或 Google 官方的 OAuth 回调域名（Gemini 关联应用用）
fn is_allowed_redirect(uri: &str) -> bool {
    if uri.is_empty()
        || uri.len() > 2048
        || !uri.is_ascii()
        || uri
            .chars()
            .any(|c| c.is_ascii_control() || c == ' ' || c == '\\')
    {
        return false;
    }
    let Some((scheme, rest)) = uri.split_once("://") else {
        return false;
    };
    let authority_end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    // 不允许 userinfo，也不允许 fragment
    if authority.contains('@') || tail.contains('#') {
        return false;
    }
    // 主机名部分；IPv6 字面量保留方括号
    let host = match authority.rfind(']') {
        Some(end) => &authority[..=end],
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    };
    match scheme {
        "http" => matches!(host, "127.0.0.1" | "[::1]") || host.eq_ignore_ascii_case("localhost"),
        "https" => {
            GOOGLE_REDIRECT_HOSTS
                .iter()
                .any(|h| authority.eq_ignore_ascii_case(h))
                && GOOGLE_REDIRECT_PATH_PREFIXES
                    .iter()
                    .any(|prefix| tail.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty()))
        }
        _ => false,
    }
}

/// RFC 7636：S256(verifier) 必须等于授权请求里的 challenge
fn pkce_matches(verifier: &str, challenge: &str) -> bool {
    let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    computed.as_bytes().ct_eq(challenge.as_bytes()).into()
}

fn is_pkce_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn valid_verifier(v: &str) -> bool {
    (43..=128).contains(&v.len()) && v.bytes().all(is_pkce_char)
}

fn valid_challenge(c: &str) -> bool {
    c.len() == 43 && c.bytes().all(is_pkce_char)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// query / x-www-form-urlencoded 的百分号编码
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.replace('+', " ").into_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(high * 16 + low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_urlencoded(s: &str) -> HashMap<String, String> {
    s.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

/// 令牌 / 吊销端点的请求体：标准是 x-www-form-urlencoded，顺手兼容 JSON 对象
fn parse_body(headers: &HeaderMap, body: &Bytes) -> Result<HashMap<String, String>, OAuthError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if content_type.starts_with("application/json") {
        let value: Value = serde_json::from_slice(body)
            .map_err(|_| invalid_request("请求体不是合法的 JSON"))?;
        let Some(obj) = value.as_object() else {
            return Err(invalid_request("请求体必须是 JSON 对象"));
        };
        return Ok(obj
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
            .collect());
    }
    let text = std::str::from_utf8(body).map_err(|_| invalid_request("请求体不是 UTF-8 文本"))?;
    Ok(parse_urlencoded(text))
}

fn string_list(v: Option<&Value>) -> Option<Vec<String>> {
    match v {
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(|i| i.as_str().map(str::to_string))
                .collect(),
        ),
        Some(Value::String(s)) => Some(vec![s.clone()]),
        _ => None,
    }
}

/// `client_name` 这类字段既可能是字符串，也可能是带语言标签的对象（取第一个字符串值）
fn single_string(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Object(map)) => map.values().find_map(|x| x.as_str().map(str::to_string)),
        _ => None,
    }
}

fn random_token(prefix: &str) -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes))
}

/// 令牌在内存和磁盘上都只以 SHA-256 的形式作键
fn token_hash(token: &str) -> String {
    hash_bytes_sha256(token.as_bytes())
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use http_body_util::BodyExt;
    use nexus_core::config::{FilesystemConfig, ServerConfig};
    use nexus_core::{
        AppConfig, OAuthConfig, PathGuard, ToolContext, ToolRegistry, TrashManager,
    };
    use nexus_tunnel_supervisor::{TunnelController, TunnelHooks};
    use std::path::Path;
    use std::sync::Arc;
    use tokio::sync::RwLock;
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;

    const API_KEY: &str = "test-api-key-0123456789abcdef";
    const BASE: &str = "http://127.0.0.1:18000";
    const GOOGLE_CALLBACK: &str = "https://oauth-redirect.googleusercontent.com/r/session-abc";

    // ---- 纯函数 ----

    #[test]
    fn redirect_allowlist() {
        for ok in [
            "https://oauth-redirect.googleusercontent.com/r/abc",
            "https://oauth-redirect-sandbox.googleusercontent.com/a/abc",
            "https://oauth-redirect-test.googleusercontent.com/r/abc?x=1",
            "http://127.0.0.1:3334/oauth/callback",
            "http://127.0.0.1/oauth/callback",
            "http://[::1]:3334/oauth/callback",
            "http://localhost:3334/oauth/callback",
        ] {
            assert!(is_allowed_redirect(ok), "应允许: {ok}");
        }
        for bad in [
            "",
            "https://evil.example/cb",
            "http://192.168.1.5/cb",
            "https://oauth-redirect.googleusercontent.com.evil.com/r/x",
            "https://oauth-redirect.googleusercontent.com/r",
            "https://oauth-redirect.googleusercontent.com/other/x",
            "https://user@oauth-redirect.googleusercontent.com/r/x",
            "https://oauth-redirect.googleusercontent.com/r/x#frag",
            "ftp://127.0.0.1/cb",
            "http://127.0.0.1.evil.com/cb",
            "http://127.0.0.1/c b",
        ] {
            assert!(!is_allowed_redirect(bad), "应拒绝: {bad}");
        }
    }

    #[test]
    fn pkce_and_encoding_helpers() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"; // RFC 7636 附录 B
        assert!(pkce_matches(
            verifier,
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        ));
        assert!(!pkce_matches("wrong", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
        assert!(valid_verifier(&"a".repeat(43)));
        assert!(!valid_verifier(&"a".repeat(42)));
        assert!(!valid_verifier(&"a".repeat(129)));
        assert!(!valid_verifier(&format!("{}+", "a".repeat(43))));

        assert_eq!(html_escape("<a href=\"x\">&'"), "&lt;a href=&quot;x&quot;&gt;&amp;&#39;");
        assert_eq!(percent_encode("a b&c=中"), "a%20b%26c%3D%E4%B8%AD");
        let form = parse_urlencoded("a=1&b=x+y&c=%E4%B8%AD%26&d&empty=");
        assert_eq!(form["a"], "1");
        assert_eq!(form["b"], "x y");
        assert_eq!(form["c"], "中&");
        assert_eq!(form["d"], "");
        assert_eq!(form["empty"], "");
    }

    // ---- 路由级测试的脚手架 ----

    fn test_runtime(dir: &Path, public_url: &str) -> SharedRuntime {
        let cfg = AppConfig {
            server: ServerConfig {
                name: String::new(),
                bind: "127.0.0.1:18000".into(),
                ui_bind: "127.0.0.1:18001".into(),
                api_key: API_KEY.into(),
                allowed_hosts: vec![
                    "127.0.0.1".into(),
                    "localhost".into(),
                    "mcp.test".into(),
                ],
                audit_log: None,
            },
            filesystem: FilesystemConfig {
                allowed_roots: vec![dir.to_path_buf()],
                read_only: false,
                max_read_bytes: 4096,
                allow_permanent_delete: false,
                trash: Default::default(),
                security: Default::default(),
            },
            autostart: false,
            tunnel: Default::default(),
            oauth: OAuthConfig {
                public_url: public_url.into(),
                token_store: dir.join("oauth_tokens.json"),
                ..Default::default()
            },
            exec: Default::default(),
            mcp_servers: Default::default(),
        };
        let guard =
            PathGuard::new(std::slice::from_ref(&dir.to_path_buf()), false, &cfg.filesystem.security)
                .unwrap();
        SharedRuntime {
            config_path: Arc::new(dir.join("config.toml")),
            config: Arc::new(RwLock::new(cfg)),
            tool_ctx: Arc::new(RwLock::new(ToolContext {
                path_guard: guard,
                trash: TrashManager::new(Default::default()),
                max_read_bytes: 4096,
                allow_permanent_delete: false,
                exec: Default::default(),
            })),
            registry: Arc::new(ToolRegistry::new()),
            exec_plugin: Arc::new(nexus_plugin_exec::ExecPlugin::new()),
            external_mcp: Arc::new(nexus_plugin_mcp::ExternalMcpManager::new()),
            // 不启动隧道：只借控制器让运行时结构完整
            tunnel: TunnelController::spawn(None, CancellationToken::new(), TunnelHooks::default()),
            oauth: Arc::new(OAuthService::new(dir.join("oauth_tokens.json"))),
            mcp_hub: Arc::new(crate::mcp_http::McpHub::new()),
        }
    }

    fn request(method: &str, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "127.0.0.1:18000")
            .body(Body::empty())
            .unwrap()
    }

    fn with_form(mut req: Request<Body>, form: impl Into<Body>) -> Request<Body> {
        req.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        *req.body_mut() = form.into();
        req
    }

    fn with_json(mut req: Request<Body>, v: Value) -> Request<Body> {
        req.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        *req.body_mut() = Body::from(v.to_string());
        req
    }

    fn with_bearer(mut req: Request<Body>, token: &str) -> Request<Body> {
        req.headers_mut()
            .insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        req
    }

    fn with_host(mut req: Request<Body>, host: &'static str) -> Request<Body> {
        req.headers_mut()
            .insert(header::HOST, HeaderValue::from_static(host));
        req
    }

    fn as_json(body: &[u8]) -> Value {
        serde_json::from_slice(body).unwrap_or(Value::Null)
    }

    async fn send(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let response = app.clone().oneshot(req).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, body.to_vec())
    }

    fn pkce(verifier: &str) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
    }

    /// 走一遍授权页表单：注册客户端 → 提交授权参数 + API Key → 返回 (client_id, verifier, 授权码)
    async fn authorize(app: &Router, redirect_uri: &str) -> (String, String, String) {
        let (status, _, body) = send(
            app,
            with_json(
                request("POST", "/oauth/register"),
                json!({
                    "client_name": "Gemini",
                    "redirect_uris": [redirect_uri],
                    "token_endpoint_auth_method": "none",
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{}", as_json(&body));
        let registered = as_json(&body);
        assert!(registered.get("client_secret").is_none(), "公开客户端不应返回密钥字段");
        assert_eq!(registered["token_endpoint_auth_method"], "none");
        let client_id = registered["client_id"].as_str().unwrap().to_string();

        let verifier = "k".repeat(64);
        let form = format!(
            "response_type=code&client_id={client_id}&redirect_uri={}&state=st-1\
&code_challenge={}&code_challenge_method=S256&resource={BASE}/mcp&api_key={API_KEY}",
            percent_encode(redirect_uri),
            pkce(&verifier)
        );
        let (status, headers, _) = send(app, with_form(request("POST", "/oauth/authorize"), form)).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "授权页应跳回客户端");
        let location = headers.get(header::LOCATION).unwrap().to_str().unwrap();
        assert!(location.starts_with(&format!("{redirect_uri}?code=")), "{location}");
        assert!(location.ends_with("&state=st-1"), "{location}");
        let code = location
            .split("code=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .to_string();
        (client_id, verifier, code)
    }

    async fn exchange(app: &Router, code: &str, redirect_uri: &str, client_id: &str, verifier: &str) -> (StatusCode, Value) {
        let form = format!(
            "grant_type=authorization_code&code={code}&redirect_uri={}&client_id={client_id}&code_verifier={verifier}",
            percent_encode(redirect_uri)
        );
        let (status, _, body) = send(app, with_form(request("POST", "/oauth/token"), form)).await;
        (status, as_json(&body))
    }

    async fn ping(app: &Router, bearer: &str) -> (StatusCode, Value) {
        let req = with_json(
            with_bearer(request("POST", "/mcp"), bearer),
            json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
        );
        let (status, _, body) = send(app, req).await;
        (status, as_json(&body))
    }

    // ---- 完整流程 ----

    #[tokio::test]
    async fn full_oauth_flow_grants_mcp_access() {
        let dir = tempfile::tempdir().unwrap();
        let app = crate::mcp_http::build_mcp_router(test_runtime(dir.path(), BASE));

        // 1. 未带令牌访问 /mcp → 401 并带 WWW-Authenticate（客户端由此发现授权服务器）
        let (status, headers, _) = send(&app, request("GET", "/mcp")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let www = headers.get(header::WWW_AUTHENTICATE).unwrap().to_str().unwrap();
        assert!(www.starts_with("Bearer "), "{www}");
        assert!(
            www.contains(&format!(
                "resource_metadata=\"{BASE}/.well-known/oauth-protected-resource\""
            )),
            "{www}"
        );
        assert!(www.contains("scope=\"mcp:tools\""), "{www}");

        // 2. 发现：两个受保护资源地址 + 两个授权服务器地址都要可用
        for path in [
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-protected-resource/mcp",
        ] {
            let (status, _, body) = send(&app, request("GET", path)).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            let meta = as_json(&body);
            assert_eq!(meta["resource"], format!("{BASE}/mcp"));
            assert_eq!(meta["authorization_servers"][0], BASE);
        }
        for path in [
            "/.well-known/oauth-authorization-server",
            "/.well-known/openid-configuration",
        ] {
            let (status, _, body) = send(&app, request("GET", path)).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            let meta = as_json(&body);
            assert_eq!(meta["issuer"], BASE);
            assert_eq!(meta["authorization_endpoint"], format!("{BASE}/oauth/authorize"));
            assert_eq!(meta["token_endpoint"], format!("{BASE}/oauth/token"));
            assert_eq!(meta["registration_endpoint"], format!("{BASE}/oauth/register"));
            assert_eq!(meta["code_challenge_methods_supported"][0], "S256");
        }

        // 3. 注册 + 授权页（请求方名称与跳转地址要展示出来）
        let (status, _, body) = send(
            &app,
            with_json(
                request("POST", "/oauth/register"),
                json!({ "client_name": "Gemini <b>test</b>", "redirect_uris": [GOOGLE_CALLBACK] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let client_id = as_json(&body)["client_id"].as_str().unwrap().to_string();
        let verifier = "v".repeat(64);
        let authorize_url = format!(
            "/oauth/authorize?response_type=code&client_id={client_id}&redirect_uri={}&code_challenge={}&code_challenge_method=S256",
            percent_encode(GOOGLE_CALLBACK),
            pkce(&verifier)
        );
        let (status, headers, page) = send(&app, request("GET", &authorize_url)).await;
        assert_eq!(status, StatusCode::OK);
        let page = String::from_utf8(page).unwrap();
        assert!(page.contains("Gemini &lt;b&gt;test&lt;/b&gt;"), "名称需 HTML 转义");
        assert!(!page.contains("<b>test</b>"));
        assert!(page.contains(GOOGLE_CALLBACK));
        assert!(page.contains(&format!("value=\"{client_id}\"")));
        // 回归：CSP 不能含 form-action，否则浏览器会拦掉授权后的跨站 303 跳转
        let csp = headers
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(!csp.contains("form-action"), "CSP 不能包含 form-action: {csp}");

        // 4. 授权页提交 API Key → 授权码 → 换令牌
        let form = format!(
            "response_type=code&client_id={client_id}&redirect_uri={}&state=st-1\
&code_challenge={}&code_challenge_method=S256&api_key={API_KEY}",
            percent_encode(GOOGLE_CALLBACK),
            pkce(&verifier)
        );
        let (status, headers, _) = send(&app, with_form(request("POST", "/oauth/authorize"), form)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let location = headers.get(header::LOCATION).unwrap().to_str().unwrap();
        let code = location.split("code=").nth(1).unwrap().split('&').next().unwrap().to_string();
        assert!(location.ends_with("&state=st-1"));

        let (status, tokens) = exchange(&app, &code, GOOGLE_CALLBACK, &client_id, &verifier).await;
        assert_eq!(status, StatusCode::OK, "{tokens}");
        let access = tokens["access_token"].as_str().unwrap();
        let refresh = tokens["refresh_token"].as_str().unwrap();
        assert!(access.starts_with("oa_"), "access token 应带前缀");
        assert!(refresh.starts_with("or_"), "refresh token 应带前缀");
        assert_eq!(tokens["token_type"], "Bearer");
        assert_eq!(tokens["scope"], "mcp:tools");
        assert_eq!(tokens["expires_in"], 3600);

        // 5. access token 可以调用 /mcp
        let (status, body) = ping(&app, access).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"], json!({}));

        // 6. 刷新：拿到新的 access token；refresh token 原样返回（不轮换）
        let form = format!("grant_type=refresh_token&refresh_token={refresh}&client_id={client_id}");
        let (status, _, body) = send(&app, with_form(request("POST", "/oauth/token"), form)).await;
        let refreshed = as_json(&body);
        assert_eq!(status, StatusCode::OK, "{refreshed}");
        assert_eq!(refreshed["refresh_token"], refresh);
        let access2 = refreshed["access_token"].as_str().unwrap();
        assert_ne!(access2, access);
        assert_eq!(ping(&app, access2).await.0, StatusCode::OK);

        // 7. 吊销 refresh token 后，该客户端的 access token 立即失效
        let form = format!("token={refresh}&client_id={client_id}");
        let (status, _, _) = send(&app, with_form(request("POST", "/oauth/revoke"), form)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(ping(&app, access2).await.0, StatusCode::UNAUTHORIZED);
        let form = format!("grant_type=refresh_token&refresh_token={refresh}&client_id={client_id}");
        let (status, _, body) = send(&app, with_form(request("POST", "/oauth/token"), form)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(as_json(&body)["error"], "invalid_grant");

        // 8. 令牌库落盘：只存 SHA-256，不存明文
        let stored = std::fs::read_to_string(dir.path().join("oauth_tokens.json")).unwrap();
        assert!(stored.contains(&client_id));
        assert!(!stored.contains(refresh), "令牌库里不应出现明文令牌");
        assert!(!stored.contains(access));
    }

    #[tokio::test]
    async fn private_client_uses_secret() {
        let dir = tempfile::tempdir().unwrap();
        let app = crate::mcp_http::build_mcp_router(test_runtime(dir.path(), BASE));
        let (status, _, body) = send(
            &app,
            with_json(
                request("POST", "/oauth/register"),
                json!({
                    "client_name": "Claude",
                    "redirect_uris": [GOOGLE_CALLBACK],
                    "token_endpoint_auth_method": "client_secret_post",
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let registered = as_json(&body);
        assert_eq!(registered["token_endpoint_auth_method"], "client_secret_post");
        let client_id = registered["client_id"].as_str().unwrap();
        let secret = registered["client_secret"].as_str().unwrap();
        assert!(secret.starts_with("osec_"));

        // 先拿到一个授权码（注册时的 redirect_uri 必须一致，所以直接复用 authorize 辅助函数的注册产物不行，
        // 这里单独走授权页）
        let verifier = "p".repeat(64);
        let form = format!(
            "response_type=code&client_id={client_id}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&api_key={API_KEY}",
            percent_encode(GOOGLE_CALLBACK),
            pkce(&verifier)
        );
        let (status, headers, _) = send(&app, with_form(request("POST", "/oauth/authorize"), form)).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let location = headers.get(header::LOCATION).unwrap().to_str().unwrap();
        let code = location.split("code=").nth(1).unwrap().split('&').next().unwrap().to_string();

        let base_form = format!(
            "grant_type=authorization_code&code={code}&redirect_uri={}&client_id={client_id}&code_verifier={verifier}",
            percent_encode(GOOGLE_CALLBACK)
        );
        // 缺少密钥 → invalid_client(401)，且授权码没被消耗（身份校验先于取码）
        let (status, _, body) = send(&app, with_form(request("POST", "/oauth/token"), base_form.clone())).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(as_json(&body)["error"], "invalid_client");
        // 错误的密钥同样被拒
        let (status, _, _) = send(
            &app,
            with_form(request("POST", "/oauth/token"), format!("{base_form}&client_secret=wrong")),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // client_secret_post 正确 → 成功
        let (status, _, body) = send(
            &app,
            with_form(request("POST", "/oauth/token"), format!("{base_form}&client_secret={secret}")),
        )
        .await;
        let tokens = as_json(&body);
        assert_eq!(status, StatusCode::OK, "{tokens}");
        let refresh = tokens["refresh_token"].as_str().unwrap().to_string();

        // client_secret_basic 也可以
        let basic = STANDARD.encode(format!("{client_id}:{secret}"));
        let form = format!("grant_type=refresh_token&refresh_token={refresh}");
        let mut req = with_form(request("POST", "/oauth/token"), form);
        req.headers_mut()
            .insert(header::AUTHORIZATION, format!("Basic {basic}").parse().unwrap());
        let (status, _, _) = send(&app, req).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn rejects_pkce_mismatch_replay_and_untrusted_redirects() {
        let dir = tempfile::tempdir().unwrap();
        let app = crate::mcp_http::build_mcp_router(test_runtime(dir.path(), BASE));

        // 回调地址不在白名单：注册直接被拒
        for bad in [
            "https://evil.example/cb",
            "http://192.168.1.5/cb",
            "https://oauth-redirect.googleusercontent.com.evil.com/r/x",
            "https://oauth-redirect.googleusercontent.com/r",
        ] {
            let (status, _, body) = send(
                &app,
                with_json(request("POST", "/oauth/register"), json!({ "redirect_uris": [bad] })),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
            assert_eq!(as_json(&body)["error"], "invalid_redirect_uri", "{bad}");
        }
        // 本机回环地址允许注册
        let (status, _, _) = send(
            &app,
            with_json(
                request("POST", "/oauth/register"),
                json!({ "redirect_uris": ["http://127.0.0.1:3334/oauth/callback"] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        // PKCE 不匹配被拒；授权码一次性，失败后原码也不能再用
        let (client_id, verifier, code) = authorize(&app, GOOGLE_CALLBACK).await;
        let (status, body) = exchange(&app, &code, GOOGLE_CALLBACK, &client_id, &"x".repeat(64)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_grant");
        let (status, body) = exchange(&app, &code, GOOGLE_CALLBACK, &client_id, &verifier).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_grant");

        // redirect_uri 与授权请求不一致
        let (client_id, verifier, code) = authorize(&app, GOOGLE_CALLBACK).await;
        let other = "https://oauth-redirect.googleusercontent.com/r/other";
        let (status, body) = exchange(&app, &code, other, &client_id, &verifier).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_grant");

        // 换了别的客户端来兑码也不行
        let (client_id, verifier, code) = authorize(&app, GOOGLE_CALLBACK).await;
        let (other_client, _, _) = authorize(&app, GOOGLE_CALLBACK).await;
        let (status, body) = exchange(&app, &code, GOOGLE_CALLBACK, &other_client, &verifier).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_grant");

        // 不带 S256 / 缺少 code_challenge：错误带回客户端，不签发授权码
        for form in [
            format!(
                "response_type=code&client_id={client_id}&redirect_uri={}&code_challenge={}&code_challenge_method=plain&api_key={API_KEY}",
                percent_encode(GOOGLE_CALLBACK),
                pkce(&verifier)
            ),
            format!(
                "response_type=code&client_id={client_id}&redirect_uri={}&api_key={API_KEY}",
                percent_encode(GOOGLE_CALLBACK)
            ),
        ] {
            let (status, headers, _) = send(&app, with_form(request("POST", "/oauth/authorize"), form)).await;
            assert_eq!(status, StatusCode::SEE_OTHER);
            let location = headers.get(header::LOCATION).unwrap().to_str().unwrap();
            assert!(location.contains("error=invalid_request"), "{location}");
            assert!(!location.contains("code="), "{location}");
        }

        // API Key 错误：停留在授权页，不跳转
        let form = format!(
            "response_type=code&client_id={client_id}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&api_key=wrong-key",
            percent_encode(GOOGLE_CALLBACK),
            pkce(&verifier)
        );
        let (status, headers, page) = send(&app, with_form(request("POST", "/oauth/authorize"), form)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(headers.get(header::LOCATION).is_none());
        let page = String::from_utf8(page).unwrap();
        assert!(page.contains("API Key 不正确"));

        // 未注册的 client_id：直接报错页，不跳转（不能把错误重定向到未知地址）
        let form = format!(
            "response_type=code&client_id=nobody&redirect_uri={}&code_challenge={}&code_challenge_method=S256&api_key={API_KEY}",
            percent_encode(GOOGLE_CALLBACK),
            pkce(&verifier)
        );
        let (status, headers, _) = send(&app, with_form(request("POST", "/oauth/authorize"), form)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(headers.get(header::LOCATION).is_none());
        // 已注册客户端换了回调地址同样拒绝
        let form = format!(
            "response_type=code&client_id={client_id}&redirect_uri=http%3A%2F%2F127.0.0.1%3A3334%2Foauth%2Fcallback&code_challenge={}&code_challenge_method=S256&api_key={API_KEY}",
            pkce(&verifier)
        );
        let (status, headers, _) = send(&app, with_form(request("POST", "/oauth/authorize"), form)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(headers.get(header::LOCATION).is_none());
    }

    /// 关闭 OAuth 后：端点全部 404、已签发令牌失效、未匹配路径恢复为 404
    #[tokio::test]
    async fn oauth_disabled_keeps_static_key_behaviour() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = test_runtime(dir.path(), "");
        let app = crate::mcp_http::build_mcp_router(runtime.clone());

        for path in [
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-authorization-server",
            "/.well-known/openid-configuration",
        ] {
            assert_eq!(send(&app, request("GET", path)).await.0, StatusCode::NOT_FOUND, "{path}");
        }
        assert_eq!(send(&app, request("POST", "/oauth/register")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(send(&app, request("POST", "/oauth/token")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(send(&app, request("POST", "/oauth/revoke")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(
            send(&app, request("GET", "/oauth/authorize?response_type=code")).await.0,
            StatusCode::NOT_FOUND
        );

        // 401 不带 resource_metadata；静态 Key 照常可用
        let (status, headers, _) = send(&app, request("GET", "/mcp")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(headers.get(header::WWW_AUTHENTICATE).is_none());
        assert_eq!(ping(&app, API_KEY).await.0, StatusCode::OK);
        assert_eq!(ping(&app, "oa_forged").await.0, StatusCode::UNAUTHORIZED);
        // 未匹配路径是 404，而不是被鉴权中间件拦成 401
        assert_eq!(send(&app, request("GET", "/no-such-path")).await.0, StatusCode::NOT_FOUND);

        // OAuth 打开期间签发的令牌，一旦关闭立即失效
        runtime.config.write().await.oauth.public_url = BASE.to_string();
        let (client_id, verifier, code) = authorize(&app, GOOGLE_CALLBACK).await;
        let (status, tokens) = exchange(&app, &code, GOOGLE_CALLBACK, &client_id, &verifier).await;
        assert_eq!(status, StatusCode::OK);
        let access = tokens["access_token"].as_str().unwrap().to_string();
        assert_eq!(ping(&app, &access).await.0, StatusCode::OK);
        runtime.config.write().await.oauth.public_url = String::new();
        assert_eq!(ping(&app, &access).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(
            send(&app, request("GET", "/.well-known/oauth-authorization-server")).await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn host_allowlist_covers_every_mcp_port_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let app = crate::mcp_http::build_mcp_router(test_runtime(dir.path(), BASE));

        assert_eq!(
            send(&app, request("GET", "/.well-known/oauth-authorization-server")).await.0,
            StatusCode::OK
        );
        for req in [
            request("GET", "/.well-known/oauth-authorization-server"),
            request("POST", "/oauth/register"),
            request("GET", "/oauth/authorize?response_type=code"),
            request("POST", "/oauth/token"),
            with_bearer(request("POST", "/mcp"), API_KEY),
        ] {
            let path = req.uri().path().to_string();
            assert_eq!(
                send(&app, with_host(req, "evil.example:8000")).await.0,
                StatusCode::FORBIDDEN,
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn register_endpoint_is_rate_limited() {
        let dir = tempfile::tempdir().unwrap();
        let app = crate::mcp_http::build_mcp_router(test_runtime(dir.path(), BASE));
        for _ in 0..REGISTER_RATE_MAX {
            let (status, _, _) = send(
                &app,
                with_json(
                    request("POST", "/oauth/register"),
                    json!({ "redirect_uris": [GOOGLE_CALLBACK] }),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
        }
        let (status, _, body) = send(
            &app,
            with_json(
                request("POST", "/oauth/register"),
                json!({ "redirect_uris": [GOOGLE_CALLBACK] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(as_json(&body)["error"], "temporarily_unavailable");
    }
}
