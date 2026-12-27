# Linux（独立 Ubuntu）回归清单

> 本清单只在项目约定的**独立 Ubuntu 环境**执行。禁止用本机 WSL 或任何本地
> Linux 容器/虚拟机代替；Windows 宿主上的 `cargo check` 不会编译
> `cfg(target_os = "linux")` 模块，不能作为 Linux 验证证据。

## 1. 自动检查

```bash
cd pin-tool
bash packaging/verify-linux.sh
```

至少要求：

- `cargo test --locked` 全绿；
- `cargo check --all-targets --locked` 通过；
- 记录实际通过数（例如 `540 passed`）与警告数量，写入 `CHANGELOG.md` 的验证范围。

## 2. 手动回归

每项都记录「通过 / 失败 / 未执行」；失败时附日志与复现步骤。

### 2.1 GNOME Wayland（`hotkey_backend=auto`，走自建自定义快捷键）

- [ ] F1 打开覆盖层；再次 F1 能唤回；Esc 正常退出。
- [ ] F3 贴图；滚动截图入口按平台限制保持不可用。
- [ ] 首选项里把截图热键改成非法值（如 `Ctrl+无效键`）并保存：
      `$XDG_RUNTIME_DIR/pin-tool/hotkeys.json` 的 `error` 非空、`actual` 仍是旧键；
      改回合法值后错误清空、`actual` 更新。
- [ ] 把 `hotkey_backend` 在 `auto` / `portal` 之间切换：旧后端卸载后新后端能绑定，
      不出现两个键同时触发；退出 daemon 不应长时间卡住：portal `Close` 上限 2s、
      整体最多等待约 2.5s；首次授权等待上限 180s，超时后按 5s→60s 退避重试。
- [ ] 把截图与贴图配成同一个键并保存：首选项/`hotkeys.json` 按动作报冲突，不写出两条
      同 accelerator 的系统快捷键条目；只改其中一个动作到未占用键仍能正常重绑。
- [ ] （可选，验证超时）人为让 `gsettings` 不可用（例如临时改 PATH 指向一个会 sleep 的脚本），
      观察 daemon 最多停顿约 2 秒并写超时错误，之后 30 秒内快速失败而不是反复卡住。

### 2.2 Wayland 原生 / portal 抓屏

- [ ] 首次 F1 弹出授权对话框，允许后能抓到全屏。
- [ ] `PIN_TOOL_SCREENCAST_FALLBACK=1` 时走 ScreenCast + PipeWire，能抓到首帧；
      授权拒绝或 portal 不响应时，截图进程在 180 秒上限内报错退出，daemon `busy` 能释放。
- [ ] 抓屏开始前记录触发时刻，portal 正常时应回到 `DESIGN.md` §4.1/§4.5.1 记录的延迟范围。

### 2.3 X11 / XWayland（贴图 + 洞 + 菜单）

- [ ] 带透明洞的贴图切到「透明 + 鼠标穿透」：洞内点击落到下层；**洞右侧/下方紧邻的
      图片区域不得穿透**（0.4.3 修正了把洞的绝对右/下边界当宽高用的错误，旧版会误穿透）。
- [ ] 上述透明 + 穿透状态下再从右键菜单切回「棋盘蒙版」：洞内立即恢复不透明棋盘格
      （不得仍透出桌面），同时洞内不再穿透；可用 1000×700 大洞图叠在高对比背景窗口上验证。
- [ ] 右键只命中图片像素：图片内容上弹菜单，`PIN_PAD` 阴影留白和透明洞上不弹。
- [ ] 单击贴图不出现系统拖拽框；按住拖动需先移动约 4pt 才开始移动；双击仍关闭。
- [ ] `PIN_TOOL_MENU_AUTOPEN=1` 启动贴图：菜单窗口出现在贴图之上，
      transient/raise 没有修改无关窗口（可用 `xwininfo -root -tree` 对照前后）。
      `xprop -id <菜单窗口> _NET_WM_PID WM_TRANSIENT_FOR _NET_WM_STATE` 应看到本进程 pid、
      transient 指向贴图；`debug.log` 出现 `pin/x11: 菜单窗口 ... 设为 transient ... 并置顶`
      （缺少该行说明 `_NET_WM_PID` 或尺寸没匹配上，菜单不再被强制置顶）。
- [ ] 多张贴图同时存在时，菜单只作用于当前贴图窗口。
- [ ] 截图覆盖层里按 F3 贴图：新建贴图首帧不抢置顶；退出截图后约 0.5s 内恢复置顶。
- [ ] 贴图右键「复制图片路径」：`pin ./图片.png` 贴图后复制的是 `@` 开头的原文件绝对路径纯文本；
      截图/剪贴板贴图后复制的是 Quick Save 目录里新保存 PNG 的 `@` 开头绝对路径纯文本（文件真实存在、
      能被看图软件打开、纯文本粘到终端/文本框无引号换行）；操作后贴图窗口保持打开并显示 toast。

### 2.4 历史回放

- [ ] 历史较多（接近 2000 条）时按 F1，记录 `debug.log` 的 `timing: history load=`；
      与上一次 CHANGELOG 记录的验证值对比（没有记录时只留本次数值），不应显著回退。
- [ ] 构造一条指向缺失/损坏底图的记录，按 `,` / `.` 切换：只提示读取失败，
      下一次按键仍从原位置继续（不能跳到错误记录）。
- [ ] 把 `index.json`（历史索引）改成非法 JSON：只读回放仍能用可解析的记录，
      但新截图写回 / `history prune` 必须报错中止，不能把损坏索引静默覆盖掉。
- [ ] 若索引里存在 `tall:true` 记录（通常从 Windows 侧带来，Ubuntu 自己不产生）：
      按 `,` / `.` 应进入长图视口（日志 `history: replay tall ...`），可滚动浏览、标注、F3 贴图，
      且信息条不出现「重选 / 滚动截图」；`--last` 仍跳过长图。
- [ ] `pin-tool history prune --max-mb 200` 正常；`--max-mb 0` 后 `last_area()` 不再返回已删记录
      （可用 `pin-tool snip --last` 观察）。底图删除失败时应打印剩余占用并以非零码退出。

### 2.5 配置、令牌与运行时文件

- [ ] 首选项里改任意设置并保存后，截图**不再重新弹 portal 授权**（普通保存不得覆盖
      `screencast_restore_token`）；`~/.config/pin-tool/config.json` 权限为 `0600`。
- [ ] 截图结束后 `$XDG_RUNTIME_DIR/pin-tool/snip-active` 被删除；`snip-active.lock`
      允许常驻。截图进行中贴图应降到覆盖层之下，退出后约 0.5s 恢复置顶。
- [ ] 两次快速 F1 起两个截图进程、只结束其中一个：贴图不应残留降层/隐藏状态。

### 2.6 调试日志

- [ ] `--debug` 连续写入超过 8MB：`~/.cache/pin-tool/debug.log` 轮转为 `debug.log.1`，
      唯一归档最多保留 3 份；daemon 与截图/贴图子进程同时 `--debug` 时不丢行、不互相覆盖。

### 2.7 剪贴板与 OCR

- [ ] 圈选后按 `Ctrl+C`（以及 F3 贴图自动复制），截图进程退出后立即运行
      `wl-paste --list-types` 应看到 `image/png`，WezTerm 的保存剪贴板图片脚本可成功保存；
      外部程序复制新内容后，pin-tool 的剪贴板持有子进程应自行退出，不残留。
- [ ] 只复制一段文字按 F3：贴文字；复制图片按 F3：贴图；剪贴板读取失败时给出错误提示，
      不再把非「没有图片」的错误误判成文字回退。
- [ ] 截图标注阶段按 `Ctrl+B`：先在 Quick Save 目录生成 PNG，再把其 `@` 开头绝对路径纯文本写入剪贴板（如 `@/home/.../xxx.png`）
      （覆盖原剪贴板内容，外部程序事件后仍可粘贴）；滚动长图预览同样生效。
      首选项把该界面内快捷键改绑（如 `Ctrl+Alt+B`）保存后新的键生效、旧 `Ctrl+B` 不再触发；
      设置成保留键或与全局热键相同会被首选项拒绝；手改非法值后启动回退 `Ctrl+B` 并打印告警。
- [ ] OCR 结果窗启动失败时截图仍进历史，可按 `.` 回放；`pin-tool ocr 用户文件.png`
      结束后源文件必须仍然存在（只有内部 `--ephemeral` 调用会删临时图）。
- [ ] 截图标注阶段与长图预览点击工具栏「保存」按钮：覆盖层立即关闭（不黑屏、无缩放动画），
      随后弹出系统保存对话框（Ubuntu/GNOME 为 zenity；UOS 20 为 DDE 系统文件对话框），
      对话框打开期间桌面不出现「pin-tool 未响应」；默认目录为 Quick Save、默认文件名为
      `PinTool_<时间戳>.png`；只写文件名 `foo` 确认后得到 `foo.png`；确认后 PNG 写到所选
      路径并写入截图历史；点取消则本次截图直接丢弃（不保存、不写历史、无历史记录新增）。
- [ ] UOS 20（X11/DDE，无 zenity/kdialog）：上述保存按钮关闭覆盖层后能弹出 DDE 文件对话框，
      默认目录/文件名正确；对话框停留超过 30 秒后仍保持打开（心跳保活）；确认与取消结果同上。
- [ ] Ubuntu：临时让 `PATH` 中找不到 `zenity`/`kdialog` 启动再点保存（此时系统无 DDE 服务）：
      对话框不可用，直接按 Ctrl+S 默认逻辑保存到配置目录并写历史（有 CLI `--save` 时遵循它），
      不再恢复覆盖层；随后普通 `Ctrl+S` 仍能保存。
- [ ] OCR 结果窗底部只有「另存为 / 重新识别 / 关闭」三个按钮（无「复制」）；识别成功
      默认自动复制，编辑文本后选中并按 `Ctrl+C` 可复制选中内容。

### 2.8 剪贴板历史（扩展，UOS 20 优先 + Ubuntu）

- [ ] 默认关闭：删除配置或全新用户启动 `pin-tool --debug` 常驻后复制内容不进入历史，
      `pin-tool clipboard list` 为空，首选项「剪贴板历史」显示「已关闭」且无监听状态文件；
      同时 `hotkeys.json.clipboard.actual=null`，按 Alt+V 与托盘「剪贴板历史」均不弹面板；
      勾选「启用剪贴板历史」保存后约 1 秒开始监听（状态显示「后台监听中」）且 `hotkeys.json.clipboard.actual=Alt+V`，
      重启守护进程后仍保持启用；关闭并保存后监听状态消失、`clipboard.actual=null`（GNOME 自定义快捷键列表同步移除该项）、
      Alt+V 不再响应，继续复制不新增，已有历史保留。
- [ ] UOS 20（X11/DDE）：启用剪贴板历史后 `pin-tool --debug` 常驻，复制一段中文文本与一张截图，
      `pin-tool clipboard list` 出现对应条目（图片预览为 `[[ binary data ... png WxH ]]`），
      重复复制同一内容只提前不新增；首选项「剪贴板历史」显示「后台监听中」。
- [ ] UOS 20：按 `Alt+V` 打开面板，鼠标所在显示器工作区居中、任务栏无新图标；
      搜索框可切换/输入中文（fcitx/ibus），↑↓ 选择，右侧预览文本/图片，Enter 或双击后
      面板隐藏，在终端/文本框 Ctrl+V 粘到正确内容；搜索框为空时 Delete 删除选中项。
- [ ] UOS 20：托盘右键「剪贴板历史」与 `Alt+V` 打开同一面板；再次 `Alt+V` 切换关闭；
      首选项改绑剪贴板热键保存后约 1 秒生效，旧键失效，`hotkeys.json.clipboard.actual` 一致；
      与截图/贴图配成同一个键时首选项拒绝保存。
- [ ] 容量/清理：首选项把最大条数改为较小值，复制超过后最旧条目被淘汰；
      清空按钮确认后 `pin-tool clipboard list` 为空且 `~/.local/share/pin-tool/clipboard-history/blobs/` 无残留；
      目录权限为 0600/0700。
- [ ] Ubuntu GNOME Wayland（有 XWayland）：复制的文字/图片能入历史，面板以 XWayland 居中显示，
      关闭后输入法状态恢复正常；禁用 XWayland（仅 Wayland 会话）时首选项显示监听不可用原因，
      已有历史仍能打开并写回剪贴板；不出现每秒轮询打断输入法的情况。
- [ ] 敏感标记：用设置 `x-kde-passwordManagerHint` 的应用复制内容不入历史；
      关闭首选项「启用剪贴板历史」后继续复制不新增，重新开启并保存后恢复记录。

## 3. 记录与收尾

- 在 `CHANGELOG.md` 的 `[未发布]` 修复项末尾写清：
  「Linux（Ubuntu 版本 / Wayland / XWayland）自动检查 X passed；手动项 A/B 通过，C 未执行」。
- Windows 相关行为仍需至少 `cargo test`；涉及窗口/输入/抓屏的改动按 AGENTS 做 Windows 实机回归。
- 未执行的项不要写「通过」；只能写「未验证」并保留待办。
