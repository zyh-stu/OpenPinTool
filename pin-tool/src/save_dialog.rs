//! 系统「另存为」对话框：贴图、OCR 结果窗与截图保存按钮共用。
//!
//! Windows 走原生 `GetSaveFileNameW`；Linux 走 `zenity` → `kdialog` → DDE
//! （UOS/Deepin 系统文件对话框 D-Bus 服务）；三者都区分「用户取消」与
//! 「对话框不可用」，调用方据此决定是放弃还是直接按 Quick Save 落盘
//! （见 `docs/pitfalls.md` §11.15、§11.62、§11.63）。
//!
//! Linux 的对话框在后台线程运行，界面通过 [`SaveDialog::poll`] 非阻塞轮询：
//! 外部对话框可能被用户打开几十秒，同步等待会冻结 winit 事件循环，GNOME
//! 会把窗口标记为「未响应」。截图保存按钮的覆盖层先关闭，再在无窗口的
//! 收尾阶段用 [`choose_save_path`] 等待对话框，不再需要在 UI 线程弹框。

use std::path::{Path, PathBuf};

pub(crate) enum SavePathChoice {
    Picked(PathBuf),
    Cancelled,
    /// 系统里没有可用的文件对话框（Linux 的 zenity/kdialog/DDE 都不可用，
    /// 或 Windows 的 `GetSaveFileNameW` 真的失败）。调用方可以退回默认路径，
    /// 但必须告知用户。
    Unavailable,
}

/// 非阻塞的保存对话框句柄。
///
/// Linux：在后台线程运行外部对话框（zenity/kdialog/DDE D-Bus），`poll()` 非阻塞；
/// 其它平台：原生对话框必须在 UI 线程（Windows 需要 owner HWND 且自身会泵消息），
/// 第一次 `poll()` 同步执行，语义与改动前一致。
pub(crate) struct SaveDialog {
    #[cfg(target_os = "linux")]
    rx: std::sync::mpsc::Receiver<SavePathChoice>,
    #[cfg(not(target_os = "linux"))]
    pending_default: Option<PathBuf>,
}

impl SaveDialog {
    /// 启动一次保存对话框请求；立即返回，不在此阻塞 UI 线程。
    pub(crate) fn start(default: &Path) -> Self {
        #[cfg(target_os = "linux")]
        {
            let (tx, rx) = std::sync::mpsc::channel();
            let default = default.to_path_buf();
            let spawned = std::thread::Builder::new()
                .name("save-dialog".into())
                .spawn(move || {
                    let choice = choose_save_path_blocking(&default);
                    let _ = tx.send(choice);
                });
            if let Err(err) = spawned {
                crate::debug_log!("save dialog: 启动对话框线程失败: {err}");
                let (tx, rx) = std::sync::mpsc::channel();
                let _ = tx.send(SavePathChoice::Unavailable);
                return Self { rx };
            }
            Self { rx }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self {
                pending_default: Some(default.to_path_buf()),
            }
        }
    }

    /// 非阻塞轮询；`None` 表示对话框仍在等待用户操作。
    pub(crate) fn poll(&mut self) -> Option<SavePathChoice> {
        #[cfg(target_os = "linux")]
        {
            use std::sync::mpsc::TryRecvError;
            match self.rx.try_recv() {
                Ok(choice) => Some(choice),
                Err(TryRecvError::Empty) => None,
                // 对话框线程 panic：不能永远等下去，按不可用兜底。
                Err(TryRecvError::Disconnected) => Some(SavePathChoice::Unavailable),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            // Windows 原生模态对话框要在 UI 线程运行并泵自己的消息循环；
            // 沿用同步调用，owner HWND 与焦点行为不变。
            self.pending_default
                .take()
                .map(|default| choose_save_path_native(&default))
        }
    }
}

/// 「另存为」对话框的默认路径：配置的 Quick Save 目录 + 默认时间戳文件名。
///
/// 与 `Ctrl+S` 的默认文件名保持一致；CLI `--save` 只影响 Ctrl+S/CLI 输出计划，
/// 不影响这里的默认值。
pub(crate) fn default_path(dir: &Path) -> PathBuf {
    dir.join(crate::capture::timestamp_name())
}

/// 清理 winit 事件循环退出后残留在线程消息队列里的消息。
///
/// Windows 上 eframe `run_native` 返回后，线程队列里可能还留着事件循环
/// 的唤醒/绘制消息；此时直接调用 `GetSaveFileNameW` 会让公共对话框初始化
/// 失败（`CommDlgExtendedError=2`）或崩溃。先派发/丢弃残留消息再弹框。
#[cfg(windows)]
fn drain_pending_thread_messages() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE, WM_QUIT,
    };
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        // 有上限：若某消息反复投递，不能把收尾流程挂死在这里。
        for _ in 0..1024 {
            if PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) == 0 {
                break;
            }
            if msg.message != WM_QUIT {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

/// 等待保存对话框结果（同步，仅用于没有界面事件循环的收尾阶段）。
///
/// 截图保存按钮先关闭覆盖层，再在 `finish_outcome` 里调用这里；此时进程
/// 已没有窗口，阻塞不会触发「未响应」。带界面的贴图/OCR 仍用
/// [`SaveDialog::start`] + [`SaveDialog::poll`] 在 `update` 里非阻塞轮询。
pub(crate) fn choose_save_path(default: &Path) -> SavePathChoice {
    // Windows 必须在事件循环退出后的线程上先清掉残留消息（见函数注释）；
    // 贴图/OCR 的 `SaveDialog::poll` 仍在活着的窗口循环里调用，不经过这里。
    #[cfg(windows)]
    drain_pending_thread_messages();
    let mut dialog = SaveDialog::start(default);
    loop {
        if let Some(choice) = dialog.poll() {
            return choice;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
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
fn choose_save_path_native(default: &Path) -> SavePathChoice {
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
        // OCR 结果窗同理取到自己的可见窗口；截图保存按钮此时覆盖层已关闭，
        // hwndOwner 为 null（无 owner 的模态对话框同样可用）。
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

#[cfg(all(not(windows), not(target_os = "linux")))]
fn choose_save_path_native(_default: &Path) -> SavePathChoice {
    crate::debug_log!("save dialog: unavailable");
    SavePathChoice::Unavailable
}

/// 系统文件对话框的「用户取消」退出码。
///
/// zenity 与 kdialog 都用 1 表示取消；其它非零码是运行失败（GTK 初始化失败、
/// 无 dbus 等），不能静默当成取消，否则「另存为」会变成一个没反应的按钮。
#[cfg(any(target_os = "linux", test))]
fn dialog_cancelled(code: Option<i32>) -> bool {
    code == Some(1)
}

/// Linux 后台线程入口：依次尝试 zenity、kdialog、DDE 原生文件对话框。
///
/// 任何一端失败都不是「取消」，要继续尝试下一端；只有用户明确取消或选中
/// 路径才提前返回，全部不可用才落到 `Unavailable`。
#[cfg(target_os = "linux")]
fn choose_save_path_blocking(default: &Path) -> SavePathChoice {
    if let Some(choice) = choose_with_zenity(default) {
        return choice;
    }
    if let Some(choice) = choose_with_kdialog(default) {
        return choice;
    }
    if let Some(choice) = dde_choose_save_path(default) {
        return choice;
    }
    crate::debug_log!("save dialog: unavailable");
    SavePathChoice::Unavailable
}

#[cfg(target_os = "linux")]
fn choose_with_zenity(default: &Path) -> Option<SavePathChoice> {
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
                return Some(SavePathChoice::Picked(PathBuf::from(text)));
            }
            None
        }
        // zenity 存在但用户取消：不要继续尝试 kdialog/DDE。
        Ok(out) if dialog_cancelled(out.status.code()) => {
            crate::debug_log!("save dialog: cancelled");
            Some(SavePathChoice::Cancelled)
        }
        // 其它非零退出（GTK 初始化失败、无 dbus 等）是运行失败，不能当成取消。
        Ok(out) => {
            crate::debug_log!("save dialog: zenity failed code={:?}", out.status.code());
            None
        }
        Err(err) => {
            crate::debug_log!("save dialog: zenity unavailable: {err}");
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn choose_with_kdialog(default: &Path) -> Option<SavePathChoice> {
    let default = default.to_str()?;
    match std::process::Command::new("kdialog")
        .args(["--getsavefilename", default, "PNG (*.png)"])
        .output()
    {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !text.is_empty() {
                crate::debug_log!("save dialog: picked {text}");
                return Some(SavePathChoice::Picked(PathBuf::from(text)));
            }
            None
        }
        Ok(out) if dialog_cancelled(out.status.code()) => {
            crate::debug_log!("save dialog: cancelled");
            Some(SavePathChoice::Cancelled)
        }
        Ok(out) => {
            crate::debug_log!("save dialog: kdialog failed code={:?}", out.status.code());
            None
        }
        Err(err) => {
            crate::debug_log!("save dialog: kdialog unavailable: {err}");
            None
        }
    }
}

/// UOS/Deepin DDE 文件对话框的服务名与 manager 对象路径。
///
/// 优先通用 `filedialog`（dde-desktop 在会话启动时已常驻，Qt 平台主题用它）；
/// 若该服务不可用再退回 X11 专用的 `filedialog_x11`（dde-select-dialog-x11）。
#[cfg(target_os = "linux")]
const DDE_SERVICES: [(&str, &str); 2] = [
    (
        "com.deepin.filemanager.filedialog",
        "/com/deepin/filemanager/filedialogmanager",
    ),
    (
        "com.deepin.filemanager.filedialog_x11",
        "/com/deepin/filemanager/filedialogmanager_x11",
    ),
];

#[cfg(target_os = "linux")]
const DDE_MANAGER_IFACE: &str = "com.deepin.filemanager.filedialogmanager";
#[cfg(target_os = "linux")]
const DDE_DIALOG_IFACE: &str = "com.deepin.filemanager.filedialog";

/// 生成 DDE `createDialog(key)` 用的对象路径段。
///
/// 服务端把 key 直接拼成 `/com/deepin/filemanager/filedialog/<key>`；
/// 带连字符的 key 会让调用挂到 D-Bus 超时（§11.63），所以固定 32 位十六进制。
#[cfg(target_os = "linux")]
fn dde_dialog_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed) as u128;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    // 拼出足够的熵避免同一进程/跨进程并发重复；格式固定 32 位十六进制。
    let mixed = nanos ^ (pid << 96) ^ (seq << 48);
    format!("{:032x}", mixed)
}

/// DDE `finished(result)` + `selectedFiles()` → 共享结果类型。
///
/// Qt `QDialog::Accepted = 1`、`Rejected = 0`；只有接受且拿到非空路径才算
/// 选中，其余都按用户取消处理（不能把服务异常静默变成默认路径保存）。
#[cfg(any(target_os = "linux", test))]
fn dde_choice_from_finished(result: i32, files: Vec<String>) -> SavePathChoice {
    if result == 1 {
        if let Some(path) = files.into_iter().find(|file| !file.is_empty()) {
            return SavePathChoice::Picked(PathBuf::from(path));
        }
    }
    SavePathChoice::Cancelled
}

/// 通过 UOS/Deepin 的 DDE D-Bus 服务弹出系统保存对话框。
///
/// 该服务只存在于 DDE 会话；普通 Ubuntu/GNOME 上调用会很快返回
/// `ServiceUnknown`，由上层落到 `Unavailable`。返回 `None` 表示 DDE 不可用。
#[cfg(target_os = "linux")]
fn dde_choose_save_path(default: &Path) -> Option<SavePathChoice> {
    if default.to_str().is_none() {
        crate::debug_log!("save dialog: DDE 跳过非 UTF-8 默认路径");
        return None;
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            crate::debug_log!("save dialog: 创建 DDE runtime 失败: {err}");
            return None;
        }
    };
    let result = runtime.block_on(dde_choose_save_path_async(default));
    // 与 portal 同样显式 shutdown_background：当前线程 runtime 的优雅析构
    // 可能被 zbus 的阻塞读任务拖住。
    runtime.shutdown_background();
    match result {
        Ok(Some(choice)) => Some(choice),
        Ok(None) => {
            crate::debug_log!("save dialog: DDE unavailable");
            None
        }
        Err(err) => {
            crate::debug_log!("save dialog: DDE failed: {err:#}");
            None
        }
    }
}

#[cfg(target_os = "linux")]
async fn dde_choose_save_path_async(
    default: &Path,
) -> anyhow::Result<Option<SavePathChoice>> {
    use anyhow::Context;
    use ashpd::zbus::{Connection, Proxy};
    use ashpd::zvariant::OwnedObjectPath;

    let default_text = default.to_string_lossy().into_owned();
    let directory = default
        .parent()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    let conn = Connection::session().await.context("连接会话 D-Bus")?;

    for (dest, manager_path) in DDE_SERVICES {
        let manager = match Proxy::new(&conn, dest, manager_path, DDE_MANAGER_IFACE).await {
            Ok(manager) => manager,
            Err(err) => {
                crate::debug_log!("save dialog: DDE {dest} 创建 manager 代理失败: {err:#}");
                continue;
            }
        };
        let key = dde_dialog_key();
        let path: OwnedObjectPath = match manager.call("createDialog", &(key.as_str(),)).await {
            Ok(path) => path,
            Err(err) => {
                crate::debug_log!("save dialog: DDE {dest} createDialog 不可用: {err}");
                continue;
            }
        };
        let dialog = match Proxy::new(&conn, dest, path.as_str(), DDE_DIALOG_IFACE).await {
            Ok(dialog) => dialog,
            Err(err) => {
                crate::debug_log!("save dialog: DDE {dest} 创建 dialog 代理失败: {err:#}");
                // createDialog 已成功创建对象：即使代理构造失败也必须销毁。
                let _ = manager
                    .call_method("destroyDialog", &(path.clone(),))
                    .await;
                continue;
            }
        };
        let attempt = dde_run_dialog(&dialog, &directory, &default_text).await;
        // 无论成功、取消还是中途失败，都要销毁 dde-desktop 里的对象，
        // 否则对话框对象会一直挂在进程里。
        if let Err(err) = manager
            .call_method("destroyDialog", &(path.clone(),))
            .await
        {
            crate::debug_log!("save dialog: DDE {dest} destroyDialog 失败: {err}");
        }
        match attempt {
            Ok(choice) => {
                if let SavePathChoice::Picked(ref picked) = choice {
                    crate::debug_log!("save dialog: picked {}", picked.display());
                }
                return Ok(Some(choice));
            }
            Err(err) => {
                crate::debug_log!("save dialog: DDE {dest} 对话框失败: {err:#}");
                // 继续尝试下一个 DDE 服务（例如通用服务异常时的 x11 专用实现）。
            }
        }
    }
    Ok(None)
}

#[cfg(target_os = "linux")]
async fn dde_run_dialog(
    dialog: &ashpd::zbus::Proxy<'_>,
    directory: &str,
    default_text: &str,
) -> anyhow::Result<SavePathChoice> {
    use anyhow::Context;
    use futures_util::StreamExt;

    dialog
        .set_property("directory", directory)
        .await
        .context("设置 directory")?;
    // QFileDialog::AcceptMode::AcceptSave = 1；QFileDialog::FileMode::AnyFile = 0。
    dialog
        .set_property("acceptMode", 1i32)
        .await
        .context("设置 acceptMode")?;
    let filters = vec![
        "PNG 图片 (*.png)".to_string(),
        "所有文件 (*.*)".to_string(),
    ];
    dialog
        .set_property("nameFilters", filters)
        .await
        .context("设置 nameFilters")?;
    dialog
        .call_method("setFileMode", &(0i32,))
        .await
        .context("设置 setFileMode")?;
    let _ = dialog.call_method("selectNameFilterByIndex", &(0i32,)).await;
    let _ = dialog
        .call_method("selectFile", &(default_text,))
        .await;
    dialog
        .call_method("setWindowTitle", &("另存为",))
        .await
        .context("设置窗口标题")?;

    // 先订阅 finished 再 show，避免对话框极快确认时丢信号。
    let mut finished = dialog
        .receive_signal("finished")
        .await
        .context("订阅 finished 信号")?;
    dialog
        .call_method("show", &())
        .await
        .context("显示 DDE 对话框")?;
    let _ = dialog.call_method("activateWindow", &()).await;

    // DDE 对话框有客户端心跳：默认 heartbeatInterval=30000ms，超时未调用
    // makeHeartbeat 会被服务端当成调用方崩溃而关闭。用户可能停留在文件
    // 管理器里很久，等待 finished 的同时按间隔/3 持续续命（限制在 1–10s）。
    let heartbeat_ms: i32 = dialog
        .get_property("heartbeatInterval")
        .await
        .unwrap_or(30_000);
    let period = std::time::Duration::from_millis((heartbeat_ms.max(1_000) as u64) / 3)
        .clamp(
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(10),
        );
    let mut heartbeat = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let result: i32 = loop {
        tokio::select! {
            message = finished.next() => {
                let message = message.context("DDE 对话框在返回结果前消失")?;
                break message
                    .body()
                    .deserialize()
                    .context("解析 finished 信号结果")?;
            }
            _ = heartbeat.tick() => {
                // 心跳只是保活；不支持该方法的旧服务忽略错误即可。
                let _ = dialog.call_method("makeHeartbeat", &()).await;
            }
        }
    };
    if result == 1 {
        let files: Vec<String> = dialog
            .call("selectedFiles", &())
            .await
            .context("读取 selectedFiles")?;
        Ok(dde_choice_from_finished(result, files))
    } else {
        crate::debug_log!("save dialog: cancelled");
        Ok(dde_choice_from_finished(result, Vec::new()))
    }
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

    #[test]
    fn dde_choice_accepts_only_accept_result_with_a_path() {
        let picked = dde_choice_from_finished(1, vec!["/tmp/picked.png".into()]);
        assert!(
            matches!(picked, SavePathChoice::Picked(path) if path.as_os_str() == "/tmp/picked.png")
        );
        assert!(matches!(
            dde_choice_from_finished(0, vec!["/tmp/ignored.png".into()]),
            SavePathChoice::Cancelled
        ));
        assert!(matches!(
            dde_choice_from_finished(1, vec![String::new()]),
            SavePathChoice::Cancelled
        ));
    }

    #[test]
    fn default_save_path_uses_configured_dir_and_timestamp_name() {
        let dir = Path::new("/tmp/quick-save");
        let path = default_path(dir);
        assert_eq!(path.parent(), Some(dir));
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("PinTool_"), "默认文件名应与 Ctrl+S 一致：{name}");
        assert!(name.ends_with(".png"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dde_dialog_key_is_a_valid_object_path_segment() {
        for _ in 0..8 {
            let key = dde_dialog_key();
            assert_eq!(key.len(), 32, "DDE key 必须是 32 位十六进制：{key}");
            assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
            // 对象路径元素只能含 [A-Za-z0-9_]，不能有连字符。
            assert!(key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        }
    }

}
