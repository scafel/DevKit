//! 服务状态机：约束服务观测态之间的合法迁移。
//!
//! 所属层：dev-kit-agent 的领域逻辑层，供运行时与恢复流程校验状态变化。
//!
//! 关键约束：恢复时逐条核验 PID、创建时间、可执行文件路径与启动标识；无法确认则置
//! Unknown 且不发信号；非法迁移必须被调用方拒绝，不得在此隐式纠正。

use dev_kit_core::domain::ServiceStatus;

/// 判断一次观测态迁移是否合法。
///
/// 迁移表以契约 §6 为基线，并按 B7 宽松启动（§3.10）与停止语义（§3.11）
/// 补齐操作性边：Stopping/Reloading → Starting（启动尝试）、Starting/Reloading
/// → Stopping/Stopped（启动/重载期间停止）、Failed → Stopping（残留进程停止）。
/// **Stopping → Running 始终非法**：停止流程不得直接跳回运行。
pub fn can_transition(from: ServiceStatus, to: ServiceStatus) -> bool {
    // 引入全部状态枚举分支，便于下方 match 简洁书写。
    use ServiceStatus::{Failed, Reloading, Running, Starting, Stopped, Stopping, Unknown};

    // 状态未变化视为合法迁移（幂等观测）。
    if from == to {
        return true;
    }
    // 按源状态枚举允许到达的目标状态集合。
    match from {
        // 已停止只允许进入启动中。
        Stopped => matches!(to, Starting),
        // 启动中可转为运行、失败或状态未知；期间允许停止（§3.11）。
        Starting => matches!(to, Running | Failed | Unknown | Stopping | Stopped),
        // 运行中可进入重载、停止流程，或异常降级为失败/未知。
        Running => matches!(to, Reloading | Stopping | Failed | Unknown),
        // 重载结束回到运行/失败/未知；期间允许停止或重新尝试启动（B7）。
        Reloading => matches!(
            to,
            Running | Failed | Unknown | Starting | Stopping | Stopped
        ),
        // 停止流程只能落到已停止、失败或未知；卡在停止态时允许重新尝试启动（B7）。
        Stopping => matches!(to, Stopped | Failed | Unknown | Starting),
        // 失败后允许重试启动、收敛为已停止，或停止残留进程（§3.11）。
        Failed => matches!(to, Starting | Stopped | Stopping),
        // 未知态允许任一方向的重新确认。
        Unknown => matches!(to, Starting | Reloading | Stopping | Stopped),
    }
}

#[cfg(test)]
mod tests {
    // 复用被测函数与状态枚举。
    use super::*;

    #[test]
    fn started_process_moves_from_stopped_to_running() {
        // 停止 → 启动中应被允许。
        assert!(can_transition(
            ServiceStatus::Stopped,
            ServiceStatus::Starting
        ));
        // 启动中 → 运行应被允许。
        assert!(can_transition(
            ServiceStatus::Starting,
            ServiceStatus::Running
        ));
    }

    #[test]
    fn stopping_cannot_jump_back_to_running_directly() {
        // 停止流程中不得直接回到运行态。
        assert!(!can_transition(
            ServiceStatus::Stopping,
            ServiceStatus::Running
        ));
        // 停止流程收敛到已停止是合法的。
        assert!(can_transition(
            ServiceStatus::Stopping,
            ServiceStatus::Stopped
        ));
    }

    #[test]
    fn unknown_allows_stop_and_reload() {
        // 未知态可进入停止流程。
        assert!(can_transition(
            ServiceStatus::Unknown,
            ServiceStatus::Stopping
        ));
        // 未知态也可进入重载流程。
        assert!(can_transition(
            ServiceStatus::Unknown,
            ServiceStatus::Reloading
        ));
    }

    #[test]
    fn failed_can_restart() {
        // 失败状态允许重新启动。
        assert!(can_transition(
            ServiceStatus::Failed,
            ServiceStatus::Starting
        ));
    }

    #[test]
    fn b7_lenient_start_allows_start_from_stopping_and_reloading() {
        // B7 宽松启动：卡在停止态时允许重新尝试启动。
        assert!(can_transition(
            ServiceStatus::Stopping,
            ServiceStatus::Starting
        ));
        // B7 宽松启动：重载态也允许尝试启动。
        assert!(can_transition(
            ServiceStatus::Reloading,
            ServiceStatus::Starting
        ));
        // 但停止流程仍不得直接跳回运行（P1-2 验收）。
        assert!(!can_transition(
            ServiceStatus::Stopping,
            ServiceStatus::Running
        ));
    }

    #[test]
    fn stop_semantics_allow_stopping_from_starting_and_failed() {
        // 启动期间可转入停止流程（§3.11）。
        assert!(can_transition(
            ServiceStatus::Starting,
            ServiceStatus::Stopping
        ));
        // 启动期间无 pid 可同步置已停止（§3.11）。
        assert!(can_transition(
            ServiceStatus::Starting,
            ServiceStatus::Stopped
        ));
        // 失败态可停止残留进程（§3.11）。
        assert!(can_transition(
            ServiceStatus::Failed,
            ServiceStatus::Stopping
        ));
    }
}
