import assert from "node:assert/strict";
import { test } from "node:test";

class Socket {
  static OPEN = 1;
  static CONNECTING = 0;
  static CLOSED = 3;
  static all: Socket[] = [];
  readyState = Socket.CONNECTING;
  onmessage?: (event: { data: string }) => void;
  onclose?: (event?: { code?: number; reason?: string }) => void;
  constructor(readonly url: string) {
    Socket.all.push(this);
  }
  send() {}
  close(code?: number, reason?: string) {
    this.readyState = Socket.CLOSED;
    this.onclose?.(code === undefined ? undefined : { code, reason });
  }
  frame(value: unknown) {
    this.readyState = Socket.OPEN;
    this.onmessage?.({ data: JSON.stringify(value) });
  }
}

const timers = new Map<number, { fn: () => void; ms: number }>();
let nextTimer = 0;
let fetchImpl: (input: RequestInfo | URL, init?: RequestInit) => Promise<Response> = async () => new Response(JSON.stringify({ authenticated: true }));
const frames: (() => void)[] = [];

Object.assign(globalThis, {
  WebSocket: Socket,
  location: { protocol: "http:", host: "localhost" },
  document: new EventTarget(),
  window: Object.assign(new EventTarget(), {
    fetch: (input: RequestInfo | URL, init?: RequestInit) => fetchImpl(input, init),
    setTimeout: (fn: () => void, ms = 0) => {
      const id = ++nextTimer;
      timers.set(id, { fn, ms });
      return id;
    },
    clearTimeout: (id: number) => timers.delete(id),
  }),
  requestAnimationFrame: (fn: () => void) => {
    frames.push(fn);
    return frames.length;
  },
  cancelAnimationFrame: () => {},
});

const flushFrames = () => {
  for (const fn of frames.splice(0)) fn();
};
const { SessionStore } = await import("../src/api/harness.ts");
const { isAuthed, setAuthed } = await import("../src/api/client.ts");

await test("hard-refresh: initial WS connect timeout settles ready() instead of hanging forever", async () => {
  timers.clear();
  const store = new SessionStore("hang-connect");
  const waiting = store.ready();
  const off = store.subscribe(() => {});
  try {
    const hold = [...timers.entries()].find(([, t]) => t.ms === 5000);
    assert.ok(hold, "connect installs a HOLD_MS initial timeout");
    timers.delete(hold[0]);
    hold[1].fn();
    await waiting;
    flushFrames();
    assert.equal(store.get().ready, true);
    assert.equal(store.get().conn, "reconnecting");
    assert.ok(store.get().error);
  } finally {
    off();
    store.dispose();
  }
});

await test("hard-refresh: promoted speculative SessionStore arms HOLD_MS and settles ready() instead of hanging", async () => {
  timers.clear();
  const store = new SessionStore("hang-promoted");
  const lease = store.prefetch(512 * 1024);
  assert.ok(lease, "prefetch starts a speculative socket");
  assert.equal(
    [...timers.values()].some((t) => t.ms === 5000),
    false,
    "speculation alone does not arm HOLD_MS",
  );
  const waiting = store.ready();
  const off = store.subscribe(() => {});
  try {
    const hold = [...timers.entries()].find(([, t]) => t.ms === 5000);
    assert.ok(hold, "promote() arms HOLD_MS for an in-flight pre-open speculative socket");
    timers.delete(hold[0]);
    hold[1].fn();
    await waiting;
    flushFrames();
    assert.equal(store.get().ready, true);
    assert.equal(store.get().conn, "reconnecting");
    assert.ok(store.get().error);
  } finally {
    off();
    store.dispose();
  }
});

await test("hard-refresh: interrupted history snapshot HOLD_MS timeout settles ready() instead of hanging", async () => {
  timers.clear();
  const store = new SessionStore("hang-history");
  const waiting = store.ready();
  const off = store.subscribe(() => {});
  const ws = Socket.all.at(-1)!;
  try {
    ws.frame({ t: "open", info: { id: store.id, status: "running" }, born: 1, rev: 1 });
    ws.frame({ t: "history", cursor: "1.1", before: 10, has_more: true, oversized: false });
    const hold = [...timers.entries()].find(([, t]) => t.ms === 5000);
    assert.ok(hold, "begin installs a HOLD_MS snapshot timeout");
    timers.delete(hold[0]);
    hold[1].fn();
    await waiting;
    flushFrames();
    assert.equal(store.get().ready, true);
    assert.equal(store.get().conn, "reconnecting");
    assert.match(store.get().error ?? "", /interrupted/i);
  } finally {
    off();
    store.dispose();
  }
});

await test("hard-refresh: pre-open WS close with 401 from /api/me triggers auth redirect; 503 settles ready() with error", async () => {
  setAuthed(true);
  fetchImpl = async () => new Response("unauthorized", { status: 401 });
  const authStore = new SessionStore("unauth-session");
  const authWaiting = authStore.ready();
  const offAuth = authStore.subscribe(() => {});
  try {
    Socket.all.at(-1)!.close(1006);
    await new Promise((r) => setImmediate(r));
    await new Promise((r) => setImmediate(r));
    assert.equal(isAuthed(), false, "401 probe clears auth state to trigger sign-in redirect");
    await authWaiting;
  } finally {
    offAuth();
    authStore.dispose();
  }

  setAuthed(true);
  fetchImpl = async () => new Response("unavailable", { status: 503 });
  const downStore = new SessionStore("down-session");
  const downWaiting = downStore.ready();
  const offDown = downStore.subscribe(() => {});
  try {
    Socket.all.at(-1)!.close(1006);
    await downWaiting;
    flushFrames();
    assert.equal(downStore.get().ready, true);
    assert.equal(downStore.get().conn, "reconnecting");
    assert.match(downStore.get().error ?? "", /503/);
  } finally {
    offDown();
    downStore.dispose();
  }
});

await test("SessionStore.reconnect opens a fresh socket immediately and resets ended state", () => {
  const store = new SessionStore("manual-reconnect");
  const off = store.subscribe(() => {});
  const first = Socket.all.at(-1)!;
  try {
    first.frame({ t: "open", info: { id: store.id, status: "running" } });
    first.frame({ t: "closed" });
    assert.equal(store.get().conn, "gone");
    const before = Socket.all.length;
    store.reconnect();
    flushFrames();
    assert.equal(Socket.all.length, before + 1);
    assert.equal(store.get().conn, "reconnecting");
    assert.equal(store.get().error, null);
  } finally {
    off();
    store.dispose();
  }
});
