//! CatPaw ToolApiServer 客户端
//!
//! 负责与 CatPaw IDE 插件在本地启动的 ToolApiServer 通信。
//!
//! 与上游 LLM 客户端不同，ToolApiServer 是本地服务（localhost:3003），
//! 它通过 AgentBridge 将工具执行请求路由到 IDE 内部执行。
//!
//! 工具执行流程：
//! 1. LLM 返回 tool_call（OpenAI/Anthropic 格式）
//! 2. 代理将 tool_call 转换为 ToolApiServer 的 execute 请求
//! 3. ToolApiServer 通过 AgentBridge 在 IDE 内执行工具
//! 4. 执行结果返回给代理，再转发给 LLM 作为 tool_result

use crate::config::Config;
use crate::error::ProxyError;
use crate::tool_api::types::*;
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;
use tracing::{debug, error, info};

/// CatPaw ToolApiServer 客户端
#[derive(Clone)]
pub struct ToolApiClient {
    http: Client,
    base_url: String,
    enabled: bool,
    #[allow(dead_code)]
    timeout: Duration,
}

impl ToolApiClient {
    /// 创建新的 ToolApi 客户端
    pub fn new(config: &Config) -> Self {
        let timeout = Duration::from_secs(config.tool_api.timeout.max(10));
        let http = Client::builder()
            .timeout(timeout)
            .build()
            .unwrap_or_else(|_| Client::new());

        Self {
            http,
            base_url: config.tool_api.base_url.trim_end_matches('/').to_string(),
            enabled: config.tool_api.enabled,
            timeout,
        }
    }

    /// 是否启用
    #[allow(dead_code)]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 健康检查
    ///
    /// GET /health
    pub async fn health(&self) -> Result<HealthResponse, ProxyError> {
        if !self.enabled {
            return Err(ProxyError::ToolApiUnavailable(
                "tool_api is disabled".to_string(),
            ));
        }

        let url = format!("{}/health", self.base_url);
        debug!("tool_api health check: {}", url);

        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| ProxyError::ToolApiUnavailable(format!("health check failed: {}", e)))?;

        if !resp.status().is_success() {
            return Err(ProxyError::ToolApiUnavailable(format!(
                "health check returned {}",
                resp.status()
            )));
        }

        resp.json::<HealthResponse>()
            .await
            .map_err(|e| ProxyError::ToolApiUnavailable(format!("parse health response: {}", e)))
    }

    /// 获取可用工具列表
    ///
    /// GET /api/tools/list
    #[allow(dead_code)]
    pub async fn list_tools(&self) -> Result<Vec<ToolInfo>, ProxyError> {
        if !self.enabled {
            return Err(ProxyError::ToolApiUnavailable(
                "tool_api is disabled".to_string(),
            ));
        }

        let url = format!("{}/api/tools/list", self.base_url);
        debug!("tool_api list tools: {}", url);

        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| ProxyError::ToolApiUnavailable(format!("list tools failed: {}", e)))?;

        if !resp.status().is_success() {
            return Err(ProxyError::ToolApiUnavailable(format!(
                "list tools returned {}",
                resp.status()
            )));
        }

        let body: Value = resp
            .json()
            .await
            .map_err(|e| ProxyError::ToolApiUnavailable(format!("parse tools response: {}", e)))?;

        // CatPaw 返回 {success: true, data: [...]} 格式
        let data = body
            .get("data")
            .or_else(|| body.as_array().map(|_| &body))
            .ok_or_else(|| {
                ProxyError::ToolApiUnavailable("invalid tools list response format".to_string())
            })?;

        let tools = data
            .as_array()
            .ok_or_else(|| {
                ProxyError::ToolApiUnavailable("tools list data is not an array".to_string())
            })?
            .iter()
            .filter_map(|t| serde_json::from_value::<ToolInfo>(t.clone()).ok())
            .collect();

        Ok(tools)
    }

    /// 执行工具
    ///
    /// POST /api/tools/execute
    #[allow(dead_code)]
    pub async fn execute_tool(
        &self,
        tool_name: &str,
        args: Value,
    ) -> Result<Value, ProxyError> {
        if !self.enabled {
            return Err(ProxyError::ToolApiUnavailable(
                "tool_api is disabled".to_string(),
            ));
        }

        let url = format!("{}/api/tools/execute", self.base_url);
        let body = json!({
            "toolName": tool_name,
            "args": args,
        });

        info!("tool_api execute: {} args={}", tool_name, args);
        debug!("tool_api execute url: {}", url);

        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| ProxyError::ToolApiUnavailable(format!("execute tool failed: {}", e)))?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            error!("tool_api execute failed: status={}, body={}", status, text);
            return Err(ProxyError::ToolApiUnavailable(format!(
                "execute tool returned {}: {}",
                status,
                text
            )));
        }

        let body: Value = resp
            .json()
            .await
            .map_err(|e| ProxyError::ToolApiUnavailable(format!("parse execute response: {}", e)))?;

        // CatPaw 返回 {success: true, data: {...}} 格式
        if body.get("success").and_then(|s| s.as_bool()) == Some(false) {
            let msg = body
                .get("error")
                .or_else(|| body.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("tool execution failed");
            return Err(ProxyError::ToolApiUnavailable(msg.to_string()));
        }

        Ok(body.get("data").cloned().unwrap_or(body))
    }

    /// 获取运行中任务
    ///
    /// GET /api/tools/runningTasks
    #[allow(dead_code)]
    pub async fn list_running_tasks(&self) -> Result<Vec<RunningTask>, ProxyError> {
        if !self.enabled {
            return Err(ProxyError::ToolApiUnavailable(
                "tool_api is disabled".to_string(),
            ));
        }

        let url = format!("{}/api/tools/runningTasks", self.base_url);
        debug!("tool_api running tasks: {}", url);

        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| ProxyError::ToolApiUnavailable(format!("list tasks failed: {}", e)))?;

        if !resp.status().is_success() {
            return Err(ProxyError::ToolApiUnavailable(format!(
                "list tasks returned {}",
                resp.status()
            )));
        }

        let body: Value = resp
            .json()
            .await
            .map_err(|e| ProxyError::ToolApiUnavailable(format!("parse tasks response: {}", e)))?;

        let data = body
            .get("data")
            .and_then(|d| d.get("tasks"))
            .or_else(|| body.get("tasks"))
            .or_else(|| body.as_array().map(|_| &body))
            .ok_or_else(|| {
                ProxyError::ToolApiUnavailable("invalid running tasks response format".to_string())
            })?;

        let tasks = data
            .as_array()
            .ok_or_else(|| {
                ProxyError::ToolApiUnavailable("running tasks data is not an array".to_string())
            })?
            .iter()
            .filter_map(|t| serde_json::from_value::<RunningTask>(t.clone()).ok())
            .collect();

        Ok(tasks)
    }
}
