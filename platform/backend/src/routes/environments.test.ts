import { userSubject } from "../../test/subject-fixture.js";
import { universeActions, type UniverseRole } from "@lightspeed-ai/platform-shared";
import { decodeHttpRequest, problemResponse } from "../../../test/http-fixture.js";
import { Hono } from "hono";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ApiVariables, AppContext } from "../context.js";
import { environmentDeploymentRoutes } from "./environment-deployment.js";
import { modelCatalogAdminRoutes } from "./model-catalog.js";
import { gatewayRoutes } from "./gateway.js";
import { universeForRequest } from "./universes.js";

vi.mock("./universes.js", () => ({
  universeForRequest: vi.fn(async () => ({
    universe: { lightspeedUniverseId: "universe" },
    role: "operator",
    actions: universeActions(["operator" as UniverseRole]), caller: { actorId: "user", actions: universeActions(["operator" as UniverseRole]), mintsRegistrationKeys: true },
  })),
}));

type Call = { method: string; params: Record<string, unknown> };
let calls: Call[];
/// Providers whose `environments/templates/list` call the engine refuses.
let failingProviders: Set<string>;
/// Registration keys the engine already holds, by id; a create that chooses
/// one of these ids is a conflict.
let heldRegistrationKeys: Map<string, "active" | "revoked">;

function template(providerId: string) {
  return { providerId, templateId: `${providerId}-small`, displayName: `${providerId} small` };
}

function engineResult(method: string, params: Record<string, unknown>): unknown {
  switch (method) {
    case "environments/providers/list":
      return {
        providers: [
          { providerId: "alpha", availableToAllUniverses: true },
          { providerId: "beta", availableToAllUniverses: false },
        ],
      };
    case "environments/templates/list":
      return { templates: [template(String(params.providerId))] };
    case "environments/list":
      return { environments: [{ environmentId: "env_1" }], nextAfter: "env_1" };
    case "environments/agents/list":
      return { agents: [{ agentId: "codex", displayName: "Codex", driver: "acp" }] };
    case "environments/update":
      return { environment: { environmentId: params.environmentId } };
    case "environments/registered/put":
      return { environment: { environmentId: params.environmentId }, created: params.environmentId !== "declared" };
    case "environments/registered/release":
      return { environment: { environmentId: params.environmentId }, released: true };
    case "environments/registration-keys/create":
      return { registrationKey: { registrationKeyId: params.registrationKeyId ?? "rk_new" }, secret: "lsr_secret" };
    case "environments/registration-keys/read":
      return { registrationKey: { registrationKeyId: params.registrationKeyId, status: heldRegistrationKeys.get(String(params.registrationKeyId)) } };
    case "environments/registration-keys/update":
      return { registrationKey: { registrationKeyId: params.registrationKeyId } };
    case "environments/registration-keys/rotate":
      return { registrationKey: { registrationKeyId: params.registrationKeyId }, secret: "lsr_secret" };
    case "deployment/environment-providers/put":
      return { provider: { providerId: params.providerId } };
    case "deployment/environment-providers/bindings/put":
    case "deployment/environment-providers/bindings/delete":
      return { binding: { providerId: params.providerId, createdAtMs: 1, updatedAtMs: 1 } };
    default:
      throw new Error(`unexpected engine call ${method}`);
  }
}

beforeEach(() => {
  calls = [];
  failingProviders = new Set();
  heldRegistrationKeys = new Map();
  vi.stubGlobal("fetch", vi.fn(async (_url: unknown, init: RequestInit) => {
    const request = decodeHttpRequest(_url as string | Request | URL, init);
    const params = (request.params ?? {}) as Record<string, unknown>;
    calls.push({ method: request.method, params });
    if (request.method === "environments/templates/list" && failingProviders.has(String(params.providerId))) {
      return problemResponse({ type: "about:blank", title: "provider unreachable", detail: "provider unreachable", status: 500, kind: "internal" });
    }
    if (request.method === "environments/registration-keys/create" && heldRegistrationKeys.has(String(params.registrationKeyId))) {
      return problemResponse({ type: "about:blank", title: "environment registry environment_registration_key already exists", detail: "environment registry environment_registration_key already exists", status: 500, kind: "conflict" });
    }
    return Response.json(engineResult(request.method, params));
  }));
});
afterEach(() => vi.unstubAllGlobals());

const ctx = {
  env: { lightspeedApiUrl: "https://engine.example/api/v1", lightspeedApiToken: "lsr_fixture" },
} as unknown as AppContext;

function app(platformRole?: string) {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => {
    c.set("session", { user: { id: "user", role: platformRole } } as ApiVariables["session"]);
    c.set("auth", userSubject(c.get("session").user.id, c.get("session").user.role === "admin"));
    await next();
  });
  app.route("/universes", gatewayRoutes(ctx));
  app.route("/admin", environmentDeploymentRoutes(ctx));
  app.route("/admin", modelCatalogAdminRoutes(ctx));
  return app;
}

function request(method: string, path: string, body?: unknown, platformRole?: string) {
  return app(platformRole).request(path, {
    method,
    headers: { "content-type": "application/json" },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
}

const callsOf = (method: string) => calls.filter((call) => call.method === method);

it("returns the selected environment's live agent catalog", async () => {
  const response = await request("GET", "/universes/u/environments/devbox/agents");
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({ agents: [{ agentId: "codex", displayName: "Codex", driver: "acp" }] });
  expect(callsOf("environments/agents/list")[0]?.params).toEqual({ environmentId: "devbox" });
});

it("lists templates per available provider and drops a provider that fails", async () => {
  failingProviders.add("beta");
  const response = await request("GET", "/universes/u/environment-templates");
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual([template("alpha")]);
  expect(callsOf("environments/templates/list").map((call) => call.params)).toEqual([
    { providerId: "alpha" },
    { providerId: "beta" },
  ]);
});

it("lists one provider's templates directly when asked", async () => {
  const response = await request("GET", "/universes/u/environment-templates?providerId=gamma");
  expect(await response.json()).toEqual([template("gamma")]);
  expect(callsOf("environments/providers/list")).toEqual([]);
});

it("maps the environment list query onto one environments/list page", async () => {
  const response = await request(
    "GET",
    "/universes/u/environments?includeClosed=true&limit=50&after=env_0&state=open&providerId=alpha",
  );
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({ environments: [{ environmentId: "env_1" }], nextAfter: "env_1" });
  expect(callsOf("environments/list")).toEqual([{
    method: "environments/list",
    params: { includeClosed: true, limit: 50, after: "env_0", state: "open", providerId: "alpha" },
  }]);
});

it("leaves includeClosed unset unless it is true", async () => {
  await request("GET", "/universes/u/environments?includeClosed=false");
  expect(callsOf("environments/list")[0]?.params).toEqual({});
});

it.each([
  ["limit=0"],
  ["limit=501"],
  ["limit=two"],
  ["state=asleep"],
  ["includeClosed=yes"],
])("rejects the list query %s before calling the engine", async (query) => {
  const response = await request("GET", `/universes/u/environments?${query}`);
  expect(response.status).toBe(400);
  expect(callsOf("environments/list")).toEqual([]);
});

it("clears an environment's display name when the update sends null", async () => {
  const response = await request("PATCH", "/universes/u/environments/env_1", { displayName: null });
  expect(response.status).toBe(200);
  expect(callsOf("environments/update")).toEqual([{
    method: "environments/update",
    params: { environmentId: "env_1", metadata: {} },
  }]);
});

it("replaces an environment's display name and metadata", async () => {
  await request("PATCH", "/universes/u/environments/env_1", { displayName: "build box", metadata: { team: "ci" } });
  expect(callsOf("environments/update")[0]?.params).toEqual({
    environmentId: "env_1",
    displayName: "build box",
    metadata: { team: "ci" },
  });
});

it("passes a registration key update through as the complete policy", async () => {
  const response = await request("PUT", "/universes/u/environment-registration-keys/rk_1", {
    displayName: "CI runners",
    maxActiveEnvironments: 4,
    offlineCloseAfterMs: 600_000,
  });
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({ registrationKeyId: "rk_1" });
  expect(callsOf("environments/registration-keys/update")[0]?.params).toEqual({
    registrationKeyId: "rk_1",
    displayName: "CI runners",
    maxActiveEnvironments: 4,
    offlineCloseAfterMs: 600_000,
  });
});

it("carries declaredOnly through a registration key create and update", async () => {
  const created = await request("POST", "/universes/u/environment-registration-keys", {
    identityMode: "persistent",
    displayName: "Build machines",
    declaredOnly: true,
  });
  expect(created.status).toBe(201);
  expect(callsOf("environments/registration-keys/create")[0]?.params).toEqual({
    identityMode: "persistent",
    displayName: "Build machines",
    declaredOnly: true,
  });
  await request("PUT", "/universes/u/environment-registration-keys/rk_1", {
    displayName: "Build machines",
    declaredOnly: true,
  });
  expect(callsOf("environments/registration-keys/update")[0]?.params).toEqual({
    registrationKeyId: "rk_1",
    displayName: "Build machines",
    declaredOnly: true,
  });
});

it("declares a registered environment and answers 201 only when it is new", async () => {
  const body = { registrationKeyId: "rk_1", name: " build-01 ", displayName: "Build 01" };
  const first = await request("POST", "/universes/u/environments/registered", { environmentId: "build-01", ...body });
  expect(first.status).toBe(201);
  expect(await first.json()).toEqual({ environmentId: "build-01" });
  expect(callsOf("environments/registered/put")[0]?.params).toEqual({
    environmentId: "build-01",
    registrationKeyId: "rk_1",
    name: "build-01",
    displayName: "Build 01",
  });
  const again = await request("POST", "/universes/u/environments/registered", { environmentId: "declared", ...body });
  expect(again.status).toBe(200);
});

it.each([
  [{ registrationKeyId: "rk_1", name: "build-01" }],
  [{ environmentId: "build-01", name: "build-01" }],
  [{ environmentId: "build-01", registrationKeyId: "rk_1", name: " " }],
])("rejects an incomplete declaration before calling the engine", async (body) => {
  const response = await request("POST", "/universes/u/environments/registered", body);
  expect(response.status).toBe(400);
  expect(callsOf("environments/registered/put")).toEqual([]);
});

it("releases a declared environment's daemon", async () => {
  const response = await request("POST", "/universes/u/environments/build-01/release");
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({ environmentId: "build-01" });
  expect(callsOf("environments/registered/release")[0]?.params).toEqual({ environmentId: "build-01" });
});

it.each([
  ["POST", "/universes/u/environments/registered", { environmentId: "build-01", registrationKeyId: "rk_1", name: "build-01" }],
  ["POST", "/universes/u/environments/build-01/release", undefined],
  ["POST", "/universes/u/environment-registration-keys", { identityMode: "persistent", displayName: "CI runners", registrationKeyId: "ci" }],
] as const)("keeps %s %s with operators", async (method, path, body) => {
  const access = (await universeForRequest(ctx, undefined as never, "u"))!;
  vi.mocked(universeForRequest).mockResolvedValueOnce({
    ...access,
    role: "contributor",
    actions: universeActions(["contributor"]),
    caller: { ...access.caller, actions: universeActions(["contributor"]) },
  });
  const response = await request(method, path, body);
  expect(response.status).toBe(403);
  expect(calls).toEqual([]);
});

it("mints a registration key under the id its creator chose", async () => {
  const created = await request("POST", "/universes/u/environment-registration-keys", {
    identityMode: "ephemeral", displayName: "Sandboxes", registrationKeyId: " sandboxes ",
  });
  expect(created.status).toBe(201);
  expect(await created.json()).toMatchObject({ registrationKey: { registrationKeyId: "sandboxes" } });
  expect(calls.map((call) => call.params)).toEqual([
    { identityMode: "ephemeral", displayName: "Sandboxes", registrationKeyId: "sandboxes" },
  ]);
  const overlong = await request("POST", "/universes/u/environment-registration-keys", {
    identityMode: "ephemeral", displayName: "Sandboxes", registrationKeyId: "k".repeat(129),
  });
  expect(overlong.status).toBe(400);
  expect(calls).toHaveLength(1);
});

it.each([
  ["active", 'key ID "ci" is already in use; leave it blank to generate a new ID or choose another'],
  ["revoked", 'key ID "ci" belongs to a revoked key and cannot be reused; leave it blank to generate a new ID or choose another'],
] as const)("refuses a chosen registration key id held by an %s key", async (status, message) => {
  heldRegistrationKeys.set("ci", status);
  const response = await request("POST", "/universes/u/environment-registration-keys", {
    identityMode: "persistent", displayName: "CI runners", registrationKeyId: "ci",
  });
  expect(response.status).toBe(409);
  expect(await response.json()).toEqual({ error: message });
  expect(calls.map((call) => call.method)).toEqual([
    "environments/registration-keys/create", "environments/registration-keys/read",
  ]);
  expect(calls[1]!.params).toEqual({ registrationKeyId: "ci" });
});

it("never takes a registration key's id from an update", async () => {
  await request("PUT", "/universes/u/environment-registration-keys/rk_1", { displayName: "CI runners", registrationKeyId: "other" });
  expect(callsOf("environments/registration-keys/update")[0]?.params).toEqual({ registrationKeyId: "rk_1", displayName: "CI runners" });
});

it("rejects a registration key update without a name", async () => {
  const response = await request("PUT", "/universes/u/environment-registration-keys/rk_1", {});
  expect(response.status).toBe(400);
  expect(callsOf("environments/registration-keys/update")).toEqual([]);
});

it("returns a rotated registration key's secret", async () => {
  const response = await request("POST", "/universes/u/environment-registration-keys/rk_1/rotate");
  expect(response.status).toBe(200);
  expect(await response.json()).toMatchObject({ secret: "lsr_secret" });
  expect(callsOf("environments/registration-keys/rotate")[0]?.params).toEqual({ registrationKeyId: "rk_1" });
});

it("puts and deletes a universe binding by provider id", async () => {
  expect((await request("PUT", "/admin/universes/u1/environment-provider-bindings/alpha", { enabled: false }, "admin")).status).toBe(400);
  const put = await request("PUT", "/admin/universes/u1/environment-provider-bindings/alpha", {}, "admin");
  expect(put.status).toBe(200);
  const deleted = await request("DELETE", "/admin/universes/u1/environment-provider-bindings/alpha", undefined, "admin");
  expect(deleted.status).toBe(200);
  expect(callsOf("deployment/environment-providers/bindings/put")[0]?.params).toEqual({
    universe: "u1",
    providerId: "alpha",
  });
  expect(callsOf("deployment/environment-providers/bindings/delete")[0]?.params).toEqual({
    universe: "u1",
    providerId: "alpha",
  });
});

it("puts a provider without a credential", async () => {
  const response = await request("PUT", "/admin/environment-providers/alpha", {
    controllerEndpoint: "unix:///run/incus-controller.sock",
    dataRouteBase: "wss://incus.example/routes",
  }, "admin");
  expect(response.status).toBe(200);
  expect(callsOf("deployment/environment-providers/put")[0]?.params).toEqual({
    providerId: "alpha",
    controllerEndpoint: "unix:///run/incus-controller.sock",
    dataRouteBase: "wss://incus.example/routes",
  });
});

it("rejects a provider put with both a credential and clearCredential", async () => {
  const response = await request("PUT", "/admin/environment-providers/alpha", {
    controllerEndpoint: "wss://incus.example/controller",
    credential: "secret",
    clearCredential: true,
  }, "admin");
  expect(response.status).toBe(400);
  expect(callsOf("deployment/environment-providers/put")).toEqual([]);
});

it("keeps the deployment routes for platform admins", async () => {
  const response = await request("PUT", "/admin/universes/u1/environment-provider-bindings/alpha", {});
  expect(response.status).toBe(403);
  expect((await request("GET", "/admin/model-catalog")).status).toBe(403);
  expect(calls).toEqual([]);
});
