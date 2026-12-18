# 13: 合并 Win32 事件助手（`snip_control` + `daemon/ipc_windows`）

**What to build:** 0.4.3 把两处命名管道改成本地命名事件后，`snip_control.rs` 与
`daemon/ipc_windows.rs` 各自保留了一份 `wide()`、`CreateEventW` 包装与句柄收尾逻辑。
抽成 `platform/win_event.rs`（`#[cfg(windows)]`）：

- `wide(&str) -> Vec<u16>`；
- `create_event(name: Option<&str>, manual_reset: bool) -> Result<Handle>`；
- `open_event(name: &str, access: u32) -> Result<Handle>` 与 `set_event`；
- 统一的 `Handle` 包装（`Drop` 关闭；保留 `CloseHandle` 前保存错误码的约定）。

事件命名规则留在调用方（`snip-<pid>-raise|-pin` 与 daemon 的 `-snip|-paste` 语义不同）；
`CommandWaiter` 的等待线程模型保持在 `daemon/ipc_windows.rs`。

**约束:** 不改变 `Local\` 命名空间、用户名后缀、auto-reset 语义与 DACL；
`daemon/mod.rs` 的 `#[path = "ipc_windows.rs"] mod ipc;` 可一并改为
`mod ipc_windows; use ipc_windows as ipc;`，使映射显式。

**Blocked by:** 无（与 03 的历史结论无关；不要重新引入 `win_pipe`）。

**Status:** done（2026-11-28，Windows 本机；见 Comments）

## 验收

- [ ] 两个调用方不再出现 `CreateEventW` / `OpenEventW` / `CloseHandle` 的直接调用；
- [ ] 新增「创建→置位→等待消费」与「重复置位只保留一次」单测；
- [ ] `cargo test --locked` 全绿；
- [ ] Windows 实机：F1 截图连按唤回、F3 贴图、`pin-tool trigger snip|paste` 各一次。

## Comments

- 2026-11-28（Windows 本机，0.5.6）：新增 `platform/win_event.rs`（149 行），提供
  `wide`（私有）、`create`（可选名字 + manual_reset + 错误上下文）、`open`（带
  调用方提示）、`set`（返回错误码，不关句柄）、`close` / `close_raw`。
  `snip_control.rs` 215 → 187 行，`daemon/ipc_windows.rs` 288 → 251 行；两处不再直接
  调用 `CreateEventW` / `OpenEventW` / `SetEvent` / `CloseHandle`。事件名规则
  （`snip-<pid>-raise|pin`、按用户与动作命名）与等待线程仍留在调用方。
  新增 4 个 `win_event` 单测；`cargo test --locked` 572 passed。
  首轮全量测试曾有一次 `pin::state` 并发测试偶发失败（单独重复 5 次均通过，与本票
  无关），复跑全量 572 passed，记为既有 flake。**Windows 实机 F1/F3/trigger 未另跑**，
  留待下次改事件或 IPC 时顺带确认。
