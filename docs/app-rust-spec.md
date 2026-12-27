# Tarmac Rust 架构与协议规格

> 本文描述当前 Rust／GPUI 源码。已发布的 Electron 0.2.x 和它的文档可从对应 Git 标签获取。Rust 版的发布与真机验收独立于源代码合并。
> 选型依据见 [App 方案](app-architecture.md) 第 3 节。本文写的是新代码必须遵守的边界与契约；旧版行为以现有规格为准（[M0](app-m0-spec.md) 、[M1](app-m1-spec.md) 、[远程主机](app-remote-spec.md) 、[hooks 与用量](app-hooks-usage.md) 、[ctl 契约](tarmac-ctl.md) ）。功能与这些规格保持一致，除非本文明确写出差异。

## 1. 模块与依赖方向

| 位置 | 职责 | 允许依赖 |
|---|---|---|
| `crates/tarmac-proto` | 纯逻辑，不做 I/O：协议 v4 的消息类型、帧编解码与限额、版本检查、数据目录与 IPC 地址的算法（以显式的平台参数表示）、token 的生成、校验与比较、基于任意读写流的同步／异步客户端、`ctl` 契约类型 | — |
| `crates/tarmac-sys` | 进程树、前台进程、cwd、命令行；系统采样（CPU、内存、物理网卡收发）；默认 Shell 与参数；Shell 启动文件的计划、安装与撤销；token 文件的原子写入与读取、文件归属与权限检查；Unix socket 与 named pipe 传输；项目文件的路径边界、原子写入与回收站（0.4.0，第 14 节）；macOS 上把 App 随包字体注册到本进程，供 CoreText 按名称回退 | proto |
| `crates/tarmac-term` | alacritty_terminal 封装（权威与非权威两种实例）、终端查询应答、结构化快照、按 UTF-8 字符边界切分输出记录、记录序号与 ack 记账、屏幕文本提取 | proto、sys |
| `crates/tarmac-agents` | 统一的 Agent 适配接口：识别、hook 解析、安装方案、用量来源、屏幕审批识别、resume 命令；每家 agent 一个子模块 | proto、sys、term |
| `crates/tarmac-core` | PTY 托管、会话生命周期、注册表与历史、租约互斥、状态汇总、socket 服务；项目文件服务（读写、监听、Git、搜索，0.4.0，第 14 节） | 以上全部 |
| `apps/tarmac` | 单个 `tarmac` 可执行文件：daemon、`hook`、`statusline`、`ctl`、`bridge`、安装命令、旧命令形式的兼容入口。Windows 下为控制台子系统，不链接 GPUI | 以上全部 |
| `apps/tarmac-app` | 桌面界面：窗口、终端视图、标题栏、接入卡片、通知、远程主机、项目文件浏览（0.4.0，第 15 节） | proto、sys、term、agents；**不链接 core**，只经 socket 与 daemon 通信 |
| `vendor/` | 打过补丁的上游 crate，经根 `Cargo.toml` 的 `[patch.crates-io]` 接入；每个补丁的原因、上游版本和复核方法写在 `vendor/README.md` | — |

- 依赖只能沿上表从下往上指向更底层的 crate，`cargo tree` 中不得出现反向依赖。
- 平台差异只在 `tarmac-sys` 内用 `cfg` 区分；其他 crate 与 app 不写 `target_os` 分支，窗口和输入法的平台差异由界面框架处理。唯一的例外是 `tarmac-proto` 用来取得当前平台的那一处（例如 `Platform::current()`）。macOS 分支必须能编译，行为以真机验收为准。
- 平台进程能力归 `tarmac-sys`，CLI 与旧命令兼容入口由 `apps/tarmac` 提供。

## 2. 协议 v4

> 0.4.0 起升为协议 v5：本节规则不变，帧中的 `v` 改为 `5`，文件请求与事件见第 14 节。用量统计的可选扩展见第 16 节。

### 2.1 传输与鉴权

- 地址与 v3 相同，见第 4 节：Linux 与 macOS 用数据目录下的 `daemon.sock`（目录权限 0700），Windows 用 named pipe。地址保持不变，新旧版本才能互相发现，这是旧 daemon 检测（4.3）的前提。
- Windows 上第一个请求必须是 `auth`，携带数据目录中 `daemon.token` 的内容，否则断开；POSIX 不发 `auth`。

### 2.2 帧

- 一帧是一行 UTF-8 JSON，以 `\n` 结束；包括换行符在内不超过 8 MiB。
- 每一帧都带 `v: 4`。请求另带 `id`（1～64 个字符的字符串），daemon 用同一个 `id` 回一个 `result` 帧：`{v, type: "result", id, ok, value?, error?}`。
- 二进制数据（终端输出、输入、上传）一律用标准 base64。
- 下列情况下，接收方返回明确的错误并断开连接，任何一端都不得 panic：帧超过限额、非 UTF-8、不是合法 JSON、`type` 未知、字段缺失或类型错误、版本不符。daemon 能解析出 `id` 时先回 `result` 错误再断开。
- 版本不符：daemon 收到 `v ≠ 4` 的请求时，回 `{v: 4, type: "result", id, ok: false, error: "protocol version mismatch", protocol: 4}` 并断开。客户端收到 `v = 3` 的帧时，判定为旧版 daemon 仍在运行，按 4.3 处理；收到其他版本号时报告版本不符并断开。两端不做向下兼容。

### 2.3 请求

除下表注明的差异外，语义、校验和错误文本与 v3 相同（v3 定义在 `packages/protocol/src/index.ts`）。`remote-*` 系列请求的契约见 [tarmac-ctl.md](tarmac-ctl.md) ，v4 不改变其中任何参数、字段、错误码或取行语义。

| 请求 | 字段 | 与 v3 的差异 |
|---|---|---|
| `auth` | `token` | 无 |
| `list` | — | 返回的 `SessionInfo` 去掉 `replay`，新增可选的 `title` |
| `desktop-register` | `appId?`、`theme?` | 返回可选能力版本 `usageStatsVersion`、`gitHistoryVersion`、`terminalThemeVersion` |
| `set-theme` | `theme`（`"dark"` \| `"light"`） | 协议 v5 可选扩展（需 `terminalThemeVersion: 1`）：同步权威终端默认配色与 Mode 2031 通知 |
| `desktop-exit` | `confirmed?` | 无 |
| `create` | `options`（command、args、cwd、cols、rows、env?、provider?、origin?） | 无 |
| `attach` | 会话标识、`ifFree?` | 成功后先发一个 `snapshot`，再发后续记录（2.5） |
| `detach`、`close` | 会话标识 | 无 |
| `ack` | 会话标识、`seq` | 去掉 `part`：快照不再分片 |
| `input` | 会话标识、`data`、`binary?` | 无 |
| `resize` | 会话标识、`cols`、`rows` | 无；尺寸范围 cols 2～500、rows 1～200 |
| `read` | 会话标识、`seq` | 无 |
| `hook` | `event`（HookEnvelope） | 无；statusLine 转发同样经 `hook` 上报 |
| `shutdown` | — | 无 |
| `remote-list`、`remote-screen`、`remote-text`、`remote-key`、`remote-close`、`remote-create` | 见 ctl 契约 | 无 |
| `workspace` | `paths` | 结果每项可带 `worktreeOf`（15.10） |
| `system` | — | 无 |
| `upload` | 会话标识、`uploadId`、`kind`、`part`、`parts`、`data` | 无 |

会话标识即 `sessionId`、`instanceId`，实例不匹配时返回 `stale session instance`。

### 2.4 服务端事件

| 事件 | 字段 | 说明 |
|---|---|---|
| `snapshot` | 会话标识、`seq`、`cols`、`rows`、`format`、`data` | 结构化快照（第 3 节），一帧发完，`seq` 是快照已包含的最后一条记录 |
| `output` | 会话标识、`first`、`chunks` | 连续的输出记录 `first`～`first + chunks.length - 1`，每条记录是一个 base64 块 |
| `resize` | 会话标识、`seq`、`cols`、`rows` | 尺寸变化本身也是一条记录，与输出共用同一个序号 |
| `info` | `session` | 一次只带一个会话，客户端按 `sessionId` 合并；完整列表用 `list` |
| `resync` | 会话标识、`reason` | 客户端丢弃本地状态并重新 `attach` |

### 2.5 记录、序号与流控

- daemon 给每个会话的 PTY 输出块和尺寸变化按到达顺序编号，序号从 1 开始，每条记录加 1。
- 客户端必须按序号逐条应用：先恢复快照，再应用序号大于 `snapshot.seq` 的记录。发现缺号或重复时，视同收到 `resync`。
- **输出块的边界由 daemon 决定，客户端不得合并或切分**：每条输出记录要单独交给模拟器。daemon 只在完整的 UTF-8 字符边界处切分记录。这样两端模拟器的输入分块完全相同，不会因为上游 vte 0.15.0 在 UTF-8 字符跨块时的已知缺陷（会吞掉下一个字符）而分叉。
- 流控沿用 v3：客户端用 `ack` 确认已处理的序号。未确认的数据超过 2 MiB 时，daemon 暂停向这个连接发送；落后到 daemon 已不保留所需的记录时，daemon 发 `resync`。

### 2.6 限额

| 项目 | 值 |
|---|---|
| 帧 | 8 MiB |
| 单个 hook 载荷 | 4 MiB |
| 单连接未确认输出 | 2 MiB |
| hook 客户端超时 | 500 ms |
| 终端滚动历史（daemon 与界面一致） | 2000 行 |
| `remote-text` 文本 | 1 MiB |
| `remote-screen` 行数 | 2000 |
| 上传：单片／单张 | 1 MiB／20 MiB，PNG、JPEG、GIF、WebP |

## 3. 终端与快照

- daemon 为每个会话持有一个**权威**实例：它应答终端查询（DA、DSR、颜色、窗口尺寸等），应答写回 PTY。界面中的实例是**非权威**实例，对查询一律不应答，对应旧版 `query-guard` 的语义。两种实例由 `tarmac-term` 的同一个类型以模式参数区分。
- 两端的模拟器配置必须一致：滚动历史 2000 行，关闭 kitty 键盘协议（`kitty_keyboard = false`，与旧版 xterm.js 一致），关闭 OSC 52 剪贴板（与旧版一致）。权威实例应答的查询与 alacritty_terminal 支持的范围一致：DA1、DA2、DSR 5／6、DECRQM、CSI 18 t、OSC 4／10／11／12 颜色查询；同时支持 DEC Mode 2031 主题通知（`CSI ? 2031 h/l`、`CSI ? 2031 $ p`、`CSI ? 996 n` 与主题切换时上报 `CSI ? 997 ; 1/2 n`），并按当前同步的 `TerminalTheme`（默认 `dark`）回答 OSC 4／10／11／12 默认前景色、背景色与光标色查询。kitty 键盘协议在上游修复 `push_keyboard_mode` 栈溢出问题之前保持关闭。
- 快照：`format = 1`，`data` 为 base64(zstd 级别 3(postcard(TermSnapshot)))。TermSnapshot 包含整个 `Term` 状态（主屏与备用屏网格、滚动区、光标与保存的光标、字符集、模式、制表位、滚动区域、颜色、光标样式、标题与标题栈、键盘模式栈），以及 vte 解析器状态（未完成的转义序列、同步更新缓冲、REP 用的上一个字符）。快照只在两条记录之间生成。
- alacritty_terminal 与 vte 的补丁只增加序列化能力，不改变解析行为，放在 `vendor/`。升级任一上游版本时，必须复核补丁并重新跑往返语料测试。
- 解码失败、`format` 不认识或状态不一致时，返回错误，由上层重新 `attach`，不得 panic。快照只保证同一 `format` 版本内可读，不做跨版本迁移。
- 选区、vi 模式、滚动位置等纯界面状态不由 daemon 下发。
- 屏幕文本提取（`remote-screen`、Codex 审批识别）只读权威实例。

## 4. 数据目录兼容

### 4.1 位置与地址

默认目录与 IPC 地址沿用 v3 的计算规则，并由 `tarmac-proto` 的平台测试覆盖。

- 默认数据目录：Linux 为 `$XDG_CONFIG_HOME`（仅在它是绝对路径时使用），否则为 `~/.config`；macOS 为 `~/Library/Application Support`；Windows 为 `%APPDATA%`，缺省时用 `<home>\AppData\Roaming`。在此之后接 `tarmac-app/m0`。环境变量 `TARMAC_DATA_DIR` 可整体替换这个目录。
- POSIX socket：`<数据目录>/daemon.sock`，解析为绝对路径后不超过 100 字节，超过时报错，提示换用更短的数据目录。
- Windows pipe：`\\.\pipe\tarmac-` 后接 `sha256(小写用户名 + "\0" + 小写绝对数据目录)` 的十六进制前 32 位。
- token：`<数据目录>/daemon.token`，内容为 64 位小写十六进制加换行。写入时先写同目录临时文件（权限 0600）并 fsync，再 rename；读取时内容不合格就视为没有 token；比较用常数时间算法。只有 Windows 要求 token。

### 4.2 文件格式

- 重构版直接读写旧版的现有文件。在数据目录（`m0/`）中有：`registry.json`、`events.jsonl`、`read.json`、`daemon-leases/`、`hook-failures/`、`shell-rc-backups/`、`uploads/`、`tarmac-runtime.json`、`daemon.log`。在上一级 `tarmac-app/` 中，App 使用 `projects.json` 与 `hosts.json`。
- `hook-failures/` 存放 hook 命令投递失败时留下的标记，只对其中写明的会话实例有意义。有存活会话时，daemon 每 500 ms 统一读取一次（不是每个会话各读一次），把原因记到对应会话，随即删除已读的标记；会话已不存在的标记直接删除。每次最多处理 1000 个，旧版本积累的标记分批清完。无法解析的标记超过 60 秒才删除，以免误删正在写入的文件；文件名或类型不符的内容不动。
- `registry.json` 只在会话状态有变化时写入，会话带有错误状态本身不算变化。
- 只允许追加新字段，已有字段的含义不变；读取时容忍未知字段，改写文件时保留它们。文件损坏时不静默覆盖，保留原文件并报告错误，与旧版一致。
- `registry.json` 的 `v` 是存储格式版本，与协议版本无关。在格式仍与旧版兼容期间，重构版继续写 `v: 3`，以便回退到旧版时仍能读取。
- 新增的界面状态文件为 `tarmac-app/ui-state.json`。它取代旧版 localStorage 中的「当前选中会话」；升级时这一项会丢失一次。
- Electron 留在 `tarmac-app/` 下的缓存既不读也不删；卸载说明中写明可以手动清理。
- 用量统计使用独立的 `m0/usage.sqlite3`（自定义数据目录时直接放在该目录下），存储与兼容规则见第 16.3 节。

### 4.3 旧 daemon 检测

App 或 CLI 连到同一地址后，如果发现对方是协议 v3（2.2），提示用户二选一：「结束旧会话并升级」，或「退出，继续使用旧版」。不自动结束旧 daemon，也不连接或接管它的会话。`tarmac ctl` 遇到旧 daemon 时返回 `failed`，错误信息说明原因；契约本身（包括默认的 `--data-dir`）不变。

## 5. hooks 与 statusLine 升级

- 新的固定命令形式为 `<安装目录>/tarmac hook <provider> …` 与 `<安装目录>/tarmac statusline <provider> [--forward <命令>]`。` # tarmac-app` 标记与 `TARMAC_*` 环境变量不变。
- 兼容垫片：安装包在旧命令指向的位置放一个转发入口，把参数原样交给 `tarmac`。旧命令有两种形式，Linux 为 `ELECTRON_RUN_AS_NODE=1 '<安装目录>/Tarmac' '<…>/cli.cjs' …`，Windows 为 `<…>/dist/native/tarmac-native.exe cli …`。这样，用户尚未改写的旧 hooks 仍然有效。垫片保留 1～2 个版本后删除。
- App 发现旧形式的条目时，在接入卡片中按原流程（方案 → 授权 → 备份 → 可撤销）改写为新形式，不自动改写。
- hook 与 statusLine 冷启动的目标为 p95 ≤ 20 ms（旧版约 100 ms）。比较时双方都要记录磁盘 I/O 压力，并且持久化不得阻塞 hook 应答。

## 6. 远程主机

- 远程主机只需要单个 `tarmac` 可执行文件。Release 工作流单独生成 `tarmac-linux-x64`，App 安装包也附带该文件。远程主机支持 Linux x64。
- 连接时如果两端版本不一致，App 经已建立的 SSH 连接、在用户确认后推送同版本的 `tarmac`：推送到按版本分开的目录（如 `~/.local/share/tarmac/<版本>/tarmac`），上传后校验 sha256，不覆盖正在运行的旧文件。每次推送都要确认，不提供「以后都同意」。对方旧 daemon 仍在运行时，按 4.3 提示。
- 首次连接与测试 SSH 服务端采用 `russh = "0.65.4"`（Apache-2.0，`default-features = false, features = ["ring", "flate2", "rsa"]`，复用工作区已有的 `ring` 密码库）；日常连接、架构识别与推送传输经系统 `ssh` 命令完成，并经 `ssh -G` 为 `russh` 解析 `~/.ssh/config` 中的主机别名。SSH 的其他约束与旧版相同，见 [远程主机规格](app-remote-spec.md) 。

## 7. 验证入口

- `cargo fmt --all --check`、`cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`、`cargo test --locked --workspace --all-features`。
- 目标：`x86_64-unknown-linux-gnu`、`x86_64-pc-windows-msvc`、`x86_64-apple-darwin`；`aarch64-apple-darwin` 只在 CI 中构建和跑单测，不发包。
- 平台行为以真机为准：Windows 与 macOS 的分支在 Linux 上只能证明能编译。

## 8. Agent 适配接口（`tarmac-agents`）

- 各家 agent 的知识都放在 `tarmac-agents` 中，一家一个模块（`claude`、`codex`、`kimi`、`agy`），统一实现 `Agent` trait。core 与界面只通过这个 trait 和注册表（`agents()`、`agent(provider)`、`identify(process)`）访问 agent。只有某一家独有的行为才由该模块单独导出 API，例如 Codex 的 rollout 关联、Kimi 的 `/usages` 额度。

| 能力 | trait 方法 | 默认（不支持时） |
|---|---|---|
| 识别进程与 profile | `identify` | — |
| 启动器解包（如 npm Codex） | `unwraps_to` | 不解包 |
| hook CLI 向上查找 agent 祖先 | `is_hook_ancestor` | — |
| hook 输入校验与规范化 | `hook_payload` | — |
| hooks 安装方案（计划 → 应用 → 备份 → 检查） | `hooks()` 返回 `HookConfig` | 不提供安装 |
| statusLine `--forward` 转发 | `forwards_status_line` | 不支持 |
| hooks 能否报告「等待授权」 | `reports_permission` | 能 |
| 用量记录（只读本会话的确切记录） | `usage_reader` | 无 |
| statusLine 中的额度 | `status_line_limits` | 无 |
| 额度共享账户 | `account_key` | 不共享 |
| 屏幕审批识别 | `approval_on_screen` | 否 |
| 重启后续上对话 | `resume_command` | 不支持（规则在恢复会话时定义） |

- 通用状态机（`state::StateTracker`、`IdleClock`）与旧版语义一致：等待输入持续 2 分钟显示为空闲；只有 daemon 观察到的前台进程能绑定 tracker，hook 本身不能。
- 安装方案只增删以 ` # tarmac-app` 结尾的条目，用户文件的其他内容和键顺序保持不变；应用前必须先展示方案，文件自计划以来被改过就拒绝应用；旧文件复制到数据目录的 `hook-config-backups/`；不跟随符号链接。
- 环境由调用方注入（`AgentEnv`：home、cwd、会话的启动环境变量），adapter 不读取运行进程自身的环境，所以测试与各会话互不影响。
- 网络只经调用方注入的 `HttpClient`。只有 Kimi 额度会用到它，凭据边界见 [hooks 与用量](app-hooks-usage.md) 。trait 不提供读取凭据的通用能力。
- agent 的 transcript、rollout 等记录是未公开的内部格式：解析必须容错，失败时不推测数据，降级为「运行中」。

## 9. Daemon 本体与 CLI（`tarmac-core`、`apps/tarmac`）

### 9.1 会话与运行实例模型

- 每个会话由 `sessionId`（UUID v4）和当次运行 `instanceId`（UUID v4）标识；`SessionInfo`（协议 v4）含 `title`（由 `tarmac-term` 的 OSC 0/2 追踪）且去掉了 v3 的 `replay`。
- PTY 通过 `portable-pty`（Windows 走安装包随附的 ConPTY，见第 12 节）创建；启动环境注入 `TERM=xterm-256color`、`COLORTERM=truecolor`、`TERM_PROGRAM=Tarmac`、`TARMAC_SOCKET`、`TARMAC_SESSION_ID`、`TARMAC_INSTANCE_ID`、`TARMAC_HOOK_FAILURE_DIR`，并在要求 token 时注入 `TARMAC_TOKEN`；清除继承的 `ELECTRON_RUN_AS_NODE` 与 `TERM_PROGRAM_VERSION`；未在 `options.env` 显式传入 `NO_COLOR` 时从子进程环境删除。
- 每个存活会话在 `tarmac-core` 中持有一个 `Terminal(Mode::Authoritative)`、一个 `OutputChunker`（按完整 UTF-8 字符边界切分）和一个 `OutputLog`（默认保留 8 MiB）。终端查询应答写回 PTY；同步更新（DEC 2026）超时由主循环驱动 `flush_sync`。
- 会话进程退出或收到 `close`/`shutdown` 时：先终止根进程，等待 1500 ms 宽限期，超时后经 `tarmac_sys::process::kill_tree` 清理进程树；清理该会话 `uploads/<sessionId>/`，持久化并广播最新状态，最后释放该会话的 owner 控制权。

### 9.2 `attach`、输出流与流控

- 客户端发送 `attach { sessionId, instanceId, ifFree? }`：
  - 若 `ifFree == true` 且当前已有其他未断开的 `owner` 连接（且非同一 `appId` 的重连），返回 `SESSION_BUSY`（`"session controlled by another connection"`），不切换 owner。
  - 若切换了之前的 `owner`，向旧 `owner` 发送 `ServerEvent::Resync { reason: "control transferred to another connection" }` 并清除其 attach/ready 状态。
  - 截取权威终端的结构化快照 `snapshot = terminal.snapshot()` 与当时 `seq = output_log.last_seq()`，建立 `Subscriber::new(seq)`，设置 `target = seq`（未收到 `ack(seq >= target)` 前 `ready = false`，拒绝 `input` 与 `resize`），先发送 `ServerEvent::Snapshot { seq, cols, rows, format: 1, data }`，再回 `attach` 的 `Result(SessionInfo)` 并泵送积压记录。
- `OutputLog` 中的连续 `Record::Output` 打包为一条 `ServerEvent::Output { first, chunks }` 发送，**保留每条记录在 `OutputChunker` 中的原始边界**（单帧未编码负载上限 1 MiB，超过即切到下一帧）；遇到 `Record::Resize` 则发送 `ServerEvent::Resize { seq, cols, rows }`。
- 每个订阅连接未确认字节上限为 `UNACKED_OUTPUT_BYTES`（2 MiB）；超出后暂停推送直到收到 `ack`。若订阅者落后于 `OutputLog` 保留窗口（`Error::Behind`），发送 `ServerEvent::Resync { reason: "replay log was compacted past this connection" }` 并取消该连接的 attach 状态与 owner。
- 单连接同时在途请求超过 32 个、单帧超过 `FRAME_BYTES`（8 MiB）、未认证请求（Windows token 模式下首个请求必须是 `auth`）、或单连接写队列积压超过 `FRAME_BYTES`（8 MiB）时，断开连接并只将原因写入 `daemon.log`。

### 9.3 租约、桌面生命周期与外部控制

- **数据目录租约**：POSIX 沿用 `<data_dir>/daemon-leases/` 符号链接单调票据（`tarmac:active:<pid>:<nonce>:<sha256>`，与旧版 Node daemon 互通互斥）与 `tarmac-runtime.json`（`{app: "tarmac-app", version: 1}`）；已有无标记 socket 时拒绝启动。Windows 依赖 named pipe `first_pipe_instance(true)` 保证单实例独占。
- **桌面生命周期**：`desktop-register` 登记桌面连接并记录可选 `appId`（≤ 64 字节）；`desktop-exit { confirmed? }` 在仍有其他存活桌面连接时返回 `"detached"`，在无其他桌面且存在存活会话或在途 `create` 且 `confirmed != true` 时返回 `"confirmation-required"`，否则返回 `"shutdown"` 并在返回后优雅停机。
- **`tarmac ctl` 与 `remote-*`**：逐条遵守 [tarmac-ctl.md](tarmac-ctl.md)。`remote-list` 实时探测前台进程；`remote-screen`/`remote-text`/`remote-key`/`remote-close` 在写入前等终端解析队列排空，且写操作经会话级串行队列按到达顺序在同一个检验回合中实时重算前台 PID 与 `--expect-pid` 比对；全部 `remote-*` 不 `attach`、不改变 `owner` 或 `ready`。

### 9.4 存储兼容、hook 响应路径与日志

- **注册表 `registry.json`**：读取支持 `v: 1`（单会话迁移为已退出会话）、`v: 2` 与 `v: 3`；兼容期间继续写 `v: 3` 并保留条目中的未知字段；损坏或版本不认识时拒绝启动且不覆盖原文件。启动恢复出的历史会话一律标为 `alive: false`、`agent: null`、`hooks.verified: false`。写入通过单写者后台合并队列写 `registry.tmp` → fsync → `rename` → `sync_directory`。
- **输入记录 `events.jsonl` 与 `read.json`**：启动 `initialize()` 扫描并截断不完整末尾行并 `sync_all()`（不完整末尾置可见提示但不阻塞终端）；`read.json` 原子写入并按已有记录上限裁剪。运行期 `accept()` 立即追加写入 `events.jsonl`（写入失败立即返回错误并进入 poisoned），而 `fsync` 默认采用 50 ms 后台批合并并在 `shutdown`/`stop` 前强制 `sync()`（不在 hook 500 ms 同步应答路径里阻塞等待 `fsync`）。
- **hook 响应路径**：`receive_hook` 在 Linux 上先做轻量前台校验（`/proc/<root>/stat` 与 `/proc/<pid>/stat` 确认已绑定的前台进程仍在当前终端前台组内时免去全表扫描），内存更新 `state`、`history`、`hook_usage`、`status_line_limits` 并立即返回 ACK；`persist()` 与 `refresh_usage` 在后台异步驱动，避免 `claude agents --json` 或大记录读取拖慢 hook 应答。
- **上传与日志**：`uploads/<sessionId>/` 在会话进程退出时删除、daemon 启动时清空；`daemon.log` 单文件上限 1 MiB，轮转保留 `daemon.log.1`，只记录错误与连接关闭原因，不记录终端内容、hook 载荷或用户输入正文。

### 9.5 单二进制 `apps/tarmac`

- 单二进制提供子命令：`daemon`、`hook`、`statusline`、`ctl`、`bridge`、`config`（`snippet` / `plan` / `install` / `uninstall`）、`shell-rc`（`plan` / `install` / `uninstall`），并接受可选的前导 `cli` 参数（兼容旧 Windows `tarmac-native.exe cli …` 入口）。
- `tarmac bridge` 只在 POSIX 上运行；启动时若目标数据目录无监听器，清理环境变量中的 `TARMAC_*` 与 `SSH_*` 后脱离终端拉起 `tarmac daemon --data-dir …`；输出一行 `BridgeHeader`（`tarmacBridge: 1`，`protocol: 4`）后透明转发 stdio 与 daemon socket 字节流。
- `tarmac ctl` 忽略继承的 `TARMAC_*`，永不拉起 daemon，遇到 v3 旧 daemon（`ClientError::is_legacy_daemon`）返回 `code: "failed"` 并说明原因，遇到 v4 不支持的 `remote-*` 返回 `code: "unsupported"`。

## 10. 桌面界面本机功能（`apps/tarmac-app`）

### 10.1 依赖边界与界面底座

- `apps/tarmac-app` 只允许依赖 `tarmac-proto`（开启 `tokio` 特性）、`tarmac-sys`、`tarmac-term`、`tarmac-agents` 与界面层 crate（`gpui-pre =0.3.14`、`gpui-pre-platform =0.3.14`，特性为 `wayland`、`x11`、`font-kit`，并转发可选的 `runtime-shaders` 特性到 `gpui_platform/runtime_shaders`）；**禁止链接 `tarmac-core`**，一切会话控制与状态查询均经 `tarmac_sys::transport` 与 `tarmac_proto::AsyncClient` 通过本地 socket／named pipe 与 daemon 通信。
- 本机界面骨架先以纯 GPUI 原语实现（与 `gpui-component v0.11.0` 锁定同一版 `gpui-pre =0.3.14`，后续组件库按需零冲突接入）。0.4.0 起项目文件浏览引入 `gpui-component =0.11.0`（编辑器、Markdown 视图等，见第 15 节）。`apps/tarmac-app/src/` 内不得出现 `cfg(target_os|unix|windows)` 分支或 `unsafe`；X11 XIM 中文输入补丁通过工作区 `vendor/xim-ctext` 与 `vendor/zed-xim` 接入。

### 10.2 窗口、字体与主题

- 交互与视觉规格见 [apple-ui-redesign.html](design/apple-ui-redesign.html) 。Linux 窗口标识（Wayland `app_id`／X11 `WM_CLASS`）为 `tarmac`。主窗口采用 44 px 统一顶栏、292 px 左栏、自适应中栏终端与可切换的 312 px 右栏检查器。主窗口与独立附属窗口（项目文件窗口、Git 历史窗口）均按触发窗口所在显示器的可用工作区（`visible_bounds`）自适应裁剪尺寸与最小尺寸，避免在高 DPI 缩放或小屏上越界，多附属窗口采用轻微级联偏移。
- **双主题与图形化进度**：`apps/tarmac-app/src/theme.rs` 提供 Apple 风格的深色与浅色两套语义色板（`ThemeMode` 持久化于 `ui-state.json` 的可选 `themeMode` 字段，默认深色）。切换外观时，终端画布、终端 16 色 ANSI 调色板、文件窗口代码编辑器（`gpui-component`）同步切换；浅色终端内对淡化文字采用向背景色插值并启用最小对比度保护，同时经协议向本机及已连接远程 daemon 同步 `TerminalTheme`（需 `terminalThemeVersion: 1`），使 CLI agent 可通过 OSC 10／11／12 或 DEC Mode 2031 感知浅色背景。百分比与构成类指标统一使用进度圆环或胶囊进度条呈现（`apps/tarmac-app/src/widgets/`）：
  - 标题栏收口为四枚交互胶囊：`Context` 上下文圆环（`<60%` 正常、`60–84%` 关注、`≥85%` 提醒压缩；上限未知时降级为虚线圆环＋绝对值）、`Token` 累计分段构成条、`账户配额` 双圆环（`<50%`／`50–79%`／`≥80%`）、`系统监控`（CPU 圆环＋内存胶囊条＋网速）；点击弹出毛玻璃质感 Popover 查看明细。
  - 左栏会话行底部展示当前 Context 占用水位条与推理等级简标；底部「历史项目」区将本机与全部远程主机的历史项目合并按最近使用排列，每行右侧用主机来源胶囊（本机／在线远程／离线远程）标记归属。
  - 终端顶部子栏展示当前 Agent 徽标、当前模型与 4 格推理强度胶囊（缺失推理级别时仅显模型名，原生 Shell 隐藏）、当前路径及独立 Git／文件窗口快捷按钮。
  - 右栏升级为检查器（Inspector），顶部分段切换「输入记录」与「诊断与配额」，诊断区以进度条和分组圆角列表展示 Context、模型／推理、缓存命中率与配额健康度。
- 启动时加载 `apps/tarmac-app/assets/fonts/` 中的五份原始字体（含 `Symbols Nerd Font Mono`），查找顺序见第 12 节。标题栏保留 MiSans 使用声明悬停提示，见 [字体说明](design/fonts.md)。
- 本机快捷键：`Ctrl+Shift+N` 在当前会话目录（无会话时取 App 当前工作目录）新建 Shell；`Ctrl+Shift+H` 切换右栏检查器显示。

### 10.3 状态模型、连接状态机与关闭生命周期

- **UI 状态文件**：`<数据目录父目录>/ui-state.json` 保存当前选中会话 ID、外观主题（`themeMode`）、Diff 布局（`diffLayout`，见 15.11）、通知静音与文件窗口持久化状态，原子写入（`0700` 目录、`0600` 临时文件后 `rename`），容忍并保留未知字段；JSON 损坏时不静默覆盖并报错，保持与 4.2 一致。
- **后台驻留与恢复上限**：每个存活会话在界面侧持有一个常驻的 `tarmac_term::Terminal(Mode::NonAuthoritative)`（只被动接收快照与输出流，不应答终端查询）；同一会话在未进入 `ready` 前连续遭遇流故障或断连超过 3 次（`PANE_RETRIES = 3`）后停止自动重连，仅在用户主动点击时重置并重连。
- **daemon 连接状态机**：
  - 首次连接按 `TARMAC_DATA_DIR`（未设置则取 `default_data_dir`）解析端点，握手顺序为：`auth`（Windows `token_required` 时）→ `list` → `desktop-register { appId }`（每次启动生成的 UUID v4）。
  - 首次未发现存活监听器时只拉起一次同级 `tarmac` 可执行文件（`TARMAC_BIN` 或 `current_exe()` 同目录下的 `tarmac`）以 `daemon --data-dir <dir>` 后台启动，随后按 500 ms 间隔重试连接。
  - 若对方返回协议 v3 帧（`ClientError::is_legacy_daemon()`），立即切换到 `LegacyDaemon` 状态并停止自动重连与拉起新 daemon，界面弹出二选一提示（「结束旧会话并升级」／「退出继续用旧版」），绝不自动终止旧会话。
  - **多窗口关闭生命周期**：App 区分唯一的主会话窗口与附属独立窗口（项目文件窗口、Git 历史窗口）。关闭任一附属独立窗口只检查该窗口自身的未保存改动（仅文件窗口适用）并释放其监听与窗口句柄，**不得退出 App 或触发 `desktop-exit`**。只有关闭主会话窗口时才汇总全部已打开文件窗口的未保存改动，关闭全部附属窗口后执行 `exit_desktop` 语义：发送 `desktop-exit`；`detached` 立即退出；`confirmation-required` 弹出确认后发 `desktop-exit { confirmed: true }`、关闭重连并等待 daemon 断开；daemon 不可达时提示「取消」／「仅退出 App」。

### 10.4 模块职责划分（G5 检查点 2～5 及 UI 重设计扩展）

- 共享契约由 `src/theme.rs`、`src/widgets/`、`src/state.rs`、`src/daemon.rs`、`src/app.rs` 与 `src/main.rs` 定义；其余模块各自独立演进：
  - `src/widgets/`：纯 GPUI 图形化进度与界面原语（进度圆环与同心双环、胶囊条、分段构成条、推理强度指示器、差异比例条、分段控件与 Popover 容器），以及两类独立窗口共用的虚拟化 Diff 视图 `diff.rs`；
  - `src/terminal/`：GPUI 终端渲染与输入视图、顶部模型／推理子栏、键盘编码、IME 预编辑、选区复制粘贴与后台 `TerminalStream`；
  - `src/sidebar/`：项目目录分组与折叠、项目行改动文件数与 Git／文件双独立窗口入口、worktree 嵌套、会话右键菜单触发、未读／状态点与 Context 水位条、本机与远程统一的历史项目区、新建会话入口；
  - `src/panels/` 与 `src/titlebar/`：右栏检查器（输入记录与诊断／配额分段）、44 px 标题栏四枚仪表胶囊、Popover 与系统采样展示；
  - `src/files/` 与 `src/git_history/`：按项目独立的项目文件窗口与只读 Git 历史窗口（见第 15 节）；
  - `src/cards/`：hooks 安装／旧条目升级／撤销卡片、Shell 启动文件卡片、退出确认与旧 daemon 升级提示、添加/编辑/移除远程主机及单文件推送确认对话框；
  - `src/remote/`：远程主机配置（`hosts.json`）、`russh` 首次连接与测试 SSH 服务端、`ssh -G` 别名解析、系统 `ssh` 隧道连接 `tarmac bridge`、单文件自动推送及远程剪贴板/拖放图片分片上传；
  - `src/notify/`：桌面通知去抖、前台抑制、静音与点击路由纯逻辑控制器（零平台代码）。

- 终端滚轮按当前终端模式处理。程序请求鼠标上报时，实时视口中的滚轮按协商的鼠标格式送入 PTY。备用屏启用 Alternate Scroll 且未请求鼠标上报时，滚轮发送对应方向键。普通屏使用自身的滚动历史，按住 `Shift` 可在普通屏暂时绕过鼠标上报。

### 10.5 会话右键菜单

- 左栏存活会话行支持右键菜单，沿用项目行菜单的样式、贴边与关闭方式（`Esc`、点击菜单外）。「上次会话（可恢复）」行不提供。
- 菜单作用于鼠标所指的会话，不必是当前会话。右键本身不切换会话，也不改变未读数；菜单打开期间该行描边标明目标。

| 菜单项 | 行为 | 置灰条件 |
| --- | --- | --- |
| 查看输入记录 | 切换到该会话，打开右栏检查器并选中「输入记录」 | — |
| 打开文件窗口 | 打开或激活所在项目的文件窗口 | — |
| 在此目录新建 Shell | 在会话所在主机、所在项目行的目录中新建 Shell | 远程主机未连接 |
| 复制会话 ID | 复制 agent 自己的会话 ID（`agentSessionId`），可用于该 agent 的续接命令；不是 Tarmac 的 `sessionId` | Shell 会话，或尚未取得 |
| 关闭会话 | 与会话行的「×」相同，直接关闭，不另加确认 | 远程主机未连接 |

- 不可用的项置灰，不隐藏，保持各项位置固定；「复制会话 ID」置灰时在右侧写明原因。
- 菜单记录打开时的 `sessionId` 与 `instanceId`。会话在菜单打开期间结束或实例改变时关闭菜单，不对新实例执行操作。
- 全部使用现有请求，不改协议。菜单不包含 worktree 的创建、转入或清理（见 15.10）。

### 10.6 终端选择与复制

- 拖动选择文字，双击选词，三击选行。`Ctrl+Shift+C` 复制选区，`Ctrl+C` 始终发给程序。
- 程序开启鼠标上报时：
  - 前台是 agent 的会话，左键单击交给 agent，按住拖动在本地选择文字。按下时先不上报：指针移到另一个单元格即开始选择，不再上报；未移动就松开时，补报按下与松开。
  - 其他会话（Shell 中的 vim、tmux 等）的左键按下、拖动、松开全部交给程序，按住 `Shift` 拖动才在本地选择。
- 终端内任意位置右键打开菜单（用 `NativeMenu`），右键不上报给程序，也不改变选区：

| 菜单项 | 行为 | 条件 |
| --- | --- | --- |
| 在文件浏览中打开 `<路径>` | 见 15.5 | 指针在项目路径上才出现 |
| 复制 | 复制打开菜单时的选区内容。之后的输出即使覆盖了选区，仍复制当时选中的文字 | 没有选区时置灰 |
| 复制全部内容 | 复制滚动历史与当前屏幕（全屏程序只有当前屏幕），规则同 `remote-screen` 的合并换行：自动折行的行合并，去掉行尾空格；另去掉末尾空行。完成后提示行数 | — |

- 选区在发送按键、点击、滚轮或粘贴时清除。仅向程序上报鼠标移动（DECSET 1003）不清除选区，否则在全屏程序中选中文字后一移动鼠标就无法复制。
- 只写入 App 所在机器的剪贴板；程序发出的 OSC 52 仍然忽略（见第 3 节）。

## 11. 系统通知（G7）

- **触发规则**：本机或远程已连接主机中，存活会话的 `AgentView.activity` 从非目标状态切换为 `Waiting`（等待输入）或 `Permission`（等待授权）时触发桌面通知；App 启动首次拉取列表、或远程主机断线重连首次同步列表时只建立状态基线，不补发历史通知。
- **抑制与去抖**：
  - 窗口处于激活状态且当前正选中该会话时，不发送通知。
  - 手动静音开启（`ui-state.json` 中 `notificationsMuted: true`，可通过标题栏「通知 / 静音」开关切换）时，不发送通知。
  - 同一会话进入同一目标状态在 30 秒内去抖只发一次；若状态从 `Waiting` 升级为 `Permission`，允许突破同会话冷却立即补发高优先级通知。
- **点击行为**：用户点击通知时激活并将窗口置前，切换到目标会话；若该会话已退出或已被关闭，则置前窗口并在顶部显示「该会话已退出」轻提示。
- **托盘与角标**：0.3.0 首发不增加系统托盘图标与未读角标。
- **平台实现与降级**：所有系统通知 OS 适配全部收口在 `crates/tarmac-sys/src/notify/`，`apps/tarmac-app/src/notify/` 不得出现平台 `cfg` 或 `unsafe`：
  - Linux：调用系统 `notify-send -a Tarmac -A default=打开会话`（利用桌面环境的系统免打扰设置并等待动作回传）；
  - Windows：通过 WinRT Toast 通知（环境变量传参给宿主脚本，不拼命令行）并在后台等待激活事件；
  - macOS：在后台调用系统通知脚本发送通知；
  - 任一平台调用失败或不可用时静默降级，仅写 stderr/日志，不阻塞界面或 daemon 通信。

## 12. 安装包与旧命令兼容垫片（G7）

- **共同打包内容**：三平台分发包均包含桌面端 `tarmac-app`、单文件核心 `tarmac`、原始 4 份字体文件及其完整许可（`ubuntu-font-licence.txt`、`misans-license.pdf`，见 `docs/design/fonts.md`）、`LICENSE`、应用图标，以及供远程自动推送使用的 Linux x86_64 单文件 `tarmac-linux-x64`（供 `resolve_linux_tarmac_bin` 查找）。
- **字库与资源查找优先级**：`tarmac-app` 启动按 `TARMAC_FONT_DIR` → 可执行文件同级 `fonts/` → `../Resources/fonts/`（macOS `.app`）→ 构建期仓库相对目录的顺序加载原始字体。
- **各平台安装包与旧命令兼容垫片（垫片保留 0.3.0、0.4.0，计划于 0.5.0 移除）**：
  - **Linux（`.deb` 与 `.tar.gz`）**：安装到 `/opt/tarmac/`，`/usr/bin/tarmac` 软链到 `/opt/tarmac/tarmac`，安装 `/usr/share/applications/tarmac.desktop`（`StartupWMClass=tarmac`）与 `/usr/share/icons/hicolor/scalable/apps/tarmac.svg`。`/opt/tarmac/Tarmac` 为轻量 POSIX shell 包装垫片：当检测到 `ELECTRON_RUN_AS_NODE=1` 且首个参数以 `cli.cjs` 结尾时直接 `shift` 并 `exec /opt/tarmac/tarmac "$@"`（不启动 GUI、维持 hook 冷启动性能），否则启动 `/opt/tarmac/tarmac-app`。
  - **Windows（Inno Setup `.exe` + 便携 `.zip`）**：Inno Setup 安装器默认采用非管理员 per-user 模式安装到 `%LOCALAPPDATA%\Programs\Tarmac` 并创建开始菜单快捷方式；在 `resources\app\dist\native\tarmac-native.exe` 放置 `tarmac.exe` 副本作为旧 Windows hook 命令垫片（`tarmac` 主程序直接接受并剥离前导 `cli` 参数）。`tarmac.exe` 同级随附微软 `Microsoft.Windows.Console.ConPTY` NuGet 包中的 x64 `conpty.dll` 与 `OpenConsole.exe`，并附 `ConPTY-LICENSE.txt`（MIT）。打包脚本固定版本和 sha256，从 NuGet 下载后缓存在 `<target>/conpty/`。`portable-pty` 优先加载同级的 `conpty.dll`。系统自带的 conhost 不会把 `?1049h` 转发给终端，鼠标模式也只在程序开启 VT 输入时才转发，全屏 agent 因此无法用滚轮。缺少 `OpenConsole.exe` 时，`conpty.dll` 会静默退回系统 conhost，所以两个文件必须一起放。
  - **macOS（x86_64，开发构建）**：脚本可构建标准 `Tarmac.app` 目录并封装未签名 `.dmg`。Intel 真机验收前仅用于开发验证。
- **安装、升级与卸载边界**：
  - 安装、升级与卸载绝不修改 `~/.claude`、`~/.codex`、`~/.kimi-code`、`~/.gemini` 或用户的 Shell 启动文件，也不终止本机存活的旧 daemon（用户自行重启后若遇到 v3 仍按 4.3 弹窗提示）；
  - 卸载说明提示用户可先经接入卡片或 `tarmac config uninstall` 清理 hooks，并可按需手动清理 Electron 遗留缓存。
- **Release 工作流**：Linux x64 与 Windows x64 在原生 runner 构建并打包。与 Cargo 版本一致的 Git tag 触发草稿 Release。手动运行只保留构建产物，同时检查 macOS 两种架构的编译和单测。

## 13. 重启后恢复会话（G7）

- **元数据与协议扩展**：
  - `registry.json` 继续写入 `"v": 3`，条目新增可选 `restore` 对象（记录最近工作目录 `cwd`、绑定过的 `provider`、`agentSessionId`、`profile`、是否同一会话期间发生过多个 agent 会话切换的 `ambiguous` 标志及是否允许恢复的 `restorable` 标志），兼容保留未知字段。
  - 协议 v4 `SessionInfo` 追加可选 `restore: Option<SessionRestore>`，由 daemon 在 `list()` / `view()` 时动态补充实时字段 `cwdExists` 与跨会话重复会话 ID 的 `ambiguous` 检查；从 v1/v2/v3 旧注册表读取且没有 `restore` 的历史记录（包括从 `selectedHistory` 迁移出的记录）在存在有效历史标识且曾存活时按 `restorable` 处理，仍保持 `alive: false`、`agent: null`、`hooks.verified: false`。
  - 显式调用 `close` 关闭存活会话时不保留重启恢复记录；对已退出历史会话调用 `close` 会清空其恢复记录并立即持久化、广播。
- **实测 Agent 续接命令（`Agent::resume_command(agent_session_id, profile)`）**：
  - 所有传给命令参数的 `agent_session_id` 与可选 `profile` 必须通过安全校验（非空、长度 ≤ 256 字节、不含空白或控制字符、不以 `-` 开头）。
  - `Claude`（实测 2.1.332）：`claude --resume <agent_session_id>`。
  - `Codex`（实测 0.172.0）：无 profile 时为 `codex resume <agent_session_id>`；带合法 `profile` 时为 `codex -p <profile> resume <agent_session_id>`。
  - `Kimi`（2.7.2）与 `Agy`（1.5.18）：首发返回 `None`，仅提供在原目录新建 Shell。
- **防续错降级与操作规则**：
  - **永不自动执行**：重启后全部历史会话均标为未运行，必须由用户主动点击执行。
  - **严格降级条件**：仅当 `restore.restorable == true`、`cwd_exists == true`、非 `ambiguous`、provider 为 `Claude` 或 `Codex` 且 `agent_session_id`（及可选 `profile`）合法无歧义时提供「续接对话」入口；若缺少/不合法 ID、存在多候选/跨会话 ID 冲突或 provider 不支持续接，则降级为「在原目录新建 Shell」并显示原因；若原目录已不存在，仅提供「移除记录」。
  - 执行「续接对话」或「在原目录新建 Shell」时直接以 `CreateOptions` 启动对应命令或默认 Shell，并移除旧的已退出恢复记录。

## 14. 协议 v5：项目文件请求（0.4.0）

> 0.4.0 规格，实现中。实现落地前代码仍为协议 v4；第 2 节在 v5 中只把帧里的 `v` 改为 `5`，其余规则不变。交互原型见 [file-mode.html](design/file-mode.html) 。

### 14.1 版本与兼容

- 协议版本升为 5：所有帧带 `v: 5`；`tarmac bridge` 握手中的 `protocol` 为 `5`。v4 的全部请求与事件在 v5 中保持原义。
- 两端不做向下兼容。App 或 CLI 收到 `v = 3` 或 `v = 4` 的帧时，都按 4.3 判定为旧版 daemon 仍在运行并给出二选一提示；远程主机版本不一致时沿用第 6 节的单文件推送流程。`tarmac ctl` 的契约不变。

### 14.2 项目根与路径

- 文件请求都带 `root`（客户端看到的会话工作目录，绝对路径）。daemon 只接受等于本机注册表中某个会话（存活或已退出）工作目录的 `root`：会话创建时的目录、恢复记录中的目录，或存活会话当前前台进程的目录（左栏按它分组）；比较时两边都先规范化。否则返回 `not-project`。daemon 对 `root` 规范化后使用；同一连接可同时访问多个项目。
- 路径字段（`path`、`from`、`to`）是相对 `root` 的路径，只用 `/` 分隔：不得为空，不得以 `/` 开头，不得含 `.`、`..`、空段、反斜杠或 NUL，UTF-8 长度不超过 4096 字节；Windows 上另拒绝含 `:` 的段与保留设备名（`CON`、`PRN`、`AUX`、`NUL`、`COM1`～`COM9`、`LPT1`～`LPT9`，不区分大小写、不论扩展名）。违反时返回 `bad-path`。
- 解析：读请求对目标规范化；写请求规范化父目录后拼接最后一段，POSIX 上不跟随最后一段的符号链接。结果必须位于规范化后的 `root` 之内（Windows 不区分大小写，并处理 `\\?\` 前缀），否则返回 `outside-root`。
- 指向 `root` 之外的符号链接在列表中标记 `outside: true`：可以读取其内容与元数据，不能写入；对链接本身的重命名与删除只作用于链接。
- 项目根是用户主目录或文件系统根目录时，项目为只读，所有写请求返回 `read-only`，界面提示在具体项目目录下开会话后再编辑。
- 边界防止的是界面越权与远程链路上的错误请求；同一用户的其他进程不在防护范围内。

### 14.3 请求

| 请求 | 字段 | 结果 |
|---|---|---|
| `fs-project` | `root` | `{root, readOnly, trash, git}`：规范化后的根、是否只读、回收站是否可用、是否为 Git 仓库且找得到 `git` |
| `fs-list` | `root`、`path`（空串表示根） | `{entries: [{name, kind: "file"\|"dir"\|"symlink", size, mtime, ignored, outside}], truncated}`；单目录最多 10000 项，按名称排序，不含 `.git` |
| `fs-stat` | `root`、`path` | `{kind, size, mtime, version?}`；`version` 只对 ≤ 50 MiB 的普通文件给出 |
| `fs-read` | `root`、`path`、`offset`、`length`（≤ 1 MiB） | `{data, size, mtime, version, binary, bom}`：`data` 为 base64；`version` 是整个文件内容的 SHA-256 十六进制；`binary` 表示前 8 KiB 含 NUL；`bom` 表示以 UTF-8 BOM 开头 |
| `fs-write` | `root`、`path`、`data`、`baseVersion`（字符串，或 `null` 表示文件必须不存在） | `{version, mtime}`；单次写入 ≤ 5 MiB；同目录临时文件写入、fsync 后原子替换，保留原文件权限 |
| `fs-create` | `root`、`path`、`kind: "file"\|"dir"` | `{}`；已存在返回 `exists` |
| `fs-rename` | `root`、`from`、`to` | `{}`；目标已存在返回 `exists`，不覆盖 |
| `fs-delete` | `root`、`path`、`mode: "trash"\|"permanent"` | `{}`；`trash` 在回收站不可用时返回 `trash-unavailable`，不自动改为永久删除 |
| `fs-watch` | `root`、`paths`、`coalesceMs` | `{}`；用新集合替换本连接对该项目的监听集合，`paths` 为空时撤销本连接对该根目录的监听，即使该项目已离开会话注册表；每项目最多 512 条；`coalesceMs` 限制在 50～5000 |
| `git-status` | `root` | `{available, branch?, files: [{path, status: "M"\|"U"\|"D"}], truncated}`；暂存与未暂存合并对比 HEAD，未跟踪算 `U`，不识别重命名；最多 5000 条 |
| `git-diff` | `root`、`path` | `{diff, binary, truncated}`：统一 diff 文本（3 行上下文，≤ 2 MiB）；未跟踪文件为全新增 |
| `git-log` | `root`、`allBranches`、`limit?`（1～200，默认 100）、`after?`（分页锚点 hash） | `{available, branch?, commits: [{hash, parents, refs: [{name, kind: "head"\|"branch"\|"remote"\|"tag"}], author, timestampSec, subject, onCurrent}], nextAfter?, truncated}`；按拓扑与时间序返回项目所在仓库的提交历史（`allBranches` 不含 `refs/stash`），只读；`after` 指向的提交已不存在时返回 `not-found` |
| `git-show` | `root`、`hash`（7～40 位小写十六进制） | `{hash, parents, author, timestampSec, subject, body?, files: [{path, status: "A"\|"M"\|"D"\|"R", added, removed, diff, binary, truncated}], truncated}`；只含项目目录内的文件改动，`path` 相对项目根（项目根是仓库子目录时不返回目录外的文件）；总响应 diff 上限 2 MiB，只读 |
| `fs-search` | `root`、`searchId`、`query`、`regex`、`caseSensitive` | `{}`；结果以事件返回（14.4）；同一连接新的搜索会取消旧的 |
| `fs-search-cancel` | `searchId` | `{}` |
| `fs-index` | `root` | `{paths, truncated}`：不含被忽略文件与 `.git` 的全部文件相对路径，最多 50000 条 |

- **v5 可选扩展与兼容**：
  - `desktop-register` 的成功结果新增可选能力字段 `gitHistoryVersion: 1`（与第 16.4 节 `usageStatsVersion` 同机制）。App 仅向本次注册声明了 `gitHistoryVersion: 1` 的连接发送 `git-log`／`git-show`；缺少该字段的旧 v5 daemon 上，Git 历史窗口明确提示「该主机版本不支持 Git 历史查询」，不触发未知请求断连。
  - `TokenUsage` 新增可选字段 `context?: {usedTokens, limitTokens?, usedPercent?}`；`AgentView` 新增可选字段 `model?: string` 与 `reasoningEffort?: "low" | "medium" | "high" | "xhigh"`。上述字段均采用 `skip_serializing_if = "Option::is_none"` 且读取时允许缺失，不影响旧版客户端／daemon 解析，也不改变 `tarmac ctl` 既有字段语义。
  - `git-log` 与 `git-show` 的 `hash`／`after` 参数在 daemon 严格校验为 7～40 位 ASCII 十六进制字符且不得以 `-` 开头，防止参数注入；仅限 14.2 规定的会话项目目录，不包含任何 Git 写操作或 worktree 操作。

- 读取流程：先 `fs-stat`；`size > 50 MiB` 不读取（`fs-read` 返回 `too-large`）；否则按 1 MiB 分片读取，任一分片的 `version` 与首片不同，客户端从头重读。
- 写入的 `baseVersion` 与磁盘上当前内容的 `version` 不同时返回 `changed`，不写入。
- 文件请求在 daemon 的阻塞线程池中执行，同时最多 4 个，不占用 hook 应答路径（9.4）。

### 14.4 事件

| 事件 | 字段 | 说明 |
|---|---|---|
| `fs-changed` | `root`、`paths`、`git` | 监听集合内的目录或文件发生变化（按 `coalesceMs` 合并）；`git` 为真表示 `.git/HEAD` 或 `.git/index` 变化，客户端应刷新 Git 状态 |
| `fs-search-hits` | `searchId`、`hits: [{path, line, col, len, text}]` | 每批最多 100 处；`text` 为所在行，截断到 400 字符 |
| `fs-search-done` | `searchId`、`total`、`truncated`、`error?` | 搜索结束；`total` 上限 1000；正则无效时带 `error` |

- 监听只覆盖客户端声明的路径（展开的目录非递归、打开的文件），另加项目的 `.git/HEAD` 与 `.git/index`；连接断开或监听集合清空时释放。
- 本机客户端使用 `coalesceMs = 100`，远程客户端使用 `2000`。

### 14.5 错误

错误结果的 `error` 为下列代码之一，另带 `message` 说明：`not-project`、`bad-path`、`outside-root`、`read-only`、`not-found`、`not-dir`、`exists`、`changed`、`too-large`、`trash-unavailable`、`limit`、`io`。任何请求都不得导致 daemon panic；超出 14.3 所列上限时返回 `limit` 或在结果中带 `truncated`。

### 14.6 实现位置与依赖

- `crates/tarmac-sys`：路径规范化与越界判定、原子写入、回收站与可用性判断（`trash` 5.4.0）。平台差异只在这里。
- `crates/tarmac-core`：v5 请求分发、读写与文件操作、监听（`notify` 8.2.x）、Git（调用系统 `git`）、搜索与索引（`ignore` 0.4、`grep-searcher` 0.1、`grep-regex` 0.1）。
- Git 调用：状态用 `git -c core.fsmonitor=false -c status.renames=false status --porcelain=v2 -z --untracked-files=all`，工作区 diff 用 `git -c core.fsmonitor=false diff HEAD --no-color --no-ext-diff --no-textconv -U3 -- <path>`，提交历史用 `git -c core.fsmonitor=false log --topo-order --decorate=full --format=...`（`allBranches` 为真时加 `--exclude=refs/stash --all`，否则取 `HEAD`，修订参数后一律跟 `--`；带 `after` 时流式读取到锚点后的一页即结束进程），单次提交修改用 `git -c core.fsmonitor=false show --relative --no-color --no-ext-diff --no-textconv --format=... --patch -U3 <hash> --`（在项目根执行，`--relative` 排除项目目录外的改动并输出相对项目根的路径）；环境设 `GIT_OPTIONAL_LOCKS=0`、`GIT_TERMINAL_PROMPT=0`、`LC_ALL=C`，Windows 不弹控制台窗口。找不到 `git`、不是仓库或空仓库无提交时返回 `available: false` 或空列表；不执行任何 Git 写命令。
- 搜索遵守 `.gitignore`、`.ignore` 与全局忽略规则，跳过 `.git/` 与二进制文件。

## 15. 项目文件窗口与独立 Git 历史窗口

> 交互以最新原型 [apple-ui-redesign.html](design/apple-ui-redesign.html) 为准（原嵌入式原型 [file-mode.html](design/file-mode.html) 保留为 0.4.0 历史参考）；本节写实现必须遵守的规则。原型 v5 已包含 0.4.2 的内容。

### 15.1 布局、独立窗口与入口

- 项目文件浏览与 Git 历史均以**独立桌面窗口**打开（经 GPUI `cx.open_window` 创建），不再嵌入替换主窗口中栏；主窗口始终保持终端与左栏常驻，方便并排对照 Agent 输出与代码／提交修改。
- 项目以 `(主机, 项目根)` 标识，项目根是左栏分组的会话工作目录。同一项目的同类窗口（文件窗口或 Git 历史窗口）按 `(窗口类型, 主机, 项目根)` 去重，已打开时激活置前，不重复创建。
- **文件窗口入口**：双击左栏项目行；项目行悬停时右侧的文件窗口图标；项目行右键菜单「打开文件窗口」；终端顶部子栏「文件」按钮；全局快捷键 `Ctrl+Shift+E`（唤起或激活当前会话对应项目的独立文件窗口）。单击项目行仍为折叠／展开；双击时第二次点击撤销第一次造成的折叠，再打开或激活文件窗口。
- **Git 历史窗口入口**：左栏项目行悬停时右侧（紧邻文件图标左侧）的 Git 历史图标；项目行右键菜单「查看 Git 历史」；终端顶部子栏「Git 历史」按钮；文件窗口标题栏「Git 历史」按钮。
- 独立窗口使用统一 Apple 风格标题栏（项目名、当前分支胶囊、主机来源胶囊与根目录路径），提供一键插入当前文件／提交引用到主窗口活跃会话的按钮，并提供到同项目另一类窗口的按钮（文件窗口为「Git 历史」，Git 历史窗口为「文件」）。项目行右键菜单「关闭文件窗口」只在该项目的文件窗口打开时可用。关闭任一独立窗口仅释放该窗口自身状态与监听，不退出主窗口或影响 daemon（见 10.3）。
- 可同时打开多个项目的独立文件窗口与独立 Git 历史窗口；文件窗口仍保留各自的标签、展开目录、侧栏视图与搜索词。

### 15.2 文件浏览区

- 左侧是可收起的侧栏，分「文件」「变更」「搜索」三个视图；右侧是标签栏、工具栏、内容区与状态栏。
- 文件树：目录展开时才经 `fs-list` 加载；显示以 `.` 开头的文件，不显示 `.git`；被忽略的条目变淡；文件按 Git 状态着色（M 修改、U 未跟踪），包含改动的目录带圆点。只有已打开文件窗口的项目使用 `fs-watch` 监听展开的目录和打开的文件（多个窗口各自监听），收到 `fs-changed` 后刷新对应目录与 Git 状态。关闭文件窗口时（有未保存的文件先按 15.6 处理）取消该项目的监听和搜索并释放其状态。打开窗口或重连时先恢复监听，再核对打开的文件，刷新目录和 Git 状态。未展开的目录不受监听，所以文件窗口打开期间另按固定间隔刷新 Git 状态（本机 5 秒、远程 10 秒，上一次未返回时跳过）。
- 「变更」视图：`git-status` 结果（标签上显示数量），按路径排序，显示文件名、所在目录与 M／U／D 标记，点击以「差异」模式打开该文件；`available: false` 时不显示该视图。
- 「搜索」视图：`fs-search`，支持文本、正则（`.*`）、区分大小写（`Aa`）；停止输入 250 毫秒后或按 Enter 时搜索，新的搜索先取消上一次；结果按文件分组并高亮匹配，超过上限时提示缩小范围，正则不完整时提示而不报错；点击结果以编辑模式打开文件，跳到对应行并选中匹配。离开搜索视图或关闭项目时停止正在进行的搜索。只搜当前项目，不做跨文件替换。
- 快速打开：`Ctrl+P` 或文件视图顶部的「搜索文件名」框，基于 `fs-index` 在 App 侧模糊匹配（字符按顺序出现即可，文件名内、连续、词首的匹配优先，最近打开的加分，最多显示 50 个，匹配字符高亮）；`↑`／`↓` 选择，Enter 打开，Esc 关闭。文件列表按项目缓存，收到 `fs-changed` 后标记过期，下次打开时重新读取（读取期间仍用旧列表）。只搜当前项目；无输入时列出最近打开的文件。
- 状态栏：本机或远程主机名与同步方式、行列号（点击即跳转到行）、编码、换行符、语言、只读标记。

### 15.3 标签与内容

- 标签显示文件名与状态：未保存圆点、「已更新」「冲突」「已删除」；右键菜单有关闭、关闭其他、复制路径、在文件树中定位。
- 显示模式：代码与文本为「编辑」；`.md` 为「预览」「编辑」「并排」，默认预览；有 Git 改动时加「差异」；存在冲突时加「冲突差异」。每个标签记住自己的模式。
- 编辑器使用 gpui-component 的 `Editor`：行号、tree-sitter 语法高亮、当前行高亮、查找替换、跳转到行、自动缩进、括号匹配、中文输入法组字。代码与文本不自动换行；`.md` 不超过 1 MiB 时自动换行（换行需要逐行排版，大文件开启会明显变慢）。编辑区与行号栏背景使用窗口背景色。
- 只读与不打开：`size > 50 MiB` 不打开，只显示文件信息；`> 5 MiB` 只读且关闭高亮；`binary` 只显示文件信息卡（远程项目不提供「用默认程序打开」与「在文件管理器中显示」）；编码不是 UTF-8 时按替换字符只读显示并提示；项目只读时所有文件只读。
- 换行符与 BOM：打开时以多数者确定换行符（`\r\n` 或 `\n`），保存时所有换行统一为该形式；混合换行在状态栏提示。`bom: true` 的文件保存时保留 BOM。
- Markdown 预览：`TextView::markdown`。网络图片（`http(s):`、`//` 开头）在渲染前替换为「网络图片未加载，点击加载」链接，用户点击后才由 App 对这一地址发请求（允许范围是该文档的这一地址；单张不超过 10 MB、20 秒超时）；下载失败时显示原因并可点击重试。项目内相对路径图片经 `fs-read` 读取，读取中或失败时显示占位图；渲染过程本身不发任何网络请求。链接：项目内的相对路径在新标签打开，`http(s)` 交给系统浏览器，其余忽略。Mermaid 与公式按代码块显示。并排模式下预览跟随编辑器滚动（按编辑器首个可见行占全文的比例）；反向不联动。
- 图片：PNG、JPEG、GIF、WebP、SVG，经 `fs-read` 读取后显示；适应窗口、实际大小、放大缩小。
- HTML：带高亮编辑；「在浏览器打开」对本机文件直接打开磁盘上的文件，对远程文件把已读取的磁盘版本写到本机临时目录（`<系统临时目录>/tarmac-preview/<App 进程号>/<主机>/<文件名>`，目录 0700、文件 0600）再打开，所引用的 CSS 与图片不随之下载。App 退出时删除本进程的目录，启动时删除超过一天的残留目录。有未保存改动时提示浏览器打开的是磁盘版本。
- 差异视图：`git-diff` 的结果在 App 侧解析为行（旧／新行号、增删计数、段落位置），只读，可在统一与并排间切换（15.11），删除红、新增绿，带上一处／下一处与 `+N −M` 计数；按磁盘内容计算，标签有未保存改动时提示；文件或 Git 状态变化时重新读取；二进制文件只提示有改动。

### 15.4 保存与外部修改

- 不自动保存，不在磁盘上暂存未保存的内容。
- 保存（`Ctrl+S` 或工具栏）以打开或上次保存时的 `version` 作为 `baseVersion`；返回 `changed` 时不写入，提示条写明原因并提供「查看差异／仍然保存／保留我的／重新加载」，「仍然保存」先取当前磁盘 `version` 再以它重新提交。
- 收到打开文件的变化：标签无未保存改动时自动重新读取，不在当前时标签显示「已更新」；有未保存改动时不覆盖，标签显示「冲突」并出现提示条（查看差异／保留我的／重新加载）。「查看差异」读取磁盘上的当前版本，与编辑器内容逐行比较，单栏只读显示（磁盘版本为删除、编辑器版本为新增）；「保留我的」之后的保存直接覆盖磁盘版本。文件被删除时标签标记「已删除」并保留内容，保存后重新创建（`baseVersion: null`）。
- 连接断开时（远程主机或本机 daemon），未保存内容保留在内存，保存被禁止并在提示条说明，可「另存到本机」：弹出系统保存对话框；对话框不可用时（如 Linux 没有桌面门户）存到「下载」目录（没有则主目录），同名时加序号不覆盖，并提示保存位置。重连后重新检查每个标签的磁盘版本，保存照常做基线校验。

### 15.5 文件操作与会话联动

- 文件树右键（菜单用 gpui-component 的 `NativeMenu`，macOS／Windows 为系统菜单）：新建文件、新建文件夹、重命名（树内直接输入，`F2`）、删除（`Delete`）、复制路径、复制相对路径、插入路径到会话（子菜单）、在文件管理器中显示、用默认程序打开（后两项远程不可用；只读项目的写操作不可用）。树的空白处右键只有新建，位置为项目根目录。树内输入时 Enter 确认，Esc 或失去焦点取消；名称为空、含 `\ / : * ? " < > |` 或控制字符、与同级已有条目重名时，输入框下方提示原因并保持输入。新建的文件随即打开；重命名后已打开的标签、未保存的内容、展开的目录跟随新路径。`F2`／`Delete` 作用于文件树中最后点击的条目，只在文件树获得焦点时生效。
- 删除：`fs-project.trash` 为真时确认后移到回收站；为假时确认框写明「永久删除，无法恢复」，确认后以 `mode: "permanent"` 删除。已打开的文件标签标记「已删除」并保留内容。不支持拖拽移动。
- 插入引用：编辑区右键「插入引用到」、文件树右键「插入路径到」，子菜单列出所有在运行的会话（agent 与 Shell），每项显示名称、所在项目与状态，可用的排在前面。插入文本：会话所在目录与文件的项目根相同时为相对路径，否则为项目根拼接后的绝对路径（按根目录的分隔符风格）；编辑区有选区时附 `:起始行-结束行`，单行为 `:行`（选区止于下一行行首时不计该行），文件树为纯路径；末尾加一个空格。文本经 `RemoteText`（与 `ctl text` 相同的请求，`expectPid` 取会话的前台进程）写入：daemon 按该会话终端当前的括号粘贴模式包裹并去掉正文中的 `\e[201~`，不发送回车；因此未在本窗口打开过的会话也能插入。目标会话与文件不在同一主机、前台进程未知、或本窗口附着时已让出控制（正由另一个窗口控制）时，该项不可选并注明原因；前台进程在插入前变化时提示重试。文件窗口标题栏另提供「插入路径引用到当前会话」快捷按钮（按当前活跃标签与同主机活跃会话快速插入），插入后留在文件浏览，提示条提供「切到 <会话>」。
- 编辑区右键菜单：剪切、复制、粘贴、全选、复制路径和行号（绝对路径；有选区时附行号范围，无选区时附光标所在行）、插入引用到。
- 终端路径：按住 `Ctrl` 时，鼠标下形如 `src/a.rs`、`src/a.rs:42`、`src/a.rs:42:7` 或带扩展名的文件名的片段，若在会话所在项目（会话前台进程的目录）的文件列表（`fs-index`，不含被忽略的文件）中，则显示下划线；`Ctrl`＋点击或右键「在文件浏览中打开」时打开或激活该项目的文件窗口并定位到行列，并把这个会话记为该项目最近使用的会话（插入引用的默认目标）。绝对路径、URL、含 `..` 的路径不识别。文件列表在会话的终端面板创建时读取；没有打开文件窗口的项目收不到文件变化，因此每次按下 `Ctrl` 时在后台重读（读取期间沿用旧列表）。不按 `Ctrl` 时终端的选择、复制与滚轮行为不变。

### 15.6 关闭、退出与持久化

- 关闭有未保存改动的标签：保存／不保存／取消。关闭项目文件浏览：先列出该项目未保存的文件。
- 退出 App：先列出所有项目中未保存的文件（可逐个勾选保存），处理完再进入 10.3 的退出确认。
- `ui-state.json` 新增 `fileBrowser`：按 `(主机 id, 项目根)` 保存打开过文件窗口的项目及其标签（路径与模式，最多 30 个）、当前标签、展开的目录（最多 200 个）、侧栏视图与收起状态、最近使用的会话。重启后不自动重开文件窗口，也不为这些项目发起监听或刷新；再次打开某项目的文件窗口时恢复上述状态，已不存在的文件不再打开。读取时保留未知字段，损坏时按 10.3 处理。

### 15.7 快捷键

| 按键 | 作用 | 生效范围 |
|---|---|---|
| `Ctrl+Shift+E` | 打开或激活当前会话所在项目的文件窗口 | 全局（终端中拦截，不发给 PTY） |
| `Esc` | 依次关闭对话框、跳转框、菜单；都没有时回到终端。焦点在编辑器内时交给编辑器（关闭查找、取消选择），不回到终端 | 文件浏览 |
| `Ctrl+P` | 快速打开 | 文件浏览 |
| `Ctrl+Shift+F` | 全文搜索 | 文件浏览 |
| `Ctrl+S` | 保存 | 文件浏览 |
| `Ctrl+F`／`Ctrl+H` | 查找／替换 | 编辑器 |
| `Ctrl+G` | 跳转到行 | 编辑器 |
| `Ctrl+W` | 关闭标签 | 文件浏览（终端中仍发给 PTY） |
| `F2`／`Delete` | 重命名／删除 | 文件树获得焦点时 |

- 每个快捷键都有鼠标操作：见 15.1～15.5。插入引用与显示模式切换只用鼠标。
- 文件浏览中的按键由 App 处理；终端中除 `Ctrl+Shift+E` 与 10.2 已有的快捷键外，按键照常发给 PTY。

### 15.8 模块划分

- `apps/tarmac-app/src/files/`：`mod.rs`（按项目的状态、请求与结果处理、保存与冲突、持久化，纯逻辑）、`changes.rs`（左栏改动数的刷新时机与结果，纯逻辑）、`client.rs`（错误码与说明）、`editor.rs`（组件初始化与主题、语言、换行符与 BOM、跳转到行解析）、`preview.rs`（图片格式与尺寸、Markdown 图片引用与网络图片占位）、`diff.rs`（逐行差异与并排配对，冲突差异、工作区 Git 差异与提交历史差异共用）、`ui.rs`（编辑器实体、标签菜单、对话框、缩放与滚动等界面状态）、`view.rs`（独立文件窗口渲染）、`window.rs`（独立窗口创建、去重聚焦与关闭前未保存检查）。终端路径识别放在 `src/terminal/links.rs`。
- `apps/tarmac-app/src/git_history/`：`graph.rs`（多泳道点线提交图拓扑布局纯逻辑）、`model.rs`（分页加载、分支范围筛选、文件选择与列表展开状态、旧 daemon 降级状态）、`view.rs`（左栏提交与文件列表、右栏提交信息与 Diff）、`window.rs`（独立 Git 历史窗口创建与去重激活）。
- `apps/tarmac-app/src/widgets/diff.rs`：统一与并排两种布局的 Diff 显示（虚拟列表、横向滚动、布局切换控件），文件窗口与 Git 历史窗口共用。
- 共享状态只由纯逻辑模块定义；需要 GPUI 实体的状态放 `ui.rs`／`window.rs`，便于无头单测。
- 仍不新增 GPL 依赖，不链接 `tarmac-core`。

### 15.9 独立 Git 历史窗口（只读）

- 窗口为纯左右双栏布局：
  - **左栏（提交列表）**：顶部提供「全部分支／仅当前分支」分段切换与提交计数；列表每行左侧用 GPUI `canvas` 绘制多泳道点线提交图（直线、分叉、合并连线与圆点；切换「仅当前分支」时收拢为单泳道直线），右侧显示提交标题、分支／`HEAD`／远端／Tag 胶囊、短 Hash、作者与相对时间；选中的提交下方展开文件列表（15.11）；滚动到底部可按 `nextAfter` 分页续载。
  - **右栏（选中提交修改内容）**：顶部信息栏显示短 Hash、标题、作者、提交时间、总增删数与比例条，下方是提交说明；主体显示只读 Diff（删除红、新增绿、带行号，截断或二进制文件明确标示），可看全部文件或单个文件。具体规则见 15.11。
- **与会话联动**：标题栏与每个文件标题分别支持将当前提交 Hash 与文件路径（相对项目根）经 `RemoteText` 插入主窗口当前活跃会话（同主机校验规则沿用 15.5）。
- **只读与降级**：窗口只读，不提供 stage／commit／checkout／rebase／worktree 等写操作。非 Git 仓库或缺少 `git` 时显示空态提示；远程或本机 daemon 未声明 `gitHistoryVersion: 1` 时明确提示版本不支持，不影响其他窗口和会话。

### 15.10 左栏改动数与 worktree 识别

- **改动数**：项目行在分支胶囊右侧用橙色胶囊显示 `git-status` 返回的文件数，悬停提示「N 个文件有改动」。为 0、`available: false` 或尚未取得结果时不显示；结果带 `truncated` 时显示 `5000+`，悬停提示「超过 5000 个文件有改动」。点击后打开或激活该项目的文件窗口，并切到「变更」视图。不显示增删行数。
- **查询范围**：只查询有存活会话且主机已连接的项目，不查询历史项目。
- **刷新时机**：
  - 项目首次出现在左栏时查询一次。
  - 会话的 agent 结束一轮（活动状态从工作中、等待授权或运行中变为其他状态，含 agent 退出）时，立即刷新所在项目，不论主窗口是否可见。
  - 主窗口可见时定时兜底，本机 30 秒，远程 60 秒。主窗口不可见时停止，恢复可见时刷新一次。
  - 同一项目同时只有一个请求，请求期间再次触发时，完成后补一次。
  - 上次耗时超过 2 秒的项目不参加定时刷新，只在 agent 结束一轮时刷新。
  - 该项目的文件窗口已打开时，直接使用它取得的 Git 状态（15.2），不另发请求。
  - 主窗口是否可见以 GPUI 报告的窗口可见状态为准：macOS 看是否被完全遮挡，Windows 看是否最小化，Wayland 看是否被挂起，X11 看是否映射及是否被完全遮挡。
- **失败**：保留上次结果，不弹提示；超时计入耗时。主机断开时清除该主机的改动数，重连后重新查询。
- **分支名**：`git-status` 结果带 `branch` 时同时更新左栏分支胶囊，会话中切换分支后无需重连。处于分离 HEAD 时 `git-status` 不带 `branch`，此时对该目录重发一次 `workspace` 以取得 `HEAD:<短 Hash>`。分支胶囊最大宽度 76 px，完整分支名放在悬停提示中。
- **worktree 识别**：`workspace` 结果的每一项新增可选字段 `worktreeOf`，值为主工作区根目录的绝对路径。
  - daemon 只在目录所属的 `.git` 是文件，且 `gitdir` 形如 `<主工作区>/.git/worktrees/<名称>` 时给出该字段。相对路径的 `gitdir` 先按目录位置解析。子模块（`.git/modules/`）、裸仓库的 worktree、主工作区已不存在和无法解析的情况都省略。
  - 同一主机上存在项目根等于 `worktreeOf` 的分组时，该 worktree 缩进显示在它下面，以分支名作行名（分支未知时用目录名），不再显示分支胶囊，并带「worktree」标记，完整路径放在悬停提示中。主项目折叠时一并收起。
  - 主项目不在左栏时，worktree 按普通项目显示，仍带「worktree」标记。
  - 旧 daemon 不返回该字段时，按普通目录显示。
- worktree 只识别和归类，不提供创建、删除或切换；15.9 的只读边界不变。

### 15.11 统一／并排 Diff 与提交内文件列表

- **适用位置**：Git 历史窗口的提交 Diff 和文件窗口的「差异」模式提供「统一｜并排」切换。「冲突差异」仍为统一视图。
- **偏好**：默认「统一」。选择写入 `ui-state.json` 的 `diffLayout`（`unified` 或 `split`），两类窗口共用；字段缺失或无效时按 `unified` 处理。
- **配对规则**：一段连续的删除行与紧随其后的连续新增行按顺序一一对应，数量不等时较短一侧留空。上下文行两侧各显示一次，行号分别取旧、新文件。段落标题在两栏的同一行显示。配对是 `files/diff.rs` 中的纯函数，由 `parse_unified` 的结果得出，不改变协议。
- **宽度**：Diff 区域不足 800 px 时显示统一视图，「并排」置灰并说明原因。此时不改写已保存的偏好，宽度恢复后自动回到并排。
- **长行**：不换行、不截断，可横向滚动（触控板、`Shift+滚轮` 或底部滚动条）；并排时两栏同步滚动，行号与 `+`／`−` 标记不随之移动。制表符按 4 列对齐显示。
- **大提交**：Diff 与提交列表都使用虚拟列表，只排版可见的行；「全部文件」视图同样如此，不另设显示行数上限。`git-show` 与 `git-diff` 的 2 MiB 上限不变，被截断时在文件末尾注明。
- **切换布局**：保持当前最上方的一行；换提交或换文件时回到顶部。
- **Git 历史窗口**：
  - 首选宽度 1280 px，受显示器可用宽度 82% 的上限约束。左栏宽 380 px，可以收起，按钮始终显示在 Diff 工具栏左侧。
  - 点击提交后，在该行下方展开文件列表：首项为「全部文件」及总增删数，其后每项显示状态、文件名、所在目录与增删数。默认显示前 10 个，其余通过「显示全部 N 个文件」展开。再次点击已选提交可收起或重新展开。
  - 点击文件后右栏只显示该文件。
  - 提交图中经过展开区的竖线必须连续，各泳道位置与颜色不变。
  - 顶部信息栏显示短 Hash（点击复制完整 Hash，悬停显示完整 Hash 与父提交）、标题、作者、提交时间与总增删数。提交说明默认显示两行，点击展开。
  - 单文件视图的文件标题与「插入路径」显示在 Diff 工具栏；「全部文件」视图显示在各文件卡片上。
- **文件窗口**：上一处／下一处与 `+N −M` 计数在两种布局下行为一致。

## 16. Agent Token 用量统计

> 实施规格。统计方案由 A1 定稿，采集、存储、协议与桌面端依次在 A2～A5 实现。按模型统计与 API 等值见 16.6，看板布局与口径见 16.7。

### 16.1 统计范围与计数

- 各 daemon 采集 Tarmac 会话可靠关联的本机 agent 用量。首次关联时可回填该对话仍可读取且能核对归属的记录，沿用现有精确关联规则。关联需要比历史项目、当前目录或文件修改时间更直接的证据。
- 每笔用量采用已归一化的 `inputTokens`、`outputTokens`、`cacheReadTokens`、`cacheWriteTokens`。`totalTokens = inputTokens + outputTokens`。缓存读写已计入输入，读写之和不得超过输入。推理输出按原生输出口径计入一次。原始独立记录中的计数须为非负安全整数，累加与编码使用受检整数运算。超限项报告不可用。
- 同一主机的对话以 `(provider, sourceNamespace, nativeConversationId)` 归属。`sourceNamespace` 从经验证的 agent 数据根取得稳定标识，按平台路径规则归一化并以不透明标识保存。使用同一数据根和同一对话的 profile、PTY 和续接共享计数。不同数据根各自统计。项目按记录发生时已验证的工作目录归属，与现有会话列表项目口径一致。历史记录仅在能证明其归属时填项目，否则使用「项目未知」。重新在另一目录续接时，既有记录保留原项目。App 对项目补上配置中的主机 ID。
- 日期依据分为 `event`、`observed`、`unknown`。有可靠事件时间时存 UTC 毫秒。能证实是从已追踪的源新追加但没有可靠时间的用量，使用 daemon 首次观测的 UTC 毫秒。旧累计量或发生范围无法确定时，时间为空。带日期的汇总明确标出按观测时间归档的用量。日期未知单独汇总，且适用所选项目和 agent 筛选。

### 16.2 来源、去重与修订

| Agent | 原始用量 | 时间与记录身份 |
| --- | --- | --- |
| Claude Code | 已关联 transcript 的主对话 `assistant.message.usage`。输入由普通输入、缓存读取和缓存写入组成。 | 对话内以 `message.id` 去重。同一消息的更新替换计数，有可靠的消息记录时间时用于归档。后续重复帧保留原事件归属。夹具中的旧消息无时间。 |
| Codex | 已关联 rollout 的 `event_msg/token_count.info.total_token_usage`。取同一累计序列中连续且可验证的增量。输入已含缓存。 | 时间用 rollout 记录中带时区的 `timestamp`。有证据证明是完整新对话的首笔采样时按零基线，其余首笔累计作日期未知的基线。以经过验证的流位置与快照身份识别同一更新。`PostModelRequest` hook 按 `eventId` 去重，可作为部分用量，时间优先取已验证的 hook 启动时间并标为观测。 |
| Kimi | 已关联主 agent `wire.jsonl` 的 `usage.record`，每条为单次请求。输入由 `inputOther`、缓存读取和缓存写入组成。 | 当前夹具无请求 ID 和用量时间。已验证的追加流以完整行的位置识别记录，同值的两条独立请求各计一次。记录没有可靠时间时适用 16.1，轮次结束时间只用于轮次状态。 |
| Antigravity | 已关联 `transcript_full.jsonl` 中的 `MODEL/PLANNER_RESPONSE`。输入为普通输入加缓存读取，缓存写入记为零。 | 对话内按 `step_index` 识别，重复步骤更新计数。当前用量夹具无时间，适用 16.1。 |

- Claude 优先用用量行的 `cwd`，历史记录也可使用此前同一主对话用户记录提供的目录。Codex 使用已验证的 `turn_context`，完整新对话首笔可使用 `session_meta.cwd`。只有本次读取器打开后追加、且能关联到相应活动区间的记录，才使用调用方提供的项目。续接回放以原生目录证据为准。
- Codex 首笔归入事件日期需要同时具备位于文件开头且时间有效的主对话元数据、时序成立的快照，以及与累计用量一致的 `last_token_usage`。无法证明是完整新对话首笔的累计基线归入日期和项目均未知。fork 和子对话不作为独立累计来源。
- 累计快照跳过额度专用记录。遇到分项回退、日志截断或改写时保留已确认的历史。流水恢复后从能证明连续的基线计算增量。能确认数量但无法确认属于哪一天的补记进入「日期未知」。只有能验证是独立的新计数序列且与旧用量无重叠时才能重设基线。
- Codex 原生记录可用时以其为准。只有能独立证明位于该序列覆盖之外的 hook 用量才可并入，且仍标为「部分用量」。来源替换在同一事务完成，重复回放得到相同结果。是否有日期依据与是否只有部分用量是独立信息。
- 流位置仅在日志身份与此前已提交前缀一致时有效。首次关联记录当时的读取边界，处理跨边界的未完成行时以该行起点判断是否属于旧记录。已提交前缀被替换时，只以原生身份或可验证的流连续性匹配。身份不确定则保留历史和诊断，等可靠证据恢复。读取器跳过有完整行边界、但无法解析或校验计数的记录，随断点保存采集缺口，继续收集可验证的记录。Codex 有缺口后的首个可验证累计增量归入日期和项目均未知。
- 超过 8 MiB 的单行跳过，不解析也不报错。这样的行是工具输出、图片或压缩后的对话历史，各家的计数记录都远小于该值，因此不计为采集缺口。跳过的字节仍计入前缀校验，读取进度可以越过该行。实时用量读取器用同一规则。
- 重新打开或发现改写时，用已提交前缀的 SHA-256 校验接续点。常规追加检查文件身份、长度和已读取部分的首尾字节。仅有原生消息或步骤标识的来源可在前缀不符时从头重放。修订更新计数，原记录的日期和项目由持久化层保留。历史批次只有提交成功才可前移持久化进度。

### 16.3 持久化与写入生命周期

- 文件为 `<数据目录>/usage.sqlite3`，每个 daemon 数据目录独立。采用 `rusqlite` 的 `bundled` 功能，使用 SQLite 的 WAL 和 `synchronous=FULL` 批量提交。数据库与 WAL、SHM 文件同目录，使用当前用户的数据目录权限。桌面端通过协议查询，数据库写入由 daemon 单写者负责。
- 格式起始版本 `PRAGMA user_version = 1`，以 `PRAGMA application_id = 0x54415255`（`TARU`）标记。建表与设置初始版本在同一事务完成。后续格式迁移和版本推进也在同一事务。每批记录的写入或修订与对应的读取进度一起提交。无数据库时初始化空库。已有文件的身份、版本或内容无法安全识别时保留原文件，统计返回不可用。失败不影响会话与终端，写入恢复后从最后提交进度重试。
- 逻辑表含对话身份、用量记录与来源进度。用量记录保存原生记录键或经验证的流记录键、来源、计数、项目、UTC 时间和日期依据。进度保存足以复核文件身份及已提交前缀的标识、完整行字节位置和所需累计基线。仅保留统计与恢复所需的结构化元数据。项目索引和时间索引支撑区间和分组查询。
- 采集独立于页面开关，回填分批且可重试。同一来源连续失败时，重试间隔从 1 秒起逐次加倍，最长 5 分钟；读到日志末尾才算恢复，恢复前保留错误状态，不重复写日志。稳定记录键冲突时按来源语义修订，不将同一记录多次相加。维护可读进度和错误摘要，查询只能看到已提交批次。存储保留已采集历史，会话退出、目录删除、registry 清理或源日志轮转后仍可查询。
- 进度另存已验证的源日志路径和是否需要续采。daemon 重启后仅恢复尚待续采的源，后台按对话串行读取。已退出会话的源完成最后一轮增量后停止轮询。回填、会话同时关联到同一对话或项目切换期间的日志记录，仅用原生日志证据确定项目。文件路径只用于本机续采。
- 初始创建中断留下的零长度空库在没有 SQLite 辅助文件时可以初始化。已有库先以只读方式校验身份，再配置数据库格式。收集故障记录到 `daemon.log`，查询层可以读取数据库可用性和采集状态。hook 应答沿用既有处理，统计写入在后台重试，只有 SQLite 已提交的 hook 记录可以在 daemon 重启后恢复。

### 16.4 日期、查询和兼容

- App 以本机时区计算每个民用日的 UTC 边界。Linux 读取系统时区规则，Windows 使用系统时区映射的历史规则，时区计算使用 `jiff`。系统时区无法识别时改用 UTC 并明确显示。日期区间以 `[开始日的起点, 结束日次日的起点)` 表示，按各日历史规则计算午夜，夏令时日可为 23 或 25 小时。遇到跳过的民用日时边界可以相等，该日为空。午夜重叠取较早时刻，缺口取时区规则解析出的首个有效时刻。
- 默认年视图以今天为最后一格，起点为前一年的对应日期加一天。截止日为 2 月 29 日时，前一年用 2 月 28 日作为对应日期。2025-11-30 至 2026-11-29 共 365 格。2025-02-28 为截止日时，从 2024-02-29 开始，共 366 格。周从周一开始。切换主机、项目或 agent 后沿用所选日期边界。
- 保持协议 v5 和现有 SSH bridge 握手。`desktop-register` 的成功结果保留 `desktops`，可选增加 `usageStatsVersion: 1`。App 仅向本次注册声明该版本的连接发送统计请求，每次重连重新识别。旧 v5 daemon 缺少字段时显示该主机不支持统计，原有会话连接照常工作。支持能力表示理解请求，数据库故障由查询结果明确返回。旧 App 忽略新增字段。统计为只读，不触发会话 attach、owner 转移或 ready 变动。
- 请求通过已鉴权的现有连接，字段为 camelCase，`provider?` 取 `claude`、`codex`、`kimi` 或 `agy`。`projectPath?` 省略为全部，`null` 选择「项目未知」，字符串为该主机数据库返回的项目路径。请求中不存在主机字段，由 App 路由。`boundariesUtcMs` 有 2～367 个非递减 UTC 毫秒边界，相邻间隔最多 48 小时。日期维度之外的统计只查询数据库。

| 请求 | 参数 | 成功结果 `value` |
| --- | --- | --- |
| `usage-summary` | `boundariesUtcMs`、`projectPath?`、`provider?` | `totals`、`days`、`byAgent`、`byProject`、`otherProjects`、`unknownDate`、`collectionState`。`days[i]` 对应 `[boundariesUtcMs[i], boundariesUtcMs[i+1])`。 |
| `usage-projects` | `after?`（路径字符串） | `items`（已归属的项目路径字符串）、`nextAfter?`。以路径字节序排序和分页。 |
| `usage-day` | 两个 `boundariesUtcMs`、`projectPath?`、`provider?`、`after?` | `items`、`nextAfter?`。返回按 `(projectPath, provider)` 分组的用量，未知项目排在最前，其余按路径和 provider 字节序分页。游标为最后一项的同一分组键。 |

- 每个汇总项提供 `usage`（上述五个计数）、`recordCount`（参与汇总的统计记录数）、`observedDate`（其中按观测时间归档的用量）、`partial`（其中来自部分来源的用量）。后两者可以重叠。没有匹配记录的日期返回零计数和 `recordCount: 0`。`byAgent` 的项带 `provider`，`byProject` 的项带 `projectPath`，`usage-day` 的项带这两个分组键。`unknownDate` 汇总匹配项目／agent 筛选的全部日期未知记录，不计入所选区间。`collectionState` 区分已知采集正常的 `ready`、正在回填的 `backfilling` 和存在读取或写入问题的 `degraded`。
- 项目汇总按总用量降序，再按路径字节序打破平局。空路径键（项目未知）先于字符串。`otherProjects` 汇总剩余项目。每次最多返回 100 个项目或日明细项，且编码结果最多 1 MiB，超出时按完整行缩短结果并提供后续游标或计入 `otherProjects`。游标为排他下界，末页省略 `nextAfter`。语法合法但不存在的项目返回空结果。非法区间、游标或筛选值以 `USAGE_BAD_REQUEST` 返回，数据库不可查询返回 `USAGE_STORE_UNAVAILABLE`。

### 16.5 桌面界面与多主机

- 主页标题栏显示「用量统计」，打开独立页面。「返回会话」回到此前的工作区。选择日期可查看当天明细。页面布局、周期、卡片与统计口径见 16.7。
- 主机、项目和 agent 筛选作用于全部汇总和明细。同一次刷新给每台主机发送同一组日界，App 按 `(hostId, projectPath)` 合并项目，按 provider 合并 agent。汇总显式标出未计入的离线、超时或不支持主机。没有成功查询到主机时显示不可用。断线重连后重新查询。App 保持主机连接状态与统计状态独立。
- 项目菜单按主机分页读取全部历史项目，候选独立于当前日期和 agent。默认日期在打开或刷新时取本地今天，用户选定的日期继续保留。

### 16.6 按模型统计与 API 等值（0.4.2）

> 本节规定采集、存储、价格表与协议，桌面端的展示见 16.7。

**模型来源**

| Agent | 来源 | 说明 |
| --- | --- | --- |
| Claude Code | 用量行的 `message.model` | 同时记录 1 小时缓存写入量，以及 `speed` 是否为快速模式 |
| Codex | 该用量之前最近一条 `turn_context.model` | 重启续读会从头复核已提交的前缀，当前模型随之恢复，不另存。没有 rollout 时取 hook 的 `model` |
| Kimi | `usage.record.model` | 新采集的历史用量改为读取同一行的 `time`，不再落入「日期未知」。升级前已入库的日期不变 |
| Antigravity | `PLANNER_RESPONSE.model` | 去掉末尾的推理强度后缀再保存。同一 agent 可能使用不同厂商的模型，不按 agent 推定厂商 |

- 取不到模型时存为空，显示「模型未知」，不推测。Codex 无法核实的累计基线和日志缺口后的首个增量，与项目一样按未知处理。Claude 的 `<synthetic>` 不是模型，也存为空。模型名去掉首尾空白后最长 128 字节，过长或含控制字符的不采用。
- Claude 子代理的用量仍未采集，界面需注明。

**存储与升级**

- `records` 新增三列：`model`（可空）、`cache_write_1h_tokens`（默认 0，不超过缓存写入量）、`fast`（默认 0）。`progress` 新增 `details_pending`，标记该对话是否还需补录，升级时已有对话置 1，此后新登记的为 0。`PRAGMA user_version` 由 1 升为 2。
- 升级前用 SQLite 备份接口在同目录生成 `usage.sqlite3.v1.bak`，确认可以打开后再升级；已有同名备份时不覆盖。加列与版本号在同一事务内修改。备份或升级失败时保留原库，统计显示不可用，不影响会话与终端。
- 旧版 daemon 不能打开版本 2 的数据库。需要回退时，先停止 daemon，再换回备份；升级后新增的用量不在备份中。
- 升级后在后台逐个对话重读仍存在的源日志，只为记录键与 Token 计数都相同的记录补上三列。补录不得改变 Token 计数、日期、项目、记录数和读取进度，可中断并重复执行。一个对话读完后清除标记，中断的下次从头重读。源日志已清理或无法核实的记录保持「模型未知」，并同样清除标记。补录排在日常采集之后，不影响 `collectionState`，暂时读不到的日志留到 daemon 下次启动再试。

**API 等值**

- 含义是把 Token 按公开 API 单价折算成美元，不是订阅账单，也不含联网搜索等附加费用。
- 价格表随版本内置，不联网更新。每条单价注明官方来源和核对日期。模型按完整名称或已登记的别名匹配，不做模糊匹配；没有官方单价的模型为「未定价」，使用快速模式而官方没有快速单价的记录同样如此。
- 官方已公布生效日期的调价按记录时间取对应单价，日期未知的记录按核对日期取价。生效时刻按 UTC 零点计算。
- 单价区分普通输入、缓存读取、5 分钟缓存写入、1 小时缓存写入和输出，并支持快速模式与按单次请求长度分档。请求长度取该条记录的输入总量，含缓存。daemon 逐条计算，每条四舍五入到百万分之一美元后再汇总，因此各维度的合计一致。全程使用受检整数运算。
- 数据库只保存 Token，不保存金额，更新价格表后历史金额随之重算。

**协议**

- 保持协议 v5 与 `usageStatsVersion: 1`，只增加可选字段。App 要求该版本号完全相等，提高版本号会使尚未升级的 daemon 整个统计不可用。
- 每个汇总项新增可选的 `cost: {microUsd, pricedTokens}`，分别为已定价部分的金额（百万分之一美元）与对应的 Token 数。
- `usage-summary` 新增可选的 `byModel`、`otherModels` 与 `pricesAsOf`（价格核对日期）。`byModel` 的项带 `model`（`null` 为模型未知）和汇总字段，按总用量降序，再按模型名排序，最多 100 项，其余计入 `otherModels`。只统计所选区间，不含总用量为 0 的项。
- 缺少这些字段表示该 daemon 不支持按模型统计。App 必须明确提示，不得显示为 0。

### 16.7 看板布局与口径（0.4.2）

- 账户配额已常驻标题栏，看板内不重复显示。点击图表中的日期直接进入当天的日视图。
- **周期**：年、月、周、日，以及截至今天的「近 7 天」「近 30 天」，选中后两者时回到今天。`‹`、`›` 切换到相邻周期，滚动区间按自身天数平移。不能切换到今天之后：平移后超过今天的取今天，当前周期已包含今天时 `›` 置灰。
- **指标卡**：

  | 卡片 | 内容 |
  | --- | --- |
  | 总 Token | 所选区间合计与趋势，附已就绪的主机数。趋势最多 31 根，天数较多时按等长时段合并并对齐到最近一天 |
  | API 等值 | 金额与「覆盖 N% Token」（`pricedTokens` 除以总 Token），注明非订阅账单。有用量但没有任何一笔能折算时显示「—」 |
  | 活跃天数 | 有用量的天数除以已过去的天数，附记录数与活跃日均；日视图改为显示记录数 |
  | 缓存命中率 | 缓存读取除以总输入，没有输入时显示「—」 |

- **Token 构成**：一条分段条，图例为新输入（总输入减去缓存读取与写入）、缓存读取、缓存写入和输出，四项之和等于总 Token。
- **图表**：年为热力图，月为月历，周、近 7 天、近 30 天为每日柱状图，日为明细表。除日视图外可在 Token 与金额间切换，选择在切换周期和筛选后保留。柱高与数值成正比。尚未到来的日期置灰且不可点击。金额视图中有用量但无法折算的日期显示「未计入」，不显示为 0；悬停提示在覆盖不足时注明比例；整个区间都无法折算时改为文字说明。
- **日明细表**：列为项目、Agent、Token 和 API 等值，按 Token 降序。主机不支持时金额为「不支持」；该行没有任何一笔能折算时为「未计入」，原因可能是未定价或模型未知，见按模型排行。
- **排行**：按模型、按项目、按 Agent 三张卡片，每张最多列 6 项，其余合并为「其他」一行，占比合计为 100%。未定价的模型显示「未定价」，模型未知的用量单列并排在最后，不受 6 项限制。按模型的占比以支持该统计的主机用量为分母。项目显示目录名，同名时显示完整路径，悬停显示主机与完整路径。
- **说明区**：页面底部列出折算口径、价格核对日期、未采集 Claude 子代理用量、未计入金额的 Token（未定价、模型未知、主机不支持）、日期未知、部分来源和按观测时间归档的用量。用量为 0 的项不列出。各主机核对日期不同时显示起止范围。
- **主机状态**：只列出需要留意的主机，如连接中、离线、版本不支持、回填中、采集有缺口和查询失败。
- **旧版主机**：所选主机都不支持按模型统计时，API 等值显示「—」，图表的「金额」置灰并使用 Token；部分主机不支持时照常显示其余主机的结果，并注明哪些主机未计入。
- **窄窗口**：内容区窄于 1200 px 时，指标卡为两行两列，排行卡为单列。
- 筛选对全部卡片、图表和排行同时生效。查询完成后没有匹配记录时，图表与排行显示「当前筛选没有用量记录」，读取中不显示该提示；没有任何主机返回结果时显示不可用。
