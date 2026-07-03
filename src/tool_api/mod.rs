//! CatPaw ToolApiServer 集成层
//!
//! 对接 CatPaw IDE 插件在本地启动的 ToolApiServer（默认端口 3003）。
//!
//! ToolApiServer 提供以下 REST 端点：
//! - GET  /health — 健康检查（返回 bridge/webview 状态）
//! - GET  /api/tools/list — 列出可用工具
//! - POST /api/tools/execute — 执行工具
//! - GET  /api/tools/runningTasks — 获取运行中的任务
//!
//! 这些工具在 IDE 本地执行（文件读写、终端命令、代码搜索等），
//! 而非在 LLM 服务端执行。这是 CatPaw IDE-native 架构的核心特征。

pub mod client;
pub mod types;
