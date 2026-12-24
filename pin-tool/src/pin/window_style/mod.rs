//! Windows 窗口样式子模块（与 `pin/x11_shape.rs` 对称）。

mod windows;

// `find_pin_window` 还要被 `save_dialog`（贴图、OCR、截图保存按钮共用）调用，
// 因此这些内部重新导出至少是 `pub(crate)`，不能让 `pin::find_pin_window` 的
// crate 级再导出变成“重新导出私有项”。
pub(crate) use windows::{
    apply_tool_window_style, find_menu_window, find_pin_window, install_menu_noactivate,
    install_pin_msglog, install_pin_popup_style, install_popup_creation_hook,
};
