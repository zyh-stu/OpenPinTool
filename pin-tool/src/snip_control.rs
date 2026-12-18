//! Windows 截图进程的控制通道：两个按 pid 命名的自动重置事件。
//!
//! Ubuntu 版用 `SIGUSR1` / `SIGUSR2` 让正在截图覆盖层「回到前台」或「直接贴图」；
//! Windows 没有同样的信号语义，这里为每个截图进程开两个事件：
//! `Local\pin-tool-snip-<pid>-raise` 与 `Local\pin-tool-snip-<pid>-pin`。
//!
//! 事件由截图进程自己创建，并且在抓屏之前就绪，保证用户在 portal/抓屏等待期间
//! 连按 F1/F3 也能被接住。相比原来的命名管道：
//! - 没有「连接 → 2 秒限时读 → 断开」的模型，不存在半连接拖慢后续按键；
//! - 没有每连接线程，也不需要连接数上限兜底，资源是两个固定内核对象；
//! - 客户端只需 `OpenEventW` + `SetEvent`，失败立刻可见（pid 已退出/不是本程序）。
//!
//! 自动重置语义：事件被等待线程消费后自动归零，连按多次只会合并成一次待处理
//! 信号。这与原有「连按只算一次手势」的行为一致——覆盖层按帧轮询原子标记，
//! 同一帧内收到多次 raise/pin 本来也只生效一次。事件随创建进程退出自动销毁，
//! 不会留下半连接或需要清理的实例。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{WaitForMultipleObjects, INFINITE};

use crate::platform::win_event;

/// 同一进程只启动一次控制通道。
///
/// 事件名按 pid 固定（`Local\pin-tool-snip-<pid>-raise`），`win_event::create` 会拒绝
/// 同名事件的第二次创建；而截图进程是「一次进程一次截图」，重复调用只可能来自初始化
/// 路径被重复执行（`runtime` 与 `snip_control` 的测试里各有一次 `install_snip_signals`）。
/// 用互斥锁让首个调用完成创建、后来者直接复用：既避免第二个等待线程分摊 auto-reset
/// 信号，也避免同进程内误报「事件已存在」。
static START_LOCK: Mutex<()> = Mutex::new(());
static STARTED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Raise,
    Pin,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Self::Raise => "raise",
            Self::Pin => "pin",
        }
    }

    fn apply(self) {
        match self {
            Self::Raise => crate::runtime::SNIP_RAISE.store(true, Ordering::SeqCst),
            Self::Pin => crate::runtime::SNIP_PIN.store(true, Ordering::SeqCst),
        }
    }
}

/// 某个截图进程某个动作的事件名。`Local\` 限定在同一登录会话内。
fn event_name(pid: u32, action: Action) -> String {
    format!(r"Local\pin-tool-snip-{pid}-{}", action.as_str())
}

/// 在截图进程内启动控制事件与等待线程。失败只记录日志，不影响截图本身。
pub(crate) fn start() -> Result<()> {
    // 锁中毒只说明此前有线程在本函数内 panic；这里没有需要保护的不变式，
    // 取回守卫继续串行化即可，不必让后续启动直接失败。
    let _guard = START_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if STARTED.load(Ordering::SeqCst) {
        return Ok(());
    }
    let pid = std::process::id();
    // `false` = auto-reset：一次 Wait 只消费一次信号。
    let raise = win_event::create(
        Some(&event_name(pid, Action::Raise)),
        false,
        "截图控制事件",
    )?;
    let pin = match win_event::create(
        Some(&event_name(pid, Action::Pin)),
        false,
        "截图控制事件",
    ) {
        Ok(pin) => pin,
        Err(err) => {
            // 第二个事件失败：第一个不能被泄漏。
            win_event::close(raise);
            return Err(err);
        }
    };

    // 用 usize 捕获句柄：`spawn` 失败时闭包被丢弃，外层仍需原 HANDLE 做收尾。
    let raise_raw = raise as usize;
    let pin_raw = pin as usize;
    if let Err(err) = std::thread::Builder::new()
        .name("pin-tool-snip-control".into())
        .spawn(move || serve(raise_raw, pin_raw))
    {
        win_event::close(raise);
        win_event::close(pin);
        return Err(err).context("无法启动截图控制线程");
    }
    // 成功时线程持有句柄直到进程退出（事件随之销毁）；调用方不需要再管理。
    STARTED.store(true, Ordering::SeqCst);
    Ok(())
}

/// 等待两个动作事件；每次唤醒都置位对应原子标记并请求重绘。
///
/// 为什么不能只等一个事件：auto-reset 事件只唤醒一个等待者，用
/// `WaitForMultipleObjects` 才能同时覆盖 raise 与 pin，并且两次按键之间不需要
/// 重建任何东西。任何失败（句柄被外部关闭等）都直接退出并关闭句柄，避免在
/// 无效句柄上空转。
fn serve(raise_raw: usize, pin_raw: usize) {
    let handles = [raise_raw as HANDLE, pin_raw as HANDLE];
    loop {
        let index = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if index == WAIT_OBJECT_0 {
            Action::Raise.apply();
            // 覆盖层可能正处于空闲（没有输入事件）；直接请求重绘，
            // 不再依赖 200ms 定时轮询。上下文还没登记时是空操作，
            // 首帧会照常读取已置位的原子标记。
            crate::runtime::wake_snip();
        } else if index == WAIT_OBJECT_0 + 1 {
            Action::Pin.apply();
            crate::runtime::wake_snip();
        } else {
            // WAIT_FAILED 或意外的返回值：继续等只会立刻重复返回，必须退出。
            crate::debug_log!("snip: 截图控制事件等待失败（index={index}），停止控制线程");
            break;
        }
    }
    win_event::close(handles[0]);
    win_event::close(handles[1]);
}

/// 守护进程侧：把「唤起 / 贴图」发给指定截图进程。
pub(crate) fn send(pid: u32, action: Action) -> Result<()> {
    if pid == 0 {
        bail!("截图进程 PID 无效");
    }
    let name = event_name(pid, action);
    let handle = win_event::open(&name, "截图控制事件", "截图进程可能已退出")?;
    // 先取错误码再关句柄：`CloseHandle` 可能改写线程的 last-error。
    let set_error = win_event::set(handle).err();
    win_event::close(handle);
    if let Some(err) = set_error {
        bail!(
            "无法向截图进程 pid {pid} 发送 {}（SetEvent 错误 {err}）",
            action.as_str()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn event_name_carries_pid_and_action() {
        // 名字必须能区分进程与动作：daemon 只凭 pid + 动作定位目标事件。
        let raise = event_name(4321, Action::Raise);
        assert!(raise.contains("4321"), "{raise}");
        assert!(raise.ends_with("-raise"), "{raise}");
        assert!(raise.starts_with(r"Local\pin-tool-snip-"), "{raise}");

        let pin = event_name(4321, Action::Pin);
        assert!(pin.contains("4321"), "{pin}");
        assert!(pin.ends_with("-pin"), "{pin}");
        assert_ne!(raise, pin);
    }

    /// 同一进程重复启动必须幂等：事件名按 pid 固定，第二次创建会被视为重复启动。
    #[test]
    fn repeated_start_reuses_the_existing_control_events() {
        start().expect("首次启动必须成功");
        start().expect("重复启动必须复用已有控制事件而不是报「已存在」");
    }

    /// 端到端：本进程启动控制事件后，`send` 能唤醒等待线程并置位原子标记。
    #[test]
    fn send_sets_the_matching_flag() {
        start().expect("截图控制事件必须能创建");
        let pid = std::process::id();
        let targets: [(Action, &std::sync::atomic::AtomicBool); 2] = [
            (Action::Raise, &crate::runtime::SNIP_RAISE),
            (Action::Pin, &crate::runtime::SNIP_PIN),
        ];

        for (action, flag) in targets {
            flag.store(false, Ordering::SeqCst);
            send(pid, action).expect("控制事件必须能置位");

            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline && !flag.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                flag.load(Ordering::SeqCst),
                "{} 必须置位对应原子标记",
                action.as_str()
            );
        }
    }

    #[test]
    fn invalid_pid_is_rejected() {
        assert!(send(0, Action::Raise).is_err());
    }
}
