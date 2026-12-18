use anyhow::{Context, Result};
use image::RgbaImage;

/// Linux 上持有剪贴板的内部子命令名。
///
/// X11/Wayland 的剪贴板内容由“拥有者进程”按需应答，进程退出内容就会消失；
/// 而 Windows/macOS 由系统持久保存。短命的 snip 进程和每次临时创建
/// `arboard::Clipboard` 的调用方都必须把内容交给一个长命子进程代持。
#[cfg(target_os = "linux")]
const OWNER_IMAGE_COMMAND: &str = "__clipboard-image";
#[cfg(target_os = "linux")]
const OWNER_TEXT_COMMAND: &str = "__clipboard-text";

#[cfg(target_os = "linux")]
const IMAGE_HEADER_MAGIC: &[u8; 8] = b"PTCLIP01";
#[cfg(target_os = "linux")]
const MAX_OWNER_IMAGE_BYTES: usize = 512 * 1024 * 1024;

/// 剪贴板读取错误的分类。
///
/// 调用方只能对「请求的格式确实不存在」回退到其它格式；占用、转换失败和
/// 平台访问错误都说明这次读取不可信，静默改贴文字会得到错误内容。
#[derive(Debug)]
pub enum Error {
    ContentNotAvailable,
    ClipboardOccupied,
    Other(anyhow::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ContentNotAvailable => f.write_str("剪贴板中没有可用图片"),
            Self::ClipboardOccupied => f.write_str("剪贴板正被其他程序占用"),
            Self::Other(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Other(err) => Some(err.as_ref()),
            _ => None,
        }
    }
}

/// 保留 arboard 的错误类别；非占用错误统一包装成可报告的 anyhow 链。
fn classify_arboard_error(err: arboard::Error) -> Error {
    match err {
        arboard::Error::ContentNotAvailable => Error::ContentNotAvailable,
        arboard::Error::ClipboardOccupied => Error::ClipboardOccupied,
        other => Error::Other(anyhow::Error::new(other)),
    }
}

pub fn set_image(img: &RgbaImage) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        set_image_via_owner(img)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut clipboard = arboard::Clipboard::new().context("failed to open the clipboard")?;
        let (width, height) = (img.width() as usize, img.height() as usize);
        clipboard
            .set_image(arboard::ImageData {
                width,
                height,
                bytes: std::borrow::Cow::Borrowed(img.as_raw()),
            })
            .context("failed to copy the image to the clipboard")?;
        Ok(())
    }
}

pub fn set_text(text: &str) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        set_text_via_owner(text)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut clipboard = arboard::Clipboard::new().context("failed to open the clipboard")?;
        clipboard
            .set_text(text.to_owned())
            .context("failed to copy text to the clipboard")?;
        Ok(())
    }
}

/// 图片数据长度按 checked 运算换算，损坏/恶意头不能触发溢出或巨额分配。
#[cfg(target_os = "linux")]
fn image_payload_len(width: u32, height: u32) -> Option<usize> {
    let pixels = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    let bytes = pixels.checked_mul(4)?;
    (bytes > 0 && bytes <= MAX_OWNER_IMAGE_BYTES).then_some(bytes)
}

/// 启动长命子进程代持图片剪贴板，并等待它确认已经成功取得所有权。
///
/// 子进程先做一次非阻塞写入以尽早把打开剪贴板/编码失败回报给调用方，随后
/// 再以 `wait()` 阻塞服务请求，直到剪贴板被其它程序覆盖才退出。这样 snip
/// 自己退出后内容仍然可被 Wayland/X11 客户端读取，也不会每次复制都留下泄漏进程。
#[cfg(target_os = "linux")]
fn set_image_via_owner(img: &RgbaImage) -> Result<()> {
    let mut payload = Vec::with_capacity(16 + img.as_raw().len());
    payload.extend_from_slice(IMAGE_HEADER_MAGIC);
    payload.extend_from_slice(&img.width().to_le_bytes());
    payload.extend_from_slice(&img.height().to_le_bytes());
    payload.extend_from_slice(img.as_raw());
    spawn_clipboard_owner(OWNER_IMAGE_COMMAND, &payload)
}

#[cfg(target_os = "linux")]
fn set_text_via_owner(text: &str) -> Result<()> {
    spawn_clipboard_owner(OWNER_TEXT_COMMAND, text.as_bytes())
}

#[cfg(target_os = "linux")]
fn spawn_clipboard_owner(command: &str, payload: &[u8]) -> Result<()> {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe().context("无法定位 pin-tool 可执行文件")?;
    let mut child = Command::new(exe)
        .arg(command)
        // 子进程不是一次用户发起的启动：不要让它往 debug.log 追加伪启动记录。
        .env_remove("PIN_TOOL_DEBUG")
        .env_remove("PIN_TOOL_SCROLL_DUMP")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("无法启动剪贴板持有进程")?;

    let write_result = (|| -> Result<()> {
        let mut stdin = child.stdin.take().context("剪贴板持有进程 stdin 不可用")?;
        stdin.write_all(payload).context("写入剪贴板数据失败")?;
        Ok(())
    })();
    // 无论写入是否报错都要关闭 stdin，让子进程能读到 EOF 或立刻返回错误。
    if let Err(err) = write_result {
        let _ = child.kill();
        let _ = child.wait();
        return Err(err);
    }

    let mut stdout = child
        .stdout
        .take()
        .context("剪贴板持有进程 stdout 不可用")?;
    let mut status = [0u8; 1];
    if let Err(err) = stdout.read_exact(&mut status) {
        let _ = child.wait();
        anyhow::bail!("剪贴板持有进程未返回结果：{err}");
    }
    if status[0] == 0 {
        crate::debug_log!("clipboard: owner pid={} command={command}", child.id());
        // 子进程会一直持有剪贴板直到被新内容替换；贴图/首选项等长命进程里
        // 由一个轻量线程负责回收，避免每次复制后留下僵尸进程。
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        return Ok(());
    }

    let mut message = String::new();
    let _ = stdout.read_to_string(&mut message);
    let _ = child.wait();
    let message = message.trim();
    if message.is_empty() {
        anyhow::bail!("剪贴板持有进程失败（未返回错误信息）");
    }
    anyhow::bail!("{message}");
}

#[cfg(target_os = "linux")]
fn read_owner_image() -> Result<RgbaImage> {
    use std::io::Read;

    let mut stdin = std::io::stdin().lock();
    let mut header = [0u8; 16];
    stdin
        .read_exact(&mut header)
        .context("读取剪贴板图片头失败")?;
    if &header[..8] != IMAGE_HEADER_MAGIC {
        anyhow::bail!("剪贴板图片头无效");
    }
    let width = u32::from_le_bytes(header[8..12].try_into().unwrap());
    let height = u32::from_le_bytes(header[12..16].try_into().unwrap());
    let len = image_payload_len(width, height).context("剪贴板图片尺寸无效")?;
    let mut bytes = vec![0u8; len];
    stdin
        .read_exact(&mut bytes)
        .context("读取剪贴板图片像素失败")?;
    RgbaImage::from_raw(width, height, bytes).context("剪贴板图片像素长度不匹配")
}

#[cfg(target_os = "linux")]
fn report_owner_ready() -> Result<()> {
    use std::io::Write;

    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(&[0])
        .context("通知父进程剪贴板已就绪失败")?;
    stdout.flush().context("刷新剪贴板就绪通知失败")?;
    Ok(())
}

/// 子进程自己把错误写回管道后静默退出，避免走入口的统一出口弹出桌面通知。
#[cfg(target_os = "linux")]
fn finish_owner(result: Result<()>) -> Result<()> {
    use std::io::Write;

    match result {
        Ok(()) => Ok(()),
        Err(err) => {
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(&[1]);
            let _ = writeln!(stdout, "{err:#}");
            let _ = stdout.flush();
            std::process::exit(1);
        }
    }
}

/// 内部命令入口：从 stdin 读取 RGBA 并长期持有图片剪贴板。
pub fn serve_image_owner() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use arboard::SetExtLinux as _;

        finish_owner((|| -> Result<()> {
            let img = read_owner_image()?;
            let mut clipboard =
                arboard::Clipboard::new().context("failed to open the clipboard")?;
            let image_data = || arboard::ImageData {
                width: img.width() as usize,
                height: img.height() as usize,
                bytes: std::borrow::Cow::Borrowed(img.as_raw()),
            };
            clipboard
                .set_image(image_data())
                .context("failed to copy the image to the clipboard")?;
            report_owner_ready()?;
            clipboard
                .set()
                .wait()
                .image(image_data())
                .context("failed to serve the clipboard image")?;
            Ok(())
        })())
    }
    #[cfg(not(target_os = "linux"))]
    {
        anyhow::bail!("剪贴板持有进程仅用于 Linux")
    }
}

/// 内部命令入口：从 stdin 读取 UTF-8 文本并长期持有文本剪贴板。
pub fn serve_text_owner() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use arboard::SetExtLinux as _;
        use std::io::Read;

        finish_owner((|| -> Result<()> {
            let mut text = String::new();
            std::io::stdin()
                .lock()
                .read_to_string(&mut text)
                .context("读取剪贴板文本失败")?;
            let mut clipboard =
                arboard::Clipboard::new().context("failed to open the clipboard")?;
            clipboard
                .set_text(text.clone())
                .context("failed to copy text to the clipboard")?;
            report_owner_ready()?;
            clipboard
                .set()
                .wait()
                .text(text)
                .context("failed to serve the clipboard text")?;
            Ok(())
        })())
    }
    #[cfg(not(target_os = "linux"))]
    {
        anyhow::bail!("剪贴板持有进程仅用于 Linux")
    }
}

pub fn get_text() -> Result<String> {
    let mut clipboard = arboard::Clipboard::new().context("failed to open the clipboard")?;
    clipboard
        .get_text()
        .context("the clipboard does not contain text")
}

pub fn get_image() -> std::result::Result<RgbaImage, Error> {
    let mut clipboard = arboard::Clipboard::new().map_err(classify_arboard_error)?;
    let data = clipboard.get_image().map_err(classify_arboard_error)?;
    let width = u32::try_from(data.width)
        .map_err(|err| Error::Other(anyhow::anyhow!("剪贴板图片宽度无效：{err}")))?;
    let height = u32::try_from(data.height)
        .map_err(|err| Error::Other(anyhow::anyhow!("剪贴板图片高度无效：{err}")))?;
    RgbaImage::from_raw(width, height, data.bytes.into_owned())
        .ok_or_else(|| Error::Other(anyhow::anyhow!("剪贴板图片数据不是有效的 RGBA")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn image_payload_length_rejects_overflow_and_invalid_sizes() {
        assert_eq!(image_payload_len(2, 3), Some(24));
        assert_eq!(image_payload_len(0, 3), None);
        assert_eq!(image_payload_len(3, 0), None);
        assert_eq!(image_payload_len(u32::MAX, u32::MAX), None);
        assert_eq!(image_payload_len(u32::MAX, 1), None);
    }

    #[test]
    fn only_missing_content_and_occupancy_keep_their_arboard_category() {
        assert!(matches!(
            classify_arboard_error(arboard::Error::ContentNotAvailable),
            Error::ContentNotAvailable
        ));
        assert!(matches!(
            classify_arboard_error(arboard::Error::ClipboardOccupied),
            Error::ClipboardOccupied
        ));

        for err in [
            arboard::Error::ClipboardNotSupported,
            arboard::Error::ConversionFailure,
            arboard::Error::Unknown {
                description: "平台读取失败".into(),
            },
        ] {
            assert!(matches!(classify_arboard_error(err), Error::Other(_)));
        }
    }
}
