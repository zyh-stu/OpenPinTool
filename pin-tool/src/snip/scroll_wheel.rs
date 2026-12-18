//! 手动滚动的结束手势：观察输入设备，不靠内容猜。
//!
//! 手动滚动由目标窗口接收滚轮，本进程拿不到 `WM_MOUSEWHEEL`。Windows 的精确
//! 触摸板走 `WM_POINTER`，不保证经过低级鼠标钩子，所以这里同时准备两条通道：
//! - 滚轮/鼠标：安装只读的 `WH_MOUSE_LL`，累计 delta（不按选区过滤），向上达到
//!   阈值即结束；
//! - 触摸板：钩子收不到事件时，由 `scroll.rs` 的像素回退搜索兜底（见
//!   `find_back_match`，要求新帧内容仍在已拼画布范围内）；
//! - Esc：`WH_KEYBOARD_LL` 只读观察 `VK_ESCAPE`，结束滚动但不进入预览。
//!
//! 所有钩子都只读不拦截；安装失败或提权窗口事件被 UIPI 屏蔽时，F3 始终可用。
//! 钩子回调运行在安装它的 UI 线程的消息循环里，只做原子读写，不分配、不等待、
//! 不调用 egui；回调变慢会被系统静默卸载。

/// 触发结束所需的上滚累计量（约半个滚轮齿）。
///
/// 触摸板精密滚动会拆成很小的 delta（实测常见 |2|–|8|），按累计值判断才能
/// 覆盖它们；一个标准滚轮齿 120 也远大于阈值。向下滚动会把累计值减回去，
/// 但小抖动不会像「任何负数都清零」那样把已完成的向上手势抹掉。
pub const UP_WHEEL_END_DELTA: i32 = 60;

/// 累计一个滚轮 delta（正 = 向上），返回是否达到结束阈值。
///
/// 用净值而不是「遇负数清零」：触摸板的上滚流里常夹着 1–3 单位的反向抖动，
/// 清零会让一次真实手势永远攒不满；持续向下滚则会快速把净值减到 0。
pub(crate) fn absorb_up(up: &mut i32, delta: i32) -> bool {
    if delta == 0 {
        return false;
    }
    *up = up.saturating_add(delta).max(0);
    *up >= UP_WHEEL_END_DELTA
}

#[cfg(windows)]
mod platform {
    use super::{absorb_up, UP_WHEEL_END_DELTA};
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
    use windows_sys::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT,
        MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN, WM_MOUSEWHEEL, WM_SYSKEYDOWN,
    };

    /// 自上一下滚以来的累计上滚量。
    static UP_SINCE_DOWN: AtomicI32 = AtomicI32::new(0);
    /// 已达到结束阈值；UI 线程读取后清零。
    static ENDED: AtomicBool = AtomicBool::new(false);
    /// 已收到 Esc（结束滚动但不进入预览）；UI 线程读取后清零。
    static ESCAPED: AtomicBool = AtomicBool::new(false);
    /// 诊断：收到的滚轮事件数。
    static WHEEL_EVENTS: AtomicU32 = AtomicU32::new(0);
    /// 诊断：最后一个滚轮 delta 与光标坐标。
    static LAST_DELTA: AtomicI32 = AtomicI32::new(0);
    static LAST_X: AtomicI32 = AtomicI32::new(0);
    static LAST_Y: AtomicI32 = AtomicI32::new(0);
    /// 低级鼠标钩子：只看滚轮方向，不消费事件。
    ///
    /// 返回 `CallNextHookEx` 必须无条件执行，否则会吞掉用户的滚轮；处理逻辑
    /// 只做原子读写，保证回调足够短（系统对慢回调会静默移除钩子）。
    unsafe extern "system" fn mouse_wheel_hook(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // nCode < 0 时文档要求直接转交，不能访问 lParam。
        if code >= 0 && wparam as u32 == WM_MOUSEWHEEL {
            let info = unsafe { &*(lparam as *const MSLLHOOKSTRUCT) };
            // 不按 LLMHF_INJECTED 过滤：不少 OEM 触摸板驱动会把精密手势
            // 转成注入式滚轮消息，过滤掉就等于不支持这些笔记本。
            let delta = ((info.mouseData >> 16) & 0xffff) as i16 as i32;
            WHEEL_EVENTS.fetch_add(1, Ordering::Relaxed);
            LAST_DELTA.store(delta, Ordering::Relaxed);
            LAST_X.store(info.pt.x, Ordering::Relaxed);
            LAST_Y.store(info.pt.y, Ordering::Relaxed);
            if delta != 0 {
                let mut up = UP_SINCE_DOWN.load(Ordering::Relaxed);
                if absorb_up(&mut up, delta) {
                    ENDED.store(true, Ordering::Relaxed);
                }
                UP_SINCE_DOWN.store(up, Ordering::Relaxed);
            }
        }
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }

    /// 低级键盘钩子：Esc 结束滚动（只读，不消费按键）。
    ///
    /// 覆盖层抓取期间缩成 1×1 且在屏幕外，拿不到普通键盘事件；Esc 又与 F1/F3
    /// 不同、没有走 daemon 的全局热键通道，只能在这里观察。
    unsafe extern "system" fn escape_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code >= 0 && (wparam as u32 == WM_KEYDOWN || wparam as u32 == WM_SYSKEYDOWN) {
            let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            if info.vkCode == VK_ESCAPE as u32 {
                ESCAPED.store(true, Ordering::Relaxed);
            }
        }
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }

    /// 一次滚动截图期间的输入观察器；离开作用域自动卸载两个钩子。
    pub struct InputWatcher {
        mouse: HHOOK,
        keyboard: HHOOK,
    }

    impl InputWatcher {
        /// 在调用线程安装全局滚轮/键盘观察。失败时对应手势不可用，F3 仍可结束。
        ///
        /// 滚轮不按选区过滤：实测用户经常把光标停在选区下方再滚动，滚轮仍然
        /// 作用于目标窗口；按选区过滤会漏掉真实手势。会话本身是模态且短暂的，
        /// 期间任何向上滚都视为结束意图。
        pub fn install() -> Option<Self> {
            UP_SINCE_DOWN.store(0, Ordering::Relaxed);
            ENDED.store(false, Ordering::Relaxed);
            ESCAPED.store(false, Ordering::Relaxed);
            WHEEL_EVENTS.store(0, Ordering::Relaxed);
            LAST_DELTA.store(0, Ordering::Relaxed);
            LAST_X.store(0, Ordering::Relaxed);
            LAST_Y.store(0, Ordering::Relaxed);

            // WH_MOUSE_LL / WH_KEYBOARD_LL 必须全局安装（dwThreadId = 0）；
            // 回调在本进程内，hMod 传当前模块句柄即可。
            let module = unsafe { GetModuleHandleW(std::ptr::null()) };
            let mouse =
                unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_wheel_hook), module, 0) };
            if mouse.is_null() {
                crate::debug_log!(
                    "scroll: 无法安装滚轮方向钩子（错误 {}），鼠标回滚结束不可用（触摸板仍走像素回退）",
                    unsafe { windows_sys::Win32::Foundation::GetLastError() }
                );
            }
            let keyboard =
                unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(escape_hook), module, 0) };
            if keyboard.is_null() {
                crate::debug_log!(
                    "scroll: 无法安装 Esc 钩子（错误 {}），Esc 结束不可用",
                    unsafe { windows_sys::Win32::Foundation::GetLastError() }
                );
            }
            if mouse.is_null() && keyboard.is_null() {
                // 两个都没有也要保留状态：触摸板可以走像素回退，F3 始终可用。
                return Some(Self { mouse, keyboard });
            }
            crate::debug_log!(
                "scroll: 输入观察已安装 threshold={UP_WHEEL_END_DELTA} mouse={} keyboard={}",
                !mouse.is_null(),
                !keyboard.is_null()
            );
            Some(Self { mouse, keyboard })
        }

        /// 本帧是否收到「明显向上滚动」；读取后清零，避免重复触发。
        pub fn take_back_scroll(&self) -> bool {
            ENDED.swap(false, Ordering::Relaxed)
        }

        /// 本帧是否收到 Esc；读取后清零。
        pub fn take_escape(&self) -> bool {
            ESCAPED.swap(false, Ordering::Relaxed)
        }

        /// 诊断摘要：滚轮事件数与最后一个事件。触摸板完全不经过鼠标钩子时为 0。
        pub fn debug_summary(&self) -> String {
            format!(
                "wheel_events={} up={} last_delta={} last_pt=({}, {}) esc={}",
                WHEEL_EVENTS.load(Ordering::Relaxed),
                UP_SINCE_DOWN.load(Ordering::Relaxed),
                LAST_DELTA.load(Ordering::Relaxed),
                LAST_X.load(Ordering::Relaxed),
                LAST_Y.load(Ordering::Relaxed),
                ESCAPED.load(Ordering::Relaxed)
            )
        }
    }

    impl Drop for InputWatcher {
        fn drop(&mut self) {
            if !self.mouse.is_null() {
                unsafe { UnhookWindowsHookEx(self.mouse) };
            }
            if !self.keyboard.is_null() {
                unsafe { UnhookWindowsHookEx(self.keyboard) };
            }
            UP_SINCE_DOWN.store(0, Ordering::Relaxed);
            ENDED.store(false, Ordering::Relaxed);
            ESCAPED.store(false, Ordering::Relaxed);
            crate::debug_log!("scroll: 输入观察已卸载");
        }
    }

    #[cfg(test)]
    mod hook_tests {
        use super::*;

        fn wheel_event(x: i32, y: i32, delta: i32) -> MSLLHOOKSTRUCT {
            MSLLHOOKSTRUCT {
                pt: windows_sys::Win32::Foundation::POINT { x, y },
                mouseData: ((delta as u32) & 0xffff) << 16,
                ..Default::default()
            }
        }

        fn fire_wheel(info: &MSLLHOOKSTRUCT) {
            unsafe {
                mouse_wheel_hook(
                    0,
                    WM_MOUSEWHEEL as WPARAM,
                    info as *const MSLLHOOKSTRUCT as LPARAM,
                );
            }
        }

        #[test]
        fn wheel_hook_accumulates_up_deltas_anywhere() {
            UP_SINCE_DOWN.store(0, Ordering::Relaxed);
            ENDED.store(false, Ordering::Relaxed);
            WHEEL_EVENTS.store(0, Ordering::Relaxed);

            // 不按选区过滤：光标停在选区外滚动也必须能结束。
            fire_wheel(&wheel_event(10, 200, 30));
            assert_eq!(WHEEL_EVENTS.load(Ordering::Relaxed), 1);
            assert!(!ENDED.load(Ordering::Relaxed));
            fire_wheel(&wheel_event(150, 900, 40));
            assert!(ENDED.swap(false, Ordering::Relaxed));

            // 向下滚把净值减到 0：之后一次小幅上滚不能直接结束。
            fire_wheel(&wheel_event(150, 200, -120));
            fire_wheel(&wheel_event(150, 200, 30));
            assert!(!ENDED.load(Ordering::Relaxed));
        }

        #[test]
        fn escape_hook_only_sets_the_flag_for_escape_keydown() {
            ESCAPED.store(false, Ordering::Relaxed);
            let mut other = KBDLLHOOKSTRUCT {
                vkCode: b'A' as u32,
                ..Default::default()
            };
            unsafe {
                escape_hook(
                    0,
                    WM_KEYDOWN as WPARAM,
                    &mut other as *mut KBDLLHOOKSTRUCT as LPARAM,
                );
            }
            assert!(!ESCAPED.load(Ordering::Relaxed));

            let mut escape = KBDLLHOOKSTRUCT {
                vkCode: VK_ESCAPE as u32,
                ..Default::default()
            };
            unsafe {
                escape_hook(
                    0,
                    WM_KEYDOWN as WPARAM,
                    &mut escape as *mut KBDLLHOOKSTRUCT as LPARAM,
                );
            }
            assert!(ESCAPED.swap(false, Ordering::Relaxed));
        }
    }
}

// 只有 Windows 提供滚动截图的输入观察；其它平台的调用点本身也按 cfg 剔除，
// 不再保留一个没人使用的空壳（它会触发 unused import / dead code 警告）。
#[cfg(windows)]
pub use platform::InputWatcher;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_single_small_up_delta_does_not_end() {
        let mut up = 0;
        assert!(!absorb_up(&mut up, 20));
        assert!(!absorb_up(&mut up, 30));
        assert_eq!(up, 50);
    }

    #[test]
    fn accumulated_precision_touchpad_deltas_end_the_session() {
        let mut up = 0;
        assert!(!absorb_up(&mut up, 20));
        assert!(!absorb_up(&mut up, 20));
        // 小额 delta 攒到阈值（60，约半个滚轮齿）就结束。
        assert!(absorb_up(&mut up, 25));
    }

    #[test]
    fn a_small_reverse_jitter_does_not_wipe_up_progress() {
        let mut up = 0;
        assert!(!absorb_up(&mut up, 40));
        // 触摸板上滚流里常见 -1/-2 的抖动：净值继续，不应清零。
        assert!(!absorb_up(&mut up, -2));
        assert_eq!(up, 38);
        assert!(absorb_up(&mut up, 30));
    }

    #[test]
    fn scrolling_down_resets_the_up_budget() {
        let mut up = 0;
        assert!(!absorb_up(&mut up, 40));
        // 持续向下滚把净值减到 0（不是负债）：之后的向上量重新累计。
        assert!(!absorb_up(&mut up, -120));
        assert_eq!(up, 0);
        assert!(!absorb_up(&mut up, 30));
        assert!(absorb_up(&mut up, 40));
    }
}
