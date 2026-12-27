# Tarmac 项目规范

## 项目定位

Tarmac 是面向 AI coding agent 的桌面终端。一个窗口里运行和切换多个会话，左栏按目录显示会话与状态，中间是真终端，右栏显示输入记录与诊断。支持同目录并行运行 Claude Code、Codex、Kimi 和 Antigravity 等。当前源码使用 Rust、GPUI 与 Cargo workspace，版本见 `Cargo.toml`。

## 公开仓库约束

- 本仓库公开发布（MIT）。不得写入私人信息：本机用户名与路径、真名、私有项目或工作项目名、对用户的称呼、内部链接。测试数据和示例用中性值（如 `/home/me`、`my-bot`、`Jane Doe`）。
- 开发进度、施工清单、验证记录和内部设计放在被忽略的 `.private/`（单独的私有 Git 仓库）：进度见 `.private/ROADMAP.md`，施工清单在 `.private/goals/`。公开文档不链接 `.private/` 中的内容。
- 提交使用 `keinye.dev@gmail.com`。
- 提交检查：`git config core.hooksPath .githooks` 启用后，pre-commit 检查暂存的文件名和新增行，commit-msg 检查提交信息，规则来自 `.private/blocklist.txt`（没有该文件时跳过；二进制文件不检查）。命中时修改内容，不得用 `--no-verify` 绕过；发现新的私人词汇时先加入 blocklist。

## 平台与技术边界

- 桌面目标平台为 Linux x64（Ubuntu 24.04）、Windows 11 x64 与 Intel macOS（x64）。macOS arm64 只在 CI 中构建、跑单测和打包，尚未在真机验收。远程主机限 Linux x64。
- Windows 专属行为须在 Windows 真机上验证。平台差异集中在 `crates/tarmac-sys`，业务模块不分别拼接 IPC 路径或 Shell 参数，不增加 `target_os` 分支。
- 模块边界、协议 v5 和数据兼容规则见 [Rust 规格](docs/app-rust-spec.md)。改动这些契约前先修改规格。
- 内部标识统一用 tarmac。数据目录名为 `tarmac-app`，PTY 环境变量使用 `TARMAC_*`，hook 与 Shell 启动文件标记为 ` # tarmac-app`。既有 hooks 依赖这些标识。
- hooks 与 statusLine 调用安装目录中的 `tarmac`。改 CLI 后须重新打包并安装，才会对真实 agent 生效。旧 hooks 的命令垫片及旧数据读取规则见 [Rust 规格](docs/app-rust-spec.md)。
- App 不读取 agent 凭据、不请求账号接口，唯一例外是 Kimi 额度：只用未过期的 access_token 请求官方 `/usages`，从不刷新 token、不写回凭证文件；边界见 [hooks 与用量](docs/app-hooks-usage.md)。
- 修改用户的 Shell 启动文件必须由用户在 App 卡片中点击授权，或者通过 CLI 的 plan → install 流程完成。不得静默修改，只撤销带 ` # tarmac-app` 标记的改动。
- Logo 源文件 `apps/tarmac-app/assets/tarmac.svg`。改动后用 `scripts/render-icon.py` 重新生成 PNG、`tarmac.ico` 和 `tarmac.icns`。
- `apps/tarmac-app/assets/fonts/` 的字体必须保持原始文件，不裁剪、不转换格式。许可文件随包分发，标题栏保留 MiSans 使用声明。见 [字体许可](docs/design/fonts.md)。
- `tarmac ctl` 是外部接口。改参数、JSON 字段、错误码或取行语义前先改 [契约](docs/tarmac-ctl.md)，再改实现并告知已知调用方。`remote-*` 请求不得 attach，也不得改变 owner 或 ready。

## 核心目录

- `apps/tarmac-app/`：GPUI 桌面端，连接 daemon，经 SSH 管理远程主机。主会话窗口之外，`files/` 与 `git_history/` 是按项目打开的独立窗口，由 `windows.rs` 登记；`widgets/` 是图形化进度组件和两类窗口共用的 Diff 视图。
- `apps/tarmac/`：单二进制 CLI，提供 daemon、hooks、statusLine、配置、`bridge` 和 `ctl`。
- `crates/`：共用协议、系统适配、终端模拟、agent 适配和会话核心。具体依赖方向见 [Rust 规格](docs/app-rust-spec.md) 第 1 节。
- `vendor/`：经 `[patch.crates-io]` 接入的上游补丁。升级时按 [补丁说明](vendor/README.md) 复核。
- `scripts/`、`packaging/`：打包、Linux 安装包冒烟和图标生成。
- `README.md` 面向使用者，完整功能说明在 [使用指南](docs/tarmac-guide.md)。用户可见行为变化时同步更新。

## 架构约束

- 正常关闭主会话窗口时，先处理各文件窗口的未保存改动；存在会话须经界面确认后结束本 daemon 及其 PTY。关闭文件窗口或 Git 历史窗口只关闭该窗口，不退出 App、不触发 `desktop-exit`。最小化、其他共享主窗口仍存活、崩溃或意外断线时保留后台。只操作当前 App 数据目录的会话；升级不自动终止已存活的旧 daemon。
- 附属窗口的 render 会读写 `TarmacAppView`，gpui-pre 的三处行为因此必须照顾：`open_window` 会同步画首帧，所以在 `TarmacAppView` 更新内打开窗口要放进 `cx.defer`；正在处理某个窗口的事件时 GPUI 已取出该窗口，从它自己的事件里关闭它也要 `cx.defer`；`update_in` 取的是实体最近渲染的窗口，主窗口的后台任务用 `app.rs` 的 `update_main`，不用 `update_in`。
- 日常远程连接只经系统 `ssh` 执行对方的 `tarmac bridge`，daemon 不新增网络监听。首次连接用 `russh` 使用一次密码，不保存、不写日志；Tarmac 的 SSH 文件只新建或更新 `~/.ssh/tarmac_*`，不改动用户已有的 SSH 文件。两端 App 与协议版本必须一致。远程 ID 的 `<主机 id>:` 前缀对渲染代码不透明；hooks 与 Shell 启动文件卡片只对本机会话出现。见 [远程主机规格](docs/app-remote-spec.md)。
- 项目文件浏览与只读 Git 历史的读写只经 daemon 的协议 v5 请求，只限注册表中会话的工作目录（`git-show` 不返回项目目录外的改动），越界检查在 daemon 内完成，本机与远程同一套规则；不做任何 Git 写操作。见 [Rust 规格](docs/app-rust-spec.md) 第 14、15 节。
- agent 的 transcript、rollout 等记录是各家未公开的内部格式。解析必须容错，失败时降级为「运行中」，不推测数据，不刷屏报错。

## 验证入口

- `cargo fmt --all --check`、`cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`、`cargo test --locked --workspace --all-features`。PTY 集成测试需要 Node.js 运行测试夹具，任务数据放 `.tmp/`。
- `cargo build --locked --release -p tarmac -p tarmac-app` 后用 `node scripts/package-rust.mjs --platform linux` 打包，再用 `node scripts/smoke-rust-package.mjs` 检查 Linux 包和旧命令兼容垫片。其他平台构建见 [README](README.md)。
- 本地合并与发版独立。推送与 Cargo 版本一致的 `v<版本>` tag 才触发 [Release 工作流](.github/workflows/release.yml) 创建草稿，人工检查后发布。手动运行工作流仅生成构建产物。

## 项目红线

- 不自动 git commit / push；不自动发布。
- 修改 `~/.codex`、`~/.claude`、`~/.kimi-code`、`~/.gemini` 下的配置或安装 hooks，必须逐项单独确认并可卸载。
