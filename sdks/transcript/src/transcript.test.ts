import { describe, expect, it } from "vitest";
import type { SessionEventView as SessionEvent, ContextEntryView as SessionItem } from "@lightspeed-ai/sdk";
import type { ToolItemStatus } from "@lightspeed-ai/sdk";
import {
  applyEvents,
  emptyTranscript,
  formatDuration,
  formatTokens,
  isFailedToolCall,
  mediaByHandle,
  mediaHandleFor,
  reconcileRuns,
  runFailureText,
  runInProgress,
  type TranscriptEntry,
  type TranscriptRunSummary,
} from "./transcript.js";
import type { RunSummaryView as SessionRunView } from "@lightspeed-ai/sdk";
import { TranscriptWindow } from "./transcript-window.js";
import { sectionsByRun, type RunSection } from "./run-sections.js";

type EventKind = SessionEvent["kind"];

/// A window also stamps message times and authors, which a bare fold of the
/// same events does not; compare everything else.
function plain<T>(value: T): T {
  if (Array.isArray(value)) return value.map(plain) as T;
  if (!value || typeof value !== "object" || value instanceof Map || value instanceof Set) return value;
  return Object.fromEntries(Object.entries(value)
    .filter(([key]) => key !== "sentAtMs" && key !== "author")
    .map(([key, nested]) => [key, plain(nested)])) as T;
}
type EventInput<T extends EventKind["type"]> =
  & { type: T }
  & Partial<Omit<Extract<EventKind, { type: T }>, "type">>;

const event = <T extends EventKind["type"]>(
  seq: number,
  kind: EventInput<T>,
  observedAtMs = seq,
): SessionEvent => ({
  cursor: { seq },
  observedAtMs,
  joins: {},
  sessionId: "session-test",
  kind: {
    runId: "run-test",
    turnId: "turn-test",
    batchId: "batch-1",
    source: { type: "input", entries: [] },
    baseRevision: seq - 1,
    revision: seq,
    ...kind,
  } as unknown as Extract<EventKind, { type: T }>,
});

/// An external agent's entry in the shape the projection commits it.
const agentEntry = (
  id: string,
  kind: SessionItem["kind"],
  extra: Omit<Partial<SessionItem>, "id" | "kind"> = {},
  runId = "run-1",
): SessionItem => ({
  id, kind, content: { blobRef: `sha256:${id}`, mime: "text/plain", providerKind: null },
  source: { type: "externalAgent", runId }, ...extra,
});
const committed = (seq: number, entries: SessionItem[], runId = "run-1"): SessionEvent => ({
  ...event(seq, { type: "externalEntriesCommitted", entries }), joins: { runId },
});
const toolStep = (status: ToolItemStatus, durationMs?: number) => ({
  summary: { group: "explore" as const, verb: "Read", target: "README.md" },
  toolName: "Read file", status, isError: status === "failed", ...(durationMs !== undefined ? { durationMs } : {}),
});

it("shows an external agent note delivery warning once without adding a message for ordinary dispatch", () => {
  const warning = "One agent note is waiting for a prompt with more room.";
  const dispatched = (seq: number, agentMessageWarning?: string) => event(seq, {
    type: "externalAgentDiagnostic", instanceId: "instance-1",
    diagnostic: { type: "commandDispatched", operationId: "prompt", ...(agentMessageWarning ? { agentMessageWarning } : {}) },
  });
  const deferred = dispatched(2, warning);
  const state = applyEvents(emptyTranscript(), [dispatched(1), deferred, deferred]);
  expect(state.entries).toEqual([{ kind: "marker", key: "evt-2", text: warning, tone: "muted" }]);
});

it("marks a lost external conversation and refreshes the session", () => {
  const state = applyEvents(emptyTranscript(), [event(4, { type: "externalConversationLost", reason: "the environment was reset" })]);
  expect(state.entries).toMatchObject([{ kind: "marker", tone: "error", text: expect.stringContaining("the environment was reset") }]);
  expect(state.runRevision).toBe(1);
});

it("renders committed external steering once in the targeted run when reopening history", () => {
  const steer = {
    ...event(2, { type: "runSteeringAccepted", runId: "run-1", steeringId: "s1", input: [] }),
    joins: { runId: "run-1", submissionId: "submit-1" },
  };
  const input = committed(3, [agentEntry("item_3_0", { type: "message", role: "user" }, {
    text: "Focus on tests", source: { type: "steering", runId: "run-1", steeringId: "s1", inputIndex: 0 },
  })]);
  const state = applyEvents(emptyTranscript(), [steer, input, steer, input]);
  expect(state.steeringBySubmission.get("submit-1")).toBe("s1");
  expect(state.entries).toMatchObject([{ kind: "message", role: "user", runId: "run-1",
    text: "Focus on tests", steering: true, steeringId: "s1" }]);
});

it.each([undefined, 0, 37])("folds external entries with the shared entry and tool paths (duration %s)", (durationMs) => {
  const longReply = "After ".repeat(1200);
  const result = applyEvents(emptyTranscript(), [
    committed(1, [agentEntry("i-1-text", { type: "message", role: "assistant" }, { text: "Before" })]),
    committed(2, [agentEntry("i-2-text", { type: "reasoningState" }, { text: "Checking" })]),
    committed(3, [agentEntry("i-3-call", { type: "toolCall", callId: "i-3-call", name: "Read file" }, {
      text: "{}", display: toolStep("requested"),
    })]),
    committed(4, [agentEntry("i-3-result", { type: "toolResult", callId: "i-3-call", isError: false }, {
      text: "done", display: toolStep("succeeded", durationMs),
    })]),
    committed(5, [agentEntry("i-5-text", { type: "message", role: "assistant" }, { text: longReply })]),
    event(6, { type: "runCompleted", runId: "run-1", output: { blobRef: "sha256:i-5-text", mime: "text/plain", providerKind: null } }),
  ]);
  expect(result.entries).toMatchObject([
    { kind: "message", key: "i-1-text", text: "Before", external: true, runId: "run-1" },
    { kind: "reasoning", key: "i-2-text", text: "Checking" },
    { kind: "tool-group", key: "i-3-call", calls: [{
      callId: "i-3-call", external: true, toolName: "Read file", status: "succeeded", argumentsJson: "{}", output: "done",
      display: { verb: "Read", target: "README.md" }, ...(durationMs !== undefined ? { durationMs } : {}),
    }] },
    { kind: "message", key: "i-5-text", text: longReply },
    { kind: "run-summary", outputContentRef: "sha256:i-5-text" },
  ]);
});

describe("external assistant replies", () => {
  const runId = "run-1";
  const assistant = (seq: number, text: string) => committed(seq, [agentEntry(`i-${seq}-text`, { type: "message", role: "assistant" }, { text })]);
  const output = (seq: number) => ({ blobRef: `sha256:i-${seq}-text`, mime: "text/plain", providerKind: null });
  const done = event(5, { type: "runCompleted", runId, output: output(4) });
  const tool = committed(3, [agentEntry("i-3-call", { type: "toolCall", callId: "i-3-call", name: "Read file" }, {
    display: toolStep("running"),
  })]);
  const sections = (window: TranscriptWindow) => sectionsByRun(window.state.entries, window.state.activeRun);

  it("applies each committed entry once across overlapping event pages", () => {
    const first = assistant(2, "Hello");
    const state = applyEvents(emptyTranscript(), [first]);
    const next = applyEvents(state, [first, assistant(3, "again")]);
    expect(next.entries).toMatchObject([{ key: "i-2-text", text: "Hello" }, { key: "i-3-text", text: "again" }]);
    expect(state.entries).toHaveLength(1);
  });

  it("keeps interim messages in activity and selects the recorded output on completion, reload, and history prepend", () => {
    const start = event(1, { type: "runStarted", runId });
    const first = assistant(2, "Looking");
    const last = assistant(4, "Answer from the agent");
    const window = new TranscriptWindow();
    window.append([start, first, tool]);
    expect((sections(window)[0] as RunSection).reply).toBeUndefined();
    window.append([tool, last, done]);
    const expected = [{ live: false, work: [{ text: "Looking" }, { kind: "tool-group" }], reply: { text: "Answer from the agent" } }];
    expect(sections(window)).toMatchObject(expected);
    const recent = new TranscriptWindow();
    recent.append([done]);
    expect((sections(recent)[0] as RunSection).reply).toBeUndefined();
    recent.prepend([last, done]);
    expect(sections(recent)).toMatchObject([{ reply: { text: "Answer from the agent" } }]);
    recent.prepend([start, first, tool, last]);
    expect(sections(recent)).toMatchObject(expected);
    const reopened = new TranscriptWindow();
    reopened.append([start, first, tool, last, done]);
    expect(sections(reopened)).toEqual(sections(window));
  });

  const unfinished = { kind: "message", role: "assistant", text: "Working…" };
  it.each([
    ["trailing work", [tool, event(5, { type: "runCompleted", runId })], [unfinished, { kind: "tool-group", key: "i-3-call" }]],
    ["failure", [event(3, { type: "runFailed", runId, kind: "agentInterrupted", message: "Lost process" })], [unfinished]],
    ["cancellation", [event(3, { type: "runCancelled", runId })], [unfinished]],
  ] as const)("keeps an unfinished assistant message in activity after %s", (_reason, tail, work) => {
    const window = new TranscriptWindow();
    window.append([event(1, { type: "runStarted", runId }), assistant(2, "Working…"), ...tail]);
    const section = sections(window)[0] as RunSection;
    expect(section.reply).toBeUndefined();
    expect(section.work).toMatchObject(work);
  });
});

it("shows an external prompt from its committed input and keeps queued prompts out of history", () => {
  const accepted = event(1, { type: "runAccepted", runId: "run-1", source: { type: "input", entries: [{
    kind: { type: "message", role: "user" }, preview: "Check the build", content: { blobRef: "sha256:input" },
  }] } });
  const input = committed(3, [agentEntry("item_3_0", { type: "message", role: "user" }, {
    text: "Check the build", content: { blobRef: "sha256:input", mime: "text/plain", providerKind: null },
    source: { type: "runInput", runId: "run-1", inputIndex: 0 },
  })]);
  const window = new TranscriptWindow();
  window.append([event(2, { type: "runStarted", runId: "run-1" }), input]);
  window.prepend([accepted]);
  expect(window.state.entries).toEqual([expect.objectContaining({
    kind: "message", role: "user", runId: "run-1", text: "Check the build",
  })]);
  const queued = new TranscriptWindow();
  queued.append([accepted, event(2, { type: "runCancelled", runId: "run-1" })]);
  expect(queued.state.entries).toEqual([]);
});

const item = (
  id: string,
  kind: SessionItem["kind"],
  extra: Omit<Partial<SessionItem>, "id" | "kind"> = {},
): SessionItem => ({ id, kind, content: { blobRef: `sha256:${id}`, mime: null, providerKind: null }, ...extra });

const runView = (
  id: string,
  status: SessionRunView["status"],
  text = "",
): SessionRunView => ({
  id,
  status,
  acceptedAtMs: 0,
  source: { type: "input", preview: text || null, previewTruncated: false },
});

const pendingApproval: NonNullable<SessionRunView["pendingInteractions"]>[number] = {
  interactionId: "interaction_1",
  runId: "run_1",
  kind: "approval",
  blocking: true,
  requestedAtMs: 3,
  subject: {
    kind: "mcpToolCall", serverId: "mail", serverLabel: "Mail", toolName: "send",
    argumentsRef: "sha256:args", argumentsPreview: "{}",
  },
};

const pendingQuestion: NonNullable<SessionRunView["pendingInteractions"]>[number] = {
  interactionId: "interaction_2",
  runId: "run_1",
  kind: "input",
  blocking: false,
  requestedAtMs: 4,
  subject: { kind: "question", message: "Which pattern?" },
  fields: [{ id: "answer", input: { type: "choice", options: [{ value: "Glider" }], allowOther: true } }],
};

describe("transcript history windows", () => {
  it("keeps completion output identity across live pages, missing output, and prepended history", () => {
    const message = (id: string, turnId: string): SessionItem => item(id, { type: "message", role: "assistant" }, {
      text: "Same answer", source: { type: "assistantOutput", runId: "run-test", turnId },
      content: { blobRef: "sha256:answer", providerKind: "openai.completions.message" },
    });
    const reasoning = item("thinking", { type: "reasoningState" }, {
      text: "A visible plan", source: { type: "reasoning", runId: "run-test", turnId: "t2" },
      content: { blobRef: "sha256:thinking", providerKind: "openai.completions.reasoning_state" },
    });
    const events = [
      event(1, { type: "runStarted" }),
      event(2, { type: "contextEntriesApplied", entries: [message("interim", "t1")] }),
      event(3, { type: "contextEntriesApplied", entries: [message("answer", "t2")] }),
      event(4, { type: "contextEntriesApplied", entries: [reasoning] }),
      event(5, { type: "runCompleted", output: { blobRef: "sha256:answer" } }),
    ];
    const section = (window: TranscriptWindow) => sectionsByRun(window.state.entries, window.state.activeRun)[0] as RunSection;
    const live = new TranscriptWindow();
    live.append(events.slice(0, 3));
    expect(section(live).reply).toBeUndefined();
    live.append(events.slice(3, 4));
    expect(section(live).work.map((entry) => entry.key)).toEqual(["interim", "thinking", "answer"]);
    live.append(events.slice(4));
    expect(section(live).reply?.key).toBe("answer");
    expect(section(live).work.map((entry) => entry.key)).toEqual(["interim", "thinking"]);

    const history = new TranscriptWindow();
    history.append(events.slice(3));
    expect(section(history).reply).toBeUndefined();
    history.prepend(events.slice(2, 3));
    expect(section(history).reply?.key).toBe("answer");
    history.prepend(events.slice(0, 2));
    expect(section(history)).toEqual(section(live));
    expect(plain(history.state.entries)).toEqual(applyEvents(emptyTranscript(), events).entries);
  });
  it("retains the completion entry when a newer session snapshot arrives before its event", () => {
    const window = new TranscriptWindow();
    window.append([event(1, { type: "runStarted" })]);
    window.reconcile([runView("run-test", "completed")]);
    window.append([event(2, { type: "runCompleted" })]);
    window.append([event(2, { type: "runCompleted" })]);
    expect(window.state.entries).toMatchObject([{ kind: "run-summary", key: "evt-2", status: "completed", durationMs: 1 }]);
  });
  it.each(["before acceptance", "after acceptance"])("hides queue removal when cancellation is reconciled %s", (timing) => {
    const window = new TranscriptWindow();
    window.append([
      event(2, { type: "runStarted", runId: "active" }),
      event(3, { type: "contextEntriesApplied", entries: [
        item("ask", { type: "message", role: "user" }, { text: "Work", source: { type: "runInput", runId: "active", inputIndex: 0 } }),
      ] }),
    ]);
    const accepted = event(4, { type: "runAccepted", runId: "queued" });
    if (timing === "after acceptance") window.append([accepted]);
    window.reconcile([runView("queued", "cancelled")]);
    window.append([accepted, event(5, { type: "runCancelled", runId: "queued" })]);
    expect(window.state.activeRun?.runId).toBe("active");
    expect(window.state.entries).toMatchObject([{ kind: "message", text: "Work" }]);
    expect(sectionsByRun(window.state.entries, window.state.activeRun)).toMatchObject([
      { kind: "run", runId: "active", live: true, work: [] },
    ]);
    window.append([
      event(6, { type: "runSteeringAccepted", runId: "active" }),
      event(7, { type: "contextEntriesApplied", entries: [
        item("steer", { type: "message", role: "user" }, {
          text: "sleep 10", source: { type: "steering", runId: "active", steeringId: "steering_1", inputIndex: 0 },
        }),
      ] }),
      event(8, { type: "runCompleted", runId: "active" }),
    ]);
    const sections = sectionsByRun(window.state.entries, null);
    expect(sections).toMatchObject([{
      runId: "active", work: [{ kind: "message", text: "sleep 10", steering: true }], summary: { status: "completed" },
    }]);
    window.prepend([event(1, { type: "runAccepted", runId: "active" })]);
    expect(plain(sectionsByRun(window.state.entries, null))).toEqual(plain(sections));
  });
  it("keeps queued cancellation hidden across partial history rebuilds", () => {
    const window = new TranscriptWindow();
    window.reconcile([runView("queued", "cancelled")]);
    window.append([event(5, { type: "runCancelled", runId: "queued" })]);
    window.prepend([event(4, { type: "runSteeringAccepted", runId: "active" })]);
    expect(window.state.entries).toEqual([]);
  });
  it("still shows a real cancellation when the run started before the snapshot", () => {
    const window = new TranscriptWindow();
    window.append([event(1, { type: "runAccepted" })]);
    window.reconcile([{ ...runView("run-test", "cancelled"), startedAtMs: 2 }]);
    window.append([event(2, { type: "runStarted" }), event(5, { type: "runCancelled" })]);
    expect(window.state.entries).toMatchObject([
      { kind: "run-summary", runId: "run-test", status: "cancelled", durationMs: 3 },
    ]);
  });
  it("renders a result whose call began before the window, then hydrates it without regressing live controls", () => {
    const events = [
      event(1, { type: "runStarted" }),
      event(2, { type: "contextEntriesApplied", entries: [item("input", { type: "message", role: "user" }, { text: "Do work" })] }),
      event(3, { type: "toolBatchStarted", calls: [{ callId: "call", toolName: "exec_command", toolId: "env.run_process", argumentsRef: "sha256:args", arguments: '{"command":"pwd"}' }] }),
      event(4, { type: "toolCallCompleted", callId: "call", status: "succeeded" }),
      event(5, { type: "contextEntriesApplied", entries: [item("result", { type: "toolResult", callId: "call", isError: false }, {
        text: "/workspace", source: { type: "tool", runId: "run-test", turnId: "turn-test", batchId: "batch-1" },
      })] }),
      event(6, { type: "runCompleted" }),
    ];
    const window = new TranscriptWindow();
    window.append(events.slice(4));
    const initial = window.state.entries[0]!;
    expect(initial).toMatchObject({ kind: "tool-group", calls: [{ output: "/workspace", continuation: true }] });
    const revision = window.state.runRevision;
    window.prepend(events.slice(2, 4));
    expect(window.state.entries[0]).toMatchObject({ key: initial.key, calls: [{ toolName: "exec_command", output: "/workspace", status: "succeeded" }] });
    window.prepend(events.slice(0, 2));
    expect(window.state.activeRun).toBeNull();
    expect(window.state.runRevision).toBe(revision);
    expect(window.state.runPhases.get("run-test")).toBe("terminal");
    expect(plain(window.state.entries)).toEqual(applyEvents(emptyTranscript(), events).entries);
    window.prepend(events); // Overlapping retries neither duplicate nor count usage twice.
    expect(window.state.entries).toHaveLength(3);
  });

  it("does not report partial token totals as a complete run summary", () => {
    const window = new TranscriptWindow();
    window.append([event(5, { type: "turnGenerationCompleted", usage: { inputTokens: 200, outputTokens: 20 } })]);
    window.reconcile([{ ...runView("run-test", "running"), startedAtMs: 1 }]);
    window.append([event(6, { type: "runCompleted" })]);
    expect(window.state.entries.at(-1)).toMatchObject({ kind: "run-summary", durationMs: 5, contextTokens: 200, usage: undefined, usageComplete: false });
    window.prepend([event(4, { type: "turnPlanned" })]);
    expect(window.state.entries.at(-1)).toMatchObject({ durationMs: 5, contextTokens: 200, usage: undefined, usageComplete: false });
    window.prepend([
      event(1, { type: "runStarted" }),
      event(2, { type: "turnGenerationCompleted", usage: { inputTokens: 100, outputTokens: 10 } }),
    ]);
    expect(window.state.entries.at(-1)).toMatchObject({ contextTokens: 200, usage: { inputTokens: 300, outputTokens: 30, modelCalls: 2 }, usageComplete: true });
  });

  it("can reconstruct a single run spanning more than the old catch-up cap", () => {
    const events = [event(1, { type: "runStarted" }), ...Array.from({ length: 10_500 }, (_, index) =>
      event(index + 2, { type: "contextEntriesApplied", entries: [item(`message-${index}`, { type: "message", role: "assistant" }, { text: `Reply ${index}` })] })),
      event(10_502, { type: "runCompleted" })];
    const window = new TranscriptWindow();
    window.append(events.slice(-500));
    expect(window.state.entries.some((entry) => entry.key === "message-10499")).toBe(true);
    for (let end = events.length - 500; end > 0; end -= 500) window.prepend(events.slice(Math.max(0, end - 500), end));
    expect(plain(window.state.entries)).toEqual(applyEvents(emptyTranscript(), events).entries);
  });
});

describe("session transcript traces", () => {
  it.each(["context first", "batch first"])("keeps registry IDs separate from model names (%s)", (order) => {
    const calls = [
      { callId: "responses", toolId: "env.run_process", toolName: "exec_command", argumentsRef: "sha256:args-1" },
      { callId: "anthropic", toolId: "env.run_process", toolName: "Bash", argumentsRef: "sha256:args-2" },
      { callId: "external", toolId: "custom_function", toolName: "custom_function", argumentsRef: "sha256:args-3" },
      { callId: "unavailable", toolName: "unknown_alias", argumentsRef: "sha256:args-4" },
    ];
    const batch = { type: "toolBatchStarted" as const, calls };
    const context = {
      type: "contextEntriesApplied" as const,
      entries: calls.map((call) => item(`entry-${call.callId}`, {
        type: "toolCall", callId: call.callId, name: call.toolName,
      })),
    };
    const ordered = order === "context first" ? [context, batch] : [batch, context];
    const events = [
      ...ordered.map((kind, i) => event(i + 1, kind)),
      event(3, {
        type: "contextEntriesApplied",
        entries: calls.map((call) => item(`result-${call.callId}`, {
          type: "toolResult", callId: call.callId, isError: call.callId === "unavailable",
        }, { text: call.callId === "unavailable" ? "Tool unavailable" : "done" })),
      }),
      event(4, { type: "toolBatchCompleted" }),
    ];
    const state = applyEvents(emptyTranscript(), events);
    const streamed = events.reduce((previous, next) => applyEvents(previous, [next]), emptyTranscript());
    expect(streamed.entries).toEqual(state.entries);
    expect(state.entries).toHaveLength(1);
    expect(state.entries[0]).toMatchObject({
      kind: "tool-group",
      status: "completedWithErrors",
      calls: calls.map(({ callId, toolName, ...rest }) => ({
        callId,
        toolId: "toolId" in rest ? rest.toolId : undefined,
        toolName,
        status: callId === "unavailable" ? "failed" : "succeeded",
      })),
    });
  });

  it("keeps full messages and blob references for truncated tool results", () => {
    const text = "A full message 🦀. ".repeat(700);
    const state = applyEvents(emptyTranscript(), [
      event(1, {
        type: "contextEntriesApplied",
        entries: [
          item("message", { type: "message", role: "assistant" }, {
            text,
            content: { blobRef: "sha256:message", mime: "application/json", providerKind: "anthropic.messages.text_blocks" },
          }),
          item("tool", { type: "toolCall", callId: "call", name: "read_file" }),
          item("result", { type: "toolResult", callId: "call", isError: false }, {
            text: "result preview",
            textTruncated: true,
          }),
        ],
      }),
    ]);

    expect(state.entries[0]).toMatchObject({
      kind: "message",
      text,
    });
    expect(state.entries[1]).toMatchObject({
      kind: "tool-group",
      calls: [{
        output: "result preview",
        outputContentRef: "sha256:result",
        outputTruncated: true,
      }],
    });
  });

  it("keeps readable reasoning summaries and hides opaque continuation state", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, {
        type: "contextEntriesApplied",
        entries: [
          item("reasoning-visible", { type: "reasoningState" }, {
            preview: "**Inspecting the code**\n\nI need to read the reducer first.",
          }),
          item("reasoning-opaque", { type: "reasoningState" }, {
            preview: "reasoning state rs_123",
          }),
        ],
      }),
    ]);

    expect(state.entries).toEqual([
      {
        kind: "reasoning",
        key: "reasoning-visible",
        text: "**Inspecting the code**\n\nI need to read the reducer first.",
      },
    ]);
  });

  it("uses full projected reasoning text instead of its preview", () => {
    const text = "Complete projected reasoning 🦀. ".repeat(700) + "Done.";
    const content = { blobRef: "sha256:reasoning", mime: "application/json", providerKind: "anthropic.messages.thinking" };
    const state = applyEvents(emptyTranscript(), [event(1, {
      type: "contextEntriesApplied",
      entries: [item("reasoning", { type: "reasoningState" }, {
        content, preview: "short preview", text,
      })],
    })]);
    expect(state.entries).toEqual([{
      kind: "reasoning", key: "reasoning", text, providerKind: content.providerKind,
    }]);
  });

  it("renders citations projected on an assistant message", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, {
        type: "contextEntriesApplied",
        entries: [
          item("answer", { type: "message", role: "assistant" }, {
            text: "A sourced answer.",
            citations: [{
              url: "https://example.com/source",
              title: "Example source",
              citedText: "A sourced answer",
            }],
          }),
          item("search-result", { type: "providerOpaque" }),
        ],
      }),
    ]);

    expect(state.entries).toEqual([{
      kind: "message",
      key: "answer",
      role: "assistant",
      text: "A sourced answer.",
      contentRef: "sha256:answer",
      citations: [{
        url: "https://example.com/source",
        title: "Example source",
        citedText: "A sourced answer",
      }],
    }]);
  });

  it("ignores opaque entries that carry no display", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, {
        type: "contextEntriesApplied",
        entries: [
          item("answer", { type: "message", role: "assistant" }, {
            text: "A fetched answer.",
            citations: [{
              url: "https://example.com/fetched",
              title: "Fetched source",
              citedText: "A fetched answer",
            }],
          }),
          item("server-tool-use", { type: "providerOpaque" }),
          item("server-tool-result", { type: "providerOpaque" }),
        ],
      }),
    ]);

    expect(state.entries).toEqual([{
      kind: "message",
      key: "answer",
      role: "assistant",
      text: "A fetched answer.",
      contentRef: "sha256:answer",
      citations: [{
        url: "https://example.com/fetched",
        title: "Fetched source",
        citedText: "A fetched answer",
      }],
    }]);
  });

  it.each(["openai.responses.compaction", "anthropic.messages.compaction"])("shows %s once across repeated context events without its payload", (providerKind) => {
    const compacted = item("native-compaction", { type: "providerOpaque" }, {
      content: {
        blobRef: "sha256:compaction",
        mime: "application/json",
        providerKind,
      },
      text: '{"encrypted_content":"hidden-encrypted-payload"}',
      preview: "hidden-encrypted-preview",
    });
    const events = [
      event(1, { type: "contextEntriesApplied", entries: [compacted] }),
      event(2, { type: "contextKeyPrefixReplaced", entries: [compacted] }),
    ];
    const state = applyEvents(emptyTranscript(), events);
    const streamed = events.reduce((previous, next) => applyEvents(previous, [next]), emptyTranscript());
    expect(streamed.entries).toEqual(state.entries);
    expect(state.entries).toEqual([{
      kind: "marker", key: "native-compaction", text: "context compacted", tone: "muted",
    }]);
    expect(JSON.stringify(state.entries)).not.toContain("hidden-encrypted");
  });

  it("preserves the standalone compaction marker", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "contextCompactionFinished", status: "succeeded" }),
    ]);
    expect(state.entries).toEqual([{
      kind: "marker", key: "evt-1", text: "context compacted", tone: "muted",
    }]);
  });

  it("preserves opaque tool displays while hiding unrelated opaque payloads", () => {
    const state = applyEvents(emptyTranscript(), [event(1, {
      type: "contextEntriesApplied",
      entries: [
        item("search", { type: "providerOpaque" }, {
          display: {
            toolName: "web_search", status: "succeeded",
            arguments: "query", output: "search result", isError: false,
            summary: { group: "explore", verb: "Search", target: "query" },
          },
        }),
        item("unrelated", { type: "providerOpaque" }, {
          content: {
            blobRef: "sha256:unrelated", mime: "application/json",
            providerKind: "unrelated.compaction",
          },
          text: "hidden opaque text", preview: "context compacted",
        }),
      ],
    })]);
    expect(state.entries).toHaveLength(1);
    expect(state.entries[0]).toMatchObject({
      kind: "tool-group", key: "search", status: "succeeded",
      calls: [{
        callId: "search", toolName: "web_search", status: "succeeded",
        argumentsJson: "query", output: "search result", isError: false,
      }],
    });
  });

  it("merges context calls, batch metadata, results, and status into one group", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, {
        type: "contextEntriesApplied",
        entries: [
          item("tool-a", { type: "toolCall", callId: "call-a", name: "read_file" }),
          item("tool-b", { type: "toolCall", callId: "call-b", name: "exec_command" }),
        ],
      }),
      event(2, {
        type: "toolBatchStarted",
        batchId: "batch-1",
        calls: [
          {
            callId: "call-a",
            toolName: "read_file",
            argumentsRef: "sha256:args-a",
            arguments: "{\"path\":\"README.md\"}",
            display: { group: "explore", verb: "Read", target: "README.md" },
          },
          {
            callId: "call-b",
            toolName: "exec_command",
            argumentsRef: "sha256:args-b",
            arguments: "{\"argv\":[\"git\",\"status\"]}",
            display: { group: "execute", verb: "Run", target: "git status" },
          },
        ],
      }),
      event(3, { type: "toolCallCompleted", callId: "call-a", status: "succeeded" }),
      event(4, { type: "toolCallCompleted", callId: "call-b", status: "succeeded" }),
      event(5, {
        type: "contextEntriesApplied",
        entries: [
          item("result-a", { type: "toolResult", callId: "call-a", isError: false }, {
            text: "# Project",
          }),
          item("result-b", { type: "toolResult", callId: "call-b", isError: false }, {
            text: "clean",
          }),
        ],
      }),
      event(6, { type: "toolBatchCompleted", batchId: "batch-1" }),
    ]);

    expect(state.entries).toHaveLength(1);
    expect(state.entries[0]).toMatchObject({
      kind: "tool-group",
      batchId: "batch-1",
      status: "succeeded",
      calls: [
        {
          callId: "call-a",
          argumentsJson: "{\"path\":\"README.md\"}",
          output: "# Project",
          display: { group: "explore", verb: "Read", target: "README.md" },
        },
        {
          callId: "call-b",
          argumentsJson: "{\"argv\":[\"git\",\"status\"]}",
          output: "clean",
          display: { group: "execute", verb: "Run", target: "git status" },
        },
      ],
    });
  });

  it("retains failed output without treating the completed batch as a run failure", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, {
        type: "contextEntriesApplied",
        entries: [item("tool", { type: "toolCall", callId: "call", name: "web_fetch" })],
      }),
      event(2, {
        type: "contextEntriesApplied",
        entries: [
          item("result", { type: "toolResult", callId: "call", isError: true }, {
            text: "request failed",
          }),
        ],
      }),
    ]);

    expect(state.entries[0]).toMatchObject({
      kind: "tool-group",
      status: "completedWithErrors",
      calls: [{ status: "failed", output: "request failed", error: "request failed" }],
    });
  });

  it("keeps the batch and run active while sibling calls are still in progress", () => {
    const partial = applyEvents(emptyTranscript(), [
      event(1, { type: "runAccepted", runId: "5" }),
      event(2, { type: "runStarted", runId: "5" }),
      event(3, {
        type: "contextEntriesApplied",
        entries: [
          item("tool-a", { type: "toolCall", callId: "call-a", name: "read_file" }),
          item("tool-b", { type: "toolCall", callId: "call-b", name: "grep" }),
          item("tool-c", { type: "toolCall", callId: "call-c", name: "grep" }),
        ],
      }),
      event(4, {
        type: "toolBatchStarted",
        batchId: "batch-1",
        calls: [
          { callId: "call-a", toolName: "read_file", argumentsRef: "sha256:args-a" },
          { callId: "call-b", toolName: "grep", argumentsRef: "sha256:args-b" },
          { callId: "call-c", toolName: "grep", argumentsRef: "sha256:args-c" },
        ],
      }),
      event(5, { type: "toolCallStarted", callId: "call-a" }),
      event(6, { type: "toolCallStarted", callId: "call-b" }),
      event(7, { type: "toolCallStarted", callId: "call-c" }),
      event(8, { type: "toolCallCompleted", callId: "call-a", status: "succeeded" }),
      event(9, {
        type: "contextEntriesApplied",
        entries: [
          item("result-a", { type: "toolResult", callId: "call-a", isError: false }, {
            text: "contents",
          }),
        ],
      }),
      event(10, { type: "toolCallCompleted", callId: "call-b", status: "failed" }),
      event(11, {
        type: "contextEntriesApplied",
        entries: [
          item("result-b", { type: "toolResult", callId: "call-b", isError: true }, {
            text: "search timed out",
          }),
        ],
      }),
    ]);

    expect(partial.activeRun).toMatchObject({
      runId: "5",
      label: "running tools",
      cancelling: false,
    });
    expect(partial.entries[0]).toMatchObject({
      kind: "tool-group",
      status: "running",
      calls: [
        { callId: "call-a", status: "succeeded" },
        { callId: "call-b", status: "failed" },
        { callId: "call-c", status: "running" },
      ],
    });

    const complete = applyEvents(partial, [
      event(12, { type: "toolCallCompleted", callId: "call-c", status: "succeeded" }),
      event(13, {
        type: "contextEntriesApplied",
        entries: [
          item("result-c", { type: "toolResult", callId: "call-c", isError: false }, {
            text: "matches",
          }),
        ],
      }),
      event(14, { type: "toolBatchCompleted", batchId: "batch-1" }),
    ]);

    expect(complete.activeRun).toMatchObject({ runId: "5", label: "working", cancelling: false });
    expect(complete.entries[0]).toMatchObject({
      kind: "tool-group",
      status: "completedWithErrors",
    });
  });

  it("keeps a cancelled tool status neutral", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, {
        type: "contextEntriesApplied",
        entries: [item("tool", { type: "toolCall", callId: "call", name: "grep" })],
      }),
      event(2, {
        type: "toolBatchStarted",
        batchId: "batch-1",
        calls: [{ callId: "call", toolName: "grep", argumentsRef: "sha256:args" }],
      }),
      event(3, { type: "toolCallStarted", callId: "call" }),
      event(4, { type: "toolCallCompleted", callId: "call", status: "cancelled" }),
      event(5, {
        type: "contextEntriesApplied",
        entries: [
          item("result", { type: "toolResult", callId: "call", isError: true }, {
            text: "cancelled",
            display: {
              status: "cancelled",
              toolName: "grep",
              summary: { group: "explore", verb: "Search" },
            },
          }),
        ],
      }),
      event(6, { type: "toolBatchCompleted", batchId: "batch-1" }),
    ]);

    expect(state.entries[0]).toMatchObject({
      kind: "tool-group",
      status: "cancelled",
      calls: [{ status: "cancelled", isError: true }],
    });
    const group = state.entries[0];
    expect(group?.kind === "tool-group" && isFailedToolCall(group.calls[0]!)).toBe(false);
  });

  it("restores neutral cancellation from projected context alone", () => {
    const cancelledDisplay = {
      status: "cancelled" as const,
      toolName: "grep",
      summary: { group: "explore" as const, verb: "Search", target: "src" },
    };
    const state = applyEvents(emptyTranscript(), [
      event(1, {
        type: "contextEntriesApplied",
        entries: [
          item("tool", { type: "toolCall", callId: "call", name: "grep" }, {
            display: {
              ...cancelledDisplay,
              arguments: "{\"pattern\":\"needle\",\"path\":\"src\"}",
            },
          }),
          item("result", { type: "toolResult", callId: "call", isError: true }, {
            text: "cancelled",
            display: cancelledDisplay,
          }),
        ],
      }),
    ]);

    expect(state.entries[0]).toMatchObject({
      kind: "tool-group",
      status: "cancelled",
      calls: [{ status: "cancelled", isError: true }],
    });
    const group = state.entries[0];
    expect(group?.kind === "tool-group" && isFailedToolCall(group.calls[0]!)).toBe(false);
  });

  it("completes a context-only tool group without batch lifecycle events", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, {
        type: "contextEntriesApplied",
        entries: [
          item("tool", { type: "toolCall", callId: "call", name: "read_file" }, {
            display: {
              toolName: "read_file",
              status: "succeeded",
              arguments: "{\"path\":\"README.md\"}",
              summary: { group: "explore", verb: "Read", target: "README.md" },
            },
          }),
        ],
      }),
    ]);

    expect(state.entries[0]).toMatchObject({
      kind: "tool-group",
      status: "succeeded",
      calls: [{ status: "succeeded" }],
    });
  });
});

describe("session transcript run control", () => {
  it("queues runs accepted behind the active one and starts them in order", () => {
    let state = applyEvents(emptyTranscript(), [
      event(1, { type: "runAccepted", runId: "run_1" }),
      event(2, { type: "runStarted", runId: "run_1" }),
      event(3, { type: "runAccepted", runId: "run_2" }),
      event(4, { type: "runAccepted", runId: "run_3" }),
    ]);
    expect(state.activeRun).toMatchObject({ runId: "run_1", label: "running", cancelling: false });
    expect(state.queuedRuns).toEqual([{ runId: "run_2" }, { runId: "run_3" }]);
    expect(runInProgress(state)).toBe(true);

    state = applyEvents(state, [
      event(5, { type: "runCancelled", runId: "run_2" }),
      event(6, { type: "runCompleted", runId: "run_1" }),
      event(7, { type: "runStarted", runId: "run_3" }),
    ]);
    expect(state.activeRun).toMatchObject({ runId: "run_3", label: "running", cancelling: false });
    expect(state.queuedRuns).toEqual([]);
    expect(state.entries).toEqual([
      { kind: "run-summary", key: "evt-6", runId: "run_1", status: "completed", outputContentRef: null, durationMs: 4, contextTokens: undefined, usage: undefined, usageComplete: true, toolCalls: 0 },
    ]);

    state = applyEvents(state, [event(8, { type: "runCompleted", runId: "run_3" })]);
    expect(state.activeRun).toBeNull();
    expect(runInProgress(state)).toBe(false);
  });

  it("maps client submission ids to run ids on acceptance", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runAccepted", runId: "run_1", submissionId: "sub-a" }),
      event(2, { type: "runStarted", runId: "run_1" }),
      event(3, { type: "runAccepted", runId: "run_2", submissionId: "sub-b" }),
    ]);
    expect(state.runBySubmission.get("sub-a")).toBe("run_1");
    expect(state.runBySubmission.get("sub-b")).toBe("run_2");
    expect(state.runPhases.get("run_2")).toBe("queued");
  });

  it("marks the active run cancelling until the terminal event lands", () => {
    let state = applyEvents(emptyTranscript(), [
      event(1, { type: "runAccepted", runId: "run_1" }),
      event(2, { type: "runStarted", runId: "run_1" }),
      event(3, { type: "turnStarted", runId: "run_1" }),
      event(4, { type: "runCancellationRequested", runId: "run_1" }),
      // Lifecycle labels no longer override "cancelling".
      event(5, { type: "turnCancelled", runId: "run_1" }),
    ]);
    expect(state.activeRun).toMatchObject({ runId: "run_1", label: "cancelling", cancelling: true });

    const stale = reconcileRuns(state, [runView("run_1", "parked")]);
    expect(stale).toBe(state);
    expect(stale.activeRun?.label).toBe("cancelling");

    state = applyEvents(state, [event(6, { type: "runCancelled", runId: "run_1" })]);
    expect(state.activeRun).toBeNull();
    expect(state.entries.at(-1)).toMatchObject({
      kind: "run-summary", key: "evt-6", status: "cancelled", durationMs: 4,
    });
  });

  it("keeps approval-parked runs active and refreshes their projected cards", () => {
    let state = applyEvents(emptyTranscript(), [
      event(1, { type: "runAccepted", runId: "run_1" }),
      event(2, { type: "runStarted", runId: "run_1" }),
      event(3, { type: "interactionRequested", runId: "run_1", interaction: pendingApproval }),
      event(4, { type: "interactionRunParked", runId: "run_1" }),
    ]);
    expect(state.activeRun).toMatchObject({
      runId: "run_1",
      label: "approval required",
      cancelling: false,
    });
    expect(runInProgress(state)).toBe(true);

    state = reconcileRuns(state, [{ ...runView("run_1", "parked"), pendingInteractions: [pendingApproval] }]);
    expect(state.activeRun?.label).toBe("approval required");

    state = applyEvents(state, [
      event(5, {
        type: "interactionResponded",
        runId: "run_1",
        interactionId: "interaction_1",
        action: "accept",
      }),
    ]);
    expect(state.activeRun).not.toBeNull();
    expect(state.runRevision).toBeGreaterThan(2);
  });

  it("labels a run held by a blocking form as waiting for input", () => {
    const form = { ...pendingQuestion, blocking: true };
    let state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted", runId: "run_1" }),
      event(2, { type: "interactionRequested", runId: "run_1", interaction: form }),
      event(3, { type: "interactionRunParked", runId: "run_1" }),
    ]);
    expect(state.activeRun?.label).toBe("input required");
    state = reconcileRuns(emptyTranscript(), [{ ...runView("run_1", "parked"), pendingInteractions: [form, pendingApproval] }]);
    expect(state.activeRun?.label).toBe("approval required");
  });

  it("leaves the run label alone for a question that does not block", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted", runId: "run_1" }),
      event(2, { type: "turnStarted", runId: "run_1", turnId: "t1" }),
      event(3, { type: "interactionRequested", runId: "run_1", interaction: pendingQuestion }),
    ]);
    expect(state.activeRun?.label).toBe("planning");
    expect(state.runRevision).toBeGreaterThan(0);
    const snapshot = reconcileRuns(emptyTranscript(), [{ ...runView("run_1", "parked"), pendingInteractions: [pendingQuestion] }]);
    expect(snapshot.activeRun?.label).toBe("waiting for tools");
  });

  it.each([
    { name: "missing", pendingInteractions: undefined },
    { name: "empty", pendingInteractions: [] },
  ])("restores parked tool waits with $name interactions", ({ pendingInteractions }) => {
    const run = { ...runView("run_1", "parked"), pendingInteractions };
    const queued = applyEvents(emptyTranscript(), [event(1, { type: "runAccepted", runId: "run_1" })]);
    const running = applyEvents(emptyTranscript(), [event(1, { type: "runStarted", runId: "run_1" })]);
    for (const previous of [emptyTranscript(), queued, running]) {
      const state = reconcileRuns(previous, [run]);
      expect(state.activeRun).toMatchObject({ runId: "run_1", label: "waiting for tools", cancelling: false });
      expect(runInProgress(state)).toBe(true);
      expect(state.queuedRuns).toEqual([]);
      expect(reconcileRuns(state, [run])).toBe(state);
    }
  });

  it("preserves a deferred tool call's waiting label across session refreshes and resumes it", () => {
    let state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted", runId: "run_1" }),
      event(2, { type: "toolBatchStarted", runId: "run_1", calls: [
        { callId: "job", toolId: "env.run_process", toolName: "exec_command", argumentsRef: "sha256:args" },
      ] }),
      event(3, { type: "toolBatchParked", runId: "run_1" }),
    ]);
    expect(state.activeRun?.label).toBe("waiting for tools");
    state = reconcileRuns(state, [runView("run_1", "parked")]);
    expect(state.activeRun?.label).toBe("waiting for tools");
    expect(state.entries[0]).toMatchObject({ kind: "tool-group", status: "waiting" });

    state = applyEvents(state, [event(4, { type: "toolBatchUnparked", runId: "run_1" })]);
    expect(state.activeRun?.label).toBe("running tools");
    expect(state.entries[0]).toMatchObject({ kind: "tool-group", status: "running" });
  });

  it("uses pending interactions to distinguish approval waits from tool waits in snapshots", () => {
    const run = { ...runView("run_1", "parked"), pendingInteractions: [pendingApproval] };
    let state = reconcileRuns(emptyTranscript(), [run]);
    expect(state.activeRun?.label).toBe("approval required");

    state = reconcileRuns(state, [runView("run_1", "parked")]);
    expect(state.activeRun?.label).toBe("waiting for tools");

    state = reconcileRuns(state, [run]);
    expect(state.activeRun?.label).toBe("approval required");
  });

  it("folds attachments and text into one input band, text documents as chips", () => {
    const png = `sha256:${"a".repeat(64)}`;
    const notes = `sha256:${"b".repeat(64)}`;
    const source = (inputIndex: number) => ({ type: "runInput" as const, runId: "run_1", inputIndex });
    const state = applyEvents(emptyTranscript(), [
      event(1, {
        type: "contextEntriesApplied",
        entries: [
          { id: "image", kind: { type: "message", role: "user" }, preview: "[image: screen.png]", source: source(0),
            content: { blobRef: png, mime: "image/png", providerKind: null, mediaHandle: mediaHandleFor(png) } },
          { id: "notes", kind: { type: "message", role: "user" }, preview: "[document: notes.md]", source: source(1),
            text: "# Raw file contents", content: { blobRef: notes, mime: "text/markdown", providerKind: null } },
          item("text", { type: "message", role: "user" }, { text: "Compare these", source: source(2) }),
        ],
      }),
    ]);
    expect(state.entries).toEqual([{
      kind: "message",
      key: "image",
      role: "user",
      text: "Compare these",
      runId: "run_1",
      media: [
        { handle: mediaHandleFor(png), blobRef: png, mime: "image/png", kind: "image", name: "screen.png" },
        { handle: mediaHandleFor(notes), blobRef: notes, mime: "text/markdown", kind: "document", name: "notes.md" },
      ],
    }]);
  });

  it("groups passive agent notes in the current run and shows idle notes on their own", () => {
    const note = (id: string) => item(id, { type: "message", role: "user" }, {
      key: `runtime.agent_message.${id}`,
      origin: "agent:child",
      source: { type: "contextEdit" },
      text: "Message from agent child (run review):\nFound an index.\nDetails follow.",
    });
    const input = item("input", { type: "message", role: "user" }, {
      origin: "agent:child", text: "Review the change", source: { type: "runInput", runId: "r", inputIndex: 0 },
    });
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "contextEntriesApplied", entries: [note("idle"), input, note("busy")] }),
    ]);
    expect(sectionsByRun(state.entries, { runId: "r", label: "working", cancelling: false })).toMatchObject([
      { kind: "entry", entry: { kind: "agent-note", senderSessionId: "child", text: "Found an index.\nDetails follow." } },
      { kind: "run", runId: "r", input: { key: "input", role: "user" }, live: true,
        work: [{ kind: "agent-note", key: "busy", senderSessionId: "child" }] },
    ]);

    const accepted = event(1, { type: "externalAgentMessageAccepted", entry: note("idle") });
    const external = applyEvents(emptyTranscript(), [accepted, accepted]);
    expect(external.entries).toEqual([state.entries[0]]);
  });

  it("shows what the runtime told the model about commands as notes, never as messages", () => {
    const note = (id: string, text: string, over: Partial<SessionItem> = {}) => item(id, { type: "message", role: "user" }, {
      origin: "runtime.running_commands", source: { type: "runtime", label: "running_commands" }, text, preview: text, ...over,
    });
    const said = (id: string, text: string) => item(id, { type: "message", role: "assistant" }, {
      text, source: { type: "assistantOutput", runId: "run_1", turnId: "turn_1" }, content: { blobRef: `sha256:${id}`, providerKind: null },
    });
    const question = "[You have given your answer. This command is still running: promise_7 `npm run dev`.\nOtherwise reply briefly.]";
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted", runId: "run_1" }),
      event(2, { type: "promiseCreated", promiseId: "promise_7", source: "command", command: "npm run dev" }),
      event(3, { type: "contextEntriesApplied", entries: [
        item("input", { type: "message", role: "user" }, { text: "start it", source: { type: "runInput", runId: "run_1", inputIndex: 0 } }),
        // Only the preview arrives when the content was not read.
        note("finished", "", { text: null, preview: "[`npm test` finished with exit code 1. Await promise_6 for its result.]" }),
      ] }),
      event(4, { type: "promiseDelivered", promiseIds: ["promise_6"] }),
      event(5, { type: "contextEntriesApplied", entries: [said("answer", "It is running.")] }),
      event(6, { type: "runRunningCommandsRaised", runId: "run_1", promiseIds: ["promise_7"] }),
      event(7, { type: "contextEntriesApplied", entries: [note("question", question)] }),
      event(8, { type: "contextEntriesApplied", entries: [said("done", "Done.")] }),
      event(9, { type: "runCompleted", runId: "run_1", output: { blobRef: "sha256:answer" } }),
      event(10, { type: "promiseCancelled", promiseId: "promise_7" }),
      event(11, { type: "contextEntriesApplied", entries: [
        note("stopped", "[Stopped because the run that started it ended: promise_7 `npm run dev`]"),
      ] }),
    ]);
    expect(sectionsByRun(state.entries, state.activeRun)).toMatchObject([
      { kind: "run", runId: "run_1", input: { text: "start it" }, reply: { text: "It is running." }, work: [
        { kind: "runtime-note", text: "`npm test` finished with exit code 1. Await promise_6 for its result." },
        { kind: "runtime-note", text: question.slice(1, -1) },
        { kind: "message", role: "assistant", text: "Done." },
      ] },
      { kind: "entry", entry: { kind: "runtime-note", text: "Stopped because the run that started it ended: promise_7 `npm run dev`" } },
    ]);
  });

  it("folds steering messages as tagged user entries on their run", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, {
        type: "contextEntriesApplied",
        entries: [
          item("input", { type: "message", role: "user" }, {
            text: "do the task",
            source: { type: "runInput", runId: "run_1", inputIndex: 0 },
          }),
          item("steer", { type: "message", role: "user" }, {
            text: "also mention the moon",
            origin: "user:operator",
            source: { type: "steering", runId: "run_1", steeringId: "steering_1", inputIndex: 0 },
          }),
        ],
      }),
    ]);
    expect(state.entries).toEqual([
      {
        kind: "message",
        key: "input",
        role: "user",
        text: "do the task",
        runId: "run_1",
      },
      {
        kind: "message",
        key: "steer",
        role: "user",
        text: "also mention the moon",
        runId: "run_1",
        steering: true, steeringId: "steering_1",
        origin: "user:operator",
      },
    ]);
  });

  it("reconciles the authoritative session view forward only", () => {
    // The tail missed the start (truncated catch-up): the snapshot seeds it.
    let state = reconcileRuns(emptyTranscript(), [
      runView("run_1", "completed"),
      runView("run_2", "running"),
      runView("run_3", "queued", "later"),
    ]);
    expect(state.activeRun).toMatchObject({ runId: "run_2", label: "running", cancelling: false });
    expect(state.queuedRuns).toEqual([{ runId: "run_3" }]);

    // A stale snapshot never regresses what the tail already knows.
    state = applyEvents(state, [event(9, { type: "runCompleted", runId: "run_2" })]);
    const stale = reconcileRuns(state, [runView("run_2", "running")]);
    expect(stale).toBe(state);
    expect(stale.activeRun).toBeNull();

    // A terminal status in the snapshot heals a missed terminal event.
    const healed = reconcileRuns(state, [runView("run_3", "cancelled")]);
    expect(healed.queuedRuns).toEqual([]);
    expect(runInProgress(healed)).toBe(false);

    // Identity is preserved when nothing changes.
    expect(reconcileRuns(healed, [runView("run_3", "cancelled")])).toBe(healed);
  });
});

describe("standalone compaction", () => {
  it("preserves the live marker and hydrates its run when pagination reveals an earlier queued request", () => {
    const window = new TranscriptWindow();
    window.append([event(5, { type: "contextCompactionRequested", trigger: "manual" })]);
    window.prepend([
      event(1, { type: "runStarted" }),
      event(2, { type: "turnGenerationCompleted", usage: { inputTokens: 100, outputTokens: 10 } }),
      event(3, { type: "contextCompactionQueued" }),
    ]);
    expect(window.state.compaction).toMatchObject({ markerKey: "evt-5", phase: "pending", runId: "run-test" });
    expect(window.state.entries).toEqual([{ kind: "marker", key: "evt-5", text: "compacting context", tone: "muted", pending: true }]);
    // Older lifecycle events never resurrect the live controls.
    expect(window.state.activeRun).toBeNull();
    window.append([
      event(6, { type: "contextCompactionFinished", status: "succeeded", calls: 2, usage: { inputTokens: 200, outputTokens: 20 } }),
      event(7, { type: "runCompleted" }),
    ]);
    expect(window.state.entries.filter((entry) => entry.kind === "marker")).toEqual([
      { kind: "marker", key: "evt-5", text: "context compacted", tone: "muted" },
    ]);
    expect(window.state.entries.at(-1)).toMatchObject({ usage: { inputTokens: 300, outputTokens: 30, modelCalls: 3 } });
  });

  it("updates one queued marker through execution and completion without pausing in-flight tools", () => {
    let state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted" }),
      event(2, { type: "toolBatchStarted", calls: [] }),
      event(3, { type: "contextCompactionQueued" }),
    ]);
    expect(state.activeRun?.label).toBe("running tools");
    expect(state.entries.at(-1)).toMatchObject({ kind: "marker", key: "evt-3", text: "context compaction queued" });
    state = applyEvents(state, [event(4, { type: "contextCompactionRequested", trigger: "manual" })]);
    expect(state.activeRun?.label).toBe("compacting context");
    expect(state.entries.filter((entry) => entry.kind === "marker")).toEqual([
      { kind: "marker", key: "evt-3", text: "compacting context", tone: "muted", pending: true },
    ]);
    state = applyEvents(state, [event(5, { type: "contextCompactionFinished", status: "succeeded" })]);
    expect(state.activeRun?.label).toBe("working");
    expect(state.compaction).toBeNull();
    expect(state.entries.filter((entry) => entry.kind === "marker")).toEqual([
      { kind: "marker", key: "evt-3", text: "context compacted", tone: "muted" },
    ]);
    state = applyEvents(state, [event(6, { type: "turnGenerationRequested" })]);
    expect(state.activeRun?.label).toBe("thinking");
  });

  it("shows idle progress and failure without inventing a run", () => {
    let state = applyEvents(emptyTranscript(), [event(1, { type: "contextCompactionRequested", trigger: "manual" })]);
    expect(state.activeRun).toBeNull();
    expect(state.entries).toEqual([{ kind: "marker", key: "evt-1", text: "compacting context", tone: "muted", pending: true }]);
    state = applyEvents(state, [event(2, { type: "contextCompactionFinished", status: "failed", failureRef: "sha256:failure" })]);
    expect(state.entries).toEqual([{ kind: "marker", key: "evt-1", text: "context compaction failed", tone: "error" }]);
    expect(state.runUsage.size).toBe(0);
    expect(state.compaction).toBeNull();
  });

  it("shows failure when the request is outside the loaded window", () => {
    const state = applyEvents(emptyTranscript(), [event(2, { type: "contextCompactionFinished", status: "failed" })]);
    expect(state.entries).toEqual([{ kind: "marker", key: "evt-2", text: "context compaction failed", tone: "error" }]);
  });

  it("clears unfinished compaction when the session closes", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "contextCompactionRequested", trigger: "manual" }),
      event(2, { type: "sessionClosed" }),
    ]);
    expect(state.compaction).toBeNull();
    expect(state.closed).toBe(true);
    expect(state.entries).toMatchObject([
      { kind: "marker", text: "context compaction interrupted" },
      { kind: "marker", text: "session closed" },
    ]);
  });

  it("keeps cancellation status throughout an abandoned compaction", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted" }),
      event(2, { type: "contextCompactionRequested", trigger: "contextLimit" }),
      event(3, { type: "runCancellationRequested" }),
      event(4, { type: "contextCompactionFinished", status: "failed", calls: 0 }),
    ]);
    expect(state.activeRun).toMatchObject({ label: "cancelling", cancelling: true });
    expect(state.compaction).toBeNull();
  });

  it.each(["openai.responses.compaction", "anthropic.messages.compaction", "openai.completions.compaction", "openai.responses.compaction_summary_text"])(
    "hides %s replacement contents while preserving historical conversation", (providerKind) => {
      const source = { type: "runtime" as const, label: "standalone_compaction_prefix" };
      const events = [
        event(1, { type: "contextEntriesApplied", entries: [
          item("original-input", { type: "message", role: "user" }, { text: "Original input" }),
          item("original-output", { type: "message", role: "assistant" }, { text: "Original answer" }),
        ] }),
        event(2, { type: "contextCompactionRequested", trigger: "manual" }),
        event(3, { type: "contextEntriesRemoved", entryIds: ["original-input", "original-output"], reason: "providerCompacted" }),
        event(4, { type: "contextEntriesApplied", entries: [
          item("replacement-native", { type: "providerOpaque" }, { source, content: { blobRef: "sha256:replacement", providerKind }, text: "Hidden native bytes" }),
          item("replacement-user", { type: "message", role: "user" }, { source, text: "Synthetic summary" }),
          item("replacement-assistant", { type: "message", role: "assistant" }, { source, text: "Copied old assistant reply" }),
          item("replacement-tool", { type: "toolCall", callId: "old-call", name: "exec" }, { source }),
          item("replacement-reasoning", { type: "reasoningState" }, { source, text: "Copied old reasoning" }),
        ] }),
        event(5, { type: "contextCompactionFinished", status: "succeeded" }),
      ];
      const state = events.reduce((state, event) => applyEvents(state, [event]), emptyTranscript());
      expect(state.entries).toMatchObject([
        { kind: "message", text: "Original input" },
        { kind: "message", text: "Original answer" },
        { kind: "marker", text: "context compacted" },
      ]);
      expect(state.entries).toHaveLength(3);
      const window = new TranscriptWindow();
      window.append(events.slice(3));
      window.prepend(events.slice(0, 3));
      expect(plain(window.state.entries)).toEqual(state.entries);
      expect(window.state.compaction).toBeNull();
      window.append(events);
      expect(plain(window.state.entries)).toEqual(state.entries);
    },
  );

  it("accounts for repeated chunked operations without changing the last generation context", () => {
    const initial = [
      event(1, { type: "runStarted" }),
      event(2, { type: "turnGenerationCompleted", usage: { inputTokens: 1000, outputTokens: 100, cachedInputTokens: 800 } }),
      event(3, { type: "contextCompactionRequested", trigger: "contextLimit" }),
      event(4, { type: "contextCompactionFinished", status: "succeeded", calls: 3,
        usage: { inputTokens: 200, outputTokens: 40, cachedInputTokens: 0 } }),
    ];
    const state = applyEvents(emptyTranscript(), initial);
    expect(state.runContextTokens.get("run-test")).toBe(1000);
    const rest = [
      event(5, { type: "turnGenerationCompleted", usage: { inputTokens: 500, outputTokens: 20, cachedInputTokens: 100 } }),
      event(6, { type: "contextCompactionRequested", trigger: "highWatermark" }),
      event(7, { type: "contextCompactionFinished", status: "succeeded", calls: 2,
        usage: { inputTokens: 150, outputTokens: 10, cachedInputTokens: 0 } }),
      event(8, { type: "runCompleted" }),
    ];
    const finished = applyEvents(state, rest);
    expect(finished.entries.at(-1)).toMatchObject({
      kind: "run-summary", contextTokens: 500, usageComplete: true,
      usage: { inputTokens: 1850, outputTokens: 170, cachedInputTokens: 900, modelCalls: 7 },
    });
    expect(finished.entries.filter((entry) => entry.kind === "marker")).toHaveLength(2);
    expect(applyEvents(finished, [...initial, ...rest]).entries).toEqual(finished.entries);
    const window = new TranscriptWindow();
    window.append([...initial.slice(3), ...rest]);
    expect(window.state.entries.at(-1)).toMatchObject({ usageComplete: false, usage: undefined });
    window.prepend(initial.slice(0, 3));
    expect(window.state.entries).toEqual(finished.entries);
    expect(window.state.compaction).toBeNull();
  });

  it("does not charge idle compaction to a subsequently reconciled run", () => {
    let state = reconcileRuns(emptyTranscript(), [runView("run-test", "running")]);
    state = applyEvents(state, [
      event(1, { type: "contextCompactionFinished", status: "succeeded", calls: 2, usage: { inputTokens: 900, outputTokens: 90 } }),
      event(2, { type: "runStarted" }),
      event(3, { type: "turnGenerationCompleted", usage: { inputTokens: 100, outputTokens: 10 } }),
      event(4, { type: "runCompleted" }),
    ]);
    expect(state.entries.at(-1)).toMatchObject({ usage: { inputTokens: 100, outputTokens: 10, modelCalls: 1 } });
  });

  it("uses explicit run joins when the run start is outside the loaded window", () => {
    const completed = event(1, { type: "contextCompactionFinished", status: "succeeded", calls: 2,
      usage: { inputTokens: 200, outputTokens: 20 } });
    completed.joins = { runId: "joined-run" };
    const state = applyEvents(emptyTranscript(), [completed]);
    expect(state.runUsage.get("joined-run")).toMatchObject({ inputTokens: 200, outputTokens: 20, modelCalls: 2 });
    expect(state.runUsage.has("run-test")).toBe(false);
  });

  it("does not erase known usage for a cancelled operation that made no calls", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted" }),
      event(2, { type: "turnGenerationCompleted", usage: { inputTokens: 100, outputTokens: 10 } }),
      event(3, { type: "contextCompactionFinished", status: "failed", calls: 0 }),
      event(4, { type: "runCancelled" }),
    ]);
    expect(state.entries.at(-1)).toMatchObject({ usage: { inputTokens: 100, outputTokens: 10, modelCalls: 1 } });
  });

  it("keeps unreported compaction usage unknown rather than displaying partial totals", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted" }),
      event(2, { type: "turnGenerationCompleted", usage: { inputTokens: 100, outputTokens: 10 } }),
      event(3, { type: "contextCompactionFinished", status: "succeeded", calls: 1 }),
      event(4, { type: "runCompleted" }),
    ]);
    expect(state.entries.at(-1)).toMatchObject({ usage: { inputTokens: undefined, outputTokens: undefined, modelCalls: 2 } });
  });
});

describe("run statistics", () => {
  it("includes provider-native tools once while excluding compaction entries", () => {
    const source = { type: "assistantOutput" as const, runId: "run-test", turnId: "turn-test" };
    const entries = [
      item("search", { type: "providerOpaque" }, {
        source, display: { toolName: "web_search", status: "succeeded", summary: { group: "explore", verb: "Search" } },
      }),
      item("compaction", { type: "providerOpaque" }, {
        source, content: { blobRef: "sha256:compact", mime: null, providerKind: "openai.responses.compaction" },
      }),
    ];
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted" }),
      event(2, { type: "contextEntriesApplied", entries }),
      event(3, { type: "contextKeyPrefixReplaced", entries }),
      event(4, { type: "runCompleted" }),
    ]);
    expect(state.entries.at(-1)).toMatchObject({ toolCalls: 1 });
  });
  it("counts unique tool calls across batches, outcomes, context copies, and older pages", () => {
    const calls = ["a", "b"].map((callId) => ({ callId, toolName: "exec_command", toolId: "env.run_process", argumentsRef: `sha256:${callId}` }));
    const events = [
      event(1, { type: "runStarted" }),
      event(2, { type: "toolBatchStarted", calls }),
      event(3, { type: "toolCallStarted", callId: "a" }),
      event(4, { type: "toolCallCompleted", callId: "a", status: "succeeded" }),
      event(5, { type: "toolCallCompleted", callId: "b", status: "failed" }),
      event(6, { type: "contextEntriesApplied", entries: [item("result-a", { type: "toolResult", callId: "a", isError: false }, {
        text: "Done", source: { type: "tool", runId: "run-test", turnId: "turn-test", batchId: "batch-1" },
      })] }),
      event(7, { type: "toolBatchStarted", batchId: "batch-2", calls: [{ ...calls[0]!, callId: "c" }] }),
      event(8, { type: "runCompleted" }),
    ];
    const window = new TranscriptWindow();
    window.append(events.slice(4));
    expect(window.state.entries.at(-1)).toMatchObject({ toolCalls: undefined, usageComplete: false });
    window.prepend(events.slice(0, 4));
    expect(window.state.entries.at(-1)).toMatchObject({ toolCalls: 3, usageComplete: true });
    window.append(events);
    expect(window.state.entries.at(-1)).toMatchObject({ toolCalls: 3 });
    window.append([event(9, { type: "runStarted", runId: "other" }), event(10, { type: "runCompleted", runId: "other" })]);
    expect(window.state.entries.at(-1)).toMatchObject({ toolCalls: 0 });
  });

  it("keeps the last call context separate from cumulative usage, including across event pages", () => {
    let state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted" }, 1_000),
      event(2, { type: "turnGenerationCompleted", usage: { inputTokens: 9000, cachedInputTokens: 8000, outputTokens: 1000 } }),
    ]);
    state = applyEvents(state, [
      event(3, { type: "turnGenerationCompleted", usage: { inputTokens: 11000, cachedInputTokens: 10000, outputTokens: 2000 } }),
    ]);
    expect(state.entries).toEqual([]);
    state = applyEvents(state, [event(4, { type: "runCompleted" }, 9_200)]);
    expect(state.entries).toMatchObject([{
      kind: "run-summary", status: "completed", contextTokens: 11000, durationMs: 8200,
      usageComplete: true,
      usage: { inputTokens: 20000, cachedInputTokens: 18000, outputTokens: 3000, modelCalls: 2 },
    }]);
  });

  it("retains duration when usage is unreported and never turns missing counts into zero", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted" }, 1_000),
      event(2, { type: "turnGenerationCompleted" }),
      event(3, { type: "turnGenerationCompleted", usage: { inputTokens: 5000, cachedInputTokens: 4000, outputTokens: 200 } }),
      event(4, { type: "runCompleted" }, 2_500),
    ]);
    expect(state.entries).toMatchObject([{
      contextTokens: 5000, durationMs: 1500, usageComplete: true,
      usage: { inputTokens: undefined, cachedInputTokens: undefined, outputTokens: undefined, modelCalls: 2 },
    }]);
  });

  it("clears last-call context if the newest call did not report it, without inventing a cache percentage", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted" }),
      event(2, { type: "turnGenerationCompleted", usage: { inputTokens: 5000, cachedInputTokens: 4000, outputTokens: 200 } }),
      event(3, { type: "turnGenerationCompleted", usage: { outputTokens: 50 } }),
      event(4, { type: "runCompleted" }),
    ]);
    expect(state.entries).toMatchObject([{
      contextTokens: undefined,
      usage: { inputTokens: undefined, cachedInputTokens: undefined, outputTokens: 250, modelCalls: 2 },
    }]);
  });

  it("preserves explicit zero usage and cache hits", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted" }),
      event(2, { type: "turnGenerationCompleted", usage: { inputTokens: 5000, cachedInputTokens: 0, outputTokens: 0 } }),
      event(3, { type: "runCompleted" }),
    ]);
    expect(state.entries).toMatchObject([{
      usage: { inputTokens: 5000, cachedInputTokens: 0, outputTokens: 0, modelCalls: 1 },
    }]);
  });

  it("uses the authoritative run start time when event catch-up missed it", () => {
    let state = reconcileRuns(emptyTranscript(), [{ ...runView("run-test", "running"), startedAtMs: 1_000 }]);
    state = applyEvents(state, [event(3, { type: "runCompleted" }, 3_500)]);
    expect(state.entries).toMatchObject([{ durationMs: 2500, usageComplete: false }]);
  });

  it("names the provider when it rejected the request, keeping its message verbatim", () => {
    const message = "messages.3.content.1.image.source.base64: image exceeds 2000 pixels";
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted" }),
      event(2, { type: "runFailed", kind: "requestRejected", message }),
    ]);
    const [summary] = state.entries;
    expect(summary).toMatchObject({ kind: "run-summary", failureKind: "requestRejected", error: message });
    expect(runFailureText(summary as TranscriptRunSummary)).toBe(`The request was rejected: ${message}`);
    expect(runFailureText({ failureKind: "modelFailure", error: "boom" })).toBe("Run failed: boom");
    expect(runFailureText({ failureKind: "outputTruncated", error: "at 100" })).toBe("The response was cut off: at 100");
    expect(runFailureText({ failureKind: "contentFiltered", error: "no" })).toBe("The provider refused the response: no");
    expect(runFailureText({ failureKind: "limitExceeded", error: "out of turns" })).toBe("Run failed: out of turns");
  });

  it.each(["runFailed", "runCancelled"] as const)("retains statistics for %s", (type) => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted" }),
      event(2, { type: "turnGenerationCompleted", usage: { inputTokens: 1200, outputTokens: 70 } }),
      event(3, { type }),
    ]);
    expect(state.entries).toMatchObject([{
      kind: "run-summary", status: type === "runFailed" ? "failed" : "cancelled", durationMs: 2,
      contextTokens: 1200, usage: { inputTokens: 1200, outputTokens: 70, modelCalls: 1 },
    }]);
  });

  it.each([[0, "0"], [750, "750"], [999, "999"], [1000, "1k"], [4200, "4.2k"], [78512, "78.5k"], [733000, "733k"]])(
    "formats %s tokens as %s", (count, expected) => expect(formatTokens(count as number)).toBe(expected),
  );

  it.each([[0, "0ms"], [42, "42ms"], [99, "99ms"], [100, "0.1s"], [340, "0.3s"], [1_250, "1.3s"], [9_999, "10.0s"], [10_000, "10s"], [84_000, "1m 24s"], [3_600_000, "1h"]])(
    "formats %s ms as %s", (ms, expected) => expect(formatDuration(ms as number)).toBe(expected),
  );
});

describe("run attribution and timing", () => {
  it("stamps the run on tool groups and reasoning and measures calls from observed times", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted", runId: "run_9" }, 1_000),
      event(2, {
        type: "contextEntriesApplied",
        entries: [item("thought", { type: "reasoningState" }, {
          preview: "**Plan**", source: { type: "assistantOutput", runId: "run_9", turnId: "turn-1" },
        })],
      }, 1_500),
      event(3, {
        type: "toolBatchStarted", runId: "run_9", batchId: "b1",
        calls: [{ callId: "c1", toolName: "read_file", argumentsRef: "sha256:a" }],
      }, 2_000),
      event(4, { type: "toolCallStarted", runId: "run_9", batchId: "b1", callId: "c1" }, 2_500),
      event(5, { type: "toolCallCompleted", runId: "run_9", batchId: "b1", callId: "c1", status: "succeeded", outputBytes: 412 }, 3_750),
      event(6, { type: "runCompleted", runId: "run_9" }, 4_000),
    ]);
    expect(state.activeRun).toBeNull();
    expect(state.entries).toMatchObject([
      { kind: "reasoning", runId: "run_9" },
      { kind: "tool-group", runId: "run_9", calls: [{
        callId: "c1", startedAtMs: 2_500, finishedAtMs: 3_750, durationMs: 1_250, outputBytes: 412,
      }] },
      { kind: "run-summary", runId: "run_9", durationMs: 3_000 },
    ]);
  });

  it("carries the run start onto the active run and leaves a call's duration unknown without its start", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted", runId: "run_9" }, 5_000),
      event(2, { type: "toolCallCompleted", runId: "run_9", batchId: "b1", callId: "c1", status: "succeeded" }, 6_000),
    ]);
    expect(state.activeRun).toMatchObject({ runId: "run_9", startedAtMs: 5_000 });
    expect(state.entries).toMatchObject([{ kind: "tool-group", runId: "run_9", calls: [{ callId: "c1", finishedAtMs: 6_000 }] }]);
    const call = (state.entries[0] as Extract<TranscriptEntry, { kind: "tool-group" }>).calls[0]!;
    expect(call.durationMs).toBeUndefined();
    expect(call.startedAtMs).toBeUndefined();
  });

  it("attributes a context-only tool group to the run its items name", () => {
    const state = applyEvents(emptyTranscript(), [event(1, {
      type: "contextEntriesApplied",
      entries: [
        item("tool", { type: "toolCall", callId: "c1", name: "grep" }, { source: { type: "assistantOutput", runId: "run_4", turnId: "t" } }),
        item("result", { type: "toolResult", callId: "c1", isError: false }, { text: "ok", source: { type: "tool", runId: "run_4", turnId: "t", batchId: "b" } }),
      ],
    })]);
    expect(state.entries).toMatchObject([{ kind: "tool-group", runId: "run_4", status: "succeeded" }]);
  });
});

describe("input a rejected request withdrew", () => {
  const png = `sha256:${"c".repeat(64)}`;
  const runInput = (inputIndex: number) => ({ type: "runInput" as const, runId: "run_1", inputIndex });
  const steering = { type: "steering" as const, runId: "run_1", steeringId: "steering_1", inputIndex: 0 };
  // A text-only model refuses the first request: the input it carried is
  // withdrawn before the run fails.
  const rejectedInput = [
    event(1, { type: "runAccepted", runId: "run_1" }),
    event(2, { type: "runStarted", runId: "run_1" }),
    event(3, { type: "contextEntriesApplied", entries: [
      item("item_1", { type: "message", role: "user" }, { preview: "[image: chart.png]", source: runInput(0),
        content: { blobRef: png, mime: "image/png", providerKind: null, mediaHandle: mediaHandleFor(png) } }),
      item("item_2", { type: "message", role: "user" }, { text: "What does this chart show?", source: runInput(1) }),
    ] }),
    event(4, { type: "turnGenerationCompleted", runId: "run_1", status: "rejected" }),
    event(5, { type: "turnCompleted" }),
    { ...event(6, { type: "contextEntriesRemoved", entryIds: ["item_1", "item_2"], reason: "inputRejected" }),
      joins: { runId: "run_1", turnId: "turn-test" } },
    event(7, { type: "runFailed", runId: "run_1", kind: "requestRejected",
      message: "deepseek-v4-flash accepts text only, so the attached image/png was not sent" }),
  ];
  const messages = (entries: TranscriptEntry[]) => entries.filter((entry) => entry.kind === "message");

  it("marks the run's input as not delivered and keeps its text and media", () => {
    const state = applyEvents(emptyTranscript(), rejectedInput);
    expect(messages(state.entries)).toEqual([{
      kind: "message", key: "item_1", role: "user", runId: "run_1", text: "What does this chart show?", undelivered: true,
      media: [{ handle: mediaHandleFor(png), blobRef: png, mime: "image/png", kind: "image", name: "chart.png" }],
    }]);
    expect(state.entries.at(-1)).toMatchObject({ kind: "run-summary", status: "failed", failureKind: "requestRejected" });
    const [section] = sectionsByRun(state.entries, state.activeRun) as RunSection[];
    expect(section).toMatchObject({ input: { undelivered: true }, summary: { status: "failed" } });
  });

  it("replaces only the withdrawn entry when the removal arrives live", () => {
    const applied = applyEvents(emptyTranscript(), [
      event(1, { type: "contextEntriesApplied", entries: [
        item("earlier", { type: "message", role: "user" }, { text: "Earlier", source: { type: "runInput", runId: "run_0", inputIndex: 0 } }),
      ] }),
      ...rejectedInput.slice(0, 5).map((source) => ({ ...source, cursor: { seq: source.cursor.seq + 1 } })),
    ]);
    const live = applyEvents(applied, rejectedInput.slice(5).map((source) => ({ ...source, cursor: { seq: source.cursor.seq + 1 } })));
    expect(messages(live.entries)).toMatchObject([{ key: "earlier" }, { key: "item_1", undelivered: true }]);
    expect(live.entries[0]).toBe(applied.entries[0]);
    expect(live.entries[0]).not.toHaveProperty("undelivered");
    expect(applied.entries[1]).not.toHaveProperty("undelivered");
  });

  it("marks withdrawn steering and leaves the answered run input delivered", () => {
    const state = applyEvents(emptyTranscript(), [
      event(1, { type: "runStarted", runId: "run_1" }),
      event(2, { type: "contextEntriesApplied", entries: [
        item("item_1", { type: "message", role: "user" }, { text: "Summarise the report", source: runInput(0) }),
      ] }),
      event(3, { type: "turnGenerationCompleted", runId: "run_1", status: "succeeded" }),
      event(4, { type: "contextEntriesApplied", entries: [
        item("item_2", { type: "message", role: "assistant" }, { text: "Reading it now.", source: { type: "assistantOutput", runId: "run_1", turnId: "turn_1" } }),
      ] }),
      event(5, { type: "contextEntriesApplied", entries: [
        item("item_3", { type: "message", role: "user" }, { text: "Use this screenshot too", source: steering }),
        item("item_4", { type: "message", role: "user" }, { preview: "[image: screen.png]", source: { ...steering, inputIndex: 1 },
          content: { blobRef: png, mime: "image/png", providerKind: null, mediaHandle: mediaHandleFor(png) } }),
      ] }),
      event(6, { type: "contextEntriesRemoved", entryIds: ["item_3", "item_4"], reason: "inputRejected" }),
      event(7, { type: "runFailed", runId: "run_1", kind: "requestRejected", message: "text only" }),
    ]);
    expect(messages(state.entries)).toMatchObject([
      { key: "item_1", role: "user" },
      { key: "item_2", role: "assistant" },
      { key: "item_3", role: "user", steering: true, steeringId: "steering_1", undelivered: true, media: [{ name: "screen.png" }] },
    ]);
    expect(state.entries[0]).not.toHaveProperty("undelivered");
    expect(state.entries[1]).not.toHaveProperty("undelivered");
  });

  it("keeps compacted entries as conversation", () => {
    const state = applyEvents(emptyTranscript(), [
      ...rejectedInput.slice(0, 5),
      event(6, { type: "contextEntriesRemoved", entryIds: ["item_1", "item_2"], reason: "providerCompacted" }),
    ]);
    expect(messages(state.entries)).toHaveLength(1);
    expect(messages(state.entries)[0]).not.toHaveProperty("undelivered");
  });

  it.each([2, 3, 5, 6])("gives the same transcript when history loads in pages split after event %i", (split) => {
    const whole = applyEvents(emptyTranscript(), rejectedInput);
    const window = new TranscriptWindow("session-test");
    window.append(rejectedInput.slice(split));
    // A removal whose entries are on an older page has nothing to mark yet.
    expect(messages(window.state.entries).map((entry) => entry.undelivered)).toEqual(split === 2 ? [true] : []);
    window.prepend(rejectedInput.slice(0, split));
    expect(plain(window.state.entries)).toEqual(whole.entries);
    expect(messages(window.state.entries)[0]).toMatchObject({ undelivered: true, sentAtMs: 1 });
    // Replayed events change nothing.
    window.append(rejectedInput);
    expect(plain(window.state.entries)).toEqual(whole.entries);
  });
});
