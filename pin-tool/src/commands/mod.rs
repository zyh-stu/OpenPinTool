//! 子命令实现：每个文件只负责一条命令的编排（抓屏、输出、历史等）。

use anyhow::Result;

pub(crate) mod capture;
pub(crate) mod clipboard;
pub(crate) mod history;
pub(crate) mod images;
pub(crate) mod ocr;
pub(crate) mod paste;
pub(crate) mod pin;
pub(crate) mod snip;

/// `config` 子命令：打印配置路径与当前值。
///
/// 凭据会打码：这条命令常被贴进终端日志/issues，明文密钥不该出现在那里。
pub(crate) fn print_config() -> Result<()> {
    let path = crate::config::config_path();
    let cfg = crate::config::load();
    println!("config: {}", path.display());
    let value = redacted_config_json(serde_json::to_value(&cfg)?);
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

/// 把配置 JSON 里的凭据替换成打码形式。
///
/// 两个字段都要处理：OCR Key 之外，`screencast_restore_token` 是 Wayland
/// 免提示抓屏的凭据，泄露后别人可以直接读屏（复核 CFG-6）。
/// 空字符串保持空字符串（「未配置」本身不是秘密），`null` 保持 `null`
/// （区分「从未使用」与「用空值清掉」）。
///
/// 抽成独立函数是为了能在单测里断言内容：`print_config` 直接写 stdout，
/// 单测抓不到它输出了什么。
pub(crate) fn redacted_config_json(mut value: serde_json::Value) -> serde_json::Value {
    for key in ["ocr_api_key", "screencast_restore_token"] {
        let Some(slot) = value.get_mut(key) else {
            continue;
        };
        if let Some(text) = slot.as_str() {
            *slot = serde_json::Value::String(crate::config::mask_api_key(text));
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn config_output_masks_both_credential_fields() {
        let config = Config {
            ocr_api_key: "ocr-demo-key-abcdefgh".into(),
            screencast_restore_token: Some("portal-demo-token-wxyz".into()),
            ..Default::default()
        };

        let value = redacted_config_json(serde_json::to_value(&config).unwrap());

        assert_eq!(value["ocr_api_key"], "ocr-****efgh");
        assert_eq!(
            value["screencast_restore_token"], "port****wxyz",
            "抓屏令牌泄露后别人可以直接读屏，必须和 API Key 一样打码"
        );
    }

    #[test]
    fn config_output_keeps_empty_credentials_empty() {
        let config = Config {
            ocr_api_key: String::new(),
            screencast_restore_token: None,
            ..Default::default()
        };

        let value = redacted_config_json(serde_json::to_value(&config).unwrap());

        assert_eq!(value["ocr_api_key"], "", "未配置的 Key 保持空字符串");
        assert!(
            value["screencast_restore_token"].is_null(),
            "从未使用过的令牌保持 null，不与空字符串混淆"
        );
    }
}
