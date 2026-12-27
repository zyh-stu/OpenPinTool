//! 全局热键控制器：按配置注册、运行期可重绑，并把结果写进运行时状态文件。
//!
//! 与旧实现的区别：这里持有 `GlobalHotKeyManager` / portal 会话而不是
//! `mem::forget` 掉，因此配置里的热键变了可以真正解绑旧键、绑定新键；
//! 同时把「配置值 / 实际生效值 / 错误」写进 `$XDG_RUNTIME_DIR/pin-tool/hotkeys.json`，
//! 让首选项窗口能看到 Wayland 下 portal 最终采用的键位。
//!
//! 子模块：
//! - `x11`：XGrabKey，同步注册
//! - `wayland`：GlobalShortcuts portal，独立线程里跑 tokio 运行时
//!
//! 纯逻辑（重绑决策、配置轮询、状态格式）在 `crate::hotkey_runtime`，
//! 这样测试不需要 X server 或 portal。

mod gnome;
mod wayland;
mod x11;

use std::sync::mpsc::Sender;
use std::time::Duration;

use crate::config::Config;
use crate::daemon::Command;
use crate::hotkey_runtime::{resolve, save, ActionStatus, Backend, HotkeyStatus, WatchState};

/// 配置轮询周期。规格要求「约 1 秒内自动重绑」，同时不能读得太频繁。
const CONFIG_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// 实际选择的热键后端。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    X11,
    Portal,
    GnomeCustom,
}

/// 根据配置和桌面环境选择后端。
///
/// `auto` 在 GNOME 上用自定义快捷键：GNOME 50 的 portal 只按 NORMAL 动作模式
/// 注册，应用网格（OVERVIEW）里不会投递；GSD 的自定义快捷键同时覆盖两种模式。
fn select_kind(config: &Config, is_gnome: bool, is_wayland: bool) -> Kind {
    match config.hotkey_backend.trim() {
        "" | "auto" => auto_kind(is_gnome, is_wayland),
        "portal" => {
            if is_wayland {
                Kind::Portal
            } else {
                Kind::X11
            }
        }
        "gnome-custom" => Kind::GnomeCustom,
        other => {
            eprintln!(
                "pin-tool: 未知的 hotkey_backend {other:?}，按 auto 处理（可选 auto / portal / gnome-custom）"
            );
            auto_kind(is_gnome, is_wayland)
        }
    }
}

fn auto_kind(is_gnome: bool, is_wayland: bool) -> Kind {
    if is_gnome {
        Kind::GnomeCustom
    } else if is_wayland {
        Kind::Portal
    } else {
        Kind::X11
    }
}

/// 单个动作的一次绑定结果（写状态文件前还要补上配置原文）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Outcome {
    pub actual: Option<String>,
    pub error: Option<String>,
}

impl Outcome {
    /// 该动作完全没有绑定成功时的结果。Wayland 的“会话建立失败”和
    /// “后端不可用”都走这里，避免四处重复写 `actual: None` 的构造。
    pub(super) fn failed(error: impl Into<String>) -> Self {
        Self {
            actual: None,
            error: Some(error.into()),
        }
    }
}

/// 热键不可用时的统一退路提示。
///
/// X11 启动失败、Wayland 线程/循环失败、后端不可用四处都需要同一句话；
/// 抽成 helper 避免文案漂移，也省得每处复制一遍。
pub(super) fn suggest_manual_binding() {
    eprintln!("提示：托盘仍可使用；也可在系统设置的快捷键里直接绑定 `pin-tool snip`");
}

/// 合并「配置非法」与「注册失败」两类错误，配置问题排在前面：
/// 用户先要知道是配置写错了，再知道系统层面为什么没绑上。
pub(super) fn merge_outcome(mut outcome: Outcome, config_error: Option<String>) -> Outcome {
    outcome.error = match (outcome.error.take(), config_error) {
        (Some(bind), Some(config)) => Some(format!("{config}；{bind}")),
        (bind, config) => bind.or(config),
    };
    outcome
}

/// 原子写状态文件；失败只记日志。
///
/// 状态文件是给首选项展示用的辅助信息，写不进去也必须让热键/托盘继续工作。
pub(super) fn publish(
    backend: Backend,
    config: &Config,
    snip: Outcome,
    paste: Outcome,
    clipboard: Outcome,
) {
    let mut status = HotkeyStatus::new(backend);
    status.snip = ActionStatus {
        configured: Some(config.snip_hotkey.clone()),
        actual: snip.actual,
        error: snip.error,
    };
    status.paste = ActionStatus {
        configured: Some(config.paste_hotkey.clone()),
        actual: paste.actual,
        error: paste.error,
    };
    // 剪贴板历史关闭时第三个全局动作不注册：状态里 configured 保留配置原文，
    // 但 actual/error 必须为 null，不能把旧绑定或解析错误继续展示成「生效」。
    status.clipboard = ActionStatus {
        configured: Some(config.clipboard_hotkey.clone()),
        actual: config.clipboard_history_enabled.then_some(clipboard.actual).flatten(),
        error: config.clipboard_history_enabled.then_some(clipboard.error).flatten(),
    };
    if let Err(err) = save(&status) {
        eprintln!("pin-tool: 无法写入热键状态文件: {err:#}");
    }
}

/// 实际运行的热键后端实例。
///
/// 与 `Controller` 分开是因为「配置期望的后端」和「真正跑起来的后端」可能不同：
/// GNOME 自定义快捷键启动失败会回退到 portal / X11。
enum BackendController {
    X11(x11::X11),
    Wayland(wayland::Wayland),
    GnomeCustom(gnome::GnomeCustom),
    /// 后端初始化失败（没有 X server、线程起不来等）。
    ///
    /// 保留这种状态而不是让守护进程启动失败：托盘、退出、子进程管理都还能用，
    /// 首选项也能从状态文件里读到「全局热键不可用」的原因。
    Unavailable {
        backend: Backend,
        error: String,
    },
}

/// 热键控制器：实际后端 + 重建判定状态。
pub(super) struct Controller {
    backend: BackendController,
    policy: RestartPolicy,
}

/// 记录配置**期望**的后端，避免把回退后的实际后端当成配置期望。
///
/// 为什么不直接用实际后端判断重启：GNOME 自定义快捷键失败会回退到
/// portal / X11；拿实际值和期望值比较，`needs_restart` 每次都会判定不一致。
/// 后果是任何热键改动都先关掉正常工作的回退后端，再重启一个注定失败的
/// GnomeCustom、再次回退，还可能重复弹 portal 授权框。
#[derive(Debug)]
struct RestartPolicy {
    requested: Kind,
}

impl RestartPolicy {
    fn new(requested: Kind) -> Self {
        Self { requested }
    }

    /// 计算是否需要重建；无需重建时把期望值同步为本次配置的值。
    ///
    /// 同步是必要的：从回退的 portal 显式切到 portal 时不会重建，若期望值
    /// 还停在 GnomeCustom，之后切回 gnome-custom 会被误判成「期望没变」而
    /// 放弃重新尝试自定义快捷键。
    fn needs_restart(&mut self, actual: Option<Kind>, wanted: Kind) -> bool {
        let restart = restart_needed(self.requested, actual, wanted);
        if !restart {
            self.requested = wanted;
        }
        restart
    }
}

impl Controller {
    pub(super) fn start(tx: Sender<Command>, config: &Config) -> Self {
        // 配置里的热键非法时后端会按动作退回 F1/F3，但终端用户看不到状态文件；
        // 启动时把原因打一行到 stderr，避免“改了配置却没生效”毫无提示。
        let resolved = resolve(config);
        for error in [&resolved.snip_error, &resolved.paste_error, &resolved.clipboard_error]
            .into_iter()
            .flatten()
        {
            eprintln!("pin-tool: {error}");
        }

        let is_wayland = crate::platform::is_wayland();
        let is_gnome = crate::platform::is_gnome();
        let requested = select_kind(config, is_gnome, is_wayland);
        if crate::config::debug_enabled() {
            eprintln!("hotkey: backend={requested:?}");
        }

        let backend = match requested {
            Kind::GnomeCustom => match gnome::GnomeCustom::start(config) {
                Ok(controller) => BackendController::GnomeCustom(controller),
                Err(err) => {
                    // 自定义快捷键不可用时不能让热键整体消失：回退到原来的
                    // portal / X11 后端，应用网格里的限制仍然存在，但日常桌面可用。
                    // `requested` 仍记录 GnomeCustom：回退状态由它表达，同一配置
                    // 不再触发重建（见 `restart_needed`）。
                    eprintln!("pin-tool: GNOME 自定义快捷键不可用: {err:#}");
                    let fallback = if is_wayland { Kind::Portal } else { Kind::X11 };
                    start_fallback(tx, config, fallback)
                }
            },
            Kind::Portal => start_portal_or_unavailable(tx, config),
            Kind::X11 => match x11::X11::start(tx, config) {
                Ok(controller) => BackendController::X11(controller),
                Err(err) => unavailable(Backend::X11, config, format!("{err:#}")),
            },
        };

        Self {
            backend,
            policy: RestartPolicy::new(requested),
        }
    }

    /// 后端线程是否还活着；Wayland 线程在会话总线不可用时会在一次 Reload 后退出。
    pub(super) fn is_alive(&self) -> bool {
        match &self.backend {
            BackendController::Wayland(controller) => !controller.is_finished(),
            BackendController::X11(controller) => controller.is_alive(),
            _ => true,
        }
    }

    /// 当前实际使用的后端种类；回退后返回回退到的后端（`Unavailable` 为 `None`）。
    fn actual_kind(&self) -> Option<Kind> {
        match &self.backend {
            BackendController::X11(_) => Some(Kind::X11),
            BackendController::Wayland(_) => Some(Kind::Portal),
            BackendController::GnomeCustom(_) => Some(Kind::GnomeCustom),
            BackendController::Unavailable { .. } => None,
        }
    }

    /// 配置文件里的后端字段是否要求重建控制器（而不是原地重绑）。
    pub(super) fn needs_restart(&mut self, config: &Config) -> bool {
        let wanted = select_kind(
            config,
            crate::platform::is_gnome(),
            crate::platform::is_wayland(),
        );
        self.policy.needs_restart(self.actual_kind(), wanted)
    }

    /// 配置里的热键变了：交给后端解绑旧键、绑定新键。
    ///
    /// 是否真的需要动注册器由 `hotkey_runtime::decide` 决定；这里的 `new`
    /// 只会在配置文件真的被改过之后传进来。
    pub(super) fn reload(&mut self, new: &Config) {
        match &mut self.backend {
            BackendController::X11(controller) => controller.reload(new),
            BackendController::Wayland(controller) => controller.reload(new),
            BackendController::GnomeCustom(controller) => controller.reload(new),
            BackendController::Unavailable { backend, error } => {
                // 后端仍不可用：只刷新状态文件的 configured 与原因，等配置
                // 变化触发 `needs_restart` 重建。
                let outcome = Outcome::failed(error.clone());
                publish(*backend, new, outcome.clone(), outcome.clone(), outcome);
            }
        }
    }

    /// 干净退出：结束会话并删除状态文件。
    ///
    /// 不删就会留下「上次守护进程报的键位」，首选项会把过时状态当成当前实际值。
    pub(super) fn shutdown(&mut self) {
        match &mut self.backend {
            BackendController::X11(controller) => controller.shutdown(),
            BackendController::Wayland(controller) => controller.shutdown(),
            BackendController::GnomeCustom(controller) => controller.shutdown(),
            BackendController::Unavailable { .. } => {}
        }
        crate::hotkey_runtime::remove();
    }
}

/// 期望后端与实际后端是否要求重建控制器。
///
/// 纯函数：`requested` 是启动时配置期望的后端，`actual` 是当前真实运行的后端
/// （`Unavailable` 为 `None`），`wanted` 是**新配置**期望的后端。
fn restart_needed(requested: Kind, actual: Option<Kind>, wanted: Kind) -> bool {
    // 没有任何可用绑定：配置一变就值得重试启动。
    if actual.is_none() {
        return true;
    }
    // 配置期望的后端没变：即使当前是回退状态也继续沿用。
    // 这是「GNOME 自定义快捷键回退后，每次保存都重建 portal 会话」的修复点。
    if wanted == requested {
        return false;
    }
    // 期望变了：实际后端恰好就是新期望时只需 reload，否则重建。
    actual != Some(wanted)
}

fn start_fallback(tx: Sender<Command>, config: &Config, kind: Kind) -> BackendController {
    match kind {
        Kind::Portal => start_portal_or_unavailable(tx, config),
        _ => match x11::X11::start(tx, config) {
            Ok(controller) => BackendController::X11(controller),
            Err(err) => unavailable(Backend::X11, config, format!("{err:#}")),
        },
    }
}

fn start_portal_or_unavailable(tx: Sender<Command>, config: &Config) -> BackendController {
    match wayland::Wayland::start(tx, config.clone()) {
        Ok(controller) => BackendController::Wayland(controller),
        Err(err) => unavailable(Backend::Wayland, config, format!("{err:#}")),
    }
}

fn unavailable(backend: Backend, config: &Config, error: String) -> BackendController {
    // 沿用原有提示：热键失败不等于守护进程不可用。
    eprintln!("pin-tool: 全局热键不可用: {error}");
    suggest_manual_binding();
    let outcome = Outcome::failed(error.clone());
    publish(backend, config, outcome.clone(), outcome.clone(), outcome);
    BackendController::Unavailable { backend, error }
}

/// 后台轮询配置元数据，只有热键字段变化时才通知主循环重绑。
///
/// 放在独立线程：热键注册（尤其 Wayland 的 portal 会话）可能阻塞数秒，
/// 不能让它拖住托盘事件与命令分发。通过既有命令通道通知主循环，避免
/// 从热键线程反向持有控制器。
pub(super) fn spawn_config_watcher(tx: Sender<Command>, config: &Config) {
    let mut watch = WatchState::new(config, crate::config::config_path());
    std::thread::Builder::new()
        .name("pin-tool-config-watch".into())
        .spawn(move || loop {
            std::thread::sleep(CONFIG_POLL_INTERVAL);
            let changed = watch.poll();
            if changed && crate::config::debug_enabled() {
                eprintln!("hotkey: 配置文件里的热键/后端/剪贴板开关发生变化，通知主循环应用");
            }
            if changed && tx.send(Command::ReloadConfig).is_err() {
                // 通道断开说明守护进程正在退出，轮询线程没有继续存在的理由。
                break;
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_backend(backend: &str) -> Config {
        Config {
            hotkey_backend: backend.into(),
            ..Default::default()
        }
    }

    #[test]
    fn auto_uses_gnome_custom_only_on_gnome() {
        assert_eq!(
            select_kind(&with_backend("auto"), true, true),
            Kind::GnomeCustom
        );
        assert_eq!(
            select_kind(&with_backend("auto"), false, true),
            Kind::Portal
        );
        assert_eq!(select_kind(&with_backend("auto"), false, false), Kind::X11);
        // GNOME X11 也用自定义快捷键：应用网格/概览的键位投递规则与 Wayland 相同。
        assert_eq!(
            select_kind(&with_backend("auto"), true, false),
            Kind::GnomeCustom
        );
    }

    #[test]
    fn explicit_portal_keeps_the_old_backend() {
        assert_eq!(
            select_kind(&with_backend("portal"), true, true),
            Kind::Portal
        );
        assert_eq!(
            select_kind(&with_backend("portal"), false, false),
            Kind::X11
        );
    }

    #[test]
    fn explicit_gnome_custom_is_honoured_and_unknown_values_fall_back_to_auto() {
        assert_eq!(
            select_kind(&with_backend("gnome-custom"), false, true),
            Kind::GnomeCustom
        );
        assert_eq!(
            select_kind(&with_backend("bogus"), false, true),
            Kind::Portal
        );
        assert_eq!(select_kind(&with_backend(""), false, false), Kind::X11);
    }

    #[test]
    fn same_config_never_restarts_a_fallen_back_controller() {
        // GNOME 自定义快捷键启动失败 → 实际用 portal，但配置仍期望 gnome-custom。
        // 同一配置（只改热键）再次保存时必须沿用回退后端，不能重建。
        assert!(!restart_needed(
            Kind::GnomeCustom,
            Some(Kind::Portal),
            Kind::GnomeCustom
        ));
        // 回退到 X11 同理（GNOME on X11）。
        assert!(!restart_needed(
            Kind::GnomeCustom,
            Some(Kind::X11),
            Kind::GnomeCustom
        ));
    }

    #[test]
    fn switching_the_backend_away_from_a_fallback_reloads_without_restart() {
        // 回退到 portal 后显式把 hotkey_backend 改成 portal：实际后端已经是它，
        // 原地 reload 即可，不必关掉会话重建（也避免再弹授权框）。
        assert!(!restart_needed(
            Kind::GnomeCustom,
            Some(Kind::Portal),
            Kind::Portal
        ));
        // 反过来：显式切回 gnome-custom 时必须重建，给自定义快捷键一次机会。
        assert!(restart_needed(
            Kind::Portal,
            Some(Kind::Portal),
            Kind::GnomeCustom
        ));
    }

    #[test]
    fn unavailable_backend_is_retried_when_the_config_changes() {
        // 启动失败没有绑定：配置变化时继续重试，而不是一直维持不可用状态。
        assert!(restart_needed(Kind::Portal, None, Kind::Portal));
        assert!(restart_needed(Kind::GnomeCustom, None, Kind::GnomeCustom));
    }

    #[test]
    fn switching_back_to_gnome_custom_after_a_reload_still_restarts() {
        let mut policy = RestartPolicy::new(Kind::GnomeCustom);

        // 回退到 portal 后显式把后端改成 portal：原地 reload，不重建；
        // 期望值必须同步成 portal，否则下一步会误判「期望没变」。
        assert!(!policy.needs_restart(Some(Kind::Portal), Kind::Portal));
        // 再切回 gnome-custom：重新尝试启动自定义快捷键。
        assert!(policy.needs_restart(Some(Kind::Portal), Kind::GnomeCustom));

        // 重建失败后新控制器仍以 gnome-custom 为期望：同一配置不再反复重启。
        let mut policy = RestartPolicy::new(Kind::GnomeCustom);
        assert!(!policy.needs_restart(Some(Kind::Portal), Kind::GnomeCustom));
    }

    #[test]
    fn normal_backend_only_restarts_when_the_expectation_changes() {
        assert!(!restart_needed(
            Kind::Portal,
            Some(Kind::Portal),
            Kind::Portal
        ));
        assert!(!restart_needed(Kind::X11, Some(Kind::X11), Kind::X11));
        assert!(restart_needed(Kind::Portal, Some(Kind::Portal), Kind::X11));
    }
}
