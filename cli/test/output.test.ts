import { Writable } from "node:stream";
import { expect, it } from "vitest";
import { printJson, printRecord, printTable } from "../src/output.js";

function printed(print: (out: Writable) => void): string {
  let output = "";
  print(new Writable({ write(chunk, _encoding, done) { output += chunk; done(); } }));
  return output;
}

it("aligns tables, and shows missing values and terminal control characters", () => {
  const rows = [{ model: "a\u001b[2J", tokens: 5 }, { model: "longer-model-name", tokens: null }];
  const columns = [["model", "MODEL"], ["tokens", "TOKENS"]] as const;
  expect(printed(out => printTable(rows, columns, "No models.", out))).toBe("MODEL              TOKENS\na\\u{1b}[2J         5\nlonger-model-name  —\n");
  expect(printed(out => printTable([], columns, "No models.", out))).toBe("No models.\n");
});

it("labels records, and tells empty from missing", () => {
  const record = { displayName: "name\u001b[2J", activeRun: null, attachments: [], owner: { userId: "ada" } };
  expect(printed(out => printRecord(record, out))).toBe("Display name: name\\u{1b}[2J\nActive run: —\nAttachments:\n  (none)\nOwner:\n  User id: ada\n");
});

it("prints JSON that carries no control character to the terminal and reads back unchanged", () => {
  const value = { text: "\u001b[2J\u007f\u009b2J" };
  const output = printed(out => printJson(value, out));
  expect(output).not.toMatch(/[^\P{Cc}\n]/u);
  expect(JSON.parse(output)).toEqual(value);
});
