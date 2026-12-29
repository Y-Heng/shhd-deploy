//! SSH 连接、跳板、命令执行与 SFTP 辅助。主机密钥采用 TOFU（首次信任）。

use crate::config::{AppConfig, AuthConfig, OsType, ServerConfig};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use base64::Engine;
use russh::client::{self, Handle};
use russh::keys::{key, load_secret_key};
use russh::ChannelMsg;
use socket2::{SockRef, TcpKeepalive};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::future::Future;
use std::io::{self, ErrorKind, Write};
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio_util::sync::CancellationToken;

// 交互终端需要更快识别无响应的网络。部署、隧道等连接沿用原来的心跳周期。
const TERMINAL_HEARTBEAT: (Duration, usize) = (Duration::from_secs(6), 2);
const SSH_HEARTBEAT: (Duration, usize) = (Duration::from_secs(15), 3);
const TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(30);

/// 连接配置、认证或身份校验出现无法通过重试修复的错误。
#[derive(Debug)]
struct TerminalRetryBlocked(String);

impl std::fmt::Display for TerminalRetryBlocked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for TerminalRetryBlocked {}

/// 判断 SSH 连接错误是否需要用户处理后再连接。
pub fn terminal_retry_blocked(error: &anyhow::Error) -> bool {
    error.is::<TerminalRetryBlocked>()
}

/// 校验主机的指纹。初次连接才允许写入新记录，重连必须命中现有记录。
fn verify_host_key(path: &Path, host: &str, fingerprint: &str, require_known: bool) -> Result<()> {
    let checked = (|| -> Result<()> {
        let dir = path.parent().context("找不到 SSH 主机指纹文件的目录")?;
        fs::create_dir_all(dir).context("无法创建 SSH 主机指纹目录")?;
        // 独立锁文件在原子替换指纹文件时保持不变，确保不同进程也能串行校验和写入。
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("lock"))
            .context("无法打开 SSH 主机指纹锁文件")?;
        lock_known_hosts(&lock).context("无法锁定 SSH 主机指纹文件")?;
        let mut known: HashMap<String, String> = match fs::read_to_string(path) {
            Ok(content) => serde_json::from_str(&content).context("SSH 主机指纹文件格式错误")?,
            Err(error) if error.kind() == ErrorKind::NotFound => HashMap::new(),
            Err(error) => return Err(error).context("无法读取 SSH 主机指纹文件"),
        };
        match known.get(host) {
            Some(saved) if saved == fingerprint => Ok(()),
            Some(saved) => bail!(
                "密钥指纹发生变化，可能存在中间人攻击。已保存：{saved}，当前：{fingerprint}。请先独立核实服务器指纹"
            ),
            None if require_known => bail!("缺少已信任的密钥指纹，请核实服务器后手动连接"),
            None => {
                known.insert(host.to_owned(), fingerprint.to_owned());
                let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
                serde_json::to_writer_pretty(&mut temporary, &known)?;
                temporary.flush()?;
                temporary.as_file().sync_all()?;
                temporary.persist(path).context("无法保存 SSH 主机指纹")?;
                Ok(())
            }
        }
    })();
    checked.map_err(|error| match error.downcast_ref::<TryLockError>() {
        Some(TryLockError::WouldBlock) => {
            error.context(format!("主机 {host} 的 SSH 主机指纹文件正在使用"))
        }
        _ => TerminalRetryBlocked(format!("主机 {host} 指纹校验失败：{error:#}")).into(),
    })
}

/// 有限等待其他握手持有的指纹锁，超时可由自动重连重试。
fn lock_known_hosts(lock: &File) -> std::result::Result<(), TryLockError> {
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match lock.try_lock() {
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

/// russh 客户端事件处理器：负责主机密钥校验
pub struct SshHandler {
    /// host:port 形式，作为 known_hosts 的键
    host_key_id: String,
    known_hosts_path: Arc<Path>,
    require_known_host: bool,
    terminal_slots: Option<Arc<tokio::sync::Semaphore>>,
}

#[async_trait]
impl client::Handler for SshHandler {
    type Error = anyhow::Error;

    /// 确认服务器提供的主机密钥，并在首次校验成功后禁止本连接再添加指纹。
    async fn check_server_key(
        &mut self,
        server_public_key: &key::PublicKey,
    ) -> Result<bool, Self::Error> {
        let fingerprint = server_public_key.fingerprint();
        let path = self.known_hosts_path.clone();
        let host = self.host_key_id.clone();
        let require_known = self.require_known_host;
        tokio::task::spawn_blocking(move || {
            verify_host_key(&path, &host, &fingerprint, require_known)
        })
        .await??;
        self.require_known_host = true;
        Ok(true)
    }

    /// 为一帧终端输出预留额度，直到终端确认消费；非终端连接无需限流。
    async fn data(
        &mut self,
        _: russh::ChannelId,
        _: &[u8],
        _: &mut client::Session,
    ) -> Result<(), Self::Error> {
        if let Some(slots) = &self.terminal_slots {
            slots.acquire().await?.forget();
        }
        Ok(())
    }

    /// 将扩展输出（如 stderr）纳入同一终端额度。
    async fn extended_data(
        &mut self,
        channel: russh::ChannelId,
        _: u32,
        data: &[u8],
        session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        self.data(channel, data, session).await
    }
}

/// 一条 SSH 连接；持有跳板链上所有会话句柄以保活
pub struct SshConnection {
    pub handle: Handle<SshHandler>,
    pub server: ServerConfig,
    /// 跳板机会话必须保持存活，否则链路中断
    _parents: Vec<Handle<SshHandler>>,
    /// 直连上一跳跳板机配置（用于先把文件传到跳板再内网拷贝）
    pub jump_server: Option<ServerConfig>,
    /// 是否让远端命令统一用 sudo 提权（来自全局配置，仅 Linux 生效）
    pub sudo_enabled: bool,
}

impl SshConnection {
    /// 返回底层 SSH 驱动是否已经关闭。
    pub fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    /// 获取最靠近目标主机的跳板连接，直连则无跳板。
    pub fn nearest_jump_handle(&self) -> Option<&Handle<SshHandler>> {
        self._parents.last()
    }

    /// russh 的定时器只能在建连时配置。旧连接中途开启保活时，用同一连接上的
    /// 空通道确认整条链路仍可往返，不申请 PTY、不执行命令，也不影响现有 shell。
    pub async fn monitor_live_keepalive(
        &self,
        mut enabled: tokio::sync::watch::Receiver<bool>,
    ) -> String {
        loop {
            if enabled.wait_for(|value| *value).await.is_err() {
                return "终端保活设置已关闭".into();
            }
            tokio::select! {
                _ = enabled.changed() => continue,
                _ = tokio::time::sleep(TERMINAL_HEARTBEAT.0) => {}
            }
            if !*enabled.borrow() {
                continue;
            }
            let probe = async {
                match self.handle.channel_open_session().await {
                    Ok(channel) => channel.close().await,
                    // MaxSessions=1 等策略会拒绝新通道，收到明确拒绝同样说明链路正常。
                    Err(russh::Error::ChannelOpenFailure(_)) => Ok(()),
                    Err(error) => Err(error),
                }
            };
            match tokio::time::timeout(TERMINAL_HEARTBEAT.0 * 3, probe).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return format!("SSH 链路检查失败：{error}"),
                Err(_) if *enabled.borrow() => return "SSH 链路无响应".into(),
                Err(_) => {}
            }
        }
    }

    /// 构造非交互 Linux 命令：开启 sudo 时用 `sudo -S` 提权，否则用普通登录 shell
    pub fn linux_command(&self, script: &str) -> String {
        if self.sudo_enabled && self.server.os == OsType::Linux {
            sudo_shell_command(script)
        } else {
            shell_command(script)
        }
    }

    /// 开启 sudo 时，需要经 stdin 把登录密码喂给 `sudo -S`
    fn sudo_stdin(&self) -> Option<Vec<u8>> {
        if !self.sudo_enabled || self.server.os != OsType::Linux {
            return None;
        }
        match &self.server.auth {
            AuthConfig::Password { password } => {
                let mut bytes = password.as_bytes().to_vec();
                bytes.push(b'\n');
                Some(bytes)
            }
            // 私钥登录无法提供 sudo 密码，依赖目标机配置的免密 sudo
            AuthConfig::Key { .. } => None,
        }
    }
}

/// 说明本机到该服务器怎么走（跳板机 ≠ 隧道页的端口映射）
pub fn describe_route(config: &AppConfig, server: &ServerConfig) -> String {
    match &server.jump_server_id {
        Some(jump_id) => {
            let jump_name = config
                .find_server(jump_id)
                .map(|jump| jump.name.as_str())
                .unwrap_or(jump_id);
            format!(
                "经跳板机 {} → {} ({}:{})",
                jump_name, server.name, server.host, server.port
            )
        }
        None => format!("直连 {} ({}:{})", server.name, server.host, server.port),
    }
}

/// 已建立连接时的路径说明
pub fn describe_connection(conn: &SshConnection) -> String {
    match &conn.jump_server {
        Some(jump) => format!(
            "经跳板机 {} ({}) → {} ({}:{})",
            jump.name, jump.host, conn.server.name, conn.server.host, conn.server.port
        ),
        None => format!(
            "直连 {} ({}:{})",
            conn.server.name, conn.server.host, conn.server.port
        ),
    }
}

/// 根据连接路径的统一保活策略生成 russh 配置。
fn client_config(keepalive: Option<(Duration, usize)>) -> Arc<client::Config> {
    // keepalive_max 仅在 keepalive_interval 为 Some 时生效（russh 只在心跳定时器触发时检查）
    let (keepalive_interval, keepalive_max) = match keepalive {
        Some((interval, max)) => (Some(interval), max),
        None => (None, 3),
    };
    Arc::new(client::Config {
        keepalive_interval,
        keepalive_max,
        // 网络保活单独运行，终端空闲超时由终端会话处理。
        inactivity_timeout: None,
        // 加大窗口与单包，利于 RDP / 大流量转发
        window_size: 16 * 1024 * 1024,
        maximum_packet_size: 65535,
        ..Default::default()
    })
}

/// 在物理 TCP 连接上启用系统级保活，并记录系统拒绝此选项的诊断。
fn apply_tcp_keepalive(stream: &tokio::net::TcpStream, idle: Option<Duration>) {
    let Some(idle) = idle else { return };
    let keepalive = TcpKeepalive::new().with_time(idle).with_interval(idle);
    if let Err(error) = SockRef::from(stream).set_tcp_keepalive(&keepalive) {
        crate::logger::append_log(&format!("无法启用 SSH TCP 保活：{error}"));
    }
}

/// 直连 TCP 并关闭 Nagle，降低交互延迟（RDP / 隧道转发关键）
async fn connect_tcp_nodelay(
    host: &str,
    port: u16,
    tcp_keepalive: Option<Duration>,
) -> Result<tokio::net::TcpStream> {
    let stream = tokio::net::TcpStream::connect((host, port))
        .await
        .with_context(|| format!("TCP 连接 {}:{} 失败", host, port))?;
    let _ = stream.set_nodelay(true);
    apply_tcp_keepalive(&stream, tcp_keepalive);
    Ok(stream)
}

/// 使用服务器配置认证，区分凭据错误和认证过程中断线。
async fn authenticate(handle: &mut Handle<SshHandler>, server: &ServerConfig) -> Result<()> {
    let success = match &server.auth {
        AuthConfig::Password { password } => {
            handle
                .authenticate_password(&server.username, password)
                .await?
        }
        AuthConfig::Key {
            key_path,
            passphrase,
        } => {
            let private_key =
                load_secret_key(key_path, passphrase.as_deref()).map_err(|error| {
                    TerminalRetryBlocked(format!("加载私钥失败：{key_path}（{error}）"))
                })?;
            handle
                .authenticate_publickey(&server.username, Arc::new(private_key))
                .await?
        }
    };
    if !success {
        // russh 0.46 的认证 API 同样会在会话接收端关闭时返回 false。
        if handle.is_closed() {
            bail!("服务器 {} 在认证期间断开连接", server.name);
        }
        return Err(TerminalRetryBlocked(format!(
            "服务器 {} 认证失败，请检查用户名/密码/密钥",
            server.name
        ))
        .into());
    }
    Ok(())
}

/// 将底层连接/握手错误转成更易懂的中文说明
pub fn explain_connect_error(error: &anyhow::Error, server: &ServerConfig) -> String {
    let raw = format!("{:#}", error);
    let lower = raw.to_ascii_lowercase();
    let address = format!("{}:{}", server.host, server.port);
    let is_windows = matches!(server.os, OsType::Windows);
    let rdp_hint = if server.port == 3389 {
        " 端口 3389 通常是 RDP，本工具测试连接走 SSH 协议；请改为 OpenSSH 端口（默认 22），并确认已安装/启用 OpenSSH Server。"
    } else if is_windows {
        " Windows 请确认已开启 OpenSSH Server，端口一般为 22（不是 RDP 的 3389）。"
    } else {
        ""
    };

    if lower.contains("connection refused")
        || lower.contains("actively refused")
        || lower.contains("拒绝")
        || (lower.contains("wsaconnect") && lower.contains("10061"))
    {
        return format!(
            "连接被拒绝（{}）。目标未在该端口监听 SSH，或防火墙拦截。{}",
            address, rdp_hint
        );
    }
    if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("time out")
        || lower.contains("10060")
    {
        return format!(
            "连接超时（{}）。请检查主机地址、网络与防火墙。{}",
            address, rdp_hint
        );
    }
    if lower.contains("handshake")
        || lower.contains("protocol")
        || (lower.contains("ssh") && (lower.contains("banner") || lower.contains("version")))
        || lower.contains("reset by peer")
        || lower.contains("forcibly closed")
        || lower.contains("10054")
    {
        return format!(
            "SSH 协议握手失败（{}）。端口可达但对方不是 SSH 服务（例如填了 RDP 3389），或 OpenSSH 未正常工作。{}",
            address, rdp_hint
        );
    }
    if lower.contains("no route")
        || lower.contains("network unreachable")
        || lower.contains("11001")
    {
        return format!("无法到达主机（{}）。请检查地址与网络。", address);
    }
    format!(
        "连接服务器 {}（{}）失败：{}{}",
        server.name, address, raw, rdp_hint
    )
}

/// 整条连接路径共用的协议心跳、物理 TCP 保活和主机指纹策略。
struct ConnectionPolicy {
    heartbeat: Option<(Duration, usize)>,
    tcp_keepalive: Option<Duration>,
    known_hosts_path: Arc<Path>,
    require_known_host: bool,
    cancel: Option<CancellationToken>,
}

impl ConnectionPolicy {
    /// 根据目标服务器的开关，为目标和所有跳板生成同一套终端策略。
    fn for_terminal(
        enabled: bool,
        reconnect: bool,
        known_hosts_path: Arc<Path>,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            heartbeat: enabled.then_some(TERMINAL_HEARTBEAT),
            tcp_keepalive: enabled.then_some(TCP_KEEPALIVE_IDLE),
            known_hosts_path,
            require_known_host: reconnect,
            cancel: Some(cancel),
        }
    }
}

/// 建立到目标服务器的连接；jump_server_id 存在时递归先连跳板机，
/// 再在跳板机上开 direct-tcpip 通道抵达目标
pub async fn connect(config: &AppConfig, server_id: &str) -> Result<SshConnection> {
    connect_with_trust(config, server_id, false).await
}

/// 后台探测等衍生连接仅允许已核验的主机，不能在重连期间重新信任指纹。
pub(crate) async fn connect_with_trust(
    config: &AppConfig,
    server_id: &str,
    require_known_host: bool,
) -> Result<SshConnection> {
    let policy = ConnectionPolicy {
        heartbeat: Some(SSH_HEARTBEAT),
        tcp_keepalive: None,
        known_hosts_path: crate::config::known_hosts_file_path().into(),
        require_known_host,
        cancel: None,
    };
    connect_inner(config, server_id, 0, None, &policy).await
}

/// 建立交互终端连接。重连时每一跳都必须使用已信任的指纹。
pub async fn connect_terminal(
    config: &AppConfig,
    server_id: &str,
    slots: Arc<tokio::sync::Semaphore>,
    reconnect: bool,
    cancel: CancellationToken,
) -> Result<SshConnection> {
    connect_terminal_with_store(
        config,
        server_id,
        slots,
        reconnect,
        crate::config::known_hosts_file_path().into(),
        cancel,
    )
    .await
}

/// 搭建终端连接并使用指定的指纹存储，便于回环测试隔离真实指纹。
async fn connect_terminal_with_store(
    config: &AppConfig,
    server_id: &str,
    slots: Arc<tokio::sync::Semaphore>,
    reconnect: bool,
    known_hosts_path: Arc<Path>,
    cancel: CancellationToken,
) -> Result<SshConnection> {
    let server = find_connection_server(config, server_id)?;
    let policy = ConnectionPolicy::for_terminal(
        server.keepalive.enabled,
        reconnect,
        known_hosts_path,
        cancel,
    );
    connect_inner(config, server_id, 0, Some(slots), &policy).await
}

/// 回环测试从显式指定的临时路径读取和保存整条路径的主机指纹。
#[cfg(test)]
pub(crate) async fn connect_terminal_for_test(
    config: &AppConfig,
    server_id: &str,
    slots: Arc<tokio::sync::Semaphore>,
    reconnect: bool,
    known_hosts_path: &Path,
    cancel: CancellationToken,
) -> Result<SshConnection> {
    connect_terminal_with_store(
        config,
        server_id,
        slots,
        reconnect,
        known_hosts_path.into(),
        cancel,
    )
    .await
}

/// 将终端的取消信号传播到底层 SSH 驱动，即使驱动卡在密钥交换也会中断 I/O。
struct SshStream<S> {
    inner: S,
    wait_cancel: Option<Pin<Box<dyn Future<Output = ()> + Send>>>,
    cancelled: bool,
}

impl<S> SshStream<S> {
    /// 包装物理 TCP 或跳板子通道，普通 SSH 连接没有终端取消信号。
    fn new(inner: S, policy: &ConnectionPolicy) -> Self {
        Self {
            inner,
            wait_cancel: policy.cancel.clone().map(|cancel| {
                Box::pin(cancel.cancelled_owned()) as Pin<Box<dyn Future<Output = ()> + Send>>
            }),
            cancelled: false,
        }
    }

    /// 注册取消时的唤醒，并对已取消的操作返回可终止驱动的 I/O 错误。
    fn check_cancelled(&mut self, cx: &mut TaskContext<'_>) -> io::Result<()> {
        if self
            .wait_cancel
            .as_mut()
            .is_some_and(|cancel| cancel.as_mut().poll(cx).is_ready())
        {
            self.wait_cancel = None;
            self.cancelled = true;
        }
        if self.cancelled {
            return Err(io::Error::new(
                ErrorKind::ConnectionAborted,
                "SSH 终端连接已取消",
            ));
        }
        Ok(())
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for SshStream<S> {
    /// 底层读取与取消都能唤醒驱动。
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.check_cancelled(cx)?;
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for SshStream<S> {
    /// 向物理连接或跳板通道写入，取消时不继续排队。
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.check_cancelled(cx)?;
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    /// 刷新未取消的连接，避免网络不可达时刷新阻碍关闭。
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        self.check_cancelled(cx)?;
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    /// 正常连接调用底层关闭；取消时通过 I/O 错误结束驱动。
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        self.check_cancelled(cx)?;
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 获取目标或跳板的配置，缺少配置需要用户修复。
fn find_connection_server<'a>(config: &'a AppConfig, server_id: &str) -> Result<&'a ServerConfig> {
    config
        .find_server(server_id)
        .map_err(|error| TerminalRetryBlocked(error.to_string()).into())
}

/// 保留底层错误类型，并为常见网络故障提供面向用户的诊断。
fn diagnose_connect_error(error: anyhow::Error, server: &ServerConfig) -> anyhow::Error {
    if terminal_retry_blocked(&error) {
        return error;
    }
    let explanation = explain_connect_error(&error, server);
    error.context(explanation)
}

/// 沿配置的跳板链递归建连并逐跳认证，返回拥有完整路径句柄的目标连接。
async fn connect_inner(
    config: &AppConfig,
    server_id: &str,
    depth: u8,
    terminal_slots: Option<Arc<tokio::sync::Semaphore>>,
    policy: &ConnectionPolicy,
) -> Result<SshConnection> {
    if depth > 4 {
        return Err(TerminalRetryBlocked("跳板机链过深或存在循环引用".into()).into());
    }
    let server = find_connection_server(config, server_id)?.clone();
    let handler = SshHandler {
        host_key_id: format!("{}:{}", server.host, server.port),
        known_hosts_path: policy.known_hosts_path.clone(),
        require_known_host: policy.require_known_host,
        terminal_slots,
    };

    let (mut handle, parents, jump_server) = match &server.jump_server_id {
        None => {
            let stream = connect_tcp_nodelay(&server.host, server.port, policy.tcp_keepalive)
                .await
                .map_err(|error| diagnose_connect_error(error, &server))?;
            let handle = client::connect_stream(
                client_config(policy.heartbeat),
                SshStream::new(stream, policy),
                handler,
            )
            .await
            .map_err(|error| diagnose_connect_error(error, &server))?;
            (handle, Vec::new(), None)
        }
        Some(jump_id) => {
            let jump_conn =
                Box::pin(connect_inner(config, jump_id, depth + 1, None, policy)).await?;
            let jump_server = jump_conn.server.clone();
            let channel = jump_conn
                .handle
                .channel_open_direct_tcpip(&server.host, server.port as u32, "127.0.0.1", 0)
                .await
                .map_err(|error| {
                    anyhow!(explain_connect_error(
                        &anyhow!(
                            "经跳板机打开到 {}:{} 的通道失败: {}",
                            server.host,
                            server.port,
                            error
                        ),
                        &server
                    ))
                })?;
            let handle = client::connect_stream(
                client_config(policy.heartbeat),
                SshStream::new(channel.into_stream(), policy),
                handler,
            )
            .await
            .map_err(|error| diagnose_connect_error(error, &server))?;
            // 展开跳板链，全部保活
            let mut parents = jump_conn._parents;
            parents.push(jump_conn.handle);
            (handle, parents, Some(jump_server))
        }
    };

    authenticate(&mut handle, &server).await?;

    Ok(SshConnection {
        handle,
        server,
        _parents: parents,
        jump_server,
        sudo_enabled: config.ssh_sudo_enabled,
    })
}

/// 远程命令执行结果
pub struct ExecOutput {
    pub exit_code: u32,
    pub stdout: String,
    pub stderr: String,
}

impl ExecOutput {
    pub fn success(&self) -> bool {
        self.exit_code == 0
    }
    pub fn combined(&self) -> String {
        let mut text = strip_clixml(&self.stdout);
        let stderr = strip_clixml(&self.stderr);
        if !stderr.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&stderr);
        }
        text
    }
}

/// PowerShell 经 SSH 非交互执行时，会把进度记录打成 CLIXML，需从输出里去掉
pub fn is_clixml_noise(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("#< CLIXML")
        || trimmed.contains("http://schemas.microsoft.com/powershell/2004")
}

/// 去掉 PowerShell CLIXML 进度噪声，保留真实错误文本
pub fn strip_clixml(text: &str) -> String {
    text.lines()
        .filter(|line| !is_clixml_noise(line))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// 字节转字符串：优先 UTF-8，失败则按 GBK 解码（中文 Windows cmd 默认编码）
fn decode_output(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => {
            let (decoded, _, _) = encoding_rs::GBK.decode(bytes);
            decoded.into_owned()
        }
    }
}

/// 执行远程命令并等待结束，可选逐行回调实时输出
pub async fn exec(
    conn: &SshConnection,
    command: &str,
    on_line: Option<&mut (dyn FnMut(&str) + Send)>,
) -> Result<ExecOutput> {
    // 开启 sudo 时把登录密码经 stdin 喂给 `sudo -S`
    let stdin = conn.sudo_stdin();
    exec_inner(&conn.handle, command, stdin.as_deref(), on_line).await
}

/// 执行 Windows PowerShell 脚本并返回退出状态及输出。长脚本通过 SSH 标准输入传输，
/// 由短命令解码执行，避免 Windows 默认 SSH shell 的命令行长度限制。
pub(crate) async fn exec_powershell_script(
    conn: &SshConnection,
    script: &str,
    on_line: Option<&mut (dyn FnMut(&str) + Send)>,
) -> Result<ExecOutput> {
    let command = powershell_command(script);
    if command.len() <= 7900 {
        return exec(conn, &command, on_line).await;
    }
    let driver = powershell_command(
        r#"$source = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([Console]::In.ReadToEnd()))
& ([ScriptBlock]::Create($source + "`n" + 'if (-not $?) { exit 1 }'))
if (-not $?) { exit 1 }"#,
    );
    let input = base64::engine::general_purpose::STANDARD.encode(script);
    exec_inner(&conn.handle, &driver, Some(input.as_bytes()), on_line).await
}

/// 在指定 SSH 句柄上执行命令（可用于跳板机本身）
pub async fn exec_on(
    handle: &Handle<SshHandler>,
    command: &str,
    on_line: Option<&mut (dyn FnMut(&str) + Send)>,
) -> Result<ExecOutput> {
    exec_inner(handle, command, None, on_line).await
}

/// 执行 SSH 命令，写完可选的 stdin 后发送 EOF。服务器拒绝命令、返回终止信号或未报告退出状态时返回错误。
async fn exec_inner(
    handle: &Handle<SshHandler>,
    command: &str,
    stdin: Option<&[u8]>,
    mut on_line: Option<&mut (dyn FnMut(&str) + Send)>,
) -> Result<ExecOutput> {
    let mut channel = handle.channel_open_session().await?;
    channel.exec(true, command).await?;
    if let Some(bytes) = stdin {
        channel.data(bytes).await?;
        // 关闭 stdin，避免 sudo 等待更多输入
        channel.eof().await?;
    }

    let mut stdout: Vec<u8> = Vec::new();
    let mut stderr: Vec<u8> = Vec::new();
    let mut exit_code = None;
    let mut line_buffer: Vec<u8> = Vec::new();

    while let Some(msg) = channel.wait().await {
        match msg {
            ChannelMsg::Data { ref data } => {
                stdout.extend_from_slice(data);
                if let Some(callback) = on_line.as_mut() {
                    line_buffer.extend_from_slice(data);
                    while let Some(pos) = line_buffer.iter().position(|byte| *byte == b'\n') {
                        let line: Vec<u8> = line_buffer.drain(..=pos).collect();
                        let text = decode_output(&line);
                        callback(text.trim_end_matches(['\r', '\n']));
                    }
                }
            }
            ChannelMsg::ExtendedData { ref data, ext } => {
                if ext == 1 {
                    stderr.extend_from_slice(data);
                }
            }
            ChannelMsg::ExitStatus { exit_status } => {
                exit_code = Some(exit_status);
            }
            ChannelMsg::Failure => bail!("SSH 服务器拒绝执行命令"),
            ChannelMsg::ExitSignal { signal_name, error_message, .. } => {
                bail!("SSH 命令被信号 {signal_name:?} 终止: {error_message}");
            }
            _ => {}
        }
    }
    // 输出剩余不带换行的内容
    if let Some(callback) = on_line.as_mut() {
        if !line_buffer.is_empty() {
            let text = decode_output(&line_buffer);
            callback(text.trim_end_matches(['\r', '\n']));
        }
    }

    Ok(ExecOutput {
        exit_code: exit_code.context("SSH 命令通道关闭前未返回退出状态")?,
        stdout: decode_output(&stdout),
        stderr: decode_output(&stderr),
    })
}

/// 将 PowerShell 脚本包装成 EncodedCommand 形式执行，彻底避免 cmd/PS 双层引号转义问题
pub fn powershell_command(script: &str) -> String {
    // 关闭进度流，避免 SSH 捕获到 #< CLIXML 噪声
    let wrapped = format!("$ProgressPreference = 'SilentlyContinue'\n{}", script);
    let utf16_bytes: Vec<u8> = wrapped
        .encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16_bytes);
    format!(
        "powershell -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {}",
        encoded
    )
}

/// 单引号转义后包装为 Linux shell 命令
pub fn shell_command(script: &str) -> String {
    let escaped = script.replace('\'', "'\\''");
    format!("sh -lc '{}'", escaped)
}

/// 用 sudo 提权执行：`-S` 从 stdin 读密码，`-p ''` 关闭提示符，`sh -lc` 保留登录环境
pub fn sudo_shell_command(script: &str) -> String {
    let escaped = script.replace('\'', "'\\''");
    format!("sudo -S -p '' sh -lc '{}'", escaped)
}

/// 从探测命令输出解析系统类型
pub fn parse_detected_os(output: &str) -> Option<String> {
    let lower = output.to_lowercase();
    if lower.contains("windows") {
        return Some("windows".into());
    }
    if lower.contains("ubuntu") {
        return Some("ubuntu".into());
    }
    if lower.contains("centos")
        || lower.contains("rhel")
        || lower.contains("rocky")
        || lower.contains("almalinux")
    {
        return Some("centos".into());
    }
    if lower.contains("linux") {
        return Some("linux".into());
    }
    None
}

/// 连接成功后执行探测命令，返回 (解析出的系统类型, 原始输出)
pub async fn probe_os(conn: &SshConnection) -> Result<(Option<String>, String)> {
    // Windows 不用 PowerShell/WMI：Get-CimInstance 首次加载模块经常要数秒
    let probe_command = match conn.server.os {
        OsType::Linux => conn.linux_command(
            "uname -srm; [ -f /etc/os-release ] && grep -iE '^(ID|ID_LIKE|NAME)=' /etc/os-release",
        ),
        OsType::Windows => "cmd /c ver".to_string(),
    };
    let output = exec(conn, &probe_command, None).await?;
    let combined = output.combined().trim().to_string();
    let detected = parse_detected_os(&combined);
    Ok((detected, combined))
}

/// Windows OpenSSH 单包过大不稳定；经跳板时机密逐包确认，所以允许流水线并发写入
pub const SFTP_WRITE_CHUNK: usize = 32 * 1024;
const SFTP_WRITE_CHUNK_LINUX: usize = 128 * 1024;

/// 按目标系统选择 SFTP 写包大小
pub fn sftp_write_chunk(os: OsType) -> usize {
    match os {
        OsType::Windows => SFTP_WRITE_CHUNK,
        OsType::Linux => SFTP_WRITE_CHUNK_LINUX,
    }
}

fn sftp_concurrent_writes(os: OsType) -> usize {
    match os {
        OsType::Windows => 4,
        OsType::Linux => 4,
    }
}

/// 打开 SFTP 会话
pub async fn open_sftp(conn: &SshConnection) -> Result<russh_sftp::client::SftpSession> {
    open_sftp_handle(&conn.handle, conn.server.os).await
}

/// 在已有会话句柄上打开 SFTP（可指向跳板机）
pub async fn open_sftp_handle(
    handle: &Handle<SshHandler>,
    os: OsType,
) -> Result<russh_sftp::client::SftpSession> {
    let channel = handle.channel_open_session().await?;
    channel.request_subsystem(true, "sftp").await?;
    let chunk = sftp_write_chunk(os) as u32;
    let sftp_config = russh_sftp::client::Config {
        max_packet_len: chunk,
        max_concurrent_writes: sftp_concurrent_writes(os),
        request_timeout_secs: 120,
    };
    let sftp = russh_sftp::client::SftpSession::new_with_config(channel.into_stream(), sftp_config)
        .await
        .context("建立 SFTP 会话失败")?;
    sftp.set_timeout(120);
    Ok(sftp)
}

/// 远程路径统一使用正斜杠（Windows OpenSSH 的 SFTP 也接受 D:/xxx 形式）
pub fn to_sftp_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// 递归创建远端目录（已存在则忽略）
pub async fn sftp_mkdir_all(sftp: &russh_sftp::client::SftpSession, path: &str) -> Result<()> {
    let normalized = to_sftp_path(path);
    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let mut current = String::new();
    let starts_with_root = normalized.starts_with('/');
    for (index, segment) in segments.iter().enumerate() {
        if index == 0 && !starts_with_root {
            // Windows 盘符段（如 D:）不需要创建
            current = segment.to_string();
            if segment.ends_with(':') {
                continue;
            }
        } else if current.is_empty() && starts_with_root {
            current = format!("/{}", segment);
        } else {
            current = format!("{}/{}", current, segment);
        }
        // 已存在则跳过
        if sftp.metadata(current.clone()).await.is_ok() {
            continue;
        }
        // 创建失败且确实不存在才报错（并发/竞态下容错）
        if let Err(error) = sftp.create_dir(current.clone()).await {
            if sftp.metadata(current.clone()).await.is_err() {
                return Err(anyhow!("创建远端目录 {} 失败: {}", current, error));
            }
        }
    }
    Ok(())
}

pub(crate) fn sh_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 跳板机内网拷到 Windows 的脚本：必须走密码，不能开 BatchMode（否则 Permission denied）
fn jump_intranet_copy_script(
    payload_path: &str,
    askpass_path: &str,
    user_host: &str,
    remote_path: &str,
    port: u16,
) -> String {
    format!(
        r#"#!/bin/sh
SRC={src}
ASKPASS={askpass}
USERHOST={user_host}
REMOTE={remote}
PORT={port}
OPTS='-F /dev/null -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o GlobalKnownHostsFile=/dev/null -o PreferredAuthentications=password,keyboard-interactive -o PubkeyAuthentication=no -o NumberOfPasswordPrompts=1'
if command -v sshpass >/dev/null 2>&1 && command -v scp >/dev/null 2>&1; then
  SSHPASS=$(sh "$ASKPASS")
  export SSHPASS
  if sshpass -e scp -P "$PORT" $OPTS "$SRC" "$USERHOST:$REMOTE"; then exit 0; fi
fi
DISPLAY=${{DISPLAY:-:0}}
export DISPLAY
SSH_ASKPASS="$ASKPASS"
export SSH_ASKPASS
SSH_ASKPASS_REQUIRE=force
export SSH_ASKPASS_REQUIRE
if command -v scp >/dev/null 2>&1; then
  if scp -P "$PORT" $OPTS "$SRC" "$USERHOST:$REMOTE" </dev/null; then exit 0; fi
fi
if command -v sftp >/dev/null 2>&1; then
  if printf 'put %s %s\n' "$SRC" "$REMOTE" | sftp -P "$PORT" $OPTS "$USERHOST"; then exit 0; fi
  echo "跳板机内网 sftp 到 Windows 仍失败" >&2
  exit 1
fi
echo "跳板机缺少 scp/sftp，无法内网拷贝到 Windows" >&2
exit 1
"#,
        src = sh_single_quote(payload_path),
        askpass = sh_single_quote(askpass_path),
        user_host = sh_single_quote(user_host),
        remote = sh_single_quote(remote_path),
        port = port,
    )
}

fn windows_sftp_abs(path: &str) -> String {
    let normalized = to_sftp_path(path);
    if normalized.starts_with('/') {
        normalized
    } else {
        format!("/{}", normalized)
    }
}

/// 跳板机临时目录上的中转包，用完后应 cleanup
pub struct JumpStagedPayload {
    work_dir: String,
    payload_path: String,
}

async fn sftp_write_all(
    sftp: &russh_sftp::client::SftpSession,
    remote_path: &str,
    bytes: &[u8],
) -> Result<()> {
    let mut remote = sftp
        .create(remote_path.to_string())
        .await
        .with_context(|| format!("在跳板机创建文件失败: {}", remote_path))?;
    remote.write_all(bytes).await?;
    remote.flush().await?;
    remote.shutdown().await?;
    Ok(())
}

/// 把本地文件传到 Linux 跳板机临时目录，供后续内网分发
pub async fn stage_on_jump(
    conn: &SshConnection,
    local_path: &Path,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<JumpStagedPayload> {
    let jump_handle = conn
        .nearest_jump_handle()
        .context("没有跳板机会话，无法中转上传")?;
    let jump_server = conn
        .jump_server
        .as_ref()
        .context("没有跳板机配置，无法中转上传")?;
    if jump_server.os != OsType::Linux {
        bail!("跳板机 {} 不是 Linux，无法用内网拷贝中转", jump_server.name);
    }

    let stamp = uuid::Uuid::new_v4().to_string();
    let work_dir = format!("/tmp/shhd-deploy-{}", stamp);
    let payload_path = format!("{}/payload.bin", work_dir);
    let sftp = open_sftp_handle(jump_handle, OsType::Linux).await?;
    sftp_mkdir_all(&sftp, &work_dir).await?;

    let mut local_file = tokio::fs::File::open(local_path)
        .await
        .with_context(|| format!("打开本地文件失败: {}", local_path.display()))?;
    let total = local_file.metadata().await?.len();
    let mut remote = sftp
        .create(payload_path.clone())
        .await
        .with_context(|| format!("在跳板机创建中转文件失败: {}", payload_path))?;
    let chunk_size = sftp_write_chunk(OsType::Linux);
    let mut buffer = vec![0u8; chunk_size];
    let mut sent = 0u64;
    loop {
        let read = local_file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        remote.write_all(&buffer[..read]).await?;
        sent += read as u64;
        on_progress(sent, total);
    }
    remote.flush().await?;
    remote.shutdown().await?;
    Ok(JumpStagedPayload {
        work_dir,
        payload_path,
    })
}

/// 跳板机已有的 zip 内网拷到一台 Windows
pub async fn copy_jump_payload_to_windows(
    jump_conn: &SshConnection,
    staging: &JumpStagedPayload,
    target: &SshConnection,
    windows_remote_path: &str,
) -> Result<()> {
    let jump_handle = jump_conn.nearest_jump_handle().context("没有跳板机会话")?;
    let AuthConfig::Password { password } = &target.server.auth else {
        bail!("经跳板机中转需要目标 Windows 使用密码认证");
    };

    let dest_abs = windows_sftp_abs(windows_remote_path);
    let user_host = format!("{}@{}", target.server.username, target.server.host);
    let win_path = to_sftp_path(windows_remote_path);
    let win_sftp = open_sftp(target).await?;
    if let Some(slash) = win_path.rfind('/') {
        if slash > 0 {
            sftp_mkdir_all(&win_sftp, &win_path[..slash]).await?;
        }
    }
    drop(win_sftp);

    let tag = uuid::Uuid::new_v4().to_string();
    let askpass_path = format!("{}/askpass-{}.sh", staging.work_dir, tag);
    let run_path = format!("{}/run-{}.sh", staging.work_dir, tag);
    let askpass = format!("#!/bin/sh\nprintf '%s\\n' {}\n", sh_single_quote(password));
    let run_script = jump_intranet_copy_script(
        &staging.payload_path,
        &askpass_path,
        &user_host,
        &dest_abs,
        target.server.port,
    );

    let sftp = open_sftp_handle(jump_handle, OsType::Linux).await?;
    sftp_write_all(&sftp, &askpass_path, askpass.as_bytes()).await?;
    sftp_write_all(&sftp, &run_path, run_script.as_bytes()).await?;
    drop(sftp);

    let copy_cmd = format!(
        "chmod 700 {} {} && sh {}",
        sh_single_quote(&askpass_path),
        sh_single_quote(&run_path),
        sh_single_quote(&run_path)
    );
    let output = exec_on(jump_handle, &copy_cmd, None).await?;
    if !output.success() {
        bail!(
            "跳板机内网拷贝到 {} 失败(退出码 {}): {}",
            target.server.name,
            output.exit_code,
            output.combined().chars().take(1500).collect::<String>()
        );
    }
    Ok(())
}

/// 删除跳板机上的中转临时目录（失败忽略）
pub async fn cleanup_jump_payload(conn: &SshConnection, staging: &JumpStagedPayload) {
    if let Some(jump_handle) = conn.nearest_jump_handle() {
        let _ = exec_on(
            jump_handle,
            &format!("rm -rf {}", sh_single_quote(&staging.work_dir)),
            None,
        )
        .await;
    }
}

/// 先把文件 SFTP 到 Linux 跳板机（公网走 Linux 大包），再由跳板机内网 scp/sftp 到 Windows
pub async fn upload_through_jump(
    conn: &SshConnection,
    local_path: &Path,
    windows_remote_path: &str,
    on_progress: impl FnMut(u64, u64),
) -> Result<()> {
    let staging = stage_on_jump(conn, local_path, on_progress).await?;
    let result = copy_jump_payload_to_windows(conn, &staging, conn, windows_remote_path).await;
    cleanup_jump_payload(conn, &staging).await;
    result
}

#[cfg(test)]
mod tests {
    use super::jump_intranet_copy_script;
    use super::{
        client_config, connect_terminal_for_test, terminal_retry_blocked, verify_host_key,
    };
    use super::{ConnectionPolicy, TCP_KEEPALIVE_IDLE, TERMINAL_HEARTBEAT};
    use crate::config::{AppConfig, AuthConfig, ServerConfig};
    use russh::{keys::key, server};
    use std::sync::{Arc, Barrier};
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::sync::Semaphore;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn terminal_keepalive_switch_enables_the_entire_path_policy() {
        let path = std::path::Path::new("unused-known-hosts.json");
        let off =
            ConnectionPolicy::for_terminal(false, false, path.into(), CancellationToken::new());
        assert_eq!(client_config(off.heartbeat).keepalive_interval, None);
        assert_eq!(off.tcp_keepalive, None);
        assert!(!off.require_known_host);

        let on = ConnectionPolicy::for_terminal(true, true, path.into(), CancellationToken::new());
        let ssh = client_config(on.heartbeat);
        assert_eq!(ssh.keepalive_interval, Some(TERMINAL_HEARTBEAT.0));
        assert_eq!(ssh.keepalive_max, TERMINAL_HEARTBEAT.1);
        assert_eq!(on.tcp_keepalive, Some(TCP_KEEPALIVE_IDLE));
        assert!(on.require_known_host);
    }

    #[test]
    fn concurrent_first_connections_cannot_replace_the_winning_fingerprint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("known_hosts.json");
        let starting = Barrier::new(2);
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                starting.wait();
                verify_host_key(&path, "ssh.example:22", "first", false)
            });
            let second = scope.spawn(|| {
                starting.wait();
                verify_host_key(&path, "ssh.example:22", "second", false)
            });
            (first.join().unwrap(), second.join().unwrap())
        });
        let (trusted, rejected) = if first.is_ok() {
            ("first", second)
        } else {
            ("second", first)
        };
        assert!(terminal_retry_blocked(&rejected.unwrap_err()));
        verify_host_key(&path, "ssh.example:22", trusted, true).unwrap();
    }

    #[test]
    fn unrecoverable_host_store_error_does_not_replace_invalid_contents() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("known_hosts.json");
        std::fs::write(&path, "not json").unwrap();
        let error = verify_host_key(&path, "ssh.example:22", "candidate", false).unwrap_err();
        assert!(terminal_retry_blocked(&error));
        assert_eq!(std::fs::read_to_string(path).unwrap(), "not json");
    }

    /// 回环 SSH 服务使用 russh 默认认证拒绝，避免测试读取任何用户凭据。
    struct RejectPassword;

    #[async_trait::async_trait]
    impl server::Handler for RejectPassword {
        type Error = russh::Error;
    }

    /// 在回环上模拟 SSH 命令的退出状态、拒绝、终止信号和无状态关闭。
    struct ExecStatusServer;

    #[async_trait::async_trait]
    impl server::Handler for ExecStatusServer {
        type Error = russh::Error;

        /// 回环测试不依赖用户的真实凭据。
        async fn auth_none(&mut self, _: &str) -> Result<server::Auth, Self::Error> {
            Ok(server::Auth::Accept)
        }

        /// 接受客户端的命令会话通道。
        async fn channel_open_session(
            &mut self,
            _: russh::Channel<server::Msg>,
            _: &mut server::Session,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }

        /// 按测试命令标记返回对应 SSH 响应，再关闭通道。
        async fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            command: &[u8],
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            if command == b"reject" {
                session.channel_failure(channel);
            } else {
                session.channel_success(channel);
                match command {
                    b"success" => session.exit_status_request(channel, 0),
                    b"exited" => session.exit_status_request(channel, 7),
                    b"signal" => session.exit_signal_request(channel, russh::Sig::TERM, false, "test", ""),
                    _ => {}
                }
            }
            session.close(channel);
            Ok(())
        }
    }

    #[tokio::test]
    async fn exec_distinguishes_command_exit_from_ssh_failures() {
        let directory = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let serving = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let config = Arc::new(server::Config {
                keys: vec![key::KeyPair::generate_ed25519()],
                ..Default::default()
            });
            server::run_stream(config, stream, ExecStatusServer).await.unwrap().await.unwrap();
        });
        let handler = super::SshHandler {
            host_key_id: address.to_string(),
            known_hosts_path: directory.path().join("known_hosts.json").into(),
            require_known_host: false,
            terminal_slots: None,
        };
        let mut handle = russh::client::connect(client_config(None), address, handler).await.unwrap();
        assert!(handle.authenticate_none("test").await.unwrap());
        let handle = &handle;
        let execute = |command: &'static str| async move {
            tokio::time::timeout(Duration::from_secs(3), super::exec_on(handle, command, None)).await.unwrap()
        };
        assert_eq!(execute("success").await.unwrap().exit_code, 0);
        assert_eq!(execute("exited").await.unwrap().exit_code, 7);
        for (command, message) in [("reject", "拒绝"), ("signal", "TERM"), ("close", "未返回退出状态")] {
            let result = execute(command).await;
            assert!(matches!(result, Err(error) if error.to_string().contains(message)));
        }
        serving.abort();
    }

    #[tokio::test]
    async fn terminal_connector_preserves_identity_and_credentials_errors() {
        let host_store = tempfile::tempdir().unwrap();
        let path = host_store.path().join("known_hosts.json");
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server_config = Arc::new(server::Config {
            keys: vec![key::KeyPair::generate_ed25519()],
            auth_rejection_time: Duration::ZERO,
            ..Default::default()
        });
        let serving = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let server_config = server_config.clone();
                tokio::spawn(async move {
                    if let Ok(session) =
                        server::run_stream(server_config, stream, RejectPassword).await
                    {
                        let _ = session.await;
                    }
                });
            }
        });
        let config = AppConfig {
            servers: vec![serde_json::from_value::<ServerConfig>(serde_json::json!({
                "id": "loopback",
                "name": "回环",
                "os": "linux",
                "host": address.ip().to_string(),
                "port": address.port(),
                "username": "test",
                "auth": { "method": "password", "password": "test" },
                "keepalive": { "enabled": true }
            }))
            .unwrap()],
            ..Default::default()
        };
        let store = path.as_path();
        let attempt = |config, reconnect| async move {
            tokio::time::timeout(
                Duration::from_secs(5),
                connect_terminal_for_test(
                    config,
                    "loopback",
                    Arc::new(Semaphore::new(16)),
                    reconnect,
                    store,
                    CancellationToken::new(),
                ),
            )
            .await
            .expect("回环 SSH 超时")
            .err()
            .expect("回环服务不应通过认证")
        };

        let missing = attempt(&config, true).await;
        assert!(terminal_retry_blocked(&missing));
        assert!(missing.to_string().contains("缺少已信任"));
        assert!(!path.exists());

        let credentials = attempt(&config, false).await;
        assert!(terminal_retry_blocked(&credentials));
        assert!(credentials.to_string().contains("认证失败"));
        assert!(path.exists());

        let mut key_config = config.clone();
        key_config.servers[0].auth = AuthConfig::Key {
            key_path: host_store.path().join("missing-key").display().to_string(),
            passphrase: None,
        };
        let private_key = attempt(&key_config, true).await;
        assert!(terminal_retry_blocked(&private_key));
        assert!(private_key.to_string().contains("加载私钥失败"));

        let incorrect = serde_json::json!({ (address.to_string()): "different key" });
        std::fs::write(&path, incorrect.to_string()).unwrap();
        let changed = attempt(&config, true).await;
        assert!(terminal_retry_blocked(&changed));
        assert!(changed.to_string().contains("指纹发生变化"));

        serving.abort();
        assert!(serving.await.unwrap_err().is_cancelled());
        let network = attempt(&config, true).await;
        assert!(!terminal_retry_blocked(&network));
    }

    fn sample_script() -> String {
        jump_intranet_copy_script(
            "/tmp/shhd-deploy-x/payload.bin",
            "/tmp/shhd-deploy-x/askpass.sh",
            "hyin@172.16.48.5",
            "/D:/stage/mch.zip",
            22,
        )
    }

    #[test]
    fn intranet_copy_script_does_not_disable_password() {
        let script = sample_script();
        let lower = script.to_ascii_lowercase();
        assert!(
            !lower.contains("batchmode"),
            "BatchMode 会禁止密码认证，跳板机 scp 会 Permission denied: {script}"
        );
        assert!(
            !script.contains("sftp -b") && !script.contains("-b \"$BATCH\""),
            "sftp -b 会隐含 BatchMode: {script}"
        );
    }

    #[test]
    fn intranet_copy_script_sends_password_and_skips_system_ssh_config() {
        let script = sample_script();
        assert!(
            script.contains("SSH_ASKPASS"),
            "必须用 SSH_ASKPASS 提供密码: {script}"
        );
        assert!(
            script.contains("PreferredAuthentications=password"),
            "必须指定密码认证: {script}"
        );
        assert!(
            script.contains("sshpass"),
            "有 sshpass 时应优先使用: {script}"
        );
        assert!(
            script.contains("-F /dev/null"),
            "应忽略系统 ssh_config，避免 GSSAPI 等未编译选项报错: {script}"
        );
        assert!(script.contains("PORT=22"), "必须带上目标端口: {script}");
        assert!(
            script.contains("-P \"$PORT\""),
            "scp/sftp 必须传 -P: {script}"
        );
        assert!(
            script.contains("hyin@172.16.48.5"),
            "必须包含目标主机: {script}"
        );
    }

    #[test]
    fn intranet_copy_script_keeps_custom_port() {
        let script = jump_intranet_copy_script(
            "/tmp/p.bin",
            "/tmp/askpass.sh",
            "hyin@172.16.48.5",
            "/D:/a.zip",
            2222,
        );
        assert!(script.contains("PORT=2222"));
    }
}
