//! Anthropic ↔ OpenAI 格式翻译模块
//!
//! 对标 JoyCodeProxy pkg/anthropic/translate.go
//!
//! 这是整个代理的核心：实现 Anthropic Messages API 格式与 OpenAI Chat Completions
//! 格式之间的双向翻译。
//!
//! ## 请求方向 (Anthropic → OpenAI)
//! - system 字段 → 单独的 system role message
//! - Anthropic content blocks → OpenAI messages:
//!   - {type:"text"} → content 字符串
//!   - {type:"tool_use"} → tool_calls 数组
//!   - {type:"tool_result"} → 独立的 tool role message
//! - Anthropic tools → OpenAI tools: {name, input_schema} → {type:"function", function:{name, parameters}}
//! - Anthropic tool_choice → OpenAI tool_choice: auto→auto, any→required, tool→{type:function,...}
//!
//! ## 响应方向 (OpenAI → Anthropic)
//! - choices[0].message.content → [{type:"text", text:...}]
//! - choices[0].message.tool_calls → [{type:"tool_use", id, name, input}]
//! - finish_reason → stop_reason: tool_calls→tool_use, length→max_tokens, stop→end_turn
//!
//! ## SSE 流翻译 (OpenAI SSE → Anthropic SSE)
//! - 发送 message_start + ping
//! - 文本 delta → content_block_start(text) + content_block_delta(text_delta) + content_block_stop
//! - 工具调用 delta → content_block_start(tool_use) + content_block_delta(input_json_delta) + content_block_stop
//! - finish_reason → message_delta(stop_reason) + message_stop

use crate::anthropic::types::*;
use crate::config::Config;
use crate::openai::translate::StreamDeltaTracker;
use serde_json::{json, Value};
use tracing::debug;

/// 将 Anthropic 请求翻译为 OpenAI 格式请求体
///
/// 对标 JoyCodeProxy anthropic.TranslateRequest()
///
/// 在 CatPaw 认证模式下，使用 CatPaw 原生请求体格式（包含 userModelTypeCode、
/// triggerMode 等字段），使后端能正确识别模型和工具。
pub fn translate_request(req: &MessageRequest, config: &Config) -> Value {
    let model = config.resolve_model(&req.model);
    let messages = build_messages(req);

    // CatPaw 认证模式：使用 CatPaw 原生请求体格式
    if config.is_catpaw_auth() {
        debug!("[Anthropic请求翻译] CatPaw 认证模式, 构建 CatPaw 原生请求体, model={}, messages={}", model, messages.len());
        return build_catpaw_native_from_anthropic(req, &model, &messages, config);
    }

    // 标准模式：使用标准 OpenAI 格式
    debug!("[Anthropic请求翻译] 标准模式, 构建 OpenAI 格式请求体, model={} -> {}, messages={}", req.model, model, messages.len());
    let mut body = json!({
        "model": model,
        "messages": messages,
        "stream": req.stream,
        "max_tokens": req.max_tokens,
    });

    if let Some(temp) = req.temperature {
        body["temperature"] = json!(temp);
    }
    if let Some(top_p) = req.top_p {
        body["top_p"] = json!(top_p);
    }
    if !req.stop_sequences.is_empty() {
        body["stop"] = json!(req.stop_sequences);
    }

    // 工具定义转换
    if !req.tools.is_empty() {
        body["tools"] = json!(convert_tools_to_openai(&req.tools));
    }

    // 工具选择策略转换
    if !req.tool_choice.is_null() {
        if let Some(tc) = convert_tool_choice(&req.tool_choice) {
            body["tool_choice"] = tc;
        }
    }

    debug!(
        "translated anthropic request (standard): model={} -> {}, stream={}, messages={}",
        req.model,
        model,
        req.stream,
        messages.len()
    );

    body
}

/// 在 CatPaw 认证模式下，将 Anthropic 请求转换为 CatPaw 原生请求体格式
///
/// 复用 openai::translate 的 build_catpaw_native_payload 逻辑，
/// 同时保留 tools、tool_choice、max_tokens 等字段。
fn build_catpaw_native_from_anthropic(
    req: &MessageRequest,
    model: &str,
    messages: &[Value],
    _config: &Config,
) -> Value {
    use crate::openai::translate as openai_translate;
    use crate::openai::types::ChatRequest;

    let chat_req = ChatRequest {
        model: model.to_string(),
        messages: json!(messages),
        stream: req.stream,
        max_tokens: Some(req.max_tokens),
        temperature: req.temperature,
        top_p: req.top_p,
        tools: if !req.tools.is_empty() {
            json!(convert_tools_to_openai(&req.tools))
        } else {
            Value::Null
        },
        tool_choice: if !req.tool_choice.is_null() {
            convert_tool_choice(&req.tool_choice).unwrap_or(Value::Null)
        } else {
            Value::Null
        },
        stop: if !req.stop_sequences.is_empty() {
            json!(req.stop_sequences)
        } else {
            Value::Null
        },
        thinking: Value::Null,
    };

    let mut payload = openai_translate::build_catpaw_native_payload(&chat_req);

    // 补充 tools、tool_choice、max_tokens 等字段（CatPaw 原生格式默认不包含这些）
    if !req.tools.is_empty() {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("tools".to_string(), json!(convert_tools_to_openai(&req.tools)));
        }
    }
    if !req.tool_choice.is_null() {
        if let Some(tc) = convert_tool_choice(&req.tool_choice) {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("tool_choice".to_string(), tc);
            }
        }
    }
    if req.max_tokens > 0 {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("max_tokens".to_string(), json!(req.max_tokens));
        }
    }

    debug!(
        "[Anthropic请求翻译] CatPaw 原生格式构建完成: model={}, stream={}, messages={}, tools={}",
        model, req.stream, messages.len(), req.tools.len()
    );

    payload
}

/// 构建消息列表：将 Anthropic 消息转换为 OpenAI 消息格式
///
/// 对标 JoyCodeProxy anthropic.buildMessages()
fn build_messages(req: &MessageRequest) -> Vec<Value> {
    let mut msgs = Vec::new();

    // system 字段转换为 system role message
    if !req.system.is_null() {
        let sys_text = parse_content_text(&req.system);
        if !sys_text.is_empty() {
            msgs.push(json!({"role": "system", "content": sys_text}));
        }
    }

    // 收集所有 assistant 消息中的 tool_use ID，用于过滤孤立的 tool_result
    let mut tool_use_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for m in &req.messages {
        if m.role == "assistant" {
            if let Some(blocks) = m.content.as_array() {
                for block in blocks {
                    if block.get("type").and_then(|t| t.as_str()) == Some("tool_use") {
                        if let Some(id) = block.get("id").and_then(|i| i.as_str()) {
                            tool_use_ids.insert(id.to_string());
                        }
                    }
                }
            }
        }
    }

    // 转换每条消息
    for m in &req.messages {
        let converted = convert_message(&m.role, &m.content, &tool_use_ids);
        for msg in converted {
            msgs.push(msg);
        }
    }

    msgs
}

/// 转换单条消息
///
/// 对标 JoyCodeProxy anthropic.convertMessage()
fn convert_message(
    role: &str,
    content: &Value,
    tool_use_ids: &std::collections::HashSet<String>,
) -> Vec<Value> {
    // 尝试解析为字符串
    if let Some(s) = content.as_str() {
        return vec![json!({"role": role, "content": s})];
    }

    // 尝试解析为 content blocks 数组
    let blocks = match content.as_array() {
        Some(b) => b,
        None => return vec![json!({"role": role, "content": content.to_string()})],
    };

    match role {
        "assistant" => vec![convert_assistant_blocks(blocks)],
        "user" => convert_user_blocks(blocks, tool_use_ids),
        _ => {
            let text = extract_text_from_blocks(blocks);
            vec![json!({"role": role, "content": text})]
        }
    }
}

/// 转换 assistant 消息（可能包含 tool_use blocks）
///
/// 对标 JoyCodeProxy anthropic.convertAssistantBlocks()
fn convert_assistant_blocks(blocks: &[Value]) -> Value {
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();

    for block in blocks {
        let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match block_type {
            "text" => {
                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                    text_parts.push(text.to_string());
                }
            }
            "tool_use" => {
                let name = block.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let id = block
                    .get("id")
                    .and_then(|i| i.as_str())
                    .unwrap_or("")
                    .to_string();
                let id = if id.is_empty() {
                    format!("call_{}", new_id())
                } else {
                    id
                };

                let args = block
                    .get("input")
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| "{}".to_string());

                tool_calls.push(json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": args
                    }
                }));
            }
            _ => {}
        }
    }

    let content = text_parts.join("\n");
    let mut msg = json!({"role": "assistant", "content": content});

    if !tool_calls.is_empty() {
        msg["tool_calls"] = json!(tool_calls);
        if content.is_empty() {
            msg["content"] = Value::Null;
        }
    }

    msg
}

/// 转换 user 消息（可能包含 tool_result blocks）
///
/// 对标 JoyCodeProxy anthropic.convertUserBlocks()
/// tool_result blocks 转换为独立的 "tool" role 消息。
fn convert_user_blocks(
    blocks: &[Value],
    tool_use_ids: &std::collections::HashSet<String>,
) -> Vec<Value> {
    let mut result = Vec::new();
    let mut text_parts = Vec::new();

    for block in blocks {
        let block_type = block.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match block_type {
            "text" => {
                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                    text_parts.push(text.to_string());
                }
            }
            "tool_result" => {
                let tool_use_id = block
                    .get("tool_use_id")
                    .and_then(|i| i.as_str())
                    .unwrap_or("");

                // 跳过孤立的 tool_result（其对应的 tool_use 已被截断移除）
                if !tool_use_id.is_empty() && !tool_use_ids.contains(tool_use_id) {
                    continue;
                }

                let result_text = extract_tool_result_content(
                    block.get("content").unwrap_or(&Value::Null),
                );
                result.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_use_id,
                    "content": result_text
                }));
            }
            _ => {}
        }
    }

    let user_content = text_parts.join("\n");
    let has_user_content = !user_content.is_empty();

    // 如果有用户文本内容在 tool_result 之后，添加为单独的 user message
    if has_user_content && !result.is_empty() {
        result.push(json!({"role": "user", "content": user_content}));
    }

    // 如果没有 tool_result，返回单个 user message
    if result.is_empty() {
        vec![json!({"role": "user", "content": user_content})]
    } else {
        result
    }
}

/// 将 Anthropic 工具定义转换为 OpenAI function calling 格式
///
/// 对标 JoyCodeProxy anthropic.convertToolsToOpenAI()
fn convert_tools_to_openai(tools: &[Tool]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.input_schema
                }
            })
        })
        .collect()
}

/// 将 Anthropic tool_choice 转换为 OpenAI tool_choice
///
/// 对标 JoyCodeProxy anthropic.convertToolChoice()
fn convert_tool_choice(raw: &Value) -> Option<Value> {
    let tc_type = raw.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match tc_type {
        "auto" => Some(json!("auto")),
        "any" => Some(json!("required")),
        "none" => Some(json!("none")),
        "tool" => {
            let name = raw.get("name").and_then(|n| n.as_str()).unwrap_or("");
            if !name.is_empty() {
                Some(json!({
                    "type": "function",
                    "function": {"name": name}
                }))
            } else {
                Some(json!("auto"))
            }
        }
        _ => None,
    }
}

/// 将上游 OpenAI 响应翻译为 Anthropic 格式
///
/// 对标 JoyCodeProxy anthropic.TranslateResponse()
pub fn translate_response(upstream_resp: &Value, req_model: &str) -> MessageResponse {
    let msg_id = format!("msg_{}", new_id());
    let usage = extract_usage(upstream_resp);

    let choices = upstream_resp.get("choices").and_then(|c| c.as_array());
    let (content, stop_reason) = if let Some(choices) = choices {
        if let Some(first) = choices.first() {
            let msg = first.get("message").unwrap_or(&Value::Null);
            let tool_calls = msg.get("tool_calls").and_then(|t| t.as_array());

            if let Some(tool_calls) = tool_calls {
                if !tool_calls.is_empty() {
                    // 工具调用 → tool_use content blocks
                    let mut blocks = Vec::new();
                    for tc in tool_calls {
                        let fn_obj = tc.get("function").unwrap_or(&Value::Null);
                        let name = fn_obj
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or("")
                            .to_string();
                        let args_str = fn_obj
                            .get("arguments")
                            .and_then(|a| a.as_str())
                            .unwrap_or("{}");
                        let id = tc
                            .get("id")
                            .and_then(|i| i.as_str())
                            .unwrap_or("")
                            .to_string();
                        let id = if id.is_empty() {
                            format!("toolu_{}", new_id())
                        } else {
                            id
                        };

                        let input: Value = serde_json::from_str(args_str).unwrap_or(json!({}));

                        blocks.push(ContentBlock {
                            block_type: "tool_use".to_string(),
                            text: String::new(),
                            id,
                            name,
                            input: Some(input),
                        });
                    }
                    (blocks, "tool_use".to_string())
                } else {
                    let text = msg
                        .get("content")
                        .and_then(|c| c.as_str())
                        .unwrap_or("")
                        .to_string();
                    (
                        vec![ContentBlock {
                            block_type: "text".to_string(),
                            text,
                            id: String::new(),
                            name: String::new(),
                            input: None,
                        }],
                        "end_turn".to_string(),
                    )
                }
            } else {
                let text = msg
                    .get("content")
                    .and_then(|c| c.as_str())
                    .unwrap_or("")
                    .to_string();
                (
                    vec![ContentBlock {
                        block_type: "text".to_string(),
                        text,
                        id: String::new(),
                        name: String::new(),
                        input: None,
                    }],
                    "end_turn".to_string(),
                )
            }
        } else {
            (
                vec![ContentBlock {
                    block_type: "text".to_string(),
                    text: String::new(),
                    id: String::new(),
                    name: String::new(),
                    input: None,
                }],
                "end_turn".to_string(),
            )
        }
    } else {
        (
            vec![ContentBlock {
                block_type: "text".to_string(),
                text: String::new(),
                id: String::new(),
                name: String::new(),
                input: None,
            }],
            "end_turn".to_string(),
        )
    };

    MessageResponse {
        id: msg_id,
        resp_type: "message".to_string(),
        role: "assistant".to_string(),
        content,
        model: req_model.to_string(),
        stop_reason: Some(stop_reason),
        stop_sequence: None,
        usage,
    }
}

/// 从上游响应中提取 usage 信息
fn extract_usage(resp: &Value) -> Usage {
    let usage = resp.get("usage").unwrap_or(&Value::Null);
    Usage {
        input_tokens: usage
            .get("prompt_tokens")
            .and_then(|t| t.as_u64())
            .unwrap_or(0),
        output_tokens: usage
            .get("completion_tokens")
            .and_then(|t| t.as_u64())
            .unwrap_or(0),
    }
}

/// 从 content（字符串或 blocks 数组）中提取纯文本
fn parse_content_text(raw: &Value) -> String {
    if let Some(s) = raw.as_str() {
        return s.to_string();
    }
    if let Some(blocks) = raw.as_array() {
        return extract_text_from_blocks(blocks);
    }
    raw.to_string()
}

/// 从 content blocks 数组中提取纯文本
fn extract_text_from_blocks(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter_map(|b| {
            if b.get("type").and_then(|t| t.as_str()) == Some("text") {
                b.get("text").and_then(|t| t.as_str()).map(String::from)
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 从 tool_result 的 content 中提取结果文本
fn extract_tool_result_content(raw: &Value) -> String {
    if let Some(s) = raw.as_str() {
        return s.to_string();
    }
    if let Some(blocks) = raw.as_array() {
        let parts: Vec<String> = blocks
            .iter()
            .filter_map(|b| {
                if b.get("type").and_then(|t| t.as_str()) == Some("text") {
                    b.get("text").and_then(|t| t.as_str()).map(String::from)
                } else {
                    None
                }
            })
            .collect();
        return parts.join("\n");
    }
    raw.to_string()
}

/// 生成随机 hex ID
pub fn new_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{:024x}", nanos)
}

// ===== SSE 流翻译 =====

/// 解析上游 OpenAI SSE data 行
///
/// 对标 JoyCodeProxy anthropic.ParseStreamChunk()
#[derive(Debug, Default)]
pub struct StreamChunk {
    pub content: String,
    pub tool_calls: Vec<StreamToolCall>,
    pub finish_reason: Option<String>,
    pub usage_input: u64,
    pub usage_output: u64,
}

/// 流式工具调用增量
#[derive(Debug, Default, Clone)]
pub struct StreamToolCall {
    pub index: usize,
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// 解析 SSE data 行
///
/// 同时处理两种上游响应格式：
/// 1. CatPaw 原生格式：`{ content: "...", lastOne: false }` — content 是**累积内容**
/// 2. 标准 OpenAI 格式：`{ choices: [{ delta: { content: "..." } }] }` — content 是增量内容
///
/// tracker 用于将 CatPaw 原生格式的累积内容转换为增量 delta。
/// 对于标准 OpenAI 格式，content 已是增量，不需要 tracker 处理。
pub fn parse_stream_chunk(line: &str, tracker: &mut StreamDeltaTracker) -> Option<StreamChunk> {
    let line = line.strip_prefix("data: ").unwrap_or(line).trim();
    if line.is_empty() || line == "[DONE]" {
        return None;
    }

    let chunk: Value = serde_json::from_str(line).ok()?;

    let mut result = StreamChunk::default();

    // 1. 检查 CatPaw 原生格式：top-level content 字段（累积内容）
    let catpaw_content = chunk.get("content").and_then(|v| v.as_str());
    if let Some(content) = catpaw_content {
        if content != "[DONE]" && !content.is_empty() {
            // 从累积内容中提取增量
            result.content = tracker.extract_delta(content);
            debug!(
                "[Anthropic流解析] CatPaw原生: 累积长度={}, 增量长度={}",
                content.len(),
                result.content.len()
            );
        }
    }

    // 检查 CatPaw 原生格式的 finishReason
    if let Some(fr) = chunk.get("finishReason").and_then(|v| v.as_str()) {
        result.finish_reason = Some(fr.to_string());
    }

    // 检查 CatPaw 原生格式的 lastOne（等价于 finish_reason）
    if chunk.get("lastOne").and_then(|v| v.as_bool()).unwrap_or(false) {
        if result.finish_reason.is_none() {
            result.finish_reason = Some("stop".to_string());
        }
    }

    // 2. 检查标准 OpenAI 格式：choices[0].delta.content（增量内容）
    if let Some(choices) = chunk.get("choices").and_then(|c| c.as_array()) {
        if let Some(first) = choices.first() {
            let delta = first.get("delta").unwrap_or(&Value::Null);

            // 如果标准格式有 content 且 CatPaw 原生格式没有，使用标准格式
            if result.content.is_empty() {
                if let Some(content) = delta.get("content").and_then(|c| c.as_str()) {
                    result.content = content.to_string();
                }
            }

            if let Some(tool_calls) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                for tc in tool_calls {
                    let index = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                    let id = tc
                        .get("id")
                        .and_then(|i| i.as_str())
                        .unwrap_or("")
                        .to_string();
                    let function = tc.get("function").unwrap_or(&Value::Null);
                    let name = function
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_string();
                    let arguments = function
                        .get("arguments")
                        .and_then(|a| a.as_str())
                        .unwrap_or("")
                        .to_string();

                    result.tool_calls.push(StreamToolCall {
                        index,
                        id,
                        name,
                        arguments,
                    });
                }
            }

            if let Some(fr) = first.get("finish_reason").and_then(|f| f.as_str()) {
                result.finish_reason = Some(fr.to_string());
            }
        }
    }

    if let Some(usage) = chunk.get("usage") {
        result.usage_input = usage
            .get("prompt_tokens")
            .and_then(|t| t.as_u64())
            .unwrap_or(0);
        result.usage_output = usage
            .get("completion_tokens")
            .and_then(|t| t.as_u64())
            .unwrap_or(0);
    }

    Some(result)
}

/// 将 OpenAI finish_reason 映射为 Anthropic stop_reason
pub fn map_stop_reason(finish_reason: &str) -> &'static str {
    match finish_reason {
        "tool_calls" => "tool_use",
        "length" => "max_tokens",
        "stop" => "end_turn",
        "content_filter" => "end_turn",
        _ => "end_turn",
    }
}

/// 生成 Anthropic 格式的消息 ID
pub fn new_message_id() -> String {
    format!("msg_{}", new_id())
}

/// 生成 Anthropic 格式的工具使用 ID
pub fn new_tool_use_id() -> String {
    format!("toolu_{}", new_id())
}
