# 07: 历史底图大小与回放条目的磁盘扫描缓存

**What to build:** 消除每次 F1 启动 / 每次截图确认后的 O(n) 磁盘扫描：

1. `base_size()`（read_dir + stat 全部底图求和）→ 进程内缓存，写入/删除底图时增量维护；
2. `replay_entries()`（每条记录 `is_file()`）→ 同一进程内按 `(relative, seen_at)` 缓存，
   首次构建后复用，索引变化时失效。

> 明确不做：不改索引 schema（底图大小不写进 `index.json`）。理由：目录枚举 +
> 增量维护已满足 200MB 档位提示的精度需求，schema 变更要走迁移，收益不成比例。

**Blocked by:** 无。

**Status:** done（2026-11-18，实机回放回归待验收）

## 步骤

1. `history/mod.rs` `History` 增加 `size_cache: Option<u64>` 与
   `replay_cache: Option<Vec<ReplayEntry>>`（进程内，不落盘）。
2. `record_success` 成功写入新底图后 `size_cache += 文件实际大小`、`replay_cache = None`；
   `prune_to` / `clear` 删除底图后同样失效重建。
3. `base_size()`：缓存缺失时才全量枚举一次；枚举同时校验 `.size-warned` 档位逻辑不变
   （`check_size_warning_with` 语义照旧，只是求和数据来源变缓存）。
4. `replay_entries()`：缓存命中直接返回克隆；未命中走现有构建并缓存。
   注意「底图文件被用户手工删除」的场景：缓存存活期间 `--last` 会指向缺失文件，
   现有 `apply_recorded_area` 已能拒绝损坏记录，行为可接受（进程是一次性 snip 会话，
   缓存生命周期 ≈ 单次截图流程，不是常驻）。
5. 并发不变量保持：`record_success` 在 `lock_index` 之后重读索引，缓存失效点全部
   在锁内；`History::open` 返回的新实例缓存为空。

## 验收

- [x] 回放条目：去重放在存在性检查之前，并用**一次目录枚举**（文件名集合）替代逐条
  `is_file()`；既有「删除底图后回放列表立即少一条」的测试保持通过；
- [x] 底图总大小：`size_cache` 首次枚举后缓存，`record_success` 增量更新，`prune/clear`
  失效；新增单测断言缓存值与目录实际大小一致；
- [x] `cargo test` 全绿（333 passed）；
- [ ] 实机一轮「F1 圈选确认 → 再 F1 → `,` 回放」行为不变。**待实机验收**。

## Comments

- 2026-11-18：**回放条目不做进程内缓存**。既有测试要求「底图被删除后回放列表立即少一条」，
  而 `History` 在单次 snip 进程内会被复用；缓存会让外部删除延迟到进程退出才可见。
  实际成本已由「一次目录枚举 + 去重后判断」消掉（原实现每条记录一次 `is_file()`），
  缓存收益不足以抵消正确性风险。大小缓存无此问题（同进程内只有本进程写底图），保留。
  新增 `base_size_cache_is_warmed_once_and_updated_on_record` 测试。
