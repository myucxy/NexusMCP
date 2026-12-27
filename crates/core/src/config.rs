use anyhow::{Context, Result};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AppConfig {
    pub server: ServerConfig,
    pub filesystem: FilesystemConfig,
    /// 登录系统后自动启动本应用（Windows 注册表 / macOS LaunchAgent / Linux XDG autostart）
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub tunnel: TunnelConfig,
    #[serde(default)]
    pub oauth: OAuthConfig,
    /// 本地命令执行（`cmd_run`）配置，默认关闭
    #[serde(default)]
    pub exec: ExecConfig,
    /// 外部本地 MCP 服务器聚合配置（支持 stdio 子进程与 Streamable HTTP）
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, ExternalMcpServerConfig>,
}

/// 外部 MCP 传输协议类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExternalMcpTransport {
    #[default]
    Stdio,
    Http,
}

/// 单个外部 MCP 服务器接入配置（对应标准 mcpServers 配置项）
#[derive(Clone, Deserialize, Serialize)]
pub struct ExternalMcpServerConfig {
    /// 是否启用该外部 MCP 插件
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 传输方式：stdio（本地子进程）或 http（Streamable HTTP）
    #[serde(default)]
    pub transport: ExternalMcpTransport,
    /// stdio 模式：要启动的可执行程序名或路径（如 npx / uvx / python / node）
    #[serde(default)]
    pub command: Option<String>,
    /// stdio 模式：命令行参数列表
    #[serde(default)]
    pub args: Vec<String>,
    /// stdio 模式：附加环境变量
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// stdio 模式：可选工作目录
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// http 模式：下游 MCP Streamable HTTP 端点 URL
    #[serde(default)]
    pub url: Option<String>,
    /// http 模式：附加请求头（如 Authorization）
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// 单次 RPC 调用超时时间（秒）
    #[serde(default = "default_external_mcp_timeout_secs")]
    pub timeout_secs: u64,
    /// stdio 子进程意外退出时是否自动重连
    #[serde(default = "default_true")]
    pub auto_restart: bool,
    /// 细粒度工具开关：在此列表内的下游原始工具名不会对外暴露，也禁止调用
    #[serde(default)]
    pub disabled_tools: Vec<String>,
}

impl Default for ExternalMcpServerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            transport: ExternalMcpTransport::Stdio,
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            timeout_secs: default_external_mcp_timeout_secs(),
            auto_restart: true,
            disabled_tools: Vec::new(),
        }
    }
}

/// 手写 Debug：对 env 与 headers 的值打码，避免外部 MCP 的 API Key 泄露进日志
impl std::fmt::Debug for ExternalMcpServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env_keys: Vec<&String> = self.env.keys().collect();
        let header_keys: Vec<&String> = self.headers.keys().collect();
        f.debug_struct("ExternalMcpServerConfig")
            .field("enabled", &self.enabled)
            .field("transport", &self.transport)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("env_keys", &env_keys)
            .field("cwd", &self.cwd)
            .field("url", &self.url)
            .field("header_keys", &header_keys)
            .field("timeout_secs", &self.timeout_secs)
            .field("auto_restart", &self.auto_restart)
            .field("disabled_tools", &self.disabled_tools)
            .finish()
    }
}

fn default_external_mcp_timeout_secs() -> u64 {
    30
}

/// 校验外部 MCP 名称（仅允许字母、数字、连字符、下划线，避免与命名空间分隔符 `__` 冲突）
pub fn normalize_external_mcp_id(raw: &str) -> Result<String> {
    let id = raw.trim().to_ascii_lowercase();
    anyhow::ensure!(!id.is_empty(), "外部 MCP 名称不能为空");
    anyhow::ensure!(
        !id.contains("__"),
        "外部 MCP 名称不能包含双下划线 '__'（保留作命名空间分隔符）"
    );
    anyhow::ensure!(
        id.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "外部 MCP 名称只能包含英文字母、数字、'-' 或 '_': {raw}"
    );
    anyhow::ensure!(
        id != "fs" && id != "cmd",
        "'{id}' 为内置插件保留名，请换一个名称"
    );
    Ok(id)
}

/// 解析常见 MCP 客户端格式的 JSON 配置（支持 `{ "mcpServers": { ... } }` 或直接 `{ "name": { ... } }`）。
/// 兼容 `command`/`args`/`env`/`cwd`（stdio）以及 `url`/`httpUrl`/`serverUrl`/`headers`（Streamable HTTP）。
pub fn parse_mcp_servers_json(raw: &str) -> Result<BTreeMap<String, ExternalMcpServerConfig>> {
    let value: serde_json::Value =
        serde_json::from_str(raw).context("无法解析 JSON，请检查括号与逗号格式")?;
    let root_obj = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("JSON 顶层必须是对象"))?;
    let servers_obj = match root_obj.get("mcpServers").and_then(|v| v.as_object()) {
        Some(map) => map,
        None => root_obj,
    };
    anyhow::ensure!(!servers_obj.is_empty(), "未在 JSON 中找到任何 MCP 服务器配置");

    let mut out = BTreeMap::new();
    for (raw_name, item) in servers_obj {
        let id = normalize_external_mcp_id(raw_name)?;
        let obj = item
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("'{raw_name}' 的配置必须是 JSON 对象"))?;

        let command = obj
            .get("command")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let url = obj
            .get("url")
            .or_else(|| obj.get("httpUrl"))
            .or_else(|| obj.get("serverUrl"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let transport = if let Some(t) = obj.get("transport").or_else(|| obj.get("type")).and_then(|v| v.as_str()) {
            if t.eq_ignore_ascii_case("http") || t.eq_ignore_ascii_case("streamable-http") || t.eq_ignore_ascii_case("streamable_http") {
                ExternalMcpTransport::Http
            } else if t.eq_ignore_ascii_case("stdio") {
                ExternalMcpTransport::Stdio
            } else if url.is_some() {
                ExternalMcpTransport::Http
            } else {
                ExternalMcpTransport::Stdio
            }
        } else if command.is_some() {
            ExternalMcpTransport::Stdio
        } else if url.is_some() {
            ExternalMcpTransport::Http
        } else {
            anyhow::bail!("'{raw_name}' 缺少 command（stdio）或 url/httpUrl/serverUrl（http）字段");
        };

        if transport == ExternalMcpTransport::Stdio && command.is_none() {
            anyhow::bail!("'{raw_name}' 为 stdio 模式但缺少 command");
        }
        if transport == ExternalMcpTransport::Http && url.is_none() {
            anyhow::bail!("'{raw_name}' 为 http 模式但缺少 url");
        }

        let args = obj
            .get("args")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let env = obj
            .get("env")
            .and_then(|v| v.as_object())
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let headers = obj
            .get("headers")
            .and_then(|v| v.as_object())
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let cwd = obj
            .get("cwd")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let enabled = obj
            .get("disabled")
            .and_then(|v| v.as_bool())
            .map(|d| !d)
            .or_else(|| obj.get("enabled").and_then(|v| v.as_bool()))
            .unwrap_or(true);
        let timeout_secs = obj
            .get("timeout_secs")
            .or_else(|| obj.get("timeout"))
            .and_then(|v| v.as_u64())
            .unwrap_or_else(default_external_mcp_timeout_secs)
            .clamp(5, 300);

        out.insert(
            id,
            ExternalMcpServerConfig {
                enabled,
                transport,
                command,
                args,
                env,
                cwd,
                url,
                headers,
                timeout_secs,
                auto_restart: true,
                disabled_tools: Vec::new(),
            },
        );
    }
    Ok(out)
}

/// 本地命令执行授权模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecMode {
    /// 白名单直启 / 常规保护模式（配置 allowed_programs 时无 shell 直启并禁用自定义 env；留空时保留高危黑名单）
    #[default]
    Allowlist,
    /// 逐次人工弹窗授权模式：每次 AI 执行命令都需在本地桌面控制台点击「允许」后执行
    Approval,
    /// 完全放行模式：凭鉴权直接执行任意本地命令，不限制白名单也不触发内置高危命令黑名单
    Unrestricted,
}

/// 本地命令执行配置（`cmd_run` / `cmd_start` 工具）：默认关闭，可在桌面控制台一键热开关。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExecConfig {
    /// 是否允许 MCP 客户端执行本地命令（默认 false）
    #[serde(default)]
    pub enabled: bool,
    /// 命令执行模式（allowlist / approval / unrestricted）
    #[serde(default)]
    pub mode: ExecMode,
    /// 只读模式（filesystem.read_only = true）下是否仍允许执行命令（默认 false）
    #[serde(default)]
    pub allow_in_read_only: bool,
    /// 单次命令默认超时时间（秒）；设为 0 表示不限超时时间
    #[serde(default = "default_exec_timeout_secs")]
    pub default_timeout_secs: u64,
    /// 单次命令允许的最大超时时间（秒）；设为 0 表示不限上限
    #[serde(default = "default_exec_max_timeout_secs")]
    pub max_timeout_secs: u64,
    /// stdout / stderr 单流最大保留字节数（超出截断并标记 truncated）
    #[serde(default = "default_exec_max_output_bytes")]
    pub max_output_bytes: usize,
    /// 可选程序白名单（仅 allowlist 模式生效：非空时仅允许命令首词在此列表内，如 ["cargo", "git", "npm"]）
    #[serde(default)]
    pub allowed_programs: Vec<String>,
    /// 额外禁止的命令子串（不区分大小写）
    #[serde(default)]
    pub extra_denied_patterns: Vec<String>,
}

impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: ExecMode::Allowlist,
            allow_in_read_only: false,
            default_timeout_secs: default_exec_timeout_secs(),
            max_timeout_secs: default_exec_max_timeout_secs(),
            max_output_bytes: default_exec_max_output_bytes(),
            allowed_programs: Vec::new(),
            extra_denied_patterns: Vec::new(),
        }
    }
}

fn default_exec_timeout_secs() -> u64 {
    60
}

fn default_exec_max_timeout_secs() -> u64 {
    300
}

fn default_exec_max_output_bytes() -> usize {
    64 * 1024
}

/// OAuth 2.1 授权服务配置：供只支持标准 OAuth 的 MCP 客户端（如 Gemini 关联应用）接入。
/// 由本进程同时充当资源服务器和授权服务器。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OAuthConfig {
    /// 对外 HTTPS 地址（经 Cloudflare 隧道或反向代理暴露），例如 "https://mcp.example.com"；留空则关闭 OAuth。
    /// 隧道开启时由应用自动维护，不需要手填。
    #[serde(default)]
    pub public_url: String,
    #[serde(default = "default_access_token_ttl_secs")]
    pub access_token_ttl_secs: u64,
    /// 刷新令牌有效期（秒），每次刷新时顺延
    #[serde(default = "default_refresh_token_ttl_secs")]
    pub refresh_token_ttl_secs: u64,
    #[serde(default = "default_token_store")]
    pub token_store: PathBuf,
}

impl Default for OAuthConfig {
    fn default() -> Self {
        Self {
            public_url: String::new(),
            access_token_ttl_secs: default_access_token_ttl_secs(),
            refresh_token_ttl_secs: default_refresh_token_ttl_secs(),
            token_store: default_token_store(),
        }
    }
}

impl OAuthConfig {
    /// 规范化后的对外地址（去掉首尾空白和末尾斜杠）；未配置或缺少 http(s):// 前缀时返回 None，表示 OAuth 关闭
    pub fn base_url(&self) -> Option<String> {
        let url = self.public_url.trim().trim_end_matches('/');
        let has_scheme = url.starts_with("https://") || url.starts_with("http://");
        (has_scheme && url.len() > "http://".len()).then(|| url.to_string())
    }

    /// 受保护资源（MCP 端点）的规范 URI
    pub fn resource_url(&self) -> Option<String> {
        self.base_url().map(|base| format!("{base}/mcp"))
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServerConfig {
    /// 本机 MCP 实例自定义名称（多台电脑同时接入时用于区分，例如 "书房电脑"、"MacBook-Pro"；留空默认 "NexusMCP"）
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_bind")]
    pub bind: String,
    /// 历史兼容字段（v0.5.0 起已移除本地 Web UI 端口，保留字段以便平滑加载旧版 config.toml）
    #[serde(default = "default_ui_bind", skip_serializing)]
    pub ui_bind: String,
    pub api_key: String,
    #[serde(default = "default_allowed_hosts")]
    pub allowed_hosts: Vec<String>,
    #[serde(default)]
    pub audit_log: Option<PathBuf>,
}

impl ServerConfig {
    /// 对外展示的 MCP 实例名称（供 `serverInfo.title`、OAuth 授权页、桌面窗口标题使用）
    pub fn display_name(&self) -> String {
        let trimmed = self.name.trim();
        if trimmed.is_empty() {
            "NexusMCP".to_string()
        } else {
            trimmed.to_string()
        }
    }

    /// 供 `serverInfo.name`、客户端 JSON key 与 Cloudflare 命名隧道使用的稳定英文标识（避免多台电脑冲突）
    pub fn server_slug(&self) -> String {
        let trimmed = self.name.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("nexusmcp") || trimmed.eq_ignore_ascii_case("nexus-mcp") {
            return "nexus-mcp".to_string();
        }
        let mut slug = String::new();
        let mut prev_dash = false;
        for ch in trimmed.chars() {
            if ch.is_ascii_alphanumeric() {
                slug.push(ch.to_ascii_lowercase());
                prev_dash = false;
            } else if matches!(ch, '-' | '_' | ' ') && !slug.is_empty() && !prev_dash {
                slug.push('-');
                prev_dash = true;
            }
        }
        let slug = slug.trim_matches('-').to_string();
        if !slug.is_empty() && trimmed.is_ascii() {
            slug
        } else {
            // 含中文/非 ASCII 名称时附加稳定短哈希，确保两台不同中文名电脑在 Cloudflare 隧道与 JSON key 中互不冲突
            let hash = trimmed.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
            });
            let short = format!("{:06x}", hash & 0x00ff_ffff);
            if slug.is_empty() {
                format!("nexus-mcp-{short}")
            } else {
                format!("{slug}-{short}")
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FilesystemConfig {
    pub allowed_roots: Vec<PathBuf>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_max_read_bytes")]
    pub max_read_bytes: usize,
    #[serde(default)]
    pub allow_permanent_delete: bool,
    #[serde(default)]
    pub trash: TrashConfig,
    #[serde(default)]
    pub security: SecurityConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TrashConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub custom_dir: Option<PathBuf>,
    #[serde(default = "default_retention_days")]
    pub retention_days: u64,
    #[serde(default = "default_max_trash_mb")]
    pub max_size_mb: u64,
}

impl Default for TrashConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            custom_dir: None,
            retention_days: default_retention_days(),
            max_size_mb: default_max_trash_mb(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SecurityConfig {
    #[serde(default)]
    pub extra_deny_read_write: Vec<String>,
    #[serde(default)]
    pub extra_deny_write: Vec<String>,
    #[serde(default = "default_allow_exceptions")]
    pub allow_exceptions: Vec<String>,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            extra_deny_read_write: Vec::new(),
            extra_deny_write: Vec::new(),
            allow_exceptions: default_allow_exceptions(),
        }
    }
}

/// Cloudflare 隧道配置：由应用托管的 `cloudflared` 把本地 MCP 端口暴露到公网。
#[derive(Clone, Deserialize, Serialize)]
pub struct TunnelConfig {
    /// 是否启动隧道（默认关闭：不主动把本机服务暴露到公网）
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_tunnel_binary")]
    pub binary: PathBuf,
    /// quick = 临时域名（cloudflared 自动申请，每次启动都会变化）；token = 固定域名（Cloudflare 命名隧道）
    #[serde(default = "default_tunnel_mode")]
    pub mode: String,
    /// 仅 token 模式：Cloudflare 控制台里命名隧道的 Token。经环境变量 TUNNEL_TOKEN 传给 cloudflared，
    /// 不出现在命令行和日志里
    #[serde(default)]
    pub token: String,
    /// 仅 token 模式：该隧道的固定对外地址，例如 "https://mcp.example.com"
    #[serde(default)]
    pub public_url: String,
    #[serde(default)]
    pub cloudflare: CloudflareBinding,
}

impl Default for TunnelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            binary: default_tunnel_binary(),
            mode: default_tunnel_mode(),
            token: String::new(),
            public_url: String::new(),
            cloudflare: CloudflareBinding::default(),
        }
    }
}

impl TunnelConfig {
    pub fn is_token_mode(&self) -> bool {
        self.mode.trim().eq_ignore_ascii_case("token")
    }
}

/// 手写 Debug：运行令牌打码（AppConfig 带 Debug，随时可能被打进日志）
impl std::fmt::Debug for TunnelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let token = if self.token.is_empty() { "" } else { "***" };
        f.debug_struct("TunnelConfig")
            .field("enabled", &self.enabled)
            .field("binary", &self.binary)
            .field("mode", &self.mode)
            .field("token", &token)
            .field("public_url", &self.public_url)
            .field("cloudflare", &self.cloudflare)
            .finish()
    }
}

/// 「用自己的域名」一键配置后记下的绑定信息。
/// API Token 只在配置、换子域名时用到；平时运行隧道只需要 `tunnel.token`。
#[derive(Clone, Default, Deserialize, Serialize)]
pub struct CloudflareBinding {
    /// Cloudflare API Token（需要 Account → Cloudflare Tunnel: Edit、Zone → DNS: Edit、Zone → Zone: Read）
    #[serde(default)]
    pub api_token: String,
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub zone_id: String,
    /// 站点域名（接入 Cloudflare 的那个），例如 example.com
    #[serde(default)]
    pub zone_name: String,
    /// 创建（或复用）的命名隧道 ID
    #[serde(default)]
    pub tunnel_id: String,
    /// 绑定的完整主机名，例如 mcp.example.com
    #[serde(default)]
    pub hostname: String,
}

impl CloudflareBinding {
    /// 是否已经绑定过自己的域名
    pub fn is_bound(&self) -> bool {
        !self.hostname.is_empty() && !self.tunnel_id.is_empty()
    }
}

/// 手写 Debug：API Token 打码。AppConfig 带 Debug，随时可能被打进日志
impl std::fmt::Debug for CloudflareBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let token = if self.api_token.is_empty() { "" } else { "***" };
        f.debug_struct("CloudflareBinding")
            .field("api_token", &token)
            .field("account_id", &self.account_id)
            .field("zone_id", &self.zone_id)
            .field("zone_name", &self.zone_name)
            .field("tunnel_id", &self.tunnel_id)
            .field("hostname", &self.hostname)
            .finish()
    }
}

pub fn generate_api_key() -> String {
    let mut bytes = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn default_access_token_ttl_secs() -> u64 {
    3600
}

fn default_refresh_token_ttl_secs() -> u64 {
    30 * 24 * 3600
}

fn default_token_store() -> PathBuf {
    PathBuf::from("./oauth_tokens.json")
}

fn default_bind() -> String {
    "127.0.0.1:8000".to_string()
}

fn default_ui_bind() -> String {
    "127.0.0.1:8001".to_string()
}

fn default_allowed_hosts() -> Vec<String> {
    vec!["127.0.0.1".to_string(), "localhost".to_string()]
}

fn default_max_read_bytes() -> usize {
    512 * 1024
}

fn default_true() -> bool {
    true
}

fn default_retention_days() -> u64 {
    14
}

fn default_max_trash_mb() -> u64 {
    1024
}

fn default_allow_exceptions() -> Vec<String> {
    vec![
        "**/.env.example".to_string(),
        "**/.env.template".to_string(),
        "**/.env.sample".to_string(),
    ]
}

fn default_tunnel_binary() -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from("./cloudflared.exe")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("./cloudflared")
    }
}

fn default_tunnel_mode() -> String {
    "quick".to_string()
}

/// 把路径当作字面量写进 glob：转义 glob 元字符，避免目录名里的 `[` `{` 等被当成语法
fn glob_literal(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        match c {
            '*' => out.push_str("[*]"),
            '?' => out.push_str("[?]"),
            '[' => out.push_str("[[]"),
            ']' => out.push_str("[]]"),
            '{' => out.push_str("[{]"),
            '}' => out.push_str("[}]"),
            _ => out.push(c),
        }
    }
    out
}

impl AppConfig {
    /// 生成默认配置（用于首次双击启动零配置初始化）
    pub fn default_generated() -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let default_root = if Path::new("E:\\AIcode").exists() {
            PathBuf::from("E:\\AIcode")
        } else {
            cwd
        };
        Self {
            server: ServerConfig {
                name: String::new(),
                bind: default_bind(),
                ui_bind: default_ui_bind(),
                api_key: generate_api_key(),
                allowed_hosts: default_allowed_hosts(),
                audit_log: Some(PathBuf::from("./logs/audit.jsonl")),
            },
            filesystem: FilesystemConfig {
                allowed_roots: vec![default_root],
                read_only: false,
                max_read_bytes: default_max_read_bytes(),
                allow_permanent_delete: false,
                trash: TrashConfig::default(),
                security: SecurityConfig {
                    allow_exceptions: default_allow_exceptions(),
                    ..Default::default()
                },
            },
            autostart: false,
            tunnel: TunnelConfig::default(),
            oauth: OAuthConfig::default(),
            exec: ExecConfig::default(),
            mcp_servers: BTreeMap::new(),
        }
    }

    /// 只读加载配置文件（不修改磁盘上的任何文件，供 CLI 与已有实例检测安全复用）
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("无法读取配置文件: {}", path.display()))?;
        let cfg: AppConfig = toml::from_str(&raw)
            .with_context(|| format!("解析 TOML 失败: {}", path.display()))?;
        anyhow::ensure!(
            !cfg.filesystem.allowed_roots.is_empty(),
            "filesystem.allowed_roots 不能为空"
        );
        anyhow::ensure!(
            !cfg.server.api_key.trim().is_empty(),
            "server.api_key 不能为空"
        );
        Ok(cfg)
    }

    /// 首次启动时自动创建默认 config.toml，返回是否首次创建。
    /// 若配置损坏会备份为 `<name>.broken-<stamp>` 并报错；
    /// 下次启动若发现原文件不存在但存在 `.broken-*` 备份，会拒绝静默覆盖默认配置，
    /// 避免重置 API Key 或清空开机自启设置。
    pub fn load_or_init(path: &Path) -> Result<(Self, bool)> {
        if path.exists() {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("无法读取配置文件: {}", path.display()))?;
            let cfg: AppConfig = match toml::from_str(&raw) {
                Ok(cfg) => cfg,
                Err(err) => {
                    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
                    let mut backup_name = path
                        .file_name()
                        .map(|n| n.to_os_string())
                        .unwrap_or_else(|| std::ffi::OsString::from("config.toml"));
                    backup_name.push(format!(".broken-{stamp}"));
                    let backup_path = path.with_file_name(backup_name);
                    let backup_note = match std::fs::rename(path, &backup_path) {
                        Ok(()) => format!("（已备份损坏文件到 {}）", backup_path.display()),
                        Err(be) => format!("（备份损坏文件失败: {be}）"),
                    };
                    return Err(anyhow::Error::new(err)
                        .context(format!("解析 TOML 失败: {}{}", path.display(), backup_note)));
                }
            };
            anyhow::ensure!(
                !cfg.filesystem.allowed_roots.is_empty(),
                "filesystem.allowed_roots 不能为空"
            );
            anyhow::ensure!(
                !cfg.server.api_key.trim().is_empty(),
                "server.api_key 不能为空"
            );
            return Ok((cfg, false));
        }
        if let Some(broken) = find_broken_backup(path) {
            anyhow::bail!(
                "配置文件 {} 不存在，但检测到损坏备份 {}。为避免重置 API Key 与自启配置，已阻止生成新默认配置；请修复后改回原名，或确认不再需要后删除该备份文件。",
                path.display(),
                broken.display()
            );
        }
        let cfg = Self::default_generated();
        cfg.save(path)?;
        Ok((cfg, true))
    }

    /// 计算带运行时自保规则的有效 `SecurityConfig`（不修改 `self`，避免把运行时绝对路径写回 `config.toml`）。
    /// 自动把本服务自己的密钥文件（config.toml、OAuth 令牌库、审计日志、logs 目录）加入读写黑名单，
    /// 防止 AI 借 MCP 工具读出 api_key / token。返回 `(有效安全配置, 未能加入黑名单的警告列表)`。
    pub fn effective_security(&self, config_path: &Path) -> (SecurityConfig, Vec<String>) {
        let mut effective = self.filesystem.security.clone();
        let mut targets: Vec<(PathBuf, bool)> = vec![
            (config_path.to_path_buf(), false),
            (self.oauth.token_store.clone(), false),
            // 日志目录：既按进程工作目录（实际写入位置）也按配置文件所在目录各算一次，通常二者相同
            (PathBuf::from("./logs"), true),
            (
                config_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."))
                    .join("logs"),
                true,
            ),
        ];
        if let Some(audit) = &self.server.audit_log {
            targets.push((audit.clone(), false));
        }

        let mut problems = Vec::new();
        for (target, is_dir) in targets {
            let abs = match crate::path_guard::canonicalize_allowing_nonexistent(&target) {
                Ok(abs) => abs,
                Err(e) => {
                    problems.push(format!(
                        "无法解析敏感文件路径 {}，未加入黑名单: {e}",
                        target.display()
                    ));
                    continue;
                }
            };
            let mut patterns = vec![glob_literal(&crate::path_guard::normalize_for_glob(&abs))];
            if is_dir {
                patterns.push(format!("{}/**", patterns[0]));
            } else if target == config_path {
                // 损坏配置备份（config.toml.broken-*）同样包含明文密钥，纳入运行期读写黑名单
                patterns.push(format!("{}.broken-*", patterns[0]));
            }
            for pat in patterns {
                if !crate::path_guard::is_valid_glob(&pat) {
                    problems.push(format!("路径 {} 无法写成黑名单规则", target.display()));
                    continue;
                }
                if !effective.extra_deny_read_write.contains(&pat) {
                    effective.extra_deny_read_write.push(pat);
                }
            }
        }
        (effective, problems)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let toml_str = toml::to_string_pretty(self)?;
        crate::atomic_write(path, toml_str.as_bytes())
            .with_context(|| format!("写入配置文件失败: {}", path.display()))?;
        Ok(())
    }
}

fn find_broken_backup(path: &Path) -> Option<PathBuf> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let prefix = format!(
        "{}.broken-",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config.toml")
    );
    let entries = std::fs::read_dir(parent).ok()?;
    let mut matches: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.starts_with(&prefix))
                .unwrap_or(false)
        })
        .collect();
    matches.sort();
    matches.pop()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_guard::{AccessMode, PathGuard};

    #[test]
    fn oauth_base_url_normalizes_and_rejects_invalid() {
        let mut cfg = OAuthConfig::default();
        assert_eq!(cfg.base_url(), None);
        cfg.public_url = "  https://179.253.235.76:10443/ ".to_string();
        assert_eq!(cfg.base_url().as_deref(), Some("https://179.253.235.76:10443"));
        assert_eq!(
            cfg.resource_url().as_deref(),
            Some("https://179.253.235.76:10443/mcp")
        );
        // 缺少协议头的地址不能出现在元数据里
        cfg.public_url = "179.253.235.76:10443".to_string();
        assert_eq!(cfg.base_url(), None);
    }

    #[test]
    fn effective_security_blocks_own_secrets_without_polluting_config() {
        let dir = tempfile::tempdir().unwrap();
        // 目录名故意带 glob 元字符，确认按字面匹配而不是被当成语法
        let base = dir.path().join("we[ird]{dir}");
        std::fs::create_dir_all(base.join("logs")).unwrap();
        let config_path = base.join("config.toml");
        std::fs::write(&config_path, "api_key").unwrap();

        let mut cfg = AppConfig::default_generated();
        cfg.server.audit_log = Some(PathBuf::from("./logs/audit.jsonl"));
        cfg.oauth.token_store = base.join("oauth_tokens.json");
        let (effective, problems) = cfg.effective_security(&config_path);
        assert!(problems.is_empty());
        // 原始配置未被污染，落盘不会写入运行时绝对路径
        assert!(cfg.filesystem.security.extra_deny_read_write.is_empty());

        let guard = PathGuard::new(std::slice::from_ref(&base), false, &effective).unwrap();
        for name in [
            "config.toml",
            "config.toml.broken-20261227-120000",
            "oauth_tokens.json",
            "logs",
            "logs/audit.jsonl",
            "logs/x.log",
        ] {
            assert!(
                guard.resolve(name, None, AccessMode::Read).is_err(),
                "{name} 应被拒绝读取"
            );
            assert!(
                guard.resolve(name, None, AccessMode::Write).is_err(),
                "{name} 应被拒绝写入"
            );
        }
        // 相邻的普通文件不受影响
        std::fs::write(base.join("config.toml.bak"), "x").unwrap();
        assert!(guard.resolve("config.toml.bak", None, AccessMode::Read).is_ok());

        // 重复调用返回相同的规则数量，不累积重复条目
        let (effective2, _) = cfg.effective_security(&config_path);
        assert_eq!(
            effective.extra_deny_read_write.len(),
            effective2.extra_deny_read_write.len()
        );
    }

    #[test]
    fn load_backs_up_broken_toml_before_failing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[[broken toml =").unwrap();

        // 改名备份只在启动路径 load_or_init 里做；只读的 load() 不动文件
        let err = AppConfig::load_or_init(&path).unwrap_err();
        assert!(format!("{err:#}").contains(".broken-"));
        assert!(!path.exists(), "损坏文件应被改名备份");
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("config.toml.broken-"))
            .collect();
        assert_eq!(backups.len(), 1);
    }

    #[test]
    fn tunnel_config_parses_and_old_frpc_section_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // 旧版本的配置带着 [frpc] 段：要能照常加载，并且保存后它被自然丢掉
        std::fs::write(
            &path,
            r#"
[server]
bind = "127.0.0.1:8000"
api_key = "k"

[filesystem]
allowed_roots = ['C:/']

[frpc]
enabled = true
binary = "./frpc.exe"
config_path = "./frpc.toml"

[tunnel]
enabled = true
mode = "token"
token = "tok-123"
public_url = "https://mcp.example.com/"
"#,
        )
        .unwrap();
        let cfg = AppConfig::load(&path).unwrap();
        assert!(cfg.tunnel.enabled);
        assert!(cfg.tunnel.is_token_mode());
        assert_eq!(cfg.tunnel.token, "tok-123");
        assert_eq!(cfg.tunnel.binary, default_tunnel_binary());
        assert!(!cfg.autostart, "开机自启默认关闭");

        cfg.save(&path).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("frpc"), "保存后不应再出现旧的 frpc 配置");
        assert!(saved.contains("[tunnel]"));

        // 缺省字段都有默认值：不写 [tunnel] 就是关闭的临时域名模式
        let fresh = AppConfig::default_generated();
        assert!(!fresh.tunnel.enabled);
        assert_eq!(fresh.tunnel.mode, "quick");
        assert!(!fresh.tunnel.is_token_mode());
        assert!(!fresh.tunnel.cloudflare.is_bound());
    }

    #[test]
    fn cloudflare_binding_round_trips_and_hides_its_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[server]
bind = "127.0.0.1:8000"
api_key = "k"

[filesystem]
allowed_roots = ['C:/']

[tunnel]
enabled = true
mode = "token"
token = "run-token"
public_url = "https://mcp.example.com"

[tunnel.cloudflare]
api_token = "cf-api-token-secret"
account_id = "acc1"
zone_id = "zone1"
zone_name = "example.com"
tunnel_id = "tun1"
hostname = "mcp.example.com"
"#,
        )
        .unwrap();
        let cfg = AppConfig::load(&path).unwrap();
        assert!(cfg.tunnel.cloudflare.is_bound());
        assert_eq!(cfg.tunnel.cloudflare.hostname, "mcp.example.com");
        assert_eq!(cfg.tunnel.cloudflare.zone_name, "example.com");

        // AppConfig 带 Debug：API Token 和运行令牌都不能出现在调试输出里
        let debug = format!("{cfg:?}");
        assert!(!debug.contains("cf-api-token-secret"), "API Token 不能出现在 Debug 输出里");
        assert!(!debug.contains("run-token"), "运行令牌不能出现在 Debug 输出里");
        assert!(debug.contains("***"));

        cfg.save(&path).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("[tunnel.cloudflare]"));
        assert!(saved.contains("hostname = \"mcp.example.com\""));
    }

    #[test]
    fn first_run_writes_only_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let (cfg, created) = AppConfig::load_or_init(&path).unwrap();
        assert!(created);
        assert!(path.exists());
        assert!(!cfg.server.api_key.is_empty());
        // 目录里只有 config.toml 本身（logs 等目录由各功能按需创建）
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn broken_config_load_is_readonly_and_load_or_init_blocks_silent_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "not valid = [toml").unwrap();

        // 只读 load() 不应改名损坏文件
        assert!(AppConfig::load(&path).is_err());
        assert!(path.exists(), "只读 load() 不能移动原配置文件");

        // 启动路径 load_or_init() 备份损坏文件并报错
        assert!(AppConfig::load_or_init(&path).is_err());
        assert!(!path.exists(), "load_or_init() 应将损坏文件改名备份");

        // 二次启动发现 .broken-* 时不能静默生成新默认配置
        let err = AppConfig::load_or_init(&path).unwrap_err();
        assert!(format!("{err:#}").contains("损坏备份"));
        assert!(!path.exists(), "存在 .broken-* 备份时不得静默生成默认配置");
    }

    #[test]
    fn parse_mcp_servers_json_supports_stdio_and_http() {
        let raw = r#"{
            "mcpServers": {
                "GitHub": {
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-github"],
                    "env": { "GITHUB_TOKEN": "ghp_secret" }
                },
                "local_http": {
                    "httpUrl": "http://127.0.0.1:9100/mcp",
                    "headers": { "Authorization": "Bearer secret-tok" },
                    "disabled": true
                }
            }
        }"#;
        let parsed = parse_mcp_servers_json(raw).unwrap();
        assert_eq!(parsed.len(), 2);
        let gh = &parsed["github"];
        assert_eq!(gh.transport, ExternalMcpTransport::Stdio);
        assert_eq!(gh.command.as_deref(), Some("npx"));
        assert!(gh.enabled);
        let http = &parsed["local_http"];
        assert_eq!(http.transport, ExternalMcpTransport::Http);
        assert_eq!(http.url.as_deref(), Some("http://127.0.0.1:9100/mcp"));
        assert!(!http.enabled);

        // Debug 输出不得泄露密钥值
        let dbg = format!("{parsed:?}");
        assert!(!dbg.contains("ghp_secret"));
        assert!(!dbg.contains("secret-tok"));
    }

    #[test]
    fn custom_server_name_generates_distinct_display_name_and_slug() {
        let mut s = AppConfig::default_generated().server;
        assert_eq!(s.display_name(), "NexusMCP");
        assert_eq!(s.server_slug(), "nexus-mcp");

        s.name = "Office MacBook Pro".into();
        assert_eq!(s.display_name(), "Office MacBook Pro");
        assert_eq!(s.server_slug(), "office-macbook-pro");

        s.name = "书房台式机".into();
        let slug_a = s.server_slug();
        assert!(slug_a.starts_with("nexus-mcp-"));
        s.name = "公司电脑".into();
        let slug_b = s.server_slug();
        assert_ne!(slug_a, slug_b);
    }
}
