import { userSubject } from "../test/subject-fixture.js";
import { universeActions, type UniverseRole } from "@lightspeed-ai/platform-shared";
import { Hono } from "hono";
import { afterEach, describe, expect, it, vi } from "vitest";
import { HTTP_OPERATIONS } from "@lightspeed-ai/sdk/server";
import type { AppContext, ApiVariables } from "./context.js";
import type { AuthContext, CredentialRestrictions } from "./auth-context.js";
import { policyBody, runtimeHttpRoutes } from "./runtime-http.js";
import { gatewayRoutes } from "./routes/gateway.js";
import { ADMIN_OPERATIONS, DENIED_OPERATIONS, MEMBER_OPERATIONS, NATIVE_OPERATIONS } from "./runtime-admission.js";

const mocks = vi.hoisted(() => ({ access: vi.fn(), create: vi.fn(), remove: vi.fn(), handle: vi.fn() }));
vi.mock("./routes/universes.js", () => ({ universeForRequest: mocks.access, listUniverseAccesses: vi.fn(async () => []), deleteManagedUniverse: mocks.remove, renameManagedUniverse: vi.fn(), updateUniverseLifecycle: vi.fn() }));
vi.mock(import("./universe-handles.js"), async (original) => ({ ...await original(), requireAvailableCachedHandle: mocks.handle }));
vi.mock("./organization-access.js", () => ({ listOrganizationsForPrincipal: vi.fn(async () => []), withOwnerNames: vi.fn(async (_db: unknown, organizations: unknown[]) => organizations) }));
const templateStore = "00000000-0000-4000-8000-0000000000aa";
vi.mock("./template-store.js", () => ({ TEMPLATE_STORE_REFERENCE: "_template-store", templateStoreUniverseId: vi.fn(async () => templateStore) }));
const runtimeUniverse = "00000000-0000-0000-0000-000000000001";
const token = "platform-test-token-12345678901234567890";
const connection = { runtime: "runtime", contractRevision: "1", caller: { single: false, tokenName: "platform" }, serverInfo: { name: "Lightspeed", version: "1" } };
const access = (role = "owner") => ({ universe: { id: "platform-id", lightspeedUniverseId: runtimeUniverse, features: {} }, handle: "acme", role, actions: universeActions([role as UniverseRole]), caller: { actorId: "alice", actions: universeActions([role as UniverseRole]) } });

function app(role = "owner", endpoint = "https://runtime.test/api/v1", platformAdmin = false, options: { auth?: AuthContext; organizationRole?: "admin" | "creator" | "member" } = {}) {
  const auth = options.auth ?? userSubject("alice", platformAdmin);
  mocks.access.mockResolvedValue({ ...access(role), auth, organizationRole: options.organizationRole ?? (platformAdmin ? "admin" : "member"), organization: { id: "organization", requireProtected: false } });
  const ctx = { db: { select: () => ({ from: () => ({ where: async () => [], then: (resolve: (rows: unknown[]) => unknown) => Promise.resolve([]).then(resolve) }) }), insert: () => ({ values: async (row: Record<string, unknown>) => { audits.push(row); } }) }, env: { lightspeedApiUrl: endpoint, lightspeedApiToken: token } } as unknown as AppContext;
  const result = new Hono<{ Variables: ApiVariables }>();
  result.use("*", async (c, next) => { c.set("auth", auth); c.set("session", { user: { id: "alice", role: platformAdmin ? "admin" : "user" } } as ApiVariables["session"]); await next(); });
  result.route("/api/v1", runtimeHttpRoutes(ctx));
  result.route("/api/ui/universes", gatewayRoutes(ctx));
  return result;
}
function runtime(handler: (url: URL, init: RequestInit) => Response | Promise<Response> = () => Response.json({})) {
  const calls: Array<{ url: URL; init: RequestInit }> = [];
  vi.stubGlobal("fetch", vi.fn(async (input: Parameters<typeof fetch>[0], init: RequestInit = {}) => {
    const url = new URL(String(input));
    calls.push({ url, init });
    if (url.pathname.endsWith("/connection")) return Response.json(connection);
    return handler(url, init);
  }));
  return calls;
}
const path = (suffix: string) => `/api/v1/universes/acme${suffix}`;
let audits: Array<Record<string, unknown>> = [];
afterEach(() => { vi.unstubAllGlobals(); vi.clearAllMocks(); audits = []; });

describe("shared resource API admission", () => {
  it("classifies the complete current catalog explicitly, without overlapping admissions", () => {
    for (const spec of Object.values(HTTP_OPERATIONS)) {
      expect([MEMBER_OPERATIONS, ADMIN_OPERATIONS, NATIVE_OPERATIONS, DENIED_OPERATIONS].filter(set => set.has(spec.operationId)), spec.operationId).toHaveLength(1);
    }
  });
  it("lets whoever manages templates upload to the template store and read it back, and do nothing else there", async () => {
    const calls = runtime(() => Response.json({ blobs: [] }));
    const store = (suffix: string) => `/api/v1/universes/_template-store${suffix}`;
    const presence = store(`/blobs/presence?blobRefs=sha256%3A${"0".repeat(64)}`);
    // A universe Owner without manageTemplates, and a Platform Admin whose key is narrowed to an organization, are refused.
    expect((await app("owner").request(presence)).status).toBe(403);
    const narrowed = { ...userSubject("alice", true), credential: { kind: "personalKey", id: "key", restrictions: { organizationIds: ["organization"] } as CredentialRestrictions } } as AuthContext;
    expect((await app("owner", undefined, true, { auth: narrowed }).request(presence)).status).toBe(403);
    expect(calls.filter(call => !call.url.pathname.endsWith("/connection"))).toEqual([]);

    const admin = app("owner", undefined, true);
    expect((await admin.request(presence)).status).toBe(200);
    expect(calls.at(-1)!.url.pathname).toBe(`/api/v1/universes/${templateStore}/blobs/presence`);
    expect((await admin.request(store("/vfs/snapshots"), { method: "POST", body: JSON.stringify({ manifest: {} }), headers: { "content-type": "application/json" } })).status).toBe(200);
    expect(calls.at(-1)!.url.pathname).toBe(`/api/v1/universes/${templateStore}/vfs/snapshots`);
    // Its workspaces are the Platform's alone.
    const before = calls.length;
    expect((await admin.request(store("/vfs/workspaces"))).status).toBe(404);
    expect((await admin.request(store("/vfs/workspaces/kit"), { method: "DELETE" })).status).toBe(404);
    expect(calls.slice(before).filter(call => !call.url.pathname.endsWith("/connection"))).toEqual([]);
    // It is never looked up as a universe.
    expect(mocks.access).not.toHaveBeenCalled();
  });
  it("keeps cross-universe copies internal even for Platform administrators", async () => {
    const calls = runtime();
    const admin = app("owner", undefined, true);
    for (const route of ["blobs/copy", "vfs/snapshots/copy"]) {
      expect((await admin.request(`/api/v1/deployment/${route}`, { method: "POST" })).status).toBe(404);
    }
    expect(calls).toHaveLength(0);
  });
  it("keeps environment routing behind application publication even for administrators", async () => {
    const calls = runtime();
    const admin = app("owner", undefined, true);
    for (const prefix of ["/api/v1", "/api/ui"]) {
      const result = await admin.request(`${prefix}/universes/acme/environments/env/ingress`, {
        method: "PUT", headers: { "content-type": "application/json" }, body: JSON.stringify({ enabled: true, access: "public" }),
      });
      expect(result.status).toBe(404);
    }
    expect(calls).toHaveLength(0);
  });
  it("never forwards unknown or service routes", async () => {
    const calls = runtime(); const api = app();
    expect((await api.request(path("/credentials/token/lease"), { method: "POST" })).status).toBe(404);
    expect((await api.request(path("/invented"))).status).toBe(404);
    expect(calls).toHaveLength(0);
  });
  it("never forwards a shared vault, or another universe's vault, to someone who is not an unrestricted Platform Admin", async () => {
    const calls = runtime();
    const shared = [
      ["PUT", "/api/v1/vaults/development/providers/openai"],
      ["GET", "/api/v1/vaults/development/credentials"],
      // A universe handle could equal a shared vault's handle; only the id names the own vault.
      ["GET", "/api/v1/vaults/acme/credentials"],
      ["GET", "/api/v1/vaults/platform-id/providers"],
      ["POST", "/api/v1/vaults/00000000-0000-0000-0000-0000000000a1/credentials"],
    ] as const;
    const restricted = { ...userSubject("alice", true), credential: { kind: "personalKey", id: "key", restrictions: { organizationIds: ["organization"] } } } as AuthContext;
    for (const api of [app("owner"), app("owner", undefined, false, { auth: restricted })]) {
      for (const [method, url] of shared) {
        const response = await api.request(url, { method, ...(method === "GET" ? {} : { body: "{}" }) });
        expect(response.status, `${method} ${url}`).toBe(404);
      }
      // Shared vault administration is deployment administration, as is
      // reading the deployment's model catalog.
      for (const [method, url] of [["POST", "/api/v1/vaults"], ["GET", "/api/v1/vaults"], ["GET", "/api/v1/vaults/development"], ["DELETE", "/api/v1/vaults/development"], ["GET", "/api/v1/model-catalog"]] as const) {
        expect((await api.request(url, { method, ...(method === "POST" ? { body: "{}" } : {}) })).status, `${method} ${url}`).toBe(403);
      }
    }
    expect(calls.filter(call => !call.url.pathname.endsWith("/connection"))).toHaveLength(0);
    expect(audits).toEqual([]);
  });
  it("forwards a Platform Admin's vault method on a shared vault by the id the runtime resolved, and audits writes", async () => {
    const sharedId = "00000000-0000-4000-8000-0000000000a1";
    const calls = runtime(url => url.pathname === "/api/v1/vaults/development" ? Response.json({ vault: { vaultId: sharedId, handle: "development", universes: 1, createdAtMs: 1, updatedAtMs: 1 } }) : Response.json({}));
    const api = app("viewer", undefined, true);
    expect((await api.request("/api/v1/vaults/development/credentials?status=active")).status).toBe(200);
    expect(calls.at(-1)!.url.pathname).toBe(`/api/v1/vaults/${sharedId}/credentials`);
    expect(calls.at(-1)!.url.search).toBe("?status=active");
    expect(new Headers(calls.at(-1)!.init.headers).get("x-lightspeed-actor")).toBe("alice");
    expect(audits).toEqual([]);
    expect((await api.request("/api/v1/vaults/development/providers/model:openai", { method: "PUT", body: '{"config":{"type":"modelApiKey"}}' })).status).toBe(200);
    expect(calls.at(-1)!.url.pathname).toBe(`/api/v1/vaults/${sharedId}/providers/model%3Aopenai`);
    expect(audits).toMatchObject([{ action: "vault.api", targetId: sharedId, details: { operation: "providers/put" } }]);
  });
  it("forwards a dry run on a shared vault without auditing it as a write", async () => {
    const sharedId = "00000000-0000-4000-8000-0000000000a1";
    const calls = runtime(url => url.pathname === "/api/v1/vaults/development" ? Response.json({ vault: { vaultId: sharedId, handle: "development", universes: 1, createdAtMs: 1, updatedAtMs: 1 } }) : Response.json({}));
    const api = app("viewer", undefined, true);
    const response = await api.request("/api/v1/vaults/development/credentials/tracker-token", { method: "PUT", headers: { "content-type": "application/json" }, body: '{"secret":"value","dryRun":true}' });
    expect(response.status).toBe(200);
    expect(calls.at(-1)!.url.pathname).toBe(`/api/v1/vaults/${sharedId}/credentials/tracker-token`);
    expect(await new Response(calls.at(-1)!.init.body).json()).toEqual({ secret: "value", dryRun: true });
    expect(audits).toEqual([]);
  });
  it("does not forward a Platform Admin's reference to a universe's own vault as a shared vault", async () => {
    const other = "00000000-0000-4000-8000-0000000000b2";
    // The runtime resolves only shared vaults here; a universe's id is not one.
    const calls = runtime(url => url.pathname === `/api/v1/vaults/${other}` ? new Response(JSON.stringify({ type: "about:blank", title: "not found", detail: "vault not found", status: 404, kind: "notFound" }), { status: 404, headers: { "content-type": "application/problem+json" } }) : Response.json({}));
    const response = await app("owner", undefined, true).request(`/api/v1/vaults/${other}/credentials`);
    expect(response.status).toBe(404);
    expect(calls.map(call => call.url.pathname).filter(pathname => !pathname.endsWith("/connection"))).toEqual([`/api/v1/vaults/${other}`]);
  });
  it("lets a Platform Admin create, list, read and change shared vaults, but never set a universe's list", async () => {
    const calls = runtime(() => Response.json({ created: true, vault: { vaultId: "00000000-0000-4000-8000-0000000000a1", handle: "research" } }));
    const api = app("owner", undefined, true);
    expect((await api.request("/api/v1/vaults", { method: "POST", headers: { "content-type": "application/json" }, body: '{"handle":"research"}' })).status).toBe(200);
    expect((await api.request("/api/v1/vaults")).status).toBe(200);
    expect((await api.request("/api/v1/vaults/research")).status).toBe(200);
    expect((await api.request("/api/v1/vaults/research", { method: "PUT", body: '{"displayName":"Research"}' })).status).toBe(200);
    expect(calls.filter(call => !call.url.pathname.endsWith("/connection")).map(call => `${call.init.method} ${call.url.pathname}`)).toEqual(["POST /api/v1/vaults", "GET /api/v1/vaults", "GET /api/v1/vaults/research", "PUT /api/v1/vaults/research"]);
    expect(audits).toMatchObject([
      { action: "vault.api", targetId: "research", details: { operation: "deployment/vaults/create" } },
      { action: "vault.api", targetId: "research", details: { operation: "deployment/vaults/put" } },
    ]);
    const before = calls.length;
    expect((await api.request(path("/vaults"), { method: "PUT", body: '{"vaults":[]}' })).status).toBe(404);
    expect(calls).toHaveLength(before);
  });
  it("admits a universe's own vault under the universe action its vault action maps to", async () => {
    let forwarded = "";
    const calls = runtime(async (_url, init) => { forwarded = init.body ? await new Response(init.body).text() : ""; return Response.json({}); });
    const own = `/api/v1/vaults/${runtimeUniverse}`;
    expect((await app("viewer").request(`${own}/credentials?status=active`)).status).toBe(200);
    expect(calls.at(-1)!.url.pathname).toBe(`/api/v1/vaults/${runtimeUniverse}/credentials`);
    expect(calls.at(-1)!.url.search).toBe("?status=active");
    expect(new Headers(calls.at(-1)!.init.headers).get("x-lightspeed-actor")).toBe("alice");
    // The universe's id in any case names its own vault, forwarded as stored.
    expect((await app("viewer").request(`/api/v1/vaults/${runtimeUniverse.toUpperCase()}/providers`)).status).toBe(200);
    expect(calls.at(-1)!.url.pathname).toBe(`/api/v1/vaults/${runtimeUniverse}/providers`);
    const before = calls.length;
    const refused = await app("contributor").request(`${own}/credentials`, { method: "POST", body: '{"secret":"t"}' });
    expect(refused.status).toBe(403);
    expect(await refused.json()).toMatchObject({ detail: "universe permission required: configureResource" });
    expect(calls).toHaveLength(before + 1);
    const body = '{"secret":"t","exposure":"retrievable"}';
    expect((await app("operator").request(`${own}/credentials`, { method: "POST", headers: { "content-type": "application/json" }, body })).status).toBe(200);
    expect(calls.at(-1)!.url.pathname).toBe(`/api/v1/vaults/${runtimeUniverse}/credentials`);
    expect(forwarded).toBe(body);
  });
  it("lists a universe's vaults for anyone who can read it", async () => {
    const calls = runtime(() => Response.json({ vaults: [] }));
    expect((await app("viewer").request(path("/vaults"))).status).toBe(200);
    expect(calls.at(-1)!.url.pathname).toBe(`/api/v1/universes/${runtimeUniverse}/vaults`);
  });
  it("enforces operation roles and returns typed HTTP problems", async () => {
    const calls = runtime();
    const response = await app("viewer").request(path("/profiles/main"), { method: "PUT", body: "{}" });
    expect(response.status).toBe(403);
    expect(response.headers.get("content-type")).toBe("application/problem+json");
    expect(await response.json()).toMatchObject({ status: 403, kind: "forbidden", detail: "universe permission required: manageProfile" });
    expect(calls).toHaveLength(1);
  });
  it("streams opaque bodies unchanged, preserves a configured prefix and replaces caller identity", async () => {
    const body = '{"unknown":12345678901234567890,"workspaceId":"docs","displayName":"unchanged"}';
    let forwarded = "";
    const calls = runtime(async (_url, init) => { forwarded = await new Response(init.body).text(); return Response.json({ workspace: { workspaceId: "docs" } }); });
    const response = await app("operator", "https://runtime.test/gateway/api/v1").request(path("/vfs/workspaces"), {
      method: "POST", headers: { "content-type": "application/json", authorization: "Bearer attacker", "x-lightspeed-actor": "mallory", "x-lightspeed-universe": "other", cookie: "secret=1" }, body,
    });
    expect(response.status).toBe(200); expect(forwarded).toBe(body);
    const call = calls.at(-1)!;
    expect(call.url.pathname).toBe(`/gateway/api/v1/universes/${runtimeUniverse}/vfs/workspaces`);
    const headers = new Headers(call.init.headers);
    expect(headers.get("authorization")).toBe(`Bearer ${token}`);
    expect(headers.get("x-lightspeed-actor")).toBe("alice");
    expect(headers.has("x-lightspeed-universe")).toBe(false);
    expect(headers.has("cookie")).toBe(false);
    expect(call.init.redirect).toBe("error");
  });
  it("fails closed when the deployed contract does not match", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => Response.json({ ...connection, contractRevision: "future" })));
    const response = await app().request(path("/profiles"));
    expect(response.status).toBe(502);
    expect(await response.json()).toMatchObject({ kind: "invalidRequest", status: 502 });
  });
  it("forces member visibility and reversible deletion in query parameters", async () => {
    const calls = runtime(url => url.pathname.endsWith("/sessions/s") ? Response.json({ session: { access: { visibility: "universe" } } }) : Response.json({}));
    const api = app("operator");
    expect((await api.request(path("/sessions?visibleTo=mallory"))).status).toBe(200);
    expect(calls.at(-1)!.url.searchParams.get("visibleTo")).toBe("alice");
    expect((await api.request(path("/sessions/s?softDelete=false&sharedOnly=false"), { method: "DELETE" })).status).toBe(200);
    expect(calls.at(-1)!.url.searchParams.get("softDelete")).toBe("true");
    expect(calls.at(-1)!.url.searchParams.get("sharedOnly")).toBe("true");
  });
  it.each(["/api/ui/universes/acme", "/api/v1/universes/acme"])("checks session visibility before proxying a follow at %s", async prefix => {
    let owner = "bob";
    const calls = runtime(url => url.pathname.endsWith("/follow")
      ? new Response("event: session/follow/end\ndata: {}\n\n", { headers: { "content-type": "text/event-stream" } })
      : Response.json({ session: { access: { visibility: "restricted", createdBy: { kind: "actor", id: owner } } } }));
    const api = app("viewer");
    const endpoint = `${prefix}/sessions/s/follow?after=5`;
    const headers = { accept: "text/event-stream" };
    expect((await api.request(endpoint, { headers })).status).toBe(404);
    expect(calls.some(call => call.url.pathname.endsWith("/follow"))).toBe(false);
    owner = "alice";
    const stream = await api.request(endpoint, { headers });
    expect(stream.headers.get("x-accel-buffering")).toBe("no");
    expect(await stream.text()).toContain("session/follow/end");
    expect(calls.at(-1)!.url.search).toBe("?after=5");
  });
  it("inspects session policy bodies, enforcing prepared profiles and retention", async () => {
    let forwarded = "";
    runtime(async (_url, init) => { forwarded = await new Response(init.body).text(); return Response.json({ session: { id: "new" } }); });
    const api = app("contributor");
    const response = await api.request(path("/sessions"), { method: "POST", headers: { "content-type": "application/json" }, body: '{"displayName":"Work","profile":{"kind":"named","profileId":"saved"}}' });
    expect(response.status).toBe(200);
    expect(JSON.parse(forwarded)).toEqual({ displayName: "Work", profile: { kind: "named", profileId: "saved" }, deleteAfterCloseMs: null });
    expect((await api.request(path("/sessions"), { method: "POST", body: '{"profile":{"kind":"inline","profile":{"instructions":"override"}}}' })).status).toBe(403);
  });
  it("inspects a contributor's configuration change and admits only its own model choice", async () => {
    const model = { providerId: "openai", apiKind: "openai:responses", model: "gpt-small" };
    let forwarded = "";
    runtime(async (url, init) => {
      if (url.pathname.endsWith("/sessions/s")) return Response.json({ session: { access: { visibility: "restricted", createdBy: { kind: "actor", id: "alice" } }, config: { model }, configRevision: 4 } });
      forwarded = await new Response(init.body).text();
      return Response.json({ session: { id: "s" } });
    });
    const api = app("contributor");
    const put = (config: unknown) => api.request(path("/sessions/s/config"), { method: "PUT", headers: { "content-type": "application/json" }, body: JSON.stringify({ config }) });
    expect((await put({ model: { ...model, model: "gpt-large" }, generation: { reasoningEffort: "high" } })).status).toBe(200);
    expect(JSON.parse(forwarded)).toEqual({ config: { model: { ...model, model: "gpt-large" }, generation: { reasoningEffort: "high" } }, expectedConfigRevision: 4 });
    forwarded = "";
    expect((await put({ model, features: { web: {} } })).status).toBe(403);
    expect(forwarded).toBe("");
    const runs = (config: unknown) => api.request(path("/sessions/s/runs"), { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ source: { type: "input", items: [] }, config }) });
    expect((await runs({ model: { ...model, model: "gpt-large" }, generation: { reasoningEffort: "high" } })).status).toBe(200);
    expect(JSON.parse(forwarded)).toMatchObject({ config: { model: { model: "gpt-large" }, generation: { reasoningEffort: "high" } } });
    forwarded = "";
    expect((await runs({ limits: { maxTurns: 1 } })).status).toBe(403);
    expect(forwarded).toBe("");
  });
  it("rejects path-owned body fields and unsafe integers before rewriting", async () => {
    const calls = runtime(); const api = app("contributor");
    expect((await api.request(path("/sessions/s/runs"), { method: "POST", body: '{"sessionId":"another","source":{"type":"input","items":[]}}' })).status).toBe(400);
    expect((await api.request(path("/sessions"), { method: "POST", body: '{"sessionId":9007199254740993}' })).status).toBe(403);
    expect(calls.every(call => call.url.pathname.endsWith("/connection"))).toBe(true);
  });
  it("bounds policy bodies even without Content-Length", async () => {
    const calls = runtime();
    const response = await app("contributor").request(path("/sessions"), { method: "POST", body: JSON.stringify({ displayName: "x".repeat(4 * 1024 * 1024) }) });
    expect(response.status).toBe(413); expect(calls).toHaveLength(1);
  });
  it("reads up to 4 MiB of a template put, which may inline workspace files, and 1 MiB elsewhere", async () => {
    const body = JSON.stringify({ content: "x".repeat(2 * 1024 * 1024) });
    const request = () => new Request("https://platform.test/api/v1/platform/templates/tools", { method: "PUT", body });
    expect(await policyBody(request(), { operation: "platform/templates/put" })).toEqual(JSON.parse(body));
    await expect(policyBody(request(), { operation: "platform/templates/delete" })).rejects.toMatchObject({ status: 413, message: "policy-inspected body exceeds 1 MiB" });
    await expect(policyBody(request())).rejects.toMatchObject({ status: 413 });
    const larger = new Request("https://platform.test/api/v1/platform/templates/tools", { method: "PUT", body: JSON.stringify({ content: "x".repeat(4 * 1024 * 1024) }) });
    await expect(policyBody(larger, { operation: "platform/templates/put" })).rejects.toMatchObject({ status: 413, message: "policy-inspected body exceeds 4 MiB" });
  });
  it("reads the body of a write the template lock inspects and forwards it with nested path fields restored", async () => {
    let forwarded = "";
    const calls = runtime(async (url, init) => { if (init.body) forwarded = await new Response(init.body).text(); return Response.json(url.pathname.endsWith("/mcp/servers/warehouse") && init.method === "PUT" ? { server: { serverId: "warehouse" } } : {}); });
    const server = { serverUrl: "https://warehouse.example/mcp", defaultServerLabel: "warehouse" };
    const response = await app("operator").request(path("/mcp/servers/warehouse"), { method: "PUT", headers: { "content-type": "application/json" }, body: JSON.stringify({ server, expectedRevision: 2 }) });
    expect(response.status).toBe(200);
    expect(calls.at(-1)!.url.pathname).toBe(`/api/v1/universes/${runtimeUniverse}/mcp/servers/warehouse`);
    // The runtime takes `server.serverId` from the path; the rest of `server` is kept.
    expect(JSON.parse(forwarded)).toEqual({ server, expectedRevision: 2 });
  });
  it("forwards binary responses and cancels the upstream reader", async () => {
    const canceled = vi.fn(); let upstreamSignal: AbortSignal | null | undefined;
    runtime((_url, init) => { upstreamSignal = init.signal; return new Response(new ReadableStream({ start(controller) { controller.enqueue(new Uint8Array([0, 255, 1])); }, cancel: canceled }), { headers: { "content-type": "application/octet-stream" } }); });
    const response = await app("viewer").request(path(`/blobs/${encodeURIComponent(`sha256:${"a".repeat(64)}`)}/content`));
    expect(response.status).toBe(200);
    const reader = response.body!.getReader();
    expect((await reader.read()).value).toEqual(new Uint8Array([0, 255, 1]));
    await reader.cancel();
    expect(canceled).toHaveBeenCalledOnce(); expect(upstreamSignal?.aborted).toBe(true);
  });
  it("forwards byte ranges of blob downloads", async () => {
    let upstreamRange: string | null = null;
    runtime((_url, init) => { upstreamRange = new Headers(init.headers).get("range"); return new Response(new Uint8Array([1, 2]), { status: 206, headers: { "content-type": "application/octet-stream", "content-range": "bytes 8-9/10", "accept-ranges": "bytes" } }); });
    const response = await app("viewer").request(path(`/blobs/${encodeURIComponent(`sha256:${"a".repeat(64)}`)}/content`), { headers: { range: "bytes=8-" } });
    expect(upstreamRange).toBe("bytes=8-");
    expect(response.status).toBe(206);
    expect(response.headers.get("content-range")).toBe("bytes 8-9/10");
    expect(response.headers.get("accept-ranges")).toBe("bytes");
    expect(new Uint8Array(await response.arrayBuffer())).toEqual(new Uint8Array([1, 2]));
  });
  it("ends the event stream cleanly when the watch must be reauthorized", async () => {
    vi.useFakeTimers();
    try {
      const event = new TextEncoder().encode("event: watch/reset\ndata: {}\n\n");
      const calls = runtime((_url, { signal }) => new Response(new ReadableStream({
        start(controller) {
          controller.enqueue(event);
          signal!.addEventListener("abort", () => controller.error(signal!.reason), { once: true });
        },
      }), { headers: { "content-type": "text/event-stream" } }));
      const response = await app().request(path("/events"));
      const reader = response.body!.getReader();
      expect((await reader.read()).value).toEqual(event);
      const pending = reader.read();
      const upstream = calls.at(-1)!.init.signal!;
      vi.advanceTimersByTime(59_999);
      expect(upstream.aborted).toBe(false);
      vi.advanceTimersByTime(1);
      expect(upstream.aborted).toBe(true);
      await expect(pending).resolves.toMatchObject({ done: true });
    } finally {
      vi.useRealTimers();
    }
  });
  it("propagates an unexpected upstream watch failure", async () => {
    const failure = new DOMException("Runtime disconnected", "AbortError");
    runtime(() => new Response(new ReadableStream({ start(controller) { controller.error(failure); } }), {
      headers: { "content-type": "text/event-stream" },
    }));
    const response = await app().request(path("/events"));
    await expect(response.text()).rejects.toBe(failure);
  });
  it("uses native lifecycle services instead of forwarding universe deletion", async () => {
    const calls = runtime(); mocks.remove.mockResolvedValue({ state: "deleting" });
    const response = await app("owner", undefined, true).request(path(""), { method: "DELETE" });
    expect(response.status).toBe(200);
    expect(mocks.remove).toHaveBeenCalledWith(expect.anything(), expect.objectContaining({ handle: "acme" }));
    expect(calls).toHaveLength(1);
  });
  it.each(["member", "creator", "admin"] as const)("does not let an organization %s who owns a universe allocate deployment providers", async organizationRole => {
    const calls = runtime();
    const api = app("owner", undefined, false, { organizationRole });
    for (const method of ["PUT", "DELETE"]) {
      const response = await api.request(path("/deployment-provider-bindings/compute"), {
        method,
        ...(method === "PUT" ? { body: '{"enabled":true}', headers: { "content-type": "application/json" } } : {}),
      });
      expect(response.status).toBe(403);
      expect(await response.json()).toMatchObject({ kind: "forbidden", detail: "deployment permission required: configureDeployment" });
    }
    expect(mocks.access).not.toHaveBeenCalled();
    expect(calls.every(call => call.url.pathname.endsWith("/connection"))).toBe(true);
  });
  it.each(["PUT", "DELETE"])("allows scoped Platform Admin %s requests to manage a universe's provider bindings", async method => {
    const auth = userSubject("alice", true);
    const operation = method === "PUT" ? "deployment/environment-providers/bindings/put" : "deployment/environment-providers/bindings/delete";
    auth.credential = { kind: "personalKey", id: "admin-key", restrictions: { organizationIds: ["organization"], universeIds: [runtimeUniverse], operations: [operation] } };
    let forwarded = "";
    const calls = runtime(async (_url, init) => {
      forwarded = await new Response(init.body).text();
      return Response.json({ binding: { universeId: runtimeUniverse, providerId: "compute", enabled: true } });
    });
    const response = await app("owner", undefined, true, { auth }).request(path("/deployment-provider-bindings/compute"), {
      method,
      ...(method === "PUT" ? { body: '{"enabled":true}', headers: { "content-type": "application/json" } } : {}),
    });
    expect(response.status).toBe(200);
    expect(calls).toHaveLength(2);
    expect(calls[1]!.url.pathname).toBe(`/api/v1/universes/${runtimeUniverse}/deployment-provider-bindings/compute`);
    expect(calls[1]!.init.method).toBe(method);
    expect(forwarded).toBe(method === "PUT" ? '{"enabled":true}' : "");
    expect(new Headers(calls[1]!.init.headers).get("x-lightspeed-actor")).toBe("alice");
  });
  it.each([
    ["read-only", { readOnly: true }],
    ["another organization", { organizationIds: ["another-organization"] }],
    ["another universe", { universeIds: ["00000000-0000-0000-0000-000000000002"] }],
    ["another operation", { operations: ["environments/provider-bindings/list"] }],
  ] satisfies Array<[string, CredentialRestrictions]>)("honors %s restrictions on a Platform Admin binding key", async (_label, restrictions) => {
    const auth = userSubject("alice", true);
    auth.credential = { kind: "personalKey", id: "admin-key", restrictions };
    const calls = runtime();
    const api = app("owner", undefined, true, { auth });
    for (const method of ["PUT", "DELETE"]) {
      const response = await api.request(path("/deployment-provider-bindings/compute"), {
        method,
        ...(method === "PUT" ? { body: '{"enabled":true}', headers: { "content-type": "application/json" } } : {}),
      });
      expect(response.status).toBe(403);
      expect(await response.json()).toMatchObject({ kind: "forbidden" });
    }
    expect(calls.every(call => call.url.pathname.endsWith("/connection"))).toBe(true);
  });
  it("forwards a Platform Admin's model catalog read to the runtime", async () => {
    const calls = runtime(() => Response.json({ sources: [], providers: [], models: [] }));
    const response = await app("viewer", undefined, true).request("/api/v1/model-catalog");
    expect(response.status).toBe(200);
    expect(calls.at(-1)!.url.pathname).toBe("/api/v1/model-catalog");
    expect(calls.at(-1)!.init.method).toBe("GET");
    expect(audits).toEqual([]);
  });
  it("requires a Platform-owned universe for administrative binding writes", async () => {
    const calls = runtime();
    const api = app("owner", undefined, true);
    mocks.access.mockResolvedValue(null);
    const response = await api.request(path("/deployment-provider-bindings/compute"), { method: "PUT", body: '{"enabled":true}' });
    expect(response.status).toBe(404);
    expect(calls).toHaveLength(1);
  });
  it.each([false, true])("reports live user Platform Admin authority (%s) in discovery", async platformAdmin => {
    runtime();
    const response = await app("owner", undefined, platformAdmin).request("/api/v1/connection");
    expect(response.status).toBe(200);
    expect(await response.json()).toMatchObject({ platform: { principal: { kind: "user", id: "alice", platformAdmin } } });
  });
  it("reports service user authority without implying deployment administration", async () => {
    const principal = { kind: "serviceUser", id: "pipeline", organizationId: "organization", platformAdmin: false, serviceUser: { id: "pipeline", name: "Pipeline" } } as Extract<AuthContext["principal"], { kind: "serviceUser" }>;
    const auth: AuthContext = { principal, actorId: "serviceUser:pipeline", credential: { kind: "serviceUserKey", id: "pipeline-key", restrictions: {} } };
    const calls = runtime();
    const api = app("owner", undefined, false, { auth, organizationRole: "admin" });
    const response = await api.request("/api/v1/connection");
    expect(response.status).toBe(200);
    expect(await response.json()).toMatchObject({ platform: { principal: { kind: "serviceUser", id: "pipeline", platformAdmin: false } } });
    expect((await api.request(path("/deployment-provider-bindings/compute"), { method: "PUT", body: '{"enabled":true}' })).status).toBe(403);
    expect(calls.every(call => call.url.pathname.endsWith("/connection"))).toBe(true);
  });
  it("does not expose the upstream credential name in Platform discovery", async () => {
    runtime(); const response = await app().request("/api/v1/connection");
    expect(await response.json()).toMatchObject({ runtime: "platform", caller: { single: false }, platform: { credential: { kind: "session", id: "session-alice" } } });
    expect(await (await app().request("/api/v1/connection")).text()).not.toContain("tokenName");
  });
});
