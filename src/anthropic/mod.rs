//! Anthropic 兼容协议层
//!
//! 实现 /v1/messages 端点（Anthropic Messages API）。
//! 对标 JoyCodeProxy pkg/anthropic/ 模块：
//! - types.go: Anthropic 请求/响应类型定义
//! - translate.go: Anthropic ↔ OpenAI 格式双向翻译
//! - handler.go: HTTP 路由处理（流式/非流式）
//!
//! 核心翻译逻辑：
//! 1. 请求方向：Anthropic messages → OpenAI messages
//!    - system 字段 → system role message
//!    - content blocks (text/tool_use/tool_result) → OpenAI content/tool_calls/tool messages
//!    - tools (name+input_schema) → OpenAI function tools (type+function)
//!    - tool_choice (auto/any/tool) → OpenAI (auto/required/none/function)
//!
//! 2. 响应方向：OpenAI response → Anthropic response
//!    - choices[0].message.content → content blocks [{type:text}]
//!    - choices[0].message.tool_calls → content blocks [{type:tool_use}]
//!    - finish_reason → stop_reason (tool_calls→tool_use, length→max_tokens, stop→end_turn)
//!
//! 3. SSE 流翻译：OpenAI SSE chunks → Anthropic SSE events
//!    - message_start → message_start
//!    - content_block_start (text/tool_use)
//!    - content_block_delta (text_delta / input_json_delta)
//!    - content_block_stop
//!    - message_delta (stop_reason)
//!    - message_stop

pub mod handler;
pub mod translate;
pub mod types;
