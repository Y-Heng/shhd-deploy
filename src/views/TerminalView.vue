<script setup lang="ts">
/** SSH 多标签终端 + SFTP + 常用命令；可弹出独立窗口 */
import { computed, nextTick, onMounted, onUnmounted, reactive, ref, watch, watchEffect } from 'vue'
import { ElMessage, ElMessageBox } from 'element-plus'
import { ArrowRight, Close, Delete, EditPen, Folder, Loading, Plus, Search } from '@element-plus/icons-vue'
import { WebviewWindow } from '@tauri-apps/api/webviewWindow'
import '@xterm/xterm/css/xterm.css'
import { api } from '../api'
import { bus, OPEN_SSH_EVENT, connectingSshServerIds, syncActiveSshServerIds, syncConnectingSshServerIds } from '../bus'
import SftpPanel from '../components/SftpPanel.vue'
import SystemInfoPanel from '../components/SystemInfoPanel.vue'
import ZmodemProgressBar from '../components/ZmodemProgressBar.vue'
import TerminalPane from '../components/TerminalPane.vue'
import TerminalSwitcher from '../components/TerminalSwitcher.vue'
import GripDots from '../components/GripDots.vue'
import { dropPlaceByX, elementFromPointIgnoringDrag, isDropPlaceholder } from '../composables/groupedDragSort'
import { createTerminalConnection, listenToTerminals, type TerminalConnection } from '../terminalConnection'
import { sftpTransfer } from '../composables/useSftpTransfer'
import type { AppConfig, QuickCommand } from '../types'

const props = defineProps<{ active: boolean }>()

/** 一个标签只对应一个后台逻辑会话，重连不会更换标签、窗口或滚动记录。 */
interface TermSession {
  uiId: string
  serverId: string
  title: string
  address: string
  link: TerminalConnection
  popoutLabel: string
  panelMode: MainPanelMode
  /** 进入 SFTP 时记录连接代次，切回时禁止向另一代 shell 自动发送 cd。 */
  sftpGeneration: number
}

type RightPanelMode = 'snippets' | 'sysinfo' | 'hidden'
type MainPanelMode = 'terminal' | 'sftp'

const emptyQuickCommand = (): QuickCommand => ({
  id: '',
  name: '',
  command: '',
  group: '常用'
})

const config = ref<AppConfig | null>(null)
const sessions = ref<TermSession[]>([])
const activeSessionId = ref('')
const connectPopoverVisible = ref(false)
const draggingSessionId = ref('')
const dropHint = ref<{ sessionId: string; place: 'before' | 'after' } | null>(null)
let lastPointerX = 0
let lastPointerY = 0

const visibleSessions = computed(() => sessions.value.filter(session => !session.popoutLabel))
const activeSession = computed(getActiveSession)
const openingServers = new Set<string>()
let disposed = false
const eventsReady = listenToTerminals(id => sessions.value.find(item => item.uiId === id)?.link)

const commandDialogVisible = ref(false)
const isNewCommand = ref(true)
const editCommand = ref<QuickCommand>(emptyQuickCommand())

const snippetSearch = ref('')
const expandedGroups = ref<Set<string>>(new Set())
const rightPanelMode = ref<RightPanelMode>('snippets')
const sftpPanelMap = new Map<
  string,
  {
    getCurrentPath: () => string
    openPath?: (path: string) => void
  }
>()
const snippetSidebarVisible = computed(
  () => rightPanelMode.value === 'snippets' && activePanelMode.value === 'terminal'
)
const activePanelMode = computed(() => getActiveSession()?.panelMode ?? 'terminal')
const activeServer = computed(() => {
  const session = getActiveSession()
  if (!session) return null
  return config.value?.servers?.find(s => s.id === session.serverId) ?? null
})
const sysinfoSidebarVisible = computed(
  () => rightPanelMode.value === 'sysinfo'
)

const quickCommands = computed(() => config.value?.quickCommands ?? [])

const existingCommandGroups = computed(() => {
  const names = new Set<string>()
  for (const item of quickCommands.value) if (item.group) names.add(item.group)
  return Array.from(names).sort()
})

const filteredGroupedSnippets = computed(() => {
  const keyword = snippetSearch.value.trim().toLowerCase()
  const groups = new Map<string, QuickCommand[]>()
  for (const item of quickCommands.value) {
    if (keyword) {
      const haystack = `${item.name} ${item.command} ${item.group ?? ''}`.toLowerCase()
      if (!haystack.includes(keyword)) continue
    }
    const groupName = item.group || '未分组'
    if (!groups.has(groupName)) groups.set(groupName, [])
    groups.get(groupName)!.push(item)
  }
  return Array.from(groups.entries()).map(([groupName, commands]) => ({
    groupName,
    commands,
    count: commands.length
  }))
})

function ensureQuickCommands() {
  if (!config.value) return
  if (!config.value.quickCommands) config.value.quickCommands = []
}

async function reloadConfig() {
  config.value = await api.getConfig()
  ensureQuickCommands()
  // 默认展开全部分组（搜索时也会看到内容）
  if (expandedGroups.value.size === 0) {
    for (const item of config.value.quickCommands ?? []) expandedGroups.value.add(item.group || '未分组')
  }
}

function getActiveSession(): TermSession | undefined {
  return sessions.value.find(item => item.uiId === activeSessionId.value)
}

/** 在服务器页区分已经可用和仍在等待恢复的连接。 */
watchEffect(() => {
  const ready = new Set<string>()
  const connecting = new Set<string>()
  for (const session of sessions.value) {
    const phase = session.link.status.phase
    if (phase === 'connected') ready.add(session.serverId)
    if (phase === 'connecting' || phase === 'recovering') connecting.add(session.serverId)
  }
  syncActiveSshServerIds([...ready])
  syncConnectingSshServerIds([...connecting])
})

/** 打开切换面板前获取最新服务器，避免长驻终端页保留已删或刚修改的旧配置。 */
function openSwitcher() {
  if (!props.active) return
  connectPopoverVisible.value = true
  void reloadConfig().catch(error => ElMessage.error(String(error)))
}

/** 先准备本地标签和事件监听，再让后台建立连接，避免丢掉第一帧及快速失败事件。 */
async function openSessionForServer(serverId: string, tmux = false) {
  if (disposed || openingServers.has(serverId) || connectingSshServerIds.value.includes(serverId)) return
  openingServers.add(serverId)
  connectPopoverVisible.value = false
  let session: TermSession | undefined
  try {
    await Promise.all([eventsReady, reloadConfig()])
    if (disposed) return
    const server = config.value?.servers.find(item => item.id === serverId)
    if (!server) throw new Error('找不到服务器配置')
    const uiId = crypto.randomUUID()
    const link = createTerminalConnection(uiId, {
      acceptsInput: () => props.active && activeSessionId.value === uiId && session?.panelMode === 'terminal' && !session.popoutLabel,
      openSwitcher,
    })
    session = reactive<TermSession>({
      uiId, serverId, link,
      title: tmux ? server.name + ' · tmux' : server.name,
      address: server.username + '@' + server.host + ':' + server.port,
      popoutLabel: '',
      panelMode: 'terminal',
      sftpGeneration: 0,
    })
    sessions.value.push(session)
    activeSessionId.value = uiId
    await nextTick()
    if (disposed || !sessions.value.includes(session)) return
    const { cols, rows } = link.terminal
    await api.terminalOpen(serverId, uiId, Math.max(cols, 20), Math.max(rows, 5), tmux)
    // 登记命令返回前可能已经关闭标签，补发幂等关闭，防止遗留后台任务。
    if (disposed || !sessions.value.includes(session)) await api.terminalClose(uiId)
  } catch (error) {
    if (disposed) return
    if (session && sessions.value.includes(session)) {
      session.link.applyState({ ...session.link.status, phase: 'closed', reason: String(error) })
      // 配置校验失败时后台尚未登记会话，不留下无法重试的标签。
      await closeSession(session.uiId)
    }
    ElMessage.error(String(error))
  } finally {
    openingServers.delete(serverId)
  }
}

/** 接收服务器页的连接请求。 */
function onOpenSshRequest(payload: unknown) {
  if (typeof payload === 'string' && payload) void openSessionForServer(payload)
}

/** 先移走本地标签，再取消后台任务；不使用异步等待前的旧下标删除会话。 */
async function closeSession(uiId: string) {
  const session = sessions.value.find(item => item.uiId === uiId)
  if (!session) return
  sessions.value = sessions.value.filter(item => item.uiId !== uiId)
  if (activeSessionId.value === uiId) activeSessionId.value = visibleSessions.value[visibleSessions.value.length - 1]?.uiId ?? ''
  sftpPanelMap.delete(uiId)
  session.link.dispose()
  try {
    await api.terminalClose(uiId)
    if (session.popoutLabel) {
      const popped = await WebviewWindow.getByLabel(session.popoutLabel)
      await popped?.close()
    }
    if (!sessions.value.some(item => item.serverId === session.serverId)) await api.sftpDisconnect(session.serverId)
  } catch (error) {
    ElMessage.error(String(error))
  }
}

/** 切回可见的逻辑标签并恢复焦点，不因后台重连抢走当前输入。 */
async function activateSession(uiId: string) {
  activeSessionId.value = uiId
  await nextTick()
  const session = getActiveSession()
  if (session?.panelMode === 'terminal' && props.active) session.link.terminal.focus()
}

function onTabGripPointerDown(uiId: string, event: PointerEvent) {
  if (event.button !== 0) return
  event.preventDefault()
  event.stopPropagation()
  draggingSessionId.value = uiId
  lastPointerX = event.clientX
  lastPointerY = event.clientY
  const grip = event.currentTarget as HTMLElement
  if (grip.setPointerCapture) grip.setPointerCapture(event.pointerId)
  window.addEventListener('pointermove', onTabPointerMove)
  window.addEventListener('pointerup', onTabPointerUp)
}

function onTabPointerMove(event: PointerEvent) {
  if (!draggingSessionId.value) return
  lastPointerX = event.clientX
  lastPointerY = event.clientY
  const hit = elementFromPointIgnoringDrag(event.clientX, event.clientY)
  if (isDropPlaceholder(hit)) return
  const tab = hit instanceof Element ? hit.closest('.session-tab') : null
  if (!(tab instanceof HTMLElement) || !tab.dataset.sessionId) {
    const bar = document.querySelector('.session-tabs')
    const lastSession = visibleSessions.value[visibleSessions.value.length - 1]
    if (bar && hit instanceof Node && bar.contains(hit) && lastSession && lastSession.uiId !== draggingSessionId.value) dropHint.value = { sessionId: lastSession.uiId, place: 'after' }
    return
  }
  const sessionId = tab.dataset.sessionId
  if (sessionId === draggingSessionId.value) {
    dropHint.value = null
    return
  }
  dropHint.value = { sessionId, place: dropPlaceByX(event.clientX, tab) }
}

async function onTabPointerUp() {
  window.removeEventListener('pointermove', onTabPointerMove)
  window.removeEventListener('pointerup', onTabPointerUp)
  const fromId = draggingSessionId.value
  const hint = dropHint.value
  draggingSessionId.value = ''
  dropHint.value = null
  if (!fromId) return
  const tabBar = document.querySelector('.session-tabs')
  const hit = document.elementFromPoint(lastPointerX, lastPointerY)
  const outsideBar = !(tabBar instanceof Element && hit instanceof Node && tabBar.contains(hit))
  if (outsideBar) {
    await popoutSession(fromId)
    return
  }
  if (!hint || fromId === hint.sessionId) return
  const list = [...sessions.value]
  const fromIndex = list.findIndex(item => item.uiId === fromId)
  if (fromIndex < 0) return
  const [moving] = list.splice(fromIndex, 1)
  let toIndex = list.findIndex(item => item.uiId === hint.sessionId)
  if (toIndex < 0) return
  if (hint.place === 'after') toIndex += 1
  list.splice(toIndex, 0, moving)
  sessions.value = list
}

/** 先准备同源窗口的画面交接，再弹出标签；窗口关闭时恢复原有会话与尺寸。 */
async function popoutSession(uiId: string) {
  const session = sessions.value.find(item => item.uiId === uiId)
  if (!session || session.link.status.phase !== 'connected' || session.popoutLabel) return
  if (session.link.isTransferring) {
    ElMessage.warning('请先完成或取消 ZMODEM 传输，再弹出终端')
    return
  }
  const label = `term-${session.uiId}`
  const params = new URLSearchParams({
    sessionId: session.uiId,
    title: session.title,
    serverId: session.serverId,
    address: session.address
  })
  session.link.bindWindow()
  const webview = new WebviewWindow(label, {
    url: `/#/popout-term?${params.toString()}`,
    title: `${session.title} - SSH`,
    width: 980,
    height: 640,
    minWidth: 640,
    minHeight: 420,
    focus: true
  })
  session.popoutLabel = label
  if (activeSessionId.value === uiId) {
    const remain = visibleSessions.value.find(item => item.uiId !== uiId)
    activeSessionId.value = remain?.uiId ?? ''
  }
  const dockBack = () => {
    if (disposed || !sessions.value.includes(session)) return
    session.link.unbindWindow()
    session.popoutLabel = ''
    if (!visibleSessions.value.some(item => item.uiId === activeSessionId.value)) activeSessionId.value = session.uiId
    void session.link.syncStatus().catch(() => {})
  }
  await webview.once('tauri://error', event => {
    dockBack()
    ElMessage.error(`弹出窗口失败：${event.payload ?? event}`)
  })
  await webview.once('tauri://destroyed', dockBack)
}

function isTabDropHint(sessionId: string, place: 'before' | 'after') {
  return dropHint.value?.sessionId === sessionId && dropHint.value.place === place
}

function toggleGroup(groupName: string) {
  const next = new Set(expandedGroups.value)
  if (next.has(groupName)) next.delete(groupName)
  else next.add(groupName)
  expandedGroups.value = next
}

function isGroupExpanded(groupName: string) {
  // 有搜索词时全部展开，便于浏览结果
  if (snippetSearch.value.trim()) return true
  return expandedGroups.value.has(groupName)
}

/** 执行命令时在粘贴文本之外提交回车，兼容启用括号粘贴的 Bash 等交互式 shell。 */
function runQuickCommand(item: QuickCommand) {
  const session = getActiveSession()
  if (!session) {
    ElMessage.warning('请先打开 SSH 会话')
    return
  }
  if (session.link.inputGeneration() === null) {
    ElMessage.warning('终端暂时无法输入，请等待连接或传输完成')
    return
  }
  session.link.execute(item.command)
  session.link.terminal.focus()
}

/** 只填入文本。未启用括号粘贴的 shell 会立即执行多行命令，不能作为只粘贴操作发送。 */
function pasteQuickCommand(item: QuickCommand) {
  const session = getActiveSession()
  if (!session) {
    ElMessage.warning('请先打开 SSH 会话')
    return
  }
  if (session.link.inputGeneration() === null) {
    ElMessage.warning('终端暂时无法输入，请等待连接或传输完成')
    return
  }
  const text = item.command.replace(/[\r\n]+$/, '')
  if (/[\r\n]/.test(text) && (!session.link.terminal.modes.bracketedPasteMode || session.link.terminal.options.ignoreBracketedPasteMode)) {
    ElMessage.warning('当前终端会直接执行多行内容，请先编辑为单行，或确认后使用「执行」')
    return
  }
  session.link.terminal.paste(text)
  session.link.terminal.focus()
}

function openAddCommand(presetGroup?: string) {
  isNewCommand.value = true
  editCommand.value = emptyQuickCommand()
  if (presetGroup) editCommand.value.group = presetGroup
  commandDialogVisible.value = true
}

function openEditCommand(item: QuickCommand) {
  isNewCommand.value = false
  editCommand.value = { ...item }
  commandDialogVisible.value = true
}

async function saveCommand() {
  if (!config.value) return
  ensureQuickCommands()
  if (!editCommand.value.name.trim()) {
    ElMessage.warning('请填写名称')
    return
  }
  if (!editCommand.value.command.trim()) {
    ElMessage.warning('请填写命令内容')
    return
  }

  const groupName = editCommand.value.group?.trim() || null
  const saved: QuickCommand = {
    id: editCommand.value.id || `qc-${Date.now()}`,
    name: editCommand.value.name.trim(),
    command: editCommand.value.command,
    group: groupName
  }

  const list = config.value.quickCommands!
  if (isNewCommand.value) list.push(saved)
  else {
    const index = list.findIndex(item => item.id === saved.id)
    if (index >= 0) list[index] = saved
    else list.push(saved)
  }

  expandedGroups.value = new Set(expandedGroups.value).add(groupName || '未分组')
  // 仅替换最新配置中的命令列表，不覆盖其他页面刚保存的服务器保活、认证和空闲设置。
  const latest = await api.getConfig()
  latest.quickCommands = config.value.quickCommands
  await api.saveConfig(latest)
  config.value = latest
  commandDialogVisible.value = false
  ElMessage.success('已保存')
}

async function removeCommand(item: QuickCommand) {
  if (!config.value) return
  await ElMessageBox.confirm(`确认删除命令「${item.name}」？`, '删除确认', {
    type: 'warning'
  })
  ensureQuickCommands()
  config.value.quickCommands = config.value.quickCommands!.filter(entry => entry.id !== item.id)
  // 仅替换最新配置中的命令列表，不覆盖其他页面刚保存的服务器保活、认证和空闲设置。
  const latest = await api.getConfig()
  latest.quickCommands = config.value.quickCommands
  await api.saveConfig(latest)
  config.value = latest
  ElMessage.success('已删除')
}

function toggleSnippetSidebar() {
  if (activePanelMode.value === 'sftp') return
  rightPanelMode.value = rightPanelMode.value === 'snippets' ? 'hidden' : 'snippets'
}
function toggleSysinfoSidebar() {
  rightPanelMode.value = rightPanelMode.value === 'sysinfo' ? 'hidden' : 'sysinfo'
}

function bindSftpPanel(sessionId: string, element: unknown) {
  if (element && typeof element === 'object' && 'getCurrentPath' in element) sftpPanelMap.set(sessionId, element as { getCurrentPath: () => string; openPath?: (path: string) => void })
  else sftpPanelMap.delete(sessionId)
}

function activeSftpPanel() {
  return sftpPanelMap.get(activeSessionId.value) ?? null
}

function openSftpPanel() {
  const session = getActiveSession()
  if (!session) {
    ElMessage.warning('请先打开终端会话')
    connectPopoverVisible.value = true
    return
  }
  if (session.panelMode === 'sftp') return
  session.sftpGeneration = session.link.status.generation
  session.panelMode = 'sftp'
  nextTick(() => {
    if (session !== getActiveSession() || session.panelMode !== 'sftp' || session.sftpGeneration !== session.link.status.generation) return
    const cwd = inferSshCwd()
    if (!cwd) return
    const panel = activeSftpPanel()
    if (!panel) return
    if (normalizeRemotePath(panel.getCurrentPath()) === normalizeRemotePath(cwd)) return
    panel.openPath?.(cwd)
  })
}

function openTerminalPanel() {
  const session = getActiveSession()
  if (!session) return
  if (session.panelMode === 'terminal') {
    session.link.terminal.focus()
    return
  }
  const path = activeSftpPanel()?.getCurrentPath?.()
  session.panelMode = 'terminal'
  nextTick(() => {
    // tmux 前台可能仍在执行断线前的任务，不向其自动注入目录切换命令。
    if (path && !session.link.status.tmuxName && session === getActiveSession() && session.sftpGeneration === session.link.inputGeneration()) {
      syncTerminalToSftpPath(path)
    }
    session.link.terminal.focus()
  })
}

/** 将 shell 提示符中的 ~ 展开为绝对路径 */
function expandShellHome(path: string, username: string): string {
  if (path === '~') return username === 'root' ? '/root' : `/home/${username}`
  if (path.startsWith('~/')) {
    const home = username === 'root' ? '/root' : `/home/${username}`
    return `${home}${path.slice(1)}`
  }
  return path
}

/** 仅接受绝对路径；提示符 \W 往往只有末级目录名（如 nginx），不能当 SFTP 路径 */
function isAbsoluteRemotePath(path: string) {
  const trimmed = path.trim()
  if (!trimmed) return false
  if (trimmed.startsWith('/') || trimmed === '~' || trimmed.startsWith('~/')) return true
  return /^[A-Za-z]:[\\/]?/.test(trimmed)
}

function normalizeRemotePath(path: string) {
  const trimmed = path.trim().replace(/\\/g, '/')
  if (!trimmed || trimmed === '/') return '/'
  return trimmed.replace(/\/+$/, '')
}

/** SFTP 路径转成 Windows 本机路径：/D:/code、/D/code、D:/code → D:\code */
function sftpPathToWindowsNative(path: string): string | null {
  const trimmed = path.trim()
  if (!trimmed || trimmed === '/' || trimmed === '\\') return null
  const withSlash = trimmed.replace(/\//g, '\\')
  const driveColon = withSlash.match(/^\\?([A-Za-z]:)(.*)$/)
  if (driveColon) {
    const rest = driveColon[2]
    if (!rest) return `${driveColon[1].toUpperCase()}\\`
    return `${driveColon[1].toUpperCase()}${rest}`
  }
  const posixDrive = withSlash.match(/^\\([A-Za-z])(\\.+)?$/)
  if (posixDrive) return `${posixDrive[1].toUpperCase()}:${posixDrive[2] || '\\'}`
  return null
}

function normalizeWindowsPath(path: string) {
  return path.replace(/\//g, '\\').replace(/\\+$/, '').toUpperCase()
}

/** 从 xterm 推断当前目录。要向 shell 写入时只允许识别当前行，不能用历史提示符。 */
function inferSshCwd(currentLineOnly = false): string | null {
  const session = getActiveSession()
  if (!session || session.link.status.phase !== 'connected') return null

  const buffer = session.link.terminal.buffer.active
  const cursorLine = buffer.baseY + buffer.cursorY
  const scanStart = currentLineOnly ? cursorLine : Math.max(0, cursorLine - 39)

  for (let lineIndex = cursorLine; lineIndex >= scanStart; lineIndex--) {
    const line = buffer.getLine(lineIndex)
    if (!line) continue
    const text = line.translateToString(true).trim()
    if (!text) continue

    // Linux: [user@host /path]# 或 [user@host ~]#
    const bracketMatch = text.match(/\[([^@\]]+)@[^\s\]]+\s+([^\]]+)\][#\$]\s*$/)
    if (bracketMatch) {
      const username = bracketMatch[1]
      const rawPath = bracketMatch[2].trim()
      const absolutePath = expandShellHome(rawPath, username)
      if (isAbsoluteRemotePath(absolutePath)) return absolutePath
    }

    // Linux: user@host:/path$ 或 user@host:~$
    const colonMatch = text.match(/([^@\s]+)@[^:\s]+:([^\s$#]+)[$#]\s*$/)
    if (colonMatch) {
      const username = colonMatch[1]
      const rawPath = colonMatch[2].trim()
      const absolutePath = expandShellHome(rawPath, username)
      if (isAbsoluteRemotePath(absolutePath)) return absolutePath
    }

    // Windows PowerShell: PS C:\foo>
    const psMatch = text.match(/PS\s+([A-Za-z]:\\[^>]*)>\s*$/i)
    if (psMatch) {
      const winPath = psMatch[1].trim()
      if (winPath) return winPath
    }

    // Windows CMD: C:\foo>
    const cmdMatch = text.match(/([A-Za-z]:\\[^>]*)>\s*$/)
    if (cmdMatch) {
      const winPath = cmdMatch[1].trim()
      if (winPath) return winPath
    }
  }

  return null
}

/** 根据提示符判断当前是 cmd 还是 PowerShell（用户可能手动切过） */
function inferWindowsPromptShell(): 'powershell' | 'cmd' {
  const session = getActiveSession()
  if (!session) return 'powershell'
  const buffer = session.link.terminal.buffer.active
  const cursorLine = buffer.baseY + buffer.cursorY
  const scanStart = Math.max(0, cursorLine - 39)
  for (let lineIndex = cursorLine; lineIndex >= scanStart; lineIndex--) {
    const text = buffer.getLine(lineIndex)?.translateToString(true).trim() ?? ''
    if (!text) continue
    if (/PS\s+[A-Za-z]:\\[^>]*>\s*$/i.test(text)) return 'powershell'
    if (/[A-Za-z]:\\[^>]*>\s*$/.test(text)) return 'cmd'
  }
  return 'powershell'
}

/** 仅当同一 shell 仍停留在空提示符时同步目录，跳过交互程序和包含控制字符的路径。 */
function syncTerminalToSftpPath(path: string) {
  const session = getActiveSession()
  if (!session || session.link.inputGeneration() === null || !path || /[\x00-\x1f\x7f]/.test(path)) return
  if (session.link.terminal.buffer.active.type !== 'normal') return
  const current = inferSshCwd(true)
  if (!current) return
  const server = config.value?.servers.find(item => item.id === session.serverId)
  if (!server) return
  if (server.os === 'windows') {
    const winPath = sftpPathToWindowsNative(path)
    if (!winPath) return
    if (normalizeWindowsPath(current) === normalizeWindowsPath(winPath)) return
    if (inferWindowsPromptShell() === 'powershell') {
      const escaped = winPath.replace(/'/g, "''")
      session.link.execute(`Set-Location -LiteralPath '${escaped}'`)
      return
    }
    if (/["%!]/.test(winPath)) return
    session.link.execute(`cd /d "${winPath}"`)
    return
  }
  if (normalizeRemotePath(current) === normalizeRemotePath(path) || !path.startsWith('/')) return
  const escaped = path.replace(/'/g, `'\\''`)
  session.link.execute(`cd '${escaped}'`)
}

/** 切页时同步最新配置；恢复窗口焦点时只查询当前状态，不强制断开仍健康的连接。 */
watch(() => props.active, active => {
  if (active) void reloadConfig().catch(error => ElMessage.error(String(error)))
  else connectPopoverVisible.value = false
})
watch(activeSessionId, () => {
  nextTick(() => document.querySelector('.session-tab.active')?.scrollIntoView({ block: 'nearest', inline: 'nearest' }))
})

/** 空终端及工具栏焦点下也可按快捷键打开快速切换面板。 */
function onWindowKey(event: KeyboardEvent) {
  if (!props.active || commandDialogVisible.value || connectPopoverVisible.value || event.defaultPrevented) return
  if (event.target instanceof HTMLElement && event.target.closest('input, textarea, [contenteditable]')) return
  if (!event.ctrlKey || !event.shiftKey || event.altKey || event.metaKey) return
  if (event.code === 'KeyP') {
    event.preventDefault()
    openSwitcher()
  } else if (event.code === 'KeyF' && activePanelMode.value === 'terminal' && getActiveSession()) {
    event.preventDefault()
    getActiveSession()?.link.find()
  }
}

function syncAfterWake() {
  for (const session of sessions.value) {
    if (!session.popoutLabel) void session.link.syncStatus().catch(() => {})
  }
}

onMounted(() => {
  bus.on(OPEN_SSH_EVENT, onOpenSshRequest)
  window.addEventListener('keydown', onWindowKey)
  window.addEventListener('focus', syncAfterWake)
  void Promise.all([eventsReady, reloadConfig()]).catch(error => ElMessage.error(String(error)))
})

onUnmounted(() => {
  disposed = true
  bus.off(OPEN_SSH_EVENT, onOpenSshRequest)
  window.removeEventListener('pointermove', onTabPointerMove)
  window.removeEventListener('pointerup', onTabPointerUp)
  window.removeEventListener('keydown', onWindowKey)
  window.removeEventListener('focus', syncAfterWake)
  void eventsReady.then(remove => remove()).catch(() => {})
  for (const session of sessions.value) {
    session.link.dispose()
    void api.terminalClose(session.uiId).catch(() => {})
    void api.sftpDisconnect(session.serverId).catch(() => {})
  }
  syncActiveSshServerIds([])
  syncConnectingSshServerIds([])
})
</script>

<template>
  <div class="terminal-view">
    <!-- 顶栏：会话标签 + 新建 -->
    <div class="term-topbar">
      <div class="session-tabs">
        <template v-for="session in visibleSessions" :key="session.uiId">
          <div v-if="isTabDropHint(session.uiId, 'before')" class="drop-placeholder is-tab" />
          <div
            role="button"
            tabindex="0"
            class="session-tab"
            :data-session-id="session.uiId"
            :class="{
              active: session.uiId === activeSessionId,
              closed: session.link.status.phase === 'closed',
              idle: session.link.status.phase === 'idle',
              recovering: session.link.showRecovery,
              'is-dragging': draggingSessionId === session.uiId
            }"
            :title="session.link.status.reason || session.address + ' · 拖动可排序或弹出窗口'"
            @click="activateSession(session.uiId)"
            @keydown.enter.prevent="activateSession(session.uiId)"
          >
            <el-icon v-if="session.link.status.phase === 'connecting'" class="session-loading is-loading"><Loading /></el-icon>
            <span v-else class="session-dot" />
            <span class="session-title">{{ session.title }}</span>
            <span class="drag-grip" title="拖动标签排序 / 拖出弹出" @pointerdown.stop="onTabGripPointerDown(session.uiId, $event)" @click.stop>
              <GripDots />
            </span>
            <button type="button" class="session-close" title="关闭标签" :aria-label="'关闭 ' + session.title" @keydown.enter.stop @click.stop="closeSession(session.uiId)">
              <el-icon :size="12"><Close /></el-icon>
            </button>
          </div>
          <div v-if="isTabDropHint(session.uiId, 'after')" class="drop-placeholder is-tab" />
        </template>

      </div>
      <button type="button" class="session-add" title="切换标签或新建连接 (Ctrl+Shift+P)" aria-label="切换标签或新建连接" @click="openSwitcher">
        <el-icon :size="16"><Plus /></el-icon>
      </button>
      <div class="topbar-actions">
        <button v-if="activePanelMode === 'terminal'" type="button" class="term-tool icon-only" title="查找终端内容 (Ctrl+Shift+F)"
          aria-label="查找终端内容" :disabled="!activeSession" @click="activeSession?.link.find()">
          <el-icon :size="15"><Search /></el-icon>
        </button>
        <button type="button" class="term-tool" :aria-pressed="activePanelMode === 'terminal'" title="终端" @click="openTerminalPanel">SSH</button>
        <button type="button" class="term-tool" :aria-pressed="activePanelMode === 'sftp'" title="SFTP 文件管理" @click="openSftpPanel">SFTP</button>
        <button type="button" class="term-tool" :aria-pressed="rightPanelMode === 'sysinfo'" @click="toggleSysinfoSidebar">系统信息</button>
        <button v-if="activePanelMode !== 'sftp'" type="button" class="term-tool icon-only" :aria-pressed="rightPanelMode === 'snippets'" title="常用命令" aria-label="常用命令" @click="toggleSnippetSidebar">
          <span class="braces-icon" aria-hidden="true">{}</span>
        </button>
      </div>
    </div>
    <TerminalSwitcher v-model="connectPopoverVisible" :servers="config?.servers ?? []" :sessions="visibleSessions" :sudo="!!config?.sshSudoEnabled"
      :connecting="connectingSshServerIds" @activate="activateSession" @connect="openSessionForServer" />

    <div v-if="sftpTransfer.running.value && activePanelMode !== 'sftp'" class="sftp-transfer-bar">
      <div class="sftp-transfer-text">
        <strong>SFTP 上传</strong>
        <span>{{ sftpTransfer.percent.value }}%</span>
        <span class="sftp-transfer-route">{{ sftpTransfer.route.value }}</span>
        <span v-if="sftpTransfer.detail?.value">{{ sftpTransfer.detail.value }}</span>
      </div>
      <el-button size="small" type="danger" @click="sftpTransfer.cancel()">终止</el-button>
    </div>

    <div class="term-body">
      <div class="term-workspace">
        <div v-if="visibleSessions.length === 0" class="term-empty">
          <div class="term-empty-title">SSH 终端</div>
          <div class="term-empty-desc">
            {{ sessions.length ? '会话已弹出为独立窗口，关闭窗口后会回到这里' : '按 Ctrl+Shift+P 快速选择服务器，或从「服务器」页连接' }}
          </div>
          <el-button type="primary" :icon="Plus" @click="openSwitcher">新建会话</el-button>
        </div>

        <div v-for="session in sessions" v-show="session.uiId === activeSessionId && !session.popoutLabel" :key="session.uiId" class="session-workspace">
          <ZmodemProgressBar v-if="session.link.progress" :progress="session.link.progress" @cancel="session.link.cancelTransfer()" />
          <TerminalPane v-show="session.panelMode === 'terminal'" :link="session.link" :address="session.address"
            :active="active && session.uiId === activeSessionId && session.panelMode === 'terminal' && !session.popoutLabel" />
          <div v-show="session.panelMode === 'sftp'" class="sftp-main">
            <SftpPanel :ref="element => bindSftpPanel(session.uiId, element)" :server-id="session.serverId" :server-name="session.title" :active="session.panelMode === 'sftp' && session.uiId === activeSessionId && !session.popoutLabel" />
          </div>
        </div>
      </div>

      <!-- 右侧 Snippets 侧栏 -->
      <aside v-show="snippetSidebarVisible" class="snippet-sidebar">
        <div class="snippet-toolbar">
          <button type="button" class="new-snippet-btn" @click="openAddCommand()">
            <el-icon><Plus /></el-icon>
            新建命令
          </button>
          <div class="snippet-search">
            <el-icon class="search-icon"><Search /></el-icon>
            <input v-model="snippetSearch" type="text" placeholder="搜索命令…" />
          </div>
        </div>

        <div class="snippet-list">
          <div v-if="filteredGroupedSnippets.length === 0" class="snippet-empty">
            {{ snippetSearch ? '无匹配命令' : '暂无常用命令，点击上方新建' }}
          </div>

          <div v-for="group in filteredGroupedSnippets" :key="group.groupName" class="snippet-group">
            <button type="button" class="snippet-group-header" @click="toggleGroup(group.groupName)">
              <el-icon class="group-arrow" :class="{ open: isGroupExpanded(group.groupName) }">
                <ArrowRight />
              </el-icon>
              <el-icon class="group-folder"><Folder /></el-icon>
              <span class="group-name">{{ group.groupName }}</span>
              <span class="group-count">{{ group.count }}</span>
            </button>

            <div v-show="isGroupExpanded(group.groupName)" class="snippet-items">
              <div v-for="item in group.commands" :key="item.id" class="snippet-item" title="双击执行命令" @dblclick.stop="runQuickCommand(item)">
                <div class="snippet-item-icon">{}</div>
                <div class="snippet-item-main">
                  <div class="snippet-item-top">
                    <div class="snippet-item-name">{{ item.name }}</div>
                    <div class="snippet-run-actions" @click.stop @dblclick.stop>
                      <button type="button" class="run-btn" @click="runQuickCommand(item)">执行</button>
                      <button type="button" class="paste-btn" @click="pasteQuickCommand(item)">粘贴</button>
                    </div>
                  </div>
                  <div class="snippet-item-cmd">{{ item.command }}</div>
                </div>
                <div class="snippet-item-actions" @click.stop @dblclick.stop>
                  <button type="button" title="编辑" @click="openEditCommand(item)">
                    <el-icon :size="14"><EditPen /></el-icon>
                  </button>
                  <button type="button" class="delete-command" title="删除" @click="removeCommand(item)">
                    <el-icon :size="14"><Delete /></el-icon>
                  </button>
                </div>
              </div>
            </div>
          </div>
        </div>
      </aside>
      <!-- 右侧系统信息面板 -->
      <aside v-if="sysinfoSidebarVisible" class="sysinfo-sidebar">
        <SystemInfoPanel
          v-if="activeServer"
          :server-id="activeServer.id"
          :server-host="activeServer.host"
          :active="active && activeSession?.link.status.phase === 'connected'"
        />
        <div v-else class="sysinfo-empty-tip">
          请选择连接的会话
        </div>
      </aside>
    </div>

    <el-dialog v-model="commandDialogVisible" :title="isNewCommand ? '新建命令' : '编辑命令'" width="520px" append-to-body>
      <el-form label-width="80px">
        <el-form-item label="名称">
          <el-input v-model="editCommand.name" placeholder="如 重启 nginx" />
        </el-form-item>
        <el-form-item label="分组">
          <el-select v-model="editCommand.group" filterable allow-create clearable default-first-option placeholder="选择或输入分组" style="width: 100%">
            <el-option v-for="groupName in existingCommandGroups" :key="groupName" :label="groupName" :value="groupName" />
          </el-select>
        </el-form-item>
        <el-form-item label="命令">
          <el-input v-model="editCommand.command" type="textarea" :rows="4" placeholder="发送到终端的内容，执行时自动补换行" />
        </el-form-item>
      </el-form>
      <template #footer>
        <el-button @click="commandDialogVisible = false">取消</el-button>
        <el-button type="primary" @click="saveCommand">保存</el-button>
      </template>
    </el-dialog>
  </div>
</template>

<style scoped>
.terminal-view {
  --term-bg: var(--app-bg);
  --term-panel: var(--app-panel);
  --term-panel-2: var(--app-panel-2);
  --term-border: var(--app-border);
  --term-text: var(--app-text);
  --term-muted: var(--app-muted);
  --term-accent: var(--app-accent);
  --term-accent-dim: var(--app-accent-dim);

  display: flex;
  flex-direction: column;
  height: 100%;
  min-height: 0;
  background: var(--app-bg);
  color: var(--app-text);
  border-radius: 0;
  overflow: hidden;
  border: none;
}

.term-topbar {
  display: flex;
  align-items: stretch;
  justify-content: space-between;
  height: 42px;
  background: var(--term-panel);
  border-bottom: 1px solid var(--term-border);
  flex-shrink: 0;
}

.session-tabs {
  display: flex;
  align-items: stretch;
  overflow-x: auto;
  scrollbar-width: thin;
  flex: 0 1 auto;
  min-width: 0;
}

.session-tab {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  max-width: 220px;
  flex-shrink: 0;
  padding: 0 8px 0 12px;
  border: none;
  border-right: 1px solid var(--term-border);
  background: transparent;
  color: var(--term-muted);
  cursor: pointer;
  font-size: 13px;
  user-select: none;
  transition:
    background 0.15s,
    color 0.15s;
}

.session-tab .drag-grip {
  color: var(--term-muted);
  margin-left: auto;
  touch-action: none;
}

.session-tab:hover {
  background: var(--term-panel-2);
  color: var(--term-text);
}

.session-tab.active {
  background: var(--app-accent-dim);
  color: var(--term-text);
  box-shadow: inset 0 -2px var(--app-accent);
}

.session-tab.recovering .session-dot {
  background: var(--app-warning);
}

.session-tab.closed .session-dot {
  background: var(--app-danger);
}

.session-tab.idle .session-dot {
  background: var(--app-muted);
}

.session-tab.closed .session-title {
  color: var(--app-danger);
}
.session-tab.is-dragging {
  opacity: 0.55;
}

.session-dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: var(--term-accent);
  flex-shrink: 0;
}

.session-loading {
  font-size: 14px;
  color: var(--term-accent);
  flex-shrink: 0;
}

.session-title {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  min-width: 0;
}

.session-close {
  cursor: pointer;
  padding: 0;
  border: none;
  color: inherit;
  background: transparent;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 18px;
  height: 18px;
  border-radius: 4px;
  opacity: 0.5;
  flex-shrink: 0;
}

.session-close:hover {
  opacity: 1;
  background: var(--app-panel-2);
  color: var(--app-danger);
}

.session-add {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 40px;
  flex-shrink: 0;
  border: none;
  margin-right: auto;
  background: transparent;
  color: var(--term-muted);
  cursor: pointer;
}

.session-add:hover:not(:disabled) {
  color: var(--term-accent);
  background: var(--term-accent-dim);
}

.topbar-actions {
  flex-shrink: 0;
  display: flex;
  align-items: center;
  padding: 0 8px;
  gap: 4px;
  border-left: 1px solid var(--term-border);
}

.braces-icon {
  font-family:
    Cascadia Code,
    Consolas,
    monospace;
  font-size: 14px;
  font-weight: 700;
  letter-spacing: -1px;
  line-height: 1;
}

.sysinfo-sidebar {
  width: 360px;
  min-width: 320px;
  max-width: 420px;
  background: var(--term-panel);
  border-left: 1px solid var(--term-border);
  display: flex;
  flex-direction: column;
  height: 100%;
  flex-shrink: 0;
  overflow: hidden;
}

.sysinfo-empty-tip {
  display: flex;
  align-items: center;
  justify-content: center;
  height: 100%;
  color: var(--term-muted);
  font-size: 13px;
}

.term-body {
  display: flex;
  flex: 1;
  min-height: 0;
}

.sftp-transfer-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 8px 12px;
  border-bottom: 1px solid var(--app-border, #2a3344);
  background: var(--app-panel, #151a22);
}

.sftp-transfer-text {
  display: flex;
  align-items: center;
  gap: 10px;
  min-width: 0;
  font-size: 12px;
  color: var(--app-muted);
}

.sftp-transfer-text strong {
  color: var(--app-text);
  font-weight: 600;
}

.sftp-transfer-text span {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.sftp-transfer-text .sftp-transfer-route {
  flex: 1;
  white-space: pre-line;
  line-height: 1.4;
  color: var(--app-text);
}

.term-workspace {
  flex: 1;
  min-width: 0;
  min-height: 0;
  display: flex;
  flex-direction: column;
  position: relative;
}

.session-workspace {
  flex: 1;
  min-width: 0;
  min-height: 0;
  display: flex;
  flex-direction: column;
  position: relative;
}

.sftp-main {
  flex: 1;
  display: flex;
  min-height: 0;
  min-width: 0;
}

.sftp-main :deep(.sftp-panel) {
  flex: 1;
  min-height: 0;
}

.term-empty {
  height: 100%;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 12px;
  color: var(--term-muted);
  border-bottom: 1px solid var(--term-border);
  border-left: 1px solid var(--term-border);
}

.term-empty-title {
  font-size: 22px;
  color: var(--term-text);
  font-weight: 600;
  letter-spacing: 1px;
}

.term-empty-desc {
  font-size: 13px;
  margin-bottom: 8px;
}

.snippet-sidebar {
  width: 300px;
  flex-shrink: 0;
  display: flex;
  flex-direction: column;
  background: var(--term-panel);
  border-left: 1px solid var(--term-border);
  min-height: 0;
}

.snippet-toolbar {
  padding: 12px;
  display: flex;
  flex-direction: column;
  gap: 10px;
  border-bottom: 1px solid var(--term-border);
}

.new-snippet-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 6px;
  height: 34px;
  border: 1px dashed var(--term-border);
  border-radius: 8px;
  background: transparent;
  color: var(--term-text);
  cursor: pointer;
  font-size: 13px;
  transition:
    border-color 0.15s,
    background 0.15s,
    color 0.15s;
}

.new-snippet-btn:hover {
  border-color: var(--term-accent);
  color: var(--term-accent);
  background: var(--term-accent-dim);
}

.snippet-search {
  position: relative;
}

.snippet-search .search-icon {
  position: absolute;
  left: 10px;
  top: 50%;
  transform: translateY(-50%);
  color: var(--term-muted);
}

.snippet-search input {
  width: 100%;
  height: 34px;
  box-sizing: border-box;
  padding: 0 10px 0 32px;
  border-radius: 8px;
  border: 1px solid var(--term-border);
  background: var(--term-bg);
  color: var(--term-text);
  outline: none;
  font-size: 13px;
}

.snippet-search input:focus {
  border-color: var(--term-accent);
}

.snippet-list {
  flex: 1;
  overflow-y: auto;
  padding: 8px 0 16px;
}

.snippet-empty {
  padding: 24px 16px;
  text-align: center;
  color: var(--term-muted);
  font-size: 13px;
}

.snippet-group-header {
  width: calc(100% - 16px);
  display: flex;
  align-items: center;
  gap: 8px;
  margin: 0 8px 6px;
  padding: 8px 10px;
  border: 1px solid var(--term-border);
  border-radius: var(--app-radius, 8px);
  background: var(--term-bg);
  color: var(--term-text);
  cursor: pointer;
  font-size: 13px;
  text-align: left;
}

.snippet-group-header:hover {
  background: var(--term-panel-2);
}

.group-arrow {
  transition: transform 0.15s;
  color: var(--term-muted);
}

.group-arrow.open {
  transform: rotate(90deg);
}

.group-folder {
  color: var(--term-accent);
}

.group-name {
  flex: 1;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-weight: 500;
}

.group-count {
  color: var(--term-muted);
  font-size: 12px;
  min-width: 18px;
  text-align: right;
}

.snippet-items {
  padding: 0 8px 6px;
}

.snippet-item {
  display: flex;
  align-items: flex-start;
  gap: 8px;
  padding: 10px 10px;
  margin-bottom: 6px;
  border: 1px solid var(--term-border);
  border-radius: var(--app-radius, 8px);
  background: var(--term-bg);
  cursor: default;
  transition:
    background 0.12s,
    border-color 0.12s;
}

.snippet-item:hover {
  background: var(--term-panel-2);
  border-color: var(--el-color-primary-light-5);
}

.snippet-item:hover .snippet-item-actions,
.snippet-item:hover .snippet-run-actions,
.snippet-item:focus-within .snippet-item-actions,
.snippet-item:focus-within .snippet-run-actions {
  opacity: 1;
}

.snippet-item-icon {
  flex-shrink: 0;
  width: 22px;
  height: 22px;
  border-radius: 6px;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  font-family:
    Cascadia Code,
    Consolas,
    monospace;
  font-size: 12px;
  font-weight: 700;
  letter-spacing: -1px;
  color: var(--term-accent);
  background: var(--term-accent-dim);
  margin-top: 1px;
}

.snippet-item-main {
  flex: 1;
  min-width: 0;
}

.snippet-item-top {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  margin-bottom: 4px;
}

.snippet-item-name {
  font-size: 13px;
  font-weight: 500;
  color: var(--term-text);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.snippet-run-actions {
  display: inline-flex;
  gap: 4px;
  opacity: 0;
  transition: opacity 0.12s;
  flex-shrink: 0;
}

.run-btn,
.paste-btn {
  border: 1px solid var(--term-border);
  border-radius: 5px;
  height: 24px;
  padding: 0 7px;
  font-size: 12px;
  cursor: pointer;
  background: var(--term-panel);
  color: var(--term-text);
}

.run-btn, .paste-btn:hover {
  background: var(--term-accent-dim);
  border-color: var(--el-color-primary-light-5);
  color: var(--term-accent);
}

.run-btn:hover {
  background: var(--term-accent);
  border-color: var(--term-accent);
  color: var(--app-action-fg);
}

.snippet-item-cmd {
  font-family:
    Cascadia Code,
    Consolas,
    monospace;
  font-size: 12px;
  color: var(--term-muted);
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}

.snippet-item-actions {
  display: flex;
  gap: 2px;
  opacity: 0;
  transition: opacity 0.12s;
  flex-shrink: 0;
}

.snippet-item-actions button {
  width: 26px;
  height: 26px;
  border: none;
  border-radius: 6px;
  background: transparent;
  color: var(--term-muted);
  cursor: pointer;
  display: inline-flex;
  align-items: center;
  justify-content: center;
}

.snippet-item-actions button:hover {
  color: var(--app-accent);
  background: var(--app-accent-dim);
}

.snippet-item-actions .delete-command:hover {
  color: var(--app-danger);
  background: var(--el-color-danger-light-9);
}
</style>
