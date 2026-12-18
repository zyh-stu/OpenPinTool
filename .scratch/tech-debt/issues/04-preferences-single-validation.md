# 04: 首选项每帧校验去重

**What to build:** 首选项窗口每帧只做一次全字段校验，把结果传给所有消费方，
打字期间不再重复 `resolve()`。

**Blocked by:** 无。

**Status:** done（2026-11-18，UI 实机待验收）

## 步骤

1. `preferences/draft.rs`：`can_save(&self)` 改为 `can_save_with(&self, errors: &[FieldError])`
   （保留无参版本薄封装供测试/外部调用，内部走 `errors().is_empty()` 不变）。
2. `preferences/window.rs` `update()`：`let errors = self.draft.errors();` 计算一次后
   以引用传进 `action_bar(ui, &errors)`，`action_bar` 里 `can_save` 改用预算好的列表。
3. 检查 `draft.hints()` 是否内部也 `resolve()`（复核时 `hints` 只拼 warnings 与状态对比，
   不重复解析；若有隐藏重复一并传入）。
4. 不改 `errors()` 的语义与文案；这是热路径去重，不是行为变更。

## 验收

- [x] 单帧内 `resolve()` 至多一次：`update()` 只调 `draft.errors()` 一次，`action_bar`
  改用传入的 `&errors`；`can_save()` 退为 `#[cfg(test)]` 便捷封装，生产路径不再二次 resolve；
- [x] `cargo test` 全绿（323 passed）；
- [ ] Xvfb/实机打开首选项，打字时保存按钮禁用状态与错误提示行为不变
  （空目录、相对路径、非法热键三样各试一次）。**待实机验收**。

## Comments

- 2026-11-18：`Draft::can_save_with(&errors)` 新增；`window.rs::action_bar` 接收本帧预算的
  错误列表。`can_save()` 只保留给测试（`#[cfg(test)]`），避免生产代码出现第二个 resolve 入口。
