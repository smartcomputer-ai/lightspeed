import { expect, it } from "vitest";
import { LightspeedApiError, type LightspeedClient } from "@lightspeed-ai/sdk";
import { manifestTotals, templateBlobRef, type TemplateManifestEntry, type TemplateWorkspace } from "@lightspeed-ai/platform-shared";
import { declaredFiles, deleteWorkspace, inlineFiles, MAX_HEAD_MOVE_ATTEMPTS, snapshotProblems, writeWorkspace } from "./template-workspaces.js";
import { emptyManifest, setFile, type VfsManifest } from "./vfs.js";

/// A runtime with one universe's workspaces, snapshots and blobs. `interfere`
/// runs before each head move and may move the head itself.
function fakeRuntime(options: { interfere?: (workspace: { revision: number; head: string }) => void } = {}) {
  const blobs = new Set<string>();
  const snapshots = new Map<string, VfsManifest>([["empty", emptyManifest()]]);
  const workspaces = new Map<string, { revision: number; head: string; displayName: string | null }>();
  const calls: string[] = [];
  const conflict = (detail: string) => new LightspeedApiError({ status: 409, kind: "conflict", detail, title: detail, type: "about:blank" } as never);
  const notFound = () => new LightspeedApiError({ status: 404, kind: "notFound", detail: "workspace not found", title: "not found", type: "about:blank" } as never);
  let commits = 0;
  const client = {
    async call(operation: string, params: Record<string, any>) {
      calls.push(operation);
      switch (operation) {
        case "vfs/workspaces/read": {
          const workspace = workspaces.get(params.workspaceId);
          if (!workspace) throw notFound();
          return { workspace: { workspaceId: params.workspaceId, revision: workspace.revision, headSnapshotRef: workspace.head, displayName: workspace.displayName } };
        }
        case "vfs/workspaces/create": {
          if (workspaces.has(params.workspaceId)) throw conflict("workspace already exists");
          workspaces.set(params.workspaceId, { revision: 1, head: params.snapshotRef ?? "empty", displayName: params.displayName });
          return { workspace: { workspaceId: params.workspaceId, revision: 1, headSnapshotRef: params.snapshotRef ?? "empty" } };
        }
        case "vfs/workspaces/delete": {
          if (!workspaces.delete(params.workspaceId)) throw notFound();
          return { workspace: { workspaceId: params.workspaceId } };
        }
        case "vfs/snapshots/read": {
          if (!snapshots.has(params.snapshotRef)) throw new LightspeedApiError({ status: 404, kind: "notFound", detail: "snapshot not found", title: "not found", type: "about:blank" } as never);
          return { manifest: structuredClone(snapshots.get(params.snapshotRef)) };
        }
        case "vfs/snapshots/commit": {
          const manifest = params.manifest as VfsManifest;
          expect(manifest.totals).toEqual(manifestTotals(manifest.root.entries));
          const missing = files(manifest).find(file => !blobs.has(file.blob_ref));
          if (missing) throw new LightspeedApiError({ status: 400, kind: "invalidRequest", detail: `missing blob ${missing.blob_ref}`, title: "missing", type: "about:blank" } as never);
          const snapshotRef = `snapshot-${++commits}`;
          snapshots.set(snapshotRef, structuredClone(manifest));
          return { snapshotRef };
        }
        case "vfs/workspaces/update": {
          const workspace = workspaces.get(params.workspaceId)!;
          options.interfere?.(workspace);
          if (workspace.revision !== params.expectedRevision) throw conflict("revision conflict");
          workspace.revision += 1; workspace.head = params.snapshotRef; workspace.displayName = params.displayName ?? workspace.displayName;
          return { workspace: { workspaceId: params.workspaceId, revision: workspace.revision, headSnapshotRef: workspace.head } };
        }
        case "blobs/has": return { blobs: params.blobRefs.map((blobRef: string) => ({ blobRef, exists: blobs.has(blobRef) })) };
        case "blobs/put": return { blobs: params.blobs.map(({ bytesBase64 }: { bytesBase64: string }) => {
          const blobRef = templateBlobRef(Buffer.from(bytesBase64, "base64"));
          blobs.add(blobRef);
          return { blobRef, bytes: Buffer.from(bytesBase64, "base64").length };
        }) };
        default: throw new Error(`unexpected call ${operation}`);
      }
    },
  } as unknown as LightspeedClient;
  const head = (workspaceId: string) => snapshots.get(workspaces.get(workspaceId)!.head)!;
  return { client, blobs, snapshots, workspaces, calls, head };
}

function files(manifest: VfsManifest): Array<{ blob_ref: string }> {
  const found: Array<{ blob_ref: string }> = [];
  const walk = (entries: Record<string, TemplateManifestEntry>) => {
    for (const entry of Object.values(entries)) {
      if (entry.kind === "file") found.push(entry);
      else walk(entry.entries);
    }
  };
  walk(manifest.root.entries);
  return found;
}

/// The entry at a path of a manifest, or null.
function subtreeAt(manifest: VfsManifest, path: string): TemplateManifestEntry | null {
  let entry: TemplateManifestEntry = { kind: "directory", entries: manifest.root.entries as Record<string, TemplateManifestEntry> };
  for (const segment of path.split("/")) {
    if (entry.kind !== "directory" || !Object.hasOwn(entry.entries, segment)) return null;
    entry = entry.entries[segment]!;
  }
  return entry;
}

const call = () => ({});
/// Write a workspace whose files are given inline.
const write = (client: LightspeedClient, declaration: TemplateWorkspace, options?: { onlyIfAbsent?: boolean }) => writeWorkspace(client, declaration, inlineFiles(declaration.files), call, options);
const skill = { path: ".agents/skills/review", directory: [{ path: "SKILL.md", content: "Review carefully." }, { path: "scripts/run.sh", content: "#!/bin/sh\n", executable: true }] };
const managed: TemplateWorkspace = { workspaceId: "skills", displayName: "Skills", contents: "managed", files: [skill, { path: "README.md", content: "Hello" }] };

it("creates a managed workspace with its files as one snapshot, uploading each blob once", async () => {
  const runtime = fakeRuntime();
  expect(await write(runtime.client, managed)).toEqual({ result: "created", revision: 1 });
  expect(runtime.workspaces.get("skills")).toMatchObject({ displayName: "Skills", revision: 1 });
  const head = runtime.head("skills");
  expect(subtreeAt(head, ".agents/skills/review/scripts/run.sh")).toMatchObject({ kind: "file", executable: true });
  expect(subtreeAt(head, "README.md")).toMatchObject({ kind: "file" });
  expect(runtime.calls).toEqual(["vfs/workspaces/read", "blobs/has", "blobs/put", "vfs/snapshots/commit", "vfs/workspaces/create"]);

  // Equal again: nothing is uploaded, committed or moved.
  runtime.calls.length = 0;
  expect(await write(runtime.client, managed)).toEqual({ result: "unchanged", revision: 1 });
  expect(runtime.calls).toEqual(["vfs/workspaces/read", "vfs/snapshots/read"]);
});

it("replaces a managed workspace's head when it differs, files added elsewhere included, and renames it", async () => {
  const runtime = fakeRuntime();
  await write(runtime.client, managed);
  // Someone's notes, written around the lock.
  const edited = structuredClone(runtime.head("skills"));
  const notes = new TextEncoder().encode("mine");
  runtime.blobs.add(templateBlobRef(notes));
  setFile(edited, "notes.md", { kind: "file", blob_ref: templateBlobRef(notes), size_bytes: notes.length, executable: false });
  runtime.snapshots.set("edited", edited);
  Object.assign(runtime.workspaces.get("skills")!, { head: "edited", revision: 2 });

  const renamed = { ...managed, displayName: "Team skills", files: [skill] };
  expect(await write(runtime.client, renamed)).toEqual({ result: "written", revision: 3 });
  const head = runtime.head("skills");
  expect(subtreeAt(head, "notes.md")).toBeNull();
  expect(subtreeAt(head, "README.md")).toBeNull();
  expect(subtreeAt(head, ".agents/skills/review/SKILL.md")).not.toBeNull();
  expect(runtime.workspaces.get("skills")!.displayName).toBe("Team skills");
  // Every blob was there already.
  expect(runtime.calls.filter(operation => operation === "blobs/put")).toHaveLength(1);

  // An empty file list is an empty workspace.
  expect(await write(runtime.client, { ...renamed, files: [] })).toMatchObject({ result: "written" });
  expect(runtime.head("skills").root.entries).toEqual({});
});

it("creates an open workspace with its seed files, or empty, and never moves an existing one's head", async () => {
  const runtime = fakeRuntime();
  const notes: TemplateWorkspace = { workspaceId: "notes", displayName: "Notes", files: [{ path: "README.md", content: "Notes." }] };
  expect(await write(runtime.client, notes)).toEqual({ result: "created", revision: 1 });
  expect(subtreeAt(runtime.head("notes"), "README.md")).not.toBeNull();
  expect(await write(runtime.client, { workspaceId: "scratch" })).toEqual({ result: "created", revision: 1 });
  expect(runtime.workspaces.get("scratch")).toMatchObject({ head: "empty", displayName: null });

  runtime.calls.length = 0;
  const changed = { ...notes, contents: "open" as const, files: [{ path: "OTHER.md", content: "Other." }] };
  expect(await write(runtime.client, changed)).toEqual({ result: "unchanged", revision: 1 });
  expect(runtime.calls).toEqual(["vfs/workspaces/read"]);
  // Only a declared name is set; the head stays.
  expect(await write(runtime.client, { ...changed, displayName: "Team notes" })).toEqual({ result: "written", revision: 2 });
  expect(subtreeAt(runtime.head("notes"), "README.md")).not.toBeNull();
  expect(subtreeAt(runtime.head("notes"), "OTHER.md")).toBeNull();
  expect(runtime.workspaces.get("notes")!.displayName).toBe("Team notes");
});

it("leaves a workspace that exists alone when only a missing one is wanted", async () => {
  const runtime = fakeRuntime();
  await write(runtime.client, { workspaceId: "skills" });
  expect(await write(runtime.client, managed, { onlyIfAbsent: true })).toEqual({ result: "taken", revision: null });
  expect(runtime.head("skills").root.entries).toEqual({});
});

it("reads the head again when it moved meanwhile, commits once, and gives up after a few tries", async () => {
  let moves = 1;
  const runtime = fakeRuntime({ interfere: workspace => { if (moves-- > 0) workspace.revision += 1; } });
  await write(runtime.client, { workspaceId: "skills" });
  expect(await write(runtime.client, { ...managed, files: [{ path: "a.md", content: "a" }] })).toMatchObject({ result: "written" });
  expect(runtime.calls.filter(operation => operation === "vfs/workspaces/update")).toHaveLength(2);
  // Blobs are uploaded, and the snapshot committed, once, not on every try.
  expect(runtime.calls.filter(operation => operation === "blobs/put")).toHaveLength(1);
  expect(runtime.calls.filter(operation => operation === "vfs/snapshots/commit")).toHaveLength(1);

  moves = MAX_HEAD_MOVE_ATTEMPTS;
  await expect(write(runtime.client, { ...managed, files: [{ path: "b.md", content: "b" }] })).rejects.toMatchObject({ kind: "conflict" });
});

it("deletes a workspace, and counts a missing one as deleted", async () => {
  const runtime = fakeRuntime();
  await write(runtime.client, managed);
  await deleteWorkspace(runtime.client, "skills", call);
  expect(runtime.workspaces.has("skills")).toBe(false);
  await deleteWorkspace(runtime.client, "skills", call);
});

/// A snapshot of `files` committed in `runtime`, with its blobs.
async function committed(runtime: ReturnType<typeof fakeRuntime>, files: TemplateWorkspace["files"]): Promise<string> {
  return inlineFiles(files).commit(runtime.client, call);
}

it("uses a universe document's snapshot as it is, without uploading or committing", async () => {
  const runtime = fakeRuntime();
  const snapshotRef = await committed(runtime, managed.files);
  runtime.calls.length = 0;
  const declaration: TemplateWorkspace = { workspaceId: "skills", contents: "managed", snapshotRef };
  const files = await declaredFiles([declaration], async () => ({ client: runtime.client, universeId: "u", sameUniverse: true }), call);
  expect(await writeWorkspace(runtime.client, declaration, files.get("skills")!, call)).toEqual({ result: "created", revision: 1 });
  expect(runtime.workspaces.get("skills")!.head).toBe(snapshotRef);
  expect(runtime.calls).toEqual(["vfs/snapshots/read", "vfs/workspaces/read", "vfs/workspaces/create"]);
  // Equal to the head: unchanged.
  expect(await writeWorkspace(runtime.client, declaration, files.get("skills")!, call)).toMatchObject({ result: "unchanged" });
});

it("copies a template's snapshot from the store into the universe and commits it there", async () => {
  const store = fakeRuntime(), target = fakeRuntime();
  const snapshotRef = await committed(store, managed.files);
  // Blobs the target holds are not copied: here, all of them.
  for (const blob of store.blobs) target.blobs.add(blob);
  const declaration: TemplateWorkspace = { workspaceId: "skills", contents: "managed", snapshotRef };
  const files = await declaredFiles([declaration], async () => ({ client: store.client, universeId: "store", sameUniverse: false }), call);
  expect(await writeWorkspace(target.client, declaration, files.get("skills")!, call)).toEqual({ result: "created", revision: 1 });
  expect(target.calls).toEqual(["vfs/workspaces/read", "blobs/has", "vfs/snapshots/commit", "vfs/workspaces/create"]);
  expect(subtreeAt(target.head("skills"), ".agents/skills/review/SKILL.md")).not.toBeNull();
  expect(store.calls.filter(operation => operation.startsWith("vfs/workspaces"))).toEqual([]);
});

it("asks for the store only when a workspace names a snapshot, and fails an entry whose snapshot is gone", async () => {
  const runtime = fakeRuntime();
  let asked = 0;
  const source = async () => { asked++; return { client: runtime.client, universeId: "gone", sameUniverse: false }; };
  await declaredFiles([managed, { workspaceId: "scratch" }], source, call);
  expect(asked).toBe(0);

  const missing: TemplateWorkspace = { workspaceId: "skills", contents: "managed", snapshotRef: `sha256:${"0".repeat(64)}` };
  const files = await declaredFiles([missing], source, call);
  expect(files.get("skills")!.manifest).toBeNull();
  await expect(writeWorkspace(runtime.client, missing, files.get("skills")!, call)).rejects.toMatchObject({ kind: "invalidRequest" });
});

it("refuses a put whose snapshot is not stored or too large, and lets a dry run through", async () => {
  const runtime = fakeRuntime();
  const snapshotRef = await committed(runtime, managed.files);
  const source = async () => ({ client: runtime.client, universeId: "limits", sameUniverse: false });
  const missing: TemplateWorkspace = { workspaceId: "other", snapshotRef: `sha256:${"1".repeat(64)}` };
  const stored: TemplateWorkspace = { workspaceId: "skills", snapshotRef };
  expect(await snapshotProblems([stored], source, "the template store", { dryRun: false, limits: { bytes: 1_000, files: 10 } }, call)).toEqual([]);
  expect(await snapshotProblems([stored, missing], source, "the template store", { dryRun: true }, call)).toEqual([]);
  expect(await snapshotProblems([stored, missing], source, "the template store", { dryRun: false }, call)).toEqual([
    expect.stringContaining("not in the template store"),
  ]);
  expect(await snapshotProblems([stored], source, "the template store", { dryRun: false, limits: { bytes: 5, files: 1 } }, call)).toEqual([
    expect.stringContaining("bytes"), expect.stringContaining("files"),
  ]);
});
