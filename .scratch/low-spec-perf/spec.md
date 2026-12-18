# 低配环境性能优化待办

Status: open（P1–P5 待排期；2026-12-16 已先落地 4 项低风险优化）

目标环境（三端都必须可用，不能只照顾 UOS）：

| 平台 | 典型环境 | 重点约束 |
| --- | --- | --- |
| Windows 11 | 有 GPU 或企业云桌面无 GPU（glow + wgpu/D3D12 回退） | 共享绘制代码不能破坏透明/不透明两套后端；无 Windows 实机不能宣称通过 |
| Ubuntu | 26.04 / GNOME Wayland（含 XWayland 回退） | Wayland portal、全局热键、透明阴影路径保持原语义 |
| UOS 20 Pro 1050 | X11、Xorg 1.20.4、Mesa 19.2.6 llvmpipe、无合成器 | 软件渲染、无合成器、旧 Xorg EGL 优先路径 |

## 已完成基线（2026-12-16，feat/uos20-compat）

- 覆盖层压暗合并进背景纹理 tint，选区只重画选区范围；
- 1:1 背景纹理用 NEAREST，非 1:1 保留 LINEAR；
- toast 到期才唤醒一次，去掉 80/100ms 周期重绘；
- 贴图 resize settle 等待不再 16ms 轮询。
- Linux 验证：默认 feature `cargo test` 631 passed；Debian 10 `--no-default-features`
  627 passed；UOS 20 Pro 虚拟机已目检 F1/选区/贴图。
- 注意：这批共享绘制代码尚未在 **Windows 11** 实机回归，合入主分支前需补 Windows
  编译和交互验收。

## 通用守则

1. 每个工单独立提交，先补/保留单测；`cargo test`（默认 feature）与 Debian 10
   `--no-default-features` 两套都必须通过。
2. 共享代码改动按三端验收矩阵执行：Windows 11（MSVC 编译 + 对应交互）、Ubuntu
   （Wayland 会话 + XWayland）、UOS 20（X11 + llvmpipe，无合成器回退）。
3. 无对应实机时必须在工单和 CHANGELOG 明确写「未验证」，不能以 Linux 结果代替。
4. 不改变导出像素、历史索引 schema、崩溃安全（原子写 + fsync）和交互阈值；
   优化前后对比要写进各工单 Comments。
