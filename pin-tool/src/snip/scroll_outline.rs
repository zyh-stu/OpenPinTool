//! 滚动截图期间的 Win32 选区描边。
//!
//! egui 的透明子 viewport 在当前 Windows/glow 组合下会得到不透明黑底，
//! 因此这里改用色键透明的分层窗口：窗口内部铺满一个专用颜色，系统只把
//! 该颜色去掉，再在四周绘制描边。窗口带 `WS_EX_TRANSPARENT` 和
//! `WS_EX_NOACTIVATE`，不会拦截鼠标或抢走目标窗口焦点。

use anyhow::{bail, Context, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, UpdateWindow, HBRUSH, HDC,
    PAINTSTRUCT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    PostMessageW, PostQuitMessage, RegisterClassW, SetLayeredWindowAttributes,
    SetWindowDisplayAffinity, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, HTTRANSPARENT,
    HWND_TOPMOST, LWA_COLORKEY, MSG, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE,
    WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

/// 纯洋红在实际页面和黑白描边中都不会出现，适合作为色键。
const KEY_COLOR: COLORREF = 0x00ff_00ff;
const OUTER_BORDER: i32 = 3;
const INNER_BORDER: i32 = 1;
/// 描边整体画在选区外侧，确保抓屏矩形内部没有窗口覆盖。
const OUTLINE_MARGIN: i32 = OUTER_BORDER + INNER_BORDER;

/// 一次滚动采样里建窗最多尝试的次数（首次 + 一次重试）。
///
/// 建窗失败基本都是环境性的（窗口站/桌面权限、资源耗尽），逐帧重试只会反复
/// spawn 线程并拖慢 UI；保留一次重试足以覆盖偶发失败。
pub(crate) const MAX_ATTEMPTS: u8 = 2;
/// 两次尝试之间的退避：失败后立刻重试往往撞上同一个瞬时状态。
pub(crate) const RETRY_BACKOFF: Duration = Duration::from_millis(500);
/// Drop 时等待窗口线程退出的上限；超时就 detach，绝不让 UI 线程无限阻塞。
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
/// 有界等待的轮询间隔：兼顾及时回收与不空转烧 CPU。
const SHUTDOWN_POLL: Duration = Duration::from_millis(5);

/// 是否还应该发起（或重试）一次建窗。
///
/// `failures` 是本次采样已经失败的次数，`since_last_failure` 是距最近一次
/// 失败的时间。`None` 表示没有失败记录（即首次尝试）。抽成纯函数是为了能在
/// 无窗口环境下单测退避策略——Win32 建窗本身无法在单测里伪造。
pub(crate) fn retry_allowed(failures: u8, since_last_failure: Option<Duration>) -> bool {
    if failures == 0 {
        return true;
    }
    if failures >= MAX_ATTEMPTS {
        return false;
    }
    since_last_failure.is_none_or(|elapsed| elapsed >= RETRY_BACKOFF)
}

/// 有界等待线程结束；超时则把句柄交还给调用方（drop 即 detach）。
///
/// `JoinHandle::join` 没有超时，窗口线程卡在驱动/系统调用里时会把 UI 线程一起
/// 冻住，所以这里只能轮询 `is_finished()`。
fn join_within(
    thread: JoinHandle<()>,
    timeout: Duration,
) -> std::result::Result<(), JoinHandle<()>> {
    let started = Instant::now();
    loop {
        if thread.is_finished() {
            let _ = thread.join();
            return Ok(());
        }
        if started.elapsed() >= timeout {
            return Err(thread);
        }
        thread::sleep(SHUTDOWN_POLL);
    }
}

/// 建窗线程当前的进度。
pub(crate) enum OutlinePoll {
    /// 还在建窗；调用方稍后再问，不要在这里等待。
    Pending,
    /// 窗口已就绪。
    Ready,
    /// 建窗失败（附带原因），本次尝试已结束。
    Failed(String),
}

/// 保有描边窗口及其消息循环线程；离开作用域时自动关闭。
pub struct ScrollOutline {
    /// 窗口句柄；0 表示建窗结果还没回来。
    hwnd: isize,
    /// 建窗结果通道；拿到结果后置空。
    rx: Option<mpsc::Receiver<std::result::Result<isize, String>>>,
    thread: Option<JoinHandle<()>>,
    /// UI 已放弃这次描边时置位：worker 若在此之后才建好窗口，会自己关掉它。
    cancelled: Arc<AtomicBool>,
}

impl ScrollOutline {
    /// 在物理屏幕坐标上创建描边。坐标必须和抓屏区域使用同一套像素单位。
    ///
    /// 这里只负责 spawn，不等建窗结果：建窗可能耗时或有系统调用卡住，而调用方
    /// 是 UI 线程。进度用 [`ScrollOutline::poll`] 在后续帧里非阻塞地收。
    pub fn show(x: i32, y: i32, width: u32, height: u32) -> Result<Self> {
        let width = width.max(1).min(i32::MAX as u32) as i32;
        let height = height.max(1).min(i32::MAX as u32) as i32;
        let (tx, rx) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let thread = thread::Builder::new()
            .name("pin-tool-scroll-outline".into())
            .spawn(
                move || match unsafe { create_window(x, y, width, height) } {
                    Ok(hwnd) => {
                        if worker_cancelled.load(Ordering::Acquire) {
                            // 调用方已经放弃（会话结束/建窗等待被跳过）。此时没人持有
                            // hwnd，必须自己投递关闭并跑消息循环，否则置顶窗口会一直
                            // 留在屏幕上直到进程退出。
                            unsafe {
                                let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
                            }
                        } else {
                            let delivered = tx.send(Ok(hwnd as isize)).is_ok();
                            // 发送后再确认一次取消位：调用方的 Drop 可能正好发生在
                            // 「检查取消位」与「send」之间。send 失败说明接收端已经
                            // 关闭；取消位置位说明 UI 已放弃这次描边但还没拿到句柄。
                            // 两种情况都必须由 worker 自己关窗。
                            if !delivered || worker_cancelled.load(Ordering::Acquire) {
                                unsafe {
                                    let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
                                }
                            }
                        }
                        // 无论是否已放弃，都要进消息循环处理 WM_CLOSE → DestroyWindow。
                        unsafe { message_loop() };
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err.to_string()));
                    }
                },
            )
            .context("无法创建滚动描边线程")?;

        Ok(Self {
            hwnd: 0,
            rx: Some(rx),
            thread: Some(thread),
            cancelled,
        })
    }

    /// 非阻塞地收取建窗结果；UI 线程每帧调用，不等待。
    pub(crate) fn poll(&mut self) -> OutlinePoll {
        if self.hwnd != 0 {
            return OutlinePoll::Ready;
        }
        let Some(rx) = self.rx.as_ref() else {
            // 结果已经被取走（正常路径不会走到这里）。
            return OutlinePoll::Failed("描边窗口线程已退出".to_string());
        };
        match rx.try_recv() {
            Ok(Ok(hwnd)) => {
                self.hwnd = hwnd;
                self.rx = None;
                OutlinePoll::Ready
            }
            Ok(Err(err)) => {
                self.rx = None;
                self.reap();
                OutlinePoll::Failed(err)
            }
            Err(TryRecvError::Empty) => OutlinePoll::Pending,
            Err(TryRecvError::Disconnected) => {
                // 发送端已 drop：线程 panic 或提前退出，没有可用的窗口。
                self.rx = None;
                self.reap();
                OutlinePoll::Failed("描边窗口线程意外退出".to_string())
            }
        }
    }

    /// 回收已经发完结果的 worker；仍然有界，避免异常路径拖住 UI。
    fn reap(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = join_within(thread, SHUTDOWN_TIMEOUT);
        }
    }
}

impl Drop for ScrollOutline {
    fn drop(&mut self) {
        // 先置取消位：即使窗口此刻还在创建中，worker 建好后会自己关闭，
        // 不会留下一个没人持有句柄的置顶窗口。
        self.cancelled.store(true, Ordering::Release);
        // 结果可能已经投递到通道里：取出来主动关闭。
        if self.hwnd == 0 {
            if let Some(rx) = self.rx.take() {
                if let Ok(Ok(hwnd)) = rx.try_recv() {
                    self.hwnd = hwnd;
                }
            }
        }
        if self.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(self.hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
        let Some(thread) = self.thread.take() else {
            return;
        };
        // 有界等待：窗口线程可能卡在系统调用里，UI 线程不能无限阻塞。
        // 超时就 detach（JoinHandle 被 drop），由系统在进程退出时回收。
        if join_within(thread, SHUTDOWN_TIMEOUT).is_err() {
            crate::debug_log!(
                "scroll: 描边窗口线程未在 {:?} 内退出，已放弃等待",
                SHUTDOWN_TIMEOUT
            );
        }
    }
}

unsafe fn create_window(x: i32, y: i32, width: i32, height: i32) -> Result<HWND> {
    // 类名和窗口标题必须活到 RegisterClassW / CreateWindowExW 返回；
    // 系统注册后会复制类名，因此局部缓冲区在这里已经足够。
    let class_name: Vec<u16> = "pin-tool-scroll-outline\0".encode_utf16().collect();
    let title: Vec<u16> = "pin-tool-scroll-outline\0".encode_utf16().collect();
    let instance = GetModuleHandleW(std::ptr::null());
    if instance.is_null() {
        bail!("无法取得当前模块句柄");
    }

    let window_class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: class_name.as_ptr(),
        ..Default::default()
    };
    if RegisterClassW(&window_class) == 0 {
        // 同一进程重复滚动截图时类已经存在，这不是失败。
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(1410) {
            return Err(err).context("注册滚动描边窗口类失败");
        }
    }

    let ex_style =
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE;
    // 窗口向选区外扩 4px，边框本身落在抓取范围之外；即使 BitBlt 包含
    // 分层窗口，采样帧的选区内部也不会出现固定边框。
    let window_x = x.saturating_sub(OUTLINE_MARGIN);
    let window_y = y.saturating_sub(OUTLINE_MARGIN);
    let window_width = width.saturating_add(OUTLINE_MARGIN * 2);
    let window_height = height.saturating_add(OUTLINE_MARGIN * 2);
    let hwnd = CreateWindowExW(
        ex_style,
        class_name.as_ptr(),
        title.as_ptr(),
        WS_POPUP,
        window_x,
        window_y,
        window_width,
        window_height,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        instance,
        std::ptr::null(),
    );
    if hwnd.is_null() {
        return Err(std::io::Error::last_os_error()).context("创建滚动描边窗口失败");
    }

    // 先设置色键再显示，避免窗口在首帧短暂铺出一块黑色。
    if SetLayeredWindowAttributes(hwnd, KEY_COLOR, 255, LWA_COLORKEY) == 0 {
        let err = std::io::Error::last_os_error();
        DestroyWindow(hwnd);
        return Err(err).context("设置滚动描边透明色失败");
    }
    // Windows 10 2004+ 支持把窗口排除在 BitBlt / WGC 之外。旧系统调用
    // 会失败，但边框已经位于选区外，不影响截图匹配。
    SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    UpdateWindow(hwnd);
    // 保留显式置顶调用：部分 shell 在窗口创建后会重新排列全屏窗口。
    windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        window_x,
        window_y,
        window_width,
        window_height,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    Ok(hwnd)
}

unsafe fn message_loop() {
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        // 背景由 WM_PAINT 用色键填满，禁止系统再擦成默认黑色。
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint(hwnd);
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn paint(hwnd: HWND) {
    let mut paint = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut paint);
    if hdc.is_null() {
        return;
    }

    let mut client = RECT::default();
    if GetClientRect(hwnd, &mut client) != 0 {
        paint_border(hdc, &client);
    }
    EndPaint(hwnd, &paint);
}

unsafe fn paint_border(hdc: HDC, client: &RECT) {
    let key = CreateSolidBrush(KEY_COLOR);
    let black = CreateSolidBrush(0x0000_0000);
    let white = CreateSolidBrush(0x00ff_ffff);
    if key.is_null() || black.is_null() || white.is_null() {
        for brush in [key, black, white] {
            if !brush.is_null() {
                DeleteObject(brush);
            }
        }
        return;
    }

    fill(hdc, client, key);
    let inner = RECT {
        left: client.left + OUTER_BORDER,
        top: client.top + OUTER_BORDER,
        right: client.right - OUTER_BORDER,
        bottom: client.bottom - OUTER_BORDER,
    };
    frame(hdc, client, OUTER_BORDER, black);
    frame(hdc, &inner, INNER_BORDER, white);

    for brush in [key, black, white] {
        DeleteObject(brush);
    }
}

unsafe fn fill(hdc: HDC, rect: &RECT, brush: HBRUSH) {
    FillRect(hdc, rect, brush);
}

/// 只填充矩形四周的 `width` 像素，中间保留色键透明。
unsafe fn frame(hdc: HDC, rect: &RECT, width: i32, brush: HBRUSH) {
    if width <= 0 || rect.right <= rect.left || rect.bottom <= rect.top {
        return;
    }
    let width = width.min((rect.right - rect.left).max(1) / 2);
    fill(
        hdc,
        &RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: (rect.top + width).min(rect.bottom),
        },
        brush,
    );
    fill(
        hdc,
        &RECT {
            left: rect.left,
            top: (rect.bottom - width).max(rect.top),
            right: rect.right,
            bottom: rect.bottom,
        },
        brush,
    );
    fill(
        hdc,
        &RECT {
            left: rect.left,
            top: (rect.top + width).min(rect.bottom),
            right: (rect.left + width).min(rect.right),
            bottom: (rect.bottom - width).max(rect.top),
        },
        brush,
    );
    fill(
        hdc,
        &RECT {
            left: (rect.right - width).max(rect.left),
            top: (rect.top + width).min(rect.bottom),
            right: rect.right,
            bottom: (rect.bottom - width).max(rect.top),
        },
        brush,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn first_attempt_is_always_allowed() {
        assert!(retry_allowed(0, None));
        assert!(retry_allowed(0, Some(Duration::ZERO)));
    }

    #[test]
    fn retry_waits_for_backoff_then_stops_after_max_attempts() {
        // 第一次失败后要等满退避时间才允许重试。
        assert!(!retry_allowed(1, Some(Duration::ZERO)));
        assert!(!retry_allowed(
            1,
            Some(RETRY_BACKOFF - Duration::from_millis(1))
        ));
        assert!(retry_allowed(1, Some(RETRY_BACKOFF)));
        // 达到上限后即使退避很久也不再尝试，避免整场采样反复建窗。
        assert!(!retry_allowed(MAX_ATTEMPTS, Some(RETRY_BACKOFF * 10)));
        assert!(!retry_allowed(MAX_ATTEMPTS + 1, None));
    }

    #[test]
    fn join_within_reaps_finished_thread() {
        let thread = thread::spawn(|| {});
        assert!(join_within(thread, Duration::from_millis(500)).is_ok());
    }

    #[test]
    fn join_within_detaches_blocked_thread() {
        // 模拟卡在系统调用里的窗口线程：只有测试放行才会退出。
        let (tx, rx) = mpsc::channel::<()>();
        let thread = thread::spawn(move || {
            let _ = rx.recv();
        });
        let stuck = join_within(thread, Duration::from_millis(50));
        assert!(stuck.is_err(), "阻塞线程必须超时并 detach");
        drop(tx);
        drop(stuck);
    }
}
