import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { createDemoStore } from "./fixtures";
import { createDemoRouter } from "./router";
import { activeRun } from "./engine";
import type { SessionRecord } from "./store";

/// The Software Factory sessions that are live when the demo opens: one
/// waiting on an approval, one that starts thinking at the first look at
/// the Sessions page and answers sooner once it is opened.

function boot() {
  const store = createDemoStore();
  const app = createDemoRouter(store);
  const universe = store.universeByHandle("software-factory")!;
  const base = `/api/ui/universes/${universe.universe.id}/sessions`;
  const call = (method: string, path = "", body?: unknown) => app.request(`${base}${path}`, {
    method, headers: { "content-type": "application/json" }, ...(body === undefined ? {} : { body: JSON.stringify(body) }),
  });
  return { universe, call };
}

beforeEach(() => {
  vi.useFakeTimers();
});
afterEach(() => vi.useRealTimers());

it("discovers an environment agent, starts it, and retains its reply on reopen", async () => {
  const store = createDemoStore();
  const universe = store.universeByHandle("software-factory")!;
  const environment = [...universe.environments.values()].find((item) => item.status === "ready")!;
  const app = createDemoRouter(store);
  const base = `/api/ui/universes/${universe.universe.id}`;
  const post = (path: string, body: unknown) => app.request(base + path, {
    method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body),
  });
  const catalog = await app.request(`${base}/environments/${environment.environmentId}/agents`);
  expect(await catalog.json()).toEqual({ agents: [{ agentId: "echo", displayName: "Echo agent", driver: "acp" }] });
  const engine = { type: "external", environmentId: environment.environmentId, agentId: "echo", cwd: "/work" };
  expect((await post("/sessions", { engine: { ...engine, agentId: "missing" } })).status).toBe(400);
  const started = await post("/sessions", { engine });
  expect(started.status).toBe(200);
  const session = await started.json();
  const config = { type: "external", options: {} };
  expect(session).toMatchObject({ engine: "external", externalAgentId: "echo", externalCwd: "/work", config, activeEnvironmentId: environment.environmentId });
  const listed = await (await app.request(base + "/sessions")).json();
  expect(listed.sessions).toContainEqual(expect.objectContaining({
    id: session.id, engine: "external", externalAgentId: "echo",
  }));
  const path = `/sessions/${session.id}`;
  expect(await (await app.request(base + path)).json()).toMatchObject({
    engine: "external", externalAgentId: "echo", activeEnvironmentId: environment.environmentId,
  });
  expect(await (await post(path + "/config/options", {})).json()).toEqual({ config, configRevision: 0, options: [], requiresConfirmation: false });
  const sent = await post(path + "/messages", { text: "canary", submissionId: "first" });
  expect(sent.status).toBe(200);
  const { run } = await sent.json();
  await vi.advanceTimersByTimeAsync(1_000);
  expect(await (await app.request(base + path + "/runs/" + run.id)).json()).toMatchObject({ status: "completed", outputText: "canary" });
  const history = await (await app.request(base + path + "/events")).json();
  expect(history.events).toEqual(expect.arrayContaining([
    expect.objectContaining({ kind: expect.objectContaining({ type: "externalSessionOpened", agentId: "echo" }) }),
    expect.objectContaining({ kind: { type: "externalEntriesCommitted", entries: [expect.objectContaining({
      kind: { type: "message", role: "user" }, text: "canary", source: { type: "runInput", runId: run.id, inputIndex: 0 },
    })] } }),
    expect.objectContaining({ kind: { type: "externalEntriesCommitted", entries: [expect.objectContaining({
      kind: { type: "message", role: "assistant" }, text: "canary", source: { type: "externalAgent", runId: run.id },
    })] } }),
  ]));
});

const reasoning = (session: SessionRecord) =>
  session.activeContext.entries.filter((entry) => entry.kind.type === "reasoningState").length;

it("opens with the release waiting on its Production deploy, which an approval lets through", async () => {
  const { universe, call } = boot();
  const release = universe.sessions.get("session-release-v2-14-1")!;
  const run = activeRun(release)!;
  expect(release.view.activity).toBe("waiting");
  expect(run.status).toBe("parked");
  expect(run.pendingInteractions).toHaveLength(1);
  // The session lists what its runs wait on: that is what the page shows.
  expect(release.view.pendingInteractions).toEqual(run.pendingInteractions);
  const subject = run.pendingInteractions![0]!.subject;
  expect(subject).toMatchObject({ kind: "mcpToolCall", serverId: "octopus", toolName: "deploy_release" });
  // The server it waits on is one that asks before every call.
  expect(universe.mcpServers.get("octopus")?.approval).toBe("always");

  const interactionId = run.pendingInteractions![0]!.interactionId;
  const response = await call("POST", `/${release.view.id}/interactions/respond`, { responses: [{ interactionId, action: "accept" }] });
  expect(response.status).toBe(200);
  expect(await response.json()).toEqual({ results: [{ interactionId, status: "responded" }] });
  await vi.advanceTimersByTimeAsync(10_000);
  expect(run.status).toBe("completed");
  expect(release.view.activity).toBe("idle");
});

it("holds the release when the deploy is rejected", async () => {
  const { universe, call } = boot();
  const release = universe.sessions.get("session-release-v2-14-1")!;
  const run = activeRun(release)!;
  const interactionId = run.pendingInteractions![0]!.interactionId;
  await call("POST", `/${release.view.id}/interactions/respond`, { responses: [{ interactionId, action: "decline" }] });
  await vi.advanceTimersByTimeAsync(10_000);
  expect(run.status).toBe("completed");
  expect(release.activeContext.entries.at(-1)?.text).toContain("Held.");
});

it("waits only on servers that ask for approval", () => {
  const { universe } = boot();
  for (const session of universe.sessions.values()) {
    for (const approval of session.view.pendingInteractions ?? []) {
      if (approval.subject.kind !== "mcpToolCall") continue;
      expect(universe.mcpServers.get(approval.subject.serverId)?.approval, session.view.id).toBe("always");
    }
  }
});

it("starts the auth session thinking at the first list and answers within half a minute", async () => {
  const { universe, call } = boot();
  const auth = universe.sessions.get("session-auth-middleware")!;
  const before = reasoning(auth);
  expect(auth.view.activity).toBe("idle");

  await call("GET", "?limit=50");
  expect(auth.view.activity).toBe("working");
  const run = activeRun(auth)!;
  // A second look does not start another run.
  await call("GET", "?limit=50");
  expect(auth.view.runs?.filter((summary) => summary.status === "running")).toHaveLength(1);

  await vi.advanceTimersByTimeAsync(30_000);
  expect(run.status).toBe("completed");
  expect(reasoning(auth)).toBe(before + 1);
});

it("starts and hurries the thinking session when it is opened first", async () => {
  const { universe, call } = boot();
  const auth = universe.sessions.get("session-auth-middleware")!;
  await call("GET", `/${auth.view.id}`);
  const run = activeRun(auth)!;
  expect(run.status).toBe("running");
  await vi.advanceTimersByTimeAsync(5_500);
  expect(run.status).toBe("completed");
  // Lists after that start nothing new.
  await call("GET", "?limit=50");
  expect(activeRun(auth)).toBeNull();
});

it("leaves the lineage lookup alone", async () => {
  const { universe, call } = boot();
  const auth = universe.sessions.get("session-auth-middleware")!;
  await call("GET", "?parent=session-flaky-scheduler");
  expect(auth.view.activity).toBe("idle");
});
