# 变更记录

记录面向用户和开发者的变更。格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [未发布]

### 修复

- **Linux 文本剪贴板**：`Ctrl+B` 复制的图片路径等文本在 Ubuntu GNOME Wayland 的网页（Edge 等原生 Wayland 浏览器）中无法 `Ctrl+V`；X11/XWayland 文本拥有者补齐 `text/plain` 等标准 target。
- **历史底图命名**：并发写入时在底图 ID 中加入进程内序号，避免同一时刻生成相同文件名、导致回放按底图去重后少一条记录（Windows 时钟精度较低时可能触发）。

> 验证范围：Ubuntu 自动检查 648 passed（clippy 2 条历史警告）；GNOME Wayland 下 `__clipboard-text` 已暴露 `text/plain` / `text/plain;charset=utf-8` / `UTF8_STRING` 等 target 且替换后正常退出；网页 `Ctrl+V` 待实机确认。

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
