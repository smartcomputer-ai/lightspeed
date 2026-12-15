import { afterAll, afterEach, beforeAll, expect, it, vi } from "vitest";
import { and, eq, isNotNull } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { DEPLOYMENT_ACTIONS, PLATFORM_OPERATIONS, type PlatformOperationId } from "@lightspeed-ai/platform-shared";
import { HTTP_CONTRACT_REVISION, HTTP_OPERATIONS } from "@lightspeed-ai/sdk/server";
import { identityEnv, identityFixture, responseCookies } from "../test/identity-fixture.js";
import { workloadIssuer } from "../test/workload-issuer.js";
import { decodeHttpRequest, problemResponse } from "../../test/http-fixture.js";
import { federationConfig } from "./federation-config.js";
import { WorkloadFederation } from "./federation.js";
import { reportShadowedBindings } from "./federated-binding.js";
import { ADMIN_OPERATIONS, MEMBER_OPERATIONS, NATIVE_OPERATIONS } from "./runtime-admission.js";

const subjects = {
  vaults: "system:serviceaccount:lightspeed-config:vaults",
  templates: "system:serviceaccount:lightspeed-config:templates",
  both: "system:serviceaccount:lightspeed-config:apply",
  personal: "system:serviceaccount:lightspeed-envs:provisioner",
};
const universeId = "11111111-1111-4111-8111-111111111111";
/// A universe in the personal organization of `person`.
const personalUniverseId = "22222222-2222-4222-8222-222222222222";
const vaultId = "aaaaaaaa-0000-4000-8000-000000000001";

let issuer: Awaited<ReturnType<typeof workloadIssuer>>;
let fixture: Awaited<ReturnType<typeof identityFixture>>;
let cookie: string;
let serviceUserId: string;
/// The Platform's own id of the universe whose runtime id is `universeId`.
let platformUniverseId: string;
/// Requests the fake runtime received, other than connection checks.
let forwarded: string[] = [];

beforeAll(async () => {
  issuer = await workloadIssuer();
  const federation = new WorkloadFederation(federationConfig.parse({
    issuers: [issuer.trusted],
    enrollment: [{ issuer: "cluster", subjectPattern: "system:serviceaccount:team-*:apply", maxOrganizations: 5 }],
    deploymentWorkloads: [
      { name: "vault-pipeline", issuer: "cluster", subject: subjects.vaults, actions: ["manageVaults"] },
      { name: "template-pipeline", issuer: "cluster", subject: subjects.templates, actions: ["manageTemplates"] },
      { name: "config-pipeline", issuer: "cluster", subject: subjects.both, serviceAccountUid: "uid-1", actions: ["manageVaults", "manageTemplates"] },
      { name: "personal-pipeline", issuer: "cluster", subject: subjects.personal, actions: ["managePersonalUniverses"] },
    ],
  }));
  fixture = await identityFixture({ ...identityEnv, federation, lightspeedApiUrl: "https://runtime.example/api/v1", lightspeedApiToken: "deployment-workload-runtime-token-1234567890" });
  cookie = responseCookies(await fixture.request("/api/auth/sign-in/email", { email: identityEnv.adminEmail, password: identityEnv.adminPassword }));
  await fixture.db.insert(schema.organization).values([
    { id: "organization-a", name: "A", slug: "a", createdAt: new Date() },
    { id: "organization-b", name: "B", slug: "b", createdAt: new Date(), universeQuota: 7 },
  ]);
  const [universe] = await fixture.db.insert(schema.universes).values({ organizationId: "organization-a", name: "Work", handle: "work", lightspeedUniverseId: universeId }).returning();
  platformUniverseId = universe!.id;
  // A person's personal organization, with one universe they made themselves.
  await fixture.db.insert(schema.user).values({ id: "person", name: "Person", email: "person@example.test", emailVerified: true });
  await fixture.db.insert(schema.organization).values({ id: "personal-person", name: "Person", slug: "personal-person", personalUserId: "person", createdAt: new Date() });
  await fixture.db.insert(schema.member).values({ id: crypto.randomUUID(), organizationId: "personal-person", userId: "person", role: "admin", createdAt: new Date() });
  const [mine] = await fixture.db.insert(schema.universes).values({ organizationId: "personal-person", name: "Mine", handle: "mine", lightspeedUniverseId: personalUniverseId, createdBy: "person" }).returning();
  await fixture.db.insert(schema.universeGrants).values({ universeId: mine!.id, userId: "person", role: "owner" });
  const [serviceUser] = await fixture.db.insert(schema.serviceUsers).values({ organizationId: "organization-a", name: "Deployer", role: "admin" }).returning();
  serviceUserId = serviceUser!.id;
  // An organization's pipeline, and a binding stored before its subject was declared.
  await fixture.db.insert(schema.federatedCredentials).values([
    { serviceUserId, issuer: issuer.issuer, subject: issuer.subject },
    { serviceUserId, issuer: issuer.issuer, subject: subjects.vaults },
  ]);
}, 30_000);
afterAll(async () => { await fixture?.postgres.close(); await issuer?.close(); });

/// The fake runtime: one shared vault, `team`, and whatever else answers
/// with an empty success. Any other vault reference, such as a universe's
/// own vault by its id, is not a shared vault and is not found.
function runtime() {
  forwarded = [];
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    // A proxied body is a stream; only the operation matters here.
    const request = decodeHttpRequest(url, { ...init, body: typeof init?.body === "string" ? init.body : null });
    if (request.operation === "initialize") return Response.json({ runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION, caller: { single: false }, serverInfo: { name: "Runtime", version: "1" } });
    forwarded.push(request.operation);
    const vault = { vaultId, handle: "team", displayName: "Team", universes: 0, createdAtMs: 1, updatedAtMs: 1 };
    const reference = request.params.vault as unknown;
    if (reference !== undefined && reference !== "team" && reference !== vaultId) return problemResponse({ status: 404, kind: "notFound", detail: "vault not found" });
    switch (request.operation) {
      case "deployment/vaults/list": return Response.json({ vaults: [vault] });
      case "deployment/vaults/read": case "deployment/vaults/put": return Response.json({ vault });
      case "deployment/vaults/create": return Response.json({ vault, created: true });
      case "deployment/vaults/delete": return Response.json({ vaultId, deleted: false });
      case "deployment/universes/list": return Response.json({ universes: [{ universeId }] });
      case "vaults/list": return Response.json({ vaults: [{ vaultId: request.universe, own: true, position: 0 }] });
      default: return Response.json({});
    }
  }));
}
afterEach(() => { vi.unstubAllGlobals(); });

const token = (subject: string, uid?: string, claims: Record<string, unknown> = {}) =>
  issuer.mint({ sub: subject, ...(uid ? { "kubernetes.io": { serviceaccount: { uid } } } : {}), ...claims });
function call(bearer: string, path: string, method = "GET", body?: unknown) {
  return fixture.app.request(new URL(path, identityEnv.baseUrl), {
    method, headers: { authorization: `Bearer ${bearer}`, "content-type": "application/json" },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
}
const asAdmin = (path: string, method = "GET", body?: unknown) => fixture.request(path, body, cookie, method);

it("authenticates a declared subject as its deployment workload, ahead of a stored binding, and audits it", async () => {
  runtime();
  const session = "/api/v1/platform/session";
  const vaults = await call(await token(subjects.vaults), session);
  expect(await vaults.json()).toMatchObject({ principal: { kind: "deploymentWorkload", id: "vault-pipeline", name: "vault-pipeline", email: null }, credential: { kind: "federated", id: "vault-pipeline" }, session: null });
  // The ServiceAccount UID must match when the file pins one; an expired or unlisted token is refused.
  const both = await token(subjects.both, "uid-1");
  expect((await call(both, session)).status).toBe(200);
  expect((await call(await token(subjects.both, "uid-2"), session)).status).toBe(401);
  expect((await call(await token(subjects.both), session)).status).toBe(401);
  const now = Math.floor(Date.now() / 1000);
  expect((await call(await token(subjects.both, "uid-1", { iat: now - 400, exp: now - 100 }), session)).status).toBe(401);
  expect((await call(await token("system:serviceaccount:lightspeed-config:other"), session)).status).toBe(401);
  // An organization's pipeline is still its service user.
  expect(await (await call(await token(issuer.subject), session)).json()).toMatchObject({ principal: { kind: "serviceUser", id: serviceUserId } });

  const events = await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "deploymentWorkload.authenticate"));
  expect(events.find(event => event.actorId === "deploymentWorkload:vault-pipeline")).toMatchObject({
    targetId: "vault-pipeline", outcome: "success",
    details: { name: "vault-pipeline", issuer: issuer.issuer, subject: subjects.vaults, credentialKind: "federated", credentialId: "vault-pipeline" },
  });
  // The stored binding the declaration overrides is named once at startup.
  const logged: string[] = [];
  expect(await reportShadowedBindings(fixture.db, fixture.env.federation, message => logged.push(message))).toBe(1);
  expect(logged[0]).toContain(`binds ${subjects.vaults}, which deployment workload vault-pipeline declares; the binding is ignored`);
});

it("reports a deployment workload's permissions in connection discovery, and every person's and service user's", async () => {
  runtime();
  const discover = async (response: Response) => ((await response.json()) as { platform: { principal: unknown; organizations: unknown[] } }).platform;
  expect(await discover(await call(await token(subjects.both, "uid-1"), "/api/v1/connection"))).toMatchObject({
    principal: { kind: "deploymentWorkload", id: "config-pipeline", name: "config-pipeline", platformAdmin: false, deploymentActions: ["manageVaults", "manageTemplates"] },
    organizations: [],
  });
  expect(await discover(await call(await token(subjects.templates), "/api/v1/connection"))).toMatchObject({ principal: { deploymentActions: ["manageTemplates"] } });
  expect(await discover(await asAdmin("/api/v1/connection"))).toMatchObject({ principal: { kind: "user", platformAdmin: true, deploymentActions: [...DEPLOYMENT_ACTIONS] } });
  expect(await discover(await call(await token(issuer.subject), "/api/v1/connection"))).toMatchObject({ principal: { kind: "serviceUser", platformAdmin: false, deploymentActions: [] } });
});

it("lists every shared organization's id, handle and name only to a deployment workload", async () => {
  runtime();
  const listed = await (await call(await token(subjects.templates), "/api/v1/platform/organizations")).json() as { organizations: Array<{ id: string }>; canCreate: boolean };
  expect(listed.canCreate).toBe(false);
  expect(listed.organizations).toEqual(expect.arrayContaining([{ id: "organization-a", handle: "a", name: "A" }, { id: "organization-b", handle: "b", name: "B" }]));
  for (const organization of listed.organizations) expect(Object.keys(organization).sort()).toEqual(["handle", "id", "name"]);
  // A personal organization carries its owner's name; rules reach it by the personalOrganizations scope.
  const personal = await fixture.db.select({ id: schema.organization.id }).from(schema.organization).where(isNotNull(schema.organization.personalUserId));
  expect(personal.length).toBeGreaterThan(0);
  for (const { id } of personal) expect(listed.organizations.map(organization => organization.id)).not.toContain(id);
  const both = await token(subjects.both, "uid-1");
  const put = await call(both, "/api/v1/platform/templates/directory", "PUT", { content: {}, rules: [{ scope: "organization", organization: "b", mode: "offered" }, { scope: "personalOrganizations", mode: "offered" }], dryRun: true });
  expect(put.status, await put.clone().text()).toBe(200);
  // A Platform Admin's view is unchanged.
  const admin = await (await asAdmin("/api/v1/platform/organizations")).json() as { organizations: Array<Record<string, unknown>> };
  expect(admin.organizations.find(organization => organization.id === "organization-b")).toMatchObject({ role: "admin", universeQuota: 7, actions: expect.any(Array) });
});

/// Every Platform operation: the Platform's own and the runtime operations it
/// serves. Path parameters name real resources, and bodies are valid, so a
/// refusal is the caller's authority and nothing else.
function operationRequests() {
  const values: Record<string, string> = {
    organizationId: "organization-a", universe: "work", providerId: "alpha", vault: "team", template: "starter", key: "sharedUniverseQuota",
    userId: "nobody", serviceUserId, grantId: crypto.randomUUID(), credentialId: crypto.randomUUID(), keyId: "key", clientId: "lsapp_absent", handle: "guide",
  };
  const bodies: Partial<Record<PlatformOperationId, Record<string, unknown>>> = {
    "platform/credentials/create": { name: "pipeline" },
    "platform/service-users/credentials/create": { name: "pipeline" },
    "platform/service-users/credentials/put": { name: "pipeline", secret: "x" },
    "platform/settings/put": { value: 5 },
    "platform/organizations/create": { name: "New", handle: "new-organization" },
    "platform/organizations/enroll": { name: "Enrolled", handle: "enrolled" },
    "platform/organizations/update": { name: "Renamed" },
    "platform/organizations/members/put": { role: "member" },
    "platform/organizations/service-users/create": { name: "robot" },
    "platform/organizations/service-users/update": { enabled: false },
    "platform/organizations/apps/create": { name: "App", redirectUris: ["https://app.example/callback"], universes: { kind: "organization" } },
    "platform/organizations/apps/put": { name: "App", redirectUris: ["https://app.example/callback"], universes: { kind: "organization" }, clientSecret: "lsc_" + "x".repeat(48) },
    "platform/organizations/apps/update": { enabled: false },
    "platform/service-users/federated-credentials/put": { issuer: "cluster", subject: "system:serviceaccount:elsewhere:x" },
    "platform/universes/adopt": { lightspeedUniverseId: crypto.randomUUID(), name: "Adopted", initialOwner: { kind: "user", id: "nobody" } },
    "platform/universes/create": { name: "New universe" },
    "platform/universes/update": { name: "Renamed" },
    "platform/universes/grants/put": { principal: { kind: "user", id: "nobody" }, role: "viewer" },
    "platform/universes/access-policy/put": { policy: {} },
    "platform/environment-providers/rules/put": { rules: [], dryRun: true },
    "platform/universes/environment-providers/put": { providerIds: [], dryRun: true },
    "platform/vaults/rules/put": { rules: [], dryRun: true },
    "platform/universes/vaults/put": { vaults: [], dryRun: true },
    "platform/templates/put": { content: {}, dryRun: true },
    "platform/templates/delete": { dryRun: true },
    "platform/universes/templates/put": { templates: [], dryRun: true },
    "platform/universes/document/put": { content: {}, dryRun: true },
    "platform/users/put": { externalId: "directory-1", name: "Synced", email: "synced@example.test" },
    "platform/users/reset-identity": { expectedRevision: 0, reason: "Directory reset" },
    "platform/users/suspend": { reason: "Left the company" },
    "platform/users/restore": { reason: "Returned" },
  };
  // A read's own parameters go in its query string.
  const queries: Partial<Record<PlatformOperationId, Record<string, string>>> = { "platform/users/get": { userId: "nobody" } };
  const fill = (path: string) => path.replace(/\{([^}]+)\}/g, (_, name: string) => encodeURIComponent(values[name] ?? "x"));
  const requests: Array<{ operation: string; method: string; path: string; body?: unknown; unexposed?: boolean }> = [];
  for (const [operation, spec] of Object.entries(PLATFORM_OPERATIONS)) {
    const body = bodies[operation as PlatformOperationId];
    // The Platform's generic routes validate parameters before authority; a
    // sample that failed validation would hide a refusal.
    const path = Object.fromEntries([...spec.path.matchAll(/\{([^}]+)\}/g)].map(match => [match[1]!, values[match[1]!]]));
    const query = queries[operation as PlatformOperationId];
    if (!operation.startsWith("platform/session/") && !operation.includes("credentials/") && operation !== "platform/organizations/enroll") {
      expect(spec.params.safeParse({ ...path, ...query, ...body }).success, operation).toBe(true);
    }
    requests.push({ operation, method: spec.method, path: fill(spec.path) + (query ? `?${new URLSearchParams(query)}` : ""), ...(spec.method === "GET" ? {} : { body: body ?? {} }) });
  }
  // Runtime operations the Platform does not serve are in the table too, so
  // that one served later without review is caught.
  for (const spec of Object.values(HTTP_OPERATIONS)) {
    const unexposed = ![MEMBER_OPERATIONS, ADMIN_OPERATIONS, NATIVE_OPERATIONS].some(set => set.has(spec.operationId));
    requests.push({ operation: spec.operationId, method: spec.method, path: fill(spec.path), ...(spec.method === "GET" ? {} : { body: {} }), ...(unexposed ? { unexposed } : {}) });
  }
  return requests;
}

it("admits a deployment workload to exactly the operations its permissions cover, and to nothing inside an organization or universe", async () => {
  expect((await asAdmin("/api/v1/platform/templates/starter", "PUT", { content: {} })).status).toBe(200);
  const everyone = ["initialize", "deployment/universes/list", "platform/session/read", "platform/organizations/list"];
  const vaults = [
    "deployment/vaults/create", "deployment/vaults/list", "deployment/vaults/read", "deployment/vaults/put", "deployment/vaults/delete",
    "credentials/create", "credentials/list", "credentials/put", "credentials/read", "credentials/revoke",
    "providers/create", "providers/delete", "providers/installations/connect", "providers/installations/list", "providers/list", "providers/put", "providers/read",
    "platform/vaults/rules/list", "platform/vaults/rules/read", "platform/vaults/rules/put",
  ];
  const templates = ["platform/templates/list", "platform/templates/read", "platform/templates/put", "platform/templates/delete", "platform/templates/apply"];
  const requests = operationRequests();
  for (const [subject, uid, expected] of [
    [subjects.vaults, undefined, [...everyone, ...vaults]],
    [subjects.templates, undefined, [...everyone, ...templates]],
    [subjects.both, "uid-1", [...everyone, ...vaults, ...templates]],
    // The table's organization and universe are shared: none of them is personal.
    [subjects.personal, undefined, everyone],
  ] as const) {
    const bearer = await token(subject, uid);
    const reached: string[] = [];
    for (const request of requests) {
      runtime();
      const response = await call(bearer, request.path, request.method, request.body);
      if (request.unexposed) {
        expect([401, 403, 404, 405], `${subject} ${request.operation}: ${await response.text()}`).toContain(response.status);
        expect(forwarded, `${subject} ${request.operation}`).toEqual([]);
        continue;
      }
      if (response.status < 400) {
        reached.push(request.operation);
        continue;
      }
      // Refused outright: the runtime saw nothing. Creating a universe through
      // the runtime path is refused for every caller.
      expect(request.operation === "deployment/universes/create" ? [400] : [401, 403, 404], `${subject} ${request.operation}: ${await response.text()}`).toContain(response.status);
      expect(forwarded, `${subject} ${request.operation}`).toEqual([]);
    }
    expect(reached.sort(), subject).toEqual([...expected].sort());
  }
  // What a workload reaches of universes and organizations is empty.
  const bearer = await token(subjects.both, "uid-1");
  runtime();
  expect(await (await call(bearer, "/api/v1/universes")).json()).toEqual({ universes: [] });
  expect(await (await call(bearer, "/api/v1/universes/work/sessions")).json()).toMatchObject({ kind: "notFound" });
  expect(await (await call(bearer, "/api/v1/platform/organizations/organization-a")).json()).toMatchObject({ kind: "forbidden", detail: "A deployment workload has no organization or universe access" });
  expect((await call(bearer, "/api/ui/me")).status).toBe(401);
}, 60_000);

/// The fake runtime, also creating universes: it holds the personal
/// universe, and one it does not hold is not found until created.
function creatingRuntime() {
  forwarded = [];
  const created = new Map<string, string>([[personalUniverseId, "mine"]]);
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    const request = decodeHttpRequest(url, { ...init, body: typeof init?.body === "string" ? init.body : null });
    if (request.operation === "initialize") return Response.json({ runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION, caller: { single: false }, serverInfo: { name: "Runtime", version: "1" } });
    forwarded.push(request.operation);
    const params = request.params as Record<string, string>;
    const id = params.universeId ?? params.universe ?? request.universe ?? "";
    const view = () => ({ universeId: id, handle: created.get(id), metadata: {}, protected: false, expiresAtMs: null, createdAtMs: 1, sessions: 0, profiles: 0, workspaces: 0, blobBytes: 0 });
    switch (request.operation) {
      case "deployment/vaults/list": return Response.json({ vaults: [] });
      case "deployment/universes/list": return Response.json({ universes: [...created.keys()].map(universeId => ({ universeId })) });
      case "deployment/universes/create": created.set(id, params.handle!); return Response.json({ created: true, universe: view() });
      case "deployment/universes/read": case "deployment/universes/configuration/put":
        return created.has(id) ? Response.json({ universe: view() }) : problemResponse({ status: 404, kind: "notFound", detail: "universe not found" });
      default: return Response.json({});
    }
  }));
}

it("makes a workload that manages personal universes an Admin of every personal organization, and of nothing else", async () => {
  creatingRuntime();
  const bearer = await token(subjects.personal);
  // Personal organizations in full, and no shared one.
  const listed = await (await call(bearer, "/api/v1/platform/organizations")).json() as { organizations: Array<Record<string, unknown>> };
  expect(listed.organizations.find(organization => organization.id === "personal-person")).toMatchObject({ handle: "personal-person", name: "Person", personal: true, role: "admin", direct: false });
  expect(listed.organizations.every(organization => organization.personal === true)).toBe(true);
  // The person, to match with the automation's own directory.
  const members = await (await call(bearer, "/api/v1/platform/organizations/personal-person/members")).json() as { members: unknown[] };
  expect(members.members).toEqual([expect.objectContaining({ userId: "person", email: "person@example.test", role: "admin" })]);
  expect((await call(bearer, "/api/v1/platform/organizations/organization-a")).status).toBe(404);

  // An existing personal universe is reached as its organization's Admin reaches it.
  expect(await (await call(bearer, "/api/v1/universes")).json()).toEqual({ universes: [{ universeId: personalUniverseId }] });
  const key = await call(bearer, "/api/v1/universes/mine/environment-registration-keys/dev-box", "PUT", { displayName: "Dev box", identityMode: "persistent", secret: "a".repeat(43) });
  expect(key.status, await key.clone().text()).toBeLessThan(400);
  expect(forwarded).toContain("environments/registration-keys/put");
  forwarded = [];
  expect((await call(bearer, "/api/v1/universes/work/profiles")).status).toBe(404);
  expect(forwarded).toEqual([]);

  // A new personal universe: its person is the first Owner.
  const create = await call(bearer, "/api/v1/platform/organizations/personal-person/universes", "POST", { name: "Dev", handle: "person-dev" });
  expect(create.status, await create.clone().text()).toBe(200);
  const [created] = await fixture.db.select().from(schema.universes).where(eq(schema.universes.handle, "person-dev"));
  expect(created).toMatchObject({ organizationId: "personal-person", status: "active", createdBy: "deploymentWorkload:personal-pipeline" });
  expect(await fixture.db.select({ userId: schema.universeGrants.userId, role: schema.universeGrants.role }).from(schema.universeGrants).where(eq(schema.universeGrants.universeId, created!.id)))
    .toEqual([{ userId: "person", role: "owner" }]);
  // Re-applying finds it; no one outside the organization can be its Owner; no shared organization gains one.
  expect((await call(bearer, "/api/v1/platform/universes/person-dev")).status).toBe(200);
  const stranger = await call(bearer, "/api/v1/platform/organizations/personal-person/universes", "POST", { name: "Other", handle: "person-other", initialOwner: { kind: "user", id: "nobody" } });
  expect(stranger.status).toBe(400);
  expect((await call(bearer, "/api/v1/platform/organizations/organization-a/universes", "POST", { name: "Shared" })).status).toBe(404);
  // A personal organization's membership stays fixed.
  expect((await call(bearer, "/api/v1/platform/organizations/personal-person/members/nobody", "PUT", { role: "member" })).status).toBe(409);
});

it("refuses a deployment workload every browser-only route", async () => {
  runtime();
  const bearer = await token(subjects.both, "uid-1");
  for (const path of ["/api/ui/me", "/api/ui/admin/audit", "/api/ui/universes", "/api/ui/admin/vaults", "/api/ui/admin/environment-providers", "/api/ui/admin/model-catalog", "/api/oauth/callback?state=x&code=y"]) {
    expect((await call(bearer, path)).status, path).toBe(401);
  }
  expect(forwarded).toEqual([]);
});

it("finds no shared vault where a manageVaults workload names a universe's own vault", async () => {
  const bearer = await token(subjects.vaults);
  const operations = Object.values(HTTP_OPERATIONS).filter(spec => spec.path.startsWith("/api/v1/vaults/{vault}") && (spec.operationId === "deployment/vaults/read" || MEMBER_OPERATIONS.has(spec.operationId)));
  expect(operations.map(spec => spec.operationId)).toEqual(expect.arrayContaining(["deployment/vaults/read", "credentials/list", "credentials/create", "providers/read", "providers/installations/connect"]));
  for (const reference of [universeId, platformUniverseId]) {
    for (const spec of operations) {
      runtime();
      const path = spec.path.replace("{vault}", reference).replace(/\{([^}]+)\}/g, "x");
      const response = await call(bearer, path, spec.method, spec.method === "GET" ? undefined : {});
      expect(response.status, `${spec.operationId} ${reference}: ${await response.text()}`).toBe(404);
      // The runtime is asked only which shared vault the reference names, and
      // answers none; the operation itself never reaches it.
      expect(forwarded, `${spec.operationId} ${reference}`).toEqual(["deployment/vaults/read"]);
    }
  }
});

it("refuses a deployment workload without manageTemplates a template read, rather than finding none", async () => {
  runtime();
  expect((await asAdmin("/api/v1/platform/templates/starter", "PUT", { content: {}, rules: [{ scope: "deployment", mode: "offered" }] })).status).toBe(200);
  const vaults = await token(subjects.vaults);
  for (const path of ["/api/v1/platform/templates/starter", "/api/v1/platform/templates/absent", "/api/v1/platform/templates"]) {
    const response = await call(vaults, path);
    expect(response.status, path).toBe(403);
    expect(await response.json()).toMatchObject({ kind: "forbidden", detail: "deployment permission required: manageTemplates" });
  }
  expect((await call(await token(subjects.templates), "/api/v1/platform/templates/starter")).status).toBe(200);
});

it("refuses enrollment and service-user binding for a declared subject", async () => {
  runtime();
  const enroll = await call(await token(subjects.both, "uid-1"), "/api/v1/organizations/enroll", "POST", { handle: "team-pipeline", name: "Pipeline" });
  expect(enroll.status).toBe(403);
  expect(await enroll.json()).toMatchObject({ detail: "This workload is declared as a deployment workload in the federation file; it cannot enroll an organization" });
  // Even one with a binding stored before it was declared.
  expect((await call(await token(subjects.vaults), "/api/v1/organizations/enroll", "POST", { handle: "team-vaults", name: "Vaults" })).status).toBe(403);
  const bind = await asAdmin(`/api/v1/platform/organizations/organization-a/service-users/${serviceUserId}/federated-credentials`, "PUT", { issuer: "cluster", subject: subjects.templates });
  expect(bind.status).toBe(409);
  expect(await bind.json()).toMatchObject({ detail: "This workload is declared as a deployment workload in the federation file; it cannot be bound to a service user" });
  expect(await fixture.db.select().from(schema.federatedCredentials).where(and(eq(schema.federatedCredentials.subject, subjects.templates)))).toEqual([]);
});

it("attributes what a deployment workload writes to it, by name", async () => {
  runtime();
  const bearer = await token(subjects.both, "uid-1");
  const put = await call(bearer, "/api/v1/platform/templates/tools", "PUT", { content: { profiles: [{ profileId: "analyst" }] }, rules: [{ scope: "organization", organization: "a", mode: "offered" }] });
  expect(put.status).toBe(200);
  // The stored actor id is the record; people, and the write's answer, show the workload's name.
  expect(await put.json()).toMatchObject({ template: { handle: "tools", updatedBy: "config-pipeline" } });
  expect(await fixture.db.select({ updatedBy: schema.templates.updatedBy }).from(schema.templates).where(eq(schema.templates.handle, "tools"))).toEqual([{ updatedBy: "deploymentWorkload:config-pipeline" }]);
  expect(await (await asAdmin("/api/v1/platform/templates/tools")).json()).toMatchObject({ template: { updatedBy: "config-pipeline", rules: [{ organizationHandle: "a" }] } });
  expect((await call(bearer, "/api/v1/platform/vaults/team/rules", "PUT", { rules: [{ scope: "organization", organization: "a", mode: "offered" }] })).status).toBe(200);
  expect((await call(bearer, "/api/v1/vaults/team/credentials", "POST", { credentialId: "token" })).status).toBe(200);
  const audit = await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.actorId, "deploymentWorkload:config-pipeline"));
  expect(audit.map(event => event.action)).toEqual(expect.arrayContaining(["template.put", "vault.rules.put", "vault.api"]));
  expect(audit.find(event => event.action === "vault.api" && event.details?.operation === "credentials/create")).toMatchObject({ targetId: vaultId });
  expect(audit.find(event => event.action === "template.put")?.details).toMatchObject({ credentialKind: "federated", credentialId: "config-pipeline", subject: subjects.both });
});
