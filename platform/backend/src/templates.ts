import { and, count, eq, inArray, isNotNull, isNull, lte, ne, or, sql, type SQL } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { LightspeedApiError } from "@lightspeed-ai/sdk";
import {
  MAX_SHARED_UNIVERSE_VAULTS, MAX_TEMPLATE_SNAPSHOT_BYTES, MAX_TEMPLATE_SNAPSHOT_FILES, MAX_UNIVERSE_TEMPLATES, universeHandleSchema,
  type TemplateApplyReport, type TemplateContent, type TemplateEntryOutcome, type TemplateLinkView, type TemplateManifest, type TemplateOwnedResource, type TemplatePlan,
  type TemplateRuleInput, type TemplateRuleView, type TemplateSummary, type TemplateView, type TemplateWorkspace, type UniverseDocumentContent, type UniverseDocumentStage,
  type UniverseDocumentView, type UniverseTemplateEntry, type VaultRuleScope,
} from "@lightspeed-ai/platform-shared";
import type { AppContext } from "./context.js";
import { DEPLOYMENT_WORKLOAD_ACTOR, type AuthContext } from "./auth-context.js";
import { auditAsSubject } from "./identity-audit.js";
import { deploymentClient, GateRefusal } from "./runtime-client.js";
import {
  changeWithVaultLists, convertTemplateVaultsToChoices, loadVaultState, managedUniverses, nameList, reconcileUniverseVaultLists, resolveOrganizations, sharedVaultNames, sharedVaultsWithTemplate,
  type DeniedTemplateVault, type UniverseVaultReconcile, type VaultState,
} from "./vault-attachments.js";
import { managedUniverse, ruleReaches, TEMPLATE_LINK_LOCK, type ManagedUniverse } from "./universe-reach.js";
import {
  absentKinds, contentHash, decideCopy, decideEntry, declaredContents, DOCUMENT_OWNER, documentHandle, documentReach, droppedRows, editAttachments, entryCount, entryKey, inRemovalOrder,
  KIND_NAME, linkOrder, linkStatus, managedEditMessage, missingVaults, ownerPhrase, planDependents, removalOf, retryDelayMs, rowContents, stageEntries, templateEntries, templateReach,
  templateSections, templateVaults, TEMPLATE_SECTIONS, withCarriedSignIn, workspaceContents,
  type ApplyStage, type EntryDecision, type LiveResource, type LiveState, type OwnershipRow, type TemplateChoice, type TemplateEntry, type TemplateReach, type TemplateRule,
} from "./template-plan.js";
import { templateContentProblems } from "./template-validation.js";
import { declaredFiles, deleteWorkspace, snapshotProblems, writeWorkspace, type SnapshotSource, type WorkspaceFiles } from "./template-workspaces.js";
import { forgetTemplateFiles, showTemplateFiles, templateStoreClient, templateStoreUniverseId } from "./template-store.js";
import { asManifest } from "./vfs.js";

/// Universe templates: stored documents of universe resources that the
/// Platform links to universes by rule or by an Owner's choice, and writes
/// into each linked universe with its runtime token. An install is managed:
/// what it writes follows the template, and goes when the template drops it
/// or the install ends. A starter copy is written once and owned by nobody.
/// This module owns the links, the ownership record, the apply, the removal
/// and the background loop.
///
/// Lock order, for every transaction that takes more than one: the link
/// lock, then a template, then a universe, then a link row, then ownership
/// rows, then the vault attachment lock.

/// The link lock lives with the reach rules so the vault module can take it
/// without importing this one.
export { TEMPLATE_LINK_LOCK };
/// Lets one replica at a time pick the links a background pass applies.
export const TEMPLATE_APPLY_LOCK = 731845920117;
/// How long creating a universe waits for its required templates.
export const CREATION_APPLY_LIMIT_MS = 10_000;
/// How long an Owner's "apply now" waits before answering.
export const OPERATION_APPLY_LIMIT_MS = 30_000;
/// How many universes a plan describes in detail.
export const PLAN_LIMIT = 50;
/// How long a link picked by a background pass is left to that pass.
const PASS_LEASE_MS = 5 * 60_000;
const RUNTIME_TIMEOUT_MS = 30_000;

type Store = AppContext["db"];
type Reader = Pick<Store, "select">;
type Executor = Pick<Store, "select" | "selectDistinct" | "insert" | "delete" | "update" | "execute">;
type TemplateRow = typeof schema.templates.$inferSelect;
type LinkRow = typeof schema.universeTemplates.$inferSelect;

const UUID = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;
const SCOPE_ORDER: Readonly<Record<VaultRuleScope, number>> = { deployment: 0, personalOrganizations: 1, organization: 2 };

// --- state ---------------------------------------------------------------------

export interface TemplateState {
  /// The templates in use, by id.
  templates: Map<string, TemplateRow>;
  /// Templates deleted while what they manage is being removed, by id. They
  /// reach no universe; only the removal of their links reads them.
  removed: Map<string, TemplateRow>;
  /// Universe documents' installs, by id, including one being uninstalled.
  /// They are no template of the catalog: no rules, lists or reach.
  documents: Map<string, TemplateRow>;
  rules: Array<TemplateRule & { organizationHandle: string | null }>;
  choices: TemplateChoice[];
}

/// Every template, rule (with its organization's handle) and choice.
export async function loadTemplateState(db: Reader): Promise<TemplateState> {
  const [templates, rules, choices] = await Promise.all([
    db.select().from(schema.templates),
    db.select({ rule: schema.templateRules, organizationHandle: schema.organization.slug }).from(schema.templateRules)
      .leftJoin(schema.organization, eq(schema.organization.id, schema.templateRules.organizationId)),
    db.select().from(schema.universeTemplateChoices),
  ]);
  const catalog = templates.filter(template => template.universeId === null);
  const inUse = new Set(catalog.filter(template => template.deletedAt === null).map(template => template.id));
  return {
    templates: new Map(catalog.filter(template => inUse.has(template.id)).map(template => [template.id, template])),
    removed: new Map(catalog.filter(template => !inUse.has(template.id)).map(template => [template.id, template])),
    documents: new Map(templates.filter(template => template.universeId !== null).map(template => [template.id, template])),
    rules: rules.filter(({ rule }) => inUse.has(rule.templateId))
      .map(({ rule, organizationHandle }) => ({ templateId: rule.templateId, scope: rule.scope, organizationId: rule.organizationId, mode: rule.mode, takeOver: rule.takeOver, starter: rule.starter, organizationHandle })),
    choices: choices.filter(choice => inUse.has(choice.templateId)).map(({ universeId, templateId, takeOver }) => ({ universeId, templateId, takeOver })),
  };
}

function choicesOf(state: Pick<TemplateState, "choices">, universe: Pick<ManagedUniverse, "id">): TemplateChoice[] {
  return state.choices.filter(choice => choice.universeId === universe.id);
}

/// The catalog templates that reach a universe: what its template list shows.
function reachOf(state: TemplateState, universe: ManagedUniverse): Map<string, TemplateReach> {
  return templateReach(state.rules, choicesOf(state, universe), universe);
}

/// The universe's document install in use, if any.
function documentIn(state: Pick<TemplateState, "documents">, universeId: string): TemplateRow | undefined {
  return [...state.documents.values()].find(template => template.universeId === universeId && template.deletedAt === null);
}

/// Everything linked or offered to a universe: its catalog templates, and
/// its document install, which is always linked.
function linksOf(state: TemplateState, universe: ManagedUniverse): Map<string, TemplateReach> {
  const reach = reachOf(state, universe);
  const document = documentIn(state, universe.id);
  if (document) reach.set(document.id, documentReach(document.id, document.starter));
  return reach;
}

function templateOf(state: Pick<TemplateState, "templates" | "removed" | "documents">, templateId: string): TemplateRow | undefined {
  return state.templates.get(templateId) ?? state.removed.get(templateId) ?? state.documents.get(templateId);
}

/// How an owner is shown: a template's handle, or "the universe document".
function nameOf(template: Pick<TemplateRow, "handle" | "universeId">): string {
  return template.universeId === null ? template.handle : DOCUMENT_OWNER;
}

function handleIn(state: Pick<TemplateState, "templates" | "removed" | "documents">) {
  return (templateId: string) => {
    const template = templateOf(state, templateId);
    return template ? nameOf(template) : templateId;
  };
}

function contentOf(template: TemplateRow): Partial<TemplateContent> {
  return template.content as Partial<TemplateContent>;
}

/// Whether an apply report lists shared vaults: the template listed some when
/// it was last applied, and one it no longer lists may need detaching.
function reportsVaults(report: unknown): boolean {
  return (report as TemplateApplyReport | null)?.entries?.some(entry => entry.kind === "vault") ?? false;
}

/// A managed universe by its Platform id, or null when it is not active or archived.
async function managedUniverseById(db: Reader, universeId: string): Promise<ManagedUniverse | null> {
  const [row] = await db.select({ universe: schema.universes, personalUserId: schema.organization.personalUserId }).from(schema.universes)
    .innerJoin(schema.organization, eq(schema.organization.id, schema.universes.organizationId))
    .where(and(eq(schema.universes.id, universeId), inArray(schema.universes.status, ["active", "archived"]))).limit(1);
  return row ? managedUniverse(row.universe, row.personalUserId) : null;
}

/// A template in use by id or handle; a deleted one being removed is not
/// found, nor is a universe document's install, which is no template.
async function findTemplate(db: Reader, reference: string): Promise<TemplateRow | undefined> {
  const named = UUID.test(reference) ? or(eq(schema.templates.id, reference.toLowerCase()), eq(schema.templates.handle, reference)) : eq(schema.templates.handle, reference);
  const rows = await db.select().from(schema.templates).where(and(named, isNull(schema.templates.deletedAt), isNull(schema.templates.universeId)));
  return rows.find(row => row.id === reference.toLowerCase()) ?? rows[0];
}

async function requireTemplate(db: Reader, reference: string): Promise<TemplateRow> {
  const template = await findTemplate(db, reference);
  if (!template) throw new GateRefusal(404, "template not found");
  return template;
}

async function lockTemplateLinks(db: Pick<Store, "execute">): Promise<void> {
  await db.execute(sql`SELECT pg_advisory_xact_lock(${TEMPLATE_LINK_LOCK})`);
}

/// Thrown to roll a dry run's transaction back with the result it computed.
class DryRunRollback<T> extends Error {
  constructor(readonly result: T) { super("dry run"); }
}

/// Run a change under the link lock in one transaction. A dry run computes
/// the same result and then rolls back.
async function linkTransaction<T>(ctx: AppContext, dryRun: boolean, change: (tx: Executor) => Promise<T>): Promise<T> {
  try {
    return await ctx.db.transaction(async tx => {
      await lockTemplateLinks(tx);
      const result = await change(tx);
      if (dryRun) throw new DryRunRollback(result);
      return result;
    });
  } catch (error) {
    if (error instanceof DryRunRollback) return error.result as T;
    throw error;
  }
}

/// Bring the shared vault lists of universes whose own vault choices a
/// committed change added to, from their rules, choices and installed
/// templates. Their lists already held those vaults, so a failure only
/// leaves the order stale until the next reconcile; it is logged.
async function reconcileAfter(ctx: AppContext, universeIds: readonly string[]): Promise<void> {
  if (!universeIds.length) return;
  try { await reconcileUniverseVaultLists(ctx, [...new Set(universeIds)]); }
  catch (error) { console.error("[templates] Bringing shared vault lists up to date after an unlink failed", errorMessage(error)); }
}

// --- links ---------------------------------------------------------------------

interface LinkKey { universeId: string; templateId: string }

interface LinkSync {
  /// New links, and links being removed that are wanted again.
  added: LinkKey[];
  /// Links that end with an uninstall: what they manage is removed.
  removed: LinkKey[];
  /// Links that end and leave their resources as local copies: unlinked
  /// installs, and copies, which have nothing to remove.
  unlinked: LinkKey[];
  /// Links that stay, including those whose way of applying changed.
  kept: LinkKey[];
  /// Kept installs whose rule now hands the template out as a copy: unlinked,
  /// they are copies from now on.
  toStarter: LinkKey[];
  /// Kept copies whose rule now installs the template: applied as installs.
  toManaged: LinkKey[];
  /// Universes whose own vault choices an unlink added to, to reconcile once
  /// the change commits.
  vaultChoices: string[];
}

interface SyncOptions {
  /// Refuse a change that would link a universe to more templates than allowed.
  enforceLimit?: boolean;
  /// Which links that end are unlinked rather than uninstalled.
  unlink?: (key: LinkKey) => boolean;
  /// The vaults a template listed before a change replaced its content in
  /// `state`: its installs still hold them, so an unlink or a switch to
  /// starter counts them with the new ones.
  previousVaults?: { templateId: string; vaults: readonly string[] };
}

function linkWhere(keys: readonly LinkKey[], universeColumn: typeof schema.universeTemplates.universeId | typeof schema.universeTemplateResources.universeId, templateColumn: typeof schema.universeTemplates.templateId | typeof schema.universeTemplateResources.templateId) {
  return or(...keys.map(key => and(eq(universeColumn, key.universeId), eq(templateColumn, key.templateId))));
}

function keyIn(keys: readonly LinkKey[], key: LinkKey): boolean {
  return keys.some(candidate => candidate.universeId === key.universeId && candidate.templateId === key.templateId);
}

/// What a status change gives a link: a new apply request, so that an apply
/// under way leaves it to the next one, and no backoff.
const ANEW = { nextAttemptAt: null, attempts: 0, applyRequest: sql`gen_random_uuid()` };

/// Bring the link rows of `universes` to what the rules and choices in
/// `state` give them. A wanted link that is missing is added as pending; one
/// being removed is installed again over what is left, or, wanted as a copy,
/// unlinked and copied. A kept install whose rule turns starter (one that
/// was applied, or holds ownership rows) is unlinked and becomes a copy; a
/// pending link that holds none is a copy still to be made. A kept copy whose rule
/// turns managed is applied as an install. A link no longer wanted ends: a
/// copy has nothing to remove and goes, an unlinked install leaves its
/// resources as local copies and its vaults as the universe's own choices,
/// and an uninstall sets it removing for the background loop, which removes
/// what it manages and then the link. Links already being removed stay so.
async function syncLinks(ctx: AppContext, tx: Executor, state: TemplateState, universes: readonly ManagedUniverse[], options: SyncOptions = {}): Promise<LinkSync> {
  const sync: LinkSync = { added: [], removed: [], unlinked: [], kept: [], toStarter: [], toManaged: [], vaultChoices: [] };
  if (!universes.length) return sync;
  const existing = await tx.select().from(schema.universeTemplates).where(inArray(schema.universeTemplates.universeId, universes.map(universe => universe.id)));
  const over: ManagedUniverse[] = [];
  const revived: LinkKey[] = [];
  /// Links being removed that are wanted again as copies: they own nothing from now on.
  const revivedCopies: LinkKey[] = [];
  /// Pending links whose rule hands out copies. One that holds ownership
  /// rows is an install to unlink; one that holds none is a copy still to
  /// be made (a new one, or one asked to be made again), left to its apply.
  const pendingCopies: LinkKey[] = [];
  const copiesEnded: LinkKey[] = [];
  const unlinkedInstalls: LinkKey[] = [];
  for (const universe of universes) {
    const wanted = new Map(linkOrder(linksOf(state, universe).values(), handleIn(state)).map(reach => [reach.templateId, reach]));
    const have = existing.filter(link => link.universeId === universe.id);
    // The universe's document is no template: it does not count towards the limit.
    const templates = [...wanted.values()].filter(reach => !reach.document).length;
    if (templates > MAX_UNIVERSE_TEMPLATES && templates > have.filter(link => link.status !== "removing" && !state.documents.has(link.templateId)).length) over.push(universe);
    for (const [templateId, reach] of wanted) {
      const key = { universeId: universe.id, templateId };
      const link = have.find(candidate => candidate.templateId === templateId);
      if (!link) sync.added.push(key);
      else if (link.status === "removing") {
        sync.added.push(key); revived.push(key);
        if (reach.starter) revivedCopies.push(key);
      } else {
        sync.kept.push(key);
        if (reach.starter && (link.status === "applied" || link.status === "incomplete")) sync.toStarter.push(key);
        if (reach.starter && link.status === "pending") pendingCopies.push(key);
        if (!reach.starter && link.status === "copied") sync.toManaged.push(key);
      }
    }
    for (const link of have) {
      if (wanted.has(link.templateId) || link.status === "removing") continue;
      const key = { universeId: universe.id, templateId: link.templateId };
      if (link.status === "copied") { sync.unlinked.push(key); copiesEnded.push(key); }
      else if (options.unlink?.(key)) { sync.unlinked.push(key); unlinkedInstalls.push(key); }
      else sync.removed.push(key);
    }
  }
  if (options.enforceLimit && over.length) throw new GateRefusal(409, `This would install more than ${MAX_UNIVERSE_TEMPLATES} templates in ${nameList(over.map(universe => universe.handle))}; a universe has at most ${MAX_UNIVERSE_TEMPLATES} installed.`);
  for (const batch of batches(pendingCopies)) {
    // Locked before their rows are read: an install under way claims while it holds its link.
    await tx.select({ universeId: schema.universeTemplates.universeId }).from(schema.universeTemplates).where(linkWhere(batch, schema.universeTemplates.universeId, schema.universeTemplates.templateId)).for("update");
    const holding = await tx.selectDistinct({ universeId: schema.universeTemplateResources.universeId, templateId: schema.universeTemplateResources.templateId }).from(schema.universeTemplateResources)
      .where(linkWhere(batch, schema.universeTemplateResources.universeId, schema.universeTemplateResources.templateId));
    sync.toStarter.push(...batch.filter(key => keyIn(holding, key)));
  }
  const universeOf = (key: LinkKey) => universes.find(universe => universe.id === key.universeId)!;
  const vaultsOf = (templateId: string) => {
    const template = templateOf(state, templateId);
    const vaults = template ? templateVaults(contentOf(template)) : [];
    const previous = options.previousVaults?.templateId === templateId ? options.previousVaults.vaults : [];
    return [...new Set([...previous, ...vaults])];
  };
  /// The vaults of an install that ends without removal become the universe's own choices, so its copies keep working.
  const keepVaults = async (key: LinkKey) => {
    const references = vaultsOf(key.templateId);
    if (!references.length) return;
    await convertTemplateVaultsToChoices(ctx, tx, universeOf(key), key.templateId, { references });
    sync.vaultChoices.push(key.universeId);
  };
  const created = sync.added.filter(key => !keyIn(revived, key));
  if (created.length) await tx.insert(schema.universeTemplates).values(created.map(key => ({ ...key, status: "pending" as const }))).onConflictDoNothing();
  // A link being removed still has its rows: installed again over them, nothing is lost.
  if (revived.length) await tx.update(schema.universeTemplates).set({ status: "pending", ...ANEW }).where(and(linkWhere(revived, schema.universeTemplates.universeId, schema.universeTemplates.templateId), eq(schema.universeTemplates.status, "removing")));
  // Wanted again as a copy, it is unlinked instead: what is left stays as
  // local resources, its vaults as the universe's own choices, and the copy
  // creates what is missing.
  for (const batch of batches(revivedCopies)) await tx.delete(schema.universeTemplateResources).where(linkWhere(batch, schema.universeTemplateResources.universeId, schema.universeTemplateResources.templateId));
  for (const key of revivedCopies) await keepVaults(key);
  // A copy has no rows: its entries meet the earlier copies as resources no template owns.
  if (sync.toManaged.length) await tx.update(schema.universeTemplates).set({ status: "pending", ...ANEW }).where(and(linkWhere(sync.toManaged, schema.universeTemplates.universeId, schema.universeTemplates.templateId), eq(schema.universeTemplates.status, "copied")));
  for (const key of sync.toStarter) {
    // The link before its ownership rows, the order an apply locks them in.
    // An install never applied has nothing to keep: it is copied instead.
    const applied = schema.universeTemplates.appliedHash;
    await tx.update(schema.universeTemplates).set({
      status: sql`CASE WHEN ${applied} IS NULL THEN 'pending' ELSE 'copied' END`,
      appliedAt: sql`CASE WHEN ${applied} IS NULL THEN ${schema.universeTemplates.appliedAt} ELSE COALESCE(${schema.universeTemplates.appliedAt}, now()) END`, ...ANEW,
    }).where(and(eq(schema.universeTemplates.universeId, key.universeId), eq(schema.universeTemplates.templateId, key.templateId)));
    await tx.delete(schema.universeTemplateResources).where(and(eq(schema.universeTemplateResources.universeId, key.universeId), eq(schema.universeTemplateResources.templateId, key.templateId)));
    await keepVaults(key);
  }
  for (const batch of batches([...copiesEnded, ...unlinkedInstalls])) {
    await tx.delete(schema.universeTemplates).where(linkWhere(batch, schema.universeTemplates.universeId, schema.universeTemplates.templateId));
    await tx.delete(schema.universeTemplateResources).where(linkWhere(batch, schema.universeTemplateResources.universeId, schema.universeTemplateResources.templateId));
  }
  for (const key of unlinkedInstalls) await keepVaults(key);
  for (const batch of batches(sync.removed)) {
    // Locked before their rows are counted: an apply that claims holds its
    // link, so its claims are seen once it commits.
    await tx.select({ universeId: schema.universeTemplates.universeId }).from(schema.universeTemplates).where(linkWhere(batch, schema.universeTemplates.universeId, schema.universeTemplates.templateId)).for("update");
    const holding = await tx.selectDistinct({ universeId: schema.universeTemplateResources.universeId, templateId: schema.universeTemplateResources.templateId }).from(schema.universeTemplateResources)
      .where(linkWhere(batch, schema.universeTemplateResources.universeId, schema.universeTemplateResources.templateId));
    // Nothing to remove and no vault to detach: the link ends at once.
    const atOnce = batch.filter(key => !keyIn(holding, key) && !vaultsOf(key.templateId).length);
    const later = batch.filter(key => !keyIn(atOnce, key));
    if (atOnce.length) await tx.delete(schema.universeTemplates).where(linkWhere(atOnce, schema.universeTemplates.universeId, schema.universeTemplates.templateId));
    if (later.length) await tx.update(schema.universeTemplates).set({ status: "removing", ...ANEW }).where(linkWhere(later, schema.universeTemplates.universeId, schema.universeTemplates.templateId));
  }
  return sync;
}

function batches<T>(items: readonly T[], size = 100): T[][] {
  const result: T[][] = [];
  for (let index = 0; index < items.length; index += size) result.push(items.slice(index, index + size));
  return result;
}

/// Set links to be applied again from now, keeping their ownership rows. A
/// new apply request tells an apply already under way that it started from
/// an earlier state, so it leaves the link pending. A link being removed
/// stays removing; a copy is left alone, since later template changes do not
/// reach it, unless `copies` asks to copy it again.
async function markPending(db: Pick<Store, "update">, where: SQL | undefined, options: { copies?: boolean } = {}): Promise<number> {
  const status = schema.universeTemplates.status;
  const rows = await db.update(schema.universeTemplates).set({ status: sql`CASE WHEN ${status} = 'removing' THEN 'removing' ELSE 'pending' END`, ...ANEW })
    .where(options.copies ? where : and(where, ne(status, "copied"))).returning({ universeId: schema.universeTemplates.universeId });
  return rows.length;
}

/// Lock a link for an apply's transaction. Every writer takes its locks in
/// one order, so that none waits on another in a cycle: the template and the
/// universe first (here for key share, which a claim's foreign keys need
/// anyway), then the link, then its ownership rows.
async function lockLink(tx: Executor, universeId: string, templateId: string): Promise<LinkRow | undefined> {
  await tx.select({ id: schema.templates.id }).from(schema.templates).where(eq(schema.templates.id, templateId)).for("key share");
  await tx.select({ id: schema.universes.id }).from(schema.universes).where(eq(schema.universes.id, universeId)).for("key share");
  const [link] = await tx.select().from(schema.universeTemplates).where(and(eq(schema.universeTemplates.universeId, universeId), eq(schema.universeTemplates.templateId, templateId))).for("update");
  return link;
}

/// Bring one universe's links to what the rules and its choices give it.
/// Returns the universe, or null when it is not managed (not active or
/// archived). With `lockTimeoutMs` it fails rather than wait longer for
/// the link lock.
export async function syncUniverseTemplateLinks(ctx: AppContext, universeId: string, options: { lockTimeoutMs?: number } = {}): Promise<ManagedUniverse | null> {
  return ctx.db.transaction(async tx => {
    if (options.lockTimeoutMs !== undefined) await tx.execute(sql`SELECT set_config('lock_timeout', ${`${Math.max(1, Math.ceil(options.lockTimeoutMs))}ms`}, true)`);
    await lockTemplateLinks(tx);
    const universe = await managedUniverseById(tx, universeId);
    if (!universe) return null;
    await syncLinks(ctx, tx, await loadTemplateState(tx), [universe]);
    return universe;
  });
}

/// Bring every managed universe's links to what the rules and choices give
/// them. Database only: the background loop runs it now and then as a
/// safety net for universes that became managed by another path.
export async function syncAllTemplateLinks(ctx: AppContext): Promise<LinkSync> {
  return ctx.db.transaction(async tx => {
    await lockTemplateLinks(tx);
    const state = await loadTemplateState(tx);
    if (!state.rules.length) {
      // Without rules no universe is linked; only stale links remain to end.
      const stale = await tx.select({ universeId: schema.universeTemplates.universeId }).from(schema.universeTemplates).where(ne(schema.universeTemplates.status, "removing")).limit(1);
      if (!stale.length) return { added: [], removed: [], unlinked: [], kept: [], toStarter: [], toManaged: [], vaultChoices: [] };
    }
    return syncLinks(ctx, tx, state, await managedUniverses(tx));
  });
}

// --- live state ----------------------------------------------------------------

interface UniverseLive {
  live: LiveState;
  /// The shared vaults the universe has, when asked for.
  vaults?: Array<{ vaultId: string; handle: string | null }>;
}

function callOptions(signal?: AbortSignal) {
  return { signal: signal ? AbortSignal.any([AbortSignal.timeout(RUNTIME_TIMEOUT_MS), signal]) : AbortSignal.timeout(RUNTIME_TIMEOUT_MS) };
}

/// The workspaces among `entries` declared managed: their heads are read to
/// decide whether to replace them.
function managedWorkspaces(entries: readonly TemplateEntry[]): string[] {
  return [...new Set(entries.filter(entry => entry.kind === "workspace" && workspaceContents(entry.body) === "managed").map(entry => entry.resourceId))];
}

/// Where the snapshots the workspaces of a template or universe document
/// name are kept: a universe document's in the universe it applies to,
/// which the CLI loads them into; a template's in the template store.
function snapshotSource(ctx: AppContext, universe: ManagedUniverse, document: boolean, signal?: AbortSignal): () => Promise<SnapshotSource> {
  const targetUniverseId = universe.lightspeedUniverseId;
  return async () => {
    if (document) return { client: deploymentClient(ctx.env, targetUniverseId), universeId: targetUniverseId, copy: null };
    const sourceUniverseId = await templateStoreUniverseId(ctx);
    return {
      client: await templateStoreClient(ctx), universeId: sourceUniverseId,
      async copy(snapshotRef) {
        // One request can now move a whole workspace. Respect the caller's
        // earlier deadline while allowing background copies up to the lease.
        const limit = AbortSignal.timeout(PASS_LEASE_MS);
        const result = await deploymentClient(ctx.env).call("deployment/vfs/snapshots/copy",
          { sourceUniverseId, targetUniverseId, snapshotRef }, { signal: signal ? AbortSignal.any([signal, limit]) : limit });
        return result.snapshotRef;
      },
    };
  };
}

/// The files of the workspaces among `entries`, by workspace id.
function entryFiles(ctx: AppContext, universe: ManagedUniverse, document: boolean, entries: readonly TemplateEntry[], signal?: AbortSignal): Promise<Map<string, WorkspaceFiles>> {
  const workspaces = entries.filter(entry => entry.kind === "workspace").map(entry => entry.body as TemplateWorkspace);
  return declaredFiles(workspaces, snapshotSource(ctx, universe, document, signal), () => callOptions(signal));
}

/// What the universe has of each kind a template writes, the head manifests
/// of the workspaces `heads` names that exist, and, when asked, its shared
/// vaults. Read with the Platform's runtime token.
async function readLive(ctx: AppContext, universe: ManagedUniverse, options: { vaults?: boolean; heads?: readonly string[]; signal?: AbortSignal } = {}): Promise<UniverseLive> {
  const client = deploymentClient(ctx.env, universe.lightspeedUniverseId);
  const call = () => callOptions(options.signal);
  const [credentials, defaults, servers, profiles, workspaces, vaults] = await Promise.all([
    client.call("credentials/list", { vault: universe.lightspeedUniverseId }, call()),
    client.call("models/defaults/read", {}, call()),
    client.call("mcp/servers/list", {}, call()),
    client.call("profiles/list", {}, call()),
    client.call("vfs/workspaces/list", {}, call()),
    options.vaults ? readSharedVaults(ctx, universe, options.signal) : Promise.resolve(undefined),
  ]);
  const listed = workspaces.workspaces ?? [];
  const heads = await Promise.all((options.heads ?? []).flatMap(workspaceId => {
    const workspace = listed.find(candidate => candidate.workspaceId === workspaceId);
    return workspace ? [client.call("vfs/snapshots/read", { snapshotRef: workspace.headSnapshotRef }, call()).then(snapshot => [workspaceId, asManifest(snapshot.manifest) as TemplateManifest] as const)] : [];
  }));
  const modelDefaults = new Map<string, LiveResource>();
  for (const slot of ["agentRun", "speechToText"] as const) {
    const model = defaults.defaults[slot];
    if (model !== undefined && model !== null) modelDefaults.set(slot, { revision: null, value: model });
  }
  return {
    live: {
      credential: new Map((credentials.credentials ?? []).map(credential => [credential.credentialId, { revision: null, value: credential }])),
      modelDefault: modelDefaults,
      mcpServer: new Map((servers.servers ?? []).map(server => [server.serverId, { revision: server.revision, value: server }])),
      profile: new Map((profiles.profiles ?? []).map(profile => [String(profile.profileId), { revision: profile.revision }])),
      workspace: new Map(listed.map(workspace => [workspace.workspaceId, { revision: workspace.revision, value: { displayName: workspace.displayName ?? null, headSnapshotRef: workspace.headSnapshotRef } }])),
      heads: new Map(heads),
    },
    ...(vaults ? { vaults } : {}),
  };
}

/// The shared vaults a universe has, in lookup order.
async function readSharedVaults(ctx: AppContext, universe: ManagedUniverse, signal?: AbortSignal): Promise<Array<{ vaultId: string; handle: string | null }>> {
  const { vaults = [] } = await deploymentClient(ctx.env, universe.lightspeedUniverseId).call("vaults/list", {}, callOptions(signal));
  return vaults.filter(vault => !vault.own).map(vault => ({ vaultId: vault.vaultId, handle: vault.handle ?? null }));
}

/// Write one entry with the Platform's runtime token and no actor. Returns
/// the revision the runtime gave the resource, for kinds that have one.
/// Workspaces are written by `writeWorkspace`.
async function writeEntry(ctx: AppContext, universe: ManagedUniverse, entry: TemplateEntry, live: LiveResource | undefined, signal?: AbortSignal): Promise<number | null> {
  const client = deploymentClient(ctx.env, universe.lightspeedUniverseId);
  switch (entry.kind) {
    case "credential": {
      // No secret is ever sent: the stored value, if any, is kept, and so is
      // its expiry, which belongs to the value a member set.
      const { expiresAtMs: _declared, ...settings } = entry.body;
      const expiresAtMs = (live?.value as { expiresAtMs?: unknown } | undefined)?.expiresAtMs;
      await client.call("credentials/put", { ...settings, ...(expiresAtMs !== undefined && expiresAtMs !== null ? { expiresAtMs } : {}), vault: universe.lightspeedUniverseId, credentialId: entry.resourceId } as never, callOptions(signal));
      return null;
    }
    case "modelDefault":
      await client.call("models/defaults/put", { slot: entry.resourceId, model: entry.body } as never, callOptions(signal));
      return null;
    case "mcpServer":
      return (await client.call("mcp/servers/put", { server: withCarriedSignIn(entry.body, live?.value) } as never, callOptions(signal))).server.revision;
    case "profile":
      return (await client.call("profiles/put", { profile: entry.body } as never, callOptions(signal))).profile.revision;
    case "workspace":
      throw new Error("workspaces are written by writeWorkspace");
  }
}

/// Remove the resource a row records, with the Platform's runtime token. A
/// resource that is already gone, absent from `live` or answered as not
/// found, counts as removed. A removed model default clears its slot; a
/// removed credential is revoked, value and all. A removed workspace is
/// deleted with its files; an open one is released instead, by the caller.
async function removeResource(ctx: AppContext, universe: ManagedUniverse, row: OwnershipRow, live: LiveState, signal?: AbortSignal): Promise<void> {
  const client = deploymentClient(ctx.env, universe.lightspeedUniverseId);
  const gone = (error: unknown) => { if (!(error instanceof LightspeedApiError && error.kind === "notFound")) throw error; };
  switch (row.kind) {
    case "profile":
      if (live.profile.has(row.resourceId)) await client.call("profiles/delete", { profileId: row.resourceId } as never, callOptions(signal)).catch(gone);
      return;
    case "mcpServer":
      if (live.mcpServer.has(row.resourceId)) await client.call("mcp/servers/delete", { serverId: row.resourceId }, callOptions(signal)).catch(gone);
      return;
    case "modelDefault":
      if (live.modelDefault.has(row.resourceId)) await client.call("models/defaults/put", { slot: row.resourceId, model: null } as never, callOptions(signal));
      return;
    case "credential": {
      const credential = live.credential.get(row.resourceId)?.value as { status?: unknown } | undefined;
      if (credential && credential.status !== "revoked") await client.call("credentials/revoke", { vault: universe.lightspeedUniverseId, credentialId: row.resourceId }, callOptions(signal)).catch(gone);
      return;
    }
    case "workspace":
      if (live.workspace.has(row.resourceId)) await deleteWorkspace(client, row.resourceId, () => callOptions(signal));
      return;
  }
}

/// A refusal of the entry itself: the runtime answered and will answer the
/// same until the entry or the universe changes. Anything else (network,
/// timeout, an unavailable runtime) is transient.
export function isEntryRefusal(error: unknown): error is LightspeedApiError {
  return error instanceof LightspeedApiError && error.status >= 400 && error.status < 500 && ![401, 408, 429].includes(error.status);
}

/// A workspace head that kept moving under an apply: transient, retried later.
function isHeadConflict(error: unknown): boolean {
  return error instanceof LightspeedApiError && error.kind === "conflict";
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : "unknown error";
}

// --- shared vaults of an apply -------------------------------------------------

/// A universe's vault list as an apply reconciled it, or the runtime's
/// refusal of the list.
interface VaultStep {
  result?: UniverseVaultReconcile;
  refusal?: string;
}

/// Bring the universe's shared vault list to its computed list, which holds
/// the vaults its installed templates list where their rules allow. Runs on
/// its own connection, under the link and vault locks, outside any
/// transaction of the apply. A refusal is kept for the report; anything
/// else is thrown as transient.
async function reconcileVaults(ctx: AppContext, universe: ManagedUniverse): Promise<VaultStep> {
  try { return { result: (await reconcileUniverseVaultLists(ctx, [universe.id])).get(universe.id) }; }
  catch (error) {
    if (error instanceof GateRefusal) return { refusal: error.message };
    throw error;
  }
}

const DENIED_VAULT: Readonly<Record<DeniedTemplateVault["reason"], string>> = {
  notOffered: "Not offered to this universe by the vault's rules.",
  limit: `The universe already uses the most shared vaults it can (${MAX_SHARED_UNIVERSE_VAULTS}).`,
  unknown: "No shared vault has this handle or id.",
};

/// What an apply did with each vault a template lists: attached by this
/// apply, already attached, or not given to the universe, which leaves the
/// install incomplete.
function vaultOutcomes(templateId: string, references: readonly string[], attached: ReadonlyArray<{ vaultId: string; handle: string | null }>, step: VaultStep): TemplateEntryOutcome[] {
  return references.map(vault => {
    const base = { kind: "vault" as const, resourceId: vault };
    const found = attached.find(candidate => candidate.vaultId.toLowerCase() === vault.toLowerCase() || candidate.handle === vault);
    if (found) return { ...base, outcome: step.result && !step.result.before?.includes(found.vaultId) && step.result.list.includes(found.vaultId) ? "created" as const : "unchanged" as const };
    if (step.refusal) return { ...base, outcome: "failed" as const, message: step.refusal };
    const denied = step.result?.denied.find(candidate => candidate.templateId === templateId && candidate.vault === vault);
    return { ...base, outcome: "skipped" as const, message: DENIED_VAULT[denied?.reason ?? "notOffered"] };
  });
}

/// A refused shared vault list reported where no vault the template lists
/// shows it: on the vaults the link's last report named that the template
/// no longer lists (the detach the runtime refused), or, with none, on the
/// template's vaults as a whole.
function refusedListOutcomes(references: readonly string[], previous: unknown, refusal: string): TemplateEntryOutcome[] {
  const listed = new Set(references.map(reference => reference.toLowerCase()));
  const dropped = [...new Set(((previous as TemplateApplyReport | null)?.entries ?? [])
    .filter(entry => entry.kind === "vault" && !listed.has(entry.resourceId.toLowerCase())).map(entry => entry.resourceId))];
  const failed = (resourceId: string): TemplateEntryOutcome => ({ kind: "vault", resourceId, outcome: "failed", message: refusal });
  return dropped.length ? dropped.map(failed) : [failed(references.join(", "))];
}

// --- apply ---------------------------------------------------------------------

export type ApplyResult = "applied" | "incomplete" | "copied" | "pending" | "gone";

/// Applies of one link on this replica run one after another.
const running = new Map<string, Promise<ApplyResult>>();

/// Apply one link: install the template (write its entries, deciding each by
/// the ownership record, and remove what it no longer declares), copy it for
/// a starter rule, or remove what it manages when the link is being removed.
/// A transient failure leaves the link due again with a growing delay;
/// `signal` stops an apply early (a time limit), which leaves it to be
/// finished by the background loop. `stage` applies one step of a
/// universe document: its credentials, or the rest.
export async function applyLink(ctx: AppContext, universeId: string, templateId: string, options: { signal?: AbortSignal; stage?: ApplyStage } = {}): Promise<ApplyResult> {
  const key = `${universeId}:${templateId}`;
  const current = (running.get(key) ?? Promise.resolve("gone" as ApplyResult)).catch(() => "gone" as ApplyResult).then(() => applyLinkNow(ctx, universeId, templateId, options.signal, options.stage));
  running.set(key, current);
  try { return await current; }
  finally { if (running.get(key) === current) running.delete(key); }
}

interface Decided {
  entry: TemplateEntry;
  decision: EntryDecision;
  /// The entry's ownership row before the apply, whoever holds it.
  row?: OwnershipRow | undefined;
  /// Why the entry is not written: a profile attaching a managed workspace with `edit`.
  refused?: string;
}

/// The link an apply started from: which link (one ended and linked again is
/// another), its apply request, its status and its last report at the time.
type Requested = Pick<LinkRow, "applyRequest" | "createdAt" | "status" | "report">;

function sameLink(link: Pick<LinkRow, "createdAt">, requested: Pick<Requested, "createdAt">): boolean {
  return link.createdAt.getTime() === requested.createdAt.getTime();
}

/// Whether a link is still the one an apply started from, with nothing asked
/// of it since.
function sameRequest(link: Pick<LinkRow, "createdAt" | "applyRequest">, requested: Requested): boolean {
  return sameLink(link, requested) && link.applyRequest === requested.applyRequest;
}

/// Everything one apply works from.
interface ApplyRun {
  ctx: AppContext;
  universe: ManagedUniverse;
  template: TemplateRow;
  requested: Requested;
  startedAt: Date;
  signal?: AbortSignal;
  handleOf: (templateId: string) => string;
  /// One step of a universe document's apply; the whole of it when absent.
  stage?: ApplyStage;
  /// For the `rest` step: what the credentials step did, reported again.
  carried: TemplateEntryOutcome[];
}

type ApplyMode = "install" | "copy" | "remove";

async function applyLinkNow(ctx: AppContext, universeId: string, templateId: string, signal?: AbortSignal, stage?: ApplyStage): Promise<ApplyResult> {
  const startedAt = new Date();
  // Read before the state the apply works from: a change made later sets the
  // link to be applied again with a new request, and this apply then leaves
  // it to the next one instead of settling it with what it read.
  const [requested] = await ctx.db.select({ applyRequest: schema.universeTemplates.applyRequest, createdAt: schema.universeTemplates.createdAt, status: schema.universeTemplates.status, report: schema.universeTemplates.report })
    .from(schema.universeTemplates).where(and(eq(schema.universeTemplates.universeId, universeId), eq(schema.universeTemplates.templateId, templateId)));
  if (!requested) return "gone";
  const universe = await managedUniverseById(ctx.db, universeId);
  if (!universe) return "gone";
  const state = await loadTemplateState(ctx.db);
  const template = templateOf(state, templateId);
  if (!template) return "gone";
  const reach = template.deletedAt === null ? linksOf(state, universe).get(templateId) : undefined;
  let step = template.universeId !== null ? stage : undefined;
  let carried: TemplateEntryOutcome[] = [];
  if (step === "rest") {
    // The credentials step of this content reported its credentials: the
    // rest reports them again, so that the link's status covers them.
    // Without that step, the rest writes the credentials too.
    const previous = requested.report as TemplateApplyReport | null;
    if (previous?.hash === template.contentHash && previous.error === undefined) carried = previous.entries.filter(entry => entry.kind === "credential" && entry.outcome !== "removed");
    else step = undefined;
  }
  const run: ApplyRun = { ctx, universe, template, requested, startedAt, ...(signal ? { signal } : {}), ...(step ? { stage: step } : {}), carried, handleOf: handleIn(state) };
  if (requested.status === "removing" || !reach?.linked) {
    // A copy no longer wanted has nothing to remove; its link ends with the change that ended it.
    return requested.status === "copied" ? "gone" : removeLink(run);
  }
  return reach.starter ? copyLink(run) : installLink(run, reach.takeOver);
}

function outcomeOf(entry: Pick<TemplateEntry, "kind" | "resourceId">, outcome: TemplateEntryOutcome["outcome"], details: Partial<Pick<TemplateEntryOutcome, "heldByTemplate" | "message">> = {}): TemplateEntryOutcome {
  return { kind: entry.kind, resourceId: entry.resourceId, outcome, ...details };
}

function skippedOutcome(entry: TemplateEntry, heldByTemplate: string | null): TemplateEntryOutcome {
  const message = heldByTemplate ? `${capitalized(ownerPhrase(heldByTemplate))} owns this id.` : `An existing ${KIND_NAME[entry.kind]} that no template owns has this id.`;
  return outcomeOf(entry, "skipped", { heldByTemplate, message });
}

function capitalized(text: string): string {
  return text.charAt(0).toUpperCase() + text.slice(1);
}

function presentOutcome(entry: TemplateEntry, heldByTemplate?: string): TemplateEntryOutcome {
  return outcomeOf(entry, "present", { message: heldByTemplate ? `${capitalized(ownerPhrase(heldByTemplate))} manages this id; the copy leaves it alone.` : "Already in the universe; the copy leaves it alone." });
}

function writtenOutcome(action: EntryDecision["action"]): TemplateEntryOutcome["outcome"] {
  return action === "create" ? "created" : action === "takeOver" ? "takenOver" : action === "update" ? "updated" : "unchanged";
}

function localEditMessage(entry: TemplateEntry, template: Pick<TemplateRow, "universeId">): string {
  return `The ${KIND_NAME[entry.kind]} had been changed outside the Platform; the change was replaced with the ${template.universeId === null ? "template" : "document"}'s entry.`;
}

/// The message of a managed workspace whose head is replaced while it holds
/// files its owner did not write, such as an open workspace switched to
/// managed.
function replacedContentsMessage(template: Pick<TemplateRow, "universeId">): string {
  return `The workspace's files are replaced with the ${template.universeId === null ? "template" : "document"}'s files; what was written into it is no longer in its head.`;
}

/// The message an entry's write reports, if any.
function decisionMessage(entry: TemplateEntry, decision: EntryDecision, template: Pick<TemplateRow, "universeId">): Pick<TemplateEntryOutcome, "message"> {
  return decision.localEdit ? { message: localEditMessage(entry, template) } : decision.replacesContents ? { message: replacedContentsMessage(template) } : {};
}

/// The workspaces of a universe owned as managed by an install other than
/// `templateId`: by what each owner now declares, or, for one it no longer
/// declares, by how it was last written. With `own`, this install's entries
/// declared managed count too.
async function managedWorkspaceIds(db: Reader, rows: readonly OwnershipRow[], templateId: string, own: readonly TemplateEntry[] = []): Promise<Set<string>> {
  const others = rows.filter(row => row.kind === "workspace" && row.templateId !== templateId);
  const ids = new Set(own.filter(entry => entry.kind === "workspace" && workspaceContents(entry.body) === "managed").map(entry => entry.resourceId));
  if (!others.length) return ids;
  const owners = await db.select({ id: schema.templates.id, content: schema.templates.content }).from(schema.templates).where(inArray(schema.templates.id, [...new Set(others.map(row => row.templateId))]));
  for (const row of others) {
    const content = owners.find(owner => owner.id === row.templateId)?.content;
    if ((declaredContents(content, row.resourceId) ?? rowContents(row)) === "managed") ids.add(row.resourceId);
  }
  return ids;
}

/// The refusal of a profile entry that attaches one of `managed` with
/// `edit`, or undefined.
function editRefusal(entry: TemplateEntry, managed: ReadonlySet<string>): string | undefined {
  if (entry.kind !== "profile") return undefined;
  const workspaceId = editAttachments(entry.body.config).find(id => managed.has(id));
  return workspaceId === undefined ? undefined : `The profile ${managedEditMessage(workspaceId)}.`;
}

/// The kinds an apply of `template` releases instead of removing: those a
/// universe document leaves out. Their ownership rows go and their
/// resources stay.
function releasedKinds(template: TemplateRow): Set<string> {
  return template.universeId === null ? new Set() : absentKinds(contentOf(template));
}

/// Whether an apply settles its link with a status and the applied hash.
/// Only a full or `rest` apply does: the credentials step of a universe
/// document records its report and leaves the link pending.
function settlesLink(run: Pick<ApplyRun, "stage">): boolean {
  return run.stage !== "credentials";
}

/// Install: attach the template's vaults, decide and claim each entry under
/// the link's lock, write, then remove what the template no longer
/// declares, and settle the link with the report.
async function installLink(run: ApplyRun, takeOver: boolean): Promise<ApplyResult> {
  const { ctx, universe, template, requested, signal, handleOf, stage } = run;
  const universeId = universe.id;
  const templateId = template.id;
  const content = contentOf(template);
  const allEntries = templateEntries(content);
  const entries = stageEntries(allEntries, stage);
  const references = templateVaults(content);
  const released = stage === "credentials" ? new Set<string>() : releasedKinds(template);

  // Shared vaults first: the runtime refuses an MCP server that names one the universe lacks.
  let vaults: VaultStep = {};
  if (references.length || reportsVaults(requested.report)) {
    try { vaults = await reconcileVaults(ctx, universe); }
    catch (error) { return finishFailed(run, [], error, "install"); }
  }
  let live: UniverseLive;
  let files: Map<string, WorkspaceFiles>;
  try {
    live = await readLive(ctx, universe, { vaults: references.length > 0, heads: managedWorkspaces(entries), ...(signal ? { signal } : {}) });
    files = await entryFiles(ctx, universe, template.universeId !== null, entries, signal);
  }
  catch (error) { return finishFailed(run, [], error, "install"); }

  // Decide and claim under the link's lock: a claim is recorded before its
  // resource is written, so a stop in between leaves a claim the next apply
  // completes, never a resource that looks like someone else's.
  const decided = await ctx.db.transaction(async tx => {
    const link = await lockLink(tx, universeId, templateId);
    if (!link) return "gone" as const;
    if (!sameRequest(link, requested)) return "pending" as const;
    const rows = await tx.select().from(schema.universeTemplateResources).where(eq(schema.universeTemplateResources.universeId, universeId)) as OwnershipRow[];
    const items: Decided[] = entries.map(entry => {
      const row = rows.find(candidate => candidate.kind === entry.kind && candidate.resourceId === entry.resourceId);
      return { entry, row, decision: decideEntry(entry, row, live.live[entry.kind].get(entry.resourceId), templateId, takeOver, handleOf, live.live.heads.get(entry.resourceId), files.get(entry.resourceId)?.manifest) };
    });
    // A profile that would attach a managed workspace with `edit` is not
    // written: managed workspaces are read-only.
    if (items.some(({ entry }) => entry.kind === "profile")) {
      const managed = await managedWorkspaceIds(tx, rows, templateId, items.filter(({ decision }) => decision.action !== "skip").map(({ entry }) => entry));
      for (const item of items) {
        const refusal = item.decision.action === "skip" ? undefined : editRefusal(item.entry, managed);
        if (refusal) { item.refused = refusal; item.decision = { ...item.decision, write: false, claim: false }; }
      }
    }
    const claims = items.filter(item => item.decision.claim);
    if (claims.length) {
      const inserted = await tx.insert(schema.universeTemplateResources).values(claims.map(({ entry }) => ({ universeId, kind: entry.kind, resourceId: entry.resourceId, templateId, entryHash: null, revision: null })))
        .onConflictDoNothing().returning({ kind: schema.universeTemplateResources.kind, resourceId: schema.universeTemplateResources.resourceId });
      const won = new Set(inserted.map(entryKey));
      const lost = claims.filter(({ entry }) => !won.has(entryKey(entry)));
      if (lost.length) {
        // Another template claimed the id since it was read.
        const holders = await tx.select().from(schema.universeTemplateResources).where(and(eq(schema.universeTemplateResources.universeId, universeId), inArray(schema.universeTemplateResources.resourceId, lost.map(({ entry }) => entry.resourceId))));
        for (const item of lost) {
          const holder = holders.find(row => entryKey(row) === entryKey(item.entry));
          item.decision = { action: "skip", write: false, claim: false, heldByTemplate: holder ? handleOf(holder.templateId) : null };
        }
      }
    }
    // Sections a universe document leaves out are released: it no longer manages them.
    if (released.size) {
      await tx.delete(schema.universeTemplateResources).where(and(eq(schema.universeTemplateResources.universeId, universeId), eq(schema.universeTemplateResources.templateId, templateId),
        inArray(schema.universeTemplateResources.kind, [...released] as OwnershipRow["kind"][])));
    }
    // The credentials step removes nothing.
    const dropped = stage === "credentials" ? [] : droppedRows(rows, allEntries, templateId).filter(row => !released.has(row.kind));
    return { items, dropped: inRemovalOrder(dropped) };
  });
  if (typeof decided === "string") return decided;

  const client = deploymentClient(ctx.env, universe.lightspeedUniverseId);
  const call = () => callOptions(signal);
  const outcomes: TemplateEntryOutcome[] = [];
  /// Writes to record on the rows; a revision of undefined keeps the row's.
  const confirmed: Array<{ entry: TemplateEntry; revision: number | null | undefined }> = [];
  const unclaimed: TemplateEntry[] = [];
  const removed: OwnershipRow[] = [];
  let failure: unknown;
  /// Set once the link is found ended or asked for again since it was decided.
  let superseded = false;
  /// Whether the apply has stopped: a transient failure, the time limit, or a superseded link.
  const stopped = () => {
    if (failure === undefined && signal?.aborted) failure = signal.reason;
    return failure !== undefined || superseded;
  };
  /// Whether the link is still the one decided for, with nothing asked of it
  /// since. Checked before anything the template no longer declares is
  /// removed: an unlink or a switch to starter meanwhile keeps it as a local
  /// resource, and a new request leaves it to the next apply, which decides anew.
  const current = async () => {
    if (stopped()) return false;
    const [link] = await ctx.db.select({ createdAt: schema.universeTemplates.createdAt, applyRequest: schema.universeTemplates.applyRequest }).from(schema.universeTemplates)
      .where(and(eq(schema.universeTemplates.universeId, universeId), eq(schema.universeTemplates.templateId, templateId)));
    superseded = !link || !sameRequest(link, requested);
    return !superseded;
  };
  const giveUp = ({ entry, decision }: Decided) => { if (decision.claim || decision.action === "create") unclaimed.push(entry); };

  /// An open workspace keeps the revision recorded when it was first
  /// written: a managed one compares against it to tell what was written
  /// into it since, once it is switched.
  const recordedRevision = (item: Decided, revision: number | null): number | null | undefined =>
    item.entry.kind === "workspace" && workspaceContents(item.entry.body) === "open" && item.row?.templateId === templateId && item.row.revision !== null ? undefined : revision;

  for (const item of decided.items) {
    const { entry, decision } = item;
    if (failure !== undefined) break;
    if (item.refused) { outcomes.push(outcomeOf(entry, "failed", { message: item.refused })); continue; }
    if (decision.action === "skip") { outcomes.push(skippedOutcome(entry, decision.heldByTemplate ?? null)); continue; }
    const current = live.live[entry.kind].get(entry.resourceId);
    if (!decision.write) { outcomes.push(outcomeOf(entry, "unchanged")); confirmed.push({ entry, revision: recordedRevision(item, current?.revision ?? null) }); continue; }
    if (stopped()) break;
    try {
      if (entry.kind === "workspace") {
        // A workspace claimed as free is created only if it still is.
        const written = await writeWorkspace(client, entry.body as TemplateWorkspace, files.get(entry.resourceId)!, call, { onlyIfAbsent: decision.claim && decision.action === "create" });
        if (written.result === "taken") { outcomes.push(skippedOutcome(entry, null)); giveUp(item); continue; }
        confirmed.push({ entry, revision: recordedRevision(item, written.revision) });
        outcomes.push(outcomeOf(entry, written.result === "unchanged" && decision.action === "update" ? "unchanged" : writtenOutcome(decision.action), written.result === "unchanged" ? {} : decisionMessage(entry, decision, template)));
        continue;
      }
      const revision = await writeEntry(ctx, universe, entry, current, signal);
      confirmed.push({ entry, revision });
      outcomes.push(outcomeOf(entry, writtenOutcome(decision.action), decisionMessage(entry, decision, template)));
    } catch (error) {
      // A workspace head that kept moving is retried later, like an unreachable runtime.
      if (!isEntryRefusal(error) || isHeadConflict(error)) { failure = error; break; }
      outcomes.push(outcomeOf(entry, "failed", { message: error.message }));
      // A claim never confirmed by a write is given up: the id stays with whoever had it.
      giveUp(item);
    }
  }
  // Dropped resources go after the writes, in removal order: what used them
  // was written without them first. An open workspace is released: its row
  // goes and the workspace stays.
  for (const row of decided.dropped) {
    if (!await current()) break;
    if (removalOf(row, content) === "release") { removed.push(row); outcomes.push(outcomeOf(row, "released")); continue; }
    try { await removeResource(ctx, universe, row, live.live, signal); removed.push(row); outcomes.push(outcomeOf(row, "removed")); }
    catch (error) {
      if (!isEntryRefusal(error)) { failure = error; break; }
      outcomes.push(outcomeOf(row, "failed", { message: error.message }));
    }
  }
  // A list refused while a dropped resource still used one of its vaults is
  // tried again now that the resource is gone.
  if (vaults.refusal && failure === undefined && !superseded) {
    try {
      vaults = await reconcileVaults(ctx, universe);
      if (references.length) live.vaults = await readSharedVaults(ctx, universe, signal);
    } catch (error) { failure = error; }
  }
  const listed = vaultOutcomes(templateId, references, live.vaults ?? [], vaults);
  // A refused list fails the apply even when every vault the template lists
  // is attached: what it refused (detaching one the template dropped) stays
  // to be done, so the install is not settled as applied.
  if (vaults.refusal && !listed.some(outcome => outcome.outcome === "failed")) listed.push(...refusedListOutcomes(references, requested.report, vaults.refusal));
  outcomes.unshift(...listed, ...run.carried);

  const report: TemplateApplyReport = { hash: template.contentHash, startedAt: run.startedAt.toISOString(), finishedAt: new Date().toISOString(), entries: outcomes };
  const settled = await ctx.db.transaction(async (tx): Promise<ApplyResult | undefined> => {
    const link = await lockLink(tx, universeId, templateId);
    if (!link) return "gone";
    // Ended and linked again since: the ownership rows are the new link's, and it is pending.
    if (!sameLink(link, requested)) return "pending";
    for (const { entry, revision } of confirmed) {
      await tx.update(schema.universeTemplateResources).set({ entryHash: entry.hash, ...(revision === undefined ? {} : { revision }) }).where(rowWhere(universeId, templateId, entry));
    }
    for (const entry of unclaimed) await tx.delete(schema.universeTemplateResources).where(and(rowWhere(universeId, templateId, entry), isNull(schema.universeTemplateResources.entryHash)));
    for (const row of removed) await tx.delete(schema.universeTemplateResources).where(rowWhere(universeId, templateId, row));
    if (failure !== undefined) return undefined;
    // Set to be applied again since this apply started (a takeover change, an
    // "apply now", an uninstall): left for the next apply, which reads anew.
    if (superseded || link.applyRequest !== requested.applyRequest) return "pending";
    if (!settlesLink(run)) {
      await tx.update(schema.universeTemplates).set({ report: report as unknown as Record<string, unknown> }).where(and(eq(schema.universeTemplates.universeId, universeId), eq(schema.universeTemplates.templateId, templateId)));
      return "pending";
    }
    const status = linkStatus(outcomes);
    await tx.update(schema.universeTemplates).set({ status, appliedHash: template.contentHash, appliedAt: new Date(), attempts: 0, nextAttemptAt: null, report: report as unknown as Record<string, unknown> })
      .where(and(eq(schema.universeTemplates.universeId, universeId), eq(schema.universeTemplates.templateId, templateId)));
    return status;
  });
  return settled ?? finishFailed(run, outcomes, failure, "install");
}

/// The ownership row of a template for one entry or row.
function rowWhere(universeId: string, templateId: string, item: Pick<OwnershipRow, "kind" | "resourceId">) {
  return and(eq(schema.universeTemplateResources.universeId, universeId), eq(schema.universeTemplateResources.kind, item.kind), eq(schema.universeTemplateResources.resourceId, item.resourceId),
    eq(schema.universeTemplateResources.templateId, templateId));
}

/// A starter copy: the template's vaults become the universe's own choices,
/// then every entry whose id is free is created, and nothing is claimed. Afterwards the link is `copied`, with the hash and time of the
/// copy, even when the runtime refused an entry; a copy made again creates
/// only what is missing.
async function copyLink(run: ApplyRun): Promise<ApplyResult> {
  const { ctx, universe, template, requested, signal, handleOf, stage } = run;
  const content = contentOf(template);
  const entries = stageEntries(templateEntries(content), stage);
  const references = templateVaults(content);

  let vaults: VaultStep = {};
  let held: ApplyResult | undefined;
  try {
    held = await ctx.db.transaction(async (tx): Promise<ApplyResult | undefined> => {
      // The link lock before the link, then the vault lock inside: the order every writer takes them in.
      if (references.length) await lockTemplateLinks(tx);
      const link = await lockLink(tx, universe.id, template.id);
      if (!link) return "gone";
      if (!sameRequest(link, requested)) return "pending";
      // A copy owns nothing: rows an install of this link left are let go, their resources stay as local ones.
      await tx.delete(schema.universeTemplateResources).where(and(eq(schema.universeTemplateResources.universeId, universe.id), eq(schema.universeTemplateResources.templateId, template.id)));
      if (references.length) await convertTemplateVaultsToChoices(ctx, tx, universe, template.id);
      return undefined;
    });
    if (!held && references.length) vaults = await reconcileVaults(ctx, universe);
  } catch (error) { return finishFailed(run, [], error, "copy"); }
  if (held) return held;
  let live: UniverseLive;
  let files: Map<string, WorkspaceFiles>;
  try {
    live = await readLive(ctx, universe, { vaults: references.length > 0, ...(signal ? { signal } : {}) });
    files = await entryFiles(ctx, universe, template.universeId !== null, entries, signal);
  }
  catch (error) { return finishFailed(run, [], error, "copy"); }
  const rows = await ctx.db.select().from(schema.universeTemplateResources).where(eq(schema.universeTemplateResources.universeId, universe.id)) as OwnershipRow[];
  // A copy owns nothing, so only what other installs manage is read-only.
  const managed = entries.some(entry => entry.kind === "profile") ? await managedWorkspaceIds(ctx.db, rows, template.id) : new Set<string>();

  const client = deploymentClient(ctx.env, universe.lightspeedUniverseId);
  const call = () => callOptions(signal);
  const outcomes: TemplateEntryOutcome[] = [];
  let failure: unknown;
  const stopped = () => {
    if (failure === undefined && signal?.aborted) failure = signal.reason;
    return failure !== undefined;
  };
  for (const entry of entries) {
    if (stopped()) break;
    const decision = decideCopy(entry, rows, live.live, handleOf);
    if (decision.action === "present") { outcomes.push(presentOutcome(entry, decision.heldByTemplate)); continue; }
    const refusal = editRefusal(entry, managed);
    if (refusal) { outcomes.push(outcomeOf(entry, "failed", { message: refusal })); continue; }
    try {
      if (entry.kind === "workspace") {
        // Created with its files when still missing, and left to the universe.
        const written = await writeWorkspace(client, entry.body as TemplateWorkspace, files.get(entry.resourceId)!, call, { onlyIfAbsent: true });
        outcomes.push(written.result === "taken" ? presentOutcome(entry) : outcomeOf(entry, "created"));
        continue;
      }
      await writeEntry(ctx, universe, entry, undefined, signal);
      outcomes.push(outcomeOf(entry, "created"));
    } catch (error) {
      if (!isEntryRefusal(error)) { failure = error; break; }
      outcomes.push(outcomeOf(entry, "failed", { message: error.message }));
    }
  }
  outcomes.unshift(...vaultOutcomes(template.id, references, live.vaults ?? [], vaults), ...run.carried);

  const report: TemplateApplyReport = { hash: template.contentHash, startedAt: run.startedAt.toISOString(), finishedAt: new Date().toISOString(), entries: outcomes };
  const settled = await ctx.db.transaction(async (tx): Promise<ApplyResult | undefined> => {
    const link = await lockLink(tx, universe.id, template.id);
    if (!link) return "gone";
    if (!sameLink(link, requested)) return "pending";
    if (failure !== undefined) return undefined;
    if (link.applyRequest !== requested.applyRequest) return "pending";
    if (!settlesLink(run)) {
      await tx.update(schema.universeTemplates).set({ report: report as unknown as Record<string, unknown> }).where(and(eq(schema.universeTemplates.universeId, universe.id), eq(schema.universeTemplates.templateId, template.id)));
      return "pending";
    }
    await tx.update(schema.universeTemplates).set({ status: "copied", appliedHash: template.contentHash, appliedAt: new Date(), attempts: 0, nextAttemptAt: null, report: report as unknown as Record<string, unknown> })
      .where(and(eq(schema.universeTemplates.universeId, universe.id), eq(schema.universeTemplates.templateId, template.id)));
    return "copied";
  });
  return settled ?? finishFailed(run, outcomes, failure, "copy");
}

/// Uninstall: remove every resource the link manages, in removal order, and
/// release the open workspaces it owns, then end the link, detach the vaults no installed template needs any more, and
/// delete a deleted template once its last link is gone. A refused removal
/// leaves the link removing with a growing delay, to be tried again; a
/// resource already gone counts as removed.
async function removeLink(run: ApplyRun): Promise<ApplyResult> {
  const { ctx, universe, template, requested, signal } = run;
  const universeId = universe.id;
  const templateId = template.id;
  const rows = inRemovalOrder(await ctx.db.select().from(schema.universeTemplateResources)
    .where(and(eq(schema.universeTemplateResources.universeId, universeId), eq(schema.universeTemplateResources.templateId, templateId))) as OwnershipRow[]);
  const content = contentOf(template);
  let live: LiveState | undefined;
  if (rows.some(row => removalOf(row, content) === "remove")) {
    try { live = (await readLive(ctx, universe, { ...(signal ? { signal } : {}) })).live; }
    catch (error) { return finishFailed(run, [], error, "remove"); }
  }
  const outcomes: TemplateEntryOutcome[] = [];
  const removed: OwnershipRow[] = [];
  let failure: unknown;
  /// Whether to go on: not stopped, and the link has not been installed
  /// again or ended meanwhile.
  const proceed = async () => {
    if (failure === undefined && signal?.aborted) failure = signal.reason;
    if (failure !== undefined) return false;
    const [link] = await ctx.db.select({ createdAt: schema.universeTemplates.createdAt, applyRequest: schema.universeTemplates.applyRequest, status: schema.universeTemplates.status }).from(schema.universeTemplates)
      .where(and(eq(schema.universeTemplates.universeId, universeId), eq(schema.universeTemplates.templateId, templateId)));
    return link !== undefined && sameLink(link, requested) && (link.applyRequest === requested.applyRequest || link.status === "removing");
  };
  for (const row of rows) {
    if (!await proceed()) break;
    await removeOne(row);
  }
  async function removeOne(row: OwnershipRow) {
    // An open workspace is released: it stays, with what was written into it.
    if (removalOf(row, content) === "release") { removed.push(row); outcomes.push(outcomeOf(row, "released")); return; }
    try { await removeResource(ctx, universe, row, live!, signal); removed.push(row); outcomes.push(outcomeOf(row, "removed")); }
    catch (error) {
      if (!isEntryRefusal(error)) { failure = error; return; }
      outcomes.push(outcomeOf(row, "failed", { message: error.message }));
    }
  }

  const report: TemplateApplyReport = { hash: template.contentHash, startedAt: run.startedAt.toISOString(), finishedAt: new Date().toISOString(), entries: outcomes };
  const where = and(eq(schema.universeTemplates.universeId, universeId), eq(schema.universeTemplates.templateId, templateId));
  /// Whether ending the link may detach vaults: it ends together with the
  /// detach, and a refused detach keeps it.
  const vaulted = templateVaults(content).length > 0 || reportsVaults(requested.report);
  const retryLater = async (tx: Executor, link: LinkRow, entries: TemplateEntryOutcome[]) => {
    const attempts = link.attempts + 1;
    await tx.update(schema.universeTemplates).set({ status: "removing", attempts, nextAttemptAt: new Date(Date.now() + retryDelayMs(attempts)), report: { ...report, entries } as unknown as Record<string, unknown> }).where(where);
  };
  const settled = await ctx.db.transaction(async (tx): Promise<ApplyResult | "end" | undefined> => {
    const link = await lockLink(tx, universeId, templateId);
    if (!link) return "gone";
    if (!sameLink(link, requested)) return "pending";
    // A removed resource's row goes whatever happened since: the resource is gone.
    for (const row of removed) await tx.delete(schema.universeTemplateResources).where(rowWhere(universeId, templateId, row));
    if (failure !== undefined) return undefined;
    // Installed again, or set to be removed again, since: left to the next apply.
    if (link.applyRequest !== requested.applyRequest) return "pending";
    const [left] = await tx.select({ total: count() }).from(schema.universeTemplateResources)
      .where(and(eq(schema.universeTemplateResources.universeId, universeId), eq(schema.universeTemplateResources.templateId, templateId)));
    if (left!.total > 0) {
      // A refused removal is tried again later.
      await retryLater(tx, link, outcomes);
      return "pending";
    }
    if (vaulted) return "end";
    await tx.delete(schema.universeTemplates).where(where);
    return "gone";
  });
  // After the commit: the other installs are locked in their own order, not under this link.
  if (removed.length) await applyAfterRemoval(ctx, universe, template);
  if (settled === undefined) return finishFailed(run, outcomes, failure, "remove");
  if (settled === "pending") return settled;
  if (settled === "end") {
    // The link ends with its vaults detached, unless the universe chose them,
    // a rule requires them or another installed template lists them. A
    // refused detach keeps the link removing, to be tried again.
    let ended: ApplyResult;
    try {
      ({ value: ended } = await changeWithVaultLists(ctx, [universeId], async tx => {
        const link = await lockLink(tx, universeId, templateId);
        if (!link) return { value: "gone" as ApplyResult, reconcile: false };
        if (!sameRequest(link, requested)) return { value: "pending" as ApplyResult, reconcile: false };
        await tx.delete(schema.universeTemplates).where(where);
        return { value: "gone" as ApplyResult, reconcile: true };
      }, tx => lockLinkRows(tx, universeId, templateId)));
    } catch (error) {
      if (!(error instanceof GateRefusal)) return finishFailed(run, outcomes, error, "remove");
      const refusal = error.message;
      return ctx.db.transaction(async (tx): Promise<ApplyResult> => {
        const link = await lockLink(tx, universeId, templateId);
        if (!link) return "gone";
        if (!sameRequest(link, requested)) return "pending";
        const references = templateVaults(contentOf(template));
        const failed = references.length ? references.map((resourceId): TemplateEntryOutcome => ({ kind: "vault", resourceId, outcome: "failed", message: refusal })) : refusedListOutcomes([], requested.report, refusal);
        await retryLater(tx, link, [...outcomes, ...failed]);
        return "pending";
      });
    }
    if (ended !== "gone") return ended;
  }
  if (template.deletedAt !== null) await deleteRemovedTemplate(ctx, templateId);
  return "gone";
}

/// Lock a link's template and universe rows for key share, as `lockLink`
/// does first, for a transaction that takes the advisory locks after them.
async function lockLinkRows(tx: Pick<Store, "select">, universeId: string, templateId: string): Promise<void> {
  await tx.select({ id: schema.templates.id }).from(schema.templates).where(eq(schema.templates.id, templateId)).for("key share");
  await tx.select({ id: schema.universes.id }).from(schema.universes).where(eq(schema.universes.id, universeId)).for("key share");
}

/// Set the universe's other installs to be applied again once a removal has
/// freed what `template` managed there: one that skipped an id the
/// template held (its last report names it) claims it now, instead of
/// waiting for a change. Pending installs are asked again too, since one
/// under way may have decided while the template still held them. A
/// failure is logged: Apply now still brings them back.
async function applyAfterRemoval(ctx: AppContext, universe: ManagedUniverse, template: TemplateRow): Promise<void> {
  const status = schema.universeTemplates.status;
  const heldBy = sql`${schema.universeTemplates.report} -> 'entries' @> ${JSON.stringify([{ heldByTemplate: nameOf(template) }])}::jsonb`;
  try {
    const links = await markPending(ctx.db, and(eq(schema.universeTemplates.universeId, universe.id), ne(schema.universeTemplates.templateId, template.id),
      or(eq(status, "pending"), and(eq(status, "incomplete"), heldBy))));
    if (links) nudgeTemplateSync();
  } catch (error) { console.error(`[templates] Setting the installs ${nameOf(template)} kept from ids in ${universe.handle} to be applied again failed`, errorMessage(error)); }
}

/// Delete a template deleted with removal once its last link has gone.
async function deleteRemovedTemplate(ctx: AppContext, templateId: string): Promise<void> {
  const [left] = await ctx.db.select({ total: count() }).from(schema.universeTemplates).where(eq(schema.universeTemplates.templateId, templateId));
  if (!left?.total) await ctx.db.delete(schema.templates).where(and(eq(schema.templates.id, templateId), isNotNull(schema.templates.deletedAt)));
}

/// Delete every template deleted with removal that has no link left,
/// however its links went: deleting a universe takes its links with it,
/// and nothing then removes them one by one.
async function deleteRemovedTemplates(db: Pick<Store, "delete">): Promise<number> {
  const links = schema.universeTemplates;
  const deleted = await db.delete(schema.templates).where(and(isNotNull(schema.templates.deletedAt), sql`NOT EXISTS (SELECT 1 FROM ${links} WHERE ${links.templateId} = ${schema.templates.id})`))
    .returning({ id: schema.templates.id });
  return deleted.length;
}

/// Delete the templates deleted with removal whose last link a deleted
/// universe took with it, straight after the deletion instead of at the
/// next sync pass. A failure is logged: that pass deletes them anyway.
export async function deleteTemplatesLeftByDeletedUniverses(ctx: AppContext): Promise<void> {
  try { await deleteRemovedTemplates(ctx.db); }
  catch (error) { console.error("[templates] Deleting templates a deleted universe held the last link of failed; the background loop retries", errorMessage(error)); }
}

/// Record an apply that stopped before its end. Stopped by `signal` (a time
/// limit), the link stays due at once; any other failure is transient and is
/// retried with a growing delay. A link set to be applied again meanwhile,
/// or ended, is left to whoever changed it. A removal stays removing.
async function finishFailed(run: ApplyRun, outcomes: TemplateEntryOutcome[], error: unknown, mode: ApplyMode): Promise<ApplyResult> {
  const { ctx, universe, template, requested, signal } = run;
  const stopped = signal?.aborted === true;
  const where = and(eq(schema.universeTemplates.universeId, universe.id), eq(schema.universeTemplates.templateId, template.id));
  const [link] = await ctx.db.select().from(schema.universeTemplates).where(where);
  if (!link) return "gone";
  if (!sameRequest(link, requested)) return "pending";
  const attempts = stopped ? link.attempts : link.attempts + 1;
  const message = stopped ? "Stopped at the time limit; the rest is applied in the background." : `The runtime could not be reached: ${errorMessage(error)}`;
  if (!stopped) console.error(`[templates] ${mode === "remove" ? "Removing" : mode === "copy" ? "Copying" : "Applying"} ${nameOf(template)} ${mode === "remove" ? "from" : "to"} ${universe.handle} failed; retrying later`, errorMessage(error));
  const report: TemplateApplyReport = { hash: template.contentHash, startedAt: run.startedAt.toISOString(), finishedAt: new Date().toISOString(), entries: outcomes, error: message };
  const status = mode === "remove" || link.status === "removing" ? "removing" : "pending";
  await ctx.db.update(schema.universeTemplates).set({ status, attempts, nextAttemptAt: stopped ? null : new Date(Date.now() + retryDelayMs(attempts)), report: report as unknown as Record<string, unknown> })
    .where(and(where, eq(schema.universeTemplates.applyRequest, requested.applyRequest)));
  return "pending";
}

/// Apply a universe's links in their fixed order, or only `templateIds`,
/// within `limitMs`. A link not reached in time stays pending.
export async function applyUniverseLinks(ctx: AppContext, universeId: string, options: { limitMs: number; templateIds?: readonly string[] }): Promise<void> {
  const signal = AbortSignal.timeout(options.limitMs);
  const universe = await managedUniverseById(ctx.db, universeId);
  if (!universe) return;
  const state = await loadTemplateState(ctx.db);
  const links = linkOrder(linksOf(state, universe).values(), handleIn(state)).filter(link => !options.templateIds || options.templateIds.includes(link.templateId));
  for (const link of links) {
    if (signal.aborted) break;
    try { await applyLink(ctx, universeId, link.templateId, { signal }); }
    catch (error) { console.error(`[templates] Applying ${handleIn(state)(link.templateId)} to ${universe.handle} failed`, errorMessage(error)); }
  }
}

/// After a universe is created and active: link the templates its rules
/// require and apply them once, within a time limit that also bounds the
/// wait for the link lock. A template never fails creation; whatever is
/// unfinished stays pending, or unlinked, for the background loop.
export async function applyNewUniverseTemplates(ctx: AppContext, universeId: string, limitMs = CREATION_APPLY_LIMIT_MS): Promise<void> {
  const deadline = Date.now() + limitMs;
  try {
    if (!await syncUniverseTemplateLinks(ctx, universeId, { lockTimeoutMs: limitMs })) return;
    const remaining = deadline - Date.now();
    if (remaining > 0) await applyUniverseLinks(ctx, universeId, { limitMs: remaining });
  } catch (error) {
    console.error("[templates] Applying the required templates of a new universe failed; the background loop retries", errorMessage(error));
  } finally { nudgeTemplateSync(); }
}

/// After a universe is adopted: link it as the rules say. The background
/// loop applies the links.
export async function linkAdoptedUniverse(ctx: AppContext, universeId: string): Promise<void> {
  try { await syncUniverseTemplateLinks(ctx, universeId); nudgeTemplateSync(); }
  catch (error) { console.error("[templates] Linking an adopted universe to its templates failed; the background loop retries", errorMessage(error)); }
}

/// After a universe is recreated at the runtime: its ownership rows stay and
/// every link is applied again, which creates the resources anew. Copies are
/// made again too, creating what the recreated universe lacks.
export async function reapplyRepairedUniverse(ctx: AppContext, universeId: string): Promise<void> {
  try {
    await syncUniverseTemplateLinks(ctx, universeId);
    await markPending(ctx.db, eq(schema.universeTemplates.universeId, universeId), { copies: true });
    nudgeTemplateSync();
  } catch (error) { console.error("[templates] Setting a repaired universe's templates to be applied again failed", errorMessage(error)); }
}

// --- background loop -----------------------------------------------------------

/// One pass: pick a bounded batch of links that are due and pending,
/// removing, or installed from an earlier version, and apply each. Copies
/// are never picked. Only one replica picks at a time, and a picked link is
/// left to its pass for a while.
export async function runTemplatePass(ctx: AppContext, options: { limit?: number; sync?: boolean } = {}): Promise<number> {
  if (!ctx.env.lightspeedApiUrl || !ctx.env.lightspeedApiToken) return 0;
  if (options.sync) {
    await syncAllTemplateLinks(ctx);
    await deleteRemovedTemplates(ctx.db);
  }
  const due = await ctx.db.transaction(async tx => {
    const locked = await tx.execute(sql`SELECT pg_try_advisory_xact_lock(${TEMPLATE_APPLY_LOCK}) AS locked`);
    if (!locked.rows[0]?.locked) return [];
    const status = schema.universeTemplates.status;
    const links = await tx.select({ universeId: schema.universeTemplates.universeId, templateId: schema.universeTemplates.templateId }).from(schema.universeTemplates)
      .innerJoin(schema.templates, eq(schema.templates.id, schema.universeTemplates.templateId))
      .innerJoin(schema.universes, eq(schema.universes.id, schema.universeTemplates.universeId))
      .where(and(inArray(schema.universes.status, ["active", "archived"]),
        or(isNull(schema.universeTemplates.nextAttemptAt), lte(schema.universeTemplates.nextAttemptAt, new Date())),
        or(inArray(status, ["pending", "removing"]), and(inArray(status, ["applied", "incomplete"]), sql`${schema.universeTemplates.appliedHash} IS DISTINCT FROM ${schema.templates.contentHash}`))))
      .orderBy(sql`${schema.universeTemplates.nextAttemptAt} NULLS FIRST`, schema.universeTemplates.updatedAt)
      .limit(options.limit ?? 20).for("update", { of: schema.universeTemplates, skipLocked: true });
    if (links.length) await tx.update(schema.universeTemplates).set({ nextAttemptAt: new Date(Date.now() + PASS_LEASE_MS) }).where(linkWhere(links, schema.universeTemplates.universeId, schema.universeTemplates.templateId));
    return links;
  });
  for (const link of due) {
    try { await applyLink(ctx, link.universeId, link.templateId); }
    catch (error) { console.error("[templates] A background apply failed", errorMessage(error)); }
  }
  return due.length;
}

let wake: (() => void) | undefined;

/// Run the next background pass now, when the loop runs in this process.
export function nudgeTemplateSync(): void { wake?.(); }

/// The background loop: a pass every `intervalMs`, at once again when a pass
/// filled its batch or something was nudged. Link rows are re-synced from the
/// rules every sixth pass as a safety net.
export function startTemplateSync(ctx: AppContext, intervalMs = 10_000): () => void {
  let stopped = false; let busy = false; let again = false; let passes = 0;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const schedule = (delay: number) => {
    if (stopped) return;
    if (timer) clearTimeout(timer);
    timer = setTimeout(() => { void run(); }, delay); timer.unref();
  };
  const run = async () => {
    if (busy) { again = true; return; }
    busy = true; let full = false;
    try { full = await runTemplatePass(ctx, { sync: passes++ % 6 === 0 }) >= 20; }
    catch (error) { console.error("[templates] A background pass failed; retrying", errorMessage(error)); }
    busy = false;
    schedule(full || again ? 0 : intervalMs); again = false;
  };
  const nudge = () => { if (busy) again = true; else schedule(0); };
  wake = nudge;
  void run();
  return () => { stopped = true; if (timer) clearTimeout(timer); if (wake === nudge) wake = undefined; };
}

// --- views ---------------------------------------------------------------------

function iso(value: Date | null): string | null {
  return value ? value.toISOString() : null;
}

function ruleView(rule: TemplateState["rules"][number]): TemplateRuleView {
  return { scope: rule.scope, organizationId: rule.organizationId, organizationHandle: rule.organizationHandle, mode: rule.mode, takeOver: rule.takeOver, starter: rule.starter };
}

function sortRules<T extends TemplateState["rules"][number]>(rules: T[]): T[] {
  return rules.sort((a, b) => SCOPE_ORDER[a.scope] - SCOPE_ORDER[b.scope] || (a.organizationHandle ?? "").localeCompare(b.organizationHandle ?? ""));
}

/// The document as written: envelope fields that are set, then the sections.
function documentOf(template: TemplateRow): TemplateContent {
  return {
    ...(template.displayName ? { displayName: template.displayName } : {}),
    ...(template.description ? { description: template.description } : {}),
    ...(template.tags.length ? { tags: template.tags } : {}),
    ...(Object.keys(template.metadata).length ? { metadata: template.metadata } : {}),
    ...templateSections(contentOf(template)),
  };
}

interface LinkCounts { links: number; pending: number; incomplete: number }

async function linkCounts(db: Reader, templateIds?: readonly string[]): Promise<Map<string, LinkCounts>> {
  const rows = await db.select({ templateId: schema.universeTemplates.templateId, status: schema.universeTemplates.status, total: count() }).from(schema.universeTemplates)
    .where(templateIds ? inArray(schema.universeTemplates.templateId, [...templateIds]) : undefined).groupBy(schema.universeTemplates.templateId, schema.universeTemplates.status);
  const counts = new Map<string, LinkCounts>();
  for (const row of rows) {
    const current = counts.get(row.templateId) ?? { links: 0, pending: 0, incomplete: 0 };
    current.links += row.total;
    if (row.status === "pending") current.pending += row.total;
    if (row.status === "incomplete") current.incomplete += row.total;
    counts.set(row.templateId, current);
  }
  return counts;
}

function summaryView(template: TemplateRow, rules: TemplateState["rules"], counts: LinkCounts | undefined): TemplateSummary {
  return {
    id: template.id, handle: template.handle, displayName: template.displayName, description: template.description, tags: template.tags, metadata: template.metadata,
    contentHash: template.contentHash, entryCount: entryCount(contentOf(template)),
    rules: sortRules(rules.filter(rule => rule.templateId === template.id)).map(ruleView),
    linkCount: counts?.links ?? 0, pendingCount: counts?.pending ?? 0, incompleteCount: counts?.incomplete ?? 0,
    updatedBy: template.updatedBy, updatedAt: template.updatedAt.toISOString(),
  };
}

function templateView(template: TemplateRow, rules: TemplateState["rules"], counts: LinkCounts | undefined): TemplateView {
  return { ...summaryView(template, rules, counts), content: documentOf(template) };
}

interface LinkedUniverse { id: string; handle: string; organizationId: string }

function linkView(link: LinkRow, universe: LinkedUniverse, template: TemplateRow, reach: TemplateReach | undefined): TemplateLinkView {
  return {
    universeId: universe.id, universeHandle: universe.handle, organizationId: universe.organizationId, templateId: template.id, templateHandle: nameOf(template),
    mode: reach?.mode ?? "required", takeOver: reach?.takeOver ?? false, starter: reach?.starter ?? link.status === "copied", status: link.status, upToDate: link.appliedHash === template.contentHash,
    appliedAt: iso(link.appliedAt), nextAttemptAt: iso(link.nextAttemptAt), attempts: link.attempts, report: (link.report as TemplateApplyReport | null) ?? null,
  };
}

// --- plans ---------------------------------------------------------------------

interface PlanTarget {
  universe: ManagedUniverse;
  link: TemplatePlan["link"];
  /// The template as the change leaves it; `shownId` is null for one a dry run would create.
  templateId: string;
  shownId: string | null;
  templateHandle: string;
  takeOver: boolean;
  content: Partial<TemplateContent>;
  /// How the change links the template, where it does: places its vaults
  /// among the universe's other templates' in the plan.
  reach?: Pick<TemplateReach, "mode" | "scope" | "starter">;
  /// A universe document's install: sections it leaves out are released, not removed.
  document?: boolean;
  /// The step of a universe document's apply the plan describes.
  stage?: ApplyStage;
}

/// A plan whose entries still need the universe's live state. `owned` holds
/// every ownership row of the universe.
interface PlanDetail {
  plan: TemplatePlan;
  target: PlanTarget;
  owned: OwnershipRow[];
}

type PlanItem = TemplatePlan["entries"][number];

function planItem(item: Pick<TemplateEntry, "kind" | "resourceId">, action: PlanItem["action"]): PlanItem {
  return { kind: item.kind, resourceId: item.resourceId, action };
}

function reachField(reach: TemplateReach | undefined): Pick<PlanTarget, "reach"> {
  return reach?.linked ? { reach: { mode: reach.mode, scope: reach.scope, starter: reach.starter } } : {};
}

function emptyPlan(target: PlanTarget): TemplatePlan {
  return { universeId: target.universe.id, handle: target.universe.handle, organizationId: target.universe.organizationId, templateId: target.shownId, templateHandle: target.templateHandle, link: target.link, entries: [], dependents: [], missingVaults: [] };
}

/// What a change does in each universe it reaches, the first `PLAN_LIMIT`
/// in handle order. With `detailed` (a dry run) the ownership record of
/// each is read too: an uninstall lists what it removes, and `details`
/// lists the plans `detailPlans` completes from the universe's live state
/// once the transaction has ended. An unlink lists nothing: everything
/// stays. Reading the database only, this never holds the link lock while
/// the runtime is read.
async function planTargets(db: Reader, targets: PlanTarget[], detailed: boolean) {
  const sorted = targets.sort((a, b) => a.universe.handle.localeCompare(b.universe.handle) || a.templateHandle.localeCompare(b.templateHandle));
  const shown = sorted.slice(0, PLAN_LIMIT);
  const rows = detailed && shown.length ? await db.select().from(schema.universeTemplateResources).where(inArray(schema.universeTemplateResources.universeId, [...new Set(shown.map(target => target.universe.id))])) : [];
  const changes: TemplatePlan[] = [];
  const details: PlanDetail[] = [];
  for (const target of shown) {
    const plan = emptyPlan(target);
    changes.push(plan);
    if (!detailed || target.link === "unlinked") continue;
    const owned = rows.filter(row => row.universeId === target.universe.id) as OwnershipRow[];
    if (target.link === "removed") plan.entries = inRemovalOrder(owned.filter(row => row.templateId === target.templateId)).map(row => planItem(row, removalOf(row, target.content)));
    details.push({ plan, target, owned });
  }
  return { changes, truncated: sorted.length > shown.length, universeCount: sorted.length, details };
}

/// Complete plans from each universe's live state, outside any transaction:
/// each vault the template lists (attached, to attach, or not given to the
/// universe), each entry with its action from the ownership record and what
/// the universe has (for a copy, whether it is free), the resources an
/// install no longer declares (removed, or released for an open workspace),
/// the shared vaults an entry names that the universe will lack, and the
/// local resources that use something removed. A universe whose state cannot
/// be read gets `error`.
async function detailPlans(ctx: AppContext, handleOf: (templateId: string) => string, details: readonly PlanDetail[]): Promise<void> {
  if (!details.length) return;
  let vaultNames = new Map<string, { handle: string }>();
  let vaultState: VaultState | undefined;
  if (details.some(({ target }) => target.link !== "removed" && templateVaults(target.content).length)) {
    try { [vaultNames, vaultState] = await Promise.all([sharedVaultNames(ctx), loadVaultState(ctx.db)]); }
    catch (error) { for (const { plan } of details) plan.error = errorMessage(error); return; }
  }
  // The heads of the managed workspaces, by universe: a plan compares them with the files.
  const heads = new Map<string, Set<string>>();
  for (const { target } of details) {
    const named = heads.get(target.universe.id) ?? new Set<string>();
    if (target.link !== "removed" && target.link !== "copied") for (const workspaceId of managedWorkspaces(templateEntries(target.content))) named.add(workspaceId);
    heads.set(target.universe.id, named);
  }
  const reads = new Map<string, Promise<UniverseLive>>();
  const profileReads = new Map<string, Promise<Array<Record<string, unknown>>>>();
  for (const { plan, target, owned } of details) {
    const { universe } = target;
    if (!reads.has(universe.id)) reads.set(universe.id, readLive(ctx, universe, { vaults: true, heads: [...heads.get(universe.id)!] }));
    let live: UniverseLive;
    try { live = await reads.get(universe.id)!; }
    catch (error) { plan.error = errorMessage(error); continue; }
    const mine = owned.filter(row => row.templateId === target.templateId);
    // What a change removes, not what it releases: local resources may depend on it.
    let removing = mine.filter(row => removalOf(row, target.content) === "remove");
    if (target.link !== "removed") {
      const allEntries = templateEntries(target.content);
      const entries = stageEntries(allEntries, target.stage);
      const starter = target.link === "copied";
      let files: Map<string, WorkspaceFiles> | undefined;
      if (!starter && entries.some(entry => entry.kind === "workspace")) {
        try { files = await entryFiles(ctx, universe, target.document ?? false, entries); }
        catch (error) { plan.error = errorMessage(error); continue; }
      }
      const provided: string[] = [];
      const references = templateVaults(target.content);
      // The list the apply computes with the template linked: a vault it
      // leaves out is skipped for the reason the apply reports.
      const shared = references.length && vaultState ? sharedVaultsWithTemplate(vaultState, universe, vaultNames, {
        templateId: target.templateId, handle: target.templateHandle, displayName: null, vaults: references, ...(target.reach ? { reach: target.reach } : {}),
      }) : undefined;
      for (const vault of references) {
        const vaultId = vaultNames.has(vault.toLowerCase()) ? vault.toLowerCase() : [...vaultNames].find(([, name]) => name.handle === vault)?.[0];
        if (vaultId !== undefined && shared?.list.includes(vaultId)) {
          const attached = live.vaults?.some(candidate => candidate.vaultId === vaultId);
          provided.push(vault, vaultId);
          plan.entries.push({ kind: "vault", resourceId: vault, action: attached ? "unchanged" : "attach" });
          continue;
        }
        const denied = shared?.denied.find(candidate => candidate.templateId === target.templateId && candidate.vault === vault);
        plan.entries.push({ kind: "vault", resourceId: vault, action: "skip", message: DENIED_VAULT[denied?.reason ?? (vaultId === undefined ? "unknown" : "notOffered")] });
      }
      for (const entry of entries) {
        if (starter) {
          const copy = decideCopy(entry, owned, live.live, handleOf);
          plan.entries.push({ ...planItem(entry, copy.action), ...(copy.heldByTemplate ? { heldByTemplate: copy.heldByTemplate } : {}) });
          continue;
        }
        const decision = decideEntry(entry, owned.find(row => row.kind === entry.kind && row.resourceId === entry.resourceId), live.live[entry.kind].get(entry.resourceId), target.templateId, target.takeOver, handleOf, live.live.heads.get(entry.resourceId), files?.get(entry.resourceId)?.manifest);
        plan.entries.push({
          ...planItem(entry, decision.action), ...(decision.action === "skip" ? { heldByTemplate: decision.heldByTemplate ?? null } : {}),
          ...(decision.replacesContents ? { message: replacedContentsMessage({ universeId: target.document ? universe.id : null }) } : {}),
        });
      }
      const released = target.document ? absentKinds(target.content) : new Set<string>();
      const dropped = starter || target.stage === "credentials" ? [] : inRemovalOrder(droppedRows(owned, allEntries, target.templateId).filter(row => !released.has(row.kind)));
      plan.entries.push(...dropped.map(row => planItem(row, removalOf(row, target.content))));
      removing = dropped.filter(row => removalOf(row, target.content) === "remove");
      plan.missingVaults = missingVaults(entries, universe.lightspeedUniverseId, live.vaults ?? [], provided);
    }
    if (!removing.some(row => row.kind !== "modelDefault")) continue;
    // Profiles are listed as summaries; they are read in full only when a
    // server, workspace or profile is removed.
    let profiles: Array<Record<string, unknown>> = [];
    if (removing.some(row => row.kind === "mcpServer" || row.kind === "profile" || row.kind === "workspace")) {
      if (!profileReads.has(universe.id)) profileReads.set(universe.id, readProfiles(ctx, universe, [...live.live.profile.keys()]));
      try { profiles = await profileReads.get(universe.id)!; }
      catch (error) { plan.error = errorMessage(error); continue; }
    }
    const servers = [...live.live.mcpServer.values()].map(server => server.value as Record<string, unknown>);
    plan.dependents = planDependents(removing, mine, universe.lightspeedUniverseId, servers, profiles);
  }
}

/// Every profile of a universe, in full.
async function readProfiles(ctx: AppContext, universe: ManagedUniverse, profileIds: readonly string[]): Promise<Array<Record<string, unknown>>> {
  const client = deploymentClient(ctx.env, universe.lightspeedUniverseId);
  const profiles = await Promise.all(profileIds.map(profileId => client.call("profiles/read", { profileId } as never, callOptions()).then(
    response => response.profile as unknown as Record<string, unknown>,
    (error: unknown) => { if (error instanceof LightspeedApiError && error.kind === "notFound") return undefined; throw error; },
  )));
  return profiles.filter((profile): profile is Record<string, unknown> => profile !== undefined);
}

/// Who last changed each template, as people see them: a person's name, a
/// service user's name, a deployment workload's name, or the stored value for
/// anything else (such as the development seed). The stored actor id stays
/// the record.
async function withEditorNames<T extends { updatedBy: string | null }>(db: Reader, views: T[]): Promise<T[]> {
  const ids = [...new Set(views.map(view => view.updatedBy).filter((id): id is string => id !== null))];
  if (!ids.length) return views;
  const serviceUserIds = ids.filter(id => id.startsWith("serviceUser:")).map(id => id.slice("serviceUser:".length));
  const [users, serviceUsers] = await Promise.all([
    db.select({ id: schema.user.id, name: schema.user.name, email: schema.user.email }).from(schema.user).where(inArray(schema.user.id, ids)),
    serviceUserIds.length ? db.select({ id: schema.serviceUsers.id, name: schema.serviceUsers.name }).from(schema.serviceUsers).where(inArray(schema.serviceUsers.id, serviceUserIds)) : Promise.resolve([]),
  ]);
  const names = new Map<string, string>([...users.map(user => [user.id, user.name || user.email] as const), ...serviceUsers.map(serviceUser => [`serviceUser:${serviceUser.id}`, serviceUser.name] as const),
    ...ids.filter(id => id.startsWith(DEPLOYMENT_WORKLOAD_ACTOR)).map(id => [id, id.slice(DEPLOYMENT_WORKLOAD_ACTOR.length)] as const)]);
  return views.map(view => view.updatedBy === null ? view : { ...view, updatedBy: names.get(view.updatedBy) ?? view.updatedBy });
}

// --- template operations -------------------------------------------------------

/// Every template, optionally only those with `tag`, by handle.
export async function listTemplates(ctx: AppContext, tag?: string): Promise<TemplateSummary[]> {
  const [state, counts] = await Promise.all([loadTemplateState(ctx.db), linkCounts(ctx.db)]);
  return withEditorNames(ctx.db, [...state.templates.values()].filter(template => tag === undefined || template.tags.includes(tag))
    .sort((a, b) => a.handle.localeCompare(b.handle)).map(template => summaryView(template, state.rules, counts.get(template.id))));
}

/// A template with its rules. A Platform Admin gets every rule and link; a
/// member of `universes` (the universes the caller can see) gets the template
/// only when it is linked or offered to one of them, with only the rules that
/// reach one of them, no links, and not who last wrote it: other
/// organizations' rules and the Admin are not theirs to see.
export async function readTemplate(ctx: AppContext, reference: string, caller: "admin" | readonly ManagedUniverse[]): Promise<{ template: TemplateView; links: TemplateLinkView[] }> {
  const template = await requireTemplate(ctx.db, reference);
  const state = await loadTemplateState(ctx.db);
  if (caller !== "admin") {
    if (!caller.some(universe => reachOf(state, universe).has(template.id))) throw new GateRefusal(404, "template not found");
    const rules = state.rules.filter(rule => rule.templateId === template.id && caller.some(universe => ruleReaches(rule, universe)));
    return { template: { ...templateView(template, rules, undefined), updatedBy: null }, links: [] };
  }
  const [counts, links] = await Promise.all([
    linkCounts(ctx.db, [template.id]),
    ctx.db.select({ link: schema.universeTemplates, universe: schema.universes, personalUserId: schema.organization.personalUserId }).from(schema.universeTemplates)
      .innerJoin(schema.universes, eq(schema.universes.id, schema.universeTemplates.universeId))
      .innerJoin(schema.organization, eq(schema.organization.id, schema.universes.organizationId))
      .where(eq(schema.universeTemplates.templateId, template.id)),
  ]);
  const [view] = await withEditorNames(ctx.db, [templateView(template, state.rules, counts.get(template.id))]);
  return {
    template: view!,
    links: links.map(({ link, universe, personalUserId }) => linkView(link, universe, template, reachOf(state, managedUniverse(universe, personalUserId)).get(template.id)))
      .sort((a, b) => a.universeHandle.localeCompare(b.universeHandle)),
  };
}

function ruleKey(rule: { scope: string; organizationId: string | null }) { return `${rule.scope}:${rule.organizationId ?? ""}`; }

/// A rule as the audit log records it, such as `organization:research:required:takeOver`:
/// a takeover lets the Platform overwrite resources no template owns, with no
/// actor of its own, and a starter hands out copies.
function auditRule(rule: { scope: string; organizationHandle: string | null; mode: string; takeOver: boolean; starter: boolean }): string {
  return [rule.scope, ...(rule.organizationHandle ? [rule.organizationHandle] : []), rule.mode, ...(rule.takeOver ? ["takeOver"] : []), ...(rule.starter ? ["starter"] : [])].join(":");
}

/// How a change shows a link it adds, keeps or ends in its plan.
function addedLink(state: TemplateState, universe: ManagedUniverse, templateId: string): TemplatePlan["link"] {
  return reachOf(state, universe).get(templateId)?.starter ? "copied" : "added";
}

/// Create or replace a template's document, its rules, or both, and bring
/// every universe the old or new rules reach to its links. Nothing is
/// written to the runtime here: new and out-of-date links are applied, and
/// ended ones removed, by the background loop. Links this change ends are
/// uninstalled, or with `unlink` left as local copies. A dry run returns the
/// plan and changes nothing.
export async function putTemplate(ctx: AppContext, auth: AuthContext, reference: string, input: { content?: TemplateContent; rules?: readonly TemplateRuleInput[]; dryRun?: boolean; unlink?: boolean }) {
  const dryRun = input.dryRun ?? false;
  const existing = await findTemplate(ctx.db, reference);
  if (!existing && !input.content) throw new GateRefusal(404, "template not found; creating a template needs its content");
  if (!existing && !universeHandleSchema.safeParse(reference).success) throw new GateRefusal(400, "A template's handle is 1 to 63 lowercase letters, digits and hyphens, not starting or ending with a hyphen, and not a UUID.");
  if (input.content) {
    const problems = templateContentProblems(input.content);
    if (problems.length) throw new GateRefusal(400, problems.slice(0, 20).join(" "));
    // The files a template names are in the template store before it is stored.
    const stored = await snapshotProblems(input.content.workspaces ?? [], async () => ({ client: await templateStoreClient(ctx), universeId: await templateStoreUniverseId(ctx), copy: null }),
      "the template store", { dryRun, limits: { bytes: MAX_TEMPLATE_SNAPSHOT_BYTES, files: MAX_TEMPLATE_SNAPSHOT_FILES } }, () => callOptions());
    if (stored.length) throw new GateRefusal(400, stored.slice(0, 20).join(" "));
  }
  const organizations = await resolveOrganizations(ctx, (input.rules ?? []).flatMap(rule => rule.organization === undefined ? [] : [rule.organization]));
  const rules = input.rules?.map(rule => {
    const organization = rule.organization === undefined ? null : organizations.get(rule.organization)!;
    return { scope: rule.scope, organizationId: organization?.id ?? null, organizationHandle: organization?.slug ?? null, mode: rule.mode, takeOver: rule.takeOver ?? false, starter: rule.starter ?? false };
  });
  const seen = new Set<string>();
  for (const rule of rules ?? []) {
    if (seen.has(ruleKey(rule))) throw new GateRefusal(400, `The rules name ${rule.scope === "organization" ? `the organization ${rule.organizationHandle}` : `the ${rule.scope} scope`} more than once.`);
    seen.add(ruleKey(rule));
  }
  const { details, handleOf, vaultChoices, ...result } = await linkTransaction(ctx, dryRun, async tx => {
    // No key update: an apply's claims, which only hold the template's key,
    // are not kept waiting, and this waits for a link an apply has locked.
    const [current] = existing ? await tx.select().from(schema.templates).where(and(eq(schema.templates.id, existing.id), isNull(schema.templates.deletedAt))).for("no key update") : [];
    if (existing && !current) throw new GateRefusal(404, "template not found");
    const hash = input.content ? contentHash(input.content) : current!.contentHash;
    const document = input.content && {
      displayName: input.content.displayName ?? null, description: input.content.description ?? null, tags: input.content.tags ?? [], metadata: input.content.metadata ?? {},
      content: templateSections(input.content) as Record<string, unknown>, contentHash: hash,
    };
    const [template] = current
      ? await tx.update(schema.templates).set({ ...document, updatedBy: auth.actorId, updatedAt: new Date() }).where(eq(schema.templates.id, current.id)).returning()
      : await tx.insert(schema.templates).values({ handle: reference, ...document!, updatedBy: auth.actorId }).returning();
    const templateId = template!.id;
    const previous = current ? await tx.select().from(schema.templateRules).where(eq(schema.templateRules.templateId, templateId)) : [];
    if (rules) {
      await tx.delete(schema.templateRules).where(eq(schema.templateRules.templateId, templateId));
      if (rules.length) await tx.insert(schema.templateRules).values(rules.map(({ organizationHandle: _, ...rule }) => ({ templateId, ...rule })));
    }
    const state = await loadTemplateState(tx);
    const newRules = state.rules.filter(rule => rule.templateId === templateId);
    const linked = new Set((await tx.select({ universeId: schema.universeTemplates.universeId }).from(schema.universeTemplates).where(eq(schema.universeTemplates.templateId, templateId))).map(row => row.universeId));
    const universes = await managedUniverses(tx);
    const affected = universes.filter(universe => linked.has(universe.id) || [...previous, ...newRules].some(rule => ruleReaches(rule, universe)));
    // A choice of a template no longer offered or required for the universe is forgotten.
    const stale = state.choices.filter(choice => choice.templateId === templateId && !universes.some(universe => universe.id === choice.universeId && newRules.some(rule => ruleReaches(rule, universe)))).map(choice => choice.universeId);
    if (stale.length) {
      await tx.delete(schema.universeTemplateChoices).where(and(eq(schema.universeTemplateChoices.templateId, templateId), inArray(schema.universeTemplateChoices.universeId, stale)));
      state.choices = state.choices.filter(choice => choice.templateId !== templateId || !stale.includes(choice.universeId));
    }
    const byId = new Map(affected.map(universe => [universe.id, universe]));
    const mine = (key: LinkKey) => key.templateId === templateId;
    const sync = await syncLinks(ctx, tx, state, affected, {
      enforceLimit: true, ...(input.unlink ? { unlink: mine } : {}),
      ...(current ? { previousVaults: { templateId, vaults: templateVaults(contentOf(current)) } } : {}),
    });
    const changed = !current || hash !== current.contentHash;
    // Installs, and links being removed, take the new content; copies keep theirs.
    if (current && changed) await markPending(tx, eq(schema.universeTemplates.templateId, templateId));
    // A kept install whose rule now takes over, or no longer does, is applied again under it.
    const switched = [...sync.toStarter, ...sync.toManaged];
    const takeOverOf = (rules: readonly TemplateRule[], universeId: string) => templateReach(rules, choicesOf(state, { id: universeId }), byId.get(universeId)!).get(templateId)?.takeOver ?? false;
    const retaken = changed ? [] : sync.kept.filter(key => mine(key) && !keyIn(switched, key) && takeOverOf(previous, key.universeId) !== takeOverOf(newRules, key.universeId));
    if (retaken.length) await markPending(tx, and(eq(schema.universeTemplates.templateId, templateId), inArray(schema.universeTemplates.universeId, retaken.map(key => key.universeId))));
    const content = contentOf(template!);
    const target = (key: LinkKey, link: TemplatePlan["link"]): PlanTarget => ({
      universe: byId.get(key.universeId)!, link, templateId, shownId: current ? templateId : null, templateHandle: template!.handle, content,
      takeOver: reachOf(state, byId.get(key.universeId)!).get(templateId)?.takeOver ?? false,
      ...reachField(reachOf(state, byId.get(key.universeId)!).get(templateId)),
    });
    // Copies kept as they are do not change; a kept install shows what the new
    // content does, and a copy still to be made what it creates.
    const copies = new Set((await tx.select({ universeId: schema.universeTemplates.universeId }).from(schema.universeTemplates)
      .where(and(eq(schema.universeTemplates.templateId, templateId), eq(schema.universeTemplates.status, "copied")))).map(row => row.universeId));
    const kept = (dryRun || changed ? sync.kept.filter(key => mine(key) && !keyIn(switched, key) && !copies.has(key.universeId)) : retaken);
    const targets = [
      ...sync.added.filter(mine).map(key => target(key, addedLink(state, byId.get(key.universeId)!, templateId))),
      ...sync.removed.filter(mine).map(key => target(key, "removed")),
      ...sync.unlinked.filter(mine).map(key => target(key, "unlinked")),
      ...sync.toStarter.filter(mine).map(key => target(key, "unlinked")),
      ...sync.toManaged.filter(mine).map(key => target(key, "added")),
      ...kept.map(key => target(key, addedLink(state, byId.get(key.universeId)!, templateId) === "copied" ? "copied" : "kept")),
    ];
    const { details, ...plan } = await planTargets(tx, targets, dryRun);
    if (!dryRun) {
      await auditAsSubject(tx, auth, { action: "template.put", targetId: templateId, details: {
        handle: template!.handle, created: !current, contentChanged: changed, rules: rules ? String(rules.length) : null, ruleList: rules ? rules.map(auditRule).join(",") : null,
        universes: nameList(plan.changes.filter(change => change.link !== "kept").map(change => change.handle)), ...(input.unlink ? { unlink: true } : {}),
      } });
    }
    const counts = await linkCounts(tx, [templateId]);
    const [view = null] = dryRun && !current ? [] : await withEditorNames(tx, [templateView(template!, state.rules, counts.get(templateId))]);
    return { template: view, created: !current, ...plan, details, handleOf: handleIn(state), vaultChoices: sync.vaultChoices };
  }).finally(() => { if (!dryRun) nudgeTemplateSync(); });
  if (!dryRun) await reconcileAfter(ctx, vaultChoices);
  // The template's files, browsable in its store workspace. Its snapshots
  // hold them whatever happens here, so a failure only waits for the next put.
  const named = (content: Partial<TemplateContent>) => templateWorkspaces(content).some(workspace => workspace.snapshotRef !== undefined);
  if (!dryRun && input.content && result.template && (named(input.content) || (existing && named(contentOf(existing))))) {
    await showTemplateFiles(ctx, result.template.id, input.content.workspaces ?? [])
      .catch((error: unknown) => console.error("[templates] Showing a template's files in the template store failed", errorMessage(error)));
  }
  // A dry run reads each universe only now, holding neither the link lock nor a transaction.
  await detailPlans(ctx, handleOf, details);
  return result;
}

/// Delete a template. Every install is uninstalled: the template is marked
/// deleted at once, which frees its handle and ends its rules and choices,
/// and the background loop removes what each install manages, then the
/// template. With `unlink`, the template goes at once and every install's
/// resources stay as local copies, its vaults as the universes' own
/// choices. Copies are local already and stay. A dry run lists what each
/// universe loses and what depends on it.
export async function deleteTemplate(ctx: AppContext, auth: AuthContext, reference: string, options: { dryRun?: boolean; unlink?: boolean } = {}): Promise<{ changes: TemplatePlan[] }> {
  const dryRun = options.dryRun ?? false;
  const unlink = options.unlink ?? false;
  const template = await requireTemplate(ctx.db, reference);
  const { changes, details, handleOf, vaultChoices } = await linkTransaction(ctx, dryRun, async tx => {
    const [current] = await tx.select().from(schema.templates).where(and(eq(schema.templates.id, template.id), isNull(schema.templates.deletedAt))).for("update");
    if (!current) throw new GateRefusal(404, "template not found");
    const state = await loadTemplateState(tx);
    const [links, rows] = await Promise.all([
      tx.select({ link: schema.universeTemplates, universe: schema.universes, personalUserId: schema.organization.personalUserId }).from(schema.universeTemplates)
        .innerJoin(schema.universes, eq(schema.universes.id, schema.universeTemplates.universeId))
        .innerJoin(schema.organization, eq(schema.organization.id, schema.universes.organizationId))
        .where(eq(schema.universeTemplates.templateId, template.id)),
      tx.select().from(schema.universeTemplateResources).where(eq(schema.universeTemplateResources.templateId, template.id)) as Promise<Array<OwnershipRow & { universeId: string }>>,
    ]);
    const content = contentOf(current);
    const vaults = templateVaults(content).length > 0;
    const ended = links.map(({ link, universe, personalUserId }) => {
      const target: PlanTarget = {
        universe: managedUniverse(universe, personalUserId), link: unlink || link.status === "copied" ? "unlinked" : "removed",
        templateId: template.id, shownId: template.id, templateHandle: template.handle, takeOver: false, content,
      };
      const plan = emptyPlan(target);
      if (target.link === "removed") plan.entries = inRemovalOrder(rows.filter(row => row.universeId === universe.id)).map(row => planItem(row, removalOf(row, content)));
      return { link, target, plan };
    }).sort((a, b) => a.plan.handle.localeCompare(b.plan.handle));
    const vaultChoices: string[] = [];
    if (!dryRun) {
      const keyOf = ({ link }: typeof ended[number]) => ({ universeId: link.universeId, templateId: link.templateId });
      if (unlink) {
        for (const item of ended) {
          if (item.link.status === "copied" || !vaults) continue;
          await convertTemplateVaultsToChoices(ctx, tx, item.target.universe, template.id);
          vaultChoices.push(item.link.universeId);
        }
        await tx.delete(schema.templates).where(eq(schema.templates.id, template.id));
      } else {
        await tx.update(schema.templates).set({ deletedAt: new Date() }).where(eq(schema.templates.id, template.id));
        await tx.delete(schema.templateRules).where(eq(schema.templateRules.templateId, template.id));
        await tx.delete(schema.universeTemplateChoices).where(eq(schema.universeTemplateChoices.templateId, template.id));
        // Copies have nothing to remove, nor has an install that holds no row and attaches no vault.
        const atOnce = ended.filter(item => item.link.status === "copied" || (!vaults && !rows.some(row => row.universeId === item.link.universeId))).map(keyOf);
        const later = ended.map(keyOf).filter(key => !keyIn(atOnce, key));
        for (const batch of batches(atOnce)) await tx.delete(schema.universeTemplates).where(linkWhere(batch, schema.universeTemplates.universeId, schema.universeTemplates.templateId));
        for (const batch of batches(later)) await tx.update(schema.universeTemplates).set({ status: "removing", ...ANEW }).where(linkWhere(batch, schema.universeTemplates.universeId, schema.universeTemplates.templateId));
        if (!later.length) await tx.delete(schema.templates).where(eq(schema.templates.id, template.id));
      }
      await auditAsSubject(tx, auth, { action: "template.delete", targetId: template.id, details: { handle: template.handle, universes: nameList(ended.map(item => item.plan.handle)), ...(unlink ? { unlink: true } : {}) } });
    }
    const details: PlanDetail[] = dryRun ? ended.filter(item => item.target.link === "removed").slice(0, PLAN_LIMIT)
      .map(item => ({ plan: item.plan, target: item.target, owned: rows.filter(row => row.universeId === item.target.universe.id) })) : [];
    return { changes: ended.map(item => item.plan), details, handleOf: handleIn(state), vaultChoices };
  });
  if (!dryRun) {
    await reconcileAfter(ctx, vaultChoices);
    nudgeTemplateSync();
    // Applies use the snapshots the template named, not its store workspace.
    if (templateWorkspaces(contentOf(template)).some(workspace => workspace.snapshotRef !== undefined)) {
      await forgetTemplateFiles(ctx, template.id)
        .catch((error: unknown) => console.error("[templates] Deleting a template's store workspace failed", errorMessage(error)));
    }
  }
  await detailPlans(ctx, handleOf, details);
  return { changes };
}

/// The workspaces a template's content declares.
function templateWorkspaces(content: Partial<TemplateContent>): TemplateWorkspace[] {
  return content.workspaces ?? [];
}

/// Set every install of a template to be applied again; the background loop
/// does it. Copies are left alone.
export async function applyTemplate(ctx: AppContext, auth: AuthContext, reference: string): Promise<{ links: number }> {
  const template = await requireTemplate(ctx.db, reference);
  const links = await markPending(ctx.db, eq(schema.universeTemplates.templateId, template.id));
  await auditAsSubject(ctx.db, auth, { action: "template.apply", targetId: template.id, details: { handle: template.handle, links: String(links) } });
  nudgeTemplateSync();
  return { links };
}

// --- universe operations -------------------------------------------------------

const MODE_RANK = { required: 0, offered: 1 } as const;

/// The templates required or offered for a universe, each with its link,
/// and the resources in it that an installed template manages.
export async function readUniverseTemplates(db: Reader, universe: ManagedUniverse): Promise<{ templates: UniverseTemplateEntry[]; resources: TemplateOwnedResource[] }> {
  const [state, links, resources] = await Promise.all([
    loadTemplateState(db),
    db.select().from(schema.universeTemplates).where(eq(schema.universeTemplates.universeId, universe.id)),
    db.select().from(schema.universeTemplateResources).where(eq(schema.universeTemplateResources.universeId, universe.id)),
  ]);
  return { templates: universeEntries(state, universe, links), resources: ownedResources(state, resources) };
}

/// A link is shown while it exists, so an offered template being uninstalled
/// shows that it is being removed.
function universeEntries(state: TemplateState, universe: ManagedUniverse, links: readonly LinkRow[]): UniverseTemplateEntry[] {
  const handleOf = handleIn(state);
  return [...reachOf(state, universe).values()]
    .sort((a, b) => MODE_RANK[a.mode] - MODE_RANK[b.mode] || handleOf(a.templateId).localeCompare(handleOf(b.templateId)))
    .map(reach => {
      const template = state.templates.get(reach.templateId)!;
      const link = links.find(candidate => candidate.templateId === reach.templateId);
      const content = contentOf(template);
      return {
        templateId: template.id, handle: template.handle, displayName: template.displayName, description: template.description, tags: template.tags, metadata: template.metadata,
        mode: reach.mode, scope: reach.scope, linked: reach.linked, takeOver: reach.takeOver, starter: reach.starter,
        entries: [
          ...templateEntries(content).map(({ kind, resourceId }) => ({ kind, resourceId })),
          ...templateVaults(content).map(vault => ({ kind: "vault" as const, resourceId: vault })),
        ],
        link: link ? linkView(link, universe, template, reach) : null,
      };
    });
}

/// A workspace is shown with its contents as its owner now declares them,
/// or, once the owner no longer declares it, as it was last written.
function ownedResources(state: TemplateState, rows: ReadonlyArray<typeof schema.universeTemplateResources.$inferSelect>): TemplateOwnedResource[] {
  return rows.map(row => {
    const document = state.documents.has(row.templateId);
    const owner = templateOf(state, row.templateId);
    return {
      kind: row.kind, resourceId: row.resourceId,
      ...(row.kind === "workspace" ? { contents: declaredContents(owner?.content, row.resourceId) ?? rowContents(row) ?? "open" } : {}),
      owner: document ? "document" as const : "template" as const,
      templateId: row.templateId, templateHandle: handleIn(state)(row.templateId), templateDisplayName: document ? null : owner?.displayName ?? null,
    };
  })
    .sort((a, b) => a.kind.localeCompare(b.kind) || a.resourceId.localeCompare(b.resourceId));
}

/// Replace the offered templates a universe installs or copies, each with
/// its own takeover setting. Each must be offered to the universe; a
/// required one is linked anyway and cannot be chosen. A choice made before
/// its template became required is kept, so the universe still has it
/// linked if it is offered again. An install left out is uninstalled, or
/// unlinked when `unlink` names it. New links are applied, and ended ones
/// removed, by the background loop.
export async function putUniverseTemplates(ctx: AppContext, auth: AuthContext, universe: ManagedUniverse, chosen: ReadonlyArray<{ template: string; takeOver?: boolean }>, options: { dryRun?: boolean; unlink?: readonly string[] } = {}) {
  const dryRun = options.dryRun ?? false;
  const { details, handleOf, vaultChoices, ...result } = await linkTransaction(ctx, dryRun, async tx => {
    // The universe before its choices and links, the order every writer
    // locks in; a universe being deleted is waited for, and then gone.
    const [held] = await tx.select({ id: schema.universes.id }).from(schema.universes).where(eq(schema.universes.id, universe.id)).for("key share");
    if (!held) throw new GateRefusal(404, "universe not found");
    const state = await loadTemplateState(tx);
    const offered = templateReach(state.rules, [], universe);
    const resolve = (reference: string) => state.templates.get(reference.toLowerCase()) ?? [...state.templates.values()].find(candidate => candidate.handle === reference);
    const choices: TemplateChoice[] = [];
    for (const { template: reference, takeOver } of chosen) {
      const template = resolve(reference);
      const mode = template && offered.get(template.id)?.mode;
      if (mode === "required") throw new GateRefusal(400, `${template!.handle} is required for ${universe.handle} and always installed.`);
      if (mode !== "offered") throw new GateRefusal(400, `${template?.handle ?? reference} is not offered to ${universe.handle}.`);
      if (choices.some(choice => choice.templateId === template!.id)) throw new GateRefusal(400, "Each template is listed once.");
      choices.push({ universeId: universe.id, templateId: template!.id, takeOver: takeOver ?? false });
    }
    const unlinked = new Set<string>();
    for (const reference of options.unlink ?? []) {
      const template = resolve(reference);
      if (!template || !choicesOf(state, universe).some(choice => choice.templateId === template.id)) throw new GateRefusal(400, `${template?.handle ?? reference} is not installed by ${universe.handle}'s choice, so it cannot be unlinked.`);
      if (offered.get(template.id)?.mode === "required") throw new GateRefusal(400, `${template.handle} is required for ${universe.handle} and always installed.`);
      if (choices.some(choice => choice.templateId === template.id)) throw new GateRefusal(400, `${template.handle} is both kept and unlinked.`);
      unlinked.add(template.id);
    }
    const before = reachOf(state, universe);
    const kept = choicesOf(state, universe).filter(choice => offered.get(choice.templateId)?.mode === "required");
    const rows = [...choices, ...kept];
    await tx.delete(schema.universeTemplateChoices).where(eq(schema.universeTemplateChoices.universeId, universe.id));
    if (rows.length) await tx.insert(schema.universeTemplateChoices).values(rows);
    state.choices = [...state.choices.filter(choice => choice.universeId !== universe.id), ...rows];
    const sync = await syncLinks(ctx, tx, state, [universe], { enforceLimit: true, unlink: key => unlinked.has(key.templateId) });
    const after = reachOf(state, universe);
    // A kept link whose takeover setting changed is applied again under it.
    const retaken = sync.kept.filter(key => before.get(key.templateId)?.takeOver !== after.get(key.templateId)?.takeOver);
    for (const key of retaken) await markPending(tx, and(eq(schema.universeTemplates.universeId, universe.id), eq(schema.universeTemplates.templateId, key.templateId)));
    const target = (key: LinkKey, link: TemplatePlan["link"]): PlanTarget => {
      const template = templateOf(state, key.templateId)!;
      return { universe, link, templateId: template.id, shownId: template.id, templateHandle: template.handle, takeOver: after.get(template.id)?.takeOver ?? false, content: contentOf(template), ...reachField(after.get(template.id)) };
    };
    // The universe's document is no template of its list.
    const listed = (key: LinkKey) => !state.documents.has(key.templateId);
    const plan = await planTargets(tx, [
      ...sync.added.filter(listed).map(key => target(key, addedLink(state, universe, key.templateId))),
      ...sync.removed.filter(listed).map(key => target(key, "removed")),
      ...sync.unlinked.filter(listed).map(key => target(key, "unlinked")),
      ...retaken.map(key => target(key, "kept")),
    ], dryRun);
    if (!dryRun) {
      await auditAsSubject(tx, auth, { action: "universe.templates.put", targetId: universe.lightspeedUniverseId, universeId: universe.id, details: {
        templates: choices.map(choice => `${state.templates.get(choice.templateId)!.handle}${choice.takeOver ? ":takeOver" : ""}`).join(","),
        ...(unlinked.size ? { unlinked: [...unlinked].map(handleIn(state)).join(",") } : {}),
      } });
    }
    const links = await tx.select().from(schema.universeTemplates).where(eq(schema.universeTemplates.universeId, universe.id));
    return { templates: universeEntries(state, universe, links), changes: plan.changes, details: plan.details, handleOf: handleIn(state), vaultChoices: sync.vaultChoices };
  }).finally(() => { if (!dryRun) nudgeTemplateSync(); });
  if (!dryRun) await reconcileAfter(ctx, vaultChoices);
  await detailPlans(ctx, handleOf, details);
  return result;
}

/// Apply a universe's links now, or one of them, and answer with their
/// state: an install is applied again, a copy is made again, creating only
/// what is missing. Links not finished within the time limit stay pending.
export async function applyUniverseTemplates(ctx: AppContext, auth: AuthContext, universe: ManagedUniverse, reference?: string): Promise<{ templates: UniverseTemplateEntry[] }> {
  await syncUniverseTemplateLinks(ctx, universe.id);
  const state = await loadTemplateState(ctx.db);
  const linked = linkOrder(reachOf(state, universe).values(), handleIn(state));
  let templateIds = linked.map(link => link.templateId);
  if (reference !== undefined) {
    const template = await findTemplate(ctx.db, reference);
    if (!template || !templateIds.includes(template.id)) throw new GateRefusal(404, `${template?.handle ?? reference} is not installed in ${universe.handle}.`);
    templateIds = [template.id];
  }
  if (templateIds.length) await markPending(ctx.db, and(eq(schema.universeTemplates.universeId, universe.id), inArray(schema.universeTemplates.templateId, templateIds)), { copies: true });
  await auditAsSubject(ctx.db, auth, { action: "universe.templates.apply", targetId: universe.lightspeedUniverseId, universeId: universe.id, details: { templates: templateIds.map(handleIn(state)).join(",") } });
  await applyUniverseLinks(ctx, universe.id, { limitMs: OPERATION_APPLY_LIMIT_MS, templateIds });
  return { templates: (await readUniverseTemplates(ctx.db, universe)).templates };
}

// --- universe documents --------------------------------------------------------

/// A universe's document install, in use or being uninstalled.
async function documentRow(db: Reader, universeId: string): Promise<TemplateRow | undefined> {
  const [row] = await db.select().from(schema.templates).where(eq(schema.templates.universeId, universeId));
  return row;
}

async function documentLink(db: Reader, universeId: string, templateId: string): Promise<LinkRow | undefined> {
  const [link] = await db.select().from(schema.universeTemplates).where(and(eq(schema.universeTemplates.universeId, universeId), eq(schema.universeTemplates.templateId, templateId)));
  return link;
}

/// How many entries each section a document has holds, for the audit log.
function sectionCounts(content: Partial<TemplateContent>): Record<string, string> {
  const counts: Record<string, string> = {};
  for (const section of TEMPLATE_SECTIONS) {
    const value = content[section];
    if (value !== undefined) counts[section] = String(Array.isArray(value) ? value.length : Object.values(value).filter(Boolean).length);
  }
  return counts;
}

/// A universe's stored document and its install. While an uninstall is
/// still removing what the document managed, the document is gone and the
/// install shows it being removed.
export async function readUniverseDocument(db: Reader, universe: ManagedUniverse): Promise<{ document: UniverseDocumentView | null; link: TemplateLinkView | null }> {
  const template = await documentRow(db, universe.id);
  if (!template) return { document: null, link: null };
  const link = await documentLink(db, universe.id, template.id);
  const live = template.deletedAt === null;
  return {
    document: live ? { content: templateSections(contentOf(template)) as UniverseDocumentContent, starter: template.starter, contentHash: template.contentHash, updatedAt: template.updatedAt.toISOString() } : null,
    link: link ? linkView(link, universe, template, live ? documentReach(template.id, template.starter) : undefined) : null,
  };
}

/// Store the sections of a universe's document that the Platform manages,
/// as the universe's document install, and apply it now, within the
/// operation's time limit: the whole of it, or one `stage`. The install
/// always takes over the ids it names and is applied before every template.
/// A section left out is released at the apply; an empty one removes
/// everything the document managed there. A starter document is copied:
/// what is missing is created, and nothing is managed. Applying it again
/// creates only what is still missing. A dry run returns the plan and
/// changes nothing.
export async function putUniverseDocument(ctx: AppContext, auth: AuthContext, universe: ManagedUniverse, input: { content: UniverseDocumentContent; starter?: boolean; stage?: UniverseDocumentStage; dryRun?: boolean }): Promise<{ plan: TemplatePlan; link: TemplateLinkView | null }> {
  const dryRun = input.dryRun ?? false;
  const starter = input.starter ?? false;
  const problems = templateContentProblems(input.content as TemplateContent);
  if (problems.length) throw new GateRefusal(400, problems.slice(0, 20).join(" "));
  // The files the document names are in the universe before it is stored: the CLI loads them straight into it.
  const stored = await snapshotProblems(input.content.workspaces ?? [], snapshotSource(ctx, universe, true), "the universe", { dryRun }, () => callOptions());
  if (stored.length) throw new GateRefusal(400, stored.slice(0, 20).join(" "));
  const content = templateSections(input.content as TemplateContent);
  const hash = contentHash(content);
  const { templateId, plan, details, handleOf } = await linkTransaction(ctx, dryRun, async tx => {
    // The install before the universe, the order every writer locks in; no
    // key update, so that an apply's claims are not kept waiting.
    const [current] = await tx.select().from(schema.templates).where(eq(schema.templates.universeId, universe.id)).for("no key update");
    const [held] = await tx.select({ id: schema.universes.id }).from(schema.universes).where(eq(schema.universes.id, universe.id)).for("key share");
    if (!held) throw new GateRefusal(404, "universe not found");
    // An install being uninstalled is taken up again: its rows are kept, and its link is wanted again.
    const values = { content: content as Record<string, unknown>, contentHash: hash, starter, deletedAt: null, updatedBy: auth.actorId, updatedAt: new Date() };
    const [template] = current
      ? await tx.update(schema.templates).set(values).where(eq(schema.templates.id, current.id)).returning()
      : await tx.insert(schema.templates).values({ handle: documentHandle(universe.id), universeId: universe.id, ...values }).returning();
    const templateId = template!.id;
    const before = await documentLink(tx, universe.id, templateId);
    const state = await loadTemplateState(tx);
    await syncLinks(ctx, tx, state, [universe]);
    // Applied by this operation: the background loop leaves it alone for a
    // while, so that the steps of a staged apply follow one another. A copy
    // is made again, which creates only what is missing.
    await tx.update(schema.universeTemplates).set({ status: "pending", applyRequest: sql`gen_random_uuid()`, attempts: 0, nextAttemptAt: new Date(Date.now() + PASS_LEASE_MS) })
      .where(and(eq(schema.universeTemplates.universeId, universe.id), eq(schema.universeTemplates.templateId, templateId)));
    const kept = before !== undefined && before.status !== "removing" && before.status !== "copied";
    const target: PlanTarget = {
      universe, link: starter ? "copied" : kept ? "kept" : "added", templateId, shownId: current ? templateId : null, templateHandle: DOCUMENT_OWNER, takeOver: !starter, content,
      document: true, ...(input.stage ? { stage: input.stage } : {}),
    };
    const { changes, details } = await planTargets(tx, [target], dryRun);
    if (!dryRun) {
      await auditAsSubject(tx, auth, { action: "universe.document.put", targetId: universe.lightspeedUniverseId, universeId: universe.id, details: {
        ...sectionCounts(content), created: !current, ...(starter ? { starter: true } : {}), ...(input.stage ? { stage: input.stage } : {}),
      } });
    }
    return { templateId, plan: changes[0]!, details, handleOf: handleIn(state) };
  });
  if (dryRun) {
    await detailPlans(ctx, handleOf, details);
    return { plan, link: (await readUniverseDocument(ctx.db, universe)).link };
  }
  try { await applyLink(ctx, universe.id, templateId, { signal: AbortSignal.timeout(OPERATION_APPLY_LIMIT_MS), ...(input.stage ? { stage: input.stage } : {}) }); }
  finally { nudgeTemplateSync(); }
  return { plan, link: (await readUniverseDocument(ctx.db, universe)).link };
}

/// End a universe's document install. By default it is uninstalled: the
/// background loop removes what the document manages, then the install.
/// With `unlink` the install ends at once and its resources stay as local,
/// editable ones; a starter document has nothing to remove and ends so too.
/// A dry run lists what the universe loses and what depends on it.
export async function deleteUniverseDocument(ctx: AppContext, auth: AuthContext, universe: ManagedUniverse, options: { unlink?: boolean; dryRun?: boolean } = {}): Promise<{ plan: TemplatePlan }> {
  const dryRun = options.dryRun ?? false;
  const unlink = options.unlink ?? false;
  const { plan, details, handleOf } = await linkTransaction(ctx, dryRun, async tx => {
    const [current] = await tx.select().from(schema.templates).where(and(eq(schema.templates.universeId, universe.id), isNull(schema.templates.deletedAt))).for("update");
    if (!current) throw new GateRefusal(404, `${universe.handle} has no universe document.`);
    const state = await loadTemplateState(tx);
    const link = await documentLink(tx, universe.id, current.id);
    const rows = await tx.select().from(schema.universeTemplateResources)
      .where(and(eq(schema.universeTemplateResources.universeId, universe.id), eq(schema.universeTemplateResources.templateId, current.id))) as OwnershipRow[];
    const target: PlanTarget = {
      universe, link: unlink || link?.status === "copied" ? "unlinked" : "removed", templateId: current.id, shownId: current.id, templateHandle: DOCUMENT_OWNER, takeOver: false,
      content: contentOf(current), document: true,
    };
    const plan = emptyPlan(target);
    if (target.link === "removed") plan.entries = inRemovalOrder(rows).map(row => planItem(row, removalOf(row, target.content)));
    if (!dryRun) {
      if (target.link === "removed" && link && rows.length) {
        // Kept until the background loop has removed what it manages.
        await tx.update(schema.templates).set({ deletedAt: new Date() }).where(eq(schema.templates.id, current.id));
        await tx.update(schema.universeTemplates).set({ status: "removing", ...ANEW }).where(and(eq(schema.universeTemplates.universeId, universe.id), eq(schema.universeTemplates.templateId, current.id)));
      } else {
        // Nothing to remove, or kept as local resources: the install, its link and its rows go now.
        await tx.delete(schema.templates).where(eq(schema.templates.id, current.id));
      }
      await auditAsSubject(tx, auth, { action: "universe.document.delete", targetId: universe.lightspeedUniverseId, universeId: universe.id, details: unlink ? { unlink: true } : {} });
    }
    const details: PlanDetail[] = dryRun && target.link === "removed" ? [{ plan, target, owned: rows }] : [];
    return { plan, details, handleOf: handleIn(state) };
  });
  if (!dryRun) nudgeTemplateSync();
  await detailPlans(ctx, handleOf, details);
  return { plan };
}
