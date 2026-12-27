//! 托管 `cloudflared` 进程，为本地 MCP 服务提供 Cloudflare Tunnel 公网入口。
//!
//! 两种模式：
//! - [`TunnelMode::Quick`]：临时隧道，cloudflared 自己申请一个 `*.trycloudflare.com` 地址，
//!   进程重启就换一个；本模块从它的输出里解析出地址并通过 [`TunnelHooks::on_public_url`] 通知上层。
//! - [`TunnelMode::Token`]：Cloudflare 控制台里创建的命名隧道，Token 经环境变量传入，地址固定。
//!
//! 监督任务负责启动 / 停止 / 退避重启；看门狗通过 metrics 端口的 `/ready` 判断是否已连上 Cloudflare 边缘，
//! 长时间未就绪就结束子进程让监督任务重拉。

mod cloudflare;
mod download;

use nexus_core::process_guard;

pub use cloudflare::{
    check_access, detach_hostname, setup_named_tunnel, subdomain_of, ApiTransport, Binding,
    SetupOutcome, SetupRequest, Transport, ZoneInfo, ADD_SITE_URL, API_TOKEN_URL,
    DEFAULT_TUNNEL_NAME, REQUIRED_TOKEN_PERMISSIONS,
};
pub use cloudflare::probe_https;
pub use download::{download_cloudflared, CLOUDFLARED_DOWNLOAD_URL, DownloadState};

use chrono::Utc;
use serde::Serialize;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::{mpsc, RwLock};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const MAX_LOG_LINES: usize = 200;
const MIN_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// 连续失败达到该次数后放宽退避上限，避免长时间断网持续高频请求 Cloudflare
const EXTENDED_BACKOFF_THRESHOLD: u32 = 5;
const EXTENDED_MAX_BACKOFF: Duration = Duration::from_secs(180);
/// `--version` 探测超时时间，避免指向常驻程序时卡死监督循环或下载流程
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// 看门狗每隔这么久探测一次 `/ready`
const READY_PROBE_INTERVAL: Duration = Duration::from_secs(10);
/// 子进程在运行、但持续这么久仍未就绪，就结束它让监督任务重新拉起
const READY_TIMEOUT: Duration = Duration::from_secs(90);
/// 临时隧道（quick tunnel）分配的域名后缀
const QUICK_DOMAIN_SUFFIX: &str = ".trycloudflare.com";

pub type PublicUrlHook = Arc<dyn Fn(&str) + Send + Sync>;

/// 隧道的运行方式。
///
/// `Debug` 是手写的（见下），Token 在里面被打码；不要改成 `#[derive(Debug)]` 或 `Serialize`，
/// 否则密钥可能被顺手打进日志或接口响应。
#[derive(Clone, PartialEq, Eq)]
pub enum TunnelMode {
    /// 临时域名：cloudflared 自己申请一个 `*.trycloudflare.com`，进程重启就换一个
    Quick { local_url: String },
    /// 固定域名：用 Cloudflare 控制台里创建的命名隧道 Token 运行
    Token {
        token: String,
        public_url: Option<String>,
    },
}

impl std::fmt::Debug for TunnelMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TunnelMode::Quick { local_url } => {
                f.debug_struct("Quick").field("local_url", local_url).finish()
            }
            TunnelMode::Token { public_url, .. } => f
                .debug_struct("Token")
                .field("token", &"***")
                .field("public_url", public_url)
                .finish(),
        }
    }
}

impl std::fmt::Debug for TunnelSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TunnelSpec")
            .field("binary", &self.binary)
            .field("mode", &self.mode)
            .finish()
    }
}

impl TunnelMode {
    pub fn name(&self) -> &'static str {
        match self {
            TunnelMode::Quick { .. } => "quick",
            TunnelMode::Token { .. } => "token",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct TunnelSpec {
    pub binary: PathBuf,
    pub mode: TunnelMode,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct TunnelStatus {
    /// 配置上是否要求运行隧道
    pub enabled: bool,
    /// cloudflared 进程是否在运行
    pub running: bool,
    /// 是否已连上 Cloudflare 边缘（`/ready` 返回 200）
    pub ready: bool,
    /// "quick" | "token"
    pub mode: Option<String>,
    /// 当前对外地址：quick 模式由 cloudflared 输出解析得到；token 模式取自配置
    pub public_url: Option<String>,
    pub version: Option<String>,
    pub binary: String,
    pub binary_exists: bool,
    pub last_error: Option<String>,
    pub logs: VecDeque<String>,
}

#[derive(Clone, Default)]
pub struct TunnelHooks {
    /// 临时隧道分配到新的对外地址时触发（在监督任务的 I/O 任务里同步调用，不要在里面阻塞）
    pub on_public_url: Option<PublicUrlHook>,
}

enum TunnelCommand {
    /// 启用隧道：已在用相同配置运行时保持不动，配置不同则重启
    Start(TunnelSpec),
    /// 用给定配置立刻（重新）启动
    RestartWith(TunnelSpec),
    /// 用当前配置重启；从未配置过则无事发生
    Restart,
    /// 停止并禁用（保留配置，Start / Restart 可再次拉起）
    Stop,
}

/// 运行中的隧道句柄：发送控制指令、读取状态、触发 cloudflared 下载。
#[derive(Clone)]
pub struct TunnelController {
    tx: mpsc::Sender<TunnelCommand>,
    status: Arc<RwLock<TunnelStatus>>,
    download: Arc<Mutex<DownloadState>>,
}

impl TunnelController {
    /// `initial` 为 `Some` 时立即按该配置启动隧道。
    pub fn spawn(
        initial: Option<TunnelSpec>,
        app_cancel: CancellationToken,
        hooks: TunnelHooks,
    ) -> Self {
        let (tx, rx) = mpsc::channel(16);
        let status = Arc::new(RwLock::new(TunnelStatus {
            enabled: initial.is_some(),
            binary: initial
                .as_ref()
                .map(|s| s.binary.display().to_string())
                .unwrap_or_default(),
            ..Default::default()
        }));

        let status_clone = Arc::clone(&status);
        tokio::spawn(async move {
            supervisor_loop(initial, rx, status_clone, app_cancel, hooks).await;
        });

        Self {
            tx,
            status,
            download: Arc::default(),
        }
    }

    pub async fn status(&self) -> TunnelStatus {
        self.status.read().await.clone()
    }

    pub fn download_state(&self) -> DownloadState {
        self.download.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// 启用隧道（已在运行且配置相同时保持不动；配置不同则重启）
    pub async fn start(&self, spec: TunnelSpec) {
        let _ = self.tx.send(TunnelCommand::Start(spec)).await;
    }

    /// 立即（重新）启动
    pub async fn restart_with(&self, spec: TunnelSpec) {
        let _ = self.tx.send(TunnelCommand::RestartWith(spec)).await;
    }

    /// 用当前配置重启；从未配置过则无事发生
    pub async fn restart(&self) {
        let _ = self.tx.send(TunnelCommand::Restart).await;
    }

    /// 停止并禁用
    pub async fn stop(&self) {
        let _ = self.tx.send(TunnelCommand::Stop).await;
    }

    /// 后台下载 cloudflared 到 `dest`（下载完成后校验签名并替换）。
    /// 已有下载在进行时返回 false。需要在 tokio 运行时里调用。
    pub fn start_download(&self, dest: PathBuf, proxy: Option<String>) -> bool {
        let mut st = match self.download.lock() {
            Ok(st) => st,
            Err(_) => return false,
        };
        if st.running {
            return false;
        }
        *st = DownloadState {
            running: true,
            ..Default::default()
        };
        drop(st);

        let shared = Arc::clone(&self.download);
        let status_ref = Arc::clone(&self.status);
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            let result = download_cloudflared(CLOUDFLARED_DOWNLOAD_URL, &dest, proxy.as_deref(), &|received, total| {
                if let Ok(mut s) = shared.lock() {
                    s.received = received;
                    s.total = total;
                }
            });
            match result {
                Ok(version) => {
                    info!(version = %version, "cloudflared 已下载并通过签名校验");
                    let (was_running, is_token_mode) = {
                        let st = status_ref.blocking_read();
                        (st.enabled && st.running, st.mode.as_deref() == Some("token"))
                    };
                    let mut restart_required = false;
                    if was_running {
                        if is_token_mode {
                            // 固定域名模式地址不变，下载完成后自动重启以立即切到新版本
                            let _ = tx.blocking_send(TunnelCommand::Restart);
                        } else {
                            // 临时域名模式重启会变更地址，标记需由用户确认重启
                            restart_required = true;
                        }
                    }
                    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
                    s.running = false;
                    s.finished = true;
                    s.total = Some(s.received);
                    s.version = Some(version);
                    s.restart_required = restart_required;
                    s.error = None;
                }
                Err(e) => {
                    warn!("cloudflared 下载失败: {e}");
                    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
                    s.running = false;
                    s.finished = true;
                    s.error = Some(e);
                }
            }
        });
        true
    }
}

/// 监督任务的当前目标状态
#[derive(Default)]
struct Loop {
    spec: Option<TunnelSpec>,
    enabled: bool,
    /// 指令要求子进程立刻重启（即使配置相同）
    restart_now: bool,
}

impl Loop {
    fn handle(&mut self, cmd: TunnelCommand) {
        match cmd {
            TunnelCommand::Start(spec) => {
                self.restart_now = self.spec.as_ref() != Some(&spec);
                self.spec = Some(spec);
                self.enabled = true;
            }
            TunnelCommand::RestartWith(spec) => {
                self.spec = Some(spec);
                self.enabled = true;
                self.restart_now = true;
            }
            TunnelCommand::Restart => {
                if self.spec.is_some() {
                    self.enabled = true;
                    self.restart_now = true;
                }
            }
            TunnelCommand::Stop => {
                self.enabled = false;
                self.restart_now = false;
            }
        }
    }
}

/// 子进程结束（或被结束）的原因
enum Outcome {
    /// 收到 Stop：进入等待状态
    Stopped,
    /// 收到指令要求重启：立刻重新启动
    Restart,
    /// 进程自己退出或被看门狗结束：退避后重启
    Exited,
}

async fn push_log(status: &Arc<RwLock<TunnelStatus>>, line: String) {
    let ts = Utc::now().format("%H:%M:%S");
    let mut s = status.write().await;
    s.logs.push_back(format!("[{ts}] {line}"));
    while s.logs.len() > MAX_LOG_LINES {
        s.logs.pop_front();
    }
}

async fn supervisor_loop(
    initial: Option<TunnelSpec>,
    mut rx: mpsc::Receiver<TunnelCommand>,
    status: Arc<RwLock<TunnelStatus>>,
    app_cancel: CancellationToken,
    hooks: TunnelHooks,
) {
    let _job = process_guard::create_kill_on_close_guard();

    let initially_enabled = initial.is_some();
    let mut state = Loop {
        spec: initial,
        enabled: initially_enabled,
        restart_now: false,
    };
    let mut backoff = MIN_BACKOFF;
    let mut consecutive_failures: u32 = 0;

    'outer: loop {
        if app_cancel.is_cancelled() {
            break;
        }

        // 未启用（或从未配置）时等待控制指令
        while !state.enabled || state.spec.is_none() {
            {
                let mut s = status.write().await;
                s.enabled = false;
                s.running = false;
                s.ready = false;
                s.public_url = None;
            }
            tokio::select! {
                _ = app_cancel.cancelled() => break 'outer,
                cmd = rx.recv() => match cmd {
                    Some(cmd) => state.handle(cmd),
                    None => break 'outer,
                },
            }
        }

        let spec = state.spec.clone().expect("启用状态下必有配置");
        // 启动前顺手清理上一次更新遗留的 .old 文件（旧进程退出后即可成功删除）
        download::cleanup_old_file(&spec.binary);
        let version = probe_version_async(&spec.binary).await;
        {
            let mut s = status.write().await;
            s.enabled = true;
            s.binary = spec.binary.display().to_string();
            s.binary_exists = spec.binary.exists();
            s.mode = Some(spec.mode.name().to_string());
            s.version = version.clone();
        }
        if let Some(v) = &version {
            push_log(&status, format!("cloudflared 版本: {v}")).await;
        }

        // 退避等待（可被控制指令打断）；连续失败超过阈值后放宽上限至 3 分钟
        macro_rules! backoff_wait {
            () => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                let cap = if consecutive_failures >= EXTENDED_BACKOFF_THRESHOLD {
                    EXTENDED_MAX_BACKOFF
                } else {
                    MAX_BACKOFF
                };
                tokio::select! {
                    _ = app_cancel.cancelled() => break 'outer,
                    cmd = rx.recv() => match cmd {
                        Some(cmd) => {
                            state.handle(cmd);
                            backoff = MIN_BACKOFF;
                            consecutive_failures = 0;
                        }
                        None => break 'outer,
                    },
                    _ = tokio::time::sleep(backoff) => backoff = (backoff * 2).min(cap),
                }
            };
        }

        let Some(metrics_port) = pick_free_port() else {
            let msg = "找不到可用的本地端口给 cloudflared metrics 服务".to_string();
            warn!("{msg}");
            push_log(&status, msg.clone()).await;
            status.write().await.last_error = Some(msg);
            backoff_wait!();
            continue;
        };

        let mut cmd = build_command(&spec, metrics_port);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                let msg = format!("启动 cloudflared 失败 ({}): {e}", spec.binary.display());
                warn!("{msg}");
                push_log(&status, msg.clone()).await;
                let mut s = status.write().await;
                s.running = false;
                s.ready = false;
                s.last_error = Some(msg);
                backoff_wait!();
                continue;
            }
        };

        if let (Some(job), Some(pid)) = (_job.as_ref(), child.id()) {
            process_guard::assign_pid(job, pid);
        }

        {
            let mut s = status.write().await;
            s.running = true;
            s.ready = false;
            s.last_error = None;
            s.public_url = match &spec.mode {
                TunnelMode::Quick { .. } => None,
                TunnelMode::Token { public_url, .. } => public_url.clone(),
            };
        }
        let started_at = Instant::now();
        push_log(
            &status,
            format!(
                "cloudflared 已启动（模式: {}，metrics 端口: {metrics_port}）",
                spec.mode.name()
            ),
        )
        .await;
        state.restart_now = false;

        // 收集输出：解析临时隧道分配到的地址；Token 模式下输出里若出现密钥要打码
        let secret = match &spec.mode {
            TunnelMode::Token { token, .. } => Some(token.clone()),
            TunnelMode::Quick { .. } => None,
        };
        if let Some(stdout) = child.stdout.take() {
            spawn_reader(stdout, Arc::clone(&status), hooks.clone(), false, secret.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            // cloudflared 把所有级别都写到 stderr，是否是错误要看行内的级别标记
            spawn_reader(stderr, Arc::clone(&status), hooks.clone(), true, secret);
        }

        // 看门狗：持续未就绪时结束子进程
        let watchdog_kill = CancellationToken::new();
        let watchdog = spawn_watchdog(metrics_port, Arc::clone(&status), watchdog_kill.clone());

        // 应用退出时为 None
        let outcome = 'running: loop {
            tokio::select! {
                _ = app_cancel.cancelled() => {
                    let _ = child.kill().await;
                    break 'running None;
                }
                cmd = rx.recv() => match cmd {
                    None => {
                        let _ = child.kill().await;
                        break 'running None;
                    }
                    Some(cmd) => {
                        state.handle(cmd);
                        if !state.enabled {
                            let _ = child.kill().await;
                            push_log(&status, "cloudflared 已手动停止".to_string()).await;
                            break 'running Some(Outcome::Stopped);
                        }
                        if state.restart_now {
                            let _ = child.kill().await;
                            push_log(&status, "正在重启 cloudflared...".to_string()).await;
                            break 'running Some(Outcome::Restart);
                        }
                    }
                },
                _ = watchdog_kill.cancelled() => {
                    let _ = child.kill().await;
                    break 'running Some(Outcome::Exited);
                }
                exit_res = child.wait() => {
                    let msg = format!("cloudflared 已退出（{exit_res:?}），{} 秒后重试", backoff.as_secs());
                    warn!("{msg}");
                    push_log(&status, msg.clone()).await;
                    status.write().await.last_error = Some(msg);
                    break 'running Some(Outcome::Exited);
                }
            }
        };

        watchdog_kill.cancel();
        watchdog.abort();
        // 子进程退出后尝试清理可能残留的 .old 文件
        download::cleanup_old_file(&spec.binary);
        // 若子进程稳定运行超过 60 秒后才退出，视为健康会话，重置退避
        if started_at.elapsed() >= Duration::from_secs(60) {
            backoff = MIN_BACKOFF;
            consecutive_failures = 0;
        }
        {
            let mut s = status.write().await;
            s.running = false;
            s.ready = false;
            if matches!(spec.mode, TunnelMode::Quick { .. }) {
                s.public_url = None;
            }
        }
        let Some(outcome) = outcome else {
            break 'outer;
        };

        match outcome {
            Outcome::Stopped => {
                backoff = MIN_BACKOFF;
                consecutive_failures = 0;
                continue;
            }
            Outcome::Restart => {
                backoff = MIN_BACKOFF;
                consecutive_failures = 0;
                continue;
            }
            Outcome::Exited => {}
        }

        backoff_wait!();
    }

    let mut s = status.write().await;
    s.enabled = false;
    s.running = false;
    s.ready = false;
    s.public_url = None;
}

/// 组装 cloudflared 的启动命令：metrics 服务只监听本机回环地址；
/// Token 模式的密钥经环境变量 `TUNNEL_TOKEN` 传入，不出现在命令行里。
fn build_command(spec: &TunnelSpec, metrics_port: u16) -> Command {
    let mut cmd = Command::new(&spec.binary);
    cmd.arg("tunnel")
        .arg("--no-autoupdate")
        .arg("--metrics")
        .arg(format!("127.0.0.1:{metrics_port}"));
    match &spec.mode {
        TunnelMode::Quick { local_url } => {
            cmd.arg("--url").arg(local_url);
        }
        TunnelMode::Token { token, .. } => {
            cmd.arg("run").env("TUNNEL_TOKEN", token);
        }
    }
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

/// 逐行读取 cloudflared 的输出：写入日志环，并解析临时隧道分配到的对外地址
fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(
    stream: R,
    status: Arc<RwLock<TunnelStatus>>,
    hooks: TunnelHooks,
    is_stderr: bool,
    secret: Option<String>,
) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let mut line = strip_ansi(&line);
            // 个别版本的 cloudflared 会把启动设置原样打印出来，密钥必须打码
            if let Some(secret) = secret.as_deref().filter(|s| !s.is_empty()) {
                if line.contains(secret) {
                    line = line.replace(secret, "***");
                }
            }
            if line.trim().is_empty() {
                continue;
            }
            info!(target: "cloudflared", "{line}");
            // 日志行形如 `2026-12-27T03:22:15Z INF Registered tunnel connection`
            let prefix = if is_stderr && line_contains_level(&line, &["ERR", "FTL"]) {
                "ERR: "
            } else {
                ""
            };
            push_log(&status, format!("{prefix}{line}")).await;
            if let Some(url) = extract_quick_url(&line) {
                let is_new = {
                    let mut s = status.write().await;
                    let is_new = s.public_url.as_deref() != Some(url.as_str());
                    s.public_url = Some(url.clone());
                    is_new
                };
                if is_new {
                    info!(url = %url, "临时隧道已分配对外地址");
                    push_log(&status, format!("隧道已分配地址: {url}")).await;
                    if let Some(cb) = &hooks.on_public_url {
                        cb(&url);
                    }
                }
            }
        }
    });
}

/// cloudflared 的日志行里是否带有这些级别标记之一（形如 ` INF `、` ERR `、` FTL `）
fn line_contains_level(line: &str, levels: &[&str]) -> bool {
    levels
        .iter()
        .any(|level| line.contains(&format!(" {level} ")))
}

/// 看门狗：子进程运行期间定期探测 `/ready`，持续未就绪则结束子进程让监督任务重拉
fn spawn_watchdog(
    metrics_port: u16,
    status: Arc<RwLock<TunnelStatus>>,
    kill: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut not_ready_since: Option<Instant> = None;
        loop {
            tokio::time::sleep(READY_PROBE_INTERVAL).await;
            if kill.is_cancelled() {
                return;
            }
            if probe_ready(metrics_port).await {
                not_ready_since = None;
                status.write().await.ready = true;
            } else {
                status.write().await.ready = false;
                let since = *not_ready_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= READY_TIMEOUT {
                    let msg = format!(
                        "cloudflared 运行中但 {} 秒内未连上 Cloudflare，重新拉起",
                        since.elapsed().as_secs()
                    );
                    warn!("{msg}");
                    push_log(&status, msg).await;
                    kill.cancel();
                    return;
                }
            }
        }
    })
}

/// 探测 cloudflared metrics 服务上的 `/ready`：与 Cloudflare 边缘连通时返回 200。
/// 只需要状态行，直接走裸 TCP，免得为一个本地探针引入 HTTP 客户端。
pub(crate) async fn probe_ready(metrics_port: u16) -> bool {
    let probe = async {
        let mut stream = TcpStream::connect(("127.0.0.1", metrics_port))
            .await
            .ok()?;
        stream
            .write_all(b"GET /ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .ok()?;
        let mut buf = [0u8; 32];
        let n = stream.read(&mut buf).await.ok()?;
        let head = String::from_utf8_lossy(&buf[..n]);
        Some(head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200"))
    };
    tokio::time::timeout(Duration::from_secs(3), probe)
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
}

/// 先绑定再释放，取一个当前空闲的本机端口交给 cloudflared 的 metrics 服务
fn pick_free_port() -> Option<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?;
    Some(listener.local_addr().ok()?.port())
}

/// 异步运行 `cloudflared --version`（带 5 秒超时，超时强杀子进程），绝不阻塞监督循环
pub(crate) async fn probe_version_async(binary: &std::path::Path) -> Option<String> {
    let mut cmd = Command::new(binary);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let child = cmd.spawn().ok()?;
    let output = tokio::time::timeout(VERSION_PROBE_TIMEOUT, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    parse_version(&text)
}

/// 同步阻塞场景（如 download 线程）运行 `cloudflared --version`（带 5 秒超时，超时强杀子进程）
pub(crate) fn probe_version_with_timeout(binary: &std::path::Path) -> Option<String> {
    let mut cmd = std::process::Command::new(binary);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().ok()?;
    let deadline = Instant::now() + VERSION_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let mut stdout = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    let _ = std::io::Read::read_to_string(&mut pipe, &mut stdout);
                }
                return parse_version(&stdout);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// 从 `cloudflared version 2026.12.2 (built ...)` 里取出 `2026.12.2`
pub(crate) fn parse_version(text: &str) -> Option<String> {
    let after = text.split("version").nth(1)?.trim();
    let token = after.split_whitespace().next()?;
    (!token.is_empty()).then(|| token.to_string())
}

/// 去掉 ANSI 转义序列（`ESC[...m` 等）
pub(crate) fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_escape = false;
    for c in input.chars() {
        if in_escape {
            // 转义序列以一个字母结尾
            if c.is_ascii_alphabetic() {
                in_escape = false;
            }
            continue;
        }
        match c {
            '\x1b' => in_escape = true,
            _ => out.push(c),
        }
    }
    out
}

/// 从 cloudflared 的输出行里找出临时隧道分配的地址（`https://<name>.trycloudflare.com`）。
/// 日志里还会出现 cloudflare.com 等其它链接，必须严格限定后缀。
pub(crate) fn extract_quick_url(line: &str) -> Option<String> {
    const PREFIX: &str = "https://";
    let mut rest = line;
    while let Some(pos) = rest.find(PREFIX) {
        let candidate = &rest[pos + PREFIX.len()..];
        let end = candidate
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_')))
            .unwrap_or(candidate.len());
        let host = candidate[..end].trim_end_matches('.');
        if host.len() > QUICK_DOMAIN_SUFFIX.len()
            && host.ends_with(QUICK_DOMAIN_SUFFIX)
            && !host.starts_with('.')
        {
            return Some(format!("{PREFIX}{host}"));
        }
        rest = &rest[pos + 1..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::io::{Read as _, Write as _};
    #[cfg(windows)]
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn quick_url_is_extracted_from_real_banner() {
        // 真实的 cloudflared 输出：地址单独成行，两侧是表格边框
        let banner = "2026-12-27T01:05:20Z INF |  https://draw-stereo-cognitive-arts.trycloudflare.com                                      |";
        assert_eq!(
            extract_quick_url(banner).as_deref(),
            Some("https://draw-stereo-cognitive-arts.trycloudflare.com")
        );
        // 免责声明那行有 cloudflare.com 的链接，不能被误认成隧道地址
        let disclaimer = "2026-12-27T01:05:17Z INF ... Terms of Use (https://www.cloudflare.com/website-terms/), and Cloudflare reserves ... https://developers.cloudflare.com/cloudflare-one/connections/connect-apps";
        assert_eq!(extract_quick_url(disclaimer), None);
        assert_eq!(
            extract_quick_url("Visit it at (it may take some time to be reachable): https://abc-def.trycloudflare.com."),
            Some("https://abc-def.trycloudflare.com".to_string())
        );
        assert_eq!(extract_quick_url("Requesting new quick Tunnel on trycloudflare.com..."), None);
        assert_eq!(extract_quick_url("https://trycloudflare.com"), None);
        assert_eq!(
            extract_quick_url("https://evil.com/?next=https://ok.trycloudflare.com"),
            Some("https://ok.trycloudflare.com".to_string())
        );
    }

    #[test]
    fn command_args_and_env_for_both_modes() {
        let quick = TunnelSpec {
            binary: PathBuf::from("./cloudflared.exe"),
            mode: TunnelMode::Quick {
                local_url: "http://127.0.0.1:8000".to_string(),
            },
        };
        let cmd = build_command(&quick, 20241).into_std();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert_eq!(
            args,
            [
                "tunnel",
                "--no-autoupdate",
                "--metrics",
                "127.0.0.1:20241",
                "--url",
                "http://127.0.0.1:8000"
            ]
        );
        assert_eq!(cmd.get_envs().count(), 0);

        let token = TunnelSpec {
            binary: PathBuf::from("./cloudflared.exe"),
            mode: TunnelMode::Token {
                token: "secret-token".to_string(),
                public_url: Some("https://mcp.example.com".to_string()),
            },
        };
        let cmd = build_command(&token, 20241).into_std();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert_eq!(
            args,
            ["tunnel", "--no-autoupdate", "--metrics", "127.0.0.1:20241", "run"]
        );
        // 密钥只在环境变量里，不能出现在命令行（进程列表可见）
        assert!(!args.iter().any(|a| a.contains("secret-token")));
        let envs: Vec<(&OsStr, Option<&OsStr>)> = cmd.get_envs().collect();
        let expected: (&OsStr, Option<&OsStr>) = ("TUNNEL_TOKEN".as_ref(), Some("secret-token".as_ref()));
        assert!(envs.contains(&expected));
    }

    #[test]
    fn debug_output_never_contains_the_token() {
        let spec = TunnelSpec {
            binary: PathBuf::from("./cloudflared.exe"),
            mode: TunnelMode::Token {
                token: "secret-token".to_string(),
                public_url: Some("https://mcp.example.com".to_string()),
            },
        };
        let text = format!("{spec:?}");
        assert!(text.contains("***"));
        assert!(!text.contains("secret-token"));
    }

    #[test]
    fn helpers_strip_ansi_and_parse_version() {
        assert_eq!(strip_ansi("\x1b[1;34mhello\x1b[0m world"), "hello world");
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(
            parse_version("cloudflared version 2026.12.2 (built 2026-12-17T05:15 UTC)\n").as_deref(),
            Some("2026.12.2")
        );
        assert_eq!(parse_version("garbage"), None);
    }

    /// 起一个只回固定状态行的本地 HTTP 桩，返回端口
    async fn serve_status_line(response: &'static [u8]) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                // 先读完请求再回应、再关闭：Windows 上关闭时若接收缓冲里还有未读数据会发 RST，
                // 把刚写出的响应一并冲掉（真实的 cloudflared 会读完请求，这里只是模拟它）
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 1024];
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 || buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = stream.write_all(response);
                let _ = stream.flush();
            }
        });
        port
    }

    #[tokio::test]
    async fn ready_probe_reads_status_line() {
        let ok = serve_status_line(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\n").await;
        assert!(probe_ready(ok).await);
        let unavailable = serve_status_line(b"HTTP/1.1 503 Service Unavailable\r\n\r\n").await;
        assert!(!probe_ready(unavailable).await);
    }

    #[test]
    fn ready_probe_times_out_on_silent_listener() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                // 接受连接后一字节都不回，模拟卡死的服务
                let _stream = stream.unwrap();
                std::thread::sleep(Duration::from_secs(10));
            }
        });
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let start = Instant::now();
        assert!(!rt.block_on(probe_ready(port)));
        assert!(start.elapsed() < Duration::from_secs(6));
    }

    /// 用一个假的 cloudflared 脚本走一遍「启动 → 解析出地址 → 停止」。
    /// Windows 下 CreateProcess 会直接运行 .cmd 脚本；脚本里的 | ( ) 要用 ^ 转义。
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fake_cloudflared_reports_quick_url_and_stops() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake_cloudflared.cmd");
        std::fs::write(
            &script,
            "@echo off\r\n\
             if \"%1\"==\"--version\" (\r\n\
             echo cloudflared version 2026.12.2 ^(built test^)\r\n\
             exit /b 0\r\n\
             )\r\n\
             echo Requesting new quick Tunnel on trycloudflare.com...\r\n\
             echo ^|  https://fake-quick-tunnel.trycloudflare.com   ^|\r\n\
             ping -n 6 127.0.0.1 > nul\r\n",
        )
        .unwrap();

        let notified = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&notified);
        let hooks = TunnelHooks {
            on_public_url: Some(Arc::new(move |url| {
                assert_eq!(url, "https://fake-quick-tunnel.trycloudflare.com");
                counter.fetch_add(1, Ordering::SeqCst);
            })),
        };
        let cancel = CancellationToken::new();
        let controller = TunnelController::spawn(
            Some(TunnelSpec {
                binary: script,
                mode: TunnelMode::Quick {
                    local_url: "http://127.0.0.1:18000".to_string(),
                },
            }),
            cancel.clone(),
            hooks,
        );

        let mut status = poll_status(&controller, |s| s.public_url.is_some(), 15).await;
        assert_eq!(
            status.public_url.as_deref(),
            Some("https://fake-quick-tunnel.trycloudflare.com")
        );
        assert!(status.running && status.enabled);
        assert_eq!(status.mode.as_deref(), Some("quick"));
        assert_eq!(status.version.as_deref(), Some("2026.12.2"));
        assert!(status.binary_exists);
        assert!(status.logs.iter().any(|l| l.contains("cloudflared 已启动")));
        assert_eq!(notified.load(Ordering::SeqCst), 1);

        controller.stop().await;
        status = poll_status(&controller, |s| !s.running && !s.enabled, 15).await;
        assert!(status.public_url.is_none(), "停止后地址应清空");
        assert!(status.logs.iter().any(|l| l.contains("已手动停止")));

        cancel.cancel();
    }

    #[cfg(windows)]
    async fn poll_status(
        controller: &TunnelController,
        done: impl Fn(&TunnelStatus) -> bool,
        timeout_secs: u64,
    ) -> TunnelStatus {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        loop {
            let status = controller.status().await;
            if done(&status) {
                return status;
            }
            assert!(Instant::now() < deadline, "等待隧道状态超时: {status:?}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}
