//! OpenAI 协议翻译模块
//!
//! 对标 JoyCodeProxy pkg/openai/translate.go
//!
//! 由于 CatPaw 上游后端已经使用 OpenAI 格式（与 JoyCode 类似），
//! OpenAI 请求/响应的翻译主要是：
//! 1. 解析并验证请求字段
//! 2. 注入模型解析结果（未知模型回退到默认）
//! 3. 补全响应中缺失的 id/created/system_fingerprint 等字段
//! 4. 流式 chunk 透传并补全元数据

use crate::config::Config;
use crate::openai::types::*;
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::debug;

/// 将客户端请求翻译为上游请求体
///
/// 对标 JoyCodeProxy openai.TranslateRequest()
/// 根据认证模式自动选择 CatPaw 原生格式或标准 OpenAI 格式。
pub fn translate_request(req: &ChatRequest, config: &Config) -> Value {
    // CatPaw 认证模式：使用 CatPaw 原生请求体格式
    if config.is_catpaw_auth() {
        debug!("[请求翻译] CatPaw 认证模式, 构建 CatPaw 原生请求体");
        return build_catpaw_native_payload(req);
    }

    // 标准模式：使用标准 OpenAI 格式
    debug!("[请求翻译] 标准模式, 构建 OpenAI 格式请求体");
    let resolved_model = config.resolve_model(&req.model);
    let mut body = json!({
        "model": resolved_model,
        "stream": req.stream,
    });

    // 消息列表直接透传
    if !req.messages.is_null() {
        body["messages"] = req.messages.clone();
    }

    // 可选参数
    if let Some(max_tokens) = req.max_tokens {
        if max_tokens > 0 {
            body["max_tokens"] = json!(max_tokens);
        }
    }
    if let Some(temp) = req.temperature {
        body["temperature"] = json!(temp);
    }
    if let Some(top_p) = req.top_p {
        body["top_p"] = json!(top_p);
    }

    // 工具定义直接透传（上游已是 OpenAI 格式）
    if !req.tools.is_null() {
        body["tools"] = req.tools.clone();
    }
    if !req.tool_choice.is_null() {
        body["tool_choice"] = req.tool_choice.clone();
    }
    if !req.stop.is_null() {
        body["stop"] = req.stop.clone();
    }
    // thinking 参数仅对推理模型有效，透传
    if !req.thinking.is_null() {
        body["thinking"] = req.thinking.clone();
    }

    debug!(
        "translated openai request: model={} -> {}, stream={}",
        req.model, resolved_model, req.stream
    );

    body
}

// ============================================================================
// CatPaw 原生格式支持
//
// 对标 catpawai-proxy clean/catpawai-client.js 中的 buildCatPawNativePayload()
// 和 normalizeCatPawMessage() 函数。
//
// CatPaw 后端 /openai/stream 端点不接受标准 OpenAI 请求体，
// 需要一种特殊的原生消息格式，包含 triggerMode、userModelTypeCode 等字段。
// ============================================================================

/// 构建 CatPaw 原生请求体
///
/// 对标 CatPaw IDE 扩展中的 buildGptChatRequest() 方法。
///
/// 官方 IDE 客户端通过 userModelTypeCode 选择模型：
/// - 1 = 快速模式
/// - 2 = 精确模式
/// - 其他数字（如 75 = glm-5.2）= 指定具体模型
///
/// 后端根据 userModelTypeCode 的数值决定使用的实际模型。
/// 我们将用户请求的模型名称映射为对应的 modelType 代码，
/// 使后端真正使用用户指定的模型（如 glm-5.2 → 75）。
///
/// 响应处理：translate_stream_chunk 和 translate_response 会优先使用
/// 后端返回的 model 字段（后端实际使用的模型），实现真正的模型透传。
pub fn build_catpaw_native_payload(req: &ChatRequest) -> Value {
    let model = &req.model;
    let model_type_code = resolve_model_type_code(model);

    debug!(
        "build_catpaw_native_payload: model='{}' -> userModelTypeCode={}",
        model, model_type_code
    );

    // CatPaw 后端不支持标准 OpenAI 的 tools 字段。
    // 当请求包含 tools 时，将工具定义注入到 system prompt 中，
    // 让模型用 <tool_call> 标签格式输出工具调用，
    // 然后在响应解析阶段（parse_sse_to_completion / translate_stream_chunk）
    // 将标签转换为标准 OpenAI tool_calls 格式。
    let tools_for_injection = if !req.tools.is_null() {
        req.tools.as_array().cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    let has_tools = !tools_for_injection.is_empty();

    let messages = if has_tools {
        let tools_prompt = crate::tool_call_sim::build_tools_prompt(&tools_for_injection);
        normalize_catpaw_messages_with_tools(&req.messages, &tools_prompt)
    } else {
        normalize_catpaw_messages(&req.messages)
    };

    let mut payload = json!({
        "messages": messages,
        "before": "",
        "selectedCode": "",
        "after": "",
        "language": "",
        "filePath": "",
        "triggerMode": "VSCode.Chat",
        "userModelTypeCode": model_type_code,
        "model": model,
        "gitUrl": "",
        "remoteBranch": "",
        // 抗重复参数：防止模型输出重复内容
        // frequency_penalty > 0 降低已出现 token 的重复概率
        // presence_penalty > 0 鼓励模型讨论新话题
        "frequency_penalty": 0.5,
        "presence_penalty": 0.3,
    });

    // 标记此请求使用了工具调用模拟，供响应解析使用
    if has_tools {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("_tool_call_sim".to_string(), json!(true));
        }
    }

    payload
}

/// 将模型名称映射为 CatPaw 内部 modelType 代码
///
/// CatPaw 后端使用数字 modelType 代码选择模型，而非模型名称字符串。
/// 此函数将用户请求的模型名称（如 "glm-5.2"）映射为对应的代码（如 75）。
///
/// 映射表来源：CatPaw IDE 后端动态下发的模型列表，
/// 此处硬编码当前已知的映射关系，支持大小写不敏感匹配。
///
/// 如果模型名称不在映射表中，回退到 2（精确模式），
/// 由后端根据其默认逻辑选择模型。
fn resolve_model_type_code(model_name: &str) -> u32 {
    // 模型名称 → modelType 代码映射表（大小写不敏感）
    // 来源：CatPaw IDE 后端模型列表 API
    const MODEL_TYPE_MAP: &[(&str, u32)] = &[
        ("deepseek-v3.2", 9),
        ("longcat-flash", 22),
        ("kimi-k2.5", 41),
        ("glm-5", 46),
        ("minimax-m2.5", 48),
        ("minimax-m2.7", 56),
        ("glm-5.1", 59),
        ("glm-5v-turbo", 60),
        ("kimi-k2.6", 62),
        ("glm-5.2", 75),
        ("longcat-2.0", 77),
    ];

    let lower = model_name.to_lowercase();
    for (name, code) in MODEL_TYPE_MAP {
        if *name == lower {
            return *code;
        }
    }

    // 未知的模型名称：回退到 2（精确模式）
    debug!(
        "Unknown model name '{}', falling back to userModelTypeCode=2 (accurate mode)",
        model_name
    );
    2
}

/// 将 OpenAI 消息列表转换为 CatPaw 原生消息格式
///
/// 对标 catpawai-client.js normalizeCatPawMessage()
/// 每条消息被包装为包含 triggerMode、chatSelectContextTagList 等字段的对象。
fn normalize_catpaw_messages(messages: &Value) -> Vec<Value> {
    let msgs = match messages.as_array() {
        Some(arr) => arr,
        None => return vec![],
    };

    msgs.iter()
        .map(|msg| {
            let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            let content = message_content_to_text(msg);

            let mut msg_obj = json!({
                "role": role,
                "content": content,
                "triggerMode": "VSCode.Chat",
                "chatSelectContextTagList": [],
                "attachedCodeChunks": [],
                "attachedDocChunks": [],
                "attachedWebPages": [],
                "extraContextList": [],
            });

            // 保留 assistant 消息中的 tool_calls（结构化工具调用）
            if let Some(tool_calls) = msg.get("tool_calls") {
                if let Some(arr) = tool_calls.as_array() {
                    if !arr.is_empty() {
                        msg_obj["tool_calls"] = tool_calls.clone();
                        // 如果有 tool_calls 但 content 为空，设为 null
                        if content.is_empty() {
                            msg_obj["content"] = Value::Null;
                        }
                    }
                }
            }

            // 保留 tool 角色消息的 tool_call_id（不降级为 user 角色）
            if role == "tool" {
                if let Some(tool_call_id) = msg.get("tool_call_id") {
                    msg_obj["tool_call_id"] = tool_call_id.clone();
                }
            }

            msg_obj
        })
        .collect()
}

/// 将 OpenAI 消息列表转换为 CatPaw 原生消息格式（带工具注入）
///
/// 与 `normalize_catpaw_messages` 类似，但额外处理：
/// 1. 将工具定义注入到第一条 system 消息的末尾
/// 2. 将 assistant 消息中的 tool_calls 转换为 <tool_call> 文本格式（模拟回放）
/// 3. 将 tool 角色消息转为 user 角色，标注 tool result
fn normalize_catpaw_messages_with_tools(messages: &Value, tools_prompt: &str) -> Vec<Value> {
    let msgs = match messages.as_array() {
        Some(arr) => arr,
        None => return vec![],
    };

    let mut result = Vec::new();
    let mut tools_injected = false;

    for msg in msgs {
        let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let content = message_content_to_text(msg);

        match role {
            "system" => {
                // 将工具定义注入到第一条 system 消息
                let final_content = if !tools_injected && !tools_prompt.is_empty() {
                    tools_injected = true;
                    format!("{}{}", content, tools_prompt)
                } else {
                    content
                };
                result.push(json!({
                    "role": "system",
                    "content": final_content,
                    "triggerMode": "VSCode.Chat",
                    "chatSelectContextTagList": [],
                    "attachedCodeChunks": [],
                    "attachedDocChunks": [],
                    "attachedWebPages": [],
                    "extraContextList": [],
                }));
            }
            "assistant" => {
                // 将 tool_calls 转换为 <tool_call> 文本格式
                let tool_call_text = tool_calls_to_sim_text(msg);
                let final_content = if !tool_call_text.is_empty() && content.is_empty() {
                    tool_call_text
                } else if !tool_call_text.is_empty() {
                    format!("{}\n{}", content, tool_call_text)
                } else {
                    content
                };
                result.push(json!({
                    "role": "assistant",
                    "content": final_content,
                    "triggerMode": "VSCode.Chat",
                    "chatSelectContextTagList": [],
                    "attachedCodeChunks": [],
                    "attachedDocChunks": [],
                    "attachedWebPages": [],
                    "extraContextList": [],
                }));
            }
            "tool" => {
                // tool 角色消息转为 user，标注 tool result
                let tool_call_id = msg
                    .get("tool_call_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let prefix = if tool_call_id.is_empty() {
                    "Tool result:".to_string()
                } else {
                    format!("Tool result for {}:", tool_call_id)
                };
                result.push(json!({
                    "role": "user",
                    "content": format!("{}\n{}", prefix, content),
                    "triggerMode": "VSCode.Chat",
                    "chatSelectContextTagList": [],
                    "attachedCodeChunks": [],
                    "attachedDocChunks": [],
                    "attachedWebPages": [],
                    "extraContextList": [],
                }));
            }
            _ => {
                result.push(json!({
                    "role": role,
                    "content": content,
                    "triggerMode": "VSCode.Chat",
                    "chatSelectContextTagList": [],
                    "attachedCodeChunks": [],
                    "attachedDocChunks": [],
                    "attachedWebPages": [],
                    "extraContextList": [],
                }));
            }
        }
    }

    // 如果没有 system 消息，创建一条包含工具定义的 system 消息
    if !tools_injected && !tools_prompt.is_empty() {
        result.insert(0, json!({
            "role": "system",
            "content": tools_prompt.trim(),
            "triggerMode": "VSCode.Chat",
            "chatSelectContextTagList": [],
            "attachedCodeChunks": [],
            "attachedDocChunks": [],
            "attachedWebPages": [],
            "extraContextList": [],
        }));
    }

    result
}

/// 将 assistant 消息中的 tool_calls 转换为 <tool_call> 模拟文本格式
///
/// 这样多轮对话中的历史 tool_calls 能被模型正确理解。
fn tool_calls_to_sim_text(msg: &Value) -> String {
    let tool_calls = match msg.get("tool_calls").and_then(|v| v.as_array()) {
        Some(arr) if !arr.is_empty() => arr,
        _ => return String::new(),
    };

    tool_calls
        .iter()
        .filter_map(|call| {
            let func = call.get("function").unwrap_or(call);
            let name = func
                .get("name")
                .and_then(|v| v.as_str())
                .or_else(|| call.get("name").and_then(|v| v.as_str()))
                .unwrap_or("unknown");
            let args = func
                .get("arguments")
                .and_then(|v| v.as_str())
                .or_else(|| call.get("arguments").and_then(|v| v.as_str()))
                .unwrap_or("{}");

            // 尝试解析 arguments 为 JSON 对象，重新序列化以确保格式一致
            let args_obj: Value = serde_json::from_str(args).unwrap_or(json!({}));
            let tool_json = json!({"name": name, "arguments": args_obj});
            Some(format!(
                "<tool_call>\n{}\n</tool_call>",
                serde_json::to_string_pretty(&tool_json).unwrap_or_else(|_| name.to_string())
            ))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 将消息 content 字段提取为纯文本
///
/// 对标 catpawai-client.js messageContentToText()
fn message_content_to_text(msg: &Value) -> String {
    let content = msg.get("content");
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            arr.iter()
                .filter_map(|part| {
                    if let Some(s) = part.as_str() {
                        Some(s.to_string())
                    } else if part.get("type").and_then(|v| v.as_str()) == Some("text") {
                        part.get("text").and_then(|v| v.as_str()).map(String::from)
                    } else {
                        None
                    }
                })
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        }
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// 将 tool_calls 转换为文本描述
///
/// 对标 catpawai-client.js toolCallsToText()
#[allow(dead_code)]
fn tool_calls_to_text(msg: &Value) -> String {
    let tool_calls = match msg.get("tool_calls").and_then(|v| v.as_array()) {
        Some(arr) if !arr.is_empty() => arr,
        _ => return String::new(),
    };

    tool_calls
        .iter()
        .map(|call| {
            let name = call
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(|v| v.as_str())
                .or_else(|| call.get("name").and_then(|v| v.as_str()))
                .unwrap_or("tool");
            let args = call
                .get("function")
                .and_then(|f| f.get("arguments"))
                .and_then(|v| v.as_str())
                .or_else(|| call.get("arguments").and_then(|v| v.as_str()))
                .unwrap_or("{}");
            format!("Tool call requested: {} {}", name, args)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 将上游响应翻译为 OpenAI 格式
///
/// 对标 JoyCodeProxy openai.TranslateResponse()
/// 补全 id/created/object/system_fingerprint 等字段。
/// 同时处理 CatPaw 原生 SSE 响应格式（非标准 OpenAI JSON）。
///
/// model 参数作为回退值：优先使用后端返回的 model 字段，
/// 如果后端未返回 model 则使用 model 参数（用户请求的模型名）。
pub fn translate_response(upstream_resp: &Value, model: &str) -> ChatResponse {
    let id = format!("chatcmpl-{}", short_id());
    let created = current_timestamp();

    // 处理 CatPaw 原生响应：可能是 { code: 0, data: { ... } } 包装
    let resp = if let Some(data) = upstream_resp.get("data") {
        debug!("[响应翻译] 检测到 CatPaw 包装格式 {{ code, data }}, 解包 data 字段");
        data
    } else {
        upstream_resp
    };

    // 优先使用后端返回的 model 字段（后端实际使用的模型），
    // 如果后端没有返回 model 或返回空字符串，则回退到用户请求的模型名
    let effective_model = resp
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(model);

    debug!(
        "[响应翻译] 上游 model={:?}, 回退 model={}, 最终使用 model={}",
        resp.get("model").and_then(|v| v.as_str()),
        model,
        effective_model
    );

    ChatResponse {
        id,
        object: "chat.completion".to_string(),
        created,
        model: effective_model.to_string(),
        choices: resp
            .get("choices")
            .cloned()
            .unwrap_or(json!([])),
        usage: resp.get("usage").cloned(),
        system_fingerprint: format!("fp_{}", short_id()),
    }
}

/// 将上游模型列表翻译为 OpenAI /v1/models 格式
///
/// 对标 JoyCodeProxy openai.TranslateModels()
pub fn translate_models(
    models: &[crate::upstream::client::ModelInfo],
) -> ModelsResponse {
    let data = models
        .iter()
        .map(|m| {
            let id = if !m.model_id.is_empty() {
                m.model_id.clone()
            } else {
                m.label.clone()
            };
            ModelEntry {
                id,
                object: "model".to_string(),
                created: 1700000000,
                owned_by: "catpaw".to_string(),
            }
        })
        .collect();

    ModelsResponse {
        object: "list".to_string(),
        data,
    }
}

/// 流式响应增量提取器
///
/// CatPaw 后端的 SSE 响应中，content 字段是**累积内容**（包含之前所有文本），
/// 而非增量内容。OpenAI/Anthropic 格式期望 delta（仅新增的文本）。
///
/// 对标 CatPaw IDE 扩展中的增量提取逻辑：
/// ```js
/// let A = ""; // 上一次的累积内容
/// let E = k.slice(A.length); // 提取增量
/// ```
///
/// 此结构体跟踪上一次的累积内容长度，用于提取增量。
pub struct StreamDeltaTracker {
    /// 上一次累积内容的字节长度
    last_content_len: usize,
}

impl StreamDeltaTracker {
    pub fn new() -> Self {
        Self { last_content_len: 0 }
    }

    /// 从累积内容中提取增量
    ///
    /// 如果当前内容比之前的长，返回新增部分。
    /// 如果当前内容比之前的短（可能是新消息或重置），返回完整内容。
    pub fn extract_delta(&mut self, cumulative_content: &str) -> String {
        if cumulative_content.len() >= self.last_content_len {
            let delta = &cumulative_content[self.last_content_len..];
            self.last_content_len = cumulative_content.len();
            delta.to_string()
        } else {
            // 内容比之前短，可能是新消息或重置
            self.last_content_len = cumulative_content.len();
            cumulative_content.to_string()
        }
    }
}

/// 翻译流式 SSE chunk
///
/// 对标 JoyCodeProxy openai.TranslateStreamChunk()
/// 补全 id/model/object 字段并返回完整的 SSE data 行。
///
/// 同时处理 CatPaw 原生 SSE 格式：
/// - { content: "...", lastOne: false }  ← content 是累积内容，需提取增量
/// - { content: "[DONE]", lastOne: true }
/// - { choices: [{ delta: { content: "..." } }], ... } (标准 OpenAI 兼容，content 已是增量)
///
/// model 参数作为回退值：优先使用后端返回的 model 字段，
/// 如果后端未返回 model 则使用 model 参数（用户请求的模型名）。
///
/// tracker 用于将 CatPaw 原生格式的累积内容转换为增量 delta。
#[allow(dead_code)]
pub fn translate_stream_chunk(
    data: &str,
    model: &str,
    chunk_id: &str,
    tracker: &mut StreamDeltaTracker,
) -> String {
    if data == "[DONE]" {
        debug!("[流翻译] data=[DONE], 返回结束标记");
        return "data: [DONE]\n\n".to_string();
    }

    // 尝试解析 JSON chunk
    let chunk: Value = match serde_json::from_str(data) {
        Ok(v) => v,
        Err(_) => {
            // 无法解析的行原样返回
            debug!("[流翻译] JSON 解析失败, 原样返回: {}", &data[..data.len().min(200)]);
            return format!("data: {}\n\n", data);
        }
    };

    // 优先使用后端返回的 model 字段（后端实际使用的模型），
    // 如果后端没有返回 model 或返回空字符串，则回退到用户请求的模型名
    let effective_model = chunk
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(model)
        .to_string();

    // CatPaw 原生格式：检查 lastOne + content
    let last_one = chunk.get("lastOne").and_then(|v| v.as_bool()).unwrap_or(false);
    let catpaw_content = chunk.get("content").and_then(|v| v.as_str());

    if last_one && catpaw_content == Some("[DONE]") {
        debug!("[流翻译] lastOne=true + content=[DONE], 返回结束标记");
        return "data: [DONE]\n\n".to_string();
    }

    // 如果有 CatPaw 原生 content 字段，构建标准 OpenAI chunk
    // 注意：CatPaw 的 content 是**累积内容**，需要用 tracker 提取增量
    if let Some(content) = catpaw_content {
        if content == "[DONE]" {
            debug!("[流翻译] content=[DONE], 返回结束标记");
            return "data: [DONE]\n\n".to_string();
        }

        // 从累积内容中提取增量
        let delta_content = tracker.extract_delta(content);

        // 检查 CatPaw 原生格式和标准格式中的 tool_calls
        let native_tool_calls = chunk
            .get("toolCalls")
            .or_else(|| chunk.get("tool_calls"))
            .filter(|v| v.is_array())
            .cloned();
        let std_tool_calls = chunk
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("delta"))
            .and_then(|d| d.get("tool_calls"))
            .filter(|v| v.is_array())
            .cloned();
        let tool_calls = native_tool_calls.or(std_tool_calls);
        let has_tool_calls = tool_calls.is_some();

        debug!(
            "[流翻译] CatPaw原生格式: 累积内容长度={}, 增量长度={}, lastOne={}, model={}, has_tool_calls={}",
            content.len(),
            delta_content.len(),
            last_one,
            effective_model,
            has_tool_calls
        );

        let finish_reason: Value = if last_one {
            let reason = if has_tool_calls {
                "tool_calls".to_string()
            } else {
                chunk
                    .get("finishReason")
                    .and_then(|v| v.as_str())
                    .or_else(|| {
                        chunk
                            .get("choices")
                            .and_then(|c| c.get(0))
                            .and_then(|c| c.get("finishReason"))
                            .and_then(|v| v.as_str())
                    })
                    .or_else(|| {
                        chunk
                            .get("choices")
                            .and_then(|c| c.get(0))
                            .and_then(|c| c.get("finish_reason"))
                            .and_then(|v| v.as_str())
                    })
                    .unwrap_or("stop")
                    .to_string()
            };
            json!(reason)
        } else {
            Value::Null
        };

        let created = chunk
            .get("created")
            .and_then(|v| v.as_i64())
            .unwrap_or_else(current_timestamp);

        // 构建 delta：包含文本增量和可能的 tool_calls
        let mut delta = json!({});
        if !delta_content.is_empty() {
            delta["content"] = json!(delta_content);
        }
        if let Some(tc) = &tool_calls {
            delta["tool_calls"] = tc.clone();
        }

        let mut choices = json!([{
            "index": 0,
            "delta": delta,
        }]);
        if last_one {
            choices[0]["finish_reason"] = finish_reason.clone();
        }

        let translated = json!({
            "id": chunk.get("id").and_then(|v| v.as_str()).unwrap_or(chunk_id),
            "object": "chat.completion.chunk",
            "created": created,
            // 透传后端返回的实际模型名称
            "model": effective_model,
            "choices": choices,
        });

        if let Some(usage) = chunk.get("usage") {
            let mut with_usage = translated.clone();
            with_usage["usage"] = usage.clone();
            return format!("data: {}\n\n", with_usage);
        }

        return format!("data: {}\n\n", translated);
    }

    // 标准兼容格式：补全缺失字段，但不覆盖后端返回的 model
    let mut chunk = chunk;
    if chunk.get("id").is_none() {
        chunk["id"] = json!(chunk_id);
    }
    // 仅在后端未返回 model 时才使用回退值
    if chunk.get("model").is_none() {
        chunk["model"] = json!(effective_model);
    }
    chunk["object"] = json!("chat.completion.chunk");

    format!("data: {}\n\n", chunk)
}

/// 生成短 ID（用于 chatcmpl-xxx 和 fp_xxx）
fn short_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}", nanos % 1_000_000_000_000)
}

/// 生成短 ID（pub 版本，供 handler 调用）
pub fn short_id_internal() -> String {
    short_id()
}

/// 获取当前 Unix 时间戳
pub fn current_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
