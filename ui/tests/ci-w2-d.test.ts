/**
 * Stage 2 UI tests for CI-W2-D:
 * - Bugbash #7: Live WS reactivity on `/runs/$id` (`ciRes` & `graph` subscribe to `run`/`job` events;
 *   Cancel immediately flips to Rerun on `running -> cancelled` without waiting on SQLite polling).
 * - Bugbash #4: Direct manual workflow dispatch & Initialize CI (`POST /api/ci/repos/:repo/init`),
 *   1-click registration spec for discovered local repos, and `/workflows` in main nav.
 * - Bugbash #9: Explicit `run_draft: false` vs `run_draft: true` propagation on `POST /api/ship/pipelines`.
 * - AD-4: Strictly provider-agnostic rendering (cache hit/early cutoff/quarantined badges, artifact
 *   download + authorized delete, normalized pending deployment reviews, per-project federated providers).
 */
import assert from "node:assert/strict";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { registerHooks } from "node:module";
import { join } from "node:path";
import { test } from "node:test";
import * as React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { createMemoryHistory, createRootRoute, createRouter, RouterContextProvider } from "@tanstack/react-router";

class MockSocket {
  static OPEN = 1;
  static CONNECTING = 0;
  static CLOSED = 3;
  static all: MockSocket[] = [];
  readyState = MockSocket.OPEN;
  url: string;
  sent: string[] = [];
  onopen?: () => void;
  onmessage?: (ev: { data: string | ArrayBuffer }) => void;
  onclose?: () => void;
  onerror?: () => void;
  constructor(url?: string) {
    this.url = url ?? "";
    MockSocket.all.push(this);
  }
  send(text: string) {
    this.sent.push(text);
  }
  close() {
    this.readyState = MockSocket.CLOSED;
    this.onclose?.();
  }
}

const storageMap = new Map<string, string>();
const storage = {
  getItem: (k: string) => storageMap.get(k) ?? null,
  setItem: (k: string, v: string) => void storageMap.set(k, v),
  removeItem: (k: string) => void storageMap.delete(k),
};

const win = Object.assign(new EventTarget(), {
  setTimeout: (fn: () => void, ms: number) => setTimeout(fn, ms).unref(),
  clearTimeout,
  setInterval: (fn: () => void, ms: number) => setInterval(fn, ms).unref(),
  clearInterval,
  postMessage: () => {},
  matchMedia: () => ({ matches: false, addEventListener: () => {}, removeEventListener: () => {} }),
});
Object.assign(win, { parent: win, top: win });

Object.assign(globalThis, {
  WebSocket: MockSocket,
  location: { protocol: "http:", host: "localhost", pathname: "/", search: "", hash: "" },
  document: Object.assign(new EventTarget(), { hidden: false, documentElement: { dataset: {} } }),
  window: win,
  localStorage: storage,
  sessionStorage: storage,
});

const loader = registerHooks({
  load(url, context, nextLoad) {
    return url.endsWith(".css") ? { format: "module", source: "export {};", shortCircuit: true } : nextLoad(url, context);
  },
});

const { ci, ciApi, resolveDispatchRef } = await import("../src/api/ci.ts");
const { shipApi } = await import("../src/api/ship.ts");
const { events } = await import("../src/api/events.ts");
const { change, resourceData, watch } = await import("../src/lib/resource.ts");
const { applyCiGraphEvent, applyCiRunEvent, ArtifactsPanel, CacheBadge, cacheBadgeOf, CiRunActions, DeployReview, isCiRunActive, legResourceOpts, pendingEnvsOf, runResourceOpts } =
  await import("../src/views/run-detail/ci.tsx");
const { isPipelineRunnable, pipelineRunAct, PipelineRow } = await import("../src/views/ship/pipelines.tsx");
const { initRootsSummary } = await import("../src/views/ci/workflows.tsx");
const { hasRemoteOrigin, inferredRepoSpec, InitCiForm, registerInitAction } = await import("../src/views/repos/forms.tsx");
const { entriesOf } = await import("../src/views/repos/model.ts");
const { ProvidersView } = await import("../src/views/repos/providers.tsx");
const { NAV } = await import("../src/components/shell/app-shell.tsx");
loader.deregister();

import type { CiGraph, CiRunDetail, CiSecretMeta } from "../src/api/ci.ts";
import type { ShipPipelineRepo, ShipPipelineRow } from "../src/api/ship.ts";
import type { Job, Run, ServerEvent } from "../src/api/types.ts";
import type { Entry } from "../src/views/repos/model.ts";

const emit = (ev: ServerEvent) => (events as unknown as { handlers: Set<(e: ServerEvent) => void> }).handlers.forEach((h) => h(ev));
const tick = () => new Promise<void>((resolve) => setImmediate(resolve));

function makeRun(overrides: Partial<Run> = {}): Run {
  return {
    id: "run-1",
    repo_id: "repo-1",
    repo_name: "acme/web",
    number: 12,
    pipeline: "ci",
    event: "workflow_dispatch",
    branch: "main",
    sha: "0123456789abcdef0123456789abcdef01234567",
    message: "trigger ci",
    author: "ada",
    status: "running",
    created_at: 1_700_000_000,
    started_at: 1_700_000_005,
    finished_at: null,
    error: null,
    concurrency_group: null,
    ...overrides,
  };
}

function makeJob(overrides: Partial<Job> = {}): Job {
  return {
    id: "leg-1",
    run_id: "run-1",
    key: "test",
    display: "test",
    status: "running",
    labels: ["linux"],
    needs: [],
    agent: "runner-1",
    executor: "baremetal",
    attempt: 1,
    queued_at: 1_700_000_001,
    started_at: 1_700_000_005,
    finished_at: null,
    exit_code: null,
    error: null,
    peak_rss: null,
    cpu_seconds: null,
    steps: [],
    ...overrides,
  };
}

function makeCiDetail(overrides: Partial<CiRunDetail> = {}): CiRunDetail {
  return {
    run: {
      id: "run-1",
      number: 12,
      repo: "acme/web",
      workflow: ".kiln/ci.yaml",
      name: "CI",
      run_name: null,
      event: "workflow_dispatch",
      branch: "main",
      sha: "0123456789abcdef0123456789abcdef01234567",
      actor: "ada",
      status: "running",
      conclusion: null,
      trust: "trusted",
      attempt: 1,
      created_at: 1_700_000_000,
      started_at: 1_700_000_005,
      finished_at: null,
      error: null,
    },
    legs: [
      {
        id: "leg-1",
        key: "test",
        name: "Test",
        job: "test",
        matrix: null,
        status: "running",
        conclusion: null,
        runner: "runner-1",
        executor: "baremetal",
        attempt: 1,
        wait_reason: null,
        queued_at: 1_700_000_001,
        started_at: 1_700_000_005,
        finished_at: null,
        error: null,
        needs: [],
        exit_code: null,
        reused_from: null,
      },
    ],
    actions: [],
    ...overrides,
  };
}

function renderWithRouter(el: React.ReactElement): string {
  const rootRoute = createRootRoute({});
  const router = createRouter({ routeTree: rootRoute, history: createMemoryHistory({ initialEntries: ["/"] }) });
  return renderToStaticMarkup(React.createElement(RouterContextProvider, { router }, el));
}

/* ---------------------------- Bugbash #7: Live WS Reactivity ---------------------------- */

await test("bugbash_7 CiRunActions flips immediately from Cancel to Rerun when WS run/job events transition running -> cancelled", async () => {
  const detail = makeCiDetail();
  assert.equal(isCiRunActive(detail), true);

  const runningHtml = renderToStaticMarkup(React.createElement(CiRunActions, { detail, jobs: ["test"], pending: [] }));
  assert.ok(runningHtml.includes("Cancel"), `expected Cancel while running: ${runningHtml}`);
  assert.ok(!runningHtml.includes("Rerun"), `must not show Rerun while running: ${runningHtml}`);

  // Simulate live WS run + job cancellation arriving after 202 Accepted.
  const runEv: ServerEvent = { type: "run", run: makeRun({ status: "cancelled", finished_at: 1_700_000_050 }) };
  const jobEv: ServerEvent = { type: "job", job: makeJob({ status: "cancelled", finished_at: 1_700_000_050, exit_code: 130 }) };

  const afterRun = applyCiRunEvent(detail, runEv, "run-1");
  assert.ok(afterRun);
  const afterJob = applyCiRunEvent(afterRun, jobEv, "run-1");
  assert.ok(afterJob);

  assert.equal(afterJob.run.status, "cancelled");
  assert.equal(afterJob.run.conclusion, "cancelled");
  assert.equal(afterJob.legs[0]?.status, "cancelled");
  assert.equal(afterJob.legs[0]?.conclusion, "cancelled");
  assert.equal(isCiRunActive(afterJob), false);

  const cancelledHtml = renderToStaticMarkup(React.createElement(CiRunActions, { detail: afterJob, jobs: ["test"], pending: [] }));
  assert.ok(cancelledHtml.includes("Rerun"), `expected Rerun after WS cancel: ${cancelledHtml}`);
  assert.ok(cancelledHtml.includes("Failed jobs"), `expected Failed jobs option for cancelled leg: ${cancelledHtml}`);
  assert.ok(!cancelledHtml.includes(">Cancel<"), `Cancel button must disappear after WS cancel: ${cancelledHtml}`);

  // Rerun transitions back to active (`queued`, `finished_at: null`) -> flips cleanly back to Cancel.
  const rerunEv: ServerEvent = { type: "run", run: makeRun({ status: "queued", finished_at: null }) };
  const afterRerun = applyCiRunEvent(afterJob, rerunEv, "run-1");
  assert.ok(afterRerun);
  assert.equal(isCiRunActive(afterRerun), true);
  const rerunHtml = renderToStaticMarkup(React.createElement(CiRunActions, { detail: afterRerun, jobs: ["test"], pending: [] }));
  assert.ok(rerunHtml.includes("Cancel"), `expected Cancel again once rerun starts: ${rerunHtml}`);

  // Unrelated run events do not mutate this run.
  const otherEv: ServerEvent = { type: "run", run: makeRun({ id: "run-other", status: "failed", finished_at: 1_700_000_099 }) };
  assert.equal(applyCiRunEvent(detail, otherEv, "run-1"), detail);
});

await test("bugbash_7 ciRes, graph, and legDetail resources reload on matching WS run/job events, ignore unrelated runs, and patch safely", async () => {
  const initialDetail = makeCiDetail();
  const initialGraph: CiGraph = {
    nodes: [
      {
        job: "test",
        started_at: 1_700_000_005,
        finished_at: null,
        legs: [{ id: "leg-ws-1", key: "test", name: "Test", matrix: null, status: "running", conclusion: null, wait_reason: null, reused: false }],
      },
    ],
    edges: [],
    critical_path: ["test"],
  };

  let ciReads = 0;
  let graphReads = 0;
  let legReads = 0;
  const ciKey = "ci-run/run-ws-1/";
  const graphKey = "ci-run/run-ws-1/graph/";
  const legKey = "ci-leg/leg-ws-1/detail";
  const opts = runResourceOpts("run-ws-1");
  const legOpts = legResourceOpts("leg-ws-1");

  const offCi = watch(
    ciKey,
    async () => {
      ciReads++;
      return { ...initialDetail, run: { ...initialDetail.run, id: "run-ws-1" } };
    },
    opts,
    () => {},
  );
  const offGraph = watch(
    graphKey,
    async () => {
      graphReads++;
      return initialGraph;
    },
    opts,
    () => {},
  );
  const offLeg = watch(
    legKey,
    async () => {
      legReads++;
      return { attempts: [], outputs: {}, steps: [] };
    },
    legOpts,
    () => {},
  );

  try {
    await tick();
    assert.ok(events.topics()?.includes("run"), "subscribes to WS run topic");
    assert.ok(events.topics()?.includes("job"), "subscribes to WS job topic");
    assert.equal(ciReads, 1);
    assert.equal(graphReads, 1);
    assert.equal(legReads, 1);

    // Unrelated run and job events are ignored by `relevant` filters.
    emit({ type: "run", run: makeRun({ id: "run-unrelated", status: "failed", finished_at: 1_700_000_040 }) });
    emit({ type: "job", job: makeJob({ id: "leg-other", run_id: "run-unrelated", status: "failed", finished_at: 1_700_000_040 }) });
    await tick();
    assert.equal(ciReads, 1, "unrelated run event must not reload ciRes");
    assert.equal(graphReads, 1, "unrelated run event must not reload graph");
    assert.equal(legReads, 1, "unrelated job event must not reload legDetail");

    // Partial events with undefined optional fields preserve previous values cleanly.
    const partialRunEv = { type: "run", run: { ...makeRun({ id: "run-1", status: "running" }), started_at: undefined as unknown as number | null } } as ServerEvent;
    const afterPartialRun = applyCiRunEvent(initialDetail, partialRunEv, "run-1");
    assert.equal(afterPartialRun?.run.started_at, 1_700_000_005);
    const partialJobEv = {
      type: "job",
      job: { ...makeJob({ id: "leg-ws-1", run_id: "run-ws-1", status: "running" }), started_at: undefined as unknown as number | null, finished_at: undefined as unknown as number | null },
    } as ServerEvent;
    const afterPartialGraph = applyCiGraphEvent(initialGraph, partialJobEv, "run-ws-1");
    assert.equal(afterPartialGraph.nodes[0]?.started_at, 1_700_000_005);
    assert.equal(afterPartialGraph.nodes[0]?.finished_at, null);

    // Matching WS job event patches graph immediately via `change` + `applyCiGraphEvent`.
    const jobDone: ServerEvent = { type: "job", job: makeJob({ id: "leg-ws-1", run_id: "run-ws-1", status: "cancelled", finished_at: 1_700_000_055 }) };
    change<CiGraph>(graphKey, (g) => applyCiGraphEvent(g, jobDone, "run-ws-1"));
    const patchedGraph = resourceData<CiGraph>({ key: graphKey, fetch: async () => initialGraph });
    assert.equal(patchedGraph?.nodes[0]?.legs[0]?.status, "cancelled");
    assert.equal(patchedGraph?.nodes[0]?.legs[0]?.conclusion, "cancelled");
    assert.equal(patchedGraph?.nodes[0]?.finished_at, 1_700_000_055);

    // Emit matching WS run + job events and verify debounced resource reloads increment counts.
    emit({ type: "run", run: makeRun({ id: "run-ws-1", status: "cancelled", finished_at: 1_700_000_055 }) });
    emit(jobDone);
    const deadline = Date.now() + 2_500;
    while (Date.now() < deadline && (ciReads < 2 || graphReads < 2 || legReads < 2)) {
      await new Promise((resolve) => setTimeout(resolve, 15));
    }
    assert.ok(ciReads >= 2, `expected matching run/job WS event to reload ciRes, got ${ciReads}`);
    assert.ok(graphReads >= 2, `expected matching run/job WS event to reload graph, got ${graphReads}`);
    assert.ok(legReads >= 2, `expected matching job WS event to reload legDetail, got ${legReads}`);
  } finally {
    offCi();
    offGraph();
    offLeg();
  }
});

/* ---------------------------- Bugbash #4: Manual Trigger & Initialize CI ---------------------------- */

await test("bugbash_4 ciApi.initRepo, ciApi.dispatch, artifact helpers, and pending API match pinned wire contracts", async () => {
  const calls: { method: string; url: string; body: unknown }[] = [];
  const origFetch = globalThis.fetch;
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    const method = init?.method ?? "GET";
    const body = typeof init?.body === "string" ? JSON.parse(init.body) : undefined;
    calls.push({ method, url, body });
    if (url.endsWith("/init")) {
      return new Response(
        JSON.stringify({
          path: ".kiln/ci.yaml",
          sha: "abcdef1234567",
          branch: "main",
          content: "on: [push]\njobs: {}\n",
          roots: [
            { root: ".", ecosystem: "rust", package_manager: "cargo" },
            { root: "ui", ecosystem: "node", package_manager: "pnpm" },
          ],
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    }
    if (url.endsWith("/dispatch")) {
      if ((body as { provider?: string } | undefined)?.provider === "kiln") {
        return new Response(JSON.stringify({ dispatched: true, run_id: "run-dispatched-1", external_runs: [] }), {
          status: 200,
          headers: { "content-type": "application/json" },
        });
      }
      return new Response(null, { status: 204 });
    }
    if (url.endsWith("/pending")) {
      return new Response(JSON.stringify({ pending: [{ environment: "production", can_approve: true }] }), { status: 200, headers: { "content-type": "application/json" } });
    }
    return new Response(JSON.stringify({ ok: true }), { status: 200, headers: { "content-type": "application/json" } });
  }) as typeof fetch;

  try {
    assert.equal(ciApi, ci);
    const initRes = await ciApi.initRepo("acme/web", { branch: "main", dry: false, force: true, to: "branch" });
    assert.equal(initRes.path, ".kiln/ci.yaml");
    assert.equal(initRes.roots.length, 2);
    assert.equal(initRootsSummary(initRes), "Created .kiln/ci.yaml for rust (cargo), node (pnpm) at ui");

    await ciApi.initRepo("acme/web");
    const dispatched = await ciApi.dispatch("acme/web", { workflow: ".github/workflows/ci.yml", ref: "main", inputs: { env: "staging" }, provider: "kiln" });
    assert.equal(dispatched?.run_id, "run-dispatched-1");
    // RT-Fix-3 P2 #3: omitted or blank ref MUST be omitted from JSON (never injected as "HEAD")
    // so the server defaults to `default_branch` without sending "HEAD" to GitHub Actions.
    const noRefRes = await ciApi.dispatch("acme/web", { workflow: ".kiln/ci.yaml" });
    assert.equal(noRefRes, null);
    const blankRefRes = await ciApi.dispatch("acme/web", { workflow: ".kiln/ci.yaml", ref: "   " });
    assert.equal(blankRefRes, null);
    const pending = await ciApi.pending("run-1");
    assert.deepEqual(pending.pending, [{ environment: "production", can_approve: true }]);
    await ciApi.deleteArtifact("run-1", 42);

    assert.equal(ciApi.artifactDownloadUrl("run-1", 42), "/api/ci/runs/run-1/artifacts/42/download");

    assert.equal(resolveDispatchRef("  release/1.0  ", ["main"], "dev"), "release/1.0");
    assert.equal(resolveDispatchRef("", ["release/*", "main"], "dev"), "main");
    assert.equal(resolveDispatchRef("   ", ["release/*"], "dev"), "dev");
    assert.equal(resolveDispatchRef(undefined, ["release/*"], ""), undefined);
    assert.equal(resolveDispatchRef(null, [], null), undefined);

    // Federated secrets (e.g. GHA) may omit `size` and `created_at`.
    const fedSecret: CiSecretMeta = { name: "NPM_TOKEN", updated_at: 1_700_000_000, last_used_at: null, from: "github-actions" };
    assert.equal(fedSecret.size, undefined);
    assert.equal(fedSecret.created_at, undefined);

    assert.deepEqual(calls[0], { method: "POST", url: "/api/ci/repos/acme%2Fweb/init", body: { branch: "main", dry: false, force: true, to: "branch" } });
    assert.deepEqual(calls[1], { method: "POST", url: "/api/ci/repos/acme%2Fweb/init", body: {} });
    assert.deepEqual(calls[2], {
      method: "POST",
      url: "/api/ci/repos/acme%2Fweb/dispatch",
      body: { workflow: ".github/workflows/ci.yml", ref: "main", inputs: { env: "staging" }, provider: "kiln" },
    });
    assert.deepEqual(calls[3], {
      method: "POST",
      url: "/api/ci/repos/acme%2Fweb/dispatch",
      body: { workflow: ".kiln/ci.yaml" },
    });
    assert.deepEqual(calls[4], {
      method: "POST",
      url: "/api/ci/repos/acme%2Fweb/dispatch",
      body: { workflow: ".kiln/ci.yaml" },
    });
    assert.deepEqual(calls[5], { method: "GET", url: "/api/ci/runs/run-1/pending", body: undefined });
    assert.deepEqual(calls[6], { method: "DELETE", url: "/api/ci/runs/run-1/artifacts/42", body: undefined });
  } finally {
    globalThis.fetch = origFetch;
  }
});

await test("rt_fix_3 local-only discovered repos register with dry preview, InitCiForm renders inline preview, and dispatch surfaces read run_id", () => {
  // `hasRemoteOrigin` mirrors `places.rs::key_of` across remote URLs, SCP origins, and local paths.
  for (const remote of [
    "https://github.com/acme/web.git",
    "http://git.example.com:8080/org/repo",
    "ssh://git@github.com/acme/web.git",
    "git://github.com/acme/web.git",
    "git@github.com:acme/web.git",
    "github.com:acme/web",
  ]) {
    assert.equal(hasRemoteOrigin(remote), true, `expected remote origin: ${remote}`);
  }
  for (const local of [
    null,
    undefined,
    "",
    "   ",
    "/Users/ada/Projects/demo-app",
    "/srv/bare.git",
    "file:///srv/bare.git",
    "file:///data/hosted/acme/app.git",
    "C:\\repos\\demo",
    "C:/repos/demo",
    "ftp://example.com/org/repo.git",
    "https://github.com/",
    "https://github.com/.git",
    "x:foo/bar",
  ]) {
    assert.equal(hasRemoteOrigin(local), false, `expected non-remote origin: ${String(local)}`);
  }

  assert.deepEqual(registerInitAction({ origin: null }), { label: "Register & Preview CI", dry: true });
  assert.deepEqual(registerInitAction({ origin: "   " }), { label: "Register & Preview CI", dry: true });
  assert.deepEqual(registerInitAction({ origin: "file:///srv/bare.git" }), { label: "Register & Preview CI", dry: true });
  assert.deepEqual(registerInitAction({ origin: "C:\\repos\\demo" }), { label: "Register & Preview CI", dry: true });
  assert.deepEqual(registerInitAction({ origin: "https://github.com/acme/web.git" }), { label: "Register & Initialize CI", dry: false });

  // End-to-end `entriesOf` -> `registerInitAction` -> `InitCiForm` after registration:
  // (a) registered local-only upstream repo whose `clone_url` gets copied into `entry.origin` stays `dry: true`
  // (b) `file:///srv/bare.git` and Windows `C:\repos\demo` origins stay `dry: true`
  // (c) kiln-hosted `mode: "native"` repo (`file:///data/hosted/...`) stays `dry: false`
  const localRepo = {
    id: "repo-local-1",
    name: "local/demo-app",
    clone_url: "/Users/ada/Projects/demo-app",
    branches: ["dev"],
    enabled: true,
    poll_seconds: 60,
    created_at: 1_700_000_000,
    last_polled_at: null,
    last_error: null,
    mode: "upstream",
  };
  const fileOriginRepo = {
    ...localRepo,
    id: "repo-file-1",
    name: "local/bare",
    clone_url: "file:///srv/bare.git",
  };
  const winOriginRepo = {
    ...localRepo,
    id: "repo-win-1",
    name: "local/win-demo",
    clone_url: "C:\\repos\\demo",
  };
  const nativeRepo = {
    ...localRepo,
    id: "repo-native-1",
    name: "acme/app",
    clone_url: "file:///data/hosted/acme/app.git",
    branches: ["main"],
    mode: "native",
  };
  const places = {
    machines: [],
    tasks: [],
    repos: [
      {
        key: "here:mac:/Users/ada/Projects/demo-app",
        name: "demo-app",
        origin: null,
        built: localRepo.id,
        synced: null,
        places: [
          { machine: "mac", path: "/Users/ada/Projects/demo-app", kind: "found" as const, git: { branch: "dev", changed: 0, ahead: 0, behind: 0, kiln: false, active: 0 }, copy: null, online: true },
        ],
      },
      {
        key: "here:linux:/srv/bare.git",
        name: "bare",
        origin: "file:///srv/bare.git",
        built: fileOriginRepo.id,
        synced: null,
        places: [],
      },
      {
        key: "here:win:C:\\repos\\demo",
        name: "demo",
        origin: "C:\\repos\\demo",
        built: winOriginRepo.id,
        synced: null,
        places: [],
      },
      {
        key: "kiln:acme/app",
        name: "acme/app",
        origin: "file:///data/hosted/acme/app.git",
        built: nativeRepo.id,
        synced: null,
        places: [],
      },
    ],
  };
  const entries = entriesOf(places, [localRepo, fileOriginRepo, winOriginRepo, nativeRepo], undefined, []);
  const localEntry = entries.find((e) => e.built?.id === localRepo.id);
  const fileEntry = entries.find((e) => e.built?.id === fileOriginRepo.id);
  const winEntry = entries.find((e) => e.built?.id === winOriginRepo.id);
  const nativeEntry = entries.find((e) => e.built?.id === nativeRepo.id);
  assert.ok(localEntry && fileEntry && winEntry && nativeEntry, "entriesOf must produce all four repo entries");
  assert.equal(localEntry.origin, "/Users/ada/Projects/demo-app", "entriesOf copies clone_url into origin post-registration");

  const localAction = registerInitAction(localEntry);
  assert.equal(localAction.dry, true, "registered local-only upstream repo must remain dry: true");
  assert.equal(registerInitAction(fileEntry).dry, true, "file:// origin must remain dry: true");
  assert.equal(registerInitAction(winEntry).dry, true, "Windows filesystem origin must remain dry: true");
  const nativeAction = registerInitAction(nativeEntry);
  assert.equal(nativeAction.dry, false, "kiln-hosted native repo must remain dry: false even with file:// clone_url");

  const preview = {
    path: ".kiln/ci.yaml",
    branch: "dev",
    content: "name: ci\non: [push]\njobs:\n  test:\n    runs-on: [baremetal]\n",
    roots: [{ root: ".", ecosystem: "rust", package_manager: "cargo" }],
  };
  const localHtml = renderWithRouter(
    React.createElement(InitCiForm, {
      repo: localRepo,
      initialPreview: preview,
      localOnly: localAction.dry,
      onCancel: () => {},
      onNotice: () => {},
    }),
  );
  assert.ok(localHtml.includes("Preview") && localHtml.includes(".kiln/ci.yaml") && localHtml.includes("runs-on: [baremetal]"), localHtml);
  assert.ok(localHtml.includes("Local-only repository") && localHtml.includes("Copy YAML") && localHtml.includes("Preview YAML"), localHtml);
  assert.ok(!localHtml.includes(">Initialize CI<"), `registered local-only InitCiForm must hide non-dry Initialize CI button: ${localHtml}`);

  const nativeHtml = renderWithRouter(
    React.createElement(InitCiForm, {
      repo: nativeRepo,
      localOnly: nativeAction.dry,
      onCancel: () => {},
      onNotice: () => {},
    }),
  );
  assert.ok(nativeHtml.includes(">Initialize CI<"), `kiln-hosted native repo must keep Initialize CI button: ${nativeHtml}`);

  // Guard all three dispatch surfaces read `res?.run_id ?? res?.run ?? res?.id`, pipelines describes Shards Agentfile,
  // and workflows.tsx normalizes initial `"HEAD"` ref so placeholder displays instead of literal `"HEAD"`.
  const srcRoot = join(import.meta.dirname, "../src");
  for (const rel of ["views/ship/index.tsx", "views/repos/forms.tsx", "views/ci/workflows.tsx"]) {
    const src = readFileSync(join(srcRoot, rel), "utf8");
    assert.ok(src.includes("res?.run_id ?? res?.run ?? res?.id"), `expected ${rel} to read res?.run_id ?? res?.run ?? res?.id`);
  }
  const workflowsSrc = readFileSync(join(srcRoot, "views/ci/workflows.tsx"), "utf8");
  assert.ok(workflowsSrc.includes('file.ref === "HEAD" ? "" : file.ref'), "workflows.tsx must normalize initial HEAD ref");
  const pipelinesSrc = readFileSync(join(srcRoot, "views/ship/pipelines.tsx"), "utf8");
  assert.ok(pipelinesSrc.includes("booted from the image its Agentfile builds"), "Shards action description must reference Agentfile");
});

await test("bugbash_4 discovered local repos infer valid 1-click registration payloads and /workflows is linked in NAV", () => {
  assert.ok(
    NAV.some((item) => item.to === "/workflows" && item.label === "Workflows"),
    "NAV must link /workflows directly",
  );

  const localOnly: Entry = {
    key: "here:mac:/Users/ada/Projects/demo-app",
    name: "demo-app",
    origin: null,
    built: null,
    synced: null,
    places: [{ machine: "mac", path: "/Users/ada/Projects/demo-app", kind: "found", git: { branch: "dev", changed: 0, ahead: 0, behind: 0, kiln: false, active: 0 }, copy: null, online: true }],
    latest: null,
    tasks: [],
  };
  assert.deepEqual(inferredRepoSpec(localOnly), { name: "local/demo-app", clone_url: "/Users/ada/Projects/demo-app", branches: ["dev"] });

  const sshOrigin: Entry = {
    ...localOnly,
    key: "git@github.com:hyper-light/kiln.git",
    name: "kiln",
    origin: "git@github.com:hyper-light/kiln.git",
  };
  assert.deepEqual(inferredRepoSpec(sshOrigin), { name: "hyper-light/kiln", clone_url: "git@github.com:hyper-light/kiln.git", branches: ["dev"] });

  // Trailing slash before/after .git is stripped cleanly.
  assert.deepEqual(inferredRepoSpec({ ...localOnly, name: "kiln", origin: "https://github.com/hyper-light/kiln.git/" }), {
    name: "hyper-light/kiln",
    clone_url: "https://github.com/hyper-light/kiln.git/",
    branches: ["dev"],
  });
  assert.deepEqual(inferredRepoSpec({ ...localOnly, name: "kiln", origin: "https://github.com/hyper-light/kiln/" }), {
    name: "hyper-light/kiln",
    clone_url: "https://github.com/hyper-light/kiln/",
    branches: ["dev"],
  });

  // `.` and `..` segments are rejected in both origin and name; empty origin + empty places fall back safely.
  assert.deepEqual(inferredRepoSpec({ ...localOnly, name: "my-app", origin: "https://github.com/../secret.git/", places: [] }), {
    name: "local/my-app",
    clone_url: "https://github.com/../secret.git/",
    branches: ["main"],
  });
  assert.deepEqual(inferredRepoSpec({ ...localOnly, name: "..", origin: "   ", places: [] }), {
    name: "local/repo",
    clone_url: undefined,
    branches: ["main"],
  });
  assert.deepEqual(inferredRepoSpec({ ...localOnly, name: "org/.", origin: null, places: [] }), {
    name: "local/repo",
    clone_url: undefined,
    branches: ["main"],
  });
});

await test("bugbash_4 PipelineRow direct Run button is visible via ship.css and restricted to workflows and draft reusable workflows (W29-R14)", () => {
  const repo: ShipPipelineRepo = { repo: "acme/web", say: "3 workflows", needs: 0, access: "none", ref: "main", commit: "abcdef1234567", rows: [] };
  const baseRow: ShipPipelineRow = {
    key: "acme/web:.kiln/ci.yaml",
    kind: "workflow",
    dialect: "kiln",
    name: "CI",
    path: ".kiln/ci.yaml",
    stand: "passing",
    word: "Passing",
    line: "all checks green",
    pips: ["passed", "passed", "passed"],
    who: "ada",
    when: 1_700_000_000,
    ref: "main",
    commit: "abcdef1234567",
    released: null,
    draft: null,
    v: "1",
  };
  const publishedReusable: ShipPipelineRow = { ...baseRow, key: "acme/web:.kiln/shared.yaml", kind: "reusable", name: "Shared", path: ".kiln/shared.yaml" };
  const draftReusable: ShipPipelineRow = {
    ...publishedReusable,
    key: "acme/web:.kiln/shared.yaml:draft-1",
    draft: { id: "draft-1", state: "unpublished", author: "ada", change: null },
  };
  const actionRow: ShipPipelineRow = { ...baseRow, key: "acme/web:actions/build/action.yml", kind: "composite", name: "Build action", path: "actions/build/action.yml" };

  assert.equal(isPipelineRunnable(baseRow), true, "published workflow is directly runnable");
  assert.equal(isPipelineRunnable(publishedReusable), false, "published reusable workflow must not be directly runnable (W29-R14)");
  assert.equal(isPipelineRunnable(draftReusable), true, "draft reusable workflow is directly runnable");
  assert.equal(isPipelineRunnable(actionRow), false, "composite action is not directly runnable");

  const noop = () => {};
  const wfHtml = renderToStaticMarkup(React.createElement(PipelineRow, { repo, row: baseRow, open: false, landed: false, running: false, onRun: noop, onOpen: noop }));
  assert.ok(wfHtml.includes('aria-label="Run workflow CI"') && wfHtml.includes(">Run<"), wfHtml);
  assert.ok(wfHtml.includes('<span class="ship-acts">'), wfHtml);

  const reusableHtml = renderToStaticMarkup(React.createElement(PipelineRow, { repo, row: publishedReusable, open: false, landed: false, running: false, onRun: noop, onOpen: noop }));
  assert.ok(!reusableHtml.includes("Run workflow"), reusableHtml);
  assert.ok(reusableHtml.includes('<span class="ship-acts" aria-hidden="true">'), reusableHtml);

  const draftReusableHtml = renderToStaticMarkup(React.createElement(PipelineRow, { repo, row: draftReusable, open: false, landed: false, running: false, onRun: noop, onOpen: noop }));
  assert.ok(draftReusableHtml.includes('aria-label="Run workflow Shared"') && draftReusableHtml.includes(">Run<"), draftReusableHtml);
  assert.ok(draftReusableHtml.includes('<span class="ship-acts">'), draftReusableHtml);

  // P1 regression guard: ship.css must explicitly override `.dp-row .ship-acts { visibility: hidden; }` for `.ppl-row`.
  const shipCss = readFileSync(join(import.meta.dirname, "../src/views/ship/ship.css"), "utf8");
  const dpIdx = shipCss.indexOf(".dp-row .ship-acts");
  const pplVisibleMatch = /\.ppl-row\s+\.ship-acts\s*\{[^}]*visibility:\s*visible\s*;/m.exec(shipCss);
  const pplHiddenMatch = /\.ppl-row\s+\.ship-acts\[aria-hidden="true"\]\s*\{[^}]*visibility:\s*hidden\s*;/m.exec(shipCss);
  assert.ok(dpIdx >= 0 && pplVisibleMatch && pplVisibleMatch.index > dpIdx, "ship.css must set .ppl-row .ship-acts { visibility: visible; } after .dp-row .ship-acts");
  assert.ok(pplHiddenMatch && pplHiddenMatch.index > pplVisibleMatch.index, 'ship.css must hide .ppl-row .ship-acts[aria-hidden="true"]');
});

/* ---------------------------- Bugbash #9: Explicit run_draft Propagation ---------------------------- */

await test("bugbash_9 pipelineRunAct sends explicit run_draft=false for published workflows and run_draft=true for drafts", async () => {
  const published = pipelineRunAct({ repo: "acme/web", path: ".kiln/ci.yaml", draftId: null, ref: "main", inputs: { target: "linux" } });
  assert.equal(published.verb, "run");
  assert.equal(published.run_draft, false);
  assert.equal(published.draft, undefined);
  assert.equal(published.ref, "main");
  assert.deepEqual(published.inputs, { target: "linux" });

  const draftRun = pipelineRunAct({ repo: "acme/web", path: ".kiln/ci.yaml", draftId: "draft-99", event: "pull_request", ref: "main" });
  assert.equal(draftRun.verb, "run");
  assert.equal(draftRun.run_draft, true);
  assert.equal(draftRun.draft, "draft-99");
  assert.equal(draftRun.event, "pull_request");
  assert.equal(draftRun.ref, undefined);

  const sent: unknown[] = [];
  const origFetch = globalThis.fetch;
  globalThis.fetch = (async (_input: string | URL | Request, init?: RequestInit) => {
    if (typeof init?.body === "string") sent.push(JSON.parse(init.body));
    return new Response(JSON.stringify({ ok: true }), { status: 200, headers: { "content-type": "application/json" } });
  }) as typeof fetch;

  try {
    await shipApi.pipelinesAct(published);
    await shipApi.pipelinesAct(draftRun);
    assert.deepEqual(sent[0], { repo: "acme/web", path: ".kiln/ci.yaml", verb: "run", run_draft: false, inputs: { target: "linux" }, ref: "main" });
    assert.deepEqual(sent[1], { repo: "acme/web", path: ".kiln/ci.yaml", verb: "run", run_draft: true, draft: "draft-99", event: "pull_request" });
  } finally {
    globalThis.fetch = origFetch;
  }
});

/* ---------------------------- AD-4: Strictly Provider-Agnostic Rendering ---------------------------- */

await test("ad4 cache explainability badges, artifact downloads/delete, pending deployment reviews, and per-project providers render provider-agnostically", () => {
  // Cache badges (hit, cutoff, quarantined, miss, none)
  assert.equal(cacheBadgeOf({ cache_hit: true })?.kind, "hit");
  assert.equal(cacheBadgeOf({ early_cutoff: true })?.kind, "cutoff");
  assert.equal(cacheBadgeOf({ cache_status: "quarantined", cache_hit: true })?.kind, "quarantined");
  assert.equal(cacheBadgeOf({ cache_status: "miss" })?.kind, "miss");
  assert.equal(cacheBadgeOf({}), null);

  const cutoffHtml = renderToStaticMarkup(React.createElement(CacheBadge, { meta: { cache_status: "cutoff", cache_reason: "Output digest matched" } }));
  assert.ok(cutoffHtml.includes('data-cache-status="cutoff"') && cutoffHtml.includes("Early cutoff"), cutoffHtml);

  const quarantineHtml = renderToStaticMarkup(React.createElement(CacheBadge, { meta: { quarantined: true } }));
  assert.ok(quarantineHtml.includes('data-cache-status="quarantined"') && quarantineHtml.includes("Quarantined"), quarantineHtml);

  // ArtifactsPanel: download link for active artifact, omitted for expired, delete gated on authorization
  const artifacts = [
    { id: 7, name: "dist.tar.gz", size: 2048, digest: "sha256:abcd", created_at: 1_700_000_000, expires_at: null, leg: "leg-1", expired: false },
    { id: 8, name: "old.log", size: 512, digest: null, created_at: 1_690_000_000, expires_at: 1_695_000_000, leg: "leg-1", expired: true },
  ];
  const canDelHtml = renderToStaticMarkup(React.createElement(ArtifactsPanel, { runId: "run-1", artifacts, canDelete: true }));
  assert.ok(canDelHtml.includes("/api/ci/runs/run-1/artifacts/7/download"), "download link rendered for active artifact");
  assert.ok(!canDelHtml.includes("/api/ci/runs/run-1/artifacts/8/download"), "expired artifact omits download link");
  assert.ok(canDelHtml.includes("Delete"), "delete button visible when authorized");

  const readOnlyHtml = renderToStaticMarkup(React.createElement(ArtifactsPanel, { runId: "run-1", artifacts, canDelete: false }));
  assert.ok(readOnlyHtml.includes("/api/ci/runs/run-1/artifacts/7/download"), "download link remains visible read-only");
  assert.ok(!readOnlyHtml.includes("Delete"), "delete button hidden when unauthorized");

  // Pending deployment review merges wait_reason + normalized /pending without duplicates
  const waitingDetail = makeCiDetail({
    legs: [
      {
        ...makeCiDetail().legs[0]!,
        status: "queued",
        wait_reason: { reason: "approval", environment: "staging", reviewers: ["ada"] },
      },
    ],
  });
  const merged = pendingEnvsOf(waitingDetail, [
    { environment: "staging", can_approve: true },
    { environment: "production", can_approve: true },
  ]);
  assert.deepEqual(
    merged.map((m) => m.environment),
    ["staging", "production"],
  );
  const reviewHtml = renderToStaticMarkup(React.createElement(DeployReview, { detail: waitingDetail, pending: [{ environment: "production", can_approve: true }] }));
  assert.ok(reviewHtml.includes("Approve and deploy") && reviewHtml.includes("Reject") && reviewHtml.includes("production") && reviewHtml.includes("staging"), reviewHtml);

  const lockedReviewHtml = renderToStaticMarkup(React.createElement(DeployReview, { detail: makeCiDetail(), pending: [{ environment: "production", can_approve: false }] }));
  assert.ok(lockedReviewHtml.includes("Waiting on required reviewers") && lockedReviewHtml.includes("disabled"), lockedReviewHtml);

  // Per-project providers view: multi-provider + single-provider copy, zero global per-runner messaging
  const multiHtml = renderWithRouter(
    React.createElement(ProvidersView, {
      repo: "acme/web",
      data: { repo: "acme/web", providers: ["kiln"], available: ["kiln", "github-actions"] },
      picked: null,
      saving: false,
      error: null,
      onPick: () => {},
      onSave: () => {},
    }),
  );
  assert.ok(
    multiHtml.includes("CI providers for this project") && multiHtml.includes("KilnCI") && multiHtml.includes("GitHub Actions") && multiHtml.includes("replicates across cluster peers"),
    multiHtml,
  );
  assert.ok(!/global runner/i.test(multiHtml), "must not contain global runner messaging");

  const singleHtml = renderWithRouter(
    React.createElement(ProvidersView, {
      repo: "acme/web",
      data: { repo: "acme/web", providers: ["kiln"], available: ["kiln"] },
      picked: null,
      saving: false,
      error: null,
      onPick: () => {},
      onSave: () => {},
    }),
  );
  assert.ok(singleHtml.includes("KilnCI") && singleHtml.includes("replicated across cluster peers") && singleHtml.includes("App, PAT, or OAuth"), singleHtml);
});

await test("ad4 CI views contain zero conditional provider === github-actions branching", () => {
  const dirs = ["views/run-detail", "views/ship", "views/ci", "views/repos"];
  const srcRoot = join(import.meta.dirname, "../src");
  const violations: string[] = [];
  const walk = (dir: string): string[] =>
    readdirSync(dir).flatMap((name) => {
      const full = join(dir, name);
      return statSync(full).isDirectory() ? walk(full) : /\.tsx?$/.test(name) ? [full] : [];
    });
  const branchRe = /\bprovider\s*[!=]==?\s*["'`](?:github-actions|gitlab-ci|bitbucket-pipelines)["'`]/;
  for (const rel of dirs) {
    for (const file of walk(join(srcRoot, rel))) {
      const text = readFileSync(file, "utf8");
      if (branchRe.test(text)) violations.push(file.slice(srcRoot.length + 1));
    }
  }
  assert.deepEqual(violations, [], `found forbidden provider-specific UI branching in: ${violations.join(", ")}`);
});
