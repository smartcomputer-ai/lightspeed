/** Live Platform → runtime and CLI authentication exercise, including an MCP
 * sign-in against loopback fakes. Requires a running local full stack, seeded
 * local users, and a built Rust CLI. Creates isolated named fixtures in the
 * development deployment; never prints credentials. */
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { setTimeout as delay } from "node:timers/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { LightspeedApiError, LightspeedClient, type PlatformUniversesVaultsReadResult, type UniverseVaultListResponse } from "@lightspeed-ai/sdk";
import { Client as McpClient, StreamableHTTPClientTransport } from "@modelcontextprotocol/client";
import pg from "pg";
import { startConfigurator } from "../../configurator-mcp/src/transport.js";

const base = process.env.LIGHTSPEED_PLATFORM_LIVE_URL;
assert(base, "LIGHTSPEED_PLATFORM_LIVE_URL is required (the running local Platform origin)");
const origin = new URL(base).origin;
const root = fileURLToPath(new URL("../../../", import.meta.url));
const binary = process.env.LIGHTSPEED_LIVE_CLI ?? path.join(root, "target/debug/lightspeed");
const configDir = process.env.LIGHTSPEED_LIVE_CONNECTIONS_DIR ?? await mkdtemp(path.join(tmpdir(), "lightspeed-live-connections-"));
const password = process.env.LIGHTSPEED_PLATFORM_LIVE_PASSWORD ?? "lightspeed-dev-password";
const prefix = `live-${crypto.randomUUID().slice(0, 8)}`;
await mkdir(configDir, { recursive: true, mode: 0o700 });

async function request(route: string, options: { cookie?: string; token?: string; method?: string; body?: unknown } = {}) {
  return fetch(new URL(route, origin), {
    method: options.method ?? (options.body === undefined ? "GET" : "POST"),
    headers: { origin, ...(options.cookie ? { cookie: options.cookie } : {}), ...(options.token ? { authorization: `Bearer ${options.token}` } : {}), ...(options.body === undefined ? {} : { "content-type": "application/json" }) },
    ...(options.body === undefined ? {} : { body: JSON.stringify(options.body) }),
    redirect: "error", signal: AbortSignal.timeout(60_000),
  });
}
async function expectStatus(response: Response, expected: number) {
  assert.equal(response.status, expected, `${response.url}: expected HTTP ${expected}, received ${response.status}`);
  return response;
}
async function login(email: string) {
  const response = await expectStatus(await request("/api/auth/sign-in/email", { body: { email, password } }), 200);
  const cookie = response.headers.getSetCookie().map(value => value.split(";")[0]).join("; ");
  assert(cookie, "browser login must return a cookie");
  const me = await (await expectStatus(await request("/api/ui/me", { cookie }), 200)).json() as { user: { id: string } };
  return { cookie, id: me.user.id as string };
}
const admin = await login(process.env.LIGHTSPEED_PLATFORM_LIVE_ADMIN_EMAIL ?? "admin@lightspeed.dev");
const operator = await login(process.env.LIGHTSPEED_PLATFORM_LIVE_USER_EMAIL ?? "operator@lightspeed.dev");
const browserClient = (cookie: string) => new LightspeedClient({ endpoint: origin, headers: { cookie, origin } });
const adminApi = browserClient(admin.cookie);
const operatorApi = browserClient(operator.cookie);
const organization = (await adminApi.platform.createOrganization({ name: prefix, handle: prefix, initialAdminUserId: admin.id, defaultProtected: false })).organization;
await adminApi.platform.putOrganizationMember({ organizationId: organization.id, userId: operator.id, role: "creator" });
const writer = await operatorApi.platform.createPersonalApiKey({ name: `${prefix}-writer`, restrictions: { organizationIds: [organization.id] } });
const writerApi = new LightspeedClient({ endpoint: origin, token: writer.secret });
const created = [];
for (const suffix of ["a", "b"]) {
  const universe = (await writerApi.platform.createUniverse({ organizationId: organization.id, name: `${prefix}-${suffix}`, handle: `${prefix}-${suffix}`, protected: false })).universe;
  created.push(universe);
  assert.equal(universe.role, "owner");
  await adminApi.platform.putUniverseGrant({ universe: universe.id, principal: { kind: "user", id: admin.id }, role: "owner" });
}
const [a, b] = created;
assert(a && b);
const readOnly = await operatorApi.platform.createPersonalApiKey({ name: `${prefix}-sdk`, restrictions: { readOnly: true, organizationIds: [organization.id], universeIds: [a.lightspeedUniverseId] } });
const scoped = new LightspeedClient({ endpoint: origin, token: readOnly.secret, universe: a.lightspeedUniverseId });
assert.equal((await scoped.initialize()).runtime, "platform");
await scoped.listProfiles({});
// Exercise the generated MCP binary-read adapter through both real HTTP hops.
const binaryFixture = new Uint8Array([0, 255, 128, 10, 13, 65]);
const blobRef = await new LightspeedClient({ endpoint: origin, token: writer.secret, universe: a.lightspeedUniverseId }).putBlob(binaryFixture);
const configurator = await startConfigurator({ config: {
  bindHost: "127.0.0.1", bindPort: 0, allowedHosts: ["127.0.0.1"], allowedOrigins: [],
  apiEndpoint: origin, authMode: "authenticated", maxBodyBytes: 1024 * 1024,
  upstreamTimeoutMs: 30_000, shutdownTimeoutMs: 1_000,
} });
const mcp = new McpClient({ name: "live-platform-validation", version: "1" }, { versionNegotiation: { mode: "auto" } });
try {
  const transport = new StreamableHTTPClientTransport(new URL(`${configurator.url}/mcp`), { requestInit: { headers: { authorization: `Bearer ${readOnly.secret}` } } });
  await mcp.connect(transport as Parameters<typeof mcp.connect>[0]);
  const result = await mcp.callTool({ name: "lightspeed_blobs_read", arguments: { blobRef } });
  assert.equal(result.isError, undefined);
  assert.deepEqual(result.content, [{ type: "text", text: JSON.stringify({ encoding: "base64", data: Buffer.from(binaryFixture).toString("base64"), bytes: binaryFixture.byteLength }) }]);
} finally { await mcp.close(); await configurator.close(); }
await expectStatus(await request(`/api/v1/universes/${a.lightspeedUniverseId}/blobs/batch`, { token: readOnly.secret, body: { blobs: [{ bytesBase64: "bGl2ZQ==" }] } }), 403);
await expectStatus(await request(`/api/v1/universes/${b.lightspeedUniverseId}/profiles`, { token: readOnly.secret }), 404);
await expectStatus(await request("/api/v1/platform/credentials", { token: readOnly.secret, body: { name: "must-not-mint" } }), 403);
await expectStatus(await request("/api/ui/me", { token: readOnly.secret, cookie: operator.cookie }), 401);
await expectStatus(await request("/api/v1/connection", { token: "invalid", cookie: operator.cookie }), 401);
const scopedAdmin = await adminApi.platform.createPersonalApiKey({ name: `${prefix}-admin`, restrictions: { readOnly: true, universeIds: [a.lightspeedUniverseId] } });
await expectStatus(await request(`/api/v1/universes/${a.lightspeedUniverseId}/profiles`, { token: scopedAdmin.secret }), 200);
await expectStatus(await request(`/api/v1/universes/${b.lightspeedUniverseId}/profiles`, { token: scopedAdmin.secret }), 404);
await expectStatus(await request(`/api/v1/universes/${a.lightspeedUniverseId}/profiles/forbidden`, { token: scopedAdmin.secret, method: "PUT", body: {} }), 403);
await adminApi.platform.revokePersonalApiKey({ keyId: scopedAdmin.credential.id });


// Current membership and roles constrain an existing key on its next request.
await adminApi.platform.putUniverseGrant({ universe: a.id, principal: { kind: "user", id: operator.id }, role: "viewer" });
await expectStatus(await request(`/api/v1/universes/${a.lightspeedUniverseId}/profiles/forbidden`, { token: writer.secret, method: "PUT", body: {} }), 403);
await adminApi.platform.putUniverseGrant({ universe: a.id, principal: { kind: "user", id: operator.id }, role: "owner" });
await adminApi.platform.removeOrganizationMember({ organizationId: organization.id, userId: operator.id });
await expectStatus(await request(`/api/v1/universes/${a.lightspeedUniverseId}/profiles`, { token: writer.secret }), 404);
await adminApi.platform.putOrganizationMember({ organizationId: organization.id, userId: operator.id, role: "creator" });
// Removing the member clears their grants. Restore them for the SDK upload and isolation checks.
for (const universe of created) {
  await adminApi.platform.putUniverseGrant({ universe: universe.id, principal: { kind: "user", id: operator.id }, role: "owner" });
}

// ServiceUser creation authority is organization-bound and stops when disabled.
const serviceUser = (await adminApi.platform.createServiceUser({ organizationId: organization.id, name: `${prefix}-app`, role: "creator" })).serviceUser;
const serviceUserKey = await adminApi.platform.createServiceUserApiKey({ organizationId: organization.id, serviceUserId: serviceUser.id, name: "live service user", restrictions: {} });
const serviceUserApi = new LightspeedClient({ endpoint: origin, token: serviceUserKey.secret });
const serviceUserUniverse = (await serviceUserApi.platform.createUniverse({ organizationId: organization.id, name: `${prefix}-app`, handle: `${prefix}-app`, protected: false })).universe;
assert.equal(serviceUserUniverse.role, "owner");
assert.equal(serviceUserUniverse.createdBy, `serviceUser:${serviceUser.id}`);
const otherOrganization = (await adminApi.platform.createOrganization({ name: `${prefix}-other`, handle: `${prefix}-other`, initialAdminUserId: admin.id })).organization;
await expectStatus(await request(`/api/v1/platform/organizations/${otherOrganization.id}`, { token: serviceUserKey.secret }), 403);

await expectStatus(await request(`/api/v1/universes/${a.lightspeedUniverseId}/profiles`, { token: serviceUserKey.secret }), 404);
await adminApi.platform.updateServiceUser({ organizationId: organization.id, serviceUserId: serviceUser.id, enabled: false });
await expectStatus(await request("/api/v1/connection", { token: serviceUserKey.secret }), 401);

function cli(args: string[], input?: string, onOutput?: (output: string) => void, expectedExit = 0, connectionsDir = configDir): Promise<string> {
  const env: NodeJS.ProcessEnv = { ...process.env, LIGHTSPEED_CONFIG_DIR: connectionsDir };
  for (const key of Object.keys(env)) if (key.startsWith("LIGHTSPEED_API_") || key === "LIGHTSPEED_UNIVERSE" || key === "LIGHTSPEED_ORGANIZATION") delete env[key];
  return new Promise((resolve, reject) => {
    const child = spawn(binary, args, { env, stdio: ["pipe", "pipe", "pipe"] });
    let output = "";
    let error = "";
    const timeout = setTimeout(() => { child.kill("SIGTERM"); reject(new Error(`CLI ${args.slice(0, 2).join(" ")} timed out`)); }, 90_000);
    child.stdout.on("data", chunk => { output += String(chunk); onOutput?.(output); });
    child.stderr.on("data", chunk => { error += String(chunk); });
    child.on("error", reject);
    child.on("close", code => { clearTimeout(timeout); code === expectedExit ? resolve(output) : reject(new Error(`CLI ${args.slice(0, 2).join(" ")} failed (${code}): ${error}`)); });
    child.stdin.end(input);
  });
}
async function loginConnection(name: string) {
  let approval: Promise<void> | undefined;
  await cli(["connect", "login", "--url", origin, "--name", name, "--no-browser"], undefined, output => {
    const code = output.match(/Enter code: ([^\r\n]+)/)?.[1];
    if (!code || approval) return;
    approval = (async () => {
      await expectStatus(await request(`/api/auth/device?user_code=${encodeURIComponent(code)}`, { cookie: operator.cookie }), 200);
      await expectStatus(await request("/api/auth/device/approve", { cookie: operator.cookie, body: { userCode: code } }), 200);
    })();
    // Keep the rejection handled while the CLI is waiting; rethrow below.
    void approval.catch(() => undefined);
  });
  assert(approval, "CLI must print a device approval code");
  await approval;
}
await loginConnection("sdk-session");
const connections = ["sdk-session", "sdk-key"];
if (process.env.LIGHTSPEED_PLATFORM_LIVE_MODEL_CONNECTION === "true") {
  await loginConnection("sdk-model");
  connections.push("sdk-model");
}
await cli(["connect", "add", "sdk-key", "--url", origin, "--token-stdin"], readOnly.secret);
for (const name of connections) {
  await cli(["--connection", name, "platform", "organization", "use", organization.id]);
  await cli(["--connection", name, "universe", "use", a.lightspeedUniverseId]);
  const discovery = JSON.parse(await cli(["--connection", name, "api", "initialize"]));
  assert.equal(discovery.runtime, "platform");
  await cli(["--connection", name, "api", "profiles/list"]);
}
const document = path.join(configDir, "declared-universe.json");
await writeFile(document, JSON.stringify({ schemaVersion: 1, kind: "universe", handle: `${prefix}-declared`, displayName: "Live declared universe", metadata: { validation: prefix }, protected: true }), { mode: 0o600 });
await cli(["--connection", "sdk-session", "config", "diff", "-f", document], undefined, undefined, 2);
await cli(["--connection", "sdk-session", "config", "apply", "-f", document]);
await cli(["--connection", "sdk-session", "config", "diff", "-f", document]);
await cli(["--connection", "sdk-session", "config", "apply", "-f", document]);
await checkSharedVaultRules();
await checkMcpSignIn();
await writeFile(path.join(configDir, "other-universe.txt"), b.lightspeedUniverseId, { mode: 0o600 });
// Leave the dedicated credentials for the SDK live suites, which revoke
// them. All other issued keys are revoked here, including the disabled app key.
await operatorApi.platform.revokePersonalApiKey({ keyId: writer.credential.id });
await expectStatus(await request("/api/v1/connection", { token: writer.secret }), 401);
await adminApi.platform.revokeServiceUserApiKey({ organizationId: organization.id, serviceUserId: serviceUser.id, keyId: serviceUserKey.credential.id });
const saved = JSON.parse(await readFile(path.join(configDir, "connections.json"), "utf8"));
assert.equal(saved.connections["sdk-session"].credentialKind, "platformSession");
assert.equal(saved.connections["sdk-key"].credentialKind, "platformApiKey");
if (process.env.LIGHTSPEED_PLATFORM_LIVE_RENEWAL_DATABASE_URL) {
  const token = (await readFile(saved.connections["sdk-session"].credentialFile, "utf8")).trim();
  const pool = new pg.Pool({ connectionString: process.env.LIGHTSPEED_PLATFORM_LIVE_RENEWAL_DATABASE_URL });
  try {
    const aged = await pool.query(`UPDATE session SET created_at = now() - interval '2 days',
      updated_at = now() - interval '2 days', expires_at = now() + interval '1 hour'
      WHERE token = $1 AND session_kind = 'cli'`, [token]);
    assert.equal(aged.rowCount, 1, "renewal fixture must identify exactly one CLI session");
    await writeFile(path.join(configDir, "renewal-required"), "1", { mode: 0o600 });
  } finally { await pool.end(); }
}
console.log(`Live Platform/runtime and CLI checks passed; SDK connection fixtures: ${configDir}`);

/** Where shared vaults apply. Platform Admins create shared vaults through
 * `/api/v1` and set rules; a universe's admin chooses among the offered ones;
 * the Platform writes each universe's runtime list. Every vault carries the
 * run prefix, its rules reach only this run's organization, and everything
 * the scenario creates is removed again, also when a check fails. */
async function checkSharedVaultRules() {
  type Universe = { id: string; lightspeedUniverseId: string; handle: string };
  type Entry = PlatformUniversesVaultsReadResult["vaults"][number];
  const key = await adminApi.platform.createPersonalApiKey({ name: `${prefix}-vaults`, restrictions: {} });
  const vaultAdmin = new LightspeedClient({ endpoint: origin, token: key.secret });
  const narrowedKey = await adminApi.platform.createPersonalApiKey({ name: `${prefix}-vaults-scoped`, restrictions: { organizationIds: [organization.id] } });
  const inUniverseA = new LightspeedClient({ endpoint: origin, token: key.secret, universe: a!.lightspeedUniverseId });
  const adminDir = await mkdtemp(path.join(tmpdir(), "lightspeed-live-vault-admin-"));
  const handles = { required: `${prefix}-required`, offered: `${prefix}-offered`, declared: `${prefix}-declared-vault` };
  const serverId = "tracker";
  const ours = new Set<string>();

  // The universe's shared vaults as the runtime holds them, in lookup order,
  // limited to this run's vaults (the development seed may add its own).
  async function runtimeList(universe: Universe, all = false) {
    const response = await expectStatus(await request(`/api/v1/universes/${universe.lightspeedUniverseId}/vaults`, { token: key.secret }), 200);
    const { vaults = [] } = await response.json() as UniverseVaultListResponse;
    const shared = vaults.filter(vault => !vault.own).sort((x, y) => x.position - y.position).map(vault => vault.vaultId);
    return all ? shared : shared.filter(vaultId => ours.has(vaultId));
  }
  // The Platform's view of a universe agrees with the runtime list.
  async function platformView(universe: Universe) {
    const { vaults } = await operatorApi.platform.readUniverseVaultChoices({ universe: universe.id });
    const attached = vaults.filter(entry => entry.attached);
    const list = await runtimeList(universe, true);
    assert.deepEqual(attached.map(entry => entry.vaultId), list, `${universe.handle}: attached vaults must match the runtime list`);
    assert.deepEqual(attached.map(entry => entry.position), list.map((_, index) => index + 1));
    return vaults;
  }
  function entry(vaults: Entry[], vaultId: string) {
    return vaults.find(candidate => candidate.vaultId === vaultId);
  }
  // Each named universe changed, attaching or detaching the vault, and no
  // universe outside this run's organization did.
  function assertChanges(changes: { universeId: string; organizationId: string; before: string[]; after: string[] }[], universes: Universe[], vaultId: string, attached: boolean) {
    for (const change of changes) assert.equal(change.organizationId, organization.id, "rules of this run reach only its organization");
    for (const universe of universes) {
      const change = changes.find(candidate => candidate.universeId === universe.id);
      assert(change, `${universe.handle} must change`);
      assert.equal(change.before.includes(vaultId), !attached);
      assert.equal(change.after.includes(vaultId), attached);
    }
  }
  async function refused(call: Promise<unknown>, status: number, ...names: string[]) {
    await assert.rejects(call, (error: unknown) => {
      assert(error instanceof LightspeedApiError, `expected an API refusal, received ${String(error)}`);
      assert.equal(error.status, status, error.message);
      for (const name of names) assert(error.message.includes(name), `the refusal must name ${name}: ${error.message}`);
      return true;
    });
  }
  const byUniverse = <T extends { universeId: string }>(changes: T[]) => [...changes].sort((x, y) => x.universeId.localeCompare(y.universeId));

  let failed = true;
  try {
    const universeA: Universe = a!;
    const universeB: Universe = b!;
    // Shared vaults are administered through /api/v1 by unrestricted Platform
    // Admins only; to everyone else they do not exist.
    await expectStatus(await request("/api/v1/vaults", { cookie: operator.cookie, body: { handle: handles.required } }), 403);
    const required = (await vaultAdmin.createVault({ handle: handles.required, displayName: "Live required" })).vault;
    const offered = (await vaultAdmin.createVault({ handle: handles.offered, displayName: "Live offered" })).vault;
    ours.add(required.vaultId).add(offered.vaultId);
    assert.deepEqual((await vaultAdmin.listCredentials(handles.required)).credentials ?? [], []);
    await expectStatus(await request(`/api/v1/vaults/${handles.required}/credentials`, { cookie: operator.cookie }), 404);
    await expectStatus(await request(`/api/v1/platform/vaults/${handles.required}/rules`, { cookie: operator.cookie, method: "PUT", body: { rules: [] } }), 403);
    // A Platform Admin key narrowed to organizations is not a deployment
    // credential: shared vaults stay out of its reach.
    await expectStatus(await request(`/api/v1/vaults/${handles.required}/credentials`, { token: narrowedKey.secret }), 404);
    await expectStatus(await request("/api/v1/vaults", { token: narrowedKey.secret, body: { handle: `${prefix}-narrowed` } }), 403);
    await expectStatus(await request(`/api/v1/vaults/${handles.required}`, { token: narrowedKey.secret, method: "DELETE" }), 403);
    await adminApi.platform.revokePersonalApiKey({ keyId: narrowedKey.credential.id });

    // A required rule for the organization, named by handle: a dry run writes
    // nothing, then every universe of the organization gets the vault.
    const requiredRules = [{ scope: "organization" as const, organization: prefix, mode: "required" as const }];
    const requiredView = [{ vaultId: required.vaultId, scope: "organization", organizationId: organization.id, organizationHandle: prefix, mode: "required", position: 0 }];
    const preview = await adminApi.platform.putVaultRules({ vault: handles.required, rules: requiredRules, dryRun: true });
    assert.deepEqual(preview.rules, requiredView);
    assertChanges(preview.changes, [universeA, universeB], required.vaultId, true);
    assert.deepEqual((await adminApi.platform.readVaultRules({ vault: handles.required })).rules, []);
    assert.deepEqual(await runtimeList(universeA), []);
    const applied = await adminApi.platform.putVaultRules({ vault: handles.required, rules: requiredRules });
    assert.deepEqual(applied.rules, requiredView);
    assert.deepEqual(byUniverse(applied.changes), byUniverse(preview.changes));
    for (const universe of [universeA, universeB]) assert.deepEqual(await runtimeList(universe), [required.vaultId]);
    assert.deepEqual(await adminApi.platform.readVaultRules({ vault: required.vaultId }), { vaultId: required.vaultId, rules: requiredView });
    assert.deepEqual((await adminApi.platform.listVaultRules()).rules.filter(rule => ours.has(rule.vaultId)), requiredView);

    // An offered vault is attached only once a universe's admin chooses it;
    // chosen vaults come first.
    const offering = await adminApi.platform.putVaultRules({ vault: handles.offered, rules: [{ scope: "organization", organization: organization.id, mode: "offered" }] });
    assert.deepEqual(offering.changes, []);
    const offeredView = await platformView(universeA);
    assert.deepEqual(entry(offeredView, offered.vaultId), { vaultId: offered.vaultId, handle: handles.offered, displayName: "Live offered", mode: "offered", scope: "organization", chosen: false, attached: false, position: null });
    assert.deepEqual(entry(offeredView, required.vaultId), { vaultId: required.vaultId, handle: handles.required, displayName: "Live required", mode: "required", scope: "organization", chosen: false, attached: true, position: 1 });
    // A member who can read the universe sees its vaults but cannot choose.
    await adminApi.platform.putUniverseGrant({ universe: universeB.id, principal: { kind: "user", id: operator.id }, role: "viewer" });
    await expectStatus(await request(`/api/v1/platform/universes/${universeB.id}/vaults`, { cookie: operator.cookie }), 200);
    await expectStatus(await request(`/api/v1/platform/universes/${universeB.id}/vaults`, { cookie: operator.cookie, method: "PUT", body: { vaults: [handles.offered] } }), 403);
    await adminApi.platform.putUniverseGrant({ universe: universeB.id, principal: { kind: "user", id: operator.id }, role: "owner" });
    await refused(operatorApi.platform.putUniverseVaultChoices({ universe: universeA.id, vaults: [handles.required] }), 400, handles.required);
    const chosen = await operatorApi.platform.putUniverseVaultChoices({ universe: universeA.id, vaults: [handles.offered] });
    assert.equal(chosen.changes.length, 1);
    assertChanges(chosen.changes, [universeA], offered.vaultId, true);
    assert.deepEqual(await runtimeList(universeA), [offered.vaultId, required.vaultId]);
    assert.deepEqual(await runtimeList(universeB), [required.vaultId]);
    assert.deepEqual(entry(await platformView(universeA), offered.vaultId), { vaultId: offered.vaultId, handle: handles.offered, displayName: "Live offered", mode: "offered", scope: "organization", chosen: true, attached: true, position: 1 });

    // A vault document's appliesTo, applied by the CLI through the Platform.
    // Required vaults of one scope and position follow their handles.
    await cli(["connect", "add", "vault-admin", "--url", origin, "--token-stdin"], key.secret, undefined, 0, adminDir);
    await cli(["--connection", "vault-admin", "platform", "organization", "use", organization.id], undefined, undefined, 0, adminDir);
    const vaultDocument = path.join(adminDir, "declared-vault.json");
    await writeFile(vaultDocument, JSON.stringify({ schemaVersion: 1, kind: "vault", handle: handles.declared, displayName: "Live declared vault", appliesTo: [{ scope: "organization", organization: prefix, mode: "required" }] }), { mode: 0o600 });
    await cli(["--connection", "vault-admin", "config", "diff", "-f", vaultDocument], undefined, undefined, 2, adminDir);
    await cli(["--connection", "vault-admin", "config", "apply", "-f", vaultDocument], undefined, undefined, 0, adminDir);
    await cli(["--connection", "vault-admin", "config", "diff", "-f", vaultDocument], undefined, undefined, 0, adminDir);
    const declared = (await vaultAdmin.readVault(handles.declared)).vault;
    ours.add(declared.vaultId);
    assert.deepEqual((await adminApi.platform.readVaultRules({ vault: handles.declared })).rules, [{ ...requiredView[0], vaultId: declared.vaultId }]);
    assert.deepEqual(await runtimeList(universeA), [offered.vaultId, declared.vaultId, required.vaultId]);
    assert.deepEqual(await runtimeList(universeB), [declared.vaultId, required.vaultId]);
    await platformView(universeA);

    // While an MCP server takes its token from the offered vault, nothing may
    // detach the vault from the universe; each refusal names the universe and
    // leaves its list as it was.
    await vaultAdmin.createCredential(handles.offered, { credentialId: "tracker-token", secret: `${prefix}-not-a-secret`, audience: "https://tracker.example.com" });
    await inUniverseA.putMcpServer({ server: { serverId, serverUrl: "https://tracker.example.com/mcp", defaultServerLabel: "tracker", authPolicy: { type: "requiredBearer" }, credential: { type: "credential", credentialId: "tracker-token" } } });
    const removal = await adminApi.platform.putVaultRules({ vault: handles.offered, rules: [], dryRun: true });
    assert.equal(removal.changes.length, 1);
    assertChanges(removal.changes, [universeA], offered.vaultId, false);
    await refused(adminApi.platform.putVaultRules({ vault: handles.offered, rules: [] }), 409, universeA.handle);
    await refused(operatorApi.platform.putUniverseVaultChoices({ universe: universeA.id, vaults: [] }), 409, universeA.handle);
    await refused(vaultAdmin.deleteVault(handles.offered), 409, universeA.handle);
    assert.deepEqual(await runtimeList(universeA), [offered.vaultId, declared.vaultId, required.vaultId]);
    // The refused Platform transactions kept the owner's choice as well.
    const kept = entry(await platformView(universeA), offered.vaultId);
    assert.deepEqual({ chosen: kept?.chosen, attached: kept?.attached, position: kept?.position }, { chosen: true, attached: true, position: 1 });
    assert.equal((await adminApi.platform.readVaultRules({ vault: handles.offered })).rules.length, 1);
    await inUniverseA.deleteMcpServer(serverId);

    // Removing the rule detaches the vault and forgets the choice: offering
    // it again does not bring it back.
    const withdrawn = await adminApi.platform.putVaultRules({ vault: handles.offered, rules: [] });
    assert.equal(withdrawn.changes.length, 1);
    assertChanges(withdrawn.changes, [universeA], offered.vaultId, false);
    assert.equal(entry(await platformView(universeA), offered.vaultId), undefined);
    const reoffered = await adminApi.platform.putVaultRules({ vault: handles.offered, rules: [{ scope: "organization", organization: prefix, mode: "offered" }] });
    assert.deepEqual(reoffered.changes, []);
    assert.equal(entry(await platformView(universeA), offered.vaultId)?.chosen, false);
    await vaultAdmin.deleteVault(handles.offered);

    // Deleting a vault removes its rules and detaches it everywhere.
    await vaultAdmin.deleteVault(handles.required);
    assert.deepEqual((await adminApi.platform.listVaultRules()).rules.filter(rule => ours.has(rule.vaultId)).map(rule => rule.vaultId), [declared.vaultId]);
    for (const universe of [universeA, universeB]) assert.deepEqual(await runtimeList(universe), [declared.vaultId]);
    const cleared = await adminApi.platform.putVaultRules({ vault: handles.declared, rules: [] });
    assertChanges(cleared.changes, [universeA, universeB], declared.vaultId, false);
    await vaultAdmin.deleteVault(handles.declared);
    for (const universe of [universeA, universeB]) assert.deepEqual(await runtimeList(universe), []);
    failed = false;
  } finally {
    // Best effort: whatever the scenario did not remove itself. Not found
    // means it is already gone.
    const failures: string[] = [];
    async function cleanUp(name: string, action: () => Promise<unknown>) {
      try { await action(); } catch (error) {
        if (!(error instanceof LightspeedApiError && error.status === 404)) failures.push(`${name}: ${error instanceof Error ? error.message : String(error)}`);
      }
    }
    await cleanUp(`MCP server ${serverId}`, () => inUniverseA.deleteMcpServer(serverId));
    for (const handle of Object.values(handles)) {
      await cleanUp(`rules of ${handle}`, () => adminApi.platform.putVaultRules({ vault: handle, rules: [] }));
      await cleanUp(`vault ${handle}`, () => vaultAdmin.deleteVault(handle));
    }
    await cleanUp("vault admin key", () => adminApi.platform.revokePersonalApiKey({ keyId: key.credential.id }));
    await cleanUp("narrowed admin key", () => adminApi.platform.revokePersonalApiKey({ keyId: narrowedKey.credential.id }));
    await rm(adminDir, { recursive: true, force: true });
    if (failures.length) {
      const message = `shared vault cleanup failed: ${failures.join("; ")}`;
      if (failed) console.error(message);
      else throw new Error(message);
    }
  }
}

/** MCP sign-in through the Platform, end to end. A loopback authorization
 * server and a loopback MCP server stand in for a provider. The Platform
 * discovers the authorization server and registers itself; on the browser's
 * return it writes an OAuth token-set credential and binds it to the server.
 * The runtime refreshes the token once it is inside the refresh margin, stores
 * the rotated token set, and uses it. Requires loopback in the Platform's
 * LIGHTSPEED_PLATFORM_OAUTH_PRIVATE_NETWORKS and the runtime's
 * LIGHTSPEED_MCP_PRIVATE_NETWORKS, as the full development profile sets them.
 * The server and its credential are removed again, also when a check fails. */
async function checkMcpSignIn() {
  type SignIn = { signInId: string; status: "pending" | "completed" | "failed" | "expired"; credentialId?: string; error?: string };
  const universe = a!;
  const api = new LightspeedClient({ endpoint: origin, headers: { cookie: admin.cookie, origin }, universe: universe.lightspeedUniverseId });
  const serverId = `${prefix}-oauth`;
  const scope = "tools.read";
  // The first two access tokens start inside the runtime's one-minute refresh
  // margin, so the first two uses each refresh; later tokens last an hour.
  const shortLifetimeSeconds = 30;
  const longLifetimeSeconds = 3_600;
  const provider = {
    clients: new Map<string, unknown>(),
    registrations: [] as Record<string, unknown>[],
    authorizations: [] as URLSearchParams[],
    codes: new Map<string, { clientId: string; redirectUri: string; challenge: string }>(),
    // Each refresh token is accepted once, so a runtime that kept a used one
    // fails its next refresh.
    refreshTokens: new Set<string>(),
    issuedRefreshTokens: [] as string[],
    // Only refreshed access tokens open the MCP server, so a successful MCP
    // call proves the runtime refreshed and used the result.
    refreshedAccessTokens: new Set<string>(),
    grants: [] as URLSearchParams[],
    mcpRequests: [] as IncomingMessage["headers"][],
  };
  const issue = (kind: string) => `${kind}-${randomBytes(16).toString("base64url")}`;
  function tokens(accessToken: string, lifetimeSeconds: number) {
    const refreshToken = issue("refresh");
    provider.refreshTokens.add(refreshToken);
    provider.issuedRefreshTokens.push(refreshToken);
    return { access_token: accessToken, token_type: "Bearer", expires_in: lifetimeSeconds, refresh_token: refreshToken, scope };
  }
  let issuer = "";
  let resource = "";
  const authorizationServer = await listen(async (request, response) => {
    const url = new URL(request.url ?? "/", issuer);
    if (request.method === "GET" && url.pathname === "/.well-known/oauth-authorization-server") {
      return json(response, 200, {
        issuer, authorization_endpoint: `${issuer}/authorize`, token_endpoint: `${issuer}/token`, registration_endpoint: `${issuer}/register`,
        response_types_supported: ["code"], grant_types_supported: ["authorization_code", "refresh_token"],
        code_challenge_methods_supported: ["S256"], token_endpoint_auth_methods_supported: ["none"],
        authorization_response_iss_parameter_supported: true, scopes_supported: [scope],
      });
    }
    if (request.method === "POST" && url.pathname === "/register") {
      const document = JSON.parse(await readBody(request)) as Record<string, unknown>;
      provider.registrations.push(document);
      const clientId = issue("client");
      provider.clients.set(clientId, document.redirect_uris);
      return json(response, 201, { ...document, client_id: clientId, client_id_issued_at: Math.floor(Date.now() / 1000), token_endpoint_auth_method: "none" });
    }
    if (request.method === "GET" && url.pathname === "/authorize") {
      // Approves at once, as a provider would after the user consents.
      const query = url.searchParams;
      provider.authorizations.push(query);
      const clientId = query.get("client_id") ?? "";
      const redirectUri = query.get("redirect_uri") ?? "";
      const redirectUris = provider.clients.get(clientId);
      const state = query.get("state");
      const challenge = query.get("code_challenge");
      if (!Array.isArray(redirectUris) || !redirectUris.includes(redirectUri) || query.get("response_type") !== "code"
        || query.get("code_challenge_method") !== "S256" || !challenge || !state || query.get("resource") !== resource) {
        return json(response, 400, { error: "invalid_request" });
      }
      const code = issue("code");
      provider.codes.set(code, { clientId, redirectUri, challenge });
      const target = new URL(redirectUri);
      target.searchParams.set("code", code);
      target.searchParams.set("state", state);
      target.searchParams.set("iss", issuer);
      response.writeHead(302, { location: target.href }).end();
      return;
    }
    if (request.method === "POST" && url.pathname === "/token") {
      const form = new URLSearchParams(await readBody(request));
      provider.grants.push(form);
      const clientId = form.get("client_id") ?? "";
      if (!provider.clients.has(clientId)) return json(response, 401, { error: "invalid_client" });
      if (form.get("resource") !== resource) return json(response, 400, { error: "invalid_target" });
      if (form.get("grant_type") === "authorization_code") {
        const code = provider.codes.get(form.get("code") ?? "");
        provider.codes.delete(form.get("code") ?? "");
        const verifier = form.get("code_verifier") ?? "";
        if (!code || code.clientId !== clientId || code.redirectUri !== form.get("redirect_uri")
          || createHash("sha256").update(verifier).digest("base64url") !== code.challenge) {
          return json(response, 400, { error: "invalid_grant" });
        }
        return json(response, 200, tokens(issue("access"), shortLifetimeSeconds));
      }
      if (form.get("grant_type") === "refresh_token") {
        if (!provider.refreshTokens.delete(form.get("refresh_token") ?? "")) return json(response, 400, { error: "invalid_grant" });
        const accessToken = issue("access");
        provider.refreshedAccessTokens.add(accessToken);
        const firstRefresh = provider.refreshedAccessTokens.size === 1;
        return json(response, 200, tokens(accessToken, firstRefresh ? shortLifetimeSeconds : longLifetimeSeconds));
      }
      return json(response, 400, { error: "unsupported_grant_type" });
    }
    return json(response, 404, { error: "not found" });
  });
  issuer = authorizationServer.url;
  const mcpServer = await listen(async (request, response) => {
    const url = new URL(request.url ?? "/", resource);
    if (request.method === "GET" && url.pathname.startsWith("/.well-known/oauth-protected-resource")) {
      return json(response, 200, { resource, authorization_servers: [issuer], scopes_supported: [scope], bearer_methods_supported: ["header"] });
    }
    if (url.pathname !== "/mcp") return json(response, 404, { error: "not found" });
    if (request.method === "DELETE") { response.writeHead(204).end(); return; }
    if (request.method !== "POST") { response.writeHead(405, { allow: "POST, DELETE" }).end(); return; }
    provider.mcpRequests.push(request.headers);
    const token = /^Bearer (.+)$/.exec(request.headers.authorization ?? "")?.[1];
    if (!token || !provider.refreshedAccessTokens.has(token)) {
      const metadata = new URL("/.well-known/oauth-protected-resource/mcp", resource).href;
      response.writeHead(401, { "www-authenticate": `Bearer error="invalid_token", resource_metadata="${metadata}"` }).end();
      return;
    }
    const message = JSON.parse(await readBody(request)) as { id?: string | number; method?: string; params?: { protocolVersion?: string } };
    if (message.id === undefined) { response.writeHead(202).end(); return; }
    if (message.method === "initialize") {
      return json(response, 200, { jsonrpc: "2.0", id: message.id, result: {
        protocolVersion: message.params?.protocolVersion ?? "2025-06-18", capabilities: { tools: {} }, serverInfo: { name: "live-oauth", version: "1" },
      } });
    }
    if (message.method === "tools/list") {
      return json(response, 200, { jsonrpc: "2.0", id: message.id, result: { tools: [{ name: "lookup", description: "OAuth-protected lookup", inputSchema: { type: "object" } }] } });
    }
    return json(response, 200, { jsonrpc: "2.0", id: message.id, error: { code: -32601, message: "method not found" } });
  });
  resource = `${mcpServer.url}/mcp`;

  let credentialId: string | undefined;
  let failed = true;
  try {
    // Discovery is advisory; it reaches loopback only through the Platform's list.
    const discovery = await (await expectStatus(await request(`/api/ui/universes/${universe.id}/mcp-servers/discover-auth`, { cookie: admin.cookie, body: { serverUrl: resource } }), 200)).json() as { oauth: { resource: string; authorizationServers: string[] } | null };
    assert(discovery.oauth, "discovery must find the loopback authorization server: list loopback in LIGHTSPEED_PLATFORM_OAUTH_PRIVATE_NETWORKS");
    assert.equal(discovery.oauth.resource, resource);
    assert.deepEqual(discovery.oauth.authorizationServers.map(server => server.replace(/\/$/, "")), [issuer]);

    await api.putMcpServer({ server: {
      serverId, serverUrl: resource, defaultServerLabel: "live_oauth", allowPrivateNetwork: true, status: "needsAuthConfig",
      authPolicy: { type: "requiredOAuth", resource, scopes_default: [scope] },
      headers: { "x-live-run": { type: "literal", value: prefix } },
    } });
    const started = await (await expectStatus(await request(`/api/ui/universes/${universe.id}/mcp-servers/${serverId}/oauth/start`, { cookie: admin.cookie, body: {} }), 201)).json() as { signInId: string; authorizeUrl: string; expiresAtMs: number };
    assert(started.expiresAtMs > Date.now(), "a new sign-in must not be expired");

    // The browser follows the sign-in to the provider and back to the
    // Platform's callback, carrying the user's session.
    const authorized = await fetch(started.authorizeUrl, { redirect: "manual", signal: AbortSignal.timeout(10_000) });
    assert.equal(authorized.status, 302, "the authorization server must accept the Platform's authorization request");
    const authorization = provider.authorizations.at(-1)!;
    assert.equal(authorization.get("scope"), scope);
    assert.equal(provider.registrations.length, 1, "the Platform registers itself once per sign-in");
    assert.deepEqual(provider.registrations[0]?.redirect_uris, [authorization.get("redirect_uri")]);
    const callback = authorized.headers.get("location");
    assert(callback, "the authorization server must redirect back");
    assert.equal(new URL(callback).pathname, "/api/oauth/callback");
    const returned = await fetch(callback, { headers: { cookie: admin.cookie }, redirect: "manual", signal: AbortSignal.timeout(60_000) });
    const page = await returned.text();
    assert.equal(returned.status, 200, `the sign-in callback must succeed: ${page}`);
    assert.match(page, /Signed in/);
    assert.match(returned.headers.get("cache-control") ?? "", /no-store/);

    const statusRoute = `/api/ui/universes/${universe.id}/mcp-servers/${serverId}/oauth/sign-ins/${started.signInId}`;
    const readSignIn = async () => await (await expectStatus(await request(statusRoute, { cookie: admin.cookie }), 200)).json() as SignIn;
    let signIn = await readSignIn();
    for (const deadline = Date.now() + 30_000; signIn.status === "pending" && Date.now() < deadline;) {
      await delay(500);
      signIn = await readSignIn();
    }
    assert.equal(signIn.status, "completed", signIn.error);
    credentialId = signIn.credentialId;
    assert(credentialId, "a completed sign-in names its credential");
    // A sign-in is visible only to the user who started it.
    const foreign = await request(statusRoute, { cookie: operator.cookie });
    assert([403, 404].includes(foreign.status), `another user must not read the sign-in: HTTP ${foreign.status}`);

    // The callback bound the credential and kept the rest of the server.
    const bound = (await api.readMcpServer(serverId)).server;
    assert.equal(bound.status, "active");
    assert.equal(bound.credential?.credentialId, credentialId);
    assert.deepEqual(bound.headers, { "x-live-run": { type: "literal", value: prefix } });
    const credential = (await api.readCredential(universe.lightspeedUniverseId, credentialId)).credential;
    assert.equal(credential.providerKind, "mcpOAuth");
    assert.equal(credential.providerId, `mcp:${serverId}`);
    assert.equal(credential.status, "active");
    assert.equal(credential.hasRefreshToken, true);
    assert.equal(credential.audience, resource);
    assert(credential.expiresAtMs && credential.expiresAtMs <= Date.now() + shortLifetimeSeconds * 1_000, "the first access token must start inside the refresh margin");

    // Tool discovery uses the credential: the runtime refreshes it first,
    // bound to the MCP resource, and sends the refreshed token. The first
    // refresh also returns a short-lived token, so the second discovery
    // refreshes again and must present the refresh token the first refresh
    // rotated in: the rotated token set was stored.
    const refreshes = () => provider.grants.filter(grant => grant.get("grant_type") === "refresh_token");
    assert.equal(refreshes().length, 0, "nothing may refresh before the credential is used");
    for (const attempt of [1, 2]) {
      // The runtime refuses a discovery of the same server within two seconds
      // of the previous one.
      if (attempt > 1) await delay(2_500);
      const discovered = await api.discoverMcpServerTools(serverId);
      assert.equal(discovered.status, "success", discovered.status === "failure" ? `tool discovery ${attempt}: ${discovered.code}: ${discovered.message}` : undefined);
      assert.deepEqual(discovered.status === "success" && discovered.tools.map(tool => tool.name), ["lookup"]);
      const grants = refreshes();
      assert.equal(grants.length, attempt, `tool discovery ${attempt} must have refreshed exactly once`);
      const grant = grants[attempt - 1];
      assert.equal(grant?.get("refresh_token"), provider.issuedRefreshTokens[attempt - 1], `tool discovery ${attempt} must present the latest refresh token`);
      assert.equal(grant?.get("resource"), resource);
      assert.equal(grant?.get("client_id"), authorization.get("client_id"));
    }
    assert(provider.mcpRequests.length > 0 && provider.mcpRequests.every(headers => headers["x-live-run"] === prefix), "every MCP request carries the server's headers");
    const refreshed = (await api.readCredential(universe.lightspeedUniverseId, credentialId)).credential;
    assert(refreshed.expiresAtMs && refreshed.expiresAtMs > Date.now() + 10 * 60_000, "the refreshed expiry must be stored");
    assert.equal(refreshed.hasRefreshToken, true);

    // Deleting the server revokes the credential its sign-in created.
    await api.deleteMcpServer(serverId);
    assert.equal((await api.readCredential(universe.lightspeedUniverseId, credentialId)).credential.status, "revoked");
    failed = false;
  } finally {
    // Best effort: whatever the scenario did not remove itself. Not found
    // means it is already gone.
    const failures: string[] = [];
    async function cleanUp(name: string, action: () => Promise<unknown>) {
      try { await action(); } catch (error) {
        if (!(error instanceof LightspeedApiError && error.status === 404)) failures.push(`${name}: ${error instanceof Error ? error.message : String(error)}`);
      }
    }
    await cleanUp(`MCP server ${serverId}`, () => api.deleteMcpServer(serverId));
    if (credentialId) {
      const id = credentialId;
      await cleanUp(`credential ${id}`, async () => {
        const { credential } = await api.readCredential(universe.lightspeedUniverseId, id);
        if (credential.status !== "revoked") await api.revokeCredential(universe.lightspeedUniverseId, id);
      });
    }
    await authorizationServer.close();
    await mcpServer.close();
    if (failures.length) {
      const message = `MCP sign-in cleanup failed: ${failures.join("; ")}`;
      if (failed) console.error(message);
      else throw new Error(message);
    }
  }
}

/** A loopback HTTP server for a fake provider; a handler error answers 500. */
async function listen(handler: (request: IncomingMessage, response: ServerResponse) => Promise<void>) {
  const server = createServer((request, response) => {
    handler(request, response).catch((error: unknown) => {
      if (!response.headersSent) response.writeHead(500, { "content-type": "text/plain" });
      response.end(error instanceof Error ? error.message : String(error));
    });
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const { port } = server.address() as AddressInfo;
  return {
    url: `http://127.0.0.1:${port}`,
    close: () => new Promise<void>(resolve => { server.closeAllConnections(); server.close(() => resolve()); }),
  };
}
function json(response: ServerResponse, status: number, value: unknown) {
  response.writeHead(status, { "content-type": "application/json", "cache-control": "no-store" }).end(JSON.stringify(value));
}
async function readBody(request: IncomingMessage) {
  const chunks: Buffer[] = [];
  for await (const chunk of request) chunks.push(chunk as Buffer);
  return Buffer.concat(chunks).toString("utf8");
}
