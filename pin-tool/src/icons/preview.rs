//! 图标目检工具（仅测试）：把 `icons.rs` 里的图标光栅化成一张 PNG。
//!
//! 换图标的工作流：
//!
//! ```text
//! # Windows PowerShell
//! $env:PIN_TOOL_ICON_PREVIEW="$env:TEMP\icons.png"
//! cargo test write_preview_png
//! ```
//!
//! 默认每个图标 72px 一格；想看清楚细节就再设 `PIN_TOOL_ICON_CELL=200`。
//! 顺序与 `icons.rs` 的常量一致（矩形、椭圆、直线、箭头、铅笔、荧光笔、马赛克、
//! 文字、橡皮、撤销、重做、复制、保存、OCR、贴图、滚动截图、关闭），没有文字标签，
//! 凭顺序对照。
//!
//! 这里刻意不复用 egui 的渲染：目录只为了「几何有没有解析对、笔画是否越界」，
//! 一个距离场光栅化足够了；真正的抗锯齿与线宽由 egui 自己负责。

use super::*;

/// 临时目检：把图标光栅化成 PNG（`PIN_TOOL_ICON_PREVIEW=<路径>` 时执行）。
#[test]
fn write_preview_png() {
    let Ok(path) = std::env::var("PIN_TOOL_ICON_PREVIEW") else {
        return;
    };
    let icons: [&Icon; 17] = [
        &RECT, &ELLIPSE, &LINE, &ARROW, &PENCIL, &MARKER, &MOSAIC, &TEXT, &ERASER, &UNDO, &REDO,
        &COPY, &SAVE, &OCR, &PIN, &SCROLL, &CLOSE,
    ];
    let cell: u32 = std::env::var("PIN_TOOL_ICON_CELL")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(72);
    let side = cell as f32 * 0.72;
    let mut image = image::RgbaImage::from_pixel(
        cell * icons.len() as u32,
        cell,
        image::Rgba([245, 245, 245, 255]),
    );
    for (index, icon) in icons.iter().enumerate() {
        let ox = index as f32 * cell as f32 + (cell as f32 - side) / 2.0;
        let oy = (cell as f32 - side) / 2.0;
        rasterize(icon, &mut image, ox, oy, side, [30, 30, 30, 255]);
    }
    image.save(&path).expect("write preview");
    eprintln!("icon preview written to {path}");
}

fn rasterize(
    icon: &Icon,
    image: &mut image::RgbaImage,
    ox: f32,
    oy: f32,
    side: f32,
    color: [u8; 4],
) {
    rasterize_geometry(icon.geometry(), image, ox, oy, side, color);
}

fn rasterize_geometry(
    geometry: &Geometry,
    image: &mut image::RgbaImage,
    ox: f32,
    oy: f32,
    side: f32,
    color: [u8; 4],
) {
    let scale = side / VIEWPORT;
    let half = (VIEWPORT_STROKE * scale / 2.0).max(0.7);

    for polygon in &geometry.fill {
        for py in 0..image.height() {
            for px in 0..image.width() {
                let point = [px as f32 + 0.5, py as f32 + 0.5];
                if point_in_polygon(point, polygon, ox, oy, scale) {
                    blend(image, px, py, [color[0], color[1], color[2], 140]);
                }
            }
        }
    }

    for line in &geometry.stroke {
        let mut segments: Vec<([f32; 2], [f32; 2])> = line
            .points
            .windows(2)
            .map(|pair| {
                (
                    to_screen(pair[0], ox, oy, scale),
                    to_screen(pair[1], ox, oy, scale),
                )
            })
            .collect();
        if line.closed {
            if let (Some(first), Some(last)) = (line.points.first(), line.points.last()) {
                segments.push((
                    to_screen(*last, ox, oy, scale),
                    to_screen(*first, ox, oy, scale),
                ));
            }
        }
        for (a, b) in segments {
            for py in 0..image.height() {
                for px in 0..image.width() {
                    let distance = segment_distance([px as f32 + 0.5, py as f32 + 0.5], a, b);
                    if distance <= half {
                        blend(image, px, py, color);
                    }
                }
            }
        }
    }
}

fn to_screen(point: [f32; 2], ox: f32, oy: f32, scale: f32) -> [f32; 2] {
    [ox + point[0] * scale, oy + point[1] * scale]
}

fn point_in_polygon(point: [f32; 2], polygon: &Polyline, ox: f32, oy: f32, scale: f32) -> bool {
    let mut inside = false;
    let mut previous = polygon.points.len() - 1;
    for current in 0..polygon.points.len() {
        let a = to_screen(polygon.points[current], ox, oy, scale);
        let b = to_screen(polygon.points[previous], ox, oy, scale);
        if (a[1] > point[1]) != (b[1] > point[1])
            && point[0] < (b[0] - a[0]) * (point[1] - a[1]) / (b[1] - a[1]) + a[0]
        {
            inside = !inside;
        }
        previous = current;
    }
    inside
}

fn segment_distance(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let ab = [b[0] - a[0], b[1] - a[1]];
    let length_squared = ab[0] * ab[0] + ab[1] * ab[1];
    let t = if length_squared <= 1e-6 {
        0.0
    } else {
        (((p[0] - a[0]) * ab[0] + (p[1] - a[1]) * ab[1]) / length_squared).clamp(0.0, 1.0)
    };
    let closest = [a[0] + ab[0] * t, a[1] + ab[1] * t];
    ((p[0] - closest[0]).powi(2) + (p[1] - closest[1]).powi(2)).sqrt()
}

fn blend(image: &mut image::RgbaImage, x: u32, y: u32, color: [u8; 4]) {
    let pixel = image.get_pixel_mut(x, y);
    let alpha = color[3] as f32 / 255.0;
    for channel in 0..3 {
        pixel[channel] =
            (pixel[channel] as f32 * (1.0 - alpha) + color[channel] as f32 * alpha) as u8;
    }
}
