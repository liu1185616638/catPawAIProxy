//! OpenAI API 路由处理器
//!
//! 对标 JoyCodeProxy pkg/openai/handler.go + chat.go
//!
//! 实现以下端点：
//! - POST /v1/chat/completions — 聊天补全（流式/非流式）
//! - GET  /v1/models — 模型列表
//! - GET  /health — 健康检查

use crate::error::ProxyError;
use crate::openai::translate::{self, StreamDeltaTracker};
use crate::openai::types::*;
use crate::server::AppState;
use crate::upstream::UpstreamClient;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use axum::Json as AxumJson;
use futures::StreamExt;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::time::Duration;
use tracing::{debug, error, info, warn};

/// POST /v1/chat/completions
///
/// 处理 OpenAI 格式的聊天补全请求。
/// 支持流式（stream=true）和非流式两种模式。
pub async fn handle_chat_completions(
    State(state): State<AppState>,
    _headers: HeaderMap,
    AxumJson(req): AxumJson<Value>,
) -> Result<Response, ProxyError> {
    // ===== 阶段 1: 前端请求入口 =====
    info!(
        "========== [前端请求] POST /v1/chat/completions | model={}, stream={} | 原始请求体:\n{}",
        req.get("model").and_then(|v| v.as_str()).unwrap_or("?"),
        req.get("stream").and_then(|v| v.as_bool()).unwrap_or(false),
        serde_json::to_string_pretty(&req).unwrap_or_else(|_| format!("{:?}", req))
    );

    // 从原始 JSON 中解析请求（保留所有字段）
    let chat_req: ChatRequest = serde_json::from_value(req.clone())
        .map_err(|e| ProxyError::BadRequest(format!("请求体解析失败: {}", e)))?;

    // CatPaw 模式下使用用户请求的原始模型名（build_catpaw_native_payload 会将其放入 model 字段），
    // 标准模式下使用 resolve_model 解析后的模型名。
    // 该 model 作为响应中的回退值：优先使用后端返回的实际 model，后端未返回时才使用此值。
    let model = if state.config.is_catpaw_auth() {
        chat_req.model.clone()
    } else {
        state.config.resolve_model(&chat_req.model)
    };
    let is_stream = chat_req.stream;

    info!(
        "[前端请求] 解析完成: model={}, resolved={}, stream={}, messages={}",
        chat_req.model,
        model,
        is_stream,
        chat_req.messages.as_array().map(|a| a.len()).unwrap_or(0)
    );

    // ===== 阶段 2: 请求翻译 → 上游请求体 =====
    let upstream_body = translate::translate_request(&chat_req, &state.config);
    info!(
        "========== [请求翻译→上游请求体] userModelTypeCode={} | 上游请求体:\n{}",
        upstream_body.get("userModelTypeCode").and_then(|v| v.as_u64()).unwrap_or(0),
        serde_json::to_string_pretty(&upstream_body).unwrap_or_else(|_| format!("{:?}", upstream_body))
    );

    let client = state.upstream.clone();

    if is_stream {
        Ok(handle_stream_chat(client, upstream_body, &model).await.into_response())
    } else {
        Ok(handle_non_stream_chat(client, upstream_body, &model).await.into_response())
    }
}

/// 处理非流式聊天补全
///
/// 对标 JoyCodeProxy openai.handleNonStreamChat()
async fn handle_non_stream_chat(
    client: UpstreamClient,
    body: Value,
    model: &str,
) -> Json<Value> {
    let url = client.config().upstream_chat_url();
    info!("========== [发送到上游(非流式)] POST {}", url);

    match client.post(&url, body).await {
        Ok(resp) => {
            // ===== 阶段 3: 上游响应 =====
            info!(
                "========== [上游响应(非流式)] 上游返回:\n{}",
                serde_json::to_string_pretty(&resp).unwrap_or_else(|_| format!("{:?}", resp))
            );

            // 检查 content_filter
            if let Some(choices) = resp.get("choices").and_then(|c| c.as_array()) {
                if let Some(first) = choices.first() {
                    if let Some(fr) = first.get("finish_reason").and_then(|f| f.as_str()) {
                        if fr == "content_filter" {
                            warn!("content_filter detected in non-stream response");
                        }
                    }
                }
            }

            // ===== 阶段 4: 响应翻译 → 前端响应 =====
            let translated = translate::translate_response(&resp, model);
            info!(
                "========== [响应翻译→前端响应(非流式)] model={} | 前端响应:\n{}",
                translated.model,
                serde_json::to_string_pretty(&translated).unwrap_or_else(|_| format!("{:?}", translated))
            );
            Json(json!(translated))
        }
        Err(e) => {
            error!("chat non-stream upstream error: model={}, err={}", model, e);
            Json(json!({
                "error": {
                    "type": "api_error",
                    "message": e.to_string()
                }
            }))
        }
    }
}

/// 处理流式聊天补全
///
/// 对标 JoyCodeProxy openai.handleStreamChat()
/// 上游返回 OpenAI SSE 格式，直接透传并补全元数据。
async fn handle_stream_chat(
    client: UpstreamClient,
    body: Value,
    model: &str,
) -> Response {
    let url = client.config().upstream_chat_url();
    info!("========== [发送到上游(流式)] POST {}", url);

    let upstream_resp = match client.post_stream(&url, body).await {
        Ok(r) => {
            info!("[发送到上游(流式)] 连接成功, status={}", r.status());
            r
        }
        Err(e) => {
            error!("chat stream upstream error: model={}, err={}", model, e);
            // 返回一个包含错误的 SSE 流
            let error_msg = e.to_string();
            let stream = async_stream::stream! {
                let _ = yield Ok::<Event, Infallible>(
                    Event::default().data(format!(
                        "{{\"error\":{{\"message\":\"{}\"}}}}",
                        error_msg.replace('"', "\\\"")
                    ))
                );
                let _ = yield Ok::<Event, Infallible>(
                    Event::default().data("[DONE]")
                );
            };
            return Sse::new(stream)
                .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
                .into_response();
        }
    };

    // 生成 chunk ID（整个流共用）
    let chunk_id = format!("chatcmpl-{}", translate::short_id_internal());
    let model_clone = model.to_string();

    // delta_tracker 不再直接使用（流式处理改为自定义逻辑），但保留以备将来需要
    let _delta_tracker = StreamDeltaTracker::new();

    // 检查是否需要解密 CatPaw 加密响应
    let encrypted_key = upstream_resp
        .headers()
        .get("encrypted-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let need_decrypt = !encrypted_key.is_empty();
    let encrypted_key_clone = encrypted_key.clone();

    info!(
        "[流式] encrypted_key={}, need_decrypt={}",
        if encrypted_key.is_empty() { "(无)" } else { "有" },
        need_decrypt
    );

    // 将上游 SSE 流转换为 axum SSE 流
    let stream = async_stream::stream! {
        let mut byte_stream = upstream_resp.bytes_stream();
        let mut buffer = String::new();
        let mut chunk_seq: usize = 0;

        // 工具调用模拟状态
        let mut full_content = String::new();  // 完整累积内容
        let mut streamed_len: usize = 0;       // 已流式输出的字节数
        let mut tool_calls_emitted = false;    // 是否已发送 tool_calls
        // 重复检测器：当模型陷入循环重复输出时提前终止流
        let mut repeat_detector = crate::repeat_detect::RepeatDetector::new();
        let mut repeat_detected = false;

        while let Some(chunk_result) = byte_stream.next().await {
            let chunk = chunk_result.unwrap_or_default();
            buffer.push_str(&String::from_utf8_lossy(&chunk));

            // 按行处理 SSE
            while let Some(pos) = buffer.find('\n') {
                let line = buffer[..pos].trim_end_matches('\r').to_string();
                buffer = buffer[pos + 1..].to_string();

                if line.is_empty() {
                    continue;
                }

                // 处理 data: 行（兼容 "data: " 和 "data:" 两种格式）
                let data_content = if let Some(data) = line.strip_prefix("data: ") {
                    Some(data.trim())
                } else if let Some(data) = line.strip_prefix("data:") {
                    Some(data.trim())
                } else {
                    None
                };

                if let Some(raw_data) = data_content {
                    if raw_data == "[DONE]" {
                        info!("========== [上游SSE流结束] 收到 [DONE], 共 {} 个 chunk", chunk_seq);

                        // 流结束前，检查是否包含模拟工具调用
                        if !tool_calls_emitted {
                            if let Some(parsed) = crate::tool_call_sim::parse_tool_calls(&full_content) {
                                if !parsed.tool_calls.is_empty() {
                                    // 发送 tool_calls chunk
                                    let tc_chunk = serde_json::json!({
                                        "id": &chunk_id,
                                        "object": "chat.completion.chunk",
                                        "created": crate::openai::translate::current_timestamp(),
                                        "model": &model_clone,
                                        "choices": [{
                                            "index": 0,
                                            "delta": {
                                                "tool_calls": add_index_to_tool_calls(&parsed.tool_calls)
                                            },
                                            "finish_reason": "tool_calls"
                                        }]
                                    });
                                    let tc_data = serde_json::to_string(&tc_chunk).unwrap_or_default();
                                    info!(
                                        "========== [模拟工具调用] 发送 tool_calls chunk: {} 个调用",
                                        parsed.tool_calls.len()
                                    );
                                    let _ = yield Ok::<Event, Infallible>(
                                        Event::default().data(tc_data)
                                    );
                                    tool_calls_emitted = true;
                                }
                            }
                        }

                        let _ = yield Ok::<Event, Infallible>(
                            Event::default().data("[DONE]")
                        );
                        continue;
                    }

                    // 如果需要解密，先解密 SSE 数据
                    let processed_data = if need_decrypt && raw_data != "[DONE]" {
                        if let Some(crypto) = crate::catpaw_crypto::get_crypto() {
                            match crypto.decrypt_response(raw_data, &encrypted_key_clone) {
                                Ok(decrypted) => decrypted,
                                Err(e) => {
                                    warn!("Failed to decrypt SSE chunk: {}", e);
                                    raw_data.to_string()
                                }
                            }
                        } else {
                            raw_data.to_string()
                        }
                    } else {
                        raw_data.to_string()
                    };

                    chunk_seq += 1;

                    // 前 3 个 chunk、最后 1 个 chunk 和包含 tool 关键字的 chunk 用 INFO 级别记录
                    // 注意：CatPaw 后端在每个 chunk 中都包含 "lastOne":false 字段，
                    // 不能用字符串匹配 "lastOne" 来判断是否是最后一个 chunk，
                    // 否则所有 chunk 都会以 INFO 级别记录，产生海量日志。
                    let is_early = chunk_seq <= 3;
                    let has_tool_keyword = processed_data.contains("\"toolCalls\"")
                        || processed_data.contains("\"tool_calls\"")
                        || processed_data.contains("\"finish_reason\"")
                        || processed_data.contains("\"finishReason\"")
                        || processed_data.contains("<tool_call>");
                    // 只有 lastOne=true 才算流结束信号（而非每个 chunk 都有的 lastOne:false）
                    let is_last_one = processed_data.contains("\"lastOne\":true")
                        || processed_data.contains("\"lastOne\": true");
                    if is_early || has_tool_keyword || is_last_one {
                        info!(
                            "========== [上游SSE chunk #{}] 原始(解密后): {}",
                            chunk_seq,
                            truncate_str(&processed_data, 800)
                        );
                    } else {
                        debug!(
                            "========== [上游SSE chunk #{}] 原始(解密后): {}",
                            chunk_seq,
                            truncate_str(&processed_data, 500)
                        );
                    }

                    // 更新完整累积内容
                    // 解析 chunk 中的 content 字段（CatPaw 原生累积格式）
                    if let Ok(chunk_json) = serde_json::from_str::<serde_json::Value>(&processed_data) {
                        // ===== CatPaw 流错误检测 =====
                        // CatPaw 后端可能以 HTTP 200 + SSE 流的方式返回错误，
                        // 需要检测错误信号并返回错误响应给客户端。
                        if let Some(err) = crate::upstream::client::detect_catpaw_error(&chunk_json) {
                            error!(
                                "========== [CatPaw 流错误] chunk #{}: message={}, retryable={}",
                                chunk_seq, err.message, err.retryable
                            );
                            // 发送错误 chunk 给客户端
                            let error_chunk = serde_json::json!({
                                "id": &chunk_id,
                                "object": "chat.completion.chunk",
                                "created": crate::openai::translate::current_timestamp(),
                                "model": &model_clone,
                                "choices": [{
                                    "index": 0,
                                    "delta": {},
                                    "finish_reason": "error"
                                }],
                                "error": {
                                    "type": "api_error",
                                    "message": err.message,
                                }
                            });
                            let error_data = serde_json::to_string(&error_chunk).unwrap_or_default();
                            let _ = yield Ok::<Event, Infallible>(
                                Event::default().data(error_data)
                            );
                            tool_calls_emitted = true; // 阻止后续的 finish_reason 输出
                            // 发送 [DONE] 结束流
                            let _ = yield Ok::<Event, Infallible>(
                                Event::default().data("[DONE]")
                            );
                            continue;
                        }

                        if let Some(content) = chunk_json.get("content").and_then(|v| v.as_str()) {
                            if content != "[DONE]" && !content.is_empty() {
                                full_content = content.to_string();
                            }
                        }
                    }

                    // 使用 safe_stream_len 检测完整和部分的 <tool_call> 标签
                    // 防止部分标签（如 <, <t, <tool, <tool_call）泄露给前端
                    let safe_len = crate::tool_call_sim::safe_stream_len(&full_content);

                    // ===== 重复检测 =====
                    // 检查新输出内容是否出现重复，如果重复则提前终止流
                    if safe_len > streamed_len && !repeat_detected {
                        let delta_for_check = &full_content[streamed_len..safe_len];
                        if repeat_detector.push(delta_for_check) {
                            warn!(
                                "========== [重复检测] chunk #{}: 检测到模型输出重复内容，提前终止流",
                                chunk_seq
                            );
                            repeat_detected = true;
                            // 发送 stop finish_reason 并终止
                            let stop_chunk = serde_json::json!({
                                "id": &chunk_id,
                                "object": "chat.completion.chunk",
                                "created": crate::openai::translate::current_timestamp(),
                                "model": &model_clone,
                                "choices": [{
                                    "index": 0,
                                    "delta": {},
                                    "finish_reason": "stop"
                                }]
                            });
                            let stop_data = serde_json::to_string(&stop_chunk).unwrap_or_default();
                            let _ = yield Ok::<Event, Infallible>(
                                Event::default().data(stop_data)
                            );
                            tool_calls_emitted = true; // 阻止后续的 finish_reason 输出
                            let _ = yield Ok::<Event, Infallible>(
                                Event::default().data("[DONE]")
                            );
                            continue;
                        }
                    }

                    // 计算需要流式输出的增量
                    if safe_len > streamed_len {
                        let delta_text = &full_content[streamed_len..safe_len];
                        streamed_len = safe_len;

                        // 构建一个只包含文本增量的 chunk
                        let text_chunk = serde_json::json!({
                            "id": &chunk_id,
                            "object": "chat.completion.chunk",
                            "created": crate::openai::translate::current_timestamp(),
                            "model": &model_clone,
                            "choices": [{
                                "index": 0,
                                "delta": {
                                    "content": delta_text
                                }
                            }]
                        });
                        let text_data = serde_json::to_string(&text_chunk).unwrap_or_default();

                        if is_early || has_tool_keyword {
                            info!(
                                "========== [翻译SSE chunk #{} → 前端] delta(text): {}",
                                chunk_seq,
                                truncate_str(&text_data, 800)
                            );
                        } else {
                            debug!(
                                "========== [翻译SSE chunk #{} → 前端] delta(text): {}",
                                chunk_seq,
                                truncate_str(&text_data, 500)
                            );
                        }

                        let _ = yield Ok::<Event, Infallible>(
                            Event::default().data(text_data)
                        );
                    } else if safe_len < full_content.len() {
                        // safe_len < full_content_len 说明检测到了标签，正在缓冲
                        debug!(
                            "========== [翻译SSE chunk #{} → 前端] 跳过(工具调用缓冲中), full_content_len={}, safe_len={}, streamed_len={}",
                            chunk_seq, full_content.len(), safe_len, streamed_len
                        );
                    }

                    // 检测 lastOne：上游流结束信号
                    if let Ok(chunk_json) = serde_json::from_str::<serde_json::Value>(&processed_data) {
                        let is_last = chunk_json.get("lastOne")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                            || chunk_json.get("choices")
                                .and_then(|c| c.get(0))
                                .and_then(|c| c.get("finishReason"))
                                .and_then(|v| v.as_str())
                                .is_some();

                        if is_last && !tool_calls_emitted {
                            // 检查是否包含模拟工具调用
                            if let Some(parsed) = crate::tool_call_sim::parse_tool_calls(&full_content) {
                                if !parsed.tool_calls.is_empty() {
                                    // 发送 tool_calls chunk
                                    let tc_chunk = serde_json::json!({
                                        "id": &chunk_id,
                                        "object": "chat.completion.chunk",
                                        "created": crate::openai::translate::current_timestamp(),
                                        "model": &model_clone,
                                        "choices": [{
                                            "index": 0,
                                            "delta": {
                                                "tool_calls": add_index_to_tool_calls(&parsed.tool_calls)
                                            },
                                            "finish_reason": "tool_calls"
                                        }]
                                    });
                                    let tc_data = serde_json::to_string(&tc_chunk).unwrap_or_default();
                                    info!(
                                        "========== [模拟工具调用] 发送 tool_calls chunk: {} 个调用",
                                        parsed.tool_calls.len()
                                    );
                                    let _ = yield Ok::<Event, Infallible>(
                                        Event::default().data(tc_data)
                                    );
                                    tool_calls_emitted = true;
                                }
                            }

                            if !tool_calls_emitted {
                                // 没有工具调用，发送正常的 finish_reason: stop
                                let stop_chunk = serde_json::json!({
                                    "id": &chunk_id,
                                    "object": "chat.completion.chunk",
                                    "created": crate::openai::translate::current_timestamp(),
                                    "model": &model_clone,
                                    "choices": [{
                                        "index": 0,
                                        "delta": {},
                                        "finish_reason": "stop"
                                    }]
                                });
                                let stop_data = serde_json::to_string(&stop_chunk).unwrap_or_default();
                                let _ = yield Ok::<Event, Infallible>(
                                    Event::default().data(stop_data)
                                );
                            }
                        }
                    }
                }
            }
        }

        // 流完全结束后，最终检查工具调用
        if !tool_calls_emitted {
            if let Some(parsed) = crate::tool_call_sim::parse_tool_calls(&full_content) {
                if !parsed.tool_calls.is_empty() {
                    let tc_chunk = serde_json::json!({
                        "id": &chunk_id,
                        "object": "chat.completion.chunk",
                        "created": crate::openai::translate::current_timestamp(),
                        "model": &model_clone,
                        "choices": [{
                            "index": 0,
                            "delta": {
                                "tool_calls": add_index_to_tool_calls(&parsed.tool_calls)
                            },
                            "finish_reason": "tool_calls"
                        }]
                    });
                    let tc_data = serde_json::to_string(&tc_chunk).unwrap_or_default();
                    info!(
                        "========== [模拟工具调用] 发送 tool_calls chunk: {} 个调用",
                        parsed.tool_calls.len()
                    );
                    let _ = yield Ok::<Event, Infallible>(
                        Event::default().data(tc_data)
                    );
                    tool_calls_emitted = true;
                }
            }
        }

        info!("========== [流式传输完成] 共发送 {} 个 chunk 到前端, tool_calls_emitted={}", chunk_seq, tool_calls_emitted);
    };

    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

/// 给 tool_calls 数组中的每个元素添加 index 字段（OpenAI 流式格式要求）
fn add_index_to_tool_calls(tool_calls: &[serde_json::Value]) -> Vec<serde_json::Value> {
    tool_calls
        .iter()
        .enumerate()
        .map(|(i, tc)| {
            let mut tc = tc.clone();
            tc["index"] = serde_json::json!(i);
            tc
        })
        .collect()
}

/// 截断字符串到指定长度，超出部分用 ... 表示
///
/// 使用 char_boundary 确保截断位置不会落在 UTF-8 多字节字符中间，
/// 避免 panic。
fn truncate_str(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        // 找到不超过 max_len 的最大字符边界
        let boundary = s.floor_char_boundary(max_len);
        format!("{}...(truncated, total {} bytes)", &s[..boundary], s.len())
    }
}

/// GET /v1/models
///
/// 对标 JoyCodeProxy openai.handleModels()
pub async fn handle_models(
    State(state): State<AppState>,
) -> Result<Json<Value>, ProxyError> {
    let client = &state.upstream;

    match client.list_models().await {
        Ok(models) => {
            let resp = translate::translate_models(&models);
            Ok(Json(json!(resp)))
        }
        Err(e) => {
            error!("list models upstream error: {}", e);
            Err(e)
        }
    }
}

/// GET /health
///
/// 对标 JoyCodeProxy openai.handleHealth()
pub async fn handle_health(State(state): State<AppState>) -> Json<Value> {
    let tool_api_status = if state.config.tool_api.enabled {
        "enabled"
    } else {
        "disabled"
    };

    Json(json!({
        "status": "ok",
        "service": "catpaw-ai-proxy",
        "version": env!("CARGO_PKG_VERSION"),
        "tool_api": tool_api_status,
        "endpoints": [
            "/v1/chat/completions",
            "/v1/messages",
            "/v1/models",
            "/health"
        ]
    }))
}
