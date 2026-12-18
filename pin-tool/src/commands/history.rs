//! `history clear` / `history prune`。

use anyhow::{anyhow, Result};

use crate::cli::HistoryAction;
use crate::config;
use crate::history;

pub(crate) fn run(action: HistoryAction) -> Result<()> {
    let cfg = config::load();
    let mut store = history::History::open(cfg.history_dir.clone());
    match action {
        HistoryAction::Clear => {
            let report = store.clear()?;
            if report.is_ok() {
                println!("history cleared: {}", cfg.history_dir.display());
            } else {
                // 隐私相关操作不能假报成功：被占用的底图仍然留在磁盘上，
                // 必须让用户看见，并让脚本能通过退出码判断（复核 CFG-4）。
                eprintln!(
                    "warning: history clear removed {} image(s), but {} file(s) could not be deleted",
                    report.removed, report.failed
                );
                if let Some(first) = &report.first_error {
                    eprintln!("  first error: {first}");
                }
                eprintln!("history dir: {}", cfg.history_dir.display());
                return Err(anyhow!(
                    "history clear incomplete: {} file(s) still on disk",
                    report.failed
                ));
            }
        }
        HistoryAction::Prune { max_mb } => {
            let report = store.prune_to(max_mb.saturating_mul(1024 * 1024))?;
            println!(
                "已裁剪 {} 条记录、删除 {} 个底图，历史目录：{}",
                report.removed,
                report.deleted,
                cfg.history_dir.display()
            );
            if !report.is_ok() {
                eprintln!(
                    "警告：{} 个底图删除失败，仍有 {} 字节占用磁盘",
                    report.failed, report.bytes_remaining
                );
                if let Some(first) = &report.first_error {
                    eprintln!("  首个错误：{first}");
                }
                if let Some(path) = report.retry_paths.first() {
                    eprintln!("  待重试文件示例：{}", path.display());
                }
                eprintln!("  关闭占用程序后重新执行 history prune 即可重试孤儿文件");
                return Err(anyhow!(
                    "history prune 未完成：仍有 {} 字节占用磁盘，{} 个文件删除失败",
                    report.bytes_remaining,
                    report.failed
                ));
            }
        }
    }
    Ok(())
}
