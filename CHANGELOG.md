# 变更记录

记录面向用户和开发者的变更。格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [未发布]

## [1.1.4] - 2026-12-27

### 变更

- **剪贴板历史默认关闭**：`clipboard_history_enabled` 默认改为 `false`；首选项「剪贴板历史 → 启用剪贴板历史」打开并保存后才开始监听和记录，设置会保留到下次启动；关闭后停止系统剪贴板监听并清理状态文件，已有历史保留。

### 修复

- **关闭剪贴板历史时解绑热键**：开关关闭后不再注册/绑定其全局热键（默认 `Alt+V`），按热键或托盘/触发命令也不会打开面板；重新打开并保存后恢复绑定，配置里的该热键在关闭时不参与冲突校验。

> 验证范围：Ubuntu 宿主自动检查 676 passed（clippy 5 条历史警告）并部署 1.1.4，确认版本、进程、热键、启动日志与默认关闭；开关切换时 `hotkeys.json.clipboard.actual` 在 `null`/`Alt+V` 间切换，GNOME 自定义快捷键列表同步移除/恢复第三项。UOS 20 Pro（glibc ≤ 2.28、无 libpipewire 包）与 Windows 11/10 已部署 1.1.4，确认版本、进程、热键与启动日志；X11 与 Windows 实机验证关闭开关解绑第三键、重新开启恢复绑定，Windows 启用捕获与关闭清状态通过。首选项开关的真实点击交互待手动确认；GitHub Actions build-ubuntu/build-uos20/build-windows 在 `7374b75` 全绿。

## [1.1.3] - 2026-12-24

### 变更

- **截图保存按钮**：圈选/长图预览工具栏的保存按钮改为关闭覆盖层后弹出系统保存对话框（默认路径与文件名同 Quick Save；Linux 支持 zenity/kdialog 与 UOS 20 DDE 系统对话框，未写扩展名自动补 `.png`）。`Ctrl+S` 仍直接保存到配置路径；取消对话框会放弃本次截图；无可用对话框时直接按 `Ctrl+S` 的 Quick Save 默认逻辑保存（优先 CLI `--save`，否则配置目录）。
- **OCR 结果窗**：移除「复制」按钮；识别成功仍默认自动复制，编辑后可在文本框选中文本按 `Ctrl+C` 复制。

> 验证范围：Ubuntu 宿主自动检查 671 passed（clippy 5 条历史警告）并部署 1.1.3，确认版本、进程、F1/F3/Alt+V 热键与启动日志；UOS 20 容器 `--no-default-features` 667 passed、GLIBC ≤ 2.28 且无 libpipewire，已打包安装并确认版本/进程/热键/启动日志，DDE D-Bus 对话框协议经转发会话总线 create/accept/selectedFiles/destroy 实测通过；Windows 11 `cargo test --locked` 660 passed 并打包部署 Win11/Win10，确认版本/热键/启动日志，eframe 退出后保存对话框探针进入模态等待。Ubuntu/UOS 保存按钮与 OCR 真实点击交互、Windows 保存对话框手动复验待用户确认；GitHub Actions build-ubuntu/build-uos20/build-windows 在代码提交 `2965933` 全绿。

## [1.1.2] - 2026-12-23

### 变更

- **剪贴板历史大文本性能**：大文本条目的预览切换、捕获去重与写回剪贴板减少多余内存复制，面板响应更快、内存峰值更低。

### 修复

- **剪贴板历史（Linux/X11）**：大文本写回剪贴板超过 X11 单次属性请求上限（约 16MB）时改为分块写入，避免面板提示复制成功但外部程序粘贴失败。

> 验证范围：Ubuntu 宿主自动检查 665 passed（clippy 5 条历史警告）并部署 1.1.2，确认版本/进程/热键/启动日志；UOS 20 容器 661 passed（--no-default-features）、GLIBC ≤ 2.28 并打包安装，确认版本/进程/热键/启动日志；Windows 11/10 打包安装并确认版本/进程/热键/启动日志；GitHub Actions build-ubuntu/build-uos20/build-windows 全绿；面板大文本预览与写回交互待手动回归。

## [1.1.1] - 2026-12-23

### 新增

- **剪贴板历史支持 Windows 10/11**：Windows 运行守护进程时通过系统剪贴板监听自动记录文本与图片，`Alt+V`（首选项可改绑）或托盘「剪贴板历史」打开同一面板；支持搜索、预览、写回剪贴板、删除、清空与首选项状态显示，数据位于 `%LOCALAPPDATA%\pin-tool\clipboard-history\`。
- **剪贴板历史目录可配置**：首选项「剪贴板历史」新增「历史目录」（配置字段 `clipboard_history_dir`），支持绝对路径与 `~`，保存时自动创建目录；更换目录只影响之后捕获、面板与 CLI 的读写，旧目录内容不会自动迁移或删除。

### 变更

- **贴图右键「复制图片路径」路径格式**：改为复制 `@` 开头的绝对路径纯文本（与 `Ctrl+B` 一致），避免聊天/编辑器把裸本地图片路径自动识别成附件；文件贴图为原文件路径，截图/剪贴板贴图先快速保存 PNG 再复制该路径。

### 修复

- **剪贴板历史（UOS/X11）**：部分应用复制文本/富文本时读取图片通道返回类型错误，导致历史整条跳过；改为继续尝试读取纯文本。

## [1.1.0] - 2026-12-23

### 新增

- **剪贴板历史（扩展，仅 Linux：UOS 20 / Ubuntu）**：守护进程用 XFixes 事件记录复制的纯文本与图片，SHA-256 去重/提前，默认 500 条、200MB、单条 50MB（超大图片可只退记纯链接）；带标准敏感标记的条目跳过。
- 内置剪贴板历史面板（`Alt+V`，首选项可改绑；托盘「剪贴板历史」同入口）：子串搜索、文本/图片预览、Enter/双击写回剪贴板、删除；UOS/X11 原生居中并跳过任务栏，Ubuntu Wayland 经 XWayland，关闭时恢复 GNOME 输入源。
- 首选项新增「剪贴板历史」分组（启用开关、最大条数、监听状态/错误、清空确认）；新增 CLI `pin-tool clipboard list / decode / delete / clear`；配置新增 `clipboard_hotkey` / `clipboard_history_enabled` / `clipboard_max_items`。

### 变更

- **截图 `Ctrl+B` 路径格式**：复制到剪贴板改为 `@` 开头的绝对路径纯文本（如 `@/home/.../xxx.png`、`@C:\...\xxx.png`），避免 opencode 等把裸本地图片路径自动识别成附件；仍先快速保存 PNG，保存失败不改剪贴板。贴图右键「复制图片路径」保持裸绝对路径。

### 修复

- **Linux 文本剪贴板**：`Ctrl+B` 复制的图片路径等文本在 Ubuntu GNOME Wayland 的网页（Edge 等原生 Wayland 浏览器）中无法 `Ctrl+V`；X11/XWayland 文本拥有者补齐 `text/plain` 等标准 target。
- **历史底图命名**：并发写入时在底图 ID 中加入进程内序号，避免同一时刻生成相同文件名、导致回放按底图去重后少一条记录（Windows 时钟精度较低时可能触发）。

> 验证范围：Linux（UOS 20 X11 / Ubuntu GNOME Wayland+XWayland）自动检查与剪贴板捕获、面板显隐聚焦、全局热键注册实测通过；真实 Alt+V 按键交互、托盘/输入法/预览删除复制及 Windows 未实机回归。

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
