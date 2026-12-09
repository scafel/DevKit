//! 版本号自然比较：数字段按数值、其余按字典序（`1.10.0` > `1.9.0`）。
//!
//! 所属层：core 领域工具，供持久化层排序与 Agent 扫描共用；
//! SQLite 的文本排序是字典序，语义版本比较必须在本层完成。

// 标准库比较结果类型。
use std::cmp::Ordering;

/// 比较两个版本号字符串：按非字母数字字符切段，数字段比数值、其余比字典序；
/// 前缀相同时段数多者视为更大。
pub fn compare(left: &str, right: &str) -> Ordering {
    // 按非字母数字字符切分并过滤空段，转自有片段避免借用生命周期问题。
    let segments = |text: &str| {
        text.split(|character: char| !character.is_ascii_alphanumeric())
            .filter(|segment| !segment.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    // 分别切分两侧版本串。
    let left = segments(left);
    let right = segments(right);
    // 逐段比较，遇到差异立即返回结果。
    for (left_segment, right_segment) in left.iter().zip(right.iter()) {
        // 两侧都能解析为数字时按数值比较，否则按字典序。
        let ordering = match (left_segment.parse::<u64>(), right_segment.parse::<u64>()) {
            (Ok(left_number), Ok(right_number)) => left_number.cmp(&right_number),
            _ => left_segment.cmp(right_segment),
        };
        // 该段存在差异即确定整体顺序。
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    // 前缀相同时段数更多者视为更大。
    left.len().cmp(&right.len())
}

#[cfg(test)]
mod tests {
    use super::compare;
    use std::cmp::Ordering;

    // 数字段按数值比较：10 > 9，而不是字典序的 1 < 9。
    #[test]
    fn numeric_segments_compare_by_value() {
        assert_eq!(compare("1.10.0", "1.9.0"), Ordering::Greater);
        assert_eq!(compare("17.0.2", "17.0.2"), Ordering::Equal);
        assert_eq!(compare("2.0.0", "10.0.0"), Ordering::Less);
    }

    // 非数字段按字典序比较。
    #[test]
    fn textual_segments_compare_lexicographically() {
        assert_eq!(compare("1.0.0-beta", "1.0.0-alpha"), Ordering::Greater);
        assert_eq!(compare("1.0.0-rc1", "1.0.0-rc2"), Ordering::Less);
        assert_eq!(compare("1.0.0-beta", "1.0.0-beta"), Ordering::Equal);
    }

    // 前缀相同时段数多者视为更大（1.0 < 1.0.0）。
    #[test]
    fn longer_segment_list_wins() {
        assert_eq!(compare("1.0", "1.0.0"), Ordering::Less);
        assert_eq!(compare("1.0.1", "1.0"), Ordering::Greater);
    }
}
