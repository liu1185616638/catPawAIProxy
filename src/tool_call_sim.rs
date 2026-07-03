//! 工具调用模拟模块
//!
//! CatPaw 后端 `/api/gpt/openai/stream` 不支持标准 OpenAI 的 `tools` 字段。
//! 此模块通过"提示词注入"模拟函数调用：
//!
//! 1. 将工具定义注入到 system prompt 中
//! 2. 指示模型用 XML 标签格式输出工具调用
//! 3. 在响应中解析这些标签并转换为标准 OpenAI `tool_calls` 格式
//!
//! ## 模型输出格式
//!
//! 模型可以输出文本和工具调用的混合：
//! ```text
//! 我先看一下这个文件。
//! <tool_call>
//! {"name": "Read", "arguments": {"file_path": "/path/to/file"}}
//! </tool_call>
//! ```
//!
//! 同时兼容 `<tool_use>` 标签（某些模型偏好此格式）：
//! ```text
//! <tool_use>
//! <name>get_weather</name>
//! <arguments>{"location": "Beijing"}</arguments>
//! </tool_use>
//! ```
//!
//! 解析后，标签前的文本作为 `content`，
//! 标签内的内容转换为 `tool_calls` 数组，`finish_reason` 设为 `"tool_calls"`。

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Value};
use tracing::{debug, warn};

// ============================================================================
// 支持的标签格式
//
// 优先使用 <tool_call>（JSON 内容），同时兼容 <tool_use>（XML 或 JSON 内容）。
// 这样可以覆盖不同模型的输出习惯：
// - OpenAI 风格模型倾向于输出 <tool_call>{"name":...,"arguments":...}</tool_call>
// - Anthropic 风格模型倾向于输出 <tool_use><name>...</name><arguments>...</arguments></tool_use>
// ============================================================================

/// 所有支持的工具调用标签名（按优先级排序）
const SUPPORTED_TAGS: &[&str] = &["tool_call", "tool_use"];

/// 工具调用标签的正则（预编译，避免每次调用都重新编译）
///
/// 为每种标签编译独立的正则（Rust regex crate 不支持反向引用）。
/// 使用 `(?s)` 开启 dotall 模式使 `.` 匹配换行符。
static TOOL_CALL_REGEXES: Lazy<Vec<Regex>> = Lazy::new(|| {
    SUPPORTED_TAGS
        .iter()
        .map(|tag| {
            let pattern = format!(r"(?s)<{}>\s*(.*?)\s*</{}>", tag, tag);
            Regex::new(&pattern)
                .unwrap_or_else(|e| panic!("Failed to compile <{}> regex: {}", tag, e))
        })
        .collect()
});

/// XML 子元素解析用的正则（预编译）
static XML_NAME_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?s)<name>\s*(.*?)\s*</name>").expect("Failed to compile name regex"));
static XML_ARGS_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?s)<arguments>\s*(.*?)\s*</arguments>").expect("Failed to compile arguments regex")
});

/// 构建注入到 system prompt 的工具定义文本
///
/// 将 OpenAI 格式的 tools 数组转换为可读的文本描述，
/// 并指示模型使用 XML 标签格式输出工具调用。
pub fn build_tools_prompt(tools: &[Value]) -> String {
    if tools.is_empty() {
        return String::new();
    }

    let mut prompt = String::new();
    prompt.push_str("\n\n# Tools\n\n");
    prompt.push_str("You have access to the following tools. ");
    prompt.push_str("When you want to use a tool, output the tool call in this exact format:\n\n");
    prompt.push_str("<tool_call>\n");
    prompt.push_str("{\"name\": \"tool_name\", \"arguments\": {\"param\": \"value\"}}\n");
    prompt.push_str("</tool_call>\n\n");
    prompt.push_str("Rules:\n");
    prompt.push_str("- Output the tool call on its own line, surrounded by <tool_call> and </tool_call> tags.\n");
    prompt.push_str("- The JSON inside the tags must be valid JSON with \"name\" and \"arguments\" fields.\n");
    prompt.push_str("- You can output text before the tool call to explain what you're doing.\n");
    prompt.push_str("- You can make multiple tool calls by outputting multiple <tool_call> blocks.\n");
    prompt.push_str("- After a tool call, stop and wait for the tool result before continuing.\n\n");
    prompt.push_str("Available tools:\n\n");

    for (i, tool) in tools.iter().enumerate() {
        let func = tool.get("function").unwrap_or(tool);
        let name = func
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let description = func
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let params = func
            .get("parameters")
            .or_else(|| func.get("input_schema"))
            .unwrap_or(&Value::Null);

        prompt.push_str(&format!("{}. **{}**: {}\n", i + 1, name, description));

        // 输出参数 schema
        if let Some(props) = params.get("properties").and_then(|p| p.as_object()) {
            let required = params
                .get("required")
                .and_then(|r| r.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect::<std::collections::HashSet<_>>()
                })
                .unwrap_or_default();

            prompt.push_str("   Parameters:\n");
            for (pname, pschema) in props {
                let ptype = pschema
                    .get("type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("any");
                let pdesc = pschema
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let req_marker = if required.contains(pname.as_str()) {
                    " (required)"
                } else {
                    ""
                };
                prompt.push_str(&format!(
                    "   - {} ({}){}: {}\n",
                    pname, ptype, req_marker, pdesc
                ));
            }
        }
        prompt.push('\n');
    }

    prompt
}

/// 解析结果：从模型文本中提取的工具调用
#[derive(Debug, Clone)]
pub struct ParsedToolCalls {
    /// 标签前的文本内容（可能为空）
    pub text_before: String,
    /// 提取出的工具调用列表
    pub tool_calls: Vec<Value>,
}

/// 从模型输出文本中解析工具调用
///
/// 查找 `<tool_call>...</tool_call>` 或 `<tool_use>...</tool_use>` 标签对，
/// 提取其中的内容作为工具调用。
///
/// 标签内的内容支持两种格式：
/// 1. **JSON 格式**（优先）：`{"name": "foo", "arguments": {...}}`
/// 2. **XML 子元素格式**（兜底）：`<name>foo</name><arguments>{...}</arguments>`
///
/// 标签前的文本作为 `text_before` 返回。
/// 如果没有找到工具调用，返回 `None`。
pub fn parse_tool_calls(content: &str) -> Option<ParsedToolCalls> {
    // 快速路径：如果不含任何已知标签的起始标记，直接返回 None
    if !SUPPORTED_TAGS.iter().any(|tag| content.contains(&format!("<{}", tag))) {
        return None;
    }

    // 使用预编译的正则匹配所有工具调用块
    // 收集所有匹配（标签名 + 匹配位置 + 内容），按位置排序后处理
    let mut all_matches: Vec<(&str, usize, usize, &str)> = Vec::new();
    for (tag_idx, re) in TOOL_CALL_REGEXES.iter().enumerate() {
        let tag_name = SUPPORTED_TAGS[tag_idx];
        for caps in re.captures_iter(content) {
            let m = caps.get(0).unwrap();
            let inner = caps.get(1).map(|m| m.as_str()).unwrap_or("").trim();
            all_matches.push((tag_name, m.start(), m.end(), inner));
        }
    }
    // 按匹配位置排序，确保多个工具调用按出现顺序处理
    all_matches.sort_by_key(|(_, start, _, _)| *start);

    let mut tool_calls = Vec::new();
    let mut last_end = 0;

    for (tag_name, _start, end, inner) in &all_matches {
        last_end = *end;

        // 解析标签内容：先尝试 JSON，再尝试 XML 子元素
        let parsed = if let Ok(json_val) = serde_json::from_str::<Value>(inner) {
            // JSON 格式：{"name": "...", "arguments": {...}}
            Some(json_val)
        } else {
            // XML 子元素格式：<name>...</name><arguments>...</arguments>
            parse_xml_tool_content(inner, tag_name)
        };

        let parsed = match parsed {
            Some(v) => v,
            None => {
                debug!(
                    "[tool_call_sim] Failed to parse <{}> content (not valid JSON or XML): {}",
                    tag_name,
                    &inner[..inner.len().min(200)]
                );
                continue;
            }
        };

        let name = parsed
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let arguments = parsed.get("arguments").cloned().unwrap_or(json!({}));

        // 生成 tool call ID
        let call_id = format!("call_{}", generate_id());

        // OpenAI 格式中 function.arguments 是 JSON 字符串
        let args_str = if let Some(s) = arguments.as_str() {
            s.to_string()
        } else {
            serde_json::to_string(&arguments).unwrap_or_else(|_| "{}".to_string())
        };

        let tool_call = json!({
            "id": call_id,
            "type": "function",
            "function": {
                "name": name,
                "arguments": args_str
            }
        });

        tool_calls.push(tool_call);
    }

    if tool_calls.is_empty() {
        return None;
    }

    // 提取第一个工具调用标签之前的文本
    let first_tag_pos = SUPPORTED_TAGS
        .iter()
        .filter_map(|tag| content.find(&format!("<{}", tag)))
        .min()
        .unwrap_or(content.len());
    let text_before = content[..first_tag_pos].trim().to_string();

    // 如果最后一个闭合标签后面还有文本，也保留
    let text_after = if last_end < content.len() {
        content[last_end..].trim()
    } else {
        ""
    };

    // 如果标签后有文本，追加到 text_before
    let final_text = if text_after.is_empty() {
        text_before
    } else if text_before.is_empty() {
        text_after.to_string()
    } else {
        format!("{}\n{}", text_before, text_after)
    };

    Some(ParsedToolCalls {
        text_before: final_text,
        tool_calls,
    })
}

/// 从 XML 子元素格式中解析工具调用内容
///
/// 支持格式：
/// ```xml
/// <name>get_weather</name>
/// <arguments>{"location": "Beijing"}</arguments>
/// ```
///
/// 也支持 arguments 为非 JSON 字符串（如纯文本参数），
/// 此时将其包装为 `{"value": "..."}` JSON 对象。
fn parse_xml_tool_content(inner: &str, tag_name: &str) -> Option<Value> {
    let name = XML_NAME_RE
        .captures(inner)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string());

    let args_str = XML_ARGS_RE
        .captures(inner)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_string());

    if name.is_none() && args_str.is_none() {
        warn!(
            "[tool_call_sim] <{}> content has no <name> or <arguments> child elements: {}",
            tag_name,
            &inner[..inner.len().min(200)]
        );
        return None;
    }

    let name = name.unwrap_or_else(|| "unknown".to_string());

    // 尝试将 arguments 解析为 JSON；如果失败，包装为 {"value": "..."}
    let arguments: Value = if let Some(ref args) = args_str {
        if args.is_empty() {
            json!({})
        } else {
            serde_json::from_str(args).unwrap_or_else(|_| json!({ "value": args }))
        }
    } else {
        json!({})
    };

    Some(json!({
        "name": name,
        "arguments": arguments
    }))
}

/// 检测文本是否包含未完成的工具调用标签（用于流式处理）
///
/// 如果文本以 `<tool_call>` 开头但没有对应的 `</tool_call>`，
/// 或者 `<tool_use>` 没有对应的 `</tool_use>`，
/// 说明工具调用还没结束，需要继续缓冲。
#[allow(dead_code)]
pub fn has_incomplete_tool_call(content: &str) -> bool {
    for tag in SUPPORTED_TAGS {
        let open = format!("<{}>", tag);
        let close = format!("</{}>", tag);
        let open_count = content.matches(&open).count();
        let close_count = content.matches(&close).count();
        if open_count > close_count {
            return true;
        }
    }
    false
}

/// 检测文本是否包含工具调用标签的起始（用于流式缓冲判断）
#[allow(dead_code)]
pub fn has_tool_call_marker(content: &str) -> bool {
    SUPPORTED_TAGS
        .iter()
        .any(|tag| content.contains(&format!("<{}", tag)) || content.contains(&format!("</{}", tag)))
}

/// 返回可以安全流式输出的内容长度
///
/// 检测完整和部分的工具调用标签，返回第一个标签出现前的位置。
/// 这样可以防止部分标签（如 `<`, `<t`, `<tool`, `<tool_call`）泄露给前端。
///
/// 检测以下情况：
/// 1. 完整的 `<tool_call>` / `<tool_use>` 标签（带或不带 `>`）
/// 2. 完整或部分的 `</tool_call>` / `</tool_use>` 闭合标签
/// 3. 内容末尾的部分前缀（如内容以 `<to` 结尾）
pub fn safe_stream_len(content: &str) -> usize {
    let mut end = content.len();

    // 1. 检测所有已知标签的起始（<tag_name 或 <tag_name>）
    for tag in SUPPORTED_TAGS {
        let open_prefix = format!("<{}", tag);
        if let Some(pos) = content.find(&open_prefix) {
            end = end.min(pos);
        }

        // 2. 检测所有已知标签的闭合（</tag_name 或 </tag_name>）
        let close_prefix = format!("</{}", tag);
        if let Some(pos) = content.find(&close_prefix) {
            end = end.min(pos);
        }
    }

    // 3. 检测内容末尾是否是某个标签的部分前缀
    //    例如内容以 "<", "<t", "<to", "<tool" 等结尾
    //    逐个标签检查，取最短截断位置
    for tag in SUPPORTED_TAGS {
        let full_tag = format!("<{}>", tag);
        // 从最长前缀开始检查，一旦匹配就截断
        for len in (1..full_tag.len()).rev() {
            if content.ends_with(&full_tag[..len]) {
                end = end.min(content.len() - len);
                break;
            }
        }
    }

    end
}

/// 生成简短 ID
fn generate_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{:016x}", nanos % (1u128 << 64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_json_tool_call() {
        let content = r#"我来调用工具：
<tool_call>
{"name": "get_weather", "arguments": {"location": "Beijing", "unit": "celsius"}}
</tool_call>
请稍等。"#;

        let result = parse_tool_calls(content).expect("Should parse tool call");
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(
            result.tool_calls[0]["function"]["name"],
            "get_weather"
        );
        assert!(result.text_before.contains("我来调用工具"));
    }

    #[test]
    fn test_parse_xml_tool_use() {
        let content = r#"<tool_use>
<name>get_weather</name>
<arguments>{"location": "Beijing", "unit": "celsius"}</arguments>
</tool_use>"#;

        let result = parse_tool_calls(content).expect("Should parse tool_use");
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(
            result.tool_calls[0]["function"]["name"],
            "get_weather"
        );
    }

    #[test]
    fn test_parse_multiple_tool_calls() {
        let content = r#"<tool_call>
{"name": "read_file", "arguments": {"path": "/a"}}
</tool_call>
<tool_call>
{"name": "read_file", "arguments": {"path": "/b"}}
</tool_call>"#;

        let result = parse_tool_calls(content).expect("Should parse tool calls");
        assert_eq!(result.tool_calls.len(), 2);
    }

    #[test]
    fn test_no_tool_call() {
        let content = "This is just a normal response with no tool calls.";
        assert!(parse_tool_calls(content).is_none());
    }

    #[test]
    fn test_safe_stream_len_plain_text() {
        assert_eq!(safe_stream_len("Hello world"), 11);
    }

    #[test]
    fn test_safe_stream_len_with_tool_call() {
        let content = "Hello <tool_call>{\"name\":\"foo\"}</tool_call>";
        let safe = safe_stream_len(content);
        assert_eq!(safe, 6); // "Hello " 的长度
    }

    #[test]
    fn test_safe_stream_len_partial_tag() {
        // 内容以 "<tool" 结尾（部分标签前缀）
        let content = "Some text <tool";
        let safe = safe_stream_len(content);
        assert_eq!(safe, 10); // "Some text " 的长度
    }

    #[test]
    fn test_safe_stream_len_with_tool_use() {
        let content = "Hello <tool_use><name>foo</name></tool_use>";
        let safe = safe_stream_len(content);
        assert_eq!(safe, 6); // "Hello " 的长度
    }

    #[test]
    fn test_xml_arguments_non_json() {
        let content = r#"<tool_use>
<name>search</name>
<arguments>hello world</arguments>
</tool_use>"#;

        let result = parse_tool_calls(content).expect("Should parse");
        assert_eq!(result.tool_calls[0]["function"]["name"], "search");
        // 非JSON参数被包装为 {"value": "..."}
        let args: Value =
            serde_json::from_str(result.tool_calls[0]["function"]["arguments"].as_str().unwrap())
                .unwrap();
        assert_eq!(args["value"], "hello world");
    }
}
