//! OpenAI 兼容协议层
//!
//! 实现 /v1/chat/completions 和 /v1/models 端点。
//! 对标 JoyCodeProxy pkg/openai/ 模块：
//! - types.go: OpenAI 请求/响应类型定义
//! - translate.go: 请求/响应格式翻译
//! - handler.go: HTTP 路由处理
//! - chat.go: 聊天补全（流式/非流式）处理

pub mod handler;
pub mod translate;
pub mod types;
