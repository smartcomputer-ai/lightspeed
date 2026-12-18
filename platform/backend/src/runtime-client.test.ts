import { decodeHttpRequest, problemResponse } from "../../test/http-fixture.js";
import { unmanagedDb } from "../test/unmanaged-db.js";
import { afterEach, describe, expect, it, vi } from "vitest";
import { LightspeedApiError, OPERATIONS } from "@lightspeed-ai/sdk";
import { readFileSync } from "node:fs";
import { UNIVERSE_ROLES, universeActions, universeRoleAllows, type UniverseRole } from "@lightspeed-ai/platform-shared";
import { deploymentClient, GateRefusal, universeClient } from "./runtime-client.js";
import { METHOD_ACTIONS, UNMEMBERED_OPERATIONS, VAULT_METHOD_ACTIONS } from "./routes/method-actions.js";
import type { ServerEnv } from "./env.js";

const env = { lightspeedApiUrl: "https://core.example/api/v1", lightspeedApiToken: "lsr_fixture" } as ServerEnv;
const universe = { id: "platform-universe", lightspeedUniverseId: "11111111-1111-4111-8111-111111111111" };
const ctx = { env, db: unmanagedDb };
const integration = { version: 1, tools: [] };
afterEach(() => vi.unstubAllGlobals());

type Access = { visibility: "universe" | "restricted"; createdBy?: { kind: "actor"; id: string }; engine?: "external" };

const route = { providerId: "openai", apiKind: "openai:responses" };
/// The configuration and revision every fixture session reads back with.
const storedConfig = {
  model: { ...route, model: "gpt-small" },
  generation: { reasoningEffort: "low", maxOutputTokens: 4096 },
  features: { vfs: {} },
};
const storedRevision = 7;

/// A core that knows `sessions` by id and records every call it receives.
function core(sessions: Record<string, Access> = {}) {
  const calls: { method: string; params: Record<string, unknown>; headers: Headers; universe: string | undefined }[] = [];
  vi.stubGlobal("fetch", vi.fn(async (_url: unknown, init: RequestInit) => {
    const request = decodeHttpRequest(_url as string | Request | URL, init);
    calls.push({ method: request.method, params: request.params, headers: new Headers(init.headers), universe: request.universe });
    expect(init.redirect).toBe("error");
    if (request.method === "session/read") {
      const stored = sessions[request.params.sessionId];
      if (!stored) {
        return problemResponse({ type: "about:blank", title: "not found", detail: "not found", status: 404, kind: "notFound" });
      }
      const { engine, ...access } = stored;
      return Response.json({ session: { id: request.params.sessionId, access, ...(engine ? { engine } : {}), config: storedConfig, configRevision: storedRevision } });
    }
    if (request.method === "vfs/workspaces/read") {
      return Response.json({ workspace: { workspaceId: request.params.workspaceId, revision: 7, headSnapshotRef: `sha256:${"b".repeat(64)}` } });
    }
    if (request.method === "session/events/follow") {
      return new Response("event: session/follow/end\ndata: {}\n\n", { headers: { "content-type": "text/event-stream" } });
    }
    return Response.json({});
  }));
  return calls;
}

const as = (role: UniverseRole, actorId = "alice") => universeClient(ctx, universe, { actorId, actions: universeActions([role]), mintsRegistrationKeys: true });
const refusal = (promise: Promise<unknown>) => promise.then(() => null, (error: unknown) => error);

describe("method actions", () => {
  it("classify every core method exactly once", () => {
    for (const method of OPERATIONS) {
      expect([method in METHOD_ACTIONS, method in VAULT_METHOD_ACTIONS, UNMEMBERED_OPERATIONS.has(method)].filter(Boolean), method).toHaveLength(1);
    }
  });

  it("requires both control and stop for queued steering, including proxied bodies", async () => {
    const calls = core({ s: { visibility: "universe" } });
    const target = { sessionId: "s", runId: "active" };
    const convert = { ...target, queuedRunId: "queued" };
    const controller = universeClient(ctx, universe, { actorId: "alice", actions: new Set(["controlSession"]), mintsRegistrationKeys: false });
    const stopper = universeClient(ctx, universe, { actorId: "alice", actions: new Set(["stopSession"]), mintsRegistrationKeys: false });
    expect(controller.needsPolicyBody("session/runs/steer")).toBe(true);
    await expect(controller.authorizeOperation("session/runs/steer", convert)).rejects.toThrow("stopSession");
    await expect(stopper.authorizeOperation("session/runs/steer", convert)).rejects.toThrow("controlSession");
    expect(calls).toHaveLength(0);
    await controller.authorizeOperation("session/runs/steer", { ...target, items: [{ type: "text", text: "Hello" }] });
    await as("contributor").authorizeOperation("session/runs/steer", convert);
  });

  it("refuse a role below the method's before reaching core", async () => {
    const calls = core({ s: { visibility: "universe" } });
    const viewer = await refusal(as("viewer").call("session/runs/start", { sessionId: "s", source: { type: "input", items: [] } }));
    expect(viewer).toBeInstanceOf(GateRefusal);
    expect((viewer as GateRefusal).status).toBe(403);
    const contributor = await refusal(as("contributor").call("profiles/put", { profile: { profileId: "p" } } as never));
    expect((contributor as GateRefusal).status).toBe(403);
    expect(calls).toHaveLength(0);
  });

  it("reach only the universe's own vault, under the universe action each vault action maps to", async () => {
    const calls = core();
    const own = universe.lightspeedUniverseId;
    for (const vault of ["team", "acme", "22222222-2222-4222-8222-222222222222", undefined]) {
      const error = await refusal(as("owner").call("credentials/list", { vault } as never));
      expect((error as GateRefusal).status, String(vault)).toBe(403);
    }
    expect(calls).toHaveLength(0);
    await as("viewer").call("credentials/list", { vault: own });
    await as("viewer").call("providers/read", { vault: own.toUpperCase(), providerId: "model:openai" });
    const viewer = await refusal(as("viewer").call("credentials/create", { vault: own, secret: "t" }));
    expect((viewer as GateRefusal).message).toBe("universe permission required: configureResource");
    // Listing a GitHub App's installations asks GitHub on the App's behalf.
    expect(await refusal(as("contributor").call("providers/installations/list", { vault: own, providerId: "github" }))).toBeInstanceOf(GateRefusal);
    await as("operator").call("credentials/create", { vault: own, secret: "t" });
    expect(calls.map((call) => [call.method, call.params.vault])).toEqual([
      ["credentials/list", own], ["providers/read", own.toUpperCase()], ["credentials/create", own],
    ]);
  });

  it("never call a deployment method on a member's behalf", async () => {
    const calls = core();
    const error = await refusal(as("owner").call("deployment/universes/list", {}));
    expect((error as GateRefusal).status).toBe(403);
    expect(calls).toHaveLength(0);
  });

  it("keeps composed Platform calls and helpers out of the runtime member gate", async () => {
    const calls = core();
    const client = as("owner");
    for (const request of [
      () => client.call("platform/organizations/list", {}),
      () => client.platform.listOrganizations(),
    ]) {
      const error = await refusal(request());
      expect(error).toBeInstanceOf(GateRefusal);
      expect((error as GateRefusal).status).toBe(403);
    }
    expect(calls).toHaveLength(0);
  });

  it.each(["viewer", "contributor"] as const)("refuses workspace creation by %s before reaching core", async (role) => {
    const calls = core();
    const error = await refusal(as(role).call("vfs/workspaces/create", {}));
    expect(error).toBeInstanceOf(GateRefusal);
    expect((error as GateRefusal).status).toBe(403);
    expect(calls).toHaveLength(0);
  });

  it.each(["operator", "owner"] as const)("allows workspace creation by %s", async (role) => {
    const calls = core();
    await expect(as(role).call("vfs/workspaces/create", {})).resolves.toBeDefined();
    expect(calls.map((call) => call.method)).toEqual(["vfs/workspaces/create"]);
  });

  describe("when only Organization Admins may mint registration keys", () => {
    const operator = (mintsRegistrationKeys: boolean) => universeClient(ctx, universe, { actorId: "alice", actions: universeActions(["operator"]), mintsRegistrationKeys });
    const minting = [
      ["environments/registration-keys/create", { identityMode: "persistent" }],
      ["environments/registration-keys/rotate", { registrationKeyId: "rk" }],
      ["environments/registration-keys/put", { registrationKeyId: "rk", identityMode: "persistent" }],
    ] as const;
    const managing = [
      ["environments/registration-keys/list", {}],
      ["environments/registration-keys/read", { registrationKeyId: "rk" }],
      ["environments/registration-keys/update", { registrationKeyId: "rk", displayName: "CI" }],
      ["environments/registration-keys/revoke", { registrationKeyId: "rk" }],
    ] as const;

    it.each(minting)("refuses %s to a caller who may not mint, before reaching core", async (method, params) => {
      const calls = core();
      const error = await refusal(operator(false).call(method, params as never));
      expect(error).toBeInstanceOf(GateRefusal);
      expect((error as GateRefusal).status).toBe(403);
      expect(calls).toHaveLength(0);
    });

    it.each(minting)("admits %s from a caller who may mint", async (method, params) => {
      const calls = core();
      await operator(true).call(method, params as never);
      expect(calls.map((call) => call.method)).toEqual([method]);
    });

    it.each(managing)("still admits %s from an Operator", async (method, params) => {
      const calls = core();
      await operator(false).call(method, params as never);
      expect(calls.map((call) => call.method)).toEqual([method]);
    });

    it("still requires configureResource of a caller who may mint", async () => {
      const calls = core();
      const error = await refusal(universeClient(ctx, universe, { actorId: "alice", actions: universeActions(["contributor"]), mintsRegistrationKeys: true }).call("environments/registration-keys/create", { identityMode: "persistent" } as never));
      expect((error as GateRefusal).status).toBe(403);
      expect(calls).toHaveLength(0);
    });
  });

  it("still allows contributors to update workspace contents", async () => {
    const calls = core();
    await expect(as("contributor").call("vfs/workspaces/update", { workspaceId: "docs", snapshotRef: `sha256:${"a".repeat(64)}` })).resolves.toBeDefined();
    // A move without a revision is pinned to the head read before the owner is.
    expect(calls.map((call) => call.method)).toEqual(["vfs/workspaces/read", "vfs/workspaces/update"]);
    expect(calls[1]!.params).toMatchObject({ expectedRevision: 7 });
    calls.length = 0;
    // A revision the caller pins is the pin.
    await as("contributor").call("vfs/workspaces/update", { workspaceId: "docs", snapshotRef: `sha256:${"a".repeat(64)}`, expectedRevision: 3 });
    expect(calls.map((call) => call.method)).toEqual(["vfs/workspaces/update"]);
    expect(calls[0]!.params).toMatchObject({ expectedRevision: 3 });
  });
});

describe("session targets", () => {
  it("hide another member's unshared session and allow it once shared", async () => {
    const sessions: Record<string, Access> = { draft: { visibility: "restricted", createdBy: { kind: "actor", id: "bob" } } };
    core(sessions);
    const hidden = await refusal(as("contributor").call("session/events/read", { sessionId: "draft" }));
    expect((hidden as GateRefusal).status).toBe(404);
    sessions.draft = { visibility: "universe", createdBy: { kind: "actor", id: "bob" } };
    await expect(as("contributor").call("session/events/read", { sessionId: "draft" })).resolves.toBeDefined();
  });

  it("checks session visibility before opening the transcript stream", async () => {
    const calls = core({ personal: { visibility: "restricted", createdBy: { kind: "actor", id: "bob" } }, shared: { visibility: "universe" } });
    await expect(as("viewer").openFollowSession({ sessionId: "personal" })).rejects.toMatchObject({ status: 404 });
    expect(calls.map(call => call.method)).toEqual(["session/read"]);
    const response = await as("viewer").openFollowSession({ sessionId: "shared", after: 8 });
    expect(await response.text()).toContain("session/follow/end");
    expect(calls.at(-1)?.params).toEqual({ sessionId: "shared", after: 8 });
  });

  it("let the creator and admins act on unshared work; admins without a pre-read", async () => {
    const calls = core({ draft: { visibility: "restricted", createdBy: { kind: "actor", id: "alice" } } });
    await as("contributor").call("session/events/read", { sessionId: "draft" });
    expect(calls.map((call) => call.method)).toEqual(["session/read", "session/events/read"]);
    calls.length = 0;
    await as("owner", "carol").call("session/events/read", { sessionId: "draft" });
    expect(calls.map((call) => call.method)).toEqual(["session/events/read"]);
  });

  it("keep sharing with the creator even on shared work", async () => {
    core({ team: { visibility: "universe", createdBy: { kind: "actor", id: "bob" } } });
    for (const method of ["session/share"] as const) {
      const error = await refusal(as("contributor").call(method, { sessionId: "team" } as never));
      expect((error as GateRefusal).status).toBe(404);
    }
    await expect(as("contributor", "bob").call("session/share", { sessionId: "team" })).resolves.toBeDefined();
  });

  it("let only the creator or an Owner make a shared session private again", async () => {
    core({ team: { visibility: "universe", createdBy: { kind: "actor", id: "bob" } } });
    for (const role of ["contributor", "operator"] as const) {
      const error = await refusal(as(role).call("session/unshare", { sessionId: "team" }));
      expect((error as GateRefusal).status).toBe(404);
    }
    const viewer = await refusal(as("viewer", "bob").call("session/unshare", { sessionId: "team" }));
    expect((viewer as GateRefusal).status).toBe(403);
    await expect(as("contributor", "bob").call("session/unshare", { sessionId: "team" })).resolves.toBeDefined();
    await expect(as("owner", "carol").call("session/unshare", { sessionId: "team" })).resolves.toBeDefined();
  });

  it("let a start name a session that does not exist yet, but not someone else's", async () => {
    core({ theirs: { visibility: "restricted", createdBy: { kind: "actor", id: "bob" } } });
    await expect(as("contributor").call("session/start", { sessionId: "fresh" })).resolves.toBeDefined();
    const error = await refusal(as("contributor").call("session/start", { sessionId: "theirs" }));
    expect((error as GateRefusal).status).toBe(404);
    const missing = await refusal(as("contributor").call("session/events/read", { sessionId: "gone" }));
    expect(missing).toBeInstanceOf(LightspeedApiError);
  });

  it("refuses an unstamped private row on an ordinary named start", async () => {
    const calls = core({ pending: { visibility: "restricted" } });
    const error = await refusal(as("contributor").call("session/start", { sessionId: "pending" }));
    expect(error).toBeInstanceOf(GateRefusal);
    expect((error as GateRefusal).status).toBe(404);
    expect(calls.map((call) => call.method)).toEqual(["session/read"]);
  });
});

describe("lists and transport", () => {
  it("narrow a member's session list to shared work and their own", async () => {
    const calls = core();
    await as("viewer").call("session/list", { limit: 10 });
    await as("owner").call("session/list", { limit: 10 });
    expect(calls[0]!.params).toEqual({ limit: 10, visibleTo: "alice" });
    expect(calls[1]!.params).toEqual({ limit: 10 });
  });

  it("send the runtime token, the universe and the member as actor", async () => {
    const calls = core();
    await as("viewer").call("profiles/list", {});
    await deploymentClient(env).call("deployment/universes/list", {});
    expect(calls[0]!.headers.get("authorization")).toBe("Bearer lsr_fixture");
    expect(calls[0]!.universe).toBe(universe.lightspeedUniverseId);
    expect(calls[0]!.headers.has("x-lightspeed-universe")).toBe(false);
    expect(calls[0]!.headers.get("x-lightspeed-actor")).toBe("alice");
    expect(calls[1]!.headers.get("x-lightspeed-universe")).toBeNull();
    expect(calls[1]!.headers.get("x-lightspeed-actor")).toBeNull();
  });

  it("requires a configured runtime token and refuses credentials in its URL", () => {
    expect(() => deploymentClient({ ...env, lightspeedApiUrl: "https://user:password@core.example/api/v1" })).toThrow("runtime endpoint");
    expect(() => deploymentClient({ ...env, lightspeedApiToken: null })).toThrow("runtime endpoint");
    expect(() => universeClient({ ...ctx, env: { ...env, lightspeedApiToken: null } }, universe, { actorId: "alice", actions: universeActions(["owner"]), mintsRegistrationKeys: true })).toThrow("runtime endpoint");
  });

});


describe("prepared contributor sessions", () => {
  it("checks environment use before launching an external session", async () => {
    const calls = core();
    const actions = new Set(universeActions(["operator"]));
    actions.delete("useResource");
    const client = universeClient(ctx, universe, { actorId: "alice", actions, mintsRegistrationKeys: true });
    const params = { engine: { type: "external", environmentId: "devbox", agentId: "codex" } } as const;
    expect(client.needsPolicyBody("session/start")).toBe(true);
    await expect(client.call("session/start", params)).rejects.toThrow("useResource");
    expect(calls).toHaveLength(0);
    await as("operator").call("session/start", params);
    expect(calls[0]?.params.engine).toEqual(params.engine);
  });

  it("names the operator role when refusing an integration", async () => {
    const error = await refusal(as("contributor").call("session/start", { integration } as never));
    expect((error as GateRefusal).message).toBe("universe permission required to create integrated sessions: configureSession");
  });

  it("lets an operator start an integrated session", async () => {
    const calls = core();
    await as("operator").call("session/start", { integration } as never);
    expect(calls.at(-1)!.params).toMatchObject({ integration });
  });

  it.each([
    {},
    { displayName: "Research", profile: { kind: "inline", profile: {} } },
    { profile: { kind: "named", profileId: "approved" } },
  ])("allows defaults and existing profiles: %j", async (params) => {
    const calls = core();
    await as("contributor").call("session/start", params as never);
    expect(calls.map((call) => call.method)).toEqual(["session/start"]);
    expect(calls[0]!.params).toMatchObject(params);
  });

  it.each([
    { integration },
    { integration: null },
    { profile: { kind: "named", profileId: "approved" }, integration },
    { config: {} },
    { config: { model: { model: "custom" } } },
    { metadata: { team: "custom" } },
    { deleteAfterCloseMs: null },
    { deleteAfterCloseMs: 1000 },
    { access: { visibility: "universe" } },
    { profile: { kind: "inline", profile: { instructions: { type: "text", text: "Override" } } } },
    { profile: { kind: "inline", profile: { config: {} } } },
    { profile: { kind: "named", profileId: "approved", config: {} } },
    { profile: { kind: "named", profileId: "approved" }, config: {} },
  ])("refuses contributor overrides before calling core: %j", async (params) => {
    const calls = core();
    const error = await refusal(as("contributor").call("session/start", params as never));
    expect(error).toBeInstanceOf(GateRefusal);
    expect((error as GateRefusal).status).toBe(403);
    expect(calls).toHaveLength(0);
  });

  it.each([
    "session/config/options", "session/profiles/apply", "session/metadata/put",
    "session/environments/activate", "session/environments/deactivate",
    "profiles/create", "profiles/put", "profiles/delete",
  ] as const)("keeps %s out of contributor access, including owned sessions", async (method) => {
    const calls = core({ own: { visibility: "restricted", createdBy: { kind: "actor", id: "alice" } } });
    const error = await refusal(as("contributor").call(method, { sessionId: "own" } as never));
    expect(error).toBeInstanceOf(GateRefusal);
    expect((error as GateRefusal).status).toBe(403);
    expect(calls).toHaveLength(0);
  });

  it("allows contributor runs but refuses per-run overrides beyond the model choice", async () => {
    const calls = core({ own: { visibility: "restricted", createdBy: { kind: "actor", id: "alice" } } });
    const params = { sessionId: "own", source: { type: "input", items: [] } } as const;
    for (const config of [
      { limits: { maxTurns: 1 } },
      { generation: { reasoningEffort: "high", maxOutputTokens: 1 } },
      { model: { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude" } },
      { model: { ...route, model: "gpt-large", extra: true } },
    ]) {
      const error = await refusal(as("contributor").call("session/runs/start", { ...params, config } as never));
      expect((error as GateRefusal).status, JSON.stringify(config)).toBe(403);
    }
    expect(calls.every((call) => call.method === "session/read")).toBe(true);
    calls.length = 0;
    await as("contributor").call("session/runs/start", params as never);
    expect(calls.map((call) => call.method)).toEqual(["session/read", "session/runs/start"]);
  });

  it("refuses viewers a run override before reaching core", async () => {
    const calls = core({ own: { visibility: "restricted", createdBy: { kind: "actor", id: "alice" } } });
    const error = await refusal(as("viewer").call("session/runs/start", { sessionId: "own", source: { type: "input", items: [] }, config: { model: { ...route, model: "gpt-large" } } } as never));
    expect((error as GateRefusal).status).toBe(403);
    expect(calls).toHaveLength(0);
  });

  it.each(["operator", "owner"] as const)("preserves custom creation and configuration for %s", async (role) => {
    const calls = core({ own: { visibility: "restricted", createdBy: { kind: "actor", id: "alice" } } });
    await as(role).call("session/start", { profile: { kind: "inline", profile: { config: {} } } } as never);
    await as(role).call("session/config/put", { sessionId: "own", config: {} } as never);
    await as(role).call("session/config/options", { sessionId: "own" });
    expect(calls.map((call) => call.method)).toEqual(expect.arrayContaining(["session/config/put", "session/config/options"]));
  });
});


describe("session renames", () => {
  it("rename an external session like any other", async () => {
    const calls = core({ agent: { visibility: "restricted", createdBy: { kind: "actor", id: "alice" }, engine: "external" } });
    await expect(as("contributor").call("session/rename", { sessionId: "agent", displayName: "Agent run" })).resolves.toBeDefined();
    expect(calls.at(-1)).toMatchObject({ method: "session/rename", params: { sessionId: "agent", displayName: "Agent run" } });
  });
});

describe("session lifecycle permissions", () => {
  for (const role of ["viewer", "contributor", "operator", "owner"] as const) {
    for (const creator of [true, false]) for (const shared of [true, false]) {
      it(`${role} closes creator=${creator} shared=${shared} only when permitted`, async () => {
        core({ s: { visibility: shared ? "universe" : "restricted", createdBy: { kind: "actor", id: creator ? "alice" : "bob" } } });
        const allowed = role === "owner" || (role === "operator" && (creator || shared)) || (role === "contributor" && creator && !shared);
        for (const force of [false, true]) {
          const error = await refusal(as(role).call("session/close", { sessionId: "s", force }));
          expect(error === null).toBe(allowed);
        }
      });
    }
    for (const creator of [true, false]) for (const shared of [true, false]) {
      it(`${role} renames creator=${creator} shared=${shared} only when permitted`, async () => {
        const calls = core({ s: { visibility: shared ? "universe" : "restricted", createdBy: { kind: "actor", id: creator ? "alice" : "bob" } } });
        const allowed = role === "owner" || (role !== "viewer" && (creator || shared));
        const error = await refusal(as(role).call("session/rename", { sessionId: "s", displayName: "Release review" }));
        expect(error === null).toBe(allowed);
        expect(calls.some((call) => call.method === "session/rename")).toBe(allowed);
      });
    }
    for (const shared of [true, false]) it(`${role} soft deletes shared=${shared} only when permitted`, async () => {
      const calls = core({ s: { visibility: shared ? "universe" : "restricted", createdBy: { kind: "actor", id: "alice" } } });
      const error = await refusal(as(role).call("session/delete", { sessionId: "s", sharedOnly: false, softDelete: false }));
      expect(error === null).toBe(role === "owner" || (role === "operator" && shared));
      if (error === null) expect(calls.at(-1)?.params.softDelete).toBe(true);
      if (role === "operator" && shared) expect(calls.at(-1)?.params.sharedOnly).toBe(true);
    });
    it(`${role} deletes and configures retention only as admin`, async () => {
      const calls = core({ s: { visibility: "restricted", createdBy: { kind: "actor", id: "alice" } } });
      for (const [method, params] of [
        ["session/delete", { sessionId: "s" }],
        ["session/retention/put", { sessionId: "s", deleteAfterCloseMs: 1 }],
      ] as const) {
        const error = await refusal(as(role).call(method, params as never));
        expect(error === null).toBe(role === "owner");
      }
      if (role !== "owner") expect(calls.every((call) => call.method === "session/read")).toBe(true);
    });
  }
  it("contributors still cancel shared runs", async () => {
    core({ s: { visibility: "universe" } });
    await expect(as("contributor").call("session/runs/cancel", { sessionId: "s", runId: "r" })).resolves.toBeDefined();
  });
  it("non-admin starts override profile retention and reject an explicit deletion schedule", async () => {
    const calls = core();
    for (const start of [{}, { integration }]) {
      await as("operator").call("session/start", { ...start, profile: { kind: "named", profileId: "scheduled" } } as never);
      expect(calls.at(-1)!.params.deleteAfterCloseMs).toBeNull();
      expect(await refusal(as("operator").call("session/start", { ...start, deleteAfterCloseMs: 1 } as never))).toBeInstanceOf(GateRefusal);
    }
  });
});

describe("feature switches", () => {
  const within = (features: unknown, role: UniverseRole = "owner") =>
    universeClient(ctx, { ...universe, features }, { actorId: "alice", actions: universeActions([role]), mintsRegistrationKeys: true });
  const featureMethods = (prefix: string) =>
    (Object.keys(METHOD_ACTIONS) as (typeof OPERATIONS)[number][]).filter((method) => method.startsWith(prefix));

  it("refuse every bot method, for an admin too, in a universe that stored no switch", async () => {
    const calls = core();
    expect(featureMethods("bots/").length).toBeGreaterThan(0);
    for (const client of [as("owner"), within({}), within(null)]) {
      for (const method of featureMethods("bots/")) {
        const error = await refusal(client.call(method, {} as never));
        expect(error, method).toBeInstanceOf(GateRefusal);
        expect((error as GateRefusal).status, method).toBe(403);
      }
    }
    expect(calls).toHaveLength(0);
  });

  it("answer with the switch that is off, in the shape of every other gate refusal", async () => {
    core();
    const bots = await refusal(within({}).call("bots/list", {}));
    expect((bots as GateRefusal).message).toBe("Bots are turned off in this universe");
  });

  it("let bot methods through with Bots on", async () => {
    const calls = core();
    await within({ bots: true }).call("bots/list", {});
    expect(calls.map((call) => call.method)).toEqual(["bots/list"]);
  });

  it("treat stored switches it cannot read as nothing stored", async () => {
    const calls = core();
    for (const features of ["on", [true], { bots: "yes" }]) {
      expect(await refusal(within(features).call("bots/list", {}))).toBeInstanceOf(GateRefusal);
    }
    expect(calls).toHaveLength(0);
  });

  it("still hold a member to the method's role once the feature is on", async () => {
    const calls = core();
    const error = await refusal(within({ bots: true }, "viewer").call("bots/create", {} as never));
    expect((error as GateRefusal).message).toBe("universe permission required: createBot");
    await within({ bots: true }, "viewer").call("bots/list", {});
    expect(calls.map((call) => call.method)).toEqual(["bots/list"]);
  });

  it("leave every other method to its own rules", async () => {
    const calls = core();
    await within({}, "viewer").call("profiles/list", {});
    await within({ bots: false }, "viewer").call("session/list", { limit: 1 });
    expect(calls.map((call) => call.method)).toEqual(["profiles/list", "session/list"]);
  });
});

describe("trigger secrets", () => {
  const within = (role: UniverseRole) =>
    universeClient(ctx, { ...universe, features: { bots: true } }, { actorId: "alice", actions: universeActions([role]), mintsRegistrationKeys: true });
  const target = { botId: "triage", triggerId: "github" };

  it("let every member read a trigger and only operators read its secrets", async () => {
    const calls = core();
    for (const role of ["viewer", "contributor"] as const) {
      await within(role).call("bots/triggers/list", { botId: "triage" });
      await within(role).call("bots/triggers/read", target);
      const error = await refusal(within(role).call("bots/triggers/secrets/read", target));
      expect(error, role).toBeInstanceOf(GateRefusal);
      expect((error as GateRefusal).status, role).toBe(403);
      expect((error as GateRefusal).message, role).toBe("universe permission required: manageBot");
    }
    expect(calls.map((call) => call.method)).not.toContain("bots/triggers/secrets/read");
    for (const role of ["operator", "owner"] as const) {
      await within(role).call("bots/triggers/secrets/read", target);
    }
    expect(calls.filter((call) => call.method === "bots/triggers/secrets/read")).toHaveLength(2);
  });

  it("hold the methods that answer with secrets to the operator role too", () => {
    const leastRole = (method: string) => UNIVERSE_ROLES.find((role) => universeRoleAllows(role, METHOD_ACTIONS[method]!));
    expect(leastRole("bots/triggers/secrets/read")).toBe("operator");
    expect(leastRole("bots/triggers/put")).toBe("operator");
    expect(leastRole("bots/create")).toBe("operator");
    expect(leastRole("bots/triggers/read")).toBe("viewer");
    expect(leastRole("bots/triggers/list")).toBe("viewer");
  });

  it("give every method's action first to the role core recommends for it", () => {
    const manifest = JSON.parse(readFileSync(new URL("../../../crates/api/contract/http.json", import.meta.url), "utf8")) as { operations: Array<{ operationId: string; role?: UniverseRole; access?: { kind: string; action?: string } }> };
    for (const spec of manifest.operations.filter((operation) => operation.access?.kind === "universe")) {
      const action = METHOD_ACTIONS[spec.operationId]!;
      expect(action, spec.operationId).toBe(spec.access!.action);
      expect(UNIVERSE_ROLES.find((role) => universeRoleAllows(role, action)), spec.operationId).toBe(spec.role);
    }
  });
});

it("gates watch collections and forces the member's session visibility", async () => {
  const calls: { params: unknown; headers: Headers }[] = [];
  vi.stubGlobal("fetch", vi.fn(async (_url: unknown, init: RequestInit) => {
    expect(init.redirect).toBe("error");
    calls.push({ params: decodeHttpRequest(_url as string | Request | URL, init).params, headers: new Headers(init.headers) });
    return new Response("event: watch/reset\ndata: {}\n\n", { headers: { "content-type": "text/event-stream" } });
  }));
  const viewer = universeClient(ctx, { ...universe, features: { bots: false } }, { actorId: "alice", actions: universeActions(["viewer"]), mintsRegistrationKeys: true });
  await (await viewer.openWatch({ visibleTo: "bob" })).body!.cancel();
  await (await universeClient(ctx, { ...universe, features: { bots: true } }, { actorId: "carol", actions: universeActions(["owner"]), mintsRegistrationKeys: true }).openWatch()).body!.cancel();
  expect(calls[0]!.params).toEqual({ kinds: ["session", "environment", "workspace"], visibleTo: "alice" });
  expect(calls[1]!.params).toEqual({ kinds: ["session", "bot", "environment", "workspace"] });
  expect(calls[0]!.headers.get("x-lightspeed-actor")).toBe("alice");
  await expect(viewer.openWatch({ kinds: ["bot"] })).rejects.toBeInstanceOf(GateRefusal);
  expect(calls).toHaveLength(2);
});

describe("transcription ownership", () => {
  it.each(["viewer", "contributor", "operator", "owner"] as const)("does not expose another actor's draft to %s", async (role) => {
    const calls: string[] = [];
    vi.stubGlobal("fetch", vi.fn(async (_input: unknown, init: RequestInit) => {
      const request = decodeHttpRequest(_input as string | Request | URL, init); calls.push(request.method);
      return Response.json({ transcription: { transcriptionId: "draft", text: "private", createdBy: { kind: "actor", id: "bob" } } });
    }));
    await expect(as(role).call("transcriptions/read", { transcriptionId: "draft" })).rejects.toBeInstanceOf(GateRefusal);
    await expect(as(role).call("transcriptions/cancel", { transcriptionId: "draft" })).rejects.toBeInstanceOf(GateRefusal);
    expect(calls).not.toContain("transcriptions/cancel");
  });
  it("reads its own draft once and checks ownership before canceling", async () => {
    const calls: string[] = [];
    vi.stubGlobal("fetch", vi.fn(async (_input: unknown, init: RequestInit) => {
      const request = decodeHttpRequest(_input as string | Request | URL, init); calls.push(request.method);
      return Response.json({ transcription: { transcriptionId: "draft", createdBy: { kind: "actor", id: "alice" } } });
    }));
    await as("contributor").call("transcriptions/read", { transcriptionId: "draft" });
    await as("contributor").call("transcriptions/cancel", { transcriptionId: "draft" });
    expect(calls).toEqual(["transcriptions/read", "transcriptions/read", "transcriptions/cancel"]);
  });
});

describe("creator model choice", () => {
  const sessions = (shared: boolean, creator = "alice"): Record<string, Access> => ({
    s: { visibility: shared ? "universe" : "restricted", createdBy: { kind: "actor", id: creator } },
  });
  const run = (config: unknown) => ({ sessionId: "s", source: { type: "input", items: [] }, config }) as never;
  const put = (config: unknown, expectedConfigRevision: number | undefined = storedRevision) =>
    ({ sessionId: "s", config, ...(expectedConfigRevision === undefined ? {} : { expectedConfigRevision }) }) as never;

  for (const shared of [false, true]) {
    it(`lets a contributor change the model and effort of its own session, shared=${shared}`, async () => {
      const calls = core(sessions(shared));
      await as("contributor").call("session/runs/start", run({ model: { ...route, model: "gpt-large" }, generation: { reasoningEffort: "high" } }));
      expect(calls.at(-1)).toMatchObject({ method: "session/runs/start", params: { config: { model: { model: "gpt-large" } } } });
      await as("contributor").call("session/config/put", put({ ...storedConfig, model: { ...route, model: "gpt-large" } }));
      expect(calls.at(-1)).toMatchObject({ method: "session/config/put", params: { expectedConfigRevision: storedRevision } });
      await as("contributor").call("session/config/put", put({
        features: { vfs: {} }, generation: { maxOutputTokens: 4096, reasoningEffort: "high" }, model: storedConfig.model,
      }));
      expect(calls.at(-1)?.method).toBe("session/config/put");
    });
  }

  it("lets the effort be chosen where the session stored no generation defaults", async () => {
    const calls = core(sessions(false));
    const { generation: _generation, ...bare } = storedConfig;
    // The stored document keeps maxOutputTokens, so dropping the whole
    // generation section is a configuration change, not a model choice.
    expect(await refusal(as("contributor").call("session/config/put", put(bare)))).toBeInstanceOf(GateRefusal);
    await as("contributor").call("session/config/put", put({ ...storedConfig, generation: { maxOutputTokens: 4096 } }));
    expect(calls.at(-1)?.method).toBe("session/config/put");
  });

  it("pins a configuration replacement to the revision it checked", async () => {
    const calls = core(sessions(false));
    await as("contributor").call("session/config/put", put(storedConfig, undefined));
    expect(calls.at(-1)?.params.expectedConfigRevision).toBe(storedRevision);
    const stale = await refusal(as("contributor").call("session/config/put", put(storedConfig, storedRevision - 1)));
    expect((stale as GateRefusal).status).toBe(409);
  });

  it("refuses every other configuration change", async () => {
    const calls = core(sessions(false));
    for (const config of [
      undefined,
      "model",
      { ...storedConfig, features: {} },
      { ...storedConfig, limits: { maxTurns: 3 } },
      { ...storedConfig, generation: { reasoningEffort: "high", maxOutputTokens: 1 } },
      { ...storedConfig, generation: { reasoningEffort: "high", maxOutputTokens: 4096, processingTier: "flex" } },
      { ...storedConfig, generation: "high" },
      { ...storedConfig, generation: { ...storedConfig.generation, reasoningEffort: { tier: "high" } } },
      { ...storedConfig, model: { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude" } },
      { ...storedConfig, model: { ...route, apiKind: "openai:completions", model: "gpt-large" } },
    ]) {
      const error = await refusal(as("contributor").call("session/config/put", put(config)));
      expect((error as GateRefusal).status, JSON.stringify(config)).toBe(403);
    }
    expect(calls.every((call) => call.method === "session/read")).toBe(true);
    calls.length = 0;
    expect(await refusal(as("contributor").call("session/config/put", { sessionId: "s" } as never))).toBeInstanceOf(GateRefusal);
    expect(calls).toHaveLength(0);
  });

  it("refuses a model choice on an environment agent's session before calling core", async () => {
    const calls = core({ s: { visibility: "restricted", createdBy: { kind: "actor", id: "alice" }, engine: "external" } });
    for (const call of [
      () => as("contributor").call("session/runs/start", run({ generation: { reasoningEffort: "high" } })),
      () => as("contributor").call("session/config/put", put({ type: "external", generation: { reasoningEffort: "high" } })),
    ]) {
      const error = await refusal(call());
      expect((error as GateRefusal).status).toBe(403);
    }
    expect(calls.every((call) => call.method === "session/read")).toBe(true);
  });

  it("pins down edge cases of what counts as a model choice", async () => {
    const calls = core(sessions(false));
    const refused = [
      // An own `__proto__` key is data, not the prototype, so it is a change.
      () => as("contributor").call("session/config/put", put(JSON.parse(`{"__proto__":{"limits":{"maxTurns":1}},"model":${JSON.stringify(storedConfig.model)},"generation":${JSON.stringify(storedConfig.generation)},"features":{"vfs":{}}}`))),
      () => as("contributor").call("session/runs/start", run(JSON.parse(`{"generation":{"reasoningEffort":"high","__proto__":{"maxOutputTokens":1}}}`))),
      () => as("contributor").call("session/config/put", put(storedConfig, String(storedRevision) as never)),
    ];
    for (const attempt of refused) {
      const error = await refusal(attempt());
      expect(error, String(attempt)).toBeInstanceOf(GateRefusal);
    }
    calls.length = 0;
    // Leaving the model out keeps the current one; an empty override changes nothing.
    const { model: _model, ...withoutModel } = storedConfig;
    await as("contributor").call("session/config/put", put(withoutModel));
    await as("contributor").call("session/config/put", put({ ...storedConfig, model: null }));
    await as("contributor").call("session/runs/start", run({}));
    expect(calls.map((call) => call.method)).toEqual([
      "session/read", "session/config/put", "session/read", "session/config/put", "session/read", "session/runs/start",
    ]);
  });

  it("leaves other members' sessions to those who may configure them", async () => {
    const calls = core(sessions(true, "bob"));
    const change = { ...storedConfig, model: { ...route, model: "gpt-large" } };
    expect((await refusal(as("contributor").call("session/config/put", put(change))) as GateRefusal).status).toBe(403);
    expect((await refusal(as("contributor").call("session/runs/start", run({ model: change.model }))) as GateRefusal).status).toBe(403);
    expect(calls.every((call) => call.method === "session/read")).toBe(true);
    core(sessions(false, "bob"));
    expect((await refusal(as("contributor").call("session/config/put", put(change))) as GateRefusal).status).toBe(404);
    const viewer = core(sessions(false));
    expect((await refusal(as("viewer").call("session/config/put", put(change))) as GateRefusal).message).toBe("universe permission required: configureSession");
    expect(viewer).toHaveLength(0);
  });

  it("leaves operators' configuration unrestricted", async () => {
    const calls = core(sessions(true, "bob"));
    await as("operator").call("session/config/put", put({ limits: { maxTurns: 3 } }));
    await as("operator").call("session/runs/start", run({ limits: { maxTurns: 1 } }));
    expect(calls.map((call) => call.method)).toEqual(["session/read", "session/config/put", "session/read", "session/runs/start"]);
    expect(calls[1]!.params.expectedConfigRevision).toBe(storedRevision);
  });

  it("asks the HTTP proxy for the body of a contributor's configuration change", () => {
    expect(as("contributor").needsPolicyBody("session/config/put")).toBe(true);
    // An operator's too: the template lock refuses attaching a managed workspace with edit.
    expect(as("operator").needsPolicyBody("session/config/put")).toBe(true);
  });
});
