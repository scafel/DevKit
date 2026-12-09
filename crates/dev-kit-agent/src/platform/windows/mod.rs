//! Windows 平台适配（首发）。
//!
//! 所属层：platform 平台适配层的 Windows 实现，供 IPC 服务创建命名管道。
//!
//! 关键约束：命名管道必须限制为当前用户可连接；安全描述符需显式使用用户 SID，
//! 不能用 OWNER RIGHTS；预留位置：Job Object 与进程句柄、单实例互斥体。

use std::ffi::c_void;
use std::io;
use std::mem::size_of;

use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Agent IPC 端点名（B14：系统默认命名管道目录；定义下沉 core，NFR-008）。
pub use dev_kit_core::platform::endpoint::PIPE_NAME as IPC_ENDPOINT_NAME;

/// 仅当前用户可连接的命名管道安全属性。
pub struct PipeSecurity {
    // 安全描述符原始指针，Drop 时需 LocalFree 释放。
    descriptor: *mut c_void,
    // 传给管道创建 API 的安全属性结构。
    attributes: SECURITY_ATTRIBUTES,
}

// 安全属性仅被管道创建 API 使用，可安全跨线程传递。
unsafe impl Send for PipeSecurity {}

impl PipeSecurity {
    /// 构造限制为当前用户的安全描述符。
    ///
    /// 必须显式使用用户 SID：`OWNER RIGHTS` 在管理员进程创建的管道上会解析为
    /// Administrators 组，普通权限的 GUI 因该组为 deny-only 而收到“拒绝访问”。
    pub fn current_user() -> io::Result<Self> {
        // 取当前进程用户的字符串 SID。
        let sid = current_user_sid_string()?;
        // 组装只授予该用户 GENERIC_ALL 的安全描述符字符串。
        let sddl = format!("D:P(A;;GA;;;{sid})");
        // 转换为以 NUL 结尾的 UTF-16 字符串。
        let sddl: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        // 输出参数：安全描述符指针与长度。
        let mut descriptor: *mut c_void = std::ptr::null_mut();
        let mut descriptor_size = 0u32;

        // 调用系统 API 把 SDDL 字符串转换为安全描述符。
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                &mut descriptor_size,
            )
        };
        // 返回 0 表示转换失败，直接上抛系统错误。
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }

        // 组装 SECURITY_ATTRIBUTES，指向刚创建的安全描述符。
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        // 由结构体持有描述符，Drop 时统一释放。
        Ok(Self {
            descriptor,
            attributes,
        })
    }

    /// 传给 `ServerOptions::create_with_security_attributes_raw` 的原始指针。
    pub fn as_raw(&mut self) -> *mut c_void {
        // 借用安全属性结构的地址并转为裸指针。
        (&mut self.attributes as *mut SECURITY_ATTRIBUTES).cast()
    }
}

/// 当前进程用户的字符串 SID（如 `S-1-5-21-...-1001`）。
fn current_user_sid_string() -> io::Result<String> {
    unsafe {
        // 打开当前进程的访问令牌句柄。
        let mut token = std::ptr::null_mut();
        // 打开失败直接返回系统错误。
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }

        // 在闭包内完成查询，确保无论成败都能在末尾关闭令牌句柄。
        let result = (|| {
            // 先以空缓冲查询所需字节数。
            let mut needed = 0u32;
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            // 所需长度为 0 说明查询失败。
            if needed == 0 {
                return Err(io::Error::last_os_error());
            }
            // 按所需长度分配缓冲区。
            let mut buffer = vec![0u8; needed as usize];
            // 第二次调用填充 TOKEN_USER 数据。
            if GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            // 把缓冲区首部解释为 TOKEN_USER。
            let user = &*(buffer.as_ptr().cast::<TOKEN_USER>());

            // 准备接收 SID 字符串指针。
            let mut sid_string: *mut u16 = std::ptr::null_mut();
            // 将二进制 SID 转换为字符串形式。
            if ConvertSidToStringSidW(user.User.Sid, &mut sid_string) == 0 {
                return Err(io::Error::last_os_error());
            }
            // 统计字符串长度（到 NUL 为止）。
            let length = (0..)
                .take_while(|&index| *sid_string.add(index) != 0)
                .count();
            // 以 UTF-16 切片构造 Rust 字符串。
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(sid_string, length));
            // 释放系统分配的 SID 字符串内存。
            LocalFree(sid_string.cast());
            Ok(sid)
        })();

        // 无论成功与否都关闭令牌句柄。
        CloseHandle(token);
        result
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // 释放安全描述符，避免句柄泄漏。
        unsafe {
            LocalFree(self.descriptor);
        }
    }
}

#[cfg(test)]
mod tests {
    // 复用安全属性与 SID 解析函数。
    use super::*;

    #[test]
    fn builds_current_user_security_descriptor() {
        // 构造当前用户安全属性。
        let mut security = PipeSecurity::current_user().unwrap();
        // 输出的原始指针不应为空。
        assert!(!security.as_raw().is_null());
    }

    #[test]
    fn resolves_current_user_sid() {
        // 解析当前用户 SID。
        let sid = current_user_sid_string().unwrap();
        // 合法 SID 以 S-1- 开头。
        assert!(sid.starts_with("S-1-"));
        // 不能用 OWNER RIGHTS：管理员进程创建管道时会解析成 Administrators 组。
        assert_ne!(sid, "S-1-3-4");
    }
}
