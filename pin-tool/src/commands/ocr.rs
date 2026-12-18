//! `ocr` 子命令：不带界面地识别一张图片，结果打到 stdout。
//!
//! 存在的意义有两个：
//! - 没有 GUI 的环境（SSH、CI、Xvfb 之外的会话）也能验证 key 与网络；
//! - 回归时能直接断言文字，而不必手工点窗口。
//!
//! 与界面入口共用 [`crate::ocr::recognize`]，因此排队/重试/超时完全一致。
//! 退出码见 `.scratch/ocr/spec.md` §8（0 成功 / 2 无 key / 3 网络或 HTTP / 4 无文字 / 5 排队超时）。

use anyhow::{Context, Result};
use std::path::PathBuf;

pub(crate) fn run(file: PathBuf) -> Result<()> {
    let image = crate::fsutil::load_pin_image(&file)
        .with_context(|| format!("无法读取图片 {}", file.display()))?;
    let config = crate::config::load();
    let settings = crate::ocr::settings(&config);

    // 阶段进度走 stderr，stdout 只留识别正文，方便 `pin-tool ocr a.png > a.txt`。
    let mut last = String::new();
    let outcome = crate::ocr::recognize(&image, &settings, &mut |stage| {
        let label = stage.label();
        if label != last {
            eprintln!("pin-tool: {label}");
            last = label;
        }
    });

    match outcome {
        Ok(outcome) => {
            println!("{}", outcome.text);
            Ok(())
        }
        Err(err) => {
            eprintln!("pin-tool: {err}");
            // 退出码是脚本契约的一部分：必须绕过 entry() 的统一 1。
            std::process::exit(err.exit_code());
        }
    }
}
