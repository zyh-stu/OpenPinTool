//! 滚动截图的后台采样：帧源、worker 与事件通道。
//!
//! 这里是薄适配层：
//! - `FrameSource` 只负责「按绝对物理矩形抓一帧」；
//! - `run_loop` 负责稳定等待、采样节奏、错误/停止处理和把帧喂给纯逻辑 `Session`；
//! - 窗口、焦点、托盘等平台差异不进入本模块，Ubuntu / Windows 共用同一套循环。
//!
//! worker 不直接操作 egui；结果与进度通过通道回传，重绘由调用方注入的回调触发。

use anyhow::{bail, Context, Result};
use image::RgbaImage;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::scroll::{Config, MatchInfo, Progress, Session, Stitched, StopReason};
use super::scroll_dump::DebugFrameDump;

#[cfg(test)]
mod tests;

/// 覆盖层隐藏后先等合成器完成 unmap。
const SETTLE: Duration = Duration::from_millis(250);
/// 手动滚动：画面正在变化时的采样间隔。
///
/// 触摸板惯性可能在一两百毫秒内滚过很远；60ms 对 200px 级的短选区仍然容易
/// 一次跨过一屏。把它压到 40ms（约等于 4K 选区抓屏+拼接的极限），让相邻帧
/// 尽量保留重叠。抓屏本身更慢时循环自然被拉长。
const MANUAL_POLL_ACTIVE: Duration = Duration::from_millis(40);
/// 手动滚动：画面停住后的采样间隔。
///
/// 用户停下来阅读时没必要高频抓屏；放慢到 120ms 降低 CPU，用户一动下一帧就会
/// 切回 `MANUAL_POLL_ACTIVE`。
const MANUAL_POLL_IDLE: Duration = Duration::from_millis(120);
/// 自动滚动：两次滚轮之间的等待（上一帧抓完之后）。
const SCROLL_INTERVAL: Duration = Duration::from_millis(40);
/// 自动滚动滚轮后连续多帧没有新增内容才认为到底（已追加过内容时）。
/// 单帧无变化可能只是页面还在动画/懒加载，不能被当成到底。
const AUTO_STABLE_STEPS: u32 = 3;
/// 一次都没追加过时，无新增至少要观察这么久（从第一轮无新增开始计时）。
///
/// 不能按固定轮数：每轮包含 settle 轮询（60ms 到 900ms），轮数换算出来的时长
/// 会随页面动画幅度剧烈波动。按时间给预算，懒加载慢的页面不会被提前判
/// `NoProgress`；同时仍要求至少 `AUTO_STABLE_STEPS` 轮，避免单帧延迟。
const AUTO_NO_PROGRESS_BUDGET: Duration = Duration::from_millis(1500);
const MAX_CAPTURE_ERRORS: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// 按绝对物理坐标抓取一帧。生产实现只抓选区（Windows 用 GDI 区域 BitBlt），
/// 测试实现可以直接返回脚本帧。
pub trait FrameSource: Send {
    fn capture(&mut self, region: Region) -> Result<RgbaImage>;
}

/// 自动滚动驱动。生产实现优先投递滚轮消息，必要时回退真实注入；测试用 fake 计数。
pub trait WheelDriver: Send {
    fn wheel_down(&mut self) -> Result<()>;

    /// 每采样一帧后回报新增行数，以及本会话是否已经追加过内容。
    ///
    /// `PostMessage` 成功只代表消息送出去了，不代表目标真的滚动了；只有下一次
    /// 抓帧新增了内容才算生效。`appended` 让驱动区分“到底判定预算”和“Post 失效”：
    /// 已追加过内容后连续无新增是前者，不能提前切到真实注入。
    ///
    /// 返回 `true` 表示本轮**刚刚**切到真实注入：调用方必须把这一轮从 Stable /
    /// NoProgress 计数里排除，否则切换阈值与 Stable 阈值重合时，会在第一次
    /// `SendInput` 之前就结束（Raw Input 应用表现为滚动提前停止）。
    /// 测试用的假实现不关心这一步，默认返回 `false`。
    fn note_progress(&mut self, _added: u32, _appended: bool) -> bool {
        false
    }
}

/// `WM_MOUSEWHEEL` 连续这么多轮没有换来新增内容后，改用 `SendInput`。
///
/// 从未追加过内容的会话用 2 轮；已追加过内容时用 `AUTO_STABLE_STEPS`，但切换的
/// 那一轮会被 worker 从“到底”计数里排除，保证至少真正注入一次再判定 Stable。
/// 取 2 而不是 1：有些页面滚轮后有平滑动画，第一帧可能还没移动；也不能太大，
/// 否则 Raw Input 应用会先白等好几轮。
const POST_SILENT_LIMIT: u32 = 2;

/// Windows 自动滚轮：先投递 `WM_MOUSEWHEEL`（不动光标、不抢前台），
/// 目标连续几轮没反应时回退到 `SendInput`（短暂移动光标并还原）。
///
/// 不再记录「会话开始时的光标位置」并在结束时恢复：用户可能在采样期间移动鼠标，
/// 结束时空跳回旧位置同样属于“抢鼠标”。
pub struct PlatformWheel {
    point: (i32, i32),
    foreground: Option<crate::platform::Foreground>,
    strategy: WheelStrategy,
}

impl PlatformWheel {
    pub fn new(point: (i32, i32), foreground: Option<crate::platform::Foreground>) -> Self {
        Self {
            point,
            foreground,
            strategy: WheelStrategy::default(),
        }
    }
}

/// 两种滚轮注入方式的切换状态。
///
/// 单独抽出来是为了能脱离窗口单测：判断依据只有「本轮是否新增了行」。
#[derive(Default)]
struct WheelStrategy {
    /// 连续投递成功但没有新增内容的次数。
    silent_posts: u32,
    /// 已确认目标不响应消息，之后一直用真实注入。
    input_only: bool,
}

impl WheelStrategy {
    fn use_input_only(&self) -> bool {
        self.input_only
    }

    fn force_input(&mut self) {
        self.input_only = true;
    }

    fn record(&mut self, added: u32, appended: bool) -> bool {
        if added > 0 {
            self.silent_posts = 0;
            return false;
        }
        if self.input_only {
            return false;
        }
        self.silent_posts += 1;
        // 已追加过内容后，连续无新增是 worker 的“到底”判定预算：会话会在
        // `AUTO_STABLE_STEPS` 轮后以 Stable 结束。在此之前切到 SendInput，
        // 会让每个长图到底时都把光标拽到选区中心并抢一次前台。
        let limit = if appended {
            AUTO_STABLE_STEPS
        } else {
            POST_SILENT_LIMIT
        };
        if self.silent_posts >= limit {
            self.input_only = true;
            crate::debug_log!(
                "scroll: wheel post silent {} times, switching to SendInput",
                self.silent_posts
            );
            // 告诉 worker“这一刻发生了切换”，让它至少再跑一轮真实注入，
            // 不能与 Stable 阈值在同一轮直接收尾。
            return true;
        }
        false
    }
}

impl WheelDriver for PlatformWheel {
    fn wheel_down(&mut self) -> Result<()> {
        if !self.strategy.use_input_only() {
            match crate::platform::wheel_post(self.point) {
                Ok(crate::platform::WheelPost::Posted) => return Ok(()),
                Ok(crate::platform::WheelPost::NoTarget) => {
                    crate::debug_log!("scroll: no post target under selection, using SendInput");
                    self.strategy.force_input();
                }
                Err(err) => {
                    // 投递失败不是致命错误：真实注入通常仍然可用。
                    crate::debug_log!("scroll: wheel post failed: {err:#}");
                    self.strategy.force_input();
                }
            }
        }
        crate::platform::wheel_input(self.point, self.foreground)
    }

    fn note_progress(&mut self, added: u32, appended: bool) -> bool {
        self.strategy.record(added, appended)
    }
}

pub struct ScreenFrameSource;

impl FrameSource for ScreenFrameSource {
    fn capture(&mut self, region: Region) -> Result<RgbaImage> {
        if region.width == 0 || region.height == 0 {
            bail!("滚动抓取区域为空");
        }
        // 只抓选区：Windows 走 GDI 区域 BitBlt，其他平台回退到整屏抓取再裁剪
        // （`capture_region` 内部处理）。Ubuntu 目前没有滚动截图入口，这条回退
        // 只是保证代码路径可编译、可复用，不代表 Linux 上能走到该功能。
        crate::capture::capture_region(region.x, region.y, region.width, region.height)
    }
}

pub enum ScrollEvent {
    Progress(Progress),
    Finished(Stitched),
    Cancelled,
    Failed(String),
}

/// 可注入的时间/等待源：生产实现用真实时间，测试用逻辑时间，避免 sleep。
trait Schedule {
    fn now(&mut self) -> Duration;
    fn wait(&mut self, duration: Duration);
}

struct RealSchedule {
    started: Instant,
}

impl RealSchedule {
    fn new() -> Self {
        Self {
            started: Instant::now(),
        }
    }
}

impl Schedule for RealSchedule {
    fn now(&mut self) -> Duration {
        self.started.elapsed()
    }

    fn wait(&mut self, duration: Duration) {
        if !duration.is_zero() {
            std::thread::sleep(duration);
        }
    }
}

pub struct ScrollWorker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ScrollWorker {
    pub fn spawn(
        mut source: Box<dyn FrameSource>,
        region: Region,
        config: Config,
        events: Sender<ScrollEvent>,
        repaint: Arc<dyn Fn() + Send + Sync>,
        wheel: Option<Box<dyn WheelDriver>>,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handle = std::thread::Builder::new()
            .name("scroll-capture".into())
            .spawn(move || {
                crate::debug_log!(
                    "scroll worker: thread started region=({}, {}) {}x{} auto={}",
                    region.x,
                    region.y,
                    region.width,
                    region.height,
                    wheel.is_some()
                );
                let mut schedule = RealSchedule::new();
                let repaint_cb = || repaint();
                run_loop(
                    source.as_mut(),
                    region,
                    config,
                    &stop_thread,
                    &events,
                    &mut schedule,
                    &repaint_cb,
                    wheel,
                );
                crate::debug_log!("scroll worker: thread finished");
            })
            .context("无法启动滚动采样线程")?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    /// 请求结束；worker 会在下一次循环检查时停止并回传部分结果。
    pub fn stop(&self) {
        crate::debug_log!("scroll worker: stop requested");
        self.stop.store(true, Ordering::SeqCst);
    }
}

impl Drop for ScrollWorker {
    fn drop(&mut self) {
        // 不能在这里 join：单帧抓屏在极端情况下可能卡住，F1/F3 停止时 UI 线程
        // 会被一起拖住。这里只发停止标记并放手；worker 在下一轮检查到标记后
        // 自行结束，通道断开后它写事件会失败并退出。
        crate::debug_log!("scroll worker: drop, detaching sample thread");
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.handle.take();
    }
}

/// 同步采样循环；`Schedule` 让测试可以立即推进时间而不 sleep。
// 采样循环由抓屏源、区域、配置、停止标志、事件通道等共同驱动，
// 拆结构体只会让调用点与测试各多一层包装。
#[allow(clippy::too_many_arguments)]
fn run_loop<R: Fn()>(
    source: &mut dyn FrameSource,
    region: Region,
    config: Config,
    stop: &AtomicBool,
    events: &Sender<ScrollEvent>,
    schedule: &mut dyn Schedule,
    repaint: &R,
    mut wheel: Option<Box<dyn WheelDriver>>,
) {
    schedule.wait(SETTLE);
    crate::debug_log!("scroll worker: settle done, starting capture loop");
    let mut session: Option<Session> = None;
    let mut dump = DebugFrameDump::from_env();
    let mut capture_errors = 0u32;
    // 没有滚轮驱动 = 手动模式：结束只由用户按 F1/F3/向上滚决定，不再按静默时长收尾。
    let manual = wheel.is_none();
    // 手动采样节奏：有变化时追帧，停住时放慢（见 MANUAL_POLL_*）。
    let mut interval = MANUAL_POLL_ACTIVE;

    loop {
        if stop.load(Ordering::SeqCst) {
            crate::debug_log!("scroll worker: user stop before capture");
            finish_with(session, StopReason::User, events);
            return;
        }

        let capture_started = schedule.now();
        crate::debug_log!(
            "scroll worker: capture start region=({}, {}) {}x{}",
            region.x,
            region.y,
            region.width,
            region.height
        );
        let captured = source.capture(region);
        let capture_elapsed = schedule.now().saturating_sub(capture_started);
        crate::debug_log!(
            "scroll worker: capture done in {}ms result={}",
            capture_elapsed.as_millis(),
            match &captured {
                Ok(frame) => format!("{}x{}", frame.width(), frame.height()),
                Err(err) => format!("error: {err:#}"),
            }
        );

        match captured {
            Ok(frame) => {
                capture_errors = 0;
                if session.is_none() {
                    if let Some(dump) = dump.as_mut() {
                        dump.save("initial", &frame);
                    }
                    let (width, height) = frame.dimensions();
                    let now = schedule.now();
                    let Some(mut new_session) = Session::new(frame, now, config.clone()) else {
                        let _ = events.send(ScrollEvent::Failed("首帧尺寸无效".into()));
                        return;
                    };
                    new_session.set_manual_scroll(manual);
                    if crate::config::debug_enabled() {
                        eprintln!(
                            "scroll: first frame {}x{} at {}ms",
                            width,
                            height,
                            now.as_millis()
                        );
                    }
                    let progress = Progress {
                        frames: 1,
                        height,
                        added: 0,
                        stop: None,
                        matched: None,
                        silent: false,
                        silent_steps: 0,
                        overlap_rejected: false,
                        unaligned: false,
                    };
                    if events.send(ScrollEvent::Progress(progress)).is_err() {
                        return;
                    }
                    session = Some(new_session);
                } else {
                    if let Some(dump) = dump.as_mut() {
                        dump.save("manual", &frame);
                    }
                    let progress = {
                        let session = session.as_mut().expect("session");
                        session.feed(frame, schedule.now())
                    };
                    debug_progress(&progress);
                    let stop = progress.stop;
                    let silent = progress.silent;
                    if events.send(ScrollEvent::Progress(progress)).is_err() {
                        return;
                    }
                    if let Some(reason) = stop {
                        let session = session.take().expect("session");
                        let stitched = session.finish(reason);
                        let _ = events.send(ScrollEvent::Finished(stitched));
                        return;
                    }
                    // 画面有变化（新增/回滚/对不上）都值得追帧；只有「整帧没变」
                    // 才放慢，避免用户阅读时白烧 CPU。
                    interval = if silent {
                        MANUAL_POLL_IDLE
                    } else {
                        MANUAL_POLL_ACTIVE
                    };
                }
            }
            Err(err) => {
                capture_errors += 1;
                if capture_errors >= MAX_CAPTURE_ERRORS {
                    if session.is_some() {
                        finish_with(session, StopReason::CaptureFailed, events);
                    } else {
                        let _ = events.send(ScrollEvent::Failed(format!("{err:#}")));
                    }
                    return;
                }
            }
        }

        if wheel.is_some() && session.is_some() {
            crate::debug_log!("scroll worker: switching to auto wheel loop");
            let mut wheel = wheel.take().expect("wheel");
            let session = session.take().expect("session");
            run_auto_loop(
                source,
                region,
                stop,
                events,
                schedule,
                repaint,
                &config,
                session,
                wheel.as_mut(),
                dump.as_mut(),
            );
            return;
        }

        repaint();
        schedule.wait(interval.saturating_sub(capture_elapsed));
    }
}

/// 自动滚轮采样：每轮滚一格、等页面渲染、抓一帧。连续多轮没有新增行即认为到底；
/// 从未新增则视为目标不可滚动并取消。
// 与 run_loop 同理：参数都是采样会话的独立输入，保持扁平签名。
#[allow(clippy::too_many_arguments)]
fn run_auto_loop<R: Fn()>(
    source: &mut dyn FrameSource,
    region: Region,
    stop: &AtomicBool,
    events: &Sender<ScrollEvent>,
    schedule: &mut dyn Schedule,
    repaint: &R,
    config: &Config,
    mut session: Session,
    wheel: &mut dyn WheelDriver,
    mut dump: Option<&mut DebugFrameDump>,
) {
    // 自动滚动：位置只会前进，匹配时可以用运动先验排除重复块。
    session.set_auto_scroll(true);
    let mut capture_errors = 0u32;
    let mut no_change = 0u32;
    // 本轮连续无新增是从什么时候开始的；用于按时间给 `NoProgress` 预算。
    let mut no_change_since: Option<Duration> = None;
    let mut appended = false;
    // 画面是否出现过任何变化：决定「整帧相同」是首屏纯色扫描，还是内容出现后的到底。
    let mut saw_change = false;
    crate::debug_log!("scroll worker: auto loop started");

    loop {
        if stop.load(Ordering::SeqCst) {
            crate::debug_log!("scroll worker: auto user stop");
            finish_with(Some(session), StopReason::User, events);
            return;
        }
        schedule.wait(SCROLL_INTERVAL);
        if stop.load(Ordering::SeqCst) {
            crate::debug_log!("scroll worker: auto user stop after interval");
            finish_with(Some(session), StopReason::User, events);
            return;
        }
        crate::debug_log!("scroll worker: injecting wheel");
        if let Err(err) = wheel.wheel_down() {
            crate::debug_log!("scroll worker: wheel failed: {err:#}");
            if appended {
                // 已经拼出内容时不要把长图丢掉：带着部分结果结束。
                finish_with(Some(session), StopReason::InputFailed, events);
            } else {
                let _ = events.send(ScrollEvent::Failed(format!("模拟滚轮失败：{err:#}")));
            }
            return;
        }
        // 不等固定时长：轮询到画面稳定再抓帧，既快又不会抓到平滑滚动的中间帧。
        let settle_started = schedule.now();
        let settled = {
            let previous = session.last_frame();
            capture_settled(
                source,
                region,
                schedule,
                stop,
                previous,
                config.scroll_min_wait,
                config.scroll_poll,
                config.scroll_settle_max,
            )
        };
        let settle_elapsed = schedule.now().saturating_sub(settle_started);
        let captured = match settled {
            Ok(Some(frame)) => Ok(frame),
            Ok(None) => {
                // 用户取消后不要再多抓一轮，也不要把半帧当结果。
                crate::debug_log!("scroll worker: settle cancelled");
                finish_with(Some(session), StopReason::User, events);
                return;
            }
            Err(err) => Err(err),
        };

        match captured {
            Ok(frame) => {
                capture_errors = 0;
                if let Some(dump) = dump.as_deref_mut() {
                    dump.save("auto", &frame);
                }
                let feed_started = schedule.now();
                let progress = session.feed(frame, schedule.now());
                let feed_elapsed = schedule.now().saturating_sub(feed_started);
                debug_progress(&progress);
                if crate::config::debug_enabled() {
                    eprintln!(
                        "scroll: timing frame={} settle={}ms feed={}ms",
                        progress.frames,
                        settle_elapsed.as_millis(),
                        feed_elapsed.as_millis()
                    );
                }
                let stop_reason = progress.stop;
                let added = progress.added;
                if !progress.silent {
                    saw_change = true;
                }
                if added > 0 {
                    appended = true;
                }
                // 让滚轮驱动知道这一轮是否真的推动了页面：PostMessage 成功
                // 不代表目标响应。已追加过内容后连续无新增属于到底判定，不能
                // 提前切 SendInput；从未追加过才在 2 轮后回退。
                let switched = wheel.note_progress(added, appended);
                if events.send(ScrollEvent::Progress(progress)).is_err() {
                    return;
                }
                if let Some(reason) = stop_reason {
                    finish_with(Some(session), reason, events);
                    return;
                }
                if added > 0 {
                    no_change = 0;
                    no_change_since = None;
                } else if switched {
                    // 本轮刚刚切到真实注入：不能把这一轮算进 Stable/NoProgress
                    // 预算，必须让下一轮 `wheel_down` 真正走 SendInput。
                    no_change = 0;
                    no_change_since = None;
                } else if progress.silent && !appended && !saw_change {
                    // 首屏纯色区域：整帧和上一帧完全相同，可能是页面继续滚动，
                    // 也可能已经到底——像素上不可区分。这里不能按「到底」收尾，
                    // 交给会话按 `silent_step_limit` 继续下探，多给几轮机会滚到内容。
                    // 只在「整场还没出现过任何变化」时这么做：一旦画面变过（内容已经
                    // 进入选区），之后的「完全相同」就按正常的连续无新增处理，否则
                    // 到了底部还要白等十几轮才结束。
                    if crate::config::debug_enabled() {
                        eprintln!(
                            "scroll: silent steps={} (scanning solid area)",
                            progress.silent_steps
                        );
                    }
                    no_change = 0;
                    no_change_since = None;
                } else {
                    // 单帧无新增可能只是平滑滚动/懒加载没结束，必须连续多帧确认；
                    // 之前成功追加过才算“到底”，从未追加过则是目标不可滚动——后者
                    // 更可能是选区选在了固定背景/图片上，按时间多给一点观察预算。
                    no_change += 1;
                    let now = schedule.now();
                    let since = *no_change_since.get_or_insert(now);
                    if appended && no_change >= AUTO_STABLE_STEPS {
                        finish_with(Some(session), StopReason::Stable, events);
                        return;
                    }
                    if !appended
                        && no_change >= AUTO_STABLE_STEPS
                        && now.saturating_sub(since) >= AUTO_NO_PROGRESS_BUDGET
                    {
                        finish_with(Some(session), StopReason::NoProgress, events);
                        return;
                    }
                }
            }
            Err(err) => {
                capture_errors += 1;
                if capture_errors >= MAX_CAPTURE_ERRORS {
                    if appended {
                        // 已经拼出内容时不要把长图丢掉：带着部分结果结束。
                        finish_with(Some(session), StopReason::CaptureFailed, events);
                    } else {
                        let _ = events.send(ScrollEvent::Failed(format!("{err:#}")));
                    }
                    return;
                }
            }
        }

        repaint();
    }
}

/// 抓一帧并等画面稳定：至少等 `min_wait`，之后每 `poll` 抓一次，
/// 连续两帧几乎相同且与滚动前不同就返回；超过 `max_wait` 返回最后一帧。
///
/// “与滚动前不同”这个条件很关键：应用可能还没开始滚动，先拍到两帧旧画面
/// 不能算稳定，否则会被误判成“到底”。
///
/// 返回 `Ok(None)` 表示等待期间用户取消：不必再抓一帧，交给上层按 User 收尾。
/// 帧尺寸变化会立即返回该帧，让上层统一判 `SizeChanged`，不在这里等满上限。
#[allow(clippy::too_many_arguments)]
fn capture_settled(
    source: &mut dyn FrameSource,
    region: Region,
    schedule: &mut dyn Schedule,
    stop: &AtomicBool,
    previous: &RgbaImage,
    min_wait: Duration,
    poll: Duration,
    max_wait: Duration,
) -> Result<Option<RgbaImage>> {
    let started = schedule.now();
    let mut captures = 0u32;

    schedule.wait(min_wait);
    if max_wait <= min_wait {
        captures += 1;
        let frame = source.capture(region)?;
        let reason = if frame.dimensions() != previous.dimensions() {
            "size-changed"
        } else {
            "single-capture"
        };
        return finish_settle(Ok(Some(frame)), started, captures, schedule, reason);
    }

    let poll = poll.max(Duration::from_millis(1));
    // 页面完全没动时不必等满动画上限：稳定 4 个轮询周期后返回旧画面，
    // 由 worker 的连续无新增逻辑判定到底。这样到底时不会每轮空等 900ms。
    let no_motion_after = min_wait.saturating_add(poll.saturating_mul(4));
    captures += 1;
    let mut last = source.capture(region)?;
    if last.dimensions() != previous.dimensions() {
        return finish_settle(Ok(Some(last)), started, captures, schedule, "size-changed");
    }
    let mut moved = !super::scroll::frames_almost_equal(&last, previous);
    loop {
        if stop.load(Ordering::SeqCst) {
            return finish_settle(Ok(None), started, captures, schedule, "cancelled");
        }
        // 用真实经过时间（含抓屏耗时）限制等待，抓屏慢时不会把上限拖成几秒。
        if schedule.now().saturating_sub(started) >= max_wait {
            return finish_settle(Ok(Some(last)), started, captures, schedule, "max-wait");
        }
        schedule.wait(poll);
        if stop.load(Ordering::SeqCst) {
            return finish_settle(Ok(None), started, captures, schedule, "cancelled");
        }
        captures += 1;
        let next = source.capture(region)?;
        if next.dimensions() != previous.dimensions() {
            return finish_settle(Ok(Some(next)), started, captures, schedule, "size-changed");
        }
        let stable = super::scroll::frames_almost_equal(&last, &next);
        // `moved` 一旦为真就不会再变；后面的轮询不必再为它做整帧比较（L4）。
        if !moved && !super::scroll::frames_almost_equal(&next, previous) {
            moved = true;
        }
        last = next;
        if stable {
            if moved {
                return finish_settle(Ok(Some(last)), started, captures, schedule, "stable");
            }
            if schedule.now().saturating_sub(started) >= no_motion_after {
                return finish_settle(Ok(Some(last)), started, captures, schedule, "no-motion");
            }
        }
    }
}

/// 统一输出 settle 的调试日志；成功/取消/错误都走这里，避免各返回点漏日志。
fn finish_settle(
    result: Result<Option<RgbaImage>>,
    started: Duration,
    captures: u32,
    schedule: &mut dyn Schedule,
    reason: &str,
) -> Result<Option<RgbaImage>> {
    if crate::config::debug_enabled() {
        let dimensions = match &result {
            Ok(Some(frame)) => format!("{}x{}", frame.width(), frame.height()),
            Ok(None) => "cancelled".to_string(),
            Err(_) => "error".to_string(),
        };
        eprintln!(
            "scroll: settle {}ms captures={captures} dims={dimensions} reason={reason}",
            schedule.now().saturating_sub(started).as_millis()
        );
    }
    result
}

fn finish_with(session: Option<Session>, reason: StopReason, events: &Sender<ScrollEvent>) {
    match session {
        Some(session) => {
            let stitched = session.finish(reason);
            let _ = events.send(ScrollEvent::Finished(stitched));
        }
        None => {
            let _ = events.send(ScrollEvent::Cancelled);
        }
    }
}

fn debug_progress(progress: &Progress) {
    if !crate::config::debug_enabled() {
        return;
    }
    match progress.matched {
        Some(MatchInfo { base, score }) => eprintln!(
            "scroll: frame={} base={base} score={score:.2} added={} height={} stop={:?}",
            progress.frames, progress.added, progress.height, progress.stop
        ),
        None => eprintln!(
            "scroll: frame={} no-match/unchanged added={} height={} overlap_rejected={} unaligned={} stop={:?}",
            progress.frames,
            progress.added,
            progress.height,
            progress.overlap_rejected,
            progress.unaligned,
            progress.stop
        ),
    }
}

#[cfg(test)]
mod wheel_strategy_tests {
    use super::*;

    #[test]
    fn keeps_posting_while_frames_advance() {
        let mut strategy = WheelStrategy::default();
        for _ in 0..20 {
            strategy.record(1, true);
            assert!(!strategy.use_input_only());
        }
    }

    #[test]
    fn switches_to_input_after_two_silent_posts_before_any_append() {
        let mut strategy = WheelStrategy::default();
        strategy.record(0, false);
        assert!(!strategy.use_input_only(), "第一轮可能是平滑滚动动画");
        strategy.record(0, false);
        assert!(strategy.use_input_only());
    }

    #[test]
    fn an_appended_session_keeps_posting_until_the_stable_budget() {
        // 已追加过内容：连续无新增是到底判定预算，worker 会先判 Stable，
        // 不能提前切 SendInput（预算到达前保持 PostMessage）。
        let mut strategy = WheelStrategy::default();
        for _ in 0..AUTO_STABLE_STEPS - 1 {
            strategy.record(0, true);
        }
        assert!(!strategy.use_input_only());
    }

    #[test]
    fn progress_after_a_single_silent_frame_keeps_posting() {
        let mut strategy = WheelStrategy::default();
        strategy.record(0, false);
        strategy.record(3, false);
        strategy.record(0, false);
        assert!(!strategy.use_input_only());
    }

    #[test]
    fn once_switched_input_is_never_abandoned() {
        let mut strategy = WheelStrategy::default();
        strategy.record(0, false);
        strategy.record(0, false);
        strategy.record(5, true);
        assert!(strategy.use_input_only());
    }

    #[test]
    fn missing_target_switches_immediately() {
        let mut strategy = WheelStrategy::default();
        strategy.force_input();
        strategy.record(3, true);
        assert!(strategy.use_input_only());
    }
}
