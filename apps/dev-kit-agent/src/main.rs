//! DevKit Agent 可执行入口。
//!
//! 职责：拉起 `dev-kit-agent` 的 Agent 运行时（单实例、服务监督、IPC server），
//! 并把启动结果映射为进程退出码，供 GUI 判断 Agent 是否就绪。
// 引入标准库 Write 以向 stderr 输出错误信息
use std::io::Write;
// 引入退出码类型，用于表达进程成功/失败
use std::process::ExitCode;

// 程序主入口，返回进程退出码
fn main() -> ExitCode {
    // 启动 Agent 运行时并按结果分支处理
    match dev_kit_agent::bootstrap() {
        // 启动成功：返回成功退出码
        Ok(()) => ExitCode::SUCCESS,
        // 启动失败：打印错误详情后返回失败退出码
        Err(error) => {
            // 日志已写入解压目录；无控制台时不 panic（GUI 以 CREATE_NO_WINDOW 拉起）。
            // 输出错误描述，忽略写入失败（stderr 可能不可用）
            let _ = writeln!(std::io::stderr(), "Agent 启动失败：{error}");
            // 输出稳定的错误码，便于 GUI 与日志定位问题
            let _ = writeln!(std::io::stderr(), "错误码：{}", error.code().as_str());
            // 返回失败退出码
            ExitCode::FAILURE
        }
    }
}
