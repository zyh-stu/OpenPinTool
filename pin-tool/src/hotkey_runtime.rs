//! 全局热键的运行时状态与重绑决策。
//!
//! 为什么单独成模块（而不是塞进 `daemon/hotkeys`）：这里全是纯逻辑——
//! 状态文件的序列化、配置热键的解析回退、重绑决策、配置文件轮询判定——
//! 守护进程只在拿到结果后去碰 X11 / portal。这样首选项窗口（读取状态）
//! 与守护进程（写状态）共享同一份格式定义，测试也不需要 X server 或 portal。
//!
//! 状态文件位于 `$XDG_RUNTIME_DIR/pin-tool/hotkeys.json`，是「当前实际生效的
//! 热键」的唯一可信来源：Wayland 下最终键位由合成器决定，配置值只是请求。

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::hotkey::{Hotkey, HotkeyError};

/// 热键后端。首选项据此决定是否提示「portal 可能改写键位」。
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    X11,
    Wayland,
    /// GNOME 自定义快捷键（GSD 以 NORMAL|OVERVIEW 注册，应用网格里也生效）。
    #[serde(rename = "gnome-custom")]
    GnomeCustom,
    /// Windows RegisterHotKey。
    Windows,
}

/// 单个动作（截图 / 贴图）的运行时状态。
///
/// `configured` 保留配置里的原始字符串（可能非法），`actual` 是真正注册成功、
/// 或 portal 回报的键位；两者不一致正是需要告诉用户的情况。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct ActionStatus {
    #[serde(default)]
    pub configured: Option<String>,
    #[serde(default)]
    pub actual: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

/// 两个全局热键动作。窗口用它取运行时状态，避免每个调用点自己 match 字段。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    Snip,
    Paste,
    Clipboard,
}

/// 整个状态文件。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct HotkeyStatus {
    pub backend: Backend,
    // 旧/新版本写出的文件可能缺字段：缺什么按默认值读，不能让整份状态变成
    // 「等待上报」，否则用户看不到已注册成功的 actual。
    #[serde(default)]
    pub snip: ActionStatus,
    #[serde(default)]
    pub paste: ActionStatus,
    #[serde(default)]
    pub clipboard: ActionStatus,
    /// Unix 秒。首选项用它显示「最近上报：N 分钟前」，帮助判断状态是否还新鲜。
    ///
    /// 注意：这里**不**用于判断状态是否过旧——守护进程可能刚退出但时间戳还很新，
    /// 是否在运行以 `pin-tool.lock` 的 flock 探测为准。
    #[serde(default)]
    pub updated: u64,
}

impl HotkeyStatus {
    pub fn new(backend: Backend) -> Self {
        Self {
            backend,
            snip: ActionStatus::default(),
            paste: ActionStatus::default(),
            clipboard: ActionStatus::default(),
            updated: now_secs(),
        }
    }

    /// 按动作取状态。首选项与测试共用这个入口，避免各自 match 一遍 snip/paste。
    pub fn action(&self, action: HotkeyAction) -> &ActionStatus {
        match action {
            HotkeyAction::Snip => &self.snip,
            HotkeyAction::Paste => &self.paste,
            HotkeyAction::Clipboard => &self.clipboard,
        }
    }
}

/// 把状态文件的 `updated`（Unix 秒）格式化成中文相对时间。
///
/// 纯函数、显式传入 `now`：测试不能依赖真实时钟，界面也不需要知道时区。
/// 超过一天就按天显示，避免出现「4320 分钟前」这种难读的数字。
pub fn format_updated_age(now: u64, updated: u64) -> String {
    // 系统时钟回拨时 `updated` 可能大于 `now`，按「刚刚」处理而不是报错。
    let age = now.saturating_sub(updated);
    match age {
        0..=4 => "刚刚".to_string(),
        5..=59 => format!("{age} 秒前"),
        60..=3599 => format!("{} 分钟前", age / 60),
        3600..=86399 => format!("{} 小时前", age / 3600),
        _ => format!("{} 天前", age / 86400),
    }
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

/// 状态文件路径（与 `snip-active`、`pins/` 同在运行时目录）。
pub fn status_path() -> PathBuf {
    crate::config::runtime_dir().join("hotkeys.json")
}

/// 原子写状态文件。写失败不该影响热键本身，调用方只记日志。
///
/// 必须走 `fsutil::write_atomic`：首选项随时可能在读这个文件，
/// 直接写会让它读到半个 JSON，从而误判「守护进程没有上报」。
pub fn write_at(path: &Path, status: &HotkeyStatus) -> anyhow::Result<()> {
    let text = serde_json::to_string_pretty(status)?;
    crate::fsutil::write_atomic(path, text.as_bytes())
}

/// 读取状态文件；缺失或损坏都返回 `None`（首选项会显示「等待守护进程上报」）。
///
/// 状态只是展示用的辅助信息，读失败不能让首选项打不开窗口，所以这里
/// 吞掉具体错误而不是返回 `Result`。
pub fn read_at(path: &Path) -> Option<HotkeyStatus> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// 写入标准路径。
pub fn save(status: &HotkeyStatus) -> anyhow::Result<()> {
    write_at(&status_path(), status)
}

/// 读取标准路径：供首选项展示「当前实际」。
pub fn load() -> Option<HotkeyStatus> {
    read_at(&status_path())
}

/// 干净退出时删除状态文件；缺失视为成功。
pub fn remove() {
    let _ = std::fs::remove_file(status_path());
}

/// 启动时使用的三组绑定：配置值非法的那一组按动作退回默认值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub snip: Hotkey,
    pub paste: Hotkey,
    pub clipboard: Hotkey,
    /// 剪贴板历史功能是否开启；关闭时第三个全局动作不注册，也不参与冲突校验。
    pub clipboard_enabled: bool,
    /// 该动作的配置值非法时的说明（已回退），合法时为 `None`。
    pub snip_error: Option<String>,
    pub paste_error: Option<String>,
    pub clipboard_error: Option<String>,
}

/// 每个动作的重绑目标。
///
/// `target: None` 表示「保持当前绑定不动」（配置没变、或旧键仍可用）；
/// `error` 则无论是否重绑都要写进状态，让用户看到配置哪里不对。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionDecision {
    pub target: Option<Hotkey>,
    pub error: Option<String>,
}

/// 旧配置 + 新配置 → 是否需要重绑。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RebindDecision {
    /// 热键字段没变（目录、后端等修改不应触发重绑，否则 Wayland 会反复弹授权框）。
    Unchanged,
    Rebind {
        snip: ActionDecision,
        paste: ActionDecision,
        clipboard: ActionDecision,
    },
}

pub const ACTION_NAMES: [&str; 3] = ["截图", "贴图", "剪贴板历史"];

/// 解析配置里的三个全局热键，非法的按动作退回默认值。
///
/// 守护进程不能因为一个手改坏的配置就完全没有热键：退回默认值继续提供托盘与
/// 快捷键，同时把错误留在状态文件里让首选项展示。任意两个动作指向同一个键时
/// 全部冲突动作退回各自默认键（F1 / F3 / Alt+V 互不相同）。
pub fn resolve(config: &Config) -> Resolved {
    // 剪贴板历史关闭时不绑定第三个全局动作：既不解析它的配置错误，
    // 也不让它和截图/贴图热键产生冲突（关闭状态不应影响前两个动作）。
    let clipboard_enabled = config.clipboard_history_enabled;
    let active = if clipboard_enabled { 3 } else { 2 };
    let raws = [
        config.snip_hotkey.as_str(),
        config.paste_hotkey.as_str(),
        config.clipboard_hotkey.as_str(),
    ];
    let defaults = [SNIP_DEFAULT, PASTE_DEFAULT, CLIPBOARD_DEFAULT];
    let mut keys = [default_hotkey(defaults[0]), default_hotkey(defaults[1]), default_hotkey(defaults[2])];
    let mut errors: [Option<String>; 3] = [None, None, None];
    for (i, raw) in raws.iter().enumerate() {
        match Hotkey::parse(raw) {
            Ok(hotkey) => keys[i] = hotkey,
            Err(err) if i < active => {
                errors[i] = Some(format!(
                    "配置的{}热键「{}」非法：{err}；已改用 {}",
                    ACTION_NAMES[i],
                    raw,
                    keys[i].format()
                ));
            }
            Err(_) => {}
        }
    }
    let mut conflict = [false; 3];
    let mut conflict_note: [Option<String>; 3] = [None, None, None];
    for i in 0..active {
        for j in (i + 1)..active {
            if keys[i] == keys[j] {
                conflict[i] = true;
                conflict[j] = true;
                let note = format!(
                    "配置的{}热键与{}热键冲突（同一个键 {}）",
                    ACTION_NAMES[i],
                    ACTION_NAMES[j],
                    keys[i].format()
                );
                conflict_note[i].get_or_insert_with(|| note.clone());
                conflict_note[j].get_or_insert_with(|| note);
            }
        }
    }
    for i in 0..active {
        if conflict[i] {
            keys[i] = default_hotkey(defaults[i]);
            let note = conflict_note[i].take().unwrap_or_default();
            let message = format!(
                "{note}；{}已改用默认键 {}",
                ACTION_NAMES[i],
                keys[i].format()
            );
            errors[i] = Some(join_note(errors[i].take(), message));
        }
    }
    Resolved {
        snip: keys[0],
        paste: keys[1],
        clipboard: keys[2],
        clipboard_enabled,
        snip_error: errors[0].clone(),
        paste_error: errors[1].clone(),
        clipboard_error: errors[2].clone(),
    }
}

/// 判断新旧配置之间是否需要重绑，并给出每个动作的目标与错误。
///
/// 纯函数：不碰注册器、不读文件，是「只改目录不应触发重绑」这条规则的唯一实现。
pub fn decide_with_actual(
    old: &Config,
    actual: [Option<Hotkey>; 3],
    new: &Config,
) -> RebindDecision {
    let clipboard_toggled = old.clipboard_history_enabled != new.clipboard_history_enabled;
    let clipboard_keys_changed = (old.clipboard_history_enabled || new.clipboard_history_enabled)
        && old.clipboard_hotkey != new.clipboard_hotkey;
    let hotkeys_changed = old.snip_hotkey != new.snip_hotkey
        || old.paste_hotkey != new.paste_hotkey
        || clipboard_keys_changed
        || clipboard_toggled;
    let backend_changed = old.hotkey_backend != new.hotkey_backend;

    if !hotkeys_changed {
        return if backend_changed {
            RebindDecision::Rebind {
                snip: ActionDecision {
                    target: None,
                    error: None,
                },
                paste: ActionDecision {
                    target: None,
                    error: None,
                },
                clipboard: ActionDecision {
                    target: None,
                    error: None,
                },
            }
        } else {
            RebindDecision::Unchanged
        };
    }

    let old_raws = [
        old.snip_hotkey.as_str(),
        old.paste_hotkey.as_str(),
        old.clipboard_hotkey.as_str(),
    ];
    let new_raws = [
        new.snip_hotkey.as_str(),
        new.paste_hotkey.as_str(),
        new.clipboard_hotkey.as_str(),
    ];
    let defaults = [SNIP_DEFAULT, PASTE_DEFAULT, CLIPBOARD_DEFAULT];
    let active = if new.clipboard_history_enabled { 3 } else { 2 };
    let mut old_keys: [Hotkey; 3] = [
        default_hotkey(defaults[0]),
        default_hotkey(defaults[1]),
        default_hotkey(defaults[2]),
    ];
    let mut new_keys: [Hotkey; 3] = [
        default_hotkey(defaults[0]),
        default_hotkey(defaults[1]),
        default_hotkey(defaults[2]),
    ];
    let mut new_errors: [Option<HotkeyError>; 3] = [None, None, None];
    for i in 0..3 {
        let (parsed_old, _) = parse_hotkey(old_raws[i], defaults[i]);
        old_keys[i] = actual[i].unwrap_or(parsed_old);
        let (parsed_new, err) = parse_hotkey(new_raws[i], defaults[i]);
        new_keys[i] = parsed_new;
        if i < active {
            new_errors[i] = err;
        }
    }

    // 跨动作去重：只检查本次真正启用的动作；关闭剪贴板历史时第三个动作
    // 不参与，也不能因为它与 F1/F3 同键而影响截图/贴图。
    let mut duplicated = false;
    for i in 0..active {
        for j in (i + 1)..active {
            if new_keys[i] == new_keys[j] {
                duplicated = true;
            }
        }
    }
    if duplicated {
        let mut decisions = [
            ActionDecision { target: None, error: None },
            ActionDecision { target: None, error: None },
            ActionDecision { target: None, error: None },
        ];
        for i in 0..active {
            if let Some(j) = (0..active).find(|&j| j != i && new_keys[i] == new_keys[j]) {
                decisions[i] = same_key_decision(
                    ACTION_NAMES[i],
                    ACTION_NAMES[j],
                    new_raws[i],
                    new_keys[i],
                    old_keys[i],
                    new_errors[i].take(),
                );
            } else if let Some(err) = new_errors[i].take() {
                decisions[i].error = Some(format!(
                    "配置的{}热键「{}」非法：{err}；保留原绑定 {}",
                    ACTION_NAMES[i],
                    new_raws[i],
                    old_keys[i].format()
                ));
            }
        }
        return RebindDecision::Rebind {
            snip: decisions[0].clone(),
            paste: decisions[1].clone(),
            clipboard: decisions[2].clone(),
        };
    }

    let enabling_clipboard = !old.clipboard_history_enabled && new.clipboard_history_enabled;
    let clipboard_parse_error = if enabling_clipboard {
        new_errors[2].take()
    } else {
        None
    };
    let mut decisions = [
        action_decision(ACTION_NAMES[0], new_raws[0], new_keys[0], new_errors[0].take(), old_keys[0]),
        action_decision(ACTION_NAMES[1], new_raws[1], new_keys[1], new_errors[1].take(), old_keys[1]),
        if active >= 3 {
            action_decision(
                ACTION_NAMES[2],
                new_raws[2],
                new_keys[2],
                if enabling_clipboard { None } else { new_errors[2].take() },
                old_keys[2],
            )
        } else {
            ActionDecision { target: None, error: None }
        },
    ];
    // 从关闭切到开启：此前第三个动作从未绑定，没有旧绑定可「保留」，
    // 按新配置重新建立绑定（非法值回退默认键，与启动时的 resolve 一致）。
    if enabling_clipboard {
        decisions[2] = ActionDecision {
            target: Some(new_keys[2]),
            error: clipboard_parse_error.map(|err| {
                format!(
                    "配置的{}热键「{}」非法：{err}；已改用 {}",
                    ACTION_NAMES[2],
                    new_raws[2],
                    new_keys[2].format()
                )
            }),
        };
    }
    // 最终目标去重（兜底）：某个动作的新键可能正好等于另一个动作仍在生效的旧键。
    let mut changed = [false; 3];
    for i in 0..3 {
        changed[i] = decisions[i].target.is_some();
    }
    let mut finals = [old_keys[0], old_keys[1], old_keys[2]];
    for i in 0..active {
        if let Some(target) = decisions[i].target {
            finals[i] = target;
        }
    }
    for i in 0..active {
        for j in (i + 1)..active {
            if finals[i] == finals[j] && (changed[i] || changed[j]) {
                let conflict = format!(
                    "{}与{}不能使用同一个键 {}；已保持原有绑定",
                    ACTION_NAMES[i],
                    ACTION_NAMES[j],
                    finals[i].format()
                );
                for k in [i, j] {
                    decisions[k].target = None;
                    decisions[k].error = Some(join_note(decisions[k].error.take(), conflict.clone()));
                }
            }
        }
    }
    RebindDecision::Rebind {
        snip: decisions[0].clone(),
        paste: decisions[1].clone(),
        clipboard: decisions[2].clone(),
    }
}

/// 旧的两参数入口（仅测试）：调用方不知道实际绑定时，按配置文本推断。
#[cfg(test)]
pub fn decide(old: &Config, new: &Config) -> RebindDecision {
    decide_with_actual(old, [None, None, None], new)
}

const SNIP_DEFAULT: &str = crate::hotkey::DEFAULT_SNIP_HOTKEY;
const PASTE_DEFAULT: &str = crate::hotkey::DEFAULT_PASTE_HOTKEY;
const CLIPBOARD_DEFAULT: &str = crate::hotkey::DEFAULT_CLIPBOARD_HOTKEY;

/// 解析单个配置值；失败返回默认键与原因。
fn parse_hotkey(raw: &str, default: &str) -> (Hotkey, Option<HotkeyError>) {
    match Hotkey::parse(raw) {
        Ok(hotkey) => (hotkey, None),
        Err(err) => (default_hotkey(default), Some(err)),
    }
}

/// 默认热键一定是合法的；写成一个函数避免三处各复制一次 `expect`。
fn default_hotkey(text: &str) -> Hotkey {
    Hotkey::parse(text).expect("默认热键必须是合法组合键")
}

/// 把新旧两条错误拼起来：配置解析错误排在冲突说明前面，用户先看到根因。
fn join_note(existing: Option<String>, note: String) -> String {
    match existing {
        Some(existing) => format!("{existing}；{note}"),
        None => note,
    }
}

/// 两个动作最终指向同一个键时，单个动作的决策：不重绑，保留旧绑定并报冲突。
fn same_key_decision(
    action: &str,
    other: &str,
    raw: &str,
    key: Hotkey,
    current: Hotkey,
    parse_error: Option<HotkeyError>,
) -> ActionDecision {
    let conflict = format!(
        "{action}与{other}不能使用同一个键 {}；{action}保留原绑定 {}",
        key.format(),
        current.format()
    );
    let error = match parse_error {
        Some(err) => format!("配置的{action}热键「{raw}」非法：{err}；{conflict}"),
        None => conflict,
    };
    ActionDecision {
        target: None,
        error: Some(error),
    }
}

fn action_decision(
    action: &str,
    raw: &str,
    new: Hotkey,
    parse_error: Option<HotkeyError>,
    current: Hotkey,
) -> ActionDecision {
    // 非法配置绝不能先拆掉现有绑定：用户手改错一个键，不应该连热键一起失去。
    if let Some(err) = parse_error {
        return ActionDecision {
            target: None,
            error: Some(format!(
                "配置的{action}热键「{raw}」非法：{err}；保留原绑定 {}",
                current.format()
            )),
        };
    }
    if new == current {
        // 规范化后是同一个键（例如只改了大小写）：只刷新状态里的配置值，
        // 不重新 grab，避免 Wayland 无谓地重新弹一次授权框。
        ActionDecision {
            target: None,
            error: None,
        }
    } else {
        ActionDecision {
            target: Some(new),
            error: None,
        }
    }
}

/// `config.json` 的元数据指纹：只有它变了才值得读文件、解析 JSON。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fingerprint {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(Fingerprint {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

/// 守护进程的配置轮询状态。
///
/// 为什么不直接比较文件内容：`config.json` 每秒读一次也不算贵，但守护进程
/// 每轮都解析 JSON 会把「配置损坏」告警刷进日志；先用元数据挡住绝大多数轮询，
/// 只有文件真的被动过才解析，并且只看宿主需要热更新的字段（热键、后端与
/// 剪贴板历史开关）。
pub struct WatchState {
    path: PathBuf,
    fingerprint: Option<Fingerprint>,
    snip_hotkey: String,
    paste_hotkey: String,
    clipboard_hotkey: String,
    hotkey_backend: String,
    clipboard_history_enabled: bool,
}

impl WatchState {
    /// 以「守护进程启动时生效的配置」为基线。
    ///
    /// 指纹故意留空：`config` 是在别处读出来的，若在它与 `new()` 之间用户保存了
    /// 配置，直接记录当前指纹会把这次修改当成“已见过”，之后永远不再发现。
    /// 空指纹让第一次轮询强制读一次文件并按字段比较。
    pub fn new(config: &Config, path: PathBuf) -> Self {
        Self {
            fingerprint: None,
            path,
            snip_hotkey: config.snip_hotkey.clone(),
            paste_hotkey: config.paste_hotkey.clone(),
            clipboard_hotkey: config.clipboard_hotkey.clone(),
            hotkey_backend: config.hotkey_backend.clone(),
            clipboard_history_enabled: config.clipboard_history_enabled,
        }
    }

    /// 轮询一次；返回 `true` 表示热键、后端或剪贴板历史开关真的变了，
    /// 需要通知守护进程主循环应用新配置。
    ///
    /// 目录等其他字段变化、配置损坏、文件消失都返回 `false`：
    /// 守护进程保留当前绑定与监听状态，等待用户修好配置。
    pub fn poll(&mut self) -> bool {
        let current = fingerprint(&self.path);
        if current == self.fingerprint {
            return false;
        }
        // 解析成功后才提交指纹：文件正在被写/暂时损坏时不能把这次变化“吃掉”，
        // 否则一次瞬时读失败就会永久漏掉一次热键修改。
        let Some(config) = read_config(&self.path) else {
            return false;
        };
        self.fingerprint = current;
        if config.snip_hotkey == self.snip_hotkey
            && config.paste_hotkey == self.paste_hotkey
            && config.clipboard_hotkey == self.clipboard_hotkey
            && config.hotkey_backend == self.hotkey_backend
            && config.clipboard_history_enabled == self.clipboard_history_enabled
        {
            return false;
        }
        self.snip_hotkey = config.snip_hotkey;
        self.paste_hotkey = config.paste_hotkey;
        self.clipboard_hotkey = config.clipboard_hotkey;
        self.hotkey_backend = config.hotkey_backend;
        self.clipboard_history_enabled = config.clipboard_history_enabled;
        true
    }
}

/// 只读解析，绝不触发迁移/补写：轮询线程不能因为用户删了配置就写文件。
pub(crate) fn read_config(path: &Path) -> Option<Config> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::hotkey::Hotkey;

    #[test]
    fn updated_age_is_formatted_for_the_preferences_window() {
        let now = 1_700_000_000;
        // 时钟回拨不能算出负数或 panic。
        assert_eq!(format_updated_age(now, now + 30), "刚刚");
        for (age, expected) in [
            (0, "刚刚"),
            (4, "刚刚"),
            (5, "5 秒前"),
            (59, "59 秒前"),
            (60, "1 分钟前"),
            (125, "2 分钟前"),
            (3_599, "59 分钟前"),
            (3_600, "1 小时前"),
            (90_000, "1 天前"),
        ] {
            assert_eq!(format_updated_age(now, now - age), expected, "age={age}");
        }
    }

    #[test]
    fn action_lookup_matches_the_snip_and_paste_slots() {
        let status = HotkeyStatus {
            backend: Backend::X11,
            snip: ActionStatus {
                configured: Some("F1".into()),
                actual: Some("F1".into()),
                error: None,
            },
            paste: ActionStatus::default(),
            clipboard: ActionStatus::default(),
            updated: 0,
        };
        assert_eq!(
            status.action(HotkeyAction::Snip).actual.as_deref(),
            Some("F1")
        );
        assert_eq!(status.action(HotkeyAction::Paste).actual, None);
    }

    #[test]
    fn status_round_trips_through_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pin-tool/hotkeys.json");
        let status = HotkeyStatus {
            backend: Backend::Wayland,
            snip: ActionStatus {
                configured: Some("Ctrl+Shift+S".into()),
                actual: Some("CTRL+SHIFT+s".into()),
                error: None,
            },
            paste: ActionStatus {
                configured: Some("F3".into()),
                actual: None,
                error: Some("绑定失败".into()),
            },
            clipboard: ActionStatus::default(),
            updated: 1_700_000_000,
        };

        write_at(&path, &status).unwrap();

        assert_eq!(read_at(&path), Some(status.clone()));
        // 父目录由原子写创建；内容必须是合法 JSON，字段名稳定。
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["backend"], "wayland");
        assert_eq!(value["snip"]["actual"], "CTRL+SHIFT+s");
        assert_eq!(value["snip"]["error"], serde_json::Value::Null);
        assert_eq!(value["updated"], 1_700_000_000);
    }

    #[test]
    fn gnome_custom_backend_serializes_with_a_stable_name() {
        let status = HotkeyStatus::new(Backend::GnomeCustom);
        let text = serde_json::to_string(&status).unwrap();
        assert!(text.contains("\"gnome-custom\""), "{text}");
        let parsed: HotkeyStatus = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed.backend, Backend::GnomeCustom);
    }

    #[test]
    fn absent_error_fields_parse_as_none() {
        // 状态文件是跨进程、跨版本的接口：旧文件可能没有 error/actual 字段，
        // 缺省必须解析成 None，而不是让首选项整份状态读取失败。
        let json = r#"{
            "backend": "x11",
            "snip": {"configured": "F1", "actual": "F1"},
            "paste": {"configured": "F3"},
            "updated": 1
        }"#;
        let status: HotkeyStatus = serde_json::from_str(json).unwrap();
        assert_eq!(status.backend, Backend::X11);
        assert_eq!(status.snip.error, None);
        assert_eq!(status.paste.actual, None);
        assert_eq!(status.paste.error, None);
    }

    #[test]
    fn missing_or_corrupt_status_file_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hotkeys.json");
        assert_eq!(read_at(&path), None);

        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(read_at(&path), None);
    }

    fn hotkey(text: &str) -> Hotkey {
        Hotkey::parse(text).unwrap_or_else(|err| panic!("{text}: {err}"))
    }

    #[test]
    fn valid_custom_hotkeys_resolve_without_errors() {
        let config = Config {
            snip_hotkey: "ctrl+shift+f9".into(),
            paste_hotkey: "Alt+F3".into(),
            ..Default::default()
        };

        let resolved = resolve(&config);

        // 解析后按规范形式绑定，大小写差异不应被当成另一个键。
        assert_eq!(resolved.snip.format(), "Ctrl+Shift+F9");
        assert_eq!(resolved.paste.format(), "Alt+F3");
        assert_eq!(resolved.snip_error, None);
        assert_eq!(resolved.paste_error, None);
    }

    #[test]
    fn invalid_hotkey_falls_back_per_action_and_keeps_the_other() {
        let config = Config {
            snip_hotkey: "Ctrl+多媒体键".into(),
            paste_hotkey: "Alt+F3".into(),
            ..Default::default()
        };

        let resolved = resolve(&config);

        // 只有坏掉的那个动作回退，另一个用户设置必须原样保留。
        assert_eq!(resolved.snip.format(), "F1");
        assert_eq!(resolved.paste.format(), "Alt+F3");
        let error = resolved.snip_error.expect("非法配置必须留下错误");
        assert!(error.contains("截图"), "错误要说明是哪个动作: {error}");
        assert!(error.contains("F1"), "错误要说明回退到了什么: {error}");
        assert_eq!(resolved.paste_error, None);
    }

    #[test]
    fn changed_backend_requests_a_rebind_without_changing_hotkeys() {
        let old = Config::default();
        let new = Config {
            hotkey_backend: "portal".into(),
            ..old.clone()
        };
        assert_eq!(
            decide(&old, &new),
            RebindDecision::Rebind {
                snip: ActionDecision {
                    target: None,
                    error: None,
                },
                paste: ActionDecision {
                    target: None,
                    error: None,
                },
                clipboard: ActionDecision {
                    target: None,
                    error: None,
                },
            }
        );
    }

    #[test]
    fn unrelated_config_changes_do_not_rebind() {
        let old = Config::default();
        let mut new = old.clone();
        new.quick_save_dir = "/tmp/another".into();
        new.history_dir = "/tmp/history".into();
        new.pin_backend = "x11".into();
        new.max_closed_images = 7;
        new.autostart = true;

        assert_eq!(decide(&old, &new), RebindDecision::Unchanged);
    }

    #[test]
    fn changed_hotkey_rebinds_only_that_action() {
        let old = Config::default();
        let new = Config {
            snip_hotkey: "Ctrl+Shift+S".into(),
            ..old.clone()
        };

        assert_eq!(
            decide(&old, &new),
            RebindDecision::Rebind {
                snip: ActionDecision {
                    target: Some(hotkey("Ctrl+Shift+S")),
                    error: None,
                },
                paste: ActionDecision {
                    target: None,
                    error: None,
                },
                clipboard: ActionDecision {
                    target: None,
                    error: None,
                },
            }
        );
    }

    #[test]
    fn invalid_rebound_hotkey_keeps_the_old_binding_with_an_error() {
        let old = Config {
            snip_hotkey: "Ctrl+Shift+F9".into(),
            ..Default::default()
        };
        let new = Config {
            snip_hotkey: "Ctrl+多媒体键".into(),
            ..old.clone()
        };

        let RebindDecision::Rebind { snip, paste, clipboard: _ } = decide(&old, &new) else {
            panic!("热键字段变了就必须进入重绑分支");
        };

        // 关键：不把旧的有效绑定拆掉，否则用户改错一个键就失去热键。
        assert_eq!(snip.target, None);
        let error = snip.error.expect("非法配置必须留下错误");
        assert!(
            error.contains("Ctrl+Shift+F9"),
            "错误要说明保留了旧键: {error}"
        );
        assert_eq!(
            paste,
            ActionDecision {
                target: None,
                error: None
            }
        );
    }

    #[test]
    fn fixing_a_previously_invalid_hotkey_clears_the_error_without_a_rebind() {
        // 守护进程启动时配置非法、已回退 F1；用户把配置改回 F1。
        // 绑定本来就是 F1，不应为了同一个键重新 grab / 重新弹 portal。
        let old = Config {
            snip_hotkey: "Ctrl+多媒体键".into(),
            ..Default::default()
        };
        let new = Config::default();

        let RebindDecision::Rebind { snip, paste, clipboard: _ } = decide(&old, &new) else {
            panic!("配置字符串变了，状态需要刷新");
        };

        assert_eq!(
            snip,
            ActionDecision {
                target: None,
                error: None
            }
        );
        assert_eq!(
            paste,
            ActionDecision {
                target: None,
                error: None
            }
        );
    }

    #[test]
    fn case_only_change_does_not_rebind() {
        let old = Config {
            snip_hotkey: "f1".into(),
            ..Default::default()
        };
        let new = Config {
            snip_hotkey: "F1".into(),
            ..old.clone()
        };

        let RebindDecision::Rebind { snip, .. } = decide(&old, &new) else {
            panic!("字符串变了，状态里的 configured 需要更新");
        };
        assert_eq!(snip.target, None);
        assert_eq!(snip.error, None);
    }

    #[test]
    fn resolve_reports_a_cross_action_conflict_per_action() {
        // 大小写不同但规范化后是同一个键，也必须按冲突处理。
        let config = Config {
            snip_hotkey: "F5".into(),
            paste_hotkey: "f5".into(),
            ..Default::default()
        };

        let resolved = resolve(&config);

        // 两条都不能用 F5：各自退回默认键，且 GSD/X11 不会写出同一个 accelerator。
        assert_eq!(resolved.snip.format(), "F1");
        assert_eq!(resolved.paste.format(), "F3");
        let snip_error = resolved.snip_error.expect("截图必须报告冲突");
        let paste_error = resolved.paste_error.expect("贴图必须报告冲突");
        assert!(
            snip_error.contains("截图") && snip_error.contains("同一个键 F5"),
            "{snip_error}"
        );
        assert!(
            paste_error.contains("贴图") && paste_error.contains("同一个键 F5"),
            "{paste_error}"
        );
    }

    #[test]
    fn resolve_detects_a_conflict_created_by_an_invalid_fallback() {
        // 截图配置非法 → 回退 F1；贴图显式配成 F1：两者最终仍撞在同一个键上，
        // 必须继续按冲突处理，不能因为「一个是回退来的」就两条都绑 F1。
        let config = Config {
            snip_hotkey: "Ctrl+多媒体键".into(),
            paste_hotkey: "F1".into(),
            ..Default::default()
        };

        let resolved = resolve(&config);

        assert_eq!(resolved.snip.format(), "F1");
        assert_eq!(resolved.paste.format(), "F3");
        let snip_error = resolved.snip_error.expect("非法配置原因不能丢");
        assert!(snip_error.contains("非法"), "{snip_error}");
        assert!(snip_error.contains("同一个键 F1"), "{snip_error}");
        let paste_error = resolved.paste_error.expect("回退造成的冲突也要报告");
        assert!(paste_error.contains("同一个键 F1"), "{paste_error}");
    }

    #[test]
    fn decide_rejects_two_actions_bound_to_the_same_key() {
        let old = Config::default();
        let new = Config {
            snip_hotkey: "Ctrl+Shift+S".into(),
            paste_hotkey: "shift+ctrl+s".into(),
            ..old.clone()
        };

        let RebindDecision::Rebind { snip, paste, clipboard: _ } = decide(&old, &new) else {
            panic!("热键字段变了就必须进入重绑分支");
        };

        // 不挑一个动作重绑：两个都保留旧绑定，并各写一条按动作定位的冲突说明。
        assert_eq!(snip.target, None);
        assert_eq!(paste.target, None);
        let snip_error = snip.error.expect("截图必须报告冲突");
        let paste_error = paste.error.expect("贴图必须报告冲突");
        assert!(
            snip_error.contains("截图") && snip_error.contains("Ctrl+Shift+S"),
            "{snip_error}"
        );
        assert!(
            snip_error.contains("保留原绑定 F1"),
            "冲突时必须保留旧键: {snip_error}"
        );
        assert!(
            paste_error.contains("贴图") && paste_error.contains("保留原绑定 F3"),
            "{paste_error}"
        );
    }

    #[test]
    fn decide_detects_a_conflict_when_only_one_action_moves_onto_the_other() {
        // 只把截图改成贴图正在用的 F3：也必须挡住，不能两个都绑 F3。
        let old = Config::default();
        let new = Config {
            snip_hotkey: "F3".into(),
            ..old.clone()
        };

        let RebindDecision::Rebind { snip, paste, clipboard: _ } = decide(&old, &new) else {
            panic!("热键字段变了就必须进入重绑分支");
        };

        assert_eq!(snip.target, None);
        assert_eq!(paste.target, None);
        assert_eq!(
            snip.error.as_deref().map(|error| error.contains("F3")),
            Some(true)
        );
        assert_eq!(
            paste.error.as_deref().map(|error| error.contains("F3")),
            Some(true)
        );
    }

    #[test]
    fn decide_uses_actual_binding_when_config_text_is_stale() {
        // 启动时 F5/F5 冲突，实际回退成 F1/F3；用户随后把截图改成 F3。
        let old = Config {
            snip_hotkey: "F5".into(),
            paste_hotkey: "F5".into(),
            ..Default::default()
        };
        let new = Config {
            snip_hotkey: "F3".into(),
            ..old.clone()
        };
        let actual = [
            Some(Hotkey::parse("F1").unwrap()),
            Some(Hotkey::parse("F3").unwrap()),
            Some(Hotkey::parse("Alt+V").unwrap()),
        ];

        let RebindDecision::Rebind { snip, paste, clipboard: _ } = decide_with_actual(&old, actual, &new) else {
            panic!("热键字段变了就必须进入重绑分支");
        };

        // 贴图的配置值 F5 与实际 F3 不同，必须一起重绑到 F5：
        // 否则会出现「截图 F3 + 贴图仍是 F3」的双绑定。
        assert_eq!(snip.target.map(|key| key.format()), Some("F3".to_string()));
        assert_eq!(paste.target.map(|key| key.format()), Some("F5".to_string()));
        assert!(snip.error.is_none());
        assert!(paste.error.is_none());
    }

    #[test]
    fn final_targets_never_collide_when_the_other_action_keeps_its_binding() {
        // 实际绑定是 F1/F5；截图改成 F5，贴图的新配置值非法（保留实际 F5）。
        let old = Config {
            snip_hotkey: "F1".into(),
            paste_hotkey: "F5".into(),
            ..Default::default()
        };
        let new = Config {
            snip_hotkey: "F5".into(),
            paste_hotkey: "Ctrl+多媒体键".into(),
            ..old.clone()
        };
        let actual = [
            Some(Hotkey::parse("F1").unwrap()),
            Some(Hotkey::parse("F5").unwrap()),
            Some(Hotkey::parse("Alt+V").unwrap()),
        ];

        let RebindDecision::Rebind { snip, paste, clipboard: _ } = decide_with_actual(&old, actual, &new) else {
            panic!("热键字段变了就必须进入重绑分支");
        };

        // 最终两个 target 会撞在 F5：都不重绑，各写一条冲突说明。
        assert_eq!(snip.target, None);
        assert_eq!(paste.target, None);
        assert!(snip.error.unwrap().contains("F5"));
        assert!(paste.error.unwrap().contains("F5"));
    }

    #[test]
    fn distinct_hotkeys_rebind_normally() {
        let old = Config::default();
        let new = Config {
            snip_hotkey: "Ctrl+Shift+S".into(),
            paste_hotkey: "Alt+F3".into(),
            ..old.clone()
        };

        let RebindDecision::Rebind { snip, paste, clipboard: _ } = decide(&old, &new) else {
            panic!("热键字段变了就必须进入重绑分支");
        };

        assert_eq!(snip.target, Some(hotkey("Ctrl+Shift+S")));
        assert_eq!(snip.error, None);
        assert_eq!(paste.target, Some(hotkey("Alt+F3")));
        assert_eq!(paste.error, None);
    }

    #[test]
    fn clipboard_defaults_to_alt_v_and_rebinds_independently() {
        let old = Config {
            clipboard_history_enabled: true,
            ..Default::default()
        };
        let resolved = resolve(&old);
        assert!(resolved.clipboard_enabled);
        assert_eq!(resolved.clipboard.format(), "Alt+V");
        assert_eq!(resolved.clipboard_error, None);

        let new = Config {
            clipboard_hotkey: "Ctrl+Alt+V".into(),
            ..old.clone()
        };
        let RebindDecision::Rebind { snip, paste, clipboard } = decide(&old, &new) else {
            panic!("剪贴板历史热键变化必须进入重绑分支");
        };
        assert_eq!(snip.target, None);
        assert_eq!(paste.target, None);
        assert_eq!(clipboard.target, Some(hotkey("Ctrl+Alt+V")));
    }

    #[test]
    fn clipboard_hotkey_conflicts_with_existing_actions_are_reported() {
        let config = Config {
            clipboard_history_enabled: true,
            clipboard_hotkey: "F1".into(),
            ..Default::default()
        };
        let resolved = resolve(&config);
        assert_eq!(resolved.snip.format(), "F1");
        assert_eq!(resolved.clipboard.format(), "Alt+V");
        assert!(resolved.clipboard_error.is_some());
        assert!(resolved.snip_error.is_some());
    }

    #[test]
    fn disabled_clipboard_ignores_its_hotkey_errors_and_conflicts() {
        let config = Config {
            clipboard_history_enabled: false,
            clipboard_hotkey: "F1".into(),
            snip_hotkey: "F1".into(),
            ..Default::default()
        };
        let resolved = resolve(&config);
        assert!(!resolved.clipboard_enabled);
        assert_eq!(resolved.snip.format(), "F1");
        assert_eq!(resolved.snip_error, None);
        assert_eq!(resolved.clipboard_error, None);

        let invalid = Config {
            clipboard_history_enabled: false,
            clipboard_hotkey: "Ctrl+多媒体键".into(),
            ..Default::default()
        };
        let resolved = resolve(&invalid);
        assert_eq!(resolved.clipboard_error, None);
        assert_eq!(resolved.snip_error, None);
        assert_eq!(resolved.paste_error, None);
    }

    #[test]
    fn toggling_clipboard_history_binds_and_unbinds_the_third_action() {
        let disabled = Config::default();
        let enabled = Config {
            clipboard_history_enabled: true,
            ..disabled.clone()
        };
        // 从关闭切到开启：此前没有实际绑定，必须按新配置建立 Alt+V。
        let RebindDecision::Rebind { snip, paste, clipboard } = decide(&disabled, &enabled) else {
            panic!("打开剪贴板开关必须触发重绑");
        };
        assert_eq!(snip.target, None);
        assert_eq!(paste.target, None);
        assert_eq!(clipboard.target, Some(hotkey("Alt+V")));
        assert_eq!(clipboard.error, None);

        // 从开启切到关闭：第三个动作不再有目标（后端据配置注销它）。
        let RebindDecision::Rebind { snip, paste, clipboard } = decide(&enabled, &disabled) else {
            panic!("关闭剪贴板开关必须触发重绑");
        };
        assert_eq!(snip.target, None);
        assert_eq!(paste.target, None);
        assert_eq!(clipboard.target, None);
        assert_eq!(clipboard.error, None);

        // 两次都关闭时改剪贴板热键不应无谓重绑；开启后仍按新键绑定。
        let disabled_edited = Config {
            clipboard_hotkey: "Ctrl+Alt+V".into(),
            ..disabled.clone()
        };
        assert_eq!(decide(&disabled, &disabled_edited), RebindDecision::Unchanged);
        let enabled_edited = Config {
            clipboard_history_enabled: true,
            ..disabled_edited
        };
        let RebindDecision::Rebind { clipboard, .. } = decide(&disabled, &enabled_edited) else {
            panic!("打开开关必须绑定新的剪贴板热键");
        };
        assert_eq!(clipboard.target, Some(hotkey("Ctrl+Alt+V")));
    }

    /// 写配置并显式设置 mtime：不同文件系统的 mtime 精度不同，    /// 写配置并显式设置 mtime：不同文件系统的 mtime 精度不同，
    /// 测试不能依赖「两次写一定落在不同时间戳」。
    fn write_config_at(path: &Path, config: &Config, modified_secs: u64) {
        let text = serde_json::to_string_pretty(config).unwrap();
        std::fs::write(path, text).unwrap();
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(modified_secs))
            .unwrap();
    }

    #[test]
    fn watcher_detects_a_backend_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let base = Config::default();
        write_config_at(&path, &base, 1_000);

        let mut watch = WatchState::new(&base, path.clone());
        assert!(!watch.poll());

        let changed = Config {
            hotkey_backend: "portal".into(),
            ..base.clone()
        };
        write_config_at(&path, &changed, 1_001);
        assert!(watch.poll(), "后端变化也要触发控制器重建");
        assert!(!watch.poll(), "同一次变化只能触发一次");
    }

    #[test]
    fn watcher_detects_a_hotkey_change_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let base = Config::default();
        write_config_at(&path, &base, 1_000);

        let mut watch = WatchState::new(&base, path.clone());
        assert!(!watch.poll(), "基线轮询不应报告变化");

        let changed = Config {
            snip_hotkey: "F5".into(),
            ..base.clone()
        };
        write_config_at(&path, &changed, 1_001);
        assert!(watch.poll(), "热键变化必须触发重绑");
        assert!(!watch.poll(), "同一次变化只能触发一次");
    }

    #[test]
    fn watcher_detects_clipboard_history_toggle_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let base = Config::default();
        write_config_at(&path, &base, 1_000);

        let mut watch = WatchState::new(&base, path.clone());
        assert!(!watch.poll());

        let changed = Config {
            clipboard_history_enabled: true,
            ..base.clone()
        };
        write_config_at(&path, &changed, 1_001);
        assert!(watch.poll(), "剪贴板历史开关变化必须通知守护进程");
        assert!(!watch.poll(), "同一次开关变化只能触发一次");
    }

    #[test]
    fn watcher_ignores_unrelated_config_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let base = Config::default();
        write_config_at(&path, &base, 1_000);
        let mut watch = WatchState::new(&base, path.clone());

        let changed = Config {
            quick_save_dir: "/tmp/elsewhere".into(),
            pin_backend: "x11".into(),
            max_closed_images: 9,
            ..base.clone()
        };
        write_config_at(&path, &changed, 1_001);

        assert!(
            !watch.poll(),
            "只改目录/后端不应重绑（Wayland 会反复弹授权框）"
        );
    }

    #[test]
    fn watcher_tolerates_corrupt_config_without_touching_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let base = Config::default();
        write_config_at(&path, &base, 1_000);
        let mut watch = WatchState::new(&base, path.clone());

        std::fs::write(&path, b"{ \"snip_hotkey\": ").unwrap();
        assert!(!watch.poll());

        // 轮询是只读的：坏文件必须留给用户/首选项修复，不能被守护进程重写。
        assert_eq!(std::fs::read(&path).unwrap(), b"{ \"snip_hotkey\": ");
    }
}
