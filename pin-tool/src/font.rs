//! 在系统字体目录里找一个支持中文的字体，避免中文界面显示成方块。
//!
//! 不内嵌字体：启动时从平台标准字体目录加载一次。

use std::sync::OnceLock;

/// 找到的 CJK 字体文件与它在 TTC 里的 face index。
pub struct CjkFont {
    pub bytes: Vec<u8>,
    pub index: u32,
}

/// 已知包含简体中文字形的系统字体（路径, face index）。
const CANDIDATES: &[(&str, u32)] = &[
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 2),
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Medium.ttc", 2),
    ("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", 2),
    ("/usr/share/fonts/truetype/wqy/wqy-microhei.ttc", 0),
    ("/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc", 0),
    ("C:\\Windows\\Fonts\\msyh.ttc", 0),
    ("C:\\Windows\\Fonts\\msyh.ttf", 0),
    ("C:\\Windows\\Fonts\\simhei.ttf", 0),
    ("/System/Library/Fonts/PingFang.ttc", 0),
    ("/System/Library/Fonts/Hiragino Sans GB.ttc", 0),
    ("/System/Library/Fonts/STHeiti Light.ttc", 0),
];

pub fn cjk_font() -> Option<&'static CjkFont> {
    static FONT: OnceLock<Option<CjkFont>> = OnceLock::new();
    FONT.get_or_init(|| {
        for (path, index) in CANDIDATES {
            if let Ok(bytes) = std::fs::read(path) {
                // face index 越界时 epaint 会直接 panic（不同发行版的 TTC
                // 包含的 face 数不同），交给 egui 之前先用 ab_glyph 校验。
                if !bytes.is_empty()
                    && ab_glyph::FontRef::try_from_slice_and_index(&bytes, *index).is_ok()
                {
                    return Some(CjkFont {
                        bytes,
                        index: *index,
                    });
                }
            }
        }
        None
    })
    .as_ref()
}

/// 把 CJK 字体注册为两个 egui 字体族的回退。
pub fn install(ctx: &eframe::egui::Context) {
    use eframe::egui;

    let Some(font) = cjk_font() else {
        if crate::config::debug_enabled() {
            eprintln!("font: no CJK font found; falling back to egui default fonts");
        }
        return;
    };
    if crate::config::debug_enabled() {
        eprintln!(
            "font: CJK font loaded ({} bytes, face {})",
            font.bytes.len(),
            font.index
        );
    }
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "cjk".to_owned(),
        std::sync::Arc::new(egui::FontData {
            // `cjk_font()` 返回 `&'static`，直接借用即可：`Cow::Owned(clone)`
            // 会让每个窗口进程多驻留一份系统字体（本机 msyh.ttc 约 19MB）。
            font: std::borrow::Cow::Borrowed(font.bytes.as_slice()),
            index: font.index,
            tweak: Default::default(),
        }),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .push("cjk".to_owned());
    }
    ctx.set_fonts(fonts);
}
