//! 下游 MCP 客户端传输层：支持本地 `stdio` 子进程与 `Streamable HTTP` 两种协议。

use anyhow::{anyhow, Context, Result};
use nexus_core::config::{ExternalMcpServerConfig, ExternalMcpTransport};
use nexus_core::process_guard;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex as AsyncMutex};
use tracing::{debug, warn};

/// 已建立连接的下游 MCP 传输会话
pub enum DownstreamClient {
    Stdio(Box<StdioMcpClient>),
    Http(HttpMcpClient),
}

impl DownstreamClient {
    pub async fn connect(
        server_id: &str,
        cfg: &ExternalMcpServerConfig,
        job: Option<&process_guard::ProcessGroupGuard>,
    ) -> Result<Self> {
        match cfg.transport {
            ExternalMcpTransport::Stdio => {
                let client = StdioMcpClient::spawn(server_id, cfg, job).await?;
                Ok(Self::Stdio(Box::new(client)))
            }
            ExternalMcpTransport::Http => {
                let client = HttpMcpClient::new(cfg)?;
                Ok(Self::Http(client))
            }
        }
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        match self {
            Self::Stdio(c) => c.request(method, params, timeout).await,
            Self::Http(c) => c.request(method, params, timeout).await,
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        match self {
            Self::Stdio(c) => c.notify(method, params).await,
            Self::Http(c) => c.notify(method, params).await,
        }
    }

    pub fn is_alive(&self) -> bool {
        match self {
            Self::Stdio(c) => c.is_alive(),
            Self::Http(_) => true,
        }
    }

    pub async fn shutdown(&self) {
        if let Self::Stdio(c) = self {
            c.shutdown().await;
        }
    }
}

// ---------------------------------------------------------------------------
// Stdio 下游客户端
// ---------------------------------------------------------------------------

pub struct StdioMcpClient {
    server_id: String,
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    stdin: AsyncMutex<Option<ChildStdin>>,
    child: AsyncMutex<Option<Child>>,
    pid: Option<u32>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
}

impl StdioMcpClient {
    pub async fn spawn(
        server_id: &str,
        cfg: &ExternalMcpServerConfig,
        job: Option<&process_guard::ProcessGroupGuard>,
    ) -> Result<Self> {
        let program = cfg
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("stdio 模式缺少 command 配置"))?;

        let mut cmd = build_stdio_command(program, &cfg.args);
        if let Some(cwd) = &cfg.cwd {
            cmd.current_dir(cwd);
        }
        for (k, v) in &cfg.env {
            let key = k.trim();
            if !key.is_empty() {
                cmd.env(key, v);
            }
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("启动外部 MCP '{server_id}' 失败（command={program}）"))?;
        let pid = child.id();
        if let (Some(guard), Some(pid)) = (job, pid) {
            process_guard::assign_pid(guard, pid);
        }

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("无法获取外部 MCP stdin 管道"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("无法获取外部 MCP stdout 管道"))?;
        let stderr = child.stderr.take();

        let alive = Arc::new(AtomicBool::new(true));
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // 后台读 stdout：按 JSON-RPC id 路由回对应的 oneshot
        {
            let alive_flag = Arc::clone(&alive);
            let pending_map = Arc::clone(&pending);
            let sid = server_id.to_string();
            tokio::spawn(async move {
                let mut lines = TokioBufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                        debug!(server = %sid, line = %trimmed, "忽略非 JSON stdout 输出");
                        continue;
                    };
                    // 仅将 JSON-RPC 响应（含 id 且不含 method）路由给在途 waiter，
                    // 避免下游服务端主动发起的请求（含 method 和 id）撞号误消费。
                    if msg.get("method").is_none() {
                        if let Some(id_num) = msg.get("id").and_then(|v| v.as_u64()) {
                            let waiter = pending_map
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&id_num);
                            if let Some(tx) = waiter {
                                let _ = tx.send(extract_jsonrpc_result(msg));
                            }
                        }
                    }
                }
                alive_flag.store(false, Ordering::SeqCst);
                let drained: Vec<_> = pending_map
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .drain()
                    .collect();
                for (_, tx) in drained {
                    let _ = tx.send(Err(anyhow!("外部 MCP '{sid}' 进程已退出或断开")));
                }
            });
        }

        // 后台排空 stderr，避免管道写满阻塞子进程
        if let Some(stderr) = stderr {
            let sid = server_id.to_string();
            tokio::spawn(async move {
                let mut lines = TokioBufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let t = line.trim();
                    if !t.is_empty() {
                        debug!(target: "external_mcp", server = %sid, "{t}");
                    }
                }
            });
        }

        Ok(Self {
            server_id: server_id.to_string(),
            next_id: AtomicU64::new(1),
            alive,
            stdin: AsyncMutex::new(Some(stdin)),
            child: AsyncMutex::new(Some(child)),
            pid,
            pending,
        })
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        if !self.is_alive() {
            return Err(anyhow!("外部 MCP '{}' 当前未运行", self.server_id));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);

        let write_res = self.write_line(&payload).await;
        if let Err(err) = write_res {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(err);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("外部 MCP '{}' 响应通道意外关闭", self.server_id)),
            Err(_) => {
                self.pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                Err(anyhow!(
                    "调用外部 MCP '{}' 的 {} 超时（{} 秒）",
                    self.server_id,
                    method,
                    timeout.as_secs()
                ))
            }
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        if !self.is_alive() {
            return Ok(());
        }
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_line(&payload).await
    }

    async fn write_line(&self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_string(value)?;
        line.push('\n');
        let mut guard = self.stdin.lock().await;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| anyhow!("外部 MCP '{}' stdin 已关闭", self.server_id))?;
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.alive.store(false, Ordering::SeqCst);
        {
            let mut stdin = self.stdin.lock().await;
            let _ = stdin.take();
        }
        if let Some(pid) = self.pid {
            process_guard::kill_process_tree_sync(pid);
        }
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        let drained: Vec<_> = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for (_, tx) in drained {
            let _ = tx.send(Err(anyhow!("外部 MCP '{}' 已停止", self.server_id)));
        }
    }
}

/// 跨平台构建外部 stdio MCP 启动命令：
/// Windows 下诸如 `npx`、`uvx`、`npm` 常为 `.cmd` 批处理包装器，直接 `CreateProcess` 可能找不到，
/// 因此仅在常见 Windows `.cmd` 包装器且未带后缀时通过 `cmd.exe /C` 启动，并附加 `CREATE_NO_WINDOW`。
fn build_stdio_command(program: &str, args: &[String]) -> Command {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let lower = program.to_ascii_lowercase();
        let is_cmd_shim = matches!(
            lower.as_str(),
            "npx" | "npm" | "pnpm" | "yarn" | "bunx"
        ) || lower.ends_with(".cmd")
            || lower.ends_with(".bat");
        let mut cmd = if is_cmd_shim {
            let mut c = Command::new("cmd.exe");
            c.arg("/C").arg(program).args(args);
            c
        } else {
            let mut c = Command::new(program);
            c.args(args);
            c
        };
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(unix)]
    {
        let mut cmd = Command::new(program);
        cmd.args(args);
        cmd.process_group(0);
        cmd
    }
}

// ---------------------------------------------------------------------------
// Streamable HTTP 下游客户端
// ---------------------------------------------------------------------------

pub struct HttpMcpClient {
    url: String,
    headers: BTreeMap<String, String>,
    next_id: AtomicU64,
    session_id: Arc<Mutex<Option<String>>>,
}

impl HttpMcpClient {
    pub fn new(cfg: &ExternalMcpServerConfig) -> Result<Self> {
        let url = cfg
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
            .ok_or_else(|| anyhow!("HTTP 模式需要以 http:// 或 https:// 开头的 url"))?
            .to_string();
        Ok(Self {
            url,
            headers: cfg.headers.clone(),
            next_id: AtomicU64::new(1),
            session_id: Arc::new(Mutex::new(None)),
        })
    }

    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let url = self.url.clone();
        let headers = self.headers.clone();
        let session_slot = Arc::clone(&self.session_id);

        tokio::task::spawn_blocking(move || {
            http_post_jsonrpc(&url, &headers, &session_slot, &payload, Some(id), timeout)
        })
        .await
        .map_err(|e| anyhow!("HTTP MCP 请求任务异常: {e}"))?
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let url = self.url.clone();
        let headers = self.headers.clone();
        let session_slot = Arc::clone(&self.session_id);
        let timeout = Duration::from_secs(10);

        let res = tokio::task::spawn_blocking(move || {
            http_post_jsonrpc(&url, &headers, &session_slot, &payload, None, timeout)
        })
        .await
        .map_err(|e| anyhow!("HTTP MCP 通知任务异常: {e}"))?;
        if let Err(e) = res {
            warn!(error = %e, "发送外部 HTTP MCP 通知失败（已忽略）");
        }
        Ok(())
    }
}

fn http_post_jsonrpc(
    url: &str,
    headers: &BTreeMap<String, String>,
    session_slot: &Arc<Mutex<Option<String>>>,
    payload: &Value,
    expected_id: Option<u64>,
    timeout: Duration,
) -> Result<Value> {
    let tls = ureq::native_tls::TlsConnector::new()
        .map_err(|e| anyhow!("初始化 TLS 失败: {e}"))?;
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10).min(timeout))
        .timeout_read(timeout)
        .tls_connector(Arc::new(tls));
    if !is_loopback_url(url) {
        if let Some(proxy_str) = env_proxy_for_remote() {
            if let Ok(proxy) = ureq::Proxy::new(&proxy_str) {
                builder = builder.proxy(proxy);
            }
        }
    }
    let agent = builder.build();

    let mut req = agent
        .post(url)
        .set("Content-Type", "application/json")
        .set("Accept", "application/json, text/event-stream");
    if let Some(sid) = session_slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        req = req.set("Mcp-Session-Id", &sid);
    }
    for (k, v) in headers {
        let key = k.trim();
        if !key.is_empty() {
            req = req.set(key, v);
        }
    }

    let resp = match req.send_string(&payload.to_string()) {
        Ok(r) => r,
        Err(ureq::Error::Status(code, r)) => {
            let body = r.into_string().unwrap_or_default();
            return Err(anyhow!("下游 HTTP MCP 返回 HTTP {code}: {body}"));
        }
        Err(ureq::Error::Transport(t)) => {
            return Err(anyhow!("连接下游 HTTP MCP 失败 ({url}): {t}"));
        }
    };

    if let Some(sid) = resp.header("Mcp-Session-Id").or_else(|| resp.header("mcp-session-id")) {
        let sid = sid.trim();
        if !sid.is_empty() {
            *session_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.to_string());
        }
    }

    if expected_id.is_none() || resp.status() == 202 || resp.status() == 204 {
        return Ok(Value::Null);
    }

    let content_type = resp
        .header("Content-Type")
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("text/event-stream") {
        let reader = BufReader::new(resp.into_reader());
        let mut last_msg: Option<Value> = None;
        for line in reader.lines() {
            let line = line.context("读取下游 SSE 响应流失败")?;
            let trimmed = line.trim();
            let Some(data) = trimmed.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(data) {
                if val.get("id").and_then(|v| v.as_u64()) == expected_id {
                    return extract_jsonrpc_result(val);
                }
                if val.get("result").is_some() || val.get("error").is_some() {
                    last_msg = Some(val);
                }
            }
        }
        if let Some(val) = last_msg {
            return extract_jsonrpc_result(val);
        }
        return Err(anyhow!("下游 SSE 响应中未包含匹配的 JSON-RPC 结果"));
    }

    let body = resp.into_string().context("读取下游 HTTP MCP 响应体失败")?;
    if body.trim().is_empty() {
        return Ok(Value::Null);
    }
    let val: Value = serde_json::from_str(&body)
        .with_context(|| format!("下游 HTTP MCP 返回的不是合法 JSON: {body}"))?;
    extract_jsonrpc_result(val)
}

fn is_loopback_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if let Some(r) = authority.strip_prefix('[') {
        r.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn env_proxy_for_remote() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            let t = val.trim();
            if !t.is_empty() {
                return Some(if t.contains("://") {
                    t.to_string()
                } else {
                    format!("http://{t}")
                });
            }
        }
    }
    None
}

fn extract_jsonrpc_result(msg: Value) -> Result<Value> {
    if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(|v| v.as_i64()).unwrap_or(-32000);
        let message = err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("下游 MCP 返回错误");
        return Err(anyhow!("下游 MCP 错误 ({code}): {message}"));
    }
    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
}
