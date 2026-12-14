import { eq, sql } from "drizzle-orm";
import { afterAll, beforeAll, beforeEach, expect, it, vi } from "vitest";
import { schema } from "@lightspeed-ai/platform-db";
import type { ApplicationList, ApplicationView } from "@lightspeed-ai/platform-shared";
import { HTTP_CONTRACT_REVISION } from "@lightspeed-ai/sdk/server";
import { decodeHttpRequest, problemResponse } from "../../../test/http-fixture.js";
import { identityEnv, identityFixture, responseCookies } from "../../test/identity-fixture.js";

const organizationId = "apps";
const universeId = "11111111-1111-4111-8111-111111111111";
const otherUniverse = "22222222-2222-4222-8222-222222222222";
const orgPath = "/api/ui/organizations/apps/applications";
const path = "/api/ui/universes/work/applications";
const service = { id: "reports", name: "Reports", organizationId, universeId, origin: "http://reports:8080", allowPublic: true };
const publication = { name: "Preview", target: { kind: "environment", environmentId: "preview" } };
const publishService = (serviceId: string) => ({ name: "Reports", target: { kind: "service", serviceId } });
const origin = "https://preview.apps.example.test";
let fixture: Awaited<ReturnType<typeof identityFixture>>;
let admin: string;
let member: string;
let memberId: string;
let platformId: string;
let state: string;
let reported: Record<string, unknown>;
const writes: Record<string, unknown>[] = [];

beforeAll(async () => {
  fixture = await identityFixture({
    ...identityEnv, oidc: null, applicationBaseUrl: "https://apps.example.test",
    lightspeedApiUrl: "https://runtime.example/api/v1", lightspeedApiToken: "fixture-runtime-token",
    applicationServices: [
      service, { ...service, id: "org-only", universeId: null, allowPublic: false },
      { ...service, id: "foreign", organizationId: "other", universeId: null },
      { ...service, id: "other-universe", universeId: otherUniverse },
    ],
  });
  const { db, request } = fixture;
  admin = responseCookies(await request("/api/auth/sign-in/email", { email: identityEnv.adminEmail, password: identityEnv.adminPassword }));
  const email = "operator@example.test";
  const password = "operator-fixture-password";
  const created = await request("/api/auth/admin/create-user", { email, password, name: "Operator", role: "user" }, admin);
  memberId = (await created.json() as { user: { id: string } }).user.id;
  member = responseCookies(await request("/api/auth/sign-in/email", { email, password }));
  await db.insert(schema.organization).values([organizationId, "other"].map(id => ({
    id, name: id, slug: id, createdAt: new Date(), baseUniverseRole: "viewer" as const,
  })));
  const [user] = await db.select().from(schema.user).where(eq(schema.user.email, identityEnv.adminEmail!));
  await db.insert(schema.member).values([
    { id: "admin", organizationId, userId: user!.id, role: "admin", createdAt: new Date() },
    { id: "member", organizationId, userId: memberId, role: "member", createdAt: new Date() },
  ]);
  const [universe] = await db.insert(schema.universes).values([
    { name: "Work", handle: "work", organizationId, lightspeedUniverseId: universeId },
    { name: "Other", handle: "elsewhere", organizationId, lightspeedUniverseId: otherUniverse },
  ]).returning();
  platformId = universe!.id;
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    const call = decodeHttpRequest(url, init);
    if (call.operation === "initialize") return Response.json({ runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION });
    expect(call.universe).toBe(universeId);
    expect(["environments/read", "environments/ingress/put"]).toContain(call.operation);
    if (call.operation === "environments/ingress/put") writes.push(call.params);
    if (state === "missing") return problemResponse({ status: 404, kind: "notFound", detail: "gone" });
    if (state === "unavailable") return problemResponse({ status: 503, kind: "unavailable", detail: "unavailable" });
    return Response.json({ environment: {
      environmentId: call.params.environmentId, state,
      source: { type: "provisioned", ...(call.params.enabled === false ? {} : reported) },
    } });
  }));
}, 30_000);

afterAll(async () => { vi.unstubAllGlobals(); await fixture?.postgres.close(); });
beforeEach(async () => {
  writes.length = 0;
  state = "open";
  reported = { publicEndpoint: origin, ingressAccess: "universe" };
  fixture.env.allowAnonymousApplications = true;
  await fixture.db.execute(sql`truncate applications, ingress_grants, universe_grants cascade`);
  await fixture.db.insert(schema.universeGrants).values({ universeId: platformId, userId: memberId, role: "operator" });
});

async function list(url = path, cookie = member) {
  const response = await fixture.request(url, undefined, cookie);
  expect(response.status, await response.clone().text()).toBe(200);
  return await response.json() as ApplicationList;
}
async function publish(body: unknown = publication, url = path, cookie = member) {
  const response = await fixture.request(url, body, cookie);
  expect(response.status, await response.clone().text()).toBe(201);
  return (await response.json() as { application: ApplicationView }).application;
}
const remove = (id: string, url = path, cookie = member) =>
  fixture.request(`${url}/${id}/publication`, undefined, cookie, "DELETE");

it("only admits trusted browser sessions, including for an administrator", async () => {
  const { app, request, env } = fixture;
  expect((await request(path)).status).toBe(401);
  const credentials = await request("/api/v1/platform/credentials", { name: "Automation" }, admin);
  const { secret } = await credentials.json() as { secret: string };
  expect(secret).toMatch(/^lsp_/);
  for (const method of ["GET", "POST", "DELETE"]) {
    const url = new URL(method === "DELETE" ? `${path}/${universeId}/publication` : path, env.baseUrl);
    expect((await app.request(url, { method, headers: { authorization: `Bearer ${secret}` } })).status).toBe(401);
    if (method !== "GET") expect((await app.request(url, {
      method, headers: { cookie: admin, origin: "https://attacker.example", "content-type": "application/json" },
      body: JSON.stringify(publication),
    })).status).toBe(403);
  }
  expect(writes).toEqual([]);
});

it("requires universe resource permissions and enforces organization boundaries", async () => {
  const { db, request } = fixture;
  const app = await publish();
  await db.update(schema.universeGrants).set({ role: "contributor" });
  expect(await list()).toMatchObject({ canPublish: false, applications: [{ id: app.id, canManage: false }], services: [] });
  expect((await request(path, publication, member)).status).toBe(403);
  expect((await remove(app.id)).status).toBe(403);
  // Viewers can see the URL but cannot publish or visit private apps.
  const otherPath = path.replace("work", "elsewhere");
  expect(await list(otherPath)).toMatchObject({ canPublish: false, applications: [], services: [] });
  expect((await request(otherPath, publication, member)).status).toBe(403);
  expect((await request(orgPath.replace("/apps/", "/other/"), undefined, member)).status).toBe(404);
  expect((await remove(app.id, path.replace("work", "elsewhere"), admin)).status).toBe(404);
  expect((await remove(app.id, orgPath, admin)).status).toBe(404);
  expect((await list(orgPath)).applications).toEqual([]);
  expect((await list(orgPath, admin)).applications).toMatchObject([{ id: app.id, universeId }]);
  expect(writes).toHaveLength(1);
});

it("publishes privately by default, reserves the environment before Runtime, and revokes grants on removal", async () => {
  const app = await publish(publication, path.replace("work", platformId));
  expect(app).toMatchObject({ organizationId, universeId, enabled: true, clientId: null, canManage: true,
    endpoint: { origin, access: "private", target: publication.target } });
  expect((await list()).applications).toEqual([app]);
  expect((await fixture.request(path, { ...publication, access: "public" }, member)).status).toBe(409);
  expect(writes).toEqual([{ environmentId: "preview", enabled: true, access: "universe" }]);
  await fixture.db.insert(schema.ingressGrants).values({ applicationId: app.id, organizationId, universeId,
    origin, environmentId: "preview", digest: "grant", nonceDigest: "nonce", stage: "login", expiresAt: new Date() });
  expect(await (await remove(app.id)).json()).toEqual({ unpublished: true });
  expect(writes.at(-1)).toEqual({ environmentId: "preview", enabled: false });
  expect(await fixture.db.select().from(schema.ingressGrants)).toEqual([]);
  expect(await fixture.db.select().from(schema.applications)).toEqual([]);
  const audit = await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.targetId, app.id));
  expect(audit).toMatchObject([
    { action: "app.publish", actorId: memberId, universeId: platformId },
    { action: "app.unpublish", actorId: memberId, universeId: platformId },
  ]);
});

it("never compensates a conflicting origin by disabling the other route", async () => {
  const app = await publish();
  const response = await fixture.request(path, { ...publication, target: { kind: "environment", environmentId: "another" } }, member);
  expect(response.status).toBe(409);
  expect(writes.map(write => write.enabled)).toEqual([true, true]);
  expect((await list()).applications).toEqual([app]);
});

it("validates the reported origin and access before publishing", async () => {
  for (const invalid of ["http://preview.apps.example.test", origin + "/", origin + ".evil.test", "https://a.b.apps.example.test", origin + ":8080"]) {
    reported = { ingressAccess: "universe", publicEndpoint: invalid };
    expect((await fixture.request(path, publication, member)).status).toBe(502);
  }
  reported = { publicEndpoint: origin, ingressAccess: "public" };
  expect((await fixture.request(path, publication, member)).status).toBe(502);
  expect((await list()).applications).toEqual([]);
  const app = await publish({ ...publication, access: "public" });
  expect(app.endpoint?.access).toBe("public");
  expect(writes.at(-1)).toMatchObject({ access: "public" });
});

it.each(["closed", "missing"])("allows cleanup of a %s environment without another ingress write", async result => {
  const app = await publish();
  state = result;
  expect((await remove(app.id)).status).toBe(200);
  expect(writes).toHaveLength(1);
  expect((await list()).applications).toEqual([]);
});

it("retains a publication on a transient Runtime failure", async () => {
  const app = await publish();
  state = "unavailable";
  expect((await remove(app.id)).status).toBe(502);
  expect((await list()).applications).toEqual([app]);
});

it("limits services to exact approved scopes and never exposes upstream configuration", async () => {
  const { request } = fixture;
  expect((await list()).services).toEqual([{ id: "reports", name: "Reports", allowPublic: true }]);
  expect((await request(path, { ...publication, origin }, member)).status).toBe(400);
  for (const environmentId of ["..", "https://upstream.test", "abc/def", "a".repeat(129)]) {
    expect((await request(path, { ...publication, target: { kind: "environment", environmentId } }, member)).status).toBe(400);
  }
  expect((await request(path, { name: "x", target: { kind: "service", serviceId: "reports", url: origin } }, member)).status).toBe(400);
  for (const id of ["org-only", "other-universe", "unknown"]) expect((await request(path, publishService(id), member)).status).toBe(403);
  expect((await request(orgPath, publishService("foreign"), admin)).status).toBe(403);
  expect((await request(orgPath, publication, admin)).status).toBe(400);
  expect((await request(orgPath, publishService("org-only"), member)).status).toBe(403);
  expect((await request(orgPath, { ...publishService("org-only"), access: "public" }, admin)).status).toBe(403);
  const app = await publish(publishService("org-only"), orgPath, admin);
  expect(app.endpoint?.origin).toMatch(/^https:\/\/[a-f0-9-]{36}\.apps\.example\.test$/);
  expect(await list(orgPath)).toMatchObject({ applications: [{ id: app.id, canManage: false }], canPublish: false });
  expect((await remove(app.id, orgPath)).status).toBe(403);
  expect((await remove(app.id, orgPath, admin)).status).toBe(200);
  const published = await publish({ ...publishService("reports"), access: "public" });
  expect(published.endpoint?.access).toBe("public");
  expect(JSON.stringify(await list())).not.toContain(service.origin);
  expect(writes).toEqual([]);
});

it("honors the deployment public access switch for both target kinds", async () => {
  fixture.env.allowAnonymousApplications = false;
  expect(await list()).toMatchObject({ allowPublic: false, services: [{ allowPublic: false }] });
  for (const input of [publication, publishService("reports")]) {
    expect((await fixture.request(path, { ...input, access: "public" }, member)).status).toBe(403);
  }
  expect(writes).toEqual([]);
});

it("requires organization administration for OAuth hosting and preserves the existing identity", async () => {
  const { request } = fixture;
  const app = await publish(publishService("reports"));
  const link = `${orgPath}/${app.id}/oauth`;
  const input = {
    name: "Signed reports", redirectUris: ["https://reports.example.test/callback"],
    universes: { kind: "selected", universeIds: [universeId] },
  };
  expect((await request(link, input, member)).status).toBe(403);
  const linked = await request(link, input, admin);
  expect(linked.status, await linked.clone().text()).toBe(201);
  const { app: { clientId } } = await linked.json() as { app: { clientId: string } };
  expect((await list()).applications).toMatchObject([{ id: app.id, clientId, canManage: false }]);
  expect((await remove(app.id)).status).toBe(403);
  expect((await remove(app.id, path, admin)).status).toBe(200);
  expect((await list()).applications).toEqual([]);
  expect((await list(orgPath, admin)).applications).toMatchObject([{ id: app.id, clientId, endpoint: null }]);
  const republish = { ...publication, applicationId: app.id };
  expect((await request(path, republish, member)).status).toBe(403);
  expect((await request(path.replace("work", "elsewhere"), republish, admin)).status).toBe(404);
  expect((await request(orgPath, { ...publishService("org-only"), applicationId: app.id }, admin)).status).toBe(404);
  expect(writes).toEqual([]);
  expect(await publish(republish, path, admin)).toMatchObject({
    id: app.id, name: input.name, clientId, endpoint: { origin, access: "private" },
  });
  expect((await request(path, { ...publishService("reports"), applicationId: app.id }, admin)).status).toBe(409);
  expect((await list(orgPath, admin)).applications).toHaveLength(1);
});

it("refuses publication when the gateway is unconfigured or the universe is archived", async () => {
  const base = fixture.env.applicationBaseUrl;
  try {
    fixture.env.applicationBaseUrl = undefined;
    expect(await list()).toMatchObject({ canPublish: false, services: [] });
    expect((await fixture.request(path, publication, member)).status).toBe(409);
    fixture.env.applicationBaseUrl = base;
    await fixture.db.update(schema.universes).set({ status: "archived" }).where(eq(schema.universes.id, platformId));
    expect((await list()).canPublish).toBe(false);
    expect((await fixture.request(path, publishService("reports"), member)).status).toBe(409);
    expect(writes).toEqual([]);
  } finally {
    fixture.env.applicationBaseUrl = base;
    await fixture.db.update(schema.universes).set({ status: "active" }).where(eq(schema.universes.id, platformId));
  }
});

it("removes a stale publication without touching a replacement route", async () => {
  const app = await publish();
  reported = { publicEndpoint: "https://replacement.apps.example.test", ingressAccess: "public" };
  expect((await remove(app.id)).status).toBe(200);
  expect(writes).toHaveLength(1);
  expect((await list()).applications).toEqual([]);
});

it("serializes concurrent attempts to publish the same environment", async () => {
  const responses = await Promise.all([member, admin].map(cookie => fixture.request(path, publication, cookie)));
  expect(responses.map(r => r.status).sort()).toEqual([201, 409]);
  expect(writes).toHaveLength(1);
  expect((await list()).applications).toHaveLength(1);
});
