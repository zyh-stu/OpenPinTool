//! ScreenCast 回退路径的 PipeWire 取帧与像素格式转换。
//!
//! 仅在 `PIN_TOOL_SCREENCAST_FALLBACK=1` 时使用；默认走 Screenshot portal 的静态图，
//! 不会建立持续流。

use anyhow::{bail, Context, Result};
use image::RgbaImage;

/// 建立一次 PipeWire 流并取回首帧，最多等待 `budget`（由调用方的总截止时间算出）。
pub(super) fn pipewire_frame(
    node_id: u32,
    fd: std::os::fd::OwnedFd,
    budget: std::time::Duration,
) -> Result<RgbaImage> {
    use pipewire as pw;
    use pw::spa;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct State {
        format: spa::param::video::VideoInfoRaw,
        frame: Option<RgbaImage>,
        error: Option<String>,
    }

    pw::init();
    let mainloop = pw::main_loop::MainLoopBox::new(None)?;
    let context = pw::context::ContextBox::new(mainloop.loop_(), None)?;
    let core = context.connect_fd(fd, None)?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "pin-tool-capture",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let state = Rc::new(RefCell::new(State::default()));
    let state_for_cb = state.clone();
    let debug = crate::config::debug_enabled();

    let _listener = stream
        .add_local_listener_with_user_data(state_for_cb)
        .param_changed(|_, state, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = spa::param::format_utils::parse_format(param)
            else {
                return;
            };
            if media_type != spa::param::format::MediaType::Video
                || media_subtype != spa::param::format::MediaSubtype::Raw
            {
                return;
            }
            // 不能写成 `if let Err(err) = state.borrow_mut().format.parse(param) { state.borrow_mut()... }`：
            // if-let 的临时 `RefMut` 在整个块内都活着（2021 edition 的作用域规则），块里再次
            // `borrow_mut` 会让 RefCell 双借用 → panic；而这个回调是 `extern "C"` 入口，
            // 展开会直接 abort 掉整个截图进程。用显式作用域让第一次借用先结束。
            let parsed = {
                let mut state = state.borrow_mut();
                state.format.parse(param)
            };
            if let Err(err) = parsed {
                state.borrow_mut().error = Some(format!("format parse failed: {err:?}"));
            }
        })
        .process(|stream, state| {
            if state.borrow().frame.is_some() {
                return;
            }
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let data = &mut datas[0];
            let chunk = data.chunk();
            let size = chunk.size() as usize;
            let stride = chunk.stride();
            // 空 buffer（重协商、drain）是正常现象：等下一帧，不能当失败终止。
            if size == 0 || stride == 0 {
                return;
            }
            // SPA_DATA 允许数据从 buffer 的非零偏移开始；忽略 offset 会读到上一帧的残留
            // 像素，表现为首帧花屏或整体位移。
            let offset = chunk.offset() as usize;
            let Some(bytes) = data.data() else { return };
            let Some(bytes) = bytes.get(offset..).and_then(|rest| rest.get(..size)) else {
                return;
            };

            let mut st = state.borrow_mut();
            let info = st.format;
            let width = info.size().width;
            let height = info.size().height;
            // 首帧可能早于 param_changed：尺寸还没解析出来时继续等。
            if width == 0 || height == 0 {
                return;
            }
            match info.format() {
                spa::param::video::VideoFormat::RGBA
                | spa::param::video::VideoFormat::BGRA
                | spa::param::video::VideoFormat::RGBx
                | spa::param::video::VideoFormat::BGRx => {}
                other => {
                    // 协商之外的像素格式是真错误，必须留下原因。
                    st.error = Some(format!("unsupported portal frame format {other:?}"));
                    return;
                }
            }
            // 过短/损坏的 buffer 只丢这一帧：下一帧可能完整，不能直接结束会话。
            if let Ok(image) = rgba_from_frame(bytes, stride, width, height, info.format()) {
                st.frame = Some(image);
            }
        })
        .register()?;

    let values = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::object!(
            spa::utils::SpaTypes::ObjectParamFormat,
            spa::param::ParamType::EnumFormat,
            spa::pod::property!(
                spa::param::format::FormatProperties::MediaType,
                Id,
                spa::param::format::MediaType::Video
            ),
            spa::pod::property!(
                spa::param::format::FormatProperties::MediaSubtype,
                Id,
                spa::param::format::MediaSubtype::Raw
            ),
            spa::pod::property!(
                spa::param::format::FormatProperties::VideoFormat,
                Choice,
                Enum,
                Id,
                spa::param::video::VideoFormat::BGRx,
                spa::param::video::VideoFormat::BGRx,
                spa::param::video::VideoFormat::RGBx,
                spa::param::video::VideoFormat::RGBA,
                spa::param::video::VideoFormat::BGRA
            ),
            spa::pod::property!(
                spa::param::format::FormatProperties::VideoSize,
                Choice,
                Range,
                Rectangle,
                spa::utils::Rectangle {
                    width: 1,
                    height: 1
                },
                spa::utils::Rectangle {
                    width: 1,
                    height: 1
                },
                spa::utils::Rectangle {
                    width: 8192,
                    height: 8192
                }
            )
        )),
    )
    .map_err(|err| anyhow::anyhow!("failed to build the stream format: {err}"))?
    .0
    .into_inner();

    let mut params = [spa::pod::Pod::from_bytes(&values)
        .context("failed to read the serialized stream format")?];

    stream.connect(
        spa::utils::Direction::Input,
        Some(node_id),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;

    let deadline = Instant::now() + budget;
    while Instant::now() < deadline {
        let status = mainloop.loop_().iterate(Duration::from_millis(100));
        if status < 0 {
            bail!("PipeWire main loop failed with status {status}");
        }
        if state.borrow().frame.is_some() || state.borrow().error.is_some() {
            break;
        }
    }
    if debug {
        let st = state.borrow();
        let f = st.format;
        eprintln!(
            "pipewire: frame={} error={:?} format={:?} size={}x{}",
            st.frame.is_some(),
            st.error,
            f.format(),
            f.size().width,
            f.size().height
        );
    }

    let mut st = state.borrow_mut();
    if let Some(image) = st.frame.take() {
        Ok(image)
    } else if let Some(err) = st.error.take() {
        bail!("{err}")
    } else {
        bail!("timed out waiting for the first screen frame")
    }
}

/// `as_chunks` 仍是 nightly（rust-lang/rust#154024），稳定版只能继续用 `chunks_exact`。
#[allow(clippy::chunks_exact_to_as_chunks)]
pub(super) fn rgba_from_frame(
    bytes: &[u8],
    stride: i32,
    width: u32,
    height: u32,
    format: pipewire::spa::param::video::VideoFormat,
) -> Result<RgbaImage> {
    use pipewire::spa::param::video::VideoFormat;

    if width == 0 || height == 0 {
        bail!("the portal produced an empty frame");
    }
    // 负 stride = 自底向上的行序：数据指针指向最低地址，内存里行号递增而图像
    // 行序相反，所以读第 y 行后写到倒序的目标行。若将来遇到「指针指向顶行、
    // 行向低地址」的布局，这里会因行越界明确报错，而不是静默读脏数据。
    let flip = stride < 0;
    let stride = stride.unsigned_abs() as usize;
    let row_bytes = width as usize * 4;
    if stride < row_bytes {
        bail!("frame stride {stride} is smaller than a {row_bytes}-byte row");
    }
    // 先按最远一行校验 buffer 长度，再分配整张图：伪造的大尺寸头部不能
    // 让我们先申请几百 MB 才失败。
    let needed = (height as usize - 1)
        .checked_mul(stride)
        .and_then(|rows| rows.checked_add(row_bytes));
    match needed {
        Some(needed) if needed <= bytes.len() => {}
        Some(needed) => bail!(
            "frame buffer is too short: need {needed} bytes, got {}",
            bytes.len()
        ),
        None => bail!("frame geometry overflows usize"),
    }
    let mut out = RgbaImage::new(width, height);
    for y in 0..height as usize {
        // 少一列像素就可能越界：PipeWire 的缓冲长度由合成器决定，
        // 声明尺寸与实际缓冲不一致时宁可报错，也不要 panic 掉截图进程。
        let start = y * stride;
        let row = bytes
            .get(start..start + row_bytes)
            .with_context(|| format!("frame row {y} is outside the {}-byte buffer", bytes.len()))?;
        let dst_row = if flip {
            (height as usize - 1 - y) * row_bytes
        } else {
            y * row_bytes
        };
        let dst = &mut out.as_mut()[dst_row..dst_row + row_bytes];
        match format {
            VideoFormat::RGBA => dst.copy_from_slice(row),
            VideoFormat::BGRA => {
                for (d, s) in dst.chunks_exact_mut(4).zip(row.chunks_exact(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            }
            VideoFormat::RGBx => {
                for (d, s) in dst.chunks_exact_mut(4).zip(row.chunks_exact(4)) {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                    d[3] = 255;
                }
            }
            VideoFormat::BGRx => {
                for (d, s) in dst.chunks_exact_mut(4).zip(row.chunks_exact(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
            other => bail!("unsupported portal frame format {other:?}"),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pipewire::spa::param::video::VideoFormat;

    #[test]
    fn bgrx_frame_is_converted_to_rgba() {
        // one row, two pixels: (B,G,R,X) = blue-ish then red
        let bytes = [255, 0, 0, 255, 0, 0, 255, 255];
        let img = rgba_from_frame(&bytes, 8, 2, 1, VideoFormat::BGRx).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [0, 0, 255, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [255, 0, 0, 255]);
    }

    #[test]
    fn rgbx_frame_is_converted_to_rgba() {
        let bytes = [10, 20, 30, 0, 40, 50, 60, 0];
        let img = rgba_from_frame(&bytes, 8, 2, 1, VideoFormat::RGBx).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [10, 20, 30, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [40, 50, 60, 255]);
    }

    #[test]
    fn truncated_frame_buffer_is_an_error_not_a_panic() {
        // 声明 2x2，但缓冲只够一行：必须返回错误，不能越界 panic。
        let bytes = [0u8; 8];
        assert!(rgba_from_frame(&bytes, 8, 2, 2, VideoFormat::RGBA).is_err());
    }

    #[test]
    fn negative_stride_reads_rows_ascending_and_flips_them() {
        // 负 stride = 自底向上：内存行 0 是图像底部（蓝），行 1 是顶部（红）。
        let bytes = [0, 0, 255, 255, 255, 0, 0, 255];
        let img = rgba_from_frame(&bytes, -4, 1, 2, VideoFormat::RGBA).unwrap();
        assert_eq!(
            img.get_pixel(0, 0).0,
            [255, 0, 0, 255],
            "顶部来自内存第 1 行"
        );
        assert_eq!(
            img.get_pixel(0, 1).0,
            [0, 0, 255, 255],
            "底部来自内存第 0 行"
        );
    }
}
