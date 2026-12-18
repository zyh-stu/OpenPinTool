//! 截图进程的运行时状态：daemon 发来的信号与 `snip-active` 标记。
//!
//! 这些是跨进程协作的最薄一层，和窗口/渲染无关，因此独立成模块。

use std::path::PathBuf;
use std::sync::atomic::Ordering;

/// Set by SIGUSR1（Unix）或截图控制事件（Windows），让第二次 F1 唤起覆盖层。
pub(crate) static SNIP_RAISE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 覆盖层请求 daemon 在退出后立刻重新开始一次截图。
///
/// 为什么需要：GNOME Wayland 下 winit 的 `focus_window()` / `set_visible()` 都是
/// 空实现，覆盖层一旦被切到别的工作区或失去焦点，F1 只能给它发 SIGUSR1，却无法
/// 把它拉回当前工作区。此时继续保留进程会让 `busy` 永久为真，之后每次 F1 都只是
/// 唤回一个看不见的窗口。覆盖层在唤起超时后置位这个标记并以专用退出码结束，
/// daemon 收到后重新抓当前屏幕，F1 按一次即可恢复。
pub(crate) static SNIP_RESTART: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 覆盖层“请 daemon 重新截图”的专用退出码。不能复用 0（正常取消）或错误码，
/// 否则 daemon 无法把「用户按 Esc」和「唤回失败需要重来」区分开。
pub(crate) const SNIP_RESTART_EXIT: i32 = 86;

/// 标记本次截图需要 daemon 重新开始。
pub(crate) fn request_snip_restart() {
    SNIP_RESTART.store(true, Ordering::SeqCst);
}

/// 取出并清除“需要重新截图”标记，避免同一进程重复触发。
pub(crate) fn take_snip_restart() -> bool {
    SNIP_RESTART.swap(false, Ordering::SeqCst)
}

/// Set by SIGUSR2（Unix）或截图控制事件（Windows）：F3 while snipping pins the capture.
pub(crate) static SNIP_PIN: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 是否有“外部事件立即唤醒 egui”的通道：
/// Windows = 截图控制事件等待线程，Unix = SIGUSR self-pipe 唤醒线程。
///
/// 不可用时调用方必须保留旧的 200ms 定时重绘，否则覆盖层 idle 时收不到
/// 第二次 F1/F3（信号/事件只置原子变量，egui 不会因此醒来）。
static SNIP_WAKE_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 覆盖层的 egui 上下文；由 UI 线程注册，唤醒线程只读。
static SNIP_WAKE_CTX: std::sync::OnceLock<std::sync::Mutex<Option<eframe::egui::Context>>> =
    std::sync::OnceLock::new();

/// Unix：SIGUSR 处理函数写入 self-pipe 的写端（-1 = 未就绪）。
#[cfg(unix)]
static SIGNAL_WAKE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// 唤醒通道是否可用；`handle_pin_raise` 据此决定是否保留 200ms 兜底重绘。
pub(crate) fn snip_wake_ready() -> bool {
    SNIP_WAKE_READY.load(Ordering::Relaxed)
}

/// 由覆盖层在创建时登记 egui 上下文；之后事件/信号线程可以直接请求重绘。
pub(crate) fn register_snip_waker(ctx: eframe::egui::Context) {
    let slot = SNIP_WAKE_CTX.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(ctx);
    }
}

/// 请求覆盖层画下一帧。只能从普通线程调用（内部会取锁），
/// **不能**从 Unix 信号处理函数里调用——那里只写 self-pipe。
pub(crate) fn wake_snip() {
    #[cfg(test)]
    WAKE_TEST_COUNT.fetch_add(1, Ordering::Relaxed);
    let Some(slot) = SNIP_WAKE_CTX.get() else {
        return;
    };
    if let Ok(guard) = slot.lock() {
        if let Some(ctx) = guard.as_ref() {
            ctx.request_repaint();
        }
    }
}

/// 测试用：`wake_snip` 被调用的次数（信号/管道路径的可观测结果）。
#[cfg(test)]
static WAKE_TEST_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(unix)]
extern "C" fn handle_sigusr1(_: libc::c_int) {
    SNIP_RAISE.store(true, Ordering::SeqCst);
    write_signal_wake();
}

#[cfg(unix)]
extern "C" fn handle_sigusr2(_: libc::c_int) {
    SNIP_PIN.store(true, Ordering::SeqCst);
    write_signal_wake();
}

/// 信号处理函数里唯一允许做的“通知”动作：写一个字节到 self-pipe。
///
/// `libc::write` 是 async-signal-safe；写端在创建时设为非阻塞，管道满时
/// 直接丢弃这个字节即可——唤醒线程已经在跑，原子标记不会丢。
#[cfg(unix)]
fn write_signal_wake() {
    let fd = SIGNAL_WAKE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        unsafe {
            libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

/// 创建 self-pipe 与阻塞读线程；成功返回 true。
#[cfg(unix)]
fn start_signal_waker() -> bool {
    if SIGNAL_WAKE_FD.load(Ordering::SeqCst) >= 0 {
        return true;
    }
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return false;
    }
    // 写端非阻塞（信号处理函数不能阻塞）；读端保持阻塞。
    if unsafe { libc::fcntl(fds[1], libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return false;
    }
    let read_fd = fds[0];
    let spawned = std::thread::Builder::new()
        .name("snip-signal-wake".into())
        .spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    wake_snip();
                } else if n == 0 {
                    break;
                } else {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
            }
            unsafe { libc::close(read_fd) };
        });
    if spawned.is_err() {
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
        return false;
    }
    SIGNAL_WAKE_FD.store(fds[1], Ordering::SeqCst);
    true
}

/// 截图进程要接收 daemon 的 SIGUSR1（唤起）/ SIGUSR2（贴图）。
///
/// 必须在任何抓屏、延时之前安装：这两条信号的默认动作是终止进程，
/// 而 daemon 在 spawn 后就把截图标记为“运行中”，用户连按 F1/F3 时
/// 可能正好落在抓屏（portal 约 0.7s）或 `--delay` 窗口内，晚装会直接杀掉进程。
#[cfg(unix)]
pub(crate) fn install_snip_signals() {
    // 先装信号处理，避免 pipe/线程初始化期间的 SIGUSR 按默认动作杀掉进程；
    // 这期间信号只置原子标记，首帧会照常读取。
    unsafe {
        libc::signal(
            libc::SIGUSR1,
            handle_sigusr1 as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGUSR2,
            handle_sigusr2 as *const () as libc::sighandler_t,
        );
    }
    // self-pipe 创建失败时 SNIP_WAKE_READY=false，覆盖层退回 200ms 定时检查。
    let ready = start_signal_waker();
    SNIP_WAKE_READY.store(ready, Ordering::SeqCst);
}

#[cfg(windows)]
pub(crate) fn install_snip_signals() {
    match crate::snip_control::start() {
        Ok(()) => SNIP_WAKE_READY.store(true, Ordering::SeqCst),
        Err(err) => {
            // 控制事件不可用时保留旧的 200ms 定时检查。
            SNIP_WAKE_READY.store(false, Ordering::SeqCst);
            eprintln!("pin-tool: 截图控制通道不可用: {err:#}");
        }
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn install_snip_signals() {
    SNIP_WAKE_READY.store(false, Ordering::SeqCst);
}

#[cfg(all(test, unix))]
mod signal_wake_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// self-pipe 的端到端验证：写一个字节 → 唤醒线程 → `wake_snip` 被调用。
    /// 信号处理函数本身只做 `write_signal_wake`，所以这里直接调用它。
    #[test]
    fn self_pipe_wake_notifies_the_waker() {
        install_snip_signals();
        assert!(snip_wake_ready(), "self-pipe 必须就绪");
        let before = WAKE_TEST_COUNT.load(Ordering::Relaxed);
        write_signal_wake();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && WAKE_TEST_COUNT.load(Ordering::Relaxed) <= before {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            WAKE_TEST_COUNT.load(Ordering::Relaxed) > before,
            "写 self-pipe 后应调用 wake_snip"
        );
    }
}

#[cfg(all(test, windows))]
mod control_wake_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Windows 控制事件端到端验证：`raise` 到达 → 原子标记置位 → `wake_snip`。
    #[test]
    fn control_event_sets_flag_and_wakes() {
        install_snip_signals();
        assert!(snip_wake_ready(), "控制事件必须就绪");
        // 事件是 auto-reset 的：即使等待线程还没开始等待，SetEvent 也会保留
        // 一次待处理信号，因此不需要像旧管道那样先 sleep 等服务端 Connect。
        let before = WAKE_TEST_COUNT.load(Ordering::Relaxed);
        crate::snip_control::send(std::process::id(), crate::snip_control::Action::Raise)
            .expect("控制事件必须能置位");

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && (!SNIP_RAISE.load(Ordering::SeqCst)
                || WAKE_TEST_COUNT.load(Ordering::Relaxed) <= before)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(SNIP_RAISE.load(Ordering::SeqCst), "raise 必须置位原子标记");
        assert!(
            WAKE_TEST_COUNT.load(Ordering::Relaxed) > before,
            "控制事件处理完必须调用 wake_snip"
        );
        SNIP_RAISE.store(false, Ordering::SeqCst);
    }
}

/// 标记“正在截图”。贴图窗口轮询这个文件，在截图界面打开时隐藏自己。
/// 即使 snip 进程被强杀，贴图也会因为 PID 不存在而自动恢复。
///
/// 同一个标记文件可能被多个截图进程（daemon 托管 + CLI）同时争用，因此：
/// - 写入必须原子（`fsutil::write_atomic`），否则贴图进程可能读到半个 pid；
/// - 已有存活的其他 pid 标记时不覆盖：那代表另一个截图正在进行，覆盖会让
///   它的截图期间贴图提前恢复置顶；
/// - 删除前读回内容，只有等于自身 pid 才删：先结束的进程不能替后结束的
///   进程清标记，否则另一场截图期间贴图会盖住覆盖层（PIN-9）。
pub(crate) struct SnipActive {
    path: PathBuf,
    /// 标记归属的 pid（通常就是本进程）：Drop 时用来确认标记仍归自己所有。
    ///
    /// `adopt` 场景下它会是子进程 pid，而不是持有 guard 的父进程 pid。
    pid: i32,
    /// 认领时记录的目标进程启动时刻（Linux）。
    ///
    /// 单看 pid 无法区分原进程与 pid 复用后的新进程；Drop 时连同启动时刻一起
    /// 核对，才不会误删别人刚写的标记。`None` 表示平台不支持或旧格式。
    start: Option<u64>,
}

/// 标记文件名；`SnipActive` 与 `active_snip_pid` 必须用同一个名字。
const MARKER: &str = "snip-active";

impl SnipActive {
    /// 本进程开始截图：把标记写成自己的 pid。
    pub(crate) fn new() -> Option<Self> {
        Self::claim_in(&crate::config::runtime_dir(), std::process::id() as i32)
    }

    /// 重拉渲染后端时，由父进程**替子进程**提前占住标记。
    ///
    /// 为什么需要：glow 初始化失败的父进程已经建好 `snip_control` 事件，但窗口
    /// 由重拉出来的子进程创建、`SnipActive::new()` 也要等子进程进入覆盖层才写。
    /// 这段窗口里 daemon 会按 `SNIP_PID`（父进程）发 F1/F3，父进程没有 egui
    /// 主循环消费，命令静默丢失（DMN-3）。提前写子进程 pid，daemon 就能直接
    /// 发给子进程的控制事件。
    ///
    /// 返回的 guard 归父进程所有，`pid` 记录的是**子进程**；父进程要等
    /// `child.wait()` 返回后才退出，此时子进程已经不在了，按「内容等于自身 pid」
    /// 删除不会误伤别的截图。子进程稍后会用自己的 pid 再写一次（相同值）。
    ///
    /// 写盘失败返回 `None`（不 panic）：调用方至少记一条 debug 日志，行为退化为
    /// 原来的“等子进程建好覆盖层才更新标记”。
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn adopt(pid: u32) -> Option<Self> {
        let pid = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
        Self::claim_in(&crate::config::runtime_dir(), pid)
    }

    /// 在指定目录里认领标记；抽成可注入目录是为了单测不必碰真实 runtime 目录。
    fn claim_in(dir: &std::path::Path, pid: i32) -> Option<Self> {
        std::fs::create_dir_all(dir).ok()?;
        let path = dir.join(MARKER);
        let start = crate::platform::process_start_time(pid);
        let lock = open_marker_lock(dir).ok()?;
        if !lock_marker(&lock) {
            return None;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Some((other, other_start)) = parse_snip_marker(&text) {
                if other != pid && crate::platform::process_alive(other) {
                    // 标记里的 pid 必须仍是当年那个进程：把记录中的启动时刻与
                    // 该 pid 当前的启动时刻比较。不同 = pid 已被复用，标记是
                    // 上一个进程留下的，可以安全接管。
                    let still_same = match (other_start, crate::platform::process_start_time(other))
                    {
                        (Some(recorded), Some(current)) => recorded == current,
                        // 旧格式或平台不支持：保守地认为它仍在运行。
                        _ => true,
                    };
                    if still_same {
                        // 另一个截图仍在运行：不能靠覆盖来“抢”标记。
                        // 重拉时父进程被迫放弃提前认领，只能退回旧行为
                        // （等子进程自己写）。
                        return None;
                    }
                    crate::debug_log!("runtime: pid {other} 已复用（启动时刻不同），接管过期标记");
                }
            }
        }
        let payload = match start {
            Some(start) => format!("{pid} {start}"),
            None => pid.to_string(),
        };
        crate::fsutil::write_atomic(&path, payload.as_bytes()).ok()?;
        Some(Self { path, pid, start })
    }
}

/// 短暂重试地获取标记锁。
///
/// 锁只在读改写期间被持有几毫秒；一次碰撞就让本次截图不写标记（贴图不降层）
/// 或 Drop 不删标记，代价太大。100ms 足够覆盖正常竞争，又不会拖住截图。
fn lock_marker(lock: &std::fs::File) -> bool {
    use fs2::FileExt as _;
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(100);
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => return true,
            Err(err) if crate::fsutil::lock_is_busy(&err) => {
                if std::time::Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => return false,
        }
    }
}

/// 标记认领/清理共用的进程锁；没有它，两个进程可能同时读到“无标记”后都写入。
fn open_marker_lock(dir: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(dir.join(format!("{MARKER}.lock")))
}

impl Drop for SnipActive {
    fn drop(&mut self) {
        let Some(dir) = self.path.parent() else {
            return;
        };
        let Ok(lock) = open_marker_lock(dir) else {
            return;
        };
        if !lock_marker(&lock) {
            return;
        }
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return;
        };
        // 只在标记仍属于自己时删除。PID 复用理论上会让“内容等于自己”误删
        // 新进程的标记，但同一 pid 不可能同时有两个本进程实例；相比之下，
        // 无条件删除在 CLI + daemon 并用时是必现的层级错误（PIN-9）。
        if marker_belongs_to(&text, self.pid, self.start) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// 读取当前**实际在跑**的截图覆盖层 pid（仅 Windows 需要）。
///
/// 为什么不能直接用 daemon spawn 时的 pid：glow 初始化失败时
/// `relaunch_with_wgpu` 会另起一个新进程，旧进程只负责 `wait`；真正创建窗口、
/// 写 `snip-active` 的是新进程。daemon 若继续向旧 pid 的控制事件发 raise/pin，
/// 旧进程虽然事件仍存在，但已经没有 egui 主循环消费这些信号，表现为静默失效。
///
/// Linux 没有重拉路径，且 SIGUSR1 发错 pid 可能终止无关进程，因此不启用。
#[cfg(windows)]
pub(crate) fn active_snip_pid() -> Option<i32> {
    let text = std::fs::read_to_string(crate::config::runtime_dir().join(MARKER)).ok()?;
    let pid = parse_snip_pid(&text)?;
    if crate::platform::process_alive(pid) {
        Some(pid)
    } else {
        None
    }
}

/// 标记内容：`pid`（旧格式）或 `pid starttime`。
///
/// 手写/损坏的内容按没有标记处理；启动时刻可选，旧版本写的文件只有 pid。
pub(crate) fn parse_snip_marker(text: &str) -> Option<(i32, Option<u64>)> {
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse::<i32>().ok().filter(|pid| *pid > 0)?;
    let start = parts.next().and_then(|value| value.parse::<u64>().ok());
    Some((pid, start))
}

/// 只要 pid 的旧入口（Windows 控制通道按 pid 定位覆盖层）。
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_snip_pid(text: &str) -> Option<i32> {
    parse_snip_marker(text).map(|(pid, _)| pid)
}

/// 标记文件的归属判定：pid 相同，且双方都有启动时刻时必须一致。
///
/// 单独抽出来是为了让「读回内容再决定是否删除」这条规则可以被测试覆盖，
/// 而不必真的去动运行时目录。
fn marker_belongs_to(text: &str, pid: i32, start: Option<u64>) -> bool {
    let Some((marker_pid, marker_start)) = parse_snip_marker(text) else {
        return false;
    };
    if marker_pid != pid {
        return false;
    }
    match (marker_start, start) {
        // 双方都有启动时刻：必须完全相同，否则是复用了同一 pid 的新进程。
        (Some(marker), Some(mine)) => marker == mine,
        // 旧格式或平台不支持：维持原来的「按 pid 归属」。
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snip_pid_accepts_only_positive_numbers() {
        assert_eq!(parse_snip_pid("1234\n"), Some(1234));
        assert_eq!(parse_snip_pid(" 42 "), Some(42));
        assert_eq!(parse_snip_pid("0"), None);
        assert_eq!(parse_snip_pid("-1"), None);
        assert_eq!(parse_snip_pid(""), None);
        assert_eq!(parse_snip_pid("abc"), None);
    }

    /// 只有内容等于自身 pid 才允许删除标记。
    #[test]
    fn marker_belongs_to_own_pid_only() {
        assert!(marker_belongs_to("1234\n", 1234, None));
        assert!(!marker_belongs_to("4321", 1234, None));
        // 损坏/空内容不能当成“自己的”去删，否则会误清另一个进程的标记。
        assert!(!marker_belongs_to("", 1234, None));
        assert!(!marker_belongs_to("abc", 1234, None));
    }

    /// pid 被复用后，旧 guard 不能删掉新进程的标记。
    #[test]
    fn marker_with_a_different_start_time_is_not_ours() {
        // 旧格式（只有 pid）仍按 pid 归属，保持兼容。
        assert!(marker_belongs_to("1234", 1234, Some(99)));
        // 双方都有启动时刻：不同就说明不是同一个进程。
        assert!(marker_belongs_to("1234 77", 1234, Some(77)));
        assert!(!marker_belongs_to("1234 78", 1234, Some(77)));
    }

    /// 重拉时父进程写入的必须是**子进程** pid，而不是自己的 pid（DMN-3）；
    /// 子进程退出后父进程的 guard 才能按归属规则清掉它。
    #[test]
    fn adopt_claims_the_marker_for_the_target_pid() {
        let dir = tempfile::tempdir().unwrap();
        let child_pid = (std::process::id() as i32 + 1).max(2);
        let marker = dir.path().join(MARKER);
        let guard = SnipActive::claim_in(dir.path(), child_pid).unwrap();
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            child_pid.to_string(),
            "标记内容必须是子进程 pid，daemon 才会把 F1/F3 发到子进程的控制事件"
        );
        // 子进程进入覆盖层后用自己的 pid 再写一次（相同值）：不应失败，
        // 归属仍是它；两个 guard 会按同一套规则依次清理。
        let child_guard = SnipActive::claim_in(dir.path(), child_pid).unwrap();
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            child_pid.to_string()
        );
        drop(child_guard);
        drop(guard);
        assert!(!marker.exists(), "归属一致时 Drop 应清掉标记");
    }

    /// 已有**存活**的其他 pid 标记时不能抢：否则会提前终止另一场截图的
    /// “贴图隐藏”保护（PIN-9）。这里用当前进程 pid 当中那个“别人”。
    #[test]
    fn claim_does_not_steal_a_live_marker() {
        let dir = tempfile::tempdir().unwrap();
        let live = std::process::id() as i32;
        std::fs::write(dir.path().join(MARKER), live.to_string()).unwrap();
        assert!(SnipActive::claim_in(dir.path(), live + 1).is_none());
    }

    #[test]
    fn concurrent_claims_never_both_succeed() {
        use std::sync::{Arc, Barrier};

        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping -n 5 127.0.0.1 >NUL"])
            .spawn()
            .expect("启动用于存活断言的子进程");
        #[cfg(unix)]
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("启动用于存活断言的子进程");
        let child_pid = child.id() as i32;
        let parent_pid = std::process::id() as i32;
        assert!(crate::platform::process_alive(child_pid));

        for _ in 0..64 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().to_path_buf();
            let start = Arc::new(Barrier::new(3));
            let a_start = start.clone();
            let b_start = start.clone();
            let a_path = path.clone();
            let b_path = path.clone();
            let a = std::thread::spawn(move || {
                a_start.wait();
                SnipActive::claim_in(&a_path, parent_pid)
            });
            let b = std::thread::spawn(move || {
                b_start.wait();
                SnipActive::claim_in(&b_path, child_pid)
            });
            start.wait();
            let a = a.join().unwrap();
            let b = b.join().unwrap();
            assert!(
                a.is_none() ^ b.is_none(),
                "两个存活截图竞争同一标记时只能有一个认领成功"
            );
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    /// 内容已经换成别人的 pid 时，Drop 不能替对方清标记。
    #[test]
    fn drop_keeps_a_marker_owned_by_someone_else() {
        let dir = tempfile::tempdir().unwrap();
        let guard = SnipActive::claim_in(dir.path(), 4000).unwrap();
        let marker = dir.path().join(MARKER);
        // 模拟另一场截图在 guard 存活期间接管了标记（例如 pid 复用后的新进程）。
        std::fs::write(&marker, "5000").unwrap();
        drop(guard);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "5000");
    }
}
