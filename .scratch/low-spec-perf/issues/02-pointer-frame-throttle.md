# 02: 软件渲染环境下合并高频率指针事件重绘

**What to build:**
在截图覆盖层拖动选区/标注时，对高频指针移动做帧合并（如 30fps 预算），丢弃
中间重复的瞬时光标位置但保证按下/松开、最后一次移动、滚轮、键盘事件不丢。

**背景：**
eframe/egui 每个指针事件触发一帧整窗绘制；125–1000Hz 鼠标在 llvmpipe / swrast
下会排队重绘。UOS 与 Windows 无 GPU 云桌面都可能受影响。

**涉及位置：** `snip/mod.rs` 的输入处理/`update`、`draw_selection_overlay` 与
`FrameInput` 收集；必要时在 egui 事件入口合并。

**Blocked by:** 无。

**Status:** open（待排期）

## 约束与验收

- 不能改变最终选区/标注几何，不能丢掉松手事件；键盘、滚轮、`Alt` 放大镜、
  文本编辑器输入不降频。
- 在 UOS 20（X11 + llvmpipe）记录拖动时帧数与 CPU 占用，给出优化前后对比。
- `cargo test` 两套 feature 通过。
- 三端验收：
  - Windows 11：高 DPI 100%/150% 下拖动/缩放、wgpu 不透明后端正常；
  - Ubuntu：Wayland 与 XWayland 下拖动、工具栏点击、F1 唤回正常；
  - UOS 20：选区拖动/画标注不卡顿、不丢终点。
