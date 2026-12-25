import { expect, it } from "vitest";
import { universeCommand } from "../src/commands/universe.js";
import { readConnections, saveCredential, updateConnections } from "../src/connection.js";
import { ONE, platformDiscovery, run, startDeployment, temporaryHome, TWO, type DeploymentOptions } from "./deployment.js";

const tokens = ["lsr_fixture"];
const NEW = "00000000-0000-0000-0000-000000000003";

/** Commands against a saved and selected connection. */
async function fixture(options: DeploymentOptions = {}) {
  const deployment = await startDeployment({ tokens, ...options });
  const { env } = await temporaryHome();
  const credentialFile = await saveCredential(env, "lsr_fixture");
  const platform = options.discovery?.runtime === "platform";
  await updateConnections(env, () => ({ selected: "work", connections: { work: {
    endpoint: deployment.endpoint, single: false, credentialKind: platform ? "platformApiKey" : "runtimeToken", serverKind: platform ? "platform" : "runtime",
    credentialFile, ownedCredential: true, ...(platform ? { organizationId: "organization-a" } : {}),
  } } }));
  return { deployment, env, universe: (...args: string[]) => run(universeCommand, args, { env }) };
}

it("lists universes and marks the active one, selected by UUID or handle", async () => {
  const { universe, env, deployment } = await fixture();
  expect(await universe("universe", "list")).toBe([
    "  UUID                                  HANDLE  PROTECTED  EXPIRES", `  ${ONE}  one  false  never`, `  ${TWO}  u-000000000002  false  never`, "",
  ].join("\n"));
  await universe("universe", "use", "one");
  expect(await universe("universes", "list")).toContain(`* ${ONE}  one`);
  const listed = JSON.parse(await universe("--universe", "u-000000000002", "universe", "list", "--json")) as { universes: { active: boolean }[] };
  expect(listed).toMatchObject({ activeUniverseId: TWO, universes: [{ universeId: ONE, active: false }, { universeId: TWO, active: true }] });
  expect(await universe("universe", "list", "--metadata", "team=research")).toBe("No universes found.\n");
  expect(JSON.parse(await universe("--universe", NEW, "universe", "list", "--metadata", "team=research", "--json"))).toEqual({ universes: [], activeUniverseId: NEW });
  expect(new Set(deployment.requests.map(({ authorization }) => authorization))).toEqual(new Set(["Bearer lsr_fixture"]));
  expect((await readConnections(env)).connections.work!.universe).toBe(ONE);
});

it("saves a selection as a UUID, for the selected connection only", async () => {
  const { universe, env, deployment } = await fixture();
  expect(await universe("universe", "status")).toBe("Universe:\n  None selected. Use `lightspeed universe use <handle-or-uuid>`.\n");
  expect(JSON.parse(await universe("universe", "status", "--json"))).toEqual({ universeId: null, handle: null });
  expect(await universe("universe", "use", "one")).toBe(`Selected universe ${ONE}.\n`);
  expect(await universe("universe", "status")).toBe(`Universe:\n  Handle: one\n  UUID: ${ONE}\n`);
  expect(JSON.parse(await universe("universe", "use", TWO, "--json"))).toEqual({ universeId: TWO, connection: "work" });
  expect((await readConnections(env)).connections.work!.universe).toBe(TWO);
  await expect(universe("universe", "use", "unknown")).rejects.toThrow("Cannot resolve universe unknown");
  await expect(run(universeCommand, ["universe", "use", "one"], { env: { LIGHTSPEED_API_URL: deployment.url, LIGHTSPEED_API_TOKEN: "lsr_fixture" } }))
    .rejects.toThrow("Save and select a connection");
});

it("keeps the organization of a Platform connection when its universe changes", async () => {
  const { universe, env } = await fixture({ discovery: platformDiscovery("personalKey") });
  await universe("universe", "use", "one");
  expect((await readConnections(env)).connections.work).toMatchObject({ universe: ONE, organizationId: "organization-a" });
});

it("creates a universe with its settings, and names it", async () => {
  const { universe, deployment } = await fixture();
  const before = Date.now();
  expect(await universe("universe", "create", "--id", NEW, "--handle", "research", "--expires-in", "2h", "--metadata", "team=a=b", "--metadata", "purpose=test", "--name", "Research"))
    .toBe(`${NEW}  research\n`);
  const [create, configure] = deployment.requests.slice(-2);
  expect(create).toMatchObject({ method: "POST", path: "/api/v1/universes", body: { universeId: NEW, handle: "research", protected: false, metadata: { team: "a=b", purpose: "test" } } });
  const { expiresAtMs } = create!.body as { expiresAtMs: number };
  expect(expiresAtMs - before).toBeGreaterThanOrEqual(7_200_000);
  expect(expiresAtMs - before).toBeLessThan(7_260_000);
  expect(configure).toMatchObject({ method: "PUT", path: `/api/v1/universes/${NEW}/configuration`, body: { displayName: "Research" } });

  // An existing universe keeps its settings, its name included.
  const again = JSON.parse(await universe("universe", "create", "--id", NEW, "--name", "Other", "--json")) as object;
  expect(again).toMatchObject({ created: false, universe: { universeId: NEW, displayName: "Research" } });

  const random = JSON.parse(await universe("universe", "create", "--protected", "--json")) as object;
  expect(random).toMatchObject({ created: true, universe: { protected: true, universeId: expect.stringMatching(/^[0-9a-f-]{36}$/) as string } });
});

it("refuses values it cannot use before it sends anything", async () => {
  const { universe, deployment } = await fixture();
  for (const args of [["--id", "one"], ["--expires-in", "0"], ["--expires-in", "5y"], ["--expires-in", "99999999999999w"], ["--metadata", "=x"], ["--protected", "maybe"]]) {
    await expect(universe("universe", "create", ...args)).rejects.toMatchObject({ code: "commander.invalidArgument" });
  }
  expect(deployment.requests).toEqual([]);
});

it("does not create universes through Platform", async () => {
  const { universe, deployment } = await fixture({ discovery: platformDiscovery("personalKey") });
  await expect(universe("universe", "create", "--handle", "research")).rejects.toThrow("belongs to an organization");
  expect(deployment.requests.every(({ method }) => method === "GET")).toBe(true);
});

it("reads a universe as a record or as JSON", async () => {
  const { universe } = await fixture();
  const record = await universe("universe", "read", "one");
  expect(record).toContain(`Universe id: ${ONE}\nHandle: one\n`);
  expect(record).toContain("Metadata:\n  (none)\n");
  expect(JSON.parse(await universe("universe", "read", "one", "--json"))).toMatchObject({ universeId: ONE, handle: "one" });
  await expect(universe("universe", "read", "unknown")).rejects.toMatchObject({ status: 404 });
});
