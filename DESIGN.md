# Pin Tool 设计文档

> 目标：用 Rust 实现「截图 → 标注 → 复制/保存/贴图」的完整工作流，
> 交互契约与平台取舍见本文；平台能力不足处显式记录取舍。
> 使用说明见 [README.md](README.md)。

## 1. 项目定位

| 项 | 说明 |
| --- | --- |
| 交互基线 | 本文与 `docs/pitfalls.md` 记录的行为约定 |
| 实现 | `pin-tool/`（Rust 2021） |
| 产物 | 单个可执行文件 + 托盘/热键守护进程 + 独立贴图窗口进程 |
| 交互语言 | 中文 |
| 全局热键 | 截图 / 贴图（默认 `F1` / `F3`）及剪贴板历史（默认 `Alt+V`，仅剪贴板历史开启时注册；可在首选项改绑；Linux 与 Windows 均支持） |
| 界面内快捷键 | 截图覆盖层内「快速保存并复制路径」默认 `Ctrl+B`（配置字段 `quick_save_path_hotkey`，首选项可改绑；不是全局热键，不新增工具栏按钮） |
| 配置入口 | 托盘「首选项…」或 `pin-tool preferences`（中文 GUI）；`config` 打印配置路径与 JSON（凭据打码） |

Windows 上窗口置顶、1:1 像素显示都由 Win32 直接保证；
在 GNOME Wayland 上这两点没有等价协议，因此实现中保留了可切换的取舍（见 5.1）。

## 2. 技术框架

### 2.1 运行时与主要依赖

| 用途 | 依赖 | 说明 |
| --- | --- | --- |
| GUI | `eframe` / `egui` 0.31（Linux/X11 用 glow） | 覆盖层、工具栏、贴图窗口 |
| 渲染回退（仅 Windows） | `wgpu` 24（D3D12；无 GPU 时 WARP） | OpenGL < 2.0 时 glow 初始化失败，自动带 `PIN_TOOL_RENDERER=wgpu` 重拉；见 README「渲染后端」 |
| OCR 网络 | `ureq` 2（rustls）+ `base64` | 同步 HTTP，不引入 tokio/reqwest |
| Windows 平台 | `windows-sys`、`winreg`、`tray-icon`、`tauri-winrt-notification` | Win32 调用、自启注册表、托盘、Toast |
| 抓屏 | `xcap` 0.4 | X11 / Windows / macOS / wlroots 的多屏抓取 |
| 图像 | `image` 0.25、`ab_glyph` 0.2 | PNG 编解码、文字光栅化 |
| 剪贴板 | `arboard` 3 | RGBA 图片 / 文本 |
| 剪贴板历史监听 | Linux `x11rb` 0.13（`xfixes` feature）；Windows `windows-sys` `Win32_System_DataExchange` | Linux XFixes 监听 `CLIPBOARD`；Windows `AddClipboardFormatListener` |
| CLI | `clap` 4 | 子命令与参数 |
| 配置 | `serde` / `serde_json` | `~/.config/pin-tool/config.json` |
| 托盘 | `ksni` 0.3（`blocking`） | 纯 DBus 的 StatusNotifierItem，自绘图标 |
| X11 热键 | `global-hotkey` 0.7 | XGrabKey，仅在 X11 会话使用 |
| Portal | `ashpd` 0.13（screenshot / screencast / global_shortcuts / wayland）+ `tokio` | XDG Desktop Portal 客户端 |
| Wayland 父窗口 | `wayland-client` 0.31、`wayland-protocols` 0.32 | 创建 1×1 `xdg_toplevel` 并导出 xdg-foreign 句柄 |
| 录屏回退 | `pipewire` 0.9 | 仅 `PIN_TOOL_SCREENCAST_FALLBACK=1` 时使用 |
| 其他 | `fs2`（单实例锁）、`libc`（信号）、`percent-encoding`（portal URI） | |

### 2.2 Linux 构建依赖

```bash
libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev libxrandr-dev
libgl1-mesa-dev libdbus-1-dev libgtk-3-dev libayatana-appindicator3-dev
libpipewire-0.3-dev libspa-0.2-dev libclang-dev build-essential
```

Rust 1.85+（Ubuntu 开发机 1.93.1；Windows 机 1.99.1，MSVC 目标）。crates 源通过项目内
`.cargo/config.toml` 指向 `rsproxy.cn`。

### 2.3 平台矩阵

| 平台 | 抓屏 | 覆盖层 | 贴图窗口 | 托盘/热键 |
| --- | --- | --- | --- | --- |
| X11 | `xcap`（XGetImage） | 原生 | 原生 + `_NET_WM_STATE_ABOVE` | `global-hotkey` + SNI |
| GNOME Wayland | Screenshot portal（默认）/ ScreenCast 回退 | 原生全屏 Wayland | XWayland（默认）或原生 Wayland | GNOME 自定义快捷键（默认）/ GlobalShortcuts portal + SNI |
| 其他 wlroots | `xcap`（screencopy） | 原生 | XWayland（默认；`pin_backend: "wayland"` 可切原生） | GlobalShortcuts portal（Wayland）/ XGrabKey（X11） |
| Windows | `xcap`（GDI BitBlt） | 原生 | 原生 + `WS_EX_TOOLWINDOW` / 置顶 | `global-hotkey`（RegisterHotKey）+ `tray-icon` |
| macOS | `xcap` | 原生 | 原生 | 守护进程未实现（仅 CLI） |

## 3. 架构

### 3.1 进程模型

```
pin-tool daemon ──(托盘 / 全局热键后端)──┐
        │  spawn                                          │
        ├─ pin-tool snip ── 抓屏 → 覆盖层 → 输出/贴图 ────┤
        ├─ pin-tool paste ── 剪贴板 → 贴图窗口            │
        └─ pin-tool preferences ── 首选项窗口（写配置/desktop，不直接改热键）
                                                          │
pin-tool __pin ── 独立进程，一个贴图一个进程 ─────────────┘
```

- **daemon**：常驻，负责托盘、全局热键、单实例；不持有截图内容。
- **snip**：一次截图一个进程，退出即释放；通过信号被 daemon 唤醒/收尾。
- **preferences**：独立的普通窗口进程（托盘点击时由 daemon spawn）；只写
  `config.json`、autostart 与 app id 条目，热键重绑由 daemon 自己轮询配置完成。
- **__pin**：贴图窗口独立进程，互不影响；关闭主程序不会杀掉贴图。
- 进程间控制：Linux 用 Unix 信号 + 运行时标记文件；Windows 用**本地命名事件**
  （`daemon/ipc_windows.rs`：snip/paste 各一个 `Local\pin-tool-<用户>-…` 自动复位事件；
  截图控制按 pid 用 `Local\pin-tool-snip-<pid>-raise|-pin`）。事件没有连接、
  读超时和每连接线程；daemon 用一个固定等待线程把事件转成命令，
  不引入额外 IPC 框架。

### 3.2 模块职责

| 文件 | 职责 |
| --- | --- |
| `main.rs` / `lib.rs` | 控制台入口 `main.rs` 调用库的 `entry`；`lib.rs` 是命令分发，与 `pin-toolw.exe` 共用同一份逻辑 |
| `ui_snapshot.rs` | 无窗口把 egui 帧渲染成 PNG，仅测试构建使用 |
| `cli.rs` | clap 定义、输出模式与解析期校验 |
| `commands/` | 每条子命令的编排：`snip` / `paste` / `pin` / `capture` / `images` / `history` / `ocr` |
| `runtime.rs` | SIGUSR1/2、安装时机、`snip-active` 标记、覆盖层事件唤醒（self-pipe / 本地命名事件）、唤回失败的重开标记与专用退出码 |
| `snip/` | 覆盖层：`mod`（状态机与交互）、`selection`（选区几何）、`region`（选区的加减区域形状：矩形集合/布尔/轮廓/编解码）、`annotations`（标注列表与可应用编辑）、`undo`（标注 + 区域的统一撤销栈）、`canvas`（分块纹理与绘制）、`toolbar`（工具栏）、`magnifier`（放大镜/取色）、`export`（裁剪、透明洞遮罩与 Outcome）、`scroll`（滚动拼接与视口主流程）、`scroll/back`（手动回滚搜索）、`scroll/motion`（运动先验选优）、`scroll/solid`（纯色段/动画判定）、`scroll_dump`（调试帧/长图转储与有界排空）、`scroll_worker`（帧源与后台采样）、`scroll_outline`（Windows 滚动选区描边窗口）、`scroll_wheel`（Windows 手动滚动的结束手势：低级鼠标/键盘钩子观察上滚净值与 Esc；其他平台空实现）、`tall`（长图预览：整图降采样/分块纹理/视口绘制）、`raise`（F1 唤回失败的重开状态机） |
| `pin/` | 贴图：`mod`（窗口/交互/透明洞/另存为）、`menu`（右键菜单共享状态与独立 viewport）、`runtime_watch`（可见性/截图标记轮询）、`spec`（参数）、`state`（注册表/关闭栈）、`window_style/`（Windows 工具窗口、popup 样式与非激活菜单）、`x11_shape`（X11/XWayland 透明洞的 SHAPE 输入区域，无合成器时裁剪视觉区域） |
| `ocr/` | OCR（扩展）：`mod`（GLM 调用、跨进程排队锁、退避重试、图片预处理）、`view`（`__ocr-view` 结果窗进程） |
| `capture/` | 抓屏：`mod`（多屏拼合）、`portal`、`pipewire`、`display`（缩放/时间戳）、`region`（Windows GDI 选区 `BitBlt`，供滚动采样复用） |
| `daemon/` | 常驻：`mod`（单实例/路由）、`host`（平台事件循环）、`ipc` / `ipc_windows`（命令通道）、`protocol`、`tray`、`snip_worker`（预热截图 worker 池）、`hotkeys/`（`mod` 控制器、`x11`、`wayland`、`gnome`） |
| `preferences/` | 首选项：`mod`（入口）、`draft`（配置↔草稿、校验、恢复默认）、`actions`（保存/自启事务/热键状态展示）、`window`（egui 窗口） |
| `clipboard_history/` | 剪贴板历史扩展（Linux / Windows）：`store`（索引/内容文件/去重/容量）、`hash`（SHA-256）、`status`（跨平台状态文件）、`capture`（Linux XFixes 事件监听与敏感标记过滤）、`capture_windows`（Windows 剪贴板监听）、`panel`（内置面板与单实例控制：Linux Unix socket / Windows 命名事件） |
| `history/` | 截图历史：`mod`（记录/回放/裁剪，`Area.replayable` / `Area.tall`）、`index`（schema/锁/损坏恢复）、`images`（底图目录的安全路径、枚举与回收）、`tests`（集成测试，仅测试构建） |
| `platform/` | 会话探测（Wayland/进程存活/可执行文件）、Windows 前台窗口记录与恢复、`wayland_parent`、`win_event`（Win32 本地命名事件的创建/打开/置位/关闭） |
| `model/` | 标注模型：`mod`（Tool/Shape/render）、`raster`（描边/箭头/马赛克）、`text`（字体/度量/文本图片） |
| `autostart.rs` / `autostart/windows.rs` | Linux：XDG 自启条目与 `pin.tool.PinTool` app id 条目的生成、安装、状态判断；Windows：`HKCU` Run 值的读改写与快照回滚（路径/注册表均可注入） |
| `hotkey.rs` / `hotkey_runtime.rs` | 组合键解析/规范化/portal trigger；`hotkeys.json` 状态与重绑决策 |
| `renderer.rs` | 渲染后端选择：`PIN_TOOL_RENDERER`、WGL 预检、`runtime/renderer` 缓存与 wgpu 重拉 |
| `icons.rs` / `icons/preview.rs` | 工具栏图标（egui 内部按钮）的 SVG path 常量（Lucide，ISC）；`preview` 是开发期图标预览，不进入运行时路径 |
| `brand.rs` | 应用图标母版：解码 `assets/app-icon.png`，产出窗口图标（RGBA）与 Linux 托盘（ARGB32）；exe 图标由 `build.rs` 嵌同一份 `.ico` |
| `logging.rs` / `notify.rs` | `--debug` 日志落盘与本地时间；Windows Toast / `notify-send` |
| `snip_control.rs` | Windows 截图进程控制通道：按 pid 命名的本地自动复位事件（raise / pin） |
| `open_path.rs` | 跨平台打开文件/目录（xdg-open / open / cmd start） |
| `save_dialog.rs` | 系统「另存为」对话框（Windows `GetSaveFileNameW`；Linux `zenity → kdialog → DDE` 原生文件对话框），区分选中/取消/不可用；Linux 下贴图、OCR 结果窗在后台线程运行、界面非阻塞轮询（Windows 走 UI 线程原生模态框）；截图保存按钮先关覆盖层，再在无窗口收尾阶段同步等待对话框 |
| `config.rs` / `fsutil.rs` / `clipboard.rs` / `font.rs` | 配置（含带告警加载）、原子写、剪贴板（Linux 写入交给长命持有子进程，避免短命进程退出即丢失）、系统中文字体探测 |

### 3.3 关键数据流

**F1 截图**

1. daemon 收到 `snip`，若已有截图在跑则发 `SIGUSR1` 唤起旧覆盖层；否则优先使用
   预启动的 `__snip-worker`（只写 stdin `go`，省掉 CreateProcess 约 45ms），
   worker 不可用时回退到直接 spawn `snip`。Wayland 下唤回失败时，旧覆盖层以专用
   退出码结束，daemon 等 250ms 后自动重新抓当前屏幕（见 4.5）。
2. `snip` 抓屏（见 4.1），得到“冻结的虚拟屏幕图”与原点/缩放。
3. 在跨进程锁内认领 `$XDG_RUNTIME_DIR/pin-tool/snip-active`（PID），贴图窗口据此临时降层；
   删除时也必须在同一把锁内核对 PID，避免两个并发截图互相清掉对方的标记。
4. 打开全屏覆盖层；拖拽选区 → 进入标注。
5. 完成：
   - `Enter`：按默认输出（默认剪贴板）；
   - 工具栏按钮或 `Ctrl+C` / `Ctrl+S` 等显式动作：覆盖本次输出列表；
   - 贴图动作额外自动复制到剪贴板。
6. 导出：把标注光栅化到原图再裁剪；结果交给剪贴板 / 文件 / 贴图进程。
7. 成功输出后写历史（完整底图 + 选区，原子索引），失败只提示不回滚输出。
8. 退出时删除标记，贴图恢复置顶。

**滚动截图（扩展）**

1. 标注阶段点击工具栏「滚动截图」；只有守护进程托管的截图可用（隐藏会话靠 F1/F3 结束）。
2. 仅 Windows：点击后立即开始（无倒计时）；把覆盖层缩成 1×1 可见保活窗口
   （移到屏幕外），恢复目标窗口前台，启动后台 `ScrollWorker` 并传入 `PlatformWheel`；
   提权目标不构造滚轮，由 HUD 提示手动滚动。Linux/Ubuntu 不提供该入口。
3. worker 只抓选区（Windows 用 GDI 区域 `BitBlt`，其他平台整屏裁剪），把帧交给纯逻辑 `Session`；
   首帧前 250ms 稳定等待。
4. 自动模式每轮：等 40ms → `SendInput` 注入一格 `MOUSEEVENTF_WHEEL`（delta -120）→
   每 40ms 抓一帧，连续两帧一致且画面已移动才采信（最长 0.9 秒；完全无移动时约 200ms 提前返回）。
   已追加过内容时，连续 3 帧无新增才 `Stable`（到底）；一次都没追加过时，画面完全不变
   说明选区可能是整块纯色/固定背景，像素上与「已经到底」不可区分，因此继续下探到
   `silent_step_limit`（24 轮）才 `NoProgress`，多给几轮机会滚到真正的内容；提示文案会
   指向“选区内容”。纯色段之后内容重新出现时（画布尾部与帧顶部同色、重叠区无纹理），
   跳过帧顶部纯色行、把内容接在画布末尾——纯色空隙折叠为 0 行，内容完整保留；空隙的
   真实高度像素上不可知，要还原需要滚动位置来源（UIA / 滚动条）。
   如果期间从 `PostMessage` 切到 `SendInput`，切换的那一轮不计入上述预算，至少先真实注入
   一轮再判定到底（否则两套阈值重合会在第一次 `SendInput` 前就结束）。
   手动模式（默认）不自动收尾：纯色、失配、停顿都不会结束会话，活跃采样 40ms、
   空闲轮询 120ms；只受 2400 帧 / 90 秒 / `max_height` / 画布字节上限约束。
   用户按 F3 结束；向上回滚也视为结束手势（Windows 由 `scroll_wheel` 的低级钩子
   观察净值），Esc 取消（同样仅 Windows）。Linux/Ubuntu 不提供该入口。
5. 抓取期间保留选区描边，并在屏幕角落显示 click-through HUD（帧数 / 高度）。
   F1/F3 随时可结束（`StopReason::User`）；
   滚轮注入前会把前台窗口还给目标，并核对 `GetForegroundWindow` 确实属于该窗口；
   前台锁定切不回去时，只有选区中心仍属于目标窗口才继续注入，否则拒绝。指针只在注入瞬间落到选区中心、随即还原，采样期间不占用鼠标
   （也不会在结束时把指针拽回旧位置）。
6. worker 回传 `Stitched`，UI 恢复覆盖层并通过 `enter_tall` 进入长图预览：整图按屏高 80% 等比缩放、居中。
7. 长图输出复用普通输出计划；贴图按原选区左上角定位，并在高于屏幕时适配屏高；历史写 `source=scroll`、
   `tall=true`，保存底图并参与 `,`/`.` 回放；`--last` 仍跳过（整页尺寸不能套到当前屏幕）。

**F3 贴图**

- 无截图进行中：`paste` 先恢复关闭栈中最新的一张贴图；没有关闭记录时读取剪贴板图片，
  没有图片则把文本渲染成图片。
- 有截图进行中：daemon 发 `SIGUSR2`，覆盖层直接“贴图当前截图”（并复制）。
- **同一串 F3 只算一次手势**：截图中的 F3、覆盖层退出后 500ms 内仍在连按的 F3
  都归为同一次贴图请求（滑动窗口，实测连按间隔 100–350ms）；否则多余的 F3
  会落到空闲分支，把刚贴过的图再从剪贴板/关闭栈贴一遍——剪贴板路径没有洞标记，
  同一选区会出现两张右键菜单不同的贴图。首选项窗口沿用 300ms 去抖。

### 3.4 文件与状态

| 路径 | 内容 |
| --- | --- |
| `~/.config/pin-tool/config.json` | Quick Save/历史/剪贴板历史目录（`clipboard_history_dir`）、历史回放是否循环、默认输出、`pin_backend`、关闭恢复上限、`autostart`、截图/贴图/剪贴板历史全局热键、剪贴板历史开关与最大条数、截图界面内「快速保存并复制路径」快捷键 `quick_save_path_hotkey`、热键后端、抓屏恢复令牌、OCR 地址/模型/Key/自动复制；Unix 原子替换后权限为 `0600` |
| `~/.config/autostart/pin-tool-autostart.desktop` | 登录自启条目；首选项点击即时写入/删除，`Exec` 为当前 exe 绝对路径 |
| `~/.local/share/applications/pin.tool.PinTool.desktop` | GlobalShortcuts 所需 app id 条目；保存或点击自启时确保，关闭自启不删除 |
| `$XDG_RUNTIME_DIR/pin-tool/hotkeys.json` | 热键 `configured` / `actual` / `error` / `updated`；启动/重绑时写，干净退出删除 |
| `$XDG_DATA_HOME/pin-tool/history/` | 历史索引与可回放底图（原子写；底图用 Fast PNG，编码快但体积约大 2–3 倍；永久保留，超过 200MB 提示）；滚动长图同样保存底图供回放，体积计入同一预算 |
| `$XDG_DATA_HOME/pin-tool/clipboard-history/`（默认） | 剪贴板历史 `index.json` + `blobs/`；实际目录取 `clipboard_history_dir`（Windows 默认 `%LOCALAPPDATA%\pin-tool\clipboard-history\`），首选项可改为任意绝对路径，换目录不迁移/删除旧目录 |
| `~/.cache/pin-tool/pin-*.pinraw` | 贴图窗口的临时原图（`PINTRAW1` 头 + RGBA，免 PNG 编解码） |
| `$XDG_RUNTIME_DIR/pin-tool.lock` | 守护进程单实例锁 |
| `$XDG_RUNTIME_DIR/pin-tool/snip-active` | 截图进行中标记（含 PID） |
| `$XDG_RUNTIME_DIR/pin-tool/state.json` | 贴图显示/隐藏状态 |
| `$XDG_RUNTIME_DIR/pin-tool/pins/` | 贴图进程注册表 |
| `$XDG_RUNTIME_DIR/pin-tool/closed/` | 关闭栈（可恢复的贴图） |

> Windows 对应路径：配置在 `%APPDATA%\pin-tool\config.json`，历史/运行时/缓存在
> `%LOCALAPPDATA%\pin-tool\`；开机自启写注册表
> `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 的 `Pin Tool` 值，不使用 XDG 条目。

## 4. 已实现功能与实现逻辑

### 4.1 抓屏

- **X11 / Windows / macOS**：`xcap` 逐屏抓取，按屏幕坐标拼成一张虚拟屏幕图，记录原点与缩放。
- **GNOME Wayland（默认）**：`org.freedesktop.portal.Screenshot`
  - 用 `wayland_parent.rs` 建一个不映射、无 buffer 的 `xdg_toplevel`，通过 xdg-foreign 导出句柄；
  - portal 返回一张静态 PNG，读入内存后删除临时文件；
  - 不建立持续 PipeWire 流，没有录制指示；本机实测 **0.68–0.70s**（请求段；
    2026-12-12 端到端 CLI 复测约 0.80s，含进程启动与解码）。
  - 首次使用需在 GNOME 弹窗中授权一次，权限按应用记录。
  - portal 失败后**不再回退 xcap**（xcap 的 Wayland 后端内部会再次请求 Screenshot portal），
    直接返回错误：一次请求最长 180s，重复请求只会把等待翻倍，授权被拒时还会再弹一次框。
- **ScreenCast 回退**：`PIN_TOOL_SCREENCAST_FALLBACK=1` 时走 `ScreenCast → PipeWire`，
  协商 `BGRx/RGBx/RGBA/BGRA`，取首帧转 RGBA（实测 1.7–4.3s，仅作为兼容路径）。
  portal 的建连、请求与关闭均有界等待；无论协商超时还是 PipeWire 取帧失败，都先显式
  关闭 ScreenCast 会话、再 `shutdown_background` 释放 runtime 后才返回，不让一个卡住的
  请求永久占用截图 worker，也不残留「正在录制」的会话。
- **缩放（GNOME Wayland）**：先读 Mutter `GetCurrentState` 里 `logical_monitors` 的实际
  逻辑缩放（如 1.6667），不再取 mode 元组的 `preferred_scale`；gdbus 调用带 2s 方法超时
  与 3s 进程截止。解析失败回退 `~/.config/monitors.xml`，再回退 xcap 的整数
  `scale_factor`；X11 不读这些 Wayland 来源，仍只走 xcap。

### 4.2 圈选与标注

- 覆盖层使用冻结帧而非实时透明窗口：拖拽选区、选区外压暗、显示像素尺寸。
- **选区调整**：拖拽边缘/角缩放；按住 `Space` 拖动整体移动（`Shift` 锁定水平/垂直）；
  方向键 1px 移动，`Ctrl+方向键` 外扩，`Shift+方向键` 内收。
- **放大镜**：`Alt` 显示 8× 放大与像素坐标，`C` 复制 `#RRGGBB`。
- **标注模型**：`Shape { tool, points, color, width, ... }`，几何以截图像素存储。
- **工具**：
  | 工具 | 实现 |
  | --- | --- |
  | 矩形 / 椭圆 | 描边距离场光栅化 |
  | 直线 / 箭头 | 仅保留起点/终点（拖动不会变成折线），箭头加两条斜线 |
  | 铅笔 | 折线 + 圆头 |
  | 荧光笔 | 5× 笔宽、透明度 31%，预览与导出一致 |
  | 马赛克 | 笔刷式：沿轨迹采样，对覆盖像素做块平均；预览与导出共用 `MOSAIC_BLOCK`、同一套块平均，且块网格锚在**选区左上角**（导出先按选区 crop 再分块，预览必须同锚点并夹回选区内） |
  | 文字 | 点击输入，失焦提交、`Esc` 取消；系统 CJK 字体渲染；边界/擦除命中框按真实字形步进计算 |
  | 橡皮 | 删除命中的最上层标注 |
- **撤销/重做**：工具栏按钮与 `Ctrl+Z` / `Ctrl+Shift+Z`（标志在工具栏绘制之后统一应用，
  避免同帧失效）；新增标注、文字提交、标注编辑与「＋/－ 区域」共用一条**按时间顺序**的历史
  （`snip/undo.rs` 的 `Step::Annotation | Step::Region`），标注的移动/方向键微调
  连续合并为一条，区域步作为分界不跨步合并；撤销区域会同时恢复形状与精确选区。
  区域手势未提交时 `Ctrl+Z` 等于取消本次拖拽；选区拖拽进行中忽略撤销/重做
  （下一帧会用拖拽起点覆写 `sel`）；「重选」/换底图/历史回放清空历史。
- **标注选中与移动**：单击标注选中（蓝色边框），拖动或方向键 1px 微调（`Shift` 锁定方向）；
  文字/橡皮工具保持原有语义，不会误触移动。
- **工具栏**：三行布局（本项目布局，行内按功能分组）。
  行1 是 9 个标注工具图标 + 撤销/重做（顺序：矩形、椭圆、直线、箭头、铅笔、
  荧光笔、马赛克、文字、橡皮、撤销、重做），空栈时撤销/重做图标置灰；
  行2 是 9 色调色板与线宽 `−/+`（文字/马赛克不吃线宽，选中这两个工具时置灰并说明原因）；
  行3 是「重选 / ＋区域 / －区域」│「复制 / 保存 / OCR / 贴图 / 滚动截图」│「关闭」，
  重选单独成组是因为它会清空标注，紧挨复制/保存容易误点。
  「保存」按钮点击后弹出系统「另存为」对话框（长图预览同样生效）；`Ctrl+S` 仍直接
  保存到 Quick Save 配置路径。
  行3 右侧六个输出动作是纯图标（tooltip 带快捷键）；左侧「重选 / ＋/－ 区域」保留文字
  但**不加边框**（与图标按钮同一套「平时无底色、悬停出底色」的视觉），否则一行里
  凸起的文字按钮和大片无框图标权重不一致。滚动截图图标是自绘的「竖版长页 + 下箭头」
  （Lucide `file-down` 语义是下载到文件，不合适），OCR 用 Lucide `scan-text`
  （四角取景框 + 文字行）。
  三行的自然宽度要基本一致（约 320pt），面板右侧才不会出现「缺一块」的空洞：
  图标间距 5、色块 23px + 间距 5、文字按钮左右内边距 5。色块一律带 1px 描边，
  选中态用「与色块对比的内描边」——否则纯白块在浅色面板上会「消失」成一个洞。
  比例调整的验证方式：`cargo test write_toolbar_snapshot`（无窗口渲染成 PNG）。
  图标走 `src/icons.rs` 的 SVG path 常量（Lucide，ISC），渲染器只描边不解析变换，
  换图标 = 改字符串常量；`cargo test write_preview_png` 可把图标导成 PNG 目检。
  工具栏定位用上一帧实测尺寸（`SnipApp::toolbar_size`），行数变化时不会压到选区。
  「重选」「＋/－ 区域」「OCR」「滚动截图」是本项目扩展：
  「重选」清空选区与标注，在同一张底图上回到圈选阶段；底图、缩放与回放位置都不动，
  长图模式不显示「重选/加减区域/OCR/滚动截图」，复制/保存/贴图/关闭这四个完成动作
  改接在行1 末尾（保持两行）。
- **导出**：先按选区裁剪，再按顺序光栅化与选区相交的标注（与“整图光栅化后裁剪”等价，
  但不必处理整张虚拟屏），保证 1:1 像素；
  不规则选区的预览在标注变化后重画透明洞，避免笔迹把洞填回不透明像素。
- **大图**：按 GPU `max_texture_side` 分块上传纹理，避免 4K 截图超过纹理上限。
- **历史回放**：成功截图把完整冻结画面作为底图永久保存；选区阶段或标注阶段按 `,` / `.` 切换历史底图，
  并恢复该记录当时的圈选位置、直接进入标注阶段（可直接标注、拖边缘调整或回车导出）。
  导航空间包含「当前画面」这一项：回放后按 `.` 回到本次 F1 抓到的画面（再按 `.` 不会清空标注，
  只有真正切换底图才清空当前选区/标注并回到选区阶段）。`snip --last` 仍复用最近一次成功选区，
  与回放共用同一个「记录 → 选区」恢复入口。
  回放列表按底图去重：同一底图被多次圈选时只保留一个入口，恢复的是它最新一条记录的位置，
  顺序按各底图的最新记录排；去重只发生在构造列表时，索引本身不动。
  索引为单列表 v4（选区与底图路径在同一条记录里），回放后再截图复用已有底图、不重复落盘；
  `history prune --max-mb` 按预算删最旧记录并回收孤儿底图，`history clear` 全部清空。
  索引里的底图路径必须位于历史图片目录内；读取/校验失败会中止，不把损坏索引当空表覆盖。
  回放底图解码失败时保留当前底图与回放位置（不把 `history_pos` 前移到未加载的记录）；
  `history prune` 清空记录时一并清掉 `last`。清理先原子提交索引再删底图，删除失败明确
  计数并返回错误。底图超过 200MB 时仍会发一次档位提示。
  **滚动长图回放**：长图记录（`Area.tall=true`）也保存底图并进入同一条 `,` / `.` 列表；
  回放时恢复 `TallView`（整图选区、滚轮浏览）而不是普通冻结画面，可直接继续标注并按 `.` 回到
  当前画面。长图回放固定为整页选区，因此**不显示/不支持**「重选 / ＋－区域 / OCR / 滚动截图」：
  这些动作要么改选区（与整页语义冲突），要么需要在原底图上再次发起滚动拼接（会与已拼内容重叠）。
  `--last` 跳过 `tall` 记录，避免把整页尺寸当成当前屏幕上的选区。
  长图回放和普通底图一样在 UI 线程同步解码 PNG；超长页面首次解码会有短暂停顿。
  最近两条解码结果缓存在覆盖层内（键为记录下标，一次会话内底图不变）：
  两条记录来回切换（A→B→A）时不再重复解码，只有首次访问每张图需要等待。
  旧版本留下的不可回放记录（`replayable=false`，不保存底图）仍会被跳过；
  其底图会在下一次成功记录或 `history prune` 时回收。

#### 4.2.1 滚动截图（本项目扩展）

- **入口**：标注工具栏「滚动截图」，要求选区 ≥16×64px 且由守护进程启动；长图模式隐藏该按钮。
- **会话（仅 Windows）**：点击后立即开始（无倒计时）→ 覆盖层缩成 1×1 可见窗口（移到屏幕外）→
  后台 worker 采样，屏幕角落显示 click-through HUD。不能直接 `Visible(false)`：
  Windows 上隐藏窗口后 egui 不再稳定重绘，F1/F3 和重新显示无法被 UI 线程处理；1×1 窗口只维持事件循环。
  **默认是手动滚动**：用户自己滚轮，F3（或向上回滚）结束并进入长图预览，再按 F3 贴图。
  自动滚轮注入降级为过渡开关（`PIN_TOOL_SCROLL_AUTO=1`），确认手动覆盖所有场景后整体删除。
- **进度 HUD**：抓取期间额外创建一个置顶小窗（`show_viewport_deferred`），显示帧数与当前高度；
  手动模式 196×130pt（「缓慢向下滚动（触摸板小步）」一行，重叠不足/未对齐/提权提示再加一行，
  提示 2.5 秒后自动消失），自动模式 196×78pt；`with_mouse_passthrough(true)` + `with_active(false)`
  让它鼠标穿透、不抢焦点，并且因为带 `WS_EX_LAYERED` 而不会被不带 `CAPTUREBLT` 的 BitBlt 抓进长图。
  优先放在选区外的角落；选区占满屏幕时放右下角。
- **调试日志**：`--debug` 把当前进程与 daemon 派生子进程的标准错误追加到
  `~/.cache/pin-tool/debug.log`（Windows 为 `%LOCALAPPDATA%\pin-tool\debug.log`）；
  unix 用 `dup2` 换 fd 2，Windows 用 `SetStdHandle` 换 `STD_ERROR_HANDLE`
  （GUI 入口 `pin-toolw.exe` 默认没有标准错误句柄，句柄必须活到进程退出）。
  日志含 UI 帧号/状态、开始捕获、覆盖层收缩两步、HUD 创建/关闭、worker 每帧抓屏起止
  和 daemon 子进程退出码，用于定位卡死发生在哪一层；时间戳统一为本地时间 + 毫秒。
  超过 8MB 轮转为 `.1` 后，写端会重新打开当前 `debug.log`，常驻进程不会继续追加旧备份；
  `.1` 已存在时改用唯一归档名（`debug.log.archive-…`），唯一归档最多保留 3 份，避免长跑
  `--debug` 无限占用磁盘。
- **选区描边**：Windows 另建一个比选区向外扩 4px 的透明置顶窗口，只绘制黑白双层边框；
  窗口内部使用色键透明，边框全部落在抓取矩形之外，并标记 `WDA_EXCLUDEFROMCAPTURE`。
  它同样鼠标穿透、不抢焦点，避免描边进入 GDI 采样帧。
- **自动滚动（仅 Windows，过渡开关）**：默认关闭，`PIN_TOOL_SCROLL_AUTO=1` 时启用；
  确认手动滚动覆盖所有场景后，连同 `WheelDriver`/`PlatformWheel`、注入预检与 `AUTO_*` 预算
  一并删除。启用后 `WheelDriver` 抽象滚轮注入，生产实现 `PlatformWheel`，分两阶段：
  1. `platform::wheel_post`：按 Z 序找选区中心下第一个「其它进程、可见、可用、
     非 `WS_EX_LAYERED|WS_EX_TRANSPARENT`」的顶层窗口，再逐层下钻到接收滚轮的子窗口，
     `PostMessage(WM_MOUSEWHEEL, -120, 屏幕坐标)`。不移动光标、不改前台，也不受
     “前台窗口锁定”影响；自己的覆盖层/HUD/贴图按进程号排除。
  2. `platform::wheel_input`：连续 2 轮投递都没有新增内容（或没找到目标）时回退——
     先 `SetForegroundWindow(self.foreground)` 并核对前台归属；前台锁定拒绝切换时，
     只有选区中心仍属于目标窗口才继续注入（滚轮按光标位置命中），否则拒绝；
     再 `SetCursorPos` 到选区中心，
     用 `SendInput` 注入一格 `MOUSEEVENTF_WHEEL`（delta -120），**注入后立刻把指针放回原处**：
     部分应用用消息坐标做命中测试，所以需要那一瞬间的位置，但整段采样期间不应该占用鼠标。
  两阶段的分工：优先完全不打扰用户；遇到只认 Raw Input 的应用（游戏/全屏）再退回真实注入。
  管理员权限窗口（UIPI）对两种方式都会拦，因此仍在开始前预检并转手动。
- **提权目标**：自动模式下开始捕获前用 `platform::input_blocked_by_elevation` 查询目标窗口的进程令牌；
  本进程未提权、目标已提权时不构造 `PlatformWheel`，HUD 说明自动滚动不可用的原因（手动滚动照常）。
  查询失败（打不开令牌）按“可注入”处理，避免误伤普通窗口；Raw Input 应用无法预判，
  由自动滚动首次无新增后的 toast 提示改用默认的手动滚动。
- **节奏**：自动模式上一帧抓完后 40ms 滚轮，滚轮后至少等 60ms，再每 40ms 抓一帧等待画面稳定
  （最长 0.9 秒；完全无移动时约 200ms 提前返回）；手动模式在画面有变化时 40ms 追帧
  （触摸板惯性一次能滚很远，120ms 容易漏整屏），停住后放慢到 120ms。
- **抓屏**：每帧只抓选区。Windows 用 `GetWindowDC(GetDesktopWindow())` + `BitBlt` 到内存位图（约 100–200ms，4K 下
  仍比整屏 xcap 的约 1 秒快得多）；**不用 `GetDC(NULL)`**：云桌面/远程会话的屏幕 DC 只给
  静态合成桌面（壁纸或旧帧），窗口滚动时每帧仍 byte-identical，采样全记成无变化。桌面窗口 DC
  与 xcap 初始截图同一条重定向合成路径，能读到窗口滚动后的内容。其他平台退回整屏抓取再裁剪。`GetDIBits` 必须读满全部
  扫描线，部分读取或 BitBlt 失败都回退整屏，避免未初始化像素形成黑行。抓屏不带
  `CAPTUREBLT`，分层窗口（HUD）不会进入结果。
- **拼接**：`snip/scroll.rs` 的短/长候选带 + 重叠区验证，只追加画布底部新行；支持 24px 小重叠、
  固定表头、向上回滚忽略、重复条纹拒绝；上限 20000px / 90 秒，帧数上限自动 600、手动 2400
  （手动活跃采样约 40ms/帧，2400 帧覆盖 90 秒活跃采样与停顿时较慢的轮询）。256MB 预算同时计入
  画布与 `last_frame` 两份帧缓冲；所有长度先按 `u64` 校验再转 `usize`，`try_reserve` 失败时
  保留现有画布并以「内存不足，已停止」结束，而不是 abort。
  除 4 条固定 24px 短带外，还会按纹理方差挑选最多 4 条 64px 长带；稀疏文本页面中
  24px 窗口可能全部落在空白行，长带负责把真实偏移送入验证。
  验证区从 96px 扩到 320px；最优验证分数为 0（逐像素完全一致）时按比值判定唯一性，
  不再因为绝对余量不足把正确的滚动帧当成歧义。匹配时忽略选区右侧 24px
  （浏览器滚动条会随滚动移动，不是页面内容）。
  候选还要满足「有效重叠 ≥ 选区高度的 1/8（且 ≥ 24px）」，重叠太少时分数会被空白主导。
  **运动先验**：用「上一帧对齐位置 + 上次步长」预测本次位置，预测附近 ±半步的最优候选
  允许把阈值放宽到 1.5 倍并直接采信（此时跳过“次优接近就算歧义”的判定）。真实位置被
  懒加载抬高分数、错误位置因空白分数更低时（实测 6.57 vs 4.11），按连续性仍选真实位置。
  自动模式（`Session::set_auto_scroll`）把窗口放宽到 ±一步，并要求位置**严格前进**：
  终端这类页面步长波动大、内容会重复出现，否则会选中「和旧位置完全相同的重复块」
  （分数 0.0）而一直 `added=0`。
- **结束（手动，默认）**：用户自己滚动，F3 结束并进入长图预览，再按 F3 贴图；Esc 取消
  （回到原选区界面，不进入预览）。**向上滚**也结束，分两条通道：
  1. 鼠标滚轮/触摸板：采样期间安装只读的 `WH_MOUSE_LL`，累计滚轮净值（**不按选区过滤**，
     因为实测用户常把光标停在选区下方滚动；向下滚会减掉净值），向上达到约半个滚轮齿
     （60）即结束；不拦截滚轮，失败或被 UIPI 屏蔽时不影响其它通道。
  2. 精确触摸板兜底：部分驱动不把双指滚动送进低级鼠标钩子，此时用保守的像素回退：
     - 新帧仍与画布尾部重叠、且位置比上次追加上移 ≥48px：一次退过 1/4 屏立即结束，
       否则连续 2 帧小回退才结束（单帧错配不算）；
     - 回退幅度超过画布尾部时，在「上次追加位置往上约 6 屏（封顶 6000 行）」里用两条
       高方差带独立搜索；两条带指向同一位置、次优明显更差、重叠区验证通过才结束。
       搜索按 200ms 限频，避免快速滚动时每帧扫整段画布。
     回退到本次截图起点之前时像素上无法判断方向，只能用 F3/Esc。
  手动模式**不**套用静默/无进展/连续失配预算：用户可能正在阅读或等页面加载，
  由 `max_duration=90s`、`max_frames=2400`（活跃采样约 40ms/帧）、画面尺寸变化、
  抓屏失败与内存预算兜底。
  结束后的 300ms 内丢弃 F3 / `request_pin`，防止同一次按键（含自动重复）直接跳过预览；
  重叠不足时回传 `Progress.overlap_rejected`，未对齐时回传 `Progress.unaligned`；
  HUD 对后者一直显示「已跳过一段，按 F3 结束」，直到下一次成功追加；缺口期间向上滚仍按结束手势处理。
- **结束（自动，过渡开关）**：连续 3 帧无新增才 `Stable`（到达底部），单帧停顿（加载/平滑滚动）不会误判；
  从未新增则继续下探（首屏纯色区域与「到底」像素上不可区分，最多 `silent_step_limit=24` 轮）
  再 `NoProgress`（目标不可滚动或整块纯色）；从 `PostMessage` 切到 `SendInput` 的那一轮不计入
  结束预算，先真实注入一次再判定（Raw Input 页面不会提前结束）。自动模式 20 秒没有有效滚动取消。
  F1/F3 随时 `User` 结束；滚轮注入失败为 `InputFailed`（有内容时保留长图）；
  追加 <8px 视为无滚动；失败/取消恢复原冻结画面。
  纯色区域没有可匹配信息，滚过的行数无法从像素推算；纯色段之后出现内容时会跳过帧顶部
  纯色行、把内容接在画布末尾（空隙折叠为 0 行，内容完整）；要还原空隙真实高度，需要
  滚动位置来源（UIA/滚动条）。
- **长图预览**：整图按屏幕高度的 80% 等比缩放并居中（宽度随图片比例，不再铺满屏宽），短图不放大；
  只上传可见行纹理；标注按长图像素存储；底部固定工具栏。
- **首帧**：Windows 抓屏线程运行期间覆盖层先在屏幕外渲染；抓屏完成后等首帧画好再移入屏幕，
  避免按 F1 时先闪一帧黑色窗口。
- **覆盖层尺寸**：窗口逻辑尺寸 = 底图物理像素 / 窗口自身 ppp，不再用抓屏阶段报告的
  `Screen::scale`（xcap 的 `scale_factor()` 在抓屏线程里偶发返回 1.0，会让窗口放大 2 倍、
  圈选时底图跟着被拉伸）。移入屏幕后自检并写 `snip overlay fit:` 日志，不一致时纠正窗口尺寸。
- **输出/历史**：完整长图复制/保存/贴图；贴图高于屏幕时初始缩放适配屏高；历史 `tall=true`，
  保存整张长图底图并参与 `,` / `.` 回放。回放进入长图视口（整页选区），
  不提供「重选 / ＋－区域 / OCR / 滚动截图」，也不会在原长图底图上再次发起滚动拼接。

#### 4.2.2 选区的加 / 减区域（本项目扩展）

> 本方案在单矩形选区基础上扩展，借鉴 snow-shot（GPL-3.0）的**行为与数据设计**，
> 代码独立实现；规格已归档，不随本仓库分发。

- **几何**：`snip/region.rs` 用「互不重叠的整数矩形集合」（半开区间，截图像素）表示任意矩形组合，
  提供并 `union_rect`、差 `subtract_rect`、命中 `contains`、包围盒 `bounds`、补集 `holes`、
  轮廓 `boundary_loops` 与 `encode`/`decode`。选它而不是像素 mask：整数精确、与现有像素坐标一致、
  历史能直接存矩形列表；mask 留给二期的自由绘制。
- **状态**：`SnipApp` 保留 `sel: Option<Selection>` 作为 **bbox**，另加 `region: Option<RegionShape>`。
  不变量 `region.is_some() ⇒ sel == region.bounds()`：压暗、标注裁剪、滚动入口、历史 bbox 继续读 `sel`，
  只有渲染、导出、命中与历史感知形状。提交集中在 `apply_region_shape`（debug 断言 + 单测守不变量）。
  提交后若 `is_single_rect()` 就丢掉形状，恢复原来的边缘缩放/移动/方向键语义；
  多块/带洞时这些操作禁用（改 bbox 会与形状不一致），只能继续加减或「重选」。
- **手势**：工具栏「＋ 区域」「－ 区域」→ 隐藏工具栏 → 复用 `Selection` 的拖拽构造与夹取只更新 `marquee`
  → 预览按 marquee 的**整数矩形**缓存（布尔只在该矩形变化时重算）→ 松开即提交。
  `Esc`/右键恢复进入操作前的形状（连纯矩形的小数边也原样恢复，不取整），`Enter` 提交预览。
  手势期间 F3/Ctrl+C/Ctrl+S/历史回放/方向键全部让路，避免用半成品形状导出。
- **渲染**：bbox 外四块压暗；bbox 内、形状外（`holes()`）逐块压暗；描边用
  `boundary_loops()` 的外轮廓与洞轮廓（单一矩形仍走 `rect_stroke`，与旧版视觉一致）。
- **轮廓**：先把每块的边切到「所有块的 x/y 边界」组成的网格上，再抵消共享边、追环。
  不切段时洞的拐角会落在另一条边的中部（T 型接点），追环会绕进与起点无关的环里出不来。
- **导出**：按 bbox 渲染（`Outcome` 的 x/y/image_x/image_y/canvas 语义不变），再逐行把形状外的像素
  alpha 置 0——洞是真的透明洞，剪贴板与 PNG 都保留；OCR 入口先 flatten 到白底。
- **贴图**：蒙板由贴图进程自己画（`pin/mod.rs` 的 `HoleView`），不写进 PNG：
  - 默认 `Mask`：在图片下面垫一块 24×24 的棋盘纹理（`NEAREST_REPEAT` 平铺，图案正好从洞里透出来），
    洞/间隙因此不透明；贴图窗口的「复制 / 另存为」按同一套 `hole_color` 合成，所见即所得；
  - 两种模式都会沿洞的边界画**黑白交替点线**（`dashed_line_with_offset` 两遍同相位，
    白色 `[0,4)`、黑色 `[4,8)`），路径向外扩 0.5pt 落在图片一侧；
  - 右键「空白区域：透明 + 鼠标穿透」切到 `Clear`（平台矩阵见 5.1）：
    Windows 用 `SetWindowRgn`（同时裁剪绘制与命中）；Linux X11/XWayland 用
    XShape 的 `ShapeInput` 只改命中区域，绘制仍走窗口的 ARGB 透明
    （`pin/x11_shape.rs`；窗口 id 取自 eframe 的 raw window handle，多贴图不串窗）。
    无合成器的 X11 额外用 `ShapeBounding` 裁剪视觉区域；有合成器时不碰
    `ShapeBounding`，避免 XWayland 合成器恢复整窗后仍沿用旧洞裁剪。
    旧 Xorg 为避开 GLXBadContextTag 自动优先 EGL 时，EGL-on-X11 无法选择透明的
    GL 配置，贴图/菜单窗口也改用不透明 2pt 细边（`renderer::supports_transparent_windows`），
    否则 eframe 会因配置为空直接 panic。
    原生 Wayland 没有按像素输入区域协议，菜单不显示该项，固定 `Mask`。
    客户区尺寸变化（滚轮缩放、DPI）时按缓存尺寸重建。
  - 菜单是**独立 viewport**，不属于贴图窗口区域，因此穿透模式下不需要临时清除区域；
    Windows 使用原生 z 序，X11 需要额外固定层级（见下条）。
  - **X11 菜单层级**：贴图与菜单同为 `_NET_WM_STATE_ABOVE`，X11 的堆叠顺序不可靠
    （实机曾出现菜单被压在贴图下方）。菜单窗口类型设为 `Menu`，并在首次可见后：
    ① 给菜单设置 `WM_TRANSIENT_FOR = 贴图窗口`（窗口管理器会把 transient 排在父窗之上）；
    ② 只枚举一次 root 子窗口，按「本进程（`_NET_WM_PID`）+ 非主窗 + 几何尺寸匹配」
    找到菜单窗口，并用**同一个**窗口对象设置 transient 与 `StackMode::ABOVE`
    （eframe 子 viewport 的标题不落 `WM_NAME`，无法按标题匹配；PID 缺失时宁可不改）。
    验收可用 `PIN_TOOL_MENU_AUTOPEN=1` 启动即打开菜单，配合窗口属性检查
    （无真实点击时贴图拿不到焦点，菜单会按失焦兜底收起，该开关只验证创建/层级）。
  - 验收可用 `PIN_TOOL_HOLE_CLEAR=1` 直接以穿透模式启动贴图。
- **历史**：`history::Area.region: Option<Vec<[i32;4]>>`（`serde(default)`，`None` 时不序列化），
  `x/y/w/h` 继续写 bbox；`--last` 与 `,` / `.` 回放时按画布比例换算形状，损坏记录退回纯矩形。
- **门禁**：滚动截图要求 `region.is_none()`，按钮禁用时提示「滚动截图只支持实心矩形选区」；
  `start_scroll_capture` 再断言一次，防止预设/回放绕过 UI。

### 4.3 输出

| 输出 | 逻辑 |
| --- | --- |
| 剪贴板 | `arboard` 写入 RGBA；Linux 上剪贴板内容由进程持有，写入时启动 `__clipboard-image` / `__clipboard-text` 子进程代持并应答 X11/Wayland 请求，直到被新内容覆盖；文本在 `DISPLAY` 可用时由 `X11TextOwner`（`x11rb`）自持 X11 CLIPBOARD，声明 `UTF8_STRING` / `text/plain;charset=utf-8` / `text/plain;charset=UTF-8` / `text/plain` / `STRING` / `TEXT`（兼容原生 Wayland 的 Chromium/Edge 只请求 `text/plain`），无 DISPLAY 时才走 arboard Wayland data-control；文本超过 X11 单次属性请求上限时按 `REPLACE`+`APPEND` 分块写入，避免大文本粘贴失败；Windows/macOS 直接写入系统剪贴板 |
| Quick Save | `~/图片/PinTool/PinTool_时间戳.png`（本地时区） |
| 另存为（保存按钮） | 点击后立即关闭覆盖层（`ViewportCommand::Close`），无窗口的收尾进程再弹系统保存对话框，默认目录/文件名为 Quick Save 配置目录 + 默认时间戳文件名（不受 CLI `--save` 影响）；Linux 未写扩展名自动补 `.png`。选到路径后保存并写历史；取消丢弃本次截图（不保存、不写历史）；对话框不可用（缺 zenity/kdialog/DDE 或 API 失败）时直接按 Ctrl+S 的 Quick Save 默认逻辑落盘（保留 CLI `--save` 语义，不恢复覆盖层）。不在 Wayland 上隐藏/缩覆盖层（winit `Visible(false)` 无效、失全屏动画与黑屏，见 `docs/pitfalls.md` §11.62）。Windows 无窗口收尾阶段弹 `GetSaveFileNameW` 前先排空 winit 退出残留的线程消息（§11.64）。UOS/Deepin 走 DDE D-Bus `com.deepin.filemanager.filedialog`（X11 服务兜底）系统对话框（§11.63） |
| 快速保存并复制路径 | 截图界面内快捷键（默认 `Ctrl+B`，配置字段 `quick_save_path_hotkey`，首选项可改绑）；先按 Quick Save 保存 PNG，成功后再把保存文件的 `@` 开头绝对路径纯文本写入剪贴板（覆盖原剪贴板，不加引号/换行，如 `@/home/.../PinTool_xxx.png`、`@C:\...\PinTool_xxx.png`）；保存失败时不改剪贴板；Linux 仍由 `__clipboard-text` 子进程代持。手改配置非法、占用界面保留键（`Ctrl+C/S/X/V/Z`、`Ctrl+Shift+Z`、`F3`）或与当前全局截图/贴图热键冲突时，启动回退默认 `Ctrl+B` 并写 stderr/debug 日志 |
| 贴图 | 写临时原图（`.pinraw`），spawn `__pin`，并**同时复制剪贴板**；长图高于屏幕时初始缩放适配屏高（最低 10%），普通截图 1:1 |
| 默认动作 | 回车使用配置默认输出；工具栏/快捷键是显式动作，覆盖本次输出 |
| 历史 | 成功输出后写完整底图 + 选区；滚动长图写 `source=scroll`、`tall=true`，保存底图供 `,`/`.` 回放，但 `--last` 跳过 |

### 4.4 贴图窗口

- **尺寸/位置**：图片按物理像素 1:1；窗口位置 = 选区原始位置，四周额外留 6pt 给外发光，
  位置相应偏移，图片本体不动。关闭时记录拖动后的实际位置，恢复时回到原处。
  滚动长图高于屏幕时，初始缩放按屏高适配（最低 10%），普通截图仍 1:1。
- **缩放**：滚轮按累计 delta 缩放（10%–800%），窗口尺寸随缩放重新请求；
  缩放比例随关闭栈一起保存。`Ctrl+滚轮` 不绑定任何功能（透明度调整已移除）。
- **外发光**：留白内叠加多层低透明度圆角矩形形成柔和阴影，图片边缘再加一圈很淡的白色高光；
  图片内部不再描边。阴影只画在图片外侧留白（四块裁剪区域），不能整窗铺黑色 alpha，
  否则透明洞/半透明像素会透出阴影而被压黑（见 `docs/pitfalls.md` §11.55）。
- **置顶 / 不占 Dock**：Wayland 会话下默认走 XWayland：
  `_NET_WM_WINDOW_TYPE_UTILITY` + `_NET_WM_STATE_SKIP_TASKBAR` + `_NET_WM_STATE_ABOVE`。
  代价是分数缩放下会被合成器重采样（见 5.1）。
- **层级配合**：截图期间贴图收到 `snip-active` 标记后把自身降为 `Normal`（仍在屏幕上），
  截图覆盖层因此位于其上方；截图结束恢复 `AlwaysOnTop`。首帧也读取同一快照，
  不会在降层状态下先闪一帧 `AlwaysOnTop`。
- **交互**：左键拖动、方向键移动窗口（`Shift` 10pt）、滚轮缩放、`Ctrl+C`/`Ctrl+S`；
  右键菜单提供复制、复制图片路径、另存为、OCR 识别文字（扩展）、缩放、关闭、销毁。
  「复制图片路径」对用户文件贴图（`ephemeral=false`）复制 `spec.file` 的 `@` 开头绝对路径纯文本；
  对截图/剪贴板贴图（`ephemeral=true`，`spec.file` 是缓存里的自定义 `.pinraw`）先按
  当前所见（与复制/另存为同一个 `output_image`）快速保存 PNG 到 Quick Save 目录，再复制
  该 PNG 的 `@` 开头绝对路径纯文本；成功后窗口保持打开并 toast，失败不改剪贴板，不修改 `spec.file`。「重置贴图」
  （中键单击，100% 大小 + 100% 不透明）因透明度已移除而不单列，归位职责并入「缩放 → 100%」。
  单击**不**启动系统移动循环：按下只记录状态，指针位移超过 4pt（`DRAG_START_DISTANCE`）
  才发一次 `StartDrag`。以前按下就发，`SC_MOVE` 模态循环会在按钮已松开后才开始/结束，
  点击外部时闪一下系统拖拽框（§11.44）。Windows 上点击已激活窗口，不再补发
  `Focus`/`WindowLevel`（winit 会 `SetWindowPos(SWP_FRAMECHANGED)` 强制重绘），
  Wayland 仍按原样补发。
- **右键菜单用独立 viewport**：菜单画在贴图窗口里时，窗口很矮（如 424×224 的小图）会把菜单
  下半截裁掉，「关闭/销毁」点不到。现在菜单是单独的无边框置顶小窗：按右键位置定位、按显示器
  工作区钳制（Windows 用 `rcWork`，X11 用 xcap 的显示器矩形），窗口大小随内容量出后调整。
  **命中区域只到图片本身**：`PIN_PAD` 阴影留白和 Clear 模式的透明洞不会弹出菜单；首帧窗口
  在 Windows 上创建即可见但放在屏幕外（`SW_SHOWNOACTIVATE`），量完尺寸后只用 `OuterPosition`
  移入，不再发 `Visible(true)`，既避免空白默认窗、也不抢贴图焦点；其他平台仍隐藏测量后显示。
  「缩放」在同一窗口内翻页选择（不再做二级弹层，弹层同样受窗口边界限制）；关闭或选中后把焦点
  还给贴图，Esc/方向键继续可用。Wayland 下无法定位窗口，位置由合成器决定（已知限制）。
  整窗鼠标穿透在菜单打开时**不再**临时清窗口区域：菜单已不在该窗口内，区域保持原状。
  X11 下打开菜单会把贴图临时降为 `Normal`（菜单 `AlwaysOnTop` 才能可靠压住它），
  **所有**收起路径（失焦、Esc、选中菜单项）都必须恢复 `AlwaysOnTop`；漏掉「选中」这条时，
  贴图会永久停在 `Normal`，配合「空白区域：透明 + 鼠标穿透」会出现“点一下洞、贴图被下层窗口盖住”的现象。
  - **整行可点**：行宽按**所有页面**的最长标签统一（`menu_row_width`，含缩放页最长的
    「800% (当前)」），并用 `ui.set_width` 把菜单内容宽度显式固定，每个菜单项用
    `Button::min_size` 撑满。不能只按当前页标签定宽：`ui.separator()` 会按可用宽度撑满，
    而可用宽度就是当前窗口宽度，内容宽度会被锁在上一页、再也缩不回去（缩放页因此
    只剩左半边可点，见 `docs/pitfalls.md` §11.27）。不透明后端不再用固定的
    最小窗口尺寸，根菜单按实测内容尺寸显示，缩放页通过增加控件间距填满同一高度
    （见 `docs/pitfalls.md` §11.54）。
  - **先量尺寸、按最终尺寸画完一帧，再让用户看见**（`MenuShared.painted`）：
    Windows 上窗口创建即 visible 但位置在屏幕外（`with_active(false)` →
    `SW_SHOWNOACTIVATE`），量出内容尺寸后只发 `OuterPosition` 移回锚点，**不再发
    `Visible(true)`**；其他平台仍是隐藏创建 → 量完 → 显式 `Visible(true)`（eframe
    只在创建时应用 builder 的 visible）。不透明交换链（wgpu）在首次 present 前是黑的，
    提前显示会看到黑边逐帧收缩（`docs/pitfalls.md` §11.20）；显式显示还会激活菜单
    窗口（§11.21、§11.43）。
  - **不抢焦点**（`with_active(false)` → `SW_SHOWNOACTIVATE`，并且子类化菜单窗口
    拦 `WM_MOUSEACTIVATE` 返回 `MA_NOACTIVATE`）：菜单窗口被激活会让贴图窗口
    `NCACTIVATE(0)`，DWM 过渡帧闪出原生标题栏白带（§11.21）；只加
    `with_active(false)` 能挡住弹出瞬间，但用户点击菜单时仍会激活它（§11.24）。
    菜单因此永远拿不到焦点，`seen_focus` 恒为 false，「点击外部关闭」由主窗口
    失焦兜底（等两帧，且只从 `painted` 后开始计数）；Esc 关菜单由贴图窗口处理。
  - **窗口样式必须是真正的 `WS_POPUP`**：winit 的 `decorations(false)` 只用自定义
    `WM_NCCALCSIZE` 隐藏非客户区，style 仍带 `WS_CAPTION`，DWM 在激活/失活过渡帧里
    会闪标准标题栏；而且 winit 每次重设 flags（`set_visible` / `set_window_level`…）
    都会把 caption 位加回来。贴图与菜单窗口都在创建时（`HCBT_CREATEWND`）改成
    `WS_POPUP`，并在拿到 HWND 后子类化窗口过程拦 `WM_STYLECHANGING` 持续改写
    （`docs/pitfalls.md` §11.43）。验收：`GetWindowLongPtrW(GWL_STYLE)` 不含
    `WS_CAPTION` / `WS_BORDER`、含 `WS_POPUP`。
  - **系统会在真实点击造成的失活瞬间补画一条标题栏**（§11.45）：即使样式是无边框
    `WS_POPUP`、客户区矩形不变，系统仍会在窗口左上角盖着客户区画一帧经典标题栏
    （标题=窗口标题），下一帧被 egui 重绘盖掉，肉眼就是「闪一下窗口框」。
    窗口过程把 `WM_NCACTIVATE` 的 `lParam` 改成 `-1` 转发并返回 `TRUE`、
    `WM_NCPAINT` 返回 0，同时设置 `DWMWA_NCRENDERING_POLICY = DWMNCRP_DISABLED`、
    `DWMWA_TRANSITIONS_FORCEDISABLED = TRUE`，从绘制源上杜绝这一帧。
    只用程序化 `SetForegroundWindow` 切前台复现不出来，必须由真实点击验证。
  - **尺寸**：根菜单按实测内容尺寸显示，不用固定下限（否则不透明后端会在最后一项
    下面露出窗口底色空白块）；缩放页少一/两行，通过把高度差均摊到控件间距来填满与
    根菜单相同的高度，因此翻页不 resize、不重建交换链，也不会在「返回」下面留空白。
    菜单一律画成直角（`corner_radius(0.0)`）并在窗口内沿用 `rect_stroke(Inside)` 描边：
    `Frame::menu` 的 6pt 圆角描边会在四角留下弧线痕迹，圆角外的 alpha=0 区域在本环境下
    又会被合成成黑色（§11.22、§11.23）；两种后端都先用 `window_fill()` 铺满 viewport。
- **整窗鼠标穿透已移除**：`X` 切换穿透 / `F4` 取消曾按
  「主窗口 `MousePassthrough` + 独立 `deferred viewport` 当退出入口」实现，但那个 148×34pt
  的控制条在实际桌面里经常不出现（XWayland 下位置依赖主窗口 `outer_rect` 的坐标系，
  算出来可能落在屏幕外；Wayland 则完全不能定位），贴图会变成点不到、也退不出来的死窗口。
  因此只保留**洞/间隙**的透明穿透：Windows 用 `SetWindowRgn`，Linux X11/XWayland 用
  XShape 的 `ShapeInput`（不改变窗口自身的可交互性；原生 Wayland 不可用），
  见 4.4 与 `docs/pitfalls.md` §2.3。
- **Close / Destroy**：Esc/双击关闭并进入关闭栈，下一次粘贴按后进先出恢复；
  Shift+Esc 销毁，删除临时图片且不再恢复。`show-images` / `hide-images` / `toggle-images`
  控制全部贴图，隐藏全部不消耗关闭恢复名额。

### 4.5 常驻与热键

- **托盘**：`ksni` 提供 SNI；菜单为截图/贴图/首选项…/打开配置目录/退出；图标自绘
  （白色截图框 + 蓝色贴图框，32/64px ARGB）。热键可改绑后，菜单不再写死键位提示。
  托盘用 `assume_sni_available(true)` 启动：宿主（GNOME 的 AppIndicator 扩展）还没就绪时
  也算启动成功，由 `ksni` 监听 `org.kde.StatusNotifierWatcher` 的 NameOwnerChanged，
  宿主出现即注册、宿主消失再出现会自动重新注册——用户中途启停扩展不需要重启 daemon。
- **首选项**：托盘「首选项…」spawn `preferences` 子进程；模块分纯模型（`draft`：映射/校验/
  恢复默认）、I/O 编排（`actions`：保存、自启即时事务、热键状态文案）与窗口层（`window`）。
  窗口层统一用「标签列 + 控件列」的表单行（`form_row` / `form_hint`：标签列宽
  `LABEL_COLUMN`、文本框宽 `FIELD_*` 常量）；新增字段复用这套行与常量，避免各行控件
  左边缘参差、宽度各异。
  保存原子写 `config.json`，目录字段展开 `~` 并 `create_dir_all`；保存/点击自启都确保
  app id 条目，`autostart` 与 desktop 文件双写、以文件状态为准（详见 4.6）。
- **全局热键**：
  - 配置字段 `snip_hotkey` / `paste_hotkey` / `clipboard_hotkey`，默认 `F1` / `F3` / `Alt+V`；共三个动作，第三项仅在剪贴板历史开启时注册。
    第三动作只调用 `clipboard_history::toggle_panel` 打开/切换面板，不改变截图/贴图路径。
  - 后端由 `hotkey_backend` 选择：`auto`（默认）在 GNOME 上用系统自定义快捷键
    （`gsettings` 的 `custom-keybindings`，命令为 `pin-tool trigger snip|paste`；
    每次 `gsettings` 调用有 2 秒超时并终止挂起子进程，首次超时后 30 秒内快速失败；
    重绑错误会合并进 `hotkeys.json`），
    其他 Wayland 用 `GlobalShortcuts` portal，X11 用 `global-hotkey`（XGrabKey）；
    也可显式指定 `portal` / `gnome-custom`。GNOME 默认不用 portal，是因为 GNOME 50
    的 portal 只按 `NORMAL` 注册，概览/应用网格中不投递。
  - `GlobalShortcuts` portal：非沙箱进程先通过
    `org.freedesktop.host.portal.Registry` 注册 app id（`pin.tool.PinTool`，
    需要同名的桌面条目），否则 GNOME 会以 “An app id is required” 拒绝绑定；
    最终键位以 `BindShortcuts` 返回为准，改键是请求而非保证。
  - `GlobalShortcuts` 会话生命周期：`create_session` 之后的每条失败路径都显式关闭会话；
    首次授权等待上限 180s（对齐抓屏 portal：用户可能停留很久才点「允许」），超时按
    5s→10s→20s→40s→60s 退避重试，连续 6 次后暂停；用户明确拒绝授权不自动重试，
    免得反复弹框。系统结束 Activated 流后同样按该退避重建，会话健康存活 60s 才清零
    失败计数。退出仍只等 portal `Close` 2s（整体约 2.5s），原因写进 `hotkeys.json`。
  - 任意两个动作配成同一个键时按冲突处理：启动时冲突动作各自退回默认键、在 `hotkeys.json`
    各写一条按动作定位的错误；运行期改键撞车则相关动作都保留旧绑定并各写冲突原因。绝不写出
    两条同 accelerator 的 GSD 条目，也不会冲突动作都显示成功。
  - GNOME 自定义快捷键启动失败回退到 portal/X11 时，控制器单独记录「配置期望的后端」：
    同一配置不再重建回退后的会话（避免重复弹授权框）；只有显式改后端或改回
    `gnome-custom`/`auto` 才重新尝试自定义快捷键。
  - X11：`global-hotkey`（XGrabKey）；重绑先注销旧键再注册新键，失败时尝试恢复旧绑定。
  - 守护进程每约 1 秒轮询 `config.json` 元数据，只有热键字段或 `hotkey_backend`
    变化才重绑/重建后端；目录等其它字段修改不触发，避免 Wayland 反复弹授权框。
  - 截图 worker 预热：daemon 启动时/每次截图启动后预先 spawn 一个 `__snip-worker`，
    它阻塞在 stdin 上；F1 只写 `go`。worker 与普通 `snip` 同环境（`PIN_TOOL_DAEMON=1`），
    一次性使用并保持独立进程隔离；预热/写入失败自动回退到正常 spawn。
    预热失败（开机自启早期 fork/exec 偶发失败）会按 0.5s→1s→2s→… 退避重试，
    封顶 10s，直到 worker 入槽或通道里已有 worker；失败原因无条件写 stderr
    （Linux 进 journald），因为开机自启不带 `--debug`。
  - 启动时配置非法则按动作退回默认 F1/F3/Alt+V（关闭剪贴板历史时不处理第三项）；运行期改键非法则保留旧绑定，错误都写进 `hotkeys.json`。
  - `Key` → X11 `Code` 映射返回 `Option`：无法映射的值在注册前形成按动作定位的错误，
    不再回退到 KeyZ/Digit9/F24；注册失败时 `actual` 与文案引用**上一组实际生效**的键位。
  - 首选项在守护进程运行时显示 `hotkeys.json` 的 `updated`（「最近上报：N 分钟前」）；
    是否过旧只看 `pin-tool.lock` 的 flock，不用时间戳判断。
  - 录制受 egui-winit 限制：Linux 不暴露 `Super`、也收不到 `PrintScreen`，界面常驻提示
    “Super 组合请直接输入”，README 记录同一限制。
  - 截图界面内保留 `Enter`、`Esc`、`Ctrl+C`、`Ctrl+S`、`Ctrl+Z/Shift+Z`，另加可改绑的
    「快速保存并复制路径」`Ctrl+B`（配置字段 `quick_save_path_hotkey`，首选项「快捷键」区第三行，写入 `@` 开头的绝对路径纯文本；贴图右键「复制图片路径」使用同一格式，
    复用录制与 `Hotkey` 校验；它是界面内快捷键，不参与守护进程全局热键注册/状态文件）。
    普通选区标注阶段与滚动长图预览都生效，文字编辑器/区域手势打开时与 Ctrl+C/S 一同让路。
    首选项保存时拒绝保留键与当前全局截图/贴图热键冲突；手动改配置的非法/冲突值在截图进程
    启动时回退 `Ctrl+B` 并记日志。贴图窗口不绑定该快捷键，只提供右键「复制图片路径」。
- **单实例**：`fs2` 排他锁；第二个 daemon 直接退出。
- **健壮性**：
  - 托盘宿主（StatusNotifierItem）缺失时只禁用托盘并提示，热键照常工作；
  - 重新编译覆盖二进制后，`current_executable()` 会去掉 ` (deleted)` 后缀回退到新文件；
  - daemon 记录当前截图 PID，截图热键唤起（`SIGUSR1`）、贴图热键贴图（`SIGUSR2`）；
    发送前先比对 `/proc/<pid>/exe` 与 `/proc/self/exe` 确认归属（`platform::owns_pid`），
    waiter 清零与子进程退出之间的 PID 复用窗口不会误伤无关进程——SIGUSR 对陌生进程
    的默认动作是终止，校验不通过宁可丢一次唤起；
  - 覆盖层空闲不再定时轮询：Unix 的 SIGUSR 处理函数只写 self-pipe，唤醒线程读管道后
    `ctx.request_repaint()`；Windows 由截图控制管道线程直接请求重绘。只有失焦重试
    未用完或唤醒通道创建失败时才保留 200ms 定时；
  - **F1 唤回失败的兜底**：GNOME Wayland 的 winit `focus_window()` / `set_visible()`
    是空实现，覆盖层被切走/失焦后无法靠 F1 拉回。覆盖层收到 F1 后等 600ms，焦点
    仍未恢复就置位 `SNIP_RESTART` 并以退出码 `86` 结束；daemon 清 `busy`、等 250ms
    （避免把正在消失的旧窗口抓进底图）后重新 `snip`，用户仍只按一次 F1。正常取消
    退出码为 0，不触发重来；`snip` 直接 CLI 运行（非 daemon 管理）不做此兜底；
  - 命令通道（`daemon.sock`）每个连接一个短命线程：静默客户端只占自己的 2 秒读超时，
    不阻塞后续 `trigger`；
  - 截图被强杀时，贴图通过标记里的 PID 失效自动恢复，不会永久隐藏。
- **开机自启**：默认由首选项管理（点击即时写配置 + XDG autostart 条目）；
  `packaging/` 下的文件仍用于打包/手动安装。

#### 4.5.1 延迟基线（2026-11-23，Windows 3840×2160 / 200%）

- F1 热键 → 覆盖层可见：**241–263 ms**；其中热键 → worker 接手 **0 ms**，
  worker 起步 → 首帧 155–163 ms（抓屏 85–94 ms 与窗口初始化重叠），
  首帧 → 移入屏幕 74–99 ms。
- F3（覆盖层打开）→ 贴图可见：**≈256 ms**；覆盖层处理 F3 **1 ms**，pin spawn 43 ms，
  pin 窗口/GL 114–139 ms，首帧 6 ms。
- 独立 paste（关闭栈恢复）：≈258 ms，仍走 `spawn`，未接截图 worker。
- 历史 `finish history`：Fast PNG 后 **45 ms**（默认压缩约 174 ms；旧版含一次性迁移 202 ms）。
- 空闲 worker 约 **2.3 MB private**，daemon 约 20.7 MB。
- 剩余瓶颈是窗口/GL 初始化与首帧呈现；轮询与信号唤醒已不再是瓶颈。进一步降到
  ~0.1 s 需要预热隐藏窗口（提前建 GL 上下文并画过空帧），本次未做。

### 4.6 首选项与开机自启（双状态）

- **纯模型**：`preferences::draft` 以界面友好类型持有草稿，保留原始字符串以便把未知枚举
  呈现为字段错误；校验不读写文件、不创建目录。`to_config()` 返回按字段定位的错误集合，
  保存步骤再处理 I/O（目录创建、原子写、desktop 条目）。
- **保存**：保存前先用磁盘上的当前 autostart 条目状态同步草稿（窗口可能开着很久，
  期间条目可能被外部增删）→ 校验 → 确保 app id 条目 → 修复已存在但过期的 autostart 条目 →
  创建目录 → 原子写 `config.json`。所有读改写共用稳定的 `config.json.lock`，
  串行化「读取磁盘对象 → 合并已知字段 → 原子替换」；不能只锁目标文件，因为替换会换 inode。
  `screencast_restore_token` 不在界面显示，普通保存始终保留锁内读到的磁盘令牌，
  即使草稿携带 `None` 或旧 `Some` 也不能回滚它；Unix 写入权限为 `0600`。
  portal 抓屏成功后的新令牌同样在锁内只回写 `screencast_restore_token` 一个字段，
  不会拿抓屏开始前的快照整份覆盖；磁盘配置损坏时宁可不写、下次重新授权一次。
  `autostart` 以 desktop 文件实际状态回写。成功后关闭窗口，下一次 snip/paste/pin 生效。
- **开机自启双状态**：`config.json` 的 `autostart` 是持久化记录，
  `~/.config/autostart/pin-tool-autostart.desktop` 是权威状态。打开窗口时文件存在即勾选，
  与配置不一致或 `Exec` 指向其他路径时提示；勾选/取消是独立即时事务：
  重读磁盘配置、只改 `autostart`、先写/删条目再写配置，失败回滚条目与勾选。
  点击不影响窗口草稿，也不被「取消」撤销。
- **app id 条目**：`~/.local/share/applications/pin.tool.PinTool.desktop` 与
  `packaging/pin.tool.PinTool.desktop` 对齐，`NoDisplay=true`；关闭自启时保留，
  因为运行中的 daemon 仍要靠它注册 Wayland 热键。

### 4.7 中文与字体

- UI 文案全中文；启动时从系统字体目录加载 CJK 字体
  （Noto Sans CJK SC / 文泉驿 / 微软雅黑 / 苹方），同时用于 egui 渲染和文字标注离屏光栅化。
- 找不到 CJK 字体时回退内置 DejaVu（仅拉丁字符）。

### 4.8 OCR（扩展）

文字识别（OCR）是本项目扩展，调用智谱 `glm-4.6v-flash`（OpenAI 兼容接口）。

- **入口**：截图工具栏「OCR」（长图模式不显示）与贴图右键「OCR 识别文字」。
- **进程模型**：调用方只把图写成临时 `.pinraw` 再 spawn `__ocr-view`；排队取锁、
  请求、重试、展示、复制全在结果窗进程里。贴图一图一进程，不必引入线程；
  截图浮层也能按既有语义关闭后退出。
- **并发 1**：平台对该免费模型限并发 1，且**成功一次后 1 秒内再发必 429**，所以用
  `runtime/ocr.lock` 做跨进程排他锁（`fs2`，轮询 150ms、最长 120s）。
  成功的时间戳写进锁文件，**下一个**取到锁的进程先补足 1.5s 冷却再发请求；
  单次识别因此不必白等（早先版本在返回前 sleep 1.5s，等于每次多花 1.5s）。
- **重试**：单次 60s 超时；408/429/5xx/连接错误最多 8 次尝试，退避
  2→3→5→8→12→15→20s，总预算 120s；401/402/400 不重试。实测 5 秒间隔连发
  10 次仅成功 2 次，重试是常态。
- **图片**：只发选区；长边 >2048 等比缩小（Lanczos3）；raw RGBA 重新编码 PNG
  （无 EXIF/路径）；base64 >9.5MB 直接失败。调用方把图写成临时 `.pinraw` 再交给
  结果窗；结果窗读入后立即删除（仅内部 spawn 显式传 `--ephemeral`，用户直接调用
  隐藏命令时保留文件），并在内存里保留一份原图供「重新识别」使用，不再读盘。
- **失败诊断**：识别失败时在调用方进程记录阶段、尝试次数、HTTP 状态与错误摘要，
  不记录图片、提示词或密钥；错误文本仍会限制行数后再复制或显示，避免异常长响应拖垮界面。
- **结果窗**：普通窗口、可编辑多行文本；另存为/重新识别/关闭（原「复制」按钮已移除：
  识别成功默认自动复制，编辑后可选中文本按 `Ctrl+C` 复制）；默认自动复制
  （`ocr_auto_copy`）；「另存为」沿用贴图策略（Linux zenity/kdialog/UOS DDE，缺失则落 Quick Save；Linux 对话框在后台线程运行，结果窗保持响应；Windows 保持 UI 线程原生模态框）。
  重新识别会作废旧一代请求：旧线程即使稍后跑完，它的阶段文案与结果也不能写回
  当前窗口；关闭窗口时结果随消息通道丢弃（阻塞中的 HTTP 请求本身无法真正中止）。
- **配置**：`ocr_api_key`、`ocr_base_url`、`ocr_model`、`ocr_auto_copy`（默认智谱）。
  地址允许只写 base，保存时补 `/chat/completions`；`pin-tool config` 对 Key 打码。
  环境变量 `PIN_TOOL_OCR_API_KEY` / `PIN_TOOL_OCR_BASE_URL` / `PIN_TOOL_OCR_MODEL` /
  `PIN_TOOL_OCR_THINKING` 可覆盖，用于换端点或指向本地 OpenAI 兼容视觉服务。
  图片统一以 `data:image/png;base64,…` 发送，兼容智谱 / 阿里云百炼 / Ollama。
- **CLI**：`pin-tool ocr <图片>`，stdout 只有正文，退出码 0/2/3/4/5；
  与界面共用同一套锁与重试。

### 4.6 剪贴板历史（扩展，Linux：UOS 20 / Ubuntu；Windows 10/11）

- **范围**：Linux（UOS 20 / Ubuntu）与 Windows 10/11 提供；macOS 暂不提供。扩展代码独立于
  `snip/`、`pin/`、`capture/` 主链路。仅当 `clipboard_history_enabled` 为真时 daemon 才在启动时
  创建监听线程；配置轮询发现开关变化后约 1 秒内启动或停止线程，关闭时线程退出监听并清理状态文件。
  线程崩溃/失败只写状态文件，不影响托盘、截图与贴图。
- **配置**：`clipboard_hotkey`（默认 `Alt+V`）、`clipboard_history_enabled`（默认 `false`）、
  `clipboard_max_items`（默认 500，校验范围 1–5000）、`clipboard_history_dir`（默认按平台取
  `Dirs::clipboard_history_dir()`；加载时展开 `~`）。首选项「剪贴板历史」区提供功能开关
  （默认关闭；打开并保存后立即生效，配置保留到下次启动；关闭时已有历史保留，CLI 仍可查看或清空）、
  历史目录（绝对路径校验、保存时创建目录）、最大条数、监听状态/错误与清空确认；首选项
  「快捷键」新增第三行并显示 `hotkeys.json` 的 `clipboard.configured/actual/error`。
- **热键与面板开关**：`clipboard_history_enabled=false` 时第三个全局动作不注册（X11 解绑、GNOME 自定义快捷键从列表移除并重置、Wayland portal 只绑定前两个、Windows `UnregisterHotKey`），
  `hotkeys.json.clipboard` 写 `configured` 但 `actual/error` 恒为 `null`；其配置值即使非法或与截图/贴图同键也不参与冲突校验。
  `Alt+V`/托盘/`trigger clipboard` 等打开请求按配置拒绝，不弹面板（`Command::ClipboardHistory` 复核磁盘配置）。
  开关切换经配置轮询触发热键重绑；从关闭切到开启时按新配置建立第三个绑定（非法值按启动规则回退默认键并报错）。
- **事件捕获（Linux）**：`clipboard_history::capture` 连接 X11，要求 XFixes 扩展，对 root 的 `CLIPBOARD`
  做 `select_selection_input`（`SET_SELECTION_OWNER | SELECTION_WINDOW_DESTROY |
  SELECTION_CLIENT_CLOSE`），等待 `XfixesSelectionNotify`（`owner != NONE`）后固定
  延迟 120ms 再读取；空闲时以 200ms 超时 poll 等待 X 连接可读（只做停止检查，不读剪贴板内容，
  不轮询剪贴板）。UOS X11 直接连接 Xorg；Ubuntu GNOME Wayland
  依赖 XWayland 镜像的 `CLIPBOARD`，无 XWayland/无 XFixes 时线程按 2s→30s 可中断退避重试并把
  原因写入 `$XDG_RUNTIME_DIR/pin-tool/clipboard-history.json`（`state` / `error` / `updated` /
  `last_capture`），首选项显示不可用原因；已有历史查看/写回仍可用，不做轮询兜底（轮询会打断输入法）。
- **事件捕获（Windows）**：`clipboard_history::capture_windows` 在独立线程创建隐藏消息窗，
  `AddClipboardFormatListener` 接收 `WM_CLIPBOARDUPDATE`（120ms 延迟后读取，与 Linux 一致），
  使用 `arboard` 读取图片/文本；`ExcludeClipboardContentFromMonitorProcessing` 格式存在时跳过。
  消息循环用 200ms 超时的 `MsgWaitForMultipleObjectsEx` 响应关闭开关；监听线程失败按 2 秒重试并写
  `%LOCALAPPDATA%\pin-tool\runtime\clipboard-history.json`。
- **内容与格式**：只保存 UTF-8 纯文本与静态位图 PNG（`image` 0.25 编码 RGBA）。位图优先于
  文本；空内容跳过；只有空白的文本照常记录。Linux 读取前检查 XFixes `TARGETS` 是否含
  `x-kde-passwordManagerHint`，Windows 检查 `ExcludeClipboardContentFromMonitorProcessing`，命中则跳过整条；未标记应用不保证。
- **容量与去重**：`clipboard_history/store` 默认存于 Linux `$XDG_DATA_HOME/pin-tool/clipboard-history/`、
  Windows `%LOCALAPPDATA%\pin-tool\clipboard-history\`，也可由 `clipboard_history_dir` 指定任意绝对路径
  （`index.json` + `blobs/<sha256>.<ext>`，原子写 0600）。捕获每次读取最新配置并直接把该路径传给
  `add_capture_at`；面板每次显示/重载记录当时目录，读写删除都作用在同一目录；CLI 每次按配置目录打开。
  更换目录只影响之后的读写，不迁移或删除旧目录内容。SHA-256 全局去重（复用 `ureq -> rustls`
  已引入的 `ring`，不新增发布包依赖）：重复内容删除旧元数据
  后插到最新；默认最多 500 条、总容量固定 200MB，超限淘汰最旧并回收未引用内容文件。
  单条上限 50MB：图片超限时若剪贴板同时提供纯链接文本（去空白后单行、≤8KB、`http/https/ftp://`
  开头且无空白）则只记录该链接，否则跳过且不改已有历史。OpenPinTool 自己的复制（截图、OCR、
  复制路径、历史写回）同样被监听并按去重提前。
- **面板**：`clipboard_history::panel` 单实例常驻进程；Linux 用 Unix socket
  `$XDG_RUNTIME_DIR/pin-tool/clipboard-panel.sock`（0600，消息固定 `toggle`），Windows 用命名事件
  `Local\pin-tool-clipboard-panel-<user>-toggle/quit` 控制显隐；关闭只是
  `ViewportCommand::Visible(false)`，再次 `Alt+V` 重新读取索引、清空搜索并选中最新。布局：顶部
  搜索框、左侧列表（新→旧）、右侧预览（文本可选中，图片贴图缩放）、底部条数与快捷键提示。
  搜索大小写不敏感子串匹配（仅匹配列表预览，与 cliphist 一致）；`↑/↓` 与 `Ctrl+P/N` 移动，
  `Enter`/双击写回剪贴板并关闭，`Esc` 关闭；搜索为空时 `Delete` 删除选中项，`Ctrl+Delete` 始终可删。
  写回只调用既有 `clipboard::set_text/set_image`（Linux 仍由长命持有子进程代持，Windows 直接写系统剪贴板），不注入按键。
  文本预览只读取开头 64KiB 前缀并最多展示 5000 字符，避免大文本整条读入；写回文本直接移动字节缓冲。
- **窗口位置**：UOS/X11 使用普通 X11 窗口，按 X11 指针所在 xcap 显示器与 `_NET_WORKAREA` 交集
  居中；通过 `_NET_WM_PID` 找到自身窗口发 `_NET_WM_STATE` 添加
  `_NET_WM_STATE_SKIP_TASKBAR`/`_NET_WM_STATE_SKIP_PAGER`（winit 的 `with_taskbar` 只在 Windows
  生效）。Ubuntu Wayland 下守护进程启动面板时移除 `WAYLAND_DISPLAY`、置
  `XDG_SESSION_TYPE=x11` 与 `PIN_TOOL_XWAYLAND=1` 走 XWayland 以获得定位；关闭时按
  `gsettings` 快照恢复 GNOME 输入源（用户在面板内按过 `Ctrl/Super+Space` 则不恢复）；无
  XWayland 时退回原生 Wayland，位置交给合成器。Windows 使用无边框工具窗口并在鼠标所在
  xcap 显示器居中，`with_taskbar(false)` 使其不进任务栏，显示重试 `ViewportCommand::Focus`。
  Windows 隐藏不移除可见性（`Visible(false)` 后隐藏窗口不再处理重绘，第二次 `Alt+V`
  无法唤醒 update），改为把已映射窗口移出屏幕并用 `SetForegroundWindow` 归还前台窗口。
  关闭请求拦成隐藏，不退出进程。
- **CLI**：`pin-tool clipboard list`（`<id>\t<预览>`，图片预览为 `[[ binary data <size> png WxH ]]`）、
  `decode <id>`（stdout 原始字节）、`delete <id...>`、`clear`。隐藏入口 `__clipboard-panel` 由
  daemon/toggle 启动，直接调用不会依赖外部工具。
- **测试边界**：`store`（含前缀读取/多字节边界） / `hash` / `clipboard`（X11 分块上限） / `is_pure_url` / 热键决策有单元测试；面板、托盘点击、输入法、
  X11 监听与 UOS DDE 窗口层级属于实机手动项（见 `docs/linux-verification.md`），不注入鼠标事件。
  Windows 侧在同一套逻辑上新增 `Win32_System_DataExchange` 剪贴板监听，需在 Win10/11 实机回归。

## 5. 平台差异与延后项

### 5.1 平台差异与取舍

| 冲突点 | 取舍 |
| --- | --- |
| GNOME Wayland 没有“窗口置顶 / 隐藏任务栏”协议 | 默认贴图走 XWayland（可置顶、不占 Dock），代价是 166% 缩放下被重采样；`pin_backend: "wayland"` 可换回原生 1:1 但失去置顶 |
| GNOME 没有跨进程修改窗口层级的能力 | 贴图进程由后台线程轮询 `snip-active` 标记，仅在状态变化时唤醒窗口自行降层/恢复；旧进程需重贴 |
| 原生 Wayland 无法客户端定位窗口 | 贴图默认 XWayland；截图覆盖层使用全屏 surface，按实际尺寸推导坐标 |
| GNOME 禁止无父窗口的静默截图 | 自建 1×1 `xdg_toplevel` 并导出 xdg-foreign 句柄 |
| 常驻守护进程的热键/托盘 | Linux 与 Windows 已实现；macOS 仍可用 CLI。Windows 用 `tray-icon` + `RegisterHotKey`，命令通道为本地命名事件（每动作一个 auto-reset event，固定等待线程接收）；宿主线程用 `MsgWaitForMultipleObjectsEx` 等消息，空闲只保留 1 s 配置轮询 |
| UOS 20 没有 zenity/kdialog/xdg-desktop-portal | 使用 DDE 自带的 D-Bus 文件对话框 `com.deepin.filemanager.filedialog`（不可用时退回 X11 专用 `filedialog_x11`），消息与心跳见 `docs/pitfalls.md` §11.63；Ubuntu GNOME 保持 zenity → kdialog 优先；截图保存按钮先关覆盖层再在无窗口收尾阶段弹框，Linux 下贴图/OCR 在后台线程弹框（Windows 为 UI 线程原生模态框） |
| 全局热键可改绑，但 Wayland 最终键位由 portal/合成器决定 | 应用侧只提交 preferred trigger；界面显示 `hotkeys.json` 的 `actual`，不一致时引导去系统快捷键设置，不修改系统设置；「打开系统快捷键设置」按桌面分派：GNOME → `gnome-control-center keyboard`，KDE → `systemsettings kcm_keys`，其它桌面只显示提示 |
| 荧光笔透明度 | 固定 31%，暂未提供独立的透明度设置 |
| Windows 隐藏窗口后 egui 不再稳定重绘 | 滚动会话把覆盖层缩成 1×1 可见窗口（移到屏幕外）维持事件循环 |
| Ubuntu 不适合滚动截图 | 2026-10-29 移除 Linux 入口与相关实验代码；仅保留 Windows 实现（默认手动滚动，自动滚轮是 `PIN_TOOL_SCROLL_AUTO=1` 的过渡开关） |
| 覆盖层首帧黑闪 | Windows 抓屏线程运行期间窗口先在屏幕外渲染；抓屏完成后等首帧画好再移入屏幕 |
| 抓取时的进度反馈 | 额外 viewport 显示帧数/高度；鼠标穿透、不抢焦点，分层窗口不会被 BitBlt 抓进长图 |
| 整屏抓屏约 1 秒/帧（Linux xcap 实测 0.84s @4608×2592，2026-12-12） | 滚动采样只抓选区（Windows GDI `BitBlt`），并用 40ms 轮询等画面稳定；典型单帧约 0.3–0.5 秒 |

### 5.2 延后 / 不做项

> 界面只保留中文。以下为当前延后或不做的能力，不影响已实现的行为。
> 热键可改绑三个动作（默认 F1/F3/Alt+V，剪贴板历史仅开启时绑定第三项；Linux 与 Windows 均支持），Wayland 最终键位以 portal/合成器返回的实际绑定为准；
> 不做第四个全局热键、每动作多个热键、鼠标/滚轮/多媒体键和全局热键总开关。
> **滚动截图**是本项目扩展；其交互、限制和验证见 4.2.1 与 spec。

按优先级：

1. **窗口/UI 元素自动检测** —— **不做**：Wayland 没有可靠的全局窗口几何来源。
2. **图片分组**（`switch-group`、按组恢复）—— **不做**：当前历史/显示隐藏已够用。
3. **多显示器完善**（Wayland 跨屏、每屏不同 DPI、跨屏贴图定位）—— **不做**：当前只针对单屏场景。
4. **剪贴板富内容**：`paste --html`、纯文本富排版、文件路径贴图 —— 延后。
5. **白板模式**（`whiteboard`）—— **不做**。
6. **打印机输出**（`-o printer`）—— **不做**。
7. **自动保存策略 / 快速保存目录的可配置规则** —— 延后。
8. **多语言 UI** —— **不做**，仅中文。
9. **更新检查** —— **不做**。
10. **图片窗口缩略图模式、Win+左键切换** —— 延后。
11. **光标是否入镜、延迟截图倒计时 UI** —— 延后（当前只有 `--delay N`）。

## 6. 已知限制

- GNOME Wayland 的贴图在 XWayland 模式下会被合成器缩放一次，无法严格 1:1；
  需要原画时切换 `pin_backend: "wayland"`。
- 截图覆盖层在 Wayland 只覆盖 portal 返回的那一路画面，多屏场景受限。
- 截图权限由 portal/权限存储管理；权限被拒时需要重新授权或清理权限记录。
- 滚动截图：仅 Windows 提供入口；默认手动滚动（F3 结束），`PIN_TOOL_SCROLL_AUTO=1` 时才自动
  注入滚轮并在连续 3 帧无新增时结束。Ubuntu 不提供入口。
  Windows 目标窗口提权（UIPI）时会在 HUD 里提示并改为手动滚动；
  Raw Input 应用无法提前识别，会在失败提示里建议手动滚动或以管理员身份重启 pin-tool。
  固定表头/页脚、重复条纹、视频/动画、贴图遮挡抓取区域都会导致
  重复/缺行或停止；持续动画会让稳定帧轮询跑到 0.9 秒上限，抓到的帧仍可能与上一帧错位；
  滚轮步长由系统/应用决定（固定 1 格 = 120），一帧重叠不足会停止拼接；
  长图预览按屏高 80% 等比缩放，超长图会整体变小（没有缩放控件）；
  不做横向长图或窗口直接抓取。
- 贴图与 daemon 的联动依赖运行时目录：Unix 为 `$XDG_RUNTIME_DIR`（缺失时按用户隔离的
  `/tmp/pin-tool-<uid>`），Windows 为 `%LOCALAPPDATA%\pin-tool\runtime`；不同用户互不可见。
- 选区加/减只支持**矩形**（折线/自由绘制是二期）：连续减出的碎片上限 1024 块，超出时拒绝本次操作；
  每次提交的加减都进入统一撤销栈（`Ctrl+Z`，与标注编辑按时间顺序回退）；
  手势内 Esc/右键仍只取消本次操作。
  透明洞在**不支持 alpha 的应用**里粘贴可能显示为黑/白底；OCR 已用白底 flatten 规避，
  需要不透明结果时先贴图再另存。带洞/多块的选区不能滚动截图，也不能拖边缘缩放。
- 旧版本创建的贴图进程不会响应新的降层逻辑。
- 守护进程 Windows 已实现（托盘/热键/本地命令事件/自启）；macOS 的托盘与全局热键尚未实现。
- Windows 版按 Windows 10 的 API 面构建（静态 CRT、导入表审计），但未在 Win10 实机验证；
  贴图窗口会跟随所在显示器实时 `ppp` 重算 1:1 尺寸（0.6.4），抓屏与坐标换算仍只按主屏
  缩放处理。
- Windows Toast 在未安装程序上使用 PowerShell AUMID 回退，来源显示为 Windows PowerShell。
- GNOME 需要 AppIndicator 扩展才显示托盘；扩展缺失时守护进程仍会运行，但只能通过热键操作、用 `kill` 结束。
- Wayland 全局热键的最终键位由 portal/合成器决定，应用侧只能提交请求；`hotkeys.json` 的
  `actual` 是唯一可信的“实际生效值”，界面不会修改 GNOME 系统快捷键设置。
- 开机自启以 `~/.config/autostart/pin-tool-autostart.desktop` 为准；移动/删除二进制后条目会过期，
  首选项只能提示并重写，不会自动追踪安装位置。
- 首选项不做单实例与并发编辑检测；多个窗口保存时后者覆盖前者。

## 7. 验证原则

- `cargo test` 是回归基线，新增修复只增不减；具体通过数留在当次发布的 CHANGELOG
  验证段，不写进本文（否则必然过期）。
- Windows 实机：F1 圈选/标注 → Enter/Ctrl+C/Ctrl+S/F3 → 右键菜单 → 带洞穿透 → 滚动截图；
  涉及 Linux 的改动在 Ubuntu 26.04.1 LTS 上按 X11/Wayland 各走一轮。
- 逐次验证记录属于历史快照；DESIGN 不再复制逐条结果，避免多处不同步：
  - `CHANGELOG.md` 的每个版本条目（验证段只写平台与结论，明细见提交）；
  - 审查/验收报告与历史验证表由维护者在私有归档中保存，不随本仓库分发。

### 仍需实机验收

- 滚动截图：自动滚轮对浏览器/记事本/资源管理器/编辑器生效；管理员窗口、Raw Input 应用
  的失败提示；150%/200% 缩放与双屏；采样期间鼠标不被占用、前台窗口恢复。
- 贴图带洞：点击洞是否落到下层窗口；100% 缩放下棋盘块/点线间距；`--last` 重启后恢复形状。
- 托盘「首选项…」入口、Wayland portal 重绑、Ubuntu X11/Wayland 全流程。

### 关键不变式

- 覆盖层几何：`image_px == rect_pt × ppp`，日志 `zoom=1.00`；
- 导出与预览使用同一套选区/标注几何，导出 PNG 不受 DPI 影响；
- 贴图 1:1 物理像素，透明后端 6pt 阴影、不透明后端 2pt 实色边；
- 滚动只追加、线性相邻、歧义拒绝；策略切换那一轮不计入到底预算。

## 8. 后续路线

延后 / 不做项统一记在 §5.2，这里不重复；已完成的范围见 `CHANGELOG.md`。
本文只记代码层面的候选（均属延后，不影响当前行为）：

1. `pin/mod.rs` 与 `capture/mod.rs` 仍可按窗口/后端细分；当前边界已足够清晰。
2. Unix 侧发信号前已用 `/proc/<pid>/exe` 的 inode 校验归属，但「校验 → kill」之间仍有
   PID 复用窗口（彻底消除需要 pidfd）；命令通道已改为每连接一个短线程，但线程数没有
   上限，同一用户可耗尽 daemon 线程。Windows 侧用本地命名事件，不受这两点影响。
3. 托盘图标的绘制在 Windows 侧仍有两份拷贝（`daemon/tray.rs` 与 `host.rs` 的
   `#[cfg(windows)]` 单元，D11），需在 Windows 环境统一；OCR 结果窗内存与请求体拷贝
   已评估为「保持现状 / 收益不足」。

取舍理由与进度见 [`.scratch/tech-debt/spec.md`](.scratch/tech-debt/spec.md) 与 `issues/`；
那是内部工单，不作为长期事实源。
