import { expect, it } from "vitest";
import type { ModelListResponse, ModelOption, SecretProvider } from "@/api";
import { modelProviderNeedsKey, modelProvidersNeedingKey, usableModelDiscovery } from "./model-provider-key";

const provider: SecretProvider = {
  providerId: "gateway", credentialId: "model:gateway", usableForModels: true, providerKind: "modelApiKey",
  config: { type: "modelApiKey", endpoint: { baseUrl: "https://gateway.example/v1", apiKinds: ["openai:completions"] } },
  status: "active", hasCredential: false, createdAtMs: 1, updatedAtMs: 1,
};

it("asks for a key only for an active API-key provider without one", () => {
  expect(modelProviderNeedsKey(provider)).toBe(true);
  expect(modelProviderNeedsKey({ ...provider, hasCredential: true })).toBe(false);
  expect(modelProviderNeedsKey({ ...provider, status: "disabled" })).toBe(false);
  expect(modelProviderNeedsKey({ ...provider, usableForModels: false })).toBe(false);
  // An endpoint without authentication needs no key.
  expect(modelProviderNeedsKey({ ...provider, config: { type: "modelEndpoint", endpoint: { baseUrl: "http://localhost:11434/v1", apiKinds: ["openai:completions"] } } })).toBe(false);
  expect(modelProviderNeedsKey({ ...provider, config: { type: "modelOAuth", grantId: "login" } })).toBe(false);
});

it("lists the providers in an inventory that need a key", () => {
  const keyed = { ...provider, providerId: "openai", credentialId: "model:openai", hasCredential: true };
  expect(modelProvidersNeedingKey({ providers: [keyed, provider], grants: [] }).map((entry) => entry.providerId)).toEqual(["gateway"]);
  expect(modelProvidersNeedingKey(undefined)).toEqual([]);
});

function model(providerId: string, name: string): ModelOption {
  return { providerId, apiKind: "openai:completions", model: name, displayName: name, capabilities: {}, source: "provider", fetchedAtMs: 1 };
}

it("drops the models of a provider whose credential is missing and keeps the provider", () => {
  const response: ModelListResponse = {
    models: [model("openai", "gpt"), model("gateway", "stale")],
    providers: [
      { providerId: "openai", apiKinds: ["openai:completions"], credential: "configured", credentialSource: "universe" },
      { providerId: "gateway", apiKinds: ["openai:completions"], credential: "missing", credentialSource: "universe" },
    ],
  };
  const usable = usableModelDiscovery(response);
  expect(usable.models?.map((entry) => entry.model)).toEqual(["gpt"]);
  expect(usable.providers).toBe(response.providers);
  const configured = { ...response, providers: [response.providers![0]!] };
  expect(usableModelDiscovery(configured)).toBe(configured);
});
