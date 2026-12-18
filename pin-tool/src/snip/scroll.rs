//! 滚动截图的增量拼接核心（纯逻辑）。
//!
//! 设计约束：
//! - 只向下追加，不向前插帧：回滚或已包含的帧只记为「无新增」，
//!   避免破坏已经拼好的结果。
//! - 匹配使用多条候选带 + 重叠区验证：顶部带支持 24px 的小重叠，
//!   较低的带可以避开选区里的固定标题栏/表头。
//! - 画布只追加行，`finish` 一次性转成图像，避免每帧复制整张长图。
//! - 帧底部连续两帧相同、自带纹理且有上边界的小条带（固定页脚 / 输入框）
//!   会在追加时剔除；空白留白、纯色条带和超长条带一律不猜，保持原行为。
//! - 时间由调用方传入，不 sleep、不读环境变量，便于单测。

mod back;
mod motion;
mod solid;
#[cfg(test)]
mod tests;

use back::{BACK_SCROLL_CONFIRM_STEPS, BACK_SCROLL_MIN_MARGIN, BACK_SEARCH_INTERVAL};
use image::RgbaImage;
use motion::{ambiguity_second, choose_candidate, MOTION_PRIOR_MIN_WINDOW};
use solid::{frames_mostly_static, uniform_top_rows};
use std::sync::Arc;
use std::time::Duration;

/// 候选匹配带中心相对帧高的位置。
///
/// 顶部带用于重叠只有 24px 的情况；较低位置的带用于避开固定表头。
const BAND_FRACTIONS: [f32; 4] = [0.0, 0.30, 0.60, 0.85];

/// 稀疏文本页面中，24px 带很容易整个落在空白行间。
/// 额外用 64px 高、按纹理强度挑选的带，保证候选里包含足够文字。
const ROBUST_BAND_HEIGHT: u32 = 64;
const ROBUST_BAND_SCAN_STEP: u32 = 32;
const ROBUST_BAND_LIMIT: usize = 4;

/// 粗扫保留的候选偏移数（彼此至少隔 `CANDIDATE_MIN_GAP` 行）。
///
/// 粗扫用部分行评分挑候选，真正决定接受/拒绝的仍是完整带评分：
/// 候选越多越不容易漏掉真正的次优位置（歧义判定依赖它）。
const COARSE_CANDIDATES: usize = 8;
/// 粗扫每 4 行取 1 行：分数只用于排序候选，不参与匹配判定。
///
/// 这是行步长的上限；短带（24px）会自适应到 3 行，保证至少 8 行参与评分。
const COARSE_ROW_STRIDE: u32 = 4;
/// 粗扫在列方向至少要保留的采样数。
///
/// 步长取 `min(配置步长, sample_width / COARSE_COLUMNS)`：窄选区不会退化成
/// 只采一列，宽选区保持原有密度（判定仍由细扫的完整带评分负责）。
const COARSE_COLUMNS: u32 = 16;
/// 粗扫的列采样再稀疏 4 倍（与 `horizontal_stride` 相乘）。
///
/// 粗扫只需要“哪个偏移更接近”，不需要精确分数；细扫仍用配置里的原始步长。
const COARSE_SAMPLE_MULTIPLIER: u32 = 4;
/// 细扫窗口：候选两侧各 2 行，覆盖近似分数在相邻偏移上的抖动。
const REFINE_WINDOW: u32 = 2;
/// 候选之间的最小间距；小于 3 行的偏移会被歧义判定当成同一位置。
const CANDIDATE_MIN_GAP: u32 = 3;
/// 接受候选所需的最小有效重叠：选区高度的 1/8（不小于 `min_overlap`）。
///
/// 重叠太少时，分数主要由大片空白决定，很容易「看起来很低」却对齐到错误位置；
/// 选区越高，绝对重叠就应该越大。用 1/8 而不是更激进的比例，是为了保住
/// 「24px 最小重叠也能拼」的既有契约。
const MIN_OVERLAP_FRACTION: u32 = 8;

/// 判歧义时两条候选位置至少要隔多少行。
///
/// 触摸板/平滑滚动会以亚像素移动渲染，真实位置附近 1–3 行的候选评分几乎相同；
/// 用 3 行当“不同位置”会把同一次对齐判成歧义，整场都接不上。真正的重复内容
/// （文本行、表格条纹）间距通常远大于 8px。
const AMBIGUITY_MIN_GAP: i64 = 8;

/// 长图预览的初始高度占屏幕高度的比例；宽度按图片比例换算，不强行铺满屏宽。
const PREVIEW_HEIGHT_FRACTION: f32 = 0.8;

/// 画布字节上限（RGBA）。
///
/// `max_height` 只限制行数，极宽的长图仍可能吃掉 GB 级内存：
/// 11520×20000×4 ≈ 0.9GB，后续导出/预览再复制一份就会分配失败并 abort。
/// 256MB 足够容纳 4K 宽、约 1.6 万行的长图；超过时按字节截断并以
/// `MaxHeight` 收尾（对用户而言同样是“画布到顶”）。
pub const MAX_CANVAS_BYTES: u64 = 256 * 1024 * 1024;

/// 固定底栏（页脚 / 输入框）检测的条带高度下限。
///
/// 少于 4 行时与文本行距留白几乎无法区分，剔除的代价却是永久丢掉真实行，
/// 因此宁可不处理。
const FIXED_BOTTOM_MIN_ROWS: u32 = 4;
/// 固定底栏检测的条带高度上限。
///
/// 更宽的条带可能盖住大片正文；只对浏览器/编辑器常见的窄页脚做保守处理，
/// 超过上限时保持原行为（底栏会重复，但不会误删内容）。
const FIXED_BOTTOM_MAX_ROWS: u32 = 16;
/// 固定底栏内部至少要有的行内差异（按 RGB 方差衡量）。
///
/// 空白页脚与文本行距留白是纯色条带，逐帧看也“完全相同”，但它们属于页面
/// 内容；固定底栏通常有边框、文字或按钮，方差远高于该阈值。取 2.0 与候选带
/// 的 `min_band_variance` 同量级，避免把轻微压缩噪声当成纹理。
const FIXED_BOTTOM_MIN_VARIANCE: f32 = 2.0;

#[derive(Clone, Debug)]
pub struct Config {
    pub band_height: u32,
    pub horizontal_stride: u32,
    pub min_overlap: u32,
    pub match_tolerance: f32,
    pub ambiguity_margin: f32,
    pub ambiguity_ratio: f32,
    pub min_band_variance: f32,
    pub unchanged_tolerance: f32,
    pub lost_limit: u32,
    pub max_height: u32,
    /// 画布字节上限（RGBA）。极宽的选区靠 `max_height` 拦不住内存增长，
    /// 因此再按字节封顶；测试可以注入很小的值，不必真的分配大图。
    pub max_bytes: u64,
    pub max_frames: u32,
    /// 手动滚动会话的帧数上限。
    ///
    /// 手动模式按 40ms 活跃节奏采样，若沿用 600 帧会在约 24 秒就结束。2400 帧
    /// 覆盖 90 秒活跃采样 + 停顿时较慢的轮询；帧数上限只防失控，不代表内容/
    /// 内存限制（内存由 max_height/max_bytes 控制）。
    pub manual_max_frames: u32,
    pub max_duration: Duration,
    pub no_progress_timeout: Duration,
    /// 候选带向下的验证窗口高度；越大越能排除固定表头，但更容易碰到固定页脚。
    pub validation_height: u32,
    /// 自动滚动：滚轮后至少等待多久再抓第一帧（等应用开始滚动）。
    pub scroll_min_wait: Duration,
    /// 自动滚动：等待画面稳定时的抓帧间隔。
    pub scroll_poll: Duration,
    /// 自动滚动：等待画面稳定的上限；到点即使还在动也抓最后一帧。
    pub scroll_settle_max: Duration,
    /// 匹配时忽略右侧多少像素；浏览器滚动条会随滚动移动，不属于页面内容。
    pub match_right_margin: u32,
    /// 首屏还没有任何内容时，允许连续多少帧「画面无变化」继续滚动。
    ///
    /// 纯色页面（整块白底、大片留白）在像素上和「已经到底」完全一样，无法区分；
    /// 这里选择继续往下探，直到探到内容或触达上限。已经追加过内容的会话不走这条路。
    pub silent_step_limit: u32,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            band_height: 24,
            horizontal_stride: 4,
            min_overlap: 24,
            match_tolerance: 6.0,
            ambiguity_margin: 8.0,
            ambiguity_ratio: 1.15,
            min_band_variance: 2.0,
            unchanged_tolerance: 1.0,
            lost_limit: 3,
            max_height: 20_000,
            max_bytes: MAX_CANVAS_BYTES,
            max_frames: 600,
            manual_max_frames: 2400,
            max_duration: Duration::from_secs(90),
            no_progress_timeout: Duration::from_secs(20),
            validation_height: 320,
            scroll_min_wait: Duration::from_millis(60),
            scroll_poll: Duration::from_millis(40),
            scroll_settle_max: Duration::from_millis(900),
            match_right_margin: 24,
            silent_step_limit: 24,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    User,
    NoProgress,
    Lost,
    Stable,
    MaxHeight,
    MaxFrames,
    Timeout,
    SizeChanged,
    CaptureFailed,
    /// 画布追加时系统无法分配足够内存。
    AllocationFailed,
    /// 自动滚轮注入失败：光标无法移动或系统拒绝输入。
    InputFailed,
    /// 手动模式下用户向上回滚：由 UI 层的滚轮观察判定后报告。
    ScrolledBack,
}

impl StopReason {
    /// 面向界面的简短中文原因。
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "手动结束",
            Self::NoProgress => "未检测到滚动",
            Self::Lost => "无法继续拼接",
            Self::Stable => "到达内容底部",
            Self::MaxHeight => "达到最大高度",
            Self::MaxFrames => "达到最大帧数",
            Self::Timeout => "达到最长时长",
            Self::SizeChanged => "画面尺寸变化",
            Self::CaptureFailed => "抓屏失败",
            Self::AllocationFailed => "内存不足，已停止",
            Self::InputFailed => "无法模拟滚动",
            Self::ScrolledBack => "向上回滚，已结束",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct MatchInfo {
    pub base: i64,
    pub score: f32,
}

#[derive(Clone, Copy, Debug)]
struct BandSpec {
    top: u32,
    height: u32,
    /// `candidate_bands` 已经算出的方差（仅 robust 带）；评分时直接复用，
    /// 避免同一条带每帧被重复采样两遍。
    variance: Option<f32>,
}

/// `find_match` 的结果类型。
///
/// 区分“完全对不上”和“多个位置同样可信”很重要：前者在画面几乎没变时
/// 更可能是动画元素在变（可以按「无新增」处理），后者是重复/周期内容，
/// 继续猜测就会把错误的内容拼进长图，必须计入 `lost_streak`。
#[derive(Clone, Copy, Debug)]
enum MatchOutcome {
    Matched(MatchInfo),
    /// 所有候选带都找不到容差内的对齐。
    NoAlignment,
    /// 多个位置同样可信，无法安全追加。
    Ambiguous,
}

#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub frames: u32,
    pub height: u32,
    /// 本帧实际追加的行数；0 表示无变化、已包含或无法匹配。
    pub added: u32,
    pub stop: Option<StopReason>,
    /// 本帧选中的对齐信息，供 worker 输出调试日志；无匹配时为 `None`。
    pub matched: Option<MatchInfo>,
    /// 本帧与上一帧逐像素相同：可能是纯色区域继续滚动，也可能已经到底。
    ///
    /// 这两种情况在像素上不可区分，worker 不能把它当成「到底」直接收尾。
    pub silent: bool,
    /// 连续「画面无变化」的帧数（本次连续段）。
    pub silent_steps: u32,
    /// 本帧有候选对齐位置因为「有效重叠不足」被拒绝。
    ///
    /// 手动模式下这是唯一还能救回来的失败：用户一次滚得太多，画面没有足够
    /// 重叠可供验证。UI 据此提示「小步滚动」，而不是继续静默失败。
    pub overlap_rejected: bool,
    /// 本帧画面确实变了，但没有任何候选能对齐（滚动太快/内容跳变）。
    ///
    /// 与 `silent` 互斥：`silent` 是「没变」，这里强调「变了但接不上」。
    pub unaligned: bool,
}

pub struct Stitched {
    /// 与预览共享所有权，调试转储线程无需克隆数百 MB 的像素缓冲。
    pub image: Arc<RgbaImage>,
    pub frames: u32,
    pub appended_rows: u32,
    pub stop: StopReason,
}

pub struct Session {
    config: Config,
    width: u32,
    frame_h: u32,
    /// 实际参与匹配的宽度：去掉右侧滚动条区域，避免移动的滚动条干扰对齐。
    sample_width: u32,
    /// 只追加的 RGBA 行缓冲（宽度 × 画布高度）。
    canvas: Vec<u8>,
    canvas_h: u32,
    /// 上一帧只用于「无变化」判断；匹配始终对画布尾部进行。
    last_frame: RgbaImage,
    /// 画布末尾是否可能还带着上一帧的固定底栏。
    ///
    /// 首帧、以及没能检测到底栏的帧都会把帧底原样追加，画布尾部因此可能
    /// 含有 UI 条带；下次确认底栏后要先从画布尾部删掉，否则长图会夹着它。
    canvas_ends_with_footer: bool,
    frames: u32,
    appended_rows: u32,
    started_at: Duration,
    lost_streak: u32,
    /// 连续「画面无变化」的帧数；纯色区域或已到底，像素上不可区分。
    silent_streak: u32,
    /// 连续「没有发生纵向滚动」的帧数，纯色锚点的证据。
    ///
    /// 不能复用 `silent_streak`：它的语义是「逐像素相同」，`Progress.silent`
    /// 与 worker 的收尾逻辑都依赖它；而纯色段里夹着轮播、脉冲徽标等局部动画时，
    /// 整帧并不相同，页面却同样没有滚动。锚点需要的是后者——只要页面没动，
    /// 纯色段就可能还在。因此单独计数：整帧不变与「只是动画在变」都计入，
    /// 真正追加（含锚点）或完全对不上时清零。
    still_streak: u32,
    /// 上一次成功追加时的对齐位置（帧顶部在画布上的行号）。
    last_base: Option<i64>,
    /// 最近一次测到的单帧位移；用于预测下一帧的位置。
    last_step: Option<i64>,
    /// 自动滚动模式：每次注入了向下的滚轮，位置只会前进。
    ///
    /// 用来在重复内容里排除「和旧位置完全相同的块」（那种匹配分数是 0，但方向
    /// 是往回走）。手动模式可能被用户往回滚，因此不开这个约束。
    auto_scroll: bool,
    /// 手动滚动模式：是否结束由用户按 F3 决定。
    ///
    /// 自动模式的「静默/无进展」预算不能用在手动模式上：用户可能在阅读、
    /// 在等页面加载，或暂时把鼠标移开；这些都不是失败，静默收尾会把长图截断。
    manual_scroll: bool,
    /// 本帧是否有候选位置因重叠不足被拒绝；每次 `feed` 开头重置。
    overlap_rejected: bool,
    /// 本帧是否画面变了但完全无法对齐；每次 `feed` 开头重置。
    unaligned: bool,
    /// 最近一次整段画布回退搜索的时间；用于限频。
    last_back_search_at: Option<Duration>,
    /// 连续「新帧仍与画布尾部重叠、但位置明显更靠上」的帧数。
    ///
    /// 只有手动模式下使用：达到 `BACK_SCROLL_CONFIRM_STEPS` 才结束，
    /// 避免单帧错配把一次正常向下滚动误判成回滚。
    back_streak: u32,
    stop: Option<StopReason>,
    /// 仅测试用：下一次追加时强制模拟内存分配失败。
    ///
    /// 真实的 `try_reserve` 失败依赖机器剩余内存，无法在单测里稳定复现；
    /// 用它验证普通对齐与纯色锚点两条路径对 OOM 的错误映射一致。
    #[cfg(test)]
    force_allocation_failure: bool,
}

impl Session {
    /// 用第一帧初始化。空帧或首帧已超过最大高度时返回 `None`。
    pub fn new(first: RgbaImage, now: Duration, config: Config) -> Option<Self> {
        let (width, height) = first.dimensions();
        if width == 0 || height == 0 || height > config.max_height {
            return None;
        }
        // 初始化同时保留画布首帧和 last_frame 两份像素，预算必须按两份检查；
        // 后续画布增长时也要给 last_frame 留出一份，不能用满 max_bytes。
        // 用 u64 计算，避免极宽帧在 32 位平台上溢出。
        let row_bytes = width as u64 * 4;
        let frame_bytes = row_bytes.saturating_mul(height as u64);
        if frame_bytes.saturating_mul(2) > config.max_bytes {
            return None;
        }
        let config = normalize(config, height);
        let right_margin = config.match_right_margin.min(width / 8);
        let sample_width = width.saturating_sub(right_margin).max(1);
        let mut canvas = Vec::new();
        let frame_len = usize::try_from(frame_bytes).ok()?;
        if canvas.try_reserve_exact(frame_len).is_err() {
            return None;
        }
        canvas.extend_from_slice(first.as_raw());
        Some(Self {
            canvas,
            canvas_h: height,
            width,
            frame_h: height,
            sample_width,
            last_frame: first,
            canvas_ends_with_footer: true,
            frames: 1,
            appended_rows: 0,
            started_at: now,
            lost_streak: 0,
            silent_streak: 0,
            still_streak: 0,
            last_base: Some(0),
            last_step: None,
            auto_scroll: false,
            manual_scroll: false,
            overlap_rejected: false,
            unaligned: false,
            last_back_search_at: None,
            back_streak: 0,
            stop: None,
            #[cfg(test)]
            force_allocation_failure: false,
            config,
        })
    }

    /// 追加一帧。`now` 是相对会话开始的单调时间。
    pub fn feed(&mut self, frame: RgbaImage, now: Duration) -> Progress {
        // 这两个提示只描述「本帧」；上一帧的失败不能泄漏到这一帧。
        self.overlap_rejected = false;
        self.unaligned = false;
        if let Some(stop) = self.stop {
            return self.progress(0, Some(stop), None);
        }
        if now.saturating_sub(self.started_at) >= self.config.max_duration {
            return self.stop_now(StopReason::Timeout, 0);
        }
        if frame.dimensions() != (self.width, self.frame_h) {
            return self.stop_now(StopReason::SizeChanged, 0);
        }

        self.frames = self.frames.saturating_add(1);

        let unchanged_difference =
            frame_difference(&self.last_frame, &frame, self.config.horizontal_stride);
        // 同一帧对的「几乎相同」结果后面还要用（动画但静止的判据）。stride 一致时
        // 直接复用，别为同一个问题把全帧再扫一遍（L2）。
        let nearly_equal = self.config.horizontal_stride == ALMOST_EQUAL_STRIDE
            && unchanged_difference <= ALMOST_EQUAL_MAX_DIFFERENCE;
        if unchanged_difference <= self.config.unchanged_tolerance {
            if crate::config::debug_enabled() {
                eprintln!(
                    "scroll: unchanged frame={} diff={unchanged_difference:.3} threshold={:.3}",
                    self.frames, self.config.unchanged_tolerance
                );
            }
            self.lost_streak = 0;
            self.silent_streak = self.silent_streak.saturating_add(1);
            // 整帧不变同时也说明页面没有纵向滚动，计入纯色锚点的证据。
            self.still_streak = self.still_streak.saturating_add(1);
            self.back_streak = 0;
            // 首屏还没追加过任何内容时，「整帧不变」既可能是纯色区域继续滚动，
            // 也可能已经到底：像素上完全一样。这里选择继续往下探（多给几轮机会
            // 滚到真正的内容），探到上限才按 NoProgress 收尾。
            // 已经追加过内容的会话不走这条路——那种情况下的「不变」更可能是到底，
            // 由 worker 的连续无新增逻辑收尾。
            // 手动模式由用户按 F3 结束：纯色区域没有信息，但用户看得见自己
            // 滚到了哪，不能因为「连续 24 帧没变化」就把会话收掉。
            let stop = (self.appended_rows == 0
                && !self.manual_scroll
                && self.silent_streak >= self.config.silent_step_limit)
                .then_some(StopReason::NoProgress);
            self.last_frame = frame;
            return self.finish_feed(now, 0, stop, None);
        }

        // 固定底栏要在匹配前识别：匹配时把帧底条带和画布尾部残留的条带都
        // 排除，否则底栏像素会污染重叠加评分，真实的滚动位置反而可能被拒。
        let fixed_bottom = self.fixed_bottom_rows(&frame);
        // 参与匹配的帧内容高度；底栏是覆盖层，不属于页面内容。
        let content_bottom = self.frame_h - fixed_bottom.unwrap_or(0);
        // 上一帧可能把底栏留在了画布尾部；匹配只使用其上方的内容行。
        let canvas_h = if self.canvas_ends_with_footer {
            self.canvas_h.saturating_sub(fixed_bottom.unwrap_or(0))
        } else {
            self.canvas_h
        };

        let (matched, overlap_rejected) = self.find_match(&frame, content_bottom, canvas_h);
        // 只有「最终没找到对齐」时提示小步滚动；若别处已经匹配成功，
        // 个别候选被拒不代表这次滚动失败，不能误导用户。
        self.overlap_rejected = overlap_rejected
            && matches!(matched, MatchOutcome::NoAlignment | MatchOutcome::Ambiguous);
        match matched {
            MatchOutcome::Matched(candidate)
                if candidate.base < 0
                    || candidate.base + content_bottom as i64 <= canvas_h as i64 =>
            {
                // 用户回滚到已经拍过的内容，或整帧已包含在画布中：
                // 不重复追加，但也不算匹配失败。「逐像素不变」的连续段到此为止
                // （页面可能被往回滚了），`silent_streak` 清零；页面是否真的
                // 没有纵向滚动由下面的 `still_streak` 判断。
                //
                // 位置明显上移 = 手动模式的结束手势。一次退得很远（超过 1/4 屏）
                // 证据已经足够，立即结束；只退一点则要求连续两帧，避免单帧错配。
                let last = self.last_base.unwrap_or(0);
                let shift = last - candidate.base;
                let big = (self.frame_h as i64 / 4).max(BACK_SCROLL_MIN_MARGIN);
                let scrolled_back = self.manual_scroll && shift >= BACK_SCROLL_MIN_MARGIN;
                self.back_streak = if scrolled_back && shift >= big {
                    BACK_SCROLL_CONFIRM_STEPS
                } else if scrolled_back {
                    self.back_streak.saturating_add(1)
                } else {
                    0
                };
                self.silent_streak = 0;
                self.lost_streak = 0;
                // 整帧已包含 + 画面基本静止 = 页面没有滚动，纯色锚点的证据继续攒；
                // 回滚手势说明页面确实动了，证据清零（同一次回滚也不能顺带补锚点）。
                self.still_streak = if frames_mostly_static(&self.last_frame, &frame, nearly_equal)
                    && !scrolled_back
                {
                    self.still_streak.saturating_add(1)
                } else {
                    0
                };
                self.last_frame = frame;
                let stop = (self.back_streak >= BACK_SCROLL_CONFIRM_STEPS)
                    .then_some(StopReason::ScrolledBack);
                self.finish_feed(now, 0, stop, Some(candidate))
            }
            MatchOutcome::Matched(candidate) => {
                // 先记住本次对齐位置：即使这一帧没有新增内容（整帧已包含），
                // 位置本身仍是后续预测的依据。
                self.remember_step(candidate.base);
                // 剔除后至少要留下 1 行新增内容；极端小重叠时宁可不处理。
                let trim = fixed_bottom.filter(|_rows| {
                    let start = canvas_h as i64 - candidate.base;
                    start >= 0 && content_bottom as i64 > start
                });
                if let Some(rows) = trim {
                    // 首帧（或上一帧漏检）的画布尾部还带着底栏，先删掉；
                    // 被删的行正好在当前帧里，随后会重新追加为最新内容。
                    if self.canvas_ends_with_footer {
                        self.truncate_canvas_rows(rows);
                    }
                }
                let start = (self.canvas_h as i64 - candidate.base) as u32;
                // 有底栏时只追加到底栏上边界，底栏本身不进入长图。
                let append_end = self.frame_h - trim.unwrap_or(0);
                // 高度/字节预算、分配与计数更新统一由 `append_canvas` 处理；
                // 分配失败必须保留现有画布并受控结束，不能当成「本帧无新增」。
                let (added, stop) = match self.append_canvas(frame.as_raw(), start, append_end) {
                    Ok(appended) => appended,
                    Err(reason) => {
                        self.last_frame = frame;
                        return self.stop_now(reason, 0);
                    }
                };
                // 只有把整帧追加到底、且没有剔除底栏时，画布尾部才可能带底栏。
                self.canvas_ends_with_footer = trim.is_none() && start + added == append_end;
                self.lost_streak = 0;
                self.back_streak = 0;
                // 真的追加了内容，说明页面滚动了；纯色锚点的证据要重新积累。
                self.still_streak = 0;
                self.last_frame = frame;
                self.finish_feed(now, added, stop, Some(candidate))
            }
            MatchOutcome::NoAlignment
                if frames_mostly_static(&self.last_frame, &frame, nearly_equal) =>
            {
                // 动画元素只改变有限的行，却可能压在每一条候选带上，让所有候选
                // 都对不上（`NoAlignment`）。这时页面并没有滚动；按“无新增”处
                // 理，让 worker 的连续无新增逻辑判 `Stable`，而不是三轮后 `Lost`。
                // 只对 `NoAlignment` 生效：`Ambiguous` 是重复/周期内容，继续猜会
                // 把错误的内容拼进长图。
                if crate::config::debug_enabled() {
                    eprintln!(
                        "scroll: animated-but-static frame={} diff={unchanged_difference:.3}",
                        self.frames
                    );
                }
                self.lost_streak = 0;
                // 「逐像素不变」的连续段到此为止：动画帧不是静默帧，`Progress.silent`
                // 依赖的计数必须清零。
                self.silent_streak = 0;
                // 但页面并没有纵向滚动，纯色段可能还在继续（轮播/脉冲只改了有限
                // 的行）。锚点证据继续累积，否则正文出现时永远攒不够两帧。
                self.still_streak = self.still_streak.saturating_add(1);
                self.back_streak = 0;
                self.last_frame = frame;
                self.finish_feed(now, 0, None, None)
            }
            MatchOutcome::NoAlignment | MatchOutcome::Ambiguous => {
                // 纯色段之后内容重新出现：画布尾部与帧顶部都是纯色，没有任何
                // 可对齐的纹理。这时把纯色空隙折叠掉，直接把内容接在画布末尾。
                if let Some(progress) = self.append_after_a_solid_gap(&frame, now) {
                    // 帧的所有权在这里交给 `last_frame`（helper 内不再 clone）。
                    self.last_frame = frame;
                    return progress;
                }
                // 尾部完全找不到对齐时，触摸板可能一次就滑回更早的内容
                // （回退幅度超过画布尾部，尾部没有重叠）。整段画布搜索
                // 有成本，按时间限频；最多晚 `BACK_SEARCH_INTERVAL` 结束。
                let back_due = self
                    .last_back_search_at
                    .is_none_or(|at| now.saturating_sub(at) >= BACK_SEARCH_INTERVAL);
                if self.manual_scroll && back_due {
                    self.last_back_search_at = Some(now);
                    if let Some(base) = self.find_back_match(&frame, content_bottom) {
                        if crate::config::debug_enabled() {
                            eprintln!(
                                "scroll: back-match frame={} base={base} last={:?}",
                                self.frames, self.last_base
                            );
                        }
                        self.silent_streak = 0;
                        self.lost_streak = 0;
                        self.back_streak = 0;
                        // 整段画布回滚搜索命中：页面确实动了，锚点证据作废。
                        self.still_streak = 0;
                        self.last_frame = frame;
                        return self.finish_feed(now, 0, Some(StopReason::ScrolledBack), None);
                    }
                }
                // 画面变了却完全对不上：最可能是滚得太快，两帧没有共同内容。
                // 手动模式把它回传成 HUD 提示，而不是继续静默失败。
                self.unaligned = true;
                self.silent_streak = 0;
                self.back_streak = 0;
                // 画面对不上、也接不上纯色段：不能把这一帧当成「页面没动」，
                // 锚点证据从这里重新积累。
                self.still_streak = 0;
                self.lost_streak = self.lost_streak.saturating_add(1);
                if crate::config::debug_enabled() {
                    eprintln!(
                        "scroll: no-match frame={} diff={unchanged_difference:.3} lost_streak={}/{}",
                        self.frames, self.lost_streak, self.config.lost_limit
                    );
                }
                self.last_frame = frame;
                // 手动模式不因「连续对不上」自动结束：用户可能一次滚太多，
                // 往回滚或小步再试都能继续；是否放弃由用户按 F3 决定。
                let stop = (self.lost_streak >= self.config.lost_limit && !self.manual_scroll)
                    .then_some(StopReason::Lost);
                self.finish_feed(now, 0, stop, None)
            }
        }
    }

    /// 最近一次成功喂入的帧；worker 用它判断画面是否真的开始滚动。
    pub fn last_frame(&self) -> &RgbaImage {
        &self.last_frame
    }

    /// 标记这是自动滚动会话（位置只会前进）。
    pub fn set_auto_scroll(&mut self, auto: bool) {
        self.auto_scroll = auto;
    }

    /// 标记这是手动滚动会话：结束只由用户决定，不套用自动模式的静默预算。
    pub fn set_manual_scroll(&mut self, manual: bool) {
        self.manual_scroll = manual;
    }

    /// 纯色段之后内容重新出现时，把内容直接接在画布末尾。
    ///
    /// 画布尾部与帧顶部都是同一种纯色，重叠区没有任何纹理，匹配必然失败；但这时
    /// 内容确实出现了。把纯色空隙「折叠」掉：跳过帧顶部那几行纯色，从第一行有内容
    /// 的行开始追加。空隙的真实高度在像素上不可知（纯色行滚过多少行完全看不出来），
    /// 需要滚动位置来源（UIA/滚动条）才能还原；折叠后长图只少了这段纯色的高度，
    /// 内容本身完整保留。
    fn append_after_a_solid_gap(&mut self, frame: &RgbaImage, now: Duration) -> Option<Progress> {
        // 至少要连续两帧「页面没有纵向滚动」，才说明前面确实滚过一段纯色。
        // 用 `still_streak` 而不是 `silent_streak`：纯白留白里夹一帧轮播/脉冲
        // 动画时整帧并不相同，但页面同样没动，锚点证据不能被清掉。
        if self.still_streak < 2 {
            return None;
        }
        let stride = self.config.horizontal_stride.max(1);
        let (top_rows, top_color) = uniform_top_rows(frame, self.sample_width, stride);
        let top_color = top_color?;
        if top_rows == 0 || top_rows >= self.frame_h {
            return None;
        }
        let canvas_bottom = self.canvas_bottom_color()?;
        if canvas_bottom[..3] != top_color[..3] {
            return None;
        }
        let append_end = self.frame_h - self.fixed_bottom_rows(frame).unwrap_or(0);
        if append_end <= top_rows {
            return None;
        }
        // 帧顶纯色 + 画布底部同色只说明「可能跨过了一段纯色」，并不能证明下面
        // 的内容是新的：静止页面上的大范围动画/弹窗同样满足这两个条件。先确认
        // 帧里的正文不在画布尾部，避免把已追加过的内容再拼一遍。
        if self.content_already_in_canvas(frame, top_rows) {
            if crate::config::debug_enabled() {
                eprintln!(
                    "scroll: anchor rejected reason=content-already-stitched skipped_rows={} canvas_height={}",
                    top_rows, self.canvas_h
                );
            }
            return None;
        }
        // 追加前先记住画布高度：帧顶落在画布上的行号要用它换算。
        let canvas_before = self.canvas_h;
        // 预算与分配和普通对齐路径共用同一份实现：锚点不能自己处理失败，
        // 尤其要把 OOM 映射成 `AllocationFailed`，而不是交给调用方按「未对齐」处理。
        let (added, stop) = match self.append_canvas(frame.as_raw(), top_rows, append_end) {
            Ok(appended) => appended,
            Err(reason) => return Some(self.stop_now(reason, 0)),
        };
        // 预算耗尽、一行也接不上时保持原行为：让调用方走「未对齐」提示。
        if added == 0 {
            return None;
        }
        self.canvas_ends_with_footer = false;
        self.silent_streak = 0;
        self.lost_streak = 0;
        self.back_streak = 0;
        self.still_streak = 0;
        // 帧的 `top_rows` 落在追加前的画布末尾，因此帧顶在画布上的行号是
        // 「追加前高度 - top_rows」，不是新的画布尾部。跨纯色段的位移不能记成
        // 普通步长（否则运动先验窗口会被放大到一整段纯色），步长保持不变，
        // 由下一次正常匹配重新测量；但位置必须前移，否则像素回退判定和整段
        // 画布回滚搜索仍以纯色段之前的旧位置为基准。
        self.last_base = Some(canvas_before as i64 - top_rows as i64);
        // 帧交回调用方写入 `last_frame`：这里不能 clone（4K 一帧约 33MB，L3）。
        if crate::config::debug_enabled() {
            eprintln!(
                "scroll: anchor content after solid gap skipped_rows={} added={} canvas_height={}",
                top_rows, added, self.canvas_h
            );
        }
        Some(self.finish_feed(now, added, stop, None))
    }

    /// 把帧的 `[start_row, append_end_row)` 行追加到画布，统一高度/字节预算与错误映射。
    ///
    /// 普通对齐与纯色锚点两条追加路径必须给出同一结论：这里的预算计算、
    /// `try_reserve` 与计数更新只保留一份。返回实际追加的行数和本帧因预算触发的
    /// 停止原因；`Err` 表示这一帧无法追加（分配失败或坐标溢出），调用方必须让会话
    /// 受控结束——尤其不能把内存不足当成「未对齐」继续累计 `lost_streak`。
    fn append_canvas(
        &mut self,
        rows: &[u8],
        start_row: u32,
        append_end_row: u32,
    ) -> Result<(u32, Option<StopReason>), StopReason> {
        let mut added = append_end_row.saturating_sub(start_row);
        let mut stop = None;
        let room = self.config.max_height.saturating_sub(self.canvas_h);
        if added > room {
            added = room;
            stop = Some(StopReason::MaxHeight);
        }
        // 行数没到上限也可能超内存预算：极宽的选区一屏就有上千万像素。
        // last_frame 始终占一份帧缓冲，画布只能使用扣除它之后的额度。
        let row_bytes = self.width as u64 * 4;
        let frame_bytes = row_bytes.saturating_mul(self.frame_h as u64);
        let canvas_budget = self.config.max_bytes.saturating_sub(frame_bytes);
        let allowed_rows = canvas_budget
            .checked_div(row_bytes.max(1))
            .unwrap_or(0)
            .saturating_sub(self.canvas_h as u64)
            .min(u32::MAX as u64) as u32;
        if added > allowed_rows {
            added = allowed_rows;
            stop = Some(StopReason::MaxHeight);
        }
        if added == 0 {
            // 高度或字节预算已经耗尽：一行也不追加，按 `MaxHeight` 收尾。
            return Ok((0, Some(StopReason::MaxHeight)));
        }
        // 坐标换算统一走 u64/usize，避免 32 位平台上的乘法溢出或截断。
        let (Ok(start_byte), Ok(take)) = (
            usize::try_from(start_row as u64 * row_bytes),
            usize::try_from(added as u64 * row_bytes),
        ) else {
            return Err(StopReason::MaxHeight);
        };
        // Vec::extend_from_slice 分配失败会直接 abort；预算只限制逻辑大小，
        // 系统实际内存不足时必须保留现有画布并受控结束。
        #[cfg(test)]
        if self.force_allocation_failure {
            return Err(StopReason::AllocationFailed);
        }
        if self.canvas.try_reserve(take).is_err() {
            return Err(StopReason::AllocationFailed);
        }
        self.canvas
            .extend_from_slice(&rows[start_byte..start_byte + take]);
        self.canvas_h += added;
        self.appended_rows += added;
        Ok((added, stop))
    }

    /// 折叠纯色段之前，确认帧里的正文还没有出现在画布尾部。
    ///
    /// 静止页面上出现大范围动画/弹窗时，整帧匹配会失败，但页面并没有滚动；
    /// 如果帧顶恰好是纯色（和画布底部同色），锚点会误以为「纯色段之后正文出现
    /// 了」，把画布已有的内容再追加一遍。这里从折叠位置往下取第一段有纹理的带，
    /// 在画布尾部做一次存在性检查：只要某个偏移能在容差内对上，就说明内容
    /// 已经在长图里。
    ///
    /// 只看画布尾部一屏：锚点追加紧挨着画布末尾，重复内容也只可能来自最近追加
    /// 过的区域；全画布搜索会让周期性页面更容易误判。命中时宁可不追加（调用方
    /// 会按「未对齐」提示，用户可以回退），也不要把长图拼脏。
    fn content_already_in_canvas(&self, frame: &RgbaImage, from_row: u32) -> bool {
        // 折叠位置以下不足一条带时没有可比较的内容，按「未包含」处理。
        let band_h = self
            .config
            .band_height
            .min(self.frame_h.saturating_sub(from_row));
        if band_h == 0 {
            return false;
        }
        let max_top = self.frame_h - band_h;
        let tail_len = self.frame_h.min(self.canvas_h);
        let tail_start = (self.canvas_h - tail_len) as i64;
        let mut top = from_row;
        while top <= max_top {
            if band_is_informative(
                frame,
                top,
                band_h,
                self.config.horizontal_stride,
                self.config.min_band_variance,
                self.sample_width,
            ) {
                let Some(scores) = self.band_scores(frame, top, band_h, tail_start, tail_len, None)
                else {
                    return false;
                };
                return scores
                    .iter()
                    .any(|(_, score)| *score <= self.config.match_tolerance);
            }
            // 纯色带没有信息，按半条带高前进：整条带跳过可能漏掉紧跟其后的内容开头。
            top = top.saturating_add((band_h / 2).max(1));
        }
        false
    }

    /// 记住本次对齐位置，并用相邻两次的差更新「单帧步长」。
    fn remember_step(&mut self, base: i64) {
        if let Some(previous) = self.last_base {
            let step = base - previous;
            // 只接受合理的滚动步长：正向且小于一屏，否则多半是错配或回滚。
            if step > 0 && step < self.frame_h as i64 {
                self.last_step = Some(step);
            }
        }
        self.last_base = Some(base);
    }

    /// 下一次成功对齐的预测位置：上一帧位置 + 上次步长。
    fn predicted_base(&self) -> Option<(i64, i64)> {
        let base = self.last_base?;
        let step = self.last_step?;
        Some((base + step, step))
    }

    /// 画布最后一行的颜色（要求整行同色）。
    fn canvas_bottom_color(&self) -> Option<[u8; 4]> {
        let row = self.canvas_h.checked_sub(1)? as usize;
        let row_bytes = self.width as usize * 4;
        let start = row.checked_mul(row_bytes)?;
        let bytes = self.canvas.get(start..start + row_bytes)?;
        let first = [bytes[0], bytes[1], bytes[2], bytes[3]];
        let stride = self.config.horizontal_stride.max(1) as usize;
        let mut x = 0usize;
        while x < self.sample_width as usize {
            let offset = x * 4;
            if bytes[offset] != first[0]
                || bytes[offset + 1] != first[1]
                || bytes[offset + 2] != first[2]
            {
                return None;
            }
            x += stride;
        }
        Some(first)
    }

    /// 结束会话。内部已经判定的停止原因优先于调用方传入的原因。
    pub fn finish(mut self, reason: StopReason) -> Stitched {
        let stop = self.stop.unwrap_or(reason);
        let row_bytes = (self.width as usize).saturating_mul(4);
        // 正常路径要求 `canvas.len() == canvas_h * row_bytes`；追加、底栏裁剪与
        // 纯色锚点三处手工同步任何一处出错，都不该让采样线程 panic（那会丢掉
        // 已拼好的整张长图）。这里按整行截断到缓冲区真实能表示的行数（M12）。
        let rows = self
            .canvas
            .len()
            .checked_div(row_bytes)
            .unwrap_or(0)
            .min(self.canvas_h as usize);
        if rows == 0 {
            crate::debug_log!(
                "scroll: 画布不可用 width={} canvas_h={} bytes={}，以 1x1 占位收尾",
                self.width,
                self.canvas_h,
                self.canvas.len()
            );
            return Stitched {
                image: Arc::new(RgbaImage::new(1, 1)),
                frames: self.frames,
                appended_rows: self.appended_rows,
                stop,
            };
        }
        let expected = row_bytes.saturating_mul(self.canvas_h as usize);
        if self.canvas.len() != expected {
            crate::debug_log!(
                "scroll: 画布尺寸不自洽 width={} canvas_h={} bytes={}，按 {} 行收尾",
                self.width,
                self.canvas_h,
                self.canvas.len(),
                rows
            );
        }
        self.canvas.truncate(rows * row_bytes);
        self.canvas_h = rows as u32;
        let image = Arc::new(
            RgbaImage::from_raw(self.width, self.canvas_h, self.canvas)
                .unwrap_or_else(|| RgbaImage::new(1, 1)),
        );
        Stitched {
            image,
            frames: self.frames,
            appended_rows: self.appended_rows,
            stop,
        }
    }

    fn progress(
        &self,
        added: u32,
        stop: Option<StopReason>,
        matched: Option<MatchInfo>,
    ) -> Progress {
        Progress {
            frames: self.frames,
            height: self.canvas_h,
            added,
            stop,
            matched,
            silent: added == 0 && self.silent_streak > 0,
            silent_steps: self.silent_streak,
            overlap_rejected: self.overlap_rejected,
            unaligned: self.unaligned,
        }
    }

    fn stop_now(&mut self, reason: StopReason, added: u32) -> Progress {
        self.stop = Some(reason);
        self.progress(added, Some(reason), None)
    }

    /// 本会话实际生效的帧数上限：手动模式按更长的时长预算取样。
    fn frame_limit(&self) -> u32 {
        if self.manual_scroll {
            self.config.manual_max_frames
        } else {
            self.config.max_frames
        }
    }

    fn finish_feed(
        &mut self,
        now: Duration,
        added: u32,
        stop: Option<StopReason>,
        matched: Option<MatchInfo>,
    ) -> Progress {
        let mut stop = stop.or(self.stop);
        if stop.is_none()
            && self.appended_rows == 0
            && !self.manual_scroll
            && now.saturating_sub(self.started_at) >= self.config.no_progress_timeout
        {
            // 还没有任何有效滚动：不要让用户卡在一个看不见的会话里。
            stop = Some(StopReason::NoProgress);
        }
        if stop.is_none() && self.frames >= self.frame_limit() {
            stop = Some(StopReason::MaxFrames);
        }
        if let Some(reason) = stop {
            self.stop = Some(reason);
        }
        self.progress(added, stop, matched)
    }

    /// 检测帧底部的固定条带（页脚 / 输入框），返回可剔除的行数。
    ///
    /// 判据必须同时满足，任何一条不满足都返回 `None`、保持原行为：
    /// 1. 连续两帧底部 `n` 行逐像素相同（比较时跳过右侧滚动条区域）；
    /// 2. 条带内部有纹理：空白页脚与文本行距留白是纯色，剔除会吃掉真实行；
    /// 3. 与条带上方的行有可见差异，说明它是覆盖层而不是页面内容的延续。
    ///
    /// 只接受 `FIXED_BOTTOM_MIN_ROWS..=FIXED_BOTTOM_MAX_ROWS` 的窄条带；
    /// 更大的区域可能盖住正文，不做猜测。
    fn fixed_bottom_rows(&self, frame: &RgbaImage) -> Option<u32> {
        if frame.dimensions() != (self.width, self.frame_h) {
            return None;
        }
        let max_rows = FIXED_BOTTOM_MAX_ROWS.min(self.frame_h.saturating_sub(1));
        if max_rows < FIXED_BOTTOM_MIN_ROWS {
            return None;
        }

        // 先量出两帧共同的“底部连续相同行”，再从中挑最长的合格条带：
        // 逐行比较只做一遍，候选判定不会退化成 O(上限²)。
        let mut identical = 0u32;
        while identical < max_rows {
            let row = self.frame_h - 1 - identical;
            if !row_identical(&self.last_frame, frame, row, self.sample_width) {
                break;
            }
            identical += 1;
        }
        if identical < FIXED_BOTTOM_MIN_ROWS {
            return None;
        }

        for rows in (FIXED_BOTTOM_MIN_ROWS..=identical).rev() {
            let top = self.frame_h - rows;
            let variance = band_variance(
                frame,
                top,
                rows,
                self.config.horizontal_stride,
                self.sample_width,
            );
            if variance < FIXED_BOTTOM_MIN_VARIANCE {
                continue;
            }
            // 空白页脚可能“上方还是空白”：没有可见上边界就不当底栏。
            if !row_differs(frame, top - 1, top, self.sample_width) {
                continue;
            }
            if crate::config::debug_enabled() {
                eprintln!(
                    "scroll: fixed-bottom frame={} rows={rows} variance={variance:.2}",
                    self.frames
                );
            }
            return Some(rows);
        }
        None
    }

    /// 从画布尾部删除固定底栏行。
    ///
    /// 只在确认这些行是两帧共同的固定条带时调用；删掉的是画面末尾的覆盖层，
    /// 不是页面内容。随后追加的新帧会从真实内容处接上，因此不会产生错行。
    fn truncate_canvas_rows(&mut self, rows: u32) {
        let rows = rows.min(self.canvas_h);
        if rows == 0 {
            return;
        }
        self.canvas_h -= rows;
        let len = self.canvas_h as usize * self.width as usize * 4;
        self.canvas.truncate(len);
        if crate::config::debug_enabled() {
            eprintln!(
                "scroll: drop fixed-bottom rows={rows} canvas_height={}",
                self.canvas_h
            );
        }
    }

    /// 在多条候选带里找最可信的对齐，并用带下方的重叠区验证。
    ///
    /// `content_bottom` 是帧内页面内容的结束行（底栏从该行开始）；`canvas_h`
    /// 是匹配可用的画布内容高度（可能已排除残留底栏）。两者都只在检测到
    /// 固定底栏时小于真实尺寸。
    ///
    /// 返回值的“失败类型”需要保留：`Ambiguous` 与 `NoAlignment` 在调用方
    /// 对应完全不同的处理（见 `MatchOutcome`）。第二个值表示本帧是否有候选
    /// 位置仅因「有效重叠不足」被拒，供手动模式的 HUD 提示「小步滚动」。
    fn find_match(
        &self,
        frame: &RgbaImage,
        content_bottom: u32,
        canvas_h: u32,
    ) -> (MatchOutcome, bool) {
        let mut overlap_rejected = false;
        let tail_len = self.frame_h.min(canvas_h);
        let tail_start = (canvas_h - tail_len) as i64;

        let mut candidates: Vec<MatchInfo> = Vec::new();
        for (band_index, band) in self
            .candidate_bands(frame, content_bottom)
            .into_iter()
            .enumerate()
        {
            let Some(scores) = self.band_scores(
                frame,
                band.top,
                band.height,
                tail_start,
                tail_len,
                band.variance,
            ) else {
                if crate::config::debug_enabled() {
                    eprintln!(
                        "scroll: band frame={} index={band_index} top={} height={} skipped=uninformative-or-short",
                        self.frames, band.top, band.height
                    );
                }
                continue;
            };
            // 每一条带取最优与次优（base 至少相差 3 行）：前者用于正常滚动，
            // 后者用于在重复条纹/表格里发现歧义。debug 日志复用同一对值，
            // 不再把候选集重扫一遍。
            let best = scores.iter().min_by(|a, b| a.1.total_cmp(&b.1)).copied();
            let second = best.and_then(|best| {
                scores
                    .iter()
                    .filter(|(base, _)| (*base - best.0).abs() >= 3)
                    .min_by(|a, b| a.1.total_cmp(&b.1))
                    .copied()
            });
            let picked: Vec<(i64, f32)> = [best, second].into_iter().flatten().collect();
            if crate::config::debug_enabled() {
                // 保留每条候选带的原始最优/次优，才能区分“完全没匹配”和
                // “多个位置都接近”两种完全不同的失败原因。
                eprintln!(
                    "scroll: band frame={} index={band_index} top={} height={} positions={} best={best:?} second={second:?}",
                    self.frames, band.top, band.height, scores.len()
                );
            }
            for (base, _) in picked {
                if candidates.iter().any(|c| c.base == base) {
                    continue;
                }
                if base >= 0 && (canvas_h as i64 - base) < self.config.min_overlap as i64 {
                    // 理论上带已经保证重叠，但保留显式检查，避免未来改带位置时退化。
                    continue;
                }
                // 有效重叠太少时，分数主要由大片空白决定，很容易「看起来很低」
                // 却对齐到错误位置：至少要覆盖一屏的四分之一。
                let required_overlap = self
                    .config
                    .min_overlap
                    .max(self.frame_h / MIN_OVERLAP_FRACTION)
                    .min(self.frame_h.saturating_sub(1));
                if base >= 0 && (canvas_h as i64 - base) < required_overlap as i64 {
                    overlap_rejected = true;
                    if crate::config::debug_enabled() {
                        eprintln!(
                            "scroll: reject frame={} reason=overlap base={} overlap={} required={}",
                            self.frames,
                            base,
                            canvas_h as i64 - base,
                            required_overlap
                        );
                    }
                    continue;
                }
                let Some(validation) =
                    self.validation_score(frame, base, band.top, content_bottom, canvas_h)
                else {
                    continue;
                };
                candidates.push(MatchInfo {
                    base,
                    score: validation,
                });
            }
        }

        let debug = crate::config::debug_enabled();
        if debug {
            let summary: Vec<(i64, f32)> = candidates
                .iter()
                .map(|candidate| (candidate.base, candidate.score))
                .collect();
            eprintln!(
                "scroll: candidates frame={} values={summary:?}",
                self.frames
            );
        }
        let prior = if self.auto_scroll {
            self.predicted_base().map(|(predicted, step)| {
                // 自动模式步长会随内容跳动（实测 200→186→232→132→116），窗口取
                // ±一步；同时要求位置严格前进，排除「和旧位置完全相同的重复块」。
                (predicted, step.max(MOTION_PRIOR_MIN_WINDOW), self.last_base)
            })
        } else {
            None
        };
        let Some((best, prior_used)) =
            choose_candidate(&candidates, prior, self.config.match_tolerance)
        else {
            if debug {
                eprintln!(
                    "scroll: reject frame={} reason=no-candidate-within-tolerance",
                    self.frames
                );
            }
            return (MatchOutcome::NoAlignment, overlap_rejected);
        };
        if debug && prior_used {
            eprintln!(
                "scroll: motion prior frame={} base={} score={:.3} prior={prior:?}",
                self.frames, best.base, best.score
            );
        }

        // 运动先验已经在时间维度上排除了歧义，不再用「次优分数接近」否决它；
        // 这条规则本来是给没有先验的普通匹配用的。
        if !prior_used {
            // 只有「明显更好」才算唯一解。平均差可能非常小（例如文本行距造成的
            // 周期性候选只差几个像素），所以用带下限的比值而不是“最优必须 > 0”：
            // 完全一致的帧（best = 0）应直接采信；纯色/重复图案的次优也会是 0，
            // 分母下限会让比值判为不唯一，仍然拒绝。
            if let Some(second) = ambiguity_second(&candidates, &best, AMBIGUITY_MIN_GAP) {
                let margin = second.score - best.score;
                let ratio_ok = second.score / best.score.max(0.05) >= self.config.ambiguity_ratio;
                if margin < self.config.ambiguity_margin && !ratio_ok {
                    if debug {
                        eprintln!(
                            "scroll: reject frame={} reason=ambiguous best=({}, {:.3}) second=({}, {:.3}) margin={:.3}/{} ratio={:.3}/{}",
                            self.frames,
                            best.base,
                            best.score,
                            second.base,
                            second.score,
                            margin,
                            self.config.ambiguity_margin,
                            second.score / best.score.max(0.05),
                            self.config.ambiguity_ratio
                        );
                    }
                    return (MatchOutcome::Ambiguous, overlap_rejected);
                }
            }
        }

        if debug {
            eprintln!(
                "scroll: accept frame={} base={} score={:.3}",
                self.frames, best.base, best.score
            );
        }
        (MatchOutcome::Matched(best), overlap_rejected)
    }

    /// 生成短带和纹理较强的长带。
    ///
    /// 短带保证 24px 最小重叠仍可匹配；64px 长带避免稀疏文本页面中
    /// 所有固定位置都落在空白行。长带按方差挑选，固定表头即使纹理强，
    /// 也只占少数候选，最终仍由重叠区验证排除。
    ///
    /// `content_bottom` 之后是固定底栏，所有候选带都只放在内容区内。
    fn candidate_bands(&self, frame: &RgbaImage, content_bottom: u32) -> Vec<BandSpec> {
        let content_h = content_bottom.clamp(1, self.frame_h);
        let short_h = self.config.band_height.min(content_h);
        let mut bands: Vec<BandSpec> = BAND_FRACTIONS
            .into_iter()
            .map(|fraction| BandSpec {
                top: band_top(content_h, short_h, fraction),
                height: short_h,
                variance: None,
            })
            .collect();

        let robust_h = ROBUST_BAND_HEIGHT.min(content_h);
        if robust_h <= short_h {
            return bands;
        }

        let max_top = content_h.saturating_sub(robust_h);
        let mut scored = Vec::new();
        let mut top = 0;
        while top <= max_top {
            let variance = band_variance(
                frame,
                top,
                robust_h,
                self.config.horizontal_stride,
                self.sample_width,
            );
            if variance >= self.config.min_band_variance {
                scored.push((top, variance));
            }
            top = top.saturating_add(ROBUST_BAND_SCAN_STEP.max(1));
        }
        // 步长可能跨过最后一行为窗口；补上它，避免底部内容永远不参与匹配。
        if max_top % ROBUST_BAND_SCAN_STEP.max(1) != 0 {
            let variance = band_variance(
                frame,
                max_top,
                robust_h,
                self.config.horizontal_stride,
                self.sample_width,
            );
            if variance >= self.config.min_band_variance {
                scored.push((max_top, variance));
            }
        }
        scored.sort_by(|a, b| b.1.total_cmp(&a.1));

        let mut selected: Vec<(u32, f32)> = Vec::new();
        for (top, variance) in scored {
            // 相互重叠过多的窗口提供的信息近似，优先覆盖页面不同高度。
            if selected
                .iter()
                .any(|(other, _)| other.abs_diff(top) < robust_h / 2)
            {
                continue;
            }
            selected.push((top, variance));
            bands.push(BandSpec {
                top,
                height: robust_h,
                variance: Some(variance),
            });
            if selected.len() >= ROBUST_BAND_LIMIT {
                break;
            }
        }
        if crate::config::debug_enabled() {
            let tops: Vec<u32> = selected.iter().map(|(top, _)| *top).collect();
            eprintln!(
                "scroll: robust-bands frame={} selected={tops:?}",
                self.frames
            );
        }
        bands
    }

    /// 在画布最后 `tail_len` 行里为一条带找候选偏移的分数。
    ///
    /// 两段式：先用部分行评分粗扫出若干个互不重叠的候选，再在候选邻域用完整
    /// 带评分细扫。接受/拒绝与歧义判定只读细扫结果，粗扫分数绝不参与判定。
    fn band_scores(
        &self,
        frame: &RgbaImage,
        band_top: u32,
        band_h: u32,
        tail_start: i64,
        tail_len: u32,
        known_variance: Option<f32>,
    ) -> Option<Vec<(i64, f32)>> {
        self.band_scores_range(
            frame,
            band_top,
            band_h,
            tail_start.max(0) as usize,
            tail_len,
            known_variance,
        )
    }

    /// `band_scores` 的通用版本：在画布 `[canvas_start, canvas_start + canvas_len)`
    /// 行范围内找候选。
    ///
    /// 粗扫逐行取近似分数（步长恒为 1）。回滚搜索要扫整段画布，但绝不能跳行：
    /// 重复纹理页里相邻偏移的分数几乎一样，跳过一两行就可能漏掉真实位置，把
    /// 一次正常回滚判成「没动」或对齐到错误的地方。粗扫只负责挑候选，接受/拒绝
    /// 仍由细扫的完整带评分决定，逐行扫描的成本在限频（`BACK_SEARCH_INTERVAL`）
    /// 下可以接受。
    fn band_scores_range(
        &self,
        frame: &RgbaImage,
        band_top: u32,
        band_h: u32,
        canvas_start: usize,
        canvas_len: u32,
        known_variance: Option<f32>,
    ) -> Option<Vec<(i64, f32)>> {
        if canvas_len < band_h {
            return None;
        }
        // `candidate_bands` 挑 robust 带时已经算过方差，直接复用；短带没算过，
        // 仍走一次 `band_is_informative`（同一条带不会因此被采样两遍）。
        let informative = match known_variance {
            Some(variance) => variance >= self.config.min_band_variance,
            None => band_is_informative(
                frame,
                band_top,
                band_h,
                self.config.horizontal_stride,
                self.config.min_band_variance,
                self.sample_width,
            ),
        };
        if !informative {
            return None;
        }
        let canvas_len = canvas_len.min(self.canvas_h.saturating_sub(canvas_start as u32));
        if canvas_len < band_h {
            return None;
        }
        let tail = &self.canvas[canvas_start * self.width as usize * 4..];
        let max_q = canvas_len - band_h;

        // 1) 粗扫：每个偏移都用部分行算近似分数，只为挑候选。
        //
        // 列步长按选区宽度自适应：固定步长 16 在窄选区里只剩一两列，候选分数
        // 全部偏掉，细扫也覆盖不到真实偏移。取“至少 16 列”的步长，宽选区不变。
        // 行步长按带高自适应并保底 2 行，短带也能采到足够多的行。
        let column_stride = self
            .config
            .horizontal_stride
            .saturating_mul(COARSE_SAMPLE_MULTIPLIER)
            .min((self.sample_width / COARSE_COLUMNS).max(1));
        let row_stride = (band_h / 8).clamp(2, COARSE_ROW_STRIDE);
        let mut ranked: Vec<(u32, f32)> = (0..=max_q)
            .map(|q| {
                let score = band_score_sampled(
                    frame,
                    band_top,
                    band_h,
                    tail,
                    q,
                    self.width,
                    self.sample_width,
                    column_stride,
                    row_stride,
                );
                (q, score)
            })
            .collect();
        ranked.sort_by(|a, b| a.1.total_cmp(&b.1));

        // 2) 候选至少隔 CANDIDATE_MIN_GAP 行：重复条纹页里相邻位置分数几乎一样，
        //    全挤进候选会让真正不同的对齐位置（歧义判定需要）进不来。
        let mut picked: Vec<u32> = Vec::with_capacity(COARSE_CANDIDATES);
        for (q, _) in ranked {
            if picked
                .iter()
                .any(|other| other.abs_diff(q) < CANDIDATE_MIN_GAP)
            {
                continue;
            }
            picked.push(q);
            if picked.len() >= COARSE_CANDIDATES {
                break;
            }
        }

        // 3) 细扫：候选邻域用完整带评分；接受/拒绝与歧义判定只读这些分数。
        //    邻域固定为 ±REFINE_WINDOW 行，只覆盖近似分数在相邻偏移上的抖动；
        //    粗扫逐行，候选已经是真实位置附近的最好点，不需要再放大窗口。
        let refine = REFINE_WINDOW;
        let mut seen: Vec<i64> = Vec::with_capacity(picked.len() * 7);
        let mut out: Vec<(i64, f32)> = Vec::with_capacity(picked.len() * 7);
        for q in picked {
            let lo = q.saturating_sub(refine);
            let hi = (q + refine).min(max_q);
            for r in lo..=hi {
                let base = canvas_start as i64 + r as i64 - band_top as i64;
                if seen.contains(&base) {
                    continue;
                }
                seen.push(base);
                out.push((
                    base,
                    band_score(
                        frame,
                        band_top,
                        band_h,
                        tail,
                        r,
                        self.width,
                        self.sample_width,
                        self.config.horizontal_stride,
                    ),
                ));
            }
        }
        Some(out)
    }
}

/// 长图预览纹理的清晰度余量：每个屏幕像素使用两个纹理像素。
const PREVIEW_TEXELS_PER_SCREEN_PX: f32 = 2.0;

/// 长图预览纹理的降采样倍数 `k`（正整数）。
///
/// `scale` 是「点/图像像素」，`ppp` 是「物理像素/点」，因此 `scale * ppp`
/// 是「屏幕像素/图像像素」。预览在屏幕上最多占 80% 屏高，按 2 倍物理像素取样
/// 已超过 1:1 显示；再高的分辨率只增加显存与上传时间，肉眼看不出区别。
///
/// 预览不放大（`k ≥ 1`）：小图保持 1:1，与改动前完全一致。
pub(super) fn preview_downscale(scale: f32, ppp: f32) -> u32 {
    let texels_per_screen_px = scale * ppp;
    if !texels_per_screen_px.is_finite() || texels_per_screen_px <= 0.0 {
        return 1;
    }
    (1.0 / (texels_per_screen_px * PREVIEW_TEXELS_PER_SCREEN_PX))
        .ceil()
        .clamp(1.0, 64.0) as u32
}

/// 长图预览的纯几何层。
///
/// `scale` 是「点 / 图像像素」，与 `SnipApp` 现有的「图像像素 / 点」互为倒数。
/// 整图按屏幕高度的 80% 等比缩放并居中；`offset` 仍以图像像素表示，
/// 供未来的缩放/滚动模式复用。
#[derive(Clone, Debug)]
pub struct Viewport {
    image_w: f32,
    image_h: f32,
    screen_w: f32,
    screen_h: f32,
    scale: f32,
    content_x: f32,
    content_y: f32,
    offset: f32,
    max_offset: f32,
    viewport_h: f32,
}

impl Viewport {
    /// 尺寸必须全部为有限正数；否则调用方不应进入长图模式。
    ///
    /// 初始缩放取「屏宽」「屏幕高度的 80%」「1:1」三者中最小的比例：
    /// 长图按屏幕高度的 80% 等比缩放并居中，不再强行铺满屏宽；
    /// 宽图仍受屏宽约束，短图不放大。
    pub fn new(image_w: f32, image_h: f32, screen_w: f32, screen_h: f32) -> Option<Self> {
        let valid = [image_w, image_h, screen_w, screen_h]
            .iter()
            .all(|value| value.is_finite() && *value > 0.0);
        if !valid {
            return None;
        }
        let scale = (screen_w / image_w)
            .min(screen_h * PREVIEW_HEIGHT_FRACTION / image_h)
            .min(1.0);
        let content_x = (screen_w - image_w * scale) * 0.5;
        let content_y = ((screen_h - image_h * scale) * 0.5).max(0.0);
        let viewport_h = (screen_h - content_y * 2.0) / scale;
        if !viewport_h.is_finite() {
            return None;
        }
        let viewport_h = viewport_h.max(0.0).min(image_h);
        let max_offset = (image_h - viewport_h).max(0.0);
        Some(Self {
            image_w,
            image_h,
            screen_w,
            screen_h,
            scale,
            content_x,
            content_y,
            offset: 0.0,
            max_offset,
            viewport_h,
        })
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub fn image_size(&self) -> (f32, f32) {
        (self.image_w, self.image_h)
    }

    pub fn screen_size(&self) -> (f32, f32) {
        (self.screen_w, self.screen_h)
    }

    /// 图片在屏幕上的左边界（点）。窄图居中后大于 0，宽图为 0。
    pub fn content_x(&self) -> f32 {
        self.content_x
    }

    /// 图片在屏幕上的上边界（点）。整图缩到屏高 80% 后为 10% 屏高，否则为 0。
    pub fn content_y(&self) -> f32 {
        self.content_y
    }

    pub fn content_width(&self) -> f32 {
        self.image_w * self.scale
    }

    pub fn max_offset(&self) -> f32 {
        self.max_offset
    }

    pub fn offset(&self) -> f32 {
        self.offset
    }

    /// 夹取并设置纵向偏移；返回实际生效值。
    pub fn set_offset(&mut self, value: f32) -> f32 {
        if value.is_finite() {
            self.offset = value.clamp(0.0, self.max_offset);
        }
        self.offset
    }

    /// 滚轮/方向键的平移：`points` 为正表示向长图末尾滚动（内容上移，offset 增大）。
    pub fn scroll_by_points(&mut self, points: f32) -> f32 {
        if points.is_finite() {
            self.set_offset(self.offset + points / self.scale);
        }
        self.offset
    }

    /// 当前需要绘制/上传纹理的行区间（已向外取整并夹在图像内）。
    pub fn visible_rows(&self) -> (u32, u32) {
        let start = self.offset.floor().max(0.0) as u32;
        let end = (self.offset + self.viewport_h).ceil().min(self.image_h) as u32;
        (start.min(end), end)
    }

    /// 屏幕点（相对屏幕左上角）→ 长图像素；调用方仍需判断是否落在图片区域内。
    pub fn point_to_image(&self, point: (f32, f32)) -> (f32, f32) {
        (
            (point.0 - self.content_x) / self.scale,
            self.offset + (point.1 - self.content_y) / self.scale,
        )
    }

    /// 长图像素 → 屏幕点；纵向可能为负或超出屏幕，由调用方裁剪。
    pub fn image_to_screen(&self, point: (f32, f32)) -> (f32, f32) {
        (
            self.content_x + point.0 * self.scale,
            self.content_y + (point.1 - self.offset) * self.scale,
        )
    }

    /// 滚动条位置：0 为顶部、1 为底部；没有可滚动范围时返回 0。
    pub fn scroll_fraction(&self) -> f32 {
        if self.max_offset > 0.0 {
            (self.offset / self.max_offset).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// 滚动条长度比例：可见高度 / 图高。
    pub fn visible_fraction(&self) -> f32 {
        (self.viewport_h / self.image_h).clamp(0.0, 1.0)
    }

    pub fn at_top(&self) -> bool {
        self.offset <= 0.0
    }

    pub fn at_bottom(&self) -> bool {
        self.offset >= self.max_offset
    }
}

fn normalize(mut config: Config, frame_h: u32) -> Config {
    config.band_height = config.band_height.max(1).min(frame_h);
    config.horizontal_stride = config.horizontal_stride.max(1);
    config.min_overlap = config.min_overlap.max(1);
    config.max_height = config.max_height.max(frame_h);
    config.max_frames = config.max_frames.max(1);
    config.validation_height = config
        .validation_height
        .max(config.band_height)
        .min(frame_h.max(config.band_height));
    config
}

fn band_top(frame_h: u32, band_h: u32, fraction: f32) -> u32 {
    let center = (frame_h as f32 * fraction).round() as u32;
    center
        .saturating_sub(band_h / 2)
        .min(frame_h.saturating_sub(band_h))
}

fn band_is_informative(
    frame: &RgbaImage,
    band_top: u32,
    band_h: u32,
    stride: u32,
    min_variance: f32,
    sample_width: u32,
) -> bool {
    band_variance(frame, band_top, band_h, stride, sample_width) >= min_variance
}

/// 两帧同一行在前 `sample_width` 列内是否逐像素相同。
///
/// 只看 RGB：抓屏结果 alpha 恒为不透明，alpha 差异不代表可见内容变化。
/// 跳过右侧滚动条区域，否则滚动条随页面移动会让固定底栏永远检测不到。
fn row_identical(a: &RgbaImage, b: &RgbaImage, row: u32, sample_width: u32) -> bool {
    if a.dimensions() != b.dimensions() || row >= a.height() {
        return false;
    }
    let width = a.width() as usize;
    let sample_width = (sample_width as usize).min(width);
    let a_bytes = a.as_raw();
    let b_bytes = b.as_raw();
    let offset = row as usize * width * 4;
    for x in 0..sample_width {
        let at = offset + x * 4;
        if a_bytes[at] != b_bytes[at]
            || a_bytes[at + 1] != b_bytes[at + 1]
            || a_bytes[at + 2] != b_bytes[at + 2]
        {
            return false;
        }
    }
    true
}

/// 同一帧内两行在选区宽度内是否存在可见差异。
fn row_differs(image: &RgbaImage, first: u32, second: u32, sample_width: u32) -> bool {
    let width = image.width() as usize;
    let sample_width = (sample_width as usize).min(width);
    let bytes = image.as_raw();
    let first_row = first as usize * width * 4;
    let second_row = second as usize * width * 4;
    for x in 0..sample_width {
        let a = first_row + x * 4;
        let b = second_row + x * 4;
        if bytes[a] != bytes[b] || bytes[a + 1] != bytes[b + 1] || bytes[a + 2] != bytes[b + 2] {
            return true;
        }
    }
    false
}

/// 采样带内 RGB 方差；返回最大的单通道方差。
fn band_variance(
    frame: &RgbaImage,
    band_top: u32,
    band_h: u32,
    stride: u32,
    sample_width: u32,
) -> f32 {
    let width = frame.width() as usize;
    let sample_width = sample_width as usize;
    let stride = stride.max(1) as usize;
    let bytes = frame.as_raw();
    let mut sum = [0f64; 3];
    let mut square = [0f64; 3];
    let mut count = 0u64;
    for y in band_top..band_top + band_h {
        let row = y as usize * width * 4;
        for x in (0..sample_width).step_by(stride) {
            for channel in 0..3 {
                let value = bytes[row + x * 4 + channel] as f64;
                sum[channel] += value;
                square[channel] += value * value;
            }
            count += 1;
        }
    }
    if count == 0 {
        return 0.0;
    }
    let count = count as f64;
    let variance = (0..3)
        .map(|channel| {
            let mean = sum[channel] / count;
            square[channel] / count - mean * mean
        })
        .fold(0.0f64, f64::max);
    variance.max(0.0) as f32
}

// 评分函数在逐帧热路径上，参数是几何与采样配置；打包成结构体只会多一层间接。
#[allow(clippy::too_many_arguments)]
fn band_score(
    frame: &RgbaImage,
    band_top: u32,
    band_h: u32,
    canvas_tail: &[u8],
    q: u32,
    width: u32,
    sample_width: u32,
    stride: u32,
) -> f32 {
    band_score_sampled(
        frame,
        band_top,
        band_h,
        canvas_tail,
        q,
        width,
        sample_width,
        stride,
        1,
    )
}

/// 带评分；`row_stride > 1` 时只比较带内每第 N 行。
///
/// 粗扫拿这个近似分数挑候选，细扫必须用 `row_stride = 1` 的完整分数，
/// 否则歧义判定与接受阈值会吃到抽样误差。
#[allow(clippy::too_many_arguments)]
fn band_score_sampled(
    frame: &RgbaImage,
    band_top: u32,
    band_h: u32,
    canvas_tail: &[u8],
    q: u32,
    width: u32,
    sample_width: u32,
    stride: u32,
    row_stride: u32,
) -> f32 {
    let row_width = width as usize;
    let sample_width = sample_width as usize;
    let stride = stride.max(1) as usize;
    let row_stride = row_stride.max(1) as usize;
    let frame_bytes = frame.as_raw();
    let mut sum = 0u64;
    let mut count = 0u64;
    for y in (0..band_h).step_by(row_stride) {
        let frame_row = (band_top as usize + y as usize) * row_width * 4;
        let canvas_row = (q as usize + y as usize) * row_width * 4;
        for x in (0..sample_width).step_by(stride) {
            let a = frame_row + x * 4;
            let b = canvas_row + x * 4;
            for channel in 0..3 {
                sum += (frame_bytes[a + channel] as i32 - canvas_tail[b + channel] as i32)
                    .unsigned_abs() as u64;
                count += 1;
            }
        }
    }
    if count == 0 {
        f32::MAX
    } else {
        sum as f32 / count as f32
    }
}

/// 「两帧几乎相同」判据的列采样步长与平均差阈值。
///
/// `feed` 里复用已经算好的整帧差时也按这两个值判断，避免两处规则漂移。
pub const ALMOST_EQUAL_STRIDE: u32 = 4;
const ALMOST_EQUAL_MAX_DIFFERENCE: f32 = 1.0;

/// 两帧是否几乎相同（整帧平均差 ≤ 1）；用于等待滚动动画停止。
pub fn frames_almost_equal(a: &RgbaImage, b: &RgbaImage) -> bool {
    frame_difference(a, b, ALMOST_EQUAL_STRIDE) <= ALMOST_EQUAL_MAX_DIFFERENCE
}

fn frame_difference(a: &RgbaImage, b: &RgbaImage, stride: u32) -> f32 {
    let (width, height) = a.dimensions();
    if b.dimensions() != (width, height) {
        return f32::MAX;
    }
    let stride = stride.max(1) as usize;
    let width_usize = width as usize;
    let a_bytes = a.as_raw();
    let b_bytes = b.as_raw();
    let mut sum = 0u64;
    let mut count = 0u64;
    for y in 0..height as usize {
        let row = y * width_usize * 4;
        for x in (0..width_usize).step_by(stride) {
            let offset = row + x * 4;
            for channel in 0..3 {
                sum += (a_bytes[offset + channel] as i32 - b_bytes[offset + channel] as i32)
                    .unsigned_abs() as u64;
                count += 1;
            }
        }
    }
    if count == 0 {
        f32::MAX
    } else {
        sum as f32 / count as f32
    }
}
