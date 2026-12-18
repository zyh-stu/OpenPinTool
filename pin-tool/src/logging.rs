//! 调试日志：`--debug` 时把所有 `eprintln!` 追加到固定文件，并给新日志加时间戳。
//!
//! 为什么不在每个调用点自己打开文件：截图/滚动采样跨越多个线程和子进程，
//! 出问题时最需要的是「按时间顺序的完整 stderr」，包括第三方库打印的 panic。
//! 这里在进程启动时把标准错误重定向到 `~/.cache/pin-tool/debug.log`
//! （Windows 为 `%LOCALAPPDATA%\pin-tool\debug.log`），现有和新增的 `eprintln!`
//! 都会自然落盘；`debug_log!` 只是额外补上时间、PID 和线程名。
//!
//! 常驻进程与截图/贴图子进程共享同一个路径，因此轮转、重新打开和写入都由
//! `debug.log.lock` 串行化。每次 `debug_log!` 都会核对当前路径的文件身份，
//! 发现别的进程已轮转就换回新文件，避免继续写被挪走的旧 inode。
//!
//! 两个平台的重定向手段不同：
//! - unix：`dup2` 把 fd 2 换成文件描述符，子进程也会继承（各自再 dup2 一次也无害）；
//! - Windows：GUI 入口 `pin-toolw.exe` 的 `STD_ERROR_HANDLE` 默认是 NULL，
//!   `eprintln!` 直接丢弃，必须 `SetStdHandle` 换成文件句柄，且句柄要活到进程退出。
//!
//! 只在显式 `--debug` / `PIN_TOOL_DEBUG=1` 时启用，日常运行不写文件。

use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

static LOG_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();

/// 单个调试日志的大小上限：超过后轮转旧文件。
///
/// 为什么是 8MB：一次截图会话通常只有几十 KB，8MB 足够留下最近几千次启动；
/// 而常驻 `--debug` 的机器如果无限追加，几天就能涨到几百 MB，`tail` 和
/// 打包回传都会变慢。`.1` 可用时继续用它，已被常驻旧句柄占用时改用唯一归档名，
/// 绝不能删除或覆盖别的进程仍在写入的文件。
///
/// 磁盘占用上限由此确定：当前日志 ≤ 8MB + `.1` ≤ 8MB + 最多 `MAX_LOG_ARCHIVES`
/// 份唯一归档（每份也是轮转那一刻的文件大小），不会再无限增长。
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

/// 唯一归档最多保留的份数：`.1` 被别的进程占用时会不断生成唯一归档，
/// 长跑 `--debug` 下若不清理，每 8MB 就永久多一个文件。只保留最近几份，
/// 既能覆盖最近几轮排查，又不会把缓存目录撑大。
const MAX_LOG_ARCHIVES: usize = 3;

/// 唯一归档名的固定中缀：`debug.log` → `debug.log.archive-<millis>-<pid>-<attempt>`。
///
/// 用可识别的前缀而不是裸 `.{millis}.{pid}.{attempt}`，是为了让清理逻辑能精确
/// 区分本模块生成的归档和用户/其它工具放在同目录的文件，绝不误删。
const LOG_ARCHIVE_INFIX: &str = ".archive-";

/// 跨进程日志锁的等待上限与轮询间隔：日志不能拖住主流程，抢不到就降级 stderr。
const LOG_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(250);
const LOG_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(5);
/// 每隔这么多行才复核一次「轮转 + 文件身份」。
///
/// 轮转阈值是 8MB，64 行日志的滞后可以忽略；换来的是每条日志只剩一次
/// try_lock/write，不再 open 锁文件与重复 stat（L9）。
const LOG_REFRESH_INTERVAL: u32 = 64;

/// 已打开的文件身份；路径名相同不代表进程仍写在同一个文件上。
#[derive(Clone, Debug, PartialEq, Eq)]
enum FileIdentity {
    #[cfg(unix)]
    Unix { dev: u64, ino: u64 },
    #[cfg(windows)]
    Windows { volume_serial: u32, file_index: u64 },
    #[cfg(not(any(unix, windows)))]
    Unsupported,
}

/// 中央日志状态。所有线程共用一把进程内锁，跨进程轮转则由独立的锁文件保护。
struct Logger {
    path: PathBuf,
    file: Option<File>,
    identity: Option<FileIdentity>,
    /// 缓存的跨进程锁句柄：每条日志都重新 open/close 锁文件是纯开销（L9）。
    lock: Option<File>,
    /// 距离上次「轮转 + 身份核对」写过的行数；到阈值再复核一次。
    writes_since_refresh: u32,
    max_bytes: u64,
    redirect_stderr: bool,
}

impl Logger {
    fn new(path: PathBuf, max_bytes: u64, redirect_stderr: bool) -> Self {
        Self {
            path,
            file: None,
            identity: None,
            lock: None,
            writes_since_refresh: 0,
            max_bytes,
            redirect_stderr,
        }
    }

    /// 取跨进程排他锁；锁文件句柄跨行复用。
    ///
    /// 用 try_lock 轮询 + 短超时而不是无限阻塞：日志永远不能拖住截图主流程，
    /// 抢不到锁时调用方降级到 stderr。
    fn acquire_lock(&mut self) -> bool {
        use fs2::FileExt as _;

        if self.lock.is_none() {
            match open_lock_file(&self.path) {
                Ok(lock) => self.lock = Some(lock),
                Err(_) => return false,
            }
        }
        let deadline = std::time::Instant::now() + LOG_LOCK_WAIT;
        loop {
            let outcome = match self.lock.as_ref() {
                Some(lock) => lock.try_lock_exclusive(),
                None => return false,
            };
            match outcome {
                Ok(()) => return true,
                Err(err) if crate::fsutil::lock_is_busy(&err) => {}
                // 句柄失效等真错误：丢掉缓存，下次重新打开。
                Err(_) => {
                    self.lock = None;
                    return false;
                }
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(LOG_LOCK_POLL);
        }
    }

    fn release_lock(&self) {
        if let Some(lock) = self.lock.as_ref() {
            let _ = fs2::FileExt::unlock(lock);
        }
    }

    /// 调用方已经持有 `debug.log.lock`。先轮转，再比较文件身份并重新打开。
    fn refresh_locked(&mut self) -> std::io::Result<Option<String>> {
        let before = match std::fs::metadata(&self.path) {
            Ok(metadata) => Some(metadata),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        let mut note = before
            .as_ref()
            .filter(|metadata| should_rotate(metadata.len(), self.max_bytes))
            .and_then(|_| rotate_if_needed_locked(&self.path, self.max_bytes));

        let current_identity = path_identity(&self.path)?;
        if current_identity.is_some() && current_identity == self.identity {
            // 轮转失败时文件身份不变；不能每条日志都重复同一条失败说明。
            return Ok(None);
        }

        let file = open_log(&self.path)?;
        let identity = file_identity(&file)?;
        self.file = Some(file);
        self.identity = Some(identity);
        if self.redirect_stderr {
            // `debug_log!` 直接写中央文件；重定向仅用于第三方/裸 `eprintln!`。
            // 重定向失败不能牺牲已经可用的中央日志，只能提示后继续。
            if let Err(err) = redirect_stderr(self.file.as_ref().unwrap()) {
                eprintln!(
                    "pin-tool: 无法把标准错误重定向到调试日志 {}: {err}",
                    self.path.display()
                );
                note.get_or_insert_with(|| {
                    format!("标准错误重定向失败（中央调试日志仍可写）: {err}")
                });
            }
        }
        Ok(note)
    }
}

/// 打开（必要时创建）调试日志；Windows 上显式允许其他进程读写共享。
///
/// 排查问题时最常见的动作是「程序还在跑，去 tail/打开日志」；默认共享模式
/// 在某些读取方（`File.ReadAllText` 这类只要求 `FileShare.Read` 的调用）下会
/// 报「文件正由另一进程使用」。这里把共享位放宽，读取方不会被写入方挡住。
fn open_log(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(windows)]
    options.share_mode(
        windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ
            | windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE
            | windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE,
    );
    options.open(path)
}

/// 读取打开句柄的身份；Windows 必须用文件索引，不能靠文件名或长度判断。
fn file_identity(file: &File) -> std::io::Result<FileIdentity> {
    #[cfg(unix)]
    {
        let metadata = file.metadata()?;
        Ok(FileIdentity::Unix {
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
        use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(FileIdentity::Windows {
            volume_serial: info.dwVolumeSerialNumber,
            file_index: ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok(FileIdentity::Unsupported)
    }
}

/// 当前路径的文件身份；路径尚未创建时返回 `None`。
fn path_identity(path: &Path) -> std::io::Result<Option<FileIdentity>> {
    #[cfg(unix)]
    {
        match std::fs::metadata(path) {
            Ok(metadata) => Ok(Some(FileIdentity::Unix {
                dev: metadata.dev(),
                ino: metadata.ino(),
            })),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }
    #[cfg(windows)]
    {
        match open_log(path) {
            Ok(file) => file_identity(&file).map(Some),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(None)
    }
}

/// 稳定锁文件不参与轮转，保证所有进程轮转前后抢的是同一把锁。
fn lock_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".lock");
    path.with_file_name(name)
}

/// 获取跨进程排他锁；锁文件打开失败时日志仍可退回 stderr，不能影响主功能。
fn lock_log(path: &Path) -> std::io::Result<File> {
    use fs2::FileExt as _;
    let lock = open_lock_file(path)?;
    lock.lock_exclusive()?;
    Ok(lock)
}

/// 打开（必要时创建）稳定的锁文件；锁与解锁由调用方负责。
fn open_lock_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(windows)]
    options.share_mode(
        windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ
            | windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE
            | windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE,
    );
    // Windows 的 LockFileEx 需要读写访问；只 append 打开会返回拒绝访问。
    options.open(lock_path(path))
}

/// 重新设置进程级 stderr 重定向；Unix 与 Windows 的句柄生命周期不同。
fn redirect_stderr(file: &File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let result = unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) };
        if result < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let redirected = unsafe {
            windows_sys::Win32::System::Console::SetStdHandle(
                windows_sys::Win32::System::Console::STD_ERROR_HANDLE,
                file.as_raw_handle(),
            )
        };
        if redirected == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok(())
    }
}

/// 首选备份路径：`debug.log` → `debug.log.1`。
fn rotated_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".1");
    path.with_file_name(name)
}

/// `.1` 已被旧进程句柄占用时，生成不会覆盖旧 inode 的唯一归档名。
fn unique_rotated_path(path: &Path, attempt: u32) -> PathBuf {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(format!(
        "{LOG_ARCHIVE_INFIX}{millis}-{}-{attempt}",
        std::process::id()
    ));
    path.with_file_name(name)
}

/// 唯一归档名的前缀（含文件主名），用于在目录里精确筛出本模块的归档。
///
/// 日志文件名总是 ASCII（`debug.log`），这里用 `to_string_lossy` 做前缀比较是
/// 安全的；比较的是我们自己拼出来的固定前缀，不会因为文件名编码差异误删。
fn archive_prefix(path: &Path) -> String {
    format!(
        "{}{LOG_ARCHIVE_INFIX}",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    )
}

/// 归档的排序键：优先取文件名里的 `<millis>-<pid>-<attempt>`（与修改时间的
/// 粗细无关，跨文件系统一致），解析失败才退回修改时间。
fn archive_sort_key(name: &str, prefix: &str, path: &Path) -> (u64, u32, u32) {
    if let Some(rest) = name.strip_prefix(prefix) {
        let mut parts = rest.split('-');
        let millis = parts.next().and_then(|part| part.parse::<u64>().ok());
        let pid = parts.next().and_then(|part| part.parse::<u32>().ok());
        let attempt = parts.next().and_then(|part| part.parse::<u32>().ok());
        if let (Some(millis), Some(pid), Some(attempt)) = (millis, pid, attempt) {
            return (millis, pid, attempt);
        }
    }
    let millis = std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|age| age.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0);
    (millis, 0, 0)
}

/// 只清理本模块生成的唯一归档，保留最新 `keep` 份。
///
/// 绝不碰 `debug.log`、`debug.log.1` 和 `debug.log.lock`：它们的名字不匹配归档
/// 前缀，`.1` 还可能被旧进程的句柄继续写入。诊断日志的清理失败必须静默，
/// 不能因为删不掉旧归档而影响截图主流程。
fn prune_log_archives(path: &Path, keep: usize) {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let prefix = archive_prefix(path);
    let mut archives: Vec<((u64, u32, u32), PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&prefix) {
                return None;
            }
            let archive = entry.path();
            Some((archive_sort_key(&name, &prefix, &archive), archive))
        })
        .collect();
    if archives.len() <= keep {
        return;
    }
    archives.sort_by_key(|(key, _)| *key);
    let remove_count = archives.len() - keep;
    for (_, archive) in archives.into_iter().take(remove_count) {
        // 删除失败静默：下一轮轮转还会再试，不影响本次继续写日志。
        let _ = std::fs::remove_file(archive);
    }
}

/// 纯判定：严格超过上限才轮转，恰好等于 8MB 仍可继续写。
fn should_rotate(len: u64, max_bytes: u64) -> bool {
    len > max_bytes
}

/// 按需轮转旧日志，返回一行说明（`None` 表示无需轮转）。
///
/// 多进程启动时各自抢同一把锁，轮转与打开新文件不会被另一进程插到中间。
#[cfg(test)]
fn rotate_if_needed(path: &Path, max_bytes: u64) -> Option<String> {
    let _lock = match lock_log(path) {
        Ok(lock) => lock,
        Err(err) => {
            return std::fs::metadata(path)
                .ok()
                .filter(|metadata| should_rotate(metadata.len(), max_bytes))
                .map(|_| format!("调试日志超过上限，但无法获取轮转锁: {err}"));
        }
    };
    rotate_if_needed_locked(path, max_bytes)
}

/// 调用方已经持有跨进程锁。任何失败都退回继续追加当前文件，日志不能因轮转断开。
fn rotate_if_needed_locked(path: &Path, max_bytes: u64) -> Option<String> {
    let len = match std::fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(_) => return None,
    };
    if !should_rotate(len, max_bytes) {
        return None;
    }
    let limit_mb = max_bytes / (1024 * 1024);
    for attempt in 0..128 {
        let backup = if attempt == 0 {
            rotated_path(path)
        } else {
            unique_rotated_path(path, attempt)
        };
        if backup.exists() {
            continue;
        }
        match std::fs::rename(path, &backup) {
            Ok(()) => {
                if attempt > 0 {
                    // `.1` 被占用时每轮都会生成唯一归档，必须按保留份数清理，
                    // 否则长跑 `--debug` 会每 8MB 永久多一个文件。
                    prune_log_archives(path, MAX_LOG_ARCHIVES);
                }
                return Some(format!(
                    "调试日志超过 {limit_mb} MB，已轮转旧文件到 {}",
                    backup.display()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && attempt > 0 => {
                continue;
            }
            Err(err) => {
                return Some(format!(
                    "调试日志超过 {limit_mb} MB，但轮转失败（继续追加当前文件）: {err}"
                ));
            }
        }
    }
    Some(format!(
        "调试日志超过 {limit_mb} MB，但找不到可用归档名（继续追加当前文件）"
    ))
}

/// 调试日志文件位置；`--debug` 帮助文案与错误提示都引用这里，避免两处漂移。
pub fn path() -> PathBuf {
    crate::config::cache_dir().join("debug.log")
}

/// 在 CLI 解析并写入 `PIN_TOOL_DEBUG` 之后调用一次。
pub fn init() {
    let mut rotation_note = None;
    let path = if crate::config::debug_enabled() {
        let path = path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut logger = Logger::new(path.clone(), MAX_LOG_BYTES, true);
        match lock_log(&path) {
            Ok(lock) => {
                // 锁句柄存进 Logger 供后续写行复用，避免每条日志重新 open。
                logger.lock = Some(lock);
                match logger.refresh_locked() {
                    Ok(note) => rotation_note = note,
                    Err(err) => {
                        eprintln!("pin-tool: 无法打开调试日志 {}: {err}", path.display());
                    }
                }
                logger.release_lock();
            }
            Err(err) => {
                eprintln!(
                    "pin-tool: 无法获取调试日志锁 {}: {err}",
                    lock_path(&path).display()
                );
            }
        }
        let _ = LOGGER.set(Mutex::new(logger));
        Some(path)
    } else {
        None
    };
    let _ = LOG_PATH.set(path);
    // 先记一行日志路径：排查时用户/agent 第一件事就是找对文件。
    if let Some(Some(path)) = LOG_PATH.get() {
        crate::debug_log!("debug log: {}", path.display());
    }
    // 轮转结果要落在新日志里：`rename` 失败时用户至少能知道「日志没断，只是超限」。
    if let Some(note) = rotation_note {
        crate::debug_log!("{note}");
    }
    crate::debug_log!("==== pin-tool 启动 ====");
}

/// 写一条中央调试日志。锁内完成身份核对、轮转和写入，避免与子进程互相覆盖。
///
/// 锁句柄跨行缓存；轮转与身份核对每 `LOG_REFRESH_INTERVAL` 行才做一次。抢不到
/// 锁（别的进程正在轮转）时降级 stderr，绝不阻塞调用方（L9）。
pub(crate) fn write_line(line: &str) {
    let Some(logger) = LOGGER.get() else {
        eprintln!("{line}");
        return;
    };
    let Ok(mut logger) = logger.lock() else {
        eprintln!("{line}");
        return;
    };
    if !logger.acquire_lock() {
        // 锁不可用时仍保留 stderr 输出，不能因为诊断日志影响截图主流程。
        eprintln!("{line}");
        return;
    }
    // 首次使用、上次刷新已达间隔、或日志文件从没打开成功时复核一次。
    let refresh = logger.file.is_none() || logger.writes_since_refresh == 0;
    let note = if refresh {
        match logger.refresh_locked() {
            Ok(note) => note,
            Err(_) => {
                logger.release_lock();
                eprintln!("{line}");
                return;
            }
        }
    } else {
        None
    };
    let Some(file) = logger.file.as_mut() else {
        logger.release_lock();
        eprintln!("{line}");
        return;
    };
    use std::io::Write as _;
    if let Some(note) = note {
        // 运行期轮转的说明必须落到新文件；init 的说明由随后的 debug_log 写入。
        let _ = writeln!(
            file,
            "[{} pid={} {:?}] {note}",
            timestamp(),
            std::process::id(),
            std::thread::current().name().unwrap_or("unnamed")
        );
    }
    let _ = writeln!(file, "{line}");
    logger.writes_since_refresh = (logger.writes_since_refresh + 1) % LOG_REFRESH_INTERVAL;
    logger.release_lock();
}

/// 本地时间（含毫秒），用于把跨线程日志排成一条时间线。
pub fn timestamp() -> String {
    #[cfg(unix)]
    {
        let mut now: libc::timespec = unsafe { std::mem::zeroed() };
        if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut now) } == 0 {
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            let secs = now.tv_sec as libc::time_t;
            if !unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
                return format!(
                    "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
                    tm.tm_year + 1900,
                    tm.tm_mon + 1,
                    tm.tm_mday,
                    tm.tm_hour,
                    tm.tm_min,
                    tm.tm_sec,
                    now.tv_nsec / 1_000_000
                );
            }
        }
    }
    // Windows 没有 Unix 的局部时间换算接口（Rust 标准库不带时区数据），
    // 用 GetLocalTime 直接取本地时间；格式与 unix 分支保持逐字段一致，
    // 这样跨平台日志可以按同一列对照。
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe { GetLocalTime(&mut st) };
        if st.wYear != 0 {
            return format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
                st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
            );
        }
    }
    format!("{:?}", std::time::SystemTime::now())
}

/// 当前本地时间（年/月/日/时/分/秒）。
///
/// 时间线日志与截图文件名都必须用本地时间。Windows 没有 `localtime_r`，
/// 这里统一封装 `GetLocalTime`；两处各自实现过一次，结果其中一处退化成了 UTC。
/// 返回 `None` 表示拿不到本地时间（调用方自行退化为 UTC 或原始 `SystemTime`）。
pub(crate) fn local_now() -> Option<(i32, u32, u32, u32, u32, u32)> {
    #[cfg(unix)]
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        let secs = now.as_secs() as libc::time_t;
        if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
            return None;
        }
        Some((
            tm.tm_year + 1900,
            (tm.tm_mon + 1) as u32,
            tm.tm_mday as u32,
            tm.tm_hour as u32,
            tm.tm_min as u32,
            tm.tm_sec as u32,
        ))
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe { GetLocalTime(&mut st) };
        (st.wYear != 0).then_some((
            st.wYear as i32,
            st.wMonth as u32,
            st.wDay as u32,
            st.wHour as u32,
            st.wMinute as u32,
            st.wSecond as u32,
        ))
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

/// 带时间/PID/线程名的调试日志；未启用调试时完全无副作用。
#[macro_export]
macro_rules! debug_log {
    ($($arg:tt)*) => {{
        if $crate::config::debug_enabled() {
            let line = format!(
                "[{} pid={} {:?}] {}",
                $crate::logging::timestamp(),
                std::process::id(),
                std::thread::current().name().unwrap_or("unnamed"),
                format_args!($($arg)*)
            );
            $crate::logging::write_line(&line);
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// 每个测试用独立目录：日志轮转要在真实文件系统上验证，
    /// 不能几个测试共用一个 `debug.log` 互相干扰。
    fn scratch_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pin-tool-log-{}-{}-{}",
            std::process::id(),
            tag,
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rotation_threshold_is_strictly_above_the_limit() {
        // 恰好 8MB 不轮转：只有「超过」才换文件，避免上限边界反复轮转。
        assert!(!should_rotate(MAX_LOG_BYTES, MAX_LOG_BYTES));
        assert!(should_rotate(MAX_LOG_BYTES + 1, MAX_LOG_BYTES));
        assert!(!should_rotate(1024, MAX_LOG_BYTES));
    }

    #[test]
    fn backup_path_appends_a_single_suffix() {
        assert_eq!(
            rotated_path(Path::new("debug.log")),
            PathBuf::from("debug.log.1")
        );
        assert_eq!(
            rotated_path(Path::new(r"C:\logs\debug.log")),
            PathBuf::from(r"C:\logs\debug.log.1")
        );
    }

    #[test]
    fn cached_lock_blocks_a_second_logger_and_is_reusable() {
        // L9：锁句柄跨行缓存后必须仍能反复加锁，且不同 Logger 之间保持互斥。
        let dir = scratch_dir("lock-cache");
        let path = dir.join("debug.log");
        let mut first = Logger::new(path.clone(), 1024, false);
        assert!(first.acquire_lock());

        let mut second = Logger::new(path.clone(), 1024, false);
        assert!(!second.acquire_lock(), "别人持锁时不能并发进入");

        first.release_lock();
        assert!(second.acquire_lock(), "锁释放后必须能再次拿到");
        second.release_lock();
        assert!(first.acquire_lock(), "缓存的锁句柄要能重复使用");
        first.release_lock();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn small_log_is_not_rotated() {
        let dir = scratch_dir("small");
        let path = dir.join("debug.log");
        std::fs::write(&path, b"hello").unwrap();

        assert!(rotate_if_needed(&path, 8).is_none());
        assert!(path.exists(), "未超限时原文件必须原地保留");
        assert!(!rotated_path(&path).exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_log_is_moved_to_backup_and_can_be_reopened() {
        let dir = scratch_dir("rotate");
        let path = dir.join("debug.log");
        std::fs::write(&path, b"old contents").unwrap();

        let note = rotate_if_needed(&path, 4).expect("超过上限必须轮转");
        assert!(note.contains("已轮转"), "{note}");
        assert!(!path.exists(), "旧文件必须让位，新日志写到原名");
        assert_eq!(
            std::fs::read(rotated_path(&path)).unwrap(),
            b"old contents".to_vec()
        );

        // 轮转失败/成功都不能影响本次启动继续写日志。
        let mut file = open_log(&path).unwrap();
        use std::io::Write as _;
        file.write_all(b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new".to_vec());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resident_logger_reopens_the_new_path_after_another_process_rotates() {
        use std::io::Write as _;

        let dir = scratch_dir("reopen");
        let path = dir.join("debug.log");
        std::fs::write(&path, b"old contents").unwrap();
        let _lock = lock_log(&path).unwrap();
        let mut logger = Logger::new(path.clone(), 64, false);
        logger.refresh_locked().unwrap();
        let old_identity = logger.identity.clone();

        // 模拟子进程持锁轮转，并抢先往新路径写入一条日志。
        logger.max_bytes = 11;
        assert!(rotate_if_needed_locked(&path, 11)
            .unwrap()
            .contains("已轮转"));
        std::fs::write(&path, b"child").unwrap();
        logger.refresh_locked().unwrap();
        assert_ne!(logger.identity, old_identity, "常驻进程必须换到新 inode");
        logger
            .file
            .as_mut()
            .unwrap()
            .write_all(b" resident")
            .unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"child resident");
        assert_eq!(std::fs::read(rotated_path(&path)).unwrap(), b"old contents");
        drop(logger);
        drop(_lock);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_never_overwrites_a_backup_held_by_another_process() {
        let dir = scratch_dir("preserve-backup");
        let path = dir.join("debug.log");
        let first_backup = rotated_path(&path);
        std::fs::write(&first_backup, b"still held").unwrap();
        std::fs::write(&path, b"old contents").unwrap();

        assert!(rotate_if_needed(&path, 4).unwrap().contains("已轮转"));
        assert_eq!(
            std::fs::read(&first_backup).unwrap(),
            b"still held",
            "旧进程可能仍写 .1，不能删除或覆盖"
        );
        let archived = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|entry| {
                entry != &first_backup
                    && entry != &path
                    && entry != &lock_path(&path)
                    && entry
                        .file_name()
                        .and_then(|name| name.to_str())
                        .map(|name| name.starts_with("debug.log."))
                        .unwrap_or(false)
            })
            .expect("应生成唯一归档名");
        assert_eq!(std::fs::read(archived).unwrap(), b"old contents");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `.1` 被旧进程占用时每次轮转都会新建唯一归档；长跑 `--debug` 必须把它
    /// 限制在 [`MAX_LOG_ARCHIVES`] 份以内，同时保住 `.1` 和最新一份。
    #[test]
    fn unique_archives_are_pruned_to_the_limit() {
        let dir = scratch_dir("prune-archives");
        let path = dir.join("debug.log");
        let first_backup = rotated_path(&path);
        std::fs::write(&first_backup, b"still held by an old process").unwrap();

        // `.1` 一直存在，五次超限轮转都只能落到 `debug.log.archive-*`。
        let mut last = Vec::new();
        for round in 0..5u8 {
            last = vec![b'a' + round; 64];
            std::fs::write(&path, &last).unwrap();
            assert!(rotate_if_needed(&path, 8).unwrap().contains("已轮转"));
            // 归档顺序由文件名里的毫秒时间戳决定，隔开时间以免同一毫秒内
            // 无法区分新旧（清理逻辑本身也会用 pid/attempt 兜底排序）。
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let archives: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|entry| {
                entry
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("debug.log.archive-"))
            })
            .collect();
        assert!(
            archives.len() <= MAX_LOG_ARCHIVES,
            "归档必须被清理到上限内，实际 {} 份: {archives:?}",
            archives.len()
        );
        assert!(!archives.is_empty(), "最新一轮归档不能被一起清掉");
        assert_eq!(
            std::fs::read(&first_backup).unwrap(),
            b"still held by an old process",
            "`.1` 可能仍被旧进程写入，绝不能删除或覆盖"
        );
        assert!(
            archives
                .iter()
                .any(|archive| std::fs::read(archive).unwrap() == last),
            "最新一轮的归档必须保留: {archives:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
