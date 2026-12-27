//! 跨平台开机自启（Windows 注册表 Run / macOS LaunchAgent / Linux XDG autostart）与系统代理读取。

use std::path::Path;

#[cfg(windows)]
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
#[cfg(windows)]
const VALUE_NAME: &str = "NexusMCP";
#[cfg(windows)]
const LEGACY_VALUE_NAME: &str = "omni-fs-mcp";
#[cfg(windows)]
const INTERNET_SETTINGS: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings";

/// 自启项里记录的命令：路径带引号，目录里有空格也不会被拆开
pub fn run_command(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

/// 当前系统里记录的自启命令；未设置时为 None
#[cfg(windows)]
pub fn current() -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let key = RegKey::predef(HKEY_CURRENT_USER).open_subkey(RUN_KEY).ok()?;
    key.get_value::<String, _>(VALUE_NAME)
        .ok()
        .or_else(|| key.get_value::<String, _>(LEGACY_VALUE_NAME).ok())
}

#[cfg(target_os = "macos")]
pub fn current() -> Option<String> {
    let plist = macos_plist_path()?;
    let content = std::fs::read_to_string(&plist).ok()?;
    // 从 <string>...</string> 提取 ProgramArguments 里的可执行路径
    let marker = "<key>ProgramArguments</key>";
    let rest = content.split_once(marker)?.1;
    let start = rest.find("<string>")? + "<string>".len();
    let end = rest[start..].find("</string>")?;
    Some(run_command(Path::new(&rest[start..start + end])))
}

#[cfg(target_os = "linux")]
pub fn current() -> Option<String> {
    let desktop = linux_desktop_path()?;
    let content = std::fs::read_to_string(&desktop).ok()?;
    content
        .lines()
        .find_map(|l| l.trim().strip_prefix("Exec="))
        .map(|s| s.trim().to_string())
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn current() -> Option<String> {
    None
}

/// 写入（`enabled = true`）或删除（`enabled = false`）当前用户的开机自启项
#[cfg(windows)]
pub fn set(enabled: bool) -> Result<(), String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey(RUN_KEY)
        .map_err(|e| format!("打开注册表 Run 项失败: {e}"))?;
    // 清理旧版 omni-fs-mcp 注册表自启项，避免升级后重复拉起
    let _ = key.delete_value(LEGACY_VALUE_NAME);
    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("获取程序路径失败: {e}"))?;
        key.set_value(VALUE_NAME, &run_command(&exe))
            .map_err(|e| format!("写入开机自启项失败: {e}"))
    } else {
        match key.delete_value(VALUE_NAME) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("删除开机自启项失败: {e}")),
        }
    }
}

#[cfg(target_os = "macos")]
pub fn set(enabled: bool) -> Result<(), String> {
    let plist = macos_plist_path().ok_or_else(|| "无法确定 HOME 目录".to_string())?;
    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("获取程序路径失败: {e}"))?;
        if let Some(parent) = plist.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建 LaunchAgents 目录失败: {e}"))?;
        }
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>io.nexusmcp.agent</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
"#,
            exe.display()
        );
        std::fs::write(&plist, xml).map_err(|e| format!("写入 LaunchAgent 失败: {e}"))
    } else {
        match std::fs::remove_file(&plist) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("删除 LaunchAgent 失败: {e}")),
        }
    }
}

#[cfg(target_os = "linux")]
pub fn set(enabled: bool) -> Result<(), String> {
    let desktop = linux_desktop_path().ok_or_else(|| "无法确定 XDG autostart 目录".to_string())?;
    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("获取程序路径失败: {e}"))?;
        if let Some(parent) = desktop.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建 autostart 目录失败: {e}"))?;
        }
        let content = format!(
            "[Desktop Entry]\nType=Application\nName=NexusMCP\nExec={}\nX-GNOME-Autostart-enabled=true\n",
            run_command(&exe)
        );
        std::fs::write(&desktop, content).map_err(|e| format!("写入 autostart 文件失败: {e}"))
    } else {
        match std::fs::remove_file(&desktop) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("删除 autostart 文件失败: {e}")),
        }
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn set(_enabled: bool) -> Result<(), String> {
    Err("当前平台不支持开机自启".to_string())
}

#[cfg(target_os = "macos")]
fn macos_plist_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        std::path::PathBuf::from(home)
            .join("Library")
            .join("LaunchAgents")
            .join("io.nexusmcp.agent.plist"),
    )
}

#[cfg(target_os = "linux")]
fn linux_desktop_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(base.join("autostart").join("nexus-mcp.desktop"))
}

/// 让开机自启项与配置保持一致（程序搬家后路径自动修正）。
pub fn sync(enabled: bool) -> Result<Option<String>, String> {
    let desired = match enabled {
        true => Some(run_command(
            &std::env::current_exe().map_err(|e| format!("获取程序路径失败: {e}"))?,
        )),
        false => None,
    };
    if current() == desired {
        return Ok(None);
    }
    set(enabled)?;
    Ok(desired)
}

/// 系统代理设置：Windows 优先读注册表 Internet Settings，其他平台与回退读环境变量 HTTPS_PROXY / ALL_PROXY / HTTP_PROXY。
pub fn system_proxy() -> Option<String> {
    #[cfg(windows)]
    if let Some(p) = windows_registry_proxy() {
        return Some(p);
    }
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(if trimmed.contains("://") {
                    trimmed.to_string()
                } else {
                    format!("http://{trimmed}")
                });
            }
        }
    }
    None
}

#[cfg(windows)]
fn windows_registry_proxy() -> Option<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(INTERNET_SETTINGS)
        .ok()?;
    let enabled: u32 = key.get_value("ProxyEnable").ok()?;
    if enabled == 0 {
        return None;
    }
    let server: String = key.get_value("ProxyServer").ok()?;
    let pick = pick_proxy_server(&server)?;
    Some(if pick.contains("://") {
        pick.to_string()
    } else {
        format!("http://{pick}")
    })
}

/// ProxyServer 可能是 `host:port`，也可能是 `http=a:1;https=b:2;ftp=c:3;socks=d:4` 的分协议写法，
/// 下载走 HTTPS，优先取 https 那一项
#[cfg(any(windows, test))]
fn pick_proxy_server(server: &str) -> Option<&str> {
    let entries: Vec<&str> = server
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if entries.is_empty() {
        return None;
    }
    if entries.iter().all(|e| !e.contains('=')) {
        return entries.first().copied();
    }
    entries
        .iter()
        .find_map(|e| e.strip_prefix("https="))
        .or_else(|| entries.iter().find_map(|e| e.strip_prefix("http=")))
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_server_forms_are_understood() {
        assert_eq!(pick_proxy_server("127.0.0.1:7897"), Some("127.0.0.1:7897"));
        assert_eq!(
            pick_proxy_server("http=10.0.0.1:8080;https=10.0.0.2:8443;ftp=10.0.0.3:21;socks=10.0.0.4:1080"),
            Some("10.0.0.2:8443")
        );
        assert_eq!(
            pick_proxy_server("http=10.0.0.1:8080;socks=10.0.0.4:1080"),
            Some("10.0.0.1:8080")
        );
        assert_eq!(pick_proxy_server("socks=10.0.0.4:1080"), None);
        assert_eq!(pick_proxy_server(""), None);
    }

    #[test]
    fn run_command_quotes_the_path() {
        assert_eq!(
            run_command(Path::new(r"C:\Program Files\nexus\nexus-mcp.exe")),
            "\"C:\\Program Files\\nexus\\nexus-mcp.exe\""
        );
    }

    #[cfg(windows)]
    #[test]
    fn autostart_entry_round_trips() {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;

        struct Restore(Option<String>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let result = match &self.0 {
                    Some(cmd) => RegKey::predef(HKEY_CURRENT_USER)
                        .create_subkey(RUN_KEY)
                        .and_then(|(key, _)| key.set_value(VALUE_NAME, cmd)),
                    None => set(false).map_err(std::io::Error::other),
                };
                if let Err(e) = result {
                    eprintln!("还原开机自启项失败: {e}");
                }
            }
        }

        let _before = Restore(current());
        if let Err(e) = set(true) {
            eprintln!("跳过：{e}");
            return;
        }
        assert_eq!(
            current().as_deref(),
            Some(run_command(&std::env::current_exe().unwrap()).as_str())
        );
        set(false).unwrap();
        assert_eq!(current(), None);
        set(false).unwrap();
    }
}
