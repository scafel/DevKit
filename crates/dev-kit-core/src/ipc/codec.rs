//! NDJSON 帧编解码（B9）。
//!
//! 每条消息为一行 JSON；空行在解析时被拒绝，由调用方决定如何处理。
//! 单条消息大小上限由调用方校验（B13 未定数值）。

// 仅需序列化与反序列化 trait，不依赖具体消息类型。
use serde::Serialize;
use serde::de::DeserializeOwned;

/// 序列化为一行 JSON 并以 `\n` 结尾。
pub fn encode_line<T: Serialize>(message: &T) -> Result<String, serde_json::Error> {
    // 先序列化成紧凑 JSON 字符串。
    let mut line = serde_json::to_string(message)?;
    // 追加换行符，形成 NDJSON 的一帧。
    line.push('\n');
    // 返回完整帧。
    Ok(line)
}

/// 解析一行 JSON（允许末尾带 `\n` 或 `\r\n`）。
pub fn decode_line<T: DeserializeOwned>(line: &str) -> Result<T, serde_json::Error> {
    // 去掉行尾换行符后再解析，避免空行误判。
    serde_json::from_str(line.trim_end_matches(['\r', '\n']))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_one_line_and_round_trips() {
        // 准备一个简单 JSON 值作为消息。
        let value = serde_json::json!({ "ok": true });
        // 编码为单行帧。
        let line = encode_line(&value).unwrap();
        // 帧必须以换行结尾。
        assert!(line.ends_with('\n'));
        // 帧内只能包含一个换行符。
        assert_eq!(line.matches('\n').count(), 1);

        // 解码后应与原值一致。
        let decoded: serde_json::Value = decode_line(&line).unwrap();
        // 校验往返结果。
        assert_eq!(decoded, value);
    }
}
