<script setup lang="ts">
/** SSH 终端独立窗口：复用同一会话，可切 SFTP */
import { nextTick, onMounted, onUnmounted, ref } from "vue";
import { ElMessage } from "element-plus";
import { Close } from "@element-plus/icons-vue";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import { api } from "../api";
import SftpPanel from "../components/SftpPanel.vue";
import ZmodemProgressBar from "../components/ZmodemProgressBar.vue";
import { bindTerminalClipboard, createSshTerminal } from "../sshTerminal";
import { createZmodemSession, type ZmodemProgress, type ZmodemSessionController } from "../zmodem";
import { sftpTransfer } from "../composables/useSftpTransfer";
import type { TermClosedPayload, TermDataPayload } from "../types";
const props = defineProps<{
  sessionId: string;
  title: string;
  serverId: string;
}>();

type PanelMode = "terminal" | "sftp";

const panelMode = ref<PanelMode>("terminal");
const closed = ref(false);
const termHost = ref<HTMLElement | null>(null);
const zmodemProgress = ref<ZmodemProgress | null>(null);

let terminal: Terminal | null = null;
let fitAddon: FitAddon | null = null;
let zmodem: ZmodemSessionController | null = null;
let terminalResizeTimer: ReturnType<typeof setTimeout> | null = null;
const unlisteners: UnlistenFn[] = [];

async function writeBytes(data: string) {
  if (!terminal) return;
  const binary = atob(data);
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index++) bytes[index] = binary.charCodeAt(index);
  if (zmodem) {
    await zmodem.consume(bytes);
  } else {
    terminal.write(bytes);
  }
}
let fitDebounceTimer: ReturnType<typeof setTimeout> | null = null;
let fitRaf: number | null = null;

function fitTerminal() {
  if (panelMode.value !== "terminal" || !fitAddon) return;
  const container = termHost.value;
  if (!container || container.clientWidth < 40 || container.clientHeight < 40) return;
  try {
    fitAddon.fit();
  } catch {
    // 容器可能暂时不可见
  }
}

function scheduleFitTerminal(delay = 80) {
  if (fitDebounceTimer) clearTimeout(fitDebounceTimer);
  if (fitRaf) cancelAnimationFrame(fitRaf);
  fitDebounceTimer = setTimeout(() => {
    fitRaf = requestAnimationFrame(() => {
      fitTerminal();
    });
  }, delay);
}
function onWindowResize() {
  scheduleFitTerminal(100);
}

async function closeWindow() {
  await getCurrentWindow().close();
}

onMounted(async () => {
  const created = createSshTerminal();
  terminal = created.terminal;
  fitAddon = created.fitAddon;
  bindTerminalClipboard(terminal, () => !closed.value && panelMode.value === "terminal" && !!termHost.value?.isConnected);
  zmodem = createZmodemSession({
    sessionId: props.sessionId,
    terminal,
    onProgress: (progress) => { zmodemProgress.value = progress; },
  });
  terminal.onData((data) => {
    if (!closed.value) api.terminalWrite(props.sessionId, data);
  });
  let lastSentCols = 0;
  let lastSentRows = 0;
  terminal.onResize(({ cols, rows }) => {
    if (lastSentCols === cols && lastSentRows === rows) return;
    if (terminalResizeTimer) clearTimeout(terminalResizeTimer);
    terminalResizeTimer = setTimeout(() => {
      terminalResizeTimer = null;
      if (closed.value || !terminal || panelMode.value !== "terminal") return;
      if (lastSentCols === cols && lastSentRows === rows) return;
      lastSentCols = cols;
      lastSentRows = rows;
      api.terminalResize(props.sessionId, cols, rows);
    }, 60);
  });
  await nextTick();
  if (termHost.value) {
    terminal.open(termHost.value);
    fitAddon.fit();
    terminal.focus();
  }
  unlisteners.push(
    await listen<TermDataPayload>("term-data", async (event) => {
      if (event.payload.sessionId !== props.sessionId) return;
      try {
        await writeBytes(event.payload.data);
      } finally {
        await api.terminalOutputConsumed(props.sessionId, event.payload.sequence);
      }
    }),
    await listen<TermClosedPayload>("term-closed", (event) => {
      if (event.payload.sessionId !== props.sessionId || closed.value) return;
      closed.value = true;
      zmodem?.dispose();
      const reason = event.payload.idleTimeout ? "空闲超时，SSH 已自动断开" : "会话已断开";
      terminal?.write(`\r\n\x1b[31m[${reason}]\x1b[0m\r\n`);
    })
  );
  window.addEventListener("resize", onWindowResize);
});

onUnmounted(() => {
  if (fitDebounceTimer) clearTimeout(fitDebounceTimer);
  if (fitRaf) cancelAnimationFrame(fitRaf);
  if (terminalResizeTimer) clearTimeout(terminalResizeTimer);
  window.removeEventListener("resize", onWindowResize);
  for (const unlisten of unlisteners) unlisten();
  zmodem?.dispose();
  terminal?.dispose();
});
</script>

<template>
  <div class="popout">
    <div class="popout-bar">
      <span class="popout-title">{{ title }}</span>
      <span v-if="closed" class="popout-closed">已断开</span>
      <div class="popout-actions">
        <button type="button" class="mode-btn" :class="{ active: panelMode === 'terminal' }" @click="panelMode = 'terminal'; nextTick(() => scheduleFitTerminal(0))">SSH</button>
        <button type="button" class="mode-btn" :class="{ active: panelMode === 'sftp' }" @click="panelMode = 'sftp'">SFTP</button>
        <button type="button" class="ghost-btn" title="关闭窗口（会话回到主窗口）" @click="closeWindow">
          <el-icon :size="14"><Close /></el-icon>
        </button>
      </div>
    </div>
    <ZmodemProgressBar v-if="zmodemProgress" :progress="zmodemProgress" @cancel="zmodem?.cancel()" />
    <div v-if="sftpTransfer.running.value && panelMode !== 'sftp'" class="sftp-transfer-bar">
      <div class="sftp-transfer-text">
        <strong>SFTP 上传</strong>
        <span>{{ sftpTransfer.percent.value }}%</span>
        <span class="sftp-transfer-route">{{ sftpTransfer.route.value }}</span>
        <span v-if="sftpTransfer.detail?.value">{{ sftpTransfer.detail.value }}</span>
      </div>
      <el-button size="small" type="danger" @click="sftpTransfer.cancel()">终止</el-button>
    </div>
    <div class="popout-body">
      <div v-show="panelMode === 'terminal'" class="term-main">
        <div ref="termHost" class="terminal-container" />
      </div>
      <div v-show="panelMode === 'sftp'" class="sftp-main">
        <SftpPanel :server-id="serverId" :server-name="title" :active="panelMode === 'sftp'" />
      </div>
    </div>
  </div>
</template>

<style scoped>
.popout {
  height: 100%;
  display: flex;
  flex-direction: column;
  background: var(--app-bg);
  color: var(--app-text);
}
.popout-bar {
  display: flex;
  align-items: center;
  gap: 10px;
  height: 42px;
  padding: 0 12px;
  border-bottom: 1px solid var(--app-border);
  background: var(--app-panel);
  flex-shrink: 0;
}
.popout-title {
  font-weight: 600;
}
.popout-closed {
  color: #f56c6c;
  font-size: 12px;
}
.popout-actions {
  margin-left: auto;
  display: flex;
  gap: 6px;
}
.mode-btn,
.ghost-btn {
  border: 1px solid var(--app-border);
  background: transparent;
  color: var(--app-muted);
  height: 28px;
  padding: 0 10px;
  border-radius: 8px;
  cursor: pointer;
}
.ghost-btn {
  width: 32px;
  padding: 0;
  display: inline-flex;
  align-items: center;
  justify-content: center;
}
.mode-btn.active,
.mode-btn:hover,
.ghost-btn:hover {
  color: var(--app-accent);
  border-color: var(--app-accent);
  background: var(--app-accent-dim);
}
.popout-body {
  flex: 1;
  min-height: 0;
}
.sftp-transfer-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 8px 12px;
  border-bottom: 1px solid var(--app-border);
  background: var(--app-panel);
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
.term-main,
.sftp-main {
  height: 100%;
}
.terminal-container {
  height: 100%;
}
</style>
