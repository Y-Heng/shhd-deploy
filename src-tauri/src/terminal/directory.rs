//! Linux Bash 的提示符目录报告。数据只在当前逻辑终端中保留。

use crate::ssh::sh_single_quote;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::time::Duration;
use tokio::time::Instant;

const OSC_ID: &str = "6973";
const MAX_PATH_BYTES: usize = 4095;
const MAX_DECIMAL_DIGITS: usize = 10;
// EUID 和 TMOUT 各有一处分隔符，pwd 输出还需容纳末尾换行。
const MAX_PAYLOAD_BYTES: usize =
    2 * (MAX_DECIMAL_DIGITS + 1) + (MAX_PATH_BYTES + 1).div_ceil(3) * 4;
const IDLE_REPORT_TOLERANCE: Duration = Duration::from_millis(150);

/// 一条经校验的目录报告，跨连接时须同时匹配有效用户和登录方式。
struct ReportedDirectory {
    uid: u32,
    path: Vec<u8>,
}

/// 保存最近一次 Bash 目录和当前 SSH 代次的有界 OSC 解析状态。
#[derive(Default)]
pub(super) struct ShellDirectory {
    directory: Option<ReportedDirectory>,
    sudo: bool,
    prefix: Vec<u8>,
    matched: usize,
    payload: Vec<u8>,
    idle_since_report: Option<(Instant, Duration)>,
    report_started_without_input: bool,
}

impl ShellDirectory {
    /// 每次登录使用独立标记。只有标签目标、提权方式和远端有效用户都相同时才恢复目录。
    pub(super) fn login_command(&mut self, sudo: bool) -> String {
        self.matched = 0;
        self.payload.clear();
        self.input_started();
        if self.sudo != sudo {
            self.directory = None;
            self.sudo = sudo;
        }

        let token = uuid::Uuid::new_v4().simple().to_string();
        self.prefix = format!("\x1b]{OSC_ID};{token};").into_bytes();
        let restore = self
            .directory
            .as_ref()
            .map(restore_directory_command)
            .unwrap_or_default();
        // 仅向模板插入固定选项、随机标记、十进制数字和 base64 数据，绝不拼接原始路径。
        let script = include_str!("bash_login.sh")
            .replace("\r\n", "\n")
            .replace("@SUDO@", if sudo { "1" } else { "0" })
            .replace("@OSC_ID@", OSC_ID)
            .replace("@TOKEN@", &token)
            .replace("@MAX_DIGITS@", &MAX_DECIMAL_DIGITS.to_string())
            .replace("@RESTORE@", &restore);
        let script = sh_single_quote(&script);
        if sudo {
            // 目标账号内再创建登录脚本的描述符。认证只使用当前 PTY，不向 sudo 提供密码。
            format!("if [ -x /usr/bin/getent ] && [ -x /usr/bin/id ]; then exec sudo -H -- /bin/sh -c {script}; else exec sudo -i; fi")
        } else {
            format!("exec /bin/sh -c {script}")
        }
    }

    /// 从任意 SSH 数据分片中读取本代目录报告。保留原始数据供终端绘制。
    pub(super) fn observe(&mut self, data: &[u8]) {
        if self.prefix.is_empty() {
            return;
        }
        for &byte in data {
            if byte == self.prefix[0] {
                self.report_started_without_input = true;
            }
            if self.matched < self.prefix.len() {
                // 前缀仅首字节是 ESC，失配时只需比较该字节。
                self.matched = if byte == self.prefix[self.matched] {
                    self.matched + 1
                } else {
                    usize::from(byte == self.prefix[0])
                };
                continue;
            }

            match byte {
                b'\x07' => {
                    self.finish_report();
                    self.payload.clear();
                    self.matched = 0;
                }
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'=' | b';'
                    if self.payload.len() < MAX_PAYLOAD_BYTES =>
                {
                    self.payload.push(byte);
                }
                _ => {
                    self.directory = None;
                    self.idle_since_report = None;
                    self.payload.clear();
                    self.matched = usize::from(byte == self.prefix[0]);
                }
            }
        }
    }

    /// 记录发送给本代终端的输入，结束上一次提示符开始的等待。
    pub(super) fn input_started(&mut self) {
        self.idle_since_report = None;
        self.report_started_without_input = false;
    }

    /// 判断最近一次提示符的等待是否达到 Bash 报告的时限，宽限覆盖输出与收包的延迟。
    pub(super) fn idle_expired(&self) -> bool {
        self.idle_since_report.is_some_and(|(reported, timeout)| {
            reported.elapsed() >= timeout.saturating_sub(IDLE_REPORT_TOLERANCE)
        })
    }

    /// 保存完整报告中的目录，并在分帧期间没有输入时记录本代等待起点。
    fn finish_report(&mut self) {
        let mut fields = self.payload.splitn(3, |&byte| byte == b';');
        let uid = fields.next().and_then(parse_decimal);
        let timeout = fields.next().and_then(parse_decimal).filter(|&s| s != 0);
        let path = fields.next().and_then(decode_directory);
        self.directory = uid
            .zip(path)
            .map(|(uid, path)| ReportedDirectory { uid, path });
        self.idle_since_report = None;
        if self.directory.is_some() && self.report_started_without_input {
            self.idle_since_report =
                timeout.map(|s| (Instant::now(), Duration::from_secs(u64::from(s))));
        }
    }
}

/// 将有效的绝对目录作为 base64 数据带到首次提示符，登录脚本已先运行。
fn restore_directory_command(directory: &ReportedDirectory) -> String {
    let encoded = STANDARD.encode(&directory.path);
    let uid = directory.uid;
    format!(
        r#"if [[ $EUID == {uid} ]] && __kurumi_dst=$(builtin printf '%s' '{encoded}' | __kurumi_base64 -d 2>/dev/null); then
    builtin cd -- "$__kurumi_dst" 2>/dev/null || :
fi
unset __kurumi_dst"#
    )
}

/// 解码 pwd 的单条结果，拒绝空值、相对路径、超长路径及控制字符。
fn decode_directory(payload: &[u8]) -> Option<Vec<u8>> {
    let mut path = STANDARD.decode(payload).ok()?;
    if path.pop()? != b'\n' || path.len() > MAX_PATH_BYTES || !path.starts_with(b"/") {
        return None;
    }
    let path_text = std::str::from_utf8(&path).ok()?;
    if path_text.chars().any(char::is_control) {
        return None;
    }
    Some(path)
}

/// 只接受 Bash 报告的无符号十进制用户 ID 或超时秒数，忽略非法及溢出的值。
fn parse_decimal(payload: &[u8]) -> Option<u32> {
    if payload.len() > MAX_DECIMAL_DIGITS || !payload.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(payload).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 为当前代生成与 Bash pwd 一致的测试帧。
    fn report(directory: &ShellDirectory, pwd_output: &[u8]) -> Vec<u8> {
        timed_report(directory, b"0", pwd_output)
    }

    /// 生成携带指定时限字段的测试帧，覆盖合法值与非法远端数据。
    fn timed_report(directory: &ShellDirectory, timeout: &[u8], pwd_output: &[u8]) -> Vec<u8> {
        let mut frame = directory.prefix.clone();
        frame.extend_from_slice(if directory.sudo { b"0;" } else { b"1000;" });
        frame.extend_from_slice(timeout);
        frame.push(b';');
        frame.extend(STANDARD.encode(pwd_output).bytes());
        frame.push(b'\x07');
        frame
    }

    #[test]
    fn tracks_fragmented_reports_and_ignores_unrelated_output() {
        let mut directory = ShellDirectory::default();
        directory.login_command(false);
        directory.observe(b"(base) user@host:/fake$ \r\n\x1b]7;file:///elsewhere\x07");

        let frame = report(&directory, "/workspace/空 格\n".as_bytes());
        for byte in frame {
            directory.observe(&[byte]);
        }
        assert_eq!(
            directory.directory.as_ref().map(|d| d.path.as_slice()),
            Some("/workspace/空 格".as_bytes())
        );

        let frame = report(&directory, b"/\n");
        directory.observe(&frame);
        assert_eq!(directory.directory.as_ref().unwrap().path, b"/");
    }

    #[test]
    fn restores_a_quoted_data_argument_and_ignores_stale_generations() {
        let mut directory = ShellDirectory::default();
        directory.login_command(false);
        let path = b"/workspace/a b'\";`$(false)\\end";
        let frame = report(&directory, &[path.as_slice(), b"\n"].concat());
        directory.observe(&frame);

        let old_prefix = directory.prefix.clone();
        let command = directory.login_command(false);
        assert_ne!(directory.prefix, old_prefix);
        assert!(command.contains(&STANDARD.encode(path)));
        assert!(!command.contains(std::str::from_utf8(path).unwrap()));
        assert!(command.contains(r#"builtin cd -- "$__kurumi_dst""#));
        assert!(command.contains("$EUID == 1000"));

        let stale = [old_prefix.as_slice(), b"1000;0;L3N0YWxlCg==\x07".as_slice()].concat();
        directory.observe(&stale);
        assert_eq!(directory.directory.as_ref().unwrap().path, path);
    }

    #[test]
    fn invalid_paths_clear_the_cache_and_allow_the_next_report() {
        let mut directory = ShellDirectory::default();
        directory.login_command(false);
        let valid = report(&directory, b"/previous\n");
        for invalid in [
            b"".as_slice(),
            b"relative\n",
            b"/no-final-newline",
            b"/evil\nname\n",
            b"/bad\x00byte\n",
            b"/bad\xff\n",
        ] {
            directory.observe(&valid);
            let invalid = report(&directory, invalid);
            directory.observe(&invalid);
            assert!(directory.directory.is_none());
        }
        directory.observe(&valid);
        let mut oversized = directory.prefix.clone();
        oversized.extend(std::iter::repeat_n(b'A', MAX_PAYLOAD_BYTES + 1));
        directory.observe(&oversized);
        assert!(directory.directory.is_none());
        assert!(directory.payload.is_empty());
        directory.observe(&valid);
        assert_eq!(
            directory.directory.as_ref().map(|d| d.path.as_slice()),
            Some(b"/previous".as_slice())
        );
    }

    #[test]
    fn sudo_restores_only_its_own_directory_and_uses_interactive_authentication() {
        let mut directory = ShellDirectory::default();
        directory.login_command(false);
        let unprivileged = report(&directory, b"/previous\n");
        directory.observe(&unprivileged);

        let command = directory.login_command(true);
        assert!(!command.contains(&STANDARD.encode("/previous")));
        assert!(command.contains("sudo -H -- /bin/sh"));
        assert!(!command.contains("sudo -S"));
        directory.observe(&unprivileged);
        assert!(directory.directory.is_none());
        let frame = report(&directory, b"/opt/cgy2.0/service\n");
        directory.observe(&frame);
        let command = directory.login_command(true);
        let path = STANDARD.encode("/opt/cgy2.0/service");
        assert!(command.contains(&path));
        assert!(command.contains("$EUID == 0"));
        assert!(!directory.login_command(false).contains(&path));
        assert!(directory.directory.is_none());
    }

    /// 无效身份不能用于恢复目录或自动判定空闲注销。
    #[test]
    fn rejects_invalid_report_identity() {
        let mut directory = ShellDirectory::default();
        directory.login_command(true);
        for invalid in ["", "a", "4294967296", "0;1"] {
            let mut frame = directory.prefix.clone();
            frame.extend_from_slice(format!("{invalid};30;L3RtcAo=\x07").as_bytes());
            directory.observe(&frame);
            assert!(directory.directory.is_none());
            assert!(directory.idle_since_report.is_none());
        }
    }

    #[test]
    fn idle_expiration_requires_valid_seconds_and_a_prompt_without_later_input() {
        let mut directory = ShellDirectory::default();
        directory.login_command(false);
        for invalid in [b"0".as_slice(), b"", b"-1", b"a1", b"4294967296"] {
            let frame = timed_report(&directory, invalid, b"/tmp\n");
            directory.observe(&frame);
            assert!(directory.idle_since_report.is_none());
        }

        let frame = timed_report(&directory, b"1", b"/tmp\n");
        let split = frame.len() - 1;
        directory.observe(&frame[..split]);
        directory.input_started();
        directory.observe(&frame[split..]);
        assert!(directory.idle_since_report.is_none());

        directory.observe(&frame);
        assert!(!directory.idle_expired());
        let (_, timeout) = directory.idle_since_report.unwrap();
        assert_eq!(timeout, Duration::from_secs(1));
        directory.idle_since_report = Some((Instant::now() - Duration::from_millis(950), timeout));
        assert!(directory.idle_expired());
        directory.input_started();
        assert!(!directory.idle_expired());
        directory.observe(&frame);
        directory.login_command(false);
        assert!(directory.idle_since_report.is_none());
    }
}
