import { createHash } from "node:crypto";
import { expect, it } from "vitest";
import { LightspeedApiError, type LightspeedClient } from "@lightspeed-ai/sdk";
import { BlobCopyError, copyBlobs } from "./blob-copy.js";

const ref = (bytes: Uint8Array) => `sha256:${createHash("sha256").update(bytes).digest("hex")}`;
const call = () => ({});

async function collect(body: Uint8Array | ReadableStream<Uint8Array>): Promise<Uint8Array> {
  if (body instanceof Uint8Array) return body;
  const chunks: Uint8Array[] = [];
  for await (const chunk of body) chunks.push(chunk);
  return new Uint8Array(Buffer.concat(chunks));
}

/// One universe's blob store, as `blobs/has`, `blobs/read` (with one
/// `Range: bytes=a-b`), `blobs/upload` and `blobs/compose` answer it. Uploads
/// and compositions are checked against their ref, as the runtime does, and
/// a read can be made to send other bytes than it should.
function fakeUniverse(initial: Uint8Array[] = [], options: { corruptReads?: boolean } = {}) {
  const blobs = new Map(initial.map(bytes => [ref(bytes), bytes]));
  const log: string[] = [];
  const invalid = (detail: string) => new LightspeedApiError({ status: 400, kind: "invalidRequest", detail, title: detail, type: "about:blank" } as never);
  const client = {
    async call(operation: string, params: Record<string, any>) {
      log.push(operation);
      if (operation === "blobs/has") return { blobs: params.blobRefs.map((blobRef: string) => ({ blobRef, exists: blobs.has(blobRef) })) };
      if (operation === "blobs/compose") {
        const parts = params.parts.map((part: string) => blobs.get(part));
        if (parts.some((part: unknown) => !part)) throw invalid("missing part");
        const joined = new Uint8Array(Buffer.concat(parts));
        if (ref(joined) !== params.blobRef || joined.length !== params.sizeBytes) throw invalid("composed content does not match");
        blobs.set(params.blobRef, joined);
        return { blobRef: params.blobRef, bytes: joined.length };
      }
      throw new Error(`unexpected call ${operation}`);
    },
    async openDownload(operation: string, params: { blobRef: string }, download: { headers?: ConstructorParameters<typeof Headers>[0] }) {
      log.push(operation);
      const bytes = blobs.get(params.blobRef);
      if (!bytes) return new Response(null, { status: 404 });
      const range = new Headers(download.headers).get("range");
      let body = bytes, status = 200;
      if (range) {
        const [, start, end] = /^bytes=(\d+)-(\d+)$/.exec(range)!;
        body = bytes.subarray(Number(start), Number(end) + 1);
        status = 206;
      }
      if (options.corruptReads) body = new Uint8Array(body.length).fill(7);
      // Chunked, as a network stream arrives.
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          for (let at = 0; at < body.length; at += 3) controller.enqueue(body.slice(at, at + 3));
          controller.close();
        },
      });
      return new Response(stream, { status, headers: { "content-length": String(body.length) } });
    },
    async uploadBlob(blobRef: string, body: Uint8Array | ReadableStream<Uint8Array>, options: { contentLength?: number }) {
      log.push("blobs/upload");
      const bytes = await collect(body);
      if (bytes.length !== options.contentLength) throw invalid("length does not match");
      if (ref(bytes) !== blobRef) throw invalid("digest does not match");
      blobs.set(blobRef, bytes);
      return { blobRef, bytes: bytes.length };
    },
  };
  return { client: client as unknown as LightspeedClient, blobs, log };
}

const bytes = (text: string) => new TextEncoder().encode(text);

it("streams the blobs the target lacks and skips the ones it holds", async () => {
  const small = bytes("hello"), other = bytes("a second file"), held = bytes("already there");
  const source = fakeUniverse([small, other, held]);
  const target = fakeUniverse([held]);
  const progress: number[] = [];
  const result = await copyBlobs(source.client, target.client, [
    { blobRef: ref(small), sizeBytes: small.length },
    { blobRef: ref(other), sizeBytes: other.length },
    { blobRef: ref(held), sizeBytes: held.length },
    { blobRef: ref(small), sizeBytes: small.length },
  ], call, { onProgress: copied => progress.push(copied) });
  expect(result).toEqual({ copied: 2, present: 1, bytes: small.length + other.length });
  expect(progress).toEqual([small.length, small.length + other.length]);
  expect(target.blobs.get(ref(small))).toEqual(small);
  expect(target.blobs.get(ref(other))).toEqual(other);
  expect(source.log.filter(operation => operation === "blobs/read")).toHaveLength(2);
});

it("copies a blob above one upload in ranged parts and joins them", async () => {
  const large = bytes("0123456789abcdefghij-xyz");
  const source = fakeUniverse([large]);
  const target = fakeUniverse();
  await copyBlobs(source.client, target.client, [{ blobRef: ref(large), sizeBytes: large.length }], call, { partBytes: 10 });
  expect(target.blobs.get(ref(large))).toEqual(large);
  for (const part of [large.subarray(0, 10), large.subarray(10, 20), large.subarray(20)]) expect(target.blobs.get(ref(part))).toEqual(part);
  expect(target.log.filter(operation => operation === "blobs/compose")).toHaveLength(1);
});

it("resumes a parted copy by uploading only the parts the target lacks", async () => {
  const large = bytes("0123456789abcdefghij-xyz");
  const source = fakeUniverse([large]);
  const target = fakeUniverse([large.subarray(0, 10), large.subarray(20)]);
  await copyBlobs(source.client, target.client, [{ blobRef: ref(large), sizeBytes: large.length }], call, { partBytes: 10 });
  expect(target.blobs.get(ref(large))).toEqual(large);
  expect(target.log.filter(operation => operation === "blobs/upload")).toHaveLength(1);
});

it("copies an empty blob without reading it", async () => {
  const empty = new Uint8Array(0);
  const source = fakeUniverse([empty]);
  const target = fakeUniverse();
  await copyBlobs(source.client, target.client, [{ blobRef: ref(empty), sizeBytes: 0 }], call);
  expect(target.blobs.get(ref(empty))).toEqual(empty);
  expect(source.log).not.toContain("blobs/read");
});

it("refuses what it cannot copy before writing anything", async () => {
  const source = fakeUniverse(), target = fakeUniverse();
  const valid = ref(bytes("x"));
  await expect(copyBlobs(source.client, target.client, [{ blobRef: "sha256:nope", sizeBytes: 1 }], call)).rejects.toBeInstanceOf(BlobCopyError);
  await expect(copyBlobs(source.client, target.client, [{ blobRef: valid, sizeBytes: -1 }], call)).rejects.toBeInstanceOf(BlobCopyError);
  await expect(copyBlobs(source.client, target.client, [{ blobRef: valid, sizeBytes: 1 }, { blobRef: valid, sizeBytes: 2 }], call)).rejects.toBeInstanceOf(BlobCopyError);
  await expect(copyBlobs(source.client, target.client, [{ blobRef: valid, sizeBytes: 10_001 }], call, { partBytes: 1 })).rejects.toBeInstanceOf(BlobCopyError);
  expect(target.log).toEqual([]);
});

it("fails when the source lacks a blob", async () => {
  const missing = bytes("gone");
  await expect(copyBlobs(fakeUniverse().client, fakeUniverse().client, [{ blobRef: ref(missing), sizeBytes: missing.length }], call)).rejects.toBeInstanceOf(BlobCopyError);
});

it("never composes parts the source sent wrong", async () => {
  const large = bytes("0123456789abcdefghij-xyz");
  const source = fakeUniverse([large], { corruptReads: true });
  const target = fakeUniverse();
  await expect(copyBlobs(source.client, target.client, [{ blobRef: ref(large), sizeBytes: large.length }], call, { partBytes: 10 })).rejects.toThrow(/composed content does not match/);
  expect(target.blobs.has(ref(large))).toBe(false);
});
