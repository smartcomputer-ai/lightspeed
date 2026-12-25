import { expect, it } from "vitest";
import { vaultCommand } from "../src/commands/vault.js";
import { SHARED, commandRuntime } from "./command-runtime.js";

const view = { vaultId: SHARED, handle: "research-shared", displayName: "Research", metadata: { team: "research" }, universes: 2, createdAtMs: 1, updatedAtMs: 2 };

it("creates, lists and reads shared vaults without a universe", async () => {
  let created = true;
  const { calls, json, run, runWith } = await commandRuntime(vaultCommand, {
    "deployment/vaults/create": () => ({ vault: view, created }), "deployment/vaults/list": () => ({ vaults: [view] }), "deployment/vaults/read": () => ({ vault: view }),
  });
  expect(await json("vault", "create", "research-shared", "--id", SHARED, "--display-name", "Research", "--metadata", "team=research")).toEqual({ vault: view, created });
  expect(calls.at(-1)).toEqual({ operation: "deployment/vaults/create", params: { handle: "research-shared", vaultId: SHARED, displayName: "Research", metadata: { team: "research" } } });
  created = false;
  expect(await run("vault", "create", "research-shared")).toMatch(/^A vault with this handle exists; it is unchanged\.\nVault id: /);
  const { out } = await runWith({ env: { LIGHTSPEED_UNIVERSE: undefined } }, "vaults", "list", "--metadata", "team=research");
  expect(out).toBe(`HANDLE           NAME      UNIVERSES  UUID\nresearch-shared  Research  2          ${SHARED}\n`);
  expect(calls.at(-1)!.params).toEqual({ metadata: { team: "research" } });
  expect(JSON.parse(await run("vault", "--json", "read", "research-shared"))).toEqual(view);
});

it("changes what is given, and keeps the metadata unless it is replaced or cleared", async () => {
  const { calls, run } = await commandRuntime(vaultCommand, { "deployment/vaults/put": () => ({ vault: view }) });
  const sent = async (...args: string[]) => { await run("vault", "put", "research-shared", ...args); return calls.at(-1)!.params; };
  expect(await sent("--handle", "research-team")).toEqual({ vault: "research-shared", handle: "research-team" });
  expect(await sent("--metadata", "a=b", "--metadata", "c=d")).toEqual({ vault: "research-shared", metadata: { a: "b", c: "d" } });
  expect(await sent("--clear-metadata")).toEqual({ vault: "research-shared", metadata: {} });
  await expect(sent("--metadata", "a=b", "--clear-metadata")).rejects.toMatchObject({ code: "commander.conflictingOption" });
});

it("deletes a vault once its handle is typed or --yes is given", async () => {
  let deleted = true;
  const { calls, run, runWith } = await commandRuntime(vaultCommand, { "deployment/vaults/read": () => ({ vault: view }), "deployment/vaults/delete": () => ({ vaultId: SHARED, deleted }) });
  await expect(run("vault", "delete", "research-shared")).rejects.toThrow("needs --yes");
  for (const stdin of ["other\n", ""]) {
    await expect(runWith({ stdin, terminal: true }, "vault", "delete", "research-shared")).rejects.toThrow("Not deleted: the handle did not match.");
  }
  expect(calls.some(({ operation }) => operation === "deployment/vaults/delete")).toBe(false);
  expect(await runWith({ stdin: "research-shared\n", terminal: true }, "vault", "delete", SHARED)).toEqual({
    out: "Deleted vault research-shared.\n", err: "Type research-shared to permanently delete this vault and every credential in it: ",
  });
  expect(calls.at(-1)).toEqual({ operation: "deployment/vaults/delete", params: { vault: SHARED } });
  deleted = false;
  expect(await run("vault", "delete", "research-shared", "--yes")).toBe("Vault research-shared was already deleted.\n");
});
