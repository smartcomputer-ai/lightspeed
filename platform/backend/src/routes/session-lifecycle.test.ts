import { userSubject } from "../../test/subject-fixture.js";
import { universeActions, type UniverseRole } from "@lightspeed-ai/platform-shared";
import { decodeHttpRequest, problemResponse } from "../../../test/http-fixture.js";
import { Hono } from "hono";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ApiVariables, AppContext } from "../context.js";
import { gatewayRoutes } from "./gateway.js";
import { sessionAdminRoutes } from "./session-admin.js";

const auth = vi.hoisted(() => ({ role: "owner", platformAdmin: false, actorId: "member" }));
vi.mock("./universes.js", () => ({ universeForRequest: vi.fn(async (_ctx, _c, id: string) => ({
  universe: { id, lightspeedUniverseId: `runtime-${id}` },
  handle: "test", role: auth.role, actions: universeActions([auth.role as UniverseRole]), caller: { actorId: auth.actorId, actions: universeActions([auth.role as UniverseRole]) },
})) }));
beforeEach(() => { auth.role = "owner"; auth.platformAdmin = false; auth.actorId = "member"; });
afterEach(() => vi.unstubAllGlobals());

function fixture({ failMutation = false, purgedIds = ["s1", "child"], creator, pendingStart = false, bootstrapFailed = false }: {
  failMutation?: boolean;
  purgedIds?: string[];
  creator?: string;
  pendingStart?: boolean;
  bootstrapFailed?: boolean;
} = {}) {
  const audits = vi.fn(async () => undefined);
  const operationCalls: string[] = [];
  const actors: (string | null)[] = [];
  const operationParams: Record<string, unknown>[] = [];
  vi.stubGlobal("fetch", vi.fn(async (_url: unknown, init: RequestInit) => {
    const request = decodeHttpRequest(_url as string | Request | URL, init);
    operationCalls.push(request.method);
    actors.push(request.headers.get("x-lightspeed-actor"));
    operationParams.push(request.params);
    if (failMutation && request.method !== "session/read") {
      return problemResponse({ type: "about:blank", title: "failed", detail: "failed", status: 409, kind: "conflict" });
    }
    if (bootstrapFailed && request.method === "session/read" && !operationCalls.includes("session/start")) {
      return problemResponse({ type: "about:blank", title: "failed", detail: "failed", status: 409, kind: "sessionBootstrapFailed" });
    }
    if (pendingStart) {
      const starts = operationCalls.filter((op) => op === "session/start").length;
      if (request.method === "session/read" && starts === 0) {
        return problemResponse({ type: "about:blank", title: "missing", detail: "missing", status: 404, kind: "notFound" });
      }
      if (request.method === "session/start" && starts === 1) {
        return problemResponse({ type: "about:blank", title: "opening", detail: "opening", status: 409, kind: "operationPending" });
      }
      if (request.method === "session/read" && starts === 1) {
        return Response.json({ session: { id: request.params.sessionId, access: { visibility: "restricted" } } });
      }
    }
    const result = request.method === "deployment/sessions/purge" ? { deletedSessionIds: purgedIds }
      : request.method === "deployment/sessions/deleted/list" ? { sessions: [], nextAfter: null }
      : {
        session: {
          id: request.params.sessionId ?? "s1",
          access: { visibility: "universe", createdBy: { kind: "actor", id: creator ?? auth.actorId } },
        },
        deletedSessionCount: 2,
      };
    return Response.json(result);
  }));
  const db = { insert: () => ({ values: audits }), select: () => ({ from: () => ({ where: () => ({ limit: async () => [{ id: "universe", lightspeedUniverseId: "runtime-universe" }] }) }) }) };
  const ctx = { db, env: { lightspeedApiUrl: "https://engine.example/api/v1", lightspeedApiToken: "lsr_fixture" } } as unknown as AppContext;
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => {
    c.set("session", { user: { id: auth.actorId, role: auth.platformAdmin ? "admin" : "user" } } as ApiVariables["session"]);
    c.set("auth", userSubject(c.get("session").user.id, c.get("session").user.role === "admin"));
    await next();
  });
  app.route("/universes", gatewayRoutes(ctx));
  app.route("/admin", sessionAdminRoutes(ctx));
  const call = (path: string, method = "POST", body: unknown = {}) => app.request(path, { method,
    headers: { "content-type": "application/json" }, ...(method === "POST" || method === "PUT" ? { body: JSON.stringify(body) } : {}),
  });
  return { call, audits, operationCalls, operationParams, actors };
}

it("retries the same named session for a first send, scoped to the actor and universe", async () => {
  const f = fixture();
  const submissionId = crypto.randomUUID();
  const profile = { kind: "inline", profile: {} };
  const start = async (id: string, universe = "universe") => {
    const res = await f.call(`/universes/${universe}/sessions`, "POST", { submissionId: id, profile });
    expect(res.status).toBe(200);
    return (await res.json() as { id: string }).id;
  };
  const sessionId = await start(submissionId);
  expect(sessionId).toMatch(/^session_[0-9a-f]{32}$/);
  expect(await start(submissionId)).toBe(sessionId);
  expect(f.operationParams.filter((_, i) => f.operationCalls[i] === "session/start")).toEqual([
    { sessionId, profile }, { sessionId, profile },
  ]);
  expect(await start(crypto.randomUUID())).not.toBe(sessionId);
  expect(await start(submissionId, "another")).not.toBe(sessionId);
  auth.actorId = "someone-else";
  expect(await start(submissionId)).not.toBe(sessionId);
});

it("recovers a contributor's pending first send before the creator stamp and checks ownership after setup", async () => {
  auth.role = "contributor";
  const f = fixture({ pendingStart: true });
  const start = { submissionId: crypto.randomUUID(), profile: { kind: "named", profileId: "developer" } };
  const submit = () => f.call("/universes/universe/sessions", "POST", start);
  const pending = await submit();
  expect(pending.status).toBe(409);
  expect(await pending.json()).toMatchObject({ kind: "operationPending" });
  const retry = await submit();
  expect(retry.status).toBe(200);
  const starts = f.operationParams.filter((_, i) => f.operationCalls[i] === "session/start");
  expect(starts).toHaveLength(2);
  expect(starts[1]).toEqual(starts[0]);
  expect(starts[1]).toMatchObject({ deleteAfterCloseMs: null });
  expect(await retry.json()).toMatchObject({
    id: starts[0]!.sessionId, access: { createdBy: { kind: "actor", id: auth.actorId } },
  });
});

it("retries a first send whose workflow failed before writing a session row", async () => {
  const f = fixture({ bootstrapFailed: true });
  const response = await f.call("/universes/universe/sessions", "POST", {
    submissionId: crypto.randomUUID(),
    engine: { type: "external", environmentId: "devbox", agentId: "codex" },
  });
  expect(response.status).toBe(200);
  expect(f.operationCalls).toEqual(["session/read", "session/start", "session/read"]);
  const sessionId = f.operationParams[0]!.sessionId;
  expect(sessionId).toMatch(/^session_ext_[0-9a-f]{32}$/);
  expect(await response.json()).toMatchObject({ id: sessionId, access: { createdBy: { id: auth.actorId } } });
});

it("rejects a pending session stamped by somebody else while setup was in flight", async () => {
  const f = fixture({ pendingStart: true, creator: "someone-else" });
  const start = { submissionId: crypto.randomUUID(), profile: { kind: "inline", profile: {} } };
  const submit = () => f.call("/universes/universe/sessions", "POST", start);
  await submit();
  expect((await submit()).status).toBe(409);
  expect(f.operationCalls.filter((op) => op === "session/start")).toHaveLength(2);
});

it("checks session creation permissions again on a retry", async () => {
  const f = fixture();
  const path = "/universes/universe/sessions";
  const start = { submissionId: crypto.randomUUID(), profile: { kind: "named", profileId: "developer" } };
  auth.role = "contributor";
  expect((await f.call(path, "POST", start)).status).toBe(200);
  auth.role = "viewer";
  expect((await f.call(path, "POST", start)).status).toBe(403);
  expect(f.operationCalls.filter((op) => op === "session/start")).toHaveLength(1);
});

it("refuses a supplied session id, a malformed submission id, or a recovered session owned by another actor", async () => {
  const f = fixture({ creator: "someone-else" });
  const sessions = "/universes/universe/sessions";
  const profile = { kind: "inline", profile: {} };
  expect((await f.call(sessions, "POST", { profile, sessionId: "existing" })).status).toBe(400);
  expect((await f.call(sessions, "POST", { profile, submissionId: "existing" })).status).toBe(400);
  expect(f.operationCalls).toEqual([]);
  expect((await f.call(sessions, "POST", { profile, submissionId: crypto.randomUUID() })).status).toBe(409);
  expect(f.operationCalls).not.toContain("session/start");
});

it("launches the selected environment agent through the web endpoint", async () => {
  const f = fixture();
  const engine = { type: "external", environmentId: "devbox", agentId: "codex", cwd: "C:/work" };
  const response = await f.call("/universes/universe/sessions", "POST", { engine });
  expect(response.status).toBe(200);
  expect(f.operationCalls).toContain("session/read");
  expect(f.operationParams[f.operationCalls.indexOf("session/start")]).toEqual({ engine });
});

it("applies the session configuration gate to external launches from the web", async () => {
  auth.role = "contributor";
  const f = fixture();
  const response = await f.call("/universes/universe/sessions", "POST", {
    engine: { type: "external", environmentId: "devbox", agentId: "codex" },
  });
  expect(response.status).toBe(403);
  expect(f.operationCalls).not.toContain("session/start");
});

it("uses the authenticated actor for naming and refuses caller-supplied provenance", async () => {
  const f = fixture();
  const sessions = "/universes/universe/sessions";
  const start = { profile: { kind: "inline", profile: {} }, displayName: "Review" };
  expect((await f.call(sessions, "POST", { ...start, displayNameSource: "user" })).status).toBe(400);
  expect((await f.call(`${sessions}/s1/name`, "PUT", { displayName: "Review", displayNameSource: "agent" })).status).toBe(400);
  expect(f.operationCalls).toEqual([]);
  expect((await f.call(sessions, "POST", start)).status).toBe(200);
  const index = f.operationCalls.indexOf("session/start");
  expect(f.actors[index]).toBe("member");
  expect(f.operationParams[index]).toEqual(start);
});

it("renames a session through the runtime and clears the name with null", async () => {
  auth.role = "contributor";
  const f = fixture();
  expect((await f.call("/universes/universe/sessions/s1/name", "PUT", { displayName: "  Release review " })).status).toBe(200);
  expect(f.actors[f.operationCalls.indexOf("session/rename")]).toBe("member");
  expect(f.operationParams[f.operationCalls.indexOf("session/rename")]).toEqual({ sessionId: "s1", displayName: "Release review" });
  const cleared = fixture();
  expect((await cleared.call("/universes/universe/sessions/s1/name", "PUT", { displayName: null })).status).toBe(200);
  expect(cleared.operationParams[cleared.operationCalls.indexOf("session/rename")]).toEqual({ sessionId: "s1" });
});

it.each([{}, { displayName: "" }, { displayName: "x".repeat(201) }, { displayName: "ok", extra: true }])("refuses a malformed rename (%j)", async (body) => {
  const f = fixture();
  expect((await f.call("/universes/universe/sessions/s1/name", "PUT", body)).status).toBe(400);
  expect(f.operationCalls).not.toContain("session/rename");
});

it("refuses renames by a viewer", async () => {
  auth.role = "viewer";
  const f = fixture();
  expect((await f.call("/universes/universe/sessions/s1/name", "PUT", { displayName: "Mine" })).status).toBe(403);
  expect(f.operationCalls).not.toContain("session/rename");
});

it("makes a session private again through the runtime", async () => {
  const f = fixture();
  expect((await f.call("/universes/universe/sessions/s1/unshare", "POST")).status).toBe(200);
  expect(f.operationParams[f.operationCalls.indexOf("session/unshare")]).toEqual({ sessionId: "s1" });
});

it.each([false, true])("closes with force=%s without writing an audit record", async (force) => {
  const f = fixture();
  expect((await f.call("/universes/universe/sessions/s1/close", "POST", { force })).status).toBe(200);
  expect(f.operationCalls).toContain("session/close");
  expect(f.audits).not.toHaveBeenCalled();
});
it.each(["operator", "owner"])("%s restarts a stopped session through the runtime", async (role) => {
  auth.role = role;
  const f = fixture();
  expect((await f.call("/universes/universe/sessions/s1/restart")).status).toBe(200);
  expect(f.operationParams[f.operationCalls.indexOf("session/restart")]).toEqual({ sessionId: "s1" });
});
it("does not let a contributor restart a session", async () => {
  auth.role = "contributor";
  const f = fixture();
  expect((await f.call("/universes/universe/sessions/s1/restart")).status).toBe(403);
  expect(f.operationCalls).not.toContain("session/restart");
});
it.each(["operator", "owner"])("%s always soft deletes even if the URL requests permanent deletion", async (role) => {
  auth.role = role;
  const f = fixture();
  expect((await f.call("/universes/universe/sessions/s1?cascade=true&softDelete=false", "DELETE")).status).toBe(200);
  expect(f.operationCalls).toContain("session/delete");
  expect(f.operationParams[f.operationCalls.indexOf("session/delete")]).toMatchObject({ sessionId: "s1", cascade: true, softDelete: true });
  expect(f.audits).not.toHaveBeenCalled();
});
it("does not record successful purge when the runtime rejects it", async () => {
  auth.platformAdmin = true;
  const f = fixture({ failMutation: true });
  expect((await f.call("/admin/universes/universe/sessions/s1/purge")).status).not.toBe(200);
  expect(f.audits).not.toHaveBeenCalled();
});
it("denies universe Owners access to permanent deletion and deleted-session lists", async () => {
  const f = fixture();
  expect((await f.call("/admin/universes/universe/sessions/s1/purge")).status).toBe(403);
  expect((await f.call("/admin/universes/universe/deleted-sessions", "GET")).status).toBe(403);
  expect(f.operationCalls).toEqual([]);
  expect(f.audits).not.toHaveBeenCalled();
});
it("does not duplicate purge audit when the runtime reports an already-removed session", async () => {
  auth.platformAdmin = true;
  const f = fixture({ purgedIds: [] });
  expect((await f.call("/admin/universes/universe/sessions/s1/purge")).status).toBe(200);
  expect(f.audits).not.toHaveBeenCalled();
});

it("audits permanent deletion after the universe soft-delete step exactly once", async () => {
  auth.platformAdmin = true;
  const f = fixture();
  expect((await f.call("/universes/universe/sessions/s1?cascade=true", "DELETE")).status).toBe(200);
  expect(f.audits).not.toHaveBeenCalled();
  expect((await f.call("/admin/universes/universe/sessions/s1/purge")).status).toBe(200);
  expect(f.operationCalls).toEqual(["session/delete", "deployment/sessions/purge"]);
  expect(f.audits).toHaveBeenCalledOnce();
  expect(f.audits).toHaveBeenCalledWith(expect.objectContaining({
    actorId: "member", universeId: "universe", targetId: "s1", action: "session.purge",
    details: { deletedSessionIds: '["s1","child"]' }, outcome: "success",
  }));
  expect((await f.call("/admin/universes/universe/deleted-sessions", "GET")).status).toBe(200);
});
