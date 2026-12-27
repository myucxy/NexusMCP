use anyhow::{anyhow, Result};
use globset::GlobBuilder;
use ignore::WalkBuilder;
use nexus_core::{AccessMode, ToolContext, ToolResult};
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs;

#[derive(Deserialize)]
struct ListDirArgs {
    #[serde(default = "default_dot")]
    path: String,
    #[serde(default = "default_depth")]
    max_depth: usize,
    #[serde(default = "default_entries")]
    max_entries: usize,
}

fn default_dot() -> String {
    ".".to_string()
}
fn default_depth() -> usize {
    2
}
fn default_entries() -> usize {
    200
}

pub fn list_dir(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: ListDirArgs = serde_json::from_value(args)?;
    let (abs, root) = ctx.path_guard.resolve(&req.path, None, AccessMode::Read)?;
    if !abs.is_dir() {
        return Err(anyhow!("目标不是目录: {}", abs.display()));
    }

    let mut entries = Vec::new();
    let mut truncated = false;

    let guard = ctx.path_guard.clone();
    let root_for_filter = root.clone();
    let abs_for_filter = abs.clone();
    let walker = WalkBuilder::new(&abs)
        .max_depth(Some(req.max_depth))
        .hidden(false)
        .git_ignore(true)
        .filter_entry(move |entry| {
            let p = entry.path();
            p == abs_for_filter || !guard.is_read_denied(p, &root_for_filter)
        })
        .build();

    for item in walker.flatten() {
        let p = item.path();
        if p == abs {
            continue;
        }
        if ctx.path_guard.is_read_denied(p, &root) {
            continue;
        }
        if entries.len() >= req.max_entries {
            truncated = true;
            break;
        }
        let rel = p.strip_prefix(&abs).unwrap_or(p);
        let is_dir = p.is_dir();
        entries.push(json!({
            "path": rel.to_string_lossy().replace('\\', "/"),
            "is_dir": is_dir,
            "size_bytes": if is_dir { Value::Null } else { json!(fs::metadata(p).map(|m| m.len()).unwrap_or(0)) }
        }));
    }

    ToolResult::ok_json(&json!({
        "root": abs.display().to_string(),
        "truncated": truncated,
        "entries": entries,
    }))
}

#[derive(Deserialize)]
struct SearchArgs {
    #[serde(default = "default_dot")]
    path: String,
    query: String,
    #[serde(default = "default_mode")]
    mode: String,
    #[serde(default)]
    is_regex: bool,
    file_glob: Option<String>,
    #[serde(default = "default_max_results")]
    max_results: usize,
}

fn default_mode() -> String {
    "content".to_string()
}
fn default_max_results() -> usize {
    100
}

pub fn search_files(args: Value, ctx: &ToolContext) -> Result<ToolResult> {
    let req: SearchArgs = serde_json::from_value(args)?;
    let (abs, root) = ctx.path_guard.resolve(&req.path, None, AccessMode::Read)?;

    let file_matcher = if let Some(g) = &req.file_glob {
        Some(
            GlobBuilder::new(g)
                .case_insensitive(cfg!(windows))
                .build()?
                .compile_matcher(),
        )
    } else {
        None
    };

    let guard = ctx.path_guard.clone();
    let root_for_filter = root.clone();
    let abs_for_filter = abs.clone();
    let walker = WalkBuilder::new(&abs)
        .hidden(false)
        .git_ignore(true)
        .filter_entry(move |entry| {
            let p = entry.path();
            p == abs_for_filter || !guard.is_read_denied(p, &root_for_filter)
        })
        .build();

    let mut matches = Vec::new();
    let mut truncated = false;

    if req.mode == "filename" {
        let query_glob = GlobBuilder::new(&req.query)
            .case_insensitive(cfg!(windows))
            .build()?
            .compile_matcher();

        for entry in walker.flatten() {
            let p = entry.path();
            if p == abs || ctx.path_guard.is_read_denied(p, &root) {
                continue;
            }
            let rel = p
                .strip_prefix(&abs)
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/");
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();

            if query_glob.is_match(&rel) || query_glob.is_match(&name) {
                if matches.len() >= req.max_results {
                    truncated = true;
                    break;
                }
                matches.push(json!({ "path": rel, "is_dir": p.is_dir() }));
            }
        }
    } else {
        let pattern = if req.is_regex {
            req.query.clone()
        } else {
            regex::escape(&req.query)
        };
        let re = RegexBuilder::new(&pattern).case_insensitive(false).build()?;

        'outer: for entry in walker.flatten() {
            let p = entry.path();
            if !p.is_file() || ctx.path_guard.is_read_denied(p, &root) {
                continue;
            }
            let rel = p
                .strip_prefix(&abs)
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/");

            if let Some(m) = &file_matcher {
                if !m.is_match(&rel)
                    && !p
                        .file_name()
                        .map(|n| m.is_match(n))
                        .unwrap_or(false)
                {
                    continue;
                }
            }

            let Ok(meta) = fs::metadata(p) else { continue };
            if meta.len() > 2 * 1024 * 1024 {
                continue;
            }
            let Ok(raw) = fs::read(p) else { continue };
            if raw.iter().take(4096).any(|&b| b == 0) {
                continue;
            }
            let text = String::from_utf8_lossy(&raw);
            for (idx, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    if matches.len() >= req.max_results {
                        truncated = true;
                        break 'outer;
                    }
                    matches.push(json!({
                        "path": rel,
                        "line": idx + 1,
                        "text": line.chars().take(240).collect::<String>(),
                    }));
                }
            }
        }
    }

    ToolResult::ok_json(&json!({
        "mode": req.mode,
        "truncated": truncated,
        "count": matches.len(),
        "matches": matches,
    }))
}
