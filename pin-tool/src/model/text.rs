//! 文字标注：字体加载、字形度量与离屏绘制。

use image::{Rgba, RgbaImage};

use super::raster::blend;
use super::Shape;

/// 文字标注与 `text_to_image` 共用的字体加载：系统 CJK 字体优先，内置 DejaVu 兜底。
fn raster_font() -> Option<ab_glyph::FontRef<'static>> {
    use ab_glyph::FontRef;

    let (bytes, index): (&'static [u8], u32) = match crate::font::cjk_font() {
        Some(font) => (font.bytes.as_slice(), font.index),
        None => (include_bytes!("../../assets/DejaVuSans.ttf").as_slice(), 0),
    };
    FontRef::try_from_slice_and_index(bytes, index).ok()
}

/// 用实际字形度量计算文字标注的边界（擦除命中框与裁剪都依赖它）。
///
/// 之前用 `字符数 × 字号 × 0.62` 估算，中文/宽字符会明显偏小，
/// 导致橡皮点不中或点在文字外也删除。
pub(super) fn text_bounds(shape: &Shape) -> (f32, f32, f32, f32) {
    use ab_glyph::{Font, PxScale, ScaleFont};

    let (x, y) = shape.points.first().copied().unwrap_or((0.0, 0.0));
    let Some(font) = raster_font() else {
        let width = shape.text.chars().count() as f32 * shape.font_size * 0.62 + 4.0;
        return (x, y, x + width, y + shape.font_size * 1.35);
    };
    let scaled = font.as_scaled(PxScale::from(shape.font_size));
    let line_height = scaled.height() + scaled.line_gap();
    let mut line_width = 0.0f32;
    let mut max_width = 0.0f32;
    let mut lines = 1usize;
    for ch in shape.text.chars() {
        if ch == '\n' {
            max_width = max_width.max(line_width);
            line_width = 0.0;
            lines += 1;
            continue;
        }
        line_width += scaled.h_advance(scaled.scaled_glyph(ch).id);
    }
    max_width = max_width.max(line_width);
    (
        x,
        y,
        x + max_width + 2.0,
        y + line_height * lines as f32 + 2.0,
    )
}

/// 逐字形绘制一段文本；`\n` 清空行宽并下移一行。
///
/// `draw_text`（标注导出）与 `text_to_image`（剪贴板文字贴图）原先各有一份
/// 逐字 `outline_glyph + blend` 循环；字形度量、覆盖顺序与边界夹取必须一致，
/// 抽到一处避免两边悄悄分叉。
// 8 个参数都是字形绘制管线的独立输入，拆结构体只会把调用点变成逐字段打包。
#[allow(clippy::too_many_arguments)]
fn draw_text_run(
    img: &mut RgbaImage,
    font: &ab_glyph::FontRef<'static>,
    scaled: &ab_glyph::PxScaleFont<&ab_glyph::FontRef<'static>>,
    text: &str,
    origin_x: f32,
    mut baseline: f32,
    line_height: f32,
    color: [u8; 4],
) {
    use ab_glyph::{Font, ScaleFont};

    let mut pen_x = origin_x;
    for ch in text.chars() {
        if ch == '\n' {
            pen_x = origin_x;
            baseline += line_height;
            continue;
        }
        let glyph = scaled.scaled_glyph(ch);
        let advance = scaled.h_advance(glyph.id);
        if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, coverage| {
                let x = pen_x + bounds.min.x + gx as f32;
                let y = baseline + bounds.min.y + gy as f32;
                let (w, h) = img.dimensions();
                if x >= 0.0 && y >= 0.0 && (x as u32) < w && (y as u32) < h {
                    blend(img.get_pixel_mut(x as u32, y as u32), color, coverage);
                }
            });
        }
        pen_x += advance;
    }
}

pub(super) fn draw_text(img: &mut RgbaImage, shape: &Shape) {
    use ab_glyph::{Font, PxScale, ScaleFont};

    let Some(font) = raster_font() else {
        return;
    };
    let scale = PxScale::from(shape.font_size);
    let scaled = font.as_scaled(scale);
    let line_height = scaled.height() + scaled.line_gap();
    let (x, y) = shape.points[0];
    draw_text_run(
        img,
        &font,
        &scaled,
        &shape.text,
        x,
        y + scaled.ascent(),
        line_height,
        shape.color,
    );
}

/// 文字贴图的行数上限。
///
/// 粘贴一整段日志/JSON 时行数可能上万：按 22px 字号、行高约 26px 算，2000 行就是
/// 5 万像素高、近 190MB 的 RGBA；再大一点 `image` 的分配失败会直接 abort 进程，
/// 用户看到的是截图工具凭空消失。
const MAX_TEXT_LINES: usize = 2_000;
/// 像素高度硬上限，与滚动长图的高度上限同量级。
///
/// 行数上限挡不住换字体后行高变大，所以再按像素封一次：932px 宽 × 20000px 高
/// 约 74MB，是贴图窗口还能正常显示的规模。
const MAX_TEXT_HEIGHT: u32 = 20_000;
/// 截断时替换最后一行的提示：贴图没有别的渠道告诉用户「后面还有内容」。
const TRUNCATED_HINT: &str = "……（文字过长，已截断）";

/// 把纯文本渲染成贴图窗口大小的 RGBA 位图。
pub fn text_to_image(text: &str) -> RgbaImage {
    use ab_glyph::{Font, PxScale, ScaleFont};

    let font_size = 22.0f32;
    let padding = 16u32;
    let max_text_width = 900.0f32;

    let Some(font) = raster_font() else {
        return RgbaImage::from_pixel(200, 80, Rgba([255, 255, 255, 255]));
    };
    let scaled = font.as_scaled(PxScale::from(font_size));

    // 行数与像素高度都必须封顶：超长文本会让下面这句 `from_pixel` 申请 GB 级位图。
    let line_height = scaled.height() + scaled.line_gap();
    // 高度上限换算成行数；行高异常小/大时都夹在 [1, MAX_TEXT_LINES]，
    // 避免除出 inf 或把唯一一行也裁掉。
    let max_lines = (((MAX_TEXT_HEIGHT.saturating_sub(padding * 2)) as f32) / line_height)
        .floor()
        .clamp(1.0, MAX_TEXT_LINES as f32) as usize;

    // 按渲染宽度换行，但边扫描边截断：不能先把剪贴板的全部字符复制进 Vec，
    // 否则几十 MB 的日志/JSON 在应用行数上限之前就已经完成了昂贵的换行和分配。
    let mut lines: Vec<String> = Vec::new();
    let mut truncated = false;
    'wrap: for raw in text.lines() {
        let mut line = String::new();
        let mut width = 0.0f32;
        for ch in raw.chars() {
            let advance = scaled.h_advance(scaled.scaled_glyph(ch).id);
            if width + advance > max_text_width && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                width = 0.0;
                // 多留一行仅用于区分「刚好结束」与「还有后续内容」，随后立即截掉。
                if lines.len() > max_lines {
                    truncated = true;
                    break 'wrap;
                }
            }
            line.push(ch);
            width += advance;
        }
        lines.push(line);
        if lines.len() > max_lines {
            truncated = true;
            break;
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines.truncate(max_lines);
    if truncated {
        crate::debug_log!(
            "text: 文本过长，已截断到 {} 行（上限 {MAX_TEXT_LINES} 行 / {MAX_TEXT_HEIGHT}px）",
            lines.len()
        );
        // 覆盖最后一行而不是追加：追加会把高度顶出上限，而提示本身比一行内容更重要。
        if let Some(last) = lines.last_mut() {
            *last = TRUNCATED_HINT.to_string();
        }
    }

    let mut text_width = 0.0f32;
    for line in &lines {
        let mut w = 0.0;
        for ch in line.chars() {
            w += scaled.h_advance(scaled.scaled_glyph(ch).id);
        }
        text_width = text_width.max(w);
    }
    let width = (text_width.ceil() as u32 + padding * 2).max(80);
    let height = (line_height * lines.len() as f32).ceil() as u32 + padding * 2;

    let mut img = RgbaImage::from_pixel(width, height, Rgba([255, 255, 255, 255]));
    let color = [30u8, 30, 30, 255];
    let mut baseline = padding as f32 + scaled.ascent();
    for line in &lines {
        draw_text_run(
            &mut img,
            &font,
            &scaled,
            line,
            padding as f32,
            baseline,
            line_height,
            color,
        );
        baseline += line_height;
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draw_text_and_text_to_image_paint_glyphs() {
        // 两条路径共用 draw_text_run；这里同时断言它们都真的画出了深色像素，
        // 防止把循环抽出来时把 blend/基线写错却没人发现。
        let mut img = RgbaImage::from_pixel(200, 80, Rgba([255, 255, 255, 255]));
        let mut shape = Shape::new(crate::model::Tool::Text, (10.0, 10.0), [0, 0, 0, 255], 1.0);
        shape.text = "Ag".to_string();
        shape.font_size = 22.0;
        draw_text(&mut img, &shape);
        assert!(
            img.pixels().any(|pixel| pixel.0 != [255, 255, 255, 255]),
            "标注文字应画出深色像素"
        );

        let out = text_to_image("Ag");
        assert!(out.width() >= 80 && out.height() > 0);
        assert!(
            out.pixels().any(|pixel| pixel.0 != [255, 255, 255, 255]),
            "文字贴图应画出文字"
        );
    }

    #[test]
    fn huge_text_is_capped_instead_of_allocating_a_gigantic_image() {
        // 20 万行：没有任何上限时 height ≈ 500 万像素、位图约 5GB，分配失败直接 abort。
        let text = "一行普通的文字\n".repeat(200_000);
        let out = text_to_image(&text);
        assert!(
            out.height() <= MAX_TEXT_HEIGHT,
            "高度必须封顶：{}",
            out.height()
        );
        // 宽度只取决于自动换行后的最长行（≤ max_text_width + 两侧 padding）。
        assert!(out.width() <= 900 + 32, "宽度异常：{}", out.width());
        assert!(out.width() >= 80, "空文本也要有最小宽度");
    }

    #[test]
    fn truncated_text_still_says_it_was_truncated() {
        // 截断提示被画在最后一行：贴图是用户唯一的提示渠道，不能静默丢内容。
        let out = text_to_image(&"甲\n".repeat(5_000));
        let height = out.height();
        let tail_has_ink = (height.saturating_sub(60)..height)
            .any(|y| (0..out.width()).any(|x| out.get_pixel(x, y).0 != [255, 255, 255, 255]));
        assert!(tail_has_ink, "底部应画出「已截断」提示");
    }

    #[test]
    fn short_text_is_not_truncated() {
        // 十行以内的正常文本不能被上限误伤。
        let out = text_to_image("甲乙丙\n丁戊己\n庚辛壬\n");
        assert!(
            out.height() < 200,
            "正常文本不该被截图上限影响：{}",
            out.height()
        );
    }
}
