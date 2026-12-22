//! 剪贴板历史扩展：捕获、持久化、面板与命令行接口。
//!
//! 行为参考 cliphist 的事件驱动捕获、全局去重与条数上限，但全部用 Rust 实现，
//! 不依赖外部 `fzf` / `wl-paste` / GTK。当前交付重点是与 UOS 20 的 X11 桌面，
//! Ubuntu Wayland 通过 XWayland 镜像兼容。

use anyhow::{anyhow, Result};
use std::io::Write;

mod hash;
pub mod store;

#[cfg(target_os = "linux")]
mod capture;
#[cfg(target_os = "linux")]
mod panel;

pub use store::DEFAULT_MAX_ITEMS;

#[cfg(target_os = "linux")]
pub use capture::read_status as read_capture_status;
#[cfg(target_os = "linux")]
pub use capture::CaptureStatus;
#[cfg(target_os = "linux")]
pub use panel::{run_panel, shutdown_panel, toggle_panel};
#[cfg(not(target_os = "linux"))]
pub fn toggle_panel() -> Result<()> {
    anyhow::bail!("剪贴板历史面板目前仅支持 Linux")
}
#[cfg(not(target_os = "linux"))]
pub fn run_panel() -> Result<()> {
    anyhow::bail!("剪贴板历史面板目前仅支持 Linux")
}
#[cfg(not(target_os = "linux"))]
pub fn shutdown_panel() {}

/// 守护进程启动后台监听（仅 Linux）。
pub fn spawn_watcher() {
    #[cfg(target_os = "linux")]
    capture::spawn_watcher();
}

/// 守护进程干净退出时清理监听状态文件（下次启动会重新上报）。
pub fn remove_capture_status() {
    #[cfg(target_os = "linux")]
    capture::remove_status();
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
