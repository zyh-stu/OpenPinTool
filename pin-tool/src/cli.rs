//! 命令行定义：参数解析期就能发现的错误（输出模式、历史子命令等）都放在这里。

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Subcommand)]
pub(crate) enum HistoryAction {
    /// Delete all history: the index and every base image.
    Clear,
    /// Drop the oldest records until the base images fit in --max-mb.
    Prune {
        /// Size budget in MiB (0 deletes everything).
        #[arg(long, default_value_t = 200)]
        max_mb: u64,
    },
}

/// 截图完成后的输出方式。
///
/// 用枚举而不是字符串：拼写错误在 CLI 解析阶段就报错，而不是等用户选完区域、
/// 标注完才在收尾时失败（那等于白截一张图）；同时把「默认输出 / 显式动作 /
/// 执行」三处重复的字符串映射收敛成一处。
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Output {
    Clipboard,
    /// 存到 Quick Save 目录，或 `--save` 指定的文件。
    #[value(name = "quick-save", alias = "save", alias = "file")]
    QuickSave,
    Pin,
}

impl Output {
    /// 解析配置里的 `default_output`；未知值回退到剪贴板并提示一次。
    pub(crate) fn parse(text: &str) -> Self {
        use clap::ValueEnum;
        Self::from_str(text, true).unwrap_or_else(|_| {
            eprintln!("pin-tool: 未知的默认输出 {text:?}，改用 clipboard");
            Self::Clipboard
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum TriggerAction {
    Snip,
    Paste,
    Clipboard,
}

#[derive(Subcommand)]
pub(crate) enum ClipboardAction {
    /// List clipboard history entries (newest first) as `<id>\t<preview>`.
    List,
    /// Write the raw content of one entry to stdout.
    Decode {
        /// Entry id from `clipboard list`.
        id: u64,
    },
    /// Delete entries by id.
    Delete {
        /// One or more ids from `clipboard list`.
        #[arg(required = true)]
        ids: Vec<u64>,
    },
    /// Delete all clipboard history entries.
    Clear,
}

#[derive(Parser)]
#[command(
    name = "pin-tool",
    version,
    about = "Cross-platform snipping and pin-to-screen tool"
)]
pub(crate) struct Cli {
    /// 为当前进程及 daemon 派生的工具输出详细诊断日志。
    ///
    /// 日志追加到 `~/.cache/pin-tool/debug.log`（Windows 为
    /// `%LOCALAPPDATA%\pin-tool\debug.log`，子进程共用），包含 UI 帧号、
    /// 滚动开始/HUD/窗口收缩、每帧抓屏与子进程退出码；正常启动不生成诊断文件。
    #[arg(long, global = true)]
    pub(crate) debug: bool,
    /// Enable diagnostic logs and save rolling-capture frames to this directory.
    #[arg(long, global = true, value_name = "DIR")]
    pub(crate) debug_dump: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: Option<Command>,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Stay resident: tray icon + global hotkeys (default F1 capture / F3 paste,
    /// rebindable in config.json).
    Daemon,
    /// Capture a region, annotate it, then copy / save / pin it.
    Snip {
        /// Start with the whole virtual screen selected.
        #[arg(long)]
        full: bool,
        /// Pre-select a region in virtual-screen pixels: X Y WIDTH HEIGHT
        #[arg(
            long,
            num_args = 4,
            value_names = ["X", "Y", "W", "H"],
            allow_negative_numbers = true
        )]
        area: Option<Vec<i32>>,
        /// Pre-select a size centred on the pointer: WIDTH HEIGHT
        #[arg(long, num_args = 2, value_names = ["W", "H"], allow_negative_numbers = true)]
        size: Option<Vec<i32>>,
        /// Wait this many seconds before grabbing the screen.
        #[arg(long, default_value_t = 0.0)]
        delay: f32,
        /// Start with the last successful snipping area.
        #[arg(long)]
        last: bool,
        /// Outputs: clipboard, quick-save, pin (repeatable, comma separated).
        #[arg(long, short = 'o', value_delimiter = ',')]
        output: Vec<Output>,
        /// Destination file used by the save / quick-save outputs.
        #[arg(long)]
        save: Option<PathBuf>,
    },
    /// Paste the clipboard image (or an image file) as a pinned window.
    Paste {
        /// Pin at virtual-screen position X Y.
        #[arg(long, num_args = 2, value_names = ["X", "Y"], allow_negative_numbers = true)]
        pos: Option<Vec<i32>>,
        /// Image file to pin instead of the clipboard.
        #[arg(long)]
        file: Option<PathBuf>,
        /// Treat the argument as plain text and pin it as an image.
        #[arg(long)]
        plain: Option<String>,
    },
    /// Pin an existing image file to the screen.
    Pin {
        file: PathBuf,
        #[arg(long, num_args = 2, value_names = ["X", "Y"], allow_negative_numbers = true)]
        pos: Option<Vec<i32>>,
    },
    /// Show all pinned images.
    ShowImages,
    /// Hide all pinned images without closing them.
    HideImages,
    /// Toggle visibility of all pinned images.
    ToggleImages,
    /// Capture the virtual screen to a PNG without opening the UI.
    Capture {
        #[arg(long)]
        out: PathBuf,
        /// Backend: auto or xcap (all platforms); portal or screencast (Linux).
        #[arg(long, default_value = "auto")]
        backend: String,
    },
    /// 识别图片里的文字（智谱 GLM-4.6V-Flash，需要先在首选项里配置 API Key）。
    ///
    /// stdout 只输出识别正文；错误走 stderr，退出码区分「无 key / 网络 /
    /// 无文字 / 排队超时」。属于本项目扩展。
    Ocr {
        /// 图片文件；也接受贴图用的临时 `.pinraw`。
        file: PathBuf,
    },
    /// List the monitors the platform reports (geometry and scale).
    Monitors,
    /// Print the configuration path and current values (print-only; the GUI lives in `preferences`).
    Config,
    /// Open the preferences window (configuration GUI).
    Preferences,
    /// Manage the screenshot history (clear / prune).
    History {
        #[command(subcommand)]
        action: HistoryAction,
    },
    /// 管理剪贴板历史（Linux 扩展）：list / decode / delete / clear。
    Clipboard {
        #[command(subcommand)]
        action: ClipboardAction,
    },
    /// 内部命令：把动作转给正在运行的守护进程（GNOME 自定义快捷键使用）。
    #[command(name = "trigger", hide = true)]
    Trigger {
        #[arg(value_enum)]
        action: TriggerAction,
    },
    /// 内部命令：OCR 结果窗进程。由截图/贴图创建，用户不用直接调用。
    #[command(name = "__ocr-view", hide = true)]
    InternalOcrView {
        #[arg(long)]
        file: PathBuf,
        /// 仅由内部 spawn 显式传入：读取完成后可删除本程序创建的临时图。
        /// 用户直接调用隐藏命令时默认保留文件，绝不按文件名推断所有权。
        #[arg(long)]
        ephemeral: bool,
    },
    /// 内部命令：守护进程预启动的截图 worker（阻塞在 stdin 等待 `go`）。
    #[command(name = "__snip-worker", hide = true)]
    InternalSnipWorker,
    /// 内部命令（Linux）：长命持有图片剪贴板，直到被新内容覆盖。
    #[command(name = "__clipboard-image", hide = true)]
    InternalClipboardImage,
    /// 内部命令（Linux）：长命持有文本剪贴板，直到被新内容覆盖。
    #[command(name = "__clipboard-text", hide = true)]
    InternalClipboardText,
    /// 内部命令：剪贴板历史面板（单实例常驻窗口）。
    #[command(name = "__clipboard-panel", hide = true)]
    InternalClipboardPanel,
    #[command(name = "__pin", hide = true)]
    InternalPin {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        x: f32,
        #[arg(long)]
        y: f32,
        /// Points per image pixel used to size the window (fractional scale aware).
        #[arg(long, default_value_t = 1.0)]
        ui_scale: f32,
        /// 贴图缩放：1.0 = 原始像素 1:1。
        #[arg(long, default_value_t = 1.0)]
        zoom: f32,
        /// 图片里的透明像素是选区减出来的洞（贴图默认在洞的位置填棋盘蒙板）。
        #[arg(long)]
        hole_mask: bool,
        /// 临时图片：销毁贴图时可以删除；用户自己的文件绝不能删。
        #[arg(long)]
        ephemeral: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_mode_aliases_parse() {
        use clap::ValueEnum;
        for (text, expected) in [
            ("clipboard", Output::Clipboard),
            ("quick-save", Output::QuickSave),
            ("save", Output::QuickSave),
            ("file", Output::QuickSave),
            ("PIN", Output::Pin),
        ] {
            assert_eq!(Output::from_str(text, true).unwrap(), expected, "{text}");
        }
        assert!(Output::from_str("success", true).is_err());
    }

    #[test]
    fn negative_virtual_screen_coordinates_are_accepted() {
        // 副屏可能在主屏左侧/上方，虚拟屏坐标因此是负数。clap 默认会把
        // `-1920` 当成未知选项，在解析阶段就报错（复核曾实跑复现）。
        let cli = Cli::try_parse_from([
            "pin-tool", "snip", "--area", "-1920", "-100", "1920", "1080",
        ])
        .expect("负坐标区域必须能解析");
        match cli.command {
            Some(Command::Snip { area, .. }) => {
                assert_eq!(area.as_deref(), Some(&[-1920, -100, 1920, 1080][..]));
            }
            _ => panic!("应解析为 snip 子命令"),
        }

        let cli =
            Cli::try_parse_from(["pin-tool", "snip", "--size", "-800", "-600"]).expect("负尺寸");
        match cli.command {
            Some(Command::Snip { size, .. }) => {
                assert_eq!(size.as_deref(), Some(&[-800, -600][..]));
            }
            _ => panic!("应解析为 snip 子命令"),
        }

        let cli = Cli::try_parse_from(["pin-tool", "paste", "--pos", "-5", "-6"]).expect("负位置");
        match cli.command {
            Some(Command::Paste { pos, .. }) => {
                assert_eq!(pos.as_deref(), Some(&[-5, -6][..]));
            }
            _ => panic!("应解析为 paste 子命令"),
        }

        let cli = Cli::try_parse_from(["pin-tool", "pin", "a.png", "--pos", "-7", "-8"])
            .expect("贴图文件的负位置");
        match cli.command {
            Some(Command::Pin { pos, .. }) => {
                assert_eq!(pos.as_deref(), Some(&[-7, -8][..]));
            }
            _ => panic!("应解析为 pin 子命令"),
        }
    }

    #[test]
    fn internal_ocr_view_requires_explicit_ephemeral_flag() {
        let cli =
            Cli::try_parse_from(["pin-tool", "__ocr-view", "--file", "pin-user.pinraw"]).unwrap();
        match cli.command {
            Some(Command::InternalOcrView { file, ephemeral }) => {
                assert_eq!(file, std::path::PathBuf::from("pin-user.pinraw"));
                assert!(!ephemeral, "直接调用默认必须保留文件");
            }
            _ => panic!("应解析为内部 OCR 结果窗命令"),
        }

        let cli = Cli::try_parse_from([
            "pin-tool",
            "__ocr-view",
            "--file",
            "pin-temp.pinraw",
            "--ephemeral",
        ])
        .unwrap();
        match cli.command {
            Some(Command::InternalOcrView { ephemeral, .. }) => assert!(ephemeral),
            _ => panic!("应解析为内部 OCR 结果窗命令"),
        }
    }

    #[test]
    fn debug_flags_are_accepted_after_the_subcommand() {
        let cli = Cli::try_parse_from([
            "pin-tool",
            "daemon",
            "--debug",
            "--debug-dump",
            "C:\\temp\\pin-tool-frames",
        ])
        .unwrap();
        assert!(cli.debug);
        assert_eq!(
            cli.debug_dump.as_deref(),
            Some(std::path::Path::new("C:\\temp\\pin-tool-frames"))
        );
    }
}
