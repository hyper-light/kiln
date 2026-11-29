import assert from "node:assert/strict";
import { test } from "node:test";
import { isTap } from "../src/lib/tap";

test("a finger lifted near where it went down, soon, is a tap; one that moved or was held isn't", () => {
  const down = { x: 100, y: 200, at: 1000 };
  assert.equal(isTap(down, { x: 104, y: 197, at: 1120 }), true);
  assert.equal(isTap(down, { x: 100, y: 230, at: 1120 }), false, "a scroll");
  assert.equal(isTap(down, { x: 100, y: 200, at: 1900 }), false, "a long press");
});
