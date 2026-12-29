<script setup lang="ts">
/** 主窗口与独立窗口共用的终端画布、缓冲区查找、右键菜单和状态栏。 */
import { computed, nextTick, onMounted, onUnmounted, ref, watch } from "vue";
import { ElMessage } from "element-plus";
import { ArrowDown, ArrowUp, Close, Connection, Search } from "@element-plus/icons-vue";
import { api } from "../api";
import { copyTerminalSelection, pasteTerminalClipboard } from "../sshTerminal";
import type { TerminalConnection } from "../terminalConnection";

const props = defineProps<{ link: TerminalConnection; active: boolean; address: string }>();
const { terminal, fitAddon, searchAddon } = props.link;
const host = ref<HTMLDivElement | null>(null);
const findInput = ref<HTMLInputElement | null>(null);
const finding = ref(false);
const query = ref("");
const matchCase = ref(false);
const wholeWord = ref(false);
const readingHistory = ref(false);
const matchCount = ref(0);
const matchIndex = ref(-1);
const contextMenu = ref<{ x: number; y: number } | null>(null);
const status = computed(() => props.link.status);
// 输入权限始终依照真实状态。这里仅决定何时展开恢复提示和操作按钮。
const displayPhase = computed(() =>
  status.value.phase === "recovering" && !props.link.showRecovery ? "maintaining" : status.value.phase
);
const dimensions = ref("");
let observer: ResizeObserver | undefined;
let resizeTimer: ReturnType<typeof setTimeout> | undefined;
let searchTimer: ReturnType<typeof setTimeout> | undefined;
let frame: number | undefined;
let mounted = false;

const phaseText = computed(() => {
  switch (displayPhase.value) {
    case "connecting": return "正在连接";
    case "maintaining": return "保活中";
    case "recovering": return "正在恢复，输入已暂停";
    case "idle": return "空闲已退出";
    case "closed": return status.value.generation ? "已断开" : "连接失败";
    case "connected": return status.value.keepalive ? "保活中" : "已连接";
  }
});
const results = computed(() => {
  if (!query.value) return "";
  if (!matchCount.value) return "无匹配";
  if (matchIndex.value < 0) return matchCount.value + " 项";
  return (matchIndex.value + 1) + " / " + matchCount.value;
});

/** 只对可见窗口调整 PTY；恢复中也保存尺寸，保证新 shell 以最新宽高启动。 */
function fit(sendSize = false) {
  if (!props.active || !host.value || host.value.clientWidth < 40 || host.value.clientHeight < 40) return;
  fitAddon.fit();
  dimensions.value = terminal.cols + " × " + terminal.rows;
  if (sendSize) sendDimensions();
}

/** 将连续布局变化合并为一次后端尺寸通知。 */
function sendDimensions() {
  clearTimeout(resizeTimer);
  resizeTimer = setTimeout(() => {
    if (!mounted || !props.active || !host.value?.clientWidth) return;
    void api.terminalResize(props.link.sessionId, terminal.cols, terminal.rows).catch(() => {});
  }, 60);
}

/** 避免在 ResizeObserver 回调内同步改变布局。 */
function scheduleFit() {
  if (frame !== undefined) cancelAnimationFrame(frame);
  frame = requestAnimationFrame(() => fit());
}

/** 直接查找 xterm 滚动缓冲区，不访问剪贴板、不向服务器发送查找文本。 */
function search(direction: "previous" | "next" | "incremental") {
  clearTimeout(searchTimer);
  if (!query.value) {
    searchAddon.clearDecorations();
    terminal.clearSelection();
    matchCount.value = 0;
    matchIndex.value = -1;
    return;
  }
  const options = {
    caseSensitive: matchCase.value,
    wholeWord: wholeWord.value,
    incremental: direction === "incremental",
    decorations: {
      matchBackground: "#52442b",
      matchOverviewRuler: "#e4bf72",
      activeMatchBackground: "#38557a",
      activeMatchBorder: "#99c5ff",
      activeMatchColorOverviewRuler: "#99c5ff",
    },
  };
  const found = direction === "previous"
    ? searchAddon.findPrevious(query.value, options)
    : searchAddon.findNext(query.value, options);
  if (!found) {
    matchCount.value = 0;
    matchIndex.value = -1;
  }
}

/** Ctrl+Shift+F 或工具栏打开查找，单行选区可作为预填文本。 */
async function openFind() {
  contextMenu.value = null;
  const selected = terminal.getSelection();
  if (!finding.value && selected && selected.length <= 256 && !/[\r\n]/.test(selected)) query.value = selected;
  finding.value = true;
  await nextTick();
  findInput.value?.select();
  findInput.value?.focus();
  if (query.value) search("incremental");
}

/** 清除高亮并把键盘焦点还给当前终端。 */
function closeFind() {
  clearTimeout(searchTimer);
  finding.value = false;
  searchAddon.clearDecorations();
  terminal.clearSelection();
  if (props.active) terminal.focus();
}

/** 普通缓冲区上滚时才显示返回入口，全屏程序自行管理其滚动行为。 */
function updateHistoryPosition() {
  const buffer = terminal.buffer.active;
  readingHistory.value = buffer.type === "normal" && buffer.viewportY < buffer.baseY;
}

/** 退出查找后重新跟随实时输出，不向远程程序发送按键。 */
function followOutput() {
  if (finding.value) closeFind();
  terminal.scrollToBottom();
  terminal.focus();
}

/** 只复制当前标签的 tmux 接回命令，供用户在同一主机手动使用。 */
async function copyTmuxAttach() {
  const name = status.value.tmuxName;
  if (!name) return;
  try {
    await navigator.clipboard.writeText("tmux attach -t " + name);
    ElMessage.success("已复制 tmux 接回命令");
  } catch {
    ElMessage.warning("无法写入剪贴板，远端会话名为 " + name);
  }
}

/** 将菜单限于当前视口，避免在右下角打开后按钮落在可视区之外。 */
function showContextMenu(event: MouseEvent) {
  contextMenu.value = {
    x: Math.max(4, Math.min(event.clientX, window.innerWidth - 166)),
    y: Math.max(4, Math.min(event.clientY, window.innerHeight - 118)),
  };
}
function hideContextMenu() {
  contextMenu.value = null;
}

/** 手动重试仅唤醒同一后台任务。 */
function retry() {
  void props.link.retry();
  terminal.focus();
}

/** 仅在当前窗口、本标签拥有输出且保活空闲会话时请求恢复，连接层会合并重复唤醒。 */
function wakeIdle() {
  if (props.active && props.link.ownsOutput && status.value.phase === "idle" && status.value.keepalive) {
    void props.link.retry();
  }
}

/** 恢复联网时不必继续等待退避，但不打断可能仍然可用的 SSH。 */
function onOnline() {
  if (props.link.ownsOutput && status.value.phase === "recovering") void props.link.retry();
}

const resultsListener = searchAddon.onDidChangeResults(({ resultIndex, resultCount }) => {
  matchIndex.value = resultIndex;
  matchCount.value = resultCount;
});
const resizeListener = terminal.onResize(sendDimensions);
const scrollListener = terminal.onScroll(updateHistoryPosition);
const bufferListener = terminal.buffer.onBufferChange(updateHistoryPosition);
watch(() => props.link.findRequest, openFind);
watch([query, matchCase, wholeWord], ([text], [previousText]) => {
  // xterm 按关键词缓存高亮，单独切换匹配条件时须显式清除旧计数。
  if (text === previousText) searchAddon.clearDecorations();
  clearTimeout(searchTimer);
  if (finding.value) searchTimer = setTimeout(() => search("incremental"), 80);
});
watch(() => props.active, async active => {
  hideContextMenu();
  if (!active) return;
  wakeIdle();
  await nextTick();
  fit(true);
  if (finding.value) findInput.value?.focus();
  else if (host.value?.clientWidth) terminal.focus();
});
onMounted(() => {
  if (!host.value) return;
  mounted = true;
  terminal.open(host.value);
  fit();
  if (props.active) terminal.focus();
  observer = new ResizeObserver(scheduleFit);
  observer.observe(host.value);
  window.addEventListener("click", hideContextMenu);
  window.addEventListener("blur", hideContextMenu);
  window.addEventListener("online", onOnline);
  window.addEventListener("focus", wakeIdle);
});
onUnmounted(() => {
  mounted = false;
  observer?.disconnect();
  if (frame !== undefined) cancelAnimationFrame(frame);
  clearTimeout(resizeTimer);
  clearTimeout(searchTimer);
  resultsListener.dispose();
  resizeListener.dispose();
  scrollListener.dispose();
  bufferListener.dispose();
  window.removeEventListener("click", hideContextMenu);
  window.removeEventListener("blur", hideContextMenu);
  window.removeEventListener("online", onOnline);
  window.removeEventListener("focus", wakeIdle);
});
</script>

<template>
  <div class="terminal-pane">
    <div class="terminal-frame">
      <div ref="host" class="terminal-container" @click="wakeIdle" @contextmenu.prevent="showContextMenu" />
      <button v-if="readingHistory" type="button" class="term-tool follow-output" @click="followOutput">
        <el-icon><ArrowDown /></el-icon>回到最新
      </button>
      <div v-if="finding" class="term-find" role="search" @keydown.esc.stop.prevent="closeFind">
        <el-icon><Search /></el-icon>
        <input ref="findInput" v-model="query" aria-label="查找终端内容" placeholder="查找终端内容"
          @keydown.enter.stop.prevent="!$event.isComposing && search($event.shiftKey ? 'previous' : 'next')" />
        <span class="result-count" role="status">{{ results }}</span>
        <button type="button" class="term-tool icon-only" title="区分大小写" aria-label="区分大小写" :aria-pressed="matchCase" @click="matchCase = !matchCase">Aa</button>
        <button type="button" class="term-tool icon-only" title="全字匹配" aria-label="全字匹配" :aria-pressed="wholeWord" @click="wholeWord = !wholeWord"><u>ab</u></button>
        <button type="button" class="term-tool icon-only" title="上一个 (Shift+Enter)" aria-label="上一个" :disabled="!query" @click="search('previous')"><el-icon><ArrowUp /></el-icon></button>
        <button type="button" class="term-tool icon-only" title="下一个 (Enter)" aria-label="下一个" :disabled="!query" @click="search('next')"><el-icon><ArrowDown /></el-icon></button>
        <button type="button" class="term-tool icon-only" title="关闭查找 (Esc)" aria-label="关闭查找" @click="closeFind"><el-icon><Close /></el-icon></button>
      </div>
    </div>
    <div class="terminal-status" :class="displayPhase">
      <span class="phase" role="status" :aria-busy="status.phase === 'recovering'"
        :title="status.phase === 'recovering' ? '正在后台恢复连接，输入已暂停' : undefined">
        <el-icon v-if="displayPhase === 'maintaining' || (status.keepalive && status.phase === 'connected')"><Connection /></el-icon>
        <span v-else class="status-dot" />
        {{ phaseText }}
      </span>
      <span v-if="status.phase === 'closed'" class="detail" :title="status.reason">{{ status.reason }}</span>
      <span v-else-if="displayPhase === 'recovering'" class="detail" :title="status.reason">第 {{ status.attempt }} 次尝试</span>
      <span v-else class="detail" :title="address">{{ address }}</span>
      <button v-if="status.tmuxName" type="button" class="tmux-label" aria-label="复制 tmux 接回命令"
        :title="'点击复制接回命令。远端会话 ' + status.tmuxName + '。关闭标签后任务仍会运行，文件传输请使用 SFTP。'"
        @click="copyTmuxAttach">
        tmux · {{ status.tmuxName.slice(7, 15) }}
      </button>
      <span v-else-if="(displayPhase === 'connected' || displayPhase === 'maintaining') && status.generation > 1" class="renewed" title="保活 Bash 会尝试恢复当前目录">新 Shell</span>
      <el-button v-if="status.phase === 'closed' || displayPhase === 'recovering' || status.phase === 'idle'" size="small" type="primary" plain
        title="恢复连接 (Enter)" @click="retry">{{ status.phase === "idle" ? "恢复连接" : status.phase === "closed" ? "重新连接" : "立即重试" }}</el-button>
      <span class="dimensions">{{ dimensions }}</span>
    </div>
    <div v-if="contextMenu" class="term-menu" :style="{ left: contextMenu.x + 'px', top: contextMenu.y + 'px' }">
      <button type="button" @click="copyTerminalSelection(terminal)">复制</button>
      <button type="button" :disabled="link.inputGeneration() === null" @click="pasteTerminalClipboard(terminal, link.inputGeneration, true)">粘贴</button>
      <button type="button" @click="openFind">查找 <kbd>Ctrl+Shift+F</kbd></button>
    </div>
  </div>
</template>

<style scoped>
.terminal-pane, .terminal-frame {
  display: flex;
  flex-direction: column;
  flex: 1;
  min-height: 0;
  min-width: 0;
  position: relative;
}
.terminal-frame {
  background: #1e1e2e;
  overflow: hidden;
  padding: 10px 8px 6px 12px;
}
.terminal-container {
  flex: 1;
  min-height: 0;
  min-width: 0;
}
.terminal-container :deep(.xterm) {
  height: 100%;
  padding: 0;
  line-height: 1;
}
.terminal-container :deep(.xterm .xterm-viewport) { background-color: #1e1e2e; }
.terminal-container :deep(.xterm-rows), .terminal-container :deep(.xterm-rows span) {
  line-height: 1;
}
.terminal-status, .phase, .term-find {
  display: flex;
  align-items: center;
  gap: 6px;
}
.terminal-status {
  height: 32px;
  flex-shrink: 0;
  background: var(--app-panel);
  border-top: 1px solid var(--app-border);
  padding: 0 12px;
  font-size: 12px;
  color: var(--app-muted);
  gap: 12px;
  white-space: nowrap;
}
.phase {
  color: var(--app-accent);
  font-weight: 600;
}
.recovering .phase, .connecting .phase { color: var(--app-warning); }
.closed .phase { color: var(--app-danger); }
.idle .phase { color: var(--app-muted); }
.status-dot {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: currentColor;
}
.detail {
  overflow: hidden;
  white-space: nowrap;
  text-overflow: ellipsis;
}
.dimensions {
  margin-left: auto;
  font-family: Consolas, monospace;
}
.tmux-label {
  padding: 2px 0;
  border: 0;
  background: transparent;
  color: var(--app-accent);
  cursor: pointer;
  font: 12px Consolas, monospace;
}
.tmux-label:hover { text-decoration: underline; }
.follow-output {
  position: absolute;
  z-index: 5;
  right: 30px;
  bottom: 12px;
  box-shadow: var(--app-shadow);
}
.term-find, .term-menu {
  border: 1px solid var(--app-border);
  border-radius: var(--app-radius);
  background: var(--app-panel);
  color: var(--app-text);
  box-shadow: var(--app-shadow);
}
.term-find {
  position: absolute;
  top: 8px;
  right: 12px;
  z-index: 10;
  box-sizing: border-box;
  max-width: calc(100% - 24px);
  gap: 4px;
  padding: 6px 6px 6px 10px;
  font-size: 13px;
}
.term-find:focus-within { border-color: var(--app-accent); }
.term-find input {
  width: 168px;
  min-width: 32px;
  padding: 4px;
  background: transparent;
  outline: none;
  border: none;
  font: inherit;
  color: inherit;
}
.result-count, kbd {
  color: var(--app-muted);
  font-size: 12px;
  white-space: nowrap;
  font-variant-numeric: tabular-nums;
}
.result-count { margin-right: 4px; }
.term-menu {
  position: fixed;
  z-index: 3000;
  padding: 5px;
  width: 146px;
}
.term-menu button {
  display: flex;
  justify-content: space-between;
  width: 100%;
  padding: 7px 8px;
  border: none;
  border-radius: 5px;
  background: none;
  color: inherit;
  font-size: 13px;
  cursor: pointer;
}
.term-menu button:hover:enabled { background: var(--app-accent-dim); color: var(--app-accent); }
.term-menu button:disabled { opacity: .5; cursor: not-allowed; }
</style>
