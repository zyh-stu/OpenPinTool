//! 标注的离屏光栅化：距离场描边、箭头头部、马赛克块平均。

use image::{Rgba, RgbaImage};

use super::{ARROW_HEAD_ANGLE, ARROW_HEAD_MIN_LEN, ARROW_HEAD_WIDTH_FACTOR};

pub(super) fn dist_to_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (px, py) = p;
    let (ax, ay) = a;
    let (bx, by) = b;
    let dx = bx - ax;
    let dy = by - ay;
    let len2 = dx * dx + dy * dy;
    let t = if len2 <= f32::EPSILON {
        0.0
    } else {
        (((px - ax) * dx + (py - ay) * dy) / len2).clamp(0.0, 1.0)
    };
    let cx = ax + t * dx;
    let cy = ay + t * dy;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

pub(super) fn blend(dst: &mut Rgba<u8>, color: [u8; 4], coverage: f32) {
    let a = (color[3] as f32 / 255.0) * coverage.clamp(0.0, 1.0);
    if a <= 0.0 {
        return;
    }
    let out_a = a + (dst[3] as f32 / 255.0) * (1.0 - a);
    if out_a <= 0.0 {
        return;
    }
    for i in 0..3 {
        let src = color[i] as f32;
        let d = dst[i] as f32;
        dst[i] = ((src * a + d * (dst[3] as f32 / 255.0) * (1.0 - a)) / out_a).round() as u8;
    }
    dst[3] = (out_a * 255.0).round() as u8;
}

fn for_each_pixel(
    img: &mut RgbaImage,
    bounds: (f32, f32, f32, f32),
    mut f: impl FnMut(i32, i32) -> Option<([u8; 4], f32)>,
) {
    let (w, h) = img.dimensions();
    let x0 = bounds.0.floor().max(0.0) as i32;
    let y0 = bounds.1.floor().max(0.0) as i32;
    let x1 = bounds.2.ceil().min(w as f32) as i32;
    let y1 = bounds.3.ceil().min(h as f32) as i32;
    for y in y0..y1 {
        for x in x0..x1 {
            if let Some((color, cov)) = f(x, y) {
                blend(img.get_pixel_mut(x as u32, y as u32), color, cov);
            }
        }
    }
}

pub(super) fn stroke_polyline(
    img: &mut RgbaImage,
    pts: &[(f32, f32)],
    color: [u8; 4],
    width: f32,
    round: bool,
) {
    if pts.is_empty() {
        return;
    }
    let half = (width / 2.0).max(0.5);
    if pts.len() == 1 {
        let (x, y) = pts[0];
        for_each_pixel(
            img,
            (
                x - half - 1.0,
                y - half - 1.0,
                x + half + 1.0,
                y + half + 1.0,
            ),
            |px, py| {
                let d = (((px as f32 + 0.5) - x).powi(2) + ((py as f32 + 0.5) - y).powi(2)).sqrt();
                (d <= half).then_some((color, 1.0))
            },
        );
        return;
    }

    // 旧实现对「整条笔迹的联合包围盒」逐像素遍历全部线段求最小距离，
    // 复杂度是 O(包围盒像素 × 线段数)：4K 屏上一条几百点的自由笔迹要几秒。
    //
    // 等价改写：距离只取决于像素与线段本身，因此可以按线段逐个只扫描它的
    // capsule 包围盒。是否被涂到、以及写入的颜色/覆盖率都与旧实现逐像素一致：
    // - 不透明颜色：重复写入同一颜色是幂等的，结果完全相同；
    // - 半透明颜色（荧光笔）：用条带 mask 去重，保证每个像素只 blend 一次。
    if color[3] == 255 {
        for seg in pts.windows(2) {
            paint_segment(img, seg[0], seg[1], half, color);
        }
        if round {
            // 圆头端点在 capsule 内本来就会被覆盖；保留这一步只是与旧实现同构。
            paint_disc(img, pts[pts.len() - 1], half, color);
        }
        return;
    }
    blend_polyline_once(img, pts, half, color, round);
}

/// 一个线段的 capsule 包围盒（与旧实现的联合包围盒同口径，含 2px 余量）。
fn segment_bounds(a: (f32, f32), b: (f32, f32), pad: f32) -> (f32, f32, f32, f32) {
    (
        a.0.min(b.0) - pad,
        a.1.min(b.1) - pad,
        a.0.max(b.0) + pad,
        a.1.max(b.1) + pad,
    )
}

/// 只扫描一个线段附近的像素；判定式与旧实现完全一致。
fn paint_segment(img: &mut RgbaImage, a: (f32, f32), b: (f32, f32), half: f32, color: [u8; 4]) {
    for_each_pixel(img, segment_bounds(a, b, half + 2.0), |px, py| {
        let p = (px as f32 + 0.5, py as f32 + 0.5);
        (dist_to_segment(p, a, b) <= half).then_some((color, 1.0))
    });
}

/// 圆头端点（旧实现只对最后一个点做一次距离检查，见 `round`）。
fn paint_disc(img: &mut RgbaImage, center: (f32, f32), half: f32, color: [u8; 4]) {
    let (x, y) = center;
    for_each_pixel(
        img,
        (
            x - half - 1.0,
            y - half - 1.0,
            x + half + 1.0,
            y + half + 1.0,
        ),
        |px, py| {
            let d = (((px as f32 + 0.5) - x).powi(2) + ((py as f32 + 0.5) - y).powi(2)).sqrt();
            (d <= half).then_some((color, 1.0))
        },
    );
}

/// 半透明笔迹：按条带累积 mask，所有线段都标记完再逐像素 blend 一次。
///
/// 记忆体只与「包围盒宽度 × 条带高度」有关（256 行，4K 约 1MB），
/// 不随长图高度增长；同时完全复刻旧实现「每像素最多 blend 一次」的语义。
fn blend_polyline_once(
    img: &mut RgbaImage,
    pts: &[(f32, f32)],
    half: f32,
    color: [u8; 4],
    round: bool,
) {
    let (width, height) = img.dimensions();
    let pad = half + 2.0;
    let mut bounds = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for (x, y) in pts {
        bounds.0 = bounds.0.min(x - pad);
        bounds.1 = bounds.1.min(y - pad);
        bounds.2 = bounds.2.max(x + pad);
        bounds.3 = bounds.3.max(y + pad);
    }
    // 与 `for_each_pixel` 完全相同的取整/夹取口径。
    let x0 = bounds.0.floor().max(0.0) as i32;
    let y0 = bounds.1.floor().max(0.0) as i32;
    let x1 = bounds.2.ceil().min(width as f32) as i32;
    let y1 = bounds.3.ceil().min(height as f32) as i32;
    if x1 <= x0 || y1 <= y0 {
        return;
    }

    const STRIP_ROWS: i32 = 256;
    let mask_w = x1 - x0;
    let mut strip_y = y0;
    while strip_y < y1 {
        let strip_h = (y1 - strip_y).min(STRIP_ROWS);
        let mut mask = vec![false; (mask_w * strip_h) as usize];
        for seg in pts.windows(2) {
            mark_segment(
                &mut mask,
                (x0, strip_y),
                (mask_w, strip_h),
                seg[0],
                seg[1],
                half,
            );
        }
        if round {
            mark_disc(
                &mut mask,
                (x0, strip_y),
                (mask_w, strip_h),
                pts[pts.len() - 1],
                half,
            );
        }
        for row in 0..strip_h {
            let base = (row * mask_w) as usize;
            let y = (strip_y + row) as u32;
            for col in 0..mask_w {
                if mask[base + col as usize] {
                    let x = (x0 + col) as u32;
                    blend(img.get_pixel_mut(x, y), color, 1.0);
                }
            }
        }
        strip_y += strip_h;
    }
}

/// 把一个线段命中的像素标记到当前条带的 mask 上（坐标相对条带原点）。
fn mark_segment(
    mask: &mut [bool],
    origin: (i32, i32),
    size: (i32, i32),
    a: (f32, f32),
    b: (f32, f32),
    half: f32,
) {
    let (bx0, by0, bx1, by1) = segment_bounds(a, b, half + 2.0);
    mark_bounds(mask, origin, size, (bx0, by0, bx1, by1), |px, py| {
        let p = (px as f32 + 0.5, py as f32 + 0.5);
        dist_to_segment(p, a, b) <= half
    });
}

/// `mark_segment` 的圆头端点版本；旧实现只对最后一个点生效。
fn mark_disc(
    mask: &mut [bool],
    origin: (i32, i32),
    size: (i32, i32),
    center: (f32, f32),
    half: f32,
) {
    let (x, y) = center;
    mark_bounds(
        mask,
        origin,
        size,
        (
            x - half - 1.0,
            y - half - 1.0,
            x + half + 1.0,
            y + half + 1.0,
        ),
        |px, py| (((px as f32 + 0.5) - x).powi(2) + ((py as f32 + 0.5) - y).powi(2)).sqrt() <= half,
    );
}

/// 在条带内遍历 float 包围盒覆盖的像素并调用 `hit`；越界部分被裁掉。
fn mark_bounds(
    mask: &mut [bool],
    origin: (i32, i32),
    size: (i32, i32),
    bounds: (f32, f32, f32, f32),
    mut hit: impl FnMut(i32, i32) -> bool,
) {
    let x0 = (bounds.0.floor().max(0.0) as i32).max(origin.0);
    let y0 = (bounds.1.floor().max(0.0) as i32).max(origin.1);
    let x1 = (bounds.2.ceil() as i32).min(origin.0 + size.0);
    let y1 = (bounds.3.ceil() as i32).min(origin.1 + size.1);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    for y in y0..y1 {
        let row = ((y - origin.1) * size.0) as usize;
        for x in x0..x1 {
            if hit(x, y) {
                mask[row + (x - origin.0) as usize] = true;
            }
        }
    }
}

pub(super) fn stroke_rect(
    img: &mut RgbaImage,
    a: (f32, f32),
    b: (f32, f32),
    color: [u8; 4],
    width: f32,
) {
    let half = (width / 2.0).max(0.5);
    let (x0, x1) = (a.0.min(b.0), a.0.max(b.0));
    let (y0, y1) = (a.1.min(b.1), a.1.max(b.1));
    for_each_pixel(
        img,
        (
            x0 - half - 2.0,
            y0 - half - 2.0,
            x1 + half + 2.0,
            y1 + half + 2.0,
        ),
        |px, py| {
            let p = (px as f32 + 0.5, py as f32 + 0.5);
            let d = if p.0 >= x0 && p.0 <= x1 && p.1 >= y0 && p.1 <= y1 {
                (p.0 - x0).min(x1 - p.0).min(p.1 - y0).min(y1 - p.1)
            } else {
                let cx = p.0.clamp(x0, x1);
                let cy = p.1.clamp(y0, y1);
                ((p.0 - cx).powi(2) + (p.1 - cy).powi(2)).sqrt()
            };
            (d <= half).then_some((color, 1.0))
        },
    );
}

pub(super) fn stroke_ellipse(
    img: &mut RgbaImage,
    a: (f32, f32),
    b: (f32, f32),
    color: [u8; 4],
    width: f32,
) {
    let half = (width / 2.0).max(0.5);
    let cx = (a.0 + b.0) / 2.0;
    let cy = (a.1 + b.1) / 2.0;
    let rx = ((b.0 - a.0).abs() / 2.0).max(1.0);
    let ry = ((b.1 - a.1).abs() / 2.0).max(1.0);
    for_each_pixel(
        img,
        (
            cx - rx - half - 2.0,
            cy - ry - half - 2.0,
            cx + rx + half + 2.0,
            cy + ry + half + 2.0,
        ),
        |px, py| {
            let nx = (px as f32 + 0.5 - cx) / rx;
            let ny = (py as f32 + 0.5 - cy) / ry;
            let r = (nx * nx + ny * ny).sqrt();
            let d = (r - 1.0).abs() * rx.min(ry);
            (d <= half).then_some((color, 1.0))
        },
    );
}

pub(super) fn arrow_head(
    img: &mut RgbaImage,
    from: (f32, f32),
    tip: (f32, f32),
    color: [u8; 4],
    width: f32,
) {
    let dx = tip.0 - from.0;
    let dy = tip.1 - from.1;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1.0 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    let head = (width * ARROW_HEAD_WIDTH_FACTOR)
        .max(ARROW_HEAD_MIN_LEN)
        .min(len * 0.6);
    let angle = ARROW_HEAD_ANGLE;
    let (ca, sa) = (angle.cos(), angle.sin());
    let p1 = (
        tip.0 - head * (ux * ca - uy * sa),
        tip.1 - head * (ux * sa + uy * ca),
    );
    let p2 = (
        tip.0 - head * (ux * ca + uy * sa),
        tip.1 - head * (-ux * sa + uy * ca),
    );
    stroke_polyline(img, &[p1, tip, p2], color, width, false);
}

pub(super) fn mosaic_stroke(
    img: &mut RgbaImage,
    src: &RgbaImage,
    pts: &[(f32, f32)],
    diameter: f32,
    block: u32,
) {
    if pts.is_empty() {
        return;
    }
    let (w, h) = img.dimensions();
    let radius = (diameter / 2.0).max(1.0);
    let block = block.max(2);

    // 每个块只求一次平均色，而不是逐像素重复计算。
    let mut cache: std::collections::HashMap<(u32, u32), [u8; 4]> =
        std::collections::HashMap::new();
    let mut average = |bx: u32, by: u32| -> [u8; 4] {
        if let Some(avg) = cache.get(&(bx, by)) {
            return *avg;
        }
        let ex = (bx + block).min(w);
        let ey = (by + block).min(h);
        let mut sum = [0u64; 4];
        let mut n = 0u64;
        for y in by..ey {
            for x in bx..ex {
                let p = src.get_pixel(x, y);
                for i in 0..4 {
                    sum[i] += p[i] as u64;
                }
                n += 1;
            }
        }
        if n == 0 {
            return [0, 0, 0, 255];
        }
        let avg = [
            (sum[0] / n) as u8,
            (sum[1] / n) as u8,
            (sum[2] / n) as u8,
            255,
        ];
        cache.insert((bx, by), avg);
        avg
    };

    // 旧实现对整条笔迹的包围盒逐像素遍历全部线段；这里按线段各自扫描 capsule。
    // 马赛克写入的是「块平均色」，同一像素/块重复写入值相同，因此逐线段并集
    // 与旧实现的「取最小距离」结果逐像素一致，且复杂度从 O(面积×线段) 降到
    // O(所有线段 capsule 面积之和)。
    let mut paint = |img: &mut RgbaImage, a: (f32, f32), b: (f32, f32)| {
        for_each_pixel(img, segment_bounds(a, b, radius), |px, py| {
            let p = (px as f32 + 0.5, py as f32 + 0.5);
            if dist_to_segment(p, a, b) <= radius {
                let bx = (px as u32 / block) * block;
                let by = (py as u32 / block) * block;
                // alpha=255 + coverage=1 的 blend 等价于直接赋值，与旧实现一致。
                Some((average(bx, by), 1.0))
            } else {
                None
            }
        });
    };

    if pts.len() == 1 {
        // 单点：`dist_to_segment(p, a, a)` 就等于到该点的距离，无需特判。
        paint(img, pts[0], pts[0]);
    } else {
        for seg in pts.windows(2) {
            paint(img, seg[0], seg[1]);
        }
    }
}

#[cfg(test)]
mod equivalence_tests {
    //! 逐像素回归：新算法必须与旧实现（整条包围盒 × 全部线段）逐字节一致。
    //!
    //! 这不是性能测试，而是给「导出结果不能因优化而改变」上保险。

    use super::*;
    use image::Rgba;

    /// 旧实现原样副本（仅测试使用）。
    fn legacy_stroke_polyline(
        img: &mut RgbaImage,
        pts: &[(f32, f32)],
        color: [u8; 4],
        width: f32,
        round: bool,
    ) {
        if pts.is_empty() {
            return;
        }
        let half = (width / 2.0).max(0.5);
        if pts.len() == 1 {
            let (x, y) = pts[0];
            for_each_pixel(
                img,
                (
                    x - half - 1.0,
                    y - half - 1.0,
                    x + half + 1.0,
                    y + half + 1.0,
                ),
                |px, py| {
                    let d =
                        (((px as f32 + 0.5) - x).powi(2) + ((py as f32 + 0.5) - y).powi(2)).sqrt();
                    (d <= half).then_some((color, 1.0))
                },
            );
            return;
        }
        let pad = half + 2.0;
        let mut bounds = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for (x, y) in pts {
            bounds.0 = bounds.0.min(x - pad);
            bounds.1 = bounds.1.min(y - pad);
            bounds.2 = bounds.2.max(x + pad);
            bounds.3 = bounds.3.max(y + pad);
        }
        for_each_pixel(img, bounds, |px, py| {
            let p = (px as f32 + 0.5, py as f32 + 0.5);
            let mut best = f32::MAX;
            for seg in pts.windows(2) {
                best = best.min(dist_to_segment(p, seg[0], seg[1]));
            }
            if round {
                let (lx, ly) = pts[pts.len() - 1];
                let d_end = ((p.0 - lx).powi(2) + (p.1 - ly).powi(2)).sqrt();
                best = best.min(d_end);
            }
            (best <= half).then_some((color, 1.0))
        });
    }

    /// 旧实现原样副本（仅测试使用）。
    fn legacy_mosaic_stroke(
        img: &mut RgbaImage,
        src: &RgbaImage,
        pts: &[(f32, f32)],
        diameter: f32,
        block: u32,
    ) {
        if pts.is_empty() {
            return;
        }
        let (w, h) = img.dimensions();
        let radius = (diameter / 2.0).max(1.0);
        let mut min_x = f32::MAX;
        let mut min_y = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_y = f32::MIN;
        for (x, y) in pts {
            min_x = min_x.min(*x);
            min_y = min_y.min(*y);
            max_x = max_x.max(*x);
            max_y = max_y.max(*y);
        }
        let x0 = (min_x - radius).floor().max(0.0) as u32;
        let y0 = (min_y - radius).floor().max(0.0) as u32;
        let x1 = (max_x + radius).ceil().min(w as f32) as u32;
        let y1 = (max_y + radius).ceil().min(h as f32) as u32;
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let block = block.max(2);
        let mut cache: std::collections::HashMap<(u32, u32), [u8; 4]> =
            std::collections::HashMap::new();
        let mut average = |bx: u32, by: u32| -> [u8; 4] {
            if let Some(avg) = cache.get(&(bx, by)) {
                return *avg;
            }
            let ex = (bx + block).min(w);
            let ey = (by + block).min(h);
            let mut sum = [0u64; 4];
            let mut n = 0u64;
            for y in by..ey {
                for x in bx..ex {
                    let p = src.get_pixel(x, y);
                    for i in 0..4 {
                        sum[i] += p[i] as u64;
                    }
                    n += 1;
                }
            }
            if n == 0 {
                return [0, 0, 0, 255];
            }
            let avg = [
                (sum[0] / n) as u8,
                (sum[1] / n) as u8,
                (sum[2] / n) as u8,
                255,
            ];
            cache.insert((bx, by), avg);
            avg
        };

        for y in y0..y1 {
            for x in x0..x1 {
                let p = (x as f32 + 0.5, y as f32 + 0.5);
                let mut distance = if pts.len() == 1 {
                    ((p.0 - pts[0].0).powi(2) + (p.1 - pts[0].1).powi(2)).sqrt()
                } else {
                    f32::MAX
                };
                for seg in pts.windows(2) {
                    distance = distance.min(dist_to_segment(p, seg[0], seg[1]));
                }
                if distance <= radius {
                    let bx = (x / block) * block;
                    let by = (y / block) * block;
                    *img.get_pixel_mut(x, y) = Rgba(average(bx, by));
                }
            }
        }
    }

    fn next(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *state
    }

    /// -8..w+8 的坐标：同时覆盖越界裁剪与亚像素。
    fn coord(state: &mut u64, max: f32) -> f32 {
        ((next(state) % 100_000) as f32 / 100_000.0) * (max + 16.0) - 8.0
    }

    fn noisy_image(w: u32, h: u32, seed: u64) -> RgbaImage {
        let mut state = seed;
        RgbaImage::from_fn(w, h, |_, _| {
            Rgba([
                (next(&mut state) % 256) as u8,
                (next(&mut state) % 256) as u8,
                (next(&mut state) % 256) as u8,
                255,
            ])
        })
    }

    fn polyline(state: &mut u64, w: f32, h: f32) -> Vec<(f32, f32)> {
        let count = 1 + (next(state) % 40) as usize;
        let mut pts: Vec<(f32, f32)> = (0..count)
            .map(|_| (coord(state, w), coord(state, h)))
            .collect();
        // 偶尔制造重复点/零长线段，覆盖 dist_to_segment 的退化分支。
        if next(state) % 4 == 0 && pts.len() > 2 {
            pts[1] = pts[0];
        }
        pts
    }

    #[test]
    fn stroke_polyline_is_byte_identical_to_the_old_scan() {
        let (w, h) = (64u32, 48u32);
        let mut state = 0x5EED_1234_9876_ABCD;
        for case in 0..400 {
            let base = noisy_image(w, h, state);
            let pts = polyline(&mut state, w as f32, h as f32);
            let width = 0.5 + (next(&mut state) % 240) as f32 / 10.0;
            let round = next(&mut state) % 2 == 0;
            // 覆盖不透明（普通工具）与半透明（荧光笔）两条分支。
            let alpha = if next(&mut state) % 2 == 0 { 255 } else { 80 };
            let color = [
                (next(&mut state) % 256) as u8,
                (next(&mut state) % 256) as u8,
                (next(&mut state) % 256) as u8,
                alpha,
            ];

            let mut old = base.clone();
            legacy_stroke_polyline(&mut old, &pts, color, width, round);
            let mut new = base;
            stroke_polyline(&mut new, &pts, color, width, round);
            assert_eq!(
                new.as_raw(),
                old.as_raw(),
                "stroke_polyline 与旧实现不一致：case={case} pts={pts:?} width={width} round={round} color={color:?}"
            );
        }
    }

    #[test]
    fn mosaic_stroke_is_byte_identical_to_the_old_scan() {
        let (w, h) = (64u32, 48u32);
        let mut state = 0xC0FF_EE00_1234_5678;
        for case in 0..200 {
            let base = noisy_image(w, h, state);
            let mut src = noisy_image(w, h, next(&mut state));
            // 马赛克底图必须是不透明截图；保留 alpha=255。
            for p in src.pixels_mut() {
                p[3] = 255;
            }
            let pts = polyline(&mut state, w as f32, h as f32);
            let diameter = 1.0 + (next(&mut state) % 400) as f32 / 10.0;
            let block = 2 + (next(&mut state) % 11) as u32;

            let mut old = base.clone();
            legacy_mosaic_stroke(&mut old, &src, &pts, diameter, block);
            let mut new = base;
            mosaic_stroke(&mut new, &src, &pts, diameter, block);
            assert_eq!(
                new.as_raw(),
                old.as_raw(),
                "mosaic_stroke 与旧实现不一致：case={case} pts={pts:?} diameter={diameter} block={block}"
            );
        }
    }
}
