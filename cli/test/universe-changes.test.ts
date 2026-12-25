import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { PassThrough, Writable } from "node:stream";
import { json } from "node:stream/consumers";
import { Command } from "commander";
import { expect, it, onTestFinished } from "vitest";
import { universeCommand } from "../src/commands/universe.js";
import type { ConnectionOptions } from "../src/connection.js";
import { ONE, run, TWO } from "./deployment.js";

const SHARED = "00000000-0000-0000-0000-0000000000aa";
const universe = { universeId: ONE, handle: "one", createdAtMs: 0, metadata: {} };
type Answers = Record<string, (body: unknown, times: number) => unknown>;

const gone = { status: 410, type: "about:blank", title: "Gone", kind: "gone", detail: "The universe was deleted", deletedUniverse: { universeId: ONE, handle: "one", deletedAtMs: 9 } };

/** A runtime that answers these requests, and records those that change or delete something. */
async function fixture(answers: Answers, runtime = "runtime") {
  const changes: [request: string, body: unknown][] = [];
  const counts = new Map<string, number>();
  const server = createServer((request, response) => {
    void (async () => {
      const route = `${request.method} ${request.url!.replace("/api/v1/", "")}`;
      const body = ["POST", "PUT"].includes(request.method!) ? await json(request) : undefined;
      if (request.method !== "GET") changes.push([route, body]);
      const times = (counts.get(route) ?? 0) + 1;
      counts.set(route, times);
      const platform = { principal: { kind: "user", id: "ada", name: "Ada", platformAdmin: false }, credential: { kind: "personalKey", id: "key" } };
      const answer = route === "GET connection" ? { runtime, contractRevision: "1", caller: { single: false }, ...runtime === "platform" ? { platform } : {} }
        : answers[route]?.(body, times) ?? { status: 404, type: "about:blank", title: "Not found", kind: "notFound", detail: `Unexpected ${route}` };
      const { status } = answer as { status?: unknown };
      response.writeHead(typeof status === "number" ? status : 200, { "content-type": "application/json" }).end(JSON.stringify(answer));
    })();
  });
  await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
  onTestFinished(() => { server.closeAllConnections(); server.close(); });
  const env = { LIGHTSPEED_API_URL: `http://127.0.0.1:${(server.address() as AddressInfo).port}`, LIGHTSPEED_API_TOKEN: "lsr_fixture" };
  return { changes, env, cli: (...args: string[]) => run(universeCommand, ["universe", ...args], { env }) };
}

it("changes one property of a universe at a time", async () => {
  const { cli, changes } = await fixture({
    "PUT universes/one/configuration": body => ({ universe: { ...universe, ...body as object } }),
    "PUT universes/one/expiry": body => ({ universe: { ...universe, ...body as object } }),
    "PUT universes/one/handle": () => ({ universe: { ...universe, handle: "renamed" } }),
  });
  expect(await cli("protect", "one")).toContain("Protected: true");
  expect(JSON.parse(await cli("unprotect", "one", "--json"))).toEqual({ ...universe, protected: false });
  await cli("metadata", "put", "one", "team=blue", "purpose=a=b");
  await cli("metadata", "put", "one");
  const before = Date.now();
  await cli("set-expiry", "one", "2h");
  await cli("set-expiry", "one", "never");
  expect(await cli("set-handle", "one", "renamed")).toBe(`${ONE}  renamed\n`);
  expect(JSON.parse(await cli("set-handle", "one", "renamed", "--json"))).toEqual({ universe: { ...universe, handle: "renamed" } });
  expect(changes).toEqual([
    ["PUT universes/one/configuration", { protected: true }],
    ["PUT universes/one/configuration", { protected: false }],
    ["PUT universes/one/configuration", { metadata: { team: "blue", purpose: "a=b" } }],
    ["PUT universes/one/configuration", { metadata: {} }],
    ["PUT universes/one/expiry", { expiresAtMs: expect.any(Number) as number }],
    ["PUT universes/one/expiry", { expiresAtMs: null }],
    ["PUT universes/one/handle", { handle: "renamed" }],
    ["PUT universes/one/handle", { handle: "renamed" }],
  ]);
  const { expiresAtMs } = changes[4]![1] as { expiresAtMs: number };
  expect(expiresAtMs - before).toBeGreaterThanOrEqual(7_200_000);
  expect(expiresAtMs - before).toBeLessThan(7_260_000);
  await expect(cli("set-expiry", "one", "0")).rejects.toMatchObject({ code: "commander.invalidArgument" });
  expect(changes).toHaveLength(8);
});

it("starts a universe with shared vaults, and reads and replaces them in order", async () => {
  const vaults = { vaults: [{ vaultId: ONE, position: 0, own: true }, { vaultId: SHARED, position: 1, own: false, handle: "research-shared" }] };
  const { cli, changes } = await fixture({
    "POST universes": () => ({ universe, created: true }), "PUT universes/one/vaults": () => vaults, "GET universes/one/vaults": () => vaults,
  });
  await cli("create", "--handle", "one", "--vault", "research-shared", "--vault", "other");
  expect(await cli("vaults", "set", "one", "b", "a")).toBe(`#  VAULT            UUID\n0  (own)            ${ONE}\n1  research-shared  ${SHARED}\n`);
  await cli("vault", "set", "one");
  expect(JSON.parse(await cli("vaults", "read", "one", "--json"))).toEqual(vaults);
  expect(changes).toEqual([
    ["POST universes", expect.objectContaining({ handle: "one", vaults: ["research-shared", "other"] })],
    ["PUT universes/one/vaults", { vaults: ["b", "a"] }], ["PUT universes/one/vaults", { vaults: [] }],
  ]);

  const platform = await fixture({ "GET universes/one/vaults": () => vaults }, "platform");
  expect(await platform.cli("vaults", "read", "one")).toContain("research-shared");
  await expect(platform.cli("vaults", "set", "one")).rejects.toThrow("follow the vault rules");
  expect(platform.changes).toEqual([]);
});

it("lists every deleted universe with the metadata", async () => {
  const record = (universeId: string, handle: string, team: string) => ({ universeId, handle, deletedAtMs: 9, metadata: { team } });
  const { cli } = await fixture({
    "GET deleted-universes": () => ({ universes: [record(ONE, "one", "blue")], nextAfter: ONE }),
    [`GET deleted-universes?after=${ONE}`]: () => ({ universes: [record(TWO, "two", "red"), record(SHARED, "three", "blue")], nextAfter: null }),
  });
  expect(await cli("list", "--deleted", "--metadata", "team=blue")).toBe(`${ONE}  one  deleted 9\n${SHARED}  three  deleted 9\n`);
  expect((JSON.parse(await cli("list", "--deleted", "--json")) as { universes: object[] }).universes).toHaveLength(3);
});

it("deletes a universe by its UUID and waits until it is gone", async () => {
  const { cli, changes } = await fixture({
    "GET universes/one": () => ({ universe }),
    [`GET universes/${ONE}`]: (_body, times) => times > 1 ? gone : { universe },
    [`DELETE universes/${ONE}`]: () => ({ universeId: ONE, state: "deleting" }),
  });
  expect(await cli("delete", "one", "--yes")).toBe(`Universe id: ${ONE}\nState: deleting\n`);
  expect(JSON.parse(await cli("delete", "one", "--yes", "--wait", "--json"))).toEqual({ universeId: ONE, state: "deleted" });
  expect(changes).toHaveLength(2);
  await expect(cli("delete", "one", "--wait", "0", "--yes")).rejects.toMatchObject({ code: "commander.invalidArgument" });
  await expect(cli("delete", "other", "--yes")).rejects.toMatchObject({ kind: "notFound" });
  expect(changes).toHaveLength(2);
});

it("waits for a deletion through the Platform, which hides the universe at once", async () => {
  const hidden = { status: 404, type: "about:blank", title: "Not found", kind: "notFound", detail: "universe not found" };
  const { cli, changes } = await fixture({
    "GET universes/one": () => ({ universe }), [`GET universes/${ONE}`]: () => hidden,
    [`DELETE universes/${ONE}`]: (_body, times) => times > 2 ? hidden : { universeId: ONE, state: "deleting" },
  });
  expect(JSON.parse(await cli("delete", "one", "--yes", "--wait", "--json"))).toEqual({ universeId: ONE, state: "deleted" });
  expect(changes).toHaveLength(3);
});

it("stops waiting for a deletion that takes too long, and accepts one that has happened", async () => {
  const busy = await fixture({
    "GET universes/one": () => ({ universe }), [`GET universes/${ONE}`]: () => ({ universe }), [`DELETE universes/${ONE}`]: () => ({ universeId: ONE, state: "deleting" }),
  });
  await expect(busy.cli("delete", "one", "--yes", "--wait", "50ms")).rejects.toThrow(`${ONE} is still being deleted`);
  const past = await fixture({ "GET universes/one": () => gone });
  expect(JSON.parse(await past.cli("delete", "one", "--json"))).toEqual({ universeId: ONE, state: "deleted" });
  expect(past.changes).toEqual([]);
});

it("deletes only after the handle was typed", async () => {
  const { cli, changes, env } = await fixture({ "GET universes/one": () => ({ universe }), [`DELETE universes/${ONE}`]: () => ({ universeId: ONE, state: "deleting" }) });
  await expect(cli("delete", "one")).rejects.toThrow("needs --yes");
  const type = async (answer: string) => {
    let asked = "";
    const stdin = Object.assign(new PassThrough(), { isTTY: true });
    const sink = new Writable({ write(chunk, _encoding, done) { asked += chunk; done(); } });
    const program = new Command();
    program.addCommand(universeCommand(() => program.opts<ConnectionOptions>(), { env, cwd: () => "/", stdin, stdout: new PassThrough().resume(), stderr: sink }));
    stdin.end(answer);
    await program.parseAsync(["universe", "delete", "one"], { from: "user" });
    return asked;
  };
  for (const answer of ["", "two\n"]) await expect(type(answer)).rejects.toThrow("the handle did not match");
  expect(changes).toEqual([]);
  expect(await type("one\n")).toContain("Type one to permanently delete this universe: ");
  expect(changes).toHaveLength(1);
});
