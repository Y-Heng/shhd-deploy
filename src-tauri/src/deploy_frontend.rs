//! 前端部署：把本地 dist 打包上传到 nginx 目录，支持中转/替换与发布前快照回滚。

use crate::config::{AppConfig, OsType};
use crate::deploy_backend::{zip_local_mtime, DeployMode};
use crate::deploy_backup::{overwritten_backup_script, overwritten_restore_script, powershell_path, BackupMode};
use crate::events::TaskLogger;
use crate::ssh::{self, SshConnection};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

/// 前端部署选项
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrontendDeployOptions {
    /// full=直接替换；stage=仅上传到中转；replace=从中转替换
    #[serde(default = "default_mode")]
    pub mode: DeployMode,
    /// 替换前备份线上目录，供发布历史回滚
    #[serde(default)]
    pub backup_sibling: bool,
    /// 备份范围默认全量；overwritten 仅备份会被本次产物覆盖的文件。
    #[serde(default)]
    pub(crate) backup_mode: BackupMode,
}

fn default_mode() -> DeployMode {
    DeployMode::Full
}

/// 前端发布历史
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FrontendReleaseRecord {
    pub id: String,
    pub created_at: String,
    pub mode: String,
    pub group_name: String,
    pub target_ids: Vec<String>,
    pub target_names: Vec<String>,
    pub server_names: Vec<String>,
    #[serde(default)]
    pub server_ids: Vec<String>,
    /// 线上快照后缀：{remoteDir}.rollback-{suffix}，无则不可回滚
    #[serde(default)]
    pub backup_suffix: Option<String>,
    /// 历史缺省为全量备份，兼容已有发布记录。
    #[serde(default)]
    pub(crate) backup_mode: BackupMode,
    /// 部分备份成功后才登记项目及服务器，防止回滚尚未发布或后来新增的主机。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    backup_servers: BTreeMap<String, Vec<String>>,
    pub status: String,
    pub message: String,
}

/// 读取前端发布历史
pub fn load_frontend_releases() -> Vec<FrontendReleaseRecord> {
    let path = crate::config::frontend_releases_file_path();
    std::fs::read_to_string(path)
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or_default()
}

fn persist_frontend_releases(records: &[FrontendReleaseRecord]) {
    let _ = std::fs::create_dir_all(crate::config::config_dir());
    if let Ok(content) = serde_json::to_string_pretty(records) {
        let _ = std::fs::write(crate::config::frontend_releases_file_path(), content);
    }
}

fn save_frontend_release(record: FrontendReleaseRecord) {
    let mut records = load_frontend_releases();
    records.insert(0, record);
    records.truncate(100);
    persist_frontend_releases(&records);
}

/// 回滚成功后：原发布标为已回滚，并追加一条回滚记录
fn record_frontend_rollback(source: &FrontendReleaseRecord) {
    let mut records = load_frontend_releases();
    for record in records.iter_mut() {
        if record.id == source.id && (record.status == "success" || record.status == "failed") {
            record.status = "rolled_back".into();
        }
    }
    records.insert(
        0,
        FrontendReleaseRecord {
            id: uuid::Uuid::new_v4().to_string(),
            created_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            mode: "回滚".into(),
            group_name: source.group_name.clone(),
            target_ids: source.target_ids.clone(),
            target_names: source.target_names.clone(),
            server_names: source.server_names.clone(),
            server_ids: source.server_ids.clone(),
            backup_suffix: None,
            backup_mode: source.backup_mode,
            backup_servers: BTreeMap::new(),
            status: "rollback".into(),
            message: format!("已回滚到 {} 发布前的备份", source.created_at),
        },
    );
    records.truncate(100);
    persist_frontend_releases(&records);
}

/// 删除一条前端发布历史（不影响服务器上的备份目录）
pub fn delete_frontend_release(release_id: &str) -> Result<()> {
    let mut records = load_frontend_releases();
    let before = records.len();
    records.retain(|record| record.id != release_id);
    if records.len() == before { bail!("找不到该发布记录"); }
    persist_frontend_releases(&records);
    Ok(())
}

fn mode_label(mode: DeployMode) -> &'static str {
    match mode {
        DeployMode::Full => "直接替换",
        DeployMode::Stage => "仅上传到中转",
        DeployMode::Replace => "从中转替换",
    }
}

fn trim_dir(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
}

fn escape_ps(value: &str) -> String {
    value.replace('\'', "''")
}

fn escape_sh(value: &str) -> String {
    value.replace('\'', "'\\''")
}

fn native_path(os: OsType, path: &str) -> String {
    match os {
        OsType::Windows => path.replace('/', "\\"),
        OsType::Linux => path.replace('\\', "/"),
    }
}

fn pack_work_dir(target: &crate::config::FrontendTarget) -> PathBuf {
    if let Some(dir) = target
        .pack_work_dir
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return PathBuf::from(dir);
    }
    let local_dir = PathBuf::from(&target.local_dir);
    local_dir
        .parent()
        .map(|parent| parent.to_path_buf())
        .unwrap_or(local_dir)
}

fn target_pack_command(target: &crate::config::FrontendTarget) -> Option<String> {
    let command = target.pack_command.as_deref()?.trim();
    if command.is_empty() { None } else { Some(command.to_string()) }
}

fn spawn_pack_command(command: &str, work_dir: &Path) -> Result<tokio::process::Child> {
    if !work_dir.is_dir() {
        bail!("打包工作目录不存在: {}", work_dir.display());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        let mut command_builder = std::process::Command::new("cmd");
        command_builder
            .args(["/C", command])
            .current_dir(work_dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        tokio::process::Command::from(command_builder)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("启动打包命令失败: {}", command))
    }
    #[cfg(not(windows))]
    {
        tokio::process::Command::new("sh")
            .args(["-c", command])
            .current_dir(work_dir)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("启动打包命令失败: {}", command))
    }
}

async fn pipe_pack_output(
    reader: impl tokio::io::AsyncRead + Unpin,
    logger: TaskLogger,
    as_warn: bool,
) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let text = line.trim_end().to_string();
        if text.is_empty() { continue; }
        if as_warn { logger.warn(text); } else { logger.info(text); }
    }
}

async fn run_pack_command(
    command: &str,
    work_dir: &Path,
    logger: &TaskLogger,
    cancel: &CancellationToken,
) -> Result<()> {
    logger.info(format!(
        "执行打包命令：{} （目录 {}）",
        command,
        work_dir.display()
    ));
    let mut child = spawn_pack_command(command, work_dir)?;
    if let Some(stdout) = child.stdout.take() {
        let logger = logger.clone();
        tokio::spawn(async move { pipe_pack_output(stdout, logger, false).await });
    }
    if let Some(stderr) = child.stderr.take() {
        let logger = logger.clone();
        tokio::spawn(async move { pipe_pack_output(stderr, logger, true).await });
    }
    let status = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = child.kill().await;
            bail!("任务已被取消");
        }
        status = child.wait() => status.context("等待打包命令退出失败")?,
    };
    if !status.success() {
        bail!(
            "打包命令失败（退出码 {}）：{}",
            status.code().map(|code| code.to_string()).unwrap_or_else(|| "未知".into()),
            command
        );
    }
    logger.success("打包命令执行成功");
    Ok(())
}

fn parent_dir(path: &str) -> String {
    let normalized = trim_dir(path).replace('\\', "/");
    match normalized.rfind('/') {
        Some(pos) => normalized[..pos].to_string(),
        None => normalized,
    }
}

fn join_native(os: OsType, parent: &str, name: &str) -> String {
    match os {
        OsType::Windows => format!("{}\\{}", native_path(os, parent).trim_end_matches('\\'), name),
        OsType::Linux => format!("{}/{}", native_path(os, parent).trim_end_matches('/'), name),
    }
}

fn rollback_backup_dir(live_dir: &str, suffix: &str) -> String {
    format!("{}.rollback-{}", trim_dir(live_dir), suffix)
}

/// 按服务器系统执行脚本：Windows 用 PowerShell，Linux 用 sh
async fn run_os_script(conn: &SshConnection, script: &str, logger: &TaskLogger) -> Result<()> {
    let mut line_callback = |line: &str| {
        if !line.trim().is_empty() {
            logger.info(format!("  [{}] {}", conn.server.name, line));
        }
    };
    let output = match conn.server.os {
        OsType::Windows => ssh::exec_powershell_script(conn, script, Some(&mut line_callback)).await?,
        OsType::Linux => ssh::exec(conn, &conn.linux_command(script), Some(&mut line_callback)).await?,
    };
    if !output.success() {
        bail!(
            "服务器 {} 执行脚本失败(退出码 {}): {}",
            conn.server.name,
            output.exit_code,
            output.combined().chars().take(2000).collect::<String>()
        );
    }
    Ok(())
}

/// 一段进度区间
struct ProgressSpan {
    start: f64,
    end: f64,
}

impl ProgressSpan {
    fn at(&self, fraction: f64) -> f64 {
        self.start + (self.end - self.start) * fraction.clamp(0.0, 1.0)
    }

    fn slice(&self, from: f64, to: f64) -> ProgressSpan {
        ProgressSpan {
            start: self.at(from),
            end: self.at(to),
        }
    }

    fn width(&self) -> f64 {
        self.end - self.start
    }
}

/// 长时间操作期间持续刷新进度条，并每隔几秒写一条日志，避免界面一直停在 0%
async fn with_heartbeat<T, Fut>(
    logger: &TaskLogger,
    cancel: &CancellationToken,
    span: &ProgressSpan,
    step: &str,
    fut: Fut,
) -> Result<T>
where
    Fut: Future<Output = Result<T>>,
{
    logger.info(format!("▶ {}", step));
    logger.progress(span.start, step.to_string());
    let started = Instant::now();
    tokio::pin!(fut);
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    let mut last_log = Instant::now();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => bail!("任务已被取消"),
            result = &mut fut => return result,
            _ = ticker.tick() => {
                let elapsed = started.elapsed().as_secs();
                let ratio = (elapsed as f64 / 120.0).min(0.9);
                logger.progress(span.at(ratio), format!("{}（已 {} 秒）", step, elapsed));
                if last_log.elapsed().as_secs() >= 4 {
                    logger.info(format!("… {}仍在进行，已 {} 秒，请稍候", step, elapsed));
                    last_log = Instant::now();
                }
            }
        }
    }
}

/// 目标的中转目录：优先用自定义配置，留空时默认 <remote_dir>-staging
fn staging_dir_of(target: &crate::config::FrontendTarget) -> String {
    match &target.staging_dir {
        Some(dir) if !dir.trim().is_empty() => trim_dir(dir.trim()).to_string(),
        _ => format!("{}-staging", trim_dir(&target.remote_dir)),
    }
}

fn same_native_dir(os: OsType, left: &str, right: &str) -> bool {
    let left = native_path(os, trim_dir(left));
    let right = native_path(os, trim_dir(right));
    match os {
        OsType::Windows => left.eq_ignore_ascii_case(&right),
        OsType::Linux => left == right,
    }
}

/// 替换成功后删除中转目录；与线上同一路径时返回空，避免误删
fn staging_cleanup_script(os: OsType, staging: &str, live: &str) -> String {
    if same_native_dir(os, staging, live) { return String::new(); }
    let staging = native_path(os, trim_dir(staging));
    let live = native_path(os, trim_dir(live));
    match os {
        OsType::Windows => format!(
            r#"$ErrorActionPreference = 'Stop'
$staging = [IO.Path]::GetFullPath({staging}).TrimEnd('\') + '\'
$live = [IO.Path]::GetFullPath({live}).TrimEnd('\') + '\'
if (-not (Test-Path -LiteralPath $staging)) {{ Write-Output '中转目录不存在，无需删除'; exit 0 }}
if ($staging -eq [IO.Path]::GetPathRoot($staging) -or
    $staging.StartsWith($live, [StringComparison]::OrdinalIgnoreCase) -or
    $live.StartsWith($staging, [StringComparison]::OrdinalIgnoreCase)) {{
  Write-Output '中转目录与线上目录重叠或为根目录，跳过删除'; exit 0
}}
for ($dir = $staging.TrimEnd('\'); $dir -and $dir -ne [IO.Path]::GetPathRoot($dir).TrimEnd('\'); $dir = [IO.Path]::GetDirectoryName($dir)) {{
  if ((Get-Item -LiteralPath $dir -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {{
    Write-Output '中转路径含目录联接或符号链接，跳过删除'; exit 0
  }}
}}
Remove-Item -LiteralPath $staging -Recurse -Force
Write-Output ('已删除中转目录 ' + $staging)
exit 0"#,
            staging = powershell_path(&staging),
            live = powershell_path(&live),
        ),
        OsType::Linux => format!(
            r#"if [ ! -d '{staging}' ]; then echo '中转目录不存在，无需删除'; exit 0; fi
staging=$(readlink -m -- '{staging}') || exit 1
live=$(readlink -m -- '{live}') || exit 1
if [ "$staging" = / ] || [ "$live" = / ]; then echo '中转或线上目录为根目录，跳过删除'; exit 0; fi
case "$live/" in "$staging/"*) echo '中转目录与线上目录重叠，跳过删除'; exit 0;; esac
case "$staging/" in "$live/"*) echo '中转目录与线上目录重叠，跳过删除'; exit 0;; esac
rm -rf '{staging}' || exit 1
echo '已删除中转目录 {staging}'"#,
            staging = escape_sh(&staging),
            live = escape_sh(&live),
        ),
    }
}

async fn remove_staging_dir(
    conn: &SshConnection,
    staging: &str,
    live: &str,
    logger: &TaskLogger,
) -> Result<()> {
    let script = staging_cleanup_script(conn.server.os, staging, live);
    if script.is_empty() {
        logger.warn("中转目录与线上目录相同，跳过删除中转");
        return Ok(());
    }
    run_os_script(conn, &script, logger).await
}

/// 清理覆盖备份直发使用的独立临时目录和上传包，两者均由当前任务生成。
async fn remove_incoming_files(
    conn: &SshConnection,
    incoming_dir: &str,
    remote_zip: &str,
    logger: &TaskLogger,
) -> Result<()> {
    let os = conn.server.os;
    let incoming = native_path(os, incoming_dir);
    let zip = native_path(os, remote_zip);
    let script = match os {
        OsType::Windows => format!(
            r#"$ErrorActionPreference = 'Stop'
$incoming = {}
$zip = {}
if (Test-Path -LiteralPath $incoming) {{ Remove-Item -LiteralPath $incoming -Recurse -Force }}
if (Test-Path -LiteralPath $zip) {{ Remove-Item -LiteralPath $zip -Force }}"#,
            powershell_path(&incoming),
            powershell_path(&zip),
        ),
        OsType::Linux => format!(
            "rm -rf -- '{}' && rm -f -- '{}'",
            escape_sh(&incoming),
            escape_sh(&zip),
        ),
    };
    run_os_script(conn, &script, logger).await
}

/// 把本地目录打成 zip（前端产物已压缩，用 Stored 加快打包）
fn zip_directory(source_dir: &Path, zip_path: &Path) -> Result<(u64, u64)> {
    use std::io::{Read, Write};
    use zip::write::SimpleFileOptions;

    if !source_dir.is_dir() {
        bail!("本地目录不存在: {}", source_dir.display());
    }
    let zip_file = std::fs::File::create(zip_path)
        .with_context(|| format!("创建压缩包失败: {}", zip_path.display()))?;
    let mut zip_writer = zip::ZipWriter::new(zip_file);
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .large_file(true);

    let mut file_count: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut read_buffer = vec![0u8; 1024 * 1024];

    for entry in walkdir::WalkDir::new(source_dir) {
        let entry = entry?;
        let path = entry.path();
        let relative = path
            .strip_prefix(source_dir)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if relative.is_empty() {
            continue;
        }
        let file_options = options.last_modified_time(zip_local_mtime(path));
        if path.is_dir() {
            zip_writer.add_directory(relative, file_options)?;
            continue;
        }
        zip_writer.start_file(relative, file_options)?;
        let mut source_file = std::fs::File::open(path)?;
        loop {
            let read = source_file.read(&mut read_buffer)?;
            if read == 0 {
                break;
            }
            zip_writer.write_all(&read_buffer[..read])?;
            total_bytes += read as u64;
        }
        file_count += 1;
    }
    zip_writer.finish()?;
    Ok((file_count, total_bytes))
}

/// SFTP 上传单个文件，带进度与一次重试
async fn upload_file(
    conn: &SshConnection,
    local_path: &Path,
    remote_path: &str,
    logger: &TaskLogger,
    progress_base: f64,
    progress_span: f64,
    step_name: &str,
) -> Result<()> {
    let remote_sftp_path = ssh::to_sftp_path(remote_path);
    let mut local_file = tokio::fs::File::open(local_path)
        .await
        .with_context(|| format!("打开本地文件失败: {}", local_path.display()))?;
    let total_bytes = local_file.metadata().await?.len();
    let started = Instant::now();
    let mut last_error = None;
    let chunk_size = ssh::sftp_write_chunk(conn.server.os);
    logger.info(format!(
        "▶ {}（{:.2} MB）",
        step_name,
        total_bytes as f64 / 1024.0 / 1024.0
    ));
    logger.progress(progress_base, format!("{} 0%", step_name));

    for attempt in 0..2 {
        if attempt > 0 {
            logger.info(format!(
                "上传中断，正在重试: {:#}",
                last_error.as_ref().unwrap()
            ));
            local_file
                .seek(std::io::SeekFrom::Start(0))
                .await
                .context("重试上传时重置本地文件指针失败")?;
        }

        let sftp = ssh::open_sftp(conn).await?;
        if let Some(slash_pos) = remote_sftp_path.rfind('/') {
            ssh::sftp_mkdir_all(&sftp, &remote_sftp_path[..slash_pos]).await?;
        }

        match upload_file_once(
            &sftp,
            &mut local_file,
            &remote_sftp_path,
            total_bytes,
            logger,
            progress_base,
            progress_span,
            step_name,
            chunk_size,
        )
        .await
        {
            Ok(()) => {
                last_error = None;
                break;
            }
            Err(error) => last_error = Some(error),
        }
    }
    if let Some(error) = last_error {
        return Err(error);
    }

    let elapsed = started.elapsed().as_secs_f64();
    logger.info(format!(
        "上传完成: {:.2} MB，耗时 {:.1} 秒（{:.2} MB/s）",
        total_bytes as f64 / 1024.0 / 1024.0,
        elapsed,
        total_bytes as f64 / 1024.0 / 1024.0 / elapsed.max(0.001)
    ));
    Ok(())
}

async fn upload_file_once(
    sftp: &russh_sftp::client::SftpSession,
    local_file: &mut tokio::fs::File,
    remote_sftp_path: &str,
    total_bytes: u64,
    logger: &TaskLogger,
    progress_base: f64,
    progress_span: f64,
    step_name: &str,
    chunk_size: usize,
) -> Result<()> {
    let mut remote_file = sftp
        .create(remote_sftp_path.to_string())
        .await
        .with_context(|| format!("创建远端文件失败: {}", remote_sftp_path))?;

    let mut buffer = vec![0u8; chunk_size];
    let mut sent_bytes: u64 = 0;
    let started = Instant::now();
    let mut last_progress = Instant::now();
    let mut last_log = Instant::now();
    let progress_total = total_bytes.max(1);

    loop {
        let read = local_file.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        remote_file.write_all(&buffer[..read]).await.with_context(|| {
            format!(
                "写入远端失败（已上传 {:.2} MB / {:.2} MB）: {}",
                sent_bytes as f64 / 1024.0 / 1024.0,
                total_bytes as f64 / 1024.0 / 1024.0,
                remote_sftp_path
            )
        })?;
        sent_bytes += read as u64;
        let should_progress = last_progress.elapsed().as_millis() > 300;
        let should_log = last_log.elapsed().as_millis() > 1500;
        if should_progress || should_log {
            let fraction = sent_bytes as f64 / progress_total as f64;
            let sent_mb = sent_bytes as f64 / 1024.0 / 1024.0;
            let total_mb = total_bytes as f64 / 1024.0 / 1024.0;
            let speed_mbps = sent_mb / started.elapsed().as_secs_f64().max(0.001);
            let step_text = format!(
                "{} {:.1}%（{:.2}/{:.2} MB，{:.2} MB/s）",
                step_name,
                fraction * 100.0,
                sent_mb,
                total_mb,
                speed_mbps
            );
            if should_progress {
                logger.progress(progress_base + progress_span * fraction, step_text.clone());
                last_progress = Instant::now();
            }
            if should_log {
                logger.info(format!("上传中 {}", step_text));
                last_log = Instant::now();
            }
        }
    }
    remote_file.shutdown().await?;
    if sent_bytes != total_bytes {
        bail!(
            "上传字节数不完整: 已传 {} / {}",
            sent_bytes,
            total_bytes
        );
    }
    Ok(())
}

/// 远端解压 zip 到目标目录；delete_extraneous 时先解到临时目录再整目录替换
async fn extract_zip(
    conn: &SshConnection,
    zip_path: &str,
    dest_dir: &str,
    delete_extraneous: bool,
    logger: &TaskLogger,
) -> Result<()> {
    let zip_path = native_path(conn.server.os, zip_path);
    let dest_dir = native_path(conn.server.os, dest_dir);
    let script = match conn.server.os {
        OsType::Windows => {
            let copy_switch = if delete_extraneous { "/MIR" } else { "/E" };
            format!(
                r#"$ErrorActionPreference = 'Continue'
$zip = {zip}
$dest = {dest}
$extract = if ({delete}) {{ $dest + '.extract-tmp' }} else {{ $dest }}
if (-not (Test-Path -LiteralPath $zip)) {{ Write-Output '压缩包不存在'; exit 4 }}
try {{
  if ($extract -ne $dest -and (Test-Path -LiteralPath $extract)) {{ Remove-Item -LiteralPath $extract -Recurse -Force -ErrorAction Stop }}
  [IO.Directory]::CreateDirectory($extract) | Out-Null
}} catch {{ Write-Output $_; exit 6 }}
Write-Output '开始解压压缩包（文件较多时需要一些时间）…'
$tar = Get-Command tar -ErrorAction SilentlyContinue
if ($tar) {{
  & tar -xf $zip -C $extract
  if ($LASTEXITCODE -ne 0) {{ Write-Output 'tar 解压失败'; exit 6 }}
}} else {{
  try {{ Expand-Archive -LiteralPath $zip -DestinationPath $extract -Force -ErrorAction Stop }}
  catch {{ Write-Output $_; exit 6 }}
}}
Write-Output '压缩包已解压'
if ({delete}) {{
  Write-Output '正在同步到线上目录…'
  if (-not (Test-Path -LiteralPath $dest)) {{ New-Item -ItemType Directory -Path $dest -Force | Out-Null }}
  robocopy $extract $dest {copy_switch} /R:2 /W:2 /NP /NFL /NDL | Out-Null
  if ($LASTEXITCODE -ge 8) {{ Write-Output '同步到目标目录失败'; exit 3 }}
  Remove-Item -LiteralPath $extract -Recurse -Force -ErrorAction SilentlyContinue
  Write-Output '线上目录已更新'
}}
Remove-Item -LiteralPath $zip -Force -ErrorAction SilentlyContinue
Write-Output '解压覆盖完成'
exit 0"#,
                zip = powershell_path(&zip_path),
                dest = powershell_path(&dest_dir),
                delete = if delete_extraneous { "$true" } else { "$false" },
                copy_switch = copy_switch,
            )
        }
        OsType::Linux => {
            let dest = escape_sh(&dest_dir);
            let zip = escape_sh(&zip_path);
            if delete_extraneous {
                format!(
                    r#"zip='{zip}'
dest='{dest}'
extract="${{dest}}.extract-tmp"
if [ ! -f "$zip" ]; then echo '压缩包不存在'; exit 4; fi
echo '开始解压压缩包（文件较多时需要一些时间）…'
rm -rf "$extract"
mkdir -p "$extract"
if command -v unzip >/dev/null 2>&1; then
  unzip -o -q "$zip" -d "$extract" || exit 6
elif command -v python3 >/dev/null 2>&1; then
  python3 -c "import zipfile,sys; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])" "$zip" "$extract" || exit 6
elif command -v python >/dev/null 2>&1; then
  python -c "import zipfile,sys; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])" "$zip" "$extract" || exit 6
else
  echo '无法解压：请安装 unzip 或 python3'
  exit 6
fi
echo '压缩包已解压，正在写入线上目录…'
if command -v rsync >/dev/null 2>&1; then
  mkdir -p "$dest"
  rsync -a --delete "$extract"/ "$dest"/ || exit 3
  rm -rf "$extract"
else
  rm -rf "$dest"
  mv "$extract" "$dest" || exit 3
fi
rm -f "$zip"
echo '解压覆盖完成'"#,
                    zip = zip,
                    dest = dest,
                )
            } else {
                format!(
                    r#"zip='{zip}'
dest='{dest}'
if [ ! -f "$zip" ]; then echo '压缩包不存在'; exit 4; fi
echo '开始解压压缩包到线上目录（文件较多时需要一些时间）…'
mkdir -p "$dest" || exit 6
if command -v unzip >/dev/null 2>&1; then
  unzip -o -q "$zip" -d "$dest" || exit 6
elif command -v python3 >/dev/null 2>&1; then
  python3 -c "import zipfile,sys; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])" "$zip" "$dest" || exit 6
elif command -v python >/dev/null 2>&1; then
  python -c "import zipfile,sys; zipfile.ZipFile(sys.argv[1]).extractall(sys.argv[2])" "$zip" "$dest" || exit 6
else
  echo '无法解压：请安装 unzip 或 python3'
  exit 6
fi
rm -f "$zip"
echo '解压覆盖完成'"#,
                    zip = zip,
                    dest = dest,
                )
            }
        }
    };
    run_os_script(conn, &script, logger).await
}

/// 发布前把线上目录复制为独立快照（每次发布一份，供回滚）
async fn snapshot_backup(
    conn: &SshConnection,
    live_dir: &str,
    backup_dir: &str,
    logger: &TaskLogger,
) -> Result<()> {
    let live = native_path(conn.server.os, trim_dir(live_dir));
    let backup = native_path(conn.server.os, trim_dir(backup_dir));
    let script = match conn.server.os {
        OsType::Windows => format!(
            r#"$ErrorActionPreference = 'Continue'
if (-not (Test-Path -LiteralPath '{live}')) {{ Write-Output '线上目录不存在，跳过备份'; exit 0 }}
Write-Output '开始备份线上目录（文件较多时需要几分钟）…'
if (Test-Path -LiteralPath '{backup}') {{ Remove-Item -LiteralPath '{backup}' -Recurse -Force }}
robocopy '{live}' '{backup}' /E /R:2 /W:3 /NP /NFL /NDL | Out-Null
if ($LASTEXITCODE -ge 8) {{ Write-Output '备份失败'; exit 2 }}
Write-Output ('备份完成 -> {backup}')
exit 0"#,
            live = escape_ps(&live),
            backup = escape_ps(&backup),
        ),
        OsType::Linux => format!(
            r#"if [ ! -d '{live}' ]; then echo '线上目录不存在，跳过备份'; exit 0; fi
echo '开始备份线上目录（文件较多时需要几分钟）…'
rm -rf '{backup}'
cp -a '{live}' '{backup}' && echo '备份完成 -> {backup}'"#,
            live = escape_sh(&live),
            backup = escape_sh(&backup),
        ),
    };
    run_os_script(conn, &script, logger).await
}

/// 根据备份范围创建快照；覆盖备份只读取 source_dir 中将写入的同路径文件。
async fn backup_for_release(
    conn: &SshConnection,
    source_dir: &str,
    live_dir: &str,
    backup_dir: &str,
    mode: BackupMode,
    logger: &TaskLogger,
) -> Result<()> {
    match mode {
        BackupMode::Full => snapshot_backup(conn, live_dir, backup_dir, logger).await,
        BackupMode::Overwritten => {
            let os = conn.server.os;
            let script = overwritten_backup_script(
                os,
                &native_path(os, trim_dir(source_dir)),
                &native_path(os, trim_dir(live_dir)),
                &native_path(os, trim_dir(backup_dir)),
            );
            run_os_script(conn, &script, logger).await
        }
    }
}

/// 根据记录恢复备份；部分备份只恢复已备份文件，不删除其他线上文件。
async fn restore_release_backup(
    conn: &SshConnection,
    backup_dir: &str,
    live_dir: &str,
    mode: BackupMode,
    logger: &TaskLogger,
) -> Result<()> {
    match mode {
        BackupMode::Full => restore_from_backup(conn, backup_dir, live_dir, logger).await,
        BackupMode::Overwritten => {
            let os = conn.server.os;
            let script = overwritten_restore_script(
                os,
                &native_path(os, trim_dir(backup_dir)),
                &native_path(os, trim_dir(live_dir)),
            );
            run_os_script(conn, &script, logger).await
        }
    }
}

/// 把备份目录恢复到线上
async fn restore_from_backup(
    conn: &SshConnection,
    backup_dir: &str,
    live_dir: &str,
    logger: &TaskLogger,
) -> Result<()> {
    let live = native_path(conn.server.os, trim_dir(live_dir));
    let backup = native_path(conn.server.os, trim_dir(backup_dir));
    let script = match conn.server.os {
        OsType::Windows => format!(
            r#"$ErrorActionPreference = 'Continue'
if (-not (Test-Path -LiteralPath '{backup}')) {{ Write-Output '备份目录不存在: {backup}'; exit 4 }}
Write-Output '开始从备份恢复线上目录…'
if (-not (Test-Path -LiteralPath '{live}')) {{ New-Item -ItemType Directory -Path '{live}' -Force | Out-Null }}
robocopy '{backup}' '{live}' /MIR /R:5 /W:2 /NP /NFL /NDL | Out-Null
if ($LASTEXITCODE -ge 8) {{ Write-Output '恢复失败'; exit 3 }}
Write-Output '已从备份恢复到 {live}'
exit 0"#,
            backup = escape_ps(&backup),
            live = escape_ps(&live),
        ),
        OsType::Linux => format!(
            r#"if [ ! -d '{backup}' ]; then echo '备份目录不存在: {backup}'; exit 4; fi
echo '开始从备份恢复线上目录…'
mkdir -p '{live}'
if command -v rsync >/dev/null 2>&1; then
  rsync -a --delete '{backup}/' '{live}/' && echo '已从备份恢复到 {live}'
else
  rm -rf '{live}'
  cp -a '{backup}' '{live}' && echo '已从备份恢复到 {live}'
fi"#,
            backup = escape_sh(&backup),
            live = escape_sh(&live),
        ),
    };
    run_os_script(conn, &script, logger).await
}

/// 服务器端把中转目录内容替换到正式目录
async fn replace_from_staging(
    conn: &SshConnection,
    staging: &str,
    live: &str,
    delete_extraneous: bool,
    allow_copy_fallback: bool,
    logger: &TaskLogger,
) -> Result<()> {
    let staging = native_path(conn.server.os, trim_dir(staging));
    let live = native_path(conn.server.os, trim_dir(live));
    let script = match conn.server.os {
        OsType::Windows => {
            let copy_switch = if delete_extraneous { "/MIR" } else { "/E" };
            let extra_hint = if delete_extraneous { "（含删除多余文件）" } else { "" };
            format!(
                r#"$ErrorActionPreference = 'Continue'
$stagingDir = {staging}
$liveDir = {live}
if (-not (Test-Path -LiteralPath $stagingDir -PathType Container)) {{ Write-Output ('中转目录不存在: ' + $stagingDir); exit 4 }}
Write-Output '开始把中转目录同步到线上…'
robocopy $stagingDir $liveDir {copy_switch} /R:5 /W:2 /NP /NFL /NDL | Out-Null
if ($LASTEXITCODE -ge 8) {{ Write-Output '替换失败'; exit 3 }}
Write-Output ('已同步中转内容到 ' + $liveDir + '{extra_hint}')
exit 0"#,
                staging = powershell_path(&staging),
                live = powershell_path(&live),
                copy_switch = copy_switch,
                extra_hint = extra_hint,
            )
        }
        OsType::Linux => {
            if delete_extraneous && allow_copy_fallback {
                format!(
                    r#"if [ ! -d '{staging}' ]; then echo '临时产物目录不存在'; exit 4; fi
if command -v rsync >/dev/null 2>&1; then
  mkdir -p '{live}' || exit 3
  rsync -a --delete '{staging}/' '{live}/' || exit 3
else
  rm -rf '{live}' || exit 3
  mv '{staging}' '{live}' || exit 3
fi
echo '已同步产物内容到线上（含删除多余文件）'"#,
                    staging = escape_sh(&staging),
                    live = escape_sh(&live),
                )
            } else if delete_extraneous {
                format!(
                    r#"if [ ! -d '{staging}' ]; then echo '中转目录不存在: {staging}'; exit 4; fi
echo '开始把中转目录同步到线上…'
if ! command -v rsync >/dev/null 2>&1; then echo '服务器未安装 rsync，无法执行“删除多余文件”的替换，请安装 rsync 或关闭该选项'; exit 5; fi
mkdir -p '{live}'
rsync -a --delete '{staging}/' '{live}/' && echo '已同步中转内容到 {live}（含删除多余文件）'"#,
                    staging = escape_sh(&staging),
                    live = escape_sh(&live),
                )
            } else {
                format!(
                    r#"if [ ! -d '{staging}' ]; then echo '中转目录不存在: {staging}'; exit 4; fi
echo '开始把中转目录复制到线上…'
mkdir -p '{live}'
cp -af '{staging}/.' '{live}/' && echo '已复制中转内容到 {live}'"#,
                    staging = escape_sh(&staging),
                    live = escape_sh(&live),
                )
            }
        }
    };
    run_os_script(conn, &script, logger).await
}

struct TempZip(PathBuf);

impl Drop for TempZip {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 前端部署：支持直接替换 / 仅上传中转 / 从中转替换
pub async fn run_frontend_deploy(
    config: AppConfig,
    target_ids: Vec<String>,
    options: FrontendDeployOptions,
    logger: TaskLogger,
    cancel: CancellationToken,
) -> Result<()> {
    let targets: Vec<_> = config
        .frontend_targets
        .iter()
        .filter(|target| target_ids.contains(&target.id))
        .cloned()
        .collect();
    if targets.is_empty() {
        bail!("未选择任何前端部署目标");
    }

    let mode_text = mode_label(options.mode);
    let target_id_list: Vec<String> = targets.iter().map(|target| target.id.clone()).collect();
    let target_names: Vec<String> = targets.iter().map(|target| target.name.clone()).collect();
    let mut group_names: Vec<String> = targets
        .iter()
        .map(|target| target.group.clone().unwrap_or_else(|| "未分组".into()))
        .collect();
    group_names.sort();
    group_names.dedup();
    let group_name = group_names.join("、");
    let mut server_names: Vec<String> = Vec::new();
    let mut server_ids: Vec<String> = Vec::new();
    for target in &targets {
        for server_id in &target.server_ids {
            if server_ids.iter().any(|id| id == server_id) {
                continue;
            }
            server_ids.push(server_id.clone());
            if let Ok(server) = config.find_server(server_id) {
                server_names.push(server.name.clone());
            }
        }
    }

    let backup_suffix = if options.mode != DeployMode::Stage && options.backup_sibling {
        let stamp_id = uuid::Uuid::new_v4().to_string().replace('-', "");
        Some(format!(
            "{}-{}",
            chrono::Local::now().format("%Y%m%d%H%M%S"),
            &stamp_id[..8]
        ))
    } else {
        None
    };

    logger.progress(1.0, "开始部署");
    logger.info(format!(
        "开始前端部署 | 方式：{} | 环境：{} | 项目：{} | 服务器：{}",
        mode_text,
        group_name,
        target_names.join("、"),
        server_names.join("、")
    ));
    let partial = backup_suffix.is_some() && options.backup_mode == BackupMode::Overwritten;
    match options.mode {
        DeployMode::Stage => logger.info("步骤：打包本地产物 → 连接服务器 → 上传压缩包 → 解压到中转目录"),
        DeployMode::Full if partial => logger.info("步骤：上传并解压到临时目录 → 备份将覆盖的文件 → 更新线上目录"),
        DeployMode::Replace if partial => logger.info("步骤：按中转产物备份将覆盖的文件 → 从中转目录替换到线上"),
        DeployMode::Full if backup_suffix.is_none() => logger.info("步骤：打包本地产物 → 上传压缩包 → 服务器解压覆盖"),
        DeployMode::Replace if backup_suffix.is_none() => logger.info("步骤：连接服务器 → 从中转目录替换到线上"),
        DeployMode::Full => logger.info("步骤：打包本地产物 → 连接服务器 → 备份线上目录 → 上传压缩包 → 服务器解压覆盖"),
        DeployMode::Replace => logger.info("步骤：连接服务器 → 备份线上目录 → 从中转目录替换到线上"),
    };

    let mut backup_servers = BTreeMap::new();
    let deploy_result = deploy_frontend_targets(
        &config,
        &targets,
        &options,
        backup_suffix.as_deref(),
        &mut backup_servers,
        &logger,
        &cancel,
        mode_text,
    )
    .await;

    save_frontend_release(FrontendReleaseRecord {
        id: uuid::Uuid::new_v4().to_string(),
        created_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        mode: mode_text.to_string(),
        group_name,
        target_ids: target_id_list,
        target_names,
        server_names,
        server_ids,
        backup_suffix: backup_suffix.filter(|_| !partial || !backup_servers.is_empty()),
        backup_mode: options.backup_mode,
        backup_servers,
        status: match (&deploy_result, options.mode) {
            (Ok(()), DeployMode::Stage) => "staged".into(),
            (Ok(()), _) => "success".into(),
            (Err(_), _) => "failed".into(),
        },
        message: match &deploy_result {
            Ok(()) => format!("前端部署完成（{}）", mode_text),
            Err(error) => error.to_string().chars().take(500).collect(),
        },
    });
    deploy_result
}

/// 依次发布每个目标，仅在部分备份落盘后、覆盖前把该主机加入 backup_servers。
#[allow(clippy::too_many_arguments)]
async fn deploy_frontend_targets(
    config: &AppConfig,
    targets: &[crate::config::FrontendTarget],
    options: &FrontendDeployOptions,
    backup_suffix: Option<&str>,
    backup_servers: &mut BTreeMap<String, Vec<String>>,
    logger: &TaskLogger,
    cancel: &CancellationToken,
    mode_text: &str,
) -> Result<()> {
    let server_count: usize = targets
        .iter()
        .map(|target| target.server_ids.len())
        .sum::<usize>()
        .max(1);
    let pack_count = if options.mode == DeployMode::Replace {
        0
    } else {
        targets.len()
    };
    let has_pack_command = pack_count > 0
        && targets.iter().any(|target| target_pack_command(target).is_some());
    let pack_share = if pack_count == 0 {
        0.0
    } else if has_pack_command {
        24.0
    } else {
        8.0
    };
    let pack_each = if pack_count > 0 {
        pack_share / pack_count as f64
    } else {
        0.0
    };
    let per_server = (100.0 - pack_share) / server_count as f64;
    let mut packed_done = 0usize;
    let mut finished_servers = 0usize;
    let mut ran_pack_commands = std::collections::HashSet::<String>::new();

    for target in targets {
        if cancel.is_cancelled() {
            bail!("任务已被取消");
        }
        logger.info(format!("======== 项目：{} ========", target.name));

        let packed_zip = if options.mode == DeployMode::Replace {
            None
        } else {
            let pack_span = ProgressSpan {
                start: packed_done as f64 * pack_each,
                end: (packed_done as f64 + 1.0) * pack_each,
            };
            if let Some(command) = target_pack_command(target) {
                let work_dir = pack_work_dir(target);
                let command_key = format!("{}||{}", work_dir.to_string_lossy(), command);
                if ran_pack_commands.insert(command_key) {
                    with_heartbeat(
                        logger,
                        cancel,
                        &pack_span,
                        &format!("[{}] 执行打包命令 {}", target.name, command),
                        run_pack_command(&command, &work_dir, logger, cancel),
                    )
                    .await?;
                } else {
                    logger.info(format!("[{}] 打包命令已执行过，跳过", target.name));
                }
            }
            let archive_id = uuid::Uuid::new_v4().to_string();
            let local_zip = std::env::temp_dir().join(format!("shhd-fe-{}.zip", archive_id));
            let source_dir = PathBuf::from(&target.local_dir);
            let zip_path = local_zip.clone();
            let (file_count, total_bytes) = with_heartbeat(
                logger,
                cancel,
                &pack_span,
                &format!("[{}] 打包本地产物 {}", target.name, target.local_dir),
                async {
                    let packed = tokio::task::spawn_blocking(move || zip_directory(&source_dir, &zip_path))
                        .await
                        .context("打包任务异常")??;
                    Ok(packed)
                },
            )
            .await?;
            let zip_size = tokio::fs::metadata(&local_zip).await?.len();
            logger.info(format!(
                "打包完成：{} 个文件，原始 {:.2} MB，压缩包 {:.2} MB",
                file_count,
                total_bytes as f64 / 1024.0 / 1024.0,
                zip_size as f64 / 1024.0 / 1024.0
            ));
            packed_done += 1;
            Some((TempZip(local_zip), archive_id))
        };

        let staging_dir = staging_dir_of(target);

        for server_id in &target.server_ids {
            if cancel.is_cancelled() {
                bail!("任务已被取消");
            }
            let server = config.find_server(server_id)?.clone();
            let os_label = match server.os {
                OsType::Windows => "Windows",
                OsType::Linux => "Linux",
            };
            let server_span = ProgressSpan {
                start: pack_share + finished_servers as f64 * per_server,
                end: pack_share + (finished_servers as f64 + 1.0) * per_server,
            };
            let label = format!("{} → {}", target.name, server.name);
            let conn = with_heartbeat(
                logger,
                cancel,
                &server_span.slice(0.0, 0.08),
                &format!("[{}] 连接服务器（{}）", label, os_label),
                async { ssh::connect(config, server_id).await },
            )
            .await?;
            logger.info(format!("已连接 {}", server.name));

            match options.mode {
                DeployMode::Stage => {
                    let (temp_zip, archive_id) = packed_zip.as_ref().expect("stage 需要打包");
                    let remote_zip = join_native(
                        conn.server.os,
                        &parent_dir(&staging_dir),
                        &format!(".shhd-fe-{}.zip", archive_id),
                    );
                    let upload_span = server_span.slice(0.08, 0.72);
                    upload_file(
                        &conn,
                        &temp_zip.0,
                        &remote_zip,
                        logger,
                        upload_span.start,
                        upload_span.width(),
                        &format!("[{}] 上传压缩包到中转", label),
                    )
                    .await?;
                    with_heartbeat(
                        logger,
                        cancel,
                        &server_span.slice(0.72, 1.0),
                        &format!("[{}] 解压到中转目录 {}", label, staging_dir),
                        extract_zip(&conn, &remote_zip, &staging_dir, true, logger),
                    )
                    .await?;
                    logger.success(format!("{} 中转完成", label));
                }
                DeployMode::Full if backup_suffix.is_some() && options.backup_mode == BackupMode::Overwritten => {
                    // 唯一相邻临时目录承载新产物，不能使用线上或共享中转目录作为清理目标。
                    let (temp_zip, archive_id) = packed_zip.as_ref().expect("full 需要打包");
                    let incoming_dir = format!(
                        "{}.incoming-{}",
                        trim_dir(&target.remote_dir),
                        uuid::Uuid::new_v4().simple(),
                    );
                    let remote_zip = join_native(
                        conn.server.os,
                        &parent_dir(&target.remote_dir),
                        &format!(".shhd-fe-{}.zip", archive_id),
                    );
                    let suffix = backup_suffix.expect("覆盖备份已有后缀");
                    let result = async {
                        let upload_span = server_span.slice(0.08, 0.60);
                        upload_file(
                            &conn, &temp_zip.0, &remote_zip, logger, upload_span.start,
                            upload_span.width(), &format!("[{}] 上传压缩包", label),
                        ).await?;
                        with_heartbeat(
                            logger, cancel, &server_span.slice(0.60, 0.72),
                            &format!("[{}] 解压待发布产物", label),
                            extract_zip(&conn, &remote_zip, &incoming_dir, false, logger),
                        ).await?;
                        with_heartbeat(
                            logger, cancel, &server_span.slice(0.72, 0.84),
                            &format!("[{}] 备份将被覆盖的文件", label),
                            backup_for_release(
                                &conn, &incoming_dir, &target.remote_dir,
                                &rollback_backup_dir(&target.remote_dir, suffix),
                                options.backup_mode, logger,
                            ),
                        ).await?;
                        backup_servers.entry(target.id.clone()).or_default().push(server_id.clone());
                        with_heartbeat(
                            logger, cancel, &server_span.slice(0.84, 0.96),
                            &format!("[{}] 更新线上目录", label),
                            replace_from_staging(
                                &conn, &incoming_dir, &target.remote_dir,
                                target.delete_extraneous, true, logger,
                            ),
                        ).await
                    }.await;
                    if !cancel.is_cancelled() {
                        if let Err(error) = remove_incoming_files(&conn, &incoming_dir, &remote_zip, logger).await {
                            logger.warn(format!("{} 清理临时产物失败: {:#}", label, error));
                        }
                    }
                    result?;
                    if let Err(error) = remove_staging_dir(&conn, &staging_dir, &target.remote_dir, logger).await {
                        logger.warn(format!("{} 已更新，但删除中转目录失败: {:#}", label, error));
                    }
                    logger.success(format!("{} 部署完成", label));
                }
                DeployMode::Full => {
                    if let Some(suffix) = backup_suffix {
                        with_heartbeat(
                            logger,
                            cancel,
                            &server_span.slice(0.08, 0.32),
                            &format!("[{}] 备份线上目录（用于回滚）", label),
                            snapshot_backup(
                                &conn,
                                &target.remote_dir,
                                &rollback_backup_dir(&target.remote_dir, suffix),
                                logger,
                            ),
                        )
                        .await?;
                    }
                    let (temp_zip, archive_id) = packed_zip.as_ref().expect("full 需要打包");
                    let remote_zip = join_native(
                        conn.server.os,
                        &parent_dir(&target.remote_dir),
                        &format!(".shhd-fe-{}.zip", archive_id),
                    );
                    let upload_from = if backup_suffix.is_some() { 0.32 } else { 0.08 };
                    let upload_span = server_span.slice(upload_from, 0.72);
                    upload_file(
                        &conn,
                        &temp_zip.0,
                        &remote_zip,
                        logger,
                        upload_span.start,
                        upload_span.width(),
                        &format!("[{}] 上传压缩包", label),
                    )
                    .await?;
                    with_heartbeat(
                        logger,
                        cancel,
                        &server_span.slice(0.72, 0.96),
                        &format!("[{}] 服务器解压并覆盖线上目录", label),
                        extract_zip(
                            &conn,
                            &remote_zip,
                            &target.remote_dir,
                            target.delete_extraneous,
                            logger,
                        ),
                    )
                    .await?;
                    if let Err(error) = remove_staging_dir(&conn, &staging_dir, &target.remote_dir, logger).await {
                        logger.warn(format!("{} 线上已更新，但删除中转目录失败: {:#}", label, error));
                    }
                    logger.success(format!("{} 部署完成", label));
                }
                DeployMode::Replace => {
                    if let Some(suffix) = backup_suffix {
                        with_heartbeat(
                            logger,
                            cancel,
                            &server_span.slice(0.08, 0.40),
                            &format!("[{}] 备份线上目录（用于回滚）", label),
                            backup_for_release(
                                &conn,
                                &staging_dir,
                                &target.remote_dir,
                                &rollback_backup_dir(&target.remote_dir, suffix),
                                options.backup_mode,
                                logger,
                            ),
                        )
                        .await?;
                        if options.backup_mode == BackupMode::Overwritten {
                            backup_servers.entry(target.id.clone()).or_default().push(server_id.clone());
                        }
                    }
                    let replace_from = if backup_suffix.is_some() { 0.40 } else { 0.08 };
                    with_heartbeat(
                        logger,
                        cancel,
                        &server_span.slice(replace_from, 0.92),
                        &format!("[{}] 从中转目录替换到线上", label),
                        replace_from_staging(
                            &conn,
                            &staging_dir,
                            &target.remote_dir,
                            target.delete_extraneous,
                            false,
                            logger,
                        ),
                    )
                    .await?;
                    if let Err(error) = remove_staging_dir(&conn, &staging_dir, &target.remote_dir, logger).await {
                        logger.warn(format!("{} 已从中转替换，但删除中转目录失败: {:#}", label, error));
                    }
                    logger.success(format!("{} 已从中转替换", label));
                }
            }
            finished_servers += 1;
            logger.progress(
                pack_share + finished_servers as f64 * per_server,
                format!("{} 本机完成", label),
            );
        }
    }

    logger.progress(100.0, "全部完成");
    logger.success(format!("前端部署完成（{}）", mode_text));
    Ok(())
}

/// 从当前配置中取出本次发布允许恢复的项目和服务器。
fn rollback_targets(config: &AppConfig, record: &FrontendReleaseRecord) -> Vec<crate::config::FrontendTarget> {
    config.frontend_targets.iter()
        .filter(|target| record.target_ids.contains(&target.id))
        .cloned()
        .filter_map(|mut target| {
            if record.backup_mode == BackupMode::Overwritten {
                let servers = record.backup_servers.get(&target.id)?;
                target.server_ids.retain(|id| servers.contains(id));
                if target.server_ids.is_empty() {
                    return None;
                }
            }
            Some(target)
        })
        .collect()
}

/// 回滚：把线上目录恢复为该次发布前的快照
pub async fn run_frontend_rollback(
    config: AppConfig,
    release_id: String,
    logger: TaskLogger,
    cancel: CancellationToken,
) -> Result<()> {
    let record = load_frontend_releases()
        .into_iter()
        .find(|item| item.id == release_id)
        .context("找不到该前端发布记录")?;
    if record.status != "success" && record.status != "failed" {
        bail!("只有带备份的成功或失败发布才能回滚（当前状态: {}）", record.status);
    }
    let suffix = record
        .backup_suffix
        .as_deref()
        .filter(|value| !value.is_empty())
        .context("该记录没有发布前备份，无法回滚（请勾选「替换前备份」后再发布）")?;

    let targets = rollback_targets(&config, &record);
    if targets.is_empty() {
        bail!("当前配置中找不到带备份的项目和服务器，无法回滚");
    }

    logger.progress(1.0, "开始回滚");
    logger.warn(format!(
        "开始回滚 {}（{}）到发布前备份",
        record.target_names.join("、"),
        record.group_name
    ));
    logger.info(match record.backup_mode {
        BackupMode::Full => "步骤：连接服务器 → 用发布前快照覆盖线上目录",
        BackupMode::Overwritten => "仅还原本次覆盖的文件，保留线上其他文件",
    });

    let total_steps = targets
        .iter()
        .map(|target| target.server_ids.len())
        .sum::<usize>()
        .max(1);
    let mut finished_steps = 0usize;

    for target in &targets {
        for server_id in &target.server_ids {
            if cancel.is_cancelled() {
                bail!("任务已被取消");
            }
            let server = config.find_server(server_id)?.clone();
            let os_label = match server.os {
                OsType::Windows => "Windows",
                OsType::Linux => "Linux",
            };
            let span = ProgressSpan {
                start: (finished_steps as f64 / total_steps as f64) * 100.0,
                end: ((finished_steps as f64 + 1.0) / total_steps as f64) * 100.0,
            };
            let label = format!("{} → {}", target.name, server.name);
            let conn = with_heartbeat(
                &logger,
                &cancel,
                &span.slice(0.0, 0.12),
                &format!("[{}] 连接服务器（{}）", label, os_label),
                async { ssh::connect(&config, server_id).await },
            )
            .await?;
            with_heartbeat(
                &logger,
                &cancel,
                &span.slice(0.12, 1.0),
                &format!("[{}] 从备份恢复线上目录", label),
                restore_release_backup(
                    &conn,
                    &rollback_backup_dir(&target.remote_dir, suffix),
                    &target.remote_dir,
                    record.backup_mode,
                    &logger,
                ),
            )
            .await?;
            logger.success(format!("{} 已恢复", label));
            finished_steps += 1;
        }
    }

    logger.progress(100.0, "完成");
    record_frontend_rollback(&record);
    logger.success("前端回滚完成");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{powershell_path, staging_cleanup_script, OsType};

    /// 失败发布只恢复成功备份过的项目和主机。旧版完整快照继续按原规则处理。
    #[test]
    fn rollback_skips_unbacked_servers_after_partial_deploy() {
        let mut config = super::AppConfig::default();
        for id in ["alpha", "beta"] {
            config.frontend_targets.push(serde_json::from_value(serde_json::json!({
                "id": id, "name": id, "serverIds": ["first", "second"],
                "localDir": "dist", "remoteDir": format!("/srv/{id}"),
            })).unwrap());
        }
        let mut json = serde_json::json!({
            "id": "release", "createdAt": "2026-12-29", "mode": "full", "groupName": "test",
            "targetIds": ["alpha","beta"], "targetNames": ["alpha","beta"], "serverNames": [],
            "status": "failed", "message": "", "backupSuffix": "test",
        });
        let legacy: super::FrontendReleaseRecord = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(legacy.backup_mode, super::BackupMode::Full);
        assert_eq!(super::rollback_targets(&config, &legacy).len(), 2);
        json["backupMode"] = serde_json::json!("overwritten");
        json["backupServers"] = serde_json::json!({"alpha": ["first"]});
        let partial = serde_json::from_value(json).unwrap();
        let selected = super::rollback_targets(&config, &partial);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id, "alpha");
        assert_eq!(selected[0].server_ids, ["first"]);
    }

    #[test]
    fn windows_cleanup_deletes_staging_dir() {
        let script = staging_cleanup_script(
            OsType::Windows,
            r"D:\www\app-staging",
            r"D:\www\app",
        );
        assert!(script.contains(&format!("$staging = [IO.Path]::GetFullPath({})", powershell_path(r"D:\www\app-staging"))));
        assert!(script.contains("Remove-Item -LiteralPath $staging"));
        assert!(script.contains("已删除中转目录"));
        assert!(!script.contains("Remove-Item -LiteralPath $live"));
    }

    #[test]
    fn linux_cleanup_deletes_staging_dir() {
        let script = staging_cleanup_script(OsType::Linux, "/var/www/app-staging", "/var/www/app");
        assert!(script.contains("rm -rf '/var/www/app-staging'"));
        assert!(script.contains("已删除中转目录"));
        assert!(!script.contains("rm -rf '/var/www/app'"));
    }

    #[test]
    fn skip_cleanup_when_staging_is_live() {
        assert!(staging_cleanup_script(OsType::Windows, r"D:\www\app", r"D:\www\app\").is_empty());
        assert!(staging_cleanup_script(OsType::Linux, "/var/www/app/", "/var/www/app").is_empty());
    }
}
