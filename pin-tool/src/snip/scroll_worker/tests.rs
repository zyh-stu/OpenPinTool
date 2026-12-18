//! 滚动采样循环、滚动方向与稳定判定的回归测试。

use super::*;
use image::{imageops, Rgba};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::mpsc;

#[derive(Default)]
struct FakeSchedule {
    now: Duration,
}

impl Schedule for FakeSchedule {
    fn now(&mut self) -> Duration {
        self.now
    }

    fn wait(&mut self, duration: Duration) {
        self.now += duration;
    }
}

struct FakeSource {
    frames: VecDeque<Result<RgbaImage>>,
    stop: Arc<AtomicBool>,
    stop_after: Option<usize>,
    captures: usize,
}

impl FakeSource {
    fn new(frames: Vec<RgbaImage>, stop: Arc<AtomicBool>, stop_after: Option<usize>) -> Self {
        Self {
            frames: frames.into_iter().map(Ok).collect(),
            stop,
            stop_after,
            captures: 0,
        }
    }
}

impl FrameSource for FakeSource {
    fn capture(&mut self, _region: Region) -> Result<RgbaImage> {
        self.captures += 1;
        if Some(self.captures) == self.stop_after {
            self.stop.store(true, Ordering::SeqCst);
        }
        self.frames
            .pop_front()
            .unwrap_or_else(|| Err(anyhow::anyhow!("没有更多脚本帧")))
    }
}

fn noise(width: u32, height: u32, salt: u32) -> RgbaImage {
    let mut image = RgbaImage::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let mut state = x
                .wrapping_mul(0x9E37_79B1)
                .wrapping_add(y.wrapping_mul(0x85EB_CA77))
                .wrapping_add(salt);
            state ^= state >> 16;
            state = state.wrapping_mul(0x7FEB_352D);
            state ^= state >> 15;
            image.put_pixel(
                x,
                y,
                Rgba([
                    (state & 0xFF) as u8,
                    ((state >> 8) & 0xFF) as u8,
                    ((state >> 16) & 0xFF) as u8,
                    255,
                ]),
            );
        }
    }
    image
}

fn frame_at(source: &RgbaImage, offset: u32, height: u32) -> RgbaImage {
    imageops::crop_imm(source, 0, offset, source.width(), height).to_image()
}

/// 测试里禁用“等待画面稳定”的轮询：每轮只抓一帧，脚本帧序列才可控。
fn test_config() -> Config {
    Config {
        scroll_settle_max: Duration::ZERO,
        ..Default::default()
    }
}

fn run(
    source: &mut FakeSource,
    stop: Arc<AtomicBool>,
    schedule: &mut FakeSchedule,
) -> Vec<ScrollEvent> {
    let (tx, rx) = mpsc::channel();
    run_loop(
        source,
        Region {
            x: 0,
            y: 0,
            width: 64,
            height: 120,
        },
        test_config(),
        &stop,
        &tx,
        schedule,
        &|| {},
        None,
    );
    rx.try_iter().collect()
}

/// 假的滚轮：只计数，可选地在第 N 次滚动时模拟用户按下 F1/F3。
struct FakeWheel {
    calls: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    stop_after: Option<usize>,
}

impl FakeWheel {
    fn new(calls: Arc<AtomicUsize>, stop: Arc<AtomicBool>) -> Self {
        Self {
            calls,
            stop,
            stop_after: None,
        }
    }

    fn stopping_after(calls: Arc<AtomicUsize>, stop: Arc<AtomicBool>, n: usize) -> Self {
        Self {
            calls,
            stop,
            stop_after: Some(n),
        }
    }
}

impl WheelDriver for FakeWheel {
    fn wheel_down(&mut self) -> Result<()> {
        let calls = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.stop_after == Some(calls) {
            self.stop.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
}

/// 与 `run` 相同的上下文，但挂上自动滚轮驱动器。
fn run_with_wheel(
    source: &mut FakeSource,
    stop: Arc<AtomicBool>,
    schedule: &mut FakeSchedule,
    wheel: Box<dyn WheelDriver>,
) -> Vec<ScrollEvent> {
    let (tx, rx) = mpsc::channel();
    run_loop(
        source,
        Region {
            x: 0,
            y: 0,
            width: 64,
            height: 120,
        },
        test_config(),
        &stop,
        &tx,
        schedule,
        &|| {},
        Some(wheel),
    );
    rx.try_iter().collect()
}

fn finished(events: Vec<ScrollEvent>) -> Stitched {
    match events.into_iter().last() {
        Some(ScrollEvent::Finished(stitched)) => stitched,
        _ => panic!("expected Finished event"),
    }
}

#[test]
fn stitches_until_the_user_stops() {
    let source = noise(64, 600, 0);
    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(
        vec![
            frame_at(&source, 0, 120),
            frame_at(&source, 30, 120),
            frame_at(&source, 80, 120),
        ],
        stop.clone(),
        Some(3),
    );
    let mut schedule = FakeSchedule::default();
    let stitched = finished(run(&mut fake, stop, &mut schedule));

    assert_eq!(stitched.stop, StopReason::User);
    assert_eq!(stitched.image.height(), 200);
    assert_eq!(stitched.frames, 3);
    assert_eq!(fake.captures, 3);
}

#[test]
fn stop_before_the_first_frame_is_cancelled() {
    let stop = Arc::new(AtomicBool::new(true));
    let mut fake = FakeSource::new(vec![], stop.clone(), None);
    let mut schedule = FakeSchedule::default();
    let events = run(&mut fake, stop, &mut schedule);
    assert!(matches!(events.as_slice(), [ScrollEvent::Cancelled]));
    assert_eq!(fake.captures, 0, "停止后不应再抓帧");
}

#[test]
fn three_capture_errors_before_the_first_frame_fail() {
    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource {
        frames: (0..3)
            .map(|_| Err(anyhow::anyhow!("capture failed")))
            .collect(),
        stop: stop.clone(),
        stop_after: None,
        captures: 0,
    };
    let mut schedule = FakeSchedule::default();
    let events = run(&mut fake, stop, &mut schedule);
    assert!(matches!(events.last(), Some(ScrollEvent::Failed(_))));
    assert_eq!(fake.captures, 3);
}

#[test]
fn capture_errors_after_a_frame_finish_with_partial_result() {
    let source = noise(64, 400, 1);
    let stop = Arc::new(AtomicBool::new(false));
    let mut frames = vec![Ok(frame_at(&source, 0, 120))];
    frames.extend((0..3).map(|_| Err(anyhow::anyhow!("capture failed"))));
    let mut fake = FakeSource {
        frames: frames.into(),
        stop: stop.clone(),
        stop_after: None,
        captures: 0,
    };
    let mut schedule = FakeSchedule::default();
    let stitched = finished(run(&mut fake, stop, &mut schedule));
    assert_eq!(stitched.stop, StopReason::CaptureFailed);
    assert_eq!(stitched.image.height(), 120);
}

#[test]
fn a_frame_size_change_ends_the_session() {
    let source = noise(64, 400, 2);
    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(
        vec![
            frame_at(&source, 0, 120),
            RgbaImage::from_pixel(64, 100, Rgba([1, 2, 3, 255])),
        ],
        stop.clone(),
        None,
    );
    let mut schedule = FakeSchedule::default();
    let stitched = finished(run(&mut fake, stop, &mut schedule));
    assert_eq!(stitched.stop, StopReason::SizeChanged);
    assert_eq!(stitched.image.height(), 120);
}

#[test]
fn unchanged_frames_do_not_end_the_session() {
    let source = noise(64, 400, 3);
    let frame = frame_at(&source, 0, 120);
    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(
        vec![frame.clone(), frame.clone(), frame],
        stop.clone(),
        Some(3),
    );
    let mut schedule = FakeSchedule::default();
    let stitched = finished(run(&mut fake, stop, &mut schedule));
    assert_eq!(stitched.stop, StopReason::User);
    assert_eq!(stitched.image.height(), 120);
}

#[test]
fn capture_settled_waits_until_the_scroll_animation_stops() {
    let source = noise(64, 400, 0);
    let previous = frame_at(&source, 0, 120);
    // 第一张是动画中间帧，后两张是滚动停止后的同一画面。
    let frames = vec![
        frame_at(&source, 40, 120),
        frame_at(&source, 80, 120),
        frame_at(&source, 80, 120),
    ];
    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(frames, stop.clone(), None);
    let mut schedule = FakeSchedule::default();

    let settled = capture_settled(
        &mut fake,
        Region {
            x: 0,
            y: 0,
            width: 64,
            height: 120,
        },
        &mut schedule,
        &stop,
        &previous,
        Duration::ZERO,
        Duration::from_millis(10),
        Duration::from_millis(100),
    )
    .unwrap()
    .unwrap();

    assert_eq!(settled.as_raw(), frame_at(&source, 80, 120).as_raw());
    assert_eq!(fake.captures, 3, "需要连续两帧一致才认为动画停止");
}

#[test]
fn capture_settled_returns_early_when_the_page_did_not_move() {
    let previous = noise(64, 120, 0);
    let frames = vec![previous.clone(); 5];
    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(frames, stop.clone(), None);
    let mut schedule = FakeSchedule::default();

    let settled = capture_settled(
        &mut fake,
        Region {
            x: 0,
            y: 0,
            width: 64,
            height: 120,
        },
        &mut schedule,
        &stop,
        &previous,
        Duration::ZERO,
        Duration::from_millis(10),
        Duration::from_millis(100),
    )
    .unwrap()
    .unwrap();

    assert_eq!(settled.as_raw(), previous.as_raw());
    assert_eq!(schedule.now, Duration::from_millis(40));
    assert_eq!(fake.captures, 5, "无移动时应稳定 4 个轮询周期后提前返回");
}

#[test]
fn capture_settled_stops_immediately_when_cancelled() {
    // 第一帧抓到后用户取消：不应再等/抓下一轮动画。
    let previous = noise(64, 120, 10);
    let frames = vec![noise(64, 120, 11); 5];
    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(frames, stop.clone(), Some(1));
    let mut schedule = FakeSchedule::default();

    let settled = capture_settled(
        &mut fake,
        Region {
            x: 0,
            y: 0,
            width: 64,
            height: 120,
        },
        &mut schedule,
        &stop,
        &previous,
        Duration::ZERO,
        Duration::from_millis(10),
        Duration::from_millis(900),
    )
    .unwrap();

    assert!(settled.is_none(), "取消后不应返回半帧");
    assert_eq!(fake.captures, 1, "取消后不应再抓帧");
}

#[test]
fn capture_settled_returns_immediately_on_a_size_change() {
    // 抓屏区域尺寸变了就没必要继续等动画（等也等不到一致），
    // 立即返回让上层按 SizeChanged 收尾。
    let previous = noise(64, 120, 12);
    let frames = vec![
        noise(64, 120, 13),
        RgbaImage::from_pixel(64, 100, Rgba([1, 2, 3, 255])),
        noise(64, 120, 14),
    ];
    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(frames, stop.clone(), None);
    let mut schedule = FakeSchedule::default();

    let settled = capture_settled(
        &mut fake,
        Region {
            x: 0,
            y: 0,
            width: 64,
            height: 120,
        },
        &mut schedule,
        &stop,
        &previous,
        Duration::ZERO,
        Duration::from_millis(10),
        Duration::from_millis(900),
    )
    .unwrap()
    .unwrap();

    assert_eq!(settled.dimensions(), (64, 100));
    assert_eq!(fake.captures, 2, "尺寸变化后应立即返回，不再等待");
    assert_eq!(schedule.now, Duration::from_millis(10));
}

#[test]
fn auto_scroll_stops_after_confirming_the_bottom() {
    // 页面总高 600，选区高 120，每次滚动 40：滚到底后连续 3 帧完全相同才结束。
    let source = noise(64, 600, 0);
    let mut frames = vec![frame_at(&source, 0, 120)];
    frames.extend((1..=12).map(|step| frame_at(&source, step * 40, 120)));
    frames.extend((0..3).map(|_| frame_at(&source, 480, 120)));

    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(frames, stop.clone(), None);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut schedule = FakeSchedule::default();

    let stitched = finished(run_with_wheel(
        &mut fake,
        stop.clone(),
        &mut schedule,
        Box::new(FakeWheel::new(calls.clone(), stop)),
    ));

    assert_eq!(stitched.stop, StopReason::Stable);
    assert_eq!(stitched.image.height(), 600);
    assert_eq!(stitched.appended_rows, 480);
    assert_eq!(stitched.frames, 16);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        15,
        "到底后需要再滚 3 次确认，前 12 次用于推进"
    );
}

/// 大部分空白、只有一条 40px 纹理带的页面；用于验证动画带与滚动判定的区分。
fn banded_page(salt: u32) -> RgbaImage {
    let mut page = RgbaImage::from_pixel(64, 600, Rgba([255, 255, 255, 255]));
    let texture = noise(64, 40, salt);
    imageops::overlay(&mut page, &texture, 0, 100);
    page
}

#[test]
fn auto_scroll_treats_an_animated_band_as_stable() {
    // 页面大部分是空白，只有一条纹理带；到底后纹理带自己变色（动画）。
    // 所有能提供信息的候选带都压在这条带上，整帧匹配必然失败，但页面没有
    // 滚动。不能因此判 Lost，否则永远走不到 Stable。
    let page = banded_page(21);
    let initial = frame_at(&page, 0, 120);
    let scrolled = frame_at(&page, 40, 120);
    let mut frames = vec![initial, scrolled.clone()];
    frames.extend((1..=3).map(|step| {
        let mut frame = scrolled.clone();
        // 纹理带在滚动 40px 后位于帧内 60..100。
        for y in 60..100u32 {
            for x in 0..frame.width() {
                frame.put_pixel(x, y, Rgba([(step * 60) as u8, 30, 200, 255]));
            }
        }
        frame
    }));

    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(frames, stop.clone(), None);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut schedule = FakeSchedule::default();

    let stitched = finished(run_with_wheel(
        &mut fake,
        stop.clone(),
        &mut schedule,
        Box::new(FakeWheel::new(calls.clone(), stop)),
    ));

    assert_eq!(stitched.stop, StopReason::Stable);
    assert_eq!(stitched.image.height(), 160);
    assert_eq!(stitched.appended_rows, 40);
    assert_eq!(calls.load(Ordering::SeqCst), 4, "1 次推进 + 3 次到底确认");
}

/// 把真实策略接到假滚轮上：切到 `SendInput` 后继续返回成功并计数。
struct StrategyWheel {
    strategy: WheelStrategy,
    input_calls: Arc<AtomicUsize>,
}

impl WheelDriver for StrategyWheel {
    fn wheel_down(&mut self) -> Result<()> {
        if self.strategy.use_input_only() {
            self.input_calls.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    fn note_progress(&mut self, added: u32, appended: bool) -> bool {
        self.strategy.record(added, appended)
    }
}

#[test]
fn auto_scroll_tries_input_before_declaring_the_bottom() {
    // 已追加过内容后，连续无新增通常会判 Stable；但如果目标之前只响应
    // PostMessage、随后转成 Raw Input，切换 SendInput 与 Stable 阈值会在
    // 同一轮发生，导致从未真正回退。这里断言切换后至少再注入一次，
    // 然后才允许以 Stable 收尾。
    let source = noise(64, 600, 22);
    let mut frames = vec![frame_at(&source, 0, 120)];
    frames.extend((1..=3).map(|step| frame_at(&source, step * 40, 120)));
    // 3 轮触发切换 + 3 轮给切换后的真实注入确认到底。
    frames.extend((0..7).map(|_| frame_at(&source, 120, 120)));

    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(frames, stop.clone(), None);
    let inputs = Arc::new(AtomicUsize::new(0));
    let mut schedule = FakeSchedule::default();

    let stitched = finished(run_with_wheel(
        &mut fake,
        stop,
        &mut schedule,
        Box::new(StrategyWheel {
            strategy: WheelStrategy::default(),
            input_calls: inputs.clone(),
        }),
    ));

    assert_eq!(stitched.stop, StopReason::Stable);
    assert!(
        inputs.load(Ordering::SeqCst) >= 1,
        "切换到 SendInput 后必须真正注入，不能当轮直接 Stable"
    );
}

#[test]
fn auto_scroll_ignores_a_transient_stall() {
    // 页面加载/动画造成一帧无新增，不能当成到底；后续内容仍应继续拼接。
    let source = noise(64, 400, 9);
    let mut frames = vec![
        frame_at(&source, 0, 120),
        frame_at(&source, 40, 120),
        frame_at(&source, 40, 120),
    ];
    frames.extend((3..=7).map(|step| frame_at(&source, step * 40, 120)));
    frames.extend((0..3).map(|_| frame_at(&source, 280, 120)));

    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(frames, stop.clone(), None);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut schedule = FakeSchedule::default();

    let stitched = finished(run_with_wheel(
        &mut fake,
        stop.clone(),
        &mut schedule,
        Box::new(FakeWheel::new(calls.clone(), stop)),
    ));

    assert_eq!(stitched.stop, StopReason::Stable);
    assert_eq!(stitched.image.height(), 400);
    assert_eq!(stitched.appended_rows, 280);
}

#[test]
fn auto_scroll_without_movement_reports_no_progress() {
    // 目标不可滚动：每帧画面完全相同，只能是纯色区域或已经到底。首屏还没
    // 追加过内容时按 `silent_step_limit` 继续下探，探到上限才判 NoProgress。
    let source = noise(64, 400, 4);
    let frame = frame_at(&source, 0, 120);
    let stop = Arc::new(AtomicBool::new(false));
    let limit = Config::default().silent_step_limit;
    let mut fake = FakeSource::new(vec![frame; limit as usize + 1], stop.clone(), None);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut schedule = FakeSchedule::default();

    let stitched = finished(run_with_wheel(
        &mut fake,
        stop.clone(),
        &mut schedule,
        Box::new(FakeWheel::new(calls.clone(), stop)),
    ));

    assert_eq!(stitched.stop, StopReason::NoProgress);
    assert_eq!(stitched.image.height(), 120);
    assert_eq!(calls.load(Ordering::SeqCst), limit as usize);
}

#[test]
fn content_without_overlap_stops_soon_instead_of_scanning_like_a_solid_page() {
    // 选区很矮时滚轮一步会跨过整个选区：画面变了，但与纯色画布没有重叠可匹配。
    // 这种「变了却一直对不上」不能继续按首屏纯色扫描，否则到底后还要白等十几轮。
    let white = RgbaImage::from_pixel(64, 120, Rgba([250, 250, 250, 255]));
    let mut content = RgbaImage::from_pixel(64, 120, Rgba([250, 250, 250, 255]));
    for y in 0..120u32 {
        for x in 0..64u32 {
            content.put_pixel(x, y, Rgba([(x * 3) as u8, (y * 2) as u8, 40, 255]));
        }
    }
    let mut frames = vec![white.clone(), white, content.clone()];
    frames.extend((0..30).map(|_| content.clone()));

    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(frames, stop.clone(), None);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut schedule = FakeSchedule::default();

    let stitched = finished(run_with_wheel(
        &mut fake,
        stop.clone(),
        &mut schedule,
        Box::new(FakeWheel::new(calls.clone(), stop)),
    ));

    assert_eq!(stitched.stop, StopReason::NoProgress);
    assert_eq!(stitched.appended_rows, 0);
    let calls = calls.load(Ordering::SeqCst);
    assert!(
        calls < 24,
        "已经出现内容后不应再按纯色扫描满 24 轮（实际 {calls} 轮）"
    );
}

#[test]
fn auto_scroll_stops_when_user_asks() {
    // 自动滚轮进行中按 F1/F3：当前帧仍会被拼进去，但不追加下一次滚动。
    let source = noise(64, 400, 5);
    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(
        vec![
            frame_at(&source, 0, 120),
            frame_at(&source, 40, 120),
            frame_at(&source, 80, 120),
        ],
        stop.clone(),
        None,
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let mut schedule = FakeSchedule::default();

    let stitched = finished(run_with_wheel(
        &mut fake,
        stop.clone(),
        &mut schedule,
        Box::new(FakeWheel::stopping_after(calls.clone(), stop, 2)),
    ));

    assert_eq!(stitched.stop, StopReason::User);
    assert_eq!(stitched.image.height(), 200);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// 始终失败的滚轮：注入错误应在没有内容时直接报错。
struct FailingWheel;

impl WheelDriver for FailingWheel {
    fn wheel_down(&mut self) -> Result<()> {
        anyhow::bail!("测试注入失败")
    }
}

/// 前 N 次成功的滚轮；用于验证中途失败时保留已拼内容。
struct FailAfterWheel {
    ok_calls: usize,
}

impl WheelDriver for FailAfterWheel {
    fn wheel_down(&mut self) -> Result<()> {
        if self.ok_calls == 0 {
            anyhow::bail!("测试注入失败");
        }
        self.ok_calls -= 1;
        Ok(())
    }
}

#[test]
fn auto_scroll_wheel_error_before_any_append_fails() {
    let source = noise(64, 400, 7);
    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(vec![frame_at(&source, 0, 120)], stop.clone(), None);
    let mut schedule = FakeSchedule::default();

    let events = run_with_wheel(&mut fake, stop, &mut schedule, Box::new(FailingWheel));

    assert!(matches!(events.last(), Some(ScrollEvent::Failed(_))));
    assert_eq!(fake.captures, 1);
}

#[test]
fn auto_scroll_wheel_error_keeps_partial_result() {
    let source = noise(64, 400, 8);
    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(
        vec![frame_at(&source, 0, 120), frame_at(&source, 40, 120)],
        stop.clone(),
        None,
    );
    let mut schedule = FakeSchedule::default();

    let stitched = finished(run_with_wheel(
        &mut fake,
        stop,
        &mut schedule,
        Box::new(FailAfterWheel { ok_calls: 1 }),
    ));

    assert_eq!(stitched.stop, StopReason::InputFailed);
    assert_eq!(stitched.image.height(), 160);
}

#[test]
fn manual_mode_ignores_silence_and_no_progress_until_the_user_stops() {
    // 没有滚轮驱动（手动滚动）：用户停下来阅读时不能自动结束。
    // 时间完全由 `FakeSchedule` 的 `wait` 推进，不能按真实采样间隔估算帧耗时；
    // 而且第二帧已经追加了 40 行，20 秒无进展预算本来就不会触发。这里只锁
    // 「手动模式下连续 78 帧无新增也不会自动收尾」这一条行为。
    let source = noise(64, 400, 6);
    let mut frames = vec![frame_at(&source, 0, 120), frame_at(&source, 40, 120)];
    frames.extend((0..78).map(|_| frame_at(&source, 40, 120)));

    let stop = Arc::new(AtomicBool::new(false));
    let mut fake = FakeSource::new(frames, stop.clone(), Some(80));
    let mut schedule = FakeSchedule::default();

    let stitched = finished(run(&mut fake, stop, &mut schedule));

    assert_eq!(stitched.stop, StopReason::User);
    assert_eq!(stitched.image.height(), 160);
    assert_eq!(stitched.appended_rows, 40);
    assert_eq!(fake.captures, 80, "用户按下 F3 之前必须持续采样");
}
