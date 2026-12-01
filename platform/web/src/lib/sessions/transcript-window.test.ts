import { expect, it } from "vitest";
import type { SessionEvent, SessionItem } from "@/api";
import { TranscriptWindow } from "./transcript-window";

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
