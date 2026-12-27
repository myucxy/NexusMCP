//! GitHub Releases 版本检测模块：
//! 调用 GitHub Releases Latest API 检查是否有新版本，支持系统代理与系统 TLS 根证书库，
//! 严格校验跳转链接域名，并提供纯语义化版本号（含预发布后缀）比对逻辑。

use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

/// 官方 GitHub 仓库（`owner/repo`）
pub const GITHUB_REPO: &str = "myucxy/NexusMCP";
/// GitHub Releases 页面兜底地址
pub const RELEASES_PAGE_URL: &str = "https://github.com/myucxy/NexusMCP/releases";

fn releases_api_url() -> String {
    format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// 原始 Tag 名（如 `v0.6.0`）
    pub tag_name: String,
    /// 去掉前导 `v` 后的版本号（如 `0.6.0`）
    pub version: String,
    /// Release 标题
    pub title: String,
    /// GitHub Release 下载页 URL
    pub html_url: String,
    /// 截断后的更新说明摘要
    pub summary: String,
    /// 发布日期（`YYYY-MM-DD`，无则为空）
    pub published_date: String,
    /// 是否高于当前运行版本
    pub has_update: bool,
}

/// 当前运行版本（来自 Cargo.toml）
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// 解析语义化版本：`v0.5.1`、`0.6.0-rc.1`、`1.2` 等
fn parse_semver(raw: &str) -> Option<(u64, u64, u64, Option<String>)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        return None;
    }
    // 去掉 build metadata（`+...`）
    let without_build = trimmed.split('+').next().unwrap_or(trimmed);
    let (core, prerelease) = match without_build.split_once('-') {
        Some((c, pre)) => (c, (!pre.trim().is_empty()).then(|| pre.trim().to_string())),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next().unwrap_or("0").parse().ok()?;
    let patch: u64 = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, prerelease))
}

/// 判断 `latest` 是否严格高于 `current`
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let (Some(cur), Some(lat)) = (parse_semver(current), parse_semver(latest)) else {
        return false;
    };
    let cur_core = (cur.0, cur.1, cur.2);
    let lat_core = (lat.0, lat.1, lat.2);
    if lat_core != cur_core {
        return lat_core > cur_core;
    }
    // 同主次修订号时：正式版 > 预发布版；同为预发布版时按字典序比对
    match (cur.3, lat.3) {
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => false,
        (Some(c), Some(l)) => l > c,
    }
}

/// 解析 GitHub `/releases/latest` JSON 响应体
pub fn parse_release_json(body: &str, current: &str) -> Result<ReleaseInfo, String> {
    let v: Value =
        serde_json::from_str(body).map_err(|e| format!("解析 GitHub Release 响应失败: {e}"))?;
    let tag_name = v
        .get("tag_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "GitHub Release 响应缺少 tag_name 字段".to_string())?
        .to_string();
    let version = tag_name.trim_start_matches(['v', 'V']).to_string();
    let title = v
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&tag_name)
        .to_string();
    let raw_url = v
        .get("html_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or(RELEASES_PAGE_URL);
    // 安全校验：只接受 https://github.com/ 开头的下载链接
    let html_url = if raw_url.starts_with("https://github.com/") {
        raw_url.to_string()
    } else {
        RELEASES_PAGE_URL.to_string()
    };
    let published_date = v
        .get("published_at")
        .and_then(Value::as_str)
        .and_then(|s| s.get(..10))
        .unwrap_or("")
        .to_string();
    let raw_notes = v
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let summary = summarize_notes(raw_notes, 220);
    let has_update = is_newer_version(current, &version);

    Ok(ReleaseInfo {
        tag_name,
        version,
        title,
        html_url,
        summary,
        published_date,
        has_update,
    })
}

fn summarize_notes(notes: &str, max_chars: usize) -> String {
    let cleaned = notes
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let chars: Vec<char> = cleaned.chars().collect();
    if chars.len() <= max_chars {
        cleaned
    } else {
        let head: String = chars[..max_chars.saturating_sub(1)].iter().collect();
        format!("{head}…")
    }
}

/// 同步查询 GitHub Releases 最新版本（建议在 `spawn_blocking` 中调用）
pub fn check_latest_release(proxy: Option<&str>) -> Result<ReleaseInfo, String> {
    let tls = ureq::native_tls::TlsConnector::new()
        .map_err(|e| format!("初始化 TLS 失败: {e}"))?;
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(15))
        .redirects(5)
        .tls_connector(Arc::new(tls));
    if let Some(p) = proxy {
        if let Ok(pr) = ureq::Proxy::new(p) {
            builder = builder.proxy(pr);
        }
    }
    let agent = builder.build();
    let ua = format!("NexusMCP/{}", current_version());

    let resp = agent
        .get(&releases_api_url())
        .set("User-Agent", &ua)
        .set("Accept", "application/vnd.github+json")
        .call();

    match resp {
        Ok(ok) => {
            let text = ok
                .into_string()
                .map_err(|e| format!("读取版本信息响应失败: {e}"))?;
            parse_release_json(&text, current_version())
        }
        Err(ureq::Error::Status(404, _)) => {
            Err("GitHub 仓库尚未发布任何 Release 版本".to_string())
        }
        Err(ureq::Error::Status(403, _)) => {
            Err("GitHub API 请求频率受限，请稍后再试".to_string())
        }
        Err(ureq::Error::Status(code, _)) => {
            Err(format!("检查更新失败：GitHub 返回 HTTP {code}"))
        }
        Err(ureq::Error::Transport(t)) => Err(format!("无法连接 GitHub 检查更新: {t}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_tags_and_prereleases() {
        assert!(is_newer_version("0.5.0", "v0.5.1"));
        assert!(is_newer_version("0.5.0", "0.6.0"));
        assert!(is_newer_version("0.5.0", "1.0.0"));
        assert!(is_newer_version("0.5.0-beta.1", "0.5.0"));
        assert!(is_newer_version("0.5.0-alpha.1", "0.5.0-beta.1"));

        assert!(!is_newer_version("0.5.0", "v0.5.0"));
        assert!(!is_newer_version("0.5.0", "0.4.9"));
        assert!(!is_newer_version("0.5.0", "0.5.0-rc.1"));
        assert!(!is_newer_version("0.5.0", "not-a-version"));
    }

    #[test]
    fn parses_github_release_json_and_detects_update() {
        let json = r###"{
            "tag_name": "v0.6.0",
            "name": "NexusMCP v0.6.0",
            "html_url": "https://github.com/myucxy/NexusMCP/releases/tag/v0.6.0",
            "published_at": "2026-12-28T08:00:00Z",
            "body": "## 更新内容\n- 新增自动更新检测\n- 支持三端自动发布"
        }"###;
        let info = parse_release_json(json, "0.5.0").unwrap();
        assert_eq!(info.tag_name, "v0.6.0");
        assert_eq!(info.version, "0.6.0");
        assert_eq!(info.published_date, "2026-12-28");
        assert!(info.has_update);
        assert!(info.html_url.starts_with("https://github.com/"));
        assert!(info.summary.contains("新增自动更新检测"));

        let same = parse_release_json(json, "0.6.0").unwrap();
        assert!(!same.has_update);

        // 非 GitHub 链接会被回落到官方 Releases 页面
        let bad_url = r#"{
            "tag_name": "v0.6.1",
            "html_url": "https://evil.example.com/payload.exe"
        }"#;
        let safe = parse_release_json(bad_url, "0.5.0").unwrap();
        assert_eq!(safe.html_url, RELEASES_PAGE_URL);
    }
}
