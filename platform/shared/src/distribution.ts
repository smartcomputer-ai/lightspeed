import type { DistributionMode, DistributionScope } from "./platform-api.js";

interface DistributionTarget {
  organizationId: string;
  personal: boolean;
}

/// The more specific a scope, the earlier its required vaults are looked
/// through, and the more a rule of that scope wins over one of another.
export const SCOPE_RANK: Readonly<Record<DistributionScope, number>> = { organization: 0, personalOrganizations: 1, deployment: 2 };

/// Whether a distribution rule reaches a universe.
export function ruleReaches(rule: { scope: DistributionScope; organizationId: string | null }, universe: DistributionTarget): boolean {
  if (rule.scope === "deployment") return true;
  if (rule.scope === "personalOrganizations") return universe.personal;
  return rule.organizationId === universe.organizationId;
}

interface DistributionRule {
  scope: DistributionScope;
  organizationId: string | null;
  mode: DistributionMode;
}

/// Resolve a single winning rule per resource. A choice never grants access
/// by itself. Keep the winning rule for provenance and resource-specific
/// behavior (vault ordering, template takeover, etc.).
export function resolveDistribution<T extends DistributionRule>(
  rules: readonly T[],
  universe: DistributionTarget,
  key: (rule: T) => string,
  choices: ReadonlySet<string>,
): Map<string, { rule: T; chosen: boolean; attached: boolean }> {
  const result = new Map<string, { rule: T; chosen: boolean; attached: boolean }>();
  for (const rule of rules) {
    if (!ruleReaches(rule, universe)) continue;
    const id = key(rule);
    const current = result.get(id)?.rule;
    if (current && (rule.mode !== current.mode
      ? current.mode === "required"
      : SCOPE_RANK[current.scope] <= SCOPE_RANK[rule.scope])) continue;
    const chosen = rule.mode === "offered" && choices.has(id);
    result.set(id, { rule, chosen, attached: chosen || rule.mode === "required" });
  }
  return result;
}
