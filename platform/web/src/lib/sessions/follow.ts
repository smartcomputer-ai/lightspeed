import { readSessionFollowStream, type SessionDraftItemView } from "@lightspeed-ai/sdk";
import type { SessionEvent, SessionEventsPage } from "@/api";
import type { TranscriptEntry, TranscriptState } from "./transcript";

const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });
function key(item: Pick<SessionDraftItemView, "runId" | "turnId" | "generation" | "itemId">) {
  return JSON.stringify([item.runId, item.turnId, item.generation, item.itemId]);
}

/** Every connection starts with a complete snapshot, after its catch-up events. */
export async function consumeFollow(
  body: ReadableStream<Uint8Array>,
  after: number,
  readOne: (cursor: number) => Promise<SessionEventsPage>,
  onEvents: (events: SessionEvent[], through: number) => void,
  onDrafts: (drafts: SessionDraftItemView[]) => boolean | void,
) {
  const items = new Map<string, SessionDraftItemView>();
  for await (const frame of readSessionFollowStream(body, after, readOne)) {
    switch (frame.method) {
      case "session/follow/events": {
        onEvents(frame.params.events, frame.params.through.seq);
        continue;
      }
      case "session/follow/snapshot":
        items.clear();
        for (const item of frame.params.items) items.set(key(item), item);
        break;
      case "session/follow/delta":
        for (const change of frame.params.changes) {
          if (change.type === "put") {
            items.set(key(change.item), change.item);
          } else if (change.type === "remove") {
            items.delete(key(change));
          } else {
            const item = items.get(key(change));
            if (!item || change.fromOffset !== item.endOffset ||
                change.endOffset - change.fromOffset !== encoder.encode(change.text).length ||
                change.startOffset < item.startOffset || change.startOffset > change.endOffset) {
              throw new Error("Session draft offset gap");
            }
            let text = item.text + change.text;
            if (change.startOffset > item.startOffset) {
              text = decoder.decode(encoder.encode(text).subarray(change.startOffset - item.startOffset));
            }
            items.set(key(item), { ...item, text, startOffset: change.startOffset, endOffset: change.endOffset });
          }
        }
        break;
      default: throw new Error("Unknown session follow event");
    }
    if (onDrafts([...items.values()]) === false) return;
  }
}

function draftText(item: SessionDraftItemView): string {
  return (item.startOffset > 0 ? "…" : "") + item.text;
}

function toolKey(runId: string | undefined, itemId: string): string {
  return JSON.stringify([runId, itemId]);
}

/** Overlay live output without changing the committed transcript or row identity. */
export function withFollowDrafts(state: TranscriptState, drafts: SessionDraftItemView[]): TranscriptState {
  if (!drafts.length) return state;
  const toolDrafts = new Map(drafts.filter((item) => item.kind === "tool")
    .map((item) => [toolKey(item.runId, item.itemId), item]));
  const entries = !toolDrafts.size ? state.entries.slice() : state.entries.map((entry): TranscriptEntry => {
    if (entry.kind !== "tool-group" || entry.calls.length !== 1 || !entry.calls[0]?.external) return entry;
    const call = entry.calls[0]!;
    // ACP gives the call and its result draft the same instance and start sequence.
    // A history window that begins at the terminal result already has its result key.
    const id = toolKey(entry.runId, entry.key.replace(/-call$/, "-result"));
    const item = toolDrafts.get(id);
    if (!item) return entry;
    toolDrafts.delete(id);
    // When no output is available yet, the agent's title is the entire draft.
    if (call.status !== "running" || (item.startOffset === 0 && item.text === call.toolName)) return entry;
    return { ...entry, calls: [{ ...call, output: draftText(item) }] };
  });
  for (const item of drafts) {
    const common = { key: `draft-${key(item)}`, runId: item.runId };
    if (item.kind === "tool") {
      if (!toolDrafts.has(toolKey(item.runId, item.itemId)) || state.runPhases.get(item.runId) === "terminal") continue;
      // The call can precede the loaded history window.
      entries.push({ ...common, kind: "tool-group", status: "running", calls: [{
        callId: item.itemId, toolName: "Tool activity", status: "running", isError: false, output: draftText(item),
      }] });
      continue;
    }
    const text = { ...common, ...(item.turnId ? { turnId: item.turnId } : {}), text: draftText(item) };
    entries.push(item.kind === "assistant" ? { ...text, kind: "message", role: "assistant" } : { ...text, kind: "reasoning" });
  }
  return { ...state, entries };
}
