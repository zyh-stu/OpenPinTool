//! 系统「另存为」对话框：贴图、OCR 结果窗与截图保存按钮共用。
//!
//! Windows 走原生 `GetSaveFileNameW`；Linux 走 `zenity` → `kdialog`；两者都区分
//! 「用户取消」与「对话框不可用」，调用方据此决定是放弃还是兜底/提示
//! （见 `docs/pitfalls.md` §11.15）。

use std::path::{Path, PathBuf};

pub(crate) enum SavePathChoice {
    Picked(PathBuf),
    Cancelled,
    /// 系统里没有可用的文件对话框（Linux 缺 zenity/kdialog，或 Windows 的
    /// `GetSaveFileNameW` 真的失败）。调用方可以退回默认路径，但必须告知用户。
    Unavailable,
}

/// 用户没写扩展名时补上 `.png`，与 Windows `lpstrDefExt = "png"` 行为对齐。
///
/// 仅在文件名没有扩展名（或只有结尾的点）时补全；用户明确写了别的扩展名
/// （例如 `.jpg`）时保持原样，不偷偷改掉。
pub(crate) fn ensure_png_extension(path: PathBuf) -> PathBuf {
    let missing = match path.extension() {
        None => true,
        Some(ext) => ext.is_empty(),
    };
    if missing {
        let mut path = path;
        path.set_extension("png");
        path
    } else {
        path
    }
}

/// 弹出系统「另存为」对话框；`default` 既是初始文件名也是初始目录。
///
/// 取消与失败必须分开返回：用户点取消是明确表示不保存，调用方不能悄悄
/// 退回 Quick Save 写一份；只有对话框本身不可用（平台缺失 / API 失败）才
/// 值得兜底。
#[cfg(windows)]
pub(crate) fn choose_save_path(default: &Path) -> SavePathChoice {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_HIDEREADONLY, OFN_NOCHANGEDIR,
        OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    // lpstrFile 同时承载「初始路径」和「用户选择」。GetSaveFileNameW 要求
    // 调用前把初始文件名写进这个缓冲区，且 nMaxFile 覆盖整个缓冲区的 UTF-16
    // 容量；32768 个码元与 Win32 长路径上限同量级，常规路径绰绰有余。
    const MAX_FILE_UNITS: usize = 32768;
    let mut file: Vec<u16> = default.as_os_str().encode_wide().collect();
    file.push(0);
    // 极端长路径不截断（截断会指到另一个目录），缓冲区跟着放大即可。
    let capacity = file.len().max(MAX_FILE_UNITS);
    file.resize(capacity, 0);

    // 过滤器是「显示名\0通配符\0…\0\0」的双 NUL 结尾序列；只提供 PNG，
    // 但保留「所有文件」方便用户给已有图改名/覆盖。
    let filter: Vec<u16> = "PNG 图片 (*.png)\0*.png\0所有文件 (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title: Vec<u16> = "另存为".encode_utf16().chain(std::iter::once(0)).collect();
    let ext: Vec<u16> = "png\0".encode_utf16().collect();
    // 显式给 lpstrInitialDir：只把完整路径放进 lpstrFile 时，实际打开的
    // 目录并不稳定（Explorer 样式可能沿用“用户上次选择的目录”，甚至退回
    // 文档）；两个字段都填，首次打开才会落在 Quick Save 目录。
    let initial: Vec<u16> = default
        .parent()
        .map(|dir| {
            dir.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        })
        .unwrap_or_default();

    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        // 贴图窗口是 always-on-top（菜单也排除在 find_pin_window 之外）；
        // 不设 owner 的对话框可能被贴图本身盖住，因此借用本进程的顶层窗口。
        // OCR 结果窗与截图覆盖层（弹框前已缩成 1×1）同理取到自己的可见窗口。
        hwndOwner: crate::pin::find_pin_window().unwrap_or(std::ptr::null_mut()),
        lpstrFilter: filter.as_ptr(),
        nFilterIndex: 1,
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        lpstrInitialDir: if initial.is_empty() {
            std::ptr::null()
        } else {
            initial.as_ptr()
        },
        // OFN_NOCHANGEDIR：对话框默认会改进程 CWD，后台进程不该被用户的
        // 浏览操作影响后续相对路径解析。
        Flags: OFN_EXPLORER
            | OFN_OVERWRITEPROMPT
            | OFN_NOCHANGEDIR
            | OFN_PATHMUSTEXIST
            | OFN_HIDEREADONLY,
        lpstrDefExt: ext.as_ptr(),
        ..Default::default()
    };

    // 模态阻塞：整个 egui 事件循环停在这里直到用户确认或取消，这正是原生
    // 模态对话框的语义（贴图窗口在对话框关闭前不再刷新，属于预期行为）。
    let ok = unsafe { GetSaveFileNameW(&mut ofn) } != 0;
    if ok {
        let len = file
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(file.len());
        if len > 0 {
            let path = PathBuf::from(String::from_utf16_lossy(&file[..len]));
            crate::debug_log!("save dialog: picked {}", path.display());
            return SavePathChoice::Picked(path);
        }
    }

    // 返回 FALSE 且扩展错误为 0 才是「用户取消」；非 0 表示对话框失败
    // （内存不足、模板无效等），只有这种失败才让调用方兜底/提示。
    let error = unsafe { CommDlgExtendedError() };
    if error == 0 {
        crate::debug_log!("save dialog: cancelled");
        SavePathChoice::Cancelled
    } else {
        crate::debug_log!("save dialog: failed: CommDlgExtendedError={error}");
        SavePathChoice::Unavailable
    }
}

/// 系统文件对话框的「用户取消」退出码。
///
/// zenity 与 kdialog 都用 1 表示取消；其它非零码是运行失败（GTK 初始化失败、
/// 无 dbus 等），不能静默当成取消，否则「另存为」会变成一个没反应的按钮。
#[cfg(any(target_os = "linux", test))]
fn dialog_cancelled(code: Option<i32>) -> bool {
    code == Some(1)
}

#[cfg(not(windows))]
pub(crate) fn choose_save_path(default: &Path) -> SavePathChoice {
    #[cfg(target_os = "linux")]
    {
        let filename = format!("--filename={}", default.display());
        match std::process::Command::new("zenity")
            .args([
                "--file-selection",
                "--save",
                "--confirm-overwrite",
                &filename,
            ])
            .output()
        {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !text.is_empty() {
                    crate::debug_log!("save dialog: picked {text}");
                    return SavePathChoice::Picked(PathBuf::from(text));
                }
            }
            // zenity 存在但用户取消：不要继续尝试 kdialog。
            Ok(out) if dialog_cancelled(out.status.code()) => {
                crate::debug_log!("save dialog: cancelled");
                return SavePathChoice::Cancelled;
            }
            // 其它非零退出（GTK 初始化失败、无 dbus 等）是运行失败，不能当成取消：
            // 继续尝试 kdialog，最后才返回 Unavailable 交给调用方处理。
            Ok(out) => {
                crate::debug_log!("save dialog: zenity failed code={:?}", out.status.code());
            }
            Err(err) => {
                crate::debug_log!("save dialog: zenity unavailable: {err}");
            }
        }
        if let Some(default) = default.to_str() {
            match std::process::Command::new("kdialog")
                .args(["--getsavefilename", default, "PNG (*.png)"])
                .output()
            {
                Ok(out) if out.status.success() => {
                    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !text.is_empty() {
                        crate::debug_log!("save dialog: picked {text}");
                        return SavePathChoice::Picked(PathBuf::from(text));
                    }
                }
                Ok(out) if dialog_cancelled(out.status.code()) => {
                    crate::debug_log!("save dialog: cancelled");
                    return SavePathChoice::Cancelled;
                }
                Ok(out) => {
                    crate::debug_log!("save dialog: kdialog failed code={:?}", out.status.code());
                }
                Err(err) => {
                    crate::debug_log!("save dialog: kdialog unavailable: {err}");
                }
            }
        }
    }
    let _ = default;
    crate::debug_log!("save dialog: unavailable");
    SavePathChoice::Unavailable
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_dialog_only_treats_the_cancel_code_as_cancel() {
        // L25：其它非零退出是运行失败，要能落到 kdialog/Quick Save 兜底。
        assert!(dialog_cancelled(Some(1)), "zenity/kdialog 的取消码是 1");
        assert!(!dialog_cancelled(Some(2)), "运行失败不能被当成取消");
        assert!(!dialog_cancelled(None), "被信号杀死同样不是取消");
    }

    #[test]
    fn ensure_png_extension_fills_missing_extensions_only() {
        assert_eq!(
            ensure_png_extension(PathBuf::from("/tmp/shot")),
            PathBuf::from("/tmp/shot.png")
        );
        assert_eq!(
            ensure_png_extension(PathBuf::from("/tmp/shot.")),
            PathBuf::from("/tmp/shot.png")
        );
        assert_eq!(
            ensure_png_extension(PathBuf::from("/tmp/shot.PNG")),
            PathBuf::from("/tmp/shot.PNG"),
            "已有扩展名不能被改写"
        );
        assert_eq!(
            ensure_png_extension(PathBuf::from("/tmp/shot.jpg")),
            PathBuf::from("/tmp/shot.jpg"),
            "用户明确写的其它扩展名也要保留"
        );
    }
}
