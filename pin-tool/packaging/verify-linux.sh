#!/usr/bin/env bash
# 在独立 Ubuntu 环境执行的基础验证。
#
# 为什么单独成一个脚本：Linux 专属模块（X11/GNOME/Wayland/portal）在 Windows
# 宿主上根本不会编译，必须在项目约定的 Ubuntu 机器上跑；脚本只做自动化部分，
# 涉及窗口/菜单/portal 授权的项目仍需按 docs/linux-verification.md 手动回归。
set -euo pipefail
cd "$(dirname "$0")/.."

echo "== cargo test --locked =="
cargo test --locked

echo "== cargo check --all-targets --locked =="
cargo check --all-targets --locked

# Clippy 只作信息参考：仓库仍有一批历史 lint，未作为当前门禁。
echo "== cargo clippy --all-targets --locked（信息参考）=="
cargo clippy --all-targets --locked || true

echo "== 通过：自动检查完成，请继续手动回归 docs/linux-verification.md =="
