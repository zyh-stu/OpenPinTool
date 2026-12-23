//! 文件写入手册：原子替换、PNG 保存、临时贴图。
//!
//! 崩溃安全的前提是「先写同目录临时文件，再 rename 覆盖」：rename 在同一文件系统内
//! 是原子的，最坏情况只留下一个 `.tmp`，不会让读者看到半个 JSON/半张 PNG。
//! 历史索引、运行时状态、配置都必须走这里，而不是直接 `fs::write`。
//!
//! 掉电一致性：临时文件 `sync_all` 后再替换；Unix 在 rename 后 fsync 父目录，目录项
//! 也真正落盘。Windows 上目录项持久性依赖 NTFS 事务日志（已知边界：带
//! `MOVEFILE_WRITE_THROUGH` 的替换与并发读者不兼容，见 `replace_file`）。

use anyhow::{Context, Result};
use image::RgbaImage;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// 同目录的临时文件名：`index.json` → `index.json.<pid>.<seq>.tmp`。
///
/// 为什么不能再固定成 `<目标>.tmp`：config、portal token、`state.json`、历史索引
/// 会被多个进程同时写（daemon 与 CLI、首选项窗口与截图）。固定名 + `File::create`
/// 会截断对方正在写的那个 inode，先 rename 的一方就把「两份内容混在一起」或
/// 「半份 JSON」发布成正式文件（复核 CFG-3）。
///
/// pid 区分进程，进程内原子计数区分并发线程/重入；两者都只加在文件名上，
/// 目标仍是同一目录，rename 依然是一次同文件系统的原子替换。
/// 保留 `.tmp` 后缀不变：`history` 的遗留临时文件清理和其它工具都按它识别。
fn tmp_path(path: &Path) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{}.tmp", std::process::id(), seq));
    path.with_file_name(name)
}

/// `try_lock_exclusive` 的失败是不是「别人正拿着锁」。
///
/// Windows 的 `LockFileEx` 冲突是 `ERROR_LOCK_VIOLATION`（33），Rust 把它归到
/// 「未分类」而不是 `WouldBlock`；Unix 的 `PermissionDenied` 是真权限问题，不能
/// 当成忙（等满上限只会让用户以为在排队）。所有跨进程锁共用这一份白名单，
/// 见 `docs/pitfalls.md` §7.1。
pub(crate) fn lock_is_busy(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::WouldBlock {
        return true;
    }
    // 33 = Windows ERROR_LOCK_VIOLATION，11/35 = Linux/macOS 的 EAGAIN。
    matches!(err.raw_os_error(), Some(33) | Some(11) | Some(35))
}

/// 原子替换文件内容（写入 + fsync + rename）。
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic_with_mode(path, bytes, None)
}

/// 原子写入含明文凭据的私有文件。
///
/// Unix 必须在创建临时文件时就限定 0600，不能写完再 chmod：那之间会短暂暴露
/// API Key / portal token，而且 rename 后继承的也是临时文件权限。
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic_with_mode(path, bytes, Some(0o600))
}

/// 以 `create_new` 打开本进程专属的临时文件；遇到同名残留时删除后重试一次。
///
/// 为什么必须保留 `create_new`：`.tmp` 路径可能被预先埋成符号链接，`create`
/// 会跟随链接写到别处（TOCTOU）。代价是 pid 复用（重启后 pid 相同）加上上次
/// 崩溃残留的同名 `.tmp` 会让首次打开报 `AlreadyExists`；文件名里带本进程
/// pid + 进程内计数，撞名的只可能是本进程自己的旧残留，删除后重试是安全的。
/// 第二次仍失败说明是真并发/权限问题，原样返回错误让调用方提示用户。
fn create_new_tmp(tmp: &Path, unix_mode: Option<u32>) -> std::io::Result<std::fs::File> {
    let open = || -> std::io::Result<std::fs::File> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        if let Some(mode) = unix_mode {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = unix_mode;
        options.open(tmp)
    };
    match open() {
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(tmp);
            open()
        }
        other => other,
    }
}

fn write_atomic_with_mode(path: &Path, bytes: &[u8], unix_mode: Option<u32>) -> Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = tmp_path(path);
    let written = (|| -> Result<()> {
        let mut file = create_new_tmp(&tmp, unix_mode)
            .with_context(|| format!("无法创建临时文件 {}", tmp.display()))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = written {
        // 写/刷盘失败时目标文件还没有被替换；临时文件没有引用者，必须回收，
        // 否则缓存与配置目录会留下永远无人清理的 `.tmp`。
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    // 目标替换统一走 `replace_file`：Unix rename 后 fsync 父目录，掉电后「索引与
    // 底图同时可见/同时不可见」的承诺在 Unix 成立；Windows 的边界见 `replace_file`。
    //
    // 绝不能先 `remove_file` 再改名：删除与改名之间的窗口会让并发读者
    // （daemon 每秒轮询配置、首选项窗口）看到文件缺失，若在窗口内崩溃，
    // 目标文件还会永久丢失。唯一已知的失败情形是目标正被其它进程打开
    // 且没有 FILE_SHARE_DELETE（例如在编辑器里开着 config.json）：
    // 此时返回错误让调用方提示用户，而不是回退成“先删后改名”。
    //
    // 失败时只删本次自己的临时文件：名字里带 pid + 计数，不会误删另一个
    // 并发写者仍在写的临时文件。
    replace_file(&tmp, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        anyhow::Error::new(err).context(format!("无法替换 {}", path.display()))
    })?;
    sync_parent_dir(path);
    Ok(())
}

/// 用一条 rename 替换目标；Unix 之后由 [`sync_parent_dir`] 刷目录项。
///
/// Windows 上不用 `MOVEFILE_WRITE_THROUGH`：带该标志替换一个正被读者打开的
/// 文件会返回「拒绝访问」，甚至先删目标再失败，破坏「并发读者永远看到完整文件」
/// 的承诺（实测 `write_atomic_never_exposes_a_missing_or_partial_file` 会失败）。
/// 目录项持久性因此降级为 NTFS 自身的事务日志保证——这正是本模块承诺的边界：
/// 进程崩溃安全 + 文件内容已 fsync；掉电后的目录项持久性在 Windows 上依赖文件系统。
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::rename(from, to)
}

/// Unix：rename 只保证目录项在内存里更新，掉电前还要 fsync 父目录。
///
/// 失败只记录不报错：文件内容已经原子替换成功，把「目录项没刷盘」当成写入失败
/// 会让调用方回滚一个实际已生效的操作。
fn sync_parent_dir(path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        match std::fs::File::open(parent) {
            Ok(dir) => {
                let _ = dir.sync_all();
            }
            Err(err) => {
                crate::debug_log!("fsutil: 无法打开目录 {} 做 fsync: {err}", parent.display())
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// 直接写出 PNG（用户可见的保存路径用它，失败时错误由调用方展示）。
pub fn save_png(img: &RgbaImage, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    img.save_with_format(path, image::ImageFormat::Png)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

/// 写入剪贴板的路径文本：始终是绝对路径，并去掉 Windows `\\?\` 前缀。
///
/// 默认 Quick Save 目录本来就是绝对路径；但配置可被手改、CLI `--save` 也可能
/// 给相对路径。相对路径必须按当前工作目录补全，否则粘贴到别的程序里打不开。
pub fn absolute_path_text(path: &Path) -> Result<String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("无法确定当前工作目录")?
            .join(path)
    };
    let normalized = crate::pin::spec::normalize_path(&absolute);
    Ok(normalized.to_string_lossy().into_owned())
}

/// 截图 `Ctrl+B` 写入剪贴板的 `@` 开头的路径文本（仍是纯文本，不带引号/换行）。
///
/// 有些接收端（如 opencode）会把“看起来是已存在本地图片文件的裸绝对路径”自动转成
/// 图片附件；加 `@` 前缀后它按普通文本插入，同时路径本体保持可读的绝对路径。
/// 贴图右键「复制图片路径」仍是裸路径，不走这个函数。
pub fn at_path_text(path: &Path) -> Result<String> {
    absolute_path_text(path).map(|text| format!("@{text}"))
}

/// 原子写 PNG：历史底图这类「被索引引用」的文件必须先落盘再更新索引，
/// 否则崩溃后索引会指向一张写了一半的图片。
///
/// 只用于历史底图（用户不可见），因此使用 `Fast + Sub` 编码：4K 全屏实测
/// 174 ms → 20 ms 量级，代价是文件约大 2–3 倍。用户可见的“保存/另存为”
/// 仍走 [`save_png`] 的默认压缩，不牺牲体积。
pub fn save_png_atomic(img: &RgbaImage, path: &Path) -> Result<()> {
    use image::ImageEncoder as _;
    use std::io::Write as _;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = tmp_path(path);
    let written = (|| -> Result<()> {
        // 与 `write_atomic` 共用 `create_new`：预埋同名符号链接不能把内容写到别处。
        let file = create_new_tmp(&tmp, None)
            .with_context(|| format!("无法创建图片 {}", tmp.display()))?;
        let mut writer = std::io::BufWriter::new(file);
        image::codecs::png::PngEncoder::new_with_quality(
            &mut writer,
            image::codecs::png::CompressionType::Fast,
            image::codecs::png::FilterType::Sub,
        )
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgba8,
        )
        .with_context(|| format!("无法保存图片 {}", tmp.display()))?;
        writer
            .flush()
            .with_context(|| format!("无法写出图片 {}", tmp.display()))?;
        // 索引会引用这张图，必须确认内容真的落盘后再改成正式名字：
        // 少了这一步，掉电后可能留下「索引指向一张半图」的状态。
        writer
            .get_ref()
            .sync_all()
            .with_context(|| format!("无法刷盘 {}", tmp.display()))?;
        Ok(())
    })();
    if let Err(err) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = replace_file(&tmp, path) {
        // 同 write_atomic：只回收本次唯一命名的临时文件，别碰并发写者的。
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow::Error::new(err).context(format!("无法完成图片写入 {}", path.display())));
    }
    sync_parent_dir(path);
    Ok(())
}

/// 把贴图图片写到缓存目录，返回路径（调用方负责在销毁时删除）。
///
/// 原图直传格式：`PINTRAW1` + width/height(u32 LE) + RGBA 字节。
///
/// 截图确认到贴图之间不需要 PNG：4K 图编码/解码各要几十到上百毫秒，
/// 而写 33MB raw 到 SSD + 直接上传纹理明显更快。历史记录仍然存 PNG。
const RAW_MAGIC: &[u8; 8] = b"PINTRAW1";
/// 防止损坏头部在分配像素缓冲前触发 OOM。32K 单边覆盖超大拼接屏，
/// 512MiB 像素上限则与长图预算保持同一量级。
const MAX_RAW_DIMENSION: u32 = 32_768;
const MAX_RAW_PIXEL_BYTES: u64 = 512 * 1024 * 1024;

/// 保存一张临时原图，供贴图进程直接读取。
pub fn save_temp_raw(img: &RgbaImage) -> Result<PathBuf> {
    /// 同一毫秒内的并发调用（pid 相同）也要拿到不同文件名。
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let dir = crate::config::cache_dir();
    std::fs::create_dir_all(&dir).ok();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("pin-{stamp}-{}-{seq}.pinraw", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    // `create_new` 而不是 `create`：缓存目录里的同名文件/符号链接不能把
    // 截图内容写到别处，也不能被静默截断。
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // 截图可能含敏感内容：从创建起就只允许当前用户读写。
        // 不能依赖 umask（实测 umask 002 会得到 0664，同组用户可读）。
        options.mode(0o600);
    }
    let mut file = options
        .open(&path)
        .with_context(|| format!("无法创建临时贴图 {}", path.display()))?;
    // 头与像素分两次写出：省掉旧实现为 4K 图多分配/拷贝的一份 33MB 缓冲。
    if let Err(err) = write_raw(&mut file, img) {
        drop(file);
        // 半截文件没有任何引用者，立刻回收，不等 3 天 TTL。
        let _ = std::fs::remove_file(&path);
        return Err(err).with_context(|| format!("无法写入临时贴图 {}", path.display()));
    }
    Ok(path)
}

/// 流式写 raw 临时图（格式：`PINTRAW1` + width/height(u32 LE) + RGBA 字节）。
fn write_raw(mut w: impl std::io::Write, img: &RgbaImage) -> std::io::Result<()> {
    w.write_all(RAW_MAGIC)?;
    w.write_all(&img.width().to_le_bytes())?;
    w.write_all(&img.height().to_le_bytes())?;
    w.write_all(img.as_raw())
}

/// 流式读 raw 临时图：先校验头部、尺寸和文件实际长度，再一次性分配像素缓冲。
fn read_raw(mut r: impl std::io::Read, file_len: u64) -> Result<RgbaImage> {
    let mut header = [0u8; 16];
    r.read_exact(&mut header)
        .map_err(|_| anyhow::anyhow!("临时贴图格式无效"))?;
    if &header[..8] != RAW_MAGIC {
        anyhow::bail!("临时贴图格式无效");
    }
    let width = u32::from_le_bytes(header[8..12].try_into().unwrap());
    let height = u32::from_le_bytes(header[12..16].try_into().unwrap());
    if width == 0 || height == 0 {
        anyhow::bail!("临时贴图尺寸无效：{width}x{height}，宽高必须非零");
    }
    if width > MAX_RAW_DIMENSION || height > MAX_RAW_DIMENSION {
        anyhow::bail!("临时贴图尺寸超出上限：{width}x{height}，单边不能超过 {MAX_RAW_DIMENSION}");
    }
    let expected = (width as u64)
        .checked_mul(height as u64)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow::anyhow!("临时贴图尺寸溢出：{width}x{height}"))?;
    if expected > MAX_RAW_PIXEL_BYTES {
        anyhow::bail!(
            "临时贴图像素数据超出上限：{expected} 字节，最多允许 {MAX_RAW_PIXEL_BYTES} 字节"
        );
    }
    let expected_usize = usize::try_from(expected)
        .map_err(|_| anyhow::anyhow!("临时贴图尺寸超出当前平台容量：{width}x{height}"))?;
    let total_len = expected_usize
        .checked_add(RAW_MAGIC.len() + 8)
        .ok_or_else(|| anyhow::anyhow!("临时贴图长度溢出：{width}x{height}"))?;
    // 必须在分配前核对真实长度；否则仅 16 字节的伪造头部也能申请数百 MiB/数 GiB。
    if file_len != total_len as u64 {
        anyhow::bail!(
            "临时贴图长度不匹配：文件为 {file_len} 字节，应为 {total_len} 字节（{width}x{height}）"
        );
    }

    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(expected_usize)
        .map_err(|_| anyhow::anyhow!("临时贴图内存不足，无法读取 {width}x{height} 图像"))?;
    pixels.resize(expected_usize, 0);
    r.read_exact(&mut pixels)
        .map_err(|_| anyhow::anyhow!("临时贴图长度不匹配（期望 {expected} 字节的像素数据）"))?;
    // 文件长度已在分配前严格核对；这里再防御读取过程中被追加的非普通文件。
    let mut extra = [0u8; 1];
    match r.read(&mut extra) {
        Ok(0) => {}
        Ok(_) => anyhow::bail!("临时贴图长度不匹配（存在多余数据）"),
        Err(err) => return Err(err).context("无法读取临时贴图"),
    }
    RgbaImage::from_raw(width, height, pixels).ok_or_else(|| anyhow::anyhow!("无法构造临时贴图"))
}

/// 读取 [`save_temp_raw`] 写出的临时原图；其它扩展名交给 `image` 正常解码。
pub fn load_pin_image(path: &Path) -> Result<RgbaImage> {
    let is_raw = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.eq_ignore_ascii_case("pinraw"))
        .unwrap_or(false);
    if !is_raw {
        return image::open(path)
            .with_context(|| format!("failed to open {}", path.display()))
            // DynamicImage 已拥有像素缓冲；RGBA 输入直接移动，避免再克隆一整张图。
            .map(|image| image.into_rgba8());
    }

    let file = std::fs::File::open(path)
        .with_context(|| format!("无法读取临时贴图 {}", path.display()))?;
    let file_len = file
        .metadata()
        .with_context(|| format!("无法读取临时贴图大小 {}", path.display()))?
        .len();
    read_raw(file, file_len).with_context(|| format!("临时贴图无效：{}", path.display()))
}

/// 回收缓存目录里的孤儿临时贴图。///
/// 正常销毁时贴图会删掉自己的 `pin-*.png`；但进程被 kill、`__pin` 启动失败、
/// 或截图进程中途退出都会留下文件。这里只清理「未被注册表/关闭栈引用」且
/// 超过保留期的文件，绝不碰正在显示的贴图。
pub fn cleanup_temp_images(dir: &Path, keep: &HashSet<PathBuf>, ttl: Duration) {
    use crate::pin::spec::normalize_path;

    // 注册表/关闭栈里的路径经过 canonicalize，而 read_dir 返回的是目录参数的
    // 原始形态；XDG_CACHE_HOME 或 HOME 含符号链接时两者永远不相等，超过 TTL 后
    // 会把仍被贴图引用的临时图当孤儿删掉。目录、条目与 keep 都按解析后的路径比较。
    let Ok(dir) = std::fs::canonicalize(dir) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    // keep 自身也要 canonicalize：Windows 的 8.3 短路径（如 RUNNER~1）与
    // canonicalize 展开后的长路径、以及目录符号链接，只有解析后才是同一个文件。
    // 否则被引用的临时图会被误判成孤儿删掉。
    let mut keep_resolved = HashSet::with_capacity(keep.len() * 2);
    for path in keep {
        let normalized = normalize_path(path);
        if let Ok(canonical) = std::fs::canonicalize(&normalized) {
            keep_resolved.insert(normalize_path(&canonical));
        }
        keep_resolved.insert(normalized);
    }
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let entry_path = entry.path();
        let is_temp_pin = entry_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| {
                name.starts_with("pin-") && (name.ends_with(".png") || name.ends_with(".pinraw"))
            })
            .unwrap_or(false);
        let comparable = std::fs::canonicalize(&entry_path).unwrap_or_else(|_| entry_path.clone());
        // Windows 上目录 canonicalize 后是 `\\?\C:\...`，`read_dir` 条目继承该
        // 前缀；而 `keep` 里的路径已经 normalize_path 成普通 `C:\...`。两侧都
        // 归一化后再比较，否则仍被关闭栈/注册表引用的临时图会被当孤儿删掉。
        let path = normalize_path(&entry_path);
        let comparable = normalize_path(&comparable);
        if !is_temp_pin || keep_resolved.contains(&path) || keep_resolved.contains(&comparable) {
            continue;
        }
        let expired = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .map(|age| age >= ttl)
            .unwrap_or(false);
        if expired {
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn private_atomic_write_creates_owner_only_files() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        write_private_atomic(&path, b"secret").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // 覆盖已有宽权限文件后，rename 也必须把权限收紧到 0600。
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private_atomic(&path, b"new-secret").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// 目录里残留的 `*.tmp` 文件。临时名带 pid + 计数后，不能再断言固定文件名。
    fn leftover_tmp_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".tmp"))
            })
            .collect()
    }

    /// 覆盖写必须直接 rename：Windows 的 `MoveFileExW(REPLACE_EXISTING)` 支持覆盖，
    /// 不需要（也不能）先删目标文件。
    #[test]
    fn write_atomic_replaces_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        write_atomic(&path, b"first").unwrap();
        write_atomic(&path, b"second").unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert!(
            leftover_tmp_files(dir.path()).is_empty(),
            "成功后不能留下临时文件"
        );
    }

    /// 临时文件名必须每次唯一，且与目标同目录、仍以 `.tmp` 结尾
    /// （历史目录的遗留临时文件清理依赖这个后缀）。
    #[test]
    fn tmp_paths_are_unique_and_stay_next_to_the_target() {
        let target = Path::new("history/index.json");
        let first = tmp_path(target);
        let second = tmp_path(target);

        assert_ne!(first, second, "并发写者不能共享同一个临时文件名");
        assert_eq!(first.parent(), target.parent(), "临时文件必须与目标同目录");
        let name = first.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("index.json."), "{name}");
        assert!(name.ends_with(".tmp"), "{name}");
        assert!(second
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".tmp"));
    }

    /// `create_new` 撞到本进程自己的残留 `.tmp`（pid 复用 + 上次崩溃）时必须
    /// 删除后重试，否则原子写会永久失败。
    #[test]
    fn create_new_tmp_recovers_from_its_own_leftover() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let tmp = tmp_path(&path);
        std::fs::write(&tmp, b"leftover from a crashed write").unwrap();

        let file = create_new_tmp(&tmp, None).expect("同名残留应被删除后重试成功");
        drop(file);
        assert_eq!(std::fs::read(&tmp).unwrap(), b"", "重试必须是新建的空文件");
    }

    /// 写目标前已存在一个 `.tmp` 残留时，`write_atomic` 仍必须成功并写出新内容。
    #[test]
    fn write_atomic_succeeds_with_a_stale_tmp_next_to_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let stale = tmp_path(&path);
        std::fs::write(&stale, b"stale").unwrap();

        write_atomic(&path, b"fresh").unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"fresh");
        // 本次写入自己的临时文件必须已清理；手动预置的那份不属于本次写入。
        assert_eq!(leftover_tmp_files(dir.path()), vec![stale]);
    }

    /// 两个写者交替写同一目标：最终文件必须是某一份完整内容，而不是两份
    /// 内容交错/被截断的混合体，且不能留下临时文件。
    ///
    /// 固定 `<目标>.tmp` 时两个 `File::create` 会截断对方正在写的 inode，
    /// rename 之后正式文件可能是半个 JSON（复核 CFG-3）。
    #[test]
    fn concurrent_writers_publish_one_whole_payload() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        // 两份长度不同、内容可区分的负载：被截断或交错时会留下中间长度。
        let a = vec![b'a'; 48 * 1024];
        let b = vec![b'b'; 96 * 1024];

        let start = Arc::new(Barrier::new(3));
        let mut handles = Vec::new();
        for payload in [a.clone(), b.clone()] {
            let path = path.clone();
            let start = start.clone();
            handles.push(std::thread::spawn(move || {
                start.wait();
                for _ in 0..40 {
                    write_atomic(&path, &payload).expect("并发写不能因为临时文件重名失败");
                }
            }));
        }
        start.wait();
        for handle in handles {
            handle.join().unwrap();
        }

        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes == a || bytes == b,
            "最终文件必须是完整的一份，实际 {} 字节",
            bytes.len()
        );
        assert!(
            leftover_tmp_files(dir.path()).is_empty(),
            "写完后不能留下临时文件：{:?}",
            leftover_tmp_files(dir.path())
        );
    }

    /// 并发读者只能读到「旧的完整内容」或「新的完整内容」，永远不能读到
    /// 「文件缺失」或半个文件——这正是删掉 Windows 分支 `remove_file` 的理由。
    #[test]
    fn write_atomic_never_exposes_a_missing_or_partial_file() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let old = vec![b'a'; 32 * 1024];
        let new = vec![b'b'; 32 * 1024];
        write_atomic(&path, &old).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let reader_stop = stop.clone();
        let reader_path = path.clone();
        let old_expected = old.clone();
        let new_expected = new.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut reads = 0usize;
            while !reader_stop.load(Ordering::SeqCst) {
                match std::fs::read(&reader_path) {
                    Ok(bytes) => {
                        assert!(
                            bytes == old_expected || bytes == new_expected,
                            "读到了不完整的内容：{} 字节",
                            bytes.len()
                        );
                        reads += 1;
                        if reads == 1 {
                            let _ = started_tx.send(());
                        }
                    }
                    // 删除与改名之间的窗口会让这里报 NotFound。
                    Err(err) => panic!("并发读者看到了文件缺失：{err}"),
                }
            }
            reads
        });

        // 等读者至少成功读一次，避免“线程还没被调度就结束了”的假通过。
        let _ = started_rx.recv();
        for _ in 0..24 {
            write_atomic(&path, &new).unwrap();
            write_atomic(&path, &old).unwrap();
        }
        stop.store(true, Ordering::SeqCst);
        let reads = reader.join().unwrap();
        assert!(reads > 0);
    }

    #[test]
    fn raw_temp_images_round_trip() {
        let img = RgbaImage::from_raw(2, 1, vec![1, 2, 3, 255, 4, 5, 6, 128]).unwrap();
        let mut bytes = Vec::new();
        write_raw(&mut bytes, &img).unwrap();
        let decoded = read_raw(bytes.as_slice(), bytes.len() as u64).unwrap();
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.as_raw(), img.as_raw());
    }

    /// 历史底图改用 Fast+Sub 编码后仍必须能无损解码，且不留下临时文件。
    #[test]
    fn atomic_png_round_trips_with_fast_encoder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("images").join("base.png");
        let pixels: Vec<u8> = (0..(4 * 3 * 4)).map(|i| (i * 37 % 256) as u8).collect();
        let img = RgbaImage::from_raw(4, 3, pixels).unwrap();

        save_png_atomic(&img, &path).unwrap();

        let decoded = image::open(&path).unwrap().to_rgba8();
        assert_eq!(decoded.dimensions(), img.dimensions());
        assert_eq!(decoded.as_raw(), img.as_raw());

        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "不能留下 .tmp 临时文件");
    }

    /// `create_new` 撞上本进程残留时删除后重建，而不是跟随/截断旧文件。
    #[test]
    fn create_new_tmp_replaces_a_stale_file() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("x.tmp");
        std::fs::write(&tmp, b"stale").unwrap();

        let file = create_new_tmp(&tmp, None).unwrap();
        drop(file);

        assert_eq!(
            std::fs::read(&tmp).unwrap(),
            b"",
            "残留被删除后重建为空文件"
        );
    }

    #[test]
    fn raw_temp_image_with_wrong_length_is_rejected() {
        let img = RgbaImage::from_raw(2, 1, vec![1, 2, 3, 255, 4, 5, 6, 128]).unwrap();
        let mut bytes = Vec::new();
        write_raw(&mut bytes, &img).unwrap();

        // 截断：像素数据不足。
        let truncated = &bytes[..bytes.len() - 1];
        assert!(read_raw(truncated, truncated.len() as u64).is_err());

        // 多余字节：与旧实现的严格长度检查一致。
        let mut extended = bytes.clone();
        extended.push(0);
        assert!(read_raw(extended.as_slice(), extended.len() as u64).is_err());
    }

    #[test]
    fn raw_temp_image_rejects_zero_and_giant_dimensions_before_allocating() {
        let mut header = Vec::new();
        header.extend_from_slice(RAW_MAGIC);

        for (width, height, expected_word) in [
            (0u32, 1u32, "非零"),
            (1, 0, "非零"),
            (1_048_576, 1_048_576, "上限"),
        ] {
            header.clear();
            header.extend_from_slice(RAW_MAGIC);
            header.extend_from_slice(&width.to_le_bytes());
            header.extend_from_slice(&height.to_le_bytes());
            let err = read_raw(header.as_slice(), header.len() as u64)
                .expect_err("伪造头部必须被拒绝")
                .to_string();
            assert!(err.contains(expected_word), "错误应说明原因：{err}");
        }
    }

    #[test]
    fn raw_temp_image_checks_file_length_before_pixel_allocation() {
        // 尺寸本身合法，但文件只有头部。旧实现会先申请 256MiB 再发现 read_exact 失败。
        let mut bytes = Vec::new();
        bytes.extend_from_slice(RAW_MAGIC);
        bytes.extend_from_slice(&8192u32.to_le_bytes());
        bytes.extend_from_slice(&8192u32.to_le_bytes());

        let err = read_raw(bytes.as_slice(), bytes.len() as u64)
            .expect_err("长度不足必须失败")
            .to_string();
        assert!(err.contains("长度不匹配"), "应在分配前报告长度：{err}");
    }

    #[test]
    fn absolute_path_text_resolves_relative_paths_for_clipboard() {
        let relative = Path::new("some/relative/shot.png");
        let text = absolute_path_text(relative).unwrap();
        let resolved = Path::new(&text);
        assert!(resolved.is_absolute(), "{text} 必须是绝对路径");
        assert!(resolved.ends_with(relative), "{text} 应保留原路径尾部");
        assert!(
            !text.contains(r"\\?\"),
            "Windows verbatim 前缀不能泄进剪贴板"
        );

        let absolute = std::env::temp_dir().join("PinTool_absolute_test.png");
        let expected = crate::pin::spec::normalize_path(&absolute);
        assert_eq!(
            absolute_path_text(&absolute).unwrap(),
            expected.to_string_lossy()
        );
    }

    #[test]
    fn at_path_text_prefixes_the_same_absolute_path() {
        let relative = Path::new("some/relative/at-shot.png");
        let absolute = absolute_path_text(relative).unwrap();
        let text = at_path_text(relative).unwrap();
        assert_eq!(text, format!("@{absolute}"));
        assert_eq!(text.strip_prefix('@'), Some(absolute.as_str()));
        assert!(Path::new(text.strip_prefix('@').unwrap()).is_absolute());
    }

    #[test]
    fn load_pin_image_decodes_rgba_png() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rgba.png");
        let img = RgbaImage::from_pixel(2, 2, image::Rgba([12, 34, 56, 128]));
        img.save(&path).unwrap();

        let decoded = load_pin_image(&path).unwrap();
        assert_eq!(decoded, img);
    }

    #[test]
    fn cleanup_removes_only_unreferenced_temp_pins() {
        let dir = tempfile::tempdir().unwrap();
        let orphan = dir.path().join("pin-1-100.png");
        let referenced = dir.path().join("pin-2-100.png");
        let unrelated = dir.path().join("notes.txt");
        for path in [&orphan, &referenced, &unrelated] {
            std::fs::write(path, b"x").unwrap();
        }

        let keep: HashSet<PathBuf> = [referenced.clone()].into_iter().collect();
        cleanup_temp_images(dir.path(), &keep, Duration::ZERO);

        assert!(!orphan.exists(), "无人引用的临时图必须回收");
        assert!(referenced.exists(), "正在使用的贴图不能被删");
        assert!(unrelated.exists(), "只清理 pin-*.png");
    }

    /// keep 里是目录符号链接/短路径写法时，也必须解析到与扫描条目相同的真实路径，
    /// 否则仍被引用的临时图会被误删。
    #[cfg(unix)]
    #[test]
    fn cleanup_resolves_keep_paths_through_directory_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let referenced = real.join("pin-2-100.png");
        std::fs::write(&referenced, b"x").unwrap();

        let keep: HashSet<PathBuf> = [alias.join("pin-2-100.png")].into_iter().collect();
        cleanup_temp_images(&real, &keep, Duration::ZERO);

        assert!(
            referenced.exists(),
            "通过符号链接引用的临时图不能被当孤儿删掉"
        );
    }
}
