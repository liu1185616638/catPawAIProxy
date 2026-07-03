//! CatPaw AI Proxy - 主入口
//!
//! 这是一个协议翻译代理，实现 OpenAI/Anthropic API 格式与 CatPaw IDE 原生协议之间的双向翻译。
//!
//! ## 架构概述
//!
//! 客户端 (CLI / IDE): OpenAI SDK | Anthropic SDK | Claude Code | Cursor
//!                    |
//!                    v
//! +-------------------------------------------------------------------+
//! |                   CatPaw AI Proxy (Rust)                           |
//! |                                                                    |
//! |  OpenAI Handler               Anthropic Handler                    |
//! |  /v1/chat/completions         /v1/messages                         |
//! |       |                            |                               |
//! |       v                            v                               |
//! |  +-----------------------------------------------------------+    |
//! |  |         Protocol Translation Layer                        |    |
//! |  |  - Anthropic to OpenAI message conversion                |    |
//! |  |  - tool_use / tool_calls mapping                         |    |
//! |  |  - SSE event translation (OpenAI <-> Anthropic)          |    |
//! |  +-----------------------+-----------------------------------+    |
//! |                          |                                        |
//! |  +-----------------------v-----------------------------------+    |
//! |  |         Upstream Client (reqwest)                         |    |
//! |  |  - body_extra injection (tenant, client, ...)            |    |
//! |  |  - header injection (ptKey, userId, ...)                 |    |
//! |  |  - retry / timeout / gzip                                |    |
//! |  +-----------------------+-----------------------------------+    |
//! +--------------------------|----------------------------------------+
//!                            v
//!              CatPaw Backend LLM API
//!     /api/saas/openai/v1/chat/completions
//!
//!     CatPaw ToolApiServer (localhost:3003)
//!     /api/tools/execute - local tool execution
//!
//! ## 核心特性
//!
//! 1. 双向协议翻译：同时暴露 OpenAI 和 Anthropic 兼容端点
//! 2. SSE 流翻译：OpenAI SSE <-> Anthropic SSE 事件序列转换
//! 3. 工具调用映射：tool_use <-> tool_calls 格式互转
//! 4. ToolApiServer 集成：可对接 CatPaw IDE 本地工具执行服务
//! 5. 配置驱动：通过 TOML 配置文件和环境变量管理运行参数

mod anthropic;
mod catpaw_crypto;
mod catpaw_state;
mod config;
mod error;
mod openai;
mod repeat_detect;
mod server;
mod tool_api;
mod tool_call_sim;
mod upstream;

use clap::{Parser, Subcommand};
use tracing::{info, Level};
use tracing_subscriber::{fmt, EnvFilter};

/// CatPaw AI Proxy — 协议翻译代理
#[derive(Parser, Debug)]
#[command(name = "catpaw-ai-proxy")]
#[command(version = env!("CARGO_PKG_VERSION"))]
#[command(about = "Protocol translation proxy between OpenAI/Anthropic API formats and CatPaw IDE-native tool execution")]
struct Cli {
    /// 配置文件路径
    #[arg(short, long, default_value = "config/default.toml")]
    config: Option<String>,

    /// 监听地址 (覆盖配置文件)
    #[arg(short = 'H', long)]
    host: Option<String>,

    /// 监听端口 (覆盖配置文件)
    #[arg(short, long)]
    port: Option<u16>,

    /// 日志级别 (覆盖配置文件)
    #[arg(long)]
    log_level: Option<String>,

    /// .env 文件路径 (默认为项目根目录下的 .env)
    #[arg(long, default_value = ".env")]
    env_file: Option<String>,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// 启动代理服务器
    Serve {
        /// 启用 CatPaw ToolApiServer 集成
        #[arg(long)]
        enable_tool_api: bool,

        /// 启动时自动从 CatPawAI 本地状态导入认证信息
        #[arg(long)]
        auto_import: bool,

        /// 自动导入后进入 watch 模式，定期刷新认证状态（秒）
        #[arg(long)]
        watch_interval: Option<u64>,
    },
    /// 检查配置
    Config {},
    /// 检查上游连通性
    Ping {},
    /// 从 CatPawAI 本地状态导入认证信息到 .env
    ImportState {
        /// 进入 watch 模式，每隔 N 秒自动刷新（默认 30 秒）
        #[arg(long)]
        watch: bool,

        /// watch 模式的检查间隔（秒，最小 10）
        #[arg(long, default_value = "30")]
        interval: u64,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // 加载配置
    let mut config = if let Some(ref path) = cli.config {
        match config::Config::from_file(path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("Warning: Failed to load config from {}: {}", path, e);
                eprintln!("Using default configuration.");
                config::Config::default_config()
            }
        }
    } else {
        config::Config::default_config()
    };

    // 尝试从 .env 文件加载 CatPaw 认证信息
    let env_path = std::path::PathBuf::from(
        cli.env_file.as_deref().unwrap_or(".env"),
    );
    config.load_env_file(&env_path);

    // 加载 .env 后重新应用环境变量覆盖，以触发 CatPaw 认证模式的 URL 自动调整
    config.apply_env_overrides();

    // 应用 CLI 覆盖
    if let Some(host) = cli.host {
        config.server.host = host;
    }
    if let Some(port) = cli.port {
        config.server.port = port;
    }
    if let Some(level) = cli.log_level {
        config.logging.level = level;
    }

    // 初始化日志
    init_logging(&config);

    info!("CatPaw AI Proxy v{}", env!("CARGO_PKG_VERSION"));
    info!("Config loaded: host={}, port={}", config.server.host, config.server.port);

    // 处理子命令
    match cli.command {
        Some(Commands::Serve {
            enable_tool_api,
            auto_import,
            watch_interval,
        }) => {
            if enable_tool_api {
                config.tool_api.enabled = true;
                info!("Tool API integration enabled");
            }

            // 自动导入 CatPawAI 认证状态
            if auto_import {
                info!("Auto-importing CatPawAI state...");
                match catpaw_state::import_state(&env_path) {
                    Ok(state) => {
                        config.catpaw_auth = catpaw_state::CatpawAuthConfig::from(state);
                        config.apply_env_overrides();
                        info!("CatPawAI auth imported and applied to config.");
                    }
                    Err(e) => {
                        tracing::warn!("Failed to import CatPawAI state: {}", e);
                        info!("Continuing with existing config...");
                    }
                }
            }

            // 创建运行时认证状态管理器（无论是否 auto-import 都需要）
            let auth_manager = catpaw_state::AuthManager::new(config.catpaw_auth.clone());

            // 如果指定了 watch_interval，启动后台刷新任务
            if let Some(interval) = watch_interval {
                let env_path_clone = env_path.clone();
                let am = auth_manager.clone();
                tokio::spawn(async move {
                    if let Err(e) =
                        catpaw_state::watch_state_with_manager(&env_path_clone, interval, am).await
                    {
                        tracing::error!("State watch error: {}", e);
                    }
                });
                info!("State watch started with interval {}s", interval);
            }

            server::serve(config, auth_manager).await
        }
        Some(Commands::Config {}) => {
            print_config(&config);
            Ok(())
        }
        Some(Commands::Ping {}) => {
            ping_upstream(&config).await
        }
        Some(Commands::ImportState { watch, interval }) => {
            if watch {
                // watch 模式：持续监控并自动刷新
                catpaw_state::watch_state(&env_path, interval).await
            } else {
                // 单次导入模式
                match catpaw_state::import_state(&env_path) {
                    Ok(state) => {
                        println!();
                        println!("  CatPawAI State Import");
                        println!("  ─────────────────────────────────────────");
                        println!("  Token: configured (length {})", state.access_token.len());
                        println!("  MIS ID: {}", state.mis_id);
                        println!("  Tenant: {}", state.tenant);
                        println!("  Model: {}", state.model);
                        println!("  Base URL: {}", state.base_url);
                        println!("  IDE Version: {}", state.ide_version);
                        println!("  Plugin Version: {}", state.plugin_version);
                        println!();
                        println!("  .env file updated: {}", env_path.display());
                        println!();
                        println!("  Next steps:");
                        println!("    1. Restart the proxy: cargo run -- serve");
                        println!("    2. Or use auto-import:  cargo run -- serve --auto-import");
                        println!();
                        Ok(())
                    }
                    Err(e) => {
                        eprintln!("Error: {}", e);
                        eprintln!();
                        eprintln!("Make sure CatPawAI IDE is installed and you have logged in.");
                        std::process::exit(1);
                    }
                }
            }
        }
        None => {
            // 默认启动服务
            let auth_manager = catpaw_state::AuthManager::new(config.catpaw_auth.clone());
            server::serve(config, auth_manager).await
        }
    }
}

/// 初始化日志系统
fn init_logging(config: &config::Config) {
    let level = match config.logging.level.to_lowercase().as_str() {
        "trace" => Level::TRACE,
        "debug" => Level::DEBUG,
        "info" => Level::INFO,
        "warn" => Level::WARN,
        "error" => Level::ERROR,
        _ => Level::INFO,
    };

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("catpaw_ai_proxy={}", level)));

    if config.logging.json {
        fmt()
            .with_env_filter(filter)
            .json()
            .init();
    } else {
        fmt()
            .with_env_filter(filter)
            .with_target(false)
            .compact()
            .init();
    }
}

/// 打印当前配置
fn print_config(config: &config::Config) {
    println!("CatPaw AI Proxy Configuration");
    println!("═══════════════════════════════════════════════════════");
    println!();
    println!("Server:");
    println!("  Host: {}", config.server.host);
    println!("  Port: {}", config.server.port);
    println!("  CORS: {}", config.server.cors);
    println!();
    println!("Upstream:");
    println!("  Base URL: {}", config.upstream.base_url);
    println!("  Chat Path: {}", config.upstream.chat_completions_path);
    println!("  Models Path: {}", config.upstream.models_path);
    println!("  Timeout: {}s", config.upstream.timeout);
    println!("  Max Retries: {}", config.upstream.max_retries);
    println!("  Pool Size: {}", config.upstream.connection_pool_size);
    if !config.upstream.headers.is_empty() {
        println!("  Custom Headers:");
        for (k, v) in &config.upstream.headers {
            if k.to_lowercase().contains("key") || k.to_lowercase().contains("token") {
                println!("    {}: [REDACTED]", k);
            } else {
                println!("    {}: {}", k, v);
            }
        }
    }
    if !config.upstream.body_extra.is_empty() {
        println!("  Body Extra:");
        for (k, v) in &config.upstream.body_extra {
            println!("    {}: {}", k, v);
        }
    }
    println!();
    println!("Tool API:");
    println!("  Base URL: {}", config.tool_api.base_url);
    println!("  Enabled: {}", config.tool_api.enabled);
    println!("  Timeout: {}s", config.tool_api.timeout);
    println!();
    println!("Models:");
    println!("  Default: {}", config.models.default_model);
    println!("  Known: {:?}", config.models.known_models);
    println!();
    println!("Logging:");
    println!("  Level: {}", config.logging.level);
    println!("  JSON: {}", config.logging.json);
    println!();
    println!("Endpoints:");
    println!("  POST /v1/chat/completions  — Chat (OpenAI format)");
    println!("  POST /v1/messages          — Chat (Anthropic format)");
    println!("  GET  /v1/models            — Model list");
    println!("  GET  /health               — Health check");
    println!();
    println!("CatPaw Auth:");
    println!("  Mode: {}", if config.is_catpaw_auth() { "catpaw (active)" } else { "disabled" });
    if config.catpaw_auth.is_configured() {
        println!("  Token: configured (length {})", config.catpaw_auth.access_token.len());
        println!("  MIS ID: {}", config.catpaw_auth.mis_id);
        println!("  Tenant: {}", config.catpaw_auth.tenant);
    } else {
        println!("  Token: not configured");
        println!("  Run 'import-state' to import from CatPawAI IDE.");
    }
}

/// 测试上游连通性
async fn ping_upstream(config: &config::Config) -> anyhow::Result<()> {
    use std::time::Instant;

    let config = std::sync::Arc::new(config.clone());
    let auth_manager = catpaw_state::AuthManager::new(config.catpaw_auth.clone());
    let client = upstream::client::UpstreamClient::new(config.clone(), auth_manager)?;

    println!("Pinging upstream: {}", config.upstream.base_url);
    let start = Instant::now();

    match client.list_models().await {
        Ok(models) => {
            let elapsed = start.elapsed();
            println!("✓ Upstream reachable ({:.2}ms)", elapsed.as_secs_f64() * 1000.0);
            println!("  Models returned: {}", models.len());
            for m in models.iter().take(5) {
                println!("    - {} ({})", m.label, m.model_id);
            }
            if models.len() > 5 {
                println!("    ... and {} more", models.len() - 5);
            }
        }
        Err(e) => {
            let elapsed = start.elapsed();
            println!("✗ Upstream unreachable ({:.2}ms)", elapsed.as_secs_f64() * 1000.0);
            println!("  Error: {}", e);
        }
    }

    // 检查 ToolApiServer
    if config.tool_api.enabled {
        println!();
        println!("Pinging ToolApiServer: {}", config.tool_api.base_url);
        let tool_client = tool_api::client::ToolApiClient::new(&config);
        let start = Instant::now();
        match tool_client.health().await {
            Ok(health) => {
                let elapsed = start.elapsed();
                println!("✓ ToolApiServer reachable ({:.2}ms)", elapsed.as_secs_f64() * 1000.0);
                println!("  Status: {}", health.status);
                println!("  Bridge Ready: {}", health.bridge_ready);
                println!("  Webview Ready: {}", health.webview_ready);
                println!("  Running Tasks: {}", health.running_task_count);
            }
            Err(e) => {
                let elapsed = start.elapsed();
                println!("✗ ToolApiServer unreachable ({:.2}ms)", elapsed.as_secs_f64() * 1000.0);
                println!("  Error: {}", e);
            }
        }
    }

    Ok(())
}
