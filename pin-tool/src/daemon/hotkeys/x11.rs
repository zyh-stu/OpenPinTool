//! X11 全局热键：自管 XGrabKey 线程，可解绑后重绑，并能在后端线程退出时自愈。
//!
//! 为什么不再用 `global-hotkey` 的 X11 实现：它的注册线程在初始化失败或意外退出时
//! 会直接消失，而 `register()` 忽略“发送线程已断开”的错误，返回 Ok；结果状态文件
//! 谎报 `actual = F1 / error = null`，按键却落到桌面环境的 F1 帮助上。这里自己持有
//! 连接和监听线程：
//! - 初始化/注册失败通过同步应答返回真实错误；
//! - 线程退出立即可见（`is_alive`），并主动请求主循环重建后端；
//! - 重绑沿用同一连接，支持 F1/F3 互换和失败回滚。
//!
//! 注意：热键事件线程是独立线程；Daemon 退出时通过 `Grabber::drop` 发 Shutdown 并
//! join，连接关闭后 X server 会释放所有 grab。

use anyhow::{anyhow, bail, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, KeyButMask, Keycode, ModMask, Window};
use x11rb::protocol::{ErrorKind, Event};
use x11rb::rust_connection::RustConnection;

use super::{merge_outcome, suggest_manual_binding, Outcome};
use crate::config::Config;
use crate::daemon::Command;
use crate::hotkey::{Hotkey, Key, Modifiers};
use crate::hotkey_runtime::{decide_with_actual, resolve, Backend, RebindDecision};

/// X11 键事件里需要忽略的锁定键状态：NumLock / CapsLock 组合。
///
/// XGrabKey 要求修饰键精确匹配；用户开着 NumLock/CapsLock 时事件 state 会带上
/// 对应 mask。必须对 0 / NumLock / CapsLock / 两者同时 四种状态都注册。
fn ignored_mods() -> [ModMask; 4] {
    [
        ModMask::default(),
        ModMask::M2, // NumLock
        ModMask::LOCK,
        ModMask::M2 | ModMask::LOCK,
    ]
}

/// 把模型修饰键映射到 X11 ModMask。
fn modifier_mask(modifiers: Modifiers) -> ModMask {
    let mut mask = ModMask::default();
    if modifiers.ctrl() {
        mask |= ModMask::CONTROL;
    }
    if modifiers.alt() {
        mask |= ModMask::M1;
    }
    if modifiers.shift() {
        mask |= ModMask::SHIFT;
    }
    if modifiers.super_key() {
        mask |= ModMask::M4;
    }
    mask
}

/// 模型按键 → X11 keysym（标准 X11 键符值）。
///
/// 只做显式穷举；未支持的按键返回 `None`，绝不悄悄退回某个占位键。
fn keysym_for_key(key: Key) -> Option<u32> {
    Some(match key {
        Key::Letter(c) if c.is_ascii_uppercase() => c as u32,
        Key::Letter(c) if c.is_ascii_lowercase() => c.to_ascii_uppercase() as u32,
        Key::Digit(d) if d <= 9 => 0x30 + u32::from(d),
        Key::Function(n) if (1..=24).contains(&n) => 0xFFBE + u32::from(n - 1),
        Key::PrintScreen => 0xFF61,
        Key::Insert => 0xFF63,
        Key::Delete => 0xFF9F,
        Key::Home => 0xFF50,
        Key::End => 0xFF57,
        Key::PageUp => 0xFF55,
        Key::PageDown => 0xFF56,
        Key::Up => 0xFF52,
        Key::Down => 0xFF54,
        Key::Left => 0xFF51,
        Key::Right => 0xFF53,
        Key::Space => 0x20,
        Key::Tab => 0xFF09,
        _ => return None,
    })
}

/// 在 X server 的键盘映射表里找 keysym 对应的 keycode。
fn keysym_to_keycode(conn: &RustConnection, keysym: u32) -> Result<Option<Keycode>, String> {
    let setup = conn.setup();
    let min = setup.min_keycode;
    let max = setup.max_keycode;
    if max < min {
        return Ok(None);
    }
    let count = max - min + 1;
    let reply = conn
        .get_keyboard_mapping(min, count)
        .map_err(|err| format!("读取 X11 键盘映射失败：{err}"))?
        .reply()
        .map_err(|err| format!("读取 X11 键盘映射失败：{err}"))?;
    let per = reply.keysyms_per_keycode as usize;
    if per == 0 {
        return Ok(None);
    }
    for (index, chunk) in reply.keysyms.chunks(per).enumerate() {
        if chunk.contains(&keysym) {
            let code = u16::from(min) + index as u16;
            if code <= u16::from(max) {
                return Ok(Some(code as Keycode));
            }
            break;
        }
    }
    Ok(None)
}

/// 一个动作的当前绑定模型值；X11 侧不再持有第三方库的 HotKey。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Binding {
    model: Hotkey,
}

impl Binding {
    fn new(model: Hotkey) -> Result<Self, String> {
        if keysym_for_key(model.key()).is_none() {
            return Err(format!("热键「{}」无法映射到系统键码", model.format()));
        }
        Ok(Self { model })
    }

    fn label(self) -> String {
        self.model.format()
    }
}

/// 把模型热键换成可注册的绑定；映射失败时保留当前绑定并给出按动作定位的错误。
fn desired_binding(
    target: Option<Hotkey>,
    current: Option<Binding>,
    error: &mut Option<String>,
) -> Option<Binding> {
    let Some(hotkey) = target else {
        return current;
    };
    match Binding::new(hotkey) {
        Ok(binding) => Some(binding),
        Err(message) => {
            *error = Some(message);
            current
        }
    }
}

/// 注册失败后恢复上一组绑定时的错误文案。
fn restored_error(existing: Option<String>, previous: Binding) -> String {
    match existing {
        Some(error) => format!("{error}；已恢复「{}」", previous.label()),
        None => format!(
            "新热键未生效（同组其他热键注册失败）；已恢复「{}」",
            previous.label()
        ),
    }
}

enum GrabCommand {
    Register {
        slot: usize,
        hotkey: Hotkey,
        reply: SyncSender<Result<(), String>>,
    },
    Unregister {
        slot: usize,
        reply: SyncSender<()>,
    },
    Shutdown,
}

struct Grabbed {
    keycode: Keycode,
    mods: ModMask,
    pressed: bool,
}

/// 持有 X11 热键监听线程的句柄。
///
/// `tx` 断开会立刻让 `send` 返回 Err，不会出现旧实现那种“线程没了但注册还报成功”。
struct Grabber {
    tx: Sender<GrabCommand>,
    alive: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Grabber {
    fn start(command_tx: Sender<Command>) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<GrabCommand>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let alive = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let alive_thread = alive.clone();
        let shutdown_thread = shutdown.clone();
        let shutdown_outer = shutdown.clone();
        let ready_tx_thread = ready_tx;

        let join = std::thread::Builder::new()
            .name("pin-tool-hotkey".into())
            .spawn(move || {
                let started = Arc::new(AtomicBool::new(false));
                let started_thread = started.clone();
                let inner_alive = alive_thread.clone();
                let inner_shutdown = shutdown_thread.clone();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    worker(
                        rx,
                        command_tx.clone(),
                        ready_tx_thread,
                        inner_alive,
                        inner_shutdown,
                        started_thread,
                    );
                }));
                alive_thread.store(false, Ordering::SeqCst);
                if result.is_err() {
                    crate::debug_log!("hotkey: X11 热键线程 panic，将重建后端");
                }
                if started.load(Ordering::SeqCst) && !shutdown_thread.load(Ordering::SeqCst) {
                    crate::debug_log!("hotkey: X11 热键线程退出，通知主循环重建");
                    let _ = command_tx.send(Command::ReloadConfig);
                }
            })
            .map_err(|err| format!("无法启动 X11 热键线程：{err}"))?;

        // 等线程完成 X 连接与 XKB 初始化，把真实失败原因回报给调用方。
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                tx,
                alive,
                shutdown: shutdown_outer,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                shutdown_outer.store(true, Ordering::SeqCst);
                let _ = tx.send(GrabCommand::Shutdown);
                let _ = join.join();
                Err("X11 热键线程初始化超时".into())
            }
        }
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn register(&mut self, slot: usize, hotkey: Hotkey) -> Result<(), String> {
        if !self.is_alive() {
            return Err("X11 热键后端线程已退出".into());
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.tx
            .send(GrabCommand::Register {
                slot,
                hotkey,
                reply: reply_tx,
            })
            .map_err(|_| "X11 热键后端线程已退出".to_string())?;
        reply_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| "X11 热键注册超时".to_string())?
    }

    fn unregister(&mut self, slot: usize) {
        if !self.is_alive() {
            return;
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let _ = self.tx.send(GrabCommand::Unregister {
            slot,
            reply: reply_tx,
        });
        let _ = reply_rx.recv_timeout(Duration::from_secs(1));
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = self.tx.send(GrabCommand::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// 热键线程主体：独占一条 X11 连接，处理 grab/ungrab 命令与键盘事件。
///
/// 初始化失败时把具体原因发给 `ready_tx` 并结束；成功后在 `started` 置真，
/// 让外层知道“之后的退出属于运行期故障”，可安全请求重建。
fn worker(
    rx: Receiver<GrabCommand>,
    command_tx: Sender<Command>,
    ready_tx: SyncSender<Result<(), String>>,
    alive: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
) {
    let setup = (|| -> Result<(RustConnection, Window), String> {
        let (conn, screen) = RustConnection::connect(None)
            .map_err(|err| format!("无法连接 X11（DISPLAY 不可用？）：{err}"))?;
        let root = conn.setup().roots[screen].root;
        Ok((conn, root))
    })();

    let (conn, root) = match setup {
        Ok(pair) => pair,
        Err(err) => {
            shutdown.store(true, Ordering::SeqCst);
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    // 持续按住热键时，可检测自动重复能让我们把重复 KeyPress 当作一次按下；
    // 极老/定制 X server 不支持 XKB 时不让整个热键系统不可用，只记录日志继续。
    if let Err(err) = enable_detectable_autorepeat(&conn) {
        crate::debug_log!("hotkey: X11 可检测自动重复不可用，继续使用基础 XGrabKey：{err}");
    }

    alive.store(true, Ordering::SeqCst);
    started.store(true, Ordering::SeqCst);
    let _ = ready_tx.send(Ok(()));

    let mut grabbed: [Option<Grabbed>; 3] = [None, None, None];
    loop {
        // 先排空事件，再收命令；事件处理中只读 grabbed，避免与注册互相借冲突。
        let mut events = Vec::new();
        loop {
            match conn.poll_for_event() {
                Ok(Some(event)) => events.push(event),
                Ok(None) => break,
                Err(err) => {
                    crate::debug_log!("hotkey: X11 连接读取失败：{err}");
                    return;
                }
            }
        }
        process_events(&events, &mut grabbed, &command_tx);

        loop {
            match rx.try_recv() {
                Ok(GrabCommand::Register {
                    slot,
                    hotkey,
                    reply,
                }) => {
                    let result = register_hotkey(&conn, root, &mut grabbed, slot, hotkey);
                    let _ = reply.send(result);
                }
                Ok(GrabCommand::Unregister { slot, reply }) => {
                    unregister_slot(&conn, root, &mut grabbed, slot);
                    let _ = reply.send(());
                }
                Ok(GrabCommand::Shutdown) => {
                    shutdown.store(true, Ordering::SeqCst);
                    unregister_all(&conn, root, &mut grabbed);
                    return;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    shutdown.store(true, Ordering::SeqCst);
                    unregister_all(&conn, root, &mut grabbed);
                    return;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn enable_detectable_autorepeat(conn: &RustConnection) -> Result<(), String> {
    use x11rb::protocol::xkb::{ConnectionExt as _, PerClientFlag, ID};
    conn.xkb_use_extension(1, 0)
        .map_err(|err| err.to_string())?
        .reply()
        .map_err(|err| err.to_string())?;
    conn.xkb_per_client_flags(
        ID::USE_CORE_KBD.into(),
        PerClientFlag::DETECTABLE_AUTO_REPEAT,
        PerClientFlag::DETECTABLE_AUTO_REPEAT,
        Default::default(),
        Default::default(),
        Default::default(),
    )
    .map_err(|err| err.to_string())?
    .reply()
    .map_err(|err| err.to_string())?;
    Ok(())
}

/// 处理一批 X 事件；成对同时间戳的 Release+Press 是 XKB 自动重复，跳过它。
fn process_events(events: &[Event], grabbed: &mut [Option<Grabbed>; 3], tx: &Sender<Command>) {
    let full_mask = KeyButMask::CONTROL | KeyButMask::SHIFT | KeyButMask::MOD4 | KeyButMask::MOD1;
    let mut i = 0;
    while i < events.len() {
        // DetectableAutoRepeat 下按住键会产生同时间戳的 KeyRelease+KeyPress；
        // 不跳过会把一次长按变成连续触发。不同时间戳的物理松开/再按正常处理。
        if let Event::KeyRelease(release) = &events[i] {
            if let Some(Event::KeyPress(press)) = events.get(i + 1) {
                if press.detail == release.detail && press.time == release.time {
                    i += 2;
                    continue;
                }
            }
        }
        match &events[i] {
            Event::KeyPress(event) => {
                let event_mods = ModMask::from((event.state & full_mask).bits());
                for (slot, entry) in grabbed.iter_mut().enumerate() {
                    let Some(entry) = entry else { continue };
                    if entry.keycode == event.detail && entry.mods == event_mods {
                        if !entry.pressed {
                            entry.pressed = true;
                            let command = match slot {
                                0 => Command::Snip,
                                1 => Command::Paste,
                                _ => Command::ClipboardHistory,
                            };
                            let _ = tx.send(command);
                        }
                        break;
                    }
                }
            }
            Event::KeyRelease(event) => {
                // 不能要求修饰键状态与按下时一致：用户先松开 Alt 再松开 V 时，
                // X11 KeyRelease 的 state 已经不带 Mod1；按 mods 匹配会让 `pressed`
                // 永远停在 true，下一次 Alt+V 被当成按键自动重复而忽略（表现为
                // 按很多次只弹出一次）。松开同一个 keycode 就应清除按下状态。
                for entry in grabbed.iter_mut().flatten() {
                    if entry.keycode == event.detail {
                        entry.pressed = false;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
}

fn register_hotkey(
    conn: &RustConnection,
    root: Window,
    grabbed: &mut [Option<Grabbed>; 3],
    slot: usize,
    hotkey: Hotkey,
) -> Result<(), String> {
    if slot >= grabbed.len() {
        return Err("无效的热键槽位".into());
    }
    let keysym = keysym_for_key(hotkey.key())
        .ok_or_else(|| format!("热键「{}」无法映射到系统键码", hotkey.format()))?;
    let keycode = keysym_to_keycode(conn, keysym)?
        .ok_or_else(|| format!("热键「{}」在当前键盘布局中没有对应键码", hotkey.format()))?;
    let mods = modifier_mask(hotkey.modifiers());

    if grabbed.iter().enumerate().any(|(other, entry)| {
        other != slot
            && entry
                .as_ref()
                .is_some_and(|entry| entry.keycode == keycode && entry.mods == mods)
    }) {
        return Err(format!(
            "热键「{}」已被配置中的另一个动作占用",
            hotkey.format()
        ));
    }
    if grabbed[slot]
        .as_ref()
        .is_some_and(|entry| entry.keycode == keycode && entry.mods == mods)
    {
        return Ok(());
    }
    // 重新注册同一槽位时先释放旧 grab，避免旧键残留。
    unregister_slot(conn, root, grabbed, slot);

    let mut masks_done: Vec<ModMask> = Vec::new();
    for extra in ignored_mods() {
        let mask = mods | extra;
        let cookie =
            match conn.grab_key(false, root, mask, keycode, GrabMode::ASYNC, GrabMode::ASYNC) {
                Ok(cookie) => cookie,
                Err(err) => {
                    release_masks(conn, root, keycode, mods, &masks_done);
                    return Err(format!("X11 注册热键失败：{err}"));
                }
            };
        if let Err(err) = cookie.check() {
            release_masks(conn, root, keycode, mods, &masks_done);
            let reason = match err {
                ReplyError::X11Error(ref xerr) if xerr.error_kind == ErrorKind::Access => {
                    "已被其它程序占用".to_string()
                }
                other => format!("{other}"),
            };
            return Err(format!("热键「{}」注册失败：{reason}", hotkey.format()));
        }
        masks_done.push(extra);
    }
    let _ = conn.flush();
    grabbed[slot] = Some(Grabbed {
        keycode,
        mods,
        pressed: false,
    });
    Ok(())
}

fn release_masks(
    conn: &RustConnection,
    root: Window,
    keycode: Keycode,
    mods: ModMask,
    masks_done: &[ModMask],
) {
    for extra in masks_done {
        if let Ok(cookie) = conn.ungrab_key(keycode, root, mods | *extra) {
            cookie.ignore_error();
        }
    }
    let _ = conn.flush();
}

fn unregister_slot(
    conn: &RustConnection,
    root: Window,
    grabbed: &mut [Option<Grabbed>; 3],
    slot: usize,
) {
    let Some(entry) = grabbed.get_mut(slot).and_then(Option::take) else {
        return;
    };
    let done: Vec<ModMask> = ignored_mods().to_vec();
    release_masks(conn, root, entry.keycode, entry.mods, &done);
}

fn unregister_all(conn: &RustConnection, root: Window, grabbed: &mut [Option<Grabbed>; 3]) {
    for slot in 0..grabbed.len() {
        unregister_slot(conn, root, grabbed, slot);
    }
}

pub(in crate::daemon) struct X11 {
    grabber: Grabber,
    current: [Option<Binding>; 3],
    config: Config,
    /// 未生效动作最近一次失败原因；重绑另一个动作时不能把它清成 `None`（L29）。
    last_errors: [Option<String>; 3],
}

impl X11 {
    pub(super) fn start(tx: Sender<Command>, config: &Config) -> Result<Self> {
        if std::env::var_os("DISPLAY").is_none() {
            bail!("没有 DISPLAY 环境变量（X11 全局热键需要 X server）");
        }
        let grabber = Grabber::start(tx).map_err(|err| anyhow!(err))?;

        let mut controller = Self {
            grabber,
            current: [None, None, None],
            config: config.clone(),
            last_errors: [None, None, None],
        };

        let resolved = resolve(config);
        let mut mapping_errors: [Option<String>; 3] = [None, None, None];
        let desired = [
            desired_binding(Some(resolved.snip), None, &mut mapping_errors[0]),
            desired_binding(Some(resolved.paste), None, &mut mapping_errors[1]),
            if resolved.clipboard_enabled {
                desired_binding(
                    Some(resolved.clipboard),
                    None,
                    &mut mapping_errors[2],
                )
            } else {
                None
            },
        ];
        let outcomes = controller.bind_desired(desired, mapping_errors);
        if let Some(error) = outcomes.iter().find_map(|outcome| outcome.error.as_ref()) {
            eprintln!("pin-tool: 全局热键未能全部绑定: {error}");
            suggest_manual_binding();
        }
        super::publish(
            Backend::X11,
            config,
            merge_outcome(outcomes[0].clone(), resolved.snip_error.clone()),
            merge_outcome(outcomes[1].clone(), resolved.paste_error.clone()),
            merge_outcome(outcomes[2].clone(), resolved.clipboard_error.clone()),
        );
        Ok(controller)
    }

    pub(super) fn is_alive(&self) -> bool {
        self.grabber.is_alive()
    }

    pub(super) fn reload(&mut self, new: &Config) {
        // 以实际注册成功的键为基准，而不是配置文本。
        let actual = [
            self.current[0].as_ref().map(|binding| binding.model),
            self.current[1].as_ref().map(|binding| binding.model),
            self.current[2].as_ref().map(|binding| binding.model),
        ];
        let RebindDecision::Rebind { snip, paste, clipboard } =
            decide_with_actual(&self.config, actual, new)
        else {
            return;
        };
        let clipboard_enabled = new.clipboard_history_enabled;

        let mut mapping_errors: [Option<String>; 3] = [None, None, None];
        let desired = [
            desired_binding(snip.target, self.current[0], &mut mapping_errors[0]),
            desired_binding(paste.target, self.current[1], &mut mapping_errors[1]),
            if clipboard_enabled {
                desired_binding(
                    clipboard.target,
                    self.current[2],
                    &mut mapping_errors[2],
                )
            } else {
                None
            },
        ];
        let outcomes = self.bind_desired(desired, mapping_errors);
        let clipboard_outcome = if clipboard_enabled {
            merge_outcome(outcomes[2].clone(), clipboard.error)
        } else {
            // 关闭后第三个槽位已解绑；不能把之前的绑定失败原因继续挂上去。
            self.last_errors[2] = None;
            Outcome {
                actual: None,
                error: None,
            }
        };

        super::publish(
            Backend::X11,
            new,
            merge_outcome(outcomes[0].clone(), snip.error),
            merge_outcome(outcomes[1].clone(), paste.error),
            clipboard_outcome,
        );
        self.config = new.clone();
    }

    /// 首次绑定与失败回滚都走这里，保证「旧键已解绑、新键要么全上要么回滚」。
    fn bind_desired(
        &mut self,
        desired: [Option<Binding>; 3],
        mut errors: [Option<String>; 3],
    ) -> [Outcome; 3] {
        if desired == self.current {
            return self.current_outcomes(errors);
        }

        for slot in 0..self.current.len() {
            self.grabber.unregister(slot);
        }

        let mut registered: [Option<Binding>; 3] = [None, None, None];
        for (slot, binding) in desired.iter().enumerate() {
            let Some(binding) = binding else { continue };
            if let Err(err) = self.grabber.register(slot, binding.model) {
                errors[slot] = Some(format!("注册「{}」失败：{err}", binding.label()));
            } else {
                registered[slot] = Some(*binding);
            }
        }

        if errors.iter().all(Option::is_none) {
            self.current = desired;
            return self.current_outcomes(errors);
        }

        if self.current.iter().all(Option::is_none) {
            self.current = registered;
            return self.current_outcomes(errors);
        }

        // 新键注册失败：先撤销这一轮已成功的注册，再恢复上一组。
        for slot in 0..registered.len() {
            self.grabber.unregister(slot);
        }
        let previous = self.current;
        let mut restored: [Option<Binding>; 3] = [None, None, None];
        for (slot, binding) in previous.iter().enumerate() {
            let Some(binding) = binding else { continue };
            match self.grabber.register(slot, binding.model) {
                Ok(()) => {
                    restored[slot] = Some(*binding);
                    errors[slot] = Some(restored_error(errors[slot].take(), *binding));
                }
                Err(err) => {
                    let prefix = errors[slot]
                        .take()
                        .unwrap_or_else(|| "重绑失败".to_string());
                    errors[slot] = Some(format!(
                        "{prefix}；恢复「{}」也失败：{err}",
                        binding.label()
                    ));
                }
            }
        }
        self.current = restored;
        self.current_outcomes(errors)
    }

    fn current_outcomes(&mut self, mut errors: [Option<String>; 3]) -> [Outcome; 3] {
        for ((current, error), last) in self
            .current
            .iter()
            .zip(errors.iter_mut())
            .zip(self.last_errors.iter_mut())
        {
            if current.is_none() && error.is_none() {
                *error = last.clone();
            } else {
                *last = error.clone();
            }
        }
        [
            Outcome {
                actual: self.current[0].map(Binding::label),
                error: errors[0].clone(),
            },
            Outcome {
                actual: self.current[1].map(Binding::label),
                error: errors[1].clone(),
            },
            Outcome {
                actual: self.current[2].map(Binding::label),
                error: errors[2].clone(),
            },
        ]
    }

    pub(super) fn shutdown(&mut self) {
        for slot in 0..self.current.len() {
            self.grabber.unregister(slot);
        }
        self.current = [None, None, None];
        // `Grabber::drop` 会通知线程退出并 join；连接关闭后 X server 自动释放 grab。
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn unmappable_target_keeps_the_previous_binding_and_its_actual_label() {
        let previous = Binding::new(Hotkey::parse("F1").unwrap()).unwrap();
        let invalid =
            Hotkey::new(Modifiers::new(true, false, false, false), Key::Letter('中')).unwrap();
        let mut error = None;

        let desired = desired_binding(Some(invalid), Some(previous), &mut error);

        assert_eq!(desired, Some(previous));
        assert_eq!(desired.map(Binding::label).as_deref(), Some("F1"));
        assert!(error.is_some_and(|message| message.contains('中')));
    }

    #[test]
    fn rollback_messages_name_the_previously_active_binding() {
        let previous = Binding::new(Hotkey::parse("F1").unwrap()).unwrap();
        let message = restored_error(
            Some("注册「Ctrl+Shift+F9」失败：已被占用".to_string()),
            previous,
        );
        assert!(message.contains("注册「Ctrl+Shift+F9」失败"), "{message}");
        assert!(message.contains("已恢复「F1」"), "{message}");

        let message = restored_error(None, previous);
        assert!(message.contains("未生效"), "{message}");
        assert!(message.contains("已恢复「F1」"), "{message}");
    }

    #[test]
    fn each_model_key_maps_to_a_distinct_x11_keysym() {
        let samples = [
            "Ctrl+A",
            "Ctrl+Z",
            "Ctrl+0",
            "Ctrl+9",
            "F1",
            "F12",
            "F24",
            "PrintScreen",
            "Insert",
            "Delete",
            "Home",
            "End",
            "PageUp",
            "PageDown",
            "Up",
            "Down",
            "Left",
            "Right",
            "Ctrl+Space",
            "Ctrl+Tab",
        ];
        let mut seen = BTreeMap::new();
        for text in samples {
            let key = Hotkey::parse(text).unwrap().key();
            let sym = keysym_for_key(key).unwrap_or_else(|| panic!("{text} 应可映射"));
            assert!(seen.insert(sym, text).is_none(), "keysym 冲突：{text}");
        }
        assert!(keysym_for_key(Key::Letter('中')).is_none());
    }

    #[test]
    fn lock_modifiers_cover_numlock_and_capslock() {
        let all = ignored_mods();
        assert!(all.contains(&ModMask::default()));
        assert!(all.contains(&ModMask::M2));
        assert!(all.contains(&ModMask::LOCK));
        assert!(all.contains(&(ModMask::M2 | ModMask::LOCK)));
    }
}
