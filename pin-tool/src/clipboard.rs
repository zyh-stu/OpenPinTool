use anyhow::{Context, Result};
use image::RgbaImage;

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

pub fn set_text(text: &str) -> Result<()> {
    let mut clipboard = arboard::Clipboard::new().context("failed to open the clipboard")?;
    clipboard
        .set_text(text.to_owned())
        .context("failed to copy text to the clipboard")?;
    Ok(())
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
