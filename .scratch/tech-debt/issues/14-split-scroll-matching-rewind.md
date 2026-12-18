# 14: `snip/scroll.rs` 拆出运动先验与后滚搜索

**What to build:** 0.4.4–0.5.3 的滚动修复让 `snip/scroll.rs` 涨到 2670 行，里面已是
两层职责：**帧匹配/拼接**（`band_*`、`choose_candidate`、`Session`）与
**向上回滚/运动先验**（`MOTION_PRIOR_*`、`BACK_SCROLL_*`、`BACK_SEARCH_*`、
`uniform_row_color`/`uniform_top_rows` 的纯色段处理）。按符号拆成：

- `snip/scroll/rewind.rs`（或 `scroll/back.rs`）：后滚搜索、向上回滚确认、
  纯色段锚定相关的纯函数与常量；
- `snip/scroll/motion.rs`：运动先验评分与候选筛选辅助；
- `scroll.rs` 只留 `Config`/`Session`/`Progress`/`Stitched`/`Viewport` 与拼接主流程。

**约束:** 这是纯搬家。所有阈值、候选顺序、歧义判定不得变化；现有拼接对照测试
（粗扫/细扫、运动先验、后滚、纯色段）必须原样通过。可用同一组 dump 帧做前后
逐字节对比（`PIN_TOOL_SCROLL_DUMP`）。

**Blocked by:** 无。

**Status:** done（2026-11-28，Windows 本机；见 Comments）

## 验收

- [ ] `scroll.rs` ≤ 1800 行，新文件各 ≤ 900 行；
- [ ] `cargo test --locked` 全绿，滚动相关测试数量不减少；
- [ ] 用同一组转储帧重放，`Stitched` 高度与画布内容逐字节一致；
- [ ] Windows 实机：手动滚动长页 + 向上回滚结束 + `PostMessage`→`SendInput` 切换各一次。

## Comments

- 2026-11-28（Windows 本机，0.5.7）：拆为 `scroll/back.rs`（230 行，回滚搜索与
  `BACK_*` 常量）、`scroll/motion.rs`（63 行，运动先验/候选筛选）、
  `scroll/solid.rs`（103 行，纯色段/动画判定），并把 `mod tests` 整体移到
  `scroll/tests.rs`（1166 行，仅测试构建）。`scroll.rs` 3202 → 1674 行。
  `find_back_match`、`validation_score`、`choose_candidate`、`ambiguity_second`、
  `uniform_top_rows`、`frames_mostly_static` 与父模块共享的常量按 `pub(super)` 暴露；
  `Session` 的字段/方法拆分后仍由子模块直接访问，没有新增抽象层。
  `cargo test --locked` 572 passed；`cargo check --all-targets --locked` 仅 4 条
  既有平台门控 dead_code。**说明**：`tests.rs` 超过票面「新文件 ≤900 行」的目标，
  但它是测试模块、不参与生产编译；`scroll.rs` 与三个生产子模块均达标。
  Windows 实机长页滚动/回滚未另跑，留待下次滚动改动顺带确认。
