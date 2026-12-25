import { mkdir, readdir, readFile, stat, symlink, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { expect, it } from "vitest";
import { connectCommand, developmentName } from "../src/commands/connect.js";
import { readConnections } from "../src/connection.js";
import { ONE, platformDiscovery, run, startDeployment, temporaryHome, TWO, type RunOptions } from "./deployment.js";

const connect = (args: string[], options: RunOptions) => run(connectCommand, args, options);
const tokens = ["lsr_fixture", "lsr_other"];

it("adds, selects, lists and forgets a connection", async () => {
  const deployment = await startDeployment({ tokens });
  const { config, env } = await temporaryHome();
  expect(await connect(["connect", "list"], { env })).toBe("No saved connections. Use connect add or connect dev.\n");
  expect(await connect(["connect", "add", "work", "--url", deployment.url, "--token-stdin"], { env, stdin: "lsr_fixture\n" }))
    .toBe("Saved work. Select it with `lightspeed connect use work`.\n");
  const [credential] = await readdir(join(config, "credentials"));
  const entry = {
    endpoint: deployment.endpoint, single: false, credentialKind: "runtimeToken", serverKind: "runtime", allowInsecureHttp: false,
    credentialFile: join(config, "credentials", credential!), ownedCredential: true,
  };
  expect(JSON.parse(await readFile(join(config, "connections.json"), "utf8"))).toEqual({ selected: null, connections: { work: entry } });
  expect(await readFile(entry.credentialFile, "utf8")).toBe("lsr_fixture");
  expect(await connect(["connect", "list"], { env })).toBe(`  NAME  DEPLOYMENT\n  work  ${deployment.endpoint}\n`);

  expect(await connect(["connect", "use", "work"], { env })).toBe("Selected work\n");
  expect(await connect(["connections", "list"], { env })).toBe(`  NAME  DEPLOYMENT\n* work  ${deployment.endpoint}\n`);
  expect(JSON.parse(await connect(["connect", "list", "--json"], { env }))).toEqual([{
    name: "work", endpoint: deployment.endpoint, selected: true, universe: null, organizationId: null, single: false, serverKind: "runtime", authentication: "runtimeToken",
  }]);

  await expect(connect(["connect", "add", "work", "--url", deployment.url, "--single"], { env })).rejects.toThrow("already exists");
  expect(await connect(["connect", "remove", "work"], { env })).toBe("Forgot work; remote credential was not revoked.\n");
  expect(await readConnections(env)).toEqual({ selected: null, connections: {} });
  expect(await readdir(join(config, "credentials"))).toEqual([]);
  for (const command of ["use", "remove"]) await expect(connect(["connect", command, "work"], { env })).rejects.toThrow("Unknown connection work.");
});

it("prints JSON on every subcommand, wherever the flag stands", async () => {
  const { url } = await startDeployment();
  const { env } = await temporaryHome();
  const json = async (...args: string[]) => JSON.parse(await connect(args, { env })) as unknown;
  expect(await json("connect", "add", "local", "--url", url, "--single", "--json")).toEqual({ connection: "local", selected: false });
  expect(await json("connect", "--json", "use", "local")).toEqual({ connection: "local", selected: true });
  expect(await json("connect", "remove", "--json", "local")).toEqual({ removed: "local", keyRevoked: false });
  expect(await json("connect", "--json", "list")).toEqual([]);
});

it("imports a token file without owning it", async () => {
  const deployment = await startDeployment({ tokens });
  const { dir, config, env } = await temporaryHome();
  const file = join(dir, "token");
  await writeFile(file, "lsr_fixture\n", { mode: 0o600 });
  await mkdir(join(dir, "linked"));
  await symlink(dir, join(dir, "linked", "home"));
  await connect(["connect", "add", "work", "--url", deployment.url, "--token-file", join(dir, "linked/home/token")], { env });
  expect((await readConnections(env)).connections.work).toMatchObject({ credentialFile: file, ownedCredential: false });
  await writeFile(file, "lsr_other");
  await connect(["connect", "use", "work"], { env });
  expect(deployment.requests.at(-1)!.authorization).toBe("Bearer lsr_other");
  await connect(["connect", "remove", "work"], { env });
  expect((await stat(file)).isFile()).toBe(true);
  expect(await readdir(config)).toEqual(["connections.json"]);
  await expect(connect(["--token-file", file, "connect", "list"], { env })).rejects.toThrow("--token-file applies to requests");
});

it("takes the credential from exactly one place", async () => {
  const { url, requests } = await startDeployment({ tokens });
  const { env } = await temporaryHome();
  const add = (args: string[], stdin?: string) => connect(["connect", "add", "work", "--url", url, ...args], { env: { ...env, WORK_TOKEN: "lsr_other" }, stdin });
  await expect(add([])).rejects.toThrow("No terminal to ask for the credential. Use --token-stdin, --token-file or --token-env.");
  await expect(add(["--single", "--token-stdin"])).rejects.toThrow("Choose one of");
  await expect(add(["--token-env", "WORK_TOKEN", "--token-file", "/token"])).rejects.toThrow("Choose one of");
  await expect(add(["--token-env", "MISSING"])).rejects.toThrow("MISSING is not set.");
  await expect(add(["--token-stdin"], " \n")).rejects.toThrow("The credential is empty.");
  await expect(add(["--token-stdin"], "x".repeat(4097))).rejects.toThrow("too long to save");
  await expect(connect(["connect", "add", "work", "--url", "http://remote.example", "--single"], { env })).rejects.toThrow("needs HTTPS");
  expect(requests).toEqual([]);
  await add(["--token-env", "WORK_TOKEN"]);
  expect(requests.map(({ authorization }) => authorization)).toEqual(["Bearer lsr_other"]);
});

it("saves nothing that did not verify or cannot be saved", async () => {
  const refused = await startDeployment({ tokens: ["lsr_different"] });
  const workload = await startDeployment({ tokens, discovery: platformDiscovery("federated") });
  const { config, env } = await temporaryHome();
  await expect(connect(["connect", "add", "work", "--url", refused.url, "--token-stdin"], { env, stdin: "lsr_fixture" })).rejects.toThrow("[credential redacted]");
  await expect(connect(["connect", "add", "work", "--url", workload.url, "--token-stdin"], { env, stdin: "lsr_fixture" })).rejects.toThrow("rotates and cannot be saved");
  await expect(stat(config)).rejects.toThrow("ENOENT");
});

it("saves a universe as its UUID", async () => {
  const { url } = await startDeployment({ tokens });
  const { env } = await temporaryHome();
  await connect(["--universe", "one", "connect", "add", "work", "--url", url, "--token-stdin"], { env, stdin: "lsr_fixture" });
  expect((await readConnections(env)).connections.work!.universe).toBe(ONE);
  await expect(connect(["--universe", "unknown", "connect", "add", "next", "--url", url, "--token-stdin"], { env, stdin: "lsr_fixture" }))
    .rejects.toThrow("Cannot resolve universe unknown to save it: unknown universe.");
});

it("shows what the effective connection is and whom it acts as", async () => {
  const { url, endpoint } = await startDeployment({ tokens });
  const { env } = await temporaryHome();
  const variables = { ...env, LIGHTSPEED_API_URL: url, LIGHTSPEED_API_TOKEN: "lsr_fixture" };
  expect(await connect(["--universe", "one", "connect", "status"], { env: variables })).toBe([
    "Connection: environment", `  Deployment: ${endpoint}`, "  Server: Runtime", "  Authentication: RuntimeToken", "  Organization: none selected", "  Runtime token: fixture",
    "", "Selected universe:", "  Handle: one", `  UUID: ${ONE}`, "",
  ].join("\n"));
  expect(JSON.parse(await connect(["connect", "status", "--json"], { env: variables }))).toEqual({
    connection: null, endpoint, selectedUniverse: null, activeUniverse: { universeId: null, handle: null }, caller: { single: false, tokenName: "fixture" },
    serverKind: "runtime", principal: null, authentication: "runtimeToken", organizationId: null,
  });

  const platform = await startDeployment({ tokens, discovery: platformDiscovery("personalKey"), restricted: "Not for\u001b[2J you" });
  await connect(["--universe", TWO, "connect", "add", "work", "--url", platform.url, "--token-stdin"], { env, stdin: "lsr_fixture" });
  const status = await connect(["--connection", "work", "connect", "status"], { env });
  expect(status).toContain("  Server: Platform\n  Authentication: PlatformApiKey\n  Organization: none selected\n  Principal: Ada (user, ada)\n  Deployment permissions: manageVaults\n\n");
  expect(status).toContain(`  Handle: unavailable (Not for\\u{1b}[2J you)\n  UUID: ${TWO}\n`);
  expect(JSON.parse(await connect(["--connection", "work", "connect", "status", "--json"], { env }))).toMatchObject({
    connection: "work", selectedUniverse: TWO, activeUniverse: { universeId: TWO, handle: null, unavailableReason: "Not for\u001b[2J you" }, authentication: "platformApiKey",
  });
});

it("imports the development connection of a checkout under a name made from its address", async () => {
  expect(developmentName("http://www.example.com/")).toBe("dev-fcde3c85-2270-590f-9e7c-ee003d65e0e2");
  const { url } = await startDeployment({ tokens });
  const { dir, env } = await temporaryHome();
  await expect(connect(["connect", "dev"], { env, cwd: dir })).rejects.toThrow("No development connection.");
  const nested = join(dir, "checkout", "crates");
  const files = join(dir, "checkout", ".lightspeed/cli");
  await mkdir(nested, { recursive: true });
  await mkdir(files, { recursive: true });
  await writeFile(join(files, "cli.token"), "lsr_fixture", { mode: 0o600 });
  const development = { endpoint: url, single: false, credentialKind: "runtimeToken", serverKind: "runtime", credentialFile: join(files, "cli.token"), ownedCredential: true, universe: ONE, addedLater: true };
  await writeFile(join(files, "connection.json"), JSON.stringify(development));
  const name = developmentName(join(files, "connection.json"));
  expect(await connect(["connect", "dev"], { env, cwd: nested })).toBe(`Selected ${name}\n`);
  expect(await readConnections(env)).toEqual({ selected: name, connections: { [name]: { ...development, ownedCredential: false } } });

  // Importing again keeps the universe chosen since, and never owns the checkout's token.
  const saved = await readConnections(env);
  await writeFile(join(dir, "config/connections.json"), JSON.stringify({ ...saved, connections: { [name]: { ...saved.connections[name], universe: TWO } } }));
  expect(JSON.parse(await connect(["connect", "dev", "--json"], { env, cwd: nested }))).toEqual({ connection: name, selected: true });
  expect((await readConnections(env)).connections[name]!.universe).toBe(TWO);
  await connect(["connect", "remove", name], { env });
  expect((await stat(join(files, "cli.token"))).isFile()).toBe(true);
});
