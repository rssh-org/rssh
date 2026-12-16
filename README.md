# RSSH

[English](README.md) | [中文](README_zh.md)

**A genuinely different SSH client — built to fix the pain points everyone else ignored.**

> Traditional clients hand you a shell and stop there: endless scrollback, static IPs to memorize, copy-pasting logs into a chat bot.
> 
> RSSH goes further: commands become navigable blocks, containers are discovered live, and the AI reads the terminal like an operator.
> 
> Desktop · Mobile · JetBrains · CLI — one shared data store.

[![Release](https://img.shields.io/github/v/release/rssh-org/rssh)](https://github.com/rssh-org/rssh/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/rssh-org/rssh/total)](https://github.com/rssh-org/rssh/releases)
![Platforms](https://img.shields.io/badge/macOS%20·%20Windows%20·%20Linux%20·%20Android%20·%20iOS%20·%20HarmonyOS-555)
[![License](https://img.shields.io/github/license/rssh-org/rssh)](LICENSE)
[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/rssh-org/rssh)

<p align="center">
  <img src="https://rssh.ofcoder.com/img_local.png" alt="RSSH — ask a question, the AI proposes commands, you approve before they run" height="180">
  <img src="https://rssh.ofcoder.com/img_blocks_context_menu.png" alt="Color-coded command blocks with their context menu" height="180">
  <img src="https://rssh.ofcoder.com/img_ai_panel.png" alt="RSSH — the AI panel reads the terminal and proposes commands for approval" height="180">  
</p>

<p align="center"><b><a href="#install">⬇️ Download latest</a></b> &nbsp;·&nbsp; <a href="https://github.com/rssh-org/docs/blob/main/article_en.md">Why RSSH?</a></p>

---

## Why RSSH

<table>
<tr>
<td width="50%" valign="top">

### 🤖 AI triage
Not another chat box. Nothing to install on your servers — it works like a human operator, reading the terminal's input and output directly.

<img src="https://rssh.ofcoder.com/welcome-ai.gif" alt="AI triage: reads the terminal, proposes commands" width="400">

</td>
<td width="50%" valign="top">

### MCP for your local agent
Connect Codex or Claude Code to [RSSH's built-in MCP server](#mcp-server) to use an existing SSH session alongside your local code. Review commands and execution history in RSSH.

<img src="https://rssh.ofcoder.com/welcome-mcp.gif" alt="MCP: Codex investigates a login failure using local code and an existing RSSH session" width="400">

</td>
</tr>
<tr>
<td width="50%" valign="top">

### 🎨 Color-coded command blocks
Every command and its output become a block with a color-coded left edge — spot the last command's output at a glance. **Rendered fully locally**, zero remote dependency.

<img src="https://rssh.ofcoder.com/welcome-blocks.gif" alt="Color-coded command blocks" width="400">

</td>
<td width="50%" valign="top">

### 🐳 Dynamic discovery
Containers and pods change by the minute — connecting to servers by static IP is obsolete. RSSH dynamically discovers the containers in your local dev and test environments.

<img src="https://rssh.ofcoder.com/welcome-discovery.gif" alt="Dynamic discovery: containers appear live in Home" width="400">

</td>
</tr>
<tr>
<td width="50%" valign="top">

### 🔐 Multi-platform data sync
Keys stay in your local OS keyserver; connection configs are encrypted into your own private GitHub repo — nothing sits on a third-party server.

<img src="https://rssh.ofcoder.com/welcome-sync.gif" alt="Security and sync: keys in keychain, profiles encrypted to GitHub" width="400">

</td>
<td width="50%" valign="top">

### Terminal plugins
Add monitoring, custom tools or a terminal pet in a side panel or status strip. Install plugins or build your own with HTML and JavaScript.

<img src="https://rssh.ofcoder.com/welcome-plugins.gif" alt="Terminal plugins: a monitoring panel, status strip and terminal pet" width="400">

</td>
</tr>
</table>

---

## Features

- **SSH** -- password, private key, SSH agent/Pageant, keyboard-interactive, jump host (ProxyJump)
- **Telnet** -- saved profiles, echo negotiation, line controls, expect/send login scripts
- **Serial Console (desktop)** -- saved UART profiles, text/hex modes, flow control, login scripts, DTR/RTS/break
- **Dynamic Discovery (Docker/K8S)** -- discover Docker containers and running Kubernetes pods through local CLI contexts, then open ephemeral exec terminals
- **Terminal** -- xterm emulation, 10 000-line scrollback, foldable color-coded command blocks, regex highlighting, search
- **Multi-session Workbench (desktop)** -- live terminal previews and selection-aware broadcast across connected sessions
- **SFTP** -- remote file browser and upload/download
- **Port Forwarding** -- local, remote and dynamic (SOCKS5), named configs, real-time stats
- **Local Terminal (desktop)** -- open a local shell when supported by the system
- **Session Recording** -- asciicast v2 format, variable-speed playback
- **Connections & Credentials** -- SQLite storage, import from `~/.ssh/config`
- **Security & Sync** -- secrets encrypted locally with ChaCha20-Poly1305, master key in the platform keychain when available, selective remote sync, encrypted backup to your own GitHub repo or WebDAV server
- **Snippets** -- save selected terminal text from the context menu. In Settings → Snippets, register matching text such as `nginx` and an optional default. Enter a value once to replace every exact match when sending.
- **Responsive Layout** -- navigation follows window width; Android, iOS and HarmonyOS phones/tablets show a virtual keybar (Ctrl/Alt/arrows/Tab/Esc) at every width
- **IDE Plugin** -- run RSSH inside JetBrains IDEs in a tool window (shared data dir)

Local shells, serial controls, SSH agents and Docker/Kubernetes discovery depend on the host's available APIs, permissions and tools.

## MCP server

RSSH implements a local Model Context Protocol server with the [`rmcp` Rust SDK](app/Cargo.toml).
In [`app/src/mcp.rs`](app/src/mcp.rs), `http::start` serves `/mcp` on a random loopback port with `StreamableHttpService`.
`TerminalTools` implements `ServerHandler` for `tools/list` and `tools/call`.

### Connect a local client

1. Open a test session in RSSH on macOS, Windows or Linux. Keep the desktop window, JetBrains tool window or local headless frontend open.
2. Run `rssh mcp start` in a **local** shell. The [CLI](cli/src/commands/mcp.rs) asks the running host to start the server, prints connection details and exits. In the GUI, use **Settings → AI Diagnose → Local agent (MCP) → Start service → Copy connection details** instead.
3. Select **Streamable HTTP** in your MCP client. Use the returned `url` (`http://127.0.0.1:<port>/mcp`) and set the `Authorization` header to the full `headers.Authorization` value (`Bearer <token>`). Keep the token private. [Codex CLI walkthrough](https://rssh.ofcoder.com/codex-ssh-mcp.html)

### Try the tools

The client can see terminal names before you grant control. Replace `<id>` with the `session_id` from `list_sessions` and approve the request in RSSH before calling `run_command`.

| MCP tool | Example arguments | Result |
| --- | --- | --- |
| `list_sessions` | `{}` | Lists connected terminals in the selected window. |
| `open_session` | `{"session_id":"<id>","title":"Check the shell"}` | Requests control in RSSH or reuses an accepted conversation. |
| `run_command` | `{"session_id":"<id>","cmd":"echo hello","explain":"Print a greeting","side_effect":"read-only"}` | Runs under your approval settings and returns the output. |

Accepted sessions also support `load_skill`, `download_file`, `match_file` and `patch_file` ([tool schemas](core/src/ai/tools.rs)). `analyze_locally` directs the client to analyze files itself.

End the MCP conversation in RSSH to [revoke control](core/src/agent.rs) of that terminal. Run `rssh mcp stop` to stop the server and invalidate its token.

### Verify the server from source

Run the [HTTP handshake test](app/src/mcp/tests.rs) from the repository root. It starts a temporary server, sends `initialize` and checks the tools returned by `tools/list` without an SSH account.

```sh
cargo test -p rssh-app --lib mcp::tests::streamable_http_initializes_and_exposes_supported_tools -- --exact
```

## Install

Download macOS, Windows, Linux and Android installers from [Releases](https://github.com/rssh-org/rssh/releases). iOS is available on the App Store; **HarmonyOS phone and PC editions are now available on Huawei AppGallery**.

| Platform            | File / Store                             | Notes                        |
|---------------------|------------------------------------------|------------------------------|
| macOS Apple Silicon | `rssh-{ver}-macos-aarch64.dmg`           |                              |
| macOS Intel         | `rssh-{ver}-macos-x86_64.dmg`            |                              |
| Linux (deb)         | `rssh-{ver}-linux-x86_64.deb`            | Debian/Ubuntu                |
| Linux (rpm)         | `rssh-{ver}-linux-x86_64.rpm`            | Fedora/RHEL                  |
| Linux (AppImage)    | `rssh-{ver}-linux-x86_64.AppImage`       | Any distro                   |
| Windows             | `rssh-{ver}-windows-x86_64.msi`          | Silent install: `msiexec /i` |
| Windows             | `rssh-{ver}-windows-x86_64-setup.exe`    | GUI installer                |
| Windows             | `rssh-{ver}-windows-x86_64-portable.zip` | Portable GUI + CLI           |
| Android (arm64)     | `rssh-{ver}-android-arm64.apk`           | 64-bit phones, 3x smaller    |
| Android             | `rssh-{ver}-android-universal.apk`       | All ABIs (emulators too)     |
| iOS                 |                                          | AppStore, by [@paradoxie](https://github.com/paradoxie) |
| HarmonyOS phone     | [Huawei AppGallery](https://appgallery.huawei.com/app/detail?id=com.rssh.app&channelId=SHARE&source=appshare) | Search **RSSH** on your phone |
| HarmonyOS PC        | [Huawei AppGallery](https://appgallery.huawei.com/app/detail?id=com.rssh.app&channelId=SHARE&source=appshare) | Search **RSSH** on your PC    |

### IntelliJ / JetBrains plugin

Run the full RSSH UI inside a JetBrains IDE tool window — same hosts, keys and
settings as the desktop app (shared `~/.rssh`). Each zip bundles a headless
`rssh-server`, so it's self-contained and per-OS:

| Platform            | File                                             |
|---------------------|--------------------------------------------------|
| macOS Apple Silicon | `rssh-{ver}-macos-aarch64-jetbrains-plugin.zip`  |
| macOS Intel         | `rssh-{ver}-macos-x86_64-jetbrains-plugin.zip`   |
| Linux               | `rssh-{ver}-linux-x86_64-jetbrains-plugin.zip`   |
| Windows             | `rssh-{ver}-windows-x86_64-jetbrains-plugin.zip` |

Install: **Settings → Plugins → ⚙ → Install Plugin from Disk…**, pick the zip for
your OS and restart. Open the **RSSH** tool window (bottom) to start; the ✕ in its
title bar stops the embedded server.

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT

## Friend Link

- [LINUX DO](https://linux.do/)
