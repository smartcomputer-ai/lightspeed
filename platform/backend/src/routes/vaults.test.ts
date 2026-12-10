import { userSubject } from "../../test/subject-fixture.js";
import { universeActions, type UniverseRole } from "@lightspeed-ai/platform-shared";
import { decodeHttpRequest, problemResponse } from "../../../test/http-fixture.js";
import { Hono } from "hono";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ApiVariables, AppContext } from "../context.js";
import { gatewayRoutes } from "./gateway.js";
import { universeVaultRoutes, vaultAdminRoutes } from "./vaults.js";

const UNIVERSE = "00000000-0000-4000-8000-000000000001";
const VAULT = "00000000-0000-4000-8000-0000000000a1";

let universeRole: UniverseRole;
vi.mock("./universes.js", () => ({
  universeForRequest: vi.fn(async (_ctx: unknown, _c: unknown, id: string) => id === "missing" ? null : ({
    universe: { id: "platform-universe", lightspeedUniverseId: UNIVERSE },
    role: universeRole,
    actions: universeActions([universeRole]),
    caller: { actorId: "user", actions: universeActions([universeRole]), mintsRegistrationKeys: true },
  })),
}));

type Call = { method: string; params: Record<string, any> };
let calls: Call[];
let audits: Array<Record<string, any>>;
/// What the faked runtime holds in the shared vault, by id.
let providers: Map<string, { type: string }>;
let credentials: Map<string, Record<string, unknown>>;
/// A refusal the faked runtime answers `method` with.
let refusals: Map<string, { status: number; kind: string; detail: string }>;

const vault = (overrides: Record<string, unknown> = {}) => ({
  vaultId: VAULT, handle: "team", displayName: "Team", universes: 2, createdAtMs: 1, updatedAtMs: 1, ...overrides,
});
const provider = (providerId: string, type: string, vaultId = VAULT) => ({
  providerId, providerKind: type, config: { type }, hasSecret: type === "modelApiKey", bindable: false,
  status: "active", vault: vaultId, createdAtMs: 1, updatedAtMs: 1,
});
const credential = (credentialId: string, overrides: Record<string, unknown> = {}) => ({
  credentialId, providerId: "static", providerKind: "staticToken", status: "active", exposure: "brokered",
  hasSecret: true, vault: VAULT, ...overrides,
});
const universeVaults = [
  { vaultId: UNIVERSE, own: true, position: 0 },
  { vaultId: VAULT, own: false, position: 1, handle: "team", displayName: "Team" },
];

function runtime(method: string, params: Record<string, any>): unknown {
  switch (method) {
    case "deployment/vaults/list": return { vaults: [vault()] };
    case "deployment/vaults/create": return { created: params.handle !== "team", vault: vault({ handle: params.handle, displayName: params.displayName }) };
    case "deployment/vaults/read": return { vault: vault() };
    case "deployment/vaults/put": return { vault: vault({ handle: params.handle ?? "team", displayName: params.displayName ?? "Team" }) };
    case "vaults/list": return {
      vaults: [
        { ...universeVaults[0], credentials: [credential("own", { vault: UNIVERSE }), credential("gone", { vault: UNIVERSE, status: "revoked" })], providers: [provider("model:openai", "modelApiKey", UNIVERSE)] },
        { ...universeVaults[1], credentials: [credential("shared")], providers: [provider("model:anthropic", "modelApiKey"), provider("github-1", "githubApp")] },
      ],
    };
    case "providers/list": return params.vault === UNIVERSE
      ? { providers: [provider("model:openai", "modelApiKey", UNIVERSE)] }
      : { providers: [provider("model:openai", "modelApiKey"), provider("github-1", "githubApp")] };
    case "providers/read": {
      const stored = providers.get(params.providerId);
      return stored ? { provider: provider(params.providerId, stored.type) } : problemResponse({ status: 404, kind: "notFound", detail: "not found" });
    }
    case "providers/put": return { provider: { ...provider(params.providerId, params.config.type), bindable: params.bindable ?? false }, created: !providers.has(params.providerId) };
    case "providers/delete": return { provider: provider(params.providerId, "modelApiKey") };
    case "credentials/list": return params.vault === UNIVERSE
      ? { credentials: [credential("own", { vault: UNIVERSE })] }
      : { credentials: [credential("tracker", { audience: "https://tracker.example" })] };
    case "credentials/read": {
      const stored = credentials.get(params.credentialId);
      return stored ? { credential: credential(params.credentialId, stored) } : problemResponse({ status: 404, kind: "notFound", detail: "not found" });
    }
    case "credentials/create": return { credential: credential(params.credentialId ?? "cred_allocated", { exposure: params.exposure ?? "brokered", audience: params.audience }) };
    case "credentials/put": return { credential: credential(params.credentialId, { exposure: params.exposure ?? "brokered", audience: params.audience }), created: true };
    case "credentials/revoke": return { credential: credential(params.credentialId, { status: "revoked" }) };
    case "environments/credentials/bind": return { credential: { environmentId: params.environmentId, envName: params.envName, source: params.source } };
    default: throw new Error(`unexpected runtime call ${method}`);
  }
}

beforeEach(() => {
  calls = [];
  audits = [];
  providers = new Map();
  credentials = new Map();
  refusals = new Map();
  universeRole = "operator";
  vi.stubGlobal("fetch", vi.fn(async (url: unknown, init: RequestInit) => {
    const request = decodeHttpRequest(url as string | Request | URL, init);
    const params = (request.params ?? {}) as Record<string, any>;
    calls.push({ method: request.method, params });
    const refusal = refusals.get(request.method);
    if (refusal) return problemResponse(refusal);
    const result = runtime(request.method, params);
    return result instanceof Response ? result : Response.json(result);
  }));
});
afterEach(() => vi.unstubAllGlobals());

const ctx = {
  env: { lightspeedApiUrl: "https://engine.example/api/v1", lightspeedApiToken: "lsr_fixture" },
  db: { insert: () => ({ values: async (row: Record<string, any>) => { audits.push(row); } }) },
} as unknown as AppContext;

function request(method: string, path: string, body?: unknown, platformRole?: string) {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => {
    c.set("session", { user: { id: "user", role: platformRole } } as ApiVariables["session"]);
    c.set("auth", userSubject("user", platformRole === "admin"));
    await next();
  });
  app.route("/universes", gatewayRoutes(ctx));
  app.route("/universes", universeVaultRoutes(ctx));
  app.route("/admin", vaultAdminRoutes(ctx));
  return app.request(path, {
    method,
    headers: { "content-type": "application/json" },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
}
const admin = (method: string, path: string, body?: unknown) => request(method, `/admin${path}`, body, "admin");
const sent = (method: string) => calls.filter((call) => call.method === method).map((call) => call.params);

it("refuses every vault administration route to someone who is not a Platform Admin", async () => {
  for (const [method, path, body] of [
    ["GET", "/admin/vaults"],
    ["POST", "/admin/vaults", { handle: "new" }],
    ["GET", "/admin/vaults/team"],
    ["PUT", "/admin/vaults/team", { displayName: "Renamed" }],
    ["DELETE", "/admin/vaults/team"],
    ["GET", "/admin/vaults/team/providers"],
    ["PUT", "/admin/vaults/team/providers/openai", { secret: "sk" }],
    ["DELETE", "/admin/vaults/team/providers/model:openai"],
    ["GET", "/admin/vaults/team/github"],
    ["GET", "/admin/vaults/team/credentials"],
    ["POST", "/admin/vaults/team/credentials", { secret: "t", audience: "https://tracker.example" }],
    ["POST", "/admin/vaults/team/credentials/tracker/replace", { secret: "t" }],
    ["DELETE", "/admin/vaults/team/credentials/tracker"],
  ] as const) {
    const response = await request(method, path, body);
    expect(response.status, `${method} ${path}`).toBe(403);
  }
  expect(calls).toEqual([]);
  expect(audits).toEqual([]);
});

// Deleting a vault also removes its rules: vault-rules.integration.test.ts.
it("lists, creates and renames shared vaults", async () => {
  expect(await (await admin("GET", "/vaults")).json()).toEqual([vault()]);
  expect(await (await admin("GET", "/vaults/team")).json()).toEqual(vault());

  const created = await admin("POST", "/vaults", { handle: "research", displayName: "Research" });
  expect(created.status).toBe(201);
  expect(sent("deployment/vaults/create")).toEqual([{ handle: "research", displayName: "Research" }]);

  expect((await admin("PUT", "/vaults/team", { handle: "team-keys", displayName: "Team keys" })).status).toBe(200);
  expect(sent("deployment/vaults/put")).toEqual([{ vault: "team", handle: "team-keys", displayName: "Team keys" }]);
  expect(audits.map((audit) => [audit.action, audit.targetId, audit.actorId])).toEqual([
    ["vault.create", VAULT, "user"],
    ["vault.update", VAULT, "user"],
  ]);
});

it("refuses a new vault whose handle is taken or malformed", async () => {
  const taken = await admin("POST", "/vaults", { handle: "team" });
  expect(taken.status).toBe(409);
  expect(await taken.json()).toEqual({ error: "a vault with the handle team already exists" });
  expect((await admin("POST", "/vaults", { handle: "Not A Handle" })).status).toBe(400);
  expect(audits).toEqual([]);
});

it("lists a vault's model providers without its GitHub Apps", async () => {
  expect(await (await admin("GET", "/vaults/team/providers")).json()).toEqual([
    expect.objectContaining({ providerId: "openai", providerRowId: "model:openai", usableForModels: true, vault: VAULT }),
  ]);
});

it("adds a model provider with its key and whether environments may use it", async () => {
  const response = await admin("PUT", "/vaults/team/providers/openai", { secret: "sk-new", bindable: true });
  expect(response.status).toBe(201);
  expect(sent("providers/put")).toEqual([
    { vault: "team", providerId: "model:openai", config: { type: "modelApiKey" }, secret: "sk-new", bindable: true },
  ]);
  expect(audits).toEqual([expect.objectContaining({ action: "vault.provider.put", targetId: "model:openai" })]);
  expect(JSON.stringify(audits)).not.toContain("sk-new");
});

it("refuses to add a provider the vault already has, and replaces it when asked", async () => {
  providers.set("model:openai", { type: "modelApiKey" });
  const refused = await admin("PUT", "/vaults/team/providers/openai", { secret: "sk-new" });
  expect(refused.status).toBe(409);
  expect(sent("providers/put")).toEqual([]);

  const replaced = await admin("PUT", "/vaults/team/providers/openai", { secret: "sk-new", replace: true });
  expect(replaced.status).toBe(200);
  expect(sent("providers/put")).toHaveLength(1);
});

it("keeps a keyed compatible provider's key when its settings are saved without one", async () => {
  const endpoint = { baseUrl: "https://models.example/v1", apiKinds: ["openai:completions"] };
  providers.set("model:gateway", { type: "modelApiKey" });
  expect((await admin("PUT", "/vaults/team/providers/gateway", { endpoint, replace: true })).status).toBe(200);
  expect(sent("providers/put")[0]).toMatchObject({ providerId: "model:gateway", config: { type: "modelApiKey", endpoint } });
  expect(sent("providers/put")[0]).not.toHaveProperty("secret");

  providers.clear();
  calls = [];
  expect((await admin("PUT", "/vaults/team/providers/local", { endpoint })).status).toBe(201);
  expect(sent("providers/put")[0]).toMatchObject({ providerId: "model:local", config: { type: "modelEndpoint", endpoint } });
});

it("changes whether environments may use a provider's key without the key being sent again", async () => {
  providers.set("model:openai", { type: "modelApiKey" });
  expect((await admin("PUT", "/vaults/team/providers/openai", { replace: true, bindable: true })).status).toBe(200);
  expect(sent("providers/put")).toEqual([{ vault: "team", providerId: "model:openai", config: { type: "modelApiKey" }, bindable: true }]);
  // Adding a provider still needs its key or an endpoint.
  expect((await admin("PUT", "/vaults/team/providers/anthropic", { bindable: true })).status).toBe(400);
});

it("deletes a vault's model provider", async () => {
  expect((await admin("DELETE", "/vaults/team/providers/model:openai")).status).toBe(200);
  expect(sent("providers/delete")).toEqual([{ vault: "team", providerId: "model:openai" }]);
  expect(audits).toEqual([expect.objectContaining({ action: "vault.provider.delete", targetId: "model:openai" })]);
});

it("requires the allowed URL of a credential that stays inside Lightspeed", async () => {
  const refused = await admin("POST", "/vaults/team/credentials", { secret: "t" });
  expect(refused.status).toBe(400);
  expect(calls).toEqual([]);

  const brokered = await admin("POST", "/vaults/team/credentials", { secret: "t", displayName: "Tracker", audience: "https://tracker.example" });
  expect(brokered.status).toBe(201);
  const retrievable = await admin("POST", "/vaults/team/credentials", { secret: "t", exposure: "retrievable" });
  expect(retrievable.status).toBe(201);
  const created = sent("credentials/create");
  expect(created[0]).toEqual({ vault: VAULT, exposure: "brokered", audience: "https://tracker.example", displayName: "Tracker", secret: "t" });
  expect(created[1]).toEqual({ vault: VAULT, exposure: "retrievable", secret: "t" });
  expect(audits.map((audit) => audit.action)).toEqual(["vault.credential.create", "vault.credential.create"]);
  expect(JSON.stringify(audits)).not.toContain('"t"');
});

it("refuses a credential id the vault already uses instead of overwriting it", async () => {
  credentials.set("tracker", {});
  const response = await admin("POST", "/vaults/team/credentials", { credentialId: "tracker", secret: "t", audience: "https://tracker.example" });
  expect(response.status).toBe(409);
  expect(sent("credentials/create")).toEqual([]);

  // One created in between is refused by the runtime, with the same answer.
  credentials.clear();
  refusals.set("credentials/create", { status: 409, kind: "conflict", detail: "credential tracker already exists" });
  const raced = await admin("POST", "/vaults/team/credentials", { credentialId: "tracker", secret: "t", audience: "https://tracker.example" });
  expect(raced.status).toBe(409);
  expect(await raced.json()).toEqual({ error: expect.stringContaining("tracker") });
  expect(audits).toEqual([]);
});

it("replaces a credential's secret and keeps its settings", async () => {
  credentials.set("tracker", { displayName: "Tracker", audience: "https://tracker.example" });
  const response = await admin("POST", "/vaults/team/credentials/tracker/replace", { secret: "next" });
  expect(response.status).toBe(200);
  expect(sent("credentials/put")).toEqual([{
    vault: VAULT, credentialId: "tracker", providerId: "static", exposure: "brokered", secret: "next",
    displayName: "Tracker", audience: "https://tracker.example",
  }]);
});

it("lists and revokes a vault's credentials", async () => {
  expect(await (await admin("GET", "/vaults/team/credentials")).json()).toEqual([credential("tracker", { audience: "https://tracker.example" })]);
  expect((await admin("DELETE", "/vaults/team/credentials/tracker")).status).toBe(200);
  expect(sent("credentials/revoke")).toEqual([{ vault: VAULT, credentialId: "tracker" }]);
  expect(audits).toEqual([expect.objectContaining({ action: "vault.credential.revoke", targetId: "tracker" })]);
});

it("names a universe's vaults for anyone who can read it", async () => {
  universeRole = "viewer";
  const response = await request("GET", "/universes/u/vaults");
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({
    vaults: [
      { vaultId: UNIVERSE, own: true, position: 0, handle: null, displayName: null },
      { vaultId: VAULT, own: false, position: 1, handle: "team", displayName: "Team" },
    ],
  });
  expect(sent("vaults/list")).toEqual([{}]);
  expect((await request("GET", "/universes/missing/vaults")).status).toBe(404);
});

it("offers pickers the shared vaults' credentials unless only the universe's own are asked for", async () => {
  const all = await (await request("GET", "/universes/u/credentials")).json() as Array<{ credentialId: string }>;
  // Lookup order, own vault first, and only active credentials.
  expect(all.map((entry) => entry.credentialId)).toEqual(["own", "shared"]);
  const own = await (await request("GET", "/universes/u/credentials?scope=own")).json() as Array<{ credentialId: string }>;
  expect(own.map((entry) => entry.credentialId)).toEqual(["own"]);
  expect(sent("vaults/list")).toEqual([{}]);
  expect(sent("credentials/list")).toEqual([{ vault: UNIVERSE, status: "active" }]);
  expect((await request("GET", "/universes/u/credentials?scope=all")).status).toBe(400);
});

it("lists what shared vaults hold apart from the universe's own inventory", async () => {
  const inventory = await (await request("GET", "/universes/u/secrets")).json() as Record<string, any>;
  expect(inventory.providers.map((entry: { providerRowId: string }) => entry.providerRowId)).toEqual(["model:openai"]);
  expect(inventory.credentials.map((entry: { credentialId: string }) => entry.credentialId)).toEqual(["own", "gone"]);
  expect(inventory.shared.providers).toEqual([expect.objectContaining({ providerId: "anthropic", providerRowId: "model:anthropic", vault: VAULT })]);
  expect(inventory.shared.credentials).toEqual([expect.objectContaining({ credentialId: "shared", vault: VAULT })]);
});

it("binds an environment variable to a credential or provider key in a named vault", async () => {
  for (const source of [
    { type: "credential", credentialId: "shared", vault: VAULT },
    { type: "providerKey", providerId: "model:anthropic", vault: VAULT },
    { type: "credential", credentialId: "own" },
  ]) {
    expect((await request("POST", "/universes/u/environments/box/credentials", { envName: "TOKEN", source })).status).toBe(201);
  }
  expect(sent("environments/credentials/bind").map((params) => params.source)).toEqual([
    { type: "credential", credentialId: "shared", vault: VAULT },
    { type: "providerKey", providerId: "model:anthropic", vault: VAULT },
    { type: "credential", credentialId: "own" },
  ]);
});
