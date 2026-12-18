//! Windows 贴图/菜单窗口样式修正：工具窗口、popup 样式、非激活菜单与消息日志。
//!
//! 这些函数都通过窗口标题定位本进程的窗口；`PIN_WINDOW_TITLE` 仍由
//! `pin::mod` 定义（窗口创建时也用它），`MENU_WINDOW_TITLE` 由 `pin::menu` 提供。

use super::super::{MENU_WINDOW_TITLE, PIN_WINDOW_TITLE};

/// Windows 下把贴图窗口标记为工具窗口。
///
/// winit 的 `skip_taskbar` 只调用 `ITaskbarList::DeleteTab`，Explorer 重启或
/// Alt+Tab 仍可能把窗口算进去；`WS_EX_TOOLWINDOW` 才是持久做法。
/// eframe 不暴露 winit 的 `WindowAttributesExtWindows`，所以窗口创建后按 PID
/// 找到本进程的可见顶层窗口，直接修改扩展样式。
pub(crate) fn apply_tool_window_style() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, SWP_FRAMECHANGED,
        SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
    };

    let Some(hwnd) = find_pin_window() else {
        return false;
    };
    // SAFETY: hwnd 是 `find_pin_window` 刚枚举到的本进程顶层窗口，整段是同步调用、
    // 期间不投递消息，句柄不会在本函数返回前失效。样式值 0 本身可能是合法样式，
    // 所以这里不靠 `GetWindowLongPtrW` 的返回值判断错误（那需要先 `SetLastError(0)`
    // 再读 `GetLastError`，而本函数只做位运算，失败由后续 `SetWindowPos` 兜底）。
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let updated = (style & !(WS_EX_APPWINDOW as isize)) | (WS_EX_TOOLWINDOW as isize);
        if updated != style {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, updated);
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
            );
        }
    }
    true
}

/// 贴图窗口样式子类化：winit 每次重设窗口标志都会把 `WS_CAPTION` 加回来
/// （`SetWindowLong(GWL_STYLE)`），DWM 随即又按标准标题栏合成窗口，激活/失活
/// 时闪白带。`WM_STYLECHANGING` 允许在样式生效前修改 `STYLESTRUCT.styleNew`，
/// 在这里把每次写入的样式都改写回 `WS_POPUP`，窗口从创建到运行始终没有标题栏位。
///
/// 为什么不只在 `HCBT_CREATEWND` 改一次：winit 创建后立即 `set_visible` 等操作
/// 会重新套用它自己缓存的 flags（实测最终 style 又变回 `0x16CF0000`）。
static PIN_STYLE_ORIG_PROC: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

unsafe extern "system" fn pin_style_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, GWL_STYLE, STYLESTRUCT, WM_ACTIVATE, WM_NCACTIVATE, WM_NCLBUTTONDOWN,
        WM_NCLBUTTONUP, WM_NCPAINT, WM_SHOWWINDOW, WM_STYLECHANGING, WM_WINDOWPOSCHANGED, WNDPROC,
    };

    if crate::config::debug_enabled() {
        match msg {
            WM_ACTIVATE | WM_NCACTIVATE | WM_NCLBUTTONDOWN | WM_NCLBUTTONUP | WM_SHOWWINDOW
            | WM_STYLECHANGING | WM_WINDOWPOSCHANGED => {
                crate::debug_log!("pinmsg: msg={msg:#06x} wparam={wparam:#x} lparam={lparam:#x}");
            }
            _ => {}
        }
    }

    // 窗口没有任何非客户区（真正的 WS_POPUP），但系统在真实点击造成的
    // 激活/失活切换里仍会在窗口左上角画一条带窗口标题的经典标题栏，覆盖在
    // 客户区上；egui 下一帧重绘就把它盖掉，肉眼看到的就是「闪一下窗口框」。
    // 实测：客户端矩形不变（`ClientToScreen` 原点不动），样式始终是
    // `0x96000000`（无 WS_CAPTION），只有失活瞬间多出这条标题栏。
    //
    // 按 Win32 约定压住它：`WM_NCACTIVATE` 的 lParam 传 -1 让 DefWindowProc
    // 不重绘非客户区，返回 TRUE 告诉系统“框已画好”；`WM_NCPAINT` 直接吃掉。
    // 焦点事件仍由 winit 的窗口过程按 wparam 处理，不受影响。
    if msg == WM_NCACTIVATE {
        let orig = PIN_STYLE_ORIG_PROC.load(std::sync::atomic::Ordering::Relaxed);
        // SAFETY: `orig` 是安装子类化时 `SetWindowLongPtrW` 返回的原窗口过程，非 0
        // 且在本进程存活期间持续有效（返回 0 的失败情况已在安装处放弃）；hwnd 与
        // 其余参数由系统随消息投递，只在本回调期间有效。返回值故意丢弃：本消息
        // 已由下面统一返回 TRUE。
        unsafe {
            CallWindowProcW(
                std::mem::transmute::<isize, WNDPROC>(orig),
                hwnd,
                msg,
                wparam,
                -1,
            );
        }
        return 1;
    }
    if msg == WM_NCPAINT {
        return 0;
    }

    // 只改普通样式；GWLP_WNDPROC 自身的变更不会走到这里。
    if msg == WM_STYLECHANGING && wparam as i32 == GWL_STYLE && lparam != 0 {
        // SAFETY: 系统在 WM_STYLECHANGING 里把 lParam 指向可写的 `STYLESTRUCT`，
        // 指针只在处理本条消息期间有效；上面的 `lparam != 0` 已排除空指针，读写都在
        // 同一消息处理内完成，不跨帧保存。
        let change = lparam as *mut STYLESTRUCT;
        let requested = unsafe { (*change).styleNew };
        let fixed = popup_window_style(requested);
        if fixed != requested {
            unsafe { (*change).styleNew = fixed };
        }
    }
    let orig = PIN_STYLE_ORIG_PROC.load(std::sync::atomic::Ordering::Relaxed);
    // SAFETY: 与 WM_NCACTIVATE 分支相同：`orig` 是安装时保存的有效窗口过程，
    // hwnd 与消息参数来自系统投递，生命周期限于本回调；返回值原样透传给系统。
    unsafe {
        CallWindowProcW(
            std::mem::transmute::<isize, WNDPROC>(orig),
            hwnd,
            msg,
            wparam,
            lparam,
        )
    }
}

/// 把窗口当前样式立刻改成 [`popup_window_style`] 的结果并刷新非客户区。
fn force_popup_style(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetWindowLongPtrW, SetWindowPos, GWL_STYLE, SWP_FRAMECHANGED,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    };

    // SAFETY: hwnd 由 `install_pin_popup_style` / `install_menu_noactivate` 传入，
    // 都是本进程刚创建、仍存活的 viewport 窗口。`GetWindowLongPtrW` 返回 0 既可能是
    // 样式值也可能是失败，这里不区分：后面按位运算后若没变化就直接返回。
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    let fixed = popup_window_style(style);
    if fixed == style {
        return;
    }
    // SAFETY: 同上，hwnd 在本函数返回前有效；`fixed` 只是 `style` 的位运算结果，
    // 不会引入越界值。返回值不判错：这是尽力而为的样式修正，失败时窗口仍可用。
    unsafe {
        SetWindowLongPtrW(hwnd, GWL_STYLE, fixed as isize);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}

/// 给贴图窗口装上 [`pin_style_proc`] 并立即去掉标题栏位。返回是否装上。
pub(crate) fn install_pin_popup_style(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_WNDPROC};

    if PIN_STYLE_ORIG_PROC.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        return true;
    }
    let new_proc = pin_style_proc as *const () as usize as isize;
    // SAFETY: hwnd 是本进程的贴图 viewport 窗口；`pin_style_proc` 声明为
    // `extern "system"` 且参数/返回类型与 `WNDPROC` 一致，指针只交给同进程窗口。
    // 返回 0 表示设置失败（或没有原过程），此时直接返回，不把无效指针存进原子变量。
    let old = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, new_proc) };
    if old == 0 {
        return false;
    }
    PIN_STYLE_ORIG_PROC.store(old, std::sync::atomic::Ordering::Relaxed);
    force_popup_style(hwnd);
    disable_dwm_frame(hwnd);
    true
}

/// 关掉 Windows 11 给顶层窗口画的 1px 边框和圆角。
///
/// `WS_POPUP` 只是去掉了标题栏，DWM 仍会给顶层窗口画一圈边框（激活态是强调色），
/// 贴图这种“像素级内容”窗口上它会在激活/失活切换时表现为闪一下细框。边框颜色
/// 设成 `DWMWA_COLOR_NONE`、圆角设成 `DONOTROUND` 后 DWM 不再画这两样。
fn disable_dwm_frame(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_BORDER_COLOR, DWMWA_NCRENDERING_POLICY,
        DWMWA_TRANSITIONS_FORCEDISABLED, DWMWA_WINDOW_CORNER_PREFERENCE,
    };

    // Win11 22H2 之前部分属性会返回失败码：这里不读 `GetLastError`、也不按返回码
    // 分支，失败等价于「系统原本就不画圆角/边框」，可以安全忽略。
    const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
    const DWMWCP_DONOTROUND: i32 = 1;
    // SAFETY: hwnd 由调用方传入（`install_pin_popup_style` / `install_menu_noactivate`），
    // 都是本进程刚创建、调用期间仍存活的窗口；四个属性值都是本栈帧的局部变量，
    // 指针只在同步调用期间有效。
    unsafe {
        let none = DWMWA_COLOR_NONE;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            &none as *const u32 as *const core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let corner = DWMWCP_DONOTROUND;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &corner as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        // 激活切换时 DWM/系统会在窗口左上角补画一条带标题的经典标题栏
        // （见 `pin_style_proc` 里的说明）。关掉该窗口的非客户区渲染与
        // DWM 过渡动画，避免这条标题栏在切换帧里露出来。
        let policy = DWMNCRP_DISABLED;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY as u32,
            &policy as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        let no_transitions: i32 = 1;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED as u32,
            &no_transitions as *const i32 as *const core::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

/// 菜单窗口「永不激活」子类化钩子。
///
/// 点击菜单窗口会把它变成前台窗口，贴图随即收到 `WM_NCACTIVATE(0)`；DWM 在
/// 激活切换的过渡帧里按标准标题栏合成贴图，顶部闪出几帧白带（见
/// `docs/pitfalls.md` 11.21）。`ViewportBuilder::with_active(false)` 只影响创建
/// 时的 `SW_SHOWNOACTIVATE`，之后的点击仍会激活窗口；`WS_EX_NOACTIVATE` 实测
/// 只在创建时设置才生效（创建后再改样式无效，对照实验里 `NCACTIVATE(0)` 照旧），
/// eframe 又不暴露窗口创建属性。可用的入口是拦 `WM_MOUSEACTIVATE` 返回
/// `MA_NOACTIVATE`：窗口不被激活，但鼠标消息照常投递，菜单项点击不受影响。
/// 贴图因此一直保持焦点，Esc 关菜单等键盘交互继续由贴图窗口处理。
static MENU_NOACTIVATE_ORIG_PROC: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(0);

unsafe extern "system" fn menu_noactivate_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, GWL_STYLE, MA_NOACTIVATE, STYLESTRUCT, WM_MOUSEACTIVATE, WM_STYLECHANGING,
    };

    if msg == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE as isize;
    }
    // 菜单窗口同样不能带标题栏位：winit 重设 flags 时会把 `WS_CAPTION` 加回来，
    // DWM 随后按标准边框合成，激活切换时闪白带。
    if msg == WM_STYLECHANGING && wparam as i32 == GWL_STYLE && lparam != 0 {
        // SAFETY: 系统在 WM_STYLECHANGING 里把 lParam 指向可写的 `STYLESTRUCT`，
        // 指针只在处理本条消息期间有效；`lparam != 0` 已排除空指针，读写都在同一
        // 消息处理内完成。
        let change = lparam as *mut STYLESTRUCT;
        let requested = unsafe { (*change).styleNew };
        let fixed = popup_window_style(requested);
        if fixed != requested {
            unsafe { (*change).styleNew = fixed };
        }
    }
    let orig = MENU_NOACTIVATE_ORIG_PROC.load(std::sync::atomic::Ordering::Relaxed);
    // SAFETY: `orig` 是 `install_menu_noactivate` 保存的原窗口过程，非 0 且在本进程
    // 存活期间有效；hwnd 与参数由系统投递，只在本回调期间有效，返回码原样透传。
    unsafe {
        CallWindowProcW(
            std::mem::transmute::<isize, windows_sys::Win32::UI::WindowsAndMessaging::WNDPROC>(
                orig,
            ),
            hwnd,
            msg,
            wparam,
            lparam,
        )
    }
}

/// 给菜单窗口装上 [`menu_noactivate_proc`]。返回是否装上；调用方每帧重试到成功。
pub(crate) fn install_menu_noactivate(hwnd: windows_sys::Win32::Foundation::HWND) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_WNDPROC};

    let new_proc = menu_noactivate_proc as *const () as usize as isize;
    // SAFETY: hwnd 是本进程的菜单 viewport 窗口；`menu_noactivate_proc` 是
    // `extern "system"`、签名与 `WNDPROC` 一致，只挂到同进程窗口上。返回 0 视为
    // 失败并直接返回，避免保存 0 之后再 `transmute` 成函数指针调用。
    let old = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, new_proc) };
    if old == 0 {
        return false;
    }
    MENU_NOACTIVATE_ORIG_PROC.store(old, std::sync::atomic::Ordering::Relaxed);
    force_popup_style(hwnd);
    disable_dwm_frame(hwnd);
    true
}

/// 找到本进程的菜单 viewport 窗口（按标题 [`MENU_WINDOW_TITLE`]）。
///
/// 菜单窗口创建时是隐藏的（`painted` 之前 `with_visible(false)`），所以这里
/// 不看 `IsWindowVisible`：标题在创建时就已设置，够用来定位。
pub(crate) fn find_menu_window() -> Option<windows_sys::Win32::Foundation::HWND> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId,
    };

    struct Search {
        pid: u32,
        found: HWND,
    }

    unsafe extern "system" fn find_window(hwnd: HWND, lparam: LPARAM) -> i32 {
        // SAFETY（调用方契约）：`lparam` 是 `find_menu_window` 里的 `&mut Search`，
        // `EnumWindows` 在本线程同步枚举、返回前完成所有回调，指针不会悬垂；回调
        // 期间也没有第二份可变引用。
        let search = &mut *(lparam as *mut Search);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != search.pid {
            return 1;
        }
        let mut title = [0u16; 64];
        let len = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        if len <= 0 {
            return 1;
        }
        if String::from_utf16_lossy(&title[..len as usize]) == MENU_WINDOW_TITLE {
            search.found = hwnd;
            return 0;
        }
        1
    }

    let mut search = Search {
        pid: std::process::id(),
        found: std::ptr::null_mut(),
    };
    // SAFETY: `search` 是栈上局部变量，`EnumWindows` 同步枚举并在返回前调用完回调，
    // 所以转成 LPARAM 的 `&mut` 不会活过它；回调里也按同一类型转回。返回 0（枚举失败）
    // 不单独处理：`found` 保持空指针，等价于「没找到」。
    unsafe {
        EnumWindows(Some(find_window), &mut search as *mut Search as LPARAM);
    }
    (!search.found.is_null()).then_some(search.found)
}

/// 调试插桩（`PIN_TOOL_PIN_MSGLOG=1` 开启）：给贴图窗口挂一个子类化消息钩子，
/// 把与非客户区/窗口几何相关的消息流写进调试日志。用于定位“洞穿透模式下
/// 右键闪现原生窗口框”这类与 DWM / WM_NCCALCSIZE 相关、肉眼难以稳定观察
/// 的问题；不属于产品行为，验收时保持该环境变量关闭即可。
static PIN_MSGLOG_ORIG_PROC: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

unsafe extern "system" fn pin_msglog_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, SWP_FRAMECHANGED, WINDOWPOS, WM_NCACTIVATE, WM_NCCALCSIZE, WM_NCPAINT,
        WM_STYLECHANGED, WM_STYLECHANGING, WM_WINDOWPOSCHANGED, WM_WINDOWPOSCHANGING,
    };

    let orig = PIN_MSGLOG_ORIG_PROC.load(std::sync::atomic::Ordering::Relaxed);
    // SAFETY: `orig` 只在 `install_pin_msglog` 里 `SetWindowLongPtrW` 返回非 0 时写入，
    // 是有效的原窗口过程；hwnd 与参数来自系统投递，只在本回调期间有效；返回值原样
    // 交给系统，不做任何解释。
    let ret = unsafe {
        CallWindowProcW(
            std::mem::transmute::<usize, windows_sys::Win32::UI::WindowsAndMessaging::WNDPROC>(
                orig,
            ),
            hwnd,
            msg,
            wparam,
            lparam,
        )
    };
    match msg {
        WM_NCCALCSIZE => {
            crate::debug_log!("pinmsg: NCCALCSIZE wparam={wparam} ret={ret}");
        }
        WM_NCACTIVATE => {
            crate::debug_log!("pinmsg: NCACTIVATE wparam={wparam} ret={ret}");
        }
        WM_NCPAINT => {
            crate::debug_log!("pinmsg: NCPAINT wparam={wparam}");
        }
        WM_STYLECHANGED | WM_STYLECHANGING => {
            crate::debug_log!("pinmsg: STYLE msg={msg} wparam={wparam} lparam={lparam}");
        }
        WM_WINDOWPOSCHANGED | WM_WINDOWPOSCHANGING => {
            // SAFETY: 系统保证这两条消息的 lParam 指向有效的 `WINDOWPOS`；只在本次
            // 消息处理中借用，不把引用存进任何长期结构。
            let wp = unsafe { &*(lparam as *const WINDOWPOS) };
            crate::debug_log!(
                "pinmsg: WINDOWPOS msg={msg} x={} y={} cx={} cy={} flags=0x{:X}{}",
                wp.x,
                wp.y,
                wp.cx,
                wp.cy,
                wp.flags,
                if wp.flags & SWP_FRAMECHANGED != 0 {
                    " FRAMECHANGED"
                } else {
                    ""
                }
            );
        }
        _ => {}
    }
    ret
}

/// 安装消息钩子（见 [`pin_msglog_proc`]）。失败静默：这只是诊断插桩。
pub(crate) fn install_pin_msglog(hwnd: windows_sys::Win32::Foundation::HWND) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowLongPtrW, GWLP_WNDPROC};

    let new_proc = pin_msglog_proc as *const () as usize as isize;
    // SAFETY: hwnd 来自 `find_pin_window`，是本进程存活的贴图窗口；`pin_msglog_proc`
    // 是 `extern "system"`、签名与 `WNDPROC` 一致。返回 0 视为失败并静默跳过，
    // 不保存无效过程指针（诊断插桩失败不影响产品行为）。
    let old = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, new_proc) };
    if old != 0 {
        PIN_MSGLOG_ORIG_PROC.store(old as usize, std::sync::atomic::Ordering::Relaxed);
        crate::debug_log!("pinmsg: installed on {hwnd:?}");
    }
}

/// 找到本进程的贴图窗口。
///
/// 进程里还有 winit 的隐藏消息窗口和右键菜单 viewport：前者不可见，后者可见
/// 且带标题。优先只认标题等于 [`PIN_WINDOW_TITLE`] 的窗口；万一标题读取失败
/// （或将来改了主窗口标题），再退回“本进程第一个带标题的可见顶层窗口”，
/// 但 [`MENU_WINDOW_TITLE`] 永远排除——否则主窗口句柄失效时区域会挖在菜单上。
pub(crate) fn find_pin_window() -> Option<windows_sys::Win32::Foundation::HWND> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    };

    struct Search {
        pid: u32,
        /// 标题就是贴图主窗口：最优结果，命中后立即停止枚举。
        exact: HWND,
        /// 其它带标题的可见窗口：只在没有 exact 时兜底。
        fallback: HWND,
    }

    unsafe extern "system" fn find_window(hwnd: HWND, lparam: LPARAM) -> i32 {
        // SAFETY（调用方契约）：`lparam` 指向 `find_pin_window` 栈上的 `&mut Search`，
        // `EnumWindows` 同步调用、返回前结束所有回调，指针不会悬垂，也不存在别名。
        let search = &mut *(lparam as *mut Search);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != search.pid || IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        // 菜单标题最长 17 个 UTF-16 码元，64 足够；主窗口标题也可能被
        // 输入法/系统临时改写，留出余量比精确长度更重要。
        let mut title = [0u16; 64];
        let len = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        if len <= 0 {
            return 1;
        }
        let title = String::from_utf16_lossy(&title[..len as usize]);
        if title == MENU_WINDOW_TITLE {
            return 1;
        }
        if title == PIN_WINDOW_TITLE {
            search.exact = hwnd;
            return 0;
        }
        search.fallback = hwnd;
        1
    }

    let mut search = Search {
        pid: std::process::id(),
        exact: std::ptr::null_mut(),
        fallback: std::ptr::null_mut(),
    };
    // SAFETY: 同上，`search` 是栈上局部变量，`EnumWindows` 返回前用完 `&mut`；
    // 枚举失败（返回 0）不单独判错，两个字段都保持空指针即「没找到」。
    unsafe {
        EnumWindows(Some(find_window), &mut search as *mut Search as LPARAM);
    }
    let found = if search.exact.is_null() {
        search.fallback
    } else {
        search.exact
    };
    (!found.is_null()).then_some(found)
}

/// 把窗口样式改成真正的 `WS_POPUP`：去掉 DWM 会绘制标准标题栏的
/// `WS_CAPTION/WS_BORDER/WS_SYSMENU/WS_THICKFRAME` 等位。
///
/// 为什么必须在 `HCBT_CREATEWND` 里做：winit 的“无边框”只是用自定义
/// `WM_NCCALCSIZE` 隐藏非客户区，实际 style 仍带 `WS_CAPTION`；DWM 在窗口
/// 激活/失活过渡帧里会按创建时的 frame 合成白色标题栏。创建后再改 style +
/// `SWP_FRAMECHANGED` 无效（DWM 已缓存）。
fn popup_window_style(style: u32) -> u32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        WS_BORDER, WS_CAPTION, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
    };

    (style
        & !(WS_CAPTION | WS_BORDER | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX))
        | WS_POPUP
}

/// `lpszName` 是否等于给定 UTF-16 标题（含结尾 NUL）。
///
/// 注意：`CREATESTRUCTW.lpszClass` 可能不是字符串而是 **ATOM**（值形如
/// `0xC0xx`）。对 atom 解引用会读到非法地址，debug 构建直接
/// `misaligned pointer dereference` 中止（release 构建静默读到垃圾）。
unsafe fn title_equals(name: windows_sys::core::PCWSTR, expected: &str) -> bool {
    if name.is_null() || name as usize <= u16::MAX as usize {
        return false;
    }
    for (index, code) in expected.encode_utf16().enumerate() {
        if unsafe { *name.add(index) } != code {
            return false;
        }
    }
    unsafe { *name.add(expected.encode_utf16().count()) == 0 }
}

/// `WH_CBT` 创建钩子：只改贴图主窗口与右键菜单窗口，其他（隐藏消息窗、IME）
/// 保持 winit 原样。钩子按线程安装，`run_native` 的窗口创建在同一线程。
///
/// 用 `GetClassNameW` 而不是 `CREATESTRUCTW.lpszClass` 认窗口：IME 等系统窗口
/// 的 `lpszClass` 是 atom，按字符串读会崩；`GetClassNameW` 对两者都安全。
unsafe extern "system" fn popup_creation_hook(code: i32, wparam: usize, lparam: isize) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetClassNameW, CBT_CREATEWNDW, HCBT_CREATEWND,
    };

    if code == HCBT_CREATEWND as i32 {
        let create = lparam as *const CBT_CREATEWNDW;
        if !create.is_null() {
            // SAFETY: 系统在 HCBT_CREATEWND 里把 lParam 指向 `CBT_CREATEWNDW`，其
            // `lpcs` 指向本次正在创建的 `CREATESTRUCTW`；两者都只在钩子调用期间
            // 有效，这里读出后立即使用、不保存。空指针检查在解引用之前完成。
            let params = unsafe { (*create).lpcs };
            if !params.is_null() {
                let mut class = [0u16; 64];
                // SAFETY: `class` 是长度 64 的栈缓冲，`GetClassNameW` 按该长度写入并
                // 返回实际字符数；wparam 是本次创建中的窗口句柄，只在钩子内有效。
                let len =
                    unsafe { GetClassNameW(wparam as _, class.as_mut_ptr(), class.len() as i32) };
                let is_winit_window = len > 0
                    && unsafe { title_equals(class.as_ptr(), "Window Class") }
                    // 标题匹配作为兜底（类名比对上比 winit 内部改名更稳）。
                    // SAFETY: `params` 已判非空；`title_equals` 内部先排除空指针与
                    // ATOM 值，再按 UTF-16 结尾 NUL 读取，不会越过字符串。
                    || unsafe {
                        title_equals((*params).lpszName, PIN_WINDOW_TITLE)
                            || title_equals((*params).lpszName, MENU_WINDOW_TITLE)
                    };
                if is_winit_window {
                    // SAFETY: `params` 已确认非空，指向本次创建使用的 `CREATESTRUCTW`，
                    // 钩子返回前由系统持有，读写 `style` 都在此范围内。
                    let old = unsafe { (*params).style as u32 };
                    let new = popup_window_style(old);
                    unsafe {
                        (*params).style = new as i32;
                    }
                    crate::debug_log!(
                        "pin: window style popup hwnd={hwnd:#x} {old:#x} -> {new:#x}",
                        hwnd = wparam
                    );
                }
            }
        }
    }
    // SAFETY: 按钩子约定把参数原样转给下一个钩子；hhook 传 null 表示链上的下一个，
    // 返回值直接透传给系统。
    unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
}

/// 在当前线程安装创建钩子；失败只记录，窗口仍能工作（只是可能闪框）。
pub(crate) fn install_popup_creation_hook(
) -> Option<windows_sys::Win32::UI::WindowsAndMessaging::HHOOK> {
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{SetWindowsHookExW, WH_CBT};

    let hook = unsafe {
        // SAFETY: `popup_creation_hook` 是 `extern "system"` 且签名符合 `HOOKPROC`；
        // 模块句柄传 null（钩子过程在本进程内），线程 id 用当前线程，与
        // `run_native` 创建窗口的线程一致。失败时错误码必须紧接着读：
        // `GetLastError` 只在失败调用尚未被其它 Win32 调用覆盖前有效。
        SetWindowsHookExW(
            WH_CBT,
            Some(popup_creation_hook),
            std::ptr::null_mut(),
            GetCurrentThreadId(),
        )
    };
    if hook.is_null() {
        crate::debug_log!(
            "pin: 无法安装窗口创建钩子（错误 {}），贴图失活时可能闪标准边框",
            unsafe { windows_sys::Win32::Foundation::GetLastError() }
        );
        None
    } else {
        Some(hook)
    }
}

/// 设置窗口样式必须有对应的更新检查；这里只保留纯函数单测。
#[cfg(test)]
mod popup_style_tests {
    use super::*;

    #[test]
    fn popup_style_removes_dwm_caption_bits() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            WS_CAPTION, WS_POPUP, WS_THICKFRAME, WS_VISIBLE,
        };

        let style = popup_window_style(WS_CAPTION | WS_THICKFRAME | WS_VISIBLE);
        assert_eq!(style & WS_CAPTION, 0);
        assert_eq!(style & WS_THICKFRAME, 0);
        assert_ne!(style & WS_POPUP, 0);
        assert_ne!(style & WS_VISIBLE, 0, "可见性位不能丢");
    }

    /// winit 每次重设 flags 都会走一遍 `WM_STYLECHANGING`，改写必须幂等。
    #[test]
    fn popup_style_is_idempotent() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{WS_CAPTION, WS_POPUP, WS_VISIBLE};

        let once = popup_window_style(WS_CAPTION | WS_VISIBLE);
        assert_eq!(popup_window_style(once), once);
        assert_ne!(once & WS_POPUP, 0);
        assert_eq!(once & WS_CAPTION, 0);
    }
}
