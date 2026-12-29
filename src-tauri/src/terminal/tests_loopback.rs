//! 通过真实 SSH 协议验证终端重连。每个用例独立分配回环端口、随机主机密钥和指纹文件。

use super::{
    TerminalManager, TerminalPhase, TerminalStatus, TerminalTestEvent, TestTerminalEvents,
};
use crate::config::{AppConfig, AuthConfig, OsType, ServerConfig, ServerKeepalive};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use russh::{keys::key::KeyPair, server, Channel, ChannelId, CryptoVec, Pty};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::{copy_bidirectional, duplex, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch, RwLock},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

const SESSION_ID: &str = "loopback-session";
const SERVER_ID: &str = "target";
const PASSWORD: &str = "loopback-test";
const WAIT: Duration = Duration::from_secs(15);
const QUIET: Duration = Duration::from_millis(1500);

/// 测试服务观测到的 TCP 连接和终端尺寸请求。
#[derive(Debug, PartialEq, Eq)]
enum ServerEvent {
    Accepted,
    Unavailable,
    Pty(u32, u32),
    Resize(u32, u32),
}

/// 仅提供密码认证、终端回显和可选的固定回环跳板目标。
struct EchoHandler {
    events: mpsc::UnboundedSender<ServerEvent>,
    jump_target: Option<SocketAddr>,
}

#[async_trait::async_trait]
impl server::Handler for EchoHandler {
    type Error = russh::Error;

    /// 仅接受测试用账号和密码，错误配置应触发真实认证失败。
    async fn auth_password(
        &mut self,
        user: &str,
        password: &str,
    ) -> Result<server::Auth, Self::Error> {
        if user == "terminal" && password == PASSWORD {
            Ok(server::Auth::Accept)
        } else {
            Ok(server::Auth::Reject {
                proceed_with_methods: None,
            })
        }
    }

    /// 允许客户端打开交互通道。
    async fn channel_open_session(
        &mut self,
        _: Channel<server::Msg>,
        _: &mut server::Session,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }

    /// 记录字符尺寸并发送 PTY 请求的成功响应。
    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _: &str,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &[(Pty, u32)],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let _ = self.events.send(ServerEvent::Pty(cols, rows));
        session.channel_success(channel);
        Ok(())
    }

    /// 单独应答 shell 请求，客户端应等待第二个成功响应。
    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel);
        Ok(())
    }

    /// 模拟只允许普通 shell 的主机。tmux 不存在时先发 EOF，再报告命令不存在。
    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let Some(name) = data.strip_prefix(b"tmux new-session -A -D -s kurumi-") else {
            session.channel_failure(channel);
            return Ok(());
        };
        assert_eq!(name.len(), 32);
        assert!(name.iter().all(u8::is_ascii_hexdigit));
        session.channel_success(channel);
        session.eof(channel);
        session.exit_status_request(channel, 127);
        session.close(channel);
        Ok(())
    }

    /// 记录窗口变更请求中的字符尺寸。
    async fn window_change_request(
        &mut self,
        _: ChannelId,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let _ = self.events.send(ServerEvent::Resize(cols, rows));
        Ok(())
    }

    /// 原样回显客户端字节，或模拟远端 shell 在注销后按顺序发出 EOF 和退出状态。
    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        if data == b"test-shell-logout\r" {
            session.data(
                channel,
                CryptoVec::from_slice("等待输入超时：自动登出\r\n".as_bytes()),
            );
            session.eof(channel);
            session.exit_status_request(channel, 0);
            session.close(channel);
        } else if self.jump_target.is_none() {
            session.data(channel, CryptoVec::from_slice(data));
        }
        Ok(())
    }

    /// 只转发到本用例分配的固定回环端口。
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<server::Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        _: &mut server::Session,
    ) -> Result<bool, Self::Error> {
        let Some(target) = self.jump_target else {
            return Ok(false);
        };
        if host != "127.0.0.1" || port != u32::from(target.port()) {
            return Ok(false);
        }
        let Ok(mut socket) = TcpStream::connect(target).await else {
            return Ok(false);
        };
        tokio::spawn(async move {
            let _ = copy_bidirectional(&mut socket, &mut channel.into_stream()).await;
        });
        Ok(true)
    }
}

/// 回环服务持有保留端口，配置切换可主动切断当前 TCP 并控制后续接受的连接。
struct LoopbackServer {
    addr: SocketAddr,
    config: Arc<server::Config>,
    serving: watch::Sender<Option<Arc<server::Config>>>,
    events: mpsc::UnboundedReceiver<ServerEvent>,
    task: JoinHandle<()>,
}

impl LoopbackServer {
    /// 生成随机主机密钥并禁用无效密码的延迟，便于验证快速失败。
    fn new_config() -> Arc<server::Config> {
        Arc::new(server::Config {
            auth_rejection_time: Duration::ZERO,
            auth_rejection_time_initial: Some(Duration::ZERO),
            inactivity_timeout: Some(Duration::from_secs(120)),
            keys: vec![KeyPair::generate_ed25519()],
            ..Default::default()
        })
    }

    /// 监听随机回环端口，jump_target 指定可选的测试内转发目标。
    async fn start(jump_target: Option<SocketAddr>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = Self::new_config();
        let (serving, mut settings) = watch::channel(Some(config.clone()));
        let (tx, events) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        let (socket, _) = result.expect("accept loopback SSH connection");
                        let config = settings.borrow_and_update().clone();
                        let Some(config) = config else {
                            let _ = tx.send(ServerEvent::Unavailable);
                            continue;
                        };
                        let _ = tx.send(ServerEvent::Accepted);
                        let mut settings = settings.clone();
                        let handler = EchoHandler { events: tx.clone(), jump_target };
                        clients.spawn(async move {
                            Self::serve(socket, config, &mut settings, handler).await;
                        });
                    }
                    Some(result) = clients.join_next(), if !clients.is_empty() => {
                        result.expect("loopback SSH connection task");
                    }
                }
            }
        });
        Self {
            addr,
            config,
            serving,
            events,
            task,
        }
    }

    /// 将 SSH 连接的 TCP 桥与协议处理绑定到同一生命周期，设置变化时直接断开传输。
    async fn serve(
        mut socket: TcpStream,
        config: Arc<server::Config>,
        settings: &mut watch::Receiver<Option<Arc<server::Config>>>,
        handler: EchoHandler,
    ) {
        let (protocol, mut bridge) = duplex(64 * 1024);
        let run = async {
            if let Ok(connection) = server::run_stream(config, protocol, handler).await {
                let _ = connection.await;
            }
        };
        tokio::select! {
            _ = settings.changed() => {}
            _ = copy_bidirectional(&mut socket, &mut bridge) => {}
            _ = run => {}
        }
    }

    /// 暂停所有 SSH 连接，保留端口以免恢复时绑定到其他进程占用的端口。
    fn interrupt(&self) {
        self.serving.send_replace(None);
    }

    /// 使用原密钥恢复服务。
    fn restore(&self) {
        self.serving.send_replace(Some(self.config.clone()));
    }

    /// 切换主机密钥并断开已有连接，用于验证指纹固定。
    fn rotate_key(&self) {
        self.serving.send_replace(Some(Self::new_config()));
    }

    /// 返回与当前监听地址对应的独立应用配置。
    fn target(&self, id: &str, keepalive: bool) -> ServerConfig {
        loopback_target(self.addr, id, keepalive)
    }

    /// 在一次统一的期限内等到指定请求，避免连续非目标事件延长超时。
    async fn expect(&mut self, expected: ServerEvent) {
        timeout(WAIT, async {
            while let Some(event) = self.events.recv().await {
                if event == expected {
                    return;
                }
            }
            panic!("SSH server events closed before {expected:?}");
        })
        .await
        .unwrap_or_else(|_| panic!("SSH server did not observe {expected:?}"));
    }
}

/// 生成仅用于测试回环端口的配置。
fn loopback_target(addr: SocketAddr, id: &str, keepalive: bool) -> ServerConfig {
    ServerConfig {
        id: id.into(),
        name: id.into(),
        os: OsType::Linux,
        host: addr.ip().to_string(),
        port: addr.port(),
        username: "terminal".into(),
        auth: AuthConfig::Password {
            password: PASSWORD.into(),
        },
        jump_server_id: None,
        group: None,
        detected_os: None,
        rdp_preset: None,
        sftp_remote_shortcuts: Vec::new(),
        sftp_local_shortcuts: Vec::new(),
        keepalive: ServerKeepalive { enabled: keepalive },
    }
}

impl Drop for LoopbackServer {
    /// 结束监听及其拥有的连接任务。
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 持有单个测试终端和专用指纹目录。
struct TestTerminal {
    manager: Arc<TerminalManager>,
    config: Arc<RwLock<AppConfig>>,
    events: mpsc::UnboundedReceiver<TerminalTestEvent>,
    known_hosts: PathBuf,
    _directory: tempfile::TempDir,
    _events_guard: mpsc::UnboundedSender<TerminalTestEvent>,
}

impl TestTerminal {
    /// 模拟用户保存服务器保活开关，不关闭或重新打开已有标签。
    async fn set_keepalive(&self, enabled: bool) {
        let mut config = self.config.write().await;
        config.servers[0].keepalive.enabled = enabled;
        self.manager.update_settings(&config);
    }

    /// 使用指定服务器列表启动会话，并将事件发送到测试自身的通道。
    async fn open(servers: Vec<ServerConfig>) -> Self {
        Self::open_mode(servers, false).await
    }

    /// 指定普通或 tmux 会话，所有测试都使用独立的临时主机指纹库。
    async fn open_mode(servers: Vec<ServerConfig>, tmux: bool) -> Self {
        Self::open_with_options(servers, tmux, false).await
    }

    /// 通过应用的真实选项创建测试终端，按需启用 tmux 或自动 sudo。
    async fn open_with_options(servers: Vec<ServerConfig>, tmux: bool, sudo: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let known_hosts = directory.path().join("known_hosts.json");
        let manager = Arc::new(TerminalManager::new(0));
        let config = Arc::new(RwLock::new(AppConfig {
            servers,
            ssh_sudo_enabled: sudo,
            ..Default::default()
        }));
        let (tx, events) = mpsc::unbounded_channel();
        timeout(
            WAIT,
            manager.register(
                Box::new(TestTerminalEvents {
                    known_hosts_path: known_hosts.clone(),
                    events: tx.clone(),
                }),
                config.clone(),
                SERVER_ID,
                SESSION_ID,
                (80, 24),
                tmux,
            ),
        )
        .await
        .expect("terminal open timed out")
        .expect("terminal open rejected");
        Self {
            manager,
            config,
            events,
            known_hosts,
            _directory: directory,
            _events_guard: tx,
        }
    }

    /// 等待指定状态并确认期间到达的输出，避免退出提示阻塞下一条状态。
    async fn phase(&mut self, expected: TerminalPhase) -> TerminalStatus {
        let mut observed = Vec::new();
        timeout(WAIT, async {
            while let Some(event) = self.events.recv().await {
                if let TerminalTestEvent::State(status) = event {
                    assert_eq!(status.session_id, SESSION_ID);
                    if status.phase == expected {
                        return status;
                    }
                    observed.push(format!("{:?}: {:?}", status.phase, status.reason));
                } else if let TerminalTestEvent::Data(output) = event {
                    self.manager
                        .output_consumed(SESSION_ID, output.sequence)
                        .await;
                }
            }
            panic!("terminal events closed while waiting for {expected:?}");
        })
        .await
        .unwrap_or_else(|_| panic!("terminal did not enter {expected:?}, observed {observed:?}"))
    }

    /// 检查回显属于期望的 SSH 连接代次，逐块确认输出防止积压。
    async fn expect_echo(&mut self, generation: u32, expected: &[u8]) {
        timeout(WAIT, async {
            let mut echoed = Vec::new();
            while echoed.len() < expected.len() {
                let event = self
                    .events
                    .recv()
                    .await
                    .expect("terminal echo events closed");
                if let TerminalTestEvent::Data(output) = event {
                    assert_eq!(output.session_id, SESSION_ID);
                    assert_eq!(output.generation, generation);
                    echoed.extend(
                        STANDARD
                            .decode(output.data)
                            .expect("decode terminal output"),
                    );
                    assert!(
                        expected.starts_with(&echoed),
                        "unexpected bytes from SSH: {echoed:?}"
                    );
                    self.manager
                        .output_consumed(SESSION_ID, output.sequence)
                        .await;
                }
            }
            assert_eq!(echoed, expected);
        })
        .await
        .expect("no terminal echo");
    }

    /// 向指定连接代次发送二进制数据，限制等待 SSH 写入确认的时间。
    async fn write_raw(&self, generation: u32, data: &[u8]) -> Result<(), String> {
        timeout(
            WAIT,
            self.manager
                .write_raw(SESSION_ID, generation, data.to_vec()),
        )
        .await
        .expect("terminal raw write did not complete")
    }

    /// 验证关闭后的观察窗口内没有连接尝试或后续状态变化。
    async fn expect_quiet(&mut self, server: &mut LoopbackServer) {
        assert!(timeout(QUIET, async {
            loop {
                tokio::select! {
                    event = self.events.recv() => match event {
                        Some(TerminalTestEvent::State(status)) => panic!("unexpected terminal state: {:?}", status.phase),
                        Some(TerminalTestEvent::Data(_)) => panic!("unexpected terminal data"),
                        None => panic!("terminal event channel closed"),
                    },
                    event = server.events.recv() => {
                        assert_eq!(event, Some(ServerEvent::Unavailable), "unexpected SSH server event");
                    }
                }
            }
        }).await.is_err());
    }
}

/// 服务器只允许普通 shell 时，已要求提权的终端不能静默退回普通用户。
#[tokio::test]
async fn refused_sudo_exec_never_falls_back_to_an_unprivileged_shell() {
    let server = LoopbackServer::start(None).await;
    let mut terminal =
        TestTerminal::open_with_options(vec![server.target(SERVER_ID, true)], false, true).await;
    let status = terminal.phase(TerminalPhase::Closed).await;
    assert!(status.reason.contains("拒绝 shell"));
    terminal.manager.close(SESSION_ID).await;
}

/// 验证真实断线后的自动恢复、稳定会话 ID、输入代次校验及最新终端尺寸。
#[tokio::test]
async fn restores_shell_and_size_after_server_outage() {
    let mut server = LoopbackServer::start(None).await;
    let mut terminal = TestTerminal::open(vec![server.target(SERVER_ID, true)]).await;
    let first = terminal.phase(TerminalPhase::Connected).await;
    assert_eq!(first.generation, 1);
    assert!(first.keepalive);
    server.expect(ServerEvent::Pty(80, 24)).await;
    terminal
        .manager
        .write(SESSION_ID, first.generation, "before outage")
        .await
        .unwrap();
    terminal
        .expect_echo(first.generation, b"before outage")
        .await;

    server.interrupt();
    terminal.phase(TerminalPhase::Recovering).await;
    server.expect(ServerEvent::Unavailable).await;
    assert!(terminal
        .manager
        .write(SESSION_ID, first.generation, "discard me")
        .await
        .is_err());
    terminal.manager.resize(SESSION_ID, 104, 33).await;
    server.restore();

    let second = terminal.phase(TerminalPhase::Connected).await;
    assert!(second.generation > first.generation);
    server.expect(ServerEvent::Pty(104, 33)).await;
    assert!(terminal
        .write_raw(first.generation, b"stale")
        .await
        .is_err());
    terminal.manager.resize(SESSION_ID, 112, 37).await;
    server.expect(ServerEvent::Resize(112, 37)).await;
    let input = b"\x00\xffafter outage\r";
    terminal.write_raw(second.generation, input).await.unwrap();
    terminal.expect_echo(second.generation, input).await;
    terminal.manager.close(SESSION_ID).await;
}

/// 真实 SSH 注销只显示一次原始提示。保活不会重复登录，用户仍可在原标签重开。
#[tokio::test]
async fn shell_logout_stays_quiet_until_user_resumes() {
    let mut server = LoopbackServer::start(None).await;
    let mut terminal = TestTerminal::open(vec![server.target(SERVER_ID, true)]).await;
    let first = terminal.phase(TerminalPhase::Connected).await;
    server.expect(ServerEvent::Pty(80, 24)).await;
    terminal
        .write_raw(first.generation, b"test-shell-logout\r")
        .await
        .unwrap();
    terminal
        .expect_echo(first.generation, "等待输入超时：自动登出\r\n".as_bytes())
        .await;
    let TerminalTestEvent::State(status) = timeout(WAIT, terminal.events.recv())
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("注销后不应继续输出");
    };
    assert_eq!(status.phase, TerminalPhase::Closed);
    terminal.expect_quiet(&mut server).await;
    terminal.manager.retry(SESSION_ID).await.unwrap();
    let next = terminal.phase(TerminalPhase::Connected).await;
    assert_eq!(next.generation, first.generation + 1);
    terminal.manager.close(SESSION_ID).await;
}

/// 验证主动关闭等待恢复的会话后，恢复服务也不会建立新的 SSH 连接。
#[tokio::test]
async fn closing_during_outage_cancels_reconnect() {
    let mut server = LoopbackServer::start(None).await;
    let mut terminal = TestTerminal::open(vec![server.target(SERVER_ID, true)]).await;
    terminal.phase(TerminalPhase::Connected).await;
    server.expect(ServerEvent::Pty(80, 24)).await;

    server.interrupt();
    terminal.phase(TerminalPhase::Recovering).await;
    terminal.manager.close(SESSION_ID).await;
    terminal.phase(TerminalPhase::Closed).await;
    server.restore();
    terminal.expect_quiet(&mut server).await;
}

/// 验证关闭 KeepAlive 时异常断线直接关闭，手动重试仍能恢复同一会话。
#[tokio::test]
async fn disabled_keepalive_waits_for_manual_retry() {
    let mut server = LoopbackServer::start(None).await;
    let mut terminal = TestTerminal::open(vec![server.target(SERVER_ID, false)]).await;
    let first = terminal.phase(TerminalPhase::Connected).await;
    assert!(!first.keepalive);
    server.expect(ServerEvent::Pty(80, 24)).await;

    server.interrupt();
    let next = timeout(WAIT, terminal.events.recv())
        .await
        .expect("disconnect did not emit a state");
    let Some(TerminalTestEvent::State(closed)) = next else {
        panic!("expected Closed immediately after disconnect with KeepAlive disabled");
    };
    assert_eq!(closed.phase, TerminalPhase::Closed);
    assert_eq!(closed.session_id, SESSION_ID);
    server.restore();
    terminal.expect_quiet(&mut server).await;

    terminal.manager.retry(SESSION_ID).await.unwrap();
    let second = terminal.phase(TerminalPhase::Connected).await;
    assert!(second.generation > first.generation);
    terminal
        .manager
        .write(SESSION_ID, second.generation, "manual retry")
        .await
        .unwrap();
    terminal
        .expect_echo(second.generation, b"manual retry")
        .await;
    terminal.manager.close(SESSION_ID).await;
}

/// 验证密码错误使开启 KeepAlive 的终端快速失败，没有自动重试。
#[tokio::test]
async fn rejects_bad_password_without_reconnect() {
    let mut server = LoopbackServer::start(None).await;
    let mut config = server.target(SERVER_ID, true);
    config.auth = AuthConfig::Password {
        password: "incorrect".into(),
    };
    let mut terminal = TestTerminal::open(vec![config]).await;
    let closed = terminal.phase(TerminalPhase::Closed).await;
    let reason = &closed.reason;
    assert!(
        reason.contains("认证") || reason.contains("密码"),
        "{reason:?}"
    );
    server.expect(ServerEvent::Accepted).await;
    terminal.expect_quiet(&mut server).await;
    terminal.manager.close(SESSION_ID).await;
}

/// 验证重连拒绝变化后的主机指纹，且不会覆盖已经保存的信任记录。
#[tokio::test]
async fn blocks_reconnect_when_host_fingerprint_changes() {
    let mut server = LoopbackServer::start(None).await;
    let mut terminal = TestTerminal::open(vec![server.target(SERVER_ID, true)]).await;
    terminal.phase(TerminalPhase::Connected).await;
    server.expect(ServerEvent::Pty(80, 24)).await;
    let pinned = std::fs::read(&terminal.known_hosts).unwrap();

    server.rotate_key();
    terminal.phase(TerminalPhase::Recovering).await;
    let closed = terminal.phase(TerminalPhase::Closed).await;
    let reason = &closed.reason;
    assert!(reason.contains("指纹"), "{reason:?}");
    assert_eq!(std::fs::read(&terminal.known_hosts).unwrap(), pinned);
    server.expect(ServerEvent::Accepted).await;
    terminal.expect_quiet(&mut server).await;
    terminal.manager.close(SESSION_ID).await;
}

/// 验证通过跳板机的连接在跳板故障后重建转发链路，恢复目标终端的输入输出。
#[tokio::test]
async fn reconnects_through_jump_host_after_transport_loss() {
    let mut target = LoopbackServer::start(None).await;
    let mut jump = LoopbackServer::start(Some(target.addr)).await;
    let mut server = target.target(SERVER_ID, true);
    server.jump_server_id = Some("jump".into());
    let mut terminal = TestTerminal::open(vec![server, jump.target("jump", false)]).await;
    let first = terminal.phase(TerminalPhase::Connected).await;
    jump.expect(ServerEvent::Accepted).await;
    target.expect(ServerEvent::Pty(80, 24)).await;

    jump.interrupt();
    terminal.phase(TerminalPhase::Recovering).await;
    jump.restore();
    let second = terminal.phase(TerminalPhase::Connected).await;
    assert!(second.generation > first.generation);
    jump.expect(ServerEvent::Accepted).await;
    target.expect(ServerEvent::Pty(80, 24)).await;
    terminal
        .manager
        .write(SESSION_ID, second.generation, "through jump")
        .await
        .unwrap();
    terminal
        .expect_echo(second.generation, b"through jump")
        .await;
    terminal.manager.close(SESSION_ID).await;
}
/// 关闭标签时必须终止已经启动 SSH 驱动、但远端停止回复的底层 TCP。
#[tokio::test]
async fn closing_during_ssh_handshake_drops_socket_without_a_heartbeat() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let terminal = TestTerminal::open(vec![loopback_target(address, SERVER_ID, false)]).await;
    let (peer, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    let mut peer = BufReader::new(peer);
    timeout(WAIT, async {
        peer.write_all(b"SSH-2.0-loopback_stall\r\n").await.unwrap();
        let mut banner = Vec::new();
        peer.read_until(b'\n', &mut banner).await.unwrap();
        assert!(banner.starts_with(b"SSH-2.0-"));
        // 收到版本行后的字节表示客户端已进入协议驱动；此后服务端故意停止响应。
        peer.read_u8().await.unwrap();
    })
    .await
    .expect("SSH 驱动未进入握手");
    terminal.manager.close(SESSION_ID).await;
    let closed = timeout(Duration::from_secs(3), peer.read_to_end(&mut Vec::new()))
        .await
        .expect("关闭标签后 TCP 仍未关闭");
    if let Err(error) = closed {
        assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ),
            "等待 TCP 关闭失败：{error}"
        );
    }
    assert!(terminal.manager.status(SESSION_ID).await.is_none());
}

/// 已连接后开启保活不会替换 PTY；网络无响应时仍能接管并恢复。
#[tokio::test]
#[ignore = "使用真实心跳超时验证运行中开启保活"]
async fn recovers_from_a_silent_tcp_blackhole_after_live_enable() {
    check_silent_tcp_blackhole(false).await;
}

/// 保持 TCP 套接字打开但停止双向转发，验证协议心跳能识别黑洞并在原标签恢复。
#[tokio::test]
#[ignore = "按生产心跳周期观察真实静默断线"]
async fn recovers_from_a_silent_tcp_blackhole() {
    check_silent_tcp_blackhole(true).await;
}

/// 初始保活与运行中开启保活必须都能发现没有 TCP 关闭事件的故障。
async fn check_silent_tcp_blackhole(initially_enabled: bool) {
    let server = LoopbackServer::start(None).await;
    let upstream = server.addr;
    let proxy = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let target = loopback_target(proxy.local_addr().unwrap(), SERVER_ID, initially_enabled);
    let (freeze, frozen) = tokio::sync::oneshot::channel();
    let bridge = tokio::spawn(async move {
        let (mut stalled, _) = proxy.accept().await.unwrap();
        let mut original = TcpStream::connect(upstream).await.unwrap();
        tokio::select! {
            _ = frozen => {}
            _ = copy_bidirectional(&mut stalled, &mut original) => panic!("故障模拟前连接已关闭"),
        }
        // 保持原来的两端均存活，客户端必须自行检测。第二次连接正常转发。
        let (mut restored, _) = proxy.accept().await.unwrap();
        let mut next = TcpStream::connect(upstream).await.unwrap();
        let _ = copy_bidirectional(&mut restored, &mut next).await;
        drop((stalled, original));
    });
    let mut terminal = TestTerminal::open(vec![target]).await;
    let first = terminal.phase(TerminalPhase::Connected).await;
    if !initially_enabled {
        terminal.set_keepalive(true).await;
        let updated = terminal.phase(TerminalPhase::Connected).await;
        assert!(updated.keepalive);
        assert_eq!(updated.generation, first.generation);
    }
    terminal
        .write_raw(first.generation, b"before")
        .await
        .unwrap();
    terminal.expect_echo(first.generation, b"before").await;
    freeze.send(()).unwrap();
    let event = timeout(Duration::from_secs(40), terminal.events.recv())
        .await
        .expect("静默连接没有触发 SSH 心跳超时");
    assert!(
        matches!(event, Some(TerminalTestEvent::State(s)) if s.phase == TerminalPhase::Recovering)
    );
    let recovered = terminal.phase(TerminalPhase::Connected).await;
    assert_eq!(recovered.generation, first.generation + 1);
    terminal
        .write_raw(recovered.generation, b"after")
        .await
        .unwrap();
    terminal.expect_echo(recovered.generation, b"after").await;
    terminal.manager.close(SESSION_ID).await;
    bridge.abort();
}

/// 关闭保活时断线的原标签，重新打开开关后也应在原位恢复。
#[tokio::test]
async fn enabling_keepalive_resumes_a_disconnected_tab() {
    let server = LoopbackServer::start(None).await;
    let mut terminal = TestTerminal::open(vec![server.target(SERVER_ID, false)]).await;
    let first = terminal.phase(TerminalPhase::Connected).await;
    server.interrupt();
    terminal.phase(TerminalPhase::Closed).await;
    server.restore();
    terminal.set_keepalive(true).await;
    let second = terminal.phase(TerminalPhase::Connected).await;
    assert_eq!(second.generation, first.generation + 1);
    assert!(second.keepalive);
    terminal.manager.close(SESSION_ID).await;
}

/// 测试凭据只发给显式指定的本机回环端口，不读应用配置。
fn openssh_target() -> ServerConfig {
    let port = std::env::var("KURUMI_TEST_SSH_PORT")
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let mut target = loopback_target(([127, 0, 0, 1], port).into(), SERVER_ID, true);
    target.auth = AuthConfig::Password {
        password: std::env::var("KURUMI_TEST_SSH_PASSWORD").unwrap(),
    };
    target
}

/// 真实 Bash 使用不显示路径的提示符，验证重新登录后目录来自 shell、命令未重放。
#[tokio::test]
#[ignore = "需要本机临时 OpenSSH 和普通用户 terminal，登录 shell 为 Bash"]
async fn openssh_bash_restores_directory_after_outage_and_timeout() {
    let mut terminal = TestTerminal::open(vec![openssh_target()]).await;
    let first = terminal.phase(TerminalPhase::Connected).await;
    terminal.wait_for_screen("$ ").await;
    terminal
        .write_raw(
            first.generation,
            b"PS1='[\\u] \\$ '; cd /tmp; export SESSION_TEST=first\r",
        )
        .await
        .unwrap();
    terminal.wait_for_screen("[terminal] $ ").await;
    terminal
        .manager
        .close_generation(SESSION_ID, first.generation)
        .await;
    terminal.phase(TerminalPhase::Recovering).await;
    let second = terminal.phase(TerminalPhase::Connected).await;
    terminal.wait_for_screen("$ ").await;
    terminal
        .write_raw(
            second.generation,
            b"printf 'PWD=%s,old=%s!\\n' \"$PWD\" \"$SESSION_TEST\"\r",
        )
        .await
        .unwrap();
    terminal.wait_for_screen("PWD=/tmp,old=!").await;
    terminal
        .write_raw(second.generation, b"cd /var; TMOUT=2\r")
        .await
        .unwrap();
    let idle = terminal.phase(TerminalPhase::Idle).await;
    assert_eq!(idle.generation, second.generation);
    assert!(
        timeout(QUIET, terminal.events.recv()).await.is_err(),
        "空闲注销后不应重新登录"
    );
    terminal.manager.retry(SESSION_ID).await.unwrap();
    let third = terminal.phase(TerminalPhase::Connected).await;
    terminal.wait_for_screen("$ ").await;
    terminal
        .write_raw(third.generation, b"printf 'RESUME:%s!\\n' \"$PWD\"\r")
        .await
        .unwrap();
    terminal.wait_for_screen("RESUME:/var!").await;
    // 启用 errexit 后，提示符回调不能把上一条命令的失败状态变成额外一次退出。
    terminal
        .write_raw(third.generation, b"TMOUT=5; set -e; false && :\r")
        .await
        .unwrap();
    terminal.wait_for_screen("$ ").await;
    terminal
        .write_raw(third.generation, b"printf 'STATUS:%d!\\n' \"$?\"; set +e\r")
        .await
        .unwrap();
    terminal.wait_for_screen("STATUS:1!").await;
    terminal
        .write_raw(third.generation, b"exit\r")
        .await
        .unwrap();
    terminal.phase(TerminalPhase::Closed).await;
    terminal.manager.close(SESSION_ID).await;
}

/// 使用仅 root 可进入的目录验证自动 sudo。只判断命令返回的身份与路径，避免提示符误报。
#[tokio::test]
#[ignore = "需要临时 OpenSSH 的 terminal 账号可免密 sudo，root 可进入 /opt/cgy2.0/service"]
async fn openssh_sudo_restores_root_directory_after_timeout_and_outage() {
    let mut terminal = TestTerminal::open_with_options(vec![openssh_target()], false, true).await;
    let first = terminal.phase(TerminalPhase::Connected).await;
    terminal.wait_for_screen("# ").await;
    terminal
        .write_raw(
            first.generation,
            b"cd /opt/cgy2.0/service && TMOUT=2 && printf 'START:%s:%s!\\n' \"$EUID\" \"$PWD\"\r",
        )
        .await
        .unwrap();
    terminal
        .wait_for_screen("START:0:/opt/cgy2.0/service!")
        .await;
    let idle = terminal.phase(TerminalPhase::Idle).await;
    assert_eq!(idle.generation, first.generation);
    assert!(timeout(QUIET, terminal.events.recv()).await.is_err());
    terminal.manager.retry(SESSION_ID).await.unwrap();
    for generation in 2..=3 {
        let connected = terminal.phase(TerminalPhase::Connected).await;
        assert_eq!(connected.generation, generation);
        let login = terminal.wait_for_screen("# ").await;
        assert!(!login.contains("builtin cd") && !login.contains("PROMPT_COMMAND"));
        terminal
            .write_raw(
                generation,
                b"printf 'RESTORED:%s:%s!\\n' \"$EUID\" \"$PWD\"\r",
            )
            .await
            .unwrap();
        terminal
            .wait_for_screen("RESTORED:0:/opt/cgy2.0/service!")
            .await;
        if generation == 2 {
            terminal
                .manager
                .close_generation(SESSION_ID, generation)
                .await;
            terminal.phase(TerminalPhase::Recovering).await;
        }
    }
    terminal.manager.close(SESSION_ID).await;
}

/// 本机隔离的 OpenSSH 环境需包含普通用户 terminal、bash 和 tmux，且允许密码登录。
#[tokio::test]
#[ignore = "需要 KURUMI_TEST_SSH_PORT 和 KURUMI_TEST_SSH_PASSWORD 指定临时本机 OpenSSH"]
async fn openssh_tmux_recovers_the_same_remote_process_and_directory() {
    let mut terminal = TestTerminal::open_mode(vec![openssh_target()], true).await;
    let before = terminal.phase(TerminalPhase::Connected).await;
    terminal.wait_for_screen("$ ").await;
    terminal
        .write_raw(
            before.generation,
            b"cd /tmp && printf 'BEFORE:%s:%s!\\n' $$ \"$PWD\"\r",
        )
        .await
        .unwrap();
    let output = terminal.wait_for_screen(":/tmp!").await;
    let (_, pid) = output.rsplit_once("BEFORE:").unwrap();
    let (pid, _) = pid.split_once(":/tmp!").unwrap();
    assert!(pid.parse::<u32>().is_ok());
    // 中断现有传输而不退出 Linux shell。后续标记只能由恢复后的同一个进程打印。
    terminal
        .manager
        .close_generation(SESSION_ID, before.generation)
        .await;
    terminal.phase(TerminalPhase::Recovering).await;
    let after = terminal.phase(TerminalPhase::Connected).await;
    assert_eq!(after.generation, before.generation + 1);
    assert!(before.tmux_name.is_some());
    assert_eq!(before.tmux_name, after.tmux_name);
    terminal.wait_for_screen("$ ").await;
    terminal
        .write_raw(after.generation, b"printf 'AFTER:%s:%s!\\n' $$ \"$PWD\"\r")
        .await
        .unwrap();
    terminal
        .wait_for_screen(&format!("AFTER:{pid}:/tmp!"))
        .await;
    terminal
        .write_raw(after.generation, b"exit\r")
        .await
        .unwrap();
    terminal.phase(TerminalPhase::Closed).await;
    terminal.manager.close(SESSION_ID).await;
}

impl TestTerminal {
    /// 消费带 ANSI 控制序列的真实终端输出，直到看到命令结果或提示符。
    async fn wait_for_screen(&mut self, marker: &str) -> String {
        let mut bytes = Vec::new();
        timeout(WAIT, async {
            while let Some(event) = self.events.recv().await {
                match event {
                    TerminalTestEvent::Data(output) => {
                        bytes.extend(STANDARD.decode(output.data).unwrap());
                        self.manager
                            .output_consumed(SESSION_ID, output.sequence)
                            .await;
                        let text = String::from_utf8_lossy(&bytes);
                        if text.contains(marker) {
                            return text.into_owned();
                        }
                    }
                    TerminalTestEvent::State(status) => {
                        panic!(
                            "等待 {marker:?} 时状态变为 {:?}，{}",
                            status.phase, status.reason
                        )
                    }
                }
            }
            panic!("终端事件通道已关闭")
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "等待 {marker:?} 超时，已收到 {:?}",
                String::from_utf8_lossy(&bytes)
            )
        })
    }
}

/// 真实等待一分钟，确认开关优先于全局空闲时限，心跳不会向终端注入任何输入。
#[tokio::test]
#[ignore = "按一分钟的实际空闲时限验证"]
async fn keepalive_overrides_idle_without_typing_into_the_shell() {
    let server = LoopbackServer::start(None).await;
    let mut on = TestTerminal::open(vec![server.target(SERVER_ID, true)]).await;
    let mut off = TestTerminal::open(vec![server.target(SERVER_ID, false)]).await;
    let initial = on.phase(TerminalPhase::Connected).await;
    off.phase(TerminalPhase::Connected).await;
    on.manager.set_idle_timeout(1);
    off.manager.set_idle_timeout(1);
    let closed = timeout(Duration::from_secs(70), off.events.recv())
        .await
        .unwrap();
    assert!(
        matches!(closed, Some(TerminalTestEvent::State(s)) if s.phase == TerminalPhase::Closed && s.reason.contains("空闲"))
    );
    assert!(
        on.events.try_recv().is_err(),
        "保活时不应出现远端回显或重连"
    );
    on.write_raw(initial.generation, b"idle").await.unwrap();
    on.expect_echo(initial.generation, b"idle").await;
    on.manager.close(SESSION_ID).await;
    off.manager.close(SESSION_ID).await;
}

/// 保存配置后立即停止退避，不把逻辑标签自动重定向到改过的主机或账号。
#[tokio::test]
async fn configuration_change_stops_recovery_and_rejects_retargeting() {
    let mut server = LoopbackServer::start(None).await;
    let mut terminal = TestTerminal::open(vec![server.target(SERVER_ID, true)]).await;
    terminal.phase(TerminalPhase::Connected).await;
    server.expect(ServerEvent::Pty(80, 24)).await;
    server.interrupt();
    terminal.phase(TerminalPhase::Recovering).await;
    {
        let mut config = terminal.config.write().await;
        config.servers[0].keepalive.enabled = false;
        terminal.manager.update_settings(&config);
    }
    let closed = terminal.phase(TerminalPhase::Closed).await;
    assert!(!closed.keepalive);
    server.restore();
    terminal.config.write().await.servers[0].username = "other".to_owned();
    terminal.manager.retry(SESSION_ID).await.unwrap();
    let blocked = terminal.phase(TerminalPhase::Closed).await;
    assert!(blocked.reason.contains("重新打开终端"));
    terminal.expect_quiet(&mut server).await;
    terminal.manager.close(SESSION_ID).await;
}

/// 恢复联网或手动重试时，取消卡在握手阶段的旧连接，不再等满连接超时。
#[tokio::test]
async fn retry_interrupts_a_stale_automatic_handshake() {
    let mut server = LoopbackServer::start(None).await;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut terminal = TestTerminal::open(vec![loopback_target(
        listener.local_addr().unwrap(),
        SERVER_ID,
        true,
    )])
    .await;
    // 首次连接主动断开，第二次停在服务端版本行，第三次才正常提供 SSH。
    drop(timeout(WAIT, listener.accept()).await.unwrap().unwrap());
    terminal.phase(TerminalPhase::Recovering).await;
    let (mut stale, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    terminal.manager.retry(SESSION_ID).await.unwrap();
    let (mut fresh, _) = timeout(Duration::from_secs(3), listener.accept())
        .await
        .expect("收到重试信号后仍在等待旧连接超时")
        .unwrap();
    let mut upstream = TcpStream::connect(server.addr).await.unwrap();
    let bridge = tokio::spawn(async move { copy_bidirectional(&mut fresh, &mut upstream).await });
    let ready = terminal.phase(TerminalPhase::Connected).await;
    assert_eq!(ready.generation, 1);
    server.expect(ServerEvent::Pty(80, 24)).await;
    let closed = timeout(Duration::from_secs(3), stale.read_to_end(&mut Vec::new()))
        .await
        .expect("重试时没有取消上一轮握手");
    if let Err(error) = closed {
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
        ));
    }
    terminal.write_raw(1, b"live").await.unwrap();
    terminal.expect_echo(1, b"live").await;
    assert!(timeout(QUIET, listener.accept()).await.is_err());
    terminal.manager.close(SESSION_ID).await;
    bridge.abort();
}

/// 重试已开始握手时关掉保活，也应取消在途 TCP，无需等满超时。
#[tokio::test]
async fn disabling_keepalive_interrupts_an_inflight_automatic_handshake() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut terminal = TestTerminal::open(vec![loopback_target(
        listener.local_addr().unwrap(),
        SERVER_ID,
        true,
    )])
    .await;
    drop(timeout(WAIT, listener.accept()).await.unwrap().unwrap());
    terminal.phase(TerminalPhase::Recovering).await;
    let (mut socket, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    terminal.set_keepalive(false).await;
    let closed = timeout(
        Duration::from_secs(3),
        terminal.phase(TerminalPhase::Closed),
    )
    .await
    .unwrap();
    assert!(!closed.keepalive && closed.reason.contains("自动恢复已停止"));
    let mut buf = Vec::new();
    let result = timeout(Duration::from_secs(3), socket.read_to_end(&mut buf))
        .await
        .unwrap();
    if let Err(error) = result {
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
        ));
    }
    assert!(timeout(QUIET, listener.accept()).await.is_err());
    terminal.manager.close(SESSION_ID).await;
}

/// 握手时修改账号，旧连接认证完毕后不得继续申请终端或向前端公布可输入状态。
#[tokio::test]
async fn changing_target_during_handshake_blocks_the_old_shell() {
    let mut server = LoopbackServer::start(None).await;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let mut terminal = TestTerminal::open(vec![loopback_target(
        listener.local_addr().unwrap(),
        SERVER_ID,
        true,
    )])
    .await;
    let (mut socket, _) = timeout(WAIT, listener.accept()).await.unwrap().unwrap();
    terminal.config.write().await.servers[0].username = "changed".into();
    let mut upstream = TcpStream::connect(server.addr).await.unwrap();
    let bridge = tokio::spawn(async move { copy_bidirectional(&mut socket, &mut upstream).await });
    let closed = terminal.phase(TerminalPhase::Closed).await;
    assert_eq!(closed.generation, 0);
    assert!(closed.reason.contains("重新打开终端"));
    server.expect(ServerEvent::Accepted).await;
    terminal.expect_quiet(&mut server).await;
    terminal.manager.close(SESSION_ID).await;
    bridge.abort();
}

/// 缺少 tmux 时向用户提供可操作的原因，不重复登录刷屏。
#[tokio::test]
async fn missing_tmux_does_not_start_a_reconnect_loop() {
    let mut server = LoopbackServer::start(None).await;
    let mut terminal = TestTerminal::open_mode(vec![server.target(SERVER_ID, true)], true).await;
    let closed = terminal.phase(TerminalPhase::Closed).await;
    assert!(closed.reason.contains("tmux") && closed.reason.contains("127"));
    server.expect(ServerEvent::Pty(80, 24)).await;
    terminal.expect_quiet(&mut server).await;
    terminal.manager.close(SESSION_ID).await;
}
