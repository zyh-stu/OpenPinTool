//! 贴图启动：`pin` 子命令与所有 spawn `__pin` 的辅助函数。

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

use crate::capture;
use crate::config;
use crate::pin;
use crate::platform;

pub(crate) fn resolve_pos(pos: Option<Vec<i32>>) -> (i32, i32) {
    pos.map(|p| (p[0], p[1])).unwrap_or((240, 180))
}

/// 粘贴/截图生成的临时图片：销毁时可以删除。
pub(crate) fn spawn_pin(file: &Path, pos: Option<Vec<i32>>) -> Result<()> {
    spawn_pin_at(file, resolve_pos(pos), true)
}

pub(crate) fn spawn_pin_at(file: &Path, pos: (i32, i32), ephemeral: bool) -> Result<()> {
    spawn_pin_at_zoom(file, pos, ephemeral, 1.0, false)
}

/// 长图高于屏幕时按屏高适配；普通截图仍 1:1。缩放下限沿用贴图的 10%。
pub(crate) fn fit_zoom(image_height: u32, screen_height: u32) -> f32 {
    if image_height == 0 || screen_height == 0 {
        return 1.0;
    }
    (screen_height as f32 / image_height as f32).clamp(0.1, 1.0)
}

pub(crate) fn spawn_pin_at_zoom(
    file: &Path,
    pos: (i32, i32),
    ephemeral: bool,
    zoom: f32,
    hole_mask: bool,
) -> Result<()> {
    let scale_started = std::time::Instant::now();
    let ui_scale = capture::display_scale();
    crate::debug_log!(
        "timing: display_scale={}ms",
        scale_started.elapsed().as_millis()
    );
    // 物理像素 → 逻辑点：XWayland 下窗口坐标要按真实分数缩放换算；
    // 再减去外发光留白，保证图片本体仍落在原来的物理位置。
    let x = pos.0 as f32 / ui_scale - pin::pin_pad();
    let y = pos.1 as f32 / ui_scale - pin::pin_pad();
    spawn_pin_raw(pin::spec::PinSpec {
        file: file.to_path_buf(),
        x,
        y,
        ui_scale,
        zoom,
        hole_mask,
        ephemeral,
    })
}

pub(crate) fn spawn_pin_raw(spec: pin::spec::PinSpec) -> Result<()> {
    let exe = platform::windowless_executable()?;
    let cfg = config::load();
    let force_x11 = config::env_value("PIN_X11")
        .map(|v| v == "1")
        .unwrap_or(false);
    // XWayland 支持置顶与 utility 窗口类型（不占 Dock），这些在原生 Wayland
    // 上没有对应协议；需要原生 1:1 时仍可通过配置切换。
    let session_wayland = platform::is_wayland();
    let use_x11 = if cfg.pin_backend.eq_ignore_ascii_case("wayland") {
        false
    } else if cfg.pin_backend.eq_ignore_ascii_case("x11") {
        true
    } else {
        // Wayland 会话下默认用 XWayland（可置顶、不占 Dock）。但必须确认
        // 真的有 X 显示：禁用 XWayland 的会话里强制 X11 会让贴图进程直接
        // 启动失败，用户只看到 F3 没反应。没有 DISPLAY 时保留 Wayland。
        force_x11 || (session_wayland && std::env::var_os("DISPLAY").is_some())
    };
    let mut command = std::process::Command::new(exe);
    if use_x11 {
        // 保留「这是 Wayland 会话的 XWayland 窗口」这一信息：下面会把两个
        // env 改成 X11，若不提前打标，子进程会把 XWayland 误判成没有合成器
        // 的裸 X11，从而关闭透明阴影。
        if session_wayland {
            command.env("PIN_TOOL_XWAYLAND", "1");
        }
        command.env_remove("WAYLAND_DISPLAY");
        command.env("XDG_SESSION_TYPE", "x11");
    }
    command
        .arg("__pin")
        .arg("--file")
        .arg(&spec.file)
        .arg("--x")
        .arg(spec.x.to_string())
        .arg("--y")
        .arg(spec.y.to_string())
        .arg("--ui-scale")
        .arg(spec.ui_scale.to_string())
        .arg("--zoom")
        .arg(spec.zoom.to_string());
    if spec.hole_mask {
        command.arg("--hole-mask");
    }
    if spec.ephemeral {
        command.arg("--ephemeral");
    }
    let spawn_started = std::time::Instant::now();
    let child = command.spawn().context("failed to launch the pin window")?;
    crate::debug_log!(
        "timing: pin spawn={}ms pid={} file={} pos=({:.0},{:.0})",
        spawn_started.elapsed().as_millis(),
        child.id(),
        spec.file.display(),
        spec.x,
        spec.y
    );
    Ok(())
}

/// `pin <file>` 子命令：钉一个用户已有的图片文件（销毁时不能删）。
pub(crate) fn run_file(file: PathBuf, pos: Option<Vec<i32>>) -> Result<()> {
    spawn_pin_at(&file, resolve_pos(pos), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_zoom_keeps_normal_screenshots_at_one_to_one() {
        assert_eq!(fit_zoom(600, 2160), 1.0);
        assert_eq!(fit_zoom(2160, 2160), 1.0);
    }

    #[test]
    fn fit_zoom_shrinks_tall_images_to_the_screen_height() {
        let zoom = fit_zoom(6000, 2160);
        assert!((zoom - 0.36).abs() < 0.001, "got {zoom}");
        assert_eq!(fit_zoom(30_000, 2160), 0.1, "缩放下限沿用 10%");
    }
}
