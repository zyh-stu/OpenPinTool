//! 纯色段与「只是动画在变、页面没滚动」的检测。
//!
//! 纯色段之后的帧顶部会保留同色行，追加时要跳过；动画判定则用于区分
//! 「页面没动」和「真的无法对齐」。两者都只做像素采样，不依赖视口或 UI。

use super::*;

/// 判定“只是动画在变、页面没滚动”时，允许逐行内容不同的行占比。
///
/// 真正的纵向滚动（哪怕 1px）会让几乎所有非纯色行错位；动画元素只覆盖有限的行。
/// 取一半作为保守阈值：至少一半采样行与上一帧逐像素一致才认为是局部动画。
const QUIET_ROW_MAX_CHANGED_RATIO: f32 = 0.5;
/// 动画判定的列采样步长：只用于“行是否一样”的粗判，不需要逐像素全查。
const QUIET_ROW_COLUMN_STRIDE: u32 = 8;

/// 这一行是否整行同色（按匹配用的采样宽度与步长）；是则返回该颜色。
fn uniform_row_color(
    image: &RgbaImage,
    row: u32,
    sample_width: u32,
    stride: u32,
) -> Option<[u8; 4]> {
    let (width, height) = image.dimensions();
    if row >= height || width == 0 || sample_width == 0 {
        return None;
    }
    let first = image.get_pixel(0, row);
    let limit = sample_width.min(width);
    let stride = stride.max(1);
    let mut x = 0;
    while x < limit {
        let pixel = image.get_pixel(x, row);
        if pixel[0] != first[0] || pixel[1] != first[1] || pixel[2] != first[2] {
            return None;
        }
        x += stride;
    }
    Some([first[0], first[1], first[2], first[3]])
}

/// 帧顶部连续同色的行数与该颜色。
///
/// 纯色段之后内容重新出现时，帧顶部会保留一段同色区域；这段行数与画布尾部的
/// 纯色行重合但不携带任何信息，追加时要跳过。
pub(super) fn uniform_top_rows(
    image: &RgbaImage,
    sample_width: u32,
    stride: u32,
) -> (u32, Option<[u8; 4]>) {
    let (_, height) = image.dimensions();
    let mut color: Option<[u8; 4]> = None;
    let mut rows = 0;
    for y in 0..height {
        match uniform_row_color(image, y, sample_width, stride) {
            Some(row_color) if color.is_none_or(|known| known[..3] == row_color[..3]) => {
                color = Some(row_color);
                rows += 1;
            }
            _ => break,
        }
    }
    (rows, color)
}

/// 这一帧是否“只是动画在变”，页面本身没有滚动。
///
/// `frames_almost_equal` 只看整帧平均差，小面积动画平均下来可能很小；而动画一旦
/// 覆盖多条候选带，`find_match` 会全部失败。真正滚动的判据更可靠的是“行内容”：
/// 任何纵向位移都会让绝大多数行错位，动画只影响有限的行。两种判据结合，
/// 既能接住平均差很小的情况，也能接住动画压满所有匹配带的情况。
///
/// `nearly_equal` 由调用方传入：`feed` 开头已经用同一帧对算过整帧差，不要再
/// 为这一条判据重复遍历一遍全帧。
pub(super) fn frames_mostly_static(
    previous: &RgbaImage,
    current: &RgbaImage,
    nearly_equal: bool,
) -> bool {
    if nearly_equal {
        return true;
    }
    let (width, height) = previous.dimensions();
    if height == 0 || current.dimensions() != (width, height) {
        return false;
    }
    let width = width as usize;
    let stride = QUIET_ROW_COLUMN_STRIDE.max(1) as usize;
    let a = previous.as_raw();
    let b = current.as_raw();
    let mut changed_rows = 0usize;
    for y in 0..height as usize {
        let row = y * width * 4;
        let mut same = true;
        for x in (0..width).step_by(stride) {
            let offset = row + x * 4;
            if a[offset] != b[offset]
                || a[offset + 1] != b[offset + 1]
                || a[offset + 2] != b[offset + 2]
            {
                same = false;
                break;
            }
        }
        if !same {
            changed_rows += 1;
        }
    }
    let changed_ratio = changed_rows as f32 / height as f32;
    changed_ratio < QUIET_ROW_MAX_CHANGED_RATIO
}
