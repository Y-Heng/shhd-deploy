import protocol from 'zmodem.js/src/zmodem.js';
import type { Terminal } from '@xterm/xterm';
import { Resource } from '@tauri-apps/api/core';
import { save as saveDialog } from '@tauri-apps/plugin-dialog';
import { api } from './api';
import { pickRzUploadFiles } from './rzUploadPicker';

export interface ZmodemProgress {
  direction: 'upload' | 'download';
  name: string;
  bytes: number;
  total: number | null;
  bytesPerSecond: number | null;
  status: string;
}

export interface ZmodemSessionController {
  consume: (bytes: Uint8Array) => Promise<void>;
  dispose: () => void;
  cancel: () => void;
  isTransferring: () => boolean;
}

interface Header {
  NAME: string;
  _bytes4: number[];
}

interface Session {
  type: 'send' | 'receive';
  set_sender: (send: (bytes: number[]) => void) => void;
  consume: (bytes: number[]) => void;
  has_ended: () => boolean;
  aborted: () => boolean;
  get_trailing_bytes: () => number[];
  abort: () => void;
  close: () => Promise<void>;
  start: () => Promise<void>;
  send_offer: (params: Record<string, unknown>) => Promise<Transfer | undefined>;
  on(event: 'offer', handler: (offer: Offer) => void): void;
  on(event: 'garbage', handler: (bytes: number[]) => void): void;
  _input_buffer: number[];
  _next_header_handler?: Record<string, (header: Header) => void>;
  _consume_header: (header: Header) => void;
  _consume_ZDATA_data: (packet: { ack_expected(): boolean; frame_end(): boolean }) => void;
  _parse_and_consume_subpacket: () => unknown;
  _next_subpacket_handler?: Session['_consume_ZDATA_data'];
  _file_offset: number;
  _consume_first: () => void;
  _stop_keepalive?: () => void;
  _send_header: (name: string, ...args: unknown[]) => void;
  _send_ZRINIT: () => void;
  _create_header_bytes: (args: unknown[]) => [number[], Header];
}

interface Transfer {
  get_offset: () => number;
  send: (bytes: Uint8Array) => void;
  end: (bytes: Uint8Array) => Promise<void>;
}

interface Offer {
  get_details: () => { name?: string; size?: number | null };
  on: (event: 'complete', handler: () => void) => void;
  skip: () => void;
  accept: (options: { on_input: (bytes: number[]) => void }) => Promise<void>;
}

const { Session: ZSession, ENCODELIB } = protocol as {
  Session: { parse: (bytes: number[]) => Session | undefined };
  ENCODELIB: { pack_u32_le: (offset: number) => number[] };
};
const CHUNK = 8 * 1024;
const RECEIVE_WINDOW = 32 * 1024;
const MAX_FILE = 0xffffffff;
const SIGNATURE = [42, 42, 24, 66, 48]; // **<ZDLE>B0
const CAN = 0x18;
const BACKSPACE = 0x08;
// A streaming sender can consume the first CAN before it enters its header parser.
const CANCEL_SEQUENCE = [...Array<number>(8).fill(CAN), ...Array<number>(10).fill(BACKSPACE)];
// lrzsz can flush an empty ZCRCE packet after its CAN reply (CRC16 or CRC32).
const CANCEL_TRAILERS = [
  [CAN, 0x68, 0xed, 0xae],
  [CAN, 0x68, 0xe7, 0x06, 0x6b, CAN, 0xd1],
  [CAN, 0x68, 0xe7, CAN, 0x46, 0x6b, CAN, 0xd1],
];
const CANCEL_TIMEOUT = 10_000;
const UPLOAD_FINISH_TIMEOUT = 2_000;

interface Download {
  file: Resource;
  name: string;
  total: number | null;
  received: number;
  written: number;
  packets: number[][];
  complete: boolean;
}

interface Active {
  session: Session;
  stop: AbortController;
  output: number[][];
  sending: Promise<void>;
  offer?: Offer;
  cancelTimer?: number;
  receive?: Download;
  progress: ZmodemProgress;
  progressAt: number;
  rateTimer?: number;
}

const basename = (path: string) => path.split(/[/\\]/).pop()?.replace(/[\x00-\x1f\x7f]/g, '_');

// zmodem.js assumes an unlimited receive buffer and doesn't ACK ZCRCW data frames.
// Advertise a finite window and accept another ZDATA frame after each ACK.
function limitReceiveWindow(session: Session) {
  session._send_ZRINIT = () => session._send_header('ZRINIT', ['CANFDX', 'CANOVIO', 'CANFC32'], RECEIVE_WINDOW);
  const parse = session._parse_and_consume_subpacket;
  session._parse_and_consume_subpacket = function () {
    const dataFrame = this._next_subpacket_handler === this._consume_ZDATA_data;
    const packet = parse.call(this) as Parameters<Session['_consume_ZDATA_data']>[0] | undefined;
    if (dataFrame && packet?.frame_end() && packet.ack_expected()) {
      const next = this._next_header_handler!;
      next.ZDATA = (header) => {
        // Use the library's offset check and reinstall the file's ZEOF handler.
        const offset = header._bytes4.reduceRight((sum, byte) => sum * 256 + byte, 0);
        if (offset !== this._file_offset) throw new Error('接收位置不一致');
        this._next_subpacket_handler = this._consume_ZDATA_data;
        this._next_header_handler = next;
      };
      this._send_header('ZACK', ENCODELIB.pack_u32_le(this._file_offset));
    }
    return packet;
  };
}

function configureUpload(run: Active) {
  const { session } = run;
  const createHeader = session._create_header_bytes;
  session._create_header_bytes = function (args) {
    const result = createHeader.call(this, args);
    if (args[0] !== 'ZFILE') return result;
    const header = result[1] as Header & { to_binary16: (encoder: unknown) => number[] };
    header._bytes4[2] = 4; // ZMCLOB: preserve the existing same-name overwrite behavior.
    return [header.to_binary16((this as Session & { _zencoder: unknown })._zencoder), header];
  };
  const consumeHeader = session._consume_header;
  session._consume_header = function (header) {
    // rz can repeat its advertisement or acknowledge a keepalive sent just before ZFIN.
    const lateReply = header.NAME === 'ZRINIT' || (header.NAME === 'ZACK' && run.cancelTimer !== undefined);
    if (!lateReply || this._next_header_handler?.[header.NAME]) consumeHeader.call(this, header);
  };
}

/** 为当前 SSH 连接创建独立的传输控制器，重连时必须销毁，避免重放旧数据。 */
export function createZmodemSession({ sessionId, generation, terminal, onProgress }: {
  sessionId: string;
  generation: number;
  terminal: Terminal;
  onProgress: (progress: ZmodemProgress | null) => void;
}): ZmodemSessionController {
  let active: Active | undefined;
  let pendingHeader: number[] = [];
  let draining: { cans: number; timer: number } | undefined;
  let cancelTail: number[] | undefined;
  let disposed = false;

  const message = (text: string) => terminal.write(`\r\n[ZMODEM] ${text}\r\n`);
  const closeFile = (file: Resource) => file.close().catch(console.error);

  const closeOnCancelTimeout = () => window.setTimeout(() => {
    if (disposed) return;
    message('远端未完成传输收尾，本次传输已中断');
    void api.terminalCloseGeneration(sessionId, generation).catch(console.error);
  }, CANCEL_TIMEOUT);

  function update(run: Active, patch: Partial<ZmodemProgress>, immediate = true) {
    if (active !== run) return;
    if (patch.status !== undefined) {
      clearInterval(run.rateTimer);
      run.rateTimer = undefined;
      patch = { ...patch, bytesPerSecond: null };
    }
    run.progress = { ...run.progress, ...patch };
    const now = performance.now();
    if (immediate || now - run.progressAt >= 100) {
      run.progressAt = now;
      onProgress(run.progress);
    }
  }

  function startRateSampling(run: Active, status: string) {
    update(run, { status });
    if (active !== run) return;
    let lastAt = performance.now();
    let lastBytes = run.progress.bytes;
    run.rateTimer = window.setInterval(() => {
      const now = performance.now();
      const bytes = run.progress.bytes;
      const sample = (bytes - lastBytes) * 1000 / (now - lastAt);
      const previous = run.progress.bytesPerSecond;
      // Smooth bursty chunks, but show zero if no bytes moved in this interval.
      const bytesPerSecond = sample > 0 && previous ? (previous + sample) / 2 : sample;
      lastAt = now;
      lastBytes = bytes;
      update(run, { bytesPerSecond });
    }, 1000);
  }

  function flush(run: Active) {
    const packets = run.output.splice(0);
    if (packets.length) {
      run.sending = run.sending.then(async () => {
        for (const packet of packets) {
          if (run.stop.signal.aborted) break;
          await api.terminalWriteRaw(sessionId, generation, packet);
        }
      });
      void run.sending.catch((error) => finish(run, `传输失败：${String(error)}`, true));
    }
    return run.sending;
  }

  function finish(run: Active, text?: string, abort = false) {
    if (active !== run) return;
    active = undefined;
    clearInterval(run.rateTimer);
    clearTimeout(run.cancelTimer);
    run.stop.abort();
    if (run.receive) void closeFile(run.receive.file);
    if (abort && !run.session.has_ended()) {
      if (!disposed) {
        // Already-buffered SSH output is still protocol data until the peer sends CAN.
        const timer = run.session.type === 'send' ? window.setTimeout(() => {
          draining = undefined;
          terminal.options.disableStdin = false;
          message('未收到远端取消应答；若仍在等待 rz，按 Ctrl+C 返回终端');
        }, UPLOAD_FINISH_TIMEOUT) : closeOnCancelTimeout();
        draining = { cans: 0, timer };
      }
      run.output.length = 0;
      run.session.set_sender(() => {
        // Send CAN after any write already in flight, not after the remaining file data.
        const sendCancel = () => disposed ? undefined : api.terminalWriteRaw(sessionId, generation, CANCEL_SEQUENCE);
        void run.sending.then(sendCancel, sendCancel).catch(console.error);
      });
      run.session.abort();
    } else if (run.session.aborted()) {
      // The protocol parser already consumed the first five CAN bytes.
      cancelTail = [];
    }
    if (text && !disposed) message(text);
    terminal.options.disableStdin = !!draining;
    onProgress(null);
  }

  // Reject abandoned protocol promises without leaving a listener on every transmitted chunk.
  function waitFor<T>(run: Active, promise: Promise<T>): Promise<T> {
    const signal = run.stop.signal;
    return new Promise<T>((resolve, reject) => {
      const stop = () => reject(signal.reason);
      if (signal.aborted) stop();
      else signal.addEventListener('abort', stop, { once: true });
      promise.then(resolve, reject).then(() => signal.removeEventListener('abort', stop));
    });
  }

  function closeUploadPicker(run: Active) {
    // Nothing has been offered yet: finish with ZFIN/OO instead of requiring a CAN reply.
    run.session._stop_keepalive?.();
    run.cancelTimer = window.setTimeout(() => finish(run, '已取消上传', true), UPLOAD_FINISH_TIMEOUT);
    update(run, { status: '正在取消上传' });
    try {
      void run.session.close();
    } catch {
      finish(run, '已取消上传', true);
    }
  }

  async function upload(run: Active) {
    await api.restoreMouseCursor().catch(() => {});
    run.stop.signal.throwIfAborted();
    const paths = await pickRzUploadFiles(run.stop.signal);
    run.stop.signal.throwIfAborted();
    if (!paths.length) return closeUploadPicker(run);

    for (const [index, path] of paths.entries()) {
      const name = basename(path) || 'upload.bin';
      update(run, { name, bytes: 0, total: null, status: `正在打开文件 ${index + 1}/${paths.length}` });
      const { rid, size } = await api.zmodemOpenUpload(path);
      const file = new Resource(rid);
      try {
        run.stop.signal.throwIfAborted();
        update(run, { total: size, status: `等待远端接收 ${index + 1}/${paths.length}` });
        const offer = run.session.send_offer({ name, size, files_remaining: paths.length - index });
        await waitFor(run, flush(run));
        const transfer = await waitFor(run, offer);
        if (!transfer) {
          message(`远端跳过：${name}`);
          continue;
        }
        if (transfer.get_offset() !== 0) throw new Error('不支持从非零位置续传；请使用 SFTP');
        startRateSampling(run, `正在上传 ${index + 1}/${paths.length}`);
        let offset = 0;
        do {
          const length = Math.min(CHUNK, size - offset);
          const piece = length ? new Uint8Array(await api.zmodemReadChunk(rid, length)) : new Uint8Array(0);
          run.stop.signal.throwIfAborted();
          offset += piece.length;
          if (offset === size) {
            const completed = transfer.end(piece);
            await waitFor(run, flush(run));
            update(run, { bytes: offset, status: '等待远端确认' });
            await waitFor(run, completed);
          } else {
            transfer.send(piece);
            await waitFor(run, flush(run));
            update(run, { bytes: offset }, false);
          }
        } while (offset < size);
        message(`上传完成：${name}`);
      } finally {
        await closeFile(file);
      }
    }
    const closed = run.session.close();
    await waitFor(run, flush(run));
    await waitFor(run, closed);
    finish(run);
  }

  async function accept(run: Active, offer: Offer) {
    // Once cancelled, skip this and any remaining files until the sender's ZFIN.
    if (run.cancelTimer !== undefined) {
      offer.skip();
      await flush(run);
      return;
    }
    run.offer = offer;
    const details = offer.get_details();
    const name = basename(details.name ?? '') || 'download.bin';
    const total = details.size ?? null;
    if (total !== null && (!Number.isInteger(total) || total < 0 || total > MAX_FILE)) {
      message(`跳过 ${name}：ZMODEM 仅支持小于 4 GiB 的文件，请使用 SFTP`);
      run.offer = undefined;
      offer.skip();
      await flush(run);
      return;
    }
    update(run, { name, bytes: 0, total, status: '选择保存位置' });
    await api.restoreMouseCursor().catch(() => {});
    run.stop.signal.throwIfAborted();
    if (run.cancelTimer !== undefined) return;
    const path = await saveDialog({ title: `保存文件：${name}`, defaultPath: name });
    run.stop.signal.throwIfAborted();
    if (run.cancelTimer !== undefined) return;
    if (!path) {
      run.offer = undefined;
      message(`已跳过：${name}`);
      update(run, { name: '', bytes: 0, total: null, status: '等待文件' });
      offer.skip();
      await flush(run);
      return;
    }
    const file = new Resource(await api.zmodemOpenDownload(path));
    if (run.stop.signal.aborted || run.cancelTimer !== undefined) return closeFile(file);
    const download: Download = { file, name, total, received: 0, written: 0, packets: [], complete: false };
    run.receive = download;
    offer.on('complete', () => { run.offer = undefined; download.complete = true; });
    void offer.accept({ on_input: (bytes) => {
      if (run.cancelTimer !== undefined) return;
      download.received += bytes.length;
      if (download.received > (total ?? MAX_FILE)) throw new Error('接收数据超过文件大小');
      if (bytes.length) download.packets.push(bytes);
    } });
    startRateSampling(run, '正在下载');
    await flush(run);
  }

  function start(session: Session) {
    const run: Active = {
      session, stop: new AbortController(), output: [], sending: Promise.resolve(), progressAt: 0,
      progress: { direction: session.type === 'send' ? 'upload' : 'download', name: '', bytes: 0, total: null, bytesPerSecond: null,
        status: session.type === 'send' ? '选择上传文件' : '等待文件' },
    };
    active = run;
    terminal.options.disableStdin = true;
    update(run, {});
    session.on('garbage', (bytes) => {
      if (run.cancelTimer === undefined) terminal.write(Uint8Array.from(bytes));
    });
    session.set_sender((bytes) => {
      run.output.push(bytes);
      // Library keepalives and upload offer continuations can run outside consume().
      if (session.type === 'send') void flush(run);
    });
    const fail = (error: unknown) => finish(run, `传输失败：${String(error)}`, true);
    if (session.type === 'send') {
      configureUpload(run);
      void upload(run).catch(fail);
    } else {
      limitReceiveWindow(session);
      session.on('offer', (offer) => { void accept(run, offer).catch(fail); });
      void session.start();
      void flush(run);
    }
  }

  async function failInput(run: Active, error: unknown, operation: string, remaining: Uint8Array) {
    const peerAborted = run.session.aborted() && active === run;
    finish(run, peerAborted ? '远端已中止传输' : `${operation}失败：${String(error)}`, true);
    if (peerAborted) await consume(Uint8Array.from(run.session._input_buffer));
    await consume(remaining);
  }

  async function receive(run: Active, bytes: Uint8Array) {
    let at = 0;
    try {
      while (at < bytes.length && active === run) {
        const chunk = bytes.subarray(at, at + CHUNK);
        at += chunk.length;
        run.session.consume(Array.from(chunk));
        if (run.session._input_buffer.length > RECEIVE_WINDOW * 2) throw new Error('ZMODEM 数据帧过大');
        const download = run.receive;
        if (download) {
          const packets = download.packets.splice(0);
          if (packets.length) {
            const data = packets.flat();
            await api.zmodemWriteChunk(download.file.rid, data);
            run.stop.signal.throwIfAborted();
            download.written += data.length;
            if (run.receive === download) update(run, { bytes: download.written }, false);
          }
          if (download.complete && run.receive === download) {
            if (download.total !== null && download.written !== download.total) throw new Error('文件大小不一致');
            await api.zmodemCommitDownload(download.file.rid);
            run.receive = undefined;
            run.stop.signal.throwIfAborted();
            message(`下载完成：${download.name}`);
            update(run, { bytes: download.written, total: download.written, status: '保存完成' });
          }
        }
        await flush(run); // ACK / ZRINIT only after bytes are written / the file is saved.
        if (run.session.has_ended() && !run.session.aborted()) {
          const trailing = run.session.get_trailing_bytes();
          finish(run, run.cancelTimer !== undefined ? '已取消传输' : undefined);
          if (trailing.length) terminal.write(Uint8Array.from(trailing));
          return consume(bytes.subarray(at));
        }
      }
    } catch (error) {
      return failInput(run, error, '接收', bytes.subarray(at));
    }
    await consume(bytes.subarray(at));
  }

  async function consume(bytes: Uint8Array): Promise<void> {
    if (disposed || !bytes.length) return;
    let at = 0;
    if (draining) {
      for (; at < bytes.length; at++) {
        draining.cans = bytes[at] === CAN ? draining.cans + 1 : 0;
        if (draining.cans < 5) continue;
        clearTimeout(draining.timer);
        draining = undefined;
        // Include the last CAN: it may already be the prefix of a trailing packet.
        cancelTail = [CAN];
        terminal.options.disableStdin = false;
        at++;
        break;
      }
    }
    if (cancelTail) {
      const tail = cancelTail;
      for (; at < bytes.length; at++) {
        const byte = bytes[at];
        if (tail.length === 1 && byte !== 0x68) tail.length = 0;
        if (!tail.length && (byte === BACKSPACE || byte === 0x11)) continue;
        const trailer = CANCEL_TRAILERS.find((packet) => packet[tail.length] === byte && tail.every((value, i) => value === packet[i]));
        if (!trailer) {
          cancelTail = undefined;
          break;
        }
        tail.push(byte);
        if (trailer.length === tail.length) tail.length = 0;
      }
    }
    if (at === bytes.length) return;
    const run = active;
    if (run?.session.type === 'receive') return receive(run, bytes.subarray(at));
    if (run) {
      try {
        while (at < bytes.length && !run.session.has_ended()) {
          const chunk = bytes.subarray(at, at + CHUNK);
          at += chunk.length;
          run.session.consume(Array.from(chunk));
          const buffer = run.session._input_buffer;
          if (buffer.length > RECEIVE_WINDOW * 2) throw new Error('ZMODEM 响应过大');
          if (run.cancelTimer !== undefined) {
            // The sender parser consumes one header per call. A repeated ZRINIT can precede ZFIN in the same frame.
            while (buffer.length && !run.session.has_ended()) {
              const length = buffer.length;
              run.session._consume_first();
              if (buffer.length >= length) break;
            }
            if (run.session.has_ended()) {
              await flush(run); // Complete OO before restoring terminal input.
              if (active !== run) return;
              finish(run, '已取消上传');
              if (buffer.length) terminal.write(Uint8Array.from(buffer));
              return consume(bytes.subarray(at));
            }
          }
        }
      } catch (error) {
        return failInput(run, error, '上传', bytes.subarray(at));
      }
      return;
    }

    // Keep only a possible partial signature/header between SSH events. Don't send
    // the handshake to xterm or depend on the SSH event ending at the header boundary.
    const text: number[] = [];
    for (; at < bytes.length; at++) {
      pendingHeader.push(bytes[at]);
      while (pendingHeader.length && !SIGNATURE.every((byte, i) => i >= pendingHeader.length || pendingHeader[i] === byte)) {
        text.push(pendingHeader.shift()!);
      }
      if (pendingHeader.length < SIGNATURE.length) continue;
      if (bytes[at] === 10 || bytes[at] === 138) {
        const header = pendingHeader;
        pendingHeader = [];
        let session: Session | undefined;
        try { session = ZSession.parse(header.slice()); } catch { /* not a supported handshake */ }
        if (session) {
          if (text.length) terminal.write(Uint8Array.from(text));
          start(session);
          if (bytes[at + 1] === 17) at++;
          return consume(bytes.subarray(at + 1));
        }
        text.push(...header);
      } else if (pendingHeader.length === 20) {
        text.push(...pendingHeader);
        pendingHeader = [];
      }
    }
    if (text.length) terminal.write(Uint8Array.from(text));
  }

  return {
    consume,
    isTransferring: () => !!active || !!draining,
    cancel: () => {
      if (!active || active.cancelTimer !== undefined) return;
      const run = active;
      if (run.session.type === 'receive' && !run.session.has_ended()) {
        run.cancelTimer = closeOnCancelTimeout();
        update(run, { status: '正在取消传输' });
        if (run.receive) {
          void closeFile(run.receive.file);
          run.receive = undefined;
        }
        try {
          run.offer?.skip();
          run.offer = undefined;
          void flush(run);
        } catch (error) {
          finish(run, `取消失败：${String(error)}`, true);
        }
      } else {
        finish(run, '已取消传输', true);
      }
      terminal.focus();
    },
    dispose: () => {
      disposed = true;
      if (active) finish(active, undefined, true);
      if (draining) {
        clearTimeout(draining.timer);
        draining = undefined;
        terminal.options.disableStdin = false;
      }
    },
  };
}
