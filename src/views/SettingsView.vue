<script setup lang="ts">
/** 设置：外观、MCP、诊断日志、导入导出配置 */
import { computed, onMounted, ref } from 'vue'
import { ElMessage, ElMessageBox } from 'element-plus'
import { open as openDialog, save as saveDialog } from '@tauri-apps/plugin-dialog'
import { api } from '../api'
import type { AppConfig } from '../types'
import HelpView from './HelpView.vue'
import { useAppearance } from '../composables/useAppearance'
import AboutCard from '../components/AboutCard.vue'
import { defaultTerminalShortcuts, getTerminalShortcuts, saveTerminalShortcuts, terminalShortcutFromEvent, type TerminalShortcuts } from '../terminalShortcuts'

const { appearanceMode, setAppearance } = useAppearance()

const configPath = ref('')
const configText = ref('')
const config = ref<AppConfig | null>(null)
const mcpRunningPort = ref<number | null>(null)
const targetScope = ref<'all' | 'custom'>('all')
const logDirPath = ref('')
const helpDialogVisible = ref(false)
const sshIdleMinutes = ref<number | undefined>(0)
const sshKeepalive = ref(false)
const sshSudoEnabled = ref(false)
const isWindows = navigator.userAgent.includes('Windows')
const customDesktopIcon = ref(false)
const savingDesktopIcon = ref(false)
const savingSshIdle = ref(false)
const savingSshKeepalive = ref(false)
const savingSshSudo = ref(false)
const terminalShortcuts = ref({ ...getTerminalShortcuts() })

function recordTerminalShortcut(action: keyof TerminalShortcuts, event: KeyboardEvent) {
  if (event.key === 'Tab' || event.key === 'Escape' || event.isComposing) return
  event.preventDefault()
  const shortcut = terminalShortcutFromEvent(event)
  if (shortcut) terminalShortcuts.value[action] = shortcut
}

function applyTerminalShortcuts(value: TerminalShortcuts) {
  if (value.copy === value.paste) {
    ElMessage.warning('复制和粘贴快捷键不能相同')
    return
  }
  if (value.paste === defaultTerminalShortcuts.copy) {
    ElMessage.warning('Ctrl+C 用于终端中断，不能设为粘贴快捷键')
    return
  }
  try {
    saveTerminalShortcuts(value)
    terminalShortcuts.value = { ...value }
    ElMessage.success('终端快捷键已保存')
  } catch {
    ElMessage.error('保存终端快捷键失败')
  }
}

onMounted(async () => {
  configPath.value = await api.getConfigPath()
  logDirPath.value = await api.getLogDir()
  await reloadConfig()
  if (isWindows) {
    try {
      customDesktopIcon.value = await api.hasCustomDesktopIcon()
    } catch (error) {
      ElMessage.error(`读取桌面图标失败：${error}`)
    }
  }
})

/** 旧配置可能没有 logging 字段 */
function ensureLoggingConfig() {
  if (!config.value) return
  if (!config.value.logging) config.value.logging = { enabled: false, level: 'info' }
}

/** 从磁盘重载配置，并同步 MCP 运行状态 */
async function reloadConfig() {
  config.value = await api.getConfig()
  sshIdleMinutes.value = config.value.sshIdleTimeoutMinutes ?? 0
  sshKeepalive.value = config.value.sshKeepaliveWhenIdle ?? false
  sshSudoEnabled.value = config.value.sshSudoEnabled ?? false
  ensureLoggingConfig()
  configText.value = JSON.stringify(config.value, null, 2)
  const mcp = config.value.mcp
  targetScope.value = mcp.allowedBackendGroupIds == null && mcp.allowedFrontendTargetIds == null && mcp.allowedDockerTargetIds == null ? 'all' : 'custom'
  mcpRunningPort.value = await api.getMcpStatus()
}

async function saveSshIdle() {
  const minutes = sshIdleMinutes.value
  if (minutes === undefined || !Number.isInteger(minutes) || minutes < 0 || minutes > 0xffffffff) {
    ElMessage.warning('请输入非负整数分钟，0 表示不自动断开')
    return
  }
  savingSshIdle.value = true
  try {
    await api.setSshIdleTimeout(minutes)
    if (config.value) {
      config.value.sshIdleTimeoutMinutes = minutes
      configText.value = JSON.stringify(config.value, null, 2)
    }
    ElMessage.success('SSH 空闲设置已保存')
  } catch (error) {
    ElMessage.error(`保存 SSH 设置失败：${error}`)
  } finally {
    savingSshIdle.value = false
  }
}

/** 切换「空闲心跳保活」开关：保存并落盘，重新连接后生效 */
async function updateSshKeepalive(value: boolean | string | number) {
  const enabled = value === true
  savingSshKeepalive.value = true
  try {
    await api.setSshKeepalive(enabled)
    sshKeepalive.value = enabled
    if (config.value) {
      config.value.sshKeepaliveWhenIdle = enabled
      configText.value = JSON.stringify(config.value, null, 2)
    }
    ElMessage.success(enabled ? '已开启空闲心跳保活，重新连接后生效' : '已关闭空闲心跳保活')
  } catch (error) {
    sshKeepalive.value = !enabled
    ElMessage.error(`保存失败：${error}`)
  } finally {
    savingSshKeepalive.value = false
  }
}

/** 切换「命令使用 sudo」开关：立即生效并落盘 */
async function updateSshSudo(value: boolean | string | number) {
  const enabled = value === true
  savingSshSudo.value = true
  try {
    await api.setSshSudo(enabled)
    sshSudoEnabled.value = enabled
    if (config.value) {
      config.value.sshSudoEnabled = enabled
      configText.value = JSON.stringify(config.value, null, 2)
    }
    ElMessage.success(enabled ? '已开启 sudo 提权，后续命令均以 root 执行' : '已关闭 sudo 提权')
  } catch (error) {
    sshSudoEnabled.value = !enabled
    ElMessage.error(`保存失败：${error}`)
  } finally {
    savingSshSudo.value = false
  }
}

async function updateDesktopIcon(choose: boolean) {
  savingDesktopIcon.value = true
  try {
    const path = choose ? await openDialog({
      title: '选择桌面快捷方式图标',
      filters: [{ name: 'Windows 图标', extensions: ['ico'] }],
      multiple: false
    }) : null
    if (choose && typeof path !== 'string') return
    await api.setDesktopIcon(typeof path === 'string' ? path : null)
    customDesktopIcon.value = choose
    ElMessage.success(choose ? '桌面快捷方式图标已更新' : '已恢复程序默认图标')
  } catch (error) {
    ElMessage.error(`桌面图标更新失败：${error}`)
  } finally {
    savingDesktopIcon.value = false
  }
}

const permissionDescriptions: Record<string, string> = {
  readonly: '仅查询：list_config / list_releases / list_frontend_releases / get_task_status / list_tunnels，不能发起任何部署。',
  stage: '允许 backend_deploy / frontend_deploy，但 mode 只能是 stage（传到中转，不动线上）。替换、回滚、Docker、隧道启停仍需人在软件里操作。推荐给 AI 用。',
  full: '允许 full/replace 模式，以及 rollback / frontend_rollback / docker_deploy / tunnel_control。可改线上，请谨慎开启。'
}

const mcpJsonSnippet = computed(() => {
  const port = config.value?.mcp.port ?? 17423
  return JSON.stringify(
    {
      mcpServers: {
        'shhd-deploy': { url: `http://127.0.0.1:${port}/mcp` }
      }
    },
    null,
    2
  )
})

/** 保存 MCP：白名单 null=全部允许，[]=全部禁止 */
async function saveMcpSettings() {
  if (!config.value) return
  const mcp = config.value.mcp
  if (targetScope.value === 'all') {
    mcp.allowedBackendGroupIds = null
    mcp.allowedFrontendTargetIds = null
    mcp.allowedDockerTargetIds = null
  } else {
    if (!mcp.allowedBackendGroupIds) mcp.allowedBackendGroupIds = []
    if (!mcp.allowedFrontendTargetIds) mcp.allowedFrontendTargetIds = []
    if (!mcp.allowedDockerTargetIds) mcp.allowedDockerTargetIds = []
  }
  await api.saveConfig(config.value)
  // 等服务按新配置启停后刷新状态
  await new Promise(resolve => setTimeout(resolve, 500))
  mcpRunningPort.value = await api.getMcpStatus()
  configText.value = JSON.stringify(config.value, null, 2)
  ElMessage.success('MCP 设置已保存并生效')
}

/** 复制 Cursor mcp.json 片段 */
async function copyMcpSnippet() {
  await navigator.clipboard.writeText(mcpJsonSnippet.value)
  ElMessage.success('已复制，粘贴到 Cursor 的 mcp.json 即可（全局一般在 %USERPROFILE%\\.cursor\\mcp.json）')
}

/** 保存下方原始 JSON 编辑框（会覆盖全部配置） */
async function saveConfigText() {
  try {
    const parsed = JSON.parse(configText.value)
    await api.saveConfig(parsed)
    await reloadConfig()
    ElMessage.success('配置已保存')
  } catch (error) {
    ElMessage.error(`保存失败：${error}`)
  }
}

/** 导出当前配置到用户选择的文件 */
async function exportConfigFile() {
  const targetPath = await saveDialog({
    title: '导出配置',
    defaultPath: 'shhd-deploy-config.json',
    filters: [{ name: 'JSON', extensions: ['json'] }]
  })
  if (!targetPath) return
  try {
    await api.exportConfig(targetPath)
    ElMessage.success(`配置已导出到 ${targetPath}`)
  } catch (error) {
    ElMessage.error(String(error))
  }
}

/** 导入配置：覆盖服务器、隧道、部署映射等全部内容 */
async function importConfigFile() {
  const sourcePath = await openDialog({
    title: '导入配置',
    filters: [{ name: 'JSON', extensions: ['json'] }],
    multiple: false
  })
  if (typeof sourcePath !== 'string') return
  await ElMessageBox.confirm('导入将覆盖当前全部配置（服务器、隧道、部署映射），确认继续？', '导入确认', { type: 'warning', confirmButtonText: '导入并覆盖' })
  try {
    await api.importConfig(sourcePath)
    await reloadConfig()
    ElMessage.success('配置导入成功')
  } catch (error) {
    ElMessage.error(String(error))
  }
}

/** 复制配置文件路径 */
async function copyPath() {
  await navigator.clipboard.writeText(configPath.value)
  ElMessage.success('路径已复制')
}

/** 保存诊断日志开关 */
async function saveLoggingSettings() {
  if (!config.value?.logging) return
  await api.setLoggingEnabled(config.value.logging.enabled)
  await reloadConfig()
  ElMessage.success('诊断日志设置已保存')
}

/** 用资源管理器打开日志目录 */
async function openLogDirectory() {
  try {
    await api.openLogDir()
  } catch (error) {
    ElMessage.error(String(error))
  }
}

/** 复制当日日志末尾 200 行，便于发给 AI 分析 */
async function copyRecentLogs() {
  try {
    const text = await api.readRecentLogs(200)
    if (!text.trim()) {
      ElMessage.warning('暂无日志内容')
      return
    }
    await navigator.clipboard.writeText(text)
    ElMessage.success('最近日志已复制')
  } catch (error) {
    ElMessage.error(String(error))
  }
}
</script>

<template>
  <div v-if="config">
    <div class="view-header">
      <h2>设置</h2>
      <div>
        <el-button @click="helpDialogVisible = true">使用说明</el-button>
        <el-button @click="exportConfigFile">导出配置</el-button>
        <el-button @click="importConfigFile">导入配置</el-button>
      </div>
    </div>

    <el-dialog v-model="helpDialogVisible" title="使用说明" width="720px" class="help-dialog" destroy-on-close>
      <div class="help-dialog-body">
        <HelpView embedded />
      </div>
    </el-dialog>

    <AboutCard />

    <el-card class="appearance-card" shadow="never">
      <template #header>
        <b>外观</b>
      </template>
      <el-form label-width="130px">
        <el-form-item label="主题">
          <el-radio-group :model-value="appearanceMode" @change="setAppearance">
            <el-radio-button value="system">跟随系统</el-radio-button>
            <el-radio-button value="light">浅色</el-radio-button>
            <el-radio-button value="dark">深色</el-radio-button>
          </el-radio-group>
          <span class="form-hint">默认跟随系统，只保存在本机，不会随配置导出</span>
        </el-form-item>
      </el-form>
    </el-card>

    <el-card class="ssh-card" shadow="never">
      <template #header><b>SSH 终端</b></template>
      <el-form label-width="130px" @submit.prevent="saveSshIdle">
        <el-form-item label="空闲自动断开">
          <el-input-number v-model="sshIdleMinutes" :min="0" :max="0xffffffff" :step="1" :precision="0" :disabled="savingSshIdle" />
          <span class="form-hint">分钟（0 表示不自动断开）</span>
        </el-form-item>
        <el-form-item label="空闲心跳保活">
          <el-switch :model-value="sshKeepalive" :loading="savingSshKeepalive" @change="updateSshKeepalive" />
          <span class="form-hint">默认关闭。开启后每 15 秒发送协议心跳，降低长时间空闲被服务器踢下线的概率（需重新连接生效）</span>
        </el-form-item>
        <el-form-item>
          <el-button class="ssh-save-button" type="primary" native-type="submit" :loading="savingSshIdle">保存 SSH 设置</el-button>
        </el-form-item>
        <div class="permission-description">空闲时限保存后立即生效；心跳保活默认关闭，开启后重新连接生效。若无需长时间挂机，保持关闭即可。</div>
      </el-form>
      <el-divider />
      <el-form label-width="130px">
        <el-form-item label="命令使用 sudo">
          <el-switch :model-value="sshSudoEnabled" :loading="savingSshSudo" @change="updateSshSudo" />
          <span class="form-hint">开启后所有远端命令以 sudo 提权执行（立即生效）</span>
        </el-form-item>
        <div class="permission-description">仅对 Linux 服务器生效：非交互命令自动用登录密码提权（sudo -S），交互终端直接进入 root shell。Windows 服务器不受影响；私钥登录需目标机已配置免密 sudo。</div>
      </el-form>
      <el-divider />
      <el-form label-width="130px" @submit.prevent="applyTerminalShortcuts(terminalShortcuts)">
        <el-form-item label="复制快捷键">
          <el-input :model-value="terminalShortcuts.copy" readonly style="width: 200px" @keydown="recordTerminalShortcut('copy', $event)" />
        </el-form-item>
        <el-form-item label="粘贴快捷键">
          <el-input :model-value="terminalShortcuts.paste" readonly style="width: 200px" @keydown="recordTerminalShortcut('paste', $event)" />
        </el-form-item>
        <el-form-item>
          <el-button type="primary" native-type="submit">保存快捷键</el-button>
          <el-button @click="applyTerminalShortcuts(defaultTerminalShortcuts)">恢复默认快捷键</el-button>
        </el-form-item>
        <div class="permission-description">点击输入框后按下组合键，例如 Ctrl+Shift+C。快捷键保存在本机，主窗口和独立终端共用。</div>
      </el-form>
    </el-card>

    <el-card v-if="isWindows" class="desktop-icon-card" shadow="never">
      <template #header><b>桌面图标</b></template>
      <el-form label-width="130px">
        <el-form-item label="快捷方式图标">
          <span>{{ customDesktopIcon ? '正在使用自定义图标' : '程序默认图标' }}</span>
          <el-button style="margin-left: 12px" :disabled="savingDesktopIcon" @click="updateDesktopIcon(true)">选择 ICO 文件</el-button>
          <el-button v-if="customDesktopIcon" :disabled="savingDesktopIcon" @click="updateDesktopIcon(false)">恢复默认</el-button>
        </el-form-item>
        <div class="permission-description">应用到 Windows 桌面的 KurumiDeploy 快捷方式，图标文件保存在本机。</div>
      </el-form>
    </el-card>

    <el-card class="mcp-card" shadow="never">
      <template #header>
        <div class="mcp-header">
          <b>MCP 服务（供 AI 客户端调用）</b>
          <el-tag v-if="mcpRunningPort" type="success"> 运行中 · 127.0.0.1:{{ mcpRunningPort }} </el-tag>
          <el-tag v-else type="info">已停止</el-tag>
        </div>
      </template>
      <el-form label-width="130px">
        <el-form-item label="启用 MCP 服务">
          <el-switch v-model="config.mcp.enabled" />
          <span class="form-hint"> 只监听本机 127.0.0.1。本工具必须保持运行，Cursor 等才能调用。保存后若 Cursor 看不到工具，请刷新 MCP。 </span>
        </el-form-item>
        <el-form-item label="监听端口">
          <el-input-number v-model="config.mcp.port" :min="1024" :max="65535" />
          <span class="form-hint">绑定失败说明端口被占用，换一个后同步改 mcp.json</span>
        </el-form-item>
        <el-form-item label="执行权限">
          <div style="width: 100%">
            <el-radio-group v-model="config.mcp.permission">
              <el-radio-button value="readonly">只读</el-radio-button>
              <el-radio-button value="stage">仅中转（推荐）</el-radio-button>
              <el-radio-button value="full">完全访问</el-radio-button>
            </el-radio-group>
            <div class="permission-description">
              {{ permissionDescriptions[config.mcp.permission] }}
            </div>
          </div>
        </el-form-item>
        <el-form-item label="允许访问的目标">
          <div style="width: 100%">
            <el-radio-group v-model="targetScope">
              <el-radio-button value="all">所有目标</el-radio-button>
              <el-radio-button value="custom">指定目标</el-radio-button>
            </el-radio-group>
            <div class="form-hint" style="margin-top: 6px">
              「指定目标」时未勾选的一律禁止；下拉框留空等于全部禁止。
            </div>
            <template v-if="targetScope === 'custom'">
              <div class="scope-row">
                <span class="scope-label">后端负载组</span>
                <el-select v-model="config.mcp.allowedBackendGroupIds" multiple collapse-tags placeholder="不选择 = 全部禁止" style="flex: 1">
                  <el-option v-for="group in config.backendGroups" :key="group.id" :label="group.name" :value="group.id" />
                </el-select>
              </div>
              <div class="scope-row">
                <span class="scope-label">前端项目</span>
                <el-select v-model="config.mcp.allowedFrontendTargetIds" multiple collapse-tags placeholder="不选择 = 全部禁止" style="flex: 1">
                  <el-option v-for="target in config.frontendTargets" :key="target.id" :label="target.name" :value="target.id" />
                </el-select>
              </div>
              <div class="scope-row">
                <span class="scope-label">Docker 目标</span>
                <el-select v-model="config.mcp.allowedDockerTargetIds" multiple collapse-tags placeholder="不选择 = 全部禁止" style="flex: 1">
                  <el-option v-for="target in config.dockerTargets" :key="target.id" :label="target.name" :value="target.id" />
                </el-select>
              </div>
            </template>
          </div>
        </el-form-item>
        <el-form-item label="客户端接入配置">
          <div style="width: 100%">
            <pre class="mcp-snippet">{{ mcpJsonSnippet }}</pre>
            <el-button size="small" @click="copyMcpSnippet"> 复制（粘贴到 %USERPROFILE%\.cursor\mcp.json） </el-button>
            <div class="form-hint" style="margin-top: 6px">
              也可写到项目 <code>.cursor\mcp.json</code>。改端口后两边都要改。完整工具说明见「使用说明 → AI 接入」。
            </div>
          </div>
        </el-form-item>
        <el-form-item>
          <el-button type="primary" @click="saveMcpSettings"> 保存 MCP 设置 </el-button>
        </el-form-item>
      </el-form>
    </el-card>

    <el-card class="logging-card" shadow="never">
      <template #header>
        <b>诊断日志</b>
      </template>
      <el-form label-width="130px">
        <el-form-item label="启用诊断日志">
          <el-switch v-model="config.logging!.enabled" />
          <span class="form-hint">默认关闭；开启后记录关键操作，便于提供给 AI 分析</span>
        </el-form-item>
        <el-form-item label="日志目录">
          <el-input :model-value="logDirPath" readonly>
            <template #append>
              <el-button @click="openLogDirectory">打开目录</el-button>
            </template>
          </el-input>
        </el-form-item>
        <el-form-item>
          <el-button type="primary" @click="saveLoggingSettings">保存日志设置</el-button>
          <el-button @click="copyRecentLogs">复制最近日志</el-button>
        </el-form-item>
      </el-form>
    </el-card>

    <el-form label-width="90px" class="config-block" style="margin-top: 16px">
      <el-form-item label="配置文件">
        <el-input :model-value="configPath" readonly>
          <template #append>
            <el-button @click="copyPath">复制路径</el-button>
          </template>
        </el-input>
      </el-form-item>
      <el-form-item label="配置内容">
        <el-input v-model="configText" type="textarea" :rows="20" class="config-editor" spellcheck="false" />
      </el-form-item>
      <el-form-item>
        <el-button type="primary" @click="saveConfigText">校验并保存</el-button>
        <el-button @click="reloadConfig">重新加载</el-button>
      </el-form-item>
    </el-form>
    <el-alert type="warning" :closable="false" title="安全提示：配置中的密码仅保存在本机配置文件中。建议服务器尽量使用私钥认证（在服务器编辑里选择「私钥」）" />
  </div>
</template>

<style scoped>
.view-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  margin-bottom: 12px;
  padding: 12px 14px;
  border: 1px solid var(--app-border, #2a3344);
  border-radius: var(--app-radius, 8px);
  background: var(--app-panel, #151a22);
}
.view-header h2 {
  margin: 0;
}
.mcp-card {
  margin-bottom: 8px;
}
.appearance-card,
.desktop-icon-card,
.ssh-card {
  margin-bottom: 8px;
}
.logging-card {
  margin-bottom: 8px;
}
.ssh-save-button {
  --el-button-text-color: #fff;
  --el-button-bg-color: #14714a;
  --el-button-border-color: #14714a;
  --el-button-hover-bg-color: #197c51;
  --el-button-hover-border-color: #197c51;
  --el-button-active-bg-color: #12633f;
  --el-button-active-border-color: #12633f;
}
.mcp-header {
  display: flex;
  align-items: center;
  gap: 12px;
}
.form-hint {
  margin-left: 12px;
  font-size: 12px;
  color: var(--el-text-color-secondary);
}
.permission-description {
  margin-top: 6px;
  font-size: 12px;
  color: var(--el-text-color-secondary);
  line-height: 1.6;
}
.scope-row {
  display: flex;
  align-items: center;
  gap: 10px;
  margin-top: 10px;
}
.scope-label {
  width: 90px;
  font-size: 13px;
  color: var(--el-text-color-regular);
}
.mcp-snippet {
  background: var(--app-bg, #0f1218);
  border: 1px solid var(--app-border, #2a3344);
  border-radius: var(--app-radius, 8px);
  padding: 10px 14px;
  font-family: Consolas, Menlo, monospace;
  font-size: 12px;
  margin: 0 0 8px;
  line-height: 1.6;
}
.config-block {
  padding: 14px 16px 4px;
  border: 1px solid var(--app-border, #2a3344);
  border-radius: var(--app-radius, 8px);
  background: var(--app-panel, #151a22);
}
.config-editor :deep(textarea) {
  font-family: Consolas, 'Courier New', monospace;
  font-size: 12px;
}
.help-dialog-body {
  max-height: min(70vh, 640px);
  overflow-y: auto;
  padding-right: 4px;
}
</style>
