//! 标注数据模型与离屏光栅化入口。
//!
//! - `raster`：距离场描边、箭头头部、马赛克块平均
//! - `text`：系统字体加载、字形度量、文字绘制与文本转图片

mod raster;
mod text;

pub use text::text_to_image;

use image::{imageops, RgbaImage};

pub const MOSAIC_BLOCK: u32 = 14;

/// 预览（`snip/canvas.rs`）与离屏光栅化（本模块）必须使用同一组几何参数，
/// 否则同一笔在屏幕和导出结果里会粗细/角度不一致。
pub const ARROW_HEAD_WIDTH_FACTOR: f32 = 3.2;
pub const ARROW_HEAD_MIN_LEN: f32 = 10.0;
pub const ARROW_HEAD_ANGLE: f32 = 0.5;
pub const MARKER_WIDTH_FACTOR: f32 = 5.0;
pub const MARKER_ALPHA: u8 = 80;
pub const MOSAIC_DIAMETER_FACTOR: f32 = 6.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tool {
    Rect,
    Ellipse,
    Line,
    Arrow,
    Pencil,
    Marker,
    Mosaic,
    Text,
    Eraser,
}

impl Tool {
    pub fn label(self) -> &'static str {
        match self {
            Tool::Rect => "矩形",
            Tool::Ellipse => "椭圆",
            Tool::Line => "直线",
            Tool::Arrow => "箭头",
            Tool::Pencil => "铅笔",
            Tool::Marker => "荧光笔",
            Tool::Mosaic => "马赛克",
            Tool::Text => "文字",
            Tool::Eraser => "橡皮",
        }
    }

    pub fn all() -> [Tool; 9] {
        [
            Tool::Rect,
            Tool::Ellipse,
            Tool::Line,
            Tool::Arrow,
            Tool::Pencil,
            Tool::Marker,
            Tool::Mosaic,
            Tool::Text,
            Tool::Eraser,
        ]
    }
}

#[derive(Clone, Debug)]
pub struct Shape {
    pub tool: Tool,
    pub points: Vec<(f32, f32)>,
    pub color: [u8; 4],
    pub width: f32,
    pub text: String,
    pub font_size: f32,
}

impl Shape {
    pub fn new(tool: Tool, start: (f32, f32), color: [u8; 4], width: f32) -> Self {
        Self {
            tool,
            points: vec![start],
            color,
            width,
            text: String::new(),
            font_size: 22.0,
        }
    }

    /// 平移所有点，用于把整屏坐标的标注映射到裁剪区域的局部坐标。
    pub fn translated(&self, dx: f32, dy: f32) -> Self {
        let mut shifted = self.clone();
        for point in &mut shifted.points {
            point.0 += dx;
            point.1 += dy;
        }
        shifted
    }

    /// 把 `original` 平移 `(dx, dy)` 写入自身，复用已有的点集容量。
    ///
    /// 拖动标注时每帧都要重写同一个形状；`translated()` 每次都会 clone 点集与
    /// 文本，长笔迹拖动时每帧一次分配。这里只覆盖标量并按原有点数扩展点集，
    /// 文本内容不变时不做任何分配。调用方负责保证 `original` 与自身是同一形状。
    pub fn set_translated_from(&mut self, original: &Shape, dx: f32, dy: f32) {
        self.tool = original.tool;
        self.color = original.color;
        self.width = original.width;
        self.font_size = original.font_size;
        if self.text != original.text {
            self.text.clone_from(&original.text);
        }
        self.points.clear();
        let missing = original.points.len().saturating_sub(self.points.capacity());
        self.points.reserve(missing);
        self.points
            .extend(original.points.iter().map(|(x, y)| (x + dx, y + dy)));
    }

    /// 笔迹半径：`bounds()`/命中判定必须覆盖实际画出来的半笔宽。
    ///
    /// 普通工具按 `width` 描边（半径 `width / 2`），但荧光笔与马赛克在渲染时
    /// 分别把笔宽放大到 `MARKER_WIDTH_FACTOR` / `MOSAIC_DIAMETER_FACTOR`
    /// （见 `render_into`），若仍按 `width` 外扩，边缘可见笔迹就点不中、
    /// 橡皮也删不掉（SNP-4）。
    fn stroke_radius(&self) -> f32 {
        match self.tool {
            Tool::Marker => self.width * MARKER_WIDTH_FACTOR / 2.0,
            Tool::Mosaic => self.width * MOSAIC_DIAMETER_FACTOR / 2.0,
            _ => self.width / 2.0,
        }
    }

    /// 原始点集的包围盒（不含笔宽/文字外扩）。
    ///
    /// 判断「用户到底拖了没有」必须用它：`bounds()` 会加一个笔宽，
    /// 任何单击都会差出好几个像素，用它判定拖拽会恒为真（SNP-12）。
    pub fn raw_bounds(&self) -> Option<(f32, f32, f32, f32)> {
        let mut min = (f32::MAX, f32::MAX);
        let mut max = (f32::MIN, f32::MIN);
        for (x, y) in &self.points {
            min.0 = min.0.min(*x);
            min.1 = min.1.min(*y);
            max.0 = max.0.max(*x);
            max.1 = max.1.max(*y);
        }
        (min.0 <= max.0).then_some((min.0, min.1, max.0, max.1))
    }

    pub fn bounds(&self) -> (f32, f32, f32, f32) {
        if self.tool == Tool::Text {
            return text::text_bounds(self);
        }
        // 半笔宽之外再留 4px 余量：命中区要略大于可见笔迹，边缘才点得中，
        // 但又不能大到把相邻的空白也吞进去。
        let pad = self.stroke_radius() + 4.0;
        let (x0, y0, x1, y1) = self
            .raw_bounds()
            .unwrap_or((f32::MAX, f32::MAX, f32::MIN, f32::MIN));
        (x0 - pad, y0 - pad, x1 + pad, y1 + pad)
    }

    pub fn hits(&self, px: (f32, f32)) -> bool {
        let (x0, y0, x1, y1) = self.bounds();
        px.0 >= x0 && px.0 <= x1 && px.1 >= y0 && px.1 <= y1
    }
}

/// 只光栅化 `rect` 区域：先裁出底图，再把标注平移到裁剪坐标系。
///
/// 导出通常只有几百像素，没必要为了裁剪先克隆一整张虚拟屏
/// （4K 双屏 RGBA 约 66MB），这也是导出延迟的主要来源。
pub fn render_region(base: &RgbaImage, shapes: &[Shape], rect: (u32, u32, u32, u32)) -> RgbaImage {
    let (x, y, width, height) = rect;
    let crop = imageops::crop_imm(base, x, y, width, height).to_image();
    // 只保留与导出区域相交的标注：画布外的大量形状不该被克隆、平移、排版
    // （小选区导出在整屏截图叠加大量标注时尤其明显，L14）。
    let (x0, y0) = (x as f32, y as f32);
    let (x1, y1) = ((x + width) as f32, (y + height) as f32);
    let visible: Vec<&Shape> = shapes
        .iter()
        .filter(|shape| {
            let (sx0, sy0, sx1, sy1) = shape.bounds();
            sx0 < x1 && sx1 > x0 && sy0 < y1 && sy1 > y0
        })
        .collect();
    let local: Vec<Shape> = visible
        .iter()
        .map(|shape| shape.translated(-x0, -y0))
        .collect();
    // 马赛克必须从「未标注的底图」采样，因此只有真的存在马赛克标注时
    // 才需要保留一份未修改的裁剪副本；否则多克隆一次整块选区纯属浪费。
    if visible.iter().any(|shape| shape.tool == Tool::Mosaic) {
        render_into(crop.clone(), &local, Some(&crop))
    } else {
        render_into(crop, &local, None)
    }
}

fn render_into(
    mut img: RgbaImage,
    shapes: &[Shape],
    mosaic_src: Option<&RgbaImage>,
) -> RgbaImage {
    for shape in shapes {
        match shape.tool {
            Tool::Rect => raster::stroke_rect(
                &mut img,
                shape.points[0],
                *shape.points.last().unwrap(),
                shape.color,
                shape.width,
            ),
            Tool::Ellipse => raster::stroke_ellipse(
                &mut img,
                shape.points[0],
                *shape.points.last().unwrap(),
                shape.color,
                shape.width,
            ),
            Tool::Line => {
                raster::stroke_polyline(&mut img, &shape.points, shape.color, shape.width, true)
            }
            Tool::Arrow => {
                let tip = *shape.points.last().unwrap();
                raster::stroke_polyline(&mut img, &shape.points, shape.color, shape.width, true);
                raster::arrow_head(&mut img, shape.points[0], tip, shape.color, shape.width);
            }
            Tool::Pencil => {
                raster::stroke_polyline(&mut img, &shape.points, shape.color, shape.width, true)
            }
            Tool::Marker => {
                let mut c = shape.color;
                c[3] = MARKER_ALPHA; // highlighter: translucent band, matching the preview
                raster::stroke_polyline(
                    &mut img,
                    &shape.points,
                    c,
                    shape.width * MARKER_WIDTH_FACTOR,
                    false,
                );
            }
            Tool::Mosaic => raster::mosaic_stroke(
                &mut img,
                mosaic_src.expect("有马赛克标注时必须提供未标注的底图"),
                &shape.points,
                shape.width * MOSAIC_DIAMETER_FACTOR,
                // 与预览的 `pixelated(..., MOSAIC_BLOCK)` 共用同一个块大小。
                MOSAIC_BLOCK,
            ),
            Tool::Text => text::draw_text(&mut img, shape),
            Tool::Eraser => {}
        }
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    #[test]
    fn set_translated_from_matches_translated_without_accumulating() {
        // L5：拖动用原地重算替代整份 clone，结果必须与 `translated()` 一致。
        let mut original = Shape::new(Tool::Pencil, (1.0, 2.0), [1, 2, 3, 4], 3.0);
        original.points.push((4.0, 6.0));
        original.points.push((8.0, 9.0));
        original.text = "文字".to_string();

        let expected = original.translated(5.0, -1.5);
        let mut target = original.clone();
        target.set_translated_from(&original, 5.0, -1.5);
        assert_eq!(target.points, expected.points);
        assert_eq!(target.text, expected.text);
        assert_eq!(target.tool, expected.tool);
        assert_eq!(target.width, expected.width);

        // 连续拖动从 original 重算，点集不能累加。
        target.set_translated_from(&original, 0.0, 0.0);
        assert_eq!(target.points, original.points);
        assert_eq!(target.points.len(), 3);
    }

    #[test]
    fn shapes_outside_the_export_rect_do_not_change_the_result() {
        // L14：导出只光栅化与 rect 相交的标注；画布外的形状必须完全等价于没有它。
        let base = white(40, 40);
        let outside = {
            let mut shape = Shape::new(Tool::Rect, (200.0, 200.0), [255, 0, 0, 255], 6.0);
            shape.points.push((260.0, 260.0));
            shape
        };
        let without = render_region(&base, &[], (10, 10, 20, 20));
        let with_outside = render_region(&base, &[outside], (10, 10, 20, 20));
        assert_eq!(without.into_raw(), with_outside.into_raw());
    }

    fn white(w: u32, h: u32) -> RgbaImage {
        RgbaImage::from_pixel(w, h, Rgba([255, 255, 255, 255]))
    }

    /// 整屏渲染 = 渲染整个区域；测试沿用这个更直观的入口。
    fn render(base: &RgbaImage, shapes: &[Shape]) -> RgbaImage {
        render_region(base, shapes, (0, 0, base.width(), base.height()))
    }

    #[test]
    fn rectangle_stroke_draws_border_only() {
        let img = white(60, 60);
        let mut shape = Shape::new(Tool::Rect, (10.0, 10.0), [255, 0, 0, 255], 3.0);
        shape.points.push((50.0, 50.0));
        let out = render(&img, &[shape]);
        assert!(out.get_pixel(30, 30)[1] > 200, "interior must stay white");
        let edge = out.get_pixel(10, 30);
        assert!(edge[0] > 200 && edge[1] < 80, "left edge must be red");
    }

    #[test]
    fn mosaic_brushes_the_dragged_area() {
        let mut img = white(64, 64);
        for y in 10..54 {
            for x in 10..54 {
                *img.get_pixel_mut(x, y) = Rgba([0, 0, 0, 255]);
            }
        }
        let mut shape = Shape::new(Tool::Mosaic, (16.0, 32.0), [0, 0, 0, 255], 6.0);
        shape.points.push((48.0, 32.0));
        let out = render(&img, &[shape]);
        // Block (18..27, 27..36) lies fully inside the black square.
        let on = out.get_pixel(20, 30);
        assert!(on[0] < 60, "mosaic must cover the dragged path, got {on:?}");
        let off = out.get_pixel(20, 58);
        assert!(
            off[0] > 240,
            "outside the brush must stay untouched, got {off:?}"
        );
    }

    #[test]
    fn chinese_text_renders() {
        if crate::font::cjk_font().is_none() {
            return;
        }
        let img = white(240, 60);
        let mut shape = Shape::new(Tool::Text, (5.0, 5.0), [0, 0, 0, 255], 2.0);
        shape.text = "矩形标注".into();
        shape.font_size = 32.0;
        let out = render(&img, &[shape]);
        let dark = out.pixels().filter(|p| p[0] < 128).count();
        assert!(dark > 100, "expected CJK glyph pixels, got {dark}");
    }

    #[test]
    fn marker_is_translucent() {
        let img = white(80, 40);
        let mut shape = Shape::new(Tool::Marker, (10.0, 20.0), [255, 0, 0, 255], 4.0);
        shape.points.push((70.0, 20.0));
        let out = render(&img, &[shape]);
        let px = out.get_pixel(40, 20);
        // ~39% red over white: still bright, but clearly not pure red.
        assert!(px[0] > 200, "red channel should stay bright, got {px:?}");
        assert!(px[1] > 100, "marker must be translucent, got {px:?}");
        assert!(px[1] < 240, "marker must tint the background, got {px:?}");
    }

    #[test]
    fn eraser_shape_changes_nothing() {
        let img = white(20, 20);
        let mut shape = Shape::new(Tool::Eraser, (5.0, 5.0), [255, 0, 0, 255], 4.0);
        shape.points.push((10.0, 10.0));
        let out = render(&img, &[shape]);
        assert_eq!(out.as_raw(), img.as_raw());
    }

    #[test]
    fn marker_hit_box_covers_the_visible_band() {
        let mut shape = Shape::new(Tool::Marker, (10.0, 20.0), [255, 0, 0, 255], 4.0);
        shape.points.push((70.0, 20.0));
        // 荧光笔带宽 = width × 5 = 20，可见半宽 10；命中区还多留 4px。
        // (40, 29) 落在可见笔迹内，旧的 `width + 4` pad 只有 8，点不中。
        assert!(shape.hits((40.0, 29.0)), "荧光笔外缘必须可命中");
        assert!(shape.hits((40.0, 7.0)), "外缘 + 余量仍应可命中");
        assert!(!shape.hits((40.0, 39.0)), "远离笔迹的点不能算命中");
    }

    #[test]
    fn mosaic_hit_box_covers_the_round_brush() {
        let mut shape = Shape::new(Tool::Mosaic, (16.0, 32.0), [0, 0, 0, 255], 6.0);
        shape.points.push((48.0, 32.0));
        // 马赛克圆刷直径 = width × 6 = 36，半径 18；(30, 49) 距笔迹 17。
        assert!(shape.hits((30.0, 49.0)), "马赛克圆刷外缘必须可命中");
        assert!(shape.hits((30.0, 53.0)), "外缘 + 余量仍应可命中");
        assert!(!shape.hits((30.0, 60.0)), "圆刷之外不能算命中");
    }

    #[test]
    fn plain_shapes_still_hit_their_stroke_and_interior() {
        let mut rect = Shape::new(Tool::Rect, (10.0, 10.0), [255, 0, 0, 255], 3.0);
        rect.points.push((50.0, 50.0));
        assert!(rect.hits((10.0, 30.0)), "矩形左边必须可命中");
        assert!(rect.hits((30.0, 30.0)), "矩形内部仍按整体命中");
        assert!(!rect.hits((30.0, 200.0)));

        let mut arrow = Shape::new(Tool::Arrow, (10.0, 10.0), [255, 0, 0, 255], 3.0);
        arrow.points.push((60.0, 60.0));
        assert!(arrow.hits((35.0, 35.0)), "箭头中段必须可命中");
        assert!(!arrow.hits((100.0, 100.0)));
    }

    #[test]
    fn raw_bounds_exclude_the_stroke_padding() {
        let mut shape = Shape::new(Tool::Rect, (10.0, 20.0), [255, 0, 0, 255], 10.0);
        shape.points.push((40.0, 50.0));
        assert_eq!(shape.raw_bounds(), Some((10.0, 20.0, 40.0, 50.0)));
        let (x0, y0, x1, y1) = shape.bounds();
        assert!(x0 < 10.0 && y0 < 20.0 && x1 > 40.0 && y1 > 50.0);

        // 空点集没有包围盒，调用方必须显式处理。
        let empty = Shape {
            points: Vec::new(),
            ..Shape::new(Tool::Rect, (0.0, 0.0), [0, 0, 0, 255], 3.0)
        };
        assert_eq!(empty.raw_bounds(), None);
    }

    #[test]
    fn text_bounds_follow_real_glyph_advances() {
        let mut shape = Shape::new(Tool::Text, (10.0, 20.0), [0, 0, 0, 255], 2.0);
        shape.text = "iiii".into();
        let narrow = shape.bounds();
        shape.text = "WWWW".into();
        let wide = shape.bounds();
        assert!(
            (wide.2 - wide.0) > (narrow.2 - narrow.0),
            "宽字符必须比窄字符占更宽：{narrow:?} vs {wide:?}"
        );
        assert!(narrow.2 > 10.0 && narrow.3 > 20.0);
    }

    #[test]
    fn render_region_matches_the_same_crop_of_a_full_render() {
        let base = white(80, 60);
        let mut rect = Shape::new(Tool::Rect, (10.0, 10.0), [255, 0, 0, 255], 3.0);
        rect.points.push((70.0, 50.0));
        let mut text = Shape::new(Tool::Text, (20.0, 20.0), [0, 0, 0, 255], 2.0);
        text.text = "ab".into();

        let full = render(&base, &[rect.clone(), text.clone()]);
        let region = render_region(&base, &[rect, text], (5, 5, 40, 30));
        let expected = imageops::crop_imm(&full, 5, 5, 40, 30).to_image();
        assert_eq!(region.as_raw(), expected.as_raw());
    }
}
