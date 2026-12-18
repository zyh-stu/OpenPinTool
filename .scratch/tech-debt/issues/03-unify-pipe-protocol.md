# 03: 统一命名管道限时读行协议

**What to build:** 把 `snip_control.rs` 与 `daemon/ipc_windows.rs` 各自的
`read_with_timeout`（PeekNamedPipe 轮询 + 2s 截止 + 10ms sleep）与服务循环抽成
一个「命名管道行协议」小模块，两个调用方只保留各自的动作白名单解析。

**Blocked by:** 无。

**Status:** done（2026-11-18，实机管道回归待验收）；**方案已被 0.4.3 的本地命名事件取代（2026-11-26），见 Comments 末尾**

## 步骤

1. 新建 `daemon/pipe_proto.rs`（或 `ipc_pipe.rs`，与现有 `protocol.rs` 并列）：
   - `pub(crate) fn read_line_with_timeout(handle, buffer, max_request, deadline) -> ReadOutcome`
     （`ReadOutcome::{Line(Vec<u8>), Closed, Timeout, TooLong}`）；
   - 保留「先 peek 可用字节数、超长直接丢弃」的现有语义；
   - 常量 `DEADLINE = 2s`、`POLL_SLEEP = 10ms` 只在这一处定义；`MAX_REQUEST`
     由调用方传入（snip 控制通道 32，daemon 命令通道 64，上限语义不变）。
2. `snip_control.rs`：服务循环改为「accept（ConnectNamedPipe）→ read_line →
   `Action::parse` → apply」；`trigger` 客户端保持现状（已是薄封装）。
3. `daemon/ipc_windows.rs`：同样改用共享读行；`Request::parse` 白名单不动。
4. 顺带修两个已知小坑（审查低-11/低-12 已修，重构后用测试锁住）：
   - WriteFile 失败先存 `GetLastError` 再 `CloseHandle`；
   - `CreateNamedPipeW` 成功但线程 spawn 失败时补 `CloseHandle`。
   在共享模块加两个「句柄在错误路径被关闭」的单测（用可注入的假句柄/或至少断言函数签名
   级别的错误路径，实机验证为辅）。

## 验收

- [x] `read_with_timeout` 全仓库只剩一份（`win_pipe::read_line`）；`wide` / 创建/连接/
  写一行的编排也只保留一份；
- [x] `cargo test` 全绿（332 passed）；
- [ ] Windows 实机：F1 截图进行中再按 F1 唤回覆盖层、F3 贴当前画面、
  `pin-tool trigger snip`；**待实机验收**；
- [ ] 恶意客户端（连上不发数据）2 秒后被丢弃、不阻塞后续 trigger（手工用 PowerShell
  起一个只连接不写的客户端验证一次即可）。**待实机验收**

## Comments

- 2026-11-18：新增 `win_pipe`（crate 根，`cfg(windows)`）：`create` / `connect` /
  `accept` / `read_line` / `finish` / `write_line` / `close` / `wide`。
  `snip_control` 与 `daemon/ipc_windows` 的重复实现删除；错误码仍在关句柄前保存。
  `ReadLine` 明确区分 `Line` / `Closed` / `Timeout` / `TooLong`，语义与旧 `bool` 一致。
- 2026-11-26（0.4.3）：两处通道改成**本地命名事件**（`Local\pin-tool-…` 与
  `Local\pin-tool-snip-<pid>-raise|-pin`），`win_pipe.rs` 删除；本票的「管道行协议」
  结论按历史保留，不再代表现状。事件层面的 `wide` / `CreateEventW` 包装仍有重复，
  改由工单 13 收敛，不要按本票重新引入 `win_pipe`。
