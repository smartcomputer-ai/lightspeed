import { chmod, mkdir, mkdtemp, realpath, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, expect, it, onTestFinished } from "vitest";
import { parseEnvFile } from "../src/env-file.js";
import { loadEnvFile } from "../src/run.js";

const NAME = "LIGHTSPEED_ENV_FILE_TEST";
afterEach(() => { delete process.env[NAME]; });

it("reads the nearest .env file, and keeps what the environment sets", async () => {
  const root = await realpath(await mkdtemp(join(tmpdir(), "lightspeed-env-")));
  onTestFinished(() => rm(root, { recursive: true, force: true }));
  const nested = join(root, "a", "b");
  await mkdir(nested, { recursive: true });
  await writeFile(join(root, ".env"), `${NAME}=root\n`);
  // A virtual environment of Python is often a directory with this name.
  await mkdir(join(nested, ".env"));
  loadEnvFile(nested);
  expect(process.env[NAME]).toBe("root");
  await writeFile(join(root, "a", ".env"), `${NAME}=nearer\n`);
  loadEnvFile(nested);
  expect(process.env[NAME]).toBe("root");
  delete process.env[NAME];
  loadEnvFile(nested);
  expect(process.env[NAME]).toBe("nearer");
});

it("leaves a .env file alone that it cannot read", async () => {
  const root = await realpath(await mkdtemp(join(tmpdir(), "lightspeed-env-")));
  onTestFinished(() => rm(root, { recursive: true, force: true }));
  await writeFile(join(root, ".env"), `${NAME}=secret\n`);
  await chmod(join(root, ".env"), 0);
  expect(() => loadEnvFile(root)).not.toThrow();
});

it("gives a value the meaning that the runtime gives it", () => {
  const text = [
    "# comment", "PLAIN=value", "export SPACED = value # comment", "HASH=abc#def", "QUOTED=\"a b # c\" # comment", "LITERAL='$PLAIN \\n'", "LINES=\"one\\ntwo\"", "REAL=\"three",
    "four\"", "NEXT=$PLAIN/tok", "BLOCK=${WITH_LINE}x", "GIVEN=$FROM_ENV", "ESCAPED=a\\ b\\$c", "MIXED=a'b c'\"d\"", "EMPTY=", "COMMENTED= # nothing", "PLAIN=again",
    "TWO WORDS=x", "CUT=one two", "BROKEN='open", "BAD=C:\\temp", "WINDOWS=line\r", "LAST=end",
  ].join("\n");
  expect(Object.fromEntries(parseEnvFile(text, { WITH_LINE: "w", FROM: "env" }))).toEqual({
    PLAIN: "value", SPACED: "value", HASH: "abc#def", QUOTED: "a b # c", LITERAL: "$PLAIN \\n", LINES: "one\ntwo", REAL: "three\nfour", NEXT: "value/tok", BLOCK: "wx",
    // A name after `$` ends at the first character that is neither a letter nor a digit.
    GIVEN: "env_ENV", ESCAPED: "a b$c", MIXED: "ab cd", EMPTY: "", COMMENTED: "", WINDOWS: "line", LAST: "end",
  });
});
