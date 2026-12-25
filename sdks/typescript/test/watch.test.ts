import { describe, expect, it, vi } from "vitest";
import type { SessionDraftChange, SessionEventView } from "../src/index.js";
import { LightspeedClient, LightspeedApiError, LightspeedTransportError, applySessionFollowUpdate, readEventStream, sessionFollowState } from "../src/index.js";

async function collect<T>(stream: AsyncIterable<T>): Promise<T[]> {
  const values: T[] = [];
  for await (const value of stream) values.push(value);
  return values;
}

const encode = (value: string) => new TextEncoder().encode(value);
const reset = { method: "watch/reset", params: {} };
const event = (value: { method: string; params: unknown }) => `event: ${value.method}\ndata: ${JSON.stringify(value.params)}\n\n`;

describe("watch transport", () => {
  it("decodes UTF-8 and CRLF split at every byte, comments and multiline data", async () => {
    const bytes = encode(": hello\r\ndata: hé\r\ndata: 世界\r\n\r\ndata\n\ndata: truncated");
    const stream = new ReadableStream<Uint8Array>({ start(c) {
      for (const byte of bytes) c.enqueue(Uint8Array.of(byte));
      c.close();
    } });
    expect(await collect(readEventStream(stream))).toEqual([{ event: "message", data: "hé\n世界" }, { event: "message", data: "" }]);
    expect(stream.locked).toBe(false);
  });

  it("cancels and releases the body when iteration stops", async () => {
    const cancel = vi.fn();
    const stream = new ReadableStream<Uint8Array>({ start(c) { c.enqueue(encode(event(reset))); }, cancel });
    for await (const data of readEventStream(stream)) { expect(JSON.parse(data.data)).toEqual(reset.params); break; }
    expect(cancel).toHaveBeenCalledOnce();
    expect(stream.locked).toBe(false);
  });

  it("bounds stalled and oversized streams", async () => {
    const cancel = vi.fn();
    const idle = new ReadableStream<Uint8Array>({ cancel });
    await expect(readEventStream(idle, 5).next()).rejects.toMatchObject({ transient: true });
    expect(cancel).toHaveBeenCalledOnce();
    const huge = new ReadableStream<Uint8Array>({ start(c) { c.enqueue(encode("data: " + "x".repeat(2 * 1024 * 1024))); } });
    await expect(readEventStream(huge).next()).rejects.toBeInstanceOf(LightspeedTransportError);
  });

  it("uses GET authentication and yields workspace changes before the final response", async () => {
    const changed = { method: "workspaces/removed", params: { workspaceId: "w" } };
    const fetch = vi.fn(async (_url: unknown, init?: RequestInit) => {
      expect(init?.method).toBe("GET");
      const headers = new Headers(init?.headers);
      expect(headers.get("accept")).toBe("text/event-stream");
      expect(headers.get("authorization")).toBe("Bearer secret");
      expect(headers.has("x-lightspeed-universe")).toBe(false);
      expect(String(_url)).toBe("https://core/api/v1/universes/u/events?kinds=workspace");
      return new Response(event(reset) + event(changed) + event({ method: "watch/end", params: {} }), {
        headers: { "content-type": "text/event-stream" },
      });
    });
    const client = new LightspeedClient({ endpoint: "https://core/api/v1", token: "secret", universe: "u", fetch });
    expect(await collect(client.watch({ kinds: ["workspace"] }, { reconnect: false }))).toEqual([reset, changed]);
    expect(fetch).toHaveBeenCalledOnce();
  });

  it("does not reconnect an authorization refusal or malformed event", async () => {
    const fetch = vi.fn(async () => Response.json({ type: "about:blank", title: "Forbidden", detail: "Forbidden", kind: "forbidden", status: 403 }, { status: 403 }));
    const client = new LightspeedClient({ endpoint: "https://core/api/v1", universe: "u", fetch });
    await expect(client.watch().next()).rejects.toBeInstanceOf(LightspeedApiError);
    expect(fetch).toHaveBeenCalledOnce();
    fetch.mockImplementation(async () => new Response("data: {broken}\n\n", { headers: { "content-type": "text/event-stream" } }));
    await expect(client.watch().next()).rejects.toBeInstanceOf(LightspeedTransportError);
  });

  it("reconnects after completion and stops during backoff on abort", async () => {
    const fetch = vi.fn(async () => new Response(event(reset), { headers: { "content-type": "text/event-stream" } }));
    const client = new LightspeedClient({ endpoint: "https://core/api/v1", universe: "u", fetch });
    const controller = new AbortController();
    const stream = client.watch({}, { signal: controller.signal });
    expect((await stream.next()).value).toEqual(reset);
    expect((await stream.next()).value).toEqual(reset);
    expect(fetch).toHaveBeenCalledTimes(2);
    const next = stream.next();
    controller.abort();
    expect((await next).done).toBe(true);
  });
});

function sessionFrames(entries: [string, unknown][]) {
  const body = entries.map(([method, params]) =>
    `event: session/follow/${method}\ndata: ${JSON.stringify(params)}\n\n`,
  ).join("");
  return new Response(body, { headers: { "content-type": "text/event-stream" } });
}

const draftKey = { runId: "run_1", turnId: "turn_1", generation: "1", itemId: "answer" };
const put = (text: string): SessionDraftChange => ({ type: "put", item: { ...draftKey, kind: "assistant", text } });

it("resumes a session follow at the last committed event and starts each connection without drafts", async () => {
  const requests: string[] = [];
  const head = { seq: 4 };
  const fetch: typeof globalThis.fetch = async (url) => {
    requests.push(String(url));
    if (requests.length === 1) {
      return sessionFrames([
        ["update", { events: [{ cursor: head }], through: head, drafts: [put("hel")] }],
        ["update", { events: [], through: head, drafts: [{ ...draftKey, type: "append", text: "l" }] }],
        ["end", {}],
      ]);
    }
    return sessionFrames([["update", { events: [], through: head, drafts: [put("hello")] }]]);
  };
  const client = new LightspeedClient({ endpoint: "https://example.test", universe: "u", fetch });
  const stream = client.followSession("s", { after: 3 });
  const first = (await stream.next()).value!;
  expect(first.events).toEqual([{ cursor: head }]);
  expect(first.state).toMatchObject({ cursor: 4, drafts: [{ text: "hel" }] });
  expect((await stream.next()).value?.state.drafts).toMatchObject([{ text: "hell" }]);
  const resumed = (await stream.next()).value!;
  expect(resumed.events).toEqual([]);
  expect(resumed.state).toMatchObject({ cursor: 4, drafts: [{ text: "hello" }] });
  expect(requests.map(url => new URL(url).searchParams.get("after"))).toEqual(["3", "4"]);
  await stream.return(undefined);
});

it("reads an oversized durable event and applies it with its frame's draft changes", async () => {
  const head = { seq: 5 };
  const entry = { cursor: head };
  const fetch: typeof globalThis.fetch = async (url) => {
    const request = new URL(String(url));
    if (request.pathname.endsWith("/follow")) {
      return sessionFrames([["read", { after: { seq: 4 }, drafts: [] }]]);
    }
    expect(request.pathname).toMatch(/\/sessions\/s\/events$/);
    expect(JSON.parse(request.searchParams.get("after")!)).toEqual({ seq: 4 });
    expect(request.searchParams.get("limit")).toBe("1");
    return Response.json({ events: [entry] });
  };
  const client = new LightspeedClient({ endpoint: "https://example.test", universe: "u", fetch });
  expect(await collect(client.followSession("s", { after: 4, reconnect: false }))).toEqual([
    { events: [entry], state: { cursor: 5, drafts: [] } },
  ]);
});

describe("session follow reducer", () => {
  const event = (seq: number) => ({ cursor: { seq } }) as SessionEventView;

  it("removes a committed item's draft in the frame that commits it and keeps unchanged drafts", () => {
    const other = { ...draftKey, itemId: "thought", kind: "reasoning", text: "why" } as const;
    let state = applySessionFollowUpdate(sessionFollowState(1), {
      events: [], through: { seq: 1 }, drafts: [put("Hé"), { type: "put", item: other }],
    });
    const thought = state.drafts[1];
    state = applySessionFollowUpdate(state, {
      events: [event(2)], through: { seq: 2 }, drafts: [{ ...draftKey, type: "remove" }],
    });
    expect(state).toEqual({ cursor: 2, drafts: [other] });
    expect(state.drafts[0]).toBe(thought);
    const quiet = { events: [], through: { seq: 2 }, drafts: [] };
    expect(applySessionFollowUpdate(state, quiet)).toBe(state);
  });

  it("replaces a put in place and rejects gaps and changes to unknown drafts", () => {
    const state = applySessionFollowUpdate(sessionFollowState(), {
      events: [], through: { seq: 0 }, drafts: [put("a"), put("b")],
    });
    expect(state.drafts).toMatchObject([{ text: "b" }]);
    expect(() => applySessionFollowUpdate(state, { events: [event(2)], through: { seq: 2 }, drafts: [] }))
      .toThrow(LightspeedTransportError);
    expect(() => applySessionFollowUpdate(state, { events: [], through: { seq: 1 }, drafts: [] }))
      .toThrow("not contiguous");
    expect(() => applySessionFollowUpdate(sessionFollowState(), {
      events: [], through: { seq: 0 }, drafts: [{ ...draftKey, type: "append", text: "x" }],
    })).toThrow("unknown draft");
  });
});
