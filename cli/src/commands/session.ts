import { Command, Option } from "commander";
import type {
  ContextEntryView, ContextReplaceEntry, LightspeedClient, ProfileSource, SessionConfigDocument, SessionListParams, SessionSummaryView, SessionView,
} from "@lightspeed-ai/sdk";
import { engineOf } from "../chat/command.js";
import { checkSessionId, errorText } from "../chat/session.js";
import type { ConnectionOptions } from "../connection.js";
import { CliError, escapeControls, printJson, printLine, printRecord, printTable, UsageError, type Host } from "../output.js";
import { loadApiSchema } from "./api-schema.js";
import { checkProfileId } from "./profile.js";
import { readInlineProfile } from "./profile-import.js";
import { id, metadataOption } from "./resource.js";
import { durationMs, openUniverse, readJsonFile, repeated, subcommand, wantsJson, wholeNumber } from "./shared.js";

type Metadata = Record<string, string>;
interface StartFlags { env?: string; agent?: string; cwd?: string; id?: string; displayName?: string; profile?: string; metadata?: Metadata; deleteAfter?: number }
interface ApplyFlags { profile?: string; profileJson?: string; expectedConfigRevision?: number; expectedToolsRevision?: number }

export function sessionCommand(globals: () => ConnectionOptions, host: Host = process): Command {
  const session = new Command("session").alias("sessions").description("Manage sessions, their configuration and attachments").option("--json", "Print JSON");
  const { stdout, stderr } = host;
  const open = async () => (await openUniverse(globals, host)).client;
  const print = (command: Command, value: unknown, text: () => void) => { if (wantsJson(command)) printJson(value, stdout); else text(); };
  const line = (text: string) => printLine(escapeControls(text), stdout);

  const profile = session.command("profile").alias("profiles").description("Apply a reusable profile to this session");
  subcommand(profile, "apply", "Apply a saved profile, or one given here, to an idle session")
    .argument("<session>", "session ID", id)
    .addOption(new Option("--profile <id>", "Saved profile").argParser(checkProfileId).conflicts("profileJson"))
    .option("--profile-json <file or JSON>", "Profile given here; - reads it from standard input")
    .option("--expected-config-revision <number>", "Refuse if the session's configuration has another revision", wholeNumber)
    .option("--expected-tools-revision <number>", "Refuse if the session's tools have another revision", wholeNumber)
    .action(async (sessionId: string, { profile: profileId, profileJson, ...expected }: ApplyFlags, command: Command) => {
      if (profileId === undefined && profileJson === undefined) throw new UsageError("Name a profile with --profile, or give one with --profile-json.");
      const source: ProfileSource = profileJson === undefined ? { kind: "named", profileId: profileId! } : { kind: "inline", profile: await readInlineProfile(profileJson, host) };
      const { expectedConfigRevision, expectedToolsRevision } = expected;
      const response = await (await open()).applyProfile(sessionId, { profile: source, expectedConfigRevision, expectedToolsRevision });
      print(command, response, () => printRecord({ sessionId: response.session.id, configRevision: response.session.configRevision, applied: response.applied }, stdout));
    });

  subcommand(session, "read", "Show a session's status, identity and configuration")
    .argument("<session>", "session ID", id)
    .action(async (sessionId: string, _flags: unknown, command: Command) => {
      const view = await readSession(await open(), sessionId);
      print(command, view, () => printRecord({
        sessionId: view.id, displayName: view.displayName ?? null, lifecycleStatus: view.lifecycleStatus, activity: view.activity,
        executionFailure: view.executionFailure ?? null, activeRun: view.activeRun?.id ?? null, activeEnvironment: view.activeEnvironmentId ?? null,
        configRevision: view.configRevision, metadata: view.metadata ?? {}, config: view.config ?? null,
      }, stdout));
    });

  const config = session.command("config").description("Read or replace a session's configuration");
  subcommand(config, "read", "Show the saved configuration; with --json as a document that `config put` takes")
    .argument("<session>", "session ID", id)
    .action(async (sessionId: string, _flags: unknown, command: Command) => {
      const { config = null } = await readSession(await open(), sessionId);
      print(command, config, () => config ? printRecord(config, stdout) : line("This session has no configuration."));
    });
  subcommand(config, "put", "Replace the configuration with a JSON file")
    .argument("<session>", "session ID", id)
    .requiredOption("--file <path>", "SessionConfig document")
    .option("--expected-revision <number>", "Refuse if the configuration has another revision; by default the one it has now", wholeNumber)
    .action(async (sessionId: string, { file, expectedRevision }: { file: string; expectedRevision?: number }, command: Command) => {
      const config = await readJsonFile(file, host) as SessionConfigDocument;
      (await loadApiSchema()).check(config, { $ref: "SessionConfigDocument" }, file);
      const client = await open();
      const expectedConfigRevision = expectedRevision ?? (await readSession(client, sessionId)).configRevision;
      const response = await client.putSessionConfig(sessionId, { config, expectedConfigRevision });
      print(command, response, () => printRecord(response, stdout));
    });

  metadataOption(subcommand(session, "start", "Start a session with a profile, or with an agent that an environment offers"), "Descriptive metadata")
    .option("--id <id>", "ID of the new session; chosen by the server when omitted", checkSessionId)
    .option("--display-name <name>", "Name shown to people")
    .option("--profile <id>", "Start from this saved profile", checkProfileId)
    .option("--env <id>", "Environment that hosts an installed agent, together with --agent; see `lightspeed environment agents`")
    .addOption(new Option("--agent <id>", "Installed agent that runs the session, such as codex").conflicts("profile"))
    .option("--cwd <path>", "The agent's absolute working directory on its environment")
    .option("--delete-after <duration>", "Soft-delete the session and its sub-agents this long after it closes, such as 24h or 7d", durationMs)
    .action(async (flags: StartFlags, command: Command) => {
      const { displayName, metadata, deleteAfter: deleteAfterCloseMs } = flags;
      const engine = engineOf(flags);
      const profile: ProfileSource | undefined = flags.profile === undefined ? undefined : { kind: "named", profileId: flags.profile };
      const response = await (await open()).startSession({ sessionId: flags.id, displayName, engine, profile, metadata, deleteAfterCloseMs });
      print(command, response, () => {
        line(`Started session ${response.session.id}.`);
        line(`Continue with: lightspeed chat --session ${response.session.id}`);
      });
    });

  metadataOption(subcommand(session, "list", "List sessions, the most recently active first"), "Only sessions with this metadata")
    .option("--tree <session>", "Only this root session and its sub-agents (repeatable)", repeated)
    .option("--parent <session>", "Only sub-agents that this session started itself")
    .option("--limit <number>", "Sessions per request; all pages are read", wholeNumber, 100)
    .action(async ({ metadata, tree: trees, parent, limit }: { metadata?: Metadata; tree?: string[]; parent?: string; limit: number }, command: Command) => {
      const sessions = await listSessions(await open(), { metadata, trees, parent, limit });
      print(command, sessions, () => printTable(sessions.map(summary), [["id", "ID"], ["status", "STATUS"], ["name", "NAME"], ["metadata", "METADATA"]], "No sessions found.", stdout));
    });

  const metadata = session.command("metadata").description("Replace a session's metadata");
  metadataOption(subcommand(metadata, "put", "Replace all metadata; without --metadata it is cleared"), "New metadata")
    .argument("<session>", "session ID", id)
    .action(async (sessionId: string, { metadata }: { metadata?: Metadata }, command: Command) => {
      const response = await (await open()).putSessionMetadata(sessionId, { metadata });
      print(command, response, () => line(Object.values(summary(response.session)).join(" ")));
    });

  const context = session.command("context").description("List what the model sees, or replace entries that the provider rejects");
  subcommand(context, "list", "List the active context in the order the model gets it")
    .argument("<session>", "session ID", id)
    .action(async (sessionId: string, _flags: unknown, command: Command) => {
      const { activeContext } = await readSession(await open(), sessionId);
      print(command, activeContext, () => {
        line(`revision ${activeContext.revision}`);
        line("ID  KIND  PREVIEW");
        for (const entry of activeContext.entries ?? []) line(contextLine(entry));
      });
    });
  const replaceContext = async (client: LightspeedClient, sessionId: string, entries: ContextReplaceEntry[], command: Command) => {
    const response = await client.replaceContext(sessionId, { entries });
    print(command, response, () => {
      for (const { entryId, status, failure } of response.results) line(`${entryId}  ${status}${failure ? `: ${failure.message}` : ""}`);
      line(`context revision ${response.contextRevision}`);
    });
    const failed = response.results.filter(({ status }) => status === "failed").length;
    if (failed) throw new CliError(`${failed} of ${response.results.length} entries could not be replaced.`);
  };
  subcommand(context, "replace", "Replace the text of a tool result or user message")
    .argument("<session>", "session ID", id)
    .argument("<entry>", "entry ID from `session context list`, such as item_12", id)
    .argument("<text>", "the entry's new text")
    .action(async (sessionId: string, entryId: string, text: string, _flags: unknown, command: Command) =>
      replaceContext(await open(), sessionId, [replacement(entryId, text)], command));
  subcommand(context, "redact", "Replace tool results or user messages with a note that an operator removed them")
    .argument("<session>", "session ID", id)
    .argument("<entries...>", "entry IDs from `session context list`, such as item_12")
    .action(async (sessionId: string, entryIds: string[], _flags: unknown, command: Command) => {
      const client = await open();
      const { activeContext: { entries = [] } } = await readSession(client, sessionId);
      await replaceContext(client, sessionId, entryIds.map(entryId => {
        const entry = entries.find(({ id }) => id === entryId);
        // The server reports an unknown ID as absent.
        const text = entry ? redaction(entry) : REMOVED_MESSAGE;
        if (text === undefined) throw new CliError(`${entryId} cannot be redacted: only tool results and user messages can.`);
        return replacement(entryId, text);
      }), command);
    });

  subcommand(session, "retention", "Set or clear the automatic soft deletion of a session and its sub-agents")
    .argument("<session>", "ID of the root session", id)
    .addOption(new Option("--delete-after <duration>", "Soft-delete this long after the session closes, such as 24h").argParser(durationMs).conflicts("off"))
    .option("--off", "Keep the session until someone deletes it")
    .action(async (sessionId: string, { deleteAfter, off }: { deleteAfter?: number; off?: boolean }, command: Command) => {
      if (deleteAfter === undefined && !off) throw new UsageError("Choose --delete-after <duration> or --off.");
      const response = await (await open()).putSessionRetention(sessionId, { deleteAfterCloseMs: deleteAfter ?? null });
      print(command, response, () => line(Object.values(summary(response.session)).join(" ")));
    });

  subcommand(session, "restart", "Bring back an open session whose execution stopped")
    .argument("<session>", "session ID", id)
    .action(async (sessionId: string, _flags: unknown, command: Command) => {
      const response = await (await open()).restartSession(sessionId);
      print(command, response, () => line(`${sessionId}: ${response.restarted ? "restarted" : "already running"}`));
    });

  /** Close or delete one session, or all that match the metadata and are in the right state. One failure does not stop the others. */
  async function each(
    command: Command, [verb, done]: [string, string], sessionId: string | undefined, metadata: Metadata | undefined,
    matches: (session: SessionSummaryView) => boolean, act: (client: LightspeedClient, id: string) => Promise<unknown>,
  ): Promise<void> {
    if (sessionId !== undefined && metadata) throw new CliError("Pass either a session ID or --metadata, not both.");
    if (sessionId === undefined && !metadata) throw new CliError(`Name the session to ${verb}, or choose sessions with --metadata. Without either, this would ${verb} every session.`);
    const client = await open();
    const found = sessionId === undefined ? await listSessions(client, { metadata, limit: 100 }) : [];
    const targets = sessionId === undefined ? found.filter(matches).map(({ id }) => id) : [sessionId];
    const skipped = sessionId === undefined ? found.length - targets.length : 0;
    const succeeded: string[] = [];
    for (const target of targets) {
      try { await act(client, target); succeeded.push(target); }
      catch (error) { printLine(escapeControls(`${verb} ${target}: ${errorText(error)}`), stderr); }
    }
    const failed = targets.length - succeeded.length;
    print(command, { [done]: succeeded, skipped, failed }, () => {
      for (const target of succeeded) line(`${done} ${target}`);
      if (skipped) line(`skipped ${skipped}, which must be ${verb === "close" ? "open to be closed" : "closed to be deleted"}`);
      if (!targets.length && !skipped) line("no matching sessions");
    });
    if (failed) throw new CliError(`${failed} session(s) could not be ${done}.`);
  }
  metadataOption(subcommand(session, "close", "Close one session, or every open session with the given metadata"), "Close all open sessions with this metadata")
    .argument("[session]", "session ID", id)
    .option("--force", "Cancel active and queued work instead of refusing")
    .action((sessionId: string | undefined, { metadata, force }: { metadata?: Metadata; force?: boolean }, command: Command) =>
      each(command, ["close", "closed"], sessionId, metadata, ({ lifecycleStatus }) => lifecycleStatus !== "closed", (client, target) => client.closeSession(target, { force })));
  metadataOption(subcommand(session, "delete", "Permanently delete one closed session, or every closed session with the given metadata"), "Delete all closed sessions with this metadata")
    .argument("[session]", "session ID", id)
    .option("--cascade", "Delete its sub-agents as well")
    .option("--soft-delete", "Hide the sessions and keep their history")
    .action((sessionId: string | undefined, { metadata, cascade, softDelete }: { metadata?: Metadata; cascade?: boolean; softDelete?: boolean }, command: Command) =>
      each(command, ["delete", "deleted"], sessionId, metadata, ({ lifecycleStatus }) => lifecycleStatus === "closed", (client, target) => client.deleteSession(target, { cascade, softDelete })));

  return session;
}

async function readSession(client: LightspeedClient, sessionId: string): Promise<SessionView> {
  return (await client.readSession(sessionId, { runLimit: 1 })).session;
}

async function listSessions(client: LightspeedClient, params: SessionListParams): Promise<SessionSummaryView[]> {
  const found: SessionSummaryView[] = [];
  let cursor: string | null | undefined;
  do {
    const { sessions = [], nextCursor } = await client.listSessions({ ...params, cursor });
    found.push(...sessions);
    cursor = nextCursor;
  } while (cursor);
  return found;
}

function summary({ id, lifecycleStatus: status, displayName, metadata = {} }: SessionSummaryView) {
  return { id, status, name: displayName ?? "-", metadata: Object.entries(metadata).map(pair => pair.join("=")).sort().join(",") || "-" };
}

/** `item_12  tool_result call_1  [tool result removed by operator]` */
export function contextLine({ id, kind, content, preview, text }: ContextEntryView): string {
  const name = kind.type === "message" ? kind.role
    : kind.type === "toolCall" ? `tool_call ${kind.name} ${kind.callId}`
    : kind.type === "toolResult" ? `tool_result ${kind.callId}` : kind.type;
  const start = [...(preview ?? text ?? "").replaceAll("\n", " ")].slice(0, 80).join("");
  return `${id}  ${name}${content.mediaHandle ? ` ${content.mediaHandle}` : ""}  ${start}`;
}

const REMOVED_MESSAGE = "[message removed by operator]";

/** Undefined where nothing may be removed. Media keeps its handle, so that the model can tell what is gone. */
export function redaction({ kind, content, preview }: ContextEntryView): string | undefined {
  if (kind.type === "toolResult") return "[tool result removed by operator]";
  if (kind.type !== "message" || kind.role !== "user") return undefined;
  if (!content.mediaHandle) return REMOVED_MESSAGE;
  return `[${/^\[(.*)\]$/s.exec(preview ?? "")?.[1] ?? "media"} · ${content.mediaHandle} · removed by operator]`;
}

function replacement(entryId: string, text: string): ContextReplaceEntry {
  return { entryId, item: { type: "text", text } };
}
