//! Anthropic API 路由处理器
//!
//! 对标 JoyCodeProxy pkg/anthropic/handler.go
//!
//! 实现 POST /v1/messages 端点：
//! - 非流式：翻译请求 → 调用上游 → 翻译响应 → 返回 JSON
//! - 流式：翻译请求 → 调用上游 SSE → 逐 chunk 翻译为 Anthropic SSE events → 返回 SSE 流
//!
//! SSE 事件序列（Anthropic 格式）：
//! 1. message_start — 包含消息元数据
//! 2. ping — 心跳
//! 3. [content_block_start + content_block_delta* + content_block_stop]* — 每个内容块
//! 4. message_delta — 包含 stop_reason
//! 5. message_stop — 结束标记

use crate::anthropic::translate;
use crate::anthropic::types::*;
use crate::error::ProxyError;
use crate::openai::translate::StreamDeltaTracker;
use crate::server::AppState;
use crate::upstream::UpstreamClient;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Response};
use axum::Json as AxumJson;
use futures::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::time::Duration;
use tracing::{debug, error, info, warn};

/// POST /v1/messages
///
/// 处理 Anthropic Messages API 请求。
/// 支持流式和非流式两种模式。
pub async fn handle_messages(
    State(state): State<AppState>,
    _headers: HeaderMap,
    AxumJson(req): AxumJson<Value>,
) -> Result<Response, ProxyError> {
    // ===== 阶段 1: 前端请求入口 =====
    info!(
        "========== [前端请求] POST /v1/messages | model={}, stream={} | 原始请求体:\n{}",
        req.get("model").and_then(|v| v.as_str()).unwrap_or("?"),
        req.get("stream").and_then(|v| v.as_bool()).unwrap_or(false),
        serde_json::to_string_pretty(&req).unwrap_or_else(|_| format!("{:?}", req))
    );

    // 从原始 JSON 解析 Anthropic 请求
    let msg_req: MessageRequest = serde_json::from_value(req)
        .map_err(|e| ProxyError::BadRequest(format!("请求体解析失败: {}", e)))?;

    // 默认 max_tokens
    let max_tokens = if msg_req.max_tokens == 0 {
        8192
    } else {
        msg_req.max_tokens.min(32768)
    };

    let mut msg_req = msg_req;
    msg_req.max_tokens = max_tokens;

    // CatPaw 模式下使用用户请求的原始模型名（build_catpaw_native_payload 会将其映射为 modelType 代码），
    // 标准模式下使用 resolve_model 解析后的模型名。
    let model = if state.config.is_catpaw_auth() {
        msg_req.model.clone()
    } else {
        state.config.resolve_model(&msg_req.model)
    };
    info!(
        "[前端请求] 解析完成: model={}, resolved={}, stream={}, max_tokens={}, messages={}",
        msg_req.model,
        model,
        msg_req.stream,
        msg_req.max_tokens,
        msg_req.messages.len()
    );

    // ===== 阶段 2: 请求翻译 → 上游请求体 =====
    let upstream_body = translate::translate_request(&msg_req, &state.config);
    info!(
        "========== [请求翻译→上游请求体] userModelTypeCode={} | 上游请求体:\n{}",
        upstream_body.get("userModelTypeCode").and_then(|v| v.as_u64()).unwrap_or(0),
        serde_json::to_string_pretty(&upstream_body).unwrap_or_else(|_| format!("{:?}", upstream_body))
    );

    let client = state.upstream.clone();

    if msg_req.stream {
        Ok(handle_stream_messages(client, upstream_body, &model).await.into_response())
    } else {
        Ok(handle_non_stream_messages(client, upstream_body, &msg_req.model).await.into_response())
    }
}

/// 处理非流式 Anthropic 请求
///
/// 对标 JoyCodeProxy anthropic.handleNonStream()
async fn handle_non_stream_messages(
    client: UpstreamClient,
    body: Value,
    req_model: &str,
) -> Response {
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
                            warn!("content_filter in non-stream response");
                        }
                    }
                }
            }

            // ===== 阶段 4: 响应翻译 → 前端响应 =====
            let translated = translate::translate_response(&resp, req_model);
            info!(
                "========== [响应翻译→前端响应(非流式)] model={} stop_reason={} | 前端响应:\n{}",
                translated.model,
                translated.stop_reason.as_deref().unwrap_or("?"),
                serde_json::to_string_pretty(&translated).unwrap_or_else(|_| format!("{:?}", translated))
            );
            Json(json!(translated)).into_response()
        }
        Err(e) => {
            error!("anthropic non-stream upstream error: {}", e);
            let error_resp = ErrorResponse {
                resp_type: "error".to_string(),
                error: ErrorDetail {
                    error_type: "api_error".to_string(),
                    message: e.to_string(),
                },
            };
            Json(json!(error_resp)).into_response()
        }
    }
}

/// 处理流式 Anthropic 请求
///
/// 对标 JoyCodeProxy anthropic.handleStream()
///
/// 将上游 OpenAI SSE 流逐 chunk 翻译为 Anthropic SSE 事件序列。
async fn handle_stream_messages(
    client: crate::upstream::client::UpstreamClient,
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
            error!("anthropic stream upstream error: {}", e);
            let error_msg = e.to_string();
            let stream = async_stream::stream! {
                // 发送错误事件
                let error_event = SseError {
                    event_type: "error".to_string(),
                    error: SseErrorDetail {
                        error_type: "api_error".to_string(),
                        message: error_msg,
                    },
                };
                let payload = serde_json::to_string(&error_event).unwrap_or_default();
                let _ = yield Ok::<Event, Infallible>(
                    Event::default().event("error").data(payload)
                );
            };
            return Sse::new(stream)
                .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
                .into_response();
        }
    };

    let msg_id = translate::new_message_id();
    let model_clone = model.to_string();

    // 检查是否需要解密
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

    // 创建 SSE 流
    let stream = async_stream::stream! {
        // 1. 发送 message_start 事件
        let message_start = SseMessageStart {
            event_type: "message_start".to_string(),
            message: MessageResponse {
                id: msg_id.clone(),
                resp_type: "message".to_string(),
                role: "assistant".to_string(),
                content: vec![],
                model: model_clone.clone(),
                stop_reason: None,
                stop_sequence: None,
                usage: Usage::default(),
            },
        };
        let payload = serde_json::to_string(&message_start).unwrap_or_default();
        let _ = yield Ok::<Event, Infallible>(
            Event::default().event("message_start").data(payload)
        );

        // 2. 发送 ping
        let ping = SsePing { event_type: "ping".to_string() };
        let payload = serde_json::to_string(&ping).unwrap_or_default();
        let _ = yield Ok::<Event, Infallible>(
            Event::default().event("ping").data(payload)
        );

        // 3. 处理上游 SSE 流
        let mut byte_stream = upstream_resp.bytes_stream();
        let mut buffer = String::new();
        let mut chunk_seq: usize = 0;

        // 创建增量跟踪器：CatPaw 后端发送累积内容，需要提取增量
        let mut delta_tracker = StreamDeltaTracker::new();

        // 重复检测器：当模型陷入循环重复输出时提前终止流
        let mut repeat_detector = crate::repeat_detect::RepeatDetector::new();
        let mut repeat_detected = false;

        // 工具调用累积器
        let mut tool_calls: HashMap<usize, ToolCallAccum> = HashMap::new();
        let mut current_block_index: usize = 0;
        let mut text_block_started = false;
        let mut tool_block_started: HashMap<usize, bool> = HashMap::new();
        let mut tool_block_to_idx: HashMap<usize, usize> = HashMap::new();
        let mut total_output: usize = 0;
        let mut finish_reason_seen = false;
        let mut stream_in_tokens: u64 = 0;
        let mut stream_out_tokens: u64 = 0;

        while let Some(chunk) = byte_stream.next().await {
            let chunk = chunk.unwrap_or_default();
            buffer.push_str(&String::from_utf8_lossy(&chunk));

            // 按行处理 SSE
            while let Some(pos) = buffer.find('\n') {
                let line = buffer[..pos].trim_end_matches('\r').to_string();
                buffer = buffer[pos + 1..].to_string();

                if line.is_empty() {
                    continue;
                }

                let data = line.strip_prefix("data: ").unwrap_or(&line).trim();

                if data == "[DONE]" {
                    info!("========== [上游SSE流结束] 收到 [DONE], 共 {} 个 chunk", chunk_seq);
                    continue;
                }

                // 如果需要解密，先解密
                let processed_data = if need_decrypt {
                    if let Some(crypto) = crate::catpaw_crypto::get_crypto() {
                        match crypto.decrypt_response(data, &encrypted_key_clone) {
                            Ok(decrypted) => decrypted,
                            Err(e) => {
                                warn!("Failed to decrypt SSE chunk: {}", e);
                                data.to_string()
                            }
                        }
                    } else {
                        data.to_string()
                    }
                } else {
                    data.to_string()
                };

                chunk_seq += 1;
                debug!(
                    "========== [上游SSE chunk #{}] 原始(解密后): {}",
                    chunk_seq,
                    truncate_str(&processed_data, 500)
                );

                // ===== CatPaw 流错误检测 =====
                // CatPaw 后端可能以 HTTP 200 + SSE 流的方式返回错误，
                // 需要检测错误信号并返回 Anthropic 格式的错误事件给客户端。
                if let Ok(chunk_json) = serde_json::from_str::<serde_json::Value>(&processed_data) {
                    if let Some(err) = crate::upstream::client::detect_catpaw_error(&chunk_json) {
                        error!(
                            "========== [CatPaw 流错误] chunk #{}: message={}, retryable={}",
                            chunk_seq, err.message, err.retryable
                        );

                        // 关闭可能打开的文本块
                        if text_block_started {
                            let stop_event = SseContentBlockStop {
                                event_type: "content_block_stop".to_string(),
                                index: current_block_index,
                            };
                            let payload = serde_json::to_string(&stop_event).unwrap_or_default();
                            let _ = yield Ok::<Event, Infallible>(
                                Event::default().event("content_block_stop").data(payload)
                            );
                            current_block_index += 1;
                            text_block_started = false;
                        }

                        // 发送 message_delta（带 stop_reason）
                        let msg_delta = SseMessageDelta {
                            event_type: "message_delta".to_string(),
                            delta: DeltaStop {
                                stop_reason: "end_turn".to_string(),
                                stop_sequence: None,
                            },
                            usage: MessageDeltaUsage {
                                output_tokens: (total_output / 4) as u64,
                            },
                        };
                        let payload = serde_json::to_string(&msg_delta).unwrap_or_default();
                        let _ = yield Ok::<Event, Infallible>(
                            Event::default().event("message_delta").data(payload)
                        );

                        // 发送 message_stop
                        let stop = SseMessageStop {
                            event_type: "message_stop".to_string(),
                        };
                        let payload = serde_json::to_string(&stop).unwrap_or_default();
                        let _ = yield Ok::<Event, Infallible>(
                            Event::default().event("message_stop").data(payload)
                        );

                        // 发送 error 事件
                        let error_event = SseError {
                            event_type: "error".to_string(),
                            error: SseErrorDetail {
                                error_type: "api_error".to_string(),
                                message: err.message,
                            },
                        };
                        let payload = serde_json::to_string(&error_event).unwrap_or_default();
                        let _ = yield Ok::<Event, Infallible>(
                            Event::default().event("error").data(payload)
                        );

                        finish_reason_seen = true;
                        continue;
                    }
                }

                let parsed = match translate::parse_stream_chunk(&processed_data, &mut delta_tracker) {
                    Some(c) => c,
                    None => continue,
                };

                debug!(
                    "========== [翻译SSE chunk #{} → 前端] content_len={}, tool_calls={}, finish_reason={}",
                    chunk_seq,
                    parsed.content.len(),
                    parsed.tool_calls.len(),
                    parsed.finish_reason.as_deref().unwrap_or("(none)")
                );

                // 更新 usage
                if parsed.usage_input > 0 {
                    stream_in_tokens = parsed.usage_input;
                }
                if parsed.usage_output > 0 {
                    stream_out_tokens = parsed.usage_output;
                }

                // 处理工具调用 delta
                for tc in &parsed.tool_calls {
                    let idx = tc.index;

                    let accum = tool_calls.entry(idx).or_insert_with(|| ToolCallAccum {
                        id: String::new(),
                        name: String::new(),
                        arguments: String::new(),
                    });

                    if !tc.id.is_empty() {
                        accum.id = tc.id.clone();
                    }
                    if !tc.name.is_empty() {
                        accum.name = tc.name.clone();
                    }
                    accum.arguments.push_str(&tc.arguments);

                    // 如果该工具块尚未开始，发送 content_block_start
                    if !tool_block_started.get(&idx).copied().unwrap_or(false) {
                        // 如果文本块正在输出，先关闭它
                        if text_block_started {
                            let stop_event = SseContentBlockStop {
                                event_type: "content_block_stop".to_string(),
                                index: current_block_index,
                            };
                            let payload = serde_json::to_string(&stop_event).unwrap_or_default();
                            let _ = yield Ok::<Event, Infallible>(
                                Event::default().event("content_block_stop").data(payload)
                            );
                            current_block_index += 1;
                            text_block_started = false;
                        }

                        tool_block_started.insert(idx, true);
                        tool_block_to_idx.insert(idx, current_block_index);

                        let tool_id = if accum.id.is_empty() {
                            translate::new_tool_use_id()
                        } else {
                            accum.id.clone()
                        };

                        let block_start = SseContentBlockStart {
                            event_type: "content_block_start".to_string(),
                            index: current_block_index,
                            content_block: ContentBlock {
                                block_type: "tool_use".to_string(),
                                text: String::new(),
                                id: tool_id,
                                name: accum.name.clone(),
                                input: Some(json!({})),
                            },
                        };
                        let payload = serde_json::to_string(&block_start).unwrap_or_default();
                        let _ = yield Ok::<Event, Infallible>(
                            Event::default().event("content_block_start").data(payload)
                        );
                        current_block_index += 1;
                    }
                }

                // 处理文本 delta
                if !parsed.content.is_empty() {
                    // ===== 重复检测 =====
                    // 检查新输出内容是否出现重复，如果重复则提前终止流
                    if !repeat_detected {
                        if repeat_detector.push(&parsed.content) {
                            warn!(
                                "========== [重复检测] chunk #{}: 检测到模型输出重复内容，提前终止流",
                                chunk_seq
                            );
                            repeat_detected = true;
                            finish_reason_seen = true;

                            // 关闭可能打开的文本块
                            if text_block_started {
                                let stop_event = SseContentBlockStop {
                                    event_type: "content_block_stop".to_string(),
                                    index: current_block_index,
                                };
                                let payload = serde_json::to_string(&stop_event).unwrap_or_default();
                                let _ = yield Ok::<Event, Infallible>(
                                    Event::default().event("content_block_stop").data(payload)
                                );
                                current_block_index += 1;
                                text_block_started = false;
                            }

                            // 发送 message_delta（带 stop_reason）
                            let msg_delta = SseMessageDelta {
                                event_type: "message_delta".to_string(),
                                delta: DeltaStop {
                                    stop_reason: "end_turn".to_string(),
                                    stop_sequence: None,
                                },
                                usage: MessageDeltaUsage {
                                    output_tokens: (total_output / 4) as u64,
                                },
                            };
                            let payload = serde_json::to_string(&msg_delta).unwrap_or_default();
                            let _ = yield Ok::<Event, Infallible>(
                                Event::default().event("message_delta").data(payload)
                            );

                            // 发送 message_stop
                            let stop = SseMessageStop {
                                event_type: "message_stop".to_string(),
                            };
                            let payload = serde_json::to_string(&stop).unwrap_or_default();
                            let _ = yield Ok::<Event, Infallible>(
                                Event::default().event("message_stop").data(payload)
                            );
                            continue;
                        }
                    }

                    if !text_block_started {
                        text_block_started = true;
                        let block_start = SseContentBlockStart {
                            event_type: "content_block_start".to_string(),
                            index: current_block_index,
                            content_block: ContentBlock {
                                block_type: "text".to_string(),
                                text: String::new(),
                                id: String::new(),
                                name: String::new(),
                                input: None,
                            },
                        };
                        let payload = serde_json::to_string(&block_start).unwrap_or_default();
                        let _ = yield Ok::<Event, Infallible>(
                            Event::default().event("content_block_start").data(payload)
                        );
                    }

                    total_output += parsed.content.len();

                    let delta = SseContentBlockDelta {
                        event_type: "content_block_delta".to_string(),
                        index: current_block_index,
                        delta: DeltaText {
                            delta_type: "text_delta".to_string(),
                            text: parsed.content.clone(),
                            partial_json: String::new(),
                        },
                    };
                    let payload = serde_json::to_string(&delta).unwrap_or_default();
                    let _ = yield Ok::<Event, Infallible>(
                        Event::default().event("content_block_delta").data(payload)
                    );
                }

                // 处理 finish_reason
                if let Some(ref fr) = parsed.finish_reason {
                    finish_reason_seen = true;
                    info!(
                        "anthropic stream completed: reason={}, tools={}",
                        fr,
                        tool_calls.len()
                    );

                    // 确保至少有一个内容块存在
                    if !text_block_started && tool_block_started.is_empty() {
                        text_block_started = true;
                        let block_start = SseContentBlockStart {
                            event_type: "content_block_start".to_string(),
                            index: current_block_index,
                            content_block: ContentBlock {
                                block_type: "text".to_string(),
                                text: String::new(),
                                id: String::new(),
                                name: String::new(),
                                input: None,
                            },
                        };
                        let payload = serde_json::to_string(&block_start).unwrap_or_default();
                        let _ = yield Ok::<Event, Infallible>(
                            Event::default().event("content_block_start").data(payload)
                        );
                    }

                    // 关闭文本块
                    if text_block_started {
                        let stop_event = SseContentBlockStop {
                            event_type: "content_block_stop".to_string(),
                            index: current_block_index,
                        };
                        let payload = serde_json::to_string(&stop_event).unwrap_or_default();
                        let _ = yield Ok::<Event, Infallible>(
                            Event::default().event("content_block_stop").data(payload)
                        );
                        current_block_index += 1;
                        text_block_started = false;
                    }

                    // 关闭工具块并发送累积的参数
                    let mut sorted_indices: Vec<usize> = tool_calls.keys().copied().collect();
                    sorted_indices.sort();
                    for idx in &sorted_indices {
                        if tool_block_started.get(idx).copied().unwrap_or(false) {
                            let block_idx = tool_block_to_idx.get(idx).copied().unwrap_or(0);
                            let accum = &tool_calls[idx];
                            let args = if accum.arguments.is_empty()
                                || serde_json::from_str::<Value>(&accum.arguments).is_err()
                            {
                                "{}".to_string()
                            } else {
                                accum.arguments.clone()
                            };

                            let delta = SseContentBlockDelta {
                                event_type: "content_block_delta".to_string(),
                                index: block_idx,
                                delta: DeltaText {
                                    delta_type: "input_json_delta".to_string(),
                                    text: String::new(),
                                    partial_json: args,
                                },
                            };
                            let payload = serde_json::to_string(&delta).unwrap_or_default();
                            let _ = yield Ok::<Event, Infallible>(
                                Event::default().event("content_block_delta").data(payload)
                            );

                            let stop_event = SseContentBlockStop {
                                event_type: "content_block_stop".to_string(),
                                index: block_idx,
                            };
                            let payload = serde_json::to_string(&stop_event).unwrap_or_default();
                            let _ = yield Ok::<Event, Infallible>(
                                Event::default().event("content_block_stop").data(payload)
                            );
                        }
                    }

                    // 发送 message_delta
                    let stop_reason = translate::map_stop_reason(fr);
                    let final_out_tokens = if stream_out_tokens > 0 {
                        stream_out_tokens
                    } else {
                        (total_output / 4) as u64
                    };
                    info!(
                        "anthropic stream final usage: in_tokens={}, out_tokens={}",
                        stream_in_tokens, final_out_tokens
                    );
                    let msg_delta = SseMessageDelta {
                        event_type: "message_delta".to_string(),
                        delta: DeltaStop {
                            stop_reason: stop_reason.to_string(),
                            stop_sequence: None,
                        },
                        usage: MessageDeltaUsage {
                            output_tokens: final_out_tokens,
                        },
                    };
                    let payload = serde_json::to_string(&msg_delta).unwrap_or_default();
                    let _ = yield Ok::<Event, Infallible>(
                        Event::default().event("message_delta").data(payload)
                    );

                    // 发送 message_stop
                    let stop = SseMessageStop {
                        event_type: "message_stop".to_string(),
                    };
                    let payload = serde_json::to_string(&stop).unwrap_or_default();
                    let _ = yield Ok::<Event, Infallible>(
                        Event::default().event("message_stop").data(payload)
                    );
                }
            }
        }

        info!("========== [流式传输完成] 共处理 {} 个 chunk", chunk_seq);

        // 如果流提前结束（未收到 finish_reason）
        if !finish_reason_seen {
            warn!("anthropic stream ended without finish_reason");

            // 关闭打开的块
            if text_block_started {
                let stop_event = SseContentBlockStop {
                    event_type: "content_block_stop".to_string(),
                    index: current_block_index,
                };
                let payload = serde_json::to_string(&stop_event).unwrap_or_default();
                let _ = yield Ok::<Event, Infallible>(
                    Event::default().event("content_block_stop").data(payload)
                );
            }

            let mut sorted_indices: Vec<usize> = tool_calls.keys().copied().collect();
            sorted_indices.sort();
            for idx in &sorted_indices {
                if tool_block_started.get(idx).copied().unwrap_or(false) {
                    let block_idx = tool_block_to_idx.get(idx).copied().unwrap_or(0);
                    let stop_event = SseContentBlockStop {
                        event_type: "content_block_stop".to_string(),
                        index: block_idx,
                    };
                    let payload = serde_json::to_string(&stop_event).unwrap_or_default();
                    let _ = yield Ok::<Event, Infallible>(
                        Event::default().event("content_block_stop").data(payload)
                    );
                }
            }

            // 发送错误事件
            let error_event = SseError {
                event_type: "error".to_string(),
                error: SseErrorDetail {
                    error_type: "api_error".to_string(),
                    message: "上游在返回结束标记前断开了流式响应".to_string(),
                },
            };
            let payload = serde_json::to_string(&error_event).unwrap_or_default();
            let _ = yield Ok::<Event, Infallible>(
                Event::default().event("error").data(payload)
            );
        }
    };

    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response()
}

/// 工具调用累积器
struct ToolCallAccum {
    id: String,
    name: String,
    arguments: String,
}

/// 截断字符串到指定长度，超出部分用 ... 表示
///
/// 使用 char_boundary 确保截断位置不会落在 UTF-8 多字节字符中间，
/// 避免 panic。
fn truncate_str(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        let boundary = s.floor_char_boundary(max_len);
        format!("{}...(truncated, total {} bytes)", &s[..boundary], s.len())
    }
}
