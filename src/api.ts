import { invoke } from "@tauri-apps/api/core";
import type {
  AppConfig,
  ReleaseRecord,
  FrontendReleaseRecord,
  TunnelStatusInfo,
  CopyMode,
  DeployMode,
  BackupMode,
  ServerConfig,
  LocalDirEntry,
  LocalFileEntry,
  SftpEntry,
  ProjectPackPreview,
  SystemStats,
  TerminalStatus,
} from "./types";

/** 前端调用 Rust 命令的封装，字段名与 Tauri 侧 camelCase 对齐 */
export const api = {
  /** 读取完整配置 */
  getConfig: () => invoke<AppConfig>("get_config"),
  /** 保存配置并热更新 */
  saveConfig: (config: AppConfig) => invoke<void>("save_config", { config }),
  setSshIdleTimeout: (minutes: number) =>
    invoke<void>("set_ssh_idle_timeout", { minutes }),
  setSshSudo: (enabled: boolean) => invoke<void>("set_ssh_sudo", { enabled }),
  setDesktopIcon: (path: string | null) => invoke<void>("set_desktop_icon", { path }),
  getDesktopIconStatus: () => invoke<"default" | "custom" | "conflict" | boolean>("has_custom_desktop_icon"),
  getConfigPath: () => invoke<string>("get_config_path"),
  testServer: (serverId: string) => invoke<string>("test_server", { serverId }),
  /** 用未保存的表单草稿测连通 */
  testServerDraft: (server: ServerConfig) =>
    invoke<string>("test_server_draft", { server }),

  startTunnel: (tunnelId: string) => invoke<void>("start_tunnel", { tunnelId }),
  stopTunnel: (tunnelId: string) => invoke<void>("stop_tunnel", { tunnelId }),
  tunnelStatus: () => invoke<TunnelStatusInfo[]>("tunnel_status"),

  startBackendDeploy: (request: {
    groupId: string;
    projectIds: string[];
    releaseName: string;
    copyMode?: CopyMode | null;
    mode?: DeployMode;
    /** 备份范围，full 为完整备份（默认），overwritten 仅备份本次覆盖文件。 */
    backupMode?: BackupMode;
    previewPaths?: Record<string, string[]>;
    newerThan?: string | null;
  }) => invoke<string>("start_backend_deploy", { request }),
  previewBackendPack: (
    groupId: string,
    projectIds: string[],
    newerThan?: string | null
  ) =>
    invoke<ProjectPackPreview[]>("preview_backend_pack", {
      groupId,
      projectIds,
      newerThan,
    }),
  startRollback: (releaseId: string, projectIds?: string[]) =>
    invoke<string>("start_rollback", { releaseId, projectIds: projectIds ?? null }),
  getReleases: () => invoke<ReleaseRecord[]>("get_releases"),
  deleteRelease: (releaseId: string) =>
    invoke<void>("delete_release", { releaseId }),
  getFrontendReleases: () =>
    invoke<FrontendReleaseRecord[]>("get_frontend_releases"),
  deleteFrontendRelease: (releaseId: string) =>
    invoke<void>("delete_frontend_release", { releaseId }),
  startFrontendRollback: (releaseId: string) =>
    invoke<string>("start_frontend_rollback", { releaseId }),

  startFrontendDeploy: (
    targetIds: string[],
    options: {
      mode: DeployMode;
      backupSibling: boolean;
      /** 备份范围，full 为完整备份（默认），overwritten 仅备份本次覆盖文件。 */
      backupMode?: BackupMode;
    }
  ) => invoke<string>("start_frontend_deploy", { targetIds, options }),
  startDockerDeploy: (targetId: string) =>
    invoke<string>("start_docker_deploy", { targetId }),
  cancelTask: (taskId: string) => invoke<void>("cancel_task", { taskId }),

  exportConfig: (path: string) => invoke<void>("export_config", { path }),
  importConfig: (path: string) => invoke<AppConfig>("import_config", { path }),

  /** 先按逻辑 ID 登记标签。仅用户明确选择时通过 tmux 启动可续接的 Linux 会话。 */
  terminalOpen: (serverId: string, sessionId: string, cols: number, rows: number, tmux = false) =>
    invoke<void>("terminal_open", { serverId, sessionId, cols, rows, tmux }),
  /** 独立窗口挂载或系统恢复时查询后台状态。 */
  terminalStatus: (sessionId: string) =>
    invoke<TerminalStatus | null>("terminal_status", { sessionId }),
  /** 手动重试或跳过自动重试前的等待，不创建第二条连接。 */
  terminalRetry: (sessionId: string) => invoke<void>("terminal_retry", { sessionId }),
  /** 将输入绑定到产生输入时的物理连接。 */
  terminalWrite: (sessionId: string, generation: number, data: string) =>
    invoke<void>("terminal_write", { sessionId, generation, data }),
  /** 写入 ZMODEM 数据；旧传输在重连后会被拒绝。 */
  terminalWriteRaw: (sessionId: string, generation: number, data: number[] | Uint8Array) =>
    invoke<void>("terminal_write_raw", { sessionId, generation, data: Array.from(data) }),
  /** 仅中断指定的传输所使用的连接，不关闭标签。 */
  terminalCloseGeneration: (sessionId: string, generation: number) =>
    invoke<void>("terminal_close_generation", { sessionId, generation }),
  /** 确认一帧输出已处理，允许后端继续发下一帧。 */
  terminalOutputConsumed: (sessionId: string, sequence: number) =>
    invoke<void>("terminal_output_consumed", { sessionId, sequence }),
  zmodemOpenUpload: (path: string) => invoke<{ rid: number; size: number }>("zmodem_open_upload", { path }),
  zmodemReadChunk: (rid: number, len: number) => invoke<ArrayBuffer>("zmodem_read_chunk", { rid, len }),
  zmodemOpenDownload: (path: string) => invoke<number>("zmodem_open_download", { path }),
  zmodemWriteChunk: (rid: number, data: number[]) => invoke<void>("zmodem_write_chunk", { rid, data }),
  zmodemCommitDownload: (rid: number) => invoke<void>("zmodem_commit_download", { rid }),
  restoreMouseCursor: () => invoke<void>("restore_mouse_cursor"),
  terminalResize: (sessionId: string, cols: number, rows: number) =>
    invoke<void>("terminal_resize", { sessionId, cols, rows }),
  terminalClose: (sessionId: string) =>
    invoke<void>("terminal_close", { sessionId }),

  getHomeDir: () => invoke<string>("get_home_dir"),
  listLocalDrives: () => invoke<LocalDirEntry[]>("list_local_drives"),
  listLocalDir: (path: string) =>
    invoke<LocalDirEntry[]>("list_local_dir", { path }),

  sftpList: (serverId: string, path: string) =>
    invoke<SftpEntry[]>("sftp_list", { serverId, path }),
  sftpUpload: (
    serverId: string,
    localPath: string,
    remotePath: string,
    transferId: string,
    fileIndex?: number,
    fileCount?: number
  ) =>
    invoke<void>("sftp_upload", {
      serverId,
      localPath,
      remotePath,
      transferId,
      fileIndex,
      fileCount,
    }),
  sftpCancelUpload: (transferId: string) =>
    invoke<void>("sftp_cancel_upload", { transferId }),
  sftpCollectLocalFiles: (directory: string) =>
    invoke<LocalFileEntry[]>("sftp_collect_local_files", { directory }),
  sftpDisconnect: (serverId: string) =>
    invoke<void>("sftp_disconnect", { serverId }),
  sftpDownload: (serverId: string, remotePath: string, localPath: string) =>
    invoke<void>("sftp_download", { serverId, remotePath, localPath }),
  sftpMkdir: (serverId: string, path: string) =>
    invoke<void>("sftp_mkdir", { serverId, path }),
  sftpRemove: (serverId: string, path: string) =>
    invoke<void>("sftp_remove", { serverId, path }),
  sftpRename: (serverId: string, fromPath: string, toPath: string) =>
    invoke<void>("sftp_rename", { serverId, fromPath, toPath }),

  openRdp: (
    serverId: string,
    options?: { width?: number; height?: number; fullscreen?: boolean }
  ) =>
    invoke<string>("open_rdp", {
      serverId,
      width: options?.width,
      height: options?.height,
      fullscreen: options?.fullscreen,
    }),

  /** MCP 运行中返回端口，已停止返回 null */
  getMcpStatus: () => invoke<number | null>("get_mcp_status"),

  getLogPath: () => invoke<string>("get_log_path"),
  getLogDir: () => invoke<string>("get_log_dir"),
  setLoggingEnabled: (enabled: boolean) =>
    invoke<void>("set_logging_enabled", { enabled }),
  openLogDir: () => invoke<void>("open_log_dir"),
  readRecentLogs: (maxLines?: number) =>
    invoke<string>("read_recent_logs", { maxLines }),

  /** 将原生标题栏颜色与当前深浅色对齐 */
  applyWindowChrome: (dark: boolean) =>
    invoke<void>("apply_window_chrome", { dark }),

  /** 单次获取服务器系统指标 */
  getSystemStats: (serverId: string) =>
    invoke<SystemStats>("get_system_stats", { serverId }),
  /** 启动系统信息后台定时采集推送 */
  startSystemMonitor: (serverId: string, intervalSecs?: number) =>
    invoke<void>("start_system_monitor", { serverId, intervalSecs }),
  /** 停止系统信息后台定时采集 */
  stopSystemMonitor: (serverId: string) =>
    invoke<void>("stop_system_monitor", { serverId }),
};
