# Tarmac 远程主机规格

App 除了本机 daemon，还能通过 SSH 连接其他机器上的 Tarmac daemon，支持局域网和 Tailscale 等 SSH 可达的网络。agent、PTY、hooks、用量都留在 daemon 所在的机器上，App 只负责显示和输入。交互原型见 [app-remote.html](design/app-remote.html) 。

## 传输

- App 执行系统自带的 `ssh`（Windows 为 OpenSSH 客户端），参数包括 `-T -o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=10 -o ServerAliveCountMax=3 -o Compression=yes [-p 端口] [用户@]地址 <远端命令>`，另加下节的 Tarmac 密钥与指纹文件参数。编辑主机时可以关闭该主机的 SSH 压缩，此时传 `-o Compression=no`。日常连接只用密钥或 ssh-agent，并直接利用系统 `ssh` 解析 `~/.ssh/config` 别名；密码只在首次连接时用一次，App 不保存密码。
- Rust 版（0.3.0）远端只需要单个 `tarmac` 可执行文件，默认远端命令为 `"$HOME/.local/share/tarmac/<版本>/tarmac" bridge`（即按版本分目录的单文件推送目标，首发只支持 Linux x64 远端）。主机配置可以改写这条命令（其他安装位置或自定义入口）。兼容读取旧版 `hosts.json`：保留用户自定义 `command` 并在版本或协议不匹配时提示更新；未自定义或仍指向旧 Electron 默认路径时可按版本自动更新。
- `tarmac bridge`（Rust `apps/tarmac/src/bridge.rs`）连接本机默认数据目录的 daemon socket；连不上时脱离终端启动同目录的 `tarmac daemon`。它启动的 daemon 不继承 `TARMAC_*` 和全部 `SSH_*` 变量：`SSH_CLIENT`、`SSH_CONNECTION` 含连接方的 IP，`SSH_AUTH_SOCK` 会把转发的 agent 交给 agent 进程，而 agent 继承 daemon 的环境。连接方 App 也不向远端传本机环境变量；agent 仍能从系统层面看到这条 SSH 连接（如 `ss -tn`、sshd 写入的认证日志），这不在 Tarmac 的控制范围内。随后在 stdout 写一行握手 JSON，再在 stdin/stdout 与 socket 之间原样转发字节，任一端关闭即退出。
- 握手：`{"tarmacBridge":1,"version":"<App 版本>","protocol":<协议版本>,"daemon":"running"|"started","shell":{"command":...,"args":[...]},"home":"<主目录>","hostname":"<主机名>"}`。当前协议版本为 `4`，0.4.0 起为 `5`（见 [Rust 规格](app-rust-spec.md) 第 14 节）。App 版本或协议版本与本机不一致时，App 拒绝连接并显示两端版本，随后提供「自动推送同版本 `tarmac`」引导（见下），不做向下兼容。
- daemon 没有新增网络监听；SSH 之外不开放端口。POSIX daemon 仍不要求 token，访问控制靠 socket 目录权限和 SSH 登录。

## 首次连接（密码登录一次，之后用密钥）

- Tarmac 的 SSH 文件都放在本机 `~/.ssh/`，统一以 `tarmac_` 开头，不与系统默认的 `id_*`、`known_hosts` 重名：私钥 `tarmac_ed25519`、公钥 `tarmac_ed25519.pub`、主机指纹 `tarmac_known_hosts`。只新建这几个文件，不修改 `~/.ssh` 下已有的任何文件；`tarmac_ed25519` 已存在时直接复用，不覆盖。私钥权限只允许当前用户（POSIX `0600`；Windows 继承用户目录 ACL）。
- 日常连接在固定参数之外加 `-i ~/.ssh/tarmac_ed25519 -o UserKnownHostsFile=~/.ssh/tarmac_known_hosts -o StrictHostKeyChecking=yes`；ssh 仍会尝试用户自己的密钥和 ssh-agent，已经配好免密登录的主机不需要首次连接。
- 首次连接只在添加主机对话框中由用户触发，Rust 版用 `russh` 库完成（系统 ssh 只从终端读密码）；若填写的是 `~/.ssh/config` 中的别名，先通过系统 `ssh -G` 解析真实的 `HostName` / `User` / `Port` 再交由 `russh` 建连，解析失败时返回明确错误：
  1. 连接对方，取得主机公钥，弹出 SHA256 指纹，用户点「接受并保存」后写入 `tarmac_known_hosts`；拒绝则中止。
  2. 用填写的密码登录一次。密码只保存在内存中，用完即丢，不落盘、不写日志、不包含在任何错误信息或界面显示中。
  3. 本机没有 `tarmac_ed25519` 时生成 ed25519 密钥对；把公钥追加到对方 `~/.ssh/authorized_keys`（目录和文件不存在时创建，权限 `0700`／`0600`），该行注释只写 `tarmac-app`，不含本机名称（agent 能读这个文件）；对方已有同一行时不重复追加，旧版本写入的 `tarmac-app@<本机名>` 行在部署时替换为新格式。
  4. 断开后按日常方式（系统 ssh、`BatchMode=yes`）重跑检查清单，全部通过才能添加。
- 主机指纹与 `tarmac_known_hosts` 中的记录不一致时拒绝连接，提示「主机指纹已变化」并显示新旧指纹；只有用户在对话框中重新接受后才替换该主机的记录。
- 移除主机时可勾选「同时删除对方 authorized_keys 中的 Tarmac 公钥」，需要主机在线，只删除与本机公钥一致、注释为 `tarmac-app`（含旧格式 `tarmac-app@<本机名>`）的行。
- 不提供记住密码。

## 单文件自动推送（0.3.0）

- 仅当目标 Linux x64 远端缺失同版本 `tarmac` 或 `bridge` 握手报告版本／协议不一致时，App 在界面展示目标主机、安装路径（`~/.local/share/tarmac/<版本>/tarmac`）、本机与远端版本，并在用户明确点击确认后经已有 SSH 连接上传（不提供永久自动同意）。
- 推送前经远端 `uname -sm` 检查架构：非 `Linux x86_64` 时明确提示不支持并中止；不覆盖正在运行中的旧版本二进制。
- 推送通过 `/bin/sh -s` 写入同目录隐藏临时文件（`chmod 755`），写完后由远端计算 `sha256sum`（回退 `shasum -a 256`）与本地安装包内 `tarmac` 二进制的 SHA-256 比对；一致后再原子改名为目标 `tarmac` 并使用新路径重连。用户取消、传输中断、权限不足或只读文件系统、SHA-256 校验失败时一律删除临时文件并报错，不留残余文件。
- 若对方已有旧版协议 v3 daemon 正在运行，按本机相同原则弹出二选一提示（「结束旧会话并升级」或「保持旧版退出」），绝不静默强杀旧 daemon。

## 主进程

- 主机配置存于 App 的 userData `hosts.json`：`id`（App 生成）、`name`、`address`、`user?`、`port?`、`command?`、`sshCompression?`（缺省开启）。本机固定 id `local`，不入配置。
- 每台主机一条独立连接，互不影响。Bridge 握手完成后，首个会话列表请求和 daemon 初始化重试共用 15 秒预算，超时显示「读取远程会话列表超时」。读取列表后发 `desktop-register`：本机另一个 App 退出时，daemon 看到还有桌面连接，就只分离而不结束会话。App 退出时远程连接直接关闭，不发 `desktop-exit`，远程会话一律继续运行。
- 远程连接断开后自动重连，间隔 1、2、4、8、16、30 秒，之后每 30 秒。自动重试期间保留上一轮失败原因，连接恢复后清除。用户「断开连接」后不重连，「立即重连」清零间隔。握手版本不一致时不自动重连，只能手动重试。
- 会话标识：本机会话 ID 不变；远程会话 ID 在主进程加前缀 `<主机 id>:`，渲染端把它当作不透明字符串。请求按前缀路由并去掉前缀，事件（含 `info.session`）加上前缀；`list`、`create` 带 `host` 字段指定主机。渲染端看到的会话附带 `host`。
- 项目历史按主机分开存：本机仍是 `projects.json`，远程为 `projects-<主机 id>.json`。远程目录是否存在和 git 分支通过 daemon 新增的只读请求 `workspace` 查询（`{type:'workspace', paths}` → `[{path, exists, branch, worktreeOf?}]`，`worktreeOf` 见 [Rust 规格](app-rust-spec.md) 15.10）。
- Shell 授权卡片、hooks 安装卡片只对本机会话出现；远程主机的 hooks 在那台机器上用 CLI 安装。

## 界面

- 左栏先按主机分组，再按目录分组。有远程主机时，远程主机在前、本机在后；只有本机时不显示主机标题，与现在一致。主机标题行显示名称、地址和连接状态（已连接 / 连接中 / 重连倒计时 / 版本不一致 / 已断开）。
- 主机菜单：立即重连、断开连接、编辑主机、从列表移除。移除只删除配置，不结束远端会话。「本机」标题行的菜单只有「新建 Shell」（在 App 启动目录新建），选中远程会话时也能在本机新建；已连接的远程主机没有会话和历史项目时，分组下显示「暂无会话 · 新建 Shell」，本机不显示。`Ctrl+Shift+N` 仍跟随当前会话所在主机。
- 添加主机：填写地址、用户名、端口、显示名称、远端命令（可留空）；「连接并检查」依次显示 SSH 登录、找到 Tarmac、版本一致、daemon 运行或已启动，全部通过才能添加。失败时说明原因和修复办法。密钥登录失败或主机指纹未知时，对话框转入首次连接：显示密码框和「用密码登录并部署密钥」，先确认指纹，再部署密钥并重跑检查清单。
- 新建（`Ctrl+Shift+N`）在当前会话所在的主机和目录新建 Shell，用该主机握手给出的默认 Shell。左侧栏底部收口为统一「历史项目」区，将本机（`projects.json`）与各远程主机（`projects-<主机 id>.json`）的历史项目合并按最近使用排序，每行右侧以主机来源胶囊标记（本机／在线远程主机／离线远程主机）；点击任一历史项目即在对应主机与原目录新建 Shell，离线主机点击提示先重连。
- 远程连接断开时：会话保留断开前的信息，状态显示「状态未知」并变暗；中栏提示 agent 仍在远程运行，不能输入；不能在这台主机上新建。重连后按现有 resync 流程恢复画面。
- 标题栏和右栏诊断显示当前会话所在的主机。标题栏右侧的 CPU、内存和网速来自当前会话所在主机的 daemon（只读 `system` 请求，返回累计计数，速率由 App 用相邻两次采样计算）；时间也用该主机返回的时间戳和 UTC 偏移显示对方的本地时间；断开或旧版 daemon 不支持时，数据和时间都不显示。
- 多个 App 连同一个 daemon（例如 Windows 与 Linux 本机各开一个）时，同一会话同一时刻只由一个连接控制。App 加载会话（后台预加载和点选都算）时用 `attach` 的 `ifFree`：另一个仍在线的连接正控制该会话时，daemon 返回 `SESSION_BUSY`，不转移控制权。App 把这类会话标记为让出，点到它时在中栏显示「这个会话正在另一个 Tarmac 窗口中操作」，点「在这里继续」才强制接管；被接管的一方也显示同样的说明，不再显示英文报错。每个 App 启动时生成实例 ID，在 `desktop-register` 中带上；同一实例的旧连接（远程链路尚未超时）不算另一个窗口。协议不匹配时连接在握手阶段被拒绝。
- 退出确认只针对本机会话；有已连接的远程主机时，在说明里写明远程会话继续运行。
- 贴图：远程主机上的 agent 读的是那台机器的剪贴板，读不到 App 所在机器的。远程会话里按 `Ctrl+V` 时，主进程读本机剪贴板（`clipboard.read()`，优先 `image/png`）：有图片就经该主机的连接用 `upload` 请求分片发过去（每片 1 MiB，单张最多 20 MiB，只接受 PNG／JPEG／GIF／WebP，按文件头判断），对方 daemon 存到 `<数据目录>/uploads/<会话 ID>/<时间>-<上传 ID 前 8 位>.<扩展名>`（目录 0700、文件 0600），渲染端把返回的绝对路径粘贴进终端（程序开启 bracketed paste 时按粘贴包裹），不自动回车；剪贴板里没有图片时照常把 `Ctrl+V` 发给 agent。上传期间敲的键先暂存，等路径或 `Ctrl+V` 写入后再按顺序发出。拖入图片文件到远程会话的终端同样上传并粘贴路径，多张以空格分隔。会话进程退出时删除它的上传目录，daemon 启动时清空整个 `uploads/`。本机会话不接管，`Ctrl+V` 仍由 agent 自己读剪贴板。对方 daemon 不认识 `upload` 时提示对方版本过旧。

## 项目文件窗口与独立 Git 历史窗口

- 远程项目的文件浏览与 Git 历史均以**独立桌面窗口**打开，与本机使用同一组协议 v5 请求（[Rust 规格](app-rust-spec.md) 第 14、15 节），经 `tarmac bridge` 原样转发；读写与只读边界均由远程 daemon 校验，只限该主机注册表中会话的工作目录。
- 目录列表、文件读写与只读 Git 历史均使用协议 v5，经同一条 SSH 连接传输，沿用该主机的 SSH 压缩设置。目录列表和提交历史为 JSON，读取文件时按块返回 Base64 编码的数据。
- 同步：App 仅对已打开的远程项目文件窗口以 `coalesceMs = 2000` 订阅监听，状态栏显示「远程 <主机> · 改动约每 2 秒同步」。关闭该独立文件窗口时取消其监听和搜索，不影响主窗口会话与其他独立窗口。
- 远程主机找不到 `git` 或项目不是仓库时，文件窗口不显示「变更」视图、Git 历史窗口显示空态提示。
- **远程 Git 历史能力协商**：`desktop-register` 成功时识别可选的 `gitHistoryVersion: 1`，仅向已声明该能力的远程主机发送 `git-log`／`git-show`；旧版 v5 远程 daemon 缺少该字段时，独立 Git 历史窗口明确提示不支持并保持会话连接不断开。
- 删除：远程 daemon 报告回收站不可用时，确认框写明「永久删除，无法恢复」，用户确认后才永久删除。
- HTML 预览：读取文件内容写到本机临时目录后用本机浏览器打开，所引用的 CSS 与图片不随之下载；App 退出时清理。
- 「在文件管理器中显示」「用默认程序打开」对远程文件不可用。
- 断线：未保存内容保留在内存，禁止保存并提示，可「另存到本机」；重连后照常保存，写入前的版本校验照常生效。
- 插入引用（含文件窗口路径引用与 Git 历史窗口提交／路径引用）只能插入同一主机上的会话。

## Agent Token 用量统计

- 远程 daemon 负责从该主机的 agent 会话记录采集，并在自己的数据目录保存 `usage.sqlite3`。App 经已有 SSH bridge 发送只读统计请求，项目身份以当前连接的主机 ID 和项目路径区分。各主机使用 App 下发的同一组 UTC 日期边界，详见 [Rust 规格](app-rust-spec.md#16-agent-token-用量统计) 。
- `desktop-register` 成功时识别可选的 `usageStatsVersion`，只向已声明支持的连接发统计请求。现有 App 版本与协议检查照常进行。主机断线、超时或不支持时，Dashboard 标出该主机及汇总覆盖范围。重连后重新获取能力和统计。统计沿当前连接只读查询。

## 验证

- `apps/tarmac-app/src/remote/` 的测试用本机 `russh` 服务端与系统 `ssh` 检查指纹、密码授权、密钥部署和撤销、SSH 别名、远端推送、连接状态和图片分片。
- `apps/tarmac/tests/bridge_config.rs` 检查 bridge 启动 daemon、环境隔离和协议转发。`tarmac-core` 集成测试检查会话和上传生命周期。
- 真机验收从相应客户端连接实际 Linux x64 主机，覆盖首次连接、重连、远程贴图、卸载及旧协议提示。
