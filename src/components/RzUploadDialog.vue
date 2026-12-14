<script setup lang="ts">
import { computed, onMounted, ref, shallowRef } from 'vue'
import type { LoadFunction } from 'element-plus'
import { Document, Folder, FolderOpened } from '@element-plus/icons-vue'
import { api } from '../api'
import type { UploadRequest } from '../rzUploadPicker'
import type { LocalDirEntry } from '../types'

const { request } = defineProps<{ request: UploadRequest }>()
const recentKey = 'shhd-deploy.rz-upload-folders'
const recent = ref<string[]>([])
const home = ref('')
const directory = ref('')
const entries = shallowRef<LocalDirEntry[]>([])
const selected = shallowRef(new Set<string>())
const loading = ref(false)
const error = ref('')
const pending = new Map<string, Promise<LocalDirEntry[]>>()
let anchor = ''
let navigation = 0

function parentPath(path: string): string {
  if (path === '/' || /^[a-z]:[\\/]$/i.test(path) || /^\\\\[^\\]+\\[^\\]+\\?$/.test(path)) return ''
  const index = path.startsWith('/') ? path.lastIndexOf('/') : Math.max(path.lastIndexOf('/'), path.lastIndexOf('\\'))
  return index <= 0 || (index === 2 && path[1] === ':') ? path.slice(0, index + 1) : path.slice(0, index)
}

const expanded = computed(() => {
  const paths: string[] = []
  for (let path = directory.value; path; path = parentPath(path)) paths.push(path)
  return paths.reverse()
})

function remember(path: string) {
  recent.value = [path, ...recent.value.filter(item => item !== path)].slice(0, 12)
  try {
    localStorage.setItem(recentKey, JSON.stringify(recent.value))
  } catch {
    // Browsing and uploading still work without persisted folder history.
  }
}

function list(path: string) {
  let result = pending.get(path)
  if (!result) {
    result = api.listLocalDir(path).finally(() => pending.delete(path))
    pending.set(path, result)
  }
  return result
}

async function browse(path: string, record = true) {
  if (path === directory.value && !loading.value && !error.value) return true
  const id = ++navigation
  loading.value = true
  error.value = ''
  try {
    const rows = await list(path)
    if (id !== navigation || request.signal.aborted) return false
    entries.value = rows
    directory.value = path
    selected.value = new Set()
    anchor = ''
    if (record) remember(path)
    return true
  } catch (cause) {
    if (id === navigation) error.value = String(cause)
    return false
  } finally {
    if (id === navigation) loading.value = false
  }
}

const loadTree: LoadFunction = async (node, resolve, reject) => {
  try {
    if (node.level === 0) {
      const roots = await api.listLocalDrives()
      resolve(roots)
    } else {
      resolve((await list(node.data.path)).filter(row => row.isDir))
    }
  } catch (cause) {
    error.value = String(cause)
    reject()
  }
}

function select(row: LocalDirEntry, event: MouseEvent | KeyboardEvent) {
  if (row.isDir || loading.value) return
  const additive = event.ctrlKey || event.metaKey
  const paths = additive ? new Set(selected.value) : new Set<string>()
  const start = event.shiftKey ? entries.value.findIndex(item => item.path === anchor) : -1
  if (start >= 0) {
    const end = entries.value.indexOf(row)
    for (let index = Math.min(start, end); index <= Math.max(start, end); index++) {
      const item = entries.value[index]
      if (!item.isDir) paths.add(item.path)
    }
  } else {
    if (paths.has(row.path)) paths.delete(row.path)
    else paths.add(row.path)
  }
  if (start < 0) anchor = row.path
  selected.value = paths
}

function confirm(paths = [...selected.value]) {
  if (loading.value || !paths.length) return
  remember(directory.value)
  request.finish(paths)
}

function open(row: LocalDirEntry) {
  if (loading.value) return
  if (row.isDir) void browse(row.path)
  else confirm(selected.value.has(row.path) ? [...selected.value] : [row.path])
}

function fileKind(row: LocalDirEntry) {
  if (row.isDir) return '文件夹'
  const index = row.name.lastIndexOf('.')
  return index > 0 && index < row.name.length - 1 ? `${row.name.slice(index + 1).toUpperCase()} 文件` : '文件'
}

function fileSize(bytes: number) {
  if (bytes < 1024) return `${bytes} B`
  const unit = Math.min(3, Math.floor(Math.log(bytes) / Math.log(1024)))
  return `${(bytes / 1024 ** unit).toFixed(1)} ${['B', 'KB', 'MB', 'GB'][unit]}`
}

const date = new Intl.DateTimeFormat(undefined, { dateStyle: 'short', timeStyle: 'short' })

onMounted(async () => {
  try {
    const saved = JSON.parse(localStorage.getItem(recentKey) ?? '[]')
    if (Array.isArray(saved)) recent.value = saved.filter(path => typeof path === 'string').slice(0, 12)
  } catch {
    // Ignore unreadable folder history.
  }
  try {
    home.value = await api.getHomeDir()
    if (navigation || request.signal.aborted) return
    if (!recent.value[0] || !(await browse(recent.value[0], false))) {
      if (navigation <= 1 && !request.signal.aborted) await browse(home.value, false)
    }
  } catch (cause) {
    if (!navigation) error.value = String(cause)
  }
})
</script>

<template>
  <el-dialog
    class="rz-upload-dialog"
    :model-value="true" title="选择上传文件" width="min(900px, calc(100vw - 32px))"
    align-center append-to-body :close-on-click-modal="false" :before-close="() => request.finish([])"
  >
    <div class="rz-picker">
      <section class="rz-pane rz-recent" aria-label="最近打开文件夹">
        <header>最近打开文件夹</header>
        <div class="rz-scroll">
          <button v-for="path in recent" :key="path" type="button" :title="path"
            :class="{ 'is-current': directory === path }" @click="browse(path)">{{ path }}</button>
          <span v-if="!recent.length" class="rz-empty">暂无记录</span>
        </div>
      </section>
      <section class="rz-pane" aria-label="目录树">
        <header>目录树</header>
        <div class="rz-scroll">
          <el-tree lazy highlight-current node-key="path" :load="loadTree" :props="{ label: 'name' }"
            :current-node-key="directory" :default-expanded-keys="expanded" :auto-expand-parent="false"
            :expand-on-click-node="false" @node-click="browse($event.path)">
            <template #default="{ node, data }">
              <span class="rz-tree-label" :title="data.path">
                <el-icon class="rz-folder"><component :is="node.expanded ? FolderOpened : Folder" /></el-icon>
                {{ node.label }}
              </span>
            </template>
          </el-tree>
        </div>
      </section>
      <section class="rz-pane" aria-label="文件列表">
        <header class="rz-location">
          <button type="button" title="上一级" aria-label="上一级" :disabled="!parentPath(directory)" @click="browse(parentPath(directory))">↑</button>
          <button type="button" :disabled="!home" @click="browse(home)">主目录</button>
          <span :title="directory">{{ directory || '选择文件夹' }}</span>
        </header>
        <div class="rz-scroll" :aria-busy="loading">
          <table class="rz-files" aria-label="当前文件夹">
            <thead><tr><th>文件名</th><th>大小</th><th>类型</th><th>修改时间</th></tr></thead>
            <tbody>
              <tr v-for="row in entries" :key="row.path" :class="{ 'is-current': selected.has(row.path) }"
                tabindex="0" @click="select(row, $event)" @dblclick="open(row)"
                @keydown.space.prevent="select(row, $event)" @keydown.enter.prevent="open(row)">
                <td :title="row.name"><el-icon :class="{ 'rz-folder': row.isDir }"><component :is="row.isDir ? Folder : Document" /></el-icon> {{ row.name }}</td>
                <td>{{ row.isDir ? '' : fileSize(row.size) }}</td>
                <td :title="fileKind(row)">{{ fileKind(row) }}</td>
                <td>{{ row.mtime ? date.format(row.mtime * 1000) : '' }}</td>
              </tr>
            </tbody>
          </table>
          <div v-if="loading" class="rz-empty">正在读取文件夹…</div>
          <div v-else-if="!entries.length && directory && !error" class="rz-empty">此文件夹为空</div>
        </div>
      </section>
    </div>
    <p v-if="error" class="rz-error" role="alert">{{ error }}</p>
    <template #footer>
      <div class="rz-footer">
        <span>{{ selected.size ? `已选 ${selected.size} 个文件` : '按住 Ctrl / ⌘ 或 Shift 可多选' }}</span>
        <el-button @click="request.finish([])">取消</el-button>
        <el-button type="primary" :disabled="loading || !selected.size" @click="confirm()">上传</el-button>
      </div>
    </template>
  </el-dialog>
</template>

<style scoped>
:global(.el-dialog.rz-upload-dialog) {
  display: flex;
  flex-direction: column;
  max-height: calc(100vh - 32px);
  padding: 0;
}
:global(.rz-upload-dialog .el-dialog__header) {
  flex: none;
  padding: 11px 50px 11px 16px;
}
:global(.rz-upload-dialog .el-dialog__headerbtn) {
  top: 4px;
  right: 6px;
  width: 36px;
  height: 36px;
}
:global(.rz-upload-dialog .el-dialog__body) {
  display: flex;
  flex-direction: column;
  min-height: 0;
  padding: 12px 16px;
}
:global(.rz-upload-dialog .el-dialog__footer) {
  flex: none;
  padding: 10px 16px;
  background: var(--app-panel);
}
.rz-picker {
  display: grid;
  grid-template-columns: minmax(110px, 1fr) minmax(130px, 1.15fr) minmax(0, 2.35fr);
  grid-template-rows: minmax(0, 1fr);
  gap: 8px;
  height: 420px;
  min-height: 0;
  font-size: 13px;
  color: var(--app-text);
}
.rz-pane {
  display: flex;
  flex-direction: column;
  min-width: 0;
  min-height: 0;
  border: 1px solid var(--app-border);
  background: var(--app-panel);
}
.rz-pane header {
  display: flex;
  flex: none;
  align-items: center;
  gap: 6px;
  min-height: 30px;
  padding: 0 8px;
  border-bottom: 1px solid var(--app-border);
  background: var(--app-panel-2);
  font-weight: 600;
}
.rz-scroll {
  flex: 1;
  min-height: 0;
  overflow: auto;
  overscroll-behavior: contain;
}
.rz-scroll :deep(.el-tree-node__content) { height: 24px; }
.rz-scroll :deep(.el-tree-node.is-current > .el-tree-node__content) {
  background: var(--app-accent-dim);
  color: var(--app-text);
}
.rz-tree-label {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.rz-folder { color: #b17a0c; }
.rz-recent button, .rz-location button {
  background: none;
  color: inherit;
  border: 0;
  cursor: pointer;
}
.rz-location button { flex: none; padding: 1px 3px; }
.rz-location button:disabled { opacity: .45; cursor: default; }
.rz-location span { overflow: hidden; white-space: nowrap; text-overflow: ellipsis; font-weight: 400; }
.rz-recent button {
  display: block;
  width: 100%;
  padding: 4px 8px;
  text-align: left;
  overflow-wrap: anywhere;
}
.rz-files { width: 100%; min-width: 320px; table-layout: fixed; border-spacing: 0; text-align: left; }
.rz-files th, .rz-files td { padding: 3px 6px; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.rz-files th { position: sticky; top: 0; z-index: 1; background: var(--app-panel-2); border-bottom: 1px solid var(--app-border); }
.rz-files th:nth-child(2) { width: 62px; }
.rz-files th:nth-child(3) { width: 65px; }
.rz-files th:nth-child(4) { width: 108px; }
.rz-files tbody tr { cursor: default; user-select: none; }
.rz-files tbody tr:nth-child(even) { background: var(--app-panel-2); }
.rz-files tbody tr.is-current, .rz-recent button.is-current,
.rz-files tbody tr:hover, .rz-recent button:hover { background: var(--app-accent-dim); }
.rz-files tr:focus-visible, .rz-recent button:focus-visible { outline: 1px solid var(--app-accent); outline-offset: -1px; }
.rz-empty, .rz-error { display: block; padding: 8px; }
.rz-empty, .rz-footer span { color: var(--app-muted); }
.rz-error {
  flex: none;
  max-height: 3.5em;
  overflow: auto;
  margin: 4px 0 0;
  color: var(--el-color-danger);
}
.rz-footer { display: flex; align-items: center; gap: 8px; }
.rz-footer span { flex: 1; min-width: 0; font-size: 12px; text-align: left; }
.rz-footer .el-button { flex: none; min-width: 72px; margin-left: 0; }
@media (max-width: 620px) {
  .rz-picker { grid-template-columns: minmax(100px, 1fr) minmax(0, 2fr); grid-template-rows: 92px minmax(0, 1fr); }
  .rz-recent { grid-column: 1 / -1; }
}
</style>
