# NexusMCP 外部 MCP 聚合说明

NexusMCP 已内置 **`nexus-plugin-mcp`** 外部 MCP 聚合网关：

- 可在桌面控制台「外部 MCP 聚合」页通过表单添加，或直接粘贴标准 `mcpServers` JSON 一键导入；
- 同时支持本地 **`stdio`** 子进程与 **`Streamable HTTP`** 远程/本地 MCP 端点；
- 启动或热更新后自动调用下游 `initialize`、`tools/list`、`resources/list`、`prompts/list`，按 `<server_id>__<name>` 命名空间隔离并统一聚合到 `/mcp`；
- 支持按插件启停、单工具勾选禁用/开放、崩溃重连与跨平台子进程树守护。
