import { LightspeedTransportError } from "./errors.js";
import { readEventStream } from "./event-stream.js";
import { OPERATION_INFO } from "./generated/operations.js";
import type { SessionEventsReadResponse, SessionFollowNotification } from "./generated/types.js";

export async function* readSessionFollowStream(
  body: ReadableStream<Uint8Array>,
  after: number,
  readOne: (after: number) => Promise<SessionEventsReadResponse>,
): AsyncGenerator<Exclude<SessionFollowNotification, { method: "session/follow/read" }>> {
  let cursor = after;
  let revision: number | undefined;
  for await (const { event, data } of readEventStream(body, 45_000, 16 * 1024 * 1024)) {
    if (event === "session/follow/end") return;
    if (!(OPERATION_INFO["session/events/follow"].notifications as readonly string[]).includes(event)) {
      throw new LightspeedTransportError("Unknown session follow event");
    }
    let params: unknown;
    try {
      params = JSON.parse(data);
    } catch {
      throw new LightspeedTransportError("Invalid session follow JSON");
    }
    if (!params || typeof params !== "object" || Array.isArray(params)) {
      throw new LightspeedTransportError("Invalid session follow payload");
    }
    let frame = { method: event, params } as SessionFollowNotification;
    if (frame.method === "session/follow/read") {
      if (frame.params.after?.seq !== cursor || frame.params.through?.seq !== cursor + 1) {
        throw new LightspeedTransportError("Invalid session follow read cursor");
      }
      const events = (await readOne(cursor)).events ?? [];
      frame = { method: "session/follow/events", params: { events, through: frame.params.through } };
    }
    if (frame.method === "session/follow/events") {
      const { events, through } = frame.params;
      if (!Array.isArray(events) || !events.length || events.at(-1)?.cursor?.seq !== through?.seq ||
          events.some((entry, index) => entry?.cursor?.seq !== cursor + index + 1)) {
        throw new LightspeedTransportError("Session follow history is not contiguous");
      }
      cursor = through.seq;
    } else {
      if (frame.params.head?.seq !== cursor ||
          (frame.method === "session/follow/delta" && (revision === undefined ||
            frame.params.fromRevision !== revision || frame.params.revision < revision))) {
        throw new LightspeedTransportError("Session follow snapshot is out of date", {
          cause: new Error("Draft revision or durable cursor mismatch"),
        });
      }
      revision = frame.params.revision;
    }
    yield frame;
  }
}
