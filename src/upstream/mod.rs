//! 上游 LLM API 客户端模块
//!
//! 负责与 CatPaw 后端模型服务通信。
//! 对标 JoyCodeProxy 的 pkg/joycode/client.go，提供：
//! - 非流式请求（Post）
//! - 流式 SSE 请求（PostStream）
//! - 请求头注入和 body 字段增强
//! - gzip 解压支持

pub mod client;

// Re-export 主要类型供直接引用
pub use client::UpstreamClient;
