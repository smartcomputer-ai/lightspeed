import { afterAll, afterEach, beforeAll, beforeEach, expect, it, vi } from "vitest";
import { and, eq } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { PLATFORM_OPERATIONS, type PlatformOperationId } from "@lightspeed-ai/platform-shared";
import { HTTP_CONTRACT_REVISION, HTTP_OPERATIONS } from "@lightspeed-ai/sdk/server";
import { identityEnv, identityFixture, responseCookies } from "../test/identity-fixture.js";
import { workloadIssuer } from "../test/workload-issuer.js";
import { decodeHttpRequest } from "../../test/http-fixture.js";
import { federationConfig } from "./federation-config.js";
import { WorkloadFederation } from "./federation.js";

/// A directory synchronization bridge: a deployment workload holding
/// `manageMemberships` keeps the members of shared organizations and the
/// explicit grants on their universes in step with a company directory.

const subjects = {
  sync: "system:serviceaccount:lightspeed-directory:sync",
  provisioning: "system:serviceaccount:lightspeed-directory:provision",
  both: "system:serviceaccount:lightspeed-directory:bridge",
  vaults: "system:serviceaccount:lightspeed-config:vaults",
};
const workUniverseId = "11111111-1111-4111-8111-111111111111";
const personalUniverseId = "22222222-2222-4222-8222-222222222222";
const issuerUrl = "https://identity.example.test";

let issuer: Awaited<ReturnType<typeof workloadIssuer>>;
let fixture: Awaited<ReturnType<typeof identityFixture>>;
let cookie: string;
let forwarded: string[] = [];

beforeAll(async () => {
  issuer = await workloadIssuer();
  const federation = new WorkloadFederation(federationConfig.parse({
    issuers: [issuer.trusted],
    deploymentWorkloads: [
      { name: "membership-sync", issuer: "cluster", subject: subjects.sync, actions: ["manageMemberships"] },
      { name: "user-provisioning", issuer: "cluster", subject: subjects.provisioning, actions: ["provisionCompanyUsers"] },
      { name: "directory-bridge", issuer: "cluster", subject: subjects.both, actions: ["provisionCompanyUsers", "resetCompanyIdentities", "manageMemberships"] },
      { name: "vault-pipeline", issuer: "cluster", subject: subjects.vaults, actions: ["manageVaults"] },
    ],
  }));
  fixture = await identityFixture({ ...identityEnv, federation, lightspeedApiUrl: "https://runtime.example/api/v1", lightspeedApiToken: "membership-sync-runtime-token-1234567890" });
  cookie = responseCookies(await fixture.request("/api/auth/sign-in/email", { email: identityEnv.adminEmail, password: identityEnv.adminPassword }));
}, 30_000);
afterAll(async () => { await fixture?.postgres.close(); await issuer?.close(); });

let workId: string;
let personalWorkId: string;

/// Fresh organizations and people for every test, so each states its own starting point.
beforeEach(async () => {
  const db = fixture.db;
  await db.delete(schema.universeGrants);
  await db.delete(schema.universes);
  await db.delete(schema.member);
  await db.delete(schema.serviceUsers);
  await db.delete(schema.organization);
  await db.delete(schema.identityAudit);
  for (const id of ["alice", "bob", "pending", "suspended", "carol", "person"]) await db.delete(schema.user).where(eq(schema.user.id, id));
  await db.insert(schema.user).values([
    // A local account: usable.
    { id: "alice", name: "Alice", email: "alice@example.test", emailVerified: true },
    // A company account bound to its sign-in identity: usable.
    { id: "bob", name: "Bob", email: "bob@example.test", emailVerified: true, identitySource: "company", oidcIssuer: issuerUrl, oidcSubject: "bob", companyAdmitted: true },
    { id: "carol", name: "Carol", email: "carol@example.test", emailVerified: true, identitySource: "company", oidcIssuer: issuerUrl, oidcSubject: "carol", companyAdmitted: true },
    // Provisioned ahead of sign-in: unbound, so not yet able to act.
    { id: "pending", name: "Pending", email: "pending@example.test", identitySource: "company", externalId: "directory-pending", provisionedAt: new Date(), expectedIssuer: issuerUrl },
    { id: "suspended", name: "Suspended", email: "suspended@example.test", emailVerified: true, banned: true },
    { id: "person", name: "Person", email: "person@example.test", emailVerified: true },
  ]);
  await db.insert(schema.organization).values([
    { id: "organization-a", name: "A", slug: "a", createdAt: new Date() },
    { id: "organization-b", name: "B", slug: "b", createdAt: new Date() },
    { id: "personal-person", name: "Person", slug: "personal-person", personalUserId: "person", createdAt: new Date() },
  ]);
  await db.insert(schema.member).values([
    { id: crypto.randomUUID(), organizationId: "organization-a", userId: "alice", role: "admin", createdAt: new Date() },
    { id: crypto.randomUUID(), organizationId: "personal-person", userId: "person", role: "admin", createdAt: new Date() },
  ]);
  const [work] = await db.insert(schema.universes).values({ organizationId: "organization-a", name: "Work", handle: "work", lightspeedUniverseId: workUniverseId }).returning();
  workId = work!.id;
  await db.insert(schema.universeGrants).values({ universeId: workId, userId: "alice", role: "owner" });
  const [mine] = await db.insert(schema.universes).values({ organizationId: "personal-person", name: "Mine", handle: "mine", lightspeedUniverseId: personalUniverseId }).returning();
  personalWorkId = mine!.id;
  await db.insert(schema.universeGrants).values({ universeId: personalWorkId, userId: "person", role: "owner" });
  runtime();
});
afterEach(() => { vi.unstubAllGlobals(); });

/// A runtime that answers everything with an empty success and records what reached it.
function runtime() {
  forwarded = [];
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    const request = decodeHttpRequest(url, { ...init, body: typeof init?.body === "string" ? init.body : null });
    if (request.operation === "initialize") return Response.json({ runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION, caller: { single: false }, serverInfo: { name: "Runtime", version: "1" } });
    forwarded.push(request.operation);
    return Response.json({});
  }));
}

const token = (subject: string) => issuer.mint({ sub: subject });
function call(bearer: string, path: string, method = "GET", body?: unknown) {
  return fixture.app.request(new URL(path, identityEnv.baseUrl), {
    method, headers: { authorization: `Bearer ${bearer}`, "content-type": "application/json" },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
}
const asAdmin = (path: string, method = "GET", body?: unknown) => fixture.request(path, body, cookie, method);
const members = (organization: string) => `/api/v1/platform/organizations/${organization}/members`;
const grants = (universe: string) => `/api/v1/platform/universes/${universe}/grants`;
async function grantOf(userId: string, universeId = workId) {
  const [grant] = await fixture.db.select().from(schema.universeGrants).where(and(eq(schema.universeGrants.universeId, universeId), eq(schema.universeGrants.userId, userId)));
  return grant;
}

const MEMBERSHIP: readonly PlatformOperationId[] = [
  "platform/organizations/members/list", "platform/organizations/members/put", "platform/organizations/members/delete",
  "platform/universes/grants/list", "platform/universes/grants/put", "platform/universes/grants/delete",
];

it("reaches only membership operations, and nothing inside a universe or the runtime", async () => {
  const bearer = await token(subjects.sync);
  const values: Record<string, string> = { organizationId: "organization-a", universe: "work", userId: "bob", grantId: crypto.randomUUID(), vault: "team", template: "starter", key: "sharedUniverseQuota", serviceUserId: crypto.randomUUID(), credentialId: crypto.randomUUID(), keyId: "key", clientId: "lsapp_absent", handle: "guide" };
  const bodies: Partial<Record<PlatformOperationId, unknown>> = {
    "platform/organizations/members/put": { role: "member" },
    "platform/universes/grants/put": { principal: { kind: "user", id: "alice" }, role: "owner" },
    "platform/organizations/update": { name: "Renamed" },
    "platform/universes/access-policy/put": { policy: {} },
    "platform/universes/update": { name: "Renamed" },
    "platform/universes/create": { name: "New universe" },
  };
  const fill = (path: string) => path.replace(/\{([^}]+)\}/g, (_, name: string) => encodeURIComponent(values[name] ?? "x"));
  const reached: string[] = [];
  for (const [operation, spec] of Object.entries(PLATFORM_OPERATIONS)) {
    if (operation === "platform/organizations/enroll") continue;
    runtime();
    const response = await call(bearer, fill(spec.path), spec.method, spec.method === "GET" ? undefined : bodies[operation as PlatformOperationId] ?? {});
    if (response.status < 400) reached.push(operation);
    expect(forwarded, operation).toEqual([]);
  }
  expect(reached.sort()).toEqual([...MEMBERSHIP, "platform/organizations/list", "platform/session/read"].sort());
  // The runtime's own operations: universe content, sessions and vaults.
  for (const spec of Object.values(HTTP_OPERATIONS)) {
    if (spec.operationId === "initialize" || spec.operationId === "deployment/universes/list") continue;
    runtime();
    const response = await call(bearer, fill(spec.path).replace("{universe}", "work"), spec.method, spec.method === "GET" ? undefined : {});
    expect(response.status, `${spec.operationId}: ${await response.clone().text()}`).toBeGreaterThanOrEqual(400);
    expect(forwarded, spec.operationId).toEqual([]);
  }
  expect(await (await call(bearer, "/api/v1/universes")).json()).toEqual({ universes: [] });
  expect((await call(bearer, "/api/v1/platform/universes/work")).status).toBe(404);
}, 60_000);

it("leaves personal organizations alone, and needs manageMemberships for any of it", async () => {
  const bearer = await token(subjects.sync);
  expect((await call(bearer, members("personal-person"))).status).toBe(404);
  expect((await call(bearer, `${members("personal-person")}/bob`, "PUT", { role: "member" })).status).toBe(404);
  expect((await call(bearer, grants("mine"))).status).toBe(404);
  expect((await call(bearer, grants("mine"), "PUT", { principal: { kind: "user", id: "person" }, role: "viewer" })).status).toBe(404);
  expect(await grantOf("person", personalWorkId)).toMatchObject({ role: "owner" });
  // Another deployment permission does not reach members or grants.
  const vaults = await token(subjects.vaults);
  expect((await call(vaults, members("organization-a"))).status).toBe(403);
  expect((await call(vaults, `${members("organization-a")}/bob`, "PUT", { role: "member" })).status).toBe(403);
  expect((await call(vaults, grants("work"))).status).toBe(404);
  // Nor does provisioning users.
  const provisioning = await token(subjects.provisioning);
  expect((await call(provisioning, `${members("organization-a")}/bob`, "PUT", { role: "member" })).status).toBe(403);
  expect(await fixture.db.select().from(schema.member).where(eq(schema.member.userId, "bob"))).toEqual([]);
});

it("discovers shared organizations, members and grants by their IDs", async () => {
  const bearer = await token(subjects.sync);
  const listed = await (await call(bearer, "/api/v1/platform/organizations")).json() as { organizations: Array<Record<string, unknown>> };
  // Shared organizations by ID, handle and name only; never a personal one.
  expect(listed.organizations).toEqual([{ id: "organization-a", handle: "a", name: "A" }, { id: "organization-b", handle: "b", name: "B" }]);
  expect(await (await call(bearer, members("organization-a"))).json()).toEqual({ members: [expect.objectContaining({ userId: "alice", email: "alice@example.test", role: "admin", added: true })] });
  // A universe is named by its handle or ID; its grants name their principals.
  for (const reference of ["work", workUniverseId, workId]) {
    expect(await (await call(bearer, grants(reference))).json(), reference).toEqual({ grants: [expect.objectContaining({ principal: { kind: "user", id: "alice" }, role: "owner", active: true })] });
  }
  // People are found by email or external ID with provisionCompanyUsers, not manageMemberships.
  expect((await call(bearer, "/api/v1/platform/users")).status).toBe(403);
  expect((await call(await token(subjects.both), "/api/v1/platform/users?externalId=directory-pending")).status).toBe(200);
});

it("synchronizes members and grants, and records the workload as their author", async () => {
  const bearer = await token(subjects.sync);
  for (const [userId, role] of [["bob", "creator"], ["pending", "member"], ["carol", "member"]] as const) {
    const put = await call(bearer, `${members("organization-a")}/${userId}`, "PUT", { role });
    expect(put.status, await put.clone().text()).toBe(200);
  }
  // A suspended person, or one who does not exist, cannot be added.
  expect((await call(bearer, `${members("organization-a")}/suspended`, "PUT", { role: "member" })).status).toBe(404);
  expect((await call(bearer, `${members("organization-a")}/nobody`, "PUT", { role: "member" })).status).toBe(404);
  // A grant names a member of the universe's organization only.
  expect((await call(bearer, grants("work"), "PUT", { principal: { kind: "user", id: "person" }, role: "viewer" })).status).toBe(400);
  const grant = await call(bearer, grants("work"), "PUT", { principal: { kind: "user", id: "carol" }, role: "contributor" });
  expect(grant.status, await grant.clone().text()).toBe(200);
  expect((await call(bearer, grants("work"), "PUT", { principal: { kind: "user", id: "pending" }, role: "viewer" })).status).toBe(200);
  // Removing a member takes their grants in the organization with them.
  expect((await call(bearer, `${members("organization-a")}/carol`, "DELETE")).status).toBe(200);
  expect(await grantOf("carol")).toBeUndefined();
  const { grantId } = { grantId: (await grantOf("pending"))!.id };
  expect((await call(bearer, `${grants("work")}/${grantId}`, "DELETE")).status).toBe(200);
  expect(await grantOf("pending")).toBeUndefined();
  // The membership authority grants the workload nothing of its own.
  expect(await fixture.db.select().from(schema.universeGrants).where(eq(schema.universeGrants.universeId, workId))).toHaveLength(1);

  const audit = await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.actorId, "deploymentWorkload:membership-sync"));
  expect(audit.map(event => event.action)).toEqual(expect.arrayContaining(["organization.member.put", "organization.member.delete", "universe.grant.put", "universe.grant.delete"]));
  expect(audit.find(event => event.action === "organization.member.put" && event.targetId === "bob")?.details).toMatchObject({ organizationId: "organization-a", role: "creator" });
});

it("keeps the last usable Admin: an unbound or suspended Admin does not replace them", async () => {
  const bearer = await token(subjects.sync);
  expect((await call(bearer, `${members("organization-a")}/pending`, "PUT", { role: "admin" })).status).toBe(200);
  // Alice is the only Admin who can sign in.
  for (const [method, body] of [["PUT", { role: "member" }], ["DELETE", undefined]] as const) {
    const refused = await call(bearer, `${members("organization-a")}/alice`, method, body);
    expect(refused.status, method).toBe(409);
    expect(await refused.json()).toMatchObject({ detail: "organization must retain an explicit admin who is active and bound to a sign-in identity" });
  }
  // A suspended Admin does not count either.
  await fixture.db.insert(schema.member).values({ id: crypto.randomUUID(), organizationId: "organization-a", userId: "suspended", role: "admin", createdAt: new Date() });
  expect((await call(bearer, `${members("organization-a")}/alice`, "PUT", { role: "member" })).status).toBe(409);
  // The same holds for a Platform Admin.
  expect((await asAdmin(`${members("organization-a")}/alice`, "PUT", { role: "member" })).status).toBe(409);
  expect(await fixture.db.select({ role: schema.member.role }).from(schema.member).where(and(eq(schema.member.organizationId, "organization-a"), eq(schema.member.userId, "alice")))).toEqual([{ role: "admin" }]);
  // An Admin who cannot act may go; the organization keeps its usable one.
  expect((await call(bearer, `${members("organization-a")}/pending`, "PUT", { role: "member" })).status).toBe(200);
  expect((await call(bearer, `${members("organization-a")}/suspended`, "DELETE")).status).toBe(200);
  // A bound Admin replaces Alice.
  expect((await call(bearer, `${members("organization-a")}/bob`, "PUT", { role: "admin" })).status).toBe(200);
  expect((await call(bearer, `${members("organization-a")}/alice`, "PUT", { role: "member" })).status).toBe(200);
  // Bob's identity reset makes him unbound: he no longer keeps the organization administered.
  await fixture.db.update(schema.user).set({ oidcIssuer: null, oidcSubject: null }).where(eq(schema.user.id, "bob"));
  await fixture.db.update(schema.member).set({ role: "admin" }).where(and(eq(schema.member.organizationId, "organization-a"), eq(schema.member.userId, "alice")));
  expect((await call(bearer, `${members("organization-a")}/alice`, "DELETE")).status).toBe(409);
});

it("keeps the last usable universe Owner: an unbound Owner does not replace them", async () => {
  const bearer = await token(subjects.sync);
  for (const userId of ["pending", "bob"]) expect((await call(bearer, `${members("organization-a")}/${userId}`, "PUT", { role: "member" })).status).toBe(200);
  expect((await call(bearer, grants("work"), "PUT", { principal: { kind: "user", id: "pending" }, role: "owner" })).status).toBe(200);
  const aliceGrant = (await grantOf("alice"))!.id;
  const demote = await call(bearer, grants("work"), "PUT", { principal: { kind: "user", id: "alice" }, role: "viewer" });
  expect(demote.status).toBe(409);
  expect(await demote.json()).toMatchObject({ detail: "universe must retain at least one explicit Owner who is an organization member, active and bound to a sign-in identity" });
  expect((await call(bearer, `${grants("work")}/${aliceGrant}`, "DELETE")).status).toBe(409);
  expect(await grantOf("alice")).toMatchObject({ role: "owner" });
  // The unbound Owner may go, since that takes no authority away.
  expect((await call(bearer, `${grants("work")}/${(await grantOf("pending"))!.id}`, "DELETE")).status).toBe(200);
  // A bound Owner replaces Alice.
  expect((await call(bearer, grants("work"), "PUT", { principal: { kind: "user", id: "bob" }, role: "owner" })).status).toBe(200);
  expect((await call(bearer, grants("work"), "PUT", { principal: { kind: "user", id: "alice" }, role: "viewer" })).status).toBe(200);
  expect(await grantOf("alice")).toMatchObject({ role: "viewer" });
});

it("reports the membership permission in connection discovery", async () => {
  const discovered = await (await call(await token(subjects.both), "/api/v1/connection")).json() as { platform: { principal: Record<string, unknown> } };
  expect(discovered.platform.principal).toMatchObject({ kind: "deploymentWorkload", id: "directory-bridge", platformAdmin: false, deploymentActions: ["provisionCompanyUsers", "resetCompanyIdentities", "manageMemberships"] });
});
