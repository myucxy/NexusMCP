//! 原生桌面 GUI 的进程内控制服务层：替代旧版 `8001` HTTP 管理接口，
//! 所有配置热更新、隧道管理、Cloudflare 绑定、外部 MCP 聚合与回收站操作均在进程内直接执行，零管理端口暴露。

use crate::mcp_http::SharedRuntime;
use nexus_core::config::{
    generate_api_key, normalize_external_mcp_id, parse_mcp_servers_json, CloudflareBinding,
    ExternalMcpServerConfig,
};
use nexus_core::{AppConfig, PathGuard, TrashEntryMeta, TrashManager};
use nexus_tunnel_supervisor::{
    check_access, probe_https, setup_named_tunnel, ApiTransport, Binding, SetupRequest, TunnelMode,
    TunnelSpec, DEFAULT_TUNNEL_NAME,
};
use std::path::{Path, PathBuf};
use tokio::sync::RwLock;
use tracing::info;

const PUBLIC_URL_WAIT: std::time::Duration = std::time::Duration::from_secs(36);

// ---- Cloudflare 隧道 ----

pub(crate) fn tunnel_spec_from_config(cfg: &AppConfig) -> Result<Option<TunnelSpec>, String> {
    if !cfg.tunnel.enabled {
        return Ok(None);
    }
    let mode = if cfg.tunnel.is_token_mode() {
        let token = cfg.tunnel.token.trim();
        if token.is_empty() {
            return Err("固定域名模式需要填写隧道 Token".to_string());
        }
        TunnelMode::Token {
            token: token.to_string(),
            public_url: normalize_url(&cfg.tunnel.public_url),
        }
    } else {
        TunnelMode::Quick {
            local_url: local_url_for_bind(&cfg.server.bind),
        }
    };
    Ok(Some(TunnelSpec {
        binary: cfg.tunnel.binary.clone(),
        mode,
    }))
}

fn normalize_url(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    (!url.is_empty()).then(|| url.to_string())
}

pub(crate) fn local_url_for_bind(bind: &str) -> String {
    let (host, port) = bind.rsplit_once(':').unwrap_or(("127.0.0.1", bind));
    let host = match host {
        "0.0.0.0" | "" => "127.0.0.1",
        "[::]" => "[::1]",
        other => other,
    };
    format!("http://{host}:{port}")
}

pub struct SaveTunnelParams {
    pub enabled: bool,
    pub binary: String,
    pub mode: String,
    pub token: String,
    pub public_url: String,
    pub restart: bool,
}

pub async fn save_tunnel(rt: &SharedRuntime, req: SaveTunnelParams) -> Result<(), String> {
    let binary = PathBuf::from(req.binary.trim());
    if binary.as_os_str().is_empty() {
        return Err("cloudflared 程序路径不能为空".to_string());
    }
    let mode = req.mode.trim().to_ascii_lowercase();
    if mode != "quick" && mode != "token" {
        return Err("未知的隧道模式".to_string());
    }
    let req_token = req.token.trim().to_string();
    let public_url = req.public_url.trim().trim_end_matches('/').to_string();
    if !public_url.is_empty() && public_url_host(&public_url).is_none() {
        return Err("固定地址需要以 https:// 或 http:// 开头，例如 https://mcp.example.com".to_string());
    }

    let mut cfg = rt.config.write().await;
    let token = if req_token.is_empty() {
        cfg.tunnel.token.clone()
    } else {
        req_token
    };
    if mode == "token" && token.trim().is_empty() {
        return Err("固定域名模式需要填写隧道 Token".to_string());
    }
    if req.enabled && mode == "token" && public_url.is_empty() && cfg.oauth.public_url.trim().is_empty() {
        return Err("固定域名模式启用时需要填写固定对外地址（例如 https://mcp.example.com）".to_string());
    }

    let mut updated = cfg.clone();
    updated.tunnel.enabled = req.enabled;
    updated.tunnel.binary = binary;
    updated.tunnel.mode = mode.clone();
    updated.tunnel.token = token;
    updated.tunnel.public_url = public_url.clone();
    if req.enabled && mode == "token" && !public_url.is_empty() {
        set_public_url(&mut updated, &public_url);
    }
    if !req.enabled
        && updated
            .oauth
            .public_url
            .to_ascii_lowercase()
            .contains(".trycloudflare.com")
    {
        updated.oauth.public_url.clear();
        updated
            .server
            .allowed_hosts
            .retain(|h| !h.to_ascii_lowercase().ends_with(".trycloudflare.com"));
    }
    let spec = tunnel_spec_from_config(&updated)?;
    updated
        .save(&rt.config_path)
        .map_err(|e| format!("保存配置失败: {e:#}"))?;
    *cfg = updated;
    drop(cfg);

    if req.enabled {
        if let Some(spec) = spec {
            if req.restart {
                rt.tunnel.restart_with(spec).await;
            } else {
                rt.tunnel.start(spec).await;
            }
        }
    } else {
        rt.tunnel.stop().await;
    }
    info!(enabled = req.enabled, mode = %mode, restart = req.restart, "隧道配置已保存并应用");
    Ok(())
}

pub async fn control_tunnel(rt: &SharedRuntime, action: &str) -> Result<(), String> {
    let spec = {
        let mut cfg = rt.config.write().await;
        let want_enabled = match action {
            "start" | "restart" => true,
            "stop" => false,
            _ => return Err("未知隧道指令".to_string()),
        };
        let mut changed = false;
        if cfg.tunnel.enabled != want_enabled {
            cfg.tunnel.enabled = want_enabled;
            changed = true;
        }
        if !want_enabled
            && cfg
                .oauth
                .public_url
                .to_ascii_lowercase()
                .contains(".trycloudflare.com")
        {
            cfg.oauth.public_url.clear();
            cfg.server
                .allowed_hosts
                .retain(|h| !h.to_ascii_lowercase().ends_with(".trycloudflare.com"));
            changed = true;
        }
        if changed {
            cfg.save(&rt.config_path)
                .map_err(|e| format!("保存配置失败: {e:#}"))?;
        }
        tunnel_spec_from_config(&cfg)?
    };
    match action {
        "start" => {
            if let Some(spec) = spec {
                rt.tunnel.start(spec).await;
            }
        }
        "restart" => {
            if let Some(spec) = spec {
                rt.tunnel.restart_with(spec).await;
            }
        }
        _ => rt.tunnel.stop().await,
    }
    Ok(())
}

pub async fn download_tunnel_binary(rt: &SharedRuntime) -> Result<(), String> {
    let dest = rt.config.read().await.tunnel.binary.clone();
    if dest.as_os_str().is_empty() {
        return Err("请先填写 cloudflared 程序路径".to_string());
    }
    if !rt.tunnel.start_download(dest, crate::autostart::system_proxy()) {
        return Err("已有下载在进行中".to_string());
    }
    Ok(())
}

fn joined<T>(result: Result<T, tokio::task::JoinError>) -> Result<T, String> {
    result.map_err(|e| format!("后台任务异常结束: {e}"))
}

pub async fn check_cloudflare(
    rt: &SharedRuntime,
    api_token: String,
    domain: String,
) -> Result<String, String> {
    let token = if api_token.trim().is_empty() {
        rt.config.read().await.tunnel.cloudflare.api_token.clone()
    } else {
        api_token.trim().to_string()
    };
    if token.is_empty() {
        return Err("请先填写 Cloudflare API Token".to_string());
    }
    let proxy = crate::autostart::system_proxy();
    let check = tokio::task::spawn_blocking(move || {
        let transport = ApiTransport::new(&token, proxy.as_deref())?;
        check_access(&transport, &domain)
    })
    .await;
    let zone = joined(check).and_then(|inner| inner)?;
    let ns_note = if zone.status == "active" {
        ""
    } else {
        "；注意：站点还在等待 NS 生效"
    };
    Ok(format!(
        "Token 有效，站点 {} 已接入 Cloudflare（账号：{}）{ns_note}，权限齐全，可以一键创建",
        zone.name, zone.account_name
    ))
}

fn previous_binding(cfg: &AppConfig) -> Option<Binding> {
    let binding = &cfg.tunnel.cloudflare;
    binding.is_bound().then(|| Binding {
        account_id: binding.account_id.clone(),
        zone_id: binding.zone_id.clone(),
        zone_name: binding.zone_name.clone(),
        tunnel_id: binding.tunnel_id.clone(),
        hostname: binding.hostname.clone(),
    })
}

async fn wait_until_public(rt: &SharedRuntime, healthz_url: &str) -> bool {
    let deadline = tokio::time::Instant::now() + PUBLIC_URL_WAIT;
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if rt.tunnel.status().await.ready {
            let url = healthz_url.to_string();
            let proxy = crate::autostart::system_proxy();
            let probe = tokio::task::spawn_blocking(move || probe_https(&url, proxy.as_deref())).await;
            if probe.unwrap_or(false) {
                return true;
            }
        }
    }
    false
}

pub async fn setup_cloudflare(
    rt: &SharedRuntime,
    api_token: String,
    domain: String,
    subdomain: String,
) -> Result<String, String> {
    let (previous, service, saved_token, tunnel_name) = {
        let cfg = rt.config.read().await;
        let slug = cfg.server.server_slug();
        let tname = if slug.is_empty() {
            DEFAULT_TUNNEL_NAME.to_string()
        } else {
            slug
        };
        (
            previous_binding(&cfg),
            local_url_for_bind(&cfg.server.bind),
            cfg.tunnel.cloudflare.api_token.clone(),
            tname,
        )
    };
    let token = if api_token.trim().is_empty() {
        saved_token
    } else {
        api_token.trim().to_string()
    };
    if token.is_empty() {
        return Err("请先填写 Cloudflare API Token".to_string());
    }
    let call_token = token.clone();
    let setup_request = SetupRequest {
        domain,
        subdomain,
        service,
        tunnel_name,
        previous,
    };
    let proxy = crate::autostart::system_proxy();
    let setup = tokio::task::spawn_blocking(move || {
        let transport = ApiTransport::new(&call_token, proxy.as_deref())?;
        setup_named_tunnel(&transport, &setup_request)
    })
    .await;
    let outcome = joined(setup).and_then(|inner| inner)?;

    let hostname = outcome.binding.hostname.clone();
    let public_url = format!("https://{hostname}");
    let binding = CloudflareBinding {
        api_token: token,
        account_id: outcome.binding.account_id.clone(),
        zone_id: outcome.binding.zone_id.clone(),
        zone_name: outcome.binding.zone_name.clone(),
        tunnel_id: outcome.binding.tunnel_id.clone(),
        hostname: hostname.clone(),
    };
    let spec = {
        let mut cfg = rt.config.write().await;
        cfg.tunnel.enabled = true;
        cfg.tunnel.mode = "token".to_string();
        cfg.tunnel.token = outcome.token.clone();
        cfg.tunnel.public_url = public_url.clone();
        cfg.tunnel.cloudflare = binding;
        set_public_url(&mut cfg, &public_url);
        cfg.save(&rt.config_path)
            .map_err(|e| format!("Cloudflare 已配置好，但保存配置失败: {e:#}"))?;
        tunnel_spec_from_config(&cfg)?
    };

    // 若本机尚未下载 cloudflared，自动先下载并校验签名再拉起固定域名隧道
    let binary_missing = !rt.config.read().await.tunnel.binary.exists();
    if binary_missing {
        let dl_started = download_tunnel_binary(rt).await;
        if let Err(e) = dl_started {
            if !e.contains("已有下载") {
                return Err(format!(
                    "{hostname} 的 Cloudflare 隧道与 DNS 已创建完成，但下载 cloudflared 失败：{e}。请点击「下载 / 更新 cloudflared」后重启隧道"
                ));
            }
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20 * 60);
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let dl = rt.tunnel.download_state();
            if !dl.running {
                if let Some(err) = dl.error {
                    return Err(format!(
                        "{hostname} 的 Cloudflare 隧道与 DNS 已创建完成，但下载 cloudflared 失败：{err}"
                    ));
                }
                break;
            }
        }
    }

    if let Some(spec) = spec {
        rt.tunnel.restart_with(spec).await;
    }

    let reachable = wait_until_public(rt, &format!("{public_url}/healthz")).await;
    let mut msg = if reachable {
        format!("{hostname} 已经可以访问，隧道已切到固定域名模式（{public_url}/mcp）")
    } else {
        format!("{hostname} 配置完成，等待 DNS 生效中（通常 1–2 分钟）")
    };
    if !outcome.warnings.is_empty() {
        msg.push_str("\n提示：");
        msg.push_str(&outcome.warnings.join("；"));
    }
    Ok(msg)
}

pub async fn set_autostart(rt: &SharedRuntime, enabled: bool) -> Result<(), String> {
    crate::autostart::set(enabled)?;
    let mut cfg = rt.config.write().await;
    cfg.autostart = enabled;
    cfg.save(&rt.config_path)
        .map_err(|e| format!("保存配置失败: {e:#}"))?;
    Ok(())
}

pub async fn save_server_name(rt: &SharedRuntime, name: String) -> Result<String, String> {
    let mut cfg = rt.config.write().await;
    cfg.server.name = name.trim().to_string();
    let display = cfg.server.display_name();
    cfg.save(&rt.config_path)
        .map_err(|e| format!("保存本机名称失败: {e:#}"))?;
    Ok(display)
}

pub async fn set_tunnel_autostart(rt: &SharedRuntime, enabled: bool) -> Result<(), String> {
    let mut cfg = rt.config.write().await;
    cfg.tunnel.enabled = enabled;
    cfg.save(&rt.config_path)
        .map_err(|e| format!("保存隧道自启选项失败: {e:#}"))?;
    Ok(())
}

// ---- 工作区与本地命令安全 ----

pub struct SaveMcpSecurityParams {
    pub allowed_roots: Vec<String>,
    pub allowed_hosts: Vec<String>,
    pub read_only: bool,
    pub allow_permanent_delete: bool,
    pub exec_enabled: bool,
    pub exec_mode: nexus_core::ExecMode,
    pub exec_unlimited_timeout: bool,
    pub exec_timeout_secs: u64,
    pub exec_allowed_programs: Vec<String>,
}

pub async fn save_mcp_security(
    rt: &SharedRuntime,
    req: SaveMcpSecurityParams,
) -> Result<(), String> {
    let roots: Vec<PathBuf> = req
        .allowed_roots
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect();
    if roots.is_empty() {
        return Err("allowed_roots 至少保留一个目录".to_string());
    }
    let hosts: Vec<String> = req
        .allowed_hosts
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let (security, _) = rt.config.read().await.effective_security(&rt.config_path);
    let new_guard =
        PathGuard::new(&roots, req.read_only, &security).map_err(|e| format!("{e:#}"))?;

    let updated_exec = {
        let mut cfg = rt.config.write().await;
        cfg.filesystem.allowed_roots = roots;
        cfg.filesystem.read_only = req.read_only;
        cfg.filesystem.allow_permanent_delete = req.allow_permanent_delete;
        cfg.server.allowed_hosts = hosts;
        cfg.exec.enabled = req.exec_enabled;
        cfg.exec.mode = req.exec_mode;
        if req.exec_unlimited_timeout {
            cfg.exec.default_timeout_secs = 0;
            cfg.exec.max_timeout_secs = 0;
        } else {
            let secs = req.exec_timeout_secs.clamp(1, 86_400);
            cfg.exec.default_timeout_secs = secs;
            cfg.exec.max_timeout_secs = secs.max(300);
        }
        cfg.exec.allowed_programs = req
            .exec_allowed_programs
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        cfg.save(&rt.config_path)
            .map_err(|e| format!("保存失败: {e:#}"))?;
        cfg.exec.clone()
    };

    let exec_enabled_now = updated_exec.enabled;
    let exec_mode_now = updated_exec.mode;
    {
        let mut ctx = rt.tool_ctx.write().await;
        ctx.path_guard = new_guard;
        ctx.allow_permanent_delete = req.allow_permanent_delete;
        ctx.exec = updated_exec;
    }

    if !exec_enabled_now {
        rt.exec_plugin.reject_all_approvals();
        let stopped = rt.exec_plugin.stop_all_background().await;
        if stopped > 0 {
            info!(stopped, "命令执行功能已关闭，已停止所有运行中的后台进程");
        }
    } else if exec_mode_now != nexus_core::ExecMode::Approval {
        rt.exec_plugin.reject_all_approvals();
    }

    rt.mcp_hub.notify_tools_changed();
    Ok(())
}

pub async fn reset_api_key(rt: &SharedRuntime) -> Result<String, String> {
    let new_key = generate_api_key();
    let mut cfg = rt.config.write().await;
    cfg.server.api_key = new_key.clone();
    cfg.save(&rt.config_path)
        .map_err(|e| format!("保存失败: {e:#}"))?;
    Ok(new_key)
}

// ---- 外部 MCP 聚合热管理 ----

pub async fn upsert_external_mcp(
    rt: &SharedRuntime,
    raw_id: &str,
    server_cfg: ExternalMcpServerConfig,
) -> Result<String, String> {
    let id = normalize_external_mcp_id(raw_id).map_err(|e| format!("{e:#}"))?;
    let snapshot = {
        let mut cfg = rt.config.write().await;
        cfg.mcp_servers.insert(id.clone(), server_cfg);
        cfg.save(&rt.config_path)
            .map_err(|e| format!("保存配置失败: {e:#}"))?;
        cfg.mcp_servers.clone()
    };
    rt.external_mcp.sync_config(&snapshot).await;
    Ok(id)
}

pub async fn delete_external_mcp(rt: &SharedRuntime, id: &str) -> Result<(), String> {
    let snapshot = {
        let mut cfg = rt.config.write().await;
        cfg.mcp_servers.remove(id);
        cfg.save(&rt.config_path)
            .map_err(|e| format!("保存配置失败: {e:#}"))?;
        cfg.mcp_servers.clone()
    };
    rt.external_mcp.sync_config(&snapshot).await;
    Ok(())
}

pub async fn set_external_mcp_enabled(
    rt: &SharedRuntime,
    id: &str,
    enabled: bool,
) -> Result<(), String> {
    let snapshot = {
        let mut cfg = rt.config.write().await;
        let entry = cfg
            .mcp_servers
            .get_mut(id)
            .ok_or_else(|| format!("未找到外部 MCP: {id}"))?;
        entry.enabled = enabled;
        cfg.save(&rt.config_path)
            .map_err(|e| format!("保存配置失败: {e:#}"))?;
        cfg.mcp_servers.clone()
    };
    rt.external_mcp.sync_config(&snapshot).await;
    Ok(())
}

pub async fn set_external_mcp_tool_disabled(
    rt: &SharedRuntime,
    id: &str,
    raw_tool: &str,
    disabled: bool,
) -> Result<(), String> {
    let snapshot = {
        let mut cfg = rt.config.write().await;
        let entry = cfg
            .mcp_servers
            .get_mut(id)
            .ok_or_else(|| format!("未找到外部 MCP: {id}"))?;
        if disabled {
            if !entry.disabled_tools.iter().any(|t| t == raw_tool) {
                entry.disabled_tools.push(raw_tool.to_string());
            }
        } else {
            entry.disabled_tools.retain(|t| t != raw_tool);
        }
        cfg.save(&rt.config_path)
            .map_err(|e| format!("保存配置失败: {e:#}"))?;
        cfg.mcp_servers.clone()
    };
    rt.external_mcp.sync_config(&snapshot).await;
    Ok(())
}

pub async fn import_external_mcps_json(rt: &SharedRuntime, raw_json: &str) -> Result<usize, String> {
    let imported = parse_mcp_servers_json(raw_json).map_err(|e| format!("{e:#}"))?;
    let count = imported.len();
    let snapshot = {
        let mut cfg = rt.config.write().await;
        for (id, server) in imported {
            cfg.mcp_servers.insert(id, server);
        }
        cfg.save(&rt.config_path)
            .map_err(|e| format!("保存配置失败: {e:#}"))?;
        cfg.mcp_servers.clone()
    };
    rt.external_mcp.sync_config(&snapshot).await;
    Ok(count)
}

pub async fn reconnect_external_mcp(rt: &SharedRuntime, id: &str) -> Result<(), String> {
    rt.external_mcp
        .reconnect(id)
        .await
        .map_err(|e| format!("{e:#}"))
}

// ---- OAuth 对外地址 ----

pub(crate) async fn apply_public_url(
    config: &RwLock<AppConfig>,
    config_path: &Path,
    url: &str,
) -> Result<Option<String>, String> {
    let url = url.trim().trim_end_matches('/').to_string();
    if !url.is_empty() && public_url_host(&url).is_none() {
        return Err("对外地址需要以 https:// 或 http:// 开头，例如 https://mcp.example.com".to_string());
    }
    let mut cfg = config.write().await;
    let added_host = set_public_url(&mut cfg, &url);
    cfg.save(config_path)
        .map_err(|e| format!("保存配置失败: {e:#}"))?;
    if url.is_empty() {
        info!("OAuth 对外地址已清空，OAuth 关闭");
    } else {
        info!(public_url = %url, added_host = ?added_host, "OAuth 对外地址已更新，立即生效");
    }
    Ok(added_host)
}

pub(crate) fn set_public_url(cfg: &mut AppConfig, url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    cfg.oauth.public_url = url.to_string();
    let host = public_url_host(url)?;
    let same_host = |h: &String| h.eq_ignore_ascii_case(&host);
    let was_allowed = cfg.server.allowed_hosts.iter().any(same_host);
    cfg.server
        .allowed_hosts
        .retain(|h| !same_host(h) && !is_quick_tunnel_host(h));
    cfg.server.allowed_hosts.push(host.to_string());
    (!was_allowed).then(|| host.to_string())
}

fn is_quick_tunnel_host(host: &str) -> bool {
    host.to_ascii_lowercase().ends_with(".trycloudflare.com")
}

pub(crate) fn public_url_host(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    crate::auth::extract_host(authority).map(|h| h.to_string())
}

// ---- 回收站 ----

pub async fn list_trash(rt: &SharedRuntime) -> Result<Vec<TrashEntryMeta>, String> {
    let cfg = rt.config.read().await.clone();
    let res = tokio::task::spawn_blocking(move || {
        let mgr = TrashManager::new(cfg.filesystem.trash);
        mgr.list_entries(&cfg.filesystem.allowed_roots)
    })
    .await;
    let entries = joined(res)?.map_err(|e| format!("{e:#}"))?;
    Ok(entries.into_iter().map(|(_, m)| m).collect())
}

pub async fn restore_trash(rt: &SharedRuntime, trash_id: String) -> Result<String, String> {
    let cfg = rt.config.read().await.clone();
    let res = tokio::task::spawn_blocking(move || {
        let mgr = TrashManager::new(cfg.filesystem.trash);
        mgr.restore(&trash_id, &cfg.filesystem.allowed_roots)
    })
    .await;
    let path = joined(res)?.map_err(|e| format!("{e:#}"))?;
    Ok(path.display().to_string())
}

pub async fn cleanup_trash(rt: &SharedRuntime) -> Result<usize, String> {
    let cfg = rt.config.read().await.clone();
    let res = tokio::task::spawn_blocking(move || {
        let mgr = TrashManager::new(cfg.filesystem.trash);
        mgr.cleanup(&cfg.filesystem.allowed_roots)
    })
    .await;
    joined(res)?.map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_config() -> AppConfig {
        AppConfig {
            server: nexus_core::config::ServerConfig {
                name: String::new(),
                bind: "127.0.0.1:8000".into(),
                ui_bind: "127.0.0.1:8001".into(),
                api_key: "k".into(),
                allowed_hosts: vec![
                    "127.0.0.1".into(),
                    "localhost".into(),
                    "mcp.example.com".into(),
                ],
                audit_log: None,
            },
            filesystem: AppConfig::default_generated().filesystem,
            autostart: false,
            tunnel: Default::default(),
            oauth: Default::default(),
            exec: Default::default(),
            mcp_servers: Default::default(),
        }
    }

    #[test]
    fn public_url_host_extracts_host_without_port() {
        assert_eq!(
            public_url_host("https://mcp.example.com").as_deref(),
            Some("mcp.example.com")
        );
        assert_eq!(
            public_url_host("https://mcp.example.com:8443/mcp/").as_deref(),
            Some("mcp.example.com")
        );
        assert_eq!(
            public_url_host("http://127.0.0.1:8000?x=1").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            public_url_host("http://[::1]:8000/mcp").as_deref(),
            Some("::1")
        );
        assert_eq!(public_url_host("http://[::1]").as_deref(), Some("::1"));
        assert_eq!(public_url_host("https://"), None);
        assert_eq!(public_url_host("mcp.example.com"), None);
        assert_eq!(public_url_host("https://user@mcp.example.com"), None);
    }

    #[test]
    fn setting_public_url_rotates_quick_tunnel_hosts() {
        let mut cfg = base_config();
        assert_eq!(
            set_public_url(&mut cfg, "https://first-word-pair.trycloudflare.com/").as_deref(),
            Some("first-word-pair.trycloudflare.com")
        );
        assert_eq!(
            cfg.oauth.public_url,
            "https://first-word-pair.trycloudflare.com"
        );
        assert_eq!(
            set_public_url(&mut cfg, "https://second-word-pair.trycloudflare.com").as_deref(),
            Some("second-word-pair.trycloudflare.com")
        );
        assert_eq!(
            cfg.server.allowed_hosts,
            [
                "127.0.0.1",
                "localhost",
                "mcp.example.com",
                "second-word-pair.trycloudflare.com"
            ]
        );
        assert_eq!(
            set_public_url(&mut cfg, "https://second-word-pair.trycloudflare.com"),
            None
        );
        assert_eq!(
            set_public_url(&mut cfg, "https://MCP.Example.com/"),
            None
        );
        assert!(!cfg
            .server
            .allowed_hosts
            .iter()
            .any(|h| h.contains("trycloudflare")));
        assert_eq!(cfg.server.allowed_hosts.len(), 3);
        set_public_url(&mut cfg, "");
        assert!(cfg.oauth.public_url.is_empty());
    }

    #[test]
    fn tunnel_spec_follows_config_and_rejects_incomplete_token_mode() {
        let mut cfg = base_config();
        assert!(tunnel_spec_from_config(&cfg).unwrap().is_none());

        cfg.tunnel.enabled = true;
        let quick = tunnel_spec_from_config(&cfg).unwrap().unwrap();
        assert!(matches!(&quick.mode, TunnelMode::Quick { local_url } if local_url == "http://127.0.0.1:8000"));

        cfg.tunnel.mode = "token".into();
        assert!(tunnel_spec_from_config(&cfg).unwrap_err().contains("Token"));
        cfg.tunnel.token = "  tok-1 ".into();
        cfg.tunnel.public_url = "https://mcp.example.com/".into();
        let token = tunnel_spec_from_config(&cfg).unwrap().unwrap();
        match &token.mode {
            TunnelMode::Token { token, public_url } => {
                assert_eq!(token, "tok-1");
                assert_eq!(public_url.as_deref(), Some("https://mcp.example.com"));
            }
            other => panic!("应为 token 模式: {}", other.name()),
        }
    }

    #[test]
    fn local_url_points_at_mcp_port_only() {
        assert_eq!(local_url_for_bind("127.0.0.1:8000"), "http://127.0.0.1:8000");
        assert_eq!(local_url_for_bind("0.0.0.0:8000"), "http://127.0.0.1:8000");
        assert_eq!(local_url_for_bind("[::]:8000"), "http://[::1]:8000");
        assert_eq!(local_url_for_bind("[::1]:8000"), "http://[::1]:8000");
        assert_eq!(local_url_for_bind("8000"), "http://127.0.0.1:8000");
    }

    #[test]
    fn previous_binding_only_exists_after_a_real_setup() {
        let mut cfg = base_config();
        assert!(previous_binding(&cfg).is_none());
        cfg.tunnel.cloudflare.zone_name = "example.com".into();
        cfg.tunnel.cloudflare.hostname = "mcp.example.com".into();
        assert!(previous_binding(&cfg).is_none());
        cfg.tunnel.cloudflare.tunnel_id = "tun1".into();
        cfg.tunnel.cloudflare.account_id = "acc1".into();
        cfg.tunnel.cloudflare.zone_id = "zone1".into();
        cfg.tunnel.cloudflare.api_token = "secret".into();
        let previous = previous_binding(&cfg).unwrap();
        assert_eq!(previous.hostname, "mcp.example.com");
        assert_eq!(previous.tunnel_id, "tun1");
    }
}
