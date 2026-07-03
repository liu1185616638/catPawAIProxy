//! CatPawAI 本地状态导入模块
//!
//! 对标 catpawai-proxy 项目的 scripts/import-from-catpaw-state.js
//!
//! 从 CatPawAI IDE 的本地 SQLite 状态数据库中读取已登录的认证信息，
//! 包括 accessToken、misId、模型选择和租户信息。
//!
//! ## 数据源
//!
//! CatPawAI IDE 使用 VSCode 风格的 state.vscdb 数据库存储全局状态：
//! - Windows: %APPDATA%/CatPawAI/User/globalStorage/state.vscdb
//! - macOS: ~/Library/Application Support/CatPawAI/User/globalStorage/state.vscdb
//! - Linux: ~/.config/CatPawAI/User/globalStorage/state.vscdb
//!
//! 数据库中 ItemTable 表的 key = "mt-idekit.mt-idekit-code" 记录了完整的登录状态 JSON。
//!
//! ## 刷新机制
//!
//! - 手动刷新：重新运行 `import-state` 命令
//! - 自动刷新：`--watch` 模式每隔 N 秒重新读取状态库，当内容哈希变化时更新配置
//! - 触发时机：代理返回 401 时，或 CatPawAI IDE 重新登录后

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Instant;
use tracing::{debug, info, warn};

/// 默认存储键（CatPawAI 扩展 ID）
const STORAGE_KEY: &str = "mt-idekit.mt-idekit-code";

/// 默认租户 ID
const DEFAULT_EXTERNAL_TENANT: &str = "5282fa6645";
const DEFAULT_INTERNAL_TENANT: &str = "4391f0be98";

/// 默认版本号
const DEFAULT_IDE_VERSION: &str = "2026.2.3";
const DEFAULT_PLUGIN_VERSION: &str = "2026.2.2";

/// CatPaw 默认 Cookie 名称
const DEFAULT_COOKIE_PRIMARY: &str = "1d47d6ff96_passportid";
const DEFAULT_COOKIE_SECONDARY: &str = "f32a546874_ssoid";

/// 从 CatPawAI 本地状态库提取的认证信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatpawState {
    /// 访问令牌 (accessTokenprod)
    pub access_token: String,
    /// 用户 MIS ID (userInfoprod.misId)
    pub mis_id: String,
    /// 选择的模型名称
    pub model: String,
    /// 租户 ID
    pub tenant: String,
    /// 对应的 API Base URL
    pub base_url: String,
    /// IDE 版本号
    pub ide_version: String,
    /// 插件版本号
    pub plugin_version: String,
}

/// CatPaw 认证配置（持久化到配置文件）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatpawAuthConfig {
    /// 认证模式: "catpaw" 或 "bearer"
    #[serde(default)]
    pub auth_mode: String,
    /// CatPaw 访问令牌
    #[serde(default)]
    pub access_token: String,
    /// 用户 MIS ID
    #[serde(default)]
    pub mis_id: String,
    /// 租户 ID
    #[serde(default)]
    pub tenant: String,
    /// IDE 版本
    #[serde(default = "default_ide_version")]
    pub ide_version: String,
    /// 插件版本
    #[serde(default = "default_plugin_version")]
    pub plugin_version: String,
}

impl Default for CatpawAuthConfig {
    fn default() -> Self {
        Self {
            auth_mode: String::new(),
            access_token: String::new(),
            mis_id: String::new(),
            tenant: String::new(),
            ide_version: default_ide_version(),
            plugin_version: default_plugin_version(),
        }
    }
}

impl CatpawAuthConfig {
    /// 是否启用了 CatPaw 认证模式
    pub fn is_catpaw_mode(&self) -> bool {
        self.auth_mode.eq_ignore_ascii_case("catpaw") || !self.access_token.is_empty()
    }

    /// 是否已配置完整（token + misId 都有值）
    pub fn is_configured(&self) -> bool {
        !self.access_token.is_empty() && !self.mis_id.is_empty()
    }
}

fn default_ide_version() -> String {
    DEFAULT_IDE_VERSION.to_string()
}

fn default_plugin_version() -> String {
    DEFAULT_PLUGIN_VERSION.to_string()
}

/// 获取 CatPawAI 状态数据库路径
///
/// 对标 import-from-catpaw-state.js 中的 STATE_DB_PATH
pub fn state_db_path() -> PathBuf {
    // 优先使用 APPDATA 环境变量 (Windows)
    if let Ok(appdata) = std::env::var("APPDATA") {
        return PathBuf::from(appdata)
            .join("CatPawAI")
            .join("User")
            .join("globalStorage")
            .join("state.vscdb");
    }

    // 回退到 USERPROFILE/AppData/Roaming (Windows)
    if let Ok(userprofile) = std::env::var("USERPROFILE") {
        return PathBuf::from(userprofile)
            .join("AppData")
            .join("Roaming")
            .join("CatPawAI")
            .join("User")
            .join("globalStorage")
            .join("state.vscdb");
    }

    // macOS: ~/Library/Application Support/CatPawAI/...
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("CatPawAI")
            .join("User")
            .join("globalStorage")
            .join("state.vscdb");
    }

    // Linux: ~/.config/CatPawAI/...
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home)
            .join(".config")
            .join("CatPawAI")
            .join("User")
            .join("globalStorage")
            .join("state.vscdb");
    }

    PathBuf::from("state.vscdb")
}

/// 根据租户 ID 获取对应的 API Base URL
///
/// 对标 import-from-catpaw-state.js 中的 baseUrlForTenant()
pub fn base_url_for_tenant(tenant: &str) -> String {
    if tenant == DEFAULT_INTERNAL_TENANT {
        "https://catpaw.sankuai.com/api/gpt".to_string()
    } else {
        "https://catpaw.meituan.com/api/gpt".to_string()
    }
}

/// 从 CatPawAI 本地状态数据库读取认证信息
///
/// 对标 import-from-catpaw-state.js 的 main() 函数
pub fn read_catpaw_state() -> anyhow::Result<CatpawState> {
    let db_path = state_db_path();
    debug!("CatPawAI state DB path: {}", db_path.display());

    if !db_path.exists() {
        anyhow::bail!(
            "CatPawAI state database not found: {}\nPlease make sure CatPawAI IDE is installed and you have logged in at least once.",
            db_path.display()
        );
    }

    // 打开 SQLite 数据库（只读模式）
    let conn = rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| anyhow::anyhow!("Failed to open state database: {}", e))?;

    // 查询 ItemTable（兼容 Text 和 Blob 两种存储类型）
    let raw_value: rusqlite::types::Value = conn
        .query_row(
            "SELECT value FROM ItemTable WHERE key = ?",
            rusqlite::params![STORAGE_KEY],
            |row| row.get(0),
        )
        .map_err(|e| {
            if matches!(e, rusqlite::Error::QueryReturnedNoRows) {
                anyhow::anyhow!(
                    "Storage key '{}' not found in state database. Please log in to CatPawAI IDE first.",
                    STORAGE_KEY
                )
            } else {
                anyhow::anyhow!("Failed to query state database: {}", e)
            }
        })?;

    let raw_str = match raw_value {
        rusqlite::types::Value::Text(s) => s,
        rusqlite::types::Value::Blob(b) => String::from_utf8_lossy(&b).into_owned(),
        rusqlite::types::Value::Integer(i) => i.to_string(),
        rusqlite::types::Value::Real(f) => f.to_string(),
        _ => {
            anyhow::bail!("Unexpected value type in state database for key '{}'", STORAGE_KEY);
        }
    };
    let state: Value = serde_json::from_str(&raw_str)
        .map_err(|e| anyhow::anyhow!("Failed to parse state JSON: {}", e))?;

    // 提取 accessToken
    let access_token = state
        .get("accessTokenprod")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // 提取 misId
    let mis_id = state
        .get("userInfoprod")
        .and_then(|u| u.get("misId"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    if access_token.is_empty() {
        anyhow::bail!(
            "CatPawAI accessTokenprod was not found. Please log in to CatPawAI IDE first."
        );
    }
    if mis_id.is_empty() {
        anyhow::bail!(
            "CatPawAI userInfoprod.misId was not found. Please log in to CatPawAI IDE first."
        );
    }

    // 提取模型选择
    let model = pick_model(&state);

    // 提取租户
    let tenant = pick_tenant(&state);

    // 根据租户获取 Base URL
    let base_url = base_url_for_tenant(&tenant);

    // 提取版本信息
    let (ide_version, plugin_version) = pick_versions(&state);

    Ok(CatpawState {
        access_token,
        mis_id,
        model,
        tenant,
        base_url,
        ide_version,
        plugin_version,
    })
}

/// 从状态 JSON 中提取选择的模型
///
/// 对标 import-from-catpaw-state.js 中的 pickModel()
fn pick_model(state: &Value) -> String {
    let selected = state.get("mcopilot_agent_context_state__catpaw_selected_modelprod");

    if let Some(selected) = selected {
        if let Some(name) = selected.get("modelTypeName").and_then(|v| v.as_str()) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
        if let Some(id) = selected.get("id").and_then(|v| v.as_str()) {
            if !id.is_empty() {
                return id.to_string();
            }
        }
    }

    "deepseek-v3.2".to_string()
}

/// 从状态 JSON 中提取租户 ID
///
/// 对标 import-from-catpaw-state.js 中的 pickTenant()
fn pick_tenant(state: &Value) -> String {
    let config = state.get("catpaw_extension_app_global_configprod");
    let external = config
        .and_then(|c| c.get("feature"))
        .and_then(|f| f.get("externalTenant"));

    if let Some(external) = external {
        if external == true || external == "true" {
            return DEFAULT_EXTERNAL_TENANT.to_string();
        }
        if external == false || external == "false" {
            return DEFAULT_INTERNAL_TENANT.to_string();
        }
    }

    // 检查环境变量覆盖
    if let Ok(tenant) = std::env::var("CATPAWAI_TENANT") {
        if !tenant.is_empty() {
            return tenant;
        }
    }

    DEFAULT_EXTERNAL_TENANT.to_string()
}

/// 从状态 JSON 中提取 IDE 和插件版本
fn pick_versions(state: &Value) -> (String, String) {
    let ide_version = state
        .get("catpaw_extension_app_versionprod")
        .or_else(|| state.get("ideVersion"))
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_IDE_VERSION)
        .to_string();

    let plugin_version = state
        .get("catpaw_extension_plugin_versionprod")
        .or_else(|| state.get("pluginVersion"))
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_PLUGIN_VERSION)
        .to_string();

    (ide_version, plugin_version)
}

/// 构建 CatPaw 认证请求头
///
/// 对标 catpawai-client.js 中的 buildCatPawHeaders()
pub fn build_catpaw_headers(auth: &CatpawAuthConfig) -> Vec<(String, String)> {
    let mut headers = Vec::new();

    headers.push(("ide-type".into(), "CatPaw IDE".into()));
    headers.push(("client-type".into(), "CatPaw IDE".into()));
    headers.push(("ide-version".into(), auth.ide_version.clone()));
    headers.push(("plugin-id".into(), "mt-idekit.mt-idekit-code".into()));
    headers.push(("plugin-version".into(), auth.plugin_version.clone()));
    headers.push(("client-env".into(), "LOCAL_IDE".into()));
    headers.push(("Content-Type".into(), "application/json".into()));

    // 平台信息
    let platform = if cfg!(target_os = "windows") {
        if cfg!(target_arch = "x86_64") {
            "win32-x64"
        } else {
            "win32-ia32"
        }
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "darwin-arm64"
        } else {
            "darwin-x64"
        }
    } else if cfg!(target_arch = "x86_64") {
        "linux-x64"
    } else {
        "linux-arm64"
    };
    headers.push(("platform-info".into(), platform.into()));

    // 租户
    if !auth.tenant.is_empty() {
        headers.push(("tenant".into(), auth.tenant.clone()));
    }

    // MIS ID 相关头
    if !auth.mis_id.is_empty() {
        headers.push(("user-mis-id".into(), auth.mis_id.clone()));
        headers.push(("user-uid".into(), auth.mis_id.clone()));
        headers.push(("mis-id".into(), auth.mis_id.clone()));
    }

    // 认证头
    if !auth.access_token.is_empty() {
        headers.push(("Catpaw-Auth".into(), auth.access_token.clone()));

        // Cookie
        let primary = std::env::var("CATPAWAI_COOKIE_PRIMARY")
            .unwrap_or_else(|_| DEFAULT_COOKIE_PRIMARY.to_string());
        let secondary = std::env::var("CATPAWAI_COOKIE_SECONDARY")
            .unwrap_or_else(|_| DEFAULT_COOKIE_SECONDARY.to_string());
        let cookie = format!(
            "{}={}; {}={}",
            primary, auth.access_token, secondary, auth.access_token
        );
        headers.push(("Cookie".into(), cookie));
    }

    headers
}

/// 将 CatpawState 转换为 CatpawAuthConfig
impl From<CatpawState> for CatpawAuthConfig {
    fn from(state: CatpawState) -> Self {
        Self {
            auth_mode: "catpaw".to_string(),
            access_token: state.access_token,
            mis_id: state.mis_id,
            tenant: state.tenant,
            ide_version: state.ide_version,
            plugin_version: state.plugin_version,
        }
    }
}

/// .env 文件读写
///
/// 对标 catpawai-proxy 的 .env 文件格式

/// 将 CatpawState 写入 .env 文件
///
/// 对标 import-from-catpaw-state.js 中的 .env 写入逻辑
pub fn write_env_file(env_path: &Path, state: &CatpawState) -> anyhow::Result<()> {
    let lines = read_env_lines(env_path);
    let mut lines = lines;

    set_env_line(&mut lines, "HOST", "127.0.0.1");
    set_env_line(&mut lines, "PORT", "34892");
    set_env_line(&mut lines, "CATPAWAI_OPENAI_BASE_URL", &state.base_url);
    set_env_line(&mut lines, "CATPAWAI_AUTH_MODE", "catpaw");
    set_env_line(&mut lines, "CATPAWAI_ACCESS_TOKEN", &state.access_token);
    set_env_line(&mut lines, "CATPAWAI_MIS_ID", &state.mis_id);
    set_env_line(&mut lines, "CATPAWAI_TENANT", &state.tenant);
    set_env_line(&mut lines, "CATPAWAI_API_KEY", "");
    set_env_line(&mut lines, "CATPAWAI_MODEL", &state.model);
    set_env_line(&mut lines, "CATPAWAI_IDE_VERSION", &state.ide_version);
    set_env_line(&mut lines, "CATPAWAI_PLUGIN_VERSION", &state.plugin_version);

    let content = lines.join("\n");
    std::fs::write(env_path, content)
        .map_err(|e| anyhow::anyhow!("Failed to write .env file: {}", e))?;

    Ok(())
}

/// 读取 .env 文件的行（如果文件不存在返回空 Vec）
fn read_env_lines(path: &Path) -> Vec<String> {
    if !path.exists() {
        return Vec::new();
    }
    match std::fs::read_to_string(path) {
        Ok(content) => content.lines().map(String::from).collect(),
        Err(_) => Vec::new(),
    }
}

/// 在 .env 行列表中设置某个键的值（存在则更新，不存在则追加）
///
/// 对标 import-from-catpaw-state.js 中的 setEnvLine()
fn set_env_line(lines: &mut Vec<String>, key: &str, value: &str) {
    let sanitized = value.replace(['\r', '\n'], "");
    let prefix = format!("{}=", key);

    for line in lines.iter_mut() {
        if line.trim_start().starts_with(&prefix) {
            *line = format!("{}={}", key, sanitized);
            return;
        }
    }

    lines.push(format!("{}={}", key, sanitized));
}

/// 计算文件内容的 SHA256 哈希（用于 watch 模式比较变化）
pub fn content_hash(content: &str) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// 导入状态并更新配置文件
///
/// 这是主入口函数，执行：
/// 1. 读取 CatPawAI 本地状态库
/// 2. 更新 .env 文件
/// 3. 返回提取的状态信息
pub fn import_state(env_path: &Path) -> anyhow::Result<CatpawState> {
    info!("Importing CatPawAI state from local database...");

    let state = read_catpaw_state()?;

    info!("CatPawAI state imported successfully:");
    info!("  Token length: {}", state.access_token.len());
    info!("  MIS ID: {}", state.mis_id);
    info!("  Tenant: {}", state.tenant);
    info!("  Model: {}", state.model);
    info!("  Base URL: {}", state.base_url);

    write_env_file(env_path, &state)?;
    info!(".env file updated: {}", env_path.display());

    Ok(state)
}

/// watch 模式：持续监控 CatPawAI 状态变化并自动更新 .env
///
/// 对标 catpawai-proxy 的 watch-sync-server-env-paramiko.cmd 机制：
/// 每 interval 秒重新读取状态库，当内容哈希变化时更新 .env 文件。
pub async fn watch_state(env_path: &Path, interval_secs: u64) -> anyhow::Result<()> {
    if interval_secs < 10 {
        anyhow::bail!("Watch interval must be at least 10 seconds.");
    }

    info!(
        "Watch mode started. Interval: {} seconds. Press Ctrl+C to stop.",
        interval_secs
    );

    let mut last_hash = String::new();

    loop {
        match read_catpaw_state() {
            Ok(state) => {
                // 计算当前状态的哈希
                let current_content = format!(
                    "{}|{}|{}|{}|{}",
                    state.access_token, state.mis_id, state.tenant, state.model, state.base_url
                );
                let current_hash = content_hash(&current_content);

                if current_hash != last_hash {
                    if last_hash.is_empty() {
                        info!("Initial state loaded.");
                    } else {
                        info!("CatPawAI state changed, refreshing .env...");
                    }

                    if let Err(e) = write_env_file(env_path, &state) {
                        warn!("Failed to update .env: {}", e);
                    } else {
                        info!(".env updated successfully.");
                        info!(
                            "  Token length: {}, MIS ID: {}, Model: {}",
                            state.access_token.len(),
                            state.mis_id,
                            state.model
                        );
                    }

                    last_hash = current_hash;
                } else {
                    debug!("No state change detected.");
                }
            }
            Err(e) => {
                warn!("Failed to read CatPawAI state: {}", e);
            }
        }

        tokio::time::sleep(std::time::Duration::from_secs(interval_secs)).await;
    }
}

// ============================================================================
// AuthManager: 运行时共享可变认证状态
// ============================================================================

/// 线程安全的共享认证状态管理器
///
/// 解决的核心问题：
/// - `Config` 被 `Arc` 包裹后不可变，token 过期后无法更新
/// - `watch_state` 后台任务只能写 `.env` 文件，无法更新运行中服务器的内存状态
/// - 上游返回 401 时，无法触发认证刷新
///
/// `AuthManager` 通过 `RwLock` 提供运行时可变的认证状态，
/// 同时被 `UpstreamClient`（读取 token 构建请求头）和 `watch_state` 后台任务
/// （定时刷新 token）共享访问。
///
/// 当上游返回 401 时，`UpstreamClient` 可调用 `refresh_from_db()` 立即刷新
/// 并重试请求，无需等待下一个 watch 周期。
pub struct AuthManager {
    /// 当前认证配置（RwLock 允许多读单写）
    auth: RwLock<CatpawAuthConfig>,
    /// 上次从数据库刷新的时间戳
    last_refresh: RwLock<Option<Instant>>,
}

impl AuthManager {
    /// 创建新的 AuthManager，传入初始认证配置
    pub fn new(initial: CatpawAuthConfig) -> Arc<Self> {
        Arc::new(Self {
            auth: RwLock::new(initial),
            last_refresh: RwLock::new(None),
        })
    }

    /// 获取当前认证配置的快照（克隆）
    pub fn current(&self) -> CatpawAuthConfig {
        self.auth.read().unwrap().clone()
    }

    /// 更新认证配置（由 watch_state 或 401 刷新调用）
    pub fn update(&self, new_auth: CatpawAuthConfig) {
        let mut guard = self.auth.write().unwrap();
        let old_token_len = guard.access_token.len();
        *guard = new_auth;
        drop(guard);
        *self.last_refresh.write().unwrap() = Some(Instant::now());
        info!(
            "AuthManager updated: token length {} -> {}",
            old_token_len,
            self.auth.read().unwrap().access_token.len()
        );
    }

    /// 从 CatPawAI 本地状态数据库重新读取认证信息并更新内存状态
    ///
    /// 当上游返回 401 时由 `UpstreamClient` 调用，实现即时刷新。
    /// 也由 `watch_state` 后台任务定期调用。
    pub fn refresh_from_db(&self) -> anyhow::Result<()> {
        let state = read_catpaw_state()?;
        let new_auth: CatpawAuthConfig = state.into();

        let mut guard = self.auth.write().unwrap();
        let old_token = guard.access_token.clone();

        if new_auth.access_token != old_token {
            info!(
                "Auth token refreshed from CatPawAI state DB (old_len={}, new_len={})",
                old_token.len(),
                new_auth.access_token.len()
            );
        } else {
            debug!("Auth token unchanged after refresh attempt.");
        }

        *guard = new_auth;
        drop(guard);
        *self.last_refresh.write().unwrap() = Some(Instant::now());
        Ok(())
    }

    /// 当前是否处于 CatPaw 认证模式
    pub fn is_catpaw_mode(&self) -> bool {
        self.auth.read().unwrap().is_catpaw_mode()
    }

    /// 当前认证是否已配置完整（token + misId）
    pub fn is_configured(&self) -> bool {
        self.auth.read().unwrap().is_configured()
    }

    /// 距离上次刷新的秒数（用于防抖，避免短时间内频繁刷新）
    #[allow(dead_code)]
    pub fn seconds_since_refresh(&self) -> Option<u64> {
        self.last_refresh
            .read()
            .unwrap()
            .map(|t| t.elapsed().as_secs())
    }
}

/// watch 模式（带 AuthManager）：持续监控 CatPawAI 状态变化，
/// 同时更新 .env 文件和内存中的 AuthManager
///
/// 这是 `watch_state` 的增强版本，额外接收 `AuthManager` 参数，
/// 当检测到状态变化时，不仅更新 `.env` 文件，还实时更新运行中服务器的认证状态。
pub async fn watch_state_with_manager(
    env_path: &Path,
    interval_secs: u64,
    auth_manager: Arc<AuthManager>,
) -> anyhow::Result<()> {
    if interval_secs < 10 {
        anyhow::bail!("Watch interval must be at least 10 seconds.");
    }

    info!(
        "Watch mode started (with AuthManager). Interval: {} seconds. Press Ctrl+C to stop.",
        interval_secs
    );

    let mut last_hash = String::new();

    loop {
        match read_catpaw_state() {
            Ok(state) => {
                let current_content = format!(
                    "{}|{}|{}|{}|{}",
                    state.access_token, state.mis_id, state.tenant, state.model, state.base_url
                );
                let current_hash = content_hash(&current_content);

                if current_hash != last_hash {
                    if last_hash.is_empty() {
                        info!("Initial state loaded.");
                    } else {
                        info!("CatPawAI state changed, refreshing...");
                    }

                    // 更新 .env 文件（保持向后兼容）
                    if let Err(e) = write_env_file(env_path, &state) {
                        warn!("Failed to update .env: {}", e);
                    }

                    // 更新内存中的认证状态（关键修复！）
                    let new_auth: CatpawAuthConfig = state.clone().into();
                    auth_manager.update(new_auth);

                    info!(
                        "State refreshed: Token length={}, MIS ID={}, Model={}",
                        state.access_token.len(),
                        state.mis_id,
                        state.model
                    );

                    last_hash = current_hash;
                } else {
                    debug!("No state change detected.");
                }
            }
            Err(e) => {
                warn!("Failed to read CatPawAI state: {}", e);
            }
        }

        tokio::time::sleep(std::time::Duration::from_secs(interval_secs)).await;
    }
}
