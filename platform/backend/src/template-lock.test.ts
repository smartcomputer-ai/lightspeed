import { describe, expect, it } from "vitest";
import type { CredentialView, McpServerView } from "@lightspeed-ai/sdk";
import { credentialValueOnly, editAttachmentsOf, lockMessage, lockTarget, managedAttachmentMessage, signInOnly, workspaceOwnedMessage } from "./template-lock.js";
import { mcpServerInputWithOAuthCredential } from "./mcp-oauth.js";
import { credentialReplaceParams } from "./routes/gateway.js";

describe("lock targets", () => {
  it("names the managed resource each covered write addresses", () => {
    expect(lockTarget("mcp/servers/put", { server: { serverId: "warehouse" } })).toEqual({ kind: "mcpServer", resourceId: "warehouse", allows: "signIn" });
    expect(lockTarget("mcp/servers/delete", { serverId: "warehouse" })).toEqual({ kind: "mcpServer", resourceId: "warehouse", allows: "nothing" });
    expect(lockTarget("profiles/put", { profile: { profileId: "analyst" } })).toEqual({ kind: "profile", resourceId: "analyst", allows: "nothing" });
    expect(lockTarget("profiles/create", { profile: { profileId: "analyst" } })).toEqual({ kind: "profile", resourceId: "analyst", allows: "nothing" });
    expect(lockTarget("profiles/delete", { profileId: "analyst" })).toEqual({ kind: "profile", resourceId: "analyst", allows: "nothing" });
    expect(lockTarget("models/defaults/put", { slot: "agentRun", model: null })).toEqual({ kind: "modelDefault", resourceId: "agentRun", allows: "nothing" });
    expect(lockTarget("credentials/create", { vault: "u", credentialId: "token", secret: "s" })).toEqual({ kind: "credential", resourceId: "token", allows: "nothing" });
    expect(lockTarget("credentials/revoke", { vault: "u", credentialId: "token" })).toEqual({ kind: "credential", resourceId: "token", allows: "nothing" });
    expect(lockTarget("credentials/put", { vault: "u", credentialId: "token" })).toEqual({ kind: "credential", resourceId: "token", allows: "value" });
    expect(lockTarget("vfs/workspaces/update", { workspaceId: "docs", snapshotRef: "s" })).toEqual({ kind: "workspace", workspaceId: "docs", allows: "update" });
    expect(lockTarget("vfs/workspaces/delete", { workspaceId: "docs" })).toEqual({ kind: "workspace", workspaceId: "docs", allows: "nothing" });
  });

  it("leaves reads, using a resource, and writes without an id alone", () => {
    for (const [method, params] of [
      ["mcp/servers/read", { serverId: "warehouse" }],
      ["mcp/servers/tools/discover", { serverId: "warehouse" }],
      ["environments/credentials/bind", { credentialId: "token" }],
      ["vfs/workspaces/create", { workspaceId: "docs" }],
      ["vfs/snapshots/commit", { manifest: {} }],
      ["profiles/create", { profile: { displayName: "No id" } }],
      // The runtime mints the id of a credential created without one.
      ["credentials/create", { vault: "u", secret: "s" }],
      // A dry run writes nothing.
      ["credentials/put", { vault: "u", credentialId: "token", dryRun: true }],
      ["mcp/servers/put", { server: null }],
    ] as const) expect(lockTarget(method, params as Record<string, unknown>), method).toBeNull();
  });

  it("finds the workspaces a profile or session configuration attaches with edit", () => {
    const config = { features: { vfs: { workspaces: [{ workspaceId: "skills", access: "edit", path: "/skills" }, { workspaceId: "notes", access: "read", path: "/notes" }] } } };
    expect(editAttachmentsOf("profiles/put", { profile: { profileId: "analyst", config } })).toEqual(["skills"]);
    expect(editAttachmentsOf("profiles/create", { profile: { config } })).toEqual(["skills"]);
    expect(editAttachmentsOf("session/config/put", { sessionId: "s", config })).toEqual(["skills"]);
    const inline = { features: { vfs: { workspaces: [{ workspaceId: "docs", access: "edit", path: "/docs" }] } } };
    expect(editAttachmentsOf("session/start", { config, profile: { kind: "inline", profile: { config: inline } } })).toEqual(["skills", "docs"]);
    // A named profile was checked when it was written; a run attaches nothing.
    expect(editAttachmentsOf("session/start", { profile: { kind: "named", profileId: "analyst" } })).toEqual([]);
    expect(editAttachmentsOf("session/runs/start", { config })).toEqual([]);
  });
});

const live: McpServerView = {
  serverId: "tracker", displayName: "Tracker", serverUrl: "https://mcp.example/mcp", defaultServerLabel: "tracker",
  description: null, allowedTools: ["search"], execution: "runtime", exposure: "inject", approval: "never",
  allowPrivateNetwork: false, headers: { "x-team": { type: "literal", value: "core" } },
  authPolicy: { type: "requiredOAuth", resource: "https://mcp.example/mcp" },
  credential: { type: "credential", credentialId: "cred_old" },
  status: "needsAuthConfig", revision: 3, createdAtMs: 1, updatedAtMs: 2,
};

describe("MCP sign-in on a managed server", () => {
  it("admits exactly what a sign-in writes", () => {
    expect(signInOnly(mcpServerInputWithOAuthCredential(live, "cred_new"), live)).toBe(true);
    // Signing in again on an active server, and an absent field the live server holds as null.
    const { description: _description, ...input } = mcpServerInputWithOAuthCredential({ ...live, status: "active" }, "cred_newer");
    expect(signInOnly(input, { ...live, status: "active" })).toBe(true);
  });

  it("refuses any other change, and disabling the server", () => {
    const signedIn = mcpServerInputWithOAuthCredential(live, "cred_new");
    expect(signInOnly({ ...signedIn, serverUrl: "https://elsewhere.example/mcp" }, live)).toBe(false);
    expect(signInOnly({ ...signedIn, headers: {} }, live)).toBe(false);
    expect(signInOnly({ ...signedIn, allowedTools: null }, live)).toBe(false);
    expect(signInOnly({ ...signedIn, status: "disabled" }, live)).toBe(false);
    expect(signInOnly({ ...signedIn, status: "disabled" }, { ...live, status: "disabled" })).toBe(true);
    expect(signInOnly(signedIn, undefined)).toBe(false);
  });

  it("refuses re-enabling a server, and a credential change a sign-in does not make", () => {
    const disabled = { ...live, status: "disabled" as const };
    // A sign-in keeps a disabled server disabled; re-enabling it is not a sign-in.
    expect(signInOnly(mcpServerInputWithOAuthCredential(disabled, "cred_new"), disabled)).toBe(true);
    expect(signInOnly({ ...mcpServerInputWithOAuthCredential(disabled, "cred_new"), status: "active" }, disabled)).toBe(false);
    expect(signInOnly({ ...mcpServerInputWithOAuthCredential(live, "cred_new"), status: "unverified" }, live)).toBe(false);
    // An OAuth sign-in binds a credential; clearing it is not one.
    expect(signInOnly({ ...mcpServerInputWithOAuthCredential(live, "cred_new"), credential: null }, live)).toBe(false);
    // A server without an OAuth policy keeps the credential the template chose.
    const bearer: McpServerView = { ...live, authPolicy: { type: "requiredBearer" }, status: "active" };
    const { revision: _revision, createdAtMs: _created, updatedAtMs: _updated, ...unchanged } = bearer;
    expect(signInOnly(unchanged, bearer)).toBe(true);
    expect(signInOnly({ ...unchanged, credential: { type: "credential", credentialId: "cred_old", vault: null } }, bearer)).toBe(true);
    expect(signInOnly({ ...unchanged, credential: { type: "credential", credentialId: "mine" } }, bearer)).toBe(false);
    expect(signInOnly({ ...unchanged, credential: null }, { ...bearer, authPolicy: { type: "optionalBearer" } })).toBe(false);
    expect(signInOnly({ ...unchanged, status: "disabled" }, { ...bearer, status: "disabled" })).toBe(true);
    expect(signInOnly({ ...unchanged, status: "active" }, { ...bearer, status: "disabled" })).toBe(false);
  });
});

const credential: CredentialView = {
  credentialId: "tracker-token", vault: "universe", providerId: "static", providerKind: "staticToken", exposure: "brokered",
  displayName: "Tracker", audience: "https://tracker.example.com", scopes: [], metadata: {}, status: "active",
  hasSecret: false, hasRefreshToken: false, leaseCount: 0, createdAtMs: 1, updatedAtMs: 1, createdBy: { kind: "token", name: "platform" },
};

describe("setting a managed credential's value", () => {
  it("admits a put that carries the live settings, as the web app's replace does", () => {
    expect(credentialValueOnly({ ...credentialReplaceParams(credential, { secret: "new" }), vault: "universe" }, credential)).toBe(true);
    // An absent provider and exposure are the runtime's defaults.
    expect(credentialValueOnly({ vault: "universe", credentialId: "tracker-token", secret: "new", displayName: "Tracker", audience: "https://tracker.example.com" }, credential)).toBe(true);
  });

  it("leaves the expiry to the secret a put sets", () => {
    const expiring = { ...credential, expiresAtMs: 1_000 };
    // A replace without an expiry, as the web app and the CLI send it, on a credential the template gives one.
    expect(credentialValueOnly({ ...credentialReplaceParams(expiring, { secret: "new" }), vault: "universe" }, expiring)).toBe(true);
    // A new secret with its own expiry.
    expect(credentialValueOnly({ ...credentialReplaceParams(credential, { secret: "new", expiresAtMs: 2_000 }), vault: "universe" }, credential)).toBe(true);
    expect(credentialValueOnly({ ...credentialReplaceParams(expiring, { secret: "new", expiresAtMs: 2_000 }), vault: "universe" }, expiring)).toBe(true);
    // Without a secret, the put changes the expiry of the secret the credential holds.
    const { secret: _secret, ...settingsOnly } = credentialReplaceParams(credential, { secret: "new" });
    expect(credentialValueOnly({ ...settingsOnly, vault: "universe" }, credential)).toBe(true);
    expect(credentialValueOnly({ ...settingsOnly, vault: "universe", expiresAtMs: 2_000 }, credential)).toBe(false);
    expect(credentialValueOnly({ ...settingsOnly, vault: "universe" }, expiring)).toBe(false);
  });

  it("refuses a change to anything the template controls", () => {
    const value = { vault: "universe", credentialId: "tracker-token", secret: "new", displayName: "Tracker", audience: "https://tracker.example.com" };
    expect(credentialValueOnly({ ...value, displayName: "Renamed" }, credential)).toBe(false);
    expect(credentialValueOnly({ ...value, scopes: ["write"] }, credential)).toBe(false);
    expect(credentialValueOnly({ ...value, audience: undefined }, credential)).toBe(false);
    expect(credentialValueOnly({ ...value, providerId: "other" }, credential)).toBe(false);
    expect(credentialValueOnly({ ...value, exposure: "retrievable" }, credential)).toBe(false);
    expect(credentialValueOnly(value, { ...credential, exposure: "retrievable" })).toBe(false);
    expect(credentialValueOnly(value, undefined)).toBe(false);
  });
});

describe("refusal messages", () => {
  const tools = { handle: "tools", owner: "template" as const };
  const document = { handle: "the universe document", owner: "document" as const };
  it("name the resource and the template", () => {
    expect(lockMessage("mcpServer", "warehouse", tools)).toBe("MCP server warehouse is managed by the template tools; change it in the template.");
    expect(lockMessage("modelDefault", "agentRun", tools)).toBe("Model default agentRun is managed by the template tools; change it in the template.");
    expect(lockMessage("workspace", "docs", tools)).toBe("Workspace docs is managed by the template tools; change it in the template.");
    expect(workspaceOwnedMessage("docs", tools)).toBe("Workspace docs belongs to the template tools; it cannot be deleted or renamed while the template is installed.");
    expect(managedAttachmentMessage("docs", tools)).toBe("Workspace docs is managed by the template tools and read-only; attach it with read access.");
  });
  it("name the universe document, not its internal handle", () => {
    expect(lockMessage("profile", "analyst", document)).toBe("Profile analyst is managed by the universe document; change it in the document.");
    expect(lockMessage("workspace", "docs", document)).toBe("Workspace docs is managed by the universe document; change it in the document.");
    expect(workspaceOwnedMessage("docs", document)).toBe("Workspace docs belongs to the universe document; it cannot be deleted or renamed while the document declares it.");
  });
});
