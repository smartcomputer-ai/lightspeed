import { userSubject } from "../../test/subject-fixture.js";
import { universeActions } from "@lightspeed-ai/platform-shared";
import { decodeHttpRequest, problemResponse } from "../../../test/http-fixture.js";
import { Hono } from "hono";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ApiVariables, AppContext } from "../context.js";
import { gatewayRoutes } from "./gateway.js";

vi.mock("./universes.js", () => ({
  universeForRequest: vi.fn(async () => ({
    universe: { lightspeedUniverseId: "universe" },
    role: "operator",
    actions: universeActions(["operator"]),
    caller: { actorId: "user", actions: universeActions(["operator"]) },
  })),
}));

const endpoint = { baseUrl: "https://models.example/v1", headers: {}, apiKinds: ["openai:completions"] };
let stored: { config: { type: string } } | null;
let requests: Array<{ method: string; params: Record<string, unknown> }>;

beforeEach(() => {
  stored = null;
  requests = [];
  vi.stubGlobal("fetch", vi.fn(async (url: unknown, init: RequestInit) => {
    const request = decodeHttpRequest(url as string | Request | URL, init);
    requests.push({ method: request.method, params: request.params });
    if (request.method === "credentials/providers/read") {
      return stored
        ? Response.json({ provider: provider(stored.config.type) })
        : problemResponse({ type: "about:blank", title: "not found", detail: "not found", status: 404, kind: "notFound" });
    }
    return Response.json({ provider: provider(String((request.params.config as { type: string }).type)), created: false, credentialReplaced: false });
  }));
});
afterEach(() => vi.unstubAllGlobals());

function provider(type: string) {
  return {
    providerId: "model:gateway", providerKind: "modelApiKey", config: { type, endpoint }, hasCredential: type === "modelApiKey",
    status: "active", createdAtMs: 1, updatedAtMs: 1,
  };
}

async function save(body: Record<string, unknown>) {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => {
    c.set("session", { user: { id: "user" } } as ApiVariables["session"]);
    c.set("auth", userSubject("user"));
    await next();
  });
  app.route("/", gatewayRoutes({ env: { lightspeedApiUrl: "https://engine.example/api/v1", lightspeedApiToken: "lsr_fixture" } } as AppContext));
  return app.request("/universe/integrations/model-keys", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ provider: "gateway", endpoint, replace: true, ...body }),
  });
}
const put = () => requests.find((request) => request.method === "credentials/providers/put")?.params;

it("keeps a keyed provider's key when its settings are saved without one", async () => {
  stored = { config: { type: "modelApiKey" } };
  expect((await save({ displayName: "Gateway" })).status).toBe(200);
  expect(put()).toMatchObject({ providerId: "model:gateway", config: { type: "modelApiKey", endpoint } });
  expect(put()).not.toHaveProperty("credential");
});

it("declares an endpoint that needs no key when nothing authenticates with one", async () => {
  expect((await save({})).status).toBe(200);
  expect(put()).toMatchObject({ config: { type: "modelEndpoint", endpoint } });
  stored = { config: { type: "modelEndpoint" } };
  requests = [];
  await save({});
  expect(put()).toMatchObject({ config: { type: "modelEndpoint" } });
});

it("sends a key that is given, without reading the provider first", async () => {
  await save({ credential: "sk-new" });
  expect(put()).toMatchObject({ config: { type: "modelApiKey" }, credential: "sk-new" });
  expect(requests.map((request) => request.method)).toEqual(["credentials/providers/put"]);
});
