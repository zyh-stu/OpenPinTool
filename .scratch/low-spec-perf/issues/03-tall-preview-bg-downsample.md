# 03: 长图预览降采样移到后台线程

**What to build:**
`tall.rs::ensure_previews` 首次进入长图预览时的整图 `downsample`（Triangle）
及像素化准备改到后台线程，完成后请求重绘；缓存失效/换图/关闭时安全丢弃旧结果。

**背景：**
4K×2 万像素长图在主线程同步重采样会卡住 UI；`Downsampled` 缓存已避免重复
重采样，但首次进入和倍率变化仍会冻结界面。

**涉及位置：** `snip/tall.rs::ensure_previews` / `downsample` / `mosaic_block`。

**Blocked by:** 无。

**Status:** open（待排期）

## 约束与验收

- 保持马赛克块锚点与预览/导出一致（`align_mosaic_region` 语义不变）；
- 切图、回放历史、退出时取消/忽略陈旧结果，不泄露大缓冲区；
- 1:1 时不影响现有行为（`tex_scale >= 1.0` 不缓存）；
- `cargo test` 两套 feature 通过，现有 tall 测试与缓存断言保持有效。
- 三端验收：
  - Windows 11：长图预览、马赛克、回放与退出；内存峰值记录；
  - Ubuntu：Wayland/XWayland 下 F1 → 长图（若功能入口可用）/ 历史回放无崩溃；
  - UOS 20：大长图首次预览 UI 不冻结，完成后显示正确。
