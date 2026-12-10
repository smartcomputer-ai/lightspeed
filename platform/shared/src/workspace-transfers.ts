import { z } from "zod";

/// How much one workspace upload may carry: total file content and entries.
/// The Platform reads them from its environment and reports them to the web,
/// so browser and server validate against the same values.
export interface WorkspaceUploadLimits {
  maxBytes: number;
  maxEntries: number;
}

const MIB = 1024 * 1024;

export const MAX_CONFIGURABLE_WORKSPACE_UPLOAD_BYTES = 1024 ** 4;
export const DEFAULT_WORKSPACE_UPLOAD_LIMITS: WorkspaceUploadLimits = {
  maxBytes: MAX_CONFIGURABLE_WORKSPACE_UPLOAD_BYTES,
  maxEntries: 10_000,
};

// Legacy clients and the in-browser demo still send inline JSON.
export const DEMO_WORKSPACE_UPLOAD_LIMITS = { maxBytes: 32 * MIB, maxEntries: 10_000 };
function inlineLimit(limits: WorkspaceUploadLimits) {
  return limits.maxBytes <= 256 * MIB ? limits.maxBytes : 32 * MIB;
}

export function workspaceUploadBodyBytes(limits: WorkspaceUploadLimits): number {
  return Math.max(Math.ceil(inlineLimit(limits) * 1.5), MIB);
}

export function formatUploadBytes(bytes: number): string {
  if (bytes >= 1024 ** 4) return `${+(bytes / 1024 ** 4).toFixed(1)} TiB`;
  if (bytes >= 1024 * MIB) return `${+(bytes / (1024 * MIB)).toFixed(1)} GiB`;
  if (bytes >= MIB) return `${+(bytes / MIB).toFixed(1)} MiB`;
  if (bytes >= 1024) return `${+(bytes / 1024).toFixed(1)} KiB`;
  return `${bytes} bytes`;
}

/// A workspace id the Platform creates: stricter than the runtime's rule, so
/// an id made anywhere can also be made through the web.
export const workspaceIdSchema = z
  .string()
  .regex(/^[a-z0-9][a-z0-9._-]*$/)
  .max(80);

export function validWorkspaceTransferPath(path: string): boolean {
  return (
    path.length > 0 &&
    !/[\\\x00-\x1f]/.test(path) &&
    path
      .split("/")
      .every((part) => part !== "" && part !== "." && part !== "..")
  );
}

const pathSchema = z
  .string()
  .max(4096)
  .refine(validWorkspaceTransferPath, "Invalid relative path");
export const workspaceEntryDeleteSchema = z.object({
  path: pathSchema,
  expectedRevision: z.number().int().nonnegative(),
});
export const workspaceEntryRenameSchema = workspaceEntryDeleteSchema.extend({
  name: pathSchema.refine(
    (name) => !name.includes("/"),
    "Enter a single file or folder name",
  ),
});
export const workspaceEntryMoveSchema = workspaceEntryDeleteSchema.extend({
  destination: pathSchema,
});

/// How many paths one batch delete or move may name, as one upload may.
export const MAX_WORKSPACE_BATCH_ENTRIES = DEFAULT_WORKSPACE_UPLOAD_LIMITS.maxEntries;
const batchPaths = z
  .array(pathSchema)
  .min(1)
  .max(MAX_WORKSPACE_BATCH_ENTRIES)
  .superRefine((paths, ctx) => {
    const seen = new Set<string>();
    for (const path of paths) {
      if (seen.has(path))
        ctx.addIssue({ code: "custom", message: `Duplicate path: ${path}` });
      seen.add(path);
    }
  });
/// Several files and folders deleted in one revision.
export const workspaceEntriesDeleteSchema = z.object({
  paths: batchPaths,
  expectedRevision: z.number().int().nonnegative(),
});
/// Several files and folders moved, names kept, into one folder (`parent`;
/// empty for the workspace root) in one revision.
export const workspaceEntriesMoveSchema = workspaceEntriesDeleteSchema.extend({
  parent: z.union([z.literal(""), pathSchema]),
});
const base64Content = z.string().refine((value) => {
  const padding = value.endsWith("==") ? 2 : value.endsWith("=") ? 1 : 0;
  return (
    value.length % 4 === 0 &&
    !/[^A-Za-z0-9+/]/.test(value.slice(0, value.length - padding))
  );
}, "Invalid base64 content");

/// The upload request schema for a deployment's limits.
export function workspaceUploadSchemaFor(limits: WorkspaceUploadLimits) {
  const inlineFile = z.strictObject({
    kind: z.literal("file"),
    path: pathSchema,
    contentBase64: z
      .string()
      .max(Math.ceil(inlineLimit(limits) / 3) * 4)
      .pipe(base64Content),
    mediaType: z.string().max(255).optional(),
  });
  return z
    .object({
      expectedRevision: z.number().int().nonnegative(),
      replace: z.boolean().default(false),
      entries: z
        .array(
          z.union([
            inlineFile,
            z.strictObject({ kind: z.literal("file"), path: pathSchema,
              blobRef: z.string().regex(/^sha256:[0-9a-f]{64}$/),
              sizeBytes: z.number().int().nonnegative().max(MAX_CONFIGURABLE_WORKSPACE_UPLOAD_BYTES),
              mediaType: z.string().max(255).optional(),
            }),
            z.object({ kind: z.literal("directory"), path: pathSchema }),
          ]),
        )
        .min(1)
        .max(limits.maxEntries),
    })
    .superRefine((value, ctx) => {
      let bytes = 0;
      let inlineBytes = 0;
      const paths = new Set<string>();
      for (const entry of value.entries) {
        if (paths.has(entry.path))
          ctx.addIssue({
            code: "custom",
            message: `Duplicate path: ${entry.path}`,
          });
        paths.add(entry.path);
        if (entry.kind === "file") {
          if ("contentBase64" in entry) inlineBytes += base64Size(entry.contentBase64);
          else bytes += entry.sizeBytes;
        }
      }
      if (inlineBytes > inlineLimit(limits) || bytes + inlineBytes > limits.maxBytes)
        ctx.addIssue({
          code: "custom",
          message: `Upload exceeds ${formatUploadBytes(limits.maxBytes)}`,
        });
    });
}

export const workspaceUploadSchema = workspaceUploadSchemaFor(
  DEFAULT_WORKSPACE_UPLOAD_LIMITS,
);
export type WorkspaceUpload = z.infer<typeof workspaceUploadSchema>;

function base64Size(value: string): number {
  return (
    (value.length / 4) * 3 -
    (value.endsWith("==") ? 2 : value.endsWith("=") ? 1 : 0)
  );
}

interface TransferFile {
  kind: "file";
  blob_ref: string;
  size_bytes: number;
  media_type?: string;
  executable: boolean;
}
interface TransferDirectory {
  kind: "directory";
  entries: Record<string, TransferEntry>;
}
type TransferEntry = TransferFile | TransferDirectory;
interface TransferManifest {
  root: { entries: Record<string, TransferEntry> };
  totals: { files: number; bytes: number };
}

export class WorkspaceTransferError extends Error {
  constructor(
    message: string,
    readonly status: 400 | 404 | 409,
  ) {
    super(message);
  }
}

function own(
  entries: Record<string, TransferEntry>,
  name: string,
): TransferEntry | undefined {
  return Object.hasOwn(entries, name) ? entries[name] : undefined;
}
function assign(
  entries: Record<string, TransferEntry>,
  name: string,
  entry: TransferEntry,
) {
  Object.defineProperty(entries, name, {
    value: entry,
    enumerable: true,
    writable: true,
    configurable: true,
  });
}

export function workspaceUploadConflicts(
  manifest: TransferManifest,
  entries: Array<{ kind: "file" | "directory"; path: string }>,
): string[] {
  const conflicts: string[] = [];
  for (const input of entries) {
    let parent = manifest.root.entries;
    const segments = input.path.split("/");
    for (let i = 0; i < segments.length; i++) {
      const existing = own(parent, segments[i]!);
      if (!existing) break;
      if (i < segments.length - 1) {
        if (existing.kind !== "directory")
          throw new WorkspaceTransferError(
            `A file blocks the destination folder: ${input.path}`,
            409,
          );
        parent = existing.entries;
      } else if (existing.kind !== input.kind) {
        throw new WorkspaceTransferError(
          `A ${existing.kind} already exists at ${input.path}. Choose a different name and upload again.`,
          409,
        );
      } else if (input.kind === "file") conflicts.push(input.path);
    }
  }
  return conflicts;
}

export function renameWorkspaceEntry<T extends TransferManifest>(
  source: T,
  path: string,
  name: string,
): T {
  if (
    !workspaceEntryRenameSchema.safeParse({ path, name, expectedRevision: 0 })
      .success
  )
    throw new WorkspaceTransferError("Enter a valid file or folder name", 400);
  return moveWorkspaceEntry(
    source,
    path,
    [...path.split("/").slice(0, -1), name].join("/"),
  );
}

export function moveWorkspaceEntry<T extends TransferManifest>(
  source: T,
  path: string,
  destination: string,
): T {
  if (
    !workspaceEntryMoveSchema.safeParse({ path, destination, expectedRevision: 0 })
      .success
  )
    throw new WorkspaceTransferError(
      "Enter valid source and destination paths",
      400,
    );
  const manifest = structuredClone(source);
  const entry = findEntry(manifest, path);
  if (path === destination) return manifest;
  if (destination.startsWith(`${path}/`))
    throw new WorkspaceTransferError(
      "A folder cannot be moved inside itself.",
      400,
    );
  const destinationParts = destination.split("/");
  const name = destinationParts.pop()!;
  const destinationParent = findEntry(manifest, destinationParts.join("/"));
  if (destinationParent.kind !== "directory")
    throw new WorkspaceTransferError("The destination must be a folder.", 409);
  if (own(destinationParent.entries, name))
    throw new WorkspaceTransferError(
      "A file or folder with this name already exists.",
      409,
    );
  assign(destinationParent.entries, name, entry);
  detach(manifest, path);
  return manifest;
}

export function removeWorkspaceEntry<T extends TransferManifest>(
  source: T,
  path: string,
): T {
  const manifest = structuredClone(source);
  const entry = findEntry(manifest, path);
  if (!path)
    throw new WorkspaceTransferError("Select a file or folder to delete", 400);
  detach(manifest, path);
  subtractTotals(manifest, entry);
  return manifest;
}

/// The paths a batch acts on: each once, without those inside another
/// selected folder (they go with it). In the order given.
export function topLevelWorkspacePaths(paths: Iterable<string>): string[] {
  const unique = [...new Set(paths)];
  const chosen = new Set(unique);
  return unique.filter((path) => {
    const parts = path.split("/");
    for (let i = 1; i < parts.length; i++)
      if (chosen.has(parts.slice(0, i).join("/"))) return false;
    return true;
  });
}

/// The folder a path sits in ("" for the workspace root).
export function workspaceParentPath(path: string): string {
  return path.split("/").slice(0, -1).join("/");
}

/// Removes several files and folders (folders with everything inside) as one
/// edit: every path must exist, or nothing is removed.
export function removeWorkspaceEntries<T extends TransferManifest>(
  source: T,
  paths: readonly string[],
): T {
  if (!workspaceEntriesDeleteSchema.safeParse({ paths, expectedRevision: 0 }).success)
    throw new WorkspaceTransferError("Select valid files or folders to delete", 400);
  const manifest = structuredClone(source);
  const targets = topLevelWorkspacePaths(paths).map((path) => ({ path, entry: findEntry(manifest, path) }));
  for (const { path, entry } of targets) {
    detach(manifest, path);
    subtractTotals(manifest, entry);
  }
  return manifest;
}

/// Moves several files and folders, names kept, into the folder `parent`
/// ("" for the workspace root) as one edit. Entries inside another selected
/// folder go with it; an entry already in `parent` stays. Nothing moves when
/// any path is missing, a folder would go into itself or a folder inside it,
/// or a name would collide in `parent`.
export function moveWorkspaceEntries<T extends TransferManifest>(
  source: T,
  paths: readonly string[],
  parent: string,
): T {
  if (!workspaceEntriesMoveSchema.safeParse({ paths, parent, expectedRevision: 0 }).success)
    throw new WorkspaceTransferError("Enter valid source paths and destination folder", 400);
  const manifest = structuredClone(source);
  const destination = findEntry(manifest, parent);
  if (destination.kind !== "directory")
    throw new WorkspaceTransferError("The destination must be a folder.", 409);
  const moving: Array<{ path: string; name: string; entry: TransferEntry }> = [];
  const names = new Set<string>();
  for (const path of topLevelWorkspacePaths(paths)) {
    const entry = findEntry(manifest, path);
    if (parent === path || parent.startsWith(`${path}/`))
      throw new WorkspaceTransferError(
        `“${path}” cannot be moved into itself or a folder inside it.`,
        409,
      );
    if (workspaceParentPath(path) === parent) continue;
    const name = path.split("/").at(-1)!;
    if (own(destination.entries, name) || names.has(name))
      throw new WorkspaceTransferError(
        `A file or folder named “${name}” already exists in ${parent ? `“${parent}”` : "the workspace root"}.`,
        409,
      );
    names.add(name);
    moving.push({ path, name, entry });
  }
  // No moving entry holds another or the destination, so each path still
  // leads to its entry while the others move.
  for (const { path, name, entry } of moving) {
    detach(manifest, path);
    assign(destination.entries, name, entry);
  }
  return manifest;
}

/// Takes the entry at an existing path out of its folder.
function detach(manifest: TransferManifest, path: string) {
  const parts = path.split("/");
  const name = parts.pop()!;
  let parent = manifest.root.entries;
  for (const part of parts)
    parent = (own(parent, part) as TransferDirectory).entries;
  delete parent[name];
}

function subtractTotals(manifest: TransferManifest, entry: TransferEntry) {
  if (entry.kind === "directory")
    for (const child of Object.values(entry.entries)) subtractTotals(manifest, child);
  else {
    manifest.totals.files--;
    manifest.totals.bytes -= entry.size_bytes;
  }
}

// Validate every collision before storing blobs; the caller publishes the copy
// with a single revision-guarded head update after all blob uploads succeed.
export function prepareWorkspaceUpload<T extends TransferManifest>(
  source: T,
  upload: WorkspaceUpload,
) {
  const manifest = structuredClone(source);
  const files: Array<{
    input: Extract<WorkspaceUpload["entries"][number], { kind: "file" }>;
    entry: TransferFile;
  }> = [];
  for (const input of upload.entries) {
    const segments = input.path.split("/");
    const name = segments.pop()!;
    let entries = manifest.root.entries;
    for (const segment of segments) {
      let parent = own(entries, segment);
      if (!parent) {
        parent = { kind: "directory", entries: {} };
        assign(entries, segment, parent);
      }
      if (parent.kind !== "directory")
        throw new WorkspaceTransferError(
          `File blocks folder: ${input.path}`,
          409,
        );
      entries = parent.entries;
    }
    const existing = own(entries, name);
    if (input.kind === "directory") {
      if (existing?.kind === "file")
        throw new WorkspaceTransferError(
          `File blocks folder: ${input.path}`,
          409,
        );
      if (!existing) assign(entries, name, { kind: "directory", entries: {} });
    } else {
      if (existing?.kind === "directory")
        throw new WorkspaceTransferError(
          `Folder blocks file: ${input.path}`,
          409,
        );
      if (existing && !upload.replace)
        throw new WorkspaceTransferError(
          `File already exists: ${input.path}. Confirm replacement to upload it.`,
          409,
        );
      const entry: TransferFile = {
        kind: "file",
        blob_ref: "blobRef" in input ? input.blobRef : "",
        size_bytes: "sizeBytes" in input ? input.sizeBytes : base64Size(input.contentBase64),
        ...(input.mediaType ? { media_type: input.mediaType } : {}),
        executable: existing?.executable ?? false,
      };
      assign(entries, name, entry);
      files.push({ input, entry });
    }
  }
  const totals = { files: 0, bytes: 0 };
  const walk = (entries: Record<string, TransferEntry>) => {
    for (const entry of Object.values(entries)) {
      if (entry.kind === "directory") walk(entry.entries);
      else {
        totals.files++;
        totals.bytes += entry.size_bytes;
      }
    }
  };
  walk(manifest.root.entries);
  manifest.totals = totals;
  return { manifest, files };
}

function findEntry(manifest: TransferManifest, path: string): TransferEntry {
  if (!path) return { kind: "directory", entries: manifest.root.entries };
  if (!validWorkspaceTransferPath(path))
    throw new WorkspaceTransferError("Invalid relative path", 400);
  let entry: TransferEntry = {
    kind: "directory",
    entries: manifest.root.entries,
  };
  for (const part of path.split("/")) {
    const next: TransferEntry | undefined =
      entry.kind === "directory" ? own(entry.entries, part) : undefined;
    if (!next)
      throw new WorkspaceTransferError("File or folder not found", 404);
    entry = next;
  }
  return entry;
}

export async function workspaceDownload(
  manifest: TransferManifest,
  path: string,
  workspaceName: string,
  openBlob: (ref: string, range?: string) => Promise<Response>,
  range?: string,
  signal?: AbortSignal,
  headersOnly = false,
): Promise<Response> {
  const entry = findEntry(manifest, path);
  const name = path ? path.split("/").at(-1)! : workspaceName;
  const filename = entry.kind === "file" ? name : `${name}.zip`;
  const headers = {
    "content-type":
      entry.kind === "file" ? "application/octet-stream" : "application/zip",
    "content-disposition": `attachment; filename*=UTF-8''${encodeURIComponent(filename).replace(/['()*]/g, (c) => `%${c.charCodeAt(0).toString(16)}`)}`,
    "cache-control": "private, no-store",
    "x-content-type-options": "nosniff",
  };
  if (headersOnly) return new Response(null, { headers });
  if (entry.kind === "file") {
    const response = await openBlob(entry.blob_ref, range);
    const resultHeaders = new Headers(headers);
    for (const key of ["content-length", "content-range", "accept-ranges"]) {
      const value = response.headers.get(key);
      if (value !== null) resultHeaders.set(key, value);
    }
    return new Response(response.body, { headers: resultHeaders, status: response.status });
  }

  const entries: Array<{ path: string; entry: TransferEntry }> = [];
  const collect = (entry: TransferEntry, path: string) => {
    if (!validWorkspaceTransferPath(path))
      throw new WorkspaceTransferError(
        `Cannot archive unsafe path: ${path}`,
        400,
      );
    entries.push({
      path: entry.kind === "directory" ? `${path}/` : path,
      entry,
    });
    if (entry.kind === "directory")
      for (const [name, child] of Object.entries(entry.entries))
        collect(child, `${path}/${name}`);
  };
  collect(entry, name);

  const { ZipWriter } = await import("@zip.js/zip.js");
  const pipe = new TransformStream<Uint8Array, Uint8Array>();
  const writer = new ZipWriter(pipe.writable, { useWebWorkers: false, bufferedWrite: false });
  async function writeArchive() {
    for (const { path, entry } of entries) {
      signal?.throwIfAborted();
      const directory = entry.kind === "directory";
      const response = directory ? undefined : await openBlob(entry.blob_ref);
      if (response && (!response.ok || !response.body)) throw new Error("Cannot read archive entry");
      await writer.add(path, response?.body ?? undefined, {
        directory, msDosCompatible: false,
        unixMode: directory ? 0o40755 : entry.executable ? 0o100755 : 0o100644,
        signal, zip64: !directory && entry.size_bytes >= 0xffffffff ? true : undefined,
      });
    }
    await writer.close();
  }
  void writeArchive().catch(error => pipe.writable.abort(error).catch(() => {}));
  return new Response(pipe.readable, { headers });
}
