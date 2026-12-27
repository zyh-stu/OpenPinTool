//! 常驻守护进程：托盘图标 + 全局热键（默认 F1 截图 / F3 贴图，可在首选项里改绑）。
//!
//! 子模块：
//! - `tray`：StatusNotifierItem、自绘图标、宿主就绪后的重试
//! - `hotkeys`：全局热键控制器（Wayland GlobalShortcuts portal / X11 XGrabKey），
//!   启动时按配置注册、运行期约 1 秒内自动重绑
//!
//! 本模块只负责单实例、命令路由与子进程管理。

#[cfg(not(any(target_os = "linux", windows)))]
use anyhow::bail;
use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
mod hotkeys;
#[cfg(target_os = "linux")]
mod ipc;
#[cfg(windows)]
#[path = "ipc_windows.rs"]
mod ipc;
#[cfg(target_os = "linux")]
mod tray;

mod host;
mod protocol;
mod snip_worker;

use snip_worker::SnipWorkerPool;

pub(crate) use protocol::Request as Trigger;

/// 托盘与 portal 共用的 application id。
///
/// 必须是合法反向域名（至少两段）：xdg-desktop-portal 以它作为权限存储的键，
/// 全局快捷键没有它会被 GNOME 直接拒绝。
#[cfg(target_os = "linux")]
const APP_ID: &str = "pin.tool.PinTool";

#[derive(Debug, Clone, Copy)]
pub(super) enum Command {
    Snip,
    Paste,
    /// `config.json` 里的热键、后端或剪贴板历史开关变了：重新加载配置并应用。
    ///
    /// 为什么走命令通道而不是在轮询线程里直接改热键：注册器归主循环所有，
    /// 托盘事件与重绑必须串行，否则 Wayland 会话会被并发关闭/创建。
    ReloadConfig,
    /// 打开首选项窗口：像截图/贴图一样 spawn 独立子进程，
    /// 这样多个首选项窗口互不影响，也不占用守护进程主循环。
    Preferences,
    /// 打开/切换剪贴板历史面板（单实例常驻子进程）。
    ClipboardHistory,
    /// 内部命令：覆盖层在 Wayland 上无法被 F1 唤回时自行退出，daemon 重新抓图。
    ///
    /// 不暴露给 IPC：只有 [`wait_snip`] 读到专用退出码时才会发这条命令。
    SnipRestart,
    Quit,
}

pub fn run() -> Result<()> {
    let _lock = acquire_lock()?;
    // 上一个守护进程可能被强杀，留下过期的 hotkeys.json；首选项在锁被持有
    // 时就会信任它。拿到单实例锁后先清掉，等本进程重新上报。
    crate::hotkey_runtime::remove();
    // 开机自启 / 双击 pin-toolw 时预检一次渲染后端，结果写入 runtime/renderer，
    // 后续派生的截图/贴图/首选项进程直接采用，避免每个窗口都先失败一次。
    crate::renderer::preflight();
    crate::pin::state::cleanup_dead();
    let (tx, rx) = mpsc::channel::<Command>();

    #[cfg(any(target_os = "linux", windows))]
    {
        let config = crate::config::load();
        let mut host = host::start(tx.clone(), &config);

        println!(
            "pin-tool 守护进程已启动：{} 截图 / {} 贴图 / {} 剪贴板历史",
            config.snip_hotkey, config.paste_hotkey, config.clipboard_hotkey
        );
        let busy = Arc::new(AtomicBool::new(false));
        // 预热一个截图 worker：F1 时只写 `go`，省掉 CreateProcess（约 45ms）。
        // 首次 F1 若 worker 还没就绪，回退到原来的 spawn 路径。
        let workers = SnipWorkerPool::new();
        workers.prepare_async();
        run_loop(
            host.as_mut(),
            rx,
            &busy,
            &workers,
            tx,
            &crate::config::config_path(),
        );
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (tx, rx);
        bail!("守护进程（托盘 + 全局热键）目前只实现了 Linux / Windows；请直接使用 snip / paste 子命令")
    }
}

/// 主循环：把命令路由到宿主/子进程，退出时统一调用 [`host::Host::shutdown`]。
///
/// 单独抽出来是为了用假宿主测试「配置变化只重绑一次」和「退出一定 shutdown」，
/// 不需要 X server、托盘或真实子进程。
fn run_loop(
    host: &mut dyn host::Host,
    rx: Receiver<Command>,
    busy: &Arc<AtomicBool>,
    workers: &SnipWorkerPool,
    tx: Sender<Command>,
    config_path: &std::path::Path,
) {
    let mut gate = PasteGate::new();
    let mut last_preferences: Option<Instant> = None;
    for command in rx {
        if matches!(
            route(
                host,
                command,
                busy,
                &mut gate,
                &mut last_preferences,
                workers,
                &tx,
                config_path
            ),
            Routed::Quit
        ) {
            break;
        }
    }
    host.shutdown();
}

enum Routed {
    Continue,
    Quit,
}

/// 同一动作连发的去抖窗口：挡住按键重复与手抖双击。
const REPEAT_DEBOUNCE: Duration = Duration::from_millis(300);

/// 一次「截图手势」尾巴的判定窗口。
///
/// 连按 F3 的实测间隔是 100–350ms（2026-11-22 的 debug.log：0.61s 内 6 连击），
/// 取 500ms 作为滑动窗口的阈值：只要下一次 F3 距上一次截图相关事件不超过该值，
/// 就仍算同一串连按，不当作新的贴图请求。
const SNIP_GESTURE_TAIL: Duration = Duration::from_millis(500);

/// 截图子进程真正退出的单调时刻（共享给主循环）。
///
/// 为什么必须记退出、不能只用「截图期间最后一次 F3」：覆盖层收到 F3 后还要导出、
/// 复制、spawn 贴图、关窗，Windows 上这段收尾可长达数百毫秒；只按按键时刻计时，
/// 窗口会在进程退出前就过期，退出后的那一下又会变成重复贴图。
#[derive(Clone)]
struct SnipExitClock(Arc<std::sync::Mutex<Option<Instant>>>);

impl SnipExitClock {
    fn new() -> Self {
        Self(Arc::new(std::sync::Mutex::new(None)))
    }

    /// 截图子进程已退出：记录时刻，供 [`PasteGate`] 判断后续 F3 是否属于同一手势。
    fn note(&self) {
        if let Ok(mut at) = self.0.lock() {
            *at = Some(Instant::now());
        }
    }

    fn at(&self) -> Option<Instant> {
        self.0.lock().ok().and_then(|at| *at)
    }
}

/// F3 贴图手势闸门。
///
/// 为什么需要：截图期间按 F3 由守护进程转成 SIGUSR2 交给覆盖层收尾；覆盖层退出后，
/// 同一串连按里剩下的 F3 会落到「空闲」分支，把刚贴过的图再从剪贴板/关闭栈贴一遍。
/// 剪贴板路径没有洞标记，于是同一个选区会出现两张外观与右键菜单都不同的贴图
/// （棋盘蒙板 vs 普通透明贴图）。这里把「截图中的 F3 + 退出后尾巴上的 F3」统一
/// 视为一次手势，只有手势结束后再按才真正贴图。
struct PasteGate {
    exit: SnipExitClock,
    /// 最近一次落在手势尾巴上的 F3（截图中的 F3，或退出后仍在连按的那几下）。
    snip_tail: Option<Instant>,
    /// 最近一次真正启动的 paste。
    last_paste: Option<Instant>,
}

enum PasteAction {
    /// 截图进行中：交给覆盖层收尾（覆盖层自己保证幂等）。
    SignalSnip,
    /// 属于上一串 F3 或重复触发，忽略。
    Ignore(&'static str),
    /// 正常启动 paste。
    Launch,
}

impl PasteGate {
    fn new() -> Self {
        Self {
            exit: SnipExitClock::new(),
            snip_tail: None,
            last_paste: None,
        }
    }

    fn exit_clock(&self) -> SnipExitClock {
        self.exit.clone()
    }

    /// 判定这次 F3 该干什么。`decide` 自己会推进滑动窗口，调用方不要另记时刻。
    fn decide(&mut self, busy: bool, now: Instant) -> PasteAction {
        if busy {
            self.snip_tail = Some(now);
            return PasteAction::SignalSnip;
        }
        // 退出时刻只用于延长「截图期间已经按过 F3」的手势尾巴；单纯退出截图
        // 不能把之后第一次正常贴图请求也吞掉。
        let last_snip = self
            .snip_tail
            .map(|tail| self.exit.at().map_or(tail, |exit| tail.max(exit)));
        if let Some(last) = last_snip {
            if now.saturating_duration_since(last) < SNIP_GESTURE_TAIL {
                // 滑动窗口：连按多久都只算一次手势，避免尾巴上再漏一下。
                self.snip_tail = Some(now);
                return PasteAction::Ignore("截图退出后的同一串 F3");
            }
        }
        if let Some(last) = self.last_paste {
            if now.saturating_duration_since(last) < REPEAT_DEBOUNCE {
                return PasteAction::Ignore("300ms 内的重复贴图触发");
            }
        }
        self.last_paste = Some(now);
        PasteAction::Launch
    }
}

#[allow(clippy::too_many_arguments)]
fn route(
    host: &mut dyn host::Host,
    command: Command,
    busy: &Arc<AtomicBool>,
    gate: &mut PasteGate,
    last_preferences: &mut Option<Instant>,
    workers: &SnipWorkerPool,
    tx: &Sender<Command>,
    config_path: &std::path::Path,
) -> Routed {
    match command {
        Command::Snip => start_snip(busy, gate.exit_clock(), workers, tx),
        Command::SnipRestart => {
            // 旧覆盖层已经按专用退出码结束；这里重新抓当前屏幕，避免它停在
            // 另一个工作区时 F1 永远只能唤起一个看不见的窗口。
            crate::debug_log!("daemon: 覆盖层请求重新截图，开始新会话");
            start_snip(busy, gate.exit_clock(), workers, tx);
        }
        Command::Paste => match gate.decide(busy.load(Ordering::SeqCst), Instant::now()) {
            PasteAction::SignalSnip => pin_snip(),
            PasteAction::Ignore(reason) => {
                crate::debug_log!("daemon: 忽略贴图触发：{reason}");
            }
            PasteAction::Launch => launch("paste", busy, gate.exit_clock(), tx),
        },
        Command::ReloadConfig => {
            // 重新读盘而不是复用轮询线程的值：保存与轮询之间有竞态，
            // 以主循环读到的完整配置为准。必须用只读入口：`config::load()` 在
            // 文件被删除/损坏时会回退默认值并补写文件，等于把热键改回 F1/F3。
            match crate::hotkey_runtime::read_config(config_path) {
                Some(config) => host.reload(&config),
                None => crate::debug_log!("daemon: 配置不可读，保留当前热键绑定与剪贴板监听状态"),
            }
        }
        Command::ClipboardHistory => match crate::hotkey_runtime::read_config(config_path) {
            Some(config) if config.clipboard_history_enabled => {
                if let Err(err) = crate::clipboard_history::toggle_panel() {
                    crate::debug_log!("daemon: 打开剪贴板历史面板失败：{err:#}");
                    crate::notify::notify(
                        "Pin Tool",
                        &format!("无法打开剪贴板历史面板：{err:#}"),
                    );
                }
            }
            Some(_) => crate::debug_log!("daemon: 剪贴板历史已关闭，忽略打开面板"),
            None => crate::debug_log!("daemon: 配置不可读，忽略打开剪贴板历史面板"),
        },
        Command::Preferences => {
            // 首选项没有单实例锁：重复触发会开两个窗口。做 300ms 去抖。
            let now = Instant::now();
            let duplicate = last_preferences
                .map(|last| now.duration_since(last) < REPEAT_DEBOUNCE)
                .unwrap_or(false);
            if duplicate {
                crate::debug_log!("daemon: 忽略 300ms 内的重复首选项触发");
            } else {
                *last_preferences = Some(now);
                launch("preferences", busy, gate.exit_clock(), tx);
            }
        }
        Command::Quit => return Routed::Quit,
    }
    Routed::Continue
}

/// F1 路由：优先使用预启动 worker（省掉 CreateProcess），失败回退到正常 spawn。
fn start_snip(
    busy: &Arc<AtomicBool>,
    exit: SnipExitClock,
    workers: &SnipWorkerPool,
    tx: &Sender<Command>,
) {
    if busy.load(Ordering::SeqCst) {
        // 已有截图在进行：把覆盖层唤回，而不是再开一个。
        raise_snip();
        return;
    }
    if let Some(mut worker) = workers.take() {
        if let Some(child) = worker.start() {
            busy.store(true, Ordering::SeqCst);
            SNIP_PID.store(child.id() as i32, Ordering::SeqCst);
            crate::debug_log!("daemon: snip worker started pid={}", child.id());
            // 立即准备下一个：下一次 F1 继续免 spawn。
            workers.prepare_async();
            wait_snip(child, busy.clone(), exit, tx.clone());
            return;
        }
        // worker 已退出/写失败：它随 `worker` drop 被清理，走普通 spawn。
        crate::debug_log!("daemon: snip worker 不可用，回退到 spawn");
    }
    launch("snip", busy, exit, tx);
    workers.prepare_async();
}

/// 等待截图子进程退出；清 `SNIP_PID`、记录退出时刻、清 `busy`。
///
/// 顺序不能反：主循环看到空闲时一定能读到本次退出，F3 的“同一串连按”窗口
/// 不会因为这段竞态提前失效。
fn wait_snip(
    mut child: std::process::Child,
    busy: Arc<AtomicBool>,
    exit: SnipExitClock,
    tx: Sender<Command>,
) {
    let pid = child.id();
    std::thread::spawn(move || {
        let status = child.wait();
        crate::debug_log!("daemon: child snip pid={pid} exited: {status:?}");
        let code = status.ok().and_then(|status| status.code());
        SNIP_PID.store(0, Ordering::SeqCst);
        exit.note();
        busy.store(false, Ordering::SeqCst);
        if code == Some(crate::runtime::SNIP_RESTART_EXIT) {
            // 等合成器把旧窗口和输入 grab 收干净再抓屏，否则新截图可能把
            // 正在消失的旧覆盖层画进底图。250ms 只影响这一条异常路径。
            std::thread::sleep(Duration::from_millis(250));
            crate::debug_log!("daemon: 覆盖层退出请求重新截图，重启 snip");
            let _ = tx.send(Command::SnipRestart);
        }
    });
}

fn launch(arg: &str, busy: &Arc<AtomicBool>, exit: SnipExitClock, tx: &Sender<Command>) {
    let is_snip = arg == "snip";
    if is_snip && busy.swap(true, Ordering::SeqCst) {
        // 已有截图覆盖层在运行：把它唤回，而不是静默忽略这次热键。
        raise_snip();
        return;
    }
    let exe = match crate::platform::windowless_executable() {
        Ok(exe) => exe,
        Err(err) => {
            // GUI 子系统（pin-toolw.exe）的 stderr 是 NULL，只 eprintln 时
            // 用户按 F1/F3 毫无反应且没有任何线索；同时写日志并弹通知（DMN-16）。
            if is_snip {
                // 已经 swap(true) 过；找不到 exe 时不能让 busy 永久卡住。
                busy.store(false, Ordering::SeqCst);
            }
            let reason = format!("无法定位可执行文件：{err:#}");
            eprintln!("pin-tool: {reason}");
            crate::debug_log!("daemon: {reason}");
            crate::notify::notify("Pin Tool", &format!("{reason}；请重新安装 pin-tool。"));
            return;
        }
    };
    let mut command = std::process::Command::new(exe);
    command.arg(arg);
    if is_snip {
        // 只有守护进程托管的截图才能用隐藏会话的 F1/F3 结束；
        // 直接 CLI 运行没有这个标记，工具栏会禁用滚动截图。
        command.env("PIN_TOOL_DAEMON", "1");
    }
    match command.spawn() {
        Ok(mut child) => {
            let child_pid = child.id();
            let child_arg = arg.to_string();
            crate::debug_log!("daemon: spawned {child_arg} pid={child_pid}");
            if is_snip {
                SNIP_PID.store(child_pid as i32, Ordering::SeqCst);
                wait_snip(child, busy.clone(), exit, tx.clone());
            } else {
                std::thread::spawn(move || {
                    let status = child.wait();
                    crate::debug_log!(
                        "daemon: child {child_arg} pid={child_pid} exited: {status:?}"
                    );
                });
            }
        }
        Err(err) => {
            if is_snip {
                busy.store(false, Ordering::SeqCst);
            }
            // 失败路径必须同时给调试日志和系统通知：宿主是 GUI 子系统，
            // stderr 被丢弃，用户只会看到「按了热键没反应」（DMN-16）。
            let label = match arg {
                "snip" => "截图",
                "paste" => "贴图",
                "preferences" => "首选项",
                other => other,
            };
            let reason = format!("启动{label}子进程失败：{err}");
            eprintln!("pin-tool: {reason}");
            crate::debug_log!("daemon: {reason}");
            crate::notify::notify("Pin Tool", &format!("{reason}；请检查安装目录是否完整。"));
        }
    }
}

/// 正在运行的截图覆盖层 pid，第二次 F1 时用它唤回。
static SNIP_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// marker PID 是否属于本轮截图进程本身或它重拉出的直接子进程。
///
/// `snip-active` 是用户级共享文件，可能残留或被另一场截图改写；只检查「进程存活」
/// 会把控制事件送给无关进程，必须同时证明父子关系。
#[cfg_attr(not(windows), allow(dead_code))]
fn owned_snip_pid(
    spawned: i32,
    marker: i32,
    parent_of: impl FnOnce(i32) -> Option<u32>,
) -> Option<i32> {
    if spawned <= 0 || marker <= 0 {
        return None;
    }
    if marker == spawned || parent_of(marker) == Some(spawned as u32) {
        Some(marker)
    } else {
        None
    }
}

/// 本轮截图实际应该接收 raise/pin 的 pid。
///
/// glow 初始化失败会带 `PIN_TOOL_RENDERER=wgpu` 重拉进程；`snip-active` 由真正
/// 创建覆盖层的进程写入，比 spawn 时的 pid 更可靠。标记还没写入（重拉刚开始）、
/// 内容失效或不属于本轮进程时才退回 `SNIP_PID`，此时发失败也无副作用。
fn snip_target_pid() -> i32 {
    let spawned = SNIP_PID.load(Ordering::SeqCst);
    #[cfg(windows)]
    {
        if let Some(pid) = crate::runtime::active_snip_pid() {
            if let Some(owned) = owned_snip_pid(spawned, pid, crate::platform::process_parent_pid) {
                if owned != spawned {
                    crate::debug_log!(
                        "daemon: snip active pid {owned}（spawn={spawned}），按实际 pid 发送"
                    );
                }
                return owned;
            }
            crate::debug_log!(
                "daemon: 忽略不属于本轮截图的 snip-active pid {pid}（spawn={spawned}）"
            );
        }
    }
    spawned
}

/// 发送前先做归属校验：`SNIP_PID` 清零依赖 waiter 线程的 `wait()` 返回，
/// 子进程退出与清零之间 pid 可能已被内核复用；SIGUSR 对陌生进程的默认动作是
/// 终止，比「丢一次唤起」严重得多，因此宁可不打也不误发（工单 09-1）。
#[cfg(unix)]
fn snip_signal_target(pid: i32) -> bool {
    if crate::platform::owns_pid(pid) {
        return true;
    }
    crate::debug_log!(
        "daemon: 拒绝向 pid {pid} 发送截图信号：进程已不是本程序（已退出或 pid 被复用）"
    );
    false
}

fn raise_snip() {
    let pid = snip_target_pid();
    if pid <= 0 {
        return;
    }
    #[cfg(unix)]
    if !snip_signal_target(pid) {
        return;
    }
    #[cfg(unix)]
    if let Err(err) = crate::platform::send_process_signal(pid, libc::SIGUSR1) {
        crate::debug_log!("daemon: 向 pid {pid} 发送唤回信号失败: {err}");
        return;
    }
    #[cfg(windows)]
    if let Err(err) = crate::snip_control::send(pid as u32, crate::snip_control::Action::Raise) {
        if crate::config::debug_enabled() {
            eprintln!("daemon: F1 while snipping -> 无法唤起 pid {pid}: {err:#}");
        }
        return;
    }
    if crate::config::debug_enabled() {
        eprintln!("daemon: F1 while snipping -> raise pid {pid}");
    }
}

/// 截图覆盖层打开时按 F3：贴当前截图，而不是剪贴板内容。
fn pin_snip() {
    let pid = snip_target_pid();
    if pid <= 0 {
        return;
    }
    #[cfg(unix)]
    if !snip_signal_target(pid) {
        return;
    }
    #[cfg(unix)]
    if let Err(err) = crate::platform::send_process_signal(pid, libc::SIGUSR2) {
        crate::debug_log!("daemon: 向 pid {pid} 发送贴图信号失败: {err}");
        return;
    }
    #[cfg(windows)]
    if let Err(err) = crate::snip_control::send(pid as u32, crate::snip_control::Action::Pin) {
        if crate::config::debug_enabled() {
            eprintln!("daemon: F3 while snipping -> 无法贴图 pid {pid}: {err:#}");
        }
        return;
    }
    if crate::config::debug_enabled() {
        eprintln!("daemon: F3 while snipping -> pin pid {pid}");
    }
}

fn acquire_lock() -> Result<std::fs::File> {
    use fs2::FileExt;

    let path = crate::config::lock_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("无法创建运行时目录 {}", parent.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options
        .create(true)
        // 锁文件只用于 flock，内容无意义；绝不能 truncate 别的实例正在持有的文件。
        .truncate(false)
        .read(true)
        .write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&path)
        .with_context(|| format!("无法创建锁文件 {}", path.display()))?;
    // fs2 在 Unix 上是 flock、Windows 上是 LockFileEx；锁随进程退出自动释放。
    //
    // 首选项探测存活时会短暂持有同一把锁：直接失败会让“恰好此刻启动”的
    // 守护进程误判已在运行。给 1 秒重试窗口，仍失败才报错。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(file),
            Err(err) if crate::fsutil::lock_is_busy(&err) => {
                if std::time::Instant::now() >= deadline {
                    return Err(err).context("pin-tool 守护进程已在运行");
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(err) => return Err(err).context("无法获取守护进程锁"),
        }
    }
}

/// 把 `pin-tool trigger snip|paste` 转给正在运行的守护进程。
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn trigger(trigger: Trigger) -> Result<()> {
    ipc::trigger(trigger)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub(crate) fn trigger(_trigger: Trigger) -> Result<()> {
    anyhow::bail!("命令通道目前只实现了 Linux 和 Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snip_marker_requires_the_spawned_process_or_its_child() {
        assert_eq!(owned_snip_pid(100, 100, |_| None), Some(100));
        assert_eq!(owned_snip_pid(100, 101, |_| Some(100)), Some(101));
        assert_eq!(owned_snip_pid(100, 101, |_| Some(999)), None);
        assert_eq!(owned_snip_pid(100, 101, |_| None), None);
        assert_eq!(owned_snip_pid(0, 101, |_| Some(0)), None);
        assert_eq!(owned_snip_pid(100, 0, |_| Some(100)), None);
    }
    use std::cell::Cell;
    use std::rc::Rc;

    struct FakeHost {
        reloads: Rc<Cell<usize>>,
        shutdowns: Rc<Cell<usize>>,
    }

    impl host::Host for FakeHost {
        fn reload(&mut self, _config: &crate::config::Config) {
            self.reloads.set(self.reloads.get() + 1);
        }

        fn shutdown(&mut self) {
            self.shutdowns.set(self.shutdowns.get() + 1);
        }
    }

    #[test]
    fn reload_command_hits_the_host_once_and_quit_shuts_down() {
        let (tx, rx) = mpsc::channel();
        tx.send(Command::ReloadConfig).unwrap();
        tx.send(Command::Quit).unwrap();

        let reloads = Rc::new(Cell::new(0));
        let shutdowns = Rc::new(Cell::new(0));
        let mut fake = FakeHost {
            reloads: reloads.clone(),
            shutdowns: shutdowns.clone(),
        };
        let busy = Arc::new(AtomicBool::new(false));
        let workers = snip_worker::SnipWorkerPool::disabled();
        // 用临时配置文件隔离：测试不应依赖运行机上是否已经存在真实配置
        // （Windows 全新用户目录下配置尚未创建，旧实现会把这条断言误判为失败）。
        let config_dir = tempfile::tempdir().unwrap();
        let config_path = config_dir.path().join("config.json");
        std::fs::write(&config_path, "{}").unwrap();

        run_loop(&mut fake, rx, &busy, &workers, tx, &config_path);

        assert_eq!(reloads.get(), 1, "一次 ReloadConfig 只能触发一次重绑");
        assert_eq!(shutdowns.get(), 1, "Quit 退出时必须调用宿主 shutdown");
    }

    /// 覆盖层用专用退出码表示“F1 唤回失败，请重新抓图”。
    #[cfg(unix)]
    #[test]
    fn restart_exit_code_requeues_a_snip() {
        let (tx, rx) = mpsc::channel();
        let busy = Arc::new(AtomicBool::new(true));
        let exit = SnipExitClock::new();
        let child = std::process::Command::new("sh")
            .args(["-c", "exit 86"])
            .spawn()
            .expect("必须能启动 sh");

        wait_snip(child, busy.clone(), exit.clone(), tx);

        let command = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("专用退出码必须重新投递截图命令");
        assert!(matches!(command, Command::SnipRestart));
        assert!(!busy.load(Ordering::SeqCst), "重试前必须先清 busy");
        assert!(exit.at().is_some(), "退出时刻仍要记录，供 F3 手势判定");
    }

    /// 正常取消/退出不能触发重试，否则用户按 Esc 会立刻又弹一张截图。
    #[cfg(unix)]
    #[test]
    fn normal_exit_does_not_requeue_a_snip() {
        let (tx, rx) = mpsc::channel();
        let busy = Arc::new(AtomicBool::new(true));
        let exit = SnipExitClock::new();
        let child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("必须能启动 sh");

        wait_snip(child, busy.clone(), exit, tx);

        assert!(
            rx.recv_timeout(Duration::from_millis(600)).is_err(),
            "正常退出不应投递 SnipRestart"
        );
        assert!(!busy.load(Ordering::SeqCst));
    }

    /// 2026-11-22 实机复现：0.61s 内 6 连击 F3，前 3 下进截图收尾，第 4 下落在
    /// 覆盖层退出后 70ms，被当成新的贴图请求 → 同一选区多出一张「普通透明贴图」
    /// （剪贴板路径没有洞标记，右键菜单也退化成普通贴图）。
    #[test]
    fn f3_burst_around_a_snip_pin_counts_as_one_gesture() {
        let t0 = Instant::now();
        let mut gate = PasteGate::new();
        assert!(matches!(gate.decide(true, t0), PasteAction::SignalSnip));

        // 覆盖层退出后同一串连按：间隔 100–350ms，全部忽略。
        for ms in [70u64, 190, 310, 420, 700] {
            let action = gate.decide(false, t0 + Duration::from_millis(ms));
            assert!(
                matches!(action, PasteAction::Ignore(_)),
                "{ms}ms 处的 F3 属于同一串，不能再去贴剪贴板"
            );
        }

        // 停手两秒后才是新的贴图请求。
        assert!(matches!(
            gate.decide(false, t0 + Duration::from_millis(2_000)),
            PasteAction::Launch
        ));
    }

    /// 截图期间没有按 F3 时，退出时刻不能抑制之后第一次正常贴图请求。
    #[test]
    fn paste_launches_right_after_snip_exits_without_f3() {
        let mut gate = PasteGate::new();
        gate.exit_clock().note();
        let now = Instant::now();

        assert!(matches!(
            gate.decide(false, now + Duration::from_millis(100)),
            PasteAction::Launch
        ));
    }

    /// 普通连点 F3 仍由 300ms 去抖挡住，且不影响之后正常的贴图。
    #[test]
    fn repeated_idle_paste_within_debounce_is_ignored() {
        let t0 = Instant::now();
        let mut gate = PasteGate::new();
        assert!(matches!(gate.decide(false, t0), PasteAction::Launch));
        assert!(matches!(
            gate.decide(false, t0 + Duration::from_millis(120)),
            PasteAction::Ignore(_)
        ));
        assert!(matches!(
            gate.decide(false, t0 + Duration::from_millis(400)),
            PasteAction::Launch
        ));
    }
}
