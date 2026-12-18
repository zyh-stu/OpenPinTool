//! Windows 开机自启后端：HKCU\Software\Microsoft\Windows\CurrentVersion\Run。
//!
//! 为什么用注册表而不是启动文件夹：不需要 COM 创建 `.lnk`，用户能在
//! 「任务管理器 → 启动应用」里看到并禁用，读写/校验也只有一条值。
//!
//! 访问层抽成 [`Registry`]，单测用内存实现验证状态判定、写入、删除与回滚，
//! 不碰真实注册表。
//!
//! 读路径只打开 Run 键，写路径（启用自启）允许创建：精简镜像或被清理工具删过
//! Run 键的机器上，只 `open_subkey` 会让「勾选自启」永远失败且不自愈（DMN-12）。
//! 本地手工验证：用注册表编辑器删除 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//! 后勾选开机自启，值应写入成功；关闭自启不应重新创建空键。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
use winreg::RegKey;

use super::{AutostartOps, AutostartSnapshot, EntryStatus};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "Pin Tool";

/// 注册表访问的最小接口；真实实现是 HKCU Run，测试实现是内存值。
trait Registry: Send + Sync {
    fn get(&self) -> Result<Option<String>>;
    fn set(&self, value: &str) -> Result<()>;
    fn delete(&self) -> Result<()>;
}

struct HkcuRun;

impl HkcuRun {
    /// 读路径：只打开，不创建。
    ///
    /// Run 键在正常系统上一定存在；缺失时原样返回 `NotFound`，由调用方当作
    /// 「没有启动项」。绝不能为了读而顺手建键：`status()` 是只读操作，建键
    /// 会留下一个空 Run 键，还会让「未启用」看起来像写入失败（DMN-12）。
    fn read_key() -> Result<RegKey> {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_READ | KEY_WRITE)
            .context("无法打开 HKCU 启动项")
    }

    /// 写路径：允许创建键。
    ///
    /// 精简系统镜像、被清理工具删过 Run 键的机器上，`open_subkey_with_flags`
    /// 会直接失败，表现为「勾选开机自启无效且永远不自愈」。`create_subkey`
    /// 只在键不存在时创建，已存在等价于打开；`Run` 键本身没有需要保留的值。
    /// 真实注册表无法在单测里安全演练，这里用内存实现覆盖状态机，
    /// 手工验证方式见模块文档（删除 Run 键后勾选自启应成功）。
    fn write_key() -> Result<RegKey> {
        RegKey::predef(HKEY_CURRENT_USER)
            .create_subkey_with_flags(RUN_KEY, KEY_WRITE)
            .map(|(key, _disposition)| key)
            .context("无法打开或创建 HKCU 启动项")
    }
}

/// 错误链的根因是不是「键/值不存在」。
///
/// `anyhow::Context` 会把 `io::Error` 包一层，不能直接 `downcast` 顶层错误；
/// 读路径与删除路径据此把「Run 键不存在」当作正常空状态，而不是坏配置。
fn key_missing(err: &anyhow::Error) -> bool {
    err.root_cause()
        .downcast_ref::<std::io::Error>()
        .is_some_and(|err| err.kind() == std::io::ErrorKind::NotFound)
}

impl Registry for HkcuRun {
    fn get(&self) -> Result<Option<String>> {
        let key = match Self::read_key() {
            Ok(key) => key,
            // Run 键不存在 == 从未写入启动项。报 `Broken` 会让用户看到
            // 「无法读取启动项」却没有任何可修的东西。
            Err(err) if key_missing(&err) => return Ok(None),
            Err(err) => return Err(err),
        };
        match key.get_value::<String, _>(VALUE_NAME) {
            Ok(value) => Ok(Some(value)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).context("无法读取开机自启注册表值"),
        }
    }

    fn set(&self, value: &str) -> Result<()> {
        Self::write_key()?
            .set_value(VALUE_NAME, &value)
            .context("无法写入开机自启注册表值")
    }

    fn delete(&self) -> Result<()> {
        // 删除不创建键：Run 键不存在时本来就没有启动项，等价于删除成功；
        // 反过来先建键再删值会留下一个空 Run 键。
        let key = match Self::read_key() {
            Ok(key) => key,
            Err(err) if key_missing(&err) => return Ok(()),
            Err(err) => return Err(err),
        };
        match key.delete_value(VALUE_NAME) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err).context("无法删除开机自启注册表值"),
        }
    }
}

/// Windows 自启后端。`exe` 是当前可执行文件的绝对路径。
pub struct WindowsAutostart {
    exe: PathBuf,
    registry: Box<dyn Registry>,
}

impl WindowsAutostart {
    pub fn for_current_user() -> Result<Self> {
        Ok(Self {
            exe: crate::platform::windowless_executable()?,
            registry: Box::new(HkcuRun),
        })
    }

    #[cfg(test)]
    fn with_registry(exe: impl Into<PathBuf>, registry: Box<dyn Registry>) -> Self {
        Self {
            exe: exe.into(),
            registry,
        }
    }

    /// 启动项值：带引号的绝对路径 + daemon 参数，和 Linux 的 Exec 语义一致。
    fn command(&self) -> String {
        format!("\"{}\" daemon", self.exe.display())
    }

    fn status_from(&self, value: Option<String>) -> EntryStatus {
        let Some(command) = value else {
            return EntryStatus::Missing;
        };
        match parse_first_arg(&command) {
            Some(exec) if same_exec(&exec, &self.exe) => EntryStatus::Current,
            Some(exec) => EntryStatus::Stale { exec },
            None => EntryStatus::Broken {
                reason: "启动项命令为空或无法解析".into(),
            },
        }
    }
}

impl AutostartOps for WindowsAutostart {
    fn status(&self) -> EntryStatus {
        match self.registry.get() {
            Ok(value) => self.status_from(value),
            Err(err) => EntryStatus::Broken {
                reason: format!("无法读取启动项：{err:#}"),
            },
        }
    }

    fn set_enabled(&self, enabled: bool) -> Result<()> {
        if enabled {
            self.registry.set(&self.command())
        } else {
            self.registry.delete()
        }
    }

    fn ensure_app_id(&self) -> Result<()> {
        // Windows 的全局热键不依赖 app id 条目。
        Ok(())
    }

    fn repair_stale(&self) -> Result<()> {
        // 只修复“本来就存在”的条目；关闭自启的用户不能因为保存其它设置被重新启用。
        if self.registry.get()?.is_some() {
            self.registry.set(&self.command())?;
        }
        Ok(())
    }

    fn snapshot(&self) -> Result<AutostartSnapshot> {
        // 只有值/键确实不存在时，Registry::get 才返回 Ok(None)；
        // 权限、占用等读取错误必须中止事务，不能伪装成“点击前未启用”。
        Ok(AutostartSnapshot::Registry(self.registry.get()?))
    }

    fn restore(&self, snapshot: &AutostartSnapshot) -> std::result::Result<(), String> {
        // Windows 下 `AutostartSnapshot` 只有 `Registry` 一个变体（`Files` 属于 Unix
        // 文件后端），解构必然成功，所以正式构建里不需要“类型不匹配”的错误分支。
        // 但 `cfg(test)` 会把 Unix 后端一并编译以复用其单测，测试构建中 `Files` 变体
        // 存在，只有那时才需要这个兜底分支；语义仍然是“快照类型不符则拒绝恢复”。
        #[cfg(not(test))]
        let AutostartSnapshot::Registry(value) = snapshot;
        #[cfg(test)]
        let value = match snapshot {
            AutostartSnapshot::Registry(value) => value,
            AutostartSnapshot::Files(_) => return Err("自启快照类型与后端不匹配".into()),
        };
        match value {
            Some(value) => self
                .registry
                .set(value)
                .map_err(|err| format!("无法恢复启动项：{err:#}")),
            None => self
                .registry
                .delete()
                .map_err(|err| format!("无法删除启动项：{err:#}")),
        }
    }

    fn autostart_location(&self) -> String {
        format!(r"HKEY_CURRENT_USER\{RUN_KEY}\{VALUE_NAME}")
    }

    fn app_id_location(&self) -> Option<String> {
        None
    }
}

/// 解析命令行里的第一个参数：支持带引号与不带引号两种写法。
fn parse_first_arg(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let path = &rest[..end];
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    let token = trimmed.split_whitespace().next()?;
    (!token.is_empty()).then(|| PathBuf::from(token))
}

/// Windows 路径大小写不敏感，比较前统一按不区分大小写处理。
fn same_exec(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .eq_ignore_ascii_case(&b.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Memory {
        value: Mutex<Option<String>>,
    }

    impl Memory {
        fn with(value: &str) -> Self {
            Self {
                value: Mutex::new(Some(value.to_string())),
            }
        }

        fn current(&self) -> Option<String> {
            self.value.lock().unwrap().clone()
        }
    }

    impl Registry for Memory {
        fn get(&self) -> Result<Option<String>> {
            Ok(self.current())
        }

        fn set(&self, value: &str) -> Result<()> {
            *self.value.lock().unwrap() = Some(value.to_string());
            Ok(())
        }

        fn delete(&self) -> Result<()> {
            *self.value.lock().unwrap() = None;
            Ok(())
        }
    }

    fn with_value(exe: &str, value: Option<&str>) -> (WindowsAutostart, std::sync::Arc<Memory>) {
        let registry = std::sync::Arc::new(Memory {
            value: Mutex::new(value.map(str::to_string)),
        });
        struct Shared(std::sync::Arc<Memory>);
        impl Registry for Shared {
            fn get(&self) -> Result<Option<String>> {
                self.0.get()
            }
            fn set(&self, value: &str) -> Result<()> {
                self.0.set(value)
            }
            fn delete(&self) -> Result<()> {
                self.0.delete()
            }
        }
        (
            WindowsAutostart::with_registry(exe, Box::new(Shared(registry.clone()))),
            registry,
        )
    }

    struct FailingRegistry;

    impl Registry for FailingRegistry {
        fn get(&self) -> Result<Option<String>> {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "拒绝访问").into())
        }

        fn set(&self, _value: &str) -> Result<()> {
            Ok(())
        }

        fn delete(&self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn snapshot_surfaces_registry_read_errors() {
        let auto =
            WindowsAutostart::with_registry(r"C:\Apps\pin-tool.exe", Box::new(FailingRegistry));

        let err = auto.snapshot().unwrap_err();
        assert!(err.root_cause().downcast_ref::<std::io::Error>().is_some());
    }

    #[test]
    fn missing_value_means_disabled_and_enable_writes_quoted_command() {
        let (auto, memory) = with_value(r"C:\Program Files\Pin Tool\pin-tool.exe", None);
        assert_eq!(auto.status(), EntryStatus::Missing);

        auto.set_enabled(true).unwrap();
        assert_eq!(auto.status(), EntryStatus::Current);
        assert_eq!(
            memory.current().unwrap(),
            "\"C:\\Program Files\\Pin Tool\\pin-tool.exe\" daemon"
        );
    }

    #[test]
    fn another_path_is_stale_and_disable_removes_the_value() {
        let (auto, memory) = with_value(
            r"C:\Apps\pin-tool.exe",
            Some("\"C:\\Old\\pin-tool.exe\" daemon"),
        );
        assert_eq!(
            auto.status(),
            EntryStatus::Stale {
                exec: PathBuf::from(r"C:\Old\pin-tool.exe")
            }
        );

        auto.set_enabled(false).unwrap();
        assert_eq!(auto.status(), EntryStatus::Missing);
        assert!(memory.current().is_none());
    }

    #[test]
    fn path_comparison_is_case_insensitive() {
        let (auto, _) = with_value(
            r"C:\Apps\pin-tool.exe",
            Some("\"c:\\apps\\PIN-TOOL.EXE\" daemon"),
        );
        assert_eq!(auto.status(), EntryStatus::Current);
    }

    #[test]
    fn restore_puts_back_the_previous_value_or_deletes_it() {
        let (auto, memory) = with_value(
            r"C:\Apps\pin-tool.exe",
            Some("\"C:\\Old\\pin-tool.exe\" daemon"),
        );
        let snapshot = auto.snapshot().unwrap();
        auto.set_enabled(true).unwrap();
        auto.restore(&snapshot).unwrap();
        assert_eq!(
            memory.current().unwrap(),
            "\"C:\\Old\\pin-tool.exe\" daemon"
        );

        let snapshot = auto.snapshot().unwrap();
        memory.delete().unwrap();
        auto.restore(&snapshot).unwrap();
        assert_eq!(
            memory.current().unwrap(),
            "\"C:\\Old\\pin-tool.exe\" daemon"
        );
    }

    #[test]
    fn repairing_stale_rewrites_only_existing_values() {
        let (auto, memory) = with_value(
            r"C:\Apps\pin-tool.exe",
            Some("\"C:\\Old\\pin-tool.exe\" daemon"),
        );
        auto.repair_stale().unwrap();
        assert_eq!(
            memory.current().unwrap(),
            "\"C:\\Apps\\pin-tool.exe\" daemon"
        );

        let (auto, memory) = with_value(r"C:\Apps\pin-tool.exe", None);
        auto.repair_stale().unwrap();
        assert!(memory.current().is_none(), "不能把已关闭的自启修复成开启");
    }

    #[test]
    fn missing_registry_key_is_not_a_broken_entry() {
        // `anyhow::Context` 包了一层：必须看根因才能把「Run 键不存在」
        // 和真正的权限/IO 错误区分开（DMN-12）。
        let missing = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "系统找不到指定的注册表项",
        ))
        .context("无法打开 HKCU 启动项");
        assert!(key_missing(&missing));

        let denied = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "拒绝访问",
        ))
        .context("无法打开 HKCU 启动项");
        assert!(
            !key_missing(&denied),
            "权限错误必须继续上报，不能吞成「未启用」"
        );
    }

    #[test]
    fn app_id_is_not_needed_on_windows() {
        let (auto, _) = with_value(r"C:\Apps\pin-tool.exe", None);
        assert!(auto.ensure_app_id().is_ok());
        assert!(auto.app_id_location().is_none());
    }
}
