import { existsSync } from "node:fs";
import { lstat, readdir } from "node:fs/promises";
import { dirname, resolve } from "node:path";
import { text } from "node:stream/consumers";
import { isDeepStrictEqual } from "node:util";
import {
  LightspeedApiError, type AgentProfile, type AgentProfileInput, type EnvironmentView, type InlineAgentProfile, type LightspeedClient, type WorkspaceAttachment,
} from "@lightspeed-ai/sdk";
import { errorText } from "../chat/session.js";
import { scanDirectory, uploadDirectory } from "../files/index.js";
import { CliError, type Host } from "../output.js";
import { loadApiSchema, type Schema } from "./api-schema.js";
import { checkProfileId } from "./profile.js";
import { readTextFile } from "./shared.js";

/** A local folder that becomes a workspace, or a read-only snapshot, of the profile. */
interface LocalFolder { path: string; linkPath: string; mode?: "workspace" | "snapshot"; workspaceId?: string | null }
interface Provision { vfs?: LocalFolder[]; validate?: { workspaces?: boolean | null; mcp?: boolean | null; environments?: boolean | null } }
interface ImportDocument { profile: AgentProfileInput; folders: LocalFolder[]; validate: NonNullable<Provision["validate"]> }
export interface ImportBatch { documents: ImportDocument[]; /** The source was a list, so the results are one as well. */ list: boolean }
export interface Report { notes: string[]; warnings: string[]; errors: string[] }

const flag: Schema = { type: ["boolean", "null"] };
const PROVISION: Schema = {
  type: ["object", "null"],
  properties: {
    vfs: { type: "array", items: {
      type: "object", required: ["path", "linkPath"],
      properties: { path: { type: "string" }, linkPath: { type: "string" }, mode: { enum: ["workspace", "snapshot"] }, workspaceId: { type: ["string", "null"] } },
    } },
    validate: { type: "object", properties: { workspaces: flag, mcp: flag, environments: flag } },
  },
};

/** JSON from a file, from standard input for `-`, or given as the argument itself. Its relative paths start at `directory`. */
async function readJson(source: string, host: Host): Promise<{ value: unknown; directory: string }> {
  const file = source === "-" ? undefined : resolve(host.cwd(), source);
  const isFile = file !== undefined && existsSync(file);
  const contents = isFile ? await readTextFile(file, host) : source === "-" ? await text(host.stdin) : source;
  try { return { value: JSON.parse(contents), directory: isFile ? dirname(file) : host.cwd() }; }
  catch (error) { throw new CliError(`${isFile ? file : source === "-" ? "Standard input" : "The argument names no file and"} is not valid JSON: ${errorText(error)}`); }
}

export async function readInlineProfile(source: string, host: Host): Promise<InlineAgentProfile> {
  const { value } = await readJson(source, host);
  (await loadApiSchema()).check(value, { $ref: "InlineAgentProfile" }, "The profile");
  return value as InlineAgentProfile;
}

/** Read and check the whole document, so that a mistake in the last profile stops the import before the first one. */
export async function readImport(source: string, host: Host): Promise<ImportBatch> {
  const { value, directory } = await readJson(source, host);
  const list = Array.isArray(value);
  const items: unknown[] = list ? value : [value];
  if (!items.length) throw new CliError("The document holds no profile.");
  const schema = await loadApiSchema();
  const documents = items.map((item, index): ImportDocument => {
    const what = list ? `Profile ${index + 1}` : "The profile";
    schema.check(item, { type: "object" }, what);
    const { provision, ...profile } = item as AgentProfileInput & { provision?: Provision | null };
    schema.check(provision ?? null, PROVISION, `${what}'s provision`);
    if (provision?.vfs?.some(({ path }) => !path)) throw new CliError(`${what}'s provision has a folder with an empty path.`);
    schema.check(profile, { $ref: "AgentProfileInput" }, what);
    checkProfileId(profile.profileId);
    return { profile, folders: (provision?.vfs ?? []).map(folder => ({ ...folder, path: resolve(directory, folder.path) })), validate: provision?.validate ?? {} };
  });
  const ids = documents.map(({ profile }) => profile.profileId);
  const repeated = ids.find((id, index) => ids.indexOf(id) !== index);
  if (repeated) throw new CliError(`The document has profile ${repeated} twice.`);
  return { documents, list };
}

/** Upload the folders, check what the profiles refer to, and write the profiles only when all of that worked. */
export async function importProfiles(client: LightspeedClient, batch: ImportBatch, check: boolean, print: (report: Report) => void): Promise<AgentProfile[]> {
  const accept = (report: Report) => {
    print(report);
    if (report.errors.length) throw new CliError(`No profile was written. The check found ${report.errors.length} error(s).`);
  };
  accept(await eachProfile(batch, checkFolders));
  refuseSharedWorkspaces(batch);
  const scans = [];
  for (const { profile, folders } of batch.documents) for (const folder of folders) scans.push({ profile, folder, scan: await scanDirectory(folder.path) });
  print({ notes: [], warnings: scans.flatMap(({ scan }) => scan.warnings.map(({ path, message }) => `${path}: ${message}`)), errors: [] });
  for (const { profile, folder, scan } of scans) await provision(client, profile, folder, (await uploadDirectory(client, scan)).snapshotRef);
  if (check) accept(await validateProfiles(client, batch, true));
  const imported: AgentProfile[] = [];
  for (const { profile } of batch.documents) {
    try { imported.push(await putProfile(client, profile)); }
    catch (error) { throw new CliError(`Cannot import profile ${profile.profileId}: ${errorText(error)}`, { cause: error }); }
  }
  return imported;
}

/** `provisioned` says that the attachments already point at what the local folders became. */
export function validateProfiles(client: LightspeedClient, batch: ImportBatch, provisioned: boolean): Promise<Report> {
  refuseSharedWorkspaces(batch);
  return eachProfile(batch, async (document, report) => {
    const { profile: { config }, folders, validate } = document;
    if (!provisioned) await checkFolders(document, report);
    const { vfs, mcp, environments } = config?.features ?? {};
    const local = new Set(provisioned ? [] : folders.map(({ linkPath }) => linkPath));
    if (validate.workspaces ?? true) for (const attachment of vfs?.workspaces ?? []) if (!local.has(attachment.path)) await checkAttachment(client, attachment, report);
    if (validate.mcp ?? true) {
      for (const { serverId } of mcp?.servers ?? []) {
        await client.readMcpServer(serverId).catch(error => report.errors.push(`MCP server ${serverId} is not registered: ${errorText(error)}`));
      }
    }
    // An inherited environment comes from the session that delegates, so there is nothing to look up.
    const environmentIds = (environments?.environments ?? []).flatMap(({ inherit, environmentId }) => inherit || !environmentId ? [] : [environmentId]);
    if ((validate.environments ?? true) && environmentIds.length) await checkEnvironments(client, environmentIds, report);
  });
}

async function eachProfile({ documents, list }: ImportBatch, check: (document: ImportDocument, report: Report) => Promise<void>): Promise<Report> {
  const all: Report = { notes: [], warnings: [], errors: [] };
  for (const document of documents) {
    const report: Report = { notes: [], warnings: [], errors: [] };
    await check(document, report);
    for (const kind of ["notes", "warnings", "errors"] as const) all[kind].push(...report[kind].map(message => list ? `profile ${document.profile.profileId}: ${message}` : message));
  }
  return all;
}

async function checkFolders({ profile, folders }: ImportDocument, { errors }: Report): Promise<void> {
  if (folders.length && !profile.config?.features?.vfs) errors.push("provision.vfs needs config.features.vfs, which gives the profile its files");
  const linkPaths = folders.map(({ linkPath }) => linkPath);
  for (const [index, { path, linkPath }] of folders.entries()) {
    if (linkPaths.indexOf(linkPath) !== index) errors.push(`provision.vfs has linkPath ${linkPath} twice`);
    try {
      const found = await lstat(path);
      if (found.isSymbolicLink()) errors.push(`provision.vfs path ${path} must not be a symbolic link`);
      else if (!found.isDirectory()) errors.push(`provision.vfs path ${path} must be a folder`);
      else await readdir(path);
    } catch (error) { errors.push(`provision.vfs path ${path} cannot be read: ${errorText(error)}`); }
  }
}

/** The workspace that a folder becomes. */
function workspaceOf(profile: AgentProfileInput, { linkPath, workspaceId }: LocalFolder): string {
  const existing = profile.config?.features?.vfs?.workspaces?.find(({ path }) => path === linkPath);
  return workspaceId ?? existing?.workspaceId ?? `profile_${profile.profileId}_${linkPath.replace(/[^A-Za-z0-9_.:-]/g, "_").replace(/^_+|_+$/g, "") || "link"}`;
}

/** Two folders in one workspace would replace each other. A generated ID can be the same for paths such as `/docs/x` and `/docs_x`. */
function refuseSharedWorkspaces({ documents }: ImportBatch): void {
  const seen = new Map<string, string>();
  for (const { profile, folders } of documents) for (const folder of folders) {
    if (folder.mode === "snapshot") continue;
    const id = workspaceOf(profile, folder);
    const other = seen.get(id);
    if (other !== undefined && other !== folder.path) throw new CliError(`${other} and ${folder.path} would both become the workspace ${id}. Give one of them another workspaceId.`);
    seen.set(id, folder.path);
  }
}

/** Point the profile at a folder's snapshot, through a workspace unless it asks for the snapshot itself. */
async function provision(client: LightspeedClient, profile: AgentProfileInput, folder: LocalFolder, snapshotRef: string): Promise<void> {
  const { linkPath, mode = "workspace" } = folder;
  const vfs = profile.config!.features!.vfs!;
  const existing = vfs.workspaces?.find(({ path }) => path === linkPath);
  let target: Pick<WorkspaceAttachment, "workspaceId" | "snapshotRef"> = { snapshotRef };
  if (mode === "workspace") {
    const id = workspaceOf(profile, folder);
    await putWorkspace(client, id, snapshotRef);
    target = { workspaceId: id };
  }
  const access = mode === "workspace" ? existing?.access ?? "edit" : existing && existing.access !== "edit" ? existing.access : "read";
  const attachment: WorkspaceAttachment = { path: linkPath, access, ...target };
  vfs.workspaces = existing ? vfs.workspaces!.map(item => item === existing ? attachment : item) : [...vfs.workspaces ?? [], attachment];
}

async function putWorkspace(client: LightspeedClient, workspaceId: string, snapshotRef: string): Promise<void> {
  const current = await unlessMissing(client.readWorkspace(workspaceId));
  if (!current) await client.createWorkspace({ workspaceId, snapshotRef });
  else if (current.workspace.headSnapshotRef !== snapshotRef) await client.updateWorkspace(workspaceId, { expectedRevision: current.workspace.revision, snapshotRef });
}

/** Leaves a profile that already has this content alone, because each write makes a revision that bots apply again. */
async function putProfile(client: LightspeedClient, profile: AgentProfileInput): Promise<AgentProfile> {
  const current = (await unlessMissing(client.readProfile(profile.profileId)))?.profile;
  if (current) {
    const { canonical } = await loadApiSchema();
    const { revision: _revision, createdAtMs: _created, updatedAtMs: _updated, ...stored } = current;
    if (isDeepStrictEqual(canonical(stored, { $ref: "AgentProfileInput" }), canonical(profile, { $ref: "AgentProfileInput" }))) return current;
  }
  return (await client.putProfile({ profile, expectedRevision: current?.revision })).profile;
}

async function checkAttachment(client: LightspeedClient, { path, workspaceId, snapshotRef }: WorkspaceAttachment, { errors }: Report): Promise<void> {
  try {
    if (workspaceId) await client.readWorkspace(workspaceId);
    else if (snapshotRef) await client.readSnapshot(snapshotRef);
    else errors.push(`workspace attachment ${path} names neither a workspaceId nor a snapshotRef`);
  } catch (error) {
    errors.push(`workspace attachment ${path} refers to ${workspaceId ? `workspace ${workspaceId}` : `snapshot ${snapshotRef}`}, which cannot be read: ${errorText(error)}`);
  }
}

async function checkEnvironments(client: LightspeedClient, environmentIds: string[], report: Report): Promise<void> {
  let providers: Set<string>;
  try { providers = new Set((await client.listAvailableEnvironmentProviders()).providers.map(({ providerId }) => providerId)); }
  catch (error) { report.errors.push(`cannot list the environment providers: ${errorText(error)}`); return; }
  for (const environmentId of environmentIds) {
    try { describeEnvironment((await client.readEnvironment(environmentId)).environment, providers, report); }
    catch (error) { report.errors.push(`environment ${environmentId} cannot be read: ${errorText(error)}`); }
  }
}

export function describeEnvironment({ environmentId, state, status, source }: EnvironmentView, providers: ReadonlySet<string>, { notes, warnings, errors }: Report): void {
  const name = `environment ${environmentId}`;
  if (["closing", "closed", "failed"].includes(state)) errors.push(`${name} is ${state}; a session cannot use the profile until it names an open environment`);
  else if (state === "provisioning") warnings.push(`${name} is still provisioning`);
  else if (["paused", "suspended", "stopped"].includes(status)) notes.push(`${name} is ${status}; it wakes on use`);
  else if (status === "unknown") warnings.push(`${name} is open, but its provider could not tell its status`);
  else if (status === "away") {
    const key = source.type === "registered" ? source.identityMode : undefined;
    warnings.push(`${name}: daemon disconnected${key === "persistent" ? " (persistent key); uses wait up to two minutes for it to reconnect"
      : key === "ephemeral" ? " (ephemeral key); uses are refused, and it closes unless the daemon reconnects within the key's grace" : ""}`);
  }
  if (source.type === "external") warnings.push(`${name} is external: it has no power control, so it cannot pause or stop while idle`);
  if (source.type === "provisioned" && !providers.has(source.providerId)) warnings.push(`${name}: provider ${source.providerId} is not available to this universe`);
}

async function unlessMissing<T>(request: Promise<T>): Promise<T | undefined> {
  try { return await request; }
  catch (error) {
    if (error instanceof LightspeedApiError && error.kind === "notFound") return undefined;
    throw error;
  }
}
