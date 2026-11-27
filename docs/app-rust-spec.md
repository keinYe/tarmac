# Tarmac Rust 重构规格

> 状态：重构进行中，现行发布版仍是 Electron 版（0.2.x）。重构版计划以 0.3.0 发布，并在三个平台的真机验收通过后一次性切换。界面层计划采用 GPUI，目前处于准入验证阶段；若未通过，保留 Electron 界面，后端仍按本规格改为 Rust，下面第 1～5 节不受影响。
> 选型依据见 [App 方案](app-architecture.md) 第 3 节。本文写的是新代码必须遵守的边界与契约；旧版行为以现有规格为准（[M0](app-m0-spec.md) 、[M1](app-m1-spec.md) 、[远程主机](app-remote-spec.md) 、[hooks 与用量](app-hooks-usage.md) 、[ctl 契约](tarmac-ctl.md) ）。功能与这些规格保持一致，除非本文明确写出差异。

## 1. 模块与依赖方向

| 位置 | 职责 | 允许依赖 |
|---|---|---|
| `crates/tarmac-proto` | 纯逻辑，不做 I/O：协议 v4 的消息类型、帧编解码与限额、版本检查、数据目录与 IPC 地址的算法（以显式的平台参数表示）、token 的生成、校验与比较、基于任意读写流的同步／异步客户端、`ctl` 契约类型 | — |
| `crates/tarmac-sys` | 进程树、前台进程、cwd、命令行；系统采样（CPU、内存、物理网卡收发）；默认 Shell 与参数；Shell 启动文件的计划、安装与撤销；token 文件的原子写入与读取、文件归属与权限检查；Unix socket 与 named pipe 传输 | proto |
| `crates/tarmac-term` | alacritty_terminal 封装（权威与非权威两种实例）、终端查询应答、结构化快照、按 UTF-8 字符边界切分输出记录、记录序号与 ack 记账、屏幕文本提取 | proto、sys |
| `crates/tarmac-agents` | 统一的 Agent 适配接口：识别、hook 解析、安装方案、用量来源、屏幕审批识别、resume 命令；每家 agent 一个子模块 | proto、sys、term |
| `crates/tarmac-core` | PTY 托管、会话生命周期、注册表与历史、租约互斥、状态汇总、socket 服务 | 以上全部 |
| `apps/tarmac` | 单个 `tarmac` 可执行文件：daemon、`hook`、`statusline`、`ctl`、`bridge`、安装命令、旧命令形式的兼容入口。Windows 下为控制台子系统，不链接 GPUI | 以上全部 |
| `apps/tarmac-app` | 桌面界面：窗口、终端视图、标题栏、接入卡片、通知、远程主机 | proto、sys、term、agents；**不链接 core**，只经 socket 与 daemon 通信 |
| `vendor/` | 打过补丁的上游 crate，经根 `Cargo.toml` 的 `[patch.crates-io]` 接入；每个补丁的原因、上游版本和复核方法写在 `vendor/README.md` | — |

- 依赖只能沿上表从下往上指向更底层的 crate，`cargo tree` 中不得出现反向依赖。
- 平台差异只在 `tarmac-sys` 内用 `cfg` 区分；其他 crate 与 app 不写 `target_os` 分支，窗口和输入法的平台差异由界面框架处理。唯一的例外是 `tarmac-proto` 用来取得当前平台的那一处（例如 `Platform::current()`）。macOS 分支必须能编译，行为以真机验收为准。
- 旧 TS、Go 代码在切换前保持可构建、可发布，Rust 代码不得破坏 `pnpm typecheck`、`pnpm test`、`pnpm build`。`cmd/tarmac-native` 的职责由 `tarmac-sys` 与 `apps/tarmac` 接替，切换时删除。

## 2. 协议 v4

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
| `desktop-register` | `appId?` | 无 |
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
| `workspace` | `paths` | 无 |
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
- 两端的模拟器配置必须一致：滚动历史 2000 行，关闭 kitty 键盘协议（`kitty_keyboard = false`，与旧版 xterm.js 一致），关闭 OSC 52 剪贴板（与旧版一致）。权威实例应答的查询与 alacritty_terminal 支持的范围一致：DA1、DA2、DSR 5／6、DECRQM、CSI 18 t、OSC 4／10／11／12 颜色查询。注意，旧版 daemon 不应答颜色查询，这一差异要在真实 agent 验收时确认。kitty 键盘协议在上游修复 `push_keyboard_mode` 栈溢出问题之前保持关闭。
- 快照：`format = 1`，`data` 为 base64(zstd 级别 3(postcard(TermSnapshot)))。TermSnapshot 包含整个 `Term` 状态（主屏与备用屏网格、滚动区、光标与保存的光标、字符集、模式、制表位、滚动区域、颜色、光标样式、标题与标题栈、键盘模式栈），以及 vte 解析器状态（未完成的转义序列、同步更新缓冲、REP 用的上一个字符）。快照只在两条记录之间生成。
- alacritty_terminal 与 vte 的补丁只增加序列化能力，不改变解析行为，放在 `vendor/`。升级任一上游版本时，必须复核补丁并重新跑往返语料测试。
- 解码失败、`format` 不认识或状态不一致时，返回错误，由上层重新 `attach`，不得 panic。快照只保证同一 `format` 版本内可读，不做跨版本迁移。
- 选区、vi 模式、滚动位置等纯界面状态不由 daemon 下发。
- 屏幕文本提取（`remote-screen`、Codex 审批识别）只读权威实例。

## 4. 数据目录兼容

### 4.1 位置与地址

与旧版逐字节一致，旧 `packages/protocol/src/platform.test.ts` 的每个用例都要有对应的 Rust 用例：

- 默认数据目录：Linux 为 `$XDG_CONFIG_HOME`（仅在它是绝对路径时使用），否则为 `~/.config`；macOS 为 `~/Library/Application Support`；Windows 为 `%APPDATA%`，缺省时用 `<home>\AppData\Roaming`。在此之后接 `tarmac-app/m0`。环境变量 `TARMAC_DATA_DIR` 可整体替换这个目录。
- POSIX socket：`<数据目录>/daemon.sock`，解析为绝对路径后不超过 100 字节，超过时报错，提示换用更短的数据目录。
- Windows pipe：`\\.\pipe\tarmac-` 后接 `sha256(小写用户名 + "\0" + 小写绝对数据目录)` 的十六进制前 32 位。
- token：`<数据目录>/daemon.token`，内容为 64 位小写十六进制加换行。写入时先写同目录临时文件（权限 0600）并 fsync，再 rename；读取时内容不合格就视为没有 token；比较用常数时间算法。只有 Windows 要求 token。

### 4.2 文件格式

- 重构版直接读写旧版的现有文件。在数据目录（`m0/`）中有：`registry.json`、`events.jsonl`、`read.json`、`daemon-leases/`、`hook-failures/`、`shell-rc-backups/`、`uploads/`、`tarmac-runtime.json`、`daemon.log`。在上一级 `tarmac-app/` 中，App 使用 `projects.json` 与 `hosts.json`。
- 只允许追加新字段，已有字段的含义不变；读取时容忍未知字段，改写文件时保留它们。文件损坏时不静默覆盖，保留原文件并报告错误，与旧版一致。
- `registry.json` 的 `v` 是存储格式版本，与协议版本无关。在格式仍与旧版兼容期间，重构版继续写 `v: 3`，以便回退到旧版时仍能读取。
- 新增的界面状态文件为 `tarmac-app/ui-state.json`。它取代旧版 localStorage 中的「当前选中会话」；升级时这一项会丢失一次。
- Electron 留在 `tarmac-app/` 下的缓存既不读也不删；卸载说明中写明可以手动清理。

### 4.3 旧 daemon 检测

App 或 CLI 连到同一地址后，如果发现对方是协议 v3（2.2），提示用户二选一：「结束旧会话并升级」，或「退出，继续使用旧版」。不自动结束旧 daemon，也不连接或接管它的会话。`tarmac ctl` 遇到旧 daemon 时返回 `failed`，错误信息说明原因；契约本身（包括默认的 `--data-dir`）不变。

## 5. hooks 与 statusLine 升级

- 新的固定命令形式为 `<安装目录>/tarmac hook <provider> …` 与 `<安装目录>/tarmac statusline <provider> [--forward <命令>]`。` # tarmac-app` 标记与 `TARMAC_*` 环境变量不变。
- 兼容垫片：安装包在旧命令指向的位置放一个转发入口，把参数原样交给 `tarmac`。旧命令有两种形式，Linux 为 `ELECTRON_RUN_AS_NODE=1 '<安装目录>/Tarmac' '<…>/cli.cjs' …`，Windows 为 `<…>/dist/native/tarmac-native.exe cli …`。这样，用户尚未改写的旧 hooks 仍然有效。垫片保留 1～2 个版本后删除。
- App 发现旧形式的条目时，在接入卡片中按原流程（方案 → 授权 → 备份 → 可撤销）改写为新形式，不自动改写。
- hook 与 statusLine 冷启动的目标为 p95 ≤ 20 ms（旧版约 100 ms）。比较时双方都要记录磁盘 I/O 压力，并且持久化不得阻塞 hook 应答。

## 6. 远程主机

- 远程主机只需要单个 `tarmac` 可执行文件。Release 单独提供它和安装脚本，各平台 App 安装包也附带 linux-x64 版本。首发时远程主机只支持 Linux x64。
- 连接时如果两端版本不一致，App 经已建立的 SSH 连接、在用户确认后推送同版本的 `tarmac`：推送到按版本分开的目录（如 `~/.local/share/tarmac/<版本>/tarmac`），上传后校验 sha256，不覆盖正在运行的旧文件。每次推送都要确认，不提供「以后都同意」。对方旧 daemon 仍在运行时，按 4.3 提示。
- 支持 `~/.ssh/config` 中的主机别名。SSH 的其他约束与旧版相同，见 [远程主机规格](app-remote-spec.md) 。

## 7. 验证入口

- `cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。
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
- PTY 通过 `portable-pty`（Windows 走 ConPTY）创建；启动环境注入 `TERM=xterm-256color`、`COLORTERM=truecolor`、`TERM_PROGRAM=Tarmac`、`TARMAC_SOCKET`、`TARMAC_SESSION_ID`、`TARMAC_INSTANCE_ID`、`TARMAC_HOOK_FAILURE_DIR`，并在要求 token 时注入 `TARMAC_TOKEN`；清除继承的 `ELECTRON_RUN_AS_NODE` 与 `TERM_PROGRAM_VERSION`；未在 `options.env` 显式传入 `NO_COLOR` 时从子进程环境删除。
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
