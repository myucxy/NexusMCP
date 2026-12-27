//! 从 Cloudflare 官方 GitHub Release 下载 cloudflared，校验数字签名后替换到目标位置。

use serde::Serialize;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub const CLOUDFLARED_DOWNLOAD_URL: &str = {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-arm64.exe"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86"))]
    {
        "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-386.exe"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-arm64.tgz"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-amd64.tgz"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-arm64"
    }
    #[cfg(not(any(
        all(target_os = "windows", any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "x86")),
        all(target_os = "macos", any(target_arch = "aarch64", target_arch = "x86_64")),
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))
    )))]
    {
        "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64"
    }
};

/// 官方二进制约 60 MB；明显小于这个体积说明拿到的不是完整文件（比如一张错误页面）
const MIN_EXPECTED_BYTES: u64 = 8 * 1024 * 1024;
/// 下载体积上限（400 MiB），防止异常响应无限写盘耗尽空间
const MAX_EXPECTED_BYTES: u64 = 400 * 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize)]
pub struct DownloadState {
    pub running: bool,
    pub received: u64,
    pub total: Option<u64>,
    /// 是否已经结束过一次（无论成败），界面据此停止轮询
    pub finished: bool,
    /// 下载完成的新版本号
    pub version: Option<String>,
    /// 临时域名模式下更新完成，需要用户手动重启才能切到新版本
    pub restart_required: bool,
    pub error: Option<String>,
}

/// 下载 `url` 指向的 cloudflared 到 `dest`。
///
/// 流式落盘到临时文件 → 校验 Authenticode 签名（必须是 Cloudflare 签发的有效签名）→
/// 能正常输出版本号 → 原子替换到 `dest`（正在运行的旧文件先改名为 `.old`，退出后可删）。
/// 任何一步失败都会删掉临时文件并返回错误，绝不留下未经验证的可执行文件。
pub fn download_cloudflared(
    url: &str,
    dest: &Path,
    proxy: Option<&str>,
    on_progress: &dyn Fn(u64, Option<u64>),
) -> Result<String, String> {
    let agent = build_agent(proxy)?;

    let resp = agent
        .get(url)
        .call()
        .map_err(|e| format!("下载失败: {}", describe(&e)))?;
    if resp.status() != 200 {
        return Err(format!("下载失败：服务器返回 HTTP {}", resp.status()));
    }
    let total = resp
        .header("Content-Length")
        .and_then(|v| v.parse::<u64>().ok());
    if let Some(len) = total {
        if len > MAX_EXPECTED_BYTES {
            return Err(format!(
                "待下载文件体积异常（{len} 字节，超过上限 {MAX_EXPECTED_BYTES} 字节），已拒绝下载"
            ));
        }
    }

    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败: {e}"))?;
        }
    }
    let tmp = download_tmp_path(dest);
    let mut file = std::fs::File::create(&tmp).map_err(|e| format!("创建临时文件失败: {e}"))?;

    let mut reader = resp.into_reader();
    let mut chunk = vec![0u8; 256 * 1024];
    let mut received: u64 = 0;
    let read_result = loop {
        match reader.read(&mut chunk) {
            Ok(0) => break Ok(()),
            Ok(n) => {
                received = received.saturating_add(n as u64);
                if received > MAX_EXPECTED_BYTES {
                    break Err(format!(
                        "下载内容超过体积上限（{MAX_EXPECTED_BYTES} 字节），已中止并删除"
                    ));
                }
                if let Err(e) = file.write_all(&chunk[..n]) {
                    break Err(format!("写入临时文件失败: {e}"));
                }
                on_progress(received, total);
            }
            Err(e) => break Err(format!("下载中断: {e}")),
        }
    };
    if let Err(e) = read_result.and_then(|()| file.flush().map_err(|e| format!("写入临时文件失败: {e}"))) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    drop(file);
    on_progress(received, total);

    if received < MIN_EXPECTED_BYTES {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("下载到的文件不完整（只有 {received} 字节），已删除"));
    }

    // macOS 官方发布包是 .tgz 压缩包，需先解压出 cloudflared 可执行文件
    let candidate = if url.ends_with(".tgz") {
        extract_tgz_binary(&tmp, dest)?
    } else {
        tmp.clone()
    };

    if !is_valid_executable(&candidate) {
        let _ = std::fs::remove_file(&candidate);
        let _ = std::fs::remove_file(&tmp);
        return Err("下载到的内容不是有效的可执行文件，已删除".to_string());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(meta) = std::fs::metadata(&candidate) {
            let mut perms = meta.permissions();
            perms.set_mode(0o755);
            let _ = std::fs::set_permissions(&candidate, perms);
        }
    }

    if let Err(e) = verify_signature(&candidate) {
        let _ = std::fs::remove_file(&candidate);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let version = match super::probe_version_with_timeout(&candidate) {
        Some(v) => v,
        None => {
            let _ = std::fs::remove_file(&candidate);
            let _ = std::fs::remove_file(&tmp);
            return Err("下载的 cloudflared 无法运行（--version 超时或没有输出），已删除".to_string());
        }
    };
    if candidate != tmp {
        let _ = std::fs::remove_file(&tmp);
    }

    // 正在运行的 exe 不能删除但可以改名，所以旧文件先挪到 .old，新文件再顶上
    let old = old_path(dest);
    let _ = std::fs::remove_file(&old);
    if dest.exists() {
        if let Err(e) = std::fs::rename(dest, &old) {
            let _ = std::fs::remove_file(&candidate);
            return Err(format!("无法替换已有的 cloudflared（可能正在运行）: {e}"));
        }
    }
    if let Err(e) = std::fs::rename(&candidate, dest) {
        let _ = std::fs::rename(&old, dest);
        let _ = std::fs::remove_file(&candidate);
        return Err(format!("移动新文件失败: {e}"));
    }
    let _ = std::fs::remove_file(&old);
    Ok(version)
}

/// 下载到一半的临时文件：和目标文件同目录，扩展名改成 `.download`
fn download_tmp_path(dest: &Path) -> std::path::PathBuf {
    let mut name = dest.file_stem().unwrap_or_default().to_os_string();
    name.push(".download");
    dest.with_file_name(name)
}

fn old_path(dest: &Path) -> std::path::PathBuf {
    let mut name = dest.file_stem().unwrap_or_default().to_os_string();
    name.push(".old");
    dest.with_file_name(name)
}

/// 尽力清理上次替换残留的 `.old` 文件（旧进程退出后即可成功删除）
pub(crate) fn cleanup_old_file(dest: &Path) {
    let old = old_path(dest);
    if old.exists() {
        let _ = std::fs::remove_file(&old);
    }
}

fn extract_tgz_binary(archive: &Path, dest: &Path) -> Result<std::path::PathBuf, String> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stage_dir = parent.join(".cloudflared-extract");
    let _ = std::fs::remove_dir_all(&stage_dir);
    std::fs::create_dir_all(&stage_dir).map_err(|e| format!("创建解压目录失败: {e}"))?;
    let status = std::process::Command::new("tar")
        .args(["-xzf"])
        .arg(archive)
        .arg("-C")
        .arg(&stage_dir)
        .status()
        .map_err(|e| format!("调用 tar 解压失败: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&stage_dir);
        return Err("解压 cloudflared 压缩包失败".to_string());
    }
    let extracted = stage_dir.join("cloudflared");
    let out = dest.with_file_name("cloudflared.extracted");
    let _ = std::fs::remove_file(&out);
    if let Err(e) = std::fs::rename(&extracted, &out) {
        let _ = std::fs::remove_dir_all(&stage_dir);
        return Err(format!("未在压缩包中找到 cloudflared 可执行文件: {e}"));
    }
    let _ = std::fs::remove_dir_all(&stage_dir);
    Ok(out)
}

fn is_valid_executable(path: &Path) -> bool {
    let mut head = [0u8; 4];
    let Ok(()) = std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)) else {
        return false;
    };
    #[cfg(windows)]
    {
        &head[..2] == b"MZ"
    }
    #[cfg(target_os = "linux")]
    {
        &head == b"\x7fELF"
    }
    #[cfg(target_os = "macos")]
    {
        // Mach-O 64-bit / universal fat binary magic
        matches!(
            head,
            [0xCF, 0xFA, 0xED, 0xFE]
                | [0xFE, 0xED, 0xFA, 0xCF]
                | [0xCA, 0xFE, 0xBA, 0xBE]
                | [0xBE, 0xBA, 0xFE, 0xCA]
        )
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = head;
        true
    }
}

/// 校验数字签名：
/// - Windows：Authenticode 签名必须 Valid 且签发者为 Cloudflare；
/// - macOS：通过 `codesign --verify --strict` 校验代码签名；
/// - Linux：官方发布未附带代码签名，依赖 HTTPS 官方仓库 + ELF 校验 + `--version` 验证。
fn verify_signature(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let literal = path.display().to_string().replace('\'', "''");
        let script = format!(
            "$s = Get-AuthenticodeSignature -LiteralPath '{literal}'; \
             Write-Output ('STATUS=' + $s.Status); \
             Write-Output ('SUBJECT=' + $s.SignerCertificate.Subject)"
        );
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &script])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .output()
            .map_err(|e| format!("无法调用 PowerShell 校验签名: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_signature_output(&stdout, output.status.success())
    }
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("codesign")
            .args(["--verify", "--strict"])
            .arg(path)
            .status()
            .map_err(|e| format!("无法调用 codesign 校验签名: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err("macOS 代码签名校验失败，拒绝使用".to_string())
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(any(windows, test))]
fn parse_signature_output(stdout: &str, command_ok: bool) -> Result<(), String> {
    let status = stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("STATUS="))
        .unwrap_or("");
    if !command_ok || status.is_empty() {
        return Err("无法校验数字签名（PowerShell 没有返回结果）".to_string());
    }
    if status != "Valid" {
        return Err(format!("数字签名状态为 {status}，拒绝使用（需要 Cloudflare 的有效签名）"));
    }
    let subject = stdout
        .lines()
        .find_map(|l| l.trim().strip_prefix("SUBJECT="))
        .unwrap_or("");
    let lower = subject.to_ascii_lowercase();
    let is_cloudflare = lower.contains("o=\"cloudflare, inc.\"")
        || lower.contains("o=cloudflare, inc.")
        || lower.contains("cn=\"cloudflare, inc.\"")
        || lower.contains("cn=cloudflare, inc.");
    if !is_cloudflare {
        return Err(format!("签发者不是 Cloudflare（{subject}），拒绝使用"));
    }
    Ok(())
}

/// 下载用的 HTTP 客户端：TLS 走系统证书库（native-tls）。
/// ureq 的 `native-tls` 特性只是提供适配器，不会自动成为默认后端，必须在这里显式装上。
pub(crate) fn build_agent(proxy: Option<&str>) -> Result<ureq::Agent, String> {
    build_agent_with(proxy, Duration::from_secs(20), Duration::from_secs(60))
}

pub(crate) fn build_agent_with(
    proxy: Option<&str>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<ureq::Agent, String> {
    let tls = ureq::native_tls::TlsConnector::new()
        .map_err(|e| format!("初始化 TLS 失败: {e}"))?;
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(connect_timeout)
        .timeout_read(read_timeout)
        .redirects(10)
        .tls_connector(Arc::new(tls));
    if let Some(proxy) = proxy {
        builder = builder.proxy(
            ureq::Proxy::new(proxy).map_err(|e| format!("代理地址无效（{proxy}）: {e}"))?,
        );
    }
    Ok(builder.build())
}

fn describe(err: &ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, _) => format!("HTTP {code}"),
        ureq::Error::Transport(t) => t.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_output_parsing_fails_closed() {
        assert!(parse_signature_output("STATUS=Valid\nSUBJECT=C=US, O=\"Cloudflare, Inc.\", CN=cloudflared.com\n", true).is_ok());
        assert!(parse_signature_output("STATUS=Valid\nSUBJECT=C=US, O=Microsoft Corporation, CN=Microsoft Windows\n", true)
            .unwrap_err()
            .contains("不是 Cloudflare"));
        assert!(parse_signature_output("STATUS=NotSigned\nSUBJECT=\n", true).unwrap_err().contains("NotSigned"));
        assert!(parse_signature_output("", true).is_err());
        assert!(parse_signature_output("STATUS=Valid\n", false).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn unsigned_file_is_rejected_and_real_cloudflared_passes() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.txt");
        std::fs::write(&plain, "not an executable").unwrap();
        assert!(verify_signature(&plain).unwrap_err().contains("签名"));

        // 本机若有真实的 cloudflared，可用环境变量指向它做一次正向验证
        if let Ok(exe) = std::env::var("OMNI_CLOUDFLARED_EXE") {
            assert!(verify_signature(Path::new(&exe)).is_ok(), "真实 cloudflared 应通过签名校验");
            assert!(is_valid_executable(Path::new(&exe)));
        }
    }

    #[test]
    fn temp_and_backup_paths_stay_next_to_target() {
        let dest = Path::new("./bin/cloudflared.exe");
        assert_eq!(download_tmp_path(dest), Path::new("./bin/cloudflared.download"));
        assert_eq!(old_path(dest), Path::new("./bin/cloudflared.old"));
    }

    #[test]
    fn unreachable_download_fails_without_leaving_files() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("cloudflared.exe");
        let err = download_cloudflared("http://127.0.0.1:9/cloudflared.exe", &dest, None, &|_, _| {})
            .expect_err("连接被拒绝时应当失败");
        assert!(!dest.exists());
        assert!(!download_tmp_path(&dest).exists());
        assert!(!err.is_empty());
    }

    /// 回归：ureq 的 native-tls 不会自动成为默认后端。这里不联网，只确认 HTTPS 请求
    /// 走到了「连接被拒绝」而不是「没有 TLS 后端」。
    #[test]
    fn https_requests_have_a_tls_backend() {
        let agent = build_agent(None).unwrap();
        let err = agent
            .get("https://127.0.0.1:9/cloudflared.exe")
            .call()
            .expect_err("本机 9 端口不应有服务");
        let text = format!("{err:?}");
        assert!(!text.contains("no TLS backend"), "TLS 后端未配置: {text}");
    }
}
