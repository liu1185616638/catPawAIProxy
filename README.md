# CatPaw AI Proxy

## 描述
CatPaw AI Proxy 是一个协议翻译代理，用于在 OpenAI/Anthropic API 格式与 CatPaw IDE 本地工具执行之间进行双向翻译。本项目旨在用于教育目的，展示双接口集成和本地工具执行管理。

## 特性
1. **协议翻译**: 支持 OpenAI 和 Anthropic 格式。
2. **SSE 流翻译**: 转换 OpenAI 和 Anthropic SSE 事件序列。
3. **工具调用映射**: 翻译不同的工具调用格式。
4. **ToolApiServer 集成**: 通过 CatPaw IDE 执行本地工具。
5. **配置管理**: 通过 TOML 配置文件和环境变量管理。

## 依赖
- **异步运行时**: `tokio`
- **HTTP 服务器框架**: `axum`
- **HTTP 客户端**: `reqwest`
- **序列化**: `serde`, `serde_json`
- **日志记录**: `tracing`, `tracing-subscriber`
- **命令行界面**: `clap`
- **实用工具**: `uuid`, `chrono`, `futures`, `tokio-stream`, `async-trait`, `once_cell`, `async-stream`
- **错误处理**: `anyhow`, `thiserror`
- **配置**: `toml`
- **SQLite**: `rusqlite`
- **加密**: `rsa`, `aes`, `ecb`, `cipher`, `base64`, `sha1`, `rand`
- **正则表达式**: `regex`
- **XML 解析**: `quick-xml`

## 如何运行
要运行本项目，请按照以下步骤操作：

1. **克隆仓库**:
    ```bash
    git clone <repository-url>
    cd CatPawAIProxy
    ```

2. **设置环境**:
    在项目根目录创建 `.env` 文件并添加必要的环境变量。

3. **安装依赖**:
    ```bash
    cargo build
    ```

4. **启动服务器**:
    ```bash
    cargo run -- serve
    ```

### 命令选项
- `--enable-tool-api`: 启用 CatPaw ToolApiServer 集成。
- `--auto-import`: 启动时自动导入 CatPawAI 本地状态认证信息。

## 学习使用
本项目旨在用于学习目的。提供了理解不同 API 格式之间的协议翻译和本地工具执行的实际示例。

## 许可证
MIT License
