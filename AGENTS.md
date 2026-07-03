# CatPaw AI Proxy - 代理

## 介绍
本项目包含多个代理，以促进 OpenAI/Anthropic API 格式与 CatPaw IDE 原生工具执行之间的协议翻译。

## 代理
### 主代理
- **名称**: CatPaw AI Proxy
- **描述**: 实现 OpenAI/Anthropic API 格式与 CatPaw IDE 原生工具执行之间的协议翻译。
- **路径**: `src/main.rs`
- **职责**:
  - 处理 OpenAI 和 Anthropic API 请求。
  - 翻译 API 格式。
  - 通过 CatPaw IDE 管理本地工具的执行。
  - 从本地 CatPawAI 状态导入认证信息。
  - 记录和监控系统性能。

### 模块
- **anthropic**: 处理 Anthropic API 端点。
- **catpaw_crypto**: 管理加密和安全。
- **catpaw_state**: 导入和管理 CatPawAI 本地状态。
- **config**: 加载和管理配置文件。
- **error**: 自定义错误处理。
- **openai**: 处理 OpenAI API 端点。
- **repeat_detect**: 检测重复请求。
- **server**: 启动和运行主服务器。
- **tool_api**: 管理本地工具执行 API。
- **tool_call_sim**: 模拟工具调用。
- **upstream**: 管理上游请求和连接。

## 配置
- **文件**: `config/default.toml`
- **环境变量**: 通过 `.env` 文件进行管理。

## 运行代理
要启动主代理（服务器），使用以下命令：
```bash
cargo run -- serve
```
选项：
- `--enable-tool-api`: 启用 CatPaw ToolApiServer 集成。
- `--auto-import`: 启动时自动导入 CatPawAI 本地状态认证信息。

## 学习使用
本项目旨在用于学习目的。旨在提供协议翻译和本地工具执行管理的实际示例。

