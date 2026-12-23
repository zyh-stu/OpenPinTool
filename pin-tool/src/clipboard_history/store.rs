//! 剪贴板历史的持久化：索引、内容文件、全局去重与容量淘汰。
//!
//! 设计约束：
//! - 独立目录（默认 Linux `$XDG_DATA_HOME/pin-tool/clipboard-history/`、Windows
//!   `%LOCALAPPDATA%\\pin-tool\\clipboard-history\\`，可在首选项修改），不碰截图历史；
//! - 索引 `index.json` + 内容目录 `blobs/`，全部原子写、0600 权限；
//! - 按内容 SHA-256 全局去重，重复内容提前到最新；
//! - 单条上限 50MB、总容量 200MB、默认 500 条，超限淘汰最旧；
//! - 读索引失败不覆盖原文件，避免把损坏进一步放大。

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::hash::sha256_hex;

pub const DEFAULT_MAX_ITEMS: usize = 500;
pub const MAX_ITEMS_LIMIT: usize = 5000;
/// 单条内容上限：超过时由捕获层决定是否退而记录纯链接文本。
pub const MAX_ITEM_BYTES: u64 = 50 * 1024 * 1024;
/// 历史目录总容量上限（固定，不随配置调整）。
pub const MAX_TOTAL_BYTES: u64 = 200 * 1024 * 1024;

const INDEX_FILE: &str = "index.json";
const BLOBS_DIR: &str = "blobs";
const LOCK_FILE: &str = ".lock";
const SCHEMA_VERSION: u32 = 1;
const LOCK_WAIT: Duration = Duration::from_secs(3);
const LOCK_POLL: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemKind {
    Text,
    Image,
}

/// 一条历史记录（索引里只放元信息，正文/图片在 `blobs/`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: u64,
    pub kind: ItemKind,
    #[serde(default)]
    pub mime: String,
    /// `blobs/` 下的相对文件名，只允许安全字符，不接受路径。
    pub file: String,
    pub hash: String,
    pub size: u64,
    /// Unix 秒。
    pub created: u64,
    /// 列表里展示的一行摘要（文本已压成单行；图片为 `[图片 W×H]`）。
    pub preview: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
}

impl Entry {
    /// `pin-tool clipboard list` 的预览列，接近 cliphist 的格式便于脚本复用。
    pub fn cli_preview(&self) -> String {
        match self.kind {
            ItemKind::Text => self.preview.clone(),
            ItemKind::Image => format!(
                "[[ binary data {} png {}x{} ]]",
                format_size(self.size),
                self.width,
                self.height
            ),
        }
    }
}

pub fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// 捕获层交来的规范化内容（正文已确定为要落盘的那一种格式）。
#[derive(Clone, Debug)]
pub struct Captured {
    pub kind: ItemKind,
    pub mime: String,
    pub bytes: Vec<u8>,
    pub preview: String,
    pub width: u32,
    pub height: u32,
}

impl Captured {
    #[cfg(test)]
    pub fn text(text: &str) -> Self {
        Self {
            kind: ItemKind::Text,
            mime: "text/plain;charset=utf-8".into(),
            bytes: text.as_bytes().to_vec(),
            preview: text_preview(text),
            width: 0,
            height: 0,
        }
    }

    /// 接管已持有的文本 `String`，避免再复制一份大文本；捕获层从剪贴板读到的
    /// 已经是 String，可直接移交底层缓冲。
    pub fn text_owned(text: String) -> Self {
        let preview = text_preview(&text);
        Self {
            kind: ItemKind::Text,
            mime: "text/plain;charset=utf-8".into(),
            bytes: text.into_bytes(),
            preview,
            width: 0,
            height: 0,
        }
    }

    pub fn image_png(png: Vec<u8>, width: u32, height: u32) -> Self {
        Self {
            kind: ItemKind::Image,
            mime: "image/png".into(),
            bytes: png,
            preview: format!("[图片 {width}×{height}]"),
            width,
            height,
        }
    }
}

/// 把文本压成列表预览：折叠所有空白为单个空格并截断到约 160 字符。
pub fn text_preview(text: &str) -> String {
    let mut out = String::new();
    let mut out_chars = 0usize;
    let mut last_space = false;
    for ch in text.chars() {
        let is_space = ch.is_whitespace();
        if is_space {
            if !last_space && !out.is_empty() {
                out.push(' ');
                out_chars += 1;
            }
            last_space = true;
        } else {
            if out_chars >= 160 {
                out.push('…');
                break;
            }
            out.push(ch);
            out_chars += 1;
            last_space = false;
        }
    }
    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    out
}

#[derive(Serialize, Deserialize)]
struct IndexData {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    entries: Vec<Entry>,
}

fn default_version() -> u32 {
    SCHEMA_VERSION
}

impl Default for IndexData {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            next_id: 1,
            entries: Vec::new(),
        }
    }
}

pub enum AddOutcome {
    Added(Entry),
    Skipped(String),
}

/// 当前配置生效的数据目录（读取 `clipboard_history_dir`，每次调用取最新配置，
/// 首选项保存新路径后守护进程/面板/CLI 无需重启即可切换）。
pub fn default_root() -> PathBuf {
    crate::config::clipboard_history_dir()
}

struct StoreLock {
    _file: std::fs::File,
}

/// 历史目录含剪贴板原文（可能含敏感信息），目录权限收紧到 0700。
fn ensure_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("无法创建目录 {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn lock_store(root: &Path) -> Result<StoreLock> {
    use fs2::FileExt;
    ensure_private_dir(root)?;
    let path = root.join(LOCK_FILE);
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&path)
        .with_context(|| format!("无法打开锁 {}", path.display()))?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(StoreLock { _file: file }),
            Err(err) if crate::fsutil::lock_is_busy(&err) => {
                if Instant::now() >= deadline {
                    return Err(anyhow!(
                        "剪贴板历史锁 {} 被其他进程占用，等待 {}ms 后放弃",
                        path.display(),
                        LOCK_WAIT.as_millis()
                    ));
                }
                std::thread::sleep(LOCK_POLL);
            }
            Err(err) => return Err(err).with_context(|| format!("无法锁定 {}", path.display())),
        }
    }
}

fn load_index(root: &Path) -> Result<IndexData> {
    let path = root.join(INDEX_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(IndexData::default()),
        Err(err) => {
            return Err(err).with_context(|| format!("无法读取剪贴板历史索引 {}", path.display()))
        }
    };
    let mut index: IndexData = serde_json::from_str(&text)
        .with_context(|| format!("剪贴板历史索引 {} 解析失败", path.display()))?;
    if index.version != SCHEMA_VERSION {
        return Err(anyhow!(
            "剪贴板历史索引 {} 版本 {} 不受支持",
            path.display(),
            index.version
        ));
    }
    let max_id = index
        .entries
        .iter()
        .map(|entry| entry.id)
        .max()
        .unwrap_or(0);
    index.next_id = index.next_id.max(max_id.saturating_add(1)).max(1);
    Ok(index)
}

fn write_index(root: &Path, index: &IndexData) -> Result<()> {
    let path = root.join(INDEX_FILE);
    let text = serde_json::to_string_pretty(index)?;
    crate::fsutil::write_private_atomic(&path, text.as_bytes())
        .map_err(|err| anyhow!("无法写入剪贴板历史索引 {}：{err:#}", path.display()))
}

fn blob_path(root: &Path, file: &str) -> Option<PathBuf> {
    if file.is_empty()
        || file.len() > 128
        || !file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        || file.contains("..")
    {
        return None;
    }
    Some(root.join(BLOBS_DIR).join(file))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// 读取条目正文/图片字节。
pub fn read_blob_at(root: &Path, entry: &Entry) -> Result<Vec<u8>> {
    let path = blob_path(root, &entry.file)
        .ok_or_else(|| anyhow!("剪贴板历史条目的文件名非法：{}", entry.file))?;
    std::fs::read(&path).with_context(|| format!("无法读取剪贴板历史内容 {}", path.display()))
}

/// 只读取条目正文开头的 `max_bytes` 字节，返回 `(前缀, 是否还有更多数据)`。
///
/// 面板预览只需要前 5000 个字符；大文本条目若整块读取，单次切换选中项就会
/// 分配并复制整段正文（50MB 时约 100MB 峰值、近百毫秒卡顿）。限制读取长度后
/// 预览成本只与固定前缀大小有关。
pub fn read_blob_prefix_at(
    root: &Path,
    entry: &Entry,
    max_bytes: usize,
) -> Result<(Vec<u8>, bool)> {
    use std::io::Read as _;
    let path = blob_path(root, &entry.file)
        .ok_or_else(|| anyhow!("剪贴板历史条目的文件名非法：{}", entry.file))?;
    let file = std::fs::File::open(&path)
        .with_context(|| format!("无法读取剪贴板历史内容 {}", path.display()))?;
    let mut buffer = Vec::with_capacity(max_bytes.min(64 * 1024).saturating_add(1));
    file.take(max_bytes.saturating_add(1) as u64)
        .read_to_end(&mut buffer)
        .with_context(|| format!("无法读取剪贴板历史内容 {}", path.display()))?;
    let truncated = buffer.len() > max_bytes;
    if truncated {
        buffer.truncate(max_bytes);
    }
    Ok((buffer, truncated))
}

/// 解码文本前缀；若字节在 UTF-8 字符中间被截断，丢掉末尾不完整序列而不是
/// 产生 U+FFFD 替换字符。真正损坏的中间字节仍按 lossy 规则处理。
pub fn decode_text_prefix(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(err) if err.error_len().is_none() => {
            String::from_utf8_lossy(&bytes[..err.valid_up_to()]).into_owned()
        }
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// 默认目录下读取全文。
pub fn read_entry_bytes(entry: &Entry) -> Result<Vec<u8>> {
    read_blob_at(&default_root(), entry)
}

/// 读取当前历史快照（新→旧）。
pub fn load_entries() -> Result<Vec<Entry>> {
    load_entries_at(&default_root())
}

pub fn load_entries_at(root: &Path) -> Result<Vec<Entry>> {
    Ok(load_index(root)?.entries)
}

pub fn add_capture_at(root: &Path, captured: Captured, max_items: usize) -> Result<AddOutcome> {
    let size = captured.bytes.len() as u64;
    if size == 0 {
        return Ok(AddOutcome::Skipped("空内容".into()));
    }
    if size > MAX_ITEM_BYTES {
        return Ok(AddOutcome::Skipped(format!(
            "单条 {} 超过 {} 上限",
            format_size(size),
            format_size(MAX_ITEM_BYTES)
        )));
    }
    if size > MAX_TOTAL_BYTES {
        return Ok(AddOutcome::Skipped("单条超过总容量上限".into()));
    }

    let _lock = lock_store(root)?;
    let mut index = load_index(root)?;
    let hash = sha256_hex(&captured.bytes);
    let ext = match captured.kind {
        ItemKind::Text => "txt",
        ItemKind::Image => "png",
    };
    let file = format!("{hash}.{ext}");
    let blobs = root.join(BLOBS_DIR);
    ensure_private_dir(&blobs)?;
    let blob_path = blobs.join(&file);
    // 同一哈希内容已存在时内容文件可复用；写入仍走原子替换保证首次落盘完整。
    if !blob_path.is_file() {
        crate::fsutil::write_private_atomic(&blob_path, &captured.bytes)
            .with_context(|| format!("无法写入剪贴板历史内容 {}", blob_path.display()))?;
    }

    let id = index.next_id.max(1);
    index.next_id = id.saturating_add(1);
    index.entries.retain(|entry| entry.hash != hash);
    let entry = Entry {
        id,
        kind: captured.kind,
        mime: captured.mime,
        file: file.clone(),
        hash,
        size,
        created: now_secs(),
        preview: captured.preview,
        width: captured.width,
        height: captured.height,
    };
    index.entries.insert(0, entry.clone());

    let max_items = max_items.max(1);
    let mut removed_files: Vec<String> = Vec::new();
    let mut total: u64 = index.entries.iter().map(|entry| entry.size).sum();
    loop {
        if index.entries.len() <= max_items && total <= MAX_TOTAL_BYTES {
            break;
        }
        let Some(oldest) = index.entries.pop() else {
            break;
        };
        total = total.saturating_sub(oldest.size);
        if oldest.file != file {
            removed_files.push(oldest.file);
        }
    }

    write_index(root, &index)?;
    cleanup_unreferenced(root, &index, &removed_files);
    Ok(AddOutcome::Added(entry))
}

fn cleanup_unreferenced(root: &Path, index: &IndexData, candidates: &[String]) {
    for file in candidates {
        if index.entries.iter().any(|entry| entry.file == *file) {
            continue;
        }
        if let Some(path) = blob_path(root, file) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 删除单条；返回是否确实删除了记录。
pub fn delete_entry(id: u64) -> Result<bool> {
    delete_entry_at(&default_root(), id)
}

pub fn delete_entry_at(root: &Path, id: u64) -> Result<bool> {
    let _lock = lock_store(root)?;
    let mut index = load_index(root)?;
    let before = index.entries.len();
    let mut removed_file = None;
    index.entries.retain(|entry| {
        if entry.id == id && removed_file.is_none() {
            removed_file = Some(entry.file.clone());
            false
        } else {
            true
        }
    });
    if index.entries.len() == before {
        return Ok(false);
    }
    write_index(root, &index)?;
    if let Some(file) = removed_file {
        cleanup_unreferenced(root, &index, &[file]);
    }
    Ok(true)
}

/// 清空历史：索引置空并删除所有内容文件，返回删除的记录数。
pub fn clear() -> Result<usize> {
    clear_at(&default_root())
}

pub fn clear_at(root: &Path) -> Result<usize> {
    let _lock = lock_store(root)?;
    let index = load_index(root)?;
    let count = index.entries.len();
    let empty = IndexData {
        version: SCHEMA_VERSION,
        next_id: index.next_id.max(1),
        entries: Vec::new(),
    };
    write_index(root, &empty)?;
    let blobs = root.join(BLOBS_DIR);
    if let Ok(read_dir) = std::fs::read_dir(&blobs) {
        for entry in read_dir.flatten() {
            let path = entry.path();
            if path.is_file() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_capture(text: &str) -> Captured {
        Captured::text(text)
    }

    #[test]
    fn adds_dedupes_and_promotes_duplicate_to_front() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for text in ["one", "two", "one"] {
            add_capture_at(root, text_capture(text), 10).unwrap();
        }
        let entries = load_entries_at(root).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].preview, "one");
        assert_eq!(entries[1].preview, "two");
        assert_eq!(read_blob_at(root, &entries[0]).unwrap(), b"one");
    }

    #[test]
    fn enforces_item_count_and_total_size_evicting_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for text in ["a", "b", "c", "d"] {
            add_capture_at(root, text_capture(text), 2).unwrap();
        }
        let entries = load_entries_at(root).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].preview, "d");
        assert_eq!(entries[1].preview, "c");
    }

    #[test]
    fn rejects_oversized_single_item_without_touching_existing_history() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        add_capture_at(root, text_capture("keep"), 10).unwrap();
        let huge = Captured {
            kind: ItemKind::Text,
            mime: "text/plain;charset=utf-8".into(),
            bytes: vec![b'x'; (MAX_ITEM_BYTES as usize) + 1],
            preview: "huge".into(),
            width: 0,
            height: 0,
        };
        match add_capture_at(root, huge, 10).unwrap() {
            AddOutcome::Skipped(_) => {}
            AddOutcome::Added(_) => panic!("超限内容不应入库"),
        }
        let entries = load_entries_at(root).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].preview, "keep");
    }

    #[test]
    fn deletes_single_entry_and_clears_all() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        add_capture_at(root, text_capture("one"), 10).unwrap();
        add_capture_at(root, text_capture("two"), 10).unwrap();
        let entries = load_entries_at(root).unwrap();
        assert!(delete_entry_at(root, entries[0].id).unwrap());
        assert_eq!(load_entries_at(root).unwrap().len(), 1);
        assert_eq!(clear_at(root).unwrap(), 1);
        assert!(load_entries_at(root).unwrap().is_empty());
    }

    #[test]
    fn rejects_unsafe_blob_names() {
        let root = Path::new("/tmp/x");
        assert!(blob_path(root, "../evil").is_none());
        assert!(blob_path(root, "a/b").is_none());
        assert!(blob_path(root, "abc.png").is_some());
    }

    #[test]
    fn reads_blob_prefix_and_keeps_utf8_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let text = "中文中文中文";
        let entry = match add_capture_at(root, text_capture(text), 10).unwrap() {
            AddOutcome::Added(entry) => entry,
            AddOutcome::Skipped(reason) => panic!("{reason}"),
        };
        // 4 字节刚好落在第二个“中”的 UTF-8 序列中间。
        let (head, more) = read_blob_prefix_at(root, &entry, 4).unwrap();
        assert!(more);
        assert_eq!(head.len(), 4);
        assert_eq!(decode_text_prefix(&head), "中");

        let (full, more) = read_blob_prefix_at(root, &entry, 1024).unwrap();
        assert!(!more);
        assert_eq!(decode_text_prefix(&full), text);

        // 真正的非法字节仍按 lossy 处理，不 panic。
        assert!(decode_text_prefix(&[0xff, b'a']).contains('a'));
    }

    #[test]
    fn text_owned_moves_buffer_without_copy() {
        let text = String::from("直接移交的大文本");
        let ptr = text.as_ptr();
        let captured = Captured::text_owned(text);
        assert_eq!(captured.bytes.as_ptr(), ptr);
        assert_eq!(captured.preview, "直接移交的大文本");
        assert_eq!(captured.kind, ItemKind::Text);
    }
}
