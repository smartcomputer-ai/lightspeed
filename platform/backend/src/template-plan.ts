import { createHash } from "node:crypto";
import {
  manifestsEqual, workspaceManifest,
  type TemplateContent, type TemplateEntryOutcome, type TemplateFile, type TemplateManifest, type TemplatePlan, type TemplateResourceKind,
  type TemplateWorkspaceContents, type VaultRuleMode, type VaultRuleScope,
} from "@lightspeed-ai/platform-shared";
import { ruleReaches, SCOPE_RANK, type ManagedUniverse } from "./universe-reach.js";

/// The deterministic part of universe templates: hashing, where a template
/// applies, and what an apply does with each entry. No database or runtime
/// access happens here.

/// The sections a template writes, in the order an apply writes them; a
/// removal goes in the reverse order. Shared vaults are attached before any
/// of them.
export const TEMPLATE_SECTIONS = ["credentials", "modelDefaults", "mcpServers", "workspaces", "profiles"] as const;
export type TemplateSection = typeof TEMPLATE_SECTIONS[number];
/// Everything a template applies: its sections and the shared vaults it
/// attaches. This is what the content hash covers.
const APPLIED_SECTIONS = ["vaults", ...TEMPLATE_SECTIONS] as const;
export type TemplateSections = Pick<TemplateContent, typeof APPLIED_SECTIONS[number]>;
export const MODEL_DEFAULT_SLOTS = ["agentRun", "speechToText"] as const;

const SECTION_KIND: Readonly<Record<TemplateSection, TemplateResourceKind>> = { credentials: "credential", modelDefaults: "modelDefault", mcpServers: "mcpServer", workspaces: "workspace", profiles: "profile" };
export const ID_FIELD: Readonly<Record<Exclude<TemplateResourceKind, "modelDefault">, string>> = { credential: "credentialId", mcpServer: "serverId", profile: "profileId", workspace: "workspaceId" };
export const KIND_NAME: Readonly<Record<TemplateResourceKind, string>> = { credential: "credential", modelDefault: "model default", mcpServer: "MCP server", profile: "profile", workspace: "workspace" };
/// The order a removal takes, the reverse of the apply order: what uses a
/// resource goes before it.
export const REMOVAL_ORDER: readonly TemplateResourceKind[] = ["profile", "workspace", "mcpServer", "modelDefault", "credential"];

/// How a universe document's install is named wherever an owner is shown,
/// instead of its internal handle.
export const DOCUMENT_OWNER = "the universe document";

/// The internal handle of a universe's document install. The public handle
/// schema refuses `:`, so no template can take it.
export function documentHandle(universeId: string): string {
  return `universe-document:${universeId}`;
}

/// An owner as a phrase: "the universe document", or "the template <handle>".
export function ownerPhrase(name: string): string {
  return name === DOCUMENT_OWNER ? DOCUMENT_OWNER : `the template ${name}`;
}

/// The kinds whose section a universe document leaves out. The document
/// does not manage them: an apply releases its ownership rows of these
/// kinds and leaves the resources. Model defaults are present when the
/// `modelDefaults` key is, even empty.
export function absentKinds(content: Partial<TemplateContent>): Set<TemplateResourceKind> {
  return new Set(TEMPLATE_SECTIONS.filter(section => content[section] === undefined).map(section => SECTION_KIND[section]));
}

/// The step of a staged universe document apply: `credentials` only, or the
/// `rest`. Without one the whole document is applied.
export type ApplyStage = "credentials" | "rest";

/// The entries a stage writes.
export function stageEntries(entries: readonly TemplateEntry[], stage: ApplyStage | undefined): TemplateEntry[] {
  return stage === undefined ? [...entries] : entries.filter(entry => (entry.kind === "credential") === (stage === "credentials"));
}

/// JSON with every object's keys sorted, recursively, and undefined members
/// left out: equal documents give equal text whatever their key order.
export function canonicalJson(value: unknown): string {
  if (value === null || typeof value !== "object") return JSON.stringify(value) ?? "null";
  if (Array.isArray(value)) return `[${value.map(item => item === undefined ? "null" : canonicalJson(item)).join(",")}]`;
  const members = Object.keys(value).sort().filter(key => (value as Record<string, unknown>)[key] !== undefined)
    .map(key => `${JSON.stringify(key)}:${canonicalJson((value as Record<string, unknown>)[key])}`);
  return `{${members.join(",")}}`;
}

export function sha256(text: string): string {
  return createHash("sha256").update(text).digest("hex");
}

/// The sections present in a template's content, shared vaults included;
/// everything else (display name, description, tags, metadata) is not part
/// of what is applied.
export function templateSections(content: Partial<TemplateContent>): TemplateSections {
  const sections: Record<string, unknown> = {};
  for (const section of APPLIED_SECTIONS) if (content[section] !== undefined) sections[section] = content[section];
  return sections as TemplateSections;
}

/// What a link compares against: the SHA-256 of the sections' canonical JSON.
export function contentHash(content: Partial<TemplateContent>): string {
  return sha256(canonicalJson(templateSections(content)));
}

/// One resource a template writes. A model default's id is its slot and its
/// body the model. A workspace's body is its declaration, files included.
export interface TemplateEntry {
  kind: TemplateResourceKind;
  resourceId: string;
  body: Record<string, unknown>;
  hash: string;
}

/// The key of an entry or an ownership row: kind and id.
export function entryKey(item: { kind: string; resourceId: string }): string {
  return `${item.kind}:${item.resourceId}`;
}

/// Every entry, in apply order: sections in dependency order, document order
/// within a section, and model default slots in their fixed order.
export function templateEntries(content: Partial<TemplateContent>): TemplateEntry[] {
  const entries: TemplateEntry[] = [];
  const add = (kind: TemplateResourceKind, resourceId: string, body: Record<string, unknown>) => entries.push({ kind, resourceId, body, hash: entryHash(kind, body) });
  for (const section of TEMPLATE_SECTIONS) {
    const kind = SECTION_KIND[section];
    if (section === "modelDefaults") {
      for (const slot of MODEL_DEFAULT_SLOTS) { const model = content.modelDefaults?.[slot]; if (model) add(kind, slot, model); }
      continue;
    }
    for (const body of (content[section] ?? []) as ReadonlyArray<Record<string, unknown>>) add(kind, String(body[ID_FIELD[kind as keyof typeof ID_FIELD]]), body);
  }
  return entries;
}

/// The hash an ownership row records for an entry. A workspace's starts
/// with its contents, so that a row says whether the workspace was managed
/// or open when it was last written, after its declaration is gone.
function entryHash(kind: TemplateResourceKind, body: Record<string, unknown>): string {
  const hash = sha256(canonicalJson(body));
  return kind === "workspace" ? `${workspaceContents(body)}:${hash}` : hash;
}

/// Whether an ownership row's workspace was managed or open when it was last
/// written; undefined for a claim not confirmed yet.
export function rowContents(row: Pick<OwnershipRow, "entryHash">): TemplateWorkspaceContents | undefined {
  return row.entryHash?.startsWith("managed:") ? "managed" : row.entryHash?.startsWith("open:") ? "open" : undefined;
}

/// What removing an owner's row does: a workspace that was managed when last
/// written, and that the owner does not now declare open, is removed with
/// everything in it; any other workspace is released and stays as an
/// ordinary one. Every other kind is removed.
export function removalOf(row: Pick<OwnershipRow, "kind" | "resourceId" | "entryHash">, content: unknown): "remove" | "release" {
  if (row.kind !== "workspace") return "remove";
  return rowContents(row) === "managed" && declaredContents(content, row.resourceId) !== "open" ? "remove" : "release";
}

/// What a workspace declaration does with the workspace's contents; `open`
/// when it does not say.
export function workspaceContents(declaration: unknown): TemplateWorkspaceContents {
  return (declaration as { contents?: unknown } | null | undefined)?.contents === "managed" ? "managed" : "open";
}

/// How a stored template or document content declares a workspace, or
/// undefined when it does not declare it (any more).
export function declaredContents(content: unknown, workspaceId: string): TemplateWorkspaceContents | undefined {
  const workspaces = (content as { workspaces?: unknown } | null | undefined)?.workspaces;
  if (!Array.isArray(workspaces)) return undefined;
  const declaration: unknown = workspaces.find(workspace => (workspace as { workspaceId?: unknown } | null)?.workspaceId === workspaceId);
  return declaration ? workspaceContents(declaration) : undefined;
}

/// The workspace ids a profile's configuration attaches with `edit`.
export function editAttachments(config: unknown): string[] {
  const workspaces = (config as { features?: { vfs?: { workspaces?: unknown } | null } | null } | null | undefined)?.features?.vfs?.workspaces;
  if (!Array.isArray(workspaces)) return [];
  return workspaces.flatMap(attachment => {
    const { access, workspaceId } = (attachment ?? {}) as { access?: unknown; workspaceId?: unknown };
    return access === "edit" && typeof workspaceId === "string" && workspaceId ? [workspaceId] : [];
  });
}

/// The refusal of a profile that attaches a managed workspace with `edit`.
export function managedEditMessage(workspaceId: string): string {
  return `attaches the managed workspace ${workspaceId} with edit; managed workspaces are read-only`;
}

/// The shared vaults a template lists, as it writes them.
export function templateVaults(content: Partial<TemplateContent>): string[] {
  return content.vaults ?? [];
}

/// Entries across all sections: each model default slot and each workspace
/// counts as one; a vault does not.
export function entryCount(content: Partial<TemplateContent>): number {
  return templateEntries(content).length;
}

// --- where a template applies --------------------------------------------------

export interface TemplateRule {
  templateId: string;
  scope: VaultRuleScope;
  organizationId: string | null;
  mode: VaultRuleMode;
  takeOver: boolean;
  /// Hand the template out as a copy rather than installing it.
  starter: boolean;
}

export interface TemplateChoice {
  universeId: string;
  templateId: string;
  takeOver: boolean;
}

/// A template that a rule offers or requires for one universe.
export interface TemplateReach {
  templateId: string;
  mode: VaultRuleMode;
  /// The most specific scope among the rules of the winning mode.
  scope: VaultRuleScope;
  /// Whether the universe is linked: always when required, when chosen when offered.
  linked: boolean;
  /// For a required template the winning rule's setting, for an offered one
  /// the choice's; never for a starter.
  takeOver: boolean;
  /// The winning rule's way of applying: a copy, or a managed install.
  starter: boolean;
  /// The universe's own document install, applied before every template.
  document?: boolean;
}

/// The reach of a universe's document install: always linked, required, and
/// taking over what it names, unless it is a starter.
export function documentReach(templateId: string, starter: boolean): TemplateReach {
  return { templateId, mode: "required", scope: "organization", linked: true, takeOver: !starter, starter, document: true };
}

/// The templates `rules` offer or require for a universe, linked or not,
/// with its own `choices`. Required beats offered; within a mode the most
/// specific scope wins, and that rule decides whether the template is
/// installed or copied. A choice of a template not offered is ignored.
export function templateReach(rules: readonly TemplateRule[], choices: readonly Pick<TemplateChoice, "templateId" | "takeOver">[], universe: Pick<ManagedUniverse, "organizationId" | "personal">): Map<string, TemplateReach> {
  const winners = new Map<string, TemplateRule>();
  for (const rule of rules) {
    if (!ruleReaches(rule, universe)) continue;
    const current = winners.get(rule.templateId);
    if (!current || (rule.mode !== current.mode ? rule.mode === "required" : SCOPE_RANK[rule.scope] < SCOPE_RANK[current.scope])) winners.set(rule.templateId, rule);
  }
  const reach = new Map<string, TemplateReach>();
  for (const [templateId, rule] of winners) {
    const choice = choices.find(candidate => candidate.templateId === templateId);
    const starter = rule.starter;
    reach.set(templateId, rule.mode === "required"
      ? { templateId, mode: "required", scope: rule.scope, linked: true, takeOver: rule.takeOver && !starter, starter }
      : { templateId, mode: "offered", scope: rule.scope, linked: choice !== undefined, takeOver: !starter && (choice?.takeOver ?? false), starter });
  }
  return reach;
}

/// The linked templates of a universe in the order they are applied: the
/// universe's document first, so that it wins the ids it names, then
/// required ones by scope (organization, personal organizations,
/// deployment), then chosen ones, each by handle.
export function linkOrder(reach: Iterable<TemplateReach>, handleOf: (templateId: string) => string): TemplateReach[] {
  const rank = (entry: TemplateReach) => entry.document ? -1 : entry.mode === "required" ? SCOPE_RANK[entry.scope] : 3;
  return [...reach].filter(entry => entry.linked).sort((a, b) => rank(a) - rank(b) || compare(handleOf(a.templateId), handleOf(b.templateId)) || compare(a.templateId, b.templateId));
}

function compare(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

// --- what an apply does with an entry -----------------------------------------

/// A resource as the universe has it. `revision` is the runtime's for MCP
/// servers, profiles and workspaces; `value` is a model default's model, an
/// MCP server's or a credential's view, or a workspace's `LiveWorkspace`.
export interface LiveResource {
  revision: number | null;
  value?: unknown;
}

/// What the universe's workspace list says of one workspace.
export interface LiveWorkspace {
  displayName: string | null;
  headSnapshotRef: string;
}

/// What the universe has of each kind an entry names, by id, and the head
/// manifests of the workspaces read in full: those declared managed.
export interface LiveState extends Record<TemplateResourceKind, Map<string, LiveResource>> {
  heads: Map<string, TemplateManifest>;
}

/// A row of the ownership record.
export interface OwnershipRow {
  kind: TemplateResourceKind;
  resourceId: string;
  templateId: string;
  entryHash: string | null;
  revision: number | null;
}

export type EntryAction = "create" | "update" | "unchanged" | "takeOver" | "skip";

export interface EntryDecision {
  action: EntryAction;
  /// Write the entry to the runtime.
  write: boolean;
  /// Record the id as this template's before writing: no row holds it yet.
  claim: boolean;
  /// For a skipped entry: the template that holds the id, or null for a
  /// resource no template owns.
  heldByTemplate?: string | null;
  /// A resource the template owns was changed outside the Platform since the
  /// template last wrote it.
  localEdit?: boolean;
  /// A managed workspace's head is replaced while it holds files the owner
  /// did not write: what was written into an open workspace, for one.
  replacesContents?: boolean;
}

/// What an apply does with one entry, from the ownership record and what the
/// universe has. The template wins over its own resources; an id held by a
/// resource it does not own is skipped unless the link takes over, and one
/// another template owns is always skipped. An unchanged MCP server or
/// profile (same entry, same revision) and a model default that already has
/// the template's model are not written; a credential has no revision and is
/// written each time, which changes nothing when it matches. A credential
/// whose settings no longer match the entry the template last wrote was
/// edited outside the Platform. A workspace is decided by `decideWorkspace`
/// once it is the template's; `head` is its head manifest, read for a
/// managed one, and `declared` the manifest its files make (see there).
export function decideEntry(entry: TemplateEntry, row: OwnershipRow | undefined, live: LiveResource | undefined, templateId: string, takeOver: boolean, handleOf: (templateId: string) => string, head?: TemplateManifest, declared?: TemplateManifest | null): EntryDecision {
  if (row && row.templateId !== templateId) return { action: "skip", write: false, claim: false, heldByTemplate: handleOf(row.templateId) };
  if (!row) {
    if (!live) return { action: "create", write: true, claim: true };
    if (takeOver) return { action: "takeOver", write: true, claim: true };
    return { action: "skip", write: false, claim: false, heldByTemplate: null };
  }
  if (!live) return { action: "create", write: true, claim: false };
  const sameEntry = row.entryHash === entry.hash;
  switch (entry.kind) {
    case "workspace": return decideWorkspace(entry, row, live, head, declared);
    case "modelDefault":
      if (canonicalJson(live.value) === canonicalJson(entry.body)) return { action: "unchanged", write: false, claim: false };
      return { action: "update", write: true, claim: false, localEdit: sameEntry };
    case "credential": {
      const edited = sameEntry && live.value !== undefined && !credentialMatches(entry.body, live.value);
      return { action: sameEntry && !edited ? "unchanged" : "update", write: true, claim: false, ...(edited ? { localEdit: true } : {}) };
    }
    default: {
      const edited = row.revision !== null && live.revision !== row.revision;
      if (sameEntry && !edited && row.revision !== null) return { action: "unchanged", write: false, claim: false };
      return { action: "update", write: true, claim: false, localEdit: edited && !(entry.kind === "mcpServer" && onlySignedIn(entry.body, live.value)) };
    }
  }
}

/// What an apply does with a workspace the template already owns and the
/// universe has. A managed one whose head differs from its files (by names,
/// blob refs, sizes and executable bits) gets the head replaced; a head that
/// moved since the template last wrote it is a local edit when the
/// declaration is unchanged, and otherwise holds files the owner did not
/// write, such as an open workspace switched to managed. An open one is
/// never written but for its name. Either is renamed when it declares a
/// name the workspace does not have. `files` is the manifest the declared
/// files make, read from where its snapshot is kept; without it, files given
/// inline make it, and a snapshot that could not be read (a dry run before
/// the upload) differs.
export function decideWorkspace(entry: TemplateEntry, row: OwnershipRow, live: LiveResource, head: TemplateManifest | undefined, files?: TemplateManifest | null): EntryDecision {
  const declared = entry.body as { displayName?: string | null; files?: TemplateFile[]; snapshotRef?: string; contents?: TemplateWorkspaceContents };
  const renamed = typeof declared.displayName === "string" && declared.displayName !== ((live.value as LiveWorkspace | undefined)?.displayName ?? null);
  const wanted = files !== undefined ? files : declared.snapshotRef === undefined ? workspaceManifest(declared.files) : null;
  const same = workspaceContents(declared) === "open" || (head !== undefined && wanted !== null && manifestsEqual(head, wanted));
  if (same && !renamed) return { action: "unchanged", write: false, claim: false };
  const moved = !same && row.revision !== null && live.revision !== row.revision;
  return { action: "update", write: true, claim: false, ...(moved && row.entryHash === entry.hash ? { localEdit: true } : {}), ...(moved && row.entryHash !== entry.hash ? { replacesContents: true } : {}) };
}

/// What a starter copy does with one entry: an id that is free is created;
/// one that is taken, or that another template manages, is left alone and
/// reported as present. A workspace that exists is left as it is.
export function decideCopy(entry: TemplateEntry, rows: readonly OwnershipRow[], live: LiveState, handleOf: (templateId: string) => string): { action: "create" | "present"; heldByTemplate?: string } {
  const held = rows.find(row => row.kind === entry.kind && row.resourceId === entry.resourceId);
  if (held) return { action: "present", heldByTemplate: handleOf(held.templateId) };
  return { action: live[entry.kind].has(entry.resourceId) ? "present" : "create" };
}

/// Whether a live MCP server differs from the entry only by what a sign-in
/// changed: it has the entry's value, with the sign-in carried over, in every
/// field the entry names. A sign-in bumps the revision without changing what
/// the template declares; that is not a local edit. Disabling the server is
/// one, unless the entry disables it too.
function onlySignedIn(body: Record<string, unknown>, live: unknown): boolean {
  if (!live || typeof live !== "object") return false;
  const carried = withCarriedSignIn(body, live);
  if ((live as { status?: unknown }).status === "disabled" && carried.status !== "disabled") return false;
  return Object.entries(carried).every(([field, value]) => canonicalJson(value) === canonicalJson((live as Record<string, unknown>)[field]));
}

/// The settings a credential entry replaces on every write: an absent field
/// is unset. Its exposure and provider are fixed when it is created, and its
/// secret is never in a template, so neither is a local edit. The expiry
/// belongs to the secret: a member sets it with the value, and an apply
/// keeps it.
const CREDENTIAL_SETTINGS = ["audience", "displayName", "metadata", "scopes", "subjectHint"] as const;

/// Whether a live credential has the entry's value for every setting the
/// entry controls. Null, an empty list and an empty object all mean unset.
export function credentialMatches(body: Record<string, unknown>, live: unknown): boolean {
  if (!live || typeof live !== "object") return false;
  const setting = (value: unknown) => value === null || value === undefined || (Array.isArray(value) && !value.length) || (typeof value === "object" && !Array.isArray(value) && !Object.keys(value).length) ? null : value;
  return CREDENTIAL_SETTINGS.every(field => canonicalJson(setting(body[field])) === canonicalJson(setting((live as Record<string, unknown>)[field])));
}

/// The rows of this template whose ids the template no longer declares:
/// their resources are removed (or an open workspace released) at the next
/// apply.
export function droppedRows<T extends OwnershipRow>(rows: readonly T[], entries: readonly TemplateEntry[], templateId: string): T[] {
  const kept = new Set(entries.map(entryKey));
  return rows.filter(row => row.templateId === templateId && !kept.has(entryKey(row)));
}

/// Rows in the order their resources are removed: by `REMOVAL_ORDER`, then
/// by id.
export function inRemovalOrder<T extends Pick<OwnershipRow, "kind" | "resourceId">>(rows: readonly T[]): T[] {
  return [...rows].sort((a, b) => REMOVAL_ORDER.indexOf(a.kind) - REMOVAL_ORDER.indexOf(b.kind) || compare(a.resourceId, b.resourceId));
}

const OAUTH_POLICIES: ReadonlySet<unknown> = new Set(["optionalOAuth", "requiredOAuth"]);

/// An MCP server entry as it is written over a live server. A put replaces
/// the whole record, including the credential a sign-in bound. When the
/// entry signs in by OAuth, names no credential, and still names the server
/// URL and OAuth resource the sign-in was for, the live server's credential
/// is carried over, so that applying a template again does not sign anyone
/// out; a token is never carried to another server. Only what the sign-in
/// produced is carried: the entry's status when it names one other than
/// `needsAuthConfig` (which the sign-in resolved), else the live status
/// unless it is `disabled`, which the template does not declare. A required
/// sign-in that has not happened yet is written as `needsAuthConfig`, the
/// only status under which the runtime accepts such a server without a
/// credential, unless the entry names another inactive status.
export function withCarriedSignIn(body: Record<string, unknown>, live: unknown): Record<string, unknown> {
  const server = live as { credential?: unknown; status?: unknown; serverUrl?: unknown; authPolicy?: { resource?: unknown } | null } | undefined;
  const policy = body.authPolicy as { type?: unknown; resource?: unknown } | undefined;
  if (!OAUTH_POLICIES.has(policy?.type) || (body.credential !== undefined && body.credential !== null)) return body;
  if (!server?.credential || body.serverUrl !== server.serverUrl || policy?.resource !== server.authPolicy?.resource) {
    return policy?.type === "requiredOAuth" && (body.status === undefined || body.status === "active") ? { ...body, status: "needsAuthConfig" } : body;
  }
  const status = body.status !== undefined && body.status !== "needsAuthConfig" ? body.status : (server.status === "disabled" ? undefined : server.status);
  return { ...body, credential: server.credential, ...(status === undefined ? {} : { status }) };
}

/// A link's status after an install's apply: incomplete when an entry was
/// skipped or failed. A starter copy is `copied` whatever its entries did.
export function linkStatus(entries: readonly Pick<TemplateEntryOutcome, "outcome">[]): "applied" | "incomplete" {
  return entries.some(entry => entry.outcome === "skipped" || entry.outcome === "failed") ? "incomplete" : "applied";
}

/// The delay before retrying after the `attempts`-th transient failure in a
/// row: 30 seconds, doubling, at most an hour.
export function retryDelayMs(attempts: number): number {
  return Math.min(30_000 * 2 ** Math.max(0, attempts - 1), 3_600_000);
}

/// The credential references of an MCP server entry or view: its own
/// credential and each credential header, with the vault each names.
function credentialReferences(server: Record<string, unknown>): Array<{ credentialId: string; vault: string | null }> {
  return [server.credential, ...Object.values((server.headers ?? {}) as Record<string, unknown>)].flatMap(reference => {
    const value = reference as { type?: unknown; credentialId?: unknown; vault?: unknown } | null | undefined;
    if (value?.type !== "credential" || typeof value.credentialId !== "string") return [];
    return [{ credentialId: value.credentialId, vault: typeof value.vault === "string" && value.vault ? value.vault : null }];
  });
}

/// The shared vaults the entries name (an MCP server's credential or a
/// credential header) that neither the universe's vaults nor `provided`
/// (the template's own vaults that the universe will get) give it. A
/// reference without a vault, or naming the universe's own, is looked up in
/// the universe.
export function missingVaults(entries: readonly TemplateEntry[], universeId: string, vaults: ReadonlyArray<{ vaultId: string; handle?: string | null }>, provided: readonly string[] = []): string[] {
  const known = new Set([...vaults.flatMap(vault => [vault.vaultId.toLowerCase(), ...(vault.handle ? [vault.handle] : [])]), ...provided, ...provided.map(reference => reference.toLowerCase())]);
  const missing = new Set<string>();
  for (const entry of entries) {
    if (entry.kind !== "mcpServer") continue;
    for (const { vault } of credentialReferences(entry.body)) {
      if (vault === null || vault.toLowerCase() === universeId.toLowerCase() || known.has(vault) || known.has(vault.toLowerCase())) continue;
      missing.add(vault);
    }
  }
  return [...missing].sort();
}

export type TemplateDependent = TemplatePlan["dependents"][number];

/// The universe's resources a template does not manage that use something a
/// change removes, and so stop working: MCP servers whose credential or
/// credential header names a removed credential of the universe's own vault,
/// and profiles that attach a removed MCP server or workspace or name a
/// removed profile as a subagent. Resources removed themselves, or managed by
/// `templateId`, are left out; `removed` holds no released workspace.
/// `profiles` holds the profiles read in full.
export function planDependents(
  removed: ReadonlyArray<Pick<OwnershipRow, "kind" | "resourceId">>,
  managed: ReadonlyArray<Pick<OwnershipRow, "kind" | "resourceId">>,
  universeId: string,
  servers: ReadonlyArray<Record<string, unknown>>,
  profiles: ReadonlyArray<Record<string, unknown>>,
): TemplateDependent[] {
  const ids = (kind: TemplateResourceKind, rows: typeof removed) => new Set(rows.filter(row => row.kind === kind).map(row => row.resourceId));
  const [credentials, removedServers, removedProfiles, removedWorkspaces] = [ids("credential", removed), ids("mcpServer", removed), ids("profile", removed), ids("workspace", removed)];
  const [ownServers, ownProfiles] = [ids("mcpServer", managed), ids("profile", managed)];
  const dependents: TemplateDependent[] = [];
  const seen = new Set<string>();
  const add = (dependent: TemplateDependent) => {
    const key = `${dependent.kind}:${dependent.resourceId}:${dependent.dependsOn.kind}:${dependent.dependsOn.resourceId}`;
    if (!seen.has(key)) { seen.add(key); dependents.push(dependent); }
  };
  for (const server of servers) {
    const serverId = String(server.serverId);
    if (ownServers.has(serverId) || removedServers.has(serverId)) continue;
    for (const { credentialId, vault } of credentialReferences(server)) {
      if (credentials.has(credentialId) && (vault === null || vault.toLowerCase() === universeId.toLowerCase())) add({ kind: "mcpServer", resourceId: serverId, dependsOn: { kind: "credential", resourceId: credentialId } });
    }
  }
  for (const profile of profiles) {
    const profileId = String(profile.profileId);
    if (ownProfiles.has(profileId) || removedProfiles.has(profileId)) continue;
    const features = ((profile.config as { features?: Record<string, unknown> } | null | undefined)?.features ?? {}) as { mcp?: { servers?: unknown }; subagents?: { agents?: unknown }; vfs?: { workspaces?: unknown } };
    for (const attached of Array.isArray(features.mcp?.servers) ? features.mcp.servers : []) {
      const serverId = (attached as { serverId?: unknown } | null)?.serverId;
      if (typeof serverId === "string" && removedServers.has(serverId)) add({ kind: "profile", resourceId: profileId, dependsOn: { kind: "mcpServer", resourceId: serverId } });
    }
    for (const attached of Array.isArray(features.vfs?.workspaces) ? features.vfs.workspaces : []) {
      const workspaceId = (attached as { workspaceId?: unknown } | null)?.workspaceId;
      if (typeof workspaceId === "string" && removedWorkspaces.has(workspaceId)) add({ kind: "profile", resourceId: profileId, dependsOn: { kind: "workspace", resourceId: workspaceId } });
    }
    for (const agent of Array.isArray(features.subagents?.agents) ? features.subagents.agents : []) {
      const subagent = (agent as { profileId?: unknown } | null)?.profileId;
      if (typeof subagent === "string" && removedProfiles.has(subagent)) add({ kind: "profile", resourceId: profileId, dependsOn: { kind: "profile", resourceId: subagent } });
    }
  }
  return dependents;
}
