import { useQuery, useQueryClient } from "@tanstack/react-query";
import { api, type SecretCredential, type SecretProvider, type SecretsInventory, type UniverseVault } from "@/api";
import { sharedVaultName, useUniverseVaults } from "@/lib/vaults";
import type { ModelProviderKind } from "./catalog";
import { modelProviderStatus, type ResourceStatusInfo } from "@/lib/resource-status";

/// One connected model provider as the list shows it, with its source record
/// so the details dialog can render kind-specific content.
export interface ConnectedModelProvider {
  kind: ModelProviderKind;
  id: string;
  title: string;
  subtitle: string;
  connection: string;
  status: ResourceStatusInfo;
  createdAtMs: number;
  updatedAtMs: number;
  provider: SecretProvider;
  /// The access credential behind an OAuth-configured provider.
  oauthCredential?: SecretCredential;
  /// Set when the provider comes from a shared vault: the universe uses it
  /// but cannot change it.
  shared?: { vaultId: string; vaultName: string };
}

/// Every model provider row in the universe inventory, including legacy and
/// OAuth-configured rows no add form creates, sorted by their displayed name.
export function connectedModelProviders(
  inventory: SecretsInventory | undefined,
): ConnectedModelProvider[] {
  const credentials = inventory?.credentials ?? [];
  return (inventory?.providers ?? [])
    .map((provider): ConnectedModelProvider => {
      const builtIn = provider.providerId === "openai" || provider.providerId === "anthropic";
      const config = provider.config;
      const oauthCredential = config.type === "modelOAuth"
        ? credentials.find((credential) => credential.credentialId === config.credentialId)
        : undefined;
      const common = {
        id: `model-provider:${provider.providerRowId}`,
        status: modelProviderStatus(provider, oauthCredential),
        connection: config.type === "modelOAuth" ? "OAuth" : config.type === "modelEndpoint" ? "No authentication" : "API key",
        createdAtMs: provider.createdAtMs,
        updatedAtMs: provider.updatedAtMs,
        provider,
        oauthCredential,
      };
      if (builtIn && config.type === "modelApiKey") {
        const kind = provider.providerId === "openai" ? "openAiApiKey" : "anthropicApiKey";
        const name = provider.providerId === "openai" ? "OpenAI" : "Anthropic";
        return { ...common, kind, title: provider.displayName || name, subtitle: provider.providerId };
      }
      return {
        ...common,
        kind: "openAiCompatible",
        title: provider.displayName ?? provider.providerId,
        subtitle: provider.providerId,
      };
    })
    .sort((a, b) => a.title.localeCompare(b.title) || a.id.localeCompare(b.id));
}

/// The shared vaults' model providers this universe uses, by the runtime's
/// lookup: the universe's own provider with an id wins, then the first
/// shared vault that has one. `shared` lists them in lookup order.
export function sharedModelProviders(
  inventory: SecretsInventory | undefined,
  vaults: readonly UniverseVault[] | undefined,
): ConnectedModelProvider[] {
  const taken = new Set((inventory?.providers ?? []).map((provider) => provider.providerRowId));
  const used: SecretProvider[] = [];
  for (const provider of inventory?.shared?.providers ?? []) {
    if (taken.has(provider.providerRowId)) continue;
    taken.add(provider.providerRowId);
    used.push(provider);
  }
  return connectedModelProviders({ providers: used, credentials: inventory?.shared?.credentials ?? [] }).map((entry) => ({
    ...entry,
    id: `shared:${entry.provider.vault ?? ""}:${entry.provider.providerRowId}`,
    shared: {
      vaultId: entry.provider.vault ?? "",
      vaultName: sharedVaultName(vaults, entry.provider.vault) ?? "a shared vault",
    },
  }));
}

export function providerEndpoint(provider: SecretProvider) {
  return provider.config.type === "githubApp" ? undefined : (provider.config.endpoint ?? undefined);
}

export function useModelProviders(universeId: string) {
  const secrets = useQuery({
    queryKey: ["secrets", universeId],
    queryFn: () => api<SecretsInventory>("GET", `/api/ui/universes/${universeId}/secrets`),
  });
  const hasShared = (secrets.data?.shared?.providers.length ?? 0) > 0;
  const vaults = useUniverseVaults(universeId, hasShared);
  return {
    connected: connectedModelProviders(secrets.data),
    /// Providers from shared vaults, read-only here.
    shared: sharedModelProviders(secrets.data, vaults.data),
    isLoading: secrets.isLoading,
    hasData: secrets.data !== undefined,
    error: secrets.error,
  };
}

export function useInvalidateModelProviders(universeId: string) {
  const queryClient = useQueryClient();
  return () =>
    Promise.all([
      queryClient.invalidateQueries({ queryKey: ["secrets", universeId] }),
      queryClient.invalidateQueries({ queryKey: ["models", universeId] }),
    ]);
}
