/// Where each template reaches a universe and the links that follow from it.
/// A leaf module that imports only the store, so the vault routes can order
/// template vaults by link without importing the apply path.
import type { VaultRuleMode, VaultRuleScope } from "@lightspeed-ai/platform-shared";
import type { DemoStore, DemoTemplate, UniverseState } from "./store";

export function findTemplate(store: DemoStore, reference: string): DemoTemplate | undefined {
  return store.templates.get(reference) ?? [...store.templates.values()].find((template) => template.handle === reference);
}

/// Lower is more specific: it names the scope a template reaches a universe through.
const SPECIFICITY: Record<VaultRuleScope, number> = { organization: 0, personalOrganizations: 1, deployment: 2 };

/// How a template comes into a universe: required or offered, through which
/// scope, whether it takes over, and whether it is handed out as a starter
/// copy instead of installed. A starter never takes over.
export interface TemplateReach { mode: VaultRuleMode; scope: VaultRuleScope; takeOver: boolean; starter: boolean }

/// How a template reaches a universe, if any rule of it does: required beats
/// offered, and the most specific rule of the winning mode names the scope
/// and whether the template is a starter copy and, for a required template,
/// whether it takes over.
export function templateReach(store: DemoStore, template: DemoTemplate, state: UniverseState): TemplateReach | null {
  const organizationId = state.universe.organizationId ?? null;
  const personal = organizationId !== null && store.organizations.get(organizationId)?.personal === true;
  const reaching = template.rules.filter((rule) => rule.scope === "deployment"
    || (rule.scope === "organization" && rule.organizationId === organizationId)
    || (rule.scope === "personalOrganizations" && personal));
  if (reaching.length === 0) return null;
  const mode = reaching.some((rule) => rule.mode === "required") ? "required" : "offered";
  const winning = reaching.filter((rule) => rule.mode === mode).sort((left, right) => SPECIFICITY[left.scope] - SPECIFICITY[right.scope])[0]!;
  return { mode, scope: winning.scope, takeOver: mode === "required" && winning.takeOver && !winning.starter, starter: winning.starter };
}

/// Required first, by scope (organization, personal organizations,
/// deployment), then chosen ones, then by handle: the order applies run in.
const ORDER = (left: { template: DemoTemplate; reach: TemplateReach }, right: { template: DemoTemplate; reach: TemplateReach }) =>
  (left.reach.mode === right.reach.mode ? 0 : left.reach.mode === "required" ? -1 : 1)
  || (left.reach.mode === "required" ? SPECIFICITY[left.reach.scope] - SPECIFICITY[right.reach.scope] : 0)
  || left.template.handle.localeCompare(right.template.handle);

/// The templates a universe should be linked to, in link order: every
/// required one that reaches it, and the offered ones it chose, with whether
/// each takes over. An offered starter is linked while the universe keeps it
/// chosen; it never takes over.
export function desiredLinks(store: DemoStore, state: UniverseState): { template: DemoTemplate; reach: TemplateReach }[] {
  return [...store.templates.values()].flatMap((template) => {
    const reach = templateReach(store, template, state);
    if (!reach) return [];
    if (reach.mode === "required") return [{ template, reach }];
    const choice = state.templateChoices.get(template.id);
    return choice ? [{ template, reach: { ...reach, takeOver: choice.takeOver && !reach.starter } }] : [];
  }).sort(ORDER);
}

/// The templates installed in a universe, in link order: its links that are
/// not starter copies, whether pending, applied, incomplete or being
/// removed. These are the templates whose vaults the universe attaches.
export function installedTemplates(store: DemoStore, state: UniverseState): DemoTemplate[] {
  const order = desiredLinks(store, state).map((entry) => entry.template.id);
  // A link no rule wants any more (one being removed) comes last.
  const rank = (templateId: string) => {
    const index = order.indexOf(templateId);
    return index < 0 ? order.length : index;
  };
  return [...state.templateLinks.entries()]
    .filter(([, link]) => link.status !== "copied")
    .flatMap(([templateId]) => store.templates.get(templateId) ?? [])
    .sort((left, right) => rank(left.id) - rank(right.id) || left.handle.localeCompare(right.handle));
}
