/** xterm 主题与弹出窗 hash 解析（#/popout-term?sessionId=...） */

import { markRaw } from "vue";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { SearchAddon } from "@xterm/addon-search";
import { ElMessage } from "element-plus";
import { defaultTerminalShortcuts, getTerminalShortcuts, terminalShortcutFromEvent } from "./terminalShortcuts";

/** 创建带 FitAddon 的 xterm 实例（主窗口与弹出窗共用主题） */
export function createSshTerminal() {
  const terminal = markRaw(
    new Terminal({
      // 搜索插件的结果高亮依赖 xterm 6 的 registerDecoration 接口。
      allowProposedApi: true,
      fontFamily: "Cascadia Code, Consolas, Menlo, Monaco, monospace",
      fontSize: 14,
      lineHeight: 1,
      convertEol: false,
      cursorBlink: false,
      cursorStyle: "block",
      scrollback: 5000,
      rightClickSelectsWord: false,
      theme: {
        background: "#1e1e2e",
        foreground: "#3dd68c",
        cursor: "#3dd68c",
        cursorAccent: "#1e1e2e",
        selectionBackground: "#4a7ec8",
        selectionInactiveBackground: "#355a8c",
        selectionForeground: "#eef4ff",
        black: "#1e1e2e",
        red: "#f38ba8",
        green: "#3dd68c",
        yellow: "#f9e2af",
        blue: "#89b4fa",
        magenta: "#e84e7f",
        cyan: "#89dceb",
        white: "#3dd68c",
        brightBlack: "#585b70",
        brightRed: "#f38ba8",
        brightGreen: "#3dd68c",
        brightYellow: "#f9e2af",
        brightBlue: "#89b4fa",
        brightMagenta: "#e84e7f",
        brightCyan: "#89dceb",
        brightWhite: "#3dd68c",
      },
    })
  );
  const fitAddon = markRaw(new FitAddon());
  const searchAddon = markRaw(new SearchAddon());
  terminal.loadAddon(fitAddon);
  terminal.loadAddon(searchAddon);
  return { terminal, fitAddon, searchAddon };
}

/** 将当前终端选区写入剪贴板，不向 SSH 发送按键。 */
export async function copyTerminalSelection(terminal: Terminal) {
  const text = terminal.getSelection();
  if (!text) {
    ElMessage.warning("没有选中文本，未复制");
    return;
  }
  try {
    await navigator.clipboard.writeText(text);
    ElMessage.success("已复制终端文本");
  } catch {
    ElMessage.error("复制失败，请检查剪贴板权限");
  }
}

/** 异步读取剪贴板前后都验证同一连接，防止把密码或命令粘贴到重连后的 shell。 */
export async function pasteTerminalClipboard(terminal: Terminal, inputGeneration: () => number | null, restoreFocus = false) {
  const generation = inputGeneration();
  if (generation === null) return;
  try {
    const text = await navigator.clipboard.readText();
    if (!text || inputGeneration() !== generation) return;
    terminal.paste(text);
    if (restoreFocus) terminal.focus();
  } catch {
    ElMessage.error("粘贴失败，请检查剪贴板权限");
  }
}

/** 优先保留自定义复制、粘贴和 Ctrl+C 中断语义，再处理查找等本地操作。 */
export function bindTerminalClipboard(
  terminal: Terminal,
  inputGeneration: () => number | null,
  onFind: () => void,
  onSwitch?: () => void,
) {
  terminal.attachCustomKeyEventHandler((event) => {
    if (event.type !== "keydown") return true;
    const shortcut = terminalShortcutFromEvent(event);
    if (!shortcut) return true;
    const { copy, paste } = getTerminalShortcuts();
    if (shortcut === copy) {
      // Ctrl+C without a selection must still interrupt the remote process.
      if (shortcut === defaultTerminalShortcuts.copy && !terminal.hasSelection()) return true;
      event.preventDefault();
      if (!event.repeat) void copyTerminalSelection(terminal);
      return false;
    }
    if (shortcut === paste) {
      event.preventDefault();
      if (!event.repeat) void pasteTerminalClipboard(terminal, inputGeneration);
      return false;
    }
    const handle = shortcut === "Ctrl+Shift+F" ? onFind : shortcut === "Ctrl+Shift+P" ? onSwitch : undefined;
    if (handle) {
      event.preventDefault();
      event.stopPropagation();
      if (!event.repeat) handle();
      return false;
    }
    return true;
  });
}

/** 从 URL hash 解析独立终端窗口参数；不是弹出窗则返回 null */
export function parsePopoutHash() {
  const raw = window.location.hash || "";
  if (!raw.startsWith("#/popout-term")) return null;
  const queryIndex = raw.indexOf("?");
  const query = new URLSearchParams(queryIndex >= 0 ? raw.slice(queryIndex + 1) : "");
  const sessionId = query.get("sessionId") || "";
  if (!sessionId) return null;
  return {
    sessionId,
    title: query.get("title") || "SSH",
    serverId: query.get("serverId") || "",
    address: query.get("address") || "",
  };
}
