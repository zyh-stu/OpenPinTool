# 开发环境（Ubuntu 26.04.1 LTS 版 / Windows 版）

本项目同时维护两个平台版本：

- **Ubuntu 26.04.1 LTS 版**：在 Ubuntu 26.04.1 LTS（GNOME Wayland）上开发，代码和平台取舍见 [`DESIGN.md`](../DESIGN.md)。
- **Windows 版**：2026-10 起在 Windows 上开发，目标对齐 Windows 原生 Win32 行为。

构建命令、依赖和打包方式见 [`pin-tool/README.md`](../pin-tool/README.md)；平台改动约束见 [`AGENTS.md`](../AGENTS.md)，Ubuntu 发布回归见 [`linux-verification.md`](linux-verification.md)。

## 1. 工具链基线

| 组件 | 要求 / 基线 | Windows | Ubuntu 26.04.1 LTS |
| --- | --- | --- | --- |
| Rust | 1.85+（stable） | `stable-x86_64-pc-windows-msvc`（当前 1.99.1） | 系统现有 stable |
| 链接器 / C 工具链 | 随平台 | VS Build Tools 2022（MSVC 14.44）+ Windows SDK 10.0.26100 | 见 README「构建」的系统依赖 |

仓库内 `pin-tool/.cargo/config.toml` 已把 crates.io 指向国内镜像 `rsproxy.cn`（仅对本项目生效），并配置了重试与 Windows 静态 CRT；无需再改用户级 Cargo 配置。

## 2. Windows 版开发环境（当前）

### 2.1 Rust 工具链

- rustup：`D:\sdk\rust\rustup`（工具链）、`D:\sdk\rust\cargo`（cargo/bin 与缓存）。
- 用户环境变量：`RUSTUP_HOME`、`CARGO_HOME`、`PATH` 追加 `D:\sdk\rust\cargo\bin`；
  `RUSTUP_DIST_SERVER=https://rsproxy.cn`、`RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup`。
- VS Build Tools 2022：MSVC 14.44 + Windows SDK 10.0.26100；Rust 使用
  `stable-x86_64-pc-windows-msvc`。
- 构建：`cargo build --release`（控制台入口）；发布包用
  `cargo build --release --features windows-gui` 或 `packaging\package-windows.ps1`。
- 网络：cargo 可能误走未启动的 `127.0.0.1:7897` 代理；用户环境已设
  `NO_PROXY=rsproxy.cn`，脚本里也会显式设置。

### 2.2 Ubuntu 26.04.1 LTS 端

Ubuntu 端是已有开发环境，直接使用仓库内配置即可：

- Rust 工具链与系统构建依赖按 README「构建」检查；默认 features 包含 Wayland ScreenCast/PipeWire，
  无该依赖的环境用 `cargo build --release --no-default-features`。
- 日常自动检查：`cargo test --locked`、`cargo check --all-targets --locked`；发布回归清单见
  [`linux-verification.md`](linux-verification.md)。
- UOS 20（Debian 10 容器 + glibc 2.28）绿色包构建单独见 [`uos20-build.md`](uos20-build.md)，不在当前主机直接编译。

## 3. CI（GitHub Actions）

仓库 `zyh-stu/OpenPinTool` 的 workflow 在 `.github/workflows/`：

| Workflow | 运行环境 | 覆盖范围 |
| --- | --- | --- |
| `build-windows.yml` | `windows-latest`（原生 MSVC） | 单测 + `windows-gui` 发布包 + 包内 SHA256 校验 |
| `build-ubuntu.yml` | `ubuntu-26.04` | `packaging/verify-linux.sh` + release 构建冒烟 |
| `build-uos20.yml` | `debian:10-slim` 容器 | glibc 2.28 构建、单测、GLIBC/动态库断言、绿色包 |

- CI 只覆盖自动检查与打包；交互回归（截图、贴图、热键、托盘、portal）仍必须在对应实机完成，见第 2 节与 [`linux-verification.md`](linux-verification.md)。
- 推 `v*` 标签时，`build-windows`、`build-uos20` 与 `build-ubuntu` 会把各自的发布包（zip / tar.gz）发布到 GitHub Releases；`main`/PR 只保留 Actions artifacts。
- 三个 workflow 使用 Node.js 24 版本的官方 actions（checkout v7、upload-artifact v7、download-artifact v8、cache v6），避免 GitHub runner 的 Node.js 20 弃用警告。
- CI 的任务副本会把 `.cargo/config.toml` 的 `rsproxy.cn` 源替换临时删掉、改用官方 crates.io（境外 runner 访问国内镜像不稳定），本地开发配置不变。
- 公开仓库的 GitHub-hosted runner 不计费；只有私有仓库才按额度计费（Windows runner 单价高于 Linux）。
