//! 进程身份捕获与核验：跨平台单一事实来源（NFR-008 / P0-1）。
//!
//! 身份指纹格式：`win:1:<创建时间hex>:<小写映像路径>`（Windows）、
//! `lin:1:<starttime hex>:<pgid hex>:<exe 路径>`（Linux）。
//! Agent 监督层与 GUI 均从这里取身份原语，避免平台逻辑散落两处。

/// 身份核验结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityVerdict {
    /// 身份一致，放行。
    Match,
    /// 身份不一致，疑似 PID 已复用。
    Mismatch,
    /// 未记录身份或无法捕获当前身份，均不可信。
    Unverifiable,
}

/// 捕获进程身份指纹；进程不存在或读取失败时返回 `None`。
pub fn capture_identity(pid: u32) -> Option<String> {
    // Windows：进程创建时间 + 映像路径（大小写不敏感，统一小写）。
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, FALSE, FILETIME};
        use windows_sys::Win32::System::Threading::{
            GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            QueryFullProcessImageNameW,
        };
        unsafe {
            // 以查询权限打开目标进程；失败即无法核验。
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
            if process.is_null() {
                return None;
            }
            // 读取进程创建时间，作为防 PID 复用的核心标识。
            let mut creation: FILETIME = std::mem::zeroed();
            let mut exit: FILETIME = std::mem::zeroed();
            let mut kernel: FILETIME = std::mem::zeroed();
            let mut user: FILETIME = std::mem::zeroed();
            if GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) == 0 {
                CloseHandle(process);
                return None;
            }
            // 读取映像路径，作为身份的第二重佐证。
            let mut buffer = vec![0u16; 32_768];
            let mut size = buffer.len() as u32;
            if QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut size) == 0 {
                CloseHandle(process);
                return None;
            }
            CloseHandle(process);
            // 路径统一小写后参与比较，规避 Windows 大小写差异。
            let path = String::from_utf16_lossy(&buffer[..size as usize]).to_lowercase();
            // FILETIME 合成为 64 位原始值，以十六进制紧凑存储。
            let created = ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
            Some(format!("win:1:{created:x}:{path}"))
        }
    }
    // Linux：/proc starttime + exe + pgid。
    #[cfg(target_os = "linux")]
    {
        // 读取 /proc/<pid>/stat，解析 pgrp 与 starttime 字段。
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // comm 字段可含空格/括号，从最后一个 ')' 之后按空格切分。
        let rest = stat.rsplit_once(')')?.1;
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // 去掉 pid/comm 后 fields[0]=state(3)；pgrp 为第 5 字段 → [2]。
        let pgrp: u64 = fields.get(2)?.parse().ok()?;
        // starttime 为第 22 字段 → [19]。
        let starttime: u64 = fields.get(19)?.parse().ok()?;
        // 读取 exe 符号链接作为身份的第二重佐证。
        let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()?
            .to_string_lossy()
            .into_owned();
        Some(format!("lin:1:{starttime:x}:{pgrp:x}:{exe}"))
    }
    // 其它平台不支持身份捕获。
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// 核验当前进程身份与记录是否一致。
pub fn verify(pid: u32, expected: Option<&str>) -> IdentityVerdict {
    // 没有身份记录时不得仅凭 PID 操作。
    let Some(expected) = expected else {
        return IdentityVerdict::Unverifiable;
    };
    // 捕获当前身份并与记录比对。
    match capture_identity(pid) {
        // 身份一致，放行。
        Some(current) if current == expected => IdentityVerdict::Match,
        // 身份不一致，疑似 PID 复用。
        Some(_) => IdentityVerdict::Mismatch,
        // 无法捕获身份，同样拒绝。
        None => IdentityVerdict::Unverifiable,
    }
}

/// 进程映像文件名（如 `dev-kit-agent.exe`）；失败返回 `None`。
pub fn image_name(pid: u32) -> Option<String> {
    // Windows：查询完整映像路径后取文件名段。
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        };
        unsafe {
            // 以查询权限打开目标进程。
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid);
            // 打不开即无法读取。
            if process.is_null() {
                return None;
            }
            // 读取映像路径到固定缓冲区。
            let mut buffer = [0u16; 32_768];
            let mut size = buffer.len() as u32;
            let ok = QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut size);
            // 无论成败都释放句柄。
            let _ = CloseHandle(process);
            // 读取失败即返回空。
            if ok == 0 {
                return None;
            }
            // 只取文件名段。
            let image = String::from_utf16_lossy(&buffer[..size as usize]);
            image.rsplit(['\\', '/']).next().map(str::to_owned)
        }
    }
    // Linux：读取 /proc/<pid>/exe 后取文件名段。
    #[cfg(target_os = "linux")]
    {
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        exe.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    }
    // 其它平台不支持。
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{IdentityVerdict, capture_identity, verify};

    // 无身份记录时核验必须拒绝（P0-1：不得仅凭 PID 操作）。
    #[test]
    fn verify_rejects_missing_identity() {
        assert_eq!(verify(1, None), IdentityVerdict::Unverifiable);
    }

    // 记录与当前进程身份不符时判定为疑似 PID 复用（用自身 PID 保证可捕获）。
    #[test]
    fn verify_detects_mismatch() {
        let own = std::process::id();
        assert_eq!(
            verify(own, Some("bogus-identity")),
            IdentityVerdict::Mismatch
        );
    }

    // 不存在或无法打开的进程捕获不到身份。
    #[test]
    fn capture_identity_returns_none_for_dead_process() {
        // u32::MAX 不是任何平台的有效 PID，捕获必然失败。
        assert!(capture_identity(u32::MAX).is_none());
    }
}
