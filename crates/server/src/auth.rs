use crate::mcp_http::SharedRuntime;
use crate::oauth::SCOPE;
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode, Uri},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use subtle::ConstantTimeEq;
use tracing::{debug, info, warn};

/// 从 Host 头或 URL authority 中提取主机名（去掉端口，IPv6 返回去掉方括号后的地址）。
/// 含 userinfo（`@`）、端口非纯数字或主机为空时返回 None。
pub fn extract_host(authority: &str) -> Option<&str> {
    let authority = authority.trim();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        let tail = &rest[close + 1..];
        if host.is_empty() {
            return None;
        }
        if !tail.is_empty() {
            let port = tail.strip_prefix(':')?;
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
        }
        return Some(host);
    }
    match authority.split_once(':') {
        Some((host, port)) => {
            if host.is_empty() || port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            Some(host)
        }
        None => Some(authority),
    }
}

/// Host 白名单校验（防 DNS Rebinding）；allowed_hosts 为空表示不限制。
/// 优先取 Host 头，没有时退回到 URI 里的 authority（HTTP/2 请求没有 Host 头）
pub fn host_allowed(allowed_hosts: &[String], headers: &HeaderMap, uri: &Uri) -> bool {
    if allowed_hosts.is_empty() {
        return true;
    }
    let host_raw = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| uri.authority().map(|a| a.as_str()))
        .unwrap_or("");
    let Some(host_only) = extract_host(host_raw) else {
        return false;
    };
    allowed_hosts.iter().any(|h| {
        let trimmed = h.trim().trim_start_matches('[').trim_end_matches(']');
        trimmed.eq_ignore_ascii_case(host_only)
    })
}

/// User-Agent 的前 120 个字符，只用于日志
pub fn user_agent(headers: &HeaderMap) -> String {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(120)
        .collect()
}

/// 取出 Authorization 里指定 scheme（Bearer / Basic，不区分大小写）后面的值
pub fn auth_scheme_value<'a>(headers: &'a HeaderMap, scheme: &str) -> Option<&'a str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (used, rest) = value.split_once(' ')?;
    used.eq_ignore_ascii_case(scheme).then(|| rest.trim())
}

/// 常量时间字符串比较
pub fn ct_eq(provided: &str, expected: &str) -> bool {
    let (a, b) = (provided.as_bytes(), expected.as_bytes());
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// 只做 Host 校验：用于不需要令牌的 OAuth 发现 / 注册 / 授权端点
pub async fn host_middleware(
    State(runtime): State<SharedRuntime>,
    req: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let allowed_hosts = runtime.config.read().await.server.allowed_hosts.clone();
    if !host_allowed(&allowed_hosts, req.headers(), req.uri()) {
        warn!(
            method = %req.method(),
            path = req.uri().path(),
            host = ?req.headers().get(header::HOST).and_then(|v| v.to_str().ok()),
            ua = %user_agent(req.headers()),
            "请求的 Host 不在白名单，已拒绝"
        );
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(req).await)
}

/// 写入请求扩展中的鉴权凭证类型（供审计日志区分 api_key 与 oauth）
#[derive(Clone, Debug)]
pub struct AuthCredential(pub &'static str);

/// `/mcp` 鉴权：静态 `api_key`，或本服务签发的 OAuth access token
pub async fn security_middleware(
    State(runtime): State<SharedRuntime>,
    mut req: Request,
    next: Next,
) -> Result<Response, Response> {
    let (api_key, allowed_hosts, oauth_base) = {
        let cfg = runtime.config.read().await;
        (
            cfg.server.api_key.clone(),
            cfg.server.allowed_hosts.clone(),
            cfg.oauth.base_url(),
        )
    };
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let user_agent = user_agent(req.headers());
    if !host_allowed(&allowed_hosts, req.headers(), req.uri()) {
        warn!(
            method = %method,
            path = %path,
            host = ?req.headers().get(header::HOST).and_then(|v| v.to_str().ok()),
            ua = %user_agent,
            "MCP 请求的 Host 不在白名单，已拒绝"
        );
        return Err(StatusCode::FORBIDDEN.into_response());
    }

    let provided = auth_scheme_value(req.headers(), "Bearer").unwrap_or("");
    // OAuth 关闭后已签发的令牌也一并失效
    let credential = if ct_eq(provided, &api_key) {
        "api_key"
    } else if !provided.is_empty() && oauth_base.is_some() && runtime.oauth.is_valid_access(provided)
    {
        "oauth"
    } else {
        info!(
            method = %method,
            path = %path,
            ua = %user_agent,
            "MCP 请求未通过鉴权"
        );
        return Err(unauthorized(oauth_base.as_deref()));
    };
    req.extensions_mut().insert(AuthCredential(credential));
    let response = next.run(req).await;
    debug!(method = %method, path = %path, credential, status = response.status().as_u16(), "MCP 请求");
    Ok(response)
}

/// 401；OAuth 启用时带上 RFC 9728 的 resource_metadata，客户端据此发现授权服务器
fn unauthorized(oauth_base: Option<&str>) -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": "unauthorized",
            "message": "缺少或无效的 Bearer 令牌",
        })),
    )
        .into_response();
    if let Some(base) = oauth_base {
        let value = format!(
            "Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\", scope=\"{SCOPE}\""
        );
        if let Ok(value) = value.parse() {
            response.headers_mut().insert(header::WWW_AUTHENTICATE, value);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn extract_host_handles_ipv4_domain_and_ipv6() {
        assert_eq!(extract_host("127.0.0.1:8000"), Some("127.0.0.1"));
        assert_eq!(extract_host("localhost"), Some("localhost"));
        assert_eq!(extract_host("mcp.example.com:8443"), Some("mcp.example.com"));
        assert_eq!(extract_host("[::1]:8000"), Some("::1"));
        assert_eq!(extract_host("[::1]"), Some("::1"));
        assert_eq!(extract_host("[2001:db8::1]:443"), Some("2001:db8::1"));
        // 非法格式应拒绝
        assert_eq!(extract_host(""), None);
        assert_eq!(extract_host("user@example.com"), None);
        assert_eq!(extract_host("example.com:abc"), None);
        assert_eq!(extract_host("[::1]:bad"), None);
        assert_eq!(extract_host("[::1"), None);
        assert_eq!(extract_host("[]"), None);
    }

    #[test]
    fn host_allowed_accepts_ipv6_loopback() {
        let allowed = vec!["127.0.0.1".into(), "localhost".into(), "::1".into()];
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("[::1]:8000"));
        assert!(host_allowed(&allowed, &headers, &Uri::from_static("/mcp")));

        headers.insert(header::HOST, HeaderValue::from_static("evil.example:8000"));
        assert!(!host_allowed(&allowed, &headers, &Uri::from_static("/mcp")));
    }
}
