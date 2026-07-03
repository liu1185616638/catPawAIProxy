//! 上游 LLM API HTTP 客户端
//!
//! 参考 JoyCodeProxy pkg/joycode/client.go 的设计：
//! - prepareBody: 注入 tenant/client/clientVersion 等元数据字段
//! - headers: 注入 ptKey/loginType/source-type 等认证头
//! - Post / PostStream: 支持非流式和流式（SSE）两种请求模式
//! - gzip 解压支持

use crate::catpaw_state::AuthManager;
use crate::config::Config;
use crate::error::ProxyError;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, info, warn};

/// CatPaw 后端在 SSE 流中返回的错误信息
///
/// CatPaw 后端可能以 HTTP 200 + SSE 流的方式返回错误，
/// 错误信号嵌入在 SSE chunk 的 JSON 字段中或 content 文本中。
#[derive(Debug, Clone)]
pub struct CatpawStreamError {
    /// 错误消息文本
    pub message: String,
    /// 是否可重试
    pub retryable: bool,
}

/// 检测 CatPaw SSE chunk 中是否包含错误信号
///
/// CatPaw 后端可能通过以下方式在 SSE 流中返回错误：
///
/// 1. **JSON 字段方式**（结构化错误）：
///    - `code` 字段为非零值（如 500、1 等）
///    - `errorMsg` / `error` / `message` / `errorMessage` 字段包含错误描述
///
/// 2. **content 文本方式**（非结构化错误）：
///    - `content` 字段包含 "Turn execution failed" 等错误关键词
///    - 同时包含 `reason=` 和 `retryable=` 等结构化错误标记
///
/// 返回 `Some(CatpawStreamError)` 表示检测到错误，
/// 返回 `None` 表示 chunk 不包含错误信号。
pub fn detect_catpaw_error(chunk: &Value) -> Option<CatpawStreamError> {
    // 1. 检查 JSON 字段方式的结构化错误
    // CatPaw 后端可能返回 code/errorCode + errorMsg/error/message
    let code = chunk
        .get("code")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let error_code = chunk
        .get("errorCode")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    if code != 0 || error_code != 0 {
        // 非零 code/errorCode 表示错误
        let message = chunk
            .get("errorMsg")
            .or_else(|| chunk.get("error"))
            .or_else(|| chunk.get("message"))
            .or_else(|| chunk.get("errorMessage"))
            .and_then(|v| v.as_str())
            .unwrap_or("上游返回未知错误")
            .to_string();

        let retryable = chunk
            .get("retryable")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        return Some(CatpawStreamError { message, retryable });
    }

    // 也检查独立的 error/message 字段（无 code 但有 error 字段）
    if let Some(err_msg) = chunk
        .get("errorMsg")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        let retryable = chunk
            .get("retryable")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        return Some(CatpawStreamError {
            message: err_msg.to_string(),
            retryable,
        });
    }

    // 2. 检查 content 文本中是否包含错误标记
    // CatPaw 后端有时将错误信息直接放在 content 字段中
    if let Some(content) = chunk.get("content").and_then(|v| v.as_str()) {
        if let Some(err) = detect_error_in_content(content) {
            return Some(err);
        }
    }

    None
}

/// 检测文本内容是否是 CatPaw 后端返回的错误消息
///
/// CatPaw 后端的错误内容通常具有以下特征：
/// - 包含 "Turn execution failed" 或 "execution failed" 等关键词
/// - 包含 `provider=`、`model=`、`request=`、`reason=`、`retryable=` 等结构化字段
/// - 或者是简短的错误描述
fn detect_error_in_content(content: &str) -> Option<CatpawStreamError> {
    let trimmed = content.trim();

    // 检查是否包含 CatPaw 错误标记
    let has_execution_failed = trimmed.contains("Turn execution failed")
        || trimmed.contains("execution failed");
    let has_reason_field = trimmed.contains("reason=");
    let has_retryable_field = trimmed.contains("retryable=");

    // 强匹配：同时包含 execution failed + reason= + retryable=
    if has_execution_failed && has_reason_field && has_retryable_field {
        let retryable = trimmed
            .contains("retryable=true")
            || trimmed.contains("retryable= true");
        return Some(CatpawStreamError {
            message: trimmed.to_string(),
            retryable,
        });
    }

    // 中等匹配：包含 execution failed + reason=
    if has_execution_failed && has_reason_field {
        let retryable = trimmed.contains("retryable=true");
        return Some(CatpawStreamError {
            message: trimmed.to_string(),
            retryable,
        });
    }

    None
}


/// 上游 LLM API 客户端
///
/// 封装了 reqwest::Client，提供针对 CatPaw 后端的定制化请求逻辑。
/// 所有请求会自动注入配置中定义的 headers 和 body_extra 字段。
///
/// 认证 token 通过 `AuthManager` 管理，支持运行时刷新：
/// - `watch_state` 后台任务定期更新 token
/// - 当上游返回 401 时，自动触发 `refresh_from_db()` 并重试
#[derive(Clone)]
pub struct UpstreamClient {
    /// 内部 HTTP 客户端（连接池复用）
    http: Client,
    /// 配置引用（不可变部分：URL、超时、body_extra 等）
    config: Arc<Config>,
    /// 运行时可变的认证状态管理器
    auth_manager: Arc<AuthManager>,
}

impl UpstreamClient {
    /// 创建新的上游客户端
    pub fn new(config: Arc<Config>, auth_manager: Arc<AuthManager>) -> Result<Self, ProxyError> {
        let pool_size = config.upstream.connection_pool_size.max(1);
        let timeout = Duration::from_secs(config.upstream.timeout.max(60));

        let http = Client::builder()
            .timeout(timeout)
            .pool_max_idle_per_host(pool_size as usize)
            .pool_idle_timeout(Duration::from_secs(90))
            .gzip(true)
            .deflate(true)
            .user_agent("CatPawAI-Proxy/0.1.0")
            .build()
            .map_err(|e| ProxyError::Internal(format!("Failed to build HTTP client: {}", e)))?;

        Ok(Self {
            http,
            config,
            auth_manager,
        })
    }

    /// 获取配置引用
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// 准备请求体：将额外字段注入到 body 中
    ///
    /// 对标 JoyCodeProxy client.prepareBody()：
    /// 注入 tenant, orgFullName, userId, client, clientVersion, language 等字段。
    fn prepare_body(&self, body: Value) -> Value {
        let mut body = body;
        if let Some(obj) = body.as_object_mut() {
            for (k, v) in &self.config.upstream.body_extra {
                obj.entry(k.clone()).or_insert(v.clone());
            }
        }
        body
    }

    /// 构建带认证头和自定义 headers 的请求 builder
    ///
    /// 在 CatPaw 认证模式下，如果加密已启用，会加密请求体并添加 encrypted-key 头。
    ///
    /// **认证 token 从 `AuthManager` 实时读取**，确保使用最新的 token。
    fn build_request(&self, url: &str, body: &Value) -> RequestBuilder {
        // 从 AuthManager 获取实时认证状态
        let auth = self.auth_manager.current();
        let is_catpaw = auth.is_catpaw_mode() && auth.is_configured();

        // CatPaw 认证模式：加密请求体
        if is_catpaw {
            let catpaw_headers = crate::catpaw_state::build_catpaw_headers(&auth);

            // 检查是否需要加密
            let need_encrypt = crate::catpaw_crypto::should_encrypt(
                &auth.auth_mode,
                !auth.access_token.is_empty(),
            );

            if need_encrypt {
                if let Some(crypto) = crate::catpaw_crypto::get_crypto() {
                    let body_str = serde_json::to_string(body).unwrap_or_default();
                    match crypto.encrypt_request(&body_str) {
                        Ok((encrypted_body, encrypted_key)) => {
                            debug!("CatPaw request encrypted, body length: {}", encrypted_body.len());
                            let mut req = self
                                .http
                                .post(url)
                                .header("Content-Type", "application/json")
                                .header("encrypted-key", encrypted_key)
                                .body(encrypted_body);

                            // 注入 CatPaw 认证头（跳过 Content-Type，已设置）
                            for (key, value) in catpaw_headers {
                                if key.eq_ignore_ascii_case("Content-Type") {
                                    continue;
                                }
                                req = req.header(key, value);
                            }

                            // SSE 相关头
                            req = req
                                .header("Accept", "text/event-stream")
                                .header("Cache-Control", "no-cache")
                                .header("Connection", "keep-alive");

                            return req;
                        }
                        Err(e) => {
                            warn!("Failed to encrypt CatPaw request, falling back to plaintext: {}", e);
                        }
                    }
                } else {
                    warn!("CatPaw encryption required but crypto client not available, sending plaintext");
                }
            }

            // 不加密或加密失败：发送明文 JSON
            let mut req = self.http.post(url).json(body);
            for (key, value) in catpaw_headers {
                req = req.header(key, value);
            }
            req = req
                .header("Accept", "text/event-stream")
                .header("Cache-Control", "no-cache")
                .header("Connection", "keep-alive");
            req
        } else {
            // 标准模式：注入配置中定义的所有自定义 headers
            let mut req = self.http.post(url).json(body);
            for (key, value) in &self.config.upstream.headers {
                req = req.header(key, value);
            }
            req
        }
    }

        /// 非流式请求
    ///
    /// 发送请求到上游 API，返回完整的 JSON 响应。
    /// 对标 JoyCodeProxy client.Post() 方法。
    /// 在 CatPaw 模式下自动解密响应体。
    ///
    /// 注意：CatPaw 后端即使对非流式请求也返回 SSE 格式，
    /// 需要将所有 SSE chunk 合并为单个 completion 响应。
    pub async fn post(&self, url: &str, body: Value) -> Result<Value, ProxyError> {
        let prepared_body = self.prepare_body(body);
        info!(
            "========== [上游发送(非流式)] POST {} | body keys: {:?}",
            url,
            prepared_body.as_object().map(|o| o.keys().collect::<Vec<_>>())
        );
        debug!(
            "[上游发送(非流式)] 完整请求体:\n{}",
            serde_json::to_string_pretty(&prepared_body).unwrap_or_else(|_| format!("{:?}", prepared_body))
        );

        let max_retries = self.config.upstream.max_retries.max(1);
        let mut last_err: Option<ProxyError> = None;
        let mut auth_refreshed = false;

        for attempt in 1..=max_retries {
            let req = self.build_request(url, &prepared_body);

            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    info!("[上游响应(非流式)] status={}, attempt={}/{}", status, attempt, max_retries);
                    if status.is_success() {
                        // CatPaw 模式：响应可能是加密的 SSE 文本
                        let is_catpaw = self.auth_manager.is_catpaw_mode()
                            && self.auth_manager.is_configured();
                        if is_catpaw {
                            let encrypted_key = resp
                                .headers()
                                .get("encrypted-key")
                                .and_then(|v| v.to_str().ok())
                                .unwrap_or("")
                                .to_string();

                            let text = resp.text().await.unwrap_or_default();
                            info!(
                                "[上游响应(非流式)] CatPaw 原始 SSE 文本长度={}, encrypted_key={}",
                                text.len(),
                                if encrypted_key.is_empty() { "(无)" } else { "有" }
                            );

                            // 解密 SSE 文本（如果需要）
                            let decrypted_text = if !encrypted_key.is_empty() {
                                if let Some(crypto) = crate::catpaw_crypto::get_crypto() {
                                    // 逐行解密 SSE data
                                    self.decrypt_sse_text(&text, &encrypted_key, crypto)
                                } else {
                                    text
                                }
                            } else {
                                text
                            };

                            // 解析 SSE 文本并合并为单个 completion
                            let completion = self.parse_sse_to_completion(&decrypted_text);

                            // 检查是否是 CatPaw 流错误响应
                            if completion.get("error").is_some() {
                                let err_msg = completion
                                    .get("error")
                                    .and_then(|e| e.get("message"))
                                    .and_then(|m| m.as_str())
                                    .unwrap_or("上游返回未知错误");
                                info!(
                                    "[上游响应(非流式)] CatPaw 流错误: {}",
                                    err_msg
                                );
                                return Err(ProxyError::UpstreamError(err_msg.to_string()));
                            }

                            info!(
                                "[上游响应(非流式)] SSE 合并为 completion, content_len={}, model={}",
                                completion.get("choices").and_then(|c| c.get(0)).and_then(|c| c.get("message")).and_then(|m| m.get("content")).and_then(|c| c.as_str()).map(|s| s.len()).unwrap_or(0),
                                completion.get("model").and_then(|m| m.as_str()).unwrap_or("(none)")
                            );
                            return Ok(completion);
                        }

                        // 标准模式：直接解析 JSON
                        match resp.json::<Value>().await {
                            Ok(v) => {
                                info!("[上游响应(非流式)] JSON 解析成功");
                                return Ok(v);
                            }
                            Err(e) => {
                                error!("upstream response JSON parse error: {}", e);
                                last_err = Some(ProxyError::UpstreamError(format!(
                                    "invalid JSON response: {}", e
                                )));
                            }
                        }
                    } else {
                        let body_text = resp.text().await.unwrap_or_default();
                        let truncated = truncate(&body_text, 500);

                        // ===== 401 自动刷新 =====
                        // 当上游返回 401 Unauthorized 时，尝试从 CatPawAI 状态数据库
                        // 重新导入认证信息并重试。每轮调用最多刷新一次，避免死循环。
                        if status == StatusCode::UNAUTHORIZED && !auth_refreshed {
                            warn!(
                                "upstream returned 401 (non-stream), attempting auth refresh from CatPawAI state DB..."
                            );
                            match self.auth_manager.refresh_from_db() {
                                Ok(()) => {
                                    if self.auth_manager.is_configured() {
                                        info!("Auth refreshed, retrying non-stream request...");
                                        auth_refreshed = true;
                                        continue;
                                    }
                                }
                                Err(e) => {
                                    warn!("Auth refresh failed: {}", e);
                                }
                            }
                        }

                        error!(
                            "upstream non-200: status={}, body={}",
                            status, truncated
                        );

                        let err = ProxyError::UpstreamError(format!(
                            "API error {}: {}",
                            status,
                            truncated
                        ));

                        // 上下文超限错误不需要重试
                        if err.is_context_limit() {
                            return Err(ProxyError::ContextLimitExceeded(body_text));
                        }

                        last_err = Some(err);
                    }
                }
                Err(e) => {
                    error!(
                        "upstream request attempt {}/{} failed: {}",
                        attempt, max_retries, e
                    );
                    last_err = Some(ProxyError::from(e));
                }
            }

            if attempt < max_retries {
                let delay = Duration::from_millis(500 * attempt as u64);
                tokio::time::sleep(delay).await;
            }
        }

        Err(last_err.unwrap_or_else(|| ProxyError::UpstreamError("unknown error".into())))
    }

    /// 流式 SSE 请求
    ///
    /// 发送请求到上游 API，返回 SSE 流式响应。
    /// 对标 JoyCodeProxy client.PostStream() 方法。
    ///
    /// **401 自动刷新**：当上游返回 401 时，自动从 CatPawAI 状态数据库
    /// 重新导入认证信息并重试请求（每轮调用最多刷新一次）。
    pub async fn post_stream(&self, url: &str, body: Value) -> Result<Response, ProxyError> {
        let prepared_body = self.prepare_body(body);
        info!(
            "========== [上游发送(流式)] POST {} | body keys: {:?}",
            url,
            prepared_body.as_object().map(|o| o.keys().collect::<Vec<_>>())
        );
        debug!(
            "[上游发送(流式)] 完整请求体:\n{}",
            serde_json::to_string_pretty(&prepared_body).unwrap_or_else(|_| format!("{:?}", prepared_body))
        );

        let max_retries = self.config.upstream.max_retries.max(1);
        let mut last_err: Option<ProxyError> = None;
        let mut auth_refreshed = false;

        for attempt in 1..=max_retries {
            let req = self.build_request(url, &prepared_body);

            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    info!("[上游响应(流式)] status={}, attempt={}/{}", status, attempt, max_retries);
                    if status.is_success() {
                        info!("[上游响应(流式)] 连接成功, 开始接收 SSE 流");
                        return Ok(resp);
                    } else {
                        let body_text = resp.text().await.unwrap_or_default();
                        let truncated = truncate(&body_text, 500);

                        // ===== 401 自动刷新 =====
                        // 当上游返回 401 Unauthorized 时，尝试从 CatPawAI 状态数据库
                        // 重新导入认证信息并重试。每轮调用最多刷新一次，避免死循环。
                        if status == StatusCode::UNAUTHORIZED && !auth_refreshed {
                            warn!(
                                "upstream stream returned 401, attempting auth refresh from CatPawAI state DB..."
                            );
                            match self.auth_manager.refresh_from_db() {
                                Ok(()) => {
                                    if self.auth_manager.is_configured() {
                                        info!("Auth refreshed, retrying stream request...");
                                        auth_refreshed = true;
                                        continue;
                                    }
                                }
                                Err(e) => {
                                    warn!("Auth refresh failed: {}", e);
                                }
                            }
                        }

                        error!(
                            "upstream stream non-200: status={}, body={}",
                            status, truncated
                        );

                        let err = ProxyError::UpstreamError(format!(
                            "API error {}: {}",
                            status, truncated
                        ));

                        if err.is_context_limit() {
                            return Err(ProxyError::ContextLimitExceeded(body_text));
                        }

                        last_err = Some(err);
                    }
                }
                Err(e) => {
                    error!(
                        "upstream stream connect attempt {}/{} failed: {}",
                        attempt, max_retries, e
                    );
                    last_err = Some(ProxyError::from(e));
                }
            }

            if attempt < max_retries {
                let delay = Duration::from_millis(500 * attempt as u64);
                tokio::time::sleep(delay).await;
            }
        }

        Err(last_err.unwrap_or_else(|| ProxyError::UpstreamError("unknown error".into())))
    }

    /// 解密 SSE 文本中的每个 data: 行
    ///
    /// 对标 catpawai-client.js parseSseText() + parseSsePayload()
    fn decrypt_sse_text(
        &self,
        text: &str,
        encrypted_key: &str,
        crypto: &crate::catpaw_crypto::CatpawCrypto,
    ) -> String {
        text.lines()
            .filter_map(|line| {
                let trimmed = line.trim();
                if !trimmed.starts_with("data:") {
                    return None;
                }
                let data = trimmed.strip_prefix("data:").unwrap_or("").trim();
                if data.is_empty() || data == "[DONE]" {
                    return Some(format!("data: {}\n\n", data));
                }
                match crypto.decrypt_response(data, encrypted_key) {
                    Ok(decrypted) => Some(format!("data: {}\n\n", decrypted.trim())),
                    Err(e) => {
                        debug!("Failed to decrypt SSE line: {}", e);
                        None
                    }
                }
            })
            .collect()
    }

    /// 将 SSE 文本解析并合并为单个 OpenAI completion 响应
    ///
    /// 对标 catpawai-client.js toOpenAiCompletion()
    ///
    /// 同时检测 CatPaw 后端在 SSE 流中返回的错误信号，
    /// 如果检测到错误，返回包含 error 字段的 JSON 响应。
    fn parse_sse_to_completion(&self, text: &str) -> Value {
        let mut chunks: Vec<Value> = Vec::new();
        // CatPaw 后端发送累积内容，只保留最后一条即可
        let mut last_cumulative_content = String::new();
        let mut last_chunk: Value = json!({});
        let mut finish_reason: Option<String> = None;
        let mut usage: Option<Value> = None;
        let mut accumulated_tool_calls: Vec<Value> = Vec::new();
        let mut sse_line_count: usize = 0;
        let mut stream_error: Option<CatpawStreamError> = None;

        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with("data:") {
                continue;
            }
            let data = trimmed.strip_prefix("data:").unwrap_or("").trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }

            let chunk: Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };

            sse_line_count += 1;

            // ===== 错误检测 =====
            // CatPaw 后端可能以 HTTP 200 + SSE 流的方式返回错误，
            // 错误信号嵌入在 SSE chunk 的 JSON 字段中或 content 文本中。
            if stream_error.is_none() {
                if let Some(err) = detect_catpaw_error(&chunk) {
                    error!(
                        "[parse_sse_to_completion] 检测到 CatPaw 流错误: message={}, retryable={}",
                        err.message, err.retryable
                    );
                    stream_error = Some(err);
                    // 不继续处理内容，直接跳出循环
                    break;
                }
            }

            // 提取内容
            // CatPaw 原生格式：content 字段是累积内容（包含之前所有文本）
            // 标准格式：choices[0].delta.content 是增量内容，需要拼接
            let content = chunk
                .get("content")
                .and_then(|v| v.as_str())
                .map(String::from);

            if let Some(content) = content {
                if content != "[DONE]" && !content.is_empty() {
                    // CatPaw 累积内容：直接替换，最后一条就是完整内容
                    last_cumulative_content = content;
                }
            } else {
                // 尝试标准 OpenAI 格式（增量内容需要拼接）
                let delta_content = chunk
                    .get("choices")
                    .and_then(|c| c.get(0))
                    .and_then(|c| c.get("delta"))
                    .and_then(|d| d.get("content"))
                    .and_then(|v| v.as_str())
                    .map(String::from);

                if let Some(dc) = delta_content {
                    if dc != "[DONE]" && !dc.is_empty() {
                        last_cumulative_content.push_str(&dc);
                    }
                }
            }

            // 提取 tool_calls（多种格式）
            // 1. CatPaw 原生格式：top-level toolCalls / tool_calls
            if let Some(tc) = chunk
                .get("toolCalls")
                .or_else(|| chunk.get("tool_calls"))
                .and_then(|v| v.as_array())
            {
                accumulate_tool_calls(&mut accumulated_tool_calls, tc);
            }

            // 2. 标准流式格式：choices[0].delta.tool_calls（增量）
            if let Some(choices) = chunk.get("choices").and_then(|c| c.as_array()) {
                if let Some(first) = choices.first() {
                    if let Some(tc) = first
                        .get("delta")
                        .and_then(|d| d.get("tool_calls"))
                        .and_then(|t| t.as_array())
                    {
                        accumulate_tool_calls(&mut accumulated_tool_calls, tc);
                    }
                    // 3. 标准非流式格式：choices[0].message.tool_calls（完整）
                    if let Some(tc) = first
                        .get("message")
                        .and_then(|m| m.get("tool_calls"))
                        .and_then(|t| t.as_array())
                    {
                        // 完整的 tool_calls，直接替换
                        accumulated_tool_calls = tc.iter().cloned().collect();
                    }
                }
            }

            // 提取 finish_reason（兼容 camelCase 和 snake_case）
            if let Some(fr) = chunk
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
            {
                finish_reason = Some(fr.to_string());
            }

            // 提取 usage
            if let Some(u) = chunk.get("usage") {
                usage = Some(u.clone());
            }

            last_chunk = chunk.clone();
            chunks.push(chunk);
        }

        let has_tool_calls = !accumulated_tool_calls.is_empty();

        // ===== 错误处理 =====
        // 如果在 SSE 流中检测到 CatPaw 错误信号，返回包含 error 字段的 JSON 响应。
        // 上层 handler 会检查这个 error 字段并返回适当的错误响应给客户端。
        if let Some(ref err) = stream_error {
            error!(
                "[parse_sse_to_completion] 返回错误响应: message={}, retryable={}",
                err.message, err.retryable
            );
            return json!({
                "error": {
                    "type": "api_error",
                    "message": err.message,
                    "retryable": err.retryable,
                }
            });
        }

        // 工具调用模拟：检查累积内容中是否包含 <tool_call> 标签
        // CatPaw 后端不支持标准 OpenAI tools，工具定义被注入到 system prompt 中，
        // 模型用 <tool_call>...</tool_call> 格式输出工具调用。
        if !has_tool_calls {
            if let Some(parsed) = crate::tool_call_sim::parse_tool_calls(&last_cumulative_content) {
                if !parsed.tool_calls.is_empty() {
                    accumulated_tool_calls = parsed.tool_calls;
                    // 用标签前的文本替换完整内容（去掉 <tool_call> 标签部分）
                    last_cumulative_content = parsed.text_before;
                    info!(
                        "[parse_sse_to_completion] 检测到模拟工具调用: {} 个, 文本内容长度={}",
                        accumulated_tool_calls.len(),
                        last_cumulative_content.len()
                    );
                }
            }
        }

        // 重新检查 has_tool_calls（可能被模拟工具调用设置了）
        let has_tool_calls = !accumulated_tool_calls.is_empty();

        // 如果有 tool_calls 但 finish_reason 未设置，默认为 "tool_calls"
        let final_finish_reason = finish_reason.unwrap_or_else(|| {
            if has_tool_calls {
                "tool_calls".to_string()
            } else {
                "stop".to_string()
            }
        });

        info!(
            "[parse_sse_to_completion] 共处理 {} 条 SSE data 行, 最终 content 长度={}, finish_reason={}, has_tool_calls={}",
            sse_line_count,
            last_cumulative_content.len(),
            final_finish_reason,
            has_tool_calls
        );

        let content = last_cumulative_content;
        let id = last_chunk
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("chatcmpl-catpaw")
            .to_string();
        let created = last_chunk
            .get("created")
            .and_then(|v| v.as_i64())
            .unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64
            });
        // 优先使用后端 SSE 中返回的 model 字段（后端实际使用的模型）。
        // 如果后端没有返回 model，则不设置 model 字段，
        // 由上层 translate_response 使用用户请求的模型名作为回退值。
        let backend_model = last_chunk
            .get("model")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());

        // 构建 message：包含 content 和可能的 tool_calls
        let mut message = json!({
            "role": "assistant",
            "content": content,
        });
        if has_tool_calls {
            message["tool_calls"] = json!(accumulated_tool_calls);
            // 如果有 tool_calls 但 content 为空，设为 null（符合 OpenAI 规范）
            if content.is_empty() {
                message["content"] = Value::Null;
            }
        }

        let mut result = json!({
            "id": id,
            "object": "chat.completion",
            "created": created,
            "choices": [{
                "index": 0,
                "message": message,
                "finish_reason": final_finish_reason,
            }],
        });

        if let Some(m) = backend_model {
            result["model"] = json!(m);
        }

        if let Some(usage) = usage {
            result["usage"] = usage;
        }

        let _ = chunks; // suppress unused warning
        result
    }

    /// 请求模型列表
    ///
    /// 对标 JoyCodeProxy client.ListModels() 方法。
    pub async fn list_models(&self) -> Result<Vec<ModelInfo>, ProxyError> {
        let url = self.config.upstream_models_url();
        let resp = self.post(&url, serde_json::json!({})).await?;

        let data = resp
            .get("data")
            .and_then(|d| d.as_array())
            .ok_or_else(|| {
                ProxyError::UpstreamError("unexpected models response format: missing data array".into())
            })?;

        let models = data
            .iter()
            .filter_map(|item| serde_json::from_value::<ModelInfo>(item.clone()).ok())
            .collect();

        Ok(models)
    }
}

/// 上游模型信息
///
/// 对标 JoyCodeProxy pkg/joycode/types.go ModelInfo
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ModelInfo {
    #[serde(default)]
    pub label: String,
    #[serde(default, rename = "chatApiModel")]
    pub chat_api_model: String,
    #[serde(default, rename = "maxTotalTokens")]
    pub max_total_tokens: u64,
    #[serde(default, rename = "respMaxTokens")]
    pub resp_max_tokens: u64,
    #[serde(default)]
    pub temperature: f64,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default, rename = "supportStream")]
    pub support_stream: bool,
    #[serde(default, rename = "modelId")]
    pub model_id: String,
}

/// 累积 tool_calls 增量
///
/// OpenAI 流式格式中，tool_calls 分多块返回：
/// - 首块包含 id、type、function.name，arguments 为空或部分
/// - 后续块只包含 function.arguments 的增量片段
///
/// 此函数按 index 累积这些增量，合并为完整的 tool_calls 数组。
fn accumulate_tool_calls(accumulated: &mut Vec<Value>, new_calls: &[Value]) {
    for call in new_calls {
        let index = call
            .get("index")
            .and_then(|i| i.as_u64())
            .unwrap_or(0) as usize;
        while accumulated.len() <= index {
            accumulated.push(json!({}));
        }
        let existing = &mut accumulated[index];

        // 合并 id（首次出现时设置）
        if let Some(id) = call.get("id") {
            if !id.is_null() {
                existing["id"] = id.clone();
            }
        }
        // 合并 type
        if let Some(t) = call.get("type") {
            if !t.is_null() {
                existing["type"] = t.clone();
            }
        }
        // 合并 function
        if let Some(func) = call.get("function") {
            if existing.get("function").is_none() {
                existing["function"] = json!({});
            }
            // 合并 name（首次出现时设置）
            if let Some(name) = func.get("name") {
                if !name.is_null() {
                    existing["function"]["name"] = name.clone();
                }
            }
            // 累积 arguments（增量拼接）
            if let Some(args) = func.get("arguments").and_then(|a| a.as_str()) {
                let current = existing["function"]
                    .get("arguments")
                    .and_then(|a| a.as_str())
                    .unwrap_or("");
                existing["function"]["arguments"] = json!(format!("{}{}", current, args));
            }
        }
    }
}

fn truncate(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        let boundary = s.floor_char_boundary(max_len);
        format!("{}...", &s[..boundary])
    }
}
