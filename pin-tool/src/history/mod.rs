//! 截图历史：成功截图的底图、选区与图像记录。
//!
//! 设计约束：
//! - 索引与图像都写在持久化目录，不写缓存目录；清理缓存不能丢历史。
//! - 索引必须原子替换，崩溃时最多留下 `.tmp`，不能留下半个 JSON。
//! - `,` / `.` 回放的是历史截图底图（完整冻结画面），不是把旧选区套在当前屏幕上；
//!   底图被淘汰后该条记录不可回放，但 `--last` 仍可用。
//! - 损坏的单条记录只跳过该条，不能导致整个历史打不开。

use anyhow::{Context, Result};
use image::RgbaImage;
use std::cell::Cell;
mod images;
mod index;

use images::{
    collect_image_files, ensure_images_dir, safe_image_path, safe_image_path_in, safe_images_dir,
    ImagesDir, IMAGE_DIR,
};
use index::{
    load_index, lock_index, unique_id, Index, LoadedIndex, CORRUPT_BACKUP, INDEX_FILE,
    SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 底图历史永久保存；总大小超过这个值就提示用户，而不是自动删除。
pub const HISTORY_WARN_BYTES: u64 = 200 * 1024 * 1024;
/// 索引最多保留的记录条数。
///
/// 底图按设计永久保留（磁盘清理交给 `pin-tool history prune`），索引只保留最近这么多条：
/// 每次截图都要全量读 + 重写 + fsync 索引，条数无上限会让按 F1 确认越来越慢。
/// 2000 条紧凑 JSON 约 0.4–0.6 MB，重写成本是毫秒级，而「回看最近几百张」不受影响。
const MAX_INDEX_RECORDS: usize = 2000;

/// 一次成功截图的选区，坐标相对于冻结画面（截图像素）。
///
/// `canvas_w/h` 记录当时整张虚拟屏幕的尺寸，用来在分辨率或缩放变化后按比例恢复选区。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Area {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub canvas_w: u32,
    pub canvas_h: u32,
    /// 底图对应的虚拟屏原点（物理像素）。回放时必须据此恢复贴图位置；
    /// 旧记录没有该字段，默认为 (0, 0)。
    #[serde(default)]
    pub origin_x: i32,
    #[serde(default)]
    pub origin_y: i32,
    #[serde(default)]
    pub at: u64,
    /// 该次截图完整底图在历史目录中的相对路径（`images/xxx.png`）。
    /// 旧版本记录没有这个字段，因此不能用于 `,` / `.` 回放。
    #[serde(default)]
    pub image: Option<String>,
    /// 产生这条记录的入口（`snip` / `scroll`），便于以后扩展。
    #[serde(default)]
    pub source: String,
    /// 该记录是否保留底图、参与 `,` / `.` 回放。
    ///
    /// 0.6.0 起滚动长图也保存底图，所以新记录（含长图）都是 true；
    /// false 只用于识别旧版本留下的不可回放记录，并回收它们的底图。
    /// 旧记录没有该字段时默认 true。
    #[serde(default = "default_true")]
    pub replayable: bool,
    /// 回放时按长图（视口浏览）展示，而不是普通冻结画面。
    ///
    /// 长图记录同样参与 `,` / `.` 回放，但不能作为 `--last` 选区：
    /// 它的 `x/y/w/h` 是整张长图的尺寸，套到当前屏幕上没有意义。
    /// 旧记录没有该字段时默认 false。
    #[serde(default, skip_serializing_if = "is_false")]
    pub tall: bool,
    /// 不规则选区的矩形集合（`[x, y, w, h]`，冻结画面像素）。
    ///
    /// `None` = 纯矩形选区（旧记录与多数新记录都是这种），因此序列化时直接跳过，
    /// 不给每一条索引都多写一个空字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<Vec<[i32; 4]>>,
}

fn default_true() -> bool {
    true
}

/// `tall=false` 时不写字段：绝大多数记录是普通截图，索引保持紧凑。
fn is_false(value: &bool) -> bool {
    !*value
}

impl Area {
    /// 旧记录可能没有 `canvas_w/h`：缺失时按当前画布换算（比例为 1）。
    fn scale_factors(&self, cur_w: u32, cur_h: u32) -> (f32, f32) {
        let cur_w = cur_w.max(1);
        let cur_h = cur_h.max(1);
        let old_w = if self.canvas_w == 0 {
            cur_w
        } else {
            self.canvas_w
        };
        let old_h = if self.canvas_h == 0 {
            cur_h
        } else {
            self.canvas_h
        };
        (cur_w as f32 / old_w as f32, cur_h as f32 / old_h as f32)
    }

    /// 把历史选区映射到当前冻结画面；画布尺寸变化时按比例缩放并夹取。
    pub fn to_preset(&self, cur_w: u32, cur_h: u32) -> (f32, f32, f32, f32) {
        let cur_w = cur_w.max(1);
        let cur_h = cur_h.max(1);
        let (sx, sy) = self.scale_factors(cur_w, cur_h);

        let x0 = (self.x as f32 * sx).clamp(0.0, cur_w as f32);
        let y0 = (self.y as f32 * sy).clamp(0.0, cur_h as f32);
        let x1 = ((self.x.saturating_add(self.w)) as f32 * sx).clamp(0.0, cur_w as f32);
        let y1 = ((self.y.saturating_add(self.h)) as f32 * sy).clamp(0.0, cur_h as f32);
        (x0, y0, x1.max(x0), y1.max(y0))
    }

    /// 把历史记录里的不规则形状换算到当前画布。
    ///
    /// 每块按 bbox 的同一套比例缩放后取整，并保证至少 1×1：缩放会把边界挪动
    /// 半个像素，恢复到当前画布上只要「大致是同一个形状」即可，精确语义由
    /// `SnipApp` 解码后重新归一化（合并/去重叠）负责。
    ///
    /// 索引可能被手改：负坐标、非正尺寸或 `x + w` / `y + h` 超出 i32 的块一律视为
    /// 非法，返回 `None` 让调用方回退到矩形预设，而不是按猜测裁剪。
    pub fn to_region(&self, cur_w: u32, cur_h: u32) -> Option<Vec<[i32; 4]>> {
        let rects = self.region.as_ref()?;
        let cur_w = cur_w.max(1) as i32;
        let cur_h = cur_h.max(1) as i32;
        let (sx, sy) = self.scale_factors(cur_w as u32, cur_h as u32);
        let mut out = Vec::with_capacity(rects.len());
        for [x, y, w, h] in rects {
            // 索引来自磁盘，可能被手改或被旧版本写坏。i32 的 `x + w` 在 debug 构建下
            // 会直接 panic，因此统一用 i64 计算；越界、负坐标和非正尺寸都视为非法，
            // 整条记录放弃不规则形状（调用方回退到矩形预设），不做猜测性裁剪。
            let (x, y, w, h) = (*x as i64, *y as i64, *w as i64, *h as i64);
            if x < 0 || y < 0 || w <= 0 || h <= 0 {
                return None;
            }
            let (x_end, y_end) = (x + w, y + h);
            if x_end > i32::MAX as i64 || y_end > i32::MAX as i64 {
                return None;
            }
            let x0 = (x as f32 * sx).round().clamp(0.0, cur_w as f32) as i32;
            let y0 = (y as f32 * sy).round().clamp(0.0, cur_h as f32) as i32;
            let x1 = (x_end as f32 * sx).round().clamp(0.0, cur_w as f32) as i32;
            let y1 = (y_end as f32 * sy).round().clamp(0.0, cur_h as f32) as i32;
            out.push([x0, y0, (x1 - x0).max(1), (y1 - y0).max(1)]);
        }
        Some(out)
    }
}

/// 一条可回放的历史记录：底图路径、在索引里的相对路径，以及该底图的屏幕原点。
#[derive(Clone, Debug)]
pub struct ReplayEntry {
    pub base: PathBuf,
    /// 索引中的相对路径，回放后再截图时直接复用它，避免重复写整屏底图。
    pub relative: String,
    pub origin: (i32, i32),
    /// 当时圈选的位置（底图像素坐标），回放时据此恢复成待标注状态。
    ///
    /// 带整条 `Area` 而不是只抽 `x/y/w/h`：不规则形状特性会给 `Area` 增加
    /// 可选形状字段，整结构透传后回放链路无需再改。
    pub area: Area,
}

pub struct History {
    root: PathBuf,
    index: Index,
    /// 进程内缓存：底图总大小；由 `record_success` 增量维护，`prune/clear` 失效。
    size_cache: Cell<Option<u64>>,
}

/// `History::clear` 的结果。
///
/// 为什么不是简单的 `Result<()>`：删除是逐文件进行的，Windows 上一个被贴图
/// 进程或编辑器打开的底图删不掉，不应该让整次清理直接中断；但也不能像旧实现
/// 那样 `let _ =` 吞掉错误再返回 `Ok`——CLI 会打印「已清空」而图片仍在磁盘
/// （复核 CFG-4）。调用方据 `failed` 决定是否返回非零退出码。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClearReport {
    /// 成功删除的底图数量。
    pub removed: usize,
    /// 未能删除的文件数（含索引与大小提示标记）。
    pub failed: usize,
    /// 第一个失败的错误（形如 `路径: 原因`），给用户可操作的线索。
    pub first_error: Option<String>,
}

impl ClearReport {
    /// 是否全部删干净。
    pub fn is_ok(&self) -> bool {
        self.failed == 0
    }

    fn record_failure(&mut self, path: &std::path::Path, err: std::io::Error) {
        self.record_message(path, &err.to_string());
    }

    fn record_message(&mut self, path: &Path, message: &str) {
        self.failed += 1;
        if self.first_error.is_none() {
            self.first_error = Some(format!("{}: {message}", path.display()));
        }
    }
}

/// `history prune` 的结果。索引提交与文件回收是两个阶段，因此分别统计：
/// `removed` 是从索引裁掉的记录数，`deleted` 才是真正释放掉的底图数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneReport {
    pub removed: usize,
    pub deleted: usize,
    pub failed: usize,
    /// 删除成功后仍然占用磁盘的普通底图字节数，用于判断预算是否真的达成。
    pub bytes_remaining: u64,
    pub budget_met: bool,
    pub first_error: Option<String>,
    /// 删除失败的具体文件；再次执行 prune 时会作为孤儿重新尝试。
    pub retry_paths: Vec<PathBuf>,
}

impl Default for PruneReport {
    fn default() -> Self {
        Self {
            removed: 0,
            deleted: 0,
            failed: 0,
            bytes_remaining: 0,
            budget_met: true,
            first_error: None,
            retry_paths: Vec::new(),
        }
    }
}

impl PruneReport {
    pub fn is_ok(&self) -> bool {
        self.failed == 0 && self.budget_met
    }

    fn record_failure(&mut self, path: &Path, err: std::io::Error) {
        self.failed += 1;
        self.retry_paths.push(path.to_path_buf());
        if self.first_error.is_none() {
            self.first_error = Some(format!("{}: {err}", path.display()));
        }
    }
}

impl History {
    /// 打开（或创建）历史。索引损坏时会尽量保留仍可解析的记录，并把原文件备份为
    /// `index.json.corrupt-*`，避免静默覆盖用户数据。
    pub fn open(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let LoadedIndex {
            index,
            trusted,
            error,
        } = load_index(&root);
        if let Some(err) = &error {
            eprintln!("pin-tool: 无法加载历史索引，仅展示可恢复内容；写回已中止：{err:#}");
        }
        let history = Self {
            root,
            index,
            size_cache: Cell::new(None),
        };
        // 索引损坏或缺失时不做孤儿图片清理：此时“未引用”不代表真的没用，
        // 先保住文件，避免因为一次解析失败删掉可恢复的历史。
        if trusted {
            history.cleanup_temp_files();
        }
        history
    }

    /// 最近一次可用于 `--last` 的圈选。
    ///
    /// 跳过不可回放记录与滚动长图：`--last` 是在当前屏幕上复用选区，
    /// 长图的 `x/y/w/h` 是整张长图的尺寸，套到当前屏幕只会得到整屏选区。
    pub fn last_area(&self) -> Option<&Area> {
        if let Some(last) = &self.index.last {
            if last.replayable && !last.tall {
                return Some(last);
            }
        }
        self.index
            .records
            .iter()
            .rev()
            .find(|area| area.replayable && !area.tall)
    }

    pub fn areas(&self) -> &[Area] {
        &self.index.records
    }

    /// 返回可回放的历史记录（底图文件仍存在的那些），按从旧到新排列。
    ///
    /// 同一张底图可能被多次圈选（回放后调整/重选再确认），索引里会留下多条记录；
    /// 回放列表按 `image` 去重、每个底图只保留最新一条，用户回放时拿到的是
    /// 「该底图最后一次圈选位置」。顺序同样按各底图的最新记录排：某张底图再次
    /// 被圈选后，它的入口移到列表尾段。去重只发生在构造期，索引本身不动，
    /// `--last` / `history list` / `prune` 仍按原始记录工作。
    pub fn replay_entries(&self) -> Vec<ReplayEntry> {
        self.build_replay_entries()
    }

    /// 构建回放条目：按规范化相对路径去重，并逐条确认底图仍是
    /// `root/images` 下的普通文件。非法路径、缺失文件和符号链接都不会进入回放。
    fn build_replay_entries(&self) -> Vec<ReplayEntry> {
        // 目录本身也不能是符号链接：否则 root/images 只是看起来位于历史目录内，
        // 实际枚举和删除会落到链接目标。加载失败时宁可没有可回放条目。
        let images_dir = match safe_images_dir(&self.root) {
            Ok(Some(dir)) => Some(dir),
            Ok(None) => None,
            Err(err) => {
                crate::debug_log!("history: 历史图片目录不安全：{err:#}");
                return Vec::new();
            }
        };
        let mut entries: Vec<ReplayEntry> = Vec::new();
        for area in &self.index.records {
            if !area.replayable {
                continue;
            }
            let Some(relative) = area.image.as_ref() else {
                continue;
            };
            let base = images_dir
                .as_ref()
                .and_then(|dir| safe_image_path_in(dir, relative).ok().flatten());
            let Some(base) = base else {
                continue;
            };
            // 重见即后移：先删掉该底图的旧入口，再追加最新记录。
            // 去重放在路径校验之后，非法路径不能借用同名合法文件进入回放。
            entries.retain(|entry| entry.relative != *relative);
            entries.push(ReplayEntry {
                base,
                relative: relative.clone(),
                origin: (area.origin_x, area.origin_y),
                area: area.clone(),
            });
        }
        entries
    }

    /// 记录一次成功截图：先落底图（不可回放记录跳过），再原子写索引。
    ///
    /// `reuse_image` 是回放历史底图时传入的已有相对路径：此时不再写一份内容
    /// 完全相同的整屏 PNG。底图与回放记录永久保留，超过 200MB 只提示、不自动删除。
    ///
    /// `replayable=false` 的记录（只来自旧版本滚动长图或损坏索引）**不落底图**：
    /// 没有任何入口会读取它，而整张长图 PNG 可能很大、编码数秒，并会把历史锁与
    /// 截图收尾一起拖住。新版本的滚动长图会标记 `tall=true` 且保留底图，走正常
    /// 回放；旧版本留下的不可回放底图会在下一次成功写入时顺手回收，见
    /// [`Self::take_unreplayable_images`]。
    pub fn record_success(
        &mut self,
        base: &RgbaImage,
        area: Area,
        source: &str,
        reuse_image: Option<String>,
    ) -> Result<()> {
        // 先做一次只读预检：索引不可信时直接中止，连底图目录都不创建
        // （与改动前的可见行为一致：写回中止时不得新写底图）。
        load_index(&self.root).into_index()?;

        // PNG 编码 + fsync（4K 数十 ms、长图更久）放在锁外：锁只保护索引的
        // 读-改-写，别让另一个截图进程为图像 I/O 排队（L10）。
        let mut new_bytes = None;
        let mut written_path = None;
        let relative = if !area.replayable {
            crate::debug_log!("history: 跳过不可回放记录的底图编码（source={source}）");
            None
        } else {
            match reuse_image.and_then(|relative| {
                safe_image_path(&self.root, &relative)
                    .ok()
                    .flatten()
                    .map(|_| relative)
            }) {
                Some(existing) => Some(existing),
                None => {
                    let images_dir = ensure_images_dir(&self.root)?;
                    let name = format!("{}.png", unique_id());
                    let relative = format!("{IMAGE_DIR}/{name}");
                    let path = images_dir.path().join(&name);
                    crate::fsutil::save_png_atomic(base, &path)?;
                    new_bytes = std::fs::metadata(&path).ok().map(|meta| meta.len());
                    written_path = Some(path);
                    Some(relative)
                }
            }
        };

        let result = self.commit_record(area, relative, source, new_bytes);
        if result.is_err() {
            // 索引没有提交成功：刚写的底图没有任何引用，删掉避免留下孤儿。
            if let Some(path) = written_path {
                match std::fs::remove_file(&path) {
                    Ok(()) => crate::debug_log!("history: 提交失败，回收新底图 {}", path.display()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => crate::debug_log!(
                        "history: 提交失败且无法回收新底图 {}: {err}",
                        path.display()
                    ),
                }
            }
        }
        result
    }

    /// 持索引锁完成「重读 → 合并 → 追加 → 原子提交」，并回收旧长图底图。
    fn commit_record(
        &mut self,
        mut area: Area,
        relative: Option<String>,
        source: &str,
        new_bytes: Option<u64>,
    ) -> Result<()> {
        // 索引是「读-改-写」：CLI 与 daemon 可能同时截图，没有锁就会互相覆盖。
        let _lock = lock_index(&self.root)?;
        // 拿到锁之后重新读一次，把其他进程刚写入的记录合并进来。
        // NotFound 允许首次创建；权限/占用/解析错误必须在这里中止，绝不能把
        // 加载失败误当成空索引后覆盖原文件。
        self.index = load_index(&self.root).into_index()?;
        self.index.version = SCHEMA_VERSION;
        // 顺带回收旧版本为滚动长图写过的整图底图（只做一次，之后新记录不再产生）。
        // 只先摘除引用，等本次索引原子提交成功后再删文件，崩溃时不会留下悬空引用。
        let (stale_images, cleared_references) =
            Self::take_unreplayable_images(&self.root, &mut self.index);
        if cleared_references {
            self.size_cache.set(None);
        }

        area.image = relative;
        area.source = source.to_string();
        self.index.last = Some(area.clone());
        self.index.records.push(area);
        // 只淘汰索引引用，底图文件留着（设计如此，回收空间走 `history prune`）。
        // 放在持锁 + 合并之后，多个进程同时截图也不会把别人刚写的新记录挤掉。
        let trimmed = trim_index_to_cap(&mut self.index.records, MAX_INDEX_RECORDS);
        if trimmed > 0 {
            crate::debug_log!(
                "history: 索引超过 {MAX_INDEX_RECORDS} 条，淘汰最旧 {trimmed} 条（底图保留）"
            );
        }

        // 索引变了：回放条目必须重建；底图总大小只在真的写入新文件时增量更新。
        if let Some(bytes) = new_bytes {
            if let Some(total) = self.size_cache.get() {
                self.size_cache.set(Some(total.saturating_add(bytes)));
            }
        }

        self.write_index()?;
        // 索引已经不再引用这些旧长图底图；删除失败只留作孤儿，下一次 prune 可重试。
        for path in stale_images {
            match std::fs::remove_file(&path) {
                Ok(()) => crate::debug_log!("history: 回收不可回放长图底图 {}", path.display()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => crate::debug_log!(
                    "history: 暂时无法删除不可回放底图 {}: {err}",
                    path.display()
                ),
            }
        }
        Ok(())
    }

    /// 摘除旧版本不可回放长图的底图引用，并返回可安全删除的文件路径。
    ///
    /// 这里绝不直接删文件：调用方必须先原子提交清掉引用的索引，之后才能回收。
    /// 非法路径与符号链接只清引用、不返回删除目标，避免越界读写。
    fn take_unreplayable_images(root: &Path, index: &mut Index) -> (Vec<PathBuf>, bool) {
        let needs_cleanup = index
            .records
            .iter()
            .any(|area| !area.replayable && area.image.is_some())
            || index
                .last
                .as_ref()
                .is_some_and(|area| !area.replayable && area.image.is_some());
        if !needs_cleanup {
            return (Vec::new(), false);
        }

        let keep: std::collections::HashSet<String> = index
            .records
            .iter()
            .filter(|area| area.replayable)
            .filter_map(|area| area.image.clone())
            .collect();
        let images_dir = match safe_images_dir(root) {
            Ok(dir) => dir,
            Err(err) => {
                crate::debug_log!("history: 历史图片目录不安全，跳过旧长图回收：{err:#}");
                None
            }
        };
        let mut stale = Vec::new();
        let mut changed = false;
        for area in &mut index.records {
            if area.replayable {
                continue;
            }
            let Some(relative) = area.image.take() else {
                continue;
            };
            changed = true;
            if keep.contains(&relative) {
                continue;
            }
            if let Some(dir) = &images_dir {
                match safe_image_path_in(dir, &relative) {
                    Ok(Some(path)) => stale.push(path),
                    Ok(None) => {}
                    Err(err) => {
                        crate::debug_log!("history: 无法校验不可回放底图 {}: {err:#}", relative)
                    }
                }
            }
        }
        if let Some(last) = index.last.as_mut() {
            if !last.replayable {
                if let Some(relative) = last.image.take() {
                    changed = true;
                    if !keep.contains(&relative) {
                        if let Some(dir) = &images_dir {
                            match safe_image_path_in(dir, &relative) {
                                Ok(Some(path)) => stale.push(path),
                                Ok(None) => {}
                                Err(err) => crate::debug_log!(
                                    "history: 无法校验不可回放底图 {}: {err:#}",
                                    relative
                                ),
                            }
                        }
                    }
                }
            }
        }
        (stale, changed)
    }

    /// 删除全部历史（索引 + 底图）。目录本身保留。
    ///
    /// 逐文件统计失败：单个底图被占用时继续删其余文件，并把失败数与首个错误
    /// 交给调用方决定退出码，不能对隐私操作假报成功。执行后同时清空内存索引，
    /// 否则同一进程里 `areas()` / `last_area()` 仍会返回已经删除的记录。
    pub fn clear(&mut self) -> Result<ClearReport> {
        let _lock = lock_index(&self.root)?;
        let mut report = ClearReport::default();
        match safe_images_dir(&self.root) {
            Ok(Some(dir)) => match std::fs::read_dir(dir.path()) {
                Ok(entries) => {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        // 用 `DirEntry::file_type()`（目录枚举时已带属性）而不是
                        // `path.is_file()`：后者会重新打开文件，被独占占用的文件在
                        // stat 阶段就会失败，随后被误当成「不存在」而漏报。
                        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                            // images/ 里不该有子目录；不递归删除，避免误删用户
                            // 手动放进去的东西。
                            continue;
                        }
                        match std::fs::remove_file(&path) {
                            Ok(()) => report.removed += 1,
                            // 另一个进程刚清完同一目录：结果一致，不算失败。
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                            Err(err) => report.record_failure(&path, err),
                        }
                    }
                }
                // 其它读取错误必须上报：连目录都没读成却返回成功就是假清理。
                Err(err) => report.record_failure(dir.path(), err),
            },
            // 目录不存在 = 本来就没有底图，不算失败。
            Ok(None) => {}
            // 符号链接/重解析点可能指向历史目录之外，宁可报告失败也不能沿它删除。
            Err(err) => report.record_message(&self.root.join(IMAGE_DIR), &format!("{err:#}")),
        }
        for name in [INDEX_FILE, ".size-warned"] {
            let path = self.root.join(name);
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => report.record_failure(&path, err),
            }
        }
        // 损坏索引的备份也属于「历史」：清空后原文不能继续留在目录里。
        if let Ok(entries) = std::fs::read_dir(&self.root) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if !name.starts_with(CORRUPT_BACKUP) {
                    continue;
                }
                let path = entry.path();
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => report.record_failure(&path, err),
                }
            }
        }
        // 索引文件已按用户意图作废：内存里不能再留着旧记录，否则清空后
        // 同一进程仍能回放已删除的底图。
        self.index = Index::default();
        self.size_cache.set(None);
        Ok(report)
    }

    /// 按总大小裁剪最旧的记录，返回索引裁剪与文件回收的详细结果。
    ///
    /// 崩溃安全顺序固定为「裁剪索引并原子提交 → 删除无引用底图」。删除失败
    /// 不会回滚已经提交的索引，但会进入报告；文件已成为孤儿，下次 prune 可重试。
    pub fn prune_to(&mut self, max_bytes: u64) -> Result<PruneReport> {
        let _lock = lock_index(&self.root)?;
        let mut index = load_index(&self.root).into_index()?;
        index.version = SCHEMA_VERSION;
        // 迁移只清引用，不在索引提交前删除任何底图。
        let _ = Self::take_unreplayable_images(&self.root, &mut index);

        // 先完整枚举并测量普通文件：既用于规划预算，也避免提交索引后才因为
        // 目录读取失败而无法告诉用户回收结果。符号链接和子目录一律不碰。
        let images_dir = safe_images_dir(&self.root)?;
        let files = collect_image_files(images_dir.as_ref().map(ImagesDir::path))?;
        let sizes: std::collections::HashMap<&str, u64> = files
            .iter()
            .map(|file| (file.relative.as_str(), file.bytes))
            .collect();
        let actual_total: u64 = files.iter().map(|file| file.bytes).sum();
        let mut projected_total = actual_total;

        let mut removed = 0usize;
        if max_bytes == 0 {
            // 预算为 0 表示全部清空（此时不能按大小循环：共享底图会让总量提前归零）。
            removed = index.records.len();
            index.records.clear();
        } else {
            while projected_total > max_bytes && !index.records.is_empty() {
                let record = index.records.remove(0);
                removed += 1;
                let Some(relative) = record.image else {
                    continue;
                };
                // 回放产生的多条记录可能共用同一张底图；只有最后一条引用被删时才扣预算。
                let still_referenced = index
                    .records
                    .iter()
                    .any(|remaining| remaining.image.as_deref() == Some(relative.as_str()));
                if still_referenced {
                    continue;
                }
                if let Some(bytes) = sizes.get(relative.as_str()) {
                    projected_total = projected_total.saturating_sub(*bytes);
                }
            }
        }

        // 索引被清空后不能留下指向已删底图的「最近选区」：`last_area()` 会直接
        // 返回它，而底图马上就会被回收。records 非空时 last 必定在列表里，无需处理。
        if index.records.is_empty() {
            index.last = None;
        }

        let referenced: std::collections::HashSet<String> = index
            .records
            .iter()
            .filter_map(|record| record.image.clone())
            .collect();

        // 关键顺序：rename 失败时下面一个文件都不会被删除，旧索引仍引用完整底图。
        self.write_index_value(&index)?;
        self.index = index;
        self.size_cache.set(None);

        let mut report = PruneReport {
            removed,
            bytes_remaining: actual_total,
            ..PruneReport::default()
        };
        for file in files {
            if referenced.contains(file.relative.as_str()) {
                continue;
            }
            match std::fs::remove_file(&file.path) {
                Ok(()) => {
                    report.deleted += 1;
                    report.bytes_remaining = report.bytes_remaining.saturating_sub(file.bytes);
                }
                // 已被外部进程删掉同样意味着空间已释放；不是需要用户重试的失败。
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    report.bytes_remaining = report.bytes_remaining.saturating_sub(file.bytes);
                }
                Err(err) => report.record_failure(&file.path, err),
            }
        }
        report.budget_met = report.bytes_remaining <= max_bytes;
        Ok(report)
    }

    /// 历史底图总大小超过 200MB 时返回当前字节数。
    ///
    /// 只在跨过新的 200MB 档位时提示一次（200MB、400MB……），避免每张截图都弹通知；
    /// 如果用户手动清理到阈值以下，下次超过时会重新提示。
    pub fn check_size_warning(&self) -> Option<u64> {
        self.check_size_warning_with(HISTORY_WARN_BYTES)
    }

    fn check_size_warning_with(&self, threshold: u64) -> Option<u64> {
        if threshold == 0 {
            return None;
        }
        let bytes = self.base_size();
        let marker = self.root.join(".size-warned");
        if bytes <= threshold {
            let _ = std::fs::remove_file(marker);
            return None;
        }
        let bucket = bytes / threshold;
        let old = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .unwrap_or(0);
        if bucket <= old {
            return None;
        }
        let _ = crate::fsutil::write_atomic(&marker, bucket.to_string().as_bytes());
        Some(bytes)
    }

    fn base_size(&self) -> u64 {
        if let Some(size) = self.size_cache.get() {
            return size;
        }
        let dir = match safe_images_dir(&self.root) {
            Ok(Some(dir)) => dir,
            _ => {
                self.size_cache.set(Some(0));
                return 0;
            }
        };
        let Ok(entries) = std::fs::read_dir(dir.path()) else {
            self.size_cache.set(Some(0));
            return 0;
        };
        let total: u64 = entries
            .flatten()
            .filter_map(|entry| entry.metadata().ok())
            .filter(|meta| meta.is_file())
            .map(|meta| meta.len())
            .sum();
        self.size_cache.set(Some(total));
        total
    }

    fn write_index(&self) -> Result<()> {
        self.write_index_value(&self.index)
    }

    fn write_index_value(&self, index: &Index) -> Result<()> {
        // 紧凑格式：索引是机器读写的状态文件，体积直接决定每次截图的改写耗时。
        let bytes = serde_json::to_vec(index).context("无法序列化历史索引")?;
        crate::fsutil::write_atomic(&self.root.join(INDEX_FILE), &bytes)
            .with_context(|| format!("无法写入历史索引 {}", self.root.display()))
    }

    /// 永久保存底图，绝不对 `.png` 做自动清理；只删除中断写入留下的 `.tmp`。
    ///
    /// 只删「明显过期」的临时文件：并发截图时，另一个进程可能正在写自己的
    /// `images/xxx.png.tmp`，见到 `.tmp` 就删会让对方的 rename 失败。
    fn cleanup_temp_files(&self) {
        use std::time::{Duration, SystemTime};

        const STALE_AFTER: Duration = Duration::from_secs(3600);
        let dir = match safe_images_dir(&self.root) {
            Ok(Some(dir)) => dir,
            _ => return,
        };
        let Ok(entries) = std::fs::read_dir(dir.path()) else {
            return;
        };
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let path = entry.path();
            let is_tmp = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.ends_with(".tmp"))
                .unwrap_or(false);
            if !is_tmp {
                continue;
            }
            let stale = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .map(|age| age > STALE_AFTER)
                .unwrap_or(false);
            if stale {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// 索引超出上限时淘汰最旧的记录，返回淘汰条数。
///
/// 单独抽成纯函数：上限逻辑可以只用一个 `Vec` 测，不必真的写 2000 张 PNG；
/// `record_success` 只负责在持锁合并之后调用它。
fn trim_index_to_cap(records: &mut Vec<Area>, cap: usize) -> usize {
    if records.len() <= cap {
        return 0;
    }
    let excess = records.len() - cap;
    records.drain(..excess);
    excess
}

/// 选择阶段的历史导航。
///
/// 第一次按 `,` 或 `.` 都先选中最新的历史选区；之后 `delta = -1` 向更早，
/// `delta = 1` 向更新。`looped` 时首尾循环，否则夹在边界。
/// 历史导航的一步结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// 当前画面（本次 F1 抓到的冻结帧）。
    Live,
    /// 第 `index` 张历史底图，`0` 为最旧。
    History(usize),
}

/// 在「历史底图 + 当前画面」之间移动。
///
/// 导航空间是 `0..len`（历史，旧→新）再加末尾的「当前画面」：
/// `,` 向旧、`.` 向新。当前画面是最新的一项，因此回放历史后按 `.` 能回到
/// F1 抓到的画面；开启循环时，从当前画面继续向新会绕回最旧的历史。
///
/// `current = None` 表示当前正在显示“当前画面”。`len == 0` 时只有当前画面。
pub fn step(current: Option<usize>, len: usize, delta: i32, looped: bool) -> Step {
    // 把“当前画面”映射到 len，导航逻辑就只剩一个下标。
    let total = len + 1;
    let mut index = current.unwrap_or(len).min(len);
    if delta < 0 {
        index = if index == 0 {
            if looped {
                total - 1
            } else {
                0
            }
        } else {
            index - 1
        };
    } else if delta > 0 {
        index = if index + 1 >= total {
            if looped {
                0
            } else {
                total - 1
            }
        } else {
            index + 1
        };
    }
    if index == len {
        Step::Live
    } else {
        Step::History(index)
    }
}

#[cfg(test)]
mod tests;
