pub mod config;
pub mod path_guard;
pub mod plugin;
pub mod process_guard;
pub mod trash;

pub use config::{
    parse_mcp_servers_json, AppConfig, ExecConfig, ExecMode, ExternalMcpServerConfig,
    ExternalMcpTransport, OAuthConfig, TunnelConfig,
};
pub use path_guard::{AccessMode, PathGuard};
pub use plugin::{
    ToolAnnotations, ToolContent, ToolContext, ToolDefinition, ToolPlugin, ToolRegistry, ToolResult,
};
pub use trash::{TrashEntryMeta, TrashManager};

/// 同目录临时文件 + rename 原子写入
pub fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    use anyhow::{anyhow, Context};
    use std::io::Write;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => std::path::Path::new("."),
    };
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("在 {} 创建临时文件失败", parent.display()))?;
    tmp.write_all(bytes)?;
    tmp.flush()?;
    tmp.persist(path)
        .map_err(|e| anyhow!("原子替换 {} 失败: {}", path.display(), e.error))?;
    Ok(())
}
