//! TCP/HTTP 健康检查与失败计数。
//!
//! 所属层：dev-kit-agent 的服务监督子模块，由生命周期流程按间隔调用。
//!
//! 默认参数由 Manifest 提供：interval 5s、timeout 2s、failure_threshold 3、
//! startup_grace 60000ms；健康失败只标记降级，不改变进程存活判定。

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use dev_kit_core::manifest::{HealthCheck, HealthCheckType};

/// 单次探测结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthProbe {
    /// 端口可达或返回 2xx 状态。
    Healthy,
    /// 探测失败，附带原因描述。
    Unhealthy(String),
}

/// 执行一次健康探测；`host` 默认使用回环地址。
pub fn probe(check: &HealthCheck, host: &str) -> HealthProbe {
    // 缺少端口无法连接，直接判为不健康。
    let Some(port) = check.port else {
        return HealthProbe::Unhealthy("健康检查缺少端口".to_owned());
    };
    // 超时取清单值并至少保留 1 秒，避免零超时导致立即失败。
    let timeout = Duration::from_secs(check.timeout_secs.max(1));

    // 将主机与端口解析为套接字地址，取首个可用结果。
    let address = match (host, port).to_socket_addrs() {
        // 解析成功但无任何地址时视为不可达。
        Ok(mut addresses) => match addresses.next() {
            Some(address) => address,
            None => return HealthProbe::Unhealthy("无法解析健康检查地址".to_owned()),
        },
        // 解析本身失败时记录错误原因。
        Err(error) => return HealthProbe::Unhealthy(format!("解析地址失败：{error}")),
    };

    // 在超时时间内建立 TCP 连接，失败即判定不健康。
    let mut stream = match TcpStream::connect_timeout(&address, timeout) {
        Ok(stream) => stream,
        Err(error) => return HealthProbe::Unhealthy(format!("连接失败：{error}")),
    };
    // 设置读超时，防止对端不响应时阻塞过久。
    let _ = stream.set_read_timeout(Some(timeout));
    // 设置写超时，保证请求发送阶段同样受控。
    let _ = stream.set_write_timeout(Some(timeout));

    // 按检查类型选择 TCP 连通性或 HTTP 状态码判定。
    match check.kind {
        // TCP 只要连接成功即视为健康。
        HealthCheckType::Tcp => HealthProbe::Healthy,
        // HTTP 需发送请求并校验响应状态码。
        HealthCheckType::Http => {
            // 未配置路径时默认访问根路径。
            let path = check.path.as_deref().unwrap_or("/");
            // 拼装最小 HTTP/1.1 GET 请求，并约定连接后即关闭。
            let request =
                format!("GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
            // 发送请求失败说明连接不可用。
            if let Err(error) = stream.write_all(request.as_bytes()) {
                return HealthProbe::Unhealthy(format!("发送请求失败：{error}"));
            }

            // 准备固定缓冲区接收响应首包。
            let mut buffer = [0u8; 1024];
            // 读取一次响应，读取失败视为不健康。
            let read = match stream.read(&mut buffer) {
                Ok(read) => read,
                Err(error) => return HealthProbe::Unhealthy(format!("读取响应失败：{error}")),
            };
            // 以无损方式把响应字节转为文本，便于解析状态行。
            let response = String::from_utf8_lossy(&buffer[..read]);
            // 解析状态行的第二个字段作为 HTTP 状态码。
            match response
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|code| code.parse::<u16>().ok())
            {
                // 2xx 视为服务健康。
                Some(status) if (200..300).contains(&status) => HealthProbe::Healthy,
                // 其他状态码带上具体值便于排障。
                Some(status) => HealthProbe::Unhealthy(format!("HTTP 状态码 {status}")),
                // 无法解析状态行说明响应不符合 HTTP 预期。
                None => HealthProbe::Unhealthy("HTTP 响应格式无效".to_owned()),
            }
        }
    }
}

/// 连续失败计数达到阈值后判定为降级。
#[derive(Debug, Clone)]
pub struct HealthTracker {
    // 触发降级所需的连续失败次数。
    threshold: u32,
    // 当前累计的连续失败次数。
    failures: u32,
    // 最近一次判定是否健康。
    healthy: bool,
}

impl HealthTracker {
    /// 以给定阈值初始化，阈值至少为 1。
    pub fn new(threshold: u32) -> Self {
        Self {
            threshold: threshold.max(1),
            failures: 0,
            healthy: true,
        }
    }

    /// 记录一次探测，返回健康状态是否发生变化。
    pub fn observe(&mut self, probe: &HealthProbe) -> bool {
        // 按探测结果分别处理恢复与失败。
        match probe {
            // 健康则清零失败计数并恢复健康态。
            HealthProbe::Healthy => {
                // 只有从降级恢复才算状态变化。
                let changed = !self.healthy;
                self.failures = 0;
                self.healthy = true;
                changed
            }
            // 失败则累加计数，达到阈值时降级。
            HealthProbe::Unhealthy(_) => {
                // 使用饱和加法避免极端情况下计数溢出。
                self.failures = self.failures.saturating_add(1);
                // 首次达到阈值时报告由健康转为降级。
                if self.failures >= self.threshold && self.healthy {
                    self.healthy = false;
                    true
                } else {
                    // 尚未达阈值或已处于降级，视为无状态变化。
                    false
                }
            }
        }
    }

    /// 返回当前健康判定。
    pub fn is_healthy(&self) -> bool {
        self.healthy
    }

    /// 返回当前连续失败次数。
    pub fn failures(&self) -> u32 {
        self.failures
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;
    use std::time::Instant;

    // 复用探测函数与跟踪器。
    use super::*;

    /// 构造一份指向指定端口的 TCP 健康检查配置。
    fn tcp_check(port: u16) -> HealthCheck {
        HealthCheck {
            kind: HealthCheckType::Tcp,
            port: Some(port),
            path: None,
            interval_secs: 5,
            timeout_secs: 2,
            failure_threshold: 3,
            startup_grace_ms: 60_000,
        }
    }

    #[test]
    fn tcp_probe_detects_listening_socket() {
        // 绑定随机端口作为监听目标。
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        // 读取系统分配的实际端口。
        let port = listener.local_addr().unwrap().port();
        // 后台线程接受连接，保证探测能建连成功。
        let handle = thread::spawn(move || {
            // 接受一次连接后立即结束，无需处理数据。
            let _ = listener.accept();
        });

        // 对监听端口执行 TCP 探测。
        let probe = probe(&tcp_check(port), "127.0.0.1");
        // 应判定为健康。
        assert_eq!(probe, HealthProbe::Healthy);
        // 等待后台线程退出，确保资源回收。
        handle.join().unwrap();
    }

    #[test]
    fn http_probe_accepts_2xx_only() {
        // 绑定随机端口作为 HTTP 服务端。
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        // 读取实际端口。
        let port = listener.local_addr().unwrap().port();
        // 后台线程模拟返回 204 的简易 HTTP 服务。
        let handle = thread::spawn(move || {
            // 接受客户端连接后读取请求并返回响应。
            if let Ok((mut stream, _)) = listener.accept() {
                // 读走请求内容，避免对端因写失败而异常。
                let mut buffer = [0u8; 512];
                let _ = stream.read(&mut buffer);
                // 回写 204 响应头。
                let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\n\r\n");
            }
        });

        // 构造 HTTP 类型检查，访问 /health。
        let check = HealthCheck {
            kind: HealthCheckType::Http,
            port: Some(port),
            path: Some("/health".to_owned()),
            interval_secs: 5,
            timeout_secs: 2,
            failure_threshold: 3,
            startup_grace_ms: 60_000,
        };
        // 2xx 响应应判定为健康。
        assert_eq!(probe(&check, "127.0.0.1"), HealthProbe::Healthy);
        // 等待模拟服务线程结束。
        handle.join().unwrap();
    }

    #[test]
    fn tracker_degrades_after_threshold() {
        // 阈值设为 3。
        let mut tracker = HealthTracker::new(3);
        // 构造一个失败探测样本。
        let unhealthy = HealthProbe::Unhealthy("x".to_owned());
        // 前两次失败尚未达到阈值，状态不变。
        assert!(!tracker.observe(&unhealthy));
        assert!(!tracker.observe(&unhealthy));
        // 第三次失败触发降级并报告状态变化。
        assert!(tracker.observe(&unhealthy));
        // 此时应处于不健康状态。
        assert!(!tracker.is_healthy());
        // 一次健康探测应恢复并报告变化。
        assert!(tracker.observe(&HealthProbe::Healthy));
        // 恢复后健康判定为真。
        assert!(tracker.is_healthy());
    }

    #[test]
    fn probe_respects_timeout_for_closed_port() {
        // 先绑定再立即释放端口，模拟无人监听的情况。
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        // 记录探测开始时间以校验超时约束。
        let started = Instant::now();
        // 对已关闭端口发起探测。
        let result = probe(&tcp_check(port), "127.0.0.1");
        // 连接被拒绝时应返回不健康。
        assert!(matches!(result, HealthProbe::Unhealthy(_)));
        // 整个探测应在配置超时内返回。
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
