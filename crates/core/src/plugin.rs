use crate::config::ExecConfig;
use crate::path_guard::PathGuard;
use crate::trash::TrashManager;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

/// MCP 工具行为注解（客户端据此区分只读与破坏性操作）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

impl ToolAnnotations {
    pub fn read_only(title: impl Into<String>) -> Self {
        Self {
            title: Some(title.into()),
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        }
    }

    pub fn write(title: impl Into<String>, destructive: bool, idempotent: bool) -> Self {
        Self {
            title: Some(title.into()),
            read_only_hint: Some(false),
            destructive_hint: Some(destructive),
            idempotent_hint: Some(idempotent),
            open_world_hint: Some(false),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ToolContent {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    pub content: Vec<ToolContent>,
    #[serde(rename = "isError", skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

impl ToolResult {
    pub fn ok_json(val: &impl Serialize) -> Result<Self> {
        let text = serde_json::to_string_pretty(val)?;
        Ok(Self {
            content: vec![ToolContent::Text { text }],
            is_error: None,
        })
    }

    pub fn ok_text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent::Text { text: text.into() }],
            is_error: None,
        }
    }

    pub fn ok_image(base64_data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent::Image {
                data: base64_data.into(),
                mime_type: mime_type.into(),
            }],
            is_error: None,
        }
    }

    pub fn err_text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent::Text { text: text.into() }],
            is_error: Some(true),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ToolContext {
    pub path_guard: PathGuard,
    pub trash: TrashManager,
    pub max_read_bytes: usize,
    pub allow_permanent_delete: bool,
    pub exec: ExecConfig,
}

#[async_trait]
pub trait ToolPlugin: Send + Sync {
    fn namespace(&self) -> &str;
    fn list_tools(&self) -> Vec<ToolDefinition>;
    async fn call_tool(&self, name: &str, args: Value, ctx: &ToolContext) -> Result<ToolResult>;

    /// 插件是否为动态工具源（如外部 MCP 聚合插件，运行时工具列表会随连接和配置变化）
    fn is_dynamic(&self) -> bool {
        false
    }

    /// 检查动态插件是否认领该工具名
    fn handles_tool(&self, _name: &str) -> bool {
        false
    }

    /// 可选：列出该插件提供的 MCP resources（JSON 对象数组）
    fn list_resources(&self) -> Vec<Value> {
        Vec::new()
    }

    /// 可选：读取该插件认领的 MCP resource URI；返回 `Ok(Some(contents_array))` 表示已处理
    async fn read_resource(&self, _uri: &str) -> Result<Option<Vec<Value>>> {
        Ok(None)
    }

    /// 可选：列出该插件提供的 MCP prompts（JSON 对象数组）
    fn list_prompts(&self) -> Vec<Value> {
        Vec::new()
    }

    /// 可选：获取该插件认领的 MCP prompt；返回 `Ok(Some(prompt_result))` 表示已处理
    async fn get_prompt(&self, _name: &str, _args: Value) -> Result<Option<Value>> {
        Ok(None)
    }
}

#[derive(Default)]
pub struct ToolRegistry {
    plugins: Vec<Arc<dyn ToolPlugin>>,
    tool_index: HashMap<String, Arc<dyn ToolPlugin>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, plugin: Arc<dyn ToolPlugin>) -> Result<()> {
        if !plugin.is_dynamic() {
            for tool in plugin.list_tools() {
                if self.tool_index.contains_key(&tool.name) {
                    return Err(anyhow!("重复注册工具名: {}", tool.name));
                }
                self.tool_index.insert(tool.name, Arc::clone(&plugin));
            }
        }
        self.plugins.push(plugin);
        Ok(())
    }

    pub fn list_tools(&self) -> Vec<ToolDefinition> {
        let mut all = Vec::new();
        for p in &self.plugins {
            all.extend(p.list_tools());
        }
        all
    }

    pub async fn call_tool(
        &self,
        name: &str,
        args: Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult> {
        if let Some(plugin) = self.tool_index.get(name) {
            return plugin.call_tool(name, args, ctx).await;
        }
        for plugin in &self.plugins {
            if plugin.is_dynamic() && plugin.handles_tool(name) {
                return plugin.call_tool(name, args, ctx).await;
            }
        }
        Err(anyhow!("未知工具: {name}"))
    }

    pub fn list_plugin_resources(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for p in &self.plugins {
            out.extend(p.list_resources());
        }
        out
    }

    pub async fn read_plugin_resource(&self, uri: &str) -> Result<Option<Vec<Value>>> {
        for p in &self.plugins {
            if let Some(contents) = p.read_resource(uri).await? {
                return Ok(Some(contents));
            }
        }
        Ok(None)
    }

    pub fn list_plugin_prompts(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for p in &self.plugins {
            out.extend(p.list_prompts());
        }
        out
    }

    pub async fn get_plugin_prompt(&self, name: &str, args: Value) -> Result<Option<Value>> {
        for p in &self.plugins {
            if let Some(result) = p.get_prompt(name, args.clone()).await? {
                return Ok(Some(result));
            }
        }
        Ok(None)
    }
}
