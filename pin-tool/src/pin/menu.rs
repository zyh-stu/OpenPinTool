//! 贴图右键菜单：共享状态、锚点定位与独立 viewport 渲染。
//!
//! 菜单只通过 `MenuShared` 与主窗口交互；动作执行（复制/另存为/OCR/关闭等）
//! 仍在 `pin::mod` 的 `PinApp` 里，菜单本身不持有 `PinApp`。

use super::*;

/// 右键菜单 viewport 的窗口标题。
///
/// 菜单也是本进程的可见顶层窗口；主窗口句柄失效时若只按“有标题”枚举，区域
/// 管理会落到菜单窗口上（PIN-7）。这里给它一个显式名字，枚举时排除。
pub(super) const MENU_WINDOW_TITLE: &str = "pin-tool-pin-menu";

/// 右键菜单开在独立 viewport 里：贴图窗口再小也不会把菜单下半截剪掉。
///
/// 与主窗口只通过 [`MenuShared`] 通信——`show_viewport_deferred` 的回调必须
/// `'static`，拿不到 `PinApp`，所以“用户点了什么”用共享枚举回传主线程执行。
const MENU_GAP: f32 = 2.0;
/// 首次开窗的尺寸估计。菜单内容量出来后由主循环用真实尺寸更新 builder。
/// 这个尺寸只用于「隐藏」的测量窗口（见 `show_menu_viewport` 的 `painted`），
/// 用户看不到，所以宁大勿小：宽度要能放下最长的「空白区域：透明 + 鼠标穿透」，
/// 否则首帧会折行并量出一个偏窄的宽度。
pub(super) const MENU_EST_SIZE: egui::Vec2 = egui::vec2(230.0, 200.0);

/// 不透明窗口（wgpu / 无合成器或 EGL-first 的 X11）不能靠固定偏大的窗口
/// 尺寸来规避翻页 resize：多出来的区域会被填成菜单底色，在最后一项下面露出
/// 一块明显的空白。改为量出根菜单的真实尺寸并让缩放页均匀撑满同一高度，
/// 这样既不出现空白块，也不在翻到缩放页时重建交换链。
const MENU_ZOOM_ROWS: usize = 5; // 4 个预设缩放 + 返回

/// 缩放页比根菜单少的行数均摊到 5 个控件间距上，使两页总高度一致。
fn zoom_item_spacing(root_rows: usize, row_h: f32) -> f32 {
    let missing = root_rows.saturating_sub(MENU_ZOOM_ROWS) as f32;
    if missing > 0.0 && row_h > 0.0 {
        missing * row_h / 5.0
    } else {
        0.0
    }
}

/// 菜单项动作。菜单窗口只记录选择，真正执行在主窗口线程（能拿到 `ctx`）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum MenuAction {
    Copy,
    CopyPath,
    SaveAs,
    Ocr,
    Zoom(f32),
    ToggleHole,
    Close,
    Destroy,
}

/// 菜单当前页。独立 viewport 里不叠二级弹层（仍会被窗口边界剪掉），
/// 「缩放」改成同窗口翻页，根菜单与缩放页共用同一个窗口。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum MenuPage {
    #[default]
    Root,
    Zoom,
}

/// 主窗口与菜单 viewport 的共享状态。
#[derive(Default)]
pub(super) struct MenuShared {
    pub(super) open: bool,
    pub(super) action: Option<MenuAction>,
    pub(super) page: MenuPage,
    /// 打开菜单时的锚点（屏幕点，右键位置）。
    pub(super) anchor: Pos2,
    /// 锚点所在显示器的可用区域；取不到时不做边界钳制（见 `menu_work_area`）。
    pub(super) work: Option<Rect>,
    /// 菜单内容量出的尺寸；主循环据此调整窗口大小与位置。
    pub(super) size: Option<egui::Vec2>,
    /// 根菜单首次实测出的窗口尺寸（点）。缩放页沿用这个高度，通过增加行距
    /// 填满窗口，既不在窗口可见后 resize，也不在「返回」下面留空白块。
    pub(super) root_size: Option<egui::Vec2>,
    /// 菜单项单行高度（点），用于计算缩放页需要补足的额外行距。
    pub(super) menu_row_height: Option<f32>,
    /// 是否已经「按实测尺寸、在隐藏状态下」完整绘制过一帧。
    ///
    /// wgpu(D3D12) 的交换链不透明：窗口一创建就可见的话，估算尺寸里多出来的
    /// 区域在第一次 present 之前是黑的，随后 resize 到实测尺寸时会看到黑边
    /// 逐帧收缩（见 `docs/pitfalls.md` 11.20）。所以菜单窗口先隐藏，量完尺寸、
    /// 按该尺寸画完一帧，才允许 `with_visible(true)`。
    pub(super) painted: bool,
    /// 是否已经拿到过焦点。只有拿过焦点，才把“失去焦点”当成点击外部关闭
    /// （Windows 后台进程创建窗口时可能没能抢到前台，直接判丢焦点会秒关）。
    pub(super) seen_focus: bool,
    /// 关闭后是否把焦点还给贴图窗口：菜单自己吃掉了焦点，不还回去的话
    /// 按完「复制」再按 Esc 就关不掉贴图（Esc 发给了别的窗口）。
    /// 点击外部关闭时不还焦点，否则会把用户刚点的窗口抢回来。
    pub(super) focus_back: bool,
    /// 打开时的状态快照：菜单打开期间贴图不会再变，渲染文案直接用它。
    pub(super) hole_mask: bool,
    pub(super) hole_clear: bool,
    pub(super) zoom: f32,
    /// 菜单内容宽度的缓存：标签量宽依赖字体样式，打开期间不变（L8）。
    pub(super) content_width: Option<f32>,
}

/// 菜单 viewport 的句柄。
pub(super) struct MenuHandle {
    pub(super) shared: Arc<Mutex<MenuShared>>,
    pub(super) id: egui::ViewportId,
}

/// 菜单左上角：默认贴在锚点右下方；放不下就翻到左/上侧，再钳进显示器可用区域。
///
/// `work` 为 `None`（拿不到显示器信息）时保持原位置——宁可挨一点边，
/// 也不要把菜单挪到错误的坐标（多屏下用错的显示器尺寸会把菜单推到别的屏幕）。
pub(super) fn place_menu(anchor: Pos2, size: egui::Vec2, work: Option<Rect>) -> Pos2 {
    let mut pos = anchor + egui::vec2(MENU_GAP, MENU_GAP);
    if let Some(work) = work {
        if pos.x + size.x > work.max.x {
            pos.x = anchor.x - MENU_GAP - size.x;
        }
        if pos.y + size.y > work.max.y {
            pos.y = anchor.y - MENU_GAP - size.y;
        }
        // 菜单比显示器还宽/高时贴住左上角，至少保证第一项可见。
        pos.x = pos
            .x
            .clamp(work.min.x, (work.max.x - size.x).max(work.min.x));
        pos.y = pos
            .y
            .clamp(work.min.y, (work.max.y - size.y).max(work.min.y));
    }
    pos
}

/// 锚点所在显示器的可用区域（点）。Windows 用工作区（排除任务栏）；
/// 其他平台用 xcap 的显示器矩形，拿不到就返回 `None`。
#[cfg(windows)]
pub(super) fn menu_work_area(anchor: Pos2, ppp: f32) -> Option<Rect> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    let point = POINT {
        x: (anchor.x * ppp).round() as i32,
        y: (anchor.y * ppp).round() as i32,
    };
    let mut info: MONITORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    if monitor.is_null() || unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
        return None;
    }
    let work = info.rcWork;
    Some(Rect::from_min_max(
        Pos2::new(work.left as f32 / ppp, work.top as f32 / ppp),
        Pos2::new(work.right as f32 / ppp, work.bottom as f32 / ppp),
    ))
}

/// Wayland 不允许客户端定位窗口，钳制也落不到目标位置，直接交给合成器。
#[cfg(not(windows))]
pub(super) fn menu_work_area(anchor: Pos2, ppp: f32) -> Option<Rect> {
    if crate::platform::is_wayland() {
        return None;
    }
    let px = (anchor.x * ppp).round() as i32;
    let py = (anchor.y * ppp).round() as i32;
    for monitor in xcap::Monitor::all().ok()? {
        let (x, y, w, h) = (
            monitor.x().ok()?,
            monitor.y().ok()?,
            monitor.width().ok()?,
            monitor.height().ok()?,
        );
        if px >= x && px < x + w as i32 && py >= y && py < y + h as i32 {
            return Some(Rect::from_min_max(
                Pos2::new(x as f32 / ppp, y as f32 / ppp),
                Pos2::new((x + w as i32) as f32 / ppp, (y + h as i32) as f32 / ppp),
            ));
        }
    }
    None
}

/// 菜单行宽：本页最长标签的文字宽度 + 左右内边距。
///
/// `ui.button` 的点击区只有文字那么宽，短标签右侧的空白点了没反应；菜单里
/// 需要整行可点，所以先量出最长标签，再把所有行的最小宽度统一到它。
/// 用 `layout_no_wrap` 而不是依赖按钮的自动宽度：菜单宽度必须由内容决定，
/// 不能反过来受当前窗口宽度（`wrap_mode = Extend` 只是禁止折行）影响。
fn menu_row_width(ui: &egui::Ui, labels: &[&str]) -> f32 {
    let font_id = egui::TextStyle::Button.resolve(ui.style());
    let padding = ui.spacing().button_padding.x * 2.0;
    labels
        .iter()
        .map(|label| {
            ui.fonts(|fonts| {
                fonts
                    .layout_no_wrap((*label).to_owned(), font_id.clone(), Color32::PLACEHOLDER)
                    .size()
                    .x
            })
        })
        .fold(0.0_f32, f32::max)
        + padding
}

/// 整行可点的菜单项：宽度统一到 `width`，高度交给按钮按文字自然量出。
/// 返回 `Response` 是为了量出实际行高，供缩放页把较短内容均匀撑满同一窗口。
fn menu_item(ui: &mut egui::Ui, label: &str, width: f32) -> egui::Response {
    ui.add(egui::Button::new(label).min_size(egui::vec2(width, 0.0)))
}

/// 菜单 viewport 的每帧渲染：量尺寸、画菜单项、把选择写回共享状态。
pub(super) fn menu_viewport_ui(ctx: &egui::Context, shared: &Arc<Mutex<MenuShared>>) {
    let (open, page, hole_mask, hole_clear, zoom, cached_width, root_size, menu_row_height) = {
        let s = shared.lock().unwrap();
        (
            s.open,
            s.page,
            s.hole_mask,
            s.hole_clear,
            s.zoom,
            s.content_width,
            s.root_size,
            s.menu_row_height,
        )
    };
    if !open {
        return;
    }

    // 菜单窗口是直角矩形，菜单本身也必须画成直角：`Frame::menu` 默认 6pt 圆角，
    // 圆角外的区域没有填充（保持清屏色 [0,0,0,0]），透明后端在这套 DWM 环境下会
    // 被合成成黑色（实测每角 12 个纯黑像素，见 docs/pitfalls.md 11.22）；只用
    // 窗口底色把四角补平也不够——沿圆角的**描边**仍会留下一条可见的弧线。
    // 所以这里先用窗口底色铺满 viewport（保证不存在 alpha=0 像素），再把边框
    // 改成直角并在窗口内沿单独描边（Frame 的描边居中于矩形边界，落在窗口边缘
    // 时会被裁掉一半，四条边会看起来比圆角处细）。
    ctx.layer_painter(egui::LayerId::background()).rect_filled(
        ctx.screen_rect(),
        0.0,
        ctx.style().visuals.window_fill(),
    );

    let menu_frame = egui::Frame::menu(&ctx.style())
        .shadow(egui::epaint::Shadow::NONE)
        .corner_radius(0.0)
        .stroke(Stroke::NONE);
    let mut action: Option<MenuAction> = None;
    let mut next_page = page;

    let (measured_size, measured_row_height) = egui::Area::new(egui::Id::new("pin-menu"))
        .fixed_pos(Pos2::ZERO)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            // 复刻 egui 自带右键菜单的扁平外观：无底色、无描边、紧凑行高。
            ui.spacing_mut().item_spacing.y = 0.0;
            // 不换行：菜单宽度由最长一项决定，换行会让“量尺寸 → 调窗口”
            // 陷入按当前窗口宽度折行的循环。
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            ui.style_mut().spacing.button_padding = egui::vec2(4.0, 2.0);
            let widgets = &mut ui.style_mut().visuals.widgets;
            widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
            widgets.inactive.bg_stroke = Stroke::NONE;
            widgets.hovered.bg_stroke = Stroke::NONE;
            widgets.active.bg_stroke = Stroke::NONE;

            // 统一行宽：取所有页面标签里最长的一个（含带洞菜单与缩放页最长的
            // 「800% (当前)」，并把它作为菜单内容的固定宽度。这样：
            // 1) 每一项都能整行点击；2) 翻页时菜单宽度不变；
            // 3) 不会出现「分隔线撑满当前可用宽度 → 内容宽度被锁在上一页宽度」
            //    的反馈环（缩放页因此只剩左半边可点）。
            //
            // 宽度只依赖字体样式与本进程的后端能力，打开期间不变；首帧量一次后
            // 缓存进 MenuShared，之后每帧不再 layout_no_wrap 十遍（L8）。
            let content_width = match cached_width {
                Some(width) => width,
                None => {
                    let mut labels: Vec<&str> = [
                        "复制",
                        "复制图片路径",
                        "另存为…",
                        "OCR 识别文字",
                        "缩放…",
                        "关闭",
                        "销毁",
                        "800% (当前)",
                        "返回",
                    ]
                    .to_vec();
                    if PinApp::hole_clear_supported() {
                        labels.push("空白区域：透明 + 鼠标穿透");
                        labels.push("空白区域：棋盘蒙板");
                    }
                    let width = menu_row_width(ui, &labels);
                    shared.lock().unwrap().content_width = Some(width);
                    width
                }
            };
            let root_rows = 7 + usize::from(hole_mask && PinApp::hole_clear_supported());
            let mut measured_row_height: Option<f32> = None;

            let inner = menu_frame.show(ui, |ui| {
                // 固定内容宽度（同时设 min/max）：按钮、分隔线都按它铺满。
                ui.set_width(content_width);
                // 缩放页少一/两行：把差值均摊到各控件间距，使总高度与根菜单
                // 一致。这样窗口不需要在可见后 resize（wgpu 不露黑帧），底部
                // 也不会多出一块没有内容的窗口底色。
                if page == MenuPage::Zoom {
                    if let (Some(root_size), Some(row_h)) = (root_size, menu_row_height) {
                        if root_size.y > 0.0 {
                            // 4 个缩放预设 + 分隔线 + 返回：6 个控件之间共 5 个间距。
                            let spacing = zoom_item_spacing(root_rows, row_h);
                            if spacing > 0.0 {
                                ui.spacing_mut().item_spacing.y = spacing;
                            }
                        }
                    }
                }
                match page {
                    MenuPage::Root => {
                        let resp = menu_item(ui, "复制", content_width);
                        if measured_row_height.is_none() {
                            measured_row_height = Some(resp.rect.height());
                        }
                        if resp.clicked() {
                            action = Some(MenuAction::Copy);
                        }
                        if menu_item(ui, "复制图片路径", content_width).clicked() {
                            action = Some(MenuAction::CopyPath);
                        }
                        if menu_item(ui, "另存为…", content_width).clicked() {
                            action = Some(MenuAction::SaveAs);
                        }
                        if menu_item(ui, "OCR 识别文字", content_width).clicked() {
                            action = Some(MenuAction::Ocr);
                        }
                        if menu_item(ui, "缩放…", content_width).clicked() {
                            next_page = MenuPage::Zoom;
                        }
                        if hole_mask && PinApp::hole_clear_supported() {
                            let label = if hole_clear {
                                "空白区域：棋盘蒙板"
                            } else {
                                "空白区域：透明 + 鼠标穿透"
                            };
                            if menu_item(ui, label, content_width).clicked() {
                                action = Some(MenuAction::ToggleHole);
                            }
                        }
                        ui.separator();
                        if menu_item(ui, "关闭", content_width).clicked() {
                            action = Some(MenuAction::Close);
                        }
                        if menu_item(ui, "销毁", content_width).clicked() {
                            action = Some(MenuAction::Destroy);
                        }
                    }
                    MenuPage::Zoom => {
                        for value in [0.5_f32, 1.0, 1.5, 2.0] {
                            // 不用 ✓：中文字体没有这个字形，会显示成方块。
                            let label = if (value - zoom).abs() < 0.01 {
                                format!("{:.0}% (当前)", value * 100.0)
                            } else {
                                format!("{:.0}%", value * 100.0)
                            };
                            if menu_item(ui, &label, content_width).clicked() {
                                action = Some(MenuAction::Zoom(value));
                            }
                        }
                        ui.separator();
                        if menu_item(ui, "返回", content_width).clicked() {
                            next_page = MenuPage::Root;
                        }
                    }
                }
            });
            // 直角边框画在窗口内沿（`StrokeKind::Inside`）：居中描边落在窗口
            // 边界上会被裁掉一半，内沿描边才能让四条边与四角宽度一致。
            ui.painter().rect_stroke(
                inner.response.rect,
                0.0,
                ui.visuals().window_stroke(),
                egui::StrokeKind::Inside,
            );
            (inner.response.rect.size(), measured_row_height)
        })
        .inner;

    // 根菜单记录真实尺寸；缩放页强制沿用同一窗口尺寸，避免任何可见 resize。
    let mut root_size_update = None;
    let mut row_height_update = None;
    let size = if page == MenuPage::Root {
        root_size_update = Some(measured_size);
        row_height_update = measured_row_height;
        measured_size
    } else {
        root_size.unwrap_or(measured_size)
    };

    // 内容尺寸变化时写回；主循环下一帧用真实尺寸更新窗口大小与位置。
    if size.x > 0.0 && size.y > 0.0 {
        let mut s = shared.lock().unwrap();
        if let Some(root) = root_size_update {
            s.root_size = Some(root);
        }
        if let Some(row_h) = row_height_update {
            s.menu_row_height = Some(row_h);
        }
        if s.size.is_none_or(|old| (old - size).length() > 0.5) {
            s.size = Some(size);
            crate::debug_log!("pin: menu viewport size={size:?} page={page:?}");
        }
    }
    if next_page != page {
        let mut s = shared.lock().unwrap();
        s.page = next_page;
        drop(s);
        ctx.request_repaint();
    }

    // Esc / 点击外部（失焦）关闭；动作先写回，主线程负责执行。
    let (focused, escape) = ctx.input(|i| (i.viewport().focused, i.key_pressed(egui::Key::Escape)));
    let mut s = shared.lock().unwrap();
    if focused == Some(true) {
        s.seen_focus = true;
    }
    let lost_focus = s.seen_focus && focused == Some(false);
    let mut close = false;
    if let Some(picked) = action {
        s.action = Some(picked);
        s.open = false;
        s.focus_back = true;
        close = true;
        crate::debug_log!("pin: menu pick {picked:?}");
    } else if escape {
        s.open = false;
        s.focus_back = true;
        close = true;
        crate::debug_log!("pin: menu dismiss escape");
    } else if lost_focus {
        s.open = false;
        close = true;
        crate::debug_log!("pin: menu dismiss lost_focus");
    }
    drop(s);

    if close {
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    } else {
        // 首帧的窗口是隐藏的、尺寸还是估计值。只有当前帧的屏幕尺寸与本帧量出的
        // 内容尺寸一致，才说明窗口已经 resize 到最终尺寸并且这一帧画完了；主循环
        // 下一帧才会把窗口显示出来。`size.is_some()` 只代表量到了，不代表画到了。
        let mut s = shared.lock().unwrap();
        if !s.painted {
            if let Some(size) = s.size {
                if (ctx.screen_rect().size() - size).length() <= 1.0 {
                    s.painted = true;
                    crate::debug_log!("pin: menu viewport painted at {size:?}");
                    // 首帧是放在屏幕外画的；先移到锚点，再显示，避免 Windows 上
                    // `with_visible(false)` 不生效时闪出估算尺寸的空白窗口。
                    let placed = place_menu(s.anchor, size, s.work);
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(placed));
                    // eframe 只在**创建**窗口时应用 builder 的 visible；
                    // 之后必须显式发命令。Windows 上菜单从创建起就是 visible
                    // （但放在屏幕外），这里只移位置；其他平台仍需显式显示。
                    // Windows 的 with_visible(false) 实际未生效所以看不出问题，
                    // X11 上不显式显示则窗口会永远不映射
                    // （「Ubuntu 分支没有右键菜单」的根因）。
                    #[cfg(not(windows))]
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                }
            }
        }
        drop(s);
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zoom_spacing_fills_missing_rows_evenly() {
        // 根页 7 行（无洞）比缩放页 5 行多 2 行；有洞 8 行多 3 行。
        assert_eq!(zoom_item_spacing(6, 20.0), 4.0);
        assert_eq!(zoom_item_spacing(7, 20.0), 8.0);
        assert_eq!(zoom_item_spacing(5, 20.0), 0.0);
    }
}
