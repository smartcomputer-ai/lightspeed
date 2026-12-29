import assert from "node:assert/strict";
import path from "node:path";
import test from "node:test";
import { fileContent, fileName, manifestOf, until } from "./library.mjs";
import { parseUsage, watched } from "./usage.mjs";
import { Results, readOptions } from "./workspaces.mjs";

test("options have defaults, and unknown parts are refused", () => {
  const options = readOptions([]);
  assert.equal(path.basename(options.daemon), "lightspeed-envd");
  assert.deepEqual([options.files, options.folders, options.distanceMs], [50_000, 1_000, 20]);
  assert.deepEqual(options.parts.slice(0, 2), ["first", "idle"]);
  // They run in their own order.
  assert.deepEqual(readOptions(["--only", "large,first"]).parts, ["first", "large"]);
  assert.throws(() => readOptions(["--only", "first,toString"]), /--only does not know "toString"/);
  assert.throws(() => readOptions(["--files", "none"]), /--files must be a whole number/);
});

test("every file has its own content of the right size, in one of the folders", () => {
  assert.equal(fileName(1_003, 1_000), "d3/f1003.txt");
  const contents = [1, 2, 11].map((index) => fileContent(index, 3_000));
  assert.deepEqual(contents.map((content) => content.length), [3_000, 3_000, 3_000]);
  assert.equal(new Set(contents).size, 3);
});

test("the snapshot names all files and their totals", () => {
  const { root, totals } = manifestOf([{ name: "a/b", ref: "r1", size: 1 }, { name: "a/c", ref: "r2", size: 2 }]);
  assert.deepEqual(totals, { files: 2, bytes: 3 });
  assert.deepEqual(Object.keys(root.entries.a.entries), ["b", "c"]);
  assert.equal(root.entries.a.entries.c.blob_ref, "r2");
});

test("the times of ps, as macOS and Linux write them", () => {
  const usage = parseUsage("  12  2048   1:02.50\n 345 100 1-02:03:04\n");
  assert.deepEqual(usage.get(12), { residentBytes: 2_097_152, processorMs: 62_500 });
  assert.equal(usage.get(345).processorMs, 93_784_000);
});

test("work is watched while it runs", async () => {
  const { result, usage } = await watched({ self: process.pid }, async () => {
    for (const end = performance.now() + 100; performance.now() < end;);
    return "done";
  });
  assert.equal(result, "done");
  // Linux counts whole seconds here, so a short time can be none.
  assert.ok(usage.self.processorMs >= 0 && usage.self.peakBytes > 1e6);
});

test("waiting has an end", async () => {
  let looks = 0;
  assert.equal(await until("three", () => ++looks === 3 && "yes", { everyMs: 1 }), "yes");
  await assert.rejects(until("nothing", () => false, { everyMs: 1, patienceMs: 5 }), /Waited too long for nothing/);
});

test("the report has medians, and a gap where nothing was measured", () => {
  const results = new Results();
  for (const ms of [3_000, 1_000, 2_000]) results.time("Sync", "near", ms);
  results.cost("Sync", 2_000, { runtime: { processorMs: 500, beforeBytes: 0, peakBytes: 2e6, residentBytes: 1e6 } });
  assert.match(String(results), /^Sync {2,}2\.000$/m);
  assert.match(String(results), /^Sync {2,}runtime {2,}2\.000 {2,}0\.500 {2,}0 {2,}2 {2,}1$/m);
});
