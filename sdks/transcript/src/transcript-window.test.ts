import { expect, it } from "vitest";
import type { SessionEventView as SessionEvent, ContextEntryView as SessionItem } from "@lightspeed-ai/sdk";
import { TranscriptWindow } from "./transcript-window.js";

type EventKind = SessionEvent["kind"];
const event = (seq: number, observedAtMs: number, kind: EventKind, sessionId = "session-1"): SessionEvent => ({
  cursor: { seq }, observedAtMs, joins: {}, sessionId, kind,
});
const message = (id: string, role: "user" | "assistant", source: SessionItem["source"], origin?: string): SessionItem => ({
  id, kind: { type: "message", role }, text: `${role} ${id}`, source,
  content: { blobRef: `sha256:${id}`, mime: "text/plain", providerKind: null },
  ...(origin ? { origin } : {}),
});
const applied = (seq: number, at: number, entries: SessionItem[]) =>
  event(seq, at, { type: "contextEntriesApplied", baseRevision: seq - 1, revision: seq, entries } as EventKind);
const accepted = (seq: number, at: number, runId: string, actor?: string) =>
  event(seq, at, { type: "runAccepted", runId, source: { type: "input", entries: [] },
    ...(actor ? { requestedBy: { kind: "actor", id: actor } } : {}) } as EventKind);
const input = (id: string, runId: string, origin?: string) => message(id, "user", { type: "runInput", runId, inputIndex: 0 }, origin);
const messages = (window: TranscriptWindow) => window.state.entries.filter((entry) => entry.kind === "message");

it("stamps messages with acceptance time and the authenticated requester", () => {
  const window = new TranscriptWindow("session-1");
  window.append([
    accepted(1, 1_000, "run-1", "user-priya"),
    event(2, 1_500, { type: "runStarted", runId: "run-1" }),
    applied(3, 2_000, [input("entry-1", "run-1", "user:someone-else")]),
    applied(4, 3_000, [message("entry-2", "assistant", { type: "assistantOutput", runId: "run-1", turnId: "turn-1" })]),
  ]);
  expect(messages(window)).toMatchObject([
    { key: "entry-1", sentAtMs: 1_000, author: { kind: "actor", id: "user-priya", source: "requestedBy" } },
    { key: "entry-2", sentAtMs: 3_000 },
  ]);
  expect(messages(window)[1]).not.toHaveProperty("author");
});

it("stamps steering with its own acceptance", () => {
  const window = new TranscriptWindow("session-1");
  window.append([
    accepted(1, 1_000, "run-1", "user-ada"),
    event(2, 4_000, { type: "runSteeringAccepted", runId: "run-1", steeringId: "steer-1", input: [],
      requestedBy: { kind: "actor", id: "user-marco" } }),
    applied(3, 6_000, [message("entry-3", "user", { type: "steering", runId: "run-1", steeringId: "steer-1", inputIndex: 0 })]),
  ]);
  expect(messages(window)).toMatchObject([{ key: "entry-3", sentAtMs: 4_000, author: { id: "user-marco" } }]);
});

it("corrects provisional times and authors when an older page arrives", () => {
  const window = new TranscriptWindow("session-1");
  window.append([applied(5, 5_000, [input("entry-1", "run-1")])]);
  expect(messages(window)).toMatchObject([{ key: "entry-1", sentAtMs: 5_000 }]);
  expect(messages(window)[0]).not.toHaveProperty("author");
  window.prepend([accepted(4, 4_000, "run-1", "user-priya")]);
  expect(messages(window)).toMatchObject([{ key: "entry-1", sentAtMs: 4_000, author: { id: "user-priya" } }]);
});

it("derives metadata again only for events that can change it", () => {
  const window = new TranscriptWindow("session-1");
  window.append([accepted(1, 1_000, "run-1", "user-priya"), applied(2, 2_000, [input("entry-1", "run-1")])]);
  const stamped = messages(window)[0];
  window.append([event(3, 3_000, { type: "runStarted", runId: "run-1" }), event(4, 3_500, { type: "turnStarted", runId: "run-1", turnId: "turn-1" } as EventKind)]);
  expect(messages(window)[0]).toBe(stamped);
  // An unrelated acceptance re-derives without replacing unchanged entries.
  window.append([accepted(5, 9_000, "run-2", "user-marco")]);
  expect(messages(window)[0]).toBe(stamped);
});

const withdrawn = (seq: number, at: number, entryIds: string[], reason: "inputRejected" | "providerCompacted" = "inputRejected") =>
  event(seq, at, { type: "contextEntriesRemoved", baseRevision: seq - 1, revision: seq, entryIds, reason });

it("keeps a withdrawn message marked, with its time and author, through live events and older pages", () => {
  const window = new TranscriptWindow("session-1");
  window.append([accepted(2, 2_000, "run-1", "user-priya"), applied(3, 3_000, [input("entry-1", "run-1")])]);
  // The removal arrives in a later live batch, which does not derive metadata again.
  window.append([withdrawn(4, 4_000, ["entry-1"])]);
  expect(messages(window)).toMatchObject([
    { key: "entry-1", undelivered: true, sentAtMs: 2_000, author: { id: "user-priya" } },
  ]);
  // The next message annotates every entry again.
  window.append([accepted(5, 9_000, "run-2", "user-marco"), applied(6, 9_500, [input("entry-2", "run-2")])]);
  expect(messages(window)).toMatchObject([
    { key: "entry-1", undelivered: true, sentAtMs: 2_000, author: { id: "user-priya" } },
    { key: "entry-2", sentAtMs: 9_000, author: { id: "user-marco" } },
  ]);
  expect(messages(window)[1]).not.toHaveProperty("undelivered");
  window.prepend([applied(1, 1_000, [message("entry-0", "assistant", { type: "assistantOutput", runId: "run-0", turnId: "turn-0" })])]);
  expect(messages(window)).toMatchObject([
    { key: "entry-0" },
    { key: "entry-1", undelivered: true, sentAtMs: 2_000, author: { id: "user-priya" } },
    { key: "entry-2" },
  ]);
});

it("marks a withdrawn message once the older page holding it arrives, and never a compacted one", () => {
  const window = new TranscriptWindow("session-1");
  window.append([withdrawn(4, 4_000, ["entry-1"]), withdrawn(5, 5_000, ["entry-0"], "providerCompacted")]);
  expect(messages(window)).toEqual([]);
  window.prepend([
    applied(1, 1_000, [input("entry-0", "run-0")]),
    accepted(2, 2_000, "run-1", "user-priya"),
    applied(3, 3_000, [input("entry-1", "run-1")]),
  ]);
  expect(messages(window)).toMatchObject([{ key: "entry-0" }, { key: "entry-1", undelivered: true, sentAtMs: 2_000 }]);
  expect(messages(window)[0]).not.toHaveProperty("undelivered");
});
