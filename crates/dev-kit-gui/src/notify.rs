//! 系统通知：优先使用系统通知接口，不可用时由调用方降级为应用内提示。
//!
//! 所属层：GUI 展示层的通知工具，不涉及业务数据。
//! 约束：通知失败不视为错误，调用方据返回值决定是否降级。

/// 通知的实际投递方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// 已通过系统通知接口送达。
    Native,
    /// 系统通知不可用，需由调用方自行展示。
    Fallback,
}

// 尝试发送系统通知，返回实际投递方式。
pub fn show(title: &str, body: &str) -> Delivery {
    // Windows 下直接调用系统通知接口。
    #[cfg(windows)]
    {
        // 通知发送成功即视为已送达。
        if notify_rust::Notification::new()
            .summary(title)
            .body(body)
            .show()
            .is_ok()
        {
            // 告诉调用方无需再降级。
            return Delivery::Native;
        }
    }
    // 非 Windows 或发送失败时统一交由调用方降级展示。
    let _ = (title, body);
    // 返回降级标记。
    Delivery::Fallback
}
