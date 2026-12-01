import { userSubject } from "../../test/subject-fixture.js";
import { universeActions, type UniverseRole } from "@lightspeed-ai/platform-shared";
import { decodeHttpRequest } from "../../../test/http-fixture.js";
import { Hono } from "hono";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ApiVariables, AppContext } from "../context.js";
import { gatewayRoutes } from "./gateway.js";

const access = vi.hoisted(() => ({ role: "contributor" }));
vi.mock("./universes.js", () => ({
  universeForRequest: vi.fn(async () => ({
    universe: { lightspeedUniverseId: "universe" },
    role: access.role,
    actions: universeActions([access.role as UniverseRole]), caller: { actorId: "user", actions: universeActions([access.role as UniverseRole]) },
  })),
}));
let requests: Array<{ method: string; params: unknown }>;
beforeEach(() => {
  access.role = "contributor";
  requests = [];
  vi.stubGlobal("fetch", vi.fn(async (_url: unknown, init: RequestInit) => {
    const request = decodeHttpRequest(_url as string | Request | URL, init);
    requests.push({ method: request.method, params: request.params });
    if (request.method !== "session/context/replace") {
      const session = { id: "session", lifecycleStatus: "open", activity: "idle", access: { visibility: "restricted", createdBy: { kind: "actor", id: "user" } } };
      return Response.json({ session });
    }
    return Response.json({ contextRevision: 7, results: [{ entryId: "item_3", status: "replaced" }] });
  }));
});
afterEach(() => vi.unstubAllGlobals());
async function replace(body: unknown) {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => {
    c.set("session", { user: { id: "user" } } as ApiVariables["session"]);
    c.set("auth", userSubject(c.get("session").user.id, c.get("session").user.role === "admin"));
    await next();
  });
  app.route("/", gatewayRoutes({ env: { lightspeedApiUrl: "https://engine.example/api/v1", lightspeedApiToken: "lsr_fixture" } } as AppContext));
  return app.request("/universe/sessions/session/context/replace", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
}

it("forwards a contributor's text replacements to the core API", async () => {
  const response = await replace({ entries: [{ entryId: "item_3", text: "[message removed by operator]" }] });
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({ contextRevision: 7, results: [{ entryId: "item_3", status: "replaced" }] });
  expect(requests).toContainEqual({
    method: "session/context/replace",
    params: { sessionId: "session", entries: [{ entryId: "item_3", item: { type: "text", text: "[message removed by operator]" } }] },
  });
});

it("refuses callers without controlSession before reaching the core API", async () => {
  access.role = "viewer";
  const response = await replace({ entries: [{ entryId: "item_3", text: "redacted" }] });
  expect(response.status).toBe(403);
  expect(requests).toEqual([]);
});

it("rejects malformed entry ids and empty text", async () => {
  for (const entries of [[], [{ entryId: "3", text: "x" }], [{ entryId: "item_3", text: "" }]]) {
    expect((await replace({ entries })).status).toBe(400);
  }
  expect(requests).toEqual([]);
});
