//! 剪贴板历史捕获状态文件：跨平台共享，供首选项展示监听状态。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const STATUS_FILE: &str = "clipboard-history.json";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CaptureStatus {
    /// `watching` / `unavailable` / `starting`。
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub error: Option<String>,
    /// Unix 秒；首选项据此显示最近上报时间。
    #[serde(default)]
    pub updated: u64,
    /// 最近一次成功入库的 Unix 秒，便于判断是否真的在捕获。
    #[serde(default)]
    pub last_capture: Option<u64>,
}

fn status_path() -> PathBuf {
    crate::config::runtime_dir().join(STATUS_FILE)
}

pub fn write_status(status: &CaptureStatus) {
    let path = status_path();
    match serde_json::to_string_pretty(status) {
        Ok(text) => {
            if let Err(err) = crate::fsutil::write_atomic(&path, text.as_bytes()) {
                crate::debug_log!("clipboard-history: 写状态文件失败 {err:#}");
            }
        }
        Err(err) => crate::debug_log!("clipboard-history: 序列化状态失败 {err:#}"),
    }
}

pub fn read_status() -> Option<CaptureStatus> {
    let text = std::fs::read_to_string(status_path()).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn remove_status() {
    let _ = std::fs::remove_file(status_path());
}

pub(super) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

pub(super) fn publish(state: &str, error: Option<String>, last_capture: Option<u64>) {
    write_status(&CaptureStatus {
        state: state.into(),
        error,
        updated: now_secs(),
        last_capture,
    });
}
