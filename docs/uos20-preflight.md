# UOS 20 安装与运行环境预检清单

适用范围：统信桌面操作系统 V20 专业版 1050（Debian 10 底、内核 4.19、x86_64、DDE 桌面），
计划部署 `pin-tool 0.6.6`（X11-only 构建）。

**这不是功能验收清单。** 这里只检查“能不能装上、能不能启动、系统环境是否具备运行条件”，
不要求启动截图/贴图功能，也不要求修改系统。缺失的软件包、字体、命令只做记录，不要临时安装或升级。

## 0. 记录约定

- 每项记录 **实际值** 与 **判定**：`通过` / `注意` / `不通过` / `未知`。
- 命令不存在、无法读取、看不到值时记 `未知`，不要为了检查去安装软件。
- 不要升级/替换系统 glibc，不要改变系统默认会话类型。
- 优先使用当前登录桌面用户的普通 shell 检查；涉及安装权限的项只看配置，不实际安装。

---

## 1. 系统与 ABI

| 检查项 | 应满足 | 不满足的影响 |
| --- | --- | --- |
| 发行版与版本 | UOS 桌面 V20 专业版 1050（或至少 V20 / Debian 10 底、DDE） | 其他版本 ABI/桌面组件可能不同 |
| 包架构 | `x86_64` / `amd64` | 其他架构（arm64、loongarch、mips）无法运行本包 |
| 内核 | `4.19.0-amd64-desktop` 或同代 4.19 及以上；记录实际值 | 过旧内核缺少系统调用时可能异常 |
| glibc 版本 | **≥ 2.28**；UOS 20 应为 2.28 | 低于 2.28 时程序加载失败（本包最高引用 `GLIBC_2.28`） |
| 位深/运行模式 | 64 位原生，不是 32 位兼容环境 | 32 位环境无法运行 |
| `/etc/os-version`、`/etc/os-release` | 可读取，确认系统标识 | 无法准确判断基线 |
| 是否容器/受限环境 | 确认不是在无 X11、无 D-Bus 的容器里 | 容器内缺少桌面会话和 X11 连接 |

查看方式（可选，已有命令才用）：`cat /etc/os-version`、`cat /etc/os-release`、`uname -a`、
`dpkg --print-architecture`、`ldd --version`。

---

## 2. 会话、显示与 X11

这是本包最关键的一组预检，因为当前包是 **X11-only**。

| 检查项 | 应满足 | 不满足的影响 |
| --- | --- | --- |
| 会话类型 | `XDG_SESSION_TYPE=x11`（DDE 默认） | 原生 Wayland 下 X11 截图/置顶/热键语义不同，本次包不覆盖 |
| X11 显示连接 | `DISPLAY` 已设置（如 `:0`、`:1`），且当前用户可连接 X server | 无法创建窗口、截图或注册热键 |
| Wayland 相关变量 | 记录 `WAYLAND_DISPLAY`、`XDG_SESSION_TYPE` 是否矛盾（如 Wayland 会话下借 XWayland） | 记录为 XWayland 场景，不代表纯 X11 验收 |
| 授权文件 | `XAUTHORITY` 或 `~/.Xauthority` 对当前用户可读 | X11 连接被拒绝 |
| 登录桌面环境 | DDE 会话已完整进入桌面（Dock、窗口管理器在运行），不是纯终端/SSH 会话 | 缺少窗口管理、托盘宿主和用户 D-Bus |
| 窗口管理器 | 记录是 `kwin_x11`、`deepin-wm` 或其他 DDE 窗口管理器 | 影响置顶、无边框、任务栏隐藏等行为 |
| X11 扩展 | 至少具备 `SHAPE`、`RANDR`、`XFIXES`、`MIT-SHM`、`GLX`（或 `EGL` 可用） | 鼠标穿透是附加功能：缺 `SHAPE` 只影响透明洞穿透，主截图/贴图不受影响；缺 `RANDR` 影响显示器枚举；缺 GLX 影响界面渲染 |
| 显示器布局 | 记录分辨率、多屏排列、缩放比例（100%/125%/150% 等） | 多屏或缩放异常可能导致选区和贴图坐标偏移 |
| 远程/云桌面协议 | 记录云桌面客户端和显示协议（VNC/SPICE/RDP 等）及是否有 GPU 加速 | 影响 OpenGL 可用性和输入/窗口行为 |
| X11 合成器 | `_NET_WM_CM_S0` 是否有属主（Deepin 虚拟机里可能是 kwin `[Compositing] Enabled=false`） | 无合成器时贴图的透明阴影无法显示；程序会回退为不透明细边框，透明洞穿透仍可用 |
| 宿主时间与休眠 | 会话未处于锁屏/切屏状态 | 锁屏下截图和热键无法按预期工作 |

查看方式（可选）：`echo $XDG_SESSION_TYPE $DISPLAY $WAYLAND_DISPLAY`、`xdpyinfo`（看扩展列表）、
`xrandr --query`、检查 `ps` 中的窗口管理器进程。没有这些命令就通过系统设置/DDE 信息面板查看并记录。

---

## 3. 运行库依赖

### 3.1 程序启动必须存在的系统库（二进制硬依赖）

当前 X11-only 二进制的动态依赖只有以下这些，**缺任意一个都会在启动时报加载失败**：

| 库 | 说明 | 缺失后果 |
| --- | --- | --- |
| `libc.so.6`（glibc ≥ 2.28） | C 运行库 | 无法启动 |
| `libm.so.6` | 数学库 | 无法启动 |
| `libdl.so.2`、`libpthread.so.0`、`librt.so.1` | glibc 配套库（UOS 20 的 glibc 2.28 提供独立文件） | 无法启动 |
| `libgcc_s.so.1` | GCC 运行库 | 无法启动 |
| `libdbus-1.so.3` | 会话 D-Bus 客户端库 | 无法启动，且托盘/portal 相关功能不可用 |
| `libxcb.so.1` | X11 底层库 | 无法启动/连接 X11 |

### 3.2 运行时按功能动态加载的库（缺失会影响对应功能）

| 功能 | 依赖库/组件 | 影响 |
| --- | --- | --- |
| 窗口、输入、X11 截图 | `libX11.so.6`、`libXcursor.so.1`、`libXi.so.6`、`libXrandr.so.2`、`libXext.so.6`、`libXrender.so.1`、`libXfixes.so.3`、`libX11-xcb.so.1` | 窗口/截图/鼠标光标/显示器枚举异常 |
| 键盘输入 | `libxkbcommon.so.0`、`libxkbcommon-x11.so.0` | 键盘输入或快捷键异常 |
| OpenGL 界面 | `libGL.so.1` 或 `libEGL.so.1`，及对应 Mesa DRI 驱动 | 无法创建界面窗口 |
| X11 剪贴板 | X11 连接与窗口管理正常即可（使用 libxcb/X11） | 复制/粘贴图片或文本失败 |
| 中文字体 | 固定候选字体文件（见下一节） | 中文显示为方块 |
| 系统通知（可选） | `notify-send` 命令 | 仅通知不显示，不影响主流程 |
| 打开配置目录（可选） | `xdg-open` 命令 | 托盘/首选项“打开配置目录”失败 |
| “另存为”对话框（可选） | `zenity` 或 `kdialog` 命令 | 缺失时回退到 Quick Save 并提示路径，非致命 |

**不需要检查/不需要安装的依赖**（避免误装）：

- `libpipewire-0.3.so.0` / PipeWire / `libspa`：本包已关闭 ScreenCast/PipeWire 功能，不需要。
- OpenSSL：程序自带 rustls 根证书，不依赖系统 OpenSSL。
- GTK3、libayatana-appindicator3：托盘使用纯 Rust 的 StatusNotifierItem，不依赖 GTK。
- Rust、Cargo、clang、开发头文件：只需要运行，不需要构建工具。

查看方式（可选）：`ldconfig -p` 过滤库名；或用系统已有的 `ldd` 检查后续拿到的二进制。
只看系统现有库是否存在，不要安装缺失库。

---

## 4. OpenGL / 图形能力

| 检查项 | 应满足 | 不满足的影响 |
| --- | --- | --- |
| GLX 或 EGL | X11 会话下 GLX 1.3+ 或 EGL 可用 | 无法创建 OpenGL 上下文，界面启动失败 |
| OpenGL 版本 | **≥ 2.1**（GLSL ≥ 1.20）；记录实际版本和渲染器 | 版本过低时 egui/glow 无法初始化 |
| 渲染器 | 硬件 GPU 或 Mesa 软件渲染（如 llvmpipe）均可；记录实际 renderer | 软件渲染可用但较慢；无可用驱动时失败 |
| 环境变量 | 记录是否设置了 `LIBGL_ALWAYS_SOFTWARE`、`MESA_*`、`PIN_TOOL_*` 等异常变量 | 可能导致走了非预期渲染或配置覆盖 |
| 图形栈状态 | 系统安装 Mesa/GL 库完整，`/dev/dri` 是否存在（有硬件加速时） | 云桌面虚拟显卡可能只提供软件渲染 |

查看方式（可选）：`glxinfo -B`（若系统没有该命令则记录“命令不存在”，可用系统设置查看图形信息）；
`ldconfig -p` 确认 `libGL.so.1`/`libEGL.so.1` 存在。

---

## 5. 字体

程序不内嵌中文字体，启动时只按固定路径读取以下候选文件（TTC 内指定 face index）：

1. `/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc`（face 2）
2. `/usr/share/fonts/opentype/noto/NotoSansCJK-Medium.ttc`（face 2）
3. `/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc`（face 2）
4. `/usr/share/fonts/truetype/wqy/wqy-microhei.ttc`（face 0）
5. `/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc`（face 0）

| 检查项 | 应满足 | 不满足的影响 |
| --- | --- | --- |
| 上述至少一个字体文件存在且当前用户可读 | 有 | 找不到时回退内置 DejaVu，只能显示拉丁字符，中文界面/标注为方块 |
| 字体文件非空、不是损坏/占位文件 | 有效 TTC/字体 | 加载失败后回退 DejaVu |
| 系统 `fc-list :lang=zh` | 记录结果作参考 | **注意**：fontconfig 能列出但路径不在上面列表时，程序仍找不到，需以候选路径为准 |
| 是否有自定义字体目录 | 记录 | 如果只有自定义路径的字体，需要后续调整或补字体 |

查看方式（可选）：`ls -l` 上述候选路径、`fc-list :lang=zh`、`file` 查看字体文件。
不要为了预检修改系统字体目录。

---

## 6. 桌面集成（D-Bus、托盘、自启动、热键环境）

| 检查项 | 应满足 | 不满足的影响 |
| --- | --- | --- |
| D-Bus 会话总线 | `DBUS_SESSION_BUS_ADDRESS` 可用，会话总线可连接 | 托盘无法注册；部分桌面集成功能失败 |
| StatusNotifierItem 宿主 | DDE Dock 提供 SNI watcher（常见总线名 `org.kde.StatusNotifierWatcher`） | 托盘图标不显示；热键/守护进程仍可能工作 |
| 托盘宿主名称 | 记录实际与 SNI 相关的 D-Bus 名称 | 便于判断托盘不显示的原因 |
| X11 全局热键 | X11 会话下可用 `XGrabKey`；记录 DDE/其他软件是否已占用 F1、F3 | 键位冲突会导致热键注册失败，可在首选项改键 |
| DDE 系统快捷键 | 查看“设置 → 键盘 → 快捷键”中 F1/F3 是否被系统功能占用 | 同上 |
| 通知服务 | `notify-send` 命令与通知守护进程存在（可选） | 仅通知失败，降级到 stderr |
| 文件选择对话框 | `zenity` 或 `kdialog` 是否存在（可选） | 缺失时“另存为”回退 Quick Save |
| 默认打开器 | `xdg-open` 是否存在（可选） | “打开配置目录/配置文件”失败 |
| 应用菜单/图标目录 | `~/.local/share/applications` 可写；`/usr/share/applications`、`/usr/share/icons` 可读 | 桌面菜单项/图标无法写入或显示 |
| 自启动目录 | `~/.config/autostart` 可写，用户有桌面 autostart 支持 | 开机自启配置无法保存/生效 |
| 磁盘监视/安全策略 | 记录是否有 AppArmor/SELinux、终端安全软件拦截用户目录执行 | 可能导致程序或脚本被拦截 |

查看方式（可选）：`busctl --user list`、`gdbus`、查看 DDE 快捷键设置、`command -v` 查可选命令。
不要为了检查修改 DDE 快捷键或安装额外命令。

---

## 7. 文件系统、权限与安装条件

### 7.1 绿色包安装前条件

| 检查项 | 应满足 | 不满足的影响 |
| --- | --- | --- |
| 与旧版本关系 | 未运行旧 `pin-tool` daemon，PATH/`~/.local/bin` 中没有同名旧程序 | 旧进程占用或版本混淆 |
| 绿色包无需 root | 普通用户可写解压目录和 `~/.local`（直接运行则只需解压目录） | 无法解压或 `install.sh` 失败 |
| 可执行挂载 | 绿色包所在目录/`~/.local/bin` 所在挂载 **不是 `noexec`** | 解压后执行报“权限不够/无法执行” |
| 解压/安装空间 | 建议至少 **500 MB** 可用（程序约 14 MB；历史图片会继续增长，达到 200 MB 会提示） | 磁盘不足导致安装或历史保存失败 |
| `tar` 工具 | 系统自带可用 | 无法解压绿色包 |
| 目标目录 | `~/.local/bin`、`~/.config/pin-tool`、`~/.local/share/pin-tool`、`~/.cache/pin-tool` 可创建/可写 | 配置或历史无法保存 |
| 临时目录 | `TMPDIR`/`/tmp` 可写 | 原子写临时文件、截图临时文件失败 |
| `PATH` | 记录是否包含 `~/.local/bin` 和 `/usr/bin` | 仅影响手动输入命令；桌面文件使用绝对路径或系统路径 |

### 7.2 运行环境目录与变量

| 检查项 | 应满足 | 不满足的影响 |
| --- | --- | --- |
| `HOME` | 已设置、可写 | 配置/历史/缓存路径异常 |
| `XDG_RUNTIME_DIR` | 已设置、存在、当前用户可写；若未设置程序会回退到临时目录 | 运行时锁、hotkeys.json、贴图状态文件位置异常 |
| `XDG_CONFIG_HOME` / `XDG_DATA_HOME` / `XDG_CACHE_HOME` | 记录实际值（默认在 `~/.config`、`~/.local/share`、`~/.cache`） | 路径与默认文档不一致时需记录 |
| `LANG` / `LC_ALL` | 建议 UTF-8（如 `zh_CN.UTF-8`） | 非 UTF-8 可能影响中文路径/文本处理 |
| 已有配置 | 检查 `~/.config/pin-tool/config.json`、`~/.config/autostart/pin-tool*`、`~/.local/share/pin-tool` 是否存在 | 旧配置、旧自启动或旧历史可能影响首次运行 |
| 环境变量污染 | 检查是否已有 `PIN_TOOL_OCR_*`、`PIN_TOOL_SCREENCAST_FALLBACK`、`PIN_TOOL_DEBUG` 等 | 会改变程序行为，需记录 |
| 时区/时间 | 系统时间正常 | 日志时间戳和任务调度异常 |

### 7.3 拿到包后（仅做安装前静态检查，不启动功能）

| 检查项 | 应满足 | 不满足的影响 |
| --- | --- | --- |
| SHA256 | 与发布方 `SHA256SUMS` 一致 | 包损坏或传输出错 |
| 包架构 | 绿色包内二进制为 x86-64 ELF | 包不匹配 |
| 二进制最低 GLIBC | 不超过 2.28 | UOS 20 启动失败 |
| 动态依赖 | `ldd` 无 `not found`；NEEDED 不含 `libpipewire` | 启动失败 |
| 绿色包完整性 | `tar -tzf` 可读，解压后 `pin-tool` 有执行位 | 解压或执行失败 |

---

## 8. 硬件与资源

| 检查项 | 建议 | 说明 |
| --- | --- | --- |
| 内存 | 可用内存 ≥ 2 GB（4 GB 及以上更稳妥） | 截图会保存整屏 RGBA 底图，分辨率和多屏会放大占用 |
| CPU | x86_64 双核及以上 | 截图/缩放/标注为 CPU 密集时依赖性能，但不影响能否运行 |
| 磁盘剩余 | ≥ 500 MB（长期使用建议更大） | 历史底图默认按 200 MB 预算提示清理 |
| 屏幕分辨率/缩放 | 记录当前分辨率、多屏排列、缩放值 | 后续判断截图/贴图坐标是否符合预期 |
| 显卡/显示驱动 | 记录是否硬件加速、是否 Mesa 软件渲染 | 影响 OpenGL 可用性和界面性能 |

---

## 9. 可选功能相关环境（不影响安装/启动）

| 项目 | 检查内容 | 说明 |
| --- | --- | --- |
| OCR | 若计划使用：确认内网 OpenAI 兼容模型的接口地址（base URL 或完整 `/chat/completions`）、API Key、模型名；确认使用 `http://` 还是 `https://`（内网自签/私有 CA 证书当前不在程序内置根证书里，HTTPS 私有证书可能校验失败）；确认接口是否可达、是否需要 HTTP 代理 | OCR 不参与启动和截图基础功能；三项配置在首选项 → OCR 或 `config.json` 的 `ocr_base_url` / `ocr_api_key` / `ocr_model` 中，内网不通时可忽略本项 |
| 通知 | `notify-send` 与桌面通知服务 | 仅影响提示气泡 |
| 自启动 | 用户目录 autostart 支持、DDE 登录后自动执行 | 后续在首选项勾选前确认即可 |
| 剪贴板 | X11 剪贴板工作正常（DDE 自带） | 仅确认环境，不测试应用功能 |

---

## 10. 预检结论怎么下

- **可以进入安装/启动步骤**：系统/架构/glibc 满足，`XDG_SESSION_TYPE=x11`，X11 可连接，硬依赖库齐全，
  OpenGL ≥ 2.1，至少一个候选 CJK 字体可读，安装方式所需权限/空间满足。
- **带风险可继续但需记录**：托盘宿主缺失、`notify-send`/`xdg-open`/`zenity` 缺失、仅软件渲染、
  `XDG_RUNTIME_DIR` 未设置、F1/F3 可能冲突、绿色包目录 `noexec`（需换目录）。
- **不建议直接部署**：glibc < 2.28、架构不符、纯 Wayland 会话（本包不覆盖）、无 X11 连接、
  缺硬依赖库、OpenGL 不可用、无任何候选中文字体。

预检记录表：

```text
系统版本：              glibc：                 架构：                 内核：
会话类型：              DISPLAY：              窗口管理器：           X11 扩展：
OpenGL 版本/渲染器：
候选 CJK 字体（命中的路径）：
硬依赖库是否齐全：
D-Bus / 托盘宿主：
可选命令（notify-send / xdg-open / zenity / kdialog）：
HOME/TMP/XDG_RUNTIME_DIR 可写性：
磁盘可用空间：          内存可用：
已有 pin-tool / 旧配置 / 环境变量：
安装方式（绿色包直接运行 / install.sh）：
其他异常：
结论：通过 / 有风险 / 不通过
```
