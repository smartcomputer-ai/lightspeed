import { describe, expect, it } from "vitest";
import {
  isValidMcpUrl,
  mcpAuthPolicyInput,
  mcpAuthKind,
  mcpAuthenticationSummary,
  mcpCredentialCompatible,
  mcpServerCredentialError,
  mcpServerStatusForCredential,
} from "./McpServersPage";

describe("MCP server credential ownership", () => {
  it("accepts only credentials matching the server authentication policy", () => {
    expect(mcpCredentialCompatible("requiredBearer", "staticToken")).toBe(true);
    expect(mcpCredentialCompatible("optionalBearer", "mcpOAuth")).toBe(false);
    expect(mcpCredentialCompatible("requiredOAuth", "mcpOAuth")).toBe(true);
    expect(mcpCredentialCompatible("optionalOAuth", "staticToken")).toBe(false);
    expect(mcpCredentialCompatible("none", "staticToken")).toBe(false);
  });

  it("moves required-auth servers through needs-auth-config with their binding", () => {
    expect(mcpServerStatusForCredential("requiredBearer", "active", ""))
      .toBe("needsAuthConfig");
    expect(mcpServerStatusForCredential("requiredOAuth", "needsAuthConfig", "cred_1"))
      .toBe("active");
    expect(mcpServerStatusForCredential("none", "needsAuthConfig", ""))
      .toBe("active");
    expect(mcpServerStatusForCredential("requiredBearer", "disabled", "cred_1"))
      .toBe("disabled");
  });

  it("rejects credentials on public servers", () => {
    expect(mcpServerCredentialError("none", "cred_1")).toContain(
      "cannot have an access credential",
    );
    expect(mcpServerCredentialError("requiredBearer", "")).toBeNull();
  });

  it("builds OAuth policy metadata and defaults the resource to the server URL", () => {
    expect(mcpAuthPolicyInput({
      type: "requiredOAuth",
      serverUrl: "https://mcp.example.com/mcp",
      resource: "",
      scopes: "read, write, read",
      metadataUrl: " https://mcp.example.com/.well-known/oauth-protected-resource ",
      authorizationServer: "",
    })).toEqual({
      type: "requiredOAuth",
      resource: "https://mcp.example.com/mcp",
      scopes_default: ["read", "write"],
      protected_resource_metadata_url:
        "https://mcp.example.com/.well-known/oauth-protected-resource",
    });
  });

  it("reduces wire policies to the three choices people need", () => {
    expect(mcpAuthKind("none")).toBe("none");
    expect(mcpAuthKind("optionalBearer")).toBe("bearer");
    expect(mcpAuthKind("requiredOAuth")).toBe("oauth");
  });

  it("accepts only credential-free HTTP MCP URLs", () => {
    expect(isValidMcpUrl("https://mcp.example.com/mcp")).toBe(true);
    expect(isValidMcpUrl("http://127.0.0.1:9000/mcp")).toBe(true);
    expect(isValidMcpUrl("ftp://mcp.example.com/mcp")).toBe(false);
    expect(isValidMcpUrl("https://user:secret@mcp.example.com/mcp")).toBe(false);
    expect(isValidMcpUrl("https://mcp.example.com/mcp#tools")).toBe(false);
  });
});

