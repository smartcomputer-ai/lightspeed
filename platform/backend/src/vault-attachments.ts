import { and, eq, inArray, ne, or, sql } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import { LightspeedApiError } from "@lightspeed-ai/sdk";
import { MAX_SHARED_UNIVERSE_VAULTS, type UniverseVaultChange, type UniverseVaultEntry, type VaultRuleInput, type VaultRuleMode, type VaultRuleScope, type VaultRuleView } from "@lightspeed-ai/platform-shared";
import type { AppContext } from "./context.js";
import type { AuthContext } from "./auth-context.js";
import { auditAsSubject } from "./identity-audit.js";
import { deploymentClient, GateRefusal } from "./runtime-client.js";
import { linkOrder, templateReach, type TemplateReach } from "./template-plan.js";
import { managedUniverse, ruleReaches, SCOPE_RANK, TEMPLATE_LINK_LOCK, VAULT_ATTACHMENT_LOCK, type ManagedUniverse } from "./universe-reach.js";

export { managedUniverse, ruleReaches, SCOPE_RANK, TEMPLATE_LINK_LOCK, VAULT_ATTACHMENT_LOCK, type ManagedUniverse };

/// Where shared vaults apply is the Platform's: these tables decide every
/// managed universe's shared vaults, and this module is the only writer of
/// those lists at the runtime. A universe's list has three sources: the
/// vaults its rules require, the offered vaults it chose, and the offered
/// vaults its installed templates list. Template vaults are computed from
/// the links, never stored as choices.

type Store = AppContext["db"];
type Executor = Pick<Store, "select" | "insert" | "delete" | "execute">;
/// What a change to shared vaults runs on: a transaction, or the store.
export type VaultExecutor = Executor;
/// The transaction a change made together with a reconcile runs in.
export type VaultTransaction = Parameters<Parameters<Store["transaction"]>[0]>[0];

export interface VaultRule {
  vaultId: string;
  scope: VaultRuleScope;
  organizationId: string | null;
  mode: VaultRuleMode;
  position: number;
}

export interface VaultChoice {
  universeId: string;
  vaultId: string;
  position: number;
}

export interface VaultName {
  handle: string;
  displayName: string | null;
}

export type SharedVaultEntry = Omit<UniverseVaultEntry, "handle" | "displayName">;

/// A template installed in a universe (a link that is not a starter copy,
/// whatever its status) and the shared vaults its content lists, by handle
/// or id as written.
export interface TemplateVaults {
  templateId: string;
  handle: string;
  displayName: string | null;
  vaults: readonly string[];
}

/// A vault an installed template lists that the universe does not get:
/// no rule of the vault offers or requires it for the universe
/// (`notOffered`), it does not fit within `MAX_SHARED_UNIVERSE_VAULTS` after
/// the chosen and required vaults (`limit`), or no shared vault has that
/// handle or id (`unknown`). `vault` is the reference as the template writes
/// it. The install that lists it is incomplete.
export interface DeniedTemplateVault {
  templateId: string;
  vault: string;
  reason: "notOffered" | "limit" | "unknown";
}

export interface SharedVaults {
  /// The shared vault ids the universe uses, in lookup order.
  list: string[];
  /// Every vault offered or required for the universe: attached ones in list
  /// order, then offered ones not attached, by handle.
  entries: SharedVaultEntry[];
  /// The installed templates' vaults the universe does not get, in link
  /// order and then the order each template lists them.
  denied: DeniedTemplateVault[];
}

const UUID = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;

function compare(a: string, b: string): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

/// Resolves a vault reference, an id (any case) or a handle, against the
/// runtime's shared vaults; undefined when none matches.
function vaultResolver(vaults: ReadonlyMap<string, Pick<VaultName, "handle">>): (reference: string) => string | undefined {
  const byHandle = new Map([...vaults].map(([vaultId, name]) => [name.handle, vaultId]));
  return reference => vaults.has(reference.toLowerCase()) ? reference.toLowerCase() : byHandle.get(reference);
}

/// A universe's shared vaults under `rules`, its own `choices` and the
/// vaults of its installed `templates` (in link order). A vault missing from
/// `vaults` (gone from the runtime) is left out. Required beats offered; a
/// vault's scope is its most specific reaching rule of that mode.
///
/// The list is the chosen offered vaults, in choice order; then the offered
/// vaults the templates list and the universe did not choose, in link order
/// and without repeats; then the required ones by scope (organization,
/// personal organizations, deployment), rule position, handle and id. A
/// choice of a vault no longer offered is ignored. A template vault that is
/// required is already in the list; one no rule reaches is denied. Template
/// vaults take only the room the limit leaves after the chosen and required
/// ones; the rest are denied, so they never make a change refused. The list
/// may still exceed the limit through choices and required vaults alone;
/// callers refuse such a change.
export function computeSharedVaults(
  rules: readonly VaultRule[],
  choices: readonly Pick<VaultChoice, "vaultId" | "position">[],
  universe: Pick<ManagedUniverse, "organizationId" | "personal">,
  vaults: ReadonlyMap<string, Pick<VaultName, "handle">>,
  templates: readonly TemplateVaults[] = [],
): SharedVaults {
  const reached = new Map<string, Pick<VaultRule, "mode" | "scope" | "position">>();
  for (const rule of rules) {
    if (!vaults.has(rule.vaultId) || !ruleReaches(rule, universe)) continue;
    const current = reached.get(rule.vaultId);
    const wins = !current || (rule.mode !== current.mode ? rule.mode === "required" : SCOPE_RANK[rule.scope] < SCOPE_RANK[current.scope]);
    if (wins) reached.set(rule.vaultId, { mode: rule.mode, scope: rule.scope, position: rule.position });
  }
  const handle = (vaultId: string) => vaults.get(vaultId)!.handle;
  const chosen = [...choices]
    .sort((a, b) => a.position - b.position || compare(a.vaultId, b.vaultId))
    .map(choice => choice.vaultId)
    .filter(vaultId => reached.get(vaultId)?.mode === "offered");
  const required = [...reached]
    .filter(([, rule]) => rule.mode === "required")
    .sort(([a, ruleA], [b, ruleB]) => SCOPE_RANK[ruleA.scope] - SCOPE_RANK[ruleB.scope] || ruleA.position - ruleB.position || compare(handle(a), handle(b)) || compare(a, b))
    .map(([vaultId]) => vaultId);
  const isChosen = new Set(chosen);

  // Each template reference resolved once, and which templates list each vault.
  const resolve = vaultResolver(vaults);
  const references = templates.flatMap(template => template.vaults.map(vault => ({ template, vault, vaultId: resolve(vault) })));
  const listedBy = new Map<string, TemplateVaults[]>();
  for (const { template, vaultId } of references) {
    if (vaultId === undefined) continue;
    const by = listedBy.get(vaultId) ?? [];
    if (!by.includes(template)) by.push(template);
    listedBy.set(vaultId, by);
  }
  const wanted = [...new Set(references.flatMap(({ vaultId }) => vaultId !== undefined && reached.get(vaultId)?.mode === "offered" && !isChosen.has(vaultId) ? [vaultId] : []))];
  const fromTemplates = wanted.slice(0, Math.max(0, MAX_SHARED_UNIVERSE_VAULTS - chosen.length - required.length));
  const list = [...chosen, ...fromTemplates, ...required];
  const attached = new Set(list);
  const denied: DeniedTemplateVault[] = references.flatMap(({ template, vault, vaultId }) => {
    const reason = vaultId === undefined ? "unknown" : !reached.has(vaultId) ? "notOffered" : attached.has(vaultId) ? null : "limit";
    return reason ? [{ templateId: template.templateId, vault, reason }] : [];
  });

  const offered = [...reached]
    .filter(([vaultId, rule]) => rule.mode === "offered" && !attached.has(vaultId))
    .map(([vaultId]) => vaultId)
    .sort((a, b) => compare(handle(a), handle(b)) || compare(a, b));
  const entry = (vaultId: string, position: number | null): SharedVaultEntry => {
    const rule = reached.get(vaultId)!;
    const listing = (listedBy.get(vaultId) ?? []).map(template => ({ templateId: template.templateId, handle: template.handle, displayName: template.displayName }));
    return { vaultId, mode: rule.mode, scope: rule.scope, chosen: isChosen.has(vaultId), attached: position !== null, position, templates: listing };
  };
  return { list, entries: [...list.map((vaultId, index) => entry(vaultId, index + 1)), ...offered.map(vaultId => entry(vaultId, null))], denied };
}

/// At most `max` names, then how many more there are.
export function nameList(names: readonly string[], max = 10): string {
  const shown = names.slice(0, max).join(", ");
  return names.length > max ? `${shown} and ${names.length - max} more` : shown;
}

/// The template rows that decide the order of a universe's template vaults:
/// what `templateReach` and `linkOrder` read.
type TemplateRuleRow = typeof schema.templateRules.$inferSelect;
type TemplateChoiceRow = typeof schema.universeTemplateChoices.$inferSelect;

export interface VaultState {
  rules: Array<VaultRule & { organizationHandle: string | null }>;
  choices: VaultChoice[];
  /// The installed templates that list vaults (the template is deleted while
  /// its links are being removed), by id; their links; and their rules and
  /// choices, to put a universe's templates in link order.
  templates: Map<string, TemplateVaults & { deleted: boolean }>;
  templateLinks: Array<{ universeId: string; templateId: string }>;
  templateRules: TemplateRuleRow[];
  templateChoices: TemplateChoiceRow[];
}

/// Every vault rule, with its organization's handle.
async function loadVaultRules(db: Pick<Store, "select">): Promise<VaultState["rules"]> {
  const rules = await db.select({ rule: schema.vaultRules, organizationHandle: schema.organization.slug }).from(schema.vaultRules)
    .leftJoin(schema.organization, eq(schema.organization.id, schema.vaultRules.organizationId));
  return rules.map(({ rule, organizationHandle }) => ({ vaultId: rule.vaultId, scope: rule.scope, organizationId: rule.organizationId, mode: rule.mode, position: rule.position, organizationHandle }));
}

/// The vault references a template's stored `vaults` section holds.
function vaultReferences(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((reference): reference is string => typeof reference === "string") : [];
}

/// Every vault rule, with its organization's handle, every choice, and the
/// vaults of every installed template. Only the `vaults` section of a
/// template's content is read: the rest can be large.
export async function loadVaultState(db: Pick<Store, "select">): Promise<VaultState> {
  const listed = sql`${schema.templates.content}->'vaults'`;
  const [rules, choices, links] = await Promise.all([
    loadVaultRules(db),
    db.select().from(schema.universeVaultChoices),
    db.select({
      universeId: schema.universeTemplates.universeId, templateId: schema.universeTemplates.templateId,
      handle: schema.templates.handle, displayName: schema.templates.displayName, deletedAt: schema.templates.deletedAt,
      vaults: sql<unknown>`${listed}`,
    }).from(schema.universeTemplates)
      .innerJoin(schema.templates, eq(schema.templates.id, schema.universeTemplates.templateId))
      .where(and(ne(schema.universeTemplates.status, "copied"), sql`jsonb_typeof(${listed}) = 'array'`, sql`${listed} <> '[]'::jsonb`)),
  ]);
  const templates = new Map(links.map(link => [link.templateId, { templateId: link.templateId, handle: link.handle, displayName: link.displayName, vaults: vaultReferences(link.vaults), deleted: link.deletedAt !== null }]));
  const templateIds = [...templates.keys()];
  const [templateRules, templateChoices] = templateIds.length ? await Promise.all([
    db.select().from(schema.templateRules).where(inArray(schema.templateRules.templateId, templateIds)),
    db.select().from(schema.universeTemplateChoices).where(inArray(schema.universeTemplateChoices.templateId, templateIds)),
  ]) : [[], []];
  return {
    rules,
    choices: choices.map(({ universeId, vaultId, position }) => ({ universeId, vaultId, position })),
    templates,
    templateLinks: links.map(({ universeId, templateId }) => ({ universeId, templateId })),
    templateRules,
    templateChoices,
  };
}

/// A template counted in a universe's template vaults as if it were linked
/// with these vaults: they replace what its link lists, and when it has no
/// link it is added, placed by `reach` (without one, after the templates the
/// rules link).
export interface IncludedTemplate extends TemplateVaults {
  reach?: Pick<TemplateReach, "mode" | "scope" | "starter">;
}

/// The vaults of a universe's installed templates, in link order: the
/// installs in the order they are applied, then templates no rule links any
/// more (being removed) by handle and id, then templates a starter rule
/// links that are still to be copied. A copy's vaults so take only the room
/// the installs leave: they become the universe's own choices when it is
/// copied, and never push out a vault an install attached. `include` counts
/// a template as if linked; `exclude` leaves one out.
export function templateVaultsOf(
  state: Pick<VaultState, "templates" | "templateLinks" | "templateRules" | "templateChoices">,
  universe: Pick<ManagedUniverse, "id" | "organizationId" | "personal">,
  options: { include?: IncludedTemplate; exclude?: string } = {},
): TemplateVaults[] {
  const { include, exclude } = options;
  const installed: TemplateVaults[] = state.templateLinks
    .filter(link => link.universeId === universe.id && link.templateId !== exclude && link.templateId !== include?.templateId)
    .map(link => state.templates.get(link.templateId)!);
  if (include && include.templateId !== exclude) installed.push(include);
  if (!installed.length) return [];
  const rules = state.templateRules.filter(rule => state.templates.get(rule.templateId)?.deleted === false);
  const reach = templateReach(rules, state.templateChoices.filter(choice => choice.universeId === universe.id), universe);
  if (include?.reach) reach.set(include.templateId, { templateId: include.templateId, ...include.reach, linked: true, takeOver: false });
  const handleOf = (templateId: string) => templateId === include?.templateId ? include.handle : state.templates.get(templateId)?.handle ?? templateId;
  const rank = new Map(linkOrder(reach.values(), handleOf).map((link, index) => [link.templateId, index]));
  const group = (templateId: string) => !rank.has(templateId) ? 1 : reach.get(templateId)!.starter ? 2 : 0;
  const rankOf = (templateId: string) => rank.get(templateId) ?? rank.size;
  return installed
    .sort((a, b) => group(a.templateId) - group(b.templateId) || rankOf(a.templateId) - rankOf(b.templateId) || compare(a.handle, b.handle) || compare(a.templateId, b.templateId))
    .map(({ templateId, handle, displayName, vaults }) => ({ templateId, handle, displayName, vaults }));
}

/// A universe's shared vaults with `template` counted as `templateVaultsOf`
/// includes it: what installing it, or with a starter reach copying it,
/// would leave the universe with. A plan reads each of the template's vaults
/// from it: attached when the list has it, otherwise denied for the reason
/// `denied` gives, the same rule the apply follows.
export function sharedVaultsWithTemplate(state: VaultState, universe: ManagedUniverse, vaults: ReadonlyMap<string, Pick<VaultName, "handle">>, template: IncludedTemplate): SharedVaults {
  return computeSharedVaults(state.rules, choicesOf(state, universe), universe, vaults, templateVaultsOf(state, universe, { include: template }));
}

/// A universe's shared vaults from everything `state` holds for it.
function sharedVaultsOf(state: VaultState, universe: ManagedUniverse, vaults: ReadonlyMap<string, Pick<VaultName, "handle">>): SharedVaults {
  return computeSharedVaults(state.rules, choicesOf(state, universe), universe, vaults, templateVaultsOf(state, universe));
}

/// The Platform universes whose lists the Platform keeps: active and
/// archived ones, all of them or those with the given ids. Provisioning and
/// deleting universes are left alone.
export async function managedUniverses(db: Pick<Store, "select">, ids?: readonly string[]): Promise<ManagedUniverse[]> {
  const managed = inArray(schema.universes.status, ["active", "archived"]);
  const rows = await db.select({ universe: schema.universes, personalUserId: schema.organization.personalUserId }).from(schema.universes)
    .innerJoin(schema.organization, eq(schema.organization.id, schema.universes.organizationId))
    .where(ids ? and(managed, inArray(schema.universes.id, [...ids])) : managed);
  return rows.map(({ universe, personalUserId }) => managedUniverse(universe, personalUserId));
}

/// Every shared vault's handle and display name, by id: one runtime read.
export async function sharedVaultNames(ctx: AppContext): Promise<Map<string, VaultName>> {
  const { vaults = [] } = await deploymentClient(ctx.env).call("deployment/vaults/list", {}, { signal: AbortSignal.timeout(30000) });
  return new Map(vaults.map(vault => [vault.vaultId, { handle: vault.handle, displayName: vault.displayName ?? null }]));
}

/// The shared vault a reference names, or a 404. Own vaults are not found
/// here, so a universe's id never resolves to a shared vault.
export async function resolveSharedVault(ctx: AppContext, reference: string) {
  try {
    return (await deploymentClient(ctx.env).call("deployment/vaults/read", { vault: reference }, { signal: AbortSignal.timeout(30000) })).vault;
  } catch (error) {
    if (error instanceof LightspeedApiError && error.kind === "notFound") throw new GateRefusal(404, "vault not found");
    throw error;
  }
}

async function lockVaultAttachments(db: Pick<Store, "execute">): Promise<void> {
  await db.execute(sql`SELECT pg_advisory_xact_lock(${VAULT_ATTACHMENT_LOCK})`);
}

async function lockTemplateLinks(db: Pick<Store, "execute">): Promise<void> {
  await db.execute(sql`SELECT pg_advisory_xact_lock(${TEMPLATE_LINK_LOCK})`);
}

/// Thrown to roll a dry run's transaction back with the result it computed.
class DryRunRollback<T> extends Error {
  constructor(readonly result: T) { super("dry run"); }
}

/// Run a change in one transaction under the template link lock and then
/// the attachment lock: installed templates decide part of every list, so
/// their links must hold still while lists are computed and written. A dry
/// run computes the same result and then rolls back. Creation, adoption and
/// repair lock their organization and universe rows before the attachment
/// lock, so a change that will reference such rows (whose foreign key checks
/// share-lock them) names them in `rows` to lock them first, in the same
/// order.
async function vaultTransaction<T>(ctx: AppContext, dryRun: boolean, change: (tx: VaultTransaction) => Promise<T>, rows?: (tx: Executor) => Promise<unknown>): Promise<T> {
  try {
    return await ctx.db.transaction(async tx => {
      await rows?.(tx);
      await lockTemplateLinks(tx);
      await lockVaultAttachments(tx);
      const result = await change(tx);
      if (dryRun) throw new DryRunRollback(result);
      return result;
    });
  } catch (error) {
    if (error instanceof DryRunRollback) return error.result as T;
    throw error;
  }
}

/// The shared part of a universe's runtime list, in lookup order.
async function readSharedList(ctx: AppContext, universe: ManagedUniverse): Promise<string[]> {
  const { vaults = [] } = await deploymentClient(ctx.env, universe.lightspeedUniverseId).call("vaults/list", {}, { signal: AbortSignal.timeout(30000) });
  return vaults.filter(vault => !vault.own).sort((a, b) => a.position - b.position).map(vault => vault.vaultId);
}

/// The shared part of a managed universe's list, or null when the runtime
/// does not have the universe: there is nothing to write, and its repair
/// creates it with its computed list.
async function readManagedList(ctx: AppContext, universe: ManagedUniverse): Promise<string[] | null> {
  try { return await readSharedList(ctx, universe); }
  catch (error) {
    if (!(error instanceof LightspeedApiError && error.kind === "notFound")) throw error;
    console.error(`[vaults] ${universe.handle} is missing at the runtime; its shared vaults are left to its repair`);
    return null;
  }
}

async function writeSharedList(ctx: AppContext, universe: ManagedUniverse, vaults: string[], actorId?: string): Promise<void> {
  await deploymentClient(ctx.env).call("deployment/universes/vaults/put", { universe: universe.lightspeedUniverseId, vaults },
    { ...(actorId ? { headers: { "x-lightspeed-actor": actorId } } : {}), signal: AbortSignal.timeout(30000) });
}

function sameList(a: readonly string[], b: readonly string[]): boolean {
  return a.length === b.length && a.every((vaultId, index) => vaultId === b[index]);
}

/// A runtime refusal of a list: a removed vault still in use, or a vault it
/// does not accept. Anything else is a failure, not an answer.
function isListRefusal(error: unknown): error is LightspeedApiError {
  return error instanceof LightspeedApiError && (error.kind === "conflict" || error.kind === "invalidRequest" || error.kind === "notFound");
}

function overLimitRefusal(universes: readonly ManagedUniverse[]): GateRefusal {
  return new GateRefusal(409, `This would give ${nameList(universes.map(universe => universe.handle))} more than ${MAX_SHARED_UNIVERSE_VAULTS} shared vaults; a universe uses at most ${MAX_SHARED_UNIVERSE_VAULTS}.`);
}

function choicesOf(state: Pick<VaultState, "choices">, universe: Pick<ManagedUniverse, "id">): VaultChoice[] {
  return state.choices.filter(choice => choice.universeId === universe.id);
}

interface ListChange {
  universe: ManagedUniverse;
  before: string[];
  after: string[];
}

/// Each universe's computed list where it differs from the runtime's.
/// Refused, naming them, when any list would exceed the limit. A universe
/// missing at the runtime is left out.
async function planLists(ctx: AppContext, state: VaultState, universes: readonly ManagedUniverse[], vaults: ReadonlyMap<string, VaultName>): Promise<ListChange[]> {
  const desired = universes.map(universe => ({ universe, after: sharedVaultsOf(state, universe, vaults).list }));
  const over = desired.filter(({ after }) => after.length > MAX_SHARED_UNIVERSE_VAULTS).map(({ universe }) => universe);
  if (over.length) throw overLimitRefusal(over);
  const changes: ListChange[] = [];
  for (const { universe, after } of desired) {
    const before = await readManagedList(ctx, universe);
    if (before && !sameList(before, after)) changes.push({ universe, before, after });
  }
  return changes;
}

function changeViews(changes: readonly ListChange[]): UniverseVaultChange[] {
  return changes.map(({ universe, before, after }) => ({ universeId: universe.id, handle: universe.handle, organizationId: universe.organizationId, before, after }));
}

/// Write each universe's computed list where it differs from the runtime's,
/// returning the universes that change. Nothing is written when any list
/// would exceed the limit, or in a dry run. When the runtime refuses some
/// universe, every list already written is put back and the change is
/// refused, naming each refused universe with the runtime's reason.
export async function reconcileUniverses(
  ctx: AppContext,
  state: VaultState,
  universes: readonly ManagedUniverse[],
  vaults: ReadonlyMap<string, VaultName>,
  options: { dryRun?: boolean; actorId?: string } = {},
): Promise<UniverseVaultChange[]> {
  const changes = await planLists(ctx, state, universes, vaults);
  if (!options.dryRun) await writeLists(ctx, changes, options.actorId);
  return changeViews(changes);
}

async function writeLists(ctx: AppContext, changes: readonly ListChange[], actorId?: string): Promise<void> {
  const written: typeof changes[number][] = [];
  const refused: Array<{ handle: string; message: string }> = [];
  try {
    for (const change of changes) {
      try {
        await writeSharedList(ctx, change.universe, change.after, actorId);
        written.push(change);
      } catch (error) {
        if (!isListRefusal(error)) throw error;
        refused.push({ handle: change.universe.handle, message: error.message });
      }
    }
  } catch (error) {
    await revertLists(ctx, written, actorId);
    throw error;
  }
  if (!refused.length) return;
  await revertLists(ctx, written, actorId);
  const reasons = refused.slice(0, 10).map(({ handle, message }) => `${handle}: ${message}`).join(" ");
  throw new GateRefusal(409, `The shared vaults of ${nameList(refused.map(({ handle }) => handle))} cannot change, so nothing was changed. ${reasons}`);
}

/// Best effort: a universe whose list cannot be put back keeps the new one
/// until the next startup repair.
async function revertLists(ctx: AppContext, written: ReadonlyArray<{ universe: ManagedUniverse; before: string[] }>, actorId?: string): Promise<void> {
  for (const { universe, before } of written) {
    try { await writeSharedList(ctx, universe, before, actorId); }
    catch (error) { console.error(`[vaults] Could not restore the shared vaults of ${universe.handle}`, error instanceof Error ? error.message : "unknown error"); }
  }
}

function ruleView(rule: VaultRule & { organizationHandle: string | null }): VaultRuleView {
  return { vaultId: rule.vaultId, scope: rule.scope, organizationId: rule.organizationId, organizationHandle: rule.organizationHandle, mode: rule.mode, position: rule.position };
}

function sortRules<T extends VaultRule & { organizationHandle: string | null }>(rules: T[]): T[] {
  return rules.sort((a, b) => compare(a.vaultId, b.vaultId) || SCOPE_RANK[b.scope] - SCOPE_RANK[a.scope]
    || compare(a.organizationHandle ?? "", b.organizationHandle ?? "") || a.position - b.position);
}

export async function listVaultRules(ctx: AppContext): Promise<VaultRuleView[]> {
  return sortRules(await loadVaultRules(ctx.db)).map(ruleView);
}

export async function readVaultRules(ctx: AppContext, reference: string): Promise<{ vaultId: string; rules: VaultRuleView[] }> {
  const vault = await resolveSharedVault(ctx, reference);
  const rules = (await loadVaultRules(ctx.db)).filter(rule => rule.vaultId === vault.vaultId);
  return { vaultId: vault.vaultId, rules: sortRules(rules).map(ruleView) };
}

/// Replace every rule of a vault, then bring each universe the old or new
/// rules reach, or that chose the vault, to its new list. Choices of the
/// vault by universes it no longer reaches are purged.
export async function putVaultRules(ctx: AppContext, auth: AuthContext, reference: string, input: readonly VaultRuleInput[], dryRun = false) {
  const vault = await resolveSharedVault(ctx, reference);
  const organizations = await resolveOrganizations(ctx, input.flatMap(rule => rule.organization === undefined ? [] : [rule.organization]));
  const rules = input.map(rule => {
    const organization = rule.organization === undefined ? null : organizations.get(rule.organization)!;
    return { vaultId: vault.vaultId, scope: rule.scope, organizationId: organization?.id ?? null, organizationHandle: organization?.slug ?? null, mode: rule.mode, position: rule.position ?? 0 };
  });
  const seen = new Set<string>();
  for (const rule of rules) {
    const key = `${rule.scope}:${rule.organizationId ?? ""}`;
    if (seen.has(key)) throw new GateRefusal(400, `The rules name ${rule.scope === "organization" ? `the organization ${rule.organizationHandle}` : `the ${rule.scope} scope`} more than once.`);
    seen.add(key);
  }
  const vaults = await sharedVaultNames(ctx);
  return vaultTransaction(ctx, dryRun, async tx => {
    const previous = await tx.delete(schema.vaultRules).where(eq(schema.vaultRules.vaultId, vault.vaultId)).returning();
    if (rules.length) await tx.insert(schema.vaultRules).values(rules.map(({ organizationHandle: _, ...rule }) => rule));
    const state = await loadVaultState(tx);
    const universes = await managedUniverses(tx);
    const chosenBy = new Set(state.choices.filter(choice => choice.vaultId === vault.vaultId).map(choice => choice.universeId));
    const affected = universes.filter(universe => chosenBy.has(universe.id) || [...previous, ...rules].some(rule => ruleReaches(rule, universe)));
    const stale = affected.filter(universe => chosenBy.has(universe.id) && !rules.some(rule => ruleReaches(rule, universe))).map(universe => universe.id);
    if (stale.length) {
      await tx.delete(schema.universeVaultChoices).where(and(eq(schema.universeVaultChoices.vaultId, vault.vaultId), inArray(schema.universeVaultChoices.universeId, stale)));
      state.choices = state.choices.filter(choice => choice.vaultId !== vault.vaultId || !stale.includes(choice.universeId));
    }
    const changes = await reconcileUniverses(ctx, state, affected, vaults, { dryRun, actorId: auth.actorId });
    if (!dryRun) await auditAsSubject(tx, auth, { action: "vault.rules.put", targetId: vault.vaultId, details: { rules: String(rules.length), universes: nameList(changes.map(change => change.handle)) } });
    return { vaultId: vault.vaultId, rules: sortRules(rules).map(ruleView), changes };
  }, async tx => {
    const named = [...new Set(rules.flatMap(rule => rule.organizationId ? [rule.organizationId] : []))];
    if (named.length) await tx.select({ id: schema.organization.id }).from(schema.organization).where(inArray(schema.organization.id, named)).for("key share");
  });
}

/// Organizations named by id or handle; an id wins over another
/// organization's equal handle.
export async function resolveOrganizations(ctx: AppContext, references: readonly string[]) {
  const resolved = new Map<string, typeof schema.organization.$inferSelect>();
  if (!references.length) return resolved;
  const rows = await ctx.db.select().from(schema.organization).where(or(inArray(schema.organization.id, [...references]), inArray(schema.organization.slug, [...references])));
  for (const reference of references) {
    const organization = rows.find(row => row.id === reference) ?? rows.find(row => row.slug === reference);
    if (!organization) throw new GateRefusal(400, `unknown organization ${reference}`);
    resolved.set(reference, organization);
  }
  return resolved;
}

function entryViews(entries: readonly SharedVaultEntry[], vaults: ReadonlyMap<string, VaultName>): UniverseVaultEntry[] {
  return entries.map(entry => ({ ...entry, handle: vaults.get(entry.vaultId)!.handle, displayName: vaults.get(entry.vaultId)!.displayName }));
}

/// What is offered or required for a universe, and what it uses, with the
/// installed templates that list each vault.
export async function readUniverseVaultChoices(ctx: AppContext, universe: ManagedUniverse): Promise<UniverseVaultEntry[]> {
  const state = await loadVaultState(ctx.db);
  if (!state.rules.some(rule => ruleReaches(rule, universe))) return [];
  const vaults = await sharedVaultNames(ctx);
  return entryViews(sharedVaultsOf(state, universe, vaults).entries, vaults);
}

/// Replace a universe's chosen vaults, in order. Each must be offered to the
/// universe; a required vault is attached anyway and cannot be chosen. A
/// choice made before its vault became required is kept, after the new
/// ones, so the universe still has it chosen if it is offered again. A
/// vault an installed template attaches may be chosen too: it then stays
/// when the template goes.
export async function putUniverseVaultChoices(ctx: AppContext, auth: AuthContext, universe: ManagedUniverse, references: readonly string[], dryRun = false) {
  const vaults = await sharedVaultNames(ctx);
  const resolve = vaultResolver(vaults);
  return vaultTransaction(ctx, dryRun, async tx => {
    const state = await loadVaultState(tx);
    const offered = new Map(computeSharedVaults(state.rules, [], universe, vaults).entries.map(entry => [entry.vaultId, entry.mode]));
    const chosen: string[] = [];
    for (const reference of references) {
      const vaultId = resolve(reference);
      const name = vaultId ? vaults.get(vaultId)!.handle : reference;
      const mode = vaultId && offered.get(vaultId);
      if (mode === "required") throw new GateRefusal(400, `${name} is required for ${universe.handle} and always attached.`);
      if (mode !== "offered") throw new GateRefusal(400, `${name} is not offered to ${universe.handle}.`);
      if (chosen.includes(vaultId!)) throw new GateRefusal(400, "Each vault is listed once.");
      chosen.push(vaultId!);
    }
    const kept = choicesOf(state, universe).sort((a, b) => a.position - b.position)
      .filter(choice => offered.get(choice.vaultId) === "required").map(choice => choice.vaultId);
    const rows = [...chosen, ...kept].map((vaultId, position) => ({ universeId: universe.id, vaultId, position }));
    await tx.delete(schema.universeVaultChoices).where(eq(schema.universeVaultChoices.universeId, universe.id));
    if (rows.length) await tx.insert(schema.universeVaultChoices).values(rows);
    state.choices = [...state.choices.filter(choice => choice.universeId !== universe.id), ...rows];
    const changes = await reconcileUniverses(ctx, state, [universe], vaults, { dryRun, actorId: auth.actorId });
    if (!dryRun) await auditAsSubject(tx, auth, { action: "universe.vaults.choices.put", targetId: universe.lightspeedUniverseId, universeId: universe.id, details: { vaults: chosen.join(",") } });
    return { vaults: entryViews(sharedVaultsOf(state, universe, vaults).entries, vaults), changes };
  }, tx => tx.select({ id: schema.universes.id }).from(schema.universes).where(eq(schema.universes.id, universe.id)).for("key share"));
}

/// Delete a shared vault: its rules and choices go, every managed universe
/// that has it is detached, and then the runtime deletes it. A refusal or
/// failure at any step (a universe that still uses the vault, or one the
/// Platform does not manage that has it) puts the lists back and keeps the
/// rules.
export async function deleteSharedVault(ctx: AppContext, auth: AuthContext, reference: string): Promise<{ vaultId: string; deleted: boolean }> {
  const client = deploymentClient(ctx.env);
  const options = { headers: { "x-lightspeed-actor": auth.actorId }, signal: AbortSignal.timeout(30000) };
  let vaultId: string;
  let holders: number;
  try { ({ vaultId, universes: holders } = (await client.call("deployment/vaults/read", { vault: reference }, options)).vault); }
  catch (error) {
    if (!(error instanceof LightspeedApiError && error.kind === "notFound")) throw error;
    // Nothing to detach; the runtime answers for a vault already gone, and
    // rules or choices left behind by its id go with it.
    const response = await client.call("deployment/vaults/delete", { vault: reference }, options);
    if (UUID.test(reference)) {
      await ctx.db.delete(schema.vaultRules).where(eq(schema.vaultRules.vaultId, reference));
      await ctx.db.delete(schema.universeVaultChoices).where(eq(schema.universeVaultChoices.vaultId, reference));
    }
    return response;
  }
  const vaults = await sharedVaultNames(ctx);
  return vaultTransaction(ctx, false, async tx => {
    const previous = await tx.delete(schema.vaultRules).where(eq(schema.vaultRules.vaultId, vaultId)).returning();
    const unchosen = await tx.delete(schema.universeVaultChoices).where(eq(schema.universeVaultChoices.vaultId, vaultId)).returning();
    const state = await loadVaultState(tx);
    const chosenBy = new Set(unchosen.map(choice => choice.universeId));
    const managed = await managedUniverses(tx);
    const affected = new Set(managed.filter(universe => chosenBy.has(universe.id) || previous.some(rule => ruleReaches(rule, universe))));
    const changes = await planLists(ctx, state, [...affected], vaults);
    // A universe can have the vault without a rule giving it (drift its
    // startup repair could not undo). When the runtime counts more holders
    // than the rules explain, every other managed universe is read, and the
    // vault alone is dropped from those that have it.
    if (holders > changes.filter(change => change.before.includes(vaultId)).length) {
      for (const universe of managed.filter(universe => !affected.has(universe))) {
        const before = await readManagedList(ctx, universe);
        if (before?.includes(vaultId)) changes.push({ universe, before, after: before.filter(id => id !== vaultId) });
      }
    }
    await writeLists(ctx, changes, auth.actorId);
    let response;
    try { response = await client.call("deployment/vaults/delete", { vault: vaultId }, options); }
    catch (error) {
      // The rules come back with the rolled-back transaction, so the lists
      // do too, whatever went wrong.
      await revertLists(ctx, changes, auth.actorId);
      throw isListRefusal(error) ? new GateRefusal(409, error.message) : error;
    }
    if (response.deleted) await auditAsSubject(tx, auth, { action: "vault.delete", targetId: response.vaultId });
    return response;
  });
}

/// The list a universe being created or repaired starts with, under the
/// attachment lock held by `tx` until it commits. Refused when it would
/// exceed the limit. A new universe has no template links yet, so its
/// template vaults arrive with the first apply; a repaired one keeps its
/// links, and their vaults are included. Only the attachment lock is taken:
/// `tx` already holds the universe's rows, which a link change waits for,
/// so taking the link lock here could deadlock.
export async function initialSharedVaults(ctx: AppContext, tx: Pick<Store, "select" | "execute">, universe: ManagedUniverse): Promise<string[]> {
  await lockVaultAttachments(tx);
  const state = await loadVaultState(tx);
  if (!state.rules.some(rule => ruleReaches(rule, universe))) return [];
  const { list } = sharedVaultsOf(state, universe, await sharedVaultNames(ctx));
  if (list.length > MAX_SHARED_UNIVERSE_VAULTS) throw overLimitRefusal([universe]);
  return list;
}

/// Bring a universe being adopted under the rules, under the attachment lock
/// held by `tx` until it commits. A shared vault it already has that the
/// rules offer it stays, recorded as chosen in its current order; one no rule
/// gives it is detached, which the runtime refuses (thrown as is) while
/// something in the universe uses it.
export async function adoptSharedVaults(ctx: AppContext, tx: Executor, universe: ManagedUniverse, actorId?: string): Promise<void> {
  await lockVaultAttachments(tx);
  const state = await loadVaultState(tx);
  const before = await readSharedList(ctx, universe);
  const vaults = state.rules.some(rule => ruleReaches(rule, universe)) ? await sharedVaultNames(ctx) : new Map<string, VaultName>();
  const offered = computeSharedVaults(state.rules, [], universe, vaults).entries.filter(entry => entry.mode === "offered").map(entry => entry.vaultId);
  const choices = before.filter(vaultId => offered.includes(vaultId)).map((vaultId, position) => ({ universeId: universe.id, vaultId, position }));
  if (choices.length) await tx.insert(schema.universeVaultChoices).values(choices);
  const { list } = computeSharedVaults(state.rules, choices, universe, vaults, templateVaultsOf(state, universe));
  if (list.length > MAX_SHARED_UNIVERSE_VAULTS) throw overLimitRefusal([universe]);
  if (!sameList(before, list)) await writeSharedList(ctx, universe, list, actorId);
}

/// Put `vaults` on a universe that already exists at the runtime, when its
/// list differs. A runtime refusal is thrown as is.
export async function applySharedVaults(ctx: AppContext, universe: ManagedUniverse, vaults: string[], actorId?: string): Promise<void> {
  if (!sameList(await readSharedList(ctx, universe), vaults)) await writeSharedList(ctx, universe, vaults, actorId);
}

/// Bring every managed universe to its computed list, writing only those
/// that differ. Runs once at startup to repair drift; one replica does it.
/// A universe whose list cannot be written is logged and skipped. The link
/// lock is waited for, as the lock order wants; the attachment lock is only
/// tried, so that a replica that finds the repair under way skips it.
export async function reconcileAllUniverseVaults(ctx: AppContext): Promise<{ changed: number; refused: number }> {
  const summary = { changed: 0, refused: 0 };
  if (!ctx.env.lightspeedApiUrl || !ctx.env.lightspeedApiToken) return summary;
  await ctx.db.transaction(async tx => {
    await lockTemplateLinks(tx);
    const locked = await tx.execute(sql`SELECT pg_try_advisory_xact_lock(${VAULT_ATTACHMENT_LOCK}) AS locked`);
    if (!locked.rows[0]?.locked) return;
    const state = await loadVaultState(tx);
    const universes = await managedUniverses(tx);
    const vaults = state.rules.length ? await sharedVaultNames(ctx) : new Map<string, VaultName>();
    for (const universe of universes) {
      const { list } = sharedVaultsOf(state, universe, vaults);
      try {
        if (list.length > MAX_SHARED_UNIVERSE_VAULTS) throw overLimitRefusal([universe]);
        const before = await readSharedList(ctx, universe);
        if (sameList(before, list)) continue;
        await writeSharedList(ctx, universe, list);
        summary.changed += 1;
      } catch (error) {
        summary.refused += 1;
        console.error(`[vaults] Could not bring the shared vaults of ${universe.handle} up to date`, error instanceof Error ? error.message : "unknown error");
      }
    }
  });
  return summary;
}

/// One universe's shared vaults as a reconcile computed and wrote them.
export interface UniverseVaultReconcile extends SharedVaults {
  /// The shared part of the runtime list before the write, in lookup order;
  /// null when the runtime does not have the universe (nothing was written).
  before: string[] | null;
}

/// Bring the given universes' runtime lists to the lists computed from the
/// vault rules, their own choices and the vaults of their installed
/// templates (every link that is not a copy), in its own transaction under
/// `TEMPLATE_LINK_LOCK` then `VAULT_ATTACHMENT_LOCK`. Template vaults never
/// make it refuse: those that do not fit are denied. A runtime refusal of a
/// list is a 409, as for `reconcileUniverses`, and puts back every list it
/// wrote. Returns the computed result per Platform universe id; a universe
/// that is not managed (provisioning or deleting) or no longer exists is left
/// out. Call it outside any transaction that holds either lock: it takes
/// them on its own connection.
export async function reconcileUniverseVaultLists(ctx: AppContext, universeIds: readonly string[]): Promise<Map<string, UniverseVaultReconcile>> {
  if (!universeIds.length) return new Map();
  return vaultTransaction(ctx, false, tx => reconcileListsIn(ctx, tx, universeIds));
}

/// Make `change` and bring the given universes' lists to what follows from
/// it, as one. `change` runs first in the reconcile's transaction, under its
/// locks, and says whether to reconcile; when it does, a list the runtime
/// refuses rolls `change` back and is thrown as a 409, as for
/// `reconcileUniverseVaultLists`. So a link whose template attached vaults
/// can end only once the runtime has detached them: a refused detach leaves
/// the link as it was, for its caller to report and try again. `rows` locks
/// the template and universe rows `change` locks or references, before
/// either lock, as `vaultTransaction` explains. Call it outside any
/// transaction that holds either lock.
export async function changeWithVaultLists<T>(
  ctx: AppContext,
  universeIds: readonly string[],
  change: (tx: VaultTransaction) => Promise<{ value: T; reconcile: boolean }>,
  rows?: (tx: VaultExecutor) => Promise<unknown>,
): Promise<{ value: T; results: Map<string, UniverseVaultReconcile> }> {
  return vaultTransaction(ctx, false, async tx => {
    const { value, reconcile } = await change(tx);
    return { value, results: reconcile && universeIds.length ? await reconcileListsIn(ctx, tx, universeIds) : new Map<string, UniverseVaultReconcile>() };
  }, rows);
}

async function reconcileListsIn(ctx: AppContext, tx: Executor, universeIds: readonly string[]): Promise<Map<string, UniverseVaultReconcile>> {
  const results = new Map<string, UniverseVaultReconcile>();
  const state = await loadVaultState(tx);
  const universes = await managedUniverses(tx, [...new Set(universeIds)]);
  // Names resolve template references even where no rule reaches, so an
  // unknown vault is told apart from one that is not offered.
  const named = universes.some(universe => state.rules.some(rule => ruleReaches(rule, universe)) || state.templateLinks.some(link => link.universeId === universe.id));
  const vaults = named ? await sharedVaultNames(ctx) : new Map<string, VaultName>();
  const computed = universes.map(universe => ({ universe, shared: sharedVaultsOf(state, universe, vaults) }));
  const over = computed.filter(({ shared }) => shared.list.length > MAX_SHARED_UNIVERSE_VAULTS).map(({ universe }) => universe);
  if (over.length) throw overLimitRefusal(over);
  const changes: ListChange[] = [];
  for (const { universe, shared } of computed) {
    const before = await readManagedList(ctx, universe);
    results.set(universe.id, { ...shared, before });
    if (before && !sameList(before, shared.list)) changes.push({ universe, before, after: shared.list });
  }
  await writeLists(ctx, changes);
  return results;
}

/// Which of a template's vaults (`references`, in its order) become a
/// universe's own choices when its link ends without removal, turns into a
/// copy, or is copied; `attached` is the shared part of the universe's
/// runtime list. Only a vault the template holds moves: one the runtime has
/// attached, or that the list computed with the template's link (as `state`
/// holds it, with these references) attaches. It must be offered and not
/// chosen already. A move must keep every vault that is attached, or that
/// the list computed with the link attaches, and that the list stays with
/// once the link is gone; and the list must stay within the limit. So a move
/// never takes a vault the template never had, and never pushes out a vault
/// another installed template attached: a starter copy's vaults give way to
/// them. Returns the new choices, after the universe's existing ones.
export function templateVaultChoices(
  state: VaultState,
  universe: ManagedUniverse,
  vaults: ReadonlyMap<string, Pick<VaultName, "handle">>,
  templateId: string,
  references: readonly string[],
  attached: readonly string[],
): VaultChoice[] {
  const choices = choicesOf(state, universe);
  const own = state.templates.get(templateId);
  const holds = new Set(attached);
  if (own && state.templateLinks.some(link => link.universeId === universe.id && link.templateId === templateId)) {
    const withLink = computeSharedVaults(state.rules, choices, universe, vaults, templateVaultsOf(state, universe, { include: { ...own, vaults: references } }));
    for (const vaultId of withLink.list) holds.add(vaultId);
  }
  const others = templateVaultsOf(state, universe, { exclude: templateId });
  const listWith = (next: readonly VaultChoice[]) => computeSharedVaults(state.rules, next, universe, vaults, others).list;
  const kept = listWith(choices).filter(vaultId => holds.has(vaultId));
  const offered = new Set(computeSharedVaults(state.rules, [], universe, vaults).entries.filter(entry => entry.mode === "offered").map(entry => entry.vaultId));
  const chosen = new Set(choices.map(choice => choice.vaultId));
  let position = choices.reduce((next, choice) => Math.max(next, choice.position + 1), 0);
  let next = choices;
  const resolve = vaultResolver(vaults);
  const added: VaultChoice[] = [];
  for (const reference of references) {
    const vaultId = resolve(reference);
    if (vaultId === undefined || !offered.has(vaultId) || chosen.has(vaultId) || !holds.has(vaultId)) continue;
    const choice = { universeId: universe.id, vaultId, position };
    const list = listWith([...next, choice]);
    if (list.length > MAX_SHARED_UNIVERSE_VAULTS || kept.some(keptId => !list.includes(keptId))) continue;
    next = [...next, choice];
    chosen.add(vaultId);
    added.push(choice);
    position += 1;
  }
  return added;
}

/// Make the vaults a template holds in a universe the universe's own
/// choices, so that what an unlink or a starter copy leaves behind keeps
/// working; `templateVaultChoices` decides which. `references` are the
/// vaults the install has, by default those the template's stored content
/// lists: a caller that has just replaced the content passes the previous
/// ones. Runs in the caller's transaction, which holds the template link
/// lock, before or after the link ends. When there are references, it locks
/// the universe's row and then the vault attachment lock in it, the order
/// creation and repair take them in, and reads the universe's runtime list;
/// the caller reconciles the list after it commits. Returns the vault ids
/// chosen.
export async function convertTemplateVaultsToChoices(ctx: AppContext, tx: VaultExecutor, universe: ManagedUniverse, templateId: string, options: { references?: readonly string[] } = {}): Promise<string[]> {
  let references = options.references;
  if (!references) {
    const [template] = await tx.select({ vaults: sql<unknown>`${schema.templates.content}->'vaults'` }).from(schema.templates).where(eq(schema.templates.id, templateId));
    references = vaultReferences(template?.vaults);
  }
  if (!references.length) return [];
  await tx.select({ id: schema.universes.id }).from(schema.universes).where(eq(schema.universes.id, universe.id)).for("key share");
  await lockVaultAttachments(tx);
  const state = await loadVaultState(tx);
  if (!state.rules.some(rule => ruleReaches(rule, universe))) return [];
  const vaults = await sharedVaultNames(ctx);
  const attached = await readManagedList(ctx, universe) ?? [];
  const rows = templateVaultChoices(state, universe, vaults, templateId, references, attached);
  if (rows.length) await tx.insert(schema.universeVaultChoices).values(rows).onConflictDoNothing();
  return rows.map(row => row.vaultId);
}
