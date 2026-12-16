# RSSH

[English](README.md) | [中文](README_zh.md)

**一款真正不一样的 SSH 工具——解决传统客户端一直没人管的痛点。**

> 传统客户端给你一个 shell 就到此为止: 翻不完的滚屏、背不住的静态 IP、把日志复制粘贴给聊天机器人。
> 
> RSSH 继续往前走：命令变成可导航的区块，容器实时发现，AI像运维一样读终端输出
> 
> 桌面 · 手机 · JetBrains · 命令行，一套数据通用。

[![Release](https://img.shields.io/github/v/release/rssh-org/rssh)](https://github.com/rssh-org/rssh/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/rssh-org/rssh/total)](https://github.com/rssh-org/rssh/releases)
![Platforms](https://img.shields.io/badge/macOS%20·%20Windows%20·%20Linux%20·%20Android%20·%20iOS%20·%20HarmonyOS-555)
[![License](https://img.shields.io/github/license/rssh-org/rssh)](LICENSE)
[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/rssh-org/rssh)

<p align="center">
  <img src="https://rssh.ofcoder.com/img_local.png" alt="RSSH —— 问一句，AI 提议命令，你点同意才执行" height="180">
  <img src="https://rssh.ofcoder.com/img_blocks_context_menu.png" alt="彩色命令块与右键菜单" height="180">
  <img src="https://rssh.ofcoder.com/img_ai_panel.png" alt="RSSH —— AI 面板读终端上下文，提议命令待批准" height="180"> 
</p>

<p align="center"><b><a href="#安装">⬇️ 下载最新版</a></b> &nbsp;·&nbsp; <a href="https://github.com/rssh-org/docs/blob/main/article_zh.md">为什么是 RSSH？</a></p>

---

## 为什么选 RSSH

<table>
<tr>
<td width="50%" valign="top">

### 🤖 AI 排障
不是又一个聊天框，它不需要你在服务器上装任何软件，它模拟人类的操作，直接读取终端的输入输出。

<img src="https://rssh.ofcoder.com/welcome-ai.gif" alt="AI 排障：读终端，提议命令" width="400">

</td>
<td width="50%" valign="top">

### MCP 连接本地 AI Agent
让 Codex、Claude Code 通过 [RSSH 内置的 MCP 服务端](#mcp-服务端)复用已有 SSH 会话，结合本地代码排障。命令审核和执行记录保留在 RSSH。

<img src="https://rssh.ofcoder.com/welcome-mcp.gif" alt="MCP：Codex 结合本地代码与已有 RSSH 会话排查登录失败" width="400">

</td>
</tr>
<tr>
<td width="50%" valign="top">

### 🎨 彩色命令块
每条命令和它的输出自动成块、左侧按色分隔，一眼找到上一条命令的输出在哪儿。**纯本地渲染**，零远端依赖。

<img src="https://rssh.ofcoder.com/welcome-blocks.gif" alt="彩色命令块" width="400">

</td>
<td width="50%" valign="top">

### 🐳 动态发现
容器和 Pod 时时刻刻都在变，过去通过 IP 连接服务器的方案已经过时了，RSSH 会动态发现本地生产测试的容器。

<img src="https://rssh.ofcoder.com/welcome-discovery.gif" alt="动态发现：容器实时出现在 Home" width="400">

</td>
</tr>
<tr>
<td width="50%" valign="top">

### 🔐 多平台数据同步
密钥保存在你本地的 keyserver 程序中，连接配置加密后保存在你的 GitHub 私有仓库里面，不需要保存在第三方服务器。

<img src="https://rssh.ofcoder.com/welcome-sync.gif" alt="安全与同步：密钥进钥匙串，配置加密到 GitHub" width="400">

</td>
<td width="50%" valign="top">

### 终端插件
在侧栏或状态条中加入监控、自定义工具或终端宠物。安装现有插件，也可以用 HTML 和 JavaScript 开发自己的插件。

<img src="https://rssh.ofcoder.com/welcome-plugins.gif" alt="终端插件：监控面板、状态条和终端宠物" width="400">

</td>
</tr>
</table>

---

## 功能

- **SSH** —— 密码、私钥、SSH Agent/Pageant、键盘交互、跳板机（ProxyJump）
- **Telnet** —— 保存连接配置、回显协商、行规程设置、expect/send 登录脚本
- **串口控制台（桌面端）** —— 保存 UART 配置、文本/Hex 模式、流控、登录脚本、DTR/RTS/Break 控制
- **动态发现（Docker/K8S）** —— 通过本机 CLI context 发现 Docker 容器和运行中的 Kubernetes Pod，直接打开临时 exec 终端；[为什么需要动态发现](https://github.com/rssh-org/docs/blob/main/article_dynamic_discovery_zh.md)
- **终端** —— xterm 仿真、10 000 行回滚、可折叠彩色命令块、正则高亮、搜索
- **多会话工作台（桌面端）** —— 实时预览已连接终端，并向选中的会话广播内容
- **SFTP** —— 远程文件浏览和上传/下载
- **端口转发** —— 本地、远程和动态（SOCKS5），命名配置，实时流量统计
- **本地终端（桌面端）** —— 系统支持时打开本地 Shell
- **会话录制** —— asciicast v2 格式，变速回放
- **连接与凭据** —— SQLite 存储，可从 `~/.ssh/config` 导入
- **安全与同步** —— Secret 使用 ChaCha20-Poly1305 本地加密，系统可用时由钥匙串保管主密钥；可选择远程同步范围，并加密备份到你自己的 GitHub 仓库或 WebDAV 服务器
- **命令片段** —— 在终端中选中文字，右键即可保存。在「设置 → 命令片段」里登记要匹配的文字（如 `nginx`），可以单独设置默认值。发送前填一次，就会替换命令中所有相同的文字。
- **响应式布局** —— 导航按窗口宽度调整；Android、iOS、鸿蒙手机和平板在任何宽度下都显示辅助键盘栏（Ctrl/Alt/方向键/Tab/Esc）
- **IDE 插件** —— 在 JetBrains IDE 的工具窗口里运行 RSSH（共享数据目录）

本地终端、串口控制、SSH Agent 和 Docker/Kubernetes 动态发现，按宿主实际提供的系统接口、权限和工具开放。

## MCP 服务端

RSSH 使用 Rust 和 [`rmcp` SDK](app/Cargo.toml) 实现了本地 Model Context Protocol 服务端。
在 [`app/src/mcp.rs`](app/src/mcp.rs) 中，`http::start` 通过 `StreamableHttpService` 在本机回环地址的随机端口提供 `/mcp` 服务。
`TerminalTools` 实现了 `ServerHandler`，负责处理 `tools/list` 和 `tools/call`。

### 连接本地客户端

1. 在 macOS、Windows 或 Linux 上用 RSSH 打开一个测试会话。保持桌面窗口、JetBrains 工具窗口或本机 Headless 前端处于打开状态。
2. 在**本地**终端执行 `rssh mcp start`。[CLI](cli/src/commands/mcp.rs) 会通知正在运行的宿主启动服务，输出连接信息后退出。也可以在图形界面选择**设置 → AI 排障 → 本地 Agent（MCP）→ 启动服务 → 复制连接配置**。
3. 在 MCP 客户端中选择 **Streamable HTTP**，填入返回的 `url`（`http://127.0.0.1:<port>/mcp`），将 `Authorization` 请求头设为 `headers.Authorization` 的完整值（`Bearer <token>`）。请勿分享令牌。[Codex CLI 配置示例](https://rssh.ofcoder.com/codex-ssh-mcp.html)

### 试用工具

客户端在获得控制权之前就能看到终端名称。将下表中的 `<id>` 替换为 `list_sessions` 返回的 `session_id`，在 RSSH 中允许控制后再调用 `run_command`。

| MCP 工具 | 参数示例 | 结果 |
| --- | --- | --- |
| `list_sessions` | `{}` | 列出当前窗口中已连接的终端。 |
| `open_session` | `{"session_id":"<id>","title":"检查终端"}` | 在 RSSH 中请求控制权，或复用已授权的对话。 |
| `run_command` | `{"session_id":"<id>","cmd":"echo hello","explain":"打印问候语","side_effect":"read-only"}` | 按当前审批设置执行命令并返回输出。 |

已授权的会话还可使用 `load_skill`、`download_file`、`match_file` 和 `patch_file`，参数见[工具定义](core/src/ai/tools.rs)。`analyze_locally` 会提示客户端自行分析文件。

在 RSSH 中结束 MCP 对话即可[收回该终端的控制权](core/src/agent.rs)。执行 `rssh mcp stop` 可停止服务并使令牌失效。

### 从源码验证服务端

在仓库根目录运行 [HTTP 握手测试](app/src/mcp/tests.rs)。测试会启动临时服务，发送 `initialize` 并核对 `tools/list` 返回的工具清单，无需 SSH 账号。

```sh
cargo test -p rssh-app --lib mcp::tests::streamable_http_initializes_and_exposes_supported_tools -- --exact
```

## 安装

macOS、Windows、Linux 和 Android 安装包从 [Releases](https://github.com/rssh-org/rssh/releases) 下载；iOS 从 App Store 安装；**鸿蒙手机端和电脑端均已在华为应用市场上线**。

| 平台                  | 文件 / 商店                                | 备注                     |
|---------------------|------------------------------------------|------------------------|
| macOS Apple Silicon | `rssh-{ver}-macos-aarch64.dmg`           |                        |
| macOS Intel         | `rssh-{ver}-macos-x86_64.dmg`            |                        |
| Linux (deb)         | `rssh-{ver}-linux-x86_64.deb`            | Debian/Ubuntu          |
| Linux (rpm)         | `rssh-{ver}-linux-x86_64.rpm`            | Fedora/RHEL            |
| Linux (AppImage)    | `rssh-{ver}-linux-x86_64.AppImage`       | 任意发行版                  |
| Windows             | `rssh-{ver}-windows-x86_64.msi`          | 静默安装：`msiexec /i`      |
| Windows             | `rssh-{ver}-windows-x86_64-setup.exe`    | 图形安装器                  |
| Windows             | `rssh-{ver}-windows-x86_64-portable.zip` | 免安装 GUI + CLI          |
| Android (arm64)     | `rssh-{ver}-android-arm64.apk`           | 64 位手机，体积约 1/3      |
| Android             | `rssh-{ver}-android-universal.apk`       | 全 ABI（含模拟器）         |
| iOS                 |                                          | AppStore，由 [@paradoxie](https://github.com/paradoxie) 维护 |
| 鸿蒙手机             | [华为应用市场](https://appgallery.huawei.com/app/detail?id=com.rssh.app&channelId=SHARE&source=appshare) | 在手机上搜索 **RSSH**     |
| 鸿蒙电脑             | [华为应用市场](https://appgallery.huawei.com/app/detail?id=com.rssh.app&channelId=SHARE&source=appshare) | 在电脑上搜索 **RSSH**     |

### IntelliJ / JetBrains 插件

在 JetBrains IDE 的工具窗口里运行完整 RSSH —— 与桌面版共享同一套主机、密钥、设置
（共享 `~/.rssh`）。每个 zip 内置 headless `rssh-server`，自包含、按平台区分：

| 平台                  | 文件                                              |
|---------------------|--------------------------------------------------|
| macOS Apple Silicon | `rssh-{ver}-macos-aarch64-jetbrains-plugin.zip`  |
| macOS Intel         | `rssh-{ver}-macos-x86_64-jetbrains-plugin.zip`   |
| Linux               | `rssh-{ver}-linux-x86_64-jetbrains-plugin.zip`   |
| Windows             | `rssh-{ver}-windows-x86_64-jetbrains-plugin.zip` |

安装：**Settings → Plugins → ⚙ → Install Plugin from Disk…**，选对应平台的 zip 后重启。
打开底部 **RSSH** 工具窗口即可使用；标题栏的 ✕ 停止内置 server。

## 开发

参见 [CONTRIBUTING.md](CONTRIBUTING.md)。

## 协议

MIT

## 友情链接

- [LINUX DO - 新的理想型社区](https://linux.do/)
