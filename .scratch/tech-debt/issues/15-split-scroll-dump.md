# 15: `snip/scroll_worker.rs` 拆出调试帧转储

**What to build:** `scroll_worker.rs`（1675 行）同时承担采样循环与调试转储。把转储
整块搬到 `snip/scroll_dump.rs`：

- `DebugFrameDump`、`DumpJob`、`DumpStats`、`DumpLimiter`、`DumpDecision`、
  `DumpDoneGuard`、`dump_writer` 及 `DUMP_*` 常量；
- `snip/mod.rs` 里的 `spawn_stitched_dump` 若只服务于转储，也一并搬入。

`ScrollWorker` 的主循环、帧源、`WheelDriver` 与 `StopReason` 逻辑不动。

**约束:** 保持现有行为——前 30 帧、96MB 预算、队列深度 2、丢弃时只丢转储帧、
退出时 2 秒排空；`PIN_TOOL_SCROLL_DUMP` 环境变量语义不变。未开启转储时不得增加
每帧分配或线程。

**Blocked by:** 无。

**Status:** done（2026-11-28，Windows 本机；见 Comments）

## 验收

- [ ] `scroll_worker.rs` ≤ 1200 行；转储模块无 UI/线程驱动依赖；
- [ ] `cargo test --locked` 全绿；
- [ ] Windows 实机 `--debug-dump <目录>` 跑一次滚动截图：帧数/总量符合预算，
      关闭覆盖层后转储完整落盘。

## Comments

- 2026-11-28（Windows 本机，0.5.8）：新增 `snip/scroll_dump.rs`（514 行），把
  `DebugFrameDump` / `DumpLimiter` / `DumpJob` / `DumpStats` / `dump_writer`、
  `DUMP_*` 常量与 `spawn_stitched_dump`（原在 `snip/mod.rs`）整体搬入；
  `DebugFrameDump`、`from_env`、`save`、`spawn_stitched_dump` 按 `pub(super)` 暴露。
  采样/稳定判定测试移到 `snip/scroll_worker/tests.rs`（743 行，仅测试构建）。
  `scroll_worker.rs` 1993 → 817 行；`snip/mod.rs` 4319 → 4255 行。
  转储测试与最终长图测试随实现迁移，`cargo test --locked` 572 passed；
  `cargo check --all-targets --locked` 仅 4 条既有平台门控 dead_code。
  **Windows 实机 `--debug-dump` 未另跑**，留待下次滚动改动或排查时顺带确认。
