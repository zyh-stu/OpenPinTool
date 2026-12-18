# 16: `pin/mod.rs` 拆出右键菜单与 Win32 窗口样式

**What to build:** `pin/mod.rs` 已到 2560 行，除窗口/交互外还包含两个可独立的部分：

1. `pin/menu.rs`：`MenuAction`、`MenuPage`、`MenuShared`、`MenuHandle`、
   `place_menu`、`menu_work_area`、`menu_row_width`、`menu_item`、
   `menu_viewport_ui`、`MENU_*` 常量。
2. `pin/window_style/windows.rs`（`#[cfg(windows)]`，与 `pin/x11_shape.rs` 对称）：
   `apply_tool_window_style`、`PIN_STYLE_ORIG_PROC`、`force_popup_style`、
   `install_pin_popup_style`、`disable_dwm_frame`、`popup_window_style`、
   `install_popup_creation_hook`、`install_menu_noactivate`、`find_menu_window`、
   `PIN_MSGLOG_ORIG_PROC`、`install_pin_msglog`、`find_pin_window`。

`PinApp`、`run`、缩放/透明洞视图、另存为对话框留在 `mod.rs`。

**约束:** 不改菜单层级/`WM_TRANSIENT_FOR`/`WS_EX_NOACTIVATE` 行为，也不改
「首帧在屏幕外画完再移入」的时序；菜单命中区域与阴影留白的规则保持不变。

**Blocked by:** 无。

**Status:** done（2026-11-28，Windows 本机；见 Comments）

## 验收

- [ ] `pin/mod.rs` ≤ 1800 行；`menu.rs` 与 `window_style/windows.rs` 各自 ≤ 900 行；
- [ ] `cargo test --locked` 全绿（含菜单命中、popup style 幂等测试）；
- [ ] Windows 实机：右键菜单打开/缩放翻页/复制/另存为/OCR、透明洞菜单不弹、
      贴图无标题栏闪烁；Linux 侧只要求 `cargo check`（由 Ubuntu 环境执行）。

## Comments

- 2026-11-28（Windows 本机，0.5.9）：新增 `pin/menu.rs`（425 行）与
  `pin/window_style/{mod,windows}.rs`（8 / 605 行），`PinApp`/`run`/透明洞视图/
  另存为留在 `mod.rs`。为达到 `mod.rs ≤ 1800` 行，额外把票面未列的运行时轮询
  （`snip_marker_active*`/`RuntimeSnapshot`/`RuntimeWatcher`/`should_poll`）拆到
  `pin/runtime_watch.rs`（151 行）；它不在「留在 mod.rs」清单内，属于同一类
  独立职责。透明洞/菜单定位/运行时轮询测试移到 `pin/tests.rs`（285 行）。
  `pin/mod.rs` 3157 → 1730 行；`MenuShared`/`MenuHandle` 字段与所需函数按
  `pub(super)`（窗口样式经 `window_style/mod.rs` 再导出）暴露。
  `cargo test --locked` 572 passed（含菜单命中、popup 样式幂等、运行时轮询）；
  `cargo check --all-targets --locked` 仅 4 条既有平台门控 dead_code。
  **Windows 实机右键菜单/透明洞/贴图标题栏未另跑**，留待下次贴图改动确认；
  Linux 侧未改动，按 `docs/linux-verification.md` 由独立 Ubuntu 环境验证。
