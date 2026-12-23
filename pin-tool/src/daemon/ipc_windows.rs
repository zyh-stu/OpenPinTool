//! Windows 命令通道：按动作命名的自动重置事件 + 独立的命令等待线程。
//!
//! 为什么用事件而不是命名管道：这条通道的动作集合是固定白名单（只有 `snip` /
//! `paste`），一次触发就是一个「置位」语义，没有请求体、没有应答、也没有顺序要求。
//! 管道却必须建模成「连接 → 等数据 → 断开」：一条连上却不发数据的半连接会占住
//! 服务端 2 秒，后面按下的 F1/F3 只能排队（或为每条连接另开线程、再靠连接数上限
//! 兜底）。事件没有连接、没有读超时、没有每连接线程，资源占用是固定的三个内核对象。
//!
//! 为什么等待线程必须独立于宿主线程：宿主线程跑托盘/WinRT/global-hotkey 消息循环，
//! 任何初始化 panic 都会让它退出；如果命令事件由宿主线程消费，`trigger` 的
//! `SetEvent` 仍会成功，却没有任何线程把事件转成 [`Command`]，表现为「命令静默
//! 丢失」。命名管道时代的服务线程本来就独立于宿主，这里保持同样的可靠性边界。
//!
//! 事件放在 `Local\` 命名空间（同一登录会话内可见），名字包含用户名，避免同机
//! 多用户互相触发对方的 daemon。安全边界沿用 `CreateEventW` 的默认安全描述符：
//! 只有创建者（当前本地用户）与其管理员可打开，不额外放宽 DACL。
//!
//! 自动重置（auto-reset）意味着连按多次只保留一次待处理信号；这与守护进程
//! 已有的去抖/手势判定一致，不会丢失「按过」这一事实。

use std::sync::mpsc::Sender;

use anyhow::{bail, Context, Result};
use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Security::Authentication::Identity::{GetUserNameExW, NameSamCompatible};
use windows_sys::Win32::System::Threading::{WaitForMultipleObjects, INFINITE};

use crate::platform::win_event;

use super::protocol::Request;
use super::Command;

/// 读当前进程令牌对应的真实登录用户名（`NameSamCompatible`，形如 `域\用户`）。
///
/// 为什么不用 `USERNAME`：它只是可被父进程改写的环境变量。daemon 由 Explorer
/// 启动、`trigger` 从任务计划或 IDE 启动时，环境不同就会拼出不同事件名，用户看到
/// 的却是「daemon 未运行」这类误导提示。令牌里的用户名与启动方式无关，两端必然一致。
fn token_user_name() -> Option<String> {
    // `NameSamCompatible` 的常见长度远小于 64 个 UTF-16 码元；先用固定缓冲区，
    // 只在 API 报「缓冲区不足」（ERROR_MORE_DATA，`size` 被改写为含结尾 NUL 的
    // 所需长度）时扩容重试。不依赖「传空指针问长度」这种实现细节。
    let mut size: u32 = 256;
    let mut buffer = vec![0u16; size as usize];
    let mut ok = unsafe { GetUserNameExW(NameSamCompatible, buffer.as_mut_ptr(), &mut size) };
    if !ok {
        // 上界纯属防御异常返回值；长度没变大说明不是「不足」而是其它错误。
        if size <= 256 || size > 4096 {
            return None;
        }
        buffer = vec![0u16; size as usize];
        ok = unsafe { GetUserNameExW(NameSamCompatible, buffer.as_mut_ptr(), &mut size) };
        if !ok {
            return None;
        }
    }
    // 输出是带 NUL 结尾的宽字符串；按首个 NUL 截断，不依赖 `size` 是否含 NUL 的口径。
    let len = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    if len == 0 {
        return None;
    }
    String::from_utf16(&buffer[..len])
        .ok()
        .filter(|name| !name.is_empty())
}

/// 把用户名清洗成事件名可用片段：非 ASCII 字母数字一律换成 `_`。
///
/// 事件名不允许出现会破坏命名空间的字符；`NameSamCompatible` 里的 `\`
/// 和中文用户名都会被替换。空结果退回 `user`，保证名字始终非空且稳定。
fn sanitize_user(user: &str) -> String {
    let mut safe: String = user
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if safe.is_empty() {
        safe.push_str("user");
    }
    safe
}

/// 事件名里的用户片段。
///
/// 顺序：令牌真实用户名 → `USERNAME`（可能被改写，仅兜底）→ 固定 `user`。
fn user_suffix() -> String {
    let user = token_user_name()
        .or_else(|| std::env::var("USERNAME").ok())
        .unwrap_or_default();
    sanitize_user(&user)
}

/// 某个动作对应的事件名。
///
/// `suffix` 只用于测试隔离（并行测试各用唯一后缀，绝不碰真实 daemon 的事件）；
/// 正式入口传空串，得到 `Local\pin-tool-<user>-snip` 这样的稳定名字。
fn event_name(request: Request, suffix: &str) -> String {
    // 事件名直接复用协议的稳定文本（`snip` / `paste`）。回环解析一次，
    // 既保证名字与协议永远同源，也让「新增动作却漏改 `parse`」在调试构建里
    // 立刻暴露（Windows 侧不再有文本解析入口，这是它唯一的调用点）。
    debug_assert_eq!(Request::parse(request.as_str()), Some(request));
    let base = format!(r"Local\pin-tool-{}", user_suffix());
    if suffix.is_empty() {
        format!("{base}-{}", request.as_str())
    } else {
        format!("{base}-{}-{suffix}", request.as_str())
    }
}

/// daemon 持有的命令通道：三个事件句柄 + 等待线程。
///
/// 句柄以 `usize` 保存，避免为一个只含裸指针的字段手写 `unsafe impl Send`；
/// 所有权只在这里：等待线程只读裸句柄，绝不 `CloseHandle`，因此不会双重关闭。
pub(crate) struct CommandWaiter {
    /// 手动复位停止事件：置位后等待线程立即退出。
    stop: usize,
    snip: usize,
    paste: usize,
    clipboard: usize,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for CommandWaiter {
    fn drop(&mut self) {
        // 顺序是硬约束：先置位 stop，再 join 等待线程，最后才关闭句柄。
        // 若在等待进行中关闭句柄，`WaitForMultipleObjects` 会返回 `WAIT_FAILED`,
        // 线程还可能继续使用已经失效的句柄值；join 之后关闭才是安全的。
        if let Err(code) = win_event::set(self.stop as HANDLE) {
            crate::debug_log!("daemon: 无法停止命令等待线程（SetEvent 错误 {code}）");
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        win_event::close_raw(self.stop);
        win_event::close_raw(self.snip);
        win_event::close_raw(self.paste);
        win_event::close_raw(self.clipboard);
    }
}

/// 创建两个动作事件与停止事件，并启动独立的命令等待线程。
pub(crate) fn start(tx: Sender<Command>) -> Result<CommandWaiter> {
    start_named("", tx)
}

/// 用指定后缀启动；测试用唯一后缀避免与真实 daemon 的事件重名。
fn start_named(suffix: &str, tx: Sender<Command>) -> Result<CommandWaiter> {
    // 停止事件用 manual-reset：置位后等待线程能看到它退出；动作事件用 auto-reset。
    let stop = win_event::create(None, true, "命令事件")? as usize;
    let snip = match win_event::create(Some(&event_name(Request::Snip, suffix)), false, "命令事件")
    {
        Ok(handle) => handle as usize,
        Err(err) => {
            // 后续创建失败必须回收已经建好的句柄，否则 daemon 会带着泄漏运行。
            win_event::close_raw(stop);
            return Err(err);
        }
    };
    let paste =
        match win_event::create(Some(&event_name(Request::Paste, suffix)), false, "命令事件") {
            Ok(handle) => handle as usize,
            Err(err) => {
                win_event::close_raw(stop);
                win_event::close_raw(snip);
                return Err(err);
            }
        };
    let clipboard = match win_event::create(
        Some(&event_name(Request::ClipboardHistory, suffix)),
        false,
        "命令事件",
    ) {
        Ok(handle) => handle as usize,
        Err(err) => {
            win_event::close_raw(stop);
            win_event::close_raw(snip);
            win_event::close_raw(paste);
            return Err(err);
        }
    };

    // 线程只拿到裸句柄的数值，不拥有所有权；失败路径由外层关闭全部句柄。
    let join = std::thread::Builder::new()
        .name("pin-tool-ipc".into())
        .spawn(move || wait_for_commands(stop, snip, paste, clipboard, tx));
    let join = match join {
        Ok(join) => join,
        Err(err) => {
            win_event::close_raw(stop);
            win_event::close_raw(snip);
            win_event::close_raw(paste);
            win_event::close_raw(clipboard);
            return Err(err).context("无法启动命令通道线程");
        }
    };
    Ok(CommandWaiter {
        stop,
        snip,
        paste,
        clipboard,
        join: Some(join),
    })
}

/// 等待线程主体：只负责把事件转成命令，不关闭任何句柄。
fn wait_for_commands(
    stop: usize,
    snip: usize,
    paste: usize,
    clipboard: usize,
    tx: Sender<Command>,
) {
    let handles = [stop as HANDLE, snip as HANDLE, paste as HANDLE, clipboard as HANDLE];
    loop {
        let index = unsafe { WaitForMultipleObjects(4, handles.as_ptr(), 0, INFINITE) };
        let request = match index {
            WAIT_OBJECT_0 => return,
            i if i == WAIT_OBJECT_0 + 1 => Request::Snip,
            i if i == WAIT_OBJECT_0 + 2 => Request::Paste,
            i if i == WAIT_OBJECT_0 + 3 => Request::ClipboardHistory,
            _ => {
                // WAIT_FAILED 或意外返回值：继续等只会立即重复返回，必须退出。
                crate::debug_log!("daemon: 命令事件等待失败（index={index}），停止命令等待线程");
                return;
            }
        };
        // 接收端已经销毁（daemon 主循环退出）：继续等待没有意义。
        if tx.send(request.command()).is_err() {
            return;
        }
    }
}

/// 客户端入口：把一个动作发给正在运行的守护进程。
pub(crate) fn trigger(request: Request) -> Result<()> {
    trigger_named(request, "")
}

fn trigger_named(request: Request, suffix: &str) -> Result<()> {
    let name = event_name(request, suffix);
    // 事件不存在 = daemon 没在跑（或起在另一个会话/用户下），这是最常见的用户态错误，
    // 错误信息必须直接给可操作的建议，而不是只留一个 Win32 错误码。
    let handle = win_event::open(&name, "命令事件", "请确认 pin-tool daemon 正在运行")?;
    // 必须先取错误码再关句柄：`CloseHandle` 自己也可能改写线程的 last-error。
    let set_error = win_event::set(handle).err();
    win_event::close(handle);
    if let Some(err) = set_error {
        bail!("无法发送 {} 命令（SetEvent 错误 {err}）", request.as_str());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver};
    use std::time::{Duration, Instant};

    /// 并行测试互不干扰的唯一后缀，也不碰真实 daemon 的固定事件名。
    fn unique_suffix() -> String {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        format!(
            "test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn start_for_test(suffix: &str) -> (CommandWaiter, Receiver<Command>) {
        let (tx, rx) = mpsc::channel();
        let waiter = start_named(suffix, tx).expect("命令事件与等待线程必须能启动");
        (waiter, rx)
    }

    /// 用户名后缀必须稳定、非空，且只含事件名允许的 ASCII 字符。
    ///
    /// 不断言具体用户名：换机器/换账号都应通过，测试只约束不变式。
    #[test]
    fn user_suffix_is_stable_non_empty_and_ascii_safe() {
        let first = user_suffix();
        let second = user_suffix();
        assert_eq!(first, second, "同一进程内后缀必须稳定");
        assert!(!first.is_empty(), "后缀不能为空");
        assert!(
            first.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "后缀只能含 ASCII 字母数字或下划线，实际 {first}"
        );
    }

    /// 非 ASCII 与命名空间分隔符都要被清洗，空输入退回 `user`。
    #[test]
    fn sanitize_user_replaces_unsafe_characters() {
        assert_eq!(sanitize_user(r"CONTOSO\PC-01"), "CONTOSO_PC_01");
        assert_eq!(sanitize_user("张三abc"), "__abc");
        assert_eq!(sanitize_user(""), "user");
    }

    /// 两个动作分别投递正确命令，且互不串线。
    #[test]
    fn each_action_delivers_its_own_command() {
        let suffix = unique_suffix();
        let (waiter, rx) = start_for_test(&suffix);

        trigger_named(Request::Snip, &suffix).expect("snip 必须能触发");
        let command = rx
            .recv_timeout(Duration::from_millis(500))
            .expect("snip 触发后必须收到命令");
        assert!(matches!(command, Command::Snip), "{command:?}");

        trigger_named(Request::Paste, &suffix).expect("paste 必须能触发");
        let command = rx
            .recv_timeout(Duration::from_millis(500))
            .expect("paste 触发后必须收到命令");
        assert!(matches!(command, Command::Paste), "{command:?}");

        // 关闭句柄后客户端必须得到明确的错误，而不是静默成功。
        drop(waiter);
        let err = trigger_named(Request::Snip, &suffix).expect_err("事件已关闭时必须报错");
        let text = err.to_string();
        assert!(text.contains("daemon 正在运行"), "{text}");
    }

    /// Drop 必须及时停止等待线程：反复启停不能挂住或泄漏。
    #[test]
    fn dropping_the_waiter_stops_the_thread_promptly() {
        let started = Instant::now();
        for _ in 0..10 {
            let suffix = unique_suffix();
            let (waiter, _rx) = start_for_test(&suffix);
            drop(waiter);
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "drop 必须立即唤醒等待线程，实际耗时 {:?}",
            started.elapsed()
        );
    }
}
