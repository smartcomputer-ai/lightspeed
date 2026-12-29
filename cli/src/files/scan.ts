import type { Stats } from "node:fs";
import { lstat, readdir, realpath, stat } from "node:fs/promises";
import { isAbsolute, join, relative, sep } from "node:path";
import { CliError } from "../output.js";
import { withFileErrors } from "./transfer.js";
import type { WorkspaceFile } from "./upload.js";

export interface SnapshotLimits { maxFiles: number; maxTotalBytes: number; maxFileBytes: number; maxDepth: number }

export const SNAPSHOT_LIMITS: SnapshotLimits = { maxFiles: 100_000, maxTotalBytes: 1024 ** 4, maxFileBytes: 1024 ** 4, maxDepth: 64 };

/** Something in a directory that a snapshot cannot hold. */
export interface Skipped { path: string; message: string }

export interface DirectoryScan {
  /** The directory itself, with symbolic links resolved. */
  root: string;
  files: WorkspaceFile[];
  /** Every directory below the root, so that empty ones are kept. */
  directories: string[];
  warnings: Skipped[];
}

/** List a directory for a snapshot. Symbolic links and special files are skipped with a warning. */
export function scanDirectory(directory: string, limits: SnapshotLimits = SNAPSHOT_LIMITS): Promise<DirectoryScan> {
  return withFileErrors(async () => {
    const stats = await lstat(directory);
    if (stats.isSymbolicLink()) throw new CliError(`${directory} is a symbolic link. Name the directory that it points to.`);
    if (!stats.isDirectory()) throw new CliError(`${directory} is not a directory.`);
    return scan(await realpath(directory), limits, false);
  });
}

/**
 * List a directory whose symbolic links are part of its content, as a configuration document may name one. It may
 * itself be a link. A link inside it is read as what it points to, where that lies inside the directory. Everything
 * else that is neither a file nor a directory is refused, so nothing is left out unnoticed and `warnings` stays empty.
 */
export function scanLinkedDirectory(directory: string, limits: SnapshotLimits = SNAPSHOT_LIMITS): Promise<DirectoryScan> {
  return withFileErrors(async () => {
    const root = await realpath(directory);
    if (!(await stat(root)).isDirectory()) throw new CliError(`${directory} is not a directory.`);
    return scan(root, limits, true);
  });
}

async function scan(root: string, limits: SnapshotLimits, followLinks: boolean): Promise<DirectoryScan> {
  const files: WorkspaceFile[] = [];
  const directories: string[] = [];
  const warnings: Skipped[] = [];
  let bytes = 0;

  const addFile = (path: string, file: string, stats: Stats) => {
    bytes += stats.size;
    if (files.length >= limits.maxFiles) throw new CliError(`${root} has more than ${limits.maxFiles} files, which is the limit for one snapshot.`);
    if (stats.size > limits.maxFileBytes) throw new CliError(`${file} has ${stats.size} bytes. The limit for one file is ${limits.maxFileBytes}.`);
    if (bytes > limits.maxTotalBytes) throw new CliError(`${root} has more than ${limits.maxTotalBytes} bytes, which is the limit for one snapshot.`);
    files.push({ path, source: { file }, executable: isExecutable(stats) });
  };

  /** `open` holds the directories being read, so that a link back to one of them does not go on forever. */
  const visit = async (directory: string, parent: string, open: readonly string[]): Promise<void> => {
    const names = await fileNames(directory);
    // Kubernetes mounts a ConfigMap or Secret as links into hidden `..` directories of its own.
    const mounted = followLinks && names.includes("..data") && (await lstat(join(directory, "..data"))).isSymbolicLink();
    for (const name of names) {
      if (mounted && name.startsWith("..")) continue;
      const shown = join(directory, name);
      const path = `${parent}/${name}`;
      let file = shown;
      let stats = await lstat(file);
      if (stats.isSymbolicLink()) {
        if (!followLinks) { warnings.push({ path: shown, message: "skipping symlink" }); continue; }
        file = await resolveInside(root, shown);
        stats = await stat(file);
      }
      if (open.length > limits.maxDepth) throw new CliError(`${shown} is more than ${limits.maxDepth} levels deep, which is the limit for a snapshot.`);
      if (stats.isDirectory()) {
        if (open.includes(file)) throw new CliError(`${shown} links to a directory that contains it.`);
        directories.push(path);
        await visit(file, path, [...open, file]);
      } else if (stats.isFile()) addFile(path, file, stats);
      else if (followLinks) throw new CliError(`${shown} is neither a file nor a directory.`);
      else warnings.push({ path: shown, message: "skipping non-file filesystem entry" });
    }
  };
  await visit(root, "", [root]);
  return { root, files, directories, warnings };
}

async function fileNames(directory: string): Promise<string[]> {
  const decoder = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
  return (await readdir(directory, { encoding: "buffer" })).sort(Buffer.compare).map(name => {
    try { return decoder.decode(name); }
    catch { throw new CliError(`${directory} has a file whose name is not valid UTF-8: ${name.toString()}`); }
  });
}

async function resolveInside(root: string, link: string): Promise<string> {
  let target: string;
  try { target = await realpath(link); }
  catch (error) { throw new CliError(`${link} is a link to nothing that can be read: ${error instanceof Error ? error.message : error}`); }
  const inside = relative(root, target);
  if (inside === ".." || inside.startsWith(`..${sep}`) || isAbsolute(inside)) {
    throw new CliError(`${link} links to ${target}, outside ${root}. Only links that stay inside the directory are followed.`);
  }
  return target;
}

/** Whether anyone may execute the file. Windows has no such mode. */
export function isExecutable({ mode }: Pick<Stats, "mode">): boolean {
  return process.platform !== "win32" && (mode & 0o111) !== 0;
}
