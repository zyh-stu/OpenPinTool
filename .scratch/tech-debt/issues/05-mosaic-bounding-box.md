# 05: mosaic 预览纹理只按标注包围盒生成

**What to build:** 普通模式进入标注时，马赛克纹理（`pixelated` + `build_tiles`）只对
**马赛克标注的联合包围盒**（向外扩 `3 × width`，与画笔半径一致）生成，不再整张底图计算。

> 范围说明：审查高-4 的「撤销后立即释放」部分已修（`needs_mosaic()` 为 false 时清空）；
本票只做包围盒化。导出路径（`model/mod.rs` `render_region`）不动——导出仍按整图
马赛克源裁剪，保证像素一致；只有**预览纹理**变。

**Blocked by:** 无（但建议在 01 之后做，避免 `update()` 拆分与本票互相踩）。

**Status:** done（2026-11-18，实机目检待验收）

## 步骤

1. `snip/mod.rs`：新增 `fn mosaic_region(&self) -> Option<RectI>`——对所有
   `Tool::Mosaic` 标注（含 draft）的 `bounds()` 求联合，向外扩 `3 × shape.width`，
   与画布边界夹取；无马赛克标注时返回 `None`（`needs_mosaic` 判定并入此处或保持外部）。
2. `canvas.rs`：`build_tiles` 增加可选 `region` 参数（或新增 `build_tiles_region`），
   只上传 region 子图；`mosaic_origin` 传 region 左上角（普通模式目前恒 `(0,0)`，
   长图分支已有非零 origin 的先例，照抄语义）。
3. `draw_shape` 的 mosaic 分支读取 `mosaic_tiles` + `mosaic_origin` 已支持偏移，
   确认 `mosaic_origin` 换算（`canvas.rs:186-194` 附近）对 region 生效即可。
4. 标注变化（新增/移动/撤销/擦除/重选/回放换底图）时失效重建：
   在这些入口清 `mosaic_tiles`（`apply_region_shape` / `replace_base` / 撤销重做应用处）。
   重建只在下一帧需要时发生（现有 `needs_mosaic` 懒加载机制照用）。
5. 单测：构造带两个马赛克标注的夹具，断言 tile 网格覆盖 region 且不超过 region 外扩边界；
  导出结果与改动前逐字节一致（护栏测试）。

## 验收

- [x] 马赛克纹理只覆盖标注包围盒：`mosaic_region()` 取所有马赛克标注（含草稿）的联合
  包围盒，按画笔半径 `3 × 线宽` 外扩并夹到画布；`ensure_mosaic_tiles` 按 32px 余量
  缓存，区域变化才重建；
- [x] 单测：`mosaic_region` 联合/扩展/夹取、非马赛克标注不参与、缓存包含判定；
- [x] 导出路径未改（`model/mod.rs` 仍按整图/选区马赛克源裁剪），现有逐字节导出测试通过；
- [ ] 拖动/撤销/擦除/重选后预览不残留旧纹理、不缺块；
- [ ] Windows 实机：4K 屏画一处马赛克，进入标注与拖动时的卡顿对比有可感改善
  （主观确认即可）。**待实机验收**。

## Comments

- 2026-11-18：`mosaic_region_key` 记录当前纹理覆盖区域；`draw_region_annotations`
  把该区域原点作为 `mosaic_origin` 传给 `draw_shape`（普通模式此前恒 `(0,0)`）。
  缓存按 32px 余量外扩，慢速拖动不会每帧裁剪/像素化/上传。
  `cargo test` 325 passed / 0 failed。
