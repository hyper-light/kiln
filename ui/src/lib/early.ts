/**
 * One read of a URL at a time, and the first reads asked before the code is in.
 *
 * A page's first reads used to wait for every file of its code, then for `/api/me`, and only then
 * go out: on a phone each wait is many round trips (Mission control's time to interactive). The
 * document now asks them itself as it's parsed (lib/early-script.ts, in routes/__root.tsx's head), and
 * the app's own fetches of the same URL take that answer: those of its first render, in the page's
 * first seconds, and not after the app has changed anything. And two parts of a page reading the same URL at once (the
 * agents for the composer and for the machines' names) share one request.
 */

/** An early answer is taken only this soon after the page opened (ms): later, it's read afresh (60s so slow 3G never discards completed early reads). */
const EARLY_MS = 60_000;
/** Taken, it's there for the other reads of the same render this long (ms). */
const SHARED_MS = 1_000;
/** HTTP statuses that cannot carry a response body under the Fetch spec. */
const NULL_BODY_STATUS = new Set([101, 204, 205, 304]);

declare global {
  interface Window {
    __kilnEarly?: Record<string, Promise<Response>>;
  }
}

interface BufferedResponse {
  bytes: ArrayBuffer;
  status: number;
  statusText: string;
  headers: Headers;
}

interface EarlyEntry {
  raw: Promise<Response>;
  /** Populated when shared across readers so the original stream is drained once instead of leaving a teed `Response.clone()` pinned. */
  buffered: Promise<BufferedResponse> | null;
  consumed: boolean;
}

interface SharedRead {
  controller: AbortController;
  raw: Promise<Response>;
  /** Populated only when >1 reader shares an in-flight request; a sole reader receives `raw` directly without cloning. */
  buffered: Promise<BufferedResponse> | null;
  readers: number;
  active: number;
}

function materialize(promise: Promise<Response>): Promise<BufferedResponse> {
  const buffered = promise.then(async (res) => ({
    bytes: await res.arrayBuffer(),
    status: res.status,
    statusText: res.statusText,
    headers: new Headers(res.headers),
  }));
  // Prevent unhandled rejection noise when all readers abort or ignore a failed shared read.
  buffered.catch(() => {});
  return buffered;
}

function fromBuffered(b: BufferedResponse): Response {
  const body = NULL_BODY_STATUS.has(b.status) ? null : b.bytes.slice(0);
  return new Response(body, { status: b.status, statusText: b.statusText, headers: new Headers(b.headers) });
}

function discardEarly(entries: Map<string, EarlyEntry>) {
  for (const entry of entries.values()) {
    if (!entry.consumed) {
      entry.consumed = true;
      void entry.raw.then((r) => r.body?.cancel()).catch(() => {});
    }
  }
  entries.clear();
}

/** A plain read: GET of a same-origin `/api/…` path, with nothing but credentials and a signal. */
function plainRead(input: RequestInfo | URL, init?: RequestInit): string | null {
  if (typeof input !== "string" || !input.startsWith("/api/")) return null;
  if (!init) return input;
  for (const k of Object.keys(init) as (keyof RequestInit)[]) {
    const v = init[k];
    if (v === undefined) continue;
    if (k === "method" && String(v).toUpperCase() === "GET") continue;
    if (k === "credentials" && v === "same-origin") continue;
    if (k === "signal") continue;
    return null;
  }
  return input;
}

/** Respects `signal` while awaiting a promise. */
function withSignal<T>(promise: Promise<T>, signal: AbortSignal | null | undefined, onAbort?: () => void): Promise<T> {
  if (!signal) return promise;
  if (signal.aborted) {
    onAbort?.();
    return Promise.reject(signal.reason);
  }
  return new Promise<T>((resolve, reject) => {
    const abort = () => {
      onAbort?.();
      reject(signal.reason);
    };
    signal.addEventListener("abort", abort, { once: true });
    promise.then(
      (value) => {
        signal.removeEventListener("abort", abort);
        resolve(value);
      },
      (error: unknown) => {
        signal.removeEventListener("abort", abort);
        reject(error);
      },
    );
  });
}

/** What the document asked (lib/early-script.ts), by URL: emptied by the first change the page makes or after `EARLY_MS`. */
let early = new Map<string, EarlyEntry>();
let earlyCleanup: ReturnType<typeof setTimeout> | number | null = null;

function clearEarlyCleanup() {
  if (earlyCleanup !== null && typeof window !== "undefined" && typeof window.clearTimeout === "function") {
    window.clearTimeout(earlyCleanup as number);
  }
  earlyCleanup = null;
}

function deleteEarly(entries: Map<string, EarlyEntry>, url: string) {
  entries.delete(url);
  if (entries === early && early.size === 0) clearEarlyCleanup();
}

/**
 * The document's own answer for `url`, for a caller whose request isn't a plain read and so never
 * passes through this module's fetch: the app's first sign-in check (lib/auth.ts asks with
 * `cache: "no-store"` and a signal of its own). Consumed and deleted once taken so the response
 * stream is never left pinned in memory or re-served stale after sign-in state changes.
 *
 * Not held to `EARLY_MS`: that bound keeps a list read long before the events socket opened from
 * standing as current, and who this is has no such stream to miss. It is what the server said of
 * this document's own request, and a session that ended since is found by the next request's 401
 * (api/client.ts), as one that ends a minute into a page is.
 */
export function earlyAnswer(url: string): Promise<Response> | null {
  const entry = early.get(url);
  if (!entry) return null;
  deleteEarly(early, url);
  if (entry.buffered) return entry.buffered.then(fromBuffered);
  entry.consumed = true;
  return entry.raw;
}

/** Puts this module's fetch in front of the page's (after lib/peer-base.ts's, which it calls): client.tsx imports this second, before anything reads. */
function install() {
  const fetchHere = window.fetch.bind(window);
  clearEarlyCleanup();
  early = new Map(Object.entries(window.__kilnEarly ?? {}).map(([url, raw]) => [url, { raw, buffered: null, consumed: false }]));
  delete window.__kilnEarly;
  if (early.size > 0) {
    const initial = early;
    earlyCleanup = window.setTimeout(() => {
      if (initial === early) earlyCleanup = null;
      discardEarly(initial);
    }, EARLY_MS);
  }
  const taken = new Set<string>();
  const reading = new Map<string, SharedRead>();
  window.fetch = (input: RequestInfo | URL, init?: RequestInit) => {
    const url = plainRead(input, init);
    if (url === null) {
      // A change: what was asked before it may be out of date now; cancel any unread early streams.
      if ((init?.method ?? "GET").toUpperCase() !== "GET") {
        clearEarlyCleanup();
        discardEarly(early);
        early = new Map();
      }
      return fetchHere(input, init);
    }
    const signal = init?.signal;
    if (signal?.aborted) return Promise.reject(signal.reason);

    const asked = early.get(url);
    if (asked && performance.now() < EARLY_MS) {
      if (url === "/api/me") {
        deleteEarly(early, url);
        if (asked.buffered) return withSignal(asked.buffered.then(fromBuffered), signal);
        asked.consumed = true;
        return withSignal(asked.raw, signal, () => {
          void asked.raw.then((r) => r.body?.cancel()).catch(() => {});
        });
      }
      if (!taken.has(url)) {
        // The page's first render asks from several places at once (the composer's machines and
        // their names both read the agents): materialize once so the underlying stream closes cleanly
        // without leaving an unread `Response.clone()` branch pinned, then drop after SHARED_MS.
        taken.add(url);
        const from = early;
        window.setTimeout(() => deleteEarly(from, url), SHARED_MS);
      }
      asked.consumed = true;
      asked.buffered ??= materialize(asked.raw);
      return withSignal(asked.buffered.then(fromBuffered), signal);
    }

    let entry = reading.get(url);
    if (!entry) {
      const controller = new AbortController();
      const raw = fetchHere(url, { credentials: "same-origin", signal: controller.signal });
      const created: SharedRead = { controller, raw, buffered: null, readers: 1, active: 1 };
      entry = created;
      reading.set(url, created);
      const done = () => {
        if (reading.get(url) === created) reading.delete(url);
      };
      raw.then(done, done);
    } else {
      entry.readers += 1;
      entry.active += 1;
      entry.buffered ??= materialize(entry.raw);
    }

    const shared = entry;
    let aborted = false;
    const onReaderAbort = () => {
      if (aborted) return;
      aborted = true;
      shared.active = Math.max(0, shared.active - 1);
      if (shared.active === 0) {
        if (reading.get(url) === shared) reading.delete(url);
        shared.controller.abort(signal?.reason);
      }
    };

    const response = shared.raw.then((res) => {
      if (shared.buffered) return shared.buffered.then(fromBuffered);
      if (aborted || signal?.aborted) {
        shared.controller.abort(signal?.reason);
        void res.body?.cancel(signal?.reason).catch(() => {});
        return Promise.reject(signal?.reason);
      }
      // Sole reader: keep forwarding caller aborts after headers arrive so mid-body cancellation
      // aborts the underlying fetch stream instead of leaking an uncancellable body read.
      if (signal && res.body !== null) {
        const forward = () => {
          shared.controller.abort(signal.reason);
          if (!res.bodyUsed) void res.body?.cancel(signal.reason).catch(() => {});
        };
        signal.addEventListener("abort", forward, { once: true });
      }
      return res;
    });
    return withSignal(response, signal, onReaderAbort);
  };
}

// A window without a fetch of its own has no page to read for (a test's stand-in).
if (typeof window !== "undefined" && typeof window.fetch === "function") install();
