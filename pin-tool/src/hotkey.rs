//! 热键的纯数据模型：解析、规范化、校验与 portal trigger 生成。
//!
//! 为什么单独成模块：首选项窗口（录制/手输）、截图界面内快捷键与守护进程
//! （X11 键码注册、Wayland portal）必须共享同一套键名与校验规则；否则界面认为
//! 合法的组合键要到运行时才失败。除把 egui 的按键事件翻译成模型值外，本模块
//! 不依赖窗口、不注册任何热键、不读写文件，供 UI 与 daemon 复用并便于测试。

use std::fmt;

/// 配置里的默认热键：截图 F1、贴图 F3（沿用项目约定）。
pub const DEFAULT_SNIP_HOTKEY: &str = "F1";
pub const DEFAULT_PASTE_HOTKEY: &str = "F3";
pub const DEFAULT_CLIPBOARD_HOTKEY: &str = "Alt+V";
/// 截图界面内「快速保存并复制路径」的默认快捷键（不是全局热键）。
pub const DEFAULT_QUICK_SAVE_PATH_HOTKEY: &str = "Ctrl+B";

/// 支持集合中的非修饰键。
///
/// 刻意用枚举而不是自由字符串：键名只在这里定义一次，格式化、portal 名称
/// 与 daemon 的 X11 键码映射都能穷举匹配，新增键时编译器会提醒补全映射。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Key {
    /// A–Z，保存时统一大写。
    Letter(char),
    /// 0–9。
    Digit(u8),
    /// F1–F24。
    Function(u8),
    PrintScreen,
    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    Space,
    Tab,
}

impl Key {
    /// 解析一个键名（非修饰键）。
    ///
    /// 键名大小写不敏感；字母/数字只接受单个 ASCII 字符，
    /// 其余不在支持集合里的名字都报“暂不支持”，不做静默改写。
    pub fn parse(text: &str) -> Result<Self, HotkeyError> {
        let trimmed = text.trim();
        let upper = trimmed.to_ascii_uppercase();
        // 只接受 `Key::name` 产出的规范拼写（大小写不敏感）。刻意不保留
        // `PRINT` / `PAGE_UP` / `ARROWUP` 之类的别名：配置文件、界面与 portal
        // 回读必须使用同一种写法，否则同一个键会被当成两个不同的组合键。
        let key = match upper.as_str() {
            "PRINTSCREEN" => Self::PrintScreen,
            "INSERT" => Self::Insert,
            "DELETE" => Self::Delete,
            "HOME" => Self::Home,
            "END" => Self::End,
            "PAGEUP" => Self::PageUp,
            "PAGEDOWN" => Self::PageDown,
            "UP" => Self::Up,
            "DOWN" => Self::Down,
            "LEFT" => Self::Left,
            "RIGHT" => Self::Right,
            "SPACE" => Self::Space,
            "TAB" => Self::Tab,
            _ => {
                // F1–F24：先按功能键解析，避免把 "F0"/"F25" 当成字母 F + 数字。
                if let Some(number) = upper
                    .strip_prefix('F')
                    .and_then(|rest| rest.parse::<u8>().ok())
                {
                    if (1..=24).contains(&number) {
                        return Ok(Self::Function(number));
                    }
                }
                let mut chars = trimmed.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) if c.is_ascii_alphabetic() => {
                        Self::Letter(c.to_ascii_uppercase())
                    }
                    (Some(c), None) if c.is_ascii_digit() => Self::Digit(c as u8 - b'0'),
                    _ => return Err(HotkeyError::UnsupportedKey(trimmed.into())),
                }
            }
        };
        Ok(key)
    }

    /// 规范化后的显示名：字母大写，功能键与特殊键用固定拼写。
    pub fn name(self) -> String {
        match self {
            Self::Letter(c) => c.to_ascii_uppercase().to_string(),
            Self::Digit(d) => d.to_string(),
            Self::Function(n) => format!("F{n}"),
            Self::PrintScreen => "PrintScreen".into(),
            Self::Insert => "Insert".into(),
            Self::Delete => "Delete".into(),
            Self::Home => "Home".into(),
            Self::End => "End".into(),
            Self::PageUp => "PageUp".into(),
            Self::PageDown => "PageDown".into(),
            Self::Up => "Up".into(),
            Self::Down => "Down".into(),
            Self::Left => "Left".into(),
            Self::Right => "Right".into(),
            Self::Space => "Space".into(),
            Self::Tab => "Tab".into(),
        }
    }

    /// 该键是否必须搭配修饰键。
    pub fn requires_modifier(self) -> bool {
        // 只有会“吃掉正常输入”的键才强制修饰键。功能键、导航键本身不产生字符，
        // 单独使用（如默认的 F1/F3、PrintScreen）是用户熟悉的用法。
        matches!(
            self,
            Self::Letter(_) | Self::Digit(_) | Self::Space | Self::Tab
        )
    }

    /// 把 egui 的按键事件翻译成热键模型的值。
    ///
    /// 首选项录键与截图界面匹配界面内快捷键必须共用这一张映射表：
    /// 两边各写一遍时，录制能存下来的键可能在实际界面里匹配不到。
    pub fn from_egui(key: egui::Key) -> Option<Self> {
        use egui::Key;
        Some(match key {
            Key::A => Self::Letter('A'),
            Key::B => Self::Letter('B'),
            Key::C => Self::Letter('C'),
            Key::D => Self::Letter('D'),
            Key::E => Self::Letter('E'),
            Key::F => Self::Letter('F'),
            Key::G => Self::Letter('G'),
            Key::H => Self::Letter('H'),
            Key::I => Self::Letter('I'),
            Key::J => Self::Letter('J'),
            Key::K => Self::Letter('K'),
            Key::L => Self::Letter('L'),
            Key::M => Self::Letter('M'),
            Key::N => Self::Letter('N'),
            Key::O => Self::Letter('O'),
            Key::P => Self::Letter('P'),
            Key::Q => Self::Letter('Q'),
            Key::R => Self::Letter('R'),
            Key::S => Self::Letter('S'),
            Key::T => Self::Letter('T'),
            Key::U => Self::Letter('U'),
            Key::V => Self::Letter('V'),
            Key::W => Self::Letter('W'),
            Key::X => Self::Letter('X'),
            Key::Y => Self::Letter('Y'),
            Key::Z => Self::Letter('Z'),
            Key::Num0 => Self::Digit(0),
            Key::Num1 => Self::Digit(1),
            Key::Num2 => Self::Digit(2),
            Key::Num3 => Self::Digit(3),
            Key::Num4 => Self::Digit(4),
            Key::Num5 => Self::Digit(5),
            Key::Num6 => Self::Digit(6),
            Key::Num7 => Self::Digit(7),
            Key::Num8 => Self::Digit(8),
            Key::Num9 => Self::Digit(9),
            Key::F1 => Self::Function(1),
            Key::F2 => Self::Function(2),
            Key::F3 => Self::Function(3),
            Key::F4 => Self::Function(4),
            Key::F5 => Self::Function(5),
            Key::F6 => Self::Function(6),
            Key::F7 => Self::Function(7),
            Key::F8 => Self::Function(8),
            Key::F9 => Self::Function(9),
            Key::F10 => Self::Function(10),
            Key::F11 => Self::Function(11),
            Key::F12 => Self::Function(12),
            Key::F13 => Self::Function(13),
            Key::F14 => Self::Function(14),
            Key::F15 => Self::Function(15),
            Key::F16 => Self::Function(16),
            Key::F17 => Self::Function(17),
            Key::F18 => Self::Function(18),
            Key::F19 => Self::Function(19),
            Key::F20 => Self::Function(20),
            Key::F21 => Self::Function(21),
            Key::F22 => Self::Function(22),
            Key::F23 => Self::Function(23),
            Key::F24 => Self::Function(24),
            Key::Space => Self::Space,
            Key::Tab => Self::Tab,
            Key::Insert => Self::Insert,
            Key::Delete => Self::Delete,
            Key::Home => Self::Home,
            Key::End => Self::End,
            Key::PageUp => Self::PageUp,
            Key::PageDown => Self::PageDown,
            Key::ArrowUp => Self::Up,
            Key::ArrowDown => Self::Down,
            Key::ArrowLeft => Self::Left,
            Key::ArrowRight => Self::Right,
            // PrintScreen 在 egui 0.31 没有 Key 变体；标点/回车等不在支持集合里，
            // 也不该被录成快捷键。
            _ => return None,
        })
    }

    /// portal（XDG GlobalShortcuts）trigger 里的键名。
    ///
    /// 合成器（GNOME）按 GDK accelerator 名称解析 trigger：字母用小写、
    /// 翻页键写作 `Page_Up` / `Page_Down`、PrintScreen 写作 `Print`。
    #[cfg(any(target_os = "linux", test))]
    pub fn portal_name(self) -> String {
        match self {
            Self::Letter(c) => c.to_ascii_lowercase().to_string(),
            Self::Digit(d) => d.to_string(),
            Self::Function(n) => format!("F{n}"),
            Self::PrintScreen => "Print".into(),
            Self::Insert => "Insert".into(),
            Self::Delete => "Delete".into(),
            Self::Home => "Home".into(),
            Self::End => "End".into(),
            Self::PageUp => "Page_Up".into(),
            Self::PageDown => "Page_Down".into(),
            Self::Up => "Up".into(),
            Self::Down => "Down".into(),
            Self::Left => "Left".into(),
            Self::Right => "Right".into(),
            Self::Space => "space".into(),
            Self::Tab => "Tab".into(),
        }
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name())
    }
}

/// 修饰键集合。
///
/// `super` 在 Rust 里是保留字，字段名用 `super_key`；顺序固定为
/// Ctrl → Alt → Shift → Super，避免同一个组合键出现多种字符串写法。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    ctrl: bool,
    alt: bool,
    shift: bool,
    super_key: bool,
}

impl Modifiers {
    /// 录制按键（首选项窗口）用：从捕获到的修饰键状态直接构造。
    ///
    /// 手输走 `Hotkey::parse`，录制走这里，两条路径必须得到同一个值。
    pub fn new(ctrl: bool, alt: bool, shift: bool, super_key: bool) -> Self {
        Self {
            ctrl,
            alt,
            shift,
            super_key,
        }
    }

    pub fn none() -> Self {
        Self::default()
    }

    pub fn ctrl(self) -> bool {
        self.ctrl
    }

    pub fn alt(self) -> bool {
        self.alt
    }

    pub fn shift(self) -> bool {
        self.shift
    }

    pub fn super_key(self) -> bool {
        self.super_key
    }

    pub fn is_empty(self) -> bool {
        !(self.ctrl || self.alt || self.shift || self.super_key)
    }

    /// 把 egui 的修饰键状态转成热键模型。
    ///
    /// egui 在 Linux 上没有单独的 Super 修饰键状态；mac_cmd 只在 macOS 出现，
    /// 这里统一映射成模型的 Super，至少跨平台保存的值一致。
    pub fn from_egui(modifiers: egui::Modifiers) -> Self {
        Self::new(
            modifiers.ctrl,
            modifiers.alt,
            modifiers.shift,
            modifiers.mac_cmd,
        )
    }

    /// 人类可读前缀（`Ctrl+Alt`），空集合返回空串。
    fn display_prefix(self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.super_key {
            parts.push("Super");
        }
        parts.join("+")
    }

    /// portal trigger 的修饰键前缀（`CTRL+ALT`），空集合返回空串。
    #[cfg(any(target_os = "linux", test))]
    fn portal_prefix(self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("CTRL");
        }
        if self.alt {
            parts.push("ALT");
        }
        if self.shift {
            parts.push("SHIFT");
        }
        if self.super_key {
            parts.push("LOGO");
        }
        parts.join("+")
    }
}

/// 一个完整的组合键：修饰键 + 一个非修饰键。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hotkey {
    modifiers: Modifiers,
    key: Key,
}

impl Hotkey {
    /// 由修饰键与按键构造；构造即校验，避免把非法组合带进配置文件。
    pub fn new(modifiers: Modifiers, key: Key) -> Result<Self, HotkeyError> {
        // 可打印键不带修饰键会吞掉正常打字输入，必须在模型层拒绝，
        // 而不是等守护进程注册后才发现（那时每次按键都会被拦截）。
        if modifiers.is_empty() && key.requires_modifier() {
            return Err(HotkeyError::ModifierRequired(key));
        }
        Ok(Self { modifiers, key })
    }

    /// 解析用户输入/配置文件里的组合键。
    ///
    /// 大小写与修饰键顺序不敏感；返回的是规范化后的形式。
    pub fn parse(text: &str) -> Result<Self, HotkeyError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(HotkeyError::Empty);
        }

        let mut modifiers = Modifiers::none();
        let mut key = None;
        for token in trimmed.split('+') {
            let token = token.trim();
            if token.is_empty() {
                return Err(HotkeyError::MissingKey);
            }
            match token.to_ascii_lowercase().as_str() {
                "ctrl" => {
                    if modifiers.ctrl {
                        return Err(HotkeyError::DuplicateModifier("Ctrl"));
                    }
                    modifiers.ctrl = true;
                }
                "alt" => {
                    if modifiers.alt {
                        return Err(HotkeyError::DuplicateModifier("Alt"));
                    }
                    modifiers.alt = true;
                }
                "shift" => {
                    if modifiers.shift {
                        return Err(HotkeyError::DuplicateModifier("Shift"));
                    }
                    modifiers.shift = true;
                }
                "super" => {
                    if modifiers.super_key {
                        return Err(HotkeyError::DuplicateModifier("Super"));
                    }
                    modifiers.super_key = true;
                }
                _ => {
                    let parsed = Key::parse(token)?;
                    if key.replace(parsed).is_some() {
                        return Err(HotkeyError::MultipleKeys);
                    }
                }
            }
        }

        let key = key.ok_or(HotkeyError::MissingKey)?;
        Self::new(modifiers, key)
    }

    /// 首选项窗口需要把热键拆开显示/编辑。
    pub fn modifiers(self) -> Modifiers {
        self.modifiers
    }

    pub fn key(self) -> Key {
        self.key
    }

    /// 用 egui 的按键与修饰键状态构造热键；不支持的键返回 `None`。
    pub fn from_egui(key: egui::Key, modifiers: egui::Modifiers) -> Option<Self> {
        let key = Key::from_egui(key)?;
        Self::new(Modifiers::from_egui(modifiers), key).ok()
    }

    /// 规范化文本，例如 `ctrl+shift+s` → `Ctrl+Shift+S`。
    pub fn format(self) -> String {
        let prefix = self.modifiers.display_prefix();
        if prefix.is_empty() {
            self.key.name()
        } else {
            format!("{prefix}+{}", self.key.name())
        }
    }

    /// Wayland portal 的 preferred trigger，例如 `CTRL+SHIFT+s`。
    #[cfg(any(target_os = "linux", test))]
    pub fn portal_trigger(self) -> String {
        let prefix = self.modifiers.portal_prefix();
        if prefix.is_empty() {
            self.key.portal_name()
        } else {
            format!("{prefix}+{}", self.key.portal_name())
        }
    }

    /// GNOME / GTK accelerator（自定义快捷键 `binding` 字段），例如
    /// `<Control><Shift>F9`、`<Super>space`。
    ///
    /// 键名复用 portal 的 GDK 名称（`Page_Up` / `Print` / `space`），
    /// 因为两者都由 GTK 的 accelerator 解析器处理；修饰键改成尖括号形式。
    #[cfg(any(target_os = "linux", test))]
    pub fn gnome_accelerator(self) -> String {
        let mut text = String::new();
        if self.modifiers.ctrl {
            text.push_str("<Control>");
        }
        if self.modifiers.alt {
            text.push_str("<Alt>");
        }
        if self.modifiers.shift {
            text.push_str("<Shift>");
        }
        if self.modifiers.super_key {
            text.push_str("<Super>");
        }
        text.push_str(&self.key.portal_name());
        text
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format())
    }
}

/// 截图界面内快捷键与固定动作的冲突说明。
///
/// 返回被占用的动作名；`None` 表示未被界面内保留键占用。`Enter`/`Esc` 不接受
/// 修饰键组合也不在 [`Key`] 支持集合里，无需在这里列出。
pub fn quick_save_path_reserved_use(hotkey: Hotkey) -> Option<&'static str> {
    let ctrl = Modifiers::new(true, false, false, false);
    let ctrl_shift = Modifiers::new(true, false, true, false);
    let reserved = [
        (ctrl, Key::Letter('C'), "复制"),
        (ctrl, Key::Letter('S'), "保存"),
        // egui-winit 会把 Ctrl+X / Ctrl+V 转成 Event::Cut / Event::Paste 并吞掉按键，
        // 允许它们做界面内热键只会得到一个永远不触发的配置。
        (ctrl, Key::Letter('X'), "剪切"),
        (ctrl, Key::Letter('V'), "粘贴"),
        (ctrl, Key::Letter('Z'), "撤销"),
        (ctrl_shift, Key::Letter('Z'), "重做"),
        (Modifiers::none(), Key::Function(3), "贴图"),
    ];
    reserved
        .into_iter()
        .find(|(modifiers, key, _)| hotkey.modifiers == *modifiers && hotkey.key == *key)
        .map(|(_, _, label)| label)
}

/// 解析并校验截图界面内「快速保存并复制路径」的快捷键。
///
/// 手改配置里的非法值、与界面保留键或当前全局截图/贴图热键冲突的值都回退默认
/// `Ctrl+B`，并返回一条给人看的说明；截图本身不能因为一个坏配置就打不开。
pub fn resolve_quick_save_path_hotkey(
    raw: &str,
    snip_global: &str,
    paste_global: &str,
) -> (Hotkey, Option<String>) {
    let default = || {
        Hotkey::parse(DEFAULT_QUICK_SAVE_PATH_HOTKEY)
            .expect("内置默认的快速保存并复制路径快捷键必须合法")
    };
    let hotkey = match Hotkey::parse(raw) {
        Ok(hotkey) => hotkey,
        Err(err) => {
            let fallback = default();
            return (
                fallback,
                Some(format!(
                    "配置的快速保存并复制路径快捷键「{raw}」非法：{err}；已改用 {}",
                    fallback.format()
                )),
            );
        }
    };
    if let Some(used_by) = quick_save_path_reserved_use(hotkey) {
        let fallback = default();
        return (
            fallback,
            Some(format!(
                "配置的快速保存并复制路径快捷键 {} 已被截图界面的「{used_by}」占用；已改用 {}",
                hotkey.format(),
                fallback.format()
            )),
        );
    }
    let snip = Hotkey::parse(snip_global)
        .unwrap_or_else(|_| Hotkey::parse(DEFAULT_SNIP_HOTKEY).expect("默认全局截图热键必须合法"));
    let paste = Hotkey::parse(paste_global)
        .unwrap_or_else(|_| Hotkey::parse(DEFAULT_PASTE_HOTKEY).expect("默认全局贴图热键必须合法"));
    if hotkey == snip || hotkey == paste {
        let label = if hotkey == snip { "截图" } else { "贴图" };
        let fallback = default();
        return (
            fallback,
            Some(format!(
                "配置的快速保存并复制路径快捷键 {} 与{label}全局热键冲突；已改用 {}",
                hotkey.format(),
                fallback.format()
            )),
        );
    }
    (hotkey, None)
}

/// 解析/校验失败原因。文案保持模型层的中文，UI 直接展示在字段下方。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HotkeyError {
    /// 空字符串。
    Empty,
    /// 只有修饰键，没有真正的按键；也用于 `Ctrl+` 这种残缺写法。
    MissingKey,
    /// 一个热键只能有一个非修饰键（不支持组合序列）。
    MultipleKeys,
    /// 同一个修饰键出现多次。
    DuplicateModifier(&'static str),
    /// 不在支持集合里的键名。
    UnsupportedKey(String),
    /// 可打印键没有修饰键时会被全局热键吞掉，必须拒绝。
    ModifierRequired(Key),
}

impl fmt::Display for HotkeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("热键不能为空"),
            Self::MissingKey => f.write_str("热键必须包含一个按键，不能只有修饰键"),
            Self::MultipleKeys => f.write_str("一个热键只能包含一个按键"),
            Self::DuplicateModifier(name) => write!(f, "修饰键 {name} 重复"),
            Self::UnsupportedKey(name) => write!(f, "暂不支持该按键：{name}"),
            Self::ModifierRequired(key) => {
                write!(f, "{} 必须搭配 Ctrl、Alt、Shift 或 Super 使用", key.name())
            }
        }
    }
}

impl std::error::Error for HotkeyError {}

/// 模型热键 → `global_hotkey` 原生键码。
///
/// Windows（`RegisterHotKey`）与 X11（`XGrabKey`）共用同一张映射表：
/// `global_hotkey` 的 `Code` 本身跨平台，两份拷贝只会让新增按键时漏改一端。
/// 「唯一性」与「不可映射必须报错」的测试也留在这里，两端同时受保护。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod native {
    use global_hotkey::hotkey::{Code, HotKey, Modifiers as NativeModifiers};

    use super::{Hotkey, Key, Modifiers};

    /// 模型组合键 → 原生热键；无法映射时带上具体按键，注册前就失败。
    pub(crate) fn to_global_hotkey(hotkey: Hotkey) -> Result<HotKey, String> {
        let code = code(hotkey.key())
            .ok_or_else(|| format!("热键「{}」无法映射到系统键码", hotkey.format()))?;
        Ok(HotKey::new(native_modifiers(hotkey.modifiers()), code))
    }

    fn native_modifiers(modifiers: Modifiers) -> Option<NativeModifiers> {
        if modifiers.is_empty() {
            return None;
        }
        let mut native = NativeModifiers::empty();
        if modifiers.ctrl() {
            native |= NativeModifiers::CONTROL;
        }
        if modifiers.alt() {
            native |= NativeModifiers::ALT;
        }
        if modifiers.shift() {
            native |= NativeModifiers::SHIFT;
        }
        if modifiers.super_key() {
            native |= NativeModifiers::SUPER;
        }
        Some(native)
    }

    fn code(key: Key) -> Option<Code> {
        Some(match key {
            Key::Letter(c) => match c.to_ascii_uppercase() {
                'A' => Code::KeyA,
                'B' => Code::KeyB,
                'C' => Code::KeyC,
                'D' => Code::KeyD,
                'E' => Code::KeyE,
                'F' => Code::KeyF,
                'G' => Code::KeyG,
                'H' => Code::KeyH,
                'I' => Code::KeyI,
                'J' => Code::KeyJ,
                'K' => Code::KeyK,
                'L' => Code::KeyL,
                'M' => Code::KeyM,
                'N' => Code::KeyN,
                'O' => Code::KeyO,
                'P' => Code::KeyP,
                'Q' => Code::KeyQ,
                'R' => Code::KeyR,
                'S' => Code::KeyS,
                'T' => Code::KeyT,
                'U' => Code::KeyU,
                'V' => Code::KeyV,
                'W' => Code::KeyW,
                'X' => Code::KeyX,
                'Y' => Code::KeyY,
                'Z' => Code::KeyZ,
                // 模型层只接受 ASCII 字母；这里仍显式返回 None，
                // 防止将来有人绕过 parse 直接构造出无键码的 Key。
                _ => return None,
            },
            Key::Digit(digit) => match digit {
                0 => Code::Digit0,
                1 => Code::Digit1,
                2 => Code::Digit2,
                3 => Code::Digit3,
                4 => Code::Digit4,
                5 => Code::Digit5,
                6 => Code::Digit6,
                7 => Code::Digit7,
                8 => Code::Digit8,
                9 => Code::Digit9,
                _ => return None,
            },
            Key::Function(number) => match number {
                1 => Code::F1,
                2 => Code::F2,
                3 => Code::F3,
                4 => Code::F4,
                5 => Code::F5,
                6 => Code::F6,
                7 => Code::F7,
                8 => Code::F8,
                9 => Code::F9,
                10 => Code::F10,
                11 => Code::F11,
                12 => Code::F12,
                13 => Code::F13,
                14 => Code::F14,
                15 => Code::F15,
                16 => Code::F16,
                17 => Code::F17,
                18 => Code::F18,
                19 => Code::F19,
                20 => Code::F20,
                21 => Code::F21,
                22 => Code::F22,
                23 => Code::F23,
                24 => Code::F24,
                _ => return None,
            },
            Key::PrintScreen => Code::PrintScreen,
            Key::Insert => Code::Insert,
            Key::Delete => Code::Delete,
            Key::Home => Code::Home,
            Key::End => Code::End,
            Key::PageUp => Code::PageUp,
            Key::PageDown => Code::PageDown,
            Key::Up => Code::ArrowUp,
            Key::Down => Code::ArrowDown,
            Key::Left => Code::ArrowLeft,
            Key::Right => Code::ArrowRight,
            Key::Space => Code::Space,
            Key::Tab => Code::Tab,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn all_keys() -> Vec<Key> {
            let mut keys: Vec<Key> = ('A'..='Z').map(Key::Letter).collect();
            keys.extend((0..=9).map(Key::Digit));
            keys.extend((1..=24).map(Key::Function));
            keys.extend([
                Key::PrintScreen,
                Key::Insert,
                Key::Delete,
                Key::Home,
                Key::End,
                Key::PageUp,
                Key::PageDown,
                Key::Up,
                Key::Down,
                Key::Left,
                Key::Right,
                Key::Space,
                Key::Tab,
            ]);
            keys
        }

        #[test]
        fn every_supported_key_maps_to_a_distinct_code() {
            // 重复映射（例如把 PageUp 写成 PageDown）会让两个不同热键抢同一个键码，
            // 这类复制粘贴错误用「唯一性」检查最可靠；Windows 与 X11 共用本表。
            let mut seen = std::collections::HashSet::new();
            for key in all_keys() {
                let code = code(key).unwrap_or_else(|| panic!("{key:?} 缺少原生键码"));
                assert!(seen.insert(code), "{key:?} 与其他键映射到了同一个 Code");
            }
            assert_eq!(seen.len(), 26 + 10 + 24 + 13);
        }

        #[test]
        fn unmappable_key_values_return_none_instead_of_binding_another_key() {
            // `Key` 是公开枚举，绕过 `parse` 也能构造出越界值；这类值必须报错，
            // 不能像旧实现那样悄悄回退到 KeyZ / Digit9 / F24。
            for key in [
                Key::Letter('中'),
                Key::Letter('é'),
                Key::Letter('1'),
                Key::Digit(10),
                Key::Digit(99),
                Key::Function(0),
                Key::Function(25),
                Key::Function(255),
            ] {
                assert_eq!(code(key), None, "{key:?} 不应有假装可用的键码");
            }
        }

        #[test]
        fn unmappable_hotkey_reports_the_key_before_registration() {
            let invalid = Hotkey::new(Modifiers::new(true, false, false, false), Key::Letter('中'))
                .expect("模型本身允许构造，映射层必须兜底");
            let err = to_global_hotkey(invalid).expect_err("无法映射的键必须报错");
            assert!(err.contains("系统键码"), "错误要说明映射失败：{err}");
            assert!(err.contains('中'), "错误要带上是哪个键：{err}");
        }

        #[test]
        fn modifiers_map_to_native_masks() {
            let native =
                to_global_hotkey(Hotkey::parse("Ctrl+Alt+Shift+Super+F5").unwrap()).unwrap();
            assert_eq!(
                native.mods,
                NativeModifiers::CONTROL
                    | NativeModifiers::ALT
                    | NativeModifiers::SHIFT
                    | NativeModifiers::SUPER
            );
            assert_eq!(native.key, Code::F5);
        }

        #[test]
        fn plain_function_key_registers_without_modifiers() {
            let native = to_global_hotkey(Hotkey::parse("F1").unwrap()).unwrap();
            assert!(native.mods.is_empty());
            assert_eq!(native.key, Code::F1);
        }

        #[test]
        fn hotkey_ids_follow_the_combination() {
            // 事件按 id 路由，重绑后 id 必须变化，否则新旧键会混在一起。
            let f1 = to_global_hotkey(Hotkey::parse("F1").unwrap()).unwrap();
            let f3 = to_global_hotkey(Hotkey::parse("F3").unwrap()).unwrap();
            assert_ne!(f1.id(), f3.id());
            assert_ne!(
                to_global_hotkey(Hotkey::parse("Ctrl+F1").unwrap())
                    .unwrap()
                    .id(),
                f1.id()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Hotkey {
        Hotkey::parse(text).unwrap_or_else(|err| panic!("{text}: {err}"))
    }

    #[test]
    fn parses_default_and_modifier_combinations() {
        for (text, expected) in [
            ("F1", "F1"),
            ("F3", "F3"),
            ("Ctrl+Shift+S", "Ctrl+Shift+S"),
            ("Alt+F4", "Alt+F4"),
            ("Super+Space", "Super+Space"),
        ] {
            assert_eq!(parsed(text).format(), expected, "{text}");
        }
    }

    #[test]
    fn modifier_order_and_case_do_not_matter() {
        assert_eq!(parsed("shift+ctrl+s").format(), "Ctrl+Shift+S");
        assert_eq!(
            parsed("SUPER+alt+CTRL+shift+f5").format(),
            "Ctrl+Alt+Shift+Super+F5"
        );
    }

    #[test]
    fn rejects_empty_and_modifier_only_input() {
        assert_eq!(Hotkey::parse("").unwrap_err(), HotkeyError::Empty);
        assert_eq!(Hotkey::parse("   ").unwrap_err(), HotkeyError::Empty);
        assert_eq!(Hotkey::parse("Ctrl").unwrap_err(), HotkeyError::MissingKey);
        assert_eq!(
            Hotkey::parse("Ctrl+Alt+Shift+Super").unwrap_err(),
            HotkeyError::MissingKey
        );
        assert_eq!(Hotkey::parse("Ctrl+").unwrap_err(), HotkeyError::MissingKey);
    }

    #[test]
    fn rejects_duplicate_modifiers() {
        assert_eq!(
            Hotkey::parse("Ctrl+Ctrl+S").unwrap_err(),
            HotkeyError::DuplicateModifier("Ctrl")
        );
        assert_eq!(
            Hotkey::parse("ctrl+SHIFT+shift+s").unwrap_err(),
            HotkeyError::DuplicateModifier("Shift")
        );
    }

    #[test]
    fn only_canonical_key_names_are_accepted() {
        // 配置与界面只认规范键名；别名会让同一按键出现多种写法，
        // 并在 daemon 比较 / portal 回读时被误判成“另一个键”。
        for alias in [
            "PRINT",
            "PAGE_UP",
            "PAGE_DOWN",
            "ARROWUP",
            "ARROWDOWN",
            "ARROWLEFT",
            "ARROWRIGHT",
        ] {
            assert!(
                matches!(
                    Hotkey::parse(&format!("Ctrl+{alias}")),
                    Err(HotkeyError::UnsupportedKey(_))
                ),
                "{alias} 不是规范键名，必须报错"
            );
        }

        // 规范键名本身仍然大小写不敏感，解析后统一成固定拼写。
        for (text, expected) in [
            ("Ctrl+printscreen", "Ctrl+PrintScreen"),
            ("Ctrl+pageup", "Ctrl+PageUp"),
            ("Ctrl+PAGEDOWN", "Ctrl+PageDown"),
            ("Ctrl+up", "Ctrl+Up"),
            ("Ctrl+down", "Ctrl+Down"),
            ("Ctrl+left", "Ctrl+Left"),
            ("Ctrl+right", "Ctrl+Right"),
        ] {
            assert_eq!(parsed(text).format(), expected, "{text}");
        }
    }

    #[test]
    fn rejects_unknown_keys_and_key_sequences() {
        assert!(matches!(
            Hotkey::parse("Ctrl+多媒体键"),
            Err(HotkeyError::UnsupportedKey(_))
        ));
        assert!(matches!(
            Hotkey::parse("F25"),
            Err(HotkeyError::UnsupportedKey(_))
        ));
        assert!(matches!(
            Hotkey::parse("Ctrl+/"),
            Err(HotkeyError::UnsupportedKey(_))
        ));
        assert_eq!(
            Hotkey::parse("Ctrl+A+B").unwrap_err(),
            HotkeyError::MultipleKeys
        );
    }

    #[test]
    fn printable_keys_need_a_modifier_but_f_keys_do_not() {
        assert_eq!(
            Hotkey::parse("S").unwrap_err(),
            HotkeyError::ModifierRequired(Key::Letter('S'))
        );
        assert!(matches!(
            Hotkey::parse("Space").unwrap_err(),
            HotkeyError::ModifierRequired(Key::Space)
        ));
        assert!(matches!(
            Hotkey::parse("Tab").unwrap_err(),
            HotkeyError::ModifierRequired(Key::Tab)
        ));
        assert!(Hotkey::parse("F5").is_ok());
        assert!(Hotkey::parse("PrintScreen").is_ok());
        assert!(Hotkey::parse("Ctrl+S").is_ok());
    }

    #[test]
    fn hotkeys_compare_by_parsed_value() {
        assert_eq!(parsed("Ctrl+Shift+S"), parsed("shift+ctrl+s"));
        assert_ne!(parsed("F1"), parsed("F3"));
    }

    #[test]
    fn portal_trigger_uses_portal_modifier_and_key_names() {
        assert_eq!(parsed("Ctrl+Shift+S").portal_trigger(), "CTRL+SHIFT+s");
        assert_eq!(parsed("Super+F5").portal_trigger(), "LOGO+F5");
        assert_eq!(
            parsed("Ctrl+Alt+Shift+Super+A").portal_trigger(),
            "CTRL+ALT+SHIFT+LOGO+a"
        );
        assert_eq!(parsed("F1").portal_trigger(), "F1");
        assert_eq!(parsed("PrintScreen").portal_trigger(), "Print");
        assert_eq!(parsed("Ctrl+Space").portal_trigger(), "CTRL+space");
        assert_eq!(parsed("Alt+Tab").portal_trigger(), "ALT+Tab");
        assert_eq!(parsed("Ctrl+PageUp").portal_trigger(), "CTRL+Page_Up");
        assert_eq!(parsed("Ctrl+Left").portal_trigger(), "CTRL+Left");
    }

    #[test]
    fn gnome_accelerator_uses_gtk_modifier_names() {
        // GSD 的自定义快捷键 binding 字段是 GTK accelerator：
        // 修饰键用 <Control>/<Alt>/<Shift>/<Super>，键名与 portal 的 GDK 名一致。
        assert_eq!(parsed("F1").gnome_accelerator(), "F1");
        assert_eq!(
            parsed("Ctrl+Shift+F9").gnome_accelerator(),
            "<Control><Shift>F9"
        );
        assert_eq!(
            parsed("Ctrl+Alt+Shift+Super+A").gnome_accelerator(),
            "<Control><Alt><Shift><Super>a"
        );
        assert_eq!(
            parsed("Super+PrintScreen").gnome_accelerator(),
            "<Super>Print"
        );
        assert_eq!(
            parsed("Ctrl+PageDown").gnome_accelerator(),
            "<Control>Page_Down"
        );
        assert_eq!(parsed("Super+Space").gnome_accelerator(), "<Super>space");
    }

    #[test]
    fn supported_key_set_round_trips_through_parse_and_name() {
        let mut names: Vec<String> = ('A'..='Z').map(|c| c.to_string()).collect();
        names.extend((0..=9).map(|n| n.to_string()));
        names.extend((1..=24).map(|n| format!("F{n}")));
        names.extend(
            [
                "PrintScreen",
                "Insert",
                "Delete",
                "Home",
                "End",
                "PageUp",
                "PageDown",
                "Up",
                "Down",
                "Left",
                "Right",
                "Space",
                "Tab",
            ]
            .map(String::from),
        );

        for name in names {
            let key = Key::parse(&name).unwrap_or_else(|err| panic!("{name}: {err}"));
            assert_eq!(key.name(), name);
            assert!(!key.portal_name().is_empty(), "{name} 缺少 portal 键名");

            // 可打印键单独使用是非法热键，这里补一个修饰键来验证整条链路。
            let text = if key.requires_modifier() {
                format!("Ctrl+{name}")
            } else {
                name.clone()
            };
            let hotkey = Hotkey::parse(&text).unwrap_or_else(|err| panic!("{text}: {err}"));
            assert_eq!(hotkey.key(), key);
            assert_eq!(hotkey.format(), text);
        }
    }

    #[test]
    fn special_keys_use_expected_portal_names() {
        for (name, portal) in [
            ("PrintScreen", "Print"),
            ("PageUp", "Page_Up"),
            ("PageDown", "Page_Down"),
            ("Up", "Up"),
            ("Space", "space"),
            ("Tab", "Tab"),
            ("A", "a"),
            ("0", "0"),
        ] {
            let key = Key::parse(name).unwrap();
            assert_eq!(key.portal_name(), portal, "{name}");
        }
    }

    #[test]
    fn egui_translation_matches_parser_across_common_keys() {
        for (egui_key, text) in [
            (egui::Key::B, "Ctrl+B"),
            (egui::Key::S, "Ctrl+Shift+S"),
            (egui::Key::Num0, "Ctrl+0"),
            (egui::Key::F12, "Alt+F12"),
            (egui::Key::ArrowLeft, "Ctrl+Left"),
        ] {
            let modifiers = egui::Modifiers {
                ctrl: text.contains("Ctrl"),
                alt: text.contains("Alt"),
                shift: text.contains("Shift"),
                ..Default::default()
            };
            assert_eq!(
                Hotkey::from_egui(egui_key, modifiers),
                Some(parsed(text)),
                "{text}"
            );
        }
        assert_eq!(
            Hotkey::from_egui(egui::Key::Enter, egui::Modifiers::NONE),
            None
        );
    }

    #[test]
    fn quick_save_path_reserved_uses_cover_fixed_overlay_shortcuts() {
        for (text, label) in [
            ("Ctrl+C", "复制"),
            ("Ctrl+S", "保存"),
            ("Ctrl+X", "剪切"),
            ("Ctrl+V", "粘贴"),
            ("Ctrl+Z", "撤销"),
            ("Ctrl+Shift+Z", "重做"),
            ("F3", "贴图"),
        ] {
            assert_eq!(
                quick_save_path_reserved_use(parsed(text)),
                Some(label),
                "{text}"
            );
        }
        assert_eq!(quick_save_path_reserved_use(parsed("Ctrl+B")), None);
        assert_eq!(quick_save_path_reserved_use(parsed("Ctrl+Alt+B")), None);
    }

    #[test]
    fn quick_save_path_resolution_falls_back_on_bad_or_conflicting_values() {
        let default = parsed(DEFAULT_QUICK_SAVE_PATH_HOTKEY);
        assert_eq!(default.format(), "Ctrl+B");
        assert_eq!(
            resolve_quick_save_path_hotkey("ctrl+alt+b", "F1", "F3"),
            (parsed("Ctrl+Alt+B"), None)
        );

        // 非法、保留键、与全局热键重键都回退默认，并给出说明。
        for (raw, snip, paste) in [
            ("Ctrl+Ctrl+B", "F1", "F3"),
            ("Ctrl+C", "F1", "F3"),
            ("F3", "F1", "F3"),
            ("F1", "F1", "F3"),
            ("F5", "F1", "F5"),
        ] {
            let (resolved, warning) = resolve_quick_save_path_hotkey(raw, snip, paste);
            assert_eq!(resolved, default, "{raw}");
            assert!(warning.is_some(), "{raw} 必须留下回退说明");
        }
    }

    #[test]
    fn constructed_hotkey_matches_parsed_hotkey() {
        // 录制按键走 new()，手输走 parse()，两条路径必须得到同一个值，
        // 否则同样的组合会因来源不同而比较不相等。
        let modifiers = Modifiers::new(true, false, true, false);
        let hotkey = Hotkey::new(modifiers, Key::Letter('S')).unwrap();

        assert_eq!(hotkey.modifiers(), modifiers);
        assert!(hotkey.modifiers().ctrl());
        assert!(!hotkey.modifiers().alt());
        assert!(hotkey.modifiers().shift());
        assert!(!hotkey.modifiers().super_key());
        assert_eq!(hotkey.key(), Key::Letter('S'));
        assert_eq!(hotkey.format(), "Ctrl+Shift+S");
        assert_eq!(hotkey, parsed("shift+ctrl+s"));
    }
}
