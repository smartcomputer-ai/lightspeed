import { LightspeedApiError, type CallOptions, type LightspeedClient } from "@lightspeed-ai/sdk";
import {
  manifestsEqual, workspaceLeaves, workspaceManifest, type TemplateFile, type TemplateLeafFile, type TemplateManifest, type TemplateManifestEntry, type TemplateWorkspace,
} from "@lightspeed-ai/platform-shared";
import { copyBlobs, type BlobToCopy } from "./blob-copy.js";
import { workspaceContents } from "./template-plan.js";
import { asManifest, type VfsManifest } from "./vfs.js";

/// The workspaces a template or universe document declares, as the Platform
/// writes them into a universe. A workspace is owned whole. A managed one's
/// files are its whole content: its head is replaced by a snapshot of them
/// whenever it differs, retried when the head moved meanwhile, and the
/// earlier head stays restorable. An open one is created with its seed files
/// and its head is never moved afterwards. Either gets the declared name.
///
/// The files are given inline, or as a committed snapshot: in the universe
/// itself for a universe document, which the CLI loads straight into it, or
/// in the template store for a template, whose blobs an apply copies into
/// each universe it installs to.

/// How often a head move is tried before the apply gives up for now.
export const MAX_HEAD_MOVE_ATTEMPTS = 5;
/// The most decoded bytes one `blobs/put` carries.
const BLOB_BATCH_BYTES = 8 * 1024 * 1024;

/// Fresh options (a time limit, a stop signal) for each runtime call.
export type CallOptionsOf = () => CallOptions;

/// What writing a workspace did. `created`: it was created with its files.
/// `written`: its head was replaced or its name set. `unchanged`: it already
/// was as declared. `taken`: it was to be created only if missing, and one
/// is there. `revision` is the workspace's revision afterwards.
export interface WorkspaceWrite {
  result: "created" | "written" | "unchanged" | "taken";
  revision: number | null;
}

function isNotFound(error: unknown): boolean {
  return error instanceof LightspeedApiError && error.kind === "notFound";
}

function isConflict(error: unknown): boolean {
  return error instanceof LightspeedApiError && error.kind === "conflict";
}

/// Where a declared workspace's files come from, and the snapshot they make.
export interface WorkspaceFiles {
  /// The whole manifest the files make, or null when it cannot be read: a
  /// snapshot the CLI has not uploaded yet, which a dry run allows.
  manifest: TemplateManifest | null;
  /// Whether the declaration has no files: such a workspace is created
  /// without a snapshot.
  empty: boolean;
  /// Put the files into `target` as a committed snapshot; returns its ref.
  commit(target: LightspeedClient, call: CallOptionsOf): Promise<string>;
}

/// The refusal of an entry whose snapshot is gone from where it is kept: the
/// entry fails, and the rest of the apply goes on.
export function missingSnapshot(snapshotRef: string): LightspeedApiError {
  const detail = `The workspace's files, snapshot ${snapshotRef}, are not stored; upload them and put the document again.`;
  return new LightspeedApiError({ status: 400, kind: "invalidRequest", detail, title: detail, type: "about:blank" } as never);
}

/// Files given inline: uploaded to the target and committed there.
export function inlineFiles(files: readonly TemplateFile[] | undefined): WorkspaceFiles {
  const manifest = workspaceManifest(files);
  return {
    manifest, empty: !files?.length,
    async commit(target, call) {
      await uploadBlobs(target, workspaceLeaves(files), call);
      return (await target.call("vfs/snapshots/commit", { manifest }, call())).snapshotRef;
    },
  };
}

/// Files kept as a committed snapshot in `source`, whose manifest is
/// `manifest` (null: not found). In the target universe itself the snapshot
/// is used as it is. Elsewhere, in the template store, the blobs the target
/// lacks are copied into it, streamed, and the manifest committed there.
export function snapshotFiles(source: LightspeedClient, snapshotRef: string, manifest: TemplateManifest | null, options: { sameUniverse: boolean }): WorkspaceFiles {
  return {
    manifest, empty: false,
    async commit(target, call) {
      if (!manifest) throw missingSnapshot(snapshotRef);
      if (options.sameUniverse) return snapshotRef;
      await copyBlobs(source, target, manifestBlobs(manifest), call);
      return (await target.call("vfs/snapshots/commit", { manifest: manifest as VfsManifest }, call())).snapshotRef;
    },
  };
}

/// Every file blob a manifest names, with its size.
export function manifestBlobs(manifest: TemplateManifest): BlobToCopy[] {
  const blobs: BlobToCopy[] = [];
  const walk = (entries: Record<string, TemplateManifestEntry>) => {
    for (const entry of Object.values(entries)) {
      if (entry.kind === "file") blobs.push({ blobRef: entry.blob_ref, sizeBytes: entry.size_bytes });
      else walk(entry.entries);
    }
  };
  walk(manifest.root.entries);
  return blobs;
}

/// Where a document's snapshots are kept: the universe it applies to, for a
/// universe document, or the template store.
export interface SnapshotSource {
  client: LightspeedClient;
  /// The runtime universe the snapshots are in, which keys the cache.
  universeId: string;
  /// Whether it is the universe the files are written into.
  sameUniverse: boolean;
}

/// Manifests already read, by universe and snapshot ref. A snapshot never
/// changes, so a manifest read once stays right; one not found is not kept,
/// since it may be uploaded next.
const manifests = new Map<string, VfsManifest>();
const CACHED_MANIFESTS = 256;

/// A committed snapshot's manifest, or null when the universe has none
/// under that ref.
export async function readSnapshotManifest(source: Pick<SnapshotSource, "client" | "universeId">, snapshotRef: string, call: CallOptionsOf): Promise<VfsManifest | null> {
  const key = `${source.universeId}/${snapshotRef}`;
  const cached = manifests.get(key);
  if (cached) return structuredClone(cached);
  let read;
  try { read = await source.client.call("vfs/snapshots/read", { snapshotRef }, call()); }
  catch (error) { if (isNotFound(error)) return null; throw error; }
  const manifest = asManifest(read.manifest);
  if (manifests.size >= CACHED_MANIFESTS) manifests.delete(manifests.keys().next().value!);
  manifests.set(key, manifest);
  return structuredClone(manifest);
}

/// The files of each workspace a document declares, by workspace id. The
/// snapshots are read from the source, which is asked for only when a
/// workspace names one, so that a template without snapshots never creates
/// the template store.
export async function declaredFiles(workspaces: readonly TemplateWorkspace[], source: () => Promise<SnapshotSource>, call: CallOptionsOf): Promise<Map<string, WorkspaceFiles>> {
  const declared = new Map<string, WorkspaceFiles>();
  let resolved: SnapshotSource | undefined;
  for (const workspace of workspaces) {
    if (workspace.snapshotRef === undefined) { declared.set(workspace.workspaceId, inlineFiles(workspace.files)); continue; }
    resolved ??= await source();
    const manifest = await readSnapshotManifest(resolved, workspace.snapshotRef, call);
    declared.set(workspace.workspaceId, snapshotFiles(resolved.client, workspace.snapshotRef, manifest, { sameUniverse: resolved.sameUniverse }));
  }
  return declared;
}

/// Problems with the snapshots the workspaces of a document name, before it
/// is stored: a snapshot that is not where it must be kept, and files beyond
/// `limits` across all of them. A dry run allows a snapshot the CLI has not
/// uploaded yet, and counts only those it finds.
export async function snapshotProblems(workspaces: readonly TemplateWorkspace[], source: () => Promise<SnapshotSource>, where: string, options: { dryRun: boolean; limits?: { bytes: number; files: number } }, call: CallOptionsOf): Promise<string[]> {
  const named = workspaces.filter(workspace => workspace.snapshotRef !== undefined);
  if (!named.length) return [];
  const resolved = await source();
  const problems: string[] = [];
  const totals = { bytes: 0, files: 0 };
  for (const workspace of named) {
    const manifest = await readSnapshotManifest(resolved, workspace.snapshotRef!, call);
    if (!manifest) {
      if (!options.dryRun) problems.push(`The workspace ${workspace.workspaceId} names the snapshot ${workspace.snapshotRef}, which is not in ${where}; upload its files and commit the snapshot first.`);
      continue;
    }
    totals.bytes += manifest.totals.bytes;
    totals.files += manifest.totals.files;
  }
  if (options.limits && totals.bytes > options.limits.bytes) problems.push(`The workspaces hold ${totals.bytes} bytes; at most ${options.limits.bytes} are allowed.`);
  if (options.limits && totals.files > options.limits.files) problems.push(`The workspaces hold ${totals.files} files; at most ${options.limits.files} are allowed.`);
  return problems;
}

/// Bring a declared workspace to its declaration, its files being `files`.
/// A missing one is created from a snapshot of its files (none: empty); with `onlyIfAbsent`, an
/// existing one is left alone and reported `taken`. An existing managed one
/// whose head differs from its files gets the head replaced, pinned to the
/// revision read and retried up to `MAX_HEAD_MOVE_ATTEMPTS` times when it
/// moved meanwhile; an open one keeps its head. Either is renamed when it
/// declares a name it does not have. Blobs are uploaded once, only those the
/// universe lacks, and the snapshot is committed once.
export async function writeWorkspace(client: LightspeedClient, declaration: TemplateWorkspace, files: WorkspaceFiles, call: CallOptionsOf, options: { onlyIfAbsent?: boolean } = {}): Promise<WorkspaceWrite> {
  const managed = workspaceContents(declaration) === "managed";
  let snapshotRef: string | undefined;
  /// The declared files as a snapshot in the universe, committed on first use.
  const snapshot = async () => {
    snapshotRef ??= await files.commit(client, call);
    return snapshotRef;
  };
  for (let attempt = 1; ; attempt++) {
    let workspace;
    try { ({ workspace } = await client.call("vfs/workspaces/read", { workspaceId: declaration.workspaceId }, call())); }
    catch (error) { if (!isNotFound(error)) throw error; }
    if (!workspace) {
      try {
        const created = await client.call("vfs/workspaces/create", {
          workspaceId: declaration.workspaceId, displayName: declaration.displayName ?? null, ...(files.empty ? {} : { snapshotRef: await snapshot() }),
        }, call());
        return { result: "created", revision: created.workspace.revision };
      } catch (error) {
        // Created meanwhile: read again, unless only a missing one is wanted.
        if (!isConflict(error) || attempt >= MAX_HEAD_MOVE_ATTEMPTS) throw error;
        if (options.onlyIfAbsent) return { result: "taken", revision: null };
        continue;
      }
    }
    if (options.onlyIfAbsent) return { result: "taken", revision: null };
    const renamed = typeof declaration.displayName === "string" && declaration.displayName !== (workspace.displayName ?? null);
    let replaced = false;
    if (managed) {
      if (!files.manifest) throw missingSnapshot(declaration.snapshotRef ?? "");
      const head = await client.call("vfs/snapshots/read", { snapshotRef: workspace.headSnapshotRef }, call());
      replaced = !manifestsEqual(asManifest(head.manifest), files.manifest);
    }
    if (!replaced && !renamed) return { result: "unchanged", revision: workspace.revision };
    try {
      const updated = await client.call("vfs/workspaces/update", {
        workspaceId: declaration.workspaceId, expectedRevision: workspace.revision,
        snapshotRef: replaced ? await snapshot() : workspace.headSnapshotRef, ...(renamed ? { displayName: declaration.displayName! } : {}),
      }, call());
      return { result: "written", revision: updated.workspace.revision };
    } catch (error) {
      if (!isConflict(error) || attempt >= MAX_HEAD_MOVE_ATTEMPTS) throw error;
    }
  }
}

/// Delete a workspace. One that is already gone counts as deleted.
export async function deleteWorkspace(client: LightspeedClient, workspaceId: string, call: CallOptionsOf): Promise<void> {
  try { await client.call("vfs/workspaces/delete", { workspaceId }, call()); }
  catch (error) { if (!isNotFound(error)) throw error; }
}

/// Store the blobs among `files` that the universe does not have yet, in
/// batches; each comes back under the ref computed for it.
async function uploadBlobs(client: LightspeedClient, files: readonly TemplateLeafFile[], call: CallOptionsOf): Promise<void> {
  const unique = [...new Map(files.map(file => [file.blobRef, file])).values()];
  if (!unique.length) return;
  const { blobs: present = [] } = await client.call("blobs/has", { blobRefs: unique.map(file => file.blobRef) }, call());
  const have = new Set(present.filter(blob => blob.exists).map(blob => blob.blobRef));
  const missing = unique.filter(file => !have.has(file.blobRef));
  for (let start = 0; start < missing.length;) {
    let end = start, bytes = 0;
    while (end < missing.length && (end === start || bytes + missing[end]!.bytes.length <= BLOB_BATCH_BYTES)) bytes += missing[end++]!.bytes.length;
    const batch = missing.slice(start, end);
    const { blobs: stored = [] } = await client.call("blobs/put", { blobs: batch.map(file => ({ bytesBase64: Buffer.from(file.bytes).toString("base64") })) }, call());
    for (const [index, file] of batch.entries()) {
      if (stored[index]?.blobRef !== file.blobRef) throw new Error(`The runtime stored ${file.path} under ${stored[index]?.blobRef ?? "nothing"}, not ${file.blobRef}.`);
    }
    start = end;
  }
}
