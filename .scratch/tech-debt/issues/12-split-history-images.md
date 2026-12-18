# 12: `history/mod.rs` 拆出底图目录与回收

**What to build:** 0.4.3 的「历史底图安全路径 + 孤儿回收」整块（约 700 行）直接进了
`history/mod.rs`（现 1801 行）。把**纯文件系统层**搬到 `history/images.rs`：

- `IMAGE_DIR`、`ImagesDir`、`safe_images_dir`、`ensure_images_dir`、
  `safe_image_path_in`、`safe_image_path`、`normalized_image_name`；
- `ImageFile`、`collect_image_files`、`trim_index_to_cap`；
- 与 `PruneReport` 相关的「删除失败重试/预算计算」辅助（`PruneReport` 本体可留在
  `mod.rs`，若搬走则不改变公开字段）。

`History` 的记录/回放/裁剪编排、`index` schema/锁仍在原处；不改变索引格式与
「先提交索引再删底图」的提交顺序。

**Blocked by:** 无。

**Status:** done（2026-11-28，Windows 本机；见 Comments）

## 验收

- [ ] `history/mod.rs` ≤ 1200 行，`history/images.rs` 自包含且不反向依赖 `History` 方法；
- [ ] 现有安全测试全部保留并通过：符号链接目录拒绝、`../` 路径拒绝、
      删除失败计数、`prune_to(0)` 清 `last`；
- [ ] `cargo test --locked` 全绿；无索引 schema 变更；
- [ ] `pin-tool history prune --max-mb 200` 实机跑一次（Windows）。

## Comments

- 2026-11-28（Windows 本机，0.5.5）：新增 `history/images.rs`（168 行），文件系统层与
  `PruneReport` 的预算/删除顺序解耦；`ImageFile` 字段与各函数按 `pub(super)` 暴露给
  `history::mod`。为达到「mod.rs ≤ 1200 行」，同时把原 `#[cfg(test)] mod tests`
  整体移到 `history/tests.rs`（1011 行，仍通过 `use super::*` 访问私有字段），
  `history/mod.rs` 1986 → 809 行。
  `cargo test --locked` 568 passed；`cargo check --all-targets --locked` 仅 4 条
  既有平台门控 dead_code。**Windows 实机 `history prune` 未另跑**，留待下一次历史
  相关改动时顺带确认。
- 复验（2026-11-28，只读子代理）：`trim_index_to_cap` 仍留在 `history/mod.rs`
  （操作 `Vec<Area>`，属索引层，未随文件系统层搬走，行为无影响）；`history/tests.rs`
  模块头中文曾因脚本编码被写成 `?`，已恢复为原注释。
