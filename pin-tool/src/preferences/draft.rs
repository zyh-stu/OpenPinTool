//! 首选项草稿：用户可编辑字段的纯模型表示、按字段定位的校验、配置生成与恢复默认。
//!
//! 为什么草稿不直接用 `Config`：
//! - 界面输入是文本（目录、热键、数字），需要在保存时统一 trim / 展开 `~` / 规范化，
//!   而 `Config` 是已经规范化的落盘形态；
//! - 配置里的未知枚举值必须原样保留并标成错误，不能像运行时 `Output::parse` 那样静默回退；
//! - 隐藏字段（`screencast_restore_token`）不在界面上，但保存时必须原样带回。

use crate::autostart::EntryStatus;
use crate::config::Config;
use crate::hotkey::{Hotkey, Key};
use std::fmt;
use std::path::{Path, PathBuf};

/// 关闭后仍可恢复的贴图数量上限。与 spec 一致：0 表示关闭即不可恢复。
pub const MIN_CLOSED_IMAGES: usize = 0;
pub const MAX_CLOSED_IMAGES: usize = 50;

/// 生成「配置值 / 中文文案 / 解析 / 全量列表」四件套。
///
/// 三个枚举的样板完全一致；漏写一个分支就会让某个值无法保存或无法显示，
/// `ALL` 也会与 match 脱节。用宏把枚举变体与两段文案绑在一起，
/// 新增取值只改一处。
macro_rules! choice_enum {
    (
        $(#[$meta:meta])*
        $name:ident, $count:literal {
            $($variant:ident => ($value:literal, $label:literal)),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: [Self; $count] = [$(Self::$variant),+];

            /// 写进 `config.json` 的内部值。
            pub fn config_value(self) -> &'static str {
                match self {
                    $(Self::$variant => $value),+
                }
            }

            /// 界面上的中文名；内部字符串不直接当文案展示。
            pub fn label(self) -> &'static str {
                match self {
                    $(Self::$variant => $label),+
                }
            }

            pub fn parse(text: &str) -> Option<Self> {
                let text = text.trim();
                Self::ALL
                    .into_iter()
                    .find(|choice| choice.config_value() == text)
            }
        }
    };
}

choice_enum! {
    /// 默认输出的三个合法取值。
    ///
    /// 不复用 `cli::Output`：它的 `parse` 会把未知值**静默回退**到剪贴板，
    /// 而首选项必须把写错的值原样报错——否则用户改完保存，行为悄悄变了却毫无提示。
    OutputChoice, 3 {
        Clipboard => ("clipboard", "复制到剪贴板"),
        QuickSave => ("quick-save", "快速保存"),
        Pin => ("pin", "贴到屏幕"),
    }
}

choice_enum! {
    /// 贴图后端的三个合法取值，规则同 [`OutputChoice`]。
    PinBackend, 3 {
        Auto => ("auto", "自动"),
        Wayland => ("wayland", "原生 Wayland"),
        X11 => ("x11", "X11（XWayland）"),
    }
}

choice_enum! {
    /// 全局热键后端。与 daemon 的 `hotkeys::Kind` 一一对应，但独立定义：
    /// 首选项只关心可选项与文案，不依赖守护进程模块。
    HotkeyBackend, 3 {
        Auto => ("auto", "自动"),
        Portal => ("portal", "XDG portal"),
        GnomeCustom => ("gnome-custom", "GNOME 自定义快捷键"),
    }
}

impl HotkeyBackend {
    pub fn description(self) -> &'static str {
        match self {
            Self::Auto => "GNOME 用自定义快捷键（应用网格里也生效），其他桌面用 portal / X11。",
            Self::Portal => "沿用旧的 portal / XGrabKey；GNOME 应用网格中不会触发。",
            Self::GnomeCustom => "写入系统设置的自定义快捷键；会出现在「键盘 → 自定义快捷键」里。",
        }
    }
}

/// 校验错误的归属字段。错误必须能定位到控件，否则用户只知道“有错”却改不了。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    DefaultOutput,
    QuickSaveDir,
    HistoryDir,
    PinBackend,
    MaxClosedImages,
    SnipHotkey,
    PasteHotkey,
    ClipboardHotkey,
    ClipboardMaxItems,
    ClipboardHistoryDir,
    QuickSavePathHotkey,
    HotkeyBackend,
    OcrBaseUrl,
    OcrModel,
}

/// 一条按字段定位的校验错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldError {
    pub field: Field,
    pub message: String,
}

impl FieldError {
    fn new(field: Field, message: impl Into<String>) -> Self {
        Self {
            field,
            message: message.into(),
        }
    }
}

/// 目录字段的规范化失败原因。文案直接展示在控件下方，因此放在模型层统一维护。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirError {
    Empty,
    /// 展开 `~` 之后仍然不是绝对路径。
    Relative(PathBuf),
}

impl fmt::Display for DirError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("目录不能为空"),
            Self::Relative(path) => {
                write!(f, "目录必须是绝对路径（当前为 {}）", path.display())
            }
        }
    }
}

/// 目录字段的唯一规范化入口：trim → 展开 `~` → 要求绝对路径。
///
/// 为什么保存前必须变成绝对路径：配置会被 `snip` / `paste` / 贴图进程在任意工作目录下读取，
/// 相对路径会随启动目录漂移，用户看到的就是“截图存到莫名其妙的地方”。
/// 主目录由调用方注入，测试不依赖真实 `$HOME`。
pub fn normalize_dir(raw: &str, home: Option<&Path>) -> Result<PathBuf, DirError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DirError::Empty);
    }
    let expanded = expand_home_prefix(trimmed, home);
    if !expanded.is_absolute() {
        return Err(DirError::Relative(expanded));
    }
    Ok(expanded)
}

/// 只展开 `~`、`~/...` 与 Windows 习惯的 `~\...`；`~user/...` 这种 shell 写法
/// 不猜，留给“必须是绝对路径”报错。
///
/// 规则与启动加载（[`crate::config::expand_home`]）共用一份实现：两处各写一套
/// 会出现「首选项校验通过、daemon 加载却不展开」这类跨组件偏差（复核 CFG-9）。
fn expand_home_prefix(text: &str, home: Option<&Path>) -> PathBuf {
    crate::config::expand_home_prefix(text, home)
}

/// 草稿里全部可编辑值。用公开字段而不是 getter：窗口层直接绑定控件，
/// 但所有校验与转换仍走 [`Draft`]，避免界面各写一套规则。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Values {
    pub default_output: String,
    pub quick_save_dir: String,
    pub history_dir: String,
    pub history_loop_areas: bool,
    pub pin_backend: String,
    pub max_closed_images: String,
    pub snip_hotkey: String,
    pub paste_hotkey: String,
    pub clipboard_hotkey: String,
    pub clipboard_history_enabled: bool,
    pub clipboard_max_items: String,
    pub clipboard_history_dir: String,
    /// 截图界面内「快速保存并复制路径」快捷键（不是全局热键）。
    pub quick_save_path_hotkey: String,
    pub hotkey_backend: String,
    /// OCR 接口配置：Key / 地址 / 模型；空 Key 表示未启用。
    pub ocr_api_key: String,
    pub ocr_base_url: String,
    pub ocr_model: String,
    /// 识别成功后是否自动复制。
    pub ocr_auto_copy: bool,
}

/// 首选项窗口的一次会话：草稿、基线、自启文件状态与加载提示。
pub struct Draft {
    pub values: Values,
    /// 复选框当前值。点击自启成功后由窗口层更新；普通保存不读它，见 [`Draft::to_config`]。
    pub autostart: bool,
    baseline: Values,
    token: Option<String>,
    entry: EntryStatus,
    file_state: bool,
    config_state: bool,
    warnings: Vec<String>,
    home: Option<PathBuf>,
}

impl Values {
    /// 从配置取出原始字符串。未知枚举值原样保留，交由校验报错，
    /// 绝不能在这里悄悄改成 `clipboard` / `auto`，否则用户看不到配置写错了。
    fn from_config(config: &Config) -> Self {
        Self {
            default_output: config.default_output.clone(),
            quick_save_dir: path_text(&config.quick_save_dir),
            history_dir: path_text(&config.history_dir),
            history_loop_areas: config.history_loop_areas,
            pin_backend: config.pin_backend.clone(),
            max_closed_images: config.max_closed_images.to_string(),
            snip_hotkey: config.snip_hotkey.clone(),
            paste_hotkey: config.paste_hotkey.clone(),
            clipboard_hotkey: config.clipboard_hotkey.clone(),
            clipboard_history_enabled: config.clipboard_history_enabled,
            clipboard_max_items: config.clipboard_max_items.to_string(),
            clipboard_history_dir: path_text(&config.clipboard_history_dir),
            quick_save_path_hotkey: config.quick_save_path_hotkey.clone(),
            hotkey_backend: config.hotkey_backend.clone(),
            ocr_api_key: config.ocr_api_key.clone(),
            ocr_base_url: config.ocr_base_url.clone(),
            ocr_model: config.ocr_model.clone(),
            ocr_auto_copy: config.ocr_auto_copy,
        }
    }
}

/// 配置里的路径是 `PathBuf`；界面只能编辑文本，非 UTF-8 路径本来就无法在文本框里还原，
/// 这里用 lossy 转换保证窗口能打开，而不是因为一个路径让整个首选项失败。
fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl Draft {
    /// 磁盘上已保存的剪贴板历史开关值：窗口用它区分「已启用」与「勾选后尚未保存」。
    pub fn saved_clipboard_history_enabled(&self) -> bool {
        self.baseline.clipboard_history_enabled
    }

    /// 真实运行时入口：主目录取当前用户，用于保存时展开 `~/...`。
    pub fn from_config(config: &Config, entry: &EntryStatus, warnings: &[String]) -> Self {
        Self::with_home(config, entry, warnings, dirs::home_dir())
    }

    /// 可测试入口：主目录由调用方注入，避免测试依赖真实 `$HOME`。
    pub fn with_home(
        config: &Config,
        entry: &EntryStatus,
        warnings: &[String],
        home: Option<PathBuf>,
    ) -> Self {
        let values = Values::from_config(config);
        Self {
            baseline: values.clone(),
            values,
            autostart: entry.enabled(),
            token: config.screencast_restore_token.clone(),
            entry: entry.clone(),
            file_state: entry.enabled(),
            config_state: config.autostart,
            warnings: warnings.to_vec(),
            home,
        }
    }

    /// 生成新的配置。
    ///
    /// `autostart` 取构造时传入的**文件实际状态**，而不是复选框当前值：
    /// 复选框只是界面状态，真正决定登录行为的仍是 desktop 条目。
    /// 隐藏的抓屏令牌从原配置原样带回，避免用户保存一次设置就丢 Wayland 抓屏授权。
    pub fn to_config(&self) -> Result<Config, Vec<FieldError>> {
        let resolved = self.resolve()?;
        Ok(Config {
            quick_save_dir: resolved.quick_save_dir,
            default_output: resolved.default_output.config_value().to_string(),
            screencast_restore_token: self.token.clone(),
            pin_backend: resolved.pin_backend.config_value().to_string(),
            history_dir: resolved.history_dir,
            history_loop_areas: self.values.history_loop_areas,
            max_closed_images: resolved.max_closed_images,
            autostart: self.file_state,
            // 写规范化形式（`shift+ctrl+s` → `Ctrl+Shift+S`），
            // 让配置文件里的值只有一种写法，daemon 与界面比较时不会误判为“变了”。
            snip_hotkey: resolved.snip_hotkey.format(),
            paste_hotkey: resolved.paste_hotkey.format(),
            clipboard_hotkey: resolved.clipboard_hotkey.format(),
            clipboard_history_enabled: resolved.clipboard_history_enabled,
            clipboard_max_items: resolved.clipboard_max_items,
            clipboard_history_dir: resolved.clipboard_history_dir,
            quick_save_path_hotkey: resolved.quick_save_path_hotkey.format(),
            hotkey_backend: resolved.hotkey_backend.config_value().to_string(),
            // 粘贴时常带入尾随空白/换行，直接落盘会让 Authorization 头失效。
            ocr_api_key: self.values.ocr_api_key.trim().to_string(),
            // 只写 base 地址或完整端点都接受；统一存成完整端点，避免运行时再猜。
            ocr_base_url: crate::ocr::normalize_endpoint(&resolved.ocr_base_url),
            ocr_model: resolved.ocr_model,
            ocr_auto_copy: self.values.ocr_auto_copy,
        })
    }

    /// 需要展示在窗口里的中文提示：加载告警 + 自启状态不一致 + 条目过期/损坏。
    ///
    /// 每次现算而不是构造时缓存：点击自启成功后会同步状态，过期提示必须立刻消失，
    /// 否则用户已经修好了却还看到“条目指向其他路径”。
    pub fn hints(&self) -> Vec<String> {
        let mut hints = self.warnings.clone();
        if self.config_state != self.file_state {
            hints.push(format!(
                "配置与系统实际状态不一致：配置为{}，系统里为{}；以系统实际状态为准，保存会把配置回写为实际状态",
                on_off(self.config_state),
                on_off(self.file_state),
            ));
        }
        match &self.entry {
            EntryStatus::Missing | EntryStatus::Current => {}
            EntryStatus::Stale { exec } => hints.push(format!(
                "自启条目指向其他路径（{}），保存或点击自启会更新为当前程序",
                exec.display()
            )),
            // 损坏时重写而不是删除：文件确实在，只是我们读不懂，删掉可能违背用户意图。
            EntryStatus::Broken { reason } => {
                hints.push(format!("自启条目无法解析（{reason}），保存会重写该条目"))
            }
            // 文件在但被显式禁用：显示未勾选，并且保存不会擅自改回用户的决定。
            EntryStatus::Disabled => hints.push(
                "自启条目已被禁用（Hidden / X-GNOME-Autostart-enabled=false）；重新勾选并保存可恢复"
                    .to_string(),
            ),
        }
        hints
    }

    /// 点击「开机时自动启动」成功后由窗口层调用：同步复选框与文件实际状态。
    ///
    /// autostart 不参与 [`Draft::is_dirty`]，所以更新它不会产生“未保存修改”，
    /// 这正是 spec 要求的“点击立即生效、取消不撤销”的模型侧基础。
    pub fn mark_autostart_applied(&mut self, enabled: bool) {
        self.autostart = enabled;
        self.file_state = enabled;
        // 点击会把磁盘上的 autostart 一起改写，两边从此一致；
        // 成功写入的条目必然指向当前程序，旧的 stale/broken 提示也随之失效。
        self.config_state = enabled;
        self.entry = if enabled {
            EntryStatus::Current
        } else {
            EntryStatus::Missing
        };
    }

    /// 保存前用磁盘上的**当前**条目状态刷新草稿。
    ///
    /// 窗口可能开了很久，期间用户完全可以用桌面工具增删自启条目；若继续用打开时的
    /// 快照，保存就会把“配置说开着、系统里其实已经没了”的旧状态又写回 `config.json`。
    /// `config_state` 一并同步，是因为普通保存马上会把 `autostart` 写成文件的实际状态。
    pub fn sync_autostart_entry(&mut self, entry: EntryStatus) {
        let enabled = entry.enabled();
        self.autostart = enabled;
        self.file_state = enabled;
        self.config_state = enabled;
        self.entry = entry;
    }

    /// 热键的**警告**：这些组合键合法，但可能被桌面环境占用，注册后不一定生效。
    ///
    /// 刻意与 [`Draft::errors`] 分开：警告不能阻止保存，否则用户想用 PrintScreen 时
    /// 会被自己的“提醒”挡住；窗口把警告显示成警告色而不是红字。
    /// 解析失败的字段只显示错误，不再叠加“可能被占用”的猜测。
    pub fn hotkey_warnings(&self) -> Vec<(Field, String)> {
        let mut warnings = Vec::new();
        for (field, raw) in [
            (Field::SnipHotkey, self.values.snip_hotkey.as_str()),
            (Field::PasteHotkey, self.values.paste_hotkey.as_str()),
            (
                Field::ClipboardHotkey,
                self.values.clipboard_hotkey.as_str(),
            ),
        ] {
            if field == Field::ClipboardHotkey && !self.values.clipboard_history_enabled {
                continue;
            }
            let Ok(hotkey) = Hotkey::parse(raw) else {
                continue;
            };
            if hotkey.modifiers().super_key() {
                warnings.push((
                    field,
                    "含 Super 的组合键可能被桌面环境占用；Wayland 下未必能注册，建议改用 Ctrl 或 Alt 组合"
                        .to_string(),
                ));
            }
            if hotkey.key() == Key::PrintScreen {
                warnings.push((
                    field,
                    "PrintScreen 常被系统截图工具占用，注册可能失败；Wayland 下尤其如此"
                        .to_string(),
                ));
            }
        }
        warnings
    }

    /// 草稿是否与打开窗口时的基线不同。
    ///
    /// autostart 刻意不参与比较：它是“点击立即生效”的系统状态，
    /// 若算进 dirty，用户点一下自启就会看到“未保存修改”，关窗口时还要多一次放弃确认。
    pub fn is_dirty(&self) -> bool {
        self.values != self.baseline
    }

    /// 保存按钮是否可用：必须有改动且没有校验错误。
    ///
    /// 生产路径用 [`can_save_with`] 复用本帧已算好的错误列表；这里保留无参封装
    /// 仅供测试断言，避免测试重复拼错误列表。
    #[cfg(test)]
    pub fn can_save(&self) -> bool {
        self.can_save_with(&self.errors())
    }

    /// 用本帧已算好的错误列表判断，避免每帧重复 `resolve()`。
    ///
    /// 首选项 `update()` 已经算过一次 `errors()`，保存按钮只需复用同一份结果；
    /// 两个入口共用同一判定，防止「错误提示说有错、保存按钮却可点」。
    pub fn can_save_with(&self, errors: &[FieldError]) -> bool {
        self.is_dirty() && errors.is_empty()
    }

    /// 恢复默认：把所有可编辑配置字段恢复为程序默认值（目录、热键 F1/F3 等）。
    ///
    /// 内部令牌不在界面上，必须原样保留；开机自启属于系统实际状态，
    /// 不能因为“恢复默认设置”就把用户登录时的自启关掉。
    pub fn restore_defaults(&mut self) {
        // API Key 是凭据而不是显示偏好：恢复默认不该把已填的 key 清空，
        // 否则用户点一下就得回平台重新复制一次。要清空请手动删文本框。
        let key = std::mem::take(&mut self.values.ocr_api_key);
        self.values = Values::from_config(&Config::default());
        self.values.ocr_api_key = key;
        self.autostart = self.file_state;
    }

    /// 收集草稿里的全部校验错误。
    pub fn errors(&self) -> Vec<FieldError> {
        match self.resolve() {
            Ok(_) => Vec::new(),
            Err(errors) => errors,
        }
    }

    /// 校验并解析成强类型值。一次收集所有字段的错误，让窗口能同时标出多处问题，
    /// 而不是让用户改一个、保存、再发现下一个。
    fn resolve(&self) -> Result<Resolved, Vec<FieldError>> {
        let mut errors = Vec::new();
        let default_output = self.output_field(&mut errors);
        let quick_save_dir = self.dir_field(
            Field::QuickSaveDir,
            &self.values.quick_save_dir,
            &mut errors,
        );
        let history_dir = self.dir_field(Field::HistoryDir, &self.values.history_dir, &mut errors);
        let pin_backend = self.backend_field(&mut errors);
        let max_closed_images = self.max_closed_images_field(&mut errors);
        let hotkey_backend = self.hotkey_backend_field(&mut errors);
        let ocr_base_url = self.ocr_base_url_field(&mut errors);
        let ocr_model = self.ocr_model_field(&mut errors);
        let mut snip_hotkey =
            self.hotkey_field(Field::SnipHotkey, &self.values.snip_hotkey, &mut errors);
        let mut paste_hotkey =
            self.hotkey_field(Field::PasteHotkey, &self.values.paste_hotkey, &mut errors);
        let mut clipboard_hotkey = self.hotkey_field(
            Field::ClipboardHotkey,
            &self.values.clipboard_hotkey,
            &mut errors,
        );
        let mut quick_save_path_hotkey = self.hotkey_field(
            Field::QuickSavePathHotkey,
            &self.values.quick_save_path_hotkey,
            &mut errors,
        );
        let clipboard_history_enabled = self.values.clipboard_history_enabled;
        let clipboard_max_items = self.clipboard_max_items_field(&mut errors);
        let clipboard_history_dir = self.dir_field(
            Field::ClipboardHistoryDir,
            &self.values.clipboard_history_dir,
            &mut errors,
        );

        // 三个全局动作不能共用同一个组合键：错误必须同时落在相关字段上。
        let global_specs = [
            ("截图", Field::SnipHotkey),
            ("贴图", Field::PasteHotkey),
            ("剪贴板历史", Field::ClipboardHotkey),
        ];
        let mut global_hotkeys = [snip_hotkey, paste_hotkey, clipboard_hotkey];
        for i in 0..3 {
            for j in (i + 1)..3 {
                if let (Some(a), Some(b)) = (global_hotkeys[i], global_hotkeys[j]) {
                    if a == b {
                        let message = format!(
                            "{}与{}不能使用同一个组合键（{}）",
                            global_specs[i].0,
                            global_specs[j].0,
                            a.format()
                        );
                        errors.push(FieldError::new(global_specs[i].1, message.clone()));
                        errors.push(FieldError::new(global_specs[j].1, message));
                        global_hotkeys[i] = None;
                        global_hotkeys[j] = None;
                    }
                }
            }
        }
        [snip_hotkey, paste_hotkey, clipboard_hotkey] = global_hotkeys;

        // 截图界面内的「快速保存并复制路径」不能占用固定键，也不能和任意全局热键相同。
        if let Some(local) = quick_save_path_hotkey {
            if let Some(used_by) = crate::hotkey::quick_save_path_reserved_use(local) {
                errors.push(FieldError::new(
                    Field::QuickSavePathHotkey,
                    format!(
                        "{} 已被截图界面的「{used_by}」占用，请换一个组合键",
                        local.format()
                    ),
                ));
                quick_save_path_hotkey = None;
            } else {
                let globals = [
                    ("截图", Field::SnipHotkey, snip_hotkey),
                    ("贴图", Field::PasteHotkey, paste_hotkey),
                    ("剪贴板历史", Field::ClipboardHotkey, clipboard_hotkey),
                ];
                for (label, field, global) in globals {
                    if let Some(global) = global {
                        if local == global {
                            let message = format!(
                                "快速保存并复制路径不能与{label}全局热键使用同一个组合键（{}）",
                                local.format()
                            );
                            errors
                                .push(FieldError::new(Field::QuickSavePathHotkey, message.clone()));
                            errors.push(FieldError::new(field, message));
                            quick_save_path_hotkey = None;
                            break;
                        }
                    }
                }
            }
        }

        if !errors.is_empty() {
            return Err(errors);
        }
        // 每个字段的解析器都会在失败时 push 一条错误；走到这里说明它们都成功。
        // 仍然用 let-else 兜底：将来新增字段漏写校验时返回错误而不是 panic。
        let (
            Some(default_output),
            Some(quick_save_dir),
            Some(history_dir),
            Some(pin_backend),
            Some(max_closed_images),
            Some(snip_hotkey),
            Some(paste_hotkey),
            Some(clipboard_hotkey),
            Some(clipboard_max_items),
            Some(clipboard_history_dir),
            Some(quick_save_path_hotkey),
            Some(hotkey_backend),
            Some(ocr_base_url),
            Some(ocr_model),
        ) = (
            default_output,
            quick_save_dir,
            history_dir,
            pin_backend,
            max_closed_images,
            snip_hotkey,
            paste_hotkey,
            clipboard_hotkey,
            clipboard_max_items,
            clipboard_history_dir,
            quick_save_path_hotkey,
            hotkey_backend,
            ocr_base_url,
            ocr_model,
        )
        else {
            debug_assert!(!errors.is_empty(), "字段缺失但没有记录校验错误");
            return Err(errors);
        };
        Ok(Resolved {
            default_output,
            quick_save_dir,
            history_dir,
            pin_backend,
            max_closed_images,
            snip_hotkey,
            paste_hotkey,
            clipboard_hotkey,
            clipboard_history_enabled,
            clipboard_max_items,
            clipboard_history_dir,
            quick_save_path_hotkey,
            hotkey_backend,
            ocr_base_url,
            ocr_model,
        })
    }

    /// OCR 接口地址：允许只写 base（保存时会补 `/chat/completions`），
    /// 但必须带 http(s) 协议头——否则请求一定会失败，越早报错越好。
    fn ocr_base_url_field(&self, errors: &mut Vec<FieldError>) -> Option<String> {
        let raw = self.values.ocr_base_url.trim();
        if raw.is_empty() {
            errors.push(FieldError::new(Field::OcrBaseUrl, "接口地址不能为空"));
            return None;
        }
        if !(raw.starts_with("http://") || raw.starts_with("https://")) {
            errors.push(FieldError::new(
                Field::OcrBaseUrl,
                "接口地址必须以 http:// 或 https:// 开头",
            ));
            return None;
        }
        if raw.chars().any(char::is_whitespace) {
            errors.push(FieldError::new(Field::OcrBaseUrl, "接口地址里不能有空格"));
            return None;
        }
        Some(raw.to_string())
    }

    /// OCR 模型名：不能为空；模型 id 里没有空格，出现空格通常是多粘了一段。
    fn ocr_model_field(&self, errors: &mut Vec<FieldError>) -> Option<String> {
        let raw = self.values.ocr_model.trim();
        if raw.is_empty() {
            errors.push(FieldError::new(Field::OcrModel, "模型名不能为空"));
            return None;
        }
        if raw.chars().any(char::is_whitespace) {
            errors.push(FieldError::new(Field::OcrModel, "模型名里不能有空格"));
            return None;
        }
        Some(raw.to_string())
    }

    /// 全局热键后端。未知值不能静默回退：用户手改配置写错时，
    /// 应在界面上看到可选项，而不是保存后被悄悄改成 auto。
    fn hotkey_backend_field(&self, errors: &mut Vec<FieldError>) -> Option<HotkeyBackend> {
        let raw = self.values.hotkey_backend.trim();
        match HotkeyBackend::parse(raw) {
            Some(backend) => Some(backend),
            None => {
                errors.push(FieldError::new(
                    Field::HotkeyBackend,
                    format!(
                        "未知的全局热键后端「{raw}」，可选：{}",
                        option_labels(HotkeyBackend::ALL.map(HotkeyBackend::label))
                    ),
                ));
                None
            }
        }
    }

    fn clipboard_max_items_field(&self, errors: &mut Vec<FieldError>) -> Option<usize> {
        let raw = self.values.clipboard_max_items.trim();
        let min = 1usize;
        let max = crate::clipboard_history::store::MAX_ITEMS_LIMIT;
        match raw.parse::<usize>() {
            Ok(value) if (min..=max).contains(&value) => Some(value),
            _ => {
                errors.push(FieldError::new(
                    Field::ClipboardMaxItems,
                    format!("剪贴板历史最大条数必须是 {min}–{max} 之间的整数"),
                ));
                None
            }
        }
    }

    fn hotkey_field(
        &self,
        field: Field,
        raw: &str,
        errors: &mut Vec<FieldError>,
    ) -> Option<Hotkey> {
        match Hotkey::parse(raw) {
            Ok(hotkey) => Some(hotkey),
            Err(err) => {
                errors.push(FieldError::new(field, err.to_string()));
                None
            }
        }
    }

    fn output_field(&self, errors: &mut Vec<FieldError>) -> Option<OutputChoice> {
        let raw = self.values.default_output.trim();
        match OutputChoice::parse(raw) {
            Some(choice) => Some(choice),
            None => {
                errors.push(FieldError::new(
                    Field::DefaultOutput,
                    format!(
                        "不支持的默认输出「{raw}」；可选：{}",
                        option_labels(OutputChoice::ALL.map(OutputChoice::label))
                    ),
                ));
                None
            }
        }
    }

    fn backend_field(&self, errors: &mut Vec<FieldError>) -> Option<PinBackend> {
        let raw = self.values.pin_backend.trim();
        match PinBackend::parse(raw) {
            Some(backend) => Some(backend),
            None => {
                errors.push(FieldError::new(
                    Field::PinBackend,
                    format!(
                        "不支持的贴图后端「{raw}」；可选：{}",
                        option_labels(PinBackend::ALL.map(PinBackend::label))
                    ),
                ));
                None
            }
        }
    }

    fn max_closed_images_field(&self, errors: &mut Vec<FieldError>) -> Option<usize> {
        let raw = self.values.max_closed_images.trim();
        // 不做静默夹取：把 51 悄悄改成 50，用户会以为自己设置成功了。
        // `usize` 解析同时挡掉负数、非数字与超大值（溢出）。
        match raw.parse::<usize>() {
            Ok(value) if (MIN_CLOSED_IMAGES..=MAX_CLOSED_IMAGES).contains(&value) => Some(value),
            _ => {
                errors.push(FieldError::new(
                    Field::MaxClosedImages,
                    format!(
                        "关闭恢复上限必须是 {MIN_CLOSED_IMAGES}–{MAX_CLOSED_IMAGES} 之间的整数"
                    ),
                ));
                None
            }
        }
    }

    fn dir_field(&self, field: Field, raw: &str, errors: &mut Vec<FieldError>) -> Option<PathBuf> {
        match normalize_dir(raw, self.home.as_deref()) {
            Ok(path) => Some(path),
            Err(err) => {
                errors.push(FieldError::new(field, err.to_string()));
                None
            }
        }
    }
}

fn on_off(enabled: bool) -> &'static str {
    if enabled {
        "开启"
    } else {
        "关闭"
    }
}

/// 把可选值拼进错误文案，让用户知道该填什么，而不是只知道填错了。
fn option_labels(labels: impl IntoIterator<Item = &'static str>) -> String {
    labels.into_iter().collect::<Vec<_>>().join("、")
}

/// 校验通过后的强类型值。只有全部字段都合法才会构造出来，
/// 因此 `to_config` 内部不需要再处理“解析失败但继续走”的分支。
struct Resolved {
    default_output: OutputChoice,
    quick_save_dir: PathBuf,
    history_dir: PathBuf,
    pin_backend: PinBackend,
    max_closed_images: usize,
    snip_hotkey: Hotkey,
    paste_hotkey: Hotkey,
    clipboard_hotkey: Hotkey,
    clipboard_history_enabled: bool,
    clipboard_max_items: usize,
    clipboard_history_dir: PathBuf,
    quick_save_path_hotkey: Hotkey,
    hotkey_backend: HotkeyBackend,
    ocr_base_url: String,
    ocr_model: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用的「绝对目录」：Windows 上 `/data` 没有盘符，不算绝对路径。
    /// 这里按宿主平台映射到真正绝对的路径，校验逻辑本身保持不变。
    #[cfg(windows)]
    fn test_dir(path: &str) -> PathBuf {
        PathBuf::from(format!("C:\\{}", path.trim_start_matches('/')))
    }
    #[cfg(not(windows))]
    fn test_dir(path: &str) -> PathBuf {
        PathBuf::from(path)
    }

    fn test_dir_str(path: &str) -> String {
        test_dir(path).display().to_string()
    }

    #[cfg(windows)]
    fn test_home() -> PathBuf {
        PathBuf::from("C:\\Users\\tester")
    }
    #[cfg(not(windows))]
    fn test_home() -> PathBuf {
        PathBuf::from("/home/tester")
    }

    fn draft_from(config: &Config, entry: &EntryStatus) -> Draft {
        Draft::with_home(config, entry, &[], Some(test_home()))
    }

    /// `Config` 已实现 `PartialEq`，整份比较即可：逐字段手写容易在新增
    /// 字段时漏掉比较，让测试假通过。
    fn assert_same_config(actual: &Config, expected: &Config) {
        assert_eq!(actual, expected);
    }

    #[test]
    fn default_config_round_trips_with_autostart_from_entry() {
        let config = Config::default();

        // 文件不存在 = 未启用：配置里的 autostart 即使是 true 也以文件为准。
        let draft = draft_from(&config, &EntryStatus::Missing);
        let rebuilt = draft.to_config().expect("默认配置应当总是合法");
        assert_same_config(&rebuilt, &config);

        // 条目存在（指向当前 exe）= 已启用：草稿勾选，配置生成时照文件写。
        let draft = draft_from(&config, &EntryStatus::Current);
        assert!(draft.autostart);
        let rebuilt = draft.to_config().expect("默认配置应当总是合法");
        assert!(rebuilt.autostart);
        assert_eq!(rebuilt.snip_hotkey, "F1");
        assert_eq!(rebuilt.paste_hotkey, "F3");
    }

    #[test]
    fn non_default_config_round_trips_through_draft() {
        // 覆盖三种输出、三种后端、0/50 两个边界、中文目录、自定义热键与 autostart 两种取值。
        for output in ["clipboard", "quick-save", "pin"] {
            for backend in ["auto", "wayland", "x11"] {
                for (max, autostart) in [(0usize, false), (50usize, true)] {
                    let config = Config {
                        default_output: output.into(),
                        quick_save_dir: test_dir("/data/图片/PinTool"),
                        history_dir: test_dir("/data/历史/截图"),
                        history_loop_areas: true,
                        pin_backend: backend.into(),
                        max_closed_images: max,
                        autostart,
                        screencast_restore_token: Some("wayland-token".into()),
                        snip_hotkey: "Ctrl+Shift+S".into(),
                        paste_hotkey: "Alt+F4".into(),
                        clipboard_hotkey: "Ctrl+Alt+V".into(),
                        clipboard_history_enabled: false,
                        clipboard_max_items: 123,
                        clipboard_history_dir: test_dir("/data/历史/剪贴板"),
                        quick_save_path_hotkey: "Ctrl+Shift+B".into(),
                        hotkey_backend: "gnome-custom".into(),
                        ocr_api_key: "test-key.1234".into(),
                        ocr_base_url: "https://example.com/v1/chat/completions".into(),
                        ocr_model: "custom-model".into(),
                        ocr_auto_copy: false,
                    };
                    let entry = if autostart {
                        EntryStatus::Current
                    } else {
                        EntryStatus::Missing
                    };

                    let rebuilt = draft_from(&config, &entry)
                        .to_config()
                        .unwrap_or_else(|errors| panic!("{output}/{backend}/{max}: {errors:?}"));

                    assert_same_config(&rebuilt, &config);
                }
            }
        }
    }

    /// 取某个字段的第一条错误文本，方便断言“错在哪个控件上”。
    fn message_for(errors: &[FieldError], field: Field) -> Option<&str> {
        errors
            .iter()
            .find(|err| err.field == field)
            .map(|err| err.message.as_str())
    }

    #[test]
    fn tilde_directories_expand_to_the_injected_home() {
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        draft.values.quick_save_dir = "  ~/图片/PinTool  ".into();
        draft.values.history_dir = "~".into();
        draft.values.clipboard_history_dir = "~/剪贴板缓存".into();

        let config = draft.to_config().expect("~ 形式应当被接受");

        assert_eq!(config.quick_save_dir, test_home().join("图片/PinTool"));
        assert_eq!(config.history_dir, test_home());
        assert_eq!(config.clipboard_history_dir, test_home().join("剪贴板缓存"));
    }

    #[test]
    fn tilde_backslash_directories_are_accepted_too() {
        // CFG-9：Windows 用户习惯写 `~\Pictures`；以前只识别 `~/`，
        // 这条输入会被误报成「不是绝对路径」。
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        draft.values.quick_save_dir = r"~\Pictures".into();

        let config = draft.to_config().expect("`~\\` 形式应当被接受");
        assert_eq!(config.quick_save_dir, test_home().join("Pictures"));
    }

    #[test]
    fn blank_directories_are_rejected_per_field() {
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        draft.values.quick_save_dir = "   ".into();
        draft.values.history_dir = String::new();
        draft.values.clipboard_history_dir = "\t".into();

        let errors = draft.to_config().expect_err("空目录必须被拒绝");

        let quick = message_for(&errors, Field::QuickSaveDir).expect("错误要落在 Quick Save 目录");
        let history = message_for(&errors, Field::HistoryDir).expect("错误要落在历史目录");
        let clipboard =
            message_for(&errors, Field::ClipboardHistoryDir).expect("错误要落在剪贴板历史目录");
        assert!(quick.contains("不能为空"), "{quick}");
        assert!(history.contains("不能为空"), "{history}");
        assert!(clipboard.contains("不能为空"), "{clipboard}");
    }

    #[test]
    fn relative_directories_are_rejected_after_expansion() {
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        draft.values.quick_save_dir = "图片/PinTool".into();
        // `~user` 不是支持的写法：不展开，按相对路径拒绝，而不是猜一个目录。
        draft.values.history_dir = "~other/历史".into();
        draft.values.clipboard_history_dir = "cache/clipboard".into();

        let errors = draft.to_config().expect_err("相对路径必须被拒绝");

        for field in [
            Field::QuickSaveDir,
            Field::HistoryDir,
            Field::ClipboardHistoryDir,
        ] {
            let message = message_for(&errors, field).expect("两个目录都要有各自的错误");
            assert!(message.contains("绝对路径"), "{field:?}: {message}");
        }

        // 没有主目录时 `~/x` 无法展开，同样必须报错而不是写进配置。
        let mut no_home = Draft::with_home(&Config::default(), &EntryStatus::Missing, &[], None);
        no_home.values.quick_save_dir = "~/图片".into();
        let errors = no_home.to_config().expect_err("无法展开的 ~ 必须被拒绝");
        assert!(message_for(&errors, Field::QuickSaveDir)
            .is_some_and(|message| message.contains("绝对路径")));
    }

    #[test]
    fn unknown_output_and_backend_are_field_errors_not_silent_fallbacks() {
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        draft.values.default_output = "success".into();
        draft.values.pin_backend = "gpu".into();
        draft.values.hotkey_backend = "magic".into();

        let errors = draft
            .to_config()
            .expect_err("未知枚举值必须拒绝，而不是回退");

        let output = message_for(&errors, Field::DefaultOutput).expect("错误要落在默认输出");
        let backend = message_for(&errors, Field::PinBackend).expect("错误要落在贴图后端");
        let hotkey_backend =
            message_for(&errors, Field::HotkeyBackend).expect("错误要落在热键后端");
        // 错误文本要带上用户写错的原值和可选值，否则用户不知道该怎么改。
        assert!(output.contains("success"), "{output}");
        assert!(output.contains("快速保存"), "{output}");
        assert!(backend.contains("gpu"), "{backend}");
        assert!(backend.contains("自动"), "{backend}");
        assert!(hotkey_backend.contains("magic"), "{hotkey_backend}");
        assert!(hotkey_backend.contains("GNOME"), "{hotkey_backend}");
        // 未知值绝不能出现在“会写出去”的字段里，也不能牵连无关字段。
        assert!(message_for(&errors, Field::QuickSaveDir).is_none());
    }

    #[test]
    fn hidden_backend_fields_are_still_validated_and_recoverable() {
        // CFG-7：Windows 上 pin_backend / hotkey_backend 的控件被隐藏，但字段照样
        // 写进 config.json。校验不能因为“看不见”就跳过，否则非法值会被原样写回，
        // 守护进程每次启动都得猜；同时「恢复默认」必须给出合法的回退值。
        let mut draft = draft_from(
            &Config {
                pin_backend: "gpu".into(),
                hotkey_backend: "magic".into(),
                ..Default::default()
            },
            &EntryStatus::Missing,
        );
        draft.values.max_closed_images = "7".into();
        assert!(draft.is_dirty());

        let errors = draft.errors();
        assert!(
            message_for(&errors, Field::PinBackend).is_some(),
            "{errors:?}"
        );
        assert!(
            message_for(&errors, Field::HotkeyBackend).is_some(),
            "{errors:?}"
        );
        assert!(!draft.can_save(), "非法值必须挡住保存，与平台无关");

        // 隐藏控件时唯一的出路是「恢复默认」或手工改文件，两条都必须得到合法值。
        draft.restore_defaults();
        let config = draft.to_config().expect("恢复默认后必须是合法配置");
        assert_eq!(config.pin_backend, Config::default().pin_backend);
        assert_eq!(config.hotkey_backend, Config::default().hotkey_backend);
        assert!(draft.errors().is_empty());
    }

    #[test]
    fn max_closed_images_must_be_within_range_without_clamping() {
        for (raw, ok) in [
            ("0", true),
            ("50", true),
            ("1", true),
            ("-1", false),
            ("51", false),
            ("1000", false),
            ("99999999999999999999", false),
            ("", false),
            ("两", false),
        ] {
            let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
            draft.values.max_closed_images = raw.into();

            let result = draft.to_config();
            if ok {
                let config = result.unwrap_or_else(|errors| panic!("{raw} 应被接受: {errors:?}"));
                assert_eq!(config.max_closed_images.to_string(), raw);
            } else {
                let errors = result.expect_err(&format!("{raw} 必须被拒绝"));
                let message = message_for(&errors, Field::MaxClosedImages)
                    .unwrap_or_else(|| panic!("{raw} 的错误要落在关闭恢复上限"));
                assert!(message.contains('0') && message.contains("50"), "{message}");
            }
        }
    }

    #[test]
    fn hotkeys_are_normalized_when_saved() {
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        draft.values.snip_hotkey = "  shift+ctrl+s ".into();
        draft.values.paste_hotkey = "alt+f4".into();
        draft.values.quick_save_path_hotkey = " ctrl+alt+b ".into();

        let config = draft.to_config().expect("合法热键应当通过");

        // 写进配置的是规范化形式，避免同一组合键出现多种写法。
        assert_eq!(config.snip_hotkey, "Ctrl+Shift+S");
        assert_eq!(config.paste_hotkey, "Alt+F4");
        assert_eq!(config.quick_save_path_hotkey, "Ctrl+Alt+B");
    }

    #[test]
    fn invalid_hotkeys_are_reported_on_their_own_field() {
        // 空串、只有修饰键、重复修饰键、未知键名、可打印键无修饰，都要落到对应动作上。
        for raw in ["", "Ctrl", "Ctrl+Ctrl+S", "F25", "S"] {
            let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
            draft.values.snip_hotkey = raw.into();

            let errors = draft.to_config().expect_err(&format!("{raw:?} 必须被拒绝"));

            assert!(
                message_for(&errors, Field::SnipHotkey).is_some(),
                "{raw:?} 的错误要落在截图热键：{errors:?}"
            );
            assert!(
                message_for(&errors, Field::PasteHotkey).is_none(),
                "{raw:?} 不应牵连贴图热键"
            );
        }

        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        draft.values.paste_hotkey = "PrintScren".into();
        let errors = draft.to_config().expect_err("拼错的键名必须被拒绝");
        assert!(message_for(&errors, Field::PasteHotkey).is_some());
    }

    #[test]
    fn quick_save_path_hotkey_rejects_reserved_and_global_conflicts() {
        // 非法写法、界面保留键都要落到该字段上。
        for raw in [
            "",
            "Ctrl+Ctrl+B",
            "B",
            "Ctrl+C",
            "Ctrl+S",
            "Ctrl+X",
            "Ctrl+V",
            "Ctrl+Z",
            "Ctrl+Shift+Z",
            "F3",
        ] {
            let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
            draft.values.quick_save_path_hotkey = raw.into();
            let errors = draft.to_config().expect_err(&format!("{raw:?} 必须被拒绝"));
            assert!(
                message_for(&errors, Field::QuickSavePathHotkey).is_some(),
                "{raw:?} 的错误要落在界面内快捷键：{errors:?}"
            );
        }

        // 与当前全局截图/贴图热键撞车时，两个相关字段都要标出来。
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        draft.values.quick_save_path_hotkey = "Shift+F1".into();
        draft.values.snip_hotkey = "Shift+F1".into();
        let errors = draft.to_config().expect_err("与全局截图热键冲突");
        assert!(message_for(&errors, Field::QuickSavePathHotkey).is_some());
        assert!(message_for(&errors, Field::SnipHotkey).is_some());

        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        draft.values.quick_save_path_hotkey = "Ctrl+Alt+F3".into();
        draft.values.paste_hotkey = "Ctrl+Alt+F3".into();
        let errors = draft.to_config().expect_err("与全局贴图热键冲突");
        assert!(message_for(&errors, Field::QuickSavePathHotkey).is_some());
        assert!(message_for(&errors, Field::PasteHotkey).is_some());
    }

    #[test]
    fn configuration_with_an_invalid_hotkey_opens_with_a_field_error() {
        // 配置里的非法热键不能被“打开窗口时静默修正”，否则用户永远不知道配置坏了。
        let config = Config {
            snip_hotkey: "Ctrl+Ctrl+S".into(),
            ..Default::default()
        };
        let draft = draft_from(&config, &EntryStatus::Missing);

        let errors = draft.errors();
        assert!(
            message_for(&errors, Field::SnipHotkey).is_some(),
            "{errors:?}"
        );
    }

    #[test]
    fn identical_hotkeys_are_reported_on_both_fields() {
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        // 语义相同、写法不同也必须算冲突：比较的是解析后的值。
        draft.values.snip_hotkey = "shift+ctrl+s".into();
        draft.values.paste_hotkey = "Ctrl+Shift+S".into();

        let errors = draft.to_config().expect_err("两个动作不能绑同一个组合键");

        for field in [Field::SnipHotkey, Field::PasteHotkey] {
            let message = message_for(&errors, field).expect("冲突要同时标在两个字段上");
            assert!(message.contains("同一个"), "{field:?}: {message}");
        }
    }

    #[test]
    fn same_key_with_different_modifiers_is_not_a_conflict() {
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        draft.values.snip_hotkey = "Ctrl+S".into();
        draft.values.paste_hotkey = "Alt+S".into();

        assert!(draft.to_config().is_ok());
    }

    #[test]
    fn autostart_checkbox_follows_the_desktop_file_not_the_config() {
        // 文件存在 + 配置 false：以文件为准，勾选并提示不一致。
        let config = Config {
            autostart: false,
            ..Default::default()
        };
        let draft = draft_from(&config, &EntryStatus::Current);
        assert!(draft.autostart, "文件存在时复选框必须为勾选");
        assert!(
            draft.hints().iter().any(|hint| hint.contains("不一致")),
            "{:?}",
            draft.hints()
        );

        // 文件缺失 + 配置 true：仍按文件显示为未勾选。
        let config = Config {
            autostart: true,
            ..Default::default()
        };
        let draft = draft_from(&config, &EntryStatus::Missing);
        assert!(!draft.autostart, "文件缺失时不能被配置“复活”");
        assert!(
            draft.hints().iter().any(|hint| hint.contains("不一致")),
            "{:?}",
            draft.hints()
        );
    }

    #[test]
    fn no_autostart_hint_when_config_and_file_agree() {
        for (autostart, entry) in [(true, EntryStatus::Current), (false, EntryStatus::Missing)] {
            let config = Config {
                autostart,
                ..Default::default()
            };
            let draft = draft_from(&config, &entry);
            assert!(
                draft.hints().is_empty(),
                "{autostart}/{entry:?}: {:?}",
                draft.hints()
            );
        }
    }

    #[test]
    fn stale_and_broken_entries_are_hinted_for_rewrite() {
        let draft = draft_from(
            &Config::default(),
            &EntryStatus::Stale {
                exec: PathBuf::from("/opt/old/pin-tool"),
            },
        );
        assert!(draft.autostart);
        let hints = draft.hints();
        assert!(
            hints.iter().any(|hint| hint.contains("/opt/old/pin-tool")),
            "{hints:?}"
        );
        assert!(hints.iter().any(|hint| hint.contains("保存")), "{hints:?}");

        let draft = draft_from(
            &Config::default(),
            &EntryStatus::Broken {
                reason: "缺少 Exec".into(),
            },
        );
        assert!(draft.autostart, "损坏的条目仍然存在，不能被当成未启用");
        assert!(
            draft.hints().iter().any(|hint| hint.contains("重写")),
            "{:?}",
            draft.hints()
        );
    }

    #[test]
    fn load_warnings_are_kept_for_the_banner() {
        let warnings = vec!["配置解析失败（EOF），使用默认值".to_string()];
        let draft = Draft::with_home(
            &Config::default(),
            &EntryStatus::Missing,
            &warnings,
            Some(test_home()),
        );

        assert_eq!(draft.hints(), warnings);
    }

    #[test]
    fn saving_uses_the_file_state_even_when_the_checkbox_disagrees() {
        // 配置说开着、文件其实不在：即使窗口层的复选框还是 true，也不能写出 autostart=true。
        let config = Config {
            autostart: true,
            ..Default::default()
        };
        let mut draft = draft_from(&config, &EntryStatus::Missing);
        draft.autostart = true;

        assert!(!draft.to_config().unwrap().autostart);
    }

    #[test]
    fn applying_autostart_updates_the_state_without_touching_the_draft() {
        let config = Config {
            autostart: false,
            ..Default::default()
        };
        let mut draft = draft_from(&config, &EntryStatus::Current);
        draft.values.quick_save_dir = test_dir_str("/data/未保存");

        // 用户点了取消勾选：窗口层删条目、只改磁盘配置的 autostart 字段。
        draft.mark_autostart_applied(false);

        assert!(!draft.autostart);
        assert!(
            draft.hints().iter().all(|hint| !hint.contains("不一致")),
            "点击后两边已经一致，提示应消失：{:?}",
            draft.hints()
        );
        let config = draft.to_config().unwrap();
        assert!(!config.autostart);
        // 点击自启只改 autostart，其它草稿仍然保留，等用户点保存。
        assert_eq!(config.quick_save_dir, test_dir("/data/未保存"));
    }

    /// 一份所有字段都非默认的配置，用来验证“只改一个字段”与恢复默认。
    fn custom_config() -> Config {
        Config {
            default_output: "quick-save".into(),
            quick_save_dir: test_dir("/data/自定义/PinTool"),
            history_dir: test_dir("/data/自定义/历史"),
            history_loop_areas: true,
            pin_backend: "wayland".into(),
            max_closed_images: 7,
            autostart: true,
            screencast_restore_token: Some("screencast-token".into()),
            snip_hotkey: "Ctrl+Shift+S".into(),
            paste_hotkey: "Alt+F4".into(),
            clipboard_hotkey: "Ctrl+Alt+V".into(),
            clipboard_history_enabled: false,
            clipboard_max_items: 123,
            clipboard_history_dir: test_dir("/data/自定义/剪贴板历史"),
            quick_save_path_hotkey: "Ctrl+Alt+B".into(),
            hotkey_backend: "gnome-custom".into(),
            ocr_api_key: "abcd1234.efgh5678".into(),
            ocr_base_url: "https://open.bigmodel.cn/api/paas/v4/chat/completions".into(),
            ocr_model: "glm-4.6v-flash".into(),
            ocr_auto_copy: false,
        }
    }

    #[test]
    fn editing_one_field_changes_only_that_field_and_keeps_the_token() {
        type Edit = Box<dyn Fn(&mut Draft)>;
        type Expect = Box<dyn Fn(&mut Config)>;
        let cases: Vec<(&str, Edit, Expect)> = vec![
            (
                "default_output",
                Box::new(|draft| draft.values.default_output = "pin".into()),
                Box::new(|config| config.default_output = "pin".into()),
            ),
            (
                "quick_save_dir",
                Box::new(|draft| draft.values.quick_save_dir = test_dir_str("/data/新目录")),
                Box::new(|config| config.quick_save_dir = test_dir("/data/新目录")),
            ),
            (
                "history_dir",
                Box::new(|draft| draft.values.history_dir = test_dir_str("/data/新历史")),
                Box::new(|config| config.history_dir = test_dir("/data/新历史")),
            ),
            (
                "clipboard_history_dir",
                Box::new(|draft| {
                    draft.values.clipboard_history_dir = test_dir_str("/data/新剪贴板缓存")
                }),
                Box::new(|config| config.clipboard_history_dir = test_dir("/data/新剪贴板缓存")),
            ),
            (
                "history_loop_areas",
                Box::new(|draft| draft.values.history_loop_areas = false),
                Box::new(|config| config.history_loop_areas = false),
            ),
            (
                "pin_backend",
                Box::new(|draft| draft.values.pin_backend = "x11".into()),
                Box::new(|config| config.pin_backend = "x11".into()),
            ),
            (
                "max_closed_images",
                Box::new(|draft| draft.values.max_closed_images = "50".into()),
                Box::new(|config| config.max_closed_images = 50),
            ),
            (
                "snip_hotkey",
                Box::new(|draft| draft.values.snip_hotkey = "F9".into()),
                Box::new(|config| config.snip_hotkey = "F9".into()),
            ),
            (
                "paste_hotkey",
                Box::new(|draft| draft.values.paste_hotkey = "F10".into()),
                Box::new(|config| config.paste_hotkey = "F10".into()),
            ),
            (
                "hotkey_backend",
                Box::new(|draft| draft.values.hotkey_backend = "portal".into()),
                Box::new(|config| config.hotkey_backend = "portal".into()),
            ),
            (
                "ocr_api_key",
                // 尾随空白必须在保存时被 trim，否则 Authorization 头会失效。
                Box::new(|draft| draft.values.ocr_api_key = "  new-key.1234  ".into()),
                Box::new(|config| config.ocr_api_key = "new-key.1234".into()),
            ),
            (
                "ocr_base_url",
                // 只写 base 地址也要落成完整端点。
                Box::new(|draft| draft.values.ocr_base_url = "https://example.com/v1/".into()),
                Box::new(|config| {
                    config.ocr_base_url = "https://example.com/v1/chat/completions".into()
                }),
            ),
            (
                "ocr_model",
                Box::new(|draft| draft.values.ocr_model = " qwen-vl-ocr ".into()),
                Box::new(|config| config.ocr_model = "qwen-vl-ocr".into()),
            ),
            (
                "ocr_auto_copy",
                Box::new(|draft| draft.values.ocr_auto_copy = true),
                Box::new(|config| config.ocr_auto_copy = true),
            ),
        ];

        let base = custom_config();
        for (name, edit_draft, edit_expectation) in cases {
            let mut draft = draft_from(&base, &EntryStatus::Current);
            edit_draft(&mut draft);

            let mut expected = base.clone();
            edit_expectation(&mut expected);

            let actual = draft
                .to_config()
                .unwrap_or_else(|errors| panic!("{name} 的修改应当合法：{errors:?}"));
            assert_same_config(&actual, &expected);
            assert_eq!(
                actual.screencast_restore_token.as_deref(),
                Some("screencast-token"),
                "{name}：内部令牌必须原样保留"
            );
        }
    }

    #[test]
    fn ocr_endpoint_and_model_are_validated() {
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);

        draft.values.ocr_base_url = "open.bigmodel.cn/api/paas/v4".into();
        let errors = draft.errors();
        assert_eq!(
            message_for(&errors, Field::OcrBaseUrl),
            Some("接口地址必须以 http:// 或 https:// 开头"),
            "漏写协议头要能定位到地址字段"
        );
        assert!(!draft.can_save());

        // 只写 base 地址是合法的，保存时补全。
        draft.values.ocr_base_url = "https://open.bigmodel.cn/api/paas/v4".into();
        draft.values.ocr_model = "   ".into();
        let errors = draft.errors();
        assert_eq!(
            message_for(&errors, Field::OcrModel),
            Some("模型名不能为空")
        );

        draft.values.ocr_model = "glm 4v".into();
        let errors = draft.errors();
        assert_eq!(
            message_for(&errors, Field::OcrModel),
            Some("模型名里不能有空格")
        );

        draft.values.ocr_model = "glm-4v-flash".into();
        assert!(draft.errors().is_empty());
        assert!(draft.can_save());
    }

    #[test]
    fn super_and_printscreen_hotkeys_produce_warnings_not_errors() {
        // 这两类键常被桌面环境占用：界面要提醒，但不能因此禁止保存
        // （用户可能确实想在 X11 会话里使用它们）。
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        draft.values.snip_hotkey = "PrintScreen".into();
        draft.values.paste_hotkey = "Super+F5".into();

        assert!(draft.errors().is_empty(), "警告不能变成校验错误");
        assert!(draft.can_save(), "有警告时仍应允许保存");

        let warnings = draft.hotkey_warnings();
        let snip = warnings
            .iter()
            .find(|(field, _)| *field == Field::SnipHotkey)
            .map(|(_, message)| message.as_str())
            .expect("PrintScreen 要有警告");
        assert!(
            snip.contains("PrintScreen") && snip.contains("占用"),
            "{snip}"
        );

        let paste = warnings
            .iter()
            .find(|(field, _)| *field == Field::PasteHotkey)
            .map(|(_, message)| message.as_str())
            .expect("Super 组合要有警告");
        assert!(paste.contains("Super"), "{paste}");

        // 普通组合键不应该凭空多出警告。
        draft.values.snip_hotkey = "Ctrl+S".into();
        draft.values.paste_hotkey = "Alt+F4".into();
        assert!(draft.hotkey_warnings().is_empty());
    }

    #[test]
    fn invalid_hotkeys_do_not_produce_extra_warnings() {
        // 已经报错的字段只显示错误；再叠一条“可能被占用”的警告只会让用户困惑。
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        draft.values.snip_hotkey = "PrinScreen".into();
        draft.values.paste_hotkey = "Ctrl+Super".into();

        assert!(!draft.errors().is_empty());
        assert!(draft.hotkey_warnings().is_empty());
    }

    #[test]
    fn saving_resyncs_autostart_after_external_creation_or_deletion() {
        // 打开窗口后用户用桌面工具新增了自启条目：保存时必须写 autostart=true。
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);
        assert!(!draft.autostart);

        draft.sync_autostart_entry(EntryStatus::Current);

        assert!(draft.autostart, "外部创建条目后复选框要同步为勾选");
        assert!(
            draft.to_config().expect("默认配置合法").autostart,
            "保存前同步后必须按当前文件状态写配置"
        );
        assert!(draft.hints().iter().all(|hint| !hint.contains("不一致")));

        // 反过来：打开时文件存在，之后被外部删除，保存不能把它写回 true。
        let config = Config {
            autostart: true,
            ..Default::default()
        };
        let mut draft = draft_from(&config, &EntryStatus::Current);
        assert!(draft.autostart);

        draft.sync_autostart_entry(EntryStatus::Missing);

        assert!(!draft.autostart);
        assert!(!draft.to_config().expect("默认配置合法").autostart);
    }

    #[test]
    fn sync_autostart_keeps_stale_and_broken_details_for_hints() {
        // 同步不丢弃条目细节：外部把 Exec 改成别的路径后，界面仍要提示“会更新”。
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);

        draft.sync_autostart_entry(EntryStatus::Stale {
            exec: PathBuf::from("/opt/old/pin-tool"),
        });

        assert!(draft.autostart);
        assert!(draft
            .hints()
            .iter()
            .any(|hint| hint.contains("/opt/old/pin-tool")));
    }

    #[test]
    fn new_draft_is_clean_and_edits_become_dirty() {
        let base = custom_config();
        let draft = draft_from(&base, &EntryStatus::Current);

        assert!(!draft.is_dirty(), "刚打开时不应该有未保存修改");
        assert!(!draft.can_save(), "无修改时保存必须禁用");

        let mut edited = draft_from(&base, &EntryStatus::Current);
        edited.values.history_loop_areas = !base.history_loop_areas;
        assert!(edited.is_dirty());
        assert!(edited.can_save());

        // 改成非法值时仍然 dirty，但保存必须被校验挡住。
        edited.values.quick_save_dir = "相对路径".into();
        assert!(edited.is_dirty());
        assert!(!edited.can_save());
    }

    #[test]
    fn autostart_toggles_do_not_make_the_draft_dirty() {
        // 打开时文件存在、配置 false：复选框与配置不同，但这不算“未保存修改”。
        let base = Config {
            autostart: false,
            ..custom_config()
        };
        let mut draft = draft_from(&base, &EntryStatus::Current);
        assert!(draft.autostart);
        assert!(!draft.is_dirty());

        draft.autostart = false;
        assert!(!draft.is_dirty(), "拨动自启复选框不应产生未保存修改");

        draft.mark_autostart_applied(true);
        assert!(!draft.is_dirty());
    }

    #[test]
    fn restoring_defaults_resets_config_fields_but_keeps_token_and_autostart() {
        let base = custom_config();
        // 配置说关闭、文件存在：以文件为准，恢复默认也不能把它关掉。
        let base = Config {
            autostart: false,
            ..base
        };
        let mut draft = draft_from(&base, &EntryStatus::Current);

        draft.restore_defaults();

        let defaults = Config::default();
        let restored = draft.to_config().expect("恢复默认后一定是合法配置");

        assert_eq!(restored.default_output, defaults.default_output);
        assert_eq!(restored.quick_save_dir, defaults.quick_save_dir);
        assert_eq!(restored.history_dir, defaults.history_dir);
        assert_eq!(
            restored.clipboard_history_dir,
            defaults.clipboard_history_dir
        );
        assert_eq!(restored.history_loop_areas, defaults.history_loop_areas);
        assert_eq!(restored.pin_backend, defaults.pin_backend);
        assert_eq!(restored.max_closed_images, defaults.max_closed_images);
        assert_eq!(restored.snip_hotkey, "F1");
        assert_eq!(restored.paste_hotkey, "F3");
        assert_eq!(restored.clipboard_hotkey, "Alt+V");
        assert!(!restored.clipboard_history_enabled);
        assert_eq!(restored.clipboard_max_items, 500);
        assert_eq!(restored.quick_save_path_hotkey, "Ctrl+B");
        // 内部令牌不在界面上，恢复默认不能把它清掉。
        assert_eq!(
            restored.screencast_restore_token.as_deref(),
            Some("screencast-token")
        );
        // 自启是系统状态，不随“恢复默认”变化。
        assert!(restored.autostart);
        assert!(draft.autostart);
        // 从非默认配置恢复默认必然产生未保存修改。
        assert!(draft.is_dirty());
    }

    #[test]
    fn clipboard_history_fields_validate_ranges_and_hotkey_conflicts() {
        let base = Config::default();
        let mut draft = draft_from(&base, &EntryStatus::Missing);
        draft.values.clipboard_max_items = "0".into();
        assert!(message_for(&draft.errors(), Field::ClipboardMaxItems).is_some());
        draft.values.clipboard_max_items = "5001".into();
        assert!(message_for(&draft.errors(), Field::ClipboardMaxItems).is_some());
        draft.values.clipboard_max_items = "5000".into();
        assert!(draft.errors().is_empty());
        draft.values.clipboard_history_dir = "relative/cache".into();
        assert!(message_for(&draft.errors(), Field::ClipboardHistoryDir).is_some());
        draft.values.clipboard_history_dir = test_dir_str("/data/clipboard-cache");
        assert!(draft.errors().is_empty());

        draft.values.clipboard_hotkey = "F1".into();
        let errors = draft.errors();
        assert!(message_for(&errors, Field::ClipboardHotkey).is_some());
        assert!(message_for(&errors, Field::SnipHotkey).is_some());
    }

    #[test]
    fn restoring_defaults_on_a_default_draft_stays_clean() {
        let mut draft = draft_from(&Config::default(), &EntryStatus::Missing);

        draft.restore_defaults();

        assert!(!draft.is_dirty());
        assert_eq!(draft.values.snip_hotkey, "F1");
        assert_eq!(draft.values.paste_hotkey, "F3");
        assert_eq!(draft.values.quick_save_path_hotkey, "Ctrl+B");
    }
}
