/// Shared vaults as Platform Admins manage them under Admin → Vaults: what
/// each holds and where it applies. The server refuses everyone else.
import { useMutation, useQuery, useQueryClient, type QueryClient } from "@tanstack/react-query";
import type { UniverseVaultChange, VaultRuleInput, VaultRuleScope, VaultRuleView } from "@lightspeed-ai/platform-shared";
import { api, type Vault } from "@/api";
import { platformApi } from "@/lib/platform-api";

export const adminVaultsPath = "/admin/platform/vaults";
export const adminVaultPath = (handle: string) => `${adminVaultsPath}/${encodeURIComponent(handle)}`;

export function useAdminVaults(enabled = true) {
  return useQuery({
    queryKey: ["admin-vaults"],
    queryFn: () => api<Vault[]>("GET", "/api/ui/admin/vaults"),
    enabled,
  });
}

/// Every vault's rules, for the list of vaults.
export function useAllVaultRules() {
  return useQuery({
    queryKey: ["vault-rules"],
    queryFn: async () => (await platformApi("platform/vaults/rules/list", {})).rules,
  });
}

/// Where one vault applies. Addressed by id, which a rename leaves alone.
export function useVaultRules(vaultId: string) {
  return useQuery({
    queryKey: ["vault-rules", vaultId],
    queryFn: async () => (await platformApi("platform/vaults/rules/read", { vault: vaultId })).rules,
  });
}

/// Replaces every rule of a vault. A rule change can attach the vault to,
/// or detach it from, any universe, so every universe's view goes stale.
export function usePutVaultRules(vaultId: string) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: (rules: VaultRuleInput[]) => platformApi("platform/vaults/rules/put", { vault: vaultId, rules }),
    onSuccess: (response) => {
      client.setQueryData(["vault-rules", vaultId], response.rules);
      void invalidateVaultReach(client);
    },
  });
}

/// Marks stale every view that depends on where shared vaults apply: the
/// vault listings, the list of every rule, and each universe's vaults with
/// what they provide. Called after a rule change and after a vault is
/// deleted, since both can attach or detach vaults in any universe.
/// `refetchType: "none"` only marks them, for a caller whose page still
/// shows a vault that no longer exists.
export function invalidateVaultReach(client: QueryClient, refetchType: "active" | "none" = "active"): Promise<void> {
  return Promise.all([
    client.invalidateQueries({ queryKey: ["vault-rules"], exact: true, refetchType }),
    ...["admin-vaults", "admin-vault", "universe-vault-choices", "universe-vaults", "secrets", "credentials", "models"]
      .map((key) => client.invalidateQueries({ queryKey: [key], refetchType })),
  ]).then(() => undefined);
}

/// The rule as it is written back: the organization by id, only for its scope.
export function vaultRuleInput(rule: VaultRuleView): VaultRuleInput {
  return {
    scope: rule.scope,
    ...(rule.scope === "organization" && rule.organizationId ? { organization: rule.organizationId } : {}),
    mode: rule.mode,
    position: rule.position,
  };
}

/// Rules in a stable reading order: broadest scope first.
const SCOPE_ORDER: Record<VaultRuleScope, number> = { deployment: 0, organization: 1, personalOrganizations: 2 };
export function sortVaultRules<Rule extends Pick<VaultRuleView, "scope" | "organizationHandle" | "organizationId">>(rules: readonly Rule[]): Rule[] {
  return rules.slice().sort((left, right) => SCOPE_ORDER[left.scope] - SCOPE_ORDER[right.scope]
    || (left.organizationHandle ?? left.organizationId ?? "").localeCompare(right.organizationHandle ?? right.organizationId ?? ""));
}

/// What a saved rule change did, in one sentence.
export function vaultChangesSummary(vaultId: string, changes: readonly UniverseVaultChange[]): string {
  if (changes.length === 0) return "No universe changed.";
  const attached = changes.filter((change) => change.after.includes(vaultId) && !change.before.includes(vaultId)).length;
  const detached = changes.filter((change) => change.before.includes(vaultId) && !change.after.includes(vaultId)).length;
  const reordered = changes.length - attached - detached;
  const universes = (count: number) => (count === 1 ? "1 universe" : `${count} universes`);
  const parts = [
    `Attached to ${universes(attached)}, detached from ${universes(detached)}.`,
    ...(reordered > 0 ? [`Reordered in ${universes(reordered)}.`] : []),
  ];
  return parts.join(" ");
}

/// A vault's handle as it must be written: lowercase letters, digits and
/// hyphens, like a universe's.
export { universeHandleSchema as vaultHandleSchema, UNIVERSE_HANDLE_MAX_LENGTH as VAULT_HANDLE_MAX_LENGTH } from "@lightspeed-ai/platform-shared";
