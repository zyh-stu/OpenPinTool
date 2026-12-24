//! 导出：把选区内的标注光栅化并构造 `Outcome`。

use crate::capture::Screen;
use crate::model;

use super::region::RegionShape;
use super::selection::Selection;
use super::{Action, Annotations, Outcome};

/// 只光栅化选区本身，返回最终导出结果；选区为空/越界时返回 `None`。
///
/// `region` 是不规则形状（多块/带洞）；`None` 时选区就是纯矩形，输出与旧版
/// 逐字节一致。带形状时先按 bbox 渲染（`Outcome` 的语义不变），再把形状外的
/// 像素 alpha 置 0 —— 洞是真正的透明洞，不是盖一层白。
pub(super) fn build(
    screen: &Screen,
    selection: Selection,
    region: Option<&RegionShape>,
    annotations: &Annotations,
    action: Action,
    explicit: bool,
    base_image: Option<String>,
) -> Option<Outcome> {
    let iw = screen.image.width() as f32;
    let ih = screen.image.height() as f32;
    let (cx0, cy0, cw, ch) = selection.pixel_rect(iw, ih)?;

    if crate::config::debug_enabled() {
        eprintln!(
            "annotations: {} selected={:?}",
            annotations.shapes().len(),
            annotations.selected()
        );
        for shape in annotations.shapes() {
            if let Some(first) = shape.points.first() {
                eprintln!("  {:?} start=({:.0},{:.0})", shape.tool, first.0, first.1);
            }
        }
    }

    // 不必为了一张 200×100 的结果克隆并绘制整张虚拟屏。
    let mut image = model::render_region(&screen.image, annotations.shapes(), (cx0, cy0, cw, ch));
    if let Some(shape) = region {
        clear_outside(&mut image, shape, (cx0 as i32, cy0 as i32));
    }
    let canvas = screen.image.dimensions();
    Some(Outcome {
        image,
        base: screen.image.clone(),
        base_origin: (screen.x, screen.y),
        base_image,
        canvas,
        action,
        explicit,
        x: screen.x + cx0 as i32,
        y: screen.y + cy0 as i32,
        image_x: cx0 as i32,
        image_y: cy0 as i32,
        region: region
            .filter(|shape| !shape.is_single_rect())
            .map(RegionShape::encode),
        scroll: false,
        screen_height_px: screen.image.height(),
        save_path: None,
    })
}

/// 把形状之外的像素 alpha 置 0（真透明洞）。
///
/// 逐行处理：同一行的覆盖区间先合并，再清区间外的像素。相比逐像素查表，
/// 选区内像素一个都不会被读改写（1:1 语义与逐字节一致都靠这一点）。
fn clear_outside(image: &mut image::RgbaImage, shape: &RegionShape, origin: (i32, i32)) {
    let width = image.width() as i32;
    let height = image.height() as i32;
    // 复用同一个 span 缓冲：每行只重算「哪些块覆盖这一行」，不再每行分配并
    // 排序一个新 Vec（L18）。
    let mut spans: Vec<(i32, i32)> = Vec::new();
    for y in 0..height {
        shape.row_spans_into(origin.1 + y, &mut spans);
        let mut cursor = 0;
        for (x0, x1) in spans.iter().copied() {
            let x0 = (x0 - origin.0).clamp(0, width);
            let x1 = (x1 - origin.0).clamp(0, width);
            wipe(image, y as u32, cursor, x0);
            cursor = cursor.max(x1);
        }
        wipe(image, y as u32, cursor, width);
    }
}

/// 把一行里的 `[x0, x1)` 清零（只动 alpha，颜色值无所谓，反正不可见）。
fn wipe(image: &mut image::RgbaImage, y: u32, x0: i32, x1: i32) {
    let width = image.width() as i32;
    let x0 = x0.clamp(0, width);
    let x1 = x1.clamp(x0, width);
    if x0 >= x1 {
        return;
    }
    let row = y as usize * width as usize;
    let start = (row + x0 as usize) * 4;
    let end = (row + x1 as usize) * 4;
    // 按像素步长批量写：逐像素 get_pixel_mut 带边界检查，4K 一屏要多花几十 ms。
    for pixel in image.as_mut()[start..end].chunks_exact_mut(4) {
        pixel[3] = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::super::region::RectI;
    use super::*;
    use image::{Rgba, RgbaImage};

    fn screen() -> Screen {
        Screen {
            image: std::sync::Arc::new(RgbaImage::from_pixel(120, 80, Rgba([10, 20, 30, 255]))),
            x: -10,
            y: 20,
            scale: 2.0,
        }
    }

    #[test]
    fn whole_image_keeps_origin_and_canvas_for_tall_results() {
        let screen = screen();
        let selection = Selection {
            x0: 0.0,
            y0: 0.0,
            x1: 120.0,
            y1: 80.0,
        };
        let outcome = build(
            &screen,
            selection,
            None,
            &Annotations::default(),
            Action::Copy,
            true,
            None,
        )
        .unwrap();

        assert_eq!(outcome.image.dimensions(), (120, 80));
        assert_eq!((outcome.x, outcome.y), (-10, 20));
        assert_eq!((outcome.image_x, outcome.image_y), (0, 0));
        assert_eq!(outcome.canvas, (120, 80));
        assert_eq!(outcome.base_origin, (-10, 20));
        assert!(!outcome.scroll);
        assert!(outcome.region.is_none(), "纯矩形不带形状");
        assert_eq!(outcome.screen_height_px, 80);
    }

    #[test]
    fn crop_outcome_uses_the_selection_origin() {
        let screen = screen();
        let selection = Selection {
            x0: 10.2,
            y0: 10.2,
            x1: 20.8,
            y1: 20.8,
        };
        let outcome = build(
            &screen,
            selection,
            None,
            &Annotations::default(),
            Action::Pin,
            false,
            None,
        )
        .unwrap();

        assert_eq!(outcome.image.dimensions(), (11, 11));
        assert_eq!((outcome.x, outcome.y), (0, 30));
        assert_eq!((outcome.image_x, outcome.image_y), (10, 10));
        assert_eq!(outcome.canvas, (120, 80));
        assert_eq!(outcome.action, Action::Pin);
        assert!(!outcome.explicit);
        assert_eq!(outcome.screen_height_px, 80);
    }

    /// 取一块 60×40 的选区，从中心挖掉 20×20。
    fn holed(selection: Selection) -> RegionShape {
        let shape = RegionShape::from_selection(selection, 120, 80).unwrap();
        shape.subtract_rect(RectI::new(20, 20, 20, 20)).unwrap()
    }

    #[test]
    fn hole_is_a_real_transparent_hole() {
        let screen = screen();
        let selection = Selection {
            x0: 10.0,
            y0: 10.0,
            x1: 70.0,
            y1: 50.0,
        };
        let shape = holed(selection);
        let outcome = build(
            &screen,
            selection,
            Some(&shape),
            &Annotations::default(),
            Action::Copy,
            true,
            None,
        )
        .unwrap();

        // 尺寸仍是 bbox：洞不改变导出画布，贴图位置/历史换算逻辑才能保持不变。
        assert_eq!(outcome.image.dimensions(), (60, 40));
        assert_eq!((outcome.image_x, outcome.image_y), (10, 10));
        // 洞在图像局部坐标 (10..30, 10..30)：alpha 归零。
        assert_eq!(outcome.image.get_pixel(15, 15)[3], 0);
        assert_eq!(outcome.image.get_pixel(10, 10)[3], 0);
        assert_eq!(outcome.image.get_pixel(29, 29)[3], 0);
        // 洞外的像素逐字节不变（颜色和 alpha 都要保持）。
        assert_eq!(outcome.image.get_pixel(5, 5), &Rgba([10, 20, 30, 255]));
        assert_eq!(outcome.image.get_pixel(35, 35), &Rgba([10, 20, 30, 255]));
        // 形状按底图像素（绝对坐标）记录，回放时与 x/y/w/h 同一坐标系。
        assert_eq!(
            outcome.region,
            Some(vec![
                [10, 10, 60, 10],
                [10, 20, 10, 20],
                [40, 20, 30, 20],
                [10, 40, 60, 10]
            ])
        );
    }

    #[test]
    fn two_disjoint_blocks_leave_the_gap_transparent() {
        let screen = screen();
        let selection = Selection {
            x0: 0.0,
            y0: 0.0,
            x1: 100.0,
            y1: 40.0,
        };
        // 左块 [0,0,20,40]，右块 [60,0,20,40]：中间 40px 是空的。
        let left = RegionShape::from_selection(
            Selection {
                x0: 0.0,
                y0: 0.0,
                x1: 20.0,
                y1: 40.0,
            },
            120,
            80,
        )
        .unwrap();
        let shape = left.union_rect(RectI::new(60, 0, 20, 40)).unwrap();
        let outcome = build(
            &screen,
            selection,
            Some(&shape),
            &Annotations::default(),
            Action::Copy,
            true,
            None,
        )
        .unwrap();

        assert_eq!(outcome.image.dimensions(), (100, 40));
        assert_eq!(outcome.image.get_pixel(10, 20)[3], 255);
        assert_eq!(outcome.image.get_pixel(40, 20)[3], 0, "两块的间隙必须透明");
        assert_eq!(outcome.image.get_pixel(70, 20)[3], 255);
    }

    #[test]
    fn plain_rect_export_is_byte_identical_to_the_maskless_path() {
        let screen = screen();
        let selection = Selection {
            x0: 10.0,
            y0: 10.0,
            x1: 70.0,
            y1: 50.0,
        };
        let shape = RegionShape::from_selection(selection, 120, 80).unwrap();
        let with_none = build(
            &screen,
            selection,
            None,
            &Annotations::default(),
            Action::Copy,
            true,
            None,
        )
        .unwrap();
        let with_shape = build(
            &screen,
            selection,
            Some(&shape),
            &Annotations::default(),
            Action::Copy,
            true,
            None,
        )
        .unwrap();
        assert_eq!(with_none.image.as_raw(), with_shape.image.as_raw());
        // 单一矩形不会被记成形状，历史里继续走纯矩形路径。
        assert!(with_shape.region.is_none());
    }
}
