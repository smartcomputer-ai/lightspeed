import { createHash } from "node:crypto";
import { expect, it } from "vitest";
import { LightspeedClient } from "../src/index.js";

const ref = (text: string) => "sha256:" + createHash("sha256").update(text).digest("hex");
it("reuses existing parts, retries only a failed part, and composes repeated parts in order", async () => {
  const uploaded: string[] = [];
  const parts = [ref("ab"), ref("cd"), ref("ab"), ref("!")];
  const client = new LightspeedClient({ endpoint: "http://test", universe: "team", fetch: async (url, init) => {
    if (init?.method === "PUT") {
      const bytes = await (init.body as Blob).text();
      uploaded.push(bytes);
      if (uploaded.length === 1) return new Response(null, { status: 503 });
      return Response.json({ blobRef: ref(bytes), bytes: bytes.length });
    }
    if (String(url).endsWith("/compose")) {
      expect(JSON.parse(String(init?.body))).toEqual({ parts, sizeBytes: 7 });
      return Response.json({ blobRef: ref("abcdab!"), bytes: 7 });
    }
    const blobRefs = new URL(String(url)).searchParams.getAll("blobRefs");
    expect(new Set(blobRefs).size).toBe(blobRefs.length);
    return Response.json({ blobs: blobRefs.map(blobRef => ({ blobRef, exists: blobRef === ref("ab") })) });
  }});
  expect(await client.uploadFile(new Blob(["abcdab!"]), { partBytes: 2 })).toEqual({ blobRef: ref("abcdab!"), bytes: 7 });
  expect(uploaded).toEqual(["cd", "cd", "!"]);
});

it("uploads an empty file and reads a range without buffering the download", async () => {
  const client = new LightspeedClient({ endpoint: "http://test", universe: "team", fetch: async (url, init) => {
    if (String(url).endsWith("/content") && init?.method === "GET") {
      expect(new Headers(init.headers).get("range")).toBe("bytes=12-");
      return new Response(null, { status: 416, headers: { "content-range": "bytes */0" } });
    }
    if (init?.method === "PUT") expect((init.body as Blob).size).toBe(0);
    return Response.json(init?.method === "PUT" ? { blobRef: ref(""), bytes: 0 } : { blobs: [] });
  }});
  expect(await client.uploadFile(new Blob([]))).toEqual({ blobRef: ref(""), bytes: 0 });
  const result = await client.openDownload("blobs/read", { blobRef: ref("") }, { offset: 12, acceptUnsatisfiableRange: true });
  expect(result.headers.get("content-range")).toBe("bytes */0");
});

it("bounds presence query lengths across many distinct parts", async () => {
  const bytes = Uint8Array.from({ length: 194 }, (_, i) => i);
  const target = "sha256:" + createHash("sha256").update(bytes).digest("hex");
  const queries: number[] = [];
  const client = new LightspeedClient({ endpoint: "http://test", universe: "team", fetch: async (url, init) => {
    if (init?.method === "POST") {
      expect(JSON.parse(String(init.body)).parts).toHaveLength(bytes.length);
      return Response.json({ blobRef: target, bytes: bytes.length });
    }
    const refs = new URL(String(url)).searchParams.getAll("blobRefs");
    queries.push(refs.length);
    return Response.json({ blobs: refs.map(blobRef => ({ blobRef, exists: blobRef !== target })) });
  }});
  expect(await client.uploadFile(new Blob([bytes]), { partBytes: 1 })).toEqual({ blobRef: target, bytes: bytes.length });
  expect(queries).toEqual([64, 64, 64, 3]);
});

it("refuses to publish a mismatched receipt for a single part", async () => {
  const client = new LightspeedClient({ endpoint: "http://test", universe: "team", fetch: async (_url, init) =>
    Response.json(init?.method === "PUT" ? { blobRef: ref("different"), bytes: 7 } : { blobs: [] }) });
  await expect(client.uploadFile(new Blob(["content"]))).rejects.toThrow("Blob receipt");
});

it("uploads a completed batch while hashing the next, with one sender and no phase resets", async () => {
  const text = "a".repeat(64) + "b";
  let releaseRead!: () => void;
  let finishPut!: () => void;
  const reading = new Promise<void>(resolve => { releaseRead = resolve; });
  const sending = new Promise<void>(resolve => { finishPut = resolve; });
  const activity: string[] = [];
  class Input extends Blob {
    override slice(start?: number, end?: number) {
      const body = super.slice(start, end);
      if (start === 64) {
        const read = body.arrayBuffer.bind(body);
        body.arrayBuffer = async () => {
          await reading; // The first PUT must start before this read completes.
          activity.push("read final byte");
          finishPut();
          return read();
        };
      }
      return body;
    }
  }
  const phases: string[] = [];
  const client = new LightspeedClient({ endpoint: "http://test", universe: "team", fetch: async (url, init) => {
    if (init?.method === "PUT") {
      const part = await (init.body as Blob).text();
      activity.push("start " + part);
      if (part === "a") {
        releaseRead();
        await sending;
      }
      activity.push("finish " + part);
      return Response.json({ blobRef: ref(part), bytes: 1 });
    }
    if (String(url).endsWith("/compose")) {
      expect(JSON.parse(String(init?.body)).parts).toEqual([...Array(64).fill(ref("a")), ref("b")]);
      return Response.json({ blobRef: ref(text), bytes: 65 });
    }
    return Response.json({ blobs: [] });
  }});
  expect(await client.uploadFile(new Input([text]), {
    partBytes: 1, uploadWhileHashing: true, onProgress: phase => phases.push(phase),
  })).toEqual({ blobRef: ref(text), bytes: 65 });
  expect(activity).toEqual(["start a", "read final byte", "finish a", "start b", "finish b"]);
  expect(phases.slice(phases.indexOf("uploading"))).not.toContain("hashing");
});

it("aborts an in-flight part when reading ahead fails", async () => {
  let startRead!: () => void;
  const putStarted = new Promise<void>(resolve => { startRead = resolve; });
  let aborted = false;
  class UnreadableTail extends Blob {
    override slice(start?: number, end?: number) {
      const body = super.slice(start, end);
      if (start === 64) body.arrayBuffer = async () => {
        await putStarted;
        throw new Error("File is no longer readable");
      };
      return body;
    }
  }
  const client = new LightspeedClient({ endpoint: "http://test", universe: "team", fetch: async (_url, init) => {
    if (init?.method === "GET") return Response.json({ blobs: [] });
    expect(init?.method).toBe("PUT");
    return new Promise<Response>((_resolve, reject) => {
      init!.signal!.addEventListener("abort", () => {
        aborted = true;
        reject(init!.signal!.reason);
      }, { once: true });
      startRead();
    });
  }});
  await expect(client.uploadFile(new UnreadableTail(["a".repeat(65)]), {
    partBytes: 1, uploadWhileHashing: true,
  })).rejects.toThrow("File is no longer readable");
  expect(aborted).toBe(true);
});
