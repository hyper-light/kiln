import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";

/** Fake browser WebSocket recording outbound frames and allowing tests to drive lifecycle events. */
class FakeWebSocket {
  static OPEN = 1;
  static CONNECTING = 0;
  static CLOSED = 3;
  static all: FakeWebSocket[] = [];
  readyState = FakeWebSocket.CONNECTING;
  binaryType = "blob";
  url: string;
  sent: string[] = [];
  closedWith: number | undefined;
  onopen?: () => void;
  onmessage?: (ev: { data: string | ArrayBuffer }) => void;
  onclose?: (ev: { code: number }) => void;
  onerror?: () => void;

  constructor(url: string) {
    this.url = url;
    FakeWebSocket.all.push(this);
  }

  open() {
    this.readyState = FakeWebSocket.OPEN;
    this.onopen?.();
  }

  send(text: string) {
    this.sent.push(text);
  }

  close(code = 1000) {
    this.closedWith = code;
    this.readyState = FakeWebSocket.CLOSED;
    this.onclose?.({ code });
  }

  drop(code = 1006) {
    this.readyState = FakeWebSocket.CLOSED;
    this.onclose?.({ code });
  }

  frame(v: unknown) {
    this.onmessage?.({ data: JSON.stringify(v) });
  }

  parsed(): unknown[] {
    return this.sent.map((s) => JSON.parse(s));
  }
}

/** Fake browser RTCPeerConnection recording config, offers (including iceRestart), and trickled ICE. */
class FakePeerConnection {
  static all: FakePeerConnection[] = [];
  config: RTCConfiguration;
  iceConnectionState: RTCIceConnectionState = "new";
  connectionState: RTCPeerConnectionState = "new";
  localDescription: { type: "offer"; sdp: string } | null = null;
  remoteDescription: { type: "answer"; sdp: string } | null = null;
  offersCreated: (RTCOfferOptions | undefined)[] = [];
  addedCandidates: RTCIceCandidateInit[] = [];
  closed = false;
  ontrack?: (ev: { track: unknown; receiver: Record<string, unknown> }) => void;
  onicecandidate?: (ev: { candidate: RTCIceCandidate | null }) => void;
  oniceconnectionstatechange?: () => void;
  onconnectionstatechange?: () => void;

  constructor(config: RTCConfiguration = {}) {
    this.config = config;
    FakePeerConnection.all.push(this);
  }

  addTransceiver(_kind: string, _init?: unknown) {
    return {};
  }

  async createOffer(options?: RTCOfferOptions): Promise<{ type: "offer"; sdp: string }> {
    this.offersCreated.push(options);
    const tag = options?.iceRestart ? "restart" : "initial";
    return { type: "offer", sdp: `v=0\r\na=test:${tag}-${this.offersCreated.length}\r\n` };
  }

  async setLocalDescription(desc: { type: "offer"; sdp: string }) {
    this.localDescription = desc;
  }

  async setRemoteDescription(desc: { type: "answer"; sdp: string }) {
    this.remoteDescription = desc;
  }

  async addIceCandidate(cand: RTCIceCandidateInit) {
    this.addedCandidates.push(cand);
  }

  close() {
    this.closed = true;
    this.connectionState = "closed";
    this.iceConnectionState = "closed";
  }

  emitCandidate(candidate: string, sdpMid = "0", sdpMLineIndex = 0) {
    this.onicecandidate?.({ candidate: { candidate, sdpMid, sdpMLineIndex } as RTCIceCandidate });
  }

  emitIceState(state: RTCIceConnectionState) {
    this.iceConnectionState = state;
    this.oniceconnectionstatechange?.();
  }
}

class FakeMediaStream {
  tracks: unknown[] = [];
  addTrack(t: unknown) {
    this.tracks.push(t);
  }
}

// Install peer-cluster location BEFORE importing `peer-base` / `live.tsx` so `PEER_BASE` initializes to it.
class FakeEventSource {
  constructor(_url: string | URL, _init?: EventSourceInit) {}
}
class FakeXHR {
  open() {}
}
const store = new Map<string, string>();
const storage = {
  getItem: (k: string) => store.get(k) ?? null,
  setItem: (k: string, v: string) => void store.set(k, v),
  removeItem: (k: string) => void store.delete(k),
};
Object.assign(globalThis, {
  location: { protocol: "https:", host: "hub.example.test", pathname: "/.kiln-peer/west-2/agents/s1", href: "https://hub.example.test/.kiln-peer/west-2/agents/s1" },
  WebSocket: FakeWebSocket,
  EventSource: FakeEventSource,
  XMLHttpRequest: FakeXHR,
  RTCPeerConnection: FakePeerConnection,
  MediaStream: FakeMediaStream,
  localStorage: storage,
  sessionStorage: storage,
  document: Object.assign(new EventTarget(), { documentElement: { dataset: {} as Record<string, string> } }),
  window: Object.assign(new EventTarget(), {
    isSecureContext: true,
    fetch: async () => new Response(),
    WebSocket: FakeWebSocket,
    EventSource: FakeEventSource,
    RTCPeerConnection: FakePeerConnection,
    VideoDecoder: class {},
    matchMedia: () => ({ matches: false, addEventListener: () => undefined, removeEventListener: () => undefined }),
    setTimeout: (fn: () => void, ms: number) => setTimeout(fn, ms).unref(),
    clearTimeout,
  }),
});

const loader = registerHooks({
  load(url, context, nextLoad) {
    return url.endsWith(".css") ? { format: "module", source: "export {};", shortCircuit: true } : nextLoad(url, context);
  },
});
const { FramePresenter, PartsAssembler, STREAM_RECONNECT_DELAYS_MS, Viewing, iceActionForState, nextReconnectDelay, streamWsUrl } = await import("../src/views/harness/live.tsx");
loader.deregister();

const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 10));

function makeCanvas() {
  const draws: { w: number; h: number }[] = [];
  let clears = 0;
  const ctx2d = {
    drawImage: (_src: unknown, _x: number, _y: number, w: number, h: number) => draws.push({ w, h }),
    clearRect: () => {
      clears++;
    },
  };
  let getContextCalls = 0;
  const canvas = {
    width: 0,
    height: 0,
    getContext: (kind: string) => {
      getContextCalls++;
      return kind === "2d" ? ctx2d : null;
    },
  } as unknown as HTMLCanvasElement;
  return { canvas, draws, clears: () => clears, getContextCalls: () => getContextCalls };
}

test("streamWsUrl honors peer-cluster apiPath prefix, scheme, and URI encoding", () => {
  const httpsUrl = streamWsUrl("sess/1", "abc123", { protocol: "https:", host: "hub.example.test" });
  assert.equal(httpsUrl, "wss://hub.example.test/.kiln-peer/west-2/api/harness/sessions/sess%2F1/streams/abc123/ws");
  const httpUrl = streamWsUrl("s2", "deadbeef", { protocol: "http:", host: "127.0.0.1:7070" });
  assert.equal(httpUrl, "ws://127.0.0.1:7070/.kiln-peer/west-2/api/harness/sessions/s2/streams/deadbeef/ws");
});

test("PartsAssembler reassembles out-of-order frames, evicts entries older than 2s, and caps size at 8", () => {
  const asm = new PartsAssembler();
  // Out-of-order 3-part frame succeeds cleanly.
  assert.equal(asm.push("v", 100, 2, 3, Uint8Array.from([5, 6]), 1000), null);
  assert.equal(asm.push("v", 100, 0, 3, Uint8Array.from([1, 2]), 1005), null);
  assert.equal(asm.size, 1);
  const full = asm.push("v", 100, 1, 3, Uint8Array.from([3, 4]), 1010);
  assert.deepEqual(Array.from(full ?? []), [1, 2, 3, 4, 5, 6]);
  assert.equal(asm.size, 0);

  // Incomplete partial frames never exceed cap of 8.
  for (let i = 0; i < 20; i++) {
    assert.equal(asm.push("v", 1000 + i, 0, 2, Uint8Array.from([i]), 2000 + i), null);
    assert.ok(asm.size <= 8, `size ${asm.size} exceeded cap 8`);
  }
  assert.equal(asm.size, 8);

  // Entries older than 2000ms are evicted on the next push.
  assert.equal(asm.push("v", 9999, 0, 2, Uint8Array.from([9]), 5000), null);
  assert.equal(asm.size, 1, "all stale incomplete frames older than 2s must be evicted");
});

test("nextReconnectDelay enforces bounded exponential backoff and stops on intentional/auth/terminal closes", () => {
  // Exponential backoff schedule for unexpected drops (1006) after connection opened.
  assert.deepEqual(
    STREAM_RECONNECT_DELAYS_MS.map((_, i) => nextReconnectDelay(i, 1006, { everOpened: true })),
    [...STREAM_RECONNECT_DELAYS_MS],
  );
  // Exhausted retry budget stops.
  assert.equal(nextReconnectDelay(STREAM_RECONNECT_DELAYS_MS.length, 1006, { everOpened: true }), null);
  // Intentional unmount, server-ended stream, normal close 1000, and auth/not-found failures stop immediately.
  assert.equal(nextReconnectDelay(0, 1006, { closed: true, everOpened: true }), null);
  assert.equal(nextReconnectDelay(0, 1006, { serverEnded: true, everOpened: true }), null);
  for (const code of [1000, 1002, 1008, 1009, 4401, 4403, 4404]) {
    assert.equal(nextReconnectDelay(0, code, { everOpened: true }), null, `close code ${code} must not reconnect`);
  }
  // Unopened handshake failures (401/403/404 masked as 1006 by browsers) cap tightly at 2 retries.
  assert.equal(nextReconnectDelay(0, 1006, { everOpened: false }), 500);
  assert.equal(nextReconnectDelay(1, 1006, { everOpened: false }), 1000);
  assert.equal(nextReconnectDelay(2, 1006, { everOpened: false }), null);
});

test("iceActionForState drives ICE restart on transient failure and falls back after max restarts", () => {
  assert.equal(iceActionForState("connected", { playing: true, restarts: 1 }), "clear");
  assert.equal(iceActionForState("completed", { playing: true, restarts: 2 }), "clear");
  assert.equal(iceActionForState("disconnected", { playing: true, restarts: 0 }), "schedule-restart");
  assert.equal(iceActionForState("disconnected", { playing: false, restarts: 0 }), "none");
  assert.equal(iceActionForState("failed", { playing: true, restarts: 0 }), "restart-now");
  assert.equal(iceActionForState("failed", { playing: true, restarts: 1 }), "restart-now");
  assert.equal(iceActionForState("failed", { playing: true, restarts: 2 }), "fallback");
  assert.equal(iceActionForState("failed", { playing: false, restarts: 0 }), "fallback");
  assert.equal(iceActionForState("closed", { playing: true, restarts: 0 }), "fallback");
});

await test("Viewing wires iceServers, Trickle ICE, ICE restart with WS fallback, and WS reconnect backoff", async () => {
  FakeWebSocket.all = [];
  FakePeerConnection.all = [];
  const { canvas } = makeCanvas();
  let frameCb: (() => void) | null = null;
  const player = {
    videoWidth: 640,
    videoHeight: 360,
    muted: true,
    srcObject: null as unknown,
    play: async () => undefined,
    addEventListener: () => undefined,
    removeEventListener: () => undefined,
    requestVideoFrameCallback: (cb: () => void) => {
      frameCb = cb;
      return 1;
    },
  } as unknown as HTMLVideoElement;

  const statuses: { s: string; why?: string }[] = [];
  const paths: string[] = [];
  const v = new Viewing(streamWsUrl("s1", "st1"), canvas, player, null, {
    open: () => undefined,
    status: (s, why) => statuses.push({ s, why }),
    event: () => undefined,
    fps: () => undefined,
    path: (p) => paths.push(p),
  });

  const ws1 = FakeWebSocket.all.at(-1)!;
  assert.ok(ws1.url.includes("/.kiln-peer/west-2/api/harness/sessions/s1/streams/st1/ws"));
  ws1.open();
  // Server advertises WebRTC capability + iceServers.
  ws1.frame({ webrtc: { can: true, iceServers: [{ urls: ["stun:stun.example:3478"] }] } });
  await flush();

  const pc = FakePeerConnection.all.at(-1)!;
  assert.deepEqual(pc.config.iceServers, [{ urls: ["stun:stun.example:3478"] }]);
  assert.equal(pc.offersCreated.length, 1);
  assert.deepEqual(ws1.parsed().at(0), { webrtc: { offer: "v=0\r\na=test:initial-1\r\n" } });

  // Client Trickle ICE candidate -> sent over stream WS.
  pc.emitCandidate("candidate:1 1 udp 1 192.168.1.5 5000 typ host", "0", 0);
  assert.deepEqual(ws1.parsed().at(-1), {
    webrtc: { candidate: { candidate: "candidate:1 1 udp 1 192.168.1.5 5000 typ host", sdpMid: "0", sdpMLineIndex: 0 } },
  });

  // Server answer + server trickled candidate -> applied to pc.
  ws1.frame({ webrtc: { answer: "v=0\r\na=answer\r\n" } });
  ws1.frame({ webrtc: { candidate: { candidate: "candidate:2 1 udp 1 10.0.0.1 7072 typ host", sdpMid: "0" } } });
  await flush();
  assert.equal(pc.remoteDescription?.sdp, "v=0\r\na=answer\r\n");
  assert.equal(pc.addedCandidates.length, 1);

  // First video frame renders -> WebRTC becomes active playing path and suppresses WS chunks.
  frameCb?.();
  assert.equal(paths.at(-1), "webrtc");
  assert.deepEqual(ws1.parsed().at(-1), { webrtc: { playing: true } });

  // First two ICE failures replace the RTCPeerConnection cleanly (matching server peer-replacement
  // semantics so DTLS never deadlocks) AND re-send `{ webrtc: { playing: true } }` once media
  // resumes (preventing permanent duplicate RTP + WS streaming).
  pc.emitIceState("failed");
  await flush();
  assert.equal(pc.closed, true, "old PC must be closed on ICE restart");
  assert.equal(FakePeerConnection.all.length, 2, "ICE restart must construct a fresh RTCPeerConnection");
  const pc2 = FakePeerConnection.all.at(-1)!;
  assert.equal(pc2.offersCreated.length, 1);
  ws1.frame({ webrtc: { answer: "v=0\r\na=restart-answer-1\r\n" } });
  await flush();
  assert.equal(pc2.remoteDescription?.sdp, "v=0\r\na=restart-answer-1\r\n");
  frameCb?.();
  assert.deepEqual(ws1.parsed().at(-1), { webrtc: { playing: true } }, "restarted PC must re-send playing:true");

  pc2.emitIceState("failed");
  await flush();
  assert.equal(pc2.closed, true);
  assert.equal(FakePeerConnection.all.length, 3, "second ICE restart must construct a fresh RTCPeerConnection");
  const pc3 = FakePeerConnection.all.at(-1)!;
  ws1.frame({ webrtc: { answer: "v=0\r\na=restart-answer-2\r\n" } });
  await flush();
  frameCb?.();
  assert.deepEqual(ws1.parsed().at(-1), { webrtc: { playing: true } }, "second restarted PC must re-send playing:true");

  // Third failure exhausts ICE restart budget -> clean fallback to WS streaming!
  pc3.emitIceState("failed");
  await flush();
  assert.equal(pc3.closed, true);
  assert.equal(paths.at(-1), "socket");
  assert.deepEqual(ws1.parsed().at(-1), { webrtc: { playing: false, close: true } });

  // Unexpected WS drop schedules auto-reconnect (status -> connecting, NOT ended).
  ws1.drop(1006);
  assert.equal(statuses.at(-1)?.s, "connecting");
  assert.equal(v.closed, false);

  // Wait for first backoff (500ms) and verify a fresh WebSocket opens.
  await new Promise<void>((resolve) => setTimeout(resolve, 600));
  assert.equal(FakeWebSocket.all.length, 2, "auto-reconnect must open a new WebSocket after 500ms backoff");
  const ws2 = FakeWebSocket.all.at(-1)!;
  ws2.open();

  // Server-ended `closed` event preserves its reason and is NOT overwritten when WS subsequently closes.
  const statusCountBefore = statuses.length;
  ws2.frame({ closed: { why: "tab closed" } });
  ws2.drop(1000);
  assert.equal(statuses.length, statusCountBefore, "server-ended close must not overwrite event status");
  assert.equal(v.closed, true);
});

await test("Viewing.close() freezes final video frame asynchronously via freezeAndDispose without clobbering newer owner", async () => {
  FakeWebSocket.all = [];
  FakePeerConnection.all = [];
  const transferred: unknown[] = [];
  const closedBms: unknown[] = [];
  const bitmapCtx = {
    transferFromImageBitmap: (bm: unknown) => transferred.push(bm),
  };
  const canvas = {
    width: 0,
    height: 0,
    getContext: (kind: string) => (kind === "bitmaprenderer" ? bitmapCtx : null),
  } as unknown as HTMLCanvasElement;
  let frameCb: (() => void) | null = null;
  const player = {
    videoWidth: 1280,
    videoHeight: 720,
    muted: true,
    srcObject: null as unknown,
    play: async () => undefined,
    addEventListener: () => undefined,
    removeEventListener: () => undefined,
    requestVideoFrameCallback: (cb: () => void) => {
      frameCb = cb;
      return 1;
    },
  } as unknown as HTMLVideoElement;

  const pendingBitmaps: ((bm: ImageBitmap) => void)[] = [];
  const origIBRC = (globalThis as Record<string, unknown>).ImageBitmapRenderingContext;
  const origCreateIB = (globalThis as Record<string, unknown>).createImageBitmap;
  (globalThis as Record<string, unknown>).ImageBitmapRenderingContext = class {};
  (globalThis as Record<string, unknown>).createImageBitmap = () =>
    new Promise<ImageBitmap>((resolve) => {
      pendingBitmaps.push(resolve);
    });
  try {
    const v1 = new Viewing(streamWsUrl("s1", "st-freeze"), canvas, player, null, {
      open: () => undefined,
      status: () => undefined,
      event: () => undefined,
      fps: () => undefined,
      path: () => undefined,
    });
    const ws = FakeWebSocket.all.at(-1)!;
    ws.open();
    ws.frame({ webrtc: { can: true } });
    await flush();
    ws.frame({ webrtc: { answer: "v=0\r\na=ok\r\n" } });
    await flush();
    frameCb?.();
    assert.equal(transferred.at(-1), null, "canvas cleared while WebRTC plays");

    // Closing v1 freezes the final frame asynchronously via freezeAndDispose (NOT canceled by dispose).
    v1.close();
    assert.equal(pendingBitmaps.length, 1, "Viewing.close() must start async createImageBitmap(player)");
    const bm1 = { id: "final-1", close: () => closedBms.push("final-1") } as unknown as ImageBitmap;
    pendingBitmaps.shift()?.(bm1);
    await flush();
    assert.equal(transferred.at(-1), bm1, "transferFromImageBitmap must still succeed after Viewing.close()");
    assert.equal(canvas.width, 1280);
    assert.equal(canvas.height, 720);

    // If a newer Viewing mounts on the SAME canvas before the old close's bitmap resolves, the old
    // bitmap is closed instead of clobbering the newer Viewing's canvas.
    const v2 = new Viewing(streamWsUrl("s1", "st-freeze-2"), canvas, player, null, {
      open: () => undefined,
      status: () => undefined,
      event: () => undefined,
      fps: () => undefined,
      path: () => undefined,
    });
    const ws2 = FakeWebSocket.all.at(-1)!;
    ws2.open();
    ws2.frame({ webrtc: { can: true } });
    await flush();
    frameCb?.();
    v2.close();
    assert.equal(pendingBitmaps.length, 1);
    // Mount v3 on the same canvas BEFORE v2's freeze bitmap resolves.
    const v3 = new Viewing(streamWsUrl("s1", "st-freeze-3"), canvas, player, null, {
      open: () => undefined,
      status: () => undefined,
      event: () => undefined,
      fps: () => undefined,
      path: () => undefined,
    });
    const bmStale = { id: "stale-2", close: () => closedBms.push("stale-2") } as unknown as ImageBitmap;
    pendingBitmaps.shift()?.(bmStale);
    await flush();
    assert.deepEqual(closedBms, ["stale-2"], "stale freeze bitmap must be closed when a newer Viewing owns the canvas");
    v3.close();
  } finally {
    (globalThis as Record<string, unknown>).ImageBitmapRenderingContext = origIBRC;
    (globalThis as Record<string, unknown>).createImageBitmap = origCreateIB;
  }
});

await test("FramePresenter uses zero-copy ImageBitmapRenderingContext with coalescing and falls back to cached 2D", async () => {
  // 1. Cached 2D fallback path (no ImageBitmapRenderingContext): getContext queried once, not per frame.
  const { canvas: c2d, draws, getContextCalls } = makeCanvas();
  const p2d = new FramePresenter(c2d);
  assert.equal(p2d.mode, "2d");
  let closed = 0;
  const fakeFrame = (w: number, h: number) =>
    ({
      displayWidth: w,
      displayHeight: h,
      close: () => {
        closed++;
      },
    }) as unknown as VideoFrame;
  let drawn = 0;
  p2d.present(fakeFrame(320, 240), () => drawn++);
  p2d.present(fakeFrame(320, 240), () => drawn++);
  assert.equal(drawn, 2);
  assert.equal(closed, 2);
  assert.equal(draws.length, 2);
  assert.equal(getContextCalls(), 1, "2D context must be cached once, not fetched per frame");

  // 2. Zero-copy ImageBitmapRenderingContext path with latest-frame coalescing.
  const transferred: unknown[] = [];
  const bitmapCtx = {
    transferFromImageBitmap: (bm: unknown) => transferred.push(bm),
  };
  const cBmp = {
    width: 0,
    height: 0,
    getContext: (kind: string) => (kind === "bitmaprenderer" ? bitmapCtx : null),
  } as unknown as HTMLCanvasElement;
  let resolveFirst!: (bm: ImageBitmap) => void;
  let bmCalls = 0;
  let bmClosed = 0;
  const origIBRC = (globalThis as Record<string, unknown>).ImageBitmapRenderingContext;
  const origCreateIB = (globalThis as Record<string, unknown>).createImageBitmap;
  (globalThis as Record<string, unknown>).ImageBitmapRenderingContext = class {};
  (globalThis as Record<string, unknown>).createImageBitmap = () => {
    bmCalls++;
    if (bmCalls === 1) {
      return new Promise<ImageBitmap>((r) => {
        resolveFirst = r;
      });
    }
    return Promise.resolve({ id: bmCalls, close: () => bmClosed++ } as unknown as ImageBitmap);
  };
  try {
    const pBmp = new FramePresenter(cBmp);
    assert.equal(pBmp.mode, "bitmaprenderer");
    let bmpDrawn = 0;
    // Frame 1 in flight, Frame 2 stashed, Frame 3 replaces Frame 2 (coalesced & closed immediately!).
    pBmp.present(fakeFrame(640, 480), () => bmpDrawn++);
    pBmp.present(fakeFrame(640, 480), () => bmpDrawn++);
    pBmp.present(fakeFrame(800, 600), () => bmpDrawn++);
    assert.equal(closed, 3, "coalesced Frame 2 must be closed immediately");
    resolveFirst({ id: 1, close: () => bmClosed++ } as unknown as ImageBitmap);
    await flush();
    assert.equal(bmpDrawn, 2, "Frame 1 and coalesced latest Frame 3 presented");
    assert.equal(closed, 5, "all VideoFrames closed cleanly");
    assert.equal(cBmp.width, 800);
    assert.equal(cBmp.height, 600);
    pBmp.clear();
    assert.equal(transferred.at(-1), null, "clear() transfers null bitmap to reveal video underneath");
    assert.equal(bmClosed, 0);
  } finally {
    (globalThis as Record<string, unknown>).ImageBitmapRenderingContext = origIBRC;
    (globalThis as Record<string, unknown>).createImageBitmap = origCreateIB;
  }
});
