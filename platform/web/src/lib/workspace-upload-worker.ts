import { LightspeedClient, type FileUploadPhase } from "@lightspeed-ai/sdk";
import type { WorkspaceUpload } from "@lightspeed-ai/platform-shared";
import type { UploadEntry } from "./workspace-transfers";

export type UploadMessage =
  | { kind: "progress"; phase: FileUploadPhase; path: string; index: number; bytes: number; completedBytes: number }
  | { kind: "complete"; entries: WorkspaceUpload["entries"] }
  | { kind: "error"; message: string };

// The browser supplies the length for a disk-backed Blob and emits send progress.
function sendBlob(url: string, init: RequestInit, progress: (sent: number) => void): Promise<Response> {
  return new Promise((resolve, reject) => {
    const xhr = new XMLHttpRequest();
    xhr.open("PUT", url);
    new Headers(init.headers).forEach((value, key) => xhr.setRequestHeader(key, value));
    xhr.upload.onprogress = event => progress(event.loaded);
    xhr.onerror = () => reject(new TypeError("Upload connection failed"));
    xhr.onabort = () => reject(new DOMException("Upload cancelled", "AbortError"));
    xhr.onload = () => {
      if (xhr.responseURL !== url) {
        reject(new Error("Unexpected upload redirect"));
        return;
      }
      resolve(new Response(xhr.responseText || null, {
        status: xhr.status, headers: { "content-type": xhr.getResponseHeader("content-type") ?? "" },
      }));
    };
    const abort = () => xhr.abort();
    init.signal?.throwIfAborted();
    init.signal?.addEventListener("abort", abort, { once: true });
    xhr.onloadend = () => init.signal?.removeEventListener("abort", abort);
    xhr.send(init.body as Blob);
  });
}

self.onmessage = async ({ data }: MessageEvent<{ universeId: string; entries: UploadEntry[] }>) => {
  const post = (message: UploadMessage) => self.postMessage(message);
  const client = new LightspeedClient({ endpoint: self.location.origin, universe: data.universeId, sendBlob });
  const entries: WorkspaceUpload["entries"] = [];
  let index = 0;
  let completedBytes = 0;
  try {
    for (const item of data.entries) {
      if (item.kind === "directory") {
        entries.push(item);
        continue;
      }
      index++;
      let lastPhase: FileUploadPhase | undefined;
      let lastUpdate = 0;
      const result = await client.uploadFile(item.file, {
        uploadWhileHashing: true,
        onProgress(phase, bytes) {
          const now = performance.now();
          if (phase === lastPhase && (phase === "hashing" || (now - lastUpdate < 100 && bytes < item.file.size))) return;
          lastPhase = phase;
          lastUpdate = now;
          post({ kind: "progress", phase, path: item.path, index, bytes, completedBytes });
        },
      });
      entries.push({ kind: "file", path: item.path, blobRef: result.blobRef, sizeBytes: item.file.size,
        ...(item.file.type ? { mediaType: item.file.type } : {}) });
      completedBytes += item.file.size;
    }
    post({ kind: "complete", entries });
  } catch (error) {
    post({ kind: "error", message: error instanceof Error ? error.message : String(error) });
  }
};
