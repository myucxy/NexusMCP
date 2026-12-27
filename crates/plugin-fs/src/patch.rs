use crate::io_ops::atomic_write;
use anyhow::{anyhow, Result};
use nexus_core::trash::hash_bytes_sha256;
use nexus_core::{AccessMode, ToolContext, ToolResult};
use serde::Deserialize;
use serde_json::{json, Value};
use similar::TextDiff;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

/// Windows 路径不区分大小写，用于判断同文件重命名及虚拟状态键
fn path_key(p: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(p.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        p.to_path_buf()
    }
}

fn is_same_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

fn virtual_exists(vstate: &HashMap<PathBuf, Option<Vec<u8>>>, abs: &Path) -> bool {
    match vstate.get(&path_key(abs)) {
        Some(Some(_)) => true,
        Some(None) => false,
        None => abs.exists(),
    }
}

fn virtual_read_string(vstate: &HashMap<PathBuf, Option<Vec<u8>>>, abs: &Path) -> Result<String> {
    if let Some(entry) = vstate.get(&path_key(abs)) {
        match entry {
            Some(bytes) => String::from_utf8(bytes.clone())
                .map_err(|e| anyhow!("文件虚拟内容不是有效 UTF-8 {}: {e}", abs.display())),
            None => Err(anyhow!("文件已在同一补丁中被删除: {}", abs.display())),
        }
    } else {
        fs::read_to_string(abs).map_err(|e| anyhow!("读取待更新文件失败 {}: {e}", abs.display()))
    }
}

#[derive(Debug, Deserialize)]
struct ApplyPatchArgs {
    patch: String,
    base_dir: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug)]
enum PatchOp {
    Add {
        path: String,
        content: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        hunks: Vec<Hunk>,
    },
}

#[derive(Debug)]
struct Hunk {
    lines: Vec<HunkLine>,
}

#[derive(Debug)]
enum HunkLine {
    Context(String),
    Remove(String),
    Add(String),
}

enum StagedAction {
    Write {
        abs: PathBuf,
        bytes: Vec<u8>,
        diff: String,
        action: &'static str,
    },
    MoveWrite {
        from: PathBuf,
        from_root: PathBuf,
        to: PathBuf,
        bytes: Vec<u8>,
        diff: String,
    },
    Delete {
        abs: PathBuf,
        root: PathBuf,
        diff: String,
    },
}

pub fn fs_apply_patch(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: ApplyPatchArgs = serde_json::from_value(args)?;
    let ops = parse_codex_patch(&req.patch)?;
    anyhow::ensure!(!ops.is_empty(), "补丁中不包含任何文件操作");

    let base_path: Option<PathBuf> = if let Some(b) = &req.base_dir {
        let (abs_base, _) = ctx.path_guard.resolve(b, None, AccessMode::Read)?;
        Some(abs_base)
    } else {
        None
    };

    let access = if req.dry_run {
        AccessMode::Read
    } else {
        AccessMode::Write
    };

    // Phase 1: 全部在内存中校验路径与应用 hunk（维护虚拟文件状态，支持同一补丁内对同文件连续操作；任一失败则 0 落盘）
    let mut staged: Vec<StagedAction> = Vec::with_capacity(ops.len());
    let mut vstate: HashMap<PathBuf, Option<Vec<u8>>> = HashMap::new();
    for op in ops {
        match op {
            PatchOp::Add { path, content } => {
                let (abs, _) = ctx
                    .path_guard
                    .resolve(&path, base_path.as_deref(), access)?;
                if virtual_exists(&vstate, &abs) {
                    return Err(anyhow!("Add File 失败，文件已存在: {}", abs.display()));
                }
                let diff = TextDiff::from_lines("", &content)
                    .unified_diff()
                    .header("/dev/null", &abs.display().to_string())
                    .to_string();
                let bytes = content.into_bytes();
                vstate.insert(path_key(&abs), Some(bytes.clone()));
                staged.push(StagedAction::Write {
                    abs,
                    bytes,
                    diff,
                    action: "add",
                });
            }
            PatchOp::Delete { path } => {
                let (abs, root) = ctx
                    .path_guard
                    .resolve(&path, base_path.as_deref(), access)?;
                if !virtual_exists(&vstate, &abs) {
                    return Err(anyhow!("Delete File 失败，文件不存在: {}", abs.display()));
                }
                let orig = virtual_read_string(&vstate, &abs).unwrap_or_default();
                let diff = TextDiff::from_lines(orig.as_str(), "")
                    .unified_diff()
                    .header(&abs.display().to_string(), "/dev/null")
                    .to_string();
                vstate.insert(path_key(&abs), None);
                staged.push(StagedAction::Delete { abs, root, diff });
            }
            PatchOp::Update {
                path,
                move_to,
                hunks,
            } => {
                let (abs, root) = ctx
                    .path_guard
                    .resolve(&path, base_path.as_deref(), access)?;
                let raw = virtual_read_string(&vstate, &abs)?;
                let uses_crlf = raw.contains("\r\n");
                let orig_lf = raw.replace("\r\n", "\n");
                let updated_lf = apply_hunks(&orig_lf, &hunks, &abs)?;
                let diff = TextDiff::from_lines(&orig_lf, &updated_lf)
                    .unified_diff()
                    .context_radius(3)
                    .header(&abs.display().to_string(), &abs.display().to_string())
                    .to_string();
                let final_str = if uses_crlf {
                    updated_lf.replace('\n', "\r\n")
                } else {
                    updated_lf
                };
                let bytes = final_str.into_bytes();

                if let Some(target_rel) = move_to {
                    let (dst, _) = ctx
                        .path_guard
                        .resolve(&target_rel, base_path.as_deref(), access)?;
                    vstate.insert(path_key(&abs), None);
                    vstate.insert(path_key(&dst), Some(bytes.clone()));
                    staged.push(StagedAction::MoveWrite {
                        from: abs,
                        from_root: root,
                        to: dst,
                        bytes,
                        diff,
                    });
                } else {
                    vstate.insert(path_key(&abs), Some(bytes.clone()));
                    staged.push(StagedAction::Write {
                        abs,
                        bytes,
                        diff,
                        action: "update",
                    });
                }
            }
        }
    }

    // Phase 2: 提交落盘
    let mut file_reports = Vec::with_capacity(staged.len());
    let mut combined_diff = String::new();

    for item in staged {
        match item {
            StagedAction::Write {
                abs,
                bytes,
                diff,
                action,
            } => {
                combined_diff.push_str(&diff);
                let sha = hash_bytes_sha256(&bytes);
                if !req.dry_run {
                    if let Some(parent) = abs.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    atomic_write(&abs, &bytes)?;
                }
                file_reports.push(json!({
                    "path": abs.display().to_string(),
                    "action": action,
                    "new_sha256": sha,
                    "trash_id": null,
                }));
            }
            StagedAction::MoveWrite {
                from,
                from_root,
                to,
                bytes,
                diff,
            } => {
                combined_diff.push_str(&diff);
                let sha = hash_bytes_sha256(&bytes);
                let mut trash_id = None;
                if !req.dry_run {
                    if let Some(parent) = to.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    if from == to {
                        atomic_write(&to, &bytes)?;
                    } else if is_same_path(&from, &to) {
                        // Windows 大小写重命名（如 foo.rs -> Foo.rs）：写临时文件并两步改名，绝不删除/移入回收站
                        let parent = to
                            .parent()
                            .ok_or_else(|| anyhow!("无法确定目标父目录: {}", to.display()))?;
                        let mut tmp = NamedTempFile::new_in(parent)?;
                        tmp.write_all(&bytes)?;
                        tmp.flush()?;
                        let backup = NamedTempFile::new_in(parent)?.into_temp_path();
                        let backup_path = backup.to_path_buf();
                        drop(backup);
                        let moved_old = if from.exists() {
                            fs::rename(&from, &backup_path)?;
                            true
                        } else {
                            false
                        };
                        if let Err(e) = tmp.persist(&to) {
                            if moved_old {
                                let _ = fs::rename(&backup_path, &from);
                            }
                            return Err(anyhow!(
                                "大小写重命名 {} -> {} 失败: {}",
                                from.display(),
                                to.display(),
                                e.error
                            ));
                        }
                        if moved_old {
                            let _ = fs::remove_file(&backup_path);
                        }
                    } else {
                        atomic_write(&to, &bytes)?;
                        if from.exists() {
                            if ctx.trash.is_enabled() {
                                let meta =
                                    ctx.trash.move_to_trash(&from, &from_root, "fs_apply_patch")?;
                                trash_id = Some(meta.trash_id);
                            } else if ctx.allow_permanent_delete {
                                fs::remove_file(&from)?;
                            } else {
                                return Err(anyhow!(
                                    "回收站未启用且禁止硬删，无法移除 Move 源文件: {}",
                                    from.display()
                                ));
                            }
                        }
                    }
                }
                file_reports.push(json!({
                    "path": to.display().to_string(),
                    "moved_from": from.display().to_string(),
                    "action": "move_update",
                    "new_sha256": sha,
                    "trash_id": trash_id,
                }));
            }
            StagedAction::Delete { abs, root, diff } => {
                combined_diff.push_str(&diff);
                let mut trash_id = None;
                if !req.dry_run {
                    if ctx.trash.is_enabled() {
                        let meta = ctx.trash.move_to_trash(&abs, &root, "fs_apply_patch")?;
                        trash_id = Some(meta.trash_id);
                    } else if ctx.allow_permanent_delete {
                        fs::remove_file(&abs)?;
                    } else {
                        return Err(anyhow!("回收站未启用且禁止硬删，无法执行 Delete File"));
                    }
                }
                file_reports.push(json!({
                    "path": abs.display().to_string(),
                    "action": "delete",
                    "new_sha256": null,
                    "trash_id": trash_id,
                }));
            }
        }
    }

    ToolResult::ok_json(&json!({
        "applied": !req.dry_run,
        "dry_run": req.dry_run,
        "files": file_reports,
        "diff": combined_diff,
    }))
}

fn parse_codex_patch(raw: &str) -> Result<Vec<PatchOp>> {
    let normalized = raw.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();

    let start_idx = lines
        .iter()
        .position(|l| l.trim() == "*** Begin Patch")
        .ok_or_else(|| anyhow!("补丁缺少 '*** Begin Patch' 起始标记"))?;
    let end_idx = lines
        .iter()
        .rposition(|l| l.trim() == "*** End Patch")
        .ok_or_else(|| anyhow!("补丁缺少 '*** End Patch' 结束标记"))?;
    anyhow::ensure!(start_idx < end_idx, "Begin Patch 必须位于 End Patch 之前");

    let mut ops = Vec::new();
    let mut i = start_idx + 1;

    while i < end_idx {
        let line = lines[i];
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            let path = path.trim().to_string();
            i += 1;
            let mut content_lines = Vec::new();
            while i < end_idx && !lines[i].starts_with("*** ") {
                let body = lines[i]
                    .strip_prefix('+')
                    .ok_or_else(|| anyhow!("Add File 内容行必须以 '+' 开头: {}", lines[i]))?;
                content_lines.push(body);
                i += 1;
            }
            let mut content = content_lines.join("\n");
            if !content.is_empty() {
                content.push('\n');
            }
            ops.push(PatchOp::Add { path, content });
        } else if let Some(path) = line.strip_prefix("*** Delete File: ") {
            ops.push(PatchOp::Delete {
                path: path.trim().to_string(),
            });
            i += 1;
        } else if let Some(path) = line.strip_prefix("*** Update File: ") {
            let path = path.trim().to_string();
            i += 1;
            let mut move_to = None;
            if i < end_idx {
                if let Some(m) = lines[i].strip_prefix("*** Move to: ") {
                    move_to = Some(m.trim().to_string());
                    i += 1;
                }
            }
            let mut hunks = Vec::new();
            let mut current_hunk: Vec<HunkLine> = Vec::new();

            while i < end_idx && !lines[i].starts_with("*** ") {
                let l = lines[i];
                if l.starts_with("@@") {
                    if !current_hunk.is_empty() {
                        hunks.push(Hunk {
                            lines: std::mem::take(&mut current_hunk),
                        });
                    }
                } else if let Some(rest) = l.strip_prefix(' ') {
                    current_hunk.push(HunkLine::Context(rest.to_string()));
                } else if let Some(rest) = l.strip_prefix('-') {
                    current_hunk.push(HunkLine::Remove(rest.to_string()));
                } else if let Some(rest) = l.strip_prefix('+') {
                    current_hunk.push(HunkLine::Add(rest.to_string()));
                } else if l.is_empty() {
                    current_hunk.push(HunkLine::Context(String::new()));
                } else {
                    return Err(anyhow!("无法识别的补丁行: {l}"));
                }
                i += 1;
            }
            if !current_hunk.is_empty() {
                hunks.push(Hunk {
                    lines: current_hunk,
                });
            }
            ops.push(PatchOp::Update {
                path,
                move_to,
                hunks,
            });
        } else if line.trim().is_empty() {
            i += 1;
        } else {
            return Err(anyhow!("无法识别的补丁指令: {line}"));
        }
    }

    Ok(ops)
}

/// Codex 风格三级匹配：精确匹配 -> 忽略行尾空白 -> 忽略首尾空白
fn apply_hunks(original: &str, hunks: &[Hunk], path: &Path) -> Result<String> {
    let trailing_newline = original.ends_with('\n');
    let mut file_lines: Vec<String> = original.lines().map(|s| s.to_string()).collect();
    let mut cursor = 0usize;

    for (h_idx, hunk) in hunks.iter().enumerate() {
        let mut expected_old: Vec<&str> = Vec::new();
        let mut new_block: Vec<String> = Vec::new();
        for hl in &hunk.lines {
            match hl {
                HunkLine::Context(s) => {
                    expected_old.push(s.as_str());
                    new_block.push(s.clone());
                }
                HunkLine::Remove(s) => expected_old.push(s.as_str()),
                HunkLine::Add(s) => new_block.push(s.clone()),
            }
        }

        if expected_old.is_empty() {
            file_lines.extend(new_block);
            continue;
        }

        let pos = find_subslice(&file_lines, &expected_old, cursor)
            .or_else(|| find_subslice(&file_lines, &expected_old, 0))
            .ok_or_else(|| {
                anyhow!(
                    "补丁应用失败：{} 的第 {} 个 hunk 未找到匹配上下文",
                    path.display(),
                    h_idx + 1
                )
            })?;

        let end = pos + expected_old.len();
        file_lines.splice(pos..end, new_block.clone());
        cursor = pos + new_block.len();
    }

    let mut out = file_lines.join("\n");
    if trailing_newline && !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

fn find_subslice(haystack: &[String], needle: &[&str], start: usize) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    let last = haystack.len() - needle.len();
    if start > last {
        return None;
    }

    // Tier 1: exact
    for i in start..=last {
        if (0..needle.len()).all(|j| haystack[i + j] == needle[j]) {
            return Some(i);
        }
    }
    // Tier 2: trim_end
    for i in start..=last {
        if (0..needle.len()).all(|j| haystack[i + j].trim_end() == needle[j].trim_end()) {
            return Some(i);
        }
    }
    // Tier 3: trim
    for i in start..=last {
        if (0..needle.len()).all(|j| haystack[i + j].trim() == needle[j].trim()) {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_core::config::{SecurityConfig, TrashConfig};
    use nexus_core::{PathGuard, TrashManager};
    use tempfile::tempdir;

    #[test]
    fn test_two_phase_rollback_and_apply() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::write(root.join("a.txt"), "line1\nline2\nline3\n").unwrap();

        let ctx = ToolContext {
            path_guard: PathGuard::new(std::slice::from_ref(&root), false, &SecurityConfig::default()).unwrap(),
            trash: TrashManager::new(TrashConfig::default()),
            max_read_bytes: 1024 * 64,
            allow_permanent_delete: false,
            exec: Default::default(),
        };

        // 第二个文件不存在，整个补丁必须 0 落盘
        let bad_patch = "\
*** Begin Patch
*** Update File: a.txt
@@
 line1
-line2
+LINE2_NEW
 line3
*** Update File: missing.txt
@@
-foo
+bar
*** End Patch";
        assert!(fs_apply_patch(json!({ "patch": bad_patch }), &ctx).is_err());
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "line1\nline2\nline3\n");

        // 合法多文件补丁（更新 + 新增）
        let good_patch = "\
*** Begin Patch
*** Update File: a.txt
@@
 line1
-line2
+LINE2_NEW
 line3
*** Add File: b.txt
+hello codex
*** End Patch";
        let res = fs_apply_patch(json!({ "patch": good_patch }), &ctx).unwrap();
        assert!(res.is_error.is_none());
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "line1\nLINE2_NEW\nline3\n");
        assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "hello codex\n");
    }

    #[test]
    fn test_multi_op_same_file_and_case_only_rename() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::write(root.join("foo.txt"), "alpha\nbeta\ngamma\n").unwrap();

        let ctx = ToolContext {
            path_guard: PathGuard::new(std::slice::from_ref(&root), false, &SecurityConfig::default()).unwrap(),
            trash: TrashManager::new(TrashConfig::default()),
            max_read_bytes: 1024 * 64,
            allow_permanent_delete: false,
            exec: Default::default(),
        };

        // 同一补丁对同一文件连续更新 + 大小写重命名
        let patch = "\
*** Begin Patch
*** Update File: foo.txt
@@
 alpha
-beta
+BETA
 gamma
*** Update File: foo.txt
*** Move to: Foo.txt
@@
 BETA
-gamma
+GAMMA
*** End Patch";
        let res = fs_apply_patch(json!({ "patch": patch }), &ctx).unwrap();
        assert!(res.is_error.is_none());
        let renamed = root.join("Foo.txt");
        assert!(renamed.exists(), "大小写重命名后文件必须存在，不能被误删");
        assert_eq!(
            fs::read_to_string(&renamed).unwrap(),
            "alpha\nBETA\nGAMMA\n"
        );
    }
}
