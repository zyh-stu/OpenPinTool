# 项目约定：pin-tool

## 目录与权威来源

| 路径 | 作用 | 维护方式 |
| --- | --- | --- |
| `DESIGN.md` | 当前行为、平台取舍、关键不变式（**事实源**） | 随代码同步更新 |
| `README.md` | 用户使用说明（构建、快捷键、配置，仓库根目录便于 GitHub 展示） | 随用户可见行为更新 |
| `pin-tool/packaging/USER-MANUAL.txt` | 随发布包分发的精简用户手册（三端共用唯一来源） | 随用户可见行为更新；打包脚本必须带入产物 |
| `CHANGELOG.md` | 版本差异（Keep a Changelog） | 只追加；已发布条目仅可压缩，不改事实 |
| `docs/pitfalls.md` | 可复用教训（现象 → 根因 → 规则） | 只追加 |
| `docs/dev-environment.md` | 双平台工具链基线 | 换环境时更新 |
| `docs/linux-verification.md` | 独立 Ubuntu 环境的自动/手动回归清单 | 平台相关改动后更新 |
| `.scratch/<feature>/` | 活跃规格与工单 | 完成后归档（归档不随本仓库分发） |
| `pin-tool/` | Rust 实现（`target/release/pin-tool`） | |

检索顺序：**行为看 `DESIGN.md`，用法看 README，为什么看 `DESIGN.md` +
`docs/pitfalls.md`**；历史快照与归档不随本仓库分发。
同一事实只写一处，其余位置用链接，不复制数值与流程。

## 实现规则

1. **平台差异必须显式区分（Windows vs Ubuntu）**
   - 任何交互/窗口/输入/抓屏相关的改动，先分别确认两个平台的行为：
     Windows（Win32/DWM/层叠窗口）与 Ubuntu（Wayland 原生 / XWayland / X11）。
     不能因为一个平台的验证通过就假设另一个平台可用；共享代码里的
     `cfg(windows)` / `cfg(target_os = "linux")` 边界要写清理由。
   - 平台能力差异（置顶、透明、窗口层级、输入区域、快捷键、portal 权限）
     必须在 `DESIGN.md` 或 `README.md` 记录，并在 CHANGELOG 里注明验证范围
     （例如「Windows 未实机回归」）。
   - 验证同样分平台：Linux 改动至少覆盖 Wayland 会话 + XWayland 下的贴图；
     Windows 行为不因共享代码改动而回退（至少 `cargo build`/单测，条件允许时实机）。
   - 已知易错点：X11 与 XWayland 不是一回事；Wayland 无窗口定位/置顶协议；
     X11 的 `WM_TRANSIENT_FOR`/SHAPE 在 Wayland 原生下不存在；portal
     授权与窗口层级在两类会话中完全不同。
   - **禁止用本机 WSL（或任何本地 Linux 环境）构建、验证或清理**：不得运行 `wsl`、
     不得经 `\\wsl$` 读写、不得在 WSL 里 `cargo check/test`，也不要用它代替独立
     Ubuntu 机器做发布验证。Ubuntu 验证只在项目约定的独立 Ubuntu 环境执行；Windows
     宿主上编译不了的 Linux 模块标注「未验证」，由用户在 Ubuntu 端执行。
   - Linux 自动检查用 `pin-tool/packaging/verify-linux.sh`，手动回归按
     `docs/linux-verification.md`；结果写进 CHANGELOG 的验证范围。

2. **行为以既有设计记录为准**
   - 新增或修改交互前，先在 `DESIGN.md` 与 `docs/pitfalls.md` 里查找已记录的依据；
     文档未覆盖的部分按本项目既有取舍处理，并标注「未知」，不要凭印象声称与基线一致。
   - 结论要区分「观察」「推断」「未知」；没有记录就直说。
   - 平台限制与已记录行为冲突时（例如 GNOME Wayland 没有窗口置顶协议），保留语义，
     在 README 记录偏差、取舍和可切换的配置。

3. **代码注释用中文**
   - 模块、公开函数、非直观逻辑必须有中文注释，解释「为什么这么做」，不要复述代码。
   - 平台兼容、信号 / IPC、窗口层级、缩放换算、权限等易错处，要写清约束和副作用。

4. **其他约定**
   - 界面文案使用中文。
   - 全局热键只有「截图」「贴图」两个动作，默认 `F1` / `F3`，可在首选项里改键；不新增第三个动作。
   - 改动后运行 `cargo test`；涉及抓屏 / 窗口行为时在 Windows 实机或独立 Ubuntu 环境
     （Xvfb 或实机）验证并记录结果。不要在本机搭 Xvfb 或其它 Linux 环境。
   - **涉及鼠标交互的验证不得用自动脚本注入**（xdotool / ydotool / XTest / XWayland EI）：
     - 这类注入会经 Xwayland 的 EI portal 触发系统「远程控制」授权弹窗，用户拒绝后
       注入会被静默拦截，验证结果与真实操作不一致（实测中已多次造成误判）；
     - 菜单点击、拖拽、滚轮、悬停等交互，一律**通知用户手动验证**，并说明预期现象
       与如何回报；自动化只用于不依赖指针的检查（窗口树、SHAPE 区域、日志、单测）。
   - 踩到新的平台/调试坑时，先把「现象 → 根因 → 规则」写进 `docs/pitfalls.md`，再改代码；
     长期有效的日志判定值也同步到那篇的第 6 节。

## 版本与提交

- **版本号规则**：代码改动必须同步更新 `pin-tool/Cargo.toml` 的 `version`
  （同时更新 `Cargo.lock`、CHANGELOG 与包/文档中的版本引用）；版本号决定发布包
  （`.zip`）文件名与包内 README 的版本。默认规则：
  - 修改 bug、优化、重构、兼容性/文案微调：只升补丁号 `0.0.1`（如 `1.2.1` → `1.2.2`）；
  - 新增功能或用户可见行为变化：升次版本号 `0.1.0`（如 `1.2.2` → `1.3.0`）；
  - 非用户明确要求，不升主版本号 `1.0.0`（如 `1.x.y` 不升到 `2.0.0`）。
- **CHANGELOG 必须同步维护**：在 `CHANGELOG.md` 的 `[未发布]` 下按「新增 / 变更 /
  修复 / 移除」记录；发布时把该段改成 `## [x.y.z] - 日期`，再新开一个空的 `[未发布]`。
- **CHANGELOG 只写用户可见的变化**：每个版本条目控制在 15 行以内，只记行为变化、
  破坏性变更和一句话验证范围（平台 + 实际验证到哪一步）。函数名、`WM_*` 消息、
  ms 级基准、逐个测试名、模块行数一律写进提交信息正文或 `docs/pitfalls.md`，
  不要进 CHANGELOG。理由：该文件每个 feature 都会被读写一次，正文越厚，
  读取成本和检索噪声越高；实现细节在 `git log` 里本来就有。
- **版本内校验发现的问题不进 CHANGELOG**：发布前自测/实机验收中发现并当场修复的问题，
  只是把本次版本做到可发布，不是相对上一发布版本的用户可见差异；修复过程写进
  commit message，不写进该版本的「修复」条目，也不要在验证范围里展开细节。
- **读 CHANGELOG 只读 `[未发布]` 段**：更新条目时只看表头到第一个 `## [` 之间的内容，
  不要整读文件。需要回溯旧版本时用 `git log --grep` 或 `git show` 取当时提交，
  不要靠翻 CHANGELOG 猜实现。
- **提交后推送到远程**：`git push origin main`（远程使用 SSH），不要把提交只留在本地。
  推送前确认 `git status` 干净、`cargo test` 通过。
- **非用户要求不主动创建或推送 tag**：只有用户明确要求发布/打 tag 时才执行
  `git tag` / `git push --tags` 或触发对应的发布流程；升版本号、写 CHANGELOG 只是
  代码内的发布准备，不等于可以自动打 tag。
- **打 tag 前必须校验 GitHub Actions 与 CHANGELOG**：目标提交（对应代码）的
  GitHub Actions 必须全部成功（至少 `build-ubuntu`、`build-uos20`、`build-windows`，
  以目标分支/提交的实际运行结果为准），且 `CHANGELOG.md` 已更新并把 `[未发布]`
  归档为对应版本（`## [x.y.z] - 日期`）且新开空 `[未发布]`，才允许 `git tag`。
  顺序固定为：推送代码并等待 CI 全绿 → 更新/提交 CHANGELOG 并推送 → 打 tag 并推送。
  若打 tag 后发现该 tag 的 CI 失败，先修复并把修复推到 `main`，再将 tag 重新指向
  通过 CI 的提交并重新推送，不能保留指向失败提交的 tag。
- **修复类改动尽量在独立分支进行**：从最新 `main` 新建 `fix/<主题>` 分支开发，
  修好并验证通过（单测 + 对应平台实机回归）后再合并回 `main` 并推送；不要直接在
  `main` 上改 bug。小范围文档/配置修正可直接在 `main` 提交，同样遵循上面的推送规则。

## 打包与安装（每次打包都要做完）

打包不是终点：**打包 → 同步到安装目录 → 启动** 必须一次做完，否则用户跑的还是旧版本。

1. **打包**：`pin-tool\packaging\package-windows.ps1`，产物 `pin-tool\target\pin-tool-<版本>-windows-x64.zip`。
   打包前先退出正在运行的 daemon（`target\release\pin-toolw.exe` 被占用时 cargo 无法覆盖链接产物）。
   发布包必须带上 `packaging/USER-MANUAL.txt`（包内同名）；三个平台的打包脚本 / CI 都会校验，
   平台专属的 `README-Windows.txt` / `README-UOS.txt` 只写本包文件、启动、校验与卸载等差异。
2. **同步**：把 zip 解压覆盖到安装目录 **`D:\tools\pin-tool`**，
   并用包里的 `SHA256.txt` 校验 `pin-tool.exe` / `pin-toolw.exe`。
   安装目录**不带版本号**；版本号写在包内 `README-Windows.txt` 的第一行。
3. **启动**：从安装目录启动 `pin-toolw.exe --debug`（托盘常驻、无控制台），然后确认三件事：
   - 进程路径在安装目录下；
   - `%LOCALAPPDATA%\pin-tool\runtime\hotkeys.json` 里 F1/F3 的 `actual` 与 `configured` 一致且 `error` 为 `null`；
   - `%LOCALAPPDATA%\pin-tool\debug.log` 末尾有本次启动的 `debug log: ...` 与 `==== pin-tool 启动 ====`。

安装目录**不保留备份**（`bak\` 已清理）。需要回滚时用 `git` 退回上一个提交，重新打包覆盖安装。

Ubuntu 有**独立的环境**（另一台机器 / 另一套安装目录与启动方式），按同样顺序执行，但必须用该环境自己的
路径和可执行文件；不要照搬 Windows 的 exe 或安装目录路径。两端都完成打包安装才算交付。

### 三端部署

本机的三端部署信息（虚拟机地址、SSH key、安装路径）在 `AGENTS.local.md`（不入库），需要部署时手动读取。

## Agent skills

### Issue tracker

Issues and specs are markdown files under `.scratch/<feature>/`. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five canonical labels (`needs-triage` … `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: `GLOSSARY.md` and `docs/adr/` at the repo root. See `docs/agents/domain.md`.
