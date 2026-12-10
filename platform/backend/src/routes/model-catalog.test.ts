import { userSubject } from "../../test/subject-fixture.js";
import { decodeHttpRequest, problemResponse } from "../../../test/http-fixture.js";
import { Hono } from "hono";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ApiVariables, AppContext } from "../context.js";
import { modelCatalogAdminRoutes } from "./model-catalog.js";

type Call = { method: string; params: Record<string, unknown> };
let calls: Call[];
let refusal: { status: number; kind: string; detail: string } | null;

const catalog = {
  sources: [
    { name: "builtin/models-dev.yaml", kind: "builtIn", revision: "5294945" },
    { name: "builtin/lightspeed.yaml", kind: "builtIn" },
    { name: "/etc/lightspeed/catalog/site.yaml", kind: "deployment" },
  ],
  providers: [
    { providerId: "litellm", deny: { patterns: ["*-preview"], source: "/etc/lightspeed/catalog/site.yaml" } },
  ],
  models: [
    {
      key: "gpt-5.5",
      limits: { output: 64000 },
      reasoningEfforts: ["none", "low", "medium", "high", "xhigh"],
      fieldSources: { "limits.output": "/etc/lightspeed/catalog/site.yaml", reasoningEfforts: "builtin/lightspeed.yaml" },
    },
  ],
};

beforeEach(() => {
  calls = [];
  refusal = null;
  vi.stubGlobal("fetch", vi.fn(async (url: unknown, init: RequestInit) => {
    const request = decodeHttpRequest(url as string | Request | URL, init);
    calls.push({ method: request.method, params: (request.params ?? {}) as Record<string, unknown> });
    if (refusal) return problemResponse(refusal);
    if (request.method === "deployment/model-catalog/read") return Response.json(catalog);
    throw new Error(`unexpected runtime call ${request.method}`);
  }));
});
afterEach(() => vi.unstubAllGlobals());

const ctx = {
  env: { lightspeedApiUrl: "https://engine.example/api/v1", lightspeedApiToken: "lsr_fixture" },
} as unknown as AppContext;

function request(path: string, platformRole?: string) {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => {
    c.set("session", { user: { id: "user", role: platformRole } } as ApiVariables["session"]);
    c.set("auth", userSubject("user", platformRole === "admin"));
    await next();
  });
  app.route("/admin", modelCatalogAdminRoutes(ctx));
  return app.request(path);
}

it("refuses the model catalog to someone who is not a Platform Admin", async () => {
  for (const role of [undefined, "user"]) {
    const response = await request("/admin/model-catalog", role);
    expect(response.status, String(role)).toBe(403);
    expect(await response.json()).toEqual({ error: "deployment permission required: configureDeployment" });
  }
  expect(calls).toEqual([]);
});

it("returns the runtime's merged model catalog to a Platform Admin", async () => {
  const response = await request("/admin/model-catalog", "admin");
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual(catalog);
  expect(calls).toEqual([{ method: "deployment/model-catalog/read", params: {} }]);
});

it("reports a runtime failure without a catalog", async () => {
  refusal = { status: 500, kind: "internal", detail: "the model catalog is unavailable" };
  const response = await request("/admin/model-catalog", "admin");
  expect(response.ok).toBe(false);
});
