<script setup lang="ts">
import { ref } from 'vue'
import { Link, MagicStick, TopRight } from '@element-plus/icons-vue'
import { isTauri } from '@tauri-apps/api/core'
import { openUrl } from '@tauri-apps/plugin-opener'
import { ElMessage } from 'element-plus'
import { version } from '../../package.json'
import releaseNotes from '../releaseNotes.json'

const showUpdates = ref(false)
const releasesUrl = 'https://github.com/Y-Heng/shhd-deploy/releases'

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
      <div class="about-heading">
        <img src="/favicon.png" alt="" width="36" height="36" />
        <div>
          <b>KurumiDeploy</b>
          <div class="about-version">版本 v{{ version }}</div>
        </div>
      </div>
    </template>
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
