# 变更记录

记录面向用户和开发者的变更。格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [未发布]

## [1.1.0] - 2026-12-23

### 新增

- **剪贴板历史（扩展，仅 Linux：UOS 20 / Ubuntu）**：守护进程用 XFixes 事件记录复制的纯文本与图片，SHA-256 去重/提前，默认 500 条、200MB、单条 50MB（超大图片可只退记纯链接）；带标准敏感标记的条目跳过。
- 内置剪贴板历史面板（`Alt+V`，首选项可改绑；托盘「剪贴板历史」同入口）：子串搜索、文本/图片预览、Enter/双击写回剪贴板、删除；UOS/X11 原生居中并跳过任务栏，Ubuntu Wayland 经 XWayland，关闭时恢复 GNOME 输入源。
- 首选项新增「剪贴板历史」分组（启用开关、最大条数、监听状态/错误、清空确认）；新增 CLI `pin-tool clipboard list / decode / delete / clear`；配置新增 `clipboard_hotkey` / `clipboard_history_enabled` / `clipboard_max_items`。

### 变更

- **截图 `Ctrl+B` 路径格式**：复制到剪贴板改为 `@` 开头的绝对路径纯文本（如 `@/home/.../xxx.png`、`@C:\...\xxx.png`），避免 opencode 等把裸本地图片路径自动识别成附件；仍先快速保存 PNG，保存失败不改剪贴板。贴图右键「复制图片路径」保持裸绝对路径。

### 修复

- **Ubuntu XWayland 面板焦点**：Mutter 忽略 `_NET_ACTIVE_WINDOW` 与 winit Focus，第二次唤起后方向键无焦点；改为同时 `XSetInputFocus` 直接聚焦，并由独立线程每 40ms 重试（避免失焦窗口重绘定时拖到约 1 秒），显示/隐藏连续切换焦点均正确归还/取回。
- **UOS 面板二次唤起焦点**：第二次显示时 winit 保留上次的 `focused=true` 会提前取消焦点重试；改为以 X11 `_NET_ACTIVE_WINDOW == 面板窗口` 确认焦点，显示后重发 `_NET_ACTIVE_WINDOW` + Focus 直至真正激活。
- **UOS 面板键盘焦点**：`Alt+V` 打开面板后 X11 窗口未获得焦点，方向键/回车要先用鼠标点一下；显示后重发 EWMH `_NET_ACTIVE_WINDOW` 与 Focus 直至 `viewport.focused`，隐藏时归还打开前的活动窗口。
- **X11 带修饰键全局热键**：先松开 Alt 再松开 V 时 X11 KeyRelease 的修饰键状态已变化，按下标记未清除，导致 `Alt+V` 等带修饰键热键按多次只触发一次；改为松开对应 keycode 即清除按下状态。
- **Linux 文本剪贴板**：`Ctrl+B` 复制的图片路径等文本在 Ubuntu GNOME Wayland 的网页（Edge 等原生 Wayland 浏览器）中无法 `Ctrl+V`；X11/XWayland 文本拥有者补齐 `text/plain` 等标准 target。
- **历史底图命名**：并发写入时在底图 ID 中加入进程内序号，避免同一时刻生成相同文件名、导致回放按底图去重后少一条记录（Windows 时钟精度较低时可能触发）。

> 验证范围：`cargo test --locked` 660 passed、`cargo check --all-targets` 与 `--no-default-features` 通过；Debian 10 容器 release 打包（最高 `GLIBC_2.28`、无 libpipewire）并部署 UOS 20：版本 1.1.0、`hotkeys.json` F1/F3/Alt+V `actual == configured` 且 `error=null`、`clipboard-history.json` 为 `watching`，X11 剪贴板测试文本经 CLI 捕获/解码/清空通过，面板控制通道连续显示/隐藏、居中、`_NET_WM_STATE_SKIP_TASKBAR/SKIP_PAGER` 与焦点切换实测通过。Ubuntu 宿主（GNOME Wayland + XWayland）已部署同一版本：`gnome-custom` 三热键 `actual == configured/error=null`、剪贴板捕获/解码/清空、面板经 XWayland 居中、skip-taskbar 与连续显示/隐藏焦点切换（XSetInputFocus）实测通过。真实 Alt+V 按键连按、托盘入口、搜索输入法、预览/删除/复制回写、跨重启持久化及 Windows 未实机验证，待按 `docs/linux-verification.md` 手动回归。

> 验证范围：Ubuntu 自动检查 648 passed（clippy 2 条历史警告）并部署 1.0.4，用户实机确认 Edge 网页 `Ctrl+V` 已恢复；UOS 20、Windows 10/11 已部署 1.0.4（Windows 确认进程/热键/启动日志；UOS VM 停在登录界面，热键待登录后注册）。

## [1.0.3] - 2026-12-22

### 新增

- **截图快速保存并复制路径**：截图标注阶段与滚动长图预览按 `Ctrl+B`（首选项可改绑，仅截图界面内生效）快速保存 PNG，并把绝对路径纯文本写入剪贴板；保存失败不改剪贴板。
- **贴图右键「复制图片路径」**：文件贴图复制原文件绝对路径；截图/剪贴板贴图先按当前所见保存 PNG 到 Quick Save 目录再复制路径，失败不改剪贴板。

### 变更

- **发布包附精简用户手册**：新增三端共用的 `USER-MANUAL.txt`（各功能用法、快捷键、OCR、配置修改与常见问题）；Windows x64 zip、UOS 20 兼容包和 Ubuntu tar.gz 均随包分发，平台 README 只保留本包安装与校验等差异说明。

### 修复

- **CI 发布**：修复 UOS 20 包内文档校验在 `pipefail` 下因 `grep -q` 提前退出触发 SIGPIPE（退出码 141）；适配 GitHub 不可变 Release，三端改为先创建草稿并上传附件，等全部附件到齐后再正式发布。
- **Windows 滚动截图**：修复内网 Win10 云桌面里滚动时屏幕显示正常、结束滚动却回到最初圈选画面且提示未检测到有效滚动的问题；抓屏改用桌面窗口 DC，能持续读到窗口内容的变化。

> 验证范围：以下功能在 1.1.0 开发构建上验证：Ubuntu 自动检查 647 passed（clippy 2 条历史警告）、已部署 1.1.0 且 F1/F3 已注册；Debian 10 容器 643 passed 并打出 UOS 1.1.0 包（已安装，VM 停在登录界面未完成交互）；Windows 10/11 已打包安装并确认进程/热键/启动日志；三端界面交互待手动回归。

## [1.0.1] - 2026-12-19

### 修复

- **Linux 剪贴板**：`Ctrl+C` / 贴图复制的内容不再随截图进程退出而消失；由后台持有进程继续提供图片/文本，WezTerm 的 `Alt+Shift+V` 等外部程序可正常读取图片剪贴板。
- **Windows 贴图恢复**：并发按 `F3` 恢复同一条关闭记录时只会恢复一次，不再出现多个贴图共享同一临时文件而互相打成破图。
- **临时图清理**：Windows 短路径/符号链接写法引用的正在使用贴图不再被误当孤儿删除。
- **CI 发布**：修复 UOS 20 容器内 ABI 校验因默认 shell 为 dash 失败、Windows 单测并发误删与重复恢复；推送 `v*` 标签时 Ubuntu 也会发布 tar.gz 到 GitHub Releases。

> 验证范围：Ubuntu（GNOME Wayland/XWayland）自动检查 640 passed，实机 `Ctrl+C` 后 WezTerm 保存脚本成功生成 PNG；UOS 20、Windows 11、Windows 10 已安装 1.0.1 并确认版本、进程、F1/F3 热键与启动日志，UOS/Windows 交互未回归。

## [1.0.0] - 2026-12-19

### 变更

- **仓库迁移**：新仓库 `OpenPinTool` 只保留当前代码与现行文档，不携带旧历史、已完成归档和审查快照。
- **版本线**：从 1.0.0 开始，独立于旧仓库的 0.x 版本线。
- **CI**：`build-windows` 与 `build-uos20` 在推送 `v*` 标签时把打包产物发布到 GitHub Releases；
  `main`/PR 仍只上传 Actions artifacts。

> 0.7.6 之前的历史变更记录不随本仓库分发，见维护者的私有归档。
