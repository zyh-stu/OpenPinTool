# 技术债清理（分批重构）

Status: partly-done（Linux 侧工单 09 已完成 2026-11-19；D11 托盘图标去重仍待 Windows 环境；
批次 F（结构拆分，工单 11–16）于 2026-11-28 登记，工单 11–16 已全部完成）

> 来源：历史审查快照（私有归档）、2026-11-18 对 0.2.1（`b3ba5f2` 前后）代码的逐项复核。
> 本 spec 只收**仍在代码里**的债，已修复项以审查报告的「修复记录」为准，不重复列出。

## 0. 现状（0.3.3，2026-11-18）

- **已完成**：D1 `update()` 拆分、D2 键码映射统一、D3 管道协议统一、D4 mosaic 包围盒、
  D5 首选项校验去重、D6 `band_scores` 粗扫+细扫、D7 历史 stat 缓存、D8 `snip` 命令拆分；
  D13 中 Windows/共享部分（画布点集、`resolve()` 兜底、枚举宏、贴图轮询、
  文字渲染共用、`now_millis` 收敛）。
- **已完成（2026-11-19，Ubuntu 26 实机，工单 09）**：D9 Unix PID 归属校验
  （`platform::owns_pid`）、D10 IPC 并发 accept、D13 的 Linux 项（portal token
  单字段更新、硬编码 `gnome-control-center` 的桌面分派）；工单 10a 延后的
  `tray.rs` 裸 `xdg-open` 一并改为 `open_path`。
- **剩余**：D11 托盘图标去重（另一份在 `host.rs` 的 `#[cfg(windows)]` 单元，
  Ubuntu 端没有 Windows 工具链无法验证，留待 Windows 环境）。
- **D3 已改道（2026-11-26，0.4.3）**：`win_pipe` 行协议随命名管道一起删除，两处
  Windows 通道改为本地命名事件；本 spec 与工单 03 的管道结论只作历史保留。
  事件层的 `wide` / `CreateEventW` 包装重复由工单 13 处理。
- 下面第 1 节的 D1–D8 行是复核时的历史现状，保留用于追溯，**不代表现在仍未做**；
  当前开放项以本节为准。

## 1. 现状复核（2026-11-18）

以符号定位（行号会漂移，以函数/结构名为准）：

| # | 位置 | 现状 |
| --- | --- | --- |
| D1 | `snip/mod.rs` `update()` | 约 940 行（3199 行文件中），一个函数覆盖：调试日志、`pending_move`、scale 同步、滚动事件泵、焦点拉回、`Phase::Select` 分支、`Phase::Annotate` 分支（区域手势/标注拖动/草笔）、普通+长图两套绘制、撤销/重做应用、文字编辑器、toast、finish 分发、光标 |
| D2 | `daemon/host.rs` `to_native` vs `daemon/hotkeys/x11.rs` `to_native`/`code` | 同一 `global_hotkey` 类型的两份键码映射，约 110 行重复；x11 副本有唯一性单测，Windows 副本没有 |
| D3 | `snip_control.rs` `read_with_timeout` vs `daemon/ipc_windows.rs` `read_with_timeout` | PeekNamedPipe 轮询 + 2s 截止 + 10ms sleep 逐行重复；两处 `MAX_REQUEST` 不同（32 / 64） |
| D4 | `snip/mod.rs` `needs_mosaic` 路径 | mosaic 纹理仍按**整张底图** `pixelated` + `build_tiles`（4K 约 800 万像素）；审查高-4 只修了「撤销后立即释放」，包围盒未做 |
| D5 | `preferences/window.rs` `update` + `action_bar` | 每帧 `draft.errors()` 至少 2 次（`:868` 一次，`can_save()`（`draft.rs:438`）内部再一次），打字期间每键一帧 |
| D6 | `snip/scroll.rs` `band_scores` | 对每条候选带**全偏移暴力扫描**（`for q in 0..=max_q`），4 短带 + 最多 4 条 64px 长带，大选区单帧可达上亿次通道比较 |
| D7 | `history/mod.rs` `base_size` / `replay_entries` | 每次成功截图后 `base_size` read_dir + stat 全部底图；每次 F1 启动 `replay_entries` 对每条记录逐个 `is_file()`（上限 2000 条） |
| D8 | `commands/snip.rs` `run()` | 约 366 行；10 处 `#[cfg]` 与 2 处 `unreachable!()` 嵌在 eframe 创建闭包与主流程里 |
| D9 | `daemon/mod.rs` `raise_snip` / `pin_snip`（Unix） | 直接 `libc::kill(SNIP_PID)`，子进程退出与 waiter 清零之间有 PID 复用窗口，可能误杀无关进程 |
| D10 | `daemon/ipc.rs` | 单线程顺序 `accept`，读超时 2 秒：一个连上不发数据的客户端可阻塞后续 `trigger` 最多 2 秒 |
| D11 | `daemon/tray.rs` `draw_tray_icon` vs `host.rs` `tray_icon_rgba` | 托盘图标 SDF 绘制两份拷贝，仅通道顺序（ARGB/RGBA）不同 |
| D12 | `daemon/hotkeys/wayland` 同款 `select_kind` 之外的杂项 | 见批次 E 清单 |
| D13 | 小项集合 | `snip/canvas.rs` `pts` collect + 3 处 `clone()`；每帧 `format!` 文案；`preferences/draft.rs` `resolve()` 尾部 10 连 `expect`；三个枚举各复制 `config_value/label/parse/ALL` 四件套约 110 行；`ocr/mod.rs` PNG→base64→data URL→body 串级拷贝；`ocr/view.rs` `Arc<RgbaImage>` 常驻整个结果窗；贴图每 250ms 双读盘（`state.json` + `snip-active`）；`model/text.rs` 字形绘制循环两份；`preferences/window.rs` 「打开系统快捷键设置」硬编码 `gnome-control-center`；`capture/portal.rs` restore token 读改写整份 config 且吞错 |

## 2. 分批计划

原则：**每批独立可交付、独立验收**；批内每个工单一个 commit；纯重构不混行为变更。
每批完成后：`cargo test` 全绿 → 按下面第 4 节做平台验证 → CHANGELOG 记录 →
按 AGENTS.md 升版本号并走「打包 → 覆盖安装 → 启动验收」。

### 批次 A：结构拆分（纯机械，Windows 本机可完成）

| 工单 | 内容 |
| --- | --- |
| 01 | `update()` 拆分（D1） |
| 04 | 首选项每帧校验去重（D5） |
| 05 | mosaic 纹理只生成选区包围盒（D4，范围小但涉及 `canvas.rs` 的 `mosaic_origin` 语义，已归入 A 单独一张票） |

### 批次 B：跨平台重复消除（Windows 本机可完成）

| 工单 | 内容 |
| --- | --- |
| 02 | 键码映射统一到 `hotkey.rs`（D2） |
| 03 | 命名管道读行协议统一（D3） |

### 批次 C：需设计（先出小 spec 再动代码）

| 工单 | 内容 |
| --- | --- |
| 06 | `band_scores` 粗扫 + 细扫（D6） |
| 07 | 历史底图 stat 缓存（D7） |
| 08 | `commands/snip.rs` 分层（D8，依赖 01 定型 `SnipApp` 表面） |

### 批次 D：Linux 专项（必须在 Ubuntu 26 环境做，Windows 端只改共享纯逻辑）

| 工单 | 内容 |
| --- | --- |
| 09 | Unix PID 归属校验（D9）、IPC 并发 accept（D10）、portal token 单字段更新、KDE 快捷键设置入口（D13 相关项） |

### 批次 E：小项攒批（一次 review，逐项 commit）

| 工单 | 内容 |
| --- | --- |
| 10 | D11 + D13 其余各项；每项独立 commit，顺序按「无依赖 → 有依赖」 |

### 批次 F：大文件职责拆分（2026-11-28 登记，纯搬代码）

来源：2026-11-28 结构复核。0.4.x/0.5.x 的新职责继续堆进既有大文件，
下列工单只做「搬代码 + 调整可见性」，不改行为、不改阈值；每票独立 commit，
`cargo test` 保持 568 基线，涉及快照/导出的票要求产物逐字节不变。

| 工单 | 内容 |
| --- | --- |
| 11 | `snip/mod.rs` 拆出长图预览（`Preview`/`TallView`/`downsample`/`draw_tall`）与唤回恢复（`RaiseRecovery`） |
| 12 | `history/mod.rs` 拆出底图目录与 GC（`ImagesDir`/`collect_image_files`/`prune` 辅助） |
| 13 | 合并 `snip_control.rs` 与 `daemon/ipc_windows.rs` 的 Win32 事件助手到 `platform/win_event.rs` |
| 14 | `snip/scroll.rs` 拆出「运动先验 / 后滚搜索 / 纯色行」到 `scroll/rewind.rs`（或 `scroll_back.rs`） |
| 15 | `snip/scroll_worker.rs` 拆出调试帧转储（`DebugFrameDump`/`DumpLimiter`/`dump_writer`）到 `snip/scroll_dump.rs` |
| 16 | `pin/mod.rs` 拆出右键菜单与 Win32 窗口样式钩子（`Menu*`、`install_popup_creation_hook` 等） |

## 3. 明确不做 / 已接受

- **贴图进程双份驻留图像**（审查中-14）：OCR 与「重新识别」依赖内存副本，一图一进程的简化是有意取舍；只补模块注释，不改实现。
- **`map_egui_key` 的 80 行 match**：审查已复核为结构清晰、有测试覆盖，不为压缩行数引入间接层。
- **`ScrollWorker::drop` 的 detach 线程**：有注释说明，属有意取舍。
- **低-6 工具栏宽度**：`note_toolbar_size` 已改为上一帧实测尺寸定位，仅首帧用 fallback 常量；首帧偏移可见性属可接受代价，工单 10 里只做一次确认并关闭。
- **历史索引 schema 变更**（把底图大小写进索引）：D7 用「目录枚举 + 缓存」即可满足，不动 schema。

## 4. 验收与回归

每批通用门槛：

1. `cargo test` 全绿（以当前 CI 结果为准；新增测试只增不减）；
2. `cargo check --all-targets` 无**新增**警告（Linux 专属 dead-code 与 2 条
   `float_literal_fallback` 为既有噪音）；
3. 涉及抓屏 / 窗口 / 贴图行为的批次：Windows 实机走一遍
   F1 圈选 → 标注 → Enter / Ctrl+C / Ctrl+S / F3 贴图 / 右键菜单 / 滚动截图（如该批涉及）；
   Linux 涉及项（批次 D）在 Ubuntu 26 上以 Xvfb 或实机验证并记录到本 spec 的验证节；
4. 现有离屏快照测试是重构护栏：`write_toolbar_snapshot`、`write_preview_png` 的产物
   在重构前后必须逐字节一致（工具栏与图标视觉不变）；
5. 每批发布按 AGENTS.md：升版本号、更新 CHANGELOG、打包 → 覆盖 `D:\tools\pin-tool` →
   启动验收三件事一次做完；批次 D 完成后 Ubuntu 端同样走一遍。

## 5. 风险与守则

- **最大风险是工单 01**：`update()` 承载全部截图交互。守则：
  1. 只做「搬代码」，不改任何判定条件、阈值与顺序；
  2. 每抽出一个子函数就是一次独立 commit，`cargo test` 必须随时可回退；
  3. 先抽输入收集（`FrameInput`）与滚动事件泵这类「叶子」，最后才动 `Phase` 分支；
  4. 抽完后 `update()` 目标 ≤ 120 行编排。
- **工单 05** 要动 `canvas.rs` 的 `mosaic_origin` 语义：长图分支已支持非零 origin，
  普通模式照抄该机制即可；导出路径（`model/mod.rs`）不动，只有预览纹理变。
- **工单 06** 的歧义判定（best vs second、`ambiguity_ratio`）是滚动拼接的正确性核心：
  粗扫可以省算力，但次优候选也必须在细化窗口内保留，否则「重复条纹」页会误拼接；
  用 `scroll.rs` 现有的全部拼接单测 + 新增「粗扫不改变拒绝/接受结论」的对照测试锁行为。
- **批次 D** 改的是 Linux 专属编译单元：Windows 端只允许改共享纯逻辑，动cfg 代码前先在
  Ubuntu 端 `cargo check`，不要凭想象写 Unix 代码。
- 踩到新坑按 AGENTS.md：先「现象 → 根因 → 规则」进 `docs/pitfalls.md`，再改代码。

## 6. 验证记录

- **2026-11-18 · 工单 01（Windows 本机）**：`cargo test` 323 passed / 0 failed；
  `cargo check --all-targets` 无新增警告；`update()` 944 → 61 行。实机走查（F1 全流程、
  加减区域、滚动截图）待补，详见 `issues/01-split-snip-update.md`。
- **2026-11-18 · 工单 04（Windows 本机）**：首选项每帧只 `resolve()` 一次（`update` 预算、
  `action_bar` 复用）；`cargo test` 323 passed。UI 实机验收待补。
- **2026-11-18 · 工单 05（Windows 本机）**：马赛克纹理改为标注包围盒 + 32px 缓存余量；
  `cargo test` 325 passed（新增 2 个区域几何测试）。4K 实机目检待补。
- **2026-11-18 · 工单 02（Windows 本机）**：键码映射统一到 `hotkey::native`，两份实现删除；
  `cargo test` 331 passed（原 Linux 专属的映射测试在 Windows 也开始执行）。实机改键回归待补。
- **2026-11-18 · 工单 03（Windows 本机）**：新增 `win_pipe` 行协议，`snip_control` 与
  `daemon/ipc_windows` 的重复实现删除；`cargo test` 332 passed。实机 F1/F3/trigger 待补。
- **2026-11-18 · 工单 07（Windows 本机）**：回放条目改一次目录枚举（不做进程内缓存，
  保证外部删除立即可见）；底图大小缓存增量维护；`cargo test` 333 passed。
- **2026-11-18 · 工单 08（Windows 本机）**：`commands/snip.rs` 的 `run()` 366 → 99 行，
  `unreachable!()` 归零；`cargo test` 333 passed。实机 F1 全流程与 Ubuntu 编译待补。
- **2026-11-18 · 工单 06（Windows 本机）**：滚动拼接改为「部分行/列粗扫 + 候选邻域
  完整评分细扫」，歧义判定不变；新增全扫对照测试，`cargo test` 335 passed。
  **Windows 实机 Edge 长页验证通过（用户确认，2026-11-18）**。
- **2026-11-18 · 工单 10（Windows 本机）**：画布点集、校验兜底、枚举宏、贴图轮询、
  文字渲染完成；托盘/Linux 项延后到 Ubuntu 批次，OCR 内存项按设计保持现状。
  `cargo test` 334 passed（工单 06 后为 335）。
- **2026-11-28 · 批次 F 复验（三个只读子代理）**：工单 11–16 的六个纯重构提交
  （`ec9c6bd`…`e536795`）逐行比对结论均为**未发现行为差异**；阈值、条件、候选顺序、
  日志文案与测试函数集合未变。修正两处非行为问题：`history/tests.rs` 模块头中文
  编码（`?` → 原文）与三处多余空行；CHANGELOG 0.5.4–0.5.8 的“Ubuntu 侧无需验证”
  措辞改为“Linux 侧未复验，由独立 Ubuntu 环境按清单确认”，并把 0.5.9 的行数改成
  实测值（`pin/mod.rs` 1730、`pin/tests.rs` 285）。残余风险仍是各票记录的实机项
  （长图、`history prune`、`--debug-dump`、菜单/透明洞、回滚手感）。
