//! Windows 无控制台入口：自启与 daemon 派生的截图/贴图/首选项使用。
//!
//! 与 `pin-tool.exe` 共用同一份逻辑；CLI 仍应使用控制台入口，避免管道/重定向失效。

#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    pin_tool::entry();
}
