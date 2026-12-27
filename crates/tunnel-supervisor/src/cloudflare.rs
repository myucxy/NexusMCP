//! Cloudflare REST API 客户端，以及「用自己的域名」的一键配置流程：
//! 校验 API Token → 找到站点 → 创建（或复用）命名隧道 → 写入路由规则 → 添加 DNS 记录 → 取运行令牌。
//!
//! 配好之后应用只用运行令牌启动 cloudflared，运行期不再需要 API Token。
//! 唯一没法替用户做的是把域名接入 Cloudflare（要在域名商那里改 NS）；域名没接入时这里会给出明确提示。

use serde::Serialize;
use serde_json::{json, Value};

/// 在 Cloudflare 控制台创建 API Token 的入口
pub const API_TOKEN_URL: &str = "https://dash.cloudflare.com/profile/api-tokens";
/// 在 Cloudflare 添加站点的入口
pub const ADD_SITE_URL: &str = "https://dash.cloudflare.com/add-site";
/// API Token 需要的权限（Zone Resources 要包含这个域名）
pub const REQUIRED_TOKEN_PERMISSIONS: &str =
    "Account → Cloudflare Tunnel: Edit；Zone → DNS: Edit；Zone → Zone: Read";
/// 应用为自己创建的隧道在 Cloudflare 里显示的名字
pub const DEFAULT_TUNNEL_NAME: &str = "nexus-mcp";

const API_BASE: &str = "https://api.cloudflare.com/client/v4";

/// 一次 API 调用的抽象：真实实现走 HTTPS，测试用假数据把整条流程跑一遍
pub trait Transport: Send + Sync {
    /// 发送请求并返回解析后的 JSON；非 2xx 或 `success = false` 时返回给用户看的错误说明
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String>;
}

pub struct ApiTransport {
    agent: ureq::Agent,
    token: String,
}

impl ApiTransport {
    pub fn new(api_token: &str, proxy: Option<&str>) -> Result<Self, String> {
        let token = api_token.trim();
        if token.is_empty() {
            return Err("请填写 Cloudflare API Token".to_string());
        }
        Ok(Self {
            agent: super::download::build_agent(proxy)?,
            token: token.to_string(),
        })
    }
}

impl Transport for ApiTransport {
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let mut request = self
            .agent
            .request(method, &format!("{API_BASE}{path}"))
            .set("Authorization", &format!("Bearer {}", self.token));
        if body.is_some() {
            request = request.set("Content-Type", "application/json");
        }
        let response = match body {
            Some(body) => request.send_string(&body.to_string()),
            None => request.call(),
        };
        let (status, text) = match response {
            Ok(resp) => (
                resp.status(),
                resp.into_string()
                    .map_err(|e| format!("读取 Cloudflare API 响应失败: {e}"))?,
            ),
            // 4xx / 5xx 的响应体里带着 Cloudflare 的错误说明，照常读出来
            Err(ureq::Error::Status(code, resp)) => (code, resp.into_string().unwrap_or_default()),
            Err(ureq::Error::Transport(t)) => {
                return Err(format!("连接 Cloudflare API 失败: {t}"))
            }
        };
        let value: Value = serde_json::from_str(&text).map_err(|_| {
            format!("Cloudflare API 返回了无法解析的内容（HTTP {status}）")
        })?;
        if value.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(describe_api_error(status, &value));
        }
        Ok(value)
    }
}

/// 把 Cloudflare 的错误响应翻译成能照着操作的说明
pub(crate) fn describe_api_error(status: u16, value: &Value) -> String {
    let mut codes = Vec::new();
    let mut messages = Vec::new();
    if let Some(errors) = value.get("errors").and_then(Value::as_array) {
        for error in errors {
            if let Some(code) = error.get("code").and_then(Value::as_i64) {
                codes.push(code);
            }
            if let Some(message) = error.get("message").and_then(Value::as_str) {
                messages.push(message.to_string());
            }
        }
    }
    let detail = if messages.is_empty() {
        format!("Cloudflare API 返回 HTTP {status}")
    } else {
        format!("Cloudflare API 返回 HTTP {status}：{}", messages.join("；"))
    };
    // 真实观察到的错误码：6003 = Authorization 头格式不对（HTTP 400），1000 = Token 不存在（HTTP 401），
    // 9109 / 10000 = Token 有效但无权访问该资源
    let unauthenticated = [6003, 1000, 9109, 10000]
        .iter()
        .any(|code| codes.contains(code))
        || status == 401
        || status == 403;
    if unauthenticated {
        return format!(
            "{detail}。请检查 API Token 是否有效、权限是否包含 {REQUIRED_TOKEN_PERMISSIONS}，\
             以及 Token 的 Zone Resources 是否包含这个域名"
        );
    }
    if status == 404 || codes.contains(&7003) {
        return format!("{detail}。请确认域名已经作为站点添加到 Cloudflare，并且 NS 已切到 Cloudflare");
    }
    detail
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn result_array(value: &Value) -> Vec<Value> {
    value
        .get("result")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

// ---- 域名与子域名 ----

/// 规范化并校验域名（转小写，去掉误贴进来的协议头和路径）
pub fn normalize_domain(input: &str) -> Result<String, String> {
    let mut text = input.trim().to_ascii_lowercase();
    for prefix in ["https://", "http://"] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest.to_string();
        }
    }
    text = text
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('.')
        .to_string();
    if text.is_empty() {
        return Err("请填写域名（例如 example.com）".to_string());
    }
    if !text.contains('.') || !text.split('.').all(is_label) {
        return Err(format!("「{text}」看起来不是有效的域名（例如 example.com）"));
    }
    Ok(text)
}

/// 子域名只填一级前缀（`mcp` → `mcp.example.com`）：多级子域名需要 Cloudflare 的高级证书才能启用 HTTPS。
/// 留空表示直接用根域名。
pub fn normalize_subdomain(input: &str) -> Result<String, String> {
    let text = input.trim().trim_end_matches('.').to_ascii_lowercase();
    if text.is_empty() {
        return Ok(String::new());
    }
    if text.contains('.') {
        return Err(
            "子域名只填一级前缀（例如 mcp），不要带点；多级子域名需要 Cloudflare 的高级证书才能启用 HTTPS"
                .to_string(),
        );
    }
    if !is_label(&text) {
        return Err(format!(
            "「{text}」不是有效的子域名前缀（只能用字母、数字和连字符）"
        ));
    }
    Ok(text)
}

fn is_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

pub fn join_hostname(subdomain: &str, domain: &str) -> String {
    if subdomain.is_empty() {
        domain.to_string()
    } else {
        format!("{subdomain}.{domain}")
    }
}

/// 从完整主机名里取出相对站点域名的子域名前缀；对不上（不是这个站点下的名字）时返回 None
pub fn subdomain_of(hostname: &str, zone: &str) -> Option<String> {
    let hostname = hostname.trim().trim_end_matches('.').to_ascii_lowercase();
    let zone = zone.trim().trim_end_matches('.').to_ascii_lowercase();
    if hostname == zone {
        return Some(String::new());
    }
    hostname
        .strip_suffix(&format!(".{zone}"))
        .filter(|prefix| is_label(prefix))
        .map(str::to_string)
}

// ---- API 调用 ----

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ZoneInfo {
    pub id: String,
    pub name: String,
    /// active / pending / ...
    pub status: String,
    pub account_id: String,
    pub account_name: String,
}

impl ZoneInfo {
    fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            id: str_field(value, "id")?.to_string(),
            name: str_field(value, "name")?.to_string(),
            status: str_field(value, "status").unwrap_or("").to_string(),
            account_id: value
                .pointer("/account/id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            account_name: value
                .pointer("/account/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
    }
}

/// GET /user/tokens/verify
fn verify_token(transport: &dyn Transport) -> Result<(), String> {
    let value = transport
        .call("GET", "/user/tokens/verify", None)
        .map_err(|e| format!("API Token 无效：{e}"))?;
    match value.pointer("/result/status").and_then(Value::as_str) {
        Some("active") => Ok(()),
        Some(status) => Err(format!("API Token 的状态是 {status}，不是 active")),
        None => Err("无法确认 API Token 的状态".to_string()),
    }
}

fn list_zones(transport: &dyn Transport, name: &str) -> Result<Vec<ZoneInfo>, String> {
    let value = transport
        .call("GET", &format!("/zones?name={name}"), None)
        .map_err(|e| format!("查找站点 {name} 失败：{e}"))?;
    Ok(result_array(&value)
        .iter()
        .filter_map(ZoneInfo::from_value)
        .collect())
}

fn find_zone(transport: &dyn Transport, domain: &str) -> Result<ZoneInfo, String> {
    let mut zones = list_zones(transport, domain)?;
    if let Some(zone) = zones.pop() {
        return Ok(zone);
    }
    // 用户可能把站点下的子域名填进了「域名」栏：逐级往上找，给出能直接照做的提示
    let mut parent = domain;
    for _ in 0..3 {
        let Some((_, grandparent)) = parent.split_once('.') else {
            break;
        };
        if let Some(found) = list_zones(transport, grandparent)?.into_iter().next() {
            return Err(format!(
                "Cloudflare 里没有名为 {domain} 的站点，找到的是 {grandparent}。\
                 请把「域名」填成 {grandparent}，站点下的部分填到「子域名」栏（{}）",
                found.name
            ));
        }
        parent = grandparent;
    }
    Err(format!(
        "这个 Cloudflare 账号里没有名为 {domain} 的站点。请先在 Cloudflare 添加站点，\
         并把域名的 NS 改成 Cloudflare 分配的地址：{ADD_SITE_URL}"
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NamedTunnel {
    id: String,
    name: String,
}

impl NamedTunnel {
    fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            id: str_field(value, "id")?.to_string(),
            name: str_field(value, "name").unwrap_or("").to_string(),
        })
    }
}

fn find_active_tunnel(
    transport: &dyn Transport,
    account_id: &str,
    name: &str,
) -> Result<Option<NamedTunnel>, String> {
    const PER_PAGE: usize = 100;
    const MAX_PAGES: usize = 20;
    for page in 1..=MAX_PAGES {
        let value = transport
            .call(
                "GET",
                &format!(
                    "/accounts/{account_id}/cfd_tunnel?is_deleted=false&name={name}&per_page={PER_PAGE}&page={page}"
                ),
                None,
            )
            .map_err(|e| format!("读取账号下的隧道失败：{e}"))?;
        let items = result_array(&value);
        if let Some(found) = items
            .iter()
            .find(|tunnel| {
                str_field(tunnel, "name") == Some(name)
                    && str_field(tunnel, "status") != Some("deleted")
            })
            .and_then(NamedTunnel::from_value)
        {
            return Ok(Some(found));
        }
        if items.len() < PER_PAGE {
            break;
        }
    }
    Ok(None)
}

/// 创建一条远程管理（在 Cloudflare 侧保存路由）的隧道。创建接口的响应里直接带运行令牌
fn create_tunnel(
    transport: &dyn Transport,
    account_id: &str,
    name: &str,
) -> Result<(NamedTunnel, String), String> {
    let value = transport
        .call(
            "POST",
            &format!("/accounts/{account_id}/cfd_tunnel"),
            Some(&json!({ "name": name, "config_src": "cloudflare" })),
        )
        .map_err(|e| format!("创建隧道失败：{e}"))?;
    let result = value
        .get("result")
        .ok_or("创建隧道的响应里没有 result")?;
    let tunnel = NamedTunnel::from_value(result)
        .ok_or_else(|| "Cloudflare 返回的隧道信息里没有 id".to_string())?;
    let token = match str_field(result, "token") {
        Some(token) => token.to_string(),
        None => fetch_tunnel_token(transport, account_id, &tunnel.id)?,
    };
    Ok((tunnel, token))
}

fn fetch_tunnel_token(
    transport: &dyn Transport,
    account_id: &str,
    tunnel_id: &str,
) -> Result<String, String> {
    let value = transport
        .call(
            "GET",
            &format!("/accounts/{account_id}/cfd_tunnel/{tunnel_id}/token"),
            None,
        )
        .map_err(|e| format!("获取隧道运行令牌失败：{e}"))?;
    value
        .get("result")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "获取隧道运行令牌失败：响应里没有令牌".to_string())
}

fn configurations_path(account_id: &str, tunnel_id: &str) -> String {
    format!("/accounts/{account_id}/cfd_tunnel/{tunnel_id}/configurations")
}

/// 把我们的规则放到最前面、保留其它主机名的规则与原有的兜底规则（若没有则补 `http_status:404`）；
/// 若该主机名原有自定义 `originRequest`，一并保留，避免覆盖用户手工调过的选项。
pub(crate) fn merge_ingress(existing: Vec<Value>, hostname: &str, service: &str) -> Vec<Value> {
    let mut existing_origin_request: Option<Value> = None;
    let mut existing_catch_all: Option<Value> = None;
    let mut others = Vec::new();

    for rule in existing {
        if str_field(&rule, "hostname").is_some_and(|h| h.eq_ignore_ascii_case(hostname)) {
            if existing_origin_request.is_none() {
                if let Some(or_val) = rule.get("originRequest") {
                    if or_val.is_object() {
                        existing_origin_request = Some(or_val.clone());
                    }
                }
            }
        } else if str_field(&rule, "hostname").is_none() {
            if existing_catch_all.is_none() {
                existing_catch_all = Some(rule);
            }
        } else {
            others.push(rule);
        }
    }

    let origin_req = existing_origin_request.unwrap_or_else(|| json!({}));
    let mut merged = vec![json!({
        "hostname": hostname,
        "service": service,
        "originRequest": origin_req,
    })];
    merged.extend(others);
    merged.push(existing_catch_all.unwrap_or_else(|| json!({ "service": "http_status:404" })));
    merged
}

/// 读取完整的 `/result/config` 对象（保留顶层 `originRequest`、`warp-routing` 等非 ingress 配置）
fn read_tunnel_config(
    transport: &dyn Transport,
    account_id: &str,
    tunnel_id: &str,
) -> Result<(serde_json::Map<String, Value>, Vec<Value>), String> {
    let path = configurations_path(account_id, tunnel_id);
    let current = transport
        .call("GET", &path, None)
        .map_err(|e| format!("读取隧道路由失败：{e}"))?;
    let source = current.pointer("/result/source").and_then(Value::as_str);
    if source == Some("local") {
        return Err(
            "这条隧道是在本地用配置文件管理的（config_src = local），无法通过 API 修改路由。\
             请在 Cloudflare 控制台把它改成远程管理，或者换一个隧道名"
                .to_string(),
        );
    }
    let config_obj = current
        .pointer("/result/config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let ingress = config_obj
        .get("ingress")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok((config_obj, ingress))
}

fn write_tunnel_config(
    transport: &dyn Transport,
    account_id: &str,
    tunnel_id: &str,
    mut config_obj: serde_json::Map<String, Value>,
    ingress: Vec<Value>,
) -> Result<(), String> {
    config_obj.insert("ingress".to_string(), Value::Array(ingress));
    transport
        .call(
            "PUT",
            &configurations_path(account_id, tunnel_id),
            Some(&json!({ "config": Value::Object(config_obj) })),
        )
        .map_err(|e| format!("写入隧道路由失败：{e}"))?;
    Ok(())
}

/// 让 `hostname` 的流量转到 `service`（其它主机名的规则以及隧道顶层配置均保持不变）
fn upsert_ingress(
    transport: &dyn Transport,
    account_id: &str,
    tunnel_id: &str,
    hostname: &str,
    service: &str,
) -> Result<(), String> {
    let (config_obj, existing) = read_tunnel_config(transport, account_id, tunnel_id)?;
    write_tunnel_config(
        transport,
        account_id,
        tunnel_id,
        config_obj,
        merge_ingress(existing, hostname, service),
    )
}

fn dns_target(tunnel_id: &str) -> String {
    format!("{tunnel_id}.cfargotunnel.com")
}

/// 给 `hostname` 添加指向隧道的 CNAME（开启 Cloudflare 代理，这样才有 HTTPS）。
/// 已有的记录除非就是指向这条隧道，否则一律不动，避免影响正在使用的服务
fn upsert_dns_cname(
    transport: &dyn Transport,
    zone_id: &str,
    hostname: &str,
    tunnel_id: &str,
) -> Result<(), String> {
    let target = dns_target(tunnel_id);
    let value = transport
        .call("GET", &format!("/zones/{zone_id}/dns_records?name={hostname}"), None)
        .map_err(|e| format!("查询 {hostname} 的 DNS 记录失败：{e}"))?;
    let mut cnames = Vec::new();
    let mut others = Vec::new();
    for record in result_array(&value) {
        if str_field(&record, "type") == Some("CNAME") {
            cnames.push(record);
        } else {
            others.push(str_field(&record, "type").unwrap_or("?").to_string());
        }
    }
    if !others.is_empty() {
        return Err(format!(
            "{hostname} 下已经有其它类型的 DNS 记录（{}），CNAME 不能和它们共存。\
             请先在 Cloudflare 的 DNS 页面删除或改名这些记录，或者换一个子域名",
            others.join("、")
        ));
    }
    let mut records = cnames.into_iter();
    let Some(record) = records.next() else {
        transport
            .call(
                "POST",
                &format!("/zones/{zone_id}/dns_records"),
                Some(&json!({ "type": "CNAME", "name": hostname, "content": target, "ttl": 1, "proxied": true })),
            )
            .map_err(|e| format!("创建 DNS 记录失败：{e}"))?;
        return Ok(());
    };
    if records.next().is_some() {
        return Err(format!("{hostname} 下有多条 CNAME 记录，请先在 Cloudflare 的 DNS 页面整理"));
    }
    let content = str_field(&record, "content").unwrap_or("");
    if !content.eq_ignore_ascii_case(&target) {
        return Err(format!(
            "{hostname} 已经有一条 CNAME 指向 {content}。为避免影响正在使用的服务，没有改动它；\
             请先在 Cloudflare 的 DNS 页面删除这条记录，或者换一个子域名"
        ));
    }
    // 指向我们的隧道但没开代理（没有 HTTPS）：补开
    if record.get("proxied").and_then(Value::as_bool) != Some(true) {
        let record_id = str_field(&record, "id").unwrap_or("");
        transport
            .call(
                "PUT",
                &format!("/zones/{zone_id}/dns_records/{record_id}"),
                Some(&json!({ "type": "CNAME", "name": hostname, "content": target, "ttl": 1, "proxied": true })),
            )
            .map_err(|e| format!("更新 DNS 记录失败：{e}"))?;
    }
    Ok(())
}

// ---- 整体流程 ----

/// 一次「用自己的域名」配置的绑定结果（存进 config.toml，换子域名时用来清理旧记录）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Binding {
    pub account_id: String,
    pub zone_id: String,
    pub zone_name: String,
    pub tunnel_id: String,
    /// 完整主机名，例如 mcp.example.com
    pub hostname: String,
}

#[derive(Debug, Clone, Default)]
pub struct SetupRequest {
    /// 站点域名（已接入 Cloudflare 的那个，例如 example.com）
    pub domain: String,
    /// 一级子域名前缀（例如 mcp）；留空表示直接用根域名
    pub subdomain: String,
    /// 隧道转发的本地服务，例如 http://127.0.0.1:8000
    pub service: String,
    pub tunnel_name: String,
    /// 上一次绑定的信息；换了子域名时用来清理旧主机名
    pub previous: Option<Binding>,
}

/// 一键配置的结果。
///
/// `Debug` 是手写的（见下），运行令牌在里面被打码；不要改成 `#[derive(Debug)]`。
#[derive(Clone, Serialize)]
pub struct SetupOutcome {
    #[serde(flatten)]
    pub binding: Binding,
    /// cloudflared 的运行令牌
    pub token: String,
    /// 不影响成功、但应该让用户知道的事
    pub warnings: Vec<String>,
}

impl std::fmt::Debug for SetupOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SetupOutcome")
            .field("binding", &self.binding)
            .field("token", &"***")
            .field("warnings", &self.warnings)
            .finish()
    }
}

/// 校验 API Token 并找到站点，顺带确认 Token 能读到账号下的隧道和站点的 DNS。
/// 不写任何东西，适合在「一键创建」之前先检查一遍
pub fn check_access(transport: &dyn Transport, domain: &str) -> Result<ZoneInfo, String> {
    let domain = normalize_domain(domain)?;
    verify_token(transport)?;
    let zone = find_zone(transport, &domain)?;
    transport
        .call("GET", &format!("/accounts/{}/cfd_tunnel?per_page=1", zone.account_id), None)
        .map_err(|e| format!("API Token 读不到账号下的隧道：{e}"))?;
    transport
        .call("GET", &format!("/zones/{}/dns_records?per_page=1", zone.id), None)
        .map_err(|e| format!("API Token 读不到站点 {domain} 的 DNS：{e}"))?;
    Ok(zone)
}

/// 用自己的域名一键配置：创建（或复用）隧道、写入路由、添加 DNS、取运行令牌。
///
/// 已经存在的隧道和 DNS 记录会被复用；与本次绑定冲突的记录不会被改动，而是返回错误说明
pub fn setup_named_tunnel(transport: &dyn Transport, req: &SetupRequest) -> Result<SetupOutcome, String> {
    let domain = normalize_domain(&req.domain)?;
    let subdomain = normalize_subdomain(&req.subdomain)?;
    let hostname = join_hostname(&subdomain, &domain);
    let tunnel_name = if req.tunnel_name.trim().is_empty() {
        DEFAULT_TUNNEL_NAME
    } else {
        req.tunnel_name.trim()
    };
    if req.service.trim().is_empty() {
        return Err("没有指定隧道要转发的本地服务".to_string());
    }

    verify_token(transport)?;
    let zone = find_zone(transport, &domain)?;
    let mut warnings = Vec::new();
    if zone.status != "active" {
        warnings.push(format!(
            "站点 {domain} 在 Cloudflare 里还是「{}」状态：域名服务器的修改还没全部生效，生效前 {hostname} 无法访问",
            zone.status
        ));
    }

    let (tunnel, token) = match find_active_tunnel(transport, &zone.account_id, tunnel_name)? {
        Some(existing) => {
            warnings.push(format!(
                "复用了账号里已有的隧道「{}」（{}）",
                existing.name, existing.id
            ));
            let token = fetch_tunnel_token(transport, &zone.account_id, &existing.id)?;
            (existing, token)
        }
        None => create_tunnel(transport, &zone.account_id, tunnel_name)?,
    };
    upsert_ingress(transport, &zone.account_id, &tunnel.id, &hostname, req.service.trim())?;
    upsert_dns_cname(transport, &zone.id, &hostname, &tunnel.id)?;

    // 换了子域名：旧主机名不再需要，清理掉（尽力而为，失败只提示）
    if let Some(previous) = &req.previous {
        if !previous.hostname.is_empty() && !previous.hostname.eq_ignore_ascii_case(&hostname) {
            warnings.extend(detach_hostname(transport, previous));
        }
    }

    Ok(SetupOutcome {
        binding: Binding {
            account_id: zone.account_id,
            zone_id: zone.id,
            zone_name: zone.name,
            tunnel_id: tunnel.id,
            hostname,
        },
        token,
        warnings,
    })
}

/// 解除以前绑定的主机名：删掉指向这条隧道的 DNS 记录和路由规则。
/// 只动属于这条隧道的记录；返回没能清理掉的说明
pub fn detach_hostname(transport: &dyn Transport, previous: &Binding) -> Vec<String> {
    let mut warnings = Vec::new();
    let target = dns_target(&previous.tunnel_id);
    match transport.call(
        "GET",
        &format!("/zones/{}/dns_records?name={}", previous.zone_id, previous.hostname),
        None,
    ) {
        Ok(value) => {
            for record in result_array(&value) {
                let points_to_us = str_field(&record, "type") == Some("CNAME")
                    && str_field(&record, "content").is_some_and(|c| c.eq_ignore_ascii_case(&target));
                if let (true, Some(record_id)) = (points_to_us, str_field(&record, "id")) {
                    if let Err(e) = transport.call(
                        "DELETE",
                        &format!("/zones/{}/dns_records/{record_id}", previous.zone_id),
                        None,
                    ) {
                        warnings.push(format!(
                            "删除旧域名 {} 的 DNS 记录失败，可以手动在 Cloudflare 的 DNS 页面删除：{e}",
                            previous.hostname
                        ));
                    }
                }
            }
        }
        Err(e) => warnings.push(format!("查询旧域名 {} 的 DNS 记录失败：{e}", previous.hostname)),
    }

    match read_tunnel_config(transport, &previous.account_id, &previous.tunnel_id) {
        Ok((config_obj, existing)) => {
            let remaining: Vec<Value> = existing
                .iter()
                .filter(|rule| {
                    !str_field(rule, "hostname")
                        .is_some_and(|h| h.eq_ignore_ascii_case(&previous.hostname))
                })
                .cloned()
                .collect();
            if remaining.len() != existing.len() {
                if let Err(e) = write_tunnel_config(
                    transport,
                    &previous.account_id,
                    &previous.tunnel_id,
                    config_obj,
                    remaining,
                ) {
                    warnings.push(format!(
                        "移除旧域名 {} 的隧道路由失败：{e}",
                        previous.hostname
                    ));
                }
            }
        }
        Err(e) => warnings.push(format!("读取旧域名 {} 的隧道路由失败：{e}", previous.hostname)),
    }
    warnings
}

/// 对外地址现在能不能访问（只看是否返回 200）；DNS 刚建好时可能要等一会儿才生效
pub fn probe_https(url: &str, proxy: Option<&str>) -> bool {
    let Ok(agent) = super::download::build_agent_with(
        proxy,
        std::time::Duration::from_secs(5),
        std::time::Duration::from_secs(8),
    ) else {
        return false;
    };
    matches!(agent.get(url).call(), Ok(resp) if resp.status() == 200)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 假的 Cloudflare API：记录所有调用，按路径返回预设数据
    struct Fake<F>
    where
        F: Fn(&str, &str, Option<&Value>) -> Result<Value, String> + Send + Sync,
    {
        calls: Mutex<Vec<(String, String, Option<Value>)>>,
        handler: F,
    }

    impl<F> Fake<F>
    where
        F: Fn(&str, &str, Option<&Value>) -> Result<Value, String> + Send + Sync,
    {
        fn new(handler: F) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                handler,
            }
        }
        fn calls(&self) -> Vec<(String, String, Option<Value>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl<F> Transport for Fake<F>
    where
        F: Fn(&str, &str, Option<&Value>) -> Result<Value, String> + Send + Sync,
    {
        fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_string(), path.to_string(), body.cloned()));
            (self.handler)(method, path, body)
        }
    }

    fn ok(result: Value) -> Result<Value, String> {
        Ok(json!({ "success": true, "errors": [], "messages": [], "result": result }))
    }

    fn zone() -> Value {
        json!({ "id": "zone1", "name": "example.com", "status": "active",
                "account": { "id": "acc1", "name": "My Account" } })
    }

    fn request(subdomain: &str) -> SetupRequest {
        SetupRequest {
            domain: "example.com".into(),
            subdomain: subdomain.into(),
            service: "http://127.0.0.1:8000".into(),
            tunnel_name: String::new(),
            previous: None,
        }
    }

    #[test]
    fn fresh_domain_creates_tunnel_route_and_dns() {
        let fake = Fake::new(|method, path, _body| match (method, path) {
            ("GET", "/user/tokens/verify") => ok(json!({ "status": "active" })),
            ("GET", p) if p.starts_with("/zones?name=") => ok(json!([zone()])),
            ("GET", p) if p.starts_with("/accounts/acc1/cfd_tunnel?") => ok(json!([])),
            ("POST", "/accounts/acc1/cfd_tunnel") => {
                ok(json!({ "id": "tun1", "name": "nexus-mcp", "token": "run-token" }))
            }
            ("GET", "/accounts/acc1/cfd_tunnel/tun1/configurations") => ok(json!({
                "source": "cloudflare", "config": { "ingress": [{ "service": "http_status:404" }] }
            })),
            ("PUT", "/accounts/acc1/cfd_tunnel/tun1/configurations") => ok(json!({ "version": 2 })),
            ("GET", p) if p.starts_with("/zones/zone1/dns_records?") => ok(json!([])),
            ("POST", "/zones/zone1/dns_records") => ok(json!({ "id": "rec1" })),
            _ => Err(format!("unexpected call {method} {path}")),
        });

        let outcome = setup_named_tunnel(&fake, &request("MCP")).unwrap();

        assert_eq!(outcome.token, "run-token");
        assert_eq!(outcome.binding.hostname, "mcp.example.com", "子域名前缀应转成小写");
        assert_eq!(outcome.binding.zone_id, "zone1");
        assert_eq!(outcome.binding.account_id, "acc1");
        assert_eq!(outcome.binding.tunnel_id, "tun1");
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);

        let calls = fake.calls();
        let methods: Vec<&str> = calls.iter().map(|(m, _, _)| m.as_str()).collect();
        assert_eq!(
            methods,
            ["GET", "GET", "GET", "POST", "GET", "PUT", "GET", "POST"],
            "校验 → 找站点 → 找隧道 → 创建 → 读路由 → 写路由 → 查 DNS → 建 DNS"
        );

        let put_body = calls[5].2.as_ref().expect("写路由应带请求体");
        let ingress = put_body.pointer("/config/ingress").unwrap().as_array().unwrap();
        assert_eq!(
            ingress[0],
            json!({ "hostname": "mcp.example.com", "service": "http://127.0.0.1:8000", "originRequest": {} })
        );
        assert_eq!(ingress[ingress.len() - 1], json!({ "service": "http_status:404" }), "末尾必须有兜底规则");

        let dns_body = calls[7].2.as_ref().expect("建 DNS 应带请求体");
        assert_eq!(
            dns_body,
            &json!({ "type": "CNAME", "name": "mcp.example.com", "content": "tun1.cfargotunnel.com", "ttl": 1, "proxied": true })
        );
    }

    #[test]
    fn existing_tunnel_and_records_are_reused_without_rewriting() {
        let fake = Fake::new(|method, path, _body| match (method, path) {
            ("GET", "/user/tokens/verify") => ok(json!({ "status": "active" })),
            ("GET", p) if p.starts_with("/zones?name=") => ok(json!([zone()])),
            ("GET", p) if p.starts_with("/accounts/acc1/cfd_tunnel?") => {
                ok(json!([{ "id": "tun1", "name": "nexus-mcp", "status": "inactive" }]))
            }
            ("GET", "/accounts/acc1/cfd_tunnel/tun1/token") => ok(json!("existing-token")),
            ("GET", "/accounts/acc1/cfd_tunnel/tun1/configurations") => ok(json!({
                "source": "cloudflare",
                "config": {
                    "warp-routing": { "enabled": true },
                    "originRequest": { "connectTimeout": 30 },
                    "ingress": [
                        { "hostname": "other.example.com", "service": "http://localhost:9000" },
                        { "service": "http_status:404" }
                    ]
                }
            })),
            ("PUT", "/accounts/acc1/cfd_tunnel/tun1/configurations") => ok(json!({ "version": 3 })),
            ("GET", p) if p.starts_with("/zones/zone1/dns_records?") => ok(json!([{
                "id": "rec1", "type": "CNAME", "name": "mcp.example.com",
                "content": "tun1.cfargotunnel.com", "proxied": true
            }])),
            _ => Err(format!("unexpected call {method} {path}")),
        });

        let outcome = setup_named_tunnel(&fake, &request("mcp")).unwrap();
        assert_eq!(outcome.token, "existing-token");
        assert_eq!(outcome.warnings.len(), 1, "应提示复用了已有隧道");
        assert!(outcome.warnings[0].contains("nexus-mcp"));

        let calls = fake.calls();
        assert!(
            !calls.iter().any(|(m, p, _)| m == "POST" && p.ends_with("/dns_records")),
            "已有正确的 DNS 记录时不应重复创建"
        );
        let put = calls.iter().find(|(m, _, _)| m == "PUT").unwrap();
        let put_cfg = put.2.as_ref().unwrap().pointer("/config").unwrap();
        assert_eq!(put_cfg["warp-routing"]["enabled"], true, "复用隧道必须保留顶层 warp-routing");
        assert_eq!(put_cfg["originRequest"]["connectTimeout"], 30, "复用隧道必须保留顶层 originRequest");
        let ingress = &put_cfg["ingress"];
        assert_eq!(ingress[0]["hostname"], "mcp.example.com");
        assert_eq!(ingress[1]["hostname"], "other.example.com", "别的站点的主机名规则要保留");
        assert_eq!(ingress[2], json!({ "service": "http_status:404" }));
    }

    #[test]
    fn conflicting_dns_records_are_never_modified() {
        // 同名下已有 A 记录
        let fake = Fake::new(|method, path, _body| match (method, path) {
            ("GET", "/user/tokens/verify") => ok(json!({ "status": "active" })),
            ("GET", p) if p.starts_with("/zones?name=") => ok(json!([zone()])),
            ("GET", p) if p.starts_with("/accounts/acc1/cfd_tunnel?") => ok(json!([])),
            ("POST", "/accounts/acc1/cfd_tunnel") => ok(json!({ "id": "tun1", "token": "t" })),
            ("GET", "/accounts/acc1/cfd_tunnel/tun1/configurations") => ok(json!({ "source": "cloudflare" })),
            ("PUT", _) => ok(json!({})),
            ("GET", p) if p.starts_with("/zones/zone1/dns_records?") => {
                ok(json!([{ "id": "rec9", "type": "A", "name": "mcp.example.com", "content": "1.2.3.4" }]))
            }
            _ => Err(format!("unexpected call {method} {path}")),
        });
        let err = setup_named_tunnel(&fake, &request("mcp")).unwrap_err();
        assert!(err.contains("A") && err.contains("CNAME 不能和它们共存"), "{err}");

        // 同名下的 CNAME 指向别处：同样不动
        let fake = Fake::new(|method, path, _body| match (method, path) {
            ("GET", "/user/tokens/verify") => ok(json!({ "status": "active" })),
            ("GET", p) if p.starts_with("/zones?name=") => ok(json!([zone()])),
            ("GET", p) if p.starts_with("/accounts/acc1/cfd_tunnel?") => ok(json!([])),
            ("POST", "/accounts/acc1/cfd_tunnel") => ok(json!({ "id": "tun1", "token": "t" })),
            ("GET", "/accounts/acc1/cfd_tunnel/tun1/configurations") => ok(json!({ "source": "cloudflare" })),
            ("PUT", _) => ok(json!({})),
            ("GET", p) if p.starts_with("/zones/zone1/dns_records?") => ok(json!([{
                "id": "rec8", "type": "CNAME", "name": "mcp.example.com", "content": "elsewhere.example.net", "proxied": true
            }])),
            _ => Err(format!("unexpected call {method} {path}")),
        });
        let err = setup_named_tunnel(&fake, &request("mcp")).unwrap_err();
        assert!(err.contains("elsewhere.example.net") && err.contains("没有改动它"), "{err}");
        assert!(
            !fake.calls().iter().any(|(m, p, _)| p.contains("dns_records") && (m == "POST" || m == "PUT")),
            "冲突时不得写 DNS"
        );
    }

    #[test]
    fn missing_zone_points_to_the_right_fix() {
        // 填的是站点下的子域名：提示改成站点域名
        let fake = Fake::new(|_, path, _| match path {
            "/zones?name=www.example.com" => ok(json!([])),
            "/zones?name=example.com" => ok(json!([zone()])),
            "/user/tokens/verify" => ok(json!({ "status": "active" })),
            _ => Err(format!("unexpected call {path}")),
        });
        let mut req = request("mcp");
        req.domain = "www.example.com".into();
        let err = setup_named_tunnel(&fake, &req).unwrap_err();
        assert!(err.contains("域名」填成 example.com"), "{err}");

        // 域名根本没接入 Cloudflare：逐级往上都找不到站点
        let fake = Fake::new(|_, path, _| match path {
            "/user/tokens/verify" => ok(json!({ "status": "active" })),
            p if p.starts_with("/zones?name=") => ok(json!([])),
            _ => Err(format!("unexpected call {path}")),
        });
        let err = setup_named_tunnel(&fake, &request("mcp")).unwrap_err();
        assert!(err.contains("NS") && err.contains(ADD_SITE_URL), "{err}");
    }

    #[test]
    fn apex_domain_and_pending_zone() {
        let fake = Fake::new(|method, path, _body| match (method, path) {
            ("GET", "/user/tokens/verify") => ok(json!({ "status": "active" })),
            ("GET", p) if p.starts_with("/zones?name=") => {
                let mut z = zone();
                z["status"] = json!("pending");
                ok(json!([z]))
            }
            ("GET", p) if p.starts_with("/accounts/acc1/cfd_tunnel?") => ok(json!([])),
            ("POST", "/accounts/acc1/cfd_tunnel") => ok(json!({ "id": "tun1", "token": "t" })),
            ("GET", "/accounts/acc1/cfd_tunnel/tun1/configurations") => ok(json!({ "source": "cloudflare" })),
            ("PUT", _) => ok(json!({})),
            ("GET", p) if p.starts_with("/zones/zone1/dns_records?") => ok(json!([])),
            ("POST", "/zones/zone1/dns_records") => ok(json!({ "id": "rec1" })),
            _ => Err(format!("unexpected call {method} {path}")),
        });
        // 子域名留空：直接用根域名
        let outcome = setup_named_tunnel(&fake, &request("")).unwrap();
        assert_eq!(outcome.binding.hostname, "example.com");
        assert_eq!(outcome.warnings.len(), 1, "站点还没生效时要提示");
        assert!(outcome.warnings[0].contains("pending"));
        let dns = fake.calls().into_iter().find(|(m, p, _)| m == "POST" && p.ends_with("dns_records")).unwrap();
        assert_eq!(dns.2.as_ref().unwrap()["name"], "example.com");
    }

    #[test]
    fn changing_subdomain_detaches_the_old_hostname() {
        let fake = Fake::new(|method, path, _body| match (method, path) {
            ("GET", "/user/tokens/verify") => ok(json!({ "status": "active" })),
            ("GET", p) if p.starts_with("/zones?name=") => ok(json!([zone()])),
            ("GET", p) if p.starts_with("/accounts/acc1/cfd_tunnel?") => ok(json!([])),
            ("POST", "/accounts/acc1/cfd_tunnel") => ok(json!({ "id": "tun2", "token": "t2" })),
            ("GET", "/accounts/acc1/cfd_tunnel/tun2/configurations") => ok(json!({ "source": "cloudflare" })),
            ("PUT", "/accounts/acc1/cfd_tunnel/tun2/configurations") => ok(json!({})),
            ("GET", p) if p.starts_with("/zones/zone1/dns_records?name=new.example.com") => ok(json!([])),
            ("POST", "/zones/zone1/dns_records") => ok(json!({ "id": "rec-new" })),
            // 旧主机名：DNS 指向旧隧道，路由里也有它
            ("GET", p) if p.starts_with("/zones/zone1/dns_records?name=old.example.com") => ok(json!([{
                "id": "rec-old", "type": "CNAME", "name": "old.example.com", "content": "tun1.cfargotunnel.com", "proxied": true
            }])),
            ("DELETE", "/zones/zone1/dns_records/rec-old") => ok(json!({ "id": "rec-old" })),
            ("GET", "/accounts/acc1/cfd_tunnel/tun1/configurations") => ok(json!({
                "source": "cloudflare",
                "config": { "ingress": [
                    { "hostname": "old.example.com", "service": "http://127.0.0.1:8000" },
                    { "hostname": "keep.example.com", "service": "http://localhost:1" },
                    { "service": "http_status:404" }
                ] }
            })),
            ("PUT", "/accounts/acc1/cfd_tunnel/tun1/configurations") => ok(json!({})),
            _ => Err(format!("unexpected call {method} {path}")),
        });
        let mut req = request("new");
        req.previous = Some(Binding {
            account_id: "acc1".into(),
            zone_id: "zone1".into(),
            zone_name: "example.com".into(),
            tunnel_id: "tun1".into(),
            hostname: "old.example.com".into(),
        });
        let outcome = setup_named_tunnel(&fake, &req).unwrap();
        assert_eq!(outcome.binding.hostname, "new.example.com");
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        let calls = fake.calls();
        assert!(calls.iter().any(|(m, p, _)| m == "DELETE" && p == "/zones/zone1/dns_records/rec-old"));
        let old_put = calls
            .iter()
            .find(|(m, p, _)| m == "PUT" && p.contains("tun1"))
            .unwrap();
        let ingress = old_put
            .2
            .as_ref()
            .unwrap()
            .pointer("/config/ingress")
            .unwrap()
            .as_array()
            .unwrap();
        assert!(ingress.iter().all(|r| r["hostname"] != json!("old.example.com")));
        assert!(ingress.iter().any(|r| r["hostname"] == json!("keep.example.com")), "别的主机名不受影响");
    }

    #[test]
    fn locally_managed_tunnel_is_rejected_clearly() {
        let fake = Fake::new(|method, path, _body| match (method, path) {
            ("GET", "/user/tokens/verify") => ok(json!({ "status": "active" })),
            ("GET", p) if p.starts_with("/zones?name=") => ok(json!([zone()])),
            ("GET", p) if p.starts_with("/accounts/acc1/cfd_tunnel?") => ok(json!([])),
            ("POST", "/accounts/acc1/cfd_tunnel") => ok(json!({ "id": "tun1", "token": "t" })),
            ("GET", "/accounts/acc1/cfd_tunnel/tun1/configurations") => {
                ok(json!({ "source": "local", "config": {} }))
            }
            _ => Err(format!("unexpected call {method} {path}")),
        });
        let err = setup_named_tunnel(&fake, &request("mcp")).unwrap_err();
        assert!(err.contains("本地用配置文件管理"), "{err}");
    }

    #[test]
    fn check_access_probes_every_permission_it_needs() {
        let fake = Fake::new(|method, path, _body| match (method, path) {
            ("GET", "/user/tokens/verify") => ok(json!({ "status": "active" })),
            ("GET", "/zones?name=example.com") => ok(json!([zone()])),
            ("GET", "/accounts/acc1/cfd_tunnel?per_page=1") => ok(json!([])),
            ("GET", "/zones/zone1/dns_records?per_page=1") => ok(json!([])),
            _ => Err(format!("unexpected call {method} {path}")),
        });
        let zone = check_access(&fake, "Example.com").unwrap();
        assert_eq!(zone.name, "example.com");
        assert_eq!(zone.account_name, "My Account");
        assert_eq!(fake.calls().len(), 4, "只读探测，不写任何东西");
    }

    #[test]
    fn domain_and_subdomain_normalization() {
        assert_eq!(normalize_domain(" HTTPS://Example.COM/mcp ").unwrap(), "example.com");
        assert_eq!(normalize_domain("example.com.").unwrap(), "example.com");
        assert!(normalize_domain("localhost").is_err(), "必须有至少一个点");
        assert!(normalize_domain("not a domain").is_err());
        assert!(normalize_domain("").is_err());

        assert_eq!(normalize_subdomain(" MCP ").unwrap(), "mcp");
        assert_eq!(normalize_subdomain("").unwrap(), "", "留空表示用根域名");
        assert!(normalize_subdomain("a.b").unwrap_err().contains("一级"), "多级子域名要拦住");
        assert!(normalize_subdomain("-bad").is_err());

        assert_eq!(join_hostname("mcp", "example.com"), "mcp.example.com");
        assert_eq!(join_hostname("", "example.com"), "example.com");
        assert_eq!(subdomain_of("mcp.example.com", "example.com").as_deref(), Some("mcp"));
        assert_eq!(subdomain_of("example.com", "example.com").as_deref(), Some(""));
        assert_eq!(subdomain_of("mcp.other.com", "example.com"), None);
    }

    #[test]
    fn api_errors_are_explained_with_next_steps() {
        let denied = describe_api_error(403, &json!({ "errors": [{ "code": 9109, "message": "Unauthorized to access requested resource" }] }));
        assert!(denied.contains("Unauthorized to access requested resource"), "保留 Cloudflare 的原始说明");
        assert!(denied.contains(REQUIRED_TOKEN_PERMISSIONS), "鉴权失败要提示需要哪些权限");

        // 真实观察到的两种 Token 错误（见 describe_api_error）
        for (status, body) in [
            (400, json!({ "errors": [{ "code": 6003, "message": "Invalid request headers", "error_chain": [{ "code": 6111, "message": "Invalid format for Authorization header" }] }] })),
            (401, json!({ "errors": [{ "code": 1000, "message": "Invalid API Token" }] })),
        ] {
            let text = describe_api_error(status, &body);
            assert!(text.contains(REQUIRED_TOKEN_PERMISSIONS), "{text}");
        }

        let missing = describe_api_error(404, &json!({ "errors": [{ "code": 7003, "message": "Could not route to" }] }));
        assert!(missing.contains("NS"));

        let bare = describe_api_error(500, &json!({}));
        assert!(bare.contains("HTTP 500"));
    }

    #[test]
    fn ingress_merge_always_ends_with_catch_all_and_keeps_others() {
        let existing = vec![
            json!({ "hostname": "mcp.example.com", "service": "http://old", "originRequest": { "httpHostHeader": "custom.local" } }),
            json!({ "hostname": "other.example.com", "service": "http://other", "originRequest": { "noTLSVerify": true } }),
            json!({ "service": "http_status:503" }),
        ];
        let merged = merge_ingress(existing, "MCP.example.com", "http://new");
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0]["service"], "http://new");
        assert_eq!(merged[0]["originRequest"]["httpHostHeader"], "custom.local", "保留原主机名自定义 originRequest");
        assert_eq!(merged[1]["hostname"], "other.example.com", "其它规则原样保留");
        assert_eq!(merged[1]["originRequest"]["noTLSVerify"], true);
        assert_eq!(merged[2], json!({ "service": "http_status:503" }), "保留用户已有的兜底规则");

        // 原本无兜底规则时自动补 404
        let merged_default = merge_ingress(vec![], "mcp.example.com", "http://new");
        assert_eq!(merged_default[1], json!({ "service": "http_status:404" }));
    }

    /// 真实 API：无效 Token 应得到「鉴权失败 + 需要的权限」的提示（需要联网，默认不跑）
    #[test]
    #[ignore]
    fn real_api_rejects_an_invalid_token() {
        let transport = ApiTransport::new("definitely-not-a-valid-token", None).unwrap();
        let err = check_access(&transport, "example.com").unwrap_err();
        assert!(err.contains(REQUIRED_TOKEN_PERMISSIONS), "{err}");
    }
}
