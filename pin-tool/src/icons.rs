//! 工具栏图标：把 SVG path 子集渲染成 egui 折线。
//!
//! 为什么不用图标字体：项目只加载系统 CJK 字体（见 `font.rs`），换成图标字体
//! 就意味着「换一个图标 = 换一份字体字节」。这里每个图标只是一组 24×24 视口的
//! SVG `d` 字符串，**替换图标 = 替换下面的字符串常量**，不动渲染代码。
//!
//! 支持的 path 命令：`M/L/H/V/C/S/Q/T/A/Z`（大小写 = 绝对/相对）。
//! `A` 按 SVG 规范做端点→圆心换算后折线采样，因此 Lucide / Tabler / Feather 这类
//! 圆角描边图标可以整条 `d` 直接粘过来；`<circle>` / `<rect>` 这类元素要先改写成
//! 等价 path（本文件里的常量已经改好，`ELLIPSE` 就是从 `<ellipse>` 改的）。
//!
//! 只渲染描边 + 少量填充（马赛克的格子），不解析 `fill-rule`/渐变/变换：
//! 图标数据里有 `transform` 时请先自己算进坐标。
//!
//! 路径数据来源：Lucide（ISC，https://lucide.dev），视图 24×24、线宽 2。

use std::sync::OnceLock;

use eframe::egui;
use egui::{Color32, Pos2, Rect, Stroke, Vec2};

use crate::model::Tool;

// 图标目检（仅测试）：换完图标跑 `cargo test write_preview_png` 看一眼。
#[cfg(test)]
mod preview;

/// 图标的数据源视图边长（Lucide / Tabler / Feather 都是 24）。
const VIEWPORT: f32 = 24.0;
/// 视口内的描边宽度。Lucide 是 2：画到 18px 时正好 1.5px。
const VIEWPORT_STROKE: f32 = 2.0;

/// 一个图标：若干条描边路径 + 若干块填充路径，单位都是 `VIEWPORT` 视口坐标。
///
/// 解析结果缓存在 `geometry` 里（`OnceLock`），第一次绘制时算，之后每帧零解析。
pub struct Icon {
    stroke: &'static [&'static str],
    fill: &'static [&'static str],
    geometry: OnceLock<Geometry>,
}

impl Icon {
    const fn stroke(paths: &'static [&'static str]) -> Self {
        Self {
            stroke: paths,
            fill: &[],
            geometry: OnceLock::new(),
        }
    }

    const fn with_fill(stroke: &'static [&'static str], fill: &'static [&'static str]) -> Self {
        Self {
            stroke,
            fill,
            geometry: OnceLock::new(),
        }
    }

    fn geometry(&self) -> &Geometry {
        self.geometry
            .get_or_init(|| Geometry::parse(self.stroke, self.fill))
    }

    /// 把图标画进 `rect` 的内接正方形（保持 24×24 比例，不拉伸）。
    pub fn draw(&self, painter: &egui::Painter, rect: Rect, tint: Color32) {
        let side = rect.width().min(rect.height());
        if side <= 0.0 {
            return;
        }
        let scale = side / VIEWPORT;
        let origin = rect.center() - Vec2::splat(VIEWPORT * scale / 2.0);
        let to_screen = |p: [f32; 2]| -> Pos2 { origin + Vec2::new(p[0] * scale, p[1] * scale) };

        let geometry = self.geometry();
        for polygon in &geometry.fill {
            if polygon.points.len() < 3 {
                continue;
            }
            let points: Vec<Pos2> = polygon.points.iter().map(|p| to_screen(*p)).collect();
            painter.add(egui::Shape::convex_polygon(
                points,
                tint.gamma_multiply(0.55),
                Stroke::NONE,
            ));
        }

        // 屏幕上至少 0.8px：缩到 12px 的图标也不会淡到看不见。
        let stroke = Stroke::new((VIEWPORT_STROKE * scale).max(0.8), tint);
        for polyline in &geometry.stroke {
            if polyline.points.len() < 2 {
                continue;
            }
            let points: Vec<Pos2> = polyline.points.iter().map(|p| to_screen(*p)).collect();
            if polyline.closed {
                painter.add(egui::Shape::closed_line(points, stroke));
            } else {
                painter.add(egui::Shape::line(points, stroke));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 图标常量：想换图标就改这里的 path 字符串。
// ---------------------------------------------------------------------------

/// 矩形：方块描边。
pub static RECT: Icon = Icon::stroke(&["M3 3h18v18H3z"]);
/// 椭圆：`<ellipse cx="12" cy="12" rx="10" ry="7">` 的两段弧。
pub static ELLIPSE: Icon = Icon::stroke(&["M2 12a10 7 0 1 0 20 0a10 7 0 1 0-20 0"]);
/// 直线：对角斜线（Lucide `slash` 收进内边距，避免贴到按钮边）。
pub static LINE: Icon = Icon::stroke(&["M5 19 19 5"]);
/// 箭头：Lucide `arrow-up-right`。
pub static ARROW: Icon = Icon::stroke(&["M7 7h10v10", "M7 17 17 7"]);
/// 铅笔：Lucide `pencil`。
pub static PENCIL: Icon = Icon::stroke(&[
    "M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z",
    "m15 5 4 4",
]);
/// 荧光笔：Lucide `highlighter`。
pub static MARKER: Icon = Icon::stroke(&[
    "m9 11-6 6v3h9l3-3",
    "m22 12-4.6 4.6a2 2 0 0 1-2.8 0l-5.2-5.2a2 2 0 0 1 0-2.8L14 4",
]);
/// 马赛克：方格 + 两块填充格（像素化的视觉暗示）。
pub static MOSAIC: Icon = Icon::with_fill(
    &[
        "M3 3h18v18H3z",
        "M3 9h18",
        "M3 15h18",
        "M9 3v18",
        "M15 3v18",
    ],
    &["M3 3h6v6H3z", "M9 15h6v6H9z"],
);
/// 文字：Lucide `type`。
pub static TEXT: Icon = Icon::stroke(&[
    "M12 4v16",
    "M4 7V5a1 1 0 0 1 1-1h14a1 1 0 0 1 1 1v2",
    "M9 20h6",
]);
/// 橡皮：Lucide `eraser`。
pub static ERASER: Icon = Icon::stroke(&[
    "M21 21H8a2 2 0 0 1-1.42-.587l-3.994-3.999a2 2 0 0 1 0-2.828l10-10a2 2 0 0 1 2.829 0l5.999 6a2 2 0 0 1 0 2.828L12.834 21",
    "m5.082 11.09 8.828 8.828",
]);
/// 撤销：Lucide `undo-2`。
pub static UNDO: Icon = Icon::stroke(&[
    "M9 14 4 9l5-5",
    "M4 9h10.5a5.5 5.5 0 0 1 5.5 5.5a5.5 5.5 0 0 1-5.5 5.5H11",
]);
/// 重做：Lucide `redo-2`。
pub static REDO: Icon = Icon::stroke(&[
    "m15 14 5-5-5-5",
    "M20 9H9.5A5.5 5.5 0 0 0 4 14.5A5.5 5.5 0 0 0 9.5 20H13",
]);
/// 滚动截图（自绘）：竖版「长页」+ 向下箭头，表示截取比一屏更长的内容。
///
/// 为什么不用 Lucide `file-down`：那是「下载到文件」的语义；这里要表达的是
/// 「页面还在往下延伸」，所以把页面画成明显竖长、箭头占据其中大部分高度。
pub static SCROLL: Icon = Icon::stroke(&["M6 3h12v18H6z", "M12 6v10.5", "m8.5 13 3.5 3.5 3.5-3.5"]);
/// 复制：Lucide `copy`（`<rect rx=2>` 已改写成等价 path）。
pub static COPY: Icon = Icon::stroke(&[
    "M10 8h10a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H10a2 2 0 0 1-2-2V10a2 2 0 0 1 2-2z",
    "M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2",
]);
/// 保存到文件：Lucide `save`（软盘符号，跨平台通用）。
pub static SAVE: Icon = Icon::stroke(&[
    "M15.2 3a2 2 0 0 1 1.4.6l3.8 3.8a2 2 0 0 1 .6 1.4V19a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z",
    "M17 21v-7a1 1 0 0 0-1-1H8a1 1 0 0 0-1 1v7",
    "M7 3v4a1 1 0 0 0 1 1h7",
]);
/// OCR：Lucide `scan-text`（四角取景框 + 三行文字），截图工具里最通用的文字识别符号。
pub static OCR: Icon = Icon::stroke(&[
    "M3 7V5a2 2 0 0 1 2-2h2",
    "M17 3h2a2 2 0 0 1 2 2v2",
    "M21 17v2a2 2 0 0 1-2 2h-2",
    "M7 21H5a2 2 0 0 1-2-2v-2",
    "M7 8h8",
    "M7 12h10",
    "M7 16h6",
]);
/// 贴图：Lucide `pin`（图钉）。贴到屏幕上就是这个语义；用「图片」图标会和保存混淆。
pub static PIN: Icon = Icon::stroke(&[
    "M12 17v5",
    "M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z",
]);
/// 关闭 / 放弃本次截图：Lucide `x`。
pub static CLOSE: Icon = Icon::stroke(&["M18 6 6 18", "m6 6 12 12"]);

/// 标注工具 → 图标。新增 `Tool` 变体时这里必须一起补，编译器会提醒。
pub fn for_tool(tool: Tool) -> &'static Icon {
    match tool {
        Tool::Rect => &RECT,
        Tool::Ellipse => &ELLIPSE,
        Tool::Line => &LINE,
        Tool::Arrow => &ARROW,
        Tool::Pencil => &PENCIL,
        Tool::Marker => &MARKER,
        Tool::Mosaic => &MOSAIC,
        Tool::Text => &TEXT,
        Tool::Eraser => &ERASER,
    }
}

// ---------------------------------------------------------------------------
// SVG path 解析（只覆盖图标需要的子集）
// ---------------------------------------------------------------------------

/// 解析后的图标几何。
#[derive(Default)]
struct Geometry {
    stroke: Vec<Polyline>,
    fill: Vec<Polyline>,
}

impl Geometry {
    fn parse(stroke: &[&str], fill: &[&str]) -> Self {
        Self {
            stroke: stroke.iter().flat_map(|d| parse_path(d)).collect(),
            fill: fill.iter().flat_map(|d| parse_path(d)).collect(),
        }
    }
}

struct Polyline {
    points: Vec<[f32; 2]>,
    closed: bool,
}

/// 按 SVG path 语法解析一条 `d`，返回若干条折线（每条独立的子路径一条）。
fn parse_path(d: &str) -> Vec<Polyline> {
    let mut scanner = Scanner::new(d);
    let mut out: Vec<Polyline> = Vec::new();
    let mut points: Vec<[f32; 2]> = Vec::new();
    let mut current = [0.0f32, 0.0];
    let mut subpath_start = [0.0f32, 0.0];
    // 上一段曲线的第二控制点，供 S/T 的反射使用。
    let mut last_cubic_ctrl: Option<[f32; 2]> = None;
    let mut last_quad_ctrl: Option<[f32; 2]> = None;
    let mut command: Option<u8> = None;

    /// 结束当前子路径：点数够才保留，然后把点集清空。
    fn flush(out: &mut Vec<Polyline>, points: &mut Vec<[f32; 2]>, closed: bool) {
        if points.len() >= 2 {
            out.push(Polyline {
                points: std::mem::take(points),
                closed,
            });
        } else {
            points.clear();
        }
    }

    while scanner.ready() {
        let before = scanner.pos;
        if let Some(cmd) = scanner.command() {
            command = Some(cmd);
        }
        let Some(cmd) = command else {
            // 第一个 token 不是命令：非法输入，直接放弃，避免死循环。
            break;
        };
        let relative = cmd.is_ascii_lowercase();
        let base = if relative { current } else { [0.0, 0.0] };
        match cmd.to_ascii_uppercase() {
            b'M' => {
                let Some(x) = scanner.number() else { break };
                let Some(y) = scanner.number() else { break };
                let point = [base[0] + x, base[1] + y];
                flush(&mut out, &mut points, false);
                points.push(point);
                current = point;
                subpath_start = point;
                // 后续裸坐标对按 L/l 处理（SVG 规范）。
                command = Some(if relative { b'l' } else { b'L' });
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'L' => {
                let (Some(x), Some(y)) = (scanner.number(), scanner.number()) else {
                    break;
                };
                current = [base[0] + x, base[1] + y];
                points.push(current);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'H' => {
                let Some(x) = scanner.number() else { break };
                current = [base[0] + x, current[1]];
                points.push(current);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'V' => {
                let Some(y) = scanner.number() else { break };
                current = [current[0], base[1] + y];
                points.push(current);
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'C' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                ) else {
                    break;
                };
                let ctrl1 = [base[0] + x1, base[1] + y1];
                let ctrl2 = [base[0] + x2, base[1] + y2];
                let end = [base[0] + x, base[1] + y];
                push_cubic(&mut points, current, ctrl1, ctrl2, end);
                current = end;
                last_cubic_ctrl = Some(ctrl2);
                last_quad_ctrl = None;
            }
            b'S' => {
                let (Some(x2), Some(y2), Some(x), Some(y)) = (
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                ) else {
                    break;
                };
                // 没有前一段曲线时反射点取当前点（等价于控制点退化）。
                let ctrl1 = match last_cubic_ctrl {
                    Some(ctrl) => [2.0 * current[0] - ctrl[0], 2.0 * current[1] - ctrl[1]],
                    None => current,
                };
                let ctrl2 = [base[0] + x2, base[1] + y2];
                let end = [base[0] + x, base[1] + y];
                push_cubic(&mut points, current, ctrl1, ctrl2, end);
                current = end;
                last_cubic_ctrl = Some(ctrl2);
                last_quad_ctrl = None;
            }
            b'Q' => {
                let (Some(x1), Some(y1), Some(x), Some(y)) = (
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                ) else {
                    break;
                };
                let ctrl = [base[0] + x1, base[1] + y1];
                let end = [base[0] + x, base[1] + y];
                push_quad(&mut points, current, ctrl, end);
                current = end;
                last_quad_ctrl = Some(ctrl);
                last_cubic_ctrl = None;
            }
            b'T' => {
                let (Some(x), Some(y)) = (scanner.number(), scanner.number()) else {
                    break;
                };
                let ctrl = match last_quad_ctrl {
                    Some(prev) => [2.0 * current[0] - prev[0], 2.0 * current[1] - prev[1]],
                    None => current,
                };
                let end = [base[0] + x, base[1] + y];
                push_quad(&mut points, current, ctrl, end);
                current = end;
                last_quad_ctrl = Some(ctrl);
                last_cubic_ctrl = None;
            }
            b'A' => {
                let (Some(rx), Some(ry), Some(rotation), Some(large), Some(sweep)) = (
                    scanner.number(),
                    scanner.number(),
                    scanner.number(),
                    scanner.flag(),
                    scanner.flag(),
                ) else {
                    break;
                };
                let (Some(x), Some(y)) = (scanner.number(), scanner.number()) else {
                    break;
                };
                let end = [base[0] + x, base[1] + y];
                push_arc(&mut points, current, rx, ry, rotation, large, sweep, end);
                current = end;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            b'Z' => {
                flush(&mut out, &mut points, true);
                current = subpath_start;
                last_cubic_ctrl = None;
                last_quad_ctrl = None;
            }
            _ => break,
        }
        // 外部粘贴/手改的非法 `d`（例如 `Z` 后跟裸数字）会让这一轮什么都不消费；
        // 不设进展检查就会在原地死转（L23）。
        if scanner.pos == before {
            break;
        }
    }
    flush(&mut out, &mut points, false);
    out
}

/// 折线化三次贝塞尔：步数按控制多边形长度取，短图标也不会糊。
fn push_cubic(out: &mut Vec<[f32; 2]>, p0: [f32; 2], p1: [f32; 2], p2: [f32; 2], p3: [f32; 2]) {
    let approx = dist(p0, p1) + dist(p1, p2) + dist(p2, p3);
    let steps = ((approx / 1.2).ceil() as usize).clamp(6, 32);
    for i in 1..=steps {
        let t = i as f32 / steps as f32;
        let u = 1.0 - t;
        let x = u * u * u * p0[0]
            + 3.0 * u * u * t * p1[0]
            + 3.0 * u * t * t * p2[0]
            + t * t * t * p3[0];
        let y = u * u * u * p0[1]
            + 3.0 * u * u * t * p1[1]
            + 3.0 * u * t * t * p2[1]
            + t * t * t * p3[1];
        out.push([x, y]);
    }
}

fn push_quad(out: &mut Vec<[f32; 2]>, p0: [f32; 2], p1: [f32; 2], p2: [f32; 2]) {
    let approx = dist(p0, p1) + dist(p1, p2);
    let steps = ((approx / 1.2).ceil() as usize).clamp(4, 24);
    for i in 1..=steps {
        let t = i as f32 / steps as f32;
        let u = 1.0 - t;
        out.push([
            u * u * p0[0] + 2.0 * u * t * p1[0] + t * t * p2[0],
            u * u * p0[1] + 2.0 * u * t * p1[1] + t * t * p2[1],
        ]);
    }
}

/// 折线化椭圆弧（SVG 规范 F.6.5 的端点参数化 → 圆心参数化）。
///
/// 图标里的弧多是「半圆 / 圆角」，采样密度按弧长估，24 视口下足够平滑。
#[allow(clippy::too_many_arguments)]
fn push_arc(
    out: &mut Vec<[f32; 2]>,
    from: [f32; 2],
    rx: f32,
    ry: f32,
    rotation_deg: f32,
    large_arc: bool,
    sweep: bool,
    to: [f32; 2],
) {
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    // 半径为 0 时规范要求退化成直线。
    if rx < 1e-6 || ry < 1e-6 {
        out.push(to);
        return;
    }
    let phi = rotation_deg.to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();
    let dx = (from[0] - to[0]) / 2.0;
    let dy = (from[1] - to[1]) / 2.0;
    let x1 = cos_phi * dx + sin_phi * dy;
    let y1 = -sin_phi * dx + cos_phi * dy;

    // 半径太小画不到终点：按规范等比放大。
    let lambda = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry);
    if lambda > 1.0 {
        let scale = lambda.sqrt();
        rx *= scale;
        ry *= scale;
    }

    let denominator = rx * rx * y1 * y1 + ry * ry * x1 * x1;
    let numerator = rx * rx * ry * ry - denominator;
    let mut coefficient = if denominator.abs() < 1e-12 {
        0.0
    } else {
        (numerator / denominator).max(0.0).sqrt()
    };
    if large_arc == sweep {
        coefficient = -coefficient;
    }
    let cx1 = coefficient * rx * y1 / ry;
    let cy1 = -coefficient * ry * x1 / rx;
    let cx = cos_phi * cx1 - sin_phi * cy1 + (from[0] + to[0]) / 2.0;
    let cy = sin_phi * cx1 + cos_phi * cy1 + (from[1] + to[1]) / 2.0;

    let start_angle = ((y1 - cy1) / ry).atan2((x1 - cx1) / rx);
    let end_angle = ((-y1 - cy1) / ry).atan2((-x1 - cx1) / rx);
    let mut delta = end_angle - start_angle;
    if !sweep && delta > 0.0 {
        delta -= std::f32::consts::TAU;
    } else if sweep && delta < 0.0 {
        delta += std::f32::consts::TAU;
    }

    let steps = (((delta.abs() * rx.max(ry)) / 1.2).ceil() as usize).clamp(8, 48);
    for i in 1..=steps {
        let angle = start_angle + delta * (i as f32 / steps as f32);
        let (sin_a, cos_a) = angle.sin_cos();
        out.push([
            cx + rx * cos_a * cos_phi - ry * sin_a * sin_phi,
            cy + rx * cos_a * sin_phi + ry * sin_a * cos_phi,
        ]);
    }
}

fn dist(a: [f32; 2], b: [f32; 2]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt()
}

/// SVG path 的极简词法扫描器：只认命令字母、数字和 `A` 的 0/1 标志位。
struct Scanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            pos: 0,
        }
    }

    /// 跳过分隔符，返回是否还有有效输入。
    fn ready(&mut self) -> bool {
        while matches!(
            self.bytes.get(self.pos),
            Some(b' ' | b'\t' | b'\r' | b'\n' | b',')
        ) {
            self.pos += 1;
        }
        self.pos < self.bytes.len()
    }

    /// 读一个命令字母（没有就返回 `None`，调用方沿用上一个命令）。
    fn command(&mut self) -> Option<u8> {
        match self.bytes.get(self.pos) {
            Some(b) if b.is_ascii_alphabetic() => {
                self.pos += 1;
                Some(*b)
            }
            _ => None,
        }
    }

    fn number(&mut self) -> Option<f32> {
        self.ready();
        let start = self.pos;
        if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
            self.pos += 1;
        }
        let mut has_digit = false;
        while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
            self.pos += 1;
            has_digit = true;
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                self.pos += 1;
                has_digit = true;
            }
        }
        if !has_digit {
            self.pos = start;
            return None;
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            let saved = self.pos;
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                while matches!(self.bytes.get(self.pos), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            } else {
                self.pos = saved;
            }
        }
        std::str::from_utf8(&self.bytes[start..self.pos])
            .ok()?
            .parse()
            .ok()
    }

    /// 弧标志位：规范允许 `1` 与后续数字紧贴（如 `a10 10 0 1 020 0`）。
    fn flag(&mut self) -> Option<bool> {
        self.ready();
        match self.bytes.get(self.pos) {
            Some(b'0') => {
                self.pos += 1;
                Some(false)
            }
            Some(b'1') => {
                self.pos += 1;
                Some(true)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(polylines: &[Polyline]) -> (f32, f32, f32, f32) {
        let mut min = (f32::MAX, f32::MAX);
        let mut max = (f32::MIN, f32::MIN);
        for line in polylines {
            for point in &line.points {
                min.0 = min.0.min(point[0]);
                min.1 = min.1.min(point[1]);
                max.0 = max.0.max(point[0]);
                max.1 = max.1.max(point[1]);
            }
        }
        (min.0, min.1, max.0, max.1)
    }

    #[test]
    fn malformed_tokens_after_close_do_not_loop_forever() {
        // L23：`Z` 不消费 token，后面跟裸数字时解析器必须放弃而不是原地死转。
        let lines = parse_path("M0 0 L10 0 L10 10 Z 5 5");
        assert!(!lines.is_empty(), "已经解析出的部分要保留");
        assert_eq!(lines[0].points.first(), Some(&[0.0, 0.0]));
    }

    #[test]
    fn closed_square_path_becomes_closed_polyline() {
        let polylines = parse_path("M3 3h18v18H3z");
        assert_eq!(polylines.len(), 1);
        assert!(polylines[0].closed);
        assert_eq!(polylines[0].points.len(), 4);
        assert_eq!(polylines[0].points[1], [21.0, 3.0]);
        assert_eq!(polylines[0].points[2], [21.0, 21.0]);
    }

    #[test]
    fn relative_commands_accumulate_from_current_point() {
        let polylines = parse_path("M5 19 19 5");
        // M 之后的裸坐标对按 L 处理。
        assert_eq!(polylines.len(), 1);
        assert_eq!(polylines[0].points, vec![[5.0, 19.0], [19.0, 5.0]]);

        let relative = parse_path("m5 5 l5 0 l0 5");
        assert_eq!(
            relative[0].points,
            vec![[5.0, 5.0], [10.0, 5.0], [10.0, 10.0]]
        );
    }

    #[test]
    fn arcs_stay_inside_the_viewport_and_hit_both_endpoints() {
        // 椭圆图标由两段 180° 弧拼成。
        let polylines = parse_path(ELLIPSE_PATH);
        let (min_x, min_y, max_x, max_y) = bounds(&polylines);
        assert!((min_x - 2.0).abs() < 0.2, "min_x = {min_x}");
        assert!((max_x - 22.0).abs() < 0.2, "max_x = {max_x}");
        assert!((min_y - 5.0).abs() < 0.2, "min_y = {min_y}");
        assert!((max_y - 19.0).abs() < 0.2, "max_y = {max_y}");
        let last = *polylines[0].points.last().unwrap();
        assert!((last[0] - 2.0).abs() < 0.2 && (last[1] - 12.0).abs() < 0.2);
    }

    #[test]
    fn every_tool_icon_parses_into_visible_geometry() {
        for tool in Tool::all() {
            assert_visible(tool.label(), for_tool(tool));
        }
    }

    #[test]
    fn chrome_icons_parse_into_visible_geometry() {
        // 工具栏里非标注工具的图标：撤销/重做与行3 的输出动作。
        assert_visible("撤销", &UNDO);
        assert_visible("重做", &REDO);
        assert_visible("复制", &COPY);
        assert_visible("保存", &SAVE);
        assert_visible("OCR", &OCR);
        assert_visible("贴图", &PIN);
        assert_visible("滚动截图", &SCROLL);
        assert_visible("关闭", &CLOSE);
    }

    /// 图标必须有描边、且点都在画布附近（允许 2px 线宽的轻微越界）。
    fn assert_visible(name: &str, icon: &Icon) {
        let geometry = icon.geometry();
        assert!(!geometry.stroke.is_empty(), "{name} 的图标没有描边路径");
        for line in &geometry.stroke {
            assert!(line.points.len() >= 2, "{name} 有退化的路径");
            for point in &line.points {
                assert!(
                    (-2.0..=26.0).contains(&point[0]) && (-2.0..=26.0).contains(&point[1]),
                    "{name} 的路径点越界：{point:?}"
                );
            }
        }
    }

    #[test]
    fn undo_and_redo_icons_are_mirror_images() {
        // 两个图标包围盒相同是正常的（互为镜像），这里要求包围盒左右对称、
        // 且点集不完全相同（否则两个按钮长得一模一样）。
        let (u_min_x, _, u_max_x, _) = bounds(&UNDO.geometry().stroke);
        let (r_min_x, _, r_max_x, _) = bounds(&REDO.geometry().stroke);
        assert!(
            (u_min_x - (VIEWPORT - r_max_x)).abs() < 0.5
                && (u_max_x - (VIEWPORT - r_min_x)).abs() < 0.5,
            "撤销/重做应左右镜像：undo=({u_min_x}, {u_max_x}) redo=({r_min_x}, {r_max_x})"
        );
        let undo: Vec<[f32; 2]> = UNDO
            .geometry()
            .stroke
            .iter()
            .flat_map(|line| line.points.iter().copied())
            .collect();
        let redo: Vec<[f32; 2]> = REDO
            .geometry()
            .stroke
            .iter()
            .flat_map(|line| line.points.iter().copied())
            .collect();
        assert_ne!(undo, redo, "撤销/重做不能画成同一个图标");
    }

    /// 与 `ELLIPSE` 常量保持一致：测试里直接引字符串，避免常量改名后失效。
    const ELLIPSE_PATH: &str = "M2 12a10 7 0 1 0 20 0a10 7 0 1 0-20 0";
}
