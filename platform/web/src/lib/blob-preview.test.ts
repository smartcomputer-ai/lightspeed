import { afterEach, expect, it, vi } from "vitest";
import { MAX_PREVIEW_BYTES, readBlobPreview } from "./blob-preview";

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
