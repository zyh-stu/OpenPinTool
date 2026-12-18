//! `capture`（不开 UI 抓屏）与 `monitors`（打印显示器几何）。

use anyhow::{bail, Context, Result};
use std::path::PathBuf;

use crate::capture;
use crate::fsutil;

/// 当前平台实际支持的抓屏后端；错误信息按平台列出，不能把 Windows 上
/// 不存在的 portal/screencast 也列成“合法选项”（复核 CFG-12）。
#[cfg(target_os = "linux")]
const BACKENDS: &str = "auto, xcap, portal, screencast";
#[cfg(not(target_os = "linux"))]
const BACKENDS: &str = "auto, xcap";

pub(crate) fn run_to_file(out: PathBuf, backend: &str) -> Result<()> {
    let screen = match backend {
        "auto" => capture::capture_all()?,
        "xcap" => capture::capture_xcap()?,
        #[cfg(target_os = "linux")]
        "portal" => capture::capture_portal()?,
        #[cfg(target_os = "linux")]
        "screencast" => capture::capture_screencast()?,
        other => bail!("unknown backend {other} (use {BACKENDS})"),
    };
    fsutil::save_png(&screen.image, &out)?;
    println!(
        "{}\t{}x{}\torigin=({}, {})\tscale={}",
        out.display(),
        screen.image.width(),
        screen.image.height(),
        screen.x,
        screen.y,
        screen.scale
    );
    Ok(())
}

pub(crate) fn print_monitors() -> Result<()> {
    for monitor in xcap::Monitor::all().context("failed to enumerate monitors")? {
        // 逐项输出真实结果：显示器枚举在 Wayland / 虚拟屏 / HDR 驱动上经常
        // 部分失败，`unwrap_or_default()` 会打印 `0x0 scale=1` 的假几何，
        // 用户据此判断抓屏区域会完全错位（复核 CFG-13）。
        println!(
            "{}\tx={} y={} w={} h={}\tscale={}\tprimary={}",
            display_name(monitor.name()),
            display_coord(monitor.x()),
            display_coord(monitor.y()),
            display_size(monitor.width()),
            display_size(monitor.height()),
            display_scale(monitor.scale_factor()),
            display_primary(monitor.is_primary()),
        );
    }
    Ok(())
}

/// 把 xcap 的查询错误压成单行，嵌进 `unknown(err=...)`。
///
/// 一个显示器占一行：错误文本里若带换行/制表符会打乱表格，脚本也没法按行解析。
fn describe_error(err: xcap::XCapError) -> String {
    err.to_string().replace(['\n', '\r', '\t'], " ")
}

fn display_name(value: xcap::XCapResult<String>) -> String {
    match value {
        Ok(name) if !name.trim().is_empty() => name,
        // 空名字无法区分是哪块屏，直接说不知道，不要打印一个空列。
        Ok(_) => "unknown(name empty)".to_string(),
        Err(err) => format!("unknown(err={})", describe_error(err)),
    }
}

/// 坐标为 0 可能是真的（主屏在原点），所以只把查询失败标成未知。
fn display_coord(value: xcap::XCapResult<i32>) -> String {
    match value {
        Ok(value) => value.to_string(),
        Err(err) => format!("unknown(err={})", describe_error(err)),
    }
}

/// 宽/高为 0 不是合法几何：xcap 的部分后端会把失败折成 0，
/// 因此 `Ok(0)` 同样按未知输出，避免用 `0x0` 假装显示器正常。
fn display_size(value: xcap::XCapResult<u32>) -> String {
    match value {
        Ok(0) => "unknown(0)".to_string(),
        Ok(value) => value.to_string(),
        Err(err) => format!("unknown(err={})", describe_error(err)),
    }
}

fn display_scale(value: xcap::XCapResult<f32>) -> String {
    match value {
        // 缩放 0 或负数没有物理意义，同样不当作正常值输出。
        Ok(value) if value > 0.0 => value.to_string(),
        Ok(value) => format!("unknown({value})"),
        Err(err) => format!("unknown(err={})", describe_error(err)),
    }
}

fn display_primary(value: xcap::XCapResult<bool>) -> String {
    match value {
        Ok(value) => value.to_string(),
        Err(err) => format!("unknown(err={})", describe_error(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 查询失败与「0 宽高」都要显示成未知，不能伪造成正常几何；
    /// 同时确认错误文本被压成单行。
    #[test]
    fn monitor_fields_report_unknown_instead_of_fake_geometry() {
        let err = || xcap::XCapError::Error("boom\nnext".into());

        assert_eq!(display_size(Ok(0)), "unknown(0)");
        assert_eq!(display_size(Ok(1920)), "1920");
        assert_eq!(display_size(Err(err())), "unknown(err=boom next)");

        // 坐标 0 是合法的（主屏原点），不能被当成未知。
        assert_eq!(display_coord(Ok(0)), "0");
        assert_eq!(display_coord(Err(err())), "unknown(err=boom next)");

        assert_eq!(display_scale(Ok(1.5)), "1.5");
        assert_eq!(display_scale(Ok(0.0)), "unknown(0)");
        assert_eq!(display_name(Ok("HDMI-1".into())), "HDMI-1");
        assert_eq!(display_name(Ok(String::new())), "unknown(name empty)");
        assert_eq!(display_primary(Err(err())), "unknown(err=boom next)");
    }
}
