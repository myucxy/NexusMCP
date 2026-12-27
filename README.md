# NexusMCP v0.5.1

跨平台 Rust 本地工作区与**多 MCP 聚合网关**（Windows / macOS / Linux）：融合本地文件精细编辑、可选命令执行、**外部本地 MCP 自动聚合（stdio + Streamable HTTP）**、**内置 Cloudflare 隧道 + 标准 OAuth 2.1**，以及**纯 Rust 跨平台原生桌面控制台 + 系统托盘**（彻底移除本地 Web UI 管理端口）。

## 核心特性

1. **纯 Rust 跨平台原生桌面 GUI + 系统托盘（无本地 Web 管理端口）**：
   - 双击 `nexus-mcp` 无参数启动即打开原生桌面控制台（自动加载系统 CJK 中文字体，深色界面）；关闭窗口自动最小化到系统托盘后台常驻，点击托盘图标可随时恢复窗口。
   - 彻底移除旧版 `8001` 本地 Web UI 端口，所有设置修改均在进程内直接热生效，从根源消除本地管理页 DNS Rebinding / CSRF 风险。
   - 全面支持 Windows、macOS、Linux：单实例文件锁、跨平台开机自启（Windows 注册表 Run / macOS LaunchAgent / Linux XDG autostart）、跨平台子进程树清理（Windows Job Object / Unix 进程组）与跨平台 `cloudflared` 自动下载。
2. **外部本地 MCP 聚合网关（`nexus-plugin-mcp`）**：
   - 在桌面控制台「外部 MCP 聚合」页可视化新增/编辑，或**一键粘贴导入标准 `mcpServers` JSON**（兼容 Claude Desktop / Cursor / Gemini CLI 配置）。
   - 同时支持 **`stdio` 本地子进程** 与 **`Streamable HTTP`** 两种下游传输，连接后自动探测并聚合其 `tools`、`resources` 与 `prompts`。
   - **命名空间防冲突**：自动以 `<插件ID>__<工具名>` 隔离不同 MCP 的同名工具，远程智能体只需连接 NexusMCP 这一个入口即可调用全部本地 MCP。
   - **细粒度暴露开关与热插拔**：可按插件启停、单独重连，或在展开列表中逐个勾选禁用/开放单个工具，变更后自动经 SSE 广播 `notifications/tools/list_changed`。
3. **内置 Cloudflare 隧道 + 标准 OAuth 2.1 + 协议图标**：
   - 临时域名模式（`*.trycloudflare.com`）免账号免费一键开启；固定域名模式支持 Cloudflare API 一键创建命名隧道、写入路由（保留原有顶层配置与兜底规则）、配置 DNS 并自动重启。
   - 标准 OAuth 2.1（PKCE S256、动态客户端注册限流、刷新令牌不轮换）与静态 Bearer `api_key` 双轨并存。
   - 完整实现 MCP 2025-11-25 协议图标：`initialize` 返回 `serverInfo.title = "NexusMCP"` 与 `serverInfo.icons`（HTTPS URL + Base64 PNG 兜底），同时在 MCP 端口提供 `/icon.png` 与 `/favicon.ico`。
4. **全套本地文件操作（`nexus-plugin-fs`）**：
   - `fs_read_file`（流式行号分页 + 二进制检测 + SHA-256）、`fs_read_multiple`、`fs_file_info`、`fs_write_file`（原子落盘）、`fs_mkdir`、`fs_move`（支持跨卷安全移动与目录黑名单子树校验）
   - `fs_replace`（多块精准替换 + 行范围消歧 + SHA-256 乐观锁 + CRLF 保真 + `dry_run`）
   - `fs_apply_patch`（Codex 风格两阶段原子多文件事务 + 三级模糊匹配 + Windows 大小写重命名保护）
   - `fs_diff`、`fs_delete`（默认移入 `.mcp_trash` 回收站）、`fs_trash_list`、`fs_trash_restore`（恢复前强校验 `PathGuard`）、`fs_list_dir`、`fs_search`
5. **可选本地命令执行（`nexus-plugin-exec`，默认关闭）**：
   - 提供 `cmd_run`、`cmd_start`、`cmd_output`、`cmd_kill`、`cmd_list`；关闭时不暴露且自动终止后台进程。
   - 支持三种授权模式热切换：**白名单直启**（`allowlist`，无 shell 直启 + 禁自定义 env）、**逐次人工弹窗授权**（`approval`，AI 每次执行命令自动弹起本地桌面审批弹窗，点允许才执行）、**完全放行**（`unrestricted`，凭鉴权直接执行任意命令）。
   - 支持**不限超时时间**（默认超时设为 `0` 或勾选「不限超时时间」等待长耗时任务自然结束）与按秒超时强杀进程树。
6. **两级安全黑名单（`PathGuard`）**：
   - 自动保护 `.env` / 密钥 / `.mcp_trash` / `~/.cloudflared` 以及运行期自身的 `config.toml`、`config.toml.broken-*`、`oauth_tokens.json`、`logs/` 目录。

## 命令行模式

```bash
# 桌面控制台 + 系统托盘（默认无参数模式）
./nexus-mcp gui --config ./config.toml

# 启动后直接最小化到托盘（适合开机自启）
./nexus-mcp gui --minimized

# 纯无头后台服务模式（不显示桌面窗口与托盘，适合服务器 / 无桌面 Linux）
./nexus-mcp serve --config ./config.toml

# 本地 stdio 零端口直连模式（供 Claude Desktop / Cursor / Gemini CLI）
./nexus-mcp stdio --config ./config.toml

# 回收站 CLI
./nexus-mcp trash list --config ./config.toml
./nexus-mcp trash restore <trash_id> --config ./config.toml
./nexus-mcp trash cleanup --config ./config.toml
```

## 下载与安装（Windows / macOS / Linux）

前往 [GitHub Releases](https://github.com/myucxy/NexusMCP/releases/latest) 下载对应平台的**安装版**或**便携版**：

- **Windows (x86_64)**：
  - 安装版（推荐）：`nexus-mcp-vX.Y.Z-windows-x86_64-setup.exe`（自动读取上次安装目录，首次默认安装到 `D:\NexusMCP`，无 D 盘时自动回退到 `%LOCALAPPDATA%\NexusMCP`；覆盖升级自动保留 `config.toml`、`cloudflared.exe` 与密钥）
  - 便携版：`nexus-mcp-vX.Y.Z-windows-x86_64.zip`（解压后双击 `nexus-mcp.exe`）
- **macOS (Apple Silicon / Intel)**：
  - 安装版：`nexus-mcp-vX.Y.Z-macos-aarch64.dmg` / `nexus-mcp-vX.Y.Z-macos-x86_64.dmg`（拖入 Applications，配置存放在 `~/Library/Application Support/NexusMCP` 升级不丢失）
  - 便携版：`nexus-mcp-vX.Y.Z-macos-aarch64.tar.gz` / `nexus-mcp-vX.Y.Z-macos-x86_64.tar.gz`
- **Linux (x86_64)**：
  - 安装版：`nexus-mcp-vX.Y.Z-linux-amd64.deb`（`sudo apt install ./nexus-mcp-*.deb`，配置存放在 `~/.config/nexus-mcp`）
  - 便携版：`nexus-mcp-vX.Y.Z-linux-x86_64.tar.gz`

> 应用内置 **GitHub Release 版本检测**：启动时后台静默检查新版本，侧边栏底部也可随时点击「检查更新」查看并跳转下载最新版本。

## 本地构建与自动发布流程

### Windows 本地一键测试与打包

```powershell
.\build-windows.ps1
```

输出便携压缩包：`dist\nexus-mcp-win64.zip`。

### GitHub Actions 跨平台自动发布

仓库内置 [CI](.github/workflows/ci.yml) 与 [Release](.github/workflows/release.yml) 工作流。更新 `Cargo.toml` 版本号并推送 `v*` 标签即可自动构建并发布 Windows / Linux / macOS（Apple Silicon + Intel）四端发布包与 `SHA256SUMS.txt`：

```bash
git tag v0.5.0
git push origin v0.5.0
```

## 从旧版 `omni-fs-mcp` 平滑升级

- 原有 `config.toml` 完全兼容（旧的 `server.ui_bind` 字段会被静默忽略并在下次保存时自动清理）。
- Windows 开机自启切换时会自动清理旧版 `omni-fs-mcp` 注册表 Run 项，避免重复拉起。
