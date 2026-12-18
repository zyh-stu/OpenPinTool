//! Alt 放大镜与取色：只读底图与分块纹理，不参与交互状态机。

use eframe::egui;
use egui::{Align2, Color32, FontId, Pos2, Rect, Stroke, Vec2};
use image::RgbaImage;

use super::canvas::{draw_region, Tile};

pub(super) struct MagnifierInput<'a> {
    pub hover: Option<Pos2>,
    pub cursor_px: (f32, f32),
    pub shift: bool,
    pub image: &'a RgbaImage,
    pub tiles: &'a [Tile],
    /// `tiles` 左上角对应的图像像素原点（长图整图预览时为 (0, 0)）。
    pub tile_origin: (f32, f32),
    /// 纹理像素 / 图像像素（长图预览降采样时 < 1，普通模式为 1）。
    ///
    /// 取色读数仍来自全分辨率 `image`，这里只影响放大后的画面清晰度，
    /// 与屏幕上看到的预览一致。
    pub tile_scale: f32,
    pub scale: f32,
    pub screen_rect: Rect,
}

/// 画 8× 放大镜；按下 `C` 复制像素颜色时返回 toast 文本。
pub(super) fn draw(
    painter: &egui::Painter,
    input: MagnifierInput<'_>,
    copy_color: bool,
) -> Option<String> {
    let MagnifierInput {
        hover,
        cursor_px,
        shift,
        image,
        tiles,
        tile_origin,
        tile_scale,
        scale,
        screen_rect,
    } = input;
    let pos = hover?;
    let iw = image.width() as i32;
    let ih = image.height() as i32;
    let ix = (cursor_px.0 as i32).clamp(0, iw - 1);
    let iy = (cursor_px.1 as i32).clamp(0, ih - 1);
    let half_src = 10.0f32;
    let zoom = 8.0;
    let size = Vec2::splat(half_src * 2.0 * zoom / scale);
    let mut rect = Rect::from_min_size(pos + Vec2::new(24.0, 24.0), size);
    if rect.right() > screen_rect.right() {
        rect = rect.translate(Vec2::new(-size.x - 48.0, 0.0));
    }
    if rect.bottom() > screen_rect.bottom() {
        rect = rect.translate(Vec2::new(0.0, -size.y - 48.0));
    }
    // 翻转后仍可能越出屏幕左/上缘（光标贴在边角时），或放大镜本身就比屏幕大；
    // 最后统一夹回屏幕内，保证整块放大镜可见。
    let max_x = (screen_rect.right() - rect.width()).max(screen_rect.left());
    let max_y = (screen_rect.bottom() - rect.height()).max(screen_rect.top());
    rect = Rect::from_min_size(
        Pos2::new(
            rect.min.x.clamp(screen_rect.left(), max_x),
            rect.min.y.clamp(screen_rect.top(), max_y),
        ),
        rect.size(),
    );
    painter.rect_filled(rect.expand(3.0), 2.0, Color32::from_black_alpha(200));
    let src = (
        (ix as f32 - half_src).max(0.0),
        (iy as f32 - half_src).max(0.0),
        (ix as f32 + half_src).min(iw as f32),
        (iy as f32 + half_src).min(ih as f32),
    );
    // 图像像素 → 纹理像素：长图预览的纹理可能已按显示分辨率降采样。
    let ks = tile_scale;
    draw_region(
        painter,
        tiles,
        (
            (src.0 - tile_origin.0) * ks,
            (src.1 - tile_origin.1) * ks,
            (src.2 - tile_origin.0) * ks,
            (src.3 - tile_origin.1) * ks,
        ),
        rect,
    );
    painter.rect_stroke(
        rect,
        0.0,
        Stroke::new(1.0_f32, Color32::WHITE),
        egui::StrokeKind::Inside,
    );
    let cross = Color32::from_rgba_unmultiplied(255, 0, 0, 160);
    painter.line_segment(
        [
            Pos2::new(rect.center().x, rect.top()),
            Pos2::new(rect.center().x, rect.bottom()),
        ],
        Stroke::new(1.0_f32, cross),
    );
    painter.line_segment(
        [
            Pos2::new(rect.left(), rect.center().y),
            Pos2::new(rect.right(), rect.center().y),
        ],
        Stroke::new(1.0_f32, cross),
    );

    let pixel = image.get_pixel(ix as u32, iy as u32);
    let text = format!(
        "#{:02X}{:02X}{:02X}  ({}, {}){}",
        pixel[0],
        pixel[1],
        pixel[2],
        ix,
        iy,
        if shift { "  C 复制颜色" } else { "" }
    );
    painter.text(
        rect.left_bottom() + Vec2::new(0.0, 6.0),
        Align2::LEFT_TOP,
        text,
        FontId::proportional(12.0),
        Color32::WHITE,
    );

    if copy_color {
        let hex = format!("#{:02X}{:02X}{:02X}", pixel[0], pixel[1], pixel[2]);
        if crate::clipboard::set_text(&hex).is_ok() {
            return Some(format!("已复制 {hex}"));
        }
    }
    None
}
