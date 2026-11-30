import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { test } from "node:test";
import { defaultInfo } from "../mock/defaults.ts";
import { standOf } from "../src/views/harness/mission-rows.ts";
import { turnAction } from "../src/views/harness/turn-control.ts";

const loader = registerHooks({
  load(url, context, nextLoad) {
    return url.endsWith(".css") ? { format: "module", source: "export {};", shortCircuit: true } : nextLoad(url, context);
  },
});
const { staleMachines } = await import("../src/views/harness/new-agent.tsx");
const { canRestartAgent } = await import("../src/views/harness/actions.tsx");
loader.deregister();

test("staleMachines ignores connected local_agent entries with terminal: false", () => {
  const machines = [
    { name: "demo-local", terminal: false },
    { name: "old-runner", terminal: true },
    { name: "modern-runner", terminal: true },
  ];
  const byTarget = {
    local: [{ id: "claude", available: true }],
    "agent:modern-runner": [{ id: "claude", available: true }],
  };
  const stale = staleMachines(machines, byTarget);
  assert.deepEqual(
    stale.map((m) => m.name),
    ["old-runner"],
    "local_agent (terminal: false) must never trigger the runner-too-old banner",
  );
  assert.deepEqual(staleMachines([{ name: "demo-local", terminal: false }], { local: [] }), []);
});

test("canRestartAgent offers Restart for both exited and crashed sessions", () => {
  assert.equal(canRestartAgent("exited"), true);
  assert.equal(canRestartAgent("crashed"), true);
  for (const status of ["starting", "idle", "running", "waiting", "disconnected"] as const) {
    assert.equal(canRestartAgent(status), false, `status ${status} should not offer Restart in menu`);
  }
});

test("crashed sessions surface Restart across Mission Control stand and agent header turnAction", () => {
  const crashed = {
    ...defaultInfo(),
    id: "sess-crashed",
    status: "crashed" as const,
    approvals: [],
    queued: 0,
    tasks_running: 0,
    exit: { error: "the runner on node-a doesn't hold it: its harness is gone", at: 1 },
  };
  assert.equal(standOf(crashed), "crashed");
  assert.deepEqual(turnAction({ unavailable: false, paused: false, canStop: false, canRestart: false, canResume: true, running: false }), {
    icon: "play",
    does: "resumeCrashed",
    action: "Resume",
  });
});
