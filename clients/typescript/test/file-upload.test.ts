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
