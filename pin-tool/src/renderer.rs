//! 渲染后端选择与 Windows 回退。
//!
//! 为什么需要：企业云桌面 / 没有 GPU 的 Windows 只提供 OpenGL 1.1
//! （`Microsoft GDI Generic`），而 egui_glow 要求 2.0+，截图覆盖层、贴图窗、
//! 首选项、OCR 结果窗都会在创建时失败：
//!
//! ```text
//! egui_glow requires opengl 2.0+. opengl version: 1.1.0
//! opengl renderer: GDI Generic
//! ```
//!
//! Windows 上还有 D3D12，并且系统自带 WARP 软件光栅器，所以额外编译一个
//! wgpu 后端作为回退：有 GPU 时走硬件，没有 GPU 时走 WARP，不再依赖 OpenGL。
//!
//! 选择顺序（`PIN_TOOL_RENDERER`）：
//! 1. 显式指定 `glow` / `wgpu`：直接采用；显式 `glow` 初始化失败时原样返回错误，
//!    不会静默改成 wgpu，也不会改写全局缓存；
//! 2. `auto`（默认）：先读 `runtime/renderer` 缓存；缓存由 daemon 启动时
//!    （开机自启或双击 `pin-toolw.exe`）用 WGL 预检写入，子进程不再重复探测；
//! 3. 缓存不存在（例如直接 `pin-tool.exe snip`）才在需要开窗时探测一次；
//! 4. `auto` 下预检/缓存都不可用时按 glow 处理，并保留“GL 初始化失败 → 换 wgpu
//!    重拉”的兜底，避免因为探测误判而完全打不开。
//!
//! 预检只创建 1×1 的隐藏窗口和临时 WGL 上下文读取 `GL_VERSION`，不创建 egui
//! painter，耗时约几十毫秒。预检只能证明版本号够，不能证明透明窗口配置和着色器
//! 编译一定成功；因此已经因真实失败落到 wgpu 的缓存不会被预检自动改回 glow。
//!
//! Linux 构建不启用 wgpu，保持原有行为。

#[cfg(windows)]
use std::path::PathBuf;
#[cfg(any(windows, target_os = "linux"))]
use std::sync::OnceLock;

/// 环境变量名；daemon 派生的子进程会继承它。
const ENV: &str = "PIN_TOOL_RENDERER";
/// 预检结果缓存文件名（放在 `runtime/` 下）。
#[cfg(windows)]
const CACHE_FILE: &str = "renderer";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Auto,
    Glow,
    Wgpu,
}

/// 读取**显式**选择；非法值按 `auto` 处理，避免拼写错误导致完全打不开界面。
pub fn mode() -> Mode {
    match std::env::var(ENV)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "glow" => Mode::Glow,
        "wgpu" => Mode::Wgpu,
        _ => Mode::Auto,
    }
}

#[cfg(windows)]
fn cache_path() -> PathBuf {
    crate::config::runtime_dir().join(CACHE_FILE)
}

/// 把缓存文本解析成后端；未知内容按“没有缓存”处理，避免半截写入把界面卡死。
#[cfg(windows)]
fn parse_cached(text: &str) -> Option<Mode> {
    match text.trim() {
        "wgpu" => Some(Mode::Wgpu),
        "glow" => Some(Mode::Glow),
        _ => None,
    }
}

#[cfg(windows)]
fn cached_mode() -> Option<Mode> {
    parse_cached(&std::fs::read_to_string(cache_path()).ok()?)
}

#[cfg(windows)]
fn write_cache(mode: Mode) {
    let path = cache_path();
    let text = match mode {
        Mode::Wgpu => "wgpu",
        _ => "glow",
    };
    // 原子替换：其它进程可能正在读缓存，不能让它看到空文件或半截内容。
    if let Err(err) = crate::fsutil::write_atomic(&path, text.as_bytes()) {
        crate::debug_log!("renderer: 写入缓存失败 {err:#}");
    }
}

/// 进程内解析过的后端。
///
/// 为什么缓存：贴图窗每帧会多次询问 `supports_transparent_windows()` / `pin_pad()`，
/// 每次都读 `runtime/renderer` 纯属浪费；缓存缺失且写入失败时还会每帧重复做 WGL
/// 预检（建窗口 + GL 上下文），代价远高于一次文件读。env 在进程生命周期内不会变，
/// 缓存也只会在“本进程写它”或别的进程预检时变；前者写的就是这里要返回的值，
/// 后者不值得打断正在运行的窗口，因此一次解析、整个进程复用。
#[cfg(windows)]
static EFFECTIVE_MODE: OnceLock<Mode> = OnceLock::new();

/// Linux/X11 是否有合成器（`_NET_WM_CM_S0` 有属主）。
///
/// 没有合成器时 ARGB 窗口的透明区域会直接露出黑色底，贴图四周 6pt 留白就变成
/// 一圈粗黑边；Deepin/虚拟机里常见 kwin `[Compositing] Enabled=false`。有则
/// 保留阴影与透明洞，没有则回退到不透明 2pt 细边（见 `pin_pad`）。
/// 结果在单进程内缓存：DISPLAY/合成器状态不会在窗口生命周期内反复变化。
#[cfg(target_os = "linux")]
static LINUX_TRANSPARENT: OnceLock<bool> = OnceLock::new();

#[cfg(target_os = "linux")]
fn x11_compositor_active() -> Option<bool> {
    use x11rb::protocol::xproto::ConnectionExt as _;
    let (conn, _) = x11rb::connect(None).ok()?;
    let atom = conn
        .intern_atom(false, b"_NET_WM_CM_S0")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let owner = conn.get_selection_owner(atom).ok()?.reply().ok()?.owner;
    Some(owner != x11rb::NONE)
}

/// 旧 Xorg 的身份信息（仅在没有显式设置 `PIN_TOOL_EGL_FIRST` 时自动探测）。
#[cfg(target_os = "linux")]
struct OldXorg {
    vendor: String,
    release: u32,
}

/// 查询 X server 是否是缺少 GLX ContextTag 修复的旧 Xorg（UOS/Deepin 20）。
#[cfg(target_os = "linux")]
fn x11_old_xorg() -> Option<OldXorg> {
    if std::env::var_os("DISPLAY").is_none() {
        return None;
    }
    use x11rb::connection::Connection as _;
    let (conn, _) = x11rb::connect(None).ok()?;
    let setup = conn.setup();
    let vendor = String::from_utf8_lossy(&setup.vendor).into_owned();
    // Xorg 21.1 起 release_number >= 12101000；1.20.x（UOS/Deepin 20）< 12100000。
    let old =
        vendor.contains("X.Org") && setup.release_number > 0 && setup.release_number < 12100000;
    old.then(|| OldXorg {
        vendor,
        release: setup.release_number,
    })
}

/// 与 `vendor/glutin-winit` 对 `PIN_TOOL_EGL_FIRST` 的解析保持一致。
#[cfg(target_os = "linux")]
fn egl_first_env_on() -> Option<bool> {
    std::env::var("PIN_TOOL_EGL_FIRST")
        .ok()
        .map(|value| !matches!(value.as_str(), "0" | "false" | "off"))
}

/// 是否允许贴图/菜单使用透明窗口（Linux 纯函数，便于单测）。
///
/// 关键约束：glutin 的 EGL-on-X11 后端没有透明的 EGL visual，`with_transparency(true)`
/// 会把配置按 XRender alphaMask 全部过滤掉；在 UOS 20（Xorg 1.20.4 + Mesa 19.2.6
/// llvmpipe）上 eframe 的 picker 拿到空迭代器后直接 panic
/// （`failed to find a matching configuration for creating glutin config`）。
/// 旧 Xorg 为了避开 GLXBadContextTag 又会自动切到 EGL，所以此时必须和不支持
/// 透明合成的环境一样退回不透明 2pt 细边；否则 F1 截图正常、F3 贴图进程秒崩。
///
/// 原生 Wayland / XWayland 有合成器提供 ARGB 透明，不启用这条限制。
#[cfg(target_os = "linux")]
fn linux_transparent_decision(
    wayland_or_xwayland: bool,
    egl_first: bool,
    compositor: Option<bool>,
) -> bool {
    if wayland_or_xwayland {
        return true;
    }
    if egl_first {
        return false;
    }
    // 查询失败时保守保持旧行为（透明），避免因临时 X 连接错误改变外观。
    compositor.unwrap_or(true)
}

#[cfg(target_os = "linux")]
fn linux_transparent_supported() -> bool {
    *LINUX_TRANSPARENT.get_or_init(|| {
        // 原生 Wayland 与 Wayland 会话下的 XWayland 都由合成器提供透明；
        // `PIN_TOOL_XWAYLAND` 由贴图启动器在剥掉 WAYLAND_DISPLAY 前打标，
        // 否则子进程看起来像纯 X11，会误判 `_NET_WM_CM_S0` 不存在。
        let wayland_or_xwayland =
            crate::platform::is_wayland() || std::env::var_os("PIN_TOOL_XWAYLAND").is_some();
        if wayland_or_xwayland {
            crate::debug_log!("renderer: transparent_windows=true (wayland/xwayland)");
            return true;
        }
        // configure_linux_gl_preference 在 run_native 里才执行，而贴图窗口在构建
        // ViewportBuilder 时更早就询问透明能力；因此这里要能独立判断旧 Xorg。
        let egl_first = egl_first_env_on().unwrap_or_else(|| x11_old_xorg().is_some());
        let compositor = if egl_first {
            None
        } else {
            x11_compositor_active()
        };
        let supported = linux_transparent_decision(false, egl_first, compositor);
        crate::debug_log!(
            "renderer: transparent_windows={} (egl_first={} compositor={:?})",
            supported,
            egl_first,
            compositor
        );
        supported
    })
}

/// 当前进程是否是截图覆盖层。
///
/// `run_native` 被截图、贴图、首选项、OCR 四个窗口共用，但只有截图覆盖层才有
/// `snip-active` 语义。若在贴图/首选项窗口重拉时也写这个标记，贴图进程会误以为
/// 有截图正在进行而把自己隐藏起来；而在截图重拉时提前写标记正是 DMN-3 的修复。
/// 由 `commands::snip::run` 在调用 `run_native` 前显式标记，避免靠 argv 猜子命令
/// （`--save ./snip` 这类参数会造成误判）。
static SNIP_OVERLAY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 标记本进程即将打开截图覆盖层；只影响 Windows 的 glow → wgpu 重拉路径。
pub(crate) fn mark_snip_overlay() {
    SNIP_OVERLAY.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// 当前实际使用的后端。
///
/// `auto` 优先读缓存（daemon 预检写入）；没有缓存时才现场探测一次。
#[cfg(windows)]
fn effective_mode() -> Mode {
    *EFFECTIVE_MODE.get_or_init(resolve_mode)
}

#[cfg(windows)]
fn resolve_mode() -> Mode {
    let selected = mode();
    if selected != Mode::Auto {
        return selected;
    }
    if let Some(cached) = cached_mode() {
        return cached;
    }
    if let Some(supported) = probe_gl_supported() {
        let chosen = if supported { Mode::Glow } else { Mode::Wgpu };
        write_cache(chosen);
        crate::debug_log!("renderer: 现场预检 OpenGL≥2.0={supported}，使用 {chosen:?}");
        return chosen;
    }
    // 探测失败：按 glow 处理，仍然保留失败回退。
    crate::debug_log!("renderer: 现场预检失败，按 glow 处理并保留失败回退");
    Mode::Glow
}

/// daemon 启动（开机自启 / 双击 `pin-toolw.exe`）时预检并写缓存。
///
/// 这样后续派生的截图/贴图/首选项进程直接读缓存，不必每个进程都先失败一次。
pub fn preflight() {
    // 非 Windows 没有 wgpu 回退，不需要预检；仍读一次 mode()，让“显式指定
    // 后端”的语义在这条路径上保持一致（当前无副作用）。
    let auto = mode() == Mode::Auto;
    #[cfg(not(windows))]
    let _ = auto;
    #[cfg(windows)]
    if auto {
        match probe_gl_supported() {
            Some(supported) => {
                // 已经落到 wgpu 的缓存可能来自一次真实的 egui_glow 初始化失败，而
                // 预检只能证明 `GL_VERSION` 够用（透明窗口配置、着色器编译都可能仍然
                // 失败）。只在缓存缺失或缓存为 glow 时写入，避免每次 daemon 启动都
                // 改回 glow、让第一个窗口重新失败一次。要重新尝试 glow 时删除
                // `runtime/renderer` 或显式设置 `PIN_TOOL_RENDERER=glow`。
                if cached_mode() == Some(Mode::Wgpu) {
                    crate::debug_log!(
                        "renderer: 预检 OpenGL≥2.0={supported}，保留已落地的 wgpu 缓存"
                    );
                    return;
                }
                let chosen = if supported { Mode::Glow } else { Mode::Wgpu };
                write_cache(chosen);
                crate::debug_log!("renderer: 启动预检 OpenGL≥2.0={supported}，使用 {chosen:?}");
            }
            None => {
                crate::debug_log!("renderer: 启动预检失败，保留 runtime/renderer 现有缓存");
            }
        }
    }
}

/// 当前后端能否提供逐像素透明窗口。
///
/// wgpu 的 DX12 交换链在 `wgpu-hal` 里只报告 `CompositeAlphaMode::Opaque`，
/// `egui-wgpu` 会把 `with_transparent(true)` 降级为不透明合成（并打一条警告）。
/// 贴图窗四周有留白，降级后会直接露出底色；与其留一圈黑边，不如在这些窗口里
/// 关掉透明、自己铺一层深色底，并把留白缩到 1.5pt。
pub fn supports_transparent_windows() -> bool {
    #[cfg(windows)]
    {
        effective_mode() != Mode::Wgpu
    }
    #[cfg(target_os = "linux")]
    {
        linux_transparent_supported()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        true
    }
}

/// 构造 `NativeOptions`，并把 renderer 显式写死。
///
/// eframe 在同时启用 `glow` + `wgpu` 时，`Renderer::default()` 返回的是 `Wgpu`。
/// 我们的默认策略是“能 glow 就 glow、失败再回退”，所以不能吃默认值。
pub fn native_options(viewport: egui::ViewportBuilder) -> eframe::NativeOptions {
    // 窗口级图标：贴图窗口不进任务栏，但首选项/OCR/截图覆盖层在 Alt-Tab 里
    // 会用到它；exe 里的图标（build.rs）只负责资源管理器与任务栏的进程图标。
    let viewport = viewport.with_icon(crate::brand::window_icon(64));
    let mut options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    apply_common(&mut options);
    options
}

/// 截图覆盖层 / 贴图窗口用的选项：一次性窗口，不需要窗口图标与持久化状态。
///
/// 这两类窗口的位置、尺寸都由程序显式管理（贴图按图片像素、覆盖层按虚拟屏），
/// 持久化反而会引入额外的读写；窗口图标对无任务栏/全屏窗口也没有意义。
/// 省掉 `brand::window_icon` 的 PNG 解码 + Lanczos（实测约 8ms）与持久化 I/O。
pub fn native_options_transient(viewport: egui::ViewportBuilder) -> eframe::NativeOptions {
    let mut options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    options.persist_window = false;
    apply_common(&mut options);
    options
}

/// 所有窗口共用的后端选择与调试开关。
fn apply_common(options: &mut eframe::NativeOptions) {
    // `PIN_TOOL_NO_VSYNC=1` 仅用于延迟实验：静态覆盖层/贴图不需要等垂直同步。
    options.vsync = !crate::config::env_flag("NO_VSYNC");
    #[cfg(windows)]
    {
        options.renderer = match effective_mode() {
            Mode::Wgpu => eframe::Renderer::Wgpu,
            _ => eframe::Renderer::Glow,
        };
    }
    #[cfg(not(windows))]
    {
        let _ = options;
    }
}

/// Linux 上检测是否需要绕开旧 Xorg 的 GLX 缺陷。
///
/// UOS 20（Xorg 1.20.4）的 GLX 实现缺少 2021 年的 ContextTag 修复；glutin/winit
/// 在直接渲染的 llvmpipe 上下文上会收到 GLXBadContextTag，并在 XMapRaised 处
/// 直接 panic。判定为旧 Xorg 时设置 `PIN_TOOL_EGL_FIRST=1`，让本地补丁版
/// glutin-winit 优先使用 EGL；新系统保持默认 GLX-first。
#[cfg(target_os = "linux")]
fn configure_linux_gl_preference() {
    if std::env::var_os("PIN_TOOL_EGL_FIRST").is_some() || crate::platform::is_wayland() {
        return;
    }
    if let Some(old) = x11_old_xorg() {
        std::env::set_var("PIN_TOOL_EGL_FIRST", "1");
        crate::debug_log!(
            "renderer: 检测到旧 Xorg（vendor={} release={}），优先使用 EGL",
            old.vendor,
            old.release
        );
    }
}

/// 四个 eframe 窗口共用的入口。
///
/// Windows 上捕获 glow 初始化失败（GL 1.1 / 没有 glutin config），把缓存改成
/// wgpu，并带着 `PIN_TOOL_RENDERER=wgpu` 重新启动；其他错误原样返回，避免把
/// “图片加载失败”这类问题也当成后端问题。
///
/// 只有 `auto` 会回退：显式 `PIN_TOOL_RENDERER=glow` 是用户的明确选择，失败时
/// 原样返回错误，既不偷偷换后端，也不把全局缓存改成 wgpu。
pub fn run_native(
    title: &str,
    options: eframe::NativeOptions,
    app: eframe::AppCreator<'_>,
) -> eframe::Result<()> {
    #[cfg(target_os = "linux")]
    configure_linux_gl_preference();
    let app = wrap_logging(app);
    let result = eframe::run_native(title, options, app);

    #[cfg(windows)]
    if let Err(err) = &result {
        if mode() == Mode::Auto && effective_mode() == Mode::Glow && is_gl_init_failure(err) {
            // 预检误判（例如探测能建上下文但 egui 的着色器仍失败）时，
            // 记住这次失败，后续进程直接走 wgpu。
            write_cache(Mode::Wgpu);
            crate::debug_log!("renderer: glow 初始化失败（{err}），改用 wgpu 重新启动");
            relaunch_with_wgpu();
        }
    }

    result
}

fn wrap_logging<'a>(app: eframe::AppCreator<'a>) -> eframe::AppCreator<'a> {
    Box::new(move |cc| {
        log_adapter(cc);
        app(cc)
    })
}

/// 把实际使用的 wgpu 适配器写进 `--debug` 日志。
///
/// 云桌面上“有没有落到 WARP”是排障关键信息，不能只靠猜：
/// `adapter=Microsoft Basic Render Driver` 就说明在用 CPU 软件光栅。
fn log_adapter(cc: &eframe::CreationContext<'_>) {
    #[cfg(windows)]
    if let Some(render_state) = &cc.wgpu_render_state {
        let info = render_state.adapter.get_info();
        crate::debug_log!(
            "renderer: wgpu backend={:?} adapter={} device_type={:?}",
            info.backend,
            info.name,
            info.device_type
        );
    }
    #[cfg(not(windows))]
    let _ = cc;
}

/// 只把渲染后端相关的错误归为可回退：
///
/// - `OpenGL`：egui_glow 的 painter / 着色器创建失败（GL 1.1、编译失败等）；
/// - `Glutin` / `NoGlutinConfigs`：窗口、像素格式或 GL framebuffer config 选择失败。
///
/// 其它错误（图片加载、应用初始化）原样返回，避免把业务问题误判成后端问题。
#[cfg(windows)]
fn is_gl_init_failure(err: &eframe::Error) -> bool {
    matches!(
        err,
        eframe::Error::OpenGL(_) | eframe::Error::Glutin(_) | eframe::Error::NoGlutinConfigs(..)
    )
}

/// 带 `PIN_TOOL_RENDERER=wgpu` 重新执行当前 exe，沿用原始参数，然后以子进程的
/// 退出码结束。子进程不会再触发回退（env 已经是 wgpu）。
#[cfg(windows)]
fn relaunch_with_wgpu() -> ! {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(err) => {
            eprintln!("pin-tool: 无法定位当前可执行文件，不能改用 wgpu: {err:#}");
            crate::debug_log!("renderer: current_exe 失败 {err:#}");
            std::process::exit(1);
        }
    };
    let mut child = match std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .env(ENV, "wgpu")
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            // 旧进程已经放弃原来的 glow 错误；这里至少把重拉失败写出来，
            // 否则用户只会看到一个没有任何提示的退出。
            eprintln!("pin-tool: 以 wgpu 重新启动失败: {err:#}");
            crate::debug_log!("renderer: 以 wgpu 重新启动失败 {err:#}");
            std::process::exit(1);
        }
    };

    // 尽早把 `snip-active` 指向子进程：父进程已经建好 `snip_control` 事件，
    // 但窗口和 `egui` 主循环在子进程里，父进程不会消费 raise/pin。若等子进程
    // 进入覆盖层才写标记，daemon 会在这段窗口里把 F1/F3 发给父进程，命令写入
    // 成功却无人处理（DMN-3）。子进程启动后会用自己的 pid 再写一次（相同值）。
    let pid = child.id();
    crate::debug_log!("renderer: 已启动 wgpu 重拉子进程 pid={pid}");
    // 只对截图覆盖层认领：贴图/首选项/OCR 的重拉不该让贴图进程误以为在截图。
    let adopted = if SNIP_OVERLAY.load(std::sync::atomic::Ordering::Relaxed) {
        let guard = crate::runtime::SnipActive::adopt(pid);
        if guard.is_none() {
            // 写盘失败不能 panic：重拉本身仍然有效，只是 daemon 要等子进程自己
            // 写标记，期间的 F1/F3 仍可能落到父进程（DMN-3 的旧窗口）。
            crate::debug_log!(
                "renderer: 无法提前认领 snip-active（pid={pid}），等待子进程自行写入"
            );
        }
        guard
    } else {
        None
    };

    let status = child.wait();
    // 父进程等到子进程退出才继续；此时按「内容等于 pid」删除标记不会误伤
    // 另一场截图。显式 drop 是为了让这条归属规则在 wait 之后立刻生效
    // （`process::exit` 本身不跑析构）。
    drop(adopted);
    match status {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(err) => {
            eprintln!("pin-tool: 等待 wgpu 子进程失败: {err:#}");
            crate::debug_log!("renderer: 等待 wgpu 子进程失败 {err:#}");
            std::process::exit(1);
        }
    }
}

/// 用 WGL 建一个 1×1 隐藏窗口和临时上下文，读 `GL_VERSION` 判断是否 ≥ 2.0。
///
/// 返回 `None` 表示探测本身失败（没有窗口站、CreateWindow 失败、pixel format
/// 或 WGL 上下文创建失败等），调用方应回退到“按 glow 处理 + 失败再换 wgpu”，
/// 不要把探测失败当成“没有 GL”。
#[cfg(windows)]
fn probe_gl_supported() -> Option<bool> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Gdi::{GetDC, ReleaseDC};
    use windows_sys::Win32::Graphics::OpenGL::{
        glGetString, wglCreateContext, wglDeleteContext, wglMakeCurrent, ChoosePixelFormat,
        SetPixelFormat, PFD_DRAW_TO_WINDOW, PFD_SUPPORT_OPENGL, PFD_TYPE_RGBA,
        PIXELFORMATDESCRIPTOR,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_POPUP};

    let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
    unsafe {
        let hwnd: HWND = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            1,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        if hwnd.is_null() {
            crate::debug_log!("renderer: 预检创建隐藏窗口失败");
            return None;
        }

        let hdc = GetDC(hwnd);
        if hdc.is_null() {
            crate::debug_log!("renderer: 预检 GetDC 失败");
            DestroyWindow(hwnd);
            return None;
        }

        let mut pfd: PIXELFORMATDESCRIPTOR = std::mem::zeroed();
        pfd.nSize = std::mem::size_of::<PIXELFORMATDESCRIPTOR>() as u16;
        pfd.nVersion = 1;
        pfd.dwFlags = PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL;
        pfd.iPixelType = PFD_TYPE_RGBA;
        pfd.cColorBits = 32;

        let mut supported = None;
        let format = ChoosePixelFormat(hdc, &pfd);
        if format != 0 && SetPixelFormat(hdc, format, &pfd) != 0 {
            let ctx = wglCreateContext(hdc);
            if !ctx.is_null() {
                if wglMakeCurrent(hdc, ctx) != 0 {
                    let version = glGetString(0x1F02); // GL_VERSION
                    if !version.is_null() {
                        let text = std::ffi::CStr::from_ptr(version as *const i8)
                            .to_string_lossy()
                            .into_owned();
                        let major = text
                            .split('.')
                            .next()
                            .and_then(|v| v.parse::<u32>().ok())
                            .unwrap_or(1);
                        crate::debug_log!("renderer: 探测到 OpenGL {text}");
                        supported = Some(major >= 2);
                    }
                    wglMakeCurrent(hdc, std::ptr::null_mut());
                }
                wglDeleteContext(ctx);
            }
        }
        ReleaseDC(hwnd, hdc);
        DestroyWindow(hwnd);
        if supported.is_none() {
            crate::debug_log!(
                "renderer: 预检未取得 GL_VERSION（pixel format={format}，WGL 上下文创建/切换失败）"
            );
        }
        supported
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn cache_text_parses_known_modes_and_ignores_garbage() {
        assert_eq!(parse_cached("wgpu\n"), Some(Mode::Wgpu));
        assert_eq!(parse_cached(" glow "), Some(Mode::Glow));
        // 半截写入 / 未来新增值 / 空文件都按“没有缓存”处理，交给现场预检。
        assert_eq!(parse_cached(""), None);
        assert_eq!(parse_cached("wgp"), None);
        assert_eq!(parse_cached("auto"), None);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;

    #[test]
    fn linux_transparent_requires_glx_or_wayland_compositor() {
        // UOS 20 旧 Xorg：为避免 GLXBadContextTag 自动切 EGL，EGL-on-X11 无法
        // 选择透明 glutin 配置，即使有合成器也必须退回不透明细边（否则 F3 贴图 panic）。
        assert!(!linux_transparent_decision(false, true, Some(true)));
        assert!(!linux_transparent_decision(false, true, None));
        // 新版 Xorg / 默认 GLX-first：有合成器才允许透明。
        assert!(linux_transparent_decision(false, false, Some(true)));
        assert!(!linux_transparent_decision(false, false, Some(false)));
        // 查询失败保留旧行为，避免临时 X 连接错误改变外观。
        assert!(linux_transparent_decision(false, false, None));
        // Wayland/XWayland 的透明由合成器提供，不受 X11 EGL 限制。
        assert!(linux_transparent_decision(true, true, Some(false)));
    }
}
