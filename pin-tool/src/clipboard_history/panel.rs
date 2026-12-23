//! 剪贴板历史面板：内置 egui 窗口、搜索/预览/删除/写回剪贴板。
//!
//! 单实例常驻：首次 `Alt+V` 启动本进程并显示窗口，关闭只是隐藏；
//! 后续由 Unix socket 通知切换，避免每次打开都付进程启动延迟。
//! 在 Ubuntu Wayland 会话下由守护进程以 XWayland 后端启动（可定位居中）；
//! UOS 20 的 X11 会话直接使用普通 X11 窗口。

use anyhow::{Context, Result};
use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::store::{self, Entry, ItemKind};

const WINDOW_TITLE: &str = "剪贴板历史";
const PANEL_SIZE: [f32; 2] = [860.0, 540.0];
const LIST_WIDTH: f32 = 340.0;
const SEARCH_PREVIEW_CHARS: usize = 5000;
/// 文本预览最多读取的前缀字节数：5000 个字符最坏 UTF-8 4 字节/字符，20KB
/// 足够，留到 64KB 兼顾小文件与截断判断，避免为预览读取整段 50MB 正文。
const TEXT_PREVIEW_MAX_BYTES: usize = 64 * 1024;

enum Control {
    Toggle,
    Quit,
}

/// Linux 面板进程的控制 socket 路径。
#[cfg(target_os = "linux")]
pub fn socket_path() -> PathBuf {
    crate::config::runtime_dir().join("clipboard-panel.sock")
}

/// 打开/切换面板：已有常驻进程就通知它，否则启动新进程。
pub fn toggle_panel() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        return toggle_panel_linux();
    }
    #[cfg(windows)]
    {
        return toggle_panel_windows();
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        anyhow::bail!("剪贴板历史面板目前仅支持 Linux / Windows")
    }
}

/// 通知常驻面板退出（守护进程干净退出时调用，避免升级后残留旧版本进程）。
pub fn shutdown_panel() {
    #[cfg(target_os = "linux")]
    shutdown_panel_linux();
    #[cfg(windows)]
    shutdown_panel_windows();
}

/// `__clipboard-panel` 内部命令入口。
pub fn run_panel() -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        return run_panel_linux();
    }
    #[cfg(windows)]
    {
        return run_panel_windows();
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        anyhow::bail!("剪贴板历史面板目前仅支持 Linux / Windows")
    }
}

fn spawn_panel_process() -> Result<()> {
    let exe = crate::platform::windowless_executable()?;
    let mut command = std::process::Command::new(exe);
    command.arg("__clipboard-panel");
    // Ubuntu Wayland：有 XWayland 时强制面板走 X11，才能按鼠标所在显示器居中。
    // UOS/X11 与 Windows 不受影响。
    #[cfg(target_os = "linux")]
    if crate::platform::is_wayland() && std::env::var_os("DISPLAY").is_some() {
        command.env("PIN_TOOL_XWAYLAND", "1");
        command.env_remove("WAYLAND_DISPLAY");
        command.env("XDG_SESSION_TYPE", "x11");
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("无法启动剪贴板历史面板进程")?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn toggle_panel_linux() -> Result<()> {
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;

    let path = socket_path();
    if let Ok(mut stream) = UnixStream::connect(&path) {
        stream.set_write_timeout(Some(Duration::from_secs(1))).ok();
        if stream.write_all(b"toggle\n").is_ok() {
            return Ok(());
        }
    }
    // 连接失败说明没有活着的面板：清理残留 socket 后启动新进程。
    let _ = std::fs::remove_file(&path);
    spawn_panel_process()
}

#[cfg(target_os = "linux")]
fn shutdown_panel_linux() {
    use std::io::Write as _;
    use std::os::unix::net::UnixStream;
    if let Ok(mut stream) = UnixStream::connect(socket_path()) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = stream.write_all(b"quit\n");
    }
}

#[cfg(target_os = "linux")]
fn run_panel_linux() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    let path = socket_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("无法创建运行时目录 {}", parent.display()))?;
    }
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            // 另一个面板已存在：把这次请求转成切换并退出，保持单实例。
            if let Ok(mut stream) = UnixStream::connect(&path) {
                use std::io::Write as _;
                let _ = stream.write_all(b"toggle\n");
                return Ok(());
            }
            let _ = std::fs::remove_file(&path);
            UnixListener::bind(&path)
                .with_context(|| format!("无法监听面板控制通道 {}", path.display()))?
        }
        Err(err) => {
            return Err(err).with_context(|| format!("无法监听面板控制通道 {}", path.display()))
        }
    };
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));

    let (toggle_tx, toggle_rx) = mpsc::channel::<Control>();
    let shared_ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
    let ctx_for_listener = shared_ctx.clone();
    std::thread::Builder::new()
        .name("pin-tool-panel-ctl".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let mut buffer = [0u8; 32];
                use std::io::Read as _;
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let n = (&stream).read(&mut buffer).unwrap_or(0);
                let control = if buffer[..n].windows(6).any(|w| w == b"toggle") {
                    Some(Control::Toggle)
                } else if buffer[..n].windows(4).any(|w| w == b"quit") {
                    Some(Control::Quit)
                } else {
                    None
                };
                if let Some(control) = control {
                    let quit = matches!(control, Control::Quit);
                    let _ = toggle_tx.send(control);
                    if let Ok(guard) = ctx_for_listener.lock() {
                        if let Some(ctx) = guard.as_ref() {
                            ctx.request_repaint();
                        }
                    }
                    if quit {
                        break;
                    }
                }
            }
        })
        .ok();

    let result = run_panel_window(toggle_rx, shared_ctx);
    let _ = std::fs::remove_file(&path);
    result
}

#[cfg(windows)]
fn panel_event_names() -> (String, String) {
    let raw = std::env::var("USERNAME").unwrap_or_default();
    let mut user: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if user.is_empty() {
        user.push_str("user");
    }
    (
        format!(r"Local\pin-tool-clipboard-panel-{user}-toggle"),
        format!(r"Local\pin-tool-clipboard-panel-{user}-quit"),
    )
}

#[cfg(windows)]
fn toggle_panel_windows() -> Result<()> {
    use crate::platform::win_event;
    let (toggle, _) = panel_event_names();
    if let Ok(handle) = win_event::open(&toggle, "剪贴板面板事件", "") {
        let set_error = win_event::set(handle);
        win_event::close(handle);
        if let Err(code) = set_error {
            anyhow::bail!("无法切换剪贴板面板（SetEvent 错误 {code}）");
        }
        return Ok(());
    }
    spawn_panel_process()
}

#[cfg(windows)]
fn shutdown_panel_windows() {
    use crate::platform::win_event;
    let (_, quit) = panel_event_names();
    if let Ok(handle) = win_event::open(&quit, "剪贴板面板退出事件", "") {
        let _ = win_event::set(handle);
        win_event::close(handle);
    }
}

#[cfg(windows)]
fn run_panel_windows() -> Result<()> {
    use crate::platform::win_event;
    use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{WaitForMultipleObjects, INFINITE};

    let (toggle_name, quit_name) = panel_event_names();
    // 已存在常驻面板：通知它切换后退出，保持单实例。
    if let Ok(handle) = win_event::open(&toggle_name, "剪贴板面板事件", "") {
        let _ = win_event::set(handle);
        win_event::close(handle);
        return Ok(());
    }
    let toggle = win_event::create(Some(&toggle_name), false, "剪贴板面板事件")?;
    let quit = match win_event::create(Some(&quit_name), false, "剪贴板面板退出事件") {
        Ok(handle) => handle,
        Err(err) => {
            win_event::close(toggle);
            return Err(err);
        }
    };

    let (toggle_tx, toggle_rx) = mpsc::channel::<Control>();
    let shared_ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
    let ctx_for_listener = shared_ctx.clone();
    let toggle_raw = toggle as usize;
    let quit_raw = quit as usize;
    std::thread::Builder::new()
        .name("pin-tool-panel-ctl".into())
        .spawn(move || {
            let handles = [toggle_raw as HANDLE, quit_raw as HANDLE];
            loop {
                let index = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                let control = if index == WAIT_OBJECT_0 {
                    Control::Toggle
                } else if index == WAIT_OBJECT_0 + 1 {
                    Control::Quit
                } else {
                    break;
                };
                let quit_flag = matches!(control, Control::Quit);
                let _ = toggle_tx.send(control);
                if let Ok(guard) = ctx_for_listener.lock() {
                    if let Some(ctx) = guard.as_ref() {
                        ctx.request_repaint();
                    }
                }
                if quit_flag {
                    break;
                }
            }
            win_event::close_raw(toggle_raw);
            win_event::close_raw(quit_raw);
        })
        .ok();

    run_panel_window(toggle_rx, shared_ctx)
}

fn run_panel_window(
    toggle_rx: Receiver<Control>,
    shared_ctx: Arc<Mutex<Option<egui::Context>>>,
) -> Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(WINDOW_TITLE)
        .with_inner_size(PANEL_SIZE)
        .with_min_inner_size([560.0, 360.0])
        .with_decorations(false)
        .with_resizable(true)
        .with_taskbar(false)
        .with_window_type(egui::X11WindowType::Utility)
        .with_app_id("pin.tool.PinTool");
    if let Some(pos) = center_position(PANEL_SIZE) {
        viewport = viewport.with_position(pos);
    }
    let options = crate::renderer::native_options_transient(viewport);
    #[cfg(target_os = "linux")]
    let previous_active = x11_active_window();
    #[cfg(not(target_os = "linux"))]
    let previous_active = None;
    crate::renderer::run_native(
        "pin-tool-clipboard-panel",
        options,
        Box::new(move |cc| {
            crate::font::install(&cc.egui_ctx);
            if let Ok(mut guard) = shared_ctx.lock() {
                *guard = Some(cc.egui_ctx.clone());
            }
            Ok(Box::new(PanelApp::new(
                toggle_rx,
                shared_ctx.clone(),
                previous_active,
            )))
        }),
    )
    .map_err(|err| anyhow::anyhow!("无法打开剪贴板历史面板：{err}"))
}

/// 计算面板在鼠标所在显示器可用区域居中的位置（egui 逻辑点）。
///
/// X11/XWayland 下用 X11 查询指针与 `_NET_WORKAREA`，失败时退回 xcap 显示器矩形。
/// 原生 Wayland 无定位协议时由调用方忽略该坐标，交给合成器摆放。
fn center_position(size: [f32; 2]) -> Option<egui::Pos2> {
    #[cfg(target_os = "linux")]
    {
        use x11rb::connection::Connection;
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};

        let (conn, screen_num) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots.get(screen_num)?.root;
        let pointer = conn.query_pointer(root).ok()?.reply().ok()?;
        let px = pointer.root_x as i32;
        let py = pointer.root_y as i32;

        let monitors = xcap::Monitor::all().ok()?;
        let monitor = monitors
            .iter()
            .find(|m| {
                let (x, y, w, h) = (
                    m.x().unwrap_or(0),
                    m.y().unwrap_or(0),
                    m.width().unwrap_or(0) as i32,
                    m.height().unwrap_or(0) as i32,
                );
                px >= x && px < x + w && py >= y && py < y + h
            })
            .or_else(|| monitors.iter().find(|m| m.is_primary().unwrap_or(false)))
            .or_else(|| monitors.first())?;
        let scale = monitor
            .scale_factor()
            .ok()
            .filter(|s| (0.5..=5.0).contains(s))
            .unwrap_or(1.0);
        let mx = monitor.x().ok()?;
        let my = monitor.y().ok()?;
        let mw = monitor.width().ok()? as i32;
        let mh = monitor.height().ok()? as i32;

        // 优先把面板钳在目标显示器与 `_NET_WORKAREA` 的交集里（避开顶栏/Dock）。
        let mut area = (mx, my, mw, mh);
        if let Ok(reply) = conn.intern_atom(false, b"_NET_WORKAREA").ok()?.reply() {
            if let Ok(prop) = conn
                .get_property(false, root, reply.atom, AtomEnum::CARDINAL, 0, 4)
                .ok()?
                .reply()
            {
                if let Some(mut values) = prop.value32() {
                    if let (Some(wx), Some(wy), Some(ww), Some(wh)) =
                        (values.next(), values.next(), values.next(), values.next())
                    {
                        let (wx, wy, ww, wh) = (wx as i32, wy as i32, ww as i32, wh as i32);
                        let x0 = mx.max(wx);
                        let y0 = my.max(wy);
                        let x1 = (mx + mw).min(wx + ww);
                        let y1 = (my + mh).min(wy + wh);
                        if x1 - x0 > 200 && y1 - y0 > 150 {
                            area = (x0, y0, x1 - x0, y1 - y0);
                        }
                    }
                }
            }
        }
        let (ax, ay, aw, ah) = area;
        let logical_x = ax as f32 / scale;
        let logical_y = ay as f32 / scale;
        let logical_w = aw as f32 / scale;
        let logical_h = ah as f32 / scale;
        let pos = egui::Pos2::new(
            logical_x + ((logical_w - size[0]) / 2.0).max(0.0),
            logical_y + ((logical_h - size[1]) / 2.0).max(0.0),
        );
        Some(pos)
    }
    #[cfg(windows)]
    {
        let monitors = xcap::Monitor::all().ok()?;
        let (px, py) = crate::platform::cursor_position().unwrap_or((0, 0));
        let monitor = monitors
            .iter()
            .find(|m| {
                let (x, y, w, h) = (
                    m.x().unwrap_or(0),
                    m.y().unwrap_or(0),
                    m.width().unwrap_or(0) as i32,
                    m.height().unwrap_or(0) as i32,
                );
                px >= x && px < x + w && py >= y && py < y + h
            })
            .or_else(|| monitors.iter().find(|m| m.is_primary().unwrap_or(false)))
            .or_else(|| monitors.first())?;
        let scale = monitor
            .scale_factor()
            .ok()
            .filter(|s| (0.5..=5.0).contains(s))
            .unwrap_or(1.0);
        let logical_x = monitor.x().ok()? as f32 / scale;
        let logical_y = monitor.y().ok()? as f32 / scale;
        let logical_w = monitor.width().ok()? as f32 / scale;
        let logical_h = monitor.height().ok()? as f32 / scale;
        Some(egui::Pos2::new(
            logical_x + ((logical_w - size[0]) / 2.0).max(0.0),
            logical_y + ((logical_h - size[1]) / 2.0).max(0.0),
        ))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = size;
        None
    }
}

struct PanelApp {
    rx: Receiver<Control>,
    /// 本次加载所依据的数据目录；面板显示或删除后按最新配置刷新，避免
    /// 读取/删除操作与列表来自不同目录。
    root: PathBuf,
    entries: Vec<Entry>,
    filtered: Vec<usize>,
    selected: usize,
    query: String,
    visible: bool,
    focus_search: bool,
    status: Option<String>,
    preview_id: Option<u64>,
    preview_text: Option<String>,
    preview_text_truncated: bool,
    preview_image: Option<egui::TextureHandle>,
    preview_error: Option<String>,
    ime_snapshot: Option<String>,
    ime_touched: bool,
    composing: bool,
    first_frame: bool,
    x11_taskbar_attempts: u8,
    x11_taskbar_next_retry: Instant,
    previous_active: Option<u32>,
    #[cfg(windows)]
    previous_hwnd: usize,
    /// 面板显示后窗口尚未拿到键盘焦点时的重试（UOS/DDE 对刚映射窗口的
    /// 首次 Focus 常被忽略，必须重发 EWMH `_NET_ACTIVE_WINDOW` 直到 focused）。
    focus_retries_left: u8,
    focus_next_at: Option<Instant>,
    ctx_shared: Arc<Mutex<Option<egui::Context>>>,
}

impl PanelApp {
    fn new(
        rx: Receiver<Control>,
        ctx_shared: Arc<Mutex<Option<egui::Context>>>,
        previous_active: Option<u32>,
    ) -> Self {
        let root = crate::config::clipboard_history_dir();
        let entries = store::load_entries_at(&root).unwrap_or_default();
        let filtered: Vec<usize> = (0..entries.len()).collect();
        let app = Self {
            rx,
            root,
            entries,
            filtered,
            selected: 0,
            query: String::new(),
            visible: true,
            focus_search: true,
            status: None,
            preview_id: None,
            preview_text: None,
            preview_text_truncated: false,
            preview_image: None,
            preview_error: None,
            ime_snapshot: gnome_input_source(),
            ime_touched: false,
            composing: false,
            first_frame: true,
            x11_taskbar_attempts: 0,
            x11_taskbar_next_retry: Instant::now(),
            previous_active,
            #[cfg(windows)]
            previous_hwnd: 0,
            focus_retries_left: 12,
            focus_next_at: Some(Instant::now() + Duration::from_millis(80)),
            ctx_shared,
        };
        spawn_x11_focus_retry();
        app
    }

    fn reload(&mut self) {
        self.root = crate::config::clipboard_history_dir();
        match store::load_entries_at(&self.root) {
            Ok(entries) => self.entries = entries,
            Err(err) => {
                self.status = Some(format!("读取历史失败：{err:#}"));
                self.entries.clear();
            }
        }
        self.refilter();
        self.selected = 0;
        self.preview_id = None;
        self.preview_text = None;
        self.preview_image = None;
        self.preview_error = None;
    }

    fn refilter(&mut self) {
        let needle = self.query.trim().to_lowercase();
        self.filtered = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                if needle.is_empty() {
                    return true;
                }
                match entry.kind {
                    ItemKind::Text => entry.preview.to_lowercase().contains(&needle),
                    ItemKind::Image => {
                        "图片 image".contains(&needle)
                            || entry.preview.to_lowercase().contains(&needle)
                    }
                }
            })
            .map(|(index, _)| index)
            .collect();
        if self.filtered.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.filtered.len() - 1);
        }
    }

    fn selected_entry(&self) -> Option<&Entry> {
        self.filtered
            .get(self.selected)
            .and_then(|&index| self.entries.get(index))
    }

    fn show_panel(&mut self, ctx: &egui::Context) {
        crate::debug_log!("clipboard-panel: show");
        #[cfg(target_os = "linux")]
        if let Some(active) = x11_active_window() {
            self.previous_active = Some(active);
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
            let foreground = unsafe { GetForegroundWindow() };
            if !foreground.is_null() {
                self.previous_hwnd = foreground as usize;
            }
        }
        self.reload();
        self.query.clear();
        self.refilter();
        self.selected = 0;
        self.status = None;
        self.ime_snapshot = gnome_input_source();
        self.ime_touched = false;
        // 每次重新显示后都重新补 skip-taskbar：DDE 映射完成时可能把早先写入的状态清掉。
        #[cfg(target_os = "linux")]
        {
            self.x11_taskbar_attempts = 0;
            self.x11_taskbar_next_retry = Instant::now();
        }
        if let Some(pos) = center_position(PANEL_SIZE) {
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        self.visible = true;
        self.focus_search = true;
        self.focus_retries_left = 12;
        self.focus_next_at = Some(Instant::now() + Duration::from_millis(80));
        spawn_x11_focus_retry();
    }

    fn hide_panel(&mut self, ctx: &egui::Context) {
        if !self.visible {
            return;
        }
        crate::debug_log!("clipboard-panel: hide");
        #[cfg(windows)]
        {
            // Windows 上 `Visible(false)` 后 winit 不再派发重绘，命名事件线程的
            // request_repaint 无法唤醒 update（第二次 Alt+V 没反应）。改为把已映射
            // 窗口移出屏幕并归还前台窗口，保持重绘与事件循环可被唤醒。
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::Pos2::new(
                -10000.0, -10000.0,
            )));
            if self.previous_hwnd != 0 {
                use windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow;
                unsafe {
                    SetForegroundWindow(self.previous_hwnd as _);
                }
                self.previous_hwnd = 0;
            }
        }
        #[cfg(not(windows))]
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            // 隐藏（unmap）后把焦点还给打开面板前的窗口；即使窗口管理器已自动切换，
            // 这条 EWMH 请求也只是重复一次相同目标。
            #[cfg(target_os = "linux")]
            if let Some(previous) = self.previous_active.take() {
                x11_activate_window(previous);
            }
            #[cfg(not(target_os = "linux"))]
            {
                self.previous_active = None;
            }
        }
        self.visible = false;
        if !self.ime_touched {
            restore_gnome_input_source(self.ime_snapshot.as_deref());
        }
    }

    fn copy_selected(&mut self, ctx: &egui::Context) {
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        let bytes = match store::read_blob_at(&self.root, &entry) {
            Ok(bytes) => bytes,
            Err(err) => {
                self.status = Some(format!("读取条目失败：{err:#}"));
                return;
            }
        };
        let result = match entry.kind {
            ItemKind::Text => {
                // 正常条目一定是捕获时写入的合法 UTF-8；直接移动 Vec 免去
                // 50MB 级文本的额外 String 分配与复制，损坏数据才退回 lossy。
                let text = match String::from_utf8(bytes) {
                    Ok(text) => text,
                    Err(err) => {
                        let bytes = err.into_bytes();
                        String::from_utf8_lossy(&bytes).into_owned()
                    }
                };
                crate::clipboard::set_text(&text)
            }
            ItemKind::Image => match image::load_from_memory(&bytes) {
                Ok(img) => crate::clipboard::set_image(&img.to_rgba8()),
                Err(err) => {
                    self.status = Some(format!("图片解码失败：{err}"));
                    return;
                }
            },
        };
        match result {
            Ok(()) => {
                crate::debug_log!(
                    "clipboard-history: 复制历史条目 id={} kind={:?}",
                    entry.id,
                    entry.kind
                );
                self.hide_panel(ctx);
            }
            Err(err) => self.status = Some(format!("写回剪贴板失败：{err:#}")),
        }
    }

    fn delete_selected(&mut self, ctx: &egui::Context) {
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        match store::delete_entry_at(&self.root, entry.id) {
            Ok(true) => {
                self.reload();
                self.status = Some("已删除选中条目".into());
            }
            Ok(false) => self.reload(),
            Err(err) => self.status = Some(format!("删除失败：{err:#}")),
        }
        ctx.request_repaint();
    }

    fn ensure_preview(&mut self, ctx: &egui::Context) {
        let Some(entry) = self.selected_entry().cloned() else {
            self.preview_id = None;
            self.preview_text = None;
            self.preview_image = None;
            self.preview_error = None;
            return;
        };
        if self.preview_id == Some(entry.id) {
            return;
        }
        self.preview_id = Some(entry.id);
        self.preview_text = None;
        self.preview_text_truncated = false;
        self.preview_image = None;
        self.preview_error = None;
        match entry.kind {
            ItemKind::Text => {
                let (bytes, more) = match store::read_blob_prefix_at(
                    &self.root,
                    &entry,
                    TEXT_PREVIEW_MAX_BYTES,
                ) {
                    Ok(result) => result,
                    Err(err) => {
                        self.preview_error = Some(format!("读取内容失败：{err:#}"));
                        return;
                    }
                };
                let text = store::decode_text_prefix(&bytes);
                let mut chars = text.chars();
                let shown: String = chars.by_ref().take(SEARCH_PREVIEW_CHARS).collect();
                // 文件还有后续字节，或已读前缀本身就超过展示上限，都视为截断。
                self.preview_text_truncated = more || chars.next().is_some();
                self.preview_text = Some(shown);
            }
            ItemKind::Image => {
                let bytes = match store::read_blob_at(&self.root, &entry) {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        self.preview_error = Some(format!("读取内容失败：{err:#}"));
                        return;
                    }
                };
                match image::load_from_memory(&bytes) {
                    Ok(img) => {
                        let rgba = img.to_rgba8();
                        let color = egui::ColorImage::from_rgba_unmultiplied(
                            [rgba.width() as usize, rgba.height() as usize],
                            rgba.as_raw(),
                        );
                        self.preview_image = Some(ctx.load_texture(
                            format!("clipboard-preview-{}", entry.id),
                            color,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                    Err(err) => self.preview_error = Some(format!("图片解码失败：{err}")),
                }
            }
        }
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        let (down, up, enter, escape, delete, ctrl_delete, ime_combo) = ctx.input(|i| {
            let ctrl = i.modifiers.ctrl;
            let ctrl_or_super = ctrl || i.modifiers.mac_cmd || i.modifiers.command;
            (
                i.key_pressed(egui::Key::ArrowDown) || (ctrl && i.key_pressed(egui::Key::N)),
                i.key_pressed(egui::Key::ArrowUp) || (ctrl && i.key_pressed(egui::Key::P)),
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Escape),
                i.key_pressed(egui::Key::Delete),
                ctrl && i.key_pressed(egui::Key::Delete),
                i.key_pressed(egui::Key::Space) && ctrl_or_super,
            )
        });
        if ime_combo {
            self.ime_touched = true;
        }
        if escape && !self.composing {
            self.hide_panel(ctx);
            return;
        }
        if !self.visible {
            return;
        }
        if down && !self.filtered.is_empty() {
            self.selected = (self.selected + 1).min(self.filtered.len() - 1);
            ctx.request_repaint();
        }
        if up && !self.filtered.is_empty() {
            self.selected = self.selected.saturating_sub(1);
            ctx.request_repaint();
        }
        if delete && (ctrl_delete || self.query.trim().is_empty()) {
            self.delete_selected(ctx);
        }
        // 输入法正在组合候选词时，回车属于输入法，不能触发复制关闭。
        if enter && !self.composing {
            self.copy_selected(ctx);
        }
    }
}

impl eframe::App for PanelApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Ok(mut guard) = self.ctx_shared.lock() {
            *guard = Some(ctx.clone());
        }
        let mut toggles = 0usize;
        let mut quit = false;
        loop {
            match self.rx.try_recv() {
                Ok(Control::Toggle) => toggles += 1,
                Ok(Control::Quit) => {
                    quit = true;
                    break;
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
        if quit {
            self.hide_panel(ctx);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        for _ in 0..toggles {
            if self.visible {
                self.hide_panel(ctx);
            } else {
                self.show_panel(ctx);
            }
        }

        if !self.visible {
            return;
        }
        if self.first_frame {
            self.first_frame = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        #[cfg(target_os = "linux")]
        if self.x11_taskbar_attempts < 40
            && std::env::var_os("DISPLAY").is_some()
            && Instant::now() >= self.x11_taskbar_next_retry
        {
            self.x11_taskbar_attempts = self.x11_taskbar_attempts.saturating_add(1);
            self.x11_taskbar_next_retry = Instant::now() + Duration::from_millis(500);
            if let Err(err) = skip_taskbar_self() {
                if self.x11_taskbar_attempts == 1 {
                    crate::debug_log!("clipboard-panel: 跳过任务栏请求失败：{err:#}");
                }
            }
        }
        if self.focus_retries_left > 0 {
            // X11 上没有可靠可用的 `viewport.focused`：第二次显示时 winit 可能还保留
            // 上一次的 focused=true，导致重试被提前取消，DDE 未真正切换活动窗口。
            // 以 X11 `_NET_ACTIVE_WINDOW == 本面板窗口` 为准确认焦点。
            let x11 = cfg!(target_os = "linux") && std::env::var_os("DISPLAY").is_some();
            let viewport_focused = ctx.input(|i| i.viewport().focused == Some(true));
            // 先至少发一次 Focus 再接受 focused=true，避免隐藏前的旧状态让重试提前结束。
            let focused_after_focus_command = self.focus_retries_left < 12 && viewport_focused;
            let focus_confirmed = if x11 {
                #[cfg(target_os = "linux")]
                {
                    focused_after_focus_command
                        && matches!(
                            (x11_own_window(), x11_active_window()),
                            (Some(own), Some(active)) if own == active
                        )
                }
                #[cfg(not(target_os = "linux"))]
                {
                    focused_after_focus_command
                }
            } else {
                focused_after_focus_command
            };
            if focus_confirmed {
                self.focus_retries_left = 0;
                self.focus_next_at = None;
                crate::debug_log!("clipboard-panel: 键盘焦点已确认");
            } else if self.focus_next_at.is_some_and(|at| Instant::now() >= at) {
                self.focus_retries_left -= 1;
                self.focus_next_at = Some(Instant::now() + Duration::from_millis(80));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                #[cfg(target_os = "linux")]
                if let Some(window) = x11_own_window() {
                    x11_activate_window(window);
                }
                if self.focus_retries_left == 0 {
                    crate::debug_log!("clipboard-panel: 键盘焦点重试已用尽");
                }
                ctx.request_repaint_after(Duration::from_millis(80));
            } else {
                ctx.request_repaint_after(Duration::from_millis(80));
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_panel(ctx);
            return;
        }
        ctx.input(|input| {
            for event in &input.events {
                match event {
                    egui::Event::Ime(egui::ImeEvent::Preedit(text)) => {
                        self.composing = !text.is_empty();
                    }
                    egui::Event::Ime(egui::ImeEvent::Commit(_))
                    | egui::Event::Ime(egui::ImeEvent::Disabled) => {
                        self.composing = false;
                    }
                    _ => {}
                }
            }
        });
        self.handle_keys(ctx);
        if !self.visible {
            return;
        }

        let prev_selected = self.selected;
        let prev_query = self.query.clone();

        egui::TopBottomPanel::top("clipboard-top")
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .inner_margin(egui::Margin::symmetric(12, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("剪贴板历史");
                    ui.separator();
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.query)
                            .hint_text("搜索文本（支持输入法）")
                            .desired_width(f32::INFINITY),
                    );
                    if self.focus_search {
                        response.request_focus();
                        self.focus_search = false;
                    }
                });
            });

        egui::TopBottomPanel::bottom("clipboard-bottom")
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .inner_margin(egui::Margin::symmetric(12, 6)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "{} 条（显示 {}） · ↑/↓ 选择 · Enter 复制 · Ctrl+Delete 删除 · Esc 关闭",
                        self.entries.len(),
                        self.filtered.len()
                    ));
                    if let Some(status) = &self.status {
                        ui.separator();
                        ui.colored_label(ui.visuals().warn_fg_color, status);
                    }
                });
            });

        let mut choose = false;
        egui::SidePanel::left("clipboard-list")
            .exact_width(LIST_WIDTH)
            .resizable(false)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.filtered.is_empty() {
                            ui.add_space(12.0);
                            ui.weak(if self.entries.is_empty() {
                                "还没有剪贴板历史。复制文字或图片后会出现在这里。"
                            } else {
                                "没有匹配的条目。"
                            });
                            return;
                        }
                        for (pos, &entry_index) in self.filtered.iter().enumerate() {
                            let entry = &self.entries[entry_index];
                            let label = match entry.kind {
                                ItemKind::Text => entry.preview.clone(),
                                ItemKind::Image => {
                                    format!("图片  {}×{}", entry.width, entry.height)
                                }
                            };
                            let selected = pos == self.selected;
                            let response = ui.add(
                                egui::Label::new(egui::RichText::new(label).monospace())
                                    .truncate()
                                    .sense(egui::Sense::click()),
                            );
                            let response = response.interact(egui::Sense::click());
                            if selected {
                                ui.painter().rect_stroke(
                                    response.rect.expand(2.0),
                                    2.0,
                                    ui.visuals().selection.stroke,
                                    egui::StrokeKind::Inside,
                                );
                            }
                            if response.clicked() {
                                self.selected = pos;
                            }
                            if response.double_clicked() {
                                self.selected = pos;
                                choose = true;
                            }
                            ui.add_space(2.0);
                        }
                    });
            });

        if prev_query != self.query {
            self.refilter();
            self.selected = 0;
            self.preview_id = None;
            ctx.request_repaint();
        } else if prev_selected != self.selected && !self.filtered.is_empty() {
            self.selected = self.selected.min(self.filtered.len() - 1);
        }

        self.ensure_preview(ctx);

        egui::CentralPanel::default().show(ctx, |ui| {
            let Some(entry) = self.selected_entry().cloned() else {
                ui.centered_and_justified(|ui| ui.weak("选择左侧条目查看预览"));
                return;
            };
            ui.horizontal(|ui| {
                ui.strong(match entry.kind {
                    ItemKind::Text => "文本预览",
                    ItemKind::Image => "图片预览",
                });
                ui.separator();
                ui.weak(format!(
                    "{} · {}",
                    store::format_size(entry.size),
                    entry.mime
                ));
            });
            ui.separator();
            if let Some(error) = &self.preview_error {
                ui.colored_label(ui.visuals().error_fg_color, error);
                return;
            }
            match entry.kind {
                ItemKind::Text => {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            if let Some(text) = &self.preview_text {
                                ui.add(egui::Label::new(egui::RichText::new(text)).selectable(true));
                                if self.preview_text_truncated {
                                    ui.add_space(6.0);
                                    ui.weak(format!(
                                        "仅预览前 {SEARCH_PREVIEW_CHARS} 个字符；复制会写入完整文本。"
                                    ));
                                }
                            }
                        });
                }
                ItemKind::Image => {
                    if let Some(texture) = &self.preview_image {
                        let avail = ui.available_size();
                        let size = texture.size_vec2();
                        let scale = (avail.x / size.x).min(avail.y / size.y).clamp(0.05, 1.0);
                        ui.centered_and_justified(|ui| {
                            ui.image(egui::load::SizedTexture::new(
                                texture.id(),
                                size * scale,
                            ));
                        });
                    }
                }
            }
        });

        if choose {
            self.copy_selected(ctx);
        }
        // 窗口保持隐藏时不需要重绘；控制线程会通过共享 ctx.request_repaint 唤醒。
        if self.visible {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }
}

/// 在 X11（UOS/DDE、GNOME X11/XWayland）给面板窗口补上跳过任务栏的状态。
///
/// winit 的 `with_taskbar(false)` 只作用于 Windows；UOS 的 DDE 会把普通窗口
/// 放进任务栏。这里按 `_NET_WM_PID` 找到本进程的顶层窗口并发 EWMH 请求，
/// 失败只是仍出现在任务栏，不影响面板功能。
#[cfg(target_os = "linux")]
fn skip_taskbar_self() -> anyhow::Result<bool> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
    use x11rb::wrapper::ConnectionExt as _;
    {
        let (conn, screen_num) = x11rb::connect(None)?;
        let root = conn.setup().roots[screen_num].root;
        let intern = |name: &[u8]| -> anyhow::Result<u32> {
            Ok(conn.intern_atom(false, name)?.reply()?.atom)
        };
        let client_list = intern(b"_NET_CLIENT_LIST")?;
        let pid_atom = intern(b"_NET_WM_PID")?;
        let state_atom = intern(b"_NET_WM_STATE")?;
        let skip_taskbar = intern(b"_NET_WM_STATE_SKIP_TASKBAR")?;
        let skip_pager = intern(b"_NET_WM_STATE_SKIP_PAGER")?;
        let reply = conn
            .get_property(false, root, client_list, AtomEnum::WINDOW, 0, 4096)?
            .reply()?;
        let Some(windows) = reply.value32() else {
            return Ok(false);
        };
        let own_pid = std::process::id();
        let mut found = false;
        for window in windows {
            let pid_reply = conn
                .get_property(false, window, pid_atom, AtomEnum::CARDINAL, 0, 1)?
                .reply()?;
            let pid = pid_reply.value32().and_then(|mut values| values.next());
            if pid != Some(own_pid) {
                continue;
            }
            found = true;
            // 直接写属性让不处理 ClientMessage 的窗口管理器也能读到当前状态。
            let current = conn
                .get_property(false, window, state_atom, AtomEnum::ATOM, 0, 32)?
                .reply()?;
            let mut states: Vec<u32> = current
                .value32()
                .map(|values| values.collect())
                .unwrap_or_default();
            for atom in [skip_taskbar, skip_pager] {
                if !states.contains(&atom) {
                    states.push(atom);
                }
            }
            conn.change_property32(
                x11rb::protocol::xproto::PropMode::REPLACE,
                window,
                state_atom,
                AtomEnum::ATOM,
                &states,
            )?;
            // UOS/DDE 实测：窗口已映射后直接写 `_NET_WM_STATE` 可保留；再发
            // `_NET_WM_STATE` ClientMessage 反而会被 DDE 清空，所以这里只写属性。
            conn.flush()?;
            break;
        }
        Ok(found)
    }
}

#[cfg(target_os = "linux")]
fn x11_own_window() -> Option<u32> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
    let (conn, screen_num) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen_num)?.root;
    let client_list = conn
        .intern_atom(false, b"_NET_CLIENT_LIST")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let pid_atom = conn
        .intern_atom(false, b"_NET_WM_PID")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let reply = conn
        .get_property(false, root, client_list, AtomEnum::WINDOW, 0, 4096)
        .ok()?
        .reply()
        .ok()?;
    let own_pid = std::process::id();
    for window in reply.value32()? {
        let pid_reply = conn
            .get_property(false, window, pid_atom, AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        if pid_reply.value32().and_then(|mut values| values.next()) == Some(own_pid) {
            return Some(window);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn x11_active_window() -> Option<u32> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
    let (conn, screen_num) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen_num)?.root;
    let atom = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let reply = conn
        .get_property(false, root, atom, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    let active = reply
        .value32()?
        .next()
        .filter(|window| *window != x11rb::NONE);
    active
}

#[cfg(target_os = "linux")]
fn x11_activate_window(window: u32) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ClientMessageEvent, ConnectionExt as _, EventMask};
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return;
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return;
    };
    let Ok(cookie) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW") else {
        return;
    };
    let Ok(reply) = cookie.reply() else { return };
    // EWMH：source=2 表示来自 pager/面板类工具，timestamp=CurrentTime。
    let event = ClientMessageEvent::new(32, window, reply.atom, [2u32, 0, 0, 0, 0]);
    let _ = conn.send_event(
        false,
        screen.root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        event,
    );
    // GNOME/Mutter 对 XWayland 窗口常忽略 `_NET_ACTIVE_WINDOW` 与 winit 的 Focus
    // （焦点窃取保护）；直接 XSetInputFocus 才能让键盘真正落到窗口。窗口尚未
    // 映射时返回 BadMatch，由调用方的短促重试兜住。
    use x11rb::protocol::xproto::InputFocus;
    if let Ok(cookie) = conn.set_input_focus(InputFocus::POINTER_ROOT, window, x11rb::CURRENT_TIME)
    {
        let _ = cookie.check();
    }
    let _ = conn.flush();
}

/// 面板显示/首次创建后在独立线程里短促重试 X11 聚焦，不依赖 egui 重绘定时器
/// （失焦窗口在 XWayland/DDE 上的 `request_repaint_after` 可能被拖到约 1 秒后才唤醒）。
#[cfg(not(target_os = "linux"))]
fn spawn_x11_focus_retry() {}

#[cfg(target_os = "linux")]
fn spawn_x11_focus_retry() {
    if std::env::var_os("DISPLAY").is_none() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("pin-tool-panel-focus".into())
        .spawn(|| {
            for _ in 0..25 {
                std::thread::sleep(Duration::from_millis(40));
                let Some(own) = x11_own_window() else {
                    continue;
                };
                x11_activate_window(own);
                if x11_active_window() == Some(own) {
                    crate::debug_log!("clipboard-panel: 焦点线程确认活动窗口");
                    break;
                }
            }
        });
}

#[cfg(target_os = "linux")]
fn gnome_input_source() -> Option<String> {
    if !crate::platform::is_gnome() {
        return None;
    }
    let output = crate::platform::run_command_bounded(
        "gsettings",
        &["get", "org.gnome.desktop.input-sources", "current"],
        Duration::from_secs(1),
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(not(target_os = "linux"))]
fn gnome_input_source() -> Option<String> {
    None
}

#[cfg(not(target_os = "linux"))]
fn restore_gnome_input_source(_snapshot: Option<&str>) {}

#[cfg(target_os = "linux")]
fn restore_gnome_input_source(snapshot: Option<&str>) {
    let Some(snapshot) = snapshot else { return };
    if !crate::platform::is_gnome() {
        return;
    }
    let Some(current) = gnome_input_source() else {
        return;
    };
    if current == snapshot {
        return;
    }
    let _ = crate::platform::run_command_bounded(
        "gsettings",
        &[
            "set",
            "org.gnome.desktop.input-sources",
            "current",
            snapshot,
        ],
        Duration::from_secs(1),
    );
}
