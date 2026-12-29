import { Command, Option } from "commander";
import type {
  ContextEntryView, ContextReplaceEntry, ExternalSessionPutParams, LightspeedClient, SessionListParams, SessionMutationView, SessionStartResponse, SessionSummaryView, SessionView,
} from "@lightspeed-ai/sdk";
import { checkSessionId, errorText } from "../chat/session.js";
import type { ConnectionOptions } from "../connection.js";
import { CliError, escapeControls, printJson, printLine, printRecord, printTable, UsageError, type Host } from "../output.js";
import { loadApiSchema } from "./api-schema.js";
import { checkProfileId } from "./profile.js";
import { readJson } from "./profile-import.js";
import { id, metadataOption } from "./resource.js";
import { type ConfigFlags, configFromFlags, configOptions, describeProfile, directoryPath, type PlaceFlags, placeFromFlags, placeOptions, type ProfileFlags, profileFromFlags, profileOptions, readConfig } from "./session-config.js";
import { durationMs, openUniverse, repeated, subcommand, wantsJson, wholeNumber } from "./shared.js";

type Metadata = Record<string, string>;
interface NewSessionFlags { id?: string; displayName?: string; metadata?: Metadata; deleteAfter?: number }
interface ExternalStartFlags extends NewSessionFlags { environment: string; agent: string; directory?: string; options?: string }
interface ExpectedRevision { expectedRevision?: number }

export function sessionCommand(globals: () => ConnectionOptions, host: Host = process): Command {
  const session = new Command("session").alias("sessions").description("Manage sessions, their configuration and attachments").option("--json", "Print JSON");
  const { stdout, stderr } = host;
  const open = async () => (await openUniverse(globals, host)).client;
  const print = (command: Command, value: unknown, text: () => void) => { if (wantsJson(command)) printJson(value, stdout); else text(); };
  const line = (text: string) => printLine(escapeControls(text), stdout);

  const saved = (command: Command, response: { session: SessionMutationView }) =>
    print(command, response, () => line(`${response.session.id}: saved as revision ${response.session.configRevision}. The next run that starts uses it.`));
  const expectedRevision = ["--expected-revision <number>", "Refuse if the session's configuration has another revision", wholeNumber] as const;

  const config = session.command("config").description("Show or change what a session uses: a profile, or a configuration of its own");
  subcommand(config, "read", "Show the profile or configuration, the environment that the session chose, and whether a change waits or was refused")
    .argument("<session>", "session ID", id)
    .action(async (sessionId: string, _flags: unknown, command: Command) => {
      const { external, configRevision, profile, config, environment, startModel, configStatus } = await readSession(await open(), sessionId);
      const chosen = external ? null : { configRevision, ...profile && { profile }, ...config && { config }, ...environment && { environment }, ...startModel && { startModel }, ...configStatus && { configStatus } };
      print(command, chosen, () => chosen ? printRecord(chosen, stdout) : line("This session's agent has its own options. See them with `lightspeed session external read`."));
    });
  placeOptions(profileOptions(subcommand(config, "put", "Give the session a profile, or a configuration of its own, from the next run that starts. Without --environment and --directory, it keeps where it chose to work")))
    .argument("<session>", "session ID", id)
    .addOption(new Option("--file <file or JSON>", "A configuration of its own; - reads it from standard input").conflicts("profile"))
    .option(...expectedRevision)
    .action(async (sessionId: string, { file, expectedRevision: expectedConfigRevision, ...flags }: ProfileFlags & PlaceFlags & ExpectedRevision & { file?: string }, command: Command) => {
      const profile = profileFromFlags(flags);
      if (!profile && file === undefined) throw new UsageError("Name a profile with --profile, or give a configuration with --file.");
      const chosen = profile ? { profile } : { config: await readConfig(file!, host) };
      saved(command, await (await open()).putSessionConfig(sessionId, { ...chosen, environment: placeFromFlags(flags), expectedConfigRevision }));
    });

  const environment = session.command("environment").description("Choose where a session works, from the next run that starts");
  subcommand(environment, "set", "Choose an environment, a directory, or both. This replaces an earlier choice")
    .argument("<session>", "session ID", id)
    .argument("[environment]", "environment ID; without it, the session works on the environment of its profile", id)
    .option("--directory <path>", "A relative path starts at the environment's root directory", directoryPath)
    .option(...expectedRevision)
    .action(async (sessionId: string, environmentId: string | undefined, { directory, expectedRevision: expectedConfigRevision }: PlaceFlags & ExpectedRevision, command: Command) => {
      const environment = placeFromFlags({ environment: environmentId, directory });
      if (!environment) throw new UsageError("Name an environment, a directory with --directory, or both.");
      saved(command, await (await open()).putSessionEnvironment(sessionId, { environment, expectedConfigRevision }));
    });
  subcommand(environment, "clear", "Remove the session's own choice, so that the one in its profile applies again")
    .argument("<session>", "session ID", id)
    .option(...expectedRevision)
    .action(async (sessionId: string, { expectedRevision: expectedConfigRevision }: ExpectedRevision, command: Command) =>
      saved(command, await (await open()).putSessionEnvironment(sessionId, { environment: null, expectedConfigRevision })));

  subcommand(session, "read", "Show a session's status, identity, profile, and the active configuration that its runs use")
    .argument("<session>", "session ID", id)
    .action(async (sessionId: string, _flags: unknown, command: Command) => {
      const view = await readSession(await open(), sessionId);
      print(command, view, () => printRecord({
        sessionId: view.id, displayName: view.displayName ?? null, lifecycleStatus: view.lifecycleStatus, activity: view.activity,
        executionFailure: view.executionFailure ?? null, activeRun: view.activeRun?.id ?? null, metadata: view.metadata ?? {},
        ...view.external ? { external: view.external } : {
          profile: describeProfile(view) ?? null,
          ...view.configStatus?.pending ? { changeWaits: "for the next run" } : {}, ...view.configStatus?.refused ? { changeRefused: view.configStatus.refused.message } : {},
          activeConfig: view.activeConfig ?? null,
        },
      }, stdout));
    });

  const newSession = (command: Command) => metadataOption(command, "Descriptive metadata")
    .option("--id <id>", "ID of the new session; chosen by the server when omitted", checkSessionId)
    .option("--display-name <name>", "Name shown to people")
    .option("--delete-after <duration>", "Soft-delete the session and its sub-agents this long after it closes, such as 24h or 7d", durationMs);
  const identity = ({ id: sessionId, displayName, metadata, deleteAfter: deleteAfterCloseMs }: NewSessionFlags) => ({ sessionId, displayName, metadata, deleteAfterCloseMs });
  const started = (command: Command, response: SessionStartResponse) => print(command, response, () => {
    line(`Started session ${response.session.id}.`);
    line(`Continue with: lightspeed chat --session ${response.session.id}`);
  });

  configOptions(newSession(subcommand(session, "start", "Start a session with a profile or a configuration of its own")))
    .action(async (flags: ConfigFlags & NewSessionFlags, command: Command) => {
      const chosen = await configFromFlags(flags, host);
      started(command, await (await open()).startSession({ ...identity(flags), ...chosen }));
    });

  const external = session.command("external").description("Work with agents that are installed on an environment, such as Claude Code or Codex");
  newSession(subcommand(external, "start", "Start a session with an agent that an environment offers; see `lightspeed environment agents`"))
    .requiredOption("--agent <id>", "Installed agent that runs the session, such as codex", id)
    .requiredOption("--environment <id>", "Environment that has the agent", id)
    .option("--directory <path>", "Where the agent works. A relative path starts at the environment's root directory", directoryPath)
    .option("--options <file or JSON>", "Options of the agent by their IDs; - reads them from standard input")
    .action(async (flags: ExternalStartFlags, command: Command) => {
      const { agent: agentId, environment: environmentId, directory } = flags;
      const options = flags.options === undefined ? undefined : await readOptions(flags.options, host);
      started(command, await (await open()).startExternalSession({ ...identity(flags), agentId, environmentId, directory, options }));
    });
  subcommand(external, "read", "Show the options that the agent offers and those that are set. This may wake the environment")
    .argument("<session>", "session ID", id)
    .action(async (sessionId: string, _flags: unknown, command: Command) => {
      const response = await (await open()).readExternalSession(sessionId);
      print(command, response, () => printRecord(response, stdout));
    });
  subcommand(external, "put", "Replace the options that are set. The agent may keep the current value of one that is left out")
    .argument("<session>", "session ID", id)
    .requiredOption("--file <file or JSON>", 'Options by their IDs, such as {"model":"opus"}; - reads them from standard input')
    .option("--expected-revision <number>", "Refuse if the options have another revision; by default the one they have now", wholeNumber)
    .action(async (sessionId: string, { file, expectedRevision }: ExpectedRevision & { file: string }, command: Command) => {
      const options = await readOptions(file, host);
      const client = await open();
      const response = await client.putExternalSession(sessionId, { options, expectedRevision: expectedRevision ?? (await readSession(client, sessionId)).configRevision });
      print(command, response, () => line(`${sessionId}: saved as revision ${response.session.configRevision}.`));
    });

  metadataOption(subcommand(session, "list", "List sessions, the most recently active first"), "Only sessions with this metadata")
    .option("--tree <session>", "Only this root session and its sub-agents (repeatable)", repeated)
    .option("--parent <session>", "Only sub-agents that this session started itself")
    .option("--profile <id>", "Only sessions that use this profile, at any revision", checkProfileId)
    .option("--limit <number>", "Sessions per request; all pages are read", wholeNumber, 100)
    .action(async ({ metadata, tree: trees, parent, profile: profileId, limit }: { metadata?: Metadata; tree?: string[]; parent?: string; profile?: string; limit: number }, command: Command) => {
      const sessions = await listSessions(await open(), { metadata, trees, parent, profileId, limit });
      print(command, sessions, () => printTable(sessions.map(summary), [["id", "ID"], ["status", "STATUS"], ["name", "NAME"], ["profile", "PROFILE"], ["metadata", "METADATA"]], "No sessions found.", stdout));
    });

  const metadata = session.command("metadata").description("Replace a session's metadata");
  metadataOption(subcommand(metadata, "put", "Replace all metadata; without --metadata it is cleared"), "New metadata")
    .argument("<session>", "session ID", id)
    .action(async (sessionId: string, { metadata }: { metadata?: Metadata }, command: Command) => {
      const response = await (await open()).putSessionMetadata(sessionId, { metadata });
      print(command, response, () => line(oneLine(response.session)));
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
      print(command, response, () => line(oneLine(response.session)));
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

async function readOptions(source: string, host: Host): Promise<ExternalSessionPutParams["options"]> {
  const { value } = await readJson(source, host);
  (await loadApiSchema()).check(value, { type: "object", additionalProperties: { $ref: "ExternalOptionValue" } }, "The document with the options");
  return value as ExternalSessionPutParams["options"];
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

function summary({ id, lifecycleStatus: status, displayName, profile, metadata = {} }: SessionSummaryView) {
  return { id, status, name: displayName ?? "-", profile: profile ? `${profile.profileId}${profile.revision == null ? "" : `@${profile.revision}`}${profile.follow ? " (follows)" : ""}` : "-", metadata: Object.entries(metadata).map(pair => pair.join("=")).sort().join(",") || "-" };
}

function oneLine(session: SessionSummaryView): string {
  const { id, status, name, metadata } = summary(session);
  return [id, status, name, metadata].join(" ");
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
