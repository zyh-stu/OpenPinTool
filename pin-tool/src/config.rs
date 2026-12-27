use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// 允许 `assert_eq!` 直接比较整份配置：测试与「配置是否真的变了」的判断
/// 都不必再手写逐字段比较（新增字段时不会漏掉某项）。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// 每个字段都必须有 serde 默认值：用户手写精简配置（或旧版本写出的文件）
    /// 缺字段时整份解析失败，会把**所有**设置一起退回默认值，再保存就永久丢失。
    #[serde(default = "default_save_dir")]
    pub quick_save_dir: PathBuf,
    #[serde(default = "default_output")]
    pub default_output: String,
    #[serde(default)]
    pub screencast_restore_token: Option<String>,
    /// 贴图窗口后端：`"auto"`（Wayland 会话下用 XWayland，可置顶、不占 Dock）、
    /// `"wayland"`（原生 1:1，但失去置顶）或 `"x11"`。
    /// (XWayland honors always-on-top, at the cost of fractional scaling).
    #[serde(default = "default_pin_backend")]
    pub pin_backend: String,
    /// 截图历史的根目录。默认放在 XDG 数据目录，避免清缓存时丢历史。
    #[serde(default = "default_history_dir")]
    pub history_dir: PathBuf,
    #[serde(default)]
    pub history_loop_areas: bool,
    /// 关闭后仍可通过粘贴恢复的贴图数量。
    #[serde(default = "default_max_closed_images")]
    pub max_closed_images: usize,
    /// 开机自启的持久化记录。实际是否生效以 XDG autostart 文件为准；
    /// 这里保存选择是为了让 `pin-tool config`、备份和 dotfiles 看得到。
    #[serde(default)]
    pub autostart: bool,
    /// 截图全局热键，人类可读组合键（如 `F1` / `Ctrl+Shift+S`）。
    /// 保持字符串而不是结构体：旧配置缺字段时用 serde 默认值补齐，
    /// 非法值留给首选项模型报错、守护进程回退，不影响整份配置解析。
    #[serde(default = "default_snip_hotkey", alias = "hotkey_snip")]
    pub snip_hotkey: String,
    /// 贴图全局热键，规则同 `snip_hotkey`。
    #[serde(default = "default_paste_hotkey", alias = "hotkey_paste")]
    pub paste_hotkey: String,
    /// 剪贴板历史面板的全局热键（默认 Alt+V，首选项可改绑）。
    ///
    /// 这是第三个全局动作：只负责打开/切换历史面板，不改变截图/贴图语义。
    #[serde(default = "default_clipboard_hotkey")]
    pub clipboard_hotkey: String,
    /// 是否启用剪贴板历史（默认关闭）。关闭时守护进程不启动系统剪贴板监听，
    /// 也不写入新记录；已有条目保留（查看/清空走面板、首选项或 CLI）。
    /// 首选项打开开关并保存后立即生效，配置会保留到下次启动。
    #[serde(default = "default_clipboard_history_enabled")]
    pub clipboard_history_enabled: bool,
    /// 剪贴板历史最多保留的条数（默认 500）；总容量上限固定 200MB。
    #[serde(default = "default_clipboard_max_items")]
    pub clipboard_max_items: usize,
    /// 剪贴板历史数据目录（`index.json` 与 `blobs/`）。默认放在平台本地数据目录，
    /// 可在首选项修改；修改只影响之后的读写，不自动迁移或删除旧目录。
    #[serde(default = "default_clipboard_history_dir")]
    pub clipboard_history_dir: PathBuf,
    /// 截图界面内「快速保存并复制路径」快捷键（默认 `Ctrl+B`）。
    ///
    /// 它只在截图覆盖层内生效，不是全局热键；非法或与界面保留键/全局热键
    /// 冲突时由截图进程回退默认值并记日志，不影响整份配置解析。
    #[serde(default = "default_quick_save_path_hotkey")]
    pub quick_save_path_hotkey: String,
    /// 全局热键后端：`auto` / `portal` / `gnome-custom`。
    ///
    /// - `auto`：GNOME 桌面用自定义快捷键（应用网格里也能触发），其他桌面走
    ///   XDG GlobalShortcuts portal（Wayland）或 XGrabKey（X11）；
    /// - `portal`：强制走 portal / X11，保留旧行为；
    /// - `gnome-custom`：强制用 GNOME 自定义快捷键，非 GNOME 桌面会报错并回退 auto。
    ///
    /// 为什么需要单独的后端：GNOME 50 的 portal 只按 `NORMAL` 动作模式注册，
    /// 打开应用网格（OVERVIEW）时不会投递热键；自定义快捷键由 GSD 以
    /// `NORMAL | OVERVIEW` 注册，应用网格里也能触发。
    #[serde(default = "default_hotkey_backend")]
    pub hotkey_backend: String,
    /// OCR 使用的 API Key（默认智谱开放平台）。空字符串表示未配置。
    ///
    /// 与 `screencast_restore_token` 一样明文落在 config.json：再引入
    /// keyring/DPAPI 需要双平台分支，收益不如把「`pin-tool config` 打码」
    /// 这类低成本止损做扎实。环境变量 `PIN_TOOL_OCR_API_KEY` 可覆盖，不落盘。
    ///
    /// 兼容早期字段名 `glm_api_key`（2026-10-31 首日版本）。
    #[serde(default, alias = "glm_api_key")]
    pub ocr_api_key: String,
    /// OCR 接口地址。默认智谱；任何 OpenAI 兼容的 `/chat/completions` 都可以。
    ///
    /// 允许只写到 base（如 `https://dashscope.aliyuncs.com/compatible-mode/v1`），
    /// 保存时会自动补成完整 endpoint。
    #[serde(default = "default_ocr_base_url")]
    pub ocr_base_url: String,
    /// OCR 模型名（`glm-4.6v-flash` / `qwen-vl-ocr` / 本地模型名…）。
    #[serde(default = "default_ocr_model")]
    pub ocr_model: String,
    /// 识别成功后是否自动复制到剪贴板（默认开，首选项可关）。
    #[serde(default = "default_ocr_auto_copy")]
    pub ocr_auto_copy: bool,
}

fn default_ocr_base_url() -> String {
    crate::ocr::DEFAULT_ENDPOINT.to_string()
}

fn default_output() -> String {
    "clipboard".into()
}

fn default_ocr_model() -> String {
    crate::ocr::DEFAULT_MODEL.to_string()
}

fn default_pin_backend() -> String {
    "auto".into()
}

fn default_hotkey_backend() -> String {
    "auto".into()
}

fn default_ocr_auto_copy() -> bool {
    true
}

fn default_max_closed_images() -> usize {
    1
}

fn default_snip_hotkey() -> String {
    crate::hotkey::DEFAULT_SNIP_HOTKEY.into()
}

fn default_paste_hotkey() -> String {
    crate::hotkey::DEFAULT_PASTE_HOTKEY.into()
}

fn default_clipboard_hotkey() -> String {
    crate::hotkey::DEFAULT_CLIPBOARD_HOTKEY.into()
}

fn default_clipboard_history_enabled() -> bool {
    false
}

fn default_clipboard_max_items() -> usize {
    crate::clipboard_history::DEFAULT_MAX_ITEMS
}

fn default_quick_save_path_hotkey() -> String {
    crate::hotkey::DEFAULT_QUICK_SAVE_PATH_HOTKEY.into()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            quick_save_dir: default_save_dir(),
            default_output: default_output(),
            screencast_restore_token: None,
            pin_backend: default_pin_backend(),
            history_dir: default_history_dir(),
            history_loop_areas: false,
            max_closed_images: default_max_closed_images(),
            autostart: false,
            snip_hotkey: default_snip_hotkey(),
            paste_hotkey: default_paste_hotkey(),
            clipboard_hotkey: default_clipboard_hotkey(),
            clipboard_history_enabled: default_clipboard_history_enabled(),
            clipboard_max_items: default_clipboard_max_items(),
            clipboard_history_dir: default_clipboard_history_dir(),
            quick_save_path_hotkey: default_quick_save_path_hotkey(),
            hotkey_backend: default_hotkey_backend(),
            ocr_api_key: String::new(),
            ocr_base_url: default_ocr_base_url(),
            ocr_model: default_ocr_model(),
            ocr_auto_copy: default_ocr_auto_copy(),
        }
    }
}

/// 平台目录的输入集合。
///
/// 运行期用 [`Dirs::system`] 从 `dirs` 与 `XDG_RUNTIME_DIR` 取值；测试注入假路径，
/// 因此可以在不触碰真实用户目录的情况下断言两个平台的布局。
/// Windows 上配置留在漫游 `%APPDATA%`，历史/运行时/缓存放本机 `%LOCALAPPDATA%`，
/// 避免几百 MB 截图跟着漫游配置同步；Linux 继续沿用 XDG 路径。
struct Dirs {
    config: Option<PathBuf>,
    data: Option<PathBuf>,
    #[cfg_attr(not(windows), allow(dead_code))]
    data_local: Option<PathBuf>,
    cache: Option<PathBuf>,
    pictures: Option<PathBuf>,
    home: Option<PathBuf>,
    #[cfg_attr(windows, allow(dead_code))]
    runtime_env: Option<PathBuf>,
    temp: PathBuf,
}

impl Dirs {
    fn system() -> Self {
        Self {
            config: dirs::config_dir(),
            data: dirs::data_dir(),
            data_local: dirs::data_local_dir(),
            cache: dirs::cache_dir(),
            pictures: dirs::picture_dir(),
            home: dirs::home_dir(),
            runtime_env: std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
            temp: std::env::temp_dir(),
        }
    }

    fn save_dir(&self) -> PathBuf {
        self.pictures
            .clone()
            .or_else(|| self.home.clone())
            .unwrap_or_else(|| PathBuf::from("."))
            .join("PinTool")
    }

    fn config_path(&self) -> PathBuf {
        self.config
            .clone()
            .or_else(|| self.home.clone())
            .unwrap_or_else(|| PathBuf::from("."))
            .join("pin-tool")
            .join("config.json")
    }

    fn history_dir(&self) -> PathBuf {
        #[cfg(windows)]
        let root = self.data_local.clone().or_else(|| self.data.clone());
        #[cfg(not(windows))]
        let root = self.data.clone().or_else(|| self.data_local.clone());

        root.or_else(|| self.home.clone())
            .unwrap_or_else(|| PathBuf::from("."))
            .join("pin-tool")
            .join("history")
    }

    /// 剪贴板历史独立目录：与截图历史分开，两套清理互不影响。
    fn clipboard_history_dir(&self) -> PathBuf {
        #[cfg(windows)]
        let root = self.data_local.clone().or_else(|| self.data.clone());
        #[cfg(not(windows))]
        let root = self.data.clone().or_else(|| self.data_local.clone());

        root.or_else(|| self.home.clone())
            .unwrap_or_else(|| PathBuf::from("."))
            .join("pin-tool")
            .join("clipboard-history")
    }

    fn runtime_dir(&self) -> PathBuf {
        #[cfg(windows)]
        {
            self.data_local
                .clone()
                .or_else(|| self.data.clone())
                .or_else(|| self.home.clone())
                .unwrap_or_else(|| PathBuf::from("."))
                .join("pin-tool")
                .join("runtime")
        }
        #[cfg(not(windows))]
        {
            self.runtime_env
                .clone()
                .unwrap_or_else(|| self.temp.clone())
                .join(self.unix_runtime_name())
        }
    }

    /// Unix 运行时目录/锁文件的文件名。
    ///
    /// 正常会话固定 `pin-tool`（路径与 DESIGN 记录一致）；没有
    /// `XDG_RUNTIME_DIR`、落到共享临时目录时带上 euid，做到按用户隔离：
    /// 其他用户无法预置同名目录，`ensure_runtime_dir` 的属主校验才有意义。
    /// 用 euid 而不是 `USER`/`USERNAME` 环境变量（后者可被父进程改写）。
    #[cfg(not(windows))]
    fn unix_runtime_name(&self) -> String {
        if self.runtime_env.is_some() {
            return "pin-tool".to_string();
        }
        #[cfg(unix)]
        {
            format!("pin-tool-{}", unsafe { libc::geteuid() })
        }
        #[cfg(not(unix))]
        {
            "pin-tool".to_string()
        }
    }

    fn lock_path(&self) -> PathBuf {
        #[cfg(windows)]
        {
            self.runtime_dir().join("pin-tool.lock")
        }
        #[cfg(not(windows))]
        {
            self.runtime_env
                .clone()
                .unwrap_or_else(|| self.temp.clone())
                .join(format!("{}.lock", self.unix_runtime_name()))
        }
    }

    fn cache_dir(&self) -> PathBuf {
        self.cache
            .clone()
            .unwrap_or_else(|| self.temp.clone())
            .join("pin-tool")
    }
}

/// 确保运行时目录存在，并且只有当前用户能访问。
///
/// `XDG_RUNTIME_DIR` 缺失时会回退到 `/tmp/pin-tool`：共享临时目录里，其他用户
/// 可能预先创建同名目录并放入关闭栈记录、贴图注册表或伪造的 `snip-active`。
/// 受害进程随后会按记录删除任意文件、读取临时截图或永久降层。因此这里统一：
/// - 目录必须是真实目录（拒绝符号链接）；
/// - 属主必须是当前用户；
/// - 权限收紧到 0700。
///
/// 正常桌面会话的 `XDG_RUNTIME_DIR` 本身是 0700，这一步通常只是把历史上用
/// 默认 umask 创建的 `pin-tool` 子目录从 0775 收紧。
pub fn ensure_runtime_dir() -> std::io::Result<PathBuf> {
    let dir = runtime_dir();
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        // symlink_metadata 不跟随链接：/tmp/pin-tool 被换成指向别处的链接时直接拒绝。
        let meta = std::fs::symlink_metadata(&dir)?;
        if !meta.is_dir() {
            return Err(std::io::Error::other(format!(
                "运行时路径不是普通目录：{}",
                dir.display()
            )));
        }
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(std::io::Error::other(format!(
                "运行时目录属于 uid {}，不是当前用户 {euid}：{}",
                meta.uid(),
                dir.display()
            )));
        }
        if meta.permissions().mode() & 0o777 != 0o700 {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(dir)
}

pub fn default_save_dir() -> PathBuf {
    Dirs::system().save_dir()
}

pub fn default_history_dir() -> PathBuf {
    Dirs::system().history_dir()
}

/// 剪贴板历史的默认目录（Linux `$XDG_DATA_HOME/pin-tool/clipboard-history`，
/// Windows `%LOCALAPPDATA%\pin-tool\clipboard-history`）。
pub fn default_clipboard_history_dir() -> PathBuf {
    Dirs::system().clipboard_history_dir()
}

/// 当前配置生效的剪贴板历史目录（读取配置并展开 `~`）。
pub fn clipboard_history_dir() -> PathBuf {
    load().clipboard_history_dir
}

pub fn config_path() -> PathBuf {
    Dirs::system().config_path()
}

/// 本程序专用的运行时目录（snip-active、state.json、pins/ 等）。
pub fn runtime_dir() -> PathBuf {
    Dirs::system().runtime_dir()
}

pub fn lock_path() -> PathBuf {
    Dirs::system().lock_path()
}

pub fn cache_dir() -> PathBuf {
    Dirs::system().cache_dir()
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[cfg(windows)]
    fn fake() -> Dirs {
        Dirs {
            config: Some(PathBuf::from("C:\\Users\\u\\AppData\\Roaming")),
            data: Some(PathBuf::from("C:\\Users\\u\\AppData\\Roaming")),
            data_local: Some(PathBuf::from("C:\\Users\\u\\AppData\\Local")),
            cache: Some(PathBuf::from("C:\\Users\\u\\AppData\\Local")),
            pictures: None,
            home: Some(PathBuf::from("C:\\Users\\u")),
            runtime_env: None,
            temp: PathBuf::from("C:\\Temp"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn config_stays_in_roaming_but_history_and_runtime_go_local() {
        let d = fake();
        assert_eq!(
            d.config_path(),
            PathBuf::from("C:\\Users\\u\\AppData\\Roaming\\pin-tool\\config.json")
        );
        assert_eq!(
            d.history_dir(),
            PathBuf::from("C:\\Users\\u\\AppData\\Local\\pin-tool\\history")
        );
        assert_eq!(
            d.clipboard_history_dir(),
            PathBuf::from("C:\\Users\\u\\AppData\\Local\\pin-tool\\clipboard-history")
        );
        assert_eq!(
            d.runtime_dir(),
            PathBuf::from("C:\\Users\\u\\AppData\\Local\\pin-tool\\runtime")
        );
        assert_eq!(
            d.lock_path(),
            PathBuf::from("C:\\Users\\u\\AppData\\Local\\pin-tool\\runtime\\pin-tool.lock")
        );
        assert_eq!(
            d.cache_dir(),
            PathBuf::from("C:\\Users\\u\\AppData\\Local\\pin-tool")
        );
    }

    #[cfg(windows)]
    #[test]
    fn local_appdata_falls_back_to_roaming_then_home() {
        let mut d = fake();
        d.data_local = None;
        assert_eq!(
            d.history_dir(),
            PathBuf::from("C:\\Users\\u\\AppData\\Roaming\\pin-tool\\history")
        );
        assert_eq!(
            d.clipboard_history_dir(),
            PathBuf::from("C:\\Users\\u\\AppData\\Roaming\\pin-tool\\clipboard-history")
        );
        d.data = None;
        assert_eq!(
            d.history_dir(),
            PathBuf::from("C:\\Users\\u\\pin-tool\\history")
        );
        assert_eq!(
            d.clipboard_history_dir(),
            PathBuf::from("C:\\Users\\u\\pin-tool\\clipboard-history")
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn linux_layout_is_unchanged() {
        let mut d = Dirs {
            config: Some(PathBuf::from("/home/u/.config")),
            data: Some(PathBuf::from("/home/u/.local/share")),
            data_local: Some(PathBuf::from("/home/u/.local/share")),
            cache: Some(PathBuf::from("/home/u/.cache")),
            pictures: None,
            home: Some(PathBuf::from("/home/u")),
            runtime_env: Some(PathBuf::from("/run/user/1000")),
            temp: PathBuf::from("/tmp"),
        };
        assert_eq!(
            d.config_path(),
            PathBuf::from("/home/u/.config/pin-tool/config.json")
        );
        assert_eq!(
            d.history_dir(),
            PathBuf::from("/home/u/.local/share/pin-tool/history")
        );
        assert_eq!(
            d.clipboard_history_dir(),
            PathBuf::from("/home/u/.local/share/pin-tool/clipboard-history")
        );
        assert_eq!(d.runtime_dir(), PathBuf::from("/run/user/1000/pin-tool"));
        assert_eq!(d.lock_path(), PathBuf::from("/run/user/1000/pin-tool.lock"));
        assert_eq!(d.cache_dir(), PathBuf::from("/home/u/.cache/pin-tool"));
        assert_eq!(d.save_dir(), PathBuf::from("/home/u/PinTool"));

        // 没有 XDG_RUNTIME_DIR：落到 /tmp 时必须按用户隔离，不能共用 pin-tool。
        d.runtime_env = None;
        #[cfg(unix)]
        let isolated = format!("pin-tool-{}", unsafe { libc::geteuid() });
        #[cfg(not(unix))]
        let isolated = "pin-tool".to_string();
        assert_eq!(d.runtime_dir(), PathBuf::from("/tmp").join(&isolated));
        assert_eq!(
            d.lock_path(),
            PathBuf::from("/tmp").join(format!("{isolated}.lock"))
        );
    }
}

/// 读取 `PIN_TOOL_<suffix>` 环境变量；未设置时返回 `None`。
pub fn env_value(suffix: &str) -> Option<String> {
    std::env::var(format!("PIN_TOOL_{suffix}")).ok()
}

pub fn env_flag(suffix: &str) -> bool {
    env_value(suffix)
        .map(|value| flag_is_on(&value))
        .unwrap_or(false)
}

/// `PIN_TOOL_*` 开关的取值约定：空串、`0`、`false`、`off`、`no` 视为关。
///
/// 旧实现只看「变量是否存在」，于是 `PIN_TOOL_DEBUG=0` / `PIN_TOOL_DAEMON=0`
/// 反而会打开功能，与用户显式关闭的意图相反（复核 CFG-8）。
fn flag_is_on(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    !matches!(value.as_str(), "" | "0" | "false" | "off" | "no")
}

/// 给 `pin-tool config` 之类会被人复制走的输出打码。
///
/// 只保留首尾各 4 个字符：足够让用户确认「是哪个 key」，又不至于泄露。
/// 空值保持空字符串（「未配置」本身不是秘密）。
pub fn mask_api_key(key: &str) -> String {
    let key = key.trim();
    if key.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 12 {
        return "****".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}****{tail}")
}

pub fn debug_enabled() -> bool {
    // 环境变量在进程生命周期内不会变（CLI 的 `--debug` 在 `logging::init` 之前
    // 就写好了），因此只读一次即可。滚动截图/即时模式 GUI 每帧会调它十几次，
    // 每次 2 个 format! + 2 次 env::var 是纯粹的浪费。
    static DEBUG: OnceLock<bool> = OnceLock::new();
    *DEBUG.get_or_init(|| env_flag("DEBUG"))
}

/// 加载配置；解析失败时打印告警并回退默认值（原有行为）。
pub fn load() -> Config {
    let (config, warnings) = load_with_warnings();
    for warning in &warnings {
        eprintln!("pin-tool: {warning}");
    }
    config
}

/// 配置加载告警的分类。
///
/// `message` 是给人看的文案，`kind` 是给代码用的判断依据：「坏配置禁止写盘」
/// 这类保护必须看 `kind`，绝不能去匹配文案——改个措辞保护就静默失效。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadWarningKind {
    /// 文件存在但 JSON 解析失败：已用默认值，保存会覆盖原文件。
    ParseFailed,
    /// 文件存在但读不出来（权限、被其它进程占用等）：同样不能作为写回基础。
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadWarning {
    pub kind: LoadWarningKind,
    pub message: String,
}

impl LoadWarning {
    fn new(kind: LoadWarningKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for LoadWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// 带告警的加载入口：返回配置与告警列表，供首选项窗口显示横幅。
///
/// 告警只描述“发生了什么、界面该提示什么”，不写文件；尤其解析失败时
/// 绝不能顺手保存默认值覆盖原文件，否则用户失去修复内容的机会。
/// `load()` 内部复用它，保持原有签名与“失败即用默认值”的行为。
pub fn load_with_warnings() -> (Config, Vec<LoadWarning>) {
    let (mut config, warnings) = load_from_with_warnings(&config_path());
    // 与 load() 一致：配置里允许写 `~/...`，启动时展开成绝对路径。
    config.quick_save_dir = expand_home(&config.quick_save_dir);
    config.history_dir = expand_home(&config.history_dir);
    config.clipboard_history_dir = expand_home(&config.clipboard_history_dir);
    (config, warnings)
}

/// 可测试的加载入口：文件不存在时按默认值创建。
///
/// 对 crate 内公开是给首选项的编排测试用的：生产路径仍走 [`load_with_warnings`]，
/// 测试用临时文件验证“损坏配置不得被自动覆盖”等行为，无需碰真实用户目录。
pub(crate) fn load_from_with_warnings(path: &Path) -> (Config, Vec<LoadWarning>) {
    let mut warnings = Vec::new();
    let config = match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(config) => config,
            Err(err) => {
                warnings.push(LoadWarning::new(
                    LoadWarningKind::ParseFailed,
                    format!(
                        "配置 {} 解析失败（{err}），使用默认值；保存会覆盖原文件",
                        path.display()
                    ),
                ));
                Config::default()
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // 只有「配置根本不存在」才用默认值并在后面补写文件。
            Config::default()
        }
        Err(err) => {
            // 权限/共享冲突不是「没有配置」：保留告警，既不能覆盖原文件，
            // 也不能拿默认值去写回——否则一次临时占用就把用户配置抹掉。
            warnings.push(LoadWarning::new(
                LoadWarningKind::Unreadable,
                format!(
                    "配置 {} 读取失败（{err}），本次使用默认值且不会写回",
                    path.display()
                ),
            ));
            Config::default()
        }
    };
    if !path.exists() {
        // 首次运行按默认值落盘；解析失败时文件仍存在，不会被走到这里。
        save_to(path, &config).ok();
    }
    (config, warnings)
}

pub fn save(config: &Config) -> std::io::Result<()> {
    save_to(&config_path(), config)
}

/// 已经从 `Config` 改名、但仍作为 serde 别名被接受的字段名。
///
/// 保存会把磁盘上的未知键一起带回去（见 [`save_to`]）：如果磁盘还留着旧名，
/// 而本次又写出了新名，反序列化时同一个字段出现两次，serde 会报
/// duplicate field 让整份配置解析失败——比丢字段更糟。因此合并前先删掉旧名，
/// 值本身已经由本次 `Config` 以新名写出。新增 serde 别名时必须同步维护这里。
const LEGACY_FIELD_NAMES: [&str; 3] = ["hotkey_snip", "hotkey_paste", "glm_api_key"];

/// 可测试的保存入口；与 [`save`] 一样原子写，只是路径由调用方注入。
///
/// 写盘内容是「磁盘上原有的 JSON 对象 + 本次已知字段」：`Config` 没有启用
/// `deny_unknown_fields`，加载时未知键会被静默忽略，若保存时整份重建，
/// 新版本或用户手写的字段就会被悄悄删掉（复核 CFG-15）。磁盘文件不存在、
/// 读不出来、解析失败或不是 JSON 对象时，退回原来的行为：只写完整配置——
/// 这些情况下没有可信的基底，把损坏内容合进来只会写出更坏的文件。
pub(crate) fn save_to(path: &Path, config: &Config) -> std::io::Result<()> {
    with_config_lock(path, || {
        let value = merged_config_json(path, config)?;
        let text = serde_json::to_string_pretty(&value)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        // 配置同样走原子写：写一半崩溃会被当成损坏配置静默重置，用户就丢了设置。
        crate::fsutil::write_private_atomic(path, text.as_bytes())
            .map_err(|err| std::io::Error::other(err.to_string()))
    })
}

/// 配置锁的最长等待与轮询间隔。
///
/// 与历史索引锁（5 秒）同一量级：正常保存是毫秒级，等这么久只可能是持锁进程
/// 被挂起或死锁；超时返回可展示的错误，不能无限阻塞（M4）。
const CONFIG_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
const CONFIG_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// 串行化配置的整段「读取 → 合并 → 原子替换」。
///
/// 只锁目标文件不够：原子替换会换掉 inode，别的进程可能锁着旧文件却继续写新文件。
/// 因此用稳定的邻近锁文件，且 daemon、首选项与 portal 令牌回写共用同一入口。
fn with_config_lock<T>(
    path: &Path,
    write: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    with_config_lock_wait(path, CONFIG_LOCK_WAIT, write)
}

/// [`with_config_lock`] 的可注入等待上限版本（单测用更短的等待）。
///
/// 为什么不能无限等：daemon、首选项与 portal 令牌回写共用这把锁，持锁进程被
/// 挂起（调试器断点、SIGSTOP、休眠）时，阻塞式加锁会让首选项窗口永久卡死（M4）。
fn with_config_lock_wait<T>(
    path: &Path,
    wait: std::time::Duration,
    write: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    use fs2::FileExt as _;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut lock = std::fs::OpenOptions::new();
    lock.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        lock.mode(0o600);
    }
    let mut lock_name = path.file_name().unwrap_or_default().to_os_string();
    lock_name.push(".lock");
    let lock_path = path.with_file_name(lock_name);
    let lock = lock.open(&lock_path)?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        match lock.try_lock_exclusive() {
            Ok(()) => break,
            // 真权限错误立即返回，别让用户等满上限再看到「被占用」。
            Err(err) if crate::fsutil::lock_is_busy(&err) => {}
            Err(err) => return Err(err),
        }
        if std::time::Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "配置文件锁 {} 被其他 pin-tool 进程占用，等待 {} 毫秒后放弃；本次修改未保存",
                    lock_path.display(),
                    wait.as_millis()
                ),
            ));
        }
        std::thread::sleep(CONFIG_LOCK_POLL);
    }
    write()
}

/// 生成将要落盘的 JSON：以磁盘对象为基底，用本次 `Config` 的已知字段覆盖。
///
/// 只“覆盖已知键、保留其余键”，不尝试合并嵌套结构：`Config` 的任何字段都
/// 不可能是带未知子键的对象，逐键覆盖已经足够，也不会把未知键的值改形。
fn merged_config_json(path: &Path, config: &Config) -> std::io::Result<serde_json::Value> {
    let mut current = match serde_json::to_value(config)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?
    {
        serde_json::Value::Object(object) => object,
        // 结构体总是序列化成对象；保留这条分支只为不 panic，照原样写出。
        other => return Ok(other),
    };

    let disk = std::fs::read_to_string(path).ok().and_then(|text| {
        serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text).ok()
    });
    let Some(mut merged) = disk else {
        return Ok(serde_json::Value::Object(current));
    };

    // 令牌只由 update_screencast_token_at 更新。普通保存可能携带开窗时的旧快照，
    // 因此只要锁内读到了合法对象，就以磁盘令牌为准，None 与 Some(旧值) 都不能覆盖它。
    current.remove("screencast_restore_token");

    // 旧字段名不能与新名共存，否则下次加载会因重复字段整份失败。
    for legacy in LEGACY_FIELD_NAMES {
        merged.remove(legacy);
    }
    for (key, value) in current {
        merged.insert(key, value);
    }
    Ok(serde_json::Value::Object(merged))
}

/// 读取磁盘上当前的抓屏恢复令牌（复核 CFG-14）。
///
/// 外层 `Some` 表示「文件能读且是 JSON 对象」，此时内层就是真实值——
/// `Some(None)` 意味着文件里确实没有令牌；`None` 表示读不出来或解析失败，
/// 调用方必须保留手里的值，不能把“读不懂”当成“令牌已被清空”。
///
/// 刻意不复用 [`load_from_with_warnings`]：那条路径会回退默认值、首次运行还会
/// 补写文件；这里只是保存前的只读探测，不能产生副作用，也不能绕过损坏配置的备份保护。
pub(crate) fn read_screencast_token(path: &Path) -> Option<Option<String>> {
    let text = std::fs::read_to_string(path).ok()?;
    let object: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&text).ok()?;
    match object.get("screencast_restore_token") {
        None | Some(serde_json::Value::Null) => Some(None),
        Some(serde_json::Value::String(token)) => Some(Some(token.clone())),
        // 类型不对说明文件已经不是本程序写的配置：当作读不出来，保留草稿值，
        // 也避免把一个不认识的令牌形态写回去。
        Some(_) => None,
    }
}

/// 只回写抓屏恢复令牌这一个字段（portal 授权成功后的新令牌落盘）。
///
/// 为什么不能「改内存里的 Config 再整份保存」：portal 授权对话框可能开着几十秒，
/// 期间用户在首选项里保存过、或别的进程改了配置；拿抓屏**开始前**加载的快照
/// 整份写回会把那些修改全部抹掉（工单 09-3 的丢失更新）。因此这里以磁盘为基底、
/// 只改一个键、原子写回，窗口缩到毫秒级。
///
/// 语义边界：
/// - 磁盘文件不存在 → 从空对象新建（与首次运行的默认文件兼容）；
/// - 磁盘文件损坏/读不出来 → **报错不写**：令牌只省一次重新授权，
///   覆盖用户原文的代价远大于丢令牌，这层保护与 `backup_before_overwrite`
///   的理由同源（CFG-1）；
/// - 磁盘值已相同 → 直接成功，不写盘。
#[cfg(any(target_os = "linux", test))]
pub fn update_screencast_token(token: &str) -> std::io::Result<()> {
    update_screencast_token_at(&config_path(), token)
}

/// [`update_screencast_token`] 的可注入路径版本，供单测使用临时目录。
#[cfg(any(target_os = "linux", test))]
pub(crate) fn update_screencast_token_at(path: &Path, token: &str) -> std::io::Result<()> {
    with_config_lock(path, || {
        let mut object: serde_json::Map<String, serde_json::Value> =
            match std::fs::read_to_string(path) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Default::default(),
                Err(err) => return Err(err),
                Ok(text) => serde_json::from_str(&text)
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?,
            };
        if matches!(
            object.get("screencast_restore_token"),
            Some(serde_json::Value::String(existing)) if existing == token
        ) {
            return Ok(());
        }
        object.insert(
            "screencast_restore_token".into(),
            serde_json::Value::String(token.to_owned()),
        );
        let text = serde_json::to_string_pretty(&serde_json::Value::Object(object))
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        // 与 save_to 一致走原子写：半份 JSON 会被加载路径当成损坏配置。
        crate::fsutil::write_private_atomic(path, text.as_bytes())
            .map_err(|err| std::io::Error::other(err.to_string()))
    })
}

/// 覆盖「已损坏」的配置前，先把原文复制成 `<配置>.bak`。
///
/// 为什么需要这一步：解析失败或读取失败时界面拿到的是一份默认值，用户随手改一项
/// 再保存就会把原文件整份覆盖掉——Linux 上 `rename` 不需要目标文件的写权限，
/// 连 `chmod 000` 也拦不住（见 2026-11-18 复核 CFG-1）。先留一份副本，至少还有
/// 一份可人工修复的原文；复制失败则调用方必须中止保存，不能拿默认值去覆盖。
///
/// 返回实际写入的备份路径；原文件不存在时返回 `Ok(None)`：没有内容可保护，
/// 不该因此拒绝保存（首次运行、文件被别的工具删掉等）。
pub(crate) fn backup_before_overwrite(path: &Path) -> std::io::Result<Option<PathBuf>> {
    let mut name = path.as_os_str().to_os_string();
    name.push(".bak");
    let backup = PathBuf::from(name);
    // 固定写同一个 `.bak`：每次损坏保存都对应「这次即将被覆盖的原文」，
    // 用户看到的就是最近一次覆盖前的完整内容，不会在目录里越堆越多。
    match std::fs::copy(path, &backup) {
        Ok(_) => Ok(Some(backup)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// 展开路径开头的 `~`：支持 `~/`、Windows 习惯的 `~\` 以及单独的 `~`。
///
/// `home` 由调用方注入：配置加载用真实主目录，首选项校验用界面会话里的主目录，
/// 两处共用同一份规则（复核 CFG-9），测试也不必依赖真实 `$HOME`。
/// `~user/...` 这种 shell 写法不猜，原样返回，随后由「必须是绝对路径」拒绝。
///
/// 为什么 Unix 也接受 `~\`：Windows 用户常把 `~\Pictures\PinTool` 写进 dotfiles，
/// 这类配置同步到别的平台时仍应可用；而 `~\x` 本身不构成合法绝对路径，
/// 统一按主目录展开比留下一个看似神秘的反斜杠路径更可解释。
pub(crate) fn expand_home_prefix(text: &str, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        // 拿不到主目录时保留原文，随后按相对路径拒绝；绝不能用当前目录代替，
        // 否则配置会跟着进程的启动目录变化。
        return PathBuf::from(text);
    };
    if text == "~" {
        return home.to_path_buf();
    }
    for prefix in ["~/", "~\\"] {
        if let Some(rest) = text.strip_prefix(prefix) {
            return home.join(rest);
        }
    }
    PathBuf::from(text)
}

pub fn expand_home(path: &Path) -> PathBuf {
    expand_home_prefix(&path.to_string_lossy(), dirs::home_dir().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(output: &str, save: &str) -> Config {
        Config {
            default_output: output.into(),
            quick_save_dir: PathBuf::from(save),
            history_loop_areas: true,
            ..Default::default()
        }
    }

    #[test]
    fn default_config_uses_f1_f3_and_autostart_off() {
        let config = Config::default();
        assert_eq!(config.snip_hotkey, crate::hotkey::DEFAULT_SNIP_HOTKEY);
        assert_eq!(config.paste_hotkey, crate::hotkey::DEFAULT_PASTE_HOTKEY);
        assert_eq!(config.snip_hotkey, "F1");
        assert_eq!(config.paste_hotkey, "F3");
        assert_eq!(config.quick_save_path_hotkey, "Ctrl+B");
        assert!(!config.autostart);
        assert!(!config.clipboard_history_enabled);
    }

    #[test]
    fn old_config_without_new_fields_loads_with_defaults() {
        // 模拟旧版本写出的 JSON：没有 autostart / snip_hotkey / paste_hotkey。
        // 缺少这些字段不能让整份配置解析失败，否则升级等于丢设置。
        let old = r#"{
            "quick_save_dir": "/tmp/old",
            "default_output": "clipboard"
        }"#;
        let config: Config = serde_json::from_str(old).unwrap();
        assert_eq!(config.quick_save_dir, PathBuf::from("/tmp/old"));
        assert_eq!(config.default_output, "clipboard");
        assert!(!config.autostart);
        assert_eq!(config.snip_hotkey, "F1");
        assert_eq!(config.paste_hotkey, "F3");
        assert_eq!(config.quick_save_path_hotkey, "Ctrl+B");
        // 其余既有字段同样由 serde 默认值补齐。
        assert_eq!(config.pin_backend, "auto");
        assert_eq!(config.max_closed_images, 1);
        assert!(!config.clipboard_history_enabled);
        assert_eq!(
            config.clipboard_history_dir,
            default_clipboard_history_dir()
        );
    }

    #[test]
    fn minimal_config_missing_dirs_and_output_falls_back_to_defaults() {
        // 用户手写精简配置时只写关心的字段。此前 quick_save_dir / default_output
        // 是唯二没有 serde 默认值的字段：缺它们会让整份配置 ParseFailed，
        // 所有设置一起退回默认值，再保存就永久丢失。
        let minimal = r#"{ "snip_hotkey": "Ctrl+Shift+K" }"#;
        let config: Config = serde_json::from_str(minimal).unwrap();

        assert_eq!(config.quick_save_dir, default_save_dir());
        assert_eq!(config.default_output, "clipboard");
        assert_eq!(config.snip_hotkey, "Ctrl+Shift+K");
        // 默认值必须与 Config::default() 同源，不能各写一份字面量。
        assert_eq!(config.quick_save_dir, Config::default().quick_save_dir);
        assert_eq!(config.default_output, Config::default().default_output);
    }

    #[test]
    fn backup_copies_the_file_next_to_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, b"{ not json").unwrap();

        let backup = backup_before_overwrite(&path)
            .unwrap()
            .expect("存在原文件时必须生成备份");

        assert_eq!(backup, dir.path().join("config.json.bak"));
        assert_eq!(std::fs::read(&backup).unwrap(), b"{ not json");
    }

    #[test]
    fn backup_of_a_missing_file_is_not_an_error() {
        // 没有原文件就没有可保护的内容；这里不能报错，否则首次运行/文件被删后
        // 保存会被无谓地挡住。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        assert!(backup_before_overwrite(&path).unwrap().is_none());
        assert!(!dir.path().join("config.json.bak").exists());
    }

    #[test]
    fn legacy_hotkey_field_names_are_still_accepted() {
        // 旧版本把字段写成 `hotkey_snip` / `hotkey_paste`。serde 默认会忽略
        // 未知字段，导致用户改过的热键完全没有生效；必须显式接受这两个别名。
        let old = r#"{
            "quick_save_dir": "/tmp/old",
            "default_output": "clipboard",
            "hotkey_snip": "Ctrl+Shift+F9",
            "hotkey_paste": "Alt+F3"
        }"#;
        let config: Config = serde_json::from_str(old).unwrap();
        assert_eq!(config.snip_hotkey, "Ctrl+Shift+F9");
        assert_eq!(config.paste_hotkey, "Alt+F3");

        // 新写法优先于别名（serde 对同一字段不会同时出现，但保证迁移后仍能写新名）。
        let new = r#"{
            "quick_save_dir": "/tmp/new",
            "default_output": "clipboard",
            "snip_hotkey": "F5",
            "paste_hotkey": "F6"
        }"#;
        let config: Config = serde_json::from_str(new).unwrap();
        assert_eq!(config.snip_hotkey, "F5");
        assert_eq!(config.paste_hotkey, "F6");
    }

    #[test]
    fn custom_hotkeys_and_autostart_round_trip_through_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let config = Config {
            snip_hotkey: "Ctrl+Shift+F9".into(),
            paste_hotkey: "Alt+F3".into(),
            clipboard_history_enabled: true,
            clipboard_history_dir: PathBuf::from("/tmp/custom-clipboard"),
            autostart: true,
            ..Default::default()
        };

        save_to(&path, &config).unwrap();
        let loaded = load_from_with_warnings(&path).0;

        assert_eq!(loaded.snip_hotkey, "Ctrl+Shift+F9");
        assert_eq!(loaded.paste_hotkey, "Alt+F3");
        assert_eq!(
            loaded.clipboard_history_dir,
            PathBuf::from("/tmp/custom-clipboard")
        );
        assert!(loaded.clipboard_history_enabled);
        assert!(loaded.autostart);
        // 写出的文件必须仍是合法 JSON，且能再次反序列化。
        let text = std::fs::read_to_string(&path).unwrap();
        let _: Config = serde_json::from_str(&text).unwrap();
    }

    #[test]
    fn save_keeps_unknown_fields_from_disk() {
        // CFG-15：磁盘上的未知/新版本字段加载时被忽略，保存时不能顺手删掉。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
                "default_output": "clipboard",
                "snip_hotkey": "F5",
                "future_feature": { "level": 3 },
                "another_flag": true
            }"#,
        )
        .unwrap();
        let config = config_with("pin", "/tmp/new");

        save_to(&path, &config).unwrap();

        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            value.get("another_flag"),
            Some(&serde_json::Value::Bool(true)),
            "未知的标量字段必须保留"
        );
        assert_eq!(
            value.get("future_feature").and_then(|v| v.get("level")),
            Some(&serde_json::json!(3)),
            "未知的对象字段也要原样保留"
        );
        // 已知字段以本次配置为准，磁盘上的旧值必须被覆盖。
        assert_eq!(value.get("default_output"), Some(&serde_json::json!("pin")));
        assert_eq!(value.get("snip_hotkey"), Some(&serde_json::json!("F1")));
        // 写出的文件仍是一份能被本程序完整加载的配置。
        let (loaded, warnings) = load_from_with_warnings(&path);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(loaded.default_output, "pin");
    }

    #[test]
    fn save_migrates_legacy_alias_keys_without_creating_duplicates() {
        // 旧配置里的 `hotkey_snip` / `glm_api_key` 是 serde 别名。若合并时同时
        // 留下新名与旧名，下一次加载会因 duplicate field 整份失败（CFG-15 的副作用）。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{
                "hotkey_snip": "F5",
                "hotkey_paste": "F6",
                "glm_api_key": "key-1"
            }"#,
        )
        .unwrap();
        let (loaded, warnings) = load_from_with_warnings(&path);
        assert!(warnings.is_empty(), "{warnings:?}");

        save_to(&path, &loaded).unwrap();

        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        for legacy in LEGACY_FIELD_NAMES {
            assert!(value.get(legacy).is_none(), "旧字段名 {legacy} 必须被迁走");
        }
        assert_eq!(value.get("snip_hotkey"), Some(&serde_json::json!("F5")));
        assert_eq!(value.get("ocr_api_key"), Some(&serde_json::json!("key-1")));
        let (reloaded, warnings) = load_from_with_warnings(&path);
        assert!(warnings.is_empty(), "保存后必须仍能解析: {warnings:?}");
        assert_eq!(reloaded.snip_hotkey, "F5");
        assert_eq!(reloaded.ocr_api_key, "key-1");
    }

    #[test]
    fn save_over_a_corrupt_or_non_object_file_writes_only_known_fields() {
        // 损坏文件/数组不能当基底：把它们“合并”进来只会写出更坏的文件，
        // 沿用现有行为整份重写已知配置。
        let config = config_with("pin", "/tmp/new");
        let expected = serde_json::to_value(&config).unwrap();
        for raw in [
            b"{ \"default_output\": ".as_slice(),
            b"[1, 2]".as_slice(),
            b"".as_slice(),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            std::fs::write(&path, raw).unwrap();

            save_to(&path, &config).unwrap();

            let value: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(value, expected, "文件内容 {raw:?} 应被整份重写");
        }
    }

    #[test]
    fn read_screencast_token_distinguishes_absent_from_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        // 文件不存在：不能声称“磁盘上没有令牌”，否则保存会清掉开窗时的快照。
        assert_eq!(read_screencast_token(&path), None);

        std::fs::write(&path, br#"{ "default_output": "pin" }"#).unwrap();
        assert_eq!(
            read_screencast_token(&path),
            Some(None),
            "能解析但没有令牌，才是真的没有"
        );

        std::fs::write(&path, br#"{ "screencast_restore_token": "token-2" }"#).unwrap();
        assert_eq!(read_screencast_token(&path), Some(Some("token-2".into())));

        // 损坏文件与类型不对都算“读不出来”：调用方必须保留草稿值。
        std::fs::write(&path, b"{ broken").unwrap();
        assert_eq!(read_screencast_token(&path), None);
        std::fs::write(&path, br#"{ "screencast_restore_token": 5 }"#).unwrap();
        assert_eq!(read_screencast_token(&path), None);
    }

    #[test]
    fn config_lock_wait_times_out_instead_of_blocking_forever() {
        use fs2::FileExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let lock_path = dir.path().join("config.json.lock");
        let held = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        held.lock_exclusive().unwrap();

        // M4：别人持锁时必须在上限内返回可展示错误，而不是无限阻塞。
        let err = with_config_lock_wait(&path, std::time::Duration::from_millis(60), || Ok(()))
            .expect_err("配置锁被占用时必须超时返回");
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert!(err.to_string().contains("占用"), "错误要能直接展示给用户");

        drop(held);
        with_config_lock_wait(&path, std::time::Duration::from_millis(60), || Ok(()))
            .expect("锁释放后必须正常保存");
    }

    #[test]
    fn concurrent_save_and_token_update_never_lose_either_change() {
        use std::sync::{Arc, Barrier};

        for _ in 0..100 {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let config = config_with("pin", "/tmp/saved");
            save_to(&path, &config).unwrap();
            let start = Arc::new(Barrier::new(2));
            let save_start = start.clone();
            let save_path = path.clone();
            let save_config = config.clone();
            let saver = std::thread::spawn(move || {
                save_start.wait();
                save_to(&save_path, &save_config).unwrap();
            });
            let token_path = path.clone();
            let updater = std::thread::spawn(move || {
                start.wait();
                update_screencast_token_at(&token_path, "new-token").unwrap();
            });
            saver.join().unwrap();
            updater.join().unwrap();

            let value: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(
                value["screencast_restore_token"], "new-token",
                "保存配置不能覆盖并发写入的 portal 令牌"
            );
            assert_eq!(value["default_output"], "pin");
            assert_eq!(value["quick_save_dir"], "/tmp/saved");
        }
    }

    #[test]
    fn stale_save_snapshot_cannot_overwrite_a_newer_screencast_token() {
        for stale in [None, Some("stale-token")] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.json");
            let mut config = config_with("pin", "/tmp/saved");
            config.screencast_restore_token = Some("old-token".into());
            save_to(&path, &config).unwrap();

            update_screencast_token_at(&path, "fresh-token").unwrap();
            config.screencast_restore_token = stale.map(str::to_owned);
            save_to(&path, &config).unwrap();

            let value: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(
                value["screencast_restore_token"], "fresh-token",
                "首选项快照即使携带旧令牌，也不能覆盖锁内读到的新令牌"
            );
            assert_eq!(value["default_output"], "pin");
        }
    }

    #[test]
    fn update_screencast_token_touches_only_that_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            br#"{ "default_output": "pin", "future_field": { "x": 1 }, "screencast_restore_token": "old" }"#,
        )
        .unwrap();

        update_screencast_token_at(&path, "fresh-token").unwrap();

        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["screencast_restore_token"], "fresh-token");
        assert_eq!(value["default_output"], "pin");
        assert_eq!(
            value["future_field"],
            serde_json::json!({ "x": 1 }),
            "未知字段必须原样保留，不能被整份重写"
        );
    }

    #[test]
    fn update_screencast_token_skips_redundant_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, br#"{ "screencast_restore_token": "same" }"#).unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        // 同值不写盘：抓屏回写每次 F1 都可能发生，避免无谓的原子写抖动。
        update_screencast_token_at(&path, "same").unwrap();
        let after = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn update_screencast_token_creates_a_missing_file_but_never_clobbers_a_broken_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        // 文件不存在：从空对象开始只写这一个字段，等价于首次运行的默认文件。
        update_screencast_token_at(&path, "first").unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(value["screencast_restore_token"], "first");

        // 损坏文件必须失败且保持原样：令牌只是“免重新授权”的便利，
        // 用户手写/损坏的配置可比一个令牌值钱得多。
        std::fs::write(&path, b"{ broken").unwrap();
        assert!(update_screencast_token_at(&path, "second").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{ broken");
    }

    #[test]
    fn valid_config_loads_without_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        save_to(&path, &config_with("pin", "/tmp/keep")).unwrap();

        let (config, warnings) = load_from_with_warnings(&path);

        assert!(warnings.is_empty(), "合法配置不应产生告警: {warnings:?}");
        assert_eq!(config.default_output, "pin");
        assert_eq!(config.snip_hotkey, "F1");
    }

    #[test]
    fn corrupt_config_loads_defaults_without_overwriting_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let corrupt = b"{ \"default_output\": ";
        std::fs::write(&path, corrupt).unwrap();

        let (config, warnings) = load_from_with_warnings(&path);

        assert_eq!(config.default_output, "clipboard");
        assert_eq!(config.snip_hotkey, "F1");
        assert!(
            warnings
                .iter()
                .any(|w| w.kind == LoadWarningKind::ParseFailed),
            "应报告解析失败: {warnings:?}"
        );
        // 关键：不能因为一次带告警的加载就把用户文件改写成默认值，
        // 否则用户按界面提示修复原文件的机会都没有了。
        assert_eq!(
            std::fs::read(&path).unwrap(),
            corrupt,
            "损坏的配置不能被自动覆盖"
        );
    }

    #[test]
    fn missing_config_is_created_from_defaults_without_warnings() {
        // 沿用现有行为：首次运行没有配置文件时按默认值创建，
        // 首选项窗口第一次打开就有可编辑内容。
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        let (config, warnings) = load_from_with_warnings(&path);

        assert!(warnings.is_empty(), "首次创建配置不应产生告警");
        assert_eq!(config.paste_hotkey, "F3");
        assert!(path.exists(), "缺失的配置应按默认值创建");
    }

    #[test]
    fn env_value_reads_the_pin_tool_prefix() {
        // 只认 PIN_TOOL_* 前缀。变量名带进程唯一后缀，避免并行测试互相干扰。
        let suffix = format!("TEST_{}", std::process::id());
        let new_name = format!("PIN_TOOL_{suffix}");
        std::env::set_var(&new_name, "new");
        assert_eq!(env_value(&suffix).as_deref(), Some("new"));
        std::env::remove_var(&new_name);
    }

    #[test]
    fn env_flag_treats_explicit_off_values_as_off() {
        // 只看“变量存在”会让 `PIN_TOOL_DEBUG=0` 反而开启调试（CFG-8）。
        for off in ["", "0", "false", "FALSE", " off ", "no"] {
            assert!(!flag_is_on(off), "{off:?} 应视为关闭");
        }
        for on in ["1", "true", "on", "yes", "anything"] {
            assert!(flag_is_on(on), "{on:?} 应视为开启");
        }
    }

    #[test]
    fn expand_home_prefix_accepts_tilde_with_either_separator() {
        // 注入主目录而不是读取真实 HOME：断言结果与运行环境无关。
        let home = std::path::Path::new("home-dir");
        assert_eq!(
            expand_home_prefix("~/Pictures", Some(home)),
            home.join("Pictures")
        );
        // CFG-9：Windows 用户写 `~\Pictures\PinTool` 时不能用「不是绝对路径」拒绝。
        assert_eq!(
            expand_home_prefix(r"~\Pictures\PinTool", Some(home)),
            home.join(r"Pictures\PinTool")
        );
        assert_eq!(expand_home_prefix("~", Some(home)), home);
        // 普通绝对路径与 `~user/...` 原样返回；后者随后由「必须是绝对路径」拒绝。
        assert_eq!(
            expand_home_prefix("/data/pins", Some(home)),
            PathBuf::from("/data/pins")
        );
        assert_eq!(
            expand_home_prefix("~user/pins", Some(home)),
            PathBuf::from("~user/pins")
        );
        // 拿不到主目录时不能猜，保留原文交给调用方报错。
        assert_eq!(
            expand_home_prefix("~/Pictures", None),
            PathBuf::from("~/Pictures")
        );
    }
}
