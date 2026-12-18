//! 撤销 / 重做：标注编辑与区域加减共用一条按时间顺序的历史。
//!
//! 为什么合成一条栈，而不是各留一条：区域加减直接改变导出内容与尺寸，用户对
//! `Ctrl+Z` 的预期是「回退上一步」，和标注编辑没有区别。两套栈要靠时间戳/序号
//! 比较栈顶，容易出现撤销顺序错乱，也无法自然处理「移动合并」遇到区域步的情况。
//!
//! 栈里存「操作」而不是整份快照：标注沿用 [`annotations::Edit`]（橡皮要保留层级），
//! 区域保存变更前后的形状 + **精确选区**（纯矩形选区可能带小数边，不能重新取整）。

use super::annotations;
use super::region::RegionShape;
use super::selection::Selection;

/// 区域变更前后的完整状态。
#[derive(Clone, Debug)]
pub(crate) struct RegionSnapshot {
    /// `None` = 普通矩形选区；单块形状按 [`super::SnipApp::store_shape`] 的规则归一化。
    pub(crate) shape: Option<RegionShape>,
    /// 精确选区：不能按形状包围盒反推（纯矩形选区可能带小数边）。
    pub(crate) sel: Selection,
}

/// 一步可撤销的编辑。
#[derive(Clone, Debug)]
pub(crate) enum Step {
    Annotation(annotations::Edit),
    Region {
        before: RegionSnapshot,
        after: RegionSnapshot,
    },
}

/// 按时间顺序的撤销 / 重做栈。
#[derive(Default)]
pub(crate) struct EditHistory {
    undo: Vec<Step>,
    redo: Vec<Step>,
}

impl EditHistory {
    /// 记一步新编辑。任何新编辑都会让重做失效。
    ///
    /// 连续移动同一个标注合并成一步（拖动时每帧都会产生一次 `Move`）；区域步是
    /// 明确的时间分界，**不跨步合并**——否则「移动 → 加减区域 → 再移动」会被并成
    /// 一步，撤销顺序与用户的操作顺序不符。
    pub(crate) fn record(&mut self, step: Step) {
        if let Step::Annotation(annotations::Edit::Move { index, to, .. }) = &step {
            if let Some(Step::Annotation(annotations::Edit::Move {
                index: last,
                to: last_to,
                ..
            })) = self.undo.last_mut()
            {
                if last == index {
                    *last_to = to.clone();
                    self.redo.clear();
                    return;
                }
            }
        }
        self.undo.push(step);
        self.redo.clear();
    }

    pub(crate) fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub(crate) fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// 取一步待撤销的编辑；应用之后调用 [`Self::push_redo`] 放回另一侧。
    ///
    /// 用「取出 → 应用 → 交回」而不是内部直接挪栈：区域形状可能包含上千块，
    /// 每步深拷贝一份没有必要。
    pub(crate) fn take_undo(&mut self) -> Option<Step> {
        self.undo.pop()
    }

    pub(crate) fn take_redo(&mut self) -> Option<Step> {
        self.redo.pop()
    }

    /// 撤销完成后把这一步交给重做栈。
    pub(crate) fn push_redo(&mut self, step: Step) {
        self.redo.push(step);
    }

    /// 重做完成后把这一步交回撤销栈。
    pub(crate) fn push_undo(&mut self, step: Step) {
        self.undo.push(step);
    }

    /// 换底图 / 重选 / 回放：整体重来，旧历史没有意义。
    pub(crate) fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    #[cfg(test)]
    pub(crate) fn undo_len(&self) -> usize {
        self.undo.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Shape, Tool};

    fn shape(x: f32) -> Shape {
        let mut shape = Shape::new(Tool::Rect, (x, 0.0), [255, 0, 0, 255], 2.0);
        shape.points.push((x + 1.0, 1.0));
        shape
    }

    fn move_step(index: usize, from: f32, to: f32) -> Step {
        Step::Annotation(annotations::Edit::Move {
            index,
            from: shape(from),
            to: shape(to),
        })
    }

    fn region_step(x: f32) -> Step {
        let sel = Selection {
            x0: x,
            y0: 0.0,
            x1: x + 10.0,
            y1: 10.0,
        };
        Step::Region {
            before: RegionSnapshot { shape: None, sel },
            after: RegionSnapshot { shape: None, sel },
        }
    }

    fn is_annotations(step: &Step) -> bool {
        matches!(step, Step::Annotation(_))
    }

    fn is_region(step: &Step) -> bool {
        matches!(step, Step::Region { .. })
    }

    #[test]
    fn consecutive_moves_of_the_same_annotation_merge_into_one_step() {
        let mut history = EditHistory::default();
        history.record(move_step(0, 100.0, 101.0));
        history.record(move_step(0, 101.0, 102.0));

        assert_eq!(history.undo_len(), 1, "同一标注的连续移动应合并");
        let Some(Step::Annotation(annotations::Edit::Move { to, .. })) = history.take_undo() else {
            panic!("应取回合并后的 Move");
        };
        assert_eq!(to.points[0].0, 102.0, "合并后保留最后一次位移");
    }

    #[test]
    fn a_region_step_breaks_move_merging() {
        let mut history = EditHistory::default();
        history.record(move_step(0, 100.0, 101.0));
        history.record(region_step(10.0));
        history.record(move_step(0, 101.0, 102.0));

        assert_eq!(history.undo_len(), 3, "区域步是时间分界，不能跨步合并");
    }

    #[test]
    fn steps_take_back_in_reverse_chronological_order() {
        let mut history = EditHistory::default();
        history.record(region_step(1.0));
        history.record(Step::Annotation(annotations::Edit::Add(shape(0.0))));
        history.record(region_step(2.0));

        assert!(is_region(&history.take_undo().unwrap()), "最后一步是区域");
        assert!(is_annotations(&history.take_undo().unwrap()));
        assert!(is_region(&history.take_undo().unwrap()), "最早一步是区域");
        assert!(!history.can_undo());
    }

    #[test]
    fn undo_moves_the_step_to_redo_and_new_edit_clears_it() {
        let mut history = EditHistory::default();
        history.record(region_step(1.0));

        let step = history.take_undo().expect("应有可撤销步骤");
        history.push_redo(step);
        assert!(!history.can_undo());
        assert!(history.can_redo());

        let step = history.take_redo().expect("应有可重做步骤");
        history.push_undo(step);
        assert!(history.can_undo());
        assert!(!history.can_redo());

        // 撤销后做新编辑：重做栈必须失效。
        let step = history.take_undo().unwrap();
        history.push_redo(step);
        history.record(region_step(3.0));
        assert!(!history.can_redo(), "新编辑之后不允许重做旧操作");
    }

    #[test]
    fn clear_drops_both_directions() {
        let mut history = EditHistory::default();
        history.record(region_step(1.0));
        let step = history.take_undo().unwrap();
        history.push_redo(step);

        history.clear();
        assert!(!history.can_undo());
        assert!(!history.can_redo());
    }
}
