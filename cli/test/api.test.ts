import { mkdtemp, open, readFile, rm, stat } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Writable } from "node:stream";
import schema from "@lightspeed-ai/sdk/schema/api.schema.json" with { type: "json" };
import { HTTP_OPERATIONS } from "@lightspeed-ai/sdk/server";
import { expect, it, onTestFinished, vi } from "vitest";
import { apiCommand, apiCommandWith, keepSecret, SECRET_OPERATIONS } from "../src/commands/api.js";
import { Refusal, commandRuntime, UNIVERSE } from "./command-runtime.js";

const KEY = { "environments/registration-keys/create": () => ({ registrationKey: { registrationKeyId: "runners" }, secret: "lsrk_issued" }) };

it("calls an operation with parameters from a file", async () => {
  const { calls, run, write } = await commandRuntime(apiCommand, { "profiles/read": () => ({ profile: { profileId: "support" } }), "deployment/environment-providers/list": () => ({ providers: [] }) });
  await write("params.json", '{"profileId":"support"}');
  expect(JSON.parse(await run("api", "profiles/read", "--params", "params.json"))).toEqual({ profile: { profileId: "support" } });
  await run("api", "deployment/environment-providers/list");
  expect(calls).toEqual([{ operation: "profiles/read", universe: UNIVERSE, params: { profileId: "support" } }, { operation: "deployment/environment-providers/list", params: {} }]);
});

it("refuses what it cannot send before it connects", async () => {
  const { requests, run, write } = await commandRuntime(apiCommand);
  await write("list.json", "[1]");
  await write("unknown.json", '{"nope":1}');
  for (const [args, message] of [
    [["watch"], "Unknown operation watch."], [["toString"], "Unknown operation"], [["platform/credentials/list"], "Unknown operation"],
    [["universe/watch"], "only handles JSON"], [["blobs/read"], "only handles JSON"], [["blobs/upload"], "only handles JSON"],
    [["profiles/read"], "profileId must be a nonempty path identifier."], [["profiles/list", "--params", "list.json"], "must be a JSON object"],
    [["profiles/list", "--params", "unknown.json"], "Unexpected parameters for profiles/list: nope."],
  ] as const) await expect(run("api", ...args), args.join(" ")).rejects.toThrow(message);
  expect(requests()).toBe(0);
});

it("shows a new secret only on request, and never overwrites a file with one", async () => {
  const { calls, run } = await commandRuntime(apiCommand, KEY);
  const directory = await mkdtemp(join(tmpdir(), "lightspeed-api-"));
  onTestFinished(() => rm(directory, { recursive: true, force: true }));
  const file = join(directory, "secret");
  const create = ["api", "environments/registration-keys/create"];
  await expect(run(...create)).rejects.toThrow("shown only once");
  expect(calls).toEqual([]);
  expect(JSON.parse(await run(...create, "--show-secret"))).toMatchObject({ secret: "lsrk_issued" });
  expect(await run(...create, "--output-secret", file)).not.toContain("lsrk_issued");
  expect(await readFile(file, "utf8")).toBe("lsrk_issued\n");
  expect((await stat(file)).mode & 0o777).toBe(0o600);
  const sent = calls.length;
  await expect(run(...create, "--output-secret", file)).rejects.toThrow("Cannot create");
  expect(calls).toHaveLength(sent);
});

it("knows every operation of the runtime that issues a secret", () => {
  const { definitions } = schema as unknown as { definitions: Record<string, { properties?: Record<string, unknown> }> };
  const issues = Object.entries(HTTP_OPERATIONS).filter(([, operation]) => {
    const [name] = "result" in operation ? /\w+Response\b/.exec(JSON.stringify(operation.result)) ?? [] : [];
    return name !== undefined && definitions[name]?.properties?.secret !== undefined;
  });
  expect(issues.map(([operation]) => operation).sort()).toEqual([...SECRET_OPERATIONS].sort());
});

it("prints a secret that it cannot save, because nobody can ask for it again", async () => {
  const directory = await mkdtemp(join(tmpdir(), "lightspeed-api-"));
  onTestFinished(() => rm(directory, { recursive: true, force: true }));
  const other = await open(join(directory, "other"), "w");
  await other.close();
  vi.spyOn(Object.getPrototypeOf(other) as typeof other, "writeFile").mockRejectedValueOnce(new Error("disk full"));
  let err = "";
  const stderr = new Writable({ write(chunk, _encoding, done) { err += chunk; done(); } });
  const save = keepSecret({ outputSecret: "secret" }, true, { env: {}, cwd: () => directory, stdin: process.stdin, stdout: process.stdout, stderr }, async () => ({ secret: "lsrk_issued" }));
  await expect(save).rejects.toThrow("disk full. It is printed above");
  expect(err).toBe("lsrk_issued\n");
  await expect(stat(join(directory, "secret"))).rejects.toMatchObject({ code: "ENOENT" });
});

it("leaves no empty file behind when the request fails", async () => {
  const { run } = await commandRuntime(apiCommand, { "environments/registration-keys/create": () => { throw new Refusal(403, "forbidden", "not allowed"); } });
  const directory = await mkdtemp(join(tmpdir(), "lightspeed-api-"));
  onTestFinished(() => rm(directory, { recursive: true, force: true }));
  const file = join(directory, "secret");
  await expect(run("api", "environments/registration-keys/create", "--output-secret", file)).rejects.toThrow("not allowed");
  await expect(stat(file)).rejects.toMatchObject({ code: "ENOENT" });
});

it("leaves other operations to a resolver, which can say that they issue a secret", async () => {
  const command = apiCommandWith(
    (operation, params, { serverKind }) => operation.startsWith("extra/") ? Promise.resolve({ operation, params, serverKind, secret: "issued" }) : undefined,
    operation => operation === "extra/create",
  );
  const { requests, run } = await commandRuntime(command);
  await expect(run("api", "extra/create")).rejects.toThrow("shown only once");
  expect(requests()).toBe(0);
  expect(JSON.parse(await run("api", "extra/create", "--show-secret"))).toEqual({ operation: "extra/create", params: {}, serverKind: "runtime", secret: "issued" });
  await expect(run("api", "other/list")).rejects.toThrow("Unknown operation other/list.");
});
