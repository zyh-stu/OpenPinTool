//! 选区几何：拖拽构造、边缘命中、缩放/平移、方向键微调与裁剪取整。
//!
//! 这里只做纯计算，不碰 egui 状态机，因此可以完整单测。

use eframe::egui;

/// 选区的边/角命中结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Edges {
    pub(crate) left: bool,
    pub(crate) right: bool,
    pub(crate) top: bool,
    pub(crate) bottom: bool,
}

impl Edges {
    fn any(self) -> bool {
        self.left || self.right || self.top || self.bottom
    }

    fn horizontal(self) -> bool {
        self.left || self.right
    }

    fn vertical(self) -> bool {
        self.top || self.bottom
    }

    pub(crate) fn cursor(self) -> egui::CursorIcon {
        match (self.horizontal(), self.vertical()) {
            // 对角光标要跟着「哪两条边」走：左上/右下在同一条主对角线上，
            // 右上/左下是另一条。恒返回 NwSe 会让后一组箭头方向指反（SNP-8）。
            (true, true) => {
                if (self.left && self.top) || (self.right && self.bottom) {
                    egui::CursorIcon::ResizeNwSe
                } else {
                    egui::CursorIcon::ResizeNeSw
                }
            }
            (true, false) => egui::CursorIcon::ResizeHorizontal,
            (false, true) => egui::CursorIcon::ResizeVertical,
            (false, false) => egui::CursorIcon::Default,
        }
    }
}

/// 选区拖拽的三种模式。
#[derive(Clone, Copy, Debug)]
pub(crate) enum SelectionDrag {
    /// 重新拉一个选区。
    New { anchor: (f32, f32) },
    /// 按住 Space 整体移动现有选区。
    Move { grab: (f32, f32), start: Selection },
    /// 拖动边缘/角调整大小。
    Resize { edges: Edges, start: Selection },
}

/// 选区矩形（截图像素坐标）。
///
/// 用结构体替代裸 `(f32, f32, f32, f32)`：翻转拖拽时不必在每个调用点自己做
/// `min/max`，也不会把 `x0/y0/x1/y1` 的顺序写错；裁剪时的取整与夹取只有一处实现。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Selection {
    pub(crate) x0: f32,
    pub(crate) y0: f32,
    pub(crate) x1: f32,
    pub(crate) y1: f32,
}

impl Selection {
    /// 由一次拖拽的起点/当前点构造，允许任意方向。
    pub(crate) fn from_drag(anchor: (f32, f32), current: (f32, f32)) -> Self {
        Self {
            x0: anchor.0.min(current.0),
            y0: anchor.1.min(current.1),
            x1: anchor.0.max(current.0),
            y1: anchor.1.max(current.1),
        }
    }

    /// 归一化：保证 `x0 <= x1`、`y0 <= y1`。
    fn normalized(self) -> Self {
        Self {
            x0: self.x0.min(self.x1),
            y0: self.y0.min(self.y1),
            x1: self.x0.max(self.x1),
            y1: self.y0.max(self.y1),
        }
    }

    /// 命中边缘/角：返回需要拖动的边。`tolerance` 是命中宽度（截图像素）。
    ///
    /// 每条轴最多只返回一条边（离光标最近的那条），并且该轴尺寸不超过
    /// `2 × tolerance` 时整轴都不算边缘。否则窄选区（屏幕上不到 12pt）的
    /// 两条边会同时命中，一次单击就把选区拖成 1px、之后只能平移（SNP-1）。
    /// 两条**不同轴**的边仍可同时命中，角上的双向缩放不受影响。
    pub(crate) fn edge_hit(&self, p: (f32, f32), tolerance: f32) -> Option<Edges> {
        let inside_x = p.0 >= self.x0 - tolerance && p.0 <= self.x1 + tolerance;
        let inside_y = p.1 >= self.y0 - tolerance && p.1 <= self.y1 + tolerance;
        if !inside_x || !inside_y {
            return None;
        }
        // `tolerance <= 0` 时任何点都不该算边缘，先挡掉，避免两条边都判定为真。
        let mut edges = Edges::default();
        if tolerance > 0.0 {
            if self.x1 - self.x0 > 2.0 * tolerance {
                let left = p.0 - self.x0;
                let right = self.x1 - p.0;
                // 相等时取左边（结果稳定，两轴判定的互不干扰）。
                if left <= right && left <= tolerance {
                    edges.left = true;
                } else if right < left && right <= tolerance {
                    edges.right = true;
                }
            }
            if self.y1 - self.y0 > 2.0 * tolerance {
                let top = p.1 - self.y0;
                let bottom = self.y1 - p.1;
                if top <= bottom && top <= tolerance {
                    edges.top = true;
                } else if bottom < top && bottom <= tolerance {
                    edges.bottom = true;
                }
            }
        }
        edges.any().then_some(edges)
    }

    /// 把被拖动的边移动到 `p`，并夹在图像范围内；保持至少 1px。
    pub(crate) fn resized_to(self, edges: Edges, p: (f32, f32), width: f32, height: f32) -> Self {
        let mut next = self.normalized();
        if edges.left {
            next.x0 = p.0;
        }
        if edges.right {
            next.x1 = p.0;
        }
        if edges.top {
            next.y0 = p.1;
        }
        if edges.bottom {
            next.y1 = p.1;
        }
        next = next.normalized();
        next.x0 = next.x0.clamp(0.0, (width - 1.0).max(0.0));
        next.y0 = next.y0.clamp(0.0, (height - 1.0).max(0.0));
        next.x1 = next.x1.clamp(next.x0 + 1.0, width.max(1.0));
        next.y1 = next.y1.clamp(next.y0 + 1.0, height.max(1.0));
        next
    }

    /// 整体平移并夹在图像范围内（保持尺寸）。
    pub(crate) fn moved_by(self, dx: f32, dy: f32, width: f32, height: f32) -> Self {
        let next = self.normalized();
        let w = (next.x1 - next.x0).min(width.max(1.0));
        let h = (next.y1 - next.y0).min(height.max(1.0));
        let x0 = (next.x0 + dx).clamp(0.0, (width - w).max(0.0));
        let y0 = (next.y0 + dy).clamp(0.0, (height - h).max(0.0));
        Self {
            x0,
            y0,
            x1: x0 + w,
            y1: y0 + h,
        }
    }

    /// 方向键：默认平移 1px；`grow` 向外扩 1px；`shrink` 向内收 1px。
    pub(crate) fn adjusted_by(
        self,
        dx: f32,
        dy: f32,
        grow: bool,
        shrink: bool,
        width: f32,
        height: f32,
    ) -> Self {
        let mut next = self.normalized();
        if grow || shrink {
            let delta = if grow { 1.0 } else { -1.0 };
            if dx < 0.0 {
                next.x0 -= delta;
            } else if dx > 0.0 {
                next.x1 += delta;
            }
            if dy < 0.0 {
                next.y0 -= delta;
            } else if dy > 0.0 {
                next.y1 += delta;
            }
            next.x0 = next.x0.clamp(0.0, (width - 1.0).max(0.0));
            next.y0 = next.y0.clamp(0.0, (height - 1.0).max(0.0));
            // 收缩不能把选区压成 0：至少保留 1px。
            next.x1 = next.x1.clamp(next.x0 + 1.0, width.max(1.0));
            next.y1 = next.y1.clamp(next.y0 + 1.0, height.max(1.0));
            next
        } else {
            next.moved_by(dx, dy, width, height)
        }
    }

    /// 命中：点是否在该选区内（截图像素坐标）。
    pub(crate) fn contains(&self, p: (f32, f32)) -> bool {
        p.0 >= self.x0 && p.0 <= self.x1 && p.1 >= self.y0 && p.1 <= self.y1
    }

    /// 夹到图像范围内并归一化；完全落在画面外时返回 `None`。
    pub(crate) fn clamped(self, width: f32, height: f32) -> Option<Self> {
        let selection = Self {
            x0: self.x0.min(self.x1).clamp(0.0, width),
            y0: self.y0.min(self.y1).clamp(0.0, height),
            x1: self.x0.max(self.x1).clamp(0.0, width),
            y1: self.y0.max(self.y1).clamp(0.0, height),
        };
        (selection.x1 > selection.x0 && selection.y1 > selection.y0).then_some(selection)
    }

    /// 拖拽选区是否太窄，不足以进入标注阶段。
    pub(crate) fn is_too_small(&self) -> bool {
        self.x1 - self.x0 < 4.0 || self.y1 - self.y0 < 4.0
    }

    /// 转成裁剪用的整数像素矩形：向外取整，保证标注不被裁掉半个像素。
    pub(crate) fn pixel_rect(&self, width: f32, height: f32) -> Option<(u32, u32, u32, u32)> {
        let selection = self.clamped(width, height)?;
        let x0 = selection.x0.floor() as u32;
        let y0 = selection.y0.floor() as u32;
        let x1 = selection.x1.ceil().clamp(0.0, width) as u32;
        let y1 = selection.y1.ceil().clamp(0.0, height) as u32;
        (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_normalizes_both_drag_directions() {
        let forward = Selection::from_drag((10.0, 20.0), (100.0, 80.0));
        let backward = Selection::from_drag((100.0, 80.0), (10.0, 20.0));
        assert_eq!(forward, backward);
        assert_eq!(forward.pixel_rect(200.0, 100.0), Some((10, 20, 90, 60)));
    }

    #[test]
    fn selection_is_clamped_to_the_image() {
        let selection = Selection::from_drag((-50.0, -20.0), (400.0, 300.0));
        assert_eq!(selection.pixel_rect(200.0, 100.0), Some((0, 0, 200, 100)));
    }

    #[test]
    fn selection_outside_the_image_is_rejected() {
        let selection = Selection::from_drag((500.0, 500.0), (600.0, 600.0));
        assert_eq!(selection.pixel_rect(200.0, 100.0), None);
        assert_eq!(selection.clamped(200.0, 100.0), None);
    }

    #[test]
    fn crop_rect_rounds_outward() {
        let selection = Selection::from_drag((10.2, 10.2), (20.8, 20.8));
        assert_eq!(selection.pixel_rect(100.0, 100.0), Some((10, 10, 11, 11)));
    }

    #[test]
    fn tiny_drag_is_not_a_selection() {
        assert!(Selection::from_drag((10.0, 10.0), (12.0, 40.0)).is_too_small());
        assert!(!Selection::from_drag((10.0, 10.0), (40.0, 40.0)).is_too_small());
    }

    #[test]
    fn edge_hit_detects_borders_and_corners() {
        let selection = Selection {
            x0: 10.0,
            y0: 20.0,
            x1: 110.0,
            y1: 80.0,
        };
        assert_eq!(
            selection.edge_hit((10.0, 50.0), 3.0),
            Some(Edges {
                left: true,
                right: false,
                top: false,
                bottom: false
            })
        );
        let corner = selection.edge_hit((111.0, 81.0), 3.0).unwrap();
        assert_eq!(
            corner,
            Edges {
                left: false,
                right: true,
                top: false,
                bottom: true
            },
            "角命中必须能同时返回两条不同轴的边"
        );
        // 内部与远处都不算边缘。
        assert!(selection.edge_hit((50.0, 50.0), 3.0).is_none());
        assert!(selection.edge_hit((0.0, 0.0), 3.0).is_none());
    }

    #[test]
    fn edge_hit_returns_only_the_nearest_edge_on_each_axis() {
        let selection = Selection {
            x0: 10.0,
            y0: 20.0,
            x1: 40.0,
            y1: 80.0,
        };
        // 宽 30 > 2×6：靠近左边只能命中左边，靠近右边只能命中右边。
        assert_eq!(
            selection.edge_hit((12.0, 50.0), 6.0),
            Some(Edges {
                left: true,
                ..Edges::default()
            })
        );
        assert_eq!(
            selection.edge_hit((38.0, 50.0), 6.0),
            Some(Edges {
                right: true,
                ..Edges::default()
            })
        );
        // 两条边不会被同一次命中同时返回。
        let edges = selection.edge_hit((10.0, 50.0), 6.0).unwrap();
        assert!(edges.left != edges.right, "同一轴不能同时命中两条边");
    }

    #[test]
    fn narrow_selection_ignores_both_edges_on_the_short_axis() {
        // 宽 10 < 2×6：左右两条边的命中带重叠，整轴都不算边缘。
        let selection = Selection {
            x0: 10.0,
            y0: 20.0,
            x1: 20.0,
            y1: 80.0,
        };
        assert!(selection.edge_hit((10.0, 50.0), 6.0).is_none());
        assert!(selection.edge_hit((20.0, 50.0), 6.0).is_none());
        assert!(selection.edge_hit((15.0, 50.0), 6.0).is_none());
        // 高 60 > 2×6：上下边仍然可以命中（另一条轴不受影响）。
        assert_eq!(
            selection.edge_hit((15.0, 21.0), 6.0),
            Some(Edges {
                top: true,
                ..Edges::default()
            })
        );
    }

    #[test]
    fn axis_exactly_twice_the_tolerance_has_no_edge() {
        // 尺寸恰好等于 2×tolerance 时两条边在中心点相接，仍按「窄」处理，
        // 避免中心单击被当成拖动某一条边。
        let selection = Selection {
            x0: 10.0,
            y0: 20.0,
            x1: 22.0,
            y1: 80.0,
        };
        assert!(selection.edge_hit((10.0, 50.0), 6.0).is_none());
        assert!(selection.edge_hit((22.0, 50.0), 6.0).is_none());
        assert!(selection.edge_hit((16.0, 50.0), 6.0).is_none());
        // 只比阈值宽 1px 就恢复单边命中，行为在边界处是连续的。
        let wider = Selection {
            x1: 22.5,
            ..selection
        };
        assert_eq!(
            wider.edge_hit((10.0, 50.0), 6.0),
            Some(Edges {
                left: true,
                ..Edges::default()
            })
        );
    }

    #[test]
    fn corner_cursor_follows_the_diagonal_direction() {
        let nw_se = Edges {
            left: true,
            right: false,
            top: true,
            bottom: false,
        };
        let se = Edges {
            left: false,
            right: true,
            top: false,
            bottom: true,
        };
        let ne_sw = Edges {
            left: false,
            right: true,
            top: true,
            bottom: false,
        };
        let sw = Edges {
            left: true,
            right: false,
            top: false,
            bottom: true,
        };
        assert_eq!(nw_se.cursor(), egui::CursorIcon::ResizeNwSe);
        assert_eq!(se.cursor(), egui::CursorIcon::ResizeNwSe);
        assert_eq!(ne_sw.cursor(), egui::CursorIcon::ResizeNeSw);
        assert_eq!(sw.cursor(), egui::CursorIcon::ResizeNeSw);
        assert_eq!(
            Edges {
                left: true,
                ..Edges::default()
            }
            .cursor(),
            egui::CursorIcon::ResizeHorizontal
        );
        assert_eq!(
            Edges {
                bottom: true,
                ..Edges::default()
            }
            .cursor(),
            egui::CursorIcon::ResizeVertical
        );
    }

    #[test]
    fn resizing_moves_only_the_grabbed_edges() {
        let selection = Selection {
            x0: 10.0,
            y0: 10.0,
            x1: 100.0,
            y1: 80.0,
        };
        let edges = Edges {
            left: true,
            right: false,
            top: false,
            bottom: true,
        };
        let next = selection.resized_to(edges, (20.0, 90.0), 200.0, 100.0);
        assert_eq!(
            next,
            Selection {
                x0: 20.0,
                y0: 10.0,
                x1: 100.0,
                y1: 90.0
            }
        );
    }

    #[test]
    fn selection_arrows_move_and_resize() {
        let selection = Selection {
            x0: 10.0,
            y0: 10.0,
            x1: 60.0,
            y1: 40.0,
        };
        // 默认平移 1px。
        assert_eq!(
            selection
                .adjusted_by(1.0, 0.0, false, false, 100.0, 100.0)
                .x0,
            11.0
        );
        // Ctrl/方向键：向外扩。
        assert_eq!(
            selection
                .adjusted_by(1.0, 0.0, true, false, 100.0, 100.0)
                .x1,
            61.0
        );
        // Shift/方向键：向内收。
        assert_eq!(
            selection
                .adjusted_by(-1.0, 0.0, false, true, 100.0, 100.0)
                .x0,
            11.0
        );
    }
}
