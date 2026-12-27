<p align="center">
  <img src="apps/tarmac-app/assets/tarmac.svg" width="96" alt="Tarmac logo">
</p>

<h1 align="center">Tarmac</h1>

<p align="center">在一个窗口里同时运行、切换和看管本机与远程主机上多个 AI coding agent 的桌面终端。</p>

<p align="center">
  <img src="https://img.shields.io/badge/version-0.4.2-blue" alt="version 0.4.2">
  <img src="https://img.shields.io/badge/platform-Linux%20%7C%20Windows%20%7C%20macOS-lightgrey" alt="platform Linux | Windows | macOS">
  <img src="https://img.shields.io/badge/status-preview-orange" alt="status preview">
  <img src="https://img.shields.io/badge/license-MIT-green" alt="license MIT">
</p>

日常开发里，代码与环境常常跑在远端 Linux 服务器或局域网开发机上，或者本机同时开着好几个 Claude Code、Codex、Kimi、Antigravity 窗口。靠一堆零散的终端与 SSH 窗口，很难看清哪个 agent 在干活、哪个在等你回答或授权，一旦断网、换电脑或误关窗口还会打断工作流。

Tarmac 把本机与多台 SSH 远程主机上的 agent 收进同一个原生桌面窗口：左栏按主机和项目目录实时列出所有会话与状态，中间是真正的终端，agent 照常留在它所在的机器上运行，交互方式与单独运行时完全一致。

## 功能

### 通过 SSH 使用远程主机的 Agents

把开发机、局域网主机、Tailscale 节点或云服务器上的 AI coding agent 直接接入本地桌面端，获得与本机几乎一致的多会话体验：

- **Agent 留在远程，不开放额外端口**：复用系统自带 `ssh`（支持局域网、Tailscale 等任意 SSH 可达网络），在远端执行单文件 `tarmac bridge` 对接远程 daemon，不新增网络监听端口。Agent、PTY、hooks 与历史用量库全部留在远程主机本地运行；关闭或退出桌面端时远程会话一律继续后台运行，网络中断后自动退避重连并按结构化快照无缝恢复终端画面。
- **首次连接自动部署密钥与单文件推送**：已配置免密登录、`ssh-agent` 或 `~/.ssh/config` 别名的主机可直接连接；尚未配置免密的主机可在「添加远程主机」界面走一次密码首次连接——确认 SHA-256 主机指纹后，Tarmac 自动生成专用密钥 `~/.ssh/tarmac_ed25519` 并把公钥追加到远端 `~/.ssh/authorized_keys`（不改动已有 `id_*` 和 `known_hosts`，不保存密码）。若远端缺少 `tarmac` 或版本不一致，可在确认后直接推送安装包内置的同版本单文件 `tarmac-linux-x64`（校验架构与 SHA-256）；默认启用 SSH 压缩（可按主机单独关闭），适配 Tailscale DERP 等弱网链路。
- **跨主机同窗管理与实时感知**：添加远程主机后，左栏按主机与项目目录分组（远程主机在前、本机在后），统一展示每台主机上各 agent 的运行状态、Context 水位条、模型／推理强度、未读提醒与桌面通知；底部「历史项目」合并汇总本机与所有远程主机的目录并用胶囊标明主机来源，点击即可在目标主机原目录新建 Shell。
- **远程会话直接粘贴与拖入图片**：远程主机上的 agent 读不到本机剪贴板。在远程会话里按 `Ctrl+V` 粘贴截图或拖入图片文件（PNG／JPEG／GIF／WebP，单张上限 20 MiB），Tarmac 会经既有 SSH 连接分片上传到远端临时目录，并将远端绝对路径填入输入框，让远程 agent 直接读图；会话退出时自动清理临时图片。
- **远程项目文件窗口与只读 Git 历史**：远程会话的项目同样支持打开独立文件窗口（浏览目录、语法高亮编辑、Markdown／图片预览、查看 Git 变更、快速打开与全文搜索，约每 2 秒自动同步，终端路径按住 `Ctrl` 点击直达，支持向远程会话插入路径与行号引用）和独立只读 Git 历史窗口（多泳道分支提交图、提交内文件列表、统一／并排 Diff 与插入提交引用）。
- **远程机器状态、跨主机用量与多端协作**：标题栏实时显示当前远程主机的 CPU、内存、物理网卡网速和对方本地时间；历史用量 Dashboard 支持汇总或按主机筛选本机与各远程主机的 Token 用量与 API 等值金额；支持多台电脑（如 Windows、macOS、Linux）同时连接同一远程主机，同一会话通过「在这里继续」协作接管而不互相抢占；远端 daemon 不继承 `SSH_*` 变量，移除主机时可勾选清理远端公钥。详见 [远程主机使用说明](docs/tarmac-guide.md#远程主机) 与 [远程主机规格](docs/app-remote-spec.md) 。

### 多会话终端与桌面体验

- **真终端，多会话**：每个会话是独立的 PTY，键盘、颜色、粘贴和鼠标原样交给 agent。切换会话不重启进程，也不从头回放；同一目录可以并行运行多个 agent。支持向开启鼠标上报的全屏 agent（如 Kimi、Claude Code）转发滚轮以及左／中键点击，按住 `Shift` 可回翻终端历史；在 agent 里直接拖动即可选中文字，右键复制选中内容或整个终端的内容。Windows 安装包随附官方 ConPTY 以兼容全屏 TUI，全平台内置 `Symbols Nerd Font Mono` 保障 Shell 提示符图标显示。
- **深浅双外观与全链路主题同步**：提供 Apple 风格的深色与浅色双主题（标题栏一键切换）。浅色模式下主界面、终端画布（含浅色 16 色 ANSI 调色板与最小对比度保护）、代码编辑器、检查器、Dashboard 与附属窗口同步切换，并将主题实时同步给本机与远程 daemon（自动按当前配色应答 `OSC 4/10/11/12` 颜色查询与 `DEC Mode 2031` 浅深色通知）。各窗口打开时按所在显示器可见工作区自适应尺寸。
- **模型、Context、用量与检查器**：终端顶部子栏显示当前会话的模型与 4 档推理强度指示器（缺少字段时优雅降级）；标题栏以圆环、分段条与双圆环呈现 Context 上下文占比、累计 token 构成与账户额度（各家支持范围见下表），点击展开毛玻璃浮层明细；按 `Ctrl+Shift+H` 开关右栏检查器，分栏查看按日分组可展开的「输入记录」与「诊断与配额」。
- **左栏项目状态与会话菜单**：项目行显示分支与未提交的改动文件数，agent 结束一轮后自动刷新，点击直达「变更」；Git worktree 自动归到主项目下并标明分支（只识别，不创建或删除）。右键会话可查看输入记录、打开文件窗口、在同一目录新建 Shell、复制 agent 会话 ID 或关闭会话。
- **历史用量统计 Dashboard**：从标题栏进入独立统计页，按年、月、周、日、近 7 天或近 30 天查看总 Token、API 等值金额、活跃天数与缓存命中率，配有 Token 构成条、热力图／月历／每日柱状图（可切换 Token 与金额）和按模型、项目、Agent 的排行，支持按本机／远程主机、项目和 agent 组合筛选。金额按内置的公开 API 单价折算，不是订阅账单；没有官方单价或模型未知的用量单独标明，不计入金额。历史记录按主机保存在各自的 `usage.sqlite3` 中，不设自动过期时间；统计范围见 [使用指南](docs/tarmac-guide.md#历史用量统计) 。
- **独立项目文件窗口**：双击左栏项目、点击项目行文件图标或按 `Ctrl+Shift+E`，即可在独立窗口中浏览与编辑该项目文件，与主终端并排对照，支持多项目窗口同时打开。提供语法高亮、Markdown 预览、图片预览、Git 改动与差异（统一／并排）、快速打开（`Ctrl+P`）和全文搜索（`Ctrl+Shift+F`）；可以把文件路径和行号插入任一会话的输入框，终端里的路径按住 `Ctrl` 点击即可打开；关闭附属窗口不会退出主窗口或结束会话。 [文件浏览](docs/tarmac-guide.md#文件浏览)
- **独立只读 Git 历史窗口**：点击左栏项目行 Git 图标、右键菜单或终端子栏入口，可在独立窗口中查看多泳道点线分支提交图、分支／Tag 胶囊，展开提交内的文件列表，并以统一或并排方式查看只读 Diff，支持点击复制完整 Hash 与向当前会话插入提交引用或文件路径（严格只读，不含 Git 写操作或 worktree 管理）。 [Git 历史（只读）](docs/tarmac-guide.md#git-历史只读)
- **会话恢复与桌面通知**：窗口断线后可重连仍在运行的会话；daemon 重启后可在原目录新开 Shell，或在条件满足时手动续接 Claude Code、Codex 对话。后台本机或远程会话进入「等待输入」或「等待授权」时弹出桌面通知，点击直接切回该会话。
- **系统信息、一键接入与外部控制**：标题栏以 CPU 圆环、内存进度条、网速和本地时间显示当前会话所在机器状态，点击展开明细；发现本机 Claude、Kimi、Antigravity 尚未接入 hooks（或 Antigravity statusLine）时提供先审阅、写入前备份、可撤销的一键接入卡片；`tarmac ctl` 让本机其他程序以一行 JSON 的方式查看和操控会话。

### 支持的 agent

| agent | 状态 | 输入记录 | token | 额度 |
| --- | --- | --- | --- | --- |
| Claude Code | ✓ | ✓ | ✓ | ✓（需配置 statusLine 转发或安装 token-tracker） |
| Codex（含 `--profile`） | ✓ | ✓ | ✓ | ✓ |
| Kimi | ✓ | ✓ | ✓ | ✓ |
| Google Antigravity（`agy`） | ✓（无「等待授权」） | ✓ | ✓ | ✓（需配置 statusLine 转发，接入卡片可一键配置） |

Shell 和其他命令行程序也可以在 Tarmac 中运行，只是不显示 agent 状态。数据来源和接入方式见 [使用指南](docs/tarmac-guide.md#agent-识别状态与用量) 。

## 平台支持

| 平台 | 状态 |
| --- | --- |
| Linux x64 | Ubuntu 24.04（同时支持作为 SSH 远程主机） |
| Windows 11 x64 | PowerShell 与 OpenSSH 客户端 |
| macOS x64（Intel） | macOS 12+ |
| macOS arm64（Apple Silicon） | CI 构建、单测与打包（未做真机验证） |

## 安装

当前版本为 `0.4.2`，基于 Rust 和 GPUI。推荐直接下载 [Releases](https://github.com/keinYe/tarmac/releases) 中已发布的安装包，也可以按以下步骤从源码构建。CI 构建的 Windows 与 macOS 安装包已内置同版本 `tarmac-linux-x64`，添加远程主机时可直接一键推送；Release 中也单独提供 `tarmac-linux-x64` 可执行文件用于 Linux x64 远程主机。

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

从仓库根目录运行 `sudo apt install ./dist/package/Tarmac-0.4.2-linux-x64.deb`，再从应用菜单打开 Tarmac。也可以解压同目录下的 `.tar.gz` 后运行包内的 `tarmac-app`。

#### Windows 11 x64

安装 Visual Studio C++ 构建工具与带 `fxc.exe` 的 Windows SDK。在本机找不到 `fxc.exe` 时，将 PowerShell 的 `$env:GPUI_FXC_PATH` 设为其完整路径。需要向 Linux 远程主机推送同版本 CLI 时，从 Linux 端 `dist/package/` 复制 `tarmac-linux-x64` 并传给打包脚本。

```powershell
rustup target add x86_64-pc-windows-msvc
cargo build --locked --release --target x86_64-pc-windows-msvc -p tarmac -p tarmac-app
node scripts/package-rust.mjs --platform windows --linux-tarmac "C:/path/to/tarmac-linux-x64"
```

只使用本机会话时，打包命令可以省略 `--linux-tarmac` 参数。打包脚本会自动随附官方 ConPTY（`conpty.dll` 与 `OpenConsole.exe`）。运行 `dist/package/Tarmac-win32-x64/tarmac-app.exe`，需要安装器时用 Inno Setup 的 `ISCC.exe` 编译 `dist/package/` 下生成的 `.iss`。

Windows ZIP 中的 `Replace-Tarmac-App.ps1` 可把同版本桌面端补丁覆盖到现有安装。 [使用步骤](docs/tarmac-guide.md#安装与升级)

#### 在 Linux 上交叉编译 Windows CLI

将 LLVM 和 cargo-xwin 加入 `PATH`，再从仓库根目录编译 Windows 版 `tarmac.exe`。桌面 App 的原生构建见上一节。 [cargo-xwin 安装说明](https://github.com/rust-cross/cargo-xwin)

```bash
rustup target add x86_64-pc-windows-msvc
cargo xwin build --locked --release --target x86_64-pc-windows-msvc -p tarmac
```

#### macOS

需要 Xcode Command Line Tools。构建时启用 `runtime-shaders`，按架构选择 `x86_64-apple-darwin`（`x64`）或 `aarch64-apple-darwin`（`arm64`）。需要向 Linux 远程主机推送同版本 CLI 时，传入 `--linux-tarmac`：

```bash
rustup target add x86_64-apple-darwin
cargo build --locked --release -p tarmac -p tarmac-app --features runtime-shaders --target x86_64-apple-darwin
node scripts/package-rust.mjs --platform macos --arch x64 --linux-tarmac /path/to/tarmac-linux-x64
```

只使用本机会话时可以省略 `--linux-tarmac`。打包后在 `dist/package/` 下生成 `Tarmac-0.4.2-darwin-x64.dmg` 与 `.tar.gz`，将 `Tarmac.app` 拖入 `/Applications` 即可运行（Apple Silicon 将 `x86_64-apple-darwin`／`x64` 替换为 `aarch64-apple-darwin`／`arm64`）。

## 快速开始

### 运行本机 Agents

1. 打开 Tarmac，按 `Ctrl+Shift+N` 新建一个 Shell，窗口会自动切换过去。
2. 在 Shell 里 `cd` 到项目目录，运行 `claude`、`codex`、`kimi` 或 `agy`。
3. 再开几个会话，在左栏点击切换；左栏会显示每个 agent 的状态与 Context 水位。
4. 按 `Ctrl+Shift+H` 显示右栏的输入记录与会话诊断。
5. 在「历史项目」中单击项目，或右键选择「新建 Shell」，即可在原目录重新打开 Shell。

### 连接 SSH 远程主机并使用远程 Agents

1. 点击左栏「＋ 添加远程主机」，填写远程 Linux x64 主机地址、用户名与端口（或直接填写 `~/.ssh/config` 中的 Host 别名）。
2. 点击「连接并检查」：若主机已配置免密登录会直接通过；未配免密时在弹窗确认主机指纹并输入一次密码，Tarmac 自动部署专用密钥（不保存密码）。
3. 若远端未安装同版本 `tarmac`，按提示确认一键推送客户端自带的 `tarmac-linux-x64`。
4. 连接成功后在远程主机分组中新建 Shell，运行远端的 `claude`、`codex`、`kimi` 或 `agy`；可直接 `Ctrl+V` 贴图、打开远程文件窗口与只读 Git 历史窗口，关闭本地客户端后远程会话照常运行。

完整说明见 [Tarmac 使用指南](docs/tarmac-guide.md) ，包括关闭行为、远程主机、hooks 安装、`tarmac ctl` 和排错。

## Tarmac 会改动什么

Tarmac 只在你明确授权后改动自身数据目录以外的文件：

| 位置 | 时机 | 说明 |
| --- | --- | --- |
| `~/.config/tarmac-app/`（macOS 为 `~/Library/Application Support/tarmac-app/`，Windows 为 `%APPDATA%\tarmac-app\`） | 始终 | 会话注册表、输入记录、项目历史、日志与备份。每个 daemon 的数据目录也保存 agent token 计数、模型、归属和采集断点（`usage.sqlite3`，从 0.4.1 或更早版本升级时另留一份 `usage.sqlite3.v1.bak` 备份）。作为远程主机时还有贴进来的图片（会话结束即删除） |
| Claude、Kimi、Antigravity 的配置文件 | 在卡片中点「授权安装」后 | 只增删带 ` # tarmac-app` 标记的 hooks 与 Antigravity statusLine 条目，写入前备份，可以撤销 |
| shell 启动文件（`~/.zshrc` 等） | 在卡片中点「授权修改」后 | 仅在 shell 启动时自动进入 tmux 的情况下提示，改动行带标记，可以撤销 |
| `~/.ssh/tarmac_*` | 添加远程主机时 | Tarmac 专用的密钥和主机指纹文件，不改动已有的 `id_*`、`known_hosts` |
| 远程主机的 `~/.ssh/authorized_keys` | 首次连接时 | 追加一行带 `tarmac-app` 标记的公钥，移除主机时可以勾选删除 |
| 远程主机的 `~/.local/share/tarmac/<版本>/tarmac` | 确认推送远程 CLI 时 | 存放与桌面端同版本的 Linux x64 `tarmac` 单文件，不覆盖旧版本文件 |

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
- 文件浏览与只读 Git 历史窗口均不支持 Git 写操作（暂存、提交、切换分支、worktree 管理等）；文件浏览不支持拖拽移动和跨文件替换，HTML 只能在外部浏览器中预览。
- 「API 等值」只覆盖能确定模型且有官方单价的用量，单价随版本更新；Claude Code 子代理的用量尚未采集。
- Linux 只在 Ubuntu 24.04 上验证过，Ubuntu 22.04 等其他发行版尚未验证。
- Apple Silicon（macOS arm64）仅在 CI 构建、单测与打包，尚未做真机验证。
- Codex 默认连接共享后台，Tarmac 只在能唯一确定对应关系时才显示它的状态和用量，否则显示「运行中」。

## 许可证

Tarmac 的代码以 [MIT 许可证](LICENSE) 发布。

打包分发的字体与第三方运行库各自遵循原有许可，许可文件随安装包分发：

- Ubuntu Sans Mono 与 Ubuntu：Ubuntu Font Licence 1.0（`apps/tarmac-app/assets/fonts/ubuntu-font-licence.txt`）。
- MiSans：[MiSans 字体知识产权许可协议](https://hyperos.mi.com/font-download/MiSans%E5%AD%97%E4%BD%93%E7%9F%A5%E8%AF%86%E4%BA%A7%E6%9D%83%E8%AE%B8%E5%8F%AF%E5%8D%8F%E8%AE%AE.pdf)（`apps/tarmac-app/assets/fonts/misans-license.pdf`）。Tarmac 使用了 MiSans 字体，标题栏 Tarmac 名称的悬停提示中注明了这一点。
- Symbols Nerd Font Mono（Shell 提示符图标）：MIT 许可（`apps/tarmac-app/assets/fonts/symbols-nerd-font-license.txt`），所含图标集的上游许可见 `symbols-nerd-font-readme.md`。
- Microsoft ConPTY（Windows 安装包随附 `conpty.dll` 与 `OpenConsole.exe`）：MIT 许可（`packaging/windows/conpty-license.txt`）。

## 致谢

Tarmac 的界面与功能设计参考了 stormzhang 的 One；标题栏的用量配色和 Kimi 额度的读取方式参考了他的 [token-tracker](https://github.com/stormzhang/token-tracker) 。

Tarmac 基于 Rust、GPUI、alacritty_terminal、portable-pty 和 russh 构建。
