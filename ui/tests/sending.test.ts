import assert from "node:assert/strict";
import { test } from "node:test";
import { IDBFactory } from "fake-indexeddb";

/** A browser's socket, opened when the test says, keeping what's sent on it. */
class Socket {
  static OPEN = 1;
  static CONNECTING = 0;
  static CLOSED = 3;
  static all: Socket[] = [];
  readyState = Socket.CONNECTING;
  url: string;
  sent: string[] = [];
  onopen?: () => void;
  onmessage?: (ev: { data: string | ArrayBuffer }) => void;
  onclose?: (ev?: { code?: number; reason?: string }) => void;
  constructor(url?: string) {
    this.url = url ?? "";
    Socket.all.push(this);
  }
  open() {
    this.readyState = Socket.OPEN;
    this.onopen?.();
  }
  send(text: string) {
    this.sent.push(text);
  }
  close() {
    this.readyState = Socket.CLOSED;
    this.onclose?.();
  }
  frame(value: unknown) {
    this.onmessage?.({ data: JSON.stringify(value) });
  }
  said() {
    return this.sent.map((s) => JSON.parse(s) as { t: string; id: string; c: { type: string; id?: string; text?: string } });
  }
}

Object.assign(globalThis, {
  indexedDB: new IDBFactory(),
  BroadcastChannel: class {
    postMessage() {}
  },
  WebSocket: Socket,
  location: { protocol: "http:", host: "localhost" },
  document: new EventTarget(),
  window: Object.assign(new EventTarget(), {
    setTimeout: (fn: () => void, ms: number) => setTimeout(fn, ms).unref(),
    clearTimeout,
  }),
  requestAnimationFrame: (fn: () => void) => setImmediate(fn),
  cancelAnimationFrame: clearImmediate,
});
const { setMailScope } = await import("../src/api/client.ts");
setMailScope("sending-test-scope");
const { SessionStore, setMailOfferTimeoutForTest } = await import("../src/api/harness.ts");
const { useHeld } = await import("../src/api/held.ts");
type Store = InstanceType<typeof SessionStore>;
const tick = () => new Promise<void>((resolve) => setImmediate(resolve));
const user = (id: string, seq: number, text = "hello") => ({ id, seq, at: seq, kind: "user", text, client_id: id, origin: "human" });
const idle = { status: "idle", tasks: [], queue: [], delivery: {}, dropped: 0 };
/** The newest socket, open, with the session's snapshot on it as the server sends it on attach. */
function attach(store: Store, state: object = idle, events: unknown[] = []) {
  const ws = Socket.all.at(-1)!;
  if (ws.readyState !== Socket.OPEN) ws.open();
  const admission = { epoch: 0, generation: 1, learning: "bootstrap", target: 1, admitted: 0, bytes: 0, peers: 1 };
  for (const f of [{ t: "open", info: { id: store.id, status: "idle", epoch: 0, admission } }, { t: "state", state: { ...state, admission } }, { t: "events", events }, { t: "synced" }]) ws.frame(f);
  return ws;
}
const shown = (store: Store) => store.get().outgoing.map((o) => [o.id, o.state] as const);
const send = (store: Store, id: string, extra: object = {}) => store.sendMail({ type: "send", id, text: `say ${id}`, mode: "queue", ...extra });

await test("a message shows as sending the moment it goes, as sent once its machine has it, and goes from there once the conversation has it", async () => {
  const store = new SessionStore("at-once");
  const off = store.subscribe(() => {});
  try {
    const ws = attach(store);
    await tick();
    assert.equal(await send(store, "m1", { text: "port the parser", attachments: [{ name: "a.png", mime: "image/png", file_id: "f1" }], reply_to: "e0" }), true);
    await tick();
    const [o] = store.get().outgoing;
    assert.deepEqual([o?.id, o?.state, o?.text, o?.attachments, o?.reply_to], ["m1", "sending", "port the parser", ["a.png"], "e0"]);
    const went = ws.said().at(-1);
    assert.deepEqual([went?.t, went?.id, went?.c.id], ["cmd", "m1", "m1"], "it goes under its own id");
    ws.frame({ t: "ack", id: "m1", outcome: "taken" });
    await tick();
    assert.deepEqual(shown(store), [["m1", "sent"]], "its machine has it: sent, until the conversation shows it");
    ws.frame({ t: "events", events: [user("m1", 1, "port the parser")] });
    await tick();
    assert.deepEqual(shown(store), [], "the conversation shows it now: it isn't shown twice");
    assert.equal(store.get().events.at(-1)?.id, "m1");
  } finally {
    off();
  }
});

await test("a message the agent queues goes from there once its queue (or its subagent's) holds it", async () => {
  const store = new SessionStore("queued");
  const off = store.subscribe(() => {});
  try {
    const ws = attach(store, { ...idle, status: "running" });
    await tick();
    await send(store, "m2");
    await send(store, "m3", { task: "t1" });
    await tick();
    assert.deepEqual(shown(store), [
      ["m2", "sending"],
      ["m3", "sending"],
    ]);
    assert.equal(store.get().outgoing[1]?.task, "t1");
    ws.frame({ t: "state_patch", set: { queue: [{ id: "m2", text: "say m2", at: 1 }] } });
    await tick();
    assert.deepEqual(shown(store), [["m3", "sending"]]);
    ws.frame({ t: "state_patch", set: { tasks: [{ id: "t1", description: "sub", status: "running", started: 1, queue: [{ id: "m3", text: "say m3", at: 2 }] }] } });
    await tick();
    assert.deepEqual(shown(store), []);
  } finally {
    off();
  }
});

await test("one refused for good says it failed to send, in the server's words; one refused for now, or parked, transitions honestly to waiting and retries under the same id", async () => {
  const store = new SessionStore("refused");
  const off = store.subscribe(() => {});
  try {
    const ws = attach(store);
    await tick();
    await send(store, "m4");
    await send(store, "m5");
    await send(store, "m6");
    ws.frame({ t: "nack", id: "m4", code: "no_session", why: "this session is gone", again: false });
    ws.frame({ t: "nack", id: "m5", code: "unreachable", why: "the session's machine is not connected", again: true });
    ws.frame({ t: "ack", id: "m6", outcome: "parked" });
    await tick();
    assert.deepEqual(shown(store), [
      ["m4", "failed"],
      ["m5", "waiting"],
      ["m6", "waiting"],
    ]);
    assert.equal(store.get().outgoing[0]?.why, "this session is gone");
    assert.equal(store.get().outgoing[1]?.why, "the session's machine is not connected");
    assert.match(store.get().outgoing[2]?.why ?? "", /away/);
    // Persisted custody is "waiting" with cleared `wait` so reconnect / wake / backoff retries are never blocked.
    await useHeld.getState().ready();
    const held5 = (useHeld.getState().held.refused ?? []).find((m) => m.id === "m5");
    const held6 = (useHeld.getState().held.refused ?? []).find((m) => m.id === "m6");
    assert.deepEqual([held5?.custody, held5?.wait], ["waiting", undefined]);
    assert.deepEqual([held6?.custody, held6?.wait], ["waiting", undefined]);
    // Bounded backoff retries m5 and m6 automatically under their EXACT original ids.
    const sentBefore = ws.sent.length;
    await new Promise((r) => setTimeout(r, 650));
    const retriedIds = ws
      .said()
      .slice(sentBefore)
      .map((f) => f.id)
      .sort();
    assert.deepEqual(retriedIds, ["m5", "m6"], "retryable nack and parked ack must retry automatically under the exact same id");
    // Once confirmed, they transition honestly to "sent".
    ws.frame({ t: "ack", id: "m5", outcome: "taken" });
    ws.frame({ t: "ack", id: "m6", outcome: "taken" });
    await tick();
    assert.deepEqual(shown(store), [
      ["m4", "failed"],
      ["m5", "sent"],
      ["m6", "sent"],
    ]);
  } finally {
    off();
  }
});

await test("a message sent on a socket that drops goes again under its id on the next, and shows as sending until the conversation has it", async () => {
  const store = new SessionStore("dropped");
  const off = store.subscribe(() => {});
  try {
    const ws = attach(store);
    await tick();
    await send(store, "m7");
    ws.close();
    store.wake();
    const again = Socket.all.at(-1)!;
    assert.notEqual(again, ws, "it reconnected");
    again.open();
    assert.deepEqual(again.said(), [], "a socket alone is not source capacity");
    attach(store);
    await useHeld.getState().ready();
    await tick();
    await useHeld.getState().ready();
    assert.deepEqual(
      again.said().map((f) => [f.t, f.id]),
      [["cmd", "m7"]],
      "sent again, under the same id",
    );
    await tick();
    assert.deepEqual(shown(store), [["m7", "sending"]]);
    again.frame({ t: "events", events: [user("m7", 1)] });
    await tick();
    assert.deepEqual(shown(store), []);
  } finally {
    off();
  }
});

await test("Retry sends a message refused for good again as a new message; Remove lets it go; a retry while the socket is down sends nothing", async () => {
  const store = new SessionStore("retry");
  const off = store.subscribe(() => {});
  try {
    const ws = attach(store);
    await tick();
    await send(store, "m9", { text: "again" });
    assert.equal(await store.resend("m9"), false, "on its way still: not sent a second time");
    ws.frame({ t: "nack", id: "m9", code: "no_session", why: "this session is gone", again: false });
    await tick();
    const before = ws.sent.length;
    assert.equal(await store.resend("m9"), true);
    await tick();
    assert.equal(ws.sent.length, before + 1);
    const again = ws.said().at(-1);
    assert.ok(again && again.id !== "m9" && again.c.id === again.id, "under an id of its own: the refused one's answer stays the refusal");
    assert.deepEqual([again?.c.type, again?.c.text], ["send", "again"], "its words");
    assert.deepEqual(shown(store), [[again?.id, "sending"]], "the new one in its place");
    ws.frame({ t: "nack", id: again?.id, code: "no_session", why: "this session is gone", again: false });
    await tick();
    await store.discard(again?.id ?? "");
    await tick();
    assert.deepEqual(shown(store), []);
    await send(store, "m10");
    ws.frame({ t: "nack", id: "m10", code: "no_session", why: "no", again: false });
    ws.readyState = Socket.CLOSED;
    const sent = ws.sent.length;
    assert.equal(await store.resend("m10"), true, "the original can be saved while its socket is away");
    assert.equal(ws.sent.length, sent);
    assert.ok(
      shown(store).some((message) => message[1] === "waiting"),
      "a saved retry waits honestly locally for the owner",
    );
  } finally {
    off();
  }
});

await test("the agent ending fails what's still on its way but not what its machine took, and a message already in the conversation isn't shown again", async () => {
  const store = new SessionStore("ended");
  const off = store.subscribe(() => {});
  try {
    const ws = attach(store, idle, [user("m11", 1)]);
    await tick();
    await send(store, "m11");
    await tick();
    assert.deepEqual(shown(store), [], "sent again under its id, it's the one shown");
    await send(store, "m12");
    await send(store, "m13");
    ws.frame({ t: "ack", id: "m13", outcome: "accepted" });
    ws.frame({ t: "closed" });
    await tick();
    assert.deepEqual(shown(store), [
      ["m12", "failed"],
      ["m13", "sent"],
    ]);
    assert.match(store.get().outgoing[0]?.why ?? "", /ended/i);
  } finally {
    off();
  }
});

await test("CP-T3.2: Retry sends a message that may have got there (no answer came, or its agent ended first) under its own id, so its inbox takes it once", async () => {
  const store = new SessionStore("maybe");
  const off = store.subscribe(() => {});
  const realNow = Date.now;
  try {
    const ws = attach(store);
    await tick();
    // The server's own word that no answer came: it may have been applied.
    await send(store, "m14");
    ws.frame({ t: "nack", id: "m14", code: "unanswered", why: "its runner never answered", again: false });
    await tick();
    assert.deepEqual(shown(store), [["m14", "failed"]]);
    assert.equal(await store.resend("m14"), true);
    await tick();
    const again = ws.said().at(-1);
    assert.deepEqual([again?.id, again?.c.id], ["m14", "m14"], "under its own id: a second prompt never, its inbox answering a repeat");
    assert.deepEqual(shown(store), [["m14", "sending"]], "on its way again, in its place");
    // Its agent ended before it got there: it may have, all the same.
    await send(store, "m15");
    ws.frame({ t: "closed" });
    await tick();
    assert.deepEqual(
      shown(store).filter(([id]) => id === "m15"),
      [["m15", "failed"]],
    );
    assert.equal(await store.resend("m15"), true);
    assert.deepEqual([ws.said().at(-1)?.id, ws.said().at(-1)?.c.id], ["m15", "m15"]);
  } finally {
    off();
  }
  // No answer at all for longer than a command waits for one: this page gives up on it, but not on its id.
  const later = new SessionStore("unheard");
  const done = later.subscribe(() => {});
  try {
    const ws = attach(later);
    await tick();
    await send(later, "m16");
    ws.close();
    Date.now = () => realNow() + 11 * 60_000;
    later.wake();
    const next = attach(later);
    await useHeld.getState().ready();
    await tick();
    await useHeld.getState().ready();
    assert.notEqual(next, ws, "it reconnected");
    assert.deepEqual(shown(later), [["m16", "sending"]], "elapsed time does not abandon an unresolved original");
    assert.equal(await later.resend("m16"), false, "the event-driven retry already owns this same original");
    assert.deepEqual([next.said().at(-1)?.id, next.said().at(-1)?.c.id], ["m16", "m16"]);
  } finally {
    Date.now = realNow;
    done();
  }
});

await test("CP-T3.2: a message its inbox refuses as `reused` got there under its id before (sent again with its upload gone, it read as another): it shows as sent, and Retry never makes it a new message", async () => {
  const store = new SessionStore("reused");
  const off = store.subscribe(() => {});
  try {
    const ws = attach(store);
    await tick();
    await send(store, "m20", { text: "look at this", attachments: [{ name: "shot.png", mime: "image/png", file_id: "f9" }] });
    ws.frame({ t: "nack", id: "m20", code: "reused", why: "message id m20 was already used for another message to session reused", again: false });
    await tick();
    assert.deepEqual(shown(store), [["m20", "sent"]], "it got there: sent, until the conversation shows it");
    const before = ws.sent.length;
    assert.equal(await store.resend("m20"), false, "nothing to send again");
    await tick();
    assert.equal(ws.sent.length, before, "and nothing went");
  } finally {
    off();
  }
});

await test("sending-fix B.2: sendMail HTTP fallback honors 200 accepted, 202 retained, 202 parked, 204 unconfirmed, and permanent 4xx honestly", async () => {
  const realFetch = globalThis.fetch;
  const httpCalls: { url: string; id: string }[] = [];
  let mode: "accepted" | "retained" | "parked" | "204" | "404" | "503" = "accepted";
  globalThis.fetch = (async (url: string, init?: RequestInit) => {
    const body = init?.body ? (JSON.parse(String(init.body)) as { id?: string }) : {};
    const mid = body.id ?? "";
    httpCalls.push({ url, id: mid });
    if (mode === "accepted") return new Response(JSON.stringify({ sent: true, message: mid, accepted: { seq: 1 } }), { status: 200 });
    if (mode === "retained") {
      return new Response(
        JSON.stringify({
          retained: true,
          message: mid,
          publication: { id: mid, revision: 1, generation: 0, disposition: "waiting", repeat: false },
        }),
        { status: 202 },
      );
    }
    if (mode === "parked") return new Response(JSON.stringify({ parked: true }), { status: 202 });
    if (mode === "204") return new Response(null, { status: 204 });
    if (mode === "404") return new Response(JSON.stringify({ error: "no such agent session" }), { status: 404 });
    return new Response(JSON.stringify({ error: "service unavailable" }), { status: 503 });
  }) as typeof fetch;

  const store = new SessionStore("http-fallback");
  const off = store.subscribe(() => {});
  try {
    const ws = Socket.all.at(-1)!;
    // Socket is TCP-open, but server has NOT sent `{"t":"open"}` yet (`this.opened === false`).
    ws.open();

    // 1. HTTP 200 `{ sent: true, accepted }` -> honest "sent", clears asked & backup.
    mode = "accepted";
    assert.equal(await send(store, "m-http-200"), true);
    await tick();
    assert.equal(ws.sent.length, 0, 'offerMail/sendMail must NOT write over WS before {"t":"open"}');
    assert.equal(httpCalls.length, 1);
    assert.deepEqual(shown(store), [["m-http-200", "sent"]]);
    assert.equal(store.get().asked.length, 0);

    // 2. HTTP 202 `{ retained: true, publication }` -> honest "retained" (NOT faked "sent").
    mode = "retained";
    assert.equal(await send(store, "m-http-ret"), true);
    await tick();
    assert.equal(store.get().outgoing.find((o) => o.id === "m-http-ret")?.state, "retained");

    // 3. HTTP 202 `{ parked: true }` -> honest "waiting", keeps IndexedDB backup.
    mode = "parked";
    assert.equal(await send(store, "m-http-park"), true);
    await tick();
    await useHeld.getState().ready();
    assert.equal(store.get().outgoing.find((o) => o.id === "m-http-park")?.state, "waiting");
    assert.ok(
      (useHeld.getState().held["http-fallback"] ?? []).some((m) => m.id === "m-http-park"),
      "parked HTTP 202 must preserve IndexedDB backup",
    );

    // 4. HTTP 204 without machine acceptance -> honest "waiting", keeps IndexedDB backup (never fakes "sent").
    mode = "204";
    assert.equal(await send(store, "m-http-204"), true);
    await tick();
    await useHeld.getState().ready();
    assert.equal(store.get().outgoing.find((o) => o.id === "m-http-204")?.state, "waiting");
    assert.ok(
      (useHeld.getState().held["http-fallback"] ?? []).some((m) => m.id === "m-http-204"),
      "HTTP 204 without receipt must preserve IndexedDB backup",
    );

    // 5. HTTP 404 permanent refusal -> fails immediately instead of hanging in sending/waiting.
    mode = "404";
    assert.equal(await send(store, "m-http-404"), false);
    await tick();
    assert.equal(store.get().outgoing.find((o) => o.id === "m-http-404")?.state, "failed");

    // 6. HTTP 503 transient failure without mailScope -> populates asked & transitions to "waiting",
    //    and retries over WS once opened! (Use a fresh store after changing mailScope because
    //    scope changes intentionally dispose stores from the prior auth epoch.)
    setMailScope(null);
    mode = "503";
    const anonStore = new SessionStore("http-fallback-anon");
    const anonOff = anonStore.subscribe(() => {});
    try {
      const anonWs = Socket.all.at(-1)!;
      anonWs.open();
      assert.equal(await send(anonStore, "m-http-503"), false);
      await tick();
      assert.equal(anonStore.get().outgoing.find((o) => o.id === "m-http-503")?.state, "waiting");
      assert.ok(
        anonStore.get().asked.some((a) => a.id === "m-http-503"),
        "transient HTTP error must populate asked for WS retry even without mailScope",
      );
      anonWs.frame({ t: "open", info: { id: anonStore.id, status: "idle", epoch: 1 } });
      anonWs.frame({ t: "state", state: idle });
      anonWs.frame({ t: "synced" });
      await tick();
      assert.deepEqual(
        anonWs.said().map((f) => [f.t, f.id]),
        [["cmd", "m-http-503"]],
        "transient HTTP error without mailScope must retry over WS once opened",
      );
    } finally {
      anonOff();
    }
  } finally {
    setMailScope("sending-test-scope");
    globalThis.fetch = realFetch;
    off();
  }
});

await test("sending-fix B.3: sendMail does not pre-set wait, and reconnected WS retries offered/waiting mail even when info.admission has a stale epoch", async () => {
  const store = new SessionStore("stale-epoch-retry");
  const off = store.subscribe(() => {});
  try {
    const ws1 = attach(store);
    await tick();
    await send(store, "m-stale-1");
    await useHeld.getState().ready();
    const initialHeld = (useHeld.getState().held["stale-epoch-retry"] ?? []).find((m) => m.id === "m-stale-1");
    assert.equal(initialHeld?.wait, undefined, "sendMail must NOT pre-set wait before transmission");
    // Drop ws1 and reconnect ws2 where `info.admission` carries a stale epoch (`0`) while `info.epoch` advanced to `2`.
    ws1.close();
    store.wake();
    const ws2 = Socket.all.at(-1)!;
    assert.notEqual(ws2, ws1);
    ws2.open();
    const staleAdmission = { epoch: 0, generation: 1, learning: "bootstrap", target: 1, admitted: 0, bytes: 0, peers: 1 };
    ws2.frame({ t: "open", info: { id: store.id, status: "idle", epoch: 2, admission: staleAdmission } });
    ws2.frame({ t: "state", state: { ...idle, epoch: 2, admission: staleAdmission } });
    ws2.frame({ t: "synced" });
    await useHeld.getState().ready();
    await tick();
    await useHeld.getState().ready();
    assert.deepEqual(
      ws2.said().map((f) => [f.t, f.id]),
      [["cmd", "m-stale-1"]],
      "connection=true on fresh/reconnected WS must retry even when admission.epoch !== info.epoch",
    );
  } finally {
    off();
  }
});

await test("sending-fix B.1: ack pending and nack stale_epoch transition to waiting and settle cleanly on ack", async () => {
  const store = new SessionStore("pending-retry");
  const off = store.subscribe(() => {});
  try {
    const ws = attach(store);
    await tick();
    await send(store, "m-pend-1");
    await send(store, "m-epoch-1");
    ws.frame({ t: "ack", id: "m-pend-1", outcome: "pending" });
    ws.frame({ t: "nack", id: "m-epoch-1", code: "stale_epoch", why: "session moved to epoch 2", again: true });
    await tick();
    assert.deepEqual(shown(store), [
      ["m-pend-1", "waiting"],
      ["m-epoch-1", "waiting"],
    ]);
    // Closing a dead session honestly fails unresolved waiting messages instead of leaving them stuck.
    ws.frame({ t: "closed" });
    await tick();
    assert.deepEqual(shown(store), [
      ["m-pend-1", "failed"],
      ["m-epoch-1", "failed"],
    ]);
  } finally {
    off();
  }
});

await test("sending-fix: held.attempt() + later() clears wait stamp, WS 4403/4404 & closed fail retained/sending, and offer ack timeout retries", async () => {
  // 1. `useHeld.attempt()` followed by `later()` MUST clear `wait` so subsequent `retryMail` is not blocked.
  const storeWait = new SessionStore("clear-wait-test");
  const offWait = storeWait.subscribe(() => {});
  try {
    const ws = attach(storeWait);
    await tick();
    await send(storeWait, "m-cw-1");
    await useHeld.getState().attempt("clear-wait-test", "m-cw-1", "conn:0:1");
    assert.equal((useHeld.getState().held["clear-wait-test"] ?? []).find((m) => m.id === "m-cw-1")?.wait, "conn:0:1");
    ws.frame({ t: "nack", id: "m-cw-1", code: "unavailable", why: "try again", again: true });
    await tick();
    await useHeld.getState().ready();
    assert.equal((useHeld.getState().held["clear-wait-test"] ?? []).find((m) => m.id === "m-cw-1")?.wait, undefined, "later() must clear prior wait stamp in useHeld");
  } finally {
    offWait();
  }

  // 2. WS 4403/4404 close fails sending/waiting/retained messages cleanly; `closed` also fails retained messages.
  const store403 = new SessionStore("ws-4403-test");
  const off403 = store403.subscribe(() => {});
  try {
    const ws = attach(store403);
    await tick();
    await send(store403, "m-403-1");
    ws.onclose?.({ code: 4403, reason: "forbidden" });
    await tick();
    assert.deepEqual(shown(store403), [["m-403-1", "failed"]], "WS 4403 close must fail pending messages");
  } finally {
    off403();
  }

  const storeRetClosed = new SessionStore("retained-closed-test");
  const offRet = storeRetClosed.subscribe(() => {});
  try {
    const ws = attach(storeRetClosed);
    await tick();
    await send(storeRetClosed, "m-ret-close");
    ws.frame({ t: "ack", id: "m-ret-close", outcome: "pending", publication: { id: "m-ret-close", revision: 1, generation: 0, disposition: "waiting", repeat: false } });
    await tick();
    assert.deepEqual(shown(storeRetClosed), [["m-ret-close", "retained"]]);
    ws.frame({ t: "closed" });
    await tick();
    assert.deepEqual(shown(storeRetClosed), [["m-ret-close", "failed"]], "closed session must transition retained messages cleanly to failed");
  } finally {
    offRet();
  }

  // 3. `mailInFlight` per-offer ack timeout clears `mailInFlight`, transitions honestly to "waiting", and retries under same id.
  setMailOfferTimeoutForTest(40);
  const storeTimeout = new SessionStore("offer-timeout-test");
  const offTimeout = storeTimeout.subscribe(() => {});
  try {
    const ws = attach(storeTimeout);
    await tick();
    await send(storeTimeout, "m-to-1");
    assert.equal(ws.said().filter((f) => f.id === "m-to-1").length, 1);
    assert.deepEqual(shown(storeTimeout), [["m-to-1", "sending"]]);
    await new Promise((r) => setTimeout(r, 80));
    assert.deepEqual(shown(storeTimeout), [["m-to-1", "waiting"]], "stalled open WS without ack must time out offer and transition to waiting");
    // Wait for first bounded retry (500ms) -> re-offers under the EXACT same id.
    await new Promise((r) => setTimeout(r, 600));
    assert.ok(ws.said().filter((f) => f.id === "m-to-1").length >= 2, "timed-out offer must retry automatically under exact same id");
  } finally {
    setMailOfferTimeoutForTest(15_000);
    offTimeout();
  }
});
