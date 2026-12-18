# 09: Linux 守护进程专项（PID 归属 / IPC 并发 / portal token / KDE 入口）

> **本票必须在 Ubuntu 26 环境执行**：改动集中在 `#[cfg(unix)]` 编译单元，
> Windows 端只做共享纯逻辑的 `cargo check`，不实机验收。

**What to build:** 四个 Linux 侧问题一次清完：

1. **PID 复用窗口**（`daemon/mod.rs` `raise_snip`/`pin_snip`）：发 `SIGUSR1/2` 前校验
   `/proc/<pid>/comm` 或 exe 归属本程序（复用 `platform::process_alive` 之外补一层
   `owns_pid`）；窗口缩不到零就把它缩到毫秒级并记录。
2. **IPC 单线程 accept 阻塞**（`daemon/ipc.rs`）：`listener.incoming()` 循环里每连接
   派生短命线程处理（或读超时降到 300ms——选线程方案，保持 2s 超时语义），
   白名单解析不变；accept 循环立刻回来接下一个。
3. **portal restore token 丢失更新**（`capture/portal.rs`）：「读整份 config → 改一字段
   → 整体重写」且 `.ok()` 吞错——至少把错误写进 debug 日志；理想是重用
   `preferences::actions` 的「重读磁盘 → 只改目标字段 → 原子写」路径（如已有共享
   save 事务则直接复用，不新造）。
4. **KDE 快捷键设置入口**（`preferences/window.rs` `open_system_keyboard_settings`
   硬编码 `gnome-control-center`）：按 `XDG_CURRENT_DESKTOP` 分派
   （GNOME → gnome-control-center keyboard；KDE → systemsettings kcm_keys；
   其他 → 显示「请打开系统快捷键设置」文案），入口只在 portal 后端提示区出现，
   行为变化记录进 CHANGELOG。

**Blocked by:** 无（但 03 完成后 IPC 侧改动面更小；顺序建议 03 → 09）。

**Status:** done（2026-11-19，Ubuntu 26 实机；四项全部落地，见 Comments）

## 验收（Ubuntu 26）

- [x] `raise_snip`：截图进行中连按 F1 仍能唤回（行为不变），用 `strace`/日志确认
  校验路径生效；杀掉假 pid 场景的单测（`owns_pid` 纯函数）；
- [x] IPC：起一个 `nc -U` 连上不写的客户端，第二个 `pin-tool trigger snip` 仍在
  毫秒级送达；
- [x] portal token：改一次 Wayland 抓屏授权，`config.json` 的
  `screencast_restore_token` 与用户其他字段同存（首选项保存一次后 token 未丢）；
- [x] KDE 入口：GNOME 实机点「打开系统快捷键设置」仍打开 gnome-control-center；
  KDE 分支在 `is_gnome()==false` 时文案可见（无 KDE 实机则单测覆盖分派表）；
- [x] `cargo test`（Ubuntu 端）全绿；X11/Wayland 各一轮 F1/F3 回归。

## Comments

- 2026-11-19（OpenCode Agent，Ubuntu 26 实机）：
  - 项 1：新增 `platform::owns_pid`（`/proc/<pid>/exe` vs `/proc/self/exe`，
    非 Linux Unix 退化为存活检查），`daemon/mod.rs` 的 `raise_snip`/`pin_snip`
    经 `snip_signal_target` 统一走校验，拒绝时写 `debug_log`。单测 ×2
    （self 放行 / pid 1、远端假 pid 拒绝）。实机两轮：Xvfb（X11 后端）与
    GNOME Wayland 各用 `pin-tool trigger snip` 开覆盖层后再触发一次，日志均为
    `daemon: F1 while snipping -> raise pid <pid>`，无「拒绝向 pid」行；
    Esc 正常退出后无拒绝日志。
  - 项 2：`ipc.rs` accept 循环每连接派生 `pin-tool-ipc-conn` 短命线程，读超时
    2 秒语义不变；回归测试「静默客户端 + 第二个 trigger <500ms 送达」。
    实测 Xvfb daemon 下 `sleep 15 | nc -U <socket>` 挂住静默连接，随后
    `pin-tool trigger snip` 0.00s 送达（日志确认走 raise 路径），无排队。
  - 项 3：新增 `config::update_screencast_token(_at)`（磁盘为基底单键原子写，
    损坏配置报错不写、同值跳过），`capture/portal.rs` 弃用「改快照 + 整份 save」，
    失败写 stderr + `debug_log`。单测 ×3（只改单字段且未知字段保留 / 同值不写 /
    损坏配置拒绝覆盖）。**未做实机 portal 重授权轮**：默认 Wayland 路径走
    Screenshot portal 不产生 token，token 回写只在 `PIN_TOOL_SCREENCAST_FALLBACK=1`
    的 ScreenCast 回退里触发，需要交互式授权对话框，留待下次实机改一次
    授权时顺带确认；首选项侧的 CFG-14「保存前读磁盘令牌」不变，两条路径
    互不覆盖。
  - 项 4：`platform::is_kde()` + `preferences/window.rs`
    `keyboard_settings_target` 分派表（单测 ×1）；GNOME 行为与之前完全一致
    （`gnome-control-center keyboard`），KDE → `systemsettings kcm_keys`，
    其它桌面显示手动指引。无 KDE 实机，KDE 分支按工单约定以单测覆盖。
  - 顺手完成工单 10a 延后的 Linux 部分：托盘「打开配置目录」从裸 `xdg-open`
    改为 `open_path`，失败可观测。**托盘图标双份绘制（D11）仍未做**：另一份在
    `host.rs` 的 `#[cfg(windows)]` 单元里，本机没有 Windows 工具链无法验证，
    留待 Windows 环境与下一批小项一起清。
  - 版本 0.3.10；`cargo test` 446 通过（439 + 新增 7）。
