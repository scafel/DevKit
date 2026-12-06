//! Windows 单实例：基于命名互斥体的独占控制。
//!
//! 所属层：single_instance 单实例控制的 Windows 实现。
//!
//! 关键约束：互斥体名按安装目录散列，避免多份安装互相干扰；`CreateMutexW` 返回
//! `ERROR_ALREADY_EXISTS` 时说明已有实例，必须立即关闭句柄后报冲突。

use std::io;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows_sys::Win32::System::Threading::CreateMutexW;

use super::SingleInstanceError;

/// 单实例守卫：持有互斥体句柄，丢弃时关闭句柄释放互斥体。
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

// 句柄为裸指针，但互斥体句柄可安全跨线程使用。
unsafe impl Send for SingleInstanceGuard {}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        // 关闭句柄即释放命名互斥体，允许后续实例重新获取。
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

/// 以安装目录散列出的名称获取单实例互斥体。
pub fn acquire() -> Result<SingleInstanceGuard, SingleInstanceError> {
    acquire_named(&super::install_scoped_name())
}

/// 按给定名称获取互斥体，便于测试注入唯一名称。
pub(crate) fn acquire_named(name: &str) -> Result<SingleInstanceGuard, SingleInstanceError> {
    // 将名称编码为以 NUL 结尾的 UTF-16 宽字符串。
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    // 创建或打开同名互斥体；已存在时会返回现有句柄。
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, wide.as_ptr()) };
    // 句柄为空说明创建失败，按系统错误码上抛。
    if handle.is_null() {
        return Err(SingleInstanceError::Io(io::Error::last_os_error()));
    }
    // 最后错误为“已存在”表示已有实例持有该互斥体。
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // 释放本实例多拿到的句柄，避免误占。
        unsafe {
            CloseHandle(handle);
        }
        return Err(SingleInstanceError::Conflict);
    }
    // 首次创建成功，由守卫接管句柄。
    Ok(SingleInstanceGuard { handle })
}

#[cfg(test)]
mod tests {
    // 复用守卫与获取函数。
    use super::*;

    #[test]
    fn second_acquire_conflicts_until_guard_drops() {
        // 用进程号与纳秒时间戳拼出唯一互斥体名，避免与其他测试冲突。
        let name = format!(
            "Local\\DevKitAgentTest_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );

        // 第一次获取应成功。
        let guard = acquire_named(&name).unwrap();
        // 守卫存活期间同名获取必须冲突。
        assert!(matches!(
            acquire_named(&name),
            Err(SingleInstanceError::Conflict)
        ));
        // 释放守卫后互斥体解除。
        drop(guard);
        // 此时应能再次获取成功。
        assert!(acquire_named(&name).is_ok());
    }
}
