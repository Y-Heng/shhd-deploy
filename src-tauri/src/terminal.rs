//! 交互式 SSH 终端（PTY）。Windows 登录壳是 cmd 时会切到 PowerShell 并关掉 PSReadLine。

use crate::config::{AppConfig, OsType};
use crate::ssh;
use anyhow::{Context, Result};
use base64::Engine;
use russh::{ChannelMsg, Pty};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};
use tokio::sync::{mpsc, oneshot, watch, Mutex, Semaphore};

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

/// 发送给终端会话任务的控制命令
enum TermCommand {
    /// 用户键入的数据
    Write(Vec<u8>),
    /// 协议数据：SSH 接受字节后再应答前端。
    WriteRaw(Vec<u8>, oneshot::Sender<Result<(), String>>),
    OutputConsumed(u32),
    /// 调整终端窗口大小（列, 行）
    Resize(u32, u32),
    /// 关闭会话
    Close,
}

/// 终端输出事件负载（data 为 base64 编码的原始字节）
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TermDataPayload {
    session_id: String,
    sequence: u32,
    data: String,
}

/// 终端关闭事件负载
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TermClosedPayload {
    session_id: String,
    idle_timeout: bool,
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
    if !line.ends_with(&[b'>']) {
        return false;
    }
    line.starts_with(b"PS>") || line.starts_with(b"PS ") || line.windows(4).any(|window| window == b" PS ")
}

fn detect_windows_prompt(buf: &[u8]) -> Option<WinPrompt> {
    let line = last_nonempty_line(buf);
    if line.is_empty() || !line.ends_with(&[b'>']) {
        return None;
    }
    // 正在回显我们注入的命令时不要当成提示符
    if line_has_ascii(line, b"powershell") || line_has_ascii(line, b"remove-module") || line_has_ascii(line, b"cls") {
        return None;
    }
    if is_powershell_prompt(line) {
        return Some(WinPrompt::PowerShell);
    }
    Some(WinPrompt::Cmd)
}

/// SSH 终端会话管理器
pub struct TerminalManager {
    sessions: Mutex<HashMap<String, mpsc::Sender<TermCommand>>>,
    last_sizes: Mutex<HashMap<String, (u32, u32)>>,
    idle_timeout_minutes: watch::Sender<u32>,
}

impl TerminalManager {
    pub fn new(idle_timeout_minutes: u32) -> Self {
        Self {
            sessions: Mutex::default(),
            last_sizes: Mutex::default(),
            idle_timeout_minutes: watch::Sender::new(idle_timeout_minutes),
        }
    }

    pub fn set_idle_timeout(&self, minutes: u32) {
        self.idle_timeout_minutes.send_if_modified(|current| {
            if *current == minutes {
                return false;
            }
            *current = minutes;
            true
        });
    }

    /// 打开一个交互式 shell 会话，返回会话 ID
    pub async fn open(
        self: &Arc<Self>,
        app: AppHandle,
        config: AppConfig,
        server_id: &str,
        cols: u32,
        rows: u32,
    ) -> Result<String> {
        let started = Instant::now();
        // russh queues data before calling the handler. Limit that queue even for
        // older sz versions that ignore the ZMODEM receive window.
        let slots = Arc::new(Semaphore::new(16));
        let conn = ssh::connect_terminal(&config, server_id, slots.clone()).await?;
        crate::logger::append_log(&format!(
            "terminal 握手 [{}] {} ms",
            server_id,
            started.elapsed().as_millis()
        ));
        let channel = conn.handle.channel_open_session().await?;
        let windows = conn.server.os == OsType::Windows;
        channel
            .request_pty(
                true,
                "xterm-256color",
                cols.max(20),
                rows.max(5),
                0,
                0,
                &interactive_pty_modes(windows),
            )
            .await
            .context("申请 PTY 失败")?;
        if conn.sudo_enabled && conn.server.os == OsType::Linux {
            // 开启 sudo 提权：Linux 直接进 root 登录 shell
            channel
                .exec(true, "sudo -i")
                .await
                .context("启动 sudo shell 失败")?;
        } else {
            channel.request_shell(true).await.context("启动 shell 失败")?;
        }
        crate::logger::append_log(&format!(
            "terminal 会话就绪 [{}] {} ms",
            server_id,
            started.elapsed().as_millis()
        ));

        let session_id = uuid::Uuid::new_v4().to_string();
        let (command_tx, mut command_rx) = mpsc::channel::<TermCommand>(64);
        self.sessions
            .lock()
            .await
            .insert(session_id.clone(), command_tx);

        let task_session_id = session_id.clone();
        let manager = Arc::downgrade(self);
        let mut idle_settings = self.idle_timeout_minutes.subscribe();
        // 该服务器的「空闲活跃命令」设置（默认关闭）
        let active_command = config
            .find_server(server_id)
            .ok()
            .and_then(|server| server.keepalive.active_command());
        tokio::spawn(async move {
            // 持有 SSH 连接及其跳板链，直到终端会话关闭。
            let mut channel = channel;
            let mut win_boot = if windows { Some(WinBoot::new()) } else { None };
            let mut sequence = 0u32;
            let mut pending_output = None;
            let mut last_activity = tokio::time::Instant::now();
            let mut idle_timeout = false;
            let mut active_cmd_deadline = active_command
                .as_ref()
                .map(|(interval, _)| tokio::time::Instant::now() + *interval);
            loop {
                let boot_deadline = win_boot.as_ref().and_then(|boot| boot.deadline());
                let idle_minutes = *idle_settings.borrow_and_update();
                tokio::select! {
                    message = channel.wait(), if pending_output.is_none() => {
                        let mut inject = None;
                        match &message {
                            Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                                last_activity = tokio::time::Instant::now();
                                active_cmd_deadline = active_command
                                    .as_ref()
                                    .map(|(interval, _)| last_activity + *interval);
                                sequence = sequence.wrapping_add(1);
                                let payload = TermDataPayload {
                                    session_id: task_session_id.clone(),
                                    sequence,
                                    data: base64::engine::general_purpose::STANDARD.encode(data),
                                };
                                if app.emit("term-data", payload).is_ok() {
                                    pending_output = Some(tokio::time::Instant::now() + Duration::from_secs(15));
                                } else {
                                    slots.add_permits(1);
                                }
                                if let Some(boot) = win_boot.as_mut() {
                                    inject = boot.on_output(data.as_ref());
                                }
                            }
                            Some(ChannelMsg::ExitStatus { .. }) | Some(ChannelMsg::Close) | None => break,
                            _ => {}
                        }
                        if let Some(bytes) = inject {
                            if channel.data(bytes).await.is_err() { break; }
                        }
                    }
                    command = command_rx.recv() => {
                        match command {
                            Some(TermCommand::Write(bytes)) => {
                                last_activity = tokio::time::Instant::now();
                                active_cmd_deadline = active_command
                                    .as_ref()
                                    .map(|(interval, _)| last_activity + *interval);
                                if channel.data(&bytes[..]).await.is_err() { break; }
                            }
                            Some(TermCommand::WriteRaw(bytes, reply)) => {
                                last_activity = tokio::time::Instant::now();
                                active_cmd_deadline = active_command
                                    .as_ref()
                                    .map(|(interval, _)| last_activity + *interval);
                                let result = channel.data(&bytes[..]).await.map_err(|error| error.to_string());
                                let failed = result.is_err();
                                let _ = reply.send(result);
                                if failed { break; }
                            }
                            Some(TermCommand::OutputConsumed(acked)) => {
                                if acked == sequence && pending_output.take().is_some() {
                                    slots.add_permits(1);
                                }
                            }
                            Some(TermCommand::Resize(new_cols, new_rows)) => {
                                // 避免对未变化的行列重复触发 Windows ConPTY 重绘
                                let _ = channel.window_change(new_cols, new_rows, 0, 0).await;
                            }
                            Some(TermCommand::Close) | None => {
                                break;
                            }
                        }
                    }
                    changed = idle_settings.changed() => {
                        if changed.is_err() { break; }
                    }
                    _ = wait_for_idle(last_activity, idle_minutes), if pending_output.is_none() => {
                        if *idle_settings.borrow() != idle_minutes { continue; }
                        idle_timeout = true;
                        break;
                    }
                    _ = async {
                        if let Some(deadline) = active_cmd_deadline {
                            tokio::time::sleep_until(deadline).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    }, if pending_output.is_none() && boot_deadline.is_none() => {
                        // 空闲达到设定间隔：发送活跃命令，保持会话/网关不判空闲
                        if let Some((interval, bytes)) = &active_command {
                            if channel.data(&bytes[..]).await.is_err() { break; }
                            active_cmd_deadline = Some(tokio::time::Instant::now() + *interval);
                        }
                    }
                    _ = async {
                        if let Some(deadline) = pending_output {
                            tokio::time::sleep_until(deadline).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        // 窗口切换期间可能没有监听者，不能让一帧输出阻塞整个会话。
                        pending_output = None;
                        slots.add_permits(1);
                    }
                    _ = async {
                        if let Some(deadline) = boot_deadline {
                            tokio::time::sleep(deadline.saturating_duration_since(Instant::now())).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        if let Some(boot) = win_boot.as_mut() {
                            if let Some(bytes) = boot.on_timeout() {
                                if channel.data(bytes).await.is_err() { break; }
                            }
                        }
                    }
                }
            }
            slots.close();
            let _ = tokio::time::timeout(Duration::from_secs(1), channel.close()).await;
            drop(conn);
            if let Some(manager) = manager.upgrade() {
                manager.sessions.lock().await.remove(&task_session_id);
                manager.last_sizes.lock().await.remove(&task_session_id);
            }
            let _ = app.emit(
                "term-closed",
                TermClosedPayload {
                    session_id: task_session_id,
                    idle_timeout,
                },
            );
        });

        Ok(session_id)
    }

    /// 向会话写入用户输入（data 为明文，内部按字节发到 PTY）
    pub async fn write(&self, session_id: &str, data: &str) {
        let sender = { self.sessions.lock().await.get(session_id).cloned() };
        if let Some(sender) = sender {
            let _ = sender
                .send(TermCommand::Write(data.as_bytes().to_vec()))
                .await;
        }
    }

    /// 向会话写入原始字节（供 ZMODEM / lrzsz 等二进制协议使用）
    pub async fn write_raw(&self, session_id: &str, data: Vec<u8>) -> Result<(), String> {
        let sender = self.sessions.lock().await.get(session_id).cloned().ok_or("终端已断开")?;
        let (reply, result) = oneshot::channel();
        sender.send(TermCommand::WriteRaw(data, reply)).await.map_err(|_| "终端已断开")?;
        result.await.map_err(|_| "终端已断开".to_string())?
    }

    pub async fn output_consumed(&self, session_id: &str, sequence: u32) {
        let sender = { self.sessions.lock().await.get(session_id).cloned() };
        if let Some(sender) = sender {
            let _ = sender.send(TermCommand::OutputConsumed(sequence)).await;
        }
    }

    /// 调整会话窗口大小（若尺寸未变则忽略，避免频繁触发 ConPTY 重绘）
    pub async fn resize(&self, session_id: &str, cols: u32, rows: u32) {
        let sender = {
            let sessions = self.sessions.lock().await;
            let Some(sender) = sessions.get(session_id) else { return };
            let mut sizes = self.last_sizes.lock().await;
            if sizes.get(session_id) == Some(&(cols, rows)) {
                return;
            }
            sizes.insert(session_id.to_string(), (cols, rows));
            sender.clone()
        };
        let _ = sender.send(TermCommand::Resize(cols, rows)).await;
    }

    /// 关闭会话并移出管理器
    pub async fn close(&self, session_id: &str) {
        let sender = { self.sessions.lock().await.remove(session_id) };
        self.last_sizes.lock().await.remove(session_id);
        if let Some(sender) = sender {
            let _ = sender.send(TermCommand::Close).await;
        }
    }
}

async fn wait_for_idle(last_activity: tokio::time::Instant, minutes: u32) {
    if minutes != 0 {
        if let Some(deadline) = last_activity.checked_add(Duration::from_secs(u64::from(minutes) * 60)) {
            tokio::time::sleep_until(deadline).await;
            return;
        }
    }
    std::future::pending::<()>().await;
}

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
            detect_windows_prompt(b"PS C:\\Users\\hyin>Remove-Module PSReadLine -ErrorAction SilentlyContinue; cls"),
            None
        );
    }
}
