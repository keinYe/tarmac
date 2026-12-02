# 终端字体选择

## 已选组合

- 英文、数字与代码：`Ubuntu Sans Mono`。
- 中文与中文标点：`MiSans Regular`。
- Shell 提示符图标：`Symbols Nerd Font Mono`，排在回退列表最后，只补私有区（PUA）图标。

MiSans 采用小米自有的免费商用许可，详见 [官方许可协议](https://hyperos.mi.com/font-download/MiSans%E5%AD%97%E4%BD%93%E7%9F%A5%E8%AF%86%E4%BA%A7%E6%9D%83%E8%AE%B8%E5%8F%AF%E5%8D%8F%E8%AE%AE.pdf) 。

## Tarmac App 内置字体

Tarmac 的终端格子尺寸按 Ubuntu Sans Mono 调整，中文用 MiSans，其他系统一般没有这两种字体，所以 App 自带字体文件，不依赖系统安装（2026-11-19 起）。

- 文件在 `apps/tarmac-app/assets/fonts/`：`ubuntu-sans-mono.ttf`、`ubuntu-sans-mono-italic.ttf`、`ubuntu.ttf`（界面文字）、`misans-regular.ttf`、`symbols-nerd-font-mono.ttf`，均为原始文件，只改了文件名。App 启动时通过 GPUI 加载。
- 许可要求：
  - Ubuntu Font Licence 1.0 允许捆绑和再分发，但每份副本都要附版权声明和许可全文，即 `ubuntu-font-licence.txt`。
  - MiSans 许可禁止单独分发字体，但允许分发用它制作的应用；前提是在软件中注明使用了 MiSans（标题栏 Tarmac 名称的悬停提示）、副本附带协议原文（`misans-license.pdf`），并且不得改编字体，所以不能裁剪字符集，只能整个放进去。
  - Symbols Nerd Font Mono 来自 [Nerd Fonts v3.5.1](https://github.com/ryanoasis/nerd-fonts/releases/tag/v3.5.1) 的 `NerdFontsSymbolsOnly.zip`。字体本身是 MIT 许可（`symbols-nerd-font-license.txt`），其中各图标集沿用上游许可（MIT、CC BY 4.0、Apache 2.0、OFL 1.1 等），清单见随包附带的发行说明原文 `symbols-nerd-font-readme.md`。标题栏悬停提示同样注明了来源。
  - 打包时许可文件与字体一同复制，Linux 包的冒烟脚本逐字节核对文件。
- 加入 Symbols Nerd Font 的原因：macOS 上 GPUI 的回退顺序是指定的回退字体加上系统默认回退列表，系统列表不包含用户自己安装的 Nerd Font，p10k、starship 等提示符的图标会显示成问号方块（2026-12-02）。
- 各平台回退的实际行为：
  - macOS：GPUI 按字体族名把回退字体写进 CoreText 的 cascade list，而随包字体只加载在 GPUI 自己的内存字体源里，CoreText 按名字找不到。所以 App 启动时由 `tarmac_sys::fonts` 把随包字体注册到本进程（`kCTFontManagerScopeProcess`，不影响系统，进程退出即失效），MiSans 和 Symbols 才能作为回退字体生效。
  - Linux：GPUI 加载字体族时会跳过没有字母 `m` 的字体，Symbols 因此不在回退列表里，只在 cosmic-text 最后扫描全部字体时被找到。系统里另有字体覆盖同一私有区码位时会被抢先，例如装了 AR PL UMing/UKai HK 时，U+E0A0（git 分支图标）显示为汉字；其他图标不受影响。修复需要给 `gpui-pre-wgpu` 打补丁，暂未处理。
  - Windows：未验证。
- 更新字体时，要从官方来源替换原始文件，不转换格式或裁剪。

## 候选字体来源

选型时比较过以下字体：开源终端字体为更纱黑体、Maple Mono CN、霞鹜文楷等宽版，以 Ubuntu Sans Mono 为西文参照；厂商字体为阿里巴巴普惠体 3.0、鸿蒙黑体、Noto Sans CJK SC、MiSans，并附 Google Sans Code 西文样例。

| 字体 | 官方来源 |
| --- | --- |
| 更纱黑体 | [Sarasa Gothic](https://github.com/be5invis/Sarasa-Gothic) |
| Maple Mono CN | [Maple Mono](https://github.com/subframe7536/maple-font) |
| 霞鹜文楷等宽版 | [LXGW WenKai](https://github.com/lxgw/LxgwWenKai) |
| 阿里巴巴普惠体 | [阿里字体官网](https://www.alibabafonts.com/) |
| 鸿蒙黑体 | [华为设计资源](https://developer.huawei.com/consumer/cn/design/resource-V1/) |
| Noto Sans CJK | [Noto CJK](https://github.com/notofonts/noto-cjk) |
| Google Sans Code | [Google Fonts](https://github.com/google/fonts/tree/main/ofl/googlesanscode) |
| MiSans | [小米字体官网](https://hyperos.mi.com/font/zh/) |

## 验证范围

Tarmac 内置字体（2026-11-19）：Linux 上把同一段中英文混排文字分别用包内字体和系统字体渲染，结果逐像素一致；Windows 和 macOS 上的实际效果尚未验证。

Symbols Nerd Font（2026-12-02）：Linux（未安装任何 Nerd Font）上截图核对，苹果、文件夹、git、锁、powerline 箭头图标正常，中文与 ASCII 不变，U+E0A0 受上述 Linux 限制。macOS 进程内注册只通过了 `x86_64-apple-darwin` 目标的编译检查，尚待真机验证。
