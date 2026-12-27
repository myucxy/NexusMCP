//! 外部 MCP 聚合网关插件（`nexus-plugin-mcp`）：
//! 接入本机任意数量 `stdio` / `Streamable HTTP` MCP 服务器，自动发现其 tools / resources / prompts，
//! 按 `<server_id>__<name>` 命名空间隔离后合并进 NexusMCP 统一端点，支持热插拔与细粒度按工具开关。

pub mod client;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use client::DownstreamClient;
use nexus_core::config::{ExternalMcpServerConfig, ExternalMcpTransport};
use nexus_core::process_guard;
use nexus_core::{ToolContext, ToolDefinition, ToolPlugin, ToolResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tracing::{info, warn};

const NAMESPACE_SEP: &str = "__";
const EXT_RESOURCE_PREFIX: &str = "nexus-ext://";

pub type ToolsChangedCallback = Arc<dyn Fn() + Send + Sync>;

/// 单个外部 MCP 工具的展示摘要（供桌面 GUI 逐项勾选开关）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredToolInfo {
    pub raw_name: String,
    pub exposed_name: String,
    pub description: String,
    pub disabled: bool,
}

/// 单个外部 MCP 的实时运行状态快照（供桌面 GUI 渲染）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalMcpStatus {
    pub id: String,
    pub enabled: bool,
    pub transport: ExternalMcpTransport,
    pub connected: bool,
    pub connecting: bool,
    pub server_name: Option<String>,
    pub server_version: Option<String>,
    pub tools: Vec<DiscoveredToolInfo>,
    pub resources_count: usize,
    pub prompts_count: usize,
    pub last_error: Option<String>,
    pub updated_at: Option<DateTime<Utc>>,
}

struct ManagedServer {
    id: String,
    config: ExternalMcpServerConfig,
    client: Option<Arc<DownstreamClient>>,
    connecting: bool,
    server_name: Option<String>,
    server_version: Option<String>,
    /// 已发现的下游原始工具定义
    raw_tools: Vec<ToolDefinition>,
    /// 已发现的下游原始 resources（带下游原始 uri）
    raw_resources: Vec<Value>,
    /// 已发现的下游原始 prompts
    raw_prompts: Vec<Value>,
    last_error: Option<String>,
    updated_at: Option<DateTime<Utc>>,
}

impl ManagedServer {
    fn new(id: String, config: ExternalMcpServerConfig) -> Self {
        Self {
            id,
            config,
            client: None,
            connecting: false,
            server_name: None,
            server_version: None,
            raw_tools: Vec::new(),
            raw_resources: Vec::new(),
            raw_prompts: Vec::new(),
            last_error: None,
            updated_at: None,
        }
    }

    fn disabled_set(&self) -> HashSet<&str> {
        self.config
            .disabled_tools
            .iter()
            .map(String::as_str)
            .collect()
    }

    fn exposed_tools(&self) -> Vec<ToolDefinition> {
        if !self.config.enabled || self.client.is_none() {
            return Vec::new();
        }
        let disabled = self.disabled_set();
        self.raw_tools
            .iter()
            .filter(|t| !disabled.contains(t.name.as_str()))
            .map(|t| {
                let mut cloned = t.clone();
                cloned.name = make_namespaced(&self.id, &t.name);
                cloned.description = format!("[{}] {}", self.id, t.description);
                cloned
            })
            .collect()
    }

    fn exposed_resources(&self) -> Vec<Value> {
        if !self.config.enabled || self.client.is_none() {
            return Vec::new();
        }
        self.raw_resources
            .iter()
            .filter_map(|r| {
                let mut obj = r.as_object()?.clone();
                let raw_uri = obj.get("uri")?.as_str()?;
                obj.insert(
                    "uri".to_string(),
                    Value::String(make_resource_uri(&self.id, raw_uri)),
                );
                if let Some(name) = obj.get("name").and_then(|v| v.as_str()) {
                    obj.insert("name".to_string(), Value::String(format!("[{}] {name}", self.id)));
                }
                Some(Value::Object(obj))
            })
            .collect()
    }

    fn exposed_prompts(&self) -> Vec<Value> {
        if !self.config.enabled || self.client.is_none() {
            return Vec::new();
        }
        self.raw_prompts
            .iter()
            .filter_map(|p| {
                let mut obj = p.as_object()?.clone();
                let raw_name = obj.get("name")?.as_str()?;
                obj.insert(
                    "name".to_string(),
                    Value::String(make_namespaced(&self.id, raw_name)),
                );
                if let Some(desc) = obj.get("description").and_then(|v| v.as_str()) {
                    obj.insert(
                        "description".to_string(),
                        Value::String(format!("[{}] {desc}", self.id)),
                    );
                }
                Some(Value::Object(obj))
            })
            .collect()
    }

    fn status(&self) -> ExternalMcpStatus {
        let disabled = self.disabled_set();
        let connected = self
            .client
            .as_ref()
            .map(|c| c.is_alive())
            .unwrap_or(false);
        let tools = self
            .raw_tools
            .iter()
            .map(|t| DiscoveredToolInfo {
                raw_name: t.name.clone(),
                exposed_name: make_namespaced(&self.id, &t.name),
                description: t.description.clone(),
                disabled: disabled.contains(t.name.as_str()),
            })
            .collect();
        ExternalMcpStatus {
            id: self.id.clone(),
            enabled: self.config.enabled,
            transport: self.config.transport,
            connected,
            connecting: self.connecting,
            server_name: self.server_name.clone(),
            server_version: self.server_version.clone(),
            tools,
            resources_count: self.raw_resources.len(),
            prompts_count: self.raw_prompts.len(),
            last_error: self.last_error.clone(),
            updated_at: self.updated_at,
        }
    }
}

/// 外部 MCP 聚合管理器：既向主 `ToolRegistry` 提供动态聚合插件，又供桌面 GUI 实时控制与热更新。
pub struct ExternalMcpManager {
    servers: RwLock<BTreeMap<String, ManagedServer>>,
    job: Option<process_guard::ProcessGroupGuard>,
    on_tools_changed: RwLock<Option<ToolsChangedCallback>>,
}

impl ExternalMcpManager {
    pub fn new() -> Self {
        Self {
            servers: RwLock::new(BTreeMap::new()),
            job: process_guard::create_kill_on_close_guard(),
            on_tools_changed: RwLock::new(None),
        }
    }

    pub fn set_tools_changed_callback(&self, cb: ToolsChangedCallback) {
        *self
            .on_tools_changed
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    fn fire_tools_changed(&self) {
        let cb = self
            .on_tools_changed
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    /// 读取所有已配置外部 MCP 的状态快照
    pub fn statuses(&self) -> Vec<ExternalMcpStatus> {
        self.servers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(ManagedServer::status)
            .collect()
    }

    /// 按最新配置热同步所有外部 MCP（多台下游 MCP 并发连接与发现，互不拖累）：
    /// - 删除或禁用的服务器会被关闭并释放子进程；
    /// - 仅变更 `disabled_tools` 时无需重连，立即生效；
    /// - 新增、重新启用或连接参数变更的服务器会并发建立连接并自动拉取能力清单。
    pub async fn sync_config(self: &Arc<Self>, desired: &BTreeMap<String, ExternalMcpServerConfig>) {
        let mut to_shutdown: Vec<Arc<DownstreamClient>> = Vec::new();
        let mut to_connect: Vec<(String, ExternalMcpServerConfig)> = Vec::new();

        {
            let mut map = self.servers.write().unwrap_or_else(|e| e.into_inner());

            // 1. 移除已删除的服务器
            let removed_ids: Vec<String> = map
                .keys()
                .filter(|id| !desired.contains_key(*id))
                .cloned()
                .collect();
            for id in removed_ids {
                if let Some(old) = map.remove(&id) {
                    if let Some(c) = old.client {
                        to_shutdown.push(c);
                    }
                }
            }

            // 2. 新增或更新
            for (id, new_cfg) in desired {
                match map.get_mut(id) {
                    Some(existing) => {
                        let conn_changed = connection_params_changed(&existing.config, new_cfg);
                        existing.config = new_cfg.clone();
                        if !new_cfg.enabled {
                            if let Some(c) = existing.client.take() {
                                to_shutdown.push(c);
                            }
                            existing.connecting = false;
                            existing.last_error = None;
                        } else if conn_changed
                            || existing
                                .client
                                .as_ref()
                                .map(|c| !c.is_alive())
                                .unwrap_or(true)
                        {
                            if let Some(c) = existing.client.take() {
                                to_shutdown.push(c);
                            }
                            existing.connecting = true;
                            existing.last_error = None;
                            to_connect.push((id.clone(), new_cfg.clone()));
                        }
                    }
                    None => {
                        let mut rec = ManagedServer::new(id.clone(), new_cfg.clone());
                        if new_cfg.enabled {
                            rec.connecting = true;
                            to_connect.push((id.clone(), new_cfg.clone()));
                        }
                        map.insert(id.clone(), rec);
                    }
                }
            }
        }

        for client in to_shutdown {
            client.shutdown().await;
        }

        let mut join_set = tokio::task::JoinSet::new();
        for (id, cfg) in to_connect {
            let mgr = Arc::clone(self);
            join_set.spawn(async move {
                mgr.connect_and_discover(&id, &cfg).await;
            });
        }
        while join_set.join_next().await.is_some() {}

        self.fire_tools_changed();
    }

    /// 单独重连指定外部 MCP
    pub async fn reconnect(&self, server_id: &str) -> Result<()> {
        let (cfg, old_client) = {
            let mut map = self.servers.write().unwrap_or_else(|e| e.into_inner());
            let rec = map
                .get_mut(server_id)
                .ok_or_else(|| anyhow!("未找到外部 MCP: {server_id}"))?;
            if !rec.config.enabled {
                return Err(anyhow!("外部 MCP '{server_id}' 当前处于禁用状态"));
            }
            rec.connecting = true;
            rec.last_error = None;
            (rec.config.clone(), rec.client.take())
        };
        if let Some(old) = old_client {
            old.shutdown().await;
        }
        self.connect_and_discover(server_id, &cfg).await;
        self.fire_tools_changed();
        Ok(())
    }

    /// 关闭所有外部 MCP 连接与子进程（应用退出时调用）
    pub async fn shutdown_all(&self) {
        let clients: Vec<Arc<DownstreamClient>> = {
            let mut map = self.servers.write().unwrap_or_else(|e| e.into_inner());
            map.values_mut().filter_map(|s| s.client.take()).collect()
        };
        for c in clients {
            c.shutdown().await;
        }
    }

    async fn connect_and_discover(&self, id: &str, cfg: &ExternalMcpServerConfig) {
        let timeout = Duration::from_secs(cfg.timeout_secs.clamp(5, 300));
        match self.probe_server(id, cfg, timeout).await {
            Ok(probe) => {
                info!(
                    server = %id,
                    tools = probe.tools.len(),
                    resources = probe.resources.len(),
                    prompts = probe.prompts.len(),
                    "外部 MCP 已连接并自动聚合能力"
                );
                let orphan_client = {
                    let mut map = self.servers.write().unwrap_or_else(|e| e.into_inner());
                    if let Some(rec) = map.get_mut(id) {
                        // 防止并发热更新期间该条目已被禁用或删除
                        if rec.config.enabled {
                            rec.client = Some(probe.client);
                            rec.connecting = false;
                            rec.server_name = probe.server_name;
                            rec.server_version = probe.server_version;
                            rec.raw_tools = probe.tools;
                            rec.raw_resources = probe.resources;
                            rec.raw_prompts = probe.prompts;
                            rec.last_error = None;
                            rec.updated_at = Some(Utc::now());
                            None
                        } else {
                            Some(probe.client)
                        }
                    } else {
                        Some(probe.client)
                    }
                };
                if let Some(client) = orphan_client {
                    client.shutdown().await;
                }
            }
            Err(err) => {
                let msg = format!("{err:#}");
                warn!(server = %id, error = %msg, "外部 MCP 连接或能力探测失败");
                let mut map = self.servers.write().unwrap_or_else(|e| e.into_inner());
                if let Some(rec) = map.get_mut(id) {
                    rec.client = None;
                    rec.connecting = false;
                    rec.last_error = Some(msg);
                    rec.updated_at = Some(Utc::now());
                }
            }
        }
    }

    async fn probe_server(
        &self,
        id: &str,
        cfg: &ExternalMcpServerConfig,
        timeout: Duration,
    ) -> Result<ProbeOutcome> {
        let client = Arc::new(DownstreamClient::connect(id, cfg, self.job.as_ref()).await?);

        let init_res = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {
                        "name": "NexusMCP",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
                timeout,
            )
            .await;
        let init_val = match init_res {
            Ok(v) => v,
            Err(e) => {
                client.shutdown().await;
                return Err(e);
            }
        };

        let _ = client.notify("notifications/initialized", json!({})).await;

        let server_name = init_val
            .pointer("/serverInfo/name")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let server_version = init_val
            .pointer("/serverInfo/version")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        // 自动拉取 tools/list
        let tools_val = match client.request("tools/list", json!({}), timeout).await {
            Ok(v) => v,
            Err(e) => {
                warn!(server = %id, error = %e, "下游不支持 tools/list 或返回错误，按空工具集处理");
                json!({})
            }
        };
        let tools: Vec<ToolDefinition> = tools_val
            .get("tools")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(parse_downstream_tool)
                    .collect()
            })
            .unwrap_or_default();

        // 若下游声明了 resources 能力，自动拉取 resources/list
        let resources = if init_val.pointer("/capabilities/resources").is_some() {
            client
                .request("resources/list", json!({}), timeout)
                .await
                .ok()
                .and_then(|v| v.get("resources").and_then(|a| a.as_array()).cloned())
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        // 若下游声明了 prompts 能力，自动拉取 prompts/list
        let prompts = if init_val.pointer("/capabilities/prompts").is_some() {
            client
                .request("prompts/list", json!({}), timeout)
                .await
                .ok()
                .and_then(|v| v.get("prompts").and_then(|a| a.as_array()).cloned())
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        Ok(ProbeOutcome {
            client,
            server_name,
            server_version,
            tools,
            resources,
            prompts,
        })
    }

    async fn get_client_for(&self, server_id: &str) -> Result<(Arc<DownstreamClient>, Duration)> {
        let (existing, cfg) = {
            let map = self.servers.read().unwrap_or_else(|e| e.into_inner());
            let rec = map
                .get(server_id)
                .ok_or_else(|| anyhow!("未找到外部 MCP: {server_id}"))?;
            if !rec.config.enabled {
                return Err(anyhow!("外部 MCP '{server_id}' 已禁用"));
            }
            (rec.client.clone(), rec.config.clone())
        };
        let timeout = Duration::from_secs(cfg.timeout_secs.clamp(5, 300));
        if let Some(c) = existing {
            if c.is_alive() {
                return Ok((c, timeout));
            }
        }
        // stdio 子进程意外断开且开启 auto_restart 时，按需自动拉起一次
        if cfg.auto_restart {
            self.connect_and_discover(server_id, &cfg).await;
            let map = self.servers.read().unwrap_or_else(|e| e.into_inner());
            if let Some(rec) = map.get(server_id) {
                if let Some(c) = &rec.client {
                    if c.is_alive() {
                        return Ok((Arc::clone(c), timeout));
                    }
                }
            }
        }
        Err(anyhow!("外部 MCP '{server_id}' 当前未连接"))
    }
}

impl Default for ExternalMcpManager {
    fn default() -> Self {
        Self::new()
    }
}

struct ProbeOutcome {
    client: Arc<DownstreamClient>,
    server_name: Option<String>,
    server_version: Option<String>,
    tools: Vec<ToolDefinition>,
    resources: Vec<Value>,
    prompts: Vec<Value>,
}

#[async_trait]
impl ToolPlugin for ExternalMcpManager {
    fn namespace(&self) -> &str {
        "external"
    }

    fn is_dynamic(&self) -> bool {
        true
    }

    fn handles_tool(&self, name: &str) -> bool {
        let Some((server_id, _)) = split_namespaced(name) else {
            return false;
        };
        self.servers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(server_id)
    }

    fn list_tools(&self) -> Vec<ToolDefinition> {
        let map = self.servers.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for server in map.values() {
            out.extend(server.exposed_tools());
        }
        out
    }

    async fn call_tool(&self, name: &str, args: Value, _ctx: &ToolContext) -> Result<ToolResult> {
        let (server_id, raw_tool) = split_namespaced(name)
            .ok_or_else(|| anyhow!("无效的外部工具名: {name}"))?;

        // 细粒度工具开关二次强校验
        {
            let map = self.servers.read().unwrap_or_else(|e| e.into_inner());
            let rec = map
                .get(server_id)
                .ok_or_else(|| anyhow!("未知外部 MCP: {server_id}"))?;
            if !rec.config.enabled {
                return Ok(ToolResult::err_text(format!(
                    "外部 MCP '{server_id}' 已被禁用"
                )));
            }
            if rec.config.disabled_tools.iter().any(|d| d == raw_tool) {
                return Ok(ToolResult::err_text(format!(
                    "工具 '{name}' 已在 NexusMCP 控制台被禁用"
                )));
            }
        }

        let (client, timeout) = match self.get_client_for(server_id).await {
            Ok(pair) => pair,
            Err(e) => return Ok(ToolResult::err_text(format!("{e:#}"))),
        };
        let raw_result = match client
            .request(
                "tools/call",
                json!({
                    "name": raw_tool,
                    "arguments": args,
                }),
                timeout,
            )
            .await
        {
            Ok(val) => val,
            Err(e) => return Ok(ToolResult::err_text(format!("{e:#}"))),
        };

        if let Ok(parsed) = serde_json::from_value::<ToolResult>(raw_result.clone()) {
            Ok(parsed)
        } else {
            Ok(ToolResult::ok_text(
                serde_json::to_string_pretty(&raw_result).unwrap_or_else(|_| raw_result.to_string()),
            ))
        }
    }

    fn list_resources(&self) -> Vec<Value> {
        let map = self.servers.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for server in map.values() {
            out.extend(server.exposed_resources());
        }
        out
    }

    async fn read_resource(&self, uri: &str) -> Result<Option<Vec<Value>>> {
        let Some((server_id, raw_uri)) = parse_resource_uri(uri) else {
            return Ok(None);
        };
        let (client, timeout) = self.get_client_for(&server_id).await?;
        let res = client
            .request("resources/read", json!({ "uri": raw_uri }), timeout)
            .await?;
        let contents = res
            .get("contents")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(Some(contents))
    }

    fn list_prompts(&self) -> Vec<Value> {
        let map = self.servers.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for server in map.values() {
            out.extend(server.exposed_prompts());
        }
        out
    }

    async fn get_prompt(&self, name: &str, args: Value) -> Result<Option<Value>> {
        let Some((server_id, raw_prompt)) = split_namespaced(name) else {
            return Ok(None);
        };
        let exists = self
            .servers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(server_id);
        if !exists {
            return Ok(None);
        }
        let (client, timeout) = self.get_client_for(server_id).await?;
        let res = client
            .request(
                "prompts/get",
                json!({
                    "name": raw_prompt,
                    "arguments": args,
                }),
                timeout,
            )
            .await?;
        Ok(Some(res))
    }
}

// ---------------------------------------------------------------------------
// 命名空间与解析辅助
// ---------------------------------------------------------------------------

pub fn make_namespaced(server_id: &str, raw_name: &str) -> String {
    format!("{server_id}{NAMESPACE_SEP}{raw_name}")
}

pub fn split_namespaced(full: &str) -> Option<(&str, &str)> {
    let (prefix, rest) = full.split_once(NAMESPACE_SEP)?;
    if prefix.is_empty() || rest.is_empty() {
        return None;
    }
    Some((prefix, rest))
}

fn make_resource_uri(server_id: &str, raw_uri: &str) -> String {
    format!("{EXT_RESOURCE_PREFIX}{server_id}/{}", percent_encode(raw_uri))
}

fn parse_resource_uri(uri: &str) -> Option<(String, String)> {
    let rest = uri.strip_prefix(EXT_RESOURCE_PREFIX)?;
    let (server_id, encoded) = rest.split_once('/')?;
    if server_id.is_empty() || encoded.is_empty() {
        return None;
    }
    let decoded = percent_decode(encoded)?;
    Some((server_id.to_string(), decoded))
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16)?;
            let h2 = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((h1 << 4) | h2) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn parse_downstream_tool(item: &Value) -> Option<ToolDefinition> {
    let name = item.get("name")?.as_str()?.to_string();
    let description = item
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let input_schema = item
        .get("inputSchema")
        .cloned()
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
    let annotations = item
        .get("annotations")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    Some(ToolDefinition {
        name,
        description,
        input_schema,
        annotations,
    })
}

fn connection_params_changed(a: &ExternalMcpServerConfig, b: &ExternalMcpServerConfig) -> bool {
    a.transport != b.transport
        || a.command != b.command
        || a.args != b.args
        || a.env != b.env
        || a.cwd != b.cwd
        || a.url != b.url
        || a.headers != b.headers
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_core::config::{SecurityConfig, TrashConfig};
    use nexus_core::{PathGuard, ToolContent, TrashManager};
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    /// 启动一个极简本地 HTTP Mock MCP 服务器用于端到端聚合测试
    fn spawn_mock_http_mcp() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                handle_mock_conn(stream);
            }
        });
        format!("http://{addr}/mcp")
    }

    fn handle_mock_conn(mut stream: std::net::TcpStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        while let Ok(n) = stream.read(&mut tmp) {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if buf.len() >= end + content_len {
                    break;
                }
            }
        }
        let Some(end) = header_end else { return };
        let body = &buf[end..buf.len().min(end + content_len)];
        let req: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");

        if id.is_none() {
            let _ = stream.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            return;
        }
        let id = id.unwrap();
        let result = match method {
            "initialize" => json!({
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": {}, "resources": {}, "prompts": {} },
                "serverInfo": { "name": "mock-downstream", "version": "1.2.3" }
            }),
            "tools/list" => json!({
                "tools": [
                    {
                        "name": "echo",
                        "description": "回显输入文本",
                        "inputSchema": { "type": "object", "properties": { "msg": { "type": "string" } } }
                    },
                    {
                        "name": "dangerous",
                        "description": "将被禁用的工具",
                        "inputSchema": { "type": "object", "properties": {} }
                    }
                ]
            }),
            "tools/call" => {
                let msg = req
                    .pointer("/params/arguments/msg")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                json!({
                    "content": [{ "type": "text", "text": format!("echo:{msg}") }]
                })
            }
            "resources/list" => json!({
                "resources": [{ "uri": "note://hello", "name": "Hello Note", "mimeType": "text/plain" }]
            }),
            "resources/read" => {
                let u = req.pointer("/params/uri").and_then(|v| v.as_str()).unwrap_or("");
                json!({
                    "contents": [{ "uri": u, "mimeType": "text/plain", "text": "note-body" }]
                })
            }
            "prompts/list" => json!({
                "prompts": [{ "name": "summarize", "description": "总结内容" }]
            }),
            "prompts/get" => json!({
                "description": "总结",
                "messages": [{ "role": "user", "content": { "type": "text", "text": "please summarize" } }]
            }),
            _ => json!({}),
        };
        let resp_body = json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: mock-sess\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            resp_body.len(),
            resp_body
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    }

    #[tokio::test]
    async fn aggregates_http_mcp_tools_resources_prompts_and_respects_disabled_tools() {
        let url = spawn_mock_http_mcp();
        let manager = Arc::new(ExternalMcpManager::new());

        let mut servers = BTreeMap::new();
        servers.insert(
            "notes".to_string(),
            ExternalMcpServerConfig {
                enabled: true,
                transport: ExternalMcpTransport::Http,
                url: Some(url),
                disabled_tools: vec!["dangerous".to_string()],
                ..Default::default()
            },
        );
        manager.sync_config(&servers).await;

        // 1. 工具发现与细粒度过滤
        let tools = manager.list_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "notes__echo");
        assert!(tools[0].description.starts_with("[notes]"));

        // 2. 代理调用启用工具 & 拦截禁用工具
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolContext {
            path_guard: PathGuard::new(
                std::slice::from_ref(&dir.path().to_path_buf()),
                false,
                &SecurityConfig::default(),
            )
            .unwrap(),
            trash: TrashManager::new(TrashConfig::default()),
            max_read_bytes: 64 * 1024,
            allow_permanent_delete: false,
            exec: Default::default(),
        };
        let res = manager
            .call_tool("notes__echo", json!({ "msg": "hi" }), &ctx)
            .await
            .unwrap();
        assert!(res.is_error.is_none());
        match &res.content[0] {
            ToolContent::Text { text } => assert_eq!(text, "echo:hi"),
            other => panic!("unexpected content: {other:?}"),
        }

        let blocked = manager
            .call_tool("notes__dangerous", json!({}), &ctx)
            .await
            .unwrap();
        assert_eq!(blocked.is_error, Some(true));

        // 3. Resources 代理聚合
        let resources = manager.list_resources();
        assert_eq!(resources.len(), 1);
        let proxy_uri = resources[0]["uri"].as_str().unwrap();
        assert!(proxy_uri.starts_with("nexus-ext://notes/"));
        let contents = manager.read_resource(proxy_uri).await.unwrap().unwrap();
        assert_eq!(contents[0]["text"], json!("note-body"));

        // 4. Prompts 代理聚合
        let prompts = manager.list_prompts();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0]["name"], json!("notes__summarize"));
        let prompt = manager
            .get_prompt("notes__summarize", json!({}))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            prompt["messages"][0]["content"]["text"],
            json!("please summarize")
        );

        // 5. 状态快照准确
        let statuses = manager.statuses();
        assert_eq!(statuses.len(), 1);
        assert!(statuses[0].connected);
        assert_eq!(statuses[0].server_name.as_deref(), Some("mock-downstream"));
        assert_eq!(statuses[0].tools.len(), 2);
        assert_eq!(statuses[0].resources_count, 1);
        assert_eq!(statuses[0].prompts_count, 1);
    }

    /// 真实子进程 StdioMcpClient 端到端测试：验证 JSON-RPC over stdin/stdout 握手、自动发现、
    /// 下游主动服务端请求不会误消费 waiter、命名空间代理调用与优雅退出。
    #[cfg(windows)]
    #[tokio::test]
    async fn aggregates_real_stdio_mcp_subprocess() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("mock_stdio_mcp.ps1");
        std::fs::write(
            &script,
            r#"[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
while (($line = [Console]::In.ReadLine()) -ne $null) {
    if ([string]::IsNullOrWhiteSpace($line)) { continue }
    $req = $line | ConvertFrom-Json
    if ($null -eq $req.id) { continue }
    switch ($req.method) {
        'initialize' {
            $resp = @{ jsonrpc='2.0'; id=$req.id; result=@{ protocolVersion='2025-03-26'; capabilities=@{ tools=@{} }; serverInfo=@{ name='ps-mock'; version='0.1' } } }
        }
        'tools/list' {
            # 故意在回复前发一条 id 相同的服务端主动请求，验证 client 过滤 method 不撞号
            $ping = @{ jsonrpc='2.0'; id=$req.id; method='ping'; params=@{} } | ConvertTo-Json -Compress
            [Console]::Out.WriteLine($ping)
            [Console]::Out.Flush()
            $resp = @{ jsonrpc='2.0'; id=$req.id; result=@{ tools=@(@{ name='ping_local'; description='stdio test'; inputSchema=@{ type='object'; properties=@{} } }) } }
        }
        'tools/call' {
            $resp = @{ jsonrpc='2.0'; id=$req.id; result=@{ content=@(@{ type='text'; text='pong-from-stdio' }) } }
        }
        default {
            $resp = @{ jsonrpc='2.0'; id=$req.id; result=@{} }
        }
    }
    $out = $resp | ConvertTo-Json -Depth 10 -Compress
    [Console]::Out.WriteLine($out)
    [Console]::Out.Flush()
}
"#,
        )
        .unwrap();

        let manager = Arc::new(ExternalMcpManager::new());
        let mut servers = BTreeMap::new();
        servers.insert(
            "localps".to_string(),
            ExternalMcpServerConfig {
                enabled: true,
                transport: ExternalMcpTransport::Stdio,
                command: Some("powershell.exe".to_string()),
                args: vec![
                    "-NoProfile".into(),
                    "-ExecutionPolicy".into(),
                    "Bypass".into(),
                    "-File".into(),
                    script.display().to_string(),
                ],
                timeout_secs: 15,
                ..Default::default()
            },
        );
        manager.sync_config(&servers).await;

        let tools = manager.list_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "localps__ping_local");

        let ctx = ToolContext {
            path_guard: PathGuard::new(
                std::slice::from_ref(&dir.path().to_path_buf()),
                false,
                &SecurityConfig::default(),
            )
            .unwrap(),
            trash: TrashManager::new(TrashConfig::default()),
            max_read_bytes: 64 * 1024,
            allow_permanent_delete: false,
            exec: Default::default(),
        };
        let res = manager
            .call_tool("localps__ping_local", json!({}), &ctx)
            .await
            .unwrap();
        assert!(res.is_error.is_none());
        match &res.content[0] {
            ToolContent::Text { text } => assert_eq!(text, "pong-from-stdio"),
            other => panic!("unexpected content: {other:?}"),
        }

        manager.shutdown_all().await;
    }
}
