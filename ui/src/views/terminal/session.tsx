import * as React from "react";
import { wsUrl } from "@/api/client";
import { readFrame } from "@/api/frames";
import type { TerminalControlFrame, TerminalSessionInfo, TerminalUp } from "@/api/types";
import type { UnreadFrame } from "@/api/wire";
import { createTerminal, ensureFont, TERM_FONT, type KilnTerminal } from "@/components/terminal/xterm-setup";
import { terminalsAttach, type AttachOrder } from "./attach-order";
import { copyText, readClipboard } from "./clipboard";
import { unanswered } from "./replies";

/** A terminal socket's text frames, by tag: a frame with another isn't applied (`api/frames.ts`). */
const TERMINAL_FRAMES = { session: true, missing: true, reconnect: true, size: true, exit: true, error: true, refused: true } satisfies Record<TerminalControlFrame["type"], true>;

export type SessionState =
  | { kind: "connecting" }
  /** Received the server `session` frame; waiting for runner PTY readiness / first real byte. */
  | { kind: "starting"; stalled?: boolean; reason?: string }
  | { kind: "open" }
  /** Lost the connection; the shell keeps running and this view reattaches on its own. */
  | { kind: "reconnecting"; attempt: number; reason?: string }
  | { kind: "exited"; code: number | null }
  | { kind: "error"; message: string };

/** Bounded timeout while the WebSocket is `CONNECTING` or waiting for the server's `session` frame. */
export const CONNECT_TIMEOUT_MS = 10_000;
/** Bounded timeout after `session` while waiting for the runner PTY's first output byte. */
export const STARTING_TIMEOUT_MS = 8_000;
/** Flush threshold for coalescing high-rate output chunks per animation frame. */
export const WRITE_COALESCE_MAX_BYTES = 64 * 1024;

/**
 * Returns true when a replay payload is empty or only the server's 4-byte attribute reset (`\x1b[0m`),
 * meaning the runner PTY has not produced its first byte yet.
 */
export function isEmptyResetReplay(bytes: Uint8Array): boolean {
  return bytes.length === 0 || (bytes.length === 4 && bytes[0] === 0x1b && bytes[1] === 0x5b && bytes[2] === 0x30 && bytes[3] === 0x6d);
}

/**
 * Classifies permanent HTTP/WebSocket refusal close codes (`4401`, `4403`, `4404`, `1008`, `44xx`,
 * or auth/permission close reasons) so the client stops reconnecting and surfaces an actionable error.
 */
export function permanentCloseReason(code: number, reason?: string): string | null {
  const clean = reason?.trim() || "";
  if (code === 4401) return clean || "Authentication required to open terminal (4401)";
  if (code === 4403) return clean || "Permission denied for this terminal (4403)";
  if (code === 4404) return clean || "Terminal session or target not found (4404)";
  if (code === 1008) return clean || "Terminal connection refused by server policy (1008)";
  if (code >= 4400 && code < 4500) return clean || `Terminal connection refused (${code})`;
  if (clean && /unauthori[sz]ed|forbidden|auth.*refus|permission denied|terminal disabled|origin isn't/i.test(clean)) return clean;
  return null;
}

export type FrameHandle = { kind: "raf" | "timeout"; id: number };

export interface WriteBatcher {
  push(bytes: Uint8Array): void;
  flush(): void;
  clear(): void;
}

/**
 * Coalesces high-rate terminal output bursts into one `term.write` per animation frame (or immediately
 * once `maxBytes` accumulate) to avoid parser/layout thrash without introducing `useEffect`.
 */
export function createWriteBatcher<H = FrameHandle>(
  write: (bytes: Uint8Array) => void,
  scheduleFlush: (cb: () => void) => H,
  cancelFlush: (handle: H) => void,
  maxBytes = WRITE_COALESCE_MAX_BYTES,
): WriteBatcher {
  const chunks: Uint8Array[] = [];
  let total = 0;
  let scheduled: H | null = null;

  const flush = () => {
    if (scheduled !== null) {
      const h = scheduled;
      scheduled = null;
      cancelFlush(h);
    }
    if (chunks.length === 0) return;
    if (chunks.length === 1) {
      const single = chunks[0];
      chunks.length = 0;
      total = 0;
      if (single) write(single);
      return;
    }
    const merged = new Uint8Array(total);
    let offset = 0;
    for (const c of chunks) {
      merged.set(c, offset);
      offset += c.length;
    }
    chunks.length = 0;
    total = 0;
    write(merged);
  };

  return {
    push(bytes) {
      if (bytes.length === 0) return;
      chunks.push(bytes);
      total += bytes.length;
      if (total >= maxBytes) {
        flush();
        return;
      }
      if (scheduled === null) scheduled = scheduleFlush(flush);
    },
    flush,
    clear() {
      if (scheduled !== null) {
        const h = scheduled;
        scheduled = null;
        cancelFlush(h);
      }
      chunks.length = 0;
      total = 0;
    },
  };
}

export interface TerminalSink {
  write: (data: string | Uint8Array, onDone?: () => void) => void;
  reset: () => void;
  focus: () => void;
}

export interface SocketLike {
  readonly readyState: number;
  binaryType: string;
  onmessage: ((ev: { data: unknown }) => void) | null;
  onclose: ((ev: { code?: number; reason?: string }) => void) | null;
  send(data: string | Uint8Array<ArrayBuffer>): void;
  close(): void;
}

export interface TerminalConnectionOptions {
  tabId: string;
  target: string;
  getSessionId: () => string | null;
  setSessionId: (id: string) => void;
  getEndpoint: () => string | undefined;
  isActive: () => boolean;
  initialSize: () => Size;
  onState: (state: SessionState) => void;
  onSession: (info: TerminalSessionInfo) => void;
  onSize: (size: Size) => void;
  onClosed: () => void;
  onAheadChange?: (ahead: boolean, readingPart: boolean) => void;
  onReadyForClaim?: () => void;
  attachOrder?: AttachOrder;
  createSocket?: (url: string) => SocketLike;
  buildUrl?: (path: string) => string;
  setTimer?: (fn: () => void, ms: number) => number;
  clearTimer?: (id: number) => void;
  scheduleFrame?: (cb: () => void) => FrameHandle;
  cancelFrame?: (handle: FrameHandle) => void;
  connectTimeoutMs?: number;
  startingTimeoutMs?: number;
  wsOpenState?: number;
  wsClosedState?: number;
}

export interface TerminalConnection {
  stop: () => void;
  kick: () => void;
  send: (data: string | Uint8Array<ArrayBuffer>) => void;
  isOpen: () => boolean;
  attachTerminal: (sink: TerminalSink) => void;
}

type BufferedOp = { kind: "reset" } | { kind: "write"; data: string | Uint8Array; onDone?: () => void } | { kind: "focus" };

/**
 * Pure WebSocket lifecycle controller for a terminal tab:
 * - dials immediately (in parallel with `ensureFont()`), buffering early writes until xterm mounts,
 * - enforces bounded `CONNECT_TIMEOUT_MS` (10 s) pre-`session` and `STARTING_TIMEOUT_MS` (8 s) pre-first-byte,
 * - distinguishes `"starting"` from `"open"`,
 * - stops reconnecting on permanent refusal close codes (`4401`, `4403`, `4404`, `1008`, `44xx`),
 * - coalesces high-rate streaming writes via `createWriteBatcher`.
 */
export function createTerminalConnection(opts: TerminalConnectionOptions): TerminalConnection {
  const order = opts.attachOrder ?? terminalsAttach;
  const openState = opts.wsOpenState ?? (typeof WebSocket !== "undefined" ? WebSocket.OPEN : 1);
  const closedState = opts.wsClosedState ?? (typeof WebSocket !== "undefined" ? WebSocket.CLOSED : 3);
  const connectTimeoutMs = opts.connectTimeoutMs ?? CONNECT_TIMEOUT_MS;
  const startingTimeoutMs = opts.startingTimeoutMs ?? STARTING_TIMEOUT_MS;
  const setTimer = opts.setTimer ?? ((fn, ms) => window.setTimeout(fn, ms));
  const clearTimer = opts.clearTimer ?? ((id) => window.clearTimeout(id));
  const buildUrl = opts.buildUrl ?? wsUrl;
  const createSocket =
    opts.createSocket ??
    ((url: string) => {
      const sock = new WebSocket(url);
      return sock as unknown as SocketLike;
    });
  const scheduleFrame =
    opts.scheduleFrame ??
    ((cb: () => void): FrameHandle => {
      if (typeof requestAnimationFrame === "function" && opts.isActive() && (typeof document === "undefined" || document.visibilityState === "visible")) {
        return { kind: "raf", id: requestAnimationFrame(cb) };
      }
      return { kind: "timeout", id: setTimer(cb, 16) };
    });
  const cancelFrame =
    opts.cancelFrame ??
    ((handle: FrameHandle) => {
      if (handle.kind === "raf") {
        if (typeof cancelAnimationFrame === "function") cancelAnimationFrame(handle.id);
      } else {
        clearTimer(handle.id);
      }
    });

  let stopped = false;
  let ended = false;
  let attempt = 0;
  let retryTimer = 0;
  let connectTimer = 0;
  let startingTimer = 0;
  let ws: SocketLike | null = null;
  let leaveTurn: (() => void) | null = null;
  let sink: TerminalSink | null = null;
  const earlyOps: BufferedOp[] = [];

  const emitWrite = (data: string | Uint8Array, onDone?: () => void) => {
    if (sink) sink.write(data, onDone);
    else earlyOps.push({ kind: "write", data, onDone });
  };
  const emitReset = () => {
    if (sink) sink.reset();
    else earlyOps.push({ kind: "reset" });
  };
  const emitFocus = () => {
    if (sink) sink.focus();
    else earlyOps.push({ kind: "focus" });
  };

  const batcher = createWriteBatcher((bytes) => emitWrite(bytes), scheduleFrame, cancelFrame);

  const clearTimers = () => {
    if (connectTimer) {
      clearTimer(connectTimer);
      connectTimer = 0;
    }
    if (startingTimer) {
      clearTimer(startingTimer);
      startingTimer = 0;
    }
  };

  const turnOver = () => order.done(opts.tabId);

  const schedule = (fast = false, reason?: string) => {
    if (stopped || ended) return;
    if (retryTimer) clearTimer(retryTimer);
    const delay = fast ? 150 : (BACKOFF_MS[Math.min(attempt, BACKOFF_MS.length - 1)] ?? 4000);
    attempt += 1;
    opts.onState({ kind: "reconnecting", attempt, reason });
    retryTimer = setTimer(connect, delay);
  };

  /** Detach `sock`, release its attach turn, close it, and schedule exactly one reconnect. */
  const closeAndSchedule = (sock: SocketLike, fast: boolean, reason?: string) => {
    if (ws !== sock) return;
    ws = null;
    clearTimers();
    batcher.flush();
    opts.onAheadChange?.(false, false);
    turnOver();
    sock.close();
    schedule(fast, reason);
  };

  function connect() {
    if (stopped || ended) return;
    leaveTurn = order.ask(opts.tabId, opts.isActive, attach);
  }

  function attach() {
    if (stopped || ended) return;
    clearTimers();
    batcher.clear();
    const params = new URLSearchParams();
    const existing = opts.getSessionId();
    const reattach = existing !== null;
    if (existing) params.set("session", existing);
    else {
      const d = opts.initialSize();
      params.set("target", opts.target);
      params.set("cols", String(d.cols));
      params.set("rows", String(d.rows));
    }
    // The session's screen ahead of its replay, where it has a replay worth that (a server that doesn't know this sends the replay alone).
    params.set("first", "screen");
    const sock = createSocket(buildUrl(`${opts.getEndpoint() ?? "/api/terminal/ws"}?${params}`));
    sock.binaryType = "arraybuffer";
    ws = sock;
    if (!reattach) opts.onState({ kind: "connecting" });

    let coming: "screen" | "replay" | "output" = "output";
    let replayed = false;
    let opened = false;
    let gotSession = false;

    const markOpen = () => {
      if (opened) return;
      opened = true;
      if (startingTimer) {
        clearTimer(startingTimer);
        startingTimer = 0;
      }
      opts.onState({ kind: "open" });
    };

    const armStartingTimeout = () => {
      if (startingTimer) clearTimer(startingTimer);
      startingTimer = setTimer(() => {
        startingTimer = 0;
        if (stopped || ended || ws !== sock || opened) return;
        opts.onState({
          kind: "starting",
          stalled: true,
          reason: `Waiting for runner PTY (no output after ${Math.round(startingTimeoutMs / 1000)}s)`,
        });
      }, startingTimeoutMs);
    };

    // Bounded pre-`session` connect timeout: detach and schedule immediately so a stalled
    // CONNECTING socket that delays or skips `onclose` never stalls reconnection.
    connectTimer = setTimer(() => {
      connectTimer = 0;
      if (stopped || ended || ws !== sock || gotSession) return;
      closeAndSchedule(sock, false, `Connection timed out after ${Math.round(connectTimeoutMs / 1000)}s`);
    }, connectTimeoutMs);

    sock.onmessage = (ev) => {
      if (ws !== sock) return;
      if (typeof ev.data !== "string") {
        const bytes = ev.data instanceof Uint8Array ? ev.data : new Uint8Array(ev.data as ArrayBuffer);
        if (coming === "screen") {
          coming = "replay";
          markOpen();
          batcher.flush();
          emitWrite(fromFresh(bytes), () => {
            if (ws === sock) opts.onAheadChange?.(true, false);
          });
        } else if (coming === "replay") {
          coming = "output";
          replayed = true;
          markOpen();
          batcher.flush();
          emitWrite(fromFresh(bytes), () => {
            turnOver();
            if (ws !== sock) return;
            opts.onAheadChange?.(false, false);
            opts.onReadyForClaim?.();
          });
        } else if (!replayed) {
          replayed = true;
          if (!isEmptyResetReplay(bytes)) {
            markOpen();
            batcher.flush();
            emitWrite(bytes, turnOver);
          } else {
            // Empty server reset prefix (`\x1b[0m`) on a brand-new session: release attach turn
            // immediately, but stay in `"starting"` until the runner PTY sends its first real byte.
            turnOver();
            if (bytes.length > 0) emitWrite(bytes);
          }
        } else {
          markOpen();
          batcher.push(bytes);
        }
        return;
      }
      // Applied only when it reads as one of the socket's frames; else the server, which sent it, is told.
      const read = readFrame<TerminalControlFrame>(ev.data, "type", TERMINAL_FRAMES);
      if ("unread" in read) {
        if (sock.readyState === openState) sock.send(JSON.stringify(read.unread satisfies UnreadFrame));
        return;
      }
      const msg = read.frame;
      if (connectTimer && msg.type !== "refused") {
        clearTimer(connectTimer);
        connectTimer = 0;
      }
      switch (msg.type) {
        case "refused":
          return;
        case "session": {
          gotSession = true;
          opts.setSessionId(msg.session.id);
          opts.onSession(msg.session);
          coming = msg.screen ? "screen" : "output";
          opts.onAheadChange?.(msg.screen === true, msg.screen === true);
          if (reattach && !msg.screen) {
            batcher.clear();
            emitReset();
          }
          opts.onSize({ cols: msg.session.cols, rows: msg.session.rows });
          attempt = 0;
          opts.onState({ kind: "starting" });
          armStartingTimeout();
          if (opts.isActive()) {
            if (!msg.screen) opts.onReadyForClaim?.();
            emitFocus();
          }
          return;
        }
        case "size":
          opts.onSize({ cols: msg.cols, rows: msg.rows });
          return;
        case "missing":
          closeAndSchedule(sock, false, "Session not ready yet on server");
          return;
        case "reconnect":
          closeAndSchedule(sock, true, "Runner reconnecting");
          return;
        case "exit":
          clearTimers();
          batcher.flush();
          ended = true;
          opts.onState({ kind: "exited", code: msg.code ?? null });
          emitWrite(`\r\n\x1b[2m\x1b[38;2;151;153;159m[process exited${msg.code !== null && msg.code !== undefined ? ` with code ${msg.code}` : ""}]\x1b[0m\r\n`);
          return;
        case "error":
          clearTimers();
          batcher.flush();
          ended = true;
          if (msg.message === "session closed") {
            opts.onClosed();
            return;
          }
          opts.onState({ kind: "error", message: msg.message });
          emitWrite(`\r\n\x1b[38;2;209;170;173m[error] ${msg.message}\x1b[0m\r\n`);
          return;
      }
    };

    sock.onclose = (ev) => {
      if (ws !== sock) return;
      ws = null;
      clearTimers();
      batcher.flush();
      opts.onAheadChange?.(false, false);
      turnOver();
      if (stopped || ended) return;
      const permanent = permanentCloseReason(ev?.code ?? 0, ev?.reason);
      if (permanent) {
        ended = true;
        opts.onState({ kind: "error", message: permanent });
        emitWrite(`\r\n\x1b[38;2;209;170;173m[error] ${permanent}\x1b[0m\r\n`);
        return;
      }
      const why = ev?.reason?.trim() || undefined;
      schedule(false, why);
    };
  }

  connect();

  return {
    stop() {
      stopped = true;
      if (retryTimer) {
        clearTimer(retryTimer);
        retryTimer = 0;
      }
      clearTimers();
      batcher.clear();
      leaveTurn?.();
      leaveTurn = null;
      const cur = ws;
      ws = null;
      opts.onAheadChange?.(false, false);
      cur?.close();
    },
    kick() {
      if (!stopped && !ended && (!ws || ws.readyState === closedState)) {
        if (retryTimer) {
          clearTimer(retryTimer);
          retryTimer = 0;
        }
        attempt = 0;
        connect();
      }
    },
    send(data) {
      if (ws?.readyState === openState) ws.send(data);
    },
    isOpen() {
      return ws?.readyState === openState;
    },
    attachTerminal(nextSink) {
      sink = nextSink;
      if (earlyOps.length > 0) {
        const pending = earlyOps.splice(0, earlyOps.length);
        for (const op of pending) {
          if (op.kind === "reset") nextSink.reset();
          else if (op.kind === "focus") nextSink.focus();
          else nextSink.write(op.data, op.onDone);
        }
      }
    },
  };
}

export interface SessionHandle {
  reconnect: () => void;
  focus: () => void;
  clear: () => void;
  /** Copy the selection; false when nothing is selected. */
  copySelection: () => Promise<boolean>;
  /** Paste the clipboard into the session; false when the browser won't hand it over. */
  paste: () => Promise<boolean>;
  /** Paste this text (bracketed when the program asks for it). */
  pasteText: (text: string) => void;
  /** The session's text: the scrollback and the screen. */
  text: () => string;
  /** Send bytes to the shell as if typed (on-screen keyboard). */
  send: (bytes: string) => void;
  /** The program's application-cursor mode (arrows encode differently in vim, less, TUIs). */
  appCursor: () => boolean;
}

interface Props {
  /** Stable id of the tab this view belongs to (passed back to every callback). */
  tabId: string;
  /** Server session to attach to; null opens a new session on `target`. */
  sessionId: string | null;
  target: string;
  /** The WebSocket path to attach over (default `/api/terminal/ws`; a CI leg's is `/api/ci/legs/:id/terminal`). */
  endpoint?: string;
  /** The selected tab of a visible terminal page: the view the user is using right now. */
  active: boolean;
  fontSize: number;
  copyOnSelect: boolean;
  /** Whether tapping the terminal may open the device keyboard (false while the full kiln keyboard is in use). */
  deviceKeyboard: boolean;
  onState: (tabId: string, s: SessionState) => void;
  onTitle: (tabId: string, title: string) => void;
  /** The server confirmed which session this view is on (first frame of every attach). */
  onSession: (tabId: string, info: TerminalSessionInfo) => void;
  /** The session was ended (from this device or another): this tab should go. */
  onClosed: (tabId: string) => void;
  /** A finger scrolled the terminal, or tapped it (the on-screen keyboard folds and returns like a phone's). */
  onGesture?: (tabId: string, g: "scroll" | "tap") => void;
  onRenderer?: (r: "webgl" | "dom") => void;
}

interface Size {
  cols: number;
  rows: number;
}

const encoder = new TextEncoder();
/**
 * `bytes` behind a full reset (RIS), as one write: xterm reads a write whole before it draws again, so the
 * terminal goes from what it showed to what `bytes` draw on a fresh one with no frame of it empty between.
 */
function fromFresh(bytes: Uint8Array): Uint8Array<ArrayBuffer> {
  const out = new Uint8Array(bytes.length + 2);
  out.set([0x1b, 0x63]);
  out.set(bytes, 2);
  return out;
}
/** Reattach delays: quick at first (server restarts take ~1-2 s), then patient. */
const BACKOFF_MS = [250, 500, 1000, 1500, 2500, 4000];
/** Window titles change constantly while AI harnesses work (spinners): report at most this often. */
const TITLE_EVERY_MS = 250;
/** While the view's space is changing (keyboard resize, rotation), size changes go out at most this often. */
const RESIZE_SETTLE_MS = 60;
/** Smallest font a view shrinks to while showing a session sized by a bigger screen. */
const MIN_FONT = 6;
/** Finger travel before a touch counts as a scroll instead of a tap. */
const TAP_SLOP_PX = 6;

/**
 * One terminal view: xterm.js attached to a server-side session over /api/terminal/ws.
 *
 * Size: a session has one size, shared by every device viewing it, and the device in use sets it —
 * the selected tab claims its full size when it attaches, when its space changes, and when the user
 * touches or types in it. Every other view (other devices, hidden tabs) draws at exactly the size
 * the server announces, shrinking its font to fit, so a program's cursor-addressed redraws land in
 * the right cells everywhere. Hidden tabs never resize a session and don't render.
 *
 * Connection: the shell lives on the server or a machine, not in this page. When the socket drops,
 * the view keeps reattaching by session id and repaints from the server's replay.
 *
 * The screen first (W21-R02): a shell with a long history is sent the newest part of its replay ahead of
 * it, the last screen of lines, which draw its screen (the replay is up to 256 KiB, which is what a slow
 * link takes its time over). The view shows that as soon as it's in, and the replay then draws the same
 * screen with its scrollback above it, in one write: nothing on the screen moves as it comes. What the
 * part asks of the terminal isn't answered: the replay asks it again.
 *
 * In turn (W21-R02): the view in use attaches at once, and the others one at a time after it
 * (`attach-order.ts`), so a page of terminals doesn't put the one in view behind the others' replays.
 */
const TerminalSessionView = React.forwardRef<SessionHandle, Props>(function TerminalSession(
  { tabId, sessionId, target, endpoint, active, fontSize, copyOnSelect, deviceKeyboard, onState, onTitle, onSession, onClosed, onGesture, onRenderer },
  ref,
) {
  const hostRef = React.useRef<HTMLDivElement>(null);
  const kRef = React.useRef<KilnTerminal | null>(null);
  const sessionRef = React.useRef<string | null>(sessionId);
  /** The connection to the session: started immediately in parallel with `ensureFont()`, again on reconnect(). */
  const connRef = React.useRef<TerminalConnection | null>(null);
  /** Inline diagnostic notice when startup stalls past 8s or connection times out (cleared on open/exit/error). */
  const [notice, setNotice] = React.useState<{ text: string; retryable: boolean } | null>(null);
  // Everything handlers read lives in refs: handlers never go stale and nothing re-renders for them.
  const live = React.useRef({ tabId, endpoint, active, fontSize, copyOnSelect, deviceKeyboard, onState, onTitle, onSession, onClosed, onGesture, onRenderer });
  live.current = { tabId, endpoint, active, fontSize, copyOnSelect, deviceKeyboard, onState, onTitle, onSession, onClosed, onGesture, onRenderer };
  /** The session's size as the server last announced it. */
  const sessionSize = React.useRef<Size | null>(null);
  /** The size that fills this view at the user's font size (measured on layout changes only). */
  const desired = React.useRef<Size | null>(null);
  const pendingSize = React.useRef<Size | null>(null);
  const sendTimer = React.useRef(0);
  /** A screen sent ahead of its replay is showing: until the replay is in, this view draws at the session's size and doesn't take it. */
  const aheadOfReplay = React.useRef(false);
  /** The part sent ahead of a replay is still to be read: what it asks of the terminal goes unanswered (`replies.ts`). */
  const readingPart = React.useRef(false);

  /** Cells that fill the view at the user's font size. Reads layout: only on layout changes. */
  const measure = React.useCallback((): Size | null => {
    const k = kRef.current;
    const host = hostRef.current;
    if (!k || !host || host.clientWidth < 20 || host.clientHeight < 20) return null;
    const base = live.current.fontSize;
    if (k.term.options.fontSize !== base) k.term.options.fontSize = base;
    const d = k.fit.proposeDimensions();
    if (!d || !Number.isFinite(d.cols) || !Number.isFinite(d.rows)) return null;
    desired.current = { cols: Math.max(2, d.cols), rows: Math.max(2, d.rows) };
    return desired.current;
  }, []);

  /** Draw at the view's own scale again (it is the one in use, or the session fits it). */
  const unscale = React.useCallback(() => {
    const el = kRef.current?.term.element;
    if (el?.style.transform) el.style.transform = "";
  }, []);

  /** Send the claimed size, unless the session already has it. */
  const flushSize = React.useCallback(() => {
    window.clearTimeout(sendTimer.current);
    sendTimer.current = 0;
    const d = pendingSize.current;
    pendingSize.current = null;
    const conn = connRef.current;
    if (!d || !conn?.isOpen()) return;
    const cur = sessionSize.current;
    if (cur && cur.cols === d.cols && cur.rows === d.rows) return;
    sessionSize.current = d;
    conn.send(JSON.stringify({ type: "resize", cols: d.cols, rows: d.rows } satisfies TerminalUp));
  }, []);

  /**
   * This view is the one in use: draw at its full size and make that the session's size.
   * `remeasure` reads layout (space changed); typing passes false and costs no layout work.
   * `urgent` sends at once; space changes settle first so a drag doesn't flood the program.
   */
  const claim = React.useCallback(
    (remeasure: boolean, urgent: boolean) => {
      const k = kRef.current;
      // The screen and the replay behind it are of the session's size: this view's comes once both are drawn.
      if (aheadOfReplay.current) return;
      const d = remeasure ? measure() : desired.current;
      if (!k || !d) return;
      const base = live.current.fontSize;
      if (k.term.options.fontSize !== base) k.term.options.fontSize = base;
      unscale();
      if (k.term.cols !== d.cols || k.term.rows !== d.rows) k.term.resize(d.cols, d.rows);
      const cur = sessionSize.current;
      if (cur && cur.cols === d.cols && cur.rows === d.rows) {
        pendingSize.current = null;
        return;
      }
      pendingSize.current = d;
      if (urgent) flushSize();
      else if (!sendTimer.current) sendTimer.current = window.setTimeout(flushSize, RESIZE_SETTLE_MS);
    },
    [measure, flushSize, unscale],
  );

  /**
   * Draw the session at the size the server announced: shrink the font when it is bigger than
   * this view, and below the smallest font, scale the whole grid down so it is all still in view
   * (until this device is used, which takes the size back).
   */
  const follow = React.useCallback(() => {
    const k = kRef.current;
    const want = sessionSize.current;
    if (!k || !want) return;
    const fits = measure(); // null while hidden: then only the grid follows
    let shrinkMore = false;
    if (fits) {
      const base = live.current.fontSize;
      let font = Math.max(MIN_FONT, Math.floor(base * Math.min(1, fits.cols / want.cols, fits.rows / want.rows) * 2) / 2);
      // Cell sizes round, so check the guess against the real metrics and step down until it fits.
      for (let i = 0; i < 6; i++) {
        if (k.term.options.fontSize !== font) k.term.options.fontSize = font;
        const d = k.fit.proposeDimensions();
        if (!d || (d.cols >= want.cols && d.rows >= want.rows)) break;
        if (font <= MIN_FONT) {
          shrinkMore = true;
          break;
        }
        font = Math.max(MIN_FONT, font - 0.5);
      }
    }
    if (k.term.cols !== want.cols || k.term.rows !== want.rows) k.term.resize(want.cols, want.rows);
    const el = k.term.element;
    const host = hostRef.current;
    const screen = el?.querySelector<HTMLElement>(".xterm-screen");
    if (shrinkMore && el && host && screen && screen.offsetWidth > 0) {
      const scale = Math.min(1, host.clientWidth / screen.offsetWidth, host.clientHeight / screen.offsetHeight);
      el.style.transformOrigin = "0 0";
      el.style.transform = `scale(${scale.toFixed(4)})`;
    } else {
      unscale();
    }
  }, [measure, unscale]);

  /** Lay the view out for its role after its space changed. */
  const layout = React.useCallback(() => {
    if (live.current.active && !aheadOfReplay.current) claim(true, false);
    else follow();
  }, [claim, follow]);

  const sendBytes = React.useCallback(
    (data: string | Uint8Array<ArrayBuffer>) => {
      const conn = connRef.current;
      if (!conn?.isOpen()) return;
      // Typing here makes this the device in use (tmux's "latest" sizing): take the size back.
      if (live.current.active) claim(false, true);
      conn.send(typeof data === "string" ? encoder.encode(data) : data);
    },
    [claim],
  );

  /* ---- device keyboard: suppressed while the kiln keyboard is in use ---- */
  const applyInputMode = React.useCallback(() => {
    const ta = kRef.current?.term.textarea;
    if (!ta) return;
    if (live.current.deviceKeyboard) ta.removeAttribute("inputmode");
    else ta.setAttribute("inputmode", "none");
    ta.setAttribute("autocapitalize", "off");
    ta.setAttribute("autocorrect", "off");
    ta.setAttribute("spellcheck", "false");
  }, []);

  /** Estimate initial cell dimensions even before xterm mounts (parallel font + WS dial). */
  const estimateInitialSize = React.useCallback((): Size => {
    const d = measure();
    if (d) return d;
    const k = kRef.current;
    if (k) return { cols: k.term.cols, rows: k.term.rows };
    const host = hostRef.current;
    if (host && host.clientWidth >= 20 && host.clientHeight >= 20) {
      const font = Math.max(MIN_FONT, live.current.fontSize);
      return {
        cols: Math.max(2, Math.floor(host.clientWidth / (font * 0.62))),
        rows: Math.max(2, Math.floor(host.clientHeight / (font * 1.25))),
      };
    }
    return { cols: 120, rows: 40 };
  }, [measure]);

  const makeSink = React.useCallback(
    (k: KilnTerminal): TerminalSink => ({
      write: (data, onDone) => k.term.write(data, onDone),
      reset: () => k.term.reset(),
      focus: () => k.term.focus(),
    }),
    [],
  );

  /* ---- websocket: dial immediately (in parallel with ensureFont), reattach on transient drop ---- */
  const startConnection = React.useCallback(() => {
    connRef.current?.stop();
    setNotice(null);
    const conn = createTerminalConnection({
      tabId: live.current.tabId,
      target,
      getSessionId: () => sessionRef.current,
      setSessionId: (id) => {
        sessionRef.current = id;
      },
      getEndpoint: () => live.current.endpoint,
      isActive: () => live.current.active,
      initialSize: estimateInitialSize,
      onState: (st) => {
        if (st.kind === "starting" && st.stalled) {
          setNotice({ text: st.reason ?? "Waiting for runner PTY…", retryable: true });
        } else if (st.kind === "reconnecting" && st.reason) {
          setNotice({ text: `${st.reason} · reconnecting (attempt ${st.attempt})`, retryable: true });
        } else if (st.kind === "open" || st.kind === "exited" || st.kind === "error") {
          setNotice(null);
        }
        live.current.onState(live.current.tabId, st);
      },
      onSession: (info) => live.current.onSession(live.current.tabId, info),
      onSize: (size) => {
        sessionSize.current = size;
        follow();
      },
      onClosed: () => live.current.onClosed(live.current.tabId),
      onAheadChange: (ahead, reading) => {
        aheadOfReplay.current = ahead;
        readingPart.current = reading;
      },
      onReadyForClaim: () => {
        if (live.current.active) requestAnimationFrame(() => claim(true, true));
      },
    });
    if (kRef.current) conn.attachTerminal(makeSink(kRef.current));

    const onOnline = () => conn.kick();
    const onVisible = () => {
      if (document.visibilityState !== "visible") return;
      conn.kick();
      if (live.current.active) claim(true, true);
    };
    window.addEventListener("online", onOnline);
    document.addEventListener("visibilitychange", onVisible);

    const wrapped: TerminalConnection = {
      stop: () => {
        window.removeEventListener("online", onOnline);
        document.removeEventListener("visibilitychange", onVisible);
        conn.stop();
      },
      kick: () => conn.kick(),
      send: (d) => conn.send(d),
      isOpen: () => conn.isOpen(),
      attachTerminal: (s) => conn.attachTerminal(s),
    };
    connRef.current = wrapped;
  }, [estimateInitialSize, follow, claim, makeSink, target]);

  /* ---- terminal instance: created with its element, gone with it ---- */
  const hostEl = React.useCallback((host: HTMLDivElement | null) => {
    if (!host) return;
    hostRef.current = host;
    let disposed = false;
    let k: KilnTerminal | null = null;
    const subs: { dispose(): void }[] = [];
    let titleTimer = 0;
    let pendingTitle: string | null = null;

    // Dial WebSocket immediately in parallel with font loading so slow webfont loads never delay
    // connecting; early bytes buffer inside `connRef.current` until xterm mounts below.
    startConnection();

    void ensureFont().then(() => {
      if (disposed) return;
      k = createTerminal(host, { fontSize: live.current.fontSize });
      kRef.current = k;
      live.current.onRenderer?.(k.renderer());
      const term = k.term;

      // Let the browser handle copy/paste chords; everything else goes to the PTY.
      // Copy and paste like a desktop terminal. The selection is xterm's own (not the page's), so
      // copying is done here, and works over plain HTTP too. Ctrl+C with nothing selected still
      // interrupts; Ctrl+V still reaches the program (vim's block select); Cmd+V and Ctrl+Shift+V
      // paste through the browser's paste event.
      term.attachCustomKeyEventHandler((e) => {
        if (e.type !== "keydown") return true;
        const key = e.key.toLowerCase();
        const mod = e.ctrlKey || e.metaKey;
        if (mod && key === "c" && (e.shiftKey || e.metaKey || term.hasSelection())) {
          const sel = term.getSelection();
          if (sel) void copyText(sel);
          if (sel || e.metaKey || e.shiftKey) {
            e.preventDefault();
            return false;
          }
        }
        if ((e.metaKey && key === "v") || (e.ctrlKey && e.shiftKey && key === "v")) return false;
        return true;
      });

      subs.push(
        ...unanswered(term, () => readingPart.current),
        term.onData((d) => sendBytes(d)),
        term.onBinary((d) => {
          const buf = new Uint8Array(d.length);
          for (let i = 0; i < d.length; i++) buf[i] = d.charCodeAt(i) & 0xff;
          sendBytes(buf);
        }),
        // Coalesced: at most one report per TITLE_EVERY_MS, with the latest title.
        term.onTitleChange((t) => {
          pendingTitle = t;
          if (titleTimer) return;
          titleTimer = window.setTimeout(() => {
            titleTimer = 0;
            if (pendingTitle !== null) live.current.onTitle(live.current.tabId, pendingTitle);
            pendingTitle = null;
          }, TITLE_EVERY_MS);
        }),
        term.onSelectionChange(() => {
          if (!live.current.copyOnSelect) return;
          const sel = term.getSelection();
          if (sel) void copyText(sel);
        }),
      );

      // A web font that lands after the first measurement (slow phone link) leaves cells sized for
      // the fallback font and glyphs overlapping: measure again once it arrives.
      if (typeof document !== "undefined" && "fonts" in document && !document.fonts.check(`13px "Geist Mono Variable"`)) {
        const remeasure = () => {
          const t = kRef.current?.term;
          if (!t) return;
          // A different but equivalent family string makes xterm re-measure its cells.
          t.options.fontFamily = t.options.fontFamily === TERM_FONT ? `${TERM_FONT}, monospace` : TERM_FONT;
          requestAnimationFrame(layout);
        };
        document.fonts.addEventListener("loadingdone", remeasure, { once: true });
        subs.push({ dispose: () => document.fonts.removeEventListener("loadingdone", remeasure) });
      }

      // The terminal exists: apply keyboard mode, attach to the already-dialing connection
      // (flushing any buffered early replay/output bytes), and take the size if in use.
      applyInputMode();
      follow();
      connRef.current?.attachTerminal(makeSink(k));
      if (live.current.active)
        requestAnimationFrame(() => {
          claim(true, true);
          kRef.current?.term.focus();
        });
    });

    // Space changes (rotation, keyboard shown/resized, window resize): lay out once per frame.
    let raf = 0;
    const ro = new ResizeObserver(() => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(layout);
    });
    ro.observe(host);

    // Touching the terminal makes this the device in use.
    const onPointerDown = () => {
      if (live.current.active) claim(false, true);
    };
    host.addEventListener("pointerdown", onPointerDown, { passive: true });

    // Scrolling, by finger and by wheel, handled here in the capture phase (xterm's own handling
    // moves 3 rows per wheel notch however fast the wheel spins, and its touch gestures would
    // scroll a second time or turn a swipe into a tap). Shells scroll their scrollback; programs
    // that track the mouse get wheel input and full-screen programs get arrow keys, as xterm
    // sends them for a mouse wheel.
    let carry = 0;
    const rowHeight = () => {
      const t = kRef.current?.term;
      const screen = host.querySelector(".xterm-screen");
      return t && screen && t.rows > 0 ? Math.max(4, screen.clientHeight / t.rows) : 16;
    };
    /** The program gets wheel input (mouse tracking) or arrow keys (full screen) rather than a scroll. */
    const programScrolls = (t: KilnTerminal["term"]) => t.modes.mouseTrackingMode !== "none" || t.buffer.active.type === "alternate";
    const scrollRows = (n: number) => {
      const t = kRef.current?.term;
      if (!t || n === 0) return;
      if (programScrolls(t)) {
        host.querySelector(".xterm-screen")?.dispatchEvent(new WheelEvent("wheel", { deltaY: n, deltaMode: 1, bubbles: true, cancelable: true }));
      } else {
        t.scrollLines(n);
      }
    };
    const advance = (px: number) => {
      carry += px;
      const h = rowHeight();
      const rows = Math.trunc(carry / h);
      if (rows !== 0) {
        carry -= rows * h;
        scrollRows(rows);
      }
    };

    // Wheel: a trackpad scrolls with the fingers, pixel for pixel (its momentum comes from the
    // system); a mouse wheel moves 3 rows a notch when turned slowly and up to 15 when spun.
    let lastNotch = 0;
    const onWheel = (e: WheelEvent) => {
      const t = kRef.current?.term;
      if (!t || e.ctrlKey || e.deltaY === 0 || Math.abs(e.deltaX) > Math.abs(e.deltaY) || programScrolls(t)) return;
      e.preventDefault();
      e.stopPropagation();
      const legacy = (e as WheelEvent & { wheelDeltaY?: number }).wheelDeltaY ?? 0;
      const notch = e.deltaMode === WheelEvent.DOM_DELTA_LINE || (legacy !== 0 && legacy % 120 === 0 && Math.abs(e.deltaY) >= 50);
      if (e.deltaMode === WheelEvent.DOM_DELTA_PAGE) {
        t.scrollLines(Math.sign(e.deltaY) * t.rows);
      } else if (notch) {
        const now = performance.now();
        const gap = now - lastNotch;
        lastNotch = now;
        const perNotch = gap > 160 ? 3 : gap > 90 ? 5 : gap > 45 ? 9 : 15;
        const notches = e.deltaMode === WheelEvent.DOM_DELTA_LINE ? Math.max(1, Math.round(Math.abs(e.deltaY) / 3)) : Math.max(1, Math.round(Math.abs(legacy) / 120));
        t.scrollLines(Math.sign(e.deltaY) * perNotch * notches);
      } else {
        advance(e.deltaY);
      }
    };
    host.addEventListener("wheel", onWheel, { passive: false, capture: true });

    // Touch: the content follows the finger row for row, then glides on with momentum (iOS-like
    // deceleration); flicking again while it glides adds to the speed.
    let startY = 0;
    let lastY: number | null = null;
    let lastT = 0;
    let scrolling = false;
    let velocity = 0;
    let glide = 0;
    let glideV = 0;
    let boost = 0;
    const stopGlide = () => {
      cancelAnimationFrame(glide);
      glide = 0;
    };
    const onTouchStart = (e: TouchEvent) => {
      // Catching a glide stops it; its speed carries into a flick the same way.
      boost = glide ? glideV : 0;
      stopGlide();
      scrolling = false;
      const t = e.touches[0];
      if (e.touches.length !== 1 || !t) {
        lastY = null;
        return;
      }
      startY = lastY = t.clientY;
      lastT = performance.now();
      carry = 0;
      velocity = 0;
    };
    const onTouchMove = (e: TouchEvent) => {
      const t = e.touches[0];
      if (lastY === null || !t || e.touches.length !== 1) return;
      if (!scrolling && Math.abs(startY - t.clientY) < TAP_SLOP_PX) return;
      if (!scrolling) {
        // Reading, not typing: put the keyboards away, as a phone does when a list is dragged.
        kRef.current?.term.blur();
        live.current.onGesture?.(live.current.tabId, "scroll");
      }
      scrolling = true;
      e.preventDefault();
      e.stopPropagation();
      const dy = lastY - t.clientY;
      const now = performance.now();
      velocity = 0.8 * (dy / Math.max(1, now - lastT)) + 0.2 * velocity;
      lastY = t.clientY;
      lastT = now;
      advance(dy);
    };
    const onTouchEnd = (e: TouchEvent) => {
      if (scrolling) {
        e.stopPropagation();
        // A finger that stopped before lifting doesn't glide.
        if (performance.now() - lastT < 80 && Math.abs(velocity) > 0.2) {
          let v = Math.sign(boost) === Math.sign(velocity) ? velocity + boost : velocity; // px per ms
          let prev = performance.now();
          const step = (now: number) => {
            const dt = Math.min(48, now - prev);
            prev = now;
            advance(v * dt);
            v *= Math.pow(0.998, dt);
            glideV = v;
            glide = Math.abs(v) > 0.02 ? requestAnimationFrame(step) : 0;
          };
          glide = requestAnimationFrame(step);
        }
      } else if (lastY !== null && e.type === "touchend") {
        live.current.onGesture?.(live.current.tabId, "tap");
      }
      scrolling = false;
      lastY = null;
    };
    host.addEventListener("touchstart", onTouchStart, { passive: true, capture: true });
    host.addEventListener("touchmove", onTouchMove, { passive: false, capture: true });
    host.addEventListener("touchend", onTouchEnd, { capture: true });
    host.addEventListener("touchcancel", onTouchEnd, { capture: true });

    return () => {
      disposed = true;
      cancelAnimationFrame(raf);
      stopGlide();
      window.clearTimeout(titleTimer);
      window.clearTimeout(sendTimer.current);
      ro.disconnect();
      host.removeEventListener("pointerdown", onPointerDown);
      host.removeEventListener("wheel", onWheel, { capture: true });
      host.removeEventListener("touchstart", onTouchStart, { capture: true });
      host.removeEventListener("touchmove", onTouchMove, { capture: true });
      host.removeEventListener("touchend", onTouchEnd, { capture: true });
      host.removeEventListener("touchcancel", onTouchEnd, { capture: true });
      subs.forEach((s) => s.dispose());
      connRef.current?.stop();
      connRef.current = null;
      k?.dispose();
      kRef.current = null;
      hostRef.current = null;
    };
    // Created once; everything it reads changes through refs.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  /* ---- what the props say, applied to the terminal there is (each as it changes) ---- */
  // The device keyboard: suppressed while the kiln keyboard is in use.
  const keyboardSync = React.useCallback(
    (el: HTMLSpanElement | null) => {
      if (el) applyInputMode();
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [deviceKeyboard, applyInputMode],
  );
  // Becoming the view in use: attach now if its turn hasn't come, claim the size, take focus.
  const activeSync = React.useCallback(
    (el: HTMLDivElement | null) => {
      if (el && active) terminalsAttach.shown(tabId);
      if (!el || !active || !kRef.current) return;
      const id = requestAnimationFrame(() => {
        claim(true, true);
        kRef.current?.term.focus();
      });
      return () => cancelAnimationFrame(id);
    },
    [active, claim, tabId],
  );
  // Another text size: lay the view out again.
  const fontSync = React.useCallback(
    (el: HTMLSpanElement | null) => {
      if (!el || !kRef.current) return;
      const id = requestAnimationFrame(layout);
      return () => cancelAnimationFrame(id);
    },
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [fontSize, layout],
  );

  const reconnectFresh = React.useCallback(() => {
    // A fresh session on the same target (the old one ended or stalled starting).
    const k = kRef.current;
    if (k) {
      k.term.reset();
      k.term.clear();
    }
    sessionRef.current = null;
    sessionSize.current = null;
    connRef.current?.stop();
    startConnection();
  }, [startConnection]);

  React.useImperativeHandle(
    ref,
    () => ({
      reconnect: reconnectFresh,
      focus: () => kRef.current?.term.focus(),
      clear: () => kRef.current?.term.clear(),
      copySelection: async () => {
        const s = kRef.current?.term.getSelection();
        return s ? copyText(s) : false;
      },
      paste: async () => {
        const t = await readClipboard();
        if (t === null) return false;
        if (t) {
          kRef.current?.term.scrollToBottom();
          kRef.current?.term.paste(t);
        }
        return true;
      },
      pasteText: (text: string) => {
        kRef.current?.term.scrollToBottom();
        kRef.current?.term.paste(text);
      },
      text: () => {
        const b = kRef.current?.term.buffer.active;
        if (!b) return "";
        const lines: string[] = [];
        for (let i = 0; i < b.length; i++) {
          const line = b.getLine(i);
          if (!line) continue;
          // Wrapped rows join the row before them: one logical line.
          if (line.isWrapped && lines.length) lines[lines.length - 1] += line.translateToString(true);
          else lines.push(line.translateToString(true));
        }
        while (lines.length && !lines[lines.length - 1]?.trim()) lines.pop();
        return lines.join("\n");
      },
      send: (bytes: string) => {
        kRef.current?.term.scrollToBottom();
        sendBytes(bytes);
      },
      appCursor: () => kRef.current?.term.modes.applicationCursorKeysMode ?? false,
    }),
    [sendBytes, reconnectFresh],
  );

  // Hidden views are display:none, which also pauses xterm's rendering for them.
  return (
    <div ref={activeSync} className="term-host relative" data-terminal style={active ? undefined : { display: "none" }} aria-hidden={!active}>
      {notice && active && (
        <div role="status" className="flex items-center justify-between gap-3 border-b border-white/10 bg-[#111215] px-3 py-1.5 font-mono text-[11px] text-[#c9cbd1]">
          <span className="truncate">{notice.text}</span>
          {notice.retryable && (
            <button type="button" onClick={reconnectFresh} className="shrink-0 rounded border border-white/15 px-2 py-0.5 text-[10px] tracking-[0.06em] text-white uppercase hover:bg-white/10">
              Retry
            </button>
          )}
        </div>
      )}
      <div ref={hostEl} className="h-full w-full" />
      <span ref={keyboardSync} hidden />
      <span ref={fontSync} hidden />
    </div>
  );
});

/** Re-renders only when its own props change: callbacks are stable and titles don't flow back in. */
export const TerminalSession = React.memo(TerminalSessionView);
