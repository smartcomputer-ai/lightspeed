import assert from "node:assert/strict";
import path from "node:path";
import test from "node:test";
import { CASES, DISTANT, NEAR, caseRows, runningId, succeeded } from "./cases.mjs";
import { readOptions } from "./commands.mjs";
import { median, p90, table } from "./report.mjs";

test("options have defaults, and wrong numbers are refused", () => {
  const options = readOptions([]);
  assert.equal(path.basename(options.runtime), "lightspeed-runtime");
  assert.deepEqual([options.rounds, options.distanceMs, options.temporalDefaults], [12, 20, false]);
  assert.equal(readOptions(["--daemon", "envd"]).daemon, path.resolve("envd"));
  assert.throws(() => readOptions(["--rounds", "0"]), /--rounds must be a whole number of at least 1/);
  assert.throws(() => readOptions(["--round", "3"]), /--round/);
});

test("the ID of a running command can have any form", () => {
  assert.equal(runningId("Wall time: 0.2 seconds\nProcess running as a-1:b, pid 91\nOutput:\n"), "a-1:b");
  assert.equal(runningId("Wall time: 0.2 seconds\nProcess running as promise_7\nOutput:\n"), "promise_7");
  assert.throws(() => runningId("Process exited with code 0"), /should still be running/);
});

test("only a command that ended with 0 counts", () => {
  succeeded(["Wall time: 0.1 seconds\nProcess exited with code 0\nOutput:", "[exited with code 0]"]);
  for (const text of ["Process exited with code 1", "Process running as 1", "The machine is away."]) {
    assert.throws(() => succeeded(["[exited with code 0]", text]), /did not succeed/);
  }
});

test("rows add up the steps of a round, without the first rounds", () => {
  const sample = { id: "x", api: "a", round: [{}, {}], rows: [{ name: "first", steps: 1 }, { name: "both", commandMs: 5 }] };
  const [first, both] = caseRows(sample, [100, 100, 1, 2, 3, 4], 1);
  assert.deepEqual([first.samplesMs, both.samplesMs], [[1, 3], [3, 7]]);
  assert.deepEqual([first.commandMs, both.commandMs], [0, 5]);
});

test("cases have different names, and the compared ones exist", () => {
  const ids = CASES.map(({ id }) => id);
  assert.equal(new Set(ids).size, ids.length);
  assert.ok(ids.includes(NEAR) && ids.includes(DISTANT));
});

test("median and p90", () => {
  assert.equal(median([3, 1, 2]), 2);
  assert.equal(median([4, 1, 3, 2]), 2.5);
  assert.equal(p90([10, 9, 8, 7, 6, 5, 4, 3, 2, 1]), 9);
  assert.equal(p90([7]), 7);
});

test("a table is aligned, with numbers to the right", () => {
  assert.equal(table([["Name", "ms"], ["a", 1], ["long", 100]]), "Name   ms\n----  ---\na       1\nlong  100");
});
