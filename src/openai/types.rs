//! OpenAI API 类型定义
//!
//! 对标 JoyCodeProxy pkg/openai/types.go
//! 定义 OpenAI Chat Completions API 的请求和响应类型。

#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// OpenAI Chat Completions 请求体
///
/// 由于 OpenAI 格式非常灵活（messages 可以是字符串或数组），
/// 我们使用 serde_json::Value 保留原始结构，仅提取需要修改的字段。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ChatRequest {
    /// 模型名称
    #[serde(default)]
    pub model: String,
    /// 消息列表（保留原始 JSON 以支持多模态内容）
    #[serde(default)]
    pub messages: Value,
    /// 是否流式响应
    #[serde(default)]
    pub stream: bool,
    /// 最大生成 token 数
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    /// 温度参数
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// top_p 参数
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    /// 工具定义
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub tools: Value,
    /// 工具选择策略
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub tool_choice: Value,
    /// 停止序列
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub stop: Value,
    /// 思考/推理配置（部分模型支持）
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub thinking: Value,
}

/// OpenAI Chat Completions 非流式响应
#[derive(Debug, Clone, Serialize)]
pub struct ChatResponse {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub model: String,
    pub choices: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
    pub system_fingerprint: String,
}

/// OpenAI Chat Completions 流式 chunk
#[derive(Debug, Clone, Serialize)]
pub struct ChatStreamChunk {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub model: String,
    pub choices: Vec<StreamChoice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Value>,
}

/// 流式响应中的 choice
#[derive(Debug, Clone, Serialize)]
pub struct StreamChoice {
    pub index: usize,
    pub delta: Delta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

/// 流式增量内容
#[derive(Debug, Clone, Serialize)]
pub struct Delta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallDelta>>,
}

/// 工具调用增量
#[derive(Debug, Clone, Serialize)]
pub struct ToolCallDelta {
    pub index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub tool_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub function: Option<FunctionDelta>,
}

/// 函数调用增量
#[derive(Debug, Clone, Serialize)]
pub struct FunctionDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<String>,
}

/// OpenAI /v1/models 响应
#[derive(Debug, Clone, Serialize)]
pub struct ModelsResponse {
    pub object: String,
    pub data: Vec<ModelEntry>,
}

/// 模型列表条目
#[derive(Debug, Clone, Serialize)]
pub struct ModelEntry {
    pub id: String,
    pub object: String,
    pub created: i64,
    pub owned_by: String,
}

/// 健康检查响应
#[derive(Debug, Clone, Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub service: String,
    pub version: String,
    pub endpoints: Vec<String>,
}
