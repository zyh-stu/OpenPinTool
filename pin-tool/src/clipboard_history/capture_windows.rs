//! Windows 剪贴板历史捕获：AddClipboardFormatListener 事件驱动。
//!
//! 在独立线程创建隐藏消息窗接收 `WM_CLIPBOARDUPDATE`，触发后用 arboard 读取
//! 剪贴板（与 Linux 共用同一套存储/去重逻辑）。线程异常只写状态文件，不影响
//! 守护进程、截图或贴图主流程。

use anyhow::{bail, Result};
use std::path::Path;
use std::time::Duration;

use super::status::{now_secs, publish, read_status};
use super::store::{self, format_size, AddOutcome, Captured, MAX_ITEM_BYTES};

const WM_CLIPBOARDUPDATE: u32 = 0x031D;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 守护进程启动时调用一次；线程随守护进程退出。
pub fn spawn_watcher() {
    let _ = std::thread::Builder::new()
        .name("pin-tool-clipwatch".into())
        .spawn(|| {
            let result = std::panic::catch_unwind(watch_loop);
            if result.is_err() {
                publish(
                    "unavailable",
                    Some("剪贴板历史监听线程异常退出".into()),
                    None,
                );
            }
        });
}

fn watch_loop() {
    let mut last_capture: Option<u64> = read_status().and_then(|s| s.last_capture);
    loop {
        match watch_session(&mut last_capture) {
            Ok(()) => {}
            Err(err) => {
                let message = format!("{err:#}");
                crate::debug_log!("clipboard-history: Windows 监听不可用：{message}");
                publish("unavailable", Some(message), last_capture);
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn watch_session(last_capture: &mut Option<u64>) -> Result<()> {
    use windows_sys::Win32::Foundation::{GetLastError, HWND};
    use windows_sys::Win32::System::DataExchange::{
        AddClipboardFormatListener, RemoveClipboardFormatListener,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassExW,
        TranslateMessage, HWND_MESSAGE, MSG, WNDCLASSEXW,
    };

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: windows_sys::Win32::Foundation::WPARAM,
        lparam: windows_sys::Win32::Foundation::LPARAM,
    ) -> windows_sys::Win32::Foundation::LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    let class_name = wide("PinToolClipboardWatcher");
    let window_name = wide("PinToolClipboardWatcher");
    let (hwnd, hinstance) = unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            bail!("无法创建剪贴板监听窗口（Win32 错误 {}）", GetLastError());
        }
        (hwnd, hinstance)
    };
    let _ = hinstance;
    if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
        let code = unsafe { GetLastError() };
        bail!("AddClipboardFormatListener 失败（Win32 错误 {code}）");
    }
    publish("watching", None, *last_capture);

    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if ret == 0 {
            unsafe {
                RemoveClipboardFormatListener(hwnd);
            }
            return Ok(());
        }
        if ret < 0 {
            let code = unsafe { GetLastError() };
            unsafe {
                RemoveClipboardFormatListener(hwnd);
            }
            bail!("GetMessageW 失败（Win32 错误 {code}）");
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if msg.message == WM_CLIPBOARDUPDATE {
            // 部分应用先占用剪贴板再写数据，稍等稳定；与 Linux 路径一致。
            std::thread::sleep(Duration::from_millis(120));
            match capture_once() {
                Ok(true) => {
                    *last_capture = Some(now_secs());
                    publish("watching", None, *last_capture);
                }
                Ok(false) => {}
                Err(err) => {
                    crate::debug_log!("clipboard-history: 本次捕获失败：{err:#}");
                }
            }
        }
    }
}

/// Windows 标准敏感剪贴板格式：密码管理器/系统组件可设置此格式要求忽略。
fn sensitive_format_present() -> bool {
    use windows_sys::Win32::System::DataExchange::{
        IsClipboardFormatAvailable, RegisterClipboardFormatW,
    };
    let name = wide("ExcludeClipboardContentFromMonitorProcessing");
    let format = unsafe { RegisterClipboardFormatW(name.as_ptr()) };
    format != 0 && unsafe { IsClipboardFormatAvailable(format) } != 0
}

fn encode_png(img: &image::RgbaImage) -> Result<Vec<u8>> {
    use image::ImageEncoder as _;
    let mut bytes = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut bytes);
    encoder.write_image(
        img.as_raw(),
        img.width(),
        img.height(),
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(bytes)
}

fn is_pure_url(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 8192 {
        return false;
    }
    if trimmed.contains(['\n', '\r', '\t']) || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    ["http://", "https://", "ftp://"]
        .into_iter()
        .any(|prefix| lower.starts_with(prefix) && lower.len() > prefix.len() + 2)
}

fn record_capture(captured: Captured, root: &Path, max_items: usize) -> Result<bool> {
    match store::add_capture_at(root, captured, max_items)? {
        AddOutcome::Added(entry) => {
            crate::debug_log!(
                "clipboard-history: 已记录 id={} kind={:?} size={}",
                entry.id,
                entry.kind,
                format_size(entry.size)
            );
            Ok(true)
        }
        AddOutcome::Skipped(reason) => {
            crate::debug_log!("clipboard-history: 跳过本次内容：{reason}");
            Ok(false)
        }
    }
}

fn capture_once() -> Result<bool> {
    let config = crate::config::load();
    if !config.clipboard_history_enabled {
        return Ok(false);
    }
    if sensitive_format_present() {
        crate::debug_log!("clipboard-history: 跳过带敏感标记的剪贴板内容");
        return Ok(false);
    }

    match crate::clipboard::get_image() {
        Ok(img) => {
            let png = encode_png(&img)?;
            if png.len() as u64 <= MAX_ITEM_BYTES {
                let captured = Captured::image_png(png, img.width(), img.height());
                return record_capture(
                    captured,
                    &config.clipboard_history_dir,
                    config.clipboard_max_items,
                );
            }
            crate::debug_log!(
                "clipboard-history: 图片 {} 超过单条上限，尝试只记录纯链接",
                format_size(png.len() as u64)
            );
            if let Ok(text) = crate::clipboard::get_text() {
                if is_pure_url(&text) {
                    return record_capture(
                        Captured::text_owned(text),
                        &config.clipboard_history_dir,
                        config.clipboard_max_items,
                    );
                }
            }
            return Ok(false);
        }
        Err(crate::clipboard::Error::ContentNotAvailable) => {}
        Err(crate::clipboard::Error::ClipboardOccupied) => bail!("剪贴板正被其他程序占用"),
        Err(crate::clipboard::Error::Other(err)) => {
            crate::debug_log!("clipboard-history: 图片通道不可用，尝试读取纯文本：{err:#}");
        }
    }

    let text = match crate::clipboard::get_text() {
        Ok(text) => text,
        Err(err) => {
            crate::debug_log!("clipboard-history: 剪贴板没有可记录文本：{err:#}");
            return Ok(false);
        }
    };
    if text.is_empty() {
        return Ok(false);
    }
    record_capture(
        Captured::text_owned(text),
        &config.clipboard_history_dir,
        config.clipboard_max_items,
    )
}
