//! 应用图标：exe 资源、窗口图标、托盘图标共用 `assets/app-icon.png` 这一份母版。
//!
//! 为什么运行时还要解码一次 PNG，而不是在代码里存像素表：
//! - 三种消费者要的格式不同：egui 窗口图标要 RGBA，Windows 托盘（`tray-icon`）
//!   要 RGBA，Linux 托盘（`ksni`）要 ARGB32；存一份 PNG，三种顺序都能现算。
//! - 换图标只改 `packaging/make-icon.py` 一处，不会留下「exe 换了、托盘还是旧的」。
//!
//! exe 里的图标由 `build.rs` 用同一批几何生成的 `assets/app-icon.ico` 嵌入，
//! 两边都源自 `make-icon.py`，不要手工替换其中一份。

use eframe::egui;

/// 母版（512×512，RGBA，圆角外透明）。重新生成：`python packaging/make-icon.py`。
const ICON_PNG: &[u8] = include_bytes!("../assets/app-icon.png");

/// 解码并按 `size` 缩放到正方形 RGBA8（每像素 4 字节，行优先）。
///
/// `size` 只会在启动路径上出现个位数次，解码开销可以忽略；不值得为它加缓存。
pub fn rgba(size: u32) -> Vec<u8> {
    let size = size.max(1);
    let image = image::load_from_memory_with_format(ICON_PNG, image::ImageFormat::Png)
        .expect("内嵌的 assets/app-icon.png 必须能被解码");
    image
        .resize_exact(size, size, image::imageops::FilterType::Lanczos3)
        .to_rgba8()
        .into_raw()
}

/// egui 窗口图标（任务栏、Alt-Tab 的窗口级图标）。
pub fn window_icon(size: u32) -> egui::IconData {
    egui::IconData {
        rgba: rgba(size),
        width: size,
        height: size,
    }
}

/// Linux 托盘用的 ARGB32（StatusNotifierItem 规定的网络字节序：A,R,G,B）。
#[cfg(target_os = "linux")]
pub fn argb(size: u32) -> Vec<u8> {
    let mut data = rgba(size);
    for pixel in data.chunks_exact_mut(4) {
        pixel.rotate_right(1);
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_to_opaque_square() {
        let data = rgba(32);
        assert_eq!(data.len(), 32 * 32 * 4);
        // 四角是圆角外的透明区，中心必须是不透明的品牌蓝。
        assert_eq!(data[3], 0, "左上角应该是透明的圆角外区域");
        let center = ((16 * 32) + 16) * 4;
        assert_eq!(data[center + 3], 255, "中心像素必须不透明");
    }

    #[test]
    fn ico_contains_the_sizes_windows_asks_for() {
        let ico = include_bytes!("../assets/app-icon.ico");
        assert_eq!(&ico[0..4], &[0, 0, 1, 0], "必须是 ICO 容器（type = 1）");
        let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
        let sizes: Vec<u16> = (0..count)
            .map(|i| {
                let entry = 6 + 16 * i;
                // 目录里 256 用 0 表示。
                match ico[entry] as u16 {
                    0 => 256,
                    value => value,
                }
            })
            .collect();
        for expected in [16, 24, 32, 48, 256] {
            assert!(sizes.contains(&expected), "ICO 缺少 {expected}px：{sizes:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn argb_swaps_channels() {
        let rgba = rgba(8);
        let argb = argb(8);
        assert_eq!(argb[0], rgba[3]);
        assert_eq!(argb[1], rgba[0]);
        assert_eq!(argb[3], rgba[2]);
    }
}
