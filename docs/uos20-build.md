# UOS 20（专业版 1050）构建与打包

## 目标基线

| 项目 | 值 |
| --- | --- |
| 系统 | 统信桌面操作系统 V20 专业版 1050（Debian 10 底） |
| 架构 | x86_64（内核 `4.19.0-amd64-desktop`） |
| C 库 | glibc 2.28 |
| 桌面 | DDE，默认 X11 会话 |

内核 4.19 不是阻碍：程序用到的系统调用都有旧内核回退。真正的硬约束是
**glibc 2.28**：在更新系统上构建的二进制会引用更高的 `GLIBC_*` 符号，UOS
加载器直接拒绝启动。

## 构建

在 Debian 10（glibc 2.28）环境中构建，不要在 UOS 目标机上装 Rust：

```bash
# 例：docker run -it --rm -v "$PWD:/src" -w /src/pin-tool debian:10-slim bash
cargo build --release --no-default-features
```

`--no-default-features` 关闭 `wayland-screencast`：不编译 PipeWire/ScreenCast
回退，也就不需要 `libpipewire-0.3-dev`。X11 截图、贴图、热键、托盘、剪贴板不受影响。

构建依赖（X11 路径）：

```bash
apt install build-essential pkg-config \
  libx11-dev libxcursor-dev libxi-dev libxrandr-dev libxkbcommon-dev libxkbcommon-x11-dev \
  libwayland-dev libgl1-mesa-dev libegl1-mesa-dev libdbus-1-dev \
  libxcb1-dev libxcb-randr0-dev libxcb-shape0-dev libxcb-xfixes0-dev libfontconfig1-dev
```

## 打包

```bash
BIN=target/release/pin-tool packaging/package-linux.sh
```

产物在 `dist/`：

- `pin-tool-<版本>-uos20-x86_64.tar.gz`：绿色包，解压即可直接运行，无需 root，
  不要求是单个可执行文件；目录内含主程序、桌面文件、图标、`install.sh`、
  `README-UOS.txt`（包内安装/卸载说明）和 `USER-MANUAL.txt`（三端共用的精简用户手册）。
  `install.sh` 只是可选的当前用户安装（复制到 `~/.local` 并改写桌面文件的绝对路径）。

## 发布前检查

```bash
# 最高 GLIBC 符号必须是 2.28 或更低
readelf --version-info target/release/pin-tool \
  | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail

# 不应再出现 libpipewire
readelf -d target/release/pin-tool | grep NEEDED

# 在 Debian 10 容器里冒烟
pin-tool --version
pin-tool --help
```

当前 X11-only 产物实测：最高 `GLIBC_2.28`；`NEEDED` 只有
`libdbus-1.so.3`、`libxcb.so.1`、`libdl.so.2`、`libgcc_s.so.1`、`librt.so.1`、
`libpthread.so.0`、`libm.so.6`、`libc.so.6`；`cargo test --no-default-features` 630 passed；绿色包解压后
`pin-tool --version` 正常。

## 已验证与未验证

已验证（Debian 10 / glibc 2.28 容器）：

- 编译、单元测试、CLI 启动；
- 绿色包解压运行与可选 `install.sh` 流程；
- 二进制 ABI 符号不超过 2.28。

未验证（必须在 UOS 20 实机/云桌面完成）：

- DDE 下的截图覆盖层、贴图、托盘、F1/F3 全局热键；
- Wayland 会话（本包是 X11-only，不包含 ScreenCast 回退）；
- OpenGL 能力（需要 OpenGL 2.1+，`glxinfo -B` 可查）。UOS 20 的 Xorg 1.20.4 会由
  程序自动切到 EGL（本地补丁 `vendor/glutin-winit`），避免 GLXBadContextTag。

## 已知限制

- 仅 X11 路径；UOS 20 默认就是 X11，Wayland 会话需要另测。
- 没有 PipeWire/ScreenCast，`PIN_TOOL_SCREENCAST_FALLBACK=1` 不会生效。
- 托盘依赖 DDE Dock 的 StatusNotifierItem 宿主；托盘不可用时热键仍工作。
