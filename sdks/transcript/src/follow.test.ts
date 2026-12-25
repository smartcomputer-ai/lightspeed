import { expect, it } from "vitest";
import type { SessionDraftItemView } from "@lightspeed-ai/sdk";
import type { SessionEventView as SessionEvent, SessionEventsReadResponse as SessionEventsPage, ContextEntryView as SessionItem } from "@lightspeed-ai/sdk";
import { consumeFollow, withFollowDrafts } from "./follow.js";
import { applyEvents, emptyTranscript } from "./transcript.js";

const key = { generation: "attempt1", runId: "run_1", turnId: "turn_1", itemId: "m" };
function stream(frames: [string, unknown][]) {
  return new Response(frames.map(([event, params]) =>
    `event: session/follow/${event}\ndata: ${JSON.stringify(params)}\n\n`).join("")).body!;
}
const message = (seq: number): SessionEvent => ({
  sessionId: "session", joins: { runId: key.runId }, cursor: { seq }, observedAtMs: seq,
  // Follow delivery does not look at the event kind.
  kind: { type: "sessionClosed" } as SessionEvent["kind"],
});

it("renders each frame's events with the drafts that hold at its cursor", async () => {
  const output: [number[], string[]][] = [];
  await consumeFollow(stream([
    ["update", { events: [], through: { seq: 2 }, drafts: [{ type: "put", item: { ...key, kind: "assistant", text: "Hé" } }] }],
    ["update", { events: [], through: { seq: 2 }, drafts: [{ ...key, type: "append", text: "llo" }] }],
    // The frame that commits the message removes its draft.
    ["update", { events: [message(3)], through: { seq: 3 }, drafts: [{ ...key, type: "remove" }] }],
  ]), 2, () => { throw new Error("unexpected read"); }, (events, state) => {
    output.push([events.map((event) => event.cursor.seq),
      withFollowDrafts(emptyTranscript(), state.drafts).entries.map((d) => "text" in d ? d.text : "")]);
    return true;
  });
  expect(output).toEqual([[[], ["Hé"]], [[], ["Héllo"]], [[3], []]]);
});

it("rejects a frame that skips a durable event", async () => {
  const body = stream([["update", { events: [message(4)], through: { seq: 4 }, drafts: [] }]]);
  await expect(consumeFollow(body, 2, () => { throw new Error(); }, () => true)).rejects.toThrow("not contiguous");
});

it("reads an oversized event and applies it with its frame's drafts", async () => {
  const seen: number[] = [];
  await consumeFollow(stream([["read", { after: { seq: 2 }, drafts: [] }]]), 2,
    async (cursor): Promise<SessionEventsPage> => ({ events: [message(cursor + 1)], complete: true }),
    (events, state) => { seen.push(...events.map((event) => event.cursor.seq), state.cursor); return true; });
  expect(seen).toEqual([3, 3]);
});

it("folds each ACP tool draft into its original row as output arrives and commits", () => {
  const runId = "run_1";
  const step = (toolName: string, status: "running" | "failed", durationMs?: number) => ({
    summary: { group: "execute" as const, verb: toolName }, toolName, status, isError: status === "failed",
    ...(durationMs ? { durationMs } : {}),
  });
  const committed = (seq: number, entry: Omit<SessionItem, "content" | "source">): SessionEvent => ({
    sessionId: "session", joins: { runId }, cursor: { seq }, observedAtMs: seq,
    kind: { type: "externalEntriesCommitted", entries: [{
      ...entry, content: { blobRef: `sha256:${entry.id}`, mime: "text/plain", providerKind: null },
      source: { type: "externalAgent", runId },
    }] },
  });
  const call = (seq: number, title: string) => committed(seq, {
    id: `instance-${seq}-call`, providerItemId: `native-${seq}`,
    kind: { type: "toolCall", callId: `instance-${seq}-call`, name: title }, display: step(title, "running"),
  });
  const draft = (seq: number, text: string): SessionDraftItemView => ({
    kind: "tool", itemId: `instance-${seq}-result`, callId: `instance-${seq}-call`, generation: "instance", runId, text,
  });
  const state = applyEvents(emptyTranscript(), [call(1, "Build A"), call(2, "Build B")]);
  const title = draft(1, "Build A");
  const output = draft(2, "Compiling B");
  expect(withFollowDrafts(state, [output, title]).entries).toMatchObject([
    { key: "instance-1-call", calls: [{ toolName: "Build A" }] },
    { key: "instance-2-call", calls: [{ toolName: "Build B", output: "Compiling B" }] },
  ]);
  expect(withFollowDrafts(state, [output, title]).entries[0]).toBe(state.entries[0]);
  expect(state.entries[1]).not.toHaveProperty("calls.0.output");
  const result = committed(3, {
    id: output.itemId, providerItemId: "native-2",
    kind: { type: "toolResult", callId: "instance-2-call", isError: true },
    text: "Build B failed", display: step("Build B", "failed", 1200),
  });
  // The frame that commits the result also removes its draft.
  const withResult = applyEvents(state, [result]);
  expect(withFollowDrafts(withResult, [title]).entries).toMatchObject([
    { key: "instance-1-call", calls: [{ toolName: "Build A", status: "running" }] },
    { key: "instance-2-call", calls: [{ status: "failed", output: "Build B failed", durationMs: 1200 }] },
  ]);
  expect(withFollowDrafts(emptyTranscript(), [output]).entries).toMatchObject([
    { kind: "tool-group", runId, calls: [{ status: "running", output: "Compiling B" }] },
  ]);
});
