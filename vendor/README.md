# vendor：打过补丁的上游 crate

这里的 crate 通过根 `Cargo.toml` 的 `[patch.crates-io]` 替换 crates.io 上的同版本 crate，并且不属于 workspace 成员（`exclude = ["vendor"]`），所以 workspace 的 fmt、clippy、test 都不检查它们。每个补丁都只改动必要的部分，被修改的文件开头注明了「Modified for Tarmac」。升级上游版本时，必须按下文重新应用并复核补丁。

| crate | 上游版本 | 许可 | 补丁内容 | 原因 |
|---|---|---|---|---|
| `alacritty_terminal` | 0.26.0（crates.io） | Apache-2.0 | 只增加序列化：给网格、光标、模式、字符集、制表位、颜色、选区等类型加 serde derive，`Colors` 手写 serde，新增 `TermState`／`TermStateRef`、`impl Serialize for Term` 与 `Term::from_state` | 结构化快照（`docs/app-rust-spec.md` 第 3 节） |
| `gpui-base` | 0.11.0（crates.io） | Apache-2.0 | `src/text/inline_flow.rs` 禁止 `hanging_len` 越界切分带 `font_family` 的行内代码片段，并在 `WrapFragments::start_line` 中同步裁剪 `Element` 片段并更新 `ix_start`，附回归单测（见 `patches/gpui-base-inline-flow.diff`） | 修复 Markdown 预览在行内代码以空格或标点开头换行时字节偏移 `+1` 错位、撞上多字节中文字符触发 panic 崩溃 |
| `vte` | 0.15.0（crates.io） | Apache-2.0 OR MIT | 只增加序列化：`Processor`、`Params` 等的 serde derive，`KeyboardModes` 开启 bitflags 的 serde | 快照必须包含解析器状态（未完成的转义序列、同步更新缓冲） |
| `xim-ctext` | 0.3.0（crates.io） | MIT | `compound_text_to_utf8` 改为按 GL/GR 状态机解码，经 `encoding_rs` 支持 ASCII、Latin-1、GB2312/GBK、JIS X 0208/EUC-JP、KS C 5601/EUC-KR、UTF-8 段及混排，并修正短段下溢 | X11 + ibus/fcitx 发送 `ESC $ ( A` 中文 GB2312 复合文本时，原版直接报 `UnsupportedEncoding` |
| `zed-xim` | 0.4.0-zed（crates.io） | MIT | `ResetIcReply`、`Commit`、`PreeditDraw` 三处由 `.expect("Encoding Error")` 改为 `log::warn!` 并丢弃该事件（同步 Commit 仍回 `SyncReply`） | 防止 X11 XIM 编码异常导致 GPUI 主线程 panic 崩溃（#60578 对策） |

`alacritty_terminal` 与 `vte` 补丁全文见 `patches/serde-snapshot.diff`：用 `diff -ruN` 比较 crates.io 原始源码与本目录，共 10 个文件，新增 182 行、删除 3 行。`gpui-base` 补丁见 `patches/gpui-base-inline-flow.diff`。

为了控制仓库体积，没有收入的上游文件有：`alacritty_terminal` 的 `tests/`（其中的 ref 录制约 46 MB）、`gpui-base` 的 `tests/`、`benches/`、`Cargo.lock` 与 `Cargo.toml.orig`、`vte` 的 `examples/`、`.builds/` 与 `doc/`，以及 `zed-xim` 的 `examples/`、`benches/`、`.github/`、`.vscode/`。对应的 `[[test]]`／`[[example]]`／`[[bench]]` 条目已从各 `Cargo.toml` 中去掉。

## 复核方法（升级或改动补丁时）

1. 从 crates.io 下载新版本源码，把 `patches/serde-snapshot.diff` 应用上去，冲突处手工合并，确认补丁仍然只增加序列化，不改变解析或渲染逻辑。
2. 在一个临时目录里（不在本仓库中）把打完补丁的完整上游源码作为独立 workspace，跑上游自带的全部测试，包括 alacritty_terminal 的 ref 录制测试：`cargo test -p alacritty_terminal`、`cargo test -p vte --features ansi,serde`。
3. 回到本仓库跑 `cargo test -p tarmac-term`，其中包括快照往返语料测试。
4. 更新本表与 `patches/serde-snapshot.diff`。

## 已知上游缺陷（未修复）

- vte 0.15.0 `advance_partial_utf8`：一个 2 字节的 UTF-8 字符被读取边界切开、而且后面紧跟一个完整字符时，下一个字符会被吞掉，结果取决于分块方式。对策：daemon 只在完整的 UTF-8 字符边界处切分输出记录，界面逐条应用、不合并不切分，见规格 2.5 节。
- alacritty_terminal 0.26.0 `push_keyboard_mode`：栈满时错误地执行了 `title_stack.remove(0)`。开启 `kitty_keyboard` 后，程序只要输出 4097 次 `CSI > 1 u` 就会 panic。对策：重构版保持 `kitty_keyboard = false`，规格第 3 节有说明。
