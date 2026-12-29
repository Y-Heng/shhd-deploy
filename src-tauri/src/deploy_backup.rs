//! 部署备份范围及按文件备份、恢复所用的远端脚本。

use crate::{config::OsType, ssh::sh_single_quote};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};

/// 部署替换前的备份范围，旧请求和旧发布记录默认使用全量备份。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum BackupMode {
    /// 备份整个线上目录。
    #[default]
    Full,
    /// 备份发布产物中有同相对路径的线上文件。
    Overwritten,
}

/// 生成备份片段，从线上目录 `live_dir` 按产物 `source_dir` 选择已有文件，保存到独立的
/// `backup_dir`。没有匹配文件时保留空快照，失败时终止部署脚本。
pub(crate) fn overwritten_backup_script(
    os: OsType,
    source_dir: &str,
    live_dir: &str,
    backup_dir: &str,
) -> String {
    overwritten_script(os, "backup", source_dir, live_dir, backup_dir)
}

/// 生成恢复片段，把 `backup_dir` 中的文件按相对路径恢复到 `live_dir`，保留其它文件。
/// 备份丢失或恢复失败时停止脚本，空备份不修改线上目录。
pub(crate) fn overwritten_restore_script(os: OsType, backup_dir: &str, live_dir: &str) -> String {
    overwritten_script(os, "restore", backup_dir, live_dir, backup_dir)
}

/// 生成不会触发 PowerShell 引号或变量语法的路径表达式，包括含智能引号的路径。
pub(crate) fn powershell_path(path: &str) -> String {
    format!(
        "([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}')))",
        STANDARD.encode(path)
    )
}

/// 为各系统绑定目录参数。Linux 子进程由 `-e` 处理文件操作失败，Windows 片段抛出终止错误。
fn overwritten_script(os: OsType, action: &str, source: &str, live: &str, backup: &str) -> String {
    match os {
        OsType::Linux => format!(
            "sh -ec {} sh {action} {} {} {} || exit $?",
            sh_single_quote(LINUX_OVERWRITTEN_SCRIPT),
            sh_single_quote(source),
            sh_single_quote(live),
            sh_single_quote(backup),
        ),
        OsType::Windows => format!(
            "& {{\n$ErrorActionPreference = 'Stop'\n$backupAction = '{action}'\n$source = {}\n$live = {}\n$backup = {}\n{WINDOWS_OVERWRITTEN_SCRIPT}\n}}",
            powershell_path(source),
            powershell_path(live),
            powershell_path(backup),
        ),
    }
}

// 只递归真实目录。逐文件原子恢复，避免目标硬链接导致未选中的路径被连带修改。
const LINUX_OVERWRITTEN_SCRIPT: &str = r#"
action=$1
source_root=$(readlink -m -- "$2")
live_root=$(readlink -m -- "$3")
backup_root=$(readlink -m -- "$4")

fail() { printf '%s\n' "$*" >&2; exit 2; }
overlap() {
  case "$1/" in "$2/"*) return 0;; esac
  case "$2/" in "$1/"*) return 0;; esac
  return 1
}

[ -d "$source_root" ] || fail "产物或备份目录不存在: $source_root"
[ "$source_root" != / ] && [ "$live_root" != / ] && [ "$backup_root" != / ] || fail '备份路径不能使用文件系统根目录'
if overlap "$live_root" "$source_root" || overlap "$live_root" "$backup_root"; then
  fail '线上目录与产物或备份目录重叠'
fi
if [ -L "$3" ] || { [ -e "$live_root" ] && [ ! -d "$live_root" ]; }; then
  fail "线上路径不是普通目录: $3"
fi
if [ "$action" = backup ]; then
  if overlap "$source_root" "$backup_root" || [ -L "$4" ]; then
    fail '备份目录与产物重叠或为符号链接'
  fi
  [ ! -e "$backup_root" ] || fail "备份目录已存在: $backup_root"
  snapshot_root=$backup_root
  mkdir -p -- "${backup_root%/*}"
  backup_root=$(mktemp -d -- "$snapshot_root.partial.XXXXXXXX")
  trap 'rm -rf -- "$backup_root"' EXIT
elif [ -L "$2" ]; then
  fail "备份路径为符号链接: $2"
fi

walk_files() (
  if [ ! -r "$source_root/$1" ] || [ ! -x "$source_root/$1" ]; then
    fail "无法读取产物或备份目录: $source_root/$1"
  fi
  if [ -d "$live_root/$1" ] && { [ ! -r "$live_root/$1" ] || [ ! -x "$live_root/$1" ]; }; then
    fail "无法读取线上目录: $live_root/$1"
  fi
  for entry in "$source_root/$1"* "$source_root/$1".[!.]* "$source_root/$1"..?*; do
    if [ ! -e "$entry" ] && [ ! -L "$entry" ]; then continue; fi
    relative=${entry#"$source_root"/}
    live_file=$live_root/$relative
    if [ -L "$entry" ] || [ -L "$live_file" ]; then
      fail "文件路径含符号链接: $relative"
    elif [ -d "$entry" ]; then
      if [ -e "$live_file" ] && [ ! -d "$live_file" ]; then
        fail "线上文件与产物或备份目录冲突: $relative"
      fi
      walk_files "$relative/"
    elif [ -f "$entry" ]; then
      if [ -e "$live_file" ] && [ ! -f "$live_file" ]; then
        fail "线上目录或特殊文件与产物或备份文件冲突: $relative"
      fi
      if [ "$action" = restore ]; then
        mkdir -p -- "${live_file%/*}"
        temporary=$(mktemp -- "${live_file%/*}/.shhd-rollback.XXXXXXXX")
        trap 'rm -f -- "$temporary"' EXIT
        cp -a -- "$entry" "$temporary"
        mv -fT -- "$temporary" "$live_file"
        trap - EXIT
      elif [ -f "$live_file" ]; then
        backup_file=$backup_root/$relative
        mkdir -p -- "${backup_file%/*}"
        cp -a -- "$live_file" "$backup_file"
      fi
    else
      fail "产物或备份包含特殊文件: $relative"
    fi
  done
)

walk_files ''
if [ "$action" = backup ]; then
  mv -nT -- "$backup_root" "$snapshot_root"
  [ ! -d "$backup_root" ] || fail "备份目录已存在: $snapshot_root"
  trap - EXIT
  printf '已备份将覆盖的文件 -> %s\n' "$snapshot_root"
else
  printf '已恢复备份中的文件 -> %s\n' "$live_root"
fi
"#;

// 用 LiteralPath 枚举文件，拒绝链接及类型冲突。恢复通过同目录临时文件覆盖单个目标。
const WINDOWS_OVERWRITTEN_SCRIPT: &str = r#"
function Get-BackupItem([string]$Path) {
  try { Get-Item -LiteralPath $Path -Force -ErrorAction Stop }
  catch [System.Management.Automation.ItemNotFoundException] { $null }
}

function Assert-BackupPath([string]$Path) {
  while ($Path) {
    $item = Get-BackupItem $Path
    if ($item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
      throw ('路径含符号链接或目录联接: ' + $Path)
    }
    $Path = [IO.Path]::GetDirectoryName($Path)
  }
}

function Test-BackupOverlap([string]$Left, [string]$Right) {
  $comparison = [StringComparison]::OrdinalIgnoreCase
  return ($Left + '\').StartsWith($Right + '\', $comparison) -or ($Right + '\').StartsWith($Left + '\', $comparison)
}

function Copy-BackupFiles([string]$SourceDir, [string]$LiveDir, [string]$BackupDir) {
  foreach ($entry in Get-ChildItem -LiteralPath $SourceDir -Force) {
    $liveFile = [IO.Path]::Combine($LiveDir, $entry.Name)
    $backupFile = [IO.Path]::Combine($BackupDir, $entry.Name)
    $liveItem = Get-BackupItem $liveFile
    if (($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        ($liveItem -and ($liveItem.Attributes -band [IO.FileAttributes]::ReparsePoint))) {
      throw ('文件路径含符号链接或目录联接: ' + $liveFile)
    }
    if ($liveItem -and ($liveItem.PSIsContainer -ne $entry.PSIsContainer)) {
      throw ('线上路径与产物或备份的文件类型冲突: ' + $liveFile)
    }
    if ($entry.PSIsContainer) {
      Copy-BackupFiles $entry.FullName $liveFile $backupFile
    } elseif ($backupAction -eq 'restore') {
      [IO.Directory]::CreateDirectory($LiveDir) | Out-Null
      $temp = [IO.Path]::Combine($LiveDir, '.shhd-rollback-' + [Guid]::NewGuid().ToString('N'))
      try {
        [IO.File]::Copy($entry.FullName, $temp, $false)
        if ($liveItem) {
          [IO.File]::Replace($temp, $liveFile, [NullString]::Value)
        } else {
          [IO.File]::Move($temp, $liveFile)
        }
      } finally {
        if ([IO.File]::Exists($temp)) { Remove-Item -LiteralPath $temp -Force }
      }
    } elseif ($liveItem) {
      [IO.Directory]::CreateDirectory($BackupDir) | Out-Null
      [IO.File]::Copy($liveFile, $backupFile, $false)
    }
  }
}

$source = [IO.Path]::GetFullPath($source)
$live = [IO.Path]::GetFullPath($live)
$backup = [IO.Path]::GetFullPath($backup)
foreach ($path in @($source, $live, $backup)) {
  if ($path -eq [IO.Path]::GetPathRoot($path)) { throw '备份路径不能使用文件系统根目录' }
  Assert-BackupPath $path
}
$source = $source.TrimEnd('\')
$live = $live.TrimEnd('\')
$backup = $backup.TrimEnd('\')
if (-not [IO.Directory]::Exists($source)) { throw ('产物或备份目录不存在: ' + $source) }
if (Test-BackupOverlap $live $source) { throw '线上目录与产物或备份目录重叠' }
if (Test-BackupOverlap $live $backup) { throw '线上目录与备份目录重叠' }
if ([IO.File]::Exists($live)) { throw ('线上路径不是目录: ' + $live) }
if ($backupAction -eq 'backup') {
  if (Test-BackupOverlap $source $backup) { throw '产物目录与备份目录重叠' }
  if (Get-BackupItem $backup) { throw ('备份目录已存在: ' + $backup) }
  $temporaryBackup = $backup + '.partial-' + [Guid]::NewGuid().ToString('N')
  [IO.Directory]::CreateDirectory($temporaryBackup) | Out-Null
  try {
    Copy-BackupFiles $source $live $temporaryBackup
    [IO.Directory]::Move($temporaryBackup, $backup)
    Write-Output ('已备份将覆盖的文件 -> ' + $backup)
  } finally {
    if ([IO.Directory]::Exists($temporaryBackup)) {
      Remove-Item -LiteralPath $temporaryBackup -Recurse -Force
    }
  }
} else {
  Copy-BackupFiles $source $live $backup
  Write-Output ('已恢复备份中的文件 -> ' + $live)
}
"#;

#[cfg(all(test, any(target_os = "windows", target_os = "linux")))]
mod tests {
    use super::*;
    use std::{
        fs,
        process::{Command, Output},
    };

    #[cfg(target_os = "windows")]
    const OS: OsType = OsType::Windows;
    #[cfg(target_os = "linux")]
    const OS: OsType = OsType::Linux;

    /// 通过当前平台的命令行解释器执行生成脚本，返回实际退出状态和输出。
    fn script_output(script: &str) -> Output {
        match OS {
            OsType::Linux => Command::new("sh").args(["-c", script]).output(),
            OsType::Windows => {
                let command = crate::ssh::powershell_command(script);
                let mut arguments = command.split_ascii_whitespace();
                Command::new(arguments.next().unwrap())
                    .args(arguments)
                    .output()
            }
        }
        .unwrap()
    }

    /// 断言脚本成功并在失败时输出诊断。
    fn run_script(script: &str) {
        let output = script_output(script);
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn overwritten_backup_restores_only_files_in_both_trees() {
        let root = tempfile::tempdir().unwrap();
        let incoming = root.path().join("incoming [dir]");
        let live = root.path().join("live 'dir'");
        let backup = root.path().join("backup");
        let nested_dir = "assets [dir]";
        for directory in [&incoming, &live] {
            fs::create_dir_all(directory.join(nested_dir)).unwrap();
        }
        let overwritten = format!("{nested_dir}/file'1.txt");
        fs::write(incoming.join(&overwritten), b"new").unwrap();
        fs::write(incoming.join(".hidden"), b"new hidden").unwrap();
        fs::write(incoming.join("added"), b"added").unwrap();
        fs::write(live.join(&overwritten), b"old").unwrap();
        fs::write(live.join(".hidden"), b"old hidden").unwrap();
        fs::write(live.join("untouched"), b"untouched").unwrap();
        run_script(&overwritten_backup_script(
            OS,
            incoming.to_str().unwrap(),
            live.to_str().unwrap(),
            backup.to_str().unwrap(),
        ));
        assert_eq!(fs::read(backup.join(&overwritten)).unwrap(), b"old");
        assert_eq!(fs::read(backup.join(".hidden")).unwrap(), b"old hidden");
        assert!(!backup.join("added").exists());
        assert!(!backup.join("untouched").exists());

        fs::copy(incoming.join(&overwritten), live.join(&overwritten)).unwrap();
        fs::copy(incoming.join(".hidden"), live.join(".hidden")).unwrap();
        fs::copy(incoming.join("added"), live.join("added")).unwrap();
        run_script(&overwritten_restore_script(
            OS,
            backup.to_str().unwrap(),
            live.to_str().unwrap(),
        ));
        assert_eq!(fs::read(live.join(&overwritten)).unwrap(), b"old");
        assert_eq!(fs::read(live.join(".hidden")).unwrap(), b"old hidden");
        assert_eq!(fs::read(live.join("untouched")).unwrap(), b"untouched");
        assert_eq!(fs::read(live.join("added")).unwrap(), b"added");
    }

    #[test]
    fn empty_overwritten_backup_restores_without_creating_live_dir() {
        let root = tempfile::tempdir().unwrap();
        let incoming = root.path().join("incoming");
        let live = root.path().join("not yet deployed");
        let backup = root.path().join("backup");
        fs::create_dir(&incoming).unwrap();
        fs::write(incoming.join("file"), b"new").unwrap();
        run_script(&overwritten_backup_script(
            OS,
            incoming.to_str().unwrap(),
            live.to_str().unwrap(),
            backup.to_str().unwrap(),
        ));
        assert!(backup.read_dir().unwrap().next().is_none());
        run_script(&overwritten_restore_script(
            OS,
            backup.to_str().unwrap(),
            live.to_str().unwrap(),
        ));
        assert!(!live.exists());
    }

    #[test]
    fn failed_overwritten_backup_does_not_publish_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let incoming = root.path().join("incoming");
        let live = root.path().join("live");
        let backup = root.path().join("backup");
        fs::create_dir(&incoming).unwrap();
        fs::create_dir_all(live.join("z-conflict")).unwrap();
        fs::write(incoming.join("a-file"), b"new").unwrap();
        fs::write(live.join("a-file"), b"old").unwrap();
        fs::write(incoming.join("z-conflict"), b"cannot overwrite a directory").unwrap();
        let output = script_output(&overwritten_backup_script(
            OS,
            incoming.to_str().unwrap(),
            live.to_str().unwrap(),
            backup.to_str().unwrap(),
        ));
        assert!(!output.status.success());
        assert!(!backup.exists());
        assert_eq!(root.path().read_dir().unwrap().count(), 2);
        assert_eq!(fs::read(live.join("a-file")).unwrap(), b"old");
    }
}
