//! 服务监督：启动、优雅停止（30 秒）、进程核验与健康检查编排。
//!
//! 所属层：dev-kit-agent 的服务生命周期层，向上被 router/runtime 调用。
//!
//! 不做自动强杀；停止宽限 30 秒超时后保持 Stopping，
//! 强制退出须用户显式调用 `service.force_exit`（I-01）。
//! 服务命令来源：Manifest 的 `versions.service` 与 `commands`，不设独立配置文件。
//!
//! B15 语义：已在 Running 的服务再次 start 直接返回 accepted 且不做动作；
//! 同一服务上并发的 start/stop/restart 只放行一个，其余返回冲突；
//! `service.start_all` 返回 started/failed/skipped 三组，部分成功视为调用成功。

use std::collections::HashSet;
use std::sync::Mutex;

use dev_kit_core::domain::Uuid;

// 健康检查探测与降级计数。
pub mod health;
// 受管进程的启动、停止与强制退出。
pub mod process;

/// 按服务串行化生命周期操作，实现 B15 的并发冲突语义。
#[derive(Default)]
pub struct ServiceOperationLocks {
    // 当前正在执行生命周期操作的服务集合。
    in_flight: Mutex<HashSet<Uuid>>,
}

/// 生命周期操作占用凭证；释放时自动解除。
pub struct ServiceOperationGuard<'a> {
    // 所属的锁表，用于在释放时回写。
    locks: &'a ServiceOperationLocks,
    // 本次占用对应的服务标识。
    service_id: Uuid,
}

impl Drop for ServiceOperationGuard<'_> {
    fn drop(&mut self) {
        // 加锁访问进行中集合，互斥体中毒时取回内部数据。
        let mut in_flight = self
            .locks
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 移除本服务的占用标记，允许后续操作进入。
        in_flight.remove(&self.service_id);
    }
}

impl ServiceOperationLocks {
    /// 创建空的锁表。
    pub fn new() -> Self {
        Self::default()
    }

    /// 尝试占用某个服务的生命周期操作；已被占用时返回 `None`（对应 conflict）。
    pub fn try_acquire(&self, service_id: Uuid) -> Option<ServiceOperationGuard<'_>> {
        // 加锁访问进行中集合，互斥体中毒时取回内部数据。
        let mut in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 插入失败说明该服务已有操作在跑，直接判定冲突。
        if !in_flight.insert(service_id) {
            return None;
        }
        // 返回守卫，守卫析构时自动释放占用。
        Some(ServiceOperationGuard {
            locks: self,
            service_id,
        })
    }

    /// 查询某服务当前是否已有生命周期操作在执行。
    pub fn is_in_flight(&self, service_id: Uuid) -> bool {
        // 读取进行中集合的快照。
        let in_flight = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 判断目标服务是否在集合内。
        in_flight.contains(&service_id)
    }
}

#[cfg(test)]
mod tests {
    // 复用锁表与守卫类型。
    use super::*;

    #[test]
    fn concurrent_operations_on_same_service_conflict() {
        // 建立空锁表并生成一个服务标识。
        let locks = ServiceOperationLocks::new();
        let service_id = Uuid::new_v4();

        // 首次占用应成功。
        let guard = locks.try_acquire(service_id).unwrap();
        // 守卫存在时该服务应被标记为进行中。
        assert!(locks.is_in_flight(service_id));
        // 同一服务再次占用必须失败。
        assert!(locks.try_acquire(service_id).is_none());

        // 释放守卫后占用标记应被清除。
        drop(guard);
        // 此时查询应返回未占用。
        assert!(!locks.is_in_flight(service_id));
        // 并能再次成功占用。
        assert!(locks.try_acquire(service_id).is_some());
    }

    #[test]
    fn different_services_are_independent() {
        // 建立空锁表。
        let locks = ServiceOperationLocks::new();
        // 两个不同服务可同时占用。
        let first = locks.try_acquire(Uuid::new_v4()).unwrap();
        let second = locks.try_acquire(Uuid::new_v4()).unwrap();
        // 释放其一不影响另一个服务。
        drop(first);
        // 新服务仍能正常占用。
        assert!(locks.try_acquire(Uuid::new_v4()).is_some());
        // 释放另一个守卫。
        drop(second);
    }
}
