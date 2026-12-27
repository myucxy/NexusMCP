use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use nexus_core::trash::{hash_bytes_sha256, hash_file_sha256};
use nexus_core::{AccessMode, ToolContext, ToolResult};
use serde::Deserialize;
use serde_json::{json, Value};
use similar::TextDiff;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

pub use nexus_core::atomic_write;

/// 超过该体积的大文件在分页读取时不整文件加载计算 SHA-256，避免内存暴涨
const MAX_HASH_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct ReadFileArgs {
    path: String,
    start_line: Option<usize>,
    end_line: Option<usize>,
}

pub fn read_file(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: ReadFileArgs = serde_json::from_value(args)?;
    let (abs, _) = ctx.path_guard.resolve(&req.path, None, AccessMode::Read)?;
    let meta = fs::metadata(&abs)?;
    if meta.is_dir() {
        return Err(anyhow!("目标是目录而非文件: {}", abs.display()));
    }

    // 先嗅探前 8 KB，拦截二进制文件，避免对超大二进制文件整文件读入内存
    {
        let mut f = File::open(&abs)?;
        let mut probe = [0u8; 8192];
        let n = f.read(&mut probe)?;
        if probe[..n].contains(&0) {
            return Err(anyhow!("检测到二进制文件，拒绝作为文本读取: {}", abs.display()));
        }
    }

    let start = req.start_line.unwrap_or(1).max(1);
    let requested_end = req.end_line;

    let mut out = String::new();
    let mut truncated = false;
    let mut total_lines = 0usize;
    let mut actual_end = 0usize;

    // 逐行流式读取，大文件只读取需要的行区间并限制返回字节数
    let mut reader = BufReader::new(File::open(&abs)?);
    let mut raw_line = Vec::new();
    loop {
        raw_line.clear();
        let n = reader.read_until(b'\n', &mut raw_line)?;
        if n == 0 {
            break;
        }
        total_lines += 1;
        if total_lines < start {
            continue;
        }
        if let Some(end_limit) = requested_end {
            if total_lines > end_limit {
                if meta.len() > MAX_HASH_BYTES {
                    // 超大文件到达请求结束行后不再继续扫描全文件
                    break;
                }
                continue;
            }
        }
        if truncated {
            if meta.len() > MAX_HASH_BYTES {
                break;
            }
            continue;
        }
        if raw_line.last() == Some(&b'\n') {
            raw_line.pop();
            if raw_line.last() == Some(&b'\r') {
                raw_line.pop();
            }
        }
        let line = String::from_utf8_lossy(&raw_line);
        let formatted = format!("{total_lines:>5} | {line}\n");
        if out.len() + formatted.len() > ctx.max_read_bytes {
            truncated = true;
            if meta.len() > MAX_HASH_BYTES {
                break;
            }
            continue;
        }
        out.push_str(&formatted);
        actual_end = total_lines;
    }

    let sha256 = if meta.len() <= MAX_HASH_BYTES {
        Some(hash_file_sha256(&abs)?)
    } else {
        None
    };

    let end = if actual_end > 0 {
        actual_end
    } else {
        requested_end.unwrap_or(total_lines).min(total_lines)
    };

    ToolResult::ok_json(&json!({
        "path": abs.display().to_string(),
        "total_lines": total_lines,
        "start_line": start,
        "end_line": end,
        "truncated": truncated,
        "sha256": sha256,
        "content": out,
    }))
}

#[derive(Deserialize)]
struct ReadMultipleArgs {
    paths: Vec<String>,
}

pub fn read_multiple(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: ReadMultipleArgs = serde_json::from_value(args)?;
    let mut items = Vec::with_capacity(req.paths.len());
    for p in req.paths {
        match ctx.path_guard.resolve(&p, None, AccessMode::Read) {
            Ok((abs, _)) => match fs::metadata(&abs) {
                Ok(meta) if meta.is_dir() => items.push(json!({
                    "path": abs.display().to_string(),
                    "error": "目标是目录而非文件"
                })),
                Ok(meta) if meta.len() > ctx.max_read_bytes as u64 => items.push(json!({
                    "path": abs.display().to_string(),
                    "error": format!("文件超过最大读取限制 {} 字节，请改用 fs_read_file 分页读取", ctx.max_read_bytes)
                })),
                Ok(_) => match fs::read(&abs) {
                    Ok(bytes) => {
                        if bytes.len() > ctx.max_read_bytes {
                            items.push(json!({
                                "path": abs.display().to_string(),
                                "error": format!("文件超过最大读取限制 {} 字节，请改用 fs_read_file 分页读取", ctx.max_read_bytes)
                            }));
                        } else if bytes.iter().take(4096).any(|&b| b == 0) {
                            items.push(json!({
                                "path": abs.display().to_string(),
                                "error": "二进制文件，跳过文本读取"
                            }));
                        } else {
                            items.push(json!({
                                "path": abs.display().to_string(),
                                "sha256": hash_bytes_sha256(&bytes),
                                "content": String::from_utf8_lossy(&bytes)
                            }));
                        }
                    }
                    Err(e) => items.push(json!({ "path": p, "error": e.to_string() })),
                },
                Err(e) => items.push(json!({ "path": p, "error": e.to_string() })),
            },
            Err(e) => items.push(json!({ "path": p, "error": e.to_string() })),
        }
    }
    ToolResult::ok_json(&json!({ "files": items }))
}

#[derive(Deserialize)]
struct PathOnlyArgs {
    path: String,
}

pub fn file_info(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: PathOnlyArgs = serde_json::from_value(args)?;
    let (abs, _) = ctx.path_guard.resolve(&req.path, None, AccessMode::Read)?;
    let meta = fs::metadata(&abs)?;
    let modified: Option<String> = meta
        .modified()
        .ok()
        .map(|t| DateTime::<Utc>::from(t).to_rfc3339());
    let sha256 = if meta.is_file() && meta.len() <= 16 * 1024 * 1024 {
        Some(hash_file_sha256(&abs)?)
    } else {
        None
    };

    ToolResult::ok_json(&json!({
        "path": abs.display().to_string(),
        "is_file": meta.is_file(),
        "is_dir": meta.is_dir(),
        "size_bytes": meta.len(),
        "readonly": meta.permissions().readonly(),
        "modified_at": modified,
        "sha256": sha256,
    }))
}

#[derive(Deserialize)]
struct WriteFileArgs {
    path: String,
    content: String,
    #[serde(default = "default_true")]
    create_parents: bool,
    #[serde(default = "default_true")]
    overwrite: bool,
}

fn default_true() -> bool {
    true
}

pub fn write_file(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: WriteFileArgs = serde_json::from_value(args)?;
    let (abs, _) = ctx.path_guard.resolve(&req.path, None, AccessMode::Write)?;
    if abs.exists() && !req.overwrite {
        return Err(anyhow!("文件已存在且 overwrite = false: {}", abs.display()));
    }
    if let Some(parent) = abs.parent() {
        if !parent.exists() {
            if req.create_parents {
                fs::create_dir_all(parent)?;
            } else {
                return Err(anyhow!("父目录不存在: {}", parent.display()));
            }
        }
    }
    let bytes = req.content.as_bytes();
    atomic_write(&abs, bytes)?;
    ToolResult::ok_json(&json!({
        "path": abs.display().to_string(),
        "bytes_written": bytes.len(),
        "sha256": hash_bytes_sha256(bytes),
    }))
}

pub fn mkdir(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: PathOnlyArgs = serde_json::from_value(args)?;
    let (abs, _) = ctx.path_guard.resolve(&req.path, None, AccessMode::Write)?;
    fs::create_dir_all(&abs)?;
    ToolResult::ok_json(&json!({
        "created": abs.display().to_string()
    }))
}

#[derive(Deserialize)]
struct DiffArgs {
    path_a: String,
    path_b: Option<String>,
    proposed_content: Option<String>,
}

pub fn diff_files(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: DiffArgs = serde_json::from_value(args)?;
    let (abs_a, _) = ctx.path_guard.resolve(&req.path_a, None, AccessMode::Read)?;
    ensure_diff_size(&abs_a)?;
    let text_a = fs::read_to_string(&abs_a)?.replace("\r\n", "\n");

    let (label_b, text_b) = if let Some(pb) = req.path_b {
        let (abs_b, _) = ctx.path_guard.resolve(&pb, None, AccessMode::Read)?;
        ensure_diff_size(&abs_b)?;
        (
            abs_b.display().to_string(),
            fs::read_to_string(&abs_b)?.replace("\r\n", "\n"),
        )
    } else if let Some(proposed) = req.proposed_content {
        ("proposed".to_string(), proposed.replace("\r\n", "\n"))
    } else {
        return Err(anyhow!("必须提供 path_b 或 proposed_content 之一"));
    };

    let diff = TextDiff::from_lines(&text_a, &text_b)
        .unified_diff()
        .context_radius(3)
        .header(&abs_a.display().to_string(), &label_b)
        .to_string();

    ToolResult::ok_json(&json!({
        "has_changes": !diff.is_empty(),
        "diff": diff,
    }))
}

#[derive(Deserialize)]
struct MoveArgs {
    source: String,
    destination: String,
    #[serde(default)]
    overwrite: bool,
}

pub fn move_entry(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: MoveArgs = serde_json::from_value(args)?;
    let (src, src_root) = ctx.path_guard.resolve(&req.source, None, AccessMode::Write)?;
    let (dst, dst_root) = ctx
        .path_guard
        .resolve(&req.destination, None, AccessMode::Write)?;

    if !src.exists() {
        return Err(anyhow!("源路径不存在: {}", src.display()));
    }
    // 无论同盘还是跨盘，移动目录前均递归校验子树，防止通过重命名父目录绕过绝对路径黑名单
    if src.is_dir() {
        ensure_tree_movable(&src, &src_root, ctx)?;
    }

    let same_case_insensitive = {
        #[cfg(windows)]
        {
            src.to_string_lossy().eq_ignore_ascii_case(&dst.to_string_lossy())
        }
        #[cfg(not(windows))]
        {
            src == dst
        }
    };

    if dst.exists() && !same_case_insensitive {
        if !req.overwrite {
            return Err(anyhow!("目标已存在且 overwrite = false: {}", dst.display()));
        }
        // Windows 上 fs::rename 不覆盖已存在目标，先安全移走目标（优先进回收站）
        if dst.is_dir() {
            ensure_tree_movable(&dst, &dst_root, ctx)?;
        }
        if ctx.trash.is_enabled() {
            ctx.trash.move_to_trash(&dst, &dst_root, "fs_move_overwrite")?;
        } else if ctx.allow_permanent_delete {
            if dst.is_dir() {
                fs::remove_dir_all(&dst)?;
            } else {
                fs::remove_file(&dst)?;
            }
        } else {
            return Err(anyhow!(
                "目标已存在，且回收站已禁用、禁止物理删除，无法覆盖: {}",
                dst.display()
            ));
        }
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Err(err) = fs::rename(&src, &dst) {
        // 跨盘符/跨文件系统移动降级为复制 + 删除；逐项校验黑名单，防止借目录跨盘移动偷渡受保护文件
        let is_cross_device = err.raw_os_error() == Some(17) || err.raw_os_error() == Some(18);
        if !is_cross_device {
            return Err(err.into());
        }
        copy_recursive(&src, &dst, &src_root, ctx)?;
        if src.is_dir() {
            fs::remove_dir_all(&src)?;
        } else {
            fs::remove_file(&src)?;
        }
    }
    ToolResult::ok_json(&json!({
        "moved_from": src.display().to_string(),
        "moved_to": dst.display().to_string(),
    }))
}

fn ensure_diff_size(path: &Path) -> Result<()> {
    let meta = fs::metadata(path)?;
    if meta.is_dir() {
        return Err(anyhow!("目标是目录而非文件: {}", path.display()));
    }
    if meta.len() > MAX_HASH_BYTES {
        return Err(anyhow!(
            "文件体积超过 fs_diff 上限（{} 字节）: {}",
            MAX_HASH_BYTES,
            path.display()
        ));
    }
    Ok(())
}

fn ensure_tree_movable(dir: &Path, root: &Path, ctx: &ToolContext) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if ctx.path_guard.is_read_denied(&p, root) {
            return Err(anyhow!(
                "移动被拦截：目录包含受黑名单保护的路径 {}",
                p.display()
            ));
        }
        let meta = fs::symlink_metadata(&p)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            ensure_tree_movable(&p, root, ctx)?;
        }
    }
    Ok(())
}

fn copy_recursive(src: &Path, dst: &Path, src_root: &Path, ctx: &ToolContext) -> Result<()> {
    if ctx.path_guard.is_read_denied(src, src_root) {
        return Err(anyhow!(
            "跨卷移动被拦截：源目录包含受黑名单保护的文件 {}",
            src.display()
        ));
    }
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        return Err(anyhow!(
            "跨卷移动被拦截：拒绝递归复制符号链接 {}",
            src.display()
        ));
    }
    if meta.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()), src_root, ctx)?;
        }
    } else {
        fs::copy(src, dst)?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct DeleteArgs {
    path: String,
    #[serde(default)]
    permanent: bool,
}

pub fn delete_entry(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: DeleteArgs = serde_json::from_value(args)?;
    let (abs, root) = ctx.path_guard.resolve(&req.path, None, AccessMode::Write)?;
    if !abs.exists() {
        return Err(anyhow!("目标不存在: {}", abs.display()));
    }
    if req.permanent {
        if !ctx.allow_permanent_delete {
            return Err(anyhow!(
                "服务端已禁止物理永久删除（allow_permanent_delete = false），请移除 permanent 参数以移入 .mcp_trash"
            ));
        }
        if abs.is_dir() {
            fs::remove_dir_all(&abs)?;
        } else {
            fs::remove_file(&abs)?;
        }
        return ToolResult::ok_json(&json!({
            "deleted": abs.display().to_string(),
            "permanent": true,
            "trash_id": null,
        }));
    }

    if !ctx.trash.is_enabled() {
        return Err(anyhow!("回收站已禁用且未允许物理删除，操作被拒绝"));
    }

    let meta = ctx.trash.move_to_trash(&abs, &root, "fs_delete")?;
    ToolResult::ok_json(&json!({
        "deleted": abs.display().to_string(),
        "permanent": false,
        "trash_id": meta.trash_id,
    }))
}

pub fn trash_list(_args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let entries = ctx.trash.list_entries(ctx.path_guard.allowed_roots())?;
    let items: Vec<_> = entries.into_iter().map(|(_, meta)| meta).collect();
    ToolResult::ok_json(&json!({
        "count": items.len(),
        "items": items,
    }))
}

#[derive(Deserialize)]
struct TrashRestoreArgs {
    trash_id: String,
}

pub fn trash_restore(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: TrashRestoreArgs = serde_json::from_value(args)?;
    let restored = ctx.trash.restore_checked(
        &req.trash_id,
        ctx.path_guard.allowed_roots(),
        |original_path| {
            ctx.path_guard
                .resolve(&original_path.to_string_lossy(), None, AccessMode::Write)
                .map(|_| ())
        },
    )?;
    ToolResult::ok_json(&json!({
        "trash_id": req.trash_id,
        "restored_to": restored.display().to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_core::config::{SecurityConfig, TrashConfig};
    use nexus_core::{PathGuard, TrashManager};
    use tempfile::tempdir;

    #[test]
    fn move_blocks_dir_containing_denied_file_and_supports_overwrite() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let secret_dir = root.join("app");
        fs::create_dir_all(&secret_dir).unwrap();
        fs::write(secret_dir.join(".env"), "SECRET=1").unwrap();

        let ctx = ToolContext {
            path_guard: PathGuard::new(std::slice::from_ref(&root), false, &SecurityConfig::default())
                .unwrap(),
            trash: TrashManager::new(TrashConfig::default()),
            max_read_bytes: 64 * 1024,
            allow_permanent_delete: false,
            exec: Default::default(),
        };

        // 同盘移动包含黑名单文件的目录必须被拦截
        assert!(move_entry(
            json!({ "source": "app", "destination": "app_moved" }),
            &ctx
        )
        .is_err());

        // overwrite = true 时能覆盖已存在目标文件
        fs::write(root.join("a.txt"), "new").unwrap();
        fs::write(root.join("b.txt"), "old").unwrap();
        assert!(move_entry(
            json!({ "source": "a.txt", "destination": "b.txt", "overwrite": true }),
            &ctx
        )
        .is_ok());
        assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "new");
    }

    #[test]
    fn trash_restore_enforces_path_guard_on_original_path() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let target = root.join("secret.txt");
        fs::write(&target, "data").unwrap();

        let trash = TrashManager::new(TrashConfig::default());
        let meta = trash.move_to_trash(&target, &root, "fs_delete").unwrap();

        // 模拟恢复时该文件已被加入黑名单
        let security = SecurityConfig {
            extra_deny_read_write: vec!["**/secret.txt".to_string()],
            ..Default::default()
        };
        let ctx = ToolContext {
            path_guard: PathGuard::new(std::slice::from_ref(&root), false, &security).unwrap(),
            trash,
            max_read_bytes: 64 * 1024,
            allow_permanent_delete: false,
            exec: Default::default(),
        };

        assert!(trash_restore(json!({ "trash_id": meta.trash_id }), &ctx).is_err());
        assert!(!target.exists(), "命中黑名单时不得恢复到磁盘");
    }
}
