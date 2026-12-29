//! Linux Bash 的提示符目录报告。数据只在当前逻辑终端中保留。

use crate::ssh::sh_single_quote;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::time::Duration;
use tokio::time::Instant;

const OSC_ID: &str = "6973";
const MAX_PATH_BYTES: usize = 4095;
const MAX_TIMEOUT_DIGITS: usize = 10;
// Bash 的 pwd 在路径之后输出一个换行符，容量需包含该字符。
const MAX_PAYLOAD_BYTES: usize = MAX_TIMEOUT_DIGITS + 1 + (MAX_PATH_BYTES + 1).div_ceil(3) * 4;
const IDLE_REPORT_TOLERANCE: Duration = Duration::from_millis(150);

/// 保存最近一次 Bash 目录和当前 SSH 代次的有界 OSC 解析状态。
#[derive(Default)]
pub(super) struct ShellDirectory {
    directory: Option<Vec<u8>>,
    prefix: Vec<u8>,
    matched: usize,
    payload: Vec<u8>,
    idle_since_report: Option<(Instant, Duration)>,
    report_started_without_input: bool,
}

impl ShellDirectory {
    /// 生成 Linux 登录命令并重置分帧状态。sudo 使用原登录入口，目录数据不能跨提权边界。
    pub(super) fn login_command(&mut self, sudo: bool) -> String {
        self.matched = 0;
        self.payload.clear();
        self.prefix.clear();
        self.input_started();
        if sudo {
            self.directory = None;
            return "sudo -i".into();
        }

        let token = uuid::Uuid::new_v4().simple().to_string();
        self.prefix = format!("\x1b]{OSC_ID};{token};").into_bytes();
        let restore = self
            .directory
            .as_deref()
            .map(restore_directory_command)
            .unwrap_or_default();

        // 继承的钩子仅作为缺省值，Bash 的登录配置仍能设置或删除 PROMPT_COMMAND。
        // 取本次提示符的工作目录，并保留上一条命令的退出码以供提示符使用。
        let prompt = format!(
            r#"__kurumi_client_prompt_status=$?
__kurumi_client_report_directory() {{
    if [[ -z ${{__kurumi_client_prompt_initialized+x}} ]]; then
        __kurumi_client_prompt_initialized=1
        builtin export -n PROMPT_COMMAND 2>/dev/null || :
        {restore}
    fi
    local encoded idle="${{TMOUT-}}"
    if [[ -z $idle || ${{#idle}} -gt {MAX_TIMEOUT_DIGITS} || $idle == *[!0123456789]* ]]; then
        idle=0
    fi
    encoded=$(builtin pwd -L 2>/dev/null | command base64 2>/dev/null) || encoded=
    builtin printf '\033]{OSC_ID};{token};%s;%s\007' "$idle" "${{encoded//$'\n'/}}"
    return "$1"
}}
__kurumi_client_report_directory "$__kurumi_client_prompt_status""#
        );
        let script = format!(
            r#"case "${{SHELL##*/}}" in
    bash)
        if [ -z "${{PROMPT_COMMAND+x}}" ] && command -v base64 >/dev/null 2>&1; then
            PROMPT_COMMAND={} exec "$SHELL" -il
        fi
        ;;
esac
exec "${{SHELL:-/bin/sh}}" -l"#,
            sh_single_quote(&prompt),
        );
        format!("exec /bin/sh -c {}", sh_single_quote(&script))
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
        let mut fields = self.payload.splitn(2, |&byte| byte == b';');
        let timeout = fields.next().and_then(parse_idle_timeout);
        self.directory = fields.next().and_then(decode_directory);
        self.idle_since_report = None;
        if self.directory.is_some() && self.report_started_without_input {
            self.idle_since_report = timeout.map(|timeout| (Instant::now(), timeout));
        }
    }
}

/// 将有效的绝对目录作为 base64 数据带到首次提示符，登录脚本已先运行。
fn restore_directory_command(directory: &[u8]) -> String {
    let encoded = STANDARD.encode(directory);
    format!(
        r#"local destination
        if destination=$(builtin printf '%s' '{encoded}' | command base64 -d 2>/dev/null); then
            builtin cd -- "$destination" 2>/dev/null || :
        fi"#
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

/// 将 Bash 报告的十进制秒数转换为正值时限，忽略未设置、非法或溢出的值。
fn parse_idle_timeout(payload: &[u8]) -> Option<Duration> {
    if payload.len() > MAX_TIMEOUT_DIGITS || !payload.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let seconds = std::str::from_utf8(payload).ok()?.parse::<u32>().ok()?;
    (seconds != 0).then(|| Duration::from_secs(u64::from(seconds)))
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
            directory.directory.as_deref(),
            Some("/workspace/空 格".as_bytes())
        );

        let frame = report(&directory, b"/\n");
        directory.observe(&frame);
        assert_eq!(directory.directory.as_deref(), Some(b"/".as_slice()));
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
        assert!(command.contains(r#"builtin cd -- "$destination""#));

        let stale = [old_prefix.as_slice(), b"0;L3N0YWxlCg==\x07".as_slice()].concat();
        directory.observe(&stale);
        assert_eq!(directory.directory.as_deref(), Some(path.as_slice()));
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
            directory.directory.as_deref(),
            Some(b"/previous".as_slice())
        );
    }

    #[test]
    fn sudo_clears_unprivileged_directory_state() {
        let mut directory = ShellDirectory::default();
        directory.login_command(false);
        let unprivileged = report(&directory, b"/previous\n");
        directory.observe(&unprivileged);

        assert_eq!(directory.login_command(true), "sudo -i");
        directory.observe(&unprivileged);
        assert!(directory.directory.is_none());
        assert!(directory.prefix.is_empty());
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
