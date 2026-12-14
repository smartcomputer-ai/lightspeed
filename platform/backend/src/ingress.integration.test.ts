import { createLocalJWKSet, jwtVerify, type JSONWebKeySet } from "jose";
import { randomBytes } from "node:crypto";
import { eq } from "drizzle-orm";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import { schema } from "@lightspeed-ai/platform-db";
import { identityEnv, identityFixture, identityTestApp, responseCookies } from "../test/identity-fixture.js";
import type { AppContext } from "./context.js";
import { ingressGateway, localReturnPath, type ApplicationRoute, type IngressDecision } from "./ingress.js";

const random = () => randomBytes(32).toString("base64url");
const org = "preview-org";
const route = {
  applicationId: crypto.randomUUID(), organizationId: org,
  universeId: "11111111-1111-4111-8111-111111111111", environmentId: "preview", origin: "https://preview.apps.example.test",
  access: "private", endpoint: "http://provider.example.test/application", ticket: "route-ticket",
} satisfies ApplicationRoute;
const navigate = { "sec-fetch-mode": "navigate", "sec-fetch-dest": "document", "sec-fetch-site": "none" };
const sameOrigin = { "sec-fetch-mode": "cors", "sec-fetch-dest": "empty", "sec-fetch-site": "same-origin" };
let fixture: Awaited<ReturnType<typeof identityFixture>>;
let admit: ReturnType<typeof ingressGateway>;
let member: string;
let memberId: string;
let admin: string;

beforeAll(async () => {
  fixture = await identityFixture({ ...identityEnv, oidc: null, applicationBaseUrl: "https://apps.example.test",
    lightspeedApiUrl: "https://runtime.example/api/v1", lightspeedApiToken: random() });
  admit = ingressGateway({ ...fixture, pool: {} as never } as AppContext);
  const { db, request } = fixture;
  admin = responseCookies(await request("/api/auth/sign-in/email", { email: identityEnv.adminEmail, password: identityEnv.adminPassword }));
  const email = "member@preview.example.test";
  const password = "preview-test-password";
  const created = await request("/api/auth/admin/create-user", { email, password, name: "Preview", role: "user" }, admin);
  memberId = (await created.json() as { user: { id: string } }).user.id;
  member = responseCookies(await request("/api/auth/sign-in/email", { email, password }));
  await db.insert(schema.organization).values({ id: org, name: "Preview", slug: org, createdAt: new Date(), defaultProtected: false });
  await db.insert(schema.member).values({ id: "member", organizationId: org, userId: memberId, role: "member", createdAt: new Date() });
  await db.insert(schema.universes).values({ organizationId: org, name: "Preview", handle: "preview", lightspeedUniverseId: route.universeId, createdBy: memberId });
  await db.insert(schema.applications).values({ id: route.applicationId, organizationId: org, universeId: route.universeId,
    name: "Preview", createdBy: memberId });
  await db.insert(schema.applicationEndpoints).values({ applicationId: route.applicationId, universeId: route.universeId,
    origin: route.origin, environmentId: route.environmentId, access: route.access });
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    expect(String(url)).toBe("https://runtime.example/api/v1/internal/application-route");
    expect(JSON.parse(String(init?.body))).toEqual({ origin: route.origin });
    return Response.json({ universeId: route.universeId, environmentId: route.environmentId, access: "universe",
      endpoint: route.endpoint, ticket: route.ticket });
  }));
}, 30000);

afterAll(async () => { vi.unstubAllGlobals(); await fixture?.postgres.close(); });

const baseRole = (role: "viewer" | "contributor" | "operator") => fixture.db.update(schema.organization)
  .set({ baseUniverseRole: role }).where(eq(schema.organization.id, org));

function visit(path: string, { headers = {}, method = "GET", upgrade = false, to = route }: {
  headers?: Record<string, string>; method?: string; upgrade?: boolean; to?: ApplicationRoute;
} = {}) {
  return admit(new Request(`${to.origin}${path}`, { method, headers }), to, upgrade);
}

function refused(decision: IngressDecision): number {
  if (!(decision instanceof Response)) throw new Error("expected a refusal, not a forward");
  return decision.status;
}

async function assertion(decision: IngressDecision) {
  if (decision instanceof Response) throw new Error(`expected a forward, got ${decision.status}: ${await decision.text()}`);
  expect(decision.assertion).toEqual(expect.any(String));
  const jwks = await (await fixture.request("/api/ingress/jwks.json")).json() as JSONWebKeySet;
  expect(jwks.keys[0]).not.toHaveProperty("d");
  const keys = createLocalJWKSet(jwks);
  const options = { issuer: fixture.env.baseUrl, audience: route.origin, algorithms: ["EdDSA"], typ: "lightspeed-ingress+jwt" };
  const { payload } = await jwtVerify(decision.assertion!, keys, options);
  expect(payload.sub).toBe(`${(payload.principal as { kind: string }).kind}:${(payload.principal as { id: string }).id}`);
  expect(payload).toMatchObject({ applicationId: route.applicationId, organizationId: org, environmentId: route.environmentId, universe: { id: route.universeId } });
  expect(payload.exp! - payload.iat!).toBe(30);
  await expect(jwtVerify(decision.assertion!, keys, { ...options, audience: "https://another.apps.example.test" })).rejects.toMatchObject({ code: "ERR_JWT_CLAIM_VALIDATION_FAILED" });
  await expect(jwtVerify(decision.assertion!, keys, { ...options, currentDate: new Date(payload.exp! * 1000) })).rejects.toMatchObject({ code: "ERR_JWT_EXPIRED" });
  return payload as unknown as { principal: { kind: string; id: string; name: string }; universe: { id: string; role: string } };
}

/** Sign in through the Platform for a navigation to `path`, ending with the ingress session cookie. */
async function signIn(path: string, cookie = member) {
  const started = await visit(path, { headers: navigate });
  if (!(started instanceof Response)) throw new Error("expected sign-in to start");
  expect(started.status).toBe(303);
  const login = new URL(started.headers.get("location")!);
  expect(login.origin + login.pathname.replace(/[^/]+$/, "")).toBe(`${new URL(fixture.env.baseUrl).origin}/api/ingress/login/`);
  const [nonce] = started.headers.getSetCookie();
  expect(nonce).toMatch(/^__Host-lightspeed-nonce=[A-Za-z0-9_-]{43}; Secure; HttpOnly; SameSite=Lax; Path=\/; Max-Age=600$/);
  const signedIn = await fixture.request(login.pathname, undefined, cookie);
  expect(signedIn.status, await signedIn.clone().text()).toBe(303);
  const callback = new URL(signedIn.headers.get("location")!);
  expect(callback.origin + callback.pathname).toBe(`${route.origin}/.lightspeed/callback`);
  return { login, nonce: nonce!.split(";")[0]!, callback: callback.pathname + callback.search };
}

async function session(path = "/") {
  const { nonce, callback } = await signIn(path);
  const exchanged = await visit(callback, { headers: { ...navigate, cookie: nonce } });
  if (!(exchanged instanceof Response)) throw new Error("expected the callback to answer");
  expect(exchanged.status).toBe(303);
  const cookies = exchanged.headers.getSetCookie();
  expect(cookies[0]).toBe("__Host-lightspeed-nonce=; Secure; HttpOnly; SameSite=Lax; Path=/; Max-Age=0");
  expect(cookies[1]).toMatch(/^__Host-lightspeed-ingress=[A-Za-z0-9_-]{43}; Secure; HttpOnly; SameSite=Lax; Path=\/; Max-Age=3600$/);
  return { location: exchanged.headers.get("location"), cookie: cookies[1]!.split(";")[0]! };
}

describe("application ingress", () => {
  it("forwards public routes without identity or sign-in", async () => {
    const open = { ...route, access: "public" as const };
    expect(await visit("/.lightspeed/me", { to: open, headers: { ...navigate, authorization: "Bearer nonsense" } })).toEqual({ assertion: null });
    expect(await visit("/socket", { to: open, upgrade: true, method: "GET", headers: { origin: "https://elsewhere.test" } })).toEqual({ assertion: null });
  });

  it("fails closed on unusable routes, service workers and malformed credentials", async () => {
    for (const origin of [fixture.env.baseUrl, "http://preview.apps.example.test", `${route.origin}/path`]) {
      expect(refused(await visit("/", { to: { ...route, origin }, headers: navigate }))).toBe(403);
    }
    expect(refused(await visit("/sw.js", { headers: { ...sameOrigin, "service-worker": "script" } }))).toBe(403);
    expect(refused(await visit("/sw.js", { headers: { ...sameOrigin, "sec-fetch-dest": "serviceworker" } }))).toBe(403);
    // An explicit credential never falls back to a cookie or to sign-in.
    for (const authorization of ["Basic abc", "Bearer not-a-key", `Bearer lsp_${"a".repeat(1021)}`, "Bearer lsp_a, Bearer lsp_b"]) {
      expect(refused(await visit("/", { headers: { ...navigate, authorization } }))).toBe(401);
    }
    expect(refused(await visit("/.lightspeed/me", { method: "POST", headers: { origin: route.origin } }))).toBe(405);
    expect(refused(await visit("/.lightspeed/me", { upgrade: true, headers: { origin: route.origin } }))).toBe(405);
    expect(refused(await visit("/.lightspeed/callback?code=x", { method: "POST", headers: { origin: route.origin } }))).toBe(405);
    expect(refused(await visit(`/.lightspeed/callback?code=${random()}`, { headers: { ...navigate, authorization: `Bearer lsp_${random()}` } }))).toBe(401);
  });

  it("starts sign-in only for top-level navigations", async () => {
    expect(refused(await visit("/api/data", { headers: sameOrigin }))).toBe(401);
    expect(refused(await visit("/", { headers: { ...navigate, "sec-fetch-dest": "iframe" } }))).toBe(401);
    expect(refused(await visit("/.lightspeed/me", { headers: navigate }))).toBe(401);
    const started = await visit("/", { headers: navigate });
    expect(refused(started)).toBe(303);
    const login = new URL((started as Response).headers.get("location")!);
    const signIn = await fixture.request(login.pathname);
    expect(signIn.status).toBe(303);
    const page = new URL(signIn.headers.get("location")!, fixture.env.baseUrl);
    expect(page.pathname).toBe("/app/login");
    expect(page.searchParams.get("returnTo")).toBe(login.pathname);
  });

  it("returns only to local deep links", () => {
    for (const path of ["//evil.test", "/\\evil.test", "/a/..//evil.test", "/%2e%2e//evil.test", "https://evil.test",
      "/.lightspeed/callback?code=x", "/\nheader", `/${"a".repeat(2048)}`]) {
      expect(localReturnPath(path)).toBe("/");
    }
    expect(localReturnPath("/reviews?page=2")).toBe("/reviews?page=2");
  });

  it("checks effective roles and the original browser session throughout a one-use sign-in", async () => {
    const started = await visit("/reviews?page=2", { headers: navigate });
    const login = new URL((started as Response).headers.get("location")!);
    await baseRole("viewer");
    expect((await fixture.request(login.pathname, undefined, member)).status).toBe(403);
    await baseRole("contributor");
    const { nonce, callback } = await signIn("/reviews?page=2");
    expect(refused(await visit(callback, { headers: { ...navigate, cookie: `__Host-lightspeed-nonce=${random()}` } }))).toBe(401);
    expect(refused(await visit(callback, { headers: navigate }))).toBe(401);
    expect(refused(await visit(callback, { to: { ...route, environmentId: "other" }, headers: { ...navigate, cookie: nonce } }))).toBe(401);
    const exchanged = await visit(callback, { headers: { ...navigate, cookie: nonce } }) as Response;
    expect(exchanged.headers.get("location")).toBe("/reviews?page=2");
    expect(refused(await visit(callback, { headers: { ...navigate, cookie: nonce } }))).toBe(401);
    const cookie = exchanged.headers.getSetCookie()[1]!.split(";")[0]!;

    const identity = await assertion(await visit("/api/data", { headers: { ...sameOrigin, cookie } }));
    expect(identity).toMatchObject({ principal: { kind: "user", id: memberId, name: "Preview" }, universe: { id: route.universeId, role: "contributor" } });
    const me = await visit("/.lightspeed/me", { headers: { ...sameOrigin, cookie } }) as Response;
    expect(me.status).toBe(200);
    expect(await me.json()).toEqual({ applicationId: route.applicationId, organizationId: org, principal: { kind: "user", id: memberId, name: "Preview" },
      user: { id: memberId, name: "Preview" }, universe: { id: route.universeId, role: "contributor" } });
    // The handle belongs to this route only.
    expect(refused(await visit("/", { to: { ...route, environmentId: "other" }, headers: { ...sameOrigin, cookie } }))).toBe(401);
    expect(refused(await visit("/", { to: { ...route, origin: "https://other.apps.example.test" }, headers: { ...sameOrigin, cookie } }))).toBe(401);
    for (const changed of [{ applicationId: crypto.randomUUID() }, { organizationId: "other" }]) {
      expect(refused(await visit("/", { to: { ...route, ...changed }, headers: { ...sameOrigin, cookie } }))).toBe(401);
    }
    // A repeated handle is no handle.
    expect(refused(await visit("/api/data", { headers: { ...sameOrigin, cookie: `${cookie}; ${cookie}` } }))).toBe(401);

    await baseRole("viewer");
    expect(refused(await visit("/api/data", { headers: { ...sameOrigin, cookie } }))).toBe(403);
    await baseRole("operator");
    await assertion(await visit("/api/data", { headers: { ...sameOrigin, cookie } }));
    await fixture.request("/api/auth/sign-out", {}, member);
    expect(refused(await visit("/api/data", { headers: { ...sameOrigin, cookie } }))).toBe(401);
    expect(refused(await visit("/reviews", { headers: { ...navigate, cookie } }))).toBe(303);
    member = responseCookies(await fixture.request("/api/auth/sign-in/email", { email: "member@preview.example.test", password: "preview-test-password" }));
  });

  it("refuses cross-site and sibling-origin requests that carry the session cookie", async () => {
    await baseRole("contributor");
    const { cookie, location } = await session("/a/..//evil.test");
    expect(location).toBe("/");
    // Navigations may arrive from other sites; other requests must be same-origin.
    await assertion(await visit("/", { headers: { ...navigate, "sec-fetch-site": "cross-site", cookie } }));
    expect(refused(await visit("/api/data", { headers: { ...sameOrigin, "sec-fetch-site": "same-site", cookie } }))).toBe(403);
    expect(refused(await visit("/api/data", { headers: { ...sameOrigin, "sec-fetch-site": "cross-site", cookie } }))).toBe(403);
    expect(refused(await visit("/api/data", { method: "POST", headers: { ...sameOrigin, origin: "https://sibling.apps.example.test", cookie } }))).toBe(403);
    expect(refused(await visit("/api/data", { method: "POST", headers: { cookie } }))).toBe(403);
    await assertion(await visit("/api/data", { method: "POST", headers: { ...sameOrigin, origin: route.origin, cookie } }));
    await assertion(await visit("/api/data", { method: "HEAD", headers: { cookie } }));
    // WebSocket handshakes always need this exact origin.
    expect(refused(await visit("/socket", { upgrade: true, headers: { cookie } }))).toBe(403);
    expect(refused(await visit("/socket", { upgrade: true, headers: { origin: "https://sibling.apps.example.test", cookie } }))).toBe(403);
    await assertion(await visit("/socket", { upgrade: true, headers: { origin: route.origin, cookie } }));
  });

  it("requires writable ingress scope and current authority even on personal admin keys", async () => {
    async function create(restrictions: Record<string, unknown>) {
      const response = await fixture.request("/api/v1/platform/credentials", { name: "App", restrictions }, admin);
      expect(response.status).toBe(201);
      return await response.json() as { credential: { id: string }; secret: string };
    }
    const withKey = (apiKey: string, path = "/api/data") => visit(path, { headers: { authorization: `Bearer ${apiKey}` } });
    for (const restrictions of [{ readOnly: true }, { operations: ["environments/read"] },
      { organizationIds: ["another-org"] }, { universeIds: [crypto.randomUUID()] }]) {
      expect(refused(await withKey((await create(restrictions)).secret))).toBe(403);
    }
    expect(refused(await withKey(`lsp_${random()}`))).toBe(401);
    // A refused key never starts sign-in, even on a navigation.
    expect(refused(await visit("/", { headers: { ...navigate, authorization: `Bearer lsp_${random()}` } }))).toBe(401);
    const { credential, secret: apiKey } = await create({});
    expect((await assertion(await withKey(apiKey))).principal.kind).toBe("user");
    // Keys need no Origin, but a stated one must match.
    expect(refused(await visit("/api/data", { method: "POST", headers: { authorization: `Bearer ${apiKey}`, origin: "https://elsewhere.test" } }))).toBe(403);
    await assertion(await visit("/api/data", { method: "POST", headers: { authorization: `Bearer ${apiKey}` } }));
    const me = await withKey(apiKey, "/.lightspeed/me") as Response;
    expect(await me.json()).toMatchObject({ principal: { kind: "user" }, user: { name: expect.any(String) } });
    expect((await fixture.request(`/api/v1/platform/credentials/${credential.id}`, undefined, admin, "DELETE")).status).toBe(200);
    expect(refused(await withKey(apiKey))).toBe(401);
  });

  it("authorizes scoped service keys only while enabled with a sufficient grant", async () => {
    const [worker] = await fixture.db.insert(schema.serviceUsers).values({ organizationId: org, name: "Worker", role: "member" }).returning();
    const [universe] = await fixture.db.select().from(schema.universes).where(eq(schema.universes.lightspeedUniverseId, route.universeId));
    await baseRole("viewer");
    const response = await fixture.request(`/api/v1/platform/organizations/${org}/service-users/${worker!.id}/credentials`, {
      name: "App", restrictions: { operations: ["applications/access"], universeIds: [route.universeId] },
    }, admin);
    expect(response.status, await response.clone().text()).toBe(201);
    const { secret: apiKey } = await response.json() as { secret: string };
    const authorize = () => visit("/api/data", { headers: { authorization: `Bearer ${apiKey}` } });
    expect(refused(await authorize())).toBe(403);
    await fixture.db.insert(schema.universeGrants).values({ universeId: universe!.id, serviceUserId: worker!.id, role: "contributor" });
    expect((await assertion(await authorize())).principal).toEqual({ kind: "serviceUser", id: worker!.id, name: "Worker" });
    const me = await visit("/.lightspeed/me", { headers: { authorization: `Bearer ${apiKey}` } }) as Response;
    expect(await me.json()).toEqual({ applicationId: route.applicationId, organizationId: org, principal: { kind: "serviceUser", id: worker!.id, name: "Worker" }, universe: { id: route.universeId, role: "contributor" } });
    await fixture.db.update(schema.serviceUsers).set({ enabled: false }).where(eq(schema.serviceUsers.id, worker!.id));
    expect(refused(await authorize())).toBe(401);
  });

  it("serves sign-in and public keys on the Platform origin only when applications are configured", async () => {
    const plain = await identityTestApp(fixture.db, { ...fixture.env, applicationBaseUrl: undefined });
    expect((await plain.request("/api/ingress/jwks.json")).status).toBe(404);
    expect((await plain.request(`/api/ingress/login/${random()}`)).status).toBe(404);
    const keys = await fixture.request("/api/ingress/jwks.json");
    expect(keys.headers.get("cache-control")).toBe("no-store");
    expect((await fixture.request(`/api/ingress/login/${random()}`)).status).toBe(410);
    for (const method of ["POST"]) {
      for (const path of ["start", "exchange", "authorize"]) {
        expect((await fixture.request(`/api/ingress/${path}`, {}, "", method)).status).toBe(404);
      }
    }
  });
});
