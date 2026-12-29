//! 应用配置的读写与数据结构（服务器、隧道、部署映射、MCP、日志等）。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 服务器操作系统类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OsType {
    Linux,
    Windows,
}

/// SSH 认证方式
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "method")]
pub enum AuthConfig {
    /// 密码认证
    #[serde(rename = "password")]
    Password { password: String },
    /// 私钥认证
    #[serde(rename = "key")]
    Key {
        key_path: String,
        #[serde(default)]
        passphrase: Option<String>,
    },
}

/// 单台服务器的 SSH 保活设置，默认关闭。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ServerKeepalive {
    /// 是否启用 SSH 保活。
    pub enabled: bool,
}

/// 服务器配置
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    pub id: String,
    pub name: String,
    pub os: OsType,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthConfig,
    /// 通过哪台跳板机连接（null 表示直连）
    #[serde(default)]
    pub jump_server_id: Option<String>,
    /// 分组名称（null 表示未分组）
    #[serde(default)]
    pub group: Option<String>,
    /// SSH 探测到的系统类型（windows / ubuntu / centos / linux）
    #[serde(default)]
    pub detected_os: Option<String>,
    /// 远程桌面分辨率预设（1080p / 900p / 768p / 720p / fullscreen / default）
    #[serde(default)]
    pub rdp_preset: Option<String>,
    /// 该服务器专属的远端快捷目录
    #[serde(default)]
    pub sftp_remote_shortcuts: Vec<String>,
    /// 该服务器专属的本地快捷目录
    #[serde(default)]
    pub sftp_local_shortcuts: Vec<String>,
    /// 该服务器的 SSH 保活设置
    #[serde(default)]
    pub keepalive: ServerKeepalive,
}

/// 隧道配置：本地端口 -> (经由服务器) -> 远端地址:端口
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelConfig {
    pub id: String,
    pub name: String,
    /// 经由哪台服务器转发（跳板机）
    pub via_server_id: String,
    pub local_port: u16,
    /// 允许通过本机 IPv4 访问；默认仅监听回环地址
    #[serde(default)]
    pub allow_lan: bool,
    pub remote_host: String,
    pub remote_port: u16,
    /// 应用启动时自动开启
    #[serde(default)]
    pub auto_start: bool,
    /// 分组名称（null 表示未分组）
    #[serde(default)]
    pub group: Option<String>,
}

impl TunnelConfig {
    pub fn listen_addr(&self) -> std::net::SocketAddrV4 {
        let ip = if self.allow_lan {
            std::net::Ipv4Addr::UNSPECIFIED
        } else {
            std::net::Ipv4Addr::LOCALHOST
        };
        std::net::SocketAddrV4::new(ip, self.local_port)
    }
}

/// 后端部署项目（一个 IIS 站点 / 应用目录）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendProject {
    pub id: String,
    pub name: String,
    /// 本地发布产物目录（如 D:\Code\JianYue\build-info\to-backend\admin）
    pub local_bin_dir: String,
    /// 服务器上应用目录（与本地一比一对应）
    pub remote_app_dir: String,
    /// 健康检查地址（在服务器本机执行，如 http://localhost:8081/admin/api/health）
    #[serde(default)]
    pub health_check_url: Option<String>,
    /// 健康检查重试次数
    #[serde(default = "default_health_retries")]
    pub health_check_retries: u32,
    /// 每次重试间隔秒数
    #[serde(default = "default_health_delay")]
    pub health_check_delay_secs: u32,
    /// 替换/回滚前执行的脚本（Windows 用 PowerShell，Linux 用 sh）
    #[serde(default)]
    pub stop_script: String,
    /// 替换/回滚后执行的脚本
    #[serde(default)]
    pub start_script: String,
    /// 兼容旧配置：未写脚本时是否套用 IIS 默认方案
    #[serde(default = "default_true")]
    pub stop_iis_before_replace: bool,
    /// gitignore 风格忽略规则（相对本地产物目录），匹配到的文件不打包、不替换。
    #[serde(default)]
    pub ignore_rules: String,
    /// gitignore 风格白名单：即使早于「仅替换日期」也强制打包（如新加的老版本依赖包）。
    #[serde(default)]
    pub whitelist_rules: String,
    /// 只打包此日期当天及之后修改的文件（YYYY-MM-DD），空表示不按时间过滤。
    #[serde(default)]
    pub newer_than: Option<String>,
}

fn default_health_retries() -> u32 {
    10
}

fn default_health_delay() -> u32 {
    3
}

fn default_true() -> bool {
    true
}

/// 主备文件复制方式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CopyMode {
    /// 主服务器通过内网 SMB 共享复制到备服务器（需配置 D$）
    Smb,
    /// SSH 分发 zip：Linux 逐台上传，Windows 可经跳板机内网分发
    Upload,
}

/// 后端负载组（组内服务器使用同一种操作系统）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendGroup {
    pub id: String,
    pub name: String,
    /// 组内服务器列表（第一台作为上传中转与滚动发布起点）；为空时回退到旧的主/备字段
    #[serde(default)]
    pub server_ids: Vec<String>,
    /// 兼容旧配置：主服务器
    #[serde(default)]
    pub primary_server_id: Option<String>,
    /// 兼容旧配置：备服务器
    #[serde(default)]
    pub secondary_server_id: Option<String>,
    /// 暂存目录（发布包解压位置，如 D:\code\sites\devlop）
    pub staging_dir: String,
    /// 备份目录（替换前备份位置，如 D:\code\sites\backup）
    pub backup_dir: String,
    #[serde(default = "default_copy_mode")]
    pub copy_mode: CopyMode,
    pub projects: Vec<BackendProject>,
}

impl BackendGroup {
    /// 解析组内有效服务器列表（新字段优先，回退到旧的主+备字段）
    pub fn effective_server_ids(&self) -> Vec<String> {
        if !self.server_ids.is_empty() {
            return self.server_ids.clone();
        }
        let mut ids = Vec::new();
        if let Some(primary) = &self.primary_server_id {
            if !primary.is_empty() {
                ids.push(primary.clone());
            }
        }
        if let Some(secondary) = &self.secondary_server_id {
            if !secondary.is_empty() {
                ids.push(secondary.clone());
            }
        }
        ids
    }
}

fn default_copy_mode() -> CopyMode {
    CopyMode::Upload
}

/// 前端部署目标（本地 dist 目录 -> 各服务器 nginx 目录）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrontendTarget {
    pub id: String,
    pub name: String,
    /// 要同步到的服务器列表
    pub server_ids: Vec<String>,
    /// 本地构建产物目录
    pub local_dir: String,
    /// 服务器上的静态目录（Linux nginx 或 Windows IIS 目录）
    pub remote_dir: String,
    /// 自定义中转目录（留空时默认使用 <remote_dir>-staging）
    #[serde(default)]
    pub staging_dir: Option<String>,
    /// 是否删除远端多余文件（本地没有的文件）
    #[serde(default)]
    pub delete_extraneous: bool,
    /// 环境分组（如 开发环境 / 正式环境）
    #[serde(default)]
    pub group: Option<String>,
    /// 部署前在本地执行的打包命令（如 npm run build），留空则跳过
    #[serde(default)]
    pub pack_command: Option<String>,
    /// 打包命令工作目录，留空则用 local_dir 的上一级
    #[serde(default)]
    pub pack_work_dir: Option<String>,
}

/// Docker 部署目标
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DockerTarget {
    pub id: String,
    pub name: String,
    pub server_id: String,
    /// 服务器上的工作目录（compose 文件所在目录）
    pub work_dir: String,
    /// 依次执行的命令
    pub commands: Vec<String>,
    /// 分组名称（null 表示未分组）
    #[serde(default)]
    pub group: Option<String>,
}

/// MCP 权限级别
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpPermission {
    /// 只读：仅查询配置、发布历史、任务状态
    Readonly,
    /// 仅中转（推荐）：允许上传到中转目录，不允许替换线上
    Stage,
    /// 完全访问：允许替换、回滚、Docker 部署、隧道控制
    Full,
}

fn default_mcp_port() -> u16 {
    17423
}

fn default_mcp_permission() -> McpPermission {
    McpPermission::Stage
}

/// MCP 服务配置（供 AI 客户端调用本工具）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConfig {
    #[serde(default)]
    pub enabled: bool,
    /// 监听端口（只绑定 127.0.0.1，本机可见）
    #[serde(default = "default_mcp_port")]
    pub port: u16,
    #[serde(default = "default_mcp_permission")]
    pub permission: McpPermission,
    /// 允许访问的后端负载组（null = 全部）
    #[serde(default)]
    pub allowed_backend_group_ids: Option<Vec<String>>,
    /// 允许访问的前端部署目标（null = 全部）
    #[serde(default)]
    pub allowed_frontend_target_ids: Option<Vec<String>>,
    /// 允许访问的 Docker 目标（null = 全部）
    #[serde(default)]
    pub allowed_docker_target_ids: Option<Vec<String>>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: default_mcp_port(),
            permission: default_mcp_permission(),
            allowed_backend_group_ids: None,
            allowed_frontend_target_ids: None,
            allowed_docker_target_ids: None,
        }
    }
}

fn default_log_level() -> String {
    "info".into()
}

/// 诊断日志配置（默认关闭）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoggingConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_log_level")]
    pub level: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            level: default_log_level(),
        }
    }
}

/// 终端常用命令（类似 Termius Snippets）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickCommand {
    pub id: String,
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub group: Option<String>,
}

/// 应用总配置
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    #[serde(default)]
    pub servers: Vec<ServerConfig>,
    #[serde(default)]
    pub tunnels: Vec<TunnelConfig>,
    #[serde(default)]
    pub backend_groups: Vec<BackendGroup>,
    #[serde(default)]
    pub frontend_targets: Vec<FrontendTarget>,
    /// 前端环境分组显示顺序（含尚无项目的空环境）
    #[serde(default)]
    pub frontend_group_order: Vec<String>,
    #[serde(default)]
    pub docker_targets: Vec<DockerTarget>,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub quick_commands: Vec<QuickCommand>,
    #[serde(default)]
    pub logging: LoggingConfig,
    /// SSH 终端空闲断开时间（分钟，0 表示不自动断开）
    #[serde(default)]
    pub ssh_idle_timeout_minutes: u32,
    /// 是否让所有远端命令统一用 sudo 提权执行（仅 Linux 生效，用登录密码自动提权）
    #[serde(default)]
    pub ssh_sudo_enabled: bool,
    /// SFTP 公共远端快捷目录（所有服务器共用）
    #[serde(default = "default_sftp_shortcuts")]
    pub sftp_shortcuts: Vec<String>,
    /// SFTP 公共本地快捷目录（所有服务器共用）
    #[serde(default)]
    pub sftp_local_shortcuts: Vec<String>,
}

fn default_sftp_shortcuts() -> Vec<String> {
    vec![
        "/usr/share/nginx/html".into(),
        "/etc/nginx".into(),
        "/var/log".into(),
    ]
}

impl AppConfig {
    pub fn find_server(&self, server_id: &str) -> Result<&ServerConfig> {
        self.servers
            .iter()
            .find(|server| server.id == server_id)
            .with_context(|| format!("找不到服务器配置: {}", server_id))
    }
}

/// 判断主机地址是否为模板占位符（未填写真实 IP/域名）
pub fn is_placeholder_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.contains("改成") {
        return true;
    }
    let lower = trimmed.to_lowercase();
    [
        "placeholder",
        "changeme",
        "example.com",
        "example.org",
        "your-ip",
        "your_ip",
        "todo",
        "xxx",
    ]
    .iter()
    .any(|keyword| lower.contains(keyword))
}

/// 检查服务器及其跳板链上的 host 是否均已配置为可连接地址
pub fn validate_server_hosts(config: &AppConfig, server_id: &str) -> Result<(), String> {
    fn check(config: &AppConfig, server_id: &str, depth: u8) -> Result<(), String> {
        if depth > 4 {
            return Err("跳板机链过深或存在循环引用".into());
        }
        let server = config
            .find_server(server_id)
            .map_err(|error| error.to_string())?;
        if is_placeholder_host(&server.host) {
            return Err(format!(
                "服务器「{}」主机地址未配置（{}）",
                server.name, server.host
            ));
        }
        if let Some(jump_id) = &server.jump_server_id {
            check(config, jump_id, depth + 1)?;
        }
        Ok(())
    }
    check(config, server_id, 0)
}

/// 配置文件所在目录（%APPDATA%\shhd-deploy）
pub fn config_dir() -> PathBuf {
    let base_dir = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    base_dir.join("shhd-deploy")
}

/// 主配置文件路径
pub fn config_file_path() -> PathBuf {
    config_dir().join("config.json")
}

/// 后端发布历史
pub fn releases_file_path() -> PathBuf {
    config_dir().join("releases.json")
}

/// 前端发布历史
pub fn frontend_releases_file_path() -> PathBuf {
    config_dir().join("frontend_releases.json")
}

/// TOFU 主机指纹缓存
pub fn known_hosts_file_path() -> PathBuf {
    config_dir().join("known_hosts.json")
}

/// 敏感字段（密码 / 私钥口令）在磁盘上加密，内存中保持明文。
/// 仅 `servers[].auth` 里两个字段需要处理，其余字段原样保留。
fn secret_field_name(auth: &serde_json::Value) -> Option<&'static str> {
    match auth.get("method").and_then(serde_json::Value::as_str) {
        Some("password") => Some("password"),
        Some("key") => Some("passphrase"),
        _ => None,
    }
}

/// 遍历 `servers[].auth`，对敏感字段调用 `transform`
fn transform_secrets(
    value: &mut serde_json::Value,
    transform: &dyn Fn(&str) -> Result<String>,
) -> Result<()> {
    let Some(servers) = value.get_mut("servers").and_then(serde_json::Value::as_array_mut) else {
        return Ok(());
    };
    for server in servers {
        let Some(auth) = server.get_mut("auth") else {
            continue;
        };
        let Some(field) = secret_field_name(auth) else {
            continue;
        };
        if let Some(serde_json::Value::String(secret)) = auth.get_mut(field) {
            *secret = transform(secret)?;
        }
    }
    Ok(())
}

/// 序列化为落盘 / 导出用的 JSON：密码字段加密为密文
pub fn to_disk_json(config: &AppConfig) -> Result<String> {
    let mut value = serde_json::to_value(config)?;
    transform_secrets(&mut value, &|secret| {
        if secret.is_empty() || crate::crypto::is_encrypted(secret) {
            Ok(secret.to_string())
        } else {
            crate::crypto::encrypt(secret)
        }
    })?;
    Ok(serde_json::to_string_pretty(&value)?)
}

/// 从磁盘 / 导入的 JSON 反序列化：密码字段解密，兼容历史明文。
/// 返回 `(配置, 是否需要回写)`；磁盘上仍存在明文密码时后者为 true，用于一次性迁移。
pub fn from_disk_json(content: &str) -> Result<(AppConfig, bool)> {
    // 兼容带 UTF-8 BOM 的文件（部分编辑器保存时会加上）
    let content = content.trim_start_matches('\u{feff}');
    let mut value: serde_json::Value =
        serde_json::from_str(content).with_context(|| "配置文件格式错误")?;
    // 仅在服务器未显式设置开关时继承旧全局值；非法类型仍由反序列化报错。
    if let Some(enabled) = value.get("sshKeepaliveWhenIdle").and_then(serde_json::Value::as_bool) {
        if let Some(servers) = value.get_mut("servers").and_then(serde_json::Value::as_array_mut) {
            for server in servers {
                if let Some(server) = server.as_object_mut() {
                    let keepalive = server.entry("keepalive").or_insert_with(|| serde_json::json!({}));
                    if let Some(keepalive) = keepalive.as_object_mut() {
                        keepalive.entry("enabled").or_insert(serde_json::Value::Bool(enabled));
                    }
                }
            }
        }
    }
    let plaintext_found = std::cell::Cell::new(false);
    transform_secrets(&mut value, &|secret| {
        if crate::crypto::is_encrypted(secret) {
            crate::crypto::decrypt(secret)
        } else {
            if !secret.is_empty() {
                plaintext_found.set(true);
            }
            Ok(secret.to_string())
        }
    })?;
    let config = serde_json::from_value(value).with_context(|| "配置文件格式错误")?;
    Ok((config, plaintext_found.get()))
}

/// 配置加载结果：配置内容 + 启动时需要向用户提示的警告
pub struct LoadResult {
    pub config: AppConfig,
    /// 非空表示加载出现问题（如配置文件解密失败已备份），需要在界面上提示用户
    pub startup_warning: Option<String>,
}

/// 加载配置；文件不存在时生成默认模板并保存。
/// 配置文件损坏或解密失败（密钥丢失/来自其它机器）时，先备份原文件再回退到默认配置，
/// 避免静默清空、也避免用户后续保存把原配置彻底覆盖丢失。
pub fn load_or_init() -> LoadResult {
    let path = config_file_path();
    if !path.exists() {
        let config = default_template();
        let startup_warning = save(&config)
            .err()
            .map(|error| format!("初始化配置文件失败：{:#}", error));
        return LoadResult {
            config,
            startup_warning,
        };
    }

    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) => {
            return LoadResult {
                config: AppConfig::default(),
                startup_warning: Some(format!(
                    "读取配置文件失败：{}（{}）",
                    path.display(),
                    error
                )),
            };
        }
    };

    match from_disk_json(&content) {
        Ok((config, needs_rewrite)) => {
            if needs_rewrite {
                // 历史明文密码一次性迁移为密文；写失败不阻塞启动
                let _ = save(&config);
            }
            LoadResult {
                config,
                startup_warning: None,
            }
        }
        Err(error) => {
            let backup_path = path.with_extension("json.bak");
            let backup_note = match std::fs::copy(&path, &backup_path) {
                Ok(_) => format!("原文件已备份到 {}", backup_path.display()),
                Err(copy_error) => format!("原文件备份失败（{}）", copy_error),
            };
            let config = default_template();
            let _ = save(&config);
            LoadResult {
                config,
                startup_warning: Some(format!(
                    "配置文件无法读取（{:#}），{}，已重新生成默认配置。",
                    error, backup_note
                )),
            }
        }
    }
}

pub fn save(config: &AppConfig) -> Result<()> {
    let dir = config_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("创建配置目录失败: {}", dir.display()))?;
    let content = to_disk_json(config)?;
    let path = config_file_path();
    std::fs::write(&path, content)
        .with_context(|| format!("写入配置文件失败: {}", path.display()))?;
    Ok(())
}

/// 默认配置模板：按用户实际环境预填，首次运行后在界面中完善主机地址与密码
fn default_template() -> AppConfig {
    AppConfig {
        servers: vec![
            ServerConfig {
                id: "linux-proxy".into(),
                name: "Linux-大带宽代理(跳板机)".into(),
                os: OsType::Linux,
                host: "改成公网IP".into(),
                port: 22,
                username: "root".into(),
                auth: AuthConfig::Password {
                    password: "改成密码".into(),
                },
                jump_server_id: None,
                group: Some("Linux".into()),
                detected_os: None,
                rdp_preset: None,
                sftp_remote_shortcuts: vec![],
                sftp_local_shortcuts: vec![],
                keepalive: ServerKeepalive::default(),
            },
            ServerConfig {
                id: "win-48-5".into(),
                name: "Windows-A(172.16.48.5)".into(),
                os: OsType::Windows,
                host: "172.16.48.5".into(),
                port: 22,
                username: "administrator".into(),
                auth: AuthConfig::Password {
                    password: "改成密码".into(),
                },
                jump_server_id: Some("linux-proxy".into()),
                group: Some("Windows-service组".into()),
                detected_os: None,
                rdp_preset: None,
                sftp_remote_shortcuts: vec![],
                sftp_local_shortcuts: vec![],
                keepalive: ServerKeepalive::default(),
            },
            ServerConfig {
                id: "win-48-16".into(),
                name: "Windows-B(172.16.48.16)".into(),
                os: OsType::Windows,
                host: "172.16.48.16".into(),
                port: 22,
                username: "administrator".into(),
                auth: AuthConfig::Password {
                    password: "改成密码".into(),
                },
                jump_server_id: Some("linux-proxy".into()),
                group: Some("Windows-service组".into()),
                detected_os: None,
                rdp_preset: None,
                sftp_remote_shortcuts: vec![],
                sftp_local_shortcuts: vec![],
                keepalive: ServerKeepalive::default(),
            },
            ServerConfig {
                id: "win-0-10".into(),
                name: "Windows-C(172.16.0.10)".into(),
                os: OsType::Windows,
                host: "172.16.0.10".into(),
                port: 22,
                username: "administrator".into(),
                auth: AuthConfig::Password {
                    password: "改成密码".into(),
                },
                jump_server_id: Some("linux-proxy".into()),
                group: Some("Windows-www组".into()),
                detected_os: None,
                rdp_preset: None,
                sftp_remote_shortcuts: vec![],
                sftp_local_shortcuts: vec![],
                keepalive: ServerKeepalive::default(),
            },
            ServerConfig {
                id: "win-16-8".into(),
                name: "Windows-D(172.16.16.8)".into(),
                os: OsType::Windows,
                host: "172.16.16.8".into(),
                port: 22,
                username: "administrator".into(),
                auth: AuthConfig::Password {
                    password: "改成密码".into(),
                },
                jump_server_id: Some("linux-proxy".into()),
                group: Some("Windows-www组".into()),
                detected_os: None,
                rdp_preset: None,
                sftp_remote_shortcuts: vec![],
                sftp_local_shortcuts: vec![],
                keepalive: ServerKeepalive::default(),
            },
            ServerConfig {
                id: "linux-docker".into(),
                name: "Linux-Docker(新项目)".into(),
                os: OsType::Linux,
                host: "改成IP".into(),
                port: 22,
                username: "root".into(),
                auth: AuthConfig::Password {
                    password: "改成密码".into(),
                },
                jump_server_id: None,
                group: Some("Linux".into()),
                detected_os: None,
                rdp_preset: None,
                sftp_remote_shortcuts: vec![],
                sftp_local_shortcuts: vec![],
                keepalive: ServerKeepalive::default(),
            },
        ],
        tunnels: vec![
            TunnelConfig {
                id: "rdp-win-a".into(),
                name: "RDP-WindowsA".into(),
                via_server_id: "linux-proxy".into(),
                local_port: 13389,
                allow_lan: false,
                remote_host: "172.16.48.5".into(),
                remote_port: 3389,
                auto_start: false,
                group: Some("远程桌面".into()),
            },
            TunnelConfig {
                id: "mysql".into(),
                name: "生产MySQL".into(),
                via_server_id: "linux-proxy".into(),
                local_port: 13306,
                allow_lan: false,
                remote_host: "改成MySQL内网地址".into(),
                remote_port: 3306,
                auto_start: false,
                group: Some("数据库".into()),
            },
            TunnelConfig {
                id: "redis".into(),
                name: "生产Redis".into(),
                via_server_id: "linux-proxy".into(),
                local_port: 16379,
                allow_lan: false,
                remote_host: "改成Redis内网地址".into(),
                remote_port: 6379,
                auto_start: false,
                group: Some("数据库".into()),
            },
        ],
        backend_groups: vec![BackendGroup {
            id: "group-service".into(),
            name: "service组(48.5 / 48.16)".into(),
            server_ids: vec!["win-48-5".into(), "win-48-16".into()],
            primary_server_id: None,
            secondary_server_id: None,
            staging_dir: "D:\\code\\sites\\devlop".into(),
            backup_dir: "D:\\code\\sites\\backup".into(),
            copy_mode: CopyMode::Upload,
            projects: vec![
                BackendProject {
                    id: "brand-service-admin".into(),
                    name: "brand-service/admin".into(),
                    local_bin_dir: "D:\\Code\\JianYue\\build-info\\to-backend\\admin".into(),
                    remote_app_dir: "D:\\code\\sites\\to\\brand-service\\admin".into(),
                    health_check_url: Some("http://localhost:8081/admin/swagger".into()),
                    health_check_retries: 10,
                    health_check_delay_secs: 3,
                    stop_script: String::new(),
                    start_script: String::new(),
                    stop_iis_before_replace: true,
                    ignore_rules: "Configs/\nTemplate/\nfavicon.ico\nGlobal.asax\nLog4net.config\nApplicationInsights.config\nWeb.config".into(),
                    whitelist_rules: String::new(),
                    newer_than: None,
                },
                BackendProject {
                    id: "service-rest".into(),
                    name: "service/rest".into(),
                    local_bin_dir: "D:\\Code\\JianYue\\build-info\\to-backend\\client".into(),
                    remote_app_dir: "D:\\code\\sites\\to\\service\\rest".into(),
                    health_check_url: Some("http://localhost:8083/swagger".into()),
                    health_check_retries: 10,
                    health_check_delay_secs: 3,
                    stop_script: String::new(),
                    start_script: String::new(),
                    stop_iis_before_replace: true,
                    ignore_rules: String::new(),
                    whitelist_rules: String::new(),
                    newer_than: None,
                },
            ],
        }],
        frontend_targets: vec![FrontendTarget {
            id: "mch-web".into(),
            name: "商户后台 Mch-Web".into(),
            server_ids: vec!["linux-proxy".into()],
            local_dir: "D:\\Code\\JianYue\\Pages\\to-frontend\\Mch-Web\\dist".into(),
            remote_dir: "/usr/share/nginx/html/to/brand".into(),
            staging_dir: None,
            delete_extraneous: false,
            group: Some("开发环境".into()),
            pack_command: None,
            pack_work_dir: None,
        }],
        frontend_group_order: vec!["开发环境".into(), "正式环境".into()],
        docker_targets: vec![DockerTarget {
            id: "zx-infra".into(),
            name: "zx-infra 集群".into(),
            server_id: "linux-docker".into(),
            work_dir: "/opt/zx".into(),
            commands: vec![
                "docker compose pull".into(),
                "docker compose up -d".into(),
                "docker compose ps".into(),
            ],
            group: Some("默认".into()),
        }],
        mcp: McpConfig::default(),
        logging: LoggingConfig::default(),
        ssh_idle_timeout_minutes: 0,
        ssh_sudo_enabled: false,
        quick_commands: vec![
            QuickCommand {
                id: "qc-ll".into(),
                name: "详细列表".into(),
                command: "ls -lah".into(),
                group: Some("常用".into()),
            },
            QuickCommand {
                id: "qc-df".into(),
                name: "磁盘空间".into(),
                command: "df -h".into(),
                group: Some("常用".into()),
            },
            QuickCommand {
                id: "qc-docker-ps".into(),
                name: "Docker 容器".into(),
                command: "docker ps".into(),
                group: Some("Docker".into()),
            },
        ],
        sftp_shortcuts: default_sftp_shortcuts(),
        sftp_local_shortcuts: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::{from_disk_json, to_disk_json, ServerKeepalive, TunnelConfig};
    use std::net::{Ipv4Addr, SocketAddr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::{timeout, Duration};

    /// 构造不含真实凭据的服务器配置，用于验证历史配置迁移。
    fn test_server() -> serde_json::Value {
        serde_json::json!({
            "id": "test", "name": "test", "os": "linux", "host": "example",
            "port": 22, "username": "user", "auth": {"method": "password", "password": ""}
        })
    }

    #[test]
    fn keepalive_defaults_to_disabled() {
        assert!(!ServerKeepalive::default().enabled);
        let (config, rewrite) = from_disk_json(&serde_json::json!({"servers": [test_server()]}).to_string()).unwrap();
        assert!(!config.servers[0].keepalive.enabled);
        assert!(!rewrite);
    }

    #[test]
    fn legacy_global_is_inherited_only_without_explicit_enabled() {
        let mut missing_enabled = test_server();
        missing_enabled["keepalive"] = serde_json::json!({"commandEnabled": true, "command": "dangerous"});
        let mut explicit_false = test_server();
        explicit_false["keepalive"] = serde_json::json!({"enabled": false});
        let mut explicit_true = test_server();
        explicit_true["keepalive"] = serde_json::json!({"enabled": true});
        let input = serde_json::json!({"sshKeepaliveWhenIdle": true, "servers": [test_server(), missing_enabled, explicit_false, explicit_true]});
        let (config, _) = from_disk_json(&input.to_string()).unwrap();
        assert_eq!(config.servers.iter().map(|s| s.keepalive.enabled).collect::<Vec<_>>(), vec![true, true, false, true]);
        let input = serde_json::json!({"sshKeepaliveWhenIdle": false, "servers": [test_server()]});
        assert!(!from_disk_json(&input.to_string()).unwrap().0.servers[0].keepalive.enabled);
    }

    #[test]
    fn legacy_fields_are_discarded_on_export_and_import() {
        let mut server = test_server();
        server["keepalive"] = serde_json::json!({
            "enabled": true, "sshProtocol": false, "tcpEnabled": false,
            "commandEnabled": true, "command": "dangerous", "commandIntervalSeconds": 1
        });
        let input = serde_json::json!({"servers": [server], "sshIdleTimeoutMinutes": 17});
        let (config, _) = from_disk_json(&input.to_string()).unwrap();
        let exported = to_disk_json(&config).unwrap();
        let value: serde_json::Value = serde_json::from_str(&exported).unwrap();
        assert_eq!(value["servers"][0]["keepalive"], serde_json::json!({"enabled": true}));
        assert!(value.get("sshKeepaliveWhenIdle").is_none());
        assert_eq!(value["sshIdleTimeoutMinutes"], 17);
        let (imported, _) = from_disk_json(&exported).unwrap();
        assert!(imported.servers[0].keepalive.enabled);
        assert_eq!(imported.ssh_idle_timeout_minutes, 17);
    }

    #[test]
    fn malformed_keepalive_still_reports_an_error() {
        let mut server = test_server();
        server["keepalive"] = serde_json::json!({"enabled": "true"});
        assert!(from_disk_json(&serde_json::json!({"sshKeepaliveWhenIdle": true, "servers": [server]}).to_string()).is_err());
    }

    #[tokio::test]
    async fn tunnel_binding_respects_lan_setting_and_legacy_config() {
        let legacy = serde_json::json!({
            "id": "test", "name": "test", "viaServerId": "jump",
            "localPort": 0, "remoteHost": "192.0.2.1", "remotePort": 3306
        });
        let mut tunnel: TunnelConfig = serde_json::from_value(legacy).unwrap();
        for (allow_lan, expected_ip) in [
            (false, Ipv4Addr::LOCALHOST),
            (true, Ipv4Addr::UNSPECIFIED),
            (false, Ipv4Addr::LOCALHOST),
        ] {
            if allow_lan {
                let mut value = serde_json::to_value(&tunnel).unwrap();
                value["allowLan"] = true.into();
                tunnel = serde_json::from_value(value).unwrap();
            } else if tunnel.allow_lan {
                tunnel.allow_lan = false;
            }
            let listener = TcpListener::bind(tunnel.listen_addr()).await.unwrap();
            let bound = listener.local_addr().unwrap();
            assert_eq!(bound.ip(), expected_ip);
            let client_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, bound.port()));
            timeout(Duration::from_secs(5), async {
                let mut client = TcpStream::connect(client_addr).await.unwrap();
                let (mut server, _) = listener.accept().await.unwrap();
                client.write_all(b"tunnel").await.unwrap();
                let mut received = [0; 6];
                server.read_exact(&mut received).await.unwrap();
                assert_eq!(&received, b"tunnel");
            })
            .await
            .unwrap();
        }
    }
}
