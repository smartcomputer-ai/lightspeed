import { createHash } from "node:crypto";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import type { AddressInfo } from "node:net";
import { buffer } from "node:stream/consumers";
import { setTimeout as sleep } from "node:timers/promises";

interface RecordedRequest { operation: string; ref?: string; count?: number; range?: string; body?: any }

/** A runtime's blobs, snapshots and workspaces in memory, behind a real local port. */
export interface FileRuntime {
  readonly url: string;
  readonly requests: RecordedRequest[];
  readonly blobs: Map<string, Buffer>;
  readonly manifests: Map<string, any>;
  readonly workspaces: Map<string, any>;
  /** Most uploads and downloads that ran at the same time. */
  readonly peak: () => number;
  /**
   * Changes how the next answers go wrong. `cutDownload` ends a download after some bytes,
   * once the client has `seen` them. `together` holds uploads and downloads back until so
   * many run at the same time.
   */
  readonly faults: { ignoreRanges?: boolean; cutDownload?: { after: number; seen: () => Promise<boolean> }; refuseUpload?: string; together?: number };
  add(content: string | Uint8Array): string;
  of(operation: string): RecordedRequest[];
  close(): Promise<void>;
}

export const sha = (content: string | Uint8Array) => `sha256:${createHash("sha256").update(content).digest("hex")}`;

/** `refOf` names a committed manifest; by default a hash of what arrived, which is not what a runtime gives. */
export async function startFileRuntime(refOf: (manifest: any) => string = manifest => sha(JSON.stringify(manifest))): Promise<FileRuntime> {
  const requests: RecordedRequest[] = [];
  const blobs = new Map<string, Buffer>();
  const manifests = new Map<string, any>();
  const workspaces = new Map<string, any>();
  const faults: FileRuntime["faults"] = {};
  let active = 0;
  let peak = 0;
  const store = (content: string | Uint8Array) => { const ref = sha(content); blobs.set(ref, Buffer.from(content as Uint8Array)); return ref; };
  const totals = (snapshotRef: string) => ({ snapshotRef, ...manifests.get(snapshotRef).totals });

  const answer = async (request: IncomingMessage, response: ServerResponse) => {
    const { pathname, searchParams } = new URL(request.url!, "http://local");
    const send = (body: unknown, status = 200) => response.writeHead(status, { "content-type": "application/json" }).end(JSON.stringify(body));
    const fail = (status: number, kind: string, detail: string) => send({ type: "about:blank", title: "Refused", status, kind, detail }, status);
    const bytes = await buffer(request);
    const json = () => JSON.parse(bytes.toString());
    const [area, second, third] = pathname.replace(/^\/api\/v1\//, "").replace(/^universes\/[^/]+\//, "").split("/").map(decodeURIComponent);
    const record = (operation: string, extra: Omit<RecordedRequest, "operation"> = {}) => { requests.push({ operation, ...extra }); };

    if (area === "connection") return send({ runtime: "runtime", contractRevision: "1", defaultUniverse: "00000000-0000-0000-0000-000000000001", caller: { single: true } });
    if (area === "blobs" && second === "presence") {
      const refs = searchParams.getAll("blobRefs");
      record("has", { count: refs.length });
      return send({ blobs: refs.map(blobRef => ({ blobRef, exists: blobs.has(blobRef) })) });
    }
    if (area === "blobs" && second === "batch") {
      const stored = json().blobs.map(({ bytesBase64 }: { bytesBase64: string }) => Buffer.from(bytesBase64, "base64"));
      record("put", { count: stored.length });
      return send({ blobs: stored.map((content: Buffer) => ({ blobRef: store(content), bytes: content.length })) });
    }
    if (area === "blobs" && request.method === "PUT") {
      record("upload", { ref: second! });
      if (faults.refuseUpload) return fail(400, "invalidRequest", faults.refuseUpload);
      if (sha(bytes) !== second || Number(request.headers["content-length"]) !== bytes.length) return fail(400, "invalidRequest", "blob length/digest mismatch");
      return send({ blobRef: store(bytes), bytes: bytes.length });
    }
    if (area === "blobs" && third === "compose") {
      const { parts, sizeBytes } = json();
      record("compose", { ref: second!, body: { parts, sizeBytes } });
      const joined = Buffer.concat(parts.map((part: string) => blobs.get(part)!));
      if (sha(joined) !== second || joined.length !== sizeBytes) return fail(400, "invalidRequest", "parts do not join to blobRef");
      return send({ blobRef: store(joined), bytes: joined.length });
    }
    if (area === "blobs") {
      const { range } = request.headers;
      record("read", { ref: second!, ...(range ? { range } : {}) });
      const content = blobs.get(second!);
      if (!content) return fail(404, "notFound", `blob not found: ${second}`);
      const start = range && !faults.ignoreRanges ? Number(/bytes=(\d+)-/.exec(range)![1]) : 0;
      const body = content.subarray(start);
      response.writeHead(start ? 206 : 200, {
        "content-type": "application/octet-stream", "content-length": body.length, ...(start ? { "content-range": `bytes ${start}-${content.length - 1}/${content.length}` } : {}),
      });
      if (!faults.cutDownload) return response.end(body);
      const { after, seen } = faults.cutDownload;
      delete faults.cutDownload;
      response.write(body.subarray(0, after));
      while (!await seen()) await sleep(5);
      response.destroy();
      return;
    }
    if (second === "snapshots") {
      if (request.method === "POST") {
        const { manifest } = json();
        const ref = refOf(manifest);
        record("commit", { ref });
        manifests.set(ref, manifest);
        return send(totals(ref));
      }
      record("readSnapshot", { ref: third! });
      return manifests.has(third!) ? send({ ...totals(third!), manifest: manifests.get(third!) }) : fail(404, "notFound", `snapshot not found: ${third}`);
    }
    const body = bytes.length ? json() : undefined;
    record(`${request.method} workspaces`, { ...(third ? { ref: third } : {}), ...(body ? { body } : {}) });
    if (!third && request.method === "GET") return send({ workspaces: [...workspaces.values()] });
    if (!third) {
      const workspaceId = body.workspaceId ?? `ws_${workspaces.size + 1}`;
      const headSnapshotRef = body.snapshotRef ?? "sha256:empty";
      workspaces.set(workspaceId, { workspaceId, displayName: body.displayName ?? null, headSnapshotRef, files: 0, bytes: 0, revision: 0, createdAtMs: 1, updatedAtMs: 1 });
      return send({ workspace: workspaces.get(workspaceId) });
    }
    const workspace = workspaces.get(third);
    if (!workspace) return fail(404, "notFound", `workspace not found: ${third}`);
    if (request.method === "PATCH") {
      if (body.expectedRevision !== undefined && body.expectedRevision !== workspace.revision) return fail(409, "conflict", "the workspace changed");
      Object.assign(workspace, { headSnapshotRef: body.snapshotRef, displayName: body.displayName ?? workspace.displayName, revision: workspace.revision + 1 });
    }
    if (request.method === "DELETE") workspaces.delete(third);
    return send({ workspace });
  };

  const server = createServer((request, response) => {
    peak = Math.max(peak, ++active);
    let running = true;
    const done = () => { if (running) active -= 1; running = false; };
    response.on("finish", done).on("close", done);
    const wait = async () => {
      if (!faults.together || request.url!.includes("/snapshots")) return;
      while (peak < faults.together) await sleep(5);
      // One more at the same time would be too many, and would arrive now.
      await sleep(20);
    };
    wait().then(() => answer(request, response)).catch(() => response.destroy());
  });
  await new Promise<void>(resolve => server.listen(0, "127.0.0.1", resolve));
  return {
    url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    requests, blobs, manifests, workspaces, faults, peak: () => peak, add: store,
    of: operation => requests.filter(request => request.operation === operation),
    close: () => new Promise(resolve => { server.close(() => resolve()); server.closeAllConnections(); }),
  };
}
