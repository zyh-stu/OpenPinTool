//! 抓屏：多屏拼合、缩放/原点换算，以及 Wayland portal 的入口。
//!
//! 子模块：
//! - `display`：缩放探测与时间戳
//! - `portal`：Screenshot / ScreenCast 路径（仅 Linux）
//! - `pipewire`：ScreenCast 首帧解码（仅 Linux）

use anyhow::{bail, Context, Result};
use image::{imageops, RgbaImage};
use std::sync::Arc;

mod display;
#[cfg(all(target_os = "linux", feature = "wayland-screencast"))]
mod pipewire;
#[cfg(target_os = "linux")]
mod portal;
mod region;

pub use display::{display_scale, timestamp_name};
pub use region::capture_region;

pub struct Screen {
    /// 冻结画面在截图进程内被多处共享（覆盖层、导出、历史记录），
    /// 用 `Arc` 避免为历史记录再克隆一整张虚拟屏。
    pub image: Arc<RgbaImage>,
    pub x: i32,
    pub y: i32,
    pub scale: f32,
}

/// 抓取所有显示器并拼成一张虚拟屏图像。
///
/// Linux/Wayland 上 `xcap` 使用的 `wlr-screencopy` 在 GNOME 与 KDE 上会失败，
/// 此时回退到 XDG Desktop Portal 的 `Screenshot` 接口（适用 portal 的授权提示）。
pub fn capture_all() -> Result<Screen> {
    // 枚举失败不能悄悄当成「零个显示器」：那样真正的错误（权限、Wayland
    // 后端不可用等）会被后面的「没有可抓取的显示器」掩盖，用户查不出原因。
    let monitors = match xcap::Monitor::all() {
        Ok(monitors) => monitors,
        Err(err) => {
            crate::debug_log!("capture: 无法枚举显示器: {err:#}");
            // portal 不依赖 xcap 的显示器列表（只用它推算原点/缩放），空列表仍可继续；
            // 其它后端没有显示器就无从抓屏，直接把原始错误抛出去。
            if crate::platform::is_wayland() {
                Vec::new()
            } else {
                return Err(err).context("无法枚举显示器");
            }
        }
    };

    #[cfg(target_os = "linux")]
    if crate::platform::is_wayland() && crate::platform::is_gnome() {
        // GNOME 的 xcap 后端会先调用 org.gnome.Shell.Screenshot，而该接口只允许
        // portal 等少数调用方，必然失败后才回退 Screenshot portal。直接走 portal
        // 可以省掉一次 D-Bus 往返，也避免 xcap 用「没有父窗口」的请求方式。
        match portal::portal_screen(&monitors) {
            Ok(screen) => {
                if crate::config::debug_enabled() {
                    eprintln!("capture: backend=portal (gnome wayland)");
                }
                return Ok(screen);
            }
            Err(err) => {
                // 不能再把 xcap 当兜底：xcap 的 Wayland 后端内部同样会请求
                // Screenshot portal，而我们刚刚已经失败过一次。重复请求只会
                // 让等待翻倍，授权被拒时还会再弹一次框。
                if crate::config::debug_enabled() {
                    eprintln!(
                        "capture: GNOME Wayland 的 portal 失败，跳过 xcap（它内部会重复请求 portal）: {err:#}"
                    );
                }
                return Err(err).context("系统截图失败（GNOME Wayland）");
            }
        }
    }

    match capture_monitors(&monitors) {
        Ok(shots) => {
            if crate::config::debug_enabled() {
                eprintln!("capture: backend=xcap");
            }
            Ok(compose(shots))
        }
        Err(err) => {
            #[cfg(target_os = "linux")]
            {
                // 非 GNOME 的 Wayland 还没有请求过 portal，xcap 失败后可以回退一次。
                if portal_retry_allowed(crate::platform::is_wayland()) {
                    return portal::portal_screen(&monitors)
                        .with_context(|| format!("portal capture failed (xcap error: {err})"));
                }
            }
            Err(err)
        }
    }
}

/// xcap 失败后是否还允许再请求一次 portal。
///
/// 只有 Wayland 能用 portal。GNOME Wayland 在 xcap 之前就已经请求过，失败后
/// 直接返回、不会走到这里；因此这里只需要判断会话类型。
#[cfg(any(target_os = "linux", test))]
fn portal_retry_allowed(is_wayland: bool) -> bool {
    is_wayland
}

/// 强制使用 xcap 后端（X11 / Windows / macOS / wlroots）。
pub fn capture_xcap() -> Result<Screen> {
    let monitors = xcap::Monitor::all().context("failed to enumerate monitors")?;
    Ok(compose(capture_monitors(&monitors)?))
}

/// 强制使用 XDG Desktop Portal 后端（Linux/Wayland）。
#[cfg(target_os = "linux")]
pub fn capture_portal() -> Result<Screen> {
    let monitors = xcap::Monitor::all().unwrap_or_default();
    portal::portal_screen(&monitors)
}

/// 强制使用 ScreenCast（PipeWire）portal 后端。
#[cfg(target_os = "linux")]
pub fn capture_screencast() -> Result<Screen> {
    let monitors = xcap::Monitor::all().unwrap_or_default();
    let image = portal::screencast_capture()?;
    let (x, y, scale) = portal::monitor_metrics(&monitors, image.width());
    Ok(Screen {
        image: Arc::new(image),
        x,
        y,
        scale,
    })
}

struct Shot {
    x: i32,
    y: i32,
    img: RgbaImage,
    scale: f32,
}

fn capture_monitors(monitors: &[xcap::Monitor]) -> Result<Vec<Shot>> {
    if monitors.is_empty() {
        bail!("no monitors were reported by the platform");
    }
    let mut shots = Vec::new();
    for monitor in monitors {
        let x = monitor.x().context("无法读取显示器原点 X")?;
        let y = monitor.y().context("无法读取显示器原点 Y")?;
        let scale = monitor_scale(monitor.scale_factor().context("无法读取显示器缩放比例")?)?;
        let img = monitor
            .capture_image()
            .context("failed to capture a monitor (check the screen-capture permission)")?;
        shots.push(Shot { x, y, img, scale });
    }
    Ok(shots)
}

/// 缩放会参与图像与屏幕坐标换算，元数据缺失或非正数不能静默替换。
fn monitor_scale(scale: f32) -> Result<f32> {
    if scale.is_finite() && scale > 0.0 {
        Ok(scale)
    } else {
        bail!("显示器缩放比例无效：{scale}")
    }
}

fn compose(mut shots: Vec<Shot>) -> Screen {
    // 单显示器是最常见的情况：原实现会先分配并清零整张画布，再把唯一一张图
    // 覆盖上去（4K 约两次 33MB 拷贝）。直接取走这张图，像素完全一致。
    if shots.len() == 1 {
        let shot = shots.pop().expect("长度为 1 时必然可取");
        let scale = shot.scale.max(0.5);
        return Screen {
            image: Arc::new(shot.img),
            x: shot.x,
            y: shot.y,
            scale,
        };
    }

    let min_x = shots.iter().map(|s| s.x).min().unwrap_or(0);
    let min_y = shots.iter().map(|s| s.y).min().unwrap_or(0);
    let max_x = shots
        .iter()
        .map(|s| s.x + s.img.width() as i32)
        .max()
        .unwrap_or(0);
    let max_y = shots
        .iter()
        .map(|s| s.y + s.img.height() as i32)
        .max()
        .unwrap_or(0);

    let width = (max_x - min_x).max(1) as u32;
    let height = (max_y - min_y).max(1) as u32;
    let mut canvas = RgbaImage::new(width, height);

    for shot in &shots {
        let ox = (shot.x - min_x) as i64;
        let oy = (shot.y - min_y) as i64;
        imageops::overlay(&mut canvas, &shot.img, ox, oy);
    }

    let scale = shots.first().map(|s| s.scale).unwrap_or(1.0).max(0.5);

    Screen {
        image: Arc::new(canvas),
        x: min_x,
        y: min_y,
        scale,
    }
}

/// 截图的一份粗粒度副本，用于预览马赛克工具。
///
/// 与导出共用同一个块大小和块平均算法（网格从 (0,0) 起、边缘残块也一起平均），
/// 否则预览的颗粒感和成品会不一致。预览只在第一次使用马赛克时构建一次。
pub fn pixelated(source: &RgbaImage, block: u32) -> RgbaImage {
    let (w, h) = source.dimensions();
    let block = block.max(2);
    let mut out = RgbaImage::new(w, h);
    let mut by = 0;
    while by < h {
        let ey = (by + block).min(h);
        let mut bx = 0;
        while bx < w {
            let ex = (bx + block).min(w);
            let mut sum = [0u64; 4];
            let mut n = 0u64;
            for y in by..ey {
                for x in bx..ex {
                    let p = source.get_pixel(x, y);
                    for i in 0..4 {
                        sum[i] += p[i] as u64;
                    }
                    n += 1;
                }
            }
            let avg = image::Rgba([
                (sum[0] / n.max(1)) as u8,
                (sum[1] / n.max(1)) as u8,
                (sum[2] / n.max(1)) as u8,
                (sum[3] / n.max(1)) as u8,
            ]);
            for y in by..ey {
                for x in bx..ex {
                    out.put_pixel(x, y, avg);
                }
            }
            bx += block;
        }
        by += block;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只有 Wayland 能用 portal；GNOME 的重复请求由 `capture_all` 提前返回拦住。
    #[test]
    fn portal_fallback_is_wayland_only() {
        assert!(
            portal_retry_allowed(true),
            "非 GNOME 的 Wayland 仍需在 xcap 失败后回退 portal"
        );
        assert!(!portal_retry_allowed(false), "X11/Windows 没有 portal");
    }

    #[test]
    fn monitor_scale_rejects_missing_or_invalid_metrics() {
        assert_eq!(monitor_scale(1.0).unwrap(), 1.0);
        assert_eq!(monitor_scale(1.5).unwrap(), 1.5);
        for invalid in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert!(
                monitor_scale(invalid).is_err(),
                "{invalid} 不能用于坐标换算"
            );
        }
    }

    #[test]
    fn pixelated_uses_block_averages_on_the_export_grid() {
        let mut img = RgbaImage::from_pixel(8, 8, image::Rgba([255, 255, 255, 255]));
        *img.get_pixel_mut(0, 0) = image::Rgba([0, 0, 0, 255]);
        *img.get_pixel_mut(1, 1) = image::Rgba([0, 0, 0, 255]);

        let out = pixelated(&img, 4);
        let block = out.get_pixel(0, 0);
        // 4x4 中有 2 个黑点：平均后应明显变暗但不是纯黑。
        assert!(block[0] < 240 && block[0] > 220, "got {block:?}");
        assert_eq!(*out.get_pixel(3, 3), *block, "同一块内必须同色");
        assert_eq!(out.get_pixel(4, 4)[0], 255, "下一块保持原色");
    }

    /// 单显示器快路径：图像字节、原点、缩放都必须与原来的「清零 + overlay」一致。
    #[test]
    fn single_monitor_compose_keeps_pixels_and_origin() {
        let img = RgbaImage::from_fn(6, 4, |x, y| {
            image::Rgba([x as u8, y as u8, (x + y) as u8, 255])
        });
        let expected = img.as_raw().clone();
        let screen = compose(vec![Shot {
            x: -120,
            y: 40,
            img,
            scale: 1.5,
        }]);
        assert_eq!(screen.image.as_raw(), &expected);
        assert_eq!((screen.x, screen.y), (-120, 40));
        assert_eq!(screen.scale, 1.5);
    }

    /// 多显示器仍走原来的拼合路径，避免快路径把偏移/画布尺寸改坏。
    #[test]
    fn multi_monitor_compose_keeps_layout() {
        let left = RgbaImage::from_pixel(4, 3, image::Rgba([1, 2, 3, 255]));
        let right = RgbaImage::from_pixel(2, 3, image::Rgba([9, 8, 7, 255]));
        let screen = compose(vec![
            Shot {
                x: -4,
                y: 0,
                img: left,
                scale: 2.0,
            },
            Shot {
                x: 0,
                y: 0,
                img: right,
                scale: 2.0,
            },
        ]);
        assert_eq!(screen.image.dimensions(), (6, 3));
        assert_eq!(screen.image.get_pixel(0, 1).0, [1, 2, 3, 255]);
        assert_eq!(screen.image.get_pixel(5, 1).0, [9, 8, 7, 255]);
        assert_eq!((screen.x, screen.y), (-4, 0));
        assert_eq!(screen.scale, 2.0);
    }
}
