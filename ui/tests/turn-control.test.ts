import assert from "node:assert/strict";
import { test } from "node:test";
import { turnAction, type TurnFacts } from "../src/views/harness/turn-control.ts";

const idle: TurnFacts = { unavailable: false, paused: false, canStop: false, canRestart: false, canResume: false, running: false };

test("a running turn shows pause and stops it", () => {
  assert.deepEqual(turnAction({ ...idle, running: true, canStop: true }), { icon: "pause", does: "stop", action: "Stop the current turn" });
});

test("stopped, finished or ready shows play, not pause", () => {
  assert.equal(turnAction(idle).icon, "play");
  assert.equal(turnAction(idle).does, undefined);
});

test("paused at a usage limit shows play and resumes", () => {
  assert.deepEqual(turnAction({ ...idle, paused: true }), { icon: "play", does: "resume", action: "Resume now" });
  // The pause is what's said on the control, so resuming wins over stopping.
  assert.equal(turnAction({ ...idle, paused: true, running: true, canStop: true }).does, "resume");
});

test("exited and resumable shows play and restarts", () => {
  assert.deepEqual(turnAction({ ...idle, canRestart: true }), { icon: "play", does: "restart", action: "Restart" });
});

test("crashed while machine is up shows play and resumes in place", () => {
  assert.deepEqual(turnAction({ ...idle, canResume: true }), { icon: "play", does: "resumeCrashed", action: "Resume" });
});

test("offline shows reconnect and reconnects, whatever else is true", () => {
  const offline = { icon: "reconnect", does: "reconnect", action: "Reconnect" };
  assert.deepEqual(turnAction({ ...idle, unavailable: true }), offline);
  assert.deepEqual(turnAction({ ...idle, unavailable: true, running: true, canStop: true }), offline);
  assert.deepEqual(turnAction({ ...idle, unavailable: true, paused: true, canRestart: true, canResume: true }), offline);
});

test("a running turn its harness can't interrupt keeps pause, disabled", () => {
  assert.deepEqual(turnAction({ ...idle, running: true }), { icon: "pause" });
});
