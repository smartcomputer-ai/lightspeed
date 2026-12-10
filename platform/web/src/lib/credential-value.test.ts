import { describe, expect, it } from "vitest";
import type { CredentialOption, McpServer, SecretsInventory } from "@/api";
import {
  credentialNeedsValue,
  credentialUsers,
  credentialValueSuffix,
  mcpServerCredentialIds,
  referencedCredentialsNeedingValue,
} from "./credential-value";

function credential(credentialId: string, overrides: Partial<CredentialOption> = {}): CredentialOption {
  return { credentialId, providerId: "static", providerKind: "staticToken", status: "active", exposure: "brokered", hasSecret: false, ...overrides };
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
    expect(credentialNeedsValue(credential("tracker"))).toBe(true);
    expect(credentialValueSuffix(credential("tracker"))).toBe(" (no value yet)");
    expect(credentialNeedsValue(credential("set", { hasSecret: true }))).toBe(false);
    // A view that does not say is taken to have its value.
    expect(credentialNeedsValue(credential("unknown", { hasSecret: undefined }))).toBe(false);
    expect(credentialNeedsValue(credential("revoked", { status: "revoked" }))).toBe(false);
    expect(credentialNeedsValue(credential("oauth", { providerKind: "mcpOAuth" }))).toBe(false);
    expect(credentialValueSuffix(credential("set", { hasSecret: true }))).toBe("");
  });

  it("are picked out of what a resource references, once each", () => {
    const credentials = [credential("tracker"), credential("crm", { hasSecret: true })];
    const ids = mcpServerCredentialIds(server("tracker", {
      credential: { type: "credential", credentialId: "tracker" },
      headers: {
        "x-api-key": { type: "credential", credentialId: "tracker" },
        "x-crm": { type: "credential", credentialId: "crm" },
        "x-tenant": { type: "literal", value: "acme" },
      },
    }));
    expect(ids).toEqual(["tracker", "tracker", "crm"]);
    expect(referencedCredentialsNeedingValue([...ids, "missing", null], credentials).map((candidate) => candidate.credentialId)).toEqual(["tracker"]);
  });

  it("name the MCP servers and model providers that send them", () => {
    const secrets: SecretsInventory = {
      credentials: [],
      providers: [{
        providerId: "gateway", providerRowId: "model:gateway", usableForModels: true, providerKind: "modelEndpoint", displayName: "Gateway",
        config: { type: "modelEndpoint", endpoint: { baseUrl: "https://gateway.example/v1", apiKinds: ["openai:completions"], headers: { "x-key": { type: "credential", credentialId: "tracker" } } } },
        hasSecret: true, status: "active", createdAtMs: 1, updatedAtMs: 1,
      }],
    };
    const servers = [
      server("crm", { displayName: "CRM", credential: { type: "credential", credentialId: "tracker" } }),
      server("issues", { headers: { "x-api-key": { type: "credential", credentialId: "tracker" } } }),
      server("other", { headers: { "x-api-key": { type: "credential", credentialId: "other" } } }),
    ];
    expect(credentialUsers("tracker", servers, secrets)).toEqual(["MCP server CRM", "MCP server issues", "model provider Gateway"]);
    expect(credentialUsers("unused", servers, secrets)).toEqual([]);
  });
});
