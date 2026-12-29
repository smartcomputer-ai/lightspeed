import { createHash } from "node:crypto";
import { basename } from "node:path";
import { CliError } from "../output.js";

const SCHEMA_VERSION = "lightspeed.vfs.snapshot.v1";

export interface FileEntry { kind: "file"; blob_ref: string; size_bytes: number; media_type?: string | null; executable: boolean }
export interface DirectoryEntry { kind: "directory"; entries: Entries }
export type Entry = FileEntry | DirectoryEntry;
export type Entries = Record<string, Entry>;

/** What a snapshot holds, as the API sends and takes it. */
export interface Manifest {
  schema_version: string;
  root: { entries: Entries };
  totals: { files: number; bytes: number };
}

export function refOf(content: string | Uint8Array): string {
  return `sha256:${createHash("sha256").update(content).digest("hex")}`;
}

/** The runtime sorts names by their UTF-8 bytes. JavaScript compares UTF-16 units, which differ outside the basic plane. */
export function byteOrder(left: string, right: string): number {
  return Buffer.compare(Buffer.from(left), Buffer.from(right));
}

/**
 * The reference that the runtime gives a snapshot. It stores one list per folder, which names the folders in it by the
 * hash of their lists, and a snapshot has the hash of the top one.
 */
export function snapshotRefOf(entries: Entries): string {
  return listOf(entries).ref;
}

function listOf(entries: Entries): { ref: string; files: number; bytes: number } {
  let files = 0;
  let bytes = 0;
  // Written by hand, because an object's own key order puts names like `10` first.
  const listed = Object.keys(entries).sort(byteOrder).map(name => {
    const entry = entries[name]!;
    if (entry.kind === "directory") {
      const folder = listOf(entry.entries);
      files += folder.files;
      bytes += folder.bytes;
      return `${JSON.stringify(name)}:${JSON.stringify({ folder })}`;
    }
    const { blob_ref: ref, size_bytes: size, media_type, executable } = entry;
    files += 1;
    bytes += size;
    return `${JSON.stringify(name)}:${JSON.stringify({ file: { ref, size, media_type: media_type ?? undefined, executable: executable || undefined } })}`;
  });
  return { ref: refOf(`{"schema_version":"lightspeed.vfs.folder.v1","entries":{${listed.join(",")}}}`), files, bytes };
}

/** Everything below the root, a directory before its contents. */
export function* walk(entries: Entries, parent = ""): Generator<[path: string, entry: Entry]> {
  for (const name of Object.keys(entries).sort(byteOrder)) {
    const entry = entries[name]!;
    yield [`${parent}/${name}`, entry];
    if (entry.kind === "directory") yield* walk(entry.entries, `${parent}/${name}`);
  }
}

/** Put files and empty directories into one tree. Directories above them need not be listed. */
export function buildTree(files: readonly { path: string; entry: FileEntry }[], directories: readonly string[]): Entries {
  const root = newEntries();
  const directory = (parts: readonly string[], path: string) => parts.reduce((entries, name) => {
    const existing = entries[name] ??= { kind: "directory", entries: newEntries() };
    if (existing.kind === "file") throw new CliError(`${path} needs a directory where the workspace already has a file.`);
    return existing.entries;
  }, root);
  for (const path of directories) directory(pathParts(path), path);
  for (const { path, entry } of files) {
    const parts = pathParts(path);
    const parent = directory(parts.slice(0, -1), path);
    const name = parts.at(-1);
    if (name === undefined) throw new CliError("A file cannot take the place of the workspace's root.");
    if (parent[name]) throw new CliError(`The workspace would have ${path} twice.`);
    parent[name] = entry;
  }
  return root;
}

export function manifestOf(root: Entries): Manifest {
  return { schema_version: SCHEMA_VERSION, root: { entries: root }, totals: totalsOf(root) };
}

/** Without a prototype, so that a file may have a name like `__proto__`. */
function newEntries(): Entries {
  return Object.create(null) as Entries;
}

function totalsOf(root: Entries): Manifest["totals"] {
  const totals = { files: 0, bytes: 0 };
  for (const [, entry] of walk(root)) if (entry.kind === "file") { totals.files += 1; totals.bytes += entry.size_bytes; }
  return totals;
}

/** The names on a workspace path. The slash at its start is optional. */
export function pathParts(path: string): string[] {
  if (path === "/") return [];
  const parts = path.replace(/^\//, "").split("/");
  // A lone surrogate has no UTF-8 form.
  if (Buffer.from(path).toString() !== path || parts.some(name => !isName(name))) throw new CliError(`${JSON.stringify(path)} is not a path that a workspace can have.`);
  return parts;
}

function isName(name: string): boolean {
  return name !== "" && name !== "." && name !== ".." && !/[/\0]/.test(name);
}

/** Check a manifest from a server before its names become local paths. */
export function readManifest(value: unknown): Manifest {
  const manifest = value as Manifest;
  const refuse = (problem: string): never => { throw new CliError(`The server sent a snapshot that cannot be used: ${problem}.`); };
  if (manifest?.schema_version !== SCHEMA_VERSION) refuse(`its format is ${JSON.stringify(manifest?.schema_version)}, not ${SCHEMA_VERSION}`);
  const check = (entries: unknown) => {
    if (!isRecord(entries)) return refuse("a directory has no entries");
    for (const [name, entry] of Object.entries(entries)) {
      // On Windows a name can hold a drive or a backslash, which would lead out of the directory.
      if (!isName(name) || basename(name) !== name) refuse(`${JSON.stringify(name)} is not a file name`);
      if (!isRecord(entry)) refuse(`${JSON.stringify(name)} is neither a file nor a directory`);
      else if (entry.kind === "directory") check(entry.entries ?? {});
      else if (entry.kind !== "file" || !/^sha256:[0-9a-f]{64}$/.test(String(entry.blob_ref)) || !Number.isSafeInteger(entry.size_bytes) || Number(entry.size_bytes) < 0 || typeof entry.executable !== "boolean") {
        refuse(`${JSON.stringify(name)} is not described correctly`);
      }
    }
  };
  check(manifest.root?.entries ?? {});
  const root = { entries: manifest.root?.entries ?? {} };
  const totals = totalsOf(root.entries);
  if (totals.files !== manifest.totals?.files || totals.bytes !== manifest.totals.bytes) refuse("its totals do not match its files");
  return { ...manifest, root };
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}
