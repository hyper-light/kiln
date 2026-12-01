import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";
import type { ShipCommit, ShipDetail, ShipJob, ShipPipelineLine, ShipPipelineRow } from "../src/api/ship.ts";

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

const { buildWord, failuresOf, shipGroups } = await import("../src/views/ship/model.ts");
const { jobForLane, jobsByLane, pickPart, standOf, stationsOf } = await import("../src/views/ship/jobs.tsx");
const { glyphFor, isPipelineRunnable } = await import("../src/views/ship/pipelines.tsx");
loader.deregister();

const commitBase: ShipCommit = {
  repo: "hyper-light/kiln",
  sha: "539cab47329333710d6df6f1d8ca2d1ffb244b20",
  short: "539cab4",
  message: "test",
  author: "ada",
  branch: "main",
  at: 1_700_000_000,
  stand: "needs_you",
  line: "ci · No runner matches: os == linux",
  pips: [
    { stage: "checks", state: "blocked" },
    { stage: "build", state: "blocked" },
  ],
  cursor: 1,
};

test("ship_plumbing: platform note is wired onto build lanes and duplicate lane ids stay unique", () => {
  const detail: ShipDetail = {
    ...commitBase,
    checks: [
      {
        pipeline: "ci",
        legs: [
          { name: "ui", state: "blocked", attempts: 1, note: "No runner matches: os == linux" },
          { name: "ui", state: "blocked", attempts: 1, note: "No runner matches: arch == x86_64" },
        ],
      },
    ],
    build: {
      platforms: [{ name: "Linux", state: "blocked", note: "No runner matches: os == linux" }],
      image: { state: "blocked", digest: null, note: "No runner matches: os == linux" },
    },
  };
  const groups = shipGroups(detail);
  const checkIds = (groups[1]?.lanes ?? []).map((l) => l.id);
  assert.equal(new Set(checkIds).size, 2, `duplicate check lane ids must be disambiguated: ${JSON.stringify(checkIds)}`);
  const linux = groups[2]?.lanes.find((l) => l.name === "Linux");
  assert.equal(linux?.state, "blocked");
  assert.equal(linux?.note, "No runner matches: os == linux");
  const img = groups[2]?.lanes.find((l) => l.id === "image");
  assert.equal(img?.state, "blocked");
  assert.equal(img?.note, "No runner matches: os == linux");
  assert.equal(buildWord("blocked"), "blocked");
  assert.equal(buildWord("none"), "not built");
});

test("ship_plumbing: shipGroups lanes bind accurately through jobsByLane/jobForLane for retried unstarted legs, platforms, and colliding names", () => {
  // (a) Retried unstarted check leg (modern server with leg_id + older server positional #2 fallback).
  const checkJobs: ShipJob[] = [
    { id: "j1", run: "r1", pipeline: "ci", name: "ui", verbs: ["retry"], why_not: {} },
    { id: "j2", run: "r2", pipeline: "ci", name: "ui", verbs: ["cancel"], why_not: { retry: "it hasn't finished" } },
  ];
  const withLegId: ShipDetail = {
    ...commitBase,
    checks: [
      {
        pipeline: "ci",
        legs: [
          { name: "ui", state: "failed", attempts: 1, note: "boom", job: "j1", leg_id: "j1", run: "r1", start: 100, end: 120 },
          { name: "ui", state: "blocked", attempts: 1, note: "No runner matches", leg_id: "j2", run: "r2" },
        ],
      },
    ],
    jobs: checkJobs,
  };
  const byCheckModern = jobsByLane(withLegId.jobs ?? []);
  const checkLanesModern = shipGroups(withLegId)[1]?.lanes ?? [];
  assert.equal(checkLanesModern.length, 2);
  assert.equal(checkLanesModern[1]?.job, undefined, "unstarted retry must keep job undefined for Output");
  assert.equal(checkLanesModern[1]?.legId, "j2");
  assert.equal(jobForLane(byCheckModern, checkLanesModern[0]!)?.id, "j1");
  assert.equal(jobForLane(byCheckModern, checkLanesModern[1]!)?.id, "j2");

  // Older server without leg_id: uniqueId falls back to positional #2 and jobsByLane registers #2.
  const withoutLegId: ShipDetail = {
    ...commitBase,
    checks: [
      {
        pipeline: "ci",
        legs: [
          { name: "ui", state: "failed", attempts: 1, note: "boom", job: "j1", run: "r1", start: 100, end: 120 },
          { name: "ui", state: "blocked", attempts: 1, note: "No runner matches", run: "r2" },
        ],
      },
    ],
    jobs: checkJobs,
  };
  const checkLanesLegacy = shipGroups(withoutLegId)[1]?.lanes ?? [];
  assert.equal(checkLanesLegacy[1]?.id, "ci/ui#2");
  assert.equal(jobForLane(byCheckModern, checkLanesLegacy[0]!)?.id, "j1");
  assert.equal(jobForLane(byCheckModern, checkLanesLegacy[1]!)?.id, "j2");

  // (b) Retried unstarted release platform + (c) check job sharing name "Linux" appearing AFTER release platform.
  const platformJobs: ShipJob[] = [
    { id: "p1", run: "rel1", pipeline: "release", name: "Linux", kind: "platform", verbs: ["retry"], why_not: {} },
    { id: "p2", run: "rel2", pipeline: "release", name: "Linux", kind: "platform", verbs: ["cancel"], why_not: {} },
    { id: "c1", run: "ci1", pipeline: "ci", name: "Linux", verbs: ["cancel"], why_not: {} },
  ];
  const platformDetail: ShipDetail = {
    ...commitBase,
    checks: [{ pipeline: "ci", legs: [{ name: "Linux", state: "running", attempts: 1, note: "", job: "c1", leg_id: "c1", run: "ci1", start: 200 }] }],
    build: {
      platforms: [{ name: "Linux", state: "blocked", note: "No runner matches", leg_id: "p2", run: "rel2" }],
      image: { state: "none", digest: null },
    },
    jobs: platformJobs,
  };
  const byPlat = jobsByLane(platformDetail.jobs ?? []);
  const platGroups = shipGroups(platformDetail);
  const checkLinux = platGroups[1]?.lanes.find((l) => l.name === "ci · Linux");
  const buildLinux = platGroups[2]?.lanes.find((l) => l.name === "Linux");
  assert.ok(checkLinux && buildLinux);
  assert.equal(jobForLane(byPlat, checkLinux)?.id, "c1");
  assert.equal(jobForLane(byPlat, buildLinux)?.id, "p2");
  // Even without legId on buildLinux (older server where kind IS set or omitted), newest release platform wins over older release and never binds to check job when kind is present.
  assert.equal(jobForLane(byPlat, { id: buildLinux.id })?.id, "p2", "platform/Linux must ignore check job c1 and pick newest platform job p2");
  const legacyPlatMap = jobsByLane([
    { id: "p1", run: "rel1", pipeline: "release", name: "Linux", verbs: ["retry"], why_not: {} },
    { id: "p2", run: "rel2", pipeline: "release", name: "Linux", verbs: ["cancel"], why_not: {} },
  ]);
  assert.equal(jobForLane(legacyPlatMap, { id: "platform/Linux" })?.id, "p2", "legacy platform/Linux without kind uses newest-wins");

  // pickPart picks failed/blocked/queued CI lanes even when a synthetic review push mark is present in stationsOf(detail).
  const pushMark = [{ id: "push:abc1234", kind: "push" as const, at: 1_700_000_000, end: 1_700_000_000, state: "passed", by: "ada", signer: null, revision: null }];
  const unstartedBlocked: ShipDetail = {
    ...commitBase,
    review: pushMark,
    checks: [
      {
        pipeline: "ci",
        legs: [
          { name: "lint", state: "queued", attempts: 1, note: "Waiting on capacity" },
          { name: "test", state: "blocked", attempts: 1, note: "No runner matches" },
        ],
      },
    ],
  };
  assert.equal(pickPart(stationsOf(unstartedBlocked)), "checks|ci/test", "blocked CI leg must beat review push mark");
  const unstartedQueued: ShipDetail = {
    ...commitBase,
    review: pushMark,
    checks: [{ pipeline: "ci", legs: [{ name: "lint", state: "queued", attempts: 1, note: "Waiting on capacity" }] }],
  };
  assert.equal(pickPart(stationsOf(unstartedQueued)), "checks|ci/lint", "queued CI leg must beat review push mark");
  const unstartedFailed: ShipDetail = {
    ...commitBase,
    review: pushMark,
    checks: [{ pipeline: "ci", legs: [{ name: "lint", state: "failed", attempts: 1, note: "config error" }] }],
  };
  assert.equal(pickPart(stationsOf(unstartedFailed)), "checks|ci/lint", "unstarted failed CI leg must beat review push mark");

  // CommitPage Errors keys (`${f.stage}/${f.href ?? f.name}/${i}`) stay unique even for colliding check names or platform "image" + image failure.
  const dupErrors = failuresOf({
    ...commitBase,
    checks: [
      { pipeline: "ci", legs: [{ name: "ui", state: "failed", attempts: 1, note: "a" }] },
      { pipeline: "ci (kiln)", legs: [{ name: "ui", state: "failed", attempts: 1, note: "b" }] },
    ],
    build: {
      platforms: [{ name: "image", state: "failed" }],
      image: { state: "failed", digest: null },
    },
  });
  assert.equal(dupErrors.length, 4);
  const errorKeys = dupErrors.map((f, i) => `${f.stage}/${f.href ?? f.name}/${i}`);
  assert.equal(new Set(errorKeys).size, 4, `error keys must be unique: ${JSON.stringify(errorKeys)}`);

  const blockedText = standOf({ id: "ci/ui", name: "ci · ui", state: "blocked", start: null, end: null, note: "No runner matches: os == linux" }, checkJobs[0]!);
  assert.equal(blockedText, "blocked · No runner matches: os == linux");
  assert.ok(!blockedText.includes("Retry runs it again"), blockedText);

  const blockedNoNote = standOf({ id: "ci/ui", name: "ci · ui", state: "blocked", start: null, end: null }, checkJobs[0]!);
  assert.ok(blockedNoNote.startsWith("blocked") && !blockedNoNote.includes("Retry runs it again"), blockedNoNote);
});

test("ship_plumbing: glyphFor never turns unstated job lines into passed, and isPipelineRunnable disables unrunnable rows", () => {
  const unstatedJob: ShipPipelineLine = { key: "jobs.ui", kind: "job", name: "ui", value: "bare metal · ubuntu-latest" };
  assert.equal(glyphFor(unstatedJob), "none", "job line with undefined state must fall back to none, never passed");
  assert.equal(glyphFor({ ...unstatedJob, state: "blocked" }), "blocked");
  assert.equal(glyphFor({ ...unstatedJob, state: "running" }), "running");
  assert.equal(glyphFor({ ...unstatedJob, state: "passed" }), "passed");
  // Non-job lines preserve existing fallbacks.
  assert.equal(glyphFor({ key: "on.push", kind: "trigger", name: "push", value: "main" }), "passed");
  assert.equal(glyphFor({ key: "versions.v1", kind: "version", name: "v1.0.0", value: "3d" }), "tag");
  assert.equal(glyphFor({ key: "used_by", kind: "note", name: "Who uses it", value: "none" }), "none");

  const row: ShipPipelineRow = {
    key: "hyper-light/kiln:.kiln/ci.yaml",
    kind: "workflow",
    dialect: "kiln",
    name: "ci",
    path: ".kiln/ci.yaml",
    stand: "needs_you",
    word: "Can't run",
    line: "push · 9 jobs",
    pips: ["passed", "blocked", "blocked"],
    who: "ada",
    when: 1_700_000_000,
    ref: "main",
    commit: "539cab4",
    released: null,
    draft: null,
    v: "1",
  };
  assert.equal(isPipelineRunnable(row), false, "Can't run workflow must not be runnable");
  assert.equal(isPipelineRunnable({ ...row, stand: "superseded", word: "Off", pips: ["passed", "passed", "none"] }), false, "Off workflow must not be runnable");
  assert.equal(isPipelineRunnable({ ...row, stand: "superseded", word: "Not run here", pips: ["passed", "passed", "none"] }), false, "Not run here workflow must not be runnable");
  assert.equal(
    isPipelineRunnable({ ...row, stand: "waiting", word: "Draft", pips: ["failed", "passed", "none"], draft: { id: "d1", state: "unpublished", author: "ada", change: null } }),
    false,
    "Draft with failed check pip must not be runnable",
  );
  assert.equal(
    isPipelineRunnable({ ...row, stand: "waiting", word: "Draft", pips: ["passed", "blocked", "none"], draft: { id: "d1", state: "unpublished", author: "ada", change: null } }),
    false,
    "Draft with blocked runs-on pip must not be runnable",
  );
  assert.equal(isPipelineRunnable({ ...row, stand: "shipped", word: "Passing", pips: ["passed", "passed", "passed"] }), true, "Passing workflow remains runnable");
});
