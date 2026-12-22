#!/usr/bin/env bash
# 打 Linux 绿色包（面向 UOS 20 / X11 的 glibc 2.28 基线）。
#
# 为什么需要这个脚本：UOS 内网云桌面没有 Rust 工具链，只能在同 ABI 的构建环境
# （Debian 10 / glibc 2.28）里编好再整体拷过去。手工 install 容易漏桌面文件，
# 也容易把调试产物混进包里。
#
# 用法（仓库的 pin-tool/ 目录下）：
#   cargo build --release --no-default-features
#   packaging/package-linux.sh
# 产物在 dist/：pin-tool-<版本>-uos20-x86_64.tar.gz（无需 root，解压即可运行）。
#
# 注意：脚本只负责打包，不保证构建环境的 glibc 足够旧；发布前用
#   readelf --version-info target/release/pin-tool | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail
# 检查最高符号版本不超过目标系统的 glibc。
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
BIN=${BIN:-target/release/pin-tool}
OUT=${OUT:-dist}
NAME="pin-tool-$VERSION-uos20-x86_64"

if [[ ! -x "$BIN" ]]; then
    echo "缺少可执行文件 $BIN，请先构建（建议 --no-default-features）" >&2
    exit 1
fi

rm -rf "$OUT/$NAME" "$OUT/$NAME.tar.gz"
mkdir -p "$OUT/$NAME"

# 绿色包：二进制 + 桌面文件 + 图标 + 安装脚本。
install -m 0755 "$BIN" "$OUT/$NAME/pin-tool"
install -m 0644 packaging/pin-tool.desktop "$OUT/$NAME/"
install -m 0644 packaging/pin.tool.PinTool.desktop "$OUT/$NAME/"
install -m 0644 packaging/pin-tool-autostart.desktop "$OUT/$NAME/"
install -m 0644 assets/app-icon.png "$OUT/$NAME/pin-tool.png"
# 三端发布包共用同一份用户手册，源码只在 packaging/USER-MANUAL.txt 维护。
install -m 0644 packaging/USER-MANUAL.txt "$OUT/$NAME/"

cat > "$OUT/$NAME/install.sh" <<'EOF'
#!/usr/bin/env bash
# 把绿色包装进当前用户目录，不需要 root。
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
prefix=${PREFIX:-$HOME/.local}
install -d "$prefix/bin" "$HOME/.local/share/applications" \
    "$HOME/.local/share/icons/hicolor/512x512/apps"
install -m 0755 "$here/pin-tool" "$prefix/bin/pin-tool"
install -m 0644 "$here/pin-tool.png" \
    "$HOME/.local/share/icons/hicolor/512x512/apps/pin-tool.png"
# 桌面文件的 Exec/Icon 改成绝对路径：内网机器的 PATH 不一定包含
# ~/.local/bin，图标也直接指向随包文件，不依赖系统主题图标。
for name in pin-tool.desktop pin.tool.PinTool.desktop; do
    sed -e "s|^Exec=pin-tool daemon|Exec=$prefix/bin/pin-tool daemon|" \
        -e "s|^Icon=.*|Icon=$HOME/.local/share/icons/hicolor/512x512/apps/pin-tool.png|" \
        "$here/$name" > "$HOME/.local/share/applications/$name"
done
echo "已安装到 $prefix/bin/pin-tool"
echo "启动：$prefix/bin/pin-tool daemon"
EOF
chmod 0755 "$OUT/$NAME/install.sh"

cat > "$OUT/$NAME/README-UOS.txt" <<EOF
pin-tool $VERSION（UOS 20 / X11 兼容包）
=========================================

适用：UOS 20 / Deepin 20 等 x86_64、glibc 2.28 及以上的 X11 会话。
本包是 X11-only 构建：不包含 Wayland 截屏回退，也不依赖 libpipewire-0.3.so.0。
运行需要 OpenGL 2.1+（Mesa 软件渲染也可）和系统中文字体（Noto Sans CJK / 文泉驿）。

包内文件
--------
  pin-tool           可执行文件（托盘守护进程与命令行共用）
  install.sh         可选：安装到当前用户 ~/.local，并创建应用菜单项
  USER-MANUAL.txt    用户使用手册（精简版）：功能用法、快捷键、OCR、配置修改与排障先看它
  README-UOS.txt     本文件
  *.desktop、pin-tool.png

快速开始
--------
  ./pin-tool --help
  ./pin-tool daemon        # 托盘常驻，F1 截图、F3 贴图；也可直接 ./pin-tool
  ./pin-tool snip          # 只截一张图

安装到当前用户（可选）
----------------------
  ./install.sh
  ~/.local/bin/pin-tool daemon
安装后也可从应用菜单启动 pin-tool。升级时解压新包并重新运行 ./install.sh，
再从托盘菜单「退出」旧程序并从桌面重新打开，让新版本接管热键。

卸载
----
  删除 ~/.local/bin/pin-tool、~/.local/share/applications/pin-tool.desktop、
  ~/.local/share/applications/pin.tool.PinTool.desktop 以及
  ~/.local/share/icons/hicolor/512x512/apps/pin-tool.png。
  配置（~/.config/pin-tool）与历史（~/.local/share/pin-tool）按需删除；
  如开启过开机自启，请先在首选项里关闭。
EOF

tar -C "$OUT" -czf "$OUT/$NAME.tar.gz" "$NAME"

echo "已生成："
echo "  $OUT/$NAME.tar.gz"
