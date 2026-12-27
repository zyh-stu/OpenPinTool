//! 守护进程的宿主边界。
//!
//! 通用守护进程只负责单实例、命令路由、子进程启停与配置轮询；
//! 托盘、全局热键、控制通道属于「宿主」，由平台实现拥有。
//!
//! Linux 宿主继续使用现有的 X11 / Wayland / GNOME 热键、StatusNotifierItem
//! 托盘与 Unix socket；Windows 宿主（后续票）实现同一接口即可，不需要再改
//! 命令循环。非 Linux 当前返回空宿主，`daemon::run` 仍会提前报错。

use std::sync::mpsc::Sender;
// Arc 只在 Windows 宿主（停止事件与线程句柄）里使用。
#[cfg(windows)]
use std::sync::Arc;

use crate::config::Config;
#[cfg(windows)]
use crate::hotkey::native::to_global_hotkey as to_native;

use super::Command;

/// 平台宿主：启动后由守护进程主循环持有，配置变化与退出都走这里。
pub(super) trait Host {
    /// 配置里的热键、后端或剪贴板历史开关变化：应用新配置，必要时重建控制器。
    fn reload(&mut self, config: &Config);
    /// 干净退出：解绑热键、移除托盘/命令通道。
    fn shutdown(&mut self);
}

/// 按平台创建宿主。失败不应阻止守护进程启动，由实现内部记录并降级。
pub(super) fn start(tx: Sender<Command>, config: &Config) -> Box<dyn Host> {
    // 剪贴板历史默认关闭：只有启用时才在启动阶段创建监听线程；
    // 之后配置变化由平台轮询通过 reload / 宿主循环同步开关。
    crate::clipboard_history::sync_enabled(config.clipboard_history_enabled);
    #[cfg(target_os = "linux")]
    {
        Box::new(LinuxHost::start(tx, config))
    }
    #[cfg(windows)]
    {
        Box::new(WindowsHost::start(tx))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = tx;
        Box::new(NullHost)
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
struct NullHost;

#[cfg(not(any(target_os = "linux", windows)))]
impl Host for NullHost {
    fn reload(&mut self, _config: &Config) {}
    fn shutdown(&mut self) {}
}

/// Windows 宿主：托盘 + 全局热键 + 命令通道。
///
/// `tray-icon` 与 `global-hotkey` 都要求同一线程跑 Win32 消息循环，
/// 因此托盘、热键、配置轮询全部放在 `pin-tool-host` 线程，主循环只收命令。
#[cfg(windows)]
struct WindowsHost {
    stop: Arc<std::sync::atomic::AtomicBool>,
    /// `CreateEventW` 的手写事件句柄（raw 形式以便跨线程 Send）。
    /// `None` 表示创建失败，等待时退回“只等消息 + 超时”。
    stop_event: Option<usize>,
    join: Option<std::thread::JoinHandle<()>>,
    /// 独立的命令等待线程（句柄 + JoinHandle）；`None` 表示创建失败，
    /// `trigger` 不可用但托盘/热键照常。它必须独立于宿主线程：宿主 panic 后
    /// `trigger` 仍要能被消费，不能退回到「事件已置位却无人处理」。
    _ipc: Option<super::ipc::CommandWaiter>,
}

#[cfg(windows)]
impl WindowsHost {
    fn start(tx: Sender<Command>) -> Self {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::Threading::CreateEventW;

        // 命令通道创建失败只影响 trigger，不应让守护进程起不来。等待线程由
        // `ipc` 自己持有，**不依赖宿主线程**：宿主线程因托盘/热键初始化 panic
        // 退出时，trigger 仍会被独立线程转成 Command（旧管道服务线程同等语义）。
        let ipc = match super::ipc::start(tx.clone()) {
            Ok(waiter) => Some(waiter),
            Err(err) => {
                eprintln!("pin-tool: 本地命令通道不可用: {err:#}");
                None
            }
        };
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = stop.clone();
        // 手写事件：停止时 `SetEvent` 能立即打断等待，不必等配置轮询超时。
        // 失败时 raw=0，宿主线程退回“只等消息 + 1s 超时”，停止最多晚 1s。
        let stop_event = unsafe {
            CreateEventW(
                std::ptr::null(),
                1, // manual reset：一旦置位保持到进程退出
                0, // 初始未置位
                std::ptr::null(),
            )
        };
        let mut stop_event = (!stop_event.is_null()).then_some(stop_event as usize);
        let stop_event_raw = stop_event.unwrap_or(0);
        let join = std::thread::Builder::new()
            .name("pin-tool-host".into())
            .spawn(move || {
                // 托盘/WinRT 初始化失败不应把守护进程一起带走。
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    windows_host_loop(tx, thread_stop, stop_event_raw);
                }));
                if let Err(payload) = result {
                    let reason = panic_payload_text(payload.as_ref());
                    // GUI 子系统（pin-toolw.exe）的 stderr 是 NULL：只 eprintln
                    // 等于用户完全看不到「热键/托盘已经死了」，只能靠重启碰运气。
                    // 因此同时写调试日志并弹一次系统通知（DMN-16）。
                    eprintln!("pin-tool: Windows 宿主线程异常退出: {reason}");
                    crate::debug_log!("pin-tool: Windows 宿主线程异常退出: {reason}");
                    crate::notify::notify(
                        "Pin Tool",
                        &format!(
                            "托盘与全局热键已停止工作（{reason}）；请退出后重新启动 pin-tool。"
                        ),
                    );
                }
            })
            .ok();
        if join.is_none() {
            // 线程没起来：这个事件没有人会等，立即关闭，避免句柄泄漏。
            if let Some(raw) = stop_event.take() {
                unsafe { CloseHandle(raw as HANDLE) };
            }
        }
        Self {
            stop,
            stop_event,
            join,
            _ipc: ipc,
        }
    }
}

#[cfg(windows)]
impl Host for WindowsHost {
    fn reload(&mut self, _config: &Config) {
        // 宿主线程每秒自己轮询配置，这里不需要额外信号。
    }

    fn shutdown(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::Threading::SetEvent;

        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        // 先唤醒宿主线程：它可能正阻塞在 MsgWait 上，等 1s 超时会让退出明显变慢。
        if let Some(raw) = self.stop_event {
            unsafe { SetEvent(raw as HANDLE) };
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        // 线程已退出，事件不再被等待，可以安全关闭。
        if let Some(raw) = self.stop_event.take() {
            unsafe { CloseHandle(raw as HANDLE) };
        }
        // 宿主线程已退出；`CommandWaiter::Drop` 会先停止独立等待线程，再关闭事件句柄。
        self._ipc = None;
        crate::clipboard_history::shutdown_panel();
        crate::clipboard_history::shutdown_watcher();
    }
}

#[cfg(windows)]
/// panic 载荷转成可展示文本：`panic!("...")` 是 `&str`，`format!`/`unwrap`
/// 产生 `String`，其余（例如自定义 payload）没有可读原因。
///
/// 单独成函数是为了让「通知里写什么」能脱离真实 panic 单测；用户看到的是
/// 这条文本，不能只剩一句「异常退出」。
fn panic_payload_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        return (*text).to_string();
    }
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    "未知原因".to_string()
}

#[cfg(windows)]
fn windows_host_loop(
    tx: Sender<Command>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    stop_event: usize,
) {
    use std::time::{Duration, Instant};

    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, TranslateMessage, MSG,
        PM_REMOVE, QS_ALLINPUT,
    };

    let manager = match GlobalHotKeyManager::new() {
        Ok(manager) => Some(manager),
        Err(err) => {
            eprintln!("pin-tool: 全局热键不可用: {err}");
            None
        }
    };

    let menu = Menu::new();
    let snip_item = MenuItem::new("截图", true, None);
    let paste_item = MenuItem::new("贴图", true, None);
    let clipboard_item = MenuItem::new("剪贴板历史", true, None);
    let prefs_item = MenuItem::new("首选项…", true, None);
    let open_item = MenuItem::new("打开配置目录", true, None);
    let quit_item = MenuItem::new("退出", true, None);
    let menu_ok = menu
        .append_items(&[
            &snip_item,
            &paste_item,
            &clipboard_item,
            &PredefinedMenuItem::separator(),
            &prefs_item,
            &open_item,
            &PredefinedMenuItem::separator(),
            &quit_item,
        ])
        .is_ok();
    let mut tray: Option<TrayIcon> = None;
    if menu_ok {
        if let Ok(icon) = Icon::from_rgba(tray_icon_rgba(32), 32, 32) {
            match TrayIconBuilder::new()
                .with_tooltip("Pin Tool")
                .with_menu(Box::new(menu))
                .with_icon(icon)
                .build()
            {
                Ok(t) => tray = Some(t),
                Err(err) => eprintln!("pin-tool: 无法创建托盘图标: {err}"),
            }
        }
    }

    let mut config = crate::config::load();
    // 以本线程实际读到的配置为基线再同步一次，避免启动配置与配置轮询之间
    // 用户恰好保存了剪贴板开关而被当成“已见过”。
    crate::clipboard_history::sync_enabled(config.clipboard_history_enabled);
    // 逐动作保存注册结果，而不是「两条都成功才有值」：
    // 一条被占用时另一条仍必须生效（DMN-1）。首次注册没有旧绑定可保留，
    // 配置值非法的动作按 `resolve` 的契约回退默认键。
    let mut registered = RegisteredHotkeys::default();
    let status = apply_hotkeys(manager.as_ref(), &startup_updates(&config), &mut registered);
    let _ = crate::hotkey_runtime::save(&status);
    // 轮询走 `WatchState`：先用元数据指纹挡住绝大多数轮询，文件真的变了才解析；
    // 解析用只读入口，绝不能在轮询线程里补写默认配置（用户删掉配置时尤其明显）。
    let mut watch = crate::hotkey_runtime::WatchState::new(&config, crate::config::config_path());
    let mut next_poll = Instant::now() + Duration::from_secs(1);

    loop {
        // 泵 Win32 消息：托盘菜单与 global-hotkey 的隐藏窗口都依赖它。
        let mut message: MSG = unsafe { std::mem::zeroed() };
        while unsafe { PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) } != 0 {
            unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == *snip_item.id() {
                let _ = tx.send(Command::Snip);
            } else if event.id == *paste_item.id() {
                let _ = tx.send(Command::Paste);
            } else if event.id == *clipboard_item.id() {
                let _ = tx.send(Command::ClipboardHistory);
            } else if event.id == *prefs_item.id() {
                let _ = tx.send(Command::Preferences);
            } else if event.id == *open_item.id() {
                if let Some(dir) = crate::config::config_path().parent() {
                    let _ = crate::open_path::open_path(dir);
                }
            } else if event.id == *quit_item.id() {
                let _ = tx.send(Command::Quit);
                break;
            }
        }

        while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
            if event.state != HotKeyState::Pressed {
                continue;
            }
            // 只记按下时刻：与后面的 `daemon: spawned ...` 对比即可量出
            // 「热键 → 子进程启动」这一段；释放事件由 global-hotkey 轮询补发，
            // 记下来只会淹没日志。
            crate::debug_log!("timing: hotkey pressed id={}", event.id);
            // 逐动作路由：没有要求「两条都注册成功」，否则一条失败会把另一条
            // 也变成「按了没反应」（DMN-1）。
            if let Some(command) = registered.command_for(event.id) {
                let _ = tx.send(command);
            }
        }

        if Instant::now() >= next_poll {
            next_poll = Instant::now() + Duration::from_secs(1);
            // 只有指纹变化才解析；解析失败（用户改坏了配置）保持现有绑定不动。
            if watch.poll() {
                if let Some(latest) =
                    crate::hotkey_runtime::read_config(&crate::config::config_path())
                {
                    // `decide` 会区分「规范化后是同一个键」与「真的换了键」：
                    // 只改大小写（`f1` → `F1`）不应解绑重绑，否则热键会短暂失效。
                    // 以真正注册成功的键为基准，而不是配置文本。
                    let actual = [
                        registered.snip.as_ref().map(|slot| slot.hotkey),
                        registered.paste.as_ref().map(|slot| slot.hotkey),
                        registered.clipboard.as_ref().map(|slot| slot.hotkey),
                    ];
                    let decision =
                        crate::hotkey_runtime::decide_with_actual(&config, actual, &latest);
                    config = latest;
                    // 剪贴板历史开关变化不重绑热键，但必须同步启动/停止监听。
                    crate::clipboard_history::sync_enabled(config.clipboard_history_enabled);
                    match decision {
                        crate::hotkey_runtime::RebindDecision::Unchanged => {}
                        crate::hotkey_runtime::RebindDecision::Rebind {
                            snip,
                            paste,
                            clipboard,
                        } => {
                            // 目标按动作取自 `decide`：`target: None` 表示「沿用当前
                            // 绑定」，绝不能重新 `resolve(config)`，否则配置非法时会把
                            // 正在生效的自定义键换成默认 F1/F3（DMN-2）。
                            let updates = rebind_updates(&config, &snip, &paste, &clipboard);
                            let status = if snip.target.is_some()
                                || paste.target.is_some()
                                || clipboard.target.is_some()
                                || !updates.clipboard.enabled
                            {
                                apply_hotkeys(manager.as_ref(), &updates, &mut registered)
                            } else {
                                // 只改了别名/大小写，或新值非法但旧键仍可用：
                                // 不重新注册，只把 configured 与错误写进状态文件。
                                status_without_rebind(&updates, &mut registered)
                            };
                            let _ = crate::hotkey_runtime::save(&status);
                        }
                    }
                }
            }
        }

        if stop.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }

        // 没有消息时阻塞到「下一次配置轮询」或停止事件，不再每 5ms 空转。
        // 热键 WM_HOTKEY / 托盘菜单消息会通过 QS_ALLINPUT 立即唤醒；
        // 停止由 shutdown 里的 SetEvent 唤醒，退出不必等满 1s。
        // 命令事件**不在这里等**：它由独立的 `pin-tool-ipc` 线程消费，
        // 宿主线程 panic 后 trigger 仍然可用。
        let timeout = next_poll
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(1000) as u32;
        let timeout = timeout.max(1);
        let event = stop_event as HANDLE;
        if event.is_null() {
            // CreateEvent 失败（极罕见）：仍能被消息唤醒，停止最多晚一个超时。
            unsafe {
                MsgWaitForMultipleObjectsEx(0, std::ptr::null(), timeout, QS_ALLINPUT, 0);
            }
        } else {
            let handles = [event];
            unsafe {
                MsgWaitForMultipleObjectsEx(1, handles.as_ptr(), timeout, QS_ALLINPUT, 0);
            }
        }
    }

    drop(tray);
    // 只解绑实际注册成功的键：注册失败的动作没有系统句柄可解。
    if let Some(manager) = manager.as_ref() {
        registered.unregister_all(&mut ManagerRegistry { manager });
    }
    crate::hotkey_runtime::remove();
}

#[cfg(windows)]
/// `global_hotkey` 的原生热键。它的 `id` 是「修饰键 + 键码」的稳定哈希，
/// 系统事件、解绑与「是不是同一个键」都按它比较。
type NativeHotKey = global_hotkey::hotkey::HotKey;

#[cfg(windows)]
/// 热键注册器的最小抽象。
///
/// 为什么要这一层：`RegisterHotKey` 依赖 Win32 消息循环，单测里跑不起来；而
/// 「一条失败不影响另一条、失败回退旧键、退出只解绑真正注册过的键」全是与
/// Win32 无关的逐动作状态机。把系统调用挡在 trait 后面，就能用内存假实现覆盖
/// （见 `windows_hotkey_tests::FakeRegistry`）。
trait Registry {
    /// 注册组合键；失败时返回可直接展示在首选项里的中文原因。
    fn register(&mut self, hotkey: crate::hotkey::Hotkey) -> Result<NativeHotKey, String>;
    /// 解绑某个之前注册成功的原生热键。
    fn unregister(&mut self, hotkey: NativeHotKey);
}

#[cfg(windows)]
/// 生产实现：直接转调宿主线程持有的 `GlobalHotKeyManager`。
struct ManagerRegistry<'a> {
    manager: &'a global_hotkey::GlobalHotKeyManager,
}

#[cfg(windows)]
impl Registry for ManagerRegistry<'_> {
    fn register(&mut self, hotkey: crate::hotkey::Hotkey) -> Result<NativeHotKey, String> {
        let native = to_native(hotkey)?;
        self.manager
            .register(native)
            .map_err(|err| format!("无法注册热键 {}：{err}", hotkey.format()))?;
        Ok(native)
    }

    fn unregister(&mut self, hotkey: NativeHotKey) {
        // 解绑失败只可能是句柄已失效（键本来就不在系统里），没有可补救的动作。
        let _ = self.manager.unregister(hotkey);
    }
}

#[cfg(windows)]
/// 单个动作实际生效的绑定。
///
/// 三条信息各司其职：`native` 用于解绑与事件路由，`hotkey` 用于判断
/// 「这次的目标是不是同一个键」，`text` 就是状态文件里的 `actual`。
struct ActionSlot {
    native: NativeHotKey,
    hotkey: crate::hotkey::Hotkey,
    text: String,
}

#[cfg(windows)]
/// 两个动作各自的绑定；`None` 表示该动作当前没有生效绑定。
///
/// 必须逐动作保存：两条 `RegisterHotKey` 是两次独立系统调用，一条被占用
/// （例如 Win11 的 PrintScreen 被截图工具抢走）不该让另一条跟着失效。
/// 用「两条都成功才算注册」的单一字段会让成功的那条被系统吞掉、事件也不路由（DMN-1）。
#[derive(Default)]
struct RegisteredHotkeys {
    snip: Option<ActionSlot>,
    paste: Option<ActionSlot>,
    clipboard: Option<ActionSlot>,
    /// 仍未生效的动作最近一次失败原因。
    ///
    /// 没有单独字段的话，改另一个动作时本轮的错误集里没有它，状态文件就会被写成
    /// `actual: null, error: null`，用户再也看不到「为什么这个键没绑上」（L29）。
    last_error: [Option<String>; 3],
}

#[cfg(windows)]
impl RegisteredHotkeys {
    /// 事件路由：只有真正注册成功的动作才可能收到事件。
    fn command_for(&self, id: u32) -> Option<Command> {
        if self
            .snip
            .as_ref()
            .is_some_and(|slot| slot.native.id() == id)
        {
            return Some(Command::Snip);
        }
        if self
            .paste
            .as_ref()
            .is_some_and(|slot| slot.native.id() == id)
        {
            return Some(Command::Paste);
        }
        if self
            .clipboard
            .as_ref()
            .is_some_and(|slot| slot.native.id() == id)
        {
            return Some(Command::ClipboardHistory);
        }
        None
    }

    /// 干净退出：只解绑真正注册成功的键（失败的动作没有句柄可解）。
    fn unregister_all<R: Registry>(&mut self, registry: &mut R) {
        let slots = [self.snip.take(), self.paste.take(), self.clipboard.take()];
        for slot in slots.into_iter().flatten() {
            registry.unregister(slot.native);
        }
    }

    /// 某个动作当前实际生效的键文本，用于状态文件的 `actual`。
    fn actual_text(&self, action: Action) -> Option<&str> {
        let slot = match action {
            Action::Snip => self.snip.as_ref(),
            Action::Paste => self.paste.as_ref(),
            Action::Clipboard => self.clipboard.as_ref(),
        };
        slot.map(|slot| slot.text.as_str())
    }

    /// 未生效动作保留上一次失败原因；已生效动作随本轮错误集更新（成功即清空）。
    fn retain_unbound_errors(&mut self, status: &mut crate::hotkey_runtime::HotkeyStatus) {
        let bound = [
            self.snip.is_some(),
            self.paste.is_some(),
            self.clipboard.is_some(),
        ];
        let entries = [&mut status.snip, &mut status.paste, &mut status.clipboard];
        for (idx, entry) in entries.into_iter().enumerate() {
            if !bound[idx] && entry.error.is_none() {
                entry.error = self.last_error[idx].clone();
            } else {
                self.last_error[idx] = entry.error.clone();
            }
        }
    }
}

#[cfg(windows)]
/// 两个动作的区分符：只用于在本模块内部按动作取槽位/更新。
#[derive(Clone, Copy)]
enum Action {
    Snip,
    Paste,
    Clipboard,
}

#[cfg(windows)]
/// 一次更新里某个动作的目标与展示信息。
///
/// 把「启动时解析」和「配置变化时 decide」统一成同一种形状，逐动作的应用与
/// 回滚才能只有一份实现。
struct ActionUpdate {
    /// `Some` = 换成这个键；`None` = 沿用当前绑定（绝不退回默认键，DMN-2）。
    target: Option<crate::hotkey::Hotkey>,
    /// 该动作是否启用绑定；false 时注销已有绑定且不注册（剪贴板历史关闭）。
    enabled: bool,
    /// 状态文件里的配置值原文（可能非法，原样展示）。
    configured: Option<String>,
    /// 解析/决策阶段已发现的问题（例如配置值非法但保留了旧绑定）。
    error: Option<String>,
}

#[cfg(windows)]
impl ActionUpdate {
    /// 不重新注册时也能写出的状态：`actual` 由调用方给出当前真实绑定。
    fn status(&self, actual: Option<&str>) -> crate::hotkey_runtime::ActionStatus {
        if !self.enabled {
            return crate::hotkey_runtime::ActionStatus {
                configured: self.configured.clone(),
                actual: None,
                error: None,
            };
        }
        crate::hotkey_runtime::ActionStatus {
            configured: self.configured.clone(),
            actual: actual.map(str::to_string),
            error: self.error.clone(),
        }
    }
}

#[cfg(windows)]
/// 两个动作的更新，结构与 `decide` 的逐动作结果一致。
struct ActionUpdates {
    snip: ActionUpdate,
    paste: ActionUpdate,
    clipboard: ActionUpdate,
}

#[cfg(windows)]
impl ActionUpdates {
    fn get(&self, action: Action) -> &ActionUpdate {
        match action {
            Action::Snip => &self.snip,
            Action::Paste => &self.paste,
            Action::Clipboard => &self.clipboard,
        }
    }
}

#[cfg(windows)]
/// 启动时的更新：此刻没有旧绑定可保留，配置值非法的动作按 `resolve` 的契约
/// 回退默认键，并把原因写进状态。
fn startup_updates(config: &Config) -> ActionUpdates {
    let resolved = crate::hotkey_runtime::resolve(config);
    ActionUpdates {
        snip: ActionUpdate {
            target: Some(resolved.snip),
            enabled: true,
            configured: Some(config.snip_hotkey.clone()),
            error: resolved.snip_error,
        },
        paste: ActionUpdate {
            target: Some(resolved.paste),
            enabled: true,
            configured: Some(config.paste_hotkey.clone()),
            error: resolved.paste_error,
        },
        clipboard: ActionUpdate {
            target: resolved
                .clipboard_enabled
                .then_some(resolved.clipboard),
            enabled: resolved.clipboard_enabled,
            configured: Some(config.clipboard_hotkey.clone()),
            error: if resolved.clipboard_enabled {
                resolved.clipboard_error
            } else {
                None
            },
        },
    }
}

#[cfg(windows)]
/// 配置热键变化时的更新：目标逐动作取自 `decide`。
///
/// `target: None` 必须映射成「不重绑」而不是「重新解析配置」：后者会在新值
/// 非法时把正在生效的自定义键换成默认 F1/F3，违反「非法配置保留旧绑定」（DMN-2）。
fn rebind_updates(
    config: &Config,
    snip: &crate::hotkey_runtime::ActionDecision,
    paste: &crate::hotkey_runtime::ActionDecision,
    clipboard: &crate::hotkey_runtime::ActionDecision,
) -> ActionUpdates {
    let clipboard_enabled = config.clipboard_history_enabled;
    ActionUpdates {
        snip: ActionUpdate {
            target: snip.target,
            enabled: true,
            configured: Some(config.snip_hotkey.clone()),
            error: snip.error.clone(),
        },
        paste: ActionUpdate {
            target: paste.target,
            enabled: true,
            configured: Some(config.paste_hotkey.clone()),
            error: paste.error.clone(),
        },
        clipboard: ActionUpdate {
            target: if clipboard_enabled {
                clipboard.target
            } else {
                None
            },
            enabled: clipboard_enabled,
            configured: Some(config.clipboard_hotkey.clone()),
            error: if clipboard_enabled {
                clipboard.error.clone()
            } else {
                None
            },
        },
    }
}

#[cfg(windows)]
/// 不需要重新注册时也能写出的状态：`actual` 沿用逐动作槽位里的真实绑定，
/// `error` 来自重绑决策（例如配置里的新键非法，但旧绑定仍然有效）。
fn status_without_rebind(
    updates: &ActionUpdates,
    registered: &mut RegisteredHotkeys,
) -> crate::hotkey_runtime::HotkeyStatus {
    use crate::hotkey_runtime::{Backend, HotkeyStatus};

    let mut status = HotkeyStatus::new(Backend::Windows);
    status.snip = updates.snip.status(registered.actual_text(Action::Snip));
    status.paste = updates.paste.status(registered.actual_text(Action::Paste));
    status.clipboard = updates
        .clipboard
        .status(registered.actual_text(Action::Clipboard));
    registered.retain_unbound_errors(&mut status);
    if !updates.clipboard.enabled {
        status.clipboard.actual = None;
        status.clipboard.error = None;
    }
    status
}

#[cfg(windows)]
fn apply_hotkeys(
    manager: Option<&global_hotkey::GlobalHotKeyManager>,
    updates: &ActionUpdates,
    registered: &mut RegisteredHotkeys,
) -> crate::hotkey_runtime::HotkeyStatus {
    use crate::hotkey_runtime::{Backend, HotkeyStatus};

    let Some(manager) = manager else {
        // 管理器都没建起来：两条都不可能有真实绑定，原因对两条相同。
        // `actual` 仍取自槽位（启动时为空），绝不谎报。
        let mut status = HotkeyStatus::new(Backend::Windows);
        let reason = "全局热键不可用（无法创建 RegisterHotKey 管理器）";
        for action in [Action::Snip, Action::Paste, Action::Clipboard] {
            let update = updates.get(action);
            let mut action_status = update.status(registered.actual_text(action));
            if update.enabled {
                action_status.error = Some(combine_errors(update.error.as_deref(), reason));
            }
            match action {
                Action::Snip => status.snip = action_status,
                Action::Paste => status.paste = action_status,
                Action::Clipboard => status.clipboard = action_status,
            }
        }
        registered.retain_unbound_errors(&mut status);
        if !updates.clipboard.enabled {
            status.clipboard.actual = None;
            status.clipboard.error = None;
        }
        return status;
    };

    let mut registry = ManagerRegistry { manager };
    let mut status = apply_updates(&mut registry, updates, registered);
    registered.retain_unbound_errors(&mut status);
    if !updates.clipboard.enabled {
        status.clipboard.actual = None;
        status.clipboard.error = None;
        registered.last_error[2] = None;
    }
    status
}

#[cfg(windows)]
/// 逐动作应用更新。注册器通过 trait 传入，单测可以用内存假实现覆盖
/// 「一条失败不影响另一条」「交换两个键」这类逻辑。
///
/// 分两阶段是硬约束：先把所有要换绑的旧键放掉，再逐个注册新键。
/// 若逐个「解绑旧的 → 注册新的」，把截图与贴图键互换（F1↔F3）时，
/// 先处理的动作会撞上另一个还没让位的键，两边一起失败。
fn apply_updates<R: Registry>(
    registry: &mut R,
    updates: &ActionUpdates,
    registered: &mut RegisteredHotkeys,
) -> crate::hotkey_runtime::HotkeyStatus {
    use crate::hotkey_runtime::{Backend, HotkeyStatus};

    let mut status = HotkeyStatus::new(Backend::Windows);

    // 阶段一：只处理真的要换键的动作；目标为空或与当前键相同都不动注册。
    let snip_target = desired_target(&updates.snip, &registered.snip);
    let paste_target = desired_target(&updates.paste, &registered.paste);
    let clipboard_target = if updates.clipboard.enabled {
        desired_target(&updates.clipboard, &registered.clipboard)
    } else {
        None
    };
    let snip_previous = snip_target.and_then(|_| registered.snip.take());
    let paste_previous = paste_target.and_then(|_| registered.paste.take());
    let clipboard_previous = if updates.clipboard.enabled {
        clipboard_target.and_then(|_| registered.clipboard.take())
    } else {
        // 关闭剪贴板历史：注销第三个键；不能像普通重绑那样只解绑「要换的键」。
        registered.clipboard.take()
    };
    for previous in [
        snip_previous.as_ref(),
        paste_previous.as_ref(),
        clipboard_previous.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        registry.unregister(previous.native);
    }

    // 阶段二：注册新键；失败就把自己的旧键装回去，互不干扰。
    status.snip = apply_action(
        registry,
        &updates.snip,
        &mut registered.snip,
        snip_target,
        snip_previous,
    );
    status.paste = apply_action(
        registry,
        &updates.paste,
        &mut registered.paste,
        paste_target,
        paste_previous,
    );
    status.clipboard = apply_action(
        registry,
        &updates.clipboard,
        &mut registered.clipboard,
        clipboard_target,
        clipboard_previous,
    );
    if !updates.clipboard.enabled {
        status.clipboard.actual = None;
        status.clipboard.error = None;
        registered.last_error[2] = None;
    }
    status
}

#[cfg(windows)]
/// 这个动作本次是否真的要换键。
///
/// 目标为空表示「沿用当前绑定」；目标与当前键规范化后相同则不必解绑重绑——
/// 解绑再注册只会让键短暂失效，还可能在这段窗口里被别的程序抢走。
fn desired_target(
    update: &ActionUpdate,
    slot: &Option<ActionSlot>,
) -> Option<crate::hotkey::Hotkey> {
    let target = update.target?;
    if slot.as_ref().is_some_and(|slot| slot.hotkey == target) {
        return None;
    }
    Some(target)
}

#[cfg(windows)]
/// 注册一个动作的新键（旧键已在阶段一解绑），返回它写进状态文件的结果。
///
/// 新键失败时把 `previous` 装回去：用户改错一个键不能连原来的绑定一起失去；
/// 装不回则如实写「没有生效绑定」，绝不谎报 `actual`（DMN-13）。
fn apply_action<R: Registry>(
    registry: &mut R,
    update: &ActionUpdate,
    slot: &mut Option<ActionSlot>,
    target: Option<crate::hotkey::Hotkey>,
    previous: Option<ActionSlot>,
) -> crate::hotkey_runtime::ActionStatus {
    if !update.enabled {
        // 阶段一已解绑并取走旧槽位；关闭状态不注册新键，状态里也不留旧 error。
        *slot = None;
        return update.status(None);
    }
    let mut status = update.status(slot.as_ref().map(|slot| slot.text.as_str()));

    let Some(target) = target else {
        // 沿用当前绑定：只刷新 configured/error，不碰注册器。
        return status;
    };

    match registry.register(target) {
        Ok(native) => {
            let text = target.format();
            status.actual = Some(text.clone());
            *slot = Some(ActionSlot {
                native,
                hotkey: target,
                text,
            });
        }
        Err(err) => {
            status.error = Some(combine_errors(update.error.as_deref(), &err));
            match previous {
                Some(previous) => match registry.register(previous.hotkey) {
                    Ok(native) => {
                        status.actual = Some(previous.text.clone());
                        *slot = Some(ActionSlot {
                            native,
                            hotkey: previous.hotkey,
                            text: previous.text,
                        });
                    }
                    Err(rollback) => {
                        status.actual = None;
                        status.error = Some(combine_errors(
                            status.error.as_deref(),
                            &format!("旧绑定 {} 也无法恢复：{rollback}", previous.text),
                        ));
                    }
                },
                None => status.actual = None,
            }
        }
    }
    status
}

#[cfg(windows)]
/// 拼接两段错误：解析阶段与注册阶段的问题都要在首选项里看得到。
fn combine_errors(previous: Option<&str>, next: &str) -> String {
    match previous {
        Some(previous) => format!("{previous}；{next}"),
        None => next.to_string(),
    }
}

#[cfg(all(test, windows))]
mod windows_hotkey_tests {
    use super::*;
    use crate::hotkey::Hotkey;
    use crate::hotkey_runtime::Backend;

    /// 内存注册器：模拟 `RegisterHotKey` 的两类失败——组合键被别的程序占用，
    /// 或本进程已在同一个键上持有注册；并记录调用顺序，用来断言重绑范围。
    struct FakeRegistry {
        /// 被模拟成「已被别的程序占用」的组合键。
        busy: Vec<NativeHotKey>,
        /// 本注册器当前持有的键：重复注册必须失败，与 `RegisterHotKey` 一致。
        held: Vec<NativeHotKey>,
        log: Vec<String>,
    }

    impl FakeRegistry {
        fn new(busy: &[&str]) -> Self {
            Self {
                busy: busy.iter().map(|text| native(hotkey(text))).collect(),
                held: Vec::new(),
                log: Vec::new(),
            }
        }

        fn calls(&self) -> Vec<&str> {
            self.log.iter().map(String::as_str).collect()
        }
    }

    impl Registry for FakeRegistry {
        fn register(&mut self, hotkey: Hotkey) -> Result<NativeHotKey, String> {
            // 原生热键的 id 由「修饰键 + 键码」决定，占用判定按整个值比较即可。
            let native = native(hotkey);
            self.log.push(format!("register:{}", hotkey.format()));
            if self.busy.contains(&native) || self.held.contains(&native) {
                return Err(format!(
                    "无法注册热键 {}：该组合键已被占用",
                    hotkey.format()
                ));
            }
            self.held.push(native);
            Ok(native)
        }

        fn unregister(&mut self, hotkey: NativeHotKey) {
            self.log.push("unregister".to_string());
            self.held.retain(|held| *held != hotkey);
        }
    }

    fn hotkey(text: &str) -> Hotkey {
        Hotkey::parse(text).unwrap()
    }

    fn native(hotkey: Hotkey) -> NativeHotKey {
        to_native(hotkey).unwrap()
    }

    fn slot(text: &str) -> ActionSlot {
        let hotkey = hotkey(text);
        ActionSlot {
            native: native(hotkey),
            hotkey,
            text: hotkey.format(),
        }
    }

    fn update(target: Option<&str>, configured: &str) -> ActionUpdate {
        ActionUpdate {
            target: target.map(hotkey),
            enabled: true,
            configured: Some(configured.to_string()),
            error: None,
        }
    }

    #[test]
    fn hotkey_without_target_keeps_the_working_binding() {
        // DMN-2：`target: None` 是「沿用当前绑定」，不能借机重新注册默认键。
        let mut registry = FakeRegistry::new(&[]);
        let mut registered = RegisteredHotkeys {
            snip: Some(slot("Ctrl+F9")),
            paste: None,
            ..Default::default()
        };
        let mut decision = update(None, "Ctrl+多媒体键");
        decision.error = Some("配置的截图热键「Ctrl+多媒体键」非法；保留原绑定 Ctrl+F9".into());
        let updates = ActionUpdates {
            snip: decision,
            paste: update(None, "F3"),
            clipboard: update(None, "Alt+V"),
        };

        let status = apply_updates(&mut registry, &updates, &mut registered);

        assert_eq!(status.snip.configured.as_deref(), Some("Ctrl+多媒体键"));
        assert_eq!(status.snip.actual.as_deref(), Some("Ctrl+F9"));
        assert!(status.snip.error.is_some());
        assert_eq!(registered.snip.as_ref().unwrap().hotkey, hotkey("Ctrl+F9"));
        assert!(
            registry.calls().is_empty(),
            "沿用绑定不应触碰注册器: {:?}",
            registry.calls()
        );
    }

    #[test]
    fn identical_target_is_not_rebound() {
        // 解绑再注册同一个键会让键短暂失效，还可能被别人抢走。
        let mut registry = FakeRegistry::new(&[]);
        let mut registered = RegisteredHotkeys {
            snip: Some(slot("F1")),
            paste: None,
            ..Default::default()
        };
        let updates = ActionUpdates {
            snip: update(Some("F1"), "F1"),
            paste: update(None, "F3"),
            clipboard: update(None, "Alt+V"),
        };

        let status = apply_updates(&mut registry, &updates, &mut registered);

        assert_eq!(status.snip.actual.as_deref(), Some("F1"));
        assert_eq!(status.snip.error, None);
        assert!(registry.calls().is_empty());
    }

    #[test]
    fn rebinding_unregisters_the_old_key_before_registering() {
        let mut registry = FakeRegistry::new(&[]);
        let mut registered = RegisteredHotkeys {
            snip: Some(slot("F1")),
            paste: None,
            ..Default::default()
        };
        let updates = ActionUpdates {
            snip: update(Some("Ctrl+F9"), "Ctrl+F9"),
            paste: update(None, "F3"),
            clipboard: update(None, "Alt+V"),
        };

        let status = apply_updates(&mut registry, &updates, &mut registered);

        assert_eq!(status.snip.actual.as_deref(), Some("Ctrl+F9"));
        assert_eq!(registry.calls(), vec!["unregister", "register:Ctrl+F9"]);
        assert_eq!(registered.snip.as_ref().unwrap().hotkey, hotkey("Ctrl+F9"));
    }

    #[test]
    fn swapping_the_two_hotkeys_works() {
        // 两个阶段必须先全部解绑：逐个「解绑旧键再注册新键」时，
        // 先处理的动作会撞上另一个还没让位的键，F1↔F3 互换会一起失败。
        let mut registry = FakeRegistry::new(&[]);
        let mut registered = RegisteredHotkeys {
            snip: Some(slot("F1")),
            paste: Some(slot("F3")),
            ..Default::default()
        };
        let updates = ActionUpdates {
            snip: update(Some("F3"), "F3"),
            paste: update(Some("F1"), "F1"),
            clipboard: update(None, "Alt+V"),
        };

        let status = apply_updates(&mut registry, &updates, &mut registered);

        assert_eq!(status.snip.actual.as_deref(), Some("F3"));
        assert_eq!(status.paste.actual.as_deref(), Some("F1"));
        assert_eq!(
            registry.calls(),
            vec!["unregister", "unregister", "register:F3", "register:F1"]
        );
    }

    #[test]
    fn one_failing_action_does_not_disable_the_other() {
        // DMN-1：贴图键被占用时，截图键仍要注册成功、仍要能路由事件。
        let mut registry = FakeRegistry::new(&["F3"]);
        let mut registered = RegisteredHotkeys::default();
        let updates = ActionUpdates {
            snip: update(Some("F1"), "F1"),
            paste: update(Some("F3"), "F3"),
            clipboard: update(None, "Alt+V"),
        };

        let status = apply_updates(&mut registry, &updates, &mut registered);

        assert_eq!(status.snip.actual.as_deref(), Some("F1"));
        assert_eq!(status.snip.error, None);
        assert_eq!(status.paste.actual, None);
        let paste_error = status.paste.error.unwrap_or_default();
        assert!(paste_error.contains("F3"), "{paste_error}");

        // 路由只看真正注册成功的动作。
        assert!(matches!(
            registered.command_for(native(hotkey("F1")).id()),
            Some(Command::Snip)
        ));
        assert!(registered.command_for(native(hotkey("F3")).id()).is_none());
        assert_eq!(registered.actual_text(Action::Paste), None);
    }

    #[test]
    fn failed_rebind_restores_the_previous_binding() {
        let mut registry = FakeRegistry::new(&["Ctrl+F10"]);
        let mut registered = RegisteredHotkeys {
            snip: Some(slot("Ctrl+F9")),
            paste: None,
            ..Default::default()
        };
        let updates = ActionUpdates {
            snip: update(Some("Ctrl+F10"), "Ctrl+F10"),
            paste: update(None, "F3"),
            clipboard: update(None, "Alt+V"),
        };

        let status = apply_updates(&mut registry, &updates, &mut registered);

        // 新键失败：actual 仍是旧键，error 说明新键为什么不行（DMN-13）。
        let snip = status.snip;
        assert_eq!(snip.actual.as_deref(), Some("Ctrl+F9"));
        let error = snip.error.unwrap_or_default();
        assert!(error.contains("Ctrl+F10"), "{error}");
        assert_eq!(registered.snip.as_ref().unwrap().hotkey, hotkey("Ctrl+F9"));
        assert_eq!(
            registry.calls(),
            vec!["unregister", "register:Ctrl+F10", "register:Ctrl+F9"]
        );
    }

    #[test]
    fn losing_both_bindings_does_not_claim_an_actual_key() {
        // 新键被占用、旧键在解绑后也被抢走：必须如实写「没有生效绑定」。
        let mut registry = FakeRegistry::new(&["Ctrl+F10", "Ctrl+F9"]);
        let mut registered = RegisteredHotkeys {
            snip: Some(slot("Ctrl+F9")),
            paste: None,
            ..Default::default()
        };
        let updates = ActionUpdates {
            snip: update(Some("Ctrl+F10"), "Ctrl+F10"),
            paste: update(None, "F3"),
            clipboard: update(None, "Alt+V"),
        };

        let status = apply_updates(&mut registry, &updates, &mut registered);

        assert_eq!(status.snip.actual, None);
        assert!(registered.snip.is_none());
        let error = status.snip.error.unwrap_or_default();
        assert!(error.contains("Ctrl+F10"), "{error}");
        assert!(error.contains("无法恢复"), "{error}");
    }

    #[test]
    fn shutdown_unregisters_only_the_registered_key() {
        let mut registry = FakeRegistry::new(&[]);
        let mut registered = RegisteredHotkeys {
            snip: Some(slot("F1")),
            paste: None,
            ..Default::default()
        };

        registered.unregister_all(&mut registry);

        assert_eq!(registry.calls(), vec!["unregister"]);
        assert!(registered.snip.is_none());
        assert!(registered.paste.is_none());
    }

    #[test]
    fn status_without_rebind_reports_per_action_actual_and_errors() {
        let mut registered = RegisteredHotkeys {
            snip: Some(slot("Ctrl+F9")),
            paste: None,
            ..Default::default()
        };
        let updates = ActionUpdates {
            snip: ActionUpdate {
                target: None,
                enabled: true,
                configured: Some("Ctrl+多媒体键".into()),
                error: Some("配置的截图热键「Ctrl+多媒体键」非法；保留原绑定 Ctrl+F9".into()),
            },
            paste: update(None, "F3"),
            clipboard: update(None, "Alt+V"),
        };

        let status = status_without_rebind(&updates, &mut registered);

        assert_eq!(status.backend, Backend::Windows);
        assert_eq!(status.snip.configured.as_deref(), Some("Ctrl+多媒体键"));
        assert_eq!(status.snip.actual.as_deref(), Some("Ctrl+F9"));
        let error = status.snip.error.unwrap_or_default();
        assert!(error.contains("保留原绑定"), "{error}");
        // 没有注册成功的动作不能凭空写出 actual。
        assert_eq!(status.paste.actual, None);
        assert_eq!(status.paste.error, None);
    }

    #[test]
    fn rebinding_one_action_keeps_the_other_actions_failure_reason() {
        // L29：只改 snip 时，paste 此前「注册失败」的原因不能被写成 error: null。
        let mut registered = RegisteredHotkeys {
            snip: Some(slot("Ctrl+F9")),
            paste: None,
            ..Default::default()
        };
        registered.last_error[1] = Some("注册「F3」失败：被其他程序占用".into());

        let updates = ActionUpdates {
            snip: update(None, "Ctrl+F9"),
            paste: update(None, "F3"),
            clipboard: update(None, "Alt+V"),
        };
        let status = status_without_rebind(&updates, &mut registered);

        assert_eq!(status.paste.actual, None);
        let error = status.paste.error.unwrap_or_default();
        assert!(error.contains("被其他程序占用"), "保留失败原因：{error}");
    }

    #[test]
    fn disabled_clipboard_unregisters_only_the_third_key() {
        let mut registry = FakeRegistry::new(&[]);
        let mut registered = RegisteredHotkeys {
            snip: Some(slot("F1")),
            paste: Some(slot("F3")),
            clipboard: Some(slot("Alt+V")),
            ..Default::default()
        };
        let updates = ActionUpdates {
            snip: update(None, "F1"),
            paste: update(None, "F3"),
            clipboard: ActionUpdate {
                target: None,
                enabled: false,
                configured: Some("Alt+V".into()),
                error: None,
            },
        };

        let status = apply_updates(&mut registry, &updates, &mut registered);

        assert_eq!(registry.calls(), vec!["unregister"]);
        assert!(registered.clipboard.is_none());
        assert_eq!(status.clipboard.actual, None);
        assert_eq!(status.clipboard.error, None);
        assert_eq!(status.snip.actual.as_deref(), Some("F1"));
        assert_eq!(status.paste.actual.as_deref(), Some("F3"));
        assert!(matches!(
            registered.command_for(native(hotkey("F1")).id()),
            Some(Command::Snip)
        ));
        assert!(matches!(
            registered.command_for(native(hotkey("F3")).id()),
            Some(Command::Paste)
        ));
    }

    #[test]
    fn startup_falls_back_to_the_default_key_only_for_the_invalid_action() {
        let config = Config {
            snip_hotkey: "Ctrl+多媒体键".into(),
            paste_hotkey: "Alt+F3".into(),
            ..Default::default()
        };

        let updates = startup_updates(&config);

        assert_eq!(updates.snip.target, Some(hotkey("F1")));
        assert_eq!(updates.paste.target, Some(hotkey("Alt+F3")));
        assert!(updates.snip.error.is_some());
        assert_eq!(updates.paste.error, None);
    }

    #[test]
    fn rebind_targets_come_from_the_decision_not_from_defaults() {
        // DMN-2：新值非法时 decide 给出 `target: None`，这里绝不能重新
        // `resolve(config)` 出默认 F1/F3，把正在生效的自定义键换掉。
        let old = Config {
            snip_hotkey: "Ctrl+F9".into(),
            ..Default::default()
        };
        let new = Config {
            snip_hotkey: "Ctrl+多媒体键".into(),
            ..old.clone()
        };
        let crate::hotkey_runtime::RebindDecision::Rebind { snip, paste, clipboard } =
            crate::hotkey_runtime::decide(&old, &new)
        else {
            panic!("热键字段变了必须进入重绑分支");
        };

        let updates = rebind_updates(&new, &snip, &paste, &clipboard);

        assert_eq!(updates.snip.target, None, "非法新值必须保留旧绑定");
        assert!(updates.snip.error.is_some());
        assert_eq!(updates.paste.target, None);
    }
}

#[cfg(all(test, windows))]
mod host_failure_tests {
    use super::*;

    #[test]
    fn panic_text_prefers_the_payload_message() {
        // 通知/日志里必须能看到 panic 的真实原因，而不是只剩「异常退出」。
        let text: &str = "托盘初始化失败";
        assert_eq!(panic_payload_text(&text), "托盘初始化失败");

        let owned = String::from("热键注册失败");
        assert_eq!(panic_payload_text(&owned), "热键注册失败");

        // 自定义 payload 没有可读文本，但不能让格式化本身再 panic。
        let opaque = 42u32;
        assert_eq!(panic_payload_text(&opaque), "未知原因");
    }
}

/// 托盘图标：与 exe、窗口图标共用 `brand` 里的同一张母版。
///
/// 为什么不再手画：旧版是代码里 SDF 画的两张卡片，和资源管理器里的 exe 图标
/// 对不上；现在三处都出自 `packaging/make-icon.py`，换色/改形只改一处。
#[cfg(windows)]
fn tray_icon_rgba(size: i32) -> Vec<u8> {
    crate::brand::rgba(size.max(1) as u32)
}

#[cfg(target_os = "linux")]
struct LinuxHost {
    tx: Sender<Command>,
    hotkeys: super::hotkeys::Controller,
    /// 命令通道的生存期守卫：Drop 时删除 socket。
    _ipc: Option<super::ipc::ListenerGuard>,
}

#[cfg(target_os = "linux")]
impl LinuxHost {
    fn start(tx: Sender<Command>, config: &Config) -> Self {
        // GNOME 自定义快捷键通过命令通道触发 daemon；必须在注册热键之前就绪，
        // 否则登录后第一次按 F1 可能落到「daemon 还没开始监听」的窗口期。
        let ipc = match super::ipc::start(tx.clone()) {
            Ok(guard) => Some(guard),
            Err(err) => {
                eprintln!("pin-tool: 本地命令通道不可用: {err:#}");
                None
            }
        };

        // 托盘依赖 StatusNotifierItem 宿主（GNOME 需要 AppIndicator 扩展）。
        // 宿主晚于 daemon 就绪（或用户中途启停扩展）都由 ksni 自己等/重注册，
        // 这里只在会话总线级错误时短暂重试。
        super::tray::spawn_tray_when_ready(tx.clone());

        // 热键后端初始化失败不会终止守护进程：托盘、snip/paste 子进程管理照常，
        // 失败原因写进运行时状态文件供首选项展示。
        let hotkeys = super::hotkeys::Controller::start(tx.clone(), config);
        super::hotkeys::spawn_config_watcher(tx.clone(), config);

        Self {
            tx,
            hotkeys,
            _ipc: ipc,
        }
    }
}

#[cfg(target_os = "linux")]
impl Host for LinuxHost {
    fn reload(&mut self, config: &Config) {
        // 重新读盘而不是复用轮询线程的值：保存与轮询之间有竞态，
        // 以主循环读到的完整配置为准。剪贴板开关独立于热键重建，先同步。
        crate::clipboard_history::sync_enabled(config.clipboard_history_enabled);
        if self.hotkeys.needs_restart(config) {
            // hotkey_backend 变化不能靠 reload 原地切换：
            // 需要先解绑旧后端（portal 会话 / gsettings 条目）再注册新后端。
            self.restart_hotkeys(config);
            return;
        }
        self.hotkeys.reload(config);
        // 线程可能已经因为会话总线不可用而退出：此时 Reload 消息发不进去，
        // 只有重建控制器才可能恢复（否则后端永远显示可用、改键毫无反应）。
        if !self.hotkeys.is_alive() {
            crate::debug_log!("hotkey: 后端线程已退出，重建控制器");
            self.restart_hotkeys(config);
        }
    }

    fn shutdown(&mut self) {
        // 干净退出时删除状态文件，避免首选项展示上一次的「当前实际」。
        self.hotkeys.shutdown();
        crate::clipboard_history::shutdown_panel();
        crate::clipboard_history::shutdown_watcher();
    }
}

#[cfg(target_os = "linux")]
impl LinuxHost {
    /// 解绑旧后端并按新配置重建控制器。
    fn restart_hotkeys(&mut self, config: &Config) {
        self.hotkeys.shutdown();
        self.hotkeys = super::hotkeys::Controller::start(self.tx.clone(), config);
    }
}
