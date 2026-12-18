//! 开机自启与 Wayland app id 两个桌面条目的生成与安装。
//!
//! 自启同时存在于 `config.json` 的 `autostart` 字段和 XDG autostart 文件中，
//! 但**文件才是权威**：登录时真正被会话管理器读取的是 desktop 文件。
//! 因此这里只负责文件这一侧，配置字段由调用方回写。
//!
//! 所有路径（配置目录、数据目录、当前可执行文件）都由调用方注入，
//! 测试才能在临时目录里跑，不碰真实的 `~/.config` / `~/.local`。

// `Context`（`.context` / `.with_context`）只服务于 Unix 文件后端：桌面条目读写、
// 快照读取和 `Autostart` 的路径初始化都被同样的 cfg 门控；Windows 构建里这些代码
// 整体不编译，无条件导入会变成未使用导入，因此这里跟着使用方一起门控。
#[cfg(any(not(windows), test))]
use anyhow::anyhow;
#[cfg(any(not(windows), test))]
use anyhow::Context;
use anyhow::Result;
#[cfg(any(not(windows), test))]
use std::path::Path;
use std::path::PathBuf;

/// 登录自启条目。放在 `$XDG_CONFIG_HOME/autostart/` 下。
#[cfg(any(not(windows), test))]
pub const AUTOSTART_FILE_NAME: &str = "pin-tool-autostart.desktop";

/// GlobalShortcuts portal 依赖的 app id 条目，文件名必须与打包文件一致。
#[cfg(any(not(windows), test))]
pub const APP_ID_FILE_NAME: &str = "pin.tool.PinTool.desktop";

/// 单个 desktop 条目在磁盘上的实际状态。
///
/// 打开的窗口按它决定复选框与提示：文件是否存在是权威，解析失败**不能**当作“未启用”，
/// 否则用户明明开着自启却被告知没开，甚至会被静默删除条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryStatus {
    /// 文件不存在 = 未启用。
    Missing,
    /// 存在且 `Exec` 的第一个参数就是当前可执行文件的绝对路径。
    Current,
    /// 存在但指向别的路径（例如二进制被移动、或手抄的 `pin-tool daemon`）。
    Stale { exec: PathBuf },
    /// 存在但无法读取或不符合 Desktop Entry 语法。
    Broken { reason: String },
    /// 条目存在，但被显式禁用（`Hidden=true` 或
    /// `X-GNOME-Autostart-enabled=false`）。
    ///
    /// 与 [`EntryStatus::Missing`] 一样视为未启用，但保存时**不能**自动重写：
    /// 那是用户在 GNOME「启动应用程序」里做的决定。
    Disabled,
}

impl EntryStatus {
    /// 条目是否会随登录生效；是否指向当前 exe 由 [`EntryStatus::Stale`] 单独提示。
    pub fn enabled(&self) -> bool {
        !matches!(self, EntryStatus::Missing | EntryStatus::Disabled)
    }

    /// 条目需要被重写：过期或损坏。损坏时重写而不是删除，避免丢掉用户的条目。
    #[cfg(any(not(windows), test))]
    pub fn needs_rewrite(&self) -> bool {
        matches!(self, EntryStatus::Stale { .. } | EntryStatus::Broken { .. })
    }
}

/// 点击「开机自启」失败时用于回滚的状态快照。
///
/// Linux 的权威状态是两个桌面文件的字节；Windows 是一个注册表值。
/// 快照必须记录“点击前”的原始形态，而不是“是否启用”，否则过期/损坏条目
/// 在回滚时会被改写成另一个值。
#[derive(Debug)]
pub enum AutostartSnapshot {
    #[cfg(any(not(windows), test))]
    Files(Vec<(PathBuf, Option<Vec<u8>>)>),
    #[cfg(windows)]
    Registry(Option<String>),
}

/// 两个平台的自启后端共用这套操作。
///
/// 首选项的保存/点击自启只依赖这个接口，不再直接读桌面文件；
/// Linux 实现保持原有 XDG 行为，Windows 实现操作 HKCU Run。
pub trait AutostartOps {
    fn status(&self) -> EntryStatus;
    fn set_enabled(&self, enabled: bool) -> Result<()>;
    fn ensure_app_id(&self) -> Result<()>;
    fn repair_stale(&self) -> Result<()>;
    fn snapshot(&self) -> Result<AutostartSnapshot>;
    fn restore(&self, snapshot: &AutostartSnapshot) -> std::result::Result<(), String>;
    /// 首选项「关于」里展示的自启位置（文件路径或注册表键）。
    fn autostart_location(&self) -> String;
    /// app id 条目位置；Windows 没有这个概念，返回 `None`。
    fn app_id_location(&self) -> Option<String>;
}

/// 当前平台的自启后端。
pub type PlatformAutostart = Box<dyn AutostartOps>;

/// 只在真正运行首选项时选择平台；测试直接构造具体后端。
pub fn platform_for_current_user() -> Result<PlatformAutostart> {
    #[cfg(windows)]
    {
        Ok(Box::new(windows::WindowsAutostart::for_current_user()?))
    }
    #[cfg(not(windows))]
    {
        Ok(Box::new(Autostart::for_current_user()?))
    }
}

#[cfg(windows)]
mod windows;

/// 可注入的自启条目管理器。
#[cfg(any(not(windows), test))]
pub struct Autostart {
    config_dir: PathBuf,
    data_dir: PathBuf,
    exe: PathBuf,
}

#[cfg(any(not(windows), test))]
impl Autostart {
    /// `config_dir` / `data_dir` 是 XDG 根目录（不是 `autostart` / `applications`），
    /// `exe` 必须是当前可执行文件的绝对路径，否则条目登录后仍会因 `PATH` 找不到而失败。
    pub fn new(
        config_dir: impl Into<PathBuf>,
        data_dir: impl Into<PathBuf>,
        exe: impl Into<PathBuf>,
    ) -> Self {
        Self {
            config_dir: config_dir.into(),
            data_dir: data_dir.into(),
            exe: exe.into(),
        }
    }

    /// 当前用户的真实路径。只在真正安装条目时调用，测试走 [`Autostart::new`]。
    pub fn for_current_user() -> Result<Self> {
        let config_dir = dirs::config_dir().context("无法确定用户配置目录（XDG_CONFIG_HOME）")?;
        let data_dir = dirs::data_dir().context("无法确定用户数据目录（XDG_DATA_HOME）")?;
        let exe = crate::platform::current_executable()?;
        Ok(Self::new(config_dir, data_dir, exe))
    }

    pub fn autostart_path(&self) -> PathBuf {
        self.config_dir.join("autostart").join(AUTOSTART_FILE_NAME)
    }

    pub fn app_id_path(&self) -> PathBuf {
        self.data_dir.join("applications").join(APP_ID_FILE_NAME)
    }

    /// 登录自启条目的当前状态（文件为准）。
    pub fn status(&self) -> EntryStatus {
        inspect_entry(&self.autostart_path(), &self.exe)
    }

    /// app id 条目的当前状态；用于判断“缺失或过期时才重写”。
    pub fn app_id_status(&self) -> EntryStatus {
        inspect_entry(&self.app_id_path(), &self.exe)
    }

    /// 勾选 / 取消开机自启（调用方负责随后回写 `config.autostart`）。
    ///
    /// 启用和关闭都先装 app id 条目：它是 Wayland 全局热键的前置条件，
    /// 关闭自启也不会删除它；即使随后写/删 autostart 失败，也不会留下
    /// “守护进程缺少 app id、热键注册不了”的半残状态。
    pub fn set_enabled(&self, enabled: bool) -> Result<()> {
        // 不论开启还是关闭都先确保 app id 条目：关闭自启不会删除它，
        // 而运行中的守护进程仍靠它注册 Wayland 全局热键。用户手动装过条目、
        // 或用桌面工具清理过 app id 时，这里顺手补回，避免只剩“半个桌面集成”。
        self.ensure_app_id()?;
        if enabled {
            return write_entry_file(&self.autostart_path(), &self.autostart_entry()?);
        }
        // 关闭自启只删这个条目；app id 仍被运行中的守护进程需要，绝不能顺手删掉。
        remove_entry_file(&self.autostart_path())
    }

    /// 确保 app id 条目存在且指向当前可执行文件。
    ///
    /// 已经正确时不重写：普通保存会反复调用这里，无谓地改文件时间会让备份/同步工具误报。
    pub fn ensure_app_id(&self) -> Result<()> {
        if self.app_id_status() == EntryStatus::Current {
            return Ok(());
        }
        write_entry_file(&self.app_id_path(), &self.app_id_entry()?)
    }

    /// 修复已存在的自启条目（过期或损坏时重写为当前可执行文件）。
    ///
    /// 文件不存在时保持不存在：关闭自启的用户保存其它设置时，不能被“修复”成开启。
    pub fn repair_stale(&self) -> Result<()> {
        // 文件不存在时保持不存在：关闭自启的用户保存其它设置时，不能被“修复”成开启。
        if !self.status().needs_rewrite() {
            return Ok(());
        }
        write_entry_file(&self.autostart_path(), &self.autostart_entry()?)
    }

    /// autostart 条目文本。字段顺序与 `packaging/pin-tool-autostart.desktop` 保持一致。
    pub fn autostart_entry(&self) -> Result<String> {
        Ok(format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=Pin Tool\n\
             Name[zh_CN]=Pin Tool 截图贴图\n\
             Comment=Snip, annotate, and pin screenshots\n\
             Comment[zh_CN]=登录后自动启动，提供截图与贴图热键\n\
             Exec={} daemon\n\
             Icon=accessories-screenshot\n\
             Terminal=false\n\
             X-GNOME-Autostart-enabled=true\n\
             X-GNOME-Autostart-Delay=2\n",
            quote_exec_arg(&self.exe)?
        ))
    }

    /// app id 条目文本。字段与 `packaging/pin.tool.PinTool.desktop` 保持一致。
    pub fn app_id_entry(&self) -> Result<String> {
        Ok(format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=Pin Tool\n\
             Name[zh_CN]=Pin Tool 截图贴图\n\
             Comment=Snip, annotate, and pin screenshots\n\
             Comment[zh_CN]=截图、标注并贴到屏幕上\n\
             Exec={} daemon\n\
             Icon=accessories-screenshot\n\
             Terminal=false\n\
             NoDisplay=true\n\
             Categories=Graphics;Utility;\n\
             Keywords=screenshot;snip;capture;pin;贴图;截图;\n\
             StartupNotify=false\n",
            quote_exec_arg(&self.exe)?
        ))
    }
}

#[cfg(any(not(windows), test))]
impl AutostartOps for Autostart {
    fn status(&self) -> EntryStatus {
        Autostart::status(self)
    }

    fn set_enabled(&self, enabled: bool) -> Result<()> {
        Autostart::set_enabled(self, enabled)
    }

    fn ensure_app_id(&self) -> Result<()> {
        Autostart::ensure_app_id(self)
    }

    fn repair_stale(&self) -> Result<()> {
        Autostart::repair_stale(self)
    }

    fn snapshot(&self) -> Result<AutostartSnapshot> {
        let mut entries = Vec::with_capacity(2);
        for path in [self.autostart_path(), self.app_id_path()] {
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => Some(bytes),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("无法读取自启快照 {}，已取消修改", path.display())
                    });
                }
            };
            entries.push((path, bytes));
        }
        Ok(AutostartSnapshot::Files(entries))
    }

    fn restore(&self, snapshot: &AutostartSnapshot) -> std::result::Result<(), String> {
        // Windows 上快照可能是注册表；Linux 只有文件。写成 match 而不是 let-else，
        // 因为非 Windows 构建里 Files 是唯一变体（let-else 会被判为不可反驳）。
        // 单臂 match 在 Linux 上会触发 infallible_destructuring_match，这是有意为之。
        #[allow(clippy::infallible_destructuring_match)]
        let entries = match snapshot {
            AutostartSnapshot::Files(entries) => entries,
            #[cfg(windows)]
            AutostartSnapshot::Registry(_) => {
                return Err("自启快照类型与后端不匹配".into());
            }
        };
        let app_id_path = self.app_id_path();
        let mut failures = Vec::new();
        for (path, bytes) in entries {
            // app id 条目是运行中 daemon 注册 Wayland 热键的前提，创建本身也是
            // 幂等的；回滚只撤销 autostart 条目与配置，不撤销它。
            // 删掉它会让已授予的热键权限失效，下次还要重新授权。
            if path == &app_id_path {
                continue;
            }
            let result: Result<()> = match bytes {
                Some(bytes) => crate::fsutil::write_atomic(path, bytes),
                None => match std::fs::remove_file(path) {
                    Ok(()) => Ok(()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(err) => Err(err.into()),
                },
            };
            if let Err(err) = result {
                failures.push(format!("{}：{err}", path.display()));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("；"))
        }
    }

    fn autostart_location(&self) -> String {
        self.autostart_path().display().to_string()
    }

    fn app_id_location(&self) -> Option<String> {
        Some(self.app_id_path().display().to_string())
    }
}

/// 按 Desktop Entry 规范把可执行文件路径写成 `Exec` 的第一个命令行参数。
///
/// 始终加双引号：路径里的空格不需要调用方额外判断，也让「路径含特殊字符」只有一处处理。
/// 规范只承认 `\"`、`` \` ``、`\$`、`\\` 四种转义；这里对它们逐一转义，
/// 其余字符原样保留，保证同一套规则下解析回来仍是原路径。
#[cfg(any(not(windows), test))]
fn quote_exec_arg(path: &Path) -> Result<String> {
    // 裸命令（非绝对路径）会重新依赖 PATH，正是自启条目最常见的失效原因，宁可直接拒绝。
    if !path.is_absolute() {
        return Err(anyhow!(
            "自启条目必须使用绝对路径，当前为 {}",
            path.display()
        ));
    }
    let text = path
        .to_str()
        .ok_or_else(|| anyhow!("可执行文件路径不是有效的 UTF-8：{}", path.display()))?;
    if text.contains(['\n', '\r']) {
        // Exec 是单行值，规范没有换行转义；这样的路径即使写进去也无法被启动器还原。
        return Err(anyhow!(
            "可执行文件路径包含换行，无法写入桌面条目：{}",
            path.display()
        ));
    }

    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for ch in text.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '`' => quoted.push_str("\\`"),
            '$' => quoted.push_str("\\$"),
            // Exec 里的 % 是字段码（%f/%U…），字面百分号必须写成 %% 才不会在启动时被替换。
            '%' => quoted.push_str("%%"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    Ok(quoted)
}

/// 读取一个 desktop 条目并判断它是否指向当前可执行文件。
///
/// 读取失败与语法错误都归为 [`EntryStatus::Broken`]，绝不返回“未启用”：
/// 文件确实存在，只是我们读不懂，删掉它或假装没开都会让用户的登录行为与界面不一致。
#[cfg(any(not(windows), test))]
fn inspect_entry(path: &Path, exe: &Path) -> EntryStatus {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            // GNOME「启动应用程序」里的禁用开关只改这两个键，文件并不会消失；
            // 继续把它当“已启用”会让界面与真实登录行为相反。
            if desktop_entry_flag(&text, "Hidden") == Some(true)
                || desktop_entry_flag(&text, "X-GNOME-Autostart-enabled") == Some(false)
            {
                return EntryStatus::Disabled;
            }
            match parse_exec_program(&text) {
                // 只有绝对路径才算“指向当前 exe”：裸命令能否解析取决于登录时的 PATH。
                Ok(program) if program.is_absolute() && program == exe => EntryStatus::Current,
                Ok(program) => EntryStatus::Stale { exec: program },
                Err(reason) => EntryStatus::Broken { reason },
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => EntryStatus::Missing,
        Err(err) => EntryStatus::Broken {
            reason: format!("无法读取：{err}"),
        },
    }
}

/// 读取 `[Desktop Entry]` 组里的布尔键；键不存在返回 `None`。
///
/// 只做 `key=value` 行匹配，不实现 GKeyFile 的完整语义：这两个键由
/// GNOME 工具写成最简单的 `true`/`false`。
#[cfg(any(not(windows), test))]
fn desktop_entry_flag(text: &str, key: &str) -> Option<bool> {
    let mut group = "";
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            group = name.trim();
            continue;
        }
        if group != "Desktop Entry" {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name.trim() == key {
            return Some(matches!(value.trim(), "true" | "1"));
        }
    }
    None
}

/// 取出 `[Desktop Entry]` 组里 `Exec` 的第一个参数。
///
/// 只做 Desktop Entry 的 Exec 层反转义（参数整体可加双引号，引号内承认
/// `\"`、`` \` ``、`\$`、`\\`），不实现 GKeyFile 的 `\s`/`\n` 之类值级转义：
/// 本程序写出的条目只用引号化，手写条目若用了那些写法会被判为损坏并重写，
/// 而不是被误解成另一条路径后静默留下。
#[cfg(any(not(windows), test))]
fn parse_exec_program(text: &str) -> Result<PathBuf, String> {
    let mut group = "";
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            group = name.trim();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if group == "Desktop Entry" && key.trim() == "Exec" {
            return parse_exec_first_arg(value);
        }
    }
    Err("缺少 [Desktop Entry] 的 Exec 行".into())
}

/// 解析 `Exec` 的第一个参数；其余参数（如 `daemon`）与判断无关。
#[cfg(any(not(windows), test))]
fn parse_exec_first_arg(value: &str) -> Result<PathBuf, String> {
    let mut chars = value.trim_start().chars().peekable();
    let token = match chars.peek() {
        None => return Err("Exec 为空".into()),
        Some('"') => {
            chars.next();
            let mut token = String::new();
            loop {
                match chars.next() {
                    None => return Err("Exec 的引号未闭合".into()),
                    Some('"') => break,
                    Some('\\') => match chars.next() {
                        Some(escaped @ ('"' | '`' | '$' | '\\')) => token.push(escaped),
                        // 未定义的转义没有唯一含义，宁可报损坏也不要猜。
                        Some(other) => return Err(format!("Exec 含无效转义 \\{other}")),
                        None => return Err("Exec 以反斜杠结尾".into()),
                    },
                    Some(other) => token.push(other),
                }
            }
            if chars.peek().is_some_and(|c| !c.is_whitespace()) {
                return Err("Exec 的引号后存在多余字符".into());
            }
            token
        }
        // 未加引号的参数（例如打包文件里的 `pin-tool daemon`）原样取到空白为止。
        Some(_) => chars.take_while(|c| !c.is_whitespace()).collect(),
    };

    if token.is_empty() {
        return Err("Exec 为空".into());
    }
    Ok(PathBuf::from(decode_field_codes(&token)))
}

/// Exec 里的 `%` 是字段码，只有 `%%` 表示字面百分号（生成时做了对应转义）。
#[cfg(any(not(windows), test))]
fn decode_field_codes(token: &str) -> String {
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '%' && chars.peek() == Some(&'%') {
            chars.next();
            out.push('%');
        } else {
            out.push(ch);
        }
    }
    out
}

/// 原子写入桌面条目；父目录（`autostart/`、`applications/`）由 `write_atomic` 创建。
#[cfg(any(not(windows), test))]
fn write_entry_file(path: &Path, text: &str) -> Result<()> {
    crate::fsutil::write_atomic(path, text.as_bytes())
        .with_context(|| format!("无法写入桌面条目 {}", path.display()))
}

/// 删除桌面条目；不存在视为成功，保证“取消勾选”可以重复执行。
#[cfg(any(not(windows), test))]
fn remove_entry_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("无法删除桌面条目 {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 临时目录 + 注入路径，测试不读写真实用户目录。
    fn temp_autostart(name: &str) -> (tempfile::TempDir, Autostart, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("bin").join(name);
        let autostart = Autostart::new(dir.path().join("config"), dir.path().join("data"), &exe);
        (dir, autostart, exe)
    }

    fn without_exec(text: &str) -> Vec<&str> {
        text.lines()
            .filter(|line| !line.starts_with("Exec="))
            .collect()
    }

    #[test]
    fn autostart_entry_uses_packaging_fields_with_absolute_exec() {
        let (_dir, autostart, exe) = temp_autostart("pin-tool");
        let text = autostart.autostart_entry().unwrap();

        // 打包文件是字段清单的权威来源：除 Exec 之外必须逐行一致。
        assert_eq!(
            without_exec(&text),
            without_exec(include_str!("../packaging/pin-tool-autostart.desktop"))
        );
        // 中文会话里显示中文名称与说明，与 app id 条目和界面语言保持一致。
        assert!(text.contains("\nName[zh_CN]=Pin Tool 截图贴图\n"), "{text}");
        assert!(
            text.contains("\nComment[zh_CN]="),
            "自启条目缺少中文说明：{text}"
        );
        // Exec 必须是带引号的绝对路径 + daemon 参数，不能再依赖 PATH。
        assert!(
            text.contains(&format!("Exec={} daemon", quote_exec_arg(&exe).unwrap())),
            "{text}"
        );
    }

    #[test]
    fn disabling_ensures_the_app_id_entry_still_exists() {
        // 用户可能只手动复制了 autostart 条目（或 app id 被别的东西删掉），
        // 关闭自启时也必须补回 app id：运行中的守护进程仍靠它注册 Wayland 热键。
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        write_entry(
            &autostart,
            b"[Desktop Entry]\nType=Application\nExec=\"/opt/old/pin-tool\" daemon\n",
        );
        assert_eq!(autostart.app_id_status(), EntryStatus::Missing);

        autostart.set_enabled(false).unwrap();

        assert_eq!(autostart.status(), EntryStatus::Missing);
        assert_eq!(
            autostart.app_id_status(),
            EntryStatus::Current,
            "关闭自启不能留下缺失的 app id 条目"
        );
    }

    #[test]
    fn app_id_entry_matches_packaging_and_is_hidden() {
        let (_dir, autostart, exe) = temp_autostart("pin-tool");
        let text = autostart.app_id_entry().unwrap();

        assert_eq!(
            without_exec(&text),
            without_exec(include_str!("../packaging/pin.tool.PinTool.desktop")),
            "app id 条目必须与打包文件同字段"
        );
        assert!(
            text.contains(&format!("Exec={} daemon", quote_exec_arg(&exe).unwrap())),
            "{text}"
        );
        assert!(text.contains("\nNoDisplay=true\n"), "{text}");
    }

    #[test]
    fn entry_paths_follow_xdg_layout_and_packaged_filenames() {
        let dir = tempfile::tempdir().unwrap();
        let autostart =
            Autostart::new(dir.path().join("config"), dir.path().join("data"), "/opt/x");

        assert_eq!(
            autostart.autostart_path(),
            dir.path()
                .join("config/autostart/pin-tool-autostart.desktop")
        );
        assert_eq!(
            autostart.app_id_path(),
            dir.path()
                .join("data/applications/pin.tool.PinTool.desktop")
        );
        assert_eq!(AUTOSTART_FILE_NAME, "pin-tool-autostart.desktop");
        assert_eq!(APP_ID_FILE_NAME, "pin.tool.PinTool.desktop");
    }

    /// 把给定字节直接写到 autostart 条目位置，模拟用户/其他工具留下的文件。
    fn write_entry(autostart: &Autostart, bytes: &[u8]) {
        let path = autostart.autostart_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn hidden_or_disabled_entries_report_disabled_without_rewriting() {
        // 用户在 GNOME「启动应用程序」里禁用只会改这两个键，文件仍在。
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        for bytes in [
            b"[Desktop Entry]\nType=Application\nHidden=true\n".as_slice(),
            b"[Desktop Entry]\nType=Application\nX-GNOME-Autostart-enabled=false\n".as_slice(),
        ] {
            write_entry(&autostart, bytes);
            let status = autostart.status();
            assert_eq!(
                status,
                EntryStatus::Disabled,
                "{}",
                String::from_utf8_lossy(bytes)
            );
            assert!(!status.enabled());
            assert!(!status.needs_rewrite(), "用户的禁用决定不能被自动重写");
        }
    }

    #[test]
    fn missing_entry_means_disabled() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");

        let status = autostart.status();
        assert_eq!(status, EntryStatus::Missing);
        assert!(!status.enabled());
        assert!(!status.needs_rewrite());
    }

    #[test]
    fn generated_entry_parses_back_as_current() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        let text = autostart.autostart_entry().unwrap();
        write_entry(&autostart, text.as_bytes());

        assert_eq!(autostart.status(), EntryStatus::Current);
    }

    #[test]
    fn exec_special_characters_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        // 空格、双引号、反引号、美元符、百分号、中文都必须能写进去再解析回来。
        let exe = dir.path().join("我的 工具").join("pin\"tool`$100%");
        let autostart = Autostart::new(dir.path().join("config"), dir.path().join("data"), &exe);
        let text = autostart.autostart_entry().unwrap();

        assert!(
            text.contains(r#"\""#) && text.contains(r"\`") && text.contains(r"\$"),
            "引号/反引号/美元符必须转义：{text}"
        );
        assert!(text.contains("%%"), "字面百分号必须写成 %%：{text}");

        write_entry(&autostart, text.as_bytes());
        assert_eq!(autostart.status(), EntryStatus::Current);
    }

    #[test]
    fn entry_pointing_at_another_executable_is_enabled_but_stale() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        write_entry(
            &autostart,
            b"[Desktop Entry]\nType=Application\nExec=\"/opt/old/pin-tool\" daemon\n",
        );

        let status = autostart.status();
        assert_eq!(
            status,
            EntryStatus::Stale {
                exec: PathBuf::from("/opt/old/pin-tool")
            }
        );
        // 过期条目仍然算“已启用”：登录时它确实会尝试启动，只是启动的可能是别的东西。
        assert!(status.enabled());
        assert!(status.needs_rewrite());
    }

    #[test]
    fn path_dependent_exec_from_docs_is_stale() {
        // README 里手抄的 `Exec=pin-tool daemon` 依赖 PATH，不是绝对路径。
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        write_entry(
            &autostart,
            include_str!("../packaging/pin-tool-autostart.desktop").as_bytes(),
        );

        assert_eq!(
            autostart.status(),
            EntryStatus::Stale {
                exec: PathBuf::from("pin-tool")
            }
        );
    }

    #[test]
    fn broken_entries_stay_enabled_and_ask_for_rewrite() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        let cases: &[(&str, &[u8])] = &[
            ("空文件", b""),
            ("没有组", b"Exec=\"/opt/pin-tool\" daemon\n"),
            (
                "没有 Exec",
                b"[Desktop Entry]\nType=Application\nName=Pin Tool\n",
            ),
            ("Exec 为空", b"[Desktop Entry]\nExec=\n"),
            (
                "引号未闭合",
                b"[Desktop Entry]\nExec=\"/opt/pin-tool daemon\n",
            ),
            (
                "非法转义",
                b"[Desktop Entry]\nExec=\"/opt/\\qpin-tool\" daemon\n",
            ),
            ("非 UTF-8", b"[Desktop Entry]\nExec=\"/opt/\xff\" daemon\n"),
            (
                "Exec 在别的组",
                b"[Desktop Entry]\nType=Application\n[Other]\nExec=/opt/pin-tool\n",
            ),
        ];

        for (name, bytes) in cases {
            write_entry(&autostart, bytes);
            let status = autostart.status();
            assert!(status.enabled(), "{name}：存在即启用，实际 {status:?}");
            assert!(
                status.needs_rewrite(),
                "{name}：必须提示重写，实际 {status:?}"
            );
            assert!(
                matches!(status, EntryStatus::Broken { .. }),
                "{name}：应报告为损坏，实际 {status:?}"
            );
        }
    }

    #[test]
    fn directory_in_place_of_entry_is_broken() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        std::fs::create_dir_all(autostart.autostart_path()).unwrap();

        let status = autostart.status();
        assert!(status.enabled() && status.needs_rewrite(), "{status:?}");
    }

    #[test]
    fn snapshot_reports_read_errors_instead_of_claiming_the_entry_is_missing() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        // 目录不是 desktop 文件：读取会失败，但快照不能把它折叠成 None，
        // 否则后续回滚会删除这个目录（或掩盖原来的权限/占用问题）。
        std::fs::create_dir_all(autostart.autostart_path()).unwrap();

        let err = autostart.snapshot().unwrap_err();
        assert!(format!("{err:#}").contains("无法读取自启快照"));
    }

    #[test]
    fn enabling_writes_autostart_and_app_id_entries() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");

        autostart.set_enabled(true).unwrap();

        assert_eq!(autostart.status(), EntryStatus::Current);
        // app id 条目是 Wayland 热键的前置条件，必须和自启一起装好。
        assert_eq!(autostart.app_id_status(), EntryStatus::Current);
    }

    #[test]
    fn disabling_removes_autostart_but_keeps_app_id() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        autostart.set_enabled(true).unwrap();

        autostart.set_enabled(false).unwrap();

        assert_eq!(autostart.status(), EntryStatus::Missing);
        // 关闭自启不影响运行中的守护进程注册全局热键，app id 必须留着。
        assert_eq!(autostart.app_id_status(), EntryStatus::Current);
    }

    #[test]
    fn disabling_without_entry_is_a_no_op() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");

        autostart.set_enabled(false).unwrap();

        assert_eq!(autostart.status(), EntryStatus::Missing);
    }

    #[test]
    fn enabling_rewrites_stale_entry() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        write_entry(
            &autostart,
            b"[Desktop Entry]\nType=Application\nExec=\"/opt/old/pin-tool\" daemon\n",
        );

        autostart.set_enabled(true).unwrap();

        assert_eq!(autostart.status(), EntryStatus::Current);
    }

    #[test]
    fn enabling_rewrites_broken_entry() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        write_entry(&autostart, b"not a desktop file");

        autostart.set_enabled(true).unwrap();

        assert_eq!(autostart.status(), EntryStatus::Current);
    }

    #[test]
    fn ensure_app_id_creates_missing_entry() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        assert_eq!(autostart.app_id_status(), EntryStatus::Missing);

        autostart.ensure_app_id().unwrap();

        assert_eq!(autostart.app_id_status(), EntryStatus::Current);
    }

    #[test]
    fn ensure_app_id_rewrites_entry_from_another_path() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        let path = autostart.app_id_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "[Desktop Entry]\nType=Application\nExec=\"/opt/old/pin-tool\" daemon\n",
        )
        .unwrap();

        autostart.ensure_app_id().unwrap();

        assert_eq!(autostart.app_id_status(), EntryStatus::Current);
    }

    #[test]
    fn repairing_rewrites_stale_and_broken_entries() {
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");
        for bytes in [
            b"[Desktop Entry]\nExec=\"/opt/old/pin-tool\" daemon\n".as_slice(),
            b"\x00broken".as_slice(),
        ] {
            write_entry(&autostart, bytes);
            autostart.repair_stale().unwrap();
            assert_eq!(autostart.status(), EntryStatus::Current);
        }
    }

    #[test]
    fn repairing_does_not_create_a_missing_entry() {
        // 关闭自启时文件本来就不存在；普通保存不能把它“修复”成开启。
        let (_dir, autostart, _exe) = temp_autostart("pin-tool");

        autostart.repair_stale().unwrap();

        assert_eq!(autostart.status(), EntryStatus::Missing);
    }

    #[cfg(unix)]
    #[test]
    fn backslash_in_exec_path_round_trips() {
        // Unix 上反斜杠是普通字符，必须写成 `\\` 才能与转义符区分。
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("a\\b").join("pin-tool");
        let autostart = Autostart::new(dir.path().join("config"), dir.path().join("data"), &exe);
        let text = autostart.autostart_entry().unwrap();
        assert!(text.contains(r"a\\b"), "{text}");

        write_entry(&autostart, text.as_bytes());
        assert_eq!(autostart.status(), EntryStatus::Current);
    }

    #[test]
    fn relative_executable_path_is_rejected_instead_of_writing_a_path_dependent_entry() {
        let dir = tempfile::tempdir().unwrap();
        let autostart = Autostart::new(
            dir.path().join("config"),
            dir.path().join("data"),
            "pin-tool",
        );

        let err = autostart.set_enabled(true).unwrap_err();
        assert!(
            format!("{err:#}").contains("绝对路径"),
            "错误要说明原因：{err:#}"
        );
        assert_eq!(autostart.status(), EntryStatus::Missing);
    }
}
