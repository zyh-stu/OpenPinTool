//! 标注工具栏：三行布局的图标工具、颜色/线宽，以及选区编辑与输出动作。
//!
//! 布局（三行布局，行内按功能分组）：
//!
//! ```text
//! 行1：[9 个标注工具图标] │ [撤销] [重做]
//! 行2：[调色板 9 色] │ [− 线宽 +]
//! 行3：[重选] [＋区域] [－区域] │ [复制] [保存] [OCR] [贴图] [滚动截图] │ [关闭]
//! ```
//!
//! 行1 的工具顺序固定：矩形、椭圆、直线、箭头、铅笔、荧光笔、马赛克、文字、橡皮。
//! 行1 与行3 右侧（复制/保存/OCR/贴图/滚动截图/关闭）都是纯图标，靠 tooltip 补语义；
//! 行3 左侧的「重选」「＋/－ 区域」保留文字：这三个是选区编辑，重选还会清空标注，
//! 破坏性动作用文字才不容易误点。行3 中间的竖线也正好把「文字组」和「图标组」分开。
//!
//! 图标按钮的视觉与交互（选中底色、禁用灰态、tooltip）统一走 `icon_button`，
//! 不要为单个按钮另写一套绘制。
//!
//! 长图预览模式没有 OCR / 重选 / 滚动 / 加减区域，只排两行，四个完成动作接在行1 末尾，
//! 避免出现一条只有四个按钮的空行。
//!
//! 只负责绘制并把用户操作作为 `Actions` 返回，不直接改 `SnipApp` 状态。
//! 返回值里带一帧实测的工具栏尺寸：定位要按真实尺寸算，硬编码会在三行/两行切换时压到选区。
//!
//! 图标本身在 `crate::icons` 里（SVG path 字符串，可直接替换）。

use eframe::egui;
use egui::{Color32, Pos2, Rect, Sense, Stroke, Vec2};

use super::region::RegionOp;
use super::Action;
use crate::icons;
use crate::model::Tool;

/// 调色板（常用标注颜色）。
const PALETTE: [[u8; 4]; 9] = [
    [255, 59, 48, 255],
    [255, 149, 0, 255],
    [255, 204, 0, 255],
    [52, 199, 89, 255],
    [0, 199, 190, 255],
    [0, 122, 255, 255],
    [175, 82, 222, 255],
    [255, 255, 255, 255],
    [0, 0, 0, 255],
];

/// 图标按钮的边长（点）。比文字按钮矮一点，三行也不会太占地方。
const BUTTON_SIZE: f32 = 24.0;
/// 图标绘制区域边长（点）：四周留 3px 内边距。
const ICON_SIZE: f32 = 17.0;
/// 色块边长（点）。和图标按钮同尺寸，行2 的宽度才和行1/行3 齐平，
/// 面板不会出现右侧「缺一块」的空洞。
const SWATCH_SIZE: f32 = 23.0;

#[derive(Default)]
pub(super) struct Actions {
    pub tool: Option<Tool>,
    pub color: Option<[u8; 4]>,
    pub width: Option<f32>,
    pub undo: bool,
    pub redo: bool,
    pub finish: Option<(Action, bool)>,
    /// 用户点击「滚动截图」；是否可用由调用方传入。
    pub scroll: bool,
    /// 用户点击「重选」：放弃当前选区与标注，在同一张底图上回到圈选阶段。
    pub reselect: bool,
    /// 用户点击「＋ 区域 / － 区域」。
    pub region: Option<RegionOp>,
}

/// 工具栏的当前状态（只读快照）。
///
/// 用结构体而不是一串位置参数：三个末尾的 `bool` 在调用点全是 `true, true, idle`，
/// 顺序写反，编译器也不会报错，而扩展一个按钮就要改所有调用点。
/// 字段全是 `Copy`：无窗口测试里要在 `FnMut` 闭包中多次使用。
#[derive(Clone, Copy)]
pub(super) struct ToolbarState {
    pub(super) tool: Tool,
    pub(super) color: [u8; 4],
    pub(super) width: f32,
    /// `Some((可用, 原因))`：Windows 才有滚动截图入口，原因用作禁用时的 tooltip。
    pub(super) scroll: Option<(bool, &'static str)>,
    /// 是否显示 OCR 按钮。长图预览模式为 false：滚动长图不做 OCR。
    pub(super) ocr: bool,
    /// 是否显示「重选」按钮。长图模式为 false：选区固定为整图，重选无意义。
    pub(super) reselect: bool,
    /// 加减区域按钮：`None` = 不显示（长图），`Some(可用)` = 显示并按其启用。
    pub(super) region: Option<bool>,
    /// 撤销/重做栈是否非空：空栈时图标置灰，否则点了没反应像是坏了。
    pub(super) can_undo: bool,
    pub(super) can_redo: bool,
}

pub(super) fn draw(ctx: &egui::Context, area_pos: Pos2, state: ToolbarState) -> (Actions, Vec2) {
    let ToolbarState {
        tool,
        color,
        width,
        scroll,
        ocr,
        reselect,
        region,
        can_undo,
        can_redo,
    } = state;
    let mut actions = Actions::default();
    // 行3 是否有内容：没有就退回两行（长图模式），完成动作接在行1 末尾。
    let wide = reselect || ocr || region.is_some() || scroll.is_some();
    let mut measured = Vec2::ZERO;

    egui::Area::new("toolbar".into())
        .fixed_pos(area_pos)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.horizontal(|ui| {
                    // 图标间距 4：比默认紧凑的 3 略松，行1 宽度也刚好和行2/行3 齐平。
                    ui.spacing_mut().item_spacing.x = 5.0;
                    for candidate in Tool::all() {
                        let tooltip = format!("{}工具", candidate.label());
                        if icon_button(
                            ui,
                            icons::for_tool(candidate),
                            tool == candidate,
                            true,
                            tooltip,
                        ) {
                            actions.tool = Some(candidate);
                        }
                    }
                    ui.separator();
                    if icon_button(ui, &icons::UNDO, false, can_undo, "撤销 (Ctrl+Z)") {
                        actions.undo = true;
                    }
                    if icon_button(ui, &icons::REDO, false, can_redo, "重做 (Ctrl+Shift+Z)") {
                        actions.redo = true;
                    }
                    if !wide {
                        ui.separator();
                        output_buttons(ui, &mut actions, ocr, scroll);
                        ui.separator();
                        close_button(ui, &mut actions);
                    }
                });
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    palette(ui, &mut actions, color);
                    ui.separator();
                    width_controls(ui, &mut actions, tool, width);
                });
                if wide {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        // 选区编辑单独成组：重选会清空全部标注，不能贴着复制/保存。
                        if reselect
                            && flat_text_button(
                                ui,
                                "重选",
                                true,
                                "放弃当前选区与标注，在同一张底图上重新圈选",
                            )
                        {
                            actions.reselect = true;
                        }
                        if let Some(enabled) = region {
                            if flat_text_button(
                                ui,
                                "＋ 区域",
                                enabled,
                                "拖一个矩形并入选区；过程中可预览，Esc 取消",
                            ) {
                                actions.region = Some(RegionOp::Add);
                            }
                            if flat_text_button(
                                ui,
                                "－ 区域",
                                enabled,
                                "拖一个矩形从选区里减掉；洞是透明的，Esc 取消",
                            ) {
                                actions.region = Some(RegionOp::Subtract);
                            }
                        }
                        ui.separator();
                        output_buttons(ui, &mut actions, ocr, scroll);
                        ui.separator();
                        close_button(ui, &mut actions);
                    });
                }
            });
            // 实测尺寸：调用方下一帧用它把工具栏摆到选区右下角/上方。
            measured = ui.min_rect().size();
        });
    (actions, measured)
}

/// 输出与结束流程：复制 / 保存 / OCR / 贴图 / 滚动截图，全部为纯图标。
///
/// 顺序沿用工具栏尾部（Pin → Save → Copy）的语义分组，
/// 但把最常用的「复制」放在最左，减少长距离移动。
/// 纯图标必须靠 tooltip 补全语义（含快捷键），否则新用户认不出来。
fn output_buttons(
    ui: &mut egui::Ui,
    actions: &mut Actions,
    ocr: bool,
    scroll: Option<(bool, &'static str)>,
) {
    if icon_button(ui, &icons::COPY, false, true, "复制到剪贴板 (Ctrl+C)") {
        actions.finish = Some((Action::Copy, true));
    }
    if icon_button(ui, &icons::SAVE, false, true, "另存为…（Ctrl+S 快速保存）") {
        actions.finish = Some((Action::SaveAs, true));
    }
    if ocr
        && icon_button(
            ui,
            &icons::OCR,
            false,
            true,
            "OCR 识别文字（图片会上传到所配置的 OCR 接口）",
        )
    {
        actions.finish = Some((Action::Ocr, true));
    }
    if icon_button(ui, &icons::PIN, false, true, "贴到屏幕上 (F3)") {
        actions.finish = Some((Action::Pin, true));
    }
    if let Some((enabled, reason)) = scroll {
        if icon_button(ui, &icons::SCROLL, false, enabled, reason) {
            actions.scroll = true;
        }
    }
}

/// 「关闭」单独靠右：与贴图拉开距离，避免误点丢掉整张截图。
fn close_button(ui: &mut egui::Ui, actions: &mut Actions) {
    if icon_button(ui, &icons::CLOSE, false, true, "放弃本次截图 (Esc)") {
        actions.finish = Some((Action::Cancel, true));
    }
}

fn palette(ui: &mut egui::Ui, actions: &mut Actions, color: [u8; 4]) {
    // 色块之间留 5px：9 个色块把行2 撑到和行1/行3 同宽（三行右边缘齐平，
    // 面板右侧不会出现「缺一块」的空洞）。
    ui.spacing_mut().item_spacing.x = 5.0;
    let border = ui.visuals().text_color().gamma_multiply(0.3);
    for candidate in PALETTE {
        let (rect, response) = ui.allocate_exact_size(Vec2::splat(SWATCH_SIZE), Sense::click());
        let fill = Color32::from_rgb(candidate[0], candidate[1], candidate[2]);
        let painter = ui.painter();
        painter.rect_filled(rect, 3.0, fill);
        // 每个色块都有 1px 描边：纯白/纯黑块在浅色/深色面板上都能看出边界
        // （没有描边时白色块会和浅色面板融成一片，看起来像少了一个格子）。
        painter.rect_stroke(
            rect,
            3.0,
            Stroke::new(1.0_f32, border),
            egui::StrokeKind::Inside,
        );
        if color == candidate {
            // 选中态用「与色块对比的内描边」，不占布局空间，9 个色块位置也不会跳。
            painter.rect_stroke(
                rect.shrink(1.0),
                2.0,
                Stroke::new(2.0_f32, contrast_text(fill, border)),
                egui::StrokeKind::Inside,
            );
        }
        if response.clicked() {
            actions.color = Some(candidate);
        }
    }
}

/// 线宽 −/+。文字与马赛克不吃线宽（字号/块大小固定），这两个工具下置灰并说明原因。
fn width_controls(ui: &mut egui::Ui, actions: &mut Actions, tool: Tool, width: f32) {
    let (applies, reason) = match tool {
        Tool::Text => (false, "文字字号固定（22px），线宽不作用于文字"),
        Tool::Mosaic => (false, "马赛克块大小固定（14px），线宽不作用于马赛克"),
        _ => (true, "标注线宽"),
    };
    if ui
        .add_enabled(applies, egui::Button::new("−"))
        .on_hover_text(reason)
        .clicked()
    {
        actions.width = Some((width - 1.0).max(1.0));
    }
    ui.add_enabled(applies, egui::Label::new(format!("{width:.0}px")))
        .on_hover_text(reason);
    if ui
        .add_enabled(applies, egui::Button::new("+"))
        .on_hover_text(reason)
        .clicked()
    {
        actions.width = Some((width + 1.0).min(24.0));
    }
}

/// 图标按钮：自绘背景（选中/悬停）+ 图标，禁用态用弱化色并忽略点击。
fn icon_button(
    ui: &mut egui::Ui,
    icon: &icons::Icon,
    selected: bool,
    enabled: bool,
    tooltip: impl Into<egui::WidgetText>,
) -> bool {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(BUTTON_SIZE), sense);
    let hovered = enabled && response.hovered();
    let background = if selected {
        ui.visuals().selection.bg_fill
    } else if hovered {
        ui.visuals().widgets.hovered.weak_bg_fill
    } else {
        Color32::TRANSPARENT
    };
    if background != Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 3.0, background);
    }
    let tint = if !enabled {
        ui.visuals().weak_text_color()
    } else if selected {
        // 选中底色是主题色，图标按底色明度取黑/白，浅色主题也不会糊成一片。
        contrast_text(background, ui.visuals().text_color())
    } else {
        ui.visuals().text_color()
    };
    icon.draw(
        ui.painter(),
        Rect::from_center_size(rect.center(), Vec2::splat(ICON_SIZE)),
        tint,
    );
    let response = response.on_hover_text(tooltip);
    enabled && response.clicked()
}

/// 图标 + 文字的按钮：行3 只有「滚动截图」带图标。
///
/// 无框文字按钮：与图标按钮同一套视觉（平时无底色、悬停/按下出底色）。
///
/// 行3 如果继续用 `egui::Button`，三个文字按钮会是「凸起的框」，和右边六个无框图标
/// 放在一行里权重不一致；统一成无框后整行只有文字/图标的笔触，看起来才是一个整体。
/// 破坏性动作（重选/关闭）仍然保留文字，只是不再有框。
fn flat_text_button(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    tooltip: impl Into<egui::WidgetText>,
) -> bool {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let color = if enabled {
        ui.visuals().text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        egui::TextStyle::Button.resolve(ui.style()),
        color,
    );
    let padding = Vec2::new(5.0, 3.0);
    let size = Vec2::new(
        galley.size().x + padding.x * 2.0,
        (galley.size().y + padding.y * 2.0).max(BUTTON_SIZE),
    );
    let (rect, response) = ui.allocate_exact_size(size, sense);
    if enabled && response.hovered() {
        ui.painter()
            .rect_filled(rect, 3.0, ui.visuals().widgets.hovered.weak_bg_fill);
    }
    ui.painter().galley(
        Pos2::new(
            rect.center().x - galley.size().x / 2.0,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        color,
    );
    let response = response.on_hover_text(tooltip);
    enabled && response.clicked()
}

/// 底色上的可读文字色：按亮度阈值取黑或白。
fn contrast_text(background: Color32, fallback: Color32) -> Color32 {
    if background == Color32::TRANSPARENT {
        return fallback;
    }
    let [r, g, b, _] = background.to_srgba_unmultiplied();
    let luma = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
    if luma > 140.0 {
        Color32::BLACK
    } else {
        Color32::WHITE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(wide: bool) -> ToolbarState {
        ToolbarState {
            tool: Tool::Rect,
            color: PALETTE[0],
            width: 3.0,
            scroll: if wide { Some((true, "滚动")) } else { None },
            ocr: wide,
            reselect: wide,
            region: if wide { Some(true) } else { None },
            can_undo: wide,
            can_redo: false,
        }
    }

    /// 无窗口测量：`Context::run` 不需要 GPU/显示器，布局结果与真实帧一致。
    fn measure(state: ToolbarState) -> Vec2 {
        let ctx = egui::Context::default();
        crate::font::install(&ctx);
        let mut size = Vec2::ZERO;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let (_actions, measured) = draw(ctx, Pos2::new(10.0, 10.0), state);
            size = measured;
        });
        size
    }

    #[test]
    fn normal_mode_adds_a_third_row_and_stays_within_the_screen() {
        let wide = measure(state(true));
        let compact = measure(state(false));
        assert!(
            wide.y > compact.y + 8.0,
            "普通模式应比长图多一行：{wide:?} vs {compact:?}"
        );
        // 行3 是三者里最宽的，但必须明显小于常见分辨率宽度的一半。
        assert!(wide.x < 900.0, "工具栏太宽：{wide:?}");
        assert!(
            wide.x > 300.0 && compact.x > 300.0,
            "尺寸测量没生效：{wide:?} {compact:?}"
        );
    }

    #[test]
    fn compact_mode_keeps_finish_buttons_in_the_first_row() {
        // 长图模式没有行3：若完成动作仍单独占一行，高度会和普通模式一样。
        let compact = measure(state(false));
        let wide = measure(state(true));
        assert!(
            compact.y < wide.y,
            "长图模式应少一行：{compact:?} vs {wide:?}"
        );
    }

    /// 把工具栏渲染成 PNG（`PIN_TOOL_TOOLBAR_PREVIEW=<路径>` 时执行），用于目检比例。
    ///
    /// 本机 GDI 抓不到 GL 窗口，比例/间距问题只能靠这个离屏渲染看。
    #[test]
    fn write_toolbar_snapshot() {
        let Ok(path) = std::env::var("PIN_TOOL_TOOLBAR_PREVIEW") else {
            return;
        };
        let ppp = 2.0;
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 220.0));
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(ppp);
        crate::font::install(&ctx);
        // 实机是浅色面板（eframe 会按系统主题覆盖 `Visuals::dark`），默认按浅色出图；
        // 想看深色就设 `PIN_TOOL_TOOLBAR_THEME=dark`。
        if std::env::var("PIN_TOOL_TOOLBAR_THEME").as_deref() == Ok("dark") {
            ctx.set_visuals(egui::Visuals::dark());
        } else {
            ctx.set_visuals(egui::Visuals::light());
        }
        let mut snapshot = crate::ui_snapshot::Snapshot::new(ppp, screen);
        let mut last = None;
        // 跑三帧：Area 要两帧才拿到稳定尺寸，字体图集也是逐帧追加的。
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                // 模拟冻结的桌面底图
                ctx.layer_painter(egui::LayerId::background()).rect_filled(
                    ctx.screen_rect(),
                    0.0,
                    Color32::from_gray(38),
                );
                let (_actions, _size) = draw(ctx, Pos2::new(16.0, 16.0), state(true));
            });
            snapshot.apply_textures(&output);
            last = Some(output);
        }
        snapshot.save(
            &ctx,
            last.expect("至少跑过一帧"),
            Color32::from_gray(38),
            &path,
        );
    }
}
