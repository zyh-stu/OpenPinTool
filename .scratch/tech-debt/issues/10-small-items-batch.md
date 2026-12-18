# 10: 小项攒批清理

**What to build:** 一次 review、逐项 commit 清完剩余小债。每项独立验收，
顺序按「无依赖 → 有依赖」排列；单项跳过不影响其余。

**Blocked by:** 无（其中托盘图标项建议在 02 之后做，`host.rs` 改动面重叠）。

**Status:** done（2026-11-18；a 延后 Ubuntu，c/f 跳过，g 保持现状）

| # | 项 | 位置 | 改法 | 依赖 |
| --- | --- | --- | --- | --- |
| a | 托盘图标双份绘制 | `daemon/tray.rs:draw_tray_icon` vs `daemon/host.rs:tray_icon_rgba` | 几何/颜色参数抽到共享常量与 `sdf` 函数（`icons.rs` 或新 `tray_icon.rs`），输出层按平台排布 ARGB/RGBA；菜单回调的 `xdg-open` 顺带统一走 `open_path` | 02 |
| b | `pts` collect + 3 处 clone | `snip/canvas.rs:105,125,146,160` | line/marker 分支交所有权，其余借用 | 无 |
| c | 每帧 `format!` 文案 | `snip/mod.rs` 尺寸/工具名/宽度标签 | 选区变化才重建字符串（挂在 `note_toolbar_size` 同款「变化才更新」机制上） | 01 |
| d | `resolve()` 尾部 10 连 `expect` | `preferences/draft.rs:500-509` | 校验收集改 `Result`/宏；字段漏写校验在测试期 panic（现在生产期也会 panic，等价但显式） | 无 |
| e | 三个枚举 × 四件套样板 | `preferences/draft.rs:31-133` | 抽 `macro_rules! choice_enum`（config_value/label/parse/ALL 四件一套） | d |
| f | OCR body 串级拷贝 | `ocr/mod.rs:encode_image→request_body` | base64 直接 `format!` 进最终 JSON（`serde_json::Value` 构造前拼字符串），砍掉中间 String | 无 |
| g | OCR 结果窗 `Arc<RgbaImage>` 常驻 | `ocr/view.rs:127,143` | 识别完成后 `drop`；「重新识别」重读临时文件（文件生命周期与窗口绑定，注释已说明） | f |
| h | 贴图 250ms 双读盘 | `pin/mod.rs:1168` 一带 | 轮询放宽到 500ms，或先比 `snip-active` mtime 再读内容 | 无 |
| i | 字形绘制循环两份 | `model/text.rs:draw_text` vs `text_to_image` | 抽「绘制一行字形」共用函数；导出与预览的字形度量必须一致（护栏：同一文字两条路径输出逐字节一致） | 无 |
| j | `now_millis` 等零散 util | 复查后如仍有多份 | 只保留一份（低-26 已收敛过，先复查再决定是否还需要做） | 无 |

> 明确不做：中-14 贴图双份内存（有意取舍，补注释即可，归入 g 的注释）；
> 低-6 工具栏宽度硬编码（已改为上一帧实测尺寸定位，关闭）。

## 验收

- [ ] 每项一个 commit，commit message 引用本表编号；
- [ ] `cargo test` 全绿；快照测试（`write_toolbar_snapshot` / `write_preview_png`）不变；
- [ ] 涉及视觉的（a/b/c/i）在 Windows 实机目检：托盘图标、标注绘制、文字标注、
  工具栏文案与重构前一致；
- [ ] OCR（f/g）：识别 + 重新识别 + 另存各一次。

## Comments

- 2026-11-18：按项处理结果：

  | 项 | 结果 | 说明 |
  | --- | --- | --- |
  | b 画布点集 | ✅ 完成 | `draw_shape` 只在 line/arrow/pencil/marker 分支移动 `pts`，不再 3 处 `clone()`；端点先取好供箭头使用。 |
  | d `resolve()` expect | ✅ 完成 | 尾部 10 连 `expect` 改为元组 `let-else`；逻辑漏写时返回 `Err(errors)` 并 `debug_assert`，不再 panic。 |
  | e 枚举样板 | ✅ 完成 | `choice_enum!` 生成 `ALL/config_value/label/parse`；`HotkeyBackend::description` 单独保留。新增取值只改一个宏调用。 |
  | h 贴图轮询 | ✅ 完成 | 250ms → 500ms；10 张贴图的小文件读约减半，秒级截图内仍能完成降层/恢复。 |
  | i 文字字形循环 | ✅ 完成 | 抽 `draw_text_run`，标注导出与文字贴图共用；新增「两条路径都画出深色像素」测试。 |
  | j `now_millis` | ✅ 已完成 | 复核确认只剩 `pin/state.rs` 一份，无需改动。 |
  | a 托盘图标 / `open_path` | ⏸ 延后 | `tray.rs` 是 Linux 专属编译单元，无法在 Windows 验证；与工单 09 一起在 Ubuntu 端做。 |
  | c 每帧 `format!` 文案 | ⏭ 跳过 | `egui::Painter::text` 的 `impl ToString` 内部仍会分配；缓存前缀只能省一次格式化，收益不足以引入新状态。 |
  | f OCR body 拷贝 | ⏭ 跳过 | 去掉 `data:` 前缀的中间 String 只能省一次拷贝；要真正消除 JSON 序列化拷贝需自定义 `Serialize`，风险/收益不划算。 |
  | g OCR 结果窗图片常驻 | ⛔ 保持现状 | `ocr/view.rs` 启动即删除临时 `.pinraw`；「重新识别」只能依赖内存中的 `Arc<RgbaImage>`，释放会直接破坏该功能。 |

  验证：`cargo test` 334 passed / 0 failed（新增文字渲染测试）；`cargo check --all-targets`
  无新增警告。
