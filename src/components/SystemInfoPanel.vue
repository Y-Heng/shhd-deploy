<script setup lang="ts">
/**
 * 系统信息监控面板（类似 FinalShell 系统信息）：
 * - 运行时间、负载 (1m, 5m, 15m)
 * - CPU / 内存 / 交换分区 条形进度条
 * - Top 进程列表（按 CPU / 内存排序切换，展示 PID、CPU%、内存占用、进程命令）
 * - 实时网络流量收发速率与波形历史图、网卡选择
 * - 磁盘挂载列表与可用/总空间占比
 */
import { computed, onMounted, onUnmounted, ref, watch } from 'vue'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'
import { ElMessage } from 'element-plus'
import { Refresh, Warning } from '@element-plus/icons-vue'
import { api } from '../api'
import type { SystemStats } from '../types'

const props = defineProps<{
  serverId: string
  serverHost: string
  active: boolean
}>()

const stats = ref<SystemStats | null>(null)
const loading = ref(false)
const errorMsg = ref('')
const processSort = ref<'cpu' | 'mem'>('cpu')
const selectedNetwork = ref<string>('all')
const networkHistory = ref<{ rx: number; tx: number }[]>([])
const MAX_HISTORY = 40

let unlistenStats: UnlistenFn | null = null
let unlistenError: UnlistenFn | null = null
let disposed = false
let refreshId = 0

function formatBytes(bytes: number): string {
  if (bytes <= 0 || isNaN(bytes)) return '0 B'
  const k = 1024
  const sizes = ['B', 'K', 'M', 'G', 'T']
  const i = Math.floor(Math.log(bytes) / Math.log(k))
  const idx = Math.min(i, sizes.length - 1)
  return `${(bytes / Math.pow(k, idx)).toFixed(idx === 0 ? 0 : 1)}${sizes[idx]}`
}

function formatSpeed(bytesPerSec: number): string {
  if (bytesPerSec <= 0 || isNaN(bytesPerSec)) return '0 B/s'
  const k = 1024
  const sizes = ['B/s', 'KB/s', 'MB/s', 'GB/s']
  const i = Math.floor(Math.log(bytesPerSec) / Math.log(k))
  const idx = Math.min(i, sizes.length - 1)
  return `${(bytesPerSec / Math.pow(k, idx)).toFixed(1)}${sizes[idx]}`
}

const sortedProcesses = computed(() => {
  if (!stats.value?.topProcesses) return []
  const procs = [...stats.value.topProcesses]
  if (processSort.value === 'cpu') {
    return procs.sort((a, b) => b.cpuPercent - a.cpuPercent)
  } else {
    return procs.sort((a, b) => b.memoryBytes - a.memoryBytes)
  }
})

const currentNetwork = computed(() => {
  if (!stats.value?.networks || stats.value.networks.length === 0) {
    return {
      rxSpeed: stats.value?.rxSpeedBytes ?? 0,
      txSpeed: stats.value?.txSpeedBytes ?? 0
    }
  }
  if (selectedNetwork.value === 'all') {
    return {
      rxSpeed: stats.value.rxSpeedBytes,
      txSpeed: stats.value.txSpeedBytes
    }
  }
  const iface = stats.value.networks.find(n => n.name === selectedNetwork.value)
  return {
    rxSpeed: iface?.rxSpeedBytes ?? 0,
    txSpeed: iface?.txSpeedBytes ?? 0
  }
})

// 计算折线图 SVG points
const networkChartPoints = computed(() => {
  if (networkHistory.value.length < 2) return { rxPoints: '', txPoints: '', maxSpeed: 1024 }
  let max = 1024 // 至少 1KB/s
  for (const h of networkHistory.value) {
    if (h.rx > max) max = h.rx
    if (h.tx > max) max = h.tx
  }

  const width = 280
  const height = 55
  const step = width / (MAX_HISTORY - 1)
  const offset = (MAX_HISTORY - networkHistory.value.length) * step

  const rxCoords = networkHistory.value.map((h, index) => {
    const x = offset + index * step
    const y = height - (h.rx / max) * (height - 6) - 3
    return `${x.toFixed(1)},${y.toFixed(1)}`
  })

  const txCoords = networkHistory.value.map((h, index) => {
    const x = offset + index * step
    const y = height - (h.tx / max) * (height - 6) - 3
    return `${x.toFixed(1)},${y.toFixed(1)}`
  })

  return {
    rxPoints: rxCoords.join(' '),
    txPoints: txCoords.join(' '),
    maxSpeed: max
  }
})

/** 复制当前主机地址，剪贴板被拒绝时保留可选中的文本。 */
async function copyIp() {
  if (!props.serverHost) return
  try {
    await navigator.clipboard.writeText(props.serverHost)
    ElMessage.success('已复制主机地址')
  } catch {
    ElMessage.warning('无法访问剪贴板，请手动选择地址复制')
  }
}

/** 只消费当前服务器最新一次手动刷新的结果，防止切换标签后覆盖新主机。 */
async function refreshOnce() {
  if (!props.serverId || !props.active) return
  const id = ++refreshId
  loading.value = true
  errorMsg.value = ''
  try {
    const s = await api.getSystemStats(props.serverId)
    if (disposed || id !== refreshId) return
    stats.value = s
    pushHistory(currentNetwork.value.rxSpeed, currentNetwork.value.txSpeed)
  } catch (e) {
    if (id === refreshId) errorMsg.value = String(e)
  } finally {
    if (id === refreshId) loading.value = false
  }
}

function pushHistory(rx: number, tx: number) {
  networkHistory.value.push({ rx: Math.max(0, rx), tx: Math.max(0, tx) })
  if (networkHistory.value.length > MAX_HISTORY) {
    networkHistory.value.shift()
  }
}

const listening = ref(false)
const monitoredId = computed(() => listening.value && props.active ? props.serverId : '')
let monitoring = Promise.resolve()

/** 依次停旧主机、开新主机，避免标签切换或断线时留下后台轮询。首次采样由后台立即推送。 */
function changeMonitor(next: string, previous: string) {
  refreshId++
  loading.value = false
  monitoring = monitoring.then(async () => {
    if (previous) await api.stopSystemMonitor(previous)
    if (next && !disposed && next === monitoredId.value) await api.startSystemMonitor(next, 2)
  }).catch(error => {
    if (!disposed && next === monitoredId.value) errorMsg.value = String(error)
  })
}
watch(monitoredId, changeMonitor)
watch(() => props.serverId, () => {
  stats.value = null
  networkHistory.value = []
  selectedNetwork.value = 'all'
  errorMsg.value = ''
})
watch(selectedNetwork, () => { networkHistory.value = [] })

onMounted(async () => {
  unlistenStats = await listen<SystemStats>('sysinfo-stats', (event) => {
    if (event.payload.serverId === monitoredId.value) {
      stats.value = event.payload
      pushHistory(currentNetwork.value.rxSpeed, currentNetwork.value.txSpeed)
      errorMsg.value = ''
    }
  })
  if (disposed) return unlistenStats()

  unlistenError = await listen<{ serverId: string; error: string }>('sysinfo-error', (event) => {
    if (event.payload.serverId === monitoredId.value) {
      errorMsg.value = event.payload.error
    }
  })

  if (disposed) return unlistenError()
  listening.value = true
})

onUnmounted(() => {
  disposed = true
  if (unlistenStats) unlistenStats()
  if (unlistenError) unlistenError()
  changeMonitor('', monitoredId.value)
})
</script>

<template>
  <div class="sysinfo-panel">
    <!-- 顶部状态栏 -->
    <div class="sysinfo-header">
      <div class="sysinfo-sync">
        <span class="sync-dot" :class="{ live: active && !errorMsg && stats }" />
        <span class="sync-title">{{ !active ? '同步已暂停' : errorMsg ? '同步失败' : stats ? '实时监控' : '正在获取系统信息' }}</span>
      </div>
      <div class="sysinfo-actions">
        <button type="button" class="term-tool icon-only" title="手动刷新" aria-label="手动刷新" :disabled="!active || loading" @click="refreshOnce">
          <el-icon :class="{ 'is-loading': loading }"><Refresh /></el-icon>
        </button>
      </div>
    </div>

    <!-- IP 与基础信息 -->
    <div class="sysinfo-ip-bar">
      <span class="ip-label">主机</span>
      <span class="ip-val" :title="serverHost">{{ serverHost }}</span>
      <button type="button" class="copy-link-btn" title="复制主机地址" @click="copyIp">
        复制
      </button>
    </div>

    <div v-if="errorMsg" class="sysinfo-error">
      <el-icon><Warning /></el-icon>
      <span>{{ errorMsg }}</span>
    </div>

    <div class="sysinfo-scroll-body">
      <!-- 运行时间与负载 -->
      <div class="info-section">
        <div class="info-label-val">
          <span class="info-label">运行</span>
          <span class="info-val">{{ stats?.uptimeDisplay || '0 天' }}</span>
        </div>
        <div class="info-label-val">
          <span class="info-label">负载</span>
          <span class="info-val">{{ stats ? `${stats.load1.toFixed(2)}, ${stats.load5.toFixed(2)}, ${stats.load15.toFixed(2)}` : '0.00, 0.00, 0.00' }}</span>
        </div>
      </div>

      <!-- CPU / 内存 / 交换 进度条卡片 -->
      <div class="metrics-cards">
        <!-- CPU -->
        <div class="metric-row">
          <span class="metric-name">CPU</span>
          <div class="metric-track">
            <div
              class="metric-fill cpu-fill"
              :style="{ width: `${Math.min(100, Math.max(0, stats?.cpuPercent ?? 0))}%` }"
            >
              <span v-if="(stats?.cpuPercent ?? 0) >= 15" class="metric-inner-text">{{ (stats?.cpuPercent ?? 0).toFixed(0) }}%</span>
            </div>
            <span v-if="(stats?.cpuPercent ?? 0) < 15" class="metric-outer-text">{{ (stats?.cpuPercent ?? 0).toFixed(0) }}%</span>
          </div>
        </div>

        <!-- 内存 -->
        <div class="metric-row">
          <span class="metric-name">内存</span>
          <div class="metric-track">
            <div
              class="metric-fill mem-fill"
              :style="{ width: `${Math.min(100, Math.max(0, stats?.memoryPercent ?? 0))}%` }"
            >
              <span v-if="(stats?.memoryPercent ?? 0) >= 15" class="metric-inner-text">{{ (stats?.memoryPercent ?? 0).toFixed(0) }}%</span>
            </div>
            <span class="metric-right-label">
              {{ formatBytes(stats?.memoryUsed ?? 0) }} / {{ formatBytes(stats?.memoryTotal ?? 0) }}
            </span>
          </div>
        </div>

        <!-- 交换分区 -->
        <div class="metric-row">
          <span class="metric-name">交换</span>
          <div class="metric-track">
            <div
              class="metric-fill swap-fill"
              :style="{ width: `${Math.min(100, Math.max(0, stats?.swapPercent ?? 0))}%` }"
            >
              <span v-if="(stats?.swapPercent ?? 0) >= 15" class="metric-inner-text">{{ (stats?.swapPercent ?? 0).toFixed(0) }}%</span>
            </div>
            <span class="metric-right-label">
              {{ formatBytes(stats?.swapUsed ?? 0) }} / {{ formatBytes(stats?.swapTotal ?? 0) }}
            </span>
          </div>
        </div>
      </div>

      <!-- 进程排行表格 -->
      <div class="proc-section">
        <div class="proc-table-header">
          <button type="button" :aria-pressed="processSort === 'mem'"
            class="proc-col mem-col"
            :class="{ active: processSort === 'mem' }"
            @click="processSort = 'mem'"
          >
            内存
          </button>
          <button type="button" :aria-pressed="processSort === 'cpu'"
            class="proc-col cpu-col"
            :class="{ active: processSort === 'cpu' }"
            @click="processSort = 'cpu'"
          >
            CPU
          </button>
          <div class="proc-col cmd-col">命令</div>
        </div>

        <div class="proc-table-body">
          <div v-if="sortedProcesses.length === 0" class="proc-empty">
            暂无进程数据
          </div>
          <div
            v-for="proc in sortedProcesses"
            :key="proc.pid"
            class="proc-row"
            :title="`PID: ${proc.pid}\nCPU: ${proc.cpuPercent.toFixed(1)}%\n内存: ${proc.memoryDisplay}\n命令: ${proc.name}`"
          >
            <div class="proc-cell mem-cell">{{ proc.memoryDisplay }}</div>
            <div class="proc-cell cpu-cell">
              <span class="cpu-badge" :class="{ high: proc.cpuPercent > 50 }">
                {{ proc.cpuPercent.toFixed(1) }}
              </span>
            </div>
            <div class="proc-cell cmd-cell">{{ proc.name }}</div>
          </div>
        </div>
      </div>

      <!-- 网络折线图与速率 -->
      <div class="network-section">
        <div class="net-header">
          <div class="net-rates">
            <span class="rate-up" title="上传速率">
              ↑{{ formatSpeed(currentNetwork.txSpeed) }}
            </span>
            <span class="rate-down" title="下载速率">
              ↓{{ formatSpeed(currentNetwork.rxSpeed) }}
            </span>
          </div>
          <div class="net-select-wrap">
            <select v-model="selectedNetwork" class="net-select" aria-label="网络接口">
              <option value="all">全部网卡</option>
              <option v-for="net in stats?.networks" :key="net.name" :value="net.name">
                {{ net.name }}
              </option>
            </select>
          </div>
        </div>

        <!-- 速率曲线 SVG 图表 -->
        <div class="net-chart-container">
          <div class="chart-max-label">{{ formatSpeed(networkChartPoints.maxSpeed) }}</div>
          <svg class="net-svg-chart" viewBox="0 0 280 55" preserveAspectRatio="none">
            <!-- 网格线 -->
            <line x1="0" y1="18" x2="280" y2="18" stroke="var(--app-border)" stroke-dasharray="3,3" />
            <line x1="0" y1="36" x2="280" y2="36" stroke="var(--app-border)" stroke-dasharray="3,3" />

            <!-- 上传 TX 折线 (橙红) -->
            <polyline
              v-if="networkChartPoints.txPoints"
              fill="none"
              stroke="var(--app-danger)"
              stroke-width="1.5"
              stroke-linecap="round"
              stroke-linejoin="round"
              :points="networkChartPoints.txPoints"
            />
            <!-- 下载 RX 折线 (绿色) -->
            <polyline
              v-if="networkChartPoints.rxPoints"
              fill="none"
              stroke="var(--app-accent)"
              stroke-width="1.5"
              stroke-linecap="round"
              stroke-linejoin="round"
              :points="networkChartPoints.rxPoints"
            />
          </svg>
        </div>
      </div>

      <!-- 磁盘挂载列表 -->
      <div class="disk-section">
        <div class="disk-table-header">
          <div class="disk-col path-col">路径</div>
          <div class="disk-col size-col">可用/大小</div>
        </div>
        <div class="disk-table-body">
          <div v-if="!stats?.disks?.length" class="disk-empty">
            暂无挂载点数据
          </div>
          <div
            v-for="disk in stats?.disks"
            :key="disk.mountPoint"
            class="disk-row"
            :title="`文件系统: ${disk.filesystem}\n挂载点: ${disk.mountPoint}\n已用: ${formatBytes(disk.usedBytes)} (${disk.usePercent.toFixed(1)}%)\n可用: ${formatBytes(disk.freeBytes)}\n总容量: ${formatBytes(disk.totalBytes)}`"
          >
            <div class="disk-cell path-cell">
              <span class="mount-name">{{ disk.mountPoint }}</span>
            </div>
            <div class="disk-cell size-cell">
              <span class="avail-text">{{ formatBytes(disk.freeBytes) }}</span>
              <span class="sep">/</span>
              <span class="total-text">{{ formatBytes(disk.totalBytes) }}</span>
            </div>
            <!-- 磁盘使用率背景微进度条 -->
            <div
              class="disk-percent-bg"
              :style="{ width: `${Math.min(100, disk.usePercent)}%` }"
              :class="{ warn: disk.usePercent > 80, danger: disk.usePercent > 90 }"
            />
          </div>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.sysinfo-panel {
  display: flex;
  flex-direction: column;
  height: 100%;
  width: 100%;
  background: var(--app-panel, #181c24);
  color: var(--app-text, #d8dee9);
  font-size: 12px;
  user-select: none;
}

.sysinfo-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 8px 12px;
  border-bottom: 1px solid var(--app-border, #2d3446);
  flex-shrink: 0;
}

.sysinfo-sync {
  display: flex;
  align-items: center;
  gap: 6px;
  font-weight: 600;
  font-size: 13px;
}

.sync-dot {
  width: 8px;
  height: 8px;
  border-radius: 50%;
  background: var(--app-muted);
}

.sync-dot.live {
  background: var(--app-accent);
}

.sysinfo-ip-bar {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 6px 12px;
  border-bottom: 1px solid var(--app-border, #2d3446);
  background: var(--app-panel-2);
  flex-shrink: 0;
}

.ip-label {
  flex-shrink: 0;
  color: var(--app-muted, #8b9bb4);
  font-weight: 600;
}

.ip-val {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  user-select: text;
  font-family: monospace;
  font-weight: 500;
  color: var(--app-text);
}

.copy-link-btn {
  flex-shrink: 0;
  margin-left: auto;
  border: none;
  background: transparent;
  color: var(--app-accent);
  cursor: pointer;
  font-size: 12px;
}

.copy-link-btn:hover {
  text-decoration: underline;
}

.sysinfo-error {
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 6px 12px;
  background: var(--el-color-danger-light-9);
  color: var(--app-danger);
  font-size: 12px;
  border-bottom: 1px solid var(--el-color-danger-light-7);
  flex-shrink: 0;
}

.sysinfo-scroll-body {
  flex: 1;
  overflow-y: auto;
  padding: 8px 10px;
  display: flex;
  flex-direction: column;
  gap: 12px;
}
.sysinfo-scroll-body > * { flex-shrink: 0; }

/* 运行时间与负载 */
.info-section {
  display: flex;
  flex-direction: column;
  gap: 4px;
  padding-bottom: 8px;
  border-bottom: 1px solid var(--app-border, #2d3446);
}

.info-label-val {
  display: flex;
  justify-content: space-between;
  align-items: center;
  font-size: 12px;
}

.info-label {
  color: var(--app-muted, #8b9bb4);
}

.info-val {
  font-family: monospace;
  font-weight: 600;
  color: var(--app-text);
}

/* CPU / 内存 / 交换卡片 */
.metrics-cards {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.metric-row {
  display: flex;
  align-items: center;
  gap: 8px;
}

.metric-name {
  width: 32px;
  color: var(--app-muted, #8b9bb4);
  font-size: 12px;
  flex-shrink: 0;
}

.metric-track {
  flex: 1;
  position: relative;
  height: 20px;
  background: var(--app-panel-2);
  border: 1px solid var(--app-border, #2d3446);
  border-radius: 4px;
  overflow: hidden;
  display: flex;
  align-items: center;
}

.metric-fill {
  box-sizing: border-box;
  height: 100%;
  display: flex;
  align-items: center;
  transition: width 0.3s ease;
}

.cpu-fill {
  background: var(--el-color-primary-light-8);
}

.mem-fill {
  background: var(--el-color-warning-light-8);
}

.swap-fill {
  background: var(--el-color-warning-light-8);
}

.metric-inner-text {
  font-size: 11px;
  font-weight: 700;
  padding-left: 6px;
  color: var(--app-text);
  white-space: nowrap;
}

.metric-outer-text {
  font-size: 11px;
  font-weight: 700;
  color: var(--app-muted);
  padding-left: 6px;
  white-space: nowrap;
}

.metric-right-label {
  position: absolute;
  right: 6px;
  font-size: 11px;
  font-family: monospace;
  color: var(--app-text);
}

/* 进程排行 */
.proc-section {
  border: 1px solid var(--app-border, #2d3446);
  border-radius: 4px;
  overflow: hidden;
  background: var(--app-panel);
}

.proc-table-header {
  display: flex;
  background: var(--app-panel-2);
  border-bottom: 1px solid var(--app-border, #2d3446);
  font-size: 12px;
  font-weight: 600;
}

.proc-col {
  box-sizing: border-box;
  border: 0;
  background: transparent;
  font: inherit;
  padding: 4px 6px;
  cursor: pointer;
  display: flex;
  align-items: center;
  color: var(--app-muted, #8b9bb4);
}

button.proc-col:hover, .proc-col.active {
  color: var(--app-accent);
  background: var(--app-accent-dim);
}

.proc-col.active {
  box-shadow: inset 0 -2px var(--app-accent);
}

.mem-col {
  width: 60px;
  border-right: 1px solid var(--app-border, #2d3446);
}

.cpu-col {
  width: 50px;
  border-right: 1px solid var(--app-border, #2d3446);
}

.cmd-col {
  flex: 1;
  cursor: default;
}

.proc-table-body {
  max-height: 280px;
  min-height: 140px;
  overflow-y: auto;
}

.proc-empty {
  padding: 12px;
  text-align: center;
  color: var(--app-muted, #8b9bb4);
  font-size: 12px;
}

.proc-row {
  display: flex;
  align-items: center;
  font-size: 12px;
  border-bottom: 1px solid var(--app-border);
}

.proc-row:hover {
  background: var(--app-panel-2);
}

.proc-cell {
  box-sizing: border-box;
  padding: 3px 6px;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
  font-family: monospace;
}

.mem-cell {
  width: 60px;
  color: var(--app-muted);
}

.cpu-cell {
  width: 50px;
  color: var(--app-accent);
}

.cpu-badge.high {
  color: var(--app-danger);
  font-weight: 700;
}

.cmd-cell {
  flex: 1;
  color: var(--app-text);
}

/* 网络区域 */
.network-section {
  border: 1px solid var(--app-border, #2d3446);
  border-radius: 4px;
  padding: 8px;
  background: var(--app-panel);
}

.net-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  margin-bottom: 6px;
}

.net-rates {
  display: flex;
  align-items: center;
  gap: 8px;
  font-family: monospace;
  font-size: 12px;
  font-weight: 600;
}

.rate-up {
  color: var(--app-danger);
}

.rate-down {
  color: var(--app-accent);
}

.net-select {
  background: var(--app-panel-2);
  border: 1px solid var(--app-border, #2d3446);
  color: var(--app-text, #cbd5e1);
  font-size: 12px;
  padding: 2px 4px;
  border-radius: 3px;
  outline-color: var(--app-accent);
}

.net-chart-container {
  position: relative;
  height: 55px;
  width: 100%;
  background: var(--app-panel-2);
  border: 1px solid var(--app-border);
  border-radius: 3px;
}

.chart-max-label {
  position: absolute;
  top: 2px;
  left: 4px;
  font-size: 11px;
  color: var(--app-muted);
  font-family: monospace;
}

.net-svg-chart {
  width: 100%;
  height: 100%;
}

/* 磁盘挂载区域 */
.disk-section {
  border: 1px solid var(--app-border, #2d3446);
  border-radius: 4px;
  overflow: hidden;
  background: var(--app-panel);
}

.disk-table-header {
  display: flex;
  justify-content: space-between;
  background: var(--app-panel-2);
  border-bottom: 1px solid var(--app-border, #2d3446);
  padding: 4px 8px;
  font-size: 12px;
  font-weight: 600;
  color: var(--app-muted, #8b9bb4);
}

.disk-table-body {
  display: flex;
  flex-direction: column;
}

.disk-empty {
  padding: 12px;
  text-align: center;
  color: var(--app-muted, #8b9bb4);
  font-size: 12px;
}

.disk-row {
  position: relative;
  display: flex;
  justify-content: space-between;
  align-items: center;
  padding: 5px 8px;
  border-bottom: 1px solid var(--app-border);
  font-size: 12px;
}

.disk-cell {
  position: relative;
  z-index: 1;
}

.path-cell {
  font-family: monospace;
  color: var(--app-text);
  max-width: 130px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.size-cell {
  font-family: monospace;
  color: var(--app-muted);
}

.avail-text {
  color: var(--app-accent);
  font-weight: 600;
}

.sep {
  margin: 0 2px;
  color: var(--app-muted);
}

.total-text {
  color: var(--app-text);
}

.disk-percent-bg {
  position: absolute;
  top: 0;
  left: 0;
  bottom: 0;
  background: var(--app-accent-dim);
  pointer-events: none;
  transition: width 0.3s ease;
}

.disk-percent-bg.warn {
  background: var(--el-color-warning-light-9);
}

.disk-percent-bg.danger {
  background: var(--el-color-danger-light-9);
}
</style>
