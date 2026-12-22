//! pin-tool 库入口。
//!
//! Windows 需要两个二进制共用同一份逻辑：
//! - `pin-tool.exe`：控制台子系统，供 CLI 与手动排错；
//! - `pin-toolw.exe`：Windows 子系统，自启与 daemon 派生的截图/贴图/首选项使用，
//!   不会弹出或保留黑色控制台窗口。
//!
//! Linux 仍只产出控制台入口；`pin-toolw` 由 `windows-gui` feature 控制。

mod autostart;
// 应用图标：exe 资源（build.rs）、窗口图标与托盘图标共用 assets/app-icon.png。
mod brand;
mod capture;
mod cli;
mod clipboard;
mod clipboard_history;
mod commands;
mod config;
mod daemon;
mod font;
mod fsutil;
mod history;
// 工具栏图标：SVG path 子集 → egui 折线；换图标只改 `icons.rs` 里的常量。
mod icons;
// 纯数据模型：热键解析/校验与 portal trigger，供 daemon 与首选项窗口共用。
mod hotkey;
// 热键运行时状态文件与重绑决策：daemon 写、首选项读。
mod hotkey_runtime;
// 调试日志：--debug 时把跨线程 stderr 追加到固定文件。
mod logging;
mod model;
// 系统通知：Linux notify-send，Windows Toast；失败降级 stderr。
mod notify;
// OCR：智谱 GLM-4.6V-Flash 调用 + 结果窗进程（本项目扩展）。
mod ocr;
// 首选项窗口用它打开配置目录/配置文件，失败信息在窗口内联展示。
mod open_path;
mod pin;
mod platform;
// 首选项：纯模型层（草稿/校验/恢复默认）+ 窗口层与 I/O 编排。
mod preferences;
// 渲染后端选择：Windows 上没有 OpenGL 2.0+ 时回退到 wgpu（D3D12/WARP）。
mod renderer;
mod runtime;
mod snip;
// 无窗口把 egui 帧渲染成 PNG（仅测试）：本机 GDI 截不到覆盖层，靠它目检布局。
#[cfg(test)]
mod ui_snapshot;
// Windows 截图进程控制通道（raise / pin 命名事件）。
#[cfg(windows)]
mod snip_control;

use anyhow::Result;
use clap::Parser;
use cli::{Cli, Command};

/// 两个二进制共用的错误出口：打印、发通知、非零退出。
pub fn entry() {
    if let Err(err) = run() {
        eprintln!("pin-tool: {err:#}");
        crate::notify::notify("Pin Tool", &format!("{err:#}"));
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    // CLI 参数只在这里转成环境变量一次：daemon 的 worker 与派生的截图/贴图
    // 子进程都会继承 daemon 的环境。
    if cli.debug || cli.debug_dump.is_some() {
        std::env::set_var("PIN_TOOL_DEBUG", "1");
    }
    if let Some(dir) = cli.debug_dump.as_ref() {
        std::env::set_var("PIN_TOOL_SCROLL_DUMP", dir);
    }
    // 必须在写入 PIN_TOOL_DEBUG 之后、进入 daemon/截图分支之前初始化：
    // 子进程会继承环境变量，各自把 stderr 追加到同一个日志文件。
    crate::logging::init();
    // 运行时目录在 `/tmp` 回退时必须只有当前用户可访问：贴图注册表、关闭栈、
    // 热键状态都是可执行内容，不能被同机其他用户预置或读取。
    if let Err(err) = config::ensure_runtime_dir() {
        anyhow::bail!("运行时目录不可用：{err}");
    }
    let Some(command) = cli.command else {
        return daemon::run();
    };
    match command {
        Command::Daemon => daemon::run(),
        Command::Snip {
            full,
            area,
            size,
            delay,
            last,
            output,
            save,
        } => commands::snip::run(full, area, size, delay, last, output, save),
        Command::Paste { pos, file, plain } => commands::paste::run(pos, file, plain),
        Command::Pin { file, pos } => commands::pin::run_file(file, pos),
        Command::ShowImages => commands::images::run(commands::images::Visibility::Show),
        Command::HideImages => commands::images::run(commands::images::Visibility::Hide),
        Command::ToggleImages => commands::images::run(commands::images::Visibility::Toggle),
        Command::Capture { out, backend } => commands::capture::run_to_file(out, &backend),
        Command::Monitors => commands::capture::print_monitors(),
        Command::Ocr { file } => commands::ocr::run(file),
        Command::Config => commands::print_config(),
        Command::Preferences => preferences::run(),
        Command::History { action } => commands::history::run(action),
        Command::Clipboard { action } => commands::clipboard::run(action),
        Command::Trigger { action } => {
            // 自定义快捷键执行的命令不能弹桌面通知：daemon 没运行时按 F1 只会
            // 在日志里留一行，而不是每次按键都弹一个错误气泡。
            let trigger = match action {
                cli::TriggerAction::Snip => daemon::Trigger::Snip,
                cli::TriggerAction::Paste => daemon::Trigger::Paste,
                cli::TriggerAction::Clipboard => daemon::Trigger::ClipboardHistory,
            };
            if let Err(err) = daemon::trigger(trigger) {
                eprintln!("pin-tool: {err:#}");
                // Windows 的 trigger 只给 CLI/外部工具用（热键在 daemon 内），
                // 守护进程没运行时应该返回非零；Linux 的自定义快捷键靠它静默失败。
                #[cfg(windows)]
                return Err(err);
            }
            Ok(())
        }
        Command::InternalOcrView { file, ephemeral } => ocr::view::run(file, ephemeral),
        Command::InternalSnipWorker => commands::snip::run_worker(),
        Command::InternalClipboardImage => clipboard::serve_image_owner(),
        Command::InternalClipboardText => clipboard::serve_text_owner(),
        Command::InternalClipboardPanel => {
            #[cfg(target_os = "linux")]
            {
                clipboard_history::run_panel()
            }
            #[cfg(not(target_os = "linux"))]
            {
                anyhow::bail!("剪贴板历史面板目前仅支持 Linux")
            }
        }
        Command::InternalPin {
            file,
            x,
            y,
            ui_scale,
            zoom,
            hole_mask,
            ephemeral,
        } => pin::run(pin::spec::PinSpec {
            file,
            x,
            y,
            ui_scale,
            zoom,
            hole_mask,
            ephemeral,
        }),
    }
}
