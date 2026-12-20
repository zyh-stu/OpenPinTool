# 变更记录

记录面向用户和开发者的变更。格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [未发布]

### 修复

- **Windows 滚动截图**：修复内网 Win10 云桌面里滚动时屏幕显示正常、结束滚动却回到最初圈选画面且提示未检测到有效滚动的问题；抓屏改用桌面窗口 DC，能持续读到窗口内容的变化。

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
