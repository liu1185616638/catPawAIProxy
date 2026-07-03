//! 配置管理模块
//!
//! 负责加载和解析 TOML 配置文件，支持环境变量覆盖。
//! 参考 JoyCodeProxy 的 store.Settings 模式，提供全局配置访问。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

/// 顶层配置结构
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub server: ServerConfig,
    pub upstream: UpstreamConfig,
    pub tool_api: ToolApiConfig,
    pub models: ModelsConfig,
    pub logging: LoggingConfig,
    /// CatPaw 认证配置（从 CatPawAI IDE 本地状态导入）
    #[serde(default)]
    pub catpaw_auth: crate::catpaw_state::CatpawAuthConfig,
}

/// HTTP 服务器配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    #[serde(default = "default_true")]
    pub cors: bool,
}

/// 上游 LLM API 配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamConfig {
    pub base_url: String,
    pub chat_completions_path: String,
    pub models_path: String,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_pool_size")]
    pub connection_pool_size: u32,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default)]
    pub body_extra: HashMap<String, serde_json::Value>,
}

/// CatPaw ToolApiServer 集成配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolApiConfig {
    pub base_url: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_tool_timeout")]
    pub timeout: u64,
}

/// 模型配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsConfig {
    #[serde(default)]
    pub default_model: String,
    #[serde(default)]
    pub known_models: Vec<String>,
}

/// 日志配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggingConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default)]
    pub json: bool,
}

impl Config {
    /// 从 TOML 文件加载配置
    pub fn from_file<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let content = std::fs::read_to_string(&path).map_err(|e| {
            anyhow::anyhow!("Failed to read config file {:?}: {}", path.as_ref(), e)
        })?;
        let mut config: Config = toml::from_str(&content)
            .map_err(|e| anyhow::anyhow!("Failed to parse config TOML: {}", e))?;

        // 应用环境变量覆盖
        config.apply_env_overrides();
        Ok(config)
    }

    /// 使用默认值创建配置
    pub fn default_config() -> Self {
        let mut config = Config {
            server: ServerConfig {
                host: "0.0.0.0".to_string(),
                port: 34892,
                cors: true,
            },
            upstream: UpstreamConfig {
                base_url: "https://api-ai.jd.com".to_string(),
                chat_completions_path: "/api/saas/openai/v1/chat/completions".to_string(),
                models_path: "/api/saas/models/v1/modelList".to_string(),
                timeout: 1800,
                max_retries: 3,
                connection_pool_size: 20,
                headers: HashMap::new(),
                body_extra: HashMap::new(),
            },
            tool_api: ToolApiConfig {
                base_url: "http://127.0.0.1:3003".to_string(),
                enabled: false,
                timeout: 120,
            },
            models: ModelsConfig {
                default_model: "JoyAI-Code".to_string(),
                known_models: vec![
                    "JoyAI-Code".into(),
                    "Claude-Opus-4.7".into(),
                    "MiniMax-M2.7".into(),
                    "Kimi-K2.6".into(),
                    "Kimi-K2.5".into(),
                    "GLM-5.1".into(),
                    "GLM-5".into(),
                    "GLM-4.7".into(),
                    "Doubao-Seed-2.0-pro".into(),
                ],
            },
            logging: LoggingConfig {
                level: "info".to_string(),
                json: false,
            },
            catpaw_auth: crate::catpaw_state::CatpawAuthConfig::default(),
        };
        config.apply_env_overrides();
        config
    }

    /// 从 .env 文件加载 CatPaw 认证配置
    ///
    /// 对标 catpawai-proxy 的 dotenv 加载机制
    pub fn load_env_file(&mut self, env_path: &Path) {
        if !env_path.exists() {
            return;
        }
        let content = match std::fs::read_to_string(env_path) {
            Ok(c) => c,
            Err(_) => return,
        };

        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(eq_pos) = line.find('=') {
                let key = line[..eq_pos].trim();
                let value = line[eq_pos + 1..].trim();
                self.apply_env_kv(key, value);
            }
        }
    }

    /// 应用单个环境变量键值对
    fn apply_env_kv(&mut self, key: &str, value: &str) {
        match key {
            "HOST" => self.server.host = value.to_string(),
            "PORT" => {
                if let Ok(p) = value.parse() {
                    self.server.port = p;
                }
            }
            "CATPAWAI_OPENAI_BASE_URL" => {
                if !value.is_empty() {
                    self.upstream.base_url = value.to_string();
                }
            }
            "CATPAWAI_AUTH_MODE" => self.catpaw_auth.auth_mode = value.to_string(),
            "CATPAWAI_ACCESS_TOKEN" => self.catpaw_auth.access_token = value.to_string(),
            "CATPAWAI_MIS_ID" => self.catpaw_auth.mis_id = value.to_string(),
            "CATPAWAI_TENANT" => self.catpaw_auth.tenant = value.to_string(),
            "CATPAWAI_MODEL" => {
                if !value.is_empty() {
                    self.models.default_model = value.to_string();
                }
            }
            "CATPAWAI_IDE_VERSION" => self.catpaw_auth.ide_version = value.to_string(),
            "CATPAWAI_PLUGIN_VERSION" => self.catpaw_auth.plugin_version = value.to_string(),
            _ => {}
        }
    }

    /// 应用环境变量覆盖
    pub fn apply_env_overrides(&mut self) {
        // 服务器端口
        if let Ok(port) = std::env::var("PROXY_PORT") {
            if let Ok(p) = port.parse() {
                self.server.port = p;
            }
        }
        // 服务器主机
        if let Ok(host) = std::env::var("PROXY_HOST") {
            self.server.host = host;
        }
        // 上游 API 基础 URL
        if let Ok(url) = std::env::var("UPSTREAM_BASE_URL") {
            self.upstream.base_url = url;
        }
        // 上游认证 token（同时设置 Authorization 和 x-api-key）
        if let Ok(token) = std::env::var("UPSTREAM_API_KEY") {
            self.upstream
                .headers
                .insert("Authorization".into(), format!("Bearer {}", token));
        }
        // CatPaw 工具 API 端口
        if let Ok(port) = std::env::var("CATPAW_TOOL_API_PORT") {
            if let Ok(p) = port.parse::<u16>() {
                self.tool_api.base_url = format!("http://127.0.0.1:{}", p);
            }
        }
        // 工具 API 是否启用
        if let Ok(enabled) = std::env::var("TOOL_API_ENABLED") {
            self.tool_api.enabled = enabled == "true" || enabled == "1";
        }
        // 默认模型
        if let Ok(model) = std::env::var("DEFAULT_MODEL") {
            self.models.default_model = model;
        }
        // 日志级别
        if let Ok(level) = std::env::var("LOG_LEVEL") {
            self.logging.level = level;
        }

        // CatPaw 认证环境变量覆盖
        if let Ok(v) = std::env::var("CATPAWAI_AUTH_MODE") {
            self.catpaw_auth.auth_mode = v;
        }
        if let Ok(v) = std::env::var("CATPAWAI_ACCESS_TOKEN") {
            self.catpaw_auth.access_token = v;
        }
        if let Ok(v) = std::env::var("CATPAWAI_MIS_ID") {
            self.catpaw_auth.mis_id = v;
        }
        if let Ok(v) = std::env::var("CATPAWAI_TENANT") {
            self.catpaw_auth.tenant = v;
        }
        if let Ok(v) = std::env::var("CATPAWAI_IDE_VERSION") {
            self.catpaw_auth.ide_version = v;
        }
        if let Ok(v) = std::env::var("CATPAWAI_PLUGIN_VERSION") {
            self.catpaw_auth.plugin_version = v;
        }

        // 如果启用了 CatPaw 认证模式，自动调整上游 URL
        if self.catpaw_auth.is_catpaw_mode() && self.catpaw_auth.is_configured() {
            let tenant = if self.catpaw_auth.tenant.is_empty() {
                "5282fa6645"
            } else {
                &self.catpaw_auth.tenant
            };
            self.upstream.base_url = crate::catpaw_state::base_url_for_tenant(tenant);
            self.upstream.chat_completions_path = "/openai/stream".to_string();
        }
    }

    /// 解析模型名称：如果已知则直接返回，否则回退到默认模型
    pub fn resolve_model(&self, requested: &str) -> String {
        if self.models.known_models.iter().any(|m| m == requested) {
            return requested.to_string();
        }
        if !self.models.default_model.is_empty() {
            return self.models.default_model.clone();
        }
        "JoyAI-Code".to_string()
    }

    /// 获取上游聊天补全完整 URL
    pub fn upstream_chat_url(&self) -> String {
        format!(
            "{}{}",
            self.upstream.base_url.trim_end_matches('/'),
            self.upstream.chat_completions_path
        )
    }

    /// 是否使用 CatPaw 原生认证模式
    pub fn is_catpaw_auth(&self) -> bool {
        self.catpaw_auth.is_catpaw_mode() && self.catpaw_auth.is_configured()
    }

    /// 获取上游模型列表完整 URL
    pub fn upstream_models_url(&self) -> String {
        format!(
            "{}{}",
            self.upstream.base_url.trim_end_matches('/'),
            self.upstream.models_path
        )
    }
}

fn default_true() -> bool {
    true
}
fn default_timeout() -> u64 {
    1800
}
fn default_max_retries() -> u32 {
    3
}
fn default_pool_size() -> u32 {
    20
}
fn default_tool_timeout() -> u64 {
    120
}
fn default_log_level() -> String {
    "info".to_string()
}
