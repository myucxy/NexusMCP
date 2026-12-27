pub mod io_ops;
pub mod patch;
pub mod replace;
pub mod search;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use nexus_core::{ToolAnnotations, ToolContext, ToolDefinition, ToolPlugin, ToolResult};
use serde_json::{json, Value};

pub struct FsPlugin;

impl FsPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for FsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ToolPlugin for FsPlugin {
    fn namespace(&self) -> &str {
        "fs"
    }

    fn list_tools(&self) -> Vec<ToolDefinition> {
        vec![
            ToolDefinition {
                name: "fs_read_file".into(),
                description: "按行号分页读取文件内容（带行号、最大字节保护与 SHA-256 哈希）。".into(),
                annotations: Some(ToolAnnotations::read_only("读取文件")),
                input_schema: json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string" },
                        "start_line": { "type": "integer", "minimum": 1 },
                        "end_line": { "type": "integer", "minimum": 1 }
                    }
                }),
            },
            ToolDefinition {
                name: "fs_read_multiple".into(),
                description: "单次批量读取多个文本文件，减少远程调用往返次数。".into(),
                annotations: Some(ToolAnnotations::read_only("批量读取文件")),
                input_schema: json!({
                    "type": "object",
                    "required": ["paths"],
                    "properties": {
                        "paths": { "type": "array", "items": { "type": "string" }, "minItems": 1 }
                    }
                }),
            },
            ToolDefinition {
                name: "fs_file_info".into(),
                description: "获取文件或目录元信息（大小、修改时间、只读状态、SHA-256 哈希）。".into(),
                annotations: Some(ToolAnnotations::read_only("查看文件信息")),
                input_schema: json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string" }
                    }
                }),
            },
            ToolDefinition {
                name: "fs_write_file".into(),
                description: "原子写入文件（同目录临时文件 + rename），支持自动创建父目录与覆盖保护。".into(),
                annotations: Some(ToolAnnotations::write("写入文件", true, true)),
                input_schema: json!({
                    "type": "object",
                    "required": ["path", "content"],
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" },
                        "create_parents": { "type": "boolean", "default": true },
                        "overwrite": { "type": "boolean", "default": true }
                    }
                }),
            },
            ToolDefinition {
                name: "fs_mkdir".into(),
                description: "递归创建目录。".into(),
                annotations: Some(ToolAnnotations::write("创建目录", false, true)),
                input_schema: json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string" }
                    }
                }),
            },
            ToolDefinition {
                name: "fs_replace".into(),
                description: "在单个文件内执行一处或多处精确文本块替换（对齐 agy 风格，支持行号消歧、命中次数强校验、SHA-256 乐观锁、CRLF 保真与 dry_run）。".into(),
                annotations: Some(ToolAnnotations::write("精确替换文本", true, false)),
                input_schema: json!({
                    "type": "object",
                    "required": ["path", "edits"],
                    "properties": {
                        "path": { "type": "string" },
                        "edits": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "required": ["old_text", "new_text"],
                                "properties": {
                                    "old_text": { "type": "string" },
                                    "new_text": { "type": "string" },
                                    "start_line": { "type": "integer", "minimum": 1 },
                                    "end_line": { "type": "integer", "minimum": 1 },
                                    "expected_replacements": { "type": "integer", "minimum": 1, "default": 1 }
                                }
                            }
                        },
                        "expected_sha256": { "type": "string" },
                        "dry_run": { "type": "boolean", "default": false }
                    }
                }),
            },
            ToolDefinition {
                name: "fs_apply_patch".into(),
                description: "使用 Codex 风格的统一补丁语法（*** Begin Patch ... *** End Patch），两阶段原子化新增、修改、移动或删除多个文件。".into(),
                annotations: Some(ToolAnnotations::write("应用多文件补丁", true, false)),
                input_schema: json!({
                    "type": "object",
                    "required": ["patch"],
                    "properties": {
                        "patch": { "type": "string" },
                        "base_dir": { "type": "string" },
                        "dry_run": { "type": "boolean", "default": false }
                    }
                }),
            },
            ToolDefinition {
                name: "fs_diff".into(),
                description: "对比两个文件，或对比磁盘文件与拟写入文本，返回标准 Unified Diff。".into(),
                annotations: Some(ToolAnnotations::read_only("对比文件差异")),
                input_schema: json!({
                    "type": "object",
                    "required": ["path_a"],
                    "properties": {
                        "path_a": { "type": "string" },
                        "path_b": { "type": "string" },
                        "proposed_content": { "type": "string" }
                    }
                }),
            },
            ToolDefinition {
                name: "fs_move".into(),
                description: "移动或重命名文件/目录（支持跨盘符降级复制+删除）。".into(),
                annotations: Some(ToolAnnotations::write("移动或重命名", true, false)),
                input_schema: json!({
                    "type": "object",
                    "required": ["source", "destination"],
                    "properties": {
                        "source": { "type": "string" },
                        "destination": { "type": "string" },
                        "overwrite": { "type": "boolean", "default": false }
                    }
                }),
            },
            ToolDefinition {
                name: "fs_delete".into(),
                description: "删除文件或目录（默认原子移入 .mcp_trash 回收站并返回 trash_id）。".into(),
                annotations: Some(ToolAnnotations::write("删除文件或目录", true, false)),
                input_schema: json!({
                    "type": "object",
                    "required": ["path"],
                    "properties": {
                        "path": { "type": "string" },
                        "permanent": { "type": "boolean", "default": false }
                    }
                }),
            },
            ToolDefinition {
                name: "fs_trash_list".into(),
                description: "列出 .mcp_trash 回收站中可恢复的已删除文件记录。".into(),
                annotations: Some(ToolAnnotations::read_only("列出回收站")),
                input_schema: json!({
                    "type": "object",
                    "properties": {}
                }),
            },
            ToolDefinition {
                name: "fs_trash_restore".into(),
                description: "按 trash_id 从 .mcp_trash 回收站恢复已删除的文件或目录到原路径。".into(),
                annotations: Some(ToolAnnotations::write("从回收站恢复", false, false)),
                input_schema: json!({
                    "type": "object",
                    "required": ["trash_id"],
                    "properties": {
                        "trash_id": { "type": "string" }
                    }
                }),
            },
            ToolDefinition {
                name: "fs_list_dir".into(),
                description: "列出目录内容或受控深度的目录树（自动遵守 .gitignore 与黑名单）。".into(),
                annotations: Some(ToolAnnotations::read_only("列出目录")),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "default": "." },
                        "max_depth": { "type": "integer", "minimum": 1, "default": 2 },
                        "max_entries": { "type": "integer", "minimum": 1, "default": 200 }
                    }
                }),
            },
            ToolDefinition {
                name: "fs_search".into(),
                description: "基于 ripgrep 同源引擎高速搜索文件名（glob）或文件内容（正则/字面量）。".into(),
                annotations: Some(ToolAnnotations::read_only("搜索文件与内容")),
                input_schema: json!({
                    "type": "object",
                    "required": ["query"],
                    "properties": {
                        "path": { "type": "string", "default": "." },
                        "query": { "type": "string" },
                        "mode": { "type": "string", "enum": ["content", "filename"], "default": "content" },
                        "is_regex": { "type": "boolean", "default": false },
                        "file_glob": { "type": "string" },
                        "max_results": { "type": "integer", "minimum": 1, "default": 100 }
                    }
                }),
            },
        ]
    }

    async fn call_tool(&self, name: &str, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let name = name.to_string();
        let ctx = ctx.clone();
        let res = tokio::task::spawn_blocking(move || match name.as_str() {
            "fs_read_file" => io_ops::read_file(args, &ctx),
            "fs_read_multiple" => io_ops::read_multiple(args, &ctx),
            "fs_file_info" => io_ops::file_info(args, &ctx),
            "fs_write_file" => io_ops::write_file(args, &ctx),
            "fs_mkdir" => io_ops::mkdir(args, &ctx),
            "fs_replace" => replace::fs_replace(args, &ctx),
            "fs_apply_patch" => patch::fs_apply_patch(args, &ctx),
            "fs_diff" => io_ops::diff_files(args, &ctx),
            "fs_move" => io_ops::move_entry(args, &ctx),
            "fs_delete" => io_ops::delete_entry(args, &ctx),
            "fs_trash_list" => io_ops::trash_list(args, &ctx),
            "fs_trash_restore" => io_ops::trash_restore(args, &ctx),
            "fs_list_dir" => search::list_dir(args, &ctx),
            "fs_search" => search::search_files(args, &ctx),
            other => Err(anyhow!("未知 fs 工具: {other}")),
        })
        .await
        .map_err(|e| anyhow!("文件工具后台任务异常: {e}"))?;

        match res {
            Ok(tool_res) => Ok(tool_res),
            Err(err) => Ok(ToolResult::err_text(format!("{err:#}"))),
        }
    }
}
