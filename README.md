纯Vibe Coding，图一乐   
专业的还得是 snipaste/pixpin/snow shot/等

# pin-tool

跨平台截图 / 贴图小工具：**截图 → 标注 → 复制 / 保存 / 贴图到屏幕**。

> 面向最终用户的精简手册见 [`pin-tool/packaging/USER-MANUAL.txt`](pin-tool/packaging/USER-MANUAL.txt)：
> 各功能用法、快捷键、OCR 与配置修改都在其中，三端发布包内均以 `USER-MANUAL.txt` 附带。
> 本 README 保留完整功能、构建与平台细节。

整体设计、平台取舍与验证记录见 [`DESIGN.md`](DESIGN.md)。

## 已实现

| 能力 | 说明 |
| --- | --- |
| 截图 | 拖拽选区，实时显示像素尺寸；`--area/--size/--full` 预选；GNOME Wayland 优先 Screenshot portal（一次性静态图） |
| 冻结屏幕 | 进入截图时冻结整块虚拟屏幕，选区外压暗 |
| 放大镜 + 取色 | 按住 `Alt` 显示 8× 放大镜与像素坐标，`C` 复制 `#RRGGBB` |
| 标注工具 | 矩形、椭圆、直线、箭头、铅笔、荧光笔（半透明高亮）、马赛克（拖动涂抹）、文字、橡皮（工具栏与提示均为中文） |
| 撤销 / 重做 | 工具栏按钮与 `Ctrl+Z` / `Ctrl+Shift+Z`（每次操作即时生效）；标注编辑与区域加减共用一条按时间顺序的历史 |
| 重选（扩展） | 标注阶段工具栏「重选」：放弃当前选区与标注，在同一张底图上回到圈选阶段（底图、缩放与回放位置不变）；长图模式不显示 |
| 截图历史 | 成功截图保存完整底图；`,` / `.` 切换历史底图并恢复到当时的圈选位置（直接进入标注阶段，无效记录才回到拖拽），`.` 可从最新历史回到当前画面（只在真正切换底图时清空选区/标注）；滚动长图同样保存底图，回放时进入长图视口（整页、可继续标注，不提供重选/区域/OCR/再次滚动）；同一底图多次圈选时回放列表按底图去重、恢复最后一次位置；回放后再截图复用同一张底图，不重复落盘；`snip --last` 复用上次选区（跳过滚动长图）；`history prune/clear` 按预算清理（索引 v4，旧的 v3 记录不再列出） |
| 滚动截图（扩展，仅 Windows） | 圈选滚动内容 → 工具栏「滚动截图」→ 立即开始 → **默认在选区内向下手动滚动**（HUD 显示帧数 / 高度，F3 结束；向上滚 / 触摸板也可结束）→ 长图预览（屏高 80% 等比缩放）/输出；旧的自动滚轮需在启动守护进程前设 `PIN_TOOL_SCROLL_AUTO=1`。需要守护进程托管；不新增全局热键，见下文 |
| 贴图菜单 | 右键菜单：复制、复制图片路径、另存为、OCR 识别文字（扩展）、缩放、关闭、销毁（带洞时另有「空白区域：透明 + 鼠标穿透」：Windows 与 Linux X11/XWayland 可用）；「复制图片路径」复制 `@` 开头的绝对路径纯文本：文件贴图为原文件路径，截图/剪贴板贴图先保存 PNG 到 Quick Save 目录再复制该 PNG 路径；菜单开在独立小窗里，仅图片本身上右键才弹出（阴影留白/透明洞不弹），贴图很小时也能完整显示，「缩放」为同窗翻页；Esc/双击关闭，Shift+Esc 销毁 |
| 显示/隐藏贴图 | `show-images` / `hide-images` / `toggle-images` 控制全部贴图，不消耗关闭恢复名额 |
| 输出 | 复制到剪贴板、Quick Save（PNG）、贴图到屏幕 |
| 贴图窗口 | 无边框、不占 Dock、始终置顶（Wayland 会话默认走 XWayland；无 XWayland 时回退原生 Wayland，失去置顶）；按图片原始像素 1:1 显示；**滚轮缩放 10%–800%**；四周为向外扩散的柔和阴影 + 很淡的白色高光；拖拽移动（关闭后按拖动位置恢复）、`Ctrl+C` 复制、`Ctrl+S` 保存、`Esc`/双击关闭（可恢复）、`Shift+Esc` 销毁 |
| 剪贴板贴图 | 剪贴板是图片则直接贴图；是文字则渲染成图片再贴（`paste --plain "文本"` 可显式指定）；没有显式内容时先恢复关闭的贴图；Linux 同时支持 X11 与 Wayland data-control，复制后由后台进程持有直到被新内容覆盖 |
| 剪贴板历史（扩展，Linux + Windows） | 守护进程记录 UTF-8 纯文本与位图图片（图片优先、SHA-256 全局去重并提前到最新；默认 500 条 / 200MB / 单条 50MB，超限图片若同时有纯链接文本则只记链接）。Linux 用 XFixes 监听 X11/XWayland `CLIPBOARD`（UOS 20 原生、Ubuntu Wayland 经 XWayland）；Windows 10/11 用 `AddClipboardFormatListener` 监听系统剪贴板。`Alt+V`、托盘「剪贴板历史」或 `pin-tool clipboard` 打开内置面板：搜索、预览、Enter 回写剪贴板、删除 |
| 配置 | `~/.config/pin-tool/config.json`（默认输出、Quick Save/历史目录、历史回放是否循环、贴图后端、关闭恢复上限、开机自启、截图/贴图/剪贴板历史全局热键、剪贴板历史开关、最大条数与数据目录 `clipboard_history_dir`、截图界面「快速保存并复制路径」快捷键 `quick_save_path_hotkey`、热键后端、OCR 接口/Key/模型与自动复制） |
| 首选项 | 托盘「首选项…」或 `pin-tool preferences` 打开中文 GUI：字段就地校验、`~` 展开、保存前确认；开机自启点击即时生效；截图/贴图/剪贴板历史热键及截图界面「快速保存并复制路径」快捷键可录制/改绑并显示实际生效值；可选择全局热键后端；OCR 分组配置智谱 API Key；剪贴板历史分组含启用开关、历史目录、最大条数、监听状态与清空 |
| 命令行 | `snip` / `paste` / `pin` / `capture` / `monitors` / `config` / `preferences` / `ocr` / `history` / `clipboard` / `show-images` / `hide-images` / `toggle-images` / `trigger` / `daemon`（无子命令时默认 daemon），参数见各子命令 `--help`（`ocr`、`clipboard` 为扩展） |
| OCR（扩展） | 截图工具栏「OCR」或贴图右键「OCR 识别文字」→ 独立结果窗（可编辑/复制/另存/重新识别）。默认调用智谱 `glm-4.6v-flash`，接口地址/模型/Key 可在首选项里改成任何 OpenAI 兼容服务；忙时自动排队 + 8 次退避重试 |

## 构建

```bash
cd pin-tool
cargo build --release
./target/release/pin-tool --help
```

依赖：Rust 1.85+。Linux 构建需要：

> 只需要 X11（例如 UOS 20 云桌面）时可用
> `cargo build --release --no-default-features`：不编译 Wayland ScreenCast/PipeWire
> 回退，也就不需要 `libpipewire-0.3-dev`，产物不再依赖 `libpipewire-0.3.so.0`。
> 默认构建仍包含该回退，行为不变。


```bash
sudo apt install libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev \
     libxi-dev libxrandr-dev libgl1-mesa-dev libdbus-1-dev libgtk-3-dev \
     libayatana-appindicator3-dev libpipewire-0.3-dev libspa-0.2-dev \
     libclang-dev build-essential
```

Windows 构建需要 Rust stable（MSVC 工具链）与 Visual Studio Build Tools
（MSVC v143 + Windows SDK）。默认只产出控制台入口（同样在 `pin-tool/` 目录下执行）：

```powershell
cd pin-tool
cargo build --release
# 同时产出无控制台入口 pin-toolw.exe，并打包 zip
powershell -ExecutionPolicy Bypass -File packaging\package-windows.ps1
```

Windows 目标静态链接 MSVC CRT，发布物不要求目标机器预装 VC++ 运行库；
产物按 Windows 10 的 API 面构建（本仓库未在 Win10 实机验证，见“已知限制”）。

> `pin-tool/.cargo/config.toml` 把 crates.io 指向了国内镜像 `rsproxy.cn`（仅对本项目生效），
> 同时配置了 `net.retry` 与 Windows 静态 CRT 的 `rustflags`。只想换回官方源时，
> 删除文件中的 `[source.crates-io]`/`[source.rsproxy]` 两段即可，不要整份删除。

## 使用

```bash
# 截图并复制到剪贴板（默认）
pin-tool snip

# 全屏截图，直接贴到屏幕
pin-tool snip --full -o pin

# 3 秒后截取指定区域，保存为 PNG
pin-tool snip --delay 3 --area 100 100 800 600 -o quick-save

# 把剪贴板图片贴到屏幕
pin-tool paste

# 把文件贴到屏幕
pin-tool pin ./logo.png --pos 300 200

# 不开 UI，直接抓一张虚拟屏幕截图（用于排查抓屏权限/多屏坐标）
pin-tool capture --out /tmp/screen.png
pin-tool capture --backend portal --out /tmp/wayland.png   # 强制 portal
pin-tool monitors                                           # 打印显示器几何与缩放

# 历史：按 200MB 预算删最旧记录（同时回收孤儿底图）；或全部清空
# 底图使用 Fast PNG：写入更快，但文件约比默认压缩大 2–3 倍
pin-tool history prune --max-mb 200
pin-tool history clear

# 打开首选项窗口（与托盘「首选项…」同一个窗口）
pin-tool preferences

# OCR：识别图片文字，正文打到 stdout（需要先在首选项里填智谱 API Key）
pin-tool ocr ./screenshot.png
pin-tool ocr ./screenshot.png > 文字.txt      # 进度在 stderr，stdout 只有正文
```

### 截图界面快捷键（工具栏契约）

- **全局热键共三个动作：「截图」「贴图」「剪贴板历史」**，默认 `F1` / `F3` / `Alt+V`，
  可在首选项里改绑（Linux 与 Windows 10/11 均支持剪贴板历史）。截图界面内只保留必要的键盘操作：`Ctrl+C` 复制、`Ctrl+S` 保存、
  `Ctrl+B` 快速保存并把 `@` 开头的图片绝对路径纯文本复制到剪贴板（默认键，可在首选项改绑；仅截图界面内生效，
  不是全局热键，普通选区与滚动长图预览都可用）、`Ctrl+Z` / `Ctrl+Shift+Z` 撤销/重做；
  同样的动作在工具栏上也有按钮（`Ctrl+B` 不新增工具栏按钮）。
- GNOME 上默认把这些热键注册为系统**自定义快捷键**（`hotkey_backend: "auto"`），
  因此打开「显示应用 / 应用网格」时按 `F1` 也能进入截图。抓屏完成后会自动退出概览，
  覆盖层随即出现在工作区（底图仍是抓到的应用网格）。它们会出现在
  「系统设置 → 键盘 → 自定义快捷键」里（名称：`Pin Tool 截图` / `Pin Tool 贴图` / `Pin Tool 剪贴板历史`）；
  想回到旧的 portal 行为可在首选项里把后端改成「XDG portal」。
- 截图/回溯历史时贴图窗口会临时取消“始终置顶”（窗口仍然存在，只是位于全屏覆盖层下方），
  结束后恢复；**旧版本创建的贴图进程不会自动升级，需要重新贴一次才会获得该行为**。
- “贴图”以及截图确认都会同时把结果复制到剪贴板。
- 守护进程会预热一个空闲的截图 worker 进程（命令行 `__snip-worker`），F1 时直接复用；
  daemon 退出时它随之结束。任务管理器里看到第二个 `pin-toolw.exe` 属于正常现象，
  内存占用很小（约 2–3 MB private）。

| 按键 | 行为 |
| --- | --- |
| 拖拽 | 选择区域 |
| 拖拽选区边缘/角 | 调整选区大小；按住 `Space` 拖动改为整体移动；`Shift` 锁定水平/垂直 |
| 方向键 | 选区移动 1px；`Ctrl+方向键` 向外扩 1px；`Shift+方向键` 向内收 1px |
| 单击标注 | 选中标注（蓝色边框）；选中后拖动或方向键 1px 微调，`Shift` 锁定方向 |
| `,` / `.` | 切换更早 / 更新的历史底图并恢复该底图最后一次的圈选位置；`.` 可回到当前画面，切换会清空当前选区/标注 |
| `Alt` | 放大镜；`Shift` 显示提示；`C` 复制当前像素颜色 |
| `Enter` / `Ctrl+C` | 完成（Enter 按默认输出；`Ctrl+C` 固定复制到剪贴板） |
| 贴图热键（默认 `F3`） | 直接贴图（贴图时也会自动复制到剪贴板） |
| `Ctrl+S` | 保存（Quick Save 目录或 `--save`） |
| `Ctrl+B`（可在首选项改绑） | 快速保存为 PNG 并把保存文件的 `@` 开头绝对路径纯文本复制到剪贴板（如 `@/home/.../PinTool_xxx.png`）；保存失败时不改剪贴板（含长图预览） |
| `Ctrl+Z` / `Ctrl+Shift+Z` | 撤销 / 重做 |
| 文字工具 | 点击输入；`Enter` 或点击别处提交，`Esc` 取消 |
| `Esc` | 取消 |

> 截图界面被 `Alt+Tab` 或切换工作区带走时，会尝试自动拉回（最多 3 次）；仍然丢失时再按一次截图热键
> （默认 `F1`）会把正在进行的截图界面重新激活，而不是静默忽略。GNOME Wayland 不允许应用
> 自行聚焦或跨工作区置顶：此时再按 `F1` 后等 600 ms，若仍拿不回焦点，会结束旧覆盖层并
> 在当前工作区自动重新开始一次截图；按 `Esc` 正常取消不会触发重来。

### 选区的加 / 减区域（扩展）

> 选区加减是 pin-tool 的扩展：借鉴 snow-shot（GPL-3.0）的**行为**，
> 实现独立编写（互不重叠的整数矩形集合）。规格已归档，不随本仓库分发。

标注阶段工具栏**第三行左侧**（「重选」右侧）有「**＋ 区域**」「**－ 区域**」两个按钮：

1. 点「＋ 区域」后工具栏暂时隐藏，十字光标拖一个矩形，把它**并进**当前选区；
   点「－ 区域」则从选区里**减掉**那一块。
2. 拖拽过程中实时预览最终形状（合并后的边框、被挖掉的洞都会立刻变暗）；
   松开左键即提交，`Esc` 或右键恢复到操作前的形状（不影响已有标注）。
3. **减到空会被拒绝**并保留原选区，避免“截图整个消失”。
4. 提交后如果结果又变回一个完整矩形，选区恢复原来的行为：可以拖边缘缩放、
   按住 `Space` 移动、方向键微调。
5. 一旦是**多块或带洞**：
   - 洞在复制/保存的 PNG 与剪贴板里是**真正的透明像素**（不是盖一层白/黑）；
   - **贴图**时洞/两块之间的间隙会填成**不透明黑白棋盘蒙板**：贴图是浮在桌面上的参考图，
     保持透明会让被减掉的内容从背后的实时桌面透回来（原地钉图等于没减），
     棋盘格在任何背景上都读得出「这块不属于截图」。贴图窗口里的「复制 / 另存为」
     得到的是蒙板版本（与屏幕上看到的一致）；
   - **Windows** 与 **Linux X11/XWayland** 的贴图右键菜单多一项
     「空白区域：透明 + 鼠标穿透」：洞恢复真透明，并从命中区域里挖掉，
     点击直接落到下面的窗口；再点一次切回棋盘蒙板。
     Windows 用 `SetWindowRgn`，Linux 用 XShape 的 ShapeInput（无合成器时另用
     ShapeBounding 裁剪视觉）；原生 Wayland
     没有按像素输入区域协议，菜单不显示该选项。`pin_backend=auto` 在
     Wayland 会话下默认走 XWayland，所以默认贴图即可使用；
   - 洞的边界画一圈**黑白交替点线**（蒙板/穿透都画）：蒙板下区分「内容 / 被排除的区域」，
     穿透下这是唯一还能看出洞在哪的提示。右键点在洞上仍然穿透到下层（点线外侧的图片
     或阴影留白都可以右键）；菜单开在独立小窗里，不会跨到洞上被剪掉；
   - 选区不能再用拖边缘/方向键改形状（会与形状不一致）——继续加减，或点「重选」重来；
   - 滚动截图按钮禁用并提示「滚动截图只支持实心矩形选区」；
   - OCR 上传前会把透明区域 flatten 到白底（很多 OCR 服务把透明当黑块）。
6. 带洞/多块的形状会写入历史（新字段，旧记录照常读取），`snip --last`
   与 `,` / `.` 回放都会恢复同样的形状；分辨率变化时形状按 bbox 的比例一起换算。
7. 每次提交的加减都能撤销：`Ctrl+Z` / 工具栏撤销按**时间顺序**回退最近一步，
   区域增删与标注编辑共用同一条历史（`Ctrl+Shift+Z` 重做）；撤销后选区会恢复到
   操作前的形状和精确位置。区域手势还没松手时按 `Ctrl+Z` 等于放弃本次拖拽；
   「重选」、切换历史底图会清空历史。

> 兼容性提醒：透明洞在**不支持 alpha 的应用**里粘贴可能显示为黑底或白底。
> 需要不透明结果时，先贴图再用「另存为」或截图后重新贴一次。

### 滚动截图（长图，仅 Windows）

> 滚动截图是 pin-tool 的扩展；规格见 [`DESIGN.md`](DESIGN.md) 的滚动截图一节。

1. 按 F1 截图，圈选只包含滚动内容的区域（建议避开固定表头/页脚），进入标注。
2. 点击工具栏「滚动截图」。按钮要求选区至少 **16×64px**，并且截图由守护进程启动；
   选区带洞/多块（「＋/－ 区域」的结果）时按钮禁用——拼接按整块矩形对齐新帧，
   形状不是矩形就没有意义。直接运行 `pin-tool snip` 时按钮禁用，
   因为隐藏会话需要全局 F1/F3 才能结束。
3. 点击后**立即开始**，不再有 3 秒倒计时；覆盖层缩成 **1×1 保活窗口**（移到屏幕外），
   焦点交还截图前的目标窗口。**默认是手动滚动**：把鼠标放在选区内向下滚动，屏幕角落的
   HUD 显示帧数 / 高度；抓取期间保留选区描边，HUD 鼠标穿透、不抢焦点。**按 F3 结束**，
   或**向上滚一段**（滚轮/触摸板均可，约半个滚轮齿；不要求光标停在选区内），
   长图随即进入预览；
   **再按 F3 贴图**。**Esc 取消**：结束滚动并回到原来的选区界面，不进入预览。
   手动模式不会因为停顿、页面无变化或连续对不上而自动结束，只有
   90 秒 / 2400 帧 / 20000px / 256MB 的上限；滚得太快或重叠不足时，HUD 会提示
   「这一步跨太大，请小步滚动」；连续对不上时提示「已跳过一段，按 F3 结束」。触摸板建议用较高的
   选区并小步滚动：画面有变化时按 40ms 追帧，停住后放慢到 120ms。
4. **过渡开关**：需要旧的自动滚动时，启动守护进程前设置 `PIN_TOOL_SCROLL_AUTO=1`。
   自动模式优先向选区中心下的目标窗口投递 `WM_MOUSEWHEEL`（不移动光标、不抢前台）；
   只有在**一次都没追加过内容**时，连续两轮没有新增才回退到 `SendInput` 真实注入；
   已经拼过内容后连续无新增按「到底」处理，不再移动光标或抢前台。目标窗口以管理员身份
   运行时，两种方式都会被 UIPI 拦截，HUD 会说明原因；手动滚动仍然可用。
   抓屏只抓选区（GDI），滚轮后轮询到画面稳定再拼接，通常约 0.3–0.5 秒/帧。
   自动模式**到底就自动结束**：连续 3 帧（数秒）没有新增内容才进入预览，避免页面动画/
   懒加载被误判成到底；如果**一次都没有**新增（例如圈到了固定背景、图片、表头），会按
   约 1.5 秒的预算继续观察（至少 3 轮）再判定，然后提示「选区里没有检测到滚动」并恢复
   原选区——这时重新圈住会滚动的正文即可。**F1/F3** 仍可随时提前结束；20 秒没有任何
   滚动会取消。原窗口恢复前台；首选的消息投递完全不碰鼠标，只有「从未追加过内容」而
   回退到 `SendInput` 时才会在注入瞬间把指针移到选区中心并立即还原。
5. 预览把整张长图按屏幕高度的 **80%** 等比缩放并居中（宽度随比例变化，不再铺满屏宽）；
   图片很长时会整体变小。可使用全部标注工具；Enter/Ctrl+C/Ctrl+S/Ctrl+B/F3 与普通截图一致。
6. 长图贴图从原选区左上角开始；高于屏幕时初始缩放适配屏高（最低 10%）。
7. 长图写入历史并保存整张底图，可用 `,` / `.` 回放：回放进入长图视口（整页选区、滚轮浏览，
   可继续标注），但不提供「重选 / ＋－区域 / OCR / 滚动截图」，也不会在原底图上再次滚动拼接；
   `--last` 仍跳过滚动长图。

限制：会话期间目标窗口要保持原位；固定表头、较高的固定页脚、重复条纹、视频/动画、
贴图遮挡抓取区域都会导致重复/缺行或无法匹配（4–16px 且有纹理的窄底栏会自动剔除）。
手动滚动时一次滚太多会让相邻帧没有足够重叠，HUD 会提示慢一点/小步滚动；纯色区域没有
像素信息，长图里这段高度会被折叠掉，但内容本身不会丢。向上滚结束有两条通道：鼠标滚轮
由只读低级钩子直接识别；精确触摸板的事件不一定经过该钩子，此时用像素回退搜索（能识别
仍在已拼画布范围内的回退，最多向上找约 6 屏）。如果已经退到本次截图起点之前，像素上
无法判断方向，请按 **F3** 结束或 **Esc** 取消。极少数环境装不上钩子时同样用 F3/Esc。
选区太矮（如只有 64px）时一次触摸板滑动就可能跨过整个选区，建议圈住更高的区域。
自动模式每格约 120，不同应用一格的像素不同；页面持续动画时，稳定帧轮询会到 0.9 秒上限，
抓到的帧仍可能与上一帧错位。
Windows 调试构建可用 `PIN_TOOL_DEBUG=1` + `Ctrl+Shift+L`
直接开始滚动截图，或用 `PIN_TOOL_SCROLL_FIXTURE=<png>` 打开长图夹具；发布构建不包含这两个入口。
日常启动不生成诊断日志或逐帧文件。发布构建需要排查时显式加
`--debug`：当前进程及 daemon 派生的截图/贴图进程（Windows 上是 `pin-toolw.exe`）都会把带时间、
PID、线程名的详细日志追加到 `~/.cache/pin-tool/debug.log`
（Windows 为 `%LOCALAPPDATA%\pin-tool\debug.log`），包含 UI 帧号、开始抓取、窗口收缩/HUD、
每帧抓屏开始/结束与退出码；超过 8MB 会轮转为 `debug.log.1`，`.1` 已存在时改用
`debug.log.archive-…` 唯一归档，最多保留 3 份。
再加 `--debug-dump <目录>` 会保存前 30 帧、最后一帧和最终长图（总量约 96MB，编码在后台线程；
队列满时只丢转储帧，不阻塞采样）。`PIN_TOOL_DEBUG` / `PIN_TOOL_SCROLL_DUMP` 环境变量仍作为
底层等价开关。

### 贴图窗口

| 按键/操作 | 行为 |
| --- | --- |
| 左键拖拽 | 移动窗口（交给窗口管理器） |
| 方向键 / `Shift+方向键` | 移动窗口 1pt / 10pt |
| 滚轮 | 缩放 10%–800% |
| 右键 | 复制、复制图片路径、另存为、OCR 识别文字、缩放、关闭、销毁 |
| `Ctrl+C` / `Ctrl+S` | 复制 / 保存当前贴图 |
| `Esc` / 双击 | 关闭（进入关闭栈，下一次粘贴可恢复） |
| `Shift+Esc` | 销毁（删除临时图片，不再恢复） |

> Linux 平台：无合成器的 X11，以及为兼容旧 Xorg 自动优先使用 EGL 的 X11 会话
> （如 UOS 20），贴图四周为 2pt 实色等宽细边，不显示透明阴影；正常 GLX / Wayland /
> XWayland 仍为 6pt + 阴影。

## OCR（扩展）

截图工具栏的「OCR」按钮和贴图右键菜单的「OCR 识别文字」会把选区/贴图图片发给
**可配置的 OpenAI 兼容视觉接口**，默认是智谱
[GLM-4.6V-Flash](https://docs.bigmodel.cn/cn/guide/models/free/glm-4.6v-flash)（免费）。
按钮的悬浮提示里写明了「图片会上传」。

- **配置（首选项 → OCR）**：三项都可改，默认智谱——
  - **API Key**：`open.bigmodel.cn` 创建；换厂商时改成该厂商的 Key。
  - **接口地址**：默认 `https://open.bigmodel.cn/api/paas/v4/chat/completions`。
    任何 OpenAI 兼容的 `/chat/completions` 都行；只写 base（如
    `https://dashscope.aliyuncs.com/compatible-mode/v1`）保存时会自动补全。
  - **模型**：默认 `glm-4.6v-flash`。实测 `glm-4v-flash` 更稳更快（小图约 1 秒、
    高峰期几乎不 429，大图略慢），点击「恢复智谱默认」可随时回到默认值。

  只存本机 `config.json`；`pin-tool config` 输出时对 Key 打码（`abcd****wxyz`）。
  留空时点 OCR 会提示去首选项，截图浮层不关闭。
- **结果窗**：独立进程，识别完成默认自动复制（首选项可关）；文本可编辑，按钮为
  复制 / 另存为 / 重新识别 / 关闭；Esc 关闭。窗口关掉就等于放弃这次识别。
- **并发与重试**：默认厂商限并发 1，所以本工具用跨进程文件锁（`runtime/ocr.lock`）
  全局串行，最长等 120 秒（换成不限并发的厂商也一样串行，行为可预测）；
  每次请求 60 秒超时，遇到 408/429/5xx/网络错误最多 8 次尝试，退避
  2→3→5→8→12→15→20 秒。智谱免费档高峰期 429 很常见（实测 5 秒间隔连发
  10 次仅成功 2 次），重试是常态而不是故障。
- **图片处理**：只发选区；长边超过 2048 px 等比缩小；重新编码 PNG，不带 EXIF/路径；
  以标准 `data:image/png;base64,…` 发送（智谱、阿里云百炼、Ollama 都认）。
- **命令行**：`pin-tool ocr <图片>` 把正文打到 stdout，退出码 `0` 成功 /
  `2` 未配置 key / `3` 网络或 HTTP 失败 / `4` 未识别到文字 / `5` 排队超时。
- **环境变量覆盖**（开发/救急，不落盘）：`PIN_TOOL_OCR_API_KEY`、`PIN_TOOL_OCR_BASE_URL`、
  `PIN_TOOL_OCR_MODEL`、`PIN_TOOL_OCR_THINKING=on|off`。指向非智谱地址时默认不发送
  `thinking` 字段（少数服务会因未知字段 400）。
- **其他厂商示例**：

  ```bash
  # 阿里云百炼 qwen-vl-ocr（专用 OCR 模型，按量计费）
  PIN_TOOL_OCR_BASE_URL=https://dashscope.aliyuncs.com/compatible-mode/v1 \
  PIN_TOOL_OCR_MODEL=qwen-vl-ocr \
  PIN_TOOL_OCR_API_KEY=sk-xxx \
  pin-tool ocr ./screenshot.png

  # 本地 Ollama + Qwen2.5-VL（不出网；模型名以本地实际拉取的为准）
  ollama pull qwen2.5vl:7b
  PIN_TOOL_OCR_BASE_URL=http://127.0.0.1:11434/v1 \
  PIN_TOOL_OCR_MODEL=qwen2.5vl:7b \
  PIN_TOOL_OCR_THINKING=off \
  pin-tool ocr ./screenshot.png
  ```

- **日志**：`--debug` 只记录尺寸/体积/状态码/耗时，不记录识别正文或响应体；
  OCR 正文不写入截图历史。
- 滚动截图（长图预览）不显示 OCR 按钮。

## 剪贴板历史（扩展，Linux：UOS 20 / Ubuntu；Windows 10/11）

- **入口**：全局热键 `Alt+V`（首选项可改绑）、托盘右键菜单「剪贴板历史」；面板单实例常驻，再按一次切换关闭，`Esc` 关闭。
- **捕获**：守护进程运行期间，Linux 通过 XFixes 监听 X11/XWayland 的 `CLIPBOARD` 拥有者变化（不监听 PRIMARY、不轮询），UOS 20 X11 直接可用，Ubuntu GNOME Wayland 依赖 XWayland 镜像，没有 XWayland/XFixes 时监听停用并提示原因；Windows 10/11 通过 `AddClipboardFormatListener` 接收 `WM_CLIPBOARDUPDATE` 通知后读取系统剪贴板。
- **内容**：只记录 UTF-8 纯文本与静态位图图片；混合格式位图优先于纯文本。空内容跳过；纯空白文本照常记录；SHA-256 全局去重，重复内容提前到最新；OpenPinTool 自己复制的内容（截图、OCR、复制路径、历史写回）也照常记录并由去重提前。
- **容量**：默认最多 500 条（首选项 1–5000），总容量固定 200MB，超出淘汰最旧。单条上限 50MB；超限图片若同一次复制另有纯链接文本（去空白后单行、≤8KB 的 `http/https/ftp` URL）只记录该链接，否则跳过本次捕获且不动已有历史。不提供收藏/固定。
- **隐私**：Linux 检测到 `x-kde-passwordManagerHint`、Windows 检测到 `ExcludeClipboardContentFromMonitorProcessing` 等标准敏感标记时跳过该条；未标记的应用无法可靠识别，可在首选项关闭记录或使用「清空剪贴板历史…」。
- **面板**：左侧列表（最新在前）+ 右侧预览（文本可选中，图片等比缩放；文本预览最多显示前 5000 字符），顶部搜索框执行大小写不敏感子串匹配（不是 fzf 子序列匹配）；`↑/↓` 或 `Ctrl+P/N` 选择，`Enter`/双击写回剪贴板并关闭，`Esc` 关闭；搜索框为空时 `Delete` 删除选中项，`Ctrl+Delete` 始终可删。写回只改剪贴板，不自动注入 `Ctrl+V`，也不直接贴图/OCR；Linux/X11 下超长文本写回会自动分块。
- **窗口**：UOS/X11 普通无边框 X11 窗口，在鼠标所在显示器工作区居中并请求跳过任务栏；Ubuntu Wayland 下优先以 XWayland 启动（关闭时尽量恢复 GNOME 输入源），无 XWayland 时由合成器摆放原生窗口；Windows 为无边框工具窗口、不进任务栏，在鼠标所在显示器居中。
- **数据位置**：默认 Linux `~/.local/share/pin-tool/clipboard-history/`、Windows `%LOCALAPPDATA%\pin-tool\clipboard-history\`（`index.json` + `blobs/`，与截图历史分离，文件权限 0600）；可在首选项 → 剪贴板历史「历史目录」改为任意绝对路径（支持 `~`），保存时自动创建目录。更换目录只影响之后的读写，不会迁移或删除旧目录里的历史，CLI/面板/捕获立即按新目录生效。
- **命令行**（调试/脚本，不依赖外部选择器）：

  ```bash
  pin-tool clipboard list            # 每行 `<id>\t<预览>`，最新在前
  pin-tool clipboard decode <id>     # 输出原始内容（文本字节 / PNG 图片）
  pin-tool clipboard delete <id...>  # 删除指定条目
  pin-tool clipboard clear           # 清空全部剪贴板历史
  ```

## 结构

以下路径相对 `pin-tool/`：

```
src/
  main.rs        控制台入口：调用库的 entry（与 pin-toolw.exe 共用）
  lib.rs         库入口与命令分发（两个二进制共用）
  bin/pin-toolw.rs  Windows 无控制台入口（windows-gui feature）
  cli.rs         参数定义、输出模式、解析期校验
  commands/      snip / paste / pin / capture / images / history / clipboard / ocr 各一条命令
  preferences/   mod、draft（草稿/校验）、actions（保存与自启事务）、window（egui 窗口）
  runtime.rs     SIGUSR1/2、snip-active 标记、唤回失败重开标记
  snip/          mod（状态机）、selection、region（选区形状）、annotations、undo、
                 canvas、toolbar、magnifier、export、scroll（拼接主流程）、
                 scroll/back|motion|solid（回滚/先验/纯色段）、scroll_dump（转储）、scroll_worker（帧源）、
                 scroll_outline（Windows 选区描边）、scroll_wheel（Windows 滚轮观测）、
                 tall（长图预览/视口）、raise（F1 唤回重开）
  pin/           mod（窗口/透明洞/另存为）、menu（右键菜单）、runtime_watch（状态轮询）、
                 spec（参数）、state（注册表/关闭栈）、window_style（Windows 样式）、
                 x11_shape（X11 透明洞输入区域）
  ocr/           mod（GLM 调用/排队/重试/预处理）、view（结果窗进程）
  capture/       mod（多屏拼合）、portal、pipewire、display、region（GDI 选区抓取）
  daemon/        mod（单实例/路由）、host（平台事件循环）、ipc / ipc_windows、
                 protocol、tray、snip_worker（预热 worker 池）、
                 hotkeys（mod / x11 / wayland / gnome 控制器）
  history/       mod（记录/回放/裁剪）、index（schema/锁）、images（底图目录/回收）、tests
  platform/      Wayland/进程探测、Windows 前台窗口、wayland_parent、win_event（事件封装）
  model/         mod（Tool/Shape/render）、raster、text
  icons.rs       工具栏按钮的 SVG path 常量（Lucide）；icons/preview 为开发期预览
  brand.rs       应用图标母版（窗口/托盘图标；exe 图标由 build.rs 嵌入）
  renderer.rs    渲染后端选择与 wgpu 重拉（Windows）
  logging.rs     --debug 日志与本地时间
  notify.rs      Windows Toast / notify-send
  snip_control.rs Windows 截图控制事件（raise / pin，本地命名事件）
  clipboard.rs   剪贴板图片/文本
  clipboard_history/  剪贴板历史（扩展）：store（索引/去重/容量）、hash（SHA-256）、status、
                 capture（Linux XFixes 监听与采集）、capture_windows（Windows 剪贴板监听）、panel（内置面板与单实例控制）
  config.rs      JSON 配置（加载告警、默认值）
  autostart.rs   Linux XDG 自启与 app id 条目；windows 子模块负责注册表 Run 值
  hotkey.rs      组合键解析、规范化与 portal trigger
  hotkey_runtime.rs  hotkeys.json 状态文件与重绑决策
  open_path.rs   跨平台打开文件/目录（xdg-open / open / cmd start）
  fsutil.rs      原子写、PNG、临时图回收
  font.rs        系统 CJK 字体探测与 egui 字体注册
  ui_snapshot.rs 无窗口 egui 快照渲染（仅测试）
assets/          DejaVuSans（文字标注离屏渲染）、app-icon.png / app-icon.ico（应用图标）
```

标注几何一律以**截图像素**存储，展示时除以 `scale` 转到 egui 点坐标，导出时统一
光栅化再裁剪。因此导出的 PNG 不受缩放影响。

界面文案为中文。启动时会从系统字体目录加载一个 CJK 字体（Noto Sans CJK SC /
文泉驿 / 微软雅黑 / 苹方），同时用于屏幕 UI 与文字标注的离屏渲染；找不到时回退到
内置 DejaVu（仅拉丁字符）。

## 验证记录

> 历史快照（Linux/Xvfb、GNOME 50、Windows 11 的逐项结果）由维护者在私有归档中保存，不随本仓库分发。
> 当前基线与仍待实机验收项见 DESIGN.md；日常回归只需 cargo test，新结论写进 CHANGELOG.md 对应版本。

## Wayland 抓屏实现

GNOME Wayland 默认走 `org.freedesktop.portal.Screenshot`：程序建一个 1×1 的
`xdg_toplevel` 作 parent，portal 返回一张静态 PNG（不建立持续 PipeWire 流，没有录制指示）。
其他平台与 wlroots 仍用 `xcap`；`PIN_TOOL_SCREENCAST_FALLBACK=1` 可显式回退到
ScreenCast + PipeWire（会短暂出现录制指示）。实测耗时与实现细节见
[`DESIGN.md` §4.1](DESIGN.md)。

首次截图时 GNOME 会询问一次“是否允许截图”，允许后权限按应用记录，后续静默。
权限被拒绝时可以清除后重试：

```bash
gdbus call --session --dest org.freedesktop.impl.portal.PermissionStore \
  --object-path /org/freedesktop/impl/portal/PermissionStore \
  --method org.freedesktop.impl.portal.PermissionStore.DeletePermission \
  screenshot screenshot wezterm
```

（把 `wezterm` 换成弹窗里显示的应用名；从托盘启动时通常是 `pin-tool`。）

## 常驻模式（托盘 + 全局热键）

```bash
pin-tool daemon        # 也可以直接运行 pin-tool（无子命令时默认进入守护进程）
```

- 托盘菜单：截图 / 贴图 / 剪贴板历史 / 首选项… / 打开配置目录 / 退出。
- 同一个用户只允许一个守护进程。
- 热键来自 `config.json` 的 `snip_hotkey` / `paste_hotkey` / `clipboard_hotkey`（默认 F1 / F3 / Alt+V；旧字段名
  `hotkey_snip` / `hotkey_paste` 仍兼容）。改键后约 1 秒内自动重绑，无需重启；
  实际生效的键位与错误写在 `$XDG_RUNTIME_DIR/pin-tool/hotkeys.json`，干净退出时删除。
- 后端由 `hotkey_backend` 选择：`auto`（默认，GNOME 用系统自定义快捷键、其他 Wayland 用
  GlobalShortcuts portal、X11 用 XGrabKey）、`portal`、`gnome-custom`。GNOME 默认不用 portal
  是因为它在应用网格/概览里不投递（上游限制）。
- 键位冲突、portal 未采用新键、`gnome-custom` 初始化失败时的回退与错误提示见
  [`DESIGN.md` §4.5](DESIGN.md)。托盘依赖 StatusNotifierItem 宿主（Ubuntu 的 AppIndicator 扩展）。

开机自启与应用标识（推荐在首选项里操作，下面是等价的手动步骤）：

```bash
# 首选项里勾选「开机时自动启动」会自动创建以下两个文件；手动安装仍可用于打包/救援
mkdir -p ~/.config/autostart ~/.local/share/applications
cp pin-tool/packaging/pin-tool-autostart.desktop ~/.config/autostart/
# portal 用 app id 存储全局快捷键权限，必须与 daemon/mod.rs 里的 APP_ID 同名
cp pin-tool/packaging/pin.tool.PinTool.desktop ~/.local/share/applications/
```

应用菜单项：`pin-tool/packaging/pin-tool.desktop` 可复制到 `~/.local/share/applications/`。

### UOS / X11 热键排障（按 F1 打开系统帮助或热键无效）

- 0.7.3 起守护进程自带 X11 热键监听线程：注册失败会把真实原因写入
  `$XDG_RUNTIME_DIR/pin-tool/hotkeys.json`，线程异常退出会自动重建，不会再用
  `actual: F1 / error: null` 假报可用。
- **内网云桌面升级步骤**：解压新的 `pin-tool-<版本>-uos20-x86_64.tar.gz`，运行包内
  `./install.sh`；然后从托盘菜单点「退出」，再从桌面/启动器重新打开 pin-tool
  （或注销重新登录），让新守护进程接管热键。不需要手工改配置或重启系统。
- 如果升级后首选项仍显示 F1 注册失败（说明有其它程序做了全局 X11 grab）：托盘菜单 →
  「首选项…」→「快捷键」，录入一个空闲组合键（如 `Ctrl+Alt+F1`）并保存；无需命令行。
  贴图热键冲突同理。

## 首选项

入口有两个，打开的是同一个窗口：

- 托盘菜单「首选项…」；
- 命令行 `pin-tool preferences`。

`pin-tool config` 只打印配置路径与 JSON（`ocr_api_key` 等凭据打码）。首选项是普通窗口，
不阻塞截图/贴图；不做单实例，多个窗口保存按“后写覆盖先写”。没有图形环境时返回可读错误并非零退出。

窗口按 **常规 / 截图历史 / 剪贴板历史 / 贴图 / OCR / 快捷键 / 关于** 分组：

| 分组 | 可改字段 |
| --- | --- |
| 常规 | 默认输出（复制到剪贴板 / 快速保存 / 贴到屏幕）、Quick Save 目录、开机时自动启动 |
| 截图历史 | 历史目录、`,` / `.` 是否在最早/最新历史间循环（换目录不会删除旧历史） |
| 剪贴板历史 | 启用记录、历史目录（默认按平台放在本地数据目录，换目录不迁移/删除旧历史）、最大条数（1–5000）、监听状态、清空确认 |
| 贴图 | 贴图后端（自动 / 原生 Wayland / X11）、关闭后仍可恢复的贴图数量（0–50，0 表示不可恢复） |
| OCR | 接口地址、模型名、API Key（密码框 + 「显示」）、识别成功后自动复制；默认智谱，可改任意 OpenAI 兼容服务 |
| 快捷键 | 截图热键、贴图热键（默认 `F1` / `F3`）；热键后端（自动 / XDG portal / GNOME 自定义快捷键） |
| 关于 | 配置文件路径、「打开配置文件」「打开配置目录」、自启与 app id 条目路径 |

- 「恢复默认」会重置显示类设置，但**保留 OCR API Key**（凭据不是显示偏好）；要清空请手动删掉文本框内容再保存。
- `screencast_restore_token` 不出现在界面上，保存时原样保留，不会让 Wayland 抓屏重新授权。
- 目录字段支持 `~/图片/PinTool` 或 Windows 写法 `~\Pictures\PinTool`，保存时展开为绝对路径并创建目录；空值、相对路径、同名文件占位都会在字段下方给出中文错误。
- 没有原生文件/目录选择器：目录用文本框 + 「打开目录」按钮，避免引入新依赖。

**保存与取消**：字段就地校验，无修改或存在校验错误时「保存」不可用；保存为原子写，
成功后关闭窗口，失败（只读、磁盘满、目录不可写）保留窗口并显示原因。保存后无需重启：
下一次截图/粘贴/贴图读取新配置，守护进程约 1 秒内自动重绑热键；已打开的贴图窗口不受影响。
「取消」/`Esc`/标题栏关闭在有未保存修改时先确认；「恢复默认」也先确认（开机自启保持现状）。

**开机自启**：勾选/取消是即时动作，不经过「保存」——立即把 `autostart` 写进 `config.json`
并创建/删除自启条目，失败时回滚勾选与条目。条目使用当前可执行文件的绝对路径，不依赖 `PATH`；
只影响下一次登录。打开窗口时以 desktop 文件的**实际状态**为准，与配置不一致会提示；
「取消」不会撤销已经点击的自启。点击只改 `autostart` 一个字段，其它未保存的草稿不会落盘。

**应用标识**：普通保存和点击自启时都会确保 `pin.tool.PinTool.desktop` 存在且指向当前可执行文件
（Wayland 全局热键的 app id）；关闭自启**不会**删除它，否则已授予的热键权限会一起失效。
自启条目存在但 `Exec` 过期时，保存会顺带修正；文件不存在则不会因为保存而创建。

**热键**：共三个动作（截图 / 贴图 / 剪贴板历史），默认 `F1` / `F3` / `Alt+V`，可在首选项改绑。
支持 `A`–`Z`、`0`–`9`、`F1`–`F24`、`PrintScreen`、`Insert`、`Delete`、`Home`、`End`、
`PageUp`、`PageDown`、方向键、`Space`、`Tab`；字母、数字、`Space`、`Tab` 必须带至少一个
修饰键（`Ctrl` / `Alt` / `Shift` / `Super`），功能键、`PrintScreen` 与导航键
（`Insert`/`Delete`/`Home`/`End`/`PageUp`/`PageDown`/方向键）可单独使用；重复修饰键、
未知键名、只有修饰键、任意两个动作绑定同一组合键都会报错。可以用「录制」按钮或直接输入，
录制时 `Esc` 取消并保留原值。键名只接受规范写法（`PrintScreen`、`PageUp`、`Up` 等），
`PRINT`、`PAGE_UP`、`ARROWUP` 等别名会报“暂不支持”。

- **录制限制**：egui-winit 0.31 在 Linux 不暴露 `Super` 修饰键，也收不到 `PrintScreen`；
  这两类组合请在文本框里直接输入（如 `Super+F5`）。使用它们时界面会显示警告，但不阻止保存。
- 保存后生效方式：X11 重新 `XGrabKey`；GNOME 自定义快捷键改 gsettings；Wayland portal
  只能提交请求（最终键位由 portal/合成器决定，可能弹授权框）。界面上的「当前实际」来自
  `hotkeys.json`；守护进程未运行时显示「保存后下次启动生效」。

## 贴图窗口与“始终置顶 / 不占 Dock”

GNOME Wayland 没有给普通客户端设置窗口层级、隐藏任务栏图标的协议，所以默认走
**XWayland**（`pin_backend: "auto"`）：贴图不占 Dock、始终置顶，按原始像素显示；
代价是合成器会缩放一次，清晰度略降（原理与换算见 [`DESIGN.md` §5.2](DESIGN.md)）。

更在意清晰度可切回原生 Wayland：

```json
{ "pin_backend": "wayland" }
```

此时严格 1:1 像素，但 **GNOME 下无法置顶、也无法隐藏 Dock 图标**；可以按 `Alt+Space`
手动勾选“始终置顶”。

### 贴图交互

| 操作 | 行为 |
| --- | --- |
| 左键拖动 | 移动贴图（关闭后按拖动后的位置恢复） |
| 方向键 / `Shift+方向键` | 移动窗口 1pt / 10pt |
| 滚轮 | 缩放 10%–800%，窗口尺寸跟随；关闭后恢复同一比例 |
| `Ctrl+C` / `Ctrl+S` | 复制 / 快速保存 |
| 右键菜单 | 复制、复制图片路径（`@` 开头的绝对路径纯文本：文件贴图为原文件路径，截图/剪贴板贴图先快速保存 PNG 再复制该路径）、另存为（Windows 用系统对话框；Linux 缺少 zenity/kdialog 或 API 失败时回退 Quick Save 并提示路径）、缩放、关闭、销毁 |
| `Esc` / 双击 | 关闭并进入关闭栈，可被下次 `paste` 恢复 |
| `Shift+Esc` | 销毁（删除临时图片，不再恢复） |

## Windows 版本

- 入口：`pin-tool.exe` 是控制台入口（CLI/排错）；`pin-toolw.exe` 是 Windows 子系统入口，
  开机自启与 daemon 派生的截图/贴图/首选项都用它，不弹控制台窗口。
- 常驻：托盘菜单与 Linux 一致；F1 截图、F3 贴图，可在首选项改键；改键约 1 秒内重绑，
  冲突时保留旧键并在 `hotkeys.json` 写中文错误。
- 截图进行中再按截图键会唤回覆盖层；按贴图键会贴当前画面（与 Ubuntu 共用逻辑）。
- 自启：写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 的 `Pin Tool` 值，
  数据为 `"<pin-toolw.exe>" daemon`；关闭只删这个值。
- 目录：配置 `%APPDATA%\pin-tool\config.json`；历史/运行时/缓存
  `%LOCALAPPDATA%\pin-tool\`。
- 外部触发：`pin-tool trigger snip|paste` 通过本地命名事件
  （`Local\pin-tool-<用户名>-snip|paste`）控制运行中的 daemon。
- 通知：Win10+ Toast；未安装程序没有自己的 AUMID，来源会显示为 Windows PowerShell。
- 构建与打包见“构建”；发布 zip 内含两个 exe。

### 渲染后端（OpenGL / wgpu 回退）

- 默认 `PIN_TOOL_RENDERER=auto`：**先 OpenGL（glow）**，初始化失败才换 wgpu
  （D3D12；没有显卡驱动时由系统自带的 WARP 软件光栅器接管）。
- daemon 启动时（开机自启或双击 `pin-toolw.exe`）会用 WGL 探测一次 `GL_VERSION`，
  结果写入 `%LOCALAPPDATA%\pin-tool\runtime\renderer`；之后派生的截图/贴图/首选项
  进程直接读缓存，不会每个窗口都先失败一次。预检只在缓存缺失或缓存为 `glow` 时
  改写；已经因真实 glow 失败落到 `wgpu` 的缓存会保留，避免每次启动都重试一次
  已知失败的路径。
- 强制指定：`set PIN_TOOL_RENDERER=wgpu`（或 `glow`），排障用。显式 `glow` 初始化
  失败会直接报错，不会静默改成 wgpu；只有默认 `auto` 才自动回退。删除
  `runtime\renderer` 可让下次启动重新探测（缓存为 wgpu 时也只有删除后才会重新尝试
  glow）。
- 发布包**不包含**任何第三方 `opengl32.dll`；Mesa 之类的软件 OpenGL 只作为临时
  排障手段，不属于交付物。
- 无 GPU 时覆盖层和贴图由 CPU 光栅化，帧率明显低于有显卡的机器；wgpu 下贴图窗
  不支持逐像素透明，四周改为 1.5pt 实色细边（正常 OpenGL 环境仍是 6pt + 阴影）。

### Windows 性能

- 4K（3840×2160）抓屏约 100–120ms；覆盖层首帧约 300ms，抓屏与窗口初始化已重叠。
- 贴图临时文件使用 `.pinraw`（原图直传），跳过 PNG 编解码；历史记录仍存 PNG。
- release 使用 `lto = "thin"`、`codegen-units = 1` 并去掉符号表；如仍觉慢，可把程序目录加入
  Windows Defender 排除项（需管理员）：
  `Add-MpPreference -ExclusionPath "D:\path\to\pin-tool"`。
- 尚未实现：DXGI Desktop Duplication 抓屏。

## 已知限制

- **滚动截图（仅 Windows）**：需要守护进程托管；固定表头/页脚、重复条纹、视频/动画会导致
  重复或停止；提权目标（UIPI）与只认 Raw Input 的应用会转手动或提示检查选区。
  Ubuntu 26.04.1 LTS / GNOME Wayland 不提供入口；长图可参与 `,`/`.` 回放（`--last` 仍跳过），也不支持横向拼接。
  详细判定与阈值见 [`DESIGN.md` §4.2.1、§6](DESIGN.md)。
- **Wayland**：合成器不允许应用自行定位窗口；覆盖层只取 portal 返回的那一路画面。
- **Windows**：贴图窗口已跟随所在显示器缩放（0.6.4），抓屏与坐标换算仍按主屏缩放；
  只在代码层兼容 Win10，验收基线是 Win11；
  Toast 在未安装程序上来源显示为 Windows PowerShell。
- **热键**：Linux 录制拿不到 `Super` / `PrintScreen`，需手输；Wayland 最终键位由 portal 决定。
- **历史 / 贴图**：历史底图永久保存，超过 200MB 每档提示一次，需手动清理
  `~/.local/share/pin-tool/history/images/`（Windows 在 `%LOCALAPPDATA%\pin-tool\history\images\`）；
  关闭栈在登录会话结束后不保留（Windows 的运行时目录在 `%LOCALAPPDATA%\pin-tool\runtime`）；
  贴图是独立进程，关闭主进程不会回收。
- 文字标注预览用 egui 字体、导出用 ab_glyph，字宽/行高可能差 1–2px。
- 范围外：窗口自动检测、图片分组、多显示器完善、白板、打印、更新检查、多语言、
  剪贴板富内容、自动保存策略、贴图缩略图、光标/倒计时；热键只保留两个动作，无总开关。
- 其余平台差异与取舍见 [`DESIGN.md` §5.2、§6](DESIGN.md)。
