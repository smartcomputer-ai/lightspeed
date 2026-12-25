import {
  applySessionFollowUpdate, readSessionFollowStream, sessionFollowState,
  type SessionDraftItemView, type SessionFollowState,
} from "@lightspeed-ai/sdk";
import type { SessionEventView as SessionEvent, SessionEventsReadResponse as SessionEventsPage } from "@lightspeed-ai/sdk";
import type { TranscriptEntry, TranscriptState } from "./transcript.js";

/** Apply one follow connection. Each update's events and drafts hold at the same cursor,
 * so render them together. Return false from `onUpdate` to stop reading. */
export async function consumeFollow(
  body: ReadableStream<Uint8Array>,
  after: number,
  readOne: (cursor: number) => Promise<SessionEventsPage>,
  onUpdate: (events: SessionEvent[], state: SessionFollowState) => boolean,
) {
  let state = sessionFollowState(after);
  for await (const update of readSessionFollowStream(body, readOne)) {
    state = applySessionFollowUpdate(state, update);
    if (!onUpdate(update.events, state)) return;
  }
}

function draftKey(item: SessionDraftItemView) {
  return JSON.stringify([item.runId, item.turnId ?? null, item.generation, item.itemId]);
}

function toolKey(runId: string | undefined, callId: string): string {
  return JSON.stringify([runId, callId]);
}

/** Overlay live output without changing the committed transcript or row identity. */
export function withFollowDrafts(state: TranscriptState, drafts: readonly SessionDraftItemView[]): TranscriptState {
  if (!drafts.length) return state;
  // A tool draft shows the output of the committed call it names.
  const toolDrafts = new Map(drafts.flatMap((item) => item.kind === "tool" && item.callId
    ? [[toolKey(item.runId, item.callId), item] as const] : []));
  const attached = new Set<SessionDraftItemView>();
  const entries = !toolDrafts.size ? state.entries.slice() : state.entries.map((entry): TranscriptEntry => {
    if (entry.kind !== "tool-group" || entry.calls.length !== 1 || !entry.calls[0]?.external) return entry;
    const call = entry.calls[0]!;
    const item = toolDrafts.get(toolKey(entry.runId, entry.key));
    if (!item) return entry;
    attached.add(item);
    // When no output is available yet, the agent's title is the entire draft.
    if (call.status !== "running" || item.text === call.toolName) return entry;
    return { ...entry, calls: [{ ...call, output: item.text }] };
  });
  for (const item of drafts) {
    const common = { key: `draft-${draftKey(item)}`, runId: item.runId };
    if (item.kind === "tool") {
      if (attached.has(item) || state.runPhases.get(item.runId) === "terminal") continue;
      // The call can precede the loaded history window.
      entries.push({ ...common, kind: "tool-group", status: "running", calls: [{
        callId: item.itemId, toolName: "Tool activity", status: "running", isError: false, output: item.text,
      }] });
      continue;
    }
    const text = { ...common, ...(item.turnId ? { turnId: item.turnId } : {}), text: item.text };
    // The follow protocol sends a turn ID for native drafts. External
    // assistant drafts have the same provenance as their committed messages.
    entries.push(item.kind === "assistant"
      ? { ...text, kind: "message", role: "assistant", ...(item.turnId == null ? { external: true } : {}) }
      : { ...text, kind: "reasoning" });
  }
  return { ...state, entries };
}

/** Whether an entry is live output overlaid by `withFollowDrafts`, not yet committed. */
export function isFollowDraft(entry: { key: string }): boolean {
  return entry.key.startsWith("draft-");
}
