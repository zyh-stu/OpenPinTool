//! GNOME 自定义快捷键后端。
//!
//! 为什么不用 portal：GNOME 50 的 `xdg-desktop-portal-gnome` 在
//! `globalshortcuts.c` 里把动作模式写死为 `SHELL_ACTION_MODE_NORMAL`，
//! 打开应用网格（OVERVIEW）后不会投递热键。GNOME 自己的自定义快捷键由
//! gnome-settings-daemon 以 `NORMAL | OVERVIEW` 注册，因此这里改走
//! `org.gnome.settings-daemon.plugins.media-keys` 的 `custom-keybindings`。
//!
//! 写入方式：直接调用 `gsettings` CLI，而不是引入 glib/gio 依赖。这样
//! 构建依赖不变，也方便用 fake settings 做单元测试。快捷键会出现在
//! 「系统设置 → 键盘 → 自定义快捷键」，这是该机制的固有代价。

use anyhow::{bail, Context, Result};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{merge_outcome, Outcome};
use crate::config::Config;
use crate::hotkey::Hotkey;
use crate::hotkey_runtime::{decide_with_actual, resolve, ActionDecision, Backend, RebindDecision};

const SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys";
const ENTRY_SCHEMA: &str = "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";
#[cfg(test)]
const PATH_PREFIX: &str = "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/";

/// 三条固定路径。固定而不是随机：重复启动时能复用/覆盖自己的条目，
/// 也便于干净退出时精确删除，不会误删用户其他自定义快捷键。
const ENTRY_PATHS: [&str; 3] = [
    "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/pin-tool-snip/",
    "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/pin-tool-paste/",
    "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/pin-tool-clipboard/",
];
const LABELS: [&str; 3] = ["Pin Tool 截图", "Pin Tool 贴图", "Pin Tool 剪贴板历史"];
const TRIGGERS: [&str; 3] = ["snip", "paste", "clipboard"];

/// 单次 gsettings 调用的上限。
///
/// 为什么不能无限等待：daemon 的重绑走 `hotkeys::reload`，它在主循环线程上同步
/// 调用本模块；gsettings 又可能在会话总线/dconf 挂起时一直不返回，卡住的不只是
/// 热键，托盘菜单、退出与配置轮询都会一起停摆。
const GSETTINGS_TIMEOUT: Duration = Duration::from_secs(2);
/// 轮询子进程状态的间隔：够短以便及时超时，又不至于空转烧 CPU。
const GSETTINGS_POLL: Duration = Duration::from_millis(10);
/// 一次超时后的冷却时间：期间直接快速失败。
///
/// 为什么需要：一次重绑可能连续调用十几次 gsettings（读列表、逐条读写、回读）。
/// 如果会话总线/dconf 已经挂起，只给每次调用 2 秒仍可能让 daemon 主循环累计卡住
/// 几十秒。第一次超时就进入冷却，后续调用立即返回错误，把最坏停顿压到单次 2 秒。
const GSETTINGS_COOLDOWN: Duration = Duration::from_secs(30);

/// 一次多调用操作（`install` / `remove_all`）的总预算。
///
/// 单次 2 秒只限制一次 gsettings；如果每次都「慢但不超时」，十几次调用仍能把
/// daemon 主循环卡住几十秒。超过该预算后剩余调用立即失败。
const GSETTINGS_OPERATION_BUDGET: Duration = Duration::from_secs(5);

/// 最近一次 gsettings 超时的冷却截止时刻；`None`/已过期表示可用。
static GSETTINGS_BLOCKED_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

/// 超时错误的类型标记：用来把「超时」与普通失败区分开，只有超时才触发冷却。
#[derive(Debug)]
struct GsettingsTimedOut;

impl std::fmt::Display for GsettingsTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("gsettings 调用超时")
    }
}

impl std::error::Error for GsettingsTimedOut {}

fn cooldown_remaining(now: Instant) -> Option<Duration> {
    let mut until = GSETTINGS_BLOCKED_UNTIL
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    match *until {
        Some(deadline) if deadline > now => Some(deadline - now),
        Some(_) => {
            *until = None;
            None
        }
        None => None,
    }
}

fn note_gsettings_timeout(now: Instant) {
    let mut until = GSETTINGS_BLOCKED_UNTIL
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    *until = Some(now + GSETTINGS_COOLDOWN);
}

/// 执行一次 gsettings 并收集输出，带硬超时与超时冷却。
///
/// stdout/stderr 各交给一个线程 drain：如果主线程只 `try_wait` 而不读管道，
/// gsettings 在输出超过管道缓冲区（如很长的 `custom-keybindings` 列表）时会
/// 阻塞在 write 上永远不退出，超时逻辑就变成了唯一的退出路径——那会把「慢」
/// 当成「失败」。并发读取保证子进程总能写完并退出。
fn run_gsettings(args: &[&str], timeout: Duration) -> Result<Output> {
    let now = Instant::now();
    if let Some(left) = cooldown_remaining(now) {
        // 冷却期内不再启动子进程：避免每次配置轮询/重绑都再等一次 2 秒。
        bail!(
            "gsettings 最近一次调用超时，{} 秒内跳过（可能是会话总线或 dconf 无响应）",
            left.as_secs().max(1)
        );
    }
    // 单独抽出 program/timeout 参数只为让单测能用 sleep 覆盖超时路径，
    // 运行时仍然固定调用 gsettings（依赖 glib-2.0-bin）。
    match run_bounded("gsettings", args, timeout) {
        Ok(output) => Ok(output),
        Err(err) => {
            if err.downcast_ref::<GsettingsTimedOut>().is_some() {
                note_gsettings_timeout(Instant::now());
            }
            Err(err)
        }
    }
}

fn run_bounded(program: &str, args: &[&str], timeout: Duration) -> Result<Output> {
    // 保留原有提示：gsettings 缺失通常意味着没装 glib-2.0-bin，
    // 只写「无法执行」会让用户不知道要装哪个包。单测传入的其他命令不加这个后缀。
    let hint = if program == "gsettings" {
        "（GNOME 需要 glib-2.0-bin）"
    } else {
        ""
    };
    let mut child = ProcessCommand::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("无法执行 {program}{hint}"))?;

    let mut stdout = child.stdout.take().expect("stdout 已配置为 piped");
    let mut stderr = child.stderr.take().expect("stderr 已配置为 piped");
    let stdout_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        // 读取失败时保留已读到的部分：调用方更关心退出状态与错误文本。
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        buf
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(anyhow::Error::new(err)
                    .context(format!("等待 {program} {} 退出失败", args.join(" "))));
            }
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            // 超时后不 join 读取线程：它们会在 kill 关闭管道后自行结束；
            // 万一有孙进程占着管道，join 会再次把主线程拖住，失去超时的意义。
            return Err(anyhow::Error::new(GsettingsTimedOut).context(format!(
                "{program} {} 超过 {} 秒未返回（已终止子进程，可能是会话总线或 dconf 无响应）",
                args.join(" "),
                timeout.as_secs_f32()
            )));
        }
        std::thread::sleep(GSETTINGS_POLL);
    };

    // 子进程已退出，写端随之关闭，两个读取线程会读到 EOF 并结束。
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// 对 gsettings 的最小抽象；单测用内存实现，运行时调用 CLI。
trait Settings {
    fn get(&self, schema: &str, key: &str) -> Result<String>;
    fn set(&self, schema: &str, key: &str, value: &str) -> Result<()>;
    fn reset(&self, schema: &str, key: &str) -> Result<()>;
    /// 开始一次会连续调用多次 gsettings 的操作（install / remove_all）。
    /// 实现可据此设置总预算；默认无操作，测试替身不受影响。
    fn begin_operation(&self) {}
}

/// 真实实现：每次读写都启动 `gsettings`。只在启动/重绑时发生，不在热键路径上。
struct GsettingsCli {
    /// 当前多调用操作的截止时间；`None` 表示没有进行中的操作。
    deadline: std::cell::Cell<Option<Instant>>,
}

impl GsettingsCli {
    fn new() -> Self {
        Self {
            deadline: std::cell::Cell::new(None),
        }
    }

    /// 本次调用可用的时间：单次上限与操作剩余预算取小；预算耗尽直接失败。
    fn call_timeout(&self) -> Result<Duration> {
        let Some(deadline) = self.deadline.get() else {
            return Ok(GSETTINGS_TIMEOUT);
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!(
                "GNOME 自定义快捷键操作超过 {} 秒总预算，已放弃（会话总线或 dconf 可能无响应）",
                GSETTINGS_OPERATION_BUDGET.as_secs()
            );
        }
        Ok(GSETTINGS_TIMEOUT.min(left))
    }
}

impl Settings for GsettingsCli {
    fn begin_operation(&self) {
        self.deadline
            .set(Some(Instant::now() + GSETTINGS_OPERATION_BUDGET));
    }

    fn get(&self, schema: &str, key: &str) -> Result<String> {
        let output = run_gsettings(&["get", schema, key], self.call_timeout()?)?;
        if !output.status.success() {
            bail!(
                "gsettings get {schema} {key} 失败：{}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn set(&self, schema: &str, key: &str, value: &str) -> Result<()> {
        let output = run_gsettings(&["set", schema, key, value], self.call_timeout()?)?;
        if !output.status.success() {
            bail!(
                "gsettings set {schema} {key} 失败：{}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    fn reset(&self, schema: &str, key: &str) -> Result<()> {
        let output = run_gsettings(&["reset", schema, key], self.call_timeout()?)?;
        if !output.status.success() {
            bail!(
                "gsettings reset {schema} {key} 失败：{}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }
}

/// GNOME 自定义快捷键控制器。
pub(in crate::daemon) struct GnomeCustom {
    settings: Box<dyn Settings>,
    exe: PathBuf,
    current: [Option<Hotkey>; 3],
    config: Config,
}

impl GnomeCustom {
    pub(super) fn start(config: &Config) -> Result<Self> {
        let settings: Box<dyn Settings> = Box::new(GsettingsCli::new());
        // 先读一次，把「没有 gsettings / 没有 GNOME schema」变成启动失败，
        // 让 Controller 回退到 portal，而不是让两条热键静默失效。
        settings
            .get(SCHEMA, "custom-keybindings")
            .context("GNOME 自定义快捷键不可用")?;

        let exe = crate::platform::current_executable().context("无法定位可执行文件")?;
        let mut controller = Self {
            settings,
            exe,
            current: [None, None, None],
            config: config.clone(),
        };

        let resolved = resolve(config);
        let clipboard_enabled = resolved.clipboard_enabled;
        let mut outcomes = controller.install_with_clipboard(
            [
                Some(resolved.snip),
                Some(resolved.paste),
                clipboard_enabled.then_some(resolved.clipboard),
            ],
            clipboard_enabled,
        );
        // 配置非法时 resolve 已回退到默认键；错误要写进状态，不能因为回退成功就吞掉。
        outcomes[0] = merge_outcome(outcomes[0].clone(), resolved.snip_error.clone());
        outcomes[1] = merge_outcome(outcomes[1].clone(), resolved.paste_error.clone());
        outcomes[2] = if clipboard_enabled {
            merge_outcome(outcomes[2].clone(), resolved.clipboard_error.clone())
        } else {
            Outcome::default()
        };
        // 三条都没注册成功时不能报告“已启动”：Controller 只有看到 Err 才会回退到
        // portal/X11。只失败一条仍继续（其他动作可用，DMN-1）。
        if outcomes.iter().all(|outcome| outcome.actual.is_none()) {
            let reason = outcomes
                .iter()
                .filter_map(|outcome| outcome.error.as_deref())
                .collect::<Vec<_>>()
                .join("；");
            anyhow::bail!(
                "GNOME 自定义快捷键三条都没有注册成功：{}",
                if reason.is_empty() {
                    "未知原因"
                } else {
                    reason.as_str()
                }
            );
        }
        publish(config, &outcomes);
        Ok(controller)
    }

    pub(super) fn reload(&mut self, new: &Config) {
        if let Some(outcomes) = self.reload_outcomes(new) {
            publish(new, &outcomes);
        }
    }

    /// 计算本次重绑要发布的结果；`None` 表示热键字段没变，不重绑也不写状态。
    ///
    /// 为什么要在 install 之前取 error：`install` 只反映「系统层面是否写成功」。
    /// 新配置非法时 decision 的 target 是 None，install 会保留旧绑定并返回成功，
    /// 若只信它，状态文件就会写 `error: null`，用户看不到自己把配置改坏了。
    /// 因此必须把 decide 给出的配置错误显式合并回来，再交给 publish。
    fn reload_outcomes(&mut self, new: &Config) -> Option<[Outcome; 3]> {
        // 以实际生效的键为基准：启动冲突回退后配置文本与系统绑定并不相同。
        let RebindDecision::Rebind {
            snip,
            paste,
            clipboard,
        } = decide_with_actual(&self.config, self.current, new)
        else {
            return None;
        };
        // target_or_current 会消费 decision，错误要提前取出。
        let snip_error = snip.error.clone();
        let paste_error = paste.error.clone();
        let clipboard_error = clipboard.error.clone();
        let clipboard_enabled = new.clipboard_history_enabled;
        let targets = [
            target_or_current(snip, self.current[0]),
            target_or_current(paste, self.current[1]),
            if clipboard_enabled {
                target_or_current(clipboard, self.current[2])
            } else {
                None
            },
        ];
        let outcomes = self.install_with_clipboard(targets, clipboard_enabled);
        let outcomes = [
            merge_outcome(outcomes[0].clone(), snip_error),
            merge_outcome(outcomes[1].clone(), paste_error),
            if clipboard_enabled {
                merge_outcome(outcomes[2].clone(), clipboard_error)
            } else {
                Outcome::default()
            },
        ];
        self.config = new.clone();
        Some(outcomes)
    }

    pub(super) fn shutdown(&mut self) {
        if let Err(err) = self.remove_all() {
            eprintln!("pin-tool: 清理 GNOME 自定义快捷键失败: {err:#}");
        }
        self.current = [None, None, None];
    }

    #[cfg(test)]
    fn install(&mut self, targets: [Option<Hotkey>; 3]) -> [Outcome; 3] {
        self.install_with_clipboard(targets, true)
    }

    /// 安装/更新三条快捷键；`clipboard_enabled=false` 时移除第三条并注销它。
    /// 逐动作返回结果：一个键冲突不应该让另一个也失效。
    fn install_with_clipboard(
        &mut self,
        targets: [Option<Hotkey>; 3],
        clipboard_enabled: bool,
    ) -> [Outcome; 3] {
        self.settings.begin_operation();
        let mut outcomes: [Outcome; 3] = [Outcome::default(), Outcome::default(), Outcome::default()];
        let slot_enabled = |slot: usize| slot < 2 || clipboard_enabled;

        let old_list = match self
            .settings
            .get(SCHEMA, "custom-keybindings")
            .and_then(|text| parse_strv(&text).map_err(anyhow::Error::msg))
        {
            Ok(paths) => paths,
            Err(err) => {
                let message = format!("读取 GNOME 自定义快捷键失败：{err:#}");
                // 列表读失败不代表现有绑定失效：GSD 条目没有被改动，
                // 状态文件应继续报告当前实际键位，而不是谎报「无绑定」。
                outcomes[0] = Outcome {
                    actual: self.current[0].map(Hotkey::format),
                    error: Some(message.clone()),
                };
                outcomes[1] = Outcome {
                    actual: self.current[1].map(Hotkey::format),
                    error: Some(message.clone()),
                };
                outcomes[2] = if clipboard_enabled {
                    Outcome {
                        actual: self.current[2].map(Hotkey::format),
                        error: Some(message),
                    }
                } else {
                    Outcome::default()
                };
                return outcomes;
            }
        };
        let others = without_paths(&old_list, &ENTRY_PATHS);
        let old_bindings = [
            self.entry_binding(ENTRY_PATHS[0]).ok(),
            self.entry_binding(ENTRY_PATHS[1]).ok(),
            self.entry_binding(ENTRY_PATHS[2]).ok(),
        ];

        // 先检查冲突，避免把用户已有的 F1 覆盖掉。
        let mut accepted: [Option<Hotkey>; 3] = [None, None, None];
        for slot in 0..3 {
            let Some(target) = targets[slot] else {
                continue;
            };
            if let Some(conflict) = self.conflict(&others, target) {
                outcomes[slot] = Outcome {
                    actual: self.current[slot].map(Hotkey::format),
                    error: Some(format!(
                        "快捷键 {} 已被 GNOME 自定义快捷键「{}」占用",
                        target.format(),
                        conflict
                    )),
                };
                continue;
            }
            accepted[slot] = Some(target);
        }

        // 逐条写 name/command/binding。写失败的条目保持旧值（如果存在），
        // 这样用户改错一个键不会失去原来的绑定。
        for slot in 0..3 {
            let Some(target) = accepted[slot] else {
                continue;
            };
            let result = (|| -> Result<()> {
                self.set_entry(ENTRY_PATHS[slot], "name", &gvariant_string(LABELS[slot]))?;
                self.set_entry(
                    ENTRY_PATHS[slot],
                    "command",
                    &gvariant_string(&self.command_for(TRIGGERS[slot])),
                )?;
                self.set_entry(
                    ENTRY_PATHS[slot],
                    "binding",
                    &gvariant_string(&target.gnome_accelerator()),
                )?;
                self.set_entry(ENTRY_PATHS[slot], "enable-in-lockscreen", "false")?;
                let actual = self.entry_binding(ENTRY_PATHS[slot])?;
                if !same_accelerator(&actual, &target.gnome_accelerator()) {
                    bail!("写入后回读的键位是「{actual}」");
                }
                Ok(())
            })();

            match result {
                Ok(()) => {}
                Err(err) => {
                    outcomes[slot] = Outcome {
                        actual: self.current[slot].map(Hotkey::format),
                        error: Some(format!(
                            "配置 GNOME 自定义快捷键「{}」失败：{err:#}",
                            target.format()
                        )),
                    };
                    accepted[slot] = None;
                    // 回滚这一条的键位，避免开关被写了一半。
                    if let Some(previous) = old_bindings[slot].as_deref() {
                        let _ = self.set_entry(
                            ENTRY_PATHS[slot],
                            "binding",
                            &gvariant_string(previous),
                        );
                    }
                }
            }
        }

        // 列表里只保留：其他应用的条目 + 本次成功的 + 本次无需改动但当前仍在用的；
        // 剪贴板历史关闭时第三条必须从列表中移除，确保 GSD 不再绑定它。
        let mut new_list = others.clone();
        for slot in 0..3 {
            let keep = slot_enabled(slot)
                && (accepted[slot].is_some()
                    || (self.current[slot].is_some()
                        && old_list.iter().any(|path| path == ENTRY_PATHS[slot])));
            if keep {
                new_list.push(ENTRY_PATHS[slot].to_string());
            }
        }
        let mut disabled_removal_failed = [false; 3];

        if new_list != old_list {
            if let Err(err) =
                self.settings
                    .set(SCHEMA, "custom-keybindings", &format_strv(&new_list))
            {
                let message = format!("写入 GNOME 自定义快捷键列表失败：{err:#}");
                // 列表没写进去：本次新增的条目不会生效；已有条目按旧列表继续工作。
                for slot in 0..3 {
                    if accepted[slot].is_some()
                        && !old_list.iter().any(|path| path == ENTRY_PATHS[slot])
                    {
                        outcomes[slot] = Outcome {
                            actual: None,
                            error: Some(message.clone()),
                        };
                        accepted[slot] = None;
                    }
                    if !slot_enabled(slot)
                        && old_list.iter().any(|path| path == ENTRY_PATHS[slot])
                    {
                        // 关闭功能时移除失败：GSD 仍保留旧绑定，状态必须如实显示。
                        disabled_removal_failed[slot] = true;
                        outcomes[slot] = Outcome {
                            actual: self.current[slot].map(Hotkey::format),
                            error: Some(message.clone()),
                        };
                    }
                }
            }
        }

        for slot in 0..3 {
            if !slot_enabled(slot) {
                if !disabled_removal_failed[slot] {
                    self.current[slot] = None;
                    outcomes[slot] = Outcome::default();
                    let path = ENTRY_PATHS[slot];
                    for key in ["name", "command", "binding", "enable-in-lockscreen"] {
                        let _ = self.settings.reset(&entry_schema(path), key);
                    }
                }
                continue;
            }
            if let Some(target) = accepted[slot] {
                self.current[slot] = Some(target);
                outcomes[slot] = Outcome {
                    actual: Some(target.format()),
                    error: None,
                };
            } else if outcomes[slot].error.is_none() {
                // 没有目标且没有失败：保持当前状态，只刷新 actual。
                if targets[slot].is_none() {
                    if let Some(current) = self.current[slot] {
                        outcomes[slot].actual = Some(current.format());
                    }
                }
            }
        }

        // 兜底：没有任何说明但也没有生效的条目，视为失败而不是静默成功。
        for slot in 0..3 {
            if outcomes[slot].actual.is_none()
                && outcomes[slot].error.is_none()
                && targets[slot].is_some()
            {
                outcomes[slot].error = Some("GNOME 未接受该快捷键".to_string());
            }
        }

        outcomes
    }

    fn remove_all(&self) -> Result<()> {
        self.settings.begin_operation();
        let text = self.settings.get(SCHEMA, "custom-keybindings")?;
        let paths = parse_strv(&text).map_err(anyhow::Error::msg)?;
        let remaining = without_paths(&paths, &ENTRY_PATHS);
        if remaining.len() != paths.len() {
            self.settings
                .set(SCHEMA, "custom-keybindings", &format_strv(&remaining))?;
        }
        for path in ENTRY_PATHS {
            // 条目已从列表移除，重置只是清理残留值，失败不影响热键。
            for key in ["name", "command", "binding", "enable-in-lockscreen"] {
                let _ = self.settings.reset(&entry_schema(path), key);
            }
        }
        Ok(())
    }

    fn conflict(&self, others: &[String], target: Hotkey) -> Option<String> {
        let wanted = target.gnome_accelerator();
        for path in others {
            let Ok(binding) = self.entry_binding(path) else {
                continue;
            };
            if binding.is_empty() {
                continue;
            }
            if same_accelerator(&binding, &wanted) {
                let name = self
                    .settings
                    .get(&entry_schema(path), "name")
                    .ok()
                    .map(|text| parse_gvariant_string(&text))
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| path.trim_end_matches('/').to_string());
                return Some(name);
            }
        }
        None
    }

    fn entry_binding(&self, path: &str) -> Result<String> {
        let text = self.settings.get(&entry_schema(path), "binding")?;
        Ok(parse_gvariant_string(&text))
    }

    fn set_entry(&self, path: &str, key: &str, value: &str) -> Result<()> {
        self.settings.set(&entry_schema(path), key, value)
    }

    fn command_for(&self, trigger: &str) -> String {
        format!(
            "{} trigger {}",
            shell_quote(&self.exe.to_string_lossy()),
            trigger
        )
    }
}

fn entry_schema(path: &str) -> String {
    format!("{ENTRY_SCHEMA}:{path}")
}

fn publish(config: &Config, outcomes: &[Outcome; 3]) {
    super::publish(
        Backend::GnomeCustom,
        config,
        outcomes[0].clone(),
        outcomes[1].clone(),
        outcomes[2].clone(),
    );
}

/// `target=None` 表示保持当前绑定；没有当前绑定就什么都不做。
fn target_or_current(decision: ActionDecision, current: Option<Hotkey>) -> Option<Hotkey> {
    decision.target.or(current)
}

/// 单引号包裹命令里的可执行文件路径，供 GSD 的 `g_shell_parse_argv` 解析。
/// 路径包含空格或引号时不能直接拼接。
fn shell_quote(text: &str) -> String {
    if !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
    {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// GVariant 字符串字面量（gsettings 的 value 参数）。
fn gvariant_string(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// 解析 `gsettings get` 的字符串数组：`[]`、`@as []` 或 `['a', 'b']`。
fn parse_strv(text: &str) -> Result<Vec<String>, String> {
    let text = text.trim();
    if text == "@as []" || text == "[]" {
        return Ok(Vec::new());
    }
    let mut chars = text.chars().peekable();
    if chars.next() != Some('[') {
        return Err(format!("无法解析字符串数组：{text}"));
    }
    let mut items = Vec::new();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace() || *c == ',') {
            chars.next();
        }
        match chars.peek() {
            Some(']') => {
                chars.next();
                break;
            }
            None => return Err(format!("字符串数组缺少右括号：{text}")),
            Some('\'') => {
                chars.next();
                let mut item = String::new();
                loop {
                    match chars.next() {
                        Some('\\') => match chars.next() {
                            Some(c) => item.push(c),
                            None => return Err(format!("字符串数组转义不完整：{text}")),
                        },
                        Some('\'') => break,
                        Some(c) => item.push(c),
                        None => return Err(format!("字符串数组缺少右引号：{text}")),
                    }
                }
                items.push(item);
            }
            Some(other) => return Err(format!("字符串数组里出现意外字符「{other}」：{text}")),
        }
    }
    if chars.next().is_some() {
        return Err(format!("字符串数组尾部有多余内容：{text}"));
    }
    Ok(items)
}

fn format_strv(items: &[String]) -> String {
    let inner = items
        .iter()
        .map(|item| gvariant_string(item))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

/// 去掉 `gsettings get` 返回的单引号包装。
fn parse_gvariant_string(text: &str) -> String {
    let text = text.trim();
    let Some(inner) = text.strip_prefix('\'').and_then(|t| t.strip_suffix('\'')) else {
        return text.to_string();
    };
    let mut result = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                result.push(next);
            }
        } else {
            result.push(c);
        }
    }
    result
}

fn without_paths(paths: &[String], remove: &[&str]) -> Vec<String> {
    paths
        .iter()
        .filter(|path| !remove.contains(&path.as_str()))
        .cloned()
        .collect()
}

/// 比较 GTK accelerator 时忽略修饰键顺序、大小写和空格。
///
/// GNOME 可能把用户手改的值写成 `<Shift><Control>F9`，语义与
/// `<Control><Shift>F9` 相同；直接字符串比较会误报冲突或回读失败。
fn same_accelerator(left: &str, right: &str) -> bool {
    normalize_accelerator(left) == normalize_accelerator(right)
}

fn normalize_accelerator(text: &str) -> Option<(Vec<String>, String)> {
    let mut mods = Vec::new();
    let mut rest = text.trim();
    while let Some(after) = rest.strip_prefix('<') {
        let end = after.find('>')?;
        let name = after[..end].to_ascii_lowercase();
        let canonical = match name.as_str() {
            "control" | "ctrl" | "primary" => "control",
            "alt" | "mod1" => "alt",
            "shift" => "shift",
            "super" | "logo" | "mod4" => "super",
            _ => return None,
        };
        mods.push(canonical.to_string());
        rest = &after[end + 1..];
    }
    if rest.is_empty() {
        return None;
    }
    mods.sort();
    mods.dedup();
    Some((mods, rest.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    #[derive(Default)]
    struct FakeSettings {
        values: RefCell<HashMap<String, String>>,
    }

    impl FakeSettings {
        fn key(schema: &str, key: &str) -> String {
            format!("{schema}\u{1f}{key}")
        }
    }

    impl Settings for FakeSettings {
        fn get(&self, schema: &str, key: &str) -> Result<String> {
            self.values
                .borrow()
                .get(&Self::key(schema, key))
                .cloned()
                .with_context(|| format!("missing {schema} {key}"))
        }

        fn set(&self, schema: &str, key: &str, value: &str) -> Result<()> {
            self.values
                .borrow_mut()
                .insert(Self::key(schema, key), value.to_string());
            Ok(())
        }

        fn reset(&self, schema: &str, key: &str) -> Result<()> {
            self.values.borrow_mut().remove(&Self::key(schema, key));
            Ok(())
        }
    }

    fn fake() -> FakeSettings {
        let fake = FakeSettings::default();
        fake.set(SCHEMA, "custom-keybindings", "[]").unwrap();
        fake
    }

    fn controller(fake: FakeSettings) -> GnomeCustom {
        GnomeCustom {
            settings: Box::new(fake),
            exe: PathBuf::from("/usr/bin/pin-tool"),
            current: [None, None, None],
            config: Config::default(),
        }
    }

    #[test]
    fn bounded_run_drains_stdout_and_stderr() {
        let output = run_bounded(
            "sh",
            &["-c", "printf out; printf err >&2"],
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "out");
        assert_eq!(String::from_utf8_lossy(&output.stderr), "err");
    }

    #[test]
    fn bounded_run_kills_a_hung_child() {
        let started = Instant::now();
        // 不依赖真实 gsettings：用 sleep 模拟会话总线/dconf 挂起。
        let err = run_bounded("sleep", &["30"], Duration::from_millis(100)).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("超过"), "{text}");
        assert!(text.contains("sleep"), "{text}");
        assert!(
            err.downcast_ref::<GsettingsTimedOut>().is_some(),
            "超时必须带类型标记，才能触发后续冷却"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "超时后必须及时返回，实际耗时 {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn parses_gsettings_string_arrays() {
        assert_eq!(parse_strv("[]").unwrap(), Vec::<String>::new());
        assert_eq!(parse_strv("@as []").unwrap(), Vec::<String>::new());
        assert_eq!(
            parse_strv("['/a/', '/b/']").unwrap(),
            vec!["/a/".to_string(), "/b/".to_string()]
        );
        assert_eq!(
            parse_strv("['it\\'s/', '/b/']").unwrap(),
            vec!["it's/".to_string(), "/b/".to_string()]
        );
        assert!(parse_strv("['/a/'").is_err());
        assert!(parse_strv("'/a/'").is_err());
    }

    #[test]
    fn formats_string_arrays_for_gsettings() {
        assert_eq!(format_strv(&[]), "[]");
        assert_eq!(
            format_strv(&["/a/".to_string(), "it's/".to_string()]),
            "['/a/', 'it\\'s/']"
        );
    }

    #[test]
    fn preserves_unrelated_shortcuts_when_adding_ours() {
        let existing = vec![
            "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/cliphist-picker/"
                .to_string(),
        ];
        let mut paths = existing.clone();
        paths.push(ENTRY_PATHS[0].to_string());
        assert_eq!(without_paths(&paths, &ENTRY_PATHS), existing);
    }

    #[test]
    fn accelerator_comparison_ignores_modifier_order_and_case() {
        assert!(same_accelerator("<Control><Shift>F9", "<Shift><Control>f9"));
        assert!(same_accelerator("<Super>space", "<Super>Space"));
        assert!(!same_accelerator("F1", "F3"));
    }

    #[test]
    fn shell_quotes_paths_with_spaces() {
        assert_eq!(shell_quote("/usr/bin/pin-tool"), "/usr/bin/pin-tool");
        assert_eq!(
            shell_quote("/home/a b/pin'tool"),
            "'/home/a b/pin'\\''tool'"
        );
    }

    #[test]
    fn installs_two_entries_and_removes_them_on_shutdown() {
        let fake = fake();
        let mut controller = controller(fake);

        let outcomes = controller.install([
            Some(Hotkey::parse("F1").unwrap()),
            Some(Hotkey::parse("F3").unwrap()),
            Some(Hotkey::parse("Alt+V").unwrap()),
        ]);
        assert_eq!(outcomes[0].actual.as_deref(), Some("F1"));
        assert_eq!(outcomes[1].actual.as_deref(), Some("F3"));
        assert_eq!(outcomes[2].actual.as_deref(), Some("Alt+V"));

        let stored = controller
            .settings
            .get(SCHEMA, "custom-keybindings")
            .unwrap();
        let paths = parse_strv(&stored).unwrap();
        assert_eq!(paths, ENTRY_PATHS.map(str::to_string).to_vec());
        assert_eq!(
            controller
                .settings
                .get(&entry_schema(ENTRY_PATHS[0]), "binding")
                .unwrap(),
            "'F1'"
        );
        assert!(controller
            .settings
            .get(&entry_schema(ENTRY_PATHS[0]), "command")
            .unwrap()
            .contains("trigger snip"));

        controller.remove_all().unwrap();
        let stored = controller
            .settings
            .get(SCHEMA, "custom-keybindings")
            .unwrap();
        assert_eq!(parse_strv(&stored).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn disabling_clipboard_removes_only_the_third_entry() {
        let fake = fake();
        let mut controller = controller(fake);
        let all = [
            Some(Hotkey::parse("F1").unwrap()),
            Some(Hotkey::parse("F3").unwrap()),
            Some(Hotkey::parse("Alt+V").unwrap()),
        ];
        controller.install(all);
        assert_eq!(
            parse_strv(&controller.settings.get(SCHEMA, "custom-keybindings").unwrap()).unwrap(),
            ENTRY_PATHS.map(str::to_string).to_vec()
        );

        let outcomes = controller.install_with_clipboard(
            [
                Some(Hotkey::parse("F1").unwrap()),
                Some(Hotkey::parse("F3").unwrap()),
                None,
            ],
            false,
        );
        assert_eq!(outcomes[0].actual.as_deref(), Some("F1"));
        assert_eq!(outcomes[1].actual.as_deref(), Some("F3"));
        assert_eq!(outcomes[2].actual, None);
        assert_eq!(outcomes[2].error, None);
        assert!(controller.current[2].is_none());
        let paths = parse_strv(
            &controller
                .settings
                .get(SCHEMA, "custom-keybindings")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            paths,
            vec![ENTRY_PATHS[0].to_string(), ENTRY_PATHS[1].to_string()]
        );
        assert!(controller
            .settings
            .get(&entry_schema(ENTRY_PATHS[2]), "binding")
            .is_err());
    }

    #[test]
    fn reload_merges_invalid_config_error_into_outcomes() {
        let mut controller = controller(fake());
        // 先建立一组可用绑定，模拟运行中已有热键（current 非空）。
        controller.install([
            Some(Hotkey::parse("F1").unwrap()),
            Some(Hotkey::parse("F3").unwrap()),
            Some(Hotkey::parse("Alt+V").unwrap()),
        ]);

        let next = Config {
            snip_hotkey: "Ctrl+无效键".into(),
            ..Config::default()
        };
        let outcomes = controller
            .reload_outcomes(&next)
            .expect("热键字段变了就应该重绑");

        // 非法值不会改变目标绑定，但错误必须出现在发布结果里；
        // 否则状态文件会写 error: null，首选项看不到配置问题。
        let error = outcomes[0].error.as_deref().unwrap_or_default();
        // 实际文案由 hotkey_runtime::action_decision 生成：
        // 「配置的截图热键「…」非法：…；保留原绑定 F1」。这里只断言关键词，
        // 避免把整句文案写死——文案属于用户提示，不是协议。
        assert!(error.contains("非法"), "{error}");
        assert!(error.contains("保留原绑定 F1"), "{error}");
        assert!(error.contains("无效键"), "{error}");
        assert_eq!(outcomes[0].actual.as_deref(), Some("F1"));
        assert_eq!(outcomes[1].error, None);
    }

    #[test]
    fn reload_ignores_changes_that_do_not_touch_hotkeys() {
        let mut controller = controller(fake());
        controller.install([
            Some(Hotkey::parse("F1").unwrap()),
            Some(Hotkey::parse("F3").unwrap()),
            Some(Hotkey::parse("Alt+V").unwrap()),
        ]);

        let next = Config {
            quick_save_dir: PathBuf::from("/tmp/elsewhere"),
            ..Config::default()
        };
        // 非热键字段变化不重绑，也不改写状态文件。
        assert!(controller.reload_outcomes(&next).is_none());
    }

    #[test]
    fn conflicting_user_shortcut_is_not_overwritten() {
        let fake = fake();
        let user_path = format!("{PATH_PREFIX}user-f1/");
        fake.set(
            SCHEMA,
            "custom-keybindings",
            &format_strv(std::slice::from_ref(&user_path)),
        )
        .unwrap();
        fake.set(&entry_schema(&user_path), "name", "'我的终端'")
            .unwrap();
        fake.set(&entry_schema(&user_path), "binding", "'F1'")
            .unwrap();

        let mut controller = controller(fake);
        let outcomes = controller.install([
            Some(Hotkey::parse("F1").unwrap()),
            Some(Hotkey::parse("F3").unwrap()),
            Some(Hotkey::parse("Alt+V").unwrap()),
        ]);

        assert_eq!(outcomes[0].actual, None);
        let error = outcomes[0].error.as_deref().unwrap_or_default();
        assert!(error.contains("我的终端"), "{error}");

        let stored = controller
            .settings
            .get(SCHEMA, "custom-keybindings")
            .unwrap();
        let paths = parse_strv(&stored).unwrap();
        assert_eq!(
            paths,
            vec![
                user_path,
                ENTRY_PATHS[1].to_string(),
                ENTRY_PATHS[2].to_string()
            ]
        );
    }
}
