//! 把应用图标与版本信息嵌进 Windows exe。
//!
//! 为什么需要这个脚本：资源管理器、任务栏、Alt-Tab 给 `pin-toolw.exe` 显示的是
//! exe 里的 `RT_GROUP_ICON` 资源；运行时的 `ViewportBuilder::with_icon` 只影响
//! 窗口本身（贴图窗口还带 `with_taskbar(false)`，根本不进任务栏）。两者缺一
//! 都会看到「一半图标」。
//!
//! 只在目标平台是 Windows 时执行：Linux 构建不依赖 `rc.exe` / `windres`，
//! `winresource` 本身是纯 Rust，在没有资源编译器的机器上也能编译通过。
fn main() {
    println!("cargo:rerun-if-changed=assets/app-icon.ico");
    println!("cargo:rerun-if-changed=build.rs");

    // 用 Cargo 给的目标平台而不是 `cfg!(windows)`：后者描述的是构建脚本自己
    // 所在的平台，交叉编译时会判错。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/app-icon.ico");
    // 其余字段（FileVersion / ProductVersion 等）由 winresource 从 Cargo 的
    // 环境变量推断，版本号只维护 `Cargo.toml` 一处。
    res.set("ProductName", "Pin Tool");
    res.set("FileDescription", "Pin Tool - 截图与贴图工具");
    res.set("LegalCopyright", "MIT License");

    if let Err(err) = res.compile() {
        // 编译失败通常是缺 Windows SDK / MinGW 资源编译器。直接 `panic!` 会让
        // 只想跑 `cargo test` 的人也卡住，这里降级成警告：exe 仍然可用，只是
        // 图标回落到系统默认。
        println!("cargo:warning=嵌入 exe 图标失败（{err}）；exe 将没有应用图标");
    }
}
