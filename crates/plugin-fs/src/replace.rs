use crate::io_ops::atomic_write;
use anyhow::{anyhow, Result};
use nexus_core::trash::hash_bytes_sha256;
use nexus_core::{AccessMode, ToolContext, ToolResult};
use serde::Deserialize;
use serde_json::{json, Value};
use similar::TextDiff;
use std::fs;

#[derive(Debug, Deserialize)]
pub struct ReplaceEdit {
    pub old_text: String,
    pub new_text: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    #[serde(default = "default_one")]
    pub expected_replacements: usize,
}

fn default_one() -> usize {
    1
}

#[derive(Debug, Deserialize)]
pub struct ReplaceArgs {
    pub path: String,
    pub edits: Vec<ReplaceEdit>,
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
}

const MAX_REPLACE_BYTES: u64 = 16 * 1024 * 1024;

pub fn fs_replace(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: ReplaceArgs = serde_json::from_value(args)?;
    anyhow::ensure!(!req.edits.is_empty(), "edits 不能为空");

    let mode = if req.dry_run {
        AccessMode::Read
    } else {
        AccessMode::Write
    };
    let (abs, _) = ctx.path_guard.resolve(&req.path, None, mode)?;
    let meta = fs::metadata(&abs)?;
    if meta.is_dir() {
        return Err(anyhow!("目标是目录而非文件: {}", abs.display()));
    }
    if meta.len() > MAX_REPLACE_BYTES {
        return Err(anyhow!(
            "文件体积超过 fs_replace 单次上限（{} 字节）: {}",
            MAX_REPLACE_BYTES,
            abs.display()
        ));
    }
    let raw_bytes = fs::read(&abs)?;
    let current_sha = hash_bytes_sha256(&raw_bytes);

    if let Some(expected) = &req.expected_sha256 {
        if !expected.eq_ignore_ascii_case(&current_sha) {
            return Err(anyhow!(
                "乐观锁校验失败：文件已被外部修改。expected_sha256={}, current_sha256={}",
                expected,
                current_sha
            ));
        }
    }

    let original_str = String::from_utf8(raw_bytes)
        .map_err(|_| anyhow!("文件不是有效 UTF-8 文本: {}", abs.display()))?;
    let uses_crlf = original_str.contains("\r\n");
    let orig_lf = original_str.replace("\r\n", "\n");

    let mut working = orig_lf.clone();
    let mut total_replacements = 0usize;

    for (idx, edit) in req.edits.iter().enumerate() {
        anyhow::ensure!(!edit.old_text.is_empty(), "第 {} 项 edit 的 old_text 不能为空", idx + 1);
        let old_lf = edit.old_text.replace("\r\n", "\n");
        let new_lf = edit.new_text.replace("\r\n", "\n");

        working = apply_single_edit(&working, &old_lf, &new_lf, edit.start_line, edit.end_line, edit.expected_replacements, idx + 1)?;
        total_replacements += edit.expected_replacements;
    }

    let diff = TextDiff::from_lines(&orig_lf, &working)
        .unified_diff()
        .context_radius(3)
        .header(&abs.display().to_string(), &abs.display().to_string())
        .to_string();

    let final_content = if uses_crlf {
        working.replace('\n', "\r\n")
    } else {
        working
    };
    let final_bytes = final_content.as_bytes();
    let new_sha = hash_bytes_sha256(final_bytes);

    if !req.dry_run && orig_lf != final_content.replace("\r\n", "\n") {
        atomic_write(&abs, final_bytes)?;
    }

    ToolResult::ok_json(&json!({
        "path": abs.display().to_string(),
        "dry_run": req.dry_run,
        "changed": !diff.is_empty(),
        "replacements": total_replacements,
        "new_sha256": new_sha,
        "diff": diff,
    }))
}

fn apply_single_edit(
    content: &str,
    old_text: &str,
    new_text: &str,
    start_line: Option<usize>,
    end_line: Option<usize>,
    expected: usize,
    edit_no: usize,
) -> Result<String> {
    if start_line.is_none() && end_line.is_none() {
        let count = content.matches(old_text).count();
        if count != expected {
            return Err(anyhow!(
                "第 {edit_no} 项替换失败：预期匹配 {expected} 处，实际找到 {count} 处"
            ));
        }
        return Ok(content.replace(old_text, new_text));
    }

    // 按行号范围切片（1-based 闭区间），保留行尾换行符
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    if lines.is_empty() {
        return Err(anyhow!(
            "第 {edit_no} 项在指定行范围内替换失败：目标文件为空，无法匹配 old_text"
        ));
    }
    let total = lines.len();
    let s = start_line.unwrap_or(1).max(1);
    let e = end_line.unwrap_or(total).min(total);
    if s > e || s > total {
        return Err(anyhow!(
            "第 {edit_no} 项行范围无效：start_line={s}, end_line={e}, 文件总行数={total}"
        ));
    }

    let prefix: String = lines[..(s - 1)].concat();
    let slice: String = lines[(s - 1)..e].concat();
    let suffix: String = lines[e..].concat();

    let count = slice.matches(old_text).count();
    if count != expected {
        return Err(anyhow!(
            "第 {edit_no} 项在行 {s}..={e} 替换失败：预期匹配 {expected} 处，实际找到 {count} 处"
        ));
    }

    let replaced = slice.replace(old_text, new_text);
    Ok(format!("{prefix}{replaced}{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_core::config::{SecurityConfig, TrashConfig};
    use nexus_core::{PathGuard, TrashManager};
    use tempfile::tempdir;

    #[test]
    fn test_replace_preserves_crlf_and_checks_sha() {
        let dir = tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let file = root.join("demo.rs");
        fs::write(&file, "fn a() {\r\n    let x = 1;\r\n}\r\n").unwrap();

        let ctx = ToolContext {
            path_guard: PathGuard::new(&[root], false, &SecurityConfig::default()).unwrap(),
            trash: TrashManager::new(TrashConfig::default()),
            max_read_bytes: 1024 * 64,
            allow_permanent_delete: false,
            exec: Default::default(),
        };

        // 错误哈希应被拦截
        let err = fs_replace(
            json!({
                "path": "demo.rs",
                "expected_sha256": "deadbeef",
                "edits": [{ "old_text": "let x = 1;", "new_text": "let x = 2;" }]
            }),
            &ctx,
        );
        assert!(err.is_err());

        // 正确替换并保留 CRLF
        let ok = fs_replace(
            json!({
                "path": "demo.rs",
                "edits": [{ "old_text": "let x = 1;", "new_text": "let x = 42;" }]
            }),
            &ctx,
        )
        .unwrap();
        assert!(ok.is_error.is_none());
        let after = fs::read_to_string(&file).unwrap();
        assert_eq!(after, "fn a() {\r\n    let x = 42;\r\n}\r\n");

        // 回归：空文件带行号范围时必须返回 Err 而不能 panic
        let empty_file = dir.path().join("empty.rs");
        fs::write(&empty_file, "").unwrap();
        let empty_err = fs_replace(
            json!({
                "path": "empty.rs",
                "edits": [{ "old_text": "x", "new_text": "y", "start_line": 1, "end_line": 1 }]
            }),
            &ctx,
        );
        assert!(empty_err.is_err());
    }
}
