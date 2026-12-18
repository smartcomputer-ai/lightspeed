import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createDemoStore } from "./fixtures";
import { SOFTWARE_FACTORY_UNIVERSE_ID } from "./fixtures/software-factory";
import { respondInteractions, startRun } from "./engine";
import { debugTurn } from "./debug-commands";
import { foldQuestions } from "@/lib/sessions/questions";
import { sectionsByRun, type RunSection } from "@/lib/sessions/run-sections";
import { applyEvents, emptyTranscript } from "@/lib/sessions/transcript";
import { sessionSummary, type DemoStore, type SessionRecord, type UniverseState } from "./store";

/// Each command through a real demo store: a message is sent, time passes,
/// and the state the UI reads has changed.

let store: DemoStore;
let universe: UniverseState;
let session: SessionRecord;

beforeEach(() => {
  vi.useFakeTimers();
  store = createDemoStore();
  // As the demo entry does in debug mode.
  store.debug = debugTurn;
  universe = store.universe(SOFTWARE_FACTORY_UNIVERSE_ID)!;
  session = universe.sessions.get("session-flaky-scheduler")!;
});
afterEach(() => {
  vi.clearAllTimers();
  vi.useRealTimers();
});

const send = (text: string, target = session) => startRun(store, universe, target, { text });
const lastReply = (target = session) =>
  [...target.activeContext.entries].reverse().find((entry) => entry.kind.type === "message" && entry.kind.role === "assistant")?.text ?? "";

describe("demo debug commands", () => {
  it("answers debug messages like any other without debug mode", () => {
    store.debug = undefined;
    send("debug: long think");
    vi.advanceTimersByTime(5_000);
    expect(lastReply()).not.toContain("Done thinking");
  });

  it("leaves ordinary messages to the scripted reply", () => {
    send("Fix the flaky test");
    vi.advanceTimersByTime(20_000);
    expect(lastReply()).not.toContain("Debug commands");
  });

  it("reads the command after the prefix in any case and spacing, and lists the commands on help or an unknown one", () => {
    send("  DEBUG:   Help ");
    vi.advanceTimersByTime(5_000);
    expect(lastReply()).toContain("`debug: long think`");
    send("debug: fly");
    vi.advanceTimersByTime(5_000);
    expect(lastReply()).toContain("Unknown debug command `fly`");
  });

  it("keeps a long-think run thinking for 15 seconds before it answers", () => {
    const run = send("debug: long think");
    const before = session.activeContext.entries.length;
    vi.advanceTimersByTime(14_000);
    expect(run.status).toBe("running");
    expect(session.activeContext.entries.length).toBe(before);
    vi.advanceTimersByTime(2_000);
    expect(run.status).toBe("completed");
    expect(session.activeContext.entries.slice(before).map((entry) => entry.kind.type)).toEqual(["reasoningState", "message"]);
  });

  it.each([["accept", "Approved"], ["decline", "Rejected"]] as const)("parks on an approval and goes on once it is decided (%s)", (action, answer) => {
    const run = send("debug: approval");
    vi.advanceTimersByTime(5_000);
    expect(run.status).toBe("parked");
    expect(session.view.activity).toBe("waiting");
    const [pending] = run.pendingInteractions!;
    expect(pending).toMatchObject({ kind: "approval", blocking: true, subject: { kind: "mcpToolCall", toolName: "create_issue" } });
    expect(session.view.pendingInteractions).toEqual([pending]);
    // A message sent meanwhile waits behind the parked run.
    const queued = send("Anything else?");
    expect(queued.status).toBe("queued");

    expect(respondInteractions(store, universe, session, [{ interactionId: pending!.interactionId, action }]))
      .toEqual([{ interactionId: pending!.interactionId, status: "responded" }]);
    expect(run.status).toBe("running");
    expect(session.view.pendingInteractions).toEqual([]);
    vi.advanceTimersByTime(5_000);
    expect(run.status).toBe("completed");
    expect(session.activeContext.entries.some((entry) => entry.text?.startsWith(answer))).toBe(true);
  });

  it("leaves a question open after its run ends, and its answer starts a run", () => {
    const run = send("debug: question");
    vi.advanceTimersByTime(5_000);
    expect(run.status).toBe("completed");
    expect(session.view.activity).toBe("idle");
    const [question] = session.view.pendingInteractions!;
    expect(question).toMatchObject({ kind: "input", blocking: false, runId: run.id, subject: { kind: "question" } });
    expect(question!.interactionId).toMatch(/^interaction_[1-9][0-9]*$/);
    // As Codex asks: the agent's message states the question and its
    // options, then the form follows; the transcript shows it once.
    const requestedAt = session.events.findIndex((event) => event.kind.type === "interactionRequested");
    const statedAt = session.events.findIndex((event) => event.kind.type === "contextEntriesApplied"
      && event.kind.entries.some((entry) => entry.source?.type === "externalAgent" && entry.text?.startsWith(`${question!.fields![0]!.title}\n\n- Glider`)));
    expect(statedAt).toBeGreaterThanOrEqual(0);
    expect(statedAt).toBeLessThan(requestedAt);
    const shown = sectionsByRun(applyEvents(emptyTranscript(), session.events).entries, null);
    const asked = shown.find((section): section is RunSection => section.kind === "run" && section.runId === run.id)!;
    expect(asked.questions?.map((entry) => entry.status)).toEqual(["open"]);
    expect(asked.work.concat(asked.reply ?? []).some((entry) => entry.kind === "message" && entry.role === "assistant" && entry.text.includes("- Glider"))).toBe(false);

    const [result] = respondInteractions(store, universe, session, [{ interactionId: question!.interactionId, action: "accept", values: { answer: "Glider" } }]);
    expect(result).toMatchObject({ status: "responded", deliveredTo: expect.any(String) });
    expect(session.view.pendingInteractions).toEqual([]);
    vi.advanceTimersByTime(5_000);
    expect(lastReply()).toBe("Testing the Glider pattern next.");
    // The answer input names its question; the row shows the answer instead.
    const answered = session.runs.get(result!.status === "responded" ? result!.deliveredTo! : "")!;
    expect(answered.source).toMatchObject({ items: [{ type: "text", origin: `interaction:${question!.interactionId}` }] });
    const after = applyEvents(emptyTranscript(), session.events).entries;
    expect(after.find((entry) => entry.kind === "question")).toMatchObject({ status: "answered", values: { answer: "Glider" } });
    expect(foldQuestions(after).some((entry) => entry.kind === "message" && entry.origin?.startsWith("interaction:"))).toBe(false);
    expect(respondInteractions(store, universe, session, [{ interactionId: question!.interactionId, action: "accept" }]))
      .toMatchObject([{ status: "failed", failure: { kind: "unknown" } }]);
  });

  it("dismisses a question without starting a run", () => {
    send("debug: question");
    vi.advanceTimersByTime(5_000);
    const runs = session.runs.size;
    const [question] = session.view.pendingInteractions!;
    expect(respondInteractions(store, universe, session, [{ interactionId: question!.interactionId, action: "decline" }]))
      .toEqual([{ interactionId: question!.interactionId, status: "responded" }]);
    expect(session.runs.size).toBe(runs);
    expect(session.view.pendingInteractions).toEqual([]);
  });

  it.each([["failed", "failed"], ["timed out", "timedOut"], ["terminated", "terminated"], ["missing", "missing"]] as const)(
    "stops the workflow (%s)",
    (words, failure) => {
      send(`debug: stop ${words}`);
      vi.advanceTimersByTime(5_000);
      expect(session.view.executionFailure).toBe(failure);
      // The list and the watch stream read the summary: without the failure
      // there, the next live update would clear it from the open page.
      expect(sessionSummary(session).executionFailure).toBe(failure);
    },
  );

  it("closes the session after its reply", () => {
    send("debug: close");
    vi.advanceTimersByTime(5_000);
    expect(session.view.lifecycleStatus).toBe("closed");
  });

  it("fails the run with a provider error and no reply", () => {
    const run = send("debug: error");
    vi.advanceTimersByTime(5_000);
    expect(run.status).toBe("failed");
    expect(session.events.at(-1)?.kind).toMatchObject({ type: "runFailed", kind: "modelFailure" });
    expect(sessionSummary(session).lastRun).toMatchObject({ runId: run.id, status: "failed" });
  });

  it("queues follow-ups that run one after another", () => {
    const run = send("debug: queue 2");
    vi.advanceTimersByTime(4_500);
    const runs = [...session.runs.values()];
    // The debug run ends as its reply lands; the first follow-up starts, the second waits.
    expect(run.status).toBe("completed");
    expect(runs.slice(-2).map((queued) => queued.status)).toEqual(["running", "queued"]);
    vi.advanceTimersByTime(30_000);
    expect(run.status).toBe("completed");
    expect(lastReply()).toBe("Follow-up 2 done.");
  });

  it("delegates to sub-agents that work and finish on their own", () => {
    send("debug: subagents 2");
    vi.advanceTimersByTime(4_000);
    const children = [...universe.sessions.values()].filter((child) => child.view.origin?.parentSessionId === session.view.id && child.view.displayName?.startsWith("Debug"));
    expect(children).toHaveLength(2);
    expect(children.every(child => sessionSummary(child).displayNameSource === "system")).toBe(true);
    expect(children.every((child) => child.view.activity === "working")).toBe(true);
    vi.advanceTimersByTime(20_000);
    expect(children.every((child) => child.view.activity === "idle")).toBe(true);
  });

  it("sets the status of the session's environment", () => {
    const ci = universe.sessions.get("session-ci-slow") ?? [...universe.sessions.values()].find((candidate) => candidate.view.activeEnvironmentId);
    const environment = universe.environments.get(ci!.view.activeEnvironmentId!)!;
    send("debug: env failed", ci);
    vi.advanceTimersByTime(5_000);
    expect(environment.status).toBe("failed");
    send("debug: env ready", ci);
    vi.advanceTimersByTime(5_000);
    expect(environment.status).toBe("ready");
  });

  it("puts this session's bot in a state, adds waiting events and a failed one", () => {
    const record = universe.bots.get("ci-watch")!;
    const main = universe.sessions.get(record.state.mainSessionId)!;
    send("debug: bot paused", main);
    vi.advanceTimersByTime(5_000);
    expect(record.bot.enabled).toBe(false);

    send("debug: bot attention", main);
    vi.advanceTimersByTime(5_000);
    expect(record.bot.enabled).toBe(true);
    expect(record.state.controllerStatus).toBe("degraded");

    send("debug: bot events 4", main);
    vi.advanceTimersByTime(5_000);
    expect(record.events.filter((event) => event.outcome == null)).toHaveLength(4);

    send("debug: bot failed", main);
    vi.advanceTimersByTime(5_000);
    expect(record.events.at(-1)?.outcome).toBe("runFailed");

    send("debug: bot closed", main);
    vi.advanceTimersByTime(5_000);
    expect(record.bot.closedAtMs).not.toBeNull();
  });

  it("says so when a bot command is sent outside a bot's sessions", () => {
    send("debug: bot paused");
    vi.advanceTimersByTime(5_000);
    expect(lastReply()).toContain("not one of a bot's sessions");
  });
});
