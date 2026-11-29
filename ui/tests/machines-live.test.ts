import assert from "node:assert/strict";
import { test } from "node:test";

const sockets: Socket[] = [];
class Socket {
  static OPEN = 1;
  static CONNECTING = 0;
  static CLOSED = 3;
  readyState = Socket.OPEN;
  onopen: (() => void) | null = null;
  onmessage: ((m: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  constructor(readonly url = "") {
    sockets.push(this);
  }
  send() {}
  close() {}
}

const timers = new Map<number, { fn: () => void; ms: number }>();
let nextTimer = 0;

Object.assign(globalThis, {
  WebSocket: Socket,
  location: { protocol: "http:", host: "localhost", pathname: "/runners", href: "http://localhost/runners" },
  document: Object.assign(new EventTarget(), { hidden: false }),
  window: Object.assign(new EventTarget(), {
    setTimeout: (fn: () => void, ms = 0) => {
      const id = ++nextTimer;
      timers.set(id, { fn, ms });
      return id;
    },
    clearTimeout: (id: number) => {
      timers.delete(id);
    },
    setInterval: () => 0,
    clearInterval: () => {},
  }),
});

const { setAuthed } = await import("../src/api/client.ts");
const { events } = await import("../src/api/events.ts");
const { loaded, resourceData } = await import("../src/lib/resource.ts");
const { agentsRes, bindMachinesLive, bindMetricsHistory, historyRes } = await import("../src/lib/data.ts");
type Agent = import("../src/api/types.ts").Agent;
type HostSample = import("../src/api/types.ts").HostSample;
type LeanAgent = import("../src/api/types.ts").LeanAgent;

const sample = (ts: number, cpuPct: number): HostSample => ({ ts_ms: ts, cpu_pct: cpuPct }) as unknown as HostSample;
const machine = (name: string, s: HostSample): LeanAgent => ({ name, label: name, connected: true, sample: s }) as unknown as LeanAgent;
const wholeMachine = (name: string, s: HostSample): Agent => ({ name, label: name, connected: true, sample: s }) as unknown as Agent;

function emit(ev: unknown) {
  sockets.at(-1)?.onmessage?.({ data: JSON.stringify(ev) });
}

function flushTimers() {
  for (const [id, t] of [...timers.entries()]) {
    timers.delete(id);
    t.fn();
  }
}

await test("bindMachinesLive: an agent event clears any stale pending sample for that machine", async () => {
  timers.clear();
  setAuthed(true);
  events.start();
  await loaded(agentsRes.key, () => Promise.resolve([machine("m1", sample(1, 10)), machine("m2", sample(1, 20))]), agentsRes.opts);
  const off = bindMachinesLive(agentsRes.key, (whole) => whole);
  try {
    // Queue stale samples for both m1 and m2.
    emit({ type: "sample", agent: "m1", sample: sample(2, 50) });
    emit({ type: "sample", agent: "m2", sample: sample(2, 60) });
    assert.equal(timers.size, 1, "batches samples behind one timer");
    // A newer authoritative `agent` event arrives for m1 before the sample batch flushes.
    emit({ type: "agent", agent: wholeMachine("m1", sample(3, 99)) });
    assert.equal(resourceData(agentsRes)?.find((a) => a.name === "m1")?.sample?.cpu_pct, 99);
    // Flush the pending sample timer: m1 must keep 99 (stale 50 dropped), m2 updates to 60.
    flushTimers();
    assert.equal(resourceData(agentsRes)?.find((a) => a.name === "m1")?.sample?.cpu_pct, 99, "stale pending sample must not overwrite newer agent event");
    assert.equal(resourceData(agentsRes)?.find((a) => a.name === "m2")?.sample?.cpu_pct, 60, "unaffected machine still gets its batched sample");
  } finally {
    off();
    events.stop();
  }
});

await test("bindMachinesLive & bindMetricsHistory: sign-out during pending sample timer does not throw or resurrect cleared state", async () => {
  timers.clear();
  setAuthed(true);
  events.start();
  await loaded(agentsRes.key, () => Promise.resolve([machine("m1", sample(1, 10))]), agentsRes.opts);
  await loaded(historyRes.key, () => Promise.resolve({ m1: [sample(1, 10)] }), historyRes.opts);
  const offMachines = bindMachinesLive(agentsRes.key, (whole) => whole);
  const offHistory = bindMetricsHistory();
  try {
    emit({ type: "sample", agent: "m1", sample: sample(2, 75) });
    assert.equal(timers.size, 2, "both subscribers armed sample batch timers");
    // Sign out clears resource entries before timers fire.
    setAuthed(false);
    assert.equal(resourceData(agentsRes), undefined);
    assert.equal(resourceData(historyRes), undefined);
    assert.doesNotThrow(() => flushTimers(), "flushing sample timers after sign-out must not throw TypeError");
    assert.equal(resourceData(agentsRes), undefined, "sign-out state must stay cleared");
    assert.equal(resourceData(historyRes), undefined, "sign-out history must stay cleared");
  } finally {
    offMachines();
    offHistory();
    events.stop();
  }
});

await test("bindMachinesLive & bindMetricsHistory: teardown cancels pending sample timers", async () => {
  timers.clear();
  setAuthed(true);
  events.start();
  await loaded(agentsRes.key, () => Promise.resolve([machine("m1", sample(1, 10))]), agentsRes.opts);
  await loaded(historyRes.key, () => Promise.resolve({ m1: [sample(1, 10)] }), historyRes.opts);
  const offMachines = bindMachinesLive(agentsRes.key, (whole) => whole);
  const offHistory = bindMetricsHistory();
  emit({ type: "sample", agent: "m1", sample: sample(2, 80) });
  assert.equal(timers.size, 2);
  offMachines();
  offHistory();
  assert.equal(timers.size, 0, "unsubscribing cancels all pending sample batch timers");
  events.stop();
});
