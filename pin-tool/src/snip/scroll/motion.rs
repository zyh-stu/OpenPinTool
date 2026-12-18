//! 运动先验与候选筛选。
//!
//! 稳定滚动时，下一帧位置几乎就是「上一帧位置 + 上次步长」；真实位置的分数
//! 常被懒加载/小动画抬高，而错误偏移因大片空白反而更低。这里只做纯选优，
//! 不读写 `Session` 的其它状态。

use super::*;

/// 运动先验：预测窗口内允许的分数上限倍数。
///
/// 页面在稳定滚动时，下一帧的位置几乎就是「上一帧位置 + 上次步长」。真实位置的
/// 分数常常因为懒加载/小动画被抬高而超过 `match_tolerance`，此时一个错误的低分
/// 候选反而更容易胜出（实测 Bing 结果页：真值 6.57，错误位置 4.11）。窗口内
/// 允许放宽到 1.5 倍，用时间连续性换掉一次错误对齐。
const MOTION_PRIOR_SCORE_FACTOR: f32 = 1.5;
/// 运动先验窗口的最小半径（行）；短选区步长很小时也要给一点余量。
pub(super) const MOTION_PRIOR_MIN_WINDOW: i64 = 8;

/// 在候选里选最终对齐：优先「运动先验」窗口内的最优（允许 `MOTION_PRIOR_SCORE_FACTOR`
/// 倍的阈值），否则退回全局最优（必须满足阈值）。返回 `(候选, 是否使用了先验)`。
///
/// 预测来自「上一帧位置 + 上次步长」。稳定滚动时它比分数更可靠：真实位置的分数
/// 常被懒加载/小动画抬高，而某个错误偏移因为大片空白反而分数更低。
pub(super) fn choose_candidate(
    candidates: &[MatchInfo],
    prior: Option<(i64, i64, Option<i64>)>,
    tolerance: f32,
) -> Option<(MatchInfo, bool)> {
    if let Some((predicted_base, window, min_base)) = prior {
        let near = candidates
            .iter()
            .filter(|candidate| (candidate.base - predicted_base).abs() <= window)
            .filter(|candidate| min_base.is_none_or(|floor| candidate.base > floor))
            .min_by(|a, b| a.score.total_cmp(&b.score));
        if let Some(chosen) = near {
            if chosen.score <= tolerance * MOTION_PRIOR_SCORE_FACTOR {
                return Some((*chosen, true));
            }
        }
    }
    let best = candidates
        .iter()
        .min_by(|a, b| a.score.total_cmp(&b.score))?;
    if best.score > tolerance {
        return None;
    }
    Some((*best, false))
}

/// 与最优位置至少相隔 `gap` 行、分数最低的候选。
///
/// 亚像素/平滑滚动会让真实位置附近 1–3 行的候选拿到相同分数；它们属于同一次
/// 对齐，不能当成「重复内容」的歧义证据。只有真正拉开距离的候选才计入歧义判定。
pub(super) fn ambiguity_second<'a>(
    candidates: &'a [MatchInfo],
    best: &MatchInfo,
    gap: i64,
) -> Option<&'a MatchInfo> {
    candidates
        .iter()
        .filter(|candidate| (candidate.base - best.base).abs() >= gap)
        .min_by(|a, b| a.score.total_cmp(&b.score))
}
