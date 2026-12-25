import { createHash } from "node:crypto";
import { createReadStream, type Stats } from "node:fs";
import { chmod, copyFile, lstat, mkdir, mkdtemp, open, realpath, rename, rm, stat, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import type { LightspeedClient } from "@lightspeed-ai/sdk";
import { errorText } from "../chat/session.js";
import { CliError } from "../output.js";
import { type FileEntry, readManifest, walk } from "./manifest.js";
import { inParallel, meter, type TransferOptions, withFileErrors } from "./transfer.js";
import { hashFile } from "./upload.js";

export interface DownloadSummary {
  destination: string;
  snapshotRef: string;
  files: number;
  bytes: number;
  directories: number;
  createdDirectories: number;
  writtenFiles: number;
  writtenBytes: number;
  reusedFiles: number;
  reusedBytes: number;
  downloadedBlobs: number;
  downloadedBytes: number;
}

/**
 * Write a snapshot's files into a directory. Files that already have the right content are kept, and other files are
 * left alone. The manifest is not trusted: nothing is written through a symbolic link or outside the directory.
 */
export function downloadSnapshot(client: LightspeedClient, snapshotRef: string, directory: string, options: TransferOptions = {}): Promise<DownloadSummary> {
  return withFileErrors(async () => {
    const snapshot = await client.readSnapshot(snapshotRef);
    if (snapshot.snapshotRef !== snapshotRef) throw new CliError(`The server answered with snapshot ${snapshot.snapshotRef} instead of ${snapshotRef}.`);
    const { root, totals } = readManifest(snapshot.manifest);
    const destination = await prepareDestination(directory);
    await refuseSameNames(destination, [...walk(root.entries)].map(([path]) => path));
    const summary: DownloadSummary = {
      destination, snapshotRef, ...totals, directories: 0, createdDirectories: 0, writtenFiles: 0, writtenBytes: 0,
      reusedFiles: 0, reusedBytes: 0, downloadedBlobs: 0, downloadedBytes: 0,
    };
    /** The files of each content, which is downloaded once and then copied. */
    const contents = new Map<string, [target: string, file: FileEntry][]>();
    for (const [path, entry] of walk(root.entries)) {
      const target = join(destination, path);
      if (entry.kind === "directory") {
        summary.directories += 1;
        if (await ensureDirectory(target)) summary.createdDirectories += 1;
      } else {
        const targets = contents.get(entry.blob_ref);
        if (targets) targets.push([target, entry]);
        else contents.set(entry.blob_ref, [[target, entry]]);
      }
    }
    const advance = meter("Downloading", totals.bytes, options);
    await inParallel([...contents.values()], async (targets, signal) => {
      let written: string | undefined;
      for (const [target, file] of targets) {
        signal.throwIfAborted();
        if (await hasContent(target, file)) {
          await setExecutable(target, file.executable);
          summary.reusedFiles += 1;
          summary.reusedBytes += file.size_bytes;
          advance(file.size_bytes);
          continue;
        }
        // One name for each content, since two paths can be the same file where case does not matter.
        const partial = join(dirname(target), `.lightspeed-partial-${file.blob_ref.slice("sha256:".length, "sha256:".length + 16)}`);
        if (written !== undefined && await copyContent(written, partial, file)) advance(file.size_bytes);
        else {
          const received = await download(client, file, target, partial, signal, advance);
          summary.downloadedBytes += received;
          summary.downloadedBlobs += 1;
        }
        await setExecutable(partial, file.executable);
        await rename(partial, target);
        written = target;
        summary.writtenFiles += 1;
        summary.writtenBytes += file.size_bytes;
      }
    }, 8);
    return summary;
  });
}

async function prepareDestination(directory: string): Promise<string> {
  const stats = await statOf(directory);
  if (!stats) await mkdir(directory, { recursive: true });
  else if (stats.isSymbolicLink()) throw new CliError(`${directory} is a symbolic link. Name the directory that it points to.`);
  else if (!stats.isDirectory()) throw new CliError(`${directory} is not a directory.`);
  return realpath(directory);
}

/** Many Macs and Windows take names such as `Makefile` and `makefile` for the same file, so one would silently replace the other. */
async function refuseSameNames(destination: string, paths: readonly string[]): Promise<void> {
  const seen = new Map<string, string>();
  for (const path of paths) {
    const folded = path.normalize("NFC").toLowerCase();
    const other = seen.get(folded);
    if (other === undefined) { seen.set(folded, path); continue; }
    const [parts, otherParts] = [path.split("/"), other.split("/")];
    const index = parts.findIndex((part, position) => part !== otherParts[position]);
    // The file system decides, so ask it.
    const probe = await mkdtemp(join(destination, ".lightspeed-probe-"));
    try {
      await writeFile(join(probe, parts[index]!), "");
      if (await statOf(join(probe, otherParts[index]!))) throw new CliError(`The snapshot has both ${other} and ${path}, which are the same name on this file system. Download it to one that tells upper and lower case apart.`);
    } finally { await rm(probe, { recursive: true, force: true }); }
  }
}

/** Create a directory unless it is there. Its parent has been checked before it. */
async function ensureDirectory(path: string): Promise<boolean> {
  const stats = await statOf(path);
  if (stats?.isSymbolicLink()) throw new CliError(`${path} is a symbolic link. The download does not write through links.`);
  if (stats && !stats.isDirectory()) throw new CliError(`The snapshot has a directory at ${path}, but a file is there already.`);
  if (!stats) await mkdir(path);
  return !stats;
}

async function hasContent(path: string, { blob_ref, size_bytes }: FileEntry): Promise<boolean> {
  const stats = await statOf(path);
  if (stats?.isSymbolicLink()) throw new CliError(`${path} is a symbolic link. The download does not replace links.`);
  if (stats?.isDirectory()) throw new CliError(`The snapshot has a file at ${path}, but a directory is there already.`);
  return Boolean(stats?.isFile()) && stats!.size === size_bytes && (await hashFile(path))[0] === blob_ref;
}

/** Copy a file that this download wrote, unless something has replaced it since. */
async function copyContent(from: string, to: string, file: FileEntry): Promise<boolean> {
  await rm(to, { force: true });
  await copyFile(from, to);
  if (await hasContent(to, file)) return true;
  await rm(to);
  return false;
}

/** What is at a path, without following a link. */
async function statOf(path: string): Promise<Stats | undefined> {
  try { return await lstat(path); }
  catch (error) { if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined; throw error; }
}

/** Download a blob into a partial file, continuing one that an earlier attempt left. Resolves with the number of bytes received. */
async function download(client: LightspeedClient, { blob_ref, size_bytes }: FileEntry, target: string, partial: string, signal: AbortSignal, advance: (bytes: number) => void): Promise<number> {
  const stats = await statOf(partial);
  if (stats && !stats.isFile()) throw new CliError(`${partial} is in the way of the download. Remove it.`);
  let hash = createHash("sha256");
  let start = stats && stats.size < size_bytes ? stats.size : 0;
  if (start) for await (const chunk of createReadStream(partial, { end: start - 1 }) as AsyncIterable<Buffer>) hash.update(chunk);

  const response = await client.openDownload("blobs/read", { blobRef: blob_ref }, start ? { signal, offset: start } : { signal });
  const offset = response.status === 206 ? Number(/^bytes (\d+)-/.exec(response.headers.get("content-range") ?? "")?.[1]) : 0;
  if (offset !== start) {
    if (offset !== 0) { await response.body?.cancel(); throw new CliError(`The server sent ${blob_ref} from the wrong position.`); }
    // The server ignores ranges and sends everything.
    start = 0;
    hash = createHash("sha256");
  }
  advance(start);
  let received = start;
  const output = await open(partial, start ? "a" : "w");
  try {
    for await (const chunk of (response.body ?? []) as AsyncIterable<Uint8Array>) {
      received += chunk.length;
      if (received > size_bytes) break;
      hash.update(chunk);
      await output.writeFile(chunk);
      advance(chunk.length);
    }
  } catch (error) {
    if (signal.aborted || (error instanceof Error && "syscall" in error && error.syscall === "write")) throw error;
    throw new CliError(`The download of ${target} stopped after ${received} of ${size_bytes} bytes: ${errorText(error)}. Run the command again to continue it.`, { cause: error });
  } finally { await output.close(); }
  if (received !== size_bytes || `sha256:${hash.digest("hex")}` !== blob_ref) {
    await rm(partial, { force: true });
    throw new CliError(`What the server sent for ${target} is not the content that the snapshot names. Run the command again.`);
  }
  return received - start;
}

async function setExecutable(path: string, executable: boolean): Promise<void> {
  const { mode } = await stat(path);
  const wanted = executable ? mode | ((mode & 0o444) >> 2) : mode & ~0o111;
  if (wanted !== mode) await chmod(path, wanted);
}
