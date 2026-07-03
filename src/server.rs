//! HTTP 服务器设置和路由
//!
//! 对标 JoyCodeProxy serve.go 中的路由注册逻辑。
//! 使用 axum 框架搭建 HTTP 服务器，注册所有 API 端点。

use crate::anthropic::handler as anthropic_handler;
use crate::catpaw_state::AuthManager;
use crate::config::Config;
use crate::openai::handler as openai_handler;
use crate::tool_api::client::ToolApiClient;
use crate::upstream::client::UpstreamClient;
use axum::routing::{get, post};
use axum::Router;
use std::sync::Arc;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::info;

/// 全局应用状态
///
/// 在所有请求处理器之间共享。
#[derive(Clone)]
pub struct AppState {
    /// 配置
    pub config: Arc<Config>,
    /// 上游 LLM API 客户端
    pub upstream: UpstreamClient,
    /// CatPaw ToolApi 客户端
    #[allow(dead_code)]
    pub tool_api: ToolApiClient,
    /// 运行时认证状态管理器（支持 token 刷新）
    #[allow(dead_code)]
    pub auth_manager: Arc<AuthManager>,
}

/// 构建并返回完整的路由器
pub fn build_router(state: AppState) -> Router {
    let cors = if state.config.server.cors {
        CorsLayer::new()
            .allow_origin(Any)
            .allow_methods(Any)
            .allow_headers(Any)
    } else {
        CorsLayer::new()
    };

    Router::new()
        // OpenAI 兼容端点
        .route("/v1/chat/completions", post(openai_handler::handle_chat_completions))
        .route("/v1/models", get(openai_handler::handle_models))
        // Anthropic 兼容端点
        .route("/v1/messages", post(anthropic_handler::handle_messages))
        // 健康检查
        .route("/health", get(openai_handler::handle_health))
        // CORS 预检
        .layer(cors)
        // 请求追踪
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// 启动 HTTP 服务器
pub async fn serve(config: Config, auth_manager: Arc<AuthManager>) -> anyhow::Result<()> {
    let config = Arc::new(config);

    let upstream = UpstreamClient::new(config.clone(), auth_manager.clone())?;
    let tool_api = ToolApiClient::new(&config);

    let state = AppState {
        config: config.clone(),
        upstream,
        tool_api,
        auth_manager: auth_manager.clone(),
    };

    let addr = format!("{}:{}", config.server.host, config.server.port);
    let router = build_router(state);

    info!("CatPaw AI Proxy starting on http://{}", addr);
    print_banner(&addr, &config);

    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to bind to {}: {}", addr, e))?;

    axum::serve(listener, router)
        .await
        .map_err(|e| anyhow::anyhow!("Server error: {}", e))?;

    Ok(())
}

/// 打印启动横幅
fn print_banner(addr: &str, config: &Config) {
    println!();
    println!("  CatPaw AI Proxy v{}", env!("CARGO_PKG_VERSION"));
    println!("  ─────────────────────────────────────────────────");
    println!();
    println!("  Endpoints:");
    println!("    POST /v1/chat/completions  — Chat (OpenAI format)");
    println!("    POST /v1/messages          — Chat (Anthropic/Claude Code format)");
    println!("    GET  /v1/models            — Model list");
    println!("    GET  /health               — Health check");
    println!();
    println!("  Upstream:");
    println!("    {}", config.upstream.base_url);
    println!();
    println!("  Tool API (CatPaw IDE):");
    if config.tool_api.enabled {
        println!("    {} [enabled]", config.tool_api.base_url);
    } else {
        println!("    {} [disabled]", config.tool_api.base_url);
    }
    println!();
    println!("  Claude Code setup:");
    println!("    export ANTHROPIC_BASE_URL=http://{}", addr);
    println!("    export ANTHROPIC_API_KEY=catpaw");
    println!();
    println!("  OpenAI setup:");
    println!("    export OPENAI_BASE_URL=http://{}", addr);
    println!("    export OPENAI_API_KEY=catpaw");
    println!();
}
