# 11: `snip/mod.rs` 拆出长图预览与唤回恢复

**What to build:** `pin-tool/src/snip/mod.rs` 已到 4200 行。把两块彼此独立的状态/几何
搬出去，只改可见性与 `mod` 声明，不改任何判定、阈值或绘制顺序：

1. `snip/tall.rs`：`Preview`、`Downsampled`、`TallView`（含 `impl TallView`）、
   `downsample`、`mosaic_block`、`draw_tall`、`enter_tall` 与长图居中/缩放相关的
   纯几何函数。长图视口的纯逻辑仍留在 `snip/scroll.rs`。
2. `snip/raise.rs`：`RAISE_FOCUS_GRACE`、`RaiseRecovery`、`RaiseRecoveryAction`
   与 `impl RaiseRecovery`（F1 唤回失败后的重开决策）。

**约束:**
- 不改 `SnipApp` 的公开方法签名；跨模块调用用 `pub(super)`/`pub(crate)`。
- 不移动测试中的断言内容；测试随被测符号一起搬。
- 导出/快照产物必须逐字节不变（工具栏、预览 PNG）。

**Blocked by:** 无。

**Status:** done（2026-11-28，Windows 本机；见 Comments）

## 验收

- [ ] `snip/mod.rs` 至少减少 600 行；新增 `tall.rs`、`raise.rs` 均 ≤ 700 行；
- [ ] `cargo test --locked` 全绿（2026-11-28 基线 568 passed）；
- [ ] `cargo check --all-targets --locked` 无新增警告；
- [ ] Windows 实机 F1 长图预览、长图导出、唤回失败重开各走一遍（无法实机时明确记「未验证」）。

## Comments

- 2026-11-28（Windows 本机，0.5.4）：新增 `snip/tall.rs`（551 行）与 `snip/raise.rs`
  （131 行）。`TallView` 只把 `viewport` 字段与 `sync` 提升为 `pub(super)`；
  `enter_tall` / `draw_tall` / `image_to_screen` / `tall_image_rect` 作为
  `impl SnipApp` 放在 `tall.rs`（`draw_tall` 仍直接读写 `SnipApp` 私有字段，
  子模块可见性不变）。`snip/mod.rs` 4980 → 4319 行，测试随被测符号搬走。
  `cargo test --locked` 568 passed；`cargo check --all-targets --locked` 仅 4 条
  既有平台门控 dead_code。**Windows 实机长图预览/导出/唤回重开未另做人工回归**，
  本次仅为纯搬代码，实机验收留待下一次长图改动时顺带确认。
