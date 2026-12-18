//! 守护进程预启动的截图 worker。
//!
//! 目的：把 F1 路径上的 `CreateProcess`（实测 40–45 ms）提前到用户按键之前。worker
//! 在 daemon 启动时/每次截图后预先 spawn，阻塞在 **stdin** 上；F1 只写一行 `go`，
//! worker 执行与普通 `snip` 完全相同的流程。
//!
//! 为什么用 stdin 管道而不是命名管道/socket：Windows 与 Unix 都只需要
//! `Stdio::piped()`；worker 的退出条件天然是“父进程关闭 stdin”（daemon 退出或
//! 被杀），不需要额外的路径、权限、残留文件清理。worker 仍是独立进程，保留
//! “一次截图一个进程”的隔离性。
//!
//! 失败策略：预热/写 `go` 失败一律回退到原来的 `launch("snip")`，功能不受影响。

use anyhow::{Context, Result};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::time::Duration;

/// 预热失败后的首次重试间隔。
///
/// 开机自启后几秒内系统还在起服务、读盘，`fork/exec` 偶发失败并不罕见：
/// 实测（2026-11-24）daemon 18:51:30 启动时预热没有成功，直到 18:54 第一次
/// 按 F1 才补上，那个 3.5 分钟的窗口里每次截图都是完整冷启动（用户体感
/// 4–5 秒）。只试一次的预热等于「开机后第一次 F1 必然没预热」。
const RETRY_MIN: Duration = Duration::from_millis(500);

/// 退避封顶。
///
/// 长期失败（例如安装目录里的二进制被删）不能每 500ms 刷一条日志，但也不能
/// 放弃：10 秒一次的探测成本可以忽略，用户换回二进制后能自动恢复。
const RETRY_MAX: Duration = Duration::from_secs(10);

pub(super) struct SnipWorker {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
}

impl SnipWorker {
    fn prepare() -> Result<Self> {
        let exe = crate::platform::windowless_executable()?;
        let mut command = Command::new(exe);
        command
            .arg("__snip-worker")
            // 与 launch("snip") 保持同环境：工具栏的滚动截图入口依赖它。
            .env("PIN_TOOL_DAEMON", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let mut child = command.spawn().context("无法启动预热的截图 worker")?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("预热的截图 worker 没有 stdin（无法等待 go）");
        };
        crate::debug_log!("daemon: snip worker prepared pid={}", child.id());
        Ok(Self {
            child: Some(child),
            stdin: Some(stdin),
        })
    }

    /// 发送 `go` 并交出子进程；worker 已退出/写管道失败时返回 `None`，由调用方回退。
    pub(super) fn start(&mut self) -> Option<Child> {
        use std::io::Write as _;

        self.child.as_ref()?;
        if let Some(child) = self.child.as_mut() {
            if let Ok(Some(_)) = child.try_wait() {
                crate::debug_log!("daemon: snip worker 在 go 之前已退出");
                return None;
            }
        }
        let mut stdin = self.stdin.take()?;
        if stdin
            .write_all(b"go\n")
            .and_then(|_| stdin.flush())
            .is_err()
        {
            crate::debug_log!("daemon: snip worker 的 stdin 写入失败");
            return None;
        }
        // worker 读到 go 后会继续执行截图；关闭 stdin 让它知道不会再有命令。
        drop(stdin);
        self.child.take()
    }
}

impl Drop for SnipWorker {
    fn drop(&mut self) {
        // 关闭 stdin：worker 读到 EOF 后自行退出。正常 `start()` 已经把 child
        // 取走；这里只剩“没被使用”的 worker，kill 兜底避免僵尸/残留进程。
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// 单槽 worker 池：后台准备一个，F1 时取走，并立即准备下一个。
pub(super) struct SnipWorkerPool {
    tx: Option<SyncSender<SnipWorker>>,
    rx: Option<Receiver<SnipWorker>>,
    preparing: Arc<AtomicBool>,
}

impl SnipWorkerPool {
    pub(super) fn new() -> Self {
        let (tx, rx) = mpsc::sync_channel(1);
        Self {
            tx: Some(tx),
            rx: Some(rx),
            preparing: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 单元测试用：不 spawn 任何真实进程，`take()` 永远返回 `None`（走原路径）。
    #[cfg(test)]
    pub(super) fn disabled() -> Self {
        Self {
            tx: None,
            rx: None,
            preparing: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 在后台准备下一个 worker；已有一次准备在途时直接返回。
    ///
    /// 失败不放弃：按 [`RETRY_MIN`] 起步、翻倍到 [`RETRY_MAX`] 退避重试，直到把
    /// worker 放进通道（或通道里已有 worker / daemon 已退出）。这样开机瞬间的
    /// 一次性失败不会让整个开机周期都没有预热 worker。
    pub(super) fn prepare_async(&self) {
        let Some(tx) = self.tx.clone() else {
            return;
        };
        if self.preparing.swap(true, Ordering::SeqCst) {
            return;
        }
        let preparing = self.preparing.clone();
        let thread_preparing = preparing.clone();
        let spawned = std::thread::Builder::new()
            .name("snip-worker-prep".into())
            .spawn(move || {
                let mut delay = RETRY_MIN;
                loop {
                    match SnipWorker::prepare() {
                        Ok(worker) => {
                            // 先清正在准备的标志，再投递（非阻塞）：worker 一旦进槽，
                            // 主线程可能立刻取走并再次 prepare_async；标志若还挂着，
                            // 这次预热会被当成「已有一次在途」而吞掉（L27）。
                            thread_preparing.store(false, Ordering::SeqCst);
                            // 通道满说明已经有一个可用 worker；断开说明 daemon 已退出。
                            // 两种情况下这份新 worker 都随值 drop（stdin 关闭后自行退出）。
                            match tx.try_send(worker) {
                                Ok(()) => {}
                                Err(mpsc::TrySendError::Full(worker)) => {
                                    crate::debug_log!("daemon: snip worker 槽位已满，丢弃");
                                    drop(worker);
                                }
                                Err(mpsc::TrySendError::Disconnected(worker)) => {
                                    crate::debug_log!("daemon: snip worker 未被接收，丢弃");
                                    drop(worker);
                                }
                            }
                            break;
                        }
                        Err(err) => {
                            // 开机自启不带 --debug，`debug_log!` 不会落盘；失败原因是
                            // 唯一线索，必须无条件写 stderr（Linux 上进 journald）。
                            eprintln!(
                                "pin-tool: 预热截图 worker 失败（{}ms 后重试）: {err:#}",
                                delay.as_millis()
                            );
                            crate::debug_log!("daemon: 预热截图 worker 失败: {err:#}");
                            std::thread::sleep(delay);
                            delay = next_retry_delay(delay);
                        }
                    }
                }
            });
        if let Err(err) = spawned {
            preparing.store(false, Ordering::SeqCst);
            crate::debug_log!("daemon: 无法启动 worker 准备线程: {err}");
        }
    }

    pub(super) fn take(&self) -> Option<SnipWorker> {
        self.rx.as_ref()?.try_recv().ok()
    }
}

/// 退避下一步：翻倍，封顶 [`RETRY_MAX`]。
fn next_retry_delay(current: Duration) -> Duration {
    (current * 2).min(RETRY_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_pool_never_hands_out_a_worker() {
        let pool = SnipWorkerPool::disabled();
        assert!(pool.take().is_none());
        pool.prepare_async();
        assert!(pool.take().is_none());
    }

    #[test]
    fn retry_delay_doubles_then_caps() {
        assert_eq!(next_retry_delay(RETRY_MIN), Duration::from_secs(1));
        assert_eq!(
            next_retry_delay(Duration::from_secs(2)),
            Duration::from_secs(4)
        );
        assert_eq!(next_retry_delay(Duration::from_secs(8)), RETRY_MAX);
        assert_eq!(next_retry_delay(RETRY_MAX), RETRY_MAX);
    }
}
