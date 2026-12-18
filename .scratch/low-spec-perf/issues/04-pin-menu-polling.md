# 04: 贴图右键菜单去掉 50/100ms 轮询重绘

**What to build:**
用通道/状态变化唤醒替代 `pin/mod.rs::poll_menu` 每 50ms 重绘主贴图窗口与
`pin/menu.rs` 的 100ms 轮询；菜单动作、Esc、失焦关闭、页面切换保持即时。

**背景：**
菜单打开期间主贴图窗口以 20fps 重绘整窗图片与阴影，菜单自身约 10fps 重绘；
低配软件渲染与大贴图上属于无效消耗。

**涉及位置：** `pin/mod.rs::poll_menu` / `open_menu` / `close_menu`、
`pin/menu.rs::menu_viewport_ui`、`MenuShared`。

**Blocked by:** 无（若需要跨 viewport 通知，先复用 egui 的 `request_repaint` 机制）。

**Status:** open（待排期）

## 约束与验收

- 菜单首次显示前的隐藏/测量/缩放/置顶流程保持；X11 菜单置顶重试不能退化；
- 菜单失焦关闭兜底（两帧确认）与 `restore_window_level` 不漏路径；
- Windows `noactivate` 钩子与菜单不出现在任务栏行为不变；
- `cargo test` 两套 feature 通过；UOS 20（无合成器）菜单显示/点击/关闭目检。
- 三端验收：
  - Windows 11：右键菜单、缩放页、点击贴图外关闭、Shift+Esc/双击；
  - Ubuntu：Wayland + XWayland 两种贴图后端的菜单层级与关闭；
  - UOS 20：X11 无合成器下菜单不闪、不消失、不残留降层。
