<script setup lang="ts">
/** SSH 快速切换。已打开的标签与新连接分区显示，键盘和鼠标使用同一份筛选结果。 */
import { computed, nextTick, ref, watch } from "vue";
import { Connection, Monitor, Search } from "@element-plus/icons-vue";
import type { ServerConfig } from "../types";

/** 窗口中可直接切换的逻辑标签。 */
interface SessionChoice {
  uiId: string;
  serverId: string;
  title: string;
  address: string;
}

const visible = defineModel<boolean>({ required: true });
const props = defineProps<{
  sessions: SessionChoice[];
  servers: ServerConfig[];
  connecting: string[];
  sudo: boolean;
}>();
const emit = defineEmits<{ activate: [id: string]; connect: [id: string, tmux: boolean] }>();
const query = ref("");
const selected = ref(0);
const input = ref<HTMLInputElement | null>(null);
const list = ref<HTMLDivElement | null>(null);

const choices = computed(() => {
  const words = query.value.toLowerCase().trim().split(/\s+/).filter(Boolean);
  const open = props.sessions.map(item => ({
    group: "切换标签", id: item.uiId, serverId: item.serverId, title: item.title, address: item.address, session: true,
    category: props.servers.find(server => server.id === item.serverId)?.group || "未分组",
  }));
  const hosts = props.servers.filter(server => !props.connecting.includes(server.id)).map(server => ({
    group: "新建连接", id: server.id, serverId: server.id, title: server.name, address: server.username + "@" + server.host + ":" + server.port,
    category: server.group || "未分组", session: false,
  }));
  return [...open, ...hosts].filter(item => {
    const text = [item.title, item.address, item.category].join(" ").toLowerCase();
    return words.every(word => text.includes(word));
  });
});

/** 有明确的 Linux 目标且开启保活时，允许单独新建 tmux 标签，不改变普通连接行为。 */
const tmuxHost = computed(() => {
  const id = choices.value[selected.value]?.serverId;
  if (!id || props.sudo || props.connecting.includes(id)) return;
  return props.servers.find(host => host.id === id && host.os === "linux" && host.keepalive?.enabled);
});

/** 仅在用户明确选择 tmux 时执行，不能因为快捷键不可用而打开普通 SSH。 */
function openTmux() {
  if (!tmuxHost.value) return;
  visible.value = false;
  emit("connect", tmuxHost.value.id, true);
}

/** 切换结果时保持选中行可见，上下键在两端循环。 */
function move(offset: number) {
  const count = choices.value.length;
  if (!count) return;
  selected.value = (selected.value + offset + count) % count;
  void nextTick(() => list.value?.querySelector('[aria-selected="true"]')?.scrollIntoView({ block: "nearest" }));
}

/** 仅在用户主动确认时打开连接，输入法确认候选词不触发。 */
function choose(index: number) {
  const choice = choices.value[index];
  if (!choice) return;
  visible.value = false;
  if (choice.session) emit("activate", choice.id);
  else emit("connect", choice.id, false);
}

watch(visible, value => {
  if (value) {
    query.value = "";
    selected.value = 0;
  }
});
watch(choices, () => {
  selected.value = 0;
  if (list.value) list.value.scrollTop = 0;
});
</script>

<template>
  <el-dialog v-model="visible" title="切换标签或新建连接" width="min(540px, 90vw)" top="12vh" append-to-body
    @open-auto-focus="input?.focus()" @opened="input?.focus()">
    <div class="switcher-search">
      <el-icon><Search /></el-icon>
      <input ref="input" v-model="query" placeholder="搜索服务器、地址、用户或分组" aria-label="搜索标签和服务器"
        role="combobox" aria-controls="ssh-choices" :aria-expanded="visible"
        :aria-activedescendant="choices.length ? 'ssh-choice-' + selected : undefined"
        @keydown.down.prevent="move(1)" @keydown.up.prevent="move(-1)"
        @keydown.enter.prevent="!$event.isComposing && ($event.ctrlKey ? openTmux() : choose(selected))" />
      <kbd>Esc</kbd>
    </div>
    <div id="ssh-choices" ref="list" class="switcher-list" role="listbox" aria-label="匹配的标签与服务器">
      <template v-for="(choice, index) in choices" :key="choice.group + choice.id">
        <div v-if="choice.group !== choices[index - 1]?.group" class="section-label">{{ choice.group }}</div>
        <button :id="'ssh-choice-' + index" type="button" role="option" :aria-selected="index === selected"
          tabindex="-1" @mousemove="selected = index" @click="choose(index)">
          <el-icon><Monitor v-if="choice.session" /><Connection v-else /></el-icon>
          <strong>{{ choice.title }}</strong>
          <span class="category">{{ choice.category }}</span>
          <span class="address">{{ choice.address }}</span>
        </button>
      </template>
      <div v-if="!choices.length" class="empty">{{ query.trim() ? "没有匹配的标签或服务器" : "暂无可用服务器" }}</div>
    </div>
    <div class="switcher-help">
      <span><kbd>↑</kbd> <kbd>↓</kbd> 选择　<kbd>Enter</kbd> 确认</span>
      <button v-if="tmuxHost" type="button" class="term-tool" :title="'在 ' + tmuxHost.name + ' 新建 tmux 会话'"
        @click="openTmux">新建 tmux 终端 <kbd>Ctrl+Enter</kbd></button>
    </div>
    <div v-if="tmuxHost" class="tmux-hint">远端需已安装 tmux。断线可接回原进程，关闭标签后任务仍会运行。</div>
  </el-dialog>
</template>

<style scoped>
.switcher-search, .switcher-list button, .switcher-help {
  display: flex;
  align-items: center;
  gap: 8px;
}
.switcher-search {
  height: 38px;
  padding: 0 12px;
  color: var(--app-muted);
  border: 1px solid var(--app-border);
  border-radius: var(--app-radius);
  background: var(--app-panel-2);
}
.switcher-search:focus-within { border-color: var(--app-accent); }
.switcher-search input {
  flex: 1;
  min-width: 0;
  background: transparent;
  color: var(--app-text);
  font: inherit;
  border: none;
  outline: none;
}
.switcher-list { max-height: 42vh; overflow-y: auto; margin-top: 8px; }
.section-label, .empty, .switcher-help, .address, .category {
  color: var(--app-muted);
  font-size: 12px;
}
.section-label { padding: 10px 8px 6px; }
.empty { padding: 28px 8px; text-align: center; }
.switcher-list button {
  width: 100%;
  padding: 11px 10px;
  border: 0;
  border-radius: 6px;
  color: var(--app-text);
  font-size: 13px;
  background: transparent;
  cursor: pointer;
  text-align: left;
}
.switcher-list button[aria-selected="true"] { background: var(--app-accent-dim); color: var(--app-accent); }
.switcher-list button > :not(.el-icon) { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.address { margin-left: auto; font-family: Consolas, monospace; max-width: 56%; }
.category { max-width: 22%; }
.switcher-help { border-top: 1px solid var(--app-border); padding-top: 12px; margin-top: 10px; justify-content: space-between; flex-wrap: wrap; }
.tmux-hint { color: var(--app-muted); font-size: 12px; line-height: 1.6; margin-top: 8px; }
kbd { font: 12px Consolas, monospace; padding: 2px 5px; border: 1px solid var(--app-border); border-radius: 4px; }
</style>
