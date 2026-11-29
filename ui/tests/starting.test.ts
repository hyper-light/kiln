import assert from "node:assert/strict";
import { test } from "node:test";

class Socket {
  static OPEN = 1;
  static CONNECTING = 0;
  static CLOSED = 3;
  static all: Socket[] = [];
  readyState = Socket.CONNECTING;
  constructor(readonly url = "") {
    Socket.all.push(this);
  }
  send() {}
  close() {}
}

/** What the page asked of the server, and what the server answers next (in order). */
const asked: { method: string; url: string; body: unknown }[] = [];
const answers: (() => Response)[] = [];

Object.assign(globalThis, {
  WebSocket: Socket,
  requestAnimationFrame: (fn: () => void) => setImmediate(fn),
  cancelAnimationFrame: clearImmediate,
  location: { protocol: "http:", host: "localhost", pathname: "/", href: "http://localhost/" },
  document: Object.assign(new EventTarget(), { hidden: false }),
  window: Object.assign(new EventTarget(), {
    setTimeout: (fn: () => void, ms: number) => setTimeout(fn, ms).unref(),
    clearTimeout,
    setInterval: (fn: () => void, ms: number) => setInterval(fn, ms).unref(),
    clearInterval,
  }),
  fetch: async (url: string, init: RequestInit) => {
    asked.push({ method: init.method ?? "GET", url, body: init.body ? JSON.parse(String(init.body)) : undefined });
    const answer = answers.shift();
    return answer ? answer() : new Response("[]", { status: 200 });
  },
});

const { loaded, setData } = await import("../src/lib/resource.ts");
const { sessionStore } = await import("../src/api/harness.ts");
const { startAgents, startAgain, useStarting } = await import("../src/views/harness/starting.ts");
type Info = { id: string; status: string; name: string };

const tick = () => new Promise<void>((resolve) => setImmediate(resolve));
/** The lists of agents the pages read (lib/data.ts, use-agents.ts), as they are now. */
const LISTS = ["harness/sessions", "harness/agents"];
const listed = (key: string) => {
  let now: Info[] = [];
  setData<Info[]>(key, (l) => (now = l));
  return now.map((a) => `${a.id.slice(0, 3)}:${a.status}`);
};
const id = (c: string) => c.repeat(32);
const start = (ids: string[]) => startAgents({ ids, target: "agent:m1", spec: { kind: "claude", prompt: "Fix the tests" }, kindName: "Claude Code", machine: "m1", text: "Fix the tests", files: [] });
/** agents.start's single POST answer carrying confirmed briefs (zero redundant GET /api/harness/sessions/:id). */
const ok = (infos: Partial<Info>[]) => [() => new Response(JSON.stringify({ agents: infos.map((i) => ({ name: "Claude Code", status: "starting", ...i })), parent: null }), { status: 200 })];
const refused = (status: number, error: string) => () => new Response(JSON.stringify({ error }), { status });

const settle = async () => {
  for (let i = 0; i < 5; i++) await tick();
};

for (const key of LISTS) await loaded(key, async () => []);

await test("W21-R15: an agent starts under the id made here, listed starting at once, and done once the server answers (zero redundant session GET)", async () => {
  const before = asked.length;
  answers.push(...ok([{ id: id("a") }]));
  start([id("a")]);
  // Before any answer: its start under way, and it's listed, starting, on every list.
  assert.equal(useStarting.getState().starts[id("a")]?.state, "starting");
  for (const key of LISTS) assert.deepEqual(listed(key), ["aaa:starting"]);
  const ask = asked.at(-1);
  assert.equal(ask?.url, "/api/harness/agents");
  assert.deepEqual((ask?.body as { ids?: string[] }).ids, [id("a")]);
  assert.equal((ask?.body as { on?: string }).on, "agent:m1");
  await settle();
  assert.equal(useStarting.getState().starts[id("a")]?.state, "started");
  for (const key of LISTS) assert.deepEqual(listed(key), ["aaa:starting"]);
  assert.equal(asked.length, before + 1, "POST /api/harness/agents already returned confirmed brief: zero redundant GET /api/harness/sessions/:id");
});

/** The server's answer to a lookup of one agent: there (as it lists it), or not. */
const there = (i: string) => () => new Response(JSON.stringify({ id: i, name: "Claude Code", status: "running" }), { status: 200 });
const none = () => new Response(JSON.stringify({ error: "no such agent session" }), { status: 404 });

await test("W21-R15: a start that's refused says why and leaves the lists; asked again, a 409 is a start only if the server has the agent", async () => {
  answers.push(refused(400, "machine m1 is not connected"), none);
  start([id("b")]);
  await settle();
  const failed = useStarting.getState().starts[id("b")];
  assert.equal(failed?.state, "failed");
  assert.equal(failed?.why, "machine m1 is not connected");
  for (const key of LISTS) assert.ok(!listed(key).includes("bbb:starting"));
  // Try again: listed again at once, under the same id; refused as there already, and it is: started.
  answers.push(refused(409, `an agent ${id("b")} is there already, or starting`), there(id("b")));
  startAgain(id("b"));
  assert.equal(useStarting.getState().starts[id("b")]?.state, "starting");
  for (const key of LISTS) assert.ok(listed(key).includes("bbb:starting"));
  assert.deepEqual((asked.at(-1)?.body as { ids?: string[] }).ids, [id("b")]);
  await settle();
  assert.equal(useStarting.getState().starts[id("b")]?.state, "started");
  assert.equal(asked.at(-1)?.url, `/api/harness/sessions/${id("b")}`, "the server was asked whether it's there");
  // A 409 for anything else (its workspace can't be there): not there, so a failure that says why.
  answers.push(refused(409, "an agent can't have a workspace of its own there: m1 hasn't said yet"), none);
  start([id("c")]);
  await settle();
  assert.equal(useStarting.getState().starts[id("c")]?.state, "failed");
  assert.match(useStarting.getState().starts[id("c")]?.why ?? "", /workspace of its own/);
});

await test("W21-R15: of several, those that started before another couldn't are listed; Try again asks only for the rest", async () => {
  answers.push(refused(400, "m1 already has 4 agents at work"), there(id("1")), none);
  start([id("1"), id("2")]);
  await settle();
  const partly = useStarting.getState().starts[id("1")];
  assert.equal(partly?.state, "failed");
  assert.deepEqual(
    partly?.started?.map((a) => a.id),
    [id("1")],
  );
  for (const key of LISTS) {
    assert.ok(listed(key).includes("111:running"), listed(key).join(" "));
    assert.ok(!listed(key).some((a) => a.startsWith("222")), listed(key).join(" "));
  }
  answers.push(...ok([{ id: id("2") }]));
  startAgain(id("2"));
  const retry = asked.at(-1);
  assert.equal(retry?.url, "/api/harness/agents");
  assert.deepEqual((retry?.body as { ids?: string[]; count?: number }).ids, [id("2")]);
  assert.equal((retry?.body as { count?: number }).count, 1);
  await settle();
  const all = useStarting.getState().starts[id("2")];
  assert.equal(all?.state, "started");
  assert.deepEqual(all?.started?.map((a) => a.id).sort(), [id("1"), id("2")].sort());
});

await test("W21-R15: from a server that makes its own ids, its agents take the place of those listed under the ids made here", async () => {
  answers.push(...ok([{ id: id("e") }, { id: id("f") }]));
  start([id("d"), id("9")]);
  for (const key of LISTS) assert.ok(listed(key).includes("ddd:starting") && listed(key).includes("999:starting"));
  await settle();
  assert.deepEqual(
    useStarting.getState().starts[id("d")]?.started?.map((a) => a.id),
    [id("e"), id("f")],
  );
  for (const key of LISTS) {
    const now = listed(key);
    assert.ok(!now.includes("ddd:starting") && !now.includes("999:starting"), now.join(" "));
    assert.ok(now.includes("eee:starting") && now.includes("fff:starting"), now.join(" "));
  }
});

await test("W21-R15: what the server's events said of a starting agent stands over the start's own answer, which says less", async () => {
  answers.push(...ok([{ id: id("7") }]));
  start([id("7")]);
  // Its machine's word first, as an event (in place of what was listed here).
  for (const key of LISTS) setData<Info[]>(key, (l) => l.map((a) => (a.id === id("7") ? { ...a, status: "running" } : a)));
  await settle();
  assert.equal(useStarting.getState().starts[id("7")]?.state, "started");
  for (const key of LISTS) assert.ok(listed(key).includes("777:running"), listed(key).join(" "));
});

await test("W21-R15: a held start stays visible with its target and waits for link-up without polling", async () => {
  const slot = id("7");
  const before = asked.length;
  answers.push(() => new Response(JSON.stringify({ agents: [], slots: [{ id: slot, outcome: "held", why: "held at west, delivering to east" }] }), { status: 202 }));
  start([slot]);
  await settle();
  assert.equal(useStarting.getState().starts[slot]?.state, "held");
  assert.match(useStarting.getState().starts[slot]?.why ?? "", /held at west, delivering to east/);
  assert.equal(asked.length, before + 1);
});

await test("W21-R15: retrying explicit per-slot results preserves the original complete operation", async () => {
  const ids = [id("8"), id("9")];
  const [one, two] = ids;
  answers.push(
    () =>
      new Response(
        JSON.stringify({
          agents: [{ id: one, name: "Claude Code", status: "running" }],
          slots: [
            { id: one, outcome: "forwarded", why: "started" },
            { id: two, outcome: "refused", why: "destination declined" },
          ],
        }),
        { status: 207 },
      ),
  );
  start(ids);
  await settle();
  assert.equal(useStarting.getState().starts[two]?.state, "failed");
  assert.deepEqual(
    useStarting.getState().starts[two]?.started?.map((info) => info.id),
    [one],
  );
  answers.push(...ok(ids.map((value) => ({ id: value }))));
  startAgain(two);
  const retried = asked.at(-1)?.body as { count?: number; ids?: string[] };
  assert.deepEqual(retried.ids, ids);
  assert.equal(retried.count, ids.length);
  await settle();
});

await test("start-latency: pending POST suppresses premature WS open and connects immediately when POST resolves", async () => {
  const sid = id("p");
  let releasePost!: (res: Response) => void;
  const postPromise = new Promise<Response>((resolve) => {
    releasePost = resolve;
  });
  const realFetch = globalThis.fetch;
  globalThis.fetch = (async (url: string, init?: RequestInit) => {
    asked.push({ method: init?.method ?? "GET", url, body: init?.body ? JSON.parse(String(init.body)) : undefined });
    return postPromise;
  }) as typeof fetch;
  const socketsBefore = Socket.all.length;
  const off = (() => {
    start([sid]);
    // Page opens immediately while POST /api/harness/agents is still in flight.
    return sessionStore(sid).subscribe(() => {});
  })();
  try {
    await settle();
    assert.equal(Socket.all.length, socketsBefore, "WS must NOT open prematurely before POST registers the session");
    releasePost(new Response(JSON.stringify({ agents: [{ id: sid, name: "Claude Code", status: "starting" }], parent: null }), { status: 200 }));
    await settle();
    assert.equal(Socket.all.length, socketsBefore + 1, "WS must connect immediately (0ms delay) once POST resolves");
    assert.ok(Socket.all.at(-1)?.url.includes(sid));
  } finally {
    globalThis.fetch = realFetch;
    off();
  }
});

await test("start-latency: failed pending POST settles subscribed SessionStore ready() instead of stranding Suspense", async () => {
  const sid = id("fail");
  let releasePost!: (res: Response) => void;
  const postPromise = new Promise<Response>((resolve) => {
    releasePost = resolve;
  });
  const realFetch = globalThis.fetch;
  globalThis.fetch = (async (url: string, init?: RequestInit) => {
    asked.push({ method: init?.method ?? "GET", url, body: init?.body ? JSON.parse(String(init.body)) : undefined });
    if (init?.method === "POST") return postPromise;
    return new Response(JSON.stringify({ error: "not found" }), { status: 404 });
  }) as typeof fetch;
  const store = sessionStore(sid);
  const off = (() => {
    start([sid]);
    return store.subscribe(() => {});
  })();
  try {
    let settled = false;
    const readyP = store.ready().then(() => {
      settled = true;
    });
    await settle();
    assert.equal(settled, false, "ready() waits while POST is in flight");
    releasePost(new Response(JSON.stringify({ error: "runner unavailable" }), { status: 409 }));
    await readyP;
    assert.equal(settled, true, "clearStartPending(ids, false) must settle subscribed store ready()");
    assert.equal(store.get().conn, "gone");
  } finally {
    globalThis.fetch = realFetch;
    off();
  }
});
