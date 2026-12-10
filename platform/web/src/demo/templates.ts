/// Templates in the demo: where each applies, what an apply writes into a
/// universe, and the plan a change would carry out. A simplified stand-in for
/// the Platform's apply path: it runs at once instead of from a background
/// loop, it never fails for a transient reason, and an uninstall removes what
/// the template manages at once, so no link stays `removing`. Installs,
/// starter copies, ownership, collisions, takeover, removal and unlinking
/// follow the Platform's rules; plans name no dependents.
import {
  MAX_SHARED_UNIVERSE_VAULTS,
  manifestsEqual,
  workspaceLeaves,
  workspaceManifest,
  type TemplateApplyReport,
  type TemplateContent,
  type TemplateEntryOutcome,
  type TemplateLinkView,
  type TemplateOwnedResource,
  type TemplatePlan,
  type TemplateResourceKind,
  type TemplateRuleView,
  type TemplateSummary,
  type TemplateView,
  type TemplateWorkspace,
  type TemplateWorkspaceContents,
  type UniverseTemplateEntry,
} from "@lightspeed-ai/platform-shared";
import type { ModelConfig, ProfileDocument, SecretCredential, WorkspaceRow } from "@/api";
import { materialize } from "./routes/mcp";
import { chooseTemplateVaults, sharedVaultIds, sharedVaults, type TemplateVault } from "./routes/vaults";
import { commitHead, emptyManifest } from "./routes/workspaces";
import { bytesToBase64, type DemoOwnedResource, type DemoStore, type DemoTemplate, type DemoTemplateLink, type UniverseState } from "./store";
import { managedEditAttachment } from "./template-lock";
import { desiredLinks, templateReach, type TemplateReach } from "./template-reach";

export { desiredLinks, findTemplate, templateReach, type TemplateReach } from "./template-reach";

/// JSON with object keys sorted, so equal content hashes equally.
function canonical(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(canonical).join(",")}]`;
  if (value && typeof value === "object") {
    return `{${Object.keys(value).sort().filter((key) => (value as Record<string, unknown>)[key] !== undefined)
      .map((key) => `${JSON.stringify(key)}:${canonical((value as Record<string, unknown>)[key])}`).join(",")}}`;
  }
  return JSON.stringify(value);
}

/// A short, stable hash. The Platform uses SHA-256; the demo needs only
/// something that changes when the content does.
function hash(value: unknown): string {
  const text = canonical(value);
  let left = 0x811c9dc5, right = 0x01000193;
  for (let index = 0; index < text.length; index++) {
    const code = text.charCodeAt(index);
    left = Math.imul(left ^ code, 0x01000193) >>> 0;
    right = Math.imul(right ^ code, 0x5bd1e995) >>> 0;
  }
  return `${left.toString(16).padStart(8, "0")}${right.toString(16).padStart(8, "0")}`
}

/// The content hash: the sections only, without the envelope.
export function templateHash(content: TemplateContent): string {
  return hash({
    credentials: content.credentials ?? [], modelDefaults: content.modelDefaults ?? {}, mcpServers: content.mcpServers ?? [],
    profiles: content.profiles ?? [], vaults: content.vaults ?? [], workspaces: content.workspaces ?? [],
  });
}

/// One entry of a template. A workspace is owned whole, by its id.
type Entry = { resourceId: string; hash: string } & (
  | { kind: "credential" | "mcpServer" | "profile"; value: Record<string, unknown> }
  | { kind: "modelDefault"; value: ModelConfig }
  | { kind: "workspace"; value: TemplateWorkspace }
);

/// What a workspace declaration does with its contents; open when it does
/// not say.
const contentsOf = (workspace: Pick<TemplateWorkspace, "contents">): TemplateWorkspaceContents => workspace.contents === "managed" ? "managed" : "open";

/// The entries in the order an apply writes them: credentials, model
/// defaults, MCP servers, workspaces, profiles. Shared vaults come before
/// all of them and are not entries.
function entriesOf(content: TemplateContent): Entry[] {
  const entry = (kind: "credential" | "mcpServer" | "profile", key: string) => (value: Record<string, unknown>): Entry =>
    ({ kind, resourceId: String(value[key] ?? ""), value, hash: hash(value) });
  return [
    ...(content.credentials ?? []).map(entry("credential", "credentialId")),
    ...Object.entries(content.modelDefaults ?? {}).flatMap(([slot, model]): Entry[] => model ? [{ kind: "modelDefault", resourceId: slot, value: model as ModelConfig, hash: hash(model) }] : []),
    ...(content.mcpServers ?? []).map(entry("mcpServer", "serverId")),
    ...(content.workspaces ?? []).map((workspace): Entry => ({ kind: "workspace", resourceId: workspace.workspaceId, value: workspace, hash: hash(workspace) })),
    ...(content.profiles ?? []).map(entry("profile", "profileId")),
  ];
}

/// The order an uninstall or a dropped entry removes resources in: the
/// reverse of the apply order.
const REMOVAL_ORDER: readonly TemplateResourceKind[] = ["profile", "workspace", "mcpServer", "modelDefault", "credential"];
const inRemovalOrder = (rows: readonly DemoOwnedResource[]) => [...rows].sort((left, right) => REMOVAL_ORDER.indexOf(left.kind) - REMOVAL_ORDER.indexOf(right.kind));

function resourceExists(state: UniverseState, entry: Entry): boolean {
  switch (entry.kind) {
    case "credential": return state.secrets.credentials.some((credential) => credential.credentialId === entry.resourceId && credential.status !== "revoked");
    case "modelDefault": return state.modelDefaults[entry.resourceId as "agentRun" | "speechToText"] != null;
    case "mcpServer": return state.mcpServers.has(entry.resourceId);
    case "profile": return state.profiles.has(entry.resourceId);
    case "workspace": return state.workspaces.has(entry.resourceId);
  }
}

type Action = TemplatePlan["entries"][number];

/// The revision of a resource that has one: MCP servers, profiles and
/// workspaces.
function revisionOf(state: UniverseState, kind: TemplateResourceKind, resourceId: string): number | null {
  if (kind === "mcpServer") return state.mcpServers.get(resourceId)?.revision ?? null;
  if (kind === "profile") return state.profiles.get(resourceId)?.revision ?? null;
  if (kind === "workspace") return state.workspaces.get(resourceId)?.row.revision ?? null;
  return null;
}

/// Whether an owned resource is as the entry says, the way the Platform
/// tells: a model default by its model; a credential by the settings an
/// apply writes (its value is the universe's own); a workspace by its name
/// and, when managed, its files' blob refs, sizes and executable bits (an
/// open one's files are the universe's); an MCP server or profile by the
/// revision the template last wrote, since any change bumps it.
function asWritten(state: UniverseState, entry: Entry, revision: number | null): boolean {
  switch (entry.kind) {
    case "modelDefault": return canonical(state.modelDefaults[entry.resourceId as "agentRun" | "speechToText"]) === canonical(entry.value);
    case "credential": {
      const credential = state.secrets.credentials.find((candidate) => candidate.credentialId === entry.resourceId && candidate.status !== "revoked");
      return credential?.displayName === (entry.value.displayName ?? null) && credential?.audience === (entry.value.audience ?? null);
    }
    case "workspace": {
      const record = state.workspaces.get(entry.resourceId);
      if (!record) return false;
      if (entry.value.displayName !== undefined && record.row.displayName !== entry.value.displayName) return false;
      return contentsOf(entry.value) === "open" || manifestsEqual(record.manifest, workspaceManifest(entry.value.files));
    }
    default: return revision === revisionOf(state, entry.kind, entry.resourceId);
  }
}

/// The template's own row for an entry.
function ownRow(state: UniverseState, template: DemoTemplate, entry: Entry): DemoOwnedResource | undefined {
  return state.templateResources.find((row) => row.templateId === template.id && row.kind === entry.kind && row.resourceId === entry.resourceId);
}

/// Another template's row that holds an entry's id.
function heldBy(state: UniverseState, template: DemoTemplate, entry: Entry): DemoOwnedResource | undefined {
  return state.templateResources.find((row) => row.templateId !== template.id && row.kind === entry.kind && row.resourceId === entry.resourceId);
}

/// The template's rows whose entries it no longer declares.
function droppedRows(state: UniverseState, template: DemoTemplate): DemoOwnedResource[] {
  const entries = entriesOf(template.content);
  return state.templateResources.filter((row) => row.templateId === template.id
    && !entries.some((entry) => entry.kind === row.kind && entry.resourceId === row.resourceId));
}

/// Whether removing a row releases its resource instead: an open workspace
/// stays, with what was written into it, as the universe's own.
const releases = (row: DemoOwnedResource) => row.kind === "workspace" && row.contents !== "managed";

const removeAction = (row: DemoOwnedResource): Action => ({ kind: row.kind, resourceId: row.resourceId, action: releases(row) ? "release" : "remove" });

/// What an install would do with each entry, then the rows it would remove:
/// the Platform's rules. The template wins over what it manages; an id held
/// by a resource no template manages is skipped unless the link takes over,
/// even when it already holds the entry's value; another template's id is
/// always skipped. A workspace that turns managed has its files replaced.
function decide(store: DemoStore, state: UniverseState, template: DemoTemplate, takeOver: boolean): Action[] {
  const actions = entriesOf(template.content).map((entry): Action => {
    const base = { kind: entry.kind, resourceId: entry.resourceId };
    const exists = resourceExists(state, entry);
    const held = heldBy(state, template, entry);
    if (held) return { ...base, action: "skip", heldByTemplate: store.templates.get(held.templateId)?.handle ?? held.templateId };
    const row = ownRow(state, template, entry);
    if (row) {
      if (!exists) return { ...base, action: "create" };
      // A model default and a workspace are compared by value alone;
      // anything else is written again when the entry changed or the
      // universe changed it since.
      const unchanged = (entry.kind === "modelDefault" || entry.kind === "workspace" || row.entryHash === entry.hash) && asWritten(state, entry, row.revision);
      if (unchanged) return { ...base, action: "unchanged" };
      const replacing = entry.kind === "workspace" && contentsOf(entry.value) === "managed" && row.contents !== "managed";
      return { ...base, action: "update", ...(replacing ? { message: "The workspace becomes managed: what was written into it is replaced with the template's files." } : {}) };
    }
    if (!exists) return { ...base, action: "create" };
    return takeOver ? { ...base, action: "takeOver" } : { ...base, action: "skip", heldByTemplate: null };
  });
  return [...actions, ...inRemovalOrder(droppedRows(state, template)).map(removeAction)];
}

/// What a starter copy would do with each entry: create what is free and
/// leave what is taken, workspaces with their files included.
function decideCopy(state: UniverseState, template: DemoTemplate): Action[] {
  return entriesOf(template.content).map((entry): Action =>
    ({ kind: entry.kind, resourceId: entry.resourceId, action: resourceExists(state, entry) ? "present" : "create" }));
}

const VAULT_DENIED: Record<Exclude<TemplateVault["status"], "attached">, string> = {
  notOffered: "not offered to this universe by the vault's rules",
  limit: `the universe already uses ${MAX_SHARED_UNIVERSE_VAULTS} shared vaults`,
  unknown: "no shared vault has this handle or id",
};

/// How the template's vaults stand once it is installed: each attached
/// (by it, or already) or left out and why.
function templateVaults(store: DemoStore, state: UniverseState, template: DemoTemplate): TemplateVault[] {
  return sharedVaults(store, state, { include: template }).templateVaults.filter((use) => use.templateId === template.id);
}

/// The vault items of a plan: `attach` for a vault the template adds to the
/// universe's list, `unchanged` for one it already has, `skip` with the
/// reason for one the vault's rules or the limit leave out, or that no
/// shared vault has. `attached` is the list before the change.
function vaultActions(store: DemoStore, state: UniverseState, template: DemoTemplate, attached: readonly string[]): Action[] {
  return templateVaults(store, state, template).map(({ vault, vaultId, status }): Action => status !== "attached"
    ? { kind: "vault", resourceId: vault, action: "skip", heldByTemplate: null, message: VAULT_DENIED[status] }
    : { kind: "vault", resourceId: vault, action: vaultId !== null && attached.includes(vaultId) ? "unchanged" : "attach" });
}

/// The vault items of a report: `created` for a vault this template
/// attached, `unchanged` for one the universe had anyway or that an earlier
/// apply attached, `skipped` with the reason otherwise.
function vaultOutcomes(store: DemoStore, state: UniverseState, template: DemoTemplate, previous: TemplateApplyReport | null): TemplateEntryOutcome[] {
  const without = sharedVaults(store, state, { exclude: template.id }).list;
  const had = new Set((previous?.entries ?? []).filter((entry) => entry.kind === "vault" && (entry.outcome === "created" || entry.outcome === "unchanged")).map((entry) => entry.resourceId));
  return templateVaults(store, state, template).map(({ vault, vaultId, status }): TemplateEntryOutcome => status !== "attached"
    ? { kind: "vault", resourceId: vault, outcome: "skipped", message: VAULT_DENIED[status] }
    : { kind: "vault", resourceId: vault, outcome: (vaultId !== null && without.includes(vaultId)) || had.has(vault) ? "unchanged" : "created" });
}

/// The shared vaults an entry names that the universe will not have once
/// the template is in: neither its list nor the template's vaults give them.
function missingVaults(store: DemoStore, state: UniverseState, template: DemoTemplate): string[] {
  const has = new Set(sharedVaults(store, state, { include: template }).list.flatMap((vaultId) => {
    const vault = store.vaults.get(vaultId);
    return vault ? [vault.view.vaultId, vault.view.handle] : [];
  }));
  const named = new Set<string>();
  const visit = (value: unknown) => {
    if (Array.isArray(value)) value.forEach(visit);
    else if (value && typeof value === "object") {
      const record = value as Record<string, unknown>;
      if (record.type === "credential" && typeof record.vault === "string") named.add(record.vault);
      Object.values(record).forEach(visit);
    }
  };
  visit(template.content.mcpServers ?? []);
  return [...named].filter((vault) => !has.has(vault)).sort();
}

/// How a change leaves a template's link in a universe: the plan's link
/// value, and whether it changes anything (a kept install or copy whose way
/// stays the same does not). `reach` is how the template reaches the
/// universe after the change; an ending install is uninstalled unless
/// `unlink`. Null when there is no link before or after.
export function linkChange(state: UniverseState, template: DemoTemplate, reach: TemplateReach | undefined, unlink: boolean): { link: TemplatePlan["link"]; changed: boolean } | null {
  const existing = state.templateLinks.get(template.id);
  if (reach?.starter) return { link: "copied", changed: !existing || !existing.starter };
  if (reach) return { link: existing ? "kept" : "added", changed: !existing || existing.starter };
  if (!existing) return null;
  return { link: existing.status === "copied" || unlink ? "unlinked" : "removed", changed: true };
}

/// What a change does in one universe: the link it adds, keeps, copies,
/// uninstalls or unlinks, and what each entry would do. An install lists its
/// vaults, entries and removals; a copy not yet made lists what it creates
/// and leaves; an uninstall lists what it removes; an unlink, a switch from
/// installed to starter and a copy already made list nothing. `attached` is
/// the universe's vault list before the change.
export function planFor(store: DemoStore, state: UniverseState, template: DemoTemplate, link: TemplatePlan["link"], takeOver: boolean, attached: readonly string[] = sharedVaultIds(store, state)): TemplatePlan {
  const existing = state.templateLinks.get(template.id);
  let entries: Action[];
  switch (link) {
    case "removed":
      entries = inRemovalOrder(state.templateResources.filter((row) => row.templateId === template.id)).map(removeAction);
      break;
    case "unlinked":
      entries = [];
      break;
    case "copied":
      entries = !existing || (existing.starter && existing.status !== "copied") ? [...vaultActions(store, state, template, attached), ...decideCopy(state, template)] : [];
      break;
    default:
      entries = [...vaultActions(store, state, template, attached), ...decide(store, state, template, takeOver)];
  }
  return {
    universeId: state.universe.id, handle: state.universe.handle, organizationId: state.universe.organizationId ?? "",
    templateId: template.id, templateHandle: template.handle, link, entries, dependents: [],
    missingVaults: link === "removed" || link === "unlinked" ? [] : missingVaults(store, state, template),
  };
}

/// Writes one entry. Returns why it failed, or null.
function write(store: DemoStore, state: UniverseState, entry: Entry, replacing: boolean): string | null {
  const now = Date.now();
  switch (entry.kind) {
    case "credential": {
      const value = entry.value;
      const existing = state.secrets.credentials.find((credential) => credential.credentialId === entry.resourceId && credential.status !== "revoked");
      const settings = {
        displayName: typeof value.displayName === "string" ? value.displayName : null,
        audience: typeof value.audience === "string" ? value.audience : null,
        exposure: value.exposure === "retrievable" ? "retrievable" as const : "brokered" as const,
      };
      // The value is the universe's own: an apply never sets or clears it.
      if (existing) Object.assign(existing, settings, { updatedAtMs: now });
      else {
        const credential: SecretCredential = {
          credentialId: entry.resourceId, providerId: "static", providerKind: "staticToken", subjectHint: null, status: "active",
          createdBy: { kind: "actor", id: "platform" }, scopes: [], hasSecret: false, hasRefreshToken: false, expiresAtMs: null,
          lastLeasedAtMs: null, leaseCount: 0, metadata: {}, createdAtMs: now, updatedAtMs: now, ...settings,
        };
        state.secrets.credentials.push(credential);
      }
      return null;
    }
    case "modelDefault":
      state.modelDefaults = { ...state.modelDefaults, [entry.resourceId]: { ...entry.value }, revision: state.modelDefaults.revision + 1 };
      return null;
    case "mcpServer": {
      const existing = state.mcpServers.get(entry.resourceId);
      const value = entry.value;
      // A sign-in is kept: an OAuth server without a credential in the
      // template keeps the one the universe connected.
      const policy = value.authPolicy as { type?: string } | undefined;
      const keep = !value.credential && policy?.type?.includes("OAuth") && existing?.credential ? { credential: existing.credential } : {};
      const result = materialize(state, { ...value, ...keep }, replacing ? existing : undefined);
      if ("error" in result) return result.error;
      state.mcpServers.set(entry.resourceId, result.server);
      return null;
    }
    case "profile": {
      const managed = managedEditAttachment(store, state, entry.value.config);
      if (managed) return `attaches the managed workspace ${managed.workspaceId} with edit; managed workspaces are read-only`;
      const existing = state.profiles.get(entry.resourceId);
      const profile: ProfileDocument = {
        ...structuredClone(entry.value), profileId: entry.resourceId,
        revision: existing ? (existing.revision ?? 0) + 1 : 1, createdAtMs: existing?.createdAtMs ?? now, updatedAtMs: now,
      };
      state.profiles.set(entry.resourceId, profile);
      return null;
    }
    case "workspace": {
      // Created when missing, with its files: a managed workspace's whole
      // content, an open one's seed files. An existing managed workspace has
      // its head replaced when its files differ; an open one's head is never
      // moved. Either is renamed to the declared name.
      const declared = entry.value;
      const existing = state.workspaces.get(entry.resourceId);
      const manifest = !existing || contentsOf(declared) === "managed" ? workspaceManifest(declared.files) : null;
      for (const leaf of manifest ? workspaceLeaves(declared.files) : []) {
        if (!store.blobs.has(leaf.blobRef)) store.blobs.set(leaf.blobRef, { blobRef: leaf.blobRef, bytes: leaf.bytes.length, bytesBase64: bytesToBase64(leaf.bytes) });
      }
      if (!existing) {
        const row: WorkspaceRow = {
          workspaceId: entry.resourceId, displayName: declared.displayName ?? null, headSnapshotRef: store.nextId("snap"),
          revision: 0, files: 0, bytes: 0, createdAtMs: now, updatedAtMs: now,
        };
        const record = { row, manifest: emptyManifest() };
        state.workspaces.set(entry.resourceId, record);
        if (manifest!.totals.files > 0 || Object.keys(manifest!.root.entries).length > 0) commitHead(store, record, manifest!);
        return null;
      }
      if (manifest && !manifestsEqual(existing.manifest, manifest)) commitHead(store, existing, manifest);
      if (declared.displayName !== undefined && existing.row.displayName !== declared.displayName) {
        existing.row = { ...existing.row, displayName: declared.displayName, revision: existing.row.revision + 1, updatedAtMs: now };
      }
      return null;
    }
  }
}

/// Removes managed resources, in removal order, and their rows: a profile,
/// MCP server or managed workspace is deleted, a model default slot
/// cleared, a credential revoked, and an open workspace released: it stays.
/// One that is already gone counts as removed.
function removeRows(state: UniverseState, rows: readonly DemoOwnedResource[]): TemplateEntryOutcome[] {
  const outcomes: TemplateEntryOutcome[] = [];
  for (const row of inRemovalOrder(rows)) {
    switch (row.kind) {
      case "profile": state.profiles.delete(row.resourceId); break;
      case "mcpServer": state.mcpServers.delete(row.resourceId); break;
      case "modelDefault":
        if (state.modelDefaults[row.resourceId as "agentRun" | "speechToText"] != null) {
          state.modelDefaults = { ...state.modelDefaults, [row.resourceId]: null, revision: state.modelDefaults.revision + 1 };
        }
        break;
      case "credential":
        for (const credential of state.secrets.credentials) {
          if (credential.credentialId === row.resourceId && credential.status !== "revoked") Object.assign(credential, { status: "revoked", updatedAtMs: Date.now() });
        }
        break;
      case "workspace":
        if (!releases(row)) state.workspaces.delete(row.resourceId);
        break;
    }
    state.templateResources = state.templateResources.filter((candidate) => candidate !== row);
    outcomes.push({ kind: row.kind, resourceId: row.resourceId, outcome: releases(row) ? "released" : "removed" });
  }
  return outcomes;
}

/// Installs a link: attaches its vaults, decides each entry, claims what it
/// creates or takes over, writes, removes what the template dropped, and
/// records the report. A skipped or failed entry does not stop the ones
/// after it; a vault left out or an entry skipped or failed leaves the
/// install incomplete.
function installLink(store: DemoStore, state: UniverseState, template: DemoTemplate, takeOver: boolean, previous: DemoTemplateLink | undefined): DemoTemplateLink {
  const startedAt = new Date().toISOString();
  const entries = entriesOf(template.content);
  const outcomes = vaultOutcomes(store, state, template, previous?.report ?? null);
  const actions = decide(store, state, template, takeOver);
  const claim = (entry: Entry) => {
    let row = ownRow(state, template, entry);
    const claimed = row === undefined;
    if (!row) state.templateResources.push(row = { kind: entry.kind, resourceId: entry.resourceId, templateId: template.id, entryHash: entry.hash, revision: revisionOf(state, entry.kind, entry.resourceId) });
    return { row, claimed };
  };
  // The first actions are the entries', in order; the removals follow.
  for (const [index, entry] of entries.entries()) {
    const action = actions[index]!;
    if (action.action === "skip") {
      outcomes.push({
        kind: action.kind, resourceId: action.resourceId, outcome: "skipped", heldByTemplate: action.heldByTemplate ?? null,
        message: action.heldByTemplate ? `The template ${action.heldByTemplate} manages this id.` : "A resource no template manages already has this id.",
      });
      continue;
    }
    // The claim is written before the resource.
    const { row, claimed } = claim(entry);
    // Changed outside the Platform: the entry is the same, the resource not.
    const edited = !claimed && action.action === "update" && row.entryHash === entry.hash
      && (entry.kind !== "workspace" || row.revision !== revisionOf(state, "workspace", entry.resourceId));
    if (entry.kind === "workspace") row.contents = contentsOf(entry.value);
    if (action.action === "unchanged") {
      outcomes.push({ kind: action.kind, resourceId: action.resourceId, outcome: "unchanged" });
      continue;
    }
    const error = write(store, state, entry, action.action !== "create");
    if (error) {
      outcomes.push({ kind: action.kind, resourceId: action.resourceId, outcome: "failed", message: error });
      continue;
    }
    row.entryHash = entry.hash;
    row.revision = revisionOf(state, row.kind, row.resourceId);
    outcomes.push({
      kind: action.kind, resourceId: action.resourceId,
      outcome: action.action === "create" ? "created" : action.action === "takeOver" ? "takenOver" : "updated",
      ...(edited ? { message: "Changed outside the Platform; replaced." } : action.message ? { message: action.message } : {}),
    });
  }
  outcomes.push(...removeRows(state, droppedRows(state, template)));
  const finishedAt = new Date().toISOString();
  const report: TemplateApplyReport = { hash: template.contentHash, startedAt, finishedAt, entries: outcomes };
  return {
    status: outcomes.some((outcome) => outcome.outcome === "skipped" || outcome.outcome === "failed") ? "incomplete" : "applied", starter: false,
    appliedHash: template.contentHash, appliedAt: finishedAt, attempts: (previous?.attempts ?? 0) + 1, report,
  };
}

/// Makes a starter copy: the template's vaults become the universe's own
/// choices, what is free is created and what is taken is reported present,
/// and nothing is owned afterwards. Copying again creates only what is
/// missing. A failed entry is reported; the link is copied all the same.
function copyLink(store: DemoStore, state: UniverseState, template: DemoTemplate, previous: DemoTemplateLink | undefined): DemoTemplateLink {
  const startedAt = new Date().toISOString();
  const outcomes = vaultOutcomes(store, state, template, previous?.report ?? null);
  chooseTemplateVaults(store, state, template);
  const entries = entriesOf(template.content);
  for (const [index, action] of decideCopy(state, template).entries()) {
    const base = { kind: action.kind, resourceId: action.resourceId };
    if (action.action !== "create") {
      outcomes.push({ ...base, outcome: "present" });
      continue;
    }
    const error = write(store, state, entries[index]!, false);
    outcomes.push(error ? { ...base, outcome: "failed", message: error } : { ...base, outcome: "created" });
  }
  const finishedAt = new Date().toISOString();
  const report: TemplateApplyReport = { hash: template.contentHash, startedAt, finishedAt, entries: outcomes };
  return { status: "copied", starter: true, appliedHash: template.contentHash, appliedAt: finishedAt, attempts: (previous?.attempts ?? 0) + 1, report };
}

/// Applies one link the way its winning rule says: an install, or a starter
/// copy. Records and returns the link.
export function applyLink(store: DemoStore, state: UniverseState, template: DemoTemplate, reach: TemplateReach): DemoTemplateLink {
  const previous = state.templateLinks.get(template.id);
  const link = reach.starter ? copyLink(store, state, template, previous) : installLink(store, state, template, reach.takeOver, previous);
  state.templateLinks.set(template.id, link);
  return link;
}

/// Ends a link. A starter copy has nothing to end. With `unlink`, the
/// ownership rows go and the resources stay as local copies; the vaults the
/// template attached become the universe's own choices. Otherwise the
/// template is uninstalled: what it manages is removed, and the vaults it
/// alone attached are detached with the link. Call it while the template is
/// still stored.
export function endLink(store: DemoStore, state: UniverseState, templateId: string, unlink: boolean): void {
  const link = state.templateLinks.get(templateId);
  if (!link) return;
  const template = store.templates.get(templateId);
  if (link.status !== "copied") {
    if (unlink) {
      if (template) chooseTemplateVaults(store, state, template);
      state.templateResources = state.templateResources.filter((row) => row.templateId !== templateId);
    } else removeRows(state, state.templateResources.filter((row) => row.templateId === templateId));
  }
  state.templateLinks.delete(templateId);
}

/// Switches a kept link to the way its winning rule now says. An install
/// that becomes a starter is unlinked and counts as copied; a copy that
/// becomes an install is applied again over the earlier copies.
function switchWay(store: DemoStore, state: UniverseState, template: DemoTemplate, link: DemoTemplateLink, starter: boolean): void {
  if (starter && link.status !== "copied") {
    chooseTemplateVaults(store, state, template);
    state.templateResources = state.templateResources.filter((row) => row.templateId !== template.id);
    link.status = "copied";
    link.appliedAt ??= new Date().toISOString();
  } else if (!starter && link.status === "copied") link.status = "pending";
  link.starter = starter;
}

export interface SyncOptions {
  /// Apply every link that is pending or out of date, in the fixed order. Default true.
  apply?: boolean;
  /// Apply only this template's link.
  only?: string;
  /// Unlink the links that end instead of uninstalling them: every one, or those of these template ids.
  unlink?: boolean | ReadonlySet<string>;
}

/// Brings a universe's links in line with the rules and its choices: links
/// that end are uninstalled (or unlinked), new links start pending, and a
/// kept link whose way of applying changed switches. A starter copy is not
/// applied again unless it is set pending.
export function syncLinks(store: DemoStore, state: UniverseState, { apply = true, only, unlink = false }: SyncOptions = {}): void {
  const desired = desiredLinks(store, state);
  for (const templateId of [...state.templateLinks.keys()]) {
    if (desired.some((entry) => entry.template.id === templateId)) continue;
    endLink(store, state, templateId, unlink === true || (unlink !== false && unlink.has(templateId)));
  }
  for (const { template, reach } of desired) {
    const link = state.templateLinks.get(template.id);
    if (!link) state.templateLinks.set(template.id, { status: "pending", starter: reach.starter, appliedHash: null, appliedAt: null, attempts: 0, report: null });
    else {
      if (link.status === "removing") link.status = "pending";
      if (link.starter !== reach.starter) switchWay(store, state, template, link, reach.starter);
    }
    if (!apply || (only && only !== template.id)) continue;
    const current = state.templateLinks.get(template.id)!;
    if (current.status === "pending" || (current.status !== "copied" && current.appliedHash !== template.contentHash)) applyLink(store, state, template, reach);
  }
}

/// Sets a template's links to be applied again and returns how many. A
/// starter copy is left alone unless `includeCopied`, which only an Owner's
/// apply in the universe asks for ("Add again").
export function markPending(store: DemoStore, templateId: string, states: Iterable<UniverseState> = store.universes.values(), includeCopied = false): number {
  let count = 0;
  for (const state of states) {
    const link = state.templateLinks.get(templateId);
    if (!link || (link.status === "copied" && !includeCopied)) continue;
    if (link.status !== "removing") link.status = "pending";
    count++;
  }
  return count;
}

export function linkView(state: UniverseState, template: DemoTemplate, reach: TemplateReach, link: DemoTemplateLink): TemplateLinkView {
  return {
    universeId: state.universe.id, universeHandle: state.universe.handle, organizationId: state.universe.organizationId ?? "",
    templateId: template.id, templateHandle: template.handle, mode: reach.mode, takeOver: reach.takeOver, starter: reach.starter,
    status: link.status, upToDate: link.appliedHash === template.contentHash,
    appliedAt: link.appliedAt, nextAttemptAt: null, attempts: link.attempts, report: link.report,
  };
}

/// Every link of a template, for Platform Admins.
export function templateLinks(store: DemoStore, template: DemoTemplate): TemplateLinkView[] {
  return [...store.universes.values()].flatMap((state) => {
    const link = state.templateLinks.get(template.id);
    const desired = desiredLinks(store, state).find((entry) => entry.template.id === template.id);
    return link && desired ? [linkView(state, template, desired.reach, link)] : [];
  });
}

export function ruleView(store: DemoStore, rule: DemoTemplate["rules"][number]): TemplateRuleView {
  const organizationHandle = rule.organizationId ? store.organizations.get(rule.organizationId)?.handle ?? null : null;
  return { scope: rule.scope, organizationId: rule.organizationId, organizationHandle, mode: rule.mode, takeOver: rule.takeOver, starter: rule.starter };
}

export function templateSummary(store: DemoStore, template: DemoTemplate): TemplateSummary {
  const links = templateLinks(store, template);
  return {
    id: template.id, handle: template.handle, displayName: template.content.displayName ?? null, description: template.content.description ?? null,
    tags: template.content.tags ?? [], metadata: template.content.metadata ?? {}, contentHash: template.contentHash,
    entryCount: entriesOf(template.content).length, rules: template.rules.map((rule) => ruleView(store, rule)),
    linkCount: links.length, pendingCount: links.filter((link) => link.status === "pending").length,
    incompleteCount: links.filter((link) => link.status === "incomplete").length,
    updatedBy: template.updatedBy, updatedAt: template.updatedAt,
  };
}

export function templateView(store: DemoStore, template: DemoTemplate): TemplateView {
  return { ...templateSummary(store, template), content: structuredClone(template.content) };
}

/// The templates required for or offered to a universe: required ones, then
/// offered ones, by handle.
export function universeTemplateEntries(store: DemoStore, state: UniverseState): UniverseTemplateEntry[] {
  return [...store.templates.values()].flatMap((template) => {
    const reach = templateReach(store, template, state);
    if (!reach) return [];
    const choice = state.templateChoices.get(template.id);
    const linked = reach.mode === "required" || choice !== undefined;
    const takeOver = reach.starter ? false : reach.mode === "required" ? reach.takeOver : choice?.takeOver ?? false;
    const link = state.templateLinks.get(template.id);
    return [{
      templateId: template.id, handle: template.handle, displayName: template.content.displayName ?? null, description: template.content.description ?? null,
      tags: template.content.tags ?? [], metadata: template.content.metadata ?? {}, mode: reach.mode, scope: reach.scope, linked, takeOver, starter: reach.starter,
      entries: [
        ...entriesOf(template.content).map(({ kind, resourceId }) => ({ kind, resourceId })),
        ...(template.content.vaults ?? []).map((vault) => ({ kind: "vault" as const, resourceId: vault })),
      ],
      link: linked && link ? linkView(state, template, { ...reach, takeOver }, link) : null,
    }];
  }).sort((left, right) => (left.mode === right.mode ? 0 : left.mode === "required" ? -1 : 1) || left.handle.localeCompare(right.handle));
}

/// The resources an installed template manages in a universe.
export function ownedResources(store: DemoStore, state: UniverseState): TemplateOwnedResource[] {
  return state.templateResources.flatMap((row) => {
    const template = store.templates.get(row.templateId);
    return template ? [{
      kind: row.kind, resourceId: row.resourceId, ...(row.kind === "workspace" ? { contents: row.contents ?? "open" } : {}),
      owner: "template" as const, templateId: template.id, templateHandle: template.handle, templateDisplayName: template.content.displayName ?? null,
    }] : [];
  });
}
