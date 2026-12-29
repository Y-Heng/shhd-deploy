/** SSH 逻辑标签与 xterm 的绑定。主窗口、独立窗口均只展示后台状态，不自行创建重连任务。 */
import { markRaw, shallowRef } from "vue";
import { ElMessage } from "element-plus";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { SerializeAddon } from "@xterm/addon-serialize";
import { api } from "./api";
import { bindTerminalClipboard, createSshTerminal } from "./sshTerminal";
import { createZmodemSession, type ZmodemProgress, type ZmodemSessionController } from "./zmodem";
import type { TerminalStatus, TermDataPayload } from "./types";

/** 由宿主提供当前窗口对会话的所有权及焦点判断，避免弹出后两个窗口同时处理输入。 */
interface ConnectionOptions {
  /** 弹出窗口先等待主窗口的画面，再接管 SSH 输出。 */
  popout?: boolean;
  acceptsInput: () => boolean;
  openSwitcher?: () => void;
}

/** 仅在同源的两个本地窗口间传递 xterm 画面，不落盘，不写入远端。 */
interface TerminalScreen {
  contents: string;
  cols: number;
  rows: number;
  /** 距缓冲区最底端的行数。为零表示继续跟随实时输出。 */
  scrollOffset: number;
  alternate: boolean;
  generation: number;
  sequence?: number;
}

/** 一次弹出或归还只传递一张画面，日常数据仍由 Tauri 直接发送。 */
type WindowMessage =
  | { type: "ready" | "received" }
  | { type: "popout" | "dock"; screen: TerminalScreen };

/** 针对同一逻辑 ID 保留滚动记录。每次物理连接变更时单独重建文件传输解析器。 */
export function createTerminalConnection(sessionId: string, options: ConnectionOptions) {
  const { terminal, fitAddon, searchAddon } = createSshTerminal();
  const status = shallowRef<TerminalStatus>({
    sessionId, generation: 0, phase: "connecting", keepalive: false, attempt: 1, reason: "",
  });
  const progress = shallowRef<ZmodemProgress | null>(null);
  const findRequest = shallowRef(0);
  const showRecovery = shallowRef(false);
  let recoveryTimer: ReturnType<typeof setTimeout> | undefined;
  let zmodem: ZmodemSessionController | undefined;
  let disposed = false;
  let ownsOutput = !options.popout;
  let lastSequence: number | undefined;
  let pendingFrame: TermDataPayload | undefined;
  let channel: BroadcastChannel | undefined;
  let handoffTimer: ReturnType<typeof setTimeout> | undefined;
  let returned: (() => void) | undefined;
  let restoreScroll: number | undefined;
  const serializer = markRaw(new SerializeAddon());
  terminal.loadAddon(serializer);

  // xterm 的滚动条在渲染后才采用新尺寸。隐藏的主窗口收到画面时不能立即定位，
  // 否则把旧窗口的行数差判作用户上滚，后续日志便不会跟随到末尾。
  terminal.onRender(() => {
    if (restoreScroll === undefined || !terminal.element?.clientHeight) return;
    const offset = restoreScroll;
    restoreScroll = undefined;
    requestAnimationFrame(() => {
      if (disposed || !ownsOutput || terminal.buffer.active.type !== "normal") return;
      terminal.scrollLines(terminal.buffer.active.length);
      if (offset) terminal.scrollLines(-offset);
    });
  });
  let retryPending = false;
  let idleWakePending = false;
  let revision = 0;

  /** 正在重连、隐藏、传输或已销毁时禁止粘贴，且不缓存任何待发输入。 */
  function inputGeneration() {
    return !disposed && status.value.phase === "connected" && !terminal.options.disableStdin &&
      ownsOutput && options.acceptsInput() ? status.value.generation : null;
  }

  /** 将命令及提交回车作为一次输入绑定到同一连接；回车放在括号粘贴结束符之后。 */
  function execute(command: string) {
    if (inputGeneration() === null) return;
    const text = command.replace(/[\r\n]+$/, "").replace(/\r?\n/g, "\r");
    if (!text) return;
    const bracketed = terminal.modes.bracketedPasteMode && !terminal.options.ignoreBracketedPasteMode;
    terminal.input((bracketed ? "\x1b[200~" + text + "\x1b[201~" : text) + "\r");
  }

  /** 销毁传输时同时撤销旧的进度回调，避免旧任务异步结束后冲掉新进度。 */
  function disposeTransfer() {
    zmodem?.dispose();
    zmodem = undefined;
    progress.value = null;
  }

  /** 瞬时断线由保活接管，不切换整个状态栏；等待较久或用户开始输入时立即说明进度。 */
  function updateRecoveryNotice(next: TerminalStatus) {
    if (next.phase === "recovering" && status.value.phase === "recovering") return;
    clearTimeout(recoveryTimer);
    showRecovery.value = next.phase === "recovering" && !next.generation;
    if (next.phase === "recovering" && next.generation) {
      recoveryTimer = setTimeout(() => { showRecovery.value = true; }, 1800);
    }
  }

  /** 只处理本标签最新一代的状态变更；保活开关热更新不会打断正在运行的 ZMODEM。 */
  function applyState(next: TerminalStatus) {
    const previous = status.value;
    if (disposed || next.sessionId !== sessionId || next.generation < previous.generation) return;
    revision++;
    const newShell = next.generation !== previous.generation;
    updateRecoveryNotice(next);
    if (next.phase !== "idle") idleWakePending = false;
    status.value = next;
    if (newShell || next.phase !== "connected") disposeTransfer();
    if (next.phase !== "connected" || zmodem) return;
    if (newShell && previous.generation > 0) {
      // 本地取消全屏、鼠标和括号粘贴模式，保留普通缓冲区。绝不向远端发送清屏或回车。
      // 普通缓冲区不能执行 1049l，否则 xterm 会把光标恢复到旧位置并覆盖历史。
      const leaveAlternate = terminal.buffer.active.type === "alternate" ? "\x1b[?1049l" : "";
      terminal.write("\x18" + leaveAlternate + "\x1b[!p\x1b[?1000;1002;1003;1006;2004;2026l\x1b[?25h\x1b[0m\r\n");
    }
    // tmux 重新绘制的是终端画面，不能将其控制序列识别为直连的二进制文件流。
    if (next.tmuxName) return;
    zmodem = createZmodemSession({
      sessionId, generation: next.generation, terminal,
      onProgress(value) {
        if (!disposed && status.value.generation === next.generation) progress.value = value;
      },
    });
  }

  /** 查询期间若收到更新的推送则丢弃快照，避免旧状态覆盖刚恢复的连接。 */
  async function syncStatus() {
    const before = revision;
    const snapshot = await api.terminalStatus(sessionId);
    if (disposed || revision !== before) return;
    if (snapshot) applyState(snapshot);
    else applyState({ ...status.value, phase: "closed", reason: "会话已关闭，请重新打开标签" });
  }

  /** 唤醒已有重试任务；idle 的重复请求合并到状态离开 idle，避免同一标签反复创建 Shell。 */
  async function retry() {
    if (disposed || retryPending || !["idle", "recovering", "closed"].includes(status.value.phase)) return;
    if (status.value.phase === "idle" && idleWakePending) return;
    retryPending = true;
    if (status.value.phase === "idle") idleWakePending = true;
    try {
      await api.terminalRetry(sessionId);
    } catch (error) {
      if (status.value.phase === "idle") idleWakePending = false;
      if (!disposed) ElMessage.error(String(error));
    } finally {
      retryPending = false;
    }
  }

  /** 独立窗刚挂载时先补读状态；即使遇到迟到的数据包也需确认它的原始序号。 */
  async function acceptOutput(payload: TermDataPayload) {
    if (disposed) return;
    // 后端在前一帧确认前不投递下一帧。只需暂存最后一帧，交接时按序号去重。
    if (!ownsOutput) {
      pendingFrame = payload;
      return;
    }
    try {
      if (payload.generation > status.value.generation) await syncStatus();
      if (disposed || !ownsOutput || payload.generation !== status.value.generation || status.value.phase !== "connected") return;
      if (lastSequence !== undefined && ((lastSequence - payload.sequence) >>> 0) < 0x80000000) return;
      lastSequence = payload.sequence;
      const bytes = Uint8Array.from(atob(payload.data), char => char.charCodeAt(0));
      if (status.value.tmuxName) terminal.write(bytes);
      else await zmodem?.consume(bytes);
    } finally {
      await api.terminalOutputConsumed(sessionId, payload.sequence);
    }
  }

  /** 暂停本窗对 SSH 的写入与确认，待 xterm 完成当前渲染再序列化缓冲区和光标。 */
  async function releaseScreen(): Promise<TerminalScreen> {
    ownsOutput = false;
    pendingFrame = undefined;
    const generation = status.value.generation;
    const sequence = lastSequence;
    await new Promise<void>(resolve => terminal.write("", resolve));
    const buffer = terminal.buffer.active;
    return {
      contents: serializer.serialize(), cols: terminal.cols, rows: terminal.rows, generation, sequence,
      scrollOffset: Math.max(0, buffer.baseY - buffer.viewportY), alternate: buffer.type === "alternate",
    };
  }

  /** 在原尺寸还原画面后再适配本窗。只处理快照之后的新帧，避免重复回显。 */
  function takeScreen(screen?: TerminalScreen) {
    if (disposed || ownsOutput) return;
    clearTimeout(handoffTimer);
    if (screen && screen.generation === status.value.generation) {
      lastSequence = screen.sequence;
      const { cols, rows } = terminal;
      terminal.reset();
      // 普通滚动记录只需匹配原列宽。全屏程序还依赖原始行数与绝对光标坐标。
      const replayRows = screen.alternate ? screen.rows : rows;
      terminal.resize(screen.cols, replayRows);
      terminal.write(screen.contents, () => {
        if (disposed) return;
        if (terminal.cols === screen.cols && terminal.rows === replayRows) terminal.resize(cols, rows);
        restoreScroll = screen.scrollOffset;
        terminal.refresh(0, terminal.rows - 1);
      });
    }
    ownsOutput = true;
    // 弹出窗可能先获焦再收到交接画面。此时只唤醒已确认空闲退出的当前标签。
    if (status.value.phase === "idle" && status.value.keepalive && document.hasFocus() && options.acceptsInput()) {
      void retry();
    }
    const pending = pendingFrame;
    pendingFrame = undefined;
    if (pending && (screen || options.popout)) {
      void acceptOutput(pending).catch(error => console.error("接收交接帧失败", error));
    }
  }

  /** 主窗口先订阅，弹出窗口在监听 SSH 状态和数据后请求交接，全程使用同一后台会话。 */
  function bindWindow() {
    const peer = new BroadcastChannel("kurumi-terminal-" + sessionId);
    channel = peer;
    peer.onmessage = async ({ data }: MessageEvent<WindowMessage>) => {
      if (disposed || channel !== peer) return;
      if (data.type === "ready" && !options.popout && ownsOutput) {
        const screen = await releaseScreen();
        if (channel === peer) peer.postMessage({ type: "popout", screen });
      } else if (data.type === "popout" && options.popout) {
        takeScreen(data.screen);
      } else if (data.type === "dock" && !options.popout) {
        takeScreen(data.screen);
        peer.postMessage({ type: "received" });
      } else if (data.type === "received" && options.popout) {
        returned?.();
      }
    };
    if (options.popout) {
      // 主窗口意外退出时仍允许独立窗口接管后续数据。
      handoffTimer = setTimeout(() => takeScreen(), 2000);
      peer.postMessage({ type: "ready" });
    }
  }

  /** 独立窗口等待主窗口确认后再销毁；主窗口已退出时不阻止本窗关闭。 */
  async function returnScreen() {
    if (!channel || !ownsOutput || !options.popout) return;
    const screen = await releaseScreen();
    if (!channel) return;
    await new Promise<void>(resolve => {
      returned = resolve;
      handoffTimer = setTimeout(resolve, 1000);
      channel?.postMessage({ type: "dock", screen });
    });
    clearTimeout(handoffTimer);
    returned = undefined;
  }

  /** 解除交接监听，窗口创建失败或异常销毁时将控制权交回主窗口。 */
  function unbindWindow() {
    clearTimeout(handoffTimer);
    channel?.close();
    channel = undefined;
    returned?.();
    if (!options.popout) takeScreen();
  }

  /** 唤起当前标签的搜索框；重复按快捷键时重新聚焦输入框。 */
  function find() {
    if (!disposed) findRequest.value++;
  }

  bindTerminalClipboard(terminal, inputGeneration, find, options.openSwitcher);
  terminal.onData(data => {
    if (disposed || !ownsOutput) return;
    if (status.value.phase !== "connected") {
      if (status.value.phase === "recovering") showRecovery.value = true;
      if (data === "\r" && options.acceptsInput()) void retry();
      return;
    }
    // xterm 生成的终端设备应答也须送往当前连接，即使标签在后台。
    const generation = status.value.generation;
    void api.terminalWrite(sessionId, generation, data).catch(async error => {
      if (disposed || status.value.generation !== generation) return;
      await syncStatus().catch(() => {});
      if (!disposed && status.value.phase === "connected" && status.value.generation === generation) {
        ElMessage.warning({ message: String(error), grouping: true });
      }
    });
  });

  return markRaw({
    sessionId, terminal, fitAddon, searchAddon, inputGeneration, execute, applyState, acceptOutput, syncStatus, retry, find,
    bindWindow, unbindWindow, returnScreen,
    get status() { return status.value; },
    get ownsOutput() { return ownsOutput; },
    get showRecovery() { return showRecovery.value; },
    get progress() { return progress.value; },
    get findRequest() { return findRequest.value; },
    get isTransferring() { return !!zmodem?.isTransferring(); },
    cancelTransfer: () => zmodem?.cancel(),
    /** 只释放当前窗口的终端资源，是否结束逻辑会话由主窗口决定。 */
    dispose() {
      disposed = true;
      unbindWindow();
      clearTimeout(recoveryTimer);
      disposeTransfer();
      terminal.dispose();
    },
  });
}

/** 主窗口及独立窗口共享的终端控制器类型。 */
export type TerminalConnection = ReturnType<typeof createTerminalConnection>;

/** 每个窗口共用一组事件监听，按逻辑 ID 路由，避免多标签时重复注册 IPC 回调。 */
export async function listenToTerminals(lookup: (id: string) => TerminalConnection | undefined): Promise<UnlistenFn> {
  const removeState = await listen<TerminalStatus>("term-state", ({ payload }) => {
    lookup(payload.sessionId)?.applyState(payload);
  });
  try {
    const removeData = await listen<TermDataPayload>("term-data", ({ payload }) => {
      void lookup(payload.sessionId)?.acceptOutput(payload).catch(error => console.error("处理终端数据失败", error));
    });
    return () => { removeData(); removeState(); };
  } catch (error) {
    removeState();
    throw error;
  }
}
