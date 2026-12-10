import { createHash } from "node:crypto";
import { Hono } from "hono";
import { eq } from "drizzle-orm";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { McpServerView } from "@lightspeed-ai/sdk";
import { schema } from "@lightspeed-ai/platform-db";
import { decodeHttpRequest, problemResponse } from "../../test/http-fixture.js";
import { organizationFixture } from "../test/organization-fixture.js";
import { userSubject } from "../test/subject-fixture.js";
import type { AuthContext } from "./auth-context.js";
import type { ApiVariables, AppContext } from "./context.js";
import { mcpOAuthCallbackRoutes, mcpOAuthClientMetadata, mcpOAuthRoutes, mcpServerInputWithOAuthCredential } from "./mcp-oauth.js";
import type { OutboundFetch } from "./outbound-fetch.js";

const UNIVERSE = "11111111-1111-4111-8111-111111111111";
const RESOURCE = "https://mcp.example/mcp";
const AUTH = "https://auth.example";

type Fixture = Awaited<ReturnType<typeof organizationFixture>>;
let fixture: Fixture;
let runtimeCalls: Array<{ method: string; params: Record<string, any> }>;
let server: McpServerView;
let refusals: Map<string, { status: number; kind: string; detail: string }>;
let otherServers: McpServerView[];
let previousProviderId: string;
let authorizationServer: {
  cimd: boolean; registration: boolean; iss: boolean; registered: Record<string, unknown>;
  requests: Array<{ url: string; method: string; body: string; authorization: string | null }>;
};

function currentServer(overrides: Partial<McpServerView> = {}): McpServerView {
  return {
    serverId: "tracker", displayName: "Tracker", serverUrl: RESOURCE, defaultServerLabel: "tracker",
    description: "Issues", allowedTools: ["search"], execution: "runtime", exposure: "inject", approval: "never",
    allowPrivateNetwork: false, headers: { "x-team": { type: "literal", value: "core" } },
    authPolicy: { type: "requiredOAuth", resource: RESOURCE, scopes_default: ["read"] },
    credential: { type: "credential", credentialId: "cred_old", vault: UNIVERSE },
    status: "needsAuthConfig", revision: 3, createdAtMs: 1, updatedAtMs: 2,
    ...overrides,
  };
}

function runtime(method: string, params: Record<string, any>): unknown {
  switch (method) {
    case "mcp/servers/read": return { server };
    case "mcp/servers/put": {
      server = { ...currentServer(), ...params.server, revision: server.revision + 1 };
      return { server };
    }
    case "credentials/create": return { credential: { credentialId: "cred_new", providerKind: "mcpOAuth", status: "active", vault: UNIVERSE } };
    case "mcp/servers/list": return { servers: [server, ...otherServers] };
    case "credentials/read": return { credential: { credentialId: params.credentialId, providerId: previousProviderId, providerKind: "mcpOAuth", status: "active", vault: UNIVERSE } };
    case "credentials/revoke": return { credential: { credentialId: params.credentialId, providerKind: "mcpOAuth", status: "revoked", vault: UNIVERSE } };
    default: throw new Error(`unexpected runtime call ${method}`);
  }
}

/// A fake MCP server and authorization server, reached only through the
/// injected outbound fetch.
const outboundFetch: OutboundFetch = async (input, init) => {
  const url = new URL(String(input));
  const body = typeof init?.body === "string" ? init.body : init?.body instanceof URLSearchParams ? init.body.toString() : "";
  authorizationServer.requests.push({ url: url.href, method: init?.method ?? "GET", body, authorization: new Headers(init?.headers).get("authorization") });
  if (url.origin === "https://mcp.example" && url.pathname.startsWith("/.well-known/oauth-protected-resource")) {
    return Response.json({ resource: RESOURCE, authorization_servers: [AUTH], scopes_supported: ["read", "write"] });
  }
  if (url.href === `${AUTH}/.well-known/oauth-authorization-server`) {
    return Response.json({
      issuer: AUTH, authorization_endpoint: `${AUTH}/authorize`, token_endpoint: `${AUTH}/token`,
      response_types_supported: ["code"], code_challenge_methods_supported: ["S256"],
      token_endpoint_auth_methods_supported: ["client_secret_basic", "none"], scopes_supported: ["read", "write"],
      ...(authorizationServer.registration ? { registration_endpoint: `${AUTH}/register` } : {}),
      ...(authorizationServer.cimd ? { client_id_metadata_document_supported: true } : {}),
      ...(authorizationServer.iss ? { authorization_response_iss_parameter_supported: true } : {}),
    });
  }
  if (url.href === `${AUTH}/register`) {
    const metadata = JSON.parse(body) as Record<string, unknown>;
    return Response.json({ ...metadata, ...authorizationServer.registered }, { status: 201 });
  }
  if (url.href === `${AUTH}/token`) {
    return Response.json({ access_token: "access-1", token_type: "Bearer", expires_in: 3600, refresh_token: "refresh-1", scope: "read" });
  }
  return new Response("not found", { status: 404 });
};

function app(context: AppContext = fixture.context) {
  const hono = new Hono<{ Variables: ApiVariables }>();
  hono.use("*", async (c, next) => { c.set("auth", subject); await next(); });
  hono.route("/api/ui", mcpOAuthRoutes(context, outboundFetch));
  hono.route("/api/oauth", mcpOAuthCallbackRoutes(context, outboundFetch));
  return hono;
}
let subject: AuthContext;

function call(path: string, method = "GET", body?: unknown, context?: AppContext) {
  return app(context).request(path, { method, headers: { "content-type": "application/json" }, ...(body === undefined ? {} : { body: JSON.stringify(body) }) });
}

async function start(context?: AppContext) {
  const response = await call(`/api/ui/universes/${fixture.universe.id}/mcp-servers/tracker/oauth/start`, "POST", {}, context);
  expect(response.status).toBe(201);
  const started = await response.json() as { signInId: string; authorizeUrl: string; expiresAtMs: number; serverRevision: number };
  return { ...started, state: new URL(started.authorizeUrl).searchParams.get("state")! };
}

async function signIn(id: string) {
  const [row] = await fixture.db.select().from(schema.mcpOAuthSignIns).where(eq(schema.mcpOAuthSignIns.id, id));
  return row!;
}

function status(signInId: string) {
  return call(`/api/ui/universes/${fixture.universe.id}/mcp-servers/tracker/oauth/sign-ins/${signInId}`);
}

const callback = (query: string) => call(`/api/oauth/callback?${query}`);
const runtimeMethods = () => runtimeCalls.map((entry) => entry.method);

beforeEach(async () => {
  fixture = await organizationFixture();
  subject = await fixture.asUser("owner");
  runtimeCalls = [];
  refusals = new Map();
  server = currentServer();
  otherServers = [];
  previousProviderId = "mcp:tracker";
  authorizationServer = {
    cimd: false, registration: true, iss: false, requests: [],
    registered: { client_id: "registered-client", client_secret: "registered-secret", token_endpoint_auth_method: "client_secret_basic" },
  };
  vi.stubGlobal("fetch", vi.fn(async (url: unknown, init: RequestInit) => {
    const request = decodeHttpRequest(url as string | Request | URL, init);
    const params = (request.params ?? {}) as Record<string, any>;
    runtimeCalls.push({ method: request.method, params });
    const refusal = refusals.get(request.method);
    return refusal ? problemResponse(refusal) : Response.json(runtime(request.method, params));
  }));
});
afterEach(async () => {
  vi.unstubAllGlobals();
  await fixture.postgres.close();
});

describe("MCP sign-in start", () => {
  it("registers a client dynamically and stores the flow with only a hash of the state", async () => {
    const started = await start();
    const authorize = new URL(started.authorizeUrl);
    expect(authorize.origin + authorize.pathname).toBe(`${AUTH}/authorize`);
    expect(Object.fromEntries(authorize.searchParams)).toMatchObject({
      client_id: "registered-client", response_type: "code", code_challenge_method: "S256",
      redirect_uri: "http://localhost:3030/api/oauth/callback", resource: RESOURCE, scope: "read",
    });
    expect(started.serverRevision).toBe(3);
    const registration = authorizationServer.requests.find((request) => request.url === `${AUTH}/register`)!;
    expect(JSON.parse(registration.body)).toMatchObject({ client_name: "Lightspeed", redirect_uris: ["http://localhost:3030/api/oauth/callback"], token_endpoint_auth_method: "none" });

    const row = await signIn(started.signInId);
    expect(row).toMatchObject({ userId: "owner", serverId: "tracker", serverRevision: 3, status: "pending", resource: RESOURCE, scopes: ["read"] });
    expect(row.stateHash).toBe(createHash("sha256").update(started.state).digest("hex"));
    expect(row.codeVerifier).toBeTruthy();
    expect(row.authorization).toEqual({
      issuer: AUTH, authorizationEndpoint: `${AUTH}/authorize`, tokenEndpoint: `${AUTH}/token`, scopesSupported: ["read", "write"],
      clientId: "registered-client", clientSecret: "registered-secret", tokenEndpointAuthMethod: "clientSecretBasic",
      issParameterSupported: false,
    });
    expect(await (await status(started.signInId)).json()).toMatchObject({ signInId: started.signInId, status: "pending" });
  });

  it("registers once per authorization server and reuses the client", async () => {
    const first = new URL((await start()).authorizeUrl);
    const second = new URL((await start()).authorizeUrl);
    expect(authorizationServer.requests.filter((request) => request.url === `${AUTH}/register`)).toHaveLength(1);
    expect(second.searchParams.get("client_id")).toBe(first.searchParams.get("client_id"));
  });

  it("registers again once the authorization server rejects the client", async () => {
    const rejected = await start();
    expect((await callback(`state=${rejected.state}&error=invalid_client`)).status).toBe(400);
    await start();
    expect(authorizationServer.requests.filter((request) => request.url === `${AUTH}/register`)).toHaveLength(2);
  });

  it("keeps a registered public client's settings consistent with its method", async () => {
    // Some servers return a secret for a client registered with `none`.
    authorizationServer.registered = { client_id: "public-client", client_secret: "ignored-secret", token_endpoint_auth_method: "none" };
    const started = await start();
    const row = await signIn(started.signInId);
    expect(row.authorization).toMatchObject({ clientId: "public-client", tokenEndpointAuthMethod: "none" });
    expect(row.authorization).not.toHaveProperty("clientSecret");
  });

  it("refuses a confidential client registered without a secret", async () => {
    authorizationServer.registered = { client_id: "confidential-client", token_endpoint_auth_method: "client_secret_basic" };
    const refused = await call(`/api/ui/universes/${fixture.universe.id}/mcp-servers/tracker/oauth/start`, "POST", {});
    expect(refused.status).toBe(502);
    expect(await refused.json()).toEqual({ error: "the authorization server registered a client_secret_basic client without a client secret" });
  });

  it("uses the client-id metadata document where the authorization server accepts one", async () => {
    authorizationServer.cimd = true;
    authorizationServer.registration = false;
    const context = { ...fixture.context, env: { ...fixture.context.env, baseUrl: "https://platform.example" } };
    const started = await start(context);
    const documentUrl = "https://platform.example/api/oauth/client-metadata.json";
    expect(new URL(started.authorizeUrl).searchParams.get("client_id")).toBe(documentUrl);
    expect(authorizationServer.requests.some((request) => request.url.endsWith("/register"))).toBe(false);
    expect((await signIn(started.signInId)).authorization).toMatchObject({ clientId: documentUrl, tokenEndpointAuthMethod: "none" });
    expect(mcpOAuthClientMetadata(context.env)).toEqual({
      client_id: documentUrl, client_name: "Lightspeed", redirect_uris: ["https://platform.example/api/oauth/callback"],
      grant_types: ["authorization_code", "refresh_token"], response_types: ["code"], token_endpoint_auth_method: "none",
    });
  });

  it("requires configureResource and an OAuth policy", async () => {
    subject = await fixture.asUser("viewer");
    expect((await call(`/api/ui/universes/${fixture.universe.id}/mcp-servers/tracker/oauth/start`, "POST", {})).status).toBe(403);
    subject = await fixture.asUser("owner");
    server = currentServer({ authPolicy: { type: "requiredBearer" } });
    expect((await call(`/api/ui/universes/${fixture.universe.id}/mcp-servers/tracker/oauth/start`, "POST", {})).status).toBe(409);
    expect(authorizationServer.requests).toEqual([]);
  });
});

describe("MCP sign-in callback", () => {
  it("writes the token set, binds it with the server's headers kept and revokes the replaced credential", async () => {
    const started = await start();
    const response = await callback(`state=${started.state}&code=code-1`);
    expect(response.status).toBe(200);
    expect(response.headers.get("cache-control")).toBe("no-store");
    expect(await response.text()).toContain("Signed in. You can close this tab and return to Lightspeed.");

    const token = authorizationServer.requests.find((request) => request.url === `${AUTH}/token`)!;
    const form = new URLSearchParams(token.body);
    expect(Object.fromEntries(form)).toMatchObject({ grant_type: "authorization_code", code: "code-1", resource: RESOURCE, redirect_uri: "http://localhost:3030/api/oauth/callback" });
    expect(form.get("code_verifier")).toBeTruthy();
    expect(token.authorization).toBe(`Basic ${btoa("registered-client:registered-secret")}`);

    const created = runtimeCalls.find((entry) => entry.method === "credentials/create")!.params;
    expect(created).toMatchObject({
      vault: UNIVERSE, providerId: "mcp:tracker", displayName: "Tracker", exposure: "brokered", secret: "access-1",
      scopes: ["read"], audience: RESOURCE,
      oauth: {
        kind: "mcp", refreshToken: "refresh-1", tokenEndpoint: `${AUTH}/token`, authorizationEndpoint: `${AUTH}/authorize`,
        clientId: "registered-client", clientSecret: "registered-secret", tokenEndpointAuthMethod: "clientSecretBasic",
        issuer: AUTH, scopesSupported: ["read", "write"],
      },
    });
    expect(created.expiresAtMs).toBeGreaterThan(Date.now() + 3_500_000);
    const put = runtimeCalls.find((entry) => entry.method === "mcp/servers/put")!.params;
    expect(put.expectedRevision).toBe(3);
    expect(put.server).toMatchObject({
      serverId: "tracker", headers: { "x-team": { type: "literal", value: "core" } }, allowedTools: ["search"],
      credential: { type: "credential", credentialId: "cred_new" }, status: "active",
    });
    expect(put.server).not.toHaveProperty("revision");
    expect(runtimeCalls.filter((entry) => entry.method === "credentials/revoke").map((entry) => entry.params.credentialId)).toEqual(["cred_old"]);

    const row = await signIn(started.signInId);
    expect(row).toMatchObject({ status: "completed", credentialId: "cred_new", codeVerifier: null, error: null });
    expect(row.authorization).not.toHaveProperty("clientSecret");
    expect(await (await status(started.signInId)).json()).toMatchObject({ status: "completed", credentialId: "cred_new" });
    const audits = await fixture.db.select().from(schema.identityAudit).where(eq(schema.identityAudit.action, "mcp.oauth.connect"));
    expect(audits).toEqual([expect.objectContaining({ actorId: "owner", targetId: "tracker", universeId: fixture.universe.id, details: expect.objectContaining({ serverId: "tracker", mcpCredentialId: "cred_new" }) })]);

    // A repeated redirect does not redeem the code again.
    const tokenRequests = authorizationServer.requests.length;
    expect((await callback(`state=${started.state}&code=code-1`)).status).toBe(200);
    expect(authorizationServer.requests.length).toBe(tokenRequests);
  });

  it("signs in on a server a template manages: binding the token is all the lock allows", async () => {
    const [template] = await fixture.db.insert(schema.templates).values({ handle: "tools", content: {}, contentHash: "hash" }).returning();
    await fixture.db.insert(schema.universeTemplateResources).values({ universeId: fixture.universe.id, templateId: template!.id, kind: "mcpServer", resourceId: "tracker", entryHash: "entry" });
    const started = await start();
    expect((await callback(`state=${started.state}&code=code-1`)).status).toBe(200);
    expect(await signIn(started.signInId)).toMatchObject({ status: "completed", credentialId: "cred_new" });
    const put = runtimeCalls.find((entry) => entry.method === "mcp/servers/put")!.params;
    expect(put).toMatchObject({ expectedRevision: 3, server: { serverId: "tracker", credential: { type: "credential", credentialId: "cred_new" }, status: "active" } });
  });

  it("refuses an unknown state and another user's sign-in", async () => {
    const started = await start();
    expect((await callback("state=forged&code=code-1")).status).toBe(404);
    subject = await fixture.asUser("viewer");
    expect((await callback(`state=${started.state}&code=code-1`)).status).toBe(403);
    expect((await status(started.signInId)).status).toBe(404);
    subject = userSubject("other");
    expect((await callback(`state=${started.state}&code=code-1`)).status).toBe(403);
    expect(await signIn(started.signInId)).toMatchObject({ status: "pending", codeVerifier: expect.any(String) });
    expect(runtimeMethods()).not.toContain("credentials/create");
  });

  it("fails an expired sign-in", async () => {
    const started = await start();
    await fixture.db.update(schema.mcpOAuthSignIns).set({ expiresAt: new Date(Date.now() - 1_000) }).where(eq(schema.mcpOAuthSignIns.id, started.signInId));
    expect(await (await status(started.signInId)).json()).toMatchObject({ status: "expired" });
    const response = await callback(`state=${started.state}&code=code-1`);
    expect(response.status).toBe(400);
    expect(await response.text()).toContain("expired");
    expect(await signIn(started.signInId)).toMatchObject({ status: "failed", codeVerifier: null });
    expect(authorizationServer.requests.some((request) => request.url.endsWith("/token"))).toBe(false);
  });

  it("fails when the server changed during sign-in", async () => {
    const started = await start();
    server = currentServer({ revision: 4 });
    const response = await callback(`state=${started.state}&code=code-1`);
    expect(response.status).toBe(400);
    expect(await response.text()).toContain("the server changed during sign-in; connect again");
    expect(await (await status(started.signInId)).json()).toMatchObject({ status: "failed", error: "the server changed during sign-in; connect again" });
    expect(runtimeMethods()).not.toContain("credentials/create");
  });

  it("records the authorization server's refusal", async () => {
    const started = await start();
    const response = await callback(`state=${started.state}&error=access_denied&error_description=${encodeURIComponent("<b>no</b>")}`);
    expect(response.status).toBe(400);
    const page = await response.text();
    expect(page).toContain("access_denied");
    expect(page).not.toContain("<b>");
    expect(await signIn(started.signInId)).toMatchObject({ status: "failed", codeVerifier: null });
  });

  it("refuses a callback without iss when the authorization server promised one", async () => {
    authorizationServer.iss = true;
    const started = await start();
    expect((await signIn(started.signInId)).authorization).toMatchObject({ issParameterSupported: true });
    expect((await callback(`state=${started.state}&code=code-1`)).status).toBe(400);
    expect(await signIn(started.signInId)).toMatchObject({ status: "failed", codeVerifier: null });
    expect(authorizationServer.requests.some((request) => request.url.endsWith("/token"))).toBe(false);
    expect(runtimeMethods()).not.toContain("credentials/create");

    const again = await start();
    expect((await callback(`state=${again.state}&code=code-1&iss=${encodeURIComponent(AUTH)}`)).status).toBe(200);
    expect(await signIn(again.signInId)).toMatchObject({ status: "completed", credentialId: "cred_new" });
  });

  it("keeps a replaced credential that another server's sign-in made or another server uses", async () => {
    previousProviderId = "mcp:elsewhere";
    expect((await callback(`state=${(await start()).state}&code=code-1`)).status).toBe(200);
    expect(runtimeMethods()).not.toContain("credentials/revoke");

    previousProviderId = "mcp:tracker";
    server = currentServer();
    otherServers = [currentServer({ serverId: "wiki", credential: { type: "credential", credentialId: "cred_old", vault: UNIVERSE } })];
    expect((await callback(`state=${(await start()).state}&code=code-1`)).status).toBe(200);
    expect(runtimeMethods()).toContain("mcp/servers/list");
    expect(runtimeMethods()).not.toContain("credentials/revoke");
  });

  it("completes the sign-in when only the audit write fails", async () => {
    const started = await start();
    const original = fixture.db.insert.bind(fixture.db);
    const insert = vi.spyOn(fixture.db, "insert").mockImplementation(((table: unknown) => {
      if (table === schema.identityAudit) throw new Error("audit unavailable");
      return original(table as never);
    }) as typeof fixture.db.insert);
    const logged = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const response = await callback(`state=${started.state}&code=code-1`);
    expect(logged).toHaveBeenCalledWith("MCP sign-in could not write its audit event", expect.any(Error));
    insert.mockRestore();
    logged.mockRestore();
    expect(response.status).toBe(200);
    expect(await signIn(started.signInId)).toMatchObject({ status: "completed", credentialId: "cred_new" });
    expect(runtimeCalls.filter((entry) => entry.method === "credentials/revoke").map((entry) => entry.params.credentialId)).toEqual(["cred_old"]);
  });

  it("revokes the new credential when binding it fails", async () => {
    const started = await start();
    refusals.set("mcp/servers/put", { status: 409, kind: "conflict", detail: "revision changed" });
    expect((await callback(`state=${started.state}&code=code-1`)).status).toBe(400);
    expect(runtimeCalls.filter((entry) => entry.method === "credentials/revoke").map((entry) => entry.params.credentialId)).toEqual(["cred_new"]);
    expect(await signIn(started.signInId)).toMatchObject({ status: "failed", credentialId: null });
  });
});

describe("MCP auth discovery", () => {
  const discover = (serverUrl: string) => call(`/api/ui/universes/${fixture.universe.id}/mcp-servers/discover-auth`, "POST", { serverUrl });

  it("reports the protected-resource metadata and is advisory", async () => {
    expect(await (await discover(RESOURCE)).json()).toEqual({ oauth: { resource: RESOURCE, authorizationServers: [AUTH], scopesSupported: ["read", "write"] } });
    expect(await (await discover("https://elsewhere.example/mcp")).json()).toEqual({ oauth: null });
    subject = await fixture.asUser("viewer");
    expect((await discover(RESOURCE)).status).toBe(403);
  });
});

describe("Platform routes", () => {
  it("serves the client metadata document without a session and the callback only with one", async () => {
    const document = await fixture.app.request("/api/oauth/client-metadata.json");
    expect(document.status).toBe(200);
    expect(await document.json()).toEqual(mcpOAuthClientMetadata(fixture.env));
    expect((await fixture.app.request("/api/oauth/callback?state=s&code=c")).status).toBe(401);
  });
});

describe("binding input", () => {
  it("copies the whole server document", () => {
    const input = mcpServerInputWithOAuthCredential(currentServer({ status: "unverified" }), "cred_1");
    expect(input).toEqual({
      serverId: "tracker", displayName: "Tracker", serverUrl: RESOURCE, defaultServerLabel: "tracker",
      description: "Issues", allowedTools: ["search"], execution: "runtime", exposure: "inject", approval: "never",
      allowPrivateNetwork: false, headers: { "x-team": { type: "literal", value: "core" } },
      authPolicy: { type: "requiredOAuth", resource: RESOURCE, scopes_default: ["read"] },
      credential: { type: "credential", credentialId: "cred_1" }, status: "unverified",
    });
  });
});
