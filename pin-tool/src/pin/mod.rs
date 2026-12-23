//! 贴图窗口：一个进程一个窗口，负责 1:1 显示、缩放、拖动与关闭/销毁。
//!
//! 整窗「鼠标穿透」已移除：它依赖另开一个 deferred viewport 当退出入口，而那个
//! 小窗在实际使用中经常不出现（位置被合成器丢到屏幕外/未创建），贴图就再也点不到。
//! 现在保留「洞/间隙透明 + 鼠标穿透」：Windows 用 `SetWindowRgn`，Linux 在
//! X11/XWayland 下用 ShapeInput（`x11_shape.rs`）；原生 Wayland 不可用。
//! 它不改变窗口自身的可交互性，右键菜单随时能切回来。
//!
//! 右键菜单本身也开在独立的 deferred viewport 里（贴图窗口很小时，菜单下半截
//! 会被窗口高度剪掉）。它与上面那个被移除的控制条不同：按需创建、锚点是鼠标位置
//! 并钳制到显示器工作区，且不承担“退出穿透”的唯一入口——即使菜单没出现，贴图
//! 仍可拖动、可 Esc/双击关闭。
//!
//! 子模块：
//! - `spec`：贴图参数（位置/缩放/临时标记），注册表与关闭栈共用
//! - `state`：注册表、显示/隐藏、关闭栈

mod menu;
mod runtime_watch;
pub mod spec;
pub mod state;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod window_style;
#[cfg(target_os = "linux")]
mod x11_shape;

use anyhow::Result;
use eframe::egui;
use egui::{Color32, Pos2, Rect, Sense, Stroke};
use image::RgbaImage;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crate::pin::spec::PinSpec;
use crate::pin::state::ClosedPin;

use menu::{
    menu_viewport_ui, menu_work_area, place_menu, MenuAction, MenuHandle, MenuShared,
    MENU_EST_SIZE, MENU_WINDOW_TITLE,
};
use runtime_watch::{should_poll, RuntimeSnapshot, RuntimeWatcher};
#[cfg(windows)]
use window_style::{
    apply_tool_window_style, find_menu_window, find_pin_window, install_menu_noactivate,
    install_pin_msglog, install_pin_popup_style, install_popup_creation_hook,
};

pub const PIN_PAD: f32 = 6.0;
/// 贴图主窗口标题：`find_pin_window` 靠它区分主窗口与菜单 viewport。
const PIN_WINDOW_TITLE: &str = "贴图";
/// 不透明后端（wgpu/D3D12 或无合成器 X11）下的留白。
///
/// D3D12 交换链/无合成器 X11 不支持透明合成，留白只能涂成实色；6pt 在 200%
/// 缩放下是 12px，看起来就是一圈很粗的黑框。取整数 2pt：1x 下四边都是
/// 2px，避免 1.5pt 被亚像素取整成一边 1px、一边 2px 的不等宽黑边。
const PIN_PAD_OPAQUE: f32 = 2.0;

/// 贴图窗四周的留白：透明后端用 [`PIN_PAD`] 画阴影，不透明后端用细边。
///
/// 暴露给 `commands`：spawn `__pin` 时必须按同一个值把“图片左上角”从屏幕点
/// 换算到窗口原点，用常量 `PIN_PAD` 的话不透明后端会整体偏 4.5pt（PIN-6）。
pub(crate) fn pin_pad() -> f32 {
    if crate::renderer::supports_transparent_windows() {
        PIN_PAD
    } else {
        PIN_PAD_OPAQUE
    }
}
/// 贴图缩放范围：10%–800%，0.1 步进之外也允许连续滚轮微调。
const ZOOM_MIN: f32 = 0.1;
const ZOOM_MAX: f32 = 8.0;
/// toast 显示时长（秒）。关闭栈写入失败时也要等这么久再销毁窗口，
/// 否则提示还没来得及画出来窗口就没了。
const TOAST_SECS: f32 = 1.8;

/// 按下后指针移动多少逻辑点才把窗口交给系统移动循环（`StartDrag`）。
///
/// 阈值太小会让轻微抖动也进入 `SC_MOVE`，太大则拖动起步发涩；4pt 与 egui
/// 自身的点击/拖拽判定接近（`MAX_CLICK_DIST`）。
const DRAG_START_DISTANCE: f32 = 4.0;

/// 运行状态（`state.json` 的显示开关、`snip-active` 的截图标记）的轮询间隔。
///
/// 拖动、缩放重试、toast、菜单打开期间窗口按 60fps 重绘，如果每帧都读这两个
/// 文件，10 张贴图约 1200 次小文件读/秒，且全部落在 UI 线程（PIN-2 / OPT-1）。
/// 显示/隐藏与截图期间的降层/恢复都是秒级交互，500ms 的滞后不可感知；空闲时由
/// `request_repaint_after` 主动唤醒，不依赖鼠标事件。
const RUNTIME_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// 洞（选区减出来的透明区域）的显示方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoleView {
    /// 棋盘蒙板：洞/间隙不透明，视觉上是一整块矩形（默认，跨平台）。
    Mask,
    /// 透明 + 鼠标穿透：洞保持真透明，窗口命中区域把洞挖掉，点击落到下层。
    ///
    /// Windows 用 `SetWindowRgn`，Linux X11/XWayland 用 XShape `ShapeInput`；
    /// 原生 Wayland 没有按像素输入区域的协议，菜单不提供该选项。
    #[cfg_attr(not(windows), allow(dead_code))]
    Clear,
}

/// 棋盘格块大小与两种颜色（图像像素）。
///
/// 为什么不填纯色：钉图会浮在任意桌面/窗口上，纯白或纯黑在某些背景上要么像
/// 「缺图」要么太扎眼；黑白棋盘是「这块不属于截图」的通用视觉语言。
const CHECKER_BLOCK: u32 = 12;
const CHECKER_DARK: [u8; 4] = [40, 40, 40, 255];
const CHECKER_LIGHT: [u8; 4] = [200, 200, 200, 255];

/// 洞在图像坐标 `(x, y)` 处的棋盘颜色。
///
/// 平铺纹理与「复制/另存为」的合成必须用同一个函数：否则屏幕上看到的棋盘
/// 和导出的棋盘会错位半格。
fn hole_color(x: u32, y: u32) -> [u8; 4] {
    let cell = (x / CHECKER_BLOCK).wrapping_add(y / CHECKER_BLOCK) % 2;
    if cell == 0 {
        CHECKER_LIGHT
    } else {
        CHECKER_DARK
    }
}

/// 棋盘格平铺纹理：2×2 个块，`NEAREST_REPEAT` 让它在图片范围内无缝重复。
///
/// 24 = 2 × 12：偶数个块才能首尾接上，否则平铺接缝处会出现同色相邻。
fn checker_texture(ctx: &egui::Context) -> egui::TextureHandle {
    let side = CHECKER_BLOCK * 2;
    let mut pixels = RgbaImage::new(side, side);
    for (x, y, pixel) in pixels.enumerate_pixels_mut() {
        *pixel = image::Rgba(hole_color(x, y));
    }
    let color =
        egui::ColorImage::from_rgba_unmultiplied([side as usize, side as usize], pixels.as_raw());
    ctx.load_texture(
        "pin-hole-checker",
        color,
        egui::TextureOptions::NEAREST_REPEAT,
    )
}

/// 把洞矩形内的透明像素填成棋盘色（蒙板模式下「复制/另存为」所见即所得）。
///
/// 结果与「逐像素扫全图、alpha==0 就填」完全一致：洞矩形由
/// [`transparent_rects`] 从同一份 alpha 导出，矩形之外不可能有透明像素。
fn fill_holes(img: &RgbaImage, holes: &[[i32; 4]]) -> RgbaImage {
    let mut out = img.clone();
    let (width, height) = out.dimensions();
    for [x, y, w, h] in holes {
        let x0 = (*x).clamp(0, width as i32) as u32;
        let y0 = (*y).clamp(0, height as i32) as u32;
        let x1 = (*x + *w).clamp(0, width as i32) as u32;
        let y1 = (*y + *h).clamp(0, height as i32) as u32;
        for py in y0..y1 {
            for px in x0..x1 {
                let pixel = out.get_pixel_mut(px, py);
                if pixel[3] == 0 {
                    *pixel = image::Rgba(hole_color(px, py));
                }
            }
        }
    }
    out
}

/// 贴图窗口当前应采用的比例：窗口拖到不同 DPI 显示器后必须跟着更新。
///
/// Windows 用 winit 的实时 `ppp`（它跟随窗口所在显示器）；XWayland 上
/// `ppp` 恒为表面缩放（常见 2.0），真实分数缩放由合成器下采样，仍沿用 spawn 时
/// 探测到的旧值（见 `update` 里的 XWayland 说明）。
fn target_ui_scale(ppp: f32, spec_scale: f32) -> f32 {
    #[cfg(target_os = "linux")]
    {
        let _ = ppp;
        spec_scale.max(0.1)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = spec_scale;
        ppp.max(0.1)
    }
}

/// 把 alpha==0 的像素合并成矩形（图像本地坐标，半开区间）。
///
/// 贴图只知道「哪些像素是洞」：按行把连续透明像素并成区间，再纵向合并相同
/// 区间，得到能直接喂给 Win32 窗口区域的矩形列表。洞来自矩形加减，因此结果
/// 通常与选区里的洞一一对应。
fn transparent_rects(img: &RgbaImage) -> Vec<[i32; 4]> {
    let (width, height) = img.dimensions();
    // 直接按行读 RGBA 的 alpha 通道：4K 图有 830 万像素，`get_pixel` 的
    // 逐像素边界检查在这里纯属额外开销；结果与逐像素读取完全相同。
    let raw = img.as_raw();
    let stride = width as usize * 4;
    // (x0, x1, y0, h)：正在向下延伸的洞。
    let mut open: Vec<(i32, i32, i32, i32)> = Vec::new();
    let mut done: Vec<[i32; 4]> = Vec::new();
    for y in 0..height {
        let row = &raw[y as usize * stride..(y as usize + 1) * stride];
        let alpha_at = |x: u32| row[x as usize * 4 + 3] == 0;
        let mut runs: Vec<(i32, i32)> = Vec::new();
        let mut x = 0;
        while x < width {
            if alpha_at(x) {
                let start = x as i32;
                while x < width && alpha_at(x) {
                    x += 1;
                }
                runs.push((start, x as i32));
            } else {
                x += 1;
            }
        }
        let mut next_open = Vec::with_capacity(open.len().max(runs.len()));
        for (x0, x1, y0, h) in open.drain(..) {
            match runs.iter().position(|run| *run == (x0, x1)) {
                Some(index) => {
                    runs.remove(index);
                    next_open.push((x0, x1, y0, h + 1));
                }
                None => done.push([x0, y0, x1 - x0, h]),
            }
        }
        for (x0, x1) in runs {
            next_open.push((x0, x1, y as i32, 1));
        }
        open = next_open;
    }
    for (x0, x1, y0, h) in open {
        done.push([x0, y0, x1 - x0, h]);
    }
    done
}

/// 图像坐标的洞 → 客户区**物理像素** `(x, y, 宽, 高)` 矩形。
///
/// X11 的 ShapeInput 直接消费宽高；Win32 的 `CreateRectRgn` 则在调用处补回右下角。
/// 窗口内容是 `PIN_PAD + 图片*zoom`，再乘 ppp；缩放或 DPI 变化后必须重算。
fn hole_region_rects(
    holes: &[[i32; 4]],
    img_w: u32,
    img_h: u32,
    client: (i32, i32),
    ppp: f32,
) -> Vec<(i32, i32, i32, i32)> {
    hole_region_rects_with_pad(holes, img_w, img_h, client, ppp, pin_pad())
}

/// 同 [`hole_region_rects`]，但显式传入留白，便于测试覆盖透明/不透明两种后端。
fn hole_region_rects_with_pad(
    holes: &[[i32; 4]],
    img_w: u32,
    img_h: u32,
    client: (i32, i32),
    ppp: f32,
    pad_pt: f32,
) -> Vec<(i32, i32, i32, i32)> {
    let pad = (pad_pt * ppp).round() as i32;
    let sx = (client.0 - pad * 2) as f32 / img_w.max(1) as f32;
    let sy = (client.1 - pad * 2) as f32 / img_h.max(1) as f32;
    holes
        .iter()
        .map(|[x, y, w, h]| {
            let x0 = pad + (*x as f32 * sx).round() as i32;
            let y0 = pad + (*y as f32 * sy).round() as i32;
            let x1 = pad + ((*x + *w) as f32 * sx).round() as i32;
            let y1 = pad + ((*y + *h) as f32 * sy).round() as i32;
            let right = x1.max(x0 + 1);
            let bottom = y1.max(y0 + 1);
            (x0, y0, right - x0, bottom - y0)
        })
        .collect()
}

/// 洞的虚线边界：黑白交替的点线，落在图片一侧（向外扩 0.5pt）。
///
/// 为什么需要：棋盘蒙板下洞与内容的交界只是一条硬边，透明穿透模式下窗口更是被
/// 直接剪开、完全看不到边界；一条点线能让人读出「这里是刻意排除的区域」，
/// 也标出穿透区的范围。黑白交替保证在浅色/深色内容上都看得见。
const HOLE_DASH: f32 = 4.0;
const HOLE_DASH_GAP: f32 = 4.0;

/// 洞矩形（图像坐标）→ 屏幕上的 4 条边（点对，已向外扩 0.5pt 避免被窗口区域剪掉）。
fn hole_outline_paths(
    holes: &[[i32; 4]],
    image_rect: Rect,
    img: (u32, u32),
) -> Vec<[(Pos2, Pos2); 4]> {
    let sx = image_rect.width() / img.0.max(1) as f32;
    let sy = image_rect.height() / img.1.max(1) as f32;
    holes
        .iter()
        .map(|[x, y, w, h]| {
            let rect = Rect::from_min_max(
                Pos2::new(
                    image_rect.min.x + *x as f32 * sx,
                    image_rect.min.y + *y as f32 * sy,
                ),
                Pos2::new(
                    image_rect.min.x + (*x + *w) as f32 * sx,
                    image_rect.min.y + (*y + *h) as f32 * sy,
                ),
            )
            .expand(0.5);
            let corners = [
                rect.left_top(),
                rect.right_top(),
                rect.right_bottom(),
                rect.left_bottom(),
            ];
            [
                (corners[0], corners[1]),
                (corners[1], corners[2]),
                (corners[2], corners[3]),
                (corners[3], corners[0]),
            ]
        })
        .collect()
}

/// 沿洞的边界画黑白交替虚线。两遍同相位的 dash：白色占 `[0,4)`、黑色占 `[4,8)`。
///
/// 结果只依赖洞集合与 `image_rect`：窗口尺寸/缩放不变时由调用方缓存复用，
/// 不必每帧重新计算 dash 几何（L7）。
fn hole_outline_shapes(holes: &[[i32; 4]], image_rect: Rect, img: (u32, u32)) -> Vec<egui::Shape> {
    let light = Stroke::new(1.0_f32, Color32::WHITE);
    let dark = Stroke::new(1.0_f32, Color32::from_black_alpha(190));
    let mut shapes = Vec::new();
    for edges in hole_outline_paths(holes, image_rect, img) {
        for (a, b) in edges {
            let path = [a, b];
            shapes.extend(egui::Shape::dashed_line_with_offset(
                &path,
                light,
                &[HOLE_DASH],
                &[HOLE_DASH_GAP],
                0.0,
            ));
            shapes.extend(egui::Shape::dashed_line_with_offset(
                &path,
                dark,
                &[HOLE_DASH],
                &[HOLE_DASH_GAP],
                HOLE_DASH,
            ));
        }
    }
    shapes
}

pub fn clamp_zoom(zoom: f32) -> f32 {
    if !zoom.is_finite() || zoom <= 0.0 {
        return 1.0;
    }
    let zoom = zoom.clamp(ZOOM_MIN, ZOOM_MAX);
    // 来回缩放后浮点误差会留下 0.9999，视觉上等同 100%，直接吸附回 1.0。
    if (zoom - 1.0).abs() < 0.005 {
        1.0
    } else {
        zoom
    }
}

pub fn run(spec: PinSpec) -> Result<()> {
    // 贴图进程启动取型：定位重复窗口是 restore 还是剪贴板。
    crate::debug_log!(
        "pin: start file={} x={} y={} hole_mask={} ephemeral={}",
        spec.file.display(),
        spec.x,
        spec.y,
        spec.hole_mask,
        spec.ephemeral
    );
    // 关闭栈会在不同进程/不同工作目录下重新打开同一个文件，必须存绝对路径，
    // 否则 `pin ./logo.png` 关闭后可能找不到原文件。
    let spec = spec.with_absolute_file();
    // 临时图由本进程独占：启动失败（解码/建窗）时没有别的地方会引用它，
    // 必须在返回前删除，不能只等 3 天 TTL 回收。
    let ephemeral_file = spec.ephemeral.then(|| spec.file.clone());
    let launched = std::time::Instant::now();
    let img = match crate::fsutil::load_pin_image(&spec.file) {
        Ok(img) => img,
        Err(err) => {
            if let Some(path) = &ephemeral_file {
                let _ = std::fs::remove_file(path);
            }
            return Err(err);
        }
    };
    crate::debug_log!("timing: pin load={}ms", launched.elapsed().as_millis());
    let (w, h) = img.dimensions();
    let ui_scale = if spec.ui_scale > 0.1 {
        spec.ui_scale
    } else {
        1.0
    };
    let zoom = clamp_zoom(spec.zoom);
    let spec = PinSpec {
        ui_scale,
        zoom,
        ..spec
    };

    let viewport = egui::ViewportBuilder::default()
        .with_decorations(false)
        // wgpu(D3D12) 的交换链不支持透明合成：透明留白会露出底色，
        // 此时关掉透明、在下面用实色铺底（见 paint 里的 PIN_PAD 处理）。
        .with_transparent(crate::renderer::supports_transparent_windows())
        .with_always_on_top()
        .with_taskbar(false)
        .with_window_type(egui::X11WindowType::Utility)
        .with_position([spec.x, spec.y])
        .with_inner_size([
            w as f32 * zoom / ui_scale + pin_pad() * 2.0,
            h as f32 * zoom / ui_scale + pin_pad() * 2.0,
        ])
        .with_resizable(true)
        .with_title(PIN_WINDOW_TITLE);
    let options = crate::renderer::native_options_transient(viewport);

    let spec_for_app = spec.clone();
    // 必须在创建窗口之前钩上：winit/eframe 在本线程创建贴图与菜单窗口，
    // `HCBT_CREATEWND` 里把 style 改成真正的 WS_POPUP，DWM 才不会在激活切换时
    // 按标准标题栏合成贴图；创建后再改 style 已被证明无效（见 11.21/11.24）。
    #[cfg(windows)]
    let popup_hook = install_popup_creation_hook();
    let result = crate::renderer::run_native(
        "pin-tool-pin",
        options,
        Box::new(move |cc| {
            // 只有窗口真正创建成功后才登记：glow 初始化失败时 run_native 会
            // 重新拉起子进程，旧进程不会执行到这里，避免留下同一张图、旧 pid
            // 的注册文件（新进程会以自己的 pid 重新登记）。
            if let Err(err) = state::register(&spec_for_app) {
                eprintln!("pin-tool: 无法登记贴图状态: {err:#}");
            }
            // X11/XWayland：拿真实窗口 id 供 SHAPE 输入区域使用。
            #[cfg(target_os = "linux")]
            let x11_window = {
                use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                cc.window_handle()
                    .ok()
                    .and_then(|handle| match handle.as_raw() {
                        RawWindowHandle::Xlib(w) => Some(w.window as u32),
                        RawWindowHandle::Xcb(w) => Some(w.window.get()),
                        _ => None,
                    })
            };
            #[cfg(not(target_os = "linux"))]
            let x11_window = None;
            // Windows：尽早在窗口显示前装上样式子类化，保证第一帧就是
            // `WS_POPUP`（DWM 在首次显示时缓存 frame，之后改样式无效）。
            #[cfg(windows)]
            {
                use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                if let Ok(handle) = cc.window_handle() {
                    if let RawWindowHandle::Win32(w) = handle.as_raw() {
                        let hwnd = w.hwnd.get() as windows_sys::Win32::Foundation::HWND;
                        let installed = install_pin_popup_style(hwnd);
                        crate::debug_log!(
                            "pin: popup style installed={installed} hwnd={:#x}",
                            w.hwnd.get()
                        );
                    }
                }
            }
            crate::debug_log!("timing: pin ui ready={}ms", launched.elapsed().as_millis());
            Ok(Box::new(PinApp::new(
                &cc.egui_ctx,
                img,
                spec_for_app,
                x11_window,
            )))
        }),
    );
    #[cfg(windows)]
    if let Some(hook) = popup_hook {
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::UnhookWindowsHookEx(hook);
        }
    }
    state::unregister();
    let mapped = result.map_err(|err| anyhow::anyhow!("pin window failed: {err}"));
    if mapped.is_err() {
        // 窗口没建起来：临时图不再有任何引用者。
        if let Some(path) = &ephemeral_file {
            let _ = std::fs::remove_file(path);
        }
    }
    mapped
}

/// 贴图层级必须服从当前截图状态，首帧也不能把截图期间临时降层的贴图抬起来。
fn pin_window_level(snip_active: bool) -> egui::WindowLevel {
    if snip_active {
        egui::WindowLevel::Normal
    } else {
        egui::WindowLevel::AlwaysOnTop
    }
}

/// 屏幕/客户区点 → 图像像素；只接受图片区域（不含 `PIN_PAD` 阴影留白）。
///
/// 菜单命中区域用窗口客户区，而窗口比图片多一圈阴影留白；透明洞又完全不可见。
/// 用这个映射把右键限制在“看得见的图片内容”上，避免在留白或洞上弹出菜单。
fn pointer_image_pixel(local: Pos2, rect: Rect, img: (u32, u32)) -> Option<(u32, u32)> {
    pointer_image_pixel_with_pad(local, rect, img, pin_pad())
}

/// 同 [`pointer_image_pixel`]，但显式传入留白，测试不依赖当前渲染后端探测结果。
fn pointer_image_pixel_with_pad(
    local: Pos2,
    rect: Rect,
    img: (u32, u32),
    pad: f32,
) -> Option<(u32, u32)> {
    if img.0 == 0 || img.1 == 0 {
        return None;
    }
    let image = rect.shrink(pad);
    if image.width() <= 0.0 || image.height() <= 0.0 || !image.contains(local) {
        return None;
    }
    let u = ((local.x - image.min.x) / image.width() * img.0 as f32) as u32;
    let v = ((local.y - image.min.y) / image.height() * img.1 as f32) as u32;
    Some((u.min(img.0 - 1), v.min(img.1 - 1)))
}

/// 把窗口分成图片外侧的四块区域（上/下/左/右），供外发光阴影裁剪使用。
///
/// 只在这些区域绘制阴影，图片内部（包括透明洞/半透明像素）保持完全透明，
/// 避免整窗铺黑色 alpha 后洞被压暗。
fn outer_shadow_clips(window: Rect, image: Rect) -> [Rect; 4] {
    let top = Rect::from_min_max(window.min, Pos2::new(window.max.x, image.min.y));
    let bottom = Rect::from_min_max(Pos2::new(window.min.x, image.max.y), window.max);
    let left = Rect::from_min_max(
        Pos2::new(window.min.x, image.min.y),
        Pos2::new(image.min.x, image.max.y),
    );
    let right = Rect::from_min_max(
        Pos2::new(image.max.x, image.min.y),
        Pos2::new(window.max.x, image.max.y),
    );
    [top, bottom, left, right]
}

/// 洞边界虚线缓存：`(image_rect, 洞数量)` → 已展开的线段。
///
/// 单独起别名是因为 `Option` + 元组 + `Vec<Shape>` 内联在字段上太长，读不出
/// 「缓存键 → 线段」这层含义；类型本身不变。
type HoleOutlineCache = Option<((Rect, usize), Vec<egui::Shape>)>;

/// Linux SHAPE 输入区域缓存：`(客户区尺寸, ppp)` → 洞矩形列表。
///
/// 与 `HoleOutlineCache` 同理：键是「几何变化才失效」的复合条件，写成别名
/// 才能一眼看出缓存的两段含义、避免每帧重算。
#[cfg(target_os = "linux")]
type X11HoleCache = Option<((i32, i32, u32), Vec<[i32; 4]>)>;

struct PinApp {
    img: RgbaImage,
    texture: egui::TextureHandle,
    spec: PinSpec,
    sized: bool,
    /// 最近一次请求的窗口尺寸；变化时重置重试计数，滚轮缩放才能连续生效。
    target_size: egui::Vec2,
    resize_attempts: u32,
    last_resize: std::time::Instant,
    /// 本贴图应用创建时刻，仅用于 `--debug` 记录首帧耗时。
    launched: std::time::Instant,
    snip_hidden: bool,
    images_visible: bool,
    /// 后台运行状态轮询；只有状态变化时才请求重绘。
    runtime: RuntimeWatcher,
    /// 后台线程创建失败时的降级轮询时刻；正常路径下不再使用。
    last_runtime_poll: Option<std::time::Instant>,
    exiting: bool,
    toast: Option<(String, std::time::Instant)>,
    /// 关闭栈写入失败后的降级时刻。
    ///
    /// 写失败时不能立刻关窗：toast 必须至少被绘制一帧，否则 GUI 子系统下
    /// （stderr 为 NULL）用户完全看不到提示，只会以为“关闭后可恢复”，
    /// 结果永久丢失（PIN-4）。到点后走 `destroy()` 清理记录与临时图。
    close_fallback_at: Option<std::time::Instant>,
    /// 洞的显示方式（只对 `spec.hole_mask` 的图有意义）。
    hole_view: HoleView,
    /// 右键菜单句柄（独立 viewport）。打开期间临时取消窗口区域，
    /// 否则菜单虽然不在这块窗口里，洞的穿透仍会影响“右键打开”的判断。
    menu: Option<MenuHandle>,
    /// 菜单 viewport 序号：每次打开换一个新 id，避免复用正在关闭的窗口。
    menu_seq: u64,
    /// 本次菜单是否已经提到最上层（X11：两个 always-on-top 窗口的堆叠不可靠）。
    menu_raised: bool,
    /// 提层失败后的重试次数（菜单首帧尺寸/映射未稳定时 attach 会返回失败）。
    menu_raise_attempts: u8,
    /// 验收开关 PIN_TOOL_MENU_AUTOPEN 是否已触发（无鼠标验证菜单用）。
    menu_autopen_done: bool,
    /// 上次 OCR 结果窗的启动时刻：误双击/连点菜单时避免开两个结果窗。
    last_ocr_spawn: Option<std::time::Instant>,
    /// 菜单打开后主窗口连续失焦的帧数（点击外部关闭的兜底，见 `poll_menu`）。
    menu_blur_frames: u32,
    /// 主键按下后是否还在等待“确实拖拽”的位移阈值（避免单击就进系统移动循环）。
    drag_armed: bool,
    /// 本次按下累计的指针位移（逻辑点）。
    drag_distance: f32,
    /// 棋盘格平铺纹理（24×24，2×2 个块），首次绘制时创建。
    checker: Option<egui::TextureHandle>,
    /// 从 alpha 提取的洞矩形（图像本地坐标），首次需要时算一次。
    hole_rects: Option<Vec<[i32; 4]>>,
    /// 洞边界虚线的缓存：`(image_rect, 洞数量)` → 已展开的线段集合。
    ///
    /// 洞由不可变的 `img` 一次性导出，`image_rect` 只在窗口尺寸/缩放变化时变；
    /// 缓存键命中时直接复用线段，不再每帧重算 dash 几何（L7）。
    hole_outline_cache: HoleOutlineCache,
    /// Linux：SHAPE 输入区域映射的缓存（客户区尺寸 + ppp → 洞矩形列表）。
    #[cfg(target_os = "linux")]
    x11_hole_cache: X11HoleCache,
    /// Linux：eframe 给出的真实 X11 窗口 id（SHAPE 输入区域用）。
    #[cfg(target_os = "linux")]
    x11_window: Option<u32>,
    /// Linux：X11/XWayland 贴图窗口的输入区域句柄（洞透明 + 鼠标穿透）。
    #[cfg(target_os = "linux")]
    x11_shaper: Option<x11_shape::X11Shaper>,
    /// Windows：贴图窗口句柄，以及上一次应用区域时的客户区尺寸。
    #[cfg(windows)]
    hwnd: Option<windows_sys::Win32::Foundation::HWND>,
    #[cfg(windows)]
    region_size: Option<(i32, i32)>,
    /// Windows：是否已经给贴图窗口补上 WS_EX_TOOLWINDOW。
    #[cfg(windows)]
    tool_style_applied: bool,
    /// Windows：菜单窗口的「从不激活」钩子是否已装上（见 `install_menu_noactivate`）。
    #[cfg(windows)]
    menu_noactivate_applied: bool,
    /// Windows：调试消息钩子是否已安装（PIN_TOOL_PIN_MSGLOG=1 时）。
    #[cfg(windows)]
    msglog_installed: bool,
}

impl PinApp {
    /// 当前后端是否支持「洞透明 + 鼠标穿透」。
    ///
    /// Windows：`SetWindowRgn`；Linux：X11/XWayland 的 ShapeInput。
    /// 原生 Wayland 没有按像素输入区域协议，菜单项直接隐藏。
    fn hole_clear_supported() -> bool {
        #[cfg(windows)]
        {
            true
        }
        #[cfg(target_os = "linux")]
        {
            // pin 进程在 Wayland 会话下默认由 XWayland 承载（无 WAYLAND_DISPLAY），
            // 此时 is_wayland() 为 false，可用；原生 Wayland 下不可用。
            !crate::platform::is_wayland()
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            false
        }
    }

    fn new(
        ctx: &egui::Context,
        img: RgbaImage,
        spec: PinSpec,
        #[cfg(target_os = "linux")] x11_window: Option<u32>,
        #[cfg(not(target_os = "linux"))] _x11_window: Option<u32>,
    ) -> Self {
        crate::font::install(ctx);
        // 默认蒙板；`PIN_TOOL_HOLE_CLEAR` 只用于验收：直接以穿透模式启动，免去点击菜单。
        // PIN_TOOL_HOLE_CLEAR=1：直接以「透明 + 穿透」启动（验收用，免点菜单）。
        // Windows 与 Linux/X11 都支持；原生 Wayland 下 apply 会拒绝。
        let hole_view = if spec.hole_mask && crate::config::env_flag("HOLE_CLEAR") {
            HoleView::Clear
        } else {
            HoleView::Mask
        };
        let color = egui::ColorImage::from_rgba_unmultiplied(
            [img.width() as usize, img.height() as usize],
            img.as_raw(),
        );
        let texture = ctx.load_texture("pin", color, egui::TextureOptions::LINEAR);
        // 首次状态同步读一次，后台线程随后只负责变化检测；应用状态仍从
        // 「可见 + 置顶」开始，首帧按真实快照发出 Visible / WindowLevel，
        // 与改造前「首帧立即轮询」的行为一致。
        let runtime =
            RuntimeWatcher::spawn(ctx.clone(), RuntimeSnapshot::read(), RUNTIME_POLL_INTERVAL);
        Self {
            img,
            texture,
            spec,
            sized: false,
            target_size: egui::Vec2::ZERO,
            resize_attempts: 0,
            last_resize: std::time::Instant::now(),
            launched: std::time::Instant::now(),
            snip_hidden: false,
            // 初值故意设为 true：如果 state.json 是隐藏，第一帧会检测到差异并发出 Visible(false)。
            images_visible: true,
            runtime,
            last_runtime_poll: None,
            exiting: false,
            toast: None,
            close_fallback_at: None,
            hole_view,
            menu: None,
            menu_seq: 0,
            menu_raised: false,
            menu_raise_attempts: 0,
            menu_autopen_done: false,
            last_ocr_spawn: None,
            menu_blur_frames: 0,
            drag_armed: false,
            drag_distance: 0.0,
            checker: None,
            hole_rects: None,
            hole_outline_cache: None,
            #[cfg(not(windows))]
            x11_hole_cache: None,
            #[cfg(target_os = "linux")]
            x11_window,
            #[cfg(target_os = "linux")]
            x11_shaper: None,
            #[cfg(windows)]
            hwnd: None,
            #[cfg(windows)]
            region_size: None,
            #[cfg(windows)]
            tool_style_applied: false,
            #[cfg(windows)]
            menu_noactivate_applied: false,
            #[cfg(windows)]
            msglog_installed: false,
        }
    }

    /// 复制/另存为用的图像：蒙板模式下把洞填成棋盘（所见即所得）。
    ///
    /// 透明模式下原样返回；用户自己钉的透明 PNG（`hole_mask == false`）也原样返回，
    /// 不会被误加蒙板。
    fn output_image(&self) -> std::borrow::Cow<'_, RgbaImage> {
        if !self.spec.hole_mask || self.hole_view == HoleView::Clear {
            return std::borrow::Cow::Borrowed(&self.img);
        }
        // 只遍历已知的洞矩形，不再对整张 4K 图逐像素查 alpha（L26）。
        // `hole_rects` 还没算过时（例如复制发生在任何重绘之前）按需算一次。
        let holes = self
            .hole_rects
            .clone()
            .unwrap_or_else(|| transparent_rects(&self.img));
        std::borrow::Cow::Owned(fill_holes(&self.img, &holes))
    }

    fn set_toast(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), std::time::Instant::now()));
    }

    /// 应用后台线程送来的运行状态快照（显示开关 + 截图降层）。
    ///
    /// 只有与已应用状态不同才发 viewport 命令；命令本身会触发一次重绘，
    /// 状态没变时这里什么也不做，贴图窗口可以真正空闲。
    fn apply_runtime_state(&mut self, ctx: &egui::Context) {
        let snapshot = self.runtime.current();
        if snapshot.images_visible != self.images_visible {
            self.images_visible = snapshot.images_visible;
            // 隐藏全部时菜单窗口不会跟着隐藏，必须主动收起。
            if !snapshot.images_visible {
                self.close_menu(ctx);
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(snapshot.images_visible));
            ctx.request_repaint();
        }

        // 截图界面必须是“盖在贴图上面”，而不是把贴图藏起来。
        // 贴图进程拥有自己的窗口，可通过 WindowLevel 去掉 ABOVE；旧版本贴图
        // 进程没有这个逻辑，只能靠重新贴一次升级。
        if snapshot.snip_active != self.snip_hidden {
            self.snip_hidden = snapshot.snip_active;
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                if snapshot.snip_active {
                    egui::WindowLevel::Normal
                } else {
                    egui::WindowLevel::AlwaysOnTop
                },
            ));
            ctx.request_repaint();
        }
    }

    fn copy_image(&mut self) {
        let image = self.output_image();
        match crate::clipboard::set_image(image.as_ref()) {
            Ok(()) => self.set_toast(format!("已复制 {}×{}", self.img.width(), self.img.height())),
            Err(err) => self.set_toast(format!("复制失败：{err}")),
        }
    }

    /// 右键菜单「复制图片路径」：复制 `@` 开头、外部程序可直接打开的绝对路径纯文本。
    ///
    /// 用户文件贴图（`ephemeral=false`）复制原文件路径；截图/剪贴板贴图的
    /// `spec.file` 是缓存里的自定义 `.pinraw`（会随销毁/TTL 消失，且不是标准
    /// 图片格式），必须先按当前所见导出 PNG 到 Quick Save 目录，再复制该 PNG 的
    /// `@` 开头路径（与截图 Ctrl+B 一致，避免接收端把裸路径自动识别成附件）。
    /// 只有保存和写剪贴板都成功才提示成功，失败时不改剪贴板。
    fn copy_image_path(&mut self) {
        let path = if self.spec.ephemeral {
            let cfg = crate::config::load();
            let path = cfg.quick_save_dir.join(crate::capture::timestamp_name());
            let image = self.output_image();
            if let Err(err) = crate::fsutil::save_png(image.as_ref(), &path) {
                self.set_toast(format!("保存失败：{err}"));
                return;
            }
            path
        } else {
            self.spec.file.clone()
        };
        let text = match crate::fsutil::at_path_text(&path) {
            Ok(text) => text,
            Err(err) => {
                self.set_toast(format!("无法获取绝对路径：{err}"));
                return;
            }
        };
        match crate::clipboard::set_text(&text) {
            Ok(()) => {
                if self.spec.ephemeral {
                    self.set_toast(format!("已保存并复制路径 {text}"));
                } else {
                    self.set_toast(format!("已复制路径 {text}"));
                }
            }
            Err(err) => {
                if self.spec.ephemeral {
                    self.set_toast(format!("已保存到 {text}，但复制路径失败：{err}"));
                } else {
                    self.set_toast(format!("复制路径失败：{err}"));
                }
            }
        }
    }

    /// 右键菜单「OCR 识别文字」：把当前贴图交给结果窗进程。
    ///
    /// 用内存里的 `self.img` 而不是 `spec.file`：临时贴图指向 `.pinraw`，
    /// 用户还可能已经删掉原文件，只有内存副本一定可用。
    fn recognize_text(&mut self) {
        // 菜单点击本身只发生一次，但连点/键盘重复可能在 800ms 内触发两次，
        // 会开两个完全相同的 OCR 结果窗。短暂去抖，之后的再次识别不受影响。
        let now = std::time::Instant::now();
        if self
            .last_ocr_spawn
            .map(|last| now.duration_since(last) < std::time::Duration::from_millis(800))
            .unwrap_or(false)
        {
            crate::debug_log!("pin: 忽略 800ms 内的重复 OCR 触发");
            return;
        }
        self.last_ocr_spawn = Some(now);
        match crate::ocr::spawn_viewer(&self.img) {
            // 结果窗自己会显示进度，贴图这边不需要 toast。
            Ok(()) => {}
            Err(err) => self.set_toast(format!("OCR 启动失败：{err:#}")),
        }
    }

    fn save_as(&mut self) {
        let cfg = crate::config::load();
        let default = cfg.quick_save_dir.join(crate::capture::timestamp_name());
        let path = match choose_save_path(&default) {
            SavePathChoice::Picked(path) => path,
            SavePathChoice::Cancelled => return,
            // 没有可用的系统文件对话框（Linux 缺 zenity/kdialog，或 Windows
            // 的 GetSaveFileNameW 返回失败）时不要让“另存为”变成死按钮：
            // 退回到 Quick Save 默认路径，保存成功后必须明确告诉用户文件到底
            // 写到了哪里——否则用户以为自己在对话框里选了位置（PIN-3）。
            // 注意「用户取消」走上面的 Cancelled，不会走到这里。
            SavePathChoice::Unavailable => {
                let saved = self.save_to(&default);
                if saved {
                    self.set_toast(format!(
                        "当前平台无保存对话框，已保存到 {}",
                        default.display()
                    ));
                }
                return;
            }
        };
        self.save_to(&path);
    }

    /// 快速保存（Ctrl+S 与“另存为”退路共用）。
    ///
    /// 早期 Ctrl+S 与另存为各写一遍，已经出现过一处漏掉目录展开的分叉风险；
    /// 统一走这里，失败提示也只维持一份。
    fn quick_save(&mut self) {
        let cfg = crate::config::load();
        let path = cfg.quick_save_dir.join(crate::capture::timestamp_name());
        self.save_to(&path);
    }

    /// 写出 PNG 并给出提示；返回是否成功（“另存为”退路需要据此补路径提示）。
    fn save_to(&mut self, path: &std::path::Path) -> bool {
        let image = self.output_image();
        match crate::fsutil::save_png(image.as_ref(), path) {
            Ok(()) => {
                self.set_toast(format!("已保存 {}", path.display()));
                true
            }
            Err(err) => {
                self.set_toast(format!("保存失败：{err}"));
                false
            }
        }
    }

    /// 把洞从窗口区域里挖掉（或恢复整块窗口）。
    ///
    /// `SetWindowRgn` 同时决定绘制裁剪与命中测试：洞既不画、也点不到，点击直接
    /// 落到下面的窗口——这就是「空白区域透明且鼠标穿透」。坐标是**客户区物理
    /// 像素**，缩放/DPI 变化后客户区尺寸跟着变，因此按尺寸缓存、变了才重建。
    ///
    /// 区域包含 `PIN_PAD` 外发光留白（阴影仍可拖动），只挖图形内部的洞。
    #[cfg(windows)]
    fn apply_hole_region(&mut self, ctx: &egui::Context) {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::Graphics::Gdi::{
            CombineRgn, CreateRectRgn, DeleteObject, SetWindowRgn, RGN_DIFF,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, IsWindow};

        let hwnd = match self.hwnd {
            Some(hwnd) if unsafe { IsWindow(hwnd) } != 0 => hwnd,
            _ => {
                self.hwnd = find_pin_window();
                self.region_size = None;
                match self.hwnd {
                    Some(hwnd) => hwnd,
                    None => return,
                }
            }
        };

        let active = self.spec.hole_mask && self.hole_view == HoleView::Clear;
        if !active {
            if self.region_size.is_some() {
                unsafe {
                    SetWindowRgn(hwnd, std::ptr::null_mut(), 1);
                }
                self.region_size = None;
                // 退出穿透模式。菜单在独立窗口里，不再需要为菜单临时清区域。
                crate::debug_log!("pin: hole region cleared");
            }
            return;
        }

        let mut rect = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut rect) } == 0 {
            return;
        }
        let client = (rect.right - rect.left, rect.bottom - rect.top);
        if client.0 <= 0 || client.1 <= 0 || self.region_size == Some(client) {
            return;
        }
        if self.hole_rects.is_none() {
            self.hole_rects = Some(transparent_rects(&self.img));
        }
        let ppp = ctx.pixels_per_point().max(0.5);
        let holes = hole_region_rects(
            self.hole_rects.as_deref().unwrap_or(&[]),
            self.img.width(),
            self.img.height(),
            client,
            ppp,
        );

        let region = unsafe { CreateRectRgn(0, 0, client.0, client.1) };
        if region.is_null() {
            return;
        }
        let hole_count = holes.len();
        for (x, y, w, h) in holes {
            let hole = unsafe { CreateRectRgn(x, y, x + w, y + h) };
            if hole.is_null() {
                continue;
            }
            unsafe {
                CombineRgn(region, region, hole, RGN_DIFF);
                DeleteObject(hole);
            }
        }
        // 成功后系统接管 region 的所有权，不能再 DeleteObject；失败时必须自己
        // 释放，否则每帧重建都会泄漏一个 GDI 对象。
        let applied = unsafe { SetWindowRgn(hwnd, region, 1) };
        if applied == 0 {
            unsafe {
                DeleteObject(region);
            }
            // 绝不能把 `region_size` 记成已应用：否则下一帧认为尺寸没变直接
            // return，洞穿透会永久静默失效。置回 None 让它重试。
            self.region_size = None;
        } else {
            self.region_size = Some(client);
        }
        crate::debug_log!(
            "pin: hole region client={client:?} ppp={ppp} holes={hole_count} ok={applied}"
        );
    }

    /// 其它平台（既非 Windows 也非 Linux）：没有输入形状协议，保持整窗命中。
    #[cfg(all(not(windows), not(target_os = "linux")))]
    fn apply_hole_region(&mut self, _ctx: &egui::Context) {}

    /// Linux：XShape 挖洞。
    ///
    /// 命中测试始终用 `ShapeInput`；视觉区域 `ShapeBounding` 只在无合成器
    /// （ARGB 透明不可用，见 [`x11_shape::should_clip_bounding`]）时使用。
    /// 有合成器时不动 `ShapeBounding`：Ubuntu/XWayland 实测对洞设过
    /// `ShapeBounding` 再恢复整窗，合成器可能继续沿用旧裁剪，切回棋盘蒙版后
    /// 洞仍透出桌面。菜单打开期间只恢复整窗命中，不影响视觉。
    #[cfg(target_os = "linux")]
    fn apply_hole_region(&mut self, ctx: &egui::Context) {
        let ppp = ctx.pixels_per_point();
        let screen = ctx.screen_rect();
        let client = (
            (screen.width() * ppp).round() as i32,
            (screen.height() * ppp).round() as i32,
        );
        let clear_active = self.spec.hole_mask
            && self.hole_view == HoleView::Clear
            && Self::hole_clear_supported();
        if !clear_active {
            if let Some(shaper) = self.x11_shaper.as_mut() {
                shaper.apply(&[], client, false, false);
            }
            return;
        }
        let input_holes = self.menu.is_none();
        if self.hole_rects.is_none() {
            self.hole_rects = Some(transparent_rects(&self.img));
        }
        // 客户区与 ppp 不变时复用上次映射的洞矩形：`X11Shaper::apply` 本身会在
        // 尺寸未变时早退，每帧重新 clone/换算纯属浪费（L6）。
        let cache_key = (client.0, client.1, ppp.to_bits());
        let stale = self
            .x11_hole_cache
            .as_ref()
            .map(|(cached, _)| *cached != cache_key)
            .unwrap_or(true);
        if stale {
            let holes = self.hole_rects.as_deref().unwrap_or(&[]);
            let rects: Vec<[i32; 4]> =
                hole_region_rects(holes, self.img.width(), self.img.height(), client, ppp)
                    .into_iter()
                    .map(|(x, y, w, h)| [x, y, w, h])
                    .collect();
            self.x11_hole_cache = Some((cache_key, rects));
        }
        if self.x11_shaper.is_none() {
            self.x11_shaper = x11_shape::X11Shaper::new(
                self.x11_window,
                x11_shape::should_clip_bounding(crate::renderer::supports_transparent_windows()),
            );
        }
        let rects = self
            .x11_hole_cache
            .as_ref()
            .map(|(_, rects)| rects.as_slice())
            .unwrap_or_default();
        if let Some(shaper) = self.x11_shaper.as_mut() {
            shaper.apply(rects, client, true, input_holes);
        }
    }

    /// 关闭：进入关闭栈，可被下一次粘贴恢复。
    fn close(&mut self, ctx: &egui::Context) {
        // 已经进入降级销毁流程：等的只是 toast 显示时间，不要重复写关闭栈。
        if self.exiting || self.close_fallback_at.is_some() {
            return;
        }
        self.close_menu(ctx);
        let cfg = crate::config::load();
        if cfg.max_closed_images == 0 {
            self.destroy(ctx);
            return;
        }
        // 关闭时记录用户拖动后的实际位置，恢复时才能回到原处；
        // 创建时的坐标只代表初始位置。
        if let Some(rect) = ctx.input(|i| i.viewport().outer_rect) {
            self.spec.x = rect.min.x;
            self.spec.y = rect.min.y;
        }
        let record = ClosedPin {
            spec: self.spec.clone(),
            at: state::now_millis(),
        };
        if let Err(err) = state::push_closed(record, cfg.max_closed_images) {
            // 贴图进程是 GUI 子系统，`eprintln!` 写进 NULL，用户什么也看不到。
            // 记录不进去就意味着“关闭后可恢复”不成立，只能降级成销毁，
            // 并且必须让用户先看到 toast，否则他会以为以后还能粘贴回来。
            crate::debug_log!("pin: 写入关闭栈失败，降级为销毁: {err:#}");
            self.set_toast("无法保存到关闭栈，关闭后不可恢复（本图已销毁）");
            self.close_fallback_at = Some(std::time::Instant::now());
            return;
        }
        self.exiting = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// 销毁：删除记录与临时图片，之后不会被粘贴恢复。
    fn destroy(&mut self, ctx: &egui::Context) {
        if self.exiting {
            return;
        }
        self.close_menu(ctx);
        state::remove_closed_for_file(&self.spec.file);
        if self.spec.ephemeral {
            let _ = std::fs::remove_file(&self.spec.file);
        }
        self.exiting = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// 右键菜单入口：命中区域只负责“右键打开”，菜单本身在独立 viewport 里。
    ///
    /// 返回值是本帧之后菜单是否打开（主窗口据此屏蔽拖动/滚轮/快捷键）。
    fn handle_menu(&mut self, ctx: &egui::Context, rect: Rect) -> bool {
        // 只把图片本身作为“打开菜单”的命中区：窗口比图片多一圈 `PIN_PAD`
        // 阴影留白，留白上右键不应弹出菜单（拖动仍可用整个窗口）。
        let image_rect = rect.shrink(pin_pad());
        let response = egui::Area::new("pin-menu-hit".into())
            .fixed_pos(image_rect.min)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.allocate_exact_size(image_rect.size(), Sense::click_and_drag())
                    .1
            })
            .inner;

        // 菜单已经打开：落在贴图上的按下先收起菜单（右键则在新位置重开），
        // 这一下不再传给拖动/双击，等价于原生菜单“点别处先关闭”。
        if self.menu.is_some() {
            if ctx.input(|i| i.pointer.any_pressed()) {
                self.close_menu(ctx);
                if response.secondary_clicked() && self.menu_open_allowed(ctx, rect) {
                    if let Some(anchor) = self.screen_pointer(ctx) {
                        self.open_menu(ctx, anchor);
                        return true;
                    }
                }
                // 本帧仍按“菜单曾打开”屏蔽后续输入，避免关闭菜单的同一下又拖动贴图。
                return true;
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.close_menu(ctx);
                // 同上：这一下 Esc 只用来关菜单，不能再触发贴图的“Esc 关闭”。
                return true;
            }
            return self.poll_menu(ctx);
        }

        if response.secondary_clicked() && self.menu_open_allowed(ctx, rect) {
            if let Some(anchor) = self.screen_pointer(ctx) {
                self.open_menu(ctx, anchor);
                return true;
            }
        }
        false
    }

    /// 当前右键位置是否允许打开菜单。
    ///
    /// 主要防「透明洞」：Clear 模式下洞本应鼠标穿透；如果窗口区域因 DPI/系统
    /// 组合器原因没有拦住右键，也不能在完全透明的像素上弹菜单。留白由上面的
    /// `image_rect` 命中区排除。
    fn menu_open_allowed(&self, ctx: &egui::Context, rect: Rect) -> bool {
        let Some(local) = ctx.input(|i| i.pointer.interact_pos()) else {
            return false;
        };
        let Some((x, y)) = pointer_image_pixel(local, rect, self.img.dimensions()) else {
            return false;
        };
        !(self.hole_view == HoleView::Clear && self.img.get_pixel(x, y)[3] == 0)
    }

    /// 指针位置换算成屏幕点（egui 给的是窗口内坐标）。
    ///
    /// Wayland 下拿不到窗口全局位置，origin 退回 (0,0)：菜单窗口位置本来
    /// 就由合成器决定（见 `menu_work_area` 的同名分支）。
    fn screen_pointer(&self, ctx: &egui::Context) -> Option<Pos2> {
        let local = ctx.input(|i| i.pointer.interact_pos())?;
        let origin = ctx
            .input(|i| i.viewport().inner_rect.map(|r| r.min))
            .unwrap_or(Pos2::ZERO);
        Some(origin + local.to_vec2())
    }

    fn open_menu(&mut self, ctx: &egui::Context, anchor: Pos2) {
        self.close_menu(ctx);
        self.menu_seq = self.menu_seq.wrapping_add(1);
        let shared = Arc::new(Mutex::new(MenuShared {
            open: true,
            anchor,
            work: menu_work_area(anchor, ctx.pixels_per_point()),
            hole_mask: self.spec.hole_mask,
            hole_clear: self.hole_view == HoleView::Clear,
            zoom: self.spec.zoom,
            ..Default::default()
        }));
        let id = egui::ViewportId::from_hash_of(("pin-tool-pin-menu", self.menu_seq));
        self.menu = Some(MenuHandle { shared, id });
        self.menu_raised = false;
        self.menu_raise_attempts = 0;
        // X11：贴图与菜单都声明 always-on-top 时堆叠不可靠。菜单打开期间把
        // 贴图临时降为普通层，菜单（AlwaysOnTop）就必然在它上面；关闭时恢复。
        #[cfg(target_os = "linux")]
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
            egui::WindowLevel::Normal,
        ));
        #[cfg(windows)]
        {
            self.menu_noactivate_applied = false;
        }
        crate::debug_log!(
            "pin: menu open anchor={anchor:?} ppp={} zoom={} hole={} clear={}",
            ctx.pixels_per_point(),
            self.spec.zoom,
            self.spec.hole_mask,
            self.hole_view == HoleView::Clear
        );
        self.show_menu_viewport(ctx);
    }

    /// 每帧把菜单窗口交给 egui：尺寸/位置用共享状态里的实测值，
    /// 首帧还没有实测值时用估计尺寸。
    fn show_menu_viewport(&self, ctx: &egui::Context) {
        let Some(menu) = self.menu.as_ref() else {
            return;
        };
        let (anchor, work, size, painted) = {
            let s = menu.shared.lock().unwrap();
            (s.anchor, s.work, s.size, s.painted)
        };
        let size = size.unwrap_or(MENU_EST_SIZE);
        let placed = place_menu(anchor, size, work);
        // 首帧窗口放到屏幕外：Windows 不兑现 `with_visible(false)`，如果直接在
        // 锚点创建，用户会先看到一个估算尺寸的空白默认窗口。等 `menu_viewport_ui`
        // 量完尺寸、画完一帧后，再由它 `OuterPosition` 移回锚点并 `Visible(true)`。
        let position = if painted {
            placed
        } else {
            egui::pos2(-20_000.0, -20_000.0)
        };
        // Windows：创建时就 visible，但位置在屏幕外，winit 会走
        // `SW_SHOWNOACTIVATE`（`with_active(false)`），不会激活菜单、也不会闪
        // 默认空白窗；量完尺寸后只用 `OuterPosition` 移入，不再发 Visible(true)
        // （显式显示会走 `SW_SHOW`，把贴图顶成非激活并触发 DWM 白带）。
        // 其他平台仍需“隐藏测量 → 显式 Visible(true)”（eframe 只在创建时应用
        // builder 的 visible）。
        #[cfg(windows)]
        let initial_visible = true;
        #[cfg(not(windows))]
        let initial_visible = painted;
        let builder = egui::ViewportBuilder::default()
            .with_title(MENU_WINDOW_TITLE)
            .with_decorations(false)
            .with_resizable(false)
            .with_transparent(crate::renderer::supports_transparent_windows())
            // 默认 visible=true 会让窗口在第一次 present 之前就显示，估算尺寸
            // 多出来的区域在 wgpu 不透明交换链上是黑的。等 `painted` 才显示。
            .with_visible(initial_visible)
            // 菜单窗口显示时不要抢贴图窗口的焦点：winit 会用 SW_SHOWNOACTIVATE。
            // 抢焦点会触发贴图窗口 NCACTIVATE(0)，DWM 短暂按标准 frame 合成，
            // 顶部闪出几帧白色标题栏带（见 `docs/pitfalls.md` 11.21）。
            .with_active(false)
            .with_always_on_top()
            .with_taskbar(false)
            // Popup 类窗口让 WM 按菜单栈叠放（优先压在 Utility 贴图之上）；
            // 仍配合 X11 的显式 raise 兜底。
            .with_window_type(egui::X11WindowType::Menu)
            .with_position(position)
            .with_inner_size(size);
        let shared = menu.shared.clone();
        let id = menu.id;
        ctx.show_viewport_deferred(id, builder, move |ctx, _class| {
            menu_viewport_ui(ctx, &shared);
        });
    }

    /// 轮询菜单窗口的选择：动作在这里执行（能拿到 `ctx`），执行前先收起菜单。
    fn poll_menu(&mut self, ctx: &egui::Context) -> bool {
        let Some(handle) = self.menu.as_ref() else {
            return false;
        };
        #[cfg(windows)]
        if !self.menu_noactivate_applied {
            // 菜单窗口是本进程新建的顶层窗口。装上「点击也不激活」的钩子，否则
            // 用户点菜单时贴图会失焦、DWM 过渡帧闪白带（见
            // `install_menu_noactivate`）。窗口可能还没创建出来，失败下一帧再试。
            if let Some(hwnd) = find_menu_window() {
                self.menu_noactivate_applied = install_menu_noactivate(hwnd);
                if self.menu_noactivate_applied {
                    crate::debug_log!("pin: menu window is non-activating");
                }
            }
        }
        let (open, action, focus_back, painted, seen_focus) = {
            let s = handle.shared.lock().unwrap();
            (s.open, s.action, s.focus_back, s.painted, s.seen_focus)
        };
        if open && action.is_none() {
            // 菜单窗口从不激活（见 `install_menu_noactivate`），因此它自己永远
            // 拿不到「失焦」事件（`seen_focus` 一直是 false），点菜单也不会让
            // 贴图失焦。只有用户点了别的窗口/桌面才会让贴图失焦，此时用贴图
            // 失焦兜底关闭菜单；等两帧是为了避开输入路径的瞬态。只在菜单已经
            // 显示（`painted`）之后才开始计数，避免开窗阶段误判。
            if painted && !seen_focus && ctx.input(|i| i.viewport().focused == Some(false)) {
                self.menu_blur_frames += 1;
            } else {
                self.menu_blur_frames = 0;
            }
            if self.menu_blur_frames >= 2 {
                crate::debug_log!("pin: menu dismiss outside (pin window blurred)");
                self.close_menu(ctx);
                return true;
            }
            self.show_menu_viewport(ctx);
            if painted {
                // X11：贴图与菜单都是 always-on-top，后映射的菜单可能被压在
                // 贴图下面（实机「菜单显示在贴图下面」）。菜单窗口首次可见后
                // 显式提到最上层；Windows 走原生 z 序，不需要。
                #[cfg(target_os = "linux")]
                if !self.menu_raised {
                    // 菜单窗口在首次可见后的几帧内才稳定（映射/最终尺寸），
                    // attach 失败时过几帧重试，而不是一次失败就永久放弃。
                    const MAX_ATTEMPTS: u8 = 6;
                    // 菜单尺寸在 shared 里是点，X11 几何是物理像素。
                    let ppp = ctx.pixels_per_point();
                    let size = self
                        .menu
                        .as_ref()
                        .and_then(|m| m.shared.lock().ok().and_then(|s| s.size))
                        .unwrap_or(MENU_EST_SIZE);
                    let px = ((size.x * ppp).round() as i32, (size.y * ppp).round() as i32);
                    if x11_shape::attach_menu(self.x11_window, px) {
                        self.menu_raised = true;
                    } else if self.menu_raise_attempts < MAX_ATTEMPTS {
                        self.menu_raise_attempts += 1;
                        ctx.request_repaint_after(std::time::Duration::from_millis(50));
                    } else {
                        // 放弃：继续重试只会每帧连接一次 X server。
                        self.menu_raised = true;
                        crate::debug_log!("pin/x11: 菜单提层重试 {MAX_ATTEMPTS} 次仍失败，放弃");
                    }
                }
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            } else {
                // 隐藏测量 → resize → 显示要连着走三帧，期间用 50ms 轮询会让
                // 菜单明显迟到。这三帧之内改成逐帧重绘，显示后恢复低频轮询。
                ctx.request_repaint();
            }
            return true;
        }
        self.menu_blur_frames = 0;
        self.menu = None;
        if let Some(action) = action {
            let closes = matches!(action, MenuAction::Close | MenuAction::Destroy);
            self.run_menu_action(ctx, action);
            // 选中菜单项不会走 `close_menu`（菜单 viewport 自己收起），这里必须
            // 补一次置顶恢复：否则贴图一直停在打开菜单时降下去的 Normal 层。
            // 开了「空白区域：透明 + 鼠标穿透」时，用户点洞碰不到贴图（点击直接
            // 落到下层窗口），下层被抬起后贴图看起来就“消失”了（2026-11-22 实机）。
            self.restore_window_level(ctx);
            if focus_back && !closes {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        } else if focus_back {
            // 用户按 Esc 关掉菜单：把焦点还给贴图，后续 Esc/方向键照常可用。
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        ctx.request_repaint();
        false
    }

    /// 恢复贴图的置顶层（截图进行中仍应为 Normal，交给轮询逻辑处理）。
    ///
    /// 菜单是独立的置顶 viewport：打开时把贴图降为 Normal，菜单才能可靠压在上面。
    /// **所有**收起菜单的路径都要调用本函数——漏一条，贴图就会永久停在 Normal，
    /// 之后任何窗口被抬起都会盖住它。
    fn restore_window_level(&self, ctx: &egui::Context) {
        #[cfg(target_os = "linux")]
        if !self.snip_hidden {
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::WindowLevel::AlwaysOnTop,
            ));
        }
        #[cfg(not(target_os = "linux"))]
        let _ = ctx;
    }

    fn close_menu(&mut self, ctx: &egui::Context) {
        // 恢复贴图的置顶层（截图进行中仍应为 Normal，交给轮询逻辑处理）。
        self.restore_window_level(ctx);
        let Some(menu) = self.menu.take() else {
            return;
        };
        self.menu_blur_frames = 0;
        menu.shared.lock().unwrap().open = false;
        ctx.send_viewport_cmd_to(menu.id, egui::ViewportCommand::Close);
        ctx.request_repaint();
        crate::debug_log!("pin: menu closed by pin");
    }

    fn run_menu_action(&mut self, ctx: &egui::Context, action: MenuAction) {
        match action {
            MenuAction::Copy => self.copy_image(),
            MenuAction::CopyPath => self.copy_image_path(),
            MenuAction::SaveAs => self.save_as(),
            // OCR 是本项目扩展：识别交给独立的 `__ocr-view` 进程，
            // 贴图窗口本身不引入线程（一图一进程，见模块注释）。
            MenuAction::Ocr => self.recognize_text(),
            MenuAction::Zoom(value) => {
                // 100% 同时清零尺寸重试计数：「重置」的语义是 100% 大小 + 100% 不透明，
                // 本项目透明度已移除，所以把「归位 + 重试窗口尺寸」的职责并进 100%。
                if (value - 1.0).abs() < f32::EPSILON {
                    self.target_size = egui::Vec2::ZERO;
                    self.resize_attempts = 0;
                }
                self.spec.zoom = value;
                self.set_toast(format!("缩放 {:.0}%", value * 100.0));
            }
            MenuAction::ToggleHole => {
                // 只有带洞的截图才有「空白区域」可谈（整窗鼠标穿透已移除，见模块注释）。
                self.hole_view = match self.hole_view {
                    HoleView::Mask => HoleView::Clear,
                    HoleView::Clear => HoleView::Mask,
                };
                self.apply_hole_region(ctx);
                self.set_toast(match self.hole_view {
                    HoleView::Mask => "空白区域：棋盘蒙板",
                    HoleView::Clear => "空白区域：透明 + 鼠标穿透",
                });
            }
            MenuAction::Close => self.close(ctx),
            MenuAction::Destroy => self.destroy(ctx),
        }
    }
}

/// 系统关闭请求（Alt+F4 / 任务栏关闭）该走哪种收尾。
///
/// 返回 `None` 表示本帧没有关闭请求；`Some(true)` = 销毁（Shift），
/// `Some(false)` = 进关闭栈。窗口被系统关闭时 eframe 只销毁 viewport，
/// 不经过 `close()`/`destroy()`；不拦下就会既丢关闭栈又不清理临时图（M2）。
fn close_request_is_destroy(ctx: &egui::Context) -> Option<bool> {
    if !ctx.input(|input| input.viewport().close_requested()) {
        return None;
    }
    Some(ctx.input(|input| input.modifiers.shift))
}

impl eframe::App for PinApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.exiting {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }

        // 系统发起的关闭（Alt+F4 / 任务栏「关闭窗口」）不走 Esc 那条键盘路径：
        // 先取消系统关闭，再按 Esc 的同一语义收尾（Shift = 销毁）。否则
        // viewport 直接消失，关闭栈不写、ephemeral 临时图要等 3 天 GC（M2）。
        if let Some(destroy) = close_request_is_destroy(ctx) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if destroy {
                self.destroy(ctx);
            } else {
                self.close(ctx);
            }
            return;
        }

        // 关闭栈写入失败：先让 toast 显示完，再降级销毁。窗口在这期间保持
        // 原样（拖动/缩放都无所谓），时间到后 `destroy()` 会清掉记录与临时图。
        if let Some(at) = self.close_fallback_at {
            let elapsed = at.elapsed();
            if elapsed.as_secs_f32() >= TOAST_SECS {
                self.destroy(ctx);
                return;
            }
            ctx.request_repaint_after(std::time::Duration::from_secs_f32(
                (TOAST_SECS - elapsed.as_secs_f32()).max(0.0),
            ));
        }

        #[cfg(windows)]
        if !self.tool_style_applied {
            // 窗口在首帧一定已经创建；失败时下一帧重试，不阻塞其它逻辑。
            self.tool_style_applied = apply_tool_window_style();
        }

        #[cfg(windows)]
        if !self.msglog_installed && crate::config::env_flag("PIN_MSGLOG") {
            // 首帧标题/可见性可能还没就绪，失败下一帧重试；只有装上了才置位。
            if let Some(hwnd) = find_pin_window() {
                install_pin_msglog(hwnd);
                self.msglog_installed = true;
            }
        }

        // 验收开关：无鼠标时验证菜单层级。启动后首次进入稳定布局时自动在
        // 窗口中心打开菜单（PIN_TOOL_MENU_AUTOPEN=1），只用于自动化检查
        // 窗口属性/堆叠顺序；真实交互仍由用户手动验证。
        if !self.menu_autopen_done && self.sized && crate::config::env_flag("MENU_AUTOPEN") {
            self.menu_autopen_done = true;
            // 验收场景没有真实点击带来的焦点，先程序化聚焦，否则菜单会被
            // 「贴图失焦两帧」的关闭兜底立刻收掉。
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            // screen_rect() 是 viewport 本地坐标（原点 0,0），open_menu 需要的是
            // 全局屏幕点；加上窗口自身的屏幕原点，窗口不在 (0,0) 时菜单才不会跑偏。
            let window_min = ctx
                .input(|i| i.viewport().inner_rect)
                .map(|rect| rect.min)
                .unwrap_or(egui::Pos2::ZERO);
            let center = window_min + ctx.screen_rect().center().to_vec2();
            self.open_menu(ctx, center);
            crate::debug_log!("pin: menu autopen at {center:?}");
        }

        // 运行状态由后台线程按固定间隔读取，只有状态变化时才唤醒本帧；空闲时
        // 不再每 500ms 重绘整窗。线程创建失败时退回原路径（本帧轮询 + 定时唤醒），
        // 功能与改造前完全一致。
        if self.runtime.is_running() {
            self.apply_runtime_state(ctx);
        } else {
            let now = std::time::Instant::now();
            if should_poll(now, self.last_runtime_poll, RUNTIME_POLL_INTERVAL) {
                self.last_runtime_poll = Some(now);
                self.runtime.set(RuntimeSnapshot::read());
                self.apply_runtime_state(ctx);
            }
            // 空闲时没有输入事件，必须自己安排下一次唤醒，否则隐藏/截图降层要等到
            // 用户碰巧移动鼠标才生效。按“距离上次轮询的剩余时间”申请重绘。
            let next_poll_in = self
                .last_runtime_poll
                .map(|last| RUNTIME_POLL_INTERVAL.saturating_sub(last.elapsed()))
                .unwrap_or(std::time::Duration::ZERO);
            ctx.request_repaint_after(next_poll_in);
        }

        // 不管合成器的分数缩放是多少，都保持「一个图像像素 = 一个物理像素」。
        // Wayland 的 resize 要过几帧才生效，所以重试到表面尺寸匹配为止。
        let ppp = ctx.pixels_per_point().max(0.5);
        // 窗口可能被拖到另一块显示器（或系统改了缩放）：目标比例必须跟着 ppp
        // 走，否则 1:1 会失真。XWayland 上 ppp 恒为表面缩放、真实分数缩放由
        // 合成器下采样，那里仍沿用 spawn 时探测到的值（见 `target_ui_scale`）。
        let ui_scale = target_ui_scale(ppp, self.spec.ui_scale);
        // 同步回 spec：换显示器后关闭再恢复，记录里保存的缩放才是当前值。
        if (self.spec.ui_scale - ui_scale).abs() > 0.01 {
            self.spec.ui_scale = ui_scale;
        }
        let want = egui::vec2(
            self.img.width() as f32 * self.spec.zoom / ui_scale + pin_pad() * 2.0,
            self.img.height() as f32 * self.spec.zoom / ui_scale + pin_pad() * 2.0,
        );
        let rect = ctx.screen_rect();
        // 先让合成器完成初始 configure 再请求改尺寸，
        // 否则 Wayland 可能丢弃或弹回这次请求。
        let settle = std::time::Duration::from_millis(250);
        // 目标尺寸变化（第一次显示或滚轮缩放）时重置重试预算，否则缩放到第 4 次
        // 之后窗口就不再跟随；同时把“上次请求时间”回拨，让新尺寸立即发出。
        if (want - self.target_size).length() > 0.5 {
            self.target_size = want;
            self.resize_attempts = 0;
            self.last_resize = std::time::Instant::now()
                .checked_sub(settle)
                .unwrap_or_else(std::time::Instant::now);
        }
        // 比较的是 egui 点：合成器会把窗口取整到整数设备像素，点层面的亚像素
        // 差异是正常的，不能因此陷入 resize 循环。
        let size_off = (rect.width() - want.x).abs() > 0.5 || (rect.height() - want.y).abs() > 0.5;
        if size_off && self.resize_attempts < 3 {
            if self.last_resize.elapsed() >= settle {
                if crate::config::debug_enabled() {
                    eprintln!(
                        "pin: resize #{} to {:?} zoom={:.2} (rect={:?}, ppp={})",
                        self.resize_attempts + 1,
                        want,
                        self.spec.zoom,
                        rect,
                        ppp
                    );
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(want));
                self.resize_attempts += 1;
                self.last_resize = std::time::Instant::now();
            }
            // 等合成器确认新尺寸；等待期间不要再每 16ms 重绘整张贴图，
            // 按距上次请求的剩余 settle 时间唤醒即可（刚发出请求时下一帧再看）。
            let elapsed = self.last_resize.elapsed();
            let wait = if elapsed >= settle {
                std::time::Duration::from_millis(16)
            } else {
                settle.saturating_sub(elapsed)
            };
            ctx.request_repaint_after(wait);
        }
        if !self.sized {
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(pin_window_level(
                self.snip_hidden,
            )));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            self.sized = true;
            if crate::config::debug_enabled() {
                eprintln!(
                    "pin: screen_rect={:?} ppp={} img={}x{} want={:?}",
                    rect,
                    ppp,
                    self.img.width(),
                    self.img.height(),
                    want
                );
                eprintln!(
                    "timing: pin first update={}ms since app",
                    self.launched.elapsed().as_millis()
                );
            }
        }

        let rect = ctx.screen_rect();
        let image_rect = rect.shrink(pin_pad());
        let painter = ctx.layer_painter(egui::LayerId::background());

        // wgpu(D3D12) 下窗口不透明，留白会直接露出底色；铺一层深灰，
        // 配合 2pt 的窄留白，看起来是一条细边框而不是粗黑框。
        if !crate::renderer::supports_transparent_windows() {
            painter.rect_filled(rect, 2.0, Color32::from_rgb(24, 24, 24));
        }

        // 外发光/阴影：在图片四周的透明留白里叠加低透明度圆角矩形，
        // 越靠近图片越深，形成柔和的投影；再在图片边缘加一圈很淡的白色高光。
        // 不透明后端没有透明留白，画阴影只会加深黑边，直接跳过。
        //
        // 关键：阴影只能画在图片矩形的外侧四块区域。整窗铺低透明度黑色时，
        // 透明洞/半透明像素会透出这些黑层（Ubuntu/XWayland 的 glow 透明窗口
        // 实测整片洞被约 20% 的黑色压暗）；用四块 clip 把阴影限制在图片外，
        // 洞内就不会叠上任何底色。
        if crate::renderer::supports_transparent_windows() {
            for clip in outer_shadow_clips(rect, image_rect) {
                if clip.width() <= 0.0 || clip.height() <= 0.0 {
                    continue;
                }
                let layer = painter.with_clip_rect(clip);
                for i in 0..6 {
                    let t = i as f32;
                    let inset = (PIN_PAD - 1.0 - t).max(0.0);
                    let alpha = (3.0 + t * 3.0) as u8;
                    layer.rect_filled(rect.shrink(inset), 4.0, Color32::from_black_alpha(alpha));
                }
            }
        }
        painter.rect_stroke(
            image_rect.expand(0.5),
            0.0,
            Stroke::new(1.0_f32, Color32::from_white_alpha(30)),
            egui::StrokeKind::Outside,
        );
        // 棋盘蒙板垫在图片下面：图片只有洞的位置是透明的，花纹正好出现在洞里。
        // 用一块 24×24 的平铺纹理（NEAREST_REPEAT），比逐像素/逐块画便宜得多。
        if self.spec.hole_mask && self.hole_view == HoleView::Mask {
            if self.checker.is_none() {
                self.checker = Some(checker_texture(ctx));
            }
            if let Some(checker) = self.checker.as_ref() {
                let side = (CHECKER_BLOCK * 2) as f32;
                let uv = Rect::from_min_max(
                    Pos2::ZERO,
                    Pos2::new(
                        self.img.width() as f32 / side,
                        self.img.height() as f32 / side,
                    ),
                );
                painter.image(checker.id(), image_rect, uv, Color32::WHITE);
            }
        }
        painter.image(
            self.texture.id(),
            image_rect,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE,
        );

        // 洞的边界点线：蒙板模式用来区分「内容 / 被排除的区域」，穿透模式下这是
        // 唯一还能看到洞在哪的提示（窗口已经被剪开了）。
        if self.spec.hole_mask {
            if self.hole_rects.is_none() {
                self.hole_rects = Some(transparent_rects(&self.img));
            }
            if let Some(holes) = self.hole_rects.as_ref() {
                let key = (image_rect, holes.len());
                let stale = self
                    .hole_outline_cache
                    .as_ref()
                    .map(|(cached, _)| *cached != key)
                    .unwrap_or(true);
                if stale {
                    self.hole_outline_cache = Some((
                        key,
                        hole_outline_shapes(
                            holes,
                            image_rect,
                            (self.img.width(), self.img.height()),
                        ),
                    ));
                }
                if let Some((_, shapes)) = self.hole_outline_cache.as_ref() {
                    painter.extend(shapes.iter().cloned());
                }
            }
        }

        // 菜单在独立窗口里，不受贴图窗口区域裁剪；这里只处理“右键打开/轮询选择”。
        let menu_open = self.handle_menu(ctx, rect);
        self.apply_hole_region(ctx);

        let (pressed, wheel, ctrl, copy) = ctx.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.smooth_scroll_delta.y,
                i.modifiers.command,
                // egui-winit 把 Ctrl+C 转成 `Event::Copy`，不会留下 `Key::C`；
                // 两者都接受，否则贴图窗口的 Ctrl+C 永远不触发。
                (i.key_pressed(egui::Key::C) && i.modifiers.command)
                    || i.events
                        .iter()
                        .any(|event| matches!(event, egui::Event::Copy)),
            )
        });

        if wheel.abs() > 0.0 && !ctrl && !menu_open {
            // 滚轮 = 缩放。egui 会把一次滚轮格平滑成多帧事件
            // （实测一档约 80pt），按累计 delta 折算，避免一档放大好几倍。
            // Ctrl+滚轮 不再绑定任何功能（透明度调整已移除）。
            const POINTS_PER_NOTCH: f32 = 80.0;
            let steps = (wheel / POINTS_PER_NOTCH).clamp(-1.5, 1.5);
            let next = clamp_zoom(self.spec.zoom * 1.1_f32.powf(steps));
            if (next - self.spec.zoom).abs() > f32::EPSILON {
                self.spec.zoom = next;
                self.set_toast(format!("缩放 {:.0}%", next * 100.0));
            }
        }

        if !menu_open {
            // 方向键移动贴图窗口；Shift 一次 10pt。
            let (dx, dy, shift) = ctx.input(|i| {
                let dx = if i.key_pressed(egui::Key::ArrowLeft) {
                    -1.0
                } else if i.key_pressed(egui::Key::ArrowRight) {
                    1.0
                } else {
                    0.0
                };
                let dy = if i.key_pressed(egui::Key::ArrowUp) {
                    -1.0
                } else if i.key_pressed(egui::Key::ArrowDown) {
                    1.0
                } else {
                    0.0
                };
                (dx, dy, i.modifiers.shift)
            });
            if dx != 0.0 || dy != 0.0 {
                if let Some(rect) = ctx.input(|i| i.viewport().outer_rect) {
                    let step = if shift { 10.0 } else { 1.0 };
                    let target = rect.min + egui::vec2(dx * step, dy * step);
                    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(target));
                    self.spec.x = target.x;
                    self.spec.y = target.y;
                }
            }
        }

        if pressed && !menu_open {
            // 单击只记录“可能要拖拽”；系统移动循环要等指针真的移动超过阈值
            // 再启动。以前在 `primary_pressed` 就发 `StartDrag`：系统的
            // `SC_MOVE` 模态循环在按钮已经松开之后才开始/结束，用户点完贴图
            // 再点窗口外时就会闪一下系统的拖拽框，看起来像贴图闪了一下边框。
            self.drag_armed = true;
            self.drag_distance = 0.0;
            // Wayland 没有持久置顶，交互时再抬一次；Windows 上点击本身已经
            // 激活窗口，重复发 Focus/WindowLevel 只会触发 winit 重设窗口标志
            // （SetWindowPos + SWP_FRAMECHANGED），带来多余的重绘。
            #[cfg(not(windows))]
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                    egui::WindowLevel::AlwaysOnTop,
                ));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }
        if self.drag_armed && !menu_open {
            let (down, delta) = ctx.input(|i| (i.pointer.primary_down(), i.pointer.delta()));
            if down {
                self.drag_distance += delta.length();
                if self.drag_distance >= DRAG_START_DISTANCE {
                    self.drag_armed = false;
                    crate::debug_log!("pin: 指针移动超过阈值，开始窗口拖拽");
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
            } else {
                self.drag_armed = false;
            }
        }

        if !menu_open && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            let shift = ctx.input(|i| i.modifiers.shift);
            if shift {
                self.destroy(ctx);
            } else {
                self.close(ctx);
            }
        }

        if !menu_open
            && ctx.input(|i| {
                i.pointer
                    .button_double_clicked(egui::PointerButton::Primary)
            })
        {
            self.close(ctx);
        }

        if !menu_open && copy {
            self.copy_image();
        }

        if !menu_open && ctx.input(|i| i.key_pressed(egui::Key::S) && ctrl) {
            self.quick_save();
        }

        if let Some((msg, at)) = &self.toast {
            let elapsed = at.elapsed().as_secs_f32();
            if elapsed < TOAST_SECS {
                let box_rect = Rect::from_center_size(rect.center(), egui::vec2(240.0, 30.0));
                painter.rect_filled(box_rect, 4.0, Color32::from_black_alpha(200));
                painter.text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    msg,
                    egui::FontId::proportional(12.0),
                    Color32::WHITE,
                );
                // 只在 toast 消失时唤醒一次；不要 toast 期间每 80ms 重绘整窗。
                ctx.request_repaint_after(std::time::Duration::from_secs_f32(
                    (TOAST_SECS - elapsed).max(0.0),
                ));
            } else {
                self.toast = None;
            }
        }

        ctx.set_cursor_icon(egui::CursorIcon::Grab);
    }
}

pub(crate) enum SavePathChoice {
    Picked(PathBuf),
    Cancelled,
    /// 系统里没有可用的文件对话框（Linux 缺 zenity/kdialog，或 Windows 的
    /// `GetSaveFileNameW` 真的失败）。调用方可以退回默认路径，但必须告知用户。
    Unavailable,
}

/// 弹出系统「另存为」对话框；`default` 既是初始文件名也是初始目录。
///
/// 取消与失败必须分开返回：用户点取消是明确表示不保存，调用方不能悄悄
/// 退回 Quick Save 写一份；只有对话框本身不可用（平台缺失 / API 失败）才
/// 值得兜底。
#[cfg(windows)]
pub(crate) fn choose_save_path(default: &std::path::Path) -> SavePathChoice {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_HIDEREADONLY, OFN_NOCHANGEDIR,
        OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    // lpstrFile 同时承载「初始路径」和「用户选择」。GetSaveFileNameW 要求
    // 调用前把初始文件名写进这个缓冲区，且 nMaxFile 覆盖整个缓冲区的 UTF-16
    // 容量；32768 个码元与 Win32 长路径上限同量级，常规路径绰绰有余。
    const MAX_FILE_UNITS: usize = 32768;
    let mut file: Vec<u16> = default.as_os_str().encode_wide().collect();
    file.push(0);
    // 极端长路径不截断（截断会指到另一个目录），缓冲区跟着放大即可。
    let capacity = file.len().max(MAX_FILE_UNITS);
    file.resize(capacity, 0);

    // 过滤器是「显示名\0通配符\0…\0\0」的双 NUL 结尾序列；只提供 PNG，
    // 但保留「所有文件」方便用户给已有图改名/覆盖。
    let filter: Vec<u16> = "PNG 图片 (*.png)\0*.png\0所有文件 (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title: Vec<u16> = "另存为".encode_utf16().chain(std::iter::once(0)).collect();
    let ext: Vec<u16> = "png\0".encode_utf16().collect();
    // 显式给 lpstrInitialDir：只把完整路径放进 lpstrFile 时，实际打开的
    // 目录并不稳定（Explorer 样式可能沿用“用户上次选择的目录”，甚至退回
    // 文档）；两个字段都填，首次打开才会落在 Quick Save 目录。
    let initial: Vec<u16> = default
        .parent()
        .map(|dir| {
            dir.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        })
        .unwrap_or_default();

    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        // 贴图窗口是 always-on-top（菜单也排除在 find_pin_window 之外）；
        // 不设 owner 的对话框可能被贴图本身盖住，因此借用本进程的顶层窗口。
        // OCR 结果窗在独立进程里，同一函数会取到它自己的可见窗口。
        hwndOwner: find_pin_window().unwrap_or(std::ptr::null_mut()),
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        lpstrInitialDir: if initial.is_empty() {
            std::ptr::null()
        } else {
            initial.as_ptr()
        },
        // OFN_NOCHANGEDIR：对话框默认会改进程 CWD，后台进程不该被用户的
        // 浏览操作影响后续相对路径解析。
        Flags: OFN_EXPLORER
            | OFN_OVERWRITEPROMPT
            | OFN_NOCHANGEDIR
            | OFN_PATHMUSTEXIST
            | OFN_HIDEREADONLY,
        lpstrDefExt: ext.as_ptr(),
        ..Default::default()
    };

    // 模态阻塞：整个 egui 事件循环停在这里直到用户确认或取消，这正是原生
    // 模态对话框的语义（贴图窗口在对话框关闭前不再刷新，属于预期行为）。
    let ok = unsafe { GetSaveFileNameW(&mut ofn) } != 0;
    if ok {
        let len = file
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(file.len());
        if len > 0 {
            let path = PathBuf::from(String::from_utf16_lossy(&file[..len]));
            crate::debug_log!("pin: save dialog picked {}", path.display());
            return SavePathChoice::Picked(path);
        }
    }

    // 返回 FALSE 且扩展错误为 0 才是「用户取消」；非 0 表示对话框失败
    // （内存不足、模板无效等），只有这种失败才让调用方退回 Quick Save。
    let error = unsafe { CommDlgExtendedError() };
    if error == 0 {
        crate::debug_log!("pin: save dialog cancelled");
        SavePathChoice::Cancelled
    } else {
        crate::debug_log!("pin: save dialog failed: CommDlgExtendedError={error}");
        SavePathChoice::Unavailable
    }
}

/// 系统文件对话框的「用户取消」退出码。
///
/// zenity 与 kdialog 都用 1 表示取消；其它非零码是运行失败（GTK 初始化失败、
/// 无 dbus 等），不能静默当成取消，否则「另存为」会变成一个没反应的按钮。
#[cfg(any(target_os = "linux", test))]
fn dialog_cancelled(code: Option<i32>) -> bool {
    code == Some(1)
}

#[cfg(not(windows))]
pub(crate) fn choose_save_path(default: &std::path::Path) -> SavePathChoice {
    #[cfg(target_os = "linux")]
    {
        let filename = format!("--filename={}", default.display());
        match std::process::Command::new("zenity")
            .args([
                "--file-selection",
                "--save",
                "--confirm-overwrite",
                &filename,
            ])
            .output()
        {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !text.is_empty() {
                    return SavePathChoice::Picked(PathBuf::from(text));
                }
            }
            // zenity 存在但用户取消：不要继续尝试 kdialog。
            Ok(out) if dialog_cancelled(out.status.code()) => return SavePathChoice::Cancelled,
            // 其它非零退出（GTK 初始化失败、无 dbus 等）是运行失败，不能当成取消：
            // 继续尝试 kdialog，最后落到 Quick Save 兜底。
            _ => {}
        }
        if let Some(default) = default.to_str() {
            if let Ok(out) = std::process::Command::new("kdialog")
                .args(["--getsavefilename", default, "PNG (*.png)"])
                .output()
            {
                if out.status.success() {
                    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !text.is_empty() {
                        return SavePathChoice::Picked(PathBuf::from(text));
                    }
                }
                if dialog_cancelled(out.status.code()) {
                    return SavePathChoice::Cancelled;
                }
            }
        }
    }
    let _ = default;
    SavePathChoice::Unavailable
}
