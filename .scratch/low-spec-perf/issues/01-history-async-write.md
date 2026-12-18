# 01: 历史写入移出截图收尾同步路径

**What to build:**
把 `record_history` 的底图 PNG 编码、`sync_all`、索引原子写从 `snip` 进程退出路径
移到受控的后台写手（daemon 队列或独立子进程），让贴图/复制完成后 `snip` 进程
和 daemon `busy` 尽快释放；写手不可用时回退同步写，绝不丢历史或破坏原子性。

**背景：**
UOS 20 Pro 虚拟机实测 `timing: finish history=600ms+`，且日志时序为贴图已 spawn
之后仍在写历史；用户立刻再按 F1 可能被 daemon `busy` 挡住。

**涉及位置：** `commands/snip.rs::record_history`、`history/mod.rs::record_success`
/ `commit_record`、`fsutil.rs::save_png_atomic` / `write_atomic`。

**Blocked by:** 无（依赖先确认 daemon 是否已有可复用的单写手通道）。

**Status:** open（待排期）

## 约束与验收

- 保留现有历史锁（`index.json` 跨进程锁）、临时文件唯一名、`create_new`、fsync
  与失败回收语义；异步只是切换执行位置，不降低持久化保证。
- 需要覆盖：快速连续 F1/F3、历史目录只读/磁盘满、daemon 退出时队列收尾。
- `cargo test` 默认 feature / Debian 10 `--no-default-features` 通过。
- 三端验收：
  - Windows 11：`%LOCALAPPDATA%\pin-tool` 路径、子进程/写手退出回收、崩溃后无残留锁；
  - Ubuntu：Wayland 下 F1 → F3 → 立即再 F1 不被阻塞，`,` / `.` 回放与 prune 正常；
  - UOS 20：`--debug` 下 `finish history` 不再阻塞 busy，历史回放/清理正常。
