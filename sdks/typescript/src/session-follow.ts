import { LightspeedTransportError } from "./errors.js";
import { readEventStream } from "./event-stream.js";
import { OPERATION_INFO } from "./generated/operations.js";
import type {
  SessionDraftChange,
  SessionDraftItemView,
  SessionEventView,
  SessionEventsReadResponse,
  SessionFollowNotification,
  SessionFollowUpdate,
} from "./generated/types.js";

const HEARTBEAT_TIMEOUT_MS = 45_000;
const MAX_FRAME_BYTES = 16 * 1024 * 1024;

/** What a follower holds: the last durable sequence applied and the live drafts in
 * display order. Committed events are the caller's to keep. */
export interface SessionFollowState {
  readonly cursor: number;
  readonly drafts: readonly SessionDraftItemView[];
}

/** One update applied by `followSession`: the events it committed and the state after it. */
export interface SessionFollowFrame {
  events: SessionEventView[];
  state: SessionFollowState;
}

type DraftIdentity = Pick<SessionDraftItemView, "runId" | "turnId" | "generation" | "itemId">;

/** The state a follow connection starts from: no drafts, resuming after `after`. */
export function sessionFollowState(after = 0): SessionFollowState {
  return { cursor: after, drafts: [] };
}

/** Whether two drafts are the same live item. */
export function sameSessionDraft(a: DraftIdentity, b: DraftIdentity): boolean {
  return a.runId === b.runId && (a.turnId ?? null) === (b.turnId ?? null) &&
    a.generation === b.generation && a.itemId === b.itemId;
}

/**
 * Apply one update to the state of the connection it arrived on. Render the update's
 * events and the returned drafts together: a frame that commits an item also removes
 * its draft. Unchanged drafts keep their identity.
 *
 * Throws when the update does not continue the state. Reconnect after `state.cursor`
 * and start again from `sessionFollowState(state.cursor)`.
 */
export function applySessionFollowUpdate(state: SessionFollowState, update: SessionFollowUpdate): SessionFollowState {
  const { events, through, drafts: changes } = update;
  if (!Array.isArray(events) || !Array.isArray(changes) || !Number.isSafeInteger(through?.seq) ||
      through.seq - state.cursor !== events.length ||
      events.some((event, index) => event?.cursor?.seq !== state.cursor + index + 1)) {
    throw new LightspeedTransportError("Session follow history is not contiguous");
  }
  let drafts = state.drafts;
  if (changes.length) {
    const next = drafts.slice();
    for (const change of changes) applyDraftChange(next, change);
    drafts = next;
  }
  return through.seq === state.cursor && drafts === state.drafts ? state : { cursor: through.seq, drafts };
}

function applyDraftChange(drafts: SessionDraftItemView[], change: SessionDraftChange): void {
  const identity = change.type === "put" ? change.item : change;
  const index = drafts.findIndex((item) => sameSessionDraft(item, identity));
  switch (change.type) {
    case "put":
      if (index < 0) drafts.push(change.item);
      else drafts[index] = change.item;
      return;
    case "append":
      if (index < 0) throw new LightspeedTransportError("Session follow appended to an unknown draft");
      drafts[index] = { ...drafts[index]!, text: drafts[index]!.text + change.text };
      return;
    case "remove":
      if (index < 0) throw new LightspeedTransportError("Session follow removed an unknown draft");
      drafts.splice(index, 1);
      return;
    default:
      throw new LightspeedTransportError("Unknown session draft change");
  }
}

/**
 * Decode one follow connection into applicable updates. An event too large for a frame
 * arrives through `readOne`, which reads the single event after a cursor. Apply each
 * update with `applySessionFollowUpdate`, starting from `sessionFollowState(after)`.
 */
export async function* readSessionFollowStream(
  body: ReadableStream<Uint8Array>,
  readOne: (after: number) => Promise<SessionEventsReadResponse>,
): AsyncGenerator<SessionFollowUpdate> {
  const notifications: readonly string[] = OPERATION_INFO["session/events/follow"].notifications;
  for await (const { event, data } of readEventStream(body, HEARTBEAT_TIMEOUT_MS, MAX_FRAME_BYTES)) {
    if (event === "session/follow/end") return;
    if (!notifications.includes(event)) throw new LightspeedTransportError("Unknown session follow event");
    let params: unknown;
    try {
      params = JSON.parse(data);
    } catch {
      throw new LightspeedTransportError("Invalid session follow JSON");
    }
    if (!params || typeof params !== "object" || Array.isArray(params)) {
      throw new LightspeedTransportError("Invalid session follow payload");
    }
    const frame = { method: event, params } as SessionFollowNotification;
    if (frame.method === "session/follow/update") {
      yield frame.params;
      continue;
    }
    const after = frame.params.after?.seq;
    if (!Number.isSafeInteger(after)) throw new LightspeedTransportError("Invalid session follow read cursor");
    const { events } = await readOne(after);
    yield { events: events ?? [], through: { seq: after + 1 }, drafts: frame.params.drafts };
  }
}
