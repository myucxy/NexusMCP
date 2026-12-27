//! 跨平台系统托盘（Windows / macOS / Linux）、剪贴板与致命错误弹窗。

use crate::mcp_http::SharedRuntime;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use tokio_util::sync::CancellationToken;
use tracing::warn;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

pub const TRAY_ICON_PNG: &[u8] = include_bytes!("../assets/tray_icon_32.png");
pub const APP_ICON_PNG: &[u8] = include_bytes!("../assets/icon_256.png");

#[derive(Debug, Clone)]
pub enum TrayAction {
    ShowWindow,
    Toast(String, bool),
}

/// 持有跨平台系统托盘图标句柄（Drop 时自动从系统托盘移除）
pub struct AppTray {
    tray: TrayIcon,
    id_show: MenuId,
    id_copy: MenuId,
    id_restart: MenuId,
    id_quit: MenuId,
}

impl AppTray {
    /// 创建跨平台系统托盘（需在 GUI 主线程创建）
    pub fn create() -> Result<Self, String> {
        let icon = load_tray_icon(TRAY_ICON_PNG)?;
        let menu = Menu::new();
        let item_show = MenuItem::new("打开 NexusMCP 控制台", true, None);
        let item_copy = MenuItem::new("复制 MCP 接入地址", true, None);
        let item_restart = MenuItem::new("重启 Cloudflare 隧道", true, None);
        let item_quit = MenuItem::new("退出 NexusMCP", true, None);

        let id_show = item_show.id().clone();
        let id_copy = item_copy.id().clone();
        let id_restart = item_restart.id().clone();
        let id_quit = item_quit.id().clone();

        let _ = menu.append(&item_show);
        let _ = menu.append(&item_copy);
        let _ = menu.append(&item_restart);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&item_quit);

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("NexusMCP（点击打开本地控制台）")
            .with_icon(icon)
            .build()
            .map_err(|e| format!("初始化系统托盘失败: {e}"))?;

        Ok(Self {
            tray,
            id_show,
            id_copy,
            id_restart,
            id_quit,
        })
    }

    /// 动态更新系统托盘悬停提示（如 `<实例名> · 隧道已连接`）
    pub fn set_tooltip(&self, tip: &str) {
        let _ = self.tray.set_tooltip(Some(tip));
    }

    /// 启动唯一托盘后台事件泵：
    /// - 唯一消费 `MenuEvent` / `TrayIconEvent`，杜绝主线程与后台线程双消费竞态；
    /// - 复制地址、重启隧道、退出均在后台就地执行，即使窗口隐藏（`Visible(false)`）也 100% 立即生效；
    /// - 退出时先置共享 `allow_exit = true` 再发送 `ViewportCommand::Close`，不会被隐藏逻辑拦截。
    pub fn spawn_event_pump(
        &self,
        egui_ctx: eframe::egui::Context,
        tx: mpsc::Sender<TrayAction>,
        allow_exit: Arc<AtomicBool>,
        runtime: SharedRuntime,
        rt_handle: tokio::runtime::Handle,
        cancel: CancellationToken,
    ) {
        let id_show = self.id_show.clone();
        let id_copy = self.id_copy.clone();
        let id_restart = self.id_restart.clone();
        let id_quit = self.id_quit.clone();

        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_millis(120));
            let mut woke = false;
            while let Ok(ev) = MenuEvent::receiver().try_recv() {
                if ev.id == id_show {
                    egui_ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(true));
                    egui_ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Minimized(false));
                    egui_ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Focus);
                    if tx.send(TrayAction::ShowWindow).is_err() {
                        return;
                    }
                    woke = true;
                } else if ev.id == id_copy {
                    let mcp_url = rt_handle.block_on(async {
                        if let Some(u) = runtime.tunnel.status().await.public_url {
                            return Some(format!("{}/mcp", u.trim_end_matches('/')));
                        }
                        runtime.config.read().await.oauth.resource_url()
                    });
                    let toast = match mcp_url {
                        Some(u) if copy_to_clipboard(&u) => {
                            TrayAction::Toast(format!("已复制 MCP 地址：{u}"), true)
                        }
                        Some(_) => TrayAction::Toast("写入剪贴板失败".to_string(), false),
                        None => TrayAction::Toast(
                            "隧道尚未分配地址，请先开启隧道或配置 OAuth 地址".to_string(),
                            false,
                        ),
                    };
                    let _ = tx.send(toast);
                    woke = true;
                } else if ev.id == id_restart {
                    let rt = runtime.clone();
                    rt_handle.spawn(async move {
                        rt.tunnel.restart().await;
                    });
                    let _ = tx.send(TrayAction::Toast("已发送重启隧道指令".to_string(), true));
                    woke = true;
                } else if ev.id == id_quit {
                    allow_exit.store(true, Ordering::SeqCst);
                    cancel.cancel();
                    // 先确保窗口可见再发 Close，保证 Windows/macOS 隐藏态也能立刻退出事件循环
                    egui_ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(true));
                    egui_ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Close);
                    egui_ctx.request_repaint();
                    return;
                }
            }
            while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                let clicked = matches!(
                    ev,
                    TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    } | TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                );
                if clicked {
                    egui_ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(true));
                    egui_ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Minimized(false));
                    egui_ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Focus);
                    if tx.send(TrayAction::ShowWindow).is_err() {
                        return;
                    }
                    woke = true;
                }
            }
            if woke {
                egui_ctx.request_repaint();
            }
        });
    }
}

fn load_tray_icon(png_bytes: &[u8]) -> Result<Icon, String> {
    let img = image::load_from_memory(png_bytes)
        .map_err(|e| format!("解析托盘图标 PNG 失败: {e}"))?
        .into_rgba8();
    let (w, h) = img.dimensions();
    Icon::from_rgba(img.into_raw(), w, h).map_err(|e| format!("构造托盘图标失败: {e}"))
}

/// 解码应用 256x256 图标供桌面窗口标题栏 / 任务栏使用
pub fn load_window_icon() -> Option<eframe::egui::IconData> {
    let img = image::load_from_memory(APP_ICON_PNG).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(eframe::egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

/// 跨平台写入系统剪贴板
pub fn copy_to_clipboard(text: &str) -> bool {
    match arboard::Clipboard::new() {
        Ok(mut cb) => cb.set_text(text.to_string()).is_ok(),
        Err(e) => {
            warn!("访问系统剪贴板失败: {e}");
            false
        }
    }
}

/// 跨平台轻提示弹窗（如检测到已有实例正在托盘运行）
pub fn show_info_dialog(title: &str, message: &str) {
    eprintln!("{title}: {message}");
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr::null_mut;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MessageBoxW, MB_ICONINFORMATION, MB_OK,
        };

        let to_wide = |s: &str| -> Vec<u16> { OsStr::new(s).encode_wide().chain(Some(0)).collect() };
        let w_title = to_wide(title);
        let w_msg = to_wide(message);
        unsafe {
            MessageBoxW(
                null_mut(),
                w_msg.as_ptr(),
                w_title.as_ptr(),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        let escaped_msg = message.replace('\\', "\\\\").replace('"', "\\\"");
        let escaped_title = title.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "display dialog \"{escaped_msg}\" with title \"{escaped_title}\" buttons {{\"OK\"}} with icon note"
        );
        let _ = std::process::Command::new("osascript")
            .args(["-e", &script])
            .status();
    }
    #[cfg(target_os = "linux")]
    {
        let ok = std::process::Command::new("zenity")
            .args(["--info", "--title", title, "--text", message])
            .status()
            .is_ok();
        if !ok {
            let _ = std::process::Command::new("kdialog")
                .args(["--title", title, "--msgbox", message])
                .status();
        }
    }
}

/// 跨平台致命错误弹窗（Windows 原生 MessageBoxW / macOS osascript / Linux zenity 或 kdialog）
pub fn show_error_dialog(title: &str, message: &str) {
    eprintln!("{title}: {message}");
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::ptr::null_mut;
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

        let to_wide = |s: &str| -> Vec<u16> { OsStr::new(s).encode_wide().chain(Some(0)).collect() };
        let w_title = to_wide(title);
        let w_msg = to_wide(message);
        unsafe {
            MessageBoxW(
                null_mut(),
                w_msg.as_ptr(),
                w_title.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        let escaped_msg = message.replace('\\', "\\\\").replace('"', "\\\"");
        let escaped_title = title.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "display dialog \"{escaped_msg}\" with title \"{escaped_title}\" buttons {{\"OK\"}} with icon stop"
        );
        let _ = std::process::Command::new("osascript")
            .args(["-e", &script])
            .status();
    }
    #[cfg(target_os = "linux")]
    {
        let ok = std::process::Command::new("zenity")
            .args(["--error", "--title", title, "--text", message])
            .status()
            .is_ok();
        if !ok {
            let _ = std::process::Command::new("kdialog")
                .args(["--title", title, "--error", message])
                .status();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn embedded_icons_decode_cleanly() {
        assert!(super::load_tray_icon(super::TRAY_ICON_PNG).is_ok());
        let win = super::load_window_icon().expect("window icon must decode");
        assert_eq!(win.width, 256);
        assert_eq!(win.height, 256);
    }
}
