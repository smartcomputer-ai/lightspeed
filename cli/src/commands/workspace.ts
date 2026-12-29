import { isAbsolute } from "node:path";
import { Command } from "commander";
import type { ConnectionOptions } from "../connection.js";
import { downloadSnapshot, scanDirectory, SNAPSHOT_LIMITS, type SnapshotLimits, UPLOAD_DEFAULTS, uploadDirectory, type UploadOptions, withProgress } from "../files/index.js";
import { escapeControls, type Host, printJson, printLine, printRecord, printTable, UsageError } from "../output.js";
import { openUniverse, subcommand, wantsJson, wholeNumber } from "./shared.js";

export function workspaceCommand(globals: () => ConnectionOptions, host: Host = process): Command {
  const { stdout, stderr } = host;
  const open = async () => (await openUniverse(globals, host)).client;
  const show = (value: object, command: Command) => wantsJson(command) ? printJson(value, stdout) : printRecord(value, stdout);

  const workspace = new Command("workspace").alias("workspaces").description("Manage workspaces, their files and snapshots");

  subcommand(workspace, "create", "Create a workspace, from a snapshot or empty")
    .argument("[snapshot-ref]", "Snapshot to start from; empty when omitted")
    .option("--id <id>", "ID of the new workspace; chosen by the runtime when omitted")
    .option("--display-name <name>", "Name shown to people")
    .action(async (snapshotRef: string | undefined, { id, displayName }: { id?: string; displayName?: string }, command: Command) => {
      show((await (await open()).createWorkspace({ workspaceId: id, snapshotRef, displayName })).workspace, command);
    });

  subcommand(workspace, "read", "Show a workspace and its current snapshot")
    .argument("<workspace-id>")
    .action(async (id: string, _options: unknown, command: Command) => {
      show((await (await open()).readWorkspace(id)).workspace, command);
    });

  subcommand(workspace, "list", "List the universe's workspaces")
    .action(async (_options: unknown, command: Command) => {
      const { workspaces = [] } = await (await open()).listWorkspaces();
      if (wantsJson(command)) return printJson(workspaces, stdout);
      printTable(workspaces, [["workspaceId", "ID"], ["displayName", "NAME"], ["files", "FILES"], ["bytes", "BYTES"], ["revision", "REVISION"]], "No workspaces found.", stdout);
    });

  subcommand(workspace, "update", "Point a workspace at another snapshot")
    .argument("<workspace-id>")
    .argument("<snapshot-ref>", "The workspace's new content")
    .option("--expected-revision <revision>", "Refuse if the workspace has another revision; without it the last writer wins", wholeNumber)
    .option("--display-name <name>", "Name shown to people")
    .action(async (id: string, snapshotRef: string, options: { expectedRevision?: number; displayName?: string }, command: Command) => {
      const { expectedRevision, displayName } = options;
      show((await (await open()).updateWorkspace(id, { snapshotRef, expectedRevision, displayName })).workspace, command);
    });

  subcommand(workspace, "delete", "Delete a workspace")
    .argument("<workspace-id>")
    .action(async (id: string, _options: unknown, command: Command) => {
      const { workspace } = await (await open()).deleteWorkspace(id);
      if (wantsJson(command)) printJson(workspace, stdout);
      else printLine(escapeControls(`Deleted workspace ${workspace.workspaceId}.`), stdout);
    });

  const revision = workspace.command("revision").alias("revisions").description("Look at the earlier states of a workspace and restore one");

  subcommand(revision, "list", "List the states that a workspace had, newest first")
    .argument("<workspace-id>")
    .option("--before <revision>", "Only older ones than this", wholeNumber)
    .option("--limit <count>", "At most this many", wholeNumber)
    .action(async (id: string, { before, limit }: { before?: number; limit?: number }, command: Command) => {
      const page = await (await open()).listWorkspaceRevisions(id, { before, limit });
      if (wantsJson(command)) return printJson(page, stdout);
      const rows = (page.revisions ?? []).map(({ createdAtMs, author, kind, sourceRevision, ...shown }) => ({
        ...shown,
        time: new Date(createdAtMs).toISOString(),
        change: kind === "restore" ? `restore of ${sourceRevision}` : kind === "keptVersion" ? "kept version" : kind,
        author: "id" in author ? `${author.kind} ${author.id}` : author.kind,
      }));
      printTable(rows, [["revision", "REVISION"], ["time", "TIME"], ["change", "CHANGE"], ["author", "BY"], ["files", "FILES"], ["bytes", "BYTES"], ["snapshotRef", "SNAPSHOT"]], "No revisions found.", stdout);
      if (page.nextBefore !== undefined && page.nextBefore !== null) printLine(`Older ones: --before ${page.nextBefore}`, stdout);
    });

  subcommand(revision, "restore", "Make an earlier state the newest one, as a new revision")
    .argument("<workspace-id>")
    .argument("<revision>", "The revision to go back to", wholeNumber)
    .option("--expected-revision <revision>", "Refuse if the workspace has another revision", wholeNumber)
    .action(async (id: string, earlier: number, { expectedRevision }: { expectedRevision?: number }, command: Command) => {
      show((await (await open()).restoreWorkspaceRevision(id, earlier, { expectedRevision })).workspace, command);
    });

  const snapshot = workspace.command("snapshot").alias("snapshots").description("Upload and download the immutable snapshots that workspaces point at");

  subcommand(snapshot, "upload", "Upload a directory as a snapshot and print its reference")
    .argument("<directory>")
    .option("--put-batch-bytes <bytes>", "Most bytes of small files in one request", wholeNumber, UPLOAD_DEFAULTS.putBatchBytes)
    .option("--put-batch-files <count>", "Most small files in one request", wholeNumber, UPLOAD_DEFAULTS.putBatchFiles)
    .option("--has-batch-refs <count>", "Most files to ask about in one request", wholeNumber, UPLOAD_DEFAULTS.hasBatchRefs)
    .option("--part-bytes <bytes>", "Upload larger files in parts of this size; a repeated upload continues with the missing parts. At most the runtime's LIGHTSPEED_GATEWAY_MAX_BLOB_UPLOAD_BYTES", wholeNumber, UPLOAD_DEFAULTS.partBytes)
    .option("--max-files <count>", "Refuse a directory with more files", wholeNumber, SNAPSHOT_LIMITS.maxFiles)
    .option("--max-total-bytes <bytes>", "Refuse a larger directory", wholeNumber, SNAPSHOT_LIMITS.maxTotalBytes)
    .option("--max-file-bytes <bytes>", "Refuse a larger file", wholeNumber, SNAPSHOT_LIMITS.maxFileBytes)
    .option("--max-depth <levels>", "Refuse a deeper directory", wholeNumber, SNAPSHOT_LIMITS.maxDepth)
    .action(async (directory: string, options: UploadOptions & SnapshotLimits, command: Command) => {
      const json = wantsJson(command);
      const root = fromCwd(directory, host);
      const client = await open();
      const scan = await scanDirectory(root, options);
      const summary = await withProgress(stderr, json, progress => uploadDirectory(client, scan, { ...options, ...progress }));
      if (json) return printJson(summary, stdout);
      const { root: _root, skippedPaths, warnings = [], ...shown } = summary;
      printRecord({ ...shown, ...(skippedPaths ? { skippedPaths } : {}) }, stdout);
      for (const { path, message } of warnings) printLine(escapeControls(`Warning: ${path}: ${message}`), stdout);
    });

  subcommand(snapshot, "download", "Write a snapshot's files into a directory")
    .argument("<snapshot-ref>")
    .argument("<destination>", "Created if it does not exist; files that match already are kept")
    .action(async (snapshotRef: string, destination: string, _options: unknown, command: Command) => {
      const directory = fromCwd(destination, host);
      const client = await open();
      const summary = await withProgress(stderr, wantsJson(command), progress => downloadSnapshot(client, snapshotRef, directory, progress));
      show(summary, command);
    });

  return workspace;
}

/** Joined as text: `link/` names the directory behind a link, and normalizing would drop the slash. */
function fromCwd(path: string, host: Host): string {
  // An unset shell variable must not stand for the current directory.
  if (!path) throw new UsageError("The directory must not be empty.");
  return isAbsolute(path) ? path : `${host.cwd()}/${path}`;
}
