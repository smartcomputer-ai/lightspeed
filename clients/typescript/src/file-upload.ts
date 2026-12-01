import { sha256 } from "@noble/hashes/sha2.js";
import { bytesToHex } from "@noble/hashes/utils.js";
import type { CallOptions, LightspeedClient } from "./client.js";
import type { BlobPutResult } from "./generated/types.js";
import { LightspeedApiError, LightspeedTransportError } from "./errors.js";

export type FileUploadPhase = "hashing" | "uploading" | "composing";
export interface FileUploadOptions extends Pick<CallOptions, "headers" | "signal"> {
  partBytes?: number;
  onProgress?: (phase: FileUploadPhase, bytes: number) => void;
}

const MiB = 1024 ** 2;

function checkedReceipt(result: BlobPutResult, ref: string, size: number) {
  if (result.blobRef !== ref || result.bytes !== size) {
    throw new LightspeedTransportError("Blob receipt does not match the uploaded content");
  }
  return result;
}

/** Hash in bounded reads, upload missing content-addressed parts, then join them. */
export async function uploadFile(client: LightspeedClient, file: Blob, options: FileUploadOptions = {}) {
  const { signal, partBytes = 256 * MiB, onProgress } = options;
  if (!Number.isSafeInteger(partBytes) || partBytes < 1 || file.size > 1024 ** 4 ||
      Math.ceil(file.size / partBytes) > 10_000) {
    throw new RangeError("Invalid file or part size for blob composition");
  }
  const call: CallOptions = {};
  if (options.headers) call.headers = options.headers;
  if (signal) call.signal = signal;
  const whole = sha256.create();
  const parts: string[] = [];
  onProgress?.("hashing", 0);
  for (let start = 0; start < file.size; start += partBytes) {
    const end = Math.min(file.size, start + partBytes);
    const part = sha256.create();
    for (let pos = start; pos < end; pos += MiB) {
      signal?.throwIfAborted();
      const bytes = new Uint8Array(await file.slice(pos, Math.min(end, pos + MiB)).arrayBuffer());
      whole.update(bytes);
      if (file.size > partBytes) part.update(bytes);
      onProgress?.("hashing", pos + bytes.length);
    }
    if (file.size > partBytes) parts.push("sha256:" + bytesToHex(part.digest()));
  }
  const target = "sha256:" + bytesToHex(whole.digest());
  if (!parts.length) parts.push(target);
  signal?.throwIfAborted();
  const refs = [...new Set([target, ...parts])];
  const stored = new Set<string>();
  // Presence uses query parameters. Keep each URL below common ingress limits.
  for (let start = 0; start < refs.length; start += 64) {
    const { blobs } = await client.hasBlobs({ ...call, blobRefs: refs.slice(start, start + 64) });
    for (const blob of blobs ?? []) if (blob.exists) stored.add(blob.blobRef);
    if (stored.has(target)) break;
  }
  if (!stored.has(target)) {
    for (const [index, ref] of parts.entries()) {
      const start = index * partBytes;
      const body = file.slice(start, start + partBytes);
      if (!stored.has(ref)) {
        for (let attempt = 0; ; attempt++) {
          signal?.throwIfAborted();
          onProgress?.("uploading", start);
          try {
            const result = await client.uploadBlob(ref, body, {
              ...call,
              onUploadProgress: sent => onProgress?.("uploading", start + sent),
            });
            checkedReceipt(result, ref, body.size);
            break;
          } catch (error) {
            const transient = error instanceof LightspeedTransportError ? error.transient :
              error instanceof LightspeedApiError && (error.status >= 500 || [408, 429].includes(error.status));
            if (attempt >= 2 || !transient) throw error;
            await new Promise(resolve => setTimeout(resolve, 250 * 2 ** attempt));
          }
        }
        stored.add(ref);
      }
      onProgress?.("uploading", start + body.size);
    }
    if (parts.length === 1) return { blobRef: target, bytes: file.size };
  }
  // Compose also renews the grace period for an already complete file.
  onProgress?.("composing", file.size);
  const result = await client.composeBlob(target, {
    ...call, parts: stored.has(target) ? [target] : parts, sizeBytes: file.size,
  });
  return checkedReceipt(result, target, file.size);
}
