import { afterAll, beforeAll, expect, it } from "vitest";
import { and, eq } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { USER_OPERATIONS, type PlatformOperationParams } from "@lightspeed-ai/platform-shared";
import { identityEnv, identityFixture, identityTestApp } from "../test/identity-fixture.js";
import { workloadIssuer } from "../test/workload-issuer.js";
import { admitCompanyIdentity, companyProviderId } from "./company-identity.js";
import { federationConfig } from "./federation-config.js";
import { WorkloadFederation } from "./federation.js";

let issuer: Awaited<ReturnType<typeof workloadIssuer>>;
let fixture: Awaited<ReturnType<typeof identityFixture>>;
let directory: string;
let recovery: string;
const oidc = identityEnv.oidc!;
const path = "/api/v1/platform/users";
const reason = "Directory change";

beforeAll(async () => {
  issuer = await workloadIssuer();
  const federation = new WorkloadFederation(federationConfig.parse({
    issuers: [issuer.trusted],
    deploymentWorkloads: [
      { name: "directory", issuer: "cluster", subject: issuer.subject, actions: ["provisionCompanyUsers"] },
      { name: "recovery", issuer: "cluster", subject: "recovery", actions: ["resetCompanyIdentities"] },
    ],
  }));
  fixture = await identityFixture({ ...identityEnv, federation });
  directory = await issuer.mint();
  recovery = await issuer.mint({ sub: "recovery" });
}, 30_000);
afterAll(async () => { await fixture?.postgres.close(); await issuer?.close(); });

async function request(method: string, suffix: string, body?: unknown, status = 200, token = directory, app = fixture.app) {
  const response = await app.request(new URL(path + suffix, identityEnv.baseUrl), {
    method, headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  const result = await response.json();
  expect(response.status, JSON.stringify(result)).toBe(status);
  return result;
}

const person = (externalId: string) => ({ externalId, name: externalId, email: `${externalId}@example.test` });
const identity = (subject: string) => ({ issuer: oidc.issuer, subject });
const put = async (input: PlatformOperationParams<"platform/users/put">) =>
  USER_OPERATIONS["platform/users/put"].result.parse(await request("PUT", "", input));
const lookup = async (query: string) =>
  USER_OPERATIONS["platform/users/get"].result.parse(await request("GET", "/lookup?" + query)).user;
const list = async (query: string) =>
  USER_OPERATIONS["platform/users/list"].result.parse(await request("GET", "?" + query));

it("converges on one pending user and paginates across company and local accounts", async () => {
  const input = { ...person("CaseSensitive"), name: "Test_100%" };
  const writes = await Promise.all([put(input), put(input)]);
  expect(writes.map(r => r.created).sort()).toEqual([false, true]);
  const user = writes[0]!.user;
  expect(writes[1]!.user).toEqual(user);
  expect(user).toMatchObject({ email: input.email.toLowerCase(), emailVerified: false, revision: 1,
    bindingState: "unbound", expectedIssuer: oidc.issuer, suspended: false, role: "user" });
  expect(await lookup("externalId=CaseSensitive")).toEqual(user);
  await request("GET", "/lookup?externalId=casesensitive", undefined, 404);
  await request("GET", "/lookup?externalId=x&userId=y", undefined, 400);
  const local = (await list("bindingState=local")).users.find(u => u.emergencyAdmin)!;
  expect(await lookup("userId=" + local.id)).toEqual(local);
  const first = await list("limit=1");
  expect(first.nextCursor).toBe(first.users[0]!.id);
  const rest = await list("cursor=" + first.nextCursor);
  const ids = [...first.users, ...rest.users].map(u => u.id);
  expect(ids).toEqual(expect.arrayContaining([local.id, user.id]));
  expect(new Set(ids).size).toBe(ids.length);
  expect(rest.nextCursor).toBeNull();
  expect((await list("identitySource=company&bindingState=unbound&status=active&search=_100%25&email=" + input.email)).users).toEqual([user]);
  await request("PUT", "", { ...input, externalId: "another" }, 409);
  await request("PUT", "", { ...input, email: local.email, adoptUserId: local.id, expectedRevision: local.revision }, 409);
  await request("POST", "/" + local.id + "/suspend", { reason }, 409);
  await request("POST", "/" + local.id + "/reset-identity", { reason, expectedRevision: local.revision }, 409, recovery);
  expect(await lookup("userId=" + local.id)).toEqual(local);
});

it("requires explicit revision-checked adoption and preserves the existing login", async () => {
  const input = person("adopt");
  const login = await admitCompanyIdentity(fixture.db, oidc, {
    iss: oidc.issuer, sub: "original", email: input.email, email_verified: true, name: "Provider name",
  }, { admitted: true, admin: true });
  const adoptUserId = login!.userId;
  await request("PUT", "", input, 409);
  await request("PUT", "", { ...input, adoptUserId }, 400);
  await request("PUT", "", { ...input, adoptUserId, expectedRevision: 7 }, 409);
  await request("PUT", "", { ...input, adoptUserId, expectedRevision: 0, email: "wrong@example.test" }, 409);
  const { user, created } = await put({ ...input, adoptUserId, expectedRevision: 0 });
  expect(created).toBe(false);
  expect(user).toMatchObject({ id: adoptUserId, identity: identity("original"), emailVerified: true, role: "admin", revision: 1 });
  await request("PUT", "", { ...input, adoptUserId, expectedRevision: 1, externalId: "replacement" }, 409);
  await request("PUT", "", { ...input, identity: identity("other") }, 409);
  expect(user.name).toBe("Provider name");
  expect(user.providerCheckedAt).toBeTruthy();
  expect((await put({ ...input, name: "Directory rename", email: input.email.toUpperCase() })).user).toEqual(user);
  await request("PUT", "", { ...input, expectedRevision: 1, email: "changed@example.test" }, 409);
  expect(await lookup("userId=" + adoptUserId)).toEqual(user);
});

it("requires a current revision to change the email of a pending exact-mode account", async () => {
  const input = person("pending");
  const { user } = await put(input);
  expect(user).toMatchObject({ bindingState: "unbound", expectedIssuer: oidc.issuer, providerCheckedAt: null });
  const edit = { ...input, email: "pending-new@example.test" };
  await request("PUT", "", edit, 409);
  const updated = await put({ ...edit, expectedRevision: user.revision });
  expect(updated.user).toMatchObject({ id: user.id, email: edit.email, revision: user.revision + 1 });
  await request("PUT", "", { ...input, expectedRevision: user.revision }, 409);
  await request("PUT", "", input, 409);
  expect((await put(edit)).user).toEqual(updated.user);
});

it("prebinds without admission, then resets atomically and invalidates the former person's credentials", async () => {
  const { db } = fixture;
  const input = { ...person("migrate"), identity: identity("before") };
  const { user } = await put(input);
  const userId = user.id;
  const reset = "/" + userId + "/reset-identity";
  const accounts = () => db.select().from(schema.account).where(eq(schema.account.userId, userId));
  const read = async () => (await db.select().from(schema.user).where(eq(schema.user.id, userId)))[0]!;
  expect(await read()).toMatchObject({ companyAdmitted: false, providerCheckedAt: null, accessVersion: 0 });
  expect(await accounts()).toMatchObject([{ providerId: companyProviderId(oidc), accountId: "before" }]);
  expect((await put(input)).user).toEqual(user);
  await request("GET", "", undefined, 403, recovery);
  await request("POST", reset, { reason, expectedRevision: 1 }, 403);
  await request("POST", reset, { reason }, 400, recovery);
  await request("PUT", "", { ...person("other"), identity: input.identity }, 409);

  const login = await admitCompanyIdentity(db, oidc, {
    iss: oidc.issuer, sub: "before", email: input.email, name: input.name, email_verified: true,
  }, { admitted: true, admin: true, directoryGroups: ["admins"] });
  expect(login?.userId).toBe(userId);
  const expectedRevision = (await read()).provisioningRevision;
  const now = new Date();
  const organizationId = "team";
  await db.insert(schema.organization).values({ id: organizationId, name: "Team", slug: "team", createdAt: now });
  await db.insert(schema.member).values({ id: "membership", userId, organizationId, role: "admin", createdAt: now });
  const [universe] = await db.insert(schema.universes).values({ organizationId, name: "Work", handle: "work", lightspeedUniverseId: crypto.randomUUID() }).returning();
  await db.insert(schema.universeGrants).values({ universeId: universe!.id, userId, role: "owner" });
  await db.insert(schema.session).values({ id: "browser", userId, token: "session", expiresAt: new Date(Date.now() + 60_000) });
  await db.insert(schema.apikey).values(["personal", "serviceUser"].map(configId => ({
    id: configId, configId, key: configId, referenceId: userId, createdAt: now, updatedAt: now,
  })));
  await db.insert(schema.credentialBindings).values({ keyId: "personal", userId, createdBy: userId });
  const clientId = "client";
  await db.insert(schema.oauthClient).values({ id: clientId, clientId, redirectUris: [] });
  const [app] = await db.insert(schema.applications).values({ organizationId, name: "App", createdBy: userId }).returning();
  await db.insert(schema.oauthApps).values({ applicationId: app!.id, organizationId, clientId, universeScope: "organization", createdBy: userId });
  await db.insert(schema.oauthAppGrants).values({ clientId, userId, accessVersion: 0 });
  const token = { id: "token", userId, clientId, scopes: [], token: "token" };
  await db.insert(schema.oauthAccessToken).values(token);
  await db.insert(schema.oauthRefreshToken).values(token);
  await db.insert(schema.oauthConsent).values({ id: "consent", userId, clientId, scopes: [] });

  // Force a late conflict after the old account was removed in the transaction.
  const owner = await put(person("owner"));
  await db.insert(schema.account).values({ id: "taken", userId: owner.user.id, providerId: companyProviderId(oidc), accountId: "taken" });
  await request("POST", reset, { reason, expectedRevision, identity: identity("taken") }, 409, recovery);
  expect(await accounts()).toMatchObject([{ accountId: "before" }]);
  expect(await read()).toMatchObject({ companyAdmitted: true, role: "admin", accessVersion: 0, provisioningRevision: expectedRevision });
  expect(await db.select().from(schema.session).where(eq(schema.session.userId, userId))).toHaveLength(1);

  await request("POST", reset, { reason, expectedRevision }, 200, recovery);
  expect(await accounts()).toEqual([]);
  expect(await read()).toMatchObject({
    oidcIssuer: null, oidcSubject: null, expectedIssuer: oidc.issuer, companyAdmitted: false,
    role: "user", directoryGroups: [], emailVerified: false, providerCheckedAt: null,
    accessVersion: 1, provisioningRevision: expectedRevision + 1,
  });
  for (const table of [schema.session, schema.credentialBindings, schema.oauthAccessToken,
    schema.oauthRefreshToken, schema.oauthConsent, schema.oauthAppGrants]) {
    expect(await db.select().from(table).where(eq(table.userId, userId))).toEqual([]);
  }
  expect(await db.select().from(schema.apikey)).toMatchObject([{ configId: "serviceUser" }]);
  expect(await db.select().from(schema.member)).toContainEqual(expect.objectContaining({ userId, role: "admin" }));
  expect(await db.select().from(schema.universeGrants)).toMatchObject([{ userId, role: "owner" }]);
  await request("PUT", "", input, 409);
  await request("POST", reset, { reason, expectedRevision }, 409, recovery);
  const audit = await db.select().from(schema.identityAudit).where(and(
    eq(schema.identityAudit.action, "user.reset_identity"), eq(schema.identityAudit.targetId, userId),
  ));
  expect(audit).toMatchObject([{ actorId: "deploymentWorkload:recovery", targetId: userId,
    details: { reason, issuer: issuer.issuer, subject: "recovery", credentialKind: "federated" } }]);
  await request("POST", reset, { reason, expectedRevision: expectedRevision + 1, identity: identity("after") }, 200, recovery);
  expect(await accounts()).toMatchObject([{ userId, accountId: "after" }]);
  expect(await lookup("userId=" + userId)).toMatchObject({ identity: identity("after"), expectedIssuer: null });
});

it("keeps suspension through sync and reset and rejects stale events after restore", async () => {
  const input = person("suspended");
  const { user } = await put(input);
  const prefix = "/" + user.id;
  await request("POST", prefix + "/suspend", { reason }, 403, recovery);
  await request("POST", prefix + "/suspend", { reason, expectedRevision: 1 });
  await request("POST", prefix + "/suspend", { reason });
  expect((await put(input)).user).toMatchObject({ suspended: true, revision: 2 });
  await request("POST", prefix + "/restore", { reason, expectedRevision: 1 }, 409);
  await request("POST", prefix + "/reset-identity", { reason, expectedRevision: 2, identity: identity("new") }, 200, recovery);
  expect((await list("status=suspended&bindingState=bound&externalId=suspended")).users).toMatchObject([{ id: user.id, revision: 3 }]);
  await request("POST", prefix + "/restore", { reason, expectedRevision: 3 });
  await request("POST", prefix + "/restore", { reason });
  await request("POST", prefix + "/suspend", { reason, expectedRevision: 1 }, 409);
  expect(await lookup("userId=" + user.id)).toMatchObject({ revision: 4, suspended: false, identity: identity("new") });
});

it("refuses mixed-case local email collisions and pins migration to the configured issuer", async () => {
  const local = { id: "local", name: "Local", email: "Local@example.test" };
  await fixture.db.insert(schema.user).values(local);
  await request("PUT", "", person("local"), 409);
  await request("PUT", "", { ...person("local"), adoptUserId: local.id, expectedRevision: 0 }, 409);
  await request("POST", "/local/suspend", { reason }, 409);
  await request("POST", "/local/reset-identity", { reason, expectedRevision: 0 }, 409, recovery);
  expect((await list("email=local@example.test")).users).toMatchObject([local]);
  const replacement = { issuer: "https://other.example.test", subject: "other" };
  await request("PUT", "", { ...person("wrong"), identity: replacement }, 409);
  const { user } = await put(person("pinned"));
  await request("POST", "/" + user.id + "/reset-identity", {
    reason, expectedRevision: user.revision, identity: replacement,
  }, 409, recovery);
  expect(await lookup("externalId=pinned")).toEqual(user);
});

it("requires adoption before resetting an account in claim mode, including exact replacements", async () => {
  const input = person("legacy");
  const login = await admitCompanyIdentity(fixture.db, oidc, {
    iss: oidc.issuer, sub: "legacy", email: input.email,
  }, { admitted: true, admin: false });
  const user = await lookup("userId=" + login!.userId);
  const { app } = await identityTestApp(fixture.db, {
    ...fixture.env, oidc: { ...oidc, bindingMode: "claim", bindingClaim: "employee" },
  });
  const reset = "/" + user.id + "/reset-identity";
  for (const replacement of [undefined, identity("replacement")]) {
    const error = await request("POST", reset, { reason, expectedRevision: user.revision, identity: replacement }, 409, recovery, app);
    expect(error).toMatchObject({ detail: expect.stringContaining("externalId") });
  }
  expect(await lookup("userId=" + user.id)).toEqual(user);
  const adopted = await put({ ...input, adoptUserId: user.id, expectedRevision: user.revision });
  await request("POST", reset, { reason, expectedRevision: adopted.user.revision }, 200, recovery, app);
});

it("forbids a company administrator from suspending or resetting their own account", async () => {
  const login = await admitCompanyIdentity(fixture.db, oidc, {
    iss: oidc.issuer, sub: "self", email: "self@example.test",
  }, { admitted: true, admin: true });
  const userId = login!.userId;
  const token = crypto.randomUUID();
  await fixture.db.insert(schema.session).values({
    id: "self", userId, token, sessionKind: "cli", expiresAt: new Date(Date.now() + 3_600_000),
  });
  const user = await lookup("userId=" + userId);
  await request("GET", "/lookup?userId=" + userId, undefined, 200, token);
  await request("POST", "/" + userId + "/suspend", { reason }, 403, token);
  await request("POST", "/" + userId + "/reset-identity", { reason, expectedRevision: user.revision }, 403, token);
  expect(await lookup("userId=" + userId)).toEqual(user);
});
