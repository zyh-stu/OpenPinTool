//! Wayland 全局热键：xdg-desktop-portal 的 GlobalShortcuts。
//!
//! 与 X11 的最大差别：最终键位由合成器决定，`BindShortcuts` 只是「请求」。
//! 因此每次绑定都要记录 portal 返回的 `trigger_description`，写进状态文件；
//! 重绑要结束旧会话再 `CreateSession` + `BindShortcuts`，不能原地改键。
//!
//! 线程模型：portal 是异步 DBus 接口，这里用独立线程 + 单线程 tokio 运行时。
//! 主循环通过 `std::sync::mpsc` 发重绑/退出消息，线程在等待按键事件时
//! 每隔 200ms 检查一次，避免阻塞命令分发。

use anyhow::{Context, Result};
use ashpd::desktop::global_shortcuts::{Activated, GlobalShortcuts, NewShortcut};
use ashpd::desktop::Session;
use futures_util::{Stream, StreamExt};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{merge_outcome, suggest_manual_binding, Outcome};
use crate::config::Config;
use crate::daemon::{Command, APP_ID};
use crate::hotkey::Hotkey;
use crate::hotkey_runtime::{
    decide_with_actual, resolve, ActionDecision, Backend, RebindDecision, Resolved,
};

/// 首次绑定重试次数与间隔（沿用旧实现：GNOME 的 portal 刚启动时可能拒绝第一次请求）。
const BIND_ATTEMPTS: u32 = 3;
const BIND_RETRY_DELAY: Duration = Duration::from_secs(2);
/// 等待按键事件时检查重绑/退出消息的周期。
const IDLE_POLL: Duration = Duration::from_millis(200);
/// 单次绑定流程（含 3 次重试）的整体上限。
///
/// 首次绑定时 `BindShortcuts` 会停在系统授权对话框上，耗时完全取决于用户。
/// 15 秒会把「还没来得及点允许」误判成失败并长期写进状态文件，因此对齐
/// `capture::portal` 的 `PORTAL_REQUEST_TIMEOUT`（180 秒）。
///
/// 退出不受影响：`bind_bounded` 每 50ms 轮询一次 Future，shutdown 之后立即
/// 放弃绑定并走关闭路径，不会等满这个上限。
const BIND_TIMEOUT: Duration = Duration::from_secs(180);
/// 轮询绑定 Future 的步长：用来在等待 portal 期间定期检查退出标志。
const BIND_POLL: Duration = Duration::from_millis(50);
/// 关闭 portal 会话的上限：退出阶段的 D-Bus 调用同样可能无响应。
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// 绑定失败或 `Activated` 流结束后重建会话的最小间隔。
///
/// portal 异常时会立刻结束信号流；没有间隔就会形成
/// CreateSession → BindShortcuts → Close 的高频循环，甚至反复弹授权框。
const REBUILD_MIN_INTERVAL: Duration = Duration::from_secs(5);
/// 重建退避的上限：连续失败时等待不会无限增长。
const REBUILD_MAX_INTERVAL: Duration = Duration::from_secs(60);
/// 连续多少次失败后停止自动重建，改为等待配置变化/重启。
const REBUILD_MAX_FAILURES: u32 = 6;
/// 会话存活超过这个时长再被结束时，视为偶发重建，连续失败计数清零。
///
/// 不能每成功绑定就清零：portal 可能「绑定成功 → 立刻 StreamEnded」，
/// 那样失败上限永远触发不了。
const REBUILD_HEALTHY_AFTER: Duration = Duration::from_secs(60);

type ActivatedStream = Pin<Box<dyn Stream<Item = Activated>>>;

// 控制消息每次重绑/退出才有一条；Config 大而消息极少，Box 化只会增加解引用噪声。
#[allow(clippy::large_enum_variant)]
enum Message {
    Reload(Config),
    Shutdown,
}

/// 等待按键事件的结果。
// 与 Message 同理：低频控制消息，不值得为变体大小引入 Box。
#[allow(clippy::large_enum_variant)]
enum Wake {
    Reload(Config),
    Shutdown,
    /// portal 把信号流关了（会话被系统结束）：按同一组键重新建立。
    StreamEnded,
}

/// 一次失败后的处理方式。
#[derive(Debug, PartialEq, Eq)]
enum RetryPlan {
    /// 等待 `delay` 后自动重试；`attempt` 是连续失败序号（从 1 开始）。
    Retry { attempt: u32, delay: Duration },
    /// 连续失败达到上限，停止自动重建，等配置变化或重启。
    GiveUp { failures: u32 },
}

/// 连续失败计数与退避。抽成纯结构，方便在不需要 portal 的单测里验证上限与间隔。
#[derive(Debug, Default)]
struct FailureBackoff {
    failures: u32,
}

impl FailureBackoff {
    fn reset(&mut self) {
        self.failures = 0;
    }

    /// 记录一次失败并给出下一步。计数达到 `REBUILD_MAX_FAILURES` 后再失败一次
    /// 才放弃，避免「刚好第 N 次失败」就被当成超限。
    fn record_failure(&mut self) -> RetryPlan {
        self.failures = self.failures.saturating_add(1);
        if self.failures > REBUILD_MAX_FAILURES {
            RetryPlan::GiveUp {
                failures: self.failures,
            }
        } else {
            RetryPlan::Retry {
                attempt: self.failures,
                delay: retry_delay(self.failures),
            }
        }
    }

    /// 记录 `Activated` 流结束。会话健康存活过一段时间就不再算「连续失败」，
    /// 否则偶发一两次系统重建也会累积到上限、停掉本来正常的热键。
    fn record_stream_end(&mut self, session_age: Duration) -> RetryPlan {
        if session_age >= REBUILD_HEALTHY_AFTER {
            self.reset();
        }
        self.record_failure()
    }
}

/// 第 `attempt` 次连续失败后的等待时长：5s 起步、指数增长、60s 封顶。
fn retry_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(4);
    (REBUILD_MIN_INTERVAL * 2u32.pow(shift)).min(REBUILD_MAX_INTERVAL)
}

/// 绑定超时错误的文本标记；与 `bind_bounded` 的文案共用，避免两处漂移。
const BIND_TIMEOUT_HINT: &str = "绑定超时";

/// 只有「等待授权超时」值得自动重试：那通常只是用户还没来得及点「允许」。
///
/// 用户明确拒绝授权时 portal 返回 Cancelled，自动重试只会再弹一次授权框，
/// 属于打扰而不是恢复；其他 D-Bus 故障同样先写状态、等配置变化。
fn worth_auto_retry(error: &str) -> bool {
    error.contains(BIND_TIMEOUT_HINT)
}

pub(in crate::daemon) struct Wayland {
    tx: Sender<Message>,
    handle: Option<std::thread::JoinHandle<()>>,
    shutdown: Arc<AtomicBool>,
}

impl Wayland {
    pub(super) fn start(tx: Sender<Command>, config: Config) -> Result<Self> {
        let (message_tx, message_rx) = std::sync::mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let flag = shutdown.clone();
        let handle = std::thread::Builder::new()
            .name("pin-tool-hotkeys".into())
            .spawn(move || run(tx, message_rx, config, flag))
            .context("无法启动热键线程")?;
        Ok(Self {
            tx: message_tx,
            handle: Some(handle),
            shutdown,
        })
    }

    pub(super) fn reload(&mut self, new: &Config) {
        let _ = self.tx.send(Message::Reload(new.clone()));
    }

    pub(super) fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = self.tx.send(Message::Shutdown);
        // 绑定 Future 每 50ms 检查退出标志，退出阶段唯一的慢路径是 Close
        // （自身有 2s 上限），因此这里等 2.5s 覆盖“取消绑定 + Close”；
        // 只有 D-Bus 完全不响应时才 detach，既不无限卡住托盘退出，也避免
        // 旧会话还在关闭时就启动替代控制器。
        let deadline = Instant::now() + Duration::from_millis(2500);
        while !self.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Some(handle) = self.handle.take() {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                // 2.5s 内没退出（D-Bus 完全不响应）：detach，不能把托盘退出
                // 无限卡在这里。旧线程会在剩余调用超时后自行结束。
                crate::debug_log!("hotkey: portal 线程未在 2.5 秒内退出，已 detach");
            }
        }
    }

    pub(super) fn is_finished(&self) -> bool {
        self.handle
            .as_ref()
            .map(|h| h.is_finished())
            .unwrap_or(true)
    }
}

fn run(tx: Sender<Command>, rx: Receiver<Message>, config: Config, shutdown: Arc<AtomicBool>) {
    let result = (|| -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("无法启动 portal 运行时")?;
        runtime.block_on(portal_loop(tx, rx, config, shutdown))
    })();
    if let Err(err) = result {
        // 保留原有提示：热键失败不影响托盘与手动命令。
        eprintln!("pin-tool: 全局热键不可用: {err:#}");
        suggest_manual_binding();
    }
}

async fn portal_loop(
    tx: Sender<Command>,
    rx: Receiver<Message>,
    initial: Config,
    shutdown: Arc<AtomicBool>,
) -> Result<()> {
    // xdg-desktop-portal 需要调用方有 application id 才允许绑定全局快捷键
    // （否则 GNOME 返回 "An app id is required"）。非沙箱进程必须自己注册；
    // 注册和后续请求复用同一条总线连接。
    // 建连也要有界：会话总线不响应时不能无限挂住热键线程
    // （Wayland::shutdown 等 2.5s 后只能 detach）。
    let connection = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        ashpd::zbus::Connection::session(),
    )
    .await
    {
        Ok(Ok(connection)) => connection,
        Ok(Err(err)) => {
            let error = format!("无法连接会话总线：{err}");
            publish_unavailable(&initial, &error, Backend::Wayland);
            wait_without_session(&rx, &shutdown).await;
            return Ok(());
        }
        Err(_) => {
            let error = "连接会话总线超时（5 秒）".to_string();
            publish_unavailable(&initial, &error, Backend::Wayland);
            wait_without_session(&rx, &shutdown).await;
            return Ok(());
        }
    };
    if let Ok(app_id) = ashpd::AppID::try_from(APP_ID) {
        match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ashpd::register_host_app_with_connection(connection.clone(), app_id),
        )
        .await
        {
            // 注册失败不一定是致命的（例如 portal 尚未就绪），继续尝试绑定。
            Ok(Err(err)) => {
                if crate::config::debug_enabled() {
                    eprintln!("hotkey: 注册 app id 失败: {err}");
                }
            }
            Err(_) => {
                if crate::config::debug_enabled() {
                    eprintln!("hotkey: 注册 app id 超时（10 秒）");
                }
            }
            Ok(Ok(())) => {}
        }
    }

    let mut current = initial;
    // 本次要请求的组合键；配置非法时 resolve 已经按动作回退到默认键。
    let mut desired = resolve(&current);
    // 热键决策的基准：系统里实际生效的键。绑定成功后更新；失败时保持旧值
    // （失败路径会尽量保留或恢复旧绑定）。
    let mut actual: [Option<Hotkey>; 3] = [
        Some(desired.snip),
        Some(desired.paste),
        desired.clipboard_enabled.then_some(desired.clipboard),
    ];
    // 上一组真正建立过会话的组合键，用于新键绑定失败时恢复。
    let mut last_working: Option<Resolved> = None;
    // 绑定失败与会话被系统结束分别计数：两者的成因不同，混用会让「偶发重建」
    // 把「绑定失败」的额度一起吃掉，从而过早停止自动重试。
    let mut bind_failures = FailureBackoff::default();
    let mut stream_failures = FailureBackoff::default();

    'sessions: while !shutdown.load(Ordering::SeqCst) {
        let bound = match bind_bounded(&connection, &desired, &shutdown).await {
            Ok(bound) => Ok(bound),
            Err(error) => {
                // 绑定被退出标志打断：既不是键位冲突也不是 portal 故障，
                // 发布错误会在退出前写出误导性的状态文件。
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                // 新组合键失败：先尝试按上一组重新绑定，避免用户改错一个键就失去热键。
                let fallback = last_working.clone().filter(|prev| *prev != desired);
                match fallback {
                    Some(previous) => match bind_bounded(&connection, &previous, &shutdown).await {
                        Ok(bound) => {
                            let note = format!("绑定新热键失败：{error}；已恢复上一组");
                            desired = previous;
                            Ok(Bound {
                                note: Some(note),
                                ..bound
                            })
                        }
                        Err(restore_error) => {
                            if shutdown.load(Ordering::SeqCst) {
                                break;
                            }
                            Err(format!(
                                "绑定新热键失败：{error}；恢复上一组也失败：{restore_error}"
                            ))
                        }
                    },
                    None => Err(error),
                }
            }
        };

        let bound = match bound {
            Ok(bound) => bound,
            Err(error) => {
                // 兜底：即使错误来自不经过 bind_bounded 的分支，退出期间也不打扰用户。
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                last_working = None;
                // 首次绑定失败可能只是用户还没来得及点「允许」：不把超时当成
                // 长期错误，按退避自动重试；每次失败都会写进状态文件。
                // 用户明确拒绝授权时重试只会再次弹框，那种情况直接停下等配置变化。
                let plan = worth_auto_retry(&error).then(|| bind_failures.record_failure());
                match plan {
                    Some(RetryPlan::Retry { attempt, delay }) => {
                        let error = format!(
                            "{error}（第 {attempt} 次失败，{} 秒后自动重试）",
                            delay.as_secs()
                        );
                        publish_errors(&current, &desired, &error);
                        if crate::config::debug_enabled() {
                            eprintln!("hotkey: {error}");
                        }
                        match wait_before_retry(delay, &rx, &shutdown).await {
                            Wake::Shutdown => break,
                            Wake::Reload(next) => {
                                // 配置变了：重置退避，按新配置立即重试。
                                (current, desired) = apply_reload(&current, &desired, actual, next);
                                bind_failures.reset();
                            }
                            Wake::StreamEnded => {}
                        }
                        continue;
                    }
                    other => {
                        let error = match other {
                            Some(RetryPlan::GiveUp { failures }) => format!(
                                "{error}；连续 {failures} 次绑定失败，已暂停自动重试（修改热键或重启后可重试）"
                            ),
                            _ => error,
                        };
                        bind_failures.reset();
                        publish_errors(&current, &desired, &error);
                        // 彻底绑不上时要让终端用户看到原因与退路。
                        eprintln!("pin-tool: 全局热键不可用: {error}");
                        suggest_manual_binding();
                        match wait_without_session(&rx, &shutdown).await {
                            Wake::Shutdown => break,
                            Wake::Reload(next) => {
                                (current, desired) = apply_reload(&current, &desired, actual, next);
                            }
                            // 没有会话时不存在信号流，下一轮仍然直接重试绑定。
                            Wake::StreamEnded => {}
                        }
                        continue;
                    }
                }
            }
        };

        let Bound {
            session,
            mut activated,
            actuals,
            note,
        } = bound;
        // 绑定期间可能已经收到退出请求：别再写状态文件，避免干净退出后又留下残影。
        if shutdown.load(Ordering::SeqCst) {
            close_session(&session).await;
            return Ok(());
        }
        last_working = Some(desired.clone());
        actual = [
            Some(desired.snip),
            Some(desired.paste),
            desired.clipboard_enabled.then_some(desired.clipboard),
        ];
        bind_failures.reset();
        let bound_at = Instant::now();
        publish(
            &current,
            desired.snip_error.clone().or(note.clone()),
            desired.paste_error.clone().or(note.clone()),
            desired.clipboard_error.clone().or(note.clone()),
            actuals.clone(),
        );

        // 服务阶段：portal 会话已建立，派发按键事件；收到配置变化时先判断
        // 目标绑定是否真的变了，只有变了才值得结束会话重绑（Wayland 可能弹授权框）。
        let mut wake = serve(&tx, &rx, &mut activated).await;
        loop {
            match wake {
                Wake::Shutdown => {
                    close_session(&session).await;
                    return Ok(());
                }
                // portal 主动结束了会话：先按退避等待再重建，避免高频循环；
                // 连续失败到上限就停下，把原因写进状态文件并等待配置变化。
                Wake::StreamEnded => {
                    close_session(&session).await;
                    match stream_failures.record_stream_end(bound_at.elapsed()) {
                        RetryPlan::Retry { attempt, delay } => {
                            let error = format!(
                                "全局快捷键会话被系统结束（连续第 {attempt} 次），{} 秒后重建",
                                delay.as_secs()
                            );
                            publish_errors(&current, &desired, &error);
                            if crate::config::debug_enabled() {
                                eprintln!("hotkey: {error}");
                            }
                            match wait_before_retry(delay, &rx, &shutdown).await {
                                Wake::Shutdown => return Ok(()),
                                Wake::Reload(next) => {
                                    // 配置变了：不必等满退避，立即按新配置重建。
                                    (current, desired) = apply_reload(&current, &desired, actual, next);
                                    stream_failures.reset();
                                }
                                Wake::StreamEnded => {}
                            }
                            break;
                        }
                        RetryPlan::GiveUp { failures } => {
                            let error = format!(
                                "全局快捷键会话连续 {failures} 次被系统结束，已暂停自动重建（修改热键或重启后可重试）"
                            );
                            publish_errors(&current, &desired, &error);
                            eprintln!("pin-tool: 全局热键不可用: {error}");
                            suggest_manual_binding();
                            match wait_without_session(&rx, &shutdown).await {
                                Wake::Shutdown => return Ok(()),
                                Wake::Reload(next) => {
                                    (current, desired) = apply_reload(&current, &desired, actual, next);
                                    stream_failures.reset();
                                }
                                Wake::StreamEnded => {}
                            }
                            continue 'sessions;
                        }
                    }
                }
                Wake::Reload(next) => {
                    let (next_config, next_desired) = apply_reload(&current, &desired, actual, next);
                    // 只比较绑定本身：配置写错时 error 会变，但键位没变，
                    // 不值得为一条错误信息弹一次 Wayland 授权框。
                    if next_desired.snip == desired.snip
                        && next_desired.paste == desired.paste
                        && next_desired.clipboard == desired.clipboard
                        && next_desired.clipboard_enabled == desired.clipboard_enabled
                    {
                        // 绑定不变：只刷新状态里的 configured/error，
                        // 继续使用当前会话，避免无谓的重新授权。
                        current = next_config;
                        publish(
                            &current,
                            next_desired.snip_error.clone(),
                            next_desired.paste_error.clone(),
                            next_desired.clipboard_error.clone(),
                            actuals.clone(),
                        );
                        // 键位没变也要更新基准：否则之后会话被重建时会拿旧
                        // 错误/旧键位当“上一次有效配置”，已经修好的错误会复现。
                        desired = next_desired;
                        wake = serve(&tx, &rx, &mut activated).await;
                        continue;
                    }
                    close_session(&session).await;
                    current = next_config;
                    desired = next_desired;
                    break;
                }
            }
        }
    }

    Ok(())
}

/// 一次成功建立的 portal 会话。
struct Bound {
    session: Session<GlobalShortcuts>,
    activated: ActivatedStream,
    /// portal 返回的实际 trigger（按 snip/paste/clipboard）。
    actuals: [Option<String>; 3],
    /// 本次是从失败的新键回退到上一组时，要一并写进状态的说明。
    note: Option<String>,
}

/// 建立会话并绑定 `desired`，同时响应退出与整体超时。
///
/// 为什么轮询 Future 而不是 `tokio::select!`：select! 需要 tokio 的 macros
/// feature，本项目只启用了 rt/time（与 `serve` 的处理一致）。
///
/// 会话由本函数持有：任何提前返回（shutdown / 超时 / 绑定失败）都先显式
/// [`close_session`] 再离开。ashpd 的 `Session` 没有 Drop 实现，直接 drop
/// Future 不会发送 Close，portal 里会残留会话和挂起的授权请求，下一次重试
/// 可能叠加出第二个授权框。
async fn bind_bounded(
    connection: &ashpd::zbus::Connection,
    desired: &Resolved,
    shutdown: &AtomicBool,
) -> Result<Bound, String> {
    let snip_trigger = desired.snip.portal_trigger();
    let paste_trigger = desired.paste.portal_trigger();
    let mut shortcuts = vec![
        NewShortcut::new("snip", "截图").preferred_trigger(snip_trigger.as_str()),
        NewShortcut::new("paste", "贴图").preferred_trigger(paste_trigger.as_str()),
    ];
    if desired.clipboard_enabled {
        let clipboard_trigger = desired.clipboard.portal_trigger();
        shortcuts.push(
            NewShortcut::new("clipboard", "剪贴板历史")
                .preferred_trigger(clipboard_trigger.as_str()),
        );
    }

    let proxy = tokio::time::timeout(
        SESSION_STEP_TIMEOUT,
        GlobalShortcuts::with_connection(connection.clone()),
    )
    .await
    .map_err(|_| "连接 GlobalShortcuts portal 超时".to_string())?
    .map_err(|err| err.to_string())?;

    let started = Instant::now();
    let mut last_error = String::from("未知错误");
    for attempt in 0..BIND_ATTEMPTS {
        if shutdown.load(Ordering::SeqCst) {
            return Err("热键线程正在退出".to_string());
        }
        let session = match tokio::time::timeout(
            SESSION_STEP_TIMEOUT,
            proxy.create_session(Default::default()),
        )
        .await
        {
            Ok(Ok(session)) => session,
            Ok(Err(err)) => {
                last_error = err.to_string();
                if attempt + 1 < BIND_ATTEMPTS {
                    tokio::time::sleep(BIND_RETRY_DELAY).await;
                }
                continue;
            }
            Err(_) => {
                last_error = "创建 portal 会话超时".to_string();
                if attempt + 1 < BIND_ATTEMPTS {
                    tokio::time::sleep(BIND_RETRY_DELAY).await;
                }
                continue;
            }
        };

        let mut bind = Box::pin(bind_on_session(&proxy, &session, &shortcuts));
        let outcome = loop {
            // 每次等待前先检查：避免 shutdown 之后还去碰 D-Bus。
            if shutdown.load(Ordering::SeqCst) {
                break Err("热键线程正在退出".to_string());
            }
            if started.elapsed() >= BIND_TIMEOUT {
                break Err(format!(
                    "{BIND_TIMEOUT_HINT}：{} 秒内 portal 未返回（会话可能仍在等待授权）",
                    BIND_TIMEOUT.as_secs()
                ));
            }
            if let Ok(result) = tokio::time::timeout(BIND_POLL, &mut bind).await {
                break result;
            }
        };

        // 绑定 Future 借用了 `session`；先释放它，后续才能移动/关闭会话。
        drop(bind);
        match outcome {
            Ok((activated, actuals)) => {
                if crate::config::debug_enabled() {
                    eprintln!("hotkey: snip = {:?}, paste = {:?}", actuals[0], actuals[1]);
                }
                return Ok(Bound {
                    session,
                    activated,
                    actuals,
                    note: None,
                });
            }
            Err(err) => {
                // 这次尝试的会话已经没用了：先关掉再退避重试。
                close_session(&session).await;
                last_error = err;
                if shutdown.load(Ordering::SeqCst) {
                    return Err("热键线程正在退出".to_string());
                }
                if attempt + 1 < BIND_ATTEMPTS {
                    tokio::time::sleep(BIND_RETRY_DELAY).await;
                }
            }
        }
    }
    Err(format!(
        "快捷键绑定失败（已重试 {BIND_ATTEMPTS} 次）：{last_error}"
    ))
}

/// 建连/建会话这类单步 D-Bus 调用的上限；整体仍受 [`BIND_TIMEOUT`] 约束。
const SESSION_STEP_TIMEOUT: Duration = Duration::from_secs(5);

/// 关闭 portal 会话，带超时。
///
/// 为什么关闭也要有界：退出路径上 D-Bus 可能已经没有对端响应，无限等待会
/// 让热键线程超过 `Wayland::shutdown` 的 1 秒窗口，变成 detach 后继续存活。
/// 超时后放弃 Close 调用即可——会话对象随 Future/线程销毁，portal 会在客户端
/// 连接消失后自行清理。
async fn close_session(session: &Session<GlobalShortcuts>) {
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, session.close()).await;
}

/// 会话创建之后的全部绑定步骤；任一步失败都会由调用方关闭会话。
async fn bind_on_session(
    proxy: &GlobalShortcuts,
    session: &Session<GlobalShortcuts>,
    shortcuts: &[NewShortcut],
 ) -> Result<(ActivatedStream, [Option<String>; 3]), String> {
    let request = proxy
        .bind_shortcuts(session, shortcuts, None, Default::default())
        .await
        .map_err(|err| err.to_string())?;
    let bound = request.response().map_err(|err| err.to_string())?;

    let mut actuals = [None, None, None];
    for shortcut in bound.shortcuts() {
        let description = Some(shortcut.trigger_description().to_string());
        match shortcut.id() {
            "snip" => actuals[0] = description,
            "paste" => actuals[1] = description,
            "clipboard" => actuals[2] = description,
            _ => {}
        }
    }

    // 收不到 Activated 就等于热键不可用：按绑定失败处理，由调用方关掉半开会话。
    let activated = proxy
        .receive_activated()
        .await
        .map_err(|err| err.to_string())?
        .boxed_local();
    Ok((activated, actuals))
}

/// 等待按键事件，同时响应重绑/退出消息。
async fn serve(
    tx: &Sender<Command>,
    rx: &Receiver<Message>,
    activated: &mut ActivatedStream,
) -> Wake {
    loop {
        // 每轮都先看消息通道：按键事件持续不断时，只靠下面的 200ms 超时
        // 才能检查一次，重绑/退出会被推迟。try_recv 是非阻塞的，代价可忽略。
        match rx.try_recv() {
            Ok(Message::Reload(config)) => return Wake::Reload(config),
            Ok(Message::Shutdown) | Err(TryRecvError::Disconnected) => return Wake::Shutdown,
            Err(TryRecvError::Empty) => {}
        }
        // 用 timeout 而不是 tokio::select!：select! 需要 tokio 的 macros feature，
        // 本项目只启用了 rt/time，不想为一个宏引入新的编译期依赖。
        match tokio::time::timeout(IDLE_POLL, activated.next()).await {
            Ok(Some(event)) => match event.shortcut_id() {
                "snip" => {
                    let _ = tx.send(Command::Snip);
                }
                "paste" => {
                    let _ = tx.send(Command::Paste);
                }
                "clipboard" => {
                    let _ = tx.send(Command::ClipboardHistory);
                }
                _ => {}
            },
            Ok(None) => return Wake::StreamEnded,
            Err(_) => {}
        }
    }
}

/// 重建前的退避等待；期间仍响应退出与配置变更。
///
/// 为什么不用一次 `tokio::time::sleep(delay)`：退出时最多只能等 2.5 秒，
/// 等待 60 秒的退避必须能被 shutdown 打断；配置变更也没必要等满退避。
/// 返回值只会是 `Shutdown`、`Reload` 或 `StreamEnded`（后者表示退避结束）。
async fn wait_before_retry(delay: Duration, rx: &Receiver<Message>, shutdown: &AtomicBool) -> Wake {
    let deadline = Instant::now() + delay;
    loop {
        if shutdown.load(Ordering::SeqCst) {
            return Wake::Shutdown;
        }
        match rx.try_recv() {
            Ok(Message::Reload(config)) => return Wake::Reload(config),
            Ok(Message::Shutdown) | Err(TryRecvError::Disconnected) => return Wake::Shutdown,
            Err(TryRecvError::Empty) => {}
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Wake::StreamEnded;
        }
        tokio::time::sleep(left.min(IDLE_POLL)).await;
    }
}

/// 没有可用会话时等待重绑/退出消息（不能空转，也不能阻塞在 recv 上）。
async fn wait_without_session(rx: &Receiver<Message>, shutdown: &AtomicBool) -> Wake {
    loop {
        if shutdown.load(Ordering::SeqCst) {
            return Wake::Shutdown;
        }
        match rx.try_recv() {
            Ok(Message::Reload(config)) => return Wake::Reload(config),
            Ok(Message::Shutdown) | Err(TryRecvError::Disconnected) => return Wake::Shutdown,
            Err(TryRecvError::Empty) => tokio::time::sleep(IDLE_POLL).await,
        }
    }
}

/// 把重绑决策落到「下一次要请求的组合键」上。
///
/// 非法值不改变已有绑定（决策里 target=None），只把错误带到状态文件。
fn apply_reload(
    current: &Config,
    desired: &Resolved,
    actual: [Option<Hotkey>; 3],
    next: Config,
) -> (Config, Resolved) {
    let clipboard_enabled = next.clipboard_history_enabled;
    let resolved = match decide_with_actual(current, actual, &next) {
        // 仅非热键字段变化：更新配置快照，不重新建立会话。
        RebindDecision::Unchanged => desired.clone(),
        RebindDecision::Rebind {
            snip,
            paste,
            clipboard,
        } => apply_decisions(desired, &snip, &paste, &clipboard, clipboard_enabled),
    };
    (next, resolved)
}

fn apply_decisions(
    current: &Resolved,
    snip: &ActionDecision,
    paste: &ActionDecision,
    clipboard: &ActionDecision,
    clipboard_enabled: bool,
) -> Resolved {
    Resolved {
        snip: snip.target.unwrap_or(current.snip),
        paste: paste.target.unwrap_or(current.paste),
        clipboard: clipboard.target.unwrap_or(current.clipboard),
        clipboard_enabled,
        snip_error: snip.error.clone(),
        paste_error: paste.error.clone(),
        clipboard_error: clipboard.error.clone(),
    }
}

fn publish(
    config: &Config,
    snip_error: Option<String>,
    paste_error: Option<String>,
    clipboard_error: Option<String>,
    actuals: [Option<String>; 3],
) {
    super::publish(
        Backend::Wayland,
        config,
        merge_outcome(
            Outcome {
                actual: actuals[0].clone(),
                error: actuals_error(&actuals, 0),
            },
            snip_error,
        ),
        merge_outcome(
            Outcome {
                actual: actuals[1].clone(),
                error: actuals_error(&actuals, 1),
            },
            paste_error,
        ),
        merge_outcome(
            Outcome {
                actual: actuals[2].clone(),
                error: actuals_error(&actuals, 2),
            },
            clipboard_error,
        ),
    );
}

/// portal 没有返回某个动作的绑定：视为该动作不可用，而不是静默当成成功。
fn actuals_error(actuals: &[Option<String>; 3], slot: usize) -> Option<String> {
    actuals[slot]
        .is_none()
        .then(|| "portal 未返回该动作的实际键位".to_string())
}

fn publish_errors(config: &Config, desired: &Resolved, error: &str) {
    super::publish(
        Backend::Wayland,
        config,
        merge_outcome(Outcome::failed(error), desired.snip_error.clone()),
        merge_outcome(Outcome::failed(error), desired.paste_error.clone()),
        merge_outcome(Outcome::failed(error), desired.clipboard_error.clone()),
    );
}

fn publish_unavailable(config: &Config, error: &str, backend: Backend) {
    let outcome = Outcome::failed(error);
    super::publish(backend, config, outcome.clone(), outcome.clone(), outcome);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn unrelated_config_change_keeps_the_current_bindings() {
        let base = Config::default();
        let desired = resolve(&base);

        let mut next = base.clone();
        next.quick_save_dir = PathBuf::from("/tmp/elsewhere");
        let (config, after) = apply_reload(&base, &desired, [None, None, None], next);

        // 目录变化不需要重建 portal 会话（否则 Wayland 会反复弹授权框）。
        assert_eq!(after.snip, desired.snip);
        assert_eq!(after.paste, desired.paste);
        assert_eq!(config.quick_save_dir, PathBuf::from("/tmp/elsewhere"));
    }

    #[test]
    fn toggling_clipboard_history_changes_the_desired_bindings() {
        let base = Config::default();
        let desired = resolve(&base);
        assert!(!desired.clipboard_enabled);

        let mut enabled = base.clone();
        enabled.clipboard_history_enabled = true;
        let (_, after_enable) = apply_reload(&base, &desired, [None, None, None], enabled.clone());
        assert!(after_enable.clipboard_enabled);
        assert_eq!(after_enable.clipboard.format(), "Alt+V");

        let (_, after_disable) = apply_reload(
            &enabled,
            &after_enable,
            [
                Some(Hotkey::parse("F1").unwrap()),
                Some(Hotkey::parse("F3").unwrap()),
                Some(Hotkey::parse("Alt+V").unwrap()),
            ],
            base,
        );
        assert!(!after_disable.clipboard_enabled);
    }

    #[test]
    fn invalid_new_hotkey_keeps_the_old_binding_and_records_the_error() {
        let base = Config::default();
        let desired = resolve(&base);

        let mut next = base.clone();
        next.snip_hotkey = "Ctrl+多媒体键".into();
        let (_, after) = apply_reload(&base, &desired, [None, None, None], next);

        // 键位不变 → 不重建会话；错误仍要写进状态供首选项展示。
        assert_eq!(after.snip, desired.snip);
        assert_eq!(after.paste, desired.paste);
        let error = after.snip_error.expect("非法配置必须留下错误");
        assert!(error.contains("保留原绑定 F1"), "{error}");
    }

    #[test]
    fn valid_new_hotkey_becomes_the_binding_target() {
        let base = Config::default();
        let desired = resolve(&base);

        let mut next = base.clone();
        next.snip_hotkey = "Ctrl+Shift+F9".into();
        let (_, after) = apply_reload(&base, &desired, [None, None, None], next);

        assert_eq!(after.snip.format(), "Ctrl+Shift+F9");
        assert_eq!(after.paste, desired.paste);
        assert_eq!(after.snip_error, None);
    }

    #[test]
    fn retry_delay_grows_with_backoff_and_is_capped() {
        assert_eq!(retry_delay(1), REBUILD_MIN_INTERVAL);
        assert_eq!(retry_delay(2), Duration::from_secs(10));
        assert_eq!(retry_delay(3), Duration::from_secs(20));
        assert_eq!(retry_delay(4), Duration::from_secs(40));
        // 80 秒会被上限截到 60 秒；更大的失败序号也不会继续增长。
        assert_eq!(retry_delay(5), REBUILD_MAX_INTERVAL);
        assert_eq!(retry_delay(100), REBUILD_MAX_INTERVAL);
    }

    #[test]
    fn backoff_stops_after_the_configured_number_of_failures() {
        let mut backoff = FailureBackoff::default();
        for expected in 1..=REBUILD_MAX_FAILURES {
            match backoff.record_failure() {
                RetryPlan::Retry { attempt, delay } => {
                    assert_eq!(attempt, expected);
                    assert_eq!(delay, retry_delay(expected));
                }
                RetryPlan::GiveUp { failures } => {
                    panic!("第 {expected} 次失败不应放弃（GiveUp failures={failures}）")
                }
            }
        }

        // 达到上限之后再失败一次才放弃，避免刚好第 N 次就被误判超限。
        assert_eq!(
            backoff.record_failure(),
            RetryPlan::GiveUp {
                failures: REBUILD_MAX_FAILURES + 1
            }
        );
    }

    #[test]
    fn a_long_lived_session_resets_consecutive_stream_failures() {
        let mut backoff = FailureBackoff::default();
        // 两次「绑定后立刻结束」的坏会话：已经连续失败两次。
        assert!(matches!(
            backoff.record_stream_end(Duration::from_millis(100)),
            RetryPlan::Retry { attempt: 1, .. }
        ));
        assert!(matches!(
            backoff.record_stream_end(Duration::from_millis(100)),
            RetryPlan::Retry { attempt: 2, .. }
        ));

        // 之后会话稳定存活超过阈值再被系统结束：算偶发重建，计数从头开始。
        assert!(matches!(
            backoff.record_stream_end(REBUILD_HEALTHY_AFTER),
            RetryPlan::Retry { attempt: 1, .. }
        ));
    }

    #[test]
    fn only_authorization_timeouts_are_retried_automatically() {
        // 授权等待超时：值得退避后重试（用户可能只是还没点允许）。
        assert!(worth_auto_retry(
            "绑定超时：180 秒内 portal 未返回（会话可能仍在等待授权）"
        ));
        assert!(worth_auto_retry(
            "绑定新热键失败：绑定超时：180 秒内 portal 未返回；恢复上一组也失败：绑定超时：180 秒内 portal 未返回"
        ));
        // 用户明确拒绝授权：再重试只会再弹一次框。
        assert!(!worth_auto_retry("Portal request was cancelled"));
        assert!(!worth_auto_retry("ZBus Error: connection closed"));
    }

    #[test]
    fn retry_wait_returns_immediately_on_shutdown() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let shutdown = AtomicBool::new(true);
        tx.send(Message::Shutdown).unwrap();

        let started = Instant::now();
        let wake = runtime.block_on(wait_before_retry(Duration::from_secs(60), &rx, &shutdown));

        assert!(matches!(wake, Wake::Shutdown));
        // 退出等待必须能被 shutdown 打断，不能等满 60 秒退避。
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "退避等待没有及时响应退出：{:?}",
            started.elapsed()
        );
    }
}
