//! 首选项窗口的 I/O 编排：保存流程、开机自启的即时事务、热键实际值展示。
//!
//! 为什么把这些从窗口层分出来：它们决定“文件到底被写成什么样”，
//! 而 egui 窗口无法自动化测试。这里只依赖注入的加载/保存闭包与
//! [`Autostart`]，因此能在临时目录里验证：
//! - 保存失败时配置是否被写了一半；
//! - 点击自启是否只改 `autostart`、失败是否回滚桌面条目；
//! - 窗口草稿里的未保存修改是否会被顺带落盘。
//!
//! 窗口层只负责把这里的返回值变成中文提示，不再自己拼装文件操作。

use std::io;
use std::path::Path;

#[cfg(test)]
use crate::autostart::Autostart;
use crate::autostart::AutostartOps;
use crate::config::{Config, LoadWarning, LoadWarningKind};
use crate::hotkey::Hotkey;
#[cfg(test)]
use crate::hotkey_runtime::{ActionStatus, Backend};
use crate::hotkey_runtime::{HotkeyAction, HotkeyStatus};
use crate::preferences::draft::Draft;

/// 一次带告警的配置加载结果。
///
/// `warnings` 是结构化告警：保存/点击自启必须据此判断磁盘文件是否可信，
/// 否则一次点击就会用默认值覆盖用户还能修复的原文件。判断只看 `kind`，
/// 界面文案怎么改都不会让保护失效。
#[derive(Clone, Debug)]
pub struct LoadedConfig {
    pub config: Config,
    pub warnings: Vec<LoadWarning>,
}

impl From<(Config, Vec<LoadWarning>)> for LoadedConfig {
    fn from((config, warnings): (Config, Vec<LoadWarning>)) -> Self {
        Self { config, warnings }
    }
}

impl LoadedConfig {
    /// 磁盘上的配置是否已经损坏到“不能作为写回基础”。
    ///
    /// 解析失败与读取失败（权限/占用）都算：两种情况下写回默认值都会覆盖
    /// 用户可能还能救回来的内容。
    pub fn config_is_broken(&self) -> bool {
        self.warnings.iter().any(|warning| {
            matches!(
                warning.kind,
                LoadWarningKind::ParseFailed | LoadWarningKind::Unreadable
            )
        })
    }

    /// 给横幅用的文案列表（`Draft` 只需要字符串）。
    pub fn warning_messages(&self) -> Vec<String> {
        self.warnings
            .iter()
            .map(|warning| warning.message.clone())
            .collect()
    }
}

/// 开机自启事务失败时的结果：中文原因 + 回滚是否也失败。
///
/// 回滚失败必须告诉用户，否则界面显示“没开”而磁盘上可能留着一个残缺条目。
fn failure(message: impl Into<String>, rollback: Option<String>) -> String {
    let mut message = message.into();
    if let Some(rollback) = rollback {
        message.push_str("；另外无法恢复桌面条目的原始状态：");
        message.push_str(&rollback);
    }
    message
}

/// 点击「开机时自动启动」：一个**独立于保存**的即时事务。
///
/// 规则（见 spec §6）：
/// 1. 重新读取磁盘配置（不是窗口草稿），配置解析失败时不写任何东西；
/// 2. 只修改 `autostart` 字段——草稿里的目录/热键修改不能借这次点击落盘；
/// 3. 先写/删桌面条目，再写配置；任一步失败都把两个条目恢复到点击前；
/// 4. 只有全部成功才调用 [`Draft::mark_autostart_applied`]，界面复选框才跟着变。
pub fn apply_autostart(
    draft: &mut Draft,
    enabled: bool,
    autostart: &dyn AutostartOps,
    load_config: impl FnOnce() -> LoadedConfig,
    save_config: impl FnOnce(&Config) -> io::Result<()>,
) -> Result<(), String> {
    let loaded = load_config();
    if loaded.config_is_broken() {
        return Err(
            "配置文件解析失败，已载入默认值；请先修复配置或保存重写默认值，再修改开机自启".into(),
        );
    }

    // 以磁盘上的最新内容为基础，只改一个字段；窗口里的草稿保持原样。
    let mut config = loaded.config;
    // 失败回滚需要点击前的原始形态，而不是“是否启用”：条目可能指向旧路径或已损坏。
    // 快照读取失败必须在任何写入前中止；把权限/占用错误当成 None 会在回滚时删掉用户原条目。
    let snapshot = autostart
        .snapshot()
        .map_err(|err| format!("无法读取开机自启当前状态，已取消修改：{err:#}"))?;

    if let Err(err) = autostart.set_enabled(enabled) {
        let rollback = autostart.restore(&snapshot).err();
        return Err(failure(
            format!(
                "无法{}开机自启：{err:#}",
                if enabled { "启用" } else { "关闭" }
            ),
            rollback,
        ));
    }

    config.autostart = enabled;
    if let Err(err) = save_config(&config) {
        // 条目先写、配置后写：配置失败时条目必须退回点击前的样子，
        // 否则用户会看到“系统里注册了、配置却说没开”的分叉状态。
        let rollback = autostart.restore(&snapshot).err();
        return Err(failure(format!("无法保存配置文件：{err}"), rollback));
    }

    draft.mark_autostart_applied(enabled);
    Ok(())
}

/// 普通「保存」流程：草稿校验 → 损坏配置备份 → app id 条目 → 目录 → 原子写配置。
///
/// app id 条目是 Wayland 全局热键的前置条件，每次保存都确保它存在/指向当前程序；
/// 已经存在的过期 autostart 条目顺带修复，但**文件不存在时绝不创建**——
/// 关闭自启的用户改其它设置不能被“修复”成开机自启。
///
/// 目录在写配置前创建：目录写不进去就立即失败，而不是等 Quick Save 时白截一张图。
///
/// `broken` 表示打开窗口时磁盘上的配置已经解析失败/读不出来（`fatal_config`）。
/// 这种情况下写回的是“默认值 + 本次修改”，会整份覆盖用户原文；因此写盘前必须
/// 先把原文件复制成 `<配置>.bak`，复制失败就中止保存（见 CFG-1）。备份放在
/// app id / 目录这类副作用之前，避免“条目改了、配置却被保护拦住”的分叉状态。
pub fn save_preferences(
    draft: &Draft,
    autostart: &dyn AutostartOps,
    broken: bool,
    config_path: &Path,
    save_config: impl FnOnce(&Config) -> io::Result<()>,
) -> Result<Config, String> {
    let mut config = draft
        .to_config()
        .map_err(|errors| join_field_errors(&errors))?;

    if broken {
        crate::config::backup_before_overwrite(config_path).map_err(|err| {
            format!(
                "无法备份已损坏的配置 {}（{err}）；为避免覆盖原文件，本次保存已中止，\
                 请先手工复制该文件",
                config_path.display()
            )
        })?;
    }

    autostart
        .ensure_app_id()
        .map_err(|err| format!("无法安装 Wayland 热键所需的 app id 桌面条目：{err:#}"))?;
    autostart
        .repair_stale()
        .map_err(|err| format!("无法修复已存在的自启条目：{err:#}"))?;

    for dir in [
        &config.quick_save_dir,
        &config.history_dir,
        &config.clipboard_history_dir,
    ] {
        std::fs::create_dir_all(dir)
            .map_err(|err| format!("无法创建目录 {}：{err}", dir.display()))?;
    }

    save_config(&config).map_err(|err| format!("无法写入配置文件：{err}"))?;
    // 令牌由配置保存事务在锁内保留；返回给界面前再读一次，避免把开窗时的旧快照
    // 当作刚落盘的值。若恰好又有 portal 更新，返回的也是当前磁盘上的最新令牌。
    if let Some(disk_token) = crate::config::read_screencast_token(config_path) {
        config.screencast_restore_token = disk_token;
    }
    Ok(config)
}

/// 校验错误拼成一条内联提示。窗口层原则上会禁用保存，这里仍兜底，
/// 避免将来别的调用方绕过按钮直接保存时写出一份非法配置。
fn join_field_errors(errors: &[crate::preferences::draft::FieldError]) -> String {
    errors
        .iter()
        .map(|error| error.message.as_str())
        .collect::<Vec<_>>()
        .join("；")
}

/// 热键行要显示的内容。都是已格式化的文本，窗口层不再判断业务规则。
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HotkeyView {
    /// 「当前实际：…」；守护进程没运行或还没上报时为 None。
    pub actual: Option<String>,
    /// 守护进程未运行 / 等待上报等说明。
    pub notice: Option<String>,
    /// 守护进程报告的错误（注册失败、配置非法后回退等）。
    pub error: Option<String>,
    /// Wayland 下 portal 没有采用配置值：需要提示去系统设置里改。
    pub portal_mismatch: bool,
}

/// 根据运行时状态文件与守护进程是否存活，决定热键行显示什么。
///
/// 守护进程没运行时**不展示状态文件里的旧值**：那只会让用户以为新键已经生效。
/// Wayland 下比较的是状态文件里的 `configured`（守护进程上次真正收到的配置），
/// 而不是窗口里尚未保存的草稿——草稿改了但没保存时，portal 当然还沿用旧键，
/// 拿草稿去比会立刻误报“系统未采用”。
pub fn describe_hotkey(
    daemon_running: bool,
    wayland: bool,
    status: Option<&HotkeyStatus>,
    action: HotkeyAction,
) -> HotkeyView {
    if !daemon_running {
        return HotkeyView {
            notice: Some("守护进程未运行，保存后下次启动生效".into()),
            ..Default::default()
        };
    }

    let Some(status) = status else {
        return HotkeyView {
            notice: Some("守护进程已运行，等待热键状态上报".into()),
            ..Default::default()
        };
    };

    let status = status.action(action);
    let actual = status.actual.clone();
    // 只有两边都能解析/比较时才谈得上“不一致”；状态里没有 configured
    // 说明守护进程是旧版本或还没上报完整信息，不能凭 actual 单独报警。
    // 已有明确的注册失败/冲突错误时，不要再提示「portal 未采用」：
    // 那会把用户引去改系统设置，而真正的原因就写在 error 里。
    let portal_mismatch = wayland
        && status.error.is_none()
        && matches!(
            (actual.as_deref(), status.configured.as_deref()),
            (Some(actual), Some(configured)) if !same_hotkey(actual, configured)
        );

    HotkeyView {
        notice: actual
            .is_none()
            .then(|| "守护进程尚未报告实际键位".to_string()),
        actual,
        error: status.error.clone(),
        portal_mismatch,
    }
}

/// 比较两个热键文本是否表示同一个组合键；无法解析时退回忽略大小写的文本比较。
///
/// portal 的 `trigger_description` 可能写成 `LOGO+F5`，而应用侧写作 `Super+F5`，
/// 两者语义相同，不能因此提示“系统未采用”。
pub fn same_hotkey(left: &str, right: &str) -> bool {
    match (parse_portal_hotkey(left), parse_portal_hotkey(right)) {
        (Some(left), Some(right)) => left == right,
        _ => left.trim().eq_ignore_ascii_case(right.trim()),
    }
}

fn parse_portal_hotkey(text: &str) -> Option<Hotkey> {
    let tokens: Vec<String> = text
        .split('+')
        .map(|token| {
            // 去掉 GTK accelerator 的尖括号写法（`<Control><Shift>F9`）。
            let token = token.trim().trim_start_matches('<').trim_end_matches('>');
            // `LOGO` / `Print` / `Page_Up` / `Control` / `Mod1` 是 portal（GDK
            // accelerator）的键名，不是用户可输入别名：回读 `actual` 时在这里
            // 翻译成规范键名，否则会把“同一个键”误判成不一致。
            match token.to_ascii_lowercase().as_str() {
                "logo" | "mod4" => "Super".to_string(),
                "print" => "PrintScreen".to_string(),
                "page_up" => "PageUp".to_string(),
                "page_down" => "PageDown".to_string(),
                "space" => "Space".to_string(),
                "control" | "primary" | "ctrl" => "Ctrl".to_string(),
                "mod1" => "Alt".to_string(),
                _ => token.to_string(),
            }
        })
        .collect();
    // 不做「大写单字母隐含 Shift」的归一化：本程序自己的格式总是把字母写成
    // 大写（`Ctrl+S`），对两边同时套用 GTK 语义会把 `Ctrl+S` 和 `Ctrl+Shift+S`
    // 误判成同一个键。无法区分文本来源时，宁可保留这一处保守的误报。
    Hotkey::parse(&tokens.join("+")).ok()
}

/// 用守护进程的 `flock` 判断它是否还活着。
///
/// 守护进程启动时对 `pin-tool.lock` 加排它锁；这里非阻塞地再试一次：
/// 拿到锁 = 没人在持有 = 守护进程未运行。必须用 `truncate(false)`：
/// 截断别的实例正在持有的锁文件没有意义，还可能破坏锁文件内容。
///
/// 两个平台用同一套实现：`fs2` 在 Unix 上是 `flock`、Windows 上是 `LockFileEx`，
/// 守护进程自己也是这么加锁的（见 `daemon::acquire_lock`）。Windows 上锁冲突是
/// `ERROR_LOCK_VIOLATION`（33），被归到 `Other` 而不是 `WouldBlock`，
/// 所以这里只区分「拿到」与「没拿到」，不去看具体错误类型。
pub fn daemon_running_at(lock_path: &Path) -> bool {
    use fs2::FileExt;

    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    // 只有本用户可读写：锁文件内容无意义，但别让其他用户替换它。
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = match options.open(lock_path) {
        Ok(file) => file,
        // 锁文件建不出来时宁可显示“未运行”：用户至少知道“下次启动生效”。
        Err(_) => return false,
    };
    // 拿到锁就立刻释放（drop 关闭文件即解锁）。
    file.try_lock_exclusive().is_err()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autostart::EntryStatus;
    use crate::config;
    use crate::preferences::draft::{Draft, Field, OutputChoice, PinBackend};
    use std::path::PathBuf;

    struct TestEnv {
        _dir: tempfile::TempDir,
        autostart: Autostart,
        config_path: PathBuf,
        /// 注入给草稿的“主目录”，保证 `~` 展开不依赖真实 `$HOME`。
        home: PathBuf,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("bin/pin-tool");
            let autostart = Autostart::new(dir.path().join("config"), dir.path().join("data"), exe);
            let config_path = dir.path().join("config/pin-tool/config.json");
            let home = dir.path().to_path_buf();
            Self {
                _dir: dir,
                autostart,
                config_path,
                home,
            }
        }

        fn load(&self) -> LoadedConfig {
            LoadedConfig::from(config::load_from_with_warnings(&self.config_path))
        }

        fn save(&self, config: &Config) -> io::Result<()> {
            config::save_to(&self.config_path, config)
        }

        fn write_config(&self, config: &Config) {
            config::save_to(&self.config_path, config).unwrap();
        }

        fn draft_for(&self, config: &Config) -> Draft {
            Draft::with_home(
                config,
                &self.autostart.status(),
                &[],
                Some(self.home.clone()),
            )
        }

        fn dirs(&self) -> (PathBuf, PathBuf) {
            (self.home.join("shots"), self.home.join("history"))
        }
    }

    fn custom_config(quick_save_dir: PathBuf, history_dir: PathBuf) -> Config {
        let clipboard_history_dir = quick_save_dir.with_file_name("clipboard-history");
        Config {
            default_output: "quick-save".into(),
            quick_save_dir,
            history_dir,
            history_loop_areas: true,
            pin_backend: "x11".into(),
            max_closed_images: 7,
            autostart: false,
            screencast_restore_token: Some("wayland-token".into()),
            snip_hotkey: "Ctrl+Shift+S".into(),
            paste_hotkey: "Alt+F4".into(),
            clipboard_hotkey: "Ctrl+Alt+V".into(),
            clipboard_history_enabled: false,
            clipboard_max_items: 123,
            clipboard_history_dir,
            quick_save_path_hotkey: "Ctrl+Alt+B".into(),
            hotkey_backend: "gnome-custom".into(),
            ocr_api_key: "test-key.1234".into(),
            ocr_base_url: "https://open.bigmodel.cn/api/paas/v4/chat/completions".into(),
            ocr_model: "glm-4.6v-flash".into(),
            ocr_auto_copy: false,
        }
    }

    fn message_for(errors: &[crate::preferences::draft::FieldError], field: Field) -> Option<&str> {
        errors
            .iter()
            .find(|error| error.field == field)
            .map(|error| error.message.as_str())
    }

    #[test]
    fn enabling_autostart_writes_both_entries_and_only_the_autostart_field() {
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = custom_config(shots.clone(), history.clone());
        env.write_config(&base);
        let mut draft = env.draft_for(&base);
        // 窗口里改了一个没有保存的目录：点击自启绝不能把它写进磁盘。
        draft.values.quick_save_dir = env.home.join("unsaved").display().to_string();

        apply_autostart(
            &mut draft,
            true,
            &env.autostart,
            || env.load(),
            |config| env.save(config),
        )
        .unwrap();

        assert!(draft.autostart, "成功后窗口里的复选框应变成勾选");
        assert_eq!(env.autostart.status(), EntryStatus::Current);
        assert_eq!(
            env.autostart.app_id_status(),
            EntryStatus::Current,
            "启用自启必须同时安装 Wayland 热键所需的 app id 条目"
        );

        let saved = env.load().config;
        assert!(saved.autostart);
        assert_eq!(
            saved.quick_save_dir, shots,
            "只改 autostart，未保存草稿不能落盘"
        );
        assert_eq!(saved.snip_hotkey, "Ctrl+Shift+S");
        assert_eq!(
            saved.screencast_restore_token.as_deref(),
            Some("wayland-token")
        );
        // 草稿本身仍保留用户未保存的修改，等用户自己点保存。
        assert!(draft.is_dirty());
        assert_eq!(
            draft.values.quick_save_dir,
            env.home.join("unsaved").display().to_string()
        );
    }

    #[test]
    fn disabling_autostart_removes_only_the_login_entry() {
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = Config {
            autostart: true,
            ..custom_config(shots, history)
        };
        env.write_config(&base);
        env.autostart.set_enabled(true).unwrap();
        let mut draft = env.draft_for(&base);
        assert!(draft.autostart);

        apply_autostart(
            &mut draft,
            false,
            &env.autostart,
            || env.load(),
            |config| env.save(config),
        )
        .unwrap();

        assert!(!draft.autostart);
        assert_eq!(env.autostart.status(), EntryStatus::Missing);
        assert_eq!(
            env.autostart.app_id_status(),
            EntryStatus::Current,
            "关闭自启不能删掉运行中守护进程仍需要的 app id 条目"
        );
        assert!(!env.load().config.autostart);
    }

    #[test]
    fn save_uses_the_current_desktop_state_not_the_open_snapshot() {
        // 窗口打开后用户用桌面工具新增了自启条目：保存前同步、保存后配置为 true。
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = custom_config(shots, history);
        env.write_config(&base);
        let mut draft = env.draft_for(&base);
        assert!(!draft.autostart);

        env.autostart.set_enabled(true).unwrap();
        draft.sync_autostart_entry(env.autostart.status());
        save_preferences(&draft, &env.autostart, false, &env.config_path, |config| {
            env.save(config)
        })
        .unwrap();
        assert!(
            env.load().config.autostart,
            "外部创建条目后保存必须写回 true"
        );

        // 反过来：打开时存在，之后被外部删除；保存不能把配置写回 true。
        let base = Config {
            autostart: true,
            ..base
        };
        env.save(&base).unwrap();
        let mut draft = env.draft_for(&base);
        assert!(draft.autostart);

        std::fs::remove_file(env.autostart.autostart_path()).unwrap();
        draft.sync_autostart_entry(env.autostart.status());
        save_preferences(&draft, &env.autostart, false, &env.config_path, |config| {
            env.save(config)
        })
        .unwrap();
        assert!(
            !env.load().config.autostart,
            "外部删除条目后保存必须写回 false"
        );
    }

    #[test]
    fn disabling_autostart_installs_the_missing_app_id_entry() {
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = Config {
            autostart: true,
            ..custom_config(shots, history)
        };
        env.write_config(&base);
        // 模拟只手动复制过 autostart、没有 app id 的旧用户。
        let path = env.autostart.autostart_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "[Desktop Entry]\nExec=\"/opt/old/pin-tool\" daemon\n",
        )
        .unwrap();
        assert_eq!(env.autostart.app_id_status(), EntryStatus::Missing);
        let mut draft = env.draft_for(&base);

        apply_autostart(
            &mut draft,
            false,
            &env.autostart,
            || env.load(),
            |config| env.save(config),
        )
        .unwrap();

        assert_eq!(env.autostart.status(), EntryStatus::Missing);
        assert_eq!(
            env.autostart.app_id_status(),
            EntryStatus::Current,
            "关闭自启也必须补回 app id 条目"
        );
        assert!(!env.load().config.autostart);
    }

    #[test]
    fn config_write_failure_rolls_back_entries_and_checkbox() {
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = custom_config(shots, history);
        env.write_config(&base);
        let mut draft = env.draft_for(&base);
        assert!(!draft.autostart);

        let err = apply_autostart(
            &mut draft,
            true,
            &env.autostart,
            || env.load(),
            |_| Err(io::Error::other("磁盘已满")),
        )
        .expect_err("配置写失败必须报错");

        assert!(err.contains("无法保存配置文件"), "{err}");
        assert!(err.contains("磁盘已满"), "{err}");
        assert!(!draft.autostart, "失败时复选框必须保持原值");
        assert_eq!(
            env.autostart.status(),
            EntryStatus::Missing,
            "配置失败时 autostart 条目要回滚"
        );
        assert_eq!(
            env.autostart.app_id_status(),
            EntryStatus::Current,
            "app id 条目不回滚：运行中的 daemon 仍需要它注册 Wayland 热键"
        );
        assert!(!env.load().config.autostart, "磁盘配置不能被改动");
    }

    #[test]
    fn entry_write_failure_leaves_config_untouched_and_checkbox_unchecked() {
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = custom_config(shots, history);
        env.write_config(&base);
        let mut draft = env.draft_for(&base);

        // 相对路径的可执行文件会被 autostart 拒绝，正好模拟“写条目失败”。
        let failing = Autostart::new(env.home.join("config"), env.home.join("data"), "pin-tool");
        let err = apply_autostart(
            &mut draft,
            true,
            &failing,
            || env.load(),
            |_| panic!("条目写失败时不应该去写配置"),
        )
        .expect_err("条目写失败必须报错");

        assert!(err.contains("无法启用开机自启"), "{err}");
        assert!(err.contains("绝对路径"), "{err}");
        assert!(!draft.autostart);
        assert!(!env.load().config.autostart);
        assert_eq!(failing.status(), EntryStatus::Missing);
    }

    #[test]
    fn autostart_snapshot_failure_blocks_all_writes() {
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = custom_config(shots, history);
        env.write_config(&base);
        let mut draft = env.draft_for(&base);
        // 用目录占住 app id 路径，制造真实的读取错误；快照阶段就必须退出。
        std::fs::create_dir_all(env.autostart.app_id_path()).unwrap();

        let err = apply_autostart(
            &mut draft,
            true,
            &env.autostart,
            || env.load(),
            |_| panic!("快照失败时不能写配置"),
        )
        .expect_err("快照读取失败必须中止事务");

        assert!(err.contains("无法读取开机自启当前状态"), "{err}");
        assert!(!draft.autostart);
        assert_eq!(env.autostart.status(), EntryStatus::Missing);
        assert!(env.autostart.app_id_path().is_dir(), "失败时不能删除原路径");
        assert!(!env.load().config.autostart);
    }

    #[test]
    fn corrupt_config_blocks_the_autostart_click_without_writing_anything() {
        let env = TestEnv::new();
        let corrupt = b"{ \"default_output\": ";
        std::fs::create_dir_all(env.config_path.parent().unwrap()).unwrap();
        std::fs::write(&env.config_path, corrupt).unwrap();
        let base = Config::default();
        let mut draft = env.draft_for(&base);

        let loaded = env.load();
        assert!(loaded.config_is_broken(), "{:?}", loaded.warnings);

        let err = apply_autostart(
            &mut draft,
            true,
            &env.autostart,
            || env.load(),
            |_| panic!("损坏配置时不能写配置"),
        )
        .expect_err("损坏的配置必须阻止即时操作");

        assert!(err.contains("解析失败"), "{err}");
        assert_eq!(
            std::fs::read(&env.config_path).unwrap(),
            corrupt,
            "损坏的配置必须原样保留，等用户修复"
        );
        assert_eq!(env.autostart.status(), EntryStatus::Missing);
        assert_eq!(env.autostart.app_id_status(), EntryStatus::Missing);
        assert!(!draft.autostart);
    }

    #[test]
    fn corrupt_config_is_backed_up_before_being_overwritten() {
        // CFG-1：解析失败时窗口只能拿到默认值，用户改一项保存就会把原文整份覆盖。
        // 保存流程必须先把原文件复制成 config.json.bak，再写新配置。
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = Config {
            quick_save_dir: shots,
            history_dir: history,
            ..Default::default()
        };
        let corrupt = b"{ \"default_output\": ";
        std::fs::create_dir_all(env.config_path.parent().unwrap()).unwrap();
        std::fs::write(&env.config_path, corrupt).unwrap();
        assert!(env.load().config_is_broken());
        let draft = env.draft_for(&base);

        save_preferences(&draft, &env.autostart, true, &env.config_path, |config| {
            env.save(config)
        })
        .expect("损坏配置应当在备份后允许保存");

        let backup = env.config_path.with_file_name("config.json.bak");
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            corrupt,
            "备份必须是被覆盖前的原文，用户才能手工修复"
        );
        // 新配置已经写进去：原文件被替换，但内容可再次解析。
        let text = std::fs::read_to_string(&env.config_path).unwrap();
        assert!(serde_json::from_str::<Config>(&text).is_ok());
    }

    #[test]
    fn broken_config_save_aborts_when_the_backup_cannot_be_written() {
        // 备份失败时绝不能继续写：那样原文件还是被覆盖了，保护形同虚设。
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = Config {
            quick_save_dir: shots,
            history_dir: history,
            ..Default::default()
        };
        let corrupt = b"{ \"default_output\": ";
        std::fs::create_dir_all(env.config_path.parent().unwrap()).unwrap();
        std::fs::write(&env.config_path, corrupt).unwrap();
        // 用目录占住 .bak 路径：两个平台上的复制都会失败。
        std::fs::create_dir_all(env.config_path.with_file_name("config.json.bak")).unwrap();
        let draft = env.draft_for(&base);

        let err = save_preferences(&draft, &env.autostart, true, &env.config_path, |_| {
            panic!("备份失败时不能写配置")
        })
        .expect_err("无法备份时必须中止保存");

        assert!(err.contains("无法备份"), "{err}");
        assert_eq!(
            std::fs::read(&env.config_path).unwrap(),
            corrupt,
            "保存中止后原文件必须原样保留"
        );
    }

    #[test]
    fn save_keeps_the_screencast_token_refreshed_after_the_window_opened() {
        // CFG-14：令牌来自开窗时的配置快照；开窗后 portal 抓屏成功会刷新
        // 磁盘上的令牌。保存必须沿用磁盘新值，否则下一次抓屏又要重新授权。
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = custom_config(shots, history);
        env.write_config(&base);
        let mut draft = env.draft_for(&base);
        assert_eq!(
            base.screencast_restore_token.as_deref(),
            Some("wayland-token")
        );
        draft.values.default_output = "pin".into();

        crate::config::update_screencast_token_at(&env.config_path, "refreshed-token").unwrap();

        let saved = save_preferences(&draft, &env.autostart, false, &env.config_path, |config| {
            env.save(config)
        })
        .expect("合法草稿应当保存成功");

        assert_eq!(
            saved.screencast_restore_token.as_deref(),
            Some("refreshed-token"),
            "返回的配置也必须是真正写盘的那份"
        );
        let disk = env.load().config;
        assert_eq!(
            disk.screencast_restore_token.as_deref(),
            Some("refreshed-token")
        );
        assert_eq!(disk.default_output, "pin", "其它字段仍按草稿保存");
    }

    #[test]
    fn corrupt_config_save_keeps_the_draft_token_and_still_backs_up() {
        // CFG-14 的边界：磁盘配置坏了就读不到令牌，此时保留草稿值；
        // 同时损坏配置的备份保护不能被这次“重读”绕过。
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = Config {
            quick_save_dir: shots,
            history_dir: history,
            screencast_restore_token: Some("draft-token".into()),
            ..Default::default()
        };
        let corrupt = b"{ \"default_output\": ";
        std::fs::create_dir_all(env.config_path.parent().unwrap()).unwrap();
        std::fs::write(&env.config_path, corrupt).unwrap();
        let draft = env.draft_for(&base);

        save_preferences(&draft, &env.autostart, true, &env.config_path, |config| {
            env.save(config)
        })
        .expect("损坏配置应当在备份后允许保存");

        let backup = env.config_path.with_file_name("config.json.bak");
        assert_eq!(
            std::fs::read(&backup).unwrap(),
            corrupt,
            "备份必须仍是被覆盖前的原文"
        );
        assert_eq!(
            env.load().config.screencast_restore_token.as_deref(),
            Some("draft-token"),
            "读不到磁盘令牌时必须保留草稿值"
        );
    }

    #[test]
    fn save_writes_config_creates_dirs_and_app_id_but_not_autostart() {
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = custom_config(shots.clone(), history.clone());
        env.write_config(&base);
        let mut draft = env.draft_for(&base);
        draft.values.default_output = "pin".into();
        draft.values.max_closed_images = "50".into();

        let mut saves = 0;
        let saved = save_preferences(&draft, &env.autostart, false, &env.config_path, |config| {
            saves += 1;
            env.save(config)
        })
        .expect("合法草稿应当保存成功");

        assert_eq!(saves, 1, "配置只能被写一次");
        assert_eq!(saved.default_output, "pin");
        assert_eq!(saved.max_closed_images, 50);
        assert_eq!(
            saved.screencast_restore_token.as_deref(),
            Some("wayland-token")
        );

        let disk = env.load().config;
        assert_eq!(disk.default_output, "pin");
        assert!(shots.exists(), "保存前必须创建 Quick Save 目录");
        assert!(history.exists(), "保存前必须创建历史目录");
        assert!(
            saved.clipboard_history_dir.exists(),
            "保存前必须创建剪贴板历史目录"
        );
        assert_eq!(env.autostart.app_id_status(), EntryStatus::Current);
        assert_eq!(
            env.autostart.status(),
            EntryStatus::Missing,
            "普通保存不能创建本就未开启的自启条目"
        );
        assert!(!disk.autostart);
        assert!(
            !env.config_path.with_file_name("config.json.bak").exists(),
            "正常保存不需要备份：只有覆盖损坏配置时才留 .bak"
        );
    }

    #[test]
    fn save_repairs_stale_autostart_entry_and_writes_its_actual_state() {
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = custom_config(shots, history);
        env.write_config(&base);
        let autostart_path = env.autostart.autostart_path();
        std::fs::create_dir_all(autostart_path.parent().unwrap()).unwrap();
        std::fs::write(
            &autostart_path,
            "[Desktop Entry]\nType=Application\nExec=\"/opt/old/pin-tool\" daemon\n",
        )
        .unwrap();
        let draft = env.draft_for(&base);
        assert!(draft.autostart, "条目存在即视为已启用");

        save_preferences(&draft, &env.autostart, false, &env.config_path, |config| {
            env.save(config)
        })
        .unwrap();

        assert_eq!(
            env.autostart.status(),
            EntryStatus::Current,
            "已存在的过期条目应被重写为当前程序"
        );
        assert!(
            env.load().config.autostart,
            "config.autostart 要回写为文件实际状态"
        );
    }

    #[test]
    fn save_validation_failure_writes_nothing() {
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = custom_config(shots, history);
        env.write_config(&base);
        let mut draft = env.draft_for(&base);
        draft.values.default_output = "success".into();

        let err = save_preferences(&draft, &env.autostart, false, &env.config_path, |_| {
            panic!("校验失败时不能写配置")
        })
        .expect_err("未知默认输出必须阻止保存");

        assert!(err.contains("不支持的默认输出"), "{err}");
        assert_eq!(
            env.autostart.app_id_status(),
            EntryStatus::Missing,
            "校验失败前不能动桌面条目"
        );
        assert_eq!(env.load().config.default_output, "quick-save");
    }

    #[test]
    fn save_dir_failure_keeps_config_file_untouched() {
        let env = TestEnv::new();
        let blocker = env.home.join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let base = custom_config(blocker.join("shots"), env.home.join("history"));
        env.write_config(&base);
        let mut draft = env.draft_for(&base);
        draft.values.pin_backend = "wayland".into();

        let err = save_preferences(&draft, &env.autostart, false, &env.config_path, |_| {
            panic!("目录创建失败时不能写配置")
        })
        .expect_err("目录写不进去时必须中止保存");

        assert!(err.contains("无法创建目录"), "{err}");
        assert_eq!(env.load().config.pin_backend, "x11", "配置保持原值");
    }

    #[test]
    fn clipboard_history_dir_failure_keeps_config_untouched() {
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let blocker = env.home.join("clipboard-blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let mut base = custom_config(shots, history);
        base.clipboard_history_dir = blocker.join("cache");
        env.write_config(&base);
        let draft = env.draft_for(&base);

        let err = save_preferences(&draft, &env.autostart, false, &env.config_path, |_| {
            panic!("剪贴板历史目录创建失败时不能写配置")
        })
        .expect_err("剪贴板历史目录写不进去时必须中止保存");

        assert!(err.contains("无法创建目录"), "{err}");
        assert!(err.contains("clipboard-blocker"), "{err}");
        assert_eq!(
            env.load().config.clipboard_history_dir,
            base.clipboard_history_dir
        );
    }

    #[test]
    fn save_aborts_when_app_id_entry_cannot_be_written() {
        let env = TestEnv::new();
        let (shots, history) = env.dirs();
        let base = custom_config(shots, history);
        env.write_config(&base);
        let draft = env.draft_for(&base);
        let failing = Autostart::new(env.home.join("config"), env.home.join("data"), "pin-tool");

        let err = save_preferences(&draft, &failing, false, &env.config_path, |_| {
            panic!("app id 写失败时不能写配置")
        })
        .expect_err("app id 条目失败必须中止保存");

        assert!(err.contains("app id"), "{err}");
        assert_eq!(env.load().config.default_output, "quick-save");
    }

    /// 锁文件的探测必须跨平台成立：Windows 的守护进程同样持有 `LockFileEx`，
    /// 早期把它写死成「未运行」导致首选项永远看不到热键状态。
    #[test]
    fn daemon_probe_uses_the_lock_file() {
        use fs2::FileExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pin-tool.lock");
        assert!(!daemon_running_at(&path), "没有守护进程时应报告未运行");
        assert!(path.exists(), "探测本身可以创建空的锁文件");

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        file.lock_exclusive().unwrap();
        assert!(daemon_running_at(&path), "锁被持有时说明守护进程在运行");

        drop(file);
        assert!(!daemon_running_at(&path));
    }

    fn wayland_status(actual: Option<&str>, error: Option<&str>) -> HotkeyStatus {
        wayland_status_with(Some("Ctrl+Shift+S"), actual, error)
    }

    fn wayland_status_with(
        configured: Option<&str>,
        actual: Option<&str>,
        error: Option<&str>,
    ) -> HotkeyStatus {
        HotkeyStatus {
            backend: Backend::Wayland,
            snip: ActionStatus {
                configured: configured.map(str::to_string),
                actual: actual.map(str::to_string),
                error: error.map(str::to_string),
            },
            paste: ActionStatus::default(),
            clipboard: ActionStatus::default(),
            updated: 1,
        }
    }

    #[test]
    fn hotkey_view_reports_daemon_down_instead_of_stale_values() {
        let status = wayland_status(Some("F1"), None);
        let view = describe_hotkey(false, true, Some(&status), HotkeyAction::Snip);

        assert_eq!(view.actual, None, "守护进程没运行时不能展示旧的实际值");
        assert!(view
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("守护进程未运行")));
        assert!(!view.portal_mismatch);
    }

    #[test]
    fn hotkey_view_shows_actual_binding_and_errors() {
        let status = wayland_status_with(Some("F9"), Some("F9"), Some("注册被占用"));
        let view = describe_hotkey(true, true, Some(&status), HotkeyAction::Snip);

        assert_eq!(view.actual.as_deref(), Some("F9"));
        assert_eq!(view.error.as_deref(), Some("注册被占用"));
        assert!(
            !view.portal_mismatch,
            "实际值与状态文件里的 configured 一致时不应提示系统设置"
        );
    }

    #[test]
    fn wayland_mismatch_ignores_formatting_but_flags_real_differences() {
        let same = wayland_status(Some("CTRL+SHIFT+s"), None);
        let view = describe_hotkey(true, true, Some(&same), HotkeyAction::Snip);
        assert!(!view.portal_mismatch, "仅大小写/修饰键写法不同不算不一致");

        let logo = wayland_status_with(Some("Super+F5"), Some("LOGO+F5"), None);
        assert!(!describe_hotkey(true, true, Some(&logo), HotkeyAction::Snip).portal_mismatch);

        let different = wayland_status_with(Some("Ctrl+Shift+S"), Some("F9"), None);
        let view = describe_hotkey(true, true, Some(&different), HotkeyAction::Snip);
        assert!(view.portal_mismatch, "portal 沿用了别的键时必须提示");

        // X11 下 actual 就是注册结果，不会被合成器改写，不需要系统设置入口。
        let x11 = describe_hotkey(true, false, Some(&different), HotkeyAction::Snip);
        assert!(!x11.portal_mismatch);
    }

    #[test]
    fn wayland_mismatch_compares_the_reported_configured_value() {
        // 关键回归：比较对象是状态文件里的 configured，不是窗口里未保存的草稿。
        // 守护进程已经按 F9 生效、状态也报告 configured=F9 / actual=F9，
        // 此时窗口草稿即使写着 Ctrl+Shift+S 也不能提示“portal 没采用”。
        let reported = wayland_status_with(Some("F9"), Some("F9"), None);
        assert!(
            !describe_hotkey(true, true, Some(&reported), HotkeyAction::Snip).portal_mismatch,
            "应与状态文件里的 configured 比较"
        );

        // 状态文件说配置是 F9、实际却是 Ctrl+Shift+S：这才是 portal 沿用了旧键。
        let lingering = wayland_status_with(Some("F9"), Some("Ctrl+Shift+S"), None);
        assert!(
            describe_hotkey(true, true, Some(&lingering), HotkeyAction::Snip).portal_mismatch,
            "实际值与上报的配置值不同必须提示"
        );
    }

    #[test]
    fn hotkey_view_waits_for_report_when_daemon_is_running() {
        let view = describe_hotkey(true, false, None, HotkeyAction::Snip);
        assert!(view
            .notice
            .as_deref()
            .is_some_and(|notice| notice.contains("等待")));
        assert_eq!(view.actual, None);
    }

    #[test]
    fn portal_key_names_compare_equal_to_the_canonical_forms() {
        // 移除输入别名之后，portal 回读的这些拼写必须仍能与配置值比较。
        for (left, right) in [
            ("CTRL+SHIFT+s", "Ctrl+Shift+S"),
            ("LOGO+F5", "Super+F5"),
            ("Print", "PrintScreen"),
            ("CTRL+Page_Up", "Ctrl+PageUp"),
            ("ALT+Page_Down", "Alt+PageDown"),
            ("CTRL+space", "Ctrl+Space"),
        ] {
            assert!(same_hotkey(left, right), "{left} 应与 {right} 相等");
        }
    }

    #[test]
    fn field_errors_are_joined_for_the_inline_banner() {
        let env = TestEnv::new();
        let base = Config::default();
        let mut draft = env.draft_for(&base);
        draft.values.default_output = "bogus".into();
        draft.values.pin_backend = "gpu".into();

        let err = save_preferences(
            &draft,
            &env.autostart,
            false,
            &env.config_path,
            |_| unreachable!(),
        )
        .unwrap_err();
        assert!(err.contains("bogus"), "{err}");
        assert!(err.contains("gpu"), "{err}");
        assert!(err.contains("；"), "多条错误要合并成一条可读提示：{err}");

        // 确认这些错误确实定位在各自字段上（窗口据此把红字放在控件下方）。
        let errors = draft.errors();
        assert!(message_for(&errors, Field::DefaultOutput).is_some());
        assert!(message_for(&errors, Field::PinBackend).is_some());
        assert_eq!(OutputChoice::parse("bogus"), None);
        assert_eq!(PinBackend::parse("gpu"), None);
    }
}
