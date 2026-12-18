//! 历史底图目录：路径校验、目录规范化与可直接回收的文件枚举。
//!
//! 这里只做文件系统层，不关心索引内容和裁剪策略；`history::mod` 负责
//! 「先提交索引、再删底图」的顺序与预算计算。拆出的原因：0.4.3 的安全加固
//! 让这一层独立成 160 余行，和记录/回放逻辑没有共享状态。

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

pub(super) const IMAGE_DIR: &str = "images";

/// 只接受程序写入的规范化直接子路径 `images/<文件名>`。
///
/// 不能只用 `strip_prefix("images")`：那会放过 `images/../x` 和重复分隔符；
/// 也不能只看文件名，否则 `../images/x` 会借用合法同名文件绕过检查。
pub(super) fn normalized_image_name(relative: &str) -> Option<&str> {
    use std::path::Component;

    let path = Path::new(relative);
    let mut components = path.components();
    if !matches!(components.next(), Some(Component::Normal(dir)) if dir.to_str() == Some(IMAGE_DIR))
    {
        return None;
    }
    let name = match components.next() {
        Some(Component::Normal(name)) => name.to_str()?,
        _ => return None,
    };
    if components.next().is_some() || relative != format!("{IMAGE_DIR}/{name}") {
        return None;
    }
    Some(name)
}

/// 已验证的历史图片目录。
///
/// `path` 用于实际读写，`canonical` 用于越界校验。目录规范化（canonicalize）
/// 是相对昂贵的系统调用：启动时要逐条构建回放条目，上千条记录各自规范化一次
/// 会明显拖慢覆盖层打开，所以结果由调用方拿住复用，`safe_image_path_in` 只
/// 规范化文件本身。
pub(super) struct ImagesDir {
    path: PathBuf,
    canonical: PathBuf,
}

impl ImagesDir {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

/// 返回可安全枚举的 `root/images`；目录缺失是正常情况，符号链接/重解析点则拒绝。
pub(super) fn safe_images_dir(root: &Path) -> Result<Option<ImagesDir>> {
    let path = root.join(IMAGE_DIR);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("无法检查历史图片目录 {}", path.display()))
        }
    };
    let kind = meta.file_type();
    if !kind.is_dir() || kind.is_symlink() {
        anyhow::bail!("历史图片目录不是普通目录：{}", path.display());
    }
    let canonical_root = std::fs::canonicalize(root)
        .with_context(|| format!("无法规范化历史目录 {}", root.display()))?;
    let canonical_images = std::fs::canonicalize(&path)
        .with_context(|| format!("无法规范化历史图片目录 {}", path.display()))?;
    // Windows 的 junction 等重解析点未必都表现为 symlink；规范化后的直接父子
    // 关系可保证实际目录没有跳到历史根目录之外。
    if canonical_images != canonical_root.join(IMAGE_DIR) {
        anyhow::bail!("历史图片目录链接到其他位置：{}", path.display());
    }
    Ok(Some(ImagesDir {
        path,
        canonical: canonical_images,
    }))
}

/// 创建（或复用）历史图片目录，并在返回前再次确认它不是符号链接。
/// 新底图必须通过这个已验证的目录路径写入，不能直接 `root.join("images")`。
pub(super) fn ensure_images_dir(root: &Path) -> Result<ImagesDir> {
    if let Some(dir) = safe_images_dir(root)? {
        return Ok(dir);
    }
    let path = root.join(IMAGE_DIR);
    std::fs::create_dir_all(&path)
        .with_context(|| format!("无法创建历史图片目录 {}", path.display()))?;
    safe_images_dir(root)?.ok_or_else(|| anyhow::anyhow!("无法创建历史图片目录 {}", path.display()))
}

/// 校验单个索引路径，并确认它是 `images` 下的普通文件而非符号链接。
///
/// `images_dir` 必须是 [`safe_images_dir`] 的返回值：目录部分已经规范化并验证过，
/// 这里不再重复规范化目录，只在必要时规范化候选文件本身。
pub(super) fn safe_image_path_in(
    images_dir: &ImagesDir,
    relative: &str,
) -> Result<Option<PathBuf>> {
    let Some(name) = normalized_image_name(relative) else {
        return Ok(None);
    };
    let path = images_dir.path.join(name);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("无法检查历史底图 {}", path.display()))
        }
    };
    let kind = meta.file_type();
    if !kind.is_file() || kind.is_symlink() {
        return Ok(None);
    }
    let canonical_path = std::fs::canonicalize(&path)
        .with_context(|| format!("无法规范化历史底图 {}", path.display()))?;
    if !canonical_path.starts_with(&images_dir.canonical) {
        return Ok(None);
    }
    Ok(Some(path))
}

pub(super) fn safe_image_path(root: &Path, relative: &str) -> Result<Option<PathBuf>> {
    let Some(images_dir) = safe_images_dir(root)? else {
        return Ok(None);
    };
    safe_image_path_in(&images_dir, relative)
}

pub(super) struct ImageFile {
    pub(super) path: PathBuf,
    pub(super) relative: String,
    pub(super) bytes: u64,
}

/// 枚举可直接回收的普通底图；目录读取或属性查询失败必须在提交索引前暴露。
pub(super) fn collect_image_files(images_dir: Option<&Path>) -> Result<Vec<ImageFile>> {
    let Some(images_dir) = images_dir else {
        return Ok(Vec::new());
    };
    let entries = std::fs::read_dir(images_dir)
        .with_context(|| format!("无法读取历史图片目录 {}", images_dir.display()))?;
    let mut files = Vec::new();
    for entry in entries {
        let entry =
            entry.with_context(|| format!("无法枚举历史图片目录 {}", images_dir.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .with_context(|| format!("无法检查历史底图 {}", path.display()))?;
        if !kind.is_file() || kind.is_symlink() {
            continue;
        }
        let bytes = entry
            .metadata()
            .with_context(|| format!("无法读取历史底图大小 {}", path.display()))?
            .len();
        let name = entry.file_name();
        let relative = format!("{IMAGE_DIR}/{}", name.to_string_lossy());
        files.push(ImageFile {
            path,
            relative,
            bytes,
        });
    }
    Ok(files)
}
