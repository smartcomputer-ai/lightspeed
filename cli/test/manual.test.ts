import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { expect, it } from "vitest";
import { buildProgram } from "../src/program.js";
import { wrongCommands } from "./manual.js";

it("has every command and option that the manual uses", () => {
  expect(wrongCommands(buildProgram(), fileURLToPath(new URL("../../docs", import.meta.url)))).toEqual([]);
});

it("notices what a page gets wrong", () => {
  const folder = mkdtempSync(join(tmpdir(), "lightspeed-manual-"));
  try {
    writeFileSync(join(folder, "page.md"), ["# Page", "Run `lightspeed session list` or `lightspeed session lst`.", "```bash",
      "KEY=1 lightspeed chat --upload . \\", '  "What is (this)?" | tee out', "lightspeed chat --uplod .", "lightspeed workspace read", "x=$(lightspeed session read a b)", "```"].join("\n"));
    expect(wrongCommands(buildProgram(), folder).map(problem => problem.split(": ").at(-1))).toEqual([
      "chat has no option --uplod", "read needs 1 arguments", "read takes 1 arguments", "session has no command lst"]);
  } finally { rmSync(folder, { recursive: true }); }
});
