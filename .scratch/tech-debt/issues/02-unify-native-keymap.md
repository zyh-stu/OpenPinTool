# 02: 统一 Windows 与 X11 的原生键码映射

**What to build:** 把 `daemon/host.rs` 的 `to_native`（Windows）与
`daemon/hotkeys/x11.rs` 的 `to_native` / `code` / `native_modifiers`（约 110 行 × 2）
合并成 `hotkey.rs` 里的单一映射层；两端键位支持由同一张表与同一组测试保证。

**Blocked by:** 无。

**Status:** done（2026-11-18，实机热键回归待验收）

## 步骤

1. 在 `hotkey.rs` 增加 `pub(crate) mod native`：
   - `fn code(key: Key) -> Option<Code>`（穷举 match，含字母/数字/F1–F24/编辑导航键）；
   - `fn native_modifiers(m: Modifiers) -> Option<NativeModifiers>`；
   - `pub(crate) fn to_global_hotkey(hotkey: Hotkey) -> Result<global_hotkey::hotkey::HotKey, String>`
     （错误文案沿用 x11 版本，按动作定位）。
2. `x11.rs` 与 `host.rs` 改为薄封装调用；`HotKey::new(mods, code)` 两端一致，
   不需要平台分支（`global_hotkey` 本身跨平台；键码是同一个 `Code` 枚举）。
3. 把 x11 的映射单测搬到共享层：唯一性（每个 `Key` 变体映射到不同 `Code`）、
   不可映射键返回 `None`、`plain function key registers without_modifiers`、
   `hotkey_ids_follow_the_combination`；Windows 侧原来没有测试，合到共享层后两端同时受保护。
4. 删除两份重复实现；x11 保留的测试只剩「回滚文案引用旧绑定」这类行为测试。

## 验收

- [x] `grep -rn "Code::KeyA" src/` 只命中 `hotkey.rs`（`native` 模块）一处；
- [x] `cargo test` 全绿（331 passed；原 x11 映射测试只在 Linux 编译，移到共享层后
  Windows 也开始执行，测试总数 +6）；
- [ ] Windows 实机：daemon 启动后 F1/F3 生效；首选项改绑 `Ctrl+Shift+F9` →
  `hotkeys.json` 约 1 秒内 `configured`/`actual` 同步；改非法键保留旧绑定并写中文错误。
  **待实机验收**。

## Comments

- 2026-11-18：映射层移到 `hotkey::native`（`to_global_hotkey` / `native_modifiers` / `code`）；
  `daemon/host.rs` 与 `daemon/hotkeys/x11.rs` 各删一份，改为 `use ... as to_native`。
  唯一性/越界/修饰键/id 测试随映射移到共享层。错误文案统一为「无法映射到系统键码」。
