export const MAX_PREVIEW_BYTES = 4 * 1024 ** 2;
const SNIFF_BYTES = 1024;

export function blobContentUrl(universe: string, ref: string) {
  return `/api/v1/universes/${encodeURIComponent(universe)}/blobs/${encodeURIComponent(ref)}/content`;
}

export interface BlobPreview {
  size: number;
  bytes: Uint8Array | null;
}

/** Retain at most the preview budget, even when a proxy ignores Range. */
export async function readBlobPreview(universe: string, ref: string, signal: AbortSignal | undefined,
  needsBody?: (head: Uint8Array) => boolean): Promise<BlobPreview> {
  const url = blobContentUrl(universe, ref);
  async function read(limit: number) {
    const response = await fetch(url, { headers: { range: `bytes=0-${limit - 1}` }, signal });
    const range = response.headers.get("content-range");
    if (response.status === 416 && range === "bytes */0") {
      await response.body?.cancel();
      return { size: 0, bytes: new Uint8Array() };
    }
    const partial = range?.match(/^bytes 0-(\d+)\/(\d+)$/);
    const length = response.headers.get("content-length");
    const size = Number(response.status === 206 ? partial?.[2] : length ?? NaN);
    if (!response.ok || !response.body || !Number.isSafeInteger(size) || size < 0 ||
        (response.status === 206 && (!partial || Number(partial[1]) !== Math.min(limit, size) - 1))) {
      await response.body?.cancel();
      throw new Error(`Cannot read blob preview (HTTP ${response.status})`);
    }
    if (size > MAX_PREVIEW_BYTES) {
      await response.body.cancel();
      return { size, bytes: null };
    }
    const expected = Math.min(limit, size);
    const ignoredRange = response.status === 200 && expected < size;
    const bytes = new Uint8Array(expected);
    const reader = response.body.getReader();
    let offset = 0;
    try {
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        if (ignoredRange && offset + value.byteLength >= expected) {
          bytes.set(value.subarray(0, expected - offset), offset);
          offset = expected;
          break;
        }
        if (offset + value.byteLength > expected) throw new Error("Blob exceeded preview length");
        bytes.set(value, offset);
        offset += value.byteLength;
      }
      if (offset !== expected) throw new Error("Incomplete blob preview");
    } finally {
      await reader.cancel();
      reader.releaseLock();
    }
    return { size, bytes };
  }
  const first = await read(needsBody ? SNIFF_BYTES : MAX_PREVIEW_BYTES);
  if (!first.bytes || (needsBody && !needsBody(first.bytes))) return { size: first.size, bytes: null };
  return first.bytes.length === first.size ? first : read(MAX_PREVIEW_BYTES);
}

/** A blob over the preview budget: the page offers its blob page instead. */
export class BlobTooLarge extends Error {
  constructor(readonly size: number, readonly href: string | null = null) {
    super(`The entry is ${size} bytes, more than the page shows.`);
    this.name = "BlobTooLarge";
  }
}

/** A whole blob as text, refused above the preview budget instead of
 * pulling an unbounded body into the page. `href` names its blob page. */
export async function readBlobText(universe: string, ref: string, href: string | null = null, signal?: AbortSignal): Promise<string> {
  const preview = await readBlobPreview(universe, ref, signal);
  if (!preview.bytes) throw new BlobTooLarge(preview.size, href);
  return new TextDecoder().decode(preview.bytes);
}

/** A whole blob as raw bytes, for media the page shows. */
export async function readBlob(universe: string, ref: string, type: string, signal?: AbortSignal): Promise<Blob> {
  const response = await fetch(blobContentUrl(universe, ref), { signal });
  if (!response.ok) {
    await response.body?.cancel();
    throw new Error(`Cannot read blob (HTTP ${response.status})`);
  }
  return new Blob([await response.arrayBuffer()], { type });
}

export function previewUnavailable(path: string, mime?: string | null) {
  return /\.(zip|gz|tgz|tar|7z|rar|docx|xlsx|pptx|parquet|wasm|exe)$/i.test(path) ||
    /^(application\/(zip|gzip|x-tar|x-7z-compressed|vnd\.openxmlformats-officedocument\.)|audio\/|video\/)/i.test(mime ?? "");
}

/** The demo's API lives inside a fetch shim, so its downloads need an object URL. */
export async function saveDownload(url: string, name: string) {
  const link = document.createElement("a");
  if (import.meta.env.MODE === "demo") {
    const response = await fetch(url);
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    link.href = URL.createObjectURL(await response.blob());
    setTimeout(() => URL.revokeObjectURL(link.href), 60_000);
  } else {
    link.href = url;
  }
  link.download = name;
  document.body.append(link);
  link.click();
  link.remove();
}
