import { vi } from "vitest";

/** Serve a fixture's bytes through the binary HTTP binding used by the preview. */
export function mockBlobPreviewFetch(lookup: (path: string) => Promise<{ bytesBase64: string }>) {
  vi.stubGlobal("fetch", vi.fn(async (input: string) => {
    const path = String(input);
    if (!path.startsWith("/api/v1/universes/") || !path.endsWith("/content")) throw new Error(`Unexpected fetch: ${path}`);
    const blob = await lookup(path);
    const bytes = Uint8Array.from(atob(blob.bytesBase64), c => c.charCodeAt(0));
    return new Response(bytes, { headers: { "content-type": "application/octet-stream", "content-length": String(bytes.length) } });
  }));
}
