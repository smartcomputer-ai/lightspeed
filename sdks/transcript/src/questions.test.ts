import { describe, expect, it } from "vitest";
import type { SessionEventView as SessionEvent, ContextEntryView as SessionItem } from "@lightspeed-ai/sdk";
import type { InteractionView } from "@lightspeed-ai/sdk";
import { withFollowDrafts } from "./follow.js";
import { answerLabel, foldQuestions } from "./questions.js";
import { sectionsByRun, type RunSection } from "./run-sections.js";
import { applyEvents, emptyTranscript, type TranscriptEntry } from "./transcript.js";
import { TranscriptWindow } from "./transcript-window.js";

/// Questions show once, where they were asked: the reducer places the row,
/// the fold removes what would repeat it, whichever order things arrive in.

type EventKind = SessionEvent["kind"];
let seq = 0;
const at = (kind: EventKind, joins: SessionEvent["joins"] = {}): SessionEvent =>
  ({ cursor: { seq: ++seq }, observedAtMs: 1_000 + seq, joins, sessionId: "s", kind });

const codexQuestion: InteractionView = {
  interactionId: "interaction_1", runId: "run_1", kind: "input", blocking: false, requestedAtMs: 0,
  subject: { kind: "question", message: "Codex keeps working while you answer. Your answer continues the conversation." },
  fields: [{ id: "pattern", title: "Which pattern should I test?", input: {
    type: "choice", allowOther: true, options: [{ value: "glider", label: "Glider" }, { value: "blinker", label: "Blinker" }],
  } }],
};

const askUser: InteractionView = {
  interactionId: "interaction_2", runId: "run_1", kind: "input", blocking: false, requestedAtMs: 0,
  subject: { kind: "question", message: "Which pattern should I test?" },
  fields: [{ id: "answer", input: { type: "text" } }],
};

const entry = (id: string, role: "user" | "assistant", text: string, source: SessionItem["source"], origin?: string): SessionItem => ({
  id, kind: { type: "message", role }, text, source,
  content: { blobRef: `sha256:${id}`, mime: "text/plain", providerKind: null }, ...(origin ? { origin } : {}),
});
const agentMessage = (id: string, text: string) =>
  at({ type: "externalEntriesCommitted", entries: [entry(id, "assistant", text, { type: "externalAgent", runId: "run_1" })] }, { runId: "run_1" });
const requested = (interaction: InteractionView, toolCallId?: string) =>
  at({ type: "interactionRequested", runId: interaction.runId, interaction }, { runId: interaction.runId, ...(toolCallId ? { toolCallId } : {}) });
const QUESTION_TEXT = "Which pattern should I test?\n\n- Glider\n- Blinker";

function shown(events: SessionEvent[]): TranscriptEntry[] {
  return foldQuestions(applyEvents(emptyTranscript(), events).entries);
}

describe("question rows", () => {
  it("places an input request where it was asked and settles it from the response", () => {
    seq = 0;
    let state = applyEvents(emptyTranscript(), [at({ type: "runStarted", runId: "run_1" }), requested(codexQuestion)]);
    expect(state.entries).toEqual([{
      kind: "question", key: "interaction-interaction_1", runId: "run_1", interaction: codexQuestion, status: "open",
    }]);
    state = applyEvents(state, [at({
      type: "interactionResponded", runId: "run_1", interactionId: "interaction_1", action: "accept",
      values: { pattern: "glider" }, note: "first", respondedBy: { kind: "actor", id: "ada" },
    })]);
    expect(state.entries[0]).toMatchObject({
      status: "answered", values: { pattern: "glider" }, note: "first", respondedBy: { kind: "actor", id: "ada" }, settledAtMs: 1_003,
    });
  });

  it.each([
    ["decline", "dismissed"],
    ["expired", "expired"],
  ] as const)("settles on %s as %s", (how, status) => {
    seq = 0;
    const request = requested(codexQuestion);
    const settle = how === "expired"
      ? at({ type: "interactionExpired", runId: "run_1", interactionId: "interaction_1" })
      : at({ type: "interactionResponded", runId: "run_1", interactionId: "interaction_1", action: "decline" });
    expect(applyEvents(emptyTranscript(), [request, settle]).entries[0]).toMatchObject({ status, settledAtMs: 1_002 });
  });

  it("never makes an approval a row", () => {
    seq = 0;
    const approval: InteractionView = { ...codexQuestion, kind: "approval", blocking: true };
    expect(applyEvents(emptyTranscript(), [requested(approval)]).entries).toEqual([]);
  });

  it("keeps settled rows when an older page rebuilds the window", () => {
    seq = 0;
    const events = [at({ type: "runStarted", runId: "run_1" }), requested(codexQuestion),
      at({ type: "interactionResponded", runId: "run_1", interactionId: "interaction_1", action: "accept", values: { pattern: "blinker" } })];
    const window = new TranscriptWindow();
    window.append(events.slice(1));
    window.prepend(events.slice(0, 1));
    expect(window.state.entries.find((item) => item.kind === "question")).toMatchObject({ status: "answered", values: { pattern: "blinker" } });
  });
});

describe("showing a question once", () => {
  it.each(["before", "after"])("hides the agent's own question message committed %s the request", (order) => {
    seq = 0;
    const message = agentMessage("question-text", QUESTION_TEXT);
    const earlier = agentMessage("earlier", "Let me look at the board first.");
    const events = order === "before"
      ? [earlier, message, requested(codexQuestion)]
      : [earlier, requested(codexQuestion), message];
    expect(shown(events).map((item) => item.key)).toEqual(["earlier", "interaction-interaction_1"]);
  });

  it("hides a formatted day trip question in both live and committed output", () => {
    seq = 0;
    const trip: InteractionView = {
      ...codexQuestion,
      subject: { kind: "question", message: "Where would you go for a day trip?" },
      fields: [{ id: "trip", title: "Destination", input: { type: "choice", options: [
        { value: "lucerne", label: "Lucerne" }, { value: "bern", label: "Bern" }, { value: "zurich", label: "Zurich" },
      ] } }],
    };
    const intro = agentMessage("intro", "I’ll send one question with three choices.");
    const request = requested(trip);
    const text = "**Where would you go for a day trip?**\n\n- **Lucerne**\n- Bern\n- Zurich";
    const expected = ["intro", "interaction-interaction_1"];
    const state = applyEvents(emptyTranscript(), [intro, request]);
    const withDraft = withFollowDrafts(state, [{
      kind: "assistant", itemId: "day-trip", generation: "instance", runId: "run_1", text,
    }]);
    expect(foldQuestions(withDraft.entries).map((item) => item.key)).toEqual(expected);
    expect(shown([intro, request, agentMessage("day-trip", text)]).map((item) => item.key)).toEqual(expected);
  });

  it.each(["\n", "\n\n"])("keeps the surrounding text and links when the question follows %j", (separator) => {
    seq = 0;
    const intro = "I finished the first check.";
    const result = "See the [saved report](file:report.csv).";
    const message = agentMessage("question-with-report", `${intro}${separator}${QUESTION_TEXT}\n\n${result}`);
    expect(shown([requested(codexQuestion), message])).toMatchObject([
      { kind: "question" }, { kind: "message", key: "question-with-report", text: `${intro}\n\n${result}` },
    ]);
  });

  it("deduplicates a multi-field form when all of its exact choices are present", () => {
    seq = 0;
    const form: InteractionView = {
      ...codexQuestion,
      fields: [...codexQuestion.fields!, { id: "size", title: "Which size?", input: { type: "choice",
        options: [{ value: "Small" }, { value: "Medium" }],
      } }],
    };
    const otherText = "The board currently has a maximum of 100 cells.";
    const request = requested(form);
    const complete = agentMessage("two-questions", `${QUESTION_TEXT}\n\n${otherText}\n\nWhich size?\n\n1. Small\n2. Medium`);
    expect(shown([request, complete])).toMatchObject([
      { kind: "question" }, { kind: "message", key: "two-questions", text: otherText },
    ]);
    expect(shown([request, agentMessage("one-question", QUESTION_TEXT)]))
      .toMatchObject([{ kind: "question" }, { kind: "message", text: QUESTION_TEXT }]);
  });

  it.each([
    "Which pattern should I test? I already saved the results.",
    "Which pattern should I test?\n\n- Glider (period four)\n- Blinker",
    `\`\`\`markdown\n${QUESTION_TEXT}\n\`\`\``,
  ])("keeps assistant text that is not the displayed question and options", (text) => {
    seq = 0;
    expect(shown([requested(codexQuestion), agentMessage("agent-output", text)]))
      .toMatchObject([{ kind: "question" }, { kind: "message", text }]);
  });

  it("pairs with the newest matching message of the same run only", () => {
    seq = 0;
    const otherRun = at({ type: "externalEntriesCommitted", entries: [
      entry("other-run", "assistant", QUESTION_TEXT, { type: "externalAgent", runId: "run_0" }),
    ] }, { runId: "run_0" });
    const keys = shown([otherRun, agentMessage("first", QUESTION_TEXT), agentMessage("second", QUESTION_TEXT), requested(codexQuestion)])
      .map((item) => item.key);
    expect(keys).toEqual(["other-run", "first", "interaction-interaction_1"]);
  });

  it("stays where it was asked without a matching message", () => {
    seq = 0;
    expect(shown([agentMessage("note", "Something else entirely"), requested(codexQuestion)]).map((item) => item.key))
      .toEqual(["note", "interaction-interaction_1"]);
  });

  it("stands in for the ask_user call that raised it, and drops a group it emptied", () => {
    seq = 0;
    const batch = (calls: string[]) => at({ type: "toolBatchStarted", runId: "run_1", turnId: "t1", batchId: `batch-${calls[0]}`, calls: calls.map((callId) => ({
      callId, toolName: callId.startsWith("ask") ? "ask_user" : "read_file", argumentsRef: `sha256:${callId}`,
    })) } as EventKind, { runId: "run_1" });
    const alone = shown([batch(["ask"]), requested(askUser, "ask")]);
    expect(alone.map((item) => item.kind)).toEqual(["question"]);

    const mixed = shown([batch(["ask-2", "read"]), requested({ ...askUser, interactionId: "interaction_3" }, "ask-2")]);
    expect(mixed).toMatchObject([{ kind: "tool-group", calls: [{ callId: "read" }] }, { kind: "question" }]);
    // The same filtered group on every derivation, so memoized sections hold.
    const entries = applyEvents(emptyTranscript(), [batch(["ask-3", "read-3"]), requested({ ...askUser, interactionId: "interaction_4" }, "ask-3")]).entries;
    expect(foldQuestions(entries)[0]).toBe(foldQuestions(entries)[0]);
  });

  it("keeps a failed ask_user call that raised no question", () => {
    seq = 0;
    const entries = shown([
      at({ type: "toolBatchStarted", runId: "run_1", turnId: "t1", batchId: "b", calls: [{ callId: "ask", toolName: "ask_user", argumentsRef: "sha256:a" }] } as EventKind, { runId: "run_1" }),
      at({ type: "toolCallCompleted", runId: "run_1", batchId: "b", callId: "ask", status: "failed" } as EventKind, { runId: "run_1" }),
    ]);
    expect(entries).toMatchObject([{ kind: "tool-group", calls: [{ callId: "ask", status: "failed" }] }]);
  });

  it("hides delivered input only when the settled question row is loaded", () => {
    seq = 0;
    const request = requested(codexQuestion);
    const response = at({ type: "interactionResponded", runId: "run_1", interactionId: "interaction_1",
      action: "accept", values: { pattern: "glider" } });
    const answer = at({ type: "contextEntriesApplied", baseRevision: 0, revision: 1, entries: [
      entry("answer-input", "user", "> Which pattern?\n\nGlider", { type: "runInput", runId: "run_2", inputIndex: 0 }, "interaction:interaction_1"),
      entry("typed", "user", "Thanks", { type: "runInput", runId: "run_3", inputIndex: 0 }, "user:ada"),
    ] } as EventKind, { runId: "run_2" });
    expect(shown([response, answer]).map((item) => item.key)).toEqual(["answer-input", "typed"]);
    expect(shown([request, answer]).map((item) => item.key)).toEqual(["interaction-interaction_1", "answer-input", "typed"]);
    expect(shown([request, response, answer]).map((item) => item.key)).toEqual(["interaction-interaction_1", "typed"]);
  });

  it("keeps unchanged entries by identity and the array itself without questions", () => {
    seq = 0;
    const entries = applyEvents(emptyTranscript(), [agentMessage("plain", "Hello")]).entries;
    expect(foldQuestions(entries)).toBe(entries);
  });
});

describe("questions in run sections", () => {
  it("lifts a finished run's questions out of the fold and keeps a live run's where they were asked", () => {
    seq = 0;
    const events = [
      at({ type: "runStarted", runId: "run_1" }),
      at({ type: "contextEntriesApplied", baseRevision: 0, revision: 1, entries: [
        entry("ask", "user", "Test the board", { type: "runInput", runId: "run_1", inputIndex: 0 }),
      ] } as EventKind, { runId: "run_1" }),
      agentMessage("question-text", QUESTION_TEXT),
      requested(codexQuestion),
    ];
    const live = applyEvents(emptyTranscript(), events);
    const [running] = sectionsByRun(live.entries, live.activeRun) as RunSection[];
    expect(running!.work.map((item) => item.kind)).toEqual(["question"]);

    const done = applyEvents(live, [at({ type: "runCompleted", runId: "run_1", output: null })]);
    const [finished] = sectionsByRun(done.entries, done.activeRun) as RunSection[];
    expect(finished!.work).toEqual([]);
    expect(finished!.questions?.map((item) => item.key)).toEqual(["interaction-interaction_1"]);
  });

  it("joins a question raised after its run's summary to that run", () => {
    seq = 0;
    const entries: TranscriptEntry[] = [
      { kind: "message", key: "ask", role: "user", text: "go", runId: "run_1" },
      { kind: "run-summary", key: "done", runId: "run_1", status: "completed", usageComplete: true },
      { kind: "question", key: "interaction-interaction_1", runId: "run_1", interaction: codexQuestion, status: "open" },
    ];
    const sections = sectionsByRun(entries, null);
    expect(sections).toHaveLength(1);
    expect((sections[0] as RunSection).questions).toHaveLength(1);
  });
});

describe("answer labels", () => {
  const choice = codexQuestion.fields![0]!;
  it.each([
    [choice, "glider", "Glider"],
    [choice, "Pulsar", "Pulsar"],
    [{ ...choice, input: { ...choice.input, multiple: true } }, ["glider", "blinker"], "Glider, Blinker"],
    [{ id: "flag", input: { type: "boolean" as const } }, true, "yes"],
    [{ id: "flag", input: { type: "boolean" as const } }, false, "no"],
    [{ id: "n", input: { type: "number" as const } }, 3, "3"],
    [choice, undefined, null],
  ])("reads %j = %j as %j", (field, value, label) => {
    expect(answerLabel(field, value)).toBe(label);
  });
});
