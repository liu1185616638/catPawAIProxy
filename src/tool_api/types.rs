//! ToolApi 类型定义
//!
//! 对应 CatPaw ToolApiServer 的请求/响应格式。

#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// ToolApi 健康检查响应
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HealthResponse {
    pub status: String,
    pub timestamp: String,
    #[serde(default)]
    pub bridge_ready: bool,
    #[serde(default)]
    pub webview_ready: bool,
    #[serde(default)]
    pub current_tab_id: String,
    #[serde(default)]
    pub total_tabs: u32,
    #[serde(default)]
    pub running_task_count: u32,
    #[serde(default)]
    pub recommendation: String,
}

/// 工具执行请求
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExecuteToolRequest {
    pub tool_name: String,
    #[serde(default)]
    pub args: Value,
}

/// 工具执行响应
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExecuteToolResponse {
    #[serde(default)]
    pub success: bool,
    #[serde(default)]
    pub data: Value,
    #[serde(default)]
    pub error: Option<String>,
}

/// 工具列表项
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Value,
}

/// 运行中任务信息
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RunningTask {
    pub task_id: String,
    #[serde(default)]
    pub tool_name: String,
    #[serde(default)]
    pub status: String,
}
