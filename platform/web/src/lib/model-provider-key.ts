import type { ModelListResponse, SecretProvider, SecretsInventory } from "@/api";

/// A model provider of the API-key kind can be declared without its key
/// (configuration as code names it; a person sets the key later). Sessions
/// and model discovery that use it fail until the key is set. Disabled and
/// legacy rows say so on their own and are left out.
export function modelProviderNeedsKey(
  provider: Pick<SecretProvider, "config" | "hasCredential" | "status" | "usableForModels">,
): boolean {
  return provider.config.type === "modelApiKey"
    && !provider.hasCredential
    && provider.status !== "disabled"
    && provider.usableForModels;
}

export function modelProvidersNeedingKey(inventory: SecretsInventory | undefined): SecretProvider[] {
  return (inventory?.providers ?? []).filter(modelProviderNeedsKey);
}

/// Discovery without the models of providers that have no credential: such
/// a provider cannot serve them, so a model picker must not offer them. The
/// providers stay listed so readiness can say why.
export function usableModelDiscovery(response: ModelListResponse): ModelListResponse {
  const missing = new Set(
    (response.providers ?? []).filter((provider) => provider.credential === "missing").map((provider) => provider.providerId),
  );
  if (missing.size === 0 || !response.models) return response;
  return { ...response, models: response.models.filter((model) => !missing.has(model.providerId)) };
}
