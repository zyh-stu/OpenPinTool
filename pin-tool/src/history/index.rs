//! 历史索引的读写：schema、原子替换、跨进程锁与损坏恢复。

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{Duration, Instant};

use super::Area;

pub(super) const INDEX_FILE: &str = "index.json";

/// 损坏索引的固定备份名；`history clear` 也会删除它。
pub(super) const CORRUPT_BACKUP: &str = "index.json.corrupt";
/// 历史索引读改写用的排他锁文件（flock，不进入索引内容）。
const LOCK_FILE: &str = ".lock";
/// 等锁上限。
///
/// 阻塞式 `lock_exclusive()` 在持锁进程被挂起（调试器断点、SIGSTOP、
/// 系统休眠、崩溃转储）时会让后续每次截图都无限排队：用户看到的是
/// 「截图能选、保存没反应」。历史写入只是锦上添花，宁可超时报错、
/// 保留旧索引，也不要让截图主流程被另一个进程拖死。
const LOCK_WAIT: Duration = Duration::from_secs(5);
/// 轮询间隔：正常持锁时间只有几毫秒，25ms 足够及时接手，也不会打满 CPU。
const LOCK_POLL: Duration = Duration::from_millis(25);
pub(super) const SCHEMA_VERSION: u32 = 4;

#[derive(Serialize, Deserialize)]
pub(super) struct Index {
    #[serde(default)]
    pub(super) version: u32,
    /// 最近一次成功选区。独立于 `records`，因此历史被清理后 `--last` 仍可用。
    #[serde(default)]
    pub(super) last: Option<Area>,
    /// 所有成功截图（旧→新）。每条记录自带底图路径，不再维护并行的 images 列表。
    #[serde(default)]
    pub(super) records: Vec<Area>,
}

impl Default for Index {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            last: None,
            records: Vec::new(),
        }
    }
}

/// 索引加载结果。`error` 只属于真正的读取/解析失败，NotFound 不算错误，
/// 这样只读展示可以退回空历史，而任何写回入口都必须先调用 `into_index()` 中止。
pub(super) struct LoadedIndex {
    pub(super) index: Index,
    pub(super) trusted: bool,
    pub(super) error: Option<anyhow::Error>,
}

impl LoadedIndex {
    pub(super) fn into_index(self) -> Result<Index> {
        match self.error {
            Some(err) => Err(err),
            None => Ok(self.index),
        }
    }
}

/// 历史索引的排他锁；Drop 时关闭文件即释放。
///
/// `fs2` 在 Unix 上是 flock、在 Windows 上是 LockFileEx，语义一致：
/// 并发截图进程会串行更新索引，崩溃后由操作系统释放锁。
#[derive(Debug)]
pub(super) struct IndexLock {
    _file: std::fs::File,
}

pub(super) fn lock_index(root: &Path) -> Result<IndexLock> {
    acquire_lock(root, LOCK_WAIT, LOCK_POLL)
}

/// 在 `wait` 内轮询拿排他锁，超时返回可读错误。
///
/// 为什么不用阻塞锁：见 [`LOCK_WAIT`]。为什么用 `try_lock_exclusive` 轮询
/// 而不是「带超时的阻塞锁」：`fs2` 没有后者，且轮询版本能在任意平台给出
/// 同一套超时语义。
///
/// 拿不到锁时直接返回错误，**不触碰** `index.json`：调用方据此放弃本次历史
/// 写入，磁盘上的索引仍是上一个持锁进程写完整的内容，不会出现半份 JSON。
fn acquire_lock(root: &Path, wait: Duration, poll: Duration) -> Result<IndexLock> {
    use fs2::FileExt;

    std::fs::create_dir_all(root)
        .with_context(|| format!("无法创建历史目录 {}", root.display()))?;
    let path = root.join(LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .create(true)
        // 锁文件只用于 flock，内容无意义。
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("无法打开历史锁 {}", root.display()))?;

    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(IndexLock { _file: file }),
            Err(err) if lock_is_busy(&err) => {}
            // 权限/只读文件系统等真错误：再等也不会有结果，立即报出来。
            Err(err) => {
                return Err(err).with_context(|| format!("无法锁定历史索引 {}", path.display()))
            }
        }
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "历史索引 {} 被其他 pin-tool 进程占用，等待 {} 秒后超时放弃；\
                 本次截图未写入历史，索引保持不变",
                path.display(),
                wait.as_secs_f32()
            ));
        }
        std::thread::sleep(poll);
    }
}

/// `try_lock_exclusive` 的失败是不是「别人正拿着锁」。
///
/// 白名单与其它跨进程锁共用（见 `fsutil::lock_is_busy` 与 pitfalls §7.1）：
/// Windows 的 `ERROR_LOCK_VIOLATION` 必须按 raw code 认出来，Unix 的
/// `PermissionDenied` 不能当成忙。
fn lock_is_busy(err: &std::io::Error) -> bool {
    crate::fsutil::lock_is_busy(err)
}

pub(super) fn load_index(root: &Path) -> LoadedIndex {
    let path = root.join(INDEX_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return LoadedIndex {
                index: Index::default(),
                trusted: false,
                error: None,
            };
        }
        Err(err) => {
            return LoadedIndex {
                index: Index::default(),
                trusted: false,
                error: Some(
                    anyhow::Error::new(err).context(format!("无法读取历史索引 {}", path.display())),
                ),
            };
        }
    };
    match serde_json::from_str::<Index>(&text) {
        Ok(mut index) => {
            if index.version != SCHEMA_VERSION {
                // v3 把选区与底图拆成两个列表，与 v4 不兼容。这里不做迁移：
                // 旧记录不再列出，底图文件仍保留，由 `history prune/clear` 清理。
                eprintln!(
                    "pin-tool: 历史索引版本 {} 已废弃，历史从空开始；旧底图可用 `pin-tool history prune` 清理",
                    index.version
                );
                return LoadedIndex {
                    index: Index::default(),
                    trusted: false,
                    error: None,
                };
            }
            if index.last.is_none() {
                index.last = index.records.last().cloned();
            }
            LoadedIndex {
                index,
                trusted: true,
                error: None,
            }
        }
        Err(err) => {
            eprintln!(
                "pin-tool: 历史索引 {} 解析失败（{err}），尝试逐条恢复；写回已中止",
                path.display()
            );
            backup_corrupt(root, &path);
            LoadedIndex {
                index: salvage_index(&text),
                trusted: false,
                error: Some(anyhow!(
                    "历史索引 {} 解析失败：{err}；原文件已保留，请先修复或恢复备份",
                    path.display()
                )),
            }
        }
    }
}

fn salvage_index(text: &str) -> Index {
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(_) => return Index::default(),
    };
    let mut index = Index::default();
    if let Some(items) = value.get("records").and_then(|v| v.as_array()) {
        for item in items {
            if let Ok(area) = serde_json::from_value::<Area>(item.clone()) {
                index.records.push(area);
            }
        }
    }
    if let Some(value) = value.get("last") {
        if let Ok(area) = serde_json::from_value::<Area>(value.clone()) {
            index.last = Some(area);
        }
    }
    if index.last.is_none() {
        index.last = index.records.last().cloned();
    }
    index
}

fn backup_corrupt(root: &Path, path: &Path) {
    // 固定名：损坏索引在用户修复前每次加载都会走到这里，按时间戳命名会无限堆积。
    // 内容与已有备份相同就跳过，避免每次启动都重写同一份文件。
    let backup = root.join(CORRUPT_BACKUP);
    if let (Ok(existing), Ok(current)) = (std::fs::read(&backup), std::fs::read(path)) {
        if existing == current {
            return;
        }
    }
    // 只复制、不 rename：原索引必须留在原地，后续进程再次读取时仍会看到
    // 解析错误并拒绝写回，不能因为第一次备份就把损坏文件变成 NotFound。
    if let Err(err) = std::fs::copy(path, &backup) {
        eprintln!(
            "pin-tool: 无法备份损坏的历史索引 {}：{err}",
            backup.display()
        );
    }
}

pub(super) fn unique_id() -> String {
    // 进程内计数不能省：Windows 的时钟分辨率下，多个线程可能拿到相同的
    // 纳秒值；同进程同一时间戳曾让并发写入复用同一底图文件名，索引有 4 条
    // 记录、回放却按底图去重成 3 条（CI 实测偶发）。跨进程仍由 pid 区分。
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!(
        "{}-{}-{}-{}",
        now.as_secs(),
        now.subsec_nanos(),
        std::process::id(),
        seq
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs2::FileExt;

    /// 模拟「另一个进程正持锁」：同一个锁文件再开一个句柄。flock / LockFileEx
    /// 都按「文件句柄」判冲突，同一进程的两个句柄一样会互斥，测试因此不需要
    /// 真的拉起外部进程。
    fn hold_lock(root: &Path) -> std::fs::File {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join(LOCK_FILE))
            .unwrap();
        file.try_lock_exclusive().unwrap();
        file
    }

    /// 锁被占用时必须超时返回可读错误，而且不能碰索引文件。
    ///
    /// 这正是 CAP-6 的回归点：旧实现 `lock_exclusive()` 会一直阻塞，
    /// 持锁进程被挂起后整个截图历史写入排队。
    #[test]
    fn lock_times_out_with_readable_error_when_held() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sentinel = r#"{"version":4,"last":null,"records":[]}"#;
        std::fs::write(root.join(INDEX_FILE), sentinel).unwrap();
        let held = hold_lock(root);

        let started = Instant::now();
        let err =
            acquire_lock(root, Duration::from_millis(120), Duration::from_millis(10)).unwrap_err();
        let message = format!("{err:#}");

        assert!(message.contains("占用"), "错误要说明是谁挡着：{message}");
        assert!(
            message.contains("索引保持不变"),
            "错误要承诺没有写坏索引：{message}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "必须在超时后立刻返回，不能无限等锁"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(INDEX_FILE)).unwrap(),
            sentinel,
            "拿不到锁就不能改写索引"
        );

        // 释放后同一路径应能正常拿锁：超时逻辑不能留下坏状态。
        drop(held);
        acquire_lock(root, Duration::from_millis(500), Duration::from_millis(10)).unwrap();
    }

    /// 没有竞争时 `lock_index` 的正常路径不受超时改造影响。
    #[test]
    fn lock_is_acquired_when_uncontended() {
        let dir = tempfile::tempdir().unwrap();
        let _lock = lock_index(dir.path()).unwrap();
    }
}
