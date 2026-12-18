//! 手动滚动的向上回滚搜索。
//!
//! 触摸板一次滑回超过一屏时，新帧与画布尾部没有重叠，正常匹配只能报
//! `NoAlignment`。这里在整段画布上挑高方差短带，确认「新帧回到了更早的位置」。
//! 只在手动模式、且尾部无法追加时调用；调用方限制为每段失败只搜一次。

use super::*;

/// 手动模式：像素回退判定要求的最小上行位移。
///
/// 触摸板没有暴露滚轮事件时只能靠内容判断方向；阈值必须明显大于对齐抖动
/// （几像素）和触摸板惯性回弹，48px 约等于一次很轻的滑动。
pub(super) const BACK_SCROLL_MIN_MARGIN: i64 = 48;
/// 手动模式：新帧仍与画布尾部重叠时，连续多少帧向上才结束。
///
/// 单帧小回退（< 1/4 屏）证据较弱（单帧错配也可能落在旧位置），要求连续两帧；
/// 一次退过 1/4 屏则立即结束。完全跳出尾部的情况由整段画布搜索判定，
/// 多带一致即可立即结束。
pub(super) const BACK_SCROLL_CONFIRM_STEPS: u32 = 2;
/// 整段画布回退搜索：从上次追加位置向上最多搜索多少行。
///
/// 实际上限取 `帧高 × 6` 与这个值的较小者：触摸板一次回滑通常只有几屏，
/// 不设上限时 2 万行的长图每次失败帧都要扫整段，代价不可控。
const BACK_SEARCH_MAX_ROWS: i64 = 6000;
/// 手动模式回退搜索的最小间隔。
///
/// 整段画布搜索只在尾部对不上时发生；连续快速滚动会连续失败，若不限频
/// 每帧都要扫几千行。200ms 保证手感（最多晚 0.2 秒结束）同时把成本压住。
pub(super) const BACK_SEARCH_INTERVAL: Duration = Duration::from_millis(200);
/// 整段画布回退搜索：参与投票的带数量。
const BACK_SEARCH_BANDS: usize = 2;
/// 整段画布回退搜索：两条带推断的位置允许相差的行数。
const BACK_SEARCH_AGREE_ROWS: i64 = 2;

impl Session {
    /// 为回滚搜索挑最多 `BACK_SEARCH_BANDS` 条 24px 带：方差最高且彼此拉开。
    ///
    /// 不用正常匹配的长带：整段画布扫描时带的每一行都要参与评分，固定用短带
    /// （24px）才能把成本压在毫秒级。
    fn back_bands(&self, frame: &RgbaImage, content_bottom: u32) -> Vec<BandSpec> {
        let height = self.config.band_height.min(content_bottom);
        if height == 0 {
            return Vec::new();
        }
        let max_top = content_bottom - height;
        let mut candidates: Vec<(f32, u32)> = Vec::new();
        const POSITIONS: u32 = 8;
        for index in 0..POSITIONS {
            let top = if POSITIONS <= 1 {
                0
            } else {
                index * max_top / (POSITIONS - 1)
            };
            let variance = band_variance(
                frame,
                top,
                height,
                self.config.horizontal_stride,
                self.sample_width,
            );
            if variance >= self.config.min_band_variance {
                candidates.push((variance, top));
            }
        }
        candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut bands = Vec::with_capacity(BACK_SEARCH_BANDS);
        for (_, top) in candidates {
            // 两条带取不同区域，避免同一条纹被重复投票。
            if bands
                .iter()
                .any(|band: &BandSpec| band.top.abs_diff(top) < content_bottom / 4)
            {
                continue;
            }
            bands.push(BandSpec {
                top,
                height,
                variance: None,
            });
            if bands.len() >= BACK_SEARCH_BANDS {
                break;
            }
        }
        bands
    }

    /// 手动模式：尾部找不到对齐时，在整段画布上找「新帧回到了更早的位置」。
    ///
    /// 触摸板一次滑回超过一屏时，新帧和画布尾部完全没有重叠，正常匹配只能
    /// 报 `NoAlignment`。这里在 `[0, last_base - margin]` 范围内独立搜索两条
    /// 高方差带：位置必须明显更靠上、两条带必须指向同一处、次优必须明显更差。
    /// 只在新帧无法正常追加时调用，且调用方限制为每段失败只搜一次。
    pub(super) fn find_back_match(&self, frame: &RgbaImage, content_bottom: u32) -> Option<i64> {
        let last = self.last_base?;
        let limit_base = last - BACK_SCROLL_MIN_MARGIN;
        if limit_base <= 0 {
            return None;
        }
        // 画布至少要比一屏多出余量，才有「更早的内容」可回退。
        if self.canvas_h as i64 <= self.frame_h as i64 + BACK_SCROLL_MIN_MARGIN {
            return None;
        }
        let bands = self.back_bands(frame, content_bottom);
        if bands.len() < BACK_SEARCH_BANDS {
            if crate::config::debug_enabled() {
                eprintln!(
                    "scroll: back-search frame={} bands={} (need {BACK_SEARCH_BANDS})",
                    self.frames,
                    bands.len()
                );
            }
            return None;
        }
        let debug = crate::config::debug_enabled();
        let mut votes: Vec<i64> = Vec::with_capacity(bands.len());
        for band in bands {
            // 只在「上次追加位置往上约 6 屏（封顶 6000 行）」里找；
            // q 是带顶端在画布上的行号，base = start + q - band.top。
            let span = (self.frame_h as i64 * 6).min(BACK_SEARCH_MAX_ROWS);
            let last_row = limit_base + band.top as i64 + band.height as i64;
            let first_row = (limit_base + band.top as i64 - span).max(0);
            let end = last_row.min(self.canvas_h as i64);
            if end <= first_row {
                continue;
            }
            let start = first_row as u32;
            let len = (end - first_row) as u32;
            let Some(scores) = self.band_scores_range(
                frame,
                band.top,
                band.height,
                start as usize,
                len,
                band.variance,
            ) else {
                continue;
            };
            let Some(best) = scores.iter().min_by(|a, b| a.1.total_cmp(&b.1)).copied() else {
                continue;
            };
            if debug {
                eprintln!(
                    "scroll: back-band frame={} top={} best={:?} candidates={} limit={} range={}..{}",
                    self.frames, band.top, best, scores.len(), limit_base, start, end
                );
            }
            if best.0 > limit_base || best.1 > self.config.match_tolerance {
                continue;
            }
            // 唯一性：与正常匹配同一条规则，重复内容/固定表头不能当成回退。
            if let Some(second) = scores
                .iter()
                .filter(|candidate| (candidate.0 - best.0).abs() >= AMBIGUITY_MIN_GAP)
                .min_by(|a, b| a.1.total_cmp(&b.1))
            {
                let margin = second.1 - best.1;
                let ratio_ok = second.1 / best.1.max(0.05) >= self.config.ambiguity_ratio;
                if margin < self.config.ambiguity_margin && !ratio_ok {
                    if debug {
                        eprintln!(
                            "scroll: back-band ambiguous frame={} best={:?} second={:?}",
                            self.frames, best, second
                        );
                    }
                    continue;
                }
            } else if best.1 > self.config.match_tolerance / 2.0 {
                // 只有一个候选时必须非常可信，否则宁可不结束。
                continue;
            }
            let Some(validation) =
                self.validation_score(frame, best.0, band.top, content_bottom, self.canvas_h)
            else {
                continue;
            };
            if debug {
                eprintln!(
                    "scroll: back-band validation frame={} base={} score={validation:.3}",
                    self.frames, best.0
                );
            }
            if validation > self.config.match_tolerance {
                continue;
            }
            votes.push(best.0);
        }
        if votes.len() < BACK_SEARCH_BANDS {
            return None;
        }
        let base = *votes.first()?;
        votes
            .iter()
            .all(|vote| (vote - base).abs() <= BACK_SEARCH_AGREE_ROWS)
            .then_some(base)
    }

    /// 从带起始行向下验证一段重叠区；这段区域不包含帧顶部，
    /// 因此固定标题栏不会把较低候选带的分数拉高。
    ///
    /// `content_bottom` / `canvas_h` 用于排除帧底与画布尾部可能残留的固定
    /// 底栏：底栏像素不随页面滚动，留在重叠区里会抬高真实对齐的分数。
    pub(super) fn validation_score(
        &self,
        frame: &RgbaImage,
        base: i64,
        band_top: u32,
        content_bottom: u32,
        canvas_h: u32,
    ) -> Option<f32> {
        let overlap_end = (canvas_h as i64 - base).min(content_bottom as i64);
        let start = band_top as i64;
        let end = overlap_end.min(start + self.config.validation_height as i64);
        if end <= start {
            return None;
        }
        let mut sum = 0u64;
        let mut count = 0u64;
        let stride = self.config.horizontal_stride.max(1) as usize;
        let width = self.width as usize;
        let sample_width = self.sample_width as usize;
        let frame_bytes = frame.as_raw();
        let canvas = &self.canvas;
        for y in start..end {
            let frame_row = y as usize * width * 4;
            let canvas_row = (y + base) as usize * width * 4;
            for x in (0..sample_width).step_by(stride) {
                let a = frame_row + x * 4;
                let b = canvas_row + x * 4;
                for channel in 0..3 {
                    sum += (frame_bytes[a + channel] as i32 - canvas[b + channel] as i32)
                        .unsigned_abs() as u64;
                    count += 1;
                }
            }
        }
        (count > 0).then_some(sum as f32 / count as f32)
    }
}
