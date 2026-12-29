//! 交互式 SSH 终端（PTY）。Windows 登录壳是 cmd 时会切到 PowerShell 并关掉 PSReadLine。

mod directory;

use crate::config::{AppConfig, OsType};
use crate::ssh;
use anyhow::Result;
use base64::Engine;
use directory::ShellDirectory;
use russh::{ChannelMsg, Pty};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot, watch, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;

/// 交互式 PTY 终端模式。OCRNL 必须为 0，否则 PowerShell 用 CR 重绘提示符时会变成换行。
/// Windows ConPTY 本身已输出 CRLF，ONLCR 再开会空一行。
fn interactive_pty_modes(windows: bool) -> Vec<(Pty, u32)> {
    let onlcr = if windows { 0 } else { 1 };
    vec![
        (Pty::VINTR, 3),
        (Pty::VQUIT, 28),
        (Pty::VERASE, 127),
        (Pty::VKILL, 21),
        (Pty::VEOF, 4),
        (Pty::ICRNL, 1),
        (Pty::IGNCR, 0),
        (Pty::INLCR, 0),
        (Pty::ISIG, 1),
        (Pty::ICANON, 1),
        (Pty::ECHO, 1),
        (Pty::ECHOE, 1),
        (Pty::ECHOK, 1),
        (Pty::ECHONL, 0),
        (Pty::OPOST, 1),
        (Pty::ONLCR, onlcr),
        (Pty::OCRNL, 0),
        (Pty::ONOCR, 0),
        (Pty::ONLRET, 0),
        (Pty::CS8, 1),
        (Pty::IUTF8, 1),
        (Pty::TTY_OP_ISPEED, 38400),
        (Pty::TTY_OP_OSPEED, 38400),
    ]
}

/// 启动 PowerShell：无引号、无 -Command，避免旧版 OpenSSH 截断后卡在 stdin。
const START_POWERSHELL: &[u8] = b"powershell -NoLogo -NoProfile -NoExit\r";
/// 关掉 PSReadLine（跳板机下会闪烁/逐字换行），再 cls 清掉 ConPTY 顶部空行。
const PREPARE_POWERSHELL: &[u8] = b"Remove-Module PSReadLine -ErrorAction SilentlyContinue; cls\r";
const CLEAR_SCREEN: &[u8] = b"cls\r";

/// 输入发往当前代 SSH 通道。协议写入可附带回执。
enum TermCommand {
    Write(Vec<u8>, Option<oneshot::Sender<Result<(), String>>>),
}

/// 终端输出事件，data 保存 Base64 编码的原始字节。
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TermDataPayload {
    session_id: String,
    generation: u32,
    sequence: u32,
    data: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WinPrompt {
    Cmd,
    PowerShell,
}

enum WinBootPhase {
    WaitPrompt,
    WaitPowerShell,
    Done,
}

/// Windows login shell 仍是 cmd：等提示符再切 PowerShell，避免命令灌进未就绪的控制台。
struct WinBoot {
    phase: WinBootPhase,
    buf: Vec<u8>,
    deadline: Instant,
}

impl WinBoot {
    fn new() -> Self {
        Self {
            phase: WinBootPhase::WaitPrompt,
            buf: Vec::new(),
            deadline: Instant::now() + Duration::from_secs(5),
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match self.phase {
            WinBootPhase::Done => None,
            _ => Some(self.deadline),
        }
    }

    fn on_output(&mut self, data: &[u8]) -> Option<&'static [u8]> {
        if matches!(self.phase, WinBootPhase::Done) {
            return None;
        }
        self.buf.extend_from_slice(data);
        if self.buf.len() > 4096 {
            let drain_to = self.buf.len() - 2048;
            self.buf.drain(..drain_to);
        }
        match self.phase {
            WinBootPhase::WaitPrompt => match detect_windows_prompt(&self.buf) {
                Some(WinPrompt::PowerShell) => self.enter_powershell_ready(),
                Some(WinPrompt::Cmd) => self.launch_powershell(),
                None => None,
            },
            WinBootPhase::WaitPowerShell => {
                if detect_windows_prompt(&self.buf) == Some(WinPrompt::PowerShell) {
                    self.enter_powershell_ready()
                } else {
                    None
                }
            }
            WinBootPhase::Done => None,
        }
    }

    fn on_timeout(&mut self) -> Option<&'static [u8]> {
        match self.phase {
            WinBootPhase::WaitPrompt => self.launch_powershell(),
            WinBootPhase::WaitPowerShell => {
                self.phase = WinBootPhase::Done;
                self.buf.clear();
                Some(CLEAR_SCREEN)
            }
            WinBootPhase::Done => None,
        }
    }

    fn launch_powershell(&mut self) -> Option<&'static [u8]> {
        self.phase = WinBootPhase::WaitPowerShell;
        self.deadline = Instant::now() + Duration::from_secs(12);
        self.buf.clear();
        crate::logger::append_log("terminal Windows 等待 PowerShell 启动");
        Some(START_POWERSHELL)
    }

    fn enter_powershell_ready(&mut self) -> Option<&'static [u8]> {
        self.phase = WinBootPhase::Done;
        self.buf.clear();
        crate::logger::append_log("terminal Windows 已进入 PowerShell");
        Some(PREPARE_POWERSHELL)
    }
}

fn last_nonempty_line(buf: &[u8]) -> &[u8] {
    let mut end = buf.len();
    while end > 0 {
        let byte = buf[end - 1];
        if byte == b'\n' || byte == b'\r' || byte == b' ' || byte == 0 {
            end -= 1;
            continue;
        }
        break;
    }
    let start = buf[..end]
        .iter()
        .rposition(|&byte| byte == b'\n' || byte == b'\r')
        .map(|index| index + 1)
        .unwrap_or(0);
    &buf[start..end]
}

fn line_has_ascii(line: &[u8], needle: &[u8]) -> bool {
    line.windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn is_powershell_prompt(line: &[u8]) -> bool {
    if !line.ends_with(b">") {
        return false;
    }
    line.starts_with(b"PS>")
        || line.starts_with(b"PS ")
        || line.windows(4).any(|window| window == b" PS ")
}

fn detect_windows_prompt(buf: &[u8]) -> Option<WinPrompt> {
    let line = last_nonempty_line(buf);
    if line.is_empty() || !line.ends_with(b">") {
        return None;
    }
    // 正在回显我们注入的命令时不要当成提示符
    if line_has_ascii(line, b"powershell")
        || line_has_ascii(line, b"remove-module")
        || line_has_ascii(line, b"cls")
    {
        return None;
    }
    if is_powershell_prompt(line) {
        return Some(WinPrompt::PowerShell);
    }
    Some(WinPrompt::Cmd)
}

/// 终端当前所处的连接阶段，序列化为前端使用的字符串。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TerminalPhase {
    Connecting,
    Connected,
    Recovering,
    /// Bash 的空闲时限已到，等用户回到终端再恢复，避免后台反复登录。
    Idle,
    Closed,
}

/// 逻辑会话的可观察状态。generation 仅在新 SSH shell 就绪后递增。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalStatus {
    pub session_id: String,
    pub generation: u32,
    pub phase: TerminalPhase,
    pub keepalive: bool,
    /// 仅显式打开的 tmux 终端有名称，每个标签独立，重连时保持不变。
    pub tmux_name: Option<String>,
    pub attempt: u32,
    pub reason: String,
}

/// 将终端状态、输出和连接策略交给运行环境，回环测试不需要加载 Tauri 窗口。
#[async_trait::async_trait]
trait TerminalEvents: Send + Sync {
    /// 发布最新会话状态。
    fn state(&self, status: TerminalStatus);

    /// 发布原始终端输出，返回事件系统是否收到该帧。
    fn data(&self, payload: TermDataPayload) -> bool;

    /// 以验证过的配置启动首次成功连接的系统探测。
    fn probe_os(&self, server_id: &str, config: AppConfig);

    /// 按运行环境的指纹库连接已选定的主机，取消信号覆盖整条 SSH 路径。
    async fn connect(
        &self,
        config: &AppConfig,
        server_id: &str,
        slots: Arc<Semaphore>,
        reconnect: bool,
        cancel: CancellationToken,
    ) -> Result<ssh::SshConnection>;
}

/// 通过 Tauri 广播终端事件并使用应用的主机指纹文件。
struct AppTerminalEvents(AppHandle);

#[async_trait::async_trait]
impl TerminalEvents for AppTerminalEvents {
    fn state(&self, status: TerminalStatus) {
        let _ = self.0.emit("term-state", status);
    }

    fn data(&self, payload: TermDataPayload) -> bool {
        self.0.emit("term-data", payload).is_ok()
    }

    fn probe_os(&self, server_id: &str, config: AppConfig) {
        crate::probe_terminal_os(self.0.clone(), server_id.to_owned(), config);
    }

    async fn connect(
        &self,
        config: &AppConfig,
        server_id: &str,
        slots: Arc<Semaphore>,
        reconnect: bool,
        cancel: CancellationToken,
    ) -> Result<ssh::SshConnection> {
        ssh::connect_terminal(config, server_id, slots, reconnect, cancel).await
    }
}

#[cfg(test)]
/// 回环 SSH 测试捕获的事件，字段与实际 Tauri 事件一致。
enum TerminalTestEvent {
    State(TerminalStatus),
    Data(TermDataPayload),
}

#[cfg(test)]
/// 回环 SSH 测试使用进程内事件通道和专用指纹目录。
struct TestTerminalEvents {
    known_hosts_path: std::path::PathBuf,
    events: mpsc::UnboundedSender<TerminalTestEvent>,
}

#[cfg(test)]
#[async_trait::async_trait]
impl TerminalEvents for TestTerminalEvents {
    fn state(&self, status: TerminalStatus) {
        let _ = self.events.send(TerminalTestEvent::State(status));
    }

    fn data(&self, payload: TermDataPayload) -> bool {
        self.events.send(TerminalTestEvent::Data(payload)).is_ok()
    }

    fn probe_os(&self, _: &str, _: AppConfig) {}

    async fn connect(
        &self,
        config: &AppConfig,
        server_id: &str,
        slots: Arc<Semaphore>,
        reconnect: bool,
        cancel: CancellationToken,
    ) -> Result<ssh::SshConnection> {
        ssh::connect_terminal_for_test(
            config,
            server_id,
            slots,
            reconnect,
            &self.known_hosts_path,
            cancel,
        )
        .await
    }
}

/// 一个逻辑标签可重建的 SSH 目标。地址、账号、跳板及权限必须与打开时一致。
#[derive(PartialEq, Eq)]
struct TerminalTarget {
    route: Vec<TerminalHop>,
    sudo: bool,
}

/// 跳板链中的一跳。认证材料从当前配置取用，允许修正密码或私钥。
#[derive(PartialEq, Eq)]
struct TerminalHop {
    id: String,
    host: String,
    port: u16,
    username: String,
    os: OsType,
}

impl TerminalTarget {
    /// 从配置提取完整跳板链，拒绝无效 ID 和环路。
    fn from_config(config: &AppConfig, server_id: &str) -> Result<(Self, bool)> {
        let target = config.find_server(server_id)?;
        let sudo = config.ssh_sudo_enabled && target.os == OsType::Linux;
        let keepalive = target.keepalive.enabled;
        let mut route: Vec<TerminalHop> = Vec::new();
        let mut next = Some(server_id);
        while let Some(id) = next {
            anyhow::ensure!(
                !route.iter().any(|hop| hop.id == id),
                "SSH 跳板配置存在环路"
            );
            let server = config.find_server(id)?;
            route.push(TerminalHop {
                id: server.id.clone(),
                host: server.host.clone(),
                port: server.port,
                username: server.username.clone(),
                os: server.os,
            });
            next = server.jump_server_id.as_deref();
        }
        Ok((Self { route, sudo }, keepalive))
    }
}

/// 当前真实 SSH 传输的控制句柄。所有写入队列都只属于该代。
struct ActiveTerminal {
    writes: mpsc::Sender<TermCommand>,
    cancel: CancellationToken,
}

/// 需要在事件发布、输出确认和断开时一起更新的状态。
struct SessionState {
    status: TerminalStatus,
    transport: Option<ActiveTerminal>,
    pending_sequence: Option<u32>,
}

/// 一个标签的工作状态和跨传输保留的配置、窗口大小及重试信号。
struct TerminalSession {
    server_id: String,
    target: TerminalTarget,
    config: Arc<RwLock<AppConfig>>,
    events: Box<dyn TerminalEvents>,
    state: Mutex<SessionState>,
    cancel: CancellationToken,
    keepalive: watch::Sender<bool>,
    size: watch::Sender<(u32, u32)>,
    retry: watch::Sender<()>,
    ack: watch::Sender<u32>,
}

impl TerminalSession {
    /// 核对当前主机、账号、提权方式和完整跳板路径。握手期间编辑配置也不能改变标签的身份。
    fn check_target(&self, current: &AppConfig) -> Result<(), TerminalFailure> {
        match TerminalTarget::from_config(current, &self.server_id) {
            Ok((target, enabled)) if target == self.target => {
                self.set_keepalive(enabled);
                Ok(())
            }
            Ok(_) => Err(TerminalFailure::new(
                "SSH 目标、账号、跳板或提权设置已更改，请重新打开终端",
                false,
            )),
            Err(error) => Err(TerminalFailure::new(error.to_string(), false)),
        }
    }

    /// 发布连接阶段，并用新传输替换旧队列；已关闭的标签无法再次发布状态。
    fn set_phase(
        &self,
        phase: TerminalPhase,
        attempt: u32,
        reason: String,
        transport: Option<ActiveTerminal>,
    ) -> bool {
        let mut state = self.state.lock().unwrap();
        if self.cancel.is_cancelled() {
            return false;
        }
        if phase == TerminalPhase::Connected {
            state.status.generation += 1;
        }
        state.status.phase = phase;
        state.status.attempt = attempt;
        state.status.reason = reason;
        state.transport = transport;
        state.pending_sequence = None;
        self.events.state(state.status.clone());
        true
    }

    /// 更新保活设置，立即通知空闲计时及退避任务。
    fn set_keepalive(&self, enabled: bool) {
        let mut state = self.state.lock().unwrap();
        if self.cancel.is_cancelled() || state.status.keepalive == enabled {
            return;
        }
        self.keepalive.send_replace(enabled);
        state.status.keepalive = enabled;
        self.events.state(state.status.clone());
    }

    /// 验证当前代后取得该代专有的输入队列。
    fn writer(&self, generation: u32) -> Result<mpsc::Sender<TermCommand>, String> {
        let state = self.state.lock().unwrap();
        state
            .transport
            .as_ref()
            .filter(|active| state.status.generation == generation && !active.cancel.is_cancelled())
            .map(|active| active.writes.clone())
            .ok_or_else(|| "终端连接已断开或已更换".to_owned())
    }

    /// 主动关闭标签，所有正在进行的连接和传输操作均同时取消。
    fn close(&self) {
        let mut state = self.state.lock().unwrap();
        self.cancel.cancel();
        state.transport = None;
        state.pending_sequence = None;
        state.status.phase = TerminalPhase::Closed;
        state.status.reason = "终端已关闭".into();
        self.events.state(state.status.clone());
    }
}

/// SSH 终端管理器，逻辑会话独立于每一代 SSH 传输。
pub struct TerminalManager {
    sessions: Mutex<HashMap<String, Arc<TerminalSession>>>,
    idle_timeout_minutes: watch::Sender<u32>,
}

impl TerminalManager {
    /// 创建管理器，空闲超时单位为分钟，0 表示不限时。
    pub fn new(idle_timeout_minutes: u32) -> Self {
        Self {
            sessions: Mutex::default(),
            idle_timeout_minutes: watch::Sender::new(idle_timeout_minutes),
        }
    }

    /// 更新关闭保活的终端所使用的空闲超时，0 表示不限时。
    pub fn set_idle_timeout(&self, minutes: u32) {
        self.idle_timeout_minutes.send_if_modified(|current| {
            let changed = *current != minutes;
            *current = minutes;
            changed
        });
    }

    /// 配置保存后刷新已打开会话的空闲限制和自动重连资格。
    pub fn update_settings(&self, config: &AppConfig) {
        self.set_idle_timeout(config.ssh_idle_timeout_minutes);
        for session in self.sessions.lock().unwrap().values() {
            let enabled = config
                .find_server(&session.server_id)
                .is_ok_and(|server| server.keepalive.enabled);
            session.set_keepalive(enabled);
        }
    }

    /// 注册逻辑会话，size 是初始列、行数。只有用户主动选择时才在 Linux 启动 tmux。
    pub async fn open(
        self: &Arc<Self>,
        app: AppHandle,
        config: Arc<RwLock<AppConfig>>,
        server_id: &str,
        session_id: &str,
        size: (u32, u32),
        tmux: bool,
    ) -> Result<()> {
        self.register(
            Box::new(AppTerminalEvents(app)),
            config,
            server_id,
            session_id,
            size,
            tmux,
        )
        .await
    }

    /// 快照校验目标后原子登记标签并发布初始状态，避免重复 ID 覆盖旧任务。
    async fn register(
        &self,
        events: Box<dyn TerminalEvents>,
        config: Arc<RwLock<AppConfig>>,
        server_id: &str,
        session_id: &str,
        (cols, rows): (u32, u32),
        tmux: bool,
    ) -> Result<()> {
        anyhow::ensure!(!session_id.is_empty(), "终端会话 ID 为空");
        let snapshot = config.read().await;
        let (target, keepalive) = TerminalTarget::from_config(&snapshot, server_id)?;
        anyhow::ensure!(
            !tmux || (keepalive && target.route[0].os == OsType::Linux && !target.sudo),
            "tmux 终端需要开启 SSH 保活的 Linux 服务器，且不支持自动 sudo"
        );
        // 名称只由后端生成，不把前端传入的标签 ID、主机名或地址拼进远程命令。
        let tmux_name = tmux.then(|| format!("kurumi-{}", uuid::Uuid::new_v4().simple()));
        let status = TerminalStatus {
            session_id: session_id.to_owned(),
            generation: 0,
            phase: TerminalPhase::Connecting,
            keepalive,
            tmux_name,
            attempt: 1,
            reason: String::new(),
        };
        let session = Arc::new(TerminalSession {
            server_id: server_id.to_owned(),
            target,
            config: config.clone(),
            events,
            state: Mutex::new(SessionState {
                status: status.clone(),
                transport: None,
                pending_sequence: None,
            }),
            cancel: CancellationToken::new(),
            keepalive: watch::Sender::new(keepalive),
            size: watch::Sender::new((cols.max(20), rows.max(5))),
            retry: watch::Sender::new(()),
            ack: watch::Sender::new(0),
        });
        {
            let mut sessions = self.sessions.lock().unwrap();
            anyhow::ensure!(!sessions.contains_key(session_id), "终端会话 ID 已存在");
            sessions.insert(session_id.to_owned(), session.clone());
            session.events.state(status);
        }
        drop(snapshot);
        let idle_settings = self.idle_timeout_minutes.subscribe();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = session.cancel.cancelled() => {}
                _ = supervise_terminal(&session, idle_settings) => {}
            }
        });
        Ok(())
    }

    /// 通过逻辑 ID 取会话，以便各操作释放管理器锁后独立执行。
    fn session(&self, session_id: &str) -> Option<Arc<TerminalSession>> {
        self.sessions.lock().unwrap().get(session_id).cloned()
    }

    /// 返回当前可观察状态，供重新绑定事件的界面同步。
    pub async fn status(&self, session_id: &str) -> Option<TerminalStatus> {
        self.session(session_id)
            .map(|session| session.state.lock().unwrap().status.clone())
    }

    /// 唤醒手动重试、跳过恢复退避，或替换恢复期间没有进展的网络握手。
    pub async fn retry(&self, session_id: &str) -> Result<(), String> {
        let session = self.session(session_id).ok_or("终端会话不存在")?;
        let state = session.state.lock().unwrap();
        if session.cancel.is_cancelled() {
            return Err("终端会话已关闭".into());
        }
        if matches!(
            state.status.phase,
            TerminalPhase::Closed | TerminalPhase::Recovering | TerminalPhase::Idle
        ) {
            session.retry.send_replace(());
        }
        Ok(())
    }

    /// 将键盘输入加入当前代的有界发送队列。
    pub async fn write(&self, session_id: &str, generation: u32, data: &str) -> Result<(), String> {
        let session = self.session(session_id).ok_or("终端会话不存在")?;
        session
            .writer(generation)?
            .try_send(TermCommand::Write(data.as_bytes().to_vec(), None))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => "终端发送队列已满".into(),
                mpsc::error::TrySendError::Closed(_) => "终端连接已断开".into(),
            })
    }

    /// 发送 ZMODEM 字节并等待 SSH 接受，当前代结束时未完成调用会立即失败。
    pub async fn write_raw(
        &self,
        session_id: &str,
        generation: u32,
        data: Vec<u8>,
    ) -> Result<(), String> {
        let session = self.session(session_id).ok_or("终端会话不存在")?;
        let sender = session.writer(generation)?;
        let (reply, result) = oneshot::channel();
        sender
            .send(TermCommand::Write(data, Some(reply)))
            .await
            .map_err(|_| "终端连接已断开")?;
        result.await.map_err(|_| "终端连接已断开".to_owned())?
    }

    /// 确认当前等待的输出帧，旧传输的延迟确认不会释放新传输的配额。
    pub async fn output_consumed(&self, session_id: &str, sequence: u32) {
        if let Some(session) = self.session(session_id) {
            let state = session.state.lock().unwrap();
            if state.pending_sequence == Some(sequence) {
                session.ack.send_replace(sequence);
            }
        }
    }

    /// 保留最新窗口尺寸，真实传输不存在时留待下一次申请 PTY。
    pub async fn resize(&self, session_id: &str, cols: u32, rows: u32) {
        if let Some(session) = self.session(session_id) {
            session.size.send_if_modified(|size| {
                let next = (cols.max(20), rows.max(5));
                let changed = *size != next;
                *size = next;
                changed
            });
        }
    }

    /// 只中断指定代的真实传输，由同一会话处理自动恢复或手动重试。
    pub async fn close_generation(&self, session_id: &str, generation: u32) {
        if let Some(session) = self.session(session_id) {
            let state = session.state.lock().unwrap();
            if let Some(active) = state
                .transport
                .as_ref()
                .filter(|_| state.status.generation == generation)
            {
                active.cancel.cancel();
            }
        }
    }

    /// 同步取消全部会话工作并移除标签，重复关闭无副作用。
    pub async fn close(&self, session_id: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(session) = sessions.remove(session_id) {
            session.close();
        }
    }
}
/// 连接或传输结束的原因，以及自动重试能否修复该错误。
struct TerminalFailure {
    reason: String,
    retryable: bool,
    /// 停止后台重试后显示的状态。只允许空闲注销的标签在再次激活时唤醒。
    stopped_phase: TerminalPhase,
}

impl TerminalFailure {
    /// 记录连接关闭原因，并指定该原因是否允许自动重试。
    fn new(reason: impl Into<String>, retryable: bool) -> Self {
        Self {
            reason: reason.into(),
            retryable,
            stopped_phase: TerminalPhase::Closed,
        }
    }

    /// 只有收到远端退出通知、且当前提示符无人输入并已到达其空闲时限，才允许切回时恢复。
    fn shell_exit(idle_expired: bool) -> Self {
        if idle_expired {
            Self {
                reason: "远端空闲超时，返回终端时恢复连接".into(),
                retryable: false,
                stopped_phase: TerminalPhase::Idle,
            }
        } else {
            Self::new("远端 Shell 已退出，按 Enter 重新连接", false)
        }
    }

    /// 补充 PTY 或 shell 请求出错时的操作名。
    fn request(operation: &str, error: russh::Error) -> Self {
        Self::new(format!("{operation}失败：{error}"), true)
    }
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(15);
const STABLE_CONNECTION: Duration = Duration::from_secs(30);
const OUTPUT_SLOTS: usize = 16;

type SshChannel = russh::Channel<russh::client::Msg>;

/// 限制 SSH 接收队列，并在任务取消或连接结束时唤醒等待配额的 SSH 驱动。
struct OutputSlots(Arc<Semaphore>);

impl Drop for OutputSlots {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// 监督单个逻辑标签。连接、输入队列和 SSH 输出配额随每次重连重建。
async fn supervise_terminal(session: &TerminalSession, mut idle_settings: watch::Receiver<u32>) {
    let mut retry = session.retry.subscribe();
    let mut keepalive = session.keepalive.subscribe();
    let mut size = session.size.subscribe();
    let mut sequence = 0;
    let mut authenticated = false;
    let mut connected_once = false;
    let mut attempt = 1u32;
    // 目录只与本标签的已核验目标关联，关闭标签即释放，不写入配置或日志。
    let mut directory = ShellDirectory::default();
    loop {
        let validated_config = {
            let current = session.config.read().await;
            session.check_target(&current).map(|()| current.clone())
        };
        let failure = match validated_config {
            Ok(config) => {
                let dimensions = *size.borrow_and_update();
                let slots = OutputSlots(Arc::new(Semaphore::new(OUTPUT_SLOTS)));
                let driver_cancel = session.cancel.child_token();
                let _cancel_driver_on_drop = driver_cancel.clone().drop_guard();
                // 退避结束后可能已进入新的 TCP/SSH 握手。关闭开关同时取消这次自动尝试，
                // 保留用户主动发起的首次连接和手动重试。
                let opened = tokio::select! {
                    biased;
                    _ = keepalive.wait_for(|enabled| !*enabled), if attempt > 1 => {
                        Ok(Err(TerminalFailure::new("已关闭 SSH 保活，自动恢复已停止", true)))
                    }
                    result = tokio::time::timeout(
                        CONNECT_TIMEOUT,
                        open_transport(
                            session, &config, &slots.0, dimensions, &mut authenticated, driver_cancel, retry.clone(), &mut directory,
                        ),
                    ) => result,
                };
                match opened {
                    Ok(Ok((conn, mut channel, early_output))) => {
                        let started = tokio::time::Instant::now();
                        let cancel = session.cancel.child_token();
                        let (writes, mut input) = mpsc::channel(64);
                        let active = ActiveTerminal {
                            writes,
                            cancel: cancel.clone(),
                        };
                        if !session.set_phase(
                            TerminalPhase::Connected,
                            0,
                            String::new(),
                            Some(active),
                        ) {
                            return;
                        }
                        retry.borrow_and_update();
                        if !connected_once {
                            session.events.probe_os(&session.server_id, config);
                            connected_once = true;
                        }
                        let failure = tokio::select! {
                            biased;
                            _ = cancel.cancelled() => TerminalFailure::new("终端传输已中断", true),
                            reason = conn.monitor_live_keepalive(session.keepalive.subscribe()),
                                if !conn.server.keepalive.enabled => TerminalFailure::new(reason, true),
                            failure = run_transport(
                                session, &mut channel, &slots.0, conn.server.os, early_output,
                                &mut input, &mut sequence, &mut idle_settings, &mut keepalive, &mut size, &mut directory,
                            ) => failure,
                        };
                        cancel.cancel();
                        drop(input);
                        if started.elapsed() >= STABLE_CONNECTION {
                            attempt = 1;
                        }
                        // 唤醒等待输出确认的底层驱动，使关闭请求能在短时间内完成。
                        slots.0.close();
                        let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
                        failure
                    }
                    Ok(Err(failure)) => failure,
                    Err(_) => TerminalFailure::new("SSH 握手或 PTY 启动超时", true),
                }
            }
            Err(failure) => failure,
        };
        if failure.retryable && *keepalive.borrow() {
            // 连接刚建立就关闭时保留此前的退避等级，避免连续输出登录提示。
            let seconds = (1u64 << attempt.saturating_sub(1).min(5)).min(30);
            if !session.set_phase(
                TerminalPhase::Recovering,
                attempt,
                failure.reason.clone(),
                None,
            ) {
                return;
            }
            if wait_for_retry(Duration::from_secs(seconds), &mut retry, &mut keepalive).await {
                attempt = attempt.saturating_add(1);
                continue;
            }
        }
        if !failure.retryable {
            // 取消握手过程中排队的重试。认证、配置或指纹错误必须由用户看到并处理后再试。
            retry.borrow_and_update();
        }
        if !session.set_phase(failure.stopped_phase, attempt, failure.reason, None) {
            return;
        }
        // 关闭保活时发生的网络中断或本地空闲退出，之后开启保活即可恢复。
        // 身份或配置错误必须先人工修正，开关变化不能绕过这类失败。
        tokio::select! {
            result = retry.changed() => if result.is_err() { return; },
            result = keepalive.wait_for(|enabled| *enabled), if failure.retryable => {
                if result.is_err() { return; }
            }
        }
        attempt = 1;
        if !session.set_phase(TerminalPhase::Connecting, attempt, String::new(), None) {
            return;
        }
    }
}

/// 等待恢复退避，用户可立刻重试，关闭保活则结束本轮自动恢复。
async fn wait_for_retry(
    delay: Duration,
    retry: &mut watch::Receiver<()>,
    keepalive: &mut watch::Receiver<bool>,
) -> bool {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        if !*keepalive.borrow_and_update() {
            return false;
        }
        tokio::select! {
            changed = retry.changed() => return changed.is_ok(),
            _ = &mut sleep => return *keepalive.borrow(),
            changed = keepalive.changed() => if changed.is_err() { return false; },
        }
    }
}

/// 整体超时由调用方控制。等待服务器确认 PTY 和 shell 后再公开新传输。
#[allow(clippy::too_many_arguments)]
async fn open_transport(
    session: &TerminalSession,
    config: &AppConfig,
    slots: &Arc<Semaphore>,
    (cols, rows): (u32, u32),
    authenticated: &mut bool,
    cancel: CancellationToken,
    mut retry: watch::Receiver<()>,
    directory: &mut ShellDirectory,
) -> Result<(ssh::SshConnection, SshChannel, VecDeque<ChannelMsg>), TerminalFailure> {
    let connect = session.events.connect(
        config,
        &session.server_id,
        slots.clone(),
        *authenticated,
        cancel,
    );
    // 联网事件和手动重试可能发生在上一次握手尚未结束时。给快速握手留出完成时间，
    // 只在认证完成前允许取消，避免中断已经在申请 PTY 或启动 shell 的连接。
    let conn = tokio::select! {
        biased;
        result = connect => result.map_err(|error| {
            TerminalFailure::new(error.to_string(), !ssh::terminal_retry_blocked(&error))
        })?,
        Ok(()) = async {
            tokio::time::sleep(Duration::from_millis(750)).await;
            retry.changed().await
        } => {
            // 此处只消费副本的信号，监督任务会用同一信号跳过退避并重新读取最新配置。
            return Err(TerminalFailure::new("正在重新建立 SSH 连接", true));
        }
    };
    *authenticated = true;
    {
        let current = session.config.read().await;
        session.check_target(&current)?;
    }

    let mut channel = conn
        .handle
        .channel_open_session()
        .await
        .map_err(|error| TerminalFailure::request("打开 SSH 会话", error))?;
    let modes = interactive_pty_modes(conn.server.os == OsType::Windows);
    let mut early_output = VecDeque::new();
    channel
        .request_pty(true, "xterm-256color", cols, rows, 0, 0, &modes)
        .await
        .map_err(|error| TerminalFailure::request("申请 PTY", error))?;
    if !wait_for_ssh_reply(&mut channel, "PTY", &mut early_output).await? {
        return Err(TerminalFailure::new("服务器拒绝 PTY 请求", false));
    }
    let tmux_name = session.state.lock().unwrap().status.tmux_name.clone();
    let track_directory =
        tmux_name.is_none() && conn.server.os == OsType::Linux && conn.server.keepalive.enabled;
    if let Some(name) = tmux_name {
        // 断网时旧客户端可能尚未超时，-D 只会分离本标签随机名称下的旧客户端。
        channel
            .exec(true, format!("tmux new-session -A -D -s {name}"))
            .await
    } else if track_directory {
        channel
            .exec(true, directory.login_command(conn.sudo_enabled))
            .await
    } else if conn.sudo_enabled && conn.server.os == OsType::Linux {
        channel.exec(true, "sudo -i").await
    } else {
        channel.request_shell(true).await
    }
    .map_err(|error| TerminalFailure::request("启动 shell", error))?;
    let mut accepted = wait_for_ssh_reply(&mut channel, "shell", &mut early_output).await?;
    // 普通登录被明确拒绝 exec 时可退回原生 shell。要求 sudo 时不能静默切到普通账号。
    if track_directory && !conn.sudo_enabled && !accepted {
        channel
            .request_shell(true)
            .await
            .map_err(|error| TerminalFailure::request("启动普通 shell", error))?;
        accepted = wait_for_ssh_reply(&mut channel, "shell", &mut early_output).await?;
        *directory = ShellDirectory::default();
    }
    if !accepted {
        return Err(TerminalFailure::new("服务器拒绝 shell 请求", false));
    }
    if !track_directory {
        *directory = ShellDirectory::default();
    }
    {
        let current = session.config.read().await;
        session.check_target(&current)?;
    }
    Ok((conn, channel, early_output))
}

/// 等待 SSH 回复并保留早到输出。只有明确拒绝才返回 false，链路中断单独返回错误。
async fn wait_for_ssh_reply(
    channel: &mut SshChannel,
    operation: &str,
    early_output: &mut VecDeque<ChannelMsg>,
) -> Result<bool, TerminalFailure> {
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => return Ok(true),
            Some(ChannelMsg::Failure) => return Ok(false),
            Some(
                ChannelMsg::Eof
                | ChannelMsg::Close
                | ChannelMsg::ExitStatus { .. }
                | ChannelMsg::ExitSignal { .. },
            )
            | None => {
                return Err(TerminalFailure::new(
                    format!("等待 {operation} 响应时 SSH 会话已结束"),
                    true,
                ));
            }
            Some(message @ (ChannelMsg::Data { .. } | ChannelMsg::ExtendedData { .. })) => {
                if early_output.len() >= OUTPUT_SLOTS {
                    return Err(TerminalFailure::new(
                        format!("等待 {operation} 响应时服务器输出过多"),
                        false,
                    ));
                }
                early_output.push_back(message);
            }
            _ => {}
        }
    }
}

/// 发布单帧输出，并在下一帧前等待前端确认或超时。
fn publish_output(session: &TerminalSession, sequence: &mut u32, bytes: &[u8]) -> bool {
    let mut state = session.state.lock().unwrap();
    if session.cancel.is_cancelled()
        || state
            .transport
            .as_ref()
            .is_some_and(|active| active.cancel.is_cancelled())
    {
        return false;
    }
    *sequence = sequence.wrapping_add(1);
    let sent = session.events.data(TermDataPayload {
        session_id: state.status.session_id.clone(),
        generation: state.status.generation,
        sequence: *sequence,
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    });
    state.pending_sequence = sent.then_some(*sequence);
    sent
}

type PendingWrite = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;

/// 建立独立于 channel.wait 的写入操作。远端窗口堵塞时仍可处理输出、关闭和确认。
fn send_input(
    channel: &SshChannel,
    bytes: Vec<u8>,
    reply: Option<oneshot::Sender<Result<(), String>>>,
) -> PendingWrite {
    let mut writer = channel.make_writer();
    Box::pin(async move {
        let sent = match tokio::time::timeout(WRITE_TIMEOUT, writer.write_all(&bytes)).await {
            Ok(result) => result.map_err(|error| format!("发送终端输入失败：{error}")),
            Err(_) => Err("发送终端输入超时".into()),
        };
        if let Some(reply) = reply {
            let _ = reply.send(sent.clone());
        }
        sent
    })
}

/// 驱动单代 SSH 传输。只允许本代队列写入，ACK 序列由逻辑会话贯穿维护。
#[allow(clippy::too_many_arguments)]
async fn run_transport(
    session: &TerminalSession,
    channel: &mut SshChannel,
    slots: &Semaphore,
    os: OsType,
    mut early_output: VecDeque<ChannelMsg>,
    input: &mut mpsc::Receiver<TermCommand>,
    sequence: &mut u32,
    idle_settings: &mut watch::Receiver<u32>,
    keepalive: &mut watch::Receiver<bool>,
    size: &mut watch::Receiver<(u32, u32)>,
    directory: &mut ShellDirectory,
) -> TerminalFailure {
    let mut boot = (os == OsType::Windows).then(WinBoot::new);
    let tmux = session.state.lock().unwrap().status.tmux_name.is_some();
    let mut eof_deadline = None;
    let mut idle_at_eof = false;
    let mut ack = session.ack.subscribe();
    let mut pending_output = None;
    let mut last_activity = tokio::time::Instant::now();
    let mut pending_write = None;
    let mut boot_input = VecDeque::new();
    loop {
        if pending_write.is_none() {
            if let Some(bytes) = boot_input.pop_front() {
                pending_write = Some(send_input(channel, bytes, None));
            }
        }
        let boot_deadline = boot
            .as_ref()
            .and_then(WinBoot::deadline)
            .map(tokio::time::Instant::from_std);
        let keepalive_enabled = *keepalive.borrow_and_update();
        let idle_minutes = *idle_settings.borrow_and_update();
        tokio::select! {
            message = async {
                match early_output.pop_front() {
                    Some(message) => Some(message),
                    None => channel.wait().await,
                }
            }, if pending_output.is_none() => {
                if let Some(ChannelMsg::Data { data }) = &message {
                    directory.observe(data.as_ref());
                }
                match message {
                    Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                        last_activity = tokio::time::Instant::now();
                        if publish_output(session, sequence, data.as_ref()) {
                            pending_output = Some(last_activity + OUTPUT_TIMEOUT);
                        } else {
                            slots.add_permits(1);
                        }
                        if let Some(bytes) = boot.as_mut().and_then(|boot| boot.on_output(data.as_ref())) {
                            boot_input.push_back(bytes.to_vec());
                        }
                    }
                    // OpenSSH 可能先送 EOF 再送退出码。固定 EOF 时的判断，协议收尾不计入空闲时间。
                    Some(ChannelMsg::Eof) if eof_deadline.is_none() => {
                        idle_at_eof = keepalive_enabled && directory.idle_expired();
                        eof_deadline = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) if tmux && exit_status != 0 =>
                        return TerminalFailure::new(
                            format!("tmux 启动失败（退出码 {exit_status}），请检查远端 tmux 或打开普通 SSH 终端"), false),
                    Some(ChannelMsg::ExitStatus { .. } | ChannelMsg::Close) => {
                        let idle = if eof_deadline.is_some() { idle_at_eof } else { directory.idle_expired() };
                        return TerminalFailure::shell_exit(keepalive_enabled && idle);
                    }
                    Some(ChannelMsg::ExitSignal { .. }) =>
                        return TerminalFailure::shell_exit(false),
                    None if eof_deadline.is_some() =>
                        return TerminalFailure::shell_exit(keepalive_enabled && idle_at_eof),
                    None =>
                        return TerminalFailure::new("SSH 连接已断开", true),
                    _ => {}
                }
            }
            _ = wait_until(eof_deadline) => return TerminalFailure::shell_exit(keepalive_enabled && idle_at_eof),
            command = input.recv(), if pending_write.is_none() && eof_deadline.is_none() => {
                match command {
                    Some(TermCommand::Write(bytes, reply)) => {
                        directory.input_started();
                        last_activity = tokio::time::Instant::now();
                        pending_write = Some(send_input(channel, bytes, reply));
                    }
                    None => return TerminalFailure::new("终端输入队列已关闭", true),
                }
            }
            result = async {
                match pending_write.as_mut() {
                    Some(write) => write.await,
                    None => std::future::pending().await,
                }
            } => {
                if let Err(error) = result {
                    return TerminalFailure::new(error, true);
                }
                pending_write = None;
            }
            changed = ack.changed(), if pending_output.is_some() => {
                if changed.is_ok() && *ack.borrow_and_update() == *sequence {
                    finish_output(session, slots, &mut pending_output);
                }
            }
            _ = wait_until(pending_output) => {
                // 独立窗口重新绑定监听时可能漏收一帧，超时后继续释放背压。
                finish_output(session, slots, &mut pending_output);
            }
            changed = size.changed() => {
                if changed.is_ok() {
                    let (cols, rows) = *size.borrow_and_update();
                    let resized = tokio::time::timeout(WRITE_TIMEOUT, channel.window_change(cols, rows, 0, 0)).await;
                    if !matches!(resized, Ok(Ok(()))) {
                        return TerminalFailure::new("调整终端窗口尺寸失败", true);
                    }
                }
            }
            _ = keepalive.changed() => {}
            _ = idle_settings.changed() => {}
            _ = wait_for_idle(last_activity, idle_minutes), if !keepalive_enabled && pending_output.is_none() => {
                if !*keepalive.borrow() && *idle_settings.borrow() == idle_minutes {
                    return TerminalFailure::new("终端空闲超时", true);
                }
            }
            _ = wait_until(boot_deadline) => {
                if let Some(bytes) = boot.as_mut().and_then(WinBoot::on_timeout) {
                    boot_input.push_back(bytes.to_vec());
                }
            }
        }
    }
}

/// 消费或放弃当前输出帧，并向 SSH 驱动归还一个接收配额。
fn finish_output(
    session: &TerminalSession,
    slots: &Semaphore,
    pending_output: &mut Option<tokio::time::Instant>,
) {
    *pending_output = None;
    session.state.lock().unwrap().pending_sequence = None;
    slots.add_permits(1);
}

/// 等到启用的截止时间；未启用时该 select 分支保持等待。
async fn wait_until(deadline: Option<tokio::time::Instant>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep_until(deadline).await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn wait_for_idle(last_activity: tokio::time::Instant, minutes: u32) {
    if minutes != 0 {
        if let Some(deadline) =
            last_activity.checked_add(Duration::from_secs(u64::from(minutes) * 60))
        {
            tokio::time::sleep_until(deadline).await;
            return;
        }
    }
    std::future::pending::<()>().await;
}

#[cfg(test)]
mod tests_loopback;

#[cfg(test)]
mod tests {
    use super::{detect_windows_prompt, wait_for_idle, WinPrompt};
    use std::time::Duration;
    use tokio::time::{timeout, Instant};

    #[tokio::test]
    async fn terminal_idle_timeout_requires_enabled_limit_and_inactivity() {
        let now = Instant::now();
        let idle = now - Duration::from_secs(120);
        let budget = Duration::from_millis(25);
        assert!(timeout(budget, wait_for_idle(idle, 0)).await.is_err());
        assert!(timeout(budget, wait_for_idle(idle, 1)).await.is_ok());
        assert!(timeout(budget, wait_for_idle(now, 1)).await.is_err());
    }

    #[test]
    fn detect_cmd_prompt() {
        assert_eq!(
            detect_windows_prompt(b"Microsoft Windows\r\nC:\\Users\\hyin>"),
            Some(WinPrompt::Cmd)
        );
        assert_eq!(
            detect_windows_prompt(b"yinheng@10_1_8_16@10_1_8_16 C:\\Users\\yinheng>"),
            Some(WinPrompt::Cmd)
        );
    }

    #[test]
    fn detect_powershell_prompt() {
        assert_eq!(
            detect_windows_prompt(b"PS C:\\Users\\hyin>"),
            Some(WinPrompt::PowerShell)
        );
        assert_eq!(detect_windows_prompt(b"PS>"), Some(WinPrompt::PowerShell));
    }

    #[test]
    fn ignore_echoed_inject() {
        assert_eq!(
            detect_windows_prompt(b"C:\\Users\\hyin>powershell -NoLogo -NoProfile -NoExit"),
            None
        );
        assert_eq!(
            detect_windows_prompt(
                b"PS C:\\Users\\hyin>Remove-Module PSReadLine -ErrorAction SilentlyContinue; cls"
            ),
            None
        );
    }
}
