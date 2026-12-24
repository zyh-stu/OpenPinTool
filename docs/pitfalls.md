# 踩坑与经验

> 只记「下次还会再踩」的东西：**现象 → 根因 → 规则**。每条都有日志或命令作证；
> 实现细节见 `DESIGN.md`，变更历史见 `CHANGELOG.md`。
> 动 Windows / Linux 平台相关代码（DPI、窗口几何、输入注入、日志、打包）之前先读一遍。
> 2026-12-19 做过一次集中去重与校正（一次性特例）；此后恢复**只追加**，不改历史条目。

## 1. Windows DPI 与窗口几何

### 1.1 `xcap::Monitor::scale_factor()` 在抓屏线程里会偶发返回 1.0

- **现象**：正常截图圈选时底图被放大 2 倍，只能看到左上角；约 10% 的会话，看起来「有概率」。
- **证据**：同一次会话里，主线程和抓屏线程看到不同的 scale：
  ```
  snip: capture job monitors=[x=0 y=0 w=3840 h=2160 scale=Some(2.0) primary=Some(true)] scale=2
  snip: captured image=3840x2160 screen_scale=1 geometry=(0,0,1920,1080) derived_scale=2.00 SCALE-MISMATCH
  snip ui: frame=3 ... screen_rect=[[0 0] - [3840 2160]] ppp=2   ← zoom=0.50，实际放大 2 倍
  ```
- **根因**：覆盖层窗口尺寸按 `图像宽 / Screen::scale` 算；抓屏线程读到 1.0 时窗口变成
  `3840×2160 点`，物理就是 `7680×4320`，底图被拉伸。
- **规则**：窗口尺寸只用「底图物理像素 ÷ **窗口自己的 ppp**」；抓屏阶段报告的 scale 只写日志，
  绝不参与几何计算。`screen.scale` 本身用「图像宽 ÷ 显示器逻辑宽」校正（两次独立测量）。
- **自检**：`snip overlay fit: ok|MISMATCH image=… ppp=… rect=… geometry=… outer=…`。
  不变式：`image_px == rect_pt × ppp`，日志里的 `zoom=` 必须恒为 `1.00`。

### 1.2 `ViewportCommand::Position` 之后，`outer_rect` 还滞后一帧

- **现象**：滚动截图结束后不进入圈选页，只剩任务栏图标，鼠标像被不可见窗口占用。
- **证据**：
  ```
  scroll: show overlay wayland=false geometry=(-16384,-16384,1920,1080)     ← 恢复到屏幕外
  snip overlay fit: ok ... geometry=(0.0, 0.0, 1920.0, 1080.0) outer=Some((-16384.0, -16384.0, ...))
  ```
  `geometry` 是修正后的、正确的；`outer` 是刚发完 Position 的旧值。
- **根因**：把「窗口当前 `outer_rect`」存成恢复几何，而窗口当时还在 `-20000` 附近
  （被系统夹到 `-16384`）。
- **规则**：需要“恢复窗口几何”时，用「我们请求的几何 + 当前 ppp」推导
  （`live_origin / live_image / ppp`），不要读窗口状态；`show_overlay` 还要有
  “几何在屏幕外就回退重算”的兜底。

### 1.3 `SnipApp::new` 阶段拿到的 ppp 不可信

- **证据**：`snip app: new ... ppp=1`，而 `frame=1` 时 `ppp=2`。
- **规则**：创建回调早于首帧的 DPI 传播，**不要在 `new` 里用 ppp 决定尺寸**；
  等窗口显示后的第 2 帧（`update` 的 `pending_move` 阶段）再用。

## 2. 输入注入（滚轮 / 鼠标）

### 2.1 不要长期占用指针

- **现象**：滚动截图期间鼠标被钉在选区中心，结束后还被拽回原位。
- **根因**：`SetCursorPos(center)` 之后一直等到 `PlatformWheel::drop` 才恢复；以及历史上
  `silent_posts` 固定 2 轮就永久切 `SendInput`，与「到底」需要 3 轮无新增的预算重合。
- **规则**：优先 `PostMessage(WM_MOUSEWHEEL)` 投递（完全不碰指针）。`PostMessage` 成功
  不代表目标响应，只有下一帧 `added > 0` 才算生效；「页面没动」与「Post 没生效」分开判定。
  - 从未追加过内容：连续 2 轮无新增才回退到 `SendInput`。
  - 已追加过内容：连续无新增是「到底」预算，不提前回退；第 3 轮确实要切换策略时，
    调用方必须把**切换的那一轮**从 `Stable` 预算中剔除，至少让 `SendInput` 真正执行一次
    （见 §11.42），再按正常阈值判到底。
  - 回退时指针只在**注入的那一瞬间**需要目标点（部分应用用消息坐标做命中测试），
    `SendInput` 之后立刻 `SetCursorPos(old)`；不要在 `Drop` 里恢复。
  - 调试日志保留 `cursor_before=… after=…`，可直接确认还原生效。

### 2.2 不要在用户桌面上注入全局快捷键做自动验证

- **事件**：用脚本注入 `Ctrl+Shift+L`（项目的 debug 入口）触发滚动截图，与用户其他软件冲突。
- **规则**：自动化验证优先靠**日志断言**；必须驱动 UI 时先确认快捷键归谁用，
  或改用命令行参数/环境变量等专属入口。

### 2.3 贴图不要做「整窗鼠标穿透」

- **现象**：贴图右键 / `X` 打开整窗 `MousePassthrough` 后，窗口变成一块点不到、也退不出来的
  死图；退出靠的「退出穿透」悬浮条在不同机器/会话下经常不出现，个别情况下才会冒出来。
  进程本身还活着（主线程在 `ep_poll` 等事件），所以看起来像“挂死”，`kill` daemon 也不会
  影响这个已经独立的贴图进程。
- **根因**：出口依赖一个**额外的 deferred viewport**，它的位置来自主窗口 `outer_rect`
  （XWayland 下与屏幕逻辑坐标口径不一致，可算出屏幕外坐标），Wayland 更是完全没有客户端
  定位协议；而 `MousePassthrough` 一旦生效，主窗口就收不到任何鼠标事件，键盘 `X` 也因
  焦点转移而失效。也就是说：功能可用性取决于“第二个窗口”能否出现，这条链路不可靠。
- **规则**：不要给贴图做整窗鼠标穿透。需要“点到底下的窗口”时，只保留按图像 alpha 挖洞、
  且“退出入口”就是贴图自己的方案（右键菜单随时能切回棋盘蒙板，不依赖第二块窗口）：
  Windows 用 `SetWindowRgn`，Linux X11/XWayland 用 XShape 的 `ShapeInput`（只改命中，
  绘制仍靠 ARGB 透明）；原生 Wayland 没有按像素输入区域的协议，不支持。
  浮层类辅助窗（滚动截图 HUD、采样描边）仍然可以整体穿透：它们没有交互需求，
  也不存在“退不出来”的问题。

## 3. Windows 日志与进程

### 3.1 GUI 子系统进程没有 stderr

- **现象**：`pin-toolw.exe --debug` 只生成 0 字节的 `debug.log`，诊断全丢。
- **根因**：`logging` 只实现了 unix 的 `dup2`；Windows 的 `STD_ERROR_HANDLE` 是 NULL，
  `eprintln!` 直接被丢弃。
- **规则**：Windows 用 `SetStdHandle(STD_ERROR_HANDLE, file)`，并用 `OnceLock<File>`
  让句柄活到进程退出（`SetStdHandle` 不做所有权转移）。
  子进程各自带 `PIN_TOOL_DEBUG` 启动并重新 init，所以句柄不需要继承。
  宿主线程 panic / 子进程启动失败等“按了没反应”的路径，不能只 `eprintln!`：
  必须同时 `debug_log!` + `notify`，否则 GUI 进程里用户什么也看不到。

### 3.2 日志文件要允许其他进程读取

- **现象**：程序运行时 `File.ReadAllText` 报「文件正由另一进程使用」。
- **规则**：Windows 打开日志时显式
  `share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)`，
  否则“边跑边 tail”这种最常见的排查动作会失败。

### 3.3 时间戳统一成本地时间 + 毫秒

- Rust 标准库不带时区：unix 用 `clock_gettime + localtime_r`，Windows 用 `GetLocalTime`，
  输出格式统一 `YYYY-MM-DD HH:MM:SS.mmm`，跨进程/跨平台能直接按列对齐。

### 3.4 运行中的 exe 会锁住构建产物

- **现象**：`cargo build --release` 报
  `failed to remove ...\target\release\pin-toolw.exe`。
- **根因**：daemon 与**每一个贴图窗口**都是同一个 exe 的进程。
- **规则**：重编译/打包前退出 daemon 和全部贴图；临时绕过可用 `--target-dir`，
  但那是第二份产物，不能当正式包，收尾要清理。

### 3.5 不带 feature 的 `cargo build --release` 不会更新 `pin-toolw.exe`

- **现象**：源码改完后 `cargo build --release` 成功，实机跑的却还是旧行为（菜单里仍有已删除的
  「鼠标穿透」）。`pin-tool.exe` 时间是新的，`pin-toolw.exe` 还停在几小时前。
- **根因**：`pin-toolw` 这个 bin 声明了 `required-features = ["windows-gui"]`，默认构建只产出
  控制台入口 `pin-tool.exe`；GUI 入口保持旧文件，`Start-Process pin-toolw.exe` 自然跑旧的。
- **规则**：实机验收/打包前用 `cargo build --release --features windows-gui`，并确认
  `target\release\pin-tool.exe` 与 `pin-toolw.exe` 的 `LastWriteTime` 一致；只看
  “0 errors” 会漏掉这种“构建成功但产物没换”。

## 4. 滚动截图的行为判定

> 行为规格以 `DESIGN.md §4.2.1` 为准；这里只留排查时最常用的日志与阈值。

- 自动滚轮两阶段：先 `PostMessage(WM_MOUSEWHEEL)`（不动光标）；从未追加过内容时连续 2 轮
  无新增回退 `SendInput`，已追加过内容时按 §2.1 / §11.42 的切换轮豁免规则执行。
  日志判定：`scroll: wheel posted target=… pid=…` 表示消息已投递；
  `scroll: wheel post silent N times, switching to SendInput` 表示切换。
  **投递成功不等于目标响应**，仍以 `added` 是否大于 0 为准。
- 找目标的规则：按 Z 序取首个「非本进程、可见、可用、非 `WS_EX_LAYERED|WS_EX_TRANSPARENT`」
  的顶层窗口，再逐层下钻到子窗口。自己的 HUD/覆盖层只带 `WS_EX_TRANSPARENT` 时不能排除，
  必须两个扩展样式同时存在才是穿透层。
- 停止条件：**已追加过内容** → 连续 3 帧无新增 = `Stable`（到底）；
  **一次都没追加过** → 继续下探（连续无新增至少 1.5 秒且 ≥3 帧；整帧连续不变到
  `silent_step_limit=24` 轮）才 `NoProgress`（选区里没有滚动内容，或整块纯色在像素上
  与“到底”不可区分）。手动模式不套用静默/无进展预算，只接受显式结束或硬上限。
- 「滚两次就停」通常不是 bug：选区落在固定背景、图片、固定表头/页脚上，页面滚了但
  选区像素不位移。日志判定：`scroll: finish frames=… appended=0 stop=NoProgress`。
- 会话上限：90 秒 / 20000px；自动模式 600 帧、手动模式 2400 帧；
  「20 秒无任何追加 → `NoProgress`」只适用于自动模式且从未追加过内容。
- 失败提示要指向「选区内容」，不要默认归因于 UIPI/权限。

## 5. 跨平台卫生（保证 Ubuntu 不受影响）

- 只给 Windows 用的 helper 必须 `#[cfg(windows)]`，否则 Linux 构建多出 `dead_code` 警告
  （例：`platform::cursor_position`、`SnipApp::fit_checks` 字段）。
- `cfg!(windows)` 是**运行期常量**，不会剔除代码；要剔除就用 `#[cfg(...)]`。
- 跨平台的可变绑定用 `#[allow(unused_mut)]`（例：`show_overlay` 的几何局部变量）。
- 判断“是否影响 Ubuntu”的三问：
  1. 改动是否落在 `#[cfg(windows)]` 块里？
  2. 共享字段在 Linux 是否恒为 `None/0`（例：`pending_move`）？
  3. 新代码是否只在 Windows-only 的功能路径上可达（例：滚动截图）？

## 6. 验证套路

- 10% 概率的 UI bug：脚本循环 20 次 + 日志解析（`zoom=0.50`）就能稳定复现；
  修复后跑 30 次确认全绿，比“看起来正常了”可靠。
- **Xvfb 里 `xdotool key F1` 触发不了 daemon 的 XGrabKey 全局热键**（2026-11-19）：
  - **现象**：`systemd-run` 在 `Xvfb :99`（无 WM）里起 `pin-tool daemon`，
    `hotkeys.json` 显示 x11 后端 F1/F3 注册成功（`error: null`），但
    `xdotool key F1` / `keydown`+`keyup` 都不产生 `daemon: spawned snip` 日志。
    用 0.3.9 旧二进制对照同样不触发——**环境限制，不是回归**。
  - **规则**：Xvfb 里验证 daemon 的 F1/F3 语义走 `pin-tool trigger snip|paste`
    （同一个 `Command` 通道，等价于 gnome-custom 快捷键的派发路径）。
    鼠标交互（点击/拖拽/滚轮/悬停）一律按 `AGENTS.md` 人工验证，不用自动脚本注入。
- **eframe 子 viewport 的可见性只在创建时应用 builder**（2026-11-21）：
  - **现象**：贴图右键菜单在 Windows 正常、Linux X11 上永远不出现；日志显示
    `menu viewport painted`（内容已画完）却看不到窗口。
  - **根因**：菜单窗口先以 `with_visible(false)` 创建（隐藏测量尺寸），eframe 只在
    **创建窗口**时读取 builder 的 `visible`；之后重建 builder 不会改变已存在窗口。
  - **规则**：需要「先隐藏测量再显示」的 viewport，必须在其首帧画完后显式
    `send_viewport_cmd(ViewportCommand::Visible(true))`；不要依赖重建 builder。
    Windows 的执行顺序不同（屏幕外可见创建，见 §8.4 / §11.20）。
- **X11 下两个 `_NET_WM_STATE_ABOVE` 窗口的堆叠顺序不可靠**（2026-11-21）：
  - **现象**：贴图右键菜单被压在贴图窗口下面（Windows 正常）。
  - **根因**：贴图与菜单都声明 always-on-top，X11 的 WM 不保证后映射者在上；
    `WindowLevel(Normal)` 在菜单打开瞬间也未必立即生效。
  - **规则**：菜单类窗口用 `WM_TRANSIENT_FOR` 指向父窗口（WM 会把 transient 排在
    父窗之上），再按尺寸匹配做一次 `StackMode::ABOVE` 兜底；eframe 子 viewport 的
    标题不落 `WM_NAME`，匹配窗口只能靠「本进程 + 非主窗 + 几何尺寸」，同时校验
    `_NET_WM_PID` 避免改到无关窗口。
- **在日志里输出单一可判定值**：`zoom=`、`SCALE-MISMATCH`、`stop=NoProgress`、
  `cursor_before/after`，下次直接从日志下结论。
- 事件循环是否卡死：看 `snip ui: frame=` 是否递增，而不是看窗口画没画出来。
- 渲染后端：`renderer: ... 使用 Glow/Wgpu`、`renderer: 保留已落地的 wgpu 缓存`、
  `daemon: snip active pid <pid>（spawn=<pid>）` 可直接判断是否发生回退/重拉，
  以及 F1/F3 是否投递到了实际覆盖层进程。
- 保存对话框：`snip: open save dialog default=` → `save dialog: picked <path>` /
  `save dialog: cancelled` / `save dialog: unavailable`；`snip: save dialog unavailable,
  fallback to Quick Save` 表示按 Ctrl+S 默认逻辑落盘。Windows 若出现
  `save dialog: failed: CommDlgExtendedError=2`，说明 winit 退出残留消息未排空（§11.64）；
  UOS 看 `save dialog: DDE ... createDialog` / `对话框失败` 定位 DDE 服务或对象是否可用。
- 「任务栏有图标但看不到窗口」先查 `scroll: show overlay ... geometry=` 是否在屏幕外。
- **长图历史回放用日志判定**：`history: replay tall <n>/<total> (<W>x<H>)` = 进入长图视口；
  `history: replay base ...` = 普通底图；`history: back to live capture tall=true/false` =
  回到当前画面（长图 / 普通）。启动行 `N replayable / M areas` 可确认长图已进入 `,`/`.` 列表。
- 无头/无交互地验收 GUI 路径：`pin-tool capture --out shot.png` 抓的是**合成后的屏幕**
  （覆盖层、贴图、结果窗都在里面），再用图片查看器判断按钮/窗口是否渲染；
  需要点击时优先人工验证；若在 Windows 上必须脚本驱动，先 `SetProcessDpiAwarenessContext(-4)`
  （否则坐标按缩放被虚拟化），并在**同一个脚本进程**里完成“右键 → 点击”，
  中间另起进程会让 egui 因失焦关掉弹出菜单。
- 跨进程行为用进程表断言：`Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -like "*__ocr-view*" }`。
  注意过滤条件会匹配到**当前 PowerShell 自己**（命令行里含同一字符串），必须排除 `$PID`，
  否则脚本会把自己 kill 掉（现象：命令 exit 255、无输出）。
- **Ubuntu 上在 Xvfb 里跑 daemon 会污染真实桌面托盘**：托盘走会话 D-Bus
  （StatusNotifierItem/ksni），跟 X display 无关；`xvfb-run … pin-tool daemon --debug`
  期间用户桌面右上角会多出一个 pin-tool 图标，看起来像"装了两份软件"。
  规则：Xvfb 里只跑不注册托盘的命令（`capture`、`snip`、`ocr`）；确实要验证 daemon 时用
  `dbus-run-session -- xvfb-run … pin-tool daemon` 包一层，结束后 `pkill -f` 掉测试进程，
  再用 `gdbus call --session --dest org.kde.StatusNotifierWatcher --object-path /StatusNotifierWatcher
  --method org.freedesktop.DBus.Properties.Get org.kde.StatusNotifierWatcher RegisteredStatusNotifierItems`
  确认手上只剩真实 daemon 的条目。同理，Xvfb 下 GNOME 自定义快捷键后端读不回键位
  （没有 dconf 会话，`hotkeys.json` 写 `actual: null` + 回读失败），这不是回归。
- **GNOME 托盘宿主（AppIndicator 扩展）会被关掉**：`ubuntu-appindicators@ubuntu.com`
  不在 `org.gnome.shell enabled-extensions` 里时，`org.kde.StatusNotifierWatcher`
  根本不在会话总线上，托盘图标消失。daemon 用 `assume_sni_available(true)` 启动，
  宿主出现后会自己注册（无需重启 daemon），所以恢复只需
  `gnome-extensions enable ubuntu-appindicators@ubuntu.com`；反过来关掉扩展图标会消失、
  再打开会自动回来。排查顺序：`gnome-extensions info ubuntu-appindicators@ubuntu.com`
  看「已启用」→ `gdbus call … NameHasOwner org.kde.StatusNotifierWatcher` 看宿主在不在 →
  最后才看 `RegisteredStatusNotifierItems` 里有没有 `org.kde.StatusNotifierItem-<pid>-1`。
- **UI 自动化前先确认前台窗口归谁**：本机前台常年是 WezTerm / OpenCode，后台进程的
  `SetForegroundWindow` 常被 Windows 拒绝。流程应是：`EnumWindows` 按标题找 HWND →
  `SetWindowPos(HWND_TOPMOST)` + `SetForegroundWindow` → `GetForegroundWindow()` 确认后再注入。
  否则点击/滚轮会落到别的窗口（现象：日志里 `under_cursor` / `pid` 不是目标进程）。
  若有其它常驻置顶窗口盖住目标，`WindowFromPoint` 会返回它——先用 DPI 感知的注入进程确认，
  再决定要不要把目标窗口提到最上层。
- **别用 `WindowFromPoint` 判定「窗口/洞是否可点」**：本机（200% 远程桌面）贴图已满足
  `GetForegroundWindow()==hwnd`、`WS_EX_TOPMOST`、区域 `ok=1`，`WindowFromPoint` 在窗口四角
  和洞中心仍一律返回下面的 WezTerm（与截图里贴图确实在最上层矛盾），根因未定。
  规则：交互可用性用**行为断言**——在目标位置开一个只把 `MouseDown` 写文件的 WinForms 小窗，
  点洞与点图片实体对比：透明穿透时小窗收到 `mousedown`，棋盘蒙板时收不到且贴图菜单打开；
  命中测试 API 的返回值只作参考。
- **实机验收用 GUI 入口**：`pin-tool.exe` 是控制台子系统，`Start-Process` 会带出控制台并抢焦点，
  污染 UI 自动化；滚动截图和 daemon 验收用 `pin-toolw.exe`（必要时重定向 stderr 到文件）。
- **不要全仓 `cargo fmt`**：仓库里还有未按当前 rustfmt 排版的旧文件（`snip/export.rs`、
  `daemon/host.rs` 等），全仓格式化会产生几十行无关 diff、掩盖真实改动。只格式化本次改动的文件：
  `rustfmt --edition 2021 pin-tool/src/xxx.rs`。

## 7. 跨进程锁与限流

### 7.1 `fs2` 的 `try_lock_exclusive` 在 Windows 上报 `ERROR_LOCK_VIOLATION(33)`，不是 `WouldBlock`

- **现象**：OCR 排队时，第二个进程没有显示「排队中」，而是立刻失败：
  `无法锁定 …\runtime\ocr.lock：另一个程序正在使用此文件，进程无法访问。 (os error 33)`。
- **根因**：`is_busy()` 只看 `ErrorKind::WouldBlock / PermissionDenied / Other`；
  Rust 把 `ERROR_LOCK_VIOLATION` 归到「未分类」，于是被当成致命错误。
- **规则**：判断锁争用要同时看 `raw_os_error()`：Windows `33`、Linux/macOS `11/35`（EAGAIN）；
  任何“是不是别人持有锁”的判断都按此白名单，而不是按 `kind()`。
  历史索引锁同理，并且要给等待设上限（5 秒）：超时保留旧索引并报错，不能无限阻塞。

### 7.2 免费视觉模型的 429 是“秒回”，失败率远高于直觉

- **实测**（2026-10-31 14:0x，GLM-4.6V-Flash，5 秒间隔连发 10 次）：成功 2 次，其余
  `HTTP 429 / code 1305`，且失败在 0.21–0.33 s 内返回；成功一次后 1 秒内再发必 429；
  响应头**没有** `Retry-After`。
- **规则**：重试要按指数退避（本项目 2→3→5→8→12→15→20 s，最多 8 次）；
  冷却**别放在返回路径上**：把完成时间写进锁文件，让下一个取锁的进程补等 1.5 s，
  否则每次识别都要多花 1.5 s（踩过一次：实测 2.6 s 里有 1.5 s 是空等）。
  不要把 429 当故障上报，它是这个免费档位的常态。

### 7.3 Windows 上 `std::fs::rename` 可以覆盖；但 `FlushFileBuffers` 要求写句柄

- **现象**：`write_atomic` 曾在 `#[cfg(windows)]` 里先 `remove_file` 再 rename，注释写的是
  「Windows 的 rename 不能覆盖已存在目标文件」。
- **实测**（2026-11-15）：`fs::rename(a, b)` 在 b 已存在时返回 `Ok`——std 内部走
  `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`。先删再改名凭空造出「文件缺失」的窗口，
  崩溃时还会永久丢掉目标文件。
- **另一个坑**：`File::sync_all()` 在 Windows 上等价 `FlushFileBuffers`，**必须有写权限句柄**；
  用 `File::open`（只读）会返回 `ERROR_ACCESS_DENIED`。
- **规则**：原子替换直接 rename，绝不 remove；rename 前要刷盘时用
  `OpenOptions::new().write(true)` 重新打开临时文件再 `sync_all`。

## 8. 矩形几何与轮廓

### 8.1 并集的轮廓追踪：不先切段就会走进无关的环

- **现象**：`snip/region.rs` 的 `boundary_loops` 初版直接对每个块的 4 条边抵消共享边后追环。
  挖洞形状的单测跑了 60 秒还没结束，随后以 `memory allocation of 8589934592 bytes failed`
  崩溃——路径向量一直在增长。
- **根因**：洞的拐角落在相邻块某条边的**中部**（T 型接点），这条边没有被切开，于是从该顶点
  出发的走向不闭合；追环没有消耗边就直接进入另一个环，`while current != start` 永远不成立。
- **规则**：提轮廓前先把每条边切到「所有块的 x/y 边界」组成的网格上，让每个顶点的入度等于出度；
  追环时**边走边消耗边**（而不是走完再删），这样即使遇到斜角相接的病态接点也一定能停。
  轮廓类算法一律用「形状 → 闭合折线」的单测覆盖顶点数与闭合性（矩形 / L 形 / 带洞）。

### 8.2 矩形集合的「合并」不能用两两尝试代替布尔运算

- **现象**：把「重叠 Add 合并成一块」实现成「两两判断并集是否为矩形」时，被包含的矩形
  （例如把洞填满）永远合不上——中间每一步的并集都不是矩形，最终却应该是整块矩形。
- **规则**：并 = 先 `self \ rect`（逐块切分，保证互斥）再并入 `rect`，最后做一次只合并
  「并后仍是矩形」的归一化；被包含/包含两种情况先用覆盖面积短路。`is_single_rect()` 的断言要
  针对最终结果，不能假设一次 `merge` 就能到位。

### 8.3 贴图「洞穿透」：`SetWindowRgn` 用的是客户区物理像素，且必须随缩放重建

- **背景**：Windows 上没有 per-pixel 的输入形状 API，只有整窗 `MousePassthrough`
  和 `SetWindowRgn`。要「洞的点击落到下层窗口」，只能把洞从窗口区域里挖掉
  （`CreateRectRgn` + `CombineRgn(RGN_DIFF)` + `SetWindowRgn`）。
- **现象/坑**：区域坐标是**客户区物理像素**，不是 egui 点；贴图窗口的内容是
  `PIN_PAD + 图片*zoom`，滚轮缩放/缩放菜单、DPI 变化都会改窗口尺寸。用点坐标、
  或者只在切换时算一次，洞的位置就会错开（点穿区域与看到的洞不重合）。
- **规则**：把「图像坐标 → 客户区物理像素」抽成纯函数（`hole_region_rects`）并按
  `GetClientRect` 的尺寸缓存，尺寸变了就重建；`SetWindowRgn` 成功后区域归系统所有，
  不要再 `DeleteObject`；退出穿透模式要 `SetWindowRgn(hwnd, NULL, 1)` 清掉。
  区域包含 `PIN_PAD` 的阴影留白（阴影仍可拖动），只挖图片内部的洞。
- **验收**：`PIN_TOOL_HOLE_CLEAR=1` 让贴图直接以穿透模式启动，日志里有
  `pin: hole region client=(w,h) ppp=… holes=N ok=1`，`ok=0` 表示
  `SetWindowRgn` 失败。

### 8.4 右键菜单必须开在独立窗口：窗口区域和小窗口高度都会剪掉菜单

- **现象**：
  1. 贴图切到「透明穿透」后，右键菜单跨到洞上时被剪掉一半，落在洞里的按钮也点不到。
  2. 后来把菜单留在贴图窗口里、只在打开期间临时清区域，小贴图（例如 424×224）仍会把菜单
     下半截裁掉——`关闭/销毁` 根本点不到（egui 的 popup 不会溢出宿主窗口）。
- **根因**：`SetWindowRgn` 是**整窗**的绘制裁剪 + 命中测试；而 egui 的 `context_menu` 是同一
  窗口里的 popup，高度又受窗口客户区限制。任何“往窗口里画菜单”的方案都绕不开这两条。
- **规则**：右键菜单改用独立 deferred viewport（`show_viewport_deferred`），按右键位置定位、
  按显示器工作区钳制，内容量出后再调窗口大小；菜单打开期间不要为了菜单去清 Windows 的
  `SetWindowRgn` 区域，也不要给菜单做“洞内例外”。独立窗口没有二级弹层的空间，子菜单改成
  同窗口翻页；选中/`Esc` 关闭后把焦点还给贴图。Wayland 没有客户端定位协议，菜单位置只能由
  合成器决定（已知限制）。
- **命中与窗口细节**：
  - 命中区只到图片本身：`PIN_PAD` 阴影留白右键不弹菜单；Clear 模式下透明洞不在 alpha=0
    像素上弹菜单。
  - 菜单显示顺序、不抢焦点、`WS_POPUP`、原生标题栏闪现、直角描边与铺底、不透明后端的尺寸策略：
    分别见 §11.20、§11.21、§11.24、§11.43、§11.45、§11.22、§11.23、§11.54。
  - X11 打开菜单时把贴图临时降为 `Normal`，**所有**收起路径（失焦、Esc、选中项）都必须调用
    `restore_window_level` 恢复 `AlwaysOnTop`（见 §11.26）。
  - 验收：用 424×224 的小贴图右键，菜单应完整显示到窗口下边界之外；日志有
    `pin: menu open anchor=…` + `pin: menu viewport size=…`，选中后 `pin: menu pick …`，
    Esc 关闭是 `pin: menu dismiss escape`。

### 8.5 GDI 截图看不到 egui 窗口：GL 内容不进桌面 DC

- **现象**：`pin-tool snip --area ...` 启动后进程在、`MainWindowTitle` 有值、`debug.log`
  持续打印 `snip ui: frame=N`，但 PowerShell 的 `Graphics.CopyFromScreen` 和
  `BitBlt(SRCCOPY|CAPTUREBLT)` 抓出来只有桌面壁纸；连没有透明样式的首选项窗口也抓不到。
- **根因**：这类会话（远程/无人值守桌面）里 DWM 的合成结果不在 GDI 可读的桌面 DC 上，
  GDI 位图拿不到 GL 渲染的窗口内容；不是程序没画、也不是窗口被藏起来。
- **规则**：不要用 GDI 截图来判定"覆盖层没显示"。要看布局用无窗口测量
  （`egui::Context::run` + 读 `ui.min_rect()`，见 `snip/toolbar.rs` 的
  `normal_mode_adds_a_third_row_and_stays_within_the_screen`）；要看像素则走
  `pin-tool capture`（xcap）或在有真实显示器的机器上确认。

### 8.6 `set_visuals(dark)` 不生效：egui-winit 用系统主题覆盖

- **现象**：`snip/mod.rs` 启动时调用 `ctx.set_visuals(egui::Visuals::dark())`，
  但实机截图里工具栏是**浅色**面板（深色背景、深色图标）。
- **根因**：egui-winit 0.31 把系统主题写进 `RawInput::system_theme`
  （`lib.rs:158`/`419`），egui 每帧按它切换主题样式，`set_visuals` 设置的那份
  会被系统主题对应的样式取代。不是渲染错误，也不是 `set_visuals` 失效。
- **规则**：要固定外观就用 `ctx.options_mut(|o| o.theme_preference = ThemePreference::Dark | Light)`，
  想跟随系统就写 `System`（现在采用这个）。检查界面颜色时先确认系统主题，
  自绘控件（色块、自绘按钮）的颜色必须同时适配深浅两种面板。

## 9. 流程

打包、安装、提交、CHANGELOG 与验证范围等团队约定统一见 `AGENTS.md`，本文不重复。
新增长期有效的日志判定时，同步更新 §6。

## 10. 渲染与云桌面

### 10.1 eframe 的 wgpu 默认没有 dx12 后端

- **现象**：无 GPU 的 Win10 1809 虚拟机里，`PIN_TOOL_RENDERER=wgpu` 报
  `Failed to create wgpu adapter, no suitable adapter found`，但系统明明有 WARP。
- **根因**：eframe 0.31 只为 wgpu 打开了 `metal` / `webgpu` 两个 feature；
  Windows 的 D3D12 后端要自己显式启用。有 Vulkan 驱动的机器会碰巧走 Vulkan，
  掩盖问题；没有 Vulkan 的云桌面就直接失败。
- **规则**：Windows 目标下加
  `wgpu = { version = "24", default-features = false, features = ["dx12"] }`；
  `--debug` 日志同时记录 `backend=` 与 `adapter=`，否则无法判断走了哪条路径。

### 10.2 DX12 交换链不支持透明：贴图窗会露黑边

- **现象**：wgpu 下贴图窗四周出现一圈粗黑框。
- **根因**：`wgpu-hal` 的 DX12 surface 只报告 `CompositeAlphaMode::Opaque`，
  `egui-wgpu` 把 `with_transparent(true)` 降级为不透明合成；原来的 6pt 阴影留白
  直接露出深色底，200% 缩放下就是 12px 黑框。
- **规则**：不透明后端关掉透明、留白缩到整数 2pt（`PIN_PAD_OPAQUE`，避免 1.5pt
  亚像素取整成不等宽黑边）、跳过阴影只留 1px 高光边；透明后端保持 6pt + 阴影不变。
  菜单 viewport 无论后端都要铺窗口底色（见 §11.22 / §11.23）；不透明后端不得用固定
  偏大窗口尺寸（见 §11.54）。

### 10.3 宿主机全局热键会抢走虚拟机里的 F1/F3

- **现象**：虚拟机里 `hotkeys.json` 显示 F1/F3 注册成功，但按 F3 没反应；
  点托盘「贴图」正常。
- **根因**：`RegisterHotKey` 是会话级全局热键，**优先于窗口焦点**。宿主机上
  运行的 pin-tool 或其它截图工具也注册了 F1/F3，按键在进入 VMConnect 之前就被宿主机
  接走，虚拟机收不到。
- **规则**：测试云桌面/虚拟机时，要么改一边的热键（首选项里改），要么退出本机
  的截图工具。这不是程序的 bug；`configured=actual`、`error=null` 只说明注册成功，
  不代表按键能送到目标会话。

### 10.4 PowerShell 5.1 写 config.json 会带 BOM，导致解析失败

- **现象**：用 `Set-Content -Encoding UTF8` 改 `%APPDATA%\pin-tool\config.json`
  后，守护进程日志报 `配置解析失败（expected value at line 1 column 1）`，
  热键回退到默认 F1/F3。
- **根因**：PowerShell 5.1 的 `-Encoding UTF8` 会写 UTF-8 BOM，`serde_json`
  不接受 BOM 开头的 JSON。
- **规则**：脚本改配置用
  `[System.IO.File]::WriteAllText($path, $json, (New-Object System.Text.UTF8Encoding($false)))`，
  或者直接用首选项窗口保存。看到这条日志先检查文件头是不是 `EF BB BF`。

### 10.5 glow 失败重拉后，daemon 的 F1/F3 目标 pid 过期

- **现象**：云桌面第一次截图能看到覆盖层，但同一会话里再按 F1 不唤起、F3 不贴图；
  daemon 日志仍打印 `raise pid ...` / `pin pid ...`，看起来像发送成功。
- **根因**：glow 初始化失败后 `relaunch_with_wgpu` 另起了一个新进程，真正创建窗口
  的是新进程；daemon 的 `SNIP_PID` 仍是 spawn 时的旧 pid。旧进程阻塞在
  `Command::status()`，命名管道线程还在，但 `Action::apply()` 只写旧进程的 atomic，
  egui 主循环已经不存在，命令无人消费。
- **规则**：Windows 控制通道以 `snip-active` 文件里的实际 pid 为准（该文件由真正
  创建覆盖层的进程写入），`SNIP_PID` 只作兜底；日志里看到
  `daemon: snip active pid <pid>（spawn=<pid>）` 说明发生了重拉。

### 10.6 WGL 预检不能证明 egui_glow 一定可用

- **现象**：预检报告 `OpenGL ≥ 2.0`，但某个窗口仍在 GL 版本检查之后失败（透明窗口
  配置、framebuffer config 或着色器编译），于是 `run_native` 回退到 wgpu。
- **根因**：预检只建临时 WGL 上下文读 `GL_VERSION`，不覆盖 glutin 的窗口/像素格式
  选择和 egui_glow 的着色器编译。若每次 daemon 启动都仅凭版本号把 wgpu 缓存改回
  glow，第一个窗口会重复失败一次，重拉后的 F1/F3 问题也会重复出现。
- **规则**：预检只在没有缓存或缓存是 `glow` 时写结果；一旦真实初始化失败把缓存写成
  `wgpu`，不再自动改回 `glow`。要重新尝试 glow 时删除 `runtime/renderer` 或显式
  `PIN_TOOL_RENDERER=glow`。

### 10.7 UOS 20 云桌面 F1 能截图、F3 贴图进程 panic：EGL-on-X11 没有透明配置

- **现象**（2026-12-18，内网 UOS 云桌面，0.7.3）：`F1` 截图覆盖层正常，结束截图时日志里
  `pin: start ... hole_mask=false ephemeral=true` 之后立刻：
  ```
  libEGL warning: DRI2: failed to authenticate
  thread 'main' panicked at .../eframe-0.31.1/src/native/glow_integration.rs:974:61:
  failed to find a matching configuration for creating glutin config
  ```
  F3 没有贴图出现；`glxinfo -B` 显示 Xorg 1.20.4 + Mesa 19.2.6 + llvmpipe，
  `renderer: 检测到旧 Xorg ... 优先使用 EGL`，daemon/贴图子进程继承
  `PIN_TOOL_EGL_FIRST=1`。
- **根因**：截图覆盖层默认 `transparent=false`，而贴图/菜单窗口调用
  `supports_transparent_windows()`；云桌面有合成器时该函数返回 true，贴图窗口构造
  `ViewportBuilder::with_transparent(true)`。eframe 把这个值交给 glutin 的
  `ConfigTemplateBuilder::with_transparency(true)`；在 EGL-on-X11 上 glutin 会按
  XRender alphaMask 过滤配置（`api/egl/config.rs`），旧 Mesa 只暴露无 alpha 的
  native visual，过滤后迭代器为空，eframe 的 picker 直接 `expect` panic。GLX 本可
  提供透明配置，但 UOS 20 的旧 Xorg GLX 会触发 GLXBadContextTag，所以 0.7.x 已自动
  切 EGL。另注意 `xprop -root _NET_WM_CM_S0` 查不到不代表没有合成器：它是 selection
  而不是 root property，必须看 `get_selection_owner`（代码里的检查方式）。
- **规则**：原生 X11 上只要会优先走 EGL（旧 Xorg 自动切换或显式
  `PIN_TOOL_EGL_FIRST=1`），`supports_transparent_windows()` 必须返回 false，
  与无合成器一样走不透明 2pt 等宽细边；透明阴影只在 GLX / Wayland / XWayland 开启。
  判定必须在构建 `ViewportBuilder` 之前可用，不能依赖 `run_native` 里才设置的 env。
  日志判定：`renderer: transparent_windows=false (egl_first=true compositor=...)`。

## 11. 跨进程与平台 API

### 11.1 Windows 热键必须逐动作保存注册结果

- **现象**：一条热键被别的程序占用时，另一条明明注册成功却「按了没反应」；
  之后改配置还报「无法注册」并只能重启 daemon。
- **根因**：`RegisterHotKey` 是两次独立系统调用，旧实现用「两条都成功才保存」的单一
  字段表达结果：成功那条已被系统吞掉，但事件路由不认它；下次重绑又没有旧句柄可解绑，
  于是自己占用自己。
- **规则**：热键状态一律逐动作保存与解绑；事件路由分别判断；`actual` 只写真正注册
  成功的键。重绑先放开所有要换的旧键，再逐个注册，避免 F1↔F3 互换互相抢键。

### 11.2 并行 worktree 不能共享 `CARGO_TARGET_DIR`

- **现象**：多个车道并行 `cargo test` 时，测试条数在 343/345 之间漂移，失败指向
  自己 worktree 里根本不存在的文件；单独重跑又全绿。
- **根因**：不同 worktree 的同一 crate 元数据哈希相同，`target/debug/deps` 下的
  同名测试二进制被并发构建互相覆盖，实际执行的是别的车道的产物。
- **规则**：并行车道各自使用 `<worktree>\pin-tool\target`；必须共享 target 时只能
  串行跑测试。看到「失败文件不在本 worktree」先怀疑产物串线，不要去修那个文件。

### 11.3 `GetDIBits` 前必须把位图移出内存 DC

- **现象**：滚动截图每帧都很慢、日志里没有任何错误；远程桌面/部分驱动必现。
- **根因**：`GetDIBits` 时 bitmap 仍被 `SelectObject` 选入 DC（MSDN 明确禁止），
  驱动返回 0 行，调用方静默回退整屏抓取。
- **规则**：`BitBlt` 之后先 `SelectObject(memory, old)` 还原，再 `GetDIBits`；
  成功/失败路径都要释放 bitmap/DC/屏幕 DC。

### 11.4 `BitBlt` 越界不会报错，只会静默裁剪

- **现象**：区域截图尺寸正确，但右下角是黑块；只有多屏/分辨率变化时出现。
- **根因**：`BitBlt` 对越界部分直接裁掉，位图未初始化区域保持 0。
- **规则**：GDI 快路径先用 `SM_*VIRTUALSCREEN` 校验矩形完全落入虚拟屏；负坐标或越界
  一律走整屏抓取回退，回退分支才有明确报错。

### 11.5 `ScreenToClient` 会就地改写坐标

- **现象**：自动滚动「有时灵有时不灵」，浏览器/编辑器尤其明显。
- **根因**：逐层下钻子窗口时复用同一个 `POINT`，第二轮把上一层的客户区坐标当成
  屏幕坐标再转一次，下钻两层后整体偏移顶层窗口原点。
- **规则**：每一轮都从原始屏幕坐标重新拷贝再 `ScreenToClient`。

### 11.6 `canonicalize` 与 `read_dir` 的路径口径必须统一

- **现象**：Windows 上贴图关闭 3 天后无法恢复，日志显示临时图被回收；关闭栈记录还在。
- **根因**：`canonicalize` 产出 `\\?\C:\...`，而 `read_dir().path()` 是 `C:\...`；
  `keep.contains()` 逐字节比较永远不相等，仍被引用的临时图被当孤儿删除。
- **规则**：任何跨进程/跨 API 比较的路径，落盘与取用都经过
  `pin::spec::normalize_path`；新增路径字段时先问「会不会和 canonicalize/read_dir 的结果比」。

### 11.7 `extern "C"` 回调里不能再次 `borrow_mut`

- **现象**：Linux ScreenCast 回退路径偶发进程直接消失，没有 Rust backtrace。
- **根因**：`if let Err(..) = state.borrow_mut()... { state.borrow_mut()... }` 中第一个
  `RefMut` 活到 if-let 块尾，第二次借用 panic；panic 从 `extern "C"` 入口展开变成 abort。
- **规则**：先取 `parse` 结果、显式结束借用，再单独 `borrow_mut` 写错误字段。

### 11.8 关闭栈并发恢复必须用 `remove_file` 仲裁

- **现象**：连按两次贴图键，同一张关闭图恢复成两个窗口，销毁其中一个后另一个变破图。
- **根因**：两个进程都先 `remove_file`（忽略结果）再 `is_file()`，都能通过检查。
- **规则**：只有 `remove_file` 成功的调用者才有权恢复；失败者跳过该记录。
  单测里不要把 `set_readonly` 当成“抢占失败”的可靠构造，抽纯函数直接测仲裁。

### 11.9 `cmd /C` 会重新解析整段命令文本

- **现象**：Windows 上「打开保存目录」闪黑框；路径含 `&` 时打开失败或执行了半截命令。
- **根因**：`Command::arg` 按 `CommandLineToArgvW` 规则转义，拼出的 argv 又被 `cmd`
  当命令文本二次解析；引号内的 `^` 是字面量，反而会改错路径。
- **规则**：用 `CommandExt::raw_arg` 拼 `start "" "<path>"`，路径统一包一层双引号，
  不要再加 `^`；同时加 `CREATE_NO_WINDOW` 避免控制台闪窗。残余限制：`%NAME%`
  在引号内仍会展开，彻底规避需 `ShellExecuteW`。

### 11.10 `monitors.xml` 会保留多份 `<configuration>`

- **现象**：Wayland 分数缩放机器上贴图位置偏移，读到的缩放像是「上一块屏/上一次布局」。
- **根因**：文件长期保留多份配置且通常不写 `is-active`；当前 Wayland 布局的特征是
  `<layoutmode>logical</layoutmode>`，取第一个 `<scale>` 会读到过期布局。
- **规则**：优先 active 的 `<logicalmonitor>`，其次 logical layout 的 configuration；
  缩放统一校验 0.5–5.0。

### 11.11 Windows 上 `is_file()` 可能因独占打开返回 false

- **现象**：`history clear` 对正被看图程序占用的底图静默跳过，仍打印「已清空」。
- **根因**：`is_file()` 会重新打开文件，独占共享模式下返回 false；删除本身也会失败。
- **规则**：目录清理用 `DirEntry::file_type()` 判类型，删除失败要计数上报；隐私相关
  命令不能假报成功，失败必须非零退出。

### 11.12 UI 线程上的建窗/线程回收必须有界

- **现象**：描边窗建窗失败时滚动截图界面每帧冻结约 2 秒，后台还在滚；关闭时也可能卡死。
- **根因**：`update()` 里同步等建窗结果，`Drop` 里裸 `join()`；两者都没有超时。
- **规则**：`update` 中触发的窗口/线程创建一律「spawn 后异步收结果 + 有界重试」；
  `Drop` 用 `is_finished()` 轮询 + 超时 detach，绝不无限期 `join()`。

### 11.13 `snip-active` 只能由截图覆盖层认领

- **现象**：glow 失败重拉后，贴图全部自己隐藏；或重拉窗口内 F1/F3 静默失效。
- **根因**：`run_native` 被截图/贴图/首选项/OCR 共用；若每个窗口重拉都写
  `snip-active`，贴图会误以为正在截图；不写又会让 daemon 发给无事件循环的父进程。
- **规则**：只有截图命令在 `run_native` 前显式 `mark_snip_overlay()`；重拉时父进程
  用 `SnipActive::adopt(child_pid)` 提前写子进程 pid，且 `Drop` 只删内容等于自身 pid
  的标记。

### 11.14 合并配置时先清理 serde 别名键

- **现象**：加了“保留未知字段”后，保存一次配置，下次加载报 `duplicate field`，整份配置
  退回默认值。
- **根因**：磁盘还留着旧名 `hotkey_snip`，本次又写出了新名 `snip_hotkey`；serde 把两者
  都当同一字段，重复即失败。
- **规则**：以磁盘 JSON 为基底合并前，先删除所有已知别名（`LEGACY_FIELD_NAMES`）；
  新增 serde 别名时同步维护该列表。

### 11.15 `GetSaveFileNameW` 只填完整路径不保证初始目录

- **现象**：Windows「另存为」首次打开落在上次使用的目录甚至“文档”，而不是 Quick Save。
- **根因**：Explorer 样式对话框会优先使用系统记忆的目录；`lpstrFile` 里的目录不保证生效。
- **规则**：同时设置 `lpstrInitialDir` 为默认路径父目录；该调用是同步模态，会阻塞
  egui 事件循环，这是原生对话框的预期语义。

### 11.16 固定底栏检测必须保守

- **现象**：滚动长图把页面底部输入框/页脚逐帧烙进去，遮住真实内容。
- **根因**：追加区间永远包含帧底行；固定表头能被重叠跳过，固定底栏不能。
- **规则**：只在「连续两帧底部相同 + 条带有纹理 + 与上一行有可见边界 + 高度 4–16px」
  同时成立时剔除；匹配与验证阶段也排除底栏。空白行距、纯色条带、超长条带保持原行为，
  宁可重复也不误删正文。

### 11.17 调试转储不能阻塞采样线程

- **现象**：开启 `SCROLL_DUMP` 后滚动截图明显变慢，settle 计时也被扭曲。
- **根因**：每帧在采样线程同步 `image.save` 全尺寸 PNG，最多 600 帧且无上限。
- **规则**：转储限帧/限字节（前 30 帧 + 最后一帧、约 96MB），编码放独立线程 +
  有界队列；队列满只丢转储帧并计数，采样线程绝不阻塞。

### 11.18 HKCU Run 键可能不存在

- **现象**：精简系统/清理工具删掉 `Run` 键后，勾选开机自启永远失败且不自愈。
- **根因**：写路径也用 `open_subkey`，键不存在就直接报错。
- **规则**：写路径用 `create_subkey`；读/删除仍只打开，不为了读或删而创建空键。

### 11.19 日志轮转只做 best-effort，归档数量必须有上限

- **现象**：长期 `--debug` 后 `debug.log` 涨到几百 MB；改成唯一归档名后旁边出现大量
  `debug.log.archive-*`，只增不删，磁盘持续增长。
- **根因**：固定 append 无上限；多进程同时持有句柄时 `rename` 到 `.1` 可能失败，只能用
  唯一名；唯一归档若不计份数就会每 8MB 永久多一个文件。
- **规则**：超过 8MB 尝试轮转为 `.1`，失败则改用带固定前缀的唯一归档名
  （`debug.log.archive-…`）继续写；轮转失败不能丢日志或阻断启动。轮转后清理超出保留
  份数（本项目 3 份）的最旧归档，`.1` 保持不动；删除失败静默，但数量必须有界。

### 11.20 菜单 viewport 首帧可见会露出黑色交换链

- **现象**：Windows 上右键贴图，菜单弹出的过程中右边和下边有一块黑色，等菜单尺寸
  稳定下来就消失；高速 `BitBlt` 连拍能看到黑块包围盒从大矩形逐步收缩到菜单矩形。
- **根因**：右键菜单开在独立的 deferred viewport，首帧还不知道内容尺寸，用
  `MENU_EST_SIZE`（230×170pt）开窗；`ViewportBuilder` 默认 `visible = true`，而
  wgpu(D3D12) 的交换链不透明、egui 清屏色是 `[0,0,0,0]`，窗口在第一次 present
  **之前**就已经被 DWM 显示，估算尺寸里多出来的区域全是黑。第一帧量出真实尺寸后
  主循环下一帧才把窗口 resize 到真实尺寸，于是黑块随 resize 逐帧收缩。
  `window_fill()` 只能盖住已绘制的帧，盖不住首帧显示与每次 resize 的间隙；eframe 的
  「首帧隐藏」只对 root viewport 生效。
- **规则**：必须先拿到最终尺寸、按该尺寸画完一帧，再让用户看见；判断画完要用
  `ctx.screen_rect().size()` 与实测尺寸比较，不能只看 `size.is_some()`。
  - Windows：创建时就 visible，但位置放在屏幕外，`with_active(false)` 走
    `SW_SHOWNOACTIVATE`；量完尺寸并画完一帧后只用 `OuterPosition` 移回锚点，
    **不要再发 `Visible(true)`**（显式显示会激活菜单、让贴图 `NCACTIVATE(0)` 闪白带，
    见 §8.4 / §11.21 / §11.24）。
  - 其他平台：隐藏创建（`with_visible(false)`），量出真实尺寸并画完一帧后显式
    `Visible(true)`（eframe 只在创建时应用 builder 的 visible）。
  - 可见后不要 resize：不透明后端也不再用固定偏大的最小窗口尺寸（旧 `MENU_MIN_SIZE`
    已删除）；根菜单用实测尺寸，缩放页把少掉的行数均摊到控件间距，撑满同一高度
    （见 §11.54）。glow/wgpu 两种后端都要铺窗口底色（见 §11.22）。

### 11.21 菜单窗口抢焦点会让贴图闪出 Windows 原生标题栏

- **现象**：右键贴图，贴图窗口会闪几帧 Win11 原生窗口框（顶部整条纯白边），
  用户最初只在「空白区域：透明 + 鼠标穿透」模式下注意到；高速 `BitBlt` 连拍
  复核发现棋盘蒙板模式的过渡帧**完全一样**（y=24–72 整窗宽度纯白
  `(255,255,255)`，绿色内容整体下移约 42 物理像素，持续 3–4 帧后恢复）。
- **根因**：初判指向 `SetWindowRgn` + winit 无边框窗口残留的
  `WS_CAPTION | WS_BORDER`，但控制变量实验推翻了它。把时间与日志对齐后，白色带
  出现在菜单 viewport 显示 / 贴图窗口 `WM_NCACTIVATE(0)` 前后：菜单窗口默认
  `active = true`，一显示就抢走焦点，DWM 在激活切换的过渡帧里按「带标准标题栏」
  的布局合成贴图窗口。消息钩子显示过渡期间没有 `WM_NCCALCSIZE` / `WM_NCPAINT`，
  只有激活切换与 `WINDOWPOS`，说明不是应用画的。**创建后把 `GWL_STYLE` 改成
  `WS_POPUP` 实测无效**：DWM 已缓存创建时的 frame，`SWP_FRAMECHANGED` 清不掉
  （正确做法是创建前钩住，见 §11.43）。
- **规则**：临时菜单类 viewport 一律 `.with_active(false)`；不要靠创建后改窗口样式
  去擦 DWM 缓存。代价是菜单窗口从未被激活时 `viewport().focused` 一直是 false，
  `seen_focus` 永不置位，「右键后直接点外部」关不掉菜单，必须用**主窗口失焦**兜底关闭，
  且只在菜单已显示（`painted`）后计数；点击菜单仍会激活它，需再加 §11.24 的
  `WM_MOUSEACTIVATE` 子类化。判定这类闪现必须用穿透 + 蒙板两种模式做同样的高速连拍
  对照并统计顶部条带颜色，肉眼看稳定帧或只凭「哪个模式更容易注意到」都会误判根因。

### 11.22 圆角菜单四角露出黑色直角

- **现象**：贴图右键弹出的白色圆角菜单，四个角各有一小块纯黑 `(0,0,0)` 直角，
  看起来像菜单贴在黑色方块上。
- **根因**：`Frame::menu` 是 6pt 圆角，四角不画任何东西，保持 egui 的清屏色
  `[0,0,0,0]`；而菜单 viewport 的窗口本身是直角矩形。原代码只在
  `!supports_transparent_windows()`（wgpu 不透明交换链）时才用 `window_fill()`
  铺满整个 viewport，注释假定透明后端（glow）的四角会透出下层。实测 Glow 下
  四个角各有 12/15×15 物理像素为纯黑：透明窗口的 alpha=0 区域在这套 DWM /
  远程桌面环境下被合成成黑色，并没有透出下层。
- **规则**：菜单 viewport **无论后端都铺满 `window_fill()`**；不要保留按
  `supports_transparent_windows()` 分支的铺底逻辑，也不要依赖「alpha=0 会自动透出下层」。
  仅铺底还不够——圆角描边仍可见，见 §11.23。验证：枚举菜单窗口矩形，四角各取
  15×15 物理像素统计颜色，纯黑像素必须为 0；Glow 与 wgpu 两个后端都要测。

### 11.23 圆角菜单补平四角后仍看得到圆角痕迹

- **现象**：按 §11.22 铺满 viewport 后黑色没了，但菜单四角仍能看到一段浅灰弧线：
  边框沿 6pt 圆角弯进来，弧线与窗口直角之间是一块与菜单同色却没有边框的区域。
- **根因**：`Frame::menu` 的**描边**跟着圆角走；铺底只改变了圆角外的颜色，弧线
  本身仍在。
- **规则**：菜单 viewport 一律画直角——`Frame::menu` 的 `corner_radius(0.0)`、
  `stroke(Stroke::NONE)`，边框改用 `rect_stroke(..., StrokeKind::Inside)` 画在
  窗口内沿（居中描边落在窗口边界上会被裁掉一半）。不要再靠铺底色「盖住」圆角，
  也不要保留 `Frame::menu` 自带描边。验证：截图取菜单四角各 15×15 像素放大，
  四角必须是直角边框，弧线像素为 0。

### 11.24 点击菜单窗口仍会激活它，贴图再闪一次原生标题栏

- **现象**：`with_active(false)` 之后右键弹出不再闪，但点击菜单（包括点菜单项）
  时贴图窗口仍会 `NCACTIVATE(0)`，连拍顶部条带 `topband` 2501→4368、持续 3 帧。
- **根因**：`with_active(false)` 只影响创建/显示走的 `SW_SHOWNOACTIVATE`。菜单窗口
  没有「不可激活」属性，之后任意一次客户区点击都会让它成为前台窗口、贴图失焦。
- **无效尝试**：外部脚本给菜单窗口 `SetWindowLongPtrW(GWL_EXSTYLE, |
  WS_EX_NOACTIVATE)` + `SetWindowPos(SWP_FRAMECHANGED)`，再点击，贴图**照旧**
  `NCACTIVATE(0)`，前台窗口仍是菜单——`WS_EX_NOACTIVATE` 只在创建时设置才生效
  （文档也只承诺 "created with this style"），创建后改样式无效；而 eframe 的
  `ViewportBuilder` 不暴露扩展样式，无法从创建参数下手。
- **规则**：窗口创建后子类化（`SetWindowLongPtrW(GWLP_WNDPROC)`），拦
  `WM_MOUSEACTIVATE` 返回 `MA_NOACTIVATE`：窗口不被激活，但鼠标消息照常投递
  （`MA_NOACTIVATE` 不吞消息，`MA_NOACTIVATEANDEAT` 才会）。菜单每次打开都换新的
  viewport id → 新 HWND，用 `PinApp::menu_noactivate_applied` 门控并在每帧重试，
  直到按标题 `pin-tool-pin-menu` 找到窗口。验证方式：打开菜单后点菜单项，调试
  日志里既要有 `pin: menu pick ...`，又**不能**出现 `pinmsg: NCACTIVATE wparam=0`，
  且 `GetForegroundWindow()` 仍是贴图窗口（标题「贴图」）。

### 11.25 截图收尾期间连按 F3 会多贴一张「普通透明贴图」

- **现象**：圈选后减去一块区域，快速连按 F3（实测 0.61s 内 6 连击），除正确的一张
  「空白区域：棋盘蒙板」外还多出一张：洞透明、点击不可穿透、右键菜单认成普通贴图。
- **根因**：daemon 的 `route()` 用 `busy` 区分「截图中的 F3 → SIGUSR2」与「空闲 F3 →
  paste」，而 `busy` 要等截图子进程退出才清零。覆盖层从收到 F3 到退出要做导出/复制/
  spawn 贴图/关窗，实测连击里有一下落在这段之后 70ms；它看到 `busy=false` 就直接走
  `paste`。剪贴板路径不带洞标记（`hole_mask=false`），所以外观和右键菜单都退化；
  关闭栈有记录时则会把旧贴图恢复出来。
- **规则**：把「截图中的 F3 + 覆盖层退出后仍在连按的 F3」当一次手势。daemon 用滑动
  窗口（500ms）记 `snip_tail`，并同时记录截图进程**真实退出时刻**（先记退出再清 busy，
  否则主循环能读到「空闲 + 旧退出时间」）；窗口内 F3 只写日志、不贴图。判定抽成
  `PasteGate::decide`，才能用合成时间戳做单测。验证方式：`debug.log` 里连击应全部是
  `daemon: 忽略贴图触发：截图退出后的同一串 F3`，且只出现一次 `pin: spawn`。

### 11.26 菜单选中项后贴图丢置顶，点透明洞会被下层窗口盖住

- **现象**：右键菜单选「空白区域：透明 + 鼠标穿透」后点洞，点击穿透正常，但贴图随后被
  下层窗口盖住，看起来“贴图没了”。进程仍存活，`xwininfo` 仍是 `Map State: IsViewable`。
- **根因**：X11 下打开菜单会把贴图临时降为 `Normal`（菜单窗口 `AlwaysOnTop` 才能可靠
  压住贴图），恢复置顶只写在 `close_menu`。而「选中菜单项」走 `poll_menu` 的另一条
  路径（`self.menu = None` → `run_menu_action`），从不调用 `close_menu`，贴图就永久停在
  `Normal`。日志判据：有 `pin: menu pick …` 却没有 `pin: menu closed by pin`。
- **规则**：降层/升层必须成对，并把恢复抽成一个函数（`restore_window_level`）供**所有**
  收起路径（失焦、Esc、选中项）调用。排查时先用 `xprop -id <pin> _NET_WM_STATE` 看
  `_NET_WM_STATE_ABOVE` 是否丢失，再用 `xwininfo -id <pin>` 确认窗口只是被盖住而不是
  进程退出。验证方式：选完任意菜单项后 `_NET_WM_STATE` 必须仍含 `ABOVE`，再点洞贴图
  仍在最上层。

### 11.27 缩放页只剩左半边可点（分隔线把内容宽度锁住）

- **现象**：菜单项改成整行可点后，根页正常，但缩放页（50%/100%/150%/200%/返回）
  只有左边一半能点、悬停高亮也只有左半边。
- **根因**：行宽按「当前页最长标签」算，缩放页标签短，内容本应更窄；但
  `ui.separator()` 在真实布局里按 `ui.available_size_before_wrap()` 撑满，而这里的
  可用宽度就是**当前窗口宽度**（上一帧定下的），于是内容宽度被锁住、窗口缩不回去；
  行宽仍是按标签算出的短宽度 → 右侧一半点不到。
- **规则**：菜单内容宽度必须由标签自己算定并显式固定（`ui.set_width(宽度)`），
  不要依赖分隔线/可用宽度反向决定；宽度取**所有页面**最长标签（含「800% (当前)」
  这种最长形式）。不透明后端也不再使用固定最小尺寸（见 §11.54），行宽直接取标签
  算出的内容宽度。验证方式：进入缩放页后点任意一行最右端，应命中该项；窗口宽度与
  根页一致，高度由行距均摊保持相同（不再 resize）。

### 11.28 导出卡死：光栅化按「包围盒像素 × 线段数」放大

- **现象**：全屏自由笔迹或长马赛克按 Enter / Ctrl+C 后窗口无响应数秒到数十秒；
  小选区、直线、矩形都正常。
- **根因**：`stroke_polyline` / `mosaic_stroke` 对整条笔迹的联合包围盒逐像素遍历
  全部线段求最小距离，复杂度是 `O(包围盒像素 × 线段数)`；4K 全屏 500 点约 19s
  （实测 2048²、500 点 release 约 9s）。
- **规则**：按每个线段自己的 capsule 包围盒扫描，复杂度降到 `O(各段 capsule 面积之和)`。
  不透明颜色重复覆盖是幂等的，可直接逐段写；半透明（荧光笔）必须用条带 mask 去重，
  保证每个像素只 blend 一次，才能与旧输出**逐字节一致**。回归测试见
  `model/raster.rs::equivalence_tests`（用旧实现原样副本做逐字节对比）。
- **附带教训**：`imageops::crop_imm(..).to_image()` 内部是逐像素 `get/pixel`（4K 约
  23ms），只按行 `copy_from_slice` 约 6ms；整图正好是一块纹理时直接借用原图。
  同理，扫描百万级像素的 alpha/颜色时不要用 `get_pixel` 逐点读。

### 11.29 只改了一侧平台分支：Windows 全绿，Ubuntu 编译失败

- **现象**：`cargo test` 在 Windows 478 项全过；换到 Linux 目标直接
  `error[E0308]`：`daemon/tray.rs` 把 `ksni::Icon` 的 `i32` 尺寸传给
  `brand::argb(u32)`。
- **根因**：图标改动同时改了 `brand::argb` 的签名和 `cfg(target_os = "linux")` 的
  调用方，但 Windows 不编译这段代码，CI/本地测试发现不了；Ubuntu 侧自上次改动后
  没有重新编译过。
- **规则**：任何签名变更或 `cfg(unix)` / `cfg(linux)` / `cfg(windows)` 分支改动，
  必须在**两个目标**各编译一次。低成本做法：在独立 Ubuntu 26.04.1 环境跑
  `cargo test`（并行车道各自用独立 `CARGO_TARGET_DIR`，见 §11.2）；
  这能覆盖编译与共享单测，但窗口/输入/抓屏行为仍需真实会话验证。

### 11.30 Win32 消息循环从 `sleep` 轮询改成 `MsgWait` 时，停止必须用事件唤醒

- **现象**：daemon 宿主线程原来 `sleep(5ms)` 再 `PeekMessage`，看起来是 5 ms，
  实际受系统时钟粒度影响约 15.6 ms；直接改成 `MsgWaitForMultipleObjectsEx`
  后，如果 `shutdown` 只置 `AtomicBool`，线程要等满 1 s 超时才退出。
- **根因**：`MsgWait` 只对“消息到达”和“等待句柄置位”敏感；原子变量不是等待句柄。
  另一个容易踩的坑是在 `Drop` 里先锁住控制 `Mutex` 再 `join`，线程醒来抢同一把锁
  会直接死锁。
- **规则**：阻塞等待必须配一个可 `SetEvent` 的停止句柄（`CreateEventW` 手动复位）；
  `shutdown` 顺序固定为 **置位原子 → SetEvent → join → CloseHandle**；`Drop` 里
  唤醒线程后必须先释放控制锁再 `join`。事件创建失败时要退回“只等消息 + 超时”，
  保证功能可用。

### 11.31 去掉“兜底定时重绘”前，先审计依赖帧推进的状态

- **现象**：覆盖层从每 200 ms 定时重绘改为事件唤醒后，Windows 上按 F1 偶尔看不到
  覆盖层，或要等很久才出现。
- **根因**：周期重绘除了唤醒信号，还**隐式推进**了多帧状态机：`pending_move`
  （屏幕外画首帧、第二帧移入屏幕）、`fit_checks`（前几帧校正窗口尺寸）、失焦重试
  等。删掉定时器后这些状态没有别的唤醒源，窗口会停在屏幕外/旧尺寸。
- **规则**：移除任何兜底定时前，先搜 `request_repaint_after` 周边所有“按帧/按时间
  推进”的字段；需要下一帧的地方显式 `ctx.request_repaint()`，需要时间的保留条件
  定时。验证方式：Windows 抓屏线程 + 屏幕外首帧路径下，F1 必须在首帧后的下一帧
  移入屏幕；Ubuntu 同时验证失焦重试与 SIGUSR 唤醒。

### 11.32 Wayland 下 `focus_window()` / `set_visible()` 是空实现

- **现象**：截图覆盖层被切到别的工作区或失去焦点后，再按 F1 完全没有反应；日志里
  只有 `F1 while snipping -> raise pid ...` 和 `raise requested`，没有新截图，也没有
  任何可见窗口。覆盖层进程一直存活，daemon 的 `busy` 永远为真。
- **根因**：GNOME Wayland 下 winit 的 `Window::focus_window()` 与
  `Window::set_visible()` 都是空实现（源码注释为 “Not possible on Wayland”）。
  应用既不能自己聚焦，也不能跨工作区置顶；`ViewportCommand::Focus/Visible` 全部
  无效。旧逻辑把“再按一次 F1”当成万能恢复手段，但 Wayland 上只能通知一个看不见
  的进程。
- **规则**：Wayland 的“唤回”只能是 best-effort。收到 F1 后设一个 600 ms 宽限期；
  仍未获得焦点就以专用退出码结束当前覆盖层，由 daemon 清 `busy`、等合成器收走旧
  窗口（250 ms）后重新抓当前屏幕。正常取消必须用不同退出码，避免 Esc 触发重开。
  验证方式：用任何会抢焦点的窗口（如 `zenity --entry`）让覆盖层失焦，再触发 F1，
  日志应出现 `F1 唤回失败` → `覆盖层退出请求重新截图` → 新 `snip worker started`。

### 11.33 配置快照里的 `None` 也会覆盖并发写入

- **现象**：首选项开着时 portal 刷新了抓屏令牌；随后保存任意设置，新令牌被写回
  `null` 或开窗时的旧值，下次抓屏重新授权。
- **根因**：普通配置保存把整份 `Config` 序列化后覆盖磁盘对象；`Option::None` 不是
  “不写这个字段”，而是一个明确的 JSON `null`。只给保存加锁不够，锁无法判断快照新旧。
- **规则**：只读字段的所有者必须唯一。抓屏令牌只由 `update_screencast_token_at`
  更新；普通保存在同一把稳定锁文件内读取磁盘对象后，无条件保留磁盘令牌，`None` 与
  `Some(旧值)` 都不能覆盖。锁文件必须邻近且固定，不能锁会被原子替换的 inode。

### 11.34 `BitBlt` 成功不代表像素已经读满

- **现象**：部分远程桌面/驱动返回成功，但 `GetDIBits` 只填了若干扫描线，长图底部
  出现未初始化黑行。
- **根因**：旧代码只检查 `BitBlt != 0`，没有检查 `GetDIBits` 的实际行数；预分配缓冲区
  初始化为 0，恰好把失败伪装成合法黑像素。
- **规则**：GDI 快速路径必须同时验证 `BitBlt` 成功与 `lines == height`；任一不满足都
  丢弃整块位图并回退整屏抓取。单测覆盖 0 行、部分行与完整行三种结果。

### 11.35 并发认领文件必须锁住“检查 → 写入 → 删除”整段

- **现象**：两个截图进程同时启动时，后写入者与先删除者可能让对方失去 `snip-active`
  标记；贴图该降层时不降层，或截图结束后仍保持隐藏。
- **根因**：`read`、`exists`、`write`、`remove` 是多个独立系统调用，进程间没有互斥；
  仅在写文件时加锁无法覆盖删除阶段的检查。
- **规则**：认领和删除都使用同一把跨进程文件锁，并在锁内核对内容 PID；测试用屏障
  让两个线程同时争抢，断言任何时刻最多一个认领者成功。

### 11.36 32 位长度换算必须先 `try_from`

- **现象**：内存预算用 `u64` 正确算出超大帧不应分配，但随后 `as usize` 在 32 位目标
  上截断，仍可能把小尺寸缓冲区传给后续切片或分配。
- **根因**：Rust 的 `as usize` 对 narrowing cast 不报错；预算检查通过不等于当前平台的
  `usize` 能表示该长度。
- **规则**：像素字节数、行偏移、追加长度都先按 `u64` 做 checked/saturating 运算，
  再用 `usize::try_from` 转换；失败时在分配前受控拒绝或停止。

### 11.37 预览块网格必须锚定「导出 crop 原点」

- **现象**：马赛克预览的块边界和平均色与最终 PNG/剪贴板/贴图不一致，尤其选区起点
  不是块大小整数倍时。
- **根因**：导出 `model::render_region` **先按选区 bbox 裁图**，再在 crop 上从局部
  `(0,0)` 分块；预览却按全图 `(0,0)` 对齐。只有选区原点恰好是 `MOSAIC_BLOCK` 的
  整数倍时两者才碰巧一致。
- **规则**：预览纹理的 crop 原点必须与选区 bbox 原点同余（同一块网格），并把区域夹
  回选区内，最后一列/行只平均选区内部的残块。护栏测试应比较
  `pixelated(导出 crop)` 的对应子块，而不是 `pixelated(整张底图)`——后者验证的是错误基准。

### 11.39 固定动作的控制通道不要建模成「连接」

- **现象**：Windows 上 F1/F3/`pin-tool trigger` 偶尔要等 1–2 秒才生效，尤其是某个
  客户端刚连上命名管道就卡住时；给每条连接开线程后又出现线程数上限与丢连接的取舍。
- **根因**：这条通道只有固定白名单动作、没有请求体/应答，却按「连接 → 限时读 →
  断开」建模；半连接会占住读取线程，线程化只是把资源问题从延迟换成线程数量。
- **规则**：动作集合固定、无载荷/应答的本地控制通道优先用命名事件（每个动作一个
  auto-reset event）：客户端 `OpenEventW + SetEvent`，服务端固定线程
  `WaitForMultipleObjects`。没有连接、没有读超时，也就不存在半连接。
  只有确实需要传数据或应答时才用管道/socket，并为并发与读取设置有界策略。

### 11.41 同步外部命令：单次超时之外还要有「超时冷却」

- **现象**：给 `gsettings` 加了每次 2 秒超时后，会话总线真的挂起时一次重绑仍要
  连续调用十几次，daemon 主循环会累计卡住几十秒。
- **根因**：单次超时只限制一次调用；挂起状态不会因为杀掉一个子进程就恢复，
  后续调用仍然会各等满 2 秒。
- **规则**：同步外部命令除了单次超时，还要在首次超时后进入冷却（本项目 30 秒），
  期间直接快速失败；超时用专用错误类型标记，不能用错误字符串判断。

### 11.42 策略回退与结束判定不能共用同一个阈值

- **现象**：滚动截图在页面中途停止，日志是
  `scroll: wheel post silent 3 times, switching to SendInput` 紧接
  `scroll: finish frames=6 appended=246 stop=Stable`；切换真实注入的那一轮直接被判到底。
- **根因**：已追加内容后“连续无新增 → Stable”与“PostMessage 无响应 → 切 SendInput”
  用了同一个轮数阈值。第 3 轮无新增时，策略切换和 Stable 判定在同一轮发生，循环先收尾，
  从没执行过 `SendInput`。Raw Input 页面因此提前结束。
- **规则**：任何“检测失败后换策略”的计数不能同时用于“结束”判定。切换发生时返回一个
  明确的 `switched` 标志，调用方把该轮从结束/失败预算中剔除并继续下一轮，至少让新策略
  真正执行一次；之后再按正常阈值判定到底。测试要断言新策略的调用次数 ≥1，而不是只断言最终 `Stable`。

### 11.43 winit 每次重设窗口标志都会把 `WS_CAPTION` 加回来

- **现象**：先点一下贴图（激活），再点贴图外（失活），贴图会闪一下 Win11 标准
  窗口框（顶部一条白边）。与右键菜单无关：日志里没有 `menu open`，只有激活切换。
- **根因**：winit 的 `decorations(false)` 只用自定义 `WM_NCCALCSIZE` 隐藏非客户区，
  真实 style 始终是 `to_window_styles()` 里的 `WS_CAPTION | WS_BORDER | WS_SYSMENU`；
  DWM 在激活/失活过渡帧里按创建时的 frame 合成标题栏。只在
  `HCBT_CREATEWND` 里改 `CREATESTRUCTW.style` 不够——winit 随后 `set_visible` /
  `set_window_level` 等都会 `SetWindowLong(GWL_STYLE)` 重套自己的 flags，实测
  最终 style 又回到 `0x16CF0000`（`WS_CAPTION` 还在）。
- **附加坑**：`CREATESTRUCTW.lpszClass` 可能是 **ATOM**（值形如 `0xC027`，IME
  窗口就是这样）。把 atom 当 `PCWSTR` 解引用，debug 构建会直接
  `misaligned pointer dereference` 中止（release 静默读垃圾），表现为贴图进程
  启动即 `0xC0000409` 且没有任何输出。创建钩子里认窗口要用 `GetClassNameW`。
- **规则**：贴图与菜单窗口都按两步处理——① `WH_CBT` 的 `HCBT_CREATEWND` 把初始
  style 改成 `WS_POPUP`（去掉 `WS_CAPTION/WS_BORDER/WS_SYSMENU/WS_THICKFRAME`，
  保留 `WS_VISIBLE/WS_CLIPSIBLINGS`）；② 拿到 HWND 的第一时间子类化窗口过程，
  拦截 `WM_STYLECHANGING`，把 `STYLESTRUCT.styleNew` 再次改写为 `WS_POPUP` 并
  `SWP_FRAMECHANGED`。验收：`GetWindowLongPtrW(GWL_STYLE)` 不含 `WS_CAPTION` /
  `WS_BORDER`、含 `WS_POPUP`，且点击贴图后再点外部不再出现顶部白色条带。
  另外 Win11 会给所有顶层窗口画 1px 边框和圆角，贴图是像素级内容，需要
  `DwmSetWindowAttribute(DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE)` 与
  `DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_DONOTROUND` 关掉（Win10 返回失败码，忽略）。

### 11.44 单击贴图就发 `StartDrag` 会闪出系统拖拽框

- **现象**：先点一下贴图，再点贴图外面，贴图会闪一下“窗口框”。把贴图窗口改成
  真正的 `WS_POPUP`（§11.43）后依然存在；用 `SetForegroundWindow` 做激活/失活
  切换、高频抓帧对比窗口内外边缘，都没有白条或边框变化——说明不是 DWM 画的。
- **根因**：主键 `primary_pressed` 时就发 `ViewportCommand::StartDrag`。winit 收到后
  `PostMessage(WM_NCLBUTTONDOWN, HTCAPTION)`，系统进入 `SC_MOVE` 模态移动循环并画
  拖拽框；而 `PostMessage` 是异步的，等它开始执行时用户往往已经松开按钮，循环在
  “按钮已松开”的状态下才启动/结束，拖拽框的显示与消失就落在下一次点击外部时。
  同一次点击还会顺带发 `Focus` + `WindowLevel(AlwaysOnTop)`：winit 的
  `set_window_flags` 会 `SetWindowPos(..., SWP_FRAMECHANGED)`，再触发一次强制重绘。
- **规则**：单击只负责把窗口抬到最前，不要启动系统移动循环。按下时只记录状态，
  指针位移累计超过 4pt（`DRAG_START_DISTANCE`）才发一次 `StartDrag`；Windows 上
  点击本身已经激活窗口，不要再补 `Focus`/`WindowLevel`（Wayland 仍需按原样补发）。
  验证：单击不应出现任何拖拽框，拖动时才跟随移动。

### 11.45 失活瞬间系统仍会在贴图左上角补画一条带标题的标题栏

- **现象**：把贴图窗口改成真正的 `WS_POPUP`（§11.43）、单击也不再启动系统移动循环
  （§11.44）之后，点贴图再点窗口外，贴图顶部仍会闪一下**带窗口标题的经典标题栏**。
  高频抓帧（窗口 + 40px，前 8 帧 / 后 14 帧）抓到的过渡帧里，标题栏是不透明浅灰，
  文字就是窗口标题（`贴图`），下面才是贴图内容；一帧后消失。
- **实测排除**：
  - 那一刻 `GWL_STYLE` 始终是 `0x96000000`（`WS_POPUP`，无 `WS_CAPTION/WS_BORDER`），
    整段复现里没有任何 `WM_STYLECHANGING`；
  - `GetClientRect` / `ClientToScreen(0,0)` 在失活前后完全不变（客户区没有被缩小），
    说明标题栏是**盖在客户区上画的**，不是窗口重排；
  - 用 `SetForegroundWindow` 做同样的激活/失活切换、逐帧采样，**复现不出来**：
    只有真实鼠标点击造成的切换才会出现。
- **规则**：窗口没有任何非客户区，就不要让系统去画非客户区。窗口过程里
  `WM_NCACTIVATE` 转发给 winit 时把 `lParam` 改成 `-1`（DefWindowProc 不重绘非客户区）
  并返回 `TRUE`；`WM_NCPAINT` 直接返回 0。再用
  `DWMWA_NCRENDERING_POLICY = DWMNCRP_DISABLED` 与
  `DWMWA_TRANSITIONS_FORCEDISABLED = TRUE` 关掉 DWM 的窗口过渡。
  验收：真实点击「贴图 → 窗口外」时顶部不应再出现任何标题栏；`pinmsg:` 日志里仍应
  看到 `WM_NCACTIVATE`（说明焦点事件没被吞掉，菜单失焦关闭等逻辑照常）。

### 11.46 用户驱动的模式不能复用自动模式的「静默/无进展」预算

- **现象**：滚动截图改用手动滚动后，用户刚把鼠标移到选区、还没开始滚，会话就自己结束了；
  或者滚了一段停下来阅读，1 秒后长图直接进入预览。日志里是 `stop=Stable` 或 `stop=NoProgress`，
  但用户根本没按 F3。
- **根因**：自动滚动是一台按固定节奏推进的机器，「连续 N 帧无新增 = 到底」是它的结束信号；
  手动模式的节奏完全由用户决定，停顿、阅读、等懒加载都等于「无新增」，同一套预算就把
  正常使用当成失败。另外 `Session::no_progress_timeout`（20 秒）与首屏纯色的
  `silent_step_limit`（24 帧）也会在用户开口之前误杀会话。
- **规则**：**谁驱动，谁结束**。用户驱动的模式只接受显式结束（F3、向上回滚）或硬上限
  （时长/帧数/尺寸/内存）；静默、无进展、连续失配这些「自动模式判到底」的逻辑必须在
  `Session` 里按模式关闭，而不是在 worker 里靠调大阈值凑合。新增结束条件时先问一句：
  这个条件在用户正常操作时会不会成立？

### 11.47 同一个按键承担「结束」和「确认」时必须去抖

- **现象**：手动滚动按 F3 结束，本该进入长图预览，结果同一次按键在下一帧又被当成「贴图」，
  用户看不到预览，长图直接贴出去了。
- **根因**：结束滚动和贴图都绑在 F3；`egui` 的 `key_pressed` 会把按键重复（长按）也算作按下，
  而 daemon 转发的 F3 信号和覆盖层自己的按键通道可能落在相邻两帧。
- **规则**：语义不同的两个动作共用一个键时，进入下一阶段后设一个短冷却（本项目 300ms），
  冷却期内的按键/信号一律**消费并丢弃**（不能留着，否则冷却结束会自动触发下一动作），
  并给用户明确文案（「已结束，再按 F3 贴图」）。纯状态机单测要覆盖「冷却内无动作、
  冷却后新请求正常」。

### 11.48 不要用内容像素推断「用户想做什么」

- **现象**：滚动截图把「向上回滚」实现成像素匹配：新帧对齐位置比上次追加更靠上就结束。
  实际使用中触摸板经常**误判结束**（惯性/对齐抖动），而真的想结束时又要向上滚很久——
  因为一次滑动就跨过一屏，两帧没有任何重叠，像素上根本看不出方向。
- **根因**：像素只能回答「画面内容怎么移动了」，不能区分「用户在回滚」和「一次滚动太大、
  只能看到全新内容」；手动操作的速度和幅度完全不受程序控制，靠内容反推意图必然两头不讨好。
- **规则**：**意图看输入设备，内容只看内容**。需要方向/手势时直接观察输入（本项目用只读
  `WH_MOUSE_LL` 累计滚轮净值，不拦截事件），并给出明确的阈值（净值累计，允许 1–3 单位的
  反向抖动）；像素匹配只负责拼接，不承担结束判定。观察失败必须有等价的人工手势兜底
  （F3/Esc），输入观察本身不能成为正确性依赖。
- **补充（实测）**：`WH_MOUSE_LL` 其实能看到触摸板滚动（一次会话 `wheel_events=695`），
  真正的问题是两条自加的规则：① 只统计「光标在选区内」的滚轮，而用户习惯把光标停在
  选区下方滚动，事件全被过滤；② 亚像素/平滑滚动会让真实位置附近 1–3 行的候选同分，
  原歧义阈值（相隔 3 行）把同一次对齐判成重复内容，整场都接不上。
  规则：方向观察**不要绑定视觉选区**（滚轮作用于哪个窗口由系统决定，不是由圈选决定）；
  歧义判定的最小间距必须明显大于亚像素抖动（本项目 8px），否则会把「一次对齐」误判成
  「重复内容」。触摸板的第二条像素通道仍然保留，作为驱动不投递滚轮事件时的兜底。

### 11.49 只在 Linux 编译的模块，文案断言会静默烂掉

- **现象**：Ubuntu 侧首次跑 `packaging/verify-linux.sh` 得到 573 passed / 1 failed，失败的
  是 GNOME 自定义快捷键「非法配置必须写进 error」的回归测试：它断言的「不是合法值」在仓库里
  已经不存在，实际文案是「配置的截图热键「…」非法：…；保留原绑定 F1」。
- **根因**：文案已在 `hotkey_runtime::action_decision` 改成「非法…保留原绑定」，测试却在
  0.4.3 批次里写成整句硬编码；`daemon/hotkeys/gnome.rs` 只在 `cfg(target_os = "linux")` 下
  编译，Windows 的 `cargo test` 根本不构建它，红灯因此保留了数天无人看见。
- **规则**：平台专属模块的测试不要写死整句用户文案，只断言稳定的关键词/结构（如「非法」
  「保留原绑定 F1」）；文案属于提示，会随产品调整。验证流程上，Windows 的 `cargo test`
  不能当作 Linux 的编译证据——改动涉及 GNOME/portal/X11 时必须跑 `verify-linux.sh`。

### 11.50 Windows 的 `MOVEFILE_WRITE_THROUGH` 会破坏「并发读者永远看到完整文件」

- **现象**：为兑现「掉电后索引与底图一致」，把 `fsutil` 的原子替换从 `std::fs::rename`
  改成 `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)` 后，
  护栏 `write_atomic_never_exposes_a_missing_or_partial_file` 立即失败：并发读者报
  「系统找不到指定的文件」，写入方报 os error 5（拒绝访问）。
- **根因**：目标是正被读者打开（或过滤驱动/杀软介入）的文件时，带 WRITE_THROUGH 的
  替换与普通 rename 行为不同——可能先让目标不可见再失败。`std::fs::rename` 不带该
  标志，所以此前一直成立；Windows 的目录项持久性本来就由 NTFS 事务日志承担。
- **规则**：原子替换的 Windows 路径保持 `std::fs::rename`（`MOVEFILE_REPLACE_EXISTING`）；
  「rename 后 fsync 父目录」只在 Unix 做。改任何平台的原子写实现前，先跑 `fsutil` 的
  两条并发护栏（`write_atomic_never_exposes_a_missing_or_partial_file`、
  `concurrent_writers_publish_one_whole_payload`），并在 CHANGELOG 的验证范围写清
  Windows 的掉电一致性边界是「文件内容已 fsync + 文件系统日志」。

### 11.51 GNOME Wayland 下 xcap 的 `scale_factor` 不是逻辑缩放

- **现象**：gdbus 取 `GetCurrentState` 被卡死、`~/.config/monitors.xml` 又不存在时，
  `display_scale()` 回退到 xcap，拿到 **2.0**；系统实际逻辑缩放是 **1.667**（166%）。
  按 2.0 换算会让贴图窗口比原图小一圈、位置也偏。
- **根因**：xcap 在 Wayland 没有协议能拿到「逻辑缩放」，GNOME 上它取的整数
  `scale_factor` 更接近物理像素比而不是 Mutter 的分数缩放；它只在其它来源都拿不到时
  才被调用，本来就是最弱的一级兜底。
- **规则**：GNOME Wayland 的缩放来源顺序固定为 `logical_monitors` → `monitors.xml` →
  xcap，三条都要保留；不要把 xcap 的值「看起来合理」提前返回（旧实现取 mode 的
  `preferred_scale` 且值合理就 return，导致 `monitors.xml` 永远走不到）。
  给解析加纯函数单测，gdbus 必须同时有方法超时与进程级截止时间，否则贴图启动会被
  卡死的 D-Bus 拖住。

### 11.52 XWayland 上 ShapeBounding 恢复整窗后合成器仍显示旧洞裁剪

- **现象**：Ubuntu/GNOME Wayland 上贴图切到「透明 + 鼠标穿透」后再切回棋盘蒙版，
  鼠标已不穿透，但洞内仍透出桌面；UOS 无合成器 X11 没有这个问题。
- **证据**：`xwininfo -id <贴图窗口> -shape` 已显示 `No window shape defined`，
  `XGetImage` 读到洞中心已是棋盘格 `(43,43,43,255)`，但 portal 截图同一位置仍透出
  后面的洋红测试窗口；只用 300×200 小图容易误判，换成 1000×700 大洞 + 高对比背景后稳定复现。
- **根因**：XWayland/Mutter 在 ShapeBounding 从带洞区域恢复为整窗后，合成器输出仍沿用
  旧洞裁剪（应用侧像素与新形状都已正确）；因此有合成器时不应给贴图设置 ShapeBounding。
- **规则**：有合成器的 X11/XWayland 只维护 `ShapeInput` 命中区域，视觉透明交给 ARGB；
  只有无合成器、ARGB 透明不可用时才用 `ShapeBounding` 裁剪视觉。验证窗口形状问题不能只看
  X window 的 `XGetImage`/`xwininfo`，必须看合成后的桌面截图或肉眼结果。

### 11.53 X11 第三方热键线程退出后会假报注册成功

- **现象**：UOS 20 Pro 上 `$XDG_RUNTIME_DIR/pin-tool/hotkeys.json` 显示
  `backend=x11`、F1/F3 `actual == configured`、`error: null`，但按 F1 打开的是
  DDE 的帮助手册，F3 也无反应；重启 daemon 后 F1/F3 恢复。`/proc/<daemon-pid>/task`
  中缺少热键监听线程。
- **根因**：`global-hotkey 0.7` 的 X11 后端把连接/事件循环放在独立线程；线程初始化失败或
  异常退出后通道断开，但 `register()` 用 `if let Ok(result) = rx.recv()` 吞掉 RecvError
  并返回 `Ok(())`。控制器于是把从未注册成功的键写进状态文件，用户只能看到“被占用”。
- **规则**：X11 热键后端自己持有连接与监听线程，注册必须通过同步应答拿到真实 X 错误，
  线程存活必须可查询；线程退出要通知主循环重建控制器（`Controller::is_alive` 不能对
  X11 恒返回 true）。验证 X11 热键不能只看 `hotkeys.json`，必须在真实 X 会话发键并看
  daemon 日志/覆盖层是否出现；状态文件只能反映实际注册结果。

### 11.54 不透明后端的菜单固定下限会在最后一项下面露出空白块

- **现象**：UOS 20（旧 Xorg/EGL-first，不透明细边）和 Windows 11（wgpu）的贴图
  右键菜单在「销毁」下面总是多出一块空白；Ubuntu（glow 透明窗口）正常。
  调试日志里两者 `pin: menu viewport size=[180.0 160.0]`，而 Ubuntu 实测根菜单约
  `170.4×147.5`（有洞）或更矮（无洞）。
- **根因**：不透明后端为规避翻页 resize 导致 wgpu 交换链黑帧，把菜单窗口尺寸钳到
  「所有页面最大内容」的固定常量 `MENU_MIN_SIZE = 180×160`；但实际内容高度随
  是否带洞、字体和平台不同，窗口比内容高出的部分被 `window_fill()` 铺成菜单底色，
  就在最后一项下面形成常驻空白块。透明后端不钳，所以 Ubuntu 看不到。
- **规则**：不要用固定下限硬撑菜单窗口。根菜单直接采用实测内容尺寸并记录行高；
  缩放页比根菜单少一/两行时，把高度差均摊到控件间距（`zoom_item_spacing`）撑满
  同一高度，再把缩放页报告的窗口尺寸固定为根菜单尺寸：既不 resize（wgpu 不露黑帧），
  也不在「返回」或「销毁」下面留下没有内容的底色。验收时看 `menu viewport size`
  与窗口截图最后一项到底边的距离应接近边框，不再固定 180×160；UOS / Win11 / Ubuntu
  三端都要看。

### 11.55 透明窗口的整窗外发光会从透明洞里透出黑层

- **现象**：Ubuntu/XWayland 的贴图切到「空白区域：透明 + 鼠标穿透」后，洞内能看到
  桌面但整体发黑；Windows 的 `SetWindowRgn` 与 UOS 的 XShape 不透明细边路径看起来正常。
- **根因**：`PinApp::paint` 的 6 层外发光阴影用 `rect.shrink(inset)` 画在整窗上
  （最外层 inset=0，直接覆盖图片区域）；不透明图片盖住了它，但 ARGB 透明洞的 alpha=0
  会让下面的黑色 alpha 阴影透出来，合成后约 20% 黑。
- **规则**：外发光/阴影只允许画在图片矩形之外的留白区域（`outer_shadow_clips` 四块裁剪）；
  绝不能整窗铺黑色 alpha 再指望图片覆盖。透明 PNG 的任何透明/半透明像素都会暴露这类底噪。
  验证方式：透明洞中心像素与同一位置关掉贴图后的桌面截图逐像素比较，RGB 必须一致。

### 11.56 Linux 剪贴板内容会随写入进程退出而消失

- **现象**：Ubuntu/GNOME Wayland 上圈选后按 `Ctrl+C`，截图窗口正常关闭，但 WezTerm
  `Alt+Shift+V` 调用 `wl-paste --list-types` 得到 `CLIPBOARD_NO_IMAGE`，剪贴板为空。
- **根因**：Linux 的 X11/Wayland 剪贴板不是系统数据库，而是由拥有者进程按请求提供数据。
  `clipboard::set_image` 原来创建 `arboard::Clipboard` 写完立即 drop，X11 路径会销毁
  selection owner 窗口；同时 `snip` 进程收尾后立刻退出，后台服务线程也随之消失。Windows
  由系统持久保存剪贴板，所以同一份代码在 Windows 正常，只有 Linux 两端（X11/Wayland）坏。
- **规则**：Linux 写剪贴板必须保证有一个长命进程继续应答，直到 selection 被其它程序覆盖。
  本项目通过隐藏子命令 `__clipboard-image` / `__clipboard-text` 代持：先非阻塞写入确认成功，
  通知父进程后再 `wait()` 服务请求；父进程只等“已就绪”就返回，并起轻量线程回收子进程。
  不要用“写完立刻退出”的短命进程直接拥有 Linux 剪贴板，也不要因为 `set_image` 返回 `Ok`
  就认为别的程序已经能读到。


### 11.57 Windows 并发删除/重命名同一关闭记录时可能两边都报成功

- **现象**：Windows CI 的 `pin::state::tests::concurrent_takers_restore_a_record_only_once`
  偶发 `left: 2, right: 1`；两个并发 F3 进程会把同一条关闭记录恢复成两张贴图。
- **根因**：关闭栈用 `std::fs::remove_file(record_path).is_ok()` 做唯一仲裁。POSIX 上
  第二次删除必然 `NotFound`，但 Windows 上两个并发删除可能都返回成功；改成同目录
  `rename` 到唯一名字后 CI 仍然复现（两个 MoveFileEx 也可能都报成功），说明依赖
  Windows 文件删除/重命名返回值做互斥本身不可靠。
- **规则**：跨平台的文件仲裁不要依赖 `remove_file`/`rename` 的返回值。关闭栈用同目录
  固定的 `.claim.lock` 文件加 `fs2` 排他锁，拿到锁后再确认并删除记录（进程崩溃时由
  操作系统释放锁，不留死锁）；`load_closed` 只读取 `.json`，忽略锁文件与临时文件。

### 11.58 Windows 短路径/符号链接会让 keep 集合与扫描路径失配

- **现象**：Windows CI 的 `fsutil::tests::cleanup_removes_only_unreferenced_temp_pins`
  偶发把仍被引用的 `pin-2-100.png` 删掉（`正在使用的贴图不能被删`）；Linux 上目录经
  符号链接传入时同样会误删。
- **根因**：`cleanup_temp_images` 用 `canonicalize` 解析了扫描目录与条目，却只对 `keep`
  做 `normalize_path`。`keep` 里的 8.3 短路径（如 `C:\Users\RUNNER~1\...`）或符号链接
  写法与 canonicalize 展开后的真实路径不相等，于是被当成孤儿回收。
- **规则**：集合两侧必须用同一口径解析：`keep` 的每一项先 normalize，再 `canonicalize`
  一次并 normalize，两种写法都放进解析后的集合；不要假设调用方传入的已经是真实路径。

### 11.59 滚动截图用 `GetDC(NULL)` 在云桌面只能抓到静态旧画面

- **现象**（2026-12-20，内网 Win10 云桌面）：滚动截图时屏幕上的页面正常滚动，但采样
  日志每帧都是 `scroll: unchanged frame=N diff=0.000 threshold=1.000`，
  `scroll: frame=N no-match/unchanged added=0 ...`；按 F3 结束后
  `scroll: finish frames=49 appended=0 stop=User`，又回到最初选区并提示未检测到有效滚动。
  同一会话里初始 F1 截图（`capture: backend=xcap`）却能看到完整实时内容。
- **根因**：抓选区的新 GDI 快路径用了 `GetDC(NULL)` 屏幕 DC。云桌面/远程会话的屏幕 DC
  上可能只有静态合成桌面（壁纸或滚动前的旧帧），窗口内容更新由 DWM 的重定向合成路径
  提供；`BitBlt`/`GetDIBits` 都成功，所以没有回退整屏，也不会报错。xcap 的整屏抓取
  （`GetWindowDC(GetDesktopWindow())`）走的是同一条桌面窗口合成路径，能读到实时内容。
  与 §8.5 的现象同源：`GetDC(NULL)` 拿不到窗口内容，不要把它当成通用抓屏路径。
- **规则**：Windows 区域/整屏抓屏的源 DC 一律用 `GetWindowDC(GetDesktopWindow())`，
  不要用 `GetDC(NULL)`；`ReleaseDC` 也要配对传桌面窗口句柄。排查滚动「未检测到滚动」时，
  先看 `diff` 是否恒为 0.000 且捕获耗时正常（这是抓到静态图的特征，不是用户没滚）；
  改抓屏源后要在云桌面实机重测滚动采样。

### 11.60 GNOME Wayland 下 arboard 退回 X11 导致网页 Ctrl+V 粘贴失败

- **现象**（2026-12-22，Ubuntu 26.04 GNOME Wayland + Edge 原生 Wayland）：截图 `Ctrl+B`
  后剪贴板里能读到图片绝对路径，终端 / `wl-paste` 正常，但在网页输入框按 `Ctrl+V`
  毫无反应。
- **根因**：GNOME/Mutter 没有提供 data-control 协议，arboard 3.7 的 Wayland 后端初始化
  失败后回退 X11（XWayland）。它的 X11 文本拥有者只提供 `UTF8_STRING` 与
  `text/plain;charset=utf-8`，`wl-paste --list-types` 里没有 `text/plain`；而原生 Wayland
  的 Chromium/Edge 粘贴文字时只取 `text/plain`，X11 客户端则能读到。`__clipboard-text`
  虽在存活，但暴露的 target 集合不满足 Wayland 浏览器。
- **规则**：Linux 文本剪贴板拥有者在 `DISPLAY` 可用时改为自己用 `x11rb` 持有 CLIPBOARD
  （`X11TextOwner`），`TARGETS` 同时声明 `UTF8_STRING`、`text/plain;charset=utf-8` /
  `text/plain;charset=UTF-8`、`text/plain`、`STRING`、`TEXT`；无 DISPLAY 时才退回 arboard
  的 Wayland data-control 路径。验证文本剪贴板不能只看 `wl-paste` 能读到，还要确认
  `wl-paste --list-types` 含 `text/plain`，并在 Wayland 浏览器网页里实际 `Ctrl+V`。

### 11.61 Windows 上面板 `Visible(false)` 后第二次热键唤不醒

- **现象**（2026-12-23，Win10）：第一次按 `Alt+V` 能打开剪贴板历史面板，之后按同样的
  热键没有任何反应；守护进程与面板进程都还在，`hotkeys.json` 里 `Alt+V` 注册成功，
  命名事件也能打开。
- **根因**：剪贴板面板为了跨平台沿用了 Linux 的 `ViewportCommand::Visible(false)` 隐藏。
  Linux（X11/XWayland）隐藏后仍可被 egui 上下文的 `request_repaint` 从控制线程唤醒；
  Windows 的 winit 在窗口隐藏后不再派发重绘，事件循环停在等待系统消息，控制线程的
  `request_repaint` 不能唤醒 `update()`。表现和 UOS 的「连续按只触发一次 / 第二次焦点没
  恢复」相似，但根因各不相同（UOS 分别是 X11 热键松开状态和 `viewport.focused` 残留）。
- **规则**：跨平台面板的显隐方式必须按平台分别验证，不能默认 `Visible(false)` 等价。
  Windows 隐藏面板用 `OuterPosition(-10000, -10000)` 把已映射窗口移出屏幕，保持可见性
  与事件循环可被唤醒，并在隐藏时用 `SetForegroundWindow` 归还打开面板前的前台窗口。
  验证要连续执行至少 4 次显示/隐藏，并确认日志出现成对的 `clipboard-panel: show` /
  `clipboard-panel: hide`，不能只验证第一次打开或单次进程启动。

### 11.62 GNOME Wayland 另存为：同步等待会冻结覆盖层；`Visible(false)` 在 winit Wayland 是空操作

- **现象 1**（2026-12-24，Ubuntu GNOME Wayland）：截图后点工具栏「保存」，全屏覆盖层一直
  显示缩放动画，过一会 GNOME 把 pin-tool 标成「未响应」，而 zenity 的 GTK 文件对话框
  已经正常弹出。
- **根因 1**：`shrink_overlay` 在 Wayland 先 `Fullscreen(false)` 再 `InnerSize(1×1)`，会触发
  GNOME 的失全屏缩放动画；随后在 UI 线程同步等待 zenity（`Command::output()`），winit
  事件循环被阻塞，无法处理 configure/重绘，动画停不下来，超过看门狗时间就未响应。
- **现象 2**：改成 Wayland `ViewportCommand::Visible(false)` 并让 `update()` 提前返回后，
  用户看到点击保存先整屏黑一下再出现文件选择框。
- **根因 2**：winit 0.30 的 Wayland后端 `set_visible` 是空操作（源码注释 “Not possible on
  Wayland”）。覆盖层仍是映射着的全屏不透明窗口，`update()` 提前返回后 eframe 只清屏成
  透明黑，合成后就是整屏黑色，直到对话框/进程关闭。
- **规则**：截图「保存」按钮不要试图隐藏/缩放 Wayland 覆盖层：点击后立刻构建 Outcome 并
  `ViewportCommand::Close` 关掉覆盖层，等 `run_native` 返回、进程已无窗口时再在收尾阶段
  弹系统保存对话框（`save_dialog::choose_save_path`）。选中路径则保存并写历史；取消丢弃；
  对话框不可用直接走 Ctrl+S 的 Quick Save 默认保存逻辑，不再恢复覆盖层/toast。
  带可见窗口的贴图/OCR「另存为」仍必须在后台线程运行对话框、`update()` 非阻塞轮询
  （不能同步等待）。验收时覆盖层应立刻消失，无黑屏、无缩放动画、无未响应。

### 11.63 UOS 20 的文件对话框在 DDE D-Bus 服务里，createDialog 的 key 必须是合法对象路径段

- **观察**（2026-12-24，UOS 20 Pro X11/DDE）：系统没有 zenity/kdialog/portal，但自带
  `com.deepin.filemanager.filedialog`（`dde-desktop --file-dialog-only`，已在会话总线常驻）
  和 `com.deepin.filemanager.filedialog_x11`（`dde-select-dialog-x11`），接口 XML 在
  `/usr/share/dbus-1/interfaces/com.deepin.filemanager.filedialog{manager,}.xml`。
  manager 的 `createDialog(key)` 返回 `/com/deepin/filemanager/filedialog/<key>`，可设置
  `directory`/`acceptMode=1`/`nameFilters`、`selectFile`、`setWindowTitle`，`show()` 后等
  `finished(int)` 信号，再从 `selectedFiles()` 取路径，最后 `destroyDialog(path)`。
- **踩坑**：先用带连字符的 key（`pin-tool-probe`）调 `createDialog`，gdbus 等满 25 秒超时；
  换成 32 位十六进制 key 立即返回。**推断** key 会被直接拼成对象路径，不是合法路径段时
  服务端构造失败却不应答。
- **规则**：DDE key 只用 `[0-9a-f]` 的定长十六进制；调用后无论成功失败都要
  `destroyDialog`，避免在 dde-desktop 里残留对话框对象。对话框有客户端心跳
  （`heartbeatInterval` 默认 30000ms），等待 `finished` 期间要按间隔/3 调 `makeHeartbeat`
  续命，否则用户停留较久会被服务端当调用方崩溃关掉。DDE 是 UOS 原生对话框路径；
  Ubuntu 仍优先 zenity → kdialog（DDE 服务不存在时快速落到 Unavailable）。
- **已观察验证**（2026-12-24）：用转发到 UOS 的会话总线跑 DDE 等待逻辑，`show()` 后由另一连接
  调 `accept()`，收到 `finished(1)`、`selectedFiles()` 返回默认路径，随后 `destroyDialog` 清空
  `dialogs()`；真实鼠标点击/取消/保存落盘仍按 `docs/linux-verification.md` 手动验收。

### 11.64 Windows：eframe 退出后直接 `GetSaveFileNameW` 会初始化失败或崩溃

- **现象**（2026-12-24，Win11/Win10 虚拟机，截图保存按钮先关闭覆盖层再弹框）：Win11
  日志 `save dialog: failed: CommDlgExtendedError=2`，随后按「对话框不可用」回退 Quick
  Save；Win10 子进程在 `GetSaveFileNameW` 处直接退出，退出码 `3221226505`（0xC0000409）。
- **根因**：eframe/winit 的 `run_native` 返回后，线程消息队列里还残留事件循环退出时的
  唤醒/绘制消息（实测 8 秒内可观察到 `0xc188`、`0xc186`、`0xf` 三条）。此时直接调用
  公共保存对话框，`DialogBox` 的内部消息循环被这些残留消息干扰，导致初始化失败或崩溃。
- **规则**：在无窗口收尾阶段调用 `GetSaveFileNameW` 前，先用 `PeekMessageW(...,
  PM_REMOVE)` 排空当前线程消息（`WM_QUIT` 直接丢弃，其余 `TranslateMessage` +
  `DispatchMessageW`，设上限防死循环）；贴图/OCR 在仍活着的事件循环里调用对话框，
  不走这条排空路径。验证方式：Windows 上点击截图保存按钮应出现系统「另存为」对话框，
  Win10 进程不崩溃；调试日志不应出现 `CommDlgExtendedError=2`。
