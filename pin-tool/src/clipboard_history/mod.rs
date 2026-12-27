//! 剪贴板历史扩展：捕获、持久化、面板与命令行接口。
//!
//! 行为参考 cliphist 的事件驱动捕获、全局去重与条数上限，但全部用 Rust 实现，
//! 不依赖外部 `fzf` / `wl-paste` / GTK。当前交付重点是与 UOS 20 的 X11 桌面，
//! Ubuntu Wayland 通过 XWayland 镜像兼容。

use anyhow::{anyhow, Result};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod hash;
pub mod store;

#[cfg(target_os = "linux")]
mod capture;
#[cfg(windows)]
#[path = "capture_windows.rs"]
mod capture_windows;
mod panel;
mod status;

pub use store::DEFAULT_MAX_ITEMS;

pub use status::read_status as read_capture_status;
pub use status::CaptureStatus;
pub use panel::{run_panel, shutdown_panel, toggle_panel};

/// 当前正在运行的监听线程句柄；`None` 表示功能关闭或线程尚未启动。
struct Watcher {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Watcher {
    fn is_running(&self) -> bool {
        self.join.as_ref().is_some_and(|join| !join.is_finished())
    }

    /// 请求退出并等待线程收尾：状态文件由调用方统一清理，避免线程退出时
    /// 又把“已关闭”的状态覆盖回“监听中”。
    fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

static WATCHER: Mutex<Option<Watcher>> = Mutex::new(None);

fn watcher_slot() -> std::sync::MutexGuard<'static, Option<Watcher>> {
    // 互斥锁只保护句柄，持有者 panic 也不应让后续开关永久失效。
    WATCHER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn spawn_watcher_thread(stop: Arc<AtomicBool>) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("pin-tool-clipwatch".into())
        .spawn(move || {
            #[cfg(target_os = "linux")]
            capture::run(stop);
            #[cfg(windows)]
            capture_windows::run(stop);
            #[cfg(not(any(target_os = "linux", windows)))]
            {
                let _ = stop;
            }
        })
        .map_err(|err| crate::debug_log!("clipboard-history: 无法启动监听线程：{err:#}"))
        .ok()
}

/// 按配置开关同步剪贴板历史监听：开启时启动监听线程，关闭时停止线程并清理状态文件。
///
/// 幂等；守护进程启动与配置轮询发现 `clipboard_history_enabled` 变化时都走这里。
/// 关闭只停止监听和新增记录，已有历史保留，面板/CLI 仍可查看或清空。
pub fn sync_enabled(enabled: bool) {
    let mut guard = watcher_slot();
    if !enabled {
        if let Some(old) = guard.take() {
            old.stop_and_join();
        }
        status::remove_status();
        return;
    }
    if guard.as_ref().is_some_and(Watcher::is_running) {
        return;
    }
    if let Some(old) = guard.take() {
        old.stop_and_join();
    }
    let stop = Arc::new(AtomicBool::new(false));
    match spawn_watcher_thread(stop.clone()) {
        Some(join) => {
            *guard = Some(Watcher {
                stop,
                join: Some(join),
            });
        }
        None => status::publish(
            "unavailable",
            Some("无法启动剪贴板历史监听线程".into()),
            None,
        ),
    }
}

/// 守护进程干净退出：停止监听并删除状态文件；下次启动按保存的配置重新决定。
pub fn shutdown_watcher() {
    sync_enabled(false);
}

/// 分段等待，收到关闭请求时尽快返回，避免停用或退出被退避/重试拖住。
/// 返回 `false` 表示等待期间收到停止请求。
fn sleep_unless_stopped(stop: &AtomicBool, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(100)));
    }
}

pub fn cli_list() -> Result<()> {
    let entries = store::load_entries()?;
    for entry in entries {
        println!("{}\t{}", entry.id, entry.cli_preview());
    }
    Ok(())
}

pub fn cli_decode(id: u64) -> Result<()> {
    let entries = store::load_entries()?;
    let entry = entries
        .into_iter()
        .find(|entry| entry.id == id)
        .ok_or_else(|| anyhow!("剪贴板历史里没有 id={id} 的条目"))?;
    let bytes = store::read_entry_bytes(&entry)?;
    std::io::stdout().write_all(&bytes)?;
    Ok(())
}

pub fn cli_delete(ids: &[u64]) -> Result<()> {
    let mut removed = 0usize;
    for &id in ids {
        if store::delete_entry(id)? {
            removed += 1;
        }
    }
    println!("已删除 {removed} 条剪贴板历史");
    Ok(())
}

pub fn cli_clear() -> Result<()> {
    let removed = store::clear()?;
    println!(
        "已清空 {removed} 条剪贴板历史（{}）",
        store::default_root().display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_preview_collapses_whitespace_and_truncates() {
        let preview = store::text_preview("  hello\n\tworld  ");
        assert_eq!(preview, "hello world");
        let long = "字".repeat(300);
        let preview = store::text_preview(&long);
        assert!(
            preview.chars().count() <= 161,
            "{}",
            preview.chars().count()
        );
    }
}
