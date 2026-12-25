import { createHash } from "node:crypto";
import { readFile, realpath, stat } from "node:fs/promises";
import { dirname, isAbsolute, join } from "node:path";
import { createInterface } from "node:readline";
import { Writable } from "node:stream";
import { text } from "node:stream/consumers";
import { Command } from "commander";
import {
  deploymentEndpoint, isSavedConnection, openConnection, parseCredential, parseJson, platformDetails, readConnections, readCredential,
  removeCredential, resolveUniverse, saveCredential, universeStatus, updateConnections, verifyConnection,
  type Connection, type ConnectionOptions, type SavedConnection, type SavedConnections, type UniverseStatus,
} from "../connection.js";
import { CliError, escapeControls, printJson, printLine, UsageError, type Host } from "../output.js";

/** The SDK reads no longer credential from a saved file. */
const MAX_SAVED_CREDENTIAL = 4096;
const DEVELOPMENT_CONNECTION = ".lightspeed/cli/connection.json";
const URL_NAMESPACE = Buffer.from("6ba7b8119dad11d180b400c04fd430c8", "hex");

interface AddOptions {
  url: string;
  single?: boolean;
  tokenFile?: string;
  tokenEnv?: string;
  tokenStdin?: boolean;
  allowInsecureHttp?: boolean;
}

export function connectCommand(globals: () => ConnectionOptions, host: Host = process): Command {
  const connect = new Command("connect").alias("connections").description("Manage saved runtime and Platform connections").option("--json", "Print JSON");
  const command = (name: string, description: string) => connect.command(name).description(description).option("--json", "Print JSON");
  const { env, stdout } = host;
  const report = (command: Command, json: object, line: string) =>
    command.optsWithGlobals().json ? printJson(json, stdout) : printLine(escapeControls(line), stdout);

  command("add", "Verify and save a connection without selecting it")
    .argument("<name>")
    .requiredOption("--url <url>", "Deployment origin or API URL, including any base path")
    .option("--single", "Connect without a credential, to a runtime in single mode")
    .option("--token-file <path>", "Read the credential from this file on every request")
    .option("--token-env <variable>", "Save the credential in this environment variable")
    .option("--token-stdin", "Save the credential from standard input")
    .option("--allow-insecure-http", "Permit credentials over plain HTTP on a trusted development network")
    .action(async (name: string, options: AddOptions, command: Command) => {
      const { universe, tokenFile: globalTokenFile } = globals();
      // Commander gives a flag that the program also has to the program, even after the subcommand.
      await add(host, name, { ...options, tokenFile: options.tokenFile ?? globalTokenFile }, universe);
      report(command, { connection: name, selected: false }, `Saved ${name}. Select it with \`lightspeed connect use ${name}\`.`);
    });

  command("use", "Verify and select a saved connection")
    .argument("<name>")
    .action(async (name: string, _options: unknown, command: Command) => {
      refuseTokenFile(globals());
      await openConnection({ connection: name }, env);
      await updateConnections(env, saved => ({ ...saved, selected: name }));
      report(command, { connection: name, selected: true }, `Selected ${name}`);
    });

  command("list", "List saved connections without exposing credentials")
    .action(async (_options: unknown, command: Command) => {
      refuseTokenFile(globals());
      const { selected, connections } = await readConnections(env);
      const names = Object.keys(connections).sort();
      if (command.optsWithGlobals().json) {
        return printJson(names.map(name => {
          const { endpoint, universe = null, organizationId = null, single, serverKind, credentialKind } = connections[name]!;
          return { name, endpoint, selected: name === selected, universe, organizationId, single, serverKind, authentication: credentialKind };
        }), stdout);
      }
      printLine(names.length ? "  NAME  DEPLOYMENT" : "No saved connections. Use connect add or connect dev.", stdout);
      for (const name of names) printLine(escapeControls(`${name === selected ? "*" : " "} ${name}  ${connections[name]!.endpoint}`), stdout);
    });

  command("status", "Inspect the effective connection and current server authority")
    .action(async (_options: unknown, command: Command) => {
      const connection = await openConnection(globals(), env);
      const universe = await universeStatus(connection);
      if (command.optsWithGlobals().json) printJson(statusJson(connection, universe), stdout);
      else printStatus(connection, universe, stdout);
    });

  command("remove", "Forget a saved connection; does not revoke the remote credential")
    .argument("<name>")
    .action(async (name: string, _options: unknown, command: Command) => {
      refuseTokenFile(globals());
      let removed: SavedConnection | undefined;
      await updateConnections(env, saved => {
        if (!Object.hasOwn(saved.connections, name)) throw new CliError(`Unknown connection ${name}.`);
        const { [name]: entry, ...connections } = saved.connections;
        removed = entry;
        return { ...saved, selected: saved.selected === name ? null : saved.selected, connections };
      });
      await removeCredential(env, removed!);
      report(command, { removed: name, keyRevoked: false }, `Forgot ${name}; remote credential was not revoked.`);
    });

  command("dev", "Import and select this checkout's development connection")
    .action(async (_options: unknown, command: Command) => {
      refuseTokenFile(globals());
      const name = await importDevelopmentConnection(host);
      report(command, { connection: name, selected: true }, `Selected ${name}`);
    });

  return connect;
}

export function refuseTokenFile({ tokenFile }: ConnectionOptions): void {
  if (tokenFile !== undefined) throw new CliError("--token-file applies to requests and to `connect add`.");
}

async function add(host: Host, name: string, options: AddOptions, universe: string | undefined): Promise<void> {
  const { env } = host;
  const { url, single, tokenFile, tokenEnv, tokenStdin, allowInsecureHttp = false } = options;
  if ([single, tokenFile !== undefined, tokenEnv !== undefined, tokenStdin].filter(Boolean).length > 1) {
    throw new UsageError("Choose one of --single, --token-file, --token-env and --token-stdin.");
  }
  const refuseExisting = ({ connections }: SavedConnections) => {
    if (!name.trim() || Object.hasOwn(connections, name)) throw new CliError("The connection name is empty or already exists. Remove the connection before replacing it.");
  };
  refuseExisting(await readConnections(env));
  const endpoint = deploymentEndpoint(url, allowInsecureHttp);
  const credential = single ? undefined
    : tokenFile !== undefined ? await readCredential(tokenFile)
    : tokenEnv !== undefined ? parseCredential(env[tokenEnv] ?? unset(tokenEnv))
    : parseCredential(tokenStdin ? await text(host.stdin) : await promptCredential(host));
  if (credential && credential.length > MAX_SAVED_CREDENTIAL) throw new CliError("The credential is too long to save. Pass it with --token-file on each command.");

  const connection = await verifyConnection({ endpoint, credential, universe });
  if (connection.credentialKind === "federated") throw new CliError("A workload credential rotates and cannot be saved. Use --token-file or LIGHTSPEED_API_TOKEN_FILE.");
  const selected = connection.universe === undefined ? undefined : await resolveUniverse(connection, connection.universe);
  const ownedCredential = credential !== undefined && tokenFile === undefined;
  const entry: SavedConnection = {
    endpoint, single: credential === undefined, credentialKind: connection.credentialKind, serverKind: connection.serverKind, allowInsecureHttp,
    credentialFile: ownedCredential ? await saveCredential(env, credential) : tokenFile === undefined ? undefined : await realpath(tokenFile),
    ownedCredential, universe: selected,
  };
  try {
    await updateConnections(env, saved => {
      refuseExisting(saved);
      return { ...saved, connections: { ...saved.connections, [name]: entry } };
    });
  } catch (error) {
    await removeCredential(env, entry);
    throw error;
  }
}

function unset(variable: string): never {
  throw new CliError(`${variable} is not set.`);
}

/** Read one line without echo. */
async function promptCredential({ stdin, stderr }: Host): Promise<string> {
  if (!stdin.isTTY) throw new CliError("No terminal to ask for the credential. Use --token-stdin, --token-file or --token-env.");
  stderr.write("Lightspeed runtime token or Platform API key: ");
  const silent = new Writable({ write: (_chunk, _encoding, done) => done() });
  const lines = createInterface({ input: stdin, output: silent, terminal: true, historySize: 0 });
  try {
    return await new Promise((resolve, reject) => {
      lines.once("line", resolve);
      lines.once("close", () => reject(new CliError("Cancelled.")));
    });
  } finally {
    lines.close();
    stderr.write("\n");
  }
}

/** Save and select the connection that the dev stack of this checkout wrote, and return its name. */
async function importDevelopmentConnection(host: Host): Promise<string> {
  const { env } = host;
  const path = await findDevelopmentConnection(await realpath(host.cwd()));
  const name = developmentName(path);
  const development = parseJson(await readFile(path, "utf8"));
  if (!isSavedConnection(development)) throw new CliError(`${path} does not hold a valid connection.`);
  const { endpoint, single, credentialFile, organizationId, allowInsecureHttp, serverKind } = development;
  if (single === Boolean(credentialFile) || credentialFile && !isAbsolute(credentialFile)) throw new CliError(`${path} names no valid credential for its authentication mode.`);

  const { connections } = await readConnections(env);
  const previous = Object.hasOwn(connections, name) ? connections[name] : undefined;
  const kept = previous?.endpoint === endpoint && previous.single === single ? previous : development;
  const connection = await verifyConnection({
    name, endpoint: deploymentEndpoint(endpoint, allowInsecureHttp), credential: credentialFile ? () => readCredential(credentialFile) : undefined,
    serverKind, organizationId: organizationId ?? undefined, universe: kept.universe ?? undefined,
  });
  const entry: SavedConnection = { ...development, credentialKind: connection.credentialKind, ownedCredential: false, universe: connection.universe };
  await updateConnections(env, saved => ({ ...saved, selected: name, connections: { ...saved.connections, [name]: entry } }));
  return name;
}

async function findDevelopmentConnection(from: string): Promise<string> {
  for (let dir = from; ; dir = dirname(dir)) {
    const path = join(dir, DEVELOPMENT_CONNECTION);
    if ((await stat(path).catch(() => undefined))?.isFile()) return path;
    if (dir === dirname(dir)) throw new CliError("No development connection. Start ./dev.sh or ./dev.sh runtime first.");
  }
}

/** A name that stays the same for a checkout: a version 5 UUID of the file's path in the URL namespace. */
export function developmentName(path: string): string {
  const hash = createHash("sha1").update(URL_NAMESPACE).update(path).digest().subarray(0, 16);
  hash[6] = (hash[6]! & 0x0f) | 0x50;
  hash[8] = (hash[8]! & 0x3f) | 0x80;
  return `dev-${hash.toString("hex").replace(/^(.{8})(.{4})(.{4})(.{4})/, "$1-$2-$3-$4-")}`;
}

function statusJson(connection: Connection, universe: UniverseStatus): object {
  const { name, endpoint, serverKind, credentialKind, organizationId, discovery } = connection;
  return {
    connection: name ?? null, endpoint, selectedUniverse: connection.universe ?? null, activeUniverse: universeJson(universe),
    caller: discovery.caller, serverKind, principal: platformDetails(discovery)?.principal ?? null, authentication: credentialKind,
    organizationId: organizationId ?? null,
  };
}

export function universeJson({ universeId, handle, unavailableReason }: UniverseStatus): object {
  return { universeId: universeId ?? null, handle: handle ?? null, unavailableReason };
}

function printStatus({ name, endpoint, serverKind, credentialKind, organizationId, discovery }: Connection, universe: UniverseStatus, out: NodeJS.WritableStream): void {
  const line = (text: string) => printLine(escapeControls(text), out);
  const capitalized = (text: string) => text.charAt(0).toUpperCase() + text.slice(1);
  line(`Connection: ${name ?? "environment"}`);
  line(`  Deployment: ${endpoint}`);
  line(`  Server: ${capitalized(serverKind)}`);
  line(`  Authentication: ${capitalized(credentialKind)}`);
  line(`  Organization: ${organizationId ?? "none selected"}`);
  const principal = platformDetails(discovery)?.principal;
  if (principal) line(`  Principal: ${principal.name} (${principal.kind}, ${principal.id})`);
  if (principal?.deploymentActions?.length) line(`  Deployment permissions: ${principal.deploymentActions.join(", ")}`);
  if (discovery.caller.tokenName) line(`  Runtime token: ${discovery.caller.tokenName}`);
  line("");
  printUniverseStatus("Selected universe", universe, out);
}

export function printUniverseStatus(heading: string, { universeId, handle, unavailableReason }: UniverseStatus, out: NodeJS.WritableStream): void {
  printLine(`${heading}:`, out);
  if (universeId === undefined && handle === undefined) return printLine("  None selected. Use `lightspeed universe use <handle-or-uuid>`.", out);
  const shown = (value: string | undefined) => escapeControls(value ?? `unavailable (${unavailableReason ?? "not read"})`);
  printLine(`  Handle: ${shown(handle)}`, out);
  printLine(`  UUID: ${shown(universeId)}`, out);
}
