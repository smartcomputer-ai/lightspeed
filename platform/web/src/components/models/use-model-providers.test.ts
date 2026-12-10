import { expect, it } from "vitest";
import type { SecretCredential, SecretProvider } from "@/api";
import { connectedModelProviders } from "./use-model-providers";

function provider(providerId: string, config: SecretProvider["config"], extra: Partial<SecretProvider> = {}): SecretProvider {
  return {
    providerId, providerRowId: `model:${providerId}`, usableForModels: true,
    providerKind: config.type === "githubApp" ? "gitHubApp" : config.type,
    config, hasSecret: config.type === "modelApiKey", status: "active", createdAtMs: 1, updatedAtMs: 2, ...extra,
  };
}
function credential(credentialId: string, extra: Partial<SecretCredential> = {}): SecretCredential {
  return {
    credentialId, providerId: credentialId, providerKind: "staticToken", status: "active", exposure: "brokered", createdBy: { kind: "local" },
    hasSecret: true, hasRefreshToken: false, leaseCount: 0, createdAtMs: 1, updatedAtMs: 3, ...extra,
  };
}
const endpoint = { baseUrl: "https://llm.example/v1", apiKinds: ["openai:completions" as const] };

it("lists every model provider row, including legacy and OAuth rows no add form creates", () => {
  const rows = connectedModelProviders(
    {
      providers: [
        provider("openai", { type: "modelApiKey" }, { displayName: "Production" }),
        provider("anthropic", { type: "modelApiKey" }, { providerRowId: "anthropic", usableForModels: false }),
        provider("deepseek", { type: "modelApiKey", endpoint }),
        provider("ollama", { type: "modelEndpoint", endpoint }),
        provider("vendor", { type: "modelOAuth", credentialId: "vendor-login" }),
      ],
      credentials: [credential("vendor-login", { providerKind: "modelOAuth", status: "needsReauth" })],
    },
  );
  expect(rows.map((row) => [row.kind, row.title, row.connection, row.status.label])).toEqual([
    ["anthropicApiKey", "Anthropic", "API key", "Needs attention"],
    ["openAiCompatible", "deepseek", "API key", "Active"],
    ["openAiCompatible", "ollama", "No authentication", "Active"],
    ["openAiApiKey", "Production", "API key", "Active"],
    ["openAiCompatible", "vendor", "OAuth", "Needs sign-in"],
  ]);
  expect(rows.find((row) => row.title === "Production")).toMatchObject({ subtitle: "openai", createdAtMs: 1, updatedAtMs: 2 });
  expect(rows.find((row) => row.title === "vendor")).toMatchObject({ oauthCredential: { credentialId: "vendor-login" } });
});
