/// The native template operations: Platform Admins store templates and their
/// rules; a universe's Owners install the offered ones, or add them as starter
/// copies. The demo applies every change at once, and an uninstall removes
/// at once, where the Platform leaves both to its background loop.
import { Hono } from "hono";
import { PLATFORM_OPERATIONS, type TemplatePlan } from "@lightspeed-ai/platform-shared";
import { demoDeploymentAllows, demoUniverseActions } from "../access";
import type { DemoStore, DemoTemplate, DemoTemplateRule, UniverseState } from "../store";
import {
  desiredLinks,
  endLink,
  findTemplate,
  linkChange,
  markPending,
  ownedResources,
  planFor,
  syncLinks,
  templateHash,
  templateLinks,
  templateReach,
  templateSummary,
  templateView,
  universeTemplateEntries,
} from "../templates";
import { badRequest, notFound, readBody } from "./common";
import { sharedVaultIds } from "./vaults";

const firstIssue = (error: { issues: { message: string }[] }) => error.issues[0]?.message ?? "validation failed";
const CONFIGURE_DEPLOYMENT = { error: "deployment permission required: configureDeployment" };

function universeByReference(store: DemoStore, reference: string): UniverseState | undefined {
  return [...store.universes.values()].find((state) => state.universe.id === reference
    || state.universe.lightspeedUniverseId === reference || state.universe.handle === reference);
}

/// The links a change adds, keeps, copies, uninstalls or unlinks in each
/// universe, comparing its links with how the template reaches it after the
/// change. `attached` holds each universe's vault list before it; `entries`
/// only for a dry run.
function compare(store: DemoStore, template: DemoTemplate, attached: Map<UniverseState, string[]>, dryRun: boolean, onlyChanged: boolean, unlink: boolean): TemplatePlan[] {
  return [...store.universes.values()].flatMap((state) => {
    const desired = desiredLinks(store, state).find((entry) => entry.template.id === template.id);
    const change = linkChange(state, template, desired?.reach, unlink);
    if (!change || (onlyChanged && !change.changed)) return [];
    const plan = planFor(store, state, template, change.link, desired?.reach.takeOver ?? false, attached.get(state));
    return [dryRun ? plan : { ...plan, entries: [] }];
  });
}

export function templateRoutes(store: DemoStore): Hono {
  const app = new Hono();

  app.get("/templates", (c) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json(CONFIGURE_DEPLOYMENT, 403);
    const tag = c.req.query("tag");
    const templates = [...store.templates.values()].filter((template) => !tag || (template.content.tags ?? []).includes(tag));
    return c.json({ templates: templates.map((template) => templateSummary(store, template)) });
  });

  app.get("/templates/:template", (c) => {
    const template = findTemplate(store, c.req.param("template"));
    if (!template) return notFound(c, `template ${c.req.param("template")} does not exist`);
    const admin = demoDeploymentAllows(store, "configureDeployment");
    // Members of a universe the template is linked or offered to may read it.
    if (!admin && !universeTemplateEntriesReach(store, template)) return notFound(c, `template ${c.req.param("template")} does not exist`);
    return c.json({ template: templateView(store, template), links: admin ? templateLinks(store, template) : [] });
  });

  app.put("/templates/:template", async (c) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json(CONFIGURE_DEPLOYMENT, 403);
    const parsed = PLATFORM_OPERATIONS["platform/templates/put"].params.safeParse({ ...await readBody(c), template: c.req.param("template") });
    if (!parsed.success) return badRequest(c, firstIssue(parsed.error));
    const { content, rules, dryRun = false, unlink = false } = parsed.data;
    const existing = findTemplate(store, parsed.data.template);
    if (!existing && !content) return badRequest(c, "a new template needs its content");
    let nextRules: DemoTemplateRule[] | undefined;
    if (rules) {
      nextRules = [];
      for (const rule of rules) {
        let organizationId: string | null = null;
        if (rule.organization !== undefined) {
          const organization = store.organizations.get(rule.organization) ?? [...store.organizations.values()].find((entry) => entry.handle === rule.organization);
          if (!organization) return badRequest(c, `unknown organization ${rule.organization}`);
          organizationId = organization.id;
        }
        if (nextRules.some((entry) => entry.scope === rule.scope && entry.organizationId === organizationId)) return badRequest(c, "each scope and organization has at most one rule");
        nextRules.push({ scope: rule.scope, organizationId, mode: rule.mode, takeOver: rule.takeOver ?? false, starter: rule.starter ?? false });
      }
    }
    const attached = new Map([...store.universes.values()].map((state) => [state, sharedVaultIds(store, state)]));
    const now = new Date().toISOString();
    const template: DemoTemplate = existing
      ? { ...existing, ...(content ? { content, contentHash: templateHash(content) } : {}), ...(nextRules ? { rules: nextRules } : {}), updatedBy: store.currentUser.email, updatedAt: now }
      : { id: crypto.randomUUID(), handle: parsed.data.template, content: content!, contentHash: templateHash(content!), rules: nextRules ?? [], updatedBy: store.currentUser.email, updatedAt: now };
    // A dry run looks at the change in place, then puts the old one back.
    store.templates.set(template.id, template);
    const changes = compare(store, template, attached, dryRun, !dryRun, unlink);
    if (dryRun) {
      if (existing) store.templates.set(existing.id, existing);
      else store.templates.delete(template.id);
      return c.json({ template: existing ? templateView(store, existing) : null, created: !existing, changes, truncated: false, universeCount: changes.length });
    }
    // A choice of a template no longer offered ends with its link, which is
    // uninstalled unless the change unlinks.
    for (const state of store.universes.values()) {
      for (const templateId of [...state.templateChoices.keys()]) {
        const chosen = store.templates.get(templateId);
        if (!chosen || !templateReach(store, chosen, state)) state.templateChoices.delete(templateId);
      }
      syncLinks(store, state, { unlink: unlink ? new Set([template.id]) : false });
    }
    return c.json({ template: templateView(store, template), created: !existing, changes, truncated: false, universeCount: changes.length }, existing ? 200 : 201);
  });

  app.delete("/templates/:template", async (c) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json(CONFIGURE_DEPLOYMENT, 403);
    const parsed = PLATFORM_OPERATIONS["platform/templates/delete"].params.safeParse({ ...await readBody(c), template: c.req.param("template") });
    if (!parsed.success) return badRequest(c, firstIssue(parsed.error));
    const template = findTemplate(store, parsed.data.template);
    if (!template) return notFound(c, `template ${parsed.data.template} does not exist`);
    const unlink = parsed.data.unlink === true;
    const changes = [...store.universes.values()].flatMap((state) => {
      const change = linkChange(state, template, undefined, unlink);
      return change ? [planFor(store, state, template, change.link, false)] : [];
    });
    if (parsed.data.dryRun) return c.json({ changes });
    // Each link ends while the template is still there to read its vaults.
    for (const state of store.universes.values()) {
      state.templateChoices.delete(template.id);
      endLink(store, state, template.id, unlink);
    }
    store.templates.delete(template.id);
    return c.json({ changes });
  });

  app.post("/templates/:template/apply", (c) => {
    if (!demoDeploymentAllows(store, "configureDeployment")) return c.json(CONFIGURE_DEPLOYMENT, 403);
    const template = findTemplate(store, c.req.param("template"));
    if (!template) return notFound(c, `template ${c.req.param("template")} does not exist`);
    const links = markPending(store, template.id);
    for (const state of store.universes.values()) syncLinks(store, state, { only: template.id });
    return c.json({ links });
  });

  app.get("/universes/:universe/templates", (c) => {
    const state = universeByReference(store, c.req.param("universe"));
    if (!state || !demoUniverseActions(store, state).has("read")) return notFound(c, "Universe not found");
    return c.json({ templates: universeTemplateEntries(store, state), resources: ownedResources(store, state) });
  });

  // The demo's universes have no stored document: they are never applied
  // with `config apply`, so the settings page lists no document row.
  app.get("/universes/:universe/document", (c) => {
    const state = universeByReference(store, c.req.param("universe"));
    if (!state || !demoUniverseActions(store, state).has("read")) return notFound(c, "Universe not found");
    return c.json({ document: null, link: null });
  });

  app.put("/universes/:universe/templates", async (c) => {
    const state = universeByReference(store, c.req.param("universe"));
    if (!state) return notFound(c, "Universe not found");
    if (!demoUniverseActions(store, state).has("administer")) return c.json({ error: "universe permission required: administer" }, 403);
    const parsed = PLATFORM_OPERATIONS["platform/universes/templates/put"].params.safeParse({ ...await readBody(c), universe: c.req.param("universe") });
    if (!parsed.success) return badRequest(c, firstIssue(parsed.error));
    const next = new Map<string, { takeOver: boolean }>();
    for (const choice of parsed.data.templates) {
      const template = findTemplate(store, choice.template);
      if (!template) return notFound(c, `template ${choice.template} does not exist`);
      if (!offered(store, template, state)) {
        return badRequest(c, desiredLinks(store, state).some((entry) => entry.template.id === template.id)
          ? `${template.handle} is required for ${state.universe.handle} and always installed`
          : `${template.handle} is not offered to ${state.universe.handle}`);
      }
      next.set(template.id, { takeOver: choice.takeOver ?? false });
    }
    // A template to unlink is one the universe chose and now leaves out.
    const unlink = new Set<string>();
    for (const reference of parsed.data.unlink ?? []) {
      const template = findTemplate(store, reference);
      if (!template || !state.templateChoices.has(template.id)) return badRequest(c, `${reference} is not chosen by ${state.universe.handle}`);
      if (next.has(template.id)) return badRequest(c, `${reference} is both kept and unlinked`);
      unlink.add(template.id);
    }
    const attached = sharedVaultIds(store, state);
    const previous = state.templateChoices;
    state.templateChoices = next;
    const dryRun = parsed.data.dryRun === true;
    const changes = [...store.templates.values()].flatMap((template) => {
      const desired = desiredLinks(store, state).find((entry) => entry.template.id === template.id);
      const takeOverChanged = desired && previous.get(template.id)?.takeOver !== next.get(template.id)?.takeOver && next.has(template.id) && previous.has(template.id);
      const change = linkChange(state, template, desired?.reach, unlink.has(template.id));
      if (!change || (!change.changed && !takeOverChanged)) return [];
      const plan = planFor(store, state, template, change.link, desired?.reach.takeOver ?? false, attached);
      return [dryRun ? plan : { ...plan, entries: [] }];
    });
    if (dryRun) {
      state.templateChoices = previous;
      return c.json({ templates: universeTemplateEntries(store, state), changes });
    }
    // A changed takeover applies the link again under the new choice.
    for (const [templateId, choice] of next) {
      if (previous.has(templateId) && previous.get(templateId)!.takeOver !== choice.takeOver) markPending(store, templateId, [state]);
    }
    syncLinks(store, state, { unlink });
    return c.json({ templates: universeTemplateEntries(store, state), changes });
  });

  app.post("/universes/:universe/templates/apply", async (c) => {
    const state = universeByReference(store, c.req.param("universe"));
    if (!state) return notFound(c, "Universe not found");
    if (!demoUniverseActions(store, state).has("administer")) return c.json({ error: "universe permission required: administer" }, 403);
    const parsed = PLATFORM_OPERATIONS["platform/universes/templates/apply"].params.safeParse({ ...await readBody(c), universe: c.req.param("universe") });
    if (!parsed.success) return badRequest(c, firstIssue(parsed.error));
    const only = parsed.data.template ? findTemplate(store, parsed.data.template) : undefined;
    if (parsed.data.template && (!only || !state.templateLinks.has(only.id))) return notFound(c, `template ${parsed.data.template} is not installed in ${state.universe.handle}`);
    // An Owner's apply also copies a starter again, creating what is missing.
    for (const templateId of state.templateLinks.keys()) if (!only || only.id === templateId) markPending(store, templateId, [state], true);
    syncLinks(store, state, { only: only?.id });
    return c.json({ templates: universeTemplateEntries(store, state) });
  });

  return app;
}

/// Whether a rule offers the template to the universe and none requires it.
function offered(store: DemoStore, template: DemoTemplate, state: UniverseState): boolean {
  return universeTemplateEntries(store, state).some((entry) => entry.templateId === template.id && entry.mode === "offered");
}

/// Whether any universe the demo user is a member of has the template linked or offered.
function universeTemplateEntriesReach(store: DemoStore, template: DemoTemplate): boolean {
  return [...store.universes.values()].some((state) => demoUniverseActions(store, state).has("read")
    && universeTemplateEntries(store, state).some((entry) => entry.templateId === template.id));
}
