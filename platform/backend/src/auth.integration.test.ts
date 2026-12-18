import { createHash } from "node:crypto";
import { LightspeedClient } from "@lightspeed-ai/sdk";
import { creatingRuntime } from "../test/creating-runtime.js";
import { workloadIssuer } from "../test/workload-issuer.js";
import { federationConfig } from "./federation-config.js";
import { WorkloadFederation } from "./federation.js";
import { afterAll, beforeAll, beforeEach, expect, it, vi } from "vitest";
import { exportJWK, generateKeyPair, SignJWT, type JWTPayload } from "jose";
import { eq } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { identityFixture, identityEnv, identityTestApp, responseCookies } from "../test/identity-fixture.js";
import type { OidcConfig } from "./env.js";
import * as companyIdentity from "./company-identity.js";
import { createAuth } from "./auth.js";

const issuer = identityEnv.oidc!.issuer;
const tokens = new Map<string, { nonce: string; challenge: string; claims: JWTPayload; missingToken?: boolean; wrongSignature?: boolean; accessClaims?: JWTPayload; wrongAccessSignature?: boolean }>();
let keys: Awaited<ReturnType<typeof generateKeyPair>>;
let wrongKeys: Awaited<ReturnType<typeof generateKeyPair>>;
let fixture: Awaited<ReturnType<typeof identityFixture>>;
let fetchMock: ReturnType<typeof vi.fn>;
let providerFetch: typeof fetch;

beforeAll(async () => {
  keys = await generateKeyPair("RS256");
  wrongKeys = await generateKeyPair("RS256");
  const jwk = { ...await exportJWK(keys.publicKey), alg: "RS256", kid: "test" };
  fetchMock = vi.fn(async (input: string | URL | Request, init?: RequestInit) => {
    const url = new URL(input instanceof Request ? input.url : input);
    if (url.origin !== issuer) throw new Error(`Unexpected outbound request: ${url.origin}`);
    if (url.pathname.endsWith("openid-configuration")) return Response.json({
      issuer, authorization_endpoint: `${issuer}/authorize`, token_endpoint: `${issuer}/token`, jwks_uri: `${issuer}/jwks`,
      userinfo_endpoint: `${issuer}/userinfo`, id_token_signing_alg_values_supported: ["RS256"],
    });
    if (url.pathname === "/jwks") return Response.json({ keys: [jwk] });
    if (url.pathname === "/userinfo") return Response.json({ sub: "subject-1" });
    if (url.pathname !== "/token") throw new Error("Unexpected provider endpoint");
    const body = new URLSearchParams(String(init?.body));
    const attempt = tokens.get(body.get("code")!);
    if (!attempt) return Response.json({ error: "invalid_grant" }, { status: 400 });
    tokens.delete(body.get("code")!);
    expect(createHash("sha256").update(body.get("code_verifier")!).digest("base64url")).toBe(attempt.challenge);
    const claims = { iss: issuer, aud: "lightspeed", sub: "subject-1", email: "user@example.test", name: "Company User",
      iat: Math.floor(Date.now() / 1000), exp: Math.floor(Date.now() / 1000) + 300,
      groups: ["lightspeed-users"], nonce: attempt.nonce, ...attempt.claims };
    const idToken = await new SignJWT(claims).setProtectedHeader({ alg: "RS256", kid: "test" })
      .sign(attempt.wrongSignature ? wrongKeys.privateKey : keys.privateKey);
    const accessToken = attempt.accessClaims ? await new SignJWT({ iss: issuer, aud: "urn:lightspeed", sub: "subject-1",
      iat: Math.floor(Date.now() / 1000), exp: Math.floor(Date.now() / 1000) + 300, ...attempt.accessClaims })
      .setProtectedHeader({ alg: "RS256", kid: "test" }).sign(attempt.wrongAccessSignature ? wrongKeys.privateKey : keys.privateKey) : "synthetic-provider-access-secret";
    return Response.json({ token_type: "Bearer", access_token: accessToken, refresh_token: "synthetic-refresh-secret",
      expires_in: 300, ...(attempt.missingToken ? {} : { id_token: idToken }) });
  });
  providerFetch = fetchMock.getMockImplementation() as typeof fetch;
  vi.stubGlobal("fetch", fetchMock);
  fixture = await identityFixture();
}, 30000);

afterAll(async () => { await fixture?.postgres.close(); vi.unstubAllGlobals(); });
beforeEach(async () => {
  await fixture.postgres.exec('DELETE FROM "session"; DELETE FROM "identity_audit"; DELETE FROM "user" WHERE identity_source = \'company\';');
  tokens.clear();
  fetchMock.mockClear();
  fetchMock.mockImplementation(providerFetch);
});

async function login(claims: JWTPayload = {}, options: { missingToken?: boolean; wrongSignature?: boolean; state?: string; accessClaims?: JWTPayload; wrongAccessSignature?: boolean } = {}, target: Pick<typeof fixture, "env" | "request"> = fixture) {
  const start = await target.request("/api/auth/sign-in/social", {
    provider: companyIdentity.companyProviderId(target.env.oidc!), callbackURL: `${target.env.baseUrl}/app/`, errorCallbackURL: `${target.env.baseUrl}/app/login`,
    additionalParams: { resource: "attacker-resource" }, scopes: ["offline_access"],
  });
  expect(start.status).toBe(200);
  const url = new URL(((await start.json()) as { url: string }).url);
  expect(url.searchParams.get("resource")).toBe("urn:lightspeed");
  expect(url.searchParams.get("scope")).not.toContain("offline_access");
  expect(url.searchParams.get("code_challenge_method")).toBe("S256");
  expect(url.searchParams.get("nonce")).toBeTruthy();
  const code = crypto.randomUUID();
  tokens.set(code, { nonce: url.searchParams.get("nonce")!, challenge: url.searchParams.get("code_challenge")!, claims, ...options });
  const callback = new URL(url.searchParams.get("redirect_uri")!);
  callback.searchParams.set("code", code);
  callback.searchParams.set("state", options.state ?? url.searchParams.get("state")!);
  const response = await target.request(callback.pathname + callback.search, undefined, responseCookies(start));
  const cookie = responseCookies(response);
  return { response, cookie, callback, initCookie: responseCookies(start) };
}

async function emergency() {
  const response = await fixture.request("/api/auth/sign-in/email", { email: identityEnv.adminEmail, password: identityEnv.adminPassword });
  expect(response.status).toBe(200);
  return responseCookies(response);
}
async function companyUser() {
  return (await fixture.db.select().from(schema.user).where(eq(schema.user.identitySource, "company")))[0]!;
}

it.each([
  ["enabled", identityEnv.oidc, "emergency.sign_in"],
  ["disabled", null, "password.sign_in"],
] as const)("audits bootstrap admin password sign-in with SSO %s", async (_name, oidc, action) => {
  const auth = createAuth(fixture.db, { ...identityEnv, oidc });
  const response = await auth.handler(new Request(`${identityEnv.baseUrl}/api/auth/sign-in/email`, {
    method: "POST", headers: { "content-type": "application/json", origin: identityEnv.baseUrl },
    body: JSON.stringify({ email: identityEnv.adminEmail, password: identityEnv.adminPassword }),
  }));
  expect(response.status).toBe(200);
  const admin = (await fixture.db.select().from(schema.user).where(eq(schema.user.email, identityEnv.adminEmail!)))[0]!;
  expect(admin.emergencyAdmin).toBe(true);
  expect(await fixture.db.select().from(schema.identityAudit)).toEqual([
    expect.objectContaining({ actorId: admin.id, targetId: admin.id, action, outcome: "success" }),
  ]);
});

it.each([
  [["lightspeed-users"], "user"], [["lightspeed-admins"], "admin"], [["lightspeed-users", "lightspeed-admins"], "admin"],
])("admits %j with local platform role %s and no universe membership", async (groups, role) => {
  const { cookie } = await login({ groups });
  const me = await fixture.request("/api/ui/me", undefined, cookie);
  expect(me.status).toBe(200);
  expect(((await me.json()) as { user: unknown }).user).toMatchObject({ role, identitySource: "company", companyAdmitted: true });
  expect(await (await fixture.request("/api/ui/universes", undefined, cookie)).json()).toEqual([]);
  const account = (await fixture.db.select().from(schema.account).where(eq(schema.account.userId, (await companyUser()).id)))[0]!;
  expect([account.accessToken, account.refreshToken, account.idToken]).toEqual([null, null, null]);
  const audit = JSON.stringify(await fixture.db.select().from(schema.identityAudit));
  expect(audit).not.toContain("secret");
});

it.each([
  ["no entitlement", { groups: [] }], ["missing entitlement", { groups: undefined }], ["malformed entitlement", { groups: [42] }],
  ["wrong issuer", { iss: "https://other.example.test" }], ["wrong audience", { aud: "another-app" }],
  ["expired token", { exp: 1 }], ["missing expiry", { exp: undefined }], ["missing subject", { sub: undefined }],
  ["wrong nonce", { nonce: "wrong" }], ["missing nonce", { nonce: undefined }], ["missing email", { email: undefined }],
])("refuses %s before creating a company user or session", async (_name, claims) => {
  const { cookie } = await login(claims as JWTPayload);
  expect((await fixture.request("/api/ui/me", undefined, cookie)).status).toBe(401);
  expect(await companyUser()).toBeUndefined();
});

it.each([{ missingToken: true }, { wrongSignature: true }, { state: "unrelated-state" }])("refuses invalid protocol response %j", async (options) => {
  await login({}, options);
  expect(await companyUser()).toBeUndefined();
});

it("preserves identity across email changes, refuses collisions and never links local accounts", async () => {
  await login();
  const original = await companyUser();
  await login({ email: "changed@example.test" });
  expect(await companyUser()).toMatchObject({ id: original.id, email: "changed@example.test" });
  const collision = await login({ sub: "different-subject", email: "changed@example.test" });
  expect((await fixture.request("/api/ui/me", undefined, collision.cookie)).status).toBe(401);
  const localCollision = await login({ sub: "local-collision", email: identityEnv.adminEmail! });
  expect((await fixture.request("/api/ui/me", undefined, localCollision.cookie)).status).toBe(401);
});

async function bindingApp(config: Partial<OidcConfig>) {
  return identityTestApp(fixture.db, { ...identityEnv, oidc: { ...identityEnv.oidc!, ...config } });
}

async function provision(overrides: Partial<typeof schema.user.$inferInsert> = {}) {
  const [row] = await fixture.db.insert(schema.user).values({
    id: crypto.randomUUID(), identitySource: "company", externalId: "Employee-1", provisionedAt: new Date(),
    provisioningRevision: 1, expectedIssuer: issuer, name: "Company User", email: "user@example.test",
    ...overrides,
  }).returning();
  return row!;
}

async function loginStatus(target: Pick<typeof fixture, "env" | "request">, claims: JWTPayload = {}) {
  const { cookie } = await login(claims, {}, target);
  return (await target.request("/api/ui/me", undefined, cookie)).status;
}

it("defaults to exact binding and allows prebound accounts with creation disabled", async () => {
  const target = await bindingApp({ autoCreate: false });
  expect(await loginStatus(target)).toBe(401);
  expect(await companyUser()).toBeUndefined();
  const pending = await provision();
  expect(await loginStatus(fixture)).toBe(401);
  expect(await companyUser()).toMatchObject({ oidcSubject: null, provisioningRevision: 1 });
  await fixture.db.update(schema.user).set({ oidcIssuer: issuer, oidcSubject: "subject-1", expectedIssuer: null })
    .where(eq(schema.user.id, pending.id));
  expect(await loginStatus(target)).toBe(401);
  await fixture.db.insert(schema.account).values({
    id: crypto.randomUUID(), userId: pending.id, providerId: companyIdentity.companyProviderId(target.env.oidc!), accountId: "subject-1",
  });
  expect(await loginStatus(target)).toBe(200);
  expect(await companyUser()).toMatchObject({ id: pending.id, companyAdmitted: true });
});

it.each([true, undefined])("binds by trusted email with email_verified=%s and follows subsequent renames", async verified => {
  const target = await bindingApp({ bindingMode: "email", autoCreate: false });
  const pending = await provision();
  const claims = { email: "USER@example.test", email_verified: verified };
  expect(await loginStatus(target, claims)).toBe(200);
  expect(await companyUser()).toMatchObject({
    id: pending.id, oidcIssuer: issuer, oidcSubject: "subject-1", expectedIssuer: null,
    emailVerified: true, provisioningRevision: 2,
  });
  expect(await loginStatus(target, claims)).toBe(200);
  expect((await companyUser()).provisioningRevision).toBe(2);
  expect(await loginStatus(target, { ...claims, email: "renamed@example.test" })).toBe(200);
  expect(await companyUser()).toMatchObject({ id: pending.id, email: "renamed@example.test", provisioningRevision: 3 });
  expect(await fixture.db.select().from(schema.account).where(eq(schema.account.userId, pending.id))).toEqual([
    expect.objectContaining({ providerId: companyIdentity.companyProviderId(target.env.oidc!), accountId: "subject-1", idToken: null }),
  ]);
});

it.each([
  { provisionedAt: null }, { expectedIssuer: "https://another.example.test" }, { banned: true }, { emergencyAdmin: true },
])("rejects ineligible email targets %j without falling back to signup", async overrides => {
  const target = await bindingApp({ bindingMode: "email" });
  const pending = await provision(overrides);
  expect(await loginStatus(target, { email_verified: true })).toBe(401);
  expect(await companyUser()).toEqual(pending);
});

it("requires admission and refuses unverified email, local accounts and already bound subjects", async () => {
  const target = await bindingApp({ bindingMode: "email" });
  const pending = await provision({ expectedIssuer: null });
  expect(await loginStatus(target, { groups: [] })).toBe(401);
  expect(await loginStatus(target, { email_verified: false })).toBe(401);
  expect(await loginStatus(target, { email: identityEnv.adminEmail, email_verified: true })).toBe(401);
  expect(await companyUser()).toEqual(pending);
  expect(await emergency()).toBeTruthy();
  expect(await loginStatus(target)).toBe(200);
  expect(await loginStatus(target, { sub: "second" })).toBe(401);
  expect((await companyUser()).oidcSubject).toBe("subject-1");
});

const claimBinding = { bindingMode: "claim", bindingClaim: "employee_id" } as const;

it("matches an exact ID-token claim independently of email and pins it on subsequent logins", async () => {
  const target = await bindingApp({ ...claimBinding, autoCreate: false });
  const pending = await provision();
  for (const employee_id of [undefined, ["Employee-1"], "employee-1", "Employee-1 "]) {
    expect(await loginStatus(target, { employee_id })).toBe(401);
  }
  expect(await companyUser()).toEqual(pending);
  const claims = { employee_id: pending.externalId, email: "other@example.test" };
  const first = await login(claims, {}, target);
  expect((await target.request("/api/ui/me", undefined, first.cookie)).status).toBe(200);
  expect(await companyUser()).toMatchObject({ id: pending.id, email: claims.email, provisioningRevision: 2 });
  expect(await loginStatus(target, { ...claims, employee_id: "Employee-2" })).toBe(401);
  expect((await target.request("/api/ui/me", undefined, first.cookie)).status).toBe(401);
  expect(await loginStatus(target)).toBe(401);
  expect(await loginStatus(target, claims)).toBe(200);
});

it("never falls through to automatic creation when claim, subject or email conflict", async () => {
  const target = await bindingApp(claimBinding);
  const pending = await provision();
  const other = await provision({ externalId: "Employee-2", email: "other@example.test" });
  expect(await loginStatus(target, { employee_id: other.externalId })).toBe(401);
  expect(await loginStatus(target, { employee_id: "unknown" })).toBe(401);
  expect(await loginStatus(target, { employee_id: pending.externalId, email: identityEnv.adminEmail })).toBe(401);
  expect(await loginStatus(target, { employee_id: pending.externalId })).toBe(200);
  expect(await loginStatus(target, { employee_id: pending.externalId, sub: "second", email: "new@example.test" })).toBe(401);
  expect(await fixture.db.select().from(schema.user).where(eq(schema.user.identitySource, "company"))).toHaveLength(2);
});

it("binds only one competing subject to a pending user", async () => {
  const target = await bindingApp({ bindingMode: "email" });
  const pending = await provision();
  const results = await Promise.all(["left", "right"].map(sub => loginStatus(target, { sub })));
  expect(results.sort()).toEqual([200, 401]);
  const user = await companyUser();
  expect(user.provisioningRevision).toBe(2);
  expect(await fixture.db.select().from(schema.account).where(eq(schema.account.userId, pending.id))).toEqual([
    expect.objectContaining({ accountId: user.oidcSubject }),
  ]);
});

it("rejects a callback if provisioning changes between admission and session creation", async () => {
  const target = await bindingApp({ bindingMode: "email" });
  const pending = await provision();
  const admit = companyIdentity.admitCompanyIdentity;
  const spy = vi.spyOn(companyIdentity, "admitCompanyIdentity").mockImplementationOnce(async (...args) => {
    const identity = await admit(...args);
    await fixture.db.update(schema.user).set({ provisioningRevision: 3, emailVerified: false }).where(eq(schema.user.id, pending.id));
    return identity;
  });
  try {
    expect(await loginStatus(target, { email_verified: true })).toBe(401);
    expect(await companyUser()).toMatchObject({ provisioningRevision: 3, emailVerified: false });
    expect(await fixture.db.select().from(schema.session)).toHaveLength(0);
  } finally { spy.mockRestore(); }
});

it("discards a session if a provisioning write races the insert itself", async () => {
  const target = await bindingApp({ bindingMode: "email" });
  await provision();
  await fixture.postgres.exec(`
    CREATE FUNCTION simulate_revision_change() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
      UPDATE "user" SET provisioning_revision = provisioning_revision + 1 WHERE id = NEW.user_id;
      RETURN NEW;
    END $$;
    CREATE TRIGGER race_session BEFORE INSERT ON "session" FOR EACH ROW EXECUTE FUNCTION simulate_revision_change();
  `);
  try {
    expect(await loginStatus(target)).toBe(401);
    expect((await companyUser()).provisioningRevision).toBe(3);
    expect(await fixture.db.select().from(schema.session)).toHaveLength(0);
  } finally {
    await fixture.postgres.exec('DROP TRIGGER race_session ON "session"; DROP FUNCTION simulate_revision_change();');
  }
});

it("demotes existing sessions and revokes all of them when company admission disappears", async () => {
  const first = await login({ groups: ["lightspeed-admins"] });
  const second = await login({ groups: ["lightspeed-users"] });
  expect(((await (await fixture.request("/api/ui/me", undefined, first.cookie)).json()) as { user: { role: string } }).user.role).toBe("user");
  const denied = await login({ groups: [] });
  for (const { cookie } of [first, second, denied]) expect((await fixture.request("/api/ui/me", undefined, cookie)).status).toBe(401);
  expect(await companyUser()).toMatchObject({ role: "user", companyAdmitted: false });
  const restored = await login();
  expect((await fixture.request("/api/ui/me", undefined, restored.cookie)).status).toBe(200);
  expect((await fixture.request("/api/ui/me", undefined, first.cookie)).status).toBe(401);
});

it("bounds company sessions without sliding and rejects browser bearer tokens and expired cookies", async () => {
  const { cookie } = await login();
  const user = await companyUser();
  const [session] = await fixture.db.select().from(schema.session).where(eq(schema.session.userId, user.id));
  expect(session!.expiresAt.getTime() - user.providerCheckedAt!.getTime()).toBeLessThanOrEqual(28800000);
  await fixture.request("/api/ui/me", undefined, cookie);
  const [again] = await fixture.db.select().from(schema.session).where(eq(schema.session.id, session!.id));
  expect(again!.expiresAt).toEqual(session!.expiresAt);
  const bearer = await fixture.app.request(`${identityEnv.baseUrl}/api/ui/me`, { headers: { authorization: `Bearer ${session!.token}` } });
  expect(bearer.status).toBe(401);
  await fixture.db.update(schema.session).set({ expiresAt: new Date(0) }).where(eq(schema.session.id, session!.id));
  expect((await fixture.request("/api/ui/me", undefined, cookie)).status).toBe(401);
  expect((await fixture.app.request(`${identityEnv.baseUrl}/api/ui/me`, { headers: { authorization: `Bearer ${session!.token}` } })).status).toBe(401);
});

it("enforces suspension across auth routes, reauthentication and reinstatement without reviving old sessions", async () => {
  const adminCookie = await emergency();
  const { cookie } = await login();
  const user = await companyUser();
  expect((await fixture.request("/api/auth/admin/ban-user", { userId: user.id, banExpiresIn: 1 }, adminCookie)).status).toBe(200);
  expect((await fixture.request("/api/auth/update-user", { name: "changed" }, cookie)).status).toBe(401);
  expect(await (await fixture.request("/api/auth/get-session", undefined, cookie)).json()).toBeNull();
  expect((await fixture.request("/api/ui/me", undefined, (await login()).cookie)).status).toBe(401);
  await fixture.request("/api/auth/admin/unban-user", { userId: user.id }, adminCookie);
  expect((await fixture.request("/api/ui/me", undefined, cookie)).status).toBe(401);
  expect((await fixture.request("/api/ui/me", undefined, (await login()).cookie)).status).toBe(200);
  expect((await fixture.db.select().from(schema.identityAudit)).map((r) => r.action)).toEqual(expect.arrayContaining(["emergency.sign_in", "user.suspend", "user.reinstate"]));
});

it("blocks password, profile/role injection, linking and alternate login paths for company users", async () => {
  const adminCookie = await emergency();
  const { cookie } = await login({ groups: ["lightspeed-admins"] });
  const user = await companyUser();
  for (const [path, body] of [
    ["/admin/set-user-password", { userId: user.id, newPassword: "new-test-password" }],
    ["/admin/update-user", { userId: user.id, data: { role: "admin" } }],
    ["/admin/update-user", { userId: user.id, data: { emergencyAdmin: true } }],
    ["/admin/update-user", { userId: user.id, data: { banned: false } }],
  ] as const) expect((await fixture.request(`/api/auth${path}`, body, adminCookie)).status).toBe(403);
  expect((await fixture.request("/api/auth/change-password", { currentPassword: "x", newPassword: "new-test-password" }, cookie)).status).toBe(403);
  expect((await fixture.request("/api/auth/sign-in/email", { email: user.email, password: "new-test-password" })).status).toBe(401);
  for (const path of ["/link-social", "/set-password", "/reset-password", "/admin/impersonate-user", "/organization/add-member"]) {
    expect((await fixture.request(`/api/auth${path}`, {}, cookie)).status).toBe(404);
  }
  expect((await fixture.request("/api/auth/sign-in/social", { provider: companyIdentity.companyProviderId(identityEnv.oidc!), idToken: { token: "anything" } })).status).toBe(403);
  expect((await fixture.request("/api/auth/sign-in/social", { provider: "github" })).status).toBe(403);
});

it("validates JWT access-token entitlements against their own audience and the ID-token subject", async () => {
  const target = await identityFixture({ ...identityEnv, oidc: { ...identityEnv.oidc!, claimsToken: "access", audience: "urn:lightspeed" } });
  try {
    for (const accessClaims of [
      { groups: ["lightspeed-users"], aud: "wrong" },
      { groups: ["lightspeed-users"], iss: "https://wrong.example.test" },
      { groups: ["lightspeed-users"], sub: "someone-else" },
      { groups: ["lightspeed-users"], exp: 1 }, { groups: [] },
      { groups: ["lightspeed-users"], iat: Math.floor(Date.now() / 1000) + 600 },
    ]) {
      const denied = await login({}, { accessClaims }, target);
      expect((await target.request("/api/ui/me", undefined, denied.cookie)).status).toBe(401);
    }
    const signature = await login({}, { accessClaims: { groups: ["lightspeed-users"] }, wrongAccessSignature: true }, target);
    expect((await target.request("/api/ui/me", undefined, signature.cookie)).status).toBe(401);
    const opaque = await login({}, {}, target);
    expect((await target.request("/api/ui/me", undefined, opaque.cookie)).status).toBe(401);
    const allowed = await login({ groups: [] }, { accessClaims: { groups: ["lightspeed-admins"] } }, target);
    expect((await target.request("/api/ui/me", undefined, allowed.cookie)).status).toBe(200);
    expect((await target.db.select().from(schema.user).where(eq(schema.user.identitySource, "company")))[0]?.role).toBe("admin");
  } finally { await target.postgres.close(); }
}, 30000);

it("keeps account membership and universe grants distinct on existing sessions", async () => {
  const adminCookie = await emergency();
  const { cookie } = await login();
  const company = await companyUser();
  const org = crypto.randomUUID();
  await fixture.db.insert(schema.organization).values({ id: org, name: "Local roles", slug: org, createdAt: new Date() });
  await fixture.db.insert(schema.member).values({ id: crypto.randomUUID(), organizationId: org, userId: company.id, role: "member", createdAt: new Date() });
  const [universe] = await fixture.db.insert(schema.universes).values({ organizationId: org, name: "Local roles", handle: org, lightspeedUniverseId: crypto.randomUUID() }).returning();
  const base = `/api/v1/platform/universes/${universe!.id}/grants`;
  const grant = { principal: { kind: "user", id: company.id }, role: "viewer" };
  const added = await fixture.request(base, grant, adminCookie, "PUT");
  expect(added.status).toBe(200);
  const { grant: granted } = await added.json() as { grant: { id: string } };
  const renewed = await login();
  expect((await fixture.db.select().from(schema.member).where(eq(schema.member.organizationId, org)))[0]?.role).toBe("member");
  expect((await fixture.request(base, { ...grant, role: "owner" }, cookie, "PUT")).status).toBe(403);
  expect((await fixture.request(base, { ...grant, role: "operator" }, adminCookie, "PUT")).status).toBe(200);
  for (const activeCookie of [cookie, renewed.cookie]) {
    const listed = await (await fixture.request("/api/ui/universes", undefined, activeCookie)).json() as Array<{ role: string }>;
    expect(listed.find(item => item.role === "operator")).toBeDefined();
  }
  expect((await fixture.request(`${base}/${granted.id}`, undefined, adminCookie, "DELETE")).status).toBe(200);
  // Without the grant, the member keeps the organization's base role.
  expect((await (await fixture.request("/api/ui/universes", undefined, cookie)).json() as Array<{ role: string }>).map(item => item.role)).toEqual(["viewer"]);
  expect((await fixture.request("/api/ui/admin/audit", undefined, cookie)).status).toBe(403);
  await fixture.db.delete(schema.user).where(eq(schema.user.id, company.id));
  const { events } = await (await fixture.request("/api/ui/admin/audit", undefined, adminCookie)).json() as { events: Array<{ targetId: string; action: string }> };
  expect(events.filter(event => event.targetId === company.id).map(event => event.action)).toContain("universe.grant.put");
  expect((await fixture.db.select().from(schema.universes).where(eq(schema.universes.id, universe!.id)))[0]?.organizationId).toBe(org);
  await fixture.db.delete(schema.organization).where(eq(schema.organization.id, org));
});

it("lets emergency admins change their own password and rejects callback replay", async () => {
  const changed = await fixture.request("/api/auth/change-password", { currentPassword: identityEnv.adminPassword, newPassword: "replacement-emergency-password", revokeOtherSessions: true }, await emergency());
  expect(changed.status).toBe(200);
  const newCookie = responseCookies(changed);
  expect((await fixture.request("/api/ui/me", undefined, newCookie)).status).toBe(200);
  expect((await fixture.request("/api/auth/change-password", { currentPassword: "replacement-emergency-password", newPassword: identityEnv.adminPassword }, newCookie)).status).toBe(200);
  const attempt = await login();
  const replay = await fixture.request(attempt.callback.pathname + attempt.callback.search, undefined, attempt.initCookie);
  expect((await fixture.request("/api/ui/me", undefined, responseCookies(replay))).status).toBe(401);
});

it("keeps emergency access working during provider failure and can turn passwords off", async () => {
  const existing = await login();
  fetchMock.mockImplementation(async () => { throw new Error("provider unavailable"); });
  expect((await fixture.request("/api/ui/me", undefined, existing.cookie)).status).toBe(200);
  expect((await fixture.request("/api/ui/me", undefined, await emergency())).status).toBe(200);
  const disabled = createAuth(fixture.db, { ...identityEnv, passwordSignIn: "off" });
  const response = await disabled.handler(new Request(`${identityEnv.baseUrl}/api/auth/sign-in/email`, {
    method: "POST", headers: { "content-type": "application/json", origin: identityEnv.baseUrl },
    body: JSON.stringify({ email: identityEnv.adminEmail, password: identityEnv.adminPassword }),
  }));
  expect(response.status).toBe(401);
});

it("opens a preconfigured personal universe as Owner on the first entitled email sign-in", async () => {
  const workload = await workloadIssuer();
  const federation = new WorkloadFederation(federationConfig.parse({
    issuers: [workload.trusted],
    deploymentWorkloads: [{
      name: "onboarding", issuer: "cluster", subject: workload.subject,
      actions: ["provisionCompanyUsers", "managePersonalUniverses"],
    }],
  }));
  const target = await identityFixture({
    ...identityEnv, federation, oidc: { ...identityEnv.oidc!, bindingMode: "email", autoCreate: false },
    lightspeedApiUrl: "https://runtime.example/api/v1", lightspeedApiToken: "personal-provisioning-test-runtime-token",
  });
  try {
    const options = {
      endpoint: identityEnv.baseUrl, token: await workload.mint(),
      fetch: (url: string | URL | Request, init?: RequestInit) => Promise.resolve(target.app.request(new Request(url, init))),
    };
    const bridge = new LightspeedClient(options).platform;
    const declaration = { handle: "personal-ada", personal: { email: "USER@example.test" } };
    expect(await bridge.ensurePersonalOrganization({ ...declaration, dryRun: true }))
      .toEqual({ organizationId: null, handle: declaration.handle, created: true });
    expect((await bridge.listPlatformUsers({ identitySource: "company" })).users).toEqual([]);
    const org = await bridge.ensurePersonalOrganization(declaration);
    expect(org).toEqual({ organizationId: expect.any(String), handle: declaration.handle, created: true });
    const { users: [owner] } = await bridge.listPlatformUsers({ identitySource: "company" });
    expect(owner).toMatchObject({ bindingState: "unbound", email: "user@example.test", providerCheckedAt: null });
    const forwarded = vi.fn();
    const runtime = creatingRuntime(new Map(), forwarded);
    fetchMock.mockImplementation((url: string | URL | Request, init?: RequestInit) =>
      new URL(url instanceof Request ? url.url : url).origin === issuer ? providerFetch(url, init) : runtime(url, init));
    const { universe } = await bridge.createUniverse({ organizationId: org.organizationId!, handle: "ada-office", name: "Office" });
    expect(universe.status).toBe("active");
    await new LightspeedClient({ ...options, universe: universe.lightspeedUniverseId }).createEnvironment({
      requestId: crypto.randomUUID(), environmentId: "office", providerId: "pods", templateId: "default",
    });
    expect(forwarded).toHaveBeenCalledWith(expect.objectContaining({
      operation: "environments/create", universe: universe.lightspeedUniverseId,
      params: expect.objectContaining({ environmentId: "office", providerId: "pods", templateId: "default" }),
    }));
    expect(await loginStatus(target, { groups: [] })).toBe(401);
    expect(await loginStatus(target, { email_verified: false })).toBe(401);
    const { cookie } = await login({}, {}, target);
    const visible = await target.request("/api/ui/universes", undefined, cookie);
    expect(await visible.json()).toEqual([expect.objectContaining({ handle: "ada-office", role: "owner" })]);
    expect((await bridge.getPlatformUser({ userId: owner!.id })).user).toMatchObject({
      bindingState: "bound", identity: { issuer, subject: "subject-1" },
    });
    expect(await bridge.ensurePersonalOrganization(declaration)).toEqual({ ...org, created: false });
    expect(await bridge.ensurePersonalOrganization({ handle: "ada-by-subject", personal: { issuer, subject: "subject-1" } }))
      .toEqual({ ...org, created: false });
    expect(await target.db.select().from(schema.organization).where(eq(schema.organization.personalUserId, owner!.id)))
      .toMatchObject([{ id: org.organizationId }]);
  } finally {
    await target.postgres.close();
    await workload.close();
  }
}, 30000);

it("shows the bridge's explicit grant on the very first browser login and preserves it across a rebind", async () => {
  const workload = await workloadIssuer();
  const federation = new WorkloadFederation(federationConfig.parse({
    issuers: [workload.trusted],
    deploymentWorkloads: [{
      name: "directory", issuer: "cluster", subject: workload.subject,
      actions: ["provisionCompanyUsers", "manageMemberships", "resetCompanyIdentities"],
    }],
  }));
  const target = await identityFixture({ ...identityEnv, federation, oidc: { ...identityEnv.oidc!, bindingMode: "email" } });
  try {
    const organizationId = crypto.randomUUID();
    const universe = crypto.randomUUID();
    await target.db.insert(schema.organization).values({ id: organizationId, name: "Research", slug: "research", createdAt: new Date() });
    await target.db.insert(schema.universes).values({ organizationId, lightspeedUniverseId: universe, name: "Lab", handle: "lab" });
    const bridge = new LightspeedClient({
      endpoint: identityEnv.baseUrl, token: await workload.mint(),
      fetch: async (url, init) => target.app.request(new Request(url, init)),
    }).platform;
    // An email-only bridge can persist an opaque correlation key of its own.
    const input = { name: "Company User", email: "user@example.test", externalId: "bridge:1" };
    const { user } = await bridge.putPlatformUser(input);
    expect(user.bindingState).toBe("unbound");
    expect(await bridge.listPlatformUsers({ bindingState: "unbound", limit: 1 })).toEqual({ users: [user], nextCursor: null });
    await bridge.putOrganizationMember({ organizationId, userId: user.id, role: "member" });
    await bridge.putUniverseGrant({ universe, principal: { kind: "user", id: user.id }, role: "contributor" });
    const visible = async (cookie: string) => (await target.request("/api/ui/universes", undefined, cookie)).json();
    const first = await login({}, {}, target);
    expect(await visible(first.cookie)).toContainEqual(expect.objectContaining({ handle: "lab", role: "contributor" }));
    const { user: bound } = await bridge.getPlatformUser({ externalId: input.externalId });
    expect(bound).toMatchObject({ id: user.id, bindingState: "bound", identity: { issuer, subject: "subject-1" } });
    const replacement = { sub: "replacement" };
    const denied = await login(replacement, {}, target);
    expect((await target.request("/api/ui/me", undefined, denied.cookie)).status).toBe(401);
    await bridge.resetPlatformUserIdentity({ userId: user.id, expectedRevision: bound.revision, reason: "Provider cutover" });
    expect((await target.request("/api/ui/me", undefined, first.cookie)).status).toBe(401);
    const second = await login(replacement, {}, target);
    expect(await visible(second.cookie)).toContainEqual(expect.objectContaining({ handle: "lab", role: "contributor" }));
    expect(await bridge.getPlatformUser({ userId: user.id })).toMatchObject({ user: { identity: { issuer, subject: replacement.sub } } });
  } finally {
    await target.postgres.close();
    await workload.close();
  }
}, 30000);

it.each([
  ["email", undefined, true],
  ["email", false, false],
  ["email", "true", false],
  ["email", null, false],
  ["exact", undefined, false],
  ["claim", undefined, false],
  ["exact", true, true],
] as const)("matches declared email memberships in %s mode with email_verified=%s", async (bindingMode, email_verified, matches) => {
  const target = await bindingApp(bindingMode === "claim" ? claimBinding : { bindingMode });
  const organizationId = crypto.randomUUID();
  const email = "USER@example.test";
  await fixture.db.insert(schema.organization).values({
    id: organizationId, name: "Declared", slug: organizationId, createdAt: new Date(),
    membershipPolicy: { members: [{ email, role: "member" }] },
  });
  try {
    await fixture.db.insert(schema.universes).values({
      organizationId, lightspeedUniverseId: crypto.randomUUID(), name: "Research", handle: "research",
      accessPolicy: { members: [{ email, role: "operator" }] },
    });
    const { cookie } = await login({ email_verified }, {}, target);
    const visible = async () => {
      const response = await target.request("/api/ui/universes", undefined, cookie);
      expect(response.status).toBe(200);
      return response.json();
    };
    expect((await companyUser()).emailVerified).toBe(matches);
    const organization = await target.request(`/api/v1/platform/organizations/${organizationId}`, undefined, cookie);
    expect(organization.status).toBe(matches ? 200 : 404);
    expect(await visible()).toEqual(matches ? [expect.objectContaining({ handle: "research", role: "operator" })] : []);
    if (bindingMode === "email" && email_verified === undefined) {
      expect(await loginStatus(target, { email_verified: false })).toBe(200);
      expect(await visible()).toEqual([]);
      expect(await loginStatus(target)).toBe(200);
      expect(await visible()).toMatchObject([{ role: "operator" }]);
      expect(await loginStatus(await bindingApp({ bindingMode: "exact" }))).toBe(200);
      expect(await visible()).toEqual([]);
    }
  } finally {
    await fixture.db.delete(schema.organization).where(eq(schema.organization.id, organizationId));
  }
});

it("applies directory and Platform IDs in either policy on first login and removes access when membership ends", async () => {
  const target = await bindingApp({ bindingMode: "email" });
  const { cookie: admin } = await login({ sub: "admin", email: "admin@example.test", groups: ["lightspeed-admins"] }, {}, target);
  const pending = await provision();
  const orgId = crypto.randomUUID();
  const universe = crypto.randomUUID();
  await fixture.db.insert(schema.organization).values({ id: orgId, name: "Directory", slug: orgId, createdAt: new Date(), baseUniverseRole: null });
  try {
    await fixture.db.insert(schema.universes).values({ organizationId: orgId, lightspeedUniverseId: universe, name: "Office", handle: "office" });
    const organization = `/api/v1/platform/organizations/${orgId}`;
    const access = `/api/v1/platform/universes/${universe}/access-policy`;
    const directory = { externalId: pending.externalId! };
    const platform = { userId: pending.id };
    const policies = async (member: typeof directory | typeof platform, owner: typeof directory | typeof platform) => {
      const membershipPolicy = { members: [{ ...member, role: "member" }] };
      const policy = { members: [{ ...owner, role: "owner" }] };
      expect(await (await target.request(organization, { membershipPolicy }, admin, "PATCH")).json()).toMatchObject({ organization: { membershipPolicy } });
      expect(await (await target.request(access, { policy }, admin, "PUT")).json()).toEqual({ policy });
    };
    await policies(directory, platform);
    const { cookie } = await login({}, {}, target);
    const visible = async () => (await target.request("/api/ui/universes", undefined, cookie)).json();
    expect(await visible()).toMatchObject([{ handle: "office", role: "owner" }]);
    await policies(platform, directory);
    expect(await visible()).toMatchObject([{ handle: "office", role: "owner" }]);
    await policies(platform, { externalId: pending.externalId!.toLowerCase() });
    expect(await visible()).toEqual([]);
    await policies({ externalId: "another-person" }, platform);
    expect((await target.request(organization, undefined, cookie)).status).toBe(404);
    expect(await visible()).toEqual([]);
    expect(await fixture.db.select().from(schema.member).where(eq(schema.member.organizationId, orgId))).toEqual([]);
  } finally {
    await fixture.db.delete(schema.organization).where(eq(schema.organization.id, orgId));
  }
});

it("applies scoped directory roles from verified claims and removes them on the next login", async () => {
  const orgId = crypto.randomUUID();
  await fixture.db.insert(schema.organization).values({ id: orgId, name: "Declared", slug: "declared-access", createdAt: new Date(), membershipPolicy: {
    directoryGroupMappings: [{ issuer, group: "research-owners", role: "member" }],
  } });
  const [universe] = await fixture.db.insert(schema.universes).values({ organizationId: orgId, lightspeedUniverseId: crypto.randomUUID(), name: "Declared", handle: "declared-access", accessPolicy: {
    directoryGroupMappings: [{ issuer, group: "research-owners", role: "owner" }],
  } }).returning();
  try {
    const { cookie } = await login({ groups: ["lightspeed-users", "research-owners"] });
    const list = await fixture.request("/api/ui/universes", undefined, cookie);
    expect(await list.json()).toEqual([expect.objectContaining({ id: universe!.id, role: "owner" })]);
    expect((await fixture.request(`/api/v1/platform/universes/${universe!.id}/grants`, undefined, cookie)).status).toBe(200);
    expect(await fixture.db.select().from(schema.member).where(eq(schema.member.organizationId, orgId))).toEqual([]);
    await login({ groups: ["lightspeed-users"] });
    expect(await (await fixture.request("/api/ui/universes", undefined, cookie)).json()).toEqual([]);
    expect((await fixture.request(`/api/v1/platform/universes/${universe!.id}/grants`, undefined, cookie)).status).toBe(404);
  } finally {
    await fixture.db.delete(schema.organization).where(eq(schema.organization.id, orgId));
  }
});

it("issues device sessions from fresh company approval without extending the SSO admission window", async () => {
  const browser = await login();
  const start = await fixture.request("/api/auth/device/code", { client_id: "lightspeed-cli" });
  expect(start.status).toBe(200);
  const code = await start.json() as { user_code: string; device_code: string };
  expect((await fixture.request(`/api/auth/device?user_code=${code.user_code}`, undefined, browser.cookie)).status).toBe(200);
  expect((await fixture.request("/api/auth/device/approve", { userCode: code.user_code }, browser.cookie)).status).toBe(200);
  const token = await fixture.request("/api/auth/device/token", { client_id: "lightspeed-cli", device_code: code.device_code, grant_type: "urn:ietf:params:oauth:grant-type:device_code" });
  expect(token.status).toBe(200);
  const issued = await token.json() as { access_token: string; expires_in: number };
  expect(issued.expires_in).toBeGreaterThan(0);
  expect(issued.expires_in).toBeLessThanOrEqual(identityEnv.oidc!.sessionMaxAgeSeconds);
  const request = () => fixture.app.request(new Request(`${fixture.env.baseUrl}/api/v1/platform/session`, { headers: { authorization: `Bearer ${issued.access_token}` } }));
  expect((await request()).status).toBe(200);
  const user = await companyUser();
  await fixture.db.update(schema.user).set({ providerCheckedAt: new Date(Date.now() - (identityEnv.oidc!.sessionMaxAgeSeconds + 1) * 1000) }).where(eq(schema.user.id, user.id));
  expect((await request()).status).toBe(401);
});

it("resumes an app authorization through company sign-in, for members of the app's organization only", async () => {
  const redirect = "https://reviews.example.test/callback";
  const secret = "app-secret-for-company-sign-in";
  await fixture.db.delete(schema.organization).where(eq(schema.organization.id, "sso-apps"));
  await fixture.db.insert(schema.organization).values({ id: "sso-apps", name: "SSO apps", slug: "sso-apps", createdAt: new Date(),
    membershipPolicy: { directoryGroupMappings: [{ issuer, group: "reviewers", role: "member" }] } });
  await fixture.db.insert(schema.oauthClient).values({ id: crypto.randomUUID(), clientId: "lsapp_sso", clientSecret: createHash("sha256").update(secret).digest("base64url"),
    name: "Reviews", redirectUris: [redirect], skipConsent: true, scopes: ["openid", "profile", "email", "offline_access"], grantTypes: ["authorization_code", "refresh_token"],
    responseTypes: ["code"], tokenEndpointAuthMethod: "client_secret_basic", requirePKCE: true, referenceId: "sso-apps" });
  const applicationId = crypto.randomUUID();
  await fixture.db.insert(schema.applications).values({ id: applicationId, organizationId: "sso-apps", name: "Reviews", createdBy: "test" });
  await fixture.db.insert(schema.oauthApps).values({ applicationId, clientId: "lsapp_sso", organizationId: "sso-apps", universeScope: "organization", createdBy: "test" });
  const verifier = "v".repeat(64);
  const authorize = await fixture.request(`/api/auth/oauth2/authorize?${new URLSearchParams({ response_type: "code", client_id: "lsapp_sso", redirect_uri: redirect,
    scope: "openid email", state: "app-state", code_challenge: createHash("sha256").update(verifier).digest("base64url"), code_challenge_method: "S256" })}`);
  const login = new URL(authorize.headers.get("location")!, identityEnv.baseUrl);
  expect(login.pathname).toBe("/app/login");

  const signIn = async (groups: string[]) => {
    const start = await fixture.request("/api/auth/sign-in/social", { provider: companyIdentity.companyProviderId(fixture.env.oidc!), callbackURL: `${identityEnv.baseUrl}/app/`, oauth_query: login.search.slice(1) });
    expect(start.status).toBe(200);
    const url = new URL(((await start.json()) as { url: string }).url);
    const code = crypto.randomUUID();
    tokens.set(code, { nonce: url.searchParams.get("nonce")!, challenge: url.searchParams.get("code_challenge")!, claims: { groups: ["lightspeed-users", ...groups] } });
    const callback = new URL(url.searchParams.get("redirect_uri")!);
    callback.searchParams.set("code", code); callback.searchParams.set("state", url.searchParams.get("state")!);
    const response = await fixture.app.request(new Request(new URL(callback.pathname + callback.search, identityEnv.baseUrl), { headers: { cookie: responseCookies(start), "sec-fetch-mode": "navigate", accept: "text/html" } }));
    return new URL(response.headers.get("location")!, identityEnv.baseUrl);
  };

  // Without the directory group, the person is not in the organization.
  const denied = await signIn([]);
  expect(`${denied.origin}${denied.pathname}`).toBe(redirect);
  expect(denied.searchParams.get("error")).toBe("access_denied");
  expect(denied.searchParams.get("state")).toBe("app-state");

  const admitted = await signIn(["reviewers"]);
  expect(`${admitted.origin}${admitted.pathname}`).toBe(redirect);
  const token = await fixture.app.request(new Request(new URL("/api/auth/oauth2/token", identityEnv.baseUrl), { method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded", authorization: `Basic ${Buffer.from(`lsapp_sso:lsc_${secret}`).toString("base64")}` },
    body: new URLSearchParams({ grant_type: "authorization_code", code: admitted.searchParams.get("code")!, redirect_uri: redirect, code_verifier: verifier }).toString() }));
  expect(token.status, await token.clone().text()).toBe(200);
  const { access_token } = await token.json() as { access_token: string };
  const session = await fixture.app.request(new Request(new URL("/api/v1/platform/session", identityEnv.baseUrl), { headers: { authorization: `Bearer ${access_token}` } }));
  expect(await session.json()).toMatchObject({ principal: { kind: "user", email: "user@example.test" }, credential: { kind: "oauthApp", id: "lsapp_sso" } });
});
