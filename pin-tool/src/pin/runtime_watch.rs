//! 贴图进程的运行时状态轮询：全部贴图可见性 + 截图覆盖层是否在运行。
//!
//! 后台线程每 500ms 读一次状态，只有快照变化才唤醒 UI；线程创建失败时
//! `PinApp` 退回 UI 线程轮询（`should_poll`）。

use super::*;

/// 截图进程是否仍在运行（标记文件里的 PID 存在）。
///
/// 不能直接检查 `/proc/<pid>`：非 Linux 平台没有 /proc，而且 PID 会被复用；
/// 统一走 `platform::process_alive`，与注册表清理使用同一套判断。
fn snip_marker_active() -> bool {
    snip_marker_active_at(
        &crate::config::runtime_dir(),
        crate::platform::process_alive,
    )
}

/// [`snip_marker_active`] 的可注入版本：`root` 与存活判定都由调用方给，
/// 便于用临时目录覆盖「文件缺失 / 非法 PID / 进程已退出」三种情况。
pub(super) fn snip_marker_active_at(root: &std::path::Path, alive: impl Fn(i32) -> bool) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join("snip-active")) else {
        return false;
    };
    marker_owner_alive(&text, alive, crate::platform::process_start_time)
}

/// 标记里的进程是否仍是当初那个进程。
///
/// 只查 `kill(pid, 0)` 不够：pid 会被复用，残留标记会让贴图永久压在
/// `Normal` 层、后续截图也认领不了它。标记记录了启动时刻时一并比较；
/// 旧格式或平台拿不到启动时刻则退回只查存活（保守：宁可多降层，也不能
/// 在截图真正进行时误判成「已结束」）。
fn marker_owner_alive(
    text: &str,
    alive: impl Fn(i32) -> bool,
    start_of: impl Fn(i32) -> Option<u64>,
) -> bool {
    let Some((pid, recorded)) = crate::runtime::parse_snip_marker(text) else {
        return false;
    };
    if !alive(pid) {
        return false;
    }
    match (recorded, start_of(pid)) {
        (Some(recorded), Some(current)) => recorded == current,
        _ => true,
    }
}

/// 一次运行状态快照：全部贴图是否可见、是否有截图覆盖层在运行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RuntimeSnapshot {
    pub(super) images_visible: bool,
    pub(super) snip_active: bool,
}

impl RuntimeSnapshot {
    pub(super) fn read() -> Self {
        Self {
            images_visible: state::images_visible(),
            snip_active: snip_marker_active(),
        }
    }

    #[cfg(test)]
    pub(super) fn read_at(root: &std::path::Path, alive: impl Fn(i32) -> bool) -> Self {
        Self {
            images_visible: state::images_visible_at(root),
            snip_active: snip_marker_active_at(root, alive),
        }
    }
}

/// 后台轮询运行状态；只有快照变化时才唤醒 UI。
///
/// 为什么需要独立线程：贴图没有输入事件时，egui 不会自己醒来；而“隐藏全部”
/// 与“截图期间降层”必须能被无输入地观察到。旧实现让 UI 线程每 500ms 醒来
/// **重绘一整帧**去读文件；这里把读盘移到后台线程，UI 只在状态真的变化时重绘，
/// 检测延迟仍是 500ms（与旧实现一致）。
pub(super) struct RuntimeWatcher {
    snapshot: Arc<Mutex<RuntimeSnapshot>>,
    /// (stop, condvar)：Drop 时立即唤醒线程，不必等满一个轮询间隔。
    control: Arc<(Mutex<bool>, std::sync::Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RuntimeWatcher {
    pub(super) fn spawn(
        ctx: egui::Context,
        initial: RuntimeSnapshot,
        interval: std::time::Duration,
    ) -> Self {
        let snapshot = Arc::new(Mutex::new(initial));
        let control = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let thread_snapshot = snapshot.clone();
        let thread_control = control.clone();
        let handle = std::thread::Builder::new()
            .name("pin-runtime-watch".into())
            .spawn(move || {
                let (lock, cvar) = &*thread_control;
                let mut last = initial;
                loop {
                    let guard = lock.lock().expect("runtime watcher 锁不可中毒");
                    let (guard, _) = cvar
                        .wait_timeout(guard, interval)
                        .expect("runtime watcher 等待不可失败");
                    if *guard {
                        break;
                    }
                    drop(guard);
                    let next = RuntimeSnapshot::read();
                    if next != last {
                        last = next;
                        *thread_snapshot.lock().expect("runtime snapshot 锁不可中毒") = next;
                        ctx.request_repaint();
                    }
                }
            })
            .map_err(|err| {
                // 线程创建失败时 update 会退回旧的定时轮询路径，功能不受影响。
                eprintln!("pin-tool: 无法启动贴图状态轮询线程: {err}");
            })
            .ok();
        Self {
            snapshot,
            control,
            handle,
        }
    }

    /// 后台线程是否真的起来了；失败时调用方退回 UI 线程轮询。
    pub(super) fn is_running(&self) -> bool {
        self.handle.is_some()
    }

    pub(super) fn current(&self) -> RuntimeSnapshot {
        *self.snapshot.lock().expect("runtime snapshot 锁不可中毒")
    }

    pub(super) fn set(&self, next: RuntimeSnapshot) {
        *self.snapshot.lock().expect("runtime snapshot 锁不可中毒") = next;
    }
}

impl Drop for RuntimeWatcher {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.control;
            *lock.lock().expect("runtime watcher 锁不可中毒") = true;
            cvar.notify_all();
            // 这里必须先释放锁再 join，否则线程醒来时拿不到锁会死锁。
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 是否到了下一次轮询运行状态的时刻。
///
/// `last == None` 表示进程刚启动：首帧必须立刻读一次，否则贴图会先按
/// 「可见 + 置顶」画一帧，隐藏状态或截图期间的降层要等 500ms 才纠正。
/// 用 `saturating_duration_since` 而不是减法：时钟回拨或 `last` 由测试注入到
/// “未来”时，最多多读一次，不会 panic 也不会永久停止轮询。
pub(super) fn should_poll(
    now: std::time::Instant,
    last: Option<std::time::Instant>,
    interval: std::time::Duration,
) -> bool {
    match last {
        None => true,
        Some(last) => now.saturating_duration_since(last) >= interval,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_requires_a_matching_start_time_when_both_sides_have_one() {
        let alive = |_pid| true;
        // 旧格式：只有 pid，退回存活判定。
        assert!(marker_owner_alive("1234", alive, |_| Some(77)));
        // 双方都有启动时刻：不同 = pid 已被复用，不能继续认为截图在进行。
        assert!(marker_owner_alive("1234 77", alive, |_| Some(77)));
        assert!(!marker_owner_alive("1234 78", alive, |_| Some(77)));
        // 进程已退出。
        assert!(!marker_owner_alive("1234 77", |_| false, |_| Some(77)));
        // 损坏内容。
        assert!(!marker_owner_alive("abc", alive, |_| Some(1)));
    }
}
