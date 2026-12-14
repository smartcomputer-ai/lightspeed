import { afterAll, afterEach, beforeAll, beforeEach, expect, it, vi } from "vitest";
import { createHash, randomBytes } from "node:crypto";
import { eq, sql } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { HTTP_CONTRACT_REVISION } from "@lightspeed-ai/sdk/server";
import { decodeHttpRequest } from "../../test/http-fixture.js";
import { identityFixture, identityEnv, responseCookies } from "../test/identity-fixture.js";

let fixture: Awaited<ReturnType<typeof identityFixture>>;
let admin: string;
let adminId: string;
const ORG = "organization-apps";
const OTHER_ORG = "organization-other";
const LEGAL = "11111111-1111-4111-8111-111111111111";
const FINANCE = "22222222-2222-4222-8222-222222222222";
const ELSEWHERE = "33333333-3333-4333-8333-333333333333";
const REDIRECT = "https://reviews.example.test/oauth/callback";
const SCOPE = "openid profile email offline_access";

const api = (path: string, init: { method?: string; body?: unknown; cookie?: string; token?: string } = {}) => fixture.app.request(new Request(new URL(path, fixture.env.baseUrl), {
  method: init.method ?? (init.body === undefined ? "GET" : "POST"),
  headers: {
    origin: fixture.env.baseUrl,
    ...(init.cookie ? { cookie: init.cookie } : {}),
    ...(init.token ? { authorization: `Bearer ${init.token}` } : {}),
    ...(init.body === undefined ? {} : { "content-type": "application/json" }),
  },
  ...(init.body === undefined ? {} : { body: JSON.stringify(init.body) }),
}));

async function signIn(email: string, password: string, extra: Record<string, unknown> = {}) {
  const response = await fixture.request("/api/auth/sign-in/email", { email, password, ...extra });
  return { response, cookie: responseCookies(response) };
}

async function createUser(email: string, member: boolean) {
  const password = "member-test-password-1234";
  const created = await fixture.request("/api/auth/admin/create-user", { email, password, name: email, role: "user" }, admin);
  expect(created.status).toBe(200);
  const { user } = await created.json() as { user: { id: string } };
  if (member) await fixture.db.insert(schema.member).values({ id: `member-${user.id}`, organizationId: ORG, userId: user.id, role: "member", createdAt: new Date() });
  const { cookie } = await signIn(email, password);
  return { id: user.id, cookie, password, email };
}

async function registerApp(universes: unknown = { kind: "selected", universeIds: [LEGAL] }) {
  const response = await api(`/api/v1/platform/organizations/${ORG}/apps`, { cookie: admin, body: { name: "Document review", redirectUris: [REDIRECT], universes } });
  expect(response.status).toBe(200);
  return await response.json() as { app: { clientId: string }; clientSecret: string };
}

function pkce() {
  const verifier = randomBytes(32).toString("base64url");
  return { verifier, challenge: createHash("sha256").update(verifier).digest("base64url") };
}

function authorizeUrl(clientId: string, challenge: string, extra: Record<string, string> = {}) {
  const params = new URLSearchParams({ response_type: "code", client_id: clientId, redirect_uri: REDIRECT, scope: SCOPE, state: "state-1", code_challenge: challenge, code_challenge_method: "S256", ...extra });
  return `/api/auth/oauth2/authorize?${params}`;
}

/** The URL the provider sends the browser to, from a redirect or a JSON redirect. */
async function destination(response: Response): Promise<URL> {
  const location = response.headers.get("location") ?? (response.headers.get("content-type")?.includes("json") ? (await response.clone().json() as { url?: string }).url : undefined);
  expect(location, `status ${response.status}: ${await response.clone().text()}`).toBeTruthy();
  return new URL(location!, fixture.env.baseUrl);
}

async function exchange(clientId: string, secret: string, form: Record<string, string>) {
  return fixture.app.request(new Request(new URL("/api/auth/oauth2/token", fixture.env.baseUrl), {
    method: "POST",
    headers: { "content-type": "application/x-www-form-urlencoded", authorization: `Basic ${Buffer.from(`${clientId}:${secret}`).toString("base64")}` },
    body: new URLSearchParams(form).toString(),
  }));
}

type Tokens = { access_token: string; refresh_token: string; id_token: string; token_type: string };
async function signInToApp(app: { app: { clientId: string }; clientSecret: string }, cookie: string): Promise<Tokens> {
  const { verifier, challenge } = pkce();
  const target = await destination(await fixture.request(authorizeUrl(app.app.clientId, challenge), undefined, cookie));
  expect(`${target.origin}${target.pathname}`).toBe(REDIRECT);
  expect(target.searchParams.get("state")).toBe("state-1");
  const code = target.searchParams.get("code");
  expect(code, target.href).toBeTruthy();
  const response = await exchange(app.app.clientId, app.clientSecret, { grant_type: "authorization_code", code: code!, redirect_uri: REDIRECT, code_verifier: verifier });
  expect(response.status, await response.clone().text()).toBe(200);
  return await response.json() as Tokens;
}

beforeAll(async () => { fixture = await identityFixture({ ...identityEnv, oidc: null, lightspeedApiUrl: "https://runtime.example/api/v1", lightspeedApiToken: "oauth-apps-runtime-token-1234567890" }); }, 30000);
afterEach(() => { vi.unstubAllGlobals(); });
beforeEach(async () => {
  await fixture.db.execute(sql`TRUNCATE oauth_client, oauth_access_token, oauth_refresh_token, oauth_consent, oauth_apps, oauth_app_grants, universes, member, organization CASCADE`);
  ({ cookie: admin } = await signIn(identityEnv.adminEmail!, identityEnv.adminPassword!));
  const [row] = await fixture.db.select().from(schema.user).where(eq(schema.user.email, identityEnv.adminEmail!));
  adminId = row!.id;
  await fixture.db.insert(schema.organization).values([
    { id: ORG, name: "Apps", slug: "apps", createdAt: new Date(), defaultProtected: false },
    { id: OTHER_ORG, name: "Other", slug: "other", createdAt: new Date(), defaultProtected: false },
  ]);
  await fixture.db.insert(schema.member).values({ id: "member-admin", organizationId: ORG, userId: adminId, role: "admin", createdAt: new Date() });
  await fixture.db.insert(schema.universes).values([
    { organizationId: ORG, name: "Legal", handle: "legal", lightspeedUniverseId: LEGAL, createdBy: adminId },
    { organizationId: ORG, name: "Finance", handle: "finance", lightspeedUniverseId: FINANCE, createdBy: adminId },
    { organizationId: OTHER_ORG, name: "Elsewhere", handle: "elsewhere", lightspeedUniverseId: ELSEWHERE, createdBy: adminId },
  ]);
});
afterAll(async () => { await fixture?.postgres.close(); });

it("attaches OAuth once as an organization admin and keeps hosted identity and universe scope", async () => {
  const id = crypto.randomUUID();
  await fixture.db.insert(schema.applications).values({ id, organizationId: ORG, universeId: LEGAL, name: "Review", createdBy: adminId });
  const origin = "https://review.example.test";
  await fixture.db.insert(schema.applicationEndpoints).values({ applicationId: id, universeId: LEGAL, environmentId: "env", origin, access: "private" });
  const path = `/api/ui/organizations/${ORG}/applications/${id}/oauth`;
  const body = { name: "Reviews", redirectUris: [REDIRECT], universes: { kind: "selected", universeIds: [LEGAL] } };
  const member = await createUser("attach@example.test", true);
  expect((await api(path, { cookie: member.cookie, body })).status).toBe(403);
  expect((await api(path, { cookie: admin, body: { ...body, universes: { kind: "organization" } } })).status).toBe(400);
  const response = await api(path, { cookie: admin, body });
  expect(response.status, await response.clone().text()).toBe(201);
  const attached = await response.json() as Awaited<ReturnType<typeof registerApp>>;
  expect((await api(path, { cookie: admin, body })).status).toBe(409);
  expect(await fixture.db.select().from(schema.applications)).toMatchObject([{ id, name: body.name }]);
  expect(await fixture.db.select().from(schema.oauthApps)).toMatchObject([{ applicationId: id, clientId: attached.app.clientId }]);

  const tokens = await signInToApp(attached, admin);
  const client = `/api/v1/platform/organizations/${ORG}/apps/${attached.app.clientId}`;
  const patch = (body: unknown) => api(client, { cookie: admin, method: "PATCH", body });
  expect((await patch({ universes: { kind: "selected", universeIds: [LEGAL, FINANCE] } })).status).toBe(400);
  expect((await patch({ universes: { kind: "organization" } })).status).toBe(400);
  await fixture.db.insert(schema.ingressGrants).values({ applicationId: id, organizationId: ORG, origin, universeId: LEGAL,
    environmentId: "env", digest: "grant", nonceDigest: "nonce", stage: "login", expiresAt: new Date(Date.now() + 60000) });
  expect((await patch({ name: "Disabled review", enabled: false })).status).toBe(200);
  expect((await api("/api/v1/platform/session", { token: tokens.access_token })).status).toBe(401);
  expect(await fixture.db.select().from(schema.ingressGrants)).toHaveLength(0);
  expect((await api(client, { cookie: admin, method: "DELETE" })).status).toBe(200);
  expect(await fixture.db.select().from(schema.oauthApps)).toHaveLength(0);
  expect(await fixture.db.select().from(schema.applications)).toMatchObject([{ id, name: "Disabled review", enabled: false }]);
  expect(await fixture.db.select().from(schema.applicationEndpoints)).toMatchObject([{ applicationId: id, origin }]);
});

it("signs a member in and acts as them inside the app's universes only", async () => {
  const app = await registerApp();
  expect(app.app.clientId).toMatch(/^lsapp_/);
  expect(app.clientSecret).toMatch(/^lsc_/);
  const reviewer = await createUser("reviewer@example.test", true);
  const [legal] = await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, LEGAL));
  await fixture.db.insert(schema.universeGrants).values({ universeId: legal!.id, userId: reviewer.id, role: "contributor" });

  const tokens = await signInToApp(app, reviewer.cookie);
  expect(tokens.access_token).toMatch(/^lso_/);
  expect(tokens.refresh_token).toMatch(/^lsr_/);
  expect(tokens.id_token.split(".")).toHaveLength(3);
  expect(JSON.parse(Buffer.from(tokens.id_token.split(".")[0]!, "base64url").toString())).toMatchObject({ alg: "RS256" });

  const session = await api("/api/v1/platform/session", { token: tokens.access_token });
  expect(session.status).toBe(200);
  expect(await session.json()).toMatchObject({ principal: { kind: "user", id: reviewer.id }, credential: { kind: "oauthApp", id: app.app.clientId } });

  const userinfo = await fixture.app.request(new Request(new URL("/api/auth/oauth2/userinfo", fixture.env.baseUrl), { headers: { authorization: `Bearer ${tokens.access_token}` } }));
  expect(userinfo.status).toBe(200);
  expect(await userinfo.json()).toMatchObject({ sub: reviewer.id, email: reviewer.email });

  // Inside Legal, the reviewer's own role applies; Finance and other organizations are out of reach.
  // Legal is reachable, but listing grants needs more than the reviewer's role;
  // Finance and other organizations do not exist for the token.
  const own = await api(`/api/v1/platform/universes/${LEGAL}/grants`, { token: tokens.access_token });
  expect(own.status).toBe(403);
  expect(await own.json()).toMatchObject({ title: "universe permission required: administer" });
  expect((await api(`/api/v1/platform/universes/${FINANCE}/grants`, { token: tokens.access_token })).status).toBe(404);
  expect((await api(`/api/v1/platform/universes/${ELSEWHERE}/grants`, { token: tokens.access_token })).status).toBe(404);

  // An app token never manages credentials, apps or the organization.
  expect((await api("/api/v1/platform/credentials", { token: tokens.access_token, body: { name: "escalate" } })).status).toBe(403);
  expect((await api(`/api/v1/platform/organizations/${ORG}/apps`, { token: tokens.access_token })).status).toBe(403);
  expect((await api(`/api/v1/platform/organizations/${ORG}/service-users`, { token: tokens.access_token, body: { name: "bot" } })).status).toBe(403);
  expect((await api(`/api/v1/platform/organizations/${ORG}/universes`, { token: tokens.access_token, body: { name: "New" } })).status).toBe(403);
  // Nor does it open browser-only routes.
  expect((await api("/api/ui/me", { token: tokens.access_token })).status).toBe(401);
});

it("never gives an app a Platform Admin's deployment authority", async () => {
  const app = await registerApp({ kind: "organization" });
  const tokens = await signInToApp(app, admin);
  const session = await api("/api/v1/platform/session", { token: tokens.access_token });
  expect(await session.json()).toMatchObject({ credential: { kind: "oauthApp" } });
  expect((await api("/api/v1/platform/settings", { token: tokens.access_token })).status).toBe(403);
  // Nor reads how the organization is managed.
  for (const path of [`organizations/${ORG}`, `organizations/${ORG}/members`, `organizations/${ORG}/service-users`]) {
    expect((await api(`/api/v1/platform/${path}`, { token: tokens.access_token })).status, path).toBe(403);
  }
  expect((await api("/api/v1/platform/organizations", { token: tokens.access_token })).status).toBe(200);
  // Organization Admin in the person's own right, but not through the app.
  expect((await api(`/api/v1/platform/organizations/${ORG}/members/${adminId}`, { token: tokens.access_token, method: "PUT", body: { role: "member" } })).status).toBe(403);
});

it("refuses people outside the app's organization at sign-in and on every request", async () => {
  const app = await registerApp();
  const outsider = await createUser("outsider@example.test", false);
  const { challenge } = pkce();
  const denied = await destination(await fixture.request(authorizeUrl(app.app.clientId, challenge), undefined, outsider.cookie));
  expect(`${denied.origin}${denied.pathname}`).toBe(REDIRECT);
  expect(denied.searchParams.get("error")).toBe("access_denied");
  expect(denied.searchParams.get("state")).toBe("state-1");
  expect(denied.searchParams.has("code")).toBe(false);

  const member = await createUser("member@example.test", true);
  const tokens = await signInToApp(app, member.cookie);
  expect((await api("/api/v1/platform/session", { token: tokens.access_token })).status).toBe(200);
  // A code issued before removal is not redeemed afterwards.
  const { verifier, challenge: pending } = pkce();
  const issued = await destination(await fixture.request(authorizeUrl(app.app.clientId, pending), undefined, member.cookie));
  await fixture.db.delete(schema.member).where(eq(schema.member.userId, member.id));
  expect((await api("/api/v1/platform/session", { token: tokens.access_token })).status).toBe(401);
  const late = await exchange(app.app.clientId, app.clientSecret, { grant_type: "authorization_code", code: issued.searchParams.get("code")!, redirect_uri: REDIRECT, code_verifier: verifier });
  expect(late.status).toBe(400);
  expect(await late.json()).toMatchObject({ error: "invalid_grant" });
  // Nor does a refresh token yield new tokens, or a new ID token.
  expect((await exchange(app.app.clientId, app.clientSecret, { grant_type: "refresh_token", refresh_token: tokens.refresh_token })).status).toBe(400);
  const userinfo = await fixture.app.request(new Request(new URL("/api/auth/oauth2/userinfo", fixture.env.baseUrl), { headers: { authorization: `Bearer ${tokens.access_token}` } }));
  expect(userinfo.status).toBe(401);
});

it("applies disabling, narrowing, widening and signing out everywhere on the next request", async () => {
  const app = await registerApp({ kind: "selected", universeIds: [LEGAL, FINANCE] });
  const member = await createUser("reach@example.test", true);
  const [finance] = await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, FINANCE));
  await fixture.db.insert(schema.universeGrants).values({ universeId: finance!.id, userId: member.id, role: "owner" });
  const patch = (body: unknown) => api(`/api/v1/platform/organizations/${ORG}/apps/${app.app.clientId}`, { cookie: admin, method: "PATCH", body });
  const reaches = async (token: string, universe: string) => (await api(`/api/v1/platform/universes/${universe}/grants`, { token })).status === 200;

  let tokens = await signInToApp(app, member.cookie);
  expect(await reaches(tokens.access_token, FINANCE)).toBe(true);
  // Narrowing keeps the token but drops the universe at once.
  expect((await patch({ universes: { kind: "selected", universeIds: [LEGAL] } })).status).toBe(200);
  expect((await api("/api/v1/platform/session", { token: tokens.access_token })).status).toBe(200);
  expect(await reaches(tokens.access_token, FINANCE)).toBe(false);

  // Widening revokes existing tokens: people authorize again.
  expect((await patch({ universes: { kind: "organization" } })).status).toBe(200);
  expect((await api("/api/v1/platform/session", { token: tokens.access_token })).status).toBe(401);
  const refreshed = await exchange(app.app.clientId, app.clientSecret, { grant_type: "refresh_token", refresh_token: tokens.refresh_token });
  expect(refreshed.status).not.toBe(200);
  tokens = await signInToApp(app, member.cookie);
  expect(await reaches(tokens.access_token, FINANCE)).toBe(true);

  // Signing the person out everywhere ends app access too.
  await fixture.db.update(schema.user).set({ accessVersion: sql`${schema.user.accessVersion} + 1` }).where(eq(schema.user.id, member.id));
  expect((await api("/api/v1/platform/session", { token: tokens.access_token })).status).toBe(401);
  expect((await exchange(app.app.clientId, app.clientSecret, { grant_type: "refresh_token", refresh_token: tokens.refresh_token })).status).toBe(400);
  // Authorizing again does not revive tokens from before the sign-out.
  ({ cookie: member.cookie } = await signIn(member.email, member.password));
  await signInToApp(app, member.cookie);
  expect((await api("/api/v1/platform/session", { token: tokens.access_token })).status).toBe(401);
  expect((await exchange(app.app.clientId, app.clientSecret, { grant_type: "refresh_token", refresh_token: tokens.refresh_token })).status).toBe(400);

  // Disabling refuses tokens and sign-in.
  ({ cookie: member.cookie } = await signIn(member.email, member.password));
  tokens = await signInToApp(app, member.cookie);
  expect((await patch({ enabled: false })).status).toBe(200);
  expect((await api("/api/v1/platform/session", { token: tokens.access_token })).status).toBe(401);
  const { challenge } = pkce();
  const disabled = await fixture.request(authorizeUrl(app.app.clientId, challenge), undefined, member.cookie);
  expect((await destination(disabled)).searchParams.has("code")).toBe(false);
});

it("refreshes tokens, rotates the secret and deletes the app with its tokens", async () => {
  const app = await registerApp();
  const member = await createUser("refresh@example.test", true);
  const tokens = await signInToApp(app, member.cookie);
  const refreshed = await exchange(app.app.clientId, app.clientSecret, { grant_type: "refresh_token", refresh_token: tokens.refresh_token });
  expect(refreshed.status).toBe(200);
  const next = await refreshed.json() as Tokens;
  expect((await api("/api/v1/platform/session", { token: next.access_token })).status).toBe(200);

  const rotated = await api(`/api/v1/platform/organizations/${ORG}/apps/${app.app.clientId}/rotate-secret`, { cookie: admin, method: "POST" });
  const { clientSecret } = await rotated.json() as { clientSecret: string };
  expect((await exchange(app.app.clientId, app.clientSecret, { grant_type: "refresh_token", refresh_token: next.refresh_token })).status).toBe(401);
  expect((await exchange(app.app.clientId, clientSecret, { grant_type: "refresh_token", refresh_token: next.refresh_token })).status).toBe(200);

  expect((await api(`/api/v1/platform/organizations/${ORG}/apps/${app.app.clientId}`, { cookie: admin, method: "DELETE" })).status).toBe(200);
  expect(await fixture.db.select().from(schema.oauthAccessToken)).toHaveLength(0);
  expect(await fixture.db.select().from(schema.oauthClient)).toHaveLength(0);
  expect(await fixture.db.select().from(schema.applications)).toHaveLength(0);
});

it("resumes the authorization after the person signs in", async () => {
  const app = await registerApp();
  const member = await createUser("resume@example.test", true);
  const { verifier, challenge } = pkce();
  const login = await destination(await fixture.request(authorizeUrl(app.app.clientId, challenge)));
  expect(login.pathname).toBe("/app/login");
  expect(login.searchParams.get("sig")).toBeTruthy();
  const { response } = await signIn(member.email, member.password, { oauth_query: login.search.slice(1) });
  expect(response.status).toBe(200);
  const target = await destination(response);
  expect(`${target.origin}${target.pathname}`).toBe(REDIRECT);
  const token = await exchange(app.app.clientId, app.clientSecret, { grant_type: "authorization_code", code: target.searchParams.get("code")!, redirect_uri: REDIRECT, code_verifier: verifier });
  expect(token.status).toBe(200);
  // A tampered request is refused.
  const tampered = new URLSearchParams(login.search); tampered.set("client_id", "other");
  expect((await signIn(member.email, member.password, { oauth_query: tampered.toString() })).response.status).toBe(400);
});

it("serves only the protocol endpoints, with opaque tokens", async () => {
  const app = await registerApp();
  const member = await createUser("protocol@example.test", true);
  const { challenge } = pkce();
  // `resource` would yield JWT access tokens; request objects are unsupported.
  expect((await fixture.request(authorizeUrl(app.app.clientId, challenge, { resource: `${fixture.env.baseUrl}/api/v1` }), undefined, member.cookie)).status).toBe(400);
  // A bearer credential never authorizes.
  const bearerAuthorize = await fixture.app.request(new Request(new URL(authorizeUrl(app.app.clientId, challenge), fixture.env.baseUrl), { headers: { authorization: "Bearer anything" } }));
  expect(bearerAuthorize.status).toBe(400);
  // PKCE is required.
  const noPkce = await destination(await fixture.request(`/api/auth/oauth2/authorize?${new URLSearchParams({ response_type: "code", client_id: app.app.clientId, redirect_uri: REDIRECT, scope: SCOPE, state: "s" })}`, undefined, member.cookie));
  expect(noPkce.searchParams.has("code")).toBe(false);
  // An unregistered redirect URI never receives a code.
  const wrong = await fixture.request(authorizeUrl(app.app.clientId, challenge, { redirect_uri: "https://evil.example.test/cb" }), undefined, member.cookie);
  expect((await destination(wrong)).hostname).not.toBe("evil.example.test");
  // prompt=consent is the registration's to answer: a code is issued.
  expect((await destination(await fixture.request(authorizeUrl(app.app.clientId, challenge, { prompt: "consent" }), undefined, member.cookie))).searchParams.has("code")).toBe(true);

  for (const path of ["/api/auth/oauth2/register", "/api/auth/oauth2/create-client", "/api/auth/oauth2/get-clients", "/api/auth/oauth2/introspect", "/api/auth/oauth2/consent", "/api/auth/oauth2/end-session", "/api/auth/token"]) {
    expect((await fixture.request(path, {}, member.cookie)).status, path).toBe(404);
  }
  const discovery = await fixture.request("/api/auth/.well-known/openid-configuration");
  expect(discovery.status).toBe(200);
  const metadata = await discovery.json() as Record<string, unknown>;
  expect(metadata).toMatchObject({ issuer: `${fixture.env.baseUrl}/api/auth`, authorization_endpoint: `${fixture.env.baseUrl}/api/auth/oauth2/authorize` });
  expect(metadata.registration_endpoint).toBeUndefined();
  expect((await fixture.request("/.well-known/oauth-authorization-server/api/auth")).status).toBe(200);
  expect((await fixture.request("/api/auth/jwks")).status).toBe(200);
});

it("lets only organization admins register apps, with valid redirects and universes", async () => {
  const member = await createUser("plain@example.test", true);
  const body = { name: "App", redirectUris: [REDIRECT], universes: { kind: "selected", universeIds: [LEGAL] } };
  expect((await api(`/api/v1/platform/organizations/${ORG}/apps`, { cookie: member.cookie, body })).status).toBe(403);
  expect((await api(`/api/v1/platform/organizations/${ORG}/apps`, { cookie: admin, body: { ...body, redirectUris: ["http://reviews.example.test/cb"] } })).status).toBe(400);
  expect((await api(`/api/v1/platform/organizations/${ORG}/apps`, { cookie: admin, body: { ...body, universes: { kind: "selected", universeIds: [ELSEWHERE] } } })).status).toBe(400);
  expect((await api(`/api/v1/platform/organizations/${ORG}/apps`, { cookie: admin, body: { ...body, redirectUris: ["http://localhost:8501/oauth2callback"] } })).status).toBe(200);
  const listed = await api(`/api/v1/platform/organizations/${ORG}/apps`, { cookie: admin });
  expect((await listed.json() as { apps: unknown[] }).apps).toHaveLength(1);
});

it("records the reviewer and the app together for each change made through the app", async () => {
  const app = await registerApp();
  const [legal] = await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, LEGAL));
  const reviewers = [await createUser("alice@example.test", true), await createUser("bob@example.test", true)];
  for (const reviewer of reviewers) await fixture.db.insert(schema.universeGrants).values({ universeId: legal!.id, userId: reviewer.id, role: "operator" });
  const actors: string[] = [];
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    const request = decodeHttpRequest(url, { ...init, body: typeof init?.body === "string" ? init.body : null });
    if (request.operation === "initialize") return Response.json({ runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION, caller: { single: false }, serverInfo: { name: "Runtime", version: "1" } });
    actors.push(new Headers(init?.headers).get("x-lightspeed-actor") ?? "");
    return Response.json({ workspace: { workspaceId: "reviews", displayName: "Reviews" } });
  }));
  for (const reviewer of reviewers) {
    const tokens = await signInToApp(app, reviewer.cookie);
    const response = await api(`/api/v1/universes/${LEGAL}/vfs/workspaces`, { token: tokens.access_token, body: { workspaceId: "reviews" } });
    expect(response.status, await response.clone().text()).toBe(200);
  }
  expect(actors).toEqual(reviewers.map(reviewer => reviewer.id));
  const audit = await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "app.api"));
  expect(audit.map(event => ({ actorId: event.actorId, universeId: event.universeId, details: event.details }))).toEqual(reviewers.map(reviewer => ({
    actorId: reviewer.id, universeId: LEGAL, details: { operation: "vfs/workspaces/create", credentialId: app.app.clientId, credentialKind: "oauthApp" },
  })));
});

it("provisions an app with an organization admin service key and preserves grants on repeat applies", async () => {
  const [installer] = await fixture.db.insert(schema.serviceUsers).values({ organizationId: ORG, name: "Installer", role: "admin" }).returning();
  const keys = `/api/v1/platform/organizations/${ORG}/service-users/${installer!.id}/credentials`;
  const key = async (restrictions: Record<string, unknown>) => {
    const response = await api(keys, { cookie: admin, body: { name: "installer", restrictions } });
    expect(response.status).toBe(201);
    return (await response.json() as { secret: string }).secret;
  };
  const token = await key({});
  const path = `/api/v1/platform/organizations/${ORG}/apps`;
  const clientSecret = `lsc_${randomBytes(36).toString("base64url")}`;
  const desired = { name: "User Guide", clientSecret, redirectUris: [REDIRECT], universes: { kind: "organization" } };
  const put = (changes = {}, credential = token) => api(`${path}/by-handle/user-guide`, { method: "PUT", token: credential, body: { ...desired, ...changes } });
  expect((await put({}, await key({ readOnly: true }))).status).toBe(403);
  expect((await api(path.replace(ORG, OTHER_ORG), { token })).status).toBe(403);
  expect(await (await put({ dryRun: true })).json()).toMatchObject({ action: "create", clientId: null });
  expect(await (await api(path, { token })).json()).toEqual({ apps: [] });
  expect(await fixture.db.select().from(schema.applications)).toHaveLength(0);
  const installs = await Promise.all([put(), put()]);
  for (const response of installs) expect(response.status, await response.clone().text()).toBe(200);
  const results = await Promise.all(installs.map(response => response.json() as Promise<{ action: string; clientId: string }>));
  expect(results.map(result => result.action).sort()).toEqual(["create", "unchanged"]);
  const created = results[0]!;
  expect(await fixture.db.select().from(schema.applications)).toMatchObject([{ organizationId: ORG, universeId: null, name: desired.name }]);
  expect(created.clientId).toBe(results[1]!.clientId);
  expect(await (await api(path, { token })).json()).toMatchObject({ apps: [{ handle: "user-guide", clientId: created.clientId, createdBy: `serviceUser:${installer!.id}` }] });
  const tokens = await signInToApp({ app: created, clientSecret }, admin);
  expect(await (await put()).json()).toEqual({ clientId: created.clientId, action: "unchanged", updated: [], secretReplaced: false });
  expect((await api("/api/v1/platform/session", { token: tokens.access_token })).status).toBe(200);
  const replacement = `lsc_${randomBytes(36).toString("base64url")}`;
  expect(await (await put({ clientSecret: replacement })).json()).toMatchObject({ clientId: created.clientId, action: "update", secretReplaced: true });
  await signInToApp({ app: created, clientSecret: replacement }, admin);
  expect(await (await put({ clientSecret: replacement, redirectUris: [REDIRECT, REDIRECT + "/new"] })).json()).toMatchObject({ action: "update", secretReplaced: false });
  expect((await api("/api/v1/platform/session", { token: tokens.access_token })).status).toBe(401);
  await fixture.db.update(schema.serviceUsers).set({ role: "member" }).where(eq(schema.serviceUsers.id, installer!.id));
  expect((await put()).status).toBe(403);
});
