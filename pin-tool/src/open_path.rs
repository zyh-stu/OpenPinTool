//! 用系统默认程序打开文件或目录（xdg-open / open / cmd start）。
//!
//! 只负责“尽力打开”：能否真的弹出窗口取决于桌面环境，应用侧无法保证。
//! 失败必须返回可读错误（程序缺失、没有图形会话、目标路径不存在……），
//! 由首选项窗口内联展示，而不是 panic 或静默吞掉。

use anyhow::{anyhow, Context, Result};
#[cfg(not(windows))]
use std::ffi::OsString;
use std::path::Path;

/// 打开路径：目录交给文件管理器，文件交给默认编辑器。
pub fn open_path(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        open_with_cmd_start(path)
    }
    #[cfg(not(windows))]
    {
        open_with_desktop_opener(path)
    }
}

/// Windows：`start` 是 cmd 内建命令，只能经 `cmd /C`。
///
/// 两个必须处理的副作用：
///
/// 1. `cmd` 是控制台程序，托盘里点「打开保存目录」会闪一个黑框。加
///    `CREATE_NO_WINDOW` 后 cmd 自己不建控制台；`start` 派发出去的程序是 GUI
///    程序，窗口照常显示。
/// 2. 路径要按 cmd 的规则重新解析（见 [`quote_cmd_arg`]）。`Command::arg` 会按
///    CommandLineToArgvW 规则再做一次引号/反斜杠转义，拼出的命令行已经不是我们
///    想要的样子；这里用 `raw_arg` 原样拼接，让 `quote_cmd_arg` 独占控制权。
///
/// `start` 的第一个参数是窗口标题，必须给空串 `""`：否则带空格的路径会被当成
/// 标题，真正的目标被丢掉（cmd 里 `start "C:\a b\x.png"` 就是「打开新窗口，
/// 标题是路径」）。
#[cfg(windows)]
fn open_with_cmd_start(path: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;

    // 非 UTF-8 的 Windows 路径几乎不存在；真要遇到，`to_string_lossy` 也能让
    // cmd 报出「找不到文件」，而不是在这里 panic。
    let target = path.to_string_lossy();
    let status = std::process::Command::new(cmd_exe())
        .arg("/C")
        .raw_arg(start_command_line(&target))
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
        .status()
        .with_context(|| format!("无法启动 cmd 来打开 {}", path.display()))?;
    if !status.success() {
        return Err(anyhow!("打开 {} 失败（cmd 返回 {status}）", path.display()));
    }
    Ok(())
}

/// 系统命令解释器路径。
///
/// 为什么不能直接 `Command::new("cmd")`：CreateProcess 会先搜应用目录/当前目录，
/// 工作目录不可信时可能执行到同名的恶意 `cmd.exe`。`%COMSPEC%` 由系统给出；
/// 缺失（极罕见）才退回 "cmd"，此时行为与旧版一致。
#[cfg(windows)]
fn cmd_exe() -> std::ffi::OsString {
    std::env::var_os("COMSPEC")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "cmd".into())
}

/// 拼出 `/C` 之后交给 `start` 的整段命令文本。
///
/// `start` 之后第一个 `""` 是窗口标题，第二个是目标路径。单独抽出来是为了能
/// 用单测固定住「标题 + 引号 + 路径」这个顺序，避免以后为了省事把路径塞回
/// `Command::arg`。
#[cfg(windows)]
fn start_command_line(target: &str) -> String {
    format!("start \"\" {}", quote_cmd_arg(target))
}

/// 把路径包装成 `cmd /C` 能安全解析的单个参数。
///
/// `/C` 之后的整段文本会被 cmd 重新解析一遍：
///
/// - 含空格但不加引号 → 被拆成多个参数；
/// - 含 `& | < >` 但不加引号 → 被当成命令分隔符/重定向
///   （`D:\a&b\c.png` 会先去执行 `D:\a`，再执行 `b\c.png`）。
///
/// 统一包一层双引号后，`& ^ | < > ( )` 在引号内都只是普通字符，**不能再加 `^`
/// 转义**：cmd 在引号内把 `^` 当字面量，`"a^&b"` 得到的是 `a^&b`，反而把路径
/// 改错了（已用真实 cmd 验证）。所以这里只负责加引号。
///
/// 残余限制：`%NAME%` 即使包在引号里也会被 cmd 展开，这是 `cmd /C` 无法规避的
/// 行为（文件名里出现成对且命中环境变量的 `%` 极罕见）。要彻底消除只能改用
/// `ShellExecuteW`，那需要额外打开 windows-sys 的 `Win32_UI_Shell` 特性。
///
/// Windows 文件名不允许 `"`；若调用方拿拼接出的伪路径进来，这里原样返回，
/// 让 cmd 报错成可读失败，而不是产出一个引号配错、指向别处的命令行。
#[cfg(windows)]
fn quote_cmd_arg(arg: &str) -> String {
    if arg.contains('"') {
        return arg.to_string();
    }
    format!("\"{arg}\"")
}

/// 非 Windows：桌面自带的打开器。
#[cfg(not(windows))]
fn open_with_desktop_opener(path: &Path) -> Result<()> {
    let Some((program, mut args)) = opener_command() else {
        return Err(anyhow!(
            "当前平台不支持用系统默认程序打开路径：{}",
            path.display()
        ));
    };
    args.push(path.as_os_str().to_owned());
    run_opener(program, &args).with_context(|| format!("无法打开 {}", path.display()))
}

/// 平台对应的打开器（Windows 走 [`open_with_cmd_start`]，不在这里）。
#[cfg(target_os = "linux")]
fn opener_command() -> Option<(&'static str, Vec<OsString>)> {
    Some(("xdg-open", Vec::new()))
}

#[cfg(target_os = "macos")]
fn opener_command() -> Option<(&'static str, Vec<OsString>)> {
    Some(("open", Vec::new()))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn opener_command() -> Option<(&'static str, Vec<OsString>)> {
    None
}

/// 执行打开器并检查退出码。
///
/// 这里等子进程结束：xdg-open 之类在找不到处理程序时会以非零码退出，
/// 只有拿到退出码才能把“没有默认程序”这类失败告诉用户；正常派发后它很快返回。
#[cfg(not(windows))]
fn run_opener(program: &str, args: &[OsString]) -> Result<()> {
    let status = std::process::Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("无法启动 {program}，请确认该命令已安装并在 PATH 中"))?;
    if !status.success() {
        return Err(anyhow!("{program} 执行失败（{status}）"));
    }
    Ok(())
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn missing_opener_reports_program_and_path_hint() {
        let err = run_opener(
            "pin-tool-opener-that-does-not-exist",
            &[OsString::from("/tmp")],
        )
        .unwrap_err();

        let message = format!("{err:#}");
        assert!(
            message.contains("pin-tool-opener-that-does-not-exist"),
            "错误里要点明缺哪个命令：{message}"
        );
        assert!(message.contains("PATH"), "要给出可操作的提示：{message}");
    }

    #[cfg(unix)]
    #[test]
    fn opener_exit_failure_is_an_error_not_a_panic() {
        let err = run_opener("/bin/false", &[]).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("失败"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn opener_success_returns_ok() {
        run_opener("/bin/true", &[]).unwrap();
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// 普通路径也必须包引号：cmd 解析 `/C` 剩余文本时会再次切分，
    /// 无引号的 `&` 会被当成「执行两条命令」。
    #[test]
    fn quote_wraps_plain_path() {
        assert_eq!(
            quote_cmd_arg(r"C:\Pictures\shot.png"),
            r#""C:\Pictures\shot.png""#
        );
    }

    /// 空格、`&`、`^`、括号、中文都要落在同一对引号里，且不能插入 `^`：
    /// 引号内的 `^` 是字面量，加了反而改错路径。
    #[test]
    fn quote_keeps_metacharacters_inside_one_argument() {
        for raw in [
            r"C:\Users\user\My Pictures\PinTool\shot.png",
            r"D:\a&b\shot.png",
            r"D:\a^b\shot.png",
            r"D:\a(b)\shot.png",
            r"D:\a b&c(d)\shot.png",
            r"D:\截图 记录\PinTool_2026-11-18_10-00-00.png",
        ] {
            let quoted = quote_cmd_arg(raw);
            assert!(quoted.starts_with('"') && quoted.ends_with('"'), "{quoted}");
            assert_eq!(quoted.matches('"').count(), 2, "引号必须成对：{quoted}");
            assert_eq!(&quoted[1..quoted.len() - 1], raw, "内容不能改：{quoted}");
            if raw.contains('&') {
                assert!(
                    !quoted.contains("^&"),
                    "引号内不能用 ^ 转义 &（^ 在引号内是字面量）：{quoted}"
                );
            }
        }
    }

    /// `start` 的第一个参数必须是空标题；顺序错了，带空格的路径会被当标题。
    #[test]
    fn start_command_line_puts_empty_title_first() {
        let line = start_command_line(r"D:\a&b\my shot.png");
        assert_eq!(line, "start \"\" \"D:\\a&b\\my shot.png\"");
    }
}
