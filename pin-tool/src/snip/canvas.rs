//! 覆盖层的绘制原语：分块纹理、区域贴图、标注在 egui 上的绘制。
//!
//! 大图按 GPU `max_texture_side` 分块上传，避免 4K 截图超过纹理上限；
//! 标注绘制与离屏光栅化（`model.rs`）保持同一套几何参数。

use crate::model::{Shape, Tool};
use eframe::egui;
use egui::{Align2, Color32, FontId, Pos2, Rect, Stroke, TextureHandle, TextureOptions, Vec2};
use image::RgbaImage;

/// 一张上传到 GPU 的分块纹理。
pub(crate) struct Tile {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    tex: TextureHandle,
}

/// 按 `max` 边长把整张底图切成若干纹理。
pub(crate) fn build_tiles(
    ctx: &egui::Context,
    prefix: &str,
    img: &RgbaImage,
    max: u32,
    options: TextureOptions,
) -> Vec<Tile> {
    let max = max.max(64);
    let mut tiles = Vec::new();
    let mut y = 0;
    while y < img.height() {
        let h = max.min(img.height() - y);
        let mut x = 0;
        while x < img.width() {
            let w = max.min(img.width() - x);
            // 常见情况（4K 以内、GPU 上限 ≥ 图片边长）整图正好是一块：
            // 直接借用原图，省掉一次整图裁剪拷贝。像素内容不变。
            let sub: std::borrow::Cow<'_, RgbaImage> =
                if x == 0 && y == 0 && w == img.width() && h == img.height() {
                    std::borrow::Cow::Borrowed(img)
                } else {
                    std::borrow::Cow::Owned(crop_rows(img, x, y, w, h))
                };
            let color =
                egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], sub.as_raw());
            let tex = ctx.load_texture(format!("{prefix}-{x}-{y}"), color, options);
            tiles.push(Tile { x, y, w, h, tex });
            x += w;
        }
        y += h;
    }
    tiles
}

/// 按行拷贝矩形区域，结果与 `imageops::crop_imm(..).to_image()` 逐字节一致。
///
/// `crop_imm(...).to_image()` 内部是逐像素 `get_pixel/put_pixel`（4K 约 23ms），
/// 而这里只是 `memcpy` 级行拷贝（约 6ms）。分块上传是多屏/超宽图的必经路径，
/// 省下的时间直接体现在覆盖层首帧与马赛克纹理重建上。
pub(crate) fn crop_rows(img: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> RgbaImage {
    debug_assert!(x + w <= img.width() && y + h <= img.height());
    let src = img.as_raw();
    let src_stride = img.width() as usize * 4;
    let row_bytes = w as usize * 4;
    let mut out = vec![0u8; row_bytes * h as usize];
    for row in 0..h as usize {
        let from = (y as usize + row) * src_stride + x as usize * 4;
        out[row * row_bytes..(row + 1) * row_bytes].copy_from_slice(&src[from..from + row_bytes]);
    }
    RgbaImage::from_raw(w, h, out).expect("裁剪尺寸必须自洽")
}

/// 把分块图像的某个像素区域绘制到屏幕矩形。
pub(crate) fn draw_region(
    painter: &egui::Painter,
    tiles: &[Tile],
    src: (f32, f32, f32, f32),
    dst: Rect,
) {
    draw_region_tinted(painter, tiles, src, dst, Color32::WHITE);
}

/// 同 [`draw_region`]，但给纹理乘一个顶点色（tint）。
///
/// 用来把「压暗」合并进背景图的一次绘制：黑 alpha 110 叠在图上等于把像素
/// 乘 145/255，直接 tint 成灰 145 可以少一次全屏混合 pass，低配软件渲染下
/// 首帧和圈选拖动都能省接近一半的全屏填充。
pub(crate) fn draw_region_tinted(
    painter: &egui::Painter,
    tiles: &[Tile],
    src: (f32, f32, f32, f32),
    dst: Rect,
    tint: Color32,
) {
    let (sx0, sy0, sx1, sy1) = src;
    if sx1 <= sx0 || sy1 <= sy0 || dst.width() <= 0.0 || dst.height() <= 0.0 {
        return;
    }
    for tile in tiles {
        let ix0 = sx0.max(tile.x as f32);
        let iy0 = sy0.max(tile.y as f32);
        let ix1 = sx1.min((tile.x + tile.w) as f32);
        let iy1 = sy1.min((tile.y + tile.h) as f32);
        if ix1 <= ix0 || iy1 <= iy0 {
            continue;
        }
        let u0 = (ix0 - tile.x as f32) / tile.w as f32;
        let v0 = (iy0 - tile.y as f32) / tile.h as f32;
        let u1 = (ix1 - tile.x as f32) / tile.w as f32;
        let v1 = (iy1 - tile.y as f32) / tile.h as f32;
        let fx = |v: f32| dst.min.x + (v - sx0) / (sx1 - sx0) * dst.width();
        let fy = |v: f32| dst.min.y + (v - sy0) / (sy1 - sy0) * dst.height();
        painter.image(
            tile.tex.id(),
            Rect::from_min_max(Pos2::new(fx(ix0), fy(iy0)), Pos2::new(fx(ix1), fy(iy1))),
            Rect::from_min_max(Pos2::new(u0, v0), Pos2::new(u1, v1)),
            tint,
        );
    }
}

/// 在屏幕上画一条标注（`scale` = 截图像素/点）。
///
/// `origin` 是长图像素 (0,0) 在屏幕上的位置（普通模式为零）；`mosaic_origin`
/// 是 `mosaic_tiles` 左上角对应的**图像像素**坐标，`mosaic_tex_scale` 是
/// 「纹理像素 / 图像像素」（长图预览按显示分辨率降采样时 < 1，普通模式为 1）。
pub(crate) fn draw_shape(
    painter: &egui::Painter,
    shape: &Shape,
    scale: f32,
    mosaic_tiles: &[Tile],
    origin: Vec2,
    mosaic_origin: (f32, f32),
    mosaic_tex_scale: f32,
) {
    let color = Color32::from_rgba_unmultiplied(
        shape.color[0],
        shape.color[1],
        shape.color[2],
        shape.color[3],
    );
    let w = shape.width / scale;
    let stroke = Stroke::new(w, color);
    let to_pt = |p: (f32, f32)| Pos2::new(p.0 / scale + origin.x, p.1 / scale + origin.y);
    let pts: Vec<Pos2> = shape.points.iter().map(|p| to_pt(*p)).collect();
    let start = pts.first().copied();
    let end = pts.last().copied();
    match shape.tool {
        Tool::Rect => {
            if let (Some(a), Some(b)) = (start, end) {
                painter.rect_stroke(
                    Rect::from_two_pos(a, b),
                    0.0,
                    stroke,
                    egui::StrokeKind::Middle,
                );
            }
        }
        Tool::Ellipse => {
            if let (Some(a), Some(b)) = (start, end) {
                let center = Pos2::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
                let radius = Vec2::new((b.x - a.x).abs() / 2.0, (b.y - a.y).abs() / 2.0);
                painter.add(egui::Shape::ellipse_stroke(center, radius, stroke));
            }
        }
        Tool::Line | Tool::Arrow => {
            painter.add(egui::Shape::line(pts, stroke));
            if shape.tool == Tool::Arrow {
                if let (Some(a), Some(b)) = (start, end) {
                    let d = b - a;
                    let len = d.length().max(0.001);
                    let u = d / len;
                    let head = (w * crate::model::ARROW_HEAD_WIDTH_FACTOR)
                        .max(crate::model::ARROW_HEAD_MIN_LEN / scale)
                        .min(len * 0.6);
                    let ang = crate::model::ARROW_HEAD_ANGLE;
                    let (ca, sa) = (ang.cos(), ang.sin());
                    let p1 = b - head * Vec2::new(u.x * ca - u.y * sa, u.x * sa + u.y * ca);
                    let p2 = b - head * Vec2::new(u.x * ca + u.y * sa, -u.x * sa + u.y * ca);
                    painter.add(egui::Shape::line(vec![p1, b, p2], stroke));
                }
            }
        }
        Tool::Pencil => {
            if pts.len() == 1 {
                painter.circle_filled(pts[0], (w / 2.0).max(1.0), color);
            } else {
                painter.add(egui::Shape::line(pts, stroke));
            }
        }
        Tool::Marker => {
            let c = Color32::from_rgba_unmultiplied(
                color.r(),
                color.g(),
                color.b(),
                crate::model::MARKER_ALPHA,
            );
            if pts.len() == 1 {
                painter.circle_filled(pts[0], (w * 2.5).max(1.0), c);
            } else {
                painter.add(egui::Shape::line(
                    pts,
                    Stroke::new(w * crate::model::MARKER_WIDTH_FACTOR, c),
                ));
            }
        }
        Tool::Mosaic => {
            if mosaic_tiles.is_empty() {
                return;
            }
            let diameter_pt = shape.width * crate::model::MOSAIC_DIAMETER_FACTOR / scale;
            let radius_px = shape.width * 3.0;
            let step = (diameter_pt * 0.5).max(2.0);
            let mut samples: Vec<Pos2> = Vec::new();
            if pts.len() == 1 {
                samples.push(pts[0]);
            }
            for pair in pts.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                let distance = (b - a).length();
                let count = (distance / step).ceil().max(1.0) as usize;
                for i in 0..=count {
                    let t = i as f32 / count as f32;
                    samples.push(a + (b - a) * t);
                }
            }
            for p in samples {
                let cx = (p.x - origin.x) * scale;
                let cy = (p.y - origin.y) * scale;
                // 图像像素 → 纹理像素：长图预览的纹理是降采样后的整图。
                let ks = mosaic_tex_scale;
                let src = (
                    (cx - radius_px - mosaic_origin.0) * ks,
                    (cy - radius_px - mosaic_origin.1) * ks,
                    (cx + radius_px - mosaic_origin.0) * ks,
                    (cy + radius_px - mosaic_origin.1) * ks,
                );
                let dst = Rect::from_center_size(p, egui::vec2(diameter_pt, diameter_pt));
                draw_region(painter, mosaic_tiles, src, dst);
            }
        }
        Tool::Text => {
            if let Some(p) = start {
                if !shape.text.is_empty() {
                    painter.text(
                        p,
                        Align2::LEFT_TOP,
                        &shape.text,
                        FontId::proportional(shape.font_size / scale),
                        color,
                    );
                }
            }
        }
        Tool::Eraser => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn noisy(w: u32, h: u32) -> RgbaImage {
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        RgbaImage::from_fn(w, h, |_, _| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            Rgba([
                (state >> 33) as u8,
                (state >> 41) as u8,
                (state >> 49) as u8,
                (state >> 57) as u8,
            ])
        })
    }

    /// 行拷贝裁剪必须与 `crop_imm(...).to_image()` 逐字节一致。
    #[test]
    fn crop_rows_matches_imageops_crop() {
        let img = noisy(97, 61);
        let rects = [
            (0, 0, 97, 61),
            (0, 0, 1, 1),
            (96, 60, 1, 1),
            (13, 7, 40, 30),
        ];
        for (x, y, w, h) in rects {
            let expected = image::imageops::crop_imm(&img, x, y, w, h).to_image();
            let actual = crop_rows(&img, x, y, w, h);
            assert_eq!(actual.as_raw(), expected.as_raw(), "rect=({x},{y},{w},{h})");
        }
    }
}
