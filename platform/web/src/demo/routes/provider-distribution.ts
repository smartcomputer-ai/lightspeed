import { Hono } from "hono";
import {
  PLATFORM_OPERATIONS, resolveDistribution, type EnvironmentProviderRuleView,
  type UniverseEnvironmentProviderChange, type UniverseEnvironmentProviderEntry,
} from "@lightspeed-ai/platform-shared";
import { demoDeploymentAllows, demoUniverseActions } from "../access";
import type { DemoStore, UniverseState } from "../store";
import { badRequest, notFound, readBody } from "./common";

// The demo serves both sides of the API from the same store, so a save
// takes effect immediately and a dry run needs no rollback.
const sync = { status: "synced", error: null } as const;

function entries(store: DemoStore, state: UniverseState, rules = store.providerRules, choices = state.providerChoices): UniverseEnvironmentProviderEntry[] {
  const organizationId = state.universe.organizationId ?? "";
  const personal = store.organizations.get(organizationId)?.personal === true;
  const resolved = resolveDistribution(rules, { organizationId, personal }, (rule) => rule.providerId, new Set(choices));
  return [...resolved.values()].map(({ rule, attached, chosen }) => ({
    providerId: rule.providerId, displayName: store.environmentProviders.get(rule.providerId)?.displayName ?? null,
    scope: rule.scope, mode: rule.mode, attached, chosen,
  }));
}

function attached(providers: UniverseEnvironmentProviderEntry[]) {
  return providers.filter((p) => p.attached).map((p) => p.providerId).sort();
}

export function availableProviderIds(store: DemoStore, state: UniverseState) {
  return new Set(attached(entries(store, state)));
}

function changes(store: DemoStore, state: UniverseState, providers: UniverseEnvironmentProviderEntry[]): UniverseEnvironmentProviderChange[] {
  const before = attached(entries(store, state));
  const after = attached(providers);
  if (before.length === after.length && before.every((id, i) => after[i] === id)) return [];
  const removed = before.filter((id) => !after.includes(id));
  const affectedEnvironments = [...state.environments.values()].filter((env) =>
    env.state !== "closed" && env.source.type === "provisioned" && removed.includes(env.source.providerId)).length;
  const { lightspeedUniverseId: universeId, handle, organizationId } = state.universe;
  return [{ universeId, handle, organizationId: organizationId ?? "", before, after, affectedEnvironments }];
}

export function providerRoutes(store: DemoStore): Hono {
  const app = new Hono();
  const denied = { error: "deployment permission required: configureDeployment" };
  app.get("/environment-provider-rules", (c) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json(denied, 403);
    const universes = [...store.universes.values()].map((state) => ({
      universeId: state.universe.lightspeedUniverseId, handle: state.universe.handle,
      providerIds: attached(entries(store, state)), sync,
    }));
    return c.json({ rules: store.providerRules, universes });
  });

  app.get("/environment-providers/:providerId/rules", (c) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json(denied, 403);
    const providerId = c.req.param("providerId");
    if (!store.environmentProviders.has(providerId)) return notFound(c);
    return c.json({ providerId, rules: store.providerRules.filter((rule) => rule.providerId === providerId) });
  });

  app.put("/environment-providers/:providerId/rules", async (c) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json(denied, 403);
    const providerId = c.req.param("providerId");
    if (!store.environmentProviders.has(providerId)) return notFound(c);
    const parsed = PLATFORM_OPERATIONS["platform/environment-providers/rules/put"].params.safeParse({ ...await readBody(c), providerId });
    if (!parsed.success) return badRequest(c, parsed.error.issues[0]!.message);
    const rules: EnvironmentProviderRuleView[] = [];
    for (const { scope, organization, mode } of parsed.data.rules) {
      const org = organization && (store.organizations.get(organization)
        ?? [...store.organizations.values()].find((item) => item.handle === organization));
      if (organization && !org) return badRequest(c, "unknown organization");
      const organizationId = org ? org.id : null;
      if (rules.some((rule) => rule.scope === scope && rule.organizationId === organizationId)) {
        return badRequest(c, "duplicate provider rule scope");
      }
      rules.push({ providerId, scope, mode, organizationId, organizationHandle: org ? org.handle : null });
    }
    const next = [...store.providerRules.filter((rule) => rule.providerId !== providerId), ...rules];
    const impact = [...store.universes.values()].flatMap((state) => {
      const providers = entries(store, state, next);
      const change = changes(store, state, providers);
      if (!parsed.data.dryRun) state.providerChoices = providers.filter((p) => p.chosen).map((p) => p.providerId);
      return change;
    });
    if (!parsed.data.dryRun) store.providerRules = next;
    return c.json({ providerId, rules, changes: impact });
  });

  const universe = (ref: string) => [...store.universes.values()].find(({ universe: u }) =>
    u.id === ref || u.handle === ref || u.lightspeedUniverseId === ref);
  app.get("/universes/:universe/environment-providers", (c) => {
    const state = universe(c.req.param("universe"));
    if (!state || !demoUniverseActions(store, state).has("read")) return notFound(c);
    return c.json({ providers: entries(store, state), sync });
  });
  app.put("/universes/:universe/environment-providers", async (c) => {
    const ref = c.req.param("universe");
    const state = universe(ref);
    if (!state) return notFound(c);
    if (!demoUniverseActions(store, state).has("administer")) return c.json({ error: "universe permission required: administer" }, 403);
    const parsed = PLATFORM_OPERATIONS["platform/universes/environment-providers/put"].params.safeParse({ ...await readBody(c), universe: ref });
    if (!parsed.success) return badRequest(c, parsed.error.issues[0]!.message);
    const { providerIds, dryRun } = parsed.data;
    const providers = entries(store, state, store.providerRules, providerIds);
    if (providerIds.some((id) => !providers.some((p) => p.providerId === id && p.mode === "offered"))) {
      return badRequest(c, "only offered providers can be chosen");
    }
    const impact = changes(store, state, providers);
    if (!dryRun) state.providerChoices = providerIds;
    return c.json({ providers, sync, changes: impact });
  });
  return app;
}
