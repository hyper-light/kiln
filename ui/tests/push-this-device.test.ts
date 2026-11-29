import assert from "node:assert/strict";
import { test } from "node:test";

const { readThisDevice } = await import("../src/api/push.ts");

function installBrowserEnv(getRegistration: () => Promise<{ pushManager: { getSubscription: () => Promise<{ endpoint: string } | null> } } | undefined>) {
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    value: {
      isSecureContext: true,
      PushManager: {},
      Notification: { permission: "granted" },
      matchMedia: () => ({ matches: false }),
    },
  });
  Object.defineProperty(globalThis, "Notification", {
    configurable: true,
    value: { permission: "granted" },
  });
  Object.defineProperty(globalThis, "navigator", {
    configurable: true,
    value: {
      userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)",
      platform: "MacIntel",
      maxTouchPoints: 0,
      serviceWorker: { getRegistration },
    },
  });
}

await test("readThisDevice settles cleanly within timeout when ServiceWorker registration hangs", async () => {
  installBrowserEnv(() => new Promise(() => {}));
  const started = Date.now();
  const result = await readThisDevice(undefined, 25);
  assert.ok(Date.now() - started < 500, "bounded by timeout instead of hanging Mission Control");
  assert.deepEqual(result, { block: null, permission: "granted", endpoint: null });
});

await test("readThisDevice catches ServiceWorker and PushManager errors cleanly", async () => {
  installBrowserEnv(() => Promise.reject(new Error("SW storage blocked")));
  assert.deepEqual(await readThisDevice(undefined, 100), { block: null, permission: "granted", endpoint: null });

  installBrowserEnv(async () => ({
    pushManager: { getSubscription: () => Promise.reject(new Error("PushManager unavailable")) },
  }));
  assert.deepEqual(await readThisDevice(undefined, 100), { block: null, permission: "granted", endpoint: null });

  installBrowserEnv(async () => ({
    pushManager: { getSubscription: async () => ({ endpoint: "https://push.example/sub" }) },
  }));
  assert.deepEqual(await readThisDevice(undefined, 100), { block: null, permission: "granted", endpoint: "https://push.example/sub" });
});
