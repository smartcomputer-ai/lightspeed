/// Shared vaults: the model providers and credentials a Platform Admin sets
/// once, and the rules that say where each applies. A universe uses the
/// required vaults its rules reach, the offered ones its admins chose, and
/// the offered ones its installed templates list; the list is computed,
/// never stored. The demo starts with no vault; a vault
/// made here holds only the non-secret views, like every other demo secret.
import { Hono } from "hono";
import type { ModelEndpointConfig, SecretCredential, SecretProvider, SecretsInventory, UniverseVault, Vault } from "@/api";
import {
  MAX_SHARED_UNIVERSE_VAULTS,
  PLATFORM_OPERATIONS,
  universeHandleSchema,
  type UniverseVaultChange,
  type UniverseVaultEntry,
  type VaultRuleMode,
  type VaultRuleScope,
  type VaultRuleView,
} from "@lightspeed-ai/platform-shared";
import { demoDeploymentAllows, demoUniverseActions } from "../access";
import type { DemoStore, DemoTemplate, DemoVault, DemoVaultRule, UniverseState } from "../store";
import { installedTemplates } from "../template-reach";
import { badRequest, conflict, notFound, parseRequestHeaders, readBody, universeFor } from "./common";

function text(value: unknown): string | undefined {
  return typeof value === "string" && value.trim() ? value.trim() : undefined;
}

function findVault(store: DemoStore, reference: string): DemoVault | undefined {
  return store.vaults.get(reference) ?? [...store.vaults.values()].find((vault) => vault.view.handle === reference);
}

/// Lower is more specific: it names the scope a vault reaches a universe through.
const SPECIFICITY: Record<VaultRuleScope, number> = { organization: 0, personalOrganizations: 1, deployment: 2 };

interface Reach {
  vault: DemoVault;
  mode: VaultRuleMode;
  scope: VaultRuleScope;
  position: number;
}

/// How a vault reaches a universe, if any rule of it does: required beats
/// offered, and the most specific rule of the winning mode names the scope.
function reach(store: DemoStore, vault: DemoVault, state: UniverseState): Reach | null {
  const organizationId = state.universe.organizationId ?? null;
  const personal = organizationId !== null && store.organizations.get(organizationId)?.personal === true;
  const reaching = vault.rules.filter((rule) => rule.scope === "deployment"
    || (rule.scope === "organization" && rule.organizationId === organizationId)
    || (rule.scope === "personalOrganizations" && personal));
  if (reaching.length === 0) return null;
  const mode = reaching.some((rule) => rule.mode === "required") ? "required" : "offered";
  const rule = reaching.filter((entry) => entry.mode === mode).sort((left, right) => SPECIFICITY[left.scope] - SPECIFICITY[right.scope])[0]!;
  return { vault, mode, scope: rule.scope, position: rule.position };
}

function reached(store: DemoStore, state: UniverseState): Reach[] {
  return [...store.vaults.values()].flatMap((vault) => reach(store, vault, state) ?? []);
}

/// How one vault a template lists stands in a universe: attached (by the
/// template, or already by a choice or a rule), or left out because no vault
/// has that handle or id (`unknown`), no rule of the vault offers or requires
/// it for the universe (`notOffered`), or the universe has no room left
/// (`limit`).
export interface TemplateVault {
  templateId: string;
  /// The vault as the template writes it.
  vault: string;
  vaultId: string | null;
  status: "attached" | "notOffered" | "limit" | "unknown";
}

/// The shared vaults a universe uses, by id, in lookup order, and how each
/// vault its installed templates list stands. The list is the offered vaults
/// it chose, in its order, then the offered vaults its installed templates
/// list, in link order, then the required ones from the most specific scope
/// down, each scope by rule position, then handle, then id. Template vaults
/// take only the room the choices and required vaults leave; the rest are
/// left out, never refused. `exclude` leaves one template out, to tell what
/// it attaches itself; `include` counts one as installed, last, when it is
/// not yet, for a plan.
export function sharedVaults(store: DemoStore, state: UniverseState, options: { exclude?: string; include?: DemoTemplate } = {}): { list: string[]; templateVaults: TemplateVault[] } {
  const reaches = reached(store, state);
  const chosen = state.vaultChoices.filter((vaultId) => reaches.some((entry) => entry.vault.view.vaultId === vaultId && entry.mode === "offered"));
  const required = reaches.filter((entry) => entry.mode === "required")
    .sort((left, right) => SPECIFICITY[left.scope] - SPECIFICITY[right.scope] || left.position - right.position
      || left.vault.view.handle.localeCompare(right.vault.view.handle) || left.vault.view.vaultId.localeCompare(right.vault.view.vaultId))
    .map((entry) => entry.vault.view.vaultId);
  const room = MAX_SHARED_UNIVERSE_VAULTS - chosen.length - required.length;
  const templates = installedTemplates(store, state).filter((template) => template.id !== options.exclude);
  if (options.include && !templates.some((template) => template.id === options.include!.id)) templates.push(options.include);
  const fromTemplates: string[] = [];
  const templateVaults: TemplateVault[] = [];
  for (const template of templates) {
    for (const reference of template.content.vaults ?? []) {
      const vault = findVault(store, reference);
      const vaultId = vault?.view.vaultId ?? null;
      const how = vault ? reaches.find((entry) => entry.vault === vault) : undefined;
      let status: TemplateVault["status"];
      if (!vault || vaultId === null) status = "unknown";
      else if (!how) status = "notOffered";
      else if (how.mode === "required" || chosen.includes(vaultId) || fromTemplates.includes(vaultId)) status = "attached";
      else if (fromTemplates.length < room) {
        fromTemplates.push(vaultId);
        status = "attached";
      } else status = "limit";
      templateVaults.push({ templateId: template.id, vault: reference, vaultId, status });
    }
  }
  return { list: [...chosen, ...fromTemplates, ...required], templateVaults };
}

/// The shared vaults a universe uses, by id, in lookup order.
export function sharedVaultIds(store: DemoStore, state: UniverseState): string[] {
  return sharedVaults(store, state).list;
}

/// Makes the offered vaults a template attaches the universe's own choices,
/// after the ones it has, so that what an unlink or a starter copy leaves
/// behind keeps working. Only vaults the template has attached move: one
/// left out for lack of room would push another vault out.
export function chooseTemplateVaults(store: DemoStore, state: UniverseState, template: DemoTemplate): void {
  const reaches = reached(store, state);
  for (const { templateId, vaultId, status } of sharedVaults(store, state).templateVaults) {
    if (templateId !== template.id || status !== "attached" || vaultId === null || state.vaultChoices.includes(vaultId)) continue;
    if (reaches.some((entry) => entry.vault.view.vaultId === vaultId && entry.mode === "offered")) state.vaultChoices = [...state.vaultChoices, vaultId];
  }
}

/// Every vault required for or offered to a universe: the ones it uses in
/// lookup order, then the offered ones it did not choose, by handle. Each
/// names the installed templates that list it, in link order.
function universeVaultEntries(store: DemoStore, state: UniverseState): UniverseVaultEntry[] {
  const { list, templateVaults } = sharedVaults(store, state);
  const entry = ({ vault, mode, scope }: Reach): UniverseVaultEntry => {
    const index = list.indexOf(vault.view.vaultId);
    const templateIds = [...new Set(templateVaults.filter((use) => use.vaultId === vault.view.vaultId).map((use) => use.templateId))];
    return {
      vaultId: vault.view.vaultId, handle: vault.view.handle, displayName: vault.view.displayName ?? null, mode, scope,
      chosen: mode === "offered" && state.vaultChoices.includes(vault.view.vaultId),
      attached: index >= 0, position: index >= 0 ? index + 1 : null,
      templates: templateIds.flatMap((templateId) => {
        const template = store.templates.get(templateId);
        return template ? [{ templateId, handle: template.handle, displayName: template.content.displayName ?? null }] : [];
      }),
    };
  };
  const entries = reached(store, state).map(entry);
  return [
    ...entries.filter((candidate) => candidate.attached).sort((left, right) => left.position! - right.position!),
    ...entries.filter((candidate) => !candidate.attached).sort((left, right) => left.handle.localeCompare(right.handle)),
  ];
}

function vaultView(store: DemoStore, vault: DemoVault): Vault {
  const universes = [...store.universes.values()].filter((universe) => sharedVaultIds(store, universe).includes(vault.view.vaultId)).length;
  return { ...vault.view, universes };
}

function ruleView(store: DemoStore, vaultId: string, rule: DemoVaultRule): VaultRuleView {
  const organizationHandle = rule.organizationId ? store.organizations.get(rule.organizationId)?.handle ?? null : null;
  return { vaultId, scope: rule.scope, organizationId: rule.organizationId, organizationHandle, mode: rule.mode, position: rule.position };
}

function universeVaults(store: DemoStore, universe: UniverseState): UniverseVault[] {
  return [
    { vaultId: universe.universe.lightspeedUniverseId, own: true, position: 0, handle: null, displayName: null },
    ...sharedVaultIds(store, universe).flatMap((vaultId, index) => {
      const vault = store.vaults.get(vaultId);
      return vault ? [{ vaultId, own: false, position: index + 1, handle: vault.view.handle, displayName: vault.view.displayName ?? null }] : [];
    }),
  ];
}

/// What the shared vaults a universe uses hold, in lookup order.
export function sharedInventory(store: DemoStore, universe: UniverseState): NonNullable<SecretsInventory["shared"]> {
  const vaults = sharedVaultIds(store, universe).flatMap((vaultId) => store.vaults.get(vaultId) ?? []);
  return {
    providers: vaults.flatMap((vault) => vault.providers),
    credentials: vaults.flatMap((vault) => vault.credentials),
  };
}

/// Whether one of the universe's records still refers to the vault.
function vaultReferences(universe: UniverseState, vaultId: string): string[] {
  const references: string[] = [];
  for (const server of universe.mcpServers.values()) {
    const headers = Object.values(server.headers ?? {});
    if (server.credential?.vault === vaultId || headers.some((header) => header.type === "credential" && header.vault === vaultId)) {
      references.push(`MCP server ${server.serverId}`);
    }
  }
  for (const credential of universe.environmentCredentials) {
    if (credential.source.vault === vaultId) references.push(`environment ${credential.environmentId} variable ${credential.envName}`);
  }
  return references;
}

/// At most ten names, then how many more.
function named(names: readonly string[]): string {
  return names.length > 10 ? `${names.slice(0, 10).join(", ")} and ${names.length - 10} more` : names.join(", ");
}

type Refusal = { refused: string };

/// Applies a change to rules or choices and returns the universes whose list
/// changed, with `read` taken before a dry run is undone. The change is undone
/// and refused, naming the universes, when one would use more than the limit
/// of shared vaults or lose a vault one of its records still uses.
function changeVaults<T>(store: DemoStore, apply: () => () => void, dryRun: boolean, read: () => T): { changes: UniverseVaultChange[]; value: T } | Refusal {
  const states = [...store.universes.values()];
  const before = new Map(states.map((state) => [state, sharedVaultIds(store, state)]));
  const undo = apply();
  const changes: UniverseVaultChange[] = [];
  const over: string[] = [];
  const inUse: string[] = [];
  for (const state of states) {
    const prior = before.get(state)!;
    const after = sharedVaultIds(store, state);
    if (after.length > MAX_SHARED_UNIVERSE_VAULTS) over.push(state.universe.handle);
    for (const vaultId of prior.filter((id) => !after.includes(id))) {
      const references = vaultReferences(state, vaultId);
      const handle = store.vaults.get(vaultId)?.view.handle ?? vaultId;
      if (references.length) inUse.push(`${handle} in ${state.universe.handle} (${references.join(", ")})`);
    }
    if (prior.join() !== after.join()) {
      changes.push({ universeId: state.universe.id, handle: state.universe.handle, organizationId: state.universe.organizationId ?? "", before: prior, after });
    }
  }
  const refused = over.length
    ? `would give ${named(over)} more than ${MAX_SHARED_UNIVERSE_VAULTS} shared vaults; a universe uses at most ${MAX_SHARED_UNIVERSE_VAULTS}`
    : inUse.length ? `would take away vaults that are still used: ${named(inUse)}; change those first` : null;
  const value = read();
  if (refused || dryRun) undo();
  return refused ? { refused } : { changes, value };
}

/// A universe addressed by its Platform id, its runtime id or its handle.
function universeByReference(store: DemoStore, reference: string): UniverseState | undefined {
  return [...store.universes.values()].find((state) => state.universe.id === reference
    || state.universe.lightspeedUniverseId === reference || state.universe.handle === reference);
}

const firstIssue = (error: { issues: { message: string }[] }) => error.issues[0]?.message ?? "validation failed";
const CONFIGURE_DEPLOYMENT = { error: "deployment permission required: configureDeployment" };

/// The native operations that set where vaults apply and what a universe chose.
export function vaultRuleRoutes(store: DemoStore): Hono {
  const app = new Hono();

  app.get("/vault-rules", (c) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json(CONFIGURE_DEPLOYMENT, 403);
    return c.json({ rules: [...store.vaults.values()].flatMap((vault) => vault.rules.map((rule) => ruleView(store, vault.view.vaultId, rule))) });
  });

  app.get("/vaults/:vault/rules", (c) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json(CONFIGURE_DEPLOYMENT, 403);
    const vault = findVault(store, c.req.param("vault"));
    if (!vault) return notFound(c, `credential vault ${c.req.param("vault")} does not exist`);
    return c.json({ vaultId: vault.view.vaultId, rules: vault.rules.map((rule) => ruleView(store, vault.view.vaultId, rule)) });
  });

  app.put("/vaults/:vault/rules", async (c) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json(CONFIGURE_DEPLOYMENT, 403);
    const parsed = PLATFORM_OPERATIONS["platform/vaults/rules/put"].params.safeParse({ ...await readBody(c), vault: c.req.param("vault") });
    if (!parsed.success) return badRequest(c, firstIssue(parsed.error));
    const vault = findVault(store, parsed.data.vault);
    if (!vault) return notFound(c, `credential vault ${parsed.data.vault} does not exist`);
    const next: DemoVaultRule[] = [];
    for (const rule of parsed.data.rules) {
      let organizationId: string | null = null;
      if (rule.organization !== undefined) {
        const organization = store.organizations.get(rule.organization)
          ?? [...store.organizations.values()].find((entry) => entry.handle === rule.organization);
        if (!organization) return badRequest(c, `unknown organization ${rule.organization}`);
        organizationId = organization.id;
      }
      if (next.some((entry) => entry.scope === rule.scope && entry.organizationId === organizationId)) {
        return badRequest(c, "each scope and organization has at most one rule");
      }
      next.push({ scope: rule.scope, organizationId, mode: rule.mode, position: rule.position ?? 0 });
    }
    const result = changeVaults(store, () => {
      const rules = vault.rules;
      const choices = new Map([...store.universes.values()].map((state) => [state, state.vaultChoices]));
      vault.rules = next;
      // A choice of a vault no rule reaches the universe with any more is stale.
      for (const state of store.universes.values()) {
        state.vaultChoices = state.vaultChoices.filter((vaultId) => {
          const chosen = store.vaults.get(vaultId);
          return chosen !== undefined && reach(store, chosen, state) !== null;
        });
      }
      return () => {
        vault.rules = rules;
        for (const [state, chosen] of choices) state.vaultChoices = chosen;
      };
    }, parsed.data.dryRun === true, () => vault.rules.map((rule) => ruleView(store, vault.view.vaultId, rule)));
    if ("refused" in result) return conflict(c, result.refused);
    return c.json({ vaultId: vault.view.vaultId, rules: result.value, changes: result.changes });
  });

  app.get("/universes/:universe/vaults", (c) => {
    const state = universeByReference(store, c.req.param("universe"));
    if (!state) return notFound(c, "Universe not found");
    return c.json({ vaults: universeVaultEntries(store, state) });
  });

  app.put("/universes/:universe/vaults", async (c) => {
    const state = universeByReference(store, c.req.param("universe"));
    if (!state) return notFound(c, "Universe not found");
    if (!demoUniverseActions(store, state).has("administer")) return c.json({ error: "universe permission required: administer" }, 403);
    const parsed = PLATFORM_OPERATIONS["platform/universes/vaults/put"].params.safeParse({ ...await readBody(c), universe: c.req.param("universe") });
    if (!parsed.success) return badRequest(c, firstIssue(parsed.error));
    const next: string[] = [];
    for (const reference of parsed.data.vaults) {
      const vault = findVault(store, reference);
      if (!vault) return notFound(c, `credential vault ${reference} does not exist`);
      const how = reach(store, vault, state);
      if (!how) return badRequest(c, `${vault.view.handle} is not offered to ${state.universe.handle}`);
      if (how.mode === "required") return badRequest(c, `${vault.view.handle} is required for ${state.universe.handle} and always attached`);
      if (!next.includes(vault.view.vaultId)) next.push(vault.view.vaultId);
    }
    // A choice of a vault that is now required is kept, after the submitted
    // ones, so the universe still has it chosen if it is offered again.
    const kept = state.vaultChoices.filter((vaultId) => {
      const chosen = store.vaults.get(vaultId);
      return !next.includes(vaultId) && chosen !== undefined && reach(store, chosen, state)?.mode === "required";
    });
    const result = changeVaults(store, () => {
      const choices = state.vaultChoices;
      state.vaultChoices = [...next, ...kept];
      return () => { state.vaultChoices = choices; };
    }, parsed.data.dryRun === true, () => universeVaultEntries(store, state));
    if ("refused" in result) return conflict(c, result.refused);
    return c.json({ vaults: result.value, changes: result.changes });
  });

  return app;
}

export function universeVaultRoutes(store: DemoStore): Hono {
  const app = new Hono();

  app.get("/:id/vaults", (c) => {
    const universe = universeFor(store, c);
    if (!universe) return notFound(c);
    return c.json({ vaults: universeVaults(store, universe) });
  });

  return app;
}

export function vaultAdminRoutes(store: DemoStore): Hono {
  const app = new Hono();

  app.use("/admin/vaults/*", async (c, next) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json({ error: "deployment permission required: configureDeployment" }, 403);
    await next();
  });

  app.get("/admin/vaults", (c) => c.json([...store.vaults.values()].map((vault) => vaultView(store, vault))));

  app.post("/admin/vaults", async (c) => {
    const body = await readBody<{ handle?: unknown; displayName?: unknown }>(c);
    const handle = universeHandleSchema.safeParse(body.handle);
    if (!handle.success) return badRequest(c, "validation failed");
    if (findVault(store, handle.data)) return conflict(c, `a vault with the handle ${handle.data} already exists`);
    const now = Date.now();
    const vault: DemoVault = {
      view: { vaultId: crypto.randomUUID(), handle: handle.data, displayName: text(body.displayName) ?? null, universes: 0, createdAtMs: now, updatedAtMs: now },
      providers: [],
      credentials: [],
      rules: [],
    };
    store.vaults.set(vault.view.vaultId, vault);
    return c.json(vaultView(store, vault), 201);
  });

  app.get("/admin/vaults/:vault", (c) => {
    const vault = findVault(store, c.req.param("vault"));
    return vault ? c.json(vaultView(store, vault)) : notFound(c);
  });

  app.put("/admin/vaults/:vault", async (c) => {
    const vault = findVault(store, c.req.param("vault"));
    if (!vault) return notFound(c);
    const body = await readBody<{ handle?: unknown; displayName?: unknown }>(c);
    if (body.handle !== undefined) {
      const handle = universeHandleSchema.safeParse(body.handle);
      if (!handle.success) return badRequest(c, "validation failed");
      const taken = findVault(store, handle.data);
      if (taken && taken !== vault) return conflict(c, `credential vault handle ${handle.data} is taken`);
      vault.view.handle = handle.data;
    }
    if (text(body.displayName)) vault.view.displayName = text(body.displayName);
    vault.view.updatedAtMs = Date.now();
    return c.json(vaultView(store, vault));
  });

  // Deleting a vault removes its rules and detaches it everywhere, unless a
  // universe still uses something from it.
  app.delete("/admin/vaults/:vault", (c) => {
    const vault = findVault(store, c.req.param("vault"));
    if (!vault) return notFound(c);
    const result = changeVaults(store, () => {
      const rules = vault.rules;
      vault.rules = [];
      return () => { vault.rules = rules; };
    }, false, () => null);
    if ("refused" in result) return conflict(c, result.refused);
    store.vaults.delete(vault.view.vaultId);
    for (const state of store.universes.values()) state.vaultChoices = state.vaultChoices.filter((vaultId) => vaultId !== vault.view.vaultId);
    return c.json({ vaultId: vault.view.vaultId, deleted: true });
  });

  app.get("/admin/vaults/:vault/providers", (c) => {
    const vault = findVault(store, c.req.param("vault"));
    return vault ? c.json(vault.providers) : notFound(c);
  });

  app.put("/admin/vaults/:vault/providers/:providerId", async (c) => {
    const vault = findVault(store, c.req.param("vault"));
    if (!vault) return notFound(c);
    const providerId = c.req.param("providerId");
    const body = await readBody<{ secret?: unknown; endpoint?: unknown; displayName?: unknown; replace?: unknown; bindable?: unknown }>(c);
    const providerRowId = `model:${providerId}`;
    const existing = vault.providers.find((provider) => provider.providerRowId === providerRowId);
    if (existing && body.replace !== true) return conflict(c, `this vault already has a model provider ${providerId}`);
    const key = typeof body.secret === "string" && body.secret !== "";
    let endpoint: ModelEndpointConfig | undefined;
    if (body.endpoint && typeof body.endpoint === "object") {
      const raw = body.endpoint as { baseUrl?: unknown; apiKinds?: unknown; headers?: unknown };
      const headers = parseRequestHeaders(raw.headers, "model endpoint");
      if ("error" in headers) return badRequest(c, headers.error);
      if (!text(raw.baseUrl) || !Array.isArray(raw.apiKinds) || raw.apiKinds.length === 0) return badRequest(c, "validation failed");
      endpoint = { baseUrl: text(raw.baseUrl)!, apiKinds: raw.apiKinds as ModelEndpointConfig["apiKinds"], headers: headers.headers };
    }
    if (!key && !endpoint && !existing) return badRequest(c, "a model provider requires an API key or endpoint");
    const keyed = key || existing?.config.type === "modelApiKey";
    const now = Date.now();
    const provider: SecretProvider = {
      providerId,
      providerRowId,
      usableForModels: true,
      providerKind: keyed ? "modelApiKey" : "modelEndpoint",
      displayName: text(body.displayName) ?? null,
      config: keyed ? { type: "modelApiKey", ...(endpoint ? { endpoint } : {}) } : { type: "modelEndpoint", endpoint: endpoint! },
      hasSecret: key || (existing?.hasSecret ?? false),
      status: "active",
      vault: vault.view.vaultId,
      bindable: typeof body.bindable === "boolean" ? body.bindable : existing?.bindable ?? false,
      createdAtMs: existing?.createdAtMs ?? now,
      updatedAtMs: now,
    };
    if (existing) vault.providers.splice(vault.providers.indexOf(existing), 1, provider);
    else vault.providers.push(provider);
    return c.json(provider, existing ? 200 : 201);
  });

  app.delete("/admin/vaults/:vault/providers/:providerId", (c) => {
    const vault = findVault(store, c.req.param("vault"));
    const index = vault?.providers.findIndex((provider) => provider.providerRowId === c.req.param("providerId")) ?? -1;
    if (!vault || index < 0) return notFound(c);
    return c.json(vault.providers.splice(index, 1)[0]);
  });

  /// The demo's shared vaults hold no GitHub Apps: those are registered with the CLI.
  app.get("/admin/vaults/:vault/github", (c) => {
    const vault = findVault(store, c.req.param("vault"));
    return vault
      ? c.json({ apps: [], credentials: vault.credentials.filter((credential) => credential.providerKind === "gitHubApp") })
      : notFound(c);
  });

  app.get("/admin/vaults/:vault/credentials", (c) => {
    const vault = findVault(store, c.req.param("vault"));
    return vault ? c.json(vault.credentials) : notFound(c);
  });

  app.post("/admin/vaults/:vault/credentials", async (c) => {
    const vault = findVault(store, c.req.param("vault"));
    if (!vault) return notFound(c);
    const body = await readBody<{ credentialId?: unknown; displayName?: unknown; exposure?: unknown; audience?: unknown; secret?: unknown }>(c);
    if (typeof body.secret !== "string" || !body.secret) return badRequest(c, "a secret is required");
    const exposure = body.exposure === "retrievable" ? "retrievable" : "brokered";
    const audience = text(body.audience);
    if (exposure === "brokered" && !audience) return badRequest(c, "a credential kept inside Lightspeed needs the URL it may be sent to");
    const credentialId = text(body.credentialId) ?? store.nextId("cred");
    if (vault.credentials.some((credential) => credential.credentialId === credentialId)) return conflict(c, `credential ID "${credentialId}" already belongs to another access credential`);
    const now = Date.now();
    const credential: SecretCredential = {
      credentialId,
      providerId: "static",
      providerKind: "staticToken",
      displayName: text(body.displayName) ?? null,
      subjectHint: null,
      status: "active",
      exposure,
      createdBy: { kind: "actor", id: store.currentUser.id },
      scopes: [],
      audience: audience ?? null,
      hasSecret: true,
      hasRefreshToken: false,
      expiresAtMs: null,
      lastLeasedAtMs: null,
      leaseCount: 0,
      metadata: {},
      vault: vault.view.vaultId,
      createdAtMs: now,
      updatedAtMs: now,
    };
    vault.credentials.push(credential);
    return c.json(credential, 201);
  });

  app.post("/admin/vaults/:vault/credentials/:credentialId/replace", async (c) => {
    const credential = findVault(store, c.req.param("vault"))?.credentials.find((candidate) => candidate.credentialId === c.req.param("credentialId"));
    if (!credential) return notFound(c);
    const body = await readBody(c);
    if (typeof body.secret !== "string" || !body.secret) return badRequest(c, "a new secret is required");
    if (credential.status !== "active") return badRequest(c, "only active token credentials can have their secret replaced");
    credential.hasSecret = true;
    credential.updatedAtMs = Date.now();
    return c.json(credential);
  });

  app.delete("/admin/vaults/:vault/credentials/:credentialId", (c) => {
    const credential = findVault(store, c.req.param("vault"))?.credentials.find((candidate) => candidate.credentialId === c.req.param("credentialId"));
    if (!credential) return notFound(c);
    credential.status = "revoked";
    credential.updatedAtMs = Date.now();
    return c.json(credential);
  });

  return app;
}
