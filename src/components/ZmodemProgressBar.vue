<script setup lang="ts">
import { computed } from 'vue';
import type { ZmodemProgress } from '../zmodem';

const { progress } = defineProps<{ progress: ZmodemProgress }>();
defineEmits<{ cancel: [] }>();

const percent = computed(() => {
  if (progress.total === null) return null;
  if (progress.total === 0) return progress.status === '保存完成' || progress.status === '等待远端确认' ? 100 : 0;
  return Math.min(100, Math.floor(progress.bytes / progress.total * 100));
});

function size(bytes: number) {
  if (bytes < 1024) return `${bytes} B`;
  const units = ['B', 'KiB', 'MiB', 'GiB'];
  const unit = Math.min(3, Math.floor(Math.log2(bytes) / 10));
  return `${(bytes / 1024 ** unit).toFixed(1)} ${units[unit]}`;
}
</script>

<template>
  <section class="zmodem-progress" aria-label="ZMODEM 文件传输">
    <div class="transfer-info">
      <div class="transfer-details">
        <strong>{{ progress.direction === 'upload' ? 'rz 上传' : 'sz 下载' }}</strong>
        <span class="filename" :title="progress.name">{{ progress.name }}</span>
        <span v-if="progress.total !== null" class="size">{{ size(progress.bytes) }} / {{ size(progress.total) }}</span>
        <span v-else-if="progress.bytes > 0" class="size">{{ size(progress.bytes) }}</span>
        <span class="status">{{ progress.status }}</span>
      </div>
      <el-progress v-if="percent !== null" :percentage="percent" :stroke-width="6" />
    </div>
    <el-button size="small" @click="$emit('cancel')">取消传输</el-button>
  </section>
</template>

<style scoped>
.zmodem-progress {
  display: flex;
  align-items: center;
  gap: 16px;
  padding: 8px 12px;
  background: var(--app-panel);
  border-bottom: 1px solid var(--app-border);
  color: var(--app-text);
}
.transfer-info { flex: 1; min-width: 0; }
.transfer-details { display: flex; align-items: baseline; gap: 10px; font-size: 12px; }
.filename { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
strong, .size, .status { white-space: nowrap; }
.size, .status { color: var(--app-muted); }
</style>
