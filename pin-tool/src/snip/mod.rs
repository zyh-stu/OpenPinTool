mod annotations;
mod canvas;
mod export;
mod magnifier;
mod raise;
mod region;
mod scroll;
mod scroll_dump;
#[cfg(windows)]
mod scroll_outline;
#[cfg_attr(not(windows), allow(dead_code))]
mod scroll_wheel;
mod scroll_worker;
mod selection;
mod tall;
mod toolbar;
mod undo;

use annotations::{Annotations, ShapeDrag};
use canvas::{build_tiles, draw_region, draw_region_tinted, draw_shape, Tile};
use raise::{RaiseRecovery, RaiseRecoveryAction};
use region::{RectI, RegionOp, RegionShape};
use selection::{Selection, SelectionDrag};
use tall::TallView;
use undo::{EditHistory, RegionSnapshot, Step};

use crate::capture::{pixelated, Screen};
use crate::model::{Shape, Tool, MOSAIC_BLOCK};
use eframe::egui;
use egui::{Align2, Color32, FontId, Pos2, Rect, Stroke, TextureOptions, Vec2};
use image::RgbaImage;
pub(crate) use scroll::StopReason;
use scroll::Viewport;
use scroll_worker::{Region, ScreenFrameSource, ScrollEvent, ScrollWorker};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    Copy,
    Save,
    /// 工具栏保存按钮：弹出系统「另存为」对话框，把结果保存到用户选定的路径。
    SaveAs,
    /// 快速保存到 Quick Save 目录，并把保存文件的绝对路径复制到剪贴板。
    SavePath,
    Pin,
    /// 识别文字（本项目扩展）。不参与 `-o` 输出计划，交给 OCR 结果窗进程。
    Ocr,
    Cancel,
}

/// 工具栏尺寸（点）的兜底值：只在首帧（还没实测过）用于定位。
/// 之后一律用上一帧实测尺寸——三行/两行切换时高度不同，硬编码会压到选区。
const TOOLBAR_FALLBACK_WIDTH: f32 = 520.0;
const TOOLBAR_FALLBACK_HEIGHT: f32 = 96.0;

/// 形状门禁的提示文案：工具栏 tooltip 与 `start_scroll_capture` 的兜底共用。
const SCROLL_NEEDS_RECT: &str = "滚动截图只支持实心矩形选区，请先重选";

/// 滚动截图最小选区的宽度（图像像素）。
///
/// 窄于这个宽度后横向可用于对齐的列太少，拼接的偏移估计会整段偏掉。
const SCROLL_MIN_WIDTH_PX: u32 = 16;

/// 滚动截图最小选区的高度（图像像素）。
///
/// 短于这个高度时相邻两帧的重叠带不足，匹配不到稳定偏移。
const SCROLL_MIN_HEIGHT_PX: u32 = 64;

/// 选区小于 [`SCROLL_MIN_WIDTH_PX`]×[`SCROLL_MIN_HEIGHT_PX`] 时的提示文案。
///
/// 工具栏 tooltip 与 `start_scroll_capture` 的兜底共用一份，避免两处漂移。
const SCROLL_MIN_SIZE_HINT: &str = "选区至少 16×64 像素";

/// 滚动结束后的 F3 冷却时间。
///
/// 结束滚动和「贴图」都绑在 F3：若同一次按下（或按键重复）在结束的下一帧
/// 再到达，会立刻把长图贴出去，用户看不到预览。结束瞬间之后这段时间内
/// 收到的 F3 / `request_pin` 一律丢弃，等用户再按一次。
const SCROLL_PIN_GUARD: std::time::Duration = std::time::Duration::from_millis(300);

/// 点击「保存」按钮后，等几帧让覆盖层缩成 1×1 再弹系统保存对话框。
///
/// 视口命令要到本帧 `update` 返回后才由 winit 处理；对话框是同步阻塞调用，
/// 若在同一帧直接弹框，全屏覆盖层会压在对话框上面（Linux 下还是置顶窗口）。
/// 保留可见小窗而不是 `Visible(false)`，避免 Windows 上隐藏后 egui 不再出帧，
/// 对话框不可用时就没法恢复覆盖层与 toast。
const SAVE_DIALOG_HIDE_FRAMES: u8 = 3;

/// 失败提示（重叠不足/未对齐）在 HUD 上的停留时间。
const SCROLL_HINT_TTL: std::time::Duration = std::time::Duration::from_millis(2500);

/// 滚动截图的交互模式。
///
/// 手动是默认：由用户自己滚动，F3 结束并进入预览。自动滚轮注入保留为过渡
/// 开关（`PIN_TOOL_SCROLL_AUTO=1`），确认手动覆盖所有场景后再整体删除。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollMode {
    Manual,
    Auto,
}

impl ScrollMode {
    fn is_auto(self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// 本次滚动截图用哪种模式（纯函数，便于单测）。
///
/// 自动只是过渡能力：必须显式请求、平台支持注入，且目标没有被 UIPI 拦截；
/// 任何一条不满足都回到手动。手动不需要任何能力，总是可用。
fn scroll_mode(auto_supported: bool, elevation_blocked: bool, auto_requested: bool) -> ScrollMode {
    if auto_requested && auto_supported && !elevation_blocked {
        ScrollMode::Auto
    } else {
        ScrollMode::Manual
    }
}

/// 结束后对外的原因：向上滚手势覆盖 worker 的「用户停止」。
///
/// worker 只知道自己被停止；方向观察在 UI 层，收尾时按手势改写原因，
/// 预览和 toast 才能说明是「向上回滚」结束的。其它内部原因（尺寸变化、
/// 帧数上限等）优先保留。
fn scroll_finish_reason(worker: scroll::StopReason, stopped_by_back: bool) -> scroll::StopReason {
    if stopped_by_back && worker == scroll::StopReason::User {
        scroll::StopReason::ScrolledBack
    } else {
        worker
    }
}

pub struct Outcome {
    pub image: RgbaImage,
    /// 本次截图使用的完整底图（可能是当前屏幕，也可能是回放的历史底图）。
    pub base: Arc<RgbaImage>,
    /// 底图左上角在虚拟屏中的物理像素坐标。回放历史底图后它与当前屏幕不同，
    /// 贴图位置和历史记录都必须用它，而不是抓屏时的原点。
    pub base_origin: (i32, i32),
    /// 底图来自历史回放时，记录它在索引里的相对路径；写历史时直接复用，
    /// 不再保存一份内容相同的整屏 PNG。
    pub base_image: Option<String>,
    /// 底图像素尺寸，用作历史选区换算的参考画布。
    pub canvas: (u32, u32),
    pub action: Action,
    /// 用户通过工具栏按钮/快捷键显式选择了动作：本次截图忽略 CLI 的 `-o` 输出列表。
    pub explicit: bool,
    pub x: i32,
    pub y: i32,
    /// 裁剪区域在冻结画面中的左上角（截图像素），用于历史回放。
    pub image_x: i32,
    pub image_y: i32,
    /// 不规则选区的矩形集合（`[x, y, w, h]`，冻结画面像素）。
    /// `None` 表示纯矩形选区，历史记录保持紧凑。
    pub region: Option<Vec<[i32; 4]>>,
    /// 本次结果是否来自滚动截图（长图）。历史据此标记不可回放、来源 `scroll`。
    pub scroll: bool,
    /// 初始冻结画面的物理高度；长图贴图据此计算适配屏幕的初始缩放。
    pub screen_height_px: u32,
    /// 「另存为」对话框选中的路径；仅 `Action::SaveAs` 时由覆盖层写入。
    pub save_path: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Select,
    Annotate,
}

/// 正在拖动的标注。
struct TextEditState {
    pos: (f32, f32),
    buffer: String,
    focus_requested: bool,
    had_focus: bool,
}

/// 一次「＋ 区域 / － 区域」操作（一次性手势）。
///
/// 为什么单独存一份 `before` 而不是把形状变更塞进标注撤销栈：一期只承诺
/// 「本次操作可取消」，而形状是选区几何的一部分、会影响导出尺寸，塞进同一个
/// 撤销栈会让 Ctrl+Z 的语义在两个对象之间跳变（见 spec 的 Out of Scope）。
struct RegionEdit {
    op: RegionOp,
    /// 进入操作时的形状，Esc / 右键恢复它。
    before: RegionShape,
    /// 进入操作时的选区。纯矩形选区可能带小数边，恢复时要一模一样。
    before_sel: Selection,
    /// 拖拽起点（截图像素）；松开后清空。
    anchor: Option<(f32, f32)>,
    /// 当前拖出的矩形（截图像素）。
    marquee: Option<Selection>,
    /// 按 marquee 缓存的预览形状，只在 marquee 的整数矩形变化时重算。
    preview: Option<RegionShape>,
    preview_key: Option<RectI>,
}

enum ScrollState {
    /// 覆盖层隐藏、worker 正在采样。
    Capturing {
        worker: ScrollWorker,
        events: Receiver<ScrollEvent>,
        origin: (i32, i32),
        /// Windows 下首帧恢复焦点只做一次；隐藏命令需要先被处理。
        focus_restored: bool,
        /// 本次是否真的注入了滚轮；用于把「未检测到滚动」解释成权限/Raw Input 问题。
        auto: bool,
        /// 自动滚轮不可用时的具体原因（Windows UIPI）；Wayland 的通用提示由 `auto=false` 推出。
        manual_hint: Option<&'static str>,
        /// 最新进度（帧数、当前长图高度），供滚动中的 HUD 显示。
        last: (u32, u32),
        /// 最近的失败提示（重叠不足/未对齐）与时刻；HUD 短暂显示。
        hint_at: Option<(std::time::Instant, &'static str)>,
        /// 已经跳过一段无法对齐的内容；在成功追加前持续提示「按 F3 结束」。
        gap: bool,
        /// 本次结束是否由「向上滚」手势触发；收尾时报告 `ScrolledBack`。
        stopped_by_back: bool,
        /// 手动模式的全局滚轮观察；离开 Capturing 时随状态一起卸载。
        #[cfg(windows)]
        wheel_watch: Option<scroll_wheel::InputWatcher>,
        /// 选区在屏幕上的矩形（点），用于把 HUD 放到不遮挡抓取区域的位置。
        selection: egui::Rect,
        /// 选区在虚拟屏上的物理矩形，供 Win32 描边窗口精确定位。
        // 只有 Windows 的描边窗口会读它；其它平台保留字段让状态结构一致。
        #[cfg_attr(not(windows), allow(dead_code))]
        outline: Region,
    },
}

impl ScrollState {
    fn label(&self) -> &'static str {
        match self {
            Self::Capturing { .. } => "capturing",
        }
    }
}

/// 点击「保存」按钮后的短暂等待态：先隐藏覆盖层，再异步等待系统保存对话框。
struct PendingSaveDialog {
    /// 对话框默认路径（配置的 Quick Save 目录 + 默认时间戳文件名）。
    default_path: PathBuf,
    /// 还需等待的帧数，让隐藏窗口的命令生效后再弹框。
    frames: u8,
    /// 缩窗完成后在后台线程启动的对话框句柄（`update` 非阻塞轮询）。
    dialog: Option<crate::save_dialog::SaveDialog>,
}

pub struct SnipApp {
    /// 当前显示的底图（可能是本次抓屏，也可能是回放的历史底图）。
    screen: Screen,
    /// 本次 F1 抓到的原始画面；回放历史后按 `.` 用它切回“当前画面”。
    live_image: Arc<RgbaImage>,
    live_origin: (i32, i32),
    /// 当前画面本身是长图（滚动截图 / 夹具）时，切回“当前画面”要重建的视口参数。
    ///
    /// 不能只靠 `live_image` 判断：普通截图和长图都只是像素，`Some` 表示
    /// 回到当前画面时必须恢复 `TallView`（滚轮浏览、整图选区），而不是当成
    /// 一张超高的普通冻结画面来绘制。
    live_tall: Option<tall::LiveTall>,
    /// 长图预览模式；`Some` 时选区固定为整张图，绘制走视口分支。
    tall: Option<TallView>,
    /// 滚动截图的采样状态；与 `tall` 互斥。
    scroll: Option<ScrollState>,
    /// 初始覆盖层的逻辑几何，用于隐藏后重新显示。
    overlay_geometry: (f32, f32, f32, f32),
    /// 初始冻结画面的物理高度；长图贴图适配屏幕时使用。
    overlay_screen_height_px: u32,
    /// 上一帧实测的工具栏尺寸（点）：三行布局的高度随模式变化，
    /// 定位必须用实测值，否则「下方放不下就翻到选区上方」会判断错。
    toolbar_size: Vec2,
    /// 是否由守护进程 spawn（决定滚动截图入口是否可用）。
    daemon_managed: bool,
    /// 截图进程启动时的前台窗口；Windows 隐藏覆盖层后尝试恢复焦点。
    foreground: Option<crate::platform::Foreground>,
    /// Windows 抓屏期间窗口在屏幕外；这里保存抓屏完成后的真实位置/尺寸。
    pending_move: Option<(f32, f32, f32, f32)>,
    /// 还需经过几次 update 才移动到真实位置（先让首帧在屏幕外画完）。
    pending_move_frames: u8,
    bg_tiles: Vec<Tile>,
    mosaic_tiles: Vec<Tile>,
    /// 当前 `mosaic_tiles` 覆盖的图像像素区域 `[x, y, w, h]`。
    ///
    /// 马赛克纹理只按标注包围盒生成；区域变化（或标注移到缓存外）时重建，
    /// 撤销/擦除只让缓存变大，不残留可见内容。
    mosaic_region_key: Option<[i32; 4]>,
    /// 生成当前纹理时使用的选区原点（`pixel_rect` 左上角）。
    ///
    /// 块网格锚定在选区左上角，所以「区域仍被包含」不足以复用缓存：选区向左/上
    /// 扩或移动后，同样的区域会对应不同的块边界（pitfalls §11.37）。
    mosaic_anchor: Option<(i32, i32)>,
    tiles_ready: bool,
    phase: Phase,
    sel: Option<Selection>,
    /// 不规则选区形状（多块或带洞）；`None` 表示选区就是 `sel` 这个矩形。
    ///
    /// 不变量：`region.is_some()` 时 `sel` 必须等于 `region.bounds()`。所有旧
    /// 代码继续读 `sel`（压暗、标注裁剪、滚动入口、历史 bbox），只有渲染、导出、
    /// 命中和历史感知形状；构造/提交处统一走 `apply_region_shape`。
    region: Option<RegionShape>,
    /// 正在进行的一次性「＋/－ 区域」拖拽；`Some` 时工具栏与其它交互让路。
    region_edit: Option<RegionEdit>,
    sel_drag: Option<SelectionDrag>,
    tool: Tool,
    color: [u8; 4],
    width: f32,
    annotations: Annotations,
    /// 标注编辑与区域加减共用的撤销 / 重做栈（按时间顺序）。
    history: EditHistory,
    draft: Option<Shape>,
    shape_drag: Option<ShapeDrag>,
    text_edit: Option<TextEditState>,
    toast: Option<(String, std::time::Instant)>,
    outcome: Arc<Mutex<Option<Outcome>>>,
    scale: f32,
    ppp_set: bool,
    cursor_px: (f32, f32),
    default_action: Action,
    /// 截图界面内「快速保存并复制路径」快捷键（默认 Ctrl+B，可在首选项改绑）。
    quick_save_path_hotkey: crate::hotkey::Hotkey,
    focus_lost_at: Option<std::time::Instant>,
    refocus_attempts: u32,
    /// F1 唤起后等待焦点恢复；Wayland 无法自行聚焦，超时后请 daemon 重新截图。
    raise_recovery: RaiseRecovery,
    request_pin: bool,
    /// 滚动截图刚结束时的 F3 冷却截止；`Some` 且未到时丢弃贴图请求。
    scroll_pin_guard: Option<std::time::Instant>,
    /// 已提交收尾动作（防止 F3 双通道/按键重复在同一会话里再次导出贴图）。
    finishing: bool,
    /// 「保存」按钮等待缩窗生效后弹系统保存对话框；`Some` 时本帧只推进流程。
    pending_save_dialog: Option<PendingSaveDialog>,
    history_areas: Vec<crate::history::ReplayEntry>,
    history_pos: Option<usize>,
    history_loop: bool,
    /// 历史底图的解码缓存（最近两条）。
    ///
    /// 0.6.0 起长图也参与 `,` / `.` 回放，整张长图 PNG 可达上百 MB，同步解码
    /// 要让覆盖层冻结一秒以上；而最常见的用法是两条记录来回切换（A→B→A），
    /// 每次都全量重解码。缓存键是记录在 `history_areas` 里的下标，底图文件
    /// 一次会话内不可变，不需要失效机制。只保留两条：暂离的那张就是
    /// `screen.image` 共享的 `Arc`，净增内存最多一张暂离底图；再多只是让
    /// 「一直往前翻」的场景多吃内存，命中不了第三次切换。
    ///
    /// 空槽的键是 `usize::MAX`：下标 0 是真实记录，不能当「空」用。
    replay_cache: [(usize, Option<Arc<RgbaImage>>); 2],
    /// 让「正在截图」标记活到覆盖层关闭；Windows 在窗口创建后才创建它。
    _snip_active: Option<crate::runtime::SnipActive>,
    /// 滚动采样期间的 HUD 是否已打开；结束时需要显式关闭。
    hud_open: bool,
    /// Windows 采样期间的选区描边窗口。
    ///
    /// egui 的透明子 viewport 在 Windows/glow 下会被合成成黑色，因此描边
    /// 使用独立的 Win32 分层窗口；它也不会被不带 CAPTUREBLT 的 GDI 抓屏拼入长图。
    #[cfg(windows)]
    scroll_outline: Option<scroll_outline::ScrollOutline>,
    /// 本次滚动采样里描边窗已经失败过的次数（0 = 还没失败）。
    ///
    /// 建窗失败通常是环境性的，逐帧重试只会反复 spawn 线程、拖慢 100ms 一轮的
    /// 采样界面；这里只允许退避后重试一次，计数在每次新的滚动采样开始时清零。
    #[cfg(windows)]
    scroll_outline_failures: u8,
    /// 最近一次描边建窗失败的时刻，用于 `scroll_outline::retry_allowed` 的退避判定。
    #[cfg(windows)]
    scroll_outline_last_failure: Option<std::time::Instant>,
    /// 进程启动时刻，仅用于 debug 模式记录「按下热键 → 覆盖层首帧」的耗时。
    launched: std::time::Instant,
    /// UI 帧计数：`--debug` 时定期输出，用来判断卡死时事件循环是否还在跑。
    update_count: u64,
    /// Windows 首帧对齐自检的剩余次数。
    ///
    /// 抓屏阶段报告的 `scale` 不可信，窗口尺寸最终必须与底图的物理像素一致，
    /// 否则圈选时底图会被拉伸（见 `fit_overlay_window`）。其他平台没有这个自检，
    /// 字段整体 `cfg` 掉，避免 Linux 构建出现「从未读取」警告。
    #[cfg(windows)]
    fit_checks: u8,
}

impl SnipApp {
    pub fn new(cc: &eframe::CreationContext<'_>, screen: Screen) -> Self {
        Self::from_screen(&cc.egui_ctx, screen)
    }

    /// 与窗口无关的构造（`new` 的实体）。
    ///
    /// 拆出来的唯一理由是单测：`eframe::CreationContext` 里有私有句柄，测试
    /// 伪造不出来，而状态机（加减区域、Esc 恢复、滚动门禁）值得在无窗口下覆盖。
    fn from_screen(ctx: &egui::Context, screen: Screen) -> Self {
        crate::debug_log!(
            "snip app: new screen={}x{} origin=({}, {}) scale={} ppp={}",
            screen.image.width(),
            screen.image.height(),
            screen.x,
            screen.y,
            screen.scale,
            ctx.pixels_per_point()
        );
        // 记住原始冻结帧：回放历史后还要能切回来，不能只保留最后一次加载的底图。
        let scale = screen.scale;
        let overlay_screen_height_px = screen.image.height();
        let live_image = screen.image.clone();
        let live_origin = (screen.x, screen.y);
        // 隐藏覆盖层后要按原几何重新显示；此时 screen 会被长图替换，先记下来。
        let overlay_geometry = (
            screen.x as f32 / scale,
            screen.y as f32 / scale,
            screen.image.width() as f32 / scale,
            screen.image.height() as f32 / scale,
        );
        let daemon_managed = crate::config::env_flag("DAEMON");
        let font_started = std::time::Instant::now();
        crate::font::install(ctx);
        // 登记唤醒点：控制事件 / SIGUSR self-pipe 线程收到 F1/F3 后直接请求重绘，
        // 覆盖层空闲时不再依赖 200ms 定时轮询。
        crate::runtime::register_snip_waker(ctx.clone());
        if crate::config::debug_enabled() {
            eprintln!(
                "timing: font install={}ms",
                font_started.elapsed().as_millis()
            );
        }
        // 主题跟随系统：egui-winit 会用 `RawInput::system_theme` 覆盖 `set_visuals`，
        // 所以这里显式声明「跟随系统」，而不是写死 `Visuals::dark`（写了也会被覆盖，
        // 只会让人以为工具栏应该是深色）。实际效果见 `docs/pitfalls.md` §8.6。
        ctx.options_mut(|options| options.theme_preference = egui::ThemePreference::System);

        let initial_tool = crate::config::env_value("TOOL")
            .and_then(|name| {
                Tool::all()
                    .into_iter()
                    .find(|tool| format!("{tool:?}").eq_ignore_ascii_case(&name))
            })
            .unwrap_or(Tool::Rect);

        let mut app = Self {
            screen,
            live_image,
            live_origin,
            live_tall: None,
            tall: None,
            scroll: None,
            overlay_geometry,
            overlay_screen_height_px,
            toolbar_size: Vec2::new(TOOLBAR_FALLBACK_WIDTH, TOOLBAR_FALLBACK_HEIGHT),
            daemon_managed,
            foreground: None,
            pending_move: None,
            pending_move_frames: 0,
            bg_tiles: Vec::new(),
            mosaic_tiles: Vec::new(),
            mosaic_region_key: None,
            mosaic_anchor: None,
            tiles_ready: false,
            phase: Phase::Select,
            sel: None,
            region: None,
            region_edit: None,
            sel_drag: None,
            tool: initial_tool,
            color: [255, 59, 48, 255],
            width: 3.0,
            annotations: Annotations::default(),
            history: EditHistory::default(),
            draft: None,
            shape_drag: None,
            text_edit: None,
            toast: None,
            outcome: Arc::new(Mutex::new(None)),
            scale,
            ppp_set: false,
            cursor_px: (0.0, 0.0),
            default_action: Action::Copy,
            quick_save_path_hotkey: crate::hotkey::Hotkey::parse(
                crate::hotkey::DEFAULT_QUICK_SAVE_PATH_HOTKEY,
            )
            .expect("内置默认的快速保存并复制路径快捷键必须合法"),
            focus_lost_at: None,
            refocus_attempts: 0,
            raise_recovery: RaiseRecovery::default(),
            request_pin: false,
            scroll_pin_guard: None,
            finishing: false,
            pending_save_dialog: None,
            history_areas: Vec::new(),
            history_pos: None,
            history_loop: false,
            replay_cache: [(usize::MAX, None), (usize::MAX, None)],
            _snip_active: None,
            hud_open: false,
            #[cfg(windows)]
            scroll_outline: None,
            #[cfg(windows)]
            scroll_outline_failures: 0,
            #[cfg(windows)]
            scroll_outline_last_failure: None,
            launched: std::time::Instant::now(),
            update_count: 0,
            #[cfg(windows)]
            fit_checks: 4,
        };
        app.toast = Some((app.select_toast(), std::time::Instant::now()));
        crate::debug_log!("snip app: new done daemon_managed={}", app.daemon_managed);
        app
    }

    pub fn outcome(&self) -> Arc<Mutex<Option<Outcome>>> {
        self.outcome.clone()
    }

    /// 选区阶段的提示文案；有历史底图时顺带提示 `,` / `.` 的用法。
    fn select_toast(&self) -> String {
        if self.history_areas.is_empty() {
            "拖拽选择区域   ·   Esc 取消".to_string()
        } else {
            format!(
                "拖拽选择区域   ·   , / . 切换 {} 张历史底图（. 回到当前画面）   ·   Esc 取消",
                self.history_areas.len()
            )
        }
    }

    /// 用一个预选区直接进入标注阶段（`x0, y0, x1, y1`，截图像素）。
    ///
    /// `region` 是历史记录里的不规则形状（`[x, y, w, h]` 列表）；纯矩形选区传
    /// `None`。形状能恢复时以形状为准（`sel` 由它的 bbox 得出），恢复失败时
    /// 退回 `preset` 矩形，不把损坏的记录变成怪形状。
    pub fn with_preset(
        mut self,
        preset: (f32, f32, f32, f32),
        region: Option<&[[i32; 4]]>,
    ) -> Self {
        if !self.apply_recorded_area(preset, region) {
            self.toast = Some((self.select_toast(), std::time::Instant::now()));
        }
        self
    }

    /// 把一条「记录里的选区」恢复成待标注状态。
    ///
    /// 这是「记录 → 选区」的唯一入口：`--last` 预选区与 `,` / `.` 回放共用，
    /// 形状解码也只在里完成，两条路径不会各接一次线。
    ///
    /// 返回 false 表示预选区无效（完全在画面外或面积为 0），调用方应保留
    /// 选区阶段的提示，否则用户会看到一个“确认了但什么都没发生”的空流程。
    fn apply_recorded_area(
        &mut self,
        preset: (f32, f32, f32, f32),
        region: Option<&[[i32; 4]]>,
    ) -> bool {
        let iw = self.screen.image.width() as f32;
        let ih = self.screen.image.height() as f32;
        let candidate = Selection {
            x0: preset.0,
            y0: preset.1,
            x1: preset.2,
            y1: preset.3,
        };
        let Some(selection) = candidate.clamped(iw, ih) else {
            return false;
        };
        let shape = region.and_then(|rects| {
            RegionShape::decode(rects, self.screen.image.width() as i32, ih as i32)
        });
        match shape {
            Some(shape) => {
                // 形状是权威：`sel` 必须等于它的 bbox，后续导出/压暗才对得上。
                let sel = shape.to_selection();
                self.store_shape(shape, sel);
            }
            None => {
                self.sel = Some(selection);
                self.region = None;
                self.check_region_invariant();
            }
        }
        self.region_edit = None;
        self.phase = Phase::Annotate;
        self.toast = None;
        true
    }

    /// 用户按 Enter 确认时执行的动作。
    pub fn with_default_action(mut self, action: Action) -> Self {
        self.default_action = action;
        self
    }

    /// 注入首选项/配置校验后的界面内「快速保存并复制路径」快捷键。
    pub fn with_quick_save_path_hotkey(mut self, hotkey: crate::hotkey::Hotkey) -> Self {
        self.quick_save_path_hotkey = hotkey;
        self
    }

    /// 记录进程启动时刻，供 debug 日志计算首帧总耗时。
    pub fn with_launch_time(mut self, launched: std::time::Instant) -> Self {
        self.launched = launched;
        self
    }

    /// 持有「正在截图」标记，直到覆盖层退出。
    pub fn with_snip_active(mut self, active: Option<crate::runtime::SnipActive>) -> Self {
        self._snip_active = active;
        self
    }

    /// 注入历史底图，供选择阶段用 `,` / `.` 回放。
    pub fn with_history(mut self, entries: Vec<crate::history::ReplayEntry>, looped: bool) -> Self {
        self.history_areas = entries;
        self.history_loop = looped;
        // 缓存键是 `history_areas` 的下标：注入新列表后旧下标指向的内容可能
        // 完全不同，必须一并清空，否则会命中错图。
        self.replay_cache = [(usize::MAX, None), (usize::MAX, None)];
        if !self.history_areas.is_empty() {
            // 文案与选区阶段的默认提示共用 `select_toast`，避免两处漂移。
            self.toast = Some((self.select_toast(), std::time::Instant::now()));
        }
        self
    }

    /// 记录截图启动时的前台窗口（Windows 用）。
    pub fn with_foreground(mut self, foreground: Option<crate::platform::Foreground>) -> Self {
        self.foreground = foreground;
        self
    }

    /// 首帧在屏幕外渲染完成后，把覆盖层移到抓屏的真实位置。
    pub fn with_pending_move(mut self, pending: Option<(f32, f32, f32, f32)>) -> Self {
        self.pending_move = pending;
        // 第 1 次 update 只负责画首帧；第 2 次 update 再移动，避免闪一帧空白。
        self.pending_move_frames = if pending.is_some() { 2 } else { 0 };
        self
    }

    /// 选区是否达到滚动截图的最小尺寸（截图像素）。
    #[cfg_attr(not(windows), allow(dead_code))]
    fn scroll_selection_ok(&self) -> bool {
        self.sel
            .map(|selection| {
                selection.x1 - selection.x0 >= SCROLL_MIN_WIDTH_PX as f32
                    && selection.y1 - selection.y0 >= SCROLL_MIN_HEIGHT_PX as f32
            })
            .unwrap_or(false)
    }

    /// 滚动截图按钮的可用状态与不可用原因。
    ///
    /// 「只支持实心矩形选区」必须在这里说清楚：带洞/多块时拼接算法按整块矩形
    /// 对齐新帧，形状一旦不是矩形就没有意义，只禁用而不给原因会让用户以为卡住。
    #[cfg_attr(not(windows), allow(dead_code))]
    fn scroll_button_state(&self) -> (bool, &'static str) {
        if self.tall.is_some() {
            return (false, "已经是长图，不能再滚动截图");
        }
        // 形状门禁放在平台判断之前：两个平台对「为什么不支持」要给出同一句原因，
        // 单测也才能在 Linux 上验证同一条规则。
        if self.region.is_some() {
            return (false, SCROLL_NEEDS_RECT);
        }
        // 滚动截图目前只支持 Windows；Ubuntu 端不再暴露入口。
        if !cfg!(windows) {
            return (false, "滚动截图只支持 Windows");
        }
        if !self.daemon_managed {
            return (false, "需要由守护进程启动截图");
        }
        if !self.scroll_selection_ok() {
            return (false, SCROLL_MIN_SIZE_HINT);
        }
        (true, "手动滚动选区，按 F3 结束并拼接为长图")
    }

    /// Windows：让覆盖层窗口的物理像素与冻结底图一一对应。
    ///
    /// 底图按物理像素抓取（例如 3840×2160），窗口逻辑尺寸必须是 `image / ppp`，
    /// 才能保证「1 个图像像素 == 1 个屏幕像素」。抓屏阶段报告的 `Screen::scale`
    /// 来自 xcap 的 `scale_factor()`，在抓屏线程里偶尔返回 1.0（本机 200% 缩放下
    /// 实测约 10% 的会话），按它算出来的窗口会变成 `image / 1` 点 —— 实际放大 2 倍，
    /// 圈选时底图看起来就是「被放大了」。
    ///
    /// 这里不信抓屏阶段的 scale：直接用窗口自己的 ppp 反推，并在移动完成后的
    /// 开头几帧自检、必要时纠正一次；每一步都写 `snip overlay fit:` 日志，
    /// 下次复现时可以直接从日志判断是哪一环算错。
    #[cfg(windows)]
    fn fit_overlay_window(&mut self, ctx: &egui::Context, rect: Rect) {
        // 还没移到屏幕内时窗口位置/尺寸都不是最终值，等 pending_move 完成后再自检。
        if self.fit_checks == 0
            || self.pending_move.is_some()
            || self.tall.is_some()
            || self.scroll.is_some()
            || rect.width() <= 1.0
        {
            return;
        }
        let (iw, ih) = self.screen.image.dimensions();
        let ppp = ctx.pixels_per_point().max(0.5);
        let want = egui::vec2(iw as f32 / ppp, ih as f32 / ppp);
        if (want.x - rect.width()).abs() <= 1.5 && (want.y - rect.height()).abs() <= 1.5 {
            self.fit_checks = 0;
            // 恢复覆盖层时用的几何只从「原始底图 + ppp」推导，**不能**读窗口当前
            // outer_rect：给窗口发 Position 后要过一帧才生效，这一帧读到的还是
            // 屏幕外的旧位置（本机是 -16384），恢复时会直接把覆盖层移出屏幕，
            // 表现为「滚动截图结束后不出现圈选页、只剩任务栏图标」。
            self.overlay_geometry = (
                self.live_origin.0 as f32 / ppp,
                self.live_origin.1 as f32 / ppp,
                self.live_image.width() as f32 / ppp,
                self.live_image.height() as f32 / ppp,
            );
            let outer = ctx.input(|i| i.viewport().outer_rect);
            crate::debug_log!(
                "snip overlay fit: ok image={}x{} ppp={} rect={}x{} geometry={:?} outer={:?}",
                iw,
                ih,
                ppp,
                rect.width(),
                rect.height(),
                self.overlay_geometry,
                outer.map(|r| (r.min.x, r.min.y, r.width(), r.height()))
            );
            return;
        }
        self.fit_checks = self.fit_checks.saturating_sub(1);
        crate::debug_log!(
            "snip overlay fit: MISMATCH image={}x{} ppp={} rect={}x{} capture_scale={} -> resize to {}x{}pt (looks {}x{})",
            iw,
            ih,
            ppp,
            rect.width(),
            rect.height(),
            self.screen.scale,
            want.x,
            want.y,
            rect.width() * ppp / iw as f32,
            rect.height() * ppp / ih as f32
        );
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(want));
        ctx.request_repaint();
    }

    /// 把隐藏的覆盖层按原几何重新显示。
    fn show_overlay(&self, ctx: &egui::Context) {
        // 只有 Windows 分支会改写这四个值；其它平台保留不可变绑定即可。
        #[cfg_attr(not(windows), allow(unused_mut))]
        let (mut x, mut y, mut width, mut height) = self.overlay_geometry;
        // 防御：几何一旦落在屏幕外（历史 bug 里读到过窗口移动前的 -16384），
        // 覆盖层会整块消失、只剩任务栏图标，用户只能强杀进程。这里回退到
        // 「原始底图 + 窗口 ppp」，宁可重算也不要把人卡在不可见窗口里。
        // 这段只在 Windows 编译；is_wayland() 在 Windows 上恒为 false，
        // 不必再判断（Wayland 的定位由 Fullscreen 命令处理）。
        #[cfg(windows)]
        if x < -10_000.0 || y < -10_000.0 || width <= 1.0 || height <= 1.0 {
            let ppp = ctx.pixels_per_point().max(0.5);
            let fallback = (
                self.live_origin.0 as f32 / ppp,
                self.live_origin.1 as f32 / ppp,
                self.live_image.width() as f32 / ppp,
                self.live_image.height() as f32 / ppp,
            );
            crate::debug_log!(
                "scroll: overlay geometry=({x},{y},{width},{height}) 不可用，回退到 {fallback:?}"
            );
            (x, y, width, height) = fallback;
        }
        crate::debug_log!(
            "scroll: show overlay wayland={} geometry=({x},{y},{width},{height})",
            crate::platform::is_wayland()
        );
        if crate::platform::is_wayland() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(Pos2::new(x, y)));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(width, height)));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    /// 进入滚动截图：仅 Windows 可用，点击后直接开始。
    fn begin_scroll_capture(&mut self, ctx: &egui::Context) {
        crate::debug_log!(
            "scroll: begin capture auto_supported={} auto_requested={}",
            crate::platform::auto_scroll_supported(),
            crate::config::env_flag("SCROLL_AUTO")
        );
        self.start_scroll_capture(ctx);
    }

    /// 隐藏覆盖层并把采样交给后台 worker。
    fn start_scroll_capture(&mut self, ctx: &egui::Context) {
        crate::debug_log!("scroll: start_scroll_capture enter");
        // 长图底图已经是拼接结果：不能在它上面再发起一次滚动拼接，
        // 否则新帧会和已拼内容重复。工具栏已隐藏入口，这里守住直接调用。
        if self.tall.is_some() {
            self.scroll = None;
            self.set_toast("长图底图不能再发起滚动截图，请先完成本次截图");
            return;
        }
        // 新的一次采样重新给描边建窗机会：上一次会话的失败次数不应累计。
        #[cfg(windows)]
        {
            self.scroll_outline_failures = 0;
            self.scroll_outline_last_failure = None;
        }
        // 预设/回放可能绕过工具栏：这里再断言一次形状门禁。
        if self.region.is_some() {
            self.scroll = None;
            self.set_toast(SCROLL_NEEDS_RECT);
            return;
        }
        let Some(selection) = self.sel else {
            self.scroll = None;
            self.set_toast("请先选择要滚动抓取的区域");
            return;
        };
        let (image_w, image_h) = self.screen.image.dimensions();
        let Some((x0, y0, width, height)) = selection.pixel_rect(image_w as f32, image_h as f32)
        else {
            self.scroll = None;
            self.set_toast("选区太小，无法滚动截图");
            return;
        };
        if width < SCROLL_MIN_WIDTH_PX || height < SCROLL_MIN_HEIGHT_PX {
            self.scroll = None;
            self.set_toast(SCROLL_MIN_SIZE_HINT);
            return;
        }
        let origin = (self.screen.x + x0 as i32, self.screen.y + y0 as i32);
        let center = (origin.0 + width as i32 / 2, origin.1 + height as i32 / 2);
        // HUD 定位需要选区在屏幕上的矩形（点）；此时覆盖层仍是全屏，scale 可信。
        let (overlay_x, overlay_y, _, _) = self.overlay_geometry;
        let selection = egui::Rect::from_min_size(
            egui::pos2(
                overlay_x + (origin.0 - self.screen.x) as f32 / self.scale,
                overlay_y + (origin.1 - self.screen.y) as f32 / self.scale,
            ),
            egui::vec2(width as f32 / self.scale, height as f32 / self.scale),
        );
        // 没有倒计时：这里直接判断本次是自动滚轮还是手动滚动。
        // 默认手动；自动必须显式打开（PIN_TOOL_SCROLL_AUTO=1）且平台/UIPI 允许。
        let auto_requested = crate::config::env_flag("SCROLL_AUTO");
        let auto_supported = crate::platform::auto_scroll_supported();
        // 只有确实要自动时才查目标令牌：默认手动路径不做任何额外平台查询。
        let elevation_blocked = auto_requested
            && auto_supported
            && crate::platform::input_blocked_by_elevation(self.foreground);
        let mode = scroll_mode(auto_supported, elevation_blocked, auto_requested);
        let manual = !mode.is_auto();
        // 只有用户显式想自动、却因提权被拦时才解释原因；默认手动不必提权限。
        let manual_hint = (auto_requested && elevation_blocked)
            .then_some("目标窗口以管理员身份运行，无法自动滚动；手动滚动照常可用");
        // 手动模式不构造滚轮，worker 由用户滚轮驱动、F3 结束。
        let wheel: Option<Box<dyn scroll_worker::WheelDriver>> = if manual {
            None
        } else {
            Some(Box::new(scroll_worker::PlatformWheel::new(
                center,
                self.foreground,
            )))
        };
        let auto = !manual;
        crate::debug_log!(
            "scroll: spawn worker region=({}, {}) {}x{} center=({}, {}) auto={} manual={} auto_requested={} auto_supported={} elevation_blocked={} manual_hint={:?}",
            origin.0,
            origin.1,
            width,
            height,
            center.0,
            center.1,
            auto,
            manual,
            auto_requested,
            auto_supported,
            elevation_blocked,
            manual_hint
        );
        let (tx, rx) = std::sync::mpsc::channel();
        let repaint_ctx = ctx.clone();
        let repaint: Arc<dyn Fn() + Send + Sync> = Arc::new(move || repaint_ctx.request_repaint());
        match ScrollWorker::spawn(
            Box::new(ScreenFrameSource),
            Region {
                x: origin.0,
                y: origin.1,
                width,
                height,
            },
            scroll::Config::default(),
            tx,
            repaint,
            wheel,
        ) {
            Ok(worker) => {
                crate::debug_log!("scroll: worker spawned, shrinking overlay");
                self.shrink_overlay(ctx);
                #[cfg(windows)]
                let wheel_watch = {
                    // 鼠标滚轮/Esc 走低级钩子（不按选区过滤）；触摸板事件可能收不到，
                    // 由像素回退兜底。
                    scroll_wheel::InputWatcher::install()
                };
                self.scroll = Some(ScrollState::Capturing {
                    worker,
                    events: rx,
                    origin,
                    focus_restored: false,
                    auto,
                    manual_hint,
                    last: (0, height),
                    hint_at: None,
                    gap: false,
                    stopped_by_back: false,
                    #[cfg(windows)]
                    wheel_watch,
                    selection,
                    outline: Region {
                        x: origin.0,
                        y: origin.1,
                        width,
                        height,
                    },
                });
                if crate::config::debug_enabled() {
                    eprintln!(
                        "scroll: start region=({}, {}) {}x{}",
                        origin.0, origin.1, width, height
                    );
                }
            }
            Err(err) => {
                self.scroll = None;
                self.show_overlay(ctx);
                self.set_toast(format!("无法启动滚动截图：{err:#}"));
            }
        }
    }

    /// 弹系统保存对话框前隐藏覆盖层。
    ///
    /// Wayland 直接 `Visible(false)`：`Fullscreen(false)` 会触发 GNOME 的失全屏
    /// 缩放动画，覆盖层整屏闪一下且要等动画结束；隐藏窗口仍能被
    /// `request_repaint_after` 定时唤醒（Ubuntu GNOME Wayland 实测）。
    /// Windows 不能隐藏（隐藏后 egui 不再稳定重绘），X11 沿用离屏 1×1 可见
    /// 保活窗，二者都走 `shrink_overlay`。
    fn hide_overlay_for_save_dialog(&mut self, ctx: &egui::Context) {
        if crate::platform::is_wayland() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            ctx.request_repaint();
        } else {
            self.shrink_overlay(ctx);
        }
    }

    /// 把覆盖层缩成 1×1 的可见窗口（Windows/X11 移到屏幕外）。
    ///
    /// 不能简单 `Visible(false)`：Windows 上隐藏窗口后 egui 不再稳定收到重绘，
    /// F1/F3、worker 事件和重新显示都无法被 UI 线程处理。
    /// 保留一个可见的 1px 窗口可以维持事件循环；Wayland 无法客户端定位，
    /// 会留下 1px 窗口，作为已知限制。
    fn shrink_overlay(&mut self, ctx: &egui::Context) {
        if crate::platform::is_wayland() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::splat(1.0)));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(Pos2::new(-2.0, -2.0)));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::splat(1.0)));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.request_repaint();
    }

    /// 滚动采样 HUD 的 viewport id；固定值，结束时按同一个 id 关闭。
    fn scroll_hud_id() -> egui::ViewportId {
        egui::ViewportId::from_hash_of("pin-tool-scroll-hud")
    }

    /// 采样期间的常驻小窗：显示帧数与当前高度，鼠标穿透且不抢焦点。
    ///
    /// 优先放在选区外的角落；选区占满屏幕时放右下角。窗口因为 `mouse_passthrough`
    /// 会带上 `WS_EX_LAYERED`，而抓屏使用不带 `CAPTUREBLT` 的 BitBlt，
    /// 分层窗口不会被拼进长图，所以覆盖选区也不会污染结果。
    fn show_scroll_hud(&mut self, ctx: &egui::Context) {
        let Some(ScrollState::Capturing {
            last,
            selection,
            auto,
            manual_hint,
            hint_at,
            gap,
            ..
        }) = self.scroll.as_ref()
        else {
            return;
        };
        let (frames, height) = *last;
        let auto = *auto;
        let manual_hint = *manual_hint;
        let gap = *gap;
        // 跳过一段时一直提示按 F3 结束；否则只显示最近几秒的失败提示。
        let hint = if gap {
            Some("已跳过一段，按 F3 结束")
        } else {
            hint_at.and_then(|(at, text)| (at.elapsed() < SCROLL_HINT_TTL).then_some(text))
        };
        let (ox, oy, ow, oh) = self.overlay_geometry;
        let screen = egui::Rect::from_min_size(egui::pos2(ox, oy), egui::vec2(ow, oh));
        let rect = Self::scroll_hud_rect(*selection, screen, !auto, hint.is_some());
        let hud_pos = rect.min;
        let creating = !self.hud_open;
        if creating {
            crate::debug_log!(
                "scroll: create HUD at ({}, {}) size {}x{} frames={} height={} auto={} manual_hint={:?} hint={:?}",
                hud_pos.x,
                hud_pos.y,
                rect.width(),
                rect.height(),
                frames,
                height,
                auto,
                manual_hint,
                hint
            );
        }
        let builder = egui::ViewportBuilder::default()
            .with_title("pin-tool-scroll-hud")
            .with_decorations(false)
            .with_resizable(false)
            .with_always_on_top()
            .with_taskbar(false)
            .with_active(false)
            .with_mouse_passthrough(true)
            .with_position(hud_pos)
            .with_inner_size(rect.size());
        ctx.show_viewport_deferred(Self::scroll_hud_id(), builder, move |ctx, _class| {
            // 三到五行信息：状态、操作说明、进度、提示（可选）、退出说明。窗口鼠标穿透。
            egui::CentralPanel::default()
                .frame(egui::Frame::default().fill(egui::Color32::from_rgb(26, 28, 34)))
                .show(ctx, |ui| {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.add_space(8.0);
                        if auto {
                            ui.spinner();
                            ui.label(egui::RichText::new("正在滚动截图").strong().size(14.0));
                        } else {
                            ui.label(
                                egui::RichText::new("手动滚动截图")
                                    .strong()
                                    .size(14.0)
                                    .color(egui::Color32::from_rgb(255, 196, 0)),
                            );
                        }
                    });
                    if !auto {
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            ui.label(egui::RichText::new("缓慢向下滚动（触摸板小步）").size(12.0));
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new(format!("{frames} 帧 · {height} px")).size(12.0),
                        );
                    });
                    if let Some(hint) = hint {
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            ui.label(
                                egui::RichText::new(hint)
                                    .color(egui::Color32::from_rgb(255, 120, 90))
                                    .size(11.0),
                            );
                        });
                    }
                    if let Some(hint) = manual_hint {
                        ui.horizontal(|ui| {
                            ui.add_space(10.0);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(hint)
                                        .color(egui::Color32::from_rgb(255, 196, 0))
                                        .size(11.0),
                                )
                                .wrap(),
                            );
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.add_space(10.0);
                        let footer = if auto {
                            "到底自动结束 · F1/F3 提前结束"
                        } else {
                            "F3 结束 / Esc 取消 / 上滚结束"
                        };
                        ui.label(egui::RichText::new(footer).weak().size(11.0));
                    });
                });
        });
        // deferred viewport 独立重绘：父窗口的 `request_repaint_after` 不会重绘子窗口
        // （egui 0.31 把 deferred 子视口的回调单独调度）。自动模式靠 `ui.spinner()`
        // 每帧自我请求重绘；手动模式没有动画，不在这里主动请求就会永远停在创建时的
        // 首帧（frames=0、初始高度），内部进度再涨也不刷新。
        ctx.request_repaint_of(Self::scroll_hud_id());
        self.hud_open = true;
        if creating {
            crate::debug_log!("scroll: HUD viewport requested");
        }
    }

    /// 采样期间保留选区描边，让用户知道当前滚到了哪块区域。
    ///
    /// Win32 色键透明比 egui 子 viewport 可靠：选区内部仍是真正的桌面内容，
    /// 只有四周 4px 的描边可交互区域之外的像素被设置为透明色。
    #[cfg(windows)]
    fn show_scroll_outline(&mut self, ctx: &egui::Context) {
        // 已有一次建窗在途：只做非阻塞轮询，绝不在 UI 线程等建窗结果。
        if let Some(outline) = self.scroll_outline.as_mut() {
            match outline.poll() {
                scroll_outline::OutlinePoll::Pending => {
                    // 建窗是异步的，主动安排下一帧来收结果；这里不 sleep。
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                }
                scroll_outline::OutlinePoll::Ready => {}
                scroll_outline::OutlinePoll::Failed(err) => {
                    self.scroll_outline = None;
                    self.note_scroll_outline_failure(ctx, err);
                }
            }
            return;
        }
        let Some(ScrollState::Capturing { outline, .. }) = self.scroll.as_ref() else {
            return;
        };
        let (x, y, width, height) = (outline.x, outline.y, outline.width, outline.height);
        // 重试策略：首次直接建，失败后退避一次再试，之后本次采样不再尝试。
        if !scroll_outline::retry_allowed(
            self.scroll_outline_failures,
            self.scroll_outline_last_failure.map(|at| at.elapsed()),
        ) {
            return;
        }
        match scroll_outline::ScrollOutline::show(x, y, width, height) {
            Ok(outline) => self.scroll_outline = Some(outline),
            Err(err) => self.note_scroll_outline_failure(ctx, format!("{err:#}")),
        }
    }

    /// 记录一次描边建窗失败，并在还有重试额度时安排退避后的重绘。
    ///
    /// 描边只是进度提示，失败不能中断已经开始的截图；但也不能每帧重建线程，
    /// 否则持续失败时界面会一直卡在建窗上。
    #[cfg(windows)]
    fn note_scroll_outline_failure(&mut self, ctx: &egui::Context, err: String) {
        self.scroll_outline_failures = self.scroll_outline_failures.saturating_add(1);
        self.scroll_outline_last_failure = Some(std::time::Instant::now());
        if crate::config::debug_enabled() {
            eprintln!(
                "scroll: 创建选区描边失败（第 {} 次）: {err}",
                self.scroll_outline_failures
            );
        }
        // 采样循环本身每 100ms 重绘一次，但空闲/卡顿时不保证；显式安排退避后的
        // 一帧，确保唯一一次重试真的会发生。
        if self.scroll_outline_failures < scroll_outline::MAX_ATTEMPTS {
            ctx.request_repaint_after(scroll_outline::RETRY_BACKOFF);
        }
    }

    /// 四角里挑一个不与选区（外扩 8pt）相交的位置；都被占满时用右下角。
    ///
    /// 手动模式多两行说明（操作方式、可选的失败提示），窗口更高；自动模式保持紧凑。
    fn scroll_hud_rect(
        selection: egui::Rect,
        screen: egui::Rect,
        manual: bool,
        hint: bool,
    ) -> egui::Rect {
        let height = if manual {
            130.0 + if hint { 18.0 } else { 0.0 }
        } else {
            78.0
        };
        let size = egui::vec2(196.0, height);
        let margin = 12.0;
        // 顺序：左上、右上、左下、右下。一般页面顶部或底部总有空位。
        let corners = [
            egui::pos2(screen.left() + margin, screen.top() + margin),
            egui::pos2(screen.right() - size.x - margin, screen.top() + margin),
            egui::pos2(screen.left() + margin, screen.bottom() - size.y - margin),
            egui::pos2(
                screen.right() - size.x - margin,
                screen.bottom() - size.y - margin,
            ),
        ];
        // 外扩 8pt 是给 HUD 留一点视觉呼吸空间，避免紧贴选区边缘。
        let padded = selection.expand(8.0);
        corners
            .iter()
            .map(|origin| egui::Rect::from_min_size(*origin, size))
            .find(|rect| !rect.intersects(padded))
            .unwrap_or_else(|| egui::Rect::from_min_size(corners[3], size))
    }

    /// 关闭采样 HUD；只有确实创建过才发 Close，避免给不存在的 viewport 发命令。
    fn close_scroll_hud(&mut self, ctx: &egui::Context) {
        if self.hud_open {
            crate::debug_log!("scroll: close HUD");
            ctx.send_viewport_cmd_to(Self::scroll_hud_id(), egui::ViewportCommand::Close);
            self.hud_open = false;
        }
        #[cfg(windows)]
        drop(self.scroll_outline.take());
    }

    /// 取消采样并恢复原冻结画面/选区。
    fn cancel_scroll(&mut self, ctx: &egui::Context, message: Option<String>) {
        crate::debug_log!("scroll: cancel message={message:?}");
        if crate::config::debug_enabled() {
            eprintln!("scroll: cancel {message:?}");
        }
        self.close_scroll_hud(ctx);
        #[cfg(windows)]
        if let Some(ScrollState::Capturing {
            wheel_watch: Some(watch),
            ..
        }) = self.scroll.as_ref()
        {
            crate::debug_log!("scroll: cancel input {}", watch.debug_summary());
        }
        self.scroll = None;
        self.show_overlay(ctx);
        self.set_toast(message.unwrap_or_else(|| "滚动截图已取消".into()));
    }

    /// 采样正常结束：追加不足 8px 视为没有滚动，否则进入长图预览。
    fn finish_scroll(&mut self, ctx: &egui::Context, stitched: scroll::Stitched) {
        let (origin, auto, stopped_by_back) = match self.scroll.as_ref() {
            Some(ScrollState::Capturing {
                origin,
                auto,
                stopped_by_back,
                ..
            }) => (*origin, *auto, *stopped_by_back),
            _ => ((0, 0), false, false),
        };
        // 向上滚是 UI 层观察到的独立手势：worker 仍按「用户停止」收尾，
        // 这里把原因改写为 ScrolledBack，预览/toast 才能说清是怎么结束的。
        let stop = scroll_finish_reason(stitched.stop, stopped_by_back);
        crate::debug_log!(
            "scroll: finish frames={} appended={} stop={:?} back={}",
            stitched.frames,
            stitched.appended_rows,
            stop,
            stopped_by_back
        );
        if crate::config::debug_enabled() {
            eprintln!(
                "scroll: finish frames={} appended={} stop={:?} back={}",
                stitched.frames, stitched.appended_rows, stop, stopped_by_back
            );
        }
        self.close_scroll_hud(ctx);
        #[cfg(windows)]
        if let Some(ScrollState::Capturing {
            wheel_watch: Some(watch),
            ..
        }) = self.scroll.as_ref()
        {
            crate::debug_log!("scroll: finish input {}", watch.debug_summary());
        }
        self.scroll = None;
        // 结束滚动与贴图共用 F3：从这里开始短时间内的 F3 一律丢弃，
        // 避免同一次按键（含长按重复）直接跳过预览。
        self.scroll_pin_guard = Some(std::time::Instant::now());
        if stitched.appended_rows < 8 {
            self.show_overlay(ctx);
            let message = if auto && stop == scroll::StopReason::NoProgress {
                // 滚轮注入了但画面没变：选区可能落在固定背景/图片上，也可能是
                // UIPI（管理员窗口）、Raw Input 应用。先让用户去检查选区，再提权限。
                "选区里没有检测到滚动：请确认圈住的是会随页面滚动的内容（整块纯色、固定背景、图片、表头都不会变化）；选区太矮时一次滚动会跨过整个选区、帧之间没有重叠，也会拼不出来；管理员窗口需以管理员身份重启 pin-tool".to_string()
            } else {
                format!("未检测到有效滚动（{}）", stop.label())
            };
            self.set_toast(message);
            return;
        }
        let frames = stitched.frames;
        let (width, height) = stitched.image.dimensions();
        if let Some(dir) = crate::config::env_value("SCROLL_DUMP") {
            let dir = std::path::PathBuf::from(dir.trim());
            if !dir.as_os_str().is_empty() {
                // PNG 编码可能耗时数百毫秒；让后台线程持有共享像素，避免阻塞 UI，
                // 也避免为调试转储再复制一份长图缓冲。
                if let Err(err) = scroll_dump::spawn_stitched_dump(stitched.image.clone(), dir) {
                    eprintln!("scroll: 无法启动长图转储线程: {err}");
                }
            }
        }
        self.show_overlay(ctx);
        self.enter_tall(stitched.image, origin, frames, stop);
        if crate::config::debug_enabled() {
            let selection = self
                .sel
                .map(|selection| (selection.x0, selection.y0, selection.x1, selection.y1));
            eprintln!(
                "scroll: review image={width}x{height} selection={selection:?} tall={}",
                self.tall.is_some()
            );
        }
        self.set_toast(format!(
            "已拼接 {frames} 帧 · {height}px · {}（再按 F3 贴图）",
            stop.label()
        ));
    }

    fn to_px(&self, p: Pos2) -> (f32, f32) {
        (p.x * self.scale, p.y * self.scale)
    }

    fn to_pt(&self, p: (f32, f32)) -> Pos2 {
        Pos2::new(p.0 / self.scale, p.1 / self.scale)
    }

    /// 把分块图像的一段像素区域画到屏幕坐标矩形里。
    fn sel_rect_pt(&self) -> Option<Rect> {
        self.sel.map(|selection| self.selection_rect_pt(selection))
    }

    /// 截图像素矩形 → egui 点矩形。
    fn selection_rect_pt(&self, selection: Selection) -> Rect {
        Rect::from_min_max(
            self.to_pt((selection.x0, selection.y0)),
            self.to_pt((selection.x1, selection.y1)),
        )
    }

    fn image_size(&self) -> (f32, f32) {
        (
            self.screen.image.width() as f32,
            self.screen.image.height() as f32,
        )
    }

    /// 边缘命中的视觉宽度（6pt 换算成截图像素）。
    fn edge_tolerance(&self) -> f32 {
        6.0 * self.scale
    }

    /// 按下左键时决定这次拖拽是新建、移动还是缩放选区。
    fn begin_selection_drag(&mut self, space: bool) {
        let point = self.cursor_px;
        let current = self.sel;
        let drag = if space {
            current.map(|start| SelectionDrag::Move { grab: point, start })
        } else {
            None
        }
        .or_else(|| {
            current.and_then(|start| {
                start
                    .edge_hit(point, self.edge_tolerance())
                    .map(|edges| SelectionDrag::Resize { edges, start })
            })
        })
        .unwrap_or_else(|| {
            // 空白处按下 = 重新拉选区（会清掉旧的选区与标注之外的状态）。
            self.sel = Some(Selection::from_drag(point, point));
            SelectionDrag::New { anchor: point }
        });

        self.sel_drag = Some(drag);
    }

    fn update_selection_drag(&mut self, constrain_axis: bool) {
        let (width, height) = self.image_size();
        let point = self.cursor_px;
        match self.sel_drag {
            Some(SelectionDrag::New { anchor }) => {
                self.sel = Some(Selection::from_drag(anchor, point));
            }
            Some(SelectionDrag::Move { grab, start }) => {
                let mut dx = point.0 - grab.0;
                let mut dy = point.1 - grab.1;
                // Shift+拖动移动选区：锁定到位移较大的那条轴。
                if constrain_axis {
                    if dx.abs() >= dy.abs() {
                        dy = 0.0;
                    } else {
                        dx = 0.0;
                    }
                }
                self.sel = Some(start.moved_by(dx, dy, width, height));
            }
            Some(SelectionDrag::Resize { edges, start }) => {
                self.sel = Some(start.resized_to(edges, point, width, height));
            }
            None => {}
        }
    }

    /// 松开左键：只有“新拉选区”在有效尺寸时进入标注阶段。
    fn end_selection_drag(&mut self, phase: Phase) {
        let drag = self.sel_drag.take();
        if phase != Phase::Select {
            return;
        }
        match drag {
            Some(SelectionDrag::New { .. }) => match self.sel {
                Some(selection) if !selection.is_too_small() => {
                    self.phase = Phase::Annotate;
                    self.toast = None;
                }
                Some(_) => self.sel = None,
                None => {}
            },
            // 调整/移动选区后停留在选区阶段，方便继续微调或按 Enter。
            Some(SelectionDrag::Move { .. }) | Some(SelectionDrag::Resize { .. }) => {}
            None => {}
        }
    }

    /// 方向键：1px 移动；Ctrl 外扩；Shift 内收。
    fn handle_selection_keys(&mut self, ctx: &egui::Context) -> bool {
        // 不规则形状不能靠改 bbox 来缩放：那会让 `sel` 与形状失去同步，
        // 因此多块/带洞时直接不响应方向键（想改就重选或继续加减区域）。
        if self.sel.is_none() || self.sel_drag.is_some() || self.region.is_some() {
            return false;
        }
        let (dx, dy) = arrow_delta(ctx);
        let (grow, shrink) = ctx.input(|i| (i.modifiers.command, i.modifiers.shift));
        if dx == 0.0 && dy == 0.0 {
            return false;
        }
        let (width, height) = self.image_size();
        self.sel = self
            .sel
            .map(|selection| selection.adjusted_by(dx, dy, grow, shrink, width, height));
        true
    }

    /// 当前生效的形状：`region` 存在时用它，否则由 `sel` 矩形构造。
    fn current_shape(&self, sel: Selection) -> Option<RegionShape> {
        if let Some(region) = &self.region {
            return Some(region.clone());
        }
        let (width, height) = self.image_size();
        RegionShape::from_selection(sel, width as i32, height as i32)
    }

    /// 绘制用的形状：操作中优先显示预览，否则是已提交的 `region`。
    ///
    /// 返回借用而不是克隆：`RegionShape` 的 `parts/holes/loops` 是三组 `Vec`，
    /// 每帧深拷贝一次在碎片多/带洞时会产生可观的分配与拷贝；形状在绘制期间
    /// 本来就不会变化（变更都走 `region_edit`/`store_shape` 重建），因此这里
    /// 只借用当前生效的那一份即可。调用方不得在持有返回值时再改 `self`。
    fn paint_region(&self) -> Option<&RegionShape> {
        match &self.region_edit {
            Some(edit) => Some(edit.preview.as_ref().unwrap_or(&edit.before)),
            None => self.region.as_ref(),
        }
    }

    /// 把拖拽矩形换成整数像素矩形（越界/太小返回 `None`）。
    fn marquee_rect(&self, marquee: Selection) -> Option<RectI> {
        let (width, height) = self.image_size();
        let (x, y, w, h) = marquee.pixel_rect(width, height)?;
        Some(RectI::new(x as i32, y as i32, w as i32, h as i32))
    }

    /// 进入一次性的「＋/－ 区域」拖拽。
    ///
    /// 调用方负责只在「标注阶段 + 已有选区 + 指针空闲」时触发（工具栏按钮的可用
    /// 状态由 `idle` 决定）；这里再守住长图模式与重入，避免键盘/调试入口绕过来。
    fn begin_region_edit(&mut self, op: RegionOp) {
        if self.region_edit.is_some() || self.tall.is_some() || self.phase != Phase::Annotate {
            return;
        }
        let Some(sel) = self.sel else {
            self.set_toast("请先圈选一个区域");
            return;
        };
        let Some(before) = self.current_shape(sel) else {
            return;
        };
        // 手势期间不能留下半截笔画：松手时那段草稿会被当成一次标注提交。
        self.draft = None;
        self.shape_drag = None;
        self.region_edit = Some(RegionEdit {
            op,
            before,
            before_sel: sel,
            anchor: None,
            marquee: None,
            preview: None,
            preview_key: None,
        });
        self.set_toast(op.hint());
        crate::debug_log!(
            "region: begin op={:?} bounds=({},{} {}x{})",
            op,
            sel.x0,
            sel.y0,
            sel.x1 - sel.x0,
            sel.y1 - sel.y0
        );
    }

    /// 拖拽中：更新 marquee 与预览，松开时提交。
    fn update_region_edit(&mut self, pressed: bool, down: bool, released: bool) {
        let point = self.cursor_px;
        let (width, height) = self.image_size();
        let marquee_rect = {
            let Some(edit) = self.region_edit.as_mut() else {
                return;
            };
            if pressed {
                edit.anchor = Some(point);
                edit.preview = None;
                edit.preview_key = None;
            }
            let Some(anchor) = edit.anchor else {
                return;
            };
            if down || released {
                // 复用选区拖拽的构造/夹取：矩形永远落在画面内、且至少 1px。
                edit.marquee = Selection::from_drag(anchor, point).clamped(width, height);
            }
            if released {
                edit.anchor = None;
            }
            edit.marquee
                .and_then(|marquee| marquee.pixel_rect(width, height))
        };

        let Some((x, y, w, h)) = marquee_rect else {
            if released {
                // 太小或落在画面外：丢弃这次拖拽，操作继续等下一次有效拖拽。
                if let Some(edit) = self.region_edit.as_mut() {
                    edit.marquee = None;
                    edit.preview = None;
                    edit.preview_key = None;
                }
                self.set_toast("拖出的区域太小，请重新拖拽");
            }
            return;
        };

        let rect = RectI::new(x as i32, y as i32, w as i32, h as i32);
        // 预览只在 marquee 的整数矩形变化时重算：拖拽每帧都变，但像素矩形
        // 不每帧都变，布尔运算没必要跟着空转。
        if let Some(edit) = self.region_edit.as_mut() {
            if edit.preview_key != Some(rect) {
                edit.preview = edit.op.apply(&edit.before, rect);
                edit.preview_key = Some(rect);
            }
        }
        if released {
            self.commit_region_marquee();
        }
    }

    /// 松开左键：把拖出的矩形并入/减去，并结束本次操作。
    fn commit_region_marquee(&mut self) {
        let Some(rect) = self
            .region_edit
            .as_ref()
            .and_then(|edit| edit.marquee)
            .and_then(|marquee| self.marquee_rect(marquee))
        else {
            return;
        };
        let Some(edit) = self.region_edit.take() else {
            return;
        };
        // 提交时按 before + rect 重新算一次，而不是复用 `edit.preview`：预览里的
        // `None` 既可能是「超过块数上限」也可能是「还没算过」，只有重算才能把
        // 「拒绝并恢复原形状」和正常提交区分开。
        match edit.op.apply(&edit.before, rect) {
            None => {
                // 碎片超过上限：拒绝本次操作，回到操作前的形状。
                self.restore_shape(edit.before, edit.before_sel);
                self.set_toast("区域过于碎片化，已取消本次操作");
            }
            Some(shape) if shape.is_empty() => {
                // 减空会让截图整个消失：拒绝，保留原形状，继续等有效拖拽。
                self.region_edit = Some(RegionEdit {
                    marquee: None,
                    preview: None,
                    preview_key: None,
                    ..edit
                });
                self.set_toast("不能减去全部选区");
            }
            Some(shape) => {
                if shape == edit.before {
                    // 拖到选区外/被完全覆盖：结果没变。恢复精确选区，避免把纯矩形
                    // 选区的小数边取整（看起来像“选区自己跳了一下”）。
                    self.restore_shape(edit.before, edit.before_sel);
                    self.set_toast("区域没有变化");
                    return;
                }
                let has_hole = !shape.holes().is_empty();
                // 记录变更前的状态：`region`/`sel` 在 apply 之前仍是旧值。
                let before = RegionSnapshot {
                    shape: self.region.clone(),
                    sel: edit.before_sel,
                };
                self.apply_region_shape(shape);
                self.history.record(Step::Region {
                    before,
                    after: self.capture_region(),
                });
                if has_hole {
                    self.set_toast("已应用不规则选区（带洞）· 可继续加减或「重选」");
                } else {
                    self.set_toast("已应用多块选区 · 可继续加减或「重选」");
                }
            }
        }
    }

    /// Enter：提交当前预览（没拖出结果时只是退出操作），不触发“完成截图”。
    fn finish_region_edit(&mut self) {
        let Some(edit) = self.region_edit.take() else {
            return;
        };
        match edit.preview {
            Some(shape) if !shape.is_empty() => {
                if shape == edit.before {
                    // 没拖出任何变化：恢复精确选区，不产生历史步。
                    self.restore_shape(edit.before, edit.before_sel);
                    self.set_toast("已退出区域操作");
                    return;
                }
                let before = RegionSnapshot {
                    shape: self.region.clone(),
                    sel: edit.before_sel,
                };
                self.apply_region_shape(shape);
                self.history.record(Step::Region {
                    before,
                    after: self.capture_region(),
                });
                self.set_toast("已提交区域");
            }
            _ => {
                self.restore_shape(edit.before, edit.before_sel);
                self.set_toast("已退出区域操作");
            }
        }
    }

    /// Esc / 右键：恢复到进入操作前的形状，不退出截图。
    fn cancel_region_edit(&mut self) {
        let Some(edit) = self.region_edit.take() else {
            return;
        };
        self.restore_shape(edit.before, edit.before_sel);
        self.set_toast("已取消区域操作");
    }

    /// 提交一个形状：`sel` 取它的 bbox，单一矩形时不保留形状（回到普通选区语义）。
    fn apply_region_shape(&mut self, shape: RegionShape) {
        debug_assert!(!shape.is_empty(), "空形状不能提交");
        let single = shape.is_single_rect();
        let bounds = shape.bounds();
        let sel = shape.to_selection();
        self.store_shape(shape, sel);
        crate::debug_log!(
            "region: apply single={} bounds=({},{} {}x{})",
            single,
            bounds.x,
            bounds.y,
            bounds.w,
            bounds.h
        );
    }

    /// 撤销/取消时恢复形状与原始选区（纯矩形选区可能带小数边，要一模一样）。
    fn restore_shape(&mut self, shape: RegionShape, sel: Selection) {
        self.store_shape(shape, sel);
    }

    /// 当前区域状态的快照：把一次「＋/－ 区域」记入统一历史时用。
    fn capture_region(&self) -> RegionSnapshot {
        RegionSnapshot {
            shape: self.region.clone(),
            sel: self.sel.expect("区域变更发生时必须有选区"),
        }
    }

    /// 恢复一次区域快照（撤销 / 重做）。
    ///
    /// 选区用快照里的精确值，而不是按形状包围盒反推：普通矩形选区可能带小数边。
    /// 单块 / 空形状按 [`Self::store_shape`] 的规则归一化为普通矩形选区。
    fn restore_region(&mut self, snapshot: &RegionSnapshot) {
        let shape = snapshot
            .shape
            .clone()
            .filter(|shape| !shape.is_empty() && !shape.is_single_rect());
        self.sel = Some(snapshot.sel);
        self.region = shape;
        self.region_edit = None;
        self.check_region_invariant();
        crate::debug_log!("region: restore has_shape={}", self.region.is_some());
    }

    /// 写入「选区 + 形状」的唯一入口。
    ///
    /// 单一矩形（以及空形状）不保留 `region`：它们等价于普通选区，保留形状反而会
    /// 关掉边缘缩放/移动/方向键。所有提交路径（拖拽、Esc 恢复、回放）都走这里，
    /// 保证不变量只有一处实现。
    fn store_shape(&mut self, shape: RegionShape, sel: Selection) {
        let keep = !shape.is_single_rect() && !shape.is_empty();
        self.sel = Some(sel);
        self.region = keep.then_some(shape);
        self.region_edit = None;
        self.check_region_invariant();
    }

    /// 不变量：`region` 存在时 `sel` 必须等于它的 bbox，且形状非空。
    ///
    /// 旧代码到处直接读 `sel`（压暗、标注裁剪、滚动入口、历史 bbox），只要
    /// 有一处提交忘了同步，导出就会与预览不一致；debug 断言 + 单测守住它。
    fn check_region_invariant(&self) {
        #[cfg(debug_assertions)]
        if let Some(region) = &self.region {
            debug_assert!(!region.is_empty(), "空形状不应保存为 region");
            let bounds = region.bounds();
            let sel = self.sel.expect("形状存在时必须有选区");
            debug_assert_eq!(
                (sel.x0, sel.y0, sel.x1, sel.y1),
                (
                    bounds.x as f32,
                    bounds.y as f32,
                    (bounds.x + bounds.w) as f32,
                    (bounds.y + bounds.h) as f32
                ),
                "sel 必须等于 region 的 bbox"
            );
        }
    }

    /// 开始当前工具的操作（文字编辑 / 橡皮 / 新建标注）。
    fn start_tool_at(&mut self) {
        match self.tool {
            Tool::Text => {
                self.text_edit = Some(TextEditState {
                    pos: self.cursor_px,
                    buffer: String::new(),
                    focus_requested: false,
                    had_focus: false,
                });
            }
            Tool::Eraser => {
                let edit = self.annotations.erase_at(self.cursor_px);
                self.record_annotation(edit);
            }
            _ => {
                self.draft = Some(Shape::new(
                    self.tool,
                    self.cursor_px,
                    self.color,
                    self.width,
                ));
            }
        }
    }

    /// 方向键微调选中的标注（1px）；没有选中时返回 false，交给选区处理。
    fn nudge_selected_annotation(&mut self, ctx: &egui::Context) -> bool {
        let Some(index) = self.annotations.selected() else {
            return false;
        };
        let (dx, dy) = arrow_delta(ctx);
        if dx == 0.0 && dy == 0.0 {
            return false;
        }
        let Some(before) = self.annotations.shapes().get(index).cloned() else {
            return false;
        };
        self.annotations.replace(index, before.translated(dx, dy));
        let edit = self.annotations.record_move(index, before);
        self.record_annotation(edit);
        true
    }

    /// 导出当前选区；返回 `false` 表示选区无效、什么都没产出。
    ///
    /// 调用方必须尊重返回值：早期无论成功与否都直接关窗，用户在极端选区下
    /// 按下 Ctrl+C 只会看到窗口消失，没有任何反馈。
    fn finish(&mut self, action: Action, explicit: bool) -> bool {
        let Some(selection) = self.sel else {
            return false;
        };
        let base_image = self
            .history_pos
            .and_then(|index| self.history_areas.get(index))
            .map(|entry| entry.relative.clone());
        let built = export::build(
            &self.screen,
            selection,
            self.region.as_ref(),
            &self.annotations,
            action,
            explicit,
            base_image,
        );
        match built {
            Some(outcome) => {
                let mut outcome = outcome;
                outcome.scroll = self.tall.is_some();
                outcome.screen_height_px = self.overlay_screen_height_px;
                *self.outcome.lock().unwrap() = Some(outcome);
                true
            }
            None => {
                self.set_toast("选区太小或无效，无法导出");
                false
            }
        }
    }

    /// 把工具栏返回的动作应用到状态上。
    ///
    /// 长图与普通选区两条绘制路径都要用；重复写两遍时，很容易出现
    /// 「某条路径漏了颜色/撤销」这类不一致。
    fn apply_toolbar_actions(
        &mut self,
        actions: &toolbar::Actions,
        undo: &mut bool,
        redo: &mut bool,
        finish: &mut Option<(Action, bool)>,
    ) {
        if let Some(tool) = actions.tool {
            self.tool = tool;
        }
        if let Some(color) = actions.color {
            self.color = color;
        }
        if let Some(width) = actions.width {
            self.width = width;
        }
        *undo |= actions.undo;
        *redo |= actions.redo;
        if actions.finish.is_some() {
            *finish = actions.finish;
        }
        // 「加减区域」进入一次性手势：放在最后，避免与同帧其它动作互相清状态。
        if let Some(op) = actions.region {
            self.begin_region_edit(op);
        }
        // 「重选」是唯一会改变「圈选/标注」阶段的按钮：放到最后处理，
        // 避免与同帧的其他动作互相清状态。长图路径不会传 true（不显示该按钮）。
        if actions.reselect {
            self.reselect();
        }
    }

    /// 记录本帧实测的工具栏尺寸；变化超过半像素就请求重画一帧。
    ///
    /// 工具栏是内容自适应布局，`Area::fixed_pos` 定位需要先知道尺寸：首帧用兜底值，
    /// 实测后下一帧才落到正确位置。尺寸只在模式切换（普通/长图）或缩放变化时跳变，
    /// 因此在同一帧内重新定位会来不及，只能靠多画一帧。
    fn note_toolbar_size(&mut self, ctx: &egui::Context, previous: Vec2, measured: Vec2) {
        if measured.x <= 0.0 || measured.y <= 0.0 {
            return;
        }
        self.toolbar_size = measured;
        if (measured - previous).length() > 0.5 {
            // 只在尺寸变化时记一行：定位偏差的排查几乎都从这两个数开始。
            crate::debug_log!("snip: toolbar size {:?} -> {:?}", previous, measured);
            ctx.request_repaint();
        }
    }

    /// 放弃当前选区与标注，在同一张底图上回到圈选阶段。
    ///
    /// 底图、缩放与回放位置都不动：重选只用于「整块推倒重来」，
    /// 不触发 `replace_base` 的解码/瓦片重建；确认时仍按 `history_pos`
    /// 决定是否复用当前底图。
    ///
    /// 状态清理口径与 `replace_base` 一致，并同步清掉形状（不变量：
    /// 选区为空时形状不能残留）。
    fn reselect(&mut self) {
        // 长图选区固定为整页，重选会把它变成普通选区并丢掉滚轮浏览；
        // 工具栏已隐藏按钮，这里守住直接调用（键盘/调试入口/未来扩展）。
        if self.tall.is_some() {
            self.set_toast("长图模式不支持重选");
            return;
        }
        self.sel = None;
        self.region = None;
        self.region_edit = None;
        self.sel_drag = None;
        self.annotations.clear();
        self.history.clear();
        self.draft = None;
        self.shape_drag = None;
        self.text_edit = None;
        self.phase = Phase::Select;
        self.set_toast(self.select_toast());
        crate::debug_log!("snip: reselect on current base");
    }

    /// 当前是否还需要马赛克预览：工具选中、正在画、或已有马赛克标注。
    ///
    /// 长图与普通选区两条路径共用同一判断，避免「普通模式释放了纹理、
    /// 长图模式还留着」这种不对称。
    fn needs_mosaic(&self) -> bool {
        self.tool == Tool::Mosaic
            || self
                .draft
                .as_ref()
                .map(|shape| shape.tool == Tool::Mosaic)
                .unwrap_or(false)
            || self.annotations.has_mosaic()
    }

    fn set_toast(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), std::time::Instant::now()));
    }

    /// 取一条历史底图，优先命中 `replay_cache`，未命中才解码 PNG。
    ///
    /// 0.6.0 起长图也参与回放，整张长图解码可达秒级；两条记录来回切换
    /// （A→B→A）是高频操作，命不中缓存就会在 UI 线程反复冻结。命中后把该条
    /// 挪到最近槽位，保证「一直往前翻」时缓存里留的总是最近两条。
    fn replay_image(
        &mut self,
        idx: usize,
        base: &std::path::Path,
    ) -> anyhow::Result<Arc<RgbaImage>> {
        if let Some(slot) = self.replay_cache.iter().position(|(key, _)| *key == idx) {
            if let Some(image) = self.replay_cache[slot].1.clone() {
                // 命中：该槽换到 0 号位（最近使用），原 0 号退到 1 号。
                if slot == 1 {
                    self.replay_cache.swap(0, 1);
                }
                return Ok(image);
            }
        }
        let decoded = Arc::new(image::open(base)?.to_rgba8());
        // 新解码顶掉最久未用的槽位：0 号是上次刚用过的，1 号更旧。
        self.replay_cache.swap(0, 1);
        self.replay_cache[0] = (idx, Some(decoded.clone()));
        Ok(decoded)
    }

    /// 加载一张历史底图：普通画面恢复到当时的圈选，长图恢复整图标注；
    /// 当前标注会被清空。
    fn navigate_history(&mut self, delta: i32, ctx: &egui::Context) {
        if self.history_areas.is_empty() {
            self.set_toast("还没有历史底图：先完成一次成功截图（复制/保存/贴图）");
            return;
        }
        match crate::history::step(
            self.history_pos,
            self.history_areas.len(),
            delta,
            self.history_loop,
        ) {
            // `.` 从最新历史继续向新：回到本次 F1 抓到的画面。
            crate::history::Step::Live => {
                if self.history_pos.is_none() {
                    // 已经在当前画面：按 `.` 不应清空用户刚做的选区/标注。
                    self.set_toast("已经是当前画面 · 拖拽选择区域");
                    return;
                }
                let had_annotations = !self.annotations.is_empty();
                // 当前画面本身可能是滚动长图：此时必须恢复长图视口，
                // 不能把它当成一张超高的普通底图绘制。
                if let Some(live) = self.live_tall {
                    self.enter_tall(
                        self.live_image.clone(),
                        self.live_origin,
                        live.frames,
                        live.stop,
                    );
                } else {
                    self.replace_base(self.live_image.clone(), self.live_origin, ctx);
                }
                self.history_pos = None;
                if crate::config::debug_enabled() {
                    eprintln!("history: back to live capture tall={}", self.tall.is_some());
                }
                self.set_toast(format!(
                    "当前画面 · {}{}",
                    if self.tall.is_some() {
                        "长图可标注，滚轮浏览"
                    } else {
                        "拖拽选择区域"
                    },
                    if had_annotations {
                        " · 标注已清空"
                    } else {
                        ""
                    }
                ));
            }
            crate::history::Step::History(idx) => {
                if self.history_pos == Some(idx) {
                    // 夹在边界时重复按键不重新解码/清空标注。
                    return;
                }
                let entry = self.history_areas[idx].clone();
                match self.replay_image(idx, &entry.base) {
                    Ok(image) => {
                        let (w, h) = image.dimensions();
                        let had_annotations = !self.annotations.is_empty();
                        let replayed_tall = entry.area.tall;
                        if replayed_tall {
                            // 长图记录：整图选区 + 视口浏览，直接进入标注。
                            // `live_image`/`live_tall` 保持不变，按 `.` 可回到当前画面。
                            self.enter_tall_history(image, entry.origin, idx);
                            if crate::config::debug_enabled() {
                                eprintln!(
                                    "history: replay tall {}/{} ({}x{})",
                                    idx + 1,
                                    self.history_areas.len(),
                                    w,
                                    h
                                );
                            }
                            self.set_toast(format!(
                                "历史长图 {}/{} · {}×{} · 可标注，滚轮浏览{}",
                                idx + 1,
                                self.history_areas.len(),
                                w,
                                h,
                                if had_annotations {
                                    " · 标注已清空"
                                } else {
                                    ""
                                }
                            ));
                        } else {
                            self.replace_base(image, entry.origin, ctx);
                            self.history_pos = Some(idx);
                            // 当时圈选的位置随记录一起保存；换底图后按新画布夹取一次，
                            // 画布一致时 `to_preset` 是恒等映射，病态记录则退回拖拽阶段。
                            // 形状同样要随记录恢复，否则回放会丢掉洞/多块。
                            let recorded_region = entry.area.to_region(w, h);
                            let restored = self.apply_recorded_area(
                                entry.area.to_preset(w, h),
                                recorded_region.as_deref(),
                            );
                            if crate::config::debug_enabled() {
                                eprintln!(
                                    "history: replay base {}/{} ({}x{}) restored={} area=({},{} {}x{})",
                                    idx + 1,
                                    self.history_areas.len(),
                                    w,
                                    h,
                                    restored,
                                    entry.area.x,
                                    entry.area.y,
                                    entry.area.w,
                                    entry.area.h
                                );
                            }
                            let hint = if restored {
                                "已恢复当时圈选，可直接标注或拖拽调整"
                            } else {
                                "拖拽选择区域"
                            };
                            self.set_toast(format!(
                                "历史底图 {}/{} · {}×{} · {}{}",
                                idx + 1,
                                self.history_areas.len(),
                                w,
                                h,
                                hint,
                                if had_annotations {
                                    " · 标注已清空"
                                } else {
                                    ""
                                }
                            ));
                        }
                    }
                    Err(err) => {
                        // 底图没有替换成功时不能前移 history_pos：否则后续 `,`/`.`
                        // 会从错误的记录继续，确认截图还可能把旧底图写进历史（M11）。
                        self.set_toast(format!("历史底图读取失败：{err}"));
                    }
                }
            }
        }
    }

    /// 用历史底图替换当前冻结画面，并清空当前选区/标注。
    ///
    /// 历史底图可能是不同分辨率或不同时刻的屏幕，因此必须重新计算图像像素→egui 点
    /// 的比例；否则光标坐标、放大镜和导出裁剪都会错位。
    fn replace_base(&mut self, image: Arc<RgbaImage>, origin: (i32, i32), ctx: &egui::Context) {
        let rect = ctx.screen_rect();
        if rect.width() > 1.0 {
            self.scale = (image.width() as f32 / rect.width()).max(0.25);
            self.screen.scale = self.scale;
        }
        // 历史底图可能是另一块屏幕/另一次布局，原点必须跟着底图走，
        // 否则回放后贴图会落在当前屏幕的旧坐标上。
        self.screen.x = origin.0;
        self.screen.y = origin.1;
        self.screen.image = image;
        // 离开长图回放时切回普通冻结画面：不清掉视口会让下一次 `draw_tall`
        // 拿旧的长图尺寸去裁剪新底图。
        self.tall = None;
        self.bg_tiles.clear();
        self.mosaic_tiles.clear();
        self.mosaic_region_key = None;
        self.mosaic_anchor = None;
        self.tiles_ready = false;
        self.sel = None;
        self.region = None;
        self.region_edit = None;
        self.sel_drag = None;
        self.annotations.clear();
        self.history.clear();
        self.draft = None;
        self.text_edit = None;
        self.phase = Phase::Select;
        self.cursor_px = (0.0, 0.0);
        ctx.request_repaint();
    }
}

/// 一帧内收集的输入快照。
///
/// 拆分 `update()` 时集中读取 egui 输入：同一帧在多个分支里反复读 `ctx.input`
/// 既分散，也可能在不同分支读到不一致的值。
struct FrameInput {
    hover: Option<Pos2>,
    pressed: bool,
    released: bool,
    alt: bool,
    shift: bool,
    over_area: bool,
}

impl FrameInput {
    fn collect(ctx: &egui::Context) -> Self {
        let (hover, pressed, released, alt, shift) = ctx.input(|i| {
            (
                i.pointer.hover_pos(),
                i.pointer.primary_pressed(),
                i.pointer.primary_released(),
                i.modifiers.alt,
                i.modifiers.shift,
            )
        });
        Self {
            hover,
            pressed,
            released,
            alt,
            shift,
            over_area: ctx.is_pointer_over_area(),
        }
    }
}

/// 一帧内累积的「帧末统一应用」动作。
///
/// 选区/标注阶段与工具栏绘制都可能产生完成动作或撤销/重做；集中收集后仍按
/// 原来的顺序应用（先绘制工具栏，再撤销/重做，再文字编辑器/toast/finish），
/// 保证拆分 `update()` 不改变「工具栏按钮与快捷键同帧生效」的行为。
#[derive(Default)]
struct FrameSignals {
    finish: Option<(Action, bool)>,
    undo: bool,
    redo: bool,
}

impl SnipApp {
    /// 帧首同步：诊断日志、把 Windows 覆盖层移入屏幕、按实际 surface 尺寸同步缩放。
    ///
    /// 返回本帧的屏幕矩形，供输入换算与绘制复用。顺序不能变：
    /// `pending_move` 先于缩放同步，缩放同步先于圈选坐标换算。
    fn frame_head(&mut self, ctx: &egui::Context) -> egui::Rect {
        self.update_count = self.update_count.saturating_add(1);
        // 前 3 帧和之后每 60 帧（约 1 秒）记录一次，便于判断 UI 事件循环是否还在跑。
        // zoom 是「底图是否被拉伸」的判定值：=1 表示 1 图像像素对 1 屏幕像素；
        // 2 表示底图被放大一倍（圈选时看起来“底图变大了”）。
        if self.update_count <= 3 || self.update_count % 60 == 0 {
            let (iw, ih) = self.screen.image.dimensions();
            let ppp = ctx.pixels_per_point();
            let rect = ctx.screen_rect();
            let zoom = if self.tall.is_none() && rect.width() > 1.0 && ppp > 0.0 {
                iw as f32 / (rect.width() * ppp)
            } else {
                0.0
            };
            crate::debug_log!(
                "snip ui: frame={} phase={:?} scroll={} tall={} focused={} screen_rect={:?} ppp={} image={}x{} zoom={:.2}",
                self.update_count,
                self.phase,
                self.scroll
                    .as_ref()
                    .map(ScrollState::label)
                    .unwrap_or("none"),
                self.tall.is_some(),
                ctx.input(|i| i.focused),
                rect,
                ppp,
                iw,
                ih,
                zoom
            );
        }
        // Windows 抓屏期间窗口在屏幕外；首帧画完后再移到真实位置，避免用户看到黑屏。
        // `pending_move` 存的是**底图物理像素**几何，这里按窗口自己的 DPI 换成逻辑点：
        // 只有「窗口物理像素 == 底图物理像素」时，圈选时底图才不会被放大/缩小。
        if let Some((x, y, w, h)) = self.pending_move {
            self.pending_move_frames = self.pending_move_frames.saturating_sub(1);
            if self.pending_move_frames == 0 {
                let ppp = ctx.pixels_per_point().max(0.5);
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                    x / ppp,
                    y / ppp,
                )));
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                    w / ppp,
                    h / ppp,
                )));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                ctx.request_repaint();
                self.pending_move = None;
                crate::debug_log!(
                    "snip: overlay moved on-screen image={}x{} ppp={} size={}x{}pt pos=({}, {})",
                    w,
                    h,
                    ppp,
                    w / ppp,
                    h / ppp,
                    x / ppp,
                    y / ppp
                );
            } else {
                // 覆盖层首帧在屏幕外画完，必须立刻再画一帧才能移入屏幕。
                // 以前靠 200ms 定时轮询兜底；去掉定时后不主动请求，窗口可能
                // 停在屏幕外直到用户碰巧产生输入事件。
                ctx.request_repaint();
            }
        }
        // 画面像素 / egui 点的比例必须跟随真实 surface 尺寸。
        // 不能只在“首帧”算一次：窗口映射、全屏切换或分辨率/缩放变化后
        // screen_rect 都会变，每帧重算可以保证鼠标坐标与导出裁剪始终对齐。
        let rect = ctx.screen_rect();
        // Windows：先确认覆盖层与底图 1:1，再按 rect 反推 self.scale。
        #[cfg(windows)]
        self.fit_overlay_window(ctx, rect);
        if self.tall.is_none() && rect.width() > 1.0 {
            self.scale = (self.screen.image.width() as f32 / rect.width()).max(0.25);
        }
        if let Some(tall) = self.tall.as_mut() {
            tall.sync(rect.width(), rect.height());
            if let Some(viewport) = tall.viewport.as_ref() {
                // 长图几何的 scale 是「点/像素」，SnipApp 用的是「像素/点」。
                self.scale = 1.0 / viewport.scale();
            }
        }
        if rect.width() > 1.0 && !self.ppp_set {
            self.ppp_set = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            if crate::config::debug_enabled() {
                eprintln!(
                    "first frame: screen_rect={:?} ppp={} image_scale={} ({}ms since launch)",
                    rect,
                    ctx.pixels_per_point(),
                    self.scale,
                    self.launched.elapsed().as_millis()
                );
            }
        }
        rect
    }

    /// 滚动截图会话的事件泵。返回 true 表示本帧只服务滚动会话，`update` 应提前返回。
    ///
    /// F1/F3 在抓取期间只用来停止 worker；这里不消费正常的截图快捷键。
    fn pump_scroll_session(
        &mut self,
        ctx: &egui::Context,
        pin_flag: bool,
        raise_flag: bool,
    ) -> bool {
        if self.scroll.is_none() {
            return false;
        }
        // 向上滚结束：直接读系统滚轮方向，不依赖像素匹配。
        // 触摸板一次滚过整屏时匹配看不见方向，这里不受影响。
        #[cfg(windows)]
        {
            let back = match self.scroll.as_ref() {
                Some(ScrollState::Capturing {
                    wheel_watch: Some(watch),
                    ..
                }) => watch.take_back_scroll(),
                _ => false,
            };
            if back {
                crate::debug_log!("scroll: back wheel gesture detected, stopping");
                if crate::config::debug_enabled() {
                    eprintln!("scroll: back wheel gesture detected, stopping");
                }
                if let Some(ScrollState::Capturing {
                    worker,
                    stopped_by_back,
                    ..
                }) = self.scroll.as_mut()
                {
                    *stopped_by_back = true;
                    worker.stop();
                }
            }
        }
        // Esc 结束滚动但不进入预览：只读键盘钩子，覆盖层隐藏时也能收到。
        #[cfg(windows)]
        {
            let escape = match self.scroll.as_ref() {
                Some(ScrollState::Capturing {
                    wheel_watch: Some(watch),
                    ..
                }) => watch.take_escape(),
                _ => false,
            };
            if escape {
                crate::debug_log!("scroll: Esc pressed, cancelling scroll capture");
                self.cancel_scroll(ctx, Some("滚动截图已取消（Esc）".into()));
                return true;
            }
        }
        if pin_flag || raise_flag {
            if crate::config::debug_enabled() {
                eprintln!("scroll: stop requested (F1/F3)");
            }
            if let Some(ScrollState::Capturing { worker, .. }) = &self.scroll {
                worker.stop();
            }
        }
        if let Some(ScrollState::Capturing { focus_restored, .. }) = self.scroll.as_mut() {
            if !*focus_restored {
                *focus_restored = true;
                #[cfg(windows)]
                if let Some(foreground) = self.foreground {
                    crate::platform::restore_foreground(foreground);
                }
            }
        }

        let mut finished = None;
        let mut message = None;
        let mut disconnected = false;
        if let Some(ScrollState::Capturing {
            events,
            last,
            hint_at,
            gap,
            ..
        }) = self.scroll.as_mut()
        {
            loop {
                match events.try_recv() {
                    Ok(ScrollEvent::Progress(progress)) => {
                        *last = (progress.frames, progress.height);
                        if progress.added > 0 {
                            // 成功追加说明已经接上：旧提示和「跳过一段」状态都清掉。
                            *gap = false;
                            *hint_at = None;
                        } else {
                            if progress.overlap_rejected {
                                *hint_at =
                                    Some((std::time::Instant::now(), "这一步跨太大，请小步滚动"));
                            }
                            if progress.unaligned {
                                // 缺口一直提示到下一次成功追加，别让用户以为已经接上了。
                                *gap = true;
                            }
                        }
                        if crate::config::debug_enabled() {
                            eprintln!(
                                "scroll ui: frame={} added={} height={} overlap_rejected={} unaligned={}",
                                progress.frames,
                                progress.added,
                                progress.height,
                                progress.overlap_rejected,
                                progress.unaligned
                            );
                        }
                    }
                    Ok(ScrollEvent::Finished(stitched)) => {
                        finished = Some(stitched);
                        break;
                    }
                    Ok(ScrollEvent::Cancelled) => {
                        message = Some("滚动截图已取消".to_string());
                        break;
                    }
                    Ok(ScrollEvent::Failed(err)) => {
                        message = Some(format!("滚动截图失败：{err}"));
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if let Some(stitched) = finished {
            self.finish_scroll(ctx, stitched);
            return true;
        }
        if let Some(message) = message {
            self.cancel_scroll(ctx, Some(message));
            return true;
        }
        if disconnected {
            self.cancel_scroll(ctx, Some("滚动采样线程已退出".to_string()));
            return true;
        }
        #[cfg(windows)]
        let hud_was_open = self.hud_open;
        self.show_scroll_hud(ctx);
        #[cfg(windows)]
        self.show_scroll_outline(ctx);
        #[cfg(windows)]
        if !hud_was_open && self.hud_open {
            // HUD 用 SW_SHOWNOACTIVATE 创建，但个别系统仍可能抢焦点；
            // 创建后立刻把前台还给目标，保证滚轮发给正确窗口。
            if let Some(foreground) = self.foreground {
                crate::platform::restore_foreground(foreground);
            }
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
        true
    }

    /// 消费 F3 贴图请求、F1 唤回请求，并做覆盖层焦点拉回。
    ///
    /// 覆盖层必须保持模态：第二次 F1 或 Alt+Tab/切工作区不应留下一个没有反馈的
    /// 隐藏截图会话。
    fn handle_pin_raise(&mut self, ctx: &egui::Context, pin_flag: bool, raise_flag: bool) {
        if pin_flag {
            self.request_pin = true;
        }
        if raise_flag {
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.request_repaint();
            // Wayland 下上面两条都是空操作；先给焦点 600ms 恢复时间，超时后
            // 退出并让 daemon 重新抓当前屏幕（见 runtime::SNIP_RESTART）。
            self.raise_recovery.note_raise(std::time::Instant::now());
            if crate::config::debug_enabled() {
                eprintln!("snip: raise requested (F1 again)");
            }
        }

        // 覆盖层保持模态：第二次 F1 或 Alt+Tab/切工作区不能留下一个
        // 没有反馈的隐藏截图会话。
        let focused = ctx.input(|i| i.focused);
        let restart_enabled = self.daemon_managed && crate::platform::is_wayland();
        match self
            .raise_recovery
            .poll(std::time::Instant::now(), focused, restart_enabled)
        {
            RaiseRecoveryAction::None => {}
            RaiseRecoveryAction::Wait(left) => ctx.request_repaint_after(left),
            RaiseRecoveryAction::Restart => {
                crate::runtime::request_snip_restart();
                crate::debug_log!(
                    "snip: F1 唤回失败（Wayland 无法自行聚焦），请求 daemon 重新截图"
                );
                self.apply_finish(ctx, Some((Action::Cancel, false)));
            }
        }
        if !focused {
            let now = std::time::Instant::now();
            if self.focus_lost_at.is_none() {
                self.focus_lost_at = Some(now);
            }
            let waited = self
                .focus_lost_at
                .map(|at| now.duration_since(at).as_millis() > 350)
                .unwrap_or(false);
            if waited && self.refocus_attempts < 3 {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                self.focus_lost_at = Some(now);
                self.refocus_attempts += 1;
                if crate::config::debug_enabled() {
                    eprintln!("snip: refocus #{}", self.refocus_attempts);
                }
            }
        } else {
            self.focus_lost_at = None;
            self.refocus_attempts = 0;
        }
        // 控制事件 / SIGUSR self-pipe 会直接唤醒覆盖层；只有两种情况仍需定时：
        // 1) 失焦后的 350ms 重试还没用完（需要时间推进）；
        // 2) 唤醒通道不可用（事件 / self-pipe 创建失败），退回旧的 200ms 检查。
        let retrying_focus = self.focus_lost_at.is_some() && self.refocus_attempts < 3;
        if retrying_focus || !crate::runtime::snip_wake_ready() {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
    }

    /// 把指针位置换算成截图像素坐标（长图用当前视口的逆映射）。
    fn update_cursor_px(&mut self, rect: egui::Rect, hover: Option<Pos2>) {
        if let Some(p) = hover {
            self.cursor_px = if let Some(viewport) =
                self.tall.as_ref().and_then(|tall| tall.viewport.as_ref())
            {
                viewport.point_to_image((p.x - rect.min.x, p.y - rect.min.y))
            } else {
                self.to_px(p)
            };
        }
    }

    /// 选区阶段：历史回放、取消、进入标注、方向键与拖拽。
    ///
    /// 回放只更新选区，按 Enter 才进入标注，避免把历史选区误当成最终结果。
    fn handle_select_phase(
        &mut self,
        ctx: &egui::Context,
        input: &FrameInput,
    ) -> Option<(Action, bool)> {
        // 选区阶段按 F3 没有可贴的内容。这个标志必须先消费并清掉，否则拖完
        // 选区进入标注的第一帧会被 `annotate_keys` 立刻拿去贴图，用户来不及
        // 标注（SNP-2）。清掉之后用户需要在标注阶段重新按一次 F3。
        if self.request_pin {
            self.request_pin = false;
            self.set_toast("先拖拽选择区域，进入标注后再按 F3 贴图");
        }

        let mut finish = None;
        let older = ctx.input(|i| i.key_pressed(egui::Key::Comma));
        let newer = ctx.input(|i| i.key_pressed(egui::Key::Period));
        if (older || newer) && self.sel_drag.is_none() {
            self.navigate_history(if older { -1 } else { 1 }, ctx);
        }

        if self.sel_drag.is_none() && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            finish = Some((Action::Cancel, true));
        }

        // 回放只更新选区；按 Enter 才进入标注，避免误把历史选区当成最终结果。
        if self.sel.is_some()
            && self.sel_drag.is_none()
            && ctx.input(|i| i.key_pressed(egui::Key::Enter))
        {
            self.phase = Phase::Annotate;
            self.toast = None;
        }

        // 方向键微调选区（Ctrl 外扩 / Shift 内收）。
        self.handle_selection_keys(ctx);

        let space = ctx.input(|i| i.key_down(egui::Key::Space));
        if input.pressed && !input.over_area {
            // 拖拽只改变选区，不改变“当前显示的是哪张底图”：
            // history_pos 保持指向正在回放的历史底图（None = 当前画面）。
            self.begin_selection_drag(space);
        }
        if self.sel_drag.is_some() {
            if ctx.input(|i| i.pointer.primary_down()) || input.released {
                self.update_selection_drag(input.shift);
            }
            if input.released {
                self.end_selection_drag(Phase::Select);
            }
        }
        finish
    }

    /// 标注阶段：按「导航 → 按键 → 指针手势」的原顺序处理。
    fn handle_annotate_phase(
        &mut self,
        ctx: &egui::Context,
        input: &FrameInput,
        signals: &mut FrameSignals,
    ) {
        self.annotate_navigation(ctx);
        self.annotate_keys(ctx, input, signals);
        self.annotate_pointer(ctx, input);
    }

    /// 标注阶段的历史回放、长图滚轮与调试入口（不产生完成动作）。
    fn annotate_navigation(&mut self, ctx: &egui::Context) {
        // 标注阶段也允许回放历史底图；切换会清空当前选区与标注，回到选区阶段。
        // 「加减区域」手势期间不动底图：那会直接清掉正在编辑的形状。
        if self.text_edit.is_none() && self.draft.is_none() && self.region_edit.is_none() {
            let older = ctx.input(|i| i.key_pressed(egui::Key::Comma));
            let newer = ctx.input(|i| i.key_pressed(egui::Key::Period));
            if older || newer {
                self.navigate_history(if older { -1 } else { 1 }, ctx);
            }
        }

        // 长图用滚轮浏览；egui 的正 delta 表示向上滚，offset 增大表示向下看。
        if self.tall.is_some() && self.text_edit.is_none() {
            let wheel = ctx.input(|i| i.smooth_scroll_delta.y);
            if wheel != 0.0 {
                if let Some(viewport) = self.tall.as_mut().and_then(|tall| tall.viewport.as_mut()) {
                    viewport.scroll_by_points(-wheel);
                }
            }
        }

        // 调试入口：自动化环境里鼠标点击工具栏不稳定，允许 debug 构建
        // 用 Ctrl+Shift+L 直接开始滚动截图；发布构建不包含。
        #[cfg(debug_assertions)]
        if crate::platform::auto_scroll_supported()
            && crate::config::debug_enabled()
            && self.scroll.is_none()
            && self.tall.is_none()
            && self.text_edit.is_none()
            && self.region_edit.is_none()
            && ctx
                .input(|i| i.key_pressed(egui::Key::L) && i.modifiers.command && i.modifiers.shift)
        {
            if crate::config::debug_enabled() {
                eprintln!("scroll: capture requested (debug shortcut)");
            }
            self.begin_scroll_capture(ctx);
        }
    }

    /// 标注阶段的键盘：区域手势按键、完成动作、撤销/重做与方向键。
    ///
    /// 文字编辑器打开时 Enter/Esc 归它；区域手势打开时 F3/Ctrl+C/Ctrl+S 一律让路，
    /// 避免用「半成品形状」导出。
    fn annotate_keys(
        &mut self,
        ctx: &egui::Context,
        input: &FrameInput,
        signals: &mut FrameSignals,
    ) {
        // 文字编辑器打开时，Enter/Esc 归它处理。
        if self.text_edit.is_none() && self.region_edit.is_some() {
            // 区域手势中按键语义不同：Esc/右键恢复操作前形状、Enter 提交。
            let cancel = ctx.input(|i| i.key_pressed(egui::Key::Escape))
                || ctx.input(|i| i.pointer.secondary_pressed());
            if cancel {
                self.cancel_region_edit();
            } else if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                self.finish_region_edit();
            }
        } else if self.text_edit.is_none() && !self.finishing {
            // 结束滚动和贴图都是 F3：刚结束时（含按键重复）先吞掉，等用户再按。
            let pin_ready = self
                .scroll_pin_guard
                .map(|at| at.elapsed() >= SCROLL_PIN_GUARD)
                .unwrap_or(true);
            if pin_ready {
                self.scroll_pin_guard = None;
            }
            if self.request_pin {
                self.request_pin = false;
                if pin_ready {
                    crate::debug_log!("snip: finish pin via F3 signal");
                    signals.finish = Some((Action::Pin, true));
                } else {
                    crate::debug_log!("snip: drop pin during scroll finish guard");
                }
            }
            if pin_ready && ctx.input(|i| i.key_pressed(egui::Key::F3)) {
                crate::debug_log!("snip: finish pin via F3 key");
                signals.finish = Some((Action::Pin, true));
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                signals.finish = Some((Action::Cancel, true));
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
                signals.finish = Some((self.default_action, false));
            }
            // egui-winit 会把 Ctrl+C 转成 `Event::Copy` 并吞掉 `Key::C`
            // （`is_copy_command`），只检查按键在 Windows/Linux 上都不会触发；
            // 两种形式都要接受，`Ctrl+Insert` 同样会走 `Event::Copy`。
            let copy = ctx.input(|i| {
                (i.key_pressed(egui::Key::C) && i.modifiers.command)
                    || i.events
                        .iter()
                        .any(|event| matches!(event, egui::Event::Copy))
            });
            if copy {
                signals.finish = Some((Action::Copy, true));
            }
            if ctx.input(|i| i.key_pressed(egui::Key::S) && i.modifiers.command) {
                signals.finish = Some((Action::Save, true));
            }
            // 界面内快捷键可改绑：直接按事件里的真实修饰键与模型值比较，不写死
            // Ctrl+B；只在标注阶段且没有文字编辑器/区域手势时触发（与 Ctrl+S 同门禁）。
            if quick_save_path_hotkey_pressed(ctx, self.quick_save_path_hotkey) {
                signals.finish = Some((Action::SavePath, true));
            }
            if ctx.input(|i| i.key_pressed(egui::Key::Z) && i.modifiers.command) {
                if input.shift {
                    signals.redo = true;
                } else {
                    signals.undo = true;
                }
            }
        }

        // 方向键：优先微调选中的标注；长图没有选中标注时平移视口。
        if self.text_edit.is_none()
            && self.draft.is_none()
            && self.sel_drag.is_none()
            && self.shape_drag.is_none()
            && self.region_edit.is_none()
            && !self.nudge_selected_annotation(ctx)
        {
            if self.tall.is_some() {
                let (up, down) = ctx.input(|i| {
                    (
                        i.key_pressed(egui::Key::ArrowUp),
                        i.key_pressed(egui::Key::ArrowDown),
                    )
                });
                if up || down {
                    let step = if input.shift { 200.0 } else { 40.0 };
                    if let Some(viewport) =
                        self.tall.as_mut().and_then(|tall| tall.viewport.as_mut())
                    {
                        if (up && !viewport.at_top()) || (down && !viewport.at_bottom()) {
                            viewport.scroll_by_points(if up { -step } else { step });
                        }
                    }
                }
            } else {
                self.handle_selection_keys(ctx);
            }
        }
    }

    /// 结束正在进行的标注拖动：把位移记入撤销栈并释放旧快照。
    ///
    /// 拖动期间 `annotate_pointer` 每帧都用 `original + 位移` 覆写标注，因此
    /// 撤销/重做前必须先走这里；否则下一帧会拿过期快照把撤销结果改回去
    /// （SNP-9）。先记一步 Move 再撤销，语义是「撤销刚才这次拖动」，也不会
    /// 留下「形状已移动但撤销栈里没有」的半提交状态。
    fn commit_shape_drag(&mut self) {
        if let Some(drag) = self.shape_drag.take() {
            let edit = self.annotations.record_move(drag.index, drag.original);
            self.record_annotation(edit);
        }
    }

    /// 新增标注并立即入栈，避免草稿/文字提交后漏记撤销历史。
    fn add_annotation(&mut self, shape: Shape) {
        let edit = self.annotations.push(shape);
        self.record_annotation(Some(edit));
    }

    /// 把一次标注编辑记入统一历史（橡皮/移动这类可能没发生的编辑传 `None`）。
    fn record_annotation(&mut self, edit: Option<annotations::Edit>) {
        if let Some(edit) = edit {
            self.history.record(Step::Annotation(edit));
        }
    }

    /// 撤销一步：标注与区域按时间顺序共用同一条历史。
    ///
    /// 区域手势未提交时先丢弃手势（等价 Esc）：手势里的拖拽还没成为历史，
    /// 直接回退上一步会让人以为「撤销了刚才的拖拽」。
    fn undo(&mut self) {
        // 选区拖拽（拉新框/移动/缩放）每帧都会用拖拽起点重算 `sel`，
        // 这时候恢复区域快照会被下一帧覆写（debug 下还会撞 bbox 不变量）。
        // 未提交的选区手势不撤销，先让用户松手。
        if self.sel_drag.is_some() {
            crate::debug_log!("snip: undo ignored (selection drag in progress)");
            return;
        }
        self.commit_shape_drag();
        if self.region_edit.is_some() {
            self.cancel_region_edit();
            return;
        }
        let Some(step) = self.history.take_undo() else {
            return;
        };
        match &step {
            Step::Annotation(edit) => self.annotations.revert(edit),
            Step::Region { before, .. } => {
                self.restore_region(before);
                self.set_toast("已撤销区域变更");
            }
        }
        self.history.push_redo(step);
        crate::debug_log!("snip: undo");
    }

    /// 重做一步；与 [`Self::undo`] 共用同一条历史。
    fn redo(&mut self) {
        if self.sel_drag.is_some() {
            crate::debug_log!("snip: redo ignored (selection drag in progress)");
            return;
        }
        self.commit_shape_drag();
        if self.region_edit.is_some() {
            // 手势未提交时没有「下一步」可重做，忽略。
            return;
        }
        let Some(step) = self.history.take_redo() else {
            return;
        };
        match &step {
            Step::Annotation(edit) => self.annotations.apply(edit),
            Step::Region { after, .. } => {
                self.restore_region(after);
                self.set_toast("已重做区域变更");
            }
        }
        self.history.push_undo(step);
        crate::debug_log!("snip: redo");
    }

    /// 标注阶段的指针手势：选区缩放/移动、加减区域、标注拖动与草笔落笔。
    fn annotate_pointer(&mut self, ctx: &egui::Context, input: &FrameInput) {
        let rect = ctx.screen_rect();
        let hover = input.hover;
        let inside = if self.tall.is_some() {
            self.tall_image_rect(rect)
                .map(|r| hover.map(|p| r.contains(p)).unwrap_or(false))
                .unwrap_or(false)
        } else if let Some(region) = self.region.as_ref() {
            // 带洞/多块时「命中」按形状算：洞和两块之间的空白不属于选区，
            // 在那里点下去只会画出导出时被裁掉的标注。
            hover
                .map(|point| {
                    let (x, y) = self.to_px(point);
                    region.contains(x.floor() as i32, y.floor() as i32)
                })
                .unwrap_or(false)
        } else {
            self.sel_rect_pt()
                .map(|r| hover.map(|p| r.contains(p)).unwrap_or(false))
                .unwrap_or(false)
        };
        let near_edge = if self.tall.is_some() || self.region.is_some() {
            // 不规则形状不能拖边缘缩放：改 bbox 会让 sel 与形状失去同步。
            false
        } else {
            self.sel
                .map(|selection| {
                    selection
                        .edge_hit(self.cursor_px, self.edge_tolerance())
                        .is_some()
                })
                .unwrap_or(false)
        };
        let space = ctx.input(|i| i.key_down(egui::Key::Space));

        // 「＋/－ 区域」手势：只更新 marquee 与预览，松手即提交。
        if self.region_edit.is_some() {
            let down = ctx.input(|i| i.pointer.primary_down());
            self.update_region_edit(input.pressed && !input.over_area, down, input.released);
        }

        // 选区缩放/移动优先于绘制：在边缘画图不应误改选区。
        if self.sel_drag.is_some() {
            if ctx.input(|i| i.pointer.primary_down()) || input.released {
                self.update_selection_drag(input.shift);
            }
            if input.released {
                self.sel_drag = None;
            }
        } else if self.tall.is_none()
            && self.region.is_none()
            && self.region_edit.is_none()
            && input.pressed
            && !input.over_area
            && self.text_edit.is_none()
            && (near_edge || (space && inside))
        {
            self.begin_selection_drag(space && inside);
        } else if input.pressed
            && inside
            && !input.over_area
            && self.text_edit.is_none()
            && self.region_edit.is_none()
        {
            // 已选中的标注：按住并拖动 = 移动它；文字/橡皮工具保持原语义。
            let can_move = !matches!(self.tool, Tool::Text | Tool::Eraser);
            let selected_hit = if can_move {
                self.annotations.selected().filter(|index| {
                    self.annotations
                        .shapes()
                        .get(*index)
                        .map(|shape| shape.hits(self.cursor_px))
                        .unwrap_or(false)
                })
            } else {
                None
            };
            if let Some(index) = selected_hit {
                let original = self.annotations.shapes()[index].clone();
                self.shape_drag = Some(ShapeDrag {
                    index,
                    grab: self.cursor_px,
                    original,
                });
            } else {
                self.start_tool_at();
            }
        }

        // 拖动已选中的标注：跟随光标平移；Shift 锁定水平/垂直。
        if let Some(drag) = &self.shape_drag {
            if ctx.input(|i| i.pointer.primary_down()) {
                let mut dx = self.cursor_px.0 - drag.grab.0;
                let mut dy = self.cursor_px.1 - drag.grab.1;
                if input.shift {
                    if dx.abs() >= dy.abs() {
                        dy = 0.0;
                    } else {
                        dx = 0.0;
                    }
                }
                // 每帧从 original 重算而非 clone 整份形状：长笔迹拖动时
                // 点集与文本不再每次分配（L5）。
                if let Some(shape) = self.annotations.shape_mut(drag.index) {
                    shape.set_translated_from(&drag.original, dx, dy);
                }
            }
        }

        if let Some(draft) = self.draft.as_mut() {
            if ctx.input(|i| i.pointer.primary_down()) {
                match draft.tool {
                    Tool::Pencil | Tool::Marker | Tool::Mosaic => {
                        // 按住不动时不要每帧追加同一点：点集会持续膨胀，绘制与
                        // 提交的四边形数随按住时间线性增长（L16）。
                        push_brush_point(&mut draft.points, self.cursor_px);
                    }
                    _ => {
                        if draft.points.len() > 1 {
                            draft.points.truncate(1);
                        }
                        draft.points.push(self.cursor_px);
                    }
                }
            }
        }
        if input.released {
            self.commit_shape_drag();
            if let Some(mut done) = self.draft.take() {
                let click_like = done
                    .points
                    .first()
                    .zip(done.points.last())
                    .map(|(first, last)| {
                        (first.0 - last.0).abs() < 3.0 && (first.1 - last.1).abs() < 3.0
                    })
                    .unwrap_or(true);
                if click_like {
                    // 单击（没有拖动）用于选中标注；点空白处取消选择。
                    let point = done.points.first().copied().unwrap_or(self.cursor_px);
                    self.annotations.select_at(point);
                } else if draft_is_valid(&done) {
                    done.points.retain(|p| p.0.is_finite() && p.1.is_finite());
                    self.add_annotation(done);
                }
            }
        }
    }

    /// 普通（非长图）覆盖层：底图、马赛克纹理、压暗/标注、放大镜与工具栏。
    fn draw_selection_overlay(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        screen_rect: Rect,
        input: &FrameInput,
        signals: &mut FrameSignals,
    ) {
        self.ensure_background_tiles(ctx);
        self.ensure_mosaic_tiles(ctx);

        let iw = self.screen.image.width() as f32;
        let ih = self.screen.image.height() as f32;
        // 压暗合并进背景图的一次 tint 绘制：等价的黑色 alpha 90 / 110 混合
        // 改成灰 165 / 145 乘色，省掉一次全屏 alpha 混合 pass（软件渲染下明显）。
        let dim_tint = if self.sel.is_some() {
            Color32::from_gray(145)
        } else {
            Color32::from_gray(165)
        };
        draw_region_tinted(
            painter,
            &self.bg_tiles,
            (0.0, 0.0, iw, ih),
            screen_rect,
            dim_tint,
        );
        if let Some(bbox) = self.active_bbox() {
            // 选区内部恢复原亮度：只重画选区范围，不再全屏盖压暗层。
            let src = (
                bbox.min.x * self.scale,
                bbox.min.y * self.scale,
                bbox.max.x * self.scale,
                bbox.max.y * self.scale,
            );
            draw_region(painter, &self.bg_tiles, src, bbox);
        }

        self.draw_region_annotations(painter, screen_rect);
        self.draw_magnifier(ctx, painter, screen_rect, input);
        self.draw_toolbar(ctx, screen_rect, signals);
    }

    /// 当前生效的选区显示矩形（拖拽预览时跟随预览形状的 bbox）。
    fn active_bbox(&self) -> Option<Rect> {
        let sel = self.sel_rect_pt()?;
        let previewing = self
            .region_edit
            .as_ref()
            .map(|edit| edit.preview.is_some())
            .unwrap_or(false);
        Some(match self.paint_region() {
            Some(shape) if previewing => self.selection_rect_pt(shape.to_selection()),
            _ => sel,
        })
    }

    /// 底图纹理只上传一次；覆盖层期间底图不变（回放换图会重建）。
    fn ensure_background_tiles(&mut self, ctx: &egui::Context) {
        if !self.tiles_ready {
            let max = ctx.input(|i| i.max_texture_side).clamp(256, 4096) as u32;
            // 图片像素与物理像素 1:1 时用 NEAREST：软件光栅化下每像素只取样一次
            // （LINEAR 要 4 次）且显示更锐利；只有 HiDPI/缩放导致非 1:1 才用 LINEAR。
            let ppp = ctx.pixels_per_point().max(0.5);
            let one_to_one = (self.scale - ppp).abs() < 0.01;
            let options = if one_to_one {
                TextureOptions::NEAREST
            } else {
                TextureOptions::LINEAR
            };
            self.bg_tiles = build_tiles(ctx, "bg", &self.screen.image, max, options);
            self.tiles_ready = true;
        }
    }

    /// 马赛克预览纹理：只覆盖所有马赛克标注（含草稿）的联合包围盒。
    ///
    /// 整张 4K 底图 `pixelated` + 整套 NEAREST 纹理约 33MB 显存与一次全屏扫描；
    /// 实际只有画笔附近需要。区域按 32px 余量外扩，慢速拖动时不必每帧重建；
    /// 撤销/擦除最后一处马赛克后立即释放。
    fn ensure_mosaic_tiles(&mut self, ctx: &egui::Context) {
        let Some(needed) = self.mosaic_region() else {
            if !self.mosaic_tiles.is_empty() {
                self.mosaic_tiles.clear();
            }
            self.mosaic_region_key = None;
            self.mosaic_anchor = None;
            return;
        };
        // 导出先按选区 bbox 裁图再像素化，块网格锚在选区左上角。预览纹理必须
        // 用同一个锚点，并且只覆盖选区内，否则边界块会把选区外像素平均进来。
        let (iw, ih) = self.screen.image.dimensions();
        let Some(selection) = self
            .sel
            .and_then(|sel| sel.pixel_rect(iw as f32, ih as f32))
        else {
            self.mosaic_tiles.clear();
            self.mosaic_region_key = None;
            self.mosaic_anchor = None;
            return;
        };
        let selection = (
            selection.0 as i32,
            selection.1 as i32,
            selection.2 as i32,
            selection.3 as i32,
        );
        // 先把“需要显示的标注范围”夹到选区内再判缓存：标注被拖到选区外时，
        // 如果拿未裁剪的 bbox 和已裁剪的纹理区域比较，会每帧都判定“未覆盖”
        // 并重复裁剪/像素化/上传。
        let needed = clip_region_to(needed, selection);
        if needed[2] <= 0 || needed[3] <= 0 {
            // 马赛克标注完全落在选区之外：导出时会被裁掉，不需要纹理。
            if !self.mosaic_tiles.is_empty() {
                self.mosaic_tiles.clear();
            }
            self.mosaic_region_key = None;
            self.mosaic_anchor = None;
            return;
        }
        let anchor = (selection.0, selection.1);
        // 区域被包含还不够：块网格锚在选区左上角，选区移动后同一块区域的
        // 块边界会变，必须按新锚点重建（pitfalls §11.37）。
        if self.mosaic_tiles.is_empty()
            || self.mosaic_anchor != Some(anchor)
            || !region_contains(self.mosaic_region_key, needed)
        {
            let region = align_mosaic_region(
                expand_region(needed, 32, iw, ih),
                MOSAIC_BLOCK as i32,
                selection,
            );
            if region[2] <= 0 || region[3] <= 0 {
                self.mosaic_tiles.clear();
                self.mosaic_region_key = None;
                self.mosaic_anchor = None;
                return;
            }
            // 与分块上传共用 memcpy 级裁剪：crop_imm().to_image() 是逐像素拷贝（L15）。
            let crop = canvas::crop_rows(
                self.screen.image.as_ref(),
                region[0] as u32,
                region[1] as u32,
                region[2] as u32,
                region[3] as u32,
            );
            let pix = pixelated(&crop, MOSAIC_BLOCK);
            let max = ctx.input(|i| i.max_texture_side).clamp(256, 4096) as u32;
            self.mosaic_tiles = build_tiles(ctx, "mosaic", &pix, max, TextureOptions::NEAREST);
            self.mosaic_region_key = Some(region);
            self.mosaic_anchor = Some(anchor);
        }
    }

    /// 所有马赛克标注（含草稿）的联合包围盒（图像像素，向外取整）。
    fn mosaic_region(&self) -> Option<[i32; 4]> {
        let (iw, ih) = self.screen.image.dimensions();
        let mut min = (f32::MAX, f32::MAX);
        let mut max = (f32::MIN, f32::MIN);
        let mut any = false;
        let mut union = |shape: &Shape| {
            if shape.tool != Tool::Mosaic || shape.points.is_empty() {
                return;
            }
            // `bounds()` 已按实际圆刷半径（`width × MOSAIC_DIAMETER_FACTOR / 2`）
            // 外扩，这里不能再加一遍，否则纹理区域会被放大到两倍笔宽，白白多占显存。
            let (x0, y0, x1, y1) = shape.bounds();
            min.0 = min.0.min(x0);
            min.1 = min.1.min(y0);
            max.0 = max.0.max(x1);
            max.1 = max.1.max(y1);
            any = true;
        };
        for shape in self.annotations.shapes() {
            union(shape);
        }
        if let Some(draft) = &self.draft {
            union(draft);
        }
        if !any {
            return None;
        }
        let x0 = min.0.floor().clamp(0.0, iw as f32) as i32;
        let y0 = min.1.floor().clamp(0.0, ih as f32) as i32;
        let x1 = max.0.ceil().clamp(0.0, iw as f32) as i32;
        let y1 = max.1.ceil().clamp(0.0, ih as f32) as i32;
        (x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
    }

    /// 当前马赛克纹理左上角对应的图像像素坐标。
    fn mosaic_origin(&self) -> (f32, f32) {
        self.mosaic_region_key
            .map(|region| (region[0] as f32, region[1] as f32))
            .unwrap_or((0.0, 0.0))
    }

    /// 压暗、标注、选中框、选区描边、拖拽矩形与像素尺寸。
    ///
    /// 全部按「当前生效的 bbox」绘制：拖拽预览时它跟着形状走，否则向外加区域时
    /// 新并入的部分会被画成暗的（看起来没加进来）。
    fn draw_region_annotations(&mut self, painter: &egui::Painter, screen_rect: Rect) {
        // 马赛克纹理只覆盖标注包围盒，采样必须带上该区域的图像原点。
        let mosaic_origin = self.mosaic_origin();
        // 形状（含操作中的预览）：压暗的洞、描边与尺寸都按它计算。
        let paint_shape = self.paint_region();
        // 只有真的拖出了预览才让边框跟着形状走；刚点完按钮时形状还是原选区，
        // 用它画会因取整让白框跳半个像素。
        let previewing = self
            .region_edit
            .as_ref()
            .map(|edit| edit.preview.is_some())
            .unwrap_or(false);

        if let Some(sel) = self.sel_rect_pt() {
            // 压暗已经由 draw_selection_overlay 的背景 tint 完成；这里只负责
            // 标注、洞口重绘（压暗）、描边、尺寸文字。
            let bbox = match paint_shape {
                Some(shape) if previewing => self.selection_rect_pt(shape.to_selection()),
                _ => sel,
            };
            let _ = screen_rect;
            let clipped = painter.with_clip_rect(bbox);
            for shape in self.annotations.shapes() {
                draw_shape(
                    &clipped,
                    shape,
                    self.scale,
                    &self.mosaic_tiles,
                    Vec2::ZERO,
                    mosaic_origin,
                    1.0,
                );
            }
            // 选中的标注用蓝色边框标出来，方便确认方向键/拖动作用在哪个对象上。
            if let Some(index) = self.annotations.selected() {
                if let Some(shape) = self.annotations.shapes().get(index) {
                    let (x0, y0, x1, y1) = shape.bounds();
                    clipped.rect_stroke(
                        Rect::from_min_max(self.to_pt((x0, y0)), self.to_pt((x1, y1))),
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
                    &self.mosaic_tiles,
                    Vec2::ZERO,
                    mosaic_origin,
                    1.0,
                );
            }

            // 导出会清掉形状外的所有像素，因此预览必须在标注之后重画洞，
            // 不能只靠压暗：否则跨越洞的笔迹仍会露出来。
            if let Some(shape) = paint_shape {
                for hole in shape.holes() {
                    let src = (
                        hole.x as f32,
                        hole.y as f32,
                        (hole.x + hole.w) as f32,
                        (hole.y + hole.h) as f32,
                    );
                    let dst =
                        Rect::from_two_pos(self.to_pt((src.0, src.1)), self.to_pt((src.2, src.3)));
                    let hole_painter = painter.with_clip_rect(dst);
                    draw_region_tinted(
                        &hole_painter,
                        &self.bg_tiles,
                        src,
                        dst,
                        Color32::from_gray(145),
                    );
                }
            }

            // 描边以形状为准：拖拽预览时边框要跟着长/缩，而不是停在旧 bbox。
            match paint_shape.filter(|shape| !shape.is_single_rect()) {
                Some(shape) => {
                    // 带洞/多块：外轮廓与洞轮廓逐段描边。
                    let stroke = Stroke::new(1.5_f32, Color32::WHITE);
                    for boundary in shape.boundary_loops() {
                        let points: Vec<Pos2> = boundary
                            .iter()
                            .map(|(x, y)| self.to_pt((*x as f32, *y as f32)))
                            .collect();
                        if points.len() >= 2 {
                            painter.add(egui::Shape::closed_line(points, stroke));
                        }
                    }
                }
                None => {
                    painter.rect_stroke(
                        bbox,
                        0.0,
                        Stroke::new(1.5_f32, Color32::WHITE),
                        egui::StrokeKind::Outside,
                    );
                }
            }

            // 操作中的拖拽矩形：让用户看清「这次要加/减的是哪一块」。
            if let Some(marquee) = self.region_edit.as_ref().and_then(|edit| edit.marquee) {
                painter.rect_stroke(
                    self.selection_rect_pt(marquee),
                    0.0,
                    Stroke::new(1.0_f32, Color32::from_white_alpha(220)),
                    egui::StrokeKind::Outside,
                );
            }

            let size_px = (
                (bbox.width() * self.scale).round() as i64,
                (bbox.height() * self.scale).round() as i64,
            );
            painter.text(
                bbox.left_top() + Vec2::new(0.0, -18.0),
                Align2::LEFT_BOTTOM,
                format!("{} × {}", size_px.0, size_px.1),
                FontId::proportional(12.0),
                Color32::WHITE,
            );
        }
    }

    /// 放大镜与取色提示；只有按住 Alt 才绘制。
    fn draw_magnifier(
        &mut self,
        ctx: &egui::Context,
        painter: &egui::Painter,
        screen_rect: Rect,
        input: &FrameInput,
    ) {
        if !input.alt {
            return;
        }
        if let Some(toast) = magnifier::draw(
            painter,
            magnifier::MagnifierInput {
                hover: input.hover,
                cursor_px: self.cursor_px,
                shift: input.shift,
                image: &self.screen.image,
                tiles: &self.bg_tiles,
                tile_origin: (0.0, 0.0),
                tile_scale: 1.0,
                scale: self.scale,
                screen_rect,
            },
            ctx.input(|i| i.key_pressed(egui::Key::C)),
        ) {
            self.set_toast(toast);
        }
    }

    /// 标注工具栏：动作先累积到 `signals`，保证按钮与快捷键同帧生效。
    fn draw_toolbar(&mut self, ctx: &egui::Context, screen_rect: Rect, signals: &mut FrameSignals) {
        // 加减区域按钮只在有空闲指针时可用（拖拽/画标注中不切换手势）。
        let idle = self.sel_drag.is_none() && self.shape_drag.is_none() && self.draft.is_none();
        // 区域手势期间隐藏工具栏：这一帧只接受拖拽，按钮留着只会误点。
        if self.phase != Phase::Annotate || self.region_edit.is_some() {
            return;
        }
        let Some(sel) = self.sel_rect_pt() else {
            return;
        };
        // 尺寸取上一帧实测值：三行工具栏比两行高，硬编码会压到选区内容。
        let size = self.toolbar_size;
        let mut area_pos = Pos2::new(sel.right() - size.x, sel.bottom() + 8.0);
        if area_pos.y + size.y > screen_rect.bottom() {
            area_pos.y = sel.top() - size.y;
        }
        area_pos.x = area_pos.x.clamp(
            screen_rect.left() + 4.0,
            (screen_rect.right() - size.x - 4.0).max(screen_rect.left() + 4.0),
        );
        area_pos.y = area_pos.y.max(screen_rect.top() + 4.0);

        let (actions, measured) = toolbar::draw(
            ctx,
            area_pos,
            toolbar::ToolbarState {
                tool: self.tool,
                color: self.color,
                width: self.width,
                scroll: {
                    #[cfg(windows)]
                    {
                        Some(self.scroll_button_state())
                    }
                    #[cfg(not(windows))]
                    {
                        None
                    }
                },
                // 普通选区显示 OCR；长图分支已显式传 false。
                ocr: true,
                // 普通选区支持「重选」。
                reselect: true,
                region: Some(idle),
                can_undo: self.history.can_undo(),
                can_redo: self.history.can_redo(),
            },
        );
        self.note_toolbar_size(ctx, size, measured);
        self.apply_toolbar_actions(
            &actions,
            &mut signals.undo,
            &mut signals.redo,
            &mut signals.finish,
        );
        if crate::platform::auto_scroll_supported()
            && actions.scroll
            && self.scroll.is_none()
            && self.tall.is_none()
        {
            if crate::config::debug_enabled() {
                eprintln!("scroll: capture requested");
            }
            self.begin_scroll_capture(ctx);
        }
    }

    /// 文字标注编辑器：点击输入，Enter/失焦提交，Esc 取消。
    fn show_text_editor(&mut self, ctx: &egui::Context, screen_rect: Rect) {
        if let Some(mut edit) = self.text_edit.take() {
            let font = FontId::proportional(22.0 / self.scale);
            let mut commit = false;
            let mut cancel = false;
            egui::Area::new("text_edit".into())
                .fixed_pos(self.image_to_screen(edit.pos, screen_rect))
                .order(egui::Order::Tooltip)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut edit.buffer)
                                .font(font)
                                .desired_width(220.0)
                                .hint_text("输入文字"),
                        );
                        if !edit.focus_requested {
                            resp.request_focus();
                            edit.focus_requested = true;
                        }
                        if resp.has_focus() {
                            edit.had_focus = true;
                        }
                        if edit.had_focus && resp.lost_focus() {
                            // Enter 提交；点到别处时若有内容也提交，避免编辑器卡在画布上。
                            if ui.input(|i| i.key_pressed(egui::Key::Enter))
                                || !edit.buffer.trim().is_empty()
                            {
                                commit = true;
                            } else {
                                cancel = true;
                            }
                        }
                    });
                });
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                cancel = true;
            }
            if commit && !edit.buffer.is_empty() {
                let mut shape = Shape::new(Tool::Text, edit.pos, self.color, self.width);
                shape.text = edit.buffer.clone();
                shape.font_size = 22.0;
                self.add_annotation(shape);
            } else if !cancel {
                self.text_edit = Some(edit);
            }
        }
    }

    /// 顶部 toast，2.5 秒后自动消失。
    fn draw_toast(&mut self, ctx: &egui::Context, painter: &egui::Painter, screen_rect: Rect) {
        const TOAST_TTL: std::time::Duration = std::time::Duration::from_millis(2500);
        if let Some((msg, at)) = &self.toast {
            let elapsed = at.elapsed();
            if elapsed < TOAST_TTL {
                painter.text(
                    Pos2::new(screen_rect.center().x, screen_rect.top() + 40.0),
                    Align2::CENTER_CENTER,
                    msg,
                    FontId::proportional(15.0),
                    Color32::WHITE,
                );
                // 文本不会动画：只在消失时刻唤醒一次，避免 toast 期间每 100ms
                // 重绘一整张软件渲染的全屏底图。
                ctx.request_repaint_after(TOAST_TTL.saturating_sub(elapsed));
            } else {
                self.toast = None;
            }
        }
    }

    /// 应用本帧的完成动作；导出失败时留在覆盖层，让 toast 有机会画出来。
    fn apply_finish(&mut self, ctx: &egui::Context, finish: Option<(Action, bool)>) {
        let Some((action, explicit)) = finish else {
            return;
        };
        // 同一会话只允许一次收尾：窗口关闭命令在下一帧才生效，期间
        // 重复的 F3 信号/按键会造成重复导出（重复贴图）。
        if self.finishing {
            return;
        }
        self.finishing = true;
        // Cancel 不经过 `finish`：没有选区、导出失败都不该拦住「取消」。
        if action == Action::Cancel {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        // 保存按钮：先缩成 1×1 离屏窗口，等视口命令生效后再弹系统保存对话框。
        // 不能在这里直接阻塞弹框：视口命令在本帧 update 返回后才处理，届时
        // 全屏置顶覆盖层仍会盖住对话框。
        if action == Action::SaveAs {
            let (iw, ih) = self.screen.image.dimensions();
            if self
                .sel
                .and_then(|selection| selection.pixel_rect(iw as f32, ih as f32))
                .is_none()
            {
                self.set_toast("选区太小或无效，无法导出");
                self.finishing = false;
                ctx.request_repaint();
                return;
            }
            let cfg = crate::config::load();
            // 首次使用时 Quick Save 目录可能还不存在；Windows 的 lpstrInitialDir
            // 指向不存在的目录会退到“文档”甚至弹框失败。
            let _ = std::fs::create_dir_all(&cfg.quick_save_dir);
            let default_path = save_as_default_path(&cfg.quick_save_dir);
            crate::debug_log!("snip: save as requested default={}", default_path.display());
            self.pending_save_dialog = Some(PendingSaveDialog {
                default_path,
                frames: SAVE_DIALOG_HIDE_FRAMES,
                dialog: None,
            });
            self.hide_overlay_for_save_dialog(ctx);
            return;
        }
        if self.finish(action, explicit) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        // 导出失败时不能静默关窗：留一帧把 toast 画出来，同时解除收尾锁。
        // 锁若不复位，Esc/F3/Ctrl+C 与工具栏关闭都会被 `!finishing` 门住，
        // 用户只能强杀进程（M1）。
        self.finishing = false;
        ctx.request_repaint();
    }

    /// 推进「保存为」流程：隐藏命令生效后在后台线程启动系统保存对话框，
    /// 每帧非阻塞轮询结果。
    ///
    /// 不能在 UI 线程同步等待 zenity/DDE：对话框可能打开几十秒，阻塞期间
    /// winit 不处理 configure/重绘，GNOME 会把覆盖层标成「未响应」
    /// （见 `docs/pitfalls.md` §11.62）。
    ///
    /// - 选中路径：导出当前选区并把路径带进 Outcome，关窗后由 `finish_outcome`
    ///   写文件与历史；
    /// - 取消：直接关窗丢弃本次截图（保存按钮是完成动作，不回到标注）；
    /// - 对话框不可用：恢复覆盖层并提示按 Ctrl+S 走默认目录。
    fn pump_save_dialog(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.pending_save_dialog.as_mut() else {
            return;
        };
        if pending.frames > 0 {
            pending.frames -= 1;
            // 留出时间让 winit 处理隐藏窗口命令；用定时重绘而不是忙等。
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
            return;
        }
        if pending.dialog.is_none() {
            let default_path = pending.default_path.clone();
            crate::debug_log!("snip: open save dialog default={}", default_path.display());
            pending.dialog = Some(crate::save_dialog::SaveDialog::start(&default_path));
        }
        let Some(choice) = pending
            .dialog
            .as_mut()
            .and_then(crate::save_dialog::SaveDialog::poll)
        else {
            // 对话框仍打开：保持事件循环活跃且低开销，30ms 轮询一次结果。
            ctx.request_repaint_after(std::time::Duration::from_millis(30));
            return;
        };
        self.pending_save_dialog = None;
        match choice {
            crate::save_dialog::SavePathChoice::Picked(path) => {
                let path = crate::save_dialog::ensure_png_extension(path);
                crate::debug_log!("snip: save dialog picked {}", path.display());
                if self.finish(Action::SaveAs, true) {
                    if let Some(outcome) = self.outcome.lock().unwrap().as_mut() {
                        outcome.save_path = Some(path);
                    }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    // 正常情况下前面已校验过选区；极端失败仍恢复覆盖层给出提示。
                    self.finishing = false;
                    self.show_overlay(ctx);
                }
            }
            crate::save_dialog::SavePathChoice::Cancelled => {
                crate::debug_log!("snip: save dialog cancelled, discard screenshot");
                // 不写 outcome：finish_outcome 取不到结果，既不保存也不写历史。
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            crate::save_dialog::SavePathChoice::Unavailable => {
                crate::debug_log!("snip: save dialog unavailable, restore overlay");
                self.finishing = false;
                self.show_overlay(ctx);
                self.set_toast("当前平台没有可用的保存对话框，请按 Ctrl+S 保存到默认目录");
                ctx.request_repaint();
            }
        }
    }

    /// 光标反馈：边缘显示缩放箭头，按住 Space 显示抓手，其余为十字。
    fn update_cursor(&mut self, ctx: &egui::Context, screen_rect: Rect, input: &FrameInput) {
        let cursor = if self.tall.is_some() {
            let over_image = !input.over_area
                && self
                    .tall_image_rect(screen_rect)
                    .map(|rect| {
                        input
                            .hover
                            .map(|point| rect.contains(point))
                            .unwrap_or(false)
                    })
                    .unwrap_or(false);
            if over_image {
                egui::CursorIcon::Crosshair
            } else {
                egui::CursorIcon::Default
            }
        } else {
            match self.sel {
                Some(selection) => match input.hover.map(|point| self.to_px(point)) {
                    // 加减区域是「拖一个矩形」的手势：始终十字，不做边缘缩放提示。
                    Some(_) if self.region_edit.is_some() => egui::CursorIcon::Crosshair,
                    // 多块/带洞形状不能拖边缘缩放，光标也不再暗示可缩放。
                    _ if self.region.is_some() => egui::CursorIcon::Crosshair,
                    Some(point) => {
                        if let Some(edges) = selection.edge_hit(point, self.edge_tolerance()) {
                            edges.cursor()
                        } else if ctx.input(|i| i.key_down(egui::Key::Space))
                            && selection.contains(point)
                        {
                            egui::CursorIcon::Grab
                        } else {
                            egui::CursorIcon::Crosshair
                        }
                    }
                    None => egui::CursorIcon::Crosshair,
                },
                None => egui::CursorIcon::Crosshair,
            }
        };
        ctx.set_cursor_icon(cursor);
    }
}

impl eframe::App for SnipApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 保存按钮等待隐藏生效 / 正在弹系统对话框：本帧只推进该流程，
        // 不处理输入，也不按隐藏/缩成 1×1 的窗口重算覆盖层几何。
        if self.pending_save_dialog.is_some() {
            self.pump_save_dialog(ctx);
            return;
        }
        let rect = self.frame_head(ctx);

        let pin_flag = crate::runtime::SNIP_PIN.swap(false, std::sync::atomic::Ordering::SeqCst);
        let raise_flag =
            crate::runtime::SNIP_RAISE.swap(false, std::sync::atomic::Ordering::SeqCst);

        if self.pump_scroll_session(ctx, pin_flag, raise_flag) {
            return;
        }
        self.handle_pin_raise(ctx, pin_flag, raise_flag);

        let input = FrameInput::collect(ctx);
        self.update_cursor_px(rect, input.hover);
        let mut signals = FrameSignals::default();
        match self.phase {
            Phase::Select => signals.finish = self.handle_select_phase(ctx, &input),
            Phase::Annotate => self.handle_annotate_phase(ctx, &input, &mut signals),
        }

        let painter = ctx.layer_painter(egui::LayerId::background());
        let screen_rect = ctx.screen_rect();
        if self.tall.is_some() {
            self.draw_tall(
                ctx,
                &painter,
                screen_rect,
                input.hover,
                input.alt,
                input.shift,
                &mut signals.undo,
                &mut signals.redo,
                &mut signals.finish,
            );
        } else {
            self.draw_selection_overlay(ctx, &painter, screen_rect, &input, &mut signals);
        }

        // 在工具栏绘制之后统一应用，撤销/重做按钮才能与快捷键同帧生效。
        // 标注与区域共用一条历史：撤销可能命中的是上一步区域加减。
        if signals.undo {
            self.undo();
        }
        if signals.redo {
            self.redo();
        }

        self.show_text_editor(ctx, screen_rect);
        self.draw_toast(ctx, &painter, screen_rect);
        self.apply_finish(ctx, signals.finish);
        self.update_cursor(ctx, screen_rect, &input);
    }
}

/// 草笔入点：光标没有移动时不追加，避免按住期间点集与绘制四边形无限增长。
fn push_brush_point(points: &mut Vec<(f32, f32)>, point: (f32, f32)) {
    if points.last() != Some(&point) {
        points.push(point);
    }
}

/// `cached` 是否完全覆盖 `needed`（两者都是 `[x, y, w, h]` 图像像素）。
///
/// 马赛克纹理按包围盒缓存：标注还在缓存区内时不重建，慢速拖动不用每帧
/// 重新裁剪、像素化和上传纹理。
fn region_contains(cached: Option<[i32; 4]>, needed: [i32; 4]) -> bool {
    let Some(cached) = cached else {
        return false;
    };
    cached[0] <= needed[0]
        && cached[1] <= needed[1]
        && cached[0] + cached[2] >= needed[0] + needed[2]
        && cached[1] + cached[3] >= needed[1] + needed[3]
}

/// 把裁剪区域向外对齐到全图马赛克块网格。
///
/// `pixelated` 的块始终从原图 `(0,0)` 起算；若直接像素化任意起点的 crop，
/// 预览块界会与导出错开。右/下边界贴住图片边缘时保留边缘残块，与全图算法一致。
/// 把裁剪区域对齐到**导出实际使用的**马赛克块网格。
///
/// 导出路径 `model::render_region` 先按选区 bbox 裁剪、再在该 crop 上做块平均，
/// 所以块网格锚在**选区左上角**，最后一列/行只覆盖到选区边缘。预览若锚在全图
/// `(0,0)`（或任意其他原点），块边界与平均色都会和成品不同；这里以选区左上角
/// 为锚向外取整，并把区域夹回选区 bbox，保证可见像素逐块一致。
fn align_mosaic_region(region: [i32; 4], block: i32, selection: (i32, i32, i32, i32)) -> [i32; 4] {
    let block = block.max(1) as i64;
    let (ax, ay) = (selection.0 as i64, selection.1 as i64);
    let right = ax + selection.2.max(0) as i64;
    let bottom = ay + selection.3.max(0) as i64;
    let floor_to = |value: i64| ax + (value - ax).div_euclid(block) * block;
    let ceil_to = |value: i64| ax + (value - ax + block - 1).div_euclid(block) * block;
    // 先按锚点向外取整，再夹到选区：选区外像素会被导出裁掉，绝不能参与边缘块平均。
    let x0 = floor_to(region[0] as i64).clamp(ax, right);
    let y0 = floor_to(region[1] as i64).clamp(ay, bottom);
    let x1 = ceil_to(region[0] as i64 + region[2] as i64).clamp(x0, right);
    let y1 = ceil_to(region[1] as i64 + region[3] as i64).clamp(y0, bottom);
    [x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32]
}

/// 把图像区域夹到选区 bbox；完全落在选区外时宽/高为 0。
fn clip_region_to(region: [i32; 4], bounds: (i32, i32, i32, i32)) -> [i32; 4] {
    let (bx0, by0) = (bounds.0 as i64, bounds.1 as i64);
    let (bx1, by1) = (bx0 + bounds.2.max(0) as i64, by0 + bounds.3.max(0) as i64);
    let x0 = (region[0] as i64).max(bx0);
    let y0 = (region[1] as i64).max(by0);
    let x1 = (region[0] as i64 + region[2] as i64).min(bx1);
    let y1 = (region[1] as i64 + region[3] as i64).min(by1);
    [
        x0 as i32,
        y0 as i32,
        (x1 - x0).max(0) as i32,
        (y1 - y0).max(0) as i32,
    ]
}

/// 把区域向外扩 `margin` 像素，并夹到图像边界内。
fn expand_region(region: [i32; 4], margin: i32, image_w: u32, image_h: u32) -> [i32; 4] {
    let x0 = (region[0] - margin).max(0);
    let y0 = (region[1] - margin).max(0);
    let x1 = (region[0] + region[2] + margin).min(image_w as i32);
    let y1 = (region[1] + region[3] + margin).min(image_h as i32);
    [x0, y0, (x1 - x0).max(1), (y1 - y0).max(1)]
}

/// 草稿是否值得提交成标注（纯函数，便于无窗口单测）。
///
/// 判定必须用原始点集、不能看 `bounds()`：后者按笔宽外扩，任何 1px 误拖
/// 差值都会大于 3px（SNP-12）。但不同工具的「可见」条件不同：
/// - 画笔落点即一笔；
/// - 直线/箭头允许水平或垂直，任一轴拖出 3px 就能看见；
/// - 矩形/椭圆必须有厚度，0 宽/0 高画不出可见轮廓。
fn draft_is_valid(shape: &Shape) -> bool {
    match shape.tool {
        Tool::Pencil | Tool::Marker | Tool::Mosaic => !shape.points.is_empty(),
        // 水平/垂直的箭头、直线是常见且完全可见的，不能要求两轴同时展开。
        Tool::Line | Tool::Arrow => shape
            .raw_bounds()
            .map(|(x0, y0, x1, y1)| (x1 - x0).abs() > 3.0 || (y1 - y0).abs() > 3.0)
            .unwrap_or(false),
        // 其余（矩形/椭圆等）保持严格判定：两轴都要真正拖出 3px。
        _ => shape
            .raw_bounds()
            .map(|(x0, y0, x1, y1)| (x1 - x0).abs() > 3.0 && (y1 - y0).abs() > 3.0)
            .unwrap_or(false),
    }
}

/// 「保存」按钮弹系统保存对话框时的默认路径：配置的 Quick Save 目录 + 默认时间戳文件名。
///
/// 与 `Ctrl+S` 的默认文件名保持一致；CLI `--save` 只影响 Ctrl+S/CLI 输出计划，
/// 不影响这里的默认值。
fn save_as_default_path(dir: &std::path::Path) -> PathBuf {
    dir.join(crate::capture::timestamp_name())
}

/// 本帧是否按下了配置的界面内快捷键。
///
/// 用事件上的修饰键而不是 `i.modifiers`：事件记录的是按键按下那一刻的组合，
/// 用户松开修饰键的同一帧也不会误判；转换复用 `Hotkey::from_egui`，与首选项
/// 录制按钮共用同一张键名映射表。
fn quick_save_path_hotkey_pressed(ctx: &egui::Context, hotkey: crate::hotkey::Hotkey) -> bool {
    ctx.input(|input| {
        input.events.iter().any(|event| {
            matches!(
                event,
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    ..
                } if crate::hotkey::Hotkey::from_egui(*key, *modifiers) == Some(hotkey)
            )
        })
    })
}

/// 方向键 → 单位位移（每按一次 1 像素）。
///
/// 选区微调与标注微调必须共用同一套语义；此前两处各写一遍完全相同的
/// if-else 链，改一处漏一处就会让两个对象的行为悄悄分叉。
fn arrow_delta(ctx: &egui::Context) -> (f32, f32) {
    ctx.input(|i| {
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
        (dx, dy)
    })
}

/// 加减区域的状态机测试：全部不依赖窗口。
#[cfg(test)]
mod region_state_tests {
    use super::*;
    use image::Rgba;

    /// 120×80 的底图 + 选区 (10,10)-(70,50)，已进入标注阶段。
    fn app() -> SnipApp {
        let ctx = egui::Context::default();
        let screen = Screen {
            image: Arc::new(RgbaImage::from_pixel(120, 80, Rgba([0, 0, 0, 255]))),
            x: 0,
            y: 0,
            scale: 1.0,
        };
        let mut app = SnipApp::from_screen(&ctx, screen);
        app.daemon_managed = true;
        app.phase = Phase::Annotate;
        app.sel = Some(Selection {
            x0: 10.0,
            y0: 10.0,
            x1: 70.0,
            y1: 50.0,
        });
        app
    }

    /// 模拟一次完整拖拽：按下 → 移动到 → 松开（走真实的手势代码路径）。
    fn drag(app: &mut SnipApp, from: (f32, f32), to: (f32, f32)) {
        app.cursor_px = from;
        app.update_region_edit(true, true, false);
        app.cursor_px = to;
        app.update_region_edit(false, true, true);
    }

    #[test]
    fn hole_mask_is_painted_after_annotations() {
        let ctx = egui::Context::default();
        let mut app = app();
        let region = RegionShape::from_selection(app.sel.unwrap(), 120, 80)
            .unwrap()
            .subtract_rect(RectI::new(30, 20, 20, 20))
            .unwrap();
        app.region = Some(region);
        let mut draft = Shape::new(Tool::Rect, (15.0, 15.0), Color32::RED.to_array(), 4.0);
        draft.points.push((55.0, 55.0));
        app.draft = Some(draft);
        let screen_rect = ctx.screen_rect();

        let output = ctx.run(egui::RawInput::default(), |ctx| {
            app.ensure_background_tiles(ctx);
            let painter = ctx.layer_painter(egui::LayerId::background());
            app.draw_region_annotations(&painter, screen_rect);
        });

        let annotation = output.shapes.iter().position(|shape| {
            matches!(shape.shape, egui::Shape::Rect(ref rect) if rect.stroke.color == Color32::RED)
        });
        // 洞现在用带 tint 的背景图重绘（不再单独盖半透明黑矩形），仍然必须
        // 排在标注之后，才能盖住跨洞笔迹。
        let mask = output.shapes.iter().position(|shape| {
            matches!(shape.shape, egui::Shape::Mesh(_))
        });
        assert!(annotation.is_some() && mask.is_some());
        assert!(
            mask.unwrap() > annotation.unwrap(),
            "洞必须重新盖住标注，预览才与导出裁剪一致"
        );
    }

    #[test]
    fn push_brush_point_skips_a_stationary_cursor() {
        // L16：按住鼠标不动时 annotate_pointer 每帧都会走一次入点。
        let mut points = vec![(10.0, 10.0)];
        push_brush_point(&mut points, (10.0, 10.0));
        assert_eq!(points.len(), 1, "同一点不能重复追加");
        push_brush_point(&mut points, (11.0, 10.0));
        assert_eq!(points.len(), 2, "移动后正常追加");
    }

    #[test]
    fn mosaic_texture_follows_the_selection_anchor() {
        // M7：块网格锚在选区左上角。选区扩大后标注区域仍被旧缓存包含，
        // 若不比较锚点就会复用旧块网格，预览与导出错位（pitfalls §11.37）。
        let ctx = egui::Context::default();
        let mut app = app();
        let mut shape = Shape::new(Tool::Mosaic, (50.0, 30.0), Color32::RED.to_array(), 4.0);
        shape.points.push((50.0, 30.0));
        app.add_annotation(shape);

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.ensure_mosaic_tiles(ctx);
        });
        let first = app.mosaic_origin();
        assert!(app.mosaic_region_key.is_some());

        // 只扩选区，不动标注：区域仍被包含，但锚点从 (10,10) 变成 (0,0)。
        app.sel = Some(Selection {
            x0: 0.0,
            y0: 0.0,
            x1: 120.0,
            y1: 80.0,
        });
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.ensure_mosaic_tiles(ctx);
        });

        assert_ne!(app.mosaic_origin(), first, "锚点变化必须重建纹理");
    }

    #[test]
    fn save_as_without_valid_selection_stays_in_overlay() {
        let ctx = egui::Context::default();
        let mut app = app();
        // 选区完全落在画面外：保存按钮不能缩窗/弹框，更不能关窗丢标注。
        app.sel = Some(Selection {
            x0: 500.0,
            y0: 500.0,
            x1: 600.0,
            y1: 600.0,
        });
        app.finishing = false;
        app.pending_save_dialog = None;

        app.apply_finish(&ctx, Some((Action::SaveAs, true)));

        assert!(app.pending_save_dialog.is_none(), "无效选区不能进入弹框流程");
        assert!(!app.finishing, "提示后必须解除收尾锁，允许用户重选/取消");
        assert!(app
            .toast
            .as_ref()
            .map(|(message, _)| message.contains("选区太小或无效"))
            .unwrap_or(false));
        assert!(app.outcome.lock().unwrap().is_none());
    }

    #[test]
    fn save_as_default_path_uses_configured_dir_and_timestamp_name() {
        let dir = std::path::Path::new("/tmp/quick-save");
        let path = save_as_default_path(dir);
        assert_eq!(path.parent(), Some(dir));
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("PinTool_"), "默认文件名应与 Ctrl+S 一致：{name}");
        assert!(name.ends_with(".png"));
    }

    #[test]
    fn committed_draft_can_be_undone_and_redone() {
        let ctx = egui::Context::default();
        let mut app = app();
        let mut draft = Shape::new(Tool::Rect, (20.0, 20.0), Color32::RED.to_array(), 2.0);
        draft.points.push((40.0, 40.0));
        app.draft = Some(draft);

        app.annotate_pointer(
            &ctx,
            &FrameInput {
                hover: None,
                pressed: false,
                released: true,
                alt: false,
                shift: false,
                over_area: false,
            },
        );

        assert_eq!(app.annotations.shapes().len(), 1);
        assert!(app.history.can_undo(), "提交草稿必须进入统一撤销栈");
        app.undo();
        assert!(app.annotations.is_empty());
        app.redo();
        assert_eq!(app.annotations.shapes().len(), 1);
    }

    #[test]
    fn subtract_commits_a_hole_and_syncs_the_bounding_box() {
        let mut app = app();
        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (20.0, 20.0), (40.0, 40.0));

        assert!(app.region_edit.is_none(), "松开即提交并退出操作");
        let region = app.region.as_ref().expect("带洞必须保留形状");
        assert!(!region.contains(30, 30), "洞里不属于选区");
        assert!(region.contains(15, 15));
        let sel = app.sel.unwrap();
        assert_eq!(
            (sel.x0, sel.y0, sel.x1, sel.y1),
            (10.0, 10.0, 70.0, 50.0),
            "bbox 不变，sel 与形状一致"
        );
    }

    #[test]
    fn subtracting_everything_is_rejected_and_keeps_the_shape() {
        let mut app = app();
        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (0.0, 0.0), (120.0, 80.0));

        assert!(app.region.is_none(), "纯矩形选区减空后不能变成形状");
        assert_eq!(
            app.sel.unwrap(),
            Selection {
                x0: 10.0,
                y0: 10.0,
                x1: 70.0,
                y1: 50.0
            },
            "被拒绝的操作不能改动选区"
        );
        assert!(app.region_edit.is_some(), "操作保持进行中，等下一次拖拽");
        assert!(app
            .toast
            .as_ref()
            .map(|(text, _)| text.contains("不能减去全部选区"))
            .unwrap_or(false));
    }

    #[test]
    fn a_failed_finish_unlocks_escape_and_keeps_the_toast() {
        // M1：导出失败后 `finishing` 必须复位，否则 Esc/F3/工具栏关闭全被门住，
        // 用户只能强杀进程。
        let ctx = egui::Context::default();
        let mut app = app();
        app.sel = None; // 没有选区：`finish` 返回 false，走失败分支。

        app.apply_finish(&ctx, Some((Action::Pin, true)));

        assert!(!app.finishing, "失败后必须允许再次收尾");
        assert!(
            app.toast.as_ref().is_some_and(|(text, _)| !text.is_empty()),
            "失败要留下 toast 提示"
        );
        assert!(app.outcome.lock().unwrap().is_none(), "失败不能写出结果");
    }

    #[test]
    fn cancel_never_waits_for_a_selection() {
        // Cancel 不经过 `finish`：没有选区也必须能取消（原实现同样如此）。
        let ctx = egui::Context::default();
        let mut app = app();
        app.sel = None;

        app.apply_finish(&ctx, Some((Action::Cancel, true)));

        assert!(app.finishing, "Cancel 已进入关窗流程，不重复收尾");
    }

    #[test]
    fn escape_restores_the_shape_from_before_the_operation() {
        let mut app = app();
        // 先挖一个洞并提交。
        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (20.0, 20.0), (40.0, 40.0));
        let committed = app.region.clone();
        let committed_sel = app.sel;

        // 再做一次减法，拖到一半按 Esc。
        app.begin_region_edit(RegionOp::Subtract);
        app.cursor_px = (50.0, 20.0);
        app.update_region_edit(true, true, false);
        app.cursor_px = (60.0, 30.0);
        app.update_region_edit(false, true, false);
        assert!(app.region_edit.is_some());
        app.cancel_region_edit();

        assert_eq!(app.region, committed, "Esc 恢复操作前形状");
        assert_eq!(app.sel, committed_sel);
        assert!(app.region_edit.is_none());
    }

    #[test]
    fn escaping_a_plain_rect_restores_the_exact_fractional_selection() {
        let mut app = app();
        app.sel = Some(Selection {
            x0: 10.2,
            y0: 10.4,
            x1: 70.6,
            y1: 50.2,
        });
        app.begin_region_edit(RegionOp::Add);
        app.cancel_region_edit();
        assert_eq!(
            app.sel,
            Some(Selection {
                x0: 10.2,
                y0: 10.4,
                x1: 70.6,
                y1: 50.2
            }),
            "纯矩形选区不能因为一次取消被取整"
        );
        assert!(app.region.is_none());
    }

    #[test]
    fn a_single_rect_result_drops_the_shape_and_restores_edge_dragging() {
        let mut app = app();
        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (20.0, 20.0), (40.0, 40.0));
        assert!(app.region.is_some());

        // 把洞填回去：结果又变回完整矩形，应恢复普通选区语义。
        app.begin_region_edit(RegionOp::Add);
        drag(&mut app, (20.0, 20.0), (40.0, 40.0));
        assert!(app.region.is_none(), "单块结果不保留形状");
        assert_eq!(app_with_shape(&app).bounds(), RectI::new(10, 10, 60, 40));
        assert_eq!(
            app.sel.unwrap(),
            Selection {
                x0: 10.0,
                y0: 10.0,
                x1: 70.0,
                y1: 50.0
            }
        );
    }

    /// 由 `sel` 矩形重建形状，便于断言“结果是一块完整矩形”。
    fn app_with_shape(app: &SnipApp) -> RegionShape {
        RegionShape::from_selection(app.sel.unwrap(), 120, 80).expect("选区有效")
    }

    #[test]
    fn undo_restores_exact_selection_after_adding_a_region() {
        let mut app = app();
        // 纯矩形选区可能带小数边（拖拽取整前），撤销必须逐位恢复。
        let original_sel = Selection {
            x0: 10.2,
            y0: 10.4,
            x1: 70.6,
            y1: 50.2,
        };
        app.sel = Some(original_sel);

        app.begin_region_edit(RegionOp::Add);
        drag(&mut app, (80.0, 60.0), (100.0, 75.0));
        let added = app.region.clone().expect("加区域后应有形状");
        let after_sel = app.sel.expect("应有新选区");

        app.undo();
        assert!(app.region.is_none(), "撤销后回到普通矩形选区");
        assert_eq!(
            app.sel,
            Some(original_sel),
            "撤销必须恢复精确选区，不能按包围盒取整"
        );
        assert!(!app.history.can_undo());
        assert!(app.history.can_redo());

        app.redo();
        assert_eq!(app.region.as_ref(), Some(&added));
        assert_eq!(app.sel, Some(after_sel));
    }

    #[test]
    fn undo_of_a_subtract_restores_the_hole_and_redo_puts_it_back() {
        let mut app = app();
        app.sel = Some(Selection {
            x0: 10.2,
            y0: 10.4,
            x1: 70.6,
            y1: 50.2,
        });
        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (20.0, 20.0), (40.0, 40.0));
        let holed = app.region.clone().expect("减区域后应带洞");

        app.undo();
        assert!(app.region.is_none());
        assert_eq!(app.sel.unwrap().x0, 10.2, "恢复原始小数边");

        app.redo();
        assert_eq!(app.region.as_ref(), Some(&holed));
    }

    #[test]
    fn filling_a_hole_then_undo_brings_the_hole_back() {
        let mut app = app();
        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (20.0, 20.0), (40.0, 40.0));
        let holed = app.region.clone().unwrap();

        // 把洞加回去：结果又变回一整块，回归普通矩形语义。
        app.begin_region_edit(RegionOp::Add);
        drag(&mut app, (20.0, 20.0), (40.0, 40.0));
        assert!(app.region.is_none());

        app.undo();
        assert_eq!(
            app.region.as_ref(),
            Some(&holed),
            "撤销「填洞」要恢复带洞形状，而不是只改选区"
        );
    }

    #[test]
    fn region_and_annotation_steps_undo_in_chronological_order() {
        let mut app = app();
        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (20.0, 20.0), (40.0, 40.0));
        let holed = app.region.clone().unwrap();

        let mut shape = Shape::new(Tool::Rect, (5.0, 5.0), [0, 0, 0, 255], 2.0);
        shape.points.push((8.0, 8.0));
        let edit = app.annotations.push(shape);
        app.history.record(Step::Annotation(edit));

        app.begin_region_edit(RegionOp::Add);
        drag(&mut app, (80.0, 60.0), (100.0, 75.0));

        // 最近一步是「加区域」。
        app.undo();
        assert_eq!(app.region.as_ref(), Some(&holed));
        assert_eq!(app.annotations.shapes().len(), 1, "标注不受区域撤销影响");

        // 再撤销就是刚才那条标注。
        app.undo();
        assert!(app.annotations.is_empty());
        assert_eq!(app.region.as_ref(), Some(&holed));

        // 最后撤销第一次减区域。
        app.undo();
        assert!(app.region.is_none());
        assert!(!app.history.can_undo());
    }

    #[test]
    fn rejected_region_gestures_do_not_create_history_steps() {
        let mut app = app();

        // 减去整个选区：被拒绝，形状不变、历史为空。
        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (0.0, 0.0), (120.0, 80.0));
        assert!(app.region.is_none());
        app.cancel_region_edit();
        assert!(!app.history.can_undo());

        // 拖出的矩形在选区外：结果没变，同样不记录。
        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (100.0, 70.0), (110.0, 78.0));
        assert!(app.region.is_none());
        assert!(!app.history.can_undo());
    }

    #[test]
    fn undo_during_a_region_gesture_cancels_it_without_consuming_history() {
        let mut app = app();
        app.begin_region_edit(RegionOp::Subtract);

        // 拖到一半（未松手）：还没有提交成历史。
        app.cursor_px = (20.0, 20.0);
        app.update_region_edit(true, true, false);
        app.cursor_px = (40.0, 40.0);
        app.update_region_edit(false, true, false);
        assert!(app.region_edit.is_some());

        app.undo();
        assert!(app.region_edit.is_none(), "撤销应先丢弃未提交的手势");
        assert!(app.region.is_none());
        assert!(!app.history.can_undo(), "未提交的手势不占用历史");
    }

    #[test]
    fn reselect_clears_region_history() {
        let mut app = app();
        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (20.0, 20.0), (40.0, 40.0));
        assert!(app.history.can_undo());

        app.reselect();
        assert!(!app.history.can_undo(), "重选等于整体重来");
        assert!(!app.history.can_redo());
    }

    #[test]
    fn scroll_capture_is_disabled_for_holed_shapes_with_a_reason() {
        let mut app = app();
        // 滚动截图本身要求至少 16×64：先给一个足够高的实心矩形。
        app.sel = Some(Selection {
            x0: 10.0,
            y0: 5.0,
            x1: 70.0,
            y1: 75.0,
        });
        assert_eq!(
            app.scroll_button_state().0,
            cfg!(windows),
            "实心矩形在支持滚动截图的平台上应可用"
        );

        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (20.0, 20.0), (40.0, 40.0));

        let (enabled, reason) = app.scroll_button_state();
        assert!(!enabled, "带洞选区不能滚动截图");
        assert!(reason.contains("实心矩形"), "必须说明原因：{reason}");
    }

    /// 预览、提交与导出必须看到同一份形状：`paint_region` 改成借用后，
    /// 拖拽中的预览、Enter 提交的 `region`、导出裁掉的像素仍要逐像素一致。
    #[test]
    fn preview_shape_is_committed_and_exported_unchanged() {
        let mut app = app();
        app.begin_region_edit(RegionOp::Subtract);
        app.cursor_px = (20.0, 20.0);
        app.update_region_edit(true, true, false);
        app.cursor_px = (40.0, 40.0);
        app.update_region_edit(false, true, false);

        // 拖拽中：画的是预览，`region` 还没有提交。
        let preview = app.paint_region().expect("操作中必须画预览").clone();
        assert!(app.region.is_none(), "拖拽中不能提前提交");
        assert!(!preview.contains(30, 30), "预览必须已经挖掉洞");

        // Enter 提交后再比较：引用进的形状必须与预览逐块相同。
        app.finish_region_edit();
        let committed = app.region.as_ref().expect("Enter 提交形状");
        assert_eq!(committed, &preview, "预览与提交的形状必须一致");
        assert_eq!(app.paint_region(), Some(committed), "绘制继续借用同一形状");

        // 导出：同一个洞在输出图上必须是真透明，洞外像素保持原样。
        assert!(app.finish(Action::Copy, true), "应能导出");
        let outcome = app.outcome.lock().unwrap().take().expect("必须产出结果");
        // 图像局部坐标 = 屏幕像素 - bbox 原点 (10, 10)。
        assert_eq!(outcome.image.get_pixel(20, 20)[3], 0, "洞必须透明");
        assert_eq!(outcome.image.get_pixel(5, 5)[3], 255, "洞外像素不能被动过");
    }

    #[test]
    fn enter_commits_the_preview_and_never_finishes_the_capture() {
        let mut app = app();
        app.begin_region_edit(RegionOp::Subtract);
        app.cursor_px = (20.0, 20.0);
        app.update_region_edit(true, true, false);
        app.cursor_px = (40.0, 40.0);
        app.update_region_edit(false, true, false);
        assert!(app.region_edit.is_some());

        app.finish_region_edit();
        assert!(app.region_edit.is_none());
        assert!(
            app.region
                .as_ref()
                .map(|r| !r.contains(30, 30))
                .unwrap_or(false),
            "Enter 提交的是预览形状"
        );
        assert!(app.outcome.lock().unwrap().is_none(), "不能触发导出");
    }

    #[test]
    fn enter_without_a_preview_only_exits_the_operation() {
        let mut app = app();
        let before = app.sel;
        app.begin_region_edit(RegionOp::Add);
        app.finish_region_edit();
        assert_eq!(app.sel, before);
        assert!(app.region.is_none());
        assert!(app.region_edit.is_none());
    }

    #[test]
    fn recorded_shapes_are_restored_by_replay() {
        let mut app = app();
        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (20.0, 20.0), (40.0, 40.0));
        let recorded = app.region.as_ref().unwrap().encode();
        let expected_sel = app.sel;

        // 模拟“重新打开覆盖层后按 . 回放”：形状随记录一起恢复。
        let mut replay = self::app();
        replay.sel = None;
        replay.region = None;
        replay.phase = Phase::Select;
        assert!(replay.apply_recorded_area((10.0, 10.0, 70.0, 50.0), Some(&recorded)));
        assert_eq!(replay.sel, expected_sel);
        assert!(replay
            .region
            .as_ref()
            .map(|r| !r.contains(30, 30))
            .unwrap_or(false));
    }

    #[test]
    fn a_corrupt_recorded_shape_falls_back_to_the_bounding_box() {
        let mut app = app();
        app.sel = None;
        app.phase = Phase::Select;
        // 越界矩形：不能恢复成怪形状，退回 bbox 纯矩形。
        assert!(app.apply_recorded_area((10.0, 10.0, 70.0, 50.0), Some(&[[0, 0, 500, 500]])));
        assert!(app.region.is_none());
        assert_eq!(
            app.sel.unwrap(),
            Selection {
                x0: 10.0,
                y0: 10.0,
                x1: 70.0,
                y1: 50.0
            }
        );
    }

    #[test]
    fn reselect_clears_the_shape() {
        let mut app = app();
        app.begin_region_edit(RegionOp::Subtract);
        drag(&mut app, (20.0, 20.0), (40.0, 40.0));
        assert!(app.region.is_some());

        app.reselect();
        assert!(app.sel.is_none());
        assert!(app.region.is_none());
        assert!(app.region_edit.is_none());
    }

    #[test]
    fn mosaic_region_unions_padded_brush_bounds_and_clamps_to_image() {
        let mut app = app();
        assert_eq!(app.mosaic_region(), None, "没有马赛克标注时不需要纹理");

        let mut first = Shape::new(Tool::Mosaic, (20.0, 20.0), [0, 0, 0, 255], 10.0);
        first.points.push((25.0, 24.0));
        app.annotations.push(first);

        let mut second = Shape::new(Tool::Mosaic, (90.0, 60.0), [0, 0, 0, 255], 5.0);
        second.points.push((95.0, 65.0));
        app.annotations.push(second);

        // `bounds()` 已包含圆刷半径（3×线宽）与 4px 余量；超出画布的部分夹回 120×80。
        assert_eq!(app.mosaic_region(), Some([0, 0, 114, 80]));

        // 非马赛克标注不参与包围盒。
        let rect = Shape::new(Tool::Rect, (110.0, 70.0), [0, 0, 0, 255], 3.0);
        app.annotations.push(rect);
        assert_eq!(app.mosaic_region(), Some([0, 0, 114, 80]));
    }

    #[test]
    fn mosaic_cache_region_helpers_follow_containment_and_clamp() {
        assert!(region_contains(Some([0, 0, 100, 100]), [10, 10, 50, 50]));
        assert!(!region_contains(Some([0, 0, 100, 100]), [10, 10, 120, 50]));
        assert!(!region_contains(None, [0, 0, 10, 10]));

        assert_eq!(expand_region([10, 10, 20, 20], 5, 120, 80), [5, 5, 30, 30]);
        assert_eq!(expand_region([0, 0, 10, 10], 5, 120, 80), [0, 0, 15, 15]);
        assert_eq!(
            expand_region([110, 70, 10, 10], 5, 120, 80),
            [105, 65, 15, 15]
        );
    }

    #[test]
    fn mosaic_preview_blocks_match_the_export_crop_grid() {
        let image = RgbaImage::from_fn(120, 80, |x, y| {
            image::Rgba([x as u8, y as u8, (x as u16 * 3 + y as u16) as u8, 255])
        });
        // 选区原点故意不落在 14px 网格上：导出以选区左上角为块网格起点。
        let selection = (10, 10, 60, 40);
        let needed = expand_region([60, 30, 5, 5], 32, 120, 80);
        let region = align_mosaic_region(needed, MOSAIC_BLOCK as i32, selection);
        assert_eq!(region, [24, 10, 46, 40], "区域必须按选区锚点对齐并夹回选区");

        let crop = |x: u32, y: u32, w: u32, h: u32| {
            image::imageops::crop_imm(&image, x, y, w, h).to_image()
        };
        // 导出 = 选区 crop 后按 crop 原点像素化；预览 = 对齐后的 crop 像素化。
        let export_pixels = pixelated(&crop(10, 10, 60, 40), MOSAIC_BLOCK);
        let expected = image::imageops::crop_imm(
            &export_pixels,
            (region[0] - selection.0) as u32,
            (region[1] - selection.1) as u32,
            region[2] as u32,
            region[3] as u32,
        )
        .to_image();
        let preview = pixelated(
            &crop(
                region[0] as u32,
                region[1] as u32,
                region[2] as u32,
                region[3] as u32,
            ),
            MOSAIC_BLOCK,
        );
        assert_eq!(preview, expected, "预览块颜色/边界必须与导出 crop 一致");
    }

    /// 空输入帧：只用于验证不依赖指针/按键的状态迁移。
    fn idle_input() -> FrameInput {
        FrameInput {
            hover: None,
            pressed: false,
            released: false,
            alt: false,
            shift: false,
            over_area: false,
        }
    }

    #[test]
    fn f3_in_the_select_phase_is_consumed_with_a_hint() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.phase = Phase::Select;
        app.request_pin = true;

        let finish = app.handle_select_phase(&ctx, &idle_input());

        assert!(finish.is_none(), "选区阶段不能直接触发贴图");
        assert!(!app.request_pin, "请求必须就地消费，不能留到标注阶段");
        assert!(
            app.toast
                .as_ref()
                .map(|(text, _)| text.contains("进入标注后再按 F3"))
                .unwrap_or(false),
            "必须提示用户如何在标注阶段贴图"
        );
        assert!(app.outcome.lock().unwrap().is_none(), "不能产生导出结果");
    }

    #[test]
    fn scroll_mode_is_manual_unless_auto_is_explicitly_allowed() {
        // 默认手动：没有显式请求时绝不注入滚轮。
        assert_eq!(scroll_mode(true, false, false), ScrollMode::Manual);
        assert_eq!(scroll_mode(false, false, false), ScrollMode::Manual);
        // 只有三个条件同时满足才是自动。
        assert_eq!(scroll_mode(true, false, true), ScrollMode::Auto);
        assert_eq!(
            scroll_mode(false, false, true),
            ScrollMode::Manual,
            "平台不支持注入时必须手动"
        );
        assert_eq!(
            scroll_mode(true, true, true),
            ScrollMode::Manual,
            "目标提权（UIPI）时必须手动"
        );
    }

    #[test]
    fn scroll_finish_reason_reports_the_back_gesture_without_hiding_hard_stops() {
        use crate::snip::scroll::StopReason;
        assert_eq!(
            scroll_finish_reason(StopReason::User, true),
            StopReason::ScrolledBack
        );
        assert_eq!(
            scroll_finish_reason(StopReason::User, false),
            StopReason::User
        );
        // 内部硬停止（尺寸变化/帧数上限/内存）比手势更可信，不能被改写。
        assert_eq!(
            scroll_finish_reason(StopReason::SizeChanged, true),
            StopReason::SizeChanged
        );
    }

    #[test]
    fn f3_right_after_scroll_finish_is_dropped() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.scroll_pin_guard = Some(std::time::Instant::now());
        app.request_pin = true;
        let mut signals = FrameSignals::default();

        app.annotate_keys(&ctx, &idle_input(), &mut signals);

        assert!(
            signals.finish.is_none(),
            "刚结束滚动时不能把同一次 F3 当成贴图"
        );
        assert!(
            !app.request_pin,
            "冷却期内的请求也要消费掉，不能等冷却结束再自动贴图"
        );

        // 冷却结束后的新请求正常贴图。
        app.scroll_pin_guard = Some(std::time::Instant::now() - SCROLL_PIN_GUARD);
        app.request_pin = true;
        let mut signals = FrameSignals::default();
        app.annotate_keys(&ctx, &idle_input(), &mut signals);
        assert_eq!(signals.finish, Some((Action::Pin, true)));
    }

    #[test]
    fn enter_tall_releases_the_previous_fullscreen_textures() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.bg_tiles = build_tiles(
            &ctx,
            "bg-enter-tall-test",
            &app.screen.image,
            64,
            TextureOptions::LINEAR,
        );
        app.mosaic_tiles = build_tiles(
            &ctx,
            "mosaic-enter-tall-test",
            &app.screen.image,
            64,
            TextureOptions::NEAREST,
        );
        app.mosaic_region_key = Some([0, 0, 10, 10]);
        app.tiles_ready = true;
        assert!(!app.bg_tiles.is_empty() && !app.mosaic_tiles.is_empty());

        app.enter_tall(
            Arc::new(RgbaImage::from_pixel(30, 200, Rgba([7, 8, 9, 255]))),
            (0, 0),
            1,
            StopReason::User,
        );

        // 上一张底图的纹理必须立刻释放，否则整场长图都会多驻留一份 4K 纹理。
        assert!(app.bg_tiles.is_empty(), "旧底图纹理必须清空");
        assert!(app.mosaic_tiles.is_empty(), "旧马赛克纹理必须清空");
        assert_eq!(app.mosaic_region_key, None);
        assert!(!app.tiles_ready);
        assert_eq!(app.sel.map(|s| (s.x1, s.y1)), Some((30.0, 200.0)));
    }

    /// 历史长图回放：整图选区 + 长图视口，且不覆盖当前 F1 的画面。
    #[test]
    fn replaying_a_scroll_record_restores_the_tall_page() {
        let ctx = egui::Context::default();
        let mut app = app();
        let live = app.live_image.clone();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("scroll.png");
        crate::fsutil::save_png_atomic(
            &RgbaImage::from_pixel(30, 200, Rgba([7, 8, 9, 255])),
            &base,
        )
        .unwrap();
        let area = crate::history::Area {
            x: 0,
            y: 0,
            w: 30,
            h: 200,
            canvas_w: 30,
            canvas_h: 200,
            origin_x: 5,
            origin_y: 6,
            at: 1,
            image: Some("images/scroll.png".into()),
            source: "scroll".into(),
            replayable: true,
            tall: true,
            region: None,
        };
        app = app.with_history(
            vec![crate::history::ReplayEntry {
                base,
                relative: "images/scroll.png".into(),
                origin: (5, 6),
                area,
            }],
            false,
        );

        app.navigate_history(-1, &ctx);

        assert!(app.tall.is_some(), "长图记录必须恢复长图视口");
        assert_eq!(app.history_pos, Some(0));
        assert_eq!(app.phase, Phase::Annotate);
        assert_eq!(app.screen.image.dimensions(), (30, 200));
        assert_eq!(app.sel.map(|s| (s.x1, s.y1)), Some((30.0, 200.0)));
        assert!(
            Arc::ptr_eq(&app.live_image, &live),
            "回放历史长图不能改写当前 F1 的画面"
        );

        // `.` 回到当前画面：这次是普通截图，不能残留长图视口。
        app.navigate_history(1, &ctx);
        assert!(app.tall.is_none());
        assert_eq!(app.history_pos, None);
        assert_eq!(app.screen.image.dimensions(), (120, 80));
        assert_eq!(app.phase, Phase::Select);
    }

    /// 当前画面本身是长图时，回放普通历史后按 `.` 要回到长图视口。
    #[test]
    fn returning_to_a_live_scroll_capture_restores_tall_mode() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.enter_tall(
            Arc::new(RgbaImage::from_pixel(30, 200, Rgba([7, 8, 9, 255]))),
            (0, 0),
            3,
            StopReason::Stable,
        );
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("snip.png");
        crate::fsutil::save_png_atomic(
            &RgbaImage::from_pixel(120, 80, Rgba([1, 2, 3, 255])),
            &base,
        )
        .unwrap();
        let area = crate::history::Area {
            x: 10,
            y: 10,
            w: 40,
            h: 30,
            canvas_w: 120,
            canvas_h: 80,
            origin_x: 0,
            origin_y: 0,
            at: 1,
            image: Some("images/snip.png".into()),
            source: "snip".into(),
            replayable: true,
            tall: false,
            region: None,
        };
        app = app.with_history(
            vec![crate::history::ReplayEntry {
                base,
                relative: "images/snip.png".into(),
                origin: (0, 0),
                area,
            }],
            false,
        );

        app.navigate_history(-1, &ctx);
        assert!(app.tall.is_none(), "普通历史记录要退出长图视口");
        assert_eq!(app.screen.image.dimensions(), (120, 80));

        app.navigate_history(1, &ctx);
        assert!(app.tall.is_some(), "回到当前画面时必须恢复长图视口");
        assert_eq!(app.history_pos, None);
        assert_eq!(app.screen.image.dimensions(), (30, 200));
        assert_eq!(app.sel.map(|s| (s.x1, s.y1)), Some((30.0, 200.0)));
    }

    /// A→B→A 来回切换必须命中解码缓存：第三次回到 A 时拿到的是同一份解码
    /// 结果（`Arc::ptr_eq`），而不是重新解码的新对象。0.6.0 起长图可达上百 MB，
    /// 命不中缓存就会在 UI 线程反复冻结一秒以上。
    #[test]
    fn replaying_two_records_back_and_forth_hits_the_decode_cache() {
        let ctx = egui::Context::default();
        let mut app = app();
        let dir = tempfile::tempdir().unwrap();
        let mut entries = Vec::new();
        for (index, (w, h, shade)) in [(30u32, 200u32, 7u8), (120, 80, 1)].into_iter().enumerate() {
            let base = dir.path().join(format!("entry{index}.png"));
            crate::fsutil::save_png_atomic(
                &RgbaImage::from_pixel(w, h, Rgba([shade, shade, shade, 255])),
                &base,
            )
            .unwrap();
            entries.push(crate::history::ReplayEntry {
                base,
                relative: format!("images/entry{index}.png"),
                origin: (0, 0),
                area: crate::history::Area {
                    x: 0,
                    y: 0,
                    w,
                    h,
                    canvas_w: w,
                    canvas_h: h,
                    origin_x: 0,
                    origin_y: 0,
                    at: index as u64 + 1,
                    image: Some(format!("images/entry{index}.png")),
                    source: "snip".into(),
                    replayable: true,
                    tall: false,
                    region: None,
                },
            });
        }
        app = app.with_history(entries, false);

        // 第一次按 `,` 从当前画面跳到最新一条 B（下标 1）。
        app.navigate_history(-1, &ctx);
        assert_eq!(app.history_pos, Some(1));
        assert_eq!(app.screen.image.dimensions(), (120, 80));

        // 再按 `,` 到 A（下标 0），首次解码。
        app.navigate_history(-1, &ctx);
        assert_eq!(app.history_pos, Some(0));
        let first_visit = app.screen.image.clone();

        // 回到 B：A 退到暂离槽，B 命中缓存。
        app.navigate_history(1, &ctx);
        assert_eq!(app.history_pos, Some(1));

        // 再回到 A：必须命中缓存，不能重新解码。
        app.navigate_history(-1, &ctx);
        assert_eq!(app.history_pos, Some(0));
        assert!(
            Arc::ptr_eq(&app.screen.image, &first_visit),
            "来回切换必须命中解码缓存，A 的两次回放是同一份像素"
        );
    }

    /// 长图回放只允许整页标注：不能重选，也不能在旧底图上再次滚动拼接。
    #[test]
    fn tall_replay_rejects_reselect_and_a_second_scroll_capture() {
        let ctx = egui::Context::default();
        let mut app = app();
        app.enter_tall(
            Arc::new(RgbaImage::from_pixel(30, 200, Rgba([7, 8, 9, 255]))),
            (0, 0),
            1,
            StopReason::User,
        );
        let before = app.sel;

        app.reselect();
        assert!(app.tall.is_some(), "长图不能被重选切回普通选区");
        assert_eq!(app.phase, Phase::Annotate);
        assert_eq!(app.sel, before, "整体选区必须保持不变");

        app.start_scroll_capture(&ctx);
        assert!(app.scroll.is_none(), "长图底图不能再发起滚动截图");
        assert!(app.tall.is_some());
    }

    #[test]
    fn a_tiny_drag_does_not_become_an_annotation() {
        // 线宽很大时 `bounds()` 的差值必然大于 3px；必须用原始点集判断。
        let mut tiny = Shape::new(Tool::Rect, (10.0, 10.0), [0, 0, 0, 255], 20.0);
        tiny.points.push((11.0, 11.0));
        assert!(!draft_is_valid(&tiny), "1px 误拖不能生成标注");

        // 矩形/椭圆单方向拖拽画不出可见轮廓，也不能提交。
        let mut flat = Shape::new(Tool::Rect, (10.0, 10.0), [0, 0, 0, 255], 3.0);
        flat.points.push((40.0, 10.0));
        assert!(!draft_is_valid(&flat), "0 高度矩形不能提交");
        let mut flat_ellipse = Shape::new(Tool::Ellipse, (10.0, 10.0), [0, 0, 0, 255], 3.0);
        flat_ellipse.points.push((10.0, 60.0));
        assert!(!draft_is_valid(&flat_ellipse), "0 宽度椭圆不能提交");

        let mut real = Shape::new(Tool::Rect, (10.0, 10.0), [0, 0, 0, 255], 3.0);
        real.points.push((14.0, 14.0));
        assert!(draft_is_valid(&real));

        // 直线/箭头允许水平或垂直：可见性只看展开的那一轴。
        let mut horizontal_arrow = Shape::new(Tool::Arrow, (10.0, 20.0), [0, 0, 0, 255], 3.0);
        horizontal_arrow.points.push((110.0, 20.0));
        assert!(draft_is_valid(&horizontal_arrow), "水平箭头必须能提交");

        let mut vertical_arrow = Shape::new(Tool::Arrow, (20.0, 10.0), [0, 0, 0, 255], 3.0);
        vertical_arrow.points.push((20.0, 110.0));
        assert!(draft_is_valid(&vertical_arrow), "垂直箭头必须能提交");

        let mut horizontal_line = Shape::new(Tool::Line, (10.0, 20.0), [0, 0, 0, 255], 3.0);
        horizontal_line.points.push((110.0, 20.0));
        assert!(draft_is_valid(&horizontal_line), "水平直线必须能提交");

        // 画笔按落点计算，不要求包围盒超过阈值。
        let mut brush = Shape::new(Tool::Pencil, (10.0, 10.0), [0, 0, 0, 255], 3.0);
        brush.points.push((11.0, 10.0));
        assert!(draft_is_valid(&brush));
    }

    #[test]
    fn undo_during_a_shape_drag_commits_then_reverts_it() {
        let mut app = app();
        let mut shape = Shape::new(Tool::Rect, (20.0, 20.0), [0, 0, 0, 255], 3.0);
        shape.points.push((40.0, 40.0));
        let edit = app.annotations.push(shape.clone());
        app.history.record(Step::Annotation(edit));
        app.annotations.select_at((30.0, 30.0));

        // 模拟拖动中的预览：形状已被平移，但位移还没记入撤销栈。
        app.annotations.replace(0, shape.translated(5.0, 0.0));
        app.shape_drag = Some(ShapeDrag {
            index: 0,
            grab: (30.0, 30.0),
            original: shape.clone(),
        });

        app.undo();
        assert!(app.shape_drag.is_none(), "旧快照必须释放，否则下一帧会覆写");
        assert_eq!(
            app.annotations.shapes()[0].points,
            shape.points,
            "撤销后回到拖动前的位置"
        );
        assert!(app.history.can_redo(), "拖动本身要成为一步可撤销操作");

        app.redo();
        assert_eq!(app.annotations.shapes()[0].points[0].0, 25.0);
    }

    fn key_event_input(key: egui::Key, ctrl: bool, alt: bool, shift: bool) -> egui::RawInput {
        let modifiers = egui::Modifiers {
            ctrl,
            alt,
            shift,
            command: ctrl,
            ..Default::default()
        };
        egui::RawInput {
            modifiers,
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn ctrl_b_triggers_quick_save_and_copy_path_by_default() {
        let ctx = egui::Context::default();
        let mut app = app();
        let mut signals = FrameSignals::default();
        let _ = ctx.run(key_event_input(egui::Key::B, true, false, false), |ctx| {
            app.annotate_keys(ctx, &idle_input(), &mut signals);
        });
        assert_eq!(signals.finish, Some((Action::SavePath, true)));
    }

    #[test]
    fn quick_save_path_shortcut_honors_rebound_configuration_and_rejects_extra_modifiers() {
        let mut app = app();
        app.quick_save_path_hotkey = crate::hotkey::Hotkey::parse("Ctrl+Alt+B").unwrap();

        // 旧默认键不再触发，避免改绑后仍被 Ctrl+B 抢走。
        let ctx = egui::Context::default();
        let mut signals = FrameSignals::default();
        let _ = ctx.run(key_event_input(egui::Key::B, true, false, false), |ctx| {
            app.annotate_keys(ctx, &idle_input(), &mut signals);
        });
        assert!(signals.finish.is_none());

        // 配置的组合键触发。
        let ctx = egui::Context::default();
        let mut signals = FrameSignals::default();
        let _ = ctx.run(key_event_input(egui::Key::B, true, true, false), |ctx| {
            app.annotate_keys(ctx, &idle_input(), &mut signals);
        });
        assert_eq!(signals.finish, Some((Action::SavePath, true)));

        // 多按一个 Shift 不是同一个组合键。
        let ctx = egui::Context::default();
        let mut signals = FrameSignals::default();
        let _ = ctx.run(key_event_input(egui::Key::B, true, true, true), |ctx| {
            app.annotate_keys(ctx, &idle_input(), &mut signals);
        });
        assert!(signals.finish.is_none());
    }
}
