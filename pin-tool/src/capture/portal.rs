//! XDG Desktop Portal 抓屏：Screenshot（默认）与 ScreenCast/PipeWire（回退）。
//!
//! 仅 Linux/Wayland 使用；X11、Windows、macOS 走 `capture` 里的 xcap 路径。

use anyhow::{Context, Result};
use image::RgbaImage;
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(feature = "wayland-screencast")]
use super::pipewire::pipewire_frame;
use super::Screen;

/// portal D-Bus 请求（建连 + 方法调用 + 等待 `Response` 信号）的整体上限。
///
/// 首次使用或授权被撤销后，portal 会弹出系统对话框等待用户操作，可能持续
/// 数十秒，所以不能设得太短；但 portal 接受请求后始终不回 `Response` 时
/// （已知的挂起故障）必须能退出，否则截图进程会永久卡住，因此也不能无限。
const PORTAL_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

/// 关闭 portal 会话的上限：退出路径上 D-Bus 可能已经没有对端响应，
/// 无限等待会让截图进程挂住。
const PORTAL_CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// 创建 portal 父表面的上限。
///
/// 它只是本地合成器上的两次 roundtrip，正常是毫秒级；给 3 秒是为了合成器卡住时
/// 不把整个截图流程拖死。拿不到父表面就按无 parent 请求（与旧行为一致）。
const PARENT_SURFACE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// 向 `xdg-desktop-portal` 请求整屏截图，返回 portal 写出的 PNG 路径。
///
/// 父表面、identifier 导出与请求本身共享调用方给的 `deadline`：
/// 每一段都不能重新计时，否则最坏等待会叠加。
fn portal_screenshot_until(deadline: std::time::Instant) -> Result<PathBuf> {
    use ashpd::desktop::screenshot::Screenshot;

    let started = std::time::Instant::now();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start the portal runtime")?;

    // GNOME 需要一个父表面来挂授权对话框；没有它 portal 只会返回
    // 含糊的 "Response(Other)"。`create()` 是阻塞的 Wayland roundtrip，
    // 放进阻塞线程池才能受超时约束；超时后该线程留在 roundtrip 里，
    // 但主流程继续，进程退出也不等待它。
    let parent_budget = PARENT_SURFACE_TIMEOUT.min(deadline.saturating_duration_since(std::time::Instant::now()));
    let parent = runtime.block_on(async {
        match tokio::time::timeout(
            parent_budget,
            tokio::task::spawn_blocking(crate::platform::wayland_parent::ParentSurface::create),
        )
        .await
        {
            Ok(Ok(Ok(parent))) => Some(parent),
            Ok(Ok(Err(err))) => {
                crate::debug_log!("portal: 无法创建父表面（继续无 parent 请求）: {err:#}");
                None
            }
            Ok(Err(err)) => {
                crate::debug_log!("portal: 父表面创建线程失败（继续）: {err}");
                None
            }
            Err(_) => {
                crate::debug_log!(
                    "portal: 父表面创建超过 {} 秒，继续无 parent 请求",
                    parent_budget.as_secs_f32()
                );
                None
            }
        }
    });
    let identifier = match &parent {
        Some(parent) => {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                None
            } else {
                runtime.block_on(async {
                    tokio::time::timeout(remaining, parent.identifier())
                        .await
                        .ok()
                        .flatten()
                })
            }
        }
        None => None,
    };

    // ashpd 的 `send()` 会同时等待方法调用返回和 portal 的 `Response` 信号，
    // `response()` 只是取出已经收到的结果；所以整个「建连 + 请求 + 等授权」
    // 必须一起放进超时，否则 portal 不回信号时会永久等待。
    let shot = runtime.block_on(async {
        let request_future = async {
            let request = Screenshot::request()
                .interactive(false)
                .modal(true)
                .identifier(identifier)
                .send()
                .await?;
            let shot = request.response()?;
            Ok::<String, ashpd::Error>(shot.uri().as_str().to_string())
        };
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow::anyhow!(
                "系统截图请求超过 {} 秒总预算（父表面或授权阶段已用尽）",
                PORTAL_REQUEST_TIMEOUT.as_secs()
            ));
        }
        match tokio::time::timeout(remaining, request_future).await {
            // 保留原始 ashpd 错误，不要把「未授权 / 被拒绝」压成超时。
            Ok(result) => result.map_err(anyhow::Error::from),
            Err(_) => Err(anyhow::anyhow!(
                "系统截图请求超时（可能未完成授权），总等待超过 {} 秒",
                PORTAL_REQUEST_TIMEOUT.as_secs()
            )),
        }
    });
    // 失败路径同样要显式 drop + shutdown_background：当前线程 runtime 的优雅
    // 析构会被 zbus 的阻塞读任务拖住，否则上面的超时实际不会生效。
    drop(parent);
    runtime.shutdown_background();
    let uri = shot?;
    if crate::config::debug_enabled() {
        eprintln!(
            "timing: portal screenshot request={}ms",
            started.elapsed().as_millis()
        );
    }

    let raw = uri.strip_prefix("file://").unwrap_or(&uri);
    let decoded = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .context("portal returned a non-UTF-8 path")?
        .into_owned();
    Ok(PathBuf::from(decoded))
}

pub(super) fn portal_screen(monitors: &[xcap::Monitor]) -> Result<Screen> {
    // 整条链路（含 ScreenCast 回退）共用同一个截止时间。
    let deadline = std::time::Instant::now() + PORTAL_REQUEST_TIMEOUT;
    // 优先：Screenshot portal 返回一张静态图。没有常驻 PipeWire 流、
    // 没有录制指示，也不持续占用屏幕访问。
    let image = match portal_screenshot_until(deadline) {
        Ok(path) => {
            let decode_started = std::time::Instant::now();
            let decoded = image::open(&path)
                .with_context(|| {
                    format!("failed to read the portal screenshot {}", path.display())
                })
                .map(|image| image.to_rgba8());
            // 解码失败时也要回收 portal 写出的临时 PNG，否则它会永久留在用户目录。
            std::fs::remove_file(&path).ok();
            let image = decoded?;
            if crate::config::debug_enabled() {
                eprintln!(
                    "timing: portal screenshot decode={}ms",
                    decode_started.elapsed().as_millis()
                );
            }
            image
        }
        Err(err) => {
            if crate::config::env_flag("SCREENCAST_FALLBACK") {
                #[cfg(feature = "wayland-screencast")]
                {
                    eprintln!("pin-tool: 截图 portal 不可用（{err:#}），回退到 ScreenCast");
                    screencast_capture_until(deadline)?
                }
                // X11-only 构建不带 PipeWire：明确说明回退不可用，而不是假装
                // 还能录屏，或者把用户引去设置一个永远不会生效的环境变量。
                #[cfg(not(feature = "wayland-screencast"))]
                {
                    return Err(err).context(
                        "系统截图失败，且此构建未包含 ScreenCast/PipeWire 回退（X11-only 构建）",
                    );
                }
            } else {
                return Err(err).context(
                    "系统截图失败：GNOME 可能尚未授予截图权限\n                     首次使用时请在弹出的对话框里点“允许”；\
                     如已拒绝，可用 `gdbus` 清除权限后重试，或设置 PIN_TOOL_SCREENCAST_FALLBACK=1 走录屏回退",
                );
            }
        }
    };

    let (x, y, scale) = monitor_metrics(monitors, image.width());
    Ok(Screen {
        image: Arc::new(image),
        x,
        y,
        scale,
    })
}

/// 通过 ScreenCast portal + PipeWire 抓一帧（独立调用时的默认预算）。
#[cfg(feature = "wayland-screencast")]
pub(super) fn screencast_capture() -> Result<RgbaImage> {
    screencast_capture_until(std::time::Instant::now() + PORTAL_REQUEST_TIMEOUT)
}

/// 在共享截止时间内完成 ScreenCast 协商与首帧抓取。
#[cfg(feature = "wayland-screencast")]
fn screencast_capture_until(deadline: std::time::Instant) -> Result<RgbaImage> {
    use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
    use ashpd::desktop::PersistMode;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start the portal runtime")?;

    let cfg = crate::config::load();
    let t_portal = std::time::Instant::now();
    let negotiated = runtime.block_on(async {
        let negotiate = async {
            let proxy = Screencast::new().await?;
            let session = proxy.create_session(Default::default()).await?;
            proxy
                .select_sources(
                    &session,
                    SelectSourcesOptions::default()
                        .set_cursor_mode(CursorMode::Hidden)
                        .set_sources(SourceType::Monitor | SourceType::Window)
                        .set_multiple(false)
                        .set_restore_token(cfg.screencast_restore_token.as_deref())
                        // 要「一次授权、以后免授权」就必须让 portal 持久化这次选择
                        // 并返回新令牌；DoNot 不返回令牌，旧令牌还会在单次使用后失效。
                        .set_persist_mode(PersistMode::Application),
                )
                .await?;
            let response = proxy
                .start(&session, None, Default::default())
                .await?
                .response()?;
            let stream = response
                .streams()
                .first()
                .context("the portal returned no stream")?
                .clone();
            let fd = proxy
                .open_pipe_wire_remote(&session, Default::default())
                .await?;
            let token = response.restore_token().map(str::to_owned);
            Ok::<_, anyhow::Error>((
                proxy,
                session,
                stream.pipe_wire_node_id(),
                fd,
                stream.size(),
                token,
            ))
        };
        // 协商阶段只吃共享截止时间剩下的预算：首次授权需要用户在系统对话框里
        // 操作，但 portal 不回 `Response` 时必须能退出。超时后不再继续 PipeWire，
        // 也不会回写恢复令牌。
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow::anyhow!("系统录屏授权请求超过总预算"));
        }
        match tokio::time::timeout(remaining, negotiate).await {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!(
                "系统录屏授权请求超时（可能未完成授权），总等待已超过 {} 秒",
                PORTAL_REQUEST_TIMEOUT.as_secs()
            )),
        }
    });
    if crate::config::debug_enabled() {
        eprintln!("timing: portal={}ms", t_portal.elapsed().as_millis());
    }
    let (proxy, session, node_id, fd, stream_size, restore_token) = match negotiated {
        Ok(parts) => parts,
        // 超时/失败路径同样要显式 shutdown_background：当前线程 runtime 的
        // 优雅析构会被 zbus 的阻塞读任务拖住，否则上面的超时形同虚设。
        Err(err) => {
            runtime.shutdown_background();
            return Err(err);
        }
    };

    // 恢复令牌是单次使用的：portal 返回新令牌后必须立刻落盘，
    // 不能等 PipeWire 取帧成功。取帧失败时旧令牌已经失效、新令牌又丢了，
    // 下次抓屏只能重新授权。只回写这一个字段，避免覆盖期间的首选项修改。
    if let Some(token) = restore_token.as_deref() {
        if let Err(err) = crate::config::update_screencast_token(token) {
            eprintln!("pin-tool: 回写抓屏恢复令牌失败（{err:#}）；下次抓屏可能需要重新授权");
            crate::debug_log!("portal: 回写抓屏恢复令牌失败: {err:#}");
        }
    }

    let t_pw = std::time::Instant::now();
    // PipeWire 送帧期间会话与 D-Bus 连接必须保持存活，因此取到帧之前
    // 什么都不 drop。取帧同样只吃共享截止时间剩下的预算。
    let frame_budget = deadline.saturating_duration_since(std::time::Instant::now());
    let frame = if frame_budget.is_zero() {
        Err(anyhow::anyhow!("系统录屏取帧超过总预算"))
    } else {
        pipewire_frame(node_id, fd, frame_budget)
    };
    // 成功与失败都要记录：PipeWire 失败时这行之后紧跟错误原因，便于判断是
    // 协商阶段还是取帧阶段出的问题。
    if crate::config::debug_enabled() {
        eprintln!("timing: pipewire={}ms", t_pw.elapsed().as_millis());
    }
    if let Ok(image) = &frame {
        if crate::config::debug_enabled() {
            eprintln!("portal: frame {}x{}", image.width(), image.height());
        }
    }
    // 取帧失败时也必须先关闭 ScreenCast 会话：只靠进程退出不够（daemon 进程会
    // 继续存活），会话残留会让下一次抓屏被当成「已在录制」，或跳过授权框。
    // ashpd 的 `Session` 没有 Drop 实现，只 drop 不会发送 Close，必须显式调用；
    // 关闭同样有界，超时后放弃，再由连接关闭让 portal 回收。
    let closed = runtime.block_on(async {
        tokio::time::timeout(PORTAL_CLOSE_TIMEOUT, session.close()).await
    });
    match closed {
        Ok(Ok(())) => {}
        Ok(Err(err)) => eprintln!("pin-tool: 关闭录屏会话失败（{err}）"),
        Err(_) => eprintln!(
            "pin-tool: 关闭录屏会话超时（{} 秒）",
            PORTAL_CLOSE_TIMEOUT.as_secs()
        ),
    }
    // 会话与 D-Bus 连接一起显式 drop，再 shutdown_background，避免 zbus 的阻塞
    // 读任务拖住 runtime 的优雅析构导致截图进程挂住。
    drop((proxy, session));
    if crate::config::debug_enabled() {
        eprintln!("portal: session closed");
    }
    // zbus 的阻塞读取任务会让 runtime 的优雅析构一直等下去；会话已经关闭，
    // 直接 shutdown_background。
    runtime.shutdown_background();

    let image = frame.context("ScreenCast PipeWire 取帧失败（流中断或没有首帧）")?;

    // 协商尺寸与帧尺寸不一致说明流被重协商过：尺寸以帧自身的格式为准，
    // 这里只留一条诊断线索，不据此丢弃本来可用的首帧。
    if let Some((w, h)) = stream_size {
        if (w as u32, h as u32) != image.dimensions() && crate::config::debug_enabled() {
            eprintln!(
                "portal: stream declared {}x{}, frame is {}x{}",
                w,
                h,
                image.width(),
                image.height()
            );
        }
    }
    Ok(image)
}

/// 由 portal 图像推算虚拟屏原点与物理像素/点比例。
///
/// `image_width` 会与显示器几何比较，1x 与 HiDPI 的 portal 结果都能映射到
/// 正确的窗口尺寸。
pub(super) fn monitor_metrics(monitors: &[xcap::Monitor], image_width: u32) -> (i32, i32, f32) {
    let primary = monitors
        .iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .or_else(|| monitors.first());

    let Some(primary) = primary else {
        // 枚举不到显示器时 Mutter 仍能给出实际缩放；没有几何信息，原点只能是 0。
        return (0, 0, crate::capture::display_scale().clamp(0.5, 5.0));
    };

    // xcap 的 Monitor 几何是**逻辑坐标**（内部已除以 scale_factor），而 portal
    // 图是**物理像素**。xcap 的 scale_factor 只是整数近似（GNOME Wayland 下常与
    // Mutter 的分数缩放不同），实际缩放以 Mutter 的 logical_monitors 为准。
    let xcap_scale = primary.scale_factor().unwrap_or(1.0).max(0.5);
    let logical_scale = crate::capture::display_scale().clamp(0.5, 5.0);

    let min_x = monitors
        .iter()
        .filter_map(|m| m.x().ok())
        .min()
        .unwrap_or(0);
    let min_y = monitors
        .iter()
        .filter_map(|m| m.y().ok())
        .min()
        .unwrap_or(0);
    let max_x = monitors
        .iter()
        .filter_map(|m| m.x().ok().zip(m.width().ok()).map(|(x, w)| x + w as i32))
        .max()
        .unwrap_or(image_width as i32 + min_x);

    metrics(
        image_width,
        xcap_scale,
        logical_scale,
        (min_x, min_y),
        (max_x - min_x).max(1) as f32,
        (
            primary.x().unwrap_or(0),
            primary.y().unwrap_or(0),
            primary.width().unwrap_or(image_width) as f32,
        ),
    )
}

/// 纯计算：判断 portal 图对应整个虚拟屏还是只有主屏，并换算成 Mutter 逻辑坐标。
///
/// xcap 的逻辑宽 × `xcap_scale` 就是该区域的物理宽；图像宽度与哪个更接近，
/// 就说明 portal 返回的是哪一块。物理宽除以 `logical_scale` 得到 Mutter 逻辑宽，
/// 由此反推「每个逻辑点多少物理像素」，原点也按同一比例换回逻辑坐标。
fn metrics(
    image_width: u32,
    xcap_scale: f32,
    logical_scale: f32,
    virtual_origin: (i32, i32),
    virtual_width: f32,
    primary: (i32, i32, f32),
) -> (i32, i32, f32) {
    let image = image_width as f32;
    let virtual_px = virtual_width * xcap_scale;
    let primary_px = primary.2.max(1.0) * xcap_scale;
    let (origin, physical_w) = if (image - virtual_px).abs() <= (image - primary_px).abs() {
        (virtual_origin, virtual_px)
    } else {
        ((primary.0, primary.1), primary_px)
    };
    let logical_w = (physical_w / logical_scale).max(1.0);
    let derived = (image / logical_w).clamp(0.5, 5.0);
    let to_logical = |value: i32| (value as f32 * xcap_scale / logical_scale).round() as i32;
    (to_logical(origin.0), to_logical(origin.1), derived)
}

#[cfg(test)]
mod metric_tests {
    use super::metrics;

    #[test]
    fn fractional_scale_is_derived_from_physical_width() {
        // 单屏：xcap 报 2304 逻辑宽、整数 scale 2（物理 4608），实际缩放 1.6667。
        let (x, y, scale) = metrics(4608, 2.0, 1.6667, (0, 0), 2304.0, (0, 0, 2304.0));
        assert_eq!((x, y), (0, 0));
        assert!((scale - 1.6667).abs() < 0.01, "{scale}");
    }

    #[test]
    fn multi_monitor_origin_is_converted_to_mutter_logical_coordinates() {
        // 两块屏：xcap 逻辑原点在 -1920，整数 scale 2，Mutter 实际 1.5。
        let (x, _, _) = metrics(5760, 2.0, 1.5, (-1920, 0), 3840.0, (0, 0, 1920.0));
        assert_eq!(x, -2560, "物理 -3840 / 1.5 = 逻辑 -2560");
    }

    #[test]
    fn primary_only_image_uses_the_primary_origin() {
        // 图像只有主屏那么宽：即使虚拟屏更大，也应选主屏区域。
        let (x, y, _) = metrics(1920, 1.0, 1.0, (-1920, 0), 3840.0, (0, 0, 1920.0));
        assert_eq!((x, y), (0, 0));
    }
}

/// X11-only 构建：保留命令入口与可读错误，避免 CLI 的 `screencast` 后端
/// 变成“未知后端”；真正需要录屏时再换回带 PipeWire 的构建。
#[cfg(not(feature = "wayland-screencast"))]
pub(super) fn screencast_capture() -> Result<RgbaImage> {
    anyhow::bail!("此构建未包含 ScreenCast/PipeWire 支持（X11-only 构建）")
}
