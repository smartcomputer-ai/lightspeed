import { readSessionFollowStream, type SessionDraftItemView } from "@lightspeed-ai/sdk";
import type { SessionEvent, SessionEventsPage } from "@/api";
import type { TranscriptEntry } from "./transcript";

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
  onDrafts: (drafts: TranscriptEntry[]) => boolean | void,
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
    const entries = [...items.values()].map((item): TranscriptEntry => {
      const common = { key: `draft-${key(item)}`, runId: item.runId,
        ...(item.turnId ? { turnId: item.turnId } : {}), text: (item.startOffset > 0 ? "…" : "") + item.text };
      switch (item.kind) {
        case "assistant": return { ...common, kind: "message", role: "assistant" };
        case "reasoning": return { ...common, kind: "reasoning" };
        case "tool": return { ...common, kind: "marker", tone: "muted", pending: true };
      }
    });
    if (onDrafts(entries) === false) return;
  }
}
