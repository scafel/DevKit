//! 帮助文档的 Markdown 预览渲染。
//!
//! 所属层：GUI 展示层的排版工具，只把文本转换为界面块。
//! 关键约束：只做展示所需的轻量转换（标题、段落、列表、引用、表格与代码块），
//! 不引入额外依赖，也不生成 HTML。

// 引入界面预定义的内容块类型。
use crate::HelpBlock;

/// 把 Markdown 文本转换为界面块。
pub fn render(text: &str) -> Vec<HelpBlock> {
    // 收集最终输出的块序列。
    let mut blocks = Vec::new();
    // 按行流式处理，peekable 便于判断后续行是否属于当前块。
    let mut lines = text.lines().peekable();
    // 逐行解析直至文本结束。
    while let Some(line) = lines.next() {
        // 去掉行尾空白，避免影响空行判断。
        let line = line.trim_end();
        // 代码块：围栏内的内容原样保留，用等宽字体展示。
        if line.trim_start().starts_with("```") {
            // 收集围栏之间的原始行。
            let mut code = Vec::new();
            // 读到下一个围栏为止。
            for next in lines.by_ref() {
                // 遇到结束围栏即停止。
                if next.trim_start().starts_with("```") {
                    // 结束代码块收集。
                    break;
                }
                // 保留代码行原文。
                code.push(next.to_owned());
            }
            // 非空代码块才输出，避免多余空块。
            if !code.is_empty() {
                // 用换行拼接并以等宽块输出。
                blocks.push(block(code.join("\n"), 0, true));
            }
            // 代码块处理完毕，进入下一行。
            continue;
        }
        // 去掉行首缩进，后续按块级语法判断。
        let content = line.trim_start();
        // 空行只起分隔作用，不生成块。
        if content.trim().is_empty() {
            // 跳过空行。
            continue;
        }
        // 标题行：按 # 数量决定层级。
        if let Some((level, title)) = heading(content) {
            // 输出标题块。
            blocks.push(block(title, level, false));
            // 标题处理完毕，进入下一行。
            continue;
        }
        // 表格：连续的行合并为一个等宽块，保留列对齐。
        if content.starts_with('|') {
            // 首行作为表格第一行。
            let mut table = vec![table_row(content)];
            // 继续吸收后续以竖线开头的行。
            while let Some(next) = lines.peek() {
                // 遇到非表格行就结束。
                if !next.trim_start().starts_with('|') {
                    // 退出表格收集。
                    break;
                }
                // 取走该行并转成对齐文本。
                table.push(table_row(lines.next().unwrap_or_default()));
            }
            // 整个表格作为一个等宽块输出。
            blocks.push(block(table.join("\n"), 0, true));
            // 表格处理完毕，进入下一行。
            continue;
        }
        // 无序列表项：统一换成圆点前缀。
        if let Some(rest) = content
            .strip_prefix("- ")
            .or_else(|| content.strip_prefix("* "))
        {
            // 输出带圆点的列表块。
            blocks.push(block(format!("• {}", clean_inline(rest)), 0, false));
            // 列表项处理完毕，进入下一行。
            continue;
        }
        // 引用行：用竖线符号示意。
        if let Some(rest) = content.strip_prefix("> ") {
            // 输出引用块。
            blocks.push(block(format!("│ {}", clean_inline(rest)), 0, false));
            // 引用处理完毕，进入下一行。
            continue;
        }
        // 分隔线：输出一条横线符号。
        if is_rule(content) {
            // 输出分隔线块。
            blocks.push(block("────────────────────────".to_owned(), 0, false));
            // 分隔线处理完毕，进入下一行。
            continue;
        }
        // 有序列表项：保留数字编号原样展示。
        if is_numbered(content) {
            // 输出有序列表块。
            blocks.push(block(clean_inline(content), 0, false));
            // 有序项处理完毕，进入下一行。
            continue;
        }
        // 段落：合并连续的非空行，遇到块级语法时结束。
        let mut paragraph = vec![content.to_owned()];
        // 继续吸收属于同一段的后续行。
        while let Some(next) = lines.peek() {
            // 预读下一行并去除两端空白。
            let next = next.trim();
            // 空行或新的块级语法表示段落结束。
            if next.is_empty() || starts_block(next) {
                // 结束段落合并。
                break;
            }
            // 把该行拼入段落。
            paragraph.push(next.to_owned());
            // 消费已读取的行。
            lines.next();
        }
        // 用空格拼接段落并去掉行内标记后输出。
        blocks.push(block(clean_inline(&paragraph.join(" ")), 0, false));
    }
    // 返回全部解析结果。
    blocks
}

// 构造一个界面内容块。
fn block(text: String, level: usize, mono: bool) -> HelpBlock {
    // 按渲染结果填充文本、层级与等宽标记。
    HelpBlock {
        text: text.into(),
        level: level as i32,
        mono,
    }
}

// 解析标题行，返回层级与标题文本；非标题返回 None。
fn heading(text: &str) -> Option<(usize, String)> {
    // 统计行首连续的 # 数量作为层级。
    let hashes = text
        .chars()
        .take_while(|character| *character == '#')
        .count();
    // 无 # 或超过三级都不视为标题。
    if hashes == 0 || hashes > 3 {
        // 交回调用方按普通内容处理。
        return None;
    }
    // 去掉 # 前缀并去除两端空白。
    let title = text[hashes..].trim();
    // 空标题不生成标题块。
    if title.is_empty() {
        // 视为非标题。
        return None;
    }
    // 返回层级与清理后的标题文本。
    Some((hashes, clean_inline(title)))
}

// 判断一行是否开启新的块级语法，用于结束段落合并。
fn starts_block(text: &str) -> bool {
    // 任一常见块级前缀都代表段落结束。
    text.starts_with('#')
        || text.starts_with("```")
        || text.starts_with('|')
        || text.starts_with("- ")
        || text.starts_with("* ")
        || text.starts_with("> ")
        || is_numbered(text)
}

// 判断是否为“数字. ”形式的有序列表项。
fn is_numbered(text: &str) -> bool {
    // 统计开头的数字位数。
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    // 必须有数字且紧跟“. ”才算有序项。
    digits > 0 && text[digits..].starts_with(". ")
}

// 判断是否为至少三个连字符组成的分隔线。
fn is_rule(text: &str) -> bool {
    // 整行都是连字符且长度不少于三个。
    text.trim().chars().all(|character| character == '-') && text.trim().chars().count() >= 3
}

// 把一行表格转换为按空格对齐的纯文本。
fn table_row(text: &str) -> String {
    // 去掉首尾竖线后按列切分，用空格重新对齐。
    text.trim()
        .trim_matches('|')
        .split('|')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("    ")
}

/// 去除行内标记：`**`、`__`、反引号与链接语法，只保留可读文本。
fn clean_inline(text: &str) -> String {
    // 累积已处理的文本。
    let mut result = String::new();
    // 记录尚未扫描的剩余片段。
    let mut rest = text;
    // 逐段处理链接语法 [文本](地址)。
    while let Some(start) = rest.find('[') {
        // 查找 "](" 以确认确实是链接。
        let Some(close) = rest[start..].find("](") else {
            // 不是完整链接，停止处理。
            break;
        };
        // 取链接地址之后的片段。
        let after = &rest[start + close + 2..];
        // 查找地址结束的右括号。
        let Some(end) = after.find(')') else {
            // 地址不完整，停止处理。
            break;
        };
        // 保留链接之前的普通文本。
        result.push_str(&rest[..start]);
        // 只保留链接显示文本，丢弃地址。
        result.push_str(&rest[start + 1..start + close]);
        // 指针移到链接之后。
        rest = &after[end + 1..];
    }
    // 追加剩余未处理文本。
    result.push_str(rest);
    // 去掉行内强调与反引号标记。
    result.replace("**", "").replace("__", "").replace('`', "")
}

// 渲染逻辑的单元测试。
#[cfg(test)]
mod tests {
    // 复用父模块的渲染函数。
    use super::*;

    // 验证标题与无序列表能正确拆分。
    #[test]
    fn renders_headings_and_bullets() {
        // 渲染包含标题与列表的示例文本。
        let blocks = render("# 标题\n\n- 第一项\n- 第二项");
        // 应得到标题加两个列表项共三块。
        assert_eq!(blocks.len(), 3);
        // 标题层级应为一级。
        assert_eq!(blocks[0].level, 1);
        // 标题文本不应带 # 前缀。
        assert_eq!(blocks[0].text.as_str(), "标题");
        // 列表项应带圆点前缀。
        assert_eq!(blocks[1].text.as_str(), "• 第一项");
    }

    // 验证代码围栏内的内容保持原样。
    #[test]
    fn keeps_code_fences_verbatim() {
        // 渲染带代码块的示例文本。
        let blocks = render("示例：\n\n```toml\nid = \"php\"\n```");
        // 段落与代码块各一块。
        assert_eq!(blocks.len(), 2);
        // 代码块应标记为等宽。
        assert!(blocks[1].mono);
        // 代码内容应原样保留。
        assert_eq!(blocks[1].text.as_str(), "id = \"php\"");
    }

    // 验证行内标记与链接会被清理。
    #[test]
    fn strips_inline_markup_and_links() {
        // 渲染包含反引号与链接的文本。
        let blocks = render("字段 `bin_path` 见 [文档](https://example.com)。");
        // 反引号与链接地址都应被移除。
        assert_eq!(blocks[0].text.as_str(), "字段 bin_path 见 文档。");
    }

    // 验证表格会合并为单个等宽块。
    #[test]
    fn renders_tables_as_mono_blocks() {
        // 渲染一个两列三行的表格。
        let blocks = render("| 字段 | 说明 |\n| --- | --- |\n| id | 包 ID |");
        // 整个表格只输出一块。
        assert_eq!(blocks.len(), 1);
        // 表格块应使用等宽字体。
        assert!(blocks[0].mono);
        // 合并后的文本应包含表头内容。
        assert!(blocks[0].text.contains("字段"));
    }
}
