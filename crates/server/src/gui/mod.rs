//! NexusMCP 跨平台原生桌面控制台（基于 `eframe / egui`，支持 Windows / macOS / Linux）。
//! 采用「左侧固定导航栏 + 右侧自适应卡片区」布局，完美适配 100%~200% 多 DPI 显示与窄屏缩放；
//! 关闭窗口时自动隐藏到系统托盘并停止定时重绘（零空转能耗），点击托盘图标即刻唤醒。

mod theme;

use crate::app_service::{self, SaveMcpSecurityParams, SaveTunnelParams};
use crate::mcp_http::SharedRuntime;
use crate::tray::{AppTray, TrayAction};
use crate::updater::{self, ReleaseInfo};
use eframe::egui::{self, Color32, RichText, Vec2};
use nexus_core::config::{
    normalize_external_mcp_id, parse_mcp_servers_json, ExternalMcpServerConfig,
    ExternalMcpTransport,
};
use nexus_core::{AppConfig, ExecMode, TrashEntryMeta};
use nexus_plugin_mcp::ExternalMcpStatus;
use nexus_tunnel_supervisor::{DownloadState, TunnelStatus};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Tunnel,
    ExternalMcp,
    Workspace,
    Connect,
    Trash,
    Settings,
}

#[derive(Clone)]
struct LiveSnapshot {
    config: AppConfig,
    tunnel_status: TunnelStatus,
    tunnel_binary_exists: bool,
    download: DownloadState,
    external_mcps: Vec<ExternalMcpStatus>,
    exposed_tools_count: usize,
    autostart_cmd: Option<String>,
}

enum UiEvent {
    Snapshot(Box<LiveSnapshot>),
    TrashList(Result<Vec<TrashEntryMeta>, String>),
    Toast(String, bool),
    /// 只读检查 Cloudflare Token 和域名，绝不重置或清空表单输入
    CloudflareCheckResult(String, bool),
    /// 一键创建并绑定固定域名完成；仅成功时携带最新保存配置同步隧道表单
    CloudflareSetupResult {
        msg: String,
        ok: bool,
        updated_cfg: Option<Box<AppConfig>>,
    },
    ApiKeyReset(String),
    UpdateCheckFinished {
        manual: bool,
        result: Result<ReleaseInfo, String>,
    },
    /// 逐次人工弹窗授权模式收到新命令请求时唤醒窗口
    ApprovalWake,
}

struct ExternalEditorState {
    open: bool,
    is_new: bool,
    id: String,
    transport: ExternalMcpTransport,
    enabled: bool,
    command: String,
    args_text: String,
    env_text: String,
    cwd: String,
    url: String,
    headers_text: String,
    timeout_secs: String,
    auto_restart: bool,
    disabled_tools: Vec<String>,
    validation_error: Option<String>,
}

impl Default for ExternalEditorState {
    fn default() -> Self {
        Self {
            open: false,
            is_new: true,
            id: String::new(),
            transport: ExternalMcpTransport::Stdio,
            enabled: true,
            command: String::new(),
            args_text: String::new(),
            env_text: String::new(),
            cwd: String::new(),
            url: String::new(),
            headers_text: String::new(),
            timeout_secs: "30".to_string(),
            auto_restart: true,
            disabled_tools: Vec::new(),
            validation_error: None,
        }
    }
}

pub fn run_desktop_app(
    runtime: SharedRuntime,
    rt_handle: tokio::runtime::Handle,
    cancel: CancellationToken,
    start_minimized: bool,
) -> Result<(), String> {
    // 960×640 初始尺寸，最小 760×520：在 1080p @ 150%（1280×720）及 1366×768 屏上均不被任务栏遮挡
    let initial_title = format!("NexusMCP v{}", env!("CARGO_PKG_VERSION"));
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(initial_title)
        .with_inner_size([960.0, 640.0])
        .with_min_inner_size([760.0, 520.0])
        .with_visible(!start_minimized);
    if let Some(icon) = crate::tray::load_window_icon() {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        centered: true,
        ..Default::default()
    };

    eframe::run_native(
        "NexusMCP",
        options,
        Box::new(move |cc| {
            theme::configure_fonts(&cc.egui_ctx);
            theme::apply_theme(&cc.egui_ctx);

            let (tray_tx, tray_rx) = mpsc::channel();
            let allow_exit = Arc::new(AtomicBool::new(false));
            let tray = match AppTray::create() {
                Ok(t) => {
                    t.spawn_event_pump(
                        cc.egui_ctx.clone(),
                        tray_tx,
                        Arc::clone(&allow_exit),
                        runtime.clone(),
                        rt_handle.clone(),
                        cancel.clone(),
                    );
                    Some(t)
                }
                Err(e) => {
                    warn!("{e}（将以纯桌面窗口模式运行）");
                    None
                }
            };

            let app = NexusGuiApp::new(GuiInit {
                runtime,
                rt_handle,
                cancel,
                allow_exit,
                tray,
                tray_rx,
                egui_ctx: cc.egui_ctx.clone(),
                window_visible: !start_minimized,
            });
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| format!("启动原生桌面界面失败: {e}"))
}

struct NexusGuiApp {
    runtime: SharedRuntime,
    rt_handle: tokio::runtime::Handle,
    cancel: CancellationToken,
    tray: Option<AppTray>,
    tray_rx: mpsc::Receiver<TrayAction>,
    ev_tx: mpsc::Sender<UiEvent>,
    ev_rx: mpsc::Receiver<UiEvent>,
    egui_ctx: egui::Context,
    brand_texture: Option<egui::TextureHandle>,

    tab: Tab,
    allow_exit: Arc<AtomicBool>,
    window_visible: bool,
    last_poll: Instant,
    snapshot: Option<LiveSnapshot>,
    forms_initialized: bool,

    // 隧道表单与日志缓存
    tunnel_binary: String,
    tunnel_mode: String,
    tunnel_token: String,
    tunnel_public_url: String,
    tunnel_enabled: bool,
    app_autostart: bool,
    cf_api_token: String,
    cf_domain: String,
    cf_subdomain: String,
    cf_busy: bool,
    cf_result: Option<(String, bool)>,
    one_click_busy: bool,
    last_dl_running: bool,
    cached_log_len: usize,
    cached_log_tail: String,
    cached_log_text: String,

    // 安全与命令表单（带后端同步基线，防止后台隧道变更被旧表单覆盖）
    server_name_input: String,
    last_window_title: String,
    last_tray_tooltip: String,
    roots_text: String,
    hosts_text: String,
    last_synced_hosts_text: String,
    read_only: bool,
    allow_permanent_delete: bool,
    exec_enabled: bool,
    prev_exec_enabled: bool,
    exec_mode: ExecMode,
    prev_exec_mode: ExecMode,
    exec_unlimited_timeout: bool,
    exec_timeout_text: String,
    exec_programs_text: String,
    show_api_key: bool,
    confirm_exec_modal: bool,
    confirm_reset_key_modal: bool,

    // 外部 MCP 管理
    ext_editor: ExternalEditorState,
    confirm_delete_ext: Option<String>,
    import_json_open: bool,
    import_json_text: String,
    import_json_error: Option<String>,

    // 回收站
    trash_items: Vec<TrashEntryMeta>,
    trash_loaded: bool,
    confirm_cleanup_trash: bool,

    // 客户端接入
    conn_url: String,
    last_auto_conn_url: String,
    oauth_url_input: String,
    last_synced_oauth_url: String,
    show_key_in_snippets: bool,

    // 悬浮 Toast 与版本更新检测
    toast: Option<(String, bool, Instant)>,
    update_checking: bool,
    update_info: Option<ReleaseInfo>,
    update_dismissed: bool,
}

struct GuiInit {
    runtime: SharedRuntime,
    rt_handle: tokio::runtime::Handle,
    cancel: CancellationToken,
    allow_exit: Arc<AtomicBool>,
    tray: Option<AppTray>,
    tray_rx: mpsc::Receiver<TrayAction>,
    egui_ctx: egui::Context,
    window_visible: bool,
}

impl NexusGuiApp {
    fn new(init: GuiInit) -> Self {
        let GuiInit {
            runtime,
            rt_handle,
            cancel,
            allow_exit,
            tray,
            tray_rx,
            egui_ctx,
            window_visible,
        } = init;
        let brand_texture = load_brand_texture(&egui_ctx);
        let (ev_tx, ev_rx) = mpsc::channel();
        // 注册逐次人工弹窗授权唤醒回调：收到命令请求时即使窗口隐藏在托盘也立即拉起聚焦
        {
            let wake_ctx = egui_ctx.clone();
            let wake_tx = ev_tx.clone();
            runtime.exec_plugin.set_approval_notify(Arc::new(move || {
                wake_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                wake_ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                wake_ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                let _ = wake_tx.send(UiEvent::ApprovalWake);
                wake_ctx.request_repaint();
            }));
        }
        let mut app = Self {
            runtime,
            rt_handle,
            cancel,
            tray,
            tray_rx,
            ev_tx,
            ev_rx,
            egui_ctx,
            brand_texture,
            tab: Tab::Tunnel,
            allow_exit,
            window_visible,
            last_poll: Instant::now() - Duration::from_secs(10),
            snapshot: None,
            forms_initialized: false,
            tunnel_binary: String::new(),
            tunnel_mode: "quick".to_string(),
            tunnel_token: String::new(),
            tunnel_public_url: String::new(),
            tunnel_enabled: false,
            app_autostart: false,
            cf_api_token: String::new(),
            cf_domain: String::new(),
            cf_subdomain: String::new(),
            cf_busy: false,
            cf_result: None,
            one_click_busy: false,
            last_dl_running: false,
            cached_log_len: 0,
            cached_log_tail: String::new(),
            cached_log_text: "暂无日志".to_string(),
            server_name_input: String::new(),
            last_window_title: format!("NexusMCP v{}", env!("CARGO_PKG_VERSION")),
            last_tray_tooltip: String::new(),
            roots_text: String::new(),
            hosts_text: String::new(),
            last_synced_hosts_text: String::new(),
            read_only: false,
            allow_permanent_delete: false,
            exec_enabled: false,
            prev_exec_enabled: false,
            exec_mode: ExecMode::Allowlist,
            prev_exec_mode: ExecMode::Allowlist,
            exec_unlimited_timeout: false,
            exec_timeout_text: "60".to_string(),
            exec_programs_text: String::new(),
            show_api_key: false,
            confirm_exec_modal: false,
            confirm_reset_key_modal: false,
            ext_editor: ExternalEditorState::default(),
            confirm_delete_ext: None,
            import_json_open: false,
            import_json_text: String::new(),
            import_json_error: None,
            trash_items: Vec::new(),
            trash_loaded: false,
            confirm_cleanup_trash: false,
            conn_url: "https://mcp.yourdomain.com/mcp".to_string(),
            last_auto_conn_url: String::new(),
            oauth_url_input: String::new(),
            last_synced_oauth_url: String::new(),
            show_key_in_snippets: false,
            toast: None,
            update_checking: false,
            update_info: None,
            update_dismissed: false,
        };
        app.request_snapshot();
        app.request_update_check(false);
        app
    }

    fn request_update_check(&mut self, manual: bool) {
        if self.update_checking {
            return;
        }
        self.update_checking = true;
        let tx = self.ev_tx.clone();
        let ctx = self.egui_ctx.clone();
        self.rt_handle.spawn(async move {
            let proxy = crate::autostart::system_proxy();
            let result = tokio::task::spawn_blocking(move || {
                updater::check_latest_release(proxy.as_deref())
            })
            .await
            .unwrap_or_else(|e| Err(format!("检查更新任务异常: {e}")));
            let _ = tx.send(UiEvent::UpdateCheckFinished { manual, result });
            ctx.request_repaint();
        });
    }

    fn show_toast(&mut self, msg: impl Into<String>, ok: bool) {
        self.toast = Some((msg.into(), ok, Instant::now() + Duration::from_secs(4)));
    }

    fn request_snapshot(&mut self) {
        self.last_poll = Instant::now();
        let rt = self.runtime.clone();
        let tx = self.ev_tx.clone();
        let ctx = self.egui_ctx.clone();
        self.rt_handle.spawn(async move {
            let cfg = rt.config.read().await.clone();
            let tunnel_status = rt.tunnel.status().await;
            let download = rt.tunnel.download_state();
            let external_mcps = rt.external_mcp.statuses();
            let exec_enabled = cfg.exec.enabled;
            let exposed_tools_count = rt
                .registry
                .list_tools()
                .into_iter()
                .filter(|t| exec_enabled || !t.name.starts_with("cmd_"))
                .count();
            let tunnel_binary_exists = cfg.tunnel.binary.exists();
            let autostart_cmd = crate::autostart::current();
            let _ = tx.send(UiEvent::Snapshot(Box::new(LiveSnapshot {
                config: cfg,
                tunnel_status,
                tunnel_binary_exists,
                download,
                external_mcps,
                exposed_tools_count,
                autostart_cmd,
            })));
            ctx.request_repaint();
        });
    }

    fn request_trash_list(&self) {
        let rt = self.runtime.clone();
        let tx = self.ev_tx.clone();
        let ctx = self.egui_ctx.clone();
        self.rt_handle.spawn(async move {
            let res = app_service::list_trash(&rt).await;
            let _ = tx.send(UiEvent::TrashList(res));
            ctx.request_repaint();
        });
    }

    fn sync_forms_from_config(&mut self, cfg: &AppConfig) {
        self.server_name_input = cfg.server.name.clone();
        self.tunnel_binary = cfg.tunnel.binary.display().to_string();
        self.tunnel_mode = cfg.tunnel.mode.clone();
        self.tunnel_public_url = cfg.tunnel.public_url.clone();
        self.tunnel_enabled = cfg.tunnel.enabled;
        self.app_autostart = cfg.autostart;
        self.cf_domain = cfg.tunnel.cloudflare.zone_name.clone();
        self.cf_subdomain = nexus_tunnel_supervisor::subdomain_of(
            &cfg.tunnel.cloudflare.hostname,
            &cfg.tunnel.cloudflare.zone_name,
        )
        .unwrap_or_default();

        self.roots_text = cfg
            .filesystem
            .allowed_roots
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let hosts = cfg.server.allowed_hosts.join("\n");
        self.hosts_text = hosts.clone();
        self.last_synced_hosts_text = hosts;
        self.read_only = cfg.filesystem.read_only;
        self.allow_permanent_delete = cfg.filesystem.allow_permanent_delete;
        self.exec_enabled = cfg.exec.enabled;
        self.prev_exec_enabled = cfg.exec.enabled;
        self.exec_mode = cfg.exec.mode;
        self.prev_exec_mode = cfg.exec.mode;
        self.exec_unlimited_timeout = cfg.exec.default_timeout_secs == 0;
        self.exec_timeout_text = if cfg.exec.default_timeout_secs == 0 {
            "60".to_string()
        } else {
            cfg.exec.default_timeout_secs.to_string()
        };
        self.exec_programs_text = cfg.exec.allowed_programs.join("\n");
        self.oauth_url_input = cfg.oauth.public_url.clone();
        self.last_synced_oauth_url = cfg.oauth.public_url.clone();
    }

    /// 检查「工作区与命令」页是否有未保存的表单改动
    fn is_workspace_form_dirty(&self) -> bool {
        let Some(snap) = &self.snapshot else {
            return false;
        };
        let cfg = &snap.config;
        let orig_roots = cfg
            .filesystem
            .allowed_roots
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let orig_hosts = cfg.server.allowed_hosts.join("\n");
        let orig_progs = cfg.exec.allowed_programs.join("\n");

        let orig_unlimited = cfg.exec.default_timeout_secs == 0;
        let timeout_dirty = self.exec_unlimited_timeout != orig_unlimited
            || (!self.exec_unlimited_timeout
                && self.exec_timeout_text.trim() != cfg.exec.default_timeout_secs.to_string());

        self.roots_text.trim() != orig_roots.trim()
            || self.hosts_text.trim() != orig_hosts.trim()
            || self.read_only != cfg.filesystem.read_only
            || self.allow_permanent_delete != cfg.filesystem.allow_permanent_delete
            || self.exec_enabled != cfg.exec.enabled
            || self.exec_mode != cfg.exec.mode
            || timeout_dirty
            || self.exec_programs_text.trim() != orig_progs.trim()
    }

    fn handle_tray_actions(&mut self, ctx: &egui::Context) {
        while let Ok(act) = self.tray_rx.try_recv() {
            match act {
                TrayAction::ShowWindow => {
                    self.window_visible = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    self.request_snapshot();
                }
                TrayAction::Toast(msg, ok) => {
                    self.show_toast(msg, ok);
                }
            }
        }
    }

    fn trigger_real_exit(&mut self, ctx: &egui::Context) {
        info!("收到退出指令，正在优雅关闭 NexusMCP");
        self.allow_exit.store(true, Ordering::SeqCst);
        self.cancel.cancel();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn drain_ui_events(&mut self) {
        while let Ok(ev) = self.ev_rx.try_recv() {
            match ev {
                UiEvent::Snapshot(snap) => {
                    if !self.forms_initialized {
                        self.sync_forms_from_config(&snap.config);
                        self.forms_initialized = true;
                    } else {
                        // 防止 P0 状态覆盖 Bug：当后端因隧道变更自动更新 allowed_hosts / oauth.public_url 时，
                        // 若用户当前未手动修改该字段，自动同步最新值，避免保存其他项时把隧道域名冲掉。
                        let latest_hosts = snap.config.server.allowed_hosts.join("\n");
                        if latest_hosts != self.last_synced_hosts_text {
                            if self.hosts_text == self.last_synced_hosts_text {
                                self.hosts_text = latest_hosts.clone();
                            }
                            self.last_synced_hosts_text = latest_hosts;
                        }
                        let latest_oauth = snap.config.oauth.public_url.clone();
                        if latest_oauth != self.last_synced_oauth_url {
                            if self.oauth_url_input == self.last_synced_oauth_url {
                                self.oauth_url_input = latest_oauth.clone();
                            }
                            self.last_synced_oauth_url = latest_oauth;
                        }
                        self.app_autostart = snap.config.autostart;
                        self.tunnel_enabled = snap.config.tunnel.enabled;
                        self.prev_exec_enabled = snap.config.exec.enabled;
                        self.prev_exec_mode = snap.config.exec.mode;
                    }

                    // 更新日志缓存（仅在变化时重新 join）
                    let tail = snap
                        .tunnel_status
                        .logs
                        .back()
                        .cloned()
                        .unwrap_or_default();
                    if snap.tunnel_status.logs.len() != self.cached_log_len
                        || tail != self.cached_log_tail
                    {
                        self.cached_log_len = snap.tunnel_status.logs.len();
                        self.cached_log_tail = tail;
                        self.cached_log_text = if snap.tunnel_status.logs.is_empty() {
                            "暂无日志".to_string()
                        } else {
                            snap.tunnel_status
                                .logs
                                .iter()
                                .cloned()
                                .collect::<Vec<_>>()
                                .join("\n")
                        };
                    }

                    // 自动同步接入页远程 URL
                    let auto_mcp = snap
                        .tunnel_status
                        .public_url
                        .as_deref()
                        .map(|u| format!("{}/mcp", u.trim_end_matches('/')))
                        .or_else(|| snap.config.oauth.resource_url())
                        .unwrap_or_default();
                    if !auto_mcp.is_empty() && auto_mcp != self.last_auto_conn_url {
                        if self.conn_url == self.last_auto_conn_url
                            || self.conn_url == "https://mcp.yourdomain.com/mcp"
                        {
                            self.conn_url = auto_mcp.clone();
                        }
                        self.last_auto_conn_url = auto_mcp;
                    }

                    // 下载完成提醒
                    if self.last_dl_running && !snap.download.running && snap.download.finished {
                        if let Some(err) = &snap.download.error {
                            self.show_toast(format!("cloudflared 下载失败: {err}"), false);
                        } else if snap.download.restart_required {
                            self.show_toast("cloudflared 更新完成，请点击「重启隧道」生效", true);
                        } else {
                            self.show_toast("cloudflared 下载并通过数字签名校验", true);
                        }
                    }
                    self.last_dl_running = snap.download.running;

                    // 动态同步系统托盘 Tooltip
                    let dname = snap.config.server.display_name();
                    let tstate = if snap.tunnel_status.running && snap.tunnel_status.ready {
                        "隧道已连接"
                    } else if snap.tunnel_status.running {
                        "隧道连接中"
                    } else {
                        "本地运行中"
                    };
                    let tip = format!("{dname} · {tstate}（{} 工具）", snap.exposed_tools_count);
                    if tip != self.last_tray_tooltip {
                        if let Some(tray) = &self.tray {
                            tray.set_tooltip(&tip);
                        }
                        self.last_tray_tooltip = tip;
                    }

                    self.snapshot = Some(*snap);
                }
                UiEvent::TrashList(res) => match res {
                    Ok(items) => {
                        self.trash_items = items;
                        self.trash_loaded = true;
                    }
                    Err(e) => self.show_toast(format!("加载回收站失败: {e}"), false),
                },
                UiEvent::Toast(msg, ok) => {
                    self.one_click_busy = false;
                    self.show_toast(msg, ok);
                    self.request_snapshot();
                }
                UiEvent::CloudflareCheckResult(msg, ok) => {
                    self.cf_busy = false;
                    self.cf_result = Some((msg.clone(), ok));
                    self.show_toast(msg, ok);
                }
                UiEvent::CloudflareSetupResult {
                    msg,
                    ok,
                    updated_cfg,
                } => {
                    self.cf_busy = false;
                    self.cf_result = Some((msg.clone(), ok));
                    if let Some(cfg) = updated_cfg {
                        self.tunnel_binary = cfg.tunnel.binary.display().to_string();
                        self.tunnel_mode = cfg.tunnel.mode.clone();
                        self.tunnel_public_url = cfg.tunnel.public_url.clone();
                        self.tunnel_enabled = cfg.tunnel.enabled;
                        self.cf_domain = cfg.tunnel.cloudflare.zone_name.clone();
                        self.cf_subdomain = nexus_tunnel_supervisor::subdomain_of(
                            &cfg.tunnel.cloudflare.hostname,
                            &cfg.tunnel.cloudflare.zone_name,
                        )
                        .unwrap_or_default();
                        self.cf_api_token.clear();
                        self.tunnel_token.clear();
                    }
                    self.show_toast(msg, ok);
                    self.request_snapshot();
                }
                UiEvent::ApiKeyReset(new_key) => {
                    self.show_api_key = true;
                    if let Some(snap) = &mut self.snapshot {
                        snap.config.server.api_key = new_key;
                    }
                    self.show_toast("API Key 已重置并立即热生效", true);
                    self.request_snapshot();
                }
                UiEvent::UpdateCheckFinished { manual, result } => {
                    self.update_checking = false;
                    match result {
                        Ok(info) => {
                            let has_update = info.has_update;
                            let tag = info.tag_name.clone();
                            if has_update {
                                self.update_dismissed = false;
                            }
                            self.update_info = Some(info);
                            if manual {
                                if has_update {
                                    self.show_toast(
                                        format!("发现新版本 {tag}，点击顶部横幅前往下载"),
                                        true,
                                    );
                                } else {
                                    self.show_toast(
                                        format!("当前已是最新版本 v{}", updater::current_version()),
                                        true,
                                    );
                                }
                            }
                        }
                        Err(e) => {
                            if manual {
                                self.show_toast(e, false);
                            }
                        }
                    }
                }
                UiEvent::ApprovalWake => {
                    self.window_visible = true;
                }
            }
        }
    }

    fn current_mcp_url(&self) -> Option<String> {
        let snap = self.snapshot.as_ref()?;
        if let Some(url) = &snap.tunnel_status.public_url {
            return Some(format!("{}/mcp", url.trim_end_matches('/')));
        }
        snap.config.oauth.resource_url()
    }

    fn tunnel_indicator(&self) -> (&'static str, Color32) {
        let Some(snap) = &self.snapshot else {
            return ("检测中", theme::TEXT_SECONDARY);
        };
        let st = &snap.tunnel_status;
        if st.running && st.ready {
            ("隧道已连接", theme::SUCCESS)
        } else if st.enabled && !snap.tunnel_binary_exists {
            ("未安装", theme::DANGER)
        } else if st.running {
            ("连接中", theme::ACCENT_TEXT)
        } else if st.enabled {
            ("异常", theme::DANGER)
        } else {
            ("未启用", theme::WARNING)
        }
    }

    // ---- 左侧固定侧边栏导航 ----
    fn render_sidebar(&mut self, ctx: &egui::Context) {
        let display_name = self
            .snapshot
            .as_ref()
            .map(|s| s.config.server.display_name())
            .unwrap_or_else(|| "NexusMCP".to_string());
        let version = env!("CARGO_PKG_VERSION");
        let desired_title = if display_name == "NexusMCP" {
            format!("NexusMCP v{version}")
        } else {
            format!("{display_name} — NexusMCP v{version}")
        };
        if desired_title != self.last_window_title {
            self.last_window_title = desired_title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(desired_title));
        }

        let (_, tunnel_dot) = self.tunnel_indicator();
        let ext_summary = self.snapshot.as_ref().map(|s| {
            let ok = s.external_mcps.iter().filter(|m| m.connected).count();
            (ok, s.external_mcps.len())
        });
        let workspace_dirty = self.is_workspace_form_dirty();
        let has_update = self
            .update_info
            .as_ref()
            .map(|i| i.has_update)
            .unwrap_or(false);

        egui::SidePanel::left("nexus_sidebar")
            .resizable(false)
            .exact_width(196.0)
            .frame(
                egui::Frame::NONE
                    .fill(theme::BG_SIDEBAR)
                    .stroke(egui::Stroke::new(1.0_f32, theme::BORDER_SUBTLE))
                    .inner_margin(egui::Margin::symmetric(12, 14)),
            )
            .show(ctx, |ui| {
                // 品牌头区（内嵌 28x28 图标 + 自定义实例名 + 版本号）
                ui.horizontal(|ui| {
                    if let Some(tex) = &self.brand_texture {
                        ui.add(
                            egui::Image::new((tex.id(), Vec2::splat(28.0)))
                                .corner_radius(egui::CornerRadius::same(6)),
                        );
                    }
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        theme::truncated_label(ui, &display_name, 14, theme::TEXT_PRIMARY);
                        ui.label(
                            RichText::new(format!("NexusMCP v{}", env!("CARGO_PKG_VERSION")))
                                .small()
                                .color(theme::TEXT_MUTED),
                        );
                    });
                });

                ui.add_space(14.0);
                ui.separator();
                ui.add_space(8.0);

                // 导航按钮列表（6 大单一职责页面，功能归属互不交叉）
                type NavItem<'a> = (Tab, &'a str, Option<(String, Color32)>);
                let nav_items: [NavItem<'_>; 6] = [
                    (Tab::Tunnel, "总览与隧道", Some(("●".to_string(), tunnel_dot))),
                    (
                        Tab::ExternalMcp,
                        "外部 MCP 聚合",
                        ext_summary.and_then(|(ok, total)| {
                            (total > 0).then(|| (format!("{ok}/{total}"), theme::ACCENT_TEXT))
                        }),
                    ),
                    (
                        Tab::Workspace,
                        "工作区与命令",
                        workspace_dirty.then(|| ("未保存".to_string(), theme::WARNING)),
                    ),
                    (Tab::Connect, "客户端接入", None),
                    (Tab::Trash, "回收站", None),
                    (
                        Tab::Settings,
                        "系统设置",
                        has_update.then(|| ("新版".to_string(), theme::SUCCESS)),
                    ),
                ];

                for (tab, label, badge_opt) in nav_items {
                    let active = self.tab == tab;
                    let fill = if active {
                        theme::ACCENT_SOFT
                    } else {
                        Color32::TRANSPARENT
                    };
                    let stroke = if active {
                        egui::Stroke::new(1.0_f32, theme::ACCENT_TEXT)
                    } else {
                        egui::Stroke::NONE
                    };
                    let mut frame_resp = egui::Frame::NONE
                        .fill(fill)
                        .stroke(stroke)
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(10, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(label)
                                        .color(if active {
                                            Color32::WHITE
                                        } else {
                                            theme::TEXT_SECONDARY
                                        })
                                        .strong(),
                                );
                                if let Some((btext, bcol)) = badge_opt {
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            // 选中态下 badge 文字提亮，彻底避免蓝底蓝字混色
                                            let badge_color = if active && bcol == theme::ACCENT_TEXT
                                            {
                                                Color32::from_rgb(224, 240, 255)
                                            } else {
                                                bcol
                                            };
                                            ui.label(
                                                RichText::new(btext).small().strong().color(badge_color),
                                            );
                                        },
                                    );
                                }
                            });
                        })
                        .response;
                    frame_resp = frame_resp.interact(egui::Sense::click());
                    if !active && frame_resp.hovered() {
                        ui.painter().rect_stroke(
                            frame_resp.rect,
                            egui::CornerRadius::same(8),
                            egui::Stroke::new(1.0_f32, theme::BORDER_STRONG),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if frame_resp.clicked() {
                        self.tab = tab;
                        if tab == Tab::Trash {
                            self.request_trash_list();
                        } else {
                            self.request_snapshot();
                        }
                    }
                    ui.add_space(2.0);
                }

                // 底部全局应用控制（托盘驻留 + 退出；若有新版本时提供醒目直达按钮）
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.add_space(2.0);
                    if ui
                        .add_sized(
                            [ui.available_width(), 28.0],
                            egui::Button::new(RichText::new("彻底退出").color(theme::DANGER_TEXT))
                                .fill(theme::DANGER_BG)
                                .stroke(egui::Stroke::new(1.0_f32, theme::DANGER_BORDER))
                                .corner_radius(egui::CornerRadius::same(6)),
                        )
                        .clicked()
                    {
                        self.trigger_real_exit(ctx);
                    }

                    if self.tray.is_some()
                        && ui
                            .add_sized(
                                [ui.available_width(), 28.0],
                                egui::Button::new(
                                    RichText::new("隐藏到托盘").color(theme::TEXT_PRIMARY),
                                )
                                .fill(theme::BG_ELEVATED)
                                .stroke(egui::Stroke::new(1.0_f32, theme::BORDER_STRONG))
                                .corner_radius(egui::CornerRadius::same(6)),
                            )
                            .clicked()
                    {
                        self.window_visible = false;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                    }

                    if let Some(info) = self.update_info.as_ref().filter(|i| i.has_update) {
                        let url = info.html_url.clone();
                        let label = format!("更新 {} ↗", info.tag_name);
                        if ui
                            .add_sized(
                                [ui.available_width(), 28.0],
                                egui::Button::new(
                                    RichText::new(label).strong().color(Color32::WHITE),
                                )
                                .fill(theme::ACCENT_BTN)
                                .stroke(egui::Stroke::new(1.0_f32, theme::ACCENT_TEXT))
                                .corner_radius(egui::CornerRadius::same(6)),
                            )
                            .clicked()
                        {
                            if let Err(e) = open_url_in_browser(&url) {
                                self.show_toast(format!("打开下载页失败: {e}"), false);
                            }
                        }
                    }

                    ui.separator();
                });
            });
    }

    // ---- Tab 1: 总览与 Cloudflare 隧道 ----
    fn render_tunnel_tab(&mut self, ui: &mut egui::Ui) {
        let Some(snap) = self.snapshot.clone() else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("正在加载服务状态...");
            });
            return;
        };
        let st = &snap.tunnel_status;
        let dl = &snap.download;
        let is_token = snap.config.tunnel.is_token_mode();
        let (t_label, t_color) = self.tunnel_indicator();

        egui::ScrollArea::vertical().show(ui, |ui| {
            // 1. 顶部 4 格总览 KPI 仪表盘
            let ext_ok = snap.external_mcps.iter().filter(|m| m.connected).count();
            let ext_total = snap.external_mcps.len();
            ui.columns(4, |cols| {
                theme::kpi_card(
                    &mut cols[0],
                    "MCP 服务监听",
                    &snap.config.server.bind,
                    if snap.config.filesystem.read_only {
                        "只读保护模式"
                    } else {
                        "读写模式 · 正常在线"
                    },
                    theme::SUCCESS,
                );
                theme::kpi_card(
                    &mut cols[1],
                    "对外暴露工具",
                    &format!("{} 个", snap.exposed_tools_count),
                    if !snap.config.exec.enabled {
                        "本地命令已关闭"
                    } else {
                        match snap.config.exec.mode {
                            ExecMode::Allowlist => "命令：白名单保护",
                            ExecMode::Approval => "命令：逐次弹窗授权",
                            ExecMode::Unrestricted => "命令：完全放行",
                        }
                    },
                    theme::ACCENT_TEXT,
                );
                theme::kpi_card(
                    &mut cols[2],
                    "外部 MCP 聚合",
                    &format!("{ext_ok} / {ext_total}"),
                    if ext_total == 0 {
                        "可导入 mcpServers"
                    } else {
                        "已连接 / 已配置"
                    },
                    theme::PURPLE_TEXT,
                );
                theme::kpi_card(
                    &mut cols[3],
                    "白名单目录",
                    &format!("{} 个", snap.config.filesystem.allowed_roots.len()),
                    if snap.config.oauth.base_url().is_some() {
                        "OAuth 2.1 已启用"
                    } else {
                        "仅静态 Key 鉴权"
                    },
                    theme::TEXT_PRIMARY,
                );
            });

            ui.add_space(12.0);

            // 2. Cloudflare 隧道主控卡
            theme::card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Cloudflare 公网隧道").strong().size(15.0));
                    theme::status_pill(ui, t_label, t_color);
                    ui.label(
                        RichText::new(if is_token {
                            "固定域名模式"
                        } else {
                            "临时域名模式（重启后变化）"
                        })
                        .small()
                        .color(theme::TEXT_SECONDARY),
                    );
                    if let Some(ver) = &st.version {
                        ui.label(
                            RichText::new(format!("· cloudflared {ver}"))
                                .small()
                                .color(theme::TEXT_MUTED),
                        );
                    }
                });

                ui.add_space(8.0);
                if let Some(mcp_url) = self.current_mcp_url() {
                    ui.label(
                        RichText::new("远程 MCP 接入地址（Gemini 关联应用选 OAuth 直接填此地址）：")
                            .small()
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.horizontal(|ui| {
                        let w = (ui.available_width() - 96.0).max(180.0);
                        theme::selectable_readonly_line(ui, &mcp_url, w);
                        if theme::secondary_button(ui, "复制地址", true).clicked() {
                            if crate::tray::copy_to_clipboard(&mcp_url) {
                                self.show_toast("已复制 MCP 接入地址", true);
                            } else {
                                self.show_toast("复制失败", false);
                            }
                        }
                    });
                } else {
                    ui.horizontal_wrapped(|ui| {
                        if st.enabled && st.running {
                            ui.spinner();
                        }
                        ui.label(
                            RichText::new(if st.enabled {
                                "正在连接 Cloudflare 边缘节点，就绪后自动显示公网 HTTPS 地址..."
                            } else {
                                "隧道未开启。点击「一键开启隧道」自动下载官方 cloudflared 并获取公网地址。"
                            })
                            .color(theme::TEXT_SECONDARY),
                        );
                    });
                }

                ui.add_space(10.0);
                // 状态机主控按钮：未开启时显示「一键开启隧道」，运行/启用时显示「重启隧道 + 停止隧道」，消除重复按钮
                let is_active = st.enabled || st.running;
                ui.horizontal_wrapped(|ui| {
                    if self.one_click_busy {
                        ui.spinner();
                    }
                    if !is_active {
                        if theme::primary_button(ui, "一键开启隧道", !self.one_click_busy).clicked()
                        {
                            self.trigger_one_click_tunnel();
                        }
                    } else {
                        if theme::secondary_button(ui, "重启隧道", !self.one_click_busy).clicked() {
                            self.run_tunnel_control("restart");
                        }
                        if theme::danger_button(ui, "停止隧道", true).clicked() {
                            self.run_tunnel_control("stop");
                        }
                    }
                });

                if dl.running {
                    ui.add_space(8.0);
                    let prog = dl
                        .total
                        .filter(|&t| t > 0)
                        .map(|t| (dl.received as f32 / t as f32).clamp(0.0, 1.0))
                        .unwrap_or(0.05);
                    let text = match dl.total {
                        Some(t) => format!(
                            "下载中：{} / {}（完成后自动校验数字签名）",
                            theme::format_bytes(dl.received),
                            theme::format_bytes(t)
                        ),
                        None => format!("下载中：{}", theme::format_bytes(dl.received)),
                    };
                    ui.add(egui::ProgressBar::new(prog).text(text).animate(true));
                } else if let Some(err) = &dl.error {
                    ui.add_space(4.0);
                    ui.colored_label(theme::DANGER, format!("下载失败：{err}"));
                } else if dl.finished && dl.restart_required {
                    ui.add_space(4.0);
                    ui.colored_label(
                        theme::WARNING,
                        "新版本 cloudflared 已就绪，请点击「重启隧道」切换生效（临时域名会更换）。",
                    );
                }
            });

            ui.add_space(12.0);

            // 3. 固定域名绑定（Cloudflare 已有域名 + 子域名）与隧道模式卡片（默认常驻可见，不再深藏折叠框）
            theme::card(ui, |ui| {
                theme::section_title(
                    ui,
                    "公网域名模式（支持绑定已有 Cloudflare 子域名为固定 MCP 地址）",
                    Some("临时域名免账号即开即用；若你在 Cloudflare 上已有域名，切换下方「绑定自有固定域名」即可把任意子域名设为永久不变的 MCP 地址。"),
                );

                ui.horizontal_wrapped(|ui| {
                    if theme::segment_button(
                        ui,
                        "临时域名（免账号 *.trycloudflare.com）",
                        self.tunnel_mode != "token",
                    )
                    .clicked()
                    {
                        self.tunnel_mode = "quick".to_string();
                    }
                    if theme::segment_button(
                        ui,
                        "绑定自有 Cloudflare 域名（固定 MCP 地址）",
                        self.tunnel_mode == "token",
                    )
                    .clicked()
                    {
                        self.tunnel_mode = "token".to_string();
                    }
                });

                ui.add_space(10.0);
                let field_w = (ui.available_width() - 200.0).clamp(200.0, 440.0);

                if self.tunnel_mode == "token" {
                    // 若已经绑定过 Cloudflare 域名，醒目展示当前固定绑定状态
                    if snap.config.tunnel.cloudflare.is_bound() {
                        let bound_host = &snap.config.tunnel.cloudflare.hostname;
                        let bound_url = format!("https://{bound_host}/mcp");
                        egui::Frame::NONE
                            .fill(Color32::from_rgba_unmultiplied(74, 222, 128, 22))
                            .stroke(egui::Stroke::new(
                                1.0_f32,
                                Color32::from_rgba_unmultiplied(74, 222, 128, 110),
                            ))
                            .corner_radius(egui::CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!("当前已绑定固定地址：{bound_url}"))
                                            .strong()
                                            .color(theme::SUCCESS),
                                    );
                                    ui.label(
                                        RichText::new(
                                            "（修改下方子域名并重新点击「一键创建并绑定固定地址」会自动切走旧子域名）",
                                        )
                                        .small()
                                        .color(theme::TEXT_SECONDARY),
                                    );
                                });
                            });
                        ui.add_space(8.0);
                    }

                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("方式 A：用 Cloudflare API Token 一键绑定已有域名/子域名（推荐）")
                                .strong()
                                .color(theme::TEXT_PRIMARY),
                        );
                        if theme::secondary_button(ui, "打开 Cloudflare 创建 Token ↗", true)
                            .clicked()
                        {
                            if let Err(e) =
                                open_url_in_browser(nexus_tunnel_supervisor::API_TOKEN_URL)
                            {
                                self.show_toast(format!("打开浏览器失败: {e}"), false);
                            }
                        }
                    });
                    ui.label(
                        RichText::new(
                            "Token 只需 3 项权限：Account → Cloudflare Tunnel: Edit；Zone → DNS: Edit；Zone → Zone: Read（Zone Resources 包含目标域名）。程序会自动创建命名隧道、写入 Ingress 与 DNS CNAME，如未安装 cloudflared 也会自动下载。",
                        )
                        .small()
                        .color(theme::TEXT_SECONDARY),
                    );
                    ui.add_space(6.0);

                    egui::Grid::new("cf_grid")
                        .num_columns(2)
                        .spacing([12.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("Cloudflare API Token：");
                            let hint = if !snap.config.tunnel.cloudflare.api_token.is_empty() {
                                "已安全保存（留空沿用已保存 Token）"
                            } else {
                                "粘贴 Cloudflare API Token"
                            };
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cf_api_token)
                                    .password(true)
                                    .hint_text(hint)
                                    .desired_width(field_w),
                            );
                            ui.end_row();

                            ui.label("已有站点域名（已接入 CF）：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cf_domain)
                                    .hint_text("例如 example.com")
                                    .desired_width(field_w.min(280.0)),
                            );
                            ui.end_row();

                            ui.label("固定子域名前缀（留空用根域名）：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.cf_subdomain)
                                    .hint_text("例如 mcp / home-pc / macbook")
                                    .desired_width(field_w.min(280.0)),
                            );
                            ui.end_row();
                        });

                    // 实时预览最终生成的固定 MCP 地址
                    let dom_trim = self.cf_domain.trim().trim_end_matches('.');
                    let sub_trim = self.cf_subdomain.trim().trim_end_matches('.');
                    if !dom_trim.is_empty() {
                        ui.add_space(4.0);
                        if sub_trim.contains('.') {
                            ui.colored_label(
                                theme::WARNING,
                                "提示：子域名请只填一级前缀（如 mcp），不要包含点号（多级子域名需 Cloudflare 高级证书）。",
                            );
                        } else {
                            let host_preview = if sub_trim.is_empty() {
                                dom_trim.to_ascii_lowercase()
                            } else {
                                format!(
                                    "{}.{}",
                                    sub_trim.to_ascii_lowercase(),
                                    dom_trim.to_ascii_lowercase()
                                )
                            };
                            let tunnel_name_preview = snap.config.server.server_slug();
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("将生成固定 MCP 地址：")
                                        .small()
                                        .color(theme::TEXT_SECONDARY),
                                );
                                ui.label(
                                    RichText::new(format!("https://{host_preview}/mcp"))
                                        .monospace()
                                        .strong()
                                        .color(theme::ACCENT_TEXT),
                                );
                                ui.label(
                                    RichText::new(format!("（隧道名：{tunnel_name_preview}）"))
                                        .small()
                                        .color(theme::TEXT_MUTED),
                                );
                            });
                        }
                    }

                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        if self.cf_busy {
                            ui.spinner();
                        }
                        if theme::secondary_button(ui, "检查 Token 和域名", !self.cf_busy)
                            .clicked()
                        {
                            self.cf_busy = true;
                            let rt = self.runtime.clone();
                            let tx = self.ev_tx.clone();
                            let ectx = self.egui_ctx.clone();
                            let tok = self.cf_api_token.clone();
                            let dom = self.cf_domain.clone();
                            self.rt_handle.spawn(async move {
                                let ev = match app_service::check_cloudflare(&rt, tok, dom).await {
                                    Ok(m) => UiEvent::CloudflareCheckResult(m, true),
                                    Err(e) => UiEvent::CloudflareCheckResult(e, false),
                                };
                                let _ = tx.send(ev);
                                ectx.request_repaint();
                            });
                        }
                        if theme::primary_button(ui, "一键创建并绑定固定地址", !self.cf_busy)
                            .clicked()
                        {
                            self.cf_busy = true;
                            let rt = self.runtime.clone();
                            let tx = self.ev_tx.clone();
                            let ectx = self.egui_ctx.clone();
                            let tok = self.cf_api_token.clone();
                            let dom = self.cf_domain.clone();
                            let sub = self.cf_subdomain.clone();
                            self.rt_handle.spawn(async move {
                                let ev =
                                    match app_service::setup_cloudflare(&rt, tok, dom, sub).await {
                                        Ok(msg) => {
                                            let cfg = rt.config.read().await.clone();
                                            UiEvent::CloudflareSetupResult {
                                                msg,
                                                ok: true,
                                                updated_cfg: Some(Box::new(cfg)),
                                            }
                                        }
                                        Err(msg) => UiEvent::CloudflareSetupResult {
                                            msg,
                                            ok: false,
                                            updated_cfg: None,
                                        },
                                    };
                                let _ = tx.send(ev);
                                ectx.request_repaint();
                            });
                        }
                    });
                    if let Some((msg, ok)) = &self.cf_result {
                        ui.add_space(6.0);
                        ui.colored_label(if *ok { theme::SUCCESS } else { theme::DANGER }, msg);
                    }

                    ui.add_space(10.0);
                    egui::CollapsingHeader::new(
                        RichText::new("方式 B：手动填写已有命名隧道 Token 与固定地址")
                            .color(theme::TEXT_SECONDARY),
                    )
                    .id_salt("manual_token_header")
                    .default_open(is_token && !snap.config.tunnel.cloudflare.is_bound())
                    .show(ui, |ui| {
                        ui.add_space(4.0);
                        egui::Grid::new("manual_tok_grid")
                            .num_columns(2)
                            .spacing([12.0, 8.0])
                            .show(ui, |ui| {
                                ui.label("命名隧道 Token：");
                                let hint = if !snap.config.tunnel.token.is_empty() {
                                    "已保存（留空沿用）"
                                } else {
                                    "粘贴命名隧道 Token"
                                };
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.tunnel_token)
                                        .password(true)
                                        .hint_text(hint)
                                        .desired_width(field_w),
                                );
                                ui.end_row();

                                ui.label("固定对外地址：");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.tunnel_public_url)
                                        .hint_text("https://mcp.example.com")
                                        .desired_width(field_w),
                                );
                                ui.end_row();
                            });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if theme::primary_button(ui, "保存手动 Token 并重启隧道", true)
                                .clicked()
                            {
                                self.tunnel_mode = "token".to_string();
                                self.tunnel_enabled = true;
                                self.save_tunnel_form(true);
                            }
                            if theme::secondary_button(ui, "仅保存手动配置", true).clicked() {
                                self.tunnel_mode = "token".to_string();
                                self.save_tunnel_form(false);
                            }
                        });
                    });
                } else {
                    ui.label(
                        RichText::new(
                            "临时域名模式无需 Cloudflare 账号，点击上方「一键开启隧道」即可自动下载 cloudflared 并获取临时 *.trycloudflare.com 地址（每次重启变化）。若想给多台电脑分配永久固定的专属子域名，请切换到右侧「绑定自有 Cloudflare 域名」。",
                        )
                        .color(theme::TEXT_SECONDARY),
                    );
                    if is_token {
                        ui.add_space(8.0);
                        if theme::secondary_button(ui, "切回临时域名并重启隧道", true).clicked() {
                            self.tunnel_mode = "quick".to_string();
                            self.tunnel_enabled = true;
                            self.save_tunnel_form(true);
                        }
                    }
                }

                ui.add_space(10.0);
                egui::CollapsingHeader::new(
                    RichText::new("高级：cloudflared 程序路径与版本更新")
                        .color(theme::TEXT_SECONDARY),
                )
                .id_salt("tunnel_bin_adv_header")
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    egui::Grid::new("tunnel_adv_grid")
                        .num_columns(2)
                        .spacing([12.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("cloudflared 路径：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.tunnel_binary)
                                    .desired_width(field_w),
                            );
                            ui.end_row();
                        });
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        if theme::secondary_button(ui, "保存程序路径", true).clicked() {
                            self.save_tunnel_form(false);
                        }
                        if theme::secondary_button(ui, "下载 / 更新 cloudflared", !dl.running)
                            .clicked()
                        {
                            let rt = self.runtime.clone();
                            let tx = self.ev_tx.clone();
                            let ectx = self.egui_ctx.clone();
                            self.rt_handle.spawn(async move {
                                let ev = match app_service::download_tunnel_binary(&rt).await {
                                    Ok(()) => UiEvent::Toast(
                                        "已开始下载 cloudflared...".to_string(),
                                        true,
                                    ),
                                    Err(e) => UiEvent::Toast(e, false),
                                };
                                let _ = tx.send(ev);
                                ectx.request_repaint();
                            });
                        }
                    });
                });
            });

            ui.add_space(12.0);

            // 4. 实时日志卡片（使用缓存文本 + 复制按钮）
            theme::card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("隧道实时日志").strong().size(14.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::secondary_button(ui, "复制日志", true).clicked()
                            && crate::tray::copy_to_clipboard(&self.cached_log_text)
                        {
                            self.show_toast("已复制隧道日志", true);
                        }
                    });
                });
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .id_salt("tunnel_log_scroll")
                    .max_height(200.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        theme::selectable_readonly_code(ui, &self.cached_log_text, 8);
                    });
            });
        });
    }

    fn trigger_one_click_tunnel(&mut self) {
        self.one_click_busy = true;
        let rt = self.runtime.clone();
        let tx = self.ev_tx.clone();
        let ectx = self.egui_ctx.clone();
        self.rt_handle.spawn(async move {
            let exists = rt.config.read().await.tunnel.binary.exists();
            if !exists {
                if let Err(e) = app_service::download_tunnel_binary(&rt).await {
                    let _ = tx.send(UiEvent::Toast(e, false));
                    ectx.request_repaint();
                    return;
                }
                let deadline = tokio::time::Instant::now() + Duration::from_secs(20 * 60);
                while tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    let dl = rt.tunnel.download_state();
                    if !dl.running {
                        if let Some(err) = dl.error {
                            let _ = tx.send(UiEvent::Toast(format!("下载失败: {err}"), false));
                            ectx.request_repaint();
                            return;
                        }
                        break;
                    }
                }
            }
            let ev = match app_service::control_tunnel(&rt, "restart").await {
                Ok(()) => UiEvent::Toast("隧道已启动，正在等待分配公网地址...".to_string(), true),
                Err(e) => UiEvent::Toast(e, false),
            };
            let _ = tx.send(ev);
            ectx.request_repaint();
        });
    }

    fn run_tunnel_control(&self, action: &'static str) {
        let rt = self.runtime.clone();
        let tx = self.ev_tx.clone();
        let ectx = self.egui_ctx.clone();
        self.rt_handle.spawn(async move {
            let ev = match app_service::control_tunnel(&rt, action).await {
                Ok(()) => UiEvent::Toast(format!("已执行隧道操作: {action}"), true),
                Err(e) => UiEvent::Toast(e, false),
            };
            let _ = tx.send(ev);
            ectx.request_repaint();
        });
    }

    fn save_tunnel_form(&mut self, restart: bool) {
        let params = SaveTunnelParams {
            enabled: self.tunnel_enabled,
            binary: self.tunnel_binary.clone(),
            mode: self.tunnel_mode.clone(),
            token: self.tunnel_token.clone(),
            public_url: self.tunnel_public_url.clone(),
            restart,
        };
        let rt = self.runtime.clone();
        let tx = self.ev_tx.clone();
        let ectx = self.egui_ctx.clone();
        self.rt_handle.spawn(async move {
            let ev = match app_service::save_tunnel(&rt, params).await {
                Ok(()) => UiEvent::Toast("隧道配置已保存".to_string(), true),
                Err(e) => UiEvent::Toast(e, false),
            };
            let _ = tx.send(ev);
            ectx.request_repaint();
        });
    }

    // ---- Tab 2: 外部 MCP 聚合 ----
    fn render_external_mcp_tab(&mut self, ui: &mut egui::Ui) {
        let Some(snap) = self.snapshot.clone() else {
            ui.spinner();
            return;
        };

        theme::section_title(
            ui,
            "外部 MCP 聚合中心",
            Some("接入本机任意 stdio / Streamable HTTP MCP，自动发现能力并按 <插件ID>__<工具名> 统一暴露给远程智能体。"),
        );

        ui.horizontal_wrapped(|ui| {
            if theme::primary_button(ui, "+ 新增外部 MCP", true).clicked() {
                self.ext_editor = ExternalEditorState {
                    open: true,
                    is_new: true,
                    ..Default::default()
                };
            }
            if theme::secondary_button(ui, "一键导入 mcpServers JSON", true).clicked() {
                self.import_json_error = None;
                self.import_json_open = true;
            }
            if theme::secondary_button(ui, "刷新状态", true).clicked() {
                self.request_snapshot();
            }
        });
        ui.add_space(10.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            if snap.external_mcps.is_empty() {
                theme::card(ui, |ui| {
                    ui.label(RichText::new("尚未接入任何外部本地 MCP").strong());
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "支持将 GitHub、Notion、数据库、Playwright 等任意本地 MCP 聚合成一个统一入口。点击上方「+ 新增外部 MCP」或直接粘贴标准 mcpServers JSON 即可接入。",
                        )
                        .color(theme::TEXT_SECONDARY),
                    );
                });
                return;
            }

            let desc_max_chars = ((ui.available_width() - 260.0) / 8.0).clamp(24.0, 90.0) as usize;

            for st in &snap.external_mcps {
                theme::card(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&st.id).strong().size(15.0));
                        let trans = match st.transport {
                            ExternalMcpTransport::Stdio => "stdio",
                            ExternalMcpTransport::Http => "http",
                        };
                        theme::status_pill(ui, trans, theme::TEXT_SECONDARY);
                        let (label, color) = if !st.enabled {
                            ("已停用", theme::TEXT_SECONDARY)
                        } else if st.connecting {
                            ("连接中", theme::ACCENT_TEXT)
                        } else if st.connected {
                            ("已连接", theme::SUCCESS)
                        } else {
                            ("未连接", theme::DANGER)
                        };
                        if st.connecting {
                            ui.spinner();
                        }
                        theme::status_pill(ui, label, color);

                        let enabled_tools = st.tools.iter().filter(|t| !t.disabled).count();
                        ui.label(
                            RichText::new(format!(
                                "工具 {enabled_tools}/{} · 资源 {} · Prompt {}",
                                st.tools.len(),
                                st.resources_count,
                                st.prompts_count
                            ))
                            .small()
                            .color(theme::TEXT_SECONDARY),
                        );
                    });

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        let toggle_label = if st.enabled { "停用" } else { "启用" };
                        if theme::secondary_button(ui, toggle_label, true).clicked() {
                            let id = st.id.clone();
                            let next = !st.enabled;
                            let rt = self.runtime.clone();
                            let tx = self.ev_tx.clone();
                            let ectx = self.egui_ctx.clone();
                            self.rt_handle.spawn(async move {
                                let ev = match app_service::set_external_mcp_enabled(&rt, &id, next)
                                    .await
                                {
                                    Ok(()) => UiEvent::Toast(
                                        format!(
                                            "外部 MCP '{}' 已{}",
                                            id,
                                            if next { "启用" } else { "停用" }
                                        ),
                                        true,
                                    ),
                                    Err(e) => UiEvent::Toast(e, false),
                                };
                                let _ = tx.send(ev);
                                ectx.request_repaint();
                            });
                        }
                        if theme::secondary_button(ui, "重新探测", st.enabled && !st.connecting)
                            .clicked()
                        {
                            let id = st.id.clone();
                            let rt = self.runtime.clone();
                            let tx = self.ev_tx.clone();
                            let ectx = self.egui_ctx.clone();
                            self.rt_handle.spawn(async move {
                                let ev = match app_service::reconnect_external_mcp(&rt, &id).await {
                                    Ok(()) => UiEvent::Toast(format!("已重新探测 {id}"), true),
                                    Err(e) => UiEvent::Toast(e, false),
                                };
                                let _ = tx.send(ev);
                                ectx.request_repaint();
                            });
                        }
                        if theme::secondary_button(ui, "编辑配置", true).clicked() {
                            if let Some(cfg) = snap.config.mcp_servers.get(&st.id) {
                                self.open_editor_for(&st.id, cfg);
                            }
                        }
                        if theme::danger_button(ui, "删除", true).clicked() {
                            self.confirm_delete_ext = Some(st.id.clone());
                        }
                    });

                    if let Some(err) = &st.last_error {
                        ui.add_space(4.0);
                        ui.colored_label(theme::DANGER, format!("连接错误：{err}"));
                    }

                    if !st.tools.is_empty() {
                        ui.add_space(6.0);
                        egui::CollapsingHeader::new(format!(
                            "细粒度工具暴露开关（已开放 {} / 共 {} 个）",
                            st.tools.iter().filter(|t| !t.disabled).count(),
                            st.tools.len()
                        ))
                        .id_salt(format!("ext_tools_{}", st.id))
                        .show(ui, |ui| {
                            for tool in &st.tools {
                                let mut exposed = !tool.disabled;
                                ui.horizontal(|ui| {
                                    if ui.checkbox(&mut exposed, &tool.exposed_name).changed() {
                                        let sid = st.id.clone();
                                        let raw_tool = tool.raw_name.clone();
                                        let disabled = !exposed;
                                        let rt = self.runtime.clone();
                                        let tx = self.ev_tx.clone();
                                        let ectx = self.egui_ctx.clone();
                                        self.rt_handle.spawn(async move {
                                            let ev = match app_service::set_external_mcp_tool_disabled(
                                                &rt, &sid, &raw_tool, disabled,
                                            )
                                            .await
                                            {
                                                Ok(()) => UiEvent::Toast(
                                                    format!(
                                                        "工具 {}__{} 已{}",
                                                        sid,
                                                        raw_tool,
                                                        if disabled { "禁用" } else { "开放" }
                                                    ),
                                                    true,
                                                ),
                                                Err(e) => UiEvent::Toast(e, false),
                                            };
                                            let _ = tx.send(ev);
                                            ectx.request_repaint();
                                        });
                                    }
                                    theme::truncated_label(
                                        ui,
                                        &tool.description,
                                        desc_max_chars,
                                        theme::TEXT_SECONDARY,
                                    );
                                });
                            }
                        });
                    }
                });
                ui.add_space(10.0);
            }
        });
    }

    fn open_editor_for(&mut self, id: &str, cfg: &ExternalMcpServerConfig) {
        self.ext_editor = ExternalEditorState {
            open: true,
            is_new: false,
            id: id.to_string(),
            transport: cfg.transport,
            enabled: cfg.enabled,
            command: cfg.command.clone().unwrap_or_default(),
            args_text: cfg.args.join("\n"),
            env_text: map_to_lines(&cfg.env),
            cwd: cfg
                .cwd
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            url: cfg.url.clone().unwrap_or_default(),
            headers_text: map_to_lines(&cfg.headers),
            timeout_secs: cfg.timeout_secs.to_string(),
            auto_restart: cfg.auto_restart,
            disabled_tools: cfg.disabled_tools.clone(),
            validation_error: None,
        };
    }

    // ---- Tab 3: 工作区与命令 ----
    fn render_workspace_tab(&mut self, ui: &mut egui::Ui) {
        let Some(snap) = self.snapshot.clone() else {
            ui.spinner();
            return;
        };
        let dirty = self.is_workspace_form_dirty();

        egui::ScrollArea::vertical().show(ui, |ui| {
            // 未保存修改醒目横幅
            if dirty {
                egui::Frame::NONE
                    .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 24))
                    .stroke(egui::Stroke::new(1.0_f32, theme::WARNING))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.colored_label(
                                theme::WARNING,
                                "当前页面有未保存的修改，请点击「保存并热更新」生效。",
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if theme::primary_button(ui, "保存并热更新", true).clicked() {
                                        self.try_save_security();
                                    }
                                    if theme::secondary_button(ui, "放弃修改", true).clicked() {
                                        self.sync_forms_from_config(&snap.config);
                                        self.show_toast("已还原为当前生效配置", true);
                                    }
                                },
                            );
                        });
                    });
                ui.add_space(10.0);
            }

            // 1. 工作区目录与文件保护卡
            theme::card(ui, |ui| {
                theme::section_title(
                    ui,
                    "工作区目录与文件保护",
                    Some("所有内置文件工具均严格受 PathGuard 约束，且本服务配置、令牌库与日志目录自动受运行期黑名单保护。"),
                );
                ui.label("允许访问的白名单目录（每行一个）：");
                ui.add(
                    egui::TextEdit::multiline(&mut self.roots_text)
                        .font(egui::TextStyle::Monospace)
                        .desired_rows(4)
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut self.read_only, "只读模式（禁止一切写入与修改）");
                    ui.checkbox(&mut self.allow_permanent_delete, "允许物理永久删除");
                    if self.allow_permanent_delete {
                        ui.colored_label(theme::WARNING, "（警告：开启后绕过 .mcp_trash 回收站）");
                    }
                });

                ui.add_space(8.0);
                egui::CollapsingHeader::new(
                    RichText::new("高级：允许访问的 Host 域名白名单（防 DNS Rebinding）")
                        .color(theme::TEXT_SECONDARY),
                )
                .id_salt("allowed_hosts_adv")
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(
                            "每行一个域名或 IP；Cloudflare 隧道域名与 OAuth 域名由系统自动维护，通常无需手改。",
                        )
                        .small()
                        .color(theme::TEXT_SECONDARY),
                    );
                    ui.add(
                        egui::TextEdit::multiline(&mut self.hosts_text)
                            .font(egui::TextStyle::Monospace)
                            .desired_rows(3)
                            .desired_width(f32::INFINITY),
                    );
                });
            });

            ui.add_space(12.0);

            // 2. 本地命令执行卡（支持三模式切换与不限超时时间）
            theme::card(ui, |ui| {
                theme::section_title(
                    ui,
                    "本地命令执行（支持白名单 / 逐次弹窗授权 / 完全放行）",
                    Some("支持按场景切换授权模式，并可选择不限超时时间等待长耗时构建/部署任务自然完成。"),
                );
                ui.checkbox(&mut self.exec_enabled, "允许通过鉴权的 MCP 客户端执行本地命令");
                ui.add_space(8.0);
                ui.add_enabled_ui(self.exec_enabled, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("执行授权模式：").color(theme::TEXT_SECONDARY));
                        if theme::segment_button(
                            ui,
                            "白名单直启",
                            self.exec_mode == ExecMode::Allowlist,
                        )
                        .clicked()
                        {
                            self.exec_mode = ExecMode::Allowlist;
                        }
                        if theme::segment_button(
                            ui,
                            "逐次人工弹窗授权",
                            self.exec_mode == ExecMode::Approval,
                        )
                        .clicked()
                        {
                            self.exec_mode = ExecMode::Approval;
                        }
                        if theme::segment_button(
                            ui,
                            "完全放行",
                            self.exec_mode == ExecMode::Unrestricted,
                        )
                        .clicked()
                        {
                            self.exec_mode = ExecMode::Unrestricted;
                        }
                    });

                    ui.add_space(4.0);
                    match self.exec_mode {
                        ExecMode::Allowlist => {
                            ui.label(
                                RichText::new(
                                    "填写程序白名单时自动启用无 shell 直启并禁止自定义 env；留空时允许执行常规命令但保留内置高危词防呆拦截。",
                                )
                                .small()
                                .color(theme::TEXT_SECONDARY),
                            );
                        }
                        ExecMode::Approval => {
                            ui.label(
                                RichText::new(
                                    "每次 AI 调用 cmd_run / cmd_start 均会在本机弹出授权确认窗（即使藏在托盘也会自动弹起），点击「允许执行」才真正运行。",
                                )
                                .small()
                                .color(theme::ACCENT_TEXT),
                            );
                        }
                        ExecMode::Unrestricted => {
                            ui.label(
                                RichText::new(
                                    "完全放行模式：凭鉴权直接执行任意本地命令，不限制程序白名单、不触发内置高危命令拦截（仅建议可信个人环境开启）。",
                                )
                                .small()
                                .color(theme::WARNING),
                            );
                        }
                    }

                    ui.add_space(8.0);
                    if self.exec_mode == ExecMode::Allowlist {
                        ui.label("程序白名单（每行一个原生程序裸名，留空放行常规命令）：");
                        ui.add(
                            egui::TextEdit::multiline(&mut self.exec_programs_text)
                                .font(egui::TextStyle::Monospace)
                                .hint_text("cargo\ngit\npython\nnode")
                                .desired_rows(3)
                                .desired_width(f32::INFINITY),
                        );
                        ui.add_space(6.0);
                    }

                    ui.horizontal_wrapped(|ui| {
                        ui.checkbox(
                            &mut self.exec_unlimited_timeout,
                            "不限超时时间（等待命令自然结束，直到进程退出或客户端取消）",
                        );
                    });
                    if !self.exec_unlimited_timeout {
                        ui.horizontal(|ui| {
                            ui.label("单次命令默认超时（秒，1–86400）：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.exec_timeout_text)
                                    .desired_width(100.0),
                            );
                        });
                    }
                });
            });

            ui.add_space(12.0);
            // 页面级统一保存操作条（清晰作用于上方「工作区目录」与「本地命令执行」全部配置）
            ui.horizontal(|ui| {
                if theme::primary_button(ui, "保存工作区与命令配置并热更新", true).clicked() {
                    self.try_save_security();
                }
                if dirty && theme::secondary_button(ui, "还原修改", true).clicked() {
                    self.sync_forms_from_config(&snap.config);
                    self.show_toast("已还原为当前生效配置", true);
                }
            });
        });
    }

    fn try_save_security(&mut self) {
        let entering_high_risk = self.exec_enabled
            && match self.exec_mode {
                ExecMode::Approval => false,
                ExecMode::Unrestricted => {
                    !self.prev_exec_enabled || self.prev_exec_mode != ExecMode::Unrestricted
                }
                ExecMode::Allowlist => !self.prev_exec_enabled,
            };
        if entering_high_risk {
            self.confirm_exec_modal = true;
        } else {
            self.commit_save_security();
        }
    }

    fn commit_save_security(&mut self) {
        let timeout: u64 = if self.exec_unlimited_timeout {
            0
        } else {
            match self.exec_timeout_text.trim().parse::<u64>() {
                Ok(v) if (1..=86_400).contains(&v) => v,
                _ => {
                    self.show_toast("命令默认超时必须是 1 到 86400 之间的正整数（秒）", false);
                    return;
                }
            }
        };
        let params = SaveMcpSecurityParams {
            allowed_roots: self.roots_text.lines().map(str::to_string).collect(),
            allowed_hosts: self.hosts_text.lines().map(str::to_string).collect(),
            read_only: self.read_only,
            allow_permanent_delete: self.allow_permanent_delete,
            exec_enabled: self.exec_enabled,
            exec_mode: self.exec_mode,
            exec_unlimited_timeout: self.exec_unlimited_timeout,
            exec_timeout_secs: timeout,
            exec_allowed_programs: self
                .exec_programs_text
                .lines()
                .map(str::to_string)
                .collect(),
        };
        let rt = self.runtime.clone();
        let tx = self.ev_tx.clone();
        let ectx = self.egui_ctx.clone();
        self.rt_handle.spawn(async move {
            let ev = match app_service::save_mcp_security(&rt, params).await {
                Ok(()) => UiEvent::Toast("工作区与安全配置已保存并热生效".to_string(), true),
                Err(e) => UiEvent::Toast(e, false),
            };
            let _ = tx.send(ev);
            ectx.request_repaint();
        });
    }

    // ---- Tab 4: 回收站 ----
    fn render_trash_tab(&mut self, ui: &mut egui::Ui) {
        if !self.trash_loaded {
            self.request_trash_list();
            self.trash_loaded = true;
        }
        theme::section_title(
            ui,
            "安全回收站 (.mcp_trash)",
            Some("AI 删除文件默认先移入回收站并保留原路径元信息，可随时一键无损恢复。"),
        );
        ui.horizontal(|ui| {
            if theme::primary_button(ui, "刷新列表", true).clicked() {
                self.request_trash_list();
            }
            if theme::danger_button(ui, "清理过期/超容记录", !self.trash_items.is_empty()).clicked()
            {
                self.confirm_cleanup_trash = true;
            }
            if !self.trash_items.is_empty() {
                let total_bytes: u64 = self.trash_items.iter().map(|i| i.size_bytes).sum();
                ui.label(
                    RichText::new(format!(
                        "共 {} 项 · 总计 {}",
                        self.trash_items.len(),
                        theme::format_bytes(total_bytes)
                    ))
                    .small()
                    .color(theme::TEXT_SECONDARY),
                );
            }
        });
        ui.add_space(10.0);

        // 在 ScrollArea 外层按真实视口宽度计算路径最大字符数
        let path_chars = ((ui.available_width() - 420.0) / 7.5).clamp(24.0, 72.0) as usize;
        egui::ScrollArea::both().show(ui, |ui| {
            if self.trash_items.is_empty() {
                theme::card(ui, |ui| {
                    ui.label(RichText::new("回收站当前为空").strong());
                    ui.label(
                        RichText::new("当 AI 调用 fs_delete 或补丁删除文件时，备份记录会出现在这里。")
                            .small()
                            .color(theme::TEXT_SECONDARY),
                    );
                });
                return;
            }

            theme::card(ui, |ui| {
                egui::Grid::new("trash_table")
                    .striped(true)
                    .spacing([14.0, 8.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("类型").strong().color(theme::TEXT_SECONDARY));
                        ui.label(RichText::new("原路径").strong().color(theme::TEXT_SECONDARY));
                        ui.label(RichText::new("大小").strong().color(theme::TEXT_SECONDARY));
                        ui.label(RichText::new("删除时间（本地）").strong().color(theme::TEXT_SECONDARY));
                        ui.label(RichText::new("操作").strong().color(theme::TEXT_SECONDARY));
                        ui.end_row();

                        for item in self.trash_items.clone() {
                            let kind = if item.is_dir { "目录" } else { "文件" };
                            ui.label(RichText::new(kind).small().color(theme::TEXT_MUTED));

                            let orig = item.original_path.display().to_string();
                            theme::truncated_path_label(ui, &orig, path_chars);

                            ui.label(theme::format_bytes(item.size_bytes))
                                .on_hover_text(format!("{} 字节 · ID: {}", item.size_bytes, item.trash_id));

                            let local_time = item
                                .deleted_at
                                .with_timezone(&chrono::Local)
                                .format("%Y-%m-%d %H:%M:%S")
                                .to_string();
                            ui.label(RichText::new(local_time).small().color(theme::TEXT_SECONDARY));

                            if theme::secondary_button(ui, "恢复", true).clicked() {
                                let id = item.trash_id.clone();
                                let rt = self.runtime.clone();
                                let tx = self.ev_tx.clone();
                                let ectx = self.egui_ctx.clone();
                                self.rt_handle.spawn(async move {
                                    let ev = match app_service::restore_trash(&rt, id).await {
                                        Ok(p) => UiEvent::Toast(format!("已恢复到: {p}"), true),
                                        Err(e) => UiEvent::Toast(e, false),
                                    };
                                    let _ = tx.send(ev);
                                    let list = app_service::list_trash(&rt).await;
                                    let _ = tx.send(UiEvent::TrashList(list));
                                    ectx.request_repaint();
                                });
                            }
                            ui.end_row();
                        }
                    });
            });
        });
    }

    // ---- Tab 5: 客户端接入 ----
    fn render_connect_tab(&mut self, ui: &mut egui::Ui) {
        let Some(snap) = self.snapshot.clone() else {
            ui.spinner();
            return;
        };
        let real_key = snap.config.server.api_key.clone();
        let preview_key = if self.show_key_in_snippets {
            real_key.clone()
        } else {
            mask_api_key(&real_key)
        };
        let slug = snap.config.server.server_slug();
        let url = self.conn_url.trim().to_string();
        let oauth_mcp_url = snap.config.oauth.resource_url();

        egui::ScrollArea::vertical().show(ui, |ui| {
            // 1. Gemini 关联应用 / OAuth 2.1 专属卡片
            theme::card(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Gemini 关联应用 / 标准 OAuth 2.1 接入")
                            .strong()
                            .size(15.0),
                    );
                    if oauth_mcp_url.is_some() {
                        theme::status_pill(ui, "OAuth 已启用", theme::SUCCESS);
                    } else {
                        theme::status_pill(ui, "OAuth 未启用", theme::WARNING);
                    }
                });
                ui.label(
                    RichText::new(
                        "隧道开启时自动维护；若使用自有反向代理，可手动填写 https://你的域名（不带 /mcp），留空则关闭 OAuth。",
                    )
                    .small()
                    .color(theme::TEXT_SECONDARY),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - 132.0).clamp(180.0, 420.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.oauth_url_input)
                            .hint_text("https://mcp.example.com")
                            .desired_width(w),
                    );
                    if theme::primary_button(ui, "保存 OAuth 地址", true).clicked() {
                        let raw = self.oauth_url_input.clone();
                        let cfg_lock = self.runtime.config.clone();
                        let cfg_path = self.runtime.config_path.clone();
                        let tx = self.ev_tx.clone();
                        let ectx = self.egui_ctx.clone();
                        self.rt_handle.spawn(async move {
                            let ev =
                                match app_service::apply_public_url(&cfg_lock, &cfg_path, &raw)
                                    .await
                                {
                                    Ok(_) => UiEvent::Toast("OAuth 对外地址已更新并热生效".to_string(), true),
                                    Err(e) => UiEvent::Toast(e, false),
                                };
                            let _ = tx.send(ev);
                            ectx.request_repaint();
                        });
                    }
                });

                if let Some(mcp_url) = oauth_mcp_url {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("在 Gemini 关联应用中填入以下服务器地址，授权方式选 OAuth：")
                            .small()
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.horizontal(|ui| {
                        let w = (ui.available_width() - 120.0).clamp(180.0, 460.0);
                        theme::selectable_readonly_line(ui, &mcp_url, w);
                        if theme::secondary_button(ui, "复制 OAuth 地址", true).clicked()
                            && crate::tray::copy_to_clipboard(&mcp_url)
                        {
                            self.show_toast("已复制 OAuth 接入地址", true);
                        }
                    });
                }
            });

            ui.add_space(12.0);

            // 2. Bearer API Key 鉴权密钥卡（归属于客户端接入与鉴权闭环）
            theme::card(ui, |ui| {
                theme::section_title(
                    ui,
                    "Bearer API Key（静态鉴权与 OAuth 授权确认密钥）",
                    Some("用于静态 Bearer 鉴权以及 OAuth 授权页身份确认；重置后立即生效。"),
                );
                let shown = if self.show_api_key {
                    real_key.clone()
                } else {
                    mask_api_key(&real_key)
                };
                let key_w = (ui.available_width() - 250.0).clamp(160.0, 440.0);
                ui.horizontal_wrapped(|ui| {
                    theme::selectable_readonly_line(ui, &shown, key_w);
                    if theme::secondary_button(
                        ui,
                        if self.show_api_key { "隐藏" } else { "显示" },
                        true,
                    )
                    .clicked()
                    {
                        self.show_api_key = !self.show_api_key;
                    }
                    if theme::secondary_button(ui, "复制密钥", true).clicked()
                        && crate::tray::copy_to_clipboard(&real_key)
                    {
                        self.show_toast("已复制 API Key", true);
                    }
                    if theme::danger_button(ui, "重置密钥", true).clicked() {
                        self.confirm_reset_key_modal = true;
                    }
                });
            });

            ui.add_space(12.0);

            // 3. 配置文件代码生成器（默认脱敏预览，复制自动填真实密钥）
            theme::card(ui, |ui| {
                theme::section_title(
                    ui,
                    "客户端 JSON 接入配置",
                    Some("预览默认隐藏真实 API Key 防截屏泄露；点击「复制配置」时自动填入真实密钥。"),
                );

                ui.horizontal_wrapped(|ui| {
                    ui.label("远程地址：");
                    let w = (ui.available_width() - 280.0).clamp(200.0, 420.0);
                    ui.add(egui::TextEdit::singleline(&mut self.conn_url).desired_width(w));
                    ui.checkbox(&mut self.show_key_in_snippets, "预览显示明文密钥");
                });

                ui.add_space(10.0);
                let make_gemini = |k: &str| {
                    serde_json::to_string_pretty(&serde_json::json!({
                        "mcpServers": {
                            &slug: {
                                "httpUrl": &url,
                                "headers": { "Authorization": format!("Bearer {k}") }
                            }
                        }
                    }))
                    .unwrap_or_default()
                };
                ui.horizontal(|ui| {
                    ui.strong("Gemini CLI（~/.gemini/settings.json）");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::secondary_button(ui, "复制配置（含真实密钥）", true).clicked()
                            && crate::tray::copy_to_clipboard(&make_gemini(&real_key))
                        {
                            self.show_toast("已复制 Gemini CLI 配置", true);
                        }
                    });
                });
                theme::selectable_readonly_code(ui, &make_gemini(&preview_key), 6);

                ui.add_space(10.0);
                let make_agy = |k: &str| {
                    serde_json::to_string_pretty(&serde_json::json!({
                        "mcpServers": {
                            &slug: {
                                "serverUrl": &url,
                                "headers": { "Authorization": format!("Bearer {k}") }
                            }
                        }
                    }))
                    .unwrap_or_default()
                };
                ui.horizontal(|ui| {
                    ui.strong("Antigravity CLI / agy（~/.gemini/config/mcp_config.json）");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::secondary_button(ui, "复制配置（含真实密钥）", true).clicked()
                            && crate::tray::copy_to_clipboard(&make_agy(&real_key))
                        {
                            self.show_toast("已复制 agy 配置", true);
                        }
                    });
                });
                theme::selectable_readonly_code(ui, &make_agy(&preview_key), 6);

                ui.add_space(10.0);
                let exe_path = std::env::current_exe()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| "nexus-mcp".to_string());
                let stdio_snip = serde_json::to_string_pretty(&serde_json::json!({
                    "mcpServers": {
                        &slug: {
                            "command": exe_path,
                            "args": ["stdio"]
                        }
                    }
                }))
                .unwrap_or_default();
                ui.horizontal(|ui| {
                    ui.strong("本地零端口 stdio 模式（Claude Desktop / Cursor）");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::secondary_button(ui, "复制 stdio 配置", true).clicked()
                            && crate::tray::copy_to_clipboard(&stdio_snip)
                        {
                            self.show_toast("已复制 stdio 配置", true);
                        }
                    });
                });
                theme::selectable_readonly_code(ui, &stdio_snip, 6);
            });
        });
    }

    // ---- Tab 6: 系统设置 ----
    fn render_settings_tab(&mut self, ui: &mut egui::Ui) {
        let Some(snap) = self.snapshot.clone() else {
            ui.spinner();
            return;
        };

        egui::ScrollArea::vertical().show(ui, |ui| {
            // 1. 本机实例身份卡（自带独立保存按钮）
            theme::card(ui, |ui| {
                theme::section_title(
                    ui,
                    "本机 MCP 实例名称",
                    Some("多台电脑同时接入同一智能体时，给每台电脑起不同名称即可分别 @ 调用，并自动隔离 Cloudflare 隧道名。"),
                );
                let field_w = (ui.available_width() - 290.0).clamp(180.0, 320.0);
                let name_dirty = self.server_name_input.trim() != snap.config.server.name.trim();
                ui.horizontal_wrapped(|ui| {
                    ui.label("本机名称：");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.server_name_input)
                            .hint_text("留空默认 NexusMCP，如：书房台式机 / 公司MacBook")
                            .desired_width(field_w),
                    );
                    let preview_slug = {
                        let mut tmp = snap.config.server.clone();
                        tmp.name = self.server_name_input.clone();
                        tmp.server_slug()
                    };
                    theme::status_pill(ui, &format!("标识: {preview_slug}"), theme::ACCENT_TEXT);
                    if theme::primary_button(ui, "保存名称", name_dirty).clicked() {
                        let new_name = self.server_name_input.clone();
                        let rt = self.runtime.clone();
                        let tx = self.ev_tx.clone();
                        let ectx = self.egui_ctx.clone();
                        self.rt_handle.spawn(async move {
                            let ev = match app_service::save_server_name(&rt, new_name).await {
                                Ok(d) => UiEvent::Toast(format!("本机 MCP 名称已更新为「{d}」"), true),
                                Err(e) => UiEvent::Toast(e, false),
                            };
                            let _ = tx.send(ev);
                            ectx.request_repaint();
                        });
                    }
                });
            });

            ui.add_space(12.0);

            // 2. 启动与运行行为卡（勾选即刻热生效）
            theme::card(ui, |ui| {
                theme::section_title(
                    ui,
                    "启动与托盘行为",
                    Some("所有开关勾选后立即保存生效；关闭窗口默认最小化到系统托盘保持后台服务在线。"),
                );
                if ui
                    .checkbox(&mut self.app_autostart, "登录系统后自动启动 NexusMCP")
                    .changed()
                {
                    let enabled = self.app_autostart;
                    let rt = self.runtime.clone();
                    let tx = self.ev_tx.clone();
                    let ectx = self.egui_ctx.clone();
                    self.rt_handle.spawn(async move {
                        let ev = match app_service::set_autostart(&rt, enabled).await {
                            Ok(()) => UiEvent::Toast(
                                if enabled {
                                    "已开启登录自动启动".to_string()
                                } else {
                                    "已关闭登录自动启动".to_string()
                                },
                                true,
                            ),
                            Err(e) => UiEvent::Toast(e, false),
                        };
                        let _ = tx.send(ev);
                        ectx.request_repaint();
                    });
                }
                if let Some(cmd) = &snap.autostart_cmd {
                    ui.label(
                        RichText::new(format!("系统自启命令：{cmd}"))
                            .small()
                            .color(theme::TEXT_MUTED),
                    );
                }

                ui.add_space(6.0);
                if ui
                    .checkbox(&mut self.tunnel_enabled, "启动应用时自动开启 Cloudflare 隧道")
                    .changed()
                {
                    let enabled = self.tunnel_enabled;
                    let rt = self.runtime.clone();
                    let tx = self.ev_tx.clone();
                    let ectx = self.egui_ctx.clone();
                    self.rt_handle.spawn(async move {
                        let ev = match app_service::set_tunnel_autostart(&rt, enabled).await {
                            Ok(()) => UiEvent::Toast(
                                if enabled {
                                    "已开启：下次启动应用将自动拉起隧道".to_string()
                                } else {
                                    "已关闭：启动应用时不自动拉起隧道".to_string()
                                },
                                true,
                            ),
                            Err(e) => UiEvent::Toast(e, false),
                        };
                        let _ = tx.send(ev);
                        ectx.request_repaint();
                    });
                }
            });

            ui.add_space(12.0);

            // 3. 版本与更新卡
            theme::card(ui, |ui| {
                theme::section_title(
                    ui,
                    "版本与更新",
                    Some("自动检测 GitHub Releases 官方发布版本，支持 Windows / macOS / Linux。"),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("当前版本：v{}", updater::current_version()))
                            .strong()
                            .color(theme::TEXT_PRIMARY),
                    );
                    if let Some(info) = &self.update_info {
                        if info.has_update {
                            theme::status_pill(
                                ui,
                                &format!("发现新版本 {}", info.tag_name),
                                theme::SUCCESS,
                            );
                        } else {
                            theme::status_pill(ui, "已是最新版本", theme::TEXT_SECONDARY);
                        }
                    }
                });
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if self.update_checking {
                        ui.spinner();
                    }
                    if theme::primary_button(
                        ui,
                        if self.update_checking {
                            "正在检查更新..."
                        } else {
                            "检查新版本"
                        },
                        !self.update_checking,
                    )
                    .clicked()
                    {
                        self.request_update_check(true);
                    }
                    let release_url = self
                        .update_info
                        .as_ref()
                        .map(|i| i.html_url.clone())
                        .unwrap_or_else(|| updater::RELEASES_PAGE_URL.to_string());
                    if theme::secondary_button(ui, "打开 GitHub Releases ↗", true).clicked() {
                        if let Err(e) = open_url_in_browser(&release_url) {
                            self.show_toast(format!("打开浏览器失败: {e}"), false);
                        }
                    }
                });
            });

            ui.add_space(12.0);

            // 4. 本地配置与路径信息卡
            theme::card(ui, |ui| {
                theme::section_title(
                    ui,
                    "本地配置与运行信息",
                    Some("便于排查问题、备份 config.toml 或手动迁移配置。"),
                );
                let cfg_path = self.runtime.config_path.display().to_string();
                let exe_path = std::env::current_exe()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| "nexus-mcp".to_string());
                let w = (ui.available_width() - 120.0).max(180.0);
                egui::Grid::new("settings_paths_grid")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("配置文件：");
                        theme::selectable_readonly_line(ui, &cfg_path, w);
                        ui.end_row();

                        ui.label("程序路径：");
                        theme::selectable_readonly_line(ui, &exe_path, w);
                        ui.end_row();

                        ui.label("MCP 监听：");
                        theme::selectable_readonly_line(ui, &snap.config.server.bind, w.min(260.0));
                        ui.end_row();
                    });
            });
        });
    }

    // ---- 全部居中带遮罩模态弹窗（均支持 Esc 快捷关闭） ----
    fn render_modals(&mut self, ctx: &egui::Context) {
        let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));

        // 0. 最高优先级：逐次人工弹窗授权模式下的命令审批弹窗
        let pending_approvals = self.runtime.exec_plugin.pending_approvals();
        if let Some(req) = pending_approvals.first() {
            let total = pending_approvals.len();
            let title = if total > 1 {
                format!("命令执行授权请求（待审批 1 / {total}）")
            } else {
                "命令执行授权请求".to_string()
            };
            let req_id = req.id;
            let waited_secs = req.created_at.elapsed().as_secs();
            let mut decision: Option<bool> = if esc { Some(false) } else { None };
            theme::modal_window(ctx, "modal_cmd_approval", &title, 580.0, |ui| {
                ui.horizontal_wrapped(|ui| {
                    theme::status_pill(ui, &req.kind, theme::ACCENT_TEXT);
                    theme::status_pill(ui, &format!("Shell: {}", req.shell), theme::TEXT_SECONDARY);
                    ui.label(
                        RichText::new(format!("已等待 {waited_secs} 秒"))
                            .small()
                            .color(theme::TEXT_MUTED),
                    );
                });
                ui.add_space(8.0);
                ui.label(RichText::new("工作目录：").small().color(theme::TEXT_SECONDARY));
                theme::selectable_readonly_line(ui, &req.cwd, ui.available_width());
                ui.add_space(6.0);
                ui.label(RichText::new("待执行命令：").small().color(theme::TEXT_SECONDARY));
                theme::selectable_readonly_code(ui, &req.command, 4);
                if !req.env_keys.is_empty() {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!("附加环境变量键：{}", req.env_keys.join(", ")))
                            .small()
                            .color(theme::WARNING),
                    );
                }
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if theme::primary_button(ui, "允许执行", true).clicked() {
                        decision = Some(true);
                    }
                    if theme::danger_button(ui, "拒绝 (Esc)", true).clicked() {
                        decision = Some(false);
                    }
                });
            });
            if let Some(allow) = decision {
                self.runtime.exec_plugin.resolve_approval(req_id, allow);
                self.show_toast(
                    if allow {
                        "已授权执行该命令"
                    } else {
                        "已拒绝执行该命令"
                    },
                    allow,
                );
            }
            // 有待审批命令时保持高频刷新等待时长并优先响应审批，不叠加其他弹窗
            ctx.request_repaint_after(Duration::from_millis(500));
            return;
        }

        // 1. 新增 / 编辑外部 MCP（提交前同步预校验，失败绝不关窗丢数据）
        if self.ext_editor.open {
            let title = if self.ext_editor.is_new {
                "新增外部 MCP"
            } else {
                "编辑外部 MCP"
            };
            let mut close_now = esc;
            theme::modal_window(ctx, "modal_ext_editor", title, 560.0, |ui| {
                let field_w = (ui.available_width() - 180.0).clamp(180.0, 340.0);
                egui::Grid::new("ext_editor_grid")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("插件 ID（命名空间前缀）：");
                        ui.add_enabled(
                            self.ext_editor.is_new,
                            egui::TextEdit::singleline(&mut self.ext_editor.id)
                                .hint_text("如 github / notion / postgres")
                                .desired_width(field_w),
                        );
                        ui.end_row();

                        ui.label("传输协议：");
                        ui.horizontal(|ui| {
                            ui.radio_value(
                                &mut self.ext_editor.transport,
                                ExternalMcpTransport::Stdio,
                                "stdio（本地子进程）",
                            );
                            ui.radio_value(
                                &mut self.ext_editor.transport,
                                ExternalMcpTransport::Http,
                                "Streamable HTTP",
                            );
                        });
                        ui.end_row();

                        if self.ext_editor.transport == ExternalMcpTransport::Stdio {
                            ui.label("启动命令 (command)：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.ext_editor.command)
                                    .hint_text("npx / uvx / python / node")
                                    .desired_width(field_w),
                            );
                            ui.end_row();

                            ui.label("参数 (每行一个)：");
                            ui.add(
                                egui::TextEdit::multiline(&mut self.ext_editor.args_text)
                                    .font(egui::TextStyle::Monospace)
                                    .desired_rows(3)
                                    .desired_width(field_w),
                            );
                            ui.end_row();

                            ui.label("环境变量 (KEY=VALUE)：");
                            ui.add(
                                egui::TextEdit::multiline(&mut self.ext_editor.env_text)
                                    .font(egui::TextStyle::Monospace)
                                    .desired_rows(3)
                                    .desired_width(field_w),
                            );
                            ui.end_row();

                            ui.label("工作目录 (可选)：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.ext_editor.cwd)
                                    .desired_width(field_w),
                            );
                            ui.end_row();
                        } else {
                            ui.label("HTTP 端点 URL：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.ext_editor.url)
                                    .hint_text("http://127.0.0.1:9000/mcp")
                                    .desired_width(field_w),
                            );
                            ui.end_row();

                            ui.label("请求头 (Key=Value)：");
                            ui.add(
                                egui::TextEdit::multiline(&mut self.ext_editor.headers_text)
                                    .font(egui::TextStyle::Monospace)
                                    .desired_rows(3)
                                    .desired_width(field_w),
                            );
                            ui.end_row();
                        }

                        ui.label("超时时间（秒）：");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.ext_editor.timeout_secs)
                                .desired_width(90.0),
                        );
                        ui.end_row();
                    });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.ext_editor.enabled, "立即启用");
                    if self.ext_editor.transport == ExternalMcpTransport::Stdio {
                        ui.checkbox(&mut self.ext_editor.auto_restart, "异常退出自动重拉");
                    }
                });

                if let Some(err) = &self.ext_editor.validation_error {
                    ui.add_space(6.0);
                    ui.colored_label(theme::DANGER, err);
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::primary_button(ui, "保存并连接", true).clicked() {
                        match validate_external_editor(&self.ext_editor) {
                            Ok((norm_id, cfg)) => {
                                let rt = self.runtime.clone();
                                let tx = self.ev_tx.clone();
                                let ectx = self.egui_ctx.clone();
                                self.rt_handle.spawn(async move {
                                    let ev = match app_service::upsert_external_mcp(
                                        &rt, &norm_id, cfg,
                                    )
                                    .await
                                    {
                                        Ok(n) => UiEvent::Toast(
                                            format!("外部 MCP '{n}' 已保存并同步"),
                                            true,
                                        ),
                                        Err(e) => UiEvent::Toast(e, false),
                                    };
                                    let _ = tx.send(ev);
                                    ectx.request_repaint();
                                });
                                close_now = true;
                            }
                            Err(msg) => {
                                self.ext_editor.validation_error = Some(msg);
                            }
                        }
                    }
                    if theme::secondary_button(ui, "取消", true).clicked() {
                        close_now = true;
                    }
                });
            });
            if close_now {
                self.ext_editor.open = false;
            }
        }

        // 2. 一键导入 mcpServers JSON（先同步校验，出错保留文本原位提示）
        if self.import_json_open {
            let mut close_now = esc;
            theme::modal_window(ctx, "modal_import_json", "一键导入 mcpServers JSON", 560.0, |ui| {
                ui.label("直接粘贴 Claude Desktop / Cursor / Gemini CLI 格式的 mcpServers JSON：");
                ui.add_space(4.0);
                ui.add(
                    egui::TextEdit::multiline(&mut self.import_json_text)
                        .font(egui::TextStyle::Monospace)
                        .desired_rows(11)
                        .desired_width(f32::INFINITY)
                        .hint_text(
                            "{\n  \"mcpServers\": {\n    \"github\": {\n      \"command\": \"npx\",\n      \"args\": [\"-y\", \"@modelcontextprotocol/server-github\"]\n    }\n  }\n}",
                        ),
                );
                if let Some(err) = &self.import_json_error {
                    ui.add_space(6.0);
                    ui.colored_label(theme::DANGER, format!("校验失败：{err}"));
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::primary_button(ui, "解析并导入", true).clicked() {
                        match parse_mcp_servers_json(&self.import_json_text) {
                            Ok(_) => {
                                let raw = self.import_json_text.clone();
                                let rt = self.runtime.clone();
                                let tx = self.ev_tx.clone();
                                let ectx = self.egui_ctx.clone();
                                self.rt_handle.spawn(async move {
                                    let ev = match app_service::import_external_mcps_json(&rt, &raw)
                                        .await
                                    {
                                        Ok(n) => UiEvent::Toast(
                                            format!("已成功导入并同步 {n} 个外部 MCP"),
                                            true,
                                        ),
                                        Err(e) => UiEvent::Toast(e, false),
                                    };
                                    let _ = tx.send(ev);
                                    ectx.request_repaint();
                                });
                                self.import_json_text.clear();
                                self.import_json_error = None;
                                close_now = true;
                            }
                            Err(e) => {
                                self.import_json_error = Some(format!("{e:#}"));
                            }
                        }
                    }
                    if theme::secondary_button(ui, "取消", true).clicked() {
                        close_now = true;
                    }
                });
            });
            if close_now {
                self.import_json_open = false;
            }
        }

        // 3. 删除外部 MCP 二次确认
        if let Some(target_id) = self.confirm_delete_ext.clone() {
            let mut close_now = esc;
            theme::modal_window(ctx, "modal_del_ext", "确认删除外部 MCP", 420.0, |ui| {
                ui.label(format!(
                    "确定删除外部 MCP「{target_id}」吗？其环境变量与配置将被移除，正在运行的子进程会立即终止。"
                ));
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if theme::danger_button(ui, "确认删除", true).clicked() {
                        let id = target_id.clone();
                        let rt = self.runtime.clone();
                        let tx = self.ev_tx.clone();
                        let ectx = self.egui_ctx.clone();
                        self.rt_handle.spawn(async move {
                            let ev = match app_service::delete_external_mcp(&rt, &id).await {
                                Ok(()) => UiEvent::Toast(format!("已删除外部 MCP: {id}"), true),
                                Err(e) => UiEvent::Toast(e, false),
                            };
                            let _ = tx.send(ev);
                            ectx.request_repaint();
                        });
                        close_now = true;
                    }
                    if theme::secondary_button(ui, "取消", true).clicked() {
                        close_now = true;
                    }
                });
            });
            if close_now {
                self.confirm_delete_ext = None;
            }
        }

        // 4. 开启本地命令执行风险确认
        if self.confirm_exec_modal {
            let mut close_now = esc;
            if esc {
                self.exec_enabled = self.prev_exec_enabled;
                self.exec_mode = self.prev_exec_mode;
            }
            theme::modal_window(ctx, "modal_confirm_exec", "确认开启本地命令执行", 460.0, |ui| {
                let has_wl = self
                    .exec_programs_text
                    .lines()
                    .any(|l| !l.trim().is_empty());
                if self.exec_mode == ExecMode::Unrestricted {
                    ui.colored_label(
                        theme::WARNING,
                        "已选择「完全放行」模式：开启后任何通过鉴权的 MCP 客户端均可直接执行任意本地命令，不受白名单与内置高危黑名单限制！建议仅在个人可信环境下开启。",
                    );
                } else if has_wl {
                    ui.label("已配置程序白名单：将采用无 shell 直启模式并禁止自定义环境变量。");
                } else {
                    ui.colored_label(
                        theme::WARNING,
                        "未配置程序白名单：开启后任何通过鉴权的 MCP 客户端都能以当前系统账号在本机执行常规命令（经隧道可从公网触发）！如需逐条确认，可选择「逐次人工弹窗授权」模式。",
                    );
                }
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if theme::danger_button(ui, "确认开启并保存", true).clicked() {
                        close_now = true;
                        self.commit_save_security();
                    }
                    if theme::secondary_button(ui, "取消", true).clicked() {
                        self.exec_enabled = self.prev_exec_enabled;
                        self.exec_mode = self.prev_exec_mode;
                        close_now = true;
                    }
                });
            });
            if close_now {
                self.confirm_exec_modal = false;
            }
        }

        // 5. 重置 API Key 确认
        if self.confirm_reset_key_modal {
            let mut close_now = esc;
            theme::modal_window(ctx, "modal_reset_key", "确认重置 API Key", 420.0, |ui| {
                ui.label("重置后所有使用静态 API Key 接入的客户端需要同步更新（OAuth 关联不受影响）。确定继续？");
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if theme::danger_button(ui, "确定重置", true).clicked() {
                        let rt = self.runtime.clone();
                        let tx = self.ev_tx.clone();
                        let ectx = self.egui_ctx.clone();
                        self.rt_handle.spawn(async move {
                            let ev = match app_service::reset_api_key(&rt).await {
                                Ok(k) => UiEvent::ApiKeyReset(k),
                                Err(e) => UiEvent::Toast(e, false),
                            };
                            let _ = tx.send(ev);
                            ectx.request_repaint();
                        });
                        close_now = true;
                    }
                    if theme::secondary_button(ui, "取消", true).clicked() {
                        close_now = true;
                    }
                });
            });
            if close_now {
                self.confirm_reset_key_modal = false;
            }
        }

        // 6. 清理回收站确认
        if self.confirm_cleanup_trash {
            let mut close_now = esc;
            theme::modal_window(ctx, "modal_cleanup_trash", "确认清理回收站", 420.0, |ui| {
                ui.label("将永久删除超过保留天数或容量配额的旧备份记录（未过期的记录不受影响）。继续？");
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if theme::danger_button(ui, "立即清理", true).clicked() {
                        let rt = self.runtime.clone();
                        let tx = self.ev_tx.clone();
                        let ectx = self.egui_ctx.clone();
                        self.rt_handle.spawn(async move {
                            let ev = match app_service::cleanup_trash(&rt).await {
                                Ok(n) => UiEvent::Toast(format!("已清理 {n} 条过期/超容记录"), true),
                                Err(e) => UiEvent::Toast(e, false),
                            };
                            let _ = tx.send(ev);
                            let list = app_service::list_trash(&rt).await;
                            let _ = tx.send(UiEvent::TrashList(list));
                            ectx.request_repaint();
                        });
                        close_now = true;
                    }
                    if theme::secondary_button(ui, "取消", true).clicked() {
                        close_now = true;
                    }
                });
            });
            if close_now {
                self.confirm_cleanup_trash = false;
            }
        }
    }
}

impl eframe::App for NexusGuiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_exit.load(Ordering::SeqCst)
            && self.tray.is_some()
        {
            self.window_visible = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        self.handle_tray_actions(ctx);
        self.drain_ui_events();

        // 窗口隐藏到系统托盘时不主动排期定时重绘（零 GPU/CPU 空转），由托盘事件泵按需唤醒
        if self.window_visible {
            let busy = self.one_click_busy
                || self.cf_busy
                || self
                    .snapshot
                    .as_ref()
                    .map(|s| s.download.running || (s.tunnel_status.running && !s.tunnel_status.ready))
                    .unwrap_or(false);
            let poll_interval = if busy {
                Duration::from_millis(600)
            } else {
                Duration::from_secs(2)
            };
            if self.last_poll.elapsed() >= poll_interval {
                self.request_snapshot();
            }
            ctx.request_repaint_after(if busy {
                Duration::from_millis(250)
            } else {
                Duration::from_secs(2)
            });
        }

        self.render_sidebar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(theme::BG_BASE)
                    .inner_margin(egui::Margin::same(18)),
            )
            .show(ctx, |ui| {
                // 检测到新 GitHub Release 时在顶部展示不侵入的新版本横幅
                if let Some(info) = self
                    .update_info
                    .as_ref()
                    .filter(|i| i.has_update && !self.update_dismissed)
                    .cloned()
                {
                    egui::Frame::NONE
                        .fill(theme::ACCENT_SOFT)
                        .stroke(egui::Stroke::new(1.0_f32, theme::ACCENT_TEXT))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "发现新版本 {}（当前 v{}）",
                                        info.tag_name,
                                        updater::current_version()
                                    ))
                                    .strong()
                                    .color(Color32::WHITE),
                                );
                                if !info.published_date.is_empty() {
                                    ui.label(
                                        RichText::new(format!("· {}", info.published_date))
                                            .small()
                                            .color(Color32::from_rgb(214, 232, 255)),
                                    );
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if theme::secondary_button(ui, "稍后提醒", true).clicked() {
                                            self.update_dismissed = true;
                                        }
                                        if theme::primary_button(ui, "前往下载 ↗", true).clicked() {
                                            if let Err(e) = open_url_in_browser(&info.html_url) {
                                                self.show_toast(
                                                    format!("打开下载页失败: {e}"),
                                                    false,
                                                );
                                            }
                                        }
                                    },
                                );
                            });
                            if !info.summary.is_empty() {
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new(&info.summary)
                                        .small()
                                        .color(Color32::from_rgb(214, 232, 255)),
                                );
                            }
                        });
                    ui.add_space(10.0);
                }

                match self.tab {
                    Tab::Tunnel => self.render_tunnel_tab(ui),
                    Tab::ExternalMcp => self.render_external_mcp_tab(ui),
                    Tab::Workspace => self.render_workspace_tab(ui),
                    Tab::Connect => self.render_connect_tab(ui),
                    Tab::Trash => self.render_trash_tab(ui),
                    Tab::Settings => self.render_settings_tab(ui),
                }
            });

        self.render_modals(ctx);

        // 右下角悬浮 Toast（不占布局流，页面零跳动）
        if let Some((msg, ok, until)) = self.toast.clone() {
            if Instant::now() < until {
                theme::floating_toast(ctx, &msg, ok);
                ctx.request_repaint_after(Duration::from_millis(400));
            } else {
                self.toast = None;
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.runtime.exec_plugin.reject_all_approvals();
        self.cancel.cancel();
    }
}

fn open_url_in_browser(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err("仅支持打开 http/https 链接".to_string());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    #[allow(unreachable_code)]
    Err("当前平台暂不支持自动打开浏览器".to_string())
}

fn load_brand_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    let img = image::load_from_memory(crate::tray::APP_ICON_PNG)
        .ok()?
        .into_rgba8();
    let (w, h) = img.dimensions();
    let color_img = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &img);
    Some(ctx.load_texture(
        "nexus_brand_icon",
        color_img,
        egui::TextureOptions::LINEAR,
    ))
}

fn validate_external_editor(
    ed: &ExternalEditorState,
) -> Result<(String, ExternalMcpServerConfig), String> {
    let id = normalize_external_mcp_id(&ed.id).map_err(|e| format!("{e:#}"))?;
    let command = (!ed.command.trim().is_empty()).then(|| ed.command.trim().to_string());
    let url = (!ed.url.trim().is_empty()).then(|| ed.url.trim().to_string());

    match ed.transport {
        ExternalMcpTransport::Stdio => {
            if command.is_none() {
                return Err("stdio 模式必须填写启动命令 (command)，例如 npx 或 python".to_string());
            }
        }
        ExternalMcpTransport::Http => {
            let Some(u) = &url else {
                return Err("HTTP 模式必须填写端点 URL".to_string());
            };
            if !u.starts_with("http://") && !u.starts_with("https://") {
                return Err("HTTP 端点 URL 必须以 http:// 或 https:// 开头".to_string());
            }
        }
    }

    let timeout_secs: u64 = ed
        .timeout_secs
        .trim()
        .parse()
        .map_err(|_| "超时时间必须是正整数（5–300 秒）".to_string())?;
    let cfg = ExternalMcpServerConfig {
        enabled: ed.enabled,
        transport: ed.transport,
        command,
        args: ed
            .args_text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        env: lines_to_map(&ed.env_text),
        cwd: (!ed.cwd.trim().is_empty()).then(|| PathBuf::from(ed.cwd.trim())),
        url,
        headers: lines_to_map(&ed.headers_text),
        timeout_secs: timeout_secs.clamp(5, 300),
        auto_restart: ed.auto_restart,
        disabled_tools: ed.disabled_tools.clone(),
    };
    Ok((id, cfg))
}

fn mask_api_key(key: &str) -> String {
    let tail: String = key
        .chars()
        .rev()
        .take(4)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    if tail.is_empty() {
        "••••••••".to_string()
    } else {
        format!("••••••••••••••••{tail}")
    }
}

fn map_to_lines(map: &BTreeMap<String, String>) -> String {
    map.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn lines_to_map(raw: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            let key = k.trim();
            if !key.is_empty() {
                out.insert(key.to_string(), v.trim().to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_theme_locks_dark_visuals_for_both_system_themes() {
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx);
        assert_eq!(ctx.theme(), egui::Theme::Dark);
        for t in [egui::Theme::Dark, egui::Theme::Light] {
            let st = ctx.style_of(t);
            assert!(st.visuals.dark_mode);
            assert_eq!(st.visuals.extreme_bg_color, theme::BG_INPUT);
            assert_eq!(st.visuals.window_fill, theme::BG_MODAL);
            assert_eq!(st.visuals.override_text_color, Some(theme::TEXT_PRIMARY));
            assert_ne!(st.visuals.extreme_bg_color, egui::Color32::WHITE);
        }
    }

    #[test]
    fn format_bytes_and_mask_key_work() {
        assert_eq!(theme::format_bytes(512), "512 B");
        assert_eq!(theme::format_bytes(2048), "2.0 KB");
        assert_eq!(theme::format_bytes(3 * 1024 * 1024), "3.00 MB");
        assert_eq!(mask_api_key("abcdef1234"), "••••••••••••••••1234");
    }

    #[test]
    fn validate_external_editor_catches_invalid_inputs_before_closing() {
        let mut ed = ExternalEditorState::default();
        assert!(validate_external_editor(&ed).is_err());

        ed.id = "github".into();
        assert!(validate_external_editor(&ed).is_err());

        ed.command = "npx".into();
        let (id, cfg) = validate_external_editor(&ed).unwrap();
        assert_eq!(id, "github");
        assert_eq!(cfg.command.as_deref(), Some("npx"));

        ed.transport = ExternalMcpTransport::Http;
        ed.url = "not-a-url".into();
        assert!(validate_external_editor(&ed).is_err());
        ed.url = "http://127.0.0.1:9000/mcp".into();
        assert!(validate_external_editor(&ed).is_ok());
    }
}
