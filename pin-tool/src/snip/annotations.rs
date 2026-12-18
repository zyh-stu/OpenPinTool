//! 标注列表 + 可应用的编辑。
//!
//! 撤销/重做栈不在这里：区域加减与标注编辑必须按**时间顺序**共用一条历史，
//! 栈由 `snip::undo::EditHistory` 持有。本模块只负责把一次编辑描述成 [`Edit`]，
//! 以及把编辑正向应用 / 反向回退。
//!
//! 为什么编辑记录的是「操作」而不是复用形状列表的末尾：橡皮会删掉任意一层的
//! 形状，如果只把 `shapes` 当历史栈，重做时只能追加到最上层，层级就被改掉了。

use crate::model::{Shape, Tool};

/// 正在拖动的标注。
pub(crate) struct ShapeDrag {
    pub(crate) index: usize,
    pub(crate) grab: (f32, f32),
    pub(crate) original: Shape,
}

/// 一步可撤销的标注编辑。
#[derive(Clone, Debug)]
pub(crate) enum Edit {
    /// 新增一个形状（撤销时弹出，重做时压回最后）。
    Add(Shape),
    /// 删除某一下标的形状；`index` 是删除前的原始位置，撤销时据此插回。
    Remove { index: usize, shape: Shape },
    /// 移动某一下标的形状；连续的方向键微调由 `EditHistory` 合并成一条记录。
    Move {
        index: usize,
        from: Shape,
        to: Shape,
    },
}

/// 标注列表（撤销栈在 [`super::undo::EditHistory`]）。
#[derive(Default)]
pub(crate) struct Annotations {
    shapes: Vec<Shape>,
    /// 当前选中的标注（方向键微调 / 拖动移动）。
    selected: Option<usize>,
}

impl Annotations {
    pub(crate) fn shapes(&self) -> &[Shape] {
        &self.shapes
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.shapes.is_empty()
    }

    pub(crate) fn has_mosaic(&self) -> bool {
        self.shapes.iter().any(|s| s.tool == Tool::Mosaic)
    }

    /// 新增标注，返回本次编辑（由调用方记入统一历史）。
    pub(crate) fn push(&mut self, shape: Shape) -> Edit {
        self.shapes.push(shape.clone());
        self.selected = Some(self.shapes.len() - 1);
        Edit::Add(shape)
    }

    pub(crate) fn selected(&self) -> Option<usize> {
        self.selected.filter(|index| *index < self.shapes.len())
    }

    /// 点击命中：选中命中的最上层标注；点空白处取消选择。
    pub(crate) fn select_at(&mut self, point: (f32, f32)) -> bool {
        self.selected = self.shapes.iter().rposition(|shape| shape.hits(point));
        self.selected.is_some()
    }

    pub(crate) fn replace(&mut self, index: usize, shape: Shape) {
        if let Some(slot) = self.shapes.get_mut(index) {
            *slot = shape;
        }
    }

    /// 可写借用一个形状，用于拖动时原地重算点集（避免每帧整份 clone）。
    pub(crate) fn shape_mut(&mut self, index: usize) -> Option<&mut Shape> {
        self.shapes.get_mut(index)
    }

    /// 把一次移动（拖动或方向键）记成一条编辑；连续移动同一形状的合并
    /// 交给 [`super::undo::EditHistory::record`]（只有它知道上一步是否是区域变更）。
    pub(crate) fn record_move(&mut self, index: usize, before: Shape) -> Option<Edit> {
        let after = self.shapes.get(index).cloned()?;
        if before.points == after.points {
            return None;
        }
        Some(Edit::Move {
            index,
            from: before,
            to: after,
        })
    }

    /// 橡皮：删除命中的最上层标注，并记录原始下标以保持层级。
    pub(crate) fn erase_at(&mut self, point: (f32, f32)) -> Option<Edit> {
        let index = self.shapes.iter().rposition(|s| s.hits(point))?;
        let shape = self.shapes.remove(index);
        self.selected = None;
        Some(Edit::Remove { index, shape })
    }

    /// 撤销方向：把编辑回退到应用之前的状态。
    pub(crate) fn revert(&mut self, edit: &Edit) {
        match edit {
            Edit::Add(_) => {
                self.shapes.pop();
            }
            Edit::Remove { index, shape } => {
                let index = (*index).min(self.shapes.len());
                self.shapes.insert(index, shape.clone());
            }
            Edit::Move { index, from, .. } => {
                if let Some(shape) = self.shapes.get_mut(*index) {
                    *shape = from.clone();
                }
            }
        }
        self.selected = None;
    }

    /// 重做方向：重新应用编辑。
    pub(crate) fn apply(&mut self, edit: &Edit) {
        match edit {
            Edit::Add(shape) => self.shapes.push(shape.clone()),
            Edit::Remove { index, .. } => {
                if *index < self.shapes.len() {
                    self.shapes.remove(*index);
                }
            }
            Edit::Move { index, to, .. } => {
                if let Some(shape) = self.shapes.get_mut(*index) {
                    *shape = to.clone();
                }
            }
        }
        self.selected = None;
    }

    /// 换底图 / 重选时整体清空，避免旧标注落到新底图的错误位置。
    ///
    /// 历史栈由调用方一并清空（见 `SnipApp` 的 `history.clear()`）。
    pub(crate) fn clear(&mut self) {
        self.shapes.clear();
        self.selected = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Tool;

    fn shape(x: f32) -> Shape {
        let mut shape = Shape::new(Tool::Rect, (x, 0.0), [255, 0, 0, 255], 2.0);
        shape.points.push((x + 1.0, 1.0));
        shape
    }

    fn xs(annotations: &Annotations) -> Vec<f32> {
        annotations
            .shapes()
            .iter()
            .map(|shape| shape.points[0].0)
            .collect()
    }

    #[test]
    fn eraser_revert_and_apply_keep_layer_order() {
        let mut annotations = Annotations::default();
        for x in [0.0, 100.0, 200.0] {
            annotations.push(shape(x));
        }

        let edit = annotations.erase_at((100.0, 0.0)).expect("应擦到中间层");
        assert_eq!(xs(&annotations), vec![0.0, 200.0]);

        // 撤销要把被删的中间层插回原位，而不是追加到最上层。
        annotations.revert(&edit);
        assert_eq!(xs(&annotations), vec![0.0, 100.0, 200.0]);

        // 重做仍然只删除中间那一层。
        annotations.apply(&edit);
        assert_eq!(xs(&annotations), vec![0.0, 200.0]);
    }

    #[test]
    fn added_shape_round_trips_through_revert_and_apply() {
        let mut annotations = Annotations::default();
        let edit = annotations.push(shape(0.0));
        assert_eq!(xs(&annotations), vec![0.0]);

        annotations.revert(&edit);
        assert!(annotations.is_empty());
        annotations.apply(&edit);
        assert_eq!(xs(&annotations), vec![0.0]);
    }

    #[test]
    fn erasing_empty_space_returns_no_edit() {
        let mut annotations = Annotations::default();
        annotations.push(shape(0.0));
        assert!(annotations.erase_at((500.0, 500.0)).is_none());
        assert_eq!(xs(&annotations), vec![0.0]);
    }

    #[test]
    fn moving_records_from_and_to_and_round_trips() {
        let mut annotations = Annotations::default();
        annotations.push(shape(100.0));
        assert_eq!(annotations.selected(), Some(0));

        let before = annotations.shapes()[0].clone();
        annotations.replace(0, before.translated(2.0, 0.0));
        let edit = annotations
            .record_move(0, before)
            .expect("位移变化应记录编辑");

        annotations.revert(&edit);
        assert_eq!(annotations.shapes()[0].points[0].0, 100.0);
        annotations.apply(&edit);
        assert_eq!(annotations.shapes()[0].points[0].0, 102.0);
    }

    #[test]
    fn moving_without_displacement_records_nothing() {
        let mut annotations = Annotations::default();
        annotations.push(shape(100.0));
        let before = annotations.shapes()[0].clone();
        assert!(annotations.record_move(0, before).is_none());
    }

    #[test]
    fn clicking_selects_the_topmost_annotation_or_clears() {
        let mut annotations = Annotations::default();
        annotations.push(shape(0.0));
        annotations.push(shape(100.0));

        assert!(annotations.select_at((100.0, 0.0)));
        assert_eq!(annotations.selected(), Some(1));
        assert!(!annotations.select_at((500.0, 500.0)));
        assert_eq!(annotations.selected(), None);
    }
}
