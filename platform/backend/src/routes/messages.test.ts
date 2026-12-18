import { userSubject } from "../../test/subject-fixture.js";
import { universeActions, type UniverseRole } from "@lightspeed-ai/platform-shared";
import { decodeHttpRequest, problemResponse } from "../../../test/http-fixture.js";
import { Hono } from "hono";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ApiVariables, AppContext } from "../context.js";
import { gatewayRoutes } from "./gateway.js";

const auth = vi.hoisted(() => ({ role: "contributor" }));
vi.mock("./universes.js", () => ({ universeForRequest: vi.fn(async (_ctx, _c, id: string) => ({
  universe: { lightspeedUniverseId: id },
  handle: "test", role: auth.role, actions: universeActions([auth.role as UniverseRole]), caller: { actorId: "member", actions: universeActions([auth.role as UniverseRole]) },
})) }));
beforeEach(() => { auth.role = "contributor"; });
afterEach(() => vi.unstubAllGlobals());

const image = { blobRef: `sha256:${"b".repeat(64)}`, mime: "image/png", kind: "image", name: "screen.png" };
const pdf = { blobRef: `sha256:${"c".repeat(64)}`, mime: "application/pdf", kind: "document", name: "offer.pdf" };
const route = { providerId: "openai", apiKind: "openai:responses", model: "gpt-6.1-terra" };

function fixture(steeringError?: { type: string; title: string; status: number; kind: string; detail: string }, creator = "someone-else") {
  const requests: { method: string; params: Record<string, unknown> }[] = [];
  const fetch = vi.fn(async (_url: unknown, init: RequestInit) => {
    const request = decodeHttpRequest(_url as string | Request | URL, init);
    // The member gate reads the session before a session-targeted call.
    if (request.method === "session/read") {
      return Response.json({ session: {
        access: { visibility: "universe", createdBy: { kind: "actor", id: creator } },
        config: { model: route }, configRevision: 1,
      } });
    }
    requests.push({ method: request.method, params: request.params });
    if (request.method === "session/runs/steer" && steeringError) {
      return problemResponse(steeringError);
    }
    if (request.method === "session/runs/steer" && request.params.enqueueIfFinished) {
      return Response.json({ run: { id: "run_2", status: "queued" } });
    }
    const result = request.method === "session/config/put"
      ? { session: { id: "s1" } }
      : request.method === "blobs/put"
      ? { blobs: [{ blobRef: image.blobRef, bytes: 3 }] }
      : request.method === "session/runs/steer"
        ? { steeringId: "steer_1", run: { id: "run_1", status: "running" } }
        : { run: { id: "run_1", status: "running", startedAtMs: 123,
          source: { type: "input", items: [{ type: "text", text: "Complete queued input" }] } } };
    return Response.json(result);
  });
  vi.stubGlobal("fetch", fetch);
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => { c.set("session", { user: { id: "member" } } as ApiVariables["session"]); c.set("auth", userSubject(c.get("session").user.id, c.get("session").user.role === "admin")); await next(); });
  app.route("/", gatewayRoutes({ env: { lightspeedApiUrl: "https://engine.example/api/v1", lightspeedApiToken: "lsr_fixture" } } as AppContext));
  const call = (path: string, body: unknown) => app.request(`/universe${path}`, {
    method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body),
  });
  const get = (path: string) => app.request(`/universe${path}`);
  const put = (path: string, body: unknown) => app.request(`/universe${path}`, {
    method: "PUT", headers: { "content-type": "application/json" }, body: JSON.stringify(body),
  });
  return { call, get, put, requests, fetch };
}

it("reads complete run input through the member-scoped client", async () => {
  const f = fixture();
  const response = await f.get("/sessions/s1/runs/run_1");
  expect(response.status).toBe(200);
  expect(await response.json()).toMatchObject({
    source: { type: "input", items: [{ type: "text", text: "Complete queued input" }] },
  });
  expect(f.requests).toMatchObject([{ method: "session/runs/read", params: { sessionId: "s1", runId: "run_1" } }]);
});

it("returns whether a cancelled run had already started", async () => {
  const f = fixture();
  const response = await f.call("/sessions/s1/runs/run_1/cancel", {});
  expect(await response.json()).toEqual({ run: { id: "run_1", status: "running", startedAtMs: 123 } });
});

it("sends operator attachments as media items before the text, with per-message run options", async () => {
  auth.role = "operator";
  const f = fixture();
  const response = await f.call("/sessions/s1/messages", {
    text: "Compare these", submissionId: "sub", attachments: [image, pdf],
    options: { model: route, reasoningEffort: "high" },
  });
  expect(response.status).toBe(200);
  expect(f.requests[0]).toMatchObject({
    method: "session/runs/start",
    params: {
      sessionId: "s1",
      submissionId: "sub",
      source: { type: "input", items: [
        { type: "media", origin: "user:member", ...image },
        { type: "media", origin: "user:member", ...pdf },
        { type: "text", origin: "user:member", text: "Compare these" },
      ] },
      config: { model: route, generation: { reasoningEffort: "high" } },
    },
  });
});

it("accepts an attachment-only message and sends no config without options", async () => {
  const f = fixture();
  expect((await f.call("/sessions/s1/messages", { submissionId: "sub", attachments: [image] })).status).toBe(200);
  const params = f.requests[0]!.params as { source: { items: unknown[] }; config?: unknown };
  expect(params.source.items).toEqual([{ type: "media", origin: "user:member", ...image }]);
  expect(params.config).toBeUndefined();
});

it("converts a queued message by ID without reconstructing or cancelling it", async () => {
  const f = fixture();
  const response = await f.call("/sessions/s1/runs/run_1/steer", { queuedRunId: "queued" });
  expect(await response.json()).toEqual({ steeringId: "steer_1", run: { id: "run_1", status: "running" } });
  expect(f.requests).toEqual([{ method: "session/runs/steer",
    params: { sessionId: "s1", runId: "run_1", queuedRunId: "queued" } }]);
});

it.each([{ text: "replacement" }, { attachments: [pdf] }, { submissionId: "mine" },
  { enqueueIfFinished: false }, { queuedRunId: " " }, { queuedRunId: null, text: "replacement" }])(
  "rejects malformed or mixed queued steering: %j", async extra => {
    const f = fixture();
    const response = await f.call("/sessions/s1/runs/run_1/steer", { queuedRunId: "queued", ...extra });
    expect(response.status).toBe(400);
    expect(f.requests).toEqual([]);
  },
);

it("steers with attachments", async () => {
  const f = fixture();
  const response = await f.call("/sessions/s1/runs/run_1/steer", { text: "Also this", attachments: [pdf] });
  expect(await response.json()).toMatchObject({ steeringId: "steer_1" });
  expect(f.requests[0]!.params).not.toHaveProperty("enqueueIfFinished");
  expect(f.requests[0]!.params).toMatchObject({ items: [
    { type: "media", origin: "user:member", ...pdf },
    { type: "text", origin: "user:member", text: "Also this" },
  ] });
});

it("forwards the steering opt-in and returns the actual follow-up without a steering id", async () => {
  const f = fixture();
  const response = await f.call("/sessions/s1/runs/run_1/steer", {
    text: "Also this", submissionId: "sub", enqueueIfFinished: true,
  });
  expect(f.requests[0]!.params).toMatchObject({ runId: "run_1", submissionId: "sub", enqueueIfFinished: true });
  expect(await response.json()).toEqual({ run: { id: "run_2", status: "queued" } });
});

it.each([
  { kind: "rejected", status: 422, detail: "run is already terminal: run_1" },
  { kind: "operationPending", status: 409, detail: "Steering is pending" },
])("passes queued steering errors through the standard handler: $kind", async error => {
  const f = fixture({ type: "about:blank", title: error.detail, ...error });
  const response = await f.call("/sessions/s1/runs/run_1/steer", { queuedRunId: "queued" });
  expect(response.status).toBe(409);
  expect(await response.json()).toEqual({
    error: error.detail, ...(error.kind === "operationPending" ? { kind: error.kind } : {}),
  });
  expect(f.requests).toHaveLength(1);
});

it.each([
  ["an empty message", { submissionId: "sub" }],
  ["whitespace with no attachments", { text: "   ", submissionId: "sub" }],
  ["an unsupported type", { submissionId: "sub", attachments: [{ ...pdf, mime: "application/msword" }] }],
  ["a kind that contradicts the type", { submissionId: "sub", attachments: [{ ...image, kind: "document" }] }],
  ["too many attachments", { submissionId: "sub", attachments: Array.from({ length: 9 }, () => image) }],
  ["an unknown option", { text: "hi", submissionId: "sub", options: { temperature: 1 } }],
  ["a processing tier, which belongs to the session config", { text: "hi", submissionId: "sub", options: { processingTier: "flex" } }],
])("rejects %s before reaching the runtime", async (_name, body) => {
  const f = fixture();
  expect((await f.call("/sessions/s1/messages", body)).status).toBe(400);
  expect(f.fetch).not.toHaveBeenCalled();
});

it("uploads attachments as blobs for contributors only", async () => {
  const f = fixture();
  expect(await (await f.call("/attachments", { bytesBase64: btoa("png") })).json()).toMatchObject({ blobs: [{ blobRef: image.blobRef }] });
  expect(f.requests[0]).toMatchObject({ method: "blobs/put", params: { blobs: [{ bytesBase64: btoa("png") }] } });
  auth.role = "viewer";
  const viewer = fixture();
  expect((await viewer.call("/attachments", { bytesBase64: btoa("png") })).status).toBe(403);
  expect(viewer.fetch).not.toHaveBeenCalled();
});


it("rejects contributor model and reasoning overrides on someone else's session before starting a run", async () => {
  const f = fixture();
  for (const options of [{ model: route }, { reasoningEffort: "high" }]) {
    expect((await f.call("/sessions/s1/messages", { text: "Hello", submissionId: "sub", options })).status).toBe(403);
  }
  expect(f.requests).toHaveLength(0);
});

it("lets a contributor override the model and reasoning of its own session's run", async () => {
  const f = fixture(undefined, "member");
  const options = { model: { ...route, model: "gpt-6.2-sol" }, reasoningEffort: "high" };
  expect((await f.call("/sessions/s1/messages", { text: "Hello", submissionId: "sub", options })).status).toBe(200);
  expect(f.requests).toMatchObject([{ method: "session/runs/start", params: {
    config: { model: { ...route, model: "gpt-6.2-sol" }, generation: { reasoningEffort: "high" } },
  } }]);
});

it("saves a contributor's model choice as its own session's default, and nothing else", async () => {
  const f = fixture(undefined, "member");
  const config = { model: { ...route, model: "gpt-6.2-sol" }, generation: { reasoningEffort: "high" } };
  expect((await f.put("/sessions/s1/config", { config, expectedConfigRevision: 1 })).status).toBe(200);
  expect(f.requests).toMatchObject([{ method: "session/config/put", params: { sessionId: "s1", config, expectedConfigRevision: 1 } }]);
  expect((await f.put("/sessions/s1/config", { config: { ...config, features: { web: {} } }, expectedConfigRevision: 1 })).status).toBe(403);
  expect(f.requests).toHaveLength(1);
  const other = fixture();
  expect((await other.put("/sessions/s1/config", { config, expectedConfigRevision: 1 })).status).toBe(403);
  expect(other.requests).toHaveLength(0);
});

it("forwards interaction responses with their values to the session", async () => {
  const f = fixture();
  const responses = [
    { interactionId: "interaction_3", action: "accept", values: { answer: "Glider", tags: ["a", "b"], count: 2, confirm: true } },
    { interactionId: "interaction_4", action: "decline", note: "Not now" },
  ];
  expect((await f.call("/sessions/s1/interactions/respond", { responses })).status).toBe(200);
  expect(f.requests).toEqual([{ method: "session/interactions/respond", params: { sessionId: "s1", responses } }]);
});

it.each([
  ["an approval-era id", { responses: [{ interactionId: "approval_1", action: "accept" }] }],
  ["an unknown action", { responses: [{ interactionId: "interaction_1", action: "approve" }] }],
  ["a nested value", { responses: [{ interactionId: "interaction_1", action: "accept", values: { answer: { a: 1 } } }] }],
  ["no responses", { responses: [] }],
])("rejects interaction responses with %s before reaching the runtime", async (_name, body) => {
  const f = fixture();
  expect((await f.call("/sessions/s1/interactions/respond", body)).status).toBe(400);
  expect(f.fetch).not.toHaveBeenCalled();
});
