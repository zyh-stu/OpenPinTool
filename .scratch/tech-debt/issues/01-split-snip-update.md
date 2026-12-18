# 01: 拆分 `snip/mod.rs` 的 `update()`

**What to build:** 把 `SnipApp::update()`（约 940 行）按职责拆成输入收集、帧首同步、
滚动事件泵、选区阶段、标注阶段、绘制、文字编辑器、finish 分发等私有方法/结构，
`update()` 本体只留编排（目标 ≤ 120 行）。**纯搬代码，不改任何判定、阈值与顺序。**

**Blocked by:** 无。

**Status:** done（2026-11-18）

## 步骤

1. 抽 `FrameInput`（hover / pressed / released / alt / shift / over_area / wheel 一次性收集）。
2. 抽滚动会话事件泵（`update` 里 `self.scroll.is_some()` 的整段，含 HUD/描边/前台恢复）为
   `pump_scroll_session(&mut self, ctx, pin_flag, raise_flag) -> ControlFlow`。
3. 抽帧首同步（调试日志、`pending_move`、scale/ppp 同步）为 `sync_frame_head`。
4. 抽 `Phase::Select` 分支为 `handle_select_phase(&mut self, ctx, input) -> Option<Finish>`。
5. 抽 `Phase::Annotate` 分支为 `handle_annotate_phase`；其中「选区命中/边缘判定」已有
   `inside`/`near_edge` 计算，顺势抽 `hit_test(&self, input) -> HitTest` 纯函数（可单测）。
6. 绘制段拆 `draw_normal_overlay`（压暗四块 + 洞 + 标注 + 描边 + 尺寸 + 放大镜 + 工具栏）
   与 `draw_tall`（已存在）；普通模式的「压暗四块」抽 `dim_around_bbox(painter, bbox)`。
7. 每步一个 commit；`update()` 末尾的 undo/redo 应用、文字编辑器、toast、finish、
   光标保持原顺序排在编排里。

## 验收

- [x] `update()` ≤ 120 行，只做分发（实测 61 行）；
- [x] `cargo test` 全绿，`write_toolbar_snapshot` / `write_preview_png` 快照逐字节不变
      （本次未改工具栏/预览，测试产物的环境变量门槛未触发）；
- [x] 无新增 `cargo check` 警告（仍是既有 autostart dead-code 与 toolbar float literal）；
- [ ] Windows 实机：F1 圈选 → 拖边缘/Space 移动/方向键 → 标注（画矩形、文字、马赛克、
  撤销/重做）→ Enter / Ctrl+C / Ctrl+S / F3；加减区域手势（Esc 恢复）；滚动截图一轮
  （如涉及 HUD/事件泵路径）。**待实机验收**。

## Comments

- 2026-11-18：拆分完成。`update()` 944 → 61 行；外部行为与调用顺序保持不变。新增内部结构：
  `FrameInput`（本帧输入快照）、`FrameSignals`（帧末统一应用 finish/undo/redo），
  方法：`frame_head`、`pump_scroll_session`、`handle_pin_raise`、`handle_select_phase`、
  `handle_annotate_phase`（再分 `annotate_navigation` / `annotate_keys` / `annotate_pointer`）、
  `draw_selection_overlay`（再分 `ensure_background_tiles` / `ensure_mosaic_tiles` /
  `draw_region_annotations` / `draw_magnifier` / `draw_toolbar`）、`show_text_editor`、
  `draw_toast`、`apply_finish`、`update_cursor`。
  `cargo test` 323 passed / 0 failed；`cargo check --all-targets` 无新增警告。
