# 变更记录

记录面向用户和开发者的变更。格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [未发布]

## [1.0.0] - 2026-12-19

### 变更

- **仓库迁移**：新仓库 `OpenPinTool` 只保留当前代码与现行文档，不携带旧历史、已完成归档和审查快照。
- **版本线**：从 1.0.0 开始，独立于旧仓库的 0.x 版本线。
- **CI**：`build-windows` 与 `build-uos20` 在推送 `v*` 标签时把打包产物发布到 GitHub Releases；
  `main`/PR 仍只上传 Actions artifacts。

> 0.7.6 之前的历史变更记录不随本仓库分发，见维护者的私有归档。
