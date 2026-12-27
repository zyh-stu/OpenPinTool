纯Vibe Coding，图一乐   
专业的还得是 snipaste/pixpin/snow shot/等

# pin-tool

跨平台截图 / 贴图小工具：**截图 → 标注 → 复制 / 保存 / 贴图到屏幕**。

> - 最终用户精简手册：[`pin-tool/packaging/USER-MANUAL.txt`](pin-tool/packaging/USER-MANUAL.txt)（随发布包分发）
> - 行为细节、平台取舍与关键不变式：[`DESIGN.md`](DESIGN.md)
> - 版本差异：[`CHANGELOG.md`](CHANGELOG.md)

## 目录

- [功能概览](#功能概览)
- [平台支持](#平台支持)
- [构建](#构建)
  - [Linux](#linux)
  - [Windows](#windows)
- [快速使用](#快速使用)
  - [命令行](#命令行)
- [快捷键](#快捷键)
  - [全局热键](#全局热键)
  - [截图界面](#截图界面)
  - [贴图窗口](#贴图窗口)
- [扩展功能](#扩展功能)
  - [选区加 / 减区域](#选区加--减区域)
  - [滚动截图（仅 Windows）](#滚动截图仅-windows)
  - [OCR 文字识别](#ocr-文字识别)
  - [剪贴板历史（Linux / Windows）](#剪贴板历史linux--windows)
- [配置与首选项](#配置与首选项)
- [常驻模式与托盘](#常驻模式与托盘)
- [平台差异与排障](#平台差异与排障)
  - [Linux / Wayland](#linux--wayland)
  - [Windows 说明](#windows-说明)
  - [UOS / X11 热键排障](#uos--x11-热键排障)
- [已知限制](#已知限制)
- [项目结构](#项目结构)
- [文档与验证](#文档与验证)

## 功能概览

| 能力 | 说明 |
| --- | --- |
| 截图 | 拖拽选区并实时显示像素尺寸；`--area/--size/--full` 预选；GNOME Wayland 优先 Screenshot portal |
| 冻结屏幕 | 进入截图时冻结整块虚拟屏幕，选区外压暗 |
| 标注 | 矩形、椭圆、直线、箭头、铅笔、荧光笔、马赛克、文字、橡皮；支持撤销 / 重做、重选与标注微调 |
| 放大镜 + 取色 | 按住 `Alt` 显示 8× 放大镜与像素坐标，`C` 复制 `#RRGGBB` |
| 选区形状 | 矩形加 / 减区域，可形成多块或带洞选区；洞在导出文件中为透明像素，贴图支持棋盘蒙板与鼠标穿透（Windows / X11） |
| 截图历史 | 底图与选区保存；`,` / `.` 切换并恢复位置；`snip --last`；`history prune/clear` 按预算清理 |
| 贴图 | 无边框、始终置顶（Wayland 默认走 XWayland）、1:1 像素、滚轮 10%–800% 缩放、右键菜单、关闭恢复 / 销毁 |
| 剪贴板贴图 | 剪贴板是图片则直接贴，是文字则渲染成图片再贴（`paste --plain "文本"` 可显式指定） |
| 滚动截图 | 扩展，仅 Windows：选区内手动滚动拼接长图，可继续标注与贴图 |
| OCR | 扩展：截图 / 贴图调用 OpenAI 兼容视觉接口，默认智谱 `glm-4.6v-flash`，结果可编辑、另存、重新识别（识别成功默认自动复制） |
| 剪贴板历史 | 扩展，Linux + Windows：默认关闭，首选项启用后记录 UTF-8 纯文本与位图图片，`Alt+V` 打开面板搜索、预览、写回、删除 |
| 首选项 | 中文 GUI：输出、目录、热键录制、开机自启、贴图后端、OCR、剪贴板历史 |
| 命令行 | `snip` / `paste` / `pin` / `capture` / `monitors` / `config` / `preferences` / `ocr` / `history` / `clipboard` / `show-images` / `hide-images` / `toggle-images` / `trigger` / `daemon` |

## 平台支持

| 平台 | 说明 |
| --- | --- |
| Windows 10/11 | 托盘常驻、全局热键、滚动截图、剪贴板历史；验收基线为 Win11，按 Win10 API 面构建 |
| Ubuntu（X11 / Wayland） | 托盘、全局热键（GNOME 自定义快捷键 / portal / XGrabKey）、剪贴板历史 |
| UOS 20（X11） | 可用；可用 `--no-default-features` 构建纯 X11 版 |
| macOS | 仅命令行可用，托盘与全局热键尚未实现 |

详细矩阵与取舍见 [`DESIGN.md` §5](DESIGN.md)。

## 构建

需要 Rust 1.85+，在 `pin-tool/` 目录下执行。

### Linux

```bash
sudo apt install libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev \
     libxi-dev libxrandr-dev libgl1-mesa-dev libdbus-1-dev libgtk-3-dev \
     libayatana-appindicator3-dev libpipewire-0.3-dev libspa-0.2-dev \
     libclang-dev build-essential

cd pin-tool
cargo build --release
./target/release/pin-tool --help
```

只需要 X11（如 UOS 20）时可省略 Wayland / PipeWire 依赖：

```bash
cargo build --release --no-default-features
```

### Windows

需要 Rust stable（MSVC 工具链）与 Visual Studio Build Tools（MSVC v143 + Windows SDK）。
发布物静态链接 MSVC CRT，目标机器无需预装 VC++ 运行库。

```powershell
cd pin-tool
cargo build --release
# 同时产出无控制台入口 pin-toolw.exe，并打包 zip
powershell -ExecutionPolicy Bypass -File packaging\package-windows.ps1
```

> `pin-tool/.cargo/config.toml` 把 crates.io 指向国内镜像 `rsproxy.cn`（仅对本项目生效），
> 同时配置了 `net.retry` 与 Windows 静态 CRT 的 `rustflags`。要换回官方源，删除其中的
> `[source.crates-io]` / `[source.rsproxy]` 两段即可，不要整份删除。

## 快速使用

### 命令行

```bash
# 截图并复制到剪贴板（默认）
pin-tool snip

# 全屏截图，直接贴到屏幕
pin-tool snip --full -o pin

# 3 秒后截取指定区域，保存为 PNG
pin-tool snip --delay 3 --area 100 100 800 600 -o quick-save

# 把剪贴板图片 / 文件贴到屏幕
pin-tool paste
pin-tool pin ./logo.png --pos 300 200

# 不开 UI 直接抓图（排查抓屏权限 / 多屏坐标）
pin-tool capture --out /tmp/screen.png
pin-tool capture --backend portal --out /tmp/wayland.png
pin-tool monitors

# 历史清理
pin-tool history prune --max-mb 200
pin-tool history clear

# 首选项 / OCR（正文打到 stdout，进度在 stderr）
pin-tool preferences
pin-tool ocr ./screenshot.png > 文字.txt

# 常驻守护进程（无子命令时默认进入）
pin-tool daemon
```

各子命令完整参数见 `pin-tool <子命令> --help`。

## 快捷键

### 全局热键

共三个动作：**截图 `F1` / 贴图 `F3` / 剪贴板历史 `Alt+V`**，可在首选项里改绑；剪贴板历史关闭时 `Alt+V` 不绑定、不生效。
键位冲突或后端未采用时，实际状态写入 `$XDG_RUNTIME_DIR/pin-tool/hotkeys.json`
（Windows 在 `%LOCALAPPDATA%\pin-tool\runtime\hotkeys.json`）。

- 截图界面被切走（`Alt+Tab` / 切换工作区）时再按一次 `F1` 会唤回；GNOME Wayland 拉回失败时
  会结束旧覆盖层并在当前工作区重新开始截图。
- 截图 / 回溯历史时贴图窗口会临时取消“始终置顶”，结束后恢复；旧版本创建的贴图进程需重贴一次。

### 截图界面

| 按键 / 操作 | 行为 |
| --- | --- |
| 拖拽 | 选择区域 |
| 拖拽选区边缘 / 角 | 调整选区大小；按住 `Space` 拖动整体移动；`Shift` 锁定水平 / 垂直 |
| 方向键 | 选区移动 1px；`Ctrl+方向键` 向外扩 1px；`Shift+方向键` 向内收 1px |
| 单击标注 | 选中标注；拖动或方向键微调 1px，`Shift` 锁定方向 |
| `,` / `.` | 切换更早 / 更新的历史底图并恢复圈选位置；`.` 可回到当前画面；切换清空当前选区 / 标注 |
| `Alt` / `Shift` | 放大镜与取色（按 `C` 复制颜色）/ 快捷键提示 |
| `Enter` / `Ctrl+C` | 完成（Enter 按默认输出；`Ctrl+C` 固定复制到剪贴板） |
| 贴图热键（默认 `F3`） | 直接贴图（同时复制到剪贴板） |
| 工具栏「保存」按钮 | 关闭覆盖层后弹出系统保存对话框（Linux 为 zenity/kdialog，UOS 20 为 DDE 原生对话框），默认目录/文件名同 Quick Save；取消会丢弃本次截图；无可用对话框时按 Ctrl+S 的默认方式直接保存 |
| `Ctrl+S` | 保存到 Quick Save 目录或 `--save` 指定路径 |
| `Ctrl+B`（可改绑） | 快速保存为 PNG，并把 `@` 开头的绝对路径复制为纯文本；保存失败时不改剪贴板 |
| `Ctrl+Z` / `Ctrl+Shift+Z` | 撤销 / 重做（标注编辑与区域加减共用一条时间线） |
| 文字工具 | 点击输入；`Enter` 或点击别处提交，`Esc` 取消 |
| `Esc` | 取消 |

### 贴图窗口

| 操作 | 行为 |
| --- | --- |
| 左键拖拽 | 移动窗口（关闭后按拖动位置恢复） |
| 方向键 / `Shift+方向键` | 移动窗口 1pt / 10pt |
| 滚轮 | 缩放 10%–800% |
| 右键菜单 | 复制、复制图片路径、另存为、OCR 识别文字、缩放、关闭、销毁；带洞时 Windows / X11 另有「空白区域：透明 + 鼠标穿透」 |
| `Ctrl+C` / `Ctrl+S` | 复制 / 保存当前贴图 |
| `Esc` / 双击 | 关闭并进入关闭栈，可被下一次粘贴恢复 |
| `Shift+Esc` | 销毁（删除临时图片，不再恢复） |

## 扩展功能

### 选区加 / 减区域

标注工具栏「＋ 区域」「－ 区域」用矩形并入 / 挖掉选区；减到空会被拒绝，`Esc` / 右键取消本次拖拽。
多块或带洞的选区不能再拖边缘缩放，也不能滚动截图；历史、`--last` 和回放会恢复形状。
带洞贴图在支持穿透的后端上可切换「透明 + 鼠标穿透」，否则以棋盘蒙板显示。规则与边界见
[`DESIGN.md` §4.2.2](DESIGN.md)。

### 滚动截图（仅 Windows）

截图圈选滚动内容 → 工具栏「滚动截图」→ 默认在选区内**手动滚动**（HUD 显示帧数 / 高度，`F3` 结束，
向上滚一段也可结束）→ 长图预览 / 贴图 / 进入历史。需要守护进程托管，选区至少 16×64px 且必须为实心矩形。
需要旧的自动滚动时，在启动守护进程前设 `PIN_TOOL_SCROLL_AUTO=1`。
完整交互与限制见 [`DESIGN.md` §4.2.1](DESIGN.md)。

### OCR 文字识别

截图工具栏「OCR」或贴图右键「OCR 识别文字」上传到所配置的 OpenAI 兼容视觉接口；
默认智谱 [GLM-4.6V-Flash](https://docs.bigmodel.cn/cn/guide/models/free/glm-4.6v-flash)（免费）。
在首选项 → OCR 中配置 API Key、接口地址与模型（默认值、并发排队与重试见 [`DESIGN.md` §4.8](DESIGN.md)）；
图片只发选区，长边超过 2048px 等比缩小。滚动长图预览不提供 OCR。
识别成功默认自动复制结果；结果窗提供「另存为 / 重新识别 / 关闭」，编辑后可选中文本按 `Ctrl+C` 复制。

```bash
# 其他厂商示例：环境变量覆盖（不落盘）
PIN_TOOL_OCR_BASE_URL=https://dashscope.aliyuncs.com/compatible-mode/v1 \
PIN_TOOL_OCR_MODEL=qwen-vl-ocr PIN_TOOL_OCR_API_KEY=sk-xxx \
pin-tool ocr ./screenshot.png
```

`pin-tool ocr` 退出码：`0` 成功 / `2` 未配置 Key / `3` 网络或 HTTP 失败 / `4` 未识别到文字 / `5` 排队超时。

### 剪贴板历史（Linux / Windows）

默认关闭：需先在首选项 → 剪贴板历史勾选「启用剪贴板历史」并保存，守护进程才开始监听并绑定 `Alt+V`；
开关会写入配置，下次启动保持开启；关闭后停止监听、解绑 `Alt+V` 并保留已有历史。启用后记录 UTF-8 纯文本与位图图片（图片优先、SHA-256
全局去重并提前到最新）；默认最多 500 条、总量 200MB、单条上限 50MB。Linux 通过 XFixes 监听 X11 /
XWayland `CLIPBOARD`（UOS 20、Ubuntu Wayland 经 XWayland）；Windows 使用 `AddClipboardFormatListener`。

- `Alt+V` 或托盘「剪贴板历史」打开面板：搜索、预览、`Enter` 写回剪贴板，`Delete` 删除（`Ctrl+Delete` 始终可删），`Esc` 关闭；
  文本预览最多显示前 5000 字符，Linux/X11 下超长文本写回会自动分块。
- 首选项 → 剪贴板历史可启用/关闭功能、调整最大条数、查看监听状态与清空；历史目录可改（换目录不迁移 / 删除旧历史）。
- 默认目录：Linux `~/.local/share/pin-tool/clipboard-history/`，Windows `%LOCALAPPDATA%\pin-tool\clipboard-history\`。
- 命令行：`pin-tool clipboard list | decode <id> | delete <id...> | clear`。

细节（敏感标记过滤、URL 回退、窗口行为等）见 [`DESIGN.md` §4.6](DESIGN.md)。

## 配置与首选项

- 配置：Linux `~/.config/pin-tool/config.json`，Windows `%APPDATA%\pin-tool\config.json`；
  历史 / 运行时 / 缓存在 `~/.local/share/pin-tool/` 或 `%LOCALAPPDATA%\pin-tool/`。
- 首选项入口：托盘「首选项…」或 `pin-tool preferences`，分组为
  **常规 / 截图历史 / 剪贴板历史 / 贴图 / OCR / 快捷键 / 关于**。
- 字段就地校验、目录支持 `~`、原子保存；保存后下一次截图 / 粘贴 / 贴图即生效，守护进程约 1 秒内自动重绑热键。
  开机自启的勾选是即时动作，不经过「保存」；「恢复默认」保留 OCR API Key。
- `pin-tool config` 打印配置路径与 JSON（API Key 等凭据打码）。
- 热键支持字母、数字、`F1`–`F24`、`PrintScreen`、导航键等；字母 / 数字 / `Space` / `Tab` 必须带修饰键。
  Linux 录制拿不到 `Super` / `PrintScreen`，需在文本框直接输入；Wayland 最终键位以 `hotkeys.json` 的 `actual` 为准。

## 常驻模式与托盘

- `pin-tool daemon`（无子命令时默认）常驻；同一用户只允许一个守护进程。
- 托盘菜单：截图 / 贴图 / 剪贴板历史 / 首选项… / 打开配置目录 / 退出。
- 热键来自 `config.json` 的 `snip_hotkey` / `paste_hotkey` / `clipboard_hotkey`（默认 `F1` / `F3` / `Alt+V`），
  旧字段 `hotkey_snip` / `hotkey_paste` 仍兼容；`hotkey_backend` 可选 `auto` / `portal` / `gnome-custom`。
  GNOME 默认注册为系统自定义快捷键（应用网格里也能触发）；托盘依赖 AppIndicator 扩展。
- 开机自启：Linux 写 `~/.config/autostart/pin-tool-autostart.desktop`；Windows 写
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`。portal 所需的 app id 桌面文件由首选项维护。

## 平台差异与排障

### Linux / Wayland

- GNOME Wayland 抓屏走 `org.freedesktop.portal.Screenshot`（一次性静态图），首次使用会弹出一次授权；
  权限被拒后可清除后重试（把 `wezterm` 换成弹窗里的应用名，托盘启动通常为 `pin-tool`）：

  ```bash
  gdbus call --session --dest org.freedesktop.impl.portal.PermissionStore \
    --object-path /org/freedesktop/impl/portal/PermissionStore \
    --method org.freedesktop.impl.portal.PermissionStore.DeletePermission \
    screenshot screenshot wezterm
  ```

- 贴图默认走 **XWayland**（`pin_backend: "auto"`）：可始终置顶、不占 Dock、支持透明洞穿透，代价是合成器重采样一次；
  更在意清晰度可改为 `"pin_backend": "wayland"`，严格 1:1 但 GNOME 下无法自动置顶 / 隐藏 Dock。
- 无合成器的 X11 或 UOS 20 等自动走 EGL 的 X11 会话，贴图四周为 2pt 实色边而非 6pt 阴影。

### Windows 说明

- `pin-tool.exe` 为控制台入口（CLI / 排错）；`pin-toolw.exe` 为无控制台入口，托盘常驻、自启与派生进程都用它。
- 外部触发：`pin-tool trigger snip|paste`（本地命名事件）；通知使用系统 Toast（未安装时来源显示为 Windows PowerShell）。
- 渲染默认 `PIN_TOOL_RENDERER=auto`：先 OpenGL（glow），失败才回退 wgpu（D3D12 / WARP）；可用
  `glow` / `wgpu` 强制指定。wgpu 下贴图不支持逐像素透明，四周改为 1.5pt 实色细边。
- 贴图临时文件使用 `.pinraw` 跳过 PNG 编解码；性能数据与更多细节见 [`DESIGN.md`](DESIGN.md)。

### UOS / X11 热键排障

- 按 `F1` 打开系统帮助或无效时，先看 `$XDG_RUNTIME_DIR/pin-tool/hotkeys.json` 的 `error`：说明有其它程序占用了全局 grab。
- 升级云桌面包：解压新的 `pin-tool-<版本>-uos20-x86_64.tar.gz`，运行 `./install.sh`，再从托盘「退出」并重新打开
  （或注销重登），让新守护进程接管热键。
- 仍冲突时：托盘「首选项…」→「快捷键」，改绑空闲组合键（如 `Ctrl+Alt+F1`）并保存，无需命令行。

## 已知限制

- **Wayland**：合成器不允许应用自行定位 / 置顶窗口；覆盖层只取 portal 返回的那一路画面。
- **Windows**：验收基线 Win11，未在 Win10 实机验证；抓屏与坐标换算仍按主屏缩放处理。
- **滚动截图**：仅 Windows；固定表头 / 页脚、重复条纹、视频动画、贴图遮挡会导致重 / 缺行；
  提权窗口（UIPI）与只认 Raw Input 的应用会失败或退回手动滚动；不支持横向拼接。
- **历史 / 贴图**：历史底图永久保存，超过 200MB 会提示一次并需手动清理；关闭栈在登录会话结束后不保留；
  贴图是独立进程，关闭主进程不会回收。
- **其他**：热键仅三个全局动作（无总开关）；Linux 录制无法录入 `Super` / `PrintScreen`；
  文字标注预览与导出字体度量可能差 1–2px；平台差异与不做项详见 [`DESIGN.md` §5.1 / §6](DESIGN.md)。

## 项目结构

Rust 实现位于 `pin-tool/`，模块划分与数据流见 [`DESIGN.md` §3](DESIGN.md)：

- `src/commands/`、`src/cli.rs`：命令行入口、参数解析与各子命令
- `src/snip/`：截图状态机、选区 / 标注、撤销、导出、滚动截图、长图预览
- `src/pin/`：贴图窗口、右键菜单、透明洞输入区域
- `src/capture/`：抓屏后端（GDI / portal / PipeWire / X11）
- `src/daemon/`：单实例、托盘、全局热键与 IPC
- `src/clipboard_history/`：剪贴板历史采集、存储与面板
- `src/ocr/`：OCR 调用、排队重试与结果窗
- `src/preferences/`：首选项窗口与草稿校验
- `assets/`：应用图标与离屏标注字体

## 文档与验证

- 用户手册：[`pin-tool/packaging/USER-MANUAL.txt`](pin-tool/packaging/USER-MANUAL.txt)
- 设计与取舍：[`DESIGN.md`](DESIGN.md)
- 踩坑记录：[`docs/pitfalls.md`](docs/pitfalls.md)
- Linux 回归清单：[`docs/linux-verification.md`](docs/linux-verification.md)（自动检查用 `pin-tool/packaging/verify-linux.sh`）
- 日常回归：`cargo test`；涉及鼠标交互的验证需人工进行，不使用指针注入脚本。
