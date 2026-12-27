<div align="center">
  <img src="crates/server/assets/icon_256.png" width="96" height="96" alt="NexusMCP Logo" />
  <h1>NexusMCP</h1>
  <p><strong>跨平台本地工作区 &amp; 多 MCP 聚合网关</strong></p>
  <p>纯 Rust 原生桌面控制台 · 系统托盘常驻 · 内置 Cloudflare 隧道与 OAuth 2.1 · 聚合任意本地 MCP 统一远程调用</p>

  <p>
    <a href="https://github.com/myucxy/NexusMCP/releases/latest">
      <img src="https://img.shields.io/github/v/release/myucxy/NexusMCP?style=flat-square&color=2563eb&label=Release" alt="Latest Release" />
    </a>
    <a href="https://github.com/myucxy/NexusMCP/actions/workflows/ci.yml">
      <img src="https://img.shields.io/github/actions/workflow/status/myucxy/NexusMCP/CI?style=flat-square&label=CI" alt="CI Status" />
    </a>
    <a href="https://github.com/myucxy/NexusMCP/releases">
      <img src="https://img.shields.io/badge/Platform-Windows%20%7C%20macOS%20%7C%20Linux-4f46e5?style=flat-square" alt="Platforms" />
    </a>
    <a href="LICENSE">
      <img src="https://img.shields.io/badge/License-Apache--2.0-16a34a?style=flat-square" alt="License" />
    </a>
  </p>

  <p>
    <a href="#-下载与安装">立即下载安装</a> ·
    <a href="#-界面预览">界面预览</a> ·
    <a href="#-三步快速上手">快速上手</a> ·
    <a href="#-核心功能全景">核心功能</a> ·
    <a href="#-命令行与无头模式">命令行模式</a>
  </p>
</div>

---

## ✨ 为什么选择 NexusMCP？

当你想让云端或移动端 AI 智能体（如 **Gemini 关联应用 / Gemini CLI / Antigravity (`agy`) / Claude Desktop / Cursor**）安全访问你的本地代码仓库、文件、命令行，甚至调用你电脑上装好的 GitHub / Notion / 数据库等其他本地 MCP 时，传统方案往往需要手配反向代理、折腾多个端口和 Token，且本地 Web 管理页容易暴露安全风险。

**NexusMCP** 用单个纯 Rust 原生程序一次解决全部痛点：

- 🖥️ **纯 Rust 原生桌面控制台 + 系统托盘**：彻底移除本地 Web 管理端口，杜绝 DNS Rebinding / CSRF 风险；关闭窗口自动最小化到托盘零空转驻留，跨平台一致体验。
- 🌐 **内置 Cloudflare 隧道 + 标准 OAuth 2.1**：支持免账号一键获取临时公网 HTTPS 地址，更支持绑定**已有 Cloudflare 域名的任意子域名**作为永久固定的 MCP 接入地址（自动建隧道、配路由与 DNS，首次自动下载签名校验版 `cloudflared`）。
- 🔌 **多 MCP 聚合网关（一入全通）**：一键导入标准 `mcpServers` JSON，聚合任意 `stdio` / `Streamable HTTP` 本地 MCP，自动以 `<插件ID>__<工具名>` 命名空间隔离，远程智能体只需接入一个地址即可调用全部工具、资源与 Prompt。
- 🛡️ **可控的本地安全边界与三模式命令执行**：内置两级 `PathGuard` 敏感文件黑名单、`.mcp_trash` 无损回收站；本地命令执行支持 **白名单直启 / 逐次人工弹窗授权 / 完全放行** 三模式热切换，并支持 **不限超时时间**。
- 💻 **多电脑实例区分 + 内置版本检测**：多台电脑接入同一智能体时可自定义本机名称（自动隔离 `@` 标识与 Cloudflare 隧道名）；启动自动检测 GitHub Releases 新版本。

---

## 🏗️ 架构总览

```mermaid
flowchart LR
    Agent["远程 / 本地智能体\nGemini · agy · Claude · Cursor"]
    CF["Cloudflare 公网隧道\n临时域名 / 自有固定子域名"]
    Auth["鉴权与协议网关\nOAuth 2.1 (PKCE) + Bearer Key\nStreamable HTTP / stdio"]

    subgraph Nexus["NexusMCP 本地引擎（原生桌面 GUI + 系统托盘）"]
        Auth --> FS["内置文件插件\n读写 · 精准替换 · 两阶段补丁 · 回收站"]
        Auth --> Exec["本地命令插件\n白名单 / 弹窗授权 / 完全放行 · 不限超时"]
        Auth --> Agg["外部 MCP 聚合器\n命名空间隔离 <id>__<tool>"]
    end

    Agent -->|HTTPS / OAuth 2.1| CF --> Auth
    Agent -.->|本地零端口 stdio| Auth
    Agg -->|stdio 子进程| LocalMCP1["GitHub / Playwright / 自定义 MCP"]
    Agg -->|Streamable HTTP| LocalMCP2["本地 HTTP MCP 服务"]
```

---

## 🖼️ 界面预览

### 1. 总览与 Cloudflare 公网隧道
实时展示监听状态、工具数量、命令授权模式与外部 MCP 连接数；支持一键开启临时隧道，或直接切换「绑定自有 Cloudflare 域名」把已有域名的任意子域名设为永久固定 MCP 地址。

<p align="center">
  <img src="docs/screenshots/01-tunnel-overview.png" width="900" alt="总览与隧道界面" />
</p>

### 2. 外部 MCP 聚合中心
支持可视化新增、编辑或**一键粘贴导入 `mcpServers` JSON**，自动发现下游 `tools / resources / prompts`，并支持插件级启停与单工具细粒度开关。

<p align="center">
  <img src="docs/screenshots/02-external-mcp.png" width="900" alt="外部 MCP 聚合中心" />
</p>

### 3. 工作区安全与三模式命令执行
统一管理白名单目录、只读/永久删除保护与本地命令执行策略；支持在 **白名单直启**、**逐次人工弹窗授权**（AI 每次执行命令自动弹起桌面审批窗）与 **完全放行** 之间一键切换，并支持勾选 **不限超时时间**。

<p align="center">
  <img src="docs/screenshots/03-workspace-exec.png" width="900" alt="工作区与命令执行" />
</p>

### 4. 客户端接入与鉴权中心
一站式管理 **Gemini 关联应用 / OAuth 2.1**、**Bearer API Key**（默认脱敏防截屏泄露，一键复制/重置）以及 Gemini CLI、Antigravity (`agy`)、Claude Desktop / Cursor 的标准配置生成。

<p align="center">
  <img src="docs/screenshots/04-client-connect.png" width="900" alt="客户端接入界面" />
</p>

### 5. 系统设置与版本更新检测
集中配置多电脑实例名称、开机自启、启动自启隧道，以及一键检查 GitHub Releases 最新版本与本地路径排查。

<p align="center">
  <img src="docs/screenshots/05-settings.png" width="900" alt="系统设置界面" />
</p>

---

## 📦 下载与安装

前往 [**GitHub Releases**](https://github.com/myucxy/NexusMCP/releases/latest) 下载对应平台的**安装版**或**便携版**（附带 `SHA256SUMS.txt` 校验文件）：

| 平台 | 推荐安装版 | 绿色便携版 | 安装与配置说明 |
| :--- | :--- | :--- | :--- |
| **Windows (x86_64)** | `nexus-mcp-vX.Y.Z-windows-x86_64-setup.exe` | `nexus-mcp-vX.Y.Z-windows-x86_64.zip` | 安装向导**自动记忆上次安装目录**；首次安装默认位于 `D:\NexusMCP`（无 D 盘时自动回退至 `%LOCALAPPDATA%\NexusMCP`），免管理员权限，覆盖升级自动保留 `config.toml` 与 `cloudflared.exe`。 |
| **macOS (Apple Silicon)** | `nexus-mcp-vX.Y.Z-macos-aarch64.dmg` | `nexus-mcp-vX.Y.Z-macos-aarch64.tar.gz` | 打开 `.dmg` 将 `NexusMCP.app` 拖入 `Applications`；配置自动保存在 `~/Library/Application Support/NexusMCP`，升级替换 `.app` 不丢配置。 |
| **macOS (Intel)** | `nexus-mcp-vX.Y.Z-macos-x86_64.dmg` | `nexus-mcp-vX.Y.Z-macos-x86_64.tar.gz` | 同上。 |
| **Linux (x86_64)** | `nexus-mcp-vX.Y.Z-linux-amd64.deb` | `nexus-mcp-vX.Y.Z-linux-x86_64.tar.gz` | `sudo apt install ./nexus-mcp-*.deb`，自动注册桌面菜单与图标；配置自动保存在 `~/.config/nexus-mcp`。 |

> 💡 应用内置 **GitHub Release 版本检测**：每次启动后台静默检测新版本，发现更新时顶部自动弹出下载提示条，也可随时在「系统设置」页手动点击「检查新版本」。

---

## 🚀 三步快速上手

1. **安装并启动 NexusMCP**
   - 运行安装程序（或解压便携包双击 `nexus-mcp`），首次启动自动生成高强度随机 API Key 与默认 `config.toml`。
   - 前往「工作区与命令」添加允许 AI 访问的本地白名单目录并点击「保存工作区与命令配置并热更新」。
2. **开启公网隧道（二选一）**
   - **免账号体验**：在「总览与隧道」点击 **「一键开启隧道」**，自动下载官方签名校验版 `cloudflared` 并分配 `https://*.trycloudflare.com/mcp` 公网地址。
   - **自有固定域名（推荐长期使用）**：切换到 **「绑定自有 Cloudflare 域名（固定 MCP 地址）」**，填入 Cloudflare API Token、已有站点域名和子域名前缀（如 `mcp`），点击 **「一键创建并绑定固定地址」** 即可获得永久不变的 `https://mcp.yourdomain.com/mcp`。
3. **接入你的 AI 智能体**
   - **Gemini 关联应用**：授权方式选 **OAuth**，直接填入 `https://<你的地址>/mcp`，跳转授权页粘贴「客户端接入」页里的 API Key 即可。
   - **Gemini CLI / `agy` / Claude Desktop / Cursor**：在「客户端接入」页直接一键复制对应 JSON 配置。

---

## 🧩 核心功能全景

### 1. 文件工作区能力（`nexus-plugin-fs`）
- **读取与检索**：`fs_read_file`（流式行号分页 + 二进制检测 + SHA-256）、`fs_read_multiple`、`fs_file_info`、`fs_list_dir`、`fs_search`、`fs_diff`
- **精准与原子编辑**：`fs_write_file`（同目录临时文件原子落盘）、`fs_replace`（多块替换 + 行范围消歧 + SHA-256 乐观锁 + CRLF 保真 + `dry_run`）、`fs_apply_patch`（Codex 风格两阶段多文件原子事务 + 三级模糊匹配 + Windows 大小写重命名保护）、`fs_mkdir`、`fs_move`（跨卷安全移动 + 目录黑名单子树校验）
- **安全删除与回收站**：`fs_delete`（默认移入 `.mcp_trash` 并记录原路径元信息）、`fs_trash_list`、`fs_trash_restore`（恢复前二次强校验 `PathGuard`）
- **两级安全黑名单**：自动拦截 `.env` / 密钥文件 / `.mcp_trash` / `~/.cloudflared`，以及运行期自身的 `config.toml`、`config.toml.broken-*`、`oauth_tokens.json`、`logs/` 目录。

### 2. 本地命令执行（`nexus-plugin-exec`，默认关闭）
提供 `cmd_run`、`cmd_start`、`cmd_output`、`cmd_kill`、`cmd_list`，全平台进程树守护（Windows Job Object / Unix 进程组），支持 3 种授权模式与不限超时：

| 模式 | 配置值 | 适用场景 |
| :--- | :--- | :--- |
| **白名单直启** | `allowlist` | 配置 `allowed_programs` 时采用无 shell 直启并禁用自定义 `env`；留空时保留高危命令防呆黑名单。 |
| **逐次人工弹窗授权** | `approval` | 每次 AI 执行 `cmd_run` / `cmd_start` 自动唤醒置顶弹窗展示完整命令与目录，点击「允许执行」才运行，适合精细把关。 |
| **完全放行** | `unrestricted` | 凭鉴权直接执行任意本地命令，不受白名单与内置高危黑名单限制，适合个人可信开发环境。 |

### 3. 外部本地 MCP 聚合（`nexus-plugin-mcp`）
- 支持 **`stdio` 本地子进程** 与 **`Streamable HTTP`** 两种协议，支持一键导入标准 `mcpServers` JSON。
- 并发发现下游 `tools` / `resources` / `prompts`，自动按 `<插件ID>__<工具名>` 命名空间隔离。
- 变更配置或切换单工具暴露开关后，自动通过 SSE 广播 `notifications/tools/list_changed`。

### 4. MCP 2025-11-25 协议图标 & 多电脑自定义名称
- `initialize` 自动返回 `serverInfo.title`、`serverInfo.name`（稳定英文 slug）与 `serverInfo.icons`（HTTPS `/icon.png` + Base64 PNG 兜底），同时提供 `/icon.png` 与 `/favicon.ico`。
- 在「系统设置」给每台电脑起不同名称（如 `书房台式机`、`公司MacBook`），即可在智能体中清晰区分 `@` 不同主机，且 Cloudflare 隧道名互不冲突。

---

## ⌨️ 命令行与无头模式

```bash
# 原生桌面控制台 + 系统托盘（默认无参数模式）
nexus-mcp gui --config ./config.toml

# 启动后直接最小化到系统托盘（适合开机自启）
nexus-mcp gui --minimized

# 纯无头后台服务模式（不启动桌面窗口与托盘，适合 Linux 服务器）
nexus-mcp serve --config ./config.toml

# 本地 stdio 零端口直连模式（供 Claude Desktop / Cursor / Gemini CLI）
nexus-mcp stdio --config ./config.toml

# 回收站命令行管理
nexus-mcp trash list --config ./config.toml
nexus-mcp trash restore <trash_id> --config ./config.toml
nexus-mcp trash cleanup --config ./config.toml
```

---

## 🛠️ 从源码构建与自动发布

### 环境要求
- Rust `1.89+`（推荐使用 `rustup` 安装最新 `stable`）
- Linux 编译桌面界面需安装系统开发库：`pkg-config libssl-dev libgtk-3-dev libayatana-appindicator3-dev libxdo-dev libx11-dev libxcb1-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libxkbcommon-dev libwayland-dev libgl1-mesa-dev`

### 本地构建与测试

```powershell
# 运行严格静态检查与全部单元测试
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Windows 一键测试、编译并打包（若本机已安装 Inno Setup 6，将同步生成 -setup.exe 安装版）
.\build-windows.ps1
```

### GitHub Actions 跨平台自动发布

仓库内置 [CI](.github/workflows/ci.yml) 与 [Release](.github/workflows/release.yml) 工作流。更新 `Cargo.toml` 版本号并推送 `v*` 标签，即可全自动编译测试并发布 Windows（`.exe` 安装版 + `.zip`）、macOS Apple Silicon / Intel（`.dmg` 安装版 + `.tar.gz`）与 Linux（`.deb` 安装版 + `.tar.gz`）：

```bash
git tag -a v0.5.2 -m "NexusMCP v0.5.2"
git push origin v0.5.2
```

---

## 📄 开源协议

本项目基于 [Apache-2.0 License](LICENSE) 开源。
