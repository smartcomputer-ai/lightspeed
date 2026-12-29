import { Command, Option } from "commander";
import type { WorkspaceAccess } from "@lightspeed-ai/sdk";
import { type ConfigFlags, configFromFlags, configOptions } from "../commands/session-config.js";
import { type Connection, type ConnectionOptions, openConnection, universeStatus } from "../connection.js";
import { type DirectoryScan, scanDirectory, uploadDirectory, withProgress } from "../files/index.js";
import { CliError, escapeControls, printJson, printTable, UsageError } from "../output.js";
import { sendOnce } from "./once.js";
import { type ChatStart, ChatSession } from "./session.js";
import { chatSettings, type SettingFlags } from "./settings.js";
import { runChatApp } from "./ui/app.js";
import { ago } from "./ui/text.js";

interface ChatFlags extends SettingFlags, ConfigFlags {
  session?: string;
  resume?: boolean;
  new?: boolean;
  list?: boolean;
  agent?: string;
  workspace?: string;
  upload?: string;
  workspacePath: string;
  workspaceAccess: WorkspaceAccess;
  toolDetails?: boolean;
  stats?: boolean;
  json?: boolean;
}

const CONFIG = ["profile", "revision", "follow", "config"];
const EXISTING = [...CONFIG, "environment", "directory", "bare", "agent"];
/** An installed agent brings its own model and tools. */
const NOT_EXTERNAL = [...CONFIG, "provider", "apiKind", "model", "effort", "maxTokens", "bare", "workspace", "upload"];

export function chatCommand(globals: () => ConnectionOptions): Command {
  return configOptions(new Command("chat"))
    .alias("chats")
    .description("Chat with an agent, or send one message and print the reply")
    .argument("[message...]", "send this message, print the reply and exit")
    .addOption(new Option("-s, --session <id>", "open this session, or create it").conflicts(["resume", "new", "list"]))
    .addOption(new Option("--resume", "continue the most recently used session").conflicts(["new", "list", ...EXISTING]))
    .addOption(new Option("--continue", "the same as --resume").implies({ resume: true }).hideHelp())
    .addOption(new Option("--new", "start a new session, which is the default").conflicts(["list"]))
    .addOption(new Option("--list", "list recent sessions"))
    .option("--provider <id>", "model provider, together with --api-kind and --model")
    .option("--api-kind <kind>", "the provider's API, such as openai:responses")
    .option("--model <name>", "model; without it the one of the profile or the universe's default applies")
    .option("--effort <level>", "how much the model thinks, such as low, medium or high")
    .option("--max-tokens <number>", "most tokens the model may write per response")
    .option("--no-web-search", "do not let the agent search the web")
    .option("--no-web-fetch", "do not let the agent open web pages")
    .option("--bare", "grant nothing: only the model")
    .addOption(new Option("--agent <id>", "chat with this agent, such as codex, which is installed on --environment").conflicts(NOT_EXTERNAL))
    .option("--workspace <id>", "attach this workspace to a session without a profile")
    .addOption(new Option("--upload <directory>", "attach a new workspace with a copy of this directory; nothing is written back").conflicts("workspace"))
    .option("--workspace-path <path>", "where the session sees the workspace", "/workspace")
    .addOption(new Option("--workspace-access <access>", "what the agent may do in it").choices(["read", "edit"]).default("edit"))
    .option("--tool-details", "show what tools were given and returned")
    .option("--stats", "show time and token use of each run")
    .option("--json", "print JSON")
    .action(async (words: string[], flags: ChatFlags) => {
      process.exitCode = await chat(globals(), words.join(" "), flags);
    });
}

async function chat(globals: ConnectionOptions, message: string, flags: ChatFlags): Promise<number> {
  const external = externalFromFlags(flags);
  const settings = chatSettings(external ? {} : flags, external ? {} : process.env);
  const chosen: ChatStart = external ? { external } : await configFromFlags(flags, process);
  if ((chosen.profile || chosen.config) && (flags.bare || flags.webSearch === false || flags.webFetch === false)) {
    throw new UsageError("A profile or configuration decides what its agent may do. Leave out --bare, --no-web-search and --no-web-fetch, or change it.");
  }
  if (chosen.config?.model && flags.model) throw new UsageError("The configuration names a model already. Leave out --model, or change the configuration.");
  if (chosen.environment && flags.bare) throw new UsageError("--bare grants nothing, so it does not go together with --environment and --directory.");
  if (flags.workspace !== undefined || flags.upload !== undefined) {
    if (chosen.profile) throw new UsageError("A profile decides which workspaces its agent has. Attach the workspace there, or leave out --profile.");
    if (chosen.environment || chosen.config?.environmentUse) throw new UsageError("A session on an environment works with the files there. Connect the workspace to the environment instead.");
  }
  const connection = await openConnection(globals);
  if (!connection.universe) throw new CliError("No universe is selected. Choose one with `lightspeed universe use <id or handle>`, or pass --universe.");
  const { client } = connection;
  if (flags.list) return listChats(connection, flags.json ?? false);
  const interactive = !message && !flags.json;
  if (interactive && !(process.stdin.isTTY && process.stdout.isTTY)) throw new CliError("The chat needs a terminal. To use it in a script, pass a message.");

  // Read before the session starts, so that a wrong path leaves nothing behind.
  const upload = flags.upload === undefined ? undefined : await scanDirectory(flags.upload);
  const sessionId = flags.resume ? await latestSession(connection) : flags.session;
  const session = await ChatSession.open(client, { settings, ...chosen, ...(sessionId ? { sessionId } : {}), ...(flags.resume ? { existing: true } : {}) });
  const workspace = upload ? await uploadWorkspace(connection, upload, flags.json ?? false) : flags.workspace;
  if (workspace) await session.attachWorkspace(workspace, flags.workspacePath, flags.workspaceAccess);

  if (!interactive) {
    if (!message) { printJson({ sessionId: session.id, entries: session.entries }); return 0; }
    return sendOnce(session, message, { json: flags.json ?? false, stats: flags.stats ?? false, stdout: process.stdout, stderr: process.stderr });
  }
  const universe = await universeStatus(connection);
  const universeName = universe.handle ?? universe.universeId ?? "none selected";
  const { session: last, exitCode } = await runChatApp({
    session,
    // Another session keeps its own model; the flags were for the first one.
    openSession: (id, keep) => ChatSession.open(client, id === undefined ? { settings: { ...settings }, ...chosen }
      : { settings: keep ?? { ...settings, model: undefined }, sessionId: id, existing: true }),
    place: [["Universe", universeName], ["Server", connection.name && !connection.name.startsWith("dev-") ? `${connection.name} · ${connection.endpoint}` : connection.endpoint]],
    footer: [connection.name?.startsWith("dev-") ? "local" : connection.name ?? new URL(connection.endpoint).host, universeName].join(" / "),
    details: flags.toolDetails ?? false,
    stats: flags.stats ?? false,
  });
  if (last.entries.length) process.stdout.write(`Continue this chat with: lightspeed chat --session ${last.id}\n`);
  return exitCode;
}

/** The agent that an environment offers, instead of Lightspeed's own. */
function externalFromFlags({ agent: agentId, environment: environmentId, directory }: ChatFlags): ChatStart["external"] {
  if (agentId === undefined) return undefined;
  if (environmentId === undefined) throw new UsageError("--agent needs --environment, the environment that has the agent.");
  return { agentId, environmentId, ...(directory === undefined ? {} : { directory }) };
}

/** Copy a directory into a new workspace. */
async function uploadWorkspace({ client }: Connection, scan: DirectoryScan, quiet: boolean): Promise<string> {
  const { snapshotRef, warnings: [skipped] = [], skippedPaths } = await withProgress(process.stderr, quiet, options => uploadDirectory(client, scan, options));
  if (skipped && !quiet) process.stderr.write(`Left out ${skippedPaths} symbolic links and special files, such as ${escapeControls(skipped.path)}.\n`);
  return (await client.createWorkspace({ snapshotRef })).workspace.workspaceId;
}

/** Sessions people chat in: not those of bots or sub-agents. */
async function latestSession({ client }: Connection): Promise<string> {
  const { sessions: [latest] = [] } = await client.listSessions({ limit: 1, lifecycleControlled: false, subagent: false, closed: false });
  if (!latest) throw new CliError("This universe has no open session to continue. Start one with `lightspeed chat`.");
  const { session } = await client.readSession(latest.id, { runLimit: 1 });
  if (session.lifecycleStatus === "closed") throw new CliError(`Session ${latest.id} closed before it could be resumed. Choose another one with \`lightspeed chat --list\`.`);
  return latest.id;
}

async function listChats({ client }: Connection, json: boolean): Promise<number> {
  const { sessions = [] } = await client.listSessions({ limit: 10, lifecycleControlled: false, subagent: false });
  if (json) { printJson(sessions); return 0; }
  printTable(
    sessions.map(session => ({ id: session.id, name: session.displayName ?? "", status: session.lifecycleStatus, activity: session.activity, updated: ago(Date.now() - session.updatedAtMs) })),
    [["id", "SESSION"], ["name", "NAME"], ["status", "STATUS"], ["activity", "ACTIVITY"], ["updated", "UPDATED"]],
    "This universe has no sessions yet. Start one with `lightspeed chat`.",
  );
  return 0;
}
