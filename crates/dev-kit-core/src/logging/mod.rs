//! 日志：应用日志、服务 stdout/stderr 分流与按天切分。
//!
//! 应用日志使用 tracing；日志不设保留上限，按天切分存储（DC-08）。
//! 脱敏口径（2026-12-01 确认）：保留文件名、路径、用户名；过滤密码、token、
//! 密钥与完整敏感环境变量值。

// 文件写入、路径处理与时间类型依赖。
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::domain::{TimestampMs, now_millis};

/// 敏感值的替换文本。
pub const REDACTED: &str = "***";

/// 追加一行应用日志到 `<base>/<YYYY-MM-DD>.log`，目录不存在时自动创建。
///
/// 日志内容按 [redact_text] 脱敏；写入失败只返回错误，不 panic。
pub fn append_application_log(
    base: impl AsRef<Path>,
    level: &str,
    message: &str,
) -> io::Result<()> {
    // 取得日志根目录。
    let directory = base.as_ref();
    // 确保目录存在，缺失时逐级创建。
    std::fs::create_dir_all(directory)?;
    // 取当前毫秒时间，用于决定当天文件。
    let timestamp = now_millis();
    // 计算当天的日志文件路径。
    let path = daily_log_path(directory, timestamp);
    // 以追加模式打开或创建日志文件。
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    // 写入「时间 [级别] 脱敏消息」一行。
    writeln!(
        file,
        "{} [{}] {}",
        utc_timestamp(timestamp),
        level,
        redact_text(message)
    )
}

/// Unix 毫秒对应的 UTC 时间戳（`YYYY-MM-DDTHH:MM:SSZ`）。
pub fn utc_timestamp(timestamp_ms: TimestampMs) -> String {
    // 取当天内的秒数，处理负时间戳时保持非负。
    let seconds = timestamp_ms.div_euclid(1000).rem_euclid(86_400);
    // 组装日期与时分秒。
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        utc_date(timestamp_ms),
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60
    )
}

/// 按天生成日志文件路径：`<base>/<YYYY-MM-DD>.log`。
pub fn daily_log_path(base: impl AsRef<Path>, timestamp_ms: TimestampMs) -> PathBuf {
    // 用当天日期拼出日志文件名。
    base.as_ref()
        .join(format!("{}.log", utc_date(timestamp_ms)))
}

/// Unix 毫秒对应的 UTC 日期。
pub fn utc_date(timestamp_ms: TimestampMs) -> String {
    // 把毫秒换算为自 1970-01-01 起的天数。
    let days = timestamp_ms.div_euclid(86_400_000);
    // 移位到公历纪元计算所需的基准。
    let z = days + 719_468;
    // 计算 400 年周期编号，负数做向下取整修正。
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    // 周期内剩余天数。
    let day_of_era = z - era * 146_097;
    // 周期内已过的年数。
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    // 换算为绝对年份。
    let year = year_of_era + era * 400;
    // 当年内的第几天（从 0 开始）。
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    // 用于推算月份的内部量。
    let month_prime = (5 * day_of_year + 2) / 153;
    // 当月第几天。
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    // 把内部月份换算为公历月份。
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    // 一、二月属于上一公历年，需要回退年份。
    let year = if month <= 2 { year + 1 } else { year };
    // 输出零填充的日期字符串。
    format!("{year:04}-{month:02}-{day:02}")
}

/// 整名精确命中的敏感键名（小写，含下划线复合名）。
const SENSITIVE_EXACT: &[&str] = &[
    // 常见密码字段。
    "password",
    "passwd",
    "pwd",
    // 令牌类字段。
    "token",
    "secret",
    // API 与访问密钥。
    "api_key",
    "apikey",
    "access_key",
    "private_key",
    "key",
    // 私钥与凭据。
    "credential",
    "credentials",
    // HTTP 授权头。
    "authorization",
    "auth",
];

/// 多段键名中任一命名段命中即视为敏感（覆盖 `GITHUB_TOKEN`、`DB_PASSWORD`、`AWS_SECRET_ACCESS_KEY` 等）。
const SENSITIVE_SEGMENTS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "token",
    "secret",
    "apikey",
    "key",
    "credential",
    "credentials",
    "authorization",
    "auth",
];

/// 判断键名是否敏感：单段名精确比对，多段名按 `_`/`-`/`.` 分段后任一段命中即敏感。
fn is_sensitive_key(key: &str) -> bool {
    // 预先转小写，匹配忽略大小写。
    let lower = key.to_ascii_lowercase();
    // 按常见命名分隔符拆分命名段。
    let mut segments = lower.split(['_', '-', '.']);
    // 取出第一段并统计段数。
    let first = segments.next().unwrap_or("");
    // 无后续段说明是单段键名，走精确比对（避免误伤 monkey/keyboard 等）。
    if segments.next().is_none() {
        return SENSITIVE_EXACT.contains(&first);
    }
    // 多段键名：重新遍历全部段，任一段命中即敏感（覆盖 `*_TOKEN`/`*_SECRET`/`*_PASSWORD`/`*_KEY`）。
    lower
        .split(['_', '-', '.'])
        .any(|segment| SENSITIVE_SEGMENTS.contains(&segment))
}

/// 对一行日志做凭据脱敏。
///
/// 保留文件路径、文件名、用户名、主机名、包名与版本号；密码、token、密钥、
/// 连接串凭据与敏感环境变量值统一打码为 [`REDACTED`]，变量名保留。
pub fn redact_text(input: &str) -> String {
    // 先处理连接串中的密码。
    let masked = mask_connection_strings(input);
    // 再处理 key=value 形式的敏感值。
    redact_sensitive_keys(&masked)
}

/// 打码 `scheme://user:password@host` 中的密码部分。
fn mask_connection_strings(input: &str) -> String {
    // 预分配输出缓冲，减少扩容。
    let mut output = String::with_capacity(input.len());
    // 已输出到的位置。
    let mut cursor = 0;
    // 下一轮查找的起点。
    let mut search_from = 0;

    // 逐个定位连接串的协议分隔符。
    while let Some(offset) = input[search_from..].find("://") {
        // 该连接串 authority 部分的起点。
        let authority_start = search_from + offset + 3;
        // 找不到 @ 说明不是带凭据的连接串，停止处理。
        let Some(at_offset) = input[authority_start..].find('@') else {
            break;
        };
        // 计算 @ 的绝对位置。
        let at = authority_start + at_offset;
        // 取出 user:password 部分。
        let authority = &input[authority_start..at];
        // 若存在冒号，则冒号后是密码。
        if let Some(colon) = authority.rfind(':') {
            // 密码起始的绝对位置。
            let password_start = authority_start + colon + 1;
            // 先把密码之前的内容原样输出。
            output.push_str(&input[cursor..password_start]);
            // 用占位符替换密码。
            output.push_str(REDACTED);
            // 更新已输出位置到 @ 处。
            cursor = at;
        }
        // 从 @ 之后继续查找下一个连接串。
        search_from = at + 1;
    }

    // 追加剩余未处理的内容。
    output.push_str(&input[cursor..]);
    // 返回脱敏结果。
    output
}

// 对 `key=value` / `key: value` 形式的敏感值做替换。
fn redact_sensitive_keys(input: &str) -> String {
    // 以字节视图扫描标识符与赋值符。
    let bytes = input.as_bytes();
    // 收集待替换的值区间。
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    // 当前扫描位置。
    let mut index = 0;

    // 逐字符扫描，定位「标识符 + =/:」模式。
    while index < bytes.len() {
        // 标识符起始字符：字母或下划线。
        if !bytes[index].is_ascii_alphabetic() && bytes[index] != b'_' {
            index += 1;
            continue;
        }
        // 标识符起点。
        let key_start = index;
        // 前进到标识符结束（字母、数字、下划线、连字符、点）。
        while index < bytes.len()
            && (bytes[index].is_ascii_alphanumeric()
                || bytes[index] == b'_'
                || bytes[index] == b'-'
                || bytes[index] == b'.')
        {
            index += 1;
        }
        // 截取键名原文。
        let key = &input[key_start..index];
        // 记录键名结束位置，供值区间定位。
        let key_end = index;
        // 跳过键名后的空白。
        while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
            index += 1;
        }
        // 允许 `"key" =` 形式：跳过闭合引号。
        if index < bytes.len() && (bytes[index] == b'"' || bytes[index] == b'\'') {
            index += 1;
        }
        // 再次跳过引号后的空白。
        while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
            index += 1;
        }
        // 不是赋值符则该标识符不是键值对，继续扫描。
        if index >= bytes.len() || (bytes[index] != b'=' && bytes[index] != b':') {
            continue;
        }
        // 键名敏感时定位并记录值区间。
        if is_sensitive_key(key)
            && let Some(range) = find_value_range(input, key_end)
        {
            ranges.push(range);
        }
    }

    // 没有任何命中时直接返回原文。
    if ranges.is_empty() {
        return input.to_owned();
    }

    // 按起点排序，便于线性拼接。
    ranges.sort_unstable();
    // 预分配输出缓冲。
    let mut output = String::with_capacity(input.len());
    // 已输出到的位置。
    let mut cursor = 0;
    // 依次替换每个敏感区间。
    for (start, end) in ranges {
        // 跳过重叠或非法区间。
        if start < cursor || end <= start {
            continue;
        }
        // 输出区间之前的内容。
        output.push_str(&input[cursor..start]);
        // 用占位符替换敏感值。
        output.push_str(REDACTED);
        // 更新已输出位置。
        cursor = end;
    }
    // 追加剩余内容。
    output.push_str(&input[cursor..]);
    // 返回脱敏结果。
    output
}

/// 从敏感 key 之后定位需要替换的值区间。
fn find_value_range(input: &str, mut index: usize) -> Option<(usize, usize)> {
    // 以字节视图逐字符前进。
    let bytes = input.as_bytes();

    // 跳过 key 之后的分隔空白。
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    // 跳过 JSON 中 key 的结束引号。
    if index < bytes.len() && (bytes[index] == b'"' || bytes[index] == b'\'') {
        index += 1;
    }
    // 跳过引号后的空格与制表符。
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
        index += 1;
    }
    // 没有等号或冒号说明不是键值对，放弃匹配。
    if index >= bytes.len() || (bytes[index] != b'=' && bytes[index] != b':') {
        return None;
    }
    // 跳过赋值符号本身。
    index += 1;
    // 跳过赋值符号后的空白。
    while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
        index += 1;
    }
    // 已到末尾则返回空区间。
    if index >= bytes.len() {
        return Some((index, index));
    }

    // 值带引号时替换引号内的内容。
    if bytes[index] == b'"' || bytes[index] == b'\'' {
        // 记录引号字符。
        let quote = bytes[index];
        // 值从引号后开始。
        let value_start = index + 1;
        // 游标用于寻找闭合引号。
        let mut cursor = value_start;
        // 前进直到遇到同名引号或末尾。
        while cursor < bytes.len() && bytes[cursor] != quote {
            cursor += 1;
        }
        // 返回引号之间的区间。
        return Some((value_start, cursor));
    }

    // 无引号时值从当前字符开始。
    let value_start = index;
    // 向前推进到空白或分隔符为止。
    while index < bytes.len()
        && !bytes[index].is_ascii_whitespace()
        && !matches!(bytes[index], b',' | b';' | b'&')
    {
        index += 1;
    }
    // 记录值结束位置。
    let value_end = index;

    // `Authorization: Bearer <token>`：连同 Bearer 后的凭据一起替换。
    if input[value_start..value_end].eq_ignore_ascii_case("bearer") {
        // 跳过 Bearer 后的空白。
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        // 记录真正凭据的起点。
        let token_start = index;
        // 前进到下一个空白或末尾。
        while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        // 返回凭据区间。
        return Some((token_start, index));
    }

    // 返回普通值的区间。
    Some((value_start, value_end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_credentials_but_keeps_paths_and_users() {
        // 包含用户名、路径与两类凭据的日志行。
        let line = r#"user=alice path=C:\Users\alice\app.conf password=hunter2 token=abc123"#;
        // 执行脱敏。
        let redacted = redact_text(line);
        // 用户名应保留。
        assert!(redacted.contains("user=alice"));
        // 路径应保留。
        assert!(redacted.contains(r"path=C:\Users\alice\app.conf"));
        // 密码不应出现。
        assert!(!redacted.contains("hunter2"));
        // token 不应出现。
        assert!(!redacted.contains("abc123"));
        // 两处敏感值都应被替换。
        assert_eq!(redacted.matches(REDACTED).count(), 2);
    }

    #[test]
    fn redacts_json_style_bearer_and_connection_strings() {
        // JSON 形式的 API key 应被替换。
        let line = r#"{"api_key":"sk-123","note":"ok"}"#;
        // 执行脱敏。
        let redacted = redact_text(line);
        // 密钥内容不应出现。
        assert!(!redacted.contains("sk-123"));
        // 普通字段应保留。
        assert!(redacted.contains("note"));

        // Bearer 令牌应被替换。
        let header = "Authorization: Bearer abc.def.ghi";
        // 令牌内容不应出现。
        assert!(!redact_text(header).contains("abc.def.ghi"));

        // 连接串中的密码应被替换。
        let dsn = "postgres://app:s3cret@db.local:5432/app";
        // 执行脱敏。
        let redacted = redact_text(dsn);
        // 只替换密码部分，其余保持不变。
        assert_eq!(redacted, "postgres://app:***@db.local:5432/app");
    }

    #[test]
    fn keeps_package_version_and_hostnames() {
        // 不含敏感信息的日志行。
        let line = "package=nginx version=1.28.0 host=build-01 path=/srv/nginx";
        // 脱敏后应完全不变。
        assert_eq!(redact_text(line), line);
    }

    #[test]
    fn redacts_composite_env_key_names() {
        // 下划线复合键名（GITHUB_TOKEN / DB_PASSWORD / AWS_SECRET_ACCESS_KEY / SSH_KEY）。
        let line = "GITHUB_TOKEN=ghp_abc123 DB_PASSWORD=hunter2 AWS_SECRET_ACCESS_KEY=sk-xyz SSH_KEY=-----BEGIN";
        // 执行脱敏。
        let redacted = redact_text(line);
        // 任意敏感值都不应出现。
        assert!(!redacted.contains("ghp_abc123"));
        assert!(!redacted.contains("hunter2"));
        assert!(!redacted.contains("sk-xyz"));
        assert!(!redacted.contains("BEGIN"));
        // 四处敏感值都应被替换。
        assert_eq!(redacted.matches(REDACTED).count(), 4);
    }

    #[test]
    fn keeps_non_sensitive_identifiers_intact() {
        // 非敏感标识符不得被误伤。
        let line = "monkey=see keyboard=back host=build-01 package=nginx";
        // 脱敏后应完全不变。
        assert_eq!(redact_text(line), line);
    }

    #[test]
    fn formats_utc_dates_for_log_files() {
        // 纪元起点应格式化为 1970-01-01。
        assert_eq!(utc_date(0), "1970-01-01");
        // 指定时间戳应对应正确日期。
        assert_eq!(utc_date(1_764_547_200_000), "2025-12-01");
        // 路径拼接应使用当天日期。
        assert_eq!(
            daily_log_path("logs/application", 0),
            PathBuf::from("logs/application/1970-01-01.log")
        );
        // 时间戳格式应包含时分秒与 Z。
        assert_eq!(utc_timestamp(3_723_000), "1970-01-01T01:02:03Z");
    }

    #[test]
    fn appends_redacted_application_log() {
        // 生成唯一的临时目录名，避免并发冲突。
        let base = std::env::temp_dir().join(format!(
            "devkit-log-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        // 写入一条含密码的日志。
        append_application_log(&base, "INFO", "password=hunter2 ok").unwrap();
        // 取目录中的第一个日志文件。
        let dir = std::fs::read_dir(&base).unwrap().next().unwrap().unwrap();
        // 读取文件内容进行校验。
        let content = std::fs::read_to_string(dir.path()).unwrap();
        // 级别标记应存在。
        assert!(content.contains("[INFO]"));
        // 普通内容应保留。
        assert!(content.contains("ok"));
        // 密码不应落盘。
        assert!(!content.contains("hunter2"));
        // 清理临时目录，忽略失败。
        let _ = std::fs::remove_dir_all(&base);
    }
}
