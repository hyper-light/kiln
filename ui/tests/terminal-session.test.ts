import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";
import type { TerminalSessionInfo } from "../src/api/types.ts";
import { attachOrder } from "../src/views/terminal/attach-order.ts";
import type { SessionState, SocketLike } from "../src/views/terminal/session.tsx";

const loader = registerHooks({
  load(url, context, nextLoad) {
    if (url.endsWith(".css")) return { format: "module", source: "export {};", shortCircuit: true };
    if (url.includes("/@xterm/")) {
      return {
        format: "module",
        source: "export class Terminal {} export class FitAddon {} export class SearchAddon {} export class Unicode11Addon {} export class WebLinksAddon {} export class WebglAddon {}",
        shortCircuit: true,
      };
    }
    return nextLoad(url, context);
  },
});
const { CONNECT_TIMEOUT_MS, STARTING_TIMEOUT_MS, createTerminalConnection, createWriteBatcher, isEmptyResetReplay, permanentCloseReason } = await import("../src/views/terminal/session.tsx");
loader.deregister();

class FakeSocket implements SocketLike {
  static all: FakeSocket[] = [];
  readyState = 0; // CONNECTING
  binaryType = "blob";
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onclose: ((ev: { code?: number; reason?: string }) => void) | null = null;
  sent: (string | Uint8Array)[] = [];
  closed = false;

  constructor(readonly url: string) {
    FakeSocket.all.push(this);
  }

  send(data: string | Uint8Array) {
    this.sent.push(data);
  }

  open() {
    this.readyState = 1;
  }

  emitText(payload: unknown) {
    this.onmessage?.({ data: JSON.stringify(payload) });
  }

  emitBytes(bytes: Uint8Array) {
    this.onmessage?.({ data: bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) });
  }

  close(code = 1000, reason = "") {
    if (this.closed) return;
    this.closed = true;
    this.readyState = 3;
    this.onclose?.({ code, reason });
  }
}

interface FakeClock {
  setTimer: (fn: () => void, ms: number) => number;
  clearTimer: (id: number) => void;
  scheduleFrame: (cb: () => void) => number;
  cancelFrame: (id: number) => void;
  advance: (ms: number) => void;
  flushFrames: () => void;
  pendingTimers: () => number;
}

function fakeClock(): FakeClock {
  let now = 0;
  let seq = 1;
  const timers = new Map<number, { at: number; fn: () => void }>();
  const frames = new Map<number, () => void>();
  return {
    setTimer(fn, ms) {
      const id = seq++;
      timers.set(id, { at: now + ms, fn });
      return id;
    },
    clearTimer(id) {
      timers.delete(id);
    },
    scheduleFrame(cb) {
      const id = seq++;
      frames.set(id, cb);
      return id;
    },
    cancelFrame(id) {
      frames.delete(id);
    },
    advance(ms) {
      now += ms;
      while (true) {
        let nextId: number | null = null;
        let nextAt = Infinity;
        for (const [id, t] of timers) {
          if (t.at <= now && t.at < nextAt) {
            nextAt = t.at;
            nextId = id;
          }
        }
        if (nextId === null) break;
        const entry = timers.get(nextId);
        timers.delete(nextId);
        entry?.fn();
      }
    },
    flushFrames() {
      const list = [...frames.values()];
      frames.clear();
      for (const cb of list) cb();
    },
    pendingTimers() {
      return timers.size;
    },
  };
}

function sampleInfo(id = "term-1"): TerminalSessionInfo {
  return {
    id,
    target: "agent:box",
    command: null,
    title: "",
    created_at: 1,
    attached: 1,
    cols: 120,
    rows: 40,
    idle_seconds: 0,
    exited: false,
    exit_code: null,
    error: null,
  };
}

test("terminal session connect timeout aborts stalled CONNECTING socket and surfaces reason", () => {
  FakeSocket.all = [];
  const clock = fakeClock();
  const states: SessionState[] = [];
  const order = attachOrder(5000);
  let sid: string | null = null;

  const conn = createTerminalConnection({
    tabId: "t1",
    target: "agent:box",
    getSessionId: () => sid,
    setSessionId: (id) => {
      sid = id;
    },
    getEndpoint: () => undefined,
    isActive: () => true,
    initialSize: () => ({ cols: 120, rows: 40 }),
    onState: (s) => states.push(s),
    onSession: () => {},
    onSize: () => {},
    onClosed: () => {},
    attachOrder: order,
    createSocket: (url) => new FakeSocket(url),
    buildUrl: (p) => `ws://localhost${p}`,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    scheduleFrame: clock.scheduleFrame,
    cancelFrame: clock.cancelFrame,
  });

  assert.equal(FakeSocket.all.length, 1);
  assert.deepEqual(states, [{ kind: "connecting" }]);

  // Advance just short of CONNECT_TIMEOUT_MS (10s): socket still connecting.
  clock.advance(CONNECT_TIMEOUT_MS - 1);
  assert.equal(FakeSocket.all[0]?.closed, false);

  // Cross 10s timeout: stalled socket is aborted and state moves to reconnecting with reason.
  clock.advance(1);
  assert.equal(FakeSocket.all[0]?.closed, true);
  assert.equal(states.at(-1)?.kind, "reconnecting");
  const last = states.at(-1);
  assert.ok(last && last.kind === "reconnecting" && last.reason?.includes("10s"), `unexpected state: ${JSON.stringify(last)}`);

  // After backoff delay, a fresh socket is dialed.
  clock.advance(500);
  assert.equal(FakeSocket.all.length, 2);
  conn.stop();
});

test("terminal session distinguishes starting from open, surfaces 8s runner PTY stall, and opens on first real byte", () => {
  FakeSocket.all = [];
  const clock = fakeClock();
  const states: SessionState[] = [];
  const writes: Uint8Array[] = [];
  let sid: string | null = null;

  const conn = createTerminalConnection({
    tabId: "t-start",
    target: "agent:box",
    getSessionId: () => sid,
    setSessionId: (id) => {
      sid = id;
    },
    getEndpoint: () => undefined,
    isActive: () => true,
    initialSize: () => ({ cols: 120, rows: 40 }),
    onState: (s) => states.push(s),
    onSession: () => {},
    onSize: () => {},
    onClosed: () => {},
    attachOrder: attachOrder(5000),
    createSocket: (url) => new FakeSocket(url),
    buildUrl: (p) => `ws://localhost${p}`,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    scheduleFrame: clock.scheduleFrame,
    cancelFrame: clock.cancelFrame,
  });

  conn.attachTerminal({
    write: (data, onDone) => {
      if (data instanceof Uint8Array) writes.push(data);
      onDone?.();
    },
    reset: () => {},
    focus: () => {},
  });

  const sock = FakeSocket.all[0]!;
  sock.open();
  sock.emitText({ type: "session", session: sampleInfo("s-new"), screen: false });
  assert.equal(sid, "s-new");
  assert.deepEqual(states.at(-1), { kind: "starting" }, "must be starting, not open, before PTY output");

  // Server sends empty 4-byte RESET replay (`\x1b[0m`): still waiting on runner PTY!
  const reset = new Uint8Array([0x1b, 0x5b, 0x30, 0x6d]);
  assert.equal(isEmptyResetReplay(reset), true);
  sock.emitBytes(reset);
  assert.deepEqual(states.at(-1), { kind: "starting" }, "empty RESET replay does not mark PTY open");

  // After STARTING_TIMEOUT_MS (8s) with no runner output, surfaces stalled diagnostic state.
  clock.advance(STARTING_TIMEOUT_MS);
  const stalled = states.at(-1);
  assert.ok(stalled && stalled.kind === "starting" && stalled.stalled === true && stalled.reason?.includes("8s"), `expected stalled starting state: ${JSON.stringify(stalled)}`);

  // First real byte arrives from runner PTY: transitions cleanly to open!
  sock.emitBytes(new TextEncoder().encode("$ "));
  assert.deepEqual(states.at(-1), { kind: "open" });
  clock.flushFrames();
  assert.equal(new TextDecoder().decode(writes.at(-1)), "$ ");
  conn.stop();
});

test("terminal session stops retrying permanently on 4401/4403/4404/1008 refusal codes", () => {
  for (const code of [4401, 4403, 4404, 1008]) {
    assert.ok(permanentCloseReason(code), `code ${code} must be classified as permanent`);
    FakeSocket.all = [];
    const clock = fakeClock();
    const states: SessionState[] = [];
    let sid: string | null = null;

    const conn = createTerminalConnection({
      tabId: `perm-${code}`,
      target: "agent:box",
      getSessionId: () => sid,
      setSessionId: (id) => {
        sid = id;
      },
      getEndpoint: () => undefined,
      isActive: () => true,
      initialSize: () => ({ cols: 120, rows: 40 }),
      onState: (s) => states.push(s),
      onSession: () => {},
      onSize: () => {},
      onClosed: () => {},
      attachOrder: attachOrder(5000),
      createSocket: (url) => new FakeSocket(url),
      buildUrl: (p) => `ws://localhost${p}`,
      setTimer: clock.setTimer,
      clearTimer: clock.clearTimer,
      scheduleFrame: clock.scheduleFrame,
      cancelFrame: clock.cancelFrame,
    });

    FakeSocket.all[0]!.close(code, "");
    const last = states.at(-1);
    assert.ok(last && last.kind === "error", `expected error for ${code}, got ${JSON.stringify(last)}`);
    // Advancing clock far ahead must NOT trigger any reconnect attempts.
    clock.advance(60_000);
    assert.equal(FakeSocket.all.length, 1, `code ${code} must stop reconnect loop`);
    conn.stop();
  }
});

test("terminal session dials WS in parallel with font load and buffers early output until terminal mounts", () => {
  FakeSocket.all = [];
  const clock = fakeClock();
  const states: SessionState[] = [];
  let sid: string | null = null;

  const conn = createTerminalConnection({
    tabId: "parallel",
    target: "local",
    getSessionId: () => sid,
    setSessionId: (id) => {
      sid = id;
    },
    getEndpoint: () => undefined,
    isActive: () => true,
    initialSize: () => ({ cols: 100, rows: 30 }),
    onState: (s) => states.push(s),
    onSession: () => {},
    onSize: () => {},
    onClosed: () => {},
    attachOrder: attachOrder(5000),
    createSocket: (url) => new FakeSocket(url),
    buildUrl: (p) => `ws://localhost${p}`,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    scheduleFrame: clock.scheduleFrame,
    cancelFrame: clock.cancelFrame,
  });

  // WebSocket is ALREADY dialed even though xterm has not mounted yet (ensureFont still loading).
  assert.equal(FakeSocket.all.length, 1);
  const sock = FakeSocket.all[0]!;
  sock.open();
  sock.emitText({ type: "session", session: sampleInfo("s-fast"), screen: false });
  sock.emitBytes(new TextEncoder().encode("\x1b[0mhello "));
  sock.emitBytes(new TextEncoder().encode("world"));
  clock.flushFrames();
  assert.deepEqual(states.at(-1), { kind: "open" });

  // Font finishes and xterm mounts: all buffered bytes flush in exact order.
  const received: string[] = [];
  let focused = false;
  conn.attachTerminal({
    write: (data, onDone) => {
      received.push(typeof data === "string" ? data : new TextDecoder().decode(data));
      onDone?.();
    },
    reset: () => {},
    focus: () => {
      focused = true;
    },
  });

  assert.equal(focused, true);
  assert.equal(received.join(""), "\x1b[0mhello world");
  conn.stop();
});

test("createWriteBatcher coalesces high-rate bursts into one write per frame and flushes at maxBytes", () => {
  const clock = fakeClock();
  const calls: Uint8Array[] = [];
  const batcher = createWriteBatcher((b) => calls.push(b), clock.scheduleFrame, clock.cancelFrame, 16);

  batcher.push(new Uint8Array([1, 2, 3]));
  batcher.push(new Uint8Array([4, 5]));
  batcher.push(new Uint8Array([6, 7, 8]));
  assert.equal(calls.length, 0, "queued until animation frame");
  clock.flushFrames();
  assert.equal(calls.length, 1, "coalesced into single write");
  assert.deepEqual([...calls[0]!], [1, 2, 3, 4, 5, 6, 7, 8]);

  // Crossing maxBytes flushes immediately without waiting for rAF.
  batcher.push(new Uint8Array(10).fill(9));
  batcher.push(new Uint8Array(10).fill(7));
  assert.equal(calls.length, 2, "flushed immediately at maxBytes");
  assert.equal(calls[1]!.length, 20);
});
