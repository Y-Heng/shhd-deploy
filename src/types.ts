// 与 Rust 侧 config.rs 对应的类型定义

export type OsType = "linux" | "windows";

/** SSH 探测到的系统类型 */
export type DetectedOs = "windows" | "ubuntu" | "centos" | "linux";

/** SSH 认证；密码会写入本机配置文件 */
export interface AuthConfig {
  method: "password" | "key";
  password?: string;
  keyPath?: string;
  passphrase?: string | null;
}

/** 单台服务器的 SSH 保活设置（默认全部关闭） */
export interface ServerKeepaliveConfig {
  /** 总开关：关闭时不做任何保活 */
  enabled: boolean;
  /** 发送 SSH 协议心跳（keepalive@openssh.com） */
  sshProtocol: boolean;
  /** SSH 协议心跳间隔（秒） */
  sshIntervalSeconds: number;
  /** 连续多少次心跳无响应判定断线 */
  sshMaxMisses: number;
  /** 开启系统 TCP 层保活（SO_KEEPALIVE） */
  tcpEnabled: boolean;
  /** TCP 保活空闲多久后开始探测（秒） */
  tcpIdleSeconds: number;
  /** 空闲时定时发送活跃命令 */
  commandEnabled: boolean;
  /** 活跃命令间隔（秒） */
  commandIntervalSeconds: number;
  /** 活跃命令内容（发送时自动补回车） */
  command: string;
}

/** 一台可 SSH 的服务器（Windows 端口填 22，不是 RDP 3389） */
export interface ServerConfig {
  id: string;
  name: string;
  os: OsType;
  host: string;
  port: number;
  username: string;
  auth: AuthConfig;
  jumpServerId?: string | null;
  group?: string | null;
  /** SSH 连接/测试后探测到的系统类型 */
  detectedOs?: DetectedOs | string | null;
  /** 远程桌面分辨率预设：1080p / 900p / 768p / 720p / fullscreen / default */
  rdpPreset?: string | null;
  /** 该服务器专属的远端快捷目录 */
  sftpRemoteShortcuts?: string[];
  /** 该服务器专属的本地快捷目录 */
  sftpLocalShortcuts?: string[];
  /** 该服务器的 SSH 保活设置 */
  keepalive?: ServerKeepaliveConfig;
}

/** 经跳板机的本地端口转发 */
export interface TunnelConfig {
  id: string;
  name: string;
  viaServerId: string;
  localPort: number;
  /** 开启后监听所有 IPv4 网卡；旧配置默认仅本机 */
  allowLan?: boolean;
  remoteHost: string;
  remotePort: number;
  autoStart: boolean;
  group?: string | null;
}

/** 终端输出事件：data 为 base64 原始字节 */
export interface TermDataPayload {
  sessionId: string;
  sequence: number;
  data: string;
}

/** 终端会话关闭事件 */
export interface TermClosedPayload {
  sessionId: string;
  idleTimeout: boolean;
}

/** 后端负载组里的一个项目（本地产物目录 ↔ 服务器应用目录） */
export interface BackendProject {
  id: string;
  name: string;
  localBinDir: string;
  remoteAppDir: string;
  healthCheckUrl?: string | null;
  healthCheckRetries: number;
  healthCheckDelaySecs: number;
  /** 替换前停止脚本（Windows 用 PowerShell，Linux 用 sh） */
  stopScript?: string;
  /** 替换后启动脚本 */
  startScript?: string;
  /** 兼容旧配置：未写脚本时是否套用 IIS 默认方案 */
  stopIisBeforeReplace?: boolean;
  /** gitignore 风格忽略规则，匹配到的文件不打包、不替换 */
  ignoreRules?: string;
  /** gitignore 风格白名单，即使早于日期也强制打包 */
  whitelistRules?: string;
  /** 兼容旧配置；实际过滤以当次部署的改动起始日为准 */
  newerThan?: string | null;
}

/** 后端打包预览树节点 */
export interface PackTreeNode {
  path: string;
  name: string;
  isDir: boolean;
  included: boolean;
  ignored?: boolean;
  disabled?: boolean;
  reason: string;
  modifiedAt?: string | null;
  children: PackTreeNode[];
}

/** 单个后端项目的打包预览 */
export interface ProjectPackPreview {
  projectId: string;
  projectName: string;
  localDir: string;
  includedCount: number;
  oldCount: number;
  ignoredCount?: number;
  tree: PackTreeNode[];
}

/** smb=Windows robocopy 到备机；upload=通过 SSH 分发 zip */
export type CopyMode = "smb" | "upload";

/** full=上传并替换；stage=仅上传中转；replace=从中转替换 */
export type DeployMode = "full" | "stage" | "replace";

/** 一组同系统的后端服务器：滚动发布、中转目录、备机同步方式 */
export interface BackendGroup {
  id: string;
  name: string;
  /** 组内服务器列表（第一台作为上传中转与滚动起点） */
  serverIds: string[];
  /** 兼容旧配置的主/备字段 */
  primaryServerId?: string | null;
  secondaryServerId?: string | null;
  stagingDir: string;
  backupDir: string;
  copyMode: CopyMode;
  projects: BackendProject[];
}

/** 前端 nginx 静态资源部署目标 */
export interface FrontendTarget {
  id: string;
  name: string;
  serverIds: string[];
  localDir: string;
  remoteDir: string;
  /** 自定义中转目录，留空默认 <remoteDir>-staging */
  stagingDir?: string | null;
  deleteExtraneous: boolean;
  /** 环境分组，如 开发环境 / 正式环境 */
  group?: string | null;
  /** 部署前本地打包命令，如 npm run build */
  packCommand?: string | null;
  /** 打包命令工作目录，留空则用 localDir 上一级 */
  packWorkDir?: string | null;
}

/** Linux 上按顺序执行的 Docker/compose 目标 */
export interface DockerTarget {
  id: string;
  name: string;
  serverId: string;
  workDir: string;
  commands: string[];
  group?: string | null;
}

/** MCP 权限级别 */
export type McpPermission = "readonly" | "stage" | "full";

export interface McpConfig {
  enabled: boolean;
  port: number;
  permission: McpPermission;
  /** null = 全部允许；[] = 全部禁止；有值则只允许列出的 id */
  allowedBackendGroupIds?: string[] | null;
  allowedFrontendTargetIds?: string[] | null;
  allowedDockerTargetIds?: string[] | null;
}

/** 诊断日志配置（默认关闭） */
export interface LoggingConfig {
  enabled: boolean;
  level?: string;
}

/** 终端常用命令（类似 Termius Snippets） */
export interface QuickCommand {
  id: string;
  name: string;
  command: string;
  /** 分组名，空则归入「未分组」 */
  group?: string | null;
}

/** SFTP 远端目录条目 */
export interface SftpEntry {
  name: string;
  path: string;
  isDir: boolean;
  size: number;
  mtime: number;
  hidden?: boolean;
}

/** 本地目录条目（与 SftpEntry 字段对齐） */
export interface LocalDirEntry {
  name: string;
  path: string;
  isDir: boolean;
  size: number;
  mtime: number;
  hidden?: boolean;
}

/** SFTP 单文件上传进度 */
export interface SftpProgressPayload {
  transferId: string;
  fileName: string;
  transferred: number;
  total: number;
  done: boolean;
  fileIndex: number;
  fileCount: number;
}

/** 本地待上传文件 */
export interface LocalFileEntry {
  localPath: string;
  relativePath: string;
}

/** 本机持久化配置（密码也在这里，导入导出时注意） */
export interface AppConfig {
  servers: ServerConfig[];
  tunnels: TunnelConfig[];
  backendGroups: BackendGroup[];
  frontendTargets: FrontendTarget[];
  /** 前端环境分组显示顺序（含尚无项目的空环境） */
  frontendGroupOrder?: string[];
  dockerTargets: DockerTarget[];
  mcp: McpConfig;
  quickCommands?: QuickCommand[];
  logging?: LoggingConfig;
  sshIdleTimeoutMinutes?: number;
  /** 所有远端命令统一使用 sudo 提权执行（仅 Linux 生效） */
  sshSudoEnabled?: boolean;
  /** SFTP 公共远端快捷目录 */
  sftpShortcuts?: string[];
  /** SFTP 公共本地快捷目录 */
  sftpLocalShortcuts?: string[];
}

/** 隧道运行状态快照 */
export interface TunnelStatusInfo {
  id: string;
  state: "stopped" | "connecting" | "active" | "reconnecting" | "error";
  message: string;
  activeConnections: number;
  totalReconnects: number;
}

/** 后端发布历史一条 */
export interface ReleaseRecord {
  id: string;
  releaseName: string;
  groupId: string;
  groupName: string;
  projectIds: string[];
  serverIds: string[];
  createdAt: string;
  status: string;
  /** 已从该次发布回滚过的项目 id（部分回滚时累计） */
  rolledBackProjectIds?: string[];
}

/** 前端发布历史一条 */
export interface FrontendReleaseRecord {
  id: string;
  createdAt: string;
  mode: string;
  groupName: string;
  targetIds: string[];
  targetNames: string[];
  serverNames: string[];
  serverIds?: string[];
  /** 有值表示这次发布做了线上快照，可回滚 */
  backupSuffix?: string | null;
  status: string;
  message: string;
}

/** 部署任务日志事件 */
export interface TaskLogPayload {
  taskId: string;
  level: "info" | "warn" | "error" | "success";
  message: string;
  ts: string;
}

/** 部署任务状态事件 */
export interface TaskStatePayload {
  taskId: string;
  state: "running" | "success" | "failed" | "cancelled";
  message: string;
}

/** 部署任务进度事件 */
export interface TaskProgressPayload {
  taskId: string;
  percent: number;
  step: string;
}

/** 系统信息进程结构 */
export interface ProcessInfo {
  pid: number;
  name: string;
  cpuPercent: number;
  memoryBytes: number;
  memoryDisplay: string;
}

/** 系统信息磁盘挂载结构 */
export interface DiskMount {
  filesystem: string;
  mountPoint: string;
  totalBytes: number;
  usedBytes: number;
  freeBytes: number;
  usePercent: number;
}

/** 系统信息网卡流量 */
export interface NetworkInterface {
  name: string;
  rxBytes: number;
  txBytes: number;
  rxSpeedBytes: number;
  txSpeedBytes: number;
}

/** 系统实时信息完整指标 */
export interface SystemStats {
  serverId: string;
  uptimeSeconds: number;
  uptimeDisplay: string;
  load1: number;
  load5: number;
  load15: number;
  cpuPercent: number;
  memoryTotal: number;
  memoryUsed: number;
  memoryFree: number;
  memoryPercent: number;
  swapTotal: number;
  swapUsed: number;
  swapPercent: number;
  rxSpeedBytes: number;
  txSpeedBytes: number;
  topProcesses: ProcessInfo[];
  disks: DiskMount[];
  networks: NetworkInterface[];
  timestampMs: number;
}
