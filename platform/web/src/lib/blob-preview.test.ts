import { afterEach, expect, it, vi } from "vitest";
import { BlobTooLarge, MAX_PREVIEW_BYTES, readBlob, readBlobPreview, readBlobText } from "./blob-preview";

afterEach(() => vi.unstubAllGlobals());
it("cancels an oversized response before consuming its body, including when Range was ignored", async () => {
  const cancel = vi.fn();
  const fetch = vi.fn(async () => new Response(new ReadableStream({ cancel }, { highWaterMark: 0 }),
    { headers: { "content-length": String(MAX_PREVIEW_BYTES + 1) } }));
  vi.stubGlobal("fetch", fetch);
  expect(await readBlobPreview("u", "ref", new AbortController().signal, () => true)).toEqual({ bytes: null, size: MAX_PREVIEW_BYTES + 1 });
  expect(cancel).toHaveBeenCalledOnce();
  expect(fetch).toHaveBeenCalledOnce();
});

it("sniffs only a small prefix for unsupported data", async () => {
  const fetch = vi.fn(async (_url, init) => {
    expect(init.headers.range).toBe("bytes=0-1023");
    return new Response(new Uint8Array(1024), { status: 206, headers: { "content-range": "bytes 0-1023/4096" } });
  });
  vi.stubGlobal("fetch", fetch);
  expect(await readBlobPreview("u", "ref", new AbortController().signal, head => !head.includes(0))).toEqual({ size: 4096, bytes: null });
  expect(fetch).toHaveBeenCalledOnce();
});

it("cancels after sniffing the prefix when a small response ignores Range", async () => {
  const cancel = vi.fn();
  const fetch = vi.fn(async () => new Response(new ReadableStream({
    pull(controller) { controller.enqueue(new Uint8Array(2048)); },
    cancel,
  }), { headers: { "content-length": "4096" } }));
  vi.stubGlobal("fetch", fetch);
  const preview = await readBlobPreview("u", "ref", new AbortController().signal, head => {
    expect(head.length).toBe(1024);
    return false;
  });
  expect(preview).toEqual({ size: 4096, bytes: null });
  expect(cancel).toHaveBeenCalledOnce();
  expect(fetch).toHaveBeenCalledOnce();
});

it("reads a whole blob as text within the preview budget", async () => {
  vi.stubGlobal("fetch", vi.fn(async () => new Response("complete body", { status: 206, headers: { "content-range": "bytes 0-12/13" } })));
  expect(await readBlobText("u", "ref")).toBe("complete body");
});

it("refuses text over the preview budget without reading it, naming its blob page", async () => {
  const cancel = vi.fn();
  vi.stubGlobal("fetch", vi.fn(async () => new Response(new ReadableStream({ cancel }, { highWaterMark: 0 }),
    { status: 206, headers: { "content-range": `bytes 0-${MAX_PREVIEW_BYTES - 1}/${MAX_PREVIEW_BYTES * 3}` } })));
  const error = await readBlobText("u", "ref", "/app/u/acme/blobs/abc").catch((reason: unknown) => reason);
  expect(error).toBeInstanceOf(BlobTooLarge);
  expect(error).toMatchObject({ size: MAX_PREVIEW_BYTES * 3, href: "/app/u/acme/blobs/abc" });
  expect(cancel).toHaveBeenCalledOnce();
});

it("reads media as raw bytes from the binary endpoint", async () => {
  const fetch = vi.fn(async () => new Response(new Uint8Array([1, 2, 3])));
  vi.stubGlobal("fetch", fetch);
  const blob = await readBlob("u", "sha256:x", "image/png");
  expect(blob.type).toBe("image/png");
  expect(new Uint8Array(await blob.arrayBuffer())).toEqual(new Uint8Array([1, 2, 3]));
  expect(fetch).toHaveBeenCalledWith("/api/v1/universes/u/blobs/sha256%3Ax/content", expect.anything());
  vi.stubGlobal("fetch", vi.fn(async () => new Response("gone", { status: 404 })));
  await expect(readBlob("u", "sha256:x", "image/png")).rejects.toThrow("HTTP 404");
});
