//! 诊断：查询标题为「贴图」的本进程 pin 窗口的 SHAPE 输入区域矩形。
//! 用法（X11/XWayland 会话）：`cargo run --example pin_shape_probe`。
//! 输出 `INPUT rects=N bounds=...`；N=0 表示整窗可点（未挖洞）。

// `x11rb` 只在 Linux 目标上声明为依赖，而 `cargo test` 会构建 examples，
// 所以必须按平台门控，否则 Windows 构建找不到该 crate 直接失败。
#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use x11rb::connection::Connection;
    use x11rb::protocol::shape::{ConnectionExt as ShapeExt, SK};
    use x11rb::protocol::xproto::ConnectionExt as XprotoExt;

    let (conn, screen_num) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let mut stack = vec![root];
    while let Some(w) = stack.pop() {
        let name = conn
            .get_property(
                false,
                w,
                x11rb::protocol::xproto::AtomEnum::WM_NAME,
                x11rb::protocol::xproto::AtomEnum::STRING,
                0,
                256,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .unwrap_or_default();
        if name == "贴图" {
            let reply = conn.shape_get_rectangles(w, SK::INPUT)?.reply()?;
            let rects = reply.rectangles;
            let bounds = rects.iter().fold((0i32, 0i32, 0i32, 0i32), |acc, r| {
                (
                    acc.0,
                    acc.1,
                    acc.2.max(r.x as i32 + r.width as i32),
                    acc.3.max(r.y as i32 + r.height as i32),
                )
            });
            println!(
                "INPUT window=0x{w:x} rects={} bounds={:?}",
                rects.len(),
                bounds
            );
            return Ok(());
        }
        if let Ok(c) = conn.query_tree(w) {
            if let Ok(r) = c.reply() {
                stack.extend(r.children);
            }
        }
    }
    println!("pin window not found");
    Ok(())
}

/// 非 Linux 目标没有 SHAPE/`x11rb`，保留一个可编译的空入口。
#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("pin_shape_probe 只在 Linux（X11/XWayland）会话可用");
}
