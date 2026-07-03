//! Anthropic API 类型定义
//!
//! 对标 JoyCodeProxy pkg/anthropic/types.go
//! 定义 Anthropic Messages API 的请求和响应类型。

use serde::{Deserialize, Serialize};
use serde_json::Value;

// ===== 请求类型 =====

/// Anthropic Messages API 请求体
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MessageRequest {
    pub model: String,
    #[serde(rename = "max_tokens")]
    pub max_tokens: u64,
    pub messages: Vec<MessageParam>,
    #[serde(default)]
    pub stream: bool,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub system: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u64>,
    #[serde(default, rename = "stop_sequences", skip_serializing_if = "Vec::is_empty")]
    pub stop_sequences: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<Tool>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub tool_choice: Value,
}

/// 消息参数（role + content，content 可以是字符串或 content blocks 数组）
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MessageParam {
    pub role: String,
    pub content: Value,
}

/// Anthropic 工具定义
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Tool {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(rename = "input_schema")]
    pub input_schema: Value,
}

// ===== 响应类型 =====

/// Anthropic Messages API 响应
#[derive(Debug, Clone, Serialize)]
pub struct MessageResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub resp_type: String,
    pub role: String,
    pub content: Vec<ContentBlock>,
    pub model: String,
    pub stop_reason: Option<String>,
    pub stop_sequence: Option<String>,
    pub usage: Usage,
}

/// 内容块
#[derive(Debug, Clone, Serialize)]
pub struct ContentBlock {
    #[serde(rename = "type")]
    pub block_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
}

/// Token 用量
#[derive(Debug, Clone, Serialize, Default)]
pub struct Usage {
    #[serde(rename = "input_tokens")]
    pub input_tokens: u64,
    #[serde(rename = "output_tokens")]
    pub output_tokens: u64,
}

// ===== SSE 流式事件类型 =====

/// SSE message_start 事件
#[derive(Debug, Clone, Serialize)]
pub struct SseMessageStart {
    #[serde(rename = "type")]
    pub event_type: String,
    pub message: MessageResponse,
}

/// SSE content_block_start 事件
#[derive(Debug, Clone, Serialize)]
pub struct SseContentBlockStart {
    #[serde(rename = "type")]
    pub event_type: String,
    pub index: usize,
    pub content_block: ContentBlock,
}

/// SSE content_block_delta 事件
#[derive(Debug, Clone, Serialize)]
pub struct SseContentBlockDelta {
    #[serde(rename = "type")]
    pub event_type: String,
    pub index: usize,
    pub delta: DeltaText,
}

/// delta 文本内容
#[derive(Debug, Clone, Serialize)]
pub struct DeltaText {
    #[serde(rename = "type")]
    pub delta_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(skip_serializing_if = "String::is_empty", rename = "partial_json")]
    pub partial_json: String,
}

/// SSE content_block_stop 事件
#[derive(Debug, Clone, Serialize)]
pub struct SseContentBlockStop {
    #[serde(rename = "type")]
    pub event_type: String,
    pub index: usize,
}

/// SSE message_delta 事件
#[derive(Debug, Clone, Serialize)]
pub struct SseMessageDelta {
    #[serde(rename = "type")]
    pub event_type: String,
    pub delta: DeltaStop,
    pub usage: MessageDeltaUsage,
}

/// message_delta 的 stop 信息
#[derive(Debug, Clone, Serialize)]
pub struct DeltaStop {
    pub stop_reason: String,
    pub stop_sequence: Option<String>,
}

/// message_delta 的 usage
#[derive(Debug, Clone, Serialize)]
pub struct MessageDeltaUsage {
    #[serde(rename = "output_tokens")]
    pub output_tokens: u64,
}

/// SSE ping 事件
#[derive(Debug, Clone, Serialize)]
pub struct SsePing {
    #[serde(rename = "type")]
    pub event_type: String,
}

/// SSE message_stop 事件
#[derive(Debug, Clone, Serialize)]
pub struct SseMessageStop {
    #[serde(rename = "type")]
    pub event_type: String,
}

/// SSE error 事件
#[derive(Debug, Clone, Serialize)]
pub struct SseError {
    #[serde(rename = "type")]
    pub event_type: String,
    pub error: SseErrorDetail,
}

/// SSE error 详情
#[derive(Debug, Clone, Serialize)]
pub struct SseErrorDetail {
    #[serde(rename = "type")]
    pub error_type: String,
    pub message: String,
}

/// Anthropic 错误响应
#[derive(Debug, Clone, Serialize)]
pub struct ErrorResponse {
    #[serde(rename = "type")]
    pub resp_type: String,
    pub error: ErrorDetail,
}

/// 错误详情
#[derive(Debug, Clone, Serialize)]
pub struct ErrorDetail {
    #[serde(rename = "type")]
    pub error_type: String,
    pub message: String,
}
