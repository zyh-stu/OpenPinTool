//! 系统通知入口。
//!
//! Linux 继续调用 `notify-send`，Windows 使用 WinRT Toast。
//! 通知只是提示：发送失败时降级到 stderr，绝不影响截图、贴图或历史写入。

#[cfg(target_os = "linux")]
pub fn notify(title: &str, body: &str) {
    // `--` 结束选项解析：标题/正文可能以 `-` 开头，不能被 notify-send 当成参数。
    match std::process::Command::new("notify-send")
        .arg("--")
        .arg(title)
        .arg(body)
        .spawn()
    {
        // daemon 是长驻进程：不回收子进程会积累僵尸，起一个短线程 wait 掉。
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => eprintln!("{title}: {body}（通知发送失败：{err}）"),
    }
}

#[cfg(windows)]
pub fn notify(title: &str, body: &str) {
    use tauri_winrt_notification::{Duration as ToastDuration, Toast};

    // 未安装的 Win32 程序没有自己的 AppUserModelID；用 PowerShell 的 ID
    // 可以让 Toast 在 Win10 上显示（来源会显示为 Windows PowerShell）。
    // 无交互桌面或 WinRT 初始化失败时可能 panic/报错，统一降级到 stderr。
    let shown = std::panic::catch_unwind(|| {
        Toast::new(Toast::POWERSHELL_APP_ID)
            .title(title)
            .text1(body)
            .duration(ToastDuration::Short)
            .show()
            .is_ok()
    })
    .unwrap_or(false);
    if !shown {
        eprintln!("{title}: {body}");
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn notify(title: &str, body: &str) {
    eprintln!("{title}: {body}");
}
