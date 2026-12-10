import { userSubject } from "../../test/subject-fixture.js";
import { universeActions, type UniverseRole } from "@lightspeed-ai/platform-shared";
import { decodeHttpRequest } from "../../../test/http-fixture.js";
import { Hono } from "hono";
import { unmanagedDb } from "../../test/unmanaged-db.js";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ApiVariables, AppContext } from "../context.js";
import { gatewayRoutes } from "./gateway.js";

vi.mock("./universes.js", () => ({
  universeForRequest: vi.fn(async () => ({
    universe: { lightspeedUniverseId: "universe" },
    role: "owner",
    actions: universeActions(["owner" as UniverseRole]), caller: { actorId: "user", actions: universeActions(["owner" as UniverseRole]) },
  })),
}));

/// Every request the routes send to the runtime, answered with one record
/// that serves as both a credential and a binding.
let requests: Array<{ method: string; params: Record<string, unknown> }>;
beforeEach(() => {
  requests = [];
  vi.stubGlobal("fetch", vi.fn(async (_url: unknown, init: RequestInit) => {
    const request = decodeHttpRequest(_url as string | Request | URL, init);
    requests.push({ method: request.method, params: request.params });
    const result = {
      credential: { credentialId: "cred_new", status: "active", environmentId: "build-box", envName: request.params?.envName },
    };
    return Response.json(result);
  }));
});
afterEach(() => vi.unstubAllGlobals());

function post(path: string, body: unknown) {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => {
    c.set("session", { user: { id: "user" } } as ApiVariables["session"]);
    c.set("auth", userSubject(c.get("session").user.id, c.get("session").user.role === "admin"));
    await next();
  });
  app.route("/", gatewayRoutes({ db: unmanagedDb, env: { lightspeedApiUrl: "https://engine.example/api/v1", lightspeedApiToken: "lsr_fixture" } } as AppContext));
  return app.request(`/universe${path}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
}

function sent(method: string) {
  return requests.filter((request) => request.method === method).map((request) => request.params);
}

// These credentials exist to be handed to the processes of a machine, which
// the runtime allows only for a retrievable credential.
it("creates an environment secret as a retrievable credential", async () => {
  const response = await post("/secrets/environment", { displayName: "Deploy key", secret: "v" });
  expect(response.status).toBe(201);
  expect(sent("credentials/create")).toEqual([expect.objectContaining({ vault: "universe", exposure: "retrievable" })]);
});

it("leaves a pasted token brokered unless it is created retrievable", async () => {
  expect((await post("/secrets/credentials", { secret: "t" })).status).toBe(201);
  expect((await post("/secrets/credentials", { secret: "t", exposure: "retrievable" })).status).toBe(201);
  expect(sent("credentials/create").map((params) => [params.vault, params.exposure])).toEqual([["universe", "brokered"], ["universe", "retrievable"]]);
});

it("binds a credential or a provider key, and nothing that names a stored secret", async () => {
  for (const source of [
    { type: "credential", credentialId: "cred_new" },
    { type: "providerKey", providerId: "model:openai" },
  ]) {
    const response = await post("/environments/build-box/credentials", { envName: "TOKEN", source });
    expect(response.status).toBe(201);
  }
  expect(sent("environments/credentials/bind").map((params) => params.source)).toEqual([
    { type: "credential", credentialId: "cred_new" },
    { type: "providerKey", providerId: "model:openai" },
  ]);

  requests = [];
  const refused = await post("/environments/build-box/credentials", {
    envName: "TOKEN",
    source: { type: "directSecret", secretId: "authsec_1" },
  });
  expect(refused.status).toBe(400);
  expect(requests).toEqual([]);
});
