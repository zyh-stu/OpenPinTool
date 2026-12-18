//! 滚动截图的调试帧与长图转储。
//!
//! 仅在实际抓屏采样或设置了 `PIN_TOOL_SCROLL_DUMP` / `SCROLL_DUMP` 时使用：
//! 采样线程只克隆一帧投递到有界队列，PNG 编码在独立线程完成；超过上限的帧
//! 直接丢弃，收尾只做有界排空，绝不拖慢滚动截图本身。
//!
//! 单独成文件的原因：转储的上限策略、后台编码与排空等待约 300 行，和
//! `ScrollWorker` 的采样节奏没有共享状态。

use image::RgbaImage;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// 调试用逐帧落盘。
///
/// 只在实际抓屏的自动/手动采样路径创建；默认关闭，避免长会话持续写盘。
/// 帧序号按“最终采信的稳定帧”递增，便于和 stderr 中的 frame= 对齐。
///
/// 采样线程只克隆一帧并投递到队列：PNG 编码在独立线程完成，`SCROLL_DUMP`
/// 不会再把编码耗时算进 settle 计时，也不会在采样线程里同步 `image.save`。
/// 队列满时直接丢帧：调试转储绝不能拖慢采样节奏。
///
/// 收尾同理：Drop 里只做有界等待（`DUMP_DRAIN_TIMEOUT`），编码线程卡住时
/// 直接 detach，不让调试转储拖住滚动截图的结束。
pub(super) struct DebugFrameDump {
    jobs: Option<SyncSender<DumpJob>>,
    writer: Option<JoinHandle<DumpStats>>,
    /// 编码线程退出时置位并 `notify_all`，Drop 靠它做有界的排空等待。
    done: Arc<(Mutex<bool>, Condvar)>,
    limiter: DumpLimiter,
    next: u32,
    /// 已超过前 N 帧窗口后暂存的“最后一帧”；会话结束时才写盘。
    pending: Option<DumpJob>,
    /// 上次刷新 `pending` 的时刻；KeepLast 期间按秒节流，避免每个采样帧都拷整图。
    pending_at: Option<std::time::Instant>,
}

/// 一帧待编码的调试帧。
struct DumpJob {
    index: u32,
    label: &'static str,
    image: RgbaImage,
}

/// 编码线程的统计，结束时汇总到 stderr，便于确认转储是否被限流。
#[derive(Default)]
struct DumpStats {
    saved: u32,
    failed: u32,
}

/// 调试转储的上限策略。
///
/// 长会话可能有几百帧，全量写 PNG 既慢又可能吃满磁盘；默认只保留开头
/// 一段和最后一帧，足以定位“开始/结束/中途某段”的问题。
struct DumpLimiter {
    first_frames: u32,
    max_bytes: u64,
    emitted: u32,
    emitted_bytes: u64,
    last_bytes: Option<u64>,
    dropped: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DumpDecision {
    /// 立即入队编码。
    Queue,
    /// 暂存/替换为“最后一帧”，会话结束时再写。
    KeepLast,
    /// 已超过字节上限，本帧不保留。
    Skip,
}

/// `SCROLL_DUMP` 默认只保留的前 N 帧（含首帧）。
const DUMP_FIRST_FRAMES: u32 = 30;
/// 待写盘帧的原始像素总量上限（约 96MB）。
///
/// 限制的是队列中尚未编码的帧；PNG 编码后的体积通常小一个数量级。
/// 前 N 帧窗口会预留一帧的余量，保证“最后一帧”总有位置。
const DUMP_MAX_PENDING_BYTES: u64 = 96 * 1024 * 1024;
/// 编码线程的队列深度：编码慢于采样时直接丢帧，不阻塞采样线程。
const DUMP_QUEUE_DEPTH: usize = 2;
/// 采样收尾时等待编码线程排空队列的上限。
///
/// 调试转储只是诊断旁路：写盘可能被网络盘、磁盘忙或杀软扫描拖慢，采样收尾
/// 绝不能跟着无限等。超过该时间直接 detach，让线程自己写完。
const DUMP_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// KeepLast 阶段刷新「最后一帧」的最小间隔。
///
/// 采样间隔约 40ms；每个采样帧都 clone 整图（4K 约 33MB）只为在 Drop 时写一张，
/// 长会话纯属浪费。按秒刷新仍能保证最后一帧足够新，也让 `last` 的语义仍是
/// 「接近结束时的一帧」。
const KEEP_LAST_INTERVAL: Duration = Duration::from_secs(1);

impl DumpLimiter {
    fn new(first_frames: u32, max_bytes: u64) -> Self {
        Self {
            first_frames,
            max_bytes,
            emitted: 0,
            emitted_bytes: 0,
            last_bytes: None,
            dropped: 0,
        }
    }

    fn with_defaults() -> Self {
        Self::new(DUMP_FIRST_FRAMES, DUMP_MAX_PENDING_BYTES)
    }

    /// 决定本帧的去向。
    ///
    /// 前 `first_frames` 帧立即入队，但要求再留出一帧的预算给“最后一帧”：
    /// 同一会话的帧尺寸固定，按原始像素估算即可保证队列内存有上限。
    fn decide(&mut self, bytes: u64) -> DumpDecision {
        let reserve = bytes.saturating_mul(2);
        if self.emitted < self.first_frames
            && self.emitted_bytes.saturating_add(reserve) <= self.max_bytes
        {
            self.emitted += 1;
            self.emitted_bytes = self.emitted_bytes.saturating_add(bytes);
            return DumpDecision::Queue;
        }
        if self.emitted_bytes.saturating_add(bytes) <= self.max_bytes {
            self.last_bytes = Some(bytes);
            return DumpDecision::KeepLast;
        }
        self.dropped = self.dropped.saturating_add(1);
        DumpDecision::Skip
    }

    /// 编码线程来不及处理时也计入丢弃，最终日志能看出转储是否被截断。
    fn note_dropped(&mut self) {
        self.dropped = self.dropped.saturating_add(1);
    }

    #[cfg(test)]
    fn has_last(&self) -> bool {
        self.last_bytes.is_some()
    }
}

impl DebugFrameDump {
    pub(super) fn from_env() -> Option<Self> {
        let dir = crate::config::env_value("SCROLL_DUMP")?;
        let dir = PathBuf::from(dir.trim());
        if dir.as_os_str().is_empty() {
            return None;
        }
        Self::open(dir, DumpLimiter::with_defaults())
    }

    fn open(dir: PathBuf, limiter: DumpLimiter) -> Option<Self> {
        if let Err(err) = std::fs::create_dir_all(&dir) {
            eprintln!("scroll: 无法创建调试帧目录 {}: {err}", dir.display());
            return None;
        }
        let (jobs, receiver) = std::sync::mpsc::sync_channel(DUMP_QUEUE_DEPTH);
        let writer_dir = dir.clone();
        // 用闭包包一层：dump_writer 正常返回后置位完成信号；即使它 panic，
        // guard 的 Drop 也会置位，Drop 才不会白等满超时。
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let writer_done = done.clone();
        let writer = std::thread::Builder::new()
            .name("scroll-dump".into())
            .spawn(move || {
                let _guard = DumpDoneGuard(writer_done);
                dump_writer(receiver, &writer_dir)
            });
        let writer = match writer {
            Ok(handle) => handle,
            Err(err) => {
                eprintln!("scroll: 无法启动调试帧线程 {}: {err}", dir.display());
                return None;
            }
        };
        Some(Self {
            jobs: Some(jobs),
            writer: Some(writer),
            done,
            limiter,
            next: 1,
            pending: None,
            pending_at: None,
        })
    }

    pub(super) fn save(&mut self, label: &'static str, image: &RgbaImage) {
        let bytes = image.as_raw().len() as u64;
        let decision = self.limiter.decide(bytes);
        match decision {
            DumpDecision::Skip => {}
            DumpDecision::Queue => {
                let job = DumpJob {
                    index: self.take_index(),
                    label,
                    image: image.clone(),
                };
                self.enqueue(job);
            }
            // 只保留最新的一帧：旧的暂存帧直接丢弃，不再编码。刷新按秒节流——
            // 每个 40ms 采样帧都 clone 整图，一次手动会话就是几 GB memcpy，
            // 而 Drop 只写最后一帧（L12）。
            DumpDecision::KeepLast => {
                let now = std::time::Instant::now();
                let stale = self
                    .pending_at
                    .map(|at| now.duration_since(at) >= KEEP_LAST_INTERVAL)
                    .unwrap_or(true);
                if stale {
                    self.pending = Some(DumpJob {
                        index: self.take_index(),
                        label,
                        image: image.clone(),
                    });
                    self.pending_at = Some(now);
                }
            }
        }
    }

    fn take_index(&mut self) -> u32 {
        let index = self.next;
        self.next = self.next.saturating_add(1);
        index
    }

    fn enqueue(&mut self, job: DumpJob) {
        let Some(jobs) = self.jobs.as_ref() else {
            return;
        };
        if jobs.try_send(job).is_err() {
            // 编码线程跟不上时丢帧；采样线程绝不在这里等待。
            self.limiter.note_dropped();
        }
    }
}

impl Drop for DebugFrameDump {
    fn drop(&mut self) {
        // 补写“最后一帧”也走 try_send：Drop 位于采样线程的收尾路径上，
        // 阻塞投递会在编码线程卡住、队列已满时把整个滚动截图的结束拖住。
        // 丢一帧调试数据远好于让用户等下去。
        if let Some(mut job) = self.pending.take() {
            if let Some(jobs) = self.jobs.as_ref() {
                job.label = "last";
                if jobs.try_send(job).is_err() {
                    self.limiter.note_dropped();
                }
            }
        }
        // 先关闭发送端：编码线程的 `for job in receiver` 靠通道断开来结束，
        // 不需要额外的退出消息。
        drop(self.jobs.take());

        let Some(handle) = self.writer.take() else {
            return;
        };

        // 有界等待编码线程排空。调试转储只是旁路诊断，写盘慢（网络盘、
        // 杀软扫描、磁盘忙）时不能让采样收尾无限等待；超时就 detach。
        let (lock, finished) = &*self.done;
        let drained = {
            let guard = lock.lock().unwrap_or_else(|err| err.into_inner());
            let (guard, _) = finished
                .wait_timeout_while(guard, DUMP_DRAIN_TIMEOUT, |done| !*done)
                .unwrap_or_else(|err| err.into_inner());
            // 只要完成信号已置位就 join：线程可能恰好在超时边界退出，
            // 这时 join 只会等它收尾的最后几微秒，不该误判成 detach。
            *guard
        };
        if !drained {
            eprintln!(
                "scroll: 调试帧线程未在 {}s 内排空，已放弃等待，采样结束不被阻塞",
                DUMP_DRAIN_TIMEOUT.as_secs()
            );
            // 丢弃 JoinHandle 即 detach：不 join、不 panic，线程自己写完退出。
            let _ = handle;
            return;
        }

        let stats = match handle.join() {
            Ok(stats) => stats,
            Err(_) => {
                eprintln!("scroll: 调试帧线程异常结束");
                return;
            }
        };
        eprintln!(
            "scroll: dump finished saved={} failed={} dropped={} first_frames={}",
            stats.saved, stats.failed, self.limiter.dropped, self.limiter.first_frames
        );
    }
}

/// 编码线程退出时置位完成信号（含 panic 展开路径）。
struct DumpDoneGuard(Arc<(Mutex<bool>, Condvar)>);

impl Drop for DumpDoneGuard {
    fn drop(&mut self) {
        let (lock, finished) = &*self.0;
        let mut done = lock.lock().unwrap_or_else(|err| err.into_inner());
        *done = true;
        finished.notify_all();
    }
}

/// 编码线程：按队列顺序写 PNG，天然把编码耗时移出采样线程。
fn dump_writer(receiver: Receiver<DumpJob>, dir: &std::path::Path) -> DumpStats {
    let mut stats = DumpStats::default();
    for job in receiver {
        let (width, height) = job.image.dimensions();
        let name = format!(
            "{}-{:04}-{}-{width}x{height}.png",
            std::process::id(),
            job.index,
            job.label
        );
        let path = dir.join(name);
        match job.image.save(&path) {
            Ok(()) => {
                stats.saved += 1;
                eprintln!("scroll: dump {} -> {}", job.label, path.display());
            }
            Err(err) => {
                stats.failed += 1;
                eprintln!("scroll: dump 失败 {}: {err}", path.display());
            }
        }
    }
    stats
}

/// 把最终长图的落盘与 PNG 编码交给后台线程；返回句柄仅供测试等待完成。
pub(super) fn spawn_stitched_dump(
    image: Arc<RgbaImage>,
    dir: std::path::PathBuf,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("scroll-stitched-dump".into())
        .spawn(move || {
            if let Err(err) = std::fs::create_dir_all(&dir) {
                eprintln!("scroll: 无法创建长图转储目录 {}: {err}", dir.display());
                return;
            }
            let (width, height) = image.dimensions();
            // 异步编码可能跨越下一次截图；唯一文件名避免两个转储线程互相覆盖。
            static DUMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = DUMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let millis = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let path = dir.join(format!(
                "stitched-{}-{millis}-{seq}-{width}x{height}.png",
                std::process::id()
            ));
            if let Err(err) = image.save(&path) {
                eprintln!("scroll: 保存最终长图失败 {}: {err}", path.display());
            } else {
                eprintln!(
                    "scroll: dump stitched {width}x{height} -> {}",
                    path.display()
                );
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;
    use std::time::Instant;

    #[test]
    fn keeps_only_the_first_window_and_the_last_frame() {
        let mut limiter = DumpLimiter::new(3, 1_000_000);
        for _ in 0..3 {
            assert_eq!(limiter.decide(100), DumpDecision::Queue);
        }
        // 超出窗口后只暂存最后一帧，且不再增加编码队列。
        for _ in 0..5 {
            assert_eq!(limiter.decide(100), DumpDecision::KeepLast);
        }
        assert_eq!(limiter.emitted, 3, "前 N 帧不应被后续帧挤掉");
        assert!(limiter.has_last());
        assert_eq!(limiter.dropped, 0, "暂存替换不算丢弃");
    }

    #[test]
    fn keep_last_is_throttled_instead_of_cloning_every_frame() {
        // L12：KeepLast 每帧都 clone 整图没有意义；按秒刷新即可。
        let dir = tempfile::tempdir().unwrap();
        let mut dump = DebugFrameDump::open(
            dir.path().to_path_buf(),
            DumpLimiter::new(1, 1024 * 1024 * 1024),
        )
        .unwrap();
        let image = RgbaImage::from_pixel(4, 4, Rgba([1, 2, 3, 255]));

        dump.save("f", &image); // 第 1 帧：Queue
        dump.save("f", &image); // 进入 KeepLast：刷新一次
        let first = dump.pending.as_ref().unwrap().index;
        dump.save("f", &image); // 间隔内：不刷新
        assert_eq!(
            dump.pending.as_ref().unwrap().index,
            first,
            "间隔内不能每帧拷贝整图"
        );

        dump.pending_at = Some(Instant::now() - KEEP_LAST_INTERVAL * 2);
        dump.save("f", &image);
        assert!(
            dump.pending.as_ref().unwrap().index > first,
            "超过间隔后刷新为更新时间的一帧"
        );
    }

    #[test]
    fn reserves_room_for_the_last_frame() {
        // 每帧 200 字节、上限 500：若不预留，两帧入队后就没有“最后一张”了。
        let mut limiter = DumpLimiter::new(30, 500);
        assert_eq!(limiter.decide(200), DumpDecision::Queue);
        assert_eq!(limiter.decide(200), DumpDecision::KeepLast);
        assert_eq!(limiter.decide(200), DumpDecision::KeepLast);
        assert_eq!(limiter.emitted, 1);
        assert!(limiter.has_last());
    }

    #[test]
    fn skips_frames_over_the_byte_budget() {
        let mut limiter = DumpLimiter::new(30, 300);
        // 300 字节预算：放得下一帧 200，但放不下两帧，因此不入前 N 帧窗口。
        assert_eq!(limiter.decide(200), DumpDecision::KeepLast);
        assert!(limiter.has_last());
        assert_eq!(limiter.emitted, 0);

        let mut tiny = DumpLimiter::new(30, 100);
        assert_eq!(tiny.decide(200), DumpDecision::Skip);
        assert!(!tiny.has_last());
        assert_eq!(tiny.dropped, 1);
    }

    #[test]
    fn queue_overflow_is_counted_as_dropped() {
        let mut limiter = DumpLimiter::new(30, 1_000_000);
        limiter.note_dropped();
        limiter.note_dropped();
        assert_eq!(limiter.dropped, 2);
        assert!(!limiter.has_last());
    }

    #[test]
    fn dump_writes_a_bounded_set_of_frames() {
        // 只写 8×8 小图：验证“前 2 帧 + 最后一帧”的落盘策略，不产生大文件。
        let dir = std::env::temp_dir().join(format!(
            "pin-tool-dump-test-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);

        {
            let mut dump = DebugFrameDump::open(dir.clone(), DumpLimiter::new(2, 1_000_000))
                .expect("调试帧目录应能创建");
            for index in 0..5u8 {
                let image = RgbaImage::from_pixel(8, 8, Rgba([index, 0, 0, 255]));
                dump.save("auto", &image);
            }
            // 最后一帧走 try_send：编码线程还占着队列时按设计会丢帧。
            // 先等前两帧落盘（此时队列已被消化），让断言只验证“保留最后一帧”策略，
            // 而不是和编码线程抢队列容量。
            let deadline = Instant::now() + Duration::from_secs(5);
            while std::fs::read_dir(&dir)
                .map(|entries| entries.count())
                .unwrap_or(0)
                < 2
            {
                assert!(Instant::now() < deadline, "编码线程未在 5s 内写出前两帧");
                std::thread::sleep(Duration::from_millis(10));
            }
        } // Drop 补写最后一帧并等编码线程收尾

        let mut files: Vec<String> = std::fs::read_dir(&dir)
            .expect("调试帧目录应存在")
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        assert_eq!(files.len(), 3, "前 2 帧 + 最后一帧，实际 {files:?}");
        assert_eq!(
            files.iter().filter(|name| name.contains("-last-")).count(),
            1
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_detaches_a_stuck_writer_within_the_timeout() {
        // 假编码线程长时间不置位完成信号，模拟写盘卡住（网络盘/杀软扫描）。
        // Drop 必须在 `DUMP_DRAIN_TIMEOUT` 附近返回，而不是一路 join 到线程结束。
        let (jobs, receiver) = std::sync::mpsc::sync_channel(DUMP_QUEUE_DEPTH);
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let writer_done = done.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(DUMP_DRAIN_TIMEOUT + Duration::from_secs(3));
            let (lock, finished) = &*writer_done;
            *lock.lock().unwrap() = true;
            finished.notify_all();
            DumpStats::default()
        });

        let dump = DebugFrameDump {
            jobs: Some(jobs),
            writer: Some(handle),
            done,
            limiter: DumpLimiter::with_defaults(),
            next: 1,
            pending: None,
            pending_at: None,
        };

        let started = Instant::now();
        drop(dump);
        let elapsed = started.elapsed();
        drop(receiver);

        assert!(
            elapsed >= DUMP_DRAIN_TIMEOUT - Duration::from_millis(100),
            "应等待满超时才放弃，实际 {elapsed:?}"
        );
        assert!(
            elapsed < DUMP_DRAIN_TIMEOUT + Duration::from_secs(2),
            "超时后应立即 detach，实际 {elapsed:?}"
        );
    }

    #[test]
    fn stitched_dump_encodes_shared_pixels_in_the_worker() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("nested");
        let image = Arc::new(RgbaImage::from_pixel(7, 5, image::Rgba([1, 2, 3, 255])));

        let worker = spawn_stitched_dump(image.clone(), dir.clone()).unwrap();
        worker.join().unwrap();

        let path = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| name.starts_with("stitched-") && name.ends_with("-7x5.png"))
                    .unwrap_or(false)
            })
            .expect("后台线程应写出最终长图");
        let decoded = image::open(&path).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), (7, 5));
        assert_eq!(decoded.get_pixel(0, 0).0, [1, 2, 3, 255]);
        // 编码期间只传递 Arc，调用方仍持有同一份像素。
        assert_eq!(image.dimensions(), (7, 5));
    }
}
