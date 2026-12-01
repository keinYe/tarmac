<p align="center">
  <img src="apps/tarmac-app/assets/tarmac.svg" width="96" alt="Tarmac logo">
</p>

<h1 align="center">Tarmac</h1>

<p align="center">在一个窗口里同时运行、切换和看管多个 AI coding agent 的桌面终端。</p>

<p align="center">
  <img src="https://img.shields.io/badge/platform-Linux%20%7C%20Windows%20%7C%20macOS-lightgrey" alt="platform Linux | Windows | macOS">
  <img src="https://img.shields.io/badge/status-preview-orange" alt="status preview">
  <img src="https://img.shields.io/badge/license-MIT-green" alt="license MIT">
</p>

同时开着好几个 Claude Code、Codex 窗口时，很难看出哪个在干活、哪个在等你回答、哪个已经结束。Tarmac 把它们放进同一个窗口：左栏按项目目录列出所有会话和状态，中间是真正的终端，agent 的交互方式和单独运行时完全一样。

## 功能

- **真终端，多会话**：每个会话是独立的 PTY，键盘、颜色、粘贴和鼠标原样交给 agent。切换会话不重启进程，也不从头回放；同一目录可以并行运行多个 agent。
- **会话状态**一目了然。左栏按目录分组，显示当前 Git 分支、agent 图标、最后一条输入和会话状态。后台会话有新内容时显示未读。
- **用量与额度**：标题栏显示当前会话的 token 用量和账户额度（各家支持范围见下表），悬停查看明细。
- **历史用量统计**：从标题栏进入独立 Dashboard，按最近一年、月份、周或日期查看 token 用量，并按本机／远程主机、项目和 agent 筛选。历史记录按主机保存在各自的数据目录中，不设自动过期时间；统计范围见[使用指南](docs/tarmac-guide.md#历史用量统计) 。
- **会话恢复**：窗口断线后可重连仍在运行的会话。daemon 重启后可在原目录新开 Shell，或在条件满足时续接 Claude Code、Codex 对话。
- **桌面通知**：后台会话等待输入或授权时弹出通知，点击通知切回会话。
- **远程主机**：经 SSH 连接局域网内其他机器上的 Tarmac，agent 留在那台机器上运行，本机只负责显示和输入。首次连接用一次密码部署专用密钥，不开放新端口。在远程会话里按 `Ctrl+V` 或拖入图片，Tarmac 会把图片传到那台机器并粘贴路径，agent 就能看到。
- **文件浏览**：双击左栏项目即可浏览、编辑这个项目的文件，左栏照常显示 agent 状态。支持语法高亮、Markdown 预览、图片预览、Git 改动与差异、快速打开和全文搜索；可以把文件路径和行号插入任一会话的输入框，终端里的路径按住 `Ctrl` 点击即可打开。远程会话的项目同样可用。 [文件浏览](docs/tarmac-guide.md#文件浏览)
- **系统信息**：标题栏显示当前会话所在机器的 CPU、内存、网速和本地时间。
- **一键接入 hooks**：发现 Claude、Kimi、Antigravity 尚未接入时提示安装，先展示方案、授权后才写入，写入前备份，可以撤销。
- **外部控制**：`tarmac ctl` 让本机其他程序以一行 JSON 的方式查看和操控会话。

### 支持的 agent

| agent | 状态 | 输入记录 | token | 额度 |
| --- | --- | --- | --- | --- |
| Claude Code | ✓ | ✓ | ✓ | ✓（需配置 statusLine 转发或安装 token-tracker） |
| Codex（含 `--profile`） | ✓ | ✓ | ✓ | ✓ |
| Kimi | ✓ | ✓ | ✓ | ✓ |
| Google Antigravity（`agy`） | ✓（无「等待授权」） | ✓ | ✓ | ✓（需配置 statusLine 转发） |

Shell 和其他命令行程序也可以在 Tarmac 中运行，只是不显示 agent 状态。数据来源和接入方式见 [使用指南](docs/tarmac-guide.md#agent-识别状态与用量) 。

## 平台支持

| 平台 | 状态 |
| --- | --- |
| Linux x64 | Ubuntu 24.04 |
| Windows 11 x64 | PowerShell 与 OpenSSH 客户端 |
| macOS x64（Intel） | macOS 12+ |
| macOS arm64（Apple Silicon） | CI 构建、单测与打包（未做真机验证） |

## 安装

当前源码版本为 `0.4.0`，基于 Rust 和 GPUI。可以按以下步骤从源码构建，也可以下载已发布的安装包。 [Releases](https://github.com/keinYe/tarmac/releases)

从 `0.2.0` 升级前，先保存旧版会话中的工作并退出旧版。Rust 版沿用项目和会话记录，安装目录变更时可通过接入卡片更新 hooks。 [升级与卸载](docs/tarmac-guide.md#安装与升级)

### 从源码构建

编译需要 Rust stable（最低 1.100）。打包脚本与 PTY 测试夹具只使用 Node.js 24 的内置模块。

#### Linux x64

```bash
sudo apt-get install build-essential pkg-config libfontconfig1-dev libfreetype6-dev \
  libx11-dev libx11-xcb-dev libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libvulkan1
cargo build --locked --release -p tarmac -p tarmac-app
node scripts/package-rust.mjs --platform linux
```

从仓库根目录运行 `sudo apt install ./dist/package/Tarmac-0.4.0-linux-x64.deb`，再从应用菜单打开 Tarmac。也可以解压同目录下的 `.tar.gz` 后运行包内的 `tarmac-app`。

#### Windows 11 x64

安装 Visual Studio C++ 构建工具与带 `fxc.exe` 的 Windows SDK。在本机找不到 `fxc.exe` 时，将 PowerShell 的 `$env:GPUI_FXC_PATH` 设为其完整路径。需要向 Linux 远程主机推送同版本 CLI 时，从 Linux 端 `dist/package/` 复制 `tarmac-linux-x64` 并传给打包脚本。

```powershell
rustup target add x86_64-pc-windows-msvc
cargo build --locked --release --target x86_64-pc-windows-msvc -p tarmac -p tarmac-app
node scripts/package-rust.mjs --platform windows --linux-tarmac "C:/path/to/tarmac-linux-x64"
```

只使用本机会话时，打包命令可以省略 `--linux-tarmac` 参数。运行 `dist/package/Tarmac-win32-x64/tarmac-app.exe`。需要安装器时，用 Inno Setup 的 `ISCC.exe` 编译 `dist/package/` 下生成的 `.iss`。

#### macOS

需要 Xcode Command Line Tools。构建时启用 `runtime-shaders`，按架构选择 `x86_64-apple-darwin`（`x64`）或 `aarch64-apple-darwin`（`arm64`）。需要向 Linux 远程主机推送同版本 CLI 时，传入 `--linux-tarmac`：

```bash
rustup target add x86_64-apple-darwin
cargo build --locked --release -p tarmac -p tarmac-app --features runtime-shaders --target x86_64-apple-darwin
node scripts/package-rust.mjs --platform macos --arch x64 --linux-tarmac /path/to/tarmac-linux-x64
```

只使用本机会话时可以省略 `--linux-tarmac`。打包后在 `dist/package/` 下生成 `Tarmac-0.4.0-darwin-x64.dmg` 与 `.tar.gz`，将 `Tarmac.app` 拖入 `/Applications` 即可运行（Apple Silicon 将 `x86_64-apple-darwin`／`x64` 替换为 `aarch64-apple-darwin`／`arm64`）。

## 快速开始

1. 打开 Tarmac，按 `Ctrl+Shift+N` 新建一个 Shell。
2. 在 Shell 里 `cd` 到项目目录，运行 `claude`、`codex`、`kimi` 或 `agy`。
3. 再开几个会话，在左栏点击切换；左栏会显示每个 agent 的状态。
4. 按 `Ctrl+Shift+H` 显示右栏的输入记录与会话诊断。
5. 关掉的项目会留在「历史项目」中，单击即可在原目录重新打开 Shell。

完整说明见 [Tarmac 使用指南](docs/tarmac-guide.md) ，包括关闭行为、远程主机、hooks 安装、`tarmac ctl` 和排错。

## Tarmac 会改动什么

Tarmac 只在你明确授权后改动自身数据目录以外的文件：

| 位置 | 时机 | 说明 |
| --- | --- | --- |
| `~/.config/tarmac-app/` | 始终 | 会话注册表、输入记录、项目历史、日志与备份。每个 daemon 的数据目录也保存 agent token 计数、归属和采集断点（`usage.sqlite3`）。作为远程主机时还有贴进来的图片（会话结束即删除） |
| Claude、Kimi 的配置文件 | 在卡片中点「授权安装」后 | 只增删带 ` # tarmac-app` 标记的 hooks 条目，写入前备份，可以撤销 |
| shell 启动文件（`~/.zshrc` 等） | 在卡片中点「授权修改」后 | 仅在 shell 启动时自动进入 tmux 的情况下提示，改动行带标记，可以撤销 |
| `~/.ssh/tarmac_*` | 添加远程主机时 | Tarmac 专用的密钥和主机指纹文件，不改动已有的 `id_*`、`known_hosts` |
| 远程主机的 `~/.ssh/authorized_keys` | 首次连接时 | 追加一行带 `tarmac-app` 标记的公钥，移除主机时可以勾选删除 |

Tarmac 不读取 agent 的凭据，唯一的例外是 Kimi 额度：读取 Kimi 未过期的 access token，向 Kimi 官方接口请求 `/usages`，不刷新 token，也不写回凭据文件。

## 开发

```bash
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo test --locked --workspace --all-features
cargo build --locked -p tarmac
cargo run --locked -p tarmac-app
```

Linux 打包后运行 `node scripts/smoke-rust-package.mjs` 检查安装包。GitHub Actions 的 `Release` 工作流手动运行时会构建并打包 Linux、Windows 与 macOS（Intel／Apple Silicon）安装包。 [构建记录](https://github.com/keinYe/tarmac/actions/workflows/release.yml)

| 目录 | 内容 |
| --- | --- |
| `apps/tarmac-app/` | GPUI 桌面界面 |
| `apps/tarmac/` | `tarmac` CLI 与 daemon 入口 |
| `crates/` | 协议、平台适配、终端、agent 与会话核心 |
| `packaging/`、`scripts/` | 安装包模板、打包与冒烟检查 |

## 文档

- [Tarmac 使用指南](docs/tarmac-guide.md)
- [hooks 与用量接入](docs/app-hooks-usage.md)
- [远程主机规格](docs/app-remote-spec.md)
- 架构与规格：[App 方案](docs/app-architecture.md)、[Rust 规格](docs/app-rust-spec.md)
- [`tarmac ctl` 外部控制契约](docs/tarmac-ctl.md)
- [字体说明](docs/design/fonts.md)

## 已知限制

- 安装包尚未签名（macOS 未公证），暂不提供自动更新。
- 远程主机限 Linux x64。
- 文件浏览不支持拖拽移动、跨文件替换和 Git 写操作（暂存、提交等），HTML 只能在外部浏览器中预览。
- Linux 只在 Ubuntu 24.04 上验证过，Ubuntu 22.04 等其他发行版尚未验证。
- Apple Silicon（macOS arm64）仅在 CI 构建、单测与打包，尚未做真机验证。
- Codex 默认连接共享后台，Tarmac 只在能唯一确定对应关系时才显示它的状态和用量，否则显示「运行中」。

## 许可证

Tarmac 的代码以 [MIT 许可证](LICENSE) 发布。

打包分发的字体不在 MIT 许可范围内，各自遵循原有许可，许可文件随字体放在 `apps/tarmac-app/assets/fonts/`：

- Ubuntu Sans Mono 与 Ubuntu：Ubuntu Font Licence 1.0（`ubuntu-font-licence.txt`）。
- MiSans：[MiSans 字体知识产权许可协议](https://hyperos.mi.com/font-download/MiSans%E5%AD%97%E4%BD%93%E7%9F%A5%E8%AF%86%E4%BA%A7%E6%9D%83%E8%AE%B8%E5%8F%AF%E5%8D%8F%E8%AE%AE.pdf)（`misans-license.pdf`）。Tarmac 使用了 MiSans 字体，标题栏 Tarmac 名称的悬停提示中注明了这一点。

## 致谢

Tarmac 的界面与功能设计参考了 stormzhang 的 One；标题栏的用量配色和 Kimi 额度的读取方式参考了他的 [token-tracker](https://github.com/stormzhang/token-tracker) 。

Tarmac 基于 Rust、GPUI、alacritty_terminal、portable-pty 和 russh 构建。
