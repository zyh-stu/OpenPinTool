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

/// Linux 文本剪贴板的 MIME 目标列表。
///
/// GNOME 没有 data-control 协议，arboard 会退回 X11；而 arboard X11 只声明
/// `UTF8_STRING` / `text/plain;charset=utf-8`，缺少浏览器（如 Wayland 下的
/// Edge/Chromium）请求的 `text/plain`。这里直接按 ICCCM 自持 X11 selection，
/// 同时声明新旧客户端都可能请求的全部文本 target。
#[cfg(target_os = "linux")]
const X11_TEXT_TARGET_NAMES: [&[u8]; 6] = [
    b"UTF8_STRING",
    b"text/plain;charset=utf-8",
    b"text/plain;charset=UTF-8",
    b"text/plain",
    b"STRING",
    b"TEXT",
];

/// 自持 X11 CLIPBOARD selection 的文本拥有者。
///
/// 为什么不用 arboard 的 X11 后端：它只提供 UTF8_STRING 一个数据格式，
/// TARGETS 里没有 `text/plain`；`wl-paste` 能读，但原生 Wayland 的 Chromium/Edge
/// 粘贴文字时只取 `text/plain`，会表现为“剪贴板里有字但 Ctrl+V 没反应”。
#[cfg(target_os = "linux")]
struct X11TextOwner {
    connection: x11rb::rust_connection::RustConnection,
    clipboard: u32,
    targets: u32,
    /// 与 [`X11_TEXT_TARGET_NAMES`] 一一对应的 atom。
    target_atoms: [u32; 6],
    text: String,
}

/// 创建 X11 selection 拥有者所需的环境部分；与文本分开是为了在持有文本
/// `String` 时可以先建好连接并直接 move 文本，避免成功路径再 clone 50MB。
#[cfg(target_os = "linux")]
struct X11TextOwnerParts {
    connection: x11rb::rust_connection::RustConnection,
    clipboard: u32,
    targets: u32,
    target_atoms: [u32; 6],
}

#[cfg(target_os = "linux")]
impl X11TextOwner {
    /// 失败时把 `text` 原样带回，便于调用方回退到 arboard 而无需重新读取 stdin。
    fn start(text: String) -> std::result::Result<Self, (String, anyhow::Error)> {
        match Self::prepare() {
            Ok(parts) => Ok(Self {
                connection: parts.connection,
                clipboard: parts.clipboard,
                targets: parts.targets,
                target_atoms: parts.target_atoms,
                text,
            }),
            Err(err) => Err((text, err)),
        }
    }

    fn prepare() -> Result<X11TextOwnerParts> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, WindowClass};

        let (connection, screen_num) =
            x11rb::connect(None).context("无法连接 X11（DISPLAY 不可用？）")?;
        let screen = connection
            .setup()
            .roots
            .get(screen_num)
            .context("X11 screen 编号无效")?;
        let root = screen.root;
        let root_depth = screen.root_depth;
        let root_visual = screen.root_visual;
        let window = connection
            .generate_id()
            .context("无法分配 X11 剪贴板窗口 id")?;
        // 只用于拥有 selection 和接收 SelectionRequest，不需要映射到屏幕。
        connection
            .create_window(
                root_depth,
                window,
                root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::COPY_FROM_PARENT,
                root_visual,
                &CreateWindowAux::new(),
            )
            .context("无法创建 X11 剪贴板窗口")?;
        let clipboard = intern_atom(&connection, b"CLIPBOARD")?;
        let targets = intern_atom(&connection, b"TARGETS")?;
        let mut target_atoms = [0u32; 6];
        for (slot, name) in target_atoms.iter_mut().zip(X11_TEXT_TARGET_NAMES) {
            *slot = intern_atom(&connection, name)?;
        }
        connection
            .set_selection_owner(window, clipboard, x11rb::CURRENT_TIME)
            .context("无法声明 X11 剪贴板所有权")?;
        // 回读一次确认自己真的拿到了所有权（例如另一个进程抢先占用时能尽早报错）。
        let owner = connection
            .get_selection_owner(clipboard)
            .context("无法查询 X11 剪贴板所有者")?
            .reply()
            .context("查询 X11 剪贴板所有者失败")?
            .owner;
        if owner != window {
            anyhow::bail!("无法取得 X11 剪贴板所有权");
        }
        Ok(X11TextOwnerParts {
            connection,
            clipboard,
            targets,
            target_atoms,
        })
    }

    fn serve(self) -> Result<()> {
        use x11rb::connection::Connection;
        use x11rb::protocol::Event;

        loop {
            let event = self
                .connection
                .wait_for_event()
                .context("等待 X11 剪贴板事件失败")?;
            match event {
                // 新的程序取得剪贴板，旧的拥有者退出（与 arboard 的 wait() 语义一致）。
                Event::SelectionClear(clear) if clear.selection == self.clipboard => return Ok(()),
                Event::SelectionRequest(request) if request.selection == self.clipboard => {
                    // 单个请求者窗口已销毁等错误不能让整个剪贴板服务退出。
                    let _ = self.answer_request(request);
                }
                _ => {}
            }
        }
    }

    fn answer_request(
        &self,
        request: x11rb::protocol::xproto::SelectionRequestEvent,
    ) -> Result<()> {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{
            AtomEnum, ConnectionExt as _, EventMask, PropMode, SelectionNotifyEvent,
        };
        use x11rb::wrapper::ConnectionExt as _;

        // ICCCM：property 为 None 是旧客户端写法，约定用 target 作为属性名。
        let property = if request.property == x11rb::NONE {
            request.target
        } else {
            request.property
        };
        let ok = if request.target == self.targets {
            let atoms = [
                self.targets,
                self.target_atoms[0],
                self.target_atoms[1],
                self.target_atoms[2],
                self.target_atoms[3],
                self.target_atoms[4],
                self.target_atoms[5],
            ];
            self.connection
                .change_property32(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    AtomEnum::ATOM,
                    &atoms,
                )
                .is_ok()
        } else if self.target_atoms.contains(&request.target) {
            self.write_text_property(request.requestor, property, request.target)
                .is_ok()
        } else {
            false
        };
        let notify = SelectionNotifyEvent {
            response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
            sequence: request.sequence,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if ok { property } else { x11rb::NONE },
        };
        self.connection
            .send_event(false, request.requestor, EventMask::NO_EVENT, notify)
            .context("发送 X11 SelectionNotify 失败")?;
        self.connection.flush().context("刷新 X11 剪贴板响应失败")?;
        Ok(())
    }

    /// 把完整文本写入请求者属性；超过 X11 服务器单次最大请求长度时分块。
    ///
    /// X11 协议的 ChangeProperty 单次请求受服务器最大请求长度限制（常见约
    /// 16MB，见 BigRequests）；剪贴板历史单条上限 50MB，直接一次写入会被
    /// x11rb 长度校验拒绝，目标应用拿到 `property = NONE` 导致粘贴失败。
    /// 属性是原始字节流，可跨 UTF-8 字符边界分块：首块 REPLACE，后续 APPEND，
    /// 客户端收到 SelectionNotify 后一次读到的仍是完整文本。
    fn write_text_property(&self, requestor: u32, property: u32, target: u32) -> Result<()> {
        use x11rb::connection::{Connection as _, RequestConnection as _};
        use x11rb::protocol::xproto::PropMode;
        use x11rb::wrapper::ConnectionExt as _;

        let bytes = self.text.as_bytes();
        let chunk_size = x11_text_chunk_size(self.connection.maximum_request_bytes())
            .ok_or_else(|| anyhow::anyhow!("X11 服务器最大请求长度过小，无法写入属性"))?;
        if bytes.len() <= chunk_size {
            self.connection.change_property8(
                PropMode::REPLACE,
                requestor,
                property,
                target,
                bytes,
            )?;
            return Ok(());
        }
        let mut first = true;
        for chunk in bytes.chunks(chunk_size) {
            let mode = if first {
                PropMode::REPLACE
            } else {
                PropMode::APPEND
            };
            self.connection
                .change_property8(mode, requestor, property, target, chunk)?;
            // 大文本分块时逐块刷出，避免所有块同时滞留在连接写缓冲里。
            self.connection
                .flush()
                .context("刷新 X11 剪贴板属性分块失败")?;
            first = false;
        }
        Ok(())
    }
}

/// 单次 ChangeProperty 可携带的最大文本字节数；按 4 字节对齐并保留 64 字节
/// 请求头/填充余量，确保加上协议开销后不超过服务器最大请求长度。
#[cfg(target_os = "linux")]
fn x11_text_chunk_size(max_request_bytes: usize) -> Option<usize> {
    let chunk = max_request_bytes.saturating_sub(64) & !3;
    (chunk > 0).then_some(chunk)
}

#[cfg(target_os = "linux")]
fn intern_atom(connection: &x11rb::rust_connection::RustConnection, name: &[u8]) -> Result<u32> {
    use x11rb::protocol::xproto::ConnectionExt as _;

    connection
        .intern_atom(false, name)
        .with_context(|| format!("无法查询 X11 atom {}", String::from_utf8_lossy(name)))?
        .reply()
        .with_context(|| format!("查询 X11 atom {} 失败", String::from_utf8_lossy(name)))
        .map(|reply| reply.atom)
}

/// 内部命令入口：从 stdin 读取 UTF-8 文本并长期持有文本剪贴板。
pub fn serve_text_owner() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::io::Read;

        finish_owner((|| -> Result<()> {
            let mut text = String::new();
            std::io::stdin()
                .lock()
                .read_to_string(&mut text)
                .context("读取剪贴板文本失败")?;

            // 有 DISPLAY（X11 或 XWayland）时优先自己持有 X11 selection：
            // arboard 的 X11 后端缺少 text/plain，Wayland 下的 Chromium/Edge
            // 无法粘贴文字。连接/建窗失败再退回 arboard，兼容无 XWayland 的
            // wlroots 等支持 data-control 的纯 Wayland 合成器。
            // 成功时直接 move 整个 String，避免大文本额外 clone 一份。
            let text = if std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty()) {
                match X11TextOwner::start(text) {
                    Ok(owner) => {
                        report_owner_ready()?;
                        return owner.serve();
                    }
                    Err((text, _)) => {
                        // 已确认临时创建窗口失败，没有对外宣布就绪前可以安全回退。
                        text
                    }
                }
            } else {
                text
            };

            use arboard::SetExtLinux as _;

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
    fn x11_text_targets_include_plain_text_for_browsers() {
        assert!(X11_TEXT_TARGET_NAMES.contains(&&b"text/plain"[..]));
        assert!(X11_TEXT_TARGET_NAMES.contains(&&b"text/plain;charset=utf-8"[..]));
        assert!(X11_TEXT_TARGET_NAMES.contains(&&b"UTF8_STRING"[..]));
        assert_eq!(X11_TEXT_TARGET_NAMES.len(), 6);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_text_chunk_size_splits_large_text_within_request_limit() {
        // 本机 Xorg 常见上限约 16MB；分块后每块加上协议余量必须仍不超过上限。
        let limit = 16_777_212;
        let chunk = x11_text_chunk_size(limit).unwrap();
        assert_eq!(chunk, (limit - 64) & !3);
        assert!(chunk + 64 <= limit);
        assert_eq!(x11_text_chunk_size(64), None);

        let small_limit = 1024;
        let chunk = x11_text_chunk_size(small_limit).unwrap();
        assert_eq!(chunk, 960);
        let data = vec![b'x'; chunk * 2 + 7];
        let lens: Vec<usize> = data.chunks(chunk).map(|c| c.len()).collect();
        assert_eq!(lens, vec![chunk, chunk, 7]);
        assert_eq!(lens.iter().sum::<usize>(), data.len());
    }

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
