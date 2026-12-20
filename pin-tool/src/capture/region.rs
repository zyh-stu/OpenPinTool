//! 按矩形抓屏：滚动截图每帧只关心选区，没必要反复抓整块 4K 虚拟屏。
//!
//! Windows 直接用 GDI `BitBlt` 抓目标矩形（4K 下约几十毫秒，比 xcap 整屏
//! 抓取快一个数量级）；其他平台退回 `capture_all` 再裁剪。
//!
//! GDI 路径**不带** `CAPTUREBLT`，因此滚动 HUD 这类分层窗口不会进入结果。
//!
//! 源 DC 必须取桌面窗口 DC（同 xcap 初始截图），不能取 `GetDC(NULL)` 屏幕 DC：
//! 云桌面/远程会话的屏幕 DC 可能只有静态合成桌面，抓不到窗口内容更新。

use anyhow::{bail, Result};
use image::{imageops, RgbaImage};

// `Context` 只被 Windows 的 GDI 路径使用；放在文件顶部会让 Linux 构建报 unused import。
#[cfg(windows)]
use anyhow::Context;

/// 虚拟屏的物理像素边界，对应 `GetSystemMetrics(SM_*VIRTUALSCREEN)`。
///
/// `BitBlt` 的源坐标与 [`crate::capture::capture_all`] 返回的图都在这套坐标系里
/// （`GetDC(NULL)` 的原点是主屏左上角，也正是虚拟屏原点），因此可以直接比对。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// 纯几何判定在两平台都要参与编译（Windows 上用于快速路径、任何平台都能跑单元测试）；
// Linux 构建没有调用方，压掉「未使用」提示，避免 clippy 报新 warning。
#[cfg_attr(not(windows), allow(dead_code))]
struct VirtualScreen {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl VirtualScreen {
    /// 矩形是否**完全**落在虚拟屏内。
    ///
    /// `BitBlt` 越界不会报错，只会静默裁剪：出界范围的像素保持
    /// `CreateCompatibleBitmap` 的未初始化内容，最后表现为图片右下角黑块。
    /// 所以快速路径必须先做这个判定，越界时退回整屏抓取分支（那里会明确报错）。
    fn contains(self, x: i32, y: i32, width: u32, height: u32) -> bool {
        if width == 0 || height == 0 {
            return false;
        }
        // 边界用 i64 相加：坐标来自上层几何计算，可能接近 i32 的极值。
        let right = x as i64 + width as i64;
        let bottom = y as i64 + height as i64;
        let screen_right = self.x as i64 + self.width as i64;
        let screen_bottom = self.y as i64 + self.height as i64;
        (x as i64) >= self.x as i64
            && (y as i64) >= self.y as i64
            && right <= screen_right
            && bottom <= screen_bottom
    }
}

/// 读取虚拟屏边界；桌面尚未就绪（锁屏/服务会话）时 `GetSystemMetrics` 返回 0，
/// 此时返回 `None`，调用方一律走整屏抓取，避免拿 0×0 当边界。
#[cfg(windows)]
fn virtual_screen() -> Option<VirtualScreen> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };

    let (x, y, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(VirtualScreen {
        x,
        y,
        width: width as u32,
        height: height as u32,
    })
}

/// 抓取虚拟屏上一块物理像素矩形。
///
/// `x`/`y` 是虚拟屏绝对坐标（可为负，取决于多屏布局）。Windows 的快速路径
/// 失败时自动回退到整屏抓取，保证功能可用而不是直接报错。
pub fn capture_region(x: i32, y: i32, width: u32, height: u32) -> Result<RgbaImage> {
    if width == 0 || height == 0 {
        bail!("抓取区域为空");
    }

    #[cfg(windows)]
    {
        // 两重前置条件，缺一不可：
        // 1. 负坐标不确保 `BitBlt` 从虚拟屏负半轴取到内容（旧版实现就没验证过），
        //    保持既有取舍，宁可慢一点也不冒险；
        // 2. 矩形必须完全落在虚拟屏内，否则 `BitBlt` 静默裁剪出黑边。
        let inside = virtual_screen()
            .map(|screen| x >= 0 && y >= 0 && screen.contains(x, y, width, height))
            .unwrap_or(false);
        if inside {
            match windows_region(x, y, width, height) {
                Ok(image) => return Ok(image),
                Err(err) => {
                    // 少数远程桌面/受限桌面会拒绝 BitBlt；回退整屏抓取，宁可慢也不失败。
                    if crate::config::debug_enabled() {
                        eprintln!("capture: region BitBlt 失败，回退整屏: {err:#}");
                    }
                }
            }
        } else {
            crate::debug_log!(
                "capture: 区域 ({x}, {y}) {width}x{height} 不在虚拟屏内或坐标为负，回退整屏"
            );
        }
    }

    let screen = crate::capture::capture_all()?;
    let left = x as i64 - screen.x as i64;
    let top = y as i64 - screen.y as i64;
    let right = left + width as i64;
    let bottom = top + height as i64;
    if left < 0
        || top < 0
        || right > screen.image.width() as i64
        || bottom > screen.image.height() as i64
    {
        bail!(
            "滚动抓取区域超出屏幕：({x}, {y}) {width}x{height}，屏幕 {}x{}",
            screen.image.width(),
            screen.image.height()
        );
    }
    Ok(imageops::crop_imm(
        screen.image.as_ref(),
        left as u32,
        top as u32,
        width,
        height,
    )
    .to_image())
}

/// GDI 必须填满全部扫描线；只返回非零行数仍可能留下未初始化黑行。
#[cfg(windows)]
fn gdi_read_complete(copied: i32, lines: i32, height: u32) -> bool {
    copied != 0 && lines == height as i32
}

/// Windows：`GetWindowDC(GetDesktopWindow())` + `BitBlt` 到内存位图，再 `GetDIBits` 取 BGRA。
///
/// 不能用 `GetDC(NULL)`（屏幕 DC）：云桌面/远程会话里屏幕 DC 读到的可能是合成的静态
/// 桌面（只有壁纸或滚动开始前的旧帧），`BitBlt` 每帧都成功却永远返回同一张图，滚动
/// 采样全部记成「无变化」，结束时就退回原选区。桌面窗口 DC 与 xcap 初始截图走同一条
/// 重定向合成路径，能看到窗口内容（GPU/GL 渲染的窗口也一样），并且仍然只拷贝选区。
///
/// 所有 GDI 对象都在返回前释放；失败路径也保证释放，避免句柄泄漏。
#[cfg(windows)]
fn windows_region(x: i32, y: i32, width: u32, height: u32) -> Result<RgbaImage> {
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits,
        GetWindowDC, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        SRCCOPY,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::GetDesktopWindow;

    unsafe {
        let desktop = GetDesktopWindow();
        let screen = GetWindowDC(desktop);
        if screen.is_null() {
            bail!("无法获取桌面窗口 DC");
        }
        let memory = CreateCompatibleDC(screen);
        if memory.is_null() {
            ReleaseDC(desktop, screen);
            bail!("无法创建内存 DC");
        }
        let bitmap = CreateCompatibleBitmap(screen, width as i32, height as i32);
        if bitmap.is_null() {
            DeleteDC(memory);
            ReleaseDC(desktop, screen);
            bail!("无法创建兼容位图");
        }
        let old = SelectObject(memory, bitmap);
        if old.is_null() {
            // 没选进去就不能 BitBlt/绘制；直接失败，交给上层回退整屏。
            DeleteObject(bitmap);
            DeleteDC(memory);
            ReleaseDC(desktop, screen);
            bail!("无法把位图选入内存 DC");
        }

        // 逐像素拷贝选区；源坐标是虚拟屏物理坐标。
        let copied = BitBlt(
            memory,
            0,
            0,
            width as i32,
            height as i32,
            screen,
            x,
            y,
            SRCCOPY,
        );

        // MSDN 明确要求：位图仍被 `SelectObject` 选入 DC 时调用 `GetDIBits` 是未定义行为。
        // 实际后果是部分驱动/远程桌面直接返回 0 行（调用方悄悄回退整屏抓取）。
        // 因此读取像素之前先把 DC 还原成原对象，让 bitmap 处于「未被选中」状态。
        SelectObject(memory, old);

        let mut pixels = vec![0u8; width as usize * height as usize * 4];
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width as i32;
        // 负高度 = 自上而下的行序，正好匹配 RgbaImage。
        info.bmiHeader.biHeight = -(height as i32);
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;

        let lines = if copied != 0 {
            GetDIBits(
                memory,
                bitmap,
                0,
                height,
                pixels.as_mut_ptr().cast(),
                &mut info,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };

        // 成功与失败路径都要释放这三个 GDI 对象；bitmap 已从 DC 中退出，可以直接删。
        DeleteObject(bitmap);
        DeleteDC(memory);
        ReleaseDC(desktop, screen);

        if !gdi_read_complete(copied, lines, height) {
            // 部分驱动会返回成功但只填了若干扫描线；其余像素仍是未初始化内容，
            // 直接接受会在长图里留下黑行，必须回退到整屏抓取。
            bail!("BitBlt/GetDIBits 未读满选区：{lines}/{}", height);
        }

        // GDI 返回 BGRA 且 alpha 为 0；换回 RGBA 并补满不透明度。
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        RgbaImage::from_raw(width, height, pixels).context("GDI 抓屏尺寸不一致")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn gdi_requires_every_scanline_to_be_read() {
        assert!(gdi_read_complete(1, 1080, 1080));
        assert!(!gdi_read_complete(1, 1079, 1080));
        assert!(!gdi_read_complete(1, 1, 1080));
        assert!(!gdi_read_complete(0, 1080, 1080));
    }

    /// 单屏 1920×1080，原点在 (0, 0)。
    fn single() -> VirtualScreen {
        VirtualScreen {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }
    }

    #[test]
    fn rect_fully_inside_the_virtual_screen_is_accepted() {
        let screen = single();
        assert!(screen.contains(0, 0, 1920, 1080));
        assert!(screen.contains(100, 200, 800, 600));
        // 贴着右下角、但不越界。
        assert!(screen.contains(1920 - 1, 1080 - 1, 1, 1));
    }

    #[test]
    fn rect_crossing_any_edge_is_rejected() {
        let screen = single();
        // 右边界多出 1 像素：BitBlt 会静默裁剪，必须拒绝。
        assert!(!screen.contains(100, 100, 1821, 100));
        assert!(!screen.contains(1800, 100, 121, 100));
        // 下边界越界。
        assert!(!screen.contains(100, 1000, 100, 81));
        // 负数起点（单屏布局下不存在）。
        assert!(!screen.contains(-1, 0, 100, 100));
        assert!(!screen.contains(0, -1, 100, 100));
        // 整块在屏外。
        assert!(!screen.contains(5000, 5000, 10, 10));
        // 空矩形。
        assert!(!screen.contains(10, 10, 0, 10));
        assert!(!screen.contains(10, 10, 10, 0));
    }

    #[test]
    fn virtual_screen_origin_is_respected_for_multi_monitor_layouts() {
        // 主屏右侧再挂一块，虚拟屏起点是负坐标的常见形态。
        let screen = VirtualScreen {
            x: -1920,
            y: -200,
            width: 3840,
            height: 1280,
        };
        assert!(screen.contains(-1920, -200, 1920, 1080));
        assert!(screen.contains(0, 0, 1920, 1080));
        assert!(!screen.contains(-1921, 0, 100, 100));
        assert!(!screen.contains(0, 1080, 100, 101));
    }

    #[test]
    fn huge_geometry_does_not_overflow() {
        // 极端输入（接近 i32::MAX）不能因为相加溢出而误判为「在里面」。
        let screen = single();
        assert!(!screen.contains(i32::MAX, 0, 100, 100));
        assert!(!screen.contains(0, 0, u32::MAX, u32::MAX));
    }
}
