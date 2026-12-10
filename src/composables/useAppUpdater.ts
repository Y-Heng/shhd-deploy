import { computed, ref, shallowRef } from 'vue'
import { isTauri } from '@tauri-apps/api/core'
import { relaunch } from '@tauri-apps/plugin-process'
import { check, type Update } from '@tauri-apps/plugin-updater'
import { ElMessage, ElMessageBox } from 'element-plus'

const preferenceKey = 'shhd-deploy.auto-download-update'
export const autoDownloadUpdate = ref(localStorage.getItem(preferenceKey) !== 'false')
const pendingUpdate = shallowRef<Update | null>(null)
export const updateVersion = computed(() => pendingUpdate.value?.version)
export const updateStatus = ref<'idle' | 'checking' | 'current' | 'available' | 'downloading' | 'ready' | 'installing'>('idle')
export const updateBusy = computed(() => ['checking', 'downloading', 'installing'].includes(updateStatus.value))
export const updateProgress = ref<number | null>(null)
export const updateError = ref('')

export function setAutoDownloadUpdate(enabled: boolean) {
  autoDownloadUpdate.value = enabled
  localStorage.setItem(preferenceKey, String(enabled))
  if (!enabled) return
  if (updateStatus.value === 'available') void downloadUpdate()
  else if (!pendingUpdate.value) void checkForUpdate(false)
}

export async function checkForUpdate(manual: boolean) {
  if (!isTauri() || updateBusy.value || updateStatus.value === 'ready') return
  updateStatus.value = 'checking'
  updateError.value = ''
  try {
    if (pendingUpdate.value) {
      await pendingUpdate.value.close()
      pendingUpdate.value = null
    }
    pendingUpdate.value = await check({ timeout: 15_000 })
  } catch (error) {
    updateStatus.value = pendingUpdate.value ? 'available' : 'idle'
    updateError.value = `检查更新失败：${error}`
    return
  }
  if (!pendingUpdate.value) {
    updateStatus.value = 'current'
    if (manual) ElMessage.success('已是最新版本')
    return
  }
  updateStatus.value = 'available'
  if (autoDownloadUpdate.value) await downloadUpdate()
}

export async function downloadUpdate() {
  const update = pendingUpdate.value
  if (!update || updateStatus.value !== 'available') return
  updateStatus.value = 'downloading'
  updateProgress.value = null
  updateError.value = ''
  let total: number | undefined
  let downloaded = 0
  try {
    await update.download((event) => {
      if (event.event === 'Started') total = event.data.contentLength
      if (event.event === 'Progress') {
        downloaded += event.data.chunkLength
        if (total) updateProgress.value = Math.min(100, Math.round(downloaded / total * 100))
      }
    }, { timeout: 120_000 })
    updateStatus.value = 'ready'
    ElMessage.success(`v${update.version} 已下载，可在设置中安装`)
  } catch (error) {
    updateStatus.value = 'available'
    updateError.value = `下载或校验更新失败：${error}`
  }
}

export async function installUpdate() {
  const update = pendingUpdate.value
  if (!update || updateStatus.value !== 'ready') return
  updateStatus.value = 'installing'
  updateError.value = ''
  try {
    await ElMessageBox.confirm('安装会关闭应用，并中断正在运行的部署、隧道和 SSH 会话。确认现在安装？', `安装 v${update.version}`, {
      type: 'warning',
      confirmButtonText: '退出并安装',
      cancelButtonText: '稍后',
    })
  } catch {
    updateStatus.value = 'ready'
    return
  }
  try {
    await update.install()
  } catch (error) {
    updateStatus.value = 'available'
    updateError.value = `安装失败，请重新下载更新：${error}`
    return
  }
  // Windows 安装时由 Tauri 退出应用；其他平台安装完成后需重启。
  try {
    await relaunch()
  } catch (error) {
    updateStatus.value = 'idle'
    pendingUpdate.value = null
    updateError.value = `更新已安装，请手动重启：${error}`
  }
}
