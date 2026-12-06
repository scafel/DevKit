//! Unix 单实例：安装目录下锁文件的 `flock` 非阻塞独占。
//!
//! 所属层：single_instance 单实例控制的 Unix 实现。
//!
//! 关键约束：只尝试非阻塞独占锁，拿不到即视为已有实例；锁随文件描述符关闭自动释放，
//! 因此守卫必须活到进程退出，不能提前丢弃。

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use super::{LOCK_FILE_NAME, SingleInstanceError};

/// 单实例守卫：持有锁文件句柄，丢弃时由内核释放 flock。
pub struct SingleInstanceGuard {
    _file: File,
}

/// 以 Agent 安装目录为基准获取单实例锁。
pub fn acquire() -> Result<SingleInstanceGuard, SingleInstanceError> {
    // 定位可执行文件所在目录作为锁文件位置。
    let directory = super::install_dir().map_err(SingleInstanceError::Io)?;
    acquire_in(&directory)
}

/// 在指定目录内获取锁，便于测试注入临时目录。
pub(crate) fn acquire_in(directory: &Path) -> Result<SingleInstanceGuard, SingleInstanceError> {
    // 锁文件路径固定放在安装目录下，与安装实例一一对应。
    let path = directory.join(LOCK_FILE_NAME);
    // 以读写方式打开并允许创建，但不清空已有内容，避免破坏其他实例的锁文件。
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(SingleInstanceError::Io)?;

    // 尝试非阻塞独占加锁，成功返回 0。
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    // 加锁成功即把文件句柄存入守卫，生命周期内保持锁不被释放。
    if result == 0 {
        return Ok(SingleInstanceGuard { _file: file });
    }

    // 取加锁失败的操作系统错误码用于区分冲突与真实 I/O 失败。
    let error = io::Error::last_os_error();
    // EWOULDBLOCK 表示锁已被其他实例持有，属于预期的冲突。
    if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
        Err(SingleInstanceError::Conflict)
    } else {
        // 其余错误（权限、文件系统异常等）按 I/O 错误上抛。
        Err(SingleInstanceError::Io(error))
    }
}

#[cfg(test)]
mod tests {
    // 复用守卫与获取函数。
    use super::*;

    #[test]
    fn second_acquire_conflicts_until_guard_drops() {
        // 使用进程号与纳秒时间戳构造唯一的临时目录名，避免测试相互干扰。
        let directory = std::env::temp_dir().join(format!(
            "devkit-lock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        // 创建临时锁目录。
        std::fs::create_dir_all(&directory).unwrap();

        // 第一次获取应成功并持有锁。
        let guard = acquire_in(&directory).unwrap();
        // 守卫存活期间再次获取必须返回冲突。
        assert!(matches!(
            acquire_in(&directory),
            Err(SingleInstanceError::Conflict)
        ));
        // 释放守卫后锁自动解除。
        drop(guard);
        // 此时应能重新获取成功。
        assert!(acquire_in(&directory).is_ok());

        // 清理临时目录，忽略清理失败。
        let _ = std::fs::remove_dir_all(&directory);
    }
}
