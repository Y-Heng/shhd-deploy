<script setup lang="ts">
/** 独立窗口复用原逻辑会话；关闭窗口只归还控制权，不终止 SSH。 */
import { onMounted, onUnmounted, ref } from "vue";
import { ElMessage } from "element-plus";
import { Close, Search } from "@element-plus/icons-vue";
import { getCurrentWindow } from "@tauri-apps/api/window";
import "@xterm/xterm/css/xterm.css";
import SftpPanel from "../components/SftpPanel.vue";
import ZmodemProgressBar from "../components/ZmodemProgressBar.vue";
import TerminalPane from "../components/TerminalPane.vue";
import { createTerminalConnection, listenToTerminals } from "../terminalConnection";
import { sftpTransfer } from "../composables/useSftpTransfer";

const props = defineProps<{
  sessionId: string;
  title: string;
  serverId: string;
  address: string;
}>();
const panelMode = ref<"terminal" | "sftp">("terminal");
const link = createTerminalConnection(props.sessionId, {
  popout: true,
  acceptsInput: () => panelMode.value === "terminal",
});
const eventsReady = listenToTerminals(id => id === props.sessionId ? link : undefined);
let removeCloseHandler: (() => void) | undefined;
let closing = false;
let disposed = false;

/** 窗口恢复、挂载时仅获取后台的最新状态，绝不在弹出窗口另开连接。 */
function syncStatus() {
  void link.syncStatus().catch(error => ElMessage.error(String(error)));
}

/** 和系统关闭按钮共用窗口关闭事件，确保先归还独立窗口中的最新画面。 */
async function closeWindow() {
  await getCurrentWindow().close();
}

onMounted(async () => {
  window.addEventListener("focus", syncStatus);
  try {
    await eventsReady;
    await link.syncStatus();
    if (disposed) return;
    link.bindWindow();
    removeCloseHandler = await getCurrentWindow().onCloseRequested(async event => {
      if (closing || link.isTransferring) {
        event.preventDefault();
        if (link.isTransferring) ElMessage.warning("请先完成或取消文件传输");
        return;
      }
      closing = true;
      await link.returnScreen();
    });
    if (disposed) removeCloseHandler();
  } catch (error) {
    ElMessage.error(String(error));
  }
});

onUnmounted(() => {
  disposed = true;
  removeCloseHandler?.();
  window.removeEventListener("focus", syncStatus);
  void eventsReady.then(remove => remove()).catch(() => {});
  link.dispose();
});
</script>

<template>
  <div class="popout">
    <div class="popout-bar">
      <span class="popout-title">{{ title }}</span>
      <div class="popout-actions">
        <button v-if="panelMode === 'terminal'" type="button" class="term-tool icon-only" title="查找终端内容 (Ctrl+Shift+F)"
          aria-label="查找终端内容" @click="link.find()"><el-icon :size="15"><Search /></el-icon></button>
        <button type="button" class="term-tool" :aria-pressed="panelMode === 'terminal'" @click="panelMode = 'terminal'">SSH</button>
        <button type="button" class="term-tool" :aria-pressed="panelMode === 'sftp'" @click="panelMode = 'sftp'">SFTP</button>
        <button type="button" class="term-tool icon-only" title="关闭窗口（会话回到主窗口）" aria-label="回到主窗口" @click="closeWindow">
          <el-icon :size="14"><Close /></el-icon>
        </button>
      </div>
    </div>
    <ZmodemProgressBar v-if="link.progress" :progress="link.progress" @cancel="link.cancelTransfer()" />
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
      <TerminalPane v-show="panelMode === 'terminal'" :link="link" :address="address || title" :active="panelMode === 'terminal'" />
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
  min-width: 0;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.popout-actions {
  margin-left: auto;
  display: flex;
  gap: 4px;
}
.popout-body {
  display: flex;
  flex: 1;
  min-height: 0;
  min-width: 0;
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
.sftp-main {
  flex: 1;
  min-width: 0;
}
</style>
