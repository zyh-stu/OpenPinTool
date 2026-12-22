//! 守护进程命令通道的共享协议。
//!
//! 只接受固定白名单动作；Linux 用 Unix socket（文本行），Windows 直接把动作名
//! 映射到本地命名事件（每个动作一个 auto-reset event），
//! 两端共用同一套 `Request` 白名单，避免出现「能发、不能发」的行为差异。
//! `raise` / `pin` 会在 07 号票加入，本票先保持 `snip` / `paste`。

use super::Command;

/// 允许从外部通道触发的动作。故意与 `Command` 分开：通道不暴露退出、
/// 首选项等能力，只允许触发截图/贴图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    Snip,
    Paste,
    ClipboardHistory,
}

impl Request {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Snip => "snip",
            Self::Paste => "paste",
            Self::ClipboardHistory => "clipboard",
        }
    }

    /// 解析一条请求；首尾空白允许，但一次只能有一个动作。
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "snip" => Some(Self::Snip),
            "paste" => Some(Self::Paste),
            "clipboard" => Some(Self::ClipboardHistory),
            _ => None,
        }
    }

    pub(crate) fn command(self) -> Command {
        match self {
            Self::Snip => Command::Snip,
            Self::Paste => Command::Paste,
            Self::ClipboardHistory => Command::ClipboardHistory,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_the_two_documented_actions() {
        assert_eq!(Request::parse("snip\n"), Some(Request::Snip));
        assert_eq!(Request::parse(" paste \r\n"), Some(Request::Paste));
        assert_eq!(Request::parse("quit"), None);
        assert_eq!(Request::parse("snip\npaste"), None);
        assert_eq!(Request::parse(""), None);
    }

    #[test]
    fn round_trips_through_the_wire_format() {
        for request in [Request::Snip, Request::Paste, Request::ClipboardHistory] {
            assert_eq!(Request::parse(request.as_str()), Some(request));
        }
    }
}
