#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app_service;
mod auth;
mod autostart;
mod gui;
mod mcp_http;
mod mcp_stdio;
mod oauth;
mod rolling_log;
mod tray;
mod updater;

use anyhow::Result;
use clap::{Parser, Subcommand};
use nexus_core::{AppConfig, PathGuard, ToolContext, ToolRegistry, TrashManager};
use nexus_plugin_exec::ExecPlugin;
use nexus_plugin_fs::FsPlugin;
use nexus_plugin_mcp::ExternalMcpManager;
use nexus_tunnel_supervisor::{TunnelController, TunnelHooks, TunnelMode};
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

#[derive(Parser)]
#[command(
    name = "nexus-mcp",
    about = "NexusMCP — 跨平台本地工作区与多 MCP 聚合网关（原生桌面控制台 + 托盘 + Cloudflare 隧道）"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// 启动原生桌面控制台 + 系统托盘 + MCP 服务（默认无参数模式）
    Gui {
        #[arg(short, long)]
        config: Option<PathBuf>,
        /// 启动后隐藏到系统托盘（适合开机自启）
        #[arg(long)]
        minimized: bool,
    },
    /// 纯无头后台服务模式（不显示桌面窗口与托盘，适合服务器或无桌面环境）
    Serve {
        #[arg(short, long)]
        config: Option<PathBuf>,
    },
    /// 本地 stdio MCP 传输模式（供 Claude Desktop / Cursor / Gemini CLI 零端口直连）
    Stdio {
        #[arg(short, long)]
        config: Option<PathBuf>,
    },
    /// 管理 .mcp_trash 回收站
    Trash {
        #[command(subcommand)]
        action: TrashCommands,
    },
}

#[derive(Subcommand)]
enum TrashCommands {
    List {
        #[arg(short, long, default_value = "config.toml")]
        config: PathBuf,
    },
    Restore {
        trash_id: String,
        #[arg(short, long, default_value = "config.toml")]
        config: PathBuf,
    },
    Cleanup {
        #[arg(short, long, default_value = "config.toml")]
        config: PathBuf,
    },
}

enum Launch {
    Gui { path: PathBuf, minimized: bool },
    Serve(PathBuf),
}

/// Windows release 构建使用无控制台窗口子系统；从终端调用 CLI 子命令时重新挂载父控制台以便输出可见。
#[cfg(all(windows, not(debug_assertions)))]
fn attach_parent_console() {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::System::Console::{
        AttachConsole, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE,
    };

    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
        return;
    }

    let open_console = |name: &str| {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
            .ok()
    };
    let (Some(conout), Some(conin)) = (open_console("CONOUT$"), open_console("CONIN$")) else {
        return;
    };
    let conerr = conout.try_clone().ok();

    unsafe {
        SetStdHandle(STD_OUTPUT_HANDLE, conout.into_raw_handle());
        if let Some(conerr) = conerr {
            SetStdHandle(STD_ERROR_HANDLE, conerr.into_raw_handle());
        }
        SetStdHandle(STD_INPUT_HANDLE, conin.into_raw_handle());
    }
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "info".into());

    #[cfg(not(debug_assertions))]
    {
        if let Ok(file) =
            rolling_log::RollingFile::new("./logs/nexus-mcp.log", rolling_log::MAX_LOG_BYTES)
        {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(file)
                .init();
            return;
        }
    }

    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// 不带 `--config` 启动时确定默认工作目录：
/// - macOS `.app` 安装包（`.../NexusMCP.app/Contents/MacOS/nexus-mcp`）→ `~/Library/Application Support/NexusMCP`（升级替换 .app 不丢配置）
/// - Linux 系统目录安装（`/usr/bin`、`/usr/local/bin`）→ `$XDG_CONFIG_HOME/nexus-mcp` 或 `~/.config/nexus-mcp`
/// - Windows 安装版（如 `D:\NexusMCP`）与便携解压版 → 程序所在目录（相对路径直接落在可执行文件旁边）
fn switch_to_exe_dir() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };

    #[cfg(target_os = "macos")]
    {
        let dir_str = dir.to_string_lossy();
        if dir_str.ends_with(".app/Contents/MacOS") {
            if let Some(home) = std::env::var_os("HOME") {
                let data_dir = PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("NexusMCP");
                let _ = std::fs::create_dir_all(&data_dir);
                let _ = std::env::set_current_dir(&data_dir);
                return;
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if dir == Path::new("/usr/bin")
            || dir == Path::new("/usr/local/bin")
            || dir == Path::new("/bin")
        {
            let base = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
            if let Some(base) = base {
                let data_dir = base.join("nexus-mcp");
                let _ = std::fs::create_dir_all(&data_dir);
                let _ = std::env::set_current_dir(&data_dir);
                return;
            }
        }
    }

    let _ = std::env::set_current_dir(dir);
}

/// 跨平台单实例锁：通过操作系统独占文件锁保证同一配置文件仅运行一个实例。
struct SingleInstanceGuard {
    _file: Option<File>,
}

#[derive(Debug)]
struct AlreadyRunning;

fn lock_path_for(config_path: &Path) -> PathBuf {
    let mut name = config_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("config.toml"));
    name.push(".lock");
    config_path.with_file_name(name)
}

fn acquire_single_instance(config_path: &Path) -> Result<SingleInstanceGuard, AlreadyRunning> {
    let lock_path = lock_path_for(config_path);
    if let Some(parent) = lock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(file) = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
    else {
        warn!("无法打开单实例锁文件 {}，跳过单实例检查", lock_path.display());
        return Ok(SingleInstanceGuard { _file: None });
    };
    match file.try_lock() {
        Ok(()) => Ok(SingleInstanceGuard { _file: Some(file) }),
        Err(std::fs::TryLockError::WouldBlock) => Err(AlreadyRunning),
        Err(e) => {
            warn!("单实例文件锁异常 ({e})，继续启动");
            Ok(SingleInstanceGuard { _file: Some(file) })
        }
    }
}

fn main() -> Result<()> {
    #[cfg(all(windows, not(debug_assertions)))]
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new("stdio")) {
        attach_parent_console();
    }

    let cli = Cli::parse();
    let (launch, explicit_config) = match cli.command {
        None => (
            Launch::Gui {
                path: PathBuf::from("config.toml"),
                minimized: false,
            },
            false,
        ),
        Some(Commands::Gui { config, minimized }) => {
            let explicit = config.is_some();
            (
                Launch::Gui {
                    path: config.unwrap_or_else(|| PathBuf::from("config.toml")),
                    minimized,
                },
                explicit,
            )
        }
        Some(Commands::Serve { config }) => {
            let explicit = config.is_some();
            (
                Launch::Serve(config.unwrap_or_else(|| PathBuf::from("config.toml"))),
                explicit,
            )
        }
        Some(Commands::Stdio { config }) => return run_stdio_mode(config),
        Some(Commands::Trash { action }) => return run_trash(action),
    };
    if !explicit_config {
        switch_to_exe_dir();
    }

    init_logging();

    let rt = tokio::runtime::Runtime::new()?;
    let config_path = match &launch {
        Launch::Gui { path, .. } | Launch::Serve(path) => path.clone(),
    };

    let _instance = match acquire_single_instance(&config_path) {
        Ok(guard) => guard,
        Err(AlreadyRunning) => {
            warn!("这份配置已有 NexusMCP 实例在运行: {}", config_path.display());
            let msg = format!(
                "NexusMCP 已在后台运行（配置: {}）。\n请点击系统托盘图标重新打开控制台窗口。",
                config_path.display()
            );
            let _ = writeln!(std::io::stderr(), "{msg}");
            if matches!(launch, Launch::Gui { .. }) {
                tray::show_info_dialog("NexusMCP 已在运行", &msg);
            }
            return Ok(());
        }
    };

    match launch {
        Launch::Gui { path, minimized } => {
            if let Err(err) = rt_with_gui(rt, path, minimized, _instance) {
                tracing::error!(error = %format!("{err:#}"), "桌面模式启动失败");
                tray::show_error_dialog(
                    "NexusMCP 启动失败",
                    &format!("服务未能启动：\n\n{err:#}\n\n请检查配置文件或 MCP 监听端口占用。"),
                );
                return Err(err);
            }
            Ok(())
        }
        Launch::Serve(path) => rt.block_on(run_headless(path, _instance)),
    }
}

fn run_trash(action: TrashCommands) -> Result<()> {
    match action {
        TrashCommands::List { config } => {
            let cfg = AppConfig::load(&config)?;
            let mgr = TrashManager::new(cfg.filesystem.trash);
            let entries = mgr.list_entries(&cfg.filesystem.allowed_roots)?;
            if entries.is_empty() {
                println!("回收站为空。");
            } else {
                for (_, meta) in entries {
                    println!(
                        "{} | {} | {} bytes | {}",
                        meta.trash_id,
                        meta.deleted_at.to_rfc3339(),
                        meta.size_bytes,
                        meta.original_path.display()
                    );
                }
            }
        }
        TrashCommands::Restore { trash_id, config } => {
            let cfg = AppConfig::load(&config)?;
            let mgr = TrashManager::new(cfg.filesystem.trash);
            let restored = mgr.restore(&trash_id, &cfg.filesystem.allowed_roots)?;
            println!("已成功恢复到: {}", restored.display());
        }
        TrashCommands::Cleanup { config } => {
            let cfg = AppConfig::load(&config)?;
            let mgr = TrashManager::new(cfg.filesystem.trash);
            let removed = mgr.cleanup(&cfg.filesystem.allowed_roots)?;
            println!("已清理 {removed} 条过期/超容回收站记录。");
        }
    }
    Ok(())
}

async fn init_runtime(
    config_path: &Path,
    cancel: CancellationToken,
) -> Result<(mcp_http::SharedRuntime, String)> {
    cleanup_stale_old_files(config_path);

    let (mut cfg, created) = AppConfig::load_or_init(config_path)?;
    if created {
        info!(path = %config_path.display(), "首次启动，已自动生成默认 config.toml");
    }

    let (effective_security, problems) = cfg.effective_security(config_path);
    for problem in problems {
        warn!("{problem}");
    }

    if let Err(e) = app_service::tunnel_spec_from_config(&cfg) {
        warn!("{e}，隧道不会启动");
    }
    if cfg.tunnel.enabled && !cfg.tunnel.is_token_mode() {
        let had_quick_host = cfg
            .server
            .allowed_hosts
            .iter()
            .any(|h| h.to_ascii_lowercase().ends_with(".trycloudflare.com"));
        if !cfg.oauth.public_url.is_empty() || had_quick_host {
            info!("临时隧道模式：等待 cloudflared 分配新的对外地址");
            cfg.oauth.public_url.clear();
            cfg.server
                .allowed_hosts
                .retain(|h| !h.to_ascii_lowercase().ends_with(".trycloudflare.com"));
            if let Err(e) = cfg.save(config_path) {
                warn!("保存配置失败: {e:#}");
            }
        }
    }
    if cfg.tunnel.enabled && cfg.tunnel.is_token_mode() {
        if let Ok(Some(nexus_tunnel_supervisor::TunnelSpec {
            mode:
                TunnelMode::Token {
                    public_url: Some(url),
                    ..
                },
            ..
        })) = app_service::tunnel_spec_from_config(&cfg)
        {
            if cfg.oauth.public_url != url {
                app_service::set_public_url(&mut cfg, &url);
                if let Err(e) = cfg.save(config_path) {
                    warn!("保存配置失败: {e:#}");
                }
            }
        }
    }

    let oauth = Arc::new(oauth::OAuthService::new(cfg.oauth.token_store.clone()));
    match cfg.oauth.base_url() {
        Some(base) => info!(
            metadata = format!("{base}/.well-known/oauth-authorization-server"),
            "OAuth 已启用"
        ),
        None if !cfg.oauth.public_url.trim().is_empty() => {
            warn!("oauth.public_url 缺少 http:// 或 https:// 前缀，OAuth 未启用")
        }
        None => {}
    }

    let path_guard = PathGuard::new(
        &cfg.filesystem.allowed_roots,
        cfg.filesystem.read_only,
        &effective_security,
    )?;
    let trash = TrashManager::new(cfg.filesystem.trash.clone());
    if trash.is_enabled() {
        match trash.cleanup(path_guard.allowed_roots()) {
            Ok(n) if n > 0 => info!("启动清理：已移除 {n} 条过期回收站记录"),
            Err(e) => warn!(?e, "启动清理回收站失败"),
            _ => {}
        }
    }

    let mcp_hub = Arc::new(mcp_http::McpHub::new());
    let exec_plugin = Arc::new(ExecPlugin::new());
    let external_mcp = Arc::new(ExternalMcpManager::new());
    {
        let hub = Arc::clone(&mcp_hub);
        external_mcp.set_tools_changed_callback(Arc::new(move || hub.notify_tools_changed()));
    }

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(FsPlugin::new()))?;
    let exec_tools: Arc<dyn nexus_core::ToolPlugin> = exec_plugin.clone();
    registry.register(exec_tools)?;
    let ext_tools: Arc<dyn nexus_core::ToolPlugin> = external_mcp.clone();
    registry.register(ext_tools)?;

    let mcp_bind = cfg.server.bind.clone();
    let max_read_bytes = cfg.filesystem.max_read_bytes;
    let allow_permanent_delete = cfg.filesystem.allow_permanent_delete;
    let exec_cfg = cfg.exec.clone();
    let initial_external_mcps = cfg.mcp_servers.clone();

    let initial_tunnel = app_service::tunnel_spec_from_config(&cfg).ok().flatten();
    let config_path = Arc::new(config_path.to_path_buf());
    let config = Arc::new(RwLock::new(cfg));

    let hooks = TunnelHooks {
        on_public_url: Some({
            let config = Arc::clone(&config);
            let config_path = Arc::clone(&config_path);
            Arc::new(move |url: &str| {
                let (config, config_path) = (Arc::clone(&config), Arc::clone(&config_path));
                let url = url.to_string();
                tokio::spawn(async move {
                    if let Err(e) = app_service::apply_public_url(&config, &config_path, &url).await
                    {
                        warn!("写入隧道对外地址失败: {e}");
                    }
                });
            })
        }),
    };
    let tunnel = TunnelController::spawn(initial_tunnel, cancel, hooks);

    // 后台异步接入已配置的外部 MCP，不阻塞主窗口与核心 HTTP 端口启动
    if !initial_external_mcps.is_empty() {
        let mgr = Arc::clone(&external_mcp);
        tokio::spawn(async move {
            mgr.sync_config(&initial_external_mcps).await;
        });
    }

    let runtime = mcp_http::SharedRuntime {
        config_path,
        config,
        tool_ctx: Arc::new(RwLock::new(ToolContext {
            path_guard,
            trash,
            max_read_bytes,
            allow_permanent_delete,
            exec: exec_cfg,
        })),
        registry: Arc::new(registry),
        exec_plugin,
        external_mcp,
        tunnel,
        oauth,
        mcp_hub,
    };

    Ok((runtime, mcp_bind))
}

fn run_stdio_mode(config: Option<PathBuf>) -> Result<()> {
    let explicit_config = config.is_some();
    let config_path = config.unwrap_or_else(|| PathBuf::from("config.toml"));
    if !explicit_config {
        switch_to_exe_dir();
    }

    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "warn".into());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init();

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let (cfg, _created) = AppConfig::load_or_init(&config_path)?;
        let (effective_security, _) = cfg.effective_security(&config_path);
        let path_guard = PathGuard::new(
            &cfg.filesystem.allowed_roots,
            cfg.filesystem.read_only,
            &effective_security,
        )?;
        let trash = TrashManager::new(cfg.filesystem.trash.clone());

        let exec_plugin = Arc::new(ExecPlugin::new());
        let external_mcp = Arc::new(ExternalMcpManager::new());
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(FsPlugin::new()))?;
        let exec_tools: Arc<dyn nexus_core::ToolPlugin> = exec_plugin.clone();
        registry.register(exec_tools)?;
        let ext_tools: Arc<dyn nexus_core::ToolPlugin> = external_mcp.clone();
        registry.register(ext_tools)?;

        if !cfg.mcp_servers.is_empty() {
            // stdio 模式下最多等待 5 秒完成外部 MCP 发现，超时转后台继续连接，避免阻塞主客户端握手
            let mgr = Arc::clone(&external_mcp);
            let servers = cfg.mcp_servers.clone();
            let handle = tokio::spawn(async move {
                mgr.sync_config(&servers).await;
            });
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle).await;
        }

        let max_read_bytes = cfg.filesystem.max_read_bytes;
        let allow_permanent_delete = cfg.filesystem.allow_permanent_delete;
        let exec_cfg = cfg.exec.clone();
        let oauth = Arc::new(oauth::OAuthService::new(cfg.oauth.token_store.clone()));

        let runtime = mcp_http::SharedRuntime {
            config_path: Arc::new(config_path),
            config: Arc::new(RwLock::new(cfg)),
            tool_ctx: Arc::new(RwLock::new(ToolContext {
                path_guard,
                trash,
                max_read_bytes,
                allow_permanent_delete,
                exec: exec_cfg,
            })),
            registry: Arc::new(registry),
            exec_plugin,
            external_mcp,
            tunnel: TunnelController::spawn(None, CancellationToken::new(), TunnelHooks::default()),
            oauth,
            mcp_hub: Arc::new(mcp_http::McpHub::new()),
        };

        mcp_stdio::run_stdio(runtime).await
    })
}

async fn spawn_mcp_http_server(
    runtime: mcp_http::SharedRuntime,
    mcp_bind: String,
    cancel: CancellationToken,
) -> Result<tokio::task::JoinHandle<()>> {
    let mcp_app = mcp_http::build_mcp_router(runtime);
    let mcp_listener = TcpListener::bind(&mcp_bind).await?;
    info!(mcp = %mcp_bind, "NexusMCP HTTP 服务已监听（无本地 Web UI 端口）");

    let handle = tokio::spawn(async move {
        let _ = axum::serve(mcp_listener, mcp_app)
            .with_graceful_shutdown(async move { cancel.cancelled().await })
            .await;
    });
    Ok(handle)
}

fn rt_with_gui(
    rt: tokio::runtime::Runtime,
    config_path: PathBuf,
    minimized: bool,
    _instance: SingleInstanceGuard,
) -> Result<()> {
    let cancel = CancellationToken::new();
    let handle = rt.handle().clone();

    let (runtime, h_mcp) = rt.block_on(async {
        let (runtime, mcp_bind) = init_runtime(&config_path, cancel.clone()).await?;
        let autostart = runtime.config.read().await.autostart;
        match autostart::sync(autostart) {
            Ok(Some(command)) => info!(command = %command, "已同步开机自启项"),
            Ok(None) => {}
            Err(e) => warn!("{e}"),
        }
        let h_mcp = spawn_mcp_http_server(runtime.clone(), mcp_bind, cancel.clone()).await?;
        Ok::<_, anyhow::Error>((runtime, h_mcp))
    })?;

    let gui_res = gui::run_desktop_app(runtime.clone(), handle, cancel.clone(), minimized);
    cancel.cancel();

    rt.block_on(async {
        let _ = runtime.exec_plugin.stop_all_background().await;
        runtime.external_mcp.shutdown_all().await;
        let _ = h_mcp.await;
    });

    gui_res.map_err(anyhow::Error::msg)
}

async fn run_headless(config_path: PathBuf, _instance: SingleInstanceGuard) -> Result<()> {
    let cancel = CancellationToken::new();
    let (runtime, mcp_bind) = init_runtime(&config_path, cancel.clone()).await?;
    let h_mcp = spawn_mcp_http_server(runtime.clone(), mcp_bind, cancel.clone()).await?;
    let _ = tokio::signal::ctrl_c().await;
    info!("收到 Ctrl+C，正在退出...");
    cancel.cancel();
    let _ = runtime.exec_plugin.stop_all_background().await;
    runtime.external_mcp.shutdown_all().await;
    let _ = h_mcp.await;
    Ok(())
}

/// 清理程序目录和配置目录下残留的 `*.old`（更新遗留文件）
fn cleanup_stale_old_files(config_path: &Path) {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.to_path_buf());
        }
    }
    if let Some(dir) = config_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !dirs.iter().any(|d| d == dir) {
            dirs.push(dir.to_path_buf());
        }
    }
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_old = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                let lower = n.to_ascii_lowercase();
                lower == "cloudflared.old"
                    || lower == "nexus-mcp.exe.old"
                    || lower == "omni-fs-mcp.exe.old"
            });
            if is_old {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_instance_guard_detects_duplicate_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let guard = acquire_single_instance(&config).unwrap();
        assert!(
            acquire_single_instance(&config).is_err(),
            "同一配置的第二个实例应被拒绝"
        );
        let other = acquire_single_instance(&dir.path().join("other.toml")).unwrap();
        drop((guard, other));
        assert!(acquire_single_instance(&config).is_ok());
    }
}
