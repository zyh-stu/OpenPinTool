//! `snip` 子命令：抓屏 → 覆盖层 → 按输出计划执行 → 写历史。

use anyhow::{bail, Context, Result};
use std::path::PathBuf;

use super::pin::{fit_zoom, spawn_pin_at_zoom};
use crate::capture;
use crate::cli::Output;
use crate::config;
use crate::fsutil;
use crate::history;
use crate::runtime;
use crate::snip::{self, Action};

/// 解析输出列表与「回车默认动作」。
///
/// CLI `-o` 为空时回落到配置默认值；`--save` 隐含 QuickSave。
fn resolve_outputs(
    cfg: &config::Config,
    output: Vec<Output>,
    save: Option<&PathBuf>,
) -> (Vec<Output>, Action) {
    let outputs = if output.is_empty() {
        if save.is_some() {
            vec![Output::QuickSave]
        } else {
            vec![Output::parse(&cfg.default_output)]
        }
    } else {
        output
    };
    // 回车确认时用哪种动作：取输出列表里第一个有对应动作的项。
    let default_action = outputs
        .first()
        .map(|mode| match mode {
            Output::Clipboard => Action::Copy,
            Output::QuickSave => Action::Save,
            Output::Pin => Action::Pin,
        })
        .unwrap_or(Action::Copy);
    (outputs, default_action)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run(
    full: bool,
    area: Option<Vec<i32>>,
    size: Option<Vec<i32>>,
    delay: f32,
    last: bool,
    output: Vec<Output>,
    save: Option<PathBuf>,
) -> Result<()> {
    // 先装信号处理，再进入延时/抓屏；详见 runtime::install_snip_signals 的注释。
    runtime::install_snip_signals();
    crate::debug_log!(
        "snip: run start wayland={} daemon={} debug={} full={} area={:?} size={:?} delay={}",
        crate::platform::is_wayland(),
        std::env::var("PIN_TOOL_DAEMON").ok().as_deref() == Some("1"),
        config::debug_enabled(),
        full,
        area,
        size,
        delay
    );
    // 必须在本进程显示覆盖层之前记录，缩成 1×1 后才能把焦点还给目标窗口。
    let foreground = crate::platform::foreground_window();
    let started = std::time::Instant::now();

    let cfg = config::load();
    let history_started = std::time::Instant::now();
    let history = history::History::open(cfg.history_dir.clone());
    let history_replays = history.replay_entries();
    let history_loop = cfg.history_loop_areas;
    let last_area = history.last_area().cloned();
    crate::debug_log!(
        "timing: history load={}ms ({} replayable / {} areas)",
        history_started.elapsed().as_millis(),
        history_replays.len(),
        history.areas().len()
    );
    if config::debug_enabled() {
        eprintln!(
            "history: {} replayable / {} areas, last={}",
            history_replays.len(),
            history.areas().len(),
            last_area.is_some()
        );
    }
    let (outputs, default_action) = resolve_outputs(&cfg, output, save.as_ref());
    let (quick_save_path_hotkey, hotkey_warning) = crate::hotkey::resolve_quick_save_path_hotkey(
        &cfg.quick_save_path_hotkey,
        &cfg.snip_hotkey,
        &cfg.paste_hotkey,
    );
    if let Some(warning) = hotkey_warning {
        eprintln!("pin-tool: {warning}");
        crate::debug_log!("snip: {warning}");
    }

    // 覆盖层在自己的闭包里创建，结果通过通道回传：比「Arc<Mutex<Option<…>>>」
    // 嵌套四层更好读，也不需要区分「窗口没创建」和「创建了但没有结果」。
    let (outcome_tx, outcome_rx) = std::sync::mpsc::channel();

    #[cfg(target_os = "linux")]
    let wayland = crate::platform::is_wayland();
    #[cfg(not(target_os = "linux"))]
    let wayland = false;

    if delay > 0.0 {
        // `Duration::from_secs_f32` 对 NaN/∞/溢出会 panic；CLI 输入错误必须变成
        // 可读错误，而不是让进程以 101 崩溃（复核实跑 `--delay inf` 复现）。
        std::thread::sleep(delay_duration(delay)?);
    }

    let capture = start_capture(started)?;
    let (vx, vy, vw, vh) = overlay_geometry(&capture);
    crate::debug_log!(
        "snip: capture ready origin={:?} geometry=({vx},{vy},{vw},{vh})",
        capture_origin(&capture)
    );

    let viewport = build_viewport(wayland, (vx, vy, vw, vh), capture_is_pending(&capture));
    let options = crate::renderer::native_options_transient(viewport);
    // 告诉 renderer 本进程是截图覆盖层：Windows glow 失败重拉时要提前把
    // `snip-active` 指向新进程，否则 daemon 会把 F1/F3 发给不再消费事件的父进程
    // （DMN-3）。必须在 `run_native` 之前标记，重拉发生在它内部。
    crate::renderer::mark_snip_overlay();
    crate::renderer::run_native(
        "pin-tool",
        options,
        Box::new(move |cc| {
            let app = build_overlay(
                cc,
                capture,
                foreground,
                history_replays,
                history_loop,
                default_action,
                quick_save_path_hotkey,
                started,
                last_area,
                full,
                area,
                size,
                last,
            )?;
            let _ = outcome_tx.send(app.outcome());
            Ok(Box::new(app))
        }),
    )
    .map_err(|err| {
        crate::debug_log!("snip: eframe run_native failed: {err}");
        anyhow::anyhow!("overlay failed: {err}")
    })?;
    crate::debug_log!("snip: event loop returned");

    // 覆盖层在 Wayland 上无法被 F1 唤回时走这条路径：用专用退出码告诉 daemon
    // 「不要当成正常取消，请重新抓一次当前屏幕」。必须放在读取 outcome 之前，
    // 此时窗口已经关闭，进程只需立刻退出。
    if runtime::take_snip_restart() {
        crate::debug_log!(
            "snip: 覆盖层请求 daemon 重新截图（exit {}）",
            runtime::SNIP_RESTART_EXIT
        );
        std::process::exit(runtime::SNIP_RESTART_EXIT);
    }

    let outcome = outcome_rx
        .try_recv()
        .ok()
        .and_then(|slot| slot.lock().unwrap().take());
    let Some(outcome) = outcome else {
        return Ok(());
    };
    finish_outcome(&cfg, save, &outputs, outcome)
}

/// 预启动 worker：阻塞在 stdin，读到 `go` 后执行一次默认截图。
///
/// 只由守护进程调用。stdin 由 daemon 用管道创建；daemon 退出/被杀时管道关闭，
/// `read_line` 返回 0，worker 静默退出，不会留在后台。stdin 读失败（例如 GUI
/// 子系统没有有效句柄）时同样安静退出，daemon 会回退到直接 spawn。
pub(crate) fn run_worker() -> Result<()> {
    use std::io::BufRead;

    crate::debug_log!("snip worker: waiting for go");
    let mut line = String::new();
    let read = match std::io::stdin().lock().read_line(&mut line) {
        Ok(read) => read,
        Err(err) => {
            crate::debug_log!("snip worker: stdin 读取失败，退出: {err}");
            return Ok(());
        }
    };
    if read == 0 || !worker_is_go(&line) {
        crate::debug_log!("snip worker: stdin 在 go 之前关闭（{read} 字节），退出");
        return Ok(());
    }
    crate::debug_log!("snip worker: go received");
    run(false, None, None, 0.0, false, Vec::new(), None)
}

/// worker 只接受精确的 `go`（忽略行尾空白）；抽成纯函数便于单测。
fn worker_is_go(line: &str) -> bool {
    line.trim() == "go"
}

/// 平台无关的视口：全屏（Wayland）或按显示器几何定位；抓屏未完成时先隐藏/移出屏幕。
fn build_viewport(
    wayland: bool,
    geometry: (f32, f32, f32, f32),
    offscreen: bool,
) -> eframe::egui::ViewportBuilder {
    let (vx, vy, vw, vh) = geometry;
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_decorations(false)
        .with_always_on_top()
        .with_title("Pin Tool");
    if wayland {
        // Wayland 忽略客户端定位：请求全屏，并按真实 surface 反推像素映射。
        viewport = viewport.with_fullscreen(true);
    } else if offscreen {
        // 抓屏线程还在跑：先把窗口放到屏幕外。这样既不会被抓进底图，
        // 也不会让用户看到首帧渲染前的空白；抓屏完成后再移到真实位置。
        // 20_000pt 足够让 4K/多屏布局也完全离开可见区域。
        viewport = viewport
            .with_position([vx - 20_000.0, vy - 20_000.0])
            .with_inner_size([vw, vh])
            .with_resizable(false);
    } else {
        viewport = viewport
            .with_position([vx, vy])
            .with_inner_size([vw, vh])
            .with_resizable(false);
    }
    if offscreen {
        // 抓屏线程还在跑：先隐藏窗口，避免把自己抓进底图。
        viewport = viewport.with_visible(false);
    }
    viewport
}

/// 覆盖层创建闭包的主体：等待抓屏、校正缩放、组装 `SnipApp`。
///
/// 从 `run` 里搬出来是为了让平台分支收敛到 `resolve_capture` / 平台小函数，
/// `run` 只保留编排。
#[allow(clippy::too_many_arguments)]
fn build_overlay(
    cc: &eframe::CreationContext<'_>,
    capture: CaptureInputs,
    foreground: Option<crate::platform::Foreground>,
    history_replays: Vec<history::ReplayEntry>,
    history_loop: bool,
    default_action: Action,
    quick_save_path_hotkey: crate::hotkey::Hotkey,
    started: std::time::Instant,
    last_area: Option<history::Area>,
    full: bool,
    area: Option<Vec<i32>>,
    size: Option<Vec<i32>>,
    last: bool,
) -> std::io::Result<snip::SnipApp> {
    crate::debug_log!("snip: eframe creation closure entered");
    let (screen, capture_elapsed) = resolve_capture(capture)?;
    if let Some(elapsed) = capture_elapsed {
        if config::debug_enabled() {
            eprintln!(
                "timing: capture={}ms (since launch {}ms)",
                elapsed.as_millis(),
                started.elapsed().as_millis()
            );
        }
    }
    // GNOME 应用网格是 shell 的 UI 层，覆盖层会被它盖住。抓屏已经完成，
    // 这里再退出概览：底图保留应用网格，覆盖层立刻显示在工作区。
    crate::debug_log!("snip: hide_gnome_overview begin");
    crate::platform::hide_gnome_overview();
    crate::debug_log!("snip: hide_gnome_overview done");

    let pending_move: Option<(f32, f32, f32, f32)> = {
        #[cfg(windows)]
        {
            if capture_elapsed.is_some() {
                // 这里传**物理像素**几何，换算成逻辑点要等窗口自己的 ppp 可用时再做：
                // xcap 的 `scale_factor()` 偶尔在抓屏线程里返回 1.0（本机实测约 10%
                // 的会话），若拿它换算，窗口会被撑成大 2 倍、底图跟着放大。
                let (iw, ih) = (screen.image.width() as f32, screen.image.height() as f32);
                // 窗口此刻在屏幕外；先显示，让 eframe 正常渲染首帧（用户看不到）。
                // 真正的移动/缩放/聚焦由 `SnipApp` 在首帧画完后执行。
                cc.egui_ctx
                    .send_viewport_cmd(eframe::egui::ViewportCommand::Visible(true));
                cc.egui_ctx.request_repaint();
                crate::debug_log!(
                    "snip: pending move (physical px) origin=({}, {}) size={}x{} screen_scale={}",
                    screen.x,
                    screen.y,
                    iw,
                    ih,
                    screen.scale
                );
                Some((screen.x as f32, screen.y as f32, iw, ih))
            } else {
                None
            }
        }
        #[cfg(not(windows))]
        {
            None
        }
    };

    // 先抓屏，保证冻结画面里还能看到贴图；随后贴图会暂时取消“置顶”，
    // 让全屏的截图覆盖层真正位于最上层。
    crate::debug_log!("snip: creating SnipApp");
    let active = runtime::SnipActive::new();
    #[cfg(all(debug_assertions, windows))]
    let fixture_origin = (screen.x, screen.y);
    let preset = preset_for(
        &screen,
        full,
        area.as_deref(),
        size.as_deref(),
        last,
        last_area.as_ref(),
    );
    let mut app = snip::SnipApp::new(cc, screen)
        .with_history(history_replays, history_loop)
        .with_foreground(foreground)
        .with_default_action(default_action)
        .with_quick_save_path_hotkey(quick_save_path_hotkey)
        .with_launch_time(started)
        .with_pending_move(pending_move)
        .with_snip_active(active);
    if let Some(preset) = preset {
        app = app.with_preset(preset.area, preset.region.as_deref());
    }
    // 调试夹具：直接把一张长图灌进覆盖层，便于在真实会话接通前
    // 手工验收长图预览/标注；发布构建不包含这段。
    #[cfg(all(debug_assertions, windows))]
    if let Some(path) = config::env_value("SCROLL_FIXTURE") {
        match image::open(&path) {
            Ok(image) => {
                app.enter_tall(
                    std::sync::Arc::new(image.to_rgba8()),
                    fixture_origin,
                    1,
                    snip::StopReason::User,
                );
            }
            Err(err) => {
                eprintln!("pin-tool: 无法加载滚动截图夹具 {path}: {err}")
            }
        }
    }
    crate::debug_log!("snip: eframe creation closure done");
    Ok(app)
}

/// 覆盖层返回后的输出编排：OCR、输出计划、失败聚合与历史写入。
fn finish_outcome(
    cfg: &config::Config,
    save: Option<PathBuf>,
    outputs: &[Output],
    mut outcome: snip::Outcome,
) -> Result<()> {
    if outcome.action == Action::Cancel {
        return Ok(());
    }
    let finish_started = std::time::Instant::now();

    // OCR 是本项目扩展：不产出「输出」，把选区交给结果窗进程后立刻结束。
    // 仍然写历史——识别失败或想换个提示词重来时，可以按 `.` 回放这张图。
    if outcome.action == Action::Ocr {
        return finish_ocr_with(
            || record_history(cfg, &outcome),
            || crate::ocr::spawn_viewer(&outcome.image),
        );
    }

    // 工具栏「保存」按钮：覆盖层已先关闭，这里才弹系统保存对话框。
    // 选中路径后按 SaveAs 保存并写历史；取消则放弃本次截图（不保存、不写历史）；
    // 没有可用对话框时按 Ctrl+S 的默认逻辑落盘（保留 CLI --save/配置路径语义）。
    if outcome.action == Action::SaveAs && outcome.save_path.is_none() {
        let _ = std::fs::create_dir_all(&cfg.quick_save_dir);
        let default = crate::save_dialog::default_path(&cfg.quick_save_dir);
        crate::debug_log!("snip: open save dialog default={}", default.display());
        match crate::save_dialog::choose_save_path(&default) {
            crate::save_dialog::SavePathChoice::Picked(path) => {
                let path = crate::save_dialog::ensure_png_extension(path);
                crate::debug_log!("snip: save dialog picked {}", path.display());
                outcome.save_path = Some(path);
            }
            crate::save_dialog::SavePathChoice::Cancelled => {
                crate::debug_log!("snip: save dialog cancelled, discard screenshot");
                return Ok(());
            }
            crate::save_dialog::SavePathChoice::Unavailable => {
                crate::debug_log!("snip: save dialog unavailable, fallback to Quick Save");
            }
        }
    }

    // 工具栏按钮或快捷键是本次截图的显式选择，不能被 CLI `-o` 列表覆盖。
    let plan = plan_outputs(outcome.action, outcome.explicit, outputs);
    if plan.is_empty() {
        return Ok(());
    }

    let mut ok = 0usize;
    let mut failures: Vec<String> = Vec::new();
    let mut pin_path: Option<PathBuf> = None;
    // 快速保存并复制路径：只有 PNG 真正写成功才把路径放进剪贴板，
    // 所以记住本次实际保存到的路径，循环结束后再写文本剪贴板。
    let mut saved_path: Option<PathBuf> = None;
    let pin_zoom = fit_zoom(outcome.image.height(), outcome.screen_height_px);
    // 带洞/多块的选区：贴图进程据此把透明像素当成「减出来的洞」——
    // 默认填棋盘蒙板，右键可切成透明 + 鼠标穿透（见 pin/mod.rs）。
    let pin_hole_mask = outcome.region.is_some();
    // 导出计划与洞标记：确认棋盘贴图确实带 hole_mask。
    crate::debug_log!(
        "snip: finish action={:?} explicit={} region={} plan={plan:?} image={}x{}",
        outcome.action,
        outcome.explicit,
        pin_hole_mask,
        outcome.image.width(),
        outcome.image.height()
    );
    if plan.contains(&Output::Pin) {
        match fsutil::save_temp_raw(&outcome.image) {
            Ok(path) => pin_path = Some(path),
            Err(err) => failures.push(format!("贴图临时文件: {err:#}")),
        }
    }
    for mode in &plan {
        let result = match mode {
            Output::Clipboard => crate::clipboard::set_image(&outcome.image).inspect(|()| {
                println!(
                    "copied {}x{}",
                    outcome.image.width(),
                    outcome.image.height()
                );
            }),
            Output::QuickSave => {
                let path = quick_save_target(
                    outcome.action,
                    save.as_ref(),
                    outcome.save_path.as_ref(),
                    || cfg.quick_save_dir.join(capture::timestamp_name()),
                );
                fsutil::save_png(&outcome.image, &path).inspect(|()| {
                    saved_path = Some(path.clone());
                    println!("saved {}", path.display());
                })
            }
            Output::Pin => match &pin_path {
                Some(path) => {
                    let result = spawn_pin_at_zoom(
                        path,
                        (outcome.x, outcome.y),
                        true,
                        pin_zoom,
                        pin_hole_mask,
                    );
                    if result.is_err() {
                        // 贴图进程没起来，这张 `.pinraw` 再也不会被注册表/关闭栈
                        // 引用，只会一直留到 3 天 TTL。立刻删掉，避免缓存目录里
                        // 堆孤儿文件（PIN-10）；成功路径保持原样。
                        let _ = std::fs::remove_file(path);
                        pin_path = None;
                    }
                    result
                }
                // 临时文件失败时已经不计数，这里避免重复报错。
                None => continue,
            },
        };
        match result {
            Ok(()) => ok += 1,
            // 一项失败不能吞掉其他输出：贴图动作同时要写剪贴板，
            // 剪贴板不可用不应导致贴图也不发生。
            Err(err) => failures.push(format!("{mode:?}: {err:#}")),
        }
    }
    // `Action::SavePath` 的第二个输出：只有保存成功后才有路径可复制；
    // 保存失败时这里什么也不做，剪贴板保持原样。文本是 `@` 开头的绝对路径
    // 纯文本（避免 opencode 等把裸图片路径自动识别成附件）。
    if outcome.action == Action::SavePath {
        if let Some(path) = &saved_path {
            match fsutil::at_path_text(path)
                .and_then(|text| crate::clipboard::set_text(&text).map(|()| text))
            {
                Ok(text) => {
                    ok += 1;
                    println!("copied path {text}");
                }
                Err(err) => failures.push(format!("ClipboardPath: {err:#}")),
            }
        }
    }
    for failure in &failures {
        eprintln!("pin-tool: 输出失败：{failure}");
    }
    if ok == 0 {
        bail!("本次截图的所有输出都失败了");
    }
    crate::debug_log!(
        "timing: finish outputs={}ms",
        finish_started.elapsed().as_millis()
    );

    // 至少有一项输出成功后写历史；写失败不能回滚已经完成的复制/保存。
    let history_started = std::time::Instant::now();
    record_history(cfg, &outcome);
    crate::debug_log!(
        "timing: finish history={}ms total={}ms",
        history_started.elapsed().as_millis(),
        finish_started.elapsed().as_millis()
    );

    Ok(())
}

/// OCR 收尾必须先保存可回放底图，再尝试启动结果窗。
///
/// 结果窗启动失败不代表截图无效；先写历史可以保证用户还能按 `.` 回放，
/// 然后把启动错误原样上报。抽成回调编排是为了覆盖失败顺序而不真的拉起窗口。
fn finish_ocr_with(record: impl FnOnce(), spawn: impl FnOnce() -> Result<()>) -> Result<()> {
    record();
    spawn().context("无法启动 OCR 结果窗")
}

/// 当前平台的抓屏输入：Windows 可能已启动后台抓屏任务，其余平台总是同步抓好。
#[cfg(windows)]
struct CaptureInputs {
    screen: Option<capture::Screen>,
    job: Option<CaptureJob>,
}

#[cfg(not(windows))]
struct CaptureInputs {
    screen: Option<capture::Screen>,
}

#[cfg(windows)]
fn start_capture(_started: std::time::Instant) -> Result<CaptureInputs> {
    match start_capture_job() {
        Some(job) => Ok(CaptureInputs {
            screen: None,
            job: Some(job),
        }),
        None => Ok(CaptureInputs {
            screen: Some(capture::capture_all()?),
            job: None,
        }),
    }
}

#[cfg(not(windows))]
fn start_capture(started: std::time::Instant) -> Result<CaptureInputs> {
    let capture_started = std::time::Instant::now();
    let screen = capture::capture_all()?;
    if config::debug_enabled() {
        eprintln!(
            "timing: capture={}ms (since launch {}ms)",
            capture_started.elapsed().as_millis(),
            started.elapsed().as_millis()
        );
    }
    Ok(CaptureInputs {
        screen: Some(screen),
    })
}

/// 日志里的抓屏原点；后台抓屏尚未完成时没有。
fn capture_origin(capture: &CaptureInputs) -> Option<(i32, i32)> {
    capture.screen.as_ref().map(|screen| (screen.x, screen.y))
}

/// Windows 已经先把窗口建出来（隐藏）并同时抓屏，所以视口先用显示器几何；
/// 抓屏完成后 `build_overlay` 会再用实际图片尺寸校正一次。
#[cfg(windows)]
fn overlay_geometry(capture: &CaptureInputs) -> (f32, f32, f32, f32) {
    if let Some(screen) = &capture.screen {
        return logical_geometry(screen);
    }
    capture
        .job
        .as_ref()
        .map(|job| job.geometry)
        .unwrap_or((0.0, 0.0, 0.0, 0.0))
}

#[cfg(not(windows))]
fn overlay_geometry(capture: &CaptureInputs) -> (f32, f32, f32, f32) {
    capture
        .screen
        .as_ref()
        .map(logical_geometry)
        .unwrap_or((0.0, 0.0, 0.0, 0.0))
}

#[cfg(windows)]
fn capture_is_pending(capture: &CaptureInputs) -> bool {
    capture.job.is_some()
}

#[cfg(not(windows))]
fn capture_is_pending(_capture: &CaptureInputs) -> bool {
    false
}

#[cfg(windows)]
fn resolve_capture(
    capture: CaptureInputs,
) -> std::io::Result<(capture::Screen, Option<std::time::Duration>)> {
    let CaptureInputs { screen, job } = capture;
    if let Some(screen) = screen {
        return Ok((screen, None));
    }
    let Some(job) = job else {
        return Err(std::io::Error::other("抓屏任务与同步抓屏结果同时缺失"));
    };
    let geometry = job.geometry;
    let joined = job
        .handle
        .join()
        .map_err(|_| std::io::Error::other("抓屏线程异常退出"))?;
    let (mut screen, elapsed) = joined.map_err(|err| std::io::Error::other(format!("{err:#}")))?;
    // 抓屏线程报告的 scale 与显示器几何经常对不上（xcap 的
    // scale_factor() 在抓屏线程里偶发返回 1.0）。窗口尺寸不依赖
    // 它（由 SnipApp 用 ppp 反推），但预设选区/历史选区仍按
    // screen.scale 换算，所以这里按「图像物理像素 / 显示器逻辑尺寸」
    // 校正一次——这两个量来自两次独立测量，比单次 DPI 查询可靠。
    let derived = (screen.image.width() as f32 / geometry.2.max(1.0)).max(0.5);
    let mismatch = (derived - screen.scale).abs() > 0.05;
    if mismatch {
        screen.scale = derived;
    }
    crate::debug_log!(
        "snip: captured image={}x{} origin=({}, {}) geometry=({}, {}, {}, {}) derived_scale={:.2} {}",
        screen.image.width(),
        screen.image.height(),
        screen.x,
        screen.y,
        geometry.0,
        geometry.1,
        geometry.2,
        geometry.3,
        derived,
        if mismatch {
            "SCALE-MISMATCH (screen.scale corrected)"
        } else {
            "scale-consistent"
        }
    );
    Ok((screen, Some(elapsed)))
}

#[cfg(not(windows))]
fn resolve_capture(
    capture: CaptureInputs,
) -> std::io::Result<(capture::Screen, Option<std::time::Duration>)> {
    capture
        .screen
        .map(|screen| (screen, None))
        .ok_or_else(|| std::io::Error::other("抓屏结果缺失"))
}

/// 写截图历史。失败只提示，不影响已经完成的复制/保存/贴图。
///
/// 滚动长图也保存底图（`tall=true`）：它和普通截图一样参与 `,` / `.` 回放，
/// 回放时用长图视口浏览并直接进入标注。底图编码/落盘会让收尾多花一点时间，
/// 但这是回放滚动页面唯一可用的来源；`record_success` 仍会跳过旧版
/// `replayable=false` 记录。
fn record_history(cfg: &config::Config, outcome: &snip::Outcome) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let recorded = history::Area {
        x: outcome.image_x.max(0) as u32,
        y: outcome.image_y.max(0) as u32,
        w: outcome.image.width(),
        h: outcome.image.height(),
        // 画布尺寸取本次实际使用的底图（可能是回放的历史底图），
        // 而不是打开覆盖层之前抓到的屏幕尺寸。
        canvas_w: outcome.canvas.0,
        canvas_h: outcome.canvas.1,
        origin_x: outcome.base_origin.0,
        origin_y: outcome.base_origin.1,
        at: now,
        image: None,
        source: if outcome.scroll { "scroll" } else { "snip" }.to_string(),
        replayable: true,
        tall: outcome.scroll,
        // 形状只在不规则时才有值；纯矩形继续写 None，索引保持紧凑。
        region: outcome.region.clone(),
    };
    // 重新加载一次，避免长时间截图期间其他进程写入了历史而被旧索引覆盖。
    let mut store = history::History::open(cfg.history_dir.clone());
    let source = if outcome.scroll { "scroll" } else { "snip" };
    if let Err(err) =
        store.record_success(&outcome.base, recorded, source, outcome.base_image.clone())
    {
        eprintln!("pin-tool: 历史写入失败（截图结果已保留）: {err:#}");
    } else if let Some(bytes) = store.check_size_warning() {
        notify_history_size(bytes, &cfg.history_dir);
    }
}

/// 覆盖层启动时的预选区。
///
/// 为什么把 bbox 和形状放在一起：两者必须来自同一个来源。显式的
/// `--full / --area / --size` 永远是纯矩形；只有 `--last` 可能带历史形状，
/// 分开传参会出现「显式 area 的 bbox 被历史形状覆盖」这种错误。
#[derive(Debug, PartialEq)]
struct Preset {
    /// 选区 bbox（截图像素）。
    area: (f32, f32, f32, f32),
    /// 历史记录里的不规则形状（`[x, y, w, h]`）；纯矩形为 `None`。
    region: Option<Vec<[i32; 4]>>,
}

/// 根据 CLI 参数计算预选区（截图像素坐标）。
///
/// `area` / `size` 的长度在 CLI 解析期已经保证，但这是纯函数，仍用切片模式
/// 兜底，避免测试或未来调用方传短数组时 panic。
fn preset_for(
    screen: &capture::Screen,
    full: bool,
    area: Option<&[i32]>,
    size: Option<&[i32]>,
    last: bool,
    last_area: Option<&history::Area>,
) -> Option<Preset> {
    let iw = screen.image.width() as f32;
    let ih = screen.image.height() as f32;
    let plain = |area: (f32, f32, f32, f32)| Preset { area, region: None };
    if full {
        return Some(plain((0.0, 0.0, iw, ih)));
    }
    if let Some([x, y, w, h]) = area {
        let (x, y, w, h) = (*x, *y, *w, *h);
        return Some(plain((
            (x - screen.x) as f32,
            (y - screen.y) as f32,
            (x - screen.x + w) as f32,
            (y - screen.y + h) as f32,
        )));
    }
    if let Some([w, h]) = size {
        let (w, h) = (*w as f32, *h as f32);
        return Some(plain((
            (iw - w) / 2.0,
            (ih - h) / 2.0,
            (iw + w) / 2.0,
            (ih + h) / 2.0,
        )));
    }
    if last {
        // 只有这一条分支可能带形状：`--last` 回放当时的不规则选区。
        return last_area.map(|record| Preset {
            area: record.to_preset(iw as u32, ih as u32),
            region: record.to_region(screen.image.width(), screen.image.height()),
        });
    }
    None
}

/// QuickSave 的落盘路径：优先 CLI `--save`，否则配置目录 + 默认文件名。
///
/// 「另存为」按钮选中路径时只认对话框路径（命令行 `--save` 不能覆盖）；
/// 对话框不可用、`save_path` 为空时按 Ctrl+S 默认语义回退 CLI `--save`/配置路径。
fn quick_save_target(
    action: Action,
    cli_save: Option<&PathBuf>,
    chosen_save_path: Option<&PathBuf>,
    default: impl FnOnce() -> PathBuf,
) -> PathBuf {
    if action == Action::SaveAs {
        if let Some(path) = chosen_save_path {
            return path.clone();
        }
        crate::debug_log!("snip: SaveAs 无对话框路径，回退 Quick Save（同 Ctrl+S）");
    }
    cli_save.cloned().unwrap_or_else(default)
}

/// 把「本次动作 + 是否显式 + CLI/配置里的输出列表」归约成实际要执行的输出。
///
/// - 显式动作（工具栏按钮 / `Ctrl+C` 等）覆盖 CLI `-o`；
/// - 贴图总是同时复制，保证结果还能粘贴到别处；
/// - 去重但保持首次出现的顺序，`-o save,save` 只保存一次。
fn plan_outputs(action: Action, explicit: bool, requested: &[Output]) -> Vec<Output> {
    let mut plan = if explicit {
        match action {
            Action::Copy => vec![Output::Clipboard],
            Action::Save => vec![Output::QuickSave],
            // 保存按钮：路径由覆盖层弹出的系统对话框决定（见 Outcome::save_path）。
            Action::SaveAs => vec![Output::QuickSave],
            // 先按 QuickSave 写出 PNG；循环结束后的专用分支再写路径文本，
            // 保证保存失败时不会提前动剪贴板。
            Action::SavePath => vec![Output::QuickSave],
            // 先启动贴图子进程，再复制剪贴板：子进程启动（约 45ms）与剪贴板写入
            // 并行，贴图窗口能早 30ms 左右出现；两项输出都仍然执行。
            Action::Pin => vec![Output::Pin, Output::Clipboard],
            Action::Cancel => return Vec::new(),
            // OCR 在上面的分支里单独处理，永远不会走到输出计划。
            Action::Ocr => return Vec::new(),
        }
    } else {
        requested.to_vec()
    };
    if plan.contains(&Output::Pin) && !plan.contains(&Output::Clipboard) {
        // 贴图必须同时复制剪贴板；插在 Pin 之后，保持「先启动贴图」的顺序。
        let after_pin = plan
            .iter()
            .position(|mode| *mode == Output::Pin)
            .map(|index| index + 1)
            .unwrap_or(0);
        plan.insert(after_pin, Output::Clipboard);
    }
    let mut seen: Vec<Output> = Vec::with_capacity(plan.len());
    plan.retain(|mode| {
        if seen.contains(mode) {
            false
        } else {
            seen.push(*mode);
            true
        }
    });
    plan
}

fn logical_geometry(screen: &capture::Screen) -> (f32, f32, f32, f32) {
    let (iw, ih) = (screen.image.width() as f32, screen.image.height() as f32);
    (
        screen.x as f32 / screen.scale,
        screen.y as f32 / screen.scale,
        iw / screen.scale,
        ih / screen.scale,
    )
}

/// Windows 上先建隐藏窗口再抓屏，把窗口初始化和抓屏重叠起来。
#[cfg(windows)]
struct CaptureJob {
    handle: std::thread::JoinHandle<anyhow::Result<(capture::Screen, std::time::Duration)>>,
    geometry: (f32, f32, f32, f32),
}

#[cfg(windows)]
fn start_capture_job() -> Option<CaptureJob> {
    let monitors = xcap::Monitor::all().ok()?;
    if monitors.is_empty() {
        return None;
    }
    let min_x = monitors.iter().map(|m| m.x().unwrap_or(0)).min()?;
    let min_y = monitors.iter().map(|m| m.y().unwrap_or(0)).min()?;
    let max_x = monitors
        .iter()
        .map(|m| m.x().unwrap_or(0) + m.width().unwrap_or(0) as i32)
        .max()?;
    let max_y = monitors
        .iter()
        .map(|m| m.y().unwrap_or(0) + m.height().unwrap_or(0) as i32)
        .max()?;
    // 与 capture::compose 一致：以主屏缩放做统一换算（多屏不同 DPI 仍未处理）。
    let scale = monitors
        .iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .or_else(|| monitors.first())
        .map(|m| m.scale_factor().unwrap_or(1.0))
        .unwrap_or(1.0)
        .max(0.5);
    let geometry = (
        min_x as f32 / scale,
        min_y as f32 / scale,
        (max_x - min_x) as f32 / scale,
        (max_y - min_y) as f32 / scale,
    );
    // 抓屏线程里的 xcap 偶尔把 scale_factor() 读成 1.0；这里把主线程看到的
    // 显示器清单原样留档，便于和抓屏结果、窗口 ppp 三方对照。
    if crate::config::debug_enabled() {
        let dump: Vec<String> = monitors
            .iter()
            .map(|m| {
                format!(
                    "x={} y={} w={} h={} scale={:?} primary={:?}",
                    m.x().unwrap_or(-1),
                    m.y().unwrap_or(-1),
                    m.width().unwrap_or(0),
                    m.height().unwrap_or(0),
                    m.scale_factor().ok(),
                    m.is_primary().ok()
                )
            })
            .collect();
        crate::debug_log!(
            "snip: capture job monitors=[{}] scale={} geometry=({}, {}, {}, {})",
            dump.join("; "),
            scale,
            geometry.0,
            geometry.1,
            geometry.2,
            geometry.3
        );
    }
    let handle = std::thread::spawn(|| {
        let started = std::time::Instant::now();
        capture::capture_all().map(|screen| (screen, started.elapsed()))
    });
    Some(CaptureJob { handle, geometry })
}

fn notify_history_size(bytes: u64, dir: &std::path::Path) {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    eprintln!(
        "pin-tool: 历史底图已超过 200MB（当前 {mb:.0}MB），底图会永久保存；可在 {} 手动清理",
        dir.display()
    );
    crate::notify::notify(
        "Pin Tool",
        &format!(
            "历史底图已超过 200MB（当前 {mb:.0}MB）。\n底图会永久保存，可在 {} 手动清理。",
            dir.display()
        ),
    );
}

/// `--delay` 的秒数先校验再转 `Duration`。
///
/// `Duration::from_secs_f32` 对 NaN/∞/溢出会 panic；同时把上限压到 1 小时，
/// 避免 `--delay 1e20` 变成事实上无法结束的挂起（CLI 参数错误不该打崩进程）。
fn delay_duration(seconds: f32) -> Result<std::time::Duration> {
    const MAX_DELAY_SECS: f32 = 3600.0;
    if !seconds.is_finite() || !(0.0..=MAX_DELAY_SECS).contains(&seconds) {
        bail!("--delay 必须是 0–{MAX_DELAY_SECS} 之间的有限秒数（收到 {seconds}）");
    }
    std::time::Duration::try_from_secs_f32(seconds)
        .map_err(|err| anyhow::anyhow!("--delay 无效（{seconds}）：{err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ocr_viewer_failure_still_records_history_first() {
        use std::cell::Cell;

        let recorded = Cell::new(false);
        let err = finish_ocr_with(
            || recorded.set(true),
            || Err(anyhow::anyhow!("测试启动失败")),
        )
        .unwrap_err();

        assert!(recorded.get(), "OCR 启动失败也不能丢掉截图历史");
        assert!(format!("{err:#}").contains("无法启动 OCR 结果窗"));
        assert!(format!("{err:#}").contains("测试启动失败"));
    }

    #[test]
    fn explicit_action_overrides_requested_outputs() {
        let requested = vec![Output::QuickSave];
        assert_eq!(
            plan_outputs(Action::Copy, true, &requested),
            vec![Output::Clipboard]
        );
        assert_eq!(plan_outputs(Action::Save, false, &requested), requested);
        // 保存按钮的「另存为」和快速保存并复制路径都只计划出 QuickSave，
        // 前者路径来自对话框，后者在收尾分支补写 clipboard 文本。
        assert_eq!(
            plan_outputs(Action::SaveAs, true, &requested),
            vec![Output::QuickSave]
        );
        assert_eq!(
            plan_outputs(Action::SavePath, true, &requested),
            vec![Output::QuickSave]
        );
    }

    #[test]
    fn save_as_path_ignores_cli_save_override() {
        let cli_save = PathBuf::from("/cli/override.png");
        let chosen = PathBuf::from("/picked/here.png");
        let default = || PathBuf::from("/config/PinTool_x.png");

        // 另存为只认对话框路径，命令行 --save 不能把它覆盖掉。
        assert_eq!(
            quick_save_target(
                Action::SaveAs,
                Some(&cli_save),
                Some(&chosen),
                default
            ),
            chosen
        );
        // Ctrl+S 等老路径仍优先 --save，没有时用配置目录默认文件名。
        assert_eq!(
            quick_save_target(Action::Save, Some(&cli_save), None, default),
            cli_save
        );
        assert_eq!(
            quick_save_target(Action::Save, None, None, default),
            PathBuf::from("/config/PinTool_x.png")
        );
    }

    #[test]
    fn pin_always_copies_and_outputs_are_deduplicated() {
        assert_eq!(
            plan_outputs(Action::Pin, true, &[]),
            vec![Output::Pin, Output::Clipboard]
        );
        let requested = vec![Output::QuickSave, Output::QuickSave, Output::Pin];
        assert_eq!(
            plan_outputs(Action::Pin, false, &requested),
            vec![Output::QuickSave, Output::Pin, Output::Clipboard]
        );
    }

    #[test]
    fn cancel_plans_nothing() {
        assert!(plan_outputs(Action::Cancel, true, &[Output::Pin]).is_empty());
    }

    #[test]
    fn worker_accepts_only_go() {
        assert!(worker_is_go("go\n"));
        assert!(worker_is_go(" go \r\n"));
        assert!(!worker_is_go("stop\n"));
        assert!(!worker_is_go(""));
        assert!(!worker_is_go("go now\n"));
    }

    #[test]
    fn delay_rejects_non_finite_and_out_of_range_values() {
        // 复核实跑：`--delay inf` 曾让 `Duration::from_secs_f32` panic（退出码 101）。
        for bad in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN, -1.0, 3601.0] {
            assert!(delay_duration(bad).is_err(), "非法 delay 不能通过：{bad}");
        }
        assert_eq!(delay_duration(0.0).unwrap(), std::time::Duration::ZERO);
        assert_eq!(
            delay_duration(1.5).unwrap(),
            std::time::Duration::from_millis(1500)
        );
    }

    fn screen() -> capture::Screen {
        capture::Screen {
            image: std::sync::Arc::new(image::RgbaImage::new(3840, 2160)),
            x: -100,
            y: -50,
            scale: 2.0,
        }
    }

    #[test]
    fn preset_full_covers_the_whole_image() {
        assert_eq!(
            preset_for(&screen(), true, None, None, false, None),
            Some(Preset {
                area: (0.0, 0.0, 3840.0, 2160.0),
                region: None
            })
        );
    }

    #[test]
    fn preset_area_is_translated_into_image_coordinates() {
        let area = [0, 0, 800, 600];
        assert_eq!(
            preset_for(&screen(), false, Some(&area), None, false, None),
            Some(Preset {
                area: (100.0, 50.0, 900.0, 650.0),
                region: None
            })
        );
    }

    #[test]
    fn preset_size_is_centred_on_the_image() {
        let size = [800, 600];
        assert_eq!(
            preset_for(&screen(), false, None, Some(&size), false, None),
            Some(Preset {
                area: (1520.0, 780.0, 2320.0, 1380.0),
                region: None
            })
        );
    }

    #[test]
    fn preset_last_uses_the_previous_area_and_ignores_malformed_values() {
        let last = history::Area {
            x: 10,
            y: 20,
            w: 100,
            h: 50,
            canvas_w: 3840,
            canvas_h: 2160,
            origin_x: 0,
            origin_y: 0,
            at: 0,
            image: None,
            source: String::new(),
            replayable: true,
            tall: false,
            region: None,
        };
        assert_eq!(
            preset_for(&screen(), false, None, None, true, Some(&last)),
            Some(Preset {
                area: (10.0, 20.0, 110.0, 70.0),
                region: None
            })
        );

        // CLI 已经校验长度；这里再防一手，短数组不能 panic，也不能被当成预选区。
        let empty: [i32; 0] = [];
        let one = [1];
        assert_eq!(
            preset_for(&screen(), false, Some(&empty), Some(&one), false, None),
            None
        );
    }

    #[test]
    fn only_the_last_preset_can_carry_a_recorded_shape() {
        let last = history::Area {
            x: 10,
            y: 20,
            w: 100,
            h: 50,
            canvas_w: 3840,
            canvas_h: 2160,
            origin_x: 0,
            origin_y: 0,
            at: 0,
            image: None,
            source: String::new(),
            replayable: true,
            tall: false,
            region: Some(vec![[10, 20, 50, 25], [10, 45, 100, 25]]),
        };

        // `--last` 恢复形状。
        let preset = preset_for(&screen(), false, None, None, true, Some(&last)).unwrap();
        assert_eq!(preset.area, (10.0, 20.0, 110.0, 70.0));
        assert_eq!(preset.region, last.region);

        // 显式 `--area` 优先：形状不能覆盖用户点名的矩形。
        let area = [0, 0, 800, 600];
        let preset = preset_for(&screen(), false, Some(&area), None, true, Some(&last)).unwrap();
        assert_eq!(preset.area, (100.0, 50.0, 900.0, 650.0));
        assert!(preset.region.is_none(), "显式选区必须是纯矩形");

        // `--full` 同理。
        let preset = preset_for(&screen(), true, None, None, true, Some(&last)).unwrap();
        assert_eq!(preset.area, (0.0, 0.0, 3840.0, 2160.0));
        assert!(preset.region.is_none());
    }
}
