# Tarmac 0.3.0 功能说明草稿（待 G8 切换并入 README / 使用指南）

> 注：本文件为 0.3.0 预览阶段的安装、通知与会话恢复说明草稿，在正式切换发布前，现行版本仍以 `README.md` 与 `docs/tarmac-guide.md` 为准。

## 安装、升级与卸载

安装、升级与卸载均不会自动改动 `~/.claude`、`~/.codex`、`~/.kimi-code`、`~/.gemini` 或你的 Shell 启动文件，也不会强行终止已在后台运行的历史 daemon（若检测到旧协议 v3 daemon，界面会提示「结束旧会话并升级」或「退出继续用旧版」）。

### Linux（Ubuntu 24.04 `.deb` / `.tar.gz`）

- `.deb` 安装到 `/opt/tarmac/`，并在 `/usr/bin/tarmac` 创建命令入口、写入桌面启动项（`tarmac.desktop`）与应用图标。
- 包内保留 1～2 个版本的旧命令兼容垫片（`/opt/tarmac/Tarmac`）：若已有 agent 配置仍调用旧 Electron 命令格式（`ELECTRON_RUN_AS_NODE=1 .../Tarmac .../cli.cjs ...`），将自动零配置转发到 `/opt/tarmac/tarmac`。打开界面后可在接入卡片中按需升级为新版命令格式。
- 卸载前建议先在界面中撤销不再需要的 hooks；若是从 0.2.x Electron 版本升级而来，遗留在 `~/.config/tarmac-app` 根目录下的 Electron 浏览器缓存可按需手动清理，Tarmac 不会主动删除你的任何配置。

### Windows 11 x64（Inno Setup `.exe` / 便携 `.zip`）

- 安装程序默认采用单用户模式安装到 `%LOCALAPPDATA%\Programs\Tarmac`（无需管理员权限），并在开始菜单创建快捷方式。
- 包内同时在 `resources\app\dist\native\tarmac-native.exe` 保留旧命令行兼容入口，可无缝承接尚未升级的旧 hooks。
- 安装包未签名，首次运行如遇 SmartScreen 提示，可点击「更多信息」后选择「仍要运行」。

### macOS x86_64（Intel Mac 未签名 `.dmg`）

- 仅支持 Intel macOS（x86_64）。拖入 `Applications` 后首次运行因应用未签名可能触发 Gatekeeper 拦截，可右键 `Tarmac.app` 选择「打开」，或在确认来源可信后执行：
  `xattr -dr com.apple.quarantine /Applications/Tarmac.app`

## 桌面系统通知

- 当后台标签页（本机或已连接的远程主机）中的 Claude Code、Codex、Kimi 或 Antigravity 进入「等待输入」或「等待授权」状态时，会弹出系统桌面通知。
- 点击通知可直接将 Tarmac 窗口置前并切到对应会话；若该会话已经退出，界面底部会提示「该会话已退出」。
- 为避免频繁打扰：
  - 当 Tarmac 窗口处于前台且你正在查看该会话时，不会重复弹窗。
  - 同一会话同一状态 30 秒内只通知一次；若从「等待输入」升级为「等待授权」，会立即发出通知。
  - 顶栏右侧提供「通知 / 静音」一键开关（状态持久化保存），同时会自动尊重操作系统的免打扰设置。

## 重启后恢复会话

- 若机器重启或后台 daemon 重启，此前运行中的终端会在左栏与主视图以「上次会话（可恢复）」展示，**绝不会自动重新启动**，由你确认后再操作。
- 点击条目后可按当前状态选择：
  - **续接对话**：仅当会话为 Claude Code（`claude --resume <id>`）或 Codex（`codex [-p <profile>] resume <id>`）、绑定过唯一且明确的会话 ID、且原工作目录仍存在时可用。
  - **在原目录新建 Shell**：当会话为普通 Shell、Kimi、Antigravity，或同一终端内发生过多次会话切换/ID 冲突导致无法安全确认单一目标时，系统自动降级为仅允许在原目录新开普通 Shell，防止续错对话。
  - **移除记录**：清除该条重启恢复条目。若原工作目录已被删除或移动，将仅允许移除记录。
