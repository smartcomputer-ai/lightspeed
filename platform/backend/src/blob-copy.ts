import { createHash } from "node:crypto";
import type { CallOptions, LightspeedClient } from "@lightspeed-ai/sdk";

/// Copying content-addressed blobs from one universe to another through the
/// Platform. Blobs belong to a universe, so a template kept in the template
/// store reaches each universe that installs it as a copy of the blobs its
/// files name. Bytes stream from the source's `blobs/read` into the
/// target's `blobs/upload` and are never held whole in memory. A blob above
/// one upload's size goes in ranged parts joined by `blobs/compose`. Blobs
/// and parts the target already holds are skipped, so an interrupted copy
/// resumes where it stopped.

/// Blobs up to this size are streamed in one upload; larger ones go in parts
/// of this size. It must stay at or below the runtime's
/// `LIGHTSPEED_GATEWAY_MAX_BLOB_UPLOAD_BYTES`, 512 MiB by default.
export const DEFAULT_PART_BYTES = 256 * 1024 * 1024;
/// The most parts `blobs/compose` joins.
export const MAX_COMPOSE_PARTS = 10_000;
/// Presence sends refs as query parameters; this bounds each request line.
const HAS_BATCH = 64;
const BLOB_REF = /^sha256:[0-9a-f]{64}$/;

/// Fresh options (a time limit, a stop signal) for each runtime call.
export type CallOptionsOf = () => CallOptions;

/// A blob to copy: its ref and its size, as a manifest names them.
export interface BlobToCopy {
  blobRef: string;
  sizeBytes: number;
}

export interface BlobCopyOptions {
  /// Size of one upload and of each part of a larger blob.
  partBytes?: number;
  /// Called after each blob that was copied, with the bytes copied so far.
  onProgress?: (copiedBytes: number) => void;
}

/// What a copy did: blobs uploaded, blobs the target already held, and the
/// bytes uploaded.
export interface BlobCopyResult {
  copied: number;
  present: number;
  bytes: number;
}

/// A copy that cannot go ahead: a ref or size that is not one, a blob too
/// large to compose, or a source that answered with other bytes than asked.
export class BlobCopyError extends Error {
  override name = "BlobCopyError";
}

/// Copy every blob of `blobs` that `target` lacks from `source`. Each ref is
/// copied once however often it is listed; the same ref listed with two
/// sizes is refused.
export async function copyBlobs(source: LightspeedClient, target: LightspeedClient, blobs: readonly BlobToCopy[], call: CallOptionsOf, options: BlobCopyOptions = {}): Promise<BlobCopyResult> {
  const partBytes = options.partBytes ?? DEFAULT_PART_BYTES;
  if (!Number.isSafeInteger(partBytes) || partBytes < 1) throw new BlobCopyError(`A part of ${partBytes} bytes is not a size.`);
  const sizes = new Map<string, number>();
  for (const { blobRef, sizeBytes } of blobs) {
    if (!BLOB_REF.test(blobRef)) throw new BlobCopyError(`${blobRef} is not a blob ref.`);
    if (!Number.isSafeInteger(sizeBytes) || sizeBytes < 0) throw new BlobCopyError(`${blobRef} has no valid size.`);
    const known = sizes.get(blobRef);
    if (known !== undefined && known !== sizeBytes) throw new BlobCopyError(`${blobRef} is listed as ${known} and as ${sizeBytes} bytes.`);
    if (Math.ceil(sizeBytes / partBytes) > MAX_COMPOSE_PARTS) throw new BlobCopyError(`${blobRef} needs more than ${MAX_COMPOSE_PARTS} parts of ${partBytes} bytes.`);
    sizes.set(blobRef, sizeBytes);
  }
  const held = await present(target, [...sizes.keys()], call);
  const result: BlobCopyResult = { copied: 0, present: held.size, bytes: 0 };
  for (const [blobRef, sizeBytes] of sizes) {
    if (held.has(blobRef)) continue;
    if (sizeBytes <= partBytes) await copyWhole(source, target, blobRef, sizeBytes, call);
    else await copyInParts(source, target, blobRef, sizeBytes, partBytes, call);
    result.copied += 1;
    result.bytes += sizeBytes;
    options.onProgress?.(result.bytes);
  }
  return result;
}

/// The refs among `refs` that `client` holds.
async function present(client: LightspeedClient, refs: readonly string[], call: CallOptionsOf): Promise<Set<string>> {
  const held = new Set<string>();
  for (let start = 0; start < refs.length; start += HAS_BATCH) {
    const { blobs = [] } = await client.call("blobs/has", { blobRefs: refs.slice(start, start + HAS_BATCH) }, call());
    for (const blob of blobs) if (blob.exists) held.add(blob.blobRef);
  }
  return held;
}

/// Stream one blob straight through: its ref is known, so the target checks
/// the bytes against it as they arrive.
async function copyWhole(source: LightspeedClient, target: LightspeedClient, blobRef: string, sizeBytes: number, call: CallOptionsOf): Promise<void> {
  const body = sizeBytes === 0 ? new Uint8Array(0) : await download(source, blobRef, sizeBytes, 0, sizeBytes, call);
  checkReceipt(await target.uploadBlob(blobRef, body, { ...call(), contentLength: sizeBytes }), blobRef, sizeBytes);
}

/// Copy a blob above one upload's size: hash each part from a ranged read,
/// upload the parts the target lacks from a second ranged read, and join
/// them. Reading twice keeps memory flat whatever the part size.
async function copyInParts(source: LightspeedClient, target: LightspeedClient, blobRef: string, sizeBytes: number, partBytes: number, call: CallOptionsOf): Promise<void> {
  const ranges: Array<{ start: number; end: number }> = [];
  for (let start = 0; start < sizeBytes; start += partBytes) ranges.push({ start, end: Math.min(sizeBytes, start + partBytes) });
  const parts: string[] = [];
  for (const { start, end } of ranges) parts.push(await hashRange(await download(source, blobRef, sizeBytes, start, end, call), end - start, blobRef));
  const held = await present(target, [...new Set(parts)], call);
  for (const [index, { start, end }] of ranges.entries()) {
    const part = parts[index]!;
    if (held.has(part)) continue;
    const body = await download(source, blobRef, sizeBytes, start, end, call);
    checkReceipt(await target.uploadBlob(part, body, { ...call(), contentLength: end - start }), part, end - start);
    held.add(part);
  }
  const composed = await target.call("blobs/compose", { blobRef, parts, sizeBytes }, call());
  checkReceipt(composed, blobRef, sizeBytes);
}

/// The bytes `start` to `end` of a blob in `source`, as a stream. The whole
/// blob is asked for without a range.
async function download(source: LightspeedClient, blobRef: string, sizeBytes: number, start: number, end: number, call: CallOptionsOf): Promise<ReadableStream<Uint8Array>> {
  const whole = start === 0 && end === sizeBytes;
  const options = call();
  const headers = new Headers(options.headers);
  if (!whole) headers.set("range", `bytes=${start}-${end - 1}`);
  const response = await source.openDownload("blobs/read", { blobRef }, { ...options, headers });
  const expected = whole ? 200 : 206;
  const length = Number(response.headers.get("content-length"));
  if (response.status !== expected || !response.body || (response.headers.has("content-length") && length !== end - start)) {
    await response.body?.cancel();
    throw new BlobCopyError(`The source answered ${blobRef} bytes ${start}-${end - 1} with status ${response.status}${response.headers.has("content-length") ? ` and ${length} bytes` : ""}.`);
  }
  return response.body;
}

/// The ref of a part read from `body`, which must hold exactly `length` bytes.
async function hashRange(body: ReadableStream<Uint8Array>, length: number, blobRef: string): Promise<string> {
  const hash = createHash("sha256");
  let read = 0;
  for await (const chunk of body) {
    read += chunk.byteLength;
    hash.update(chunk);
  }
  if (read !== length) throw new BlobCopyError(`The source sent ${read} bytes of a ${length}-byte part of ${blobRef}.`);
  return `sha256:${hash.digest("hex")}`;
}

function checkReceipt(receipt: { blobRef: string; bytes: number }, blobRef: string, sizeBytes: number): void {
  if (receipt.blobRef !== blobRef || receipt.bytes !== sizeBytes) {
    throw new BlobCopyError(`The target stored ${receipt.bytes} bytes under ${receipt.blobRef}, not ${sizeBytes} under ${blobRef}.`);
  }
}
