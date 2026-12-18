# 08: `commands/snip.rs` `run()` 分层

**What to build:** 把 `run()`（约 366 行，10 处 `#[cfg]` + 2 处 `unreachable!()`
嵌在 eframe 创建闭包与主流程里）拆成平台无关的编排函数 + 平台实现函数。

**Blocked by:** 01（`SnipApp` 构建面（`with_*` 系列）在 01 拆分中可能变化，先定型再动）。

**Status:** done（2026-11-18，实机全流程待验收）

## 步骤

1. 抽纯函数 `fn plan_outputs(cfg, output, save) -> (Vec<Output>, Action)`
   （现有 `:54-70` 一段，可单测）。
2. 抽 `fn build_app(ctx, screen, preset, ...)-> SnipApp`：把 eframe 创建闭包里的
   `SnipApp::from_screen` + `with_preset/with_history/...` 组装集中；
   `pending_move` 的 Windows/非 Windows 两个分支成为 `platform` 侧小函数
   （`#[cfg]` 收敛到函数级别而不是语句级别）。
3. `run()` 只留：装信号 → 前台记录 → 读配置/历史 → `start_capture_job` →
   `eframe::run_native`(build_app) → outcome 处理 → 历史写入。
4. 两处 `unreachable!()`（`:116`、`:212`）改为主流程上的显式平台函数，
   让非 Windows 编译期就没有这条路径，而不是运行期 panic。

## 验收

- [x] `run()` 99 行（含签名），只做编排；`#[cfg]` 只出现在 Wayland 布尔与平台小函数；
- [x] `grep -n "unreachable!" commands/snip.rs` 为空（改为 `CaptureInputs` +
  平台 `resolve_capture` / `overlay_geometry` / `start_capture`）；
- [x] `cargo test` 全绿（333 passed）；`cargo check --all-targets` 无新增警告；
- [ ] Windows 实机 F1 全流程 + `snip --area`/`--last`/`--delay` 各一轮。**待实机验收**；
- [ ] Ubuntu 端 `cargo check`（`CaptureInputs` 非 Windows 分支只在 Linux 编译）。
  **待 Ubuntu 端验证**。

## Comments

- 2026-11-18：`run()` 拆为 `resolve_outputs`（纯函数）、`build_viewport`、`build_overlay`
  （原 eframe 闭包主体，含抓屏等待与缩放校正）、`finish_outcome`（OCR/输出/失败聚合/历史），
  以及平台输入 `CaptureInputs` + `start_capture` / `overlay_geometry` / `capture_is_pending` /
  `resolve_capture` / `capture_origin`。原两处 `unreachable!()` 由平台函数签名消除。
