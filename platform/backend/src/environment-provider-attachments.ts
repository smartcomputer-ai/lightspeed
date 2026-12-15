import { and, eq, inArray, isNull, ne, or, sql } from "drizzle-orm";
import { schema } from "@lightspeed-ai/platform-db";
import type {
  EnvironmentProviderRuleInput, EnvironmentProviderRuleView, ProviderSyncStatus,
  UniverseEnvironmentProviderChange, UniverseEnvironmentProviderEntry,
} from "@lightspeed-ai/platform-shared";
import type { AppContext } from "./context.js";
import type { AuthContext } from "./auth-context.js";
import { auditAsSubject } from "./identity-audit.js";
import { deploymentClient, GateRefusal } from "./runtime-client.js";
import { managedUniverses, resolveOrganizations } from "./vault-attachments.js";
import { resolveDistribution, ruleReaches, type ManagedUniverse } from "./universe-reach.js";

const { environmentProviderRules: rules, universeProviderChoices: choices, universeProviderSync: sync } = schema;
type Store = AppContext["db"];
type Transaction = Parameters<Parameters<Store["transaction"]>[0]>[0];
type Reader = Pick<Store, "select">;
const pending: ProviderSyncStatus = { status: "pending", error: null };
const options = () => ({ signal: AbortSignal.timeout(10000) });

// Policy changes commit together with their pending markers. Each subsequent
// runtime write takes the same lock across replicas, reads the latest policy
// and keeps the lock through the response. Never replay a queued grant list.
const PROVIDER_LOCK = 731845920117;
function serialized<T>(ctx: AppContext, work: (tx: Transaction) => Promise<T>) {
  return ctx.db.transaction(async tx => {
    await tx.execute(sql`SELECT pg_advisory_xact_lock(${PROVIDER_LOCK})`);
    return work(tx);
  });
}

function loadRules(db: Reader, providerId?: string): Promise<EnvironmentProviderRuleView[]> {
  return db.select({
    providerId: rules.providerId, scope: rules.scope, mode: rules.mode,
    organizationId: rules.organizationId, organizationHandle: schema.organization.slug,
  }).from(rules).leftJoin(schema.organization, eq(schema.organization.id, rules.organizationId))
    .where(providerId === undefined ? undefined : eq(rules.providerId, providerId))
    .orderBy(rules.providerId, rules.scope, rules.organizationId);
}

async function loadState(db: Reader, id?: string) {
  const policies = await loadRules(db);
  const selected = new Map<string, Set<string>>();
  for (const row of await db.select().from(choices).where(id ? eq(choices.universeId, id) : undefined)) {
    const ids = selected.get(row.universeId) ?? new Set<string>();
    ids.add(row.providerId);
    selected.set(row.universeId, ids);
  }
  const statuses = new Map<string, ProviderSyncStatus>();
  for (const { universeId, status, error } of await db.select().from(sync).where(id ? eq(sync.universeId, id) : undefined)) {
    statuses.set(universeId, { status, error });
  }
  return { policies, selected, statuses };
}
type State = Awaited<ReturnType<typeof loadState>>;

function distribution(state: State, universe: ManagedUniverse) {
  return resolveDistribution(state.policies, universe, rule => rule.providerId, state.selected.get(universe.id) ?? new Set());
}

function desired(state: State, universe: ManagedUniverse) {
  return [...distribution(state, universe)].filter(([, entry]) => entry.attached).map(([id]) => id).sort();
}

async function registrations(ctx: AppContext) {
  const { providers } = await deploymentClient(ctx.env).call("deployment/environment-providers/list", {}, options());
  return new Map(providers.map(p => [p.providerId, p.displayName ?? null]));
}

async function describe(ctx: AppContext, state: State, universe: ManagedUniverse) {
  const entries = distribution(state, universe);
  const names = entries.size ? await registrations(ctx).catch(() => undefined) : undefined;
  const providers: UniverseEnvironmentProviderEntry[] = [...entries.values()].map(({ rule, chosen, attached }) => ({
    providerId: rule.providerId, displayName: names?.get(rule.providerId) ?? null,
    scope: rule.scope, mode: rule.mode, chosen, attached,
  }));
  return { providers, sync: state.statuses.get(universe.id) ?? pending };
}

export async function listProviderRules(ctx: AppContext) {
  return serialized(ctx, async tx => {
    const state = await loadState(tx);
    const universes = (await managedUniverses(tx)).map(u => ({
      universeId: u.lightspeedUniverseId, handle: u.handle, providerIds: desired(state, u),
      sync: state.statuses.get(u.id) ?? pending,
    }));
    return { rules: state.policies, universes };
  });
}

export async function readProviderRules(ctx: AppContext, providerId: string) {
  const rows = await loadRules(ctx.db, providerId);
  if (!rows.length && !(await registrations(ctx)).has(providerId)) throw new GateRefusal(404, "environment provider not found");
  return { providerId, rules: rows };
}

export function deleteEnvironmentProvider(ctx: AppContext, providerId: string) {
  return serialized(ctx, async tx => {
    if ((await loadRules(tx, providerId)).length) throw new GateRefusal(409, "remove the provider's distribution rules before deleting it");
    return deploymentClient(ctx.env).call("deployment/environment-providers/delete", { providerId }, options());
  });
}

async function inventory(ctx: AppContext, universe: string, removed: string[], signal: AbortSignal) {
  try {
    const client = deploymentClient(ctx.env, universe);
    let count = 0;
    for (const providerId of removed) {
      let after: string | undefined;
      do {
        if (signal.aborted) return null;
        const page = await client.call("environments/list", { providerId, after }, { signal });
        count += page.environments?.length ?? 0;
        after = page.nextAfter ?? undefined;
      } while (after);
    }
    return count;
  } catch {
    return null;
  }
}

function diff(previous: State, next: State, universes: ManagedUniverse[]) {
  const changes: UniverseEnvironmentProviderChange[] = [];
  for (const u of universes) {
    const before = desired(previous, u);
    const after = desired(next, u);
    if (same(before, after)) continue;
    changes.push({
      universeId: u.lightspeedUniverseId, handle: u.handle, organizationId: u.organizationId, before, after,
      affectedEnvironments: before.some(id => !after.includes(id)) ? null : 0,
    });
  }
  return changes;
}

// Inventory is advisory. Never hold the deployment lock waiting for pages,
// and share one deadline across all universes in the preview.
async function countAffected(ctx: AppContext, changes: UniverseEnvironmentProviderChange[]) {
  const signal = AbortSignal.timeout(5000);
  for (const change of changes) {
    if (signal.aborted) break;
    if (change.affectedEnvironments === 0) continue;
    const removed = change.before.filter(id => !change.after.includes(id));
    change.affectedEnvironments = await inventory(ctx, change.universeId, removed, signal);
  }
}

function same(a: string[], b: string[]) {
  return a.length === b.length && a.every((id, i) => id === b[i]);
}

async function mark(tx: Transaction, ids: string[], status: ProviderSyncStatus) {
  if (!ids.length) return;
  await tx.insert(sync).values(ids.map(universeId => ({ universeId, ...status })))
    .onConflictDoUpdate({ target: sync.universeId, set: { ...status, updatedAt: new Date() } });
}

export async function putProviderRules(ctx: AppContext, auth: AuthContext, providerId: string, input: EnvironmentProviderRuleInput[], dryRun = false) {
  const orgs = await resolveOrganizations(ctx, input.flatMap(rule => rule.organization === undefined ? [] : [rule.organization]));
  const replacement = input.map(({ scope, organization, mode }) => {
    const org = organization === undefined ? undefined : orgs.get(organization);
    return { providerId, scope, organizationId: org?.id ?? null, organizationHandle: org?.slug ?? null, mode };
  });
  if (new Set(replacement.map(r => [r.scope, r.organizationId].join(":"))).size !== replacement.length) {
    throw new GateRefusal(400, "duplicate provider rule scope");
  }
  const { changes, ids } = await serialized(ctx, async tx => {
    const state = await loadState(tx);
    const old = state.policies.filter(r => r.providerId === providerId);
    // A runtime outage must not block narrowing an existing policy.
    if (!old.length && !(await registrations(ctx)).has(providerId)) throw new GateRefusal(404, "environment provider not found");
    const next = { ...state, policies: [...state.policies.filter(r => r.providerId !== providerId), ...replacement] };
    const reach = [...old, ...replacement];
    const affected = (await managedUniverses(tx)).filter(u =>
      state.selected.get(u.id)?.has(providerId) || reach.some(rule => ruleReaches(rule, u)));
    const changes = diff(state, next, affected);
    const changed = new Set(changes.map(change => change.universeId));
    const ids = affected.filter(u => changed.has(u.lightspeedUniverseId) || state.statuses.get(u.id)?.status !== "synced").map(u => u.id);
    if (!dryRun) {
      await tx.delete(rules).where(eq(rules.providerId, providerId));
      if (replacement.length) await tx.insert(rules).values(replacement.map(({ organizationHandle: _, ...rule }) => rule));
      const keep = new Set(affected.filter(u => distribution(next, u).get(providerId)?.chosen).map(u => u.id));
      const stale = [...state.selected].filter(([id, selected]) => selected.has(providerId) && !keep.has(id)).map(([id]) => id);
      if (stale.length) await tx.delete(choices).where(and(eq(choices.providerId, providerId), inArray(choices.universeId, stale)));
      await mark(tx, ids, pending);
      await auditAsSubject(tx, auth, { action: "environment-provider.rules.put", targetId: providerId, details: { rules: String(input.length), changes: String(changes.length) } });
    }
    return { changes, ids };
  });
  if (dryRun) await countAffected(ctx, changes);
  else {
    // The worker picks up any remaining pending rows on its next pass.
    const signal = AbortSignal.timeout(2000);
    for (const id of ids) {
      if (signal.aborted) break;
      await reconcileUniverseProviders(ctx, id, false, signal);
    }
  }
  return { providerId, rules: replacement, changes };
}

async function current(db: Reader, id: string) {
  const [universe] = await managedUniverses(db, [id]);
  if (!universe) throw new GateRefusal(404, "universe not found");
  return universe;
}

export async function readUniverseProviders(ctx: AppContext, id: string) {
  const { universe, state } = await serialized(ctx, async tx => ({ universe: await current(tx, id), state: await loadState(tx, id) }));
  return describe(ctx, state, universe);
}

export async function putUniverseProviders(ctx: AppContext, auth: AuthContext, id: string, providerIds: string[], dryRun = false) {
  const { universe, next, changes } = await serialized(ctx, async tx => {
    const universe = await current(tx, id);
    const state = await loadState(tx, id);
    const offered = distribution(state, universe);
    if (new Set(providerIds).size !== providerIds.length) throw new GateRefusal(400, "duplicate environment provider");
    if (providerIds.some(key => offered.get(key)?.rule.mode !== "offered")) throw new GateRefusal(400, "only offered providers can be chosen");
    const next = { ...state, selected: new Map([[id, new Set(providerIds)]]) };
    const changes = diff(state, next, [universe]);
    if (!dryRun) {
      await tx.delete(choices).where(eq(choices.universeId, id));
      if (providerIds.length) await tx.insert(choices).values(providerIds.map(providerId => ({ universeId: id, providerId })));
      await mark(tx, [id], pending);
      await auditAsSubject(tx, auth, { action: "universe.environment-providers.put", universeId: id, targetId: universe.lightspeedUniverseId, details: { choices: String(providerIds.length) } });
    }
    return { universe, next, changes };
  });
  if (!dryRun) {
    await reconcileUniverseProviders(ctx, id);
    return { ...await readUniverseProviders(ctx, id), changes };
  }
  await countAffected(ctx, changes);
  return { ...await describe(ctx, next, universe), changes };
}

export async function reconcileUniverseProviders(ctx: AppContext, id: string, checkDrift = false, signal?: AbortSignal) {
  await ctx.db.transaction(async tx => {
    if (signal) {
      // The request's fast path can leave a pending row to the worker.
      const [lock] = await tx.select({ acquired: sql<boolean>`pg_try_advisory_xact_lock(${PROVIDER_LOCK})` }).from(sync).where(eq(sync.universeId, id));
      if (!lock?.acquired || signal.aborted) return;
    } else {
      await tx.execute(sql`SELECT pg_advisory_xact_lock(${PROVIDER_LOCK})`);
    }
    const [u] = await managedUniverses(tx, [id]);
    if (!u || signal?.aborted) return;
    const state = await loadState(tx, id);
    const resolved = distribution(state, u);
    const stale = [...state.selected.get(id) ?? []].filter(key => !resolved.get(key)?.chosen);
    if (stale.length) await tx.delete(choices).where(and(eq(choices.universeId, id), inArray(choices.providerId, stale)));
    const universe = u.lightspeedUniverseId;
    const providerIds = desired(state, u);
    let status: ProviderSyncStatus;
    try {
      const client = deploymentClient(ctx.env);
      const live = checkDrift && state.statuses.get(id)?.status === "synced"
        ? await client.call("deployment/environment-provider-bindings/list", { universe }, options()) : undefined;
      if (live && same((live.bindings ?? []).map(b => b.providerId).sort(), providerIds)) return;
      const result = await client.call("deployment/environment-providers/bindings/replace", { universe, providerIds }, signal ? { signal } : options());
      if (!same((result.bindings ?? []).map(b => b.providerId).sort(), providerIds)) throw new Error("binding mismatch");
      status = { status: "synced", error: null };
    } catch {
      status = { status: "failed", error: "Could not synchronize environment provider bindings with the runtime. Will retry." };
    }
    await mark(tx, [id], status);
  });
}

export async function runProviderPass(ctx: AppContext, checkDrift = true) {
  const { universes } = schema;
  const queued = await ctx.db.select({ id: universes.id }).from(universes)
    .leftJoin(sync, eq(sync.universeId, universes.id))
    .where(and(inArray(universes.status, ["active", "archived"]),
      checkDrift ? undefined : or(isNull(sync.status), ne(sync.status, "synced"))))
    .orderBy(sql`case when ${sync.status} = 'synced' then 1 else 0 end`, sync.updatedAt);
  for (const { id } of queued) await reconcileUniverseProviders(ctx, id, true);
}

export function startProviderSync(ctx: AppContext) {
  let stopped = false;
  let timer: NodeJS.Timeout | undefined;
  let pass = 0;
  async function run() {
    try {
      await runProviderPass(ctx, pass++ % 10 === 0);
    } catch {
      console.error("[environment-providers] Could not reconcile provider bindings, will retry");
    }
    if (!stopped) timer = setTimeout(run, 30000);
  }
  void run();
  return () => { stopped = true; clearTimeout(timer); };
}
