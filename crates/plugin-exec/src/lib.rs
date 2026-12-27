use anyhow::{anyhow, Result};
use async_trait::async_trait;
use nexus_core::process_guard;
use nexus_core::{
    AccessMode, ExecMode, ToolAnnotations, ToolContext, ToolDefinition, ToolPlugin, ToolResult,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{oneshot, Semaphore};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 同步 `cmd_run` 最大并发数，防止 AI 失控循环耗尽 CPU
const MAX_CONCURRENT_RUNS: usize = 4;
/// 托管后台进程最大数量
const MAX_BG_PROCESSES: usize = 8;
/// 已退出后台进程历史记录保留上限（防止长期运行内存无限增长）
const MAX_FINISHED_BG_RECORDS: usize = 16;

/// 内置高危命令子串拦截（不区分大小写，仅作为基础防呆护栏，不构成安全沙箱）
const DEFAULT_DENIED_PATTERNS: &[&str] = &[
    "format c:",
    "format d:",
    "format-volume",
    "clear-disk",
    "diskpart",
    "bcdedit",
    "shutdown ",
    "reg delete",
    "rm -rf /",
    "rm -rf /*",
    "mkfs.",
    ":(){:|:&};:",
];

struct BgOutput {
    buf: VecDeque<u8>,
    cap: usize,
    total_bytes: u64,
    truncated: bool,
}

impl BgOutput {
    fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::new(),
            cap: cap.max(1024),
            total_bytes: 0,
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.total_bytes += chunk.len() as u64;
        for &b in chunk {
            if self.buf.len() >= self.cap {
                self.buf.pop_front();
                self.truncated = true;
            }
            self.buf.push_back(b);
        }
    }

    fn snapshot_string(&self) -> (String, bool, u64) {
        let bytes: Vec<u8> = self.buf.iter().copied().collect();
        (
            String::from_utf8_lossy(&bytes).into_owned(),
            self.truncated,
            self.total_bytes,
        )
    }
}

struct BgProcess {
    id: String,
    command: String,
    cwd: String,
    shell: String,
    pid: Option<u32>,
    started: Instant,
    stdout: Arc<Mutex<BgOutput>>,
    stderr: Arc<Mutex<BgOutput>>,
    exit_code: Arc<Mutex<Option<Option<i32>>>>,
    child: Arc<tokio::sync::Mutex<Option<tokio::process::Child>>>,
}

/// 待本地用户授权确认的命令请求（用于 `ExecMode::Approval` 逐次弹窗授权模式）
#[derive(Debug, Clone)]
pub struct PendingCommandApproval {
    pub id: u64,
    /// 工具类型（`"cmd_run"` 或 `"cmd_start"`）
    pub kind: String,
    pub command: String,
    pub cwd: String,
    pub shell: String,
    pub env_keys: Vec<String>,
    pub created_at: Instant,
}

struct PendingApprovalEntry {
    info: PendingCommandApproval,
    responder: oneshot::Sender<bool>,
}

/// 当等待授权的 Future 被客户端取消或提前丢弃时，自动清理队列中的陈旧弹窗条目
struct ApprovalQueueGuard {
    id: u64,
    queue: Arc<Mutex<Vec<PendingApprovalEntry>>>,
}

impl Drop for ApprovalQueueGuard {
    fn drop(&mut self) {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.retain(|e| e.info.id != self.id);
    }
}

type ApprovalNotifyCallback = Arc<dyn Fn() + Send + Sync>;

pub struct ExecPlugin {
    run_limiter: Arc<Semaphore>,
    next_id: AtomicU64,
    next_approval_id: AtomicU64,
    bg_processes: Arc<tokio::sync::Mutex<HashMap<String, Arc<BgProcess>>>>,
    pending_approvals: Arc<Mutex<Vec<PendingApprovalEntry>>>,
    approval_notify: Arc<Mutex<Option<ApprovalNotifyCallback>>>,
    job: Option<process_guard::ProcessGroupGuard>,
}

impl ExecPlugin {
    pub fn new() -> Self {
        Self {
            run_limiter: Arc::new(Semaphore::new(MAX_CONCURRENT_RUNS)),
            next_id: AtomicU64::new(1),
            next_approval_id: AtomicU64::new(1),
            bg_processes: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            pending_approvals: Arc::new(Mutex::new(Vec::new())),
            approval_notify: Arc::new(Mutex::new(None)),
            job: process_guard::create_kill_on_close_guard(),
        }
    }

    /// 注册桌面 GUI 授权唤醒回调：收到新命令请求时自动拉起/聚焦窗口并重绘
    pub fn set_approval_notify(&self, cb: ApprovalNotifyCallback) {
        *self.approval_notify.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    /// 查询当前等待本地用户确认的命令列表
    pub fn pending_approvals(&self) -> Vec<PendingCommandApproval> {
        self.pending_approvals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|e| e.info.clone())
            .collect()
    }

    /// 本地用户点击「允许执行」或「拒绝」时回传审批结果
    pub fn resolve_approval(&self, id: u64, approved: bool) -> bool {
        let entry = {
            let mut q = self.pending_approvals.lock().unwrap_or_else(|e| e.into_inner());
            q.iter().position(|e| e.info.id == id).map(|idx| q.remove(idx))
        };
        if let Some(entry) = entry {
            let _ = entry.responder.send(approved);
            true
        } else {
            false
        }
    }

    /// 拒绝所有挂起中的命令授权（用于关闭命令执行功能或退出应用时快速释放等待中的 MCP 调用）
    pub fn reject_all_approvals(&self) {
        let entries: Vec<PendingApprovalEntry> = {
            let mut q = self.pending_approvals.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *q)
        };
        for entry in entries {
            let _ = entry.responder.send(false);
        }
    }

    async fn await_user_approval(
        &self,
        kind: &str,
        command: &str,
        cwd: &std::path::Path,
        shell: &str,
        env: &HashMap<String, String>,
    ) -> Result<()> {
        let notify = self
            .approval_notify
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(notify) = notify else {
            return Err(anyhow!(
                "当前处于「逐次人工弹窗授权」模式，但未检测到桌面控制台（无头 serve / stdio 模式无法弹窗确认）；请通过桌面控制台运行，或在 config.toml 中将 exec.mode 改为 allowlist / unrestricted"
            ));
        };

        let id = self.next_approval_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let mut env_keys: Vec<String> = env
            .keys()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty())
            .collect();
        env_keys.sort();

        {
            let mut q = self.pending_approvals.lock().unwrap_or_else(|e| e.into_inner());
            q.push(PendingApprovalEntry {
                info: PendingCommandApproval {
                    id,
                    kind: kind.to_string(),
                    command: command.to_string(),
                    cwd: cwd.display().to_string(),
                    shell: shell.to_string(),
                    env_keys,
                    created_at: Instant::now(),
                },
                responder: tx,
            });
        }
        let _guard = ApprovalQueueGuard {
            id,
            queue: Arc::clone(&self.pending_approvals),
        };
        notify();

        match rx.await {
            Ok(true) => Ok(()),
            Ok(false) | Err(_) => Err(anyhow!("本地用户已拒绝执行该命令")),
        }
    }

    fn bind_job(&self, pid: Option<u32>) {
        if let (Some(job), Some(pid)) = (&self.job, pid) {
            process_guard::assign_pid(job, pid);
        }
    }

    /// 停止所有仍在运行的托管后台进程（在 Web UI 关闭 exec.enabled 或服务关闭时调用）
    pub async fn stop_all_background(&self) -> usize {
        let procs: Vec<Arc<BgProcess>> = self
            .bg_processes
            .lock()
            .await
            .values()
            .cloned()
            .collect();
        let mut stopped = 0usize;
        for proc_rec in procs {
            let mut guard = proc_rec.child.lock().await;
            if let Some(mut child) = guard.take() {
                kill_process_tree(proc_rec.pid, &mut child).await;
                *proc_rec.exit_code.lock().unwrap_or_else(|e| e.into_inner()) = Some(None);
                stopped += 1;
            }
        }
        stopped
    }
}

/// 当 `cmd_run` Future 因客户端 `notifications/cancelled` 被提前丢弃时，
/// 兜底强杀整个进程树（`kill_on_drop` 仅结束直接子进程，无法清理孙进程）。
struct ProcessTreeDropGuard {
    pid: Option<u32>,
}

impl ProcessTreeDropGuard {
    fn disarm(&mut self) {
        self.pid = None;
    }
}

impl Drop for ProcessTreeDropGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            process_guard::kill_process_tree_sync(pid);
        }
    }
}

impl Default for ExecPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Deserialize)]
struct RunCmdArgs {
    command: String,
    cwd: Option<String>,
    shell: Option<String>,
    timeout_secs: Option<u64>,
    #[serde(default)]
    env: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct StartCmdArgs {
    command: String,
    cwd: Option<String>,
    shell: Option<String>,
    #[serde(default)]
    env: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct ProcessIdArgs {
    process_id: String,
}

#[async_trait]
impl ToolPlugin for ExecPlugin {
    fn namespace(&self) -> &str {
        "cmd"
    }

    fn list_tools(&self) -> Vec<ToolDefinition> {
        vec![
            ToolDefinition {
                name: "cmd_run".into(),
                description: "在白名单目录内执行本地命令并等待完成（支持白名单直启 / 逐次人工弹窗授权 / 完全放行三种模式，支持不限超时或按秒超时强杀进程树；需在桌面控制台「工作区与安全」或 config.toml 中开启）。".into(),
                annotations: Some(ToolAnnotations {
                    title: Some("执行本地命令".into()),
                    read_only_hint: Some(false),
                    destructive_hint: Some(true),
                    idempotent_hint: Some(false),
                    open_world_hint: Some(true),
                }),
                input_schema: json!({
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "要执行的命令行文本（例如 cargo test --workspace、git status）"
                        },
                        "cwd": {
                            "type": "string",
                            "description": "工作目录（必须位于 allowed_roots 内，留空默认使用第一个白名单目录）"
                        },
                        "shell": {
                            "type": "string",
                            "enum": ["powershell", "cmd", "pwsh", "sh"],
                            "description": "执行所用 Shell（Windows 默认 powershell，其他平台默认 sh）"
                        },
                        "timeout_secs": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "超时时间（秒）；设为 0 或留空且服务端不限超时时等待命令自然结束，否则受服务端 max_timeout_secs 上限约束"
                        },
                        "env": {
                            "type": "object",
                            "additionalProperties": { "type": "string" },
                            "description": "可选的附加环境变量"
                        }
                    }
                }),
            },
            ToolDefinition {
                name: "cmd_start".into(),
                description: "在白名单目录内启动后台长驻命令（如开发服务器/监听任务），立即返回 process_id，可配合 cmd_output 与 cmd_kill 管理。".into(),
                annotations: Some(ToolAnnotations {
                    title: Some("启动后台命令".into()),
                    read_only_hint: Some(false),
                    destructive_hint: Some(true),
                    idempotent_hint: Some(false),
                    open_world_hint: Some(true),
                }),
                input_schema: json!({
                    "type": "object",
                    "required": ["command"],
                    "properties": {
                        "command": { "type": "string" },
                        "cwd": { "type": "string" },
                        "shell": { "type": "string", "enum": ["powershell", "cmd", "pwsh", "sh"] },
                        "env": { "type": "object", "additionalProperties": { "type": "string" } }
                    }
                }),
            },
            ToolDefinition {
                name: "cmd_output".into(),
                description: "查看托管后台进程（cmd_start 启动）的当前运行状态与最新输出缓冲。".into(),
                annotations: Some(ToolAnnotations::read_only("查看后台命令输出")),
                input_schema: json!({
                    "type": "object",
                    "required": ["process_id"],
                    "properties": {
                        "process_id": { "type": "string" }
                    }
                }),
            },
            ToolDefinition {
                name: "cmd_kill".into(),
                description: "强制终止指定 process_id 的托管后台进程及其子进程树。".into(),
                annotations: Some(ToolAnnotations::write("终止后台命令", true, true)),
                input_schema: json!({
                    "type": "object",
                    "required": ["process_id"],
                    "properties": {
                        "process_id": { "type": "string" }
                    }
                }),
            },
            ToolDefinition {
                name: "cmd_list".into(),
                description: "列出当前所有托管后台进程（运行中与最近已退出）的状态摘要。".into(),
                annotations: Some(ToolAnnotations::read_only("列出后台命令")),
                input_schema: json!({
                    "type": "object",
                    "properties": {}
                }),
            },
        ]
    }

    async fn call_tool(&self, name: &str, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        if !ctx.exec.enabled {
            return Ok(ToolResult::err_text(
                "命令执行功能未开启（exec.enabled = false），请在桌面控制台「工作区与安全」页或 config.toml 中开启",
            ));
        }
        let res = match name {
            "cmd_run" => self.run_command(args, ctx).await,
            "cmd_start" => self.start_background(args, ctx).await,
            "cmd_output" => self.get_background_output(args).await,
            "cmd_kill" => self.kill_background(args).await,
            "cmd_list" => self.list_background().await,
            other => return Err(anyhow!("未知 cmd 工具: {other}")),
        };
        match res {
            Ok(ok) => Ok(ok),
            Err(err) => Ok(ToolResult::err_text(format!("{err:#}"))),
        }
    }
}

impl ExecPlugin {
    async fn run_command(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let _permit = self
            .run_limiter
            .acquire()
            .await
            .map_err(|_| anyhow!("命令并发控制器不可用"))?;

        let req: RunCmdArgs = serde_json::from_value(args)?;
        let (abs_cwd, shell, mut cmd) =
            prepare_command(ctx, &req.command, req.cwd.as_deref(), req.shell.as_deref(), &req.env)?;

        if ctx.exec.mode == ExecMode::Approval {
            self.await_user_approval("cmd_run", req.command.trim(), &abs_cwd, &shell, &req.env)
                .await?;
        }

        let timeout_dur = resolve_timeout(
            req.timeout_secs,
            ctx.exec.default_timeout_secs,
            ctx.exec.max_timeout_secs,
        );
        let max_output = ctx.exec.max_output_bytes.max(1024);

        let started = Instant::now();
        let mut child = cmd
            .spawn()
            .map_err(|e| anyhow!("启动命令失败（shell={shell}）: {e}"))?;
        let pid = child.id();
        self.bind_job(pid);
        let mut tree_guard = ProcessTreeDropGuard { pid };

        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("无法获取子进程 stdout 管道"))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("无法获取子进程 stderr 管道"))?;

        let stdout_task = tokio::spawn(read_capped(stdout_pipe, max_output));
        let stderr_task = tokio::spawn(read_capped(stderr_pipe, max_output));

        let (exit_code, success, timed_out) = match timeout_dur {
            Some(limit) => match tokio::time::timeout(limit, child.wait()).await {
                Ok(Ok(status)) => {
                    tree_guard.disarm();
                    (status.code(), status.success(), false)
                }
                Ok(Err(e)) => {
                    tree_guard.disarm();
                    return Err(anyhow!("等待子进程退出失败: {e}"));
                }
                Err(_) => {
                    kill_process_tree(pid, &mut child).await;
                    tree_guard.disarm();
                    (None, false, true)
                }
            },
            None => match child.wait().await {
                Ok(status) => {
                    tree_guard.disarm();
                    (status.code(), status.success(), false)
                }
                Err(e) => {
                    tree_guard.disarm();
                    return Err(anyhow!("等待子进程退出失败: {e}"));
                }
            },
        };

        // 超时强杀后最多再等 2 秒回收残留输出，防止孤儿进程占着管道不关闭
        let (stdout_bytes, stdout_truncated) =
            tokio::time::timeout(Duration::from_secs(2), stdout_task)
                .await
                .ok()
                .and_then(|r| r.ok())
                .and_then(|r| r.ok())
                .unwrap_or_default();
        let (stderr_bytes, stderr_truncated) =
            tokio::time::timeout(Duration::from_secs(2), stderr_task)
                .await
                .ok()
                .and_then(|r| r.ok())
                .and_then(|r| r.ok())
                .unwrap_or_default();

        let duration_ms = started.elapsed().as_millis() as u64;
        let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
        let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

        ToolResult::ok_json(&json!({
            "exit_code": exit_code,
            "success": success,
            "timed_out": timed_out,
            "duration_ms": duration_ms,
            "cwd": abs_cwd.display().to_string(),
            "shell": shell,
            "stdout": stdout,
            "stderr": stderr,
            "stdout_truncated": stdout_truncated,
            "stderr_truncated": stderr_truncated,
        }))
    }

    async fn start_background(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let req: StartCmdArgs = serde_json::from_value(args)?;
        let (abs_cwd, shell, mut cmd) =
            prepare_command(ctx, &req.command, req.cwd.as_deref(), req.shell.as_deref(), &req.env)?;

        if ctx.exec.mode == ExecMode::Approval {
            self.await_user_approval("cmd_start", req.command.trim(), &abs_cwd, &shell, &req.env)
                .await?;
        }

        // 先检查运行中后台任务上限
        {
            let map = self.bg_processes.lock().await;
            let running = map
                .values()
                .filter(|p| p.exit_code.lock().unwrap_or_else(|e| e.into_inner()).is_none())
                .count();
            if running >= MAX_BG_PROCESSES {
                return Err(anyhow!(
                    "运行中的后台进程已达上限（{MAX_BG_PROCESSES}），请先使用 cmd_kill 清理不需要的进程"
                ));
            }
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| anyhow!("启动后台命令失败（shell={shell}）: {e}"))?;
        let pid = child.id();
        self.bind_job(pid);
        let cap = ctx.exec.max_output_bytes.max(1024);

        let stdout_buf = Arc::new(Mutex::new(BgOutput::new(cap)));
        let stderr_buf = Arc::new(Mutex::new(BgOutput::new(cap)));
        let exit_code = Arc::new(Mutex::new(None));

        if let Some(out) = child.stdout.take() {
            let target = Arc::clone(&stdout_buf);
            tokio::spawn(pump_ring(out, target));
        }
        if let Some(err) = child.stderr.take() {
            let target = Arc::clone(&stderr_buf);
            tokio::spawn(pump_ring(err, target));
        }

        let id = format!("proc-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let proc_rec = Arc::new(BgProcess {
            id: id.clone(),
            command: req.command.trim().to_string(),
            cwd: abs_cwd.display().to_string(),
            shell: shell.clone(),
            pid,
            started: Instant::now(),
            stdout: stdout_buf,
            stderr: stderr_buf,
            exit_code: Arc::clone(&exit_code),
            child: Arc::new(tokio::sync::Mutex::new(Some(child))),
        });

        // 后台轮询等待退出状态
        {
            let child_slot = Arc::clone(&proc_rec.child);
            let exit_slot = Arc::clone(&exit_code);
            tokio::spawn(async move {
                loop {
                    {
                        let mut guard = child_slot.lock().await;
                        let Some(ch) = guard.as_mut() else { break };
                        match ch.try_wait() {
                            Ok(Some(status)) => {
                                *exit_slot.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(status.code());
                                *guard = None;
                                break;
                            }
                            Ok(None) => {}
                            Err(_) => {
                                *exit_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(None);
                                *guard = None;
                                break;
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            });
        }

        {
            let mut map = self.bg_processes.lock().await;
            evict_finished_bg(&mut map);
            map.insert(id.clone(), proc_rec);
        }

        ToolResult::ok_json(&json!({
            "process_id": id,
            "pid": pid,
            "cwd": abs_cwd.display().to_string(),
            "shell": shell,
            "running": true,
        }))
    }

    async fn get_background_output(&self, args: Value) -> Result<ToolResult> {
        let req: ProcessIdArgs = serde_json::from_value(args)?;
        let proc_rec = self
            .bg_processes
            .lock()
            .await
            .get(&req.process_id)
            .cloned()
            .ok_or_else(|| anyhow!("未找到后台进程: {}", req.process_id))?;

        let exit = *proc_rec.exit_code.lock().unwrap_or_else(|e| e.into_inner());
        let (stdout, stdout_truncated, stdout_total) = proc_rec
            .stdout
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_string();
        let (stderr, stderr_truncated, stderr_total) = proc_rec
            .stderr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot_string();

        ToolResult::ok_json(&json!({
            "process_id": proc_rec.id,
            "pid": proc_rec.pid,
            "command": proc_rec.command,
            "cwd": proc_rec.cwd,
            "shell": proc_rec.shell,
            "running": exit.is_none(),
            "exit_code": exit.flatten(),
            "uptime_ms": proc_rec.started.elapsed().as_millis() as u64,
            "stdout": stdout,
            "stderr": stderr,
            "stdout_truncated": stdout_truncated,
            "stderr_truncated": stderr_truncated,
            "stdout_total_bytes": stdout_total,
            "stderr_total_bytes": stderr_total,
        }))
    }

    async fn kill_background(&self, args: Value) -> Result<ToolResult> {
        let req: ProcessIdArgs = serde_json::from_value(args)?;
        let proc_rec = self
            .bg_processes
            .lock()
            .await
            .get(&req.process_id)
            .cloned()
            .ok_or_else(|| anyhow!("未找到后台进程: {}", req.process_id))?;

        let mut guard = proc_rec.child.lock().await;
        let was_running = if let Some(mut child) = guard.take() {
            kill_process_tree(proc_rec.pid, &mut child).await;
            *proc_rec.exit_code.lock().unwrap_or_else(|e| e.into_inner()) = Some(None);
            true
        } else {
            false
        };

        ToolResult::ok_json(&json!({
            "process_id": proc_rec.id,
            "killed": was_running,
        }))
    }

    async fn list_background(&self) -> Result<ToolResult> {
        let map = self.bg_processes.lock().await;
        let mut items: Vec<Value> = map
            .values()
            .map(|p| {
                let exit = *p.exit_code.lock().unwrap_or_else(|e| e.into_inner());
                json!({
                    "process_id": p.id,
                    "pid": p.pid,
                    "command": p.command,
                    "cwd": p.cwd,
                    "shell": p.shell,
                    "running": exit.is_none(),
                    "exit_code": exit.flatten(),
                    "uptime_ms": p.started.elapsed().as_millis() as u64,
                })
            })
            .collect();
        items.sort_by(|a, b| a["process_id"].as_str().cmp(&b["process_id"].as_str()));
        ToolResult::ok_json(&json!({
            "count": items.len(),
            "processes": items,
        }))
    }
}

fn prepare_command(
    ctx: &ToolContext,
    raw_command: &str,
    cwd: Option<&str>,
    shell: Option<&str>,
    env: &HashMap<String, String>,
) -> Result<(std::path::PathBuf, String, Command)> {
    if !ctx.exec.enabled {
        return Err(anyhow!(
            "命令执行功能未开启（exec.enabled = false），请在桌面控制台「工作区与安全」页或 config.toml 中开启"
        ));
    }
    let command = raw_command.trim();
    if command.is_empty() {
        return Err(anyhow!("command 不能为空"));
    }

    let access = if ctx.exec.allow_in_read_only {
        AccessMode::Read
    } else {
        AccessMode::Write
    };
    let cwd_raw = cwd.unwrap_or(".");
    let (abs_cwd, _) = ctx.path_guard.resolve(cwd_raw, None, access)?;
    if !abs_cwd.is_dir() {
        return Err(anyhow!("工作目录不存在或不是目录: {}", abs_cwd.display()));
    }

    let direct_argv = match ctx.exec.mode {
        ExecMode::Allowlist => check_command_policy(
            command,
            &ctx.exec.allowed_programs,
            &ctx.exec.extra_denied_patterns,
        )?,
        ExecMode::Approval => {
            // 逐次人工弹窗授权模式：保留用户自定义的额外黑名单，其余交由人工弹窗逐条审阅
            check_extra_denied(command, &ctx.exec.extra_denied_patterns)?;
            None
        }
        ExecMode::Unrestricted => {
            // 完全放行模式：凭鉴权直接放行，不触发白名单与内置高危黑名单拦截
            None
        }
    };

    // 若配置了程序白名单，则禁止经过 shell，按参数直接启动目标可执行文件，
    // 彻底杜绝 `;` / `|` / `&&` / `$(...)` 等 shell 拼接绕过，同时禁止自定义环境变量防止 PATH/工具链劫持。
    let (shell_name, mut cmd) = if let Some(argv) = direct_argv {
        if !env.is_empty() {
            return Err(anyhow!(
                "白名单直启模式禁止传入自定义环境变量 env（防止 PATH / 工具链劫持）"
            ));
        }
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        #[cfg(windows)]
        {
            c.creation_flags(CREATE_NO_WINDOW);
        }
        #[cfg(unix)]
        {
            c.process_group(0);
        }
        ("direct".to_string(), c)
    } else {
        let shell_name = shell
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if cfg!(windows) {
                    "powershell".to_string()
                } else {
                    "sh".to_string()
                }
            });
        let c = build_shell_command(&shell_name, command)?;
        (shell_name, c)
    };
    cmd.current_dir(&abs_cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    for (k, v) in env {
        let key = k.trim();
        if !key.is_empty() {
            cmd.env(key, v);
        }
    }
    Ok((abs_cwd, shell_name, cmd))
}

async fn pump_ring<R: AsyncRead + Unpin>(mut reader: R, target: Arc<Mutex<BgOutput>>) {
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                target
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(&buf[..n]);
            }
        }
    }
}

fn build_shell_command(shell: &str, command: &str) -> Result<Command> {
    let mut cmd = match shell {
        "powershell" => {
            let mut c = Command::new("powershell.exe");
            let wrapped = format!(
                "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $OutputEncoding=[System.Text.Encoding]::UTF8; {command}"
            );
            c.args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &wrapped,
            ]);
            c
        }
        "pwsh" => {
            let exe = if cfg!(windows) { "pwsh.exe" } else { "pwsh" };
            let mut c = Command::new(exe);
            let wrapped = format!(
                "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $OutputEncoding=[System.Text.Encoding]::UTF8; {command}"
            );
            c.args(["-NoProfile", "-NonInteractive", "-Command", &wrapped]);
            c
        }
        "cmd" => {
            let mut c = Command::new("cmd.exe");
            let wrapped = format!("chcp 65001 >nul && {command}");
            c.args(["/D", "/C", &wrapped]);
            c
        }
        "sh" => {
            let mut c = Command::new("sh");
            c.args(["-c", command]);
            c
        }
        other => {
            return Err(anyhow!(
                "不支持的 shell: {other}（可选值: powershell, cmd, pwsh, sh）"
            ))
        }
    };
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    Ok(cmd)
}

/// 读取子进程输出并限制最大内存占用；超出上限后继续排空管道，防止子进程写满缓冲区死锁
async fn read_capped<R: AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if out.len() < cap {
            let remain = cap - out.len();
            let take = remain.min(n);
            out.extend_from_slice(&buf[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    Ok((out, truncated))
}

async fn kill_process_tree(pid: Option<u32>, child: &mut tokio::process::Child) {
    #[cfg(windows)]
    if let Some(pid) = pid {
        let mut killer = Command::new("taskkill.exe");
        killer
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = killer.status().await;
    }
    #[cfg(not(windows))]
    if let Some(pid) = pid {
        process_guard::kill_process_tree_sync(pid);
    }

    let _ = child.kill().await;
    let _ = child.wait().await;
}

/// 计算本次命令的有效超时时间：`None` 表示不限超时时间，等待进程自然结束。
fn resolve_timeout(
    requested: Option<u64>,
    default_timeout_secs: u64,
    max_timeout_secs: u64,
) -> Option<Duration> {
    let raw = match requested {
        Some(0) => {
            // 显式请求不限超时：当服务端未设置上限（max == 0）或默认不限（default == 0）时允许不限超时
            if max_timeout_secs == 0 || default_timeout_secs == 0 {
                return None;
            }
            max_timeout_secs
        }
        Some(v) => v,
        None => {
            if default_timeout_secs == 0 {
                return None;
            }
            default_timeout_secs
        }
    };
    let secs = if max_timeout_secs == 0 {
        raw.max(1)
    } else {
        raw.clamp(1, max_timeout_secs)
    };
    Some(Duration::from_secs(secs))
}

fn check_extra_denied(command: &str, extra_denied_patterns: &[String]) -> Result<()> {
    let lower = command.to_ascii_lowercase();
    for pat in extra_denied_patterns {
        let p = pat.trim();
        if !p.is_empty() && lower.contains(&p.to_ascii_lowercase()) {
            return Err(anyhow!("命令命中自定义拦截规则，已拒绝执行: {p}"));
        }
    }
    Ok(())
}

/// 命令策略校验：内置高危拦截 + 用户黑名单 + 可选程序白名单。
/// 当配置了程序白名单时返回 `Ok(Some(argv))` 供无 shell 直启复用。
fn check_command_policy(
    command: &str,
    allowed_programs: &[String],
    extra_denied_patterns: &[String],
) -> Result<Option<Vec<String>>> {
    let lower = command.to_ascii_lowercase();
    for pat in DEFAULT_DENIED_PATTERNS {
        if lower.contains(pat) {
            return Err(anyhow!("命令命中内置高危拦截规则，已拒绝执行: {pat}"));
        }
    }
    check_extra_denied(command, extra_denied_patterns)?;

    if !allowed_programs.is_empty() {
        let argv = split_argv_strict(command)?;
        let raw_prog = &argv[0];
        if raw_prog.contains(['\\', '/', ':']) {
            return Err(anyhow!(
                "白名单直启模式禁止在程序名中指定路径或盘符（仅允许通过系统 PATH 启动裸程序名）: {raw_prog}"
            ));
        }
        let first = normalize_program_name(raw_prog)
            .ok_or_else(|| anyhow!("无法解析命令程序名，已拒绝执行"))?;
        let ok = allowed_programs.iter().any(|allowed| {
            let a = allowed
                .trim()
                .trim_end_matches(".exe")
                .trim_end_matches(".EXE");
            !a.is_empty() && a.eq_ignore_ascii_case(&first)
        });
        if !ok {
            return Err(anyhow!(
                "程序 '{first}' 不在 exec.allowed_programs 白名单内"
            ));
        }
        return Ok(Some(argv));
    }
    Ok(None)
}

/// 淘汰最旧的已退出后台进程记录，防止长期运行内存只增不减
fn evict_finished_bg(map: &mut HashMap<String, Arc<BgProcess>>) {
    let mut finished: Vec<(String, Instant)> = map
        .iter()
        .filter(|(_, p)| p.exit_code.lock().unwrap_or_else(|e| e.into_inner()).is_some())
        .map(|(k, p)| (k.clone(), p.started))
        .collect();
    if finished.len() < MAX_FINISHED_BG_RECORDS {
        return;
    }
    finished.sort_by_key(|(_, started)| *started);
    let remove_count = finished.len() + 1 - MAX_FINISHED_BG_RECORDS;
    for (id, _) in finished.into_iter().take(remove_count) {
        map.remove(&id);
    }
}

fn normalize_program_name(raw: &str) -> Option<String> {
    let name = raw
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(raw)
        .trim_end_matches(".exe")
        .trim_end_matches(".EXE");
    (!name.is_empty()).then(|| name.to_string())
}

/// 白名单直启模式下的严格参数拆分：拒绝未闭合引号与一切 shell 元字符，防止命令拼接绕过
fn split_argv_strict(command: &str) -> Result<Vec<String>> {
    const FORBIDDEN_SHELL_CHARS: &[char] = &[';', '|', '&', '`', '$', '>', '<', '\n', '\r'];
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;

    for ch in command.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
            }
            Some(_) => {
                if ch == '\n' || ch == '\r' {
                    return Err(anyhow!("白名单模式禁止多行命令"));
                }
                current.push(ch);
            }
            None => {
                if FORBIDDEN_SHELL_CHARS.contains(&ch) {
                    return Err(anyhow!(
                        "白名单直启模式禁止 shell 组合/重定向符号 '{ch}'（请拆分为独立命令执行）"
                    ));
                }
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                } else if ch.is_whitespace() {
                    if !current.is_empty() {
                        args.push(std::mem::take(&mut current));
                    }
                } else {
                    current.push(ch);
                }
            }
        }
    }
    if quote.is_some() {
        return Err(anyhow!("命令行存在未闭合的引号"));
    }
    if !current.is_empty() {
        args.push(current);
    }
    if args.is_empty() {
        return Err(anyhow!("command 不能为空"));
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_core::config::{ExecConfig, SecurityConfig, TrashConfig};
    use nexus_core::{PathGuard, ToolContent, TrashManager};
    use tempfile::tempdir;

    fn make_ctx(root: &std::path::Path, read_only: bool, exec: ExecConfig) -> ToolContext {
        ToolContext {
            path_guard: PathGuard::new(&[root.to_path_buf()], read_only, &SecurityConfig::default())
                .unwrap(),
            trash: TrashManager::new(TrashConfig::default()),
            max_read_bytes: 64 * 1024,
            allow_permanent_delete: false,
            exec,
        }
    }

    fn parse_json_result(res: &ToolResult) -> Value {
        match &res.content[0] {
            ToolContent::Text { text } => serde_json::from_str(text).unwrap(),
            other => panic!("expected Text content, got {other:?}"),
        }
    }

    #[test]
    fn policy_blocks_dangerous_and_enforces_allowlist() {
        assert!(check_command_policy("format C: /q", &[], &[]).is_err());
        assert!(check_command_policy("rm -rf /", &[], &[]).is_err());
        assert!(check_command_policy("cargo test", &[], &["cargo".into()]).is_err());
        // 含 format 字样的普通参数不应被误判
        assert!(check_command_policy("Write-Output \"image format is png\"", &[], &[]).is_ok());
        assert!(check_command_policy("cargo clippy --message-format json", &[], &[]).is_ok());

        let allow = vec!["cargo".into(), "git".into()];
        assert!(check_command_policy("cargo test --workspace", &allow, &[]).is_ok());
        assert!(check_command_policy("git.exe status", &allow, &[]).is_ok());
        assert!(check_command_policy("whoami", &allow, &[]).is_err());
        // 白名单模式下严禁 shell 拼接绕过及路径前缀绕过
        assert!(check_command_policy("git --version; hostname", &allow, &[]).is_err());
        assert!(check_command_policy("git status && whoami", &allow, &[]).is_err());
        assert!(check_command_policy(r".\git.exe status", &allow, &[]).is_err());
        assert!(check_command_policy(r"C:\evil\git.exe status", &allow, &[]).is_err());
        assert!(check_command_policy("./git status", &allow, &[]).is_err());

        // 白名单模式下禁止自定义 env（防 PATH/工具链劫持）
        let dir = tempdir().unwrap();
        let ctx_allow = make_ctx(
            dir.path(),
            false,
            ExecConfig {
                enabled: true,
                allowed_programs: allow,
                ..Default::default()
            },
        );
        let mut evil_env = HashMap::new();
        evil_env.insert("PATH".to_string(), dir.path().display().to_string());
        assert!(prepare_command(&ctx_allow, "git --version", None, None, &evil_env).is_err());
    }

    #[tokio::test]
    async fn disabled_and_readonly_are_rejected() {
        let dir = tempdir().unwrap();
        let plugin = ExecPlugin::new();
        let ctx_disabled = make_ctx(dir.path(), false, ExecConfig::default());
        let err = plugin
            .run_command(json!({ "command": "echo hi" }), &ctx_disabled)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("未开启"));

        let exec = ExecConfig {
            enabled: true,
            ..Default::default()
        };
        let ctx_ro = make_ctx(dir.path(), true, exec);
        assert!(plugin
            .run_command(json!({ "command": "echo hi" }), &ctx_ro)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn executes_command_and_handles_timeout_and_bg_lifecycle() {
        let dir = tempdir().unwrap();
        let plugin = ExecPlugin::new();
        let exec = ExecConfig {
            enabled: true,
            max_output_bytes: 1024,
            ..Default::default()
        };
        let ctx = make_ctx(dir.path(), false, exec);

        let shell = if cfg!(windows) { "cmd" } else { "sh" };
        let res = plugin
            .run_command(
                json!({ "command": "echo hello-omni", "shell": shell }),
                &ctx,
            )
            .await
            .unwrap();
        let v = parse_json_result(&res);
        assert_eq!(v["success"], true);
        assert_eq!(v["timed_out"], false);
        assert!(v["stdout"].as_str().unwrap().contains("hello-omni"));

        // 超时测试
        let sleep_cmd = if cfg!(windows) {
            "ping -n 6 127.0.0.1 >nul"
        } else {
            "sleep 5"
        };
        let timeout_res = plugin
            .run_command(
                json!({ "command": sleep_cmd, "shell": shell, "timeout_secs": 1 }),
                &ctx,
            )
            .await
            .unwrap();
        let v = parse_json_result(&timeout_res);
        assert_eq!(v["timed_out"], true);
        assert_eq!(v["success"], false);

        // 后台进程生命周期：start -> list -> output -> kill
        let started = plugin
            .start_background(json!({ "command": sleep_cmd, "shell": shell }), &ctx)
            .await
            .unwrap();
        let sv = parse_json_result(&started);
        let pid_str = sv["process_id"].as_str().unwrap().to_string();

        let listed = plugin.list_background().await.unwrap();
        let lv = parse_json_result(&listed);
        assert_eq!(lv["count"], 1);

        let killed = plugin
            .kill_background(json!({ "process_id": pid_str }))
            .await
            .unwrap();
        let kv = parse_json_result(&killed);
        assert_eq!(kv["killed"], true);
    }

    #[test]
    fn resolve_timeout_supports_unlimited_and_capped_modes() {
        // 默认不限超时（default = 0, max = 0）
        assert_eq!(resolve_timeout(None, 0, 0), None);
        assert_eq!(resolve_timeout(Some(0), 0, 0), None);
        assert_eq!(resolve_timeout(Some(120), 0, 0), Some(Duration::from_secs(120)));

        // 有默认超时、不限上限（default = 60, max = 0）
        assert_eq!(resolve_timeout(None, 60, 0), Some(Duration::from_secs(60)));
        assert_eq!(resolve_timeout(Some(0), 60, 0), None);
        assert_eq!(resolve_timeout(Some(9999), 60, 0), Some(Duration::from_secs(9999)));

        // 有上限（default = 60, max = 300）
        assert_eq!(resolve_timeout(None, 60, 300), Some(Duration::from_secs(60)));
        assert_eq!(resolve_timeout(Some(0), 60, 300), Some(Duration::from_secs(300)));
        assert_eq!(resolve_timeout(Some(900), 60, 300), Some(Duration::from_secs(300)));
    }

    #[tokio::test]
    async fn approval_mode_requires_explicit_user_decision_and_unrestricted_bypasses_allowlist() {
        let dir = tempdir().unwrap();
        let plugin = Arc::new(ExecPlugin::new());
        let shell = if cfg!(windows) { "cmd" } else { "sh" };

        // 1. 逐次人工弹窗授权模式：无桌面回调时安全拒绝（fail-closed）
        let ctx_approval = make_ctx(
            dir.path(),
            false,
            ExecConfig {
                enabled: true,
                mode: ExecMode::Approval,
                default_timeout_secs: 0,
                max_timeout_secs: 0,
                ..Default::default()
            },
        );
        let err = plugin
            .run_command(json!({ "command": "echo hi", "shell": shell }), &ctx_approval)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("未检测到桌面控制台"));

        // 2. 注册桌面唤醒回调：允许后成功执行（且支持不限超时）
        let notify = Arc::new(tokio::sync::Notify::new());
        let n_cb = Arc::clone(&notify);
        plugin.set_approval_notify(Arc::new(move || n_cb.notify_one()));

        let p_run = Arc::clone(&plugin);
        let ctx_clone = ctx_approval.clone();
        let handle = tokio::spawn(async move {
            p_run
                .run_command(json!({ "command": "echo approved-ok", "shell": shell }), &ctx_clone)
                .await
        });
        notify.notified().await;
        let list = plugin.pending_approvals();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].command, "echo approved-ok");
        assert!(plugin.resolve_approval(list[0].id, true));

        let res = handle.await.unwrap().unwrap();
        let v = parse_json_result(&res);
        assert_eq!(v["success"], true);
        assert!(v["stdout"].as_str().unwrap().contains("approved-ok"));

        // 3. 拒绝时直接拦截不执行
        let p_deny = Arc::clone(&plugin);
        let ctx_clone2 = ctx_approval.clone();
        let deny_handle = tokio::spawn(async move {
            p_deny
                .run_command(json!({ "command": "echo should-not-run", "shell": shell }), &ctx_clone2)
                .await
        });
        notify.notified().await;
        let list2 = plugin.pending_approvals();
        assert_eq!(list2.len(), 1);
        assert!(plugin.resolve_approval(list2[0].id, false));
        let deny_err = deny_handle.await.unwrap().unwrap_err();
        assert!(format!("{deny_err:#}").contains("拒绝"));

        // 4. 完全放行模式：即使配置了 allowed_programs 也直接放行任意命令
        let ctx_unrestricted = make_ctx(
            dir.path(),
            false,
            ExecConfig {
                enabled: true,
                mode: ExecMode::Unrestricted,
                default_timeout_secs: 0,
                max_timeout_secs: 0,
                allowed_programs: vec!["only_this".into()],
                ..Default::default()
            },
        );
        let res = plugin
            .run_command(
                json!({ "command": "echo free-pass", "shell": shell }),
                &ctx_unrestricted,
            )
            .await
            .unwrap();
        let v = parse_json_result(&res);
        assert_eq!(v["success"], true);
        assert!(v["stdout"].as_str().unwrap().contains("free-pass"));
    }
}
