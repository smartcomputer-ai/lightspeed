import { useQuery, useQueryClient } from "@tanstack/react-query";
import { api, type SecretGrant, type SecretProvider, type SecretsInventory } from "@/api";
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
  oauthGrant?: SecretGrant;
}

/// Every model provider row in the universe inventory, including legacy and
/// OAuth-configured rows no add form creates, sorted by their displayed name.
export function connectedModelProviders(
  inventory: SecretsInventory | undefined,
): ConnectedModelProvider[] {
  const grants = inventory?.grants ?? [];
  return (inventory?.providers ?? [])
    .map((provider): ConnectedModelProvider => {
      const builtIn = provider.providerId === "openai" || provider.providerId === "anthropic";
      const config = provider.config;
      const oauthGrant = config.type === "modelOAuth"
        ? grants.find((grant) => grant.grantId === config.grantId)
        : undefined;
      const common = {
        id: `model-provider:${provider.credentialId}`,
        status: modelProviderStatus(provider, oauthGrant),
        connection: config.type === "modelOAuth" ? "OAuth" : config.type === "modelEndpoint" ? "No authentication" : "API key",
        createdAtMs: provider.createdAtMs,
        updatedAtMs: provider.updatedAtMs,
        provider,
        oauthGrant,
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

export function providerEndpoint(provider: SecretProvider) {
  return provider.config.type === "githubApp" ? undefined : (provider.config.endpoint ?? undefined);
}

export function useModelProviders(universeId: string) {
  const secrets = useQuery({
    queryKey: ["secrets", universeId],
    queryFn: () => api<SecretsInventory>("GET", `/api/ui/universes/${universeId}/secrets`),
  });
  return {
    connected: connectedModelProviders(secrets.data),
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
