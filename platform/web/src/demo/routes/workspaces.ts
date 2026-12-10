/// Workspaces and blobs: the file browser's rows, trees, and saves. The
/// manifest surgery is a port of the server's `vfs.ts` against the same
/// engine manifest shape (snake_case, kind-tagged, totals recomputed after
/// every change). A "commit" here is a fresh snapshot ref plus a revision
/// bump on the workspace row; the head manifest lives on the record. A new
/// head that changes a path an installed template owns is refused.
import { Hono, type Context } from "hono";
import { bodyLimit } from "hono/body-limit";
import { DEMO_WORKSPACE_UPLOAD_LIMITS, workspaceUploadBodyBytes, workspaceUploadSchemaFor, prepareWorkspaceUpload, workspaceDownload, WorkspaceTransferError, workspaceEntryDeleteSchema, removeWorkspaceEntry } from "@lightspeed-ai/platform-shared";
import { workspaceEntryRenameSchema, renameWorkspaceEntry, workspaceEntryMoveSchema, moveWorkspaceEntry, workspaceRenameSchema } from "@lightspeed-ai/platform-shared";
import { workspaceEntriesDeleteSchema, removeWorkspaceEntries, workspaceEntriesMoveSchema, moveWorkspaceEntries } from "@lightspeed-ai/platform-shared";
import type { VfsDirEntry, VfsFileEntry, VfsTreeEntry, WorkspaceRow, WorkspaceTree } from "@/api";
import { base64ToBytes, type DemoStore, type UniverseState, type WorkspaceRecord } from "../store";
import { managedBy, managedRefusal, managedWorkspace } from "../template-lock";
import { badRequest, conflict, notFound, readBody, universeFor } from "./common";

export type Manifest = WorkspaceTree["manifest"];

export const VFS_SCHEMA_VERSION = "lightspeed.vfs.snapshot.v1";

const WORKSPACE_ID = /^[a-z0-9][a-z0-9._-]*$/;

/// How long the demo takes to save a file, so a save shows that it runs
/// (the save button's Saving… state) as it would against a real server.
const FILE_SAVE_DELAY_MS = 600;

/** The demo stores bounded files in memory. Slice the base64 at byte-aligned offsets for previews. */
export function demoBlobContent(store: DemoStore): Hono {
  const app = new Hono();
  app.get("/:id/blobs/:ref/content", c => {
    if (!universeFor(store, c)) return notFound(c);
    const blob = store.blobs.get(c.req.param("ref"));
    if (!blob) return notFound(c);
    const range = c.req.header("range")?.match(/^bytes=(\d+)-(\d*)$/);
    const start = range ? Number(range[1]) : 0;
    const end = range?.[2] ? Math.min(blob.bytes, Number(range[2]) + 1) : blob.bytes;
    if (range && (start >= blob.bytes || end <= start)) {
      return new Response(null, { status: 416, headers: { "content-range": `bytes */${blob.bytes}` } });
    }
    const base = Math.floor(start / 3);
    const bytes = base64ToBytes(blob.bytesBase64.slice(base * 4, Math.ceil(end / 3) * 4));
    const partial = start !== 0 || end !== blob.bytes;
    const headers = new Headers({ "content-type": "application/octet-stream",
      "content-length": String(end - start), "accept-ranges": "bytes" });
    if (partial) headers.set("content-range", `bytes ${start}-${end - 1}/${blob.bytes}`);
    return new Response(new Uint8Array(bytes.subarray(start - base * 3, end - base * 3)), { status: partial ? 206 : 200, headers });
  });
  return app;
}

export function workspaceRoutes(store: DemoStore): Hono {
  const app = new Hono();

  /// Moves the head to a new manifest, unless a template manages the
  /// workspace: a managed workspace is read-only.
  const commit = (c: Context, universe: UniverseState, record: WorkspaceRecord, manifest: Manifest) => {
    const owner = managedWorkspace(store, universe, record.row.workspaceId);
    if (owner) return managedRefusal(c, owner, "workspace", record.row.workspaceId);
    return c.json({ workspace: commitHead(store, record, manifest) });
  };

  app.get("/:id/workspaces", (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const rows = [...universe.workspaces.values()]
      .map((record) => record.row)
      .sort((a, b) => b.updatedAtMs - a.updatedAtMs);
    return c.json(rows);
  });

  /// Starts from the empty snapshot at revision 0 (engine truth: the first
  /// save expects 0). The id comes from the body, else the display name,
  /// else a mint.
  app.post("/:id/workspaces", async (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    const body = await readBody<{ workspaceId?: unknown; displayName?: unknown }>(c);
    const displayName = typeof body.displayName === "string" ? body.displayName.trim() || null : null;
    const workspaceId =
      (typeof body.workspaceId === "string" && body.workspaceId.trim()) ||
      (displayName ? slugify(displayName) : store.nextId("ws"));
    if (!WORKSPACE_ID.test(workspaceId) || workspaceId.length > 80) {
      return badRequest(c, "workspaceId must be lowercase letters, digits, '.', '_' or '-'");
    }
    if (universe.workspaces.has(workspaceId)) {
      return conflict(c, `engine conflict: workspace exists: ${workspaceId}`);
    }
    const now = Date.now();
    const row: WorkspaceRow = {
      workspaceId,
      displayName,
      headSnapshotRef: store.nextId("snap"),
      revision: 0,
      files: 0,
      bytes: 0,
      createdAtMs: now,
      updatedAtMs: now,
    };
    universe.workspaces.set(workspaceId, { row, manifest: emptyManifest() });
    return c.json(row, 201);
  });

  /// Renames a workspace, unless a template owns it, managed or open.
  app.patch("/:id/workspaces/:workspaceId", async (c) => {
    const universe = universeFor(store, c);
    const record = universe?.workspaces.get(c.req.param("workspaceId"));
    if (!universe || !record) return notFound(c);
    const owner = managedBy(store, universe, "workspace", record.row.workspaceId);
    if (owner) return managedRefusal(c, owner, "workspace", record.row.workspaceId);
    const body = workspaceRenameSchema.safeParse(await c.req.json().catch(() => null));
    if (!body.success) return badRequest(c, "A workspace name and expectedRevision are required");
    if (record.row.revision !== body.data.expectedRevision)
      return conflict(c, "Workspace changed. Close this dialog and try again.");
    record.row = { ...record.row, displayName: body.data.displayName, revision: record.row.revision + 1, updatedAtMs: Date.now() };
    return c.json({ workspace: record.row });
  });

  app.delete("/:id/workspaces/:workspaceId", (c) => {
    const universe = universeFor(store, c);
    const record = universe?.workspaces.get(c.req.param("workspaceId"));
    if (!universe || !record) return notFound(c);
    // A workspace a template owns, managed or open, is not deleted.
    const owner = managedBy(store, universe, "workspace", record.row.workspaceId);
    if (owner) return managedRefusal(c, owner, "workspace", record.row.workspaceId);
    universe.workspaces.delete(record.row.workspaceId);
    return c.json({ workspace: record.row });
  });

  app.get("/:id/workspaces/:workspaceId/tree", (c) => {
    const universe = universeFor(store, c);
    const record = universe?.workspaces.get(c.req.param("workspaceId"));
    if (!record) return notFound(c, "not found in engine");
    const tree: WorkspaceTree = {
      workspace: record.row,
      manifest: record.manifest,
      uploadLimits: DEMO_WORKSPACE_UPLOAD_LIMITS,
    };
    return c.json(tree);
  });

  app.post(
    "/:id/workspaces/:workspaceId/upload",
    bodyLimit({
      maxSize: workspaceUploadBodyBytes(DEMO_WORKSPACE_UPLOAD_LIMITS),
      onError: (c) =>
        c.json(
          {
            error: "Upload request is too large. Select fewer files or folders.",
          },
          413,
        ),
    }),
    async (c) => {
      const universe = universeFor(store, c);
      const record = universe?.workspaces.get(c.req.param("workspaceId"));
      if (!universe || !record) return notFound(c);
      const parsed = workspaceUploadSchemaFor(DEMO_WORKSPACE_UPLOAD_LIMITS).safeParse(await readBody(c));
      if (!parsed.success)
        return badRequest(c, parsed.error.issues[0]?.message ?? "Invalid upload");
      if (record.row.revision !== parsed.data.expectedRevision)
        return conflict(
          c,
          "Workspace changed since it was loaded — reload and retry",
        );
      try {
        const { manifest, files } = prepareWorkspaceUpload(
          record.manifest,
          parsed.data,
        );
        for (const { input, entry } of files) {
          if ("blobRef" in input) {
            if (store.blobs.get(input.blobRef)?.bytes !== input.sizeBytes) return badRequest(c, "Unknown blob or size");
          } else entry.blob_ref = store.putBytes(base64ToBytes(input.contentBase64));
        }
        return commit(c, universe, record, manifest);
      } catch (error) {
        if (error instanceof WorkspaceTransferError)
          return c.json({ error: error.message }, error.status);
        throw error;
      }
    },
  );

  app.post("/:id/workspaces/:workspaceId/rename", async (c) => {
    const universe = universeFor(store, c);
    const record = universe?.workspaces.get(c.req.param("workspaceId"));
    if (!universe || !record) return notFound(c);
    const parsed = workspaceEntryRenameSchema.safeParse(await c.req.json().catch(() => null));
    if (!parsed.success) return badRequest(c, "Enter a valid path, name and expectedRevision");
    if (record.row.revision !== parsed.data.expectedRevision)
      return conflict(c, "Workspace changed. Close this dialog and try again.");
    try {
      return commit(c, universe, record, renameWorkspaceEntry(record.manifest, parsed.data.path, parsed.data.name));
    } catch (error) {
      if (error instanceof WorkspaceTransferError) return c.json({ error: error.message }, error.status);
      throw error;
    }
  });

  app.post("/:id/workspaces/:workspaceId/move", async (c) => {
    const universe = universeFor(store, c);
    const record = universe?.workspaces.get(c.req.param("workspaceId"));
    if (!universe || !record) return notFound(c);
    const parsed = workspaceEntryMoveSchema.safeParse(await c.req.json().catch(() => null));
    if (!parsed.success) return badRequest(c, "Enter a valid path, destination and expectedRevision");
    if (record.row.revision !== parsed.data.expectedRevision)
      return conflict(c, "Workspace changed. Reload and try the move again.");
    try {
      return commit(c, universe, record, moveWorkspaceEntry(record.manifest, parsed.data.path, parsed.data.destination));
    } catch (error) {
      if (error instanceof WorkspaceTransferError) return c.json({ error: error.message }, error.status);
      throw error;
    }
  });

  app.post("/:id/workspaces/:workspaceId/entries/delete", async (c) => {
    const universe = universeFor(store, c);
    const record = universe?.workspaces.get(c.req.param("workspaceId"));
    if (!universe || !record) return notFound(c);
    const parsed = workspaceEntriesDeleteSchema.safeParse(await c.req.json().catch(() => null));
    if (!parsed.success) return badRequest(c, "Enter valid paths and expectedRevision");
    if (record.row.revision !== parsed.data.expectedRevision)
      return conflict(c, "Workspace changed. Review the selection and try again.");
    try {
      return commit(c, universe, record, removeWorkspaceEntries(record.manifest, parsed.data.paths));
    } catch (error) {
      if (error instanceof WorkspaceTransferError) return c.json({ error: error.message }, error.status);
      throw error;
    }
  });

  app.post("/:id/workspaces/:workspaceId/entries/move", async (c) => {
    const universe = universeFor(store, c);
    const record = universe?.workspaces.get(c.req.param("workspaceId"));
    if (!universe || !record) return notFound(c);
    const parsed = workspaceEntriesMoveSchema.safeParse(await c.req.json().catch(() => null));
    if (!parsed.success) return badRequest(c, "Enter valid paths, parent and expectedRevision");
    if (record.row.revision !== parsed.data.expectedRevision)
      return conflict(c, "Workspace changed. Reload and try the move again.");
    try {
      return commit(c, universe, record, moveWorkspaceEntries(record.manifest, parsed.data.paths, parsed.data.parent));
    } catch (error) {
      if (error instanceof WorkspaceTransferError) return c.json({ error: error.message }, error.status);
      throw error;
    }
  });

  app.delete("/:id/workspaces/:workspaceId/entries", (c) => {
    const universe = universeFor(store, c);
    const record = universe?.workspaces.get(c.req.param("workspaceId"));
    if (!universe || !record) return notFound(c);
    const parsed = workspaceEntryDeleteSchema.safeParse({
      path: c.req.query("path"),
      expectedRevision: c.req.query("expectedRevision")
        ? Number(c.req.query("expectedRevision"))
        : undefined,
    });
    if (!parsed.success)
      return badRequest(c, "A valid path and expectedRevision are required");
    if (record.row.revision !== parsed.data.expectedRevision)
      return conflict(
        c,
        "Workspace changed. Review the folder or file and try again.",
      );
    try {
      return commit(c, universe, record, removeWorkspaceEntry(record.manifest, parsed.data.path));
    } catch (error) {
      if (error instanceof WorkspaceTransferError)
        return c.json({ error: error.message }, error.status);
      throw error;
    }
  });

  app.get("/:id/workspaces/:workspaceId/download", async (c) => {
    const record = universeFor(store, c)?.workspaces.get(
      c.req.param("workspaceId"),
    );
    if (!record) return notFound(c);
    try {
      return await workspaceDownload(
        record.manifest,
        c.req.query("path") ?? "",
        record.row.workspaceId,
        async (ref) => {
          const blob = store.blobs.get(ref);
          if (!blob) throw new Error("Blob not found");
          return new Response(new Uint8Array(base64ToBytes(blob.bytesBase64)));
        },
      );
    } catch (error) {
      if (error instanceof WorkspaceTransferError)
        return c.json({ error: error.message }, error.status);
      throw error;
    }
  });

  /// Write a file: store the blob, graft it into a copy of the head
  /// manifest, commit. A stale `expectedRevision` is a 409, not a clobber.
  app.put("/:id/workspaces/:workspaceId/files/:path{.+}", async (c) => {
    // Before anything is checked, so a conflict is judged as the save lands.
    await new Promise((resolve) => setTimeout(resolve, FILE_SAVE_DELAY_MS));
    const universe = universeFor(store, c);
    const record = universe?.workspaces.get(c.req.param("workspaceId"));
    if (!record) return notFound(c, "not found in engine");
    const body = await readBody<{
      contentText?: unknown;
      contentBase64?: unknown;
      mediaType?: unknown;
      expectedRevision?: unknown;
    }>(c);
    const hasText = typeof body.contentText === "string";
    const hasBase64 = typeof body.contentBase64 === "string";
    if (hasText === hasBase64) {
      return badRequest(c, "exactly one of contentText or contentBase64 is required");
    }
    const expectedRevision = revisionOf(body.expectedRevision);
    if (expectedRevision === null) return badRequest(c, "expectedRevision is required");
    if (record.row.revision !== expectedRevision) {
      return conflict(c, "workspace changed since it was loaded — reload and retry");
    }
    const bytes =
      typeof body.contentBase64 === "string"
        ? base64ToBytes(body.contentBase64)
        : new TextEncoder().encode(typeof body.contentText === "string" ? body.contentText : "");
    const blobRef = store.putBytes(bytes);
    const manifest = structuredClone(record.manifest);
    try {
      setFile(manifest, c.req.param("path"), {
        kind: "file",
        blob_ref: blobRef,
        size_bytes: bytes.length,
        ...(typeof body.mediaType === "string" && body.mediaType
          ? { media_type: body.mediaType }
          : {}),
        executable: false,
      });
    } catch (error) {
      if (error instanceof VfsPathError) return badRequest(c, error.message);
      throw error;
    }
    return commit(c, universe!, record, manifest);
  });

  app.delete("/:id/workspaces/:workspaceId/files/:path{.+}", (c) => {
    const universe = universeFor(store, c);
    const record = universe?.workspaces.get(c.req.param("workspaceId"));
    if (!record) return notFound(c, "not found in engine");
    const expectedRevision = revisionOf(c.req.query("expectedRevision"));
    if (expectedRevision === null) {
      return badRequest(c, "expectedRevision query parameter is required");
    }
    if (record.row.revision !== expectedRevision) {
      return conflict(c, "workspace changed since it was loaded — reload and retry");
    }
    const manifest = structuredClone(record.manifest);
    let removed: boolean;
    try {
      removed = removeFile(manifest, c.req.param("path"));
    } catch (error) {
      if (error instanceof VfsPathError) return badRequest(c, error.message);
      throw error;
    }
    if (!removed) return notFound(c, "file not found");
    return commit(c, universe!, record, manifest);
  });


  return app;
}

// ---------------------------------------------------------------------------
// Manifest surgery (port of platform/backend/src/vfs.ts)
// ---------------------------------------------------------------------------

export function emptyManifest(): Manifest {
  return { schema_version: VFS_SCHEMA_VERSION, root: { entries: {} }, totals: { files: 0, bytes: 0 } };
}

export class VfsPathError extends Error {}

/// Normalizes and validates a slash-separated file path into segments.
function pathSegments(path: string): string[] {
  const segments = path.split("/").filter((segment) => segment.length > 0);
  if (segments.length === 0) throw new VfsPathError("empty path");
  for (const segment of segments) {
    if (segment === "." || segment === "..") {
      throw new VfsPathError(`invalid path segment: ${segment}`);
    }
  }
  return segments;
}

/// Inserts or replaces the file at `path`, creating parent directories.
/// Fails if a parent segment exists as a file, or the target is a directory.
export function setFile(manifest: Manifest, path: string, file: VfsFileEntry): void {
  const segments = pathSegments(path);
  const name = segments.pop()!;
  let entries = manifest.root.entries;
  for (const segment of segments) {
    const existing = entries[segment];
    if (existing === undefined) {
      const dir: VfsDirEntry = { kind: "directory", entries: {} };
      entries[segment] = dir;
      entries = dir.entries;
    } else if (existing.kind === "directory") {
      entries = existing.entries;
    } else {
      throw new VfsPathError(`path conflicts with an existing file: ${segment}`);
    }
  }
  const target = entries[name];
  if (target !== undefined && target.kind === "directory") {
    throw new VfsPathError(`path is a directory: ${path}`);
  }
  entries[name] = file;
  recomputeTotals(manifest);
}

/// Removes the file at `path` and prunes directories left empty.
/// Returns false when the path does not exist as a file.
export function removeFile(manifest: Manifest, path: string): boolean {
  const segments = pathSegments(path);
  const name = segments.pop()!;
  const stack: { entries: Record<string, VfsTreeEntry>; name: string }[] = [];
  let entries = manifest.root.entries;
  for (const segment of segments) {
    const existing = entries[segment];
    if (existing === undefined || existing.kind !== "directory") return false;
    stack.push({ entries, name: segment });
    entries = existing.entries;
  }
  const target = entries[name];
  if (target === undefined || target.kind !== "file") return false;
  delete entries[name];
  for (let i = stack.length - 1; i >= 0; i--) {
    const { entries: parent, name: dirName } = stack[i]!;
    const dir = parent[dirName];
    if (dir?.kind === "directory" && Object.keys(dir.entries).length === 0) {
      delete parent[dirName];
    } else {
      break;
    }
  }
  recomputeTotals(manifest);
  return true;
}

function recomputeTotals(manifest: Manifest): void {
  const totals = { files: 0, bytes: 0 };
  const walk = (entries: Record<string, VfsTreeEntry>) => {
    for (const entry of Object.values(entries)) {
      if (entry.kind === "file") {
        totals.files += 1;
        totals.bytes += entry.size_bytes;
      } else {
        walk(entry.entries);
      }
    }
  };
  walk(manifest.root.entries);
  manifest.totals = totals;
}

/// Advances the head: new snapshot ref, revision + 1, totals from the
/// manifest — what `vfs/snapshots/commit` + `vfs/workspaces/update` do.
export function commitHead(store: DemoStore, record: WorkspaceRecord, manifest: Manifest): WorkspaceRow {
  record.manifest = manifest;
  record.row.headSnapshotRef = store.nextId("snap");
  record.row.revision += 1;
  record.row.files = manifest.totals.files;
  record.row.bytes = manifest.totals.bytes;
  record.row.updatedAtMs = Date.now();
  return record.row;
}

/// A non-negative integer from a JSON number or a query string; null otherwise.
function revisionOf(value: unknown): number | null {
  const parsed = typeof value === "number" ? value : typeof value === "string" ? Number(value) : NaN;
  return Number.isInteger(parsed) && parsed >= 0 ? parsed : null;
}

function slugify(name: string): string {
  return (
    name
      .toLowerCase()
      .normalize("NFKD")
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-+|-+$/g, "")
      .slice(0, 60) || "workspace"
  );
}
