//! Win32 本地命名事件的薄封装。
//!
//! `snip_control`（截图进程的 raise / pin）与 `daemon/ipc_windows`（命令通道）
//! 都需要「创建/打开 → 置位 → 等待 → 关闭」这一套；0.4.3 从命名管道切到事件时
//! 两边各留了一份 `wide` / `CreateEventW` / `CloseHandle` 编排，错误码保存顺序
//! 也容易写漂。这里只做薄封装，事件名、等待线程与业务语义仍留在调用方。
//!
//! 安全边界：沿用 `CreateEventW` / `OpenEventW` 的默认安全描述符，不放宽 DACL；
//! 命名空间由调用方决定（当前都是 `Local\`，只在本登录会话内可见）。

use anyhow::{bail, Result};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, ERROR_ALREADY_EXISTS, HANDLE,
};
use windows_sys::Win32::System::Threading::{CreateEventW, OpenEventW, SetEvent, EVENT_MODIFY_STATE};

/// UTF-8 → 带 NUL 结尾的宽字符串（Win32 API 需要）。
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 创建事件；`name = None` 表示匿名事件（只给等待线程用，不需要被其它进程打开）。
///
/// `what` 只用于错误文案（例如「命令事件」「截图控制事件」），不参与系统调用。
///
/// 同名事件已存在时**拒绝**而不是静默复用：`CreateEventW` 对已存在的名字会
/// 返回一个指向既有对象的新句柄（并置 `ERROR_ALREADY_EXISTS`）。对 auto-reset
/// 事件来说，两个等待线程会分摊信号，「一次置位只被消费一次」的前提就被破坏；
/// 对调用方来说，重复启动的第二个实例会看起来启动成功，却和先启动的实例抢同一个
/// 通道。这里关闭新句柄并报错，让「重复启动」在入口处暴露。
pub(crate) fn create(name: Option<&str>, manual_reset: bool, what: &str) -> Result<HANDLE> {
    let wide_name = name.map(wide);
    // last-error 是线程级的「上一次错误」，成功的 API 不保证清零；同线程之前
    // 任何调用留下 `ERROR_ALREADY_EXISTS` 时，下面会把新事件误判成重复启动。
    unsafe { SetLastError(0) };
    let handle = unsafe {
        CreateEventW(
            std::ptr::null(),
            if manual_reset { 1 } else { 0 },
            0, // 初始未置位
            wide_name
                .as_ref()
                .map_or(std::ptr::null(), |name| name.as_ptr()),
        )
    };
    // 必须在任何其它 Win32 调用之前取错误码：`GetLastError` 只反映最近一次调用，
    // 成功路径上的「已存在」信息会被后续任意 API（包括失败分支里的 `CloseHandle`）
    // 覆盖。成功新建时该值为 0，只有命中已有对象才是 `ERROR_ALREADY_EXISTS`。
    let last_error = unsafe { GetLastError() };
    if handle.is_null() {
        let label = name.unwrap_or("(匿名停止事件)");
        bail!("无法创建{what} {label}（错误 {last_error}）");
    }
    // 匿名事件没有名字，不可能命中已存在对象；只对命名事件做这项判断。
    if name.is_some() && last_error == ERROR_ALREADY_EXISTS {
        // 先关闭本次拿到的句柄再报错，否则既有事件的引用计数会多一份。
        close(handle);
        let label = name.unwrap_or_default();
        bail!(
            "{what} {label} 已存在（可能是 pin-tool 重复启动）；已关闭本次句柄，拒绝共享该事件"
        );
    }
    Ok(handle)
}

/// 打开已存在的命名事件，只请求置位权限。
///
/// `hint` 追加在错误消息后面，用来给出用户可操作的建议（daemon 没跑 / 截图进程已退出）。
pub(crate) fn open(name: &str, what: &str, hint: &str) -> Result<HANDLE> {
    let wide_name = wide(name);
    let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide_name.as_ptr()) };
    if handle.is_null() {
        let err = unsafe { GetLastError() };
        bail!("无法打开{what} {name}（错误 {err}）；{hint}");
    }
    Ok(handle)
}

/// 置位事件；失败返回 Win32 错误码，由调用方补充业务上下文。
///
/// 不在这里关闭句柄：调用方通常还要先保存错误码再关闭（`CloseHandle` 会改写
/// 线程的 last-error），保持「置位 → 取错误 → 关闭」在调用方可见。
pub(crate) fn set(handle: HANDLE) -> std::result::Result<(), u32> {
    if unsafe { SetEvent(handle) } == 0 {
        Err(unsafe { GetLastError() })
    } else {
        Ok(())
    }
}

/// 关闭句柄；空句柄是空操作，方便错误路径复用。
pub(crate) fn close(handle: HANDLE) {
    if !handle.is_null() {
        unsafe {
            CloseHandle(handle);
        }
    }
}

/// 关闭以 `usize` 保存的句柄；0 视为空句柄。
///
/// 守护进程把句柄存成 `usize`，避免为一个只含裸指针的结构手写 `unsafe impl Send`。
pub(crate) fn close_raw(raw: usize) {
    if raw != 0 {
        close(raw as HANDLE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    /// 并行测试互不干扰的唯一事件名。
    fn unique_name(tag: &str) -> String {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!(
            r"Local\pin-tool-win-event-{tag}-{}-{stamp}",
            std::process::id()
        )
    }

    #[test]
    fn auto_reset_event_is_consumed_once() {
        let handle = create(None, false, "测试事件").expect("匿名事件必须能创建");
        set(handle).expect("第一次置位必须成功");
        // 重复置位不应累积：auto-reset 只保留一次待处理信号。
        set(handle).expect("重复置位必须成功");
        unsafe {
            assert_eq!(WaitForSingleObject(handle, 0), WAIT_OBJECT_0);
            assert_eq!(WaitForSingleObject(handle, 0), WAIT_TIMEOUT);
        }
        close(handle);
    }

    #[test]
    fn stale_last_error_does_not_look_like_a_duplicate_event() {
        // last-error 是线程级的：上一条 API 的 ERROR_ALREADY_EXISTS 不能把
        // 新建的唯一命名事件误判成「重复启动」（M5）。
        let name = unique_name("stale-last-error");
        unsafe { SetLastError(ERROR_ALREADY_EXISTS) };
        let handle = create(Some(&name), false, "测试事件")
            .expect("唯一命名事件必须能创建，旧 last-error 不参与判断");
        close(handle);
    }

    #[test]
    fn manual_reset_event_stays_signaled() {
        let handle = create(None, true, "测试事件").expect("匿名事件必须能创建");
        set(handle).expect("置位必须成功");
        unsafe {
            assert_eq!(WaitForSingleObject(handle, 0), WAIT_OBJECT_0);
            assert_eq!(WaitForSingleObject(handle, 0), WAIT_OBJECT_0);
        }
        close(handle);
    }

    #[test]
    fn named_event_can_be_opened_and_signaled_by_another_handle() {
        let name = unique_name("open");
        let owner = create(Some(&name), false, "测试事件").expect("命名事件必须能创建");
        let client = open(&name, "测试事件", "不应失败").expect("必须能打开刚创建的事件");
        set(client).expect("客户端置位必须成功");
        close(client);
        unsafe {
            assert_eq!(WaitForSingleObject(owner, 0), WAIT_OBJECT_0);
        }
        close(owner);
    }

    #[test]
    fn missing_event_reports_the_caller_hint() {
        let err = open(&unique_name("missing"), "命令事件", "请确认 pin-tool daemon 正在运行")
            .expect_err("不存在的事件必须报错");
        let text = format!("{err:#}");
        assert!(text.contains("请确认 pin-tool daemon 正在运行"), "{text}");
    }

    /// 同名事件必须拒绝第二次创建；关闭所有句柄后能重新创建。
    ///
    /// 「关闭后能重建」同时证明拒绝路径关掉了第二次拿到的句柄：内核按引用计数
    /// 持有对象名，若失败分支泄漏句柄，即使 `close(first)` 之后名字仍被占用，
    /// 重建会继续报「已存在」。
    #[test]
    fn duplicate_named_event_is_rejected_until_all_handles_close() {
        let name = unique_name("duplicate");
        let first = create(Some(&name), false, "测试事件").expect("首个命名事件必须能创建");

        let err = create(Some(&name), false, "测试事件").expect_err("同名事件必须拒绝创建");
        let text = format!("{err:#}");
        assert!(text.contains("已存在"), "{text}");
        // 失败分支若没关句柄，这里第二次拒绝仍会「成功」；再拒绝一次把泄漏
        // 变成可见的引用计数问题（关闭 first 后重建失败）。
        create(Some(&name), false, "测试事件").expect_err("同名事件必须持续拒绝创建");

        close(first);
        let rebuilt = create(Some(&name), false, "测试事件").expect("关闭所有句柄后必须能重建");
        close(rebuilt);
    }
}
