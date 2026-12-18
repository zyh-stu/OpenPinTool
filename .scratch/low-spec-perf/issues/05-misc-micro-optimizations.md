# 05: 小项性能优化攒批（评估后逐项取舍）

**What to build:**
按收益/风险逐项评估并落地以下小优化（每项独立 commit，另附前后测量；不建议的
写入 Comments 说明并关闭）：

1. **全屏纹理上传快速路径**：`canvas.rs::build_tiles` 的
   `ColorImage::from_rgba_unmultiplied` 对全不透明截图增加快速路径，减少
   1080p/4K 逐像素 alpha 处理；
2. **贴图阴影缓存**：`pin/mod.rs::paint` 的 6 层圆角阴影在合成器环境按窗口尺寸
   缓存或减少层数（无合成器已走 2pt 不透明细边，不受影响）；
3. **马赛克笔刷缓冲区复用**：`canvas.rs::draw_shape` 的 `samples: Vec<Pos2>` 在
   长笔迹拖动时复用内存或直接逐段绘制；
4. **CJK 字体共享缓存（可选）**：`font.rs` 18MB TTC 每进程读取；评估是否值得
   用共享 mmap/父进程继承，若收益小则不做；
5. **轮询线程**：复核 daemon 1s 配置轮询、贴图 500ms runtime watcher 是否需要
   调整；若实测 CPU 可忽略则记录「无需改动」。

**Blocked by:** 无。

**Status:** open（待排期）

## 约束与验收

- 不改变导出/显示像素（除明确说明且经三端确认的视觉等价优化）；
- 每项都要有前后测量或说明为何不做；
- `cargo test` 两套 feature 通过；
- 三端验收：
  - Windows 11：glow 与 wgpu 回退路径、透明/不透明贴图边框与阴影；
  - Ubuntu：Wayland + XWayland 透明度、字体中文显示、长笔迹标注；
  - UOS 20：llvmpipe 下 F1 首帧、贴图启动、中文界面与标注无回归。
