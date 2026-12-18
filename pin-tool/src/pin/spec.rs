//! 一张贴图的完整描述：图片、位置、缩放与生命周期。
//!
//! 这些字段原先在 `pin::run` 的 6 个参数、`spawn_pin_raw` 的 6 个参数、
//! `pin_state::Registration` 与 `pin_state::ClosedPin` 里各写了一遍；
//! 合成一个结构后，新增字段只改一处，磁盘格式用 `#[serde(flatten)]` 保持不变。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PinSpec {
    pub file: PathBuf,
    /// 窗口左上角（逻辑点，已包含外发光留白的偏移）。
    pub x: f32,
    pub y: f32,
    /// 每个图片像素对应的逻辑点，用于分数缩放下的 1:1 显示。
    pub ui_scale: f32,
    /// 贴图缩放：1.0 表示图片像素 1:1，滚轮缩放后关闭再恢复仍保持该比例。
    #[serde(default = "default_zoom")]
    pub zoom: f32,
    /// 图片里的透明像素是「选区减出来的洞」。
    ///
    /// 只有带洞/多块的截图才置 true：贴图默认在洞的位置画棋盘蒙板，右键可切成
    /// 透明 + 鼠标穿透（Windows 与 Linux X11/XWayland；原生 Wayland 不支持）。
    /// 用户自己钉的透明 PNG 保持 false，
    /// 免得给正常的透明图加一层莫名其妙的棋盘。
    #[serde(default)]
    pub hole_mask: bool,
    /// 临时图片：销毁贴图时可以删除；用户自己的文件绝不能删。
    pub ephemeral: bool,
}

fn default_zoom() -> f32 {
    1.0
}

impl PinSpec {
    /// 关闭栈与注册表会在不同进程/工作目录下重新打开同一个文件，
    /// 因此统一存绝对路径；`canonicalize` 失败时保留原值。
    ///
    /// 绝对化之后必须再过一遍 [`normalize_path`]：Windows 的 `canonicalize`
    /// 返回 `\\?\C:\...` 形式，而缓存目录里的 `read_dir`/`entry.path()` 不带
    /// 前缀。两套写法一旦写进关闭栈/注册表，`cleanup_temp_images` 的
    /// `keep.contains(&path)` 就永远不相等——3 天后仍在关闭栈里的临时图会被
    /// 当成孤儿删掉，粘贴恢复直接失效。所有落盘路径都走这里归一化。
    pub fn with_absolute_file(mut self) -> Self {
        self.file = match std::fs::canonicalize(&self.file) {
            Ok(absolute) => normalize_path(&absolute),
            Err(_) => normalize_path(&self.file),
        };
        self
    }
}

/// 统一路径的字符串口径：Windows 去掉 `\\?\`（verbatim）前缀。
///
/// `\\?\C:\dir\a.png` → `C:\dir\a.png`；
/// `\\?\UNC\server\share\a.png` → `\\server\share\a.png`。
/// 只处理这两个由 `canonicalize` 产出的前缀：`\\?\Volume{...}` 这类卷 GUID
/// 路径本身就是另一种命名，去掉前缀反而变成非法路径，因此原样保留。
///
/// 非 Windows 平台没有 verbatim 前缀，原样返回（`PathBuf` 克隆很便宜，
/// 保持单一实现，避免每个调用点各写一遍 cfg）。
pub fn normalize_path(path: &std::path::Path) -> PathBuf {
    #[cfg(windows)]
    {
        // 非 UTF-8 的 Windows 路径只会出现在未配对的代理项里；此时宁可不改，
        // 也不要用 lossy 转换造出另一个路径。
        let Some(text) = path.to_str() else {
            return path.to_path_buf();
        };
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            // 只有 `X:\...`（或 `X:`）才是盘符路径；其余 verbatim 形式不要动。
            let mut chars = rest.chars();
            let is_drive = matches!(
                (chars.next(), chars.next()),
                (Some(letter), Some(':')) if letter.is_ascii_alphabetic()
            );
            if is_drive {
                return PathBuf::from(rest);
            }
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 非 Windows 平台没有前缀可去，帮助函数必须完全是恒等变换。
    #[cfg(not(windows))]
    #[test]
    fn normalize_path_is_identity_off_windows() {
        let path = std::path::Path::new("/tmp/pin-1.pinraw");
        assert_eq!(normalize_path(path), path);
    }

    /// Windows 的 `canonicalize` 与 `read_dir` 必须落到同一个字符串上，
    /// 否则关闭栈/注册表的 keep 集合比较会永远失配（PIN-1）。
    #[cfg(windows)]
    #[test]
    fn normalize_path_strips_verbatim_prefix() {
        let verbatim = std::path::Path::new(r"\\?\C:\Users\pin-tool\pin-1.pinraw");
        assert_eq!(
            normalize_path(verbatim),
            PathBuf::from(r"C:\Users\pin-tool\pin-1.pinraw")
        );
        // 已经是普通写法时必须保持不变，重复归一化要幂等。
        let plain = PathBuf::from(r"C:\Users\pin-tool\pin-1.pinraw");
        assert_eq!(normalize_path(&plain), plain);
        assert_eq!(normalize_path(&normalize_path(verbatim)), plain);
    }

    #[cfg(windows)]
    #[test]
    fn normalize_path_expands_unc_verbatim_prefix() {
        let verbatim = std::path::Path::new(r"\\?\UNC\server\share\pin-1.pinraw");
        assert_eq!(
            normalize_path(verbatim),
            PathBuf::from(r"\\server\share\pin-1.pinraw")
        );
    }

    /// 卷 GUID 路径去掉 `\\?\` 会变成非法路径，必须原样保留。
    #[cfg(windows)]
    #[test]
    fn normalize_path_keeps_verbatim_volume_paths() {
        let volume =
            std::path::Path::new(r"\\?\Volume{9f0c0f0e-0000-0000-0000-000000000000}\pin.png");
        assert_eq!(normalize_path(volume), volume);
    }
}
