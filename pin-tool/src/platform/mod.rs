//! 会话与平台探测：Wayland 判断、进程存活、可执行文件定位。
//!
//! 这些判断原先散落在 `main` / `capture` / `daemon` / `pin` 里，各自复制一份；
//! 任何一处的规则变化（例如新的会话变量）都会导致行为不一致，因此集中到这里。

#[cfg(target_os = "linux")]
pub mod wayland_parent;
#[cfg(windows)]
pub(crate) mod win_event;

use anyhow::{Context, Result};
// `owns_pid` 是 cfg(unix) 的，Path 必须跟着 unix 而不是 linux。
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;

/// 当前是否是 Wayland 会话。
///
/// 只看 `XDG_SESSION_TYPE` 不够：XWayland 里运行的进程可能仍继承
/// `WAYLAND_DISPLAY`，反过来某些启动器只设置其中一个。两者任一命中即视为 Wayland；
/// 非 Linux 平台恒为 false。
pub fn is_wayland() -> bool {
    #[cfg(target_os = "linux")]
    {
        let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
        let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
        session.eq_ignore_ascii_case("wayland") || display.to_lowercase().contains("wayland")
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// 当前是否是 GNOME 桌面。
///
/// Ubuntu 的 `XDG_CURRENT_DESKTOP` 形如 `ubuntu:GNOME`，因此按冒号分隔后
/// 逐段比较，而不是只看整串相等。GNOME Flashback 等老会话也会设置
/// `GNOME_DESKTOP_SESSION_ID`，一并作为兜底。
pub fn is_gnome() -> bool {
    let current = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    if current
        .split(':')
        .any(|part| part.eq_ignore_ascii_case("gnome"))
    {
        return true;
    }
    std::env::var_os("GNOME_DESKTOP_SESSION_ID").is_some()
}

/// 当前是否是 KDE（Plasma）桌面。
///
/// 判定规则与 [`is_gnome`] 同一套：按冒号分段、忽略大小写比较
/// `XDG_CURRENT_DESKTOP`（Plasma 会话的值是 `KDE`）。首选项的「打开系统
/// 快捷键设置」入口靠它分派到 `systemsettings kcm_keys`；不是 GNOME 也不是
/// KDE 时只能提示用户自行打开设置，避免盲目启动一个不存在的程序。
pub fn is_kde() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .split(':')
        .any(|part| part.eq_ignore_ascii_case("kde"))
}

/// 运行一个外部命令，带进程级截止时间；超时杀掉并回收，返回 `TimedOut`。
///
/// 为什么不能只靠命令自己的超时参数：gdbus 的 `--timeout` 只约束 D-Bus 方法
/// 调用，进程还可能卡在建连/启动阶段。调用点在截图首帧之前和贴图启动路径上，
/// 必须保证最坏情况有界。
///
/// stdout/stderr 由独立线程读走：如果只 `try_wait` 不读管道，子进程输出超过
/// 管道容量（64KiB）就会阻塞在 write，永远不退出，截止时间一到反而把本来能成功
/// 的调用杀掉。
#[cfg(target_os = "linux")]
pub(crate) fn run_command_bounded(
    program: &str,
    args: &[&str],
    timeout: std::time::Duration,
) -> std::io::Result<std::process::Output> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let out_reader = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });
    let err_reader = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait()? {
            Some(_) => break,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                // kill 后管道关闭，读取线程会自行结束；不 join 也无妨，
                // 但这里 join 是安全的（它们已读到 EOF）。
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("{program} 超过 {} 秒未返回", timeout.as_secs_f32()),
                ));
            }
            None => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    }
    let status = child.wait()?;
    Ok(std::process::Output {
        status,
        stdout: out_reader.and_then(|handle| handle.join().ok()).unwrap_or_default(),
        stderr: err_reader.and_then(|handle| handle.join().ok()).unwrap_or_default(),
    })
}

/// 关闭 GNOME 概览/应用网格。
///
/// GNOME 的概览是 shell 的 UI 层，普通 Wayland 窗口无法盖住它：在应用网格里
/// 按 F1 时，截图进程能抓到应用网格，但覆盖层会藏在概览下面，必须退出概览
/// 才看得见。抓屏完成后再调用这里，底图仍是应用网格，覆盖层则立刻出现在
/// 工作区上。
///
/// `OverviewActive` 是 `org.gnome.Shell` 的可写属性，且不受方法调用的
/// sender 白名单限制（`ShowApplications` 之类的方法会被拒绝，属性设置不会）。
/// 非 GNOME / 没有 gdbus 时静默跳过，不能因为关概览失败影响截图本身。
pub fn hide_gnome_overview() {
    #[cfg(target_os = "linux")]
    {
        if !is_gnome() {
            return;
        }
        let result = run_command_bounded(
            "gdbus",
            &[
                "call",
                "--session",
                "--timeout",
                "2",
                "--dest",
                "org.gnome.Shell",
                "--object-path",
                "/org/gnome/Shell",
                "--method",
                "org.freedesktop.DBus.Properties.Set",
                "org.gnome.Shell",
                "OverviewActive",
                "<false>",
            ],
            // 比 D-Bus 方法超时多留 1 秒给 gdbus 启动与退出。
            std::time::Duration::from_secs(3),
        );
        if crate::config::debug_enabled() {
            match result {
                Ok(output) if output.status.success() => {
                    eprintln!("gnome: 已退出概览/应用网格");
                }
                Ok(output) => eprintln!(
                    "gnome: 退出概览失败: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
                Err(err) => eprintln!("gnome: 无法执行 gdbus 退出概览: {err}"),
            }
        }
    }
}

/// 进程是否仍然存在。
///
/// Unix 用 `kill(pid, 0)`：只做存在性/权限检查，不发送信号。
/// 非 Unix 平台没有便宜且无副作用的探测方式，保守地认为存活（不误删用户状态）。
#[cfg(unix)]
pub fn process_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// pid 是否仍是**本程序自己的**一个实例。
///
/// 为什么在 [`process_alive`] 之外还要这一层：daemon 向截图进程发 SIGUSR1/2
/// 时，只确认「pid 存在」是不够的——子进程退出与 waiter 线程清零 `SNIP_PID`
/// 之间有窗口，期间内核可能把同一个 pid 分配给无关进程，直接发信号会命中
/// 陌生进程；而 SIGUSR 的默认动作是终止，后果不是“没反应”而是“杀了别人”。
/// 因此发信号前必须再验证归属。
///
/// 判定方式是比较 `/proc/<pid>/exe` 与 `/proc/self/exe` 的 (dev, inode)：
/// - 二者相同才放行；exe 读不出来（进程刚退出成僵尸、别的用户的进程）一律不放行，
///   宁可丢一次 F1 唤起，也不冒险发错信号；
/// - 比较 inode 而非路径字符串：安装时用 `mv` 覆盖二进制后，旧 inode 上的
///   daemon 与它派生的子进程仍然相同，而 PID 复用给同路径的新进程不会误判；
/// - 没有 `/proc` 的 Unix（非 Linux）退化为只查存活，保持原行为。
#[cfg(unix)]
pub fn owns_pid(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    if pid == std::process::id() as i32 {
        return true;
    }
    use std::os::unix::fs::MetadataExt as _;

    let exe = PathBuf::from("/proc").join(pid.to_string()).join("exe");
    // 比较 (dev, ino) 而不是链接目标字符串：`/proc/<pid>/exe` 的 readlink 结果是
    // 路径文本，同名路径被 mv 换成新 inode、或 PID 被复用给同路径的新进程时都会
    // 误判成「自有进程」。inode 才能唯一标识那个可执行文件。
    match (
        std::fs::metadata(&exe),
        std::fs::metadata("/proc/self/exe"),
    ) {
        (Ok(target), Ok(self_exe)) => {
            target.dev() == self_exe.dev() && target.ino() == self_exe.ino()
        }
        // 读不到 /proc（非 Linux 的 Unix）时没有更可靠的归属证据，
        // 退化为存在性检查：与升级前行为一致，不额外丢功能。
        (Err(err), _)
            if err.kind() == std::io::ErrorKind::NotFound && !Path::new("/proc").exists() =>
        {
            process_alive(pid)
        }
        _ => false,
    }
}

/// 进程启动时刻（Linux `/proc/<pid>/stat` 的 `starttime`，单位时钟滴答）。
///
/// 单看 pid 无法区分「同一个进程」与「pid 被复用后的新进程」：
/// `snip-active` 标记里同时记录 pid 与启动时刻，才能判断标记是否仍然有效。
/// 非 Linux 平台没有 /proc，返回 `None`，调用方退回只查存活。
#[cfg(target_os = "linux")]
pub fn process_start_time(pid: i32) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm 字段在括号里，可能包含空格甚至 `)`：必须从最后一个 ')' 之后切字段。
    // 之后第一个字段是 state（第 3 项），starttime 是第 22 项 → 下标 19。
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()
}

#[cfg(not(target_os = "linux"))]
pub fn process_start_time(_pid: i32) -> Option<u64> {
    None
}

/// 向一个进程发送信号，尽量消除「校验 → 发送」之间的 PID 复用窗口。
///
/// Linux 优先用 pidfd：先打开指向该进程的句柄，再对句柄发信号；句柄不会
/// 因为 pid 被复用而指向新进程。内核不支持 pidfd 时退回 `kill`（调用方
/// 已经做过归属校验）。其它 Unix 直接 `kill`。
#[cfg(unix)]
pub fn send_process_signal(pid: i32, signal: i32) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd >= 0 {
            let fd = fd as i32;
            let sent = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd,
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            };
            unsafe { libc::close(fd) };
            if sent == 0 {
                return Ok(());
            }
            return Err(std::io::Error::last_os_error());
        }
        let err = std::io::Error::last_os_error();
        // 只有“内核不支持 pidfd”才退回 kill；其它错误（如进程不存在）原样上报。
        if err.raw_os_error() != Some(libc::ENOSYS) {
            return Err(err);
        }
    }
    let rc = unsafe { libc::kill(pid, signal) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
pub fn process_alive(pid: i32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // STILL_ACTIVE 是 GetExitCodeProcess 对存活进程返回的固定值；直接写数值
    // 可以避免不同 windows-sys 版本把常量放在不同模块里。
    const STILL_ACTIVE: u32 = 259;

    if pid <= 0 {
        return false;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid as u32);
        if handle.is_null() {
            // 打不开通常意味着进程已退出（或权限不足）；贴图/截图都是当前用户进程，
            // 这里按「不存在」处理，避免关闭栈永远清不掉。
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE
    }
}

#[cfg(not(any(unix, windows)))]
pub fn process_alive(_pid: i32) -> bool {
    true
}

/// 查询进程的父进程 PID（Windows Toolhelp 快照）。
///
/// 只用于校验渲染器重拉产生的子进程；快照失败或进程已退出时返回 `None`，
/// 调用方必须拒绝未知归属，不能仅凭一个存活的 marker PID 发送控制命令。
#[cfg(windows)]
pub fn process_parent_pid(pid: i32) -> Option<u32> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };

    if pid <= 0 {
        return None;
    }
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() {
            return None;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32ProcessID == pid as u32 {
                    found = Some(entry.th32ParentProcessID);
                    break;
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
        found
    }
}

/// 截图启动时的前台窗口句柄（仅 Windows 有意义）。
#[cfg(windows)]
pub type Foreground = isize;
#[cfg(not(windows))]
pub type Foreground = ();

/// 记录启动截图进程时的前台窗口；用于隐藏覆盖层后把焦点还给目标。
#[cfg(windows)]
pub fn foreground_window() -> Option<Foreground> {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    let hwnd = unsafe { GetForegroundWindow() };
    (!hwnd.is_null()).then_some(hwnd as isize)
}

#[cfg(not(windows))]
pub fn foreground_window() -> Option<Foreground> {
    None
}

/// 恢复前台窗口；焦点可能被系统拒绝，调用方应允许用户手动点一下目标。
#[cfg(windows)]
pub fn restore_foreground(hwnd: Foreground) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow;

    unsafe { SetForegroundWindow(hwnd as _) != 0 }
}

/// 是否有能力在选区中心模拟滚轮。
///
/// 滚动截图只在 Windows 实现：优先向选区下的目标窗口投递 `WM_MOUSEWHEEL`，
/// 目标不响应时再回退到 `SendInput` 注入系统级滚轮；
/// Linux/Wayland 没有可靠的注入与连续抓屏组合，已在 2026-10-29 移除该平台功能。
pub fn auto_scroll_supported() -> bool {
    cfg!(windows)
}

/// 目标窗口是否以更高完整性级别运行（Windows UIPI 会静默丢弃我们注入的输入）。
///
/// 只在「本进程未提权 + 目标进程已提权」时返回 true；任何一步查询失败都返回 false，
/// 宁可继续尝试自动滚动，也不要把普通窗口误判成管理员窗口而强制手动。
#[cfg(windows)]
pub fn input_blocked_by_elevation(foreground: Option<Foreground>) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

    /// 查询进程令牌是否提权；打不开令牌时返回 `None`（未知）。
    unsafe fn token_elevated(process: HANDLE) -> Option<bool> {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut elevation: TOKEN_ELEVATION = std::mem::zeroed();
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        );
        CloseHandle(token);
        (ok != 0).then_some(elevation.TokenIsElevated != 0)
    }

    unsafe {
        // 自己已经提权时可以注入任意完整性级别的窗口，不需要提醒。
        if token_elevated(GetCurrentProcess()) == Some(true) {
            return false;
        }
        let Some(hwnd) = foreground else {
            return false;
        };
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd as _, &mut pid);
        if pid == 0 {
            return false;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let elevated = token_elevated(process);
        CloseHandle(process);
        elevated == Some(true)
    }
}

#[cfg(not(windows))]
pub fn input_blocked_by_elevation(_foreground: Option<Foreground>) -> bool {
    false
}

/// 当前鼠标位置；`wheel_input` 用它把指针“挪到选区中心再挪回来”。
///
/// 只有 Windows 的自动滚轮会用到；其他平台没有实现，函数整体 `cfg` 掉，
/// 避免 Linux 构建出现未使用函数警告。
#[cfg(windows)]
pub fn cursor_position() -> Option<(i32, i32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let mut point = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut point) } == 0 {
        None
    } else {
        Some((point.x, point.y))
    }
}

/// 自动滚轮首选方式的投递结果。
// 只有 Windows 的自动滚轮会构造这些值；其它平台保留类型让共享签名一致。
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WheelPost {
    /// 已经把 `WM_MOUSEWHEEL` 投递给选区中心下的目标窗口。
    Posted,
    /// 选区中心没有找到可以投递的外部窗口，调用方应回退到真实输入注入。
    NoTarget,
}

/// 组出 `WM_MOUSEWHEEL` 的 `wParam` / `lParam`。
///
/// 抽成纯函数是为了单测：位域拼错时消息照样能发出去，但目标收到的 delta 或
/// 坐标是乱的，现场很难看出来。
/// - `HIWORD(wParam)` = 有符号滚动量（一格 120，向下为负）；
/// - `lParam` = 屏幕坐标，`LOWORD` 是 x、`HIWORD` 是 y。
#[cfg(windows)]
fn wheel_message(point: (i32, i32)) -> (usize, isize) {
    const SCROLL_DELTA: i16 = -120;
    let wparam = ((SCROLL_DELTA as u16 as u32) << 16) as usize;
    let lparam = (((point.1 as u16 as u32) << 16) | point.0 as u16 as u32) as isize;
    (wparam, lparam)
}

/// 把滚轮消息投递给选区中心最上层的目标窗口（Windows，不动光标）。
///
/// 这是自动滚轮的首选方式：`PostMessage` 不改前台、不移动用户光标，避开了
/// “前台窗口锁定”和“注入瞬间把指针钉在选区里”的问题。但它不能单独使用：
/// - 目标以管理员权限运行时，UIPI 同样会拦下消息（`PostMessageW` 返回 0）；
/// - 只认 Raw Input 的应用可能完全不响应消息。
///
/// 所以上层（`snip::scroll_worker`）在连续几轮没有新增内容后会回退到
/// [`wheel_input`]。
///
/// 找窗口的规则与用户点击一致：按 Z 序从最顶层往下，取第一个“属于其它进程、
/// 可见、可用、且没有同时带 `WS_EX_LAYERED | WS_EX_TRANSPARENT`”的窗口——
/// 最后一条用来跳过我们自己的透明覆盖层（只带 `WS_EX_TRANSPARENT` 的普通
/// 顶层窗口仍然接收鼠标输入，不能误判）。找到顶层窗口后再逐层下钻到接收滚轮的
/// 子窗口，因为消息必须发给子窗口才会被处理。
#[cfg(windows)]
pub fn wheel_post(point: (i32, i32)) -> Result<WheelPost> {
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    // windows-sys 0.61 把这三个函数放在 wingdi/键盘鼠标模块里，而不是
    // WindowsAndMessaging；按实际导出位置导入，别照 C 头文件猜。
    use windows_sys::Win32::Graphics::Gdi::{PtInRect, ScreenToClient};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ChildWindowFromPointEx, GetDesktopWindow, GetTopWindow, GetWindow, GetWindowLongPtrW,
        GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, CWP_SKIPDISABLED,
        CWP_SKIPINVISIBLE, CWP_SKIPTRANSPARENT, GWL_EXSTYLE, GW_HWNDNEXT, WM_MOUSEWHEEL,
        WS_EX_LAYERED, WS_EX_TRANSPARENT,
    };

    /// 这个顶层窗口是否应该接收滚轮消息。
    unsafe fn is_scroll_target(hwnd: HWND, point: POINT, own_pid: u32) -> bool {
        if hwnd.is_null() || hwnd == GetDesktopWindow() {
            return false;
        }
        if IsWindowVisible(hwnd) == 0 || IsWindowEnabled(hwnd) == 0 {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        // 自己的窗口（覆盖层、HUD、贴图、首选项）永远不是滚动目标。
        if pid == own_pid {
            return false;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let layered = style & (WS_EX_LAYERED as isize) != 0;
        let transparent = style & (WS_EX_TRANSPARENT as isize) != 0;
        if layered && transparent {
            return false;
        }
        let mut rect: RECT = std::mem::zeroed();
        GetWindowRect(hwnd, &mut rect) != 0 && PtInRect(&rect, point) != 0
    }

    let own_pid = std::process::id();
    let screen_point = POINT {
        x: point.0,
        y: point.1,
    };
    unsafe {
        let mut target = GetTopWindow(std::ptr::null_mut());
        while !target.is_null() && !is_scroll_target(target, screen_point, own_pid) {
            target = GetWindow(target, GW_HWNDNEXT);
        }
        if target.is_null() {
            return Ok(WheelPost::NoTarget);
        }

        // 逐层下钻：滚轮消息发给子窗口才会被正确路由。
        loop {
            // `ScreenToClient` 会就地改写传入的点，所以每一轮都必须从**屏幕坐标**
            // 重新开始。若把 `client` 提到循环外复用，第二轮起就会把上一层的客户区
            // 坐标当成屏幕坐标再转换一次，下钻两层后结果整体偏移顶层窗口原点，
            // 滚轮投到错误的子窗口（浏览器/编辑器的地址栏、工具栏常因此失灵）。
            let mut client = screen_point;
            if ScreenToClient(target, &mut client) == 0 {
                break;
            }
            let child = ChildWindowFromPointEx(
                target,
                client,
                CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT,
            );
            if child.is_null() || child == target {
                break;
            }
            target = child;
        }

        let (wparam, lparam) = wheel_message(point);
        if PostMessageW(target, WM_MOUSEWHEEL, wparam, lparam) == 0 {
            anyhow::bail!("投递滚轮消息失败: {}", std::io::Error::last_os_error());
        }
        if crate::config::debug_enabled() {
            let mut pid = 0u32;
            GetWindowThreadProcessId(target, &mut pid);
            eprintln!("scroll: wheel posted target={target:?} pid={pid} at={point:?}");
        }
    }
    Ok(WheelPost::Posted)
}

#[cfg(not(windows))]
pub fn wheel_post(_point: (i32, i32)) -> Result<WheelPost> {
    anyhow::bail!("滚动截图目前只支持 Windows")
}

/// 判断前台窗口是否真的切到了期望目标。
///
/// `SetForegroundWindow` 的返回值**不可信**：Windows 的前台锁定规则会在
/// 目标进程无响应、用户正在操作别的窗口、目标已销毁等情况下拒绝切换，
/// 但 API 仍可能返回非 0（也可能返回 0 而实际已经切过去）。注入滚轮时
/// 前台不是目标，滚轮就会落到别人窗口上、把截图内容卷错，
/// 所以必须用 `GetForegroundWindow()` 的**实际结果**做判定。
/// - `expected` 为 `None`：调用方没有记录目标，不切换也不校验，直接视为就绪；
/// - `Some(hwnd)`：只有实际前台就是 `hwnd` 才算就绪。
#[cfg(windows)]
fn foreground_ready(expected: Option<isize>, actual: isize) -> bool {
    match expected {
        None => true,
        Some(hwnd) => hwnd == actual,
    }
}

/// 用真实输入注入一格滚轮（Windows `SendInput`），是 [`wheel_post`] 的兜底路径。
///
/// 先尝试把焦点还给截图启动时的目标窗口，再把光标移到选区中心注入；
/// 注入后立刻还原指针，避免整个采样期间占用鼠标。
/// - 只有目标不响应 `WM_MOUSEWHEEL`（Raw Input 应用）或投递失败时才走到这里；
/// - 代价是这一瞬间会移动用户光标并尝试抢前台，所以上层先试消息投递；
/// - `SetForegroundWindow` 可能被前台锁定拒绝；此时只要**选区中心仍在目标窗口上**
///   就继续注入（滚轮按光标位置命中，不依赖前台），否则拒绝，避免投到无关窗口；
/// - UIPI 会静默丢弃输入（返回值仍可能成功），只能靠上层「没有新增内容」判定；
/// - Wayland 会话不会走到这里（`auto_scroll_supported()` 返回 false），只能手动滚动。
#[cfg(windows)]
pub fn wheel_input(point: (i32, i32), foreground: Option<Foreground>) -> Result<()> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_MOUSE, MOUSEEVENTF_WHEEL, MOUSEINPUT,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetForegroundWindow, SetCursorPos, SetForegroundWindow, WindowFromPoint,
        GA_ROOT,
    };

    // Windows 的滚轮一格是 120；向下滚动使用负 delta（mouseData 按 u32 传递）。
    const WHEEL_DELTA: i32 = 120;
    unsafe {
        if let Some(hwnd) = foreground {
            // `SetForegroundWindow` 的返回值不能作为成功依据（详见 `foreground_ready`），
            // 必须回查实际前台；切换失败时再确认选区中心是否仍属于目标窗口：
            // 滚轮按光标位置命中，前台锁定不应成为唯一的硬失败条件。
            let _ = SetForegroundWindow(hwnd as _);
            if !foreground_ready(foreground, GetForegroundWindow() as isize) {
                let window_point = windows_sys::Win32::Foundation::POINT {
                    x: point.0,
                    y: point.1,
                };
                let under_cursor = WindowFromPoint(window_point);
                let root = GetAncestor(under_cursor, GA_ROOT);
                if root != hwnd as _ {
                    anyhow::bail!(
                        "无法把滚动目标切回前台，且选区中心不在目标窗口上（可能被前台锁定或窗口已关闭）"
                    );
                }
                crate::debug_log!(
                    "scroll: foreground switch blocked; target still under cursor, injecting anyway"
                );
            }
        }
        // 滚轮事件只需要指针“瞬间”落在选区中心（部分应用用消息里的坐标做命中测试），
        // 注入完立刻还原，避免整个采样期间光标被钉在选区中间——用户还要用鼠标，
        // 也不该在滚动截图结束时把指针拽回旧位置。
        //
        // 拿不到旧坐标就不能移动指针：移动后无法还原，等于把用户光标永久留在
        // 选区中心（受限会话/桌面切换时 GetCursorPos 会失败）。
        let Some(old_cursor) = cursor_position() else {
            crate::debug_log!("scroll: 无法读取当前光标位置，跳过本轮滚轮注入");
            return Ok(());
        };
        if SetCursorPos(point.0, point.1) == 0 {
            anyhow::bail!("无法移动光标到滚动区域中心");
        }
        // 调试：记录这一格滚轮真正发给了哪个窗口（指针此刻还在选区中心）。
        let target_info = crate::config::debug_enabled().then(|| {
            use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

            let window_point = windows_sys::Win32::Foundation::POINT {
                x: point.0,
                y: point.1,
            };
            let under_cursor = WindowFromPoint(window_point);
            let foreground_window = GetForegroundWindow();
            let mut fg_pid = 0u32;
            let mut cursor_pid = 0u32;
            GetWindowThreadProcessId(foreground_window, &mut fg_pid);
            GetWindowThreadProcessId(under_cursor, &mut cursor_pid);
            (foreground_window, fg_pid, under_cursor, cursor_pid)
        });
        let mut input: INPUT = std::mem::zeroed();
        input.r#type = INPUT_MOUSE;
        // windows-sys 用 union 表示 INPUT 的载荷；滚轮只填 MOUSEINPUT，
        // mouseData 按 u32 传负 delta（-120 = 向用户方向滚一格）。
        input.Anonymous.mi = MOUSEINPUT {
            dx: 0,
            dy: 0,
            mouseData: (-WHEEL_DELTA) as u32,
            dwFlags: MOUSEEVENTF_WHEEL,
            time: 0,
            dwExtraInfo: 0,
        };
        let injected = SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
        // 无论注入成功与否都还原指针：失败时更不能把用户的光标留在选区中心。
        SetCursorPos(old_cursor.0, old_cursor.1);
        if let Some((foreground_window, fg_pid, under_cursor, cursor_pid)) = target_info {
            eprintln!(
                "scroll: wheel target={:?} foreground={foreground_window:?}(pid {fg_pid}) under_cursor={under_cursor:?}(pid {cursor_pid}) cursor_before={old_cursor:?} after={:?} injected={injected}",
                foreground,
                cursor_position()
            );
        }
        if injected == 0 {
            anyhow::bail!("系统拒绝了滚轮输入");
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn wheel_input(_point: (i32, i32), _foreground: Option<Foreground>) -> Result<()> {
    anyhow::bail!("滚动截图目前只支持 Windows")
}

/// 定位当前可执行文件。
///
/// 重新编译覆盖二进制后，Linux 上 `/proc/self/exe` 会带上 ` (deleted)` 后缀；
/// 这时回退到同名的新文件，避免“截图进程启动新贴图”把自己重启成旧 inode。
pub fn current_executable() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("cannot find the current executable")?;
    let text = exe.to_string_lossy();
    if let Some(stripped) = text.strip_suffix(" (deleted)") {
        let candidate = PathBuf::from(stripped);
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    Ok(exe)
}

/// 优先使用无控制台入口（Windows 的 `pin-toolw.exe`）。
///
/// 自启与 daemon 派生的截图/贴图/首选项都应该走它，否则登录或热键触发时
/// 会闪出控制台窗口。开发态/未打包时回退到当前可执行文件。
pub fn windowless_executable() -> Result<PathBuf> {
    let exe = current_executable()?;
    #[cfg(windows)]
    {
        let candidate = exe.with_file_name("pin-toolw.exe");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Ok(exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_is_alive() {
        assert!(process_alive(std::process::id() as i32));
    }

    #[test]
    fn invalid_pid_is_not_alive() {
        assert!(!process_alive(0));
        assert!(!process_alive(-1));
    }

    #[cfg(unix)]
    #[test]
    fn signal_delivery_uses_a_stable_process_handle() {
        // signal 0 只做权限/存在性检查，不会真的投递信号。
        assert!(send_process_signal(std::process::id() as i32, 0).is_ok());
        assert!(send_process_signal(0, 0).is_err());
        assert!(send_process_signal(-1, 0).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn owns_pid_accepts_self_and_rejects_strangers() {
        // 自己一定属于自己（含「pid 相同」的快速路径）。
        assert!(owns_pid(std::process::id() as i32));
        // pid 1 是 init/systemd，exe 一定与本程序不同，也不允许命中。
        assert!(!owns_pid(1));
        // 无效 pid 直接拒绝，避免把 0/负数送进 kill。
        assert!(!owns_pid(0));
        assert!(!owns_pid(-1));
    }

    #[cfg(unix)]
    #[test]
    fn owns_pid_rejects_dead_pids_instead_of_guessing() {
        // 探测一个远高于当前值的 pid：要么不存在、要么是别家进程，
        // 两种情况都必须拒绝——不存在时绝不能猜「可能还没起来」。
        let probe = (std::process::id() as i32) + 1_000_000;
        assert!(!owns_pid(probe));
    }

    #[test]
    fn executable_path_exists() {
        let exe = current_executable().unwrap();
        assert!(exe.exists(), "{}", exe.display());
    }

    #[cfg(windows)]
    #[test]
    fn parent_pid_identifies_a_direct_child_and_rejects_invalid_pids() {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping -n 5 127.0.0.1 >NUL"])
            .spawn()
            .expect("启动用于父子关系断言的子进程");
        assert_eq!(
            process_parent_pid(child.id() as i32),
            Some(std::process::id())
        );
        assert_eq!(process_parent_pid(0), None);
        assert_eq!(process_parent_pid(-1), None);
        let _ = child.kill();
        let _ = child.wait();
    }

    #[cfg(windows)]
    #[test]
    fn foreground_ready_compares_against_the_actual_foreground_window() {
        // 只有实际前台就是期望句柄才算就绪。
        assert!(foreground_ready(Some(0x1234), 0x1234));
        assert!(!foreground_ready(Some(0x1234), 0x5678));
        // 没记录目标时既不切换也不校验，永远就绪。
        assert!(foreground_ready(None, 0x5678));
        assert!(foreground_ready(None, 0));
    }

    #[cfg(windows)]
    #[test]
    fn wheel_message_encodes_a_signed_delta_at_screen_coordinates() {
        let (wparam, lparam) = wheel_message((300, 150));
        // HIWORD 是有符号的 -120，目标按 (i16) 解释才是一格向下。
        assert_eq!(((wparam >> 16) as u16) as i16, -120);
        // LOWORD(wParam) 是键状态，没有按键时必须是 0。
        assert_eq!(wparam & 0xffff, 0);
        assert_eq!((lparam as usize & 0xffff) as u16 as i32, 300);
        assert_eq!(((lparam as usize >> 16) & 0xffff) as u16 as i32, 150);
    }

    #[cfg(windows)]
    #[test]
    fn wheel_message_keeps_negative_coordinates_bit_exact() {
        // 副屏可以落在主屏左/上方，坐标是负的；按 u16 截断后目标仍能还原。
        let (_, lparam) = wheel_message((-5, -7));
        assert_eq!((lparam as usize & 0xffff) as u16 as i16, -5);
        assert_eq!(((lparam as usize >> 16) & 0xffff) as u16 as i16, -7);
    }
}
