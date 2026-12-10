import type { TemplateDirectoryFile, TemplateFile } from "./platform-api.js";
import { validWorkspaceTransferPath, WorkspaceTransferError } from "./workspace-transfers.js";

/// The files a template or universe document declares in a workspace, and
/// the snapshot manifest they become. Each `files` entry is a file, or a
/// directory and its files, at a path relative to the workspace root; the
/// entries together make the whole manifest. Pure and safe in the browser:
/// blob refs are computed with a small synchronous SHA-256 rather than
/// `node:crypto`, so the Platform, its demo and the web compute the same refs.

/// The longest path a template names, as the file manager allows.
export const MAX_TEMPLATE_PATH_LENGTH = 4096;

/// A manifest file entry in the engine's snapshot shape
/// (`lightspeed.vfs.snapshot.v1`): snake_case fields, tagged by `kind`.
export interface TemplateManifestFile {
  kind: "file";
  blob_ref: string;
  size_bytes: number;
  media_type?: string;
  executable: boolean;
}
export interface TemplateManifestDirectory {
  kind: "directory";
  entries: Record<string, TemplateManifestEntry>;
}
export type TemplateManifestEntry = TemplateManifestFile | TemplateManifestDirectory;
/// The part of a snapshot manifest these helpers read and write. Totals
/// count files only, and the engine checks them exactly on commit.
export interface TemplateManifest {
  root: { entries: Record<string, TemplateManifestEntry> };
  totals: { files: number; bytes: number };
}
/// The snapshot schema a built manifest declares.
export const TEMPLATE_SNAPSHOT_SCHEMA_VERSION = "lightspeed.vfs.snapshot.v1";
/// A whole manifest built from a workspace declaration, ready to commit.
export interface WorkspaceManifest extends TemplateManifest {
  schema_version: string;
}

/// A path in the form a template stores it: relative to the workspace root,
/// with surrounding slashes taken off. Null when what remains is not a valid
/// path: empty, an empty segment, `.` or `..`, a backslash, a control
/// character, or longer than `MAX_TEMPLATE_PATH_LENGTH` characters (code
/// points, as the CLI and JSON Schema count them). A stored path is
/// valid exactly when it equals its normalised form.
export function normaliseTemplatePath(path: string): string | null {
  const trimmed = path.replace(/^\/+|\/+$/g, "");
  return [...trimmed].length <= MAX_TEMPLATE_PATH_LENGTH && validWorkspaceTransferPath(trimmed) && !trimmed.includes("\u007f") ? trimmed : null;
}

/// Whether two normalised paths are the same or one lies inside the other:
/// two entries of one workspace at such paths would collide.
export function pathsOverlap(a: string, b: string): boolean {
  return a === b || b.startsWith(`${a}/`) || a.startsWith(`${b}/`);
}

/// Why text cannot be a file's `content`, for a contract refusal.
export const TEMPLATE_TEXT_NUL_MESSAGE = "Text content holds no NUL character; give such a file as `contentBase64`.";

/// Whether text can be a file's `content`. Templates are stored as JSON in
/// PostgreSQL, whose `jsonb` refuses the NUL character in a string, so text
/// that holds one is given as `contentBase64` instead. NUL is valid UTF-8,
/// so a UTF-16 text file or a NUL-padded data file decodes as text and still
/// has to take that form.
export function templateTextStorable(content: string): boolean {
  return !content.includes("\u0000");
}

/// The decoded size of a base64 string, without decoding it.
export function base64DecodedBytes(value: string): number {
  const padding = value.endsWith("==") ? 2 : value.endsWith("=") ? 1 : 0;
  return Math.floor(value.length / 4) * 3 - padding;
}

/// The decoded bytes a file or a directory entry holds: a directory's files
/// added up.
export function templateFileBytes(file: TemplateFile | TemplateDirectoryFile): number {
  if ("directory" in file) return file.directory.reduce((sum, inner) => sum + templateFileBytes(inner), 0);
  return "content" in file ? new TextEncoder().encode(file.content).length : base64DecodedBytes(file.contentBase64);
}

/// How many files an entry holds: one, or a directory's files.
export function templateFileCount(file: TemplateFile): number {
  return "directory" in file ? file.directory.length : 1;
}

/// A file's decoded content.
export function templateFileContent(file: TemplateDirectoryFile): Uint8Array {
  if ("content" in file) return new TextEncoder().encode(file.content);
  const binary = atob(file.contentBase64);
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index++) bytes[index] = binary.charCodeAt(index);
  return bytes;
}

/// One file an entry writes, at its full path in the workspace, with its
/// decoded content and the blob ref the runtime stores it under.
export interface TemplateLeafFile {
  path: string;
  bytes: Uint8Array;
  blobRef: string;
  executable: boolean;
}

/// Every file an entry writes: the entry itself, or a directory's files
/// under the entry's path, in the order given.
export function templateFileLeaves(file: TemplateFile): TemplateLeafFile[] {
  const leaf = (path: string, inner: TemplateDirectoryFile): TemplateLeafFile => {
    const bytes = templateFileContent(inner);
    return { path, bytes, blobRef: templateBlobRef(bytes), executable: inner.executable ?? false };
  };
  if ("directory" in file) return file.directory.map(inner => leaf(`${file.path}/${inner.path}`, inner));
  return [leaf(file.path, file)];
}

/// The whole manifest a workspace declaration's `files` make: each entry's
/// file or directory at its path, the folders the paths imply, and nothing
/// else. No files make an empty workspace. Executable defaults to false; no
/// media type is set. Throws when the entries collide, which the contract
/// already refuses.
export function workspaceManifest(files: readonly TemplateFile[] | undefined): WorkspaceManifest {
  const root: Record<string, TemplateManifestEntry> = {};
  for (const file of files ?? []) place(root, file.path, file.path, fileTree(file));
  return { schema_version: TEMPLATE_SNAPSHOT_SCHEMA_VERSION, root: { entries: root }, totals: manifestTotals(root) };
}

/// Every file a workspace declaration's `files` write, at full paths, with
/// their bytes and blob refs: what an apply uploads.
export function workspaceLeaves(files: readonly TemplateFile[] | undefined): TemplateLeafFile[] {
  return (files ?? []).flatMap(templateFileLeaves);
}

/// The tree one entry declares: a file, or a directory holding its files and
/// the folders their paths imply.
function fileTree(file: TemplateFile): TemplateManifestEntry {
  if (!("directory" in file)) return manifestFile(file);
  const root: TemplateManifestDirectory = { kind: "directory", entries: {} };
  for (const inner of file.directory) place(root.entries, inner.path, `${file.path}/${inner.path}`, manifestFile(inner));
  return root;
}

/// Put `entry` at `path` under `entries`, creating the folders on the way.
/// `shown` names the path in a refusal.
function place(entries: Record<string, TemplateManifestEntry>, path: string, shown: string, entry: TemplateManifestEntry) {
  const segments = path.split("/");
  const name = segments.pop()!;
  for (const segment of segments) {
    let next = own(entries, segment);
    if (!next) assign(entries, segment, next = { kind: "directory", entries: {} });
    if (next.kind !== "directory") throw new WorkspaceTransferError(`A file blocks a folder: ${shown}`, 400);
    entries = next.entries;
  }
  if (own(entries, name)) throw new WorkspaceTransferError(`Listed twice or both a file and a folder: ${shown}`, 400);
  assign(entries, name, entry);
}

function manifestFile(file: TemplateDirectoryFile): TemplateManifestFile {
  const bytes = templateFileContent(file);
  return { kind: "file", blob_ref: templateBlobRef(bytes), size_bytes: bytes.length, executable: file.executable ?? false };
}

/// Files and their bytes under a set of entries.
export function manifestTotals(entries: Record<string, TemplateManifestEntry>): { files: number; bytes: number } {
  const totals = { files: 0, bytes: 0 };
  const walk = (current: Record<string, TemplateManifestEntry>) => {
    for (const child of Object.values(current)) {
      if (child.kind === "directory") walk(child.entries);
      else {
        totals.files++;
        totals.bytes += child.size_bytes;
      }
    }
  };
  walk(entries);
  return totals;
}

/// Whether two manifests hold the same tree: the same names, and for each
/// file the same blob ref, size and executable bit. Media types are not
/// compared, so a head the runtime gave media types equals the manifest it
/// was built from.
export function manifestsEqual(a: TemplateManifest, b: TemplateManifest): boolean {
  return entriesEqual({ kind: "directory", entries: a.root.entries }, { kind: "directory", entries: b.root.entries });
}

function entriesEqual(a: TemplateManifestEntry | undefined, b: TemplateManifestEntry | undefined): boolean {
  if (!a || !b) return !a && !b;
  if (a.kind === "file" || b.kind === "file") {
    return a.kind === "file" && b.kind === "file" && a.blob_ref === b.blob_ref && a.size_bytes === b.size_bytes && (a.executable ?? false) === (b.executable ?? false);
  }
  const names = Object.keys(a.entries);
  if (names.length !== Object.keys(b.entries).length) return false;
  return names.every(name => Object.hasOwn(b.entries, name) && entriesEqual(a.entries[name], b.entries[name]));
}

function own(entries: Record<string, TemplateManifestEntry>, name: string): TemplateManifestEntry | undefined {
  return Object.hasOwn(entries, name) ? entries[name] : undefined;
}

// Names such as `__proto__` are valid file names; define them as own data
// properties instead of assigning through the prototype chain.
function assign(entries: Record<string, TemplateManifestEntry>, name: string, entry: TemplateManifestEntry) {
  Object.defineProperty(entries, name, { value: entry, enumerable: true, writable: true, configurable: true });
}

/// The runtime's blob ref for some bytes: `sha256:` and the lowercase hex
/// SHA-256 of the raw bytes.
export function templateBlobRef(bytes: Uint8Array): string {
  return `sha256:${sha256Hex(bytes)}`;
}

const ROUND_CONSTANTS = new Uint32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

function rotate(value: number, bits: number): number {
  return (value >>> bits) | (value << (32 - bits));
}

/// SHA-256 (FIPS 180-4) of some bytes, as lowercase hex. Synchronous, for
/// the browser as well as the server; template files are small.
export function sha256Hex(bytes: Uint8Array): string {
  const padded = new Uint8Array((((bytes.length + 8) >> 6) + 1) << 6);
  padded.set(bytes);
  padded[bytes.length] = 0x80;
  const view = new DataView(padded.buffer);
  view.setUint32(padded.length - 8, Math.floor(bytes.length / 0x20000000));
  view.setUint32(padded.length - 4, (bytes.length << 3) >>> 0);
  const hash = new Uint32Array([0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19]);
  const words = new Uint32Array(64);
  for (let offset = 0; offset < padded.length; offset += 64) {
    for (let index = 0; index < 16; index++) words[index] = view.getUint32(offset + index * 4);
    for (let index = 16; index < 64; index++) {
      const before15 = words[index - 15]!, before2 = words[index - 2]!;
      const s0 = rotate(before15, 7) ^ rotate(before15, 18) ^ (before15 >>> 3);
      const s1 = rotate(before2, 17) ^ rotate(before2, 19) ^ (before2 >>> 10);
      words[index] = words[index - 16]! + s0 + words[index - 7]! + s1;
    }
    let a = hash[0]!, b = hash[1]!, c = hash[2]!, d = hash[3]!, e = hash[4]!, f = hash[5]!, g = hash[6]!, h = hash[7]!;
    for (let index = 0; index < 64; index++) {
      const t1 = (h + (rotate(e, 6) ^ rotate(e, 11) ^ rotate(e, 25)) + ((e & f) ^ (~e & g)) + ROUND_CONSTANTS[index]! + words[index]!) >>> 0;
      const t2 = ((rotate(a, 2) ^ rotate(a, 13) ^ rotate(a, 22)) + ((a & b) ^ (a & c) ^ (b & c))) >>> 0;
      h = g; g = f; f = e; e = (d + t1) >>> 0; d = c; c = b; b = a; a = (t1 + t2) >>> 0;
    }
    // A Uint32Array keeps each sum modulo 2^32.
    for (const [index, value] of [a, b, c, d, e, f, g, h].entries()) hash[index] = hash[index]! + value;
  }
  return [...hash].map(word => word.toString(16).padStart(8, "0")).join("");
}
