import { randomUUID } from "node:crypto";
import { lstat, mkdir, open, readFile, rename, rm } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import {
  LightspeedApiError, LightspeedClient, LightspeedTransportError, normalizeEndpoint, type ConnectionResponse,
} from "@lightspeed-ai/sdk";
import { createClientFromConnection } from "@lightspeed-ai/sdk/node";
import { HTTP_CONTRACT_REVISION } from "@lightspeed-ai/sdk/server";
import { CliError, UsageError } from "./output.js";

export type ServerKind = "runtime" | "platform";
export type CredentialKind = "none" | "runtimeToken" | "platformApiKey" | "platformSession" | "federated";

/** The global flags that choose a deployment, a credential and a universe. */
export interface ConnectionOptions {
  connection?: string;
  apiUrl?: string;
  tokenFile?: string;
  universe?: string;
  /** A Platform organization, for this command only. Only Platform's command line has the flag. */
  organization?: string;
}

/** A verified connection. */
export interface Connection {
  /** The saved connection it came from, if any. */
  readonly name?: string;
  /** The normalized API base. */
  readonly endpoint: string;
  readonly serverKind: ServerKind;
  readonly credentialKind: CredentialKind;
  /** The Platform organization of `--organization` or the saved connection. */
  readonly organizationId?: string;
  /** The UUID or handle that requests address. Absent when nothing is selected. */
  readonly universe?: string;
  readonly discovery: ConnectionResponse;
  /** Bound to the universe. */
  readonly client: LightspeedClient;
}

/** One entry of `connections.json`. Fields this CLI does not know are kept. */
export interface SavedConnection {
  endpoint: string;
  single: boolean;
  credentialKind: CredentialKind;
  serverKind: ServerKind;
  organizationId?: string | null;
  allowInsecureHttp?: boolean;
  credentialFile?: string | null;
  /** The credential file belongs to this CLI and goes away with the entry. */
  ownedCredential?: boolean;
  universe?: string | null;
}

export interface SavedConnections {
  selected?: string | null;
  connections: Record<string, SavedConnection>;
}

/** What Platform adds to connection discovery. */
export interface PlatformDetails {
  principal: { kind: string; id: string; name: string; platformAdmin: boolean; deploymentActions?: string[] };
  credential: { kind: string };
}

export interface UniverseStatus {
  universeId?: string;
  handle?: string;
  /** Why the universe could not be read. */
  unavailableReason?: string;
}

/** Undefined where the environment names no home directory, as in some containers. */
export function configDir(env: NodeJS.ProcessEnv = process.env): string | undefined {
  const home = env.HOME ?? env.USERPROFILE;
  const root = env.XDG_CONFIG_HOME ?? (home === undefined ? undefined : join(home, ".config"));
  const dir = env.LIGHTSPEED_CONFIG_DIR ?? (root === undefined ? undefined : join(root, "lightspeed"));
  return dir === undefined ? undefined : resolve(dir);
}

export function requireConfigDir(env: NodeJS.ProcessEnv): string {
  const dir = configDir(env);
  if (dir === undefined) throw new CliError("Set LIGHTSPEED_CONFIG_DIR or HOME to save connections.");
  return dir;
}

export async function readConnections(env: NodeJS.ProcessEnv = process.env): Promise<SavedConnections> {
  const dir = configDir(env);
  const empty: SavedConnections = { selected: null, connections: {} };
  if (dir === undefined) return empty;
  const path = join(dir, "connections.json");
  let text: string;
  try { text = await readFile(path, "utf8"); }
  catch (error) {
    if (errorCode(error) === "ENOENT") return empty;
    throw new CliError(`Cannot read ${path}: ${errorText(error)}`);
  }
  const config = parseJson(text);
  if (!isRecord(config) || !isRecord(config.connections) || !Object.values(config.connections).every(isSavedConnection)) {
    throw new CliError(`${path} does not hold valid saved connections.`);
  }
  return config as unknown as SavedConnections;
}

/** Change the saved connections as they are now, not as an earlier read found them. */
export async function updateConnections(env: NodeJS.ProcessEnv, change: (saved: SavedConnections) => SavedConnections): Promise<void> {
  const dir = requireConfigDir(env);
  await writePrivate(join(dir, "connections.json"), JSON.stringify(change(await readConnections(env)), null, 2));
}

/** Save a credential in a new file that this CLI owns, and return its path. */
export async function saveCredential(env: NodeJS.ProcessEnv, token: string): Promise<string> {
  const path = join(requireConfigDir(env), "credentials", randomUUID());
  await writePrivate(path, token);
  return path;
}

/** Delete an entry's credential if this CLI owns it, never an imported file. */
export async function removeCredential(env: NodeJS.ProcessEnv, { ownedCredential, credentialFile }: SavedConnection): Promise<void> {
  if (!ownedCredential || !credentialFile || dirname(credentialFile) !== join(requireConfigDir(env), "credentials")) return;
  await rm(credentialFile, { force: true });
}

/** Replace a file atomically with one that only its owner can read. */
async function writePrivate(path: string, contents: string): Promise<void> {
  const temporary = join(dirname(path), `.${randomUUID()}.tmp`);
  try {
    await mkdir(dirname(path), { recursive: true, mode: 0o700 });
    const file = await open(temporary, "wx", 0o600);
    try {
      await file.writeFile(contents);
      await file.sync();
    } finally { await file.close(); }
    await rename(temporary, path);
  } catch (error) {
    await rm(temporary, { force: true }).catch(() => {});
    throw new CliError(`Cannot write ${path}: ${errorText(error)}`);
  }
}

/** Read a credential file that only its owner may read. */
export async function readCredential(path: string): Promise<string> {
  let text: string;
  try {
    const stat = await lstat(path);
    if (!stat.isFile()) throw new CliError(`The credential file ${path} must be a regular file.`);
    if (process.platform !== "win32" && stat.mode & 0o077) throw new CliError(`Only you may read the credential file ${path}. Run chmod 600 on it.`);
    text = await readFile(path, "utf8");
  } catch (error) {
    throw error instanceof CliError ? error : new CliError(`Cannot read the credential file ${path}: ${errorText(error)}`);
  }
  return parseCredential(text);
}

/** Refuse what a request header cannot carry here: the header error would quote the credential. */
export function parseCredential(text: string): string {
  const credential = text.trim();
  if (!credential) throw new CliError("The credential is empty.");
  if (/[^\x21-\x7e]/.test(credential)) throw new CliError("The credential contains characters that a request header cannot carry.");
  return credential;
}

/** The API base of a deployment URL. Credentials travel over plain HTTP only on loopback or by explicit choice. */
export function deploymentEndpoint(url: string, allowInsecureHttp = false): string {
  let endpoint: string;
  try { endpoint = normalizeEndpoint(url); }
  catch { throw new CliError("The deployment URL must be an HTTP or HTTPS URL without credentials, query parameters or a fragment."); }
  const { protocol, hostname } = new URL(endpoint);
  const loopback = hostname === "localhost" || hostname === "[::1]" || /^127(?:\.\d{1,3}){3}$/.test(hostname);
  if (protocol !== "https:" && !loopback && !allowInsecureHttp) {
    throw new CliError("A deployment URL needs HTTPS except on loopback. Save it with `connect add --allow-insecure-http` only on a trusted development network.");
  }
  return endpoint;
}

/**
 * Open and verify the connection that flags, environment and saved connections choose.
 * `--connection` is an atomic choice of endpoint and credential, so it ignores the
 * LIGHTSPEED_* variables. A saved credential is only read for its own endpoint.
 * `signal` ends every request of the connection.
 */
export async function openConnection(options: ConnectionOptions, env: NodeJS.ProcessEnv = process.env, signal?: AbortSignal): Promise<Connection> {
  const chosen = { ...await chooseConnection(options, env), signal };
  return chosen.saved ? openSaved(requireConfigDir(env), chosen, chosen.saved) : verifyConnection(chosen);
}

/** A client that has not asked the deployment what it is. For enrollment only, which gives a workload the access that discovery needs. */
export async function openUnverified(options: ConnectionOptions, env: NodeJS.ProcessEnv = process.env): Promise<LightspeedClient> {
  const { endpoint, credential, saved } = await chooseConnection(options, env);
  const file = saved?.credentialFile;
  return new LightspeedClient({ endpoint, token: file ? () => readCredential(file) : credential, fetch: redactingFetch() });
}

/** `saved` is set where the saved credential applies. */
async function chooseConnection(options: ConnectionOptions, env: NodeJS.ProcessEnv): Promise<UnverifiedConnection & { saved?: SavedConnection }> {
  if (options.connection !== undefined && options.tokenFile !== undefined) {
    throw new CliError("--connection selects its own credential and cannot be combined with --token-file.");
  }
  const variables = options.connection === undefined ? env : {};
  const url = (options.apiUrl ?? variables.LIGHTSPEED_API_URL) || undefined;
  const { organization } = options;
  // An unset shell variable must not stand for the saved selection.
  for (const flag of ["organization", "universe"] as const) if (options[flag]?.trim() === "") throw new UsageError(`--${flag} must not be empty.`);
  const selection = (saved?: SavedConnection) => {
    const universe = (options.universe ?? variables.LIGHTSPEED_UNIVERSE) || saved?.universe || undefined;
    // A selected universe lies in the selected organization, so another organization drops it unless a flag names it as well.
    return organization === undefined || organization === saved?.organizationId
      ? { organizationId: saved?.organizationId ?? undefined, universe }
      : { organizationId: organization, universe: options.universe || undefined };
  };
  const tokenFile = options.tokenFile ?? variables.LIGHTSPEED_API_TOKEN_FILE;
  const token = variables.LIGHTSPEED_API_TOKEN?.trim() ? parseCredential(variables.LIGHTSPEED_API_TOKEN) : undefined;
  if (token !== undefined && tokenFile !== undefined) throw new CliError("Choose either an API token or an API token file.");
  const credential = tokenFile === undefined ? token : () => readTokenFile(tokenFile);

  if (options.connection !== undefined) requireConfigDir(env);
  const { selected, connections } = await readConnections(env);
  const name = options.connection ?? selected ?? undefined;
  if (name === undefined) {
    if (!url) throw new CliError("No deployment connection. Use `lightspeed connect dev` or `lightspeed connect add`.");
    return { endpoint: deploymentEndpoint(url), credential, ...selection() };
  }
  if (!Object.hasOwn(connections, name)) throw new CliError(`Unknown connection ${name}.`);
  const saved = connections[name]!;
  const savedEndpoint = deploymentEndpoint(saved.endpoint, saved.allowInsecureHttp);
  // The saved permission for plain HTTP covers only the saved endpoint.
  if (url && deploymentEndpoint(url, saved.allowInsecureHttp) !== savedEndpoint) {
    return { endpoint: deploymentEndpoint(url), credential, ...selection() };
  }
  if (credential === undefined && !saved.single && !saved.credentialFile) {
    throw new CliError(`The connection ${name} is logged out. Sign in again with \`lightspeed connect login\`, or choose another with --connection.`);
  }
  return { name, endpoint: savedEndpoint, credential, ...selection(saved), saved: credential === undefined ? saved : undefined };
}

/** The SDK reads and renews saved credentials, and checks discovery against the saved entry. */
async function openSaved(dir: string, { name, endpoint, organizationId, universe: selected, signal }: UnverifiedConnection, saved: SavedConnection): Promise<Connection> {
  if (saved.serverKind === "runtime" && organizationId !== undefined) throw new CliError(NO_ORGANIZATIONS);
  try {
    const client = await createClientFromConnection({ configDir: dir, name, universe: selected, fetch: redactingFetch(signal) });
    const discovery = await client.initialize();
    const universe = selected ?? defaultUniverse(discovery, organizationId);
    // Without a selection the SDK falls back to the saved universe, which --organization may have dropped.
    return { name, endpoint, serverKind: saved.serverKind, credentialKind: saved.credentialKind, organizationId, universe, discovery, client: client.withUniverse(universe) };
  } catch (error) { throw openFailure(error, endpoint); }
}

const NO_ORGANIZATIONS = "A direct runtime connection cannot select a Platform organization.";

export interface UnverifiedConnection {
  name?: string;
  endpoint: string;
  /** A function is called for every request. Absent for a deployment that takes no credentials. */
  credential?: string | (() => Promise<string>);
  /** What the deployment must turn out to be, if already known. */
  serverKind?: ServerKind;
  organizationId?: string;
  universe?: string;
  signal?: AbortSignal;
  /** Says that the credential is a login session, and gets the credential that replaces it when the server renews it. */
  onSessionToken?: (token: string) => void;
}

/** Ask the deployment what it is and what the credential stands for. Neither is inferred from the credential. */
export async function verifyConnection(unverified: UnverifiedConnection): Promise<Connection> {
  const { name, endpoint, credential, organizationId, onSessionToken } = unverified;
  const fetch = redactingFetch(unverified.signal);
  const client = (universe?: string) => new LightspeedClient({ endpoint, token: credential, onSessionToken, universe, fetch });
  let discovery: ConnectionResponse;
  try { discovery = await client().initialize(); }
  catch (error) { throw openFailure(error, endpoint); }
  if (discovery?.contractRevision !== HTTP_CONTRACT_REVISION) throw new CliError("The deployment speaks an HTTP contract revision that this CLI does not support.");
  const serverKind = discovery.runtime;
  if (unverified.serverKind !== undefined && unverified.serverKind !== serverKind) throw new CliError("The connection does not match the kind of the deployment.");
  if (serverKind === "runtime" && organizationId !== undefined) throw new CliError(NO_ORGANIZATIONS);
  const credentialKind = discoveredCredential(discovery, credential !== undefined, onSessionToken !== undefined);
  if (discovery.caller.single === (credential !== undefined)) {
    throw new CliError(credential === undefined ? "The deployment requires a credential." : "The deployment takes no credentials. Connect without one.");
  }
  const universe = unverified.universe ?? defaultUniverse(discovery, organizationId);
  return { name, endpoint, serverKind, credentialKind, organizationId, universe, discovery, client: client(universe) };
}

function discoveredCredential(discovery: ConnectionResponse, authenticated: boolean, session: boolean): CredentialKind {
  if (discovery.runtime === "runtime") return authenticated ? "runtimeToken" : "none";
  if (!authenticated) throw new CliError("This Platform deployment requires authentication. Add a connection with a Platform API key.");
  const kind = platformDetails(discovery)?.credential.kind;
  if (session) {
    if (kind !== "cliSession") throw new CliError("The approved credential is not a login session.");
    return "platformSession";
  }
  switch (kind) {
    case "personalKey": case "serviceUserKey": return "platformApiKey";
    case "federated": return "federated";
    case "cliSession": case "session": throw new CliError("A login session cannot be used as a token. Use a Platform API key.");
    default: throw new CliError("The Platform deployment reported a kind of credential that this CLI does not support.");
  }
}

/** The runtime contract does not describe Platform's part of discovery. */
export function platformDetails(discovery: ConnectionResponse): PlatformDetails | undefined {
  return (discovery as ConnectionResponse & { platform?: PlatformDetails }).platform;
}

/** The suggested universe may lie outside a selected organization, and a deployment workload reaches none. */
function defaultUniverse(discovery: ConnectionResponse, organizationId: string | undefined): string | undefined {
  if (organizationId !== undefined || platformDetails(discovery)?.principal.kind === "deploymentWorkload") return undefined;
  return discovery.defaultUniverse ?? undefined;
}

/** Read again for every request, as mounted tokens rotate. Mounts are often readable by others, so the mode is not checked. */
async function readTokenFile(path: string): Promise<string> {
  let text: string;
  try { text = await readFile(path, "utf8"); }
  catch (error) { throw new CliError(`Cannot read the API token file ${path}: ${errorText(error)}`); }
  return parseCredential(text);
}

/** Node gives up on a server that is silent for five minutes. Joining the parts of a large file can take longer: the server answers once it has read and checked all of it. */
let patient: Promise<NonNullable<RequestInit["dispatcher"]>> | undefined;
const waitsForAnswer = (url: string) => /\/blobs\/[^/]+\/compose$/.test(new URL(url).pathname);
const makePatient = () => patient ??= import("undici").then(({ Agent }) => new Agent({ headersTimeout: 0 }));

/** A deployment or proxy that repeats the credential in an error must not get it printed. */
export const redactingFetch = (signal?: AbortSignal): typeof fetch => async (input, init) => {
  const options = {
    ...init,
    ...(signal ? { signal: AbortSignal.any([signal, ...init?.signal ? [init.signal] : []]) } : {}),
    ...(waitsForAnswer(input instanceof Request ? input.url : String(input)) ? { dispatcher: await makePatient() } : {}),
  };
  const response = await fetch(input, options);
  const credential = new Headers(init?.headers).get("authorization")?.replace(/^Bearer /, "");
  if (response.status < 400 || !credential) return response;
  const { status, statusText, headers } = response;
  return new Response((await response.text()).replaceAll(credential, "[credential redacted]"), { status, statusText, headers });
};

function openFailure(error: unknown, endpoint: string): unknown {
  if (error instanceof CliError || error instanceof LightspeedApiError || !(error instanceof Error)) return error;
  if (!(error instanceof LightspeedTransportError)) return new CliError(error.message, { cause: error });
  // Without a status there was no response; `fetch` hides the reason in the cause of its own error.
  if (error.status !== undefined || !(error.cause instanceof Error)) return error;
  return new CliError(`Cannot reach ${endpoint}: ${errorText(error.cause.cause ?? error.cause)}`, { cause: error });
}

/** The time that `--wait` gives a starting deployment, for one or several requests. */
export interface StartupWait { seconds: number; deadline: number }

export function startupWait(seconds: number): StartupWait {
  return { seconds, deadline: Date.now() + seconds * 1_000 };
}

/**
 * Repeat an idempotent request, such as discovery or enrollment, while the deployment cannot be reached. Its own refusals are final.
 * The request gets a signal that ends it when the time is up.
 */
export async function waitForStartup<T>(wait: StartupWait | undefined, request: (signal?: AbortSignal) => Promise<T>): Promise<T> {
  if (!wait) return request();
  const { seconds, deadline } = wait;
  for (;;) {
    const late = new AbortController();
    const timer = setTimeout(() => late.abort(), deadline - Date.now());
    try { return await request(late.signal); }
    catch (error) { if (!late.signal.aborted && !isStarting(error)) throw error; }
    finally { clearTimeout(timer); }
    await sleep(Math.min(1_000, Math.max(0, deadline - Date.now())));
    if (Date.now() >= deadline) throw new CliError(`The deployment did not become available within ${seconds} seconds.`);
  }
}

/** Nothing answered, or a proxy did on behalf of a server that is not up. */
function isStarting(error: unknown): boolean {
  const failure = error instanceof CliError ? error.cause : error;
  if (!(failure instanceof LightspeedTransportError)) return false;
  return failure.status === undefined ? failure.cause !== undefined : failure.status >= 502 && failure.status <= 504;
}

/** Works with a restricted key and a stale selection: the selection is one half of the identity, and the other is read if permitted. */
export async function universeStatus({ universe: selected, client }: Connection): Promise<UniverseStatus> {
  if (selected === undefined) return {};
  try {
    const { universe: { universeId, handle } } = await client.readUniverse(selected);
    return { universeId, handle };
  } catch (error) {
    return { ...(parseUuid(selected) ? { universeId: selected } : { handle: selected }), unavailableReason: errorText(error) };
  }
}

/** The UUID to save for a selection. A saved handle could come to name another universe. */
export async function resolveUniverse({ client }: Connection, selected: string): Promise<string> {
  const uuid = parseUuid(selected);
  if (uuid) return uuid;
  try { return (await client.readUniverse(selected)).universe.universeId; }
  catch (error) {
    throw new CliError(`Cannot resolve universe ${selected} to save it: ${errorText(error)}. Use its UUID, or pass --universe ${selected} on each command.`, { cause: error });
  }
}

/** The UUID in lowercase with hyphens, or undefined for anything else. */
export function parseUuid(value: string): string | undefined {
  const digits = /^[0-9a-f]{8}(-?)(?:[0-9a-f]{4}\1){3}[0-9a-f]{12}$/i.test(value) ? value.replaceAll("-", "").toLowerCase() : undefined;
  return digits?.replace(/^(.{8})(.{4})(.{4})(.{4})/, "$1-$2-$3-$4-");
}

export function parseJson(text: string): unknown {
  try { return JSON.parse(text) as unknown; } catch { return undefined; }
}

export function isSavedConnection(value: unknown): value is SavedConnection {
  return isRecord(value) && typeof value.endpoint === "string" && typeof value.single === "boolean" &&
    typeof value.credentialKind === "string" && typeof value.serverKind === "string" &&
    [value.organizationId, value.credentialFile, value.universe].every(field => field == null || typeof field === "string") &&
    [value.allowInsecureHttp, value.ownedCredential].every(field => field === undefined || typeof field === "boolean");
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function errorCode(error: unknown): unknown {
  return isRecord(error) ? error.code : undefined;
}

function errorText(error: unknown): string {
  if (!(error instanceof Error)) return String(error);
  // Connecting to a name with several addresses fails with an AggregateError that has no message.
  return error.message || String(errorCode(error) ?? error.name);
}
