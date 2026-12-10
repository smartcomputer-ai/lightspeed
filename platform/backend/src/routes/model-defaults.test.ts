import { userSubject } from "../../test/subject-fixture.js";
import { universeActions, type UniverseRole } from "@lightspeed-ai/platform-shared";
import { decodeHttpRequest, problemResponse } from "../../../test/http-fixture.js";
import { Hono } from "hono";
import { unmanagedDb } from "../../test/unmanaged-db.js";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ModelDefaults } from "@lightspeed-ai/sdk";
import type { ApiVariables, AppContext } from "../context.js";
import { withApiErrors } from "../http.js";
import { gatewayRoutes } from "./gateway.js";
import { LightspeedApiError } from "@lightspeed-ai/sdk";

const auth = vi.hoisted(() => ({ role: "operator" }));
vi.mock("./universes.js", () => ({ universeForRequest: vi.fn(async (_ctx, _c, id: string) => ({
  universe: { lightspeedUniverseId: id },
  handle: "test", role: auth.role, actions: universeActions([auth.role as UniverseRole]), caller: { actorId: "member", actions: universeActions([auth.role as UniverseRole]) },
})) }));
beforeEach(() => { auth.role = "operator"; });
afterEach(() => vi.unstubAllGlobals());

function fixture() {
  const requests: { method: string; params: Record<string, unknown> }[] = [];
  let defaults: ModelDefaults = { revision: 2, agentRun: null, speechToText: null };
  const fetch = vi.fn(async (_url: unknown, init: RequestInit) => {
    const request = decodeHttpRequest(_url as string | Request | URL, init);
    requests.push({ method: request.method, params: request.params });
    if (request.method === "models/defaults/put") {
      if (request.params.expectedRevision !== defaults.revision) return problemResponse({ type: "about:blank", title: "defaults changed", detail: "defaults changed", status: 409, kind: "conflict" });
      defaults = { ...defaults, [request.params.slot]: request.params.model, revision: defaults.revision + 1 };
    }
    return Response.json({ defaults });
  });
  vi.stubGlobal("fetch", fetch);
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => { c.set("session", { user: { id: "member" } } as ApiVariables["session"]); c.set("auth", userSubject(c.get("session").user.id, c.get("session").user.role === "admin")); await next(); });
  app.route("/", gatewayRoutes({ db: unmanagedDb, env: { lightspeedApiUrl: "https://engine.example/api/v1", lightspeedApiToken: "lsr_fixture" } } as AppContext));
  const call = (method = "GET", body?: unknown) => app.request("/universe/models/defaults", {
    method, headers: { "content-type": "application/json" }, ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
  return { app, call, requests, fetch };
}

it("reads and writes defaults through the member-scoped runtime client", async () => {
  const f = fixture();
  expect(await (await f.call()).json()).toMatchObject({ revision: 2, agentRun: null });
  const model = { providerId: "private", apiKind: "openai:completions", model: "unlisted" };
  expect(await (await f.call("PUT", { slot: "agentRun", model, expectedRevision: 2 })).json()).toMatchObject({ revision: 3, agentRun: model });
  expect((await f.call("PUT", { slot: "agentRun", model: null, expectedRevision: 2 })).status).toBe(409);
  expect(await (await f.call("PUT", { slot: "agentRun", model: null, expectedRevision: 3 })).json()).toMatchObject({ revision: 4, agentRun: null });
  expect(f.requests.map((request) => request.method)).toEqual(["models/defaults/read", "models/defaults/put", "models/defaults/put", "models/defaults/put"]);
});

it("tells web clients which model the catalog refused, and why", async () => {
  const app = new Hono();
  const modelRefusal = { providerId: "openai", apiKind: "openai:responses", model: "gpt-4o", cause: "denied" as const, reason: "retired here" };
  app.get("/", (c) => withApiErrors(c, async () => { throw new LightspeedApiError({ type: "about:blank", title: "not allowed", detail: "gpt-4o is not allowed", status: 422, kind: "modelNotAllowed", modelRefusal }); }));
  const response = await app.request("/");
  expect(response.status).toBe(400);
  expect(await response.json()).toEqual({ error: "gpt-4o is not allowed", kind: "modelNotAllowed", modelRefusal });
});

it("tells web clients an attachment is one the model cannot read", async () => {
  const app = new Hono();
  app.get("/", (c) => withApiErrors(c, async () => { throw new LightspeedApiError({ type: "about:blank", title: "unsupported", detail: "deepseek-v4-pro cannot read images", status: 422, kind: "inputTypeUnsupported" }); }));
  const response = await app.request("/");
  expect(response.status).toBe(400);
  expect(await response.json()).toEqual({ error: "deepseek-v4-pro cannot read images", kind: "inputTypeUnsupported" });
});

it.each(["viewer", "contributor"])("allows %s to inspect but not configure defaults", async (role) => {
  auth.role = role;
  const f = fixture();
  expect((await f.call()).status).toBe(200);
  expect((await f.call("PUT", { slot: "agentRun", model: null, expectedRevision: 2 })).status).toBe(403);
  expect(f.fetch).toHaveBeenCalledTimes(1);
});

it.each([
  { slot: "agentRun", expectedRevision: 2 },
  { slot: "agentRun", model: null },
  { slot: "agentRun", model: { providerId: "openai", apiKind: "openai:audio-transcriptions", model: "speech" }, expectedRevision: 2 },
])("rejects incomplete or incompatible writes before sending them upstream", async (body) => {
  const f = fixture();
  expect((await f.call("PUT", body)).status).toBe(400);
  expect(f.fetch).not.toHaveBeenCalled();
});

it("tells web clients a held request is pending and which id to retry with", async () => {
  const app = new Hono();
  app.get("/", (c) => withApiErrors(c, async () => { throw new LightspeedApiError({ type: "about:blank", title: "still held", detail: "still held", status: 409, kind: "operationPending", submissionId: "submission" }); }));
  const response = await app.request("/");
  expect(response.status).toBe(409);
  expect(await response.json()).toMatchObject({ kind: "operationPending", submissionId: "submission" });
});

it("passes catalog facts through the models route untouched", async () => {
  const listing = {
    models: [{
      providerId: "openai", apiKind: "openai:responses", model: "gpt-6-sol", displayName: "gpt-6-sol", source: "provider", fetchedAtMs: 1,
      capabilities: { maxInputTokens: 922_000, reasoningEfforts: ["low", "high"] },
      inputTypes: ["text", "image", "pdf"], tools: true, releasedAt: "2026-06-01", pricing: { input: "2", output: "10" },
      defaults: { reasoningEffort: "medium" }, factSources: ["builtIn", "provider"],
    }],
    providers: [],
    apiKinds: [{ apiKind: "openai:responses", reasoningEfforts: ["none", "low", "medium", "high"] }],
  };
  const requests: Record<string, unknown>[] = [];
  vi.stubGlobal("fetch", vi.fn(async (url: unknown, init: RequestInit) => {
    requests.push(decodeHttpRequest(url as string | Request | URL, init).params);
    return Response.json(listing);
  }));
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => { c.set("session", { user: { id: "member" } } as ApiVariables["session"]); c.set("auth", userSubject("member", false)); await next(); });
  app.route("/", gatewayRoutes({ db: unmanagedDb, env: { lightspeedApiUrl: "https://engine.example/api/v1", lightspeedApiToken: "lsr_fixture" } } as AppContext));
  expect(await (await app.request("/universe/models")).json()).toEqual(listing);
  expect(requests).toEqual([{ selectableOnly: true }]);
});
