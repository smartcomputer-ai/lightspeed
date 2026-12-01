import { describe, expect, it } from "vitest";
import type { CredentialGrantOption, McpServer, SecretsInventory } from "@/api";
import {
  credentialNeedsValue,
  credentialUsers,
  credentialValueSuffix,
  mcpServerCredentialIds,
  referencedCredentialsNeedingValue,
} from "./credential-value";

function grant(grantId: string, overrides: Partial<CredentialGrantOption> = {}): CredentialGrantOption {
  return { grantId, providerId: "static", providerKind: "staticToken", status: "active", exposure: "brokered", hasAccessToken: false, ...overrides };
}

function server(serverId: string, overrides: Partial<McpServer> = {}): McpServer {
  return {
    serverId, serverUrl: "https://mcp.example/mcp", defaultServerLabel: serverId, execution: "runtime", exposure: "inject",
    approval: "never", allowPrivateNetwork: false, authPolicy: { type: "none" }, status: "active", revision: 1, createdAtMs: 1, updatedAtMs: 1,
    ...overrides,
  };
}

describe("credentials without a value", () => {
  it("are active token credentials whose value is absent", () => {
    expect(credentialNeedsValue(grant("tracker"))).toBe(true);
    expect(credentialValueSuffix(grant("tracker"))).toBe(" (no value yet)");
    expect(credentialNeedsValue(grant("set", { hasAccessToken: true }))).toBe(false);
    // A view that does not say is taken to have its value.
    expect(credentialNeedsValue(grant("unknown", { hasAccessToken: undefined }))).toBe(false);
    expect(credentialNeedsValue(grant("revoked", { status: "revoked" }))).toBe(false);
    expect(credentialNeedsValue(grant("oauth", { providerKind: "mcpOAuth" }))).toBe(false);
    expect(credentialValueSuffix(grant("set", { hasAccessToken: true }))).toBe("");
  });

  it("are picked out of what a resource references, once each", () => {
    const grants = [grant("tracker"), grant("crm", { hasAccessToken: true })];
    const ids = mcpServerCredentialIds(server("tracker", {
      credential: { type: "authGrant", grantId: "tracker" },
      headers: {
        "x-api-key": { type: "credential", grantId: "tracker" },
        "x-crm": { type: "credential", grantId: "crm" },
        "x-tenant": { type: "literal", value: "acme" },
      },
    }));
    expect(ids).toEqual(["tracker", "tracker", "crm"]);
    expect(referencedCredentialsNeedingValue([...ids, "missing", null], grants).map((candidate) => candidate.grantId)).toEqual(["tracker"]);
  });

  it("name the MCP servers and model providers that send them", () => {
    const secrets: SecretsInventory = {
      grants: [],
      providers: [{
        providerId: "gateway", credentialId: "model:gateway", usableForModels: true, providerKind: "modelEndpoint", displayName: "Gateway",
        config: { type: "modelEndpoint", endpoint: { baseUrl: "https://gateway.example/v1", apiKinds: ["openai:completions"], headers: { "x-key": { type: "credential", grantId: "tracker" } } } },
        hasCredential: true, status: "active", createdAtMs: 1, updatedAtMs: 1,
      }],
    };
    const servers = [
      server("crm", { displayName: "CRM", credential: { type: "authGrant", grantId: "tracker" } }),
      server("issues", { headers: { "x-api-key": { type: "credential", grantId: "tracker" } } }),
      server("other", { headers: { "x-api-key": { type: "credential", grantId: "other" } } }),
    ];
    expect(credentialUsers("tracker", servers, secrets)).toEqual(["MCP server CRM", "MCP server issues", "model provider Gateway"]);
    expect(credentialUsers("unused", servers, secrets)).toEqual([]);
  });
});
