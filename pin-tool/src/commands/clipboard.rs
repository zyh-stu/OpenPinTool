//! `clipboard` 子命令：剪贴板历史的调试/脚本接口。

use anyhow::Result;

use crate::cli::ClipboardAction;

pub(crate) fn run(action: ClipboardAction) -> Result<()> {
    match action {
        ClipboardAction::List => crate::clipboard_history::cli_list(),
        ClipboardAction::Decode { id } => crate::clipboard_history::cli_decode(id),
        ClipboardAction::Delete { ids } => crate::clipboard_history::cli_delete(&ids),
        ClipboardAction::Clear => crate::clipboard_history::cli_clear(),
    }
}
