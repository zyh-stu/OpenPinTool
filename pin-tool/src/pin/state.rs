//! 贴图进程的运行时状态：显示/隐藏全部、注册表、关闭栈。
//!
//! 这些数据放在 `$XDG_RUNTIME_DIR/pin-tool` 下，随登录会话失效；关闭栈里的图片
//! 仍由贴图进程的临时文件提供，因此关闭后可以重新打开。
//! 这里刻意不引入 socket/DBus：CLI 原子写状态文件，贴图进程轮询即可。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::pin::spec::PinSpec;

#[derive(Clone, Debug, Serialize, Deserialize)]
/// 运行时显示状态。文件缺失或损坏时按“可见”处理，避免一次坏文件让贴图全部消失。
pub struct State {
    #[serde(default = "default_visible")]
    pub images_visible: bool,
}

fn default_visible() -> bool {
    true
}

impl Default for State {
    fn default() -> Self {
        Self {
            images_visible: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    Show,
    Hide,
    Toggle,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
/// 贴在运行时目录里的注册信息，用于发现死进程和排查窗口状态。
pub struct Registration {
    pub pid: u32,
    #[serde(flatten)]
    pub spec: PinSpec,
    pub started_at: u64,
}

/// 关闭的贴图。保存重新打开所需的全部参数，避免依赖历史记录的淘汰状态。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClosedPin {
    #[serde(flatten)]
    pub spec: PinSpec,
    pub at: u64,
}

pub fn registry_dir() -> PathBuf {
    crate::config::runtime_dir().join("pins")
}

/// 读取当前是否显示全部贴图；没有状态文件时视为可见。
pub fn images_visible() -> bool {
    images_visible_at(&crate::config::runtime_dir())
}

/// 显示、隐藏或翻转全部贴图；CLI 和守护进程共用。
pub fn set_visibility(mode: Visibility) -> Result<()> {
    set_visibility_at(&crate::config::runtime_dir(), mode)
}

/// 写入当前贴图进程的注册信息；失败不阻止贴图显示。
pub fn register(spec: &PinSpec) -> Result<()> {
    let dir = registry_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("无法创建贴图注册目录 {}", dir.display()))?;
    let registration = Registration {
        pid: std::process::id(),
        spec: spec.clone(),
        started_at: now_millis(),
    };
    write_json(
        &dir.join(format!("{}.json", registration.pid)),
        &registration,
    )
}

pub fn unregister() {
    let path = registry_dir().join(format!("{}.json", std::process::id()));
    let _ = std::fs::remove_file(path);
}

/// 清理 pid 已不存在的注册项；只在 Unix 上做真实的进程探测。
pub fn cleanup_dead() {
    cleanup_dead_at(&crate::config::runtime_dir(), &crate::config::cache_dir());
}

/// 把关闭的贴图压入关闭栈；超过上限时最旧项连同临时图片一起删除。
pub fn push_closed(record: ClosedPin, max: usize) -> Result<()> {
    push_closed_at(&crate::config::runtime_dir(), record, max)
}

/// 取出最新一张可恢复的关闭贴图；文件已经不存在时丢弃该记录并继续找下一张。
pub fn take_closed() -> Option<ClosedPin> {
    take_closed_at(&crate::config::runtime_dir())
}

/// 清空关闭栈，连同其中临时图片一起删除。
///
/// `max_closed_images == 0` 表示「关闭即销毁」，但关闭栈里可能还留着改成 0
/// 之前的记录（或旧版本写的记录）；不主动清就会一直等到 3 天 TTL，期间
/// `cleanup_temp_images` 还会把它们当作“仍被引用”保护起来。只删关闭栈记录
/// 与 ephemeral 临时图，用户自己钉的文件绝不能碰。
pub fn clear_closed() {
    clear_closed_at(&crate::config::runtime_dir());
}

/// 销毁贴图时清掉指向同一文件的关闭记录，避免下次粘贴又把它打开。
pub fn remove_closed_for_file(file: &Path) {
    remove_closed_for_file_at(&crate::config::runtime_dir(), file);
}

pub(super) fn images_visible_at(root: &Path) -> bool {
    let path = root.join("state.json");
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<State>(&text).ok())
        .map(|state| state.images_visible)
        .unwrap_or(true)
}

/// 运行时状态锁的最长等待与轮询间隔；与配置锁同量级（M4 的教训）。
const STATE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
const STATE_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(10);

fn set_visibility_at(root: &Path, mode: Visibility) -> Result<()> {
    set_visibility_at_with_wait(root, mode, STATE_LOCK_WAIT)
}

/// 可注入等待上限的版本，供单测验证「被占用时超时而不是丢更新」。
fn set_visibility_at_with_wait(
    root: &Path,
    mode: Visibility,
    wait: std::time::Duration,
) -> Result<()> {
    use fs2::FileExt as _;

    std::fs::create_dir_all(root)
        .with_context(|| format!("无法创建运行时目录 {}", root.display()))?;
    let path = root.join("state.json");
    // 先占稳定锁文件，再读改写：两个并发 CLI（如连续 toggle）否则会各自读到
    // 旧快照，后写者把前者的翻转覆盖掉（L31）。
    let lock_path = root.join("state.json.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("无法打开状态锁 {}", lock_path.display()))?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => break,
            Err(err) if crate::fsutil::lock_is_busy(&err) => {}
            Err(err) => {
                return Err(err).with_context(|| format!("无法锁定状态 {}", lock_path.display()))
            }
        }
        if std::time::Instant::now() >= deadline {
            anyhow::bail!(
                "贴图显示状态锁 {} 被其他 pin-tool 进程占用，等待 {} 毫秒后放弃；本次切换未生效",
                lock_path.display(),
                wait.as_millis()
            );
        }
        std::thread::sleep(STATE_LOCK_POLL);
    }

    let mut state = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<State>(&text).ok())
        .unwrap_or_default();
    state.images_visible = match mode {
        Visibility::Show => true,
        Visibility::Hide => false,
        Visibility::Toggle => !state.images_visible,
    };
    write_json(&path, &state)
}

fn cleanup_dead_at(root: &Path, cache: &Path) {
    let dir = root.join("pins");
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(pid) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse::<i32>().ok())
            else {
                // 崩溃遗留的 `*.json.tmp` 之类无法解析的文件：只在明显过期时
                // 回收，避免删掉并发进程正在写的临时文件（与历史目录同一规则）。
                let stale = entry
                    .metadata()
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok())
                    .map(|age| age > std::time::Duration::from_secs(3600))
                    .unwrap_or(false);
                if stale {
                    let _ = std::fs::remove_file(path);
                }
                continue;
            };
            if !crate::platform::process_alive(pid) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    // 顺带回收被 kill 的贴图进程留下的临时图片；正在显示/可恢复的贴图
    // 都在注册表或关闭栈里，会被 keep 排除。
    crate::fsutil::cleanup_temp_images(
        cache,
        &referenced_image_files(root),
        std::time::Duration::from_secs(3 * 24 * 3600),
    );
}

/// 注册表与关闭栈引用的图片路径，临时图回收时不能删。
///
/// 这里必须与 `cleanup_temp_images` 用同一口径：`entry.path()` 是普通写法
/// （`C:\...`），而关闭栈/注册表里的路径来自 `canonicalize`，Windows 上曾是
/// `\\?\C:\...`。取用时统一 [`PinSpec::with_absolute_file`] 同一份归一化，
/// 否则 3 天后仍被引用的临时图会被当孤儿删掉（PIN-1）。
fn referenced_image_files(root: &Path) -> std::collections::HashSet<PathBuf> {
    use crate::pin::spec::normalize_path;

    let mut keep = std::collections::HashSet::new();
    for (_, record) in load_closed(&root.join("closed")) {
        keep.insert(normalize_path(&record.spec.file));
    }
    let Ok(entries) = std::fs::read_dir(root.join("pins")) else {
        return keep;
    };
    for entry in entries.flatten() {
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        if let Ok(registration) = serde_json::from_str::<Registration>(&text) {
            keep.insert(normalize_path(&registration.spec.file));
        }
    }
    keep
}

fn push_closed_at(root: &Path, mut record: ClosedPin, max: usize) -> Result<()> {
    // 落盘前统一路径口径，与 `referenced_image_files` 的可比性有关（PIN-1）。
    record.spec.file = crate::pin::spec::normalize_path(&record.spec.file);
    let dir = root.join("closed");
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("无法创建关闭栈目录 {}", dir.display()))?;
    if max == 0 {
        if record.spec.ephemeral {
            let _ = std::fs::remove_file(&record.spec.file);
        }
        return Ok(());
    }
    // 时钟回拨（NTP 校时）会让刚关闭的记录看起来比旧记录还旧，随后被 trim
    // 当成最旧的删掉，用户就恢复不了刚关掉的贴图。以现有最大时间为基线单调递增。
    let max_at = load_closed(&dir)
        .iter()
        .map(|(_, record)| record.at)
        .max()
        .unwrap_or(0);
    record.at = record.at.max(max_at.saturating_add(1));
    let name = format!("{}-{}.json", record.at, std::process::id());
    write_json(&dir.join(name), &record)?;
    trim_closed_at(root, max);
    Ok(())
}

/// 读取关闭栈的全部记录；损坏的单条记录直接跳过。
///
/// 读出来就归一化路径：旧版本（以及 Windows 上任何走 `canonicalize` 的写入）
/// 可能留下 `\\?\C:\...` 记录，比较/打开时都要与普通写法一致（PIN-1）。
fn load_closed(dir: &Path) -> Vec<(PathBuf, ClosedPin)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            // 认领时记录会被 rename 成 `.claim-*` 墓碑名；只读取正式 `.json` 记录，
            // 否则并发读取者可能把正在被认领的记录当成第二条可用记录。
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                return None;
            }
            let mut record =
                serde_json::from_str::<ClosedPin>(&std::fs::read_to_string(&path).ok()?).ok()?;
            record.spec.file = crate::pin::spec::normalize_path(&record.spec.file);
            Some((path, record))
        })
        .collect()
}

fn trim_closed_at(root: &Path, max: usize) {
    trim_closed_records(load_closed(&root.join("closed")), max);
}

/// 裁剪已在内存里的记录列表（单独成函数便于单测覆盖「记录已被别人抢走」）。
fn trim_closed_records(mut records: Vec<(PathBuf, ClosedPin)>, max: usize) {
    if records.len() <= max {
        return;
    }
    records.sort_by_key(|(_, record)| record.at);
    let remove = records.len() - max;
    for (path, record) in records.into_iter().take(remove) {
        // 记录归属按「删除记录文件成功」仲裁（与 `take_closed_at` 同一规则）：
        // 另一个进程已经抢走这条记录时，临时图属于它，这里不能再删（M3）。
        if !claim_closed_record(&path) {
            continue;
        }
        if record.spec.ephemeral {
            let _ = std::fs::remove_file(&record.spec.file);
        }
    }
}

/// 取出最新一条关闭记录，并且只有“抢到记录文件”的进程才有权恢复它。
///
/// 连按两次 F3 会并发两个进程，它们看到的是同一条记录。旧实现先 `remove_file`
/// 再 `is_file()`，两个进程都能通过检查 → 同一张图恢复成两个贴图、共享一个
/// 临时文件；销毁其中一个会删掉文件，另一个变成破图（DMN-10）。
/// 认领通过目录级文件锁串行化：拿到锁后再确认并删除记录，失败者直接跳过
/// （可能已被另一个进程拿走，也可能是权限问题——两种情况都不该再恢复）。
fn take_closed_at(root: &Path) -> Option<ClosedPin> {
    let mut records = load_closed(&root.join("closed"));
    records.sort_by_key(|(_, record)| std::cmp::Reverse(record.at));
    for (record_path, record) in records {
        if !claim_closed_record(&record_path) {
            // 已失去这条记录的所有权：绝不能再把它的图片交给第二个贴图。
            continue;
        }
        if record.spec.file.is_file() {
            return Some(record);
        }
        // 图片已经没了：连记录带临时图一起回收，继续找下一条。
        if record.spec.ephemeral {
            let _ = std::fs::remove_file(&record.spec.file);
        }
    }
    None
}

/// 关闭记录的仲裁：只有拿到目录级认领锁并成功删除记录的调用者才有权恢复它。
///
/// 单独成函数是为了让这条规则可以被单测直接覆盖（第二次调用必然失败），
/// 而不是只能靠时序去碰并发。不能用 `remove_file`/`rename` 的返回值仲裁：
/// Windows 上两个线程并发删除或重命名同一个文件时可能都返回成功（CI 实测），
/// 导致同一条记录被恢复两次。稳定锁文件用 fs2 排他锁串行化，进程崩溃时锁由
/// 操作系统自动释放，不会留下死锁；锁文件固定 `.claim.lock` 不会被 `load_closed` 读取。
fn claim_closed_record(record_path: &Path) -> bool {
    use fs2::FileExt as _;

    let parent = record_path.parent().unwrap_or_else(|| Path::new("."));
    let lock_path = parent.join(".claim.lock");
    let Ok(lock) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
    else {
        return false;
    };
    if lock.lock_exclusive().is_err() {
        return false;
    }
    let claimed = std::fs::remove_file(record_path).is_ok();
    let _ = fs2::FileExt::unlock(&lock);
    claimed
}

/// 清空关闭栈：删记录，并删除 ephemeral 临时图（用户文件不动）。
///
/// 与 `trim_closed_at` 同一仲裁：只有删掉记录文件才算这条记录归本进程，
/// 否则临时图可能已被 `take_closed_at` 认领，不能删（M3）。
fn clear_closed_at(root: &Path) {
    clear_closed_records(load_closed(&root.join("closed")));
}

/// 清空已在内存里的记录列表；与 `trim_closed_records` 同一仲裁（M3）。
fn clear_closed_records(records: Vec<(PathBuf, ClosedPin)>) {
    for (path, record) in records {
        if !claim_closed_record(&path) {
            continue;
        }
        if record.spec.ephemeral {
            let _ = std::fs::remove_file(&record.spec.file);
        }
    }
}

fn remove_closed_for_file_at(root: &Path, file: &Path) {
    // 调用方传来的可能是 `\\?\` 写法，记录读出来已归一化，比较前再统一一次。
    let target = crate::pin::spec::normalize_path(file);
    for (path, record) in load_closed(&root.join("closed")) {
        if record.spec.file == target {
            let _ = claim_closed_record(&path);
        }
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value).context("无法序列化贴图状态")?;
    crate::fsutil::write_atomic(path, &bytes)
}

/// Unix 毫秒时间戳：贴图状态与关闭栈都用它排序，必须只有一份实现。
pub(super) fn now_millis() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    now.as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn closed(file: &str, at: u64, ephemeral: bool) -> ClosedPin {
        ClosedPin {
            spec: PinSpec {
                file: PathBuf::from(file),
                x: 1.0,
                y: 2.0,
                ui_scale: 1.0,
                zoom: 1.0,
                hole_mask: false,
                ephemeral,
            },
            at,
        }
    }

    #[test]
    fn visibility_can_toggle_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        assert!(images_visible_at(dir.path()));
        set_visibility_at(dir.path(), Visibility::Hide).unwrap();
        assert!(!images_visible_at(dir.path()));
        set_visibility_at(dir.path(), Visibility::Toggle).unwrap();
        assert!(images_visible_at(dir.path()));
    }

    #[test]
    fn state_lock_times_out_instead_of_overwriting_an_in_flight_toggle() {
        use fs2::FileExt as _;

        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("state.json.lock");
        let held = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        held.lock_exclusive().unwrap();

        let err = set_visibility_at_with_wait(
            dir.path(),
            Visibility::Toggle,
            std::time::Duration::from_millis(40),
        )
        .expect_err("锁被占用时不能读改写");
        assert!(err.to_string().contains("占用"), "错误要能直接展示给用户");

        drop(held);
        set_visibility_at_with_wait(
            dir.path(),
            Visibility::Toggle,
            std::time::Duration::from_millis(40),
        )
        .unwrap();
        assert!(
            !images_visible_at(dir.path()),
            "Show 之后一次 Toggle 应变为隐藏"
        );
    }

    #[test]
    fn closed_stack_is_lifo_and_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<_> = (0..3)
            .map(|i| {
                let path = dir.path().join(format!("pin-{i}.png"));
                std::fs::write(&path, b"png").unwrap();
                path
            })
            .collect();
        for (i, path) in files.iter().enumerate() {
            push_closed_at(
                dir.path(),
                closed(&path.to_string_lossy(), i as u64, true),
                2,
            )
            .unwrap();
        }

        assert!(!files[0].exists(), "oldest closed image must be destroyed");
        let newest = take_closed_at(dir.path()).unwrap();
        assert!(newest.spec.file.ends_with("pin-2.png"));
        let older = take_closed_at(dir.path()).unwrap();
        assert!(older.spec.file.ends_with("pin-1.png"));
        assert!(take_closed_at(dir.path()).is_none());
    }

    #[test]
    fn missing_closed_file_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.png");
        let present = dir.path().join("present.png");
        std::fs::write(&present, b"png").unwrap();
        push_closed_at(dir.path(), closed(&missing.to_string_lossy(), 1, true), 5).unwrap();
        push_closed_at(dir.path(), closed(&present.to_string_lossy(), 2, true), 5).unwrap();
        let record = take_closed_at(dir.path()).unwrap();
        assert!(record.spec.file.ends_with("present.png"));
    }

    #[test]
    fn destroy_removes_closed_records_for_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pin.png");
        std::fs::write(&file, b"png").unwrap();
        push_closed_at(dir.path(), closed(&file.to_string_lossy(), 1, true), 5).unwrap();
        remove_closed_for_file_at(dir.path(), &file);
        assert!(take_closed_at(dir.path()).is_none());
    }

    #[test]
    fn trimming_never_deletes_an_image_whose_record_was_claimed_elsewhere() {
        // M3：裁剪读列表之后、删记录之前，记录可能已被 take_closed_at 抢走。
        // `remove_file` 失败说明不归本次裁剪，临时图必须留着给认领者。
        let dir = tempfile::tempdir().unwrap();
        let closed_dir = dir.path().join("closed");
        std::fs::create_dir_all(&closed_dir).unwrap();
        let claimed_image = dir.path().join("claimed.png");
        let trimmed_image = dir.path().join("trimmed.png");
        let kept_image = dir.path().join("kept.png");
        for path in [&claimed_image, &trimmed_image, &kept_image] {
            std::fs::write(path, b"png").unwrap();
        }

        // 最旧的一条记录文件已不存在（被别人认领），中间那条正常，最大保留 1 条。
        let claimed_record = closed_dir.join("1.json");
        let trimmed_record = closed_dir.join("2.json");
        let kept_record = closed_dir.join("3.json");
        write_json(
            &trimmed_record,
            &closed(&trimmed_image.to_string_lossy(), 2, true),
        )
        .unwrap();
        write_json(
            &kept_record,
            &closed(&kept_image.to_string_lossy(), 3, true),
        )
        .unwrap();
        let records = vec![
            (
                claimed_record,
                closed(&claimed_image.to_string_lossy(), 1, true),
            ),
            (
                trimmed_record,
                closed(&trimmed_image.to_string_lossy(), 2, true),
            ),
            (kept_record, closed(&kept_image.to_string_lossy(), 3, true)),
        ];

        trim_closed_records(records, 1);

        assert!(claimed_image.exists(), "已被别人认领的临时图不能删");
        assert!(!trimmed_image.exists(), "自己删掉记录的临时图要回收");
        assert!(kept_image.exists(), "保留的记录与图片都要在");
    }

    #[test]
    fn clearing_never_deletes_an_image_whose_record_was_claimed_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let claimed_image = dir.path().join("claimed.png");
        let cleared_image = dir.path().join("cleared.png");
        std::fs::write(&claimed_image, b"png").unwrap();
        std::fs::write(&cleared_image, b"png").unwrap();
        let claimed_record = dir.path().join("closed").join("1.json");
        let cleared_record = dir.path().join("closed").join("2.json");
        std::fs::create_dir_all(dir.path().join("closed")).unwrap();
        write_json(
            &cleared_record,
            &closed(&cleared_image.to_string_lossy(), 2, true),
        )
        .unwrap();

        clear_closed_records(vec![
            (
                claimed_record,
                closed(&claimed_image.to_string_lossy(), 1, true),
            ),
            (
                cleared_record,
                closed(&cleared_image.to_string_lossy(), 2, true),
            ),
        ]);

        assert!(claimed_image.exists(), "认领者还要用它恢复贴图");
        assert!(!cleared_image.exists(), "自己清掉的记录要回收临时图");
    }

    #[test]
    fn dead_registration_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let pins = dir.path().join("pins");
        std::fs::create_dir_all(&pins).unwrap();
        let stale = pins.join("999999.json");
        std::fs::write(&stale, b"{}").unwrap();
        cleanup_dead_at(dir.path(), &dir.path().join("cache"));
        assert!(!stale.exists());
    }

    /// DMN-10：两个进程同时取同一条记录，只能有一个恢复成功。
    /// 目录锁内确认并删除是唯一仲裁；否则同一张图会变成两个贴图、
    /// 共享一个临时文件，销毁其中一个就把另一个打成破图。
    #[test]
    fn concurrent_takers_restore_a_record_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pin.png");
        std::fs::write(&file, b"png").unwrap();
        push_closed_at(dir.path(), closed(&file.to_string_lossy(), 1, true), 5).unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let root = dir.path().to_path_buf();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    take_closed_at(&root).is_some()
                })
            })
            .collect();
        let restored = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|restored| *restored)
            .count();
        assert_eq!(restored, 1, "同一条关闭记录只能被恢复一次");
        assert!(take_closed_at(dir.path()).is_none());
    }

    /// DMN-10 的最小单元：仲裁函数第一次调用成功，第二次必须失败。
    /// 关闭栈的恢复资格完全由它决定，失败者不得再打开同一张图。
    #[test]
    fn closed_record_can_only_be_claimed_once() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("1-1.json");
        std::fs::write(&record, b"{}").unwrap();
        assert!(claim_closed_record(&record), "第一个调用者应抢到记录");
        assert!(
            !claim_closed_record(&record),
            "记录已经不存在，不能再抢一次"
        );
    }

    #[test]
    fn load_closed_ignores_non_json_entries() {
        let dir = tempfile::tempdir().unwrap();
        let closed_dir = dir.path().join("closed");
        std::fs::create_dir_all(&closed_dir).unwrap();
        std::fs::write(closed_dir.join(".claim.lock"), b"").unwrap();
        write_json(
            &closed_dir.join("1-1.json.tmp"),
            &closed("pin.png", 1, true),
        )
        .unwrap();
        assert!(load_closed(&closed_dir).is_empty());
    }

    /// CFG-16：`max_closed_images == 0` 时清空旧记录，只删 ephemeral 临时图，
    /// 用户自己钉的文件必须留下。
    #[test]
    fn clear_closed_removes_records_and_temporary_images_only() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("pin-temp.pinraw");
        let user = dir.path().join("user.png");
        std::fs::write(&temp, b"raw").unwrap();
        std::fs::write(&user, b"png").unwrap();
        push_closed_at(dir.path(), closed(&temp.to_string_lossy(), 1, true), 5).unwrap();
        push_closed_at(dir.path(), closed(&user.to_string_lossy(), 2, false), 5).unwrap();

        clear_closed_at(dir.path());

        assert!(!temp.exists(), "关闭栈里的临时图必须一起清掉");
        assert!(user.exists(), "用户自己的文件不能删");
        assert!(take_closed_at(dir.path()).is_none());
    }

    /// PIN-1：旧版本写在关闭栈里的 `\\?\C:\...` 路径读取时归一化，
    /// 与 `read_dir` 得到的普通写法可比。
    #[cfg(windows)]
    #[test]
    fn load_closed_normalizes_verbatim_paths() {
        let dir = tempfile::tempdir().unwrap();
        let closed_dir = dir.path().join("closed");
        std::fs::create_dir_all(&closed_dir).unwrap();
        let mut record = closed(r"C:\Users\pin-tool\pin-1.pinraw", 1, false);
        record.spec.file = PathBuf::from(r"\\?\C:\Users\pin-tool\pin-1.pinraw");
        let name = closed_dir.join("1-1.json");
        write_json(&name, &record).unwrap();

        let loaded = load_closed(&closed_dir);
        assert_eq!(loaded.len(), 1);
        assert_eq!(
            loaded[0].1.spec.file,
            PathBuf::from(r"C:\Users\pin-tool\pin-1.pinraw")
        );
    }
}
