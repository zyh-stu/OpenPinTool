//! Linux 剪贴板历史后台捕获：XFixes 事件驱动 + X11/XWayland 读取。
//!
//! 为什么用事件而不是轮询：GNOME/Mutter 上没有可监听的 data-control 协议，
//! 每秒轮询 `wl-paste`/剪贴板会周期性打断输入法（实测）。XFixes 监听 X11
//! `CLIPBOARD` 拥有者变化在 UOS/X11 原生可用，在 Ubuntu Wayland 下由 XWayland
//! 镜像生效；空闲时用 poll 等待 X 连接可读，不读取剪贴板内容，也不占 CPU。
//!
//! 捕获失败只影响历史增长，绝不能让守护进程退出；状态写到运行时目录供首选项展示。
//! 监听线程只在 `clipboard_history_enabled` 为真时由模块开关启动，停用时退出连接。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use super::sleep_unless_stopped;
use super::status::{now_secs, publish, read_status};
use super::store::{self, format_size, AddOutcome, Captured, MAX_ITEM_BYTES};

/// 监听线程入口：线程里的 panic 绝不能影响守护进程或截图/贴图，兜住并记录为不可用。
pub(super) fn run(stop: Arc<AtomicBool>) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| watch_loop(&stop)));
    if result.is_err() {
        publish(
            "unavailable",
            Some("剪贴板历史监听线程异常退出".into()),
            None,
        );
    }
}

fn watch_loop(stop: &AtomicBool) {
    let mut backoff = Duration::from_secs(2);
    let mut last_capture: Option<u64> = read_status().and_then(|s| s.last_capture);
    while !stop.load(Ordering::SeqCst) {
        match watch_session(&mut last_capture, stop) {
            Ok(()) => {
                backoff = Duration::from_secs(2);
            }
            Err(err) => {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let message = format!("{err:#}");
                crate::debug_log!("clipboard-history: 监听不可用：{message}");
                publish("unavailable", Some(message), last_capture);
                if !sleep_unless_stopped(stop, backoff) {
                    break;
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    }
}

/// 等待下一个 X11 事件，同时用短超时 poll 检查停止标记；
/// 这样关闭开关后能及时断开监听连接，不必等到下一次剪贴板变化。
fn next_event(
    conn: &x11rb::rust_connection::RustConnection,
    stop: &AtomicBool,
) -> anyhow::Result<Option<x11rb::protocol::Event>> {
    use std::os::fd::AsRawFd;
    use x11rb::connection::Connection;

    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(None);
        }
        if let Some(event) = conn.poll_for_event()? {
            return Ok(Some(event));
        }
        let fd = conn.stream().as_raw_fd();
        let mut poll_fd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // 200ms 只是取消检查粒度，不读剪贴板；事件到达时 poll 立刻返回。
        let ready = unsafe { libc::poll(&mut poll_fd, 1, 200) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(anyhow::anyhow!("等待 X11 事件失败：{err}"));
        }
    }
}

fn watch_session(last_capture: &mut Option<u64>, stop: &AtomicBool) -> anyhow::Result<()> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xfixes::{self, ConnectionExt as _};

    if stop.load(Ordering::SeqCst) {
        return Ok(());
    }
    if std::env::var_os("DISPLAY").is_none() {
        anyhow::bail!("没有 DISPLAY（需要 X11 或 XWayland 才能监听剪贴板）");
    }
    let (conn, screen_num) = x11rb::connect(None)
        .map_err(|err| anyhow::anyhow!("无法连接 X11（DISPLAY 不可用？）：{err}"))?;
    let xfixes_version = xfixes::query_version(&conn, 1, 0)
        .map_err(|err| anyhow::anyhow!("X 服务器不支持 XFixes：{err}"))?
        .reply()
        .map_err(|err| anyhow::anyhow!("X 服务器不支持 XFixes：{err}"))?;
    if xfixes_version.major_version < 1 {
        anyhow::bail!(
            "X 服务器 XFixes 版本过低（{}.{}），不支持 selection 通知",
            xfixes_version.major_version,
            xfixes_version.minor_version
        );
    }
    let root = conn.setup().roots[screen_num].root;
    let clipboard = intern_atom(&conn, b"CLIPBOARD")?;
    conn.xfixes_select_selection_input(
        root,
        clipboard,
        xfixes::SelectionEventMask::SET_SELECTION_OWNER
            | xfixes::SelectionEventMask::SELECTION_WINDOW_DESTROY
            | xfixes::SelectionEventMask::SELECTION_CLIENT_CLOSE,
    )?
    .check()
    .map_err(|err| anyhow::anyhow!("无法监听 X11 CLIPBOARD 变化：{err}"))?;
    conn.flush()?;
    if stop.load(Ordering::SeqCst) {
        return Ok(());
    }
    publish("watching", None, *last_capture);

    loop {
        let Some(event) = next_event(&conn, stop)? else {
            return Ok(());
        };
        if let x11rb::protocol::Event::XfixesSelectionNotify(selection) = event {
            if selection.selection != clipboard
                || selection.owner == x11rb::NONE
                || selection.subtype != xfixes::SelectionEvent::SET_SELECTION_OWNER
            {
                continue;
            }
            // 等拥有者把内容放稳（部分应用先占 selection 再写数据）。
            if !sleep_unless_stopped(stop, Duration::from_millis(120)) {
                return Ok(());
            }
            match capture_once() {
                Ok(true) => {
                    *last_capture = Some(now_secs());
                    if !stop.load(Ordering::SeqCst) {
                        publish("watching", None, *last_capture);
                    }
                }
                Ok(false) => {}
                Err(err) => {
                    crate::debug_log!("clipboard-history: 本次捕获失败：{err:#}");
                }
            }
        }
    }
}

fn intern_atom<C: x11rb::connection::Connection>(conn: &C, name: &[u8]) -> anyhow::Result<u32> {
    use x11rb::protocol::xproto::ConnectionExt as _;
    Ok(conn.intern_atom(false, name)?.reply()?.atom)
}

/// 检查剪贴板是否带有标准敏感标记（`x-kde-passwordManagerHint`）。
///
/// 只做尽力而为：未标记的应用（普通网页、记事本等）无法可靠识别，隐私保护
/// 仍依赖首选项「启用」开关和用户及时清空。
fn sensitive_hint_present() -> bool {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, EventMask, WindowClass};
    (|| -> anyhow::Result<bool> {
        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let window = conn.generate_id()?;
        conn.create_window(
            screen.root_depth,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )?
        .check()?;
        let clipboard = intern_atom(&conn, b"CLIPBOARD")?;
        let targets = intern_atom(&conn, b"TARGETS")?;
        let hint = intern_atom(&conn, b"x-kde-passwordManagerHint")?;
        let property = intern_atom(&conn, b"PIN_TOOL_TARGETS")?;
        conn.convert_selection(window, clipboard, targets, property, x11rb::CURRENT_TIME)?
            .check()?;
        conn.flush()?;

        let deadline = std::time::Instant::now() + Duration::from_millis(200);
        while std::time::Instant::now() < deadline {
            match conn.poll_for_event()? {
                Some(x11rb::protocol::Event::SelectionNotify(event))
                    if event.requestor == window && event.selection == clipboard =>
                {
                    if event.property == x11rb::NONE {
                        return Ok(false);
                    }
                    let reply = conn
                        .get_property(
                            true,
                            window,
                            property,
                            x11rb::protocol::xproto::AtomEnum::ANY,
                            0,
                            1024,
                        )?
                        .reply()?;
                    let Some(values) = reply.value32() else {
                        return Ok(false);
                    };
                    for atom in values {
                        if atom == hint {
                            return Ok(true);
                        }
                    }
                    return Ok(false);
                }
                Some(_) => {}
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        Ok(false)
    })()
    .unwrap_or(false)
}

fn encode_png(img: &image::RgbaImage) -> anyhow::Result<Vec<u8>> {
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

/// 只把「去空白后一行、且整段就是一个 http(s)/ftp URL」的文本视为纯链接。
pub fn is_pure_url(text: &str) -> bool {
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

/// 捕获当前系统剪贴板一次；返回是否写入了历史。
fn capture_once() -> anyhow::Result<bool> {
    let config = crate::config::load();
    if !config.clipboard_history_enabled {
        return Ok(false);
    }
    if sensitive_hint_present() {
        crate::debug_log!("clipboard-history: 跳过带敏感标记的剪贴板内容");
        return Ok(false);
    }

    // 混合格式优先级：位图图片 > 纯文本（与 paste 先图片后文字一致）。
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
                    let captured = Captured::text_owned(text);
                    return record_capture(
                        captured,
                        &config.clipboard_history_dir,
                        config.clipboard_max_items,
                    );
                }
            }
            return Ok(false);
        }
        Err(crate::clipboard::Error::ContentNotAvailable) => {}
        Err(crate::clipboard::Error::ClipboardOccupied) => {
            anyhow::bail!("剪贴板正被其他程序占用");
        }
        Err(crate::clipboard::Error::Other(err)) => {
            // UOS/X11 上部分应用复制文本/富文本时，arboard 读取图片通道可能返回
            // “incorrect type received from clipboard” 而不是 ContentNotAvailable；
            // 此时继续尝试纯文本，否则整条复制会被误跳过（历史不增长）。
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
    let captured = Captured::text_owned(text);
    record_capture(
        captured,
        &config.clipboard_history_dir,
        config.clipboard_max_items,
    )
}

fn record_capture(captured: Captured, root: &Path, max_items: usize) -> anyhow::Result<bool> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_url_requires_a_single_bare_link() {
        assert!(is_pure_url("https://example.com/a?b=1"));
        assert!(is_pure_url("  http://example.com  \n"));
        assert!(is_pure_url("ftp://example.com/file"));
        assert!(!is_pure_url("看这个 https://example.com"));
        assert!(!is_pure_url("https://example.com\n第二行"));
        assert!(!is_pure_url("hello"));
        assert!(!is_pure_url("http://"));
        assert!(!is_pure_url(""));
    }
}
