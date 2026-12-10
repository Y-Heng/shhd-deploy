<script setup lang="ts">
import { ref } from 'vue'
import { Link, MagicStick, Refresh, TopRight } from '@element-plus/icons-vue'
import { isTauri } from '@tauri-apps/api/core'
import { openUrl } from '@tauri-apps/plugin-opener'
import { ElMessage } from 'element-plus'
import { version } from '../../package.json'
import releaseNotes from '../releaseNotes.json'
import {
  autoDownloadUpdate, checkForUpdate, downloadUpdate, installUpdate, setAutoDownloadUpdate,
  updateBusy, updateError, updateProgress, updateStatus, updateVersion,
} from '../composables/useAppUpdater'

const showUpdates = ref(false)
const releasesUrl = 'https://github.com/Y-Heng/shhd-deploy/releases'
const canCheck = isTauri()

async function openRelease(url: string) {
  if (!isTauri()) {
    window.open(url, '_blank', 'noopener,noreferrer')
    return
  }
  try {
    await openUrl(url)
  } catch (error) {
    ElMessage.error(`无法打开 GitHub：${error}`)
  }
}
</script>

<template>
  <el-card class="about-card" shadow="never">
    <template #header>
      <div class="about-header">
        <div class="about-heading">
          <img src="/favicon.png" alt="" width="36" height="36" />
          <div>
            <b>KurumiDeploy</b>
            <div class="about-version">版本 v{{ version }}</div>
          </div>
        </div>
        <el-button
          size="small"
          :icon="Refresh"
          :loading="updateStatus === 'checking'"
          :disabled="!canCheck || updateBusy || updateStatus === 'ready'"
          @click="checkForUpdate(true)"
        >检查更新</el-button>
      </div>
    </template>
    <div class="about-update-settings">
      <div class="about-header">
        <span>自动下载更新</span>
        <el-switch
          aria-label="自动下载更新"
          :model-value="autoDownloadUpdate"
          :disabled="!canCheck"
          @change="setAutoDownloadUpdate($event === true)"
        />
      </div>
      <div class="about-version">默认开启，启动时检查并下载新版本，安装前需确认。设置仅保存在本机。</div>
      <div v-if="updateError" class="update-error" role="alert">{{ updateError }}</div>
      <div v-if="updateVersion" class="about-header update-result" aria-live="polite">
        <span v-if="updateStatus === 'downloading'">正在下载 v{{ updateVersion }}…</span>
        <span v-else-if="updateStatus === 'ready'">v{{ updateVersion }} 已下载</span>
        <span v-else-if="updateStatus === 'installing'">正在准备安装 v{{ updateVersion }}…</span>
        <span v-else>发现新版本 v{{ updateVersion }}</span>
        <el-button v-if="updateStatus === 'available'" size="small" type="primary" @click="downloadUpdate">下载更新</el-button>
        <el-button v-if="updateStatus === 'ready'" size="small" type="primary" @click="installUpdate">安装更新</el-button>
      </div>
      <div v-else-if="updateStatus === 'current'" class="about-version" role="status">已是最新版本</div>
      <el-progress v-if="updateStatus === 'downloading'" :percentage="updateProgress ?? 0" :indeterminate="updateProgress === null" :show-text="updateProgress !== null" />
    </div>
    <el-button size="small" :icon="MagicStick" @click="showUpdates = true">最近更新</el-button>
    <el-button size="small" :icon="Link" @click="openRelease(releasesUrl)">GitHub Releases</el-button>
  </el-card>

  <el-dialog v-model="showUpdates" title="最近更新" width="min(480px, calc(100vw - 32px))" align-center append-to-body>
    <template #header="{ titleId, titleClass }">
      <h2 :id="titleId" :class="[titleClass, 'updates-title']">
        <el-icon><MagicStick /></el-icon>
        最近更新
      </h2>
    </template>
    <div class="release-list">
      <section v-for="release in releaseNotes" :key="release.version" class="release-entry">
        <div class="release-heading">
          <h3>v{{ release.version }}</h3>
          <el-button
            link
            :icon="TopRight"
            :aria-label="`查看 v${release.version} 的发布详情`"
            @click="openRelease(`${releasesUrl}/tag/v${release.version}`)"
          >详情</el-button>
        </div>
        <ul>
          <li v-for="change in release.changes" :key="change.text">
            <el-tag size="small" :type="change.kind === '新增' ? 'success' : 'info'">{{ change.kind }}</el-tag>
            <span>{{ change.text }}</span>
          </li>
        </ul>
      </section>
    </div>
    <template #footer>
      <el-button @click="openRelease(releasesUrl)">查看完整更新内容</el-button>
      <el-button type="primary" @click="showUpdates = false">知道了</el-button>
    </template>
  </el-dialog>
</template>

<style scoped>
.about-card {
  margin-bottom: 8px;
}
.about-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
}
.about-update-settings {
  padding-bottom: 14px;
  margin-bottom: 14px;
  border-bottom: 1px solid var(--app-border);
  font-size: 14px;
}
.update-result,
.update-error {
  margin-top: 10px;
}
.update-error {
  color: var(--el-color-danger);
  overflow-wrap: anywhere;
}
.about-heading,
.updates-title,
.release-heading {
  display: flex;
  align-items: center;
  gap: 10px;
}
.about-version {
  margin-top: 3px;
  color: var(--app-muted);
  font-size: 12px;
}
.updates-title,
.release-heading h3 {
  margin: 0;
  font-weight: 600;
}
.release-list {
  max-height: 55vh;
  overflow-y: auto;
}
.release-entry + .release-entry {
  margin-top: 18px;
  padding-top: 16px;
  border-top: 1px solid var(--app-border);
}
.release-heading {
  justify-content: space-between;
  margin-bottom: 8px;
}
.release-heading h3 {
  font-size: 14px;
  color: var(--app-text);
}
.release-entry ul {
  display: grid;
  gap: 8px;
  margin: 0;
  padding: 0;
  list-style: none;
}
.release-entry li {
  display: flex;
  align-items: flex-start;
  gap: 8px;
  line-height: 1.5;
}
.release-entry li .el-tag {
  flex: none;
}
</style>
