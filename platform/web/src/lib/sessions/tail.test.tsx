// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { SessionEvent } from "@/api";
import { useSessionTail, type SessionTail } from "./tail";

interface Request {
  url: URL;
  signal: AbortSignal;
  reply: (body: unknown, status?: number) => void;
  /** An answer whose body is sent as it is, not encoded as JSON. */
  replyText: (body: string | null, status: number) => void;
  reject: (error: Error) => void;
}
/** One session follow connection. */
interface Follow {
  url: URL;
  signal: AbortSignal;
  /** Answer with an event stream; frames are then sent with `update`. */
  open: () => void;
  update: (params: unknown) => void;
  send: (method: string, params: unknown) => void;
  reply: (body: unknown, status: number) => void;
  reject: (error: Error) => void;
  fail: (error: Error) => void;
}
let requests: Request[];
let follows: Follow[];
let root: Root;
let container: HTMLDivElement;
let tail: SessionTail;
function Harness({ id = "session" }: { id?: string }) {
  tail = useSessionTail("universe", id);
  return <div>{tail.transcript.entries.map((entry) => entry.key).join(",")}</div>;
}
function message(seq: number): SessionEvent {
  return {
    sessionId: "session", cursor: { seq }, observedAtMs: seq, joins: {},
    kind: { type: "contextEntriesApplied", baseRevision: seq - 1, revision: seq, entries: [{
      id: `message-${seq}`, kind: { type: "message", role: "assistant" },
      content: { blobRef: `sha256:${seq}` }, text: `Message ${seq}`,
    }] },
  };
}
function history(seqs: number[], head: number, before?: number) {
  return { events: seqs.map(message), headCursor: { seq: head },
    complete: before === undefined, nextCursor: before === undefined ? null : { seq: before } };
}
function codeToolProgress(seq: number): SessionEvent {
  return {
    sessionId: "session", cursor: { seq }, observedAtMs: seq, joins: {},
    kind: { type: "codeToolProgress", executionId: "execution-1",
      requestId: "request-1", phase: "callCompleted", status: "succeeded" },
  };
}
async function reply(index: number, body: unknown, status = 200) {
  await act(async () => requests[index]!.reply(body, status));
}
/** Open follow connection `index` and deliver one update frame on it. */
async function update(index: number, events: SessionEvent[], through: number, drafts: unknown[] = []) {
  await act(async () => {
    follows[index]!.open();
    follows[index]!.update({ events, through: { seq: through }, drafts });
  });
}
beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  requests = [];
  follows = [];
  const encoder = new TextEncoder();
  vi.stubGlobal("fetch", vi.fn((input: string, options: RequestInit) => new Promise<Response>((resolve, reject) => {
    const url = new URL(input, "http://localhost");
    const signal = options.signal as AbortSignal;
    signal.addEventListener("abort", () => reject(signal.reason ?? new DOMException("Aborted", "AbortError")), { once: true });
    if (url.pathname.endsWith("/follow")) {
      let body!: ReadableStreamDefaultController<Uint8Array>;
      let opened = false;
      const send = (method: string, params: unknown) =>
        body.enqueue(encoder.encode(`event: session/follow/${method}\ndata: ${JSON.stringify(params)}\n\n`));
      follows.push({ url, signal, reject, send,
        open: () => {
          if (opened) return;
          opened = true;
          resolve(new Response(new ReadableStream({ start(controller) { body = controller; } }), {
            headers: { "content-type": "text/event-stream" },
          }));
        },
        update: (params) => send("update", params),
        reply: (answer, status) => resolve(new Response(JSON.stringify(answer), { status })),
        fail: (error) => body.error(error) });
      return;
    }
    requests.push({ url, signal, reject,
      reply: (body, status = 200) => resolve(new Response(JSON.stringify(body), { status })),
      replyText: (body, status) => resolve(new Response(body, { status })) });
  })));
  container = document.createElement("div");
  root = createRoot(container);
});
afterEach(async () => {
  await act(async () => root.unmount());
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("recent transcript and live history", () => {
  it("opens at the latest window and merges concurrent older/live pages without moving the live cursor", async () => {
    await act(async () => root.render(<Harness />));
    expect(requests).toHaveLength(1);
    expect(requests[0]!.url.pathname).toMatch(/\/events$/);
    expect(requests[0]!.url.searchParams.get("direction")).toBe("backward");
    expect(requests[0]!.url.searchParams.has("before")).toBe(false);
    await reply(0, history([11999, 12000], 12000, 11999));
    expect(tail.phase).toBe("live");
    expect(tail.hasOlder).toBe(true);
    expect(follows).toHaveLength(1);
    expect(follows[0]!.url.searchParams.get("after")).toBe("12000");
    await act(async () => { tail.loadOlder(); tail.loadOlder(); });
    expect(requests).toHaveLength(2);
    expect(requests[1]!.url.searchParams.get("before")).toBe("11999");
    await update(0, [message(12001)], 12001);
    await reply(1, history([11998], 13000, 11998));
    expect(tail.transcript.entries.map((entry) => entry.key)).toEqual([
      "message-11998", "message-11999", "message-12000", "message-12001",
    ]);
    expect(tail.historyRevision).toBe(1);
    expect(tail.loadingOlder).toBe(false);
    await update(0, [message(12002)], 12002);
    expect(tail.transcript.entries.at(-1)?.key).toBe("message-12002");
  });

  it("follows an initially empty session from zero", async () => {
    await act(async () => root.render(<Harness />));
    await reply(0, history([], 0));
    expect(tail.hasOlder).toBe(false);
    expect(follows[0]!.url.searchParams.get("after")).toBe("0");
    await update(0, [message(1)], 1);
    expect(tail.transcript.entries[0]!.key).toBe("message-1");
  });

  it("reads an event too large for a follow frame by itself", async () => {
    await act(async () => root.render(<Harness />));
    await reply(0, history([1], 1));
    await act(async () => {
      follows[0]!.open();
      follows[0]!.send("read", { after: { seq: 1 }, drafts: [] });
    });
    expect(requests[1]!.url.searchParams.get("after")).toBe("1");
    expect(requests[1]!.url.searchParams.get("limit")).toBe("1");
    await reply(1, { events: [message(2)], complete: true });
    expect(tail.transcript.entries.map((entry) => entry.key)).toEqual(["message-1", "message-2"]);
  });

  it("keeps code tool progress contiguous through history and live frames without adding chat entries", async () => {
    await act(async () => root.render(<Harness />));
    await reply(0, { events: [message(1), codeToolProgress(2), message(3)],
      headCursor: { seq: 3 }, complete: true, nextCursor: null });
    expect(tail.phase).toBe("live");
    expect(tail.error).toBeNull();
    expect(follows[0]!.url.searchParams.get("after")).toBe("3");
    expect(tail.transcript.entries.map((entry) => entry.key)).toEqual(["message-1", "message-3"]);

    await update(0, [codeToolProgress(4), message(5)], 5);
    expect(tail.error).toBeNull();
    expect(tail.transcript.entries.map((entry) => entry.key)).toEqual(["message-1", "message-3", "message-5"]);
    expect([...tail.transcript.seenEvents]).toEqual([1, 2, 3, 4, 5]);
  });

  it.each(["network", "gateway"])("recovers one %s failure immediately without flashing a disconnect", async (failure) => {
    vi.useFakeTimers();
    await act(async () => root.render(<Harness />));
    await reply(0, history([10], 10, 10));
    if (failure === "network") {
      await act(async () => follows[0]!.reject(new TypeError("Failed to fetch")));
    } else {
      await act(async () => follows[0]!.reply({ error: "upstream unavailable" }, 502));
    }
    expect(tail.error).toBeNull();
    expect(follows).toHaveLength(2);
    expect(follows[1]!.url.searchParams.get("after")).toBe("10");
    await update(1, [message(11)], 11);
    expect(tail.error).toBeNull();
    expect(tail.transcript.entries.map((entry) => entry.key)).toEqual(["message-10", "message-11"]);
  });

  it("reports a failed reconnect, paces retries, and clears the warning on the next frame", async () => {
    vi.useFakeTimers();
    await act(async () => root.render(<Harness />));
    await reply(0, history([10], 10, 10));
    await act(async () => follows[0]!.reject(new TypeError("Failed to fetch")));
    await act(async () => follows[1]!.reject(new TypeError("Failed to fetch")));
    expect(tail.error).toBe("Failed to fetch");
    expect(tail.errorIsTransient).toBe(true);
    expect(follows).toHaveLength(2);
    await act(async () => vi.advanceTimersByTime(2999));
    expect(follows).toHaveLength(2);
    await act(async () => vi.advanceTimersByTime(1));
    expect(follows[2]!.url.searchParams.get("after")).toBe("10");
    await update(2, [], 10);
    expect(tail.error).toBeNull();
  });

  it("bounds a stalled connection attempt instead of hanging indefinitely", async () => {
    vi.useFakeTimers();
    await act(async () => root.render(<Harness />));
    await reply(0, history([10], 10, 10));
    await act(async () => vi.advanceTimersByTime(9_999));
    expect(follows).toHaveLength(1);
    await act(async () => vi.advanceTimersByTime(1));
    expect(follows[0]!.signal.aborted).toBe(true);
    expect(follows).toHaveLength(2);
    expect(tail.error).toBeNull();
    await act(async () => vi.advanceTimersByTime(10_000));
    expect(follows[1]!.signal.aborted).toBe(true);
    expect(tail.error).toContain("timed out");
    await act(async () => vi.advanceTimersByTime(3000));
    expect(follows[2]!.url.searchParams.get("after")).toBe("10");
    await update(2, [message(11)], 11);
    expect(tail.error).toBeNull();
    expect(tail.transcript.entries).toHaveLength(2);
  });

  it("reports authorization errors immediately instead of treating them as connection churn", async () => {
    vi.useFakeTimers();
    await act(async () => root.render(<Harness />));
    await reply(0, history([10], 10, 10));
    await act(async () => follows[0]!.reply({ error: "unauthorized" }, 401));
    expect(tail.error).toContain("401");
    expect(tail.errorIsTransient).toBe(false);
    expect(follows).toHaveLength(1);
  });

  it("shows the status and text of a failed answer that is not JSON", async () => {
    vi.useFakeTimers();
    await act(async () => root.render(<Harness />));
    await act(async () => requests[0]!.replyText("upstream request timeout\n", 504));
    expect(tail.error).toBe("Reading session history failed (504): upstream request timeout");
    expect(tail.errorIsTransient).toBe(true);
    await act(async () => vi.advanceTimersByTime(3000));
    await reply(1, history([1], 1));
    expect(tail.error).toBeNull();
    expect(tail.phase).toBe("live");
  });

  it("keeps the short message for a failed answer with a JSON or an empty body", async () => {
    vi.useFakeTimers();
    await act(async () => root.render(<Harness />));
    await reply(0, { error: "forbidden" }, 403);
    expect(tail.error).toBe("Reading session history failed (403)");
    await act(async () => vi.advanceTimersByTime(3000));
    await act(async () => requests[1]!.replyText(null, 502));
    expect(tail.error).toBe("Reading session history failed (502)");
    expect(tail.errorIsTransient).toBe(true);
  });

  it("reports a successful answer that is not a page instead of failing to parse it", async () => {
    vi.useFakeTimers();
    await act(async () => root.render(<Harness />));
    await act(async () => requests[0]!.replyText("<!doctype html>\n<title>Sign in</title>", 200));
    expect(tail.phase).toBe("loading");
    expect(tail.error).toBe("Reading session history failed (200): not JSON: <!doctype html> <title>Sign in</title>");
    expect(tail.errorIsTransient).toBe(false);
    await act(async () => vi.advanceTimersByTime(3000));
    await act(async () => requests[1]!.replyText("", 200));
    expect(tail.error).toBe("Reading session history failed (200): empty response");
    expect(tail.errorIsTransient).toBe(false);
    await act(async () => vi.advanceTimersByTime(3000));
    expect(requests).toHaveLength(3);
  });

  it("aborts a reconnect and clears its deadline when navigating away", async () => {
    vi.useFakeTimers();
    await act(async () => root.render(<Harness />));
    await reply(0, history([10], 10, 10));
    await act(async () => follows[0]!.reject(new TypeError("Failed to fetch")));
    await act(async () => root.render(<Harness id="other" />));
    expect(follows[1]!.signal.aborted).toBe(true);
    expect(vi.getTimerCount()).toBe(0);
    expect(tail.error).toBeNull();
    expect(tail.phase).toBe("loading");
    await reply(1, history([1], 1));
    expect(tail.transcript.entries.map((entry) => entry.key)).toEqual(["message-1"]);
  });

  it("retries older history automatically while live events keep arriving and stops at the beginning", async () => {
    vi.useFakeTimers();
    await act(async () => root.render(<Harness />));
    await reply(0, history([3], 3, 3));
    await act(async () => tail.loadOlder());
    await reply(1, { error: "offline" }, 503);
    expect(tail.historyError).toContain("503");
    expect(tail.loadingOlder).toBe(true);
    await update(0, [message(4)], 4);
    await act(async () => vi.advanceTimersByTime(3000));
    expect(requests[2]!.url.searchParams.get("before")).toBe("3");
    await reply(2, history([1, 2], 4));
    expect(tail.historyError).toBeNull();
    expect(tail.hasOlder).toBe(false);
    expect(tail.transcript.entries).toHaveLength(4);
    const count = requests.length;
    await act(async () => tail.loadOlder());
    expect(requests).toHaveLength(count);
  });

  it("aborts both directions on a session switch and rejects late responses", async () => {
    await act(async () => root.render(<Harness />));
    await reply(0, history([10], 10, 10));
    await act(async () => tail.loadOlder());
    await act(async () => root.render(<Harness id="other" />));
    expect(follows[0]!.signal.aborted).toBe(true);
    expect(requests[1]!.signal.aborted).toBe(true);
    expect(tail.transcript.entries).toEqual([]);
    await reply(1, history([9], 10, 9));
    expect(tail.transcript.entries).toEqual([]);
    await reply(2, history([1], 1));
    expect(tail.transcript.entries.map((entry) => entry.key)).toEqual(["message-1"]);
  });

  it("never advances past a gap in the live stream", async () => {
    vi.useFakeTimers();
    await act(async () => root.render(<Harness />));
    await reply(0, history([10], 10, 10));
    await update(0, [message(12)], 12);
    expect(tail.error).toContain("not contiguous");
    await act(async () => vi.advanceTimersByTime(3000));
    expect(follows[1]!.url.searchParams.get("after")).toBe("10");
    expect(tail.transcript.entries).toHaveLength(1);
  });

  it("rejects an old server's forward prefix instead of skipping recent history", async () => {
    vi.useFakeTimers();
    await act(async () => root.render(<Harness />));
    await reply(0, { events: [message(1)], nextCursor: { seq: 1 }, headCursor: { seq: 12000 }, complete: false });
    expect(tail.phase).toBe("loading");
    expect(tail.transcript.entries).toEqual([]);
    expect(tail.error).toContain("requested recent history window");
    await act(async () => vi.advanceTimersByTime(3000));
    expect(requests[1]!.url.searchParams.get("direction")).toBe("backward");
    expect(requests[1]!.url.searchParams.has("after")).toBe(false);
  });
});

it("reconnects to an idle draft and replaces it with one committed message in one frame", async () => {
  await act(async () => root.render(<Harness />));
  await reply(0, history([], 0));
  const row = { runId: "run_1", itemId: "m", generation: "attempt1" };
  await update(0, [], 0, [{ type: "put", item: { ...row, kind: "assistant", text: "He" } }]);
  expect(tail.transcript.entries).toMatchObject([{ text: "He" }]);
  await act(async () => follows[0]!.fail(new TypeError("socket closed")));
  expect(follows).toHaveLength(2);
  expect(follows[1]!.url.searchParams.get("after")).toBe("0");
  // The new connection starts without drafts and sends the whole text again.
  await update(1, [], 0, [{ type: "put", item: { ...row, kind: "assistant", text: "Hello" } }]);
  expect(tail.transcript.entries).toMatchObject([{ text: "Hello" }]);
  await update(1, [message(1)], 1, [{ ...row, type: "remove" }]);
  expect(tail.transcript.entries).toMatchObject([{ key: "message-1", text: "Message 1" }]);
});
