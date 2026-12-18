//! Windows 窗口样式子模块（与 `pin/x11_shape.rs` 对称）。

mod windows;

pub(super) use windows::{
    apply_tool_window_style, find_menu_window, find_pin_window, install_menu_noactivate,
    install_pin_msglog, install_pin_popup_style, install_popup_creation_hook,
};
