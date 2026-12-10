/// The vaults a universe uses: its own, then shared vaults, which hold
/// credentials and model providers the universe may use but not change. A
/// Platform Admin requires a shared vault for universes or offers it to them;
/// a universe's admins choose and order the offered ones.
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api, type CredentialOption, type UniverseVault } from "@/api";
import { platformApi } from "@/lib/platform-api";

export function useUniverseVaults(universeId: string, enabled = true) {
  return useQuery({
    queryKey: ["universe-vaults", universeId],
    queryFn: async () => (await api<{ vaults: UniverseVault[] }>("GET", `/api/ui/universes/${universeId}/vaults`)).vaults,
    enabled,
  });
}

/// The shared vaults required for or offered to a universe, with what it chose.
export function useUniverseVaultChoices(universeId: string) {
  return useQuery({
    queryKey: ["universe-vault-choices", universeId],
    queryFn: async () => (await platformApi("platform/universes/vaults/read", { universe: universeId })).vaults,
  });
}

/// Replaces the offered vaults a universe chose, in lookup order.
export function usePutUniverseVaultChoices(universeId: string) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: (vaults: string[]) => platformApi("platform/universes/vaults/put", { universe: universeId, vaults }),
    onSuccess: (response) => {
      client.setQueryData(["universe-vault-choices", universeId], response.vaults);
      // What the universe can use changed with its vaults.
      for (const key of ["universe-vaults", "secrets", "credentials", "models"]) {
        void client.invalidateQueries({ queryKey: [key, universeId] });
      }
      void client.invalidateQueries({ queryKey: ["admin-vaults"] });
    },
  });
}

/// How a vault is named to people: its display name, else its handle.
export function vaultName(vault: { displayName?: string | null; handle?: string | null }): string {
  return vault.displayName?.trim() || vault.handle || "Shared vault";
}

/// The name of the shared vault with this id, or null for the universe's
/// own vault and while the list is loading. A shared vault missing from the
/// list is still named, plainly.
export function sharedVaultName(vaults: readonly UniverseVault[] | undefined, vaultId: string | null | undefined): string | null {
  if (!vaultId || !vaults) return null;
  const vault = vaults.find((candidate) => candidate.vaultId === vaultId);
  if (!vault) return "a shared vault";
  return vault.own ? null : vaultName(vault);
}

/// Appended to the label of a credential or provider from a shared vault.
export function sharedSuffix(name: string | null | undefined): string {
  return name ? ` · shared from ${name}` : "";
}

/// Picker options with the name of the shared vault each comes from.
export function withVaultNames<Option extends CredentialOption>(
  options: readonly Option[],
  vaults: readonly UniverseVault[] | undefined,
): Option[] {
  return options.map((option) => {
    const name = sharedVaultName(vaults, option.vault);
    return name ? { ...option, vaultName: name } : option;
  });
}
