import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";
import type { CallOptions, LightspeedClient } from "./client.js";
import type { BlobPutResult } from "./generated/types.js";
import { LightspeedApiError, LightspeedTransportError } from "./errors.js";

export type FileUploadPhase = "hashing" | "uploading" | "composing";
export interface FileUploadOptions extends Pick<CallOptions, "headers" | "signal"> {
  partBytes?: number;
  /** Start staging parts before the whole-file digest is known. A previously
   * stored file can have missing parts if its original parts have expired. */
  uploadWhileHashing?: boolean;
  onProgress?: (phase: FileUploadPhase, bytes: number) => void;
}

const MiB = 1024 ** 2;

function checkedReceipt(result: BlobPutResult, ref: string, size: number) {
  if (result.blobRef !== ref || result.bytes !== size) {
    throw new LightspeedTransportError("Blob receipt does not match the uploaded content");
  }
  return result;
}

async function uploadPart(client: LightspeedClient, ref: string, body: Blob, call: CallOptions,
  progress: (sent: number) => void) {
  for (let attempt = 0; ; attempt++) {
    call.signal?.throwIfAborted();
    progress(0);
    try {
      const result = await client.uploadBlob(ref, body, { ...call, onUploadProgress: progress });
      return checkedReceipt(result, ref, body.size);
    } catch (error) {
      const transient = error instanceof LightspeedTransportError ? error.transient :
        error instanceof LightspeedApiError && (error.status >= 500 || [408, 429].includes(error.status));
      if (attempt >= 2 || !transient) throw error;
      await new Promise(resolve => setTimeout(resolve, 250 * 2 ** attempt));
    }
  }
}

/** Hash in bounded reads, upload missing content-addressed parts, then join them. */
export async function uploadFile(client: LightspeedClient, file: Blob, options: FileUploadOptions = {}) {
  const { partBytes = 256 * MiB, onProgress } = options;
  const partCount = Math.max(1, Math.ceil(file.size / partBytes));
  if (!Number.isSafeInteger(partBytes) || partBytes < 1 || file.size > 1024 ** 4 || partCount > 10_000) {
    throw new RangeError("Invalid file or part size for blob composition");
  }
  const stop = new AbortController();
  const signal = options.signal ? AbortSignal.any([options.signal, stop.signal]) : stop.signal;
  const call: CallOptions = { signal };
  if (options.headers) call.headers = options.headers;
  const whole = sha256.create();
  const parts: string[] = [];
  const stored = new Set<string>();
  let uploading = false;
  async function hashParts(begin: number, end: number) {
    for (let index = begin; index < end; index++) {
      const part = partCount > 1 ? sha256.create() : undefined;
      const limit = Math.min(file.size, (index + 1) * partBytes);
      for (let pos = index * partBytes; pos < limit; pos += MiB) {
        signal.throwIfAborted();
        const bytes = new Uint8Array(await file.slice(pos, Math.min(limit, pos + MiB)).arrayBuffer());
        signal.throwIfAborted();
        whole.update(bytes);
        part?.update(bytes);
        if (!uploading) onProgress?.("hashing", pos + bytes.length);
      }
      if (part) parts.push("sha256:" + bytesToHex(part.digest()));
    }
  }
  async function stageParts(begin: number, end: number, target?: string) {
    const refs = [...new Set([...(target ? [target] : []), ...parts.slice(begin, end)])]
      .filter(ref => !stored.has(ref));
    // Presence uses query parameters. Bound each URL even for tiny custom parts.
    for (let i = 0; i < refs.length; i += 64) {
      const { blobs } = await client.hasBlobs({ ...call, blobRefs: refs.slice(i, i + 64) });
      for (const blob of blobs ?? []) if (blob.exists) stored.add(blob.blobRef);
      if (target && stored.has(target)) return true;
    }
    for (let index = begin; index < end; index++) {
      signal.throwIfAborted();
      uploading = true;
      const start = index * partBytes;
      const body = file.slice(start, start + partBytes);
      const ref = parts[index]!;
      if (!stored.has(ref)) {
        await uploadPart(client, ref, body, call, sent => onProgress?.("uploading", start + sent));
        stored.add(ref);
      }
      onProgress?.("uploading", start + body.size);
    }
    return false;
  }

  try {
    signal.throwIfAborted();
    onProgress?.("hashing", 0);
    // Read one batch ahead of the single sender. Default-sized parts start
    // immediately, while small custom parts share one presence request.
    const batch = options.uploadWhileHashing ? Math.max(1, Math.min(64, Math.floor(256 * MiB / partBytes))) : partCount;
    let pending = 0;
    for (let start = 0; start < partCount; start += batch) {
      await Promise.all([
        stageParts(pending, start),
        hashParts(start, Math.min(start + batch, partCount)),
      ]);
      pending = start;
    }
    const target = "sha256:" + bytesToHex(whole.digest());
    if (partCount === 1) parts.push(target);
    const complete = await stageParts(pending, partCount, target);
    if (partCount === 1 && !complete) return { blobRef: target, bytes: file.size };

    // Compose also renews the grace period for an already complete file.
    onProgress?.("composing", file.size);
    const result = await client.composeBlob(target, {
      ...call, parts: complete ? [target] : parts, sizeBytes: file.size,
    });
    return checkedReceipt(result, target, file.size);
  } catch (error) {
    // A failed read or transfer also cancels its concurrent sibling.
    stop.abort(error);
    throw error;
  }
}
