//! F1 唤回失败后的重开状态机。
//!
//! 放在独立模块是为了让「宽限期内等焦点、超时请 daemon 重新抓图」的逻辑可以
//! 脱离窗口单测；覆盖层主流程只负责在收到 raise 与每帧调用它。

/// F1 唤起失败后的宽限时间。
///
/// Wayland 下 `focus_window()` 是空实现，覆盖层只有在已经被合成器聚焦时才能
/// “被唤回”；被切到别的工作区后按 F1 根本不会有可见效果。给它 600ms 等焦点
/// 回来（X11/Windows 通常一两帧就完成），仍失败就放弃旧会话，让 daemon 重新抓图。
const RAISE_FOCUS_GRACE: std::time::Duration = std::time::Duration::from_millis(600);

/// 一次 F1 唤起的焦点恢复状态机（纯逻辑，单测不需要窗口）。
#[derive(Default)]
pub(super) struct RaiseRecovery {
    deadline: Option<std::time::Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum RaiseRecoveryAction {
    /// 没有待处理的唤起请求，或焦点已经恢复。
    None,
    /// 宽限期还没到，调用方应在该时长后重绘以继续检查。
    Wait(std::time::Duration),
    /// 宽限期已过且仍无焦点：退出当前覆盖层并请 daemon 重新截图。
    Restart,
}

impl RaiseRecovery {
    /// 收到 F1（SIGUSR1 / 控制事件 raise）：重新开始计算宽限期。
    pub(super) fn note_raise(&mut self, now: std::time::Instant) {
        self.deadline = Some(now + RAISE_FOCUS_GRACE);
    }

    /// 每帧调用：焦点恢复就清掉状态；超时且允许重来则返回 [`Restart`]。
    ///
    /// [`Restart`]: RaiseRecoveryAction::Restart
    pub(super) fn poll(
        &mut self,
        now: std::time::Instant,
        focused: bool,
        restart_enabled: bool,
    ) -> RaiseRecoveryAction {
        let Some(deadline) = self.deadline else {
            return RaiseRecoveryAction::None;
        };
        if focused {
            self.deadline = None;
            return RaiseRecoveryAction::None;
        }
        if now >= deadline {
            self.deadline = None;
            return if restart_enabled {
                RaiseRecoveryAction::Restart
            } else {
                RaiseRecoveryAction::None
            };
        }
        RaiseRecoveryAction::Wait(deadline - now)
    }
}

#[cfg(test)]
mod raise_recovery_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn focus_returning_within_grace_keeps_the_session() {
        let t0 = Instant::now();
        let mut state = RaiseRecovery::default();
        state.note_raise(t0);
        assert_eq!(
            state.poll(t0 + Duration::from_millis(100), true, true),
            RaiseRecoveryAction::None
        );
        // 已经恢复焦点：宽限期被清掉，之后即使失焦也不再触发重来。
        assert!(state.deadline.is_none());
        assert_eq!(
            state.poll(t0 + Duration::from_secs(5), false, true),
            RaiseRecoveryAction::None
        );
    }

    #[test]
    fn still_unfocused_after_grace_requests_a_restart() {
        let t0 = Instant::now();
        let mut state = RaiseRecovery::default();
        state.note_raise(t0);
        assert_eq!(
            state.poll(t0 + Duration::from_millis(100), false, true),
            RaiseRecoveryAction::Wait(RAISE_FOCUS_GRACE - Duration::from_millis(100))
        );
        assert_eq!(
            state.poll(t0 + RAISE_FOCUS_GRACE, false, true),
            RaiseRecoveryAction::Restart
        );
        // 只请求一次；下一步必须回到空闲，避免循环退出。
        assert_eq!(
            state.poll(t0 + RAISE_FOCUS_GRACE, false, true),
            RaiseRecoveryAction::None
        );
    }

    #[test]
    fn restart_is_disabled_outside_daemon_managed_wayland() {
        let t0 = Instant::now();
        let mut state = RaiseRecovery::default();
        state.note_raise(t0);
        assert_eq!(
            state.poll(t0 + RAISE_FOCUS_GRACE, false, false),
            RaiseRecoveryAction::None
        );
    }

    #[test]
    fn a_new_raise_extends_the_deadline() {
        let t0 = Instant::now();
        let mut state = RaiseRecovery::default();
        state.note_raise(t0);
        state.note_raise(t0 + Duration::from_millis(400));
        assert_eq!(
            state.poll(
                t0 + RAISE_FOCUS_GRACE + Duration::from_millis(100),
                false,
                true
            ),
            RaiseRecoveryAction::Wait(Duration::from_millis(300))
        );
    }
}
