//! `paste` 子命令：关闭栈恢复 → 剪贴板图片 → 剪贴板文字 → 贴图。

use anyhow::{bail, Context, Result};
use std::path::PathBuf;

use super::pin::{resolve_pos, spawn_pin, spawn_pin_at, spawn_pin_raw};
use crate::clipboard;
use crate::config;
use crate::fsutil;
use crate::model;
use crate::pin;
use crate::pin::state;

const CLIPBOARD_OCCUPIED_RETRIES: usize = 8;
const CLIPBOARD_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

/// 启动贴图进程，失败时回收刚写的临时图。
///
/// 临时图只有在贴图进程启动成功后才可能被注册表/关闭栈引用；spawn 失败时
/// 没有别的清理者，只能等 3 天 TTL，和 `snip` 的 PIN-10 处理保持一致。
fn spawn_pin_with_cleanup(path: &std::path::Path, pos: Option<Vec<i32>>) -> Result<()> {
    let result = spawn_pin(path, pos);
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Windows 的 OpenClipboard 等操作可能短暂失败；占用只做有限重试，
/// 最终仍失败就上报，不能把占用误判成“没有图片”再贴成文字。
fn get_clipboard_image_with_retry(
    mut read: impl FnMut() -> std::result::Result<image::RgbaImage, clipboard::Error>,
) -> std::result::Result<image::RgbaImage, clipboard::Error> {
    for attempt in 0..CLIPBOARD_OCCUPIED_RETRIES {
        match read() {
            Err(clipboard::Error::ClipboardOccupied)
                if attempt + 1 < CLIPBOARD_OCCUPIED_RETRIES =>
            {
                std::thread::sleep(CLIPBOARD_RETRY_DELAY);
            }
            result => return result,
        }
    }
    unreachable!("重试次数必须为正")
}

pub(crate) fn run(
    pos: Option<Vec<i32>>,
    file: Option<PathBuf>,
    plain: Option<String>,
) -> Result<()> {
    let started = std::time::Instant::now();
    // 贴图触发来源取证：restore / 剪贴板图片 / 剪贴板文字。
    crate::debug_log!(
        "paste: start pos={pos:?} file={:?} plain={}",
        file,
        plain.is_some()
    );
    if let Some(text) = plain {
        let img = model::text_to_image(&text);
        let path = fsutil::save_temp_raw(&img)?;
        let result = spawn_pin_with_cleanup(&path, pos);
        crate::debug_log!(
            "timing: paste total(plain)={}ms",
            started.elapsed().as_millis()
        );
        return result;
    }
    if let Some(path) = file {
        // 用户显式指定的文件不属于本程序，销毁时不能删除。
        let result = spawn_pin_at(&path, resolve_pos(pos), false);
        crate::debug_log!(
            "timing: paste total(file)={}ms",
            started.elapsed().as_millis()
        );
        return result;
    }

    state::cleanup_dead();
    crate::debug_log!("timing: paste cleanup={}ms", started.elapsed().as_millis());
    let max_closed = config::load().max_closed_images;
    if max_closed > 0 {
        if let Some(closed) = state::take_closed() {
            // 关闭栈恢复：文件与 hole_mask 原样复用。
            crate::debug_log!(
                "paste: restore closed file={} hole_mask={} pos=({:.0},{:.0})",
                closed.spec.file.display(),
                closed.spec.hole_mask,
                closed.spec.x,
                closed.spec.y
            );
            let result = match pos {
                Some(p) => {
                    let scale_started = std::time::Instant::now();
                    let ui_scale = crate::capture::display_scale();
                    crate::debug_log!(
                        "timing: display_scale={}ms",
                        scale_started.elapsed().as_millis()
                    );
                    spawn_pin_raw(pin::spec::PinSpec {
                        x: p[0] as f32 / ui_scale - pin::pin_pad(),
                        y: p[1] as f32 / ui_scale - pin::pin_pad(),
                        ui_scale,
                        // 保留关闭时的缩放比例，只覆盖位置。
                        ..closed.spec.clone()
                    })
                }
                // 关闭栈恢复时必须复用原来的窗口参数，否则分数缩放下位置/尺寸会偏。
                None => spawn_pin_raw(closed.spec.clone()),
            };
            if result.is_err() {
                // 启动失败时把记录放回关闭栈，避免一次失败就丢掉可恢复的贴图。
                let _ = state::push_closed(closed, max_closed);
            }
            crate::debug_log!(
                "timing: paste total(restore)={}ms",
                started.elapsed().as_millis()
            );
            return result;
        }
    } else {
        // 0 = 关闭即销毁。旧配置/旧版本可能已经在关闭栈里留下记录，靠
        // `cleanup_dead` 的 keep 集合只会让它们多活 3 天 TTL，所以这里主动清空
        // （只删 ephemeral 临时图，用户文件不动）——否则旧图永远占着磁盘。
        state::clear_closed();
    }

    let clipboard_started = std::time::Instant::now();
    match get_clipboard_image_with_retry(clipboard::get_image) {
        Ok(img) => {
            crate::debug_log!(
                "timing: paste clipboard={}ms",
                clipboard_started.elapsed().as_millis()
            );
            crate::debug_log!("paste: clipboard image {}x{}", img.width(), img.height());
            let raw_started = std::time::Instant::now();
            let path = fsutil::save_temp_raw(&img)?;
            crate::debug_log!("timing: paste raw={}ms", raw_started.elapsed().as_millis());
            let result = spawn_pin_with_cleanup(&path, pos);
            crate::debug_log!("timing: paste total={}ms", started.elapsed().as_millis());
            result
        }
        Err(clipboard::Error::ClipboardOccupied) => {
            bail!("剪贴板被占用，请稍后重试")
        }
        Err(clipboard::Error::ContentNotAvailable) => {
            crate::debug_log!(
                "timing: paste clipboard-image={}ms",
                clipboard_started.elapsed().as_millis()
            );
            // 剪贴板是文本时也贴图：把文字渲染成图片，
            // 而不是静默失败或只提示“没有图片”。
            let text_started = std::time::Instant::now();
            let text = clipboard::get_text().context("剪贴板里没有图片或文字")?;
            crate::debug_log!(
                "timing: paste clipboard-text={}ms",
                text_started.elapsed().as_millis()
            );
            let img = model::text_to_image(&text);
            crate::debug_log!(
                "paste: clipboard text {} chars -> {}x{}",
                text.chars().count(),
                img.width(),
                img.height()
            );
            let raw_started = std::time::Instant::now();
            let path = fsutil::save_temp_raw(&img)?;
            crate::debug_log!(
                "timing: paste raw(text)={}ms",
                raw_started.elapsed().as_millis()
            );
            let result = spawn_pin_with_cleanup(&path, pos);
            crate::debug_log!(
                "timing: paste total(text)={}ms",
                started.elapsed().as_millis()
            );
            result
        }
        Err(err) => Err(err).context("无法读取剪贴板图片"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn occupied_clipboard_is_retried_before_returning_the_image() {
        let calls = Cell::new(0);
        let image = get_clipboard_image_with_retry(|| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                Err(clipboard::Error::ClipboardOccupied)
            } else {
                Ok(image::RgbaImage::new(2, 3))
            }
        })
        .unwrap();

        assert_eq!(calls.get(), 2);
        assert_eq!(image.dimensions(), (2, 3));
    }

    #[test]
    fn non_occupancy_errors_are_not_retried_or_reclassified() {
        let calls = Cell::new(0);
        let result = get_clipboard_image_with_retry(|| {
            calls.set(calls.get() + 1);
            Err(clipboard::Error::Other(anyhow::anyhow!("转换失败")))
        });

        assert_eq!(calls.get(), 1, "转换失败不是占用，不能盲目重试");
        assert!(matches!(result, Err(clipboard::Error::Other(_))));
    }

    #[test]
    fn missing_image_content_remains_available_for_text_fallback() {
        let result = get_clipboard_image_with_retry(|| Err(clipboard::Error::ContentNotAvailable));
        assert!(matches!(result, Err(clipboard::Error::ContentNotAvailable)));
    }
}
