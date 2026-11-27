import { describe, expect, it, vi } from "vitest";
import { LightspeedClient, LightspeedApiError, LightspeedTransportError, readEventStream } from "../src/index.js";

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

it("resumes a session follow at the last committed event and replaces an interrupted draft", async () => {
  const requests: string[] = [];
  const head = { seq: 4 };
  const fetch: typeof globalThis.fetch = async (url) => {
    requests.push(String(url));
    if (requests.length === 1) {
      return sessionFrames([
        ["events", { events: [{ cursor: head }], through: head }],
        ["snapshot", { head, revision: 1, items: [{ text: "hel" }] }],
        ["end", {}],
      ]);
    }
    return sessionFrames([["snapshot", { head, revision: 2, items: [{ text: "hello" }] }]]);
  };
  const client = new LightspeedClient({ endpoint: "https://example.test", universe: "u", fetch });
  const stream = client.followSession("s", { after: 3 });
  expect((await stream.next()).value?.method).toBe("session/follow/events");
  expect((await stream.next()).value?.method).toBe("session/follow/snapshot");
  expect((await stream.next()).value?.params).toMatchObject({ revision: 2, items: [{ text: "hello" }] });
  expect(requests.map(url => new URL(url).searchParams.get("after"))).toEqual(["3", "4"]);
  await stream.return(undefined);
});

it("reads an oversized durable event before applying the following snapshot", async () => {
  const head = { seq: 5 };
  const entry = { cursor: head };
  const fetch: typeof globalThis.fetch = async (url) => {
    const request = new URL(String(url));
    if (request.pathname.endsWith("/follow")) {
      return sessionFrames([
        ["read", { after: { seq: 4 }, through: head }],
        ["snapshot", { head, revision: 0, items: [] }],
      ]);
    }
    expect(request.pathname).toMatch(/\/sessions\/s\/events$/);
    expect(JSON.parse(request.searchParams.get("after")!)).toEqual({ seq: 4 });
    expect(request.searchParams.get("limit")).toBe("1");
    return Response.json({ events: [entry] });
  };
  const client = new LightspeedClient({ endpoint: "https://example.test", universe: "u", fetch });
  expect(await collect(client.followSession("s", { after: 4, reconnect: false }))).toEqual([
    { method: "session/follow/events", params: { events: [entry], through: head } },
    { method: "session/follow/snapshot", params: { head, revision: 0, items: [] } },
  ]);
});
