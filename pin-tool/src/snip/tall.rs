//! 长图预览：整图降采样、分块纹理与视口绘制。
//!
//! 这里只放「长图模式」的状态与几何；拼接算法在 `scroll`，覆盖层的输入、
//! 标注与导出仍在 `mod.rs`。拆出原因：`TallView` / `draw_tall` / `enter_tall`
//! 已占 400 余行，和选区/标注逻辑只共享 `SnipApp` 的底图与标注列表。

use super::*;
use image::imageops;

/// 长图预览的一张全图纹理（已按 `tex_scale` 降采样）。
struct Preview {
    /// 纹理像素 / 图像像素（≤ 1）。绘制和马赛克采样都要乘它。
    tex_scale: f32,
    tiles: Vec<Tile>,
}

/// 整图降采样结果，供背景纹理与马赛克预览共用。
///
/// 为什么缓存：用户经常先看背景、之后再第一次启用马赛克。没有这份缓存时，
/// 马赛克纹理的 `ensure_previews` 会对整张长图（4K×2 万像素约 7600 万像素）
/// 再跑一次 Triangle 重采样，UI 线程会明显卡顿。缓存与 `tex_scale` 同生命周期：
/// 只有倍率变化（窗口尺寸/DPI）才重建，`TallView` 换图/销毁时一起释放。
///
/// `tex_scale >= 1`（1:1）不缓存：那种情况下的「降采样」就是整图克隆，留着会让
/// 一张完整长图常驻 CPU 内存；直接用原图即可。
struct Downsampled {
    tex_scale: f32,
    image: RgbaImage,
}

/// 当前画面本身是长图时，切回“当前画面”需要重建的视口参数。
///
/// 只保存显示所需的信息：图像本身由 `SnipApp::live_image` 持有，这里不复制像素。
#[derive(Clone, Copy)]
pub(super) struct LiveTall {
    pub(super) frames: u32,
    pub(super) stop: StopReason,
}

/// 长图预览状态：视口几何 + 整图预览纹理。
///
/// 全图纹理对 2 万像素高的长图会超过 GPU 上限，按全分辨率上传还要几百 MB，
/// 因此预览先按屏幕显示所需的分辨率降采样（`scroll::preview_downscale`），
/// 再按 `max_texture_side` 切块上传。纹理覆盖整张长图，滚动/重绘都不需要重建。
pub(super) struct TallView {
    image_w: u32,
    image_h: u32,
    frames: u32,
    stop: StopReason,
    /// 是否来自历史回放：回放的底图没有帧数/结束原因，信息条改说「历史长图」。
    replayed: bool,
    /// 父模块（输入换算、滚轮）也要读视口，因此对 `snip` 可见。
    pub(super) viewport: Option<Viewport>,
    /// 整图降采样缓存；`bg` 与 `mosaic` 都从它派生，避免整图重复重采样。
    downsampled: Option<Downsampled>,
    bg: Option<Preview>,
    mosaic: Option<Preview>,
    /// 测试用：整图降采样的重建次数，用来断言缓存命中（生产构建里不存在）。
    #[cfg(test)]
    downsample_builds: u32,
}

impl TallView {
    fn new(image: &RgbaImage, frames: u32, stop: StopReason) -> Self {
        let (image_w, image_h) = image.dimensions();
        Self {
            image_w,
            image_h,
            frames,
            stop,
            replayed: false,
            viewport: None,
            downsampled: None,
            bg: None,
            mosaic: None,
            #[cfg(test)]
            downsample_builds: 0,
        }
    }

    fn viewport(&self) -> &Viewport {
        self.viewport.as_ref().expect("长图视口应在绘制前同步")
    }

    /// 按真实 surface 尺寸创建/更新视口；尺寸不变时保留滚动位置。
    ///
    /// 父模块的 `sync_surface` 会在每帧调用，因此对 `snip` 可见。
    pub(super) fn sync(&mut self, screen_w: f32, screen_h: f32) {
        if screen_w <= 1.0 || screen_h <= 1.0 {
            return;
        }
        if let Some(viewport) = &self.viewport {
            let (w, h) = viewport.screen_size();
            if (w - screen_w).abs() < 0.5 && (h - screen_h).abs() < 0.5 {
                return;
            }
        }
        let fraction = self
            .viewport
            .as_ref()
            .map(|viewport| {
                if viewport.max_offset() > 0.0 {
                    viewport.offset() / viewport.max_offset()
                } else {
                    0.0
                }
            })
            .unwrap_or(0.0);
        if let Some(mut viewport) =
            Viewport::new(self.image_w as f32, self.image_h as f32, screen_w, screen_h)
        {
            viewport.set_offset(fraction * viewport.max_offset());
            self.viewport = Some(viewport);
        }
    }

    /// 按当前显示分辨率准备背景/马赛克预览纹理。
    ///
    /// 只在降采样倍数变化（窗口尺寸/DPI 变化）时重建；`needs_mosaic == false`
    /// 时释放马赛克纹理（4K 全图预览约 33MB 显存，没有理由留到出口），但保留
    /// 整图降采样缓存 —— 下次启用马赛克不该再对整张长图重采样一遍。
    fn ensure_previews(
        &mut self,
        ctx: &egui::Context,
        image: &RgbaImage,
        max: u32,
        ppp: f32,
        needs_mosaic: bool,
    ) {
        let tex_scale = 1.0 / scroll::preview_downscale(self.viewport().scale(), ppp) as f32;
        let bg_stale = self.bg.as_ref().map(|preview| preview.tex_scale) != Some(tex_scale);
        let mosaic_stale = needs_mosaic
            && self.mosaic.as_ref().map(|preview| preview.tex_scale) != Some(tex_scale);
        if !bg_stale && !mosaic_stale {
            if !needs_mosaic && self.mosaic.is_some() {
                // 马赛克标注已全部撤销：立刻释放整套 NEAREST 纹理。
                self.mosaic = None;
            }
            return;
        }
        // 降采样只做一次并缓存：背景与马赛克预览共用同一张缩小后的图。
        //
        // 缓存只在倍率变化时重建；`bg` 已经有纹理、用户之后才第一次切到
        // 马赛克工具时，这里直接复用旧结果，不再对整张长图重采样（OPT-3）。
        if tex_scale >= 1.0 {
            // 1:1 的「降采样」等于整图克隆，缓存没有收益（还可能常驻上百 MB）。
            self.downsampled = None;
        } else if self.downsampled.as_ref().map(|cached| cached.tex_scale) != Some(tex_scale) {
            self.downsampled = Some(Downsampled {
                tex_scale,
                image: downsample(image, tex_scale),
            });
            #[cfg(test)]
            {
                self.downsample_builds += 1;
            }
        }
        let preview: &RgbaImage = if tex_scale >= 1.0 {
            image
        } else {
            self.downsampled
                .as_ref()
                .map(|cached| &cached.image)
                .expect("降采样缓存必须在上方写入")
        };
        if bg_stale {
            self.bg = Some(Preview {
                tex_scale,
                tiles: build_tiles(ctx, "tall-bg", preview, max, TextureOptions::LINEAR),
            });
        }
        if needs_mosaic {
            let pix = pixelated(preview, mosaic_block(tex_scale));
            self.mosaic = Some(Preview {
                tex_scale,
                tiles: build_tiles(ctx, "tall-mosaic", &pix, max, TextureOptions::NEAREST),
            });
        } else {
            self.mosaic = None;
        }
    }

    /// 图片在屏幕上的可见矩形；图片短于屏幕时只覆盖图片本身。
    fn image_rect(&self, screen: Rect) -> Rect {
        let viewport = self.viewport();
        let top = (screen.min.y + viewport.content_y()).max(screen.min.y);
        let bottom = (screen.min.y
            + viewport.content_y()
            + (self.image_h as f32 - viewport.offset()) * viewport.scale())
        .min(screen.max.y)
        .max(top);
        let left = screen.min.x + viewport.content_x();
        Rect::from_min_max(
            Pos2::new(left, top),
            Pos2::new(left + viewport.content_width(), bottom),
        )
    }

    /// 长图像素 (0,0) 在屏幕上的位置（点）。
    fn content_origin(&self, screen: Rect) -> Vec2 {
        let viewport = self.viewport();
        Vec2::new(
            screen.min.x + viewport.content_x(),
            screen.min.y + viewport.content_y() - viewport.offset() * viewport.scale(),
        )
    }
}

/// 按 `tex_scale`（≤ 1）缩小整张长图；1:1 时只克隆一份。
///
/// 用 `Triangle` 而不是 `Lanczos3`：预览是按显示分辨率取样的，过滤器的差别
/// 在屏幕上不可见，但 4K×2 万像素的 Lanczos 会明显更慢。
fn downsample(image: &RgbaImage, tex_scale: f32) -> RgbaImage {
    let (w, h) = image.dimensions();
    if tex_scale >= 1.0 {
        return image.clone();
    }
    let nw = ((w as f32 * tex_scale).round() as u32).max(1);
    let nh = ((h as f32 * tex_scale).round() as u32).max(1);
    imageops::resize(image, nw, nh, imageops::FilterType::Triangle)
}

/// 预览里的马赛克块大小（纹理像素）。
///
/// 必须随降采样倍率一起缩放，否则预览的颗粒会比全分辨率导出细 `k` 倍。
fn mosaic_block(tex_scale: f32) -> u32 {
    ((MOSAIC_BLOCK as f32 * tex_scale).round() as u32).max(2)
}

impl SnipApp {
    /// 用一张刚拼好的长图进入标注阶段。
    ///
    /// 选区固定为整张图，导出仍走现有 `export::build`；纵向浏览由 `TallView`
    /// 的视口负责。长图模式下「重选 / 加减区域 / OCR / 滚动截图」都不显示：
    /// 选区就是整页，重选没有意义，也不能在长图底图上再发起一次滚动拼接。
    ///
    /// 同时记录 `live_tall`：回放历史后按 `.` 回到“当前画面”时要据此恢复视口，
    /// 而不是把长图当成一张超高的普通底图。
    pub fn enter_tall(
        &mut self,
        image: Arc<RgbaImage>,
        origin: (i32, i32),
        frames: u32,
        stop: StopReason,
    ) {
        self.live_image = image.clone();
        self.live_origin = origin;
        self.live_tall = Some(LiveTall { frames, stop });
        self.install_tall(image, origin, frames, stop, false);
        self.history_pos = None;
    }

    /// 回放一条历史长图：整图选区 + 视口浏览，直接进入标注阶段。
    ///
    /// 与 [`Self::enter_tall`] 的区别是不碰 `live_image` / `live_tall`：
    /// 当前 F1 抓到的画面要保留，按 `.` 才能回到它。长图回放同样**不提供**
    /// 「重选 / 加减区域 / 滚动截图」——底图是已拼好的整页，选区固定为整图。
    pub fn enter_tall_history(
        &mut self,
        image: Arc<RgbaImage>,
        origin: (i32, i32),
        history_pos: usize,
    ) {
        // 历史记录没有帧数/结束原因；信息条会走「历史长图」分支。
        self.install_tall(image, origin, 0, StopReason::User, true);
        self.history_pos = Some(history_pos);
    }

    /// 安装一张长图底图并清空选区之外的编辑状态。
    fn install_tall(
        &mut self,
        image: Arc<RgbaImage>,
        origin: (i32, i32),
        frames: u32,
        stop: StopReason,
        replayed: bool,
    ) {
        let (width, height) = image.dimensions();
        self.screen.image = image;
        self.screen.x = origin.0;
        self.screen.y = origin.1;
        let mut tall = TallView::new(&self.screen.image, frames, stop);
        tall.replayed = replayed;
        self.tall = Some(tall);
        self.scroll = None;
        self.sel = Some(Selection {
            x0: 0.0,
            y0: 0.0,
            x1: width as f32,
            y1: height as f32,
        });
        // 长图选区固定为整图：形状必须清掉，否则续接的加减区域会在整图上开洞。
        self.region = None;
        self.region_edit = None;
        self.phase = Phase::Annotate;
        self.annotations.clear();
        self.history.clear();
        self.draft = None;
        self.text_edit = None;
        self.sel_drag = None;
        self.shape_drag = None;
        // 与 `replace_base` 同口径：底图已经换了，旧的全屏底图纹理和马赛克纹理
        // 都不再对应任何可见像素，留着会让上一张 4K 纹理整场长图驻留（SNP-10）。
        self.bg_tiles.clear();
        self.mosaic_tiles.clear();
        self.mosaic_region_key = None;
        self.mosaic_anchor = None;
        self.tiles_ready = false;
        self.toast = None;
    }

    /// 长图像素 → 屏幕点（全局坐标）。
    pub(super) fn image_to_screen(&self, point: (f32, f32), screen_rect: Rect) -> Pos2 {
        if let Some(viewport) = self.tall.as_ref().and_then(|tall| tall.viewport.as_ref()) {
            let (x, y) = viewport.image_to_screen(point);
            screen_rect.min + Vec2::new(x, y)
        } else {
            self.to_pt(point) + screen_rect.min.to_vec2()
        }
    }

    pub(super) fn tall_image_rect(&self, screen_rect: Rect) -> Option<Rect> {
        self.tall
            .as_ref()
            .filter(|tall| tall.viewport.is_some())
            .map(|tall| tall.image_rect(screen_rect))
    }

    /// 长图绘制：只上传可见行，所有标注经过视口原点换算。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_tall(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        screen_rect: Rect,
        hover: Option<Pos2>,
        alt: bool,
        shift: bool,
        undo: &mut bool,
        redo: &mut bool,
        finish: &mut Option<(Action, bool)>,
    ) {
        if self.tall.as_ref().map(|tall| tall.viewport.is_none()) != Some(false) {
            return;
        }
        let needs_mosaic = self.needs_mosaic();
        let max = ctx.input(|i| i.max_texture_side).clamp(256, 4096) as u32;
        let image = self.screen.image.clone();
        let mut toast = None;

        {
            let ppp = ctx.pixels_per_point().max(0.5);
            let tall = self.tall.as_mut().expect("tall");
            tall.ensure_previews(ctx, &image, max, ppp, needs_mosaic);
        }

        let tall = self.tall.as_ref().expect("tall");
        let viewport = tall.viewport();
        let rows = viewport.visible_rows();
        let image_rect = tall.image_rect(screen_rect);
        let clipped = painter.with_clip_rect(image_rect);
        let origin = tall.content_origin(screen_rect);
        let crop_h = rows.1.saturating_sub(rows.0);

        // 长图之外的桌面区域压暗；图片本身覆盖在上面。
        painter.rect_filled(screen_rect, 0.0, Color32::from_black_alpha(170));

        if crop_h > 0 {
            if let Some(bg) = &tall.bg {
                let dst = Rect::from_min_size(
                    Pos2::new(
                        image_rect.left(),
                        screen_rect.min.y
                            + viewport.content_y()
                            + (rows.0 as f32 - viewport.offset()) * viewport.scale(),
                    ),
                    Vec2::new(viewport.content_width(), crop_h as f32 * viewport.scale()),
                );
                // 纹理是整图降采样后的结果：源坐标要按 `tex_scale` 换算成纹理像素。
                let scale = bg.tex_scale;
                draw_region(
                    &clipped,
                    &bg.tiles,
                    (
                        0.0,
                        rows.0 as f32 * scale,
                        tall.image_w as f32 * scale,
                        rows.1 as f32 * scale,
                    ),
                    dst,
                );
            }
        }

        // 马赛克预览覆盖整张长图（降采样后），原点在图像 (0,0)，采样要乘 tex_scale。
        let (mosaic_tiles, mosaic_tex_scale): (&[Tile], f32) = match &tall.mosaic {
            Some(mosaic) => (&mosaic.tiles, mosaic.tex_scale),
            None => (&[], 1.0),
        };
        for shape in self.annotations.shapes() {
            draw_shape(
                &clipped,
                shape,
                self.scale,
                mosaic_tiles,
                origin,
                (0.0, 0.0),
                mosaic_tex_scale,
            );
        }
        if let Some(index) = self.annotations.selected() {
            if let Some(shape) = self.annotations.shapes().get(index) {
                let (x0, y0, x1, y1) = shape.bounds();
                let a = Pos2::new(origin.x + x0 / self.scale, origin.y + y0 / self.scale);
                let b = Pos2::new(origin.x + x1 / self.scale, origin.y + y1 / self.scale);
                clipped.rect_stroke(
                    Rect::from_two_pos(a, b),
                    0.0,
                    Stroke::new(1.0_f32, Color32::from_rgb(0, 122, 255)),
                    egui::StrokeKind::Outside,
                );
            }
        }
        if let Some(draft) = &self.draft {
            draw_shape(
                &clipped,
                draft,
                self.scale,
                mosaic_tiles,
                origin,
                (0.0, 0.0),
                mosaic_tex_scale,
            );
        }

        // 顶部信息条 + 右侧滚动条；都不参与导出。
        let info_rect = Rect::from_min_size(
            screen_rect.min + Vec2::new(8.0, 8.0),
            Vec2::new(400.0, 24.0),
        );
        let (image_w, image_h) = viewport.image_size();
        painter.rect_filled(info_rect, 4.0, Color32::from_black_alpha(180));
        let info = if tall.replayed {
            format!(
                "历史长图 · {}×{} · 滚轮浏览，可标注",
                image_w as u32, image_h as u32
            )
        } else {
            format!(
                "长图 · {} 帧 · {}×{} · {}",
                tall.frames,
                image_w as u32,
                image_h as u32,
                tall.stop.label()
            )
        };
        painter.text(
            info_rect.left_center() + Vec2::new(8.0, 0.0),
            Align2::LEFT_CENTER,
            info,
            FontId::proportional(13.0),
            Color32::WHITE,
        );
        if viewport.max_offset() > 0.0 {
            let track = Rect::from_min_max(
                Pos2::new(screen_rect.right() - 10.0, screen_rect.top() + 8.0),
                Pos2::new(screen_rect.right() - 4.0, screen_rect.bottom() - 8.0),
            );
            painter.rect_filled(track, 3.0, Color32::from_white_alpha(30));
            let thumb_h = (track.height() * viewport.visible_fraction())
                .max(24.0)
                .min(track.height());
            let thumb_y = track.top() + (track.height() - thumb_h) * viewport.scroll_fraction();
            painter.rect_filled(
                Rect::from_min_size(
                    Pos2::new(track.left(), thumb_y),
                    Vec2::new(track.width(), thumb_h),
                ),
                3.0,
                Color32::from_white_alpha(160),
            );
        }

        if alt && hover.map(|p| image_rect.contains(p)).unwrap_or(false) {
            toast = magnifier::draw(
                painter,
                magnifier::MagnifierInput {
                    hover,
                    cursor_px: self.cursor_px,
                    shift,
                    image: &self.screen.image,
                    tiles: tall
                        .bg
                        .as_ref()
                        .map(|bg| bg.tiles.as_slice())
                        .unwrap_or(&[]),
                    tile_origin: (0.0, 0.0),
                    tile_scale: tall.bg.as_ref().map(|bg| bg.tex_scale).unwrap_or(1.0),
                    scale: self.scale,
                    screen_rect,
                },
                ctx.input(|i| i.key_pressed(egui::Key::C)),
            );
        }

        // 用上一帧实测的尺寸定位：类目/行数（三行或两行）变化后第一帧可能偏一点，
        // 下一帧就修正，比硬编码常量可靠。
        let size = self.toolbar_size;
        let x = (screen_rect.center().x - size.x / 2.0).clamp(
            screen_rect.left() + 4.0,
            (screen_rect.right() - size.x - 4.0).max(screen_rect.left() + 4.0),
        );
        let y = (screen_rect.bottom() - size.y - 8.0).max(screen_rect.top() + 4.0);
        let (actions, measured) = toolbar::draw(
            ctx,
            Pos2::new(x, y),
            toolbar::ToolbarState {
                tool: self.tool,
                color: self.color,
                width: self.width,
                scroll: None,
                // 长图不做 OCR：超长选区上传价值低、识别质量差。
                ocr: false,
                // 长图选区固定为整图，「重选」没有意义。
                reselect: false,
                // 长图不支持加减区域：选区固定为整图。
                region: None,
                can_undo: self.history.can_undo(),
                can_redo: self.history.can_redo(),
            },
        );
        self.note_toolbar_size(ctx, size, measured);
        if let Some(text) = toast {
            self.set_toast(text);
        }
        self.apply_toolbar_actions(&actions, undo, redo, finish);
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;
    use image::Rgba;

    #[test]
    fn downsample_keeps_one_to_one_when_scale_is_one() {
        let img = RgbaImage::from_pixel(100, 500, Rgba([1, 2, 3, 255]));
        let out = downsample(&img, 1.0);
        assert_eq!(out.dimensions(), (100, 500));
        assert_eq!(out.as_raw(), img.as_raw(), "1:1 时不能重采样");
    }

    #[test]
    fn downsample_scales_both_axes_and_never_below_one_pixel() {
        // 用小图验证比例数学：384×2000 与 3840×20000 的比值一致，但只占 3MB。
        let img = RgbaImage::from_pixel(384, 2000, Rgba([9, 9, 9, 255]));
        assert_eq!(downsample(&img, 1.0 / 6.0).dimensions(), (64, 333));

        // 极小图也不能缩成 0：纹理边长必须 ≥ 1。
        let one = RgbaImage::from_pixel(1, 1, Rgba([0, 0, 0, 255]));
        assert_eq!(downsample(&one, 1.0 / 64.0).dimensions(), (1, 1));
    }

    #[test]
    fn mosaic_block_follows_the_preview_scale() {
        assert_eq!(mosaic_block(1.0), MOSAIC_BLOCK);
        assert_eq!(mosaic_block(0.5), MOSAIC_BLOCK / 2);
        // `pixelated` 的下限是 2 个纹理像素。
        assert_eq!(mosaic_block(1.0 / 64.0), 2);
    }

    #[test]
    fn tall_previews_build_the_downsample_once_per_scale() {
        let ctx = egui::Context::default();
        let image = RgbaImage::from_pixel(64, 400, Rgba([9, 8, 7, 255]));
        let mut tall = TallView::new(&image, 1, StopReason::User);
        tall.sync(32.0, 200.0);
        assert!(tall.viewport.is_some(), "视口必须建立后才能准备预览");

        // 先只建背景纹理：此时还没启用马赛克。
        tall.ensure_previews(&ctx, &image, 4096, 1.0, false);
        let tex_scale = tall
            .downsampled
            .as_ref()
            .expect("应缓存降采样结果")
            .tex_scale;
        assert!(tex_scale < 1.0, "长图预览应当降采样");
        assert_eq!(tall.downsample_builds, 1);

        // 第一次启用马赛克：必须复用缓存，而不是对整张长图再重采样一次。
        tall.ensure_previews(&ctx, &image, 4096, 1.0, true);
        assert_eq!(tall.downsample_builds, 1, "启用马赛克不能重新降采样");
        assert!(tall.mosaic.is_some(), "启用后必须有马赛克纹理");
        assert_eq!(tall.downsampled.as_ref().unwrap().tex_scale, tex_scale);

        // 撤销马赛克只释放纹理，缓存留给下一次启用。
        tall.ensure_previews(&ctx, &image, 4096, 1.0, false);
        assert!(tall.mosaic.is_none());
        assert_eq!(tall.downsample_builds, 1, "释放马赛克纹理不能丢缓存");

        // 倍率变化（窗口尺寸/DPI 变化）才重建缓存。
        tall.sync(16.0, 100.0);
        tall.ensure_previews(&ctx, &image, 4096, 1.0, true);
        assert_eq!(tall.downsample_builds, 2, "倍率变化必须重建降采样");
        assert_ne!(tall.downsampled.as_ref().unwrap().tex_scale, tex_scale);
    }
}
