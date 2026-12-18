//! 无窗口渲染 egui 帧到 PNG（仅测试）。
//!
//! 为什么需要它：本机的图形会话里 GDI（`CopyFromScreen` / `BitBlt`）抓不到 GL 渲染的
//! 窗口内容（见 `docs/pitfalls.md` §8.5），而工具栏的比例、间距这类问题必须看像素才能判断。
//! 这里不依赖 GPU：拿 `egui::Context::tessellate` 输出的三角网格，自己做一个
//! 最近邻光栅化 + 预乘 alpha 混合，足够看清布局、线宽、颜色和字。
//!
//! 局限（只用于目检，不是产品代码）：
//! - 只处理 `Primitive::Mesh`，忽略回调图元；
//! - 字体图集只支持整张上传（`pos == None`）；
//! - 没有 MSAA，抗锯齿只来自字体图集自带的覆盖率。
//!
//! 用法：在测试里跑几帧收集图集，然后 `save(...)` 出图。

use std::collections::HashMap;

use eframe::egui;
use egui::epaint::{ClippedPrimitive, Primitive, Vertex};
use egui::{Color32, Pos2, Rect, TextureId};

/// 累积的纹理图集与画布尺寸。
pub struct Snapshot {
    ppp: f32,
    width: u32,
    height: u32,
    textures: HashMap<TextureId, Texture>,
}

struct Texture {
    width: u32,
    height: u32,
    pixels: Vec<Color32>,
}

impl Snapshot {
    /// `screen_rect` 用点表示；画布按 `ppp` 放大成物理像素。
    pub fn new(ppp: f32, screen_rect: Rect) -> Self {
        Self {
            ppp,
            width: (screen_rect.width() * ppp).round() as u32,
            height: (screen_rect.height() * ppp).round() as u32,
            textures: HashMap::new(),
        }
    }

    /// 累积一帧的纹理增量（字体图集是逐帧追加的，必须跨帧合并）。
    pub fn apply_textures(&mut self, output: &egui::FullOutput) {
        for (id, delta) in &output.textures_delta.set {
            if delta.pos.is_some() {
                continue;
            }
            let [width, height] = delta.image.size();
            let pixels = match &delta.image {
                egui::ImageData::Color(image) => image.pixels.clone(),
                egui::ImageData::Font(font) => font.srgba_pixels(None).collect(),
            };
            self.textures.insert(
                *id,
                Texture {
                    width: width as u32,
                    height: height as u32,
                    pixels,
                },
            );
        }
    }

    /// 渲染最后一帧。`background` 放在最底层，模拟桌面截图。
    pub fn save(&self, ctx: &egui::Context, output: egui::FullOutput, background: Color32, path: &str) {
        let mut canvas = image::RgbaImage::from_pixel(
            self.width,
            self.height,
            image::Rgba([background.r(), background.g(), background.b(), 255]),
        );
        let primitives = ctx.tessellate(output.shapes, self.ppp);
        for ClippedPrimitive {
            clip_rect,
            primitive,
        } in primitives
        {
            let Primitive::Mesh(mesh) = primitive else {
                continue;
            };
            let Some(texture) = self.textures.get(&mesh.texture_id) else {
                continue;
            };
            let clip = Rect::from_min_max(
                Pos2::new(clip_rect.min.x * self.ppp, clip_rect.min.y * self.ppp),
                Pos2::new(clip_rect.max.x * self.ppp, clip_rect.max.y * self.ppp),
            );
            for triangle in mesh.indices.chunks_exact(3) {
                let vertices = [
                    mesh.vertices[triangle[0] as usize],
                    mesh.vertices[triangle[1] as usize],
                    mesh.vertices[triangle[2] as usize],
                ];
                self.rasterize(&mut canvas, &vertices, texture, clip);
            }
        }
        canvas.save(path).expect("write snapshot");
        eprintln!("ui snapshot written to {path}");
    }

    fn rasterize(
        &self,
        canvas: &mut image::RgbaImage,
        vertices: &[Vertex; 3],
        texture: &Texture,
        clip: Rect,
    ) {
        let p: [Pos2; 3] = vertices.map(|v| Pos2::new(v.pos.x * self.ppp, v.pos.y * self.ppp));
        let area = edge(p[0], p[1], p[2]);
        if area.abs() < 1e-6 {
            return;
        }
        let min_x = p.iter().map(|q| q.x).fold(f32::MAX, f32::min).max(clip.min.x).max(0.0);
        let max_x = p
            .iter()
            .map(|q| q.x)
            .fold(f32::MIN, f32::max)
            .min(clip.max.x)
            .min(self.width as f32);
        let min_y = p.iter().map(|q| q.y).fold(f32::MAX, f32::min).max(clip.min.y).max(0.0);
        let max_y = p
            .iter()
            .map(|q| q.y)
            .fold(f32::MIN, f32::max)
            .min(clip.max.y)
            .min(self.height as f32);
        if max_x <= min_x || max_y <= min_y {
            return;
        }
        for y in (min_y.floor() as u32)..(max_y.ceil() as u32).min(self.height) {
            for x in (min_x.floor() as u32)..(max_x.ceil() as u32).min(self.width) {
                let point = Pos2::new(x as f32 + 0.5, y as f32 + 0.5);
                // 用「同号」判定而不是固定绕向：egui 的三角两种绕向都会出现。
                let w = [
                    edge(p[1], p[2], point) / area,
                    edge(p[2], p[0], point) / area,
                    edge(p[0], p[1], point) / area,
                ];
                if w.iter().any(|value| *value < -1e-4) {
                    continue;
                }
                let uv = Pos2::new(
                    vertices[0].uv.x * w[0] + vertices[1].uv.x * w[1] + vertices[2].uv.x * w[2],
                    vertices[0].uv.y * w[0] + vertices[1].uv.y * w[1] + vertices[2].uv.y * w[2],
                );
                let vertex = multiply_channelwise(
                    [
                        vertices[0].color.to_array(),
                        vertices[1].color.to_array(),
                        vertices[2].color.to_array(),
                    ],
                    w,
                );
                let texel = texture.sample(uv);
                let source = multiply_colors(vertex, texel);
                let pixel = canvas.get_pixel_mut(x, y);
                blend_premultiplied(pixel, source);
            }
        }
    }
}

impl Texture {
    fn sample(&self, uv: Pos2) -> [u8; 4] {
        let x = ((uv.x * self.width as f32) as isize).clamp(0, self.width as isize - 1) as usize;
        let y = ((uv.y * self.height as f32) as isize).clamp(0, self.height as isize - 1) as usize;
        self.pixels[y * self.width as usize + x].to_array()
    }
}

fn edge(a: Pos2, b: Pos2, c: Pos2) -> f32 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

/// 三角形重心坐标加权（颜色 / 纹理坐标共用）。
fn multiply_channelwise(values: [[u8; 4]; 3], weights: [f32; 3]) -> [u8; 4] {
    let mut out = [0u8; 4];
    for channel in 0..4 {
        let sum = values[0][channel] as f32 * weights[0]
            + values[1][channel] as f32 * weights[1]
            + values[2][channel] as f32 * weights[2];
        out[channel] = sum.clamp(0.0, 255.0) as u8;
    }
    out
}

/// 顶点色 × 纹理色（与 GPU 的调制一致）。
fn multiply_colors(a: [u8; 4], b: [u8; 4]) -> [u8; 4] {
    let mut out = [0u8; 4];
    for channel in 0..4 {
        out[channel] = ((a[channel] as u16 * b[channel] as u16) / 255) as u8;
    }
    out
}

/// egui 的颜色是预乘 alpha 的 sRGBA，合成也就是「源 + 目标 × (1 - 源 alpha)」。
fn blend_premultiplied(destination: &mut image::Rgba<u8>, source: [u8; 4]) {    let inverse = 1.0 - source[3] as f32 / 255.0;
    for channel in 0..3 {
        let value = source[channel] as f32 + destination[channel] as f32 * inverse;
        destination[channel] = value.clamp(0.0, 255.0) as u8;
    }
    destination[3] = 255;
}
