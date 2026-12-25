import { chmod, mkdir, readFile, rename, rm, stat, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { join } from "node:path";
import { expect, it, onTestFinished } from "vitest";
import {
  configDir, deploymentEndpoint, openConnection, openUnverified, parseUuid, readConnections, readCredential, resolveUniverse, saveCredential, startupWait,
  universeStatus, updateConnections, verifyConnection, waitForStartup, type SavedConnection,
} from "../src/connection.js";
import { CliError } from "../src/output.js";
import { ONE, platformDiscovery, startDeployment, temporaryHome, TWO, type Deployment } from "./deployment.js";

const TOKENS = ["lsr_saved", "lsr_ambient", "lsr_file"];

async function save(env: NodeJS.ProcessEnv, name: string, { endpoint }: Pick<Deployment, "endpoint">, extra: Partial<SavedConnection> = {}) {
  const credentialFile = await saveCredential(env, "lsr_saved");
  const entry: SavedConnection = { endpoint, single: false, credentialKind: "runtimeToken", serverKind: "runtime", credentialFile, ownedCredential: true, ...extra };
  await updateConnections(env, saved => ({ selected: name, connections: { ...saved.connections, [name]: entry } }));
  return entry;
}

const authorizations = ({ requests }: Deployment) => [...new Set(requests.map(({ authorization }) => authorization))];

it("opens the selected connection and lets the environment and flags override it in order", async () => {
  const [saved, other] = [await startDeployment({ tokens: TOKENS }), await startDeployment({ tokens: TOKENS })];
  const { dir, env } = await temporaryHome();
  await save(env, "saved", saved, { universe: ONE });
  expect(await openConnection({}, env)).toMatchObject({ name: "saved", endpoint: saved.endpoint, serverKind: "runtime", credentialKind: "runtimeToken", universe: ONE });

  const ambient = { ...env, LIGHTSPEED_API_URL: other.url, LIGHTSPEED_API_TOKEN: " lsr_ambient\n", LIGHTSPEED_UNIVERSE: "from-environment" };
  const overridden = await openConnection({}, ambient);
  expect(overridden).toMatchObject({ endpoint: other.endpoint, universe: "from-environment" });
  expect(overridden.name).toBeUndefined();
  expect(await openConnection({ apiUrl: saved.url, universe: "from-flag" }, ambient)).toMatchObject({ name: "saved", endpoint: saved.endpoint, universe: "from-flag" });
  expect(authorizations(other)).toEqual(["Bearer lsr_ambient"]);

  const file = join(dir, "token");
  await writeFile(file, "lsr_file\n");
  await expect(openConnection({ tokenFile: file }, ambient)).rejects.toThrow("Choose either an API token or an API token file.");
  await openConnection({ tokenFile: file }, { ...env, LIGHTSPEED_API_URL: other.url });
  expect(other.requests.at(-1)!.authorization).toBe("Bearer lsr_file");
});

it("ignores the environment for a named connection, which excludes a token file", async () => {
  const [saved, other] = [await startDeployment({ tokens: TOKENS }), await startDeployment({ tokens: TOKENS })];
  const { env } = await temporaryHome();
  await save(env, "saved", saved);
  const ambient = { ...env, LIGHTSPEED_API_URL: other.url, LIGHTSPEED_API_TOKEN: "lsr_ambient", LIGHTSPEED_UNIVERSE: "elsewhere" };
  expect((await openConnection({ connection: "saved" }, ambient)).universe).toBeUndefined();
  expect(authorizations(saved)).toEqual(["Bearer lsr_saved"]);
  expect(other.requests).toEqual([]);
  await expect(openConnection({ connection: "saved", tokenFile: "/token" }, env)).rejects.toThrow("cannot be combined with --token-file");
  await expect(openConnection({ connection: "missing" }, env)).rejects.toThrow("Unknown connection missing.");
});

it("never sends a saved credential to an overridden endpoint", async () => {
  const [saved, other] = [await startDeployment({ tokens: TOKENS }), await startDeployment({ tokens: TOKENS })];
  const { env } = await temporaryHome();
  await save(env, "saved", saved, { universe: ONE });
  await expect(openConnection({ connection: "saved", apiUrl: other.url }, { ...env, LIGHTSPEED_API_TOKEN: "lsr_ambient" })).rejects.toThrow("Unknown credential");
  await expect(openConnection({}, { ...env, LIGHTSPEED_API_URL: other.url })).rejects.toThrow("Unknown credential");
  expect(authorizations(other)).toEqual([undefined]);
  expect(saved.requests).toEqual([]);
});

it("uses a replacement token when the saved one is lost", async () => {
  const deployment = await startDeployment({ tokens: TOKENS });
  const { env } = await temporaryHome();
  const { credentialFile } = await save(env, "saved", deployment, { universe: ONE });
  await rm(credentialFile!);
  await expect(openConnection({}, env)).rejects.toThrow(CliError);
  expect(deployment.requests).toEqual([]);
  expect(await openConnection({}, { ...env, LIGHTSPEED_API_TOKEN: "lsr_ambient" })).toMatchObject({ name: "saved", universe: ONE });
});

it("connects from the environment alone, also where there is no home directory", async () => {
  const deployment = await startDeployment({ tokens: TOKENS });
  expect(await openConnection({}, { LIGHTSPEED_API_URL: deployment.url, LIGHTSPEED_API_TOKEN: "lsr_ambient" })).toMatchObject({ endpoint: deployment.endpoint });
  await expect(openConnection({}, {})).rejects.toThrow("No deployment connection");
  await expect(openConnection({ connection: "production" }, { LIGHTSPEED_API_URL: deployment.url })).rejects.toThrow("Set LIGHTSPEED_CONFIG_DIR or HOME");
  await expect(updateConnections({}, saved => saved)).rejects.toThrow("Set LIGHTSPEED_CONFIG_DIR or HOME");
});

it("reads a token file again for every request", async () => {
  const deployment = await startDeployment({ tokens: TOKENS });
  const { dir, env } = await temporaryHome();
  const file = join(dir, "token");
  await writeFile(file, "lsr_file\n", { mode: 0o644 });
  const { client } = await openConnection({ apiUrl: deployment.url, tokenFile: file }, env);
  await writeFile(`${file}.next`, "lsr_ambient");
  await rename(`${file}.next`, file);
  await client.listUniverses();
  expect(authorizations(deployment)).toEqual(["Bearer lsr_file", "Bearer lsr_ambient"]);
  await rm(file);
  await expect(client.listUniverses()).rejects.toThrow(`Cannot read the API token file ${file}`);
});

it("requires HTTPS except on loopback or with a saved permission for that endpoint", async () => {
  for (const url of ["http://remote.example", "http://10.0.0.1/api/v1", "http://127.example.com"]) expect(() => deploymentEndpoint(url)).toThrow("needs HTTPS");
  for (const url of ["https://key@example.org", "https://example.org/api/v1?secret=x", "https://example.org/#x", "ftp://example.org", "nonsense"]) {
    expect(() => deploymentEndpoint(url)).toThrow("without credentials");
  }
  for (const url of ["http://127.0.0.1:18080", "http://[::1]/api/v1", "http://localhost", "https://remote.example"]) expect(deploymentEndpoint(url)).toMatch(/\/api\/v1$/);
  expect(deploymentEndpoint("https://example.test/team/")).toBe("https://example.test/team/api/v1");
  expect(deploymentEndpoint("https://example.test/team/api/v1/")).toBe("https://example.test/team/api/v1");
  expect(deploymentEndpoint("http://remote.example", true)).toBe("http://remote.example/api/v1");

  const { env } = await temporaryHome();
  await save(env, "saved", { endpoint: "http://remote.example/api/v1" });
  await expect(openConnection({}, env)).rejects.toThrow("needs HTTPS");
  await save(env, "saved", { endpoint: "http://remote.example/api/v1" }, { allowInsecureHttp: true });
  await expect(openConnection({ apiUrl: "http://other.example" }, env)).rejects.toThrow("needs HTTPS");
});

it("adopts the default universe unless something is selected or an organization is", async () => {
  const single = await startDeployment();
  const { env } = await temporaryHome();
  expect(await openConnection({ apiUrl: single.url }, env)).toMatchObject({ credentialKind: "none", universe: ONE });
  expect(await openConnection({ apiUrl: single.url, universe: "two" }, env)).toMatchObject({ universe: "two" });

  const platform = await startDeployment({ tokens: TOKENS, discovery: platformDiscovery("personalKey", { defaultUniverse: TWO }) });
  const kinds = { serverKind: "platform", credentialKind: "platformApiKey" } as const;
  await save(env, "platform", platform, kinds);
  expect(await openConnection({}, env)).toMatchObject({ ...kinds, universe: TWO });
  await save(env, "platform", platform, { ...kinds, organizationId: "organization-a" });
  for (const variables of [env, { ...env, LIGHTSPEED_API_TOKEN: "lsr_ambient" }]) {
    const connection = await openConnection({}, variables);
    expect(connection).toMatchObject({ ...kinds, organizationId: "organization-a" });
    expect(connection.universe).toBeUndefined();
  }

  const workload = platformDiscovery("federated", { defaultUniverse: TWO });
  Object.assign((workload.platform as { principal: object }).principal, { kind: "deploymentWorkload" });
  const { url } = await startDeployment({ tokens: TOKENS, discovery: workload });
  const connection = await openConnection({ apiUrl: url }, { LIGHTSPEED_API_TOKEN: "lsr_ambient" });
  expect(connection.credentialKind).toBe("federated");
  expect(connection.universe).toBeUndefined();
});

it("refuses a deployment that does not match the connection", async () => {
  const { env } = await temporaryHome();
  const single = await startDeployment();
  await expect(openConnection({ apiUrl: single.url }, { LIGHTSPEED_API_TOKEN: "lsr_ambient" })).rejects.toThrow("takes no credentials");
  const next = await startDeployment({ discovery: { contractRevision: "2" } });
  await expect(openConnection({ apiUrl: next.url }, env)).rejects.toThrow("contract revision");
  const open = await startDeployment({ discovery: platformDiscovery("session") });
  await expect(openConnection({ apiUrl: open.url }, env)).rejects.toThrow("requires authentication");
  await expect(openConnection({ apiUrl: open.url }, { LIGHTSPEED_API_TOKEN: "lsr_ambient" })).rejects.toThrow("Use a Platform API key");
  const runtime = await startDeployment({ tokens: TOKENS });
  await save(env, "saved", runtime, { serverKind: "platform", credentialKind: "platformApiKey" });
  await expect(openConnection({}, env)).rejects.toThrow("does not match deployment discovery");
  await save(env, "saved", runtime, { organizationId: "organization-a" });
  await expect(openConnection({}, { ...env, LIGHTSPEED_API_TOKEN: "lsr_ambient" })).rejects.toThrow("cannot select a Platform organization");
});

it("says that a deployment cannot be reached, and why", async () => {
  await expect(openConnection({ apiUrl: "http://127.0.0.1:1" }, {})).rejects.toThrow(/^Cannot reach http:\/\/127\.0\.0\.1:1\/api\/v1: /);
});

it("keeps credentials out of errors", async () => {
  const deployment = await startDeployment({ tokens: [] });
  const { env } = await temporaryHome();
  await save(env, "saved", deployment);
  for (const [variables, secret] of [[env, "lsr_saved"], [{ LIGHTSPEED_API_TOKEN: "lsr_ambient" }, "lsr_ambient"]] as const) {
    const error = await openConnection({ apiUrl: deployment.url }, variables).catch((error: unknown) => error);
    expect(error).toMatchObject({ status: 401, message: "Unknown credential Bearer [credential redacted]" });
    expect(JSON.stringify(error)).not.toContain(secret);
  }
  await expect(openConnection({ apiUrl: deployment.url }, { LIGHTSPEED_API_TOKEN: "lsr one\u0001" })).rejects.toThrow(/^The credential contains characters/);
});

it("saves files that only their owner can read, and no secret in the metadata", async () => {
  const deployment = await startDeployment({ tokens: TOKENS });
  const { config, env } = await temporaryHome();
  const { credentialFile } = await save(env, "saved", deployment);
  const mode = async (path: string) => (await stat(path)).mode & 0o777;
  expect([await mode(config), await mode(join(config, "credentials")), await mode(join(config, "connections.json")), await mode(credentialFile!)]).toEqual([0o700, 0o700, 0o600, 0o600]);
  expect(await readFile(join(config, "connections.json"), "utf8")).not.toContain("lsr_saved");
  await chmod(credentialFile!, 0o644);
  await expect(readCredential(credentialFile!)).rejects.toThrow("Run chmod 600");
  await expect(readCredential(join(config, "credentials"))).rejects.toThrow("must be a regular file");
  await expect(saveCredential({ LIGHTSPEED_CONFIG_DIR: credentialFile! }, "lsr_saved")).rejects.toThrow(/^Cannot write /);
});

it("finds the configuration directory", () => {
  expect(configDir({ LIGHTSPEED_CONFIG_DIR: "/a", XDG_CONFIG_HOME: "/b", HOME: "/c" })).toBe("/a");
  expect(configDir({ XDG_CONFIG_HOME: "/b", HOME: "/c" })).toBe("/b/lightspeed");
  expect(configDir({ HOME: "/c" })).toBe("/c/.config/lightspeed");
  expect(configDir({})).toBeUndefined();
});

it("keeps fields that it does not know as they are when another entry changes", async () => {
  const deployment = await startDeployment({ tokens: TOKENS });
  const { config, env } = await temporaryHome();
  const work = {
    endpoint: "https://platform.example/api/v1", single: false, credentialKind: "platformSession", serverKind: "platform",
    organizationId: "organization-a", allowInsecureHttp: false, credentialFile: "/home/ada/.config/lightspeed/credentials/session",
    ownedCredential: true, universe: ONE, addedLater: { nested: [1] },
  };
  const local = { endpoint: deployment.endpoint, single: false, credentialKind: "runtimeToken", serverKind: "runtime", allowInsecureHttp: false, credentialFile: await saveCredential(env, "lsr_saved"), ownedCredential: true };
  await writeFile(join(config, "connections.json"), JSON.stringify({ selected: null, connections: { local, work }, version: 3 }, null, 2));
  expect(await openConnection({ connection: "local" }, env)).toMatchObject({ name: "local" });
  await updateConnections(env, saved => ({ ...saved, selected: "local", connections: { ...saved.connections, local: { ...saved.connections.local!, universe: TWO } } }));
  expect(JSON.parse(await readFile(join(config, "connections.json"), "utf8"))).toEqual({
    selected: "local", connections: { local: { ...local, universe: TWO }, work }, version: 3,
  });
});

it("takes an organization for one command, and drops the universe selected in another one", async () => {
  const deployment = await startDeployment({ tokens: TOKENS, discovery: platformDiscovery("personalKey", { defaultUniverse: TWO }) });
  const { env } = await temporaryHome();
  const platform = { serverKind: "platform", credentialKind: "platformApiKey" } as const;
  await save(env, "saved", deployment, { ...platform, organizationId: "first", universe: ONE });
  const before = await readConnections(env);

  expect(await openConnection({}, env)).toMatchObject({ organizationId: "first", universe: ONE });
  expect(await openConnection({ organization: "first" }, env)).toMatchObject({ organizationId: "first", universe: ONE });
  const second = await openConnection({ organization: "second" }, { ...env, LIGHTSPEED_UNIVERSE: ONE });
  expect(second).toMatchObject({ name: "saved", organizationId: "second", universe: undefined });
  // Its client addresses no universe either.
  await expect(second.client.listSessions()).rejects.toThrow("universe must be a nonempty path identifier");
  expect(await openConnection({ organization: "second", universe: TWO }, env)).toMatchObject({ organizationId: "second", universe: TWO });
  // The deployment's suggestion may lie in another organization as well.
  const ambient = { LIGHTSPEED_API_URL: deployment.url, LIGHTSPEED_API_TOKEN: "lsr_ambient" };
  expect(await openConnection({}, ambient)).toMatchObject({ universe: TWO });
  expect((await openConnection({ organization: "second" }, ambient)).universe).toBeUndefined();
  await expect(openConnection({ organization: " " }, env)).rejects.toThrow("--organization must not be empty");
  await expect(openConnection({ universe: "" }, env)).rejects.toThrow("--universe must not be empty");
  expect(await readConnections(env)).toEqual(before);

  const runtime = await startDeployment({ tokens: TOKENS });
  await save(env, "runtime", runtime);
  await expect(openConnection({ organization: "first" }, env)).rejects.toThrow("cannot select a Platform organization");
  await expect(openConnection({ apiUrl: runtime.url, organization: "first" }, ambient)).rejects.toThrow("cannot select a Platform organization");
});

it("opens a connection without asking the deployment what it is", async () => {
  const deployment = await startDeployment({ tokens: TOKENS });
  const { env } = await temporaryHome();
  await save(env, "saved", deployment);
  await openUnverified({}, env);
  await openUnverified({ apiUrl: deployment.url }, { LIGHTSPEED_API_TOKEN: "lsr_ambient" });
  expect(deployment.requests).toEqual([]);
  await (await openUnverified({}, env)).listUniverses();
  expect(authorizations(deployment)).toEqual(["Bearer lsr_saved"]);
});

it("accepts a login session only where the caller keeps its renewals", async () => {
  const deployment = await startDeployment({ tokens: TOKENS, discovery: platformDiscovery("cliSession") });
  const session = { endpoint: deployment.endpoint, credential: "lsr_saved" };
  await expect(verifyConnection(session)).rejects.toThrow("A login session cannot be used as a token");
  expect(await verifyConnection({ ...session, onSessionToken: () => {} })).toMatchObject({ credentialKind: "platformSession" });
  const key = await startDeployment({ tokens: TOKENS, discovery: platformDiscovery("personalKey") });
  await expect(verifyConnection({ ...session, endpoint: key.endpoint, onSessionToken: () => {} })).rejects.toThrow("not a login session");
});

it("says that a connection is logged out", async () => {
  const { env } = await temporaryHome();
  await save(env, "saved", { endpoint: "https://platform.example/api/v1" }, { serverKind: "platform", credentialKind: "none", credentialFile: undefined });
  await expect(openConnection({}, env)).rejects.toThrow("The connection saved is logged out.");
});

/** Answers with these in turn, then not at all. */
async function startingServer(answers: [status: number, body?: string][]) {
  let requests = 0;
  const server = createServer((_request, response) => {
    const answer = answers[requests++];
    if (answer) response.writeHead(answer[0], { "content-type": "application/json" }).end(answer[1]);
  });
  await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as AddressInfo;
  const close = () => new Promise<void>(resolve => { server.close(() => resolve()); server.closeAllConnections(); });
  onTestFinished(close);
  return { url: `http://127.0.0.1:${port}`, count: () => requests, close };
}

it("waits for a deployment that is still starting, and no longer than allowed", async () => {
  const discovery = JSON.stringify({ runtime: "runtime", contractRevision: "1", caller: { single: true } });
  const open = (url: string) => (signal?: AbortSignal) => openConnection({ apiUrl: url }, {}, signal);
  const starting = await startingServer([[503], [200, discovery]]);
  expect(await waitForStartup(startupWait(5), open(starting.url))).toMatchObject({ serverKind: "runtime" });
  expect(starting.count()).toBe(2);

  // Refusals, and a busy deployment's own answer, are final. Without a wait nothing is repeated.
  const problem = (status: number, kind: string) => JSON.stringify({ type: "about:blank", title: "Refused", status, kind, detail: "Refused" });
  for (const [status, body] of [[401, problem(401, "unauthenticated")], [403, ""], [500, ""], [503, problem(503, "unavailable")]] as const) {
    const refusing = await startingServer([[status, body]]);
    await expect(waitForStartup(startupWait(5), open(refusing.url))).rejects.toMatchObject({ status });
    expect(refusing.count()).toBe(1);
  }
  await expect(waitForStartup(undefined, open((await startingServer([[503]])).url))).rejects.toMatchObject({ status: 503 });

  const closed = await startingServer([]);
  await closed.close();
  for (const url of [closed.url, (await startingServer([])).url]) {
    const started = Date.now();
    await expect(waitForStartup(startupWait(0.2), open(url))).rejects.toThrow("did not become available within 0.2 seconds");
    expect(Date.now() - started).toBeLessThan(1_000);
  }
});

it("refuses connections it cannot understand instead of replacing them", async () => {
  const { config, env } = await temporaryHome();
  await mkdir(config);
  for (const contents of ["{", "[]", "{}", '{"connections":{"a":{"endpoint":"https://a.example"}}}']) {
    await writeFile(join(config, "connections.json"), contents);
    await expect(readConnections(env)).rejects.toThrow("does not hold valid saved connections");
    await expect(updateConnections(env, saved => saved)).rejects.toThrow(CliError);
    expect(await readFile(join(config, "connections.json"), "utf8")).toBe(contents);
  }
});

it("reports the selection of a restricted key that may not read its universe", async () => {
  const deployment = await startDeployment({ tokens: TOKENS, restricted: "This key may not read universes" });
  const open = (universe?: string) => openConnection({ apiUrl: deployment.url, universe }, { LIGHTSPEED_API_TOKEN: "lsr_ambient" });
  const unavailableReason = "This key may not read universes";
  expect(await universeStatus(await open(ONE))).toEqual({ universeId: ONE, unavailableReason });
  expect(await universeStatus(await open("one"))).toEqual({ handle: "one", unavailableReason });
  expect(await universeStatus(await open())).toEqual({});
  await expect(resolveUniverse(await open(), "one")).rejects.toThrow("Cannot resolve universe one to save it: This key may not read universes. Use its UUID");
  expect(await resolveUniverse(await open(), ONE)).toBe(ONE);
});

it("recognizes a UUID in any case, with and without hyphens", () => {
  for (const value of ["6BA7B811-9DAD-11D1-80B4-00C04FD430C8", "6ba7b8119dad11d180b400c04fd430c8"]) expect(parseUuid(value)).toBe("6ba7b811-9dad-11d1-80b4-00c04fd430c8");
  for (const value of ["one", "6ba7b8119dad-11d1-80b4-00c04fd430c8", "6ba7b811-9dad-11d1-80b4-00c04fd430c"]) expect(parseUuid(value)).toBeUndefined();
});
