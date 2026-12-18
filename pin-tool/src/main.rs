//! 控制台入口：CLI 与手动排错使用。
//!
//! 真正的命令分发在库的 `entry` 里，与 `pin-toolw.exe` 共用同一份逻辑。

fn main() {
    pin_tool::entry();
}
