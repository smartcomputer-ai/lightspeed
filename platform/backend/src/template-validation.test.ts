import { expect, it } from "vitest";
import { MAX_TEMPLATE_BYTES, MAX_TEMPLATE_ENTRIES, MAX_TEMPLATE_FILE_BYTES, templateContentSchema } from "@lightspeed-ai/platform-shared";
import { templateContentProblems } from "./template-validation.js";

const server = { serverId: "warehouse", serverUrl: "https://mcp.warehouse.example.com/mcp", defaultServerLabel: "warehouse", allowedTools: ["run_query"], headers: { "x-api-key": { type: "credential", credentialId: "warehouse-key", vault: "analyst-keys" } } };

it("accepts the entry shapes of a universe document", () => {
  expect(templateContentProblems({
    displayName: "Analyst tools", tags: ["mcp"], metadata: { vendor: "internal" },
    credentials: [{ credentialId: "tracker-token", displayName: "Issue tracker", audience: "https://tracker.example.com" }],
    modelDefaults: { agentRun: { providerId: "anthropic", apiKind: "anthropic:messages", model: "claude-sonnet-5-5" } },
    mcpServers: [server, { serverId: "docs", serverUrl: "https://docs.example.com/mcp", defaultServerLabel: "docs", authPolicy: { type: "requiredOAuth", resource: "https://docs.example.com/mcp", scopes_default: ["docs.read"] } }],
    profiles: [{ profileId: "analyst", displayName: "Analyst", instructions: { type: "text", text: "Help." }, config: { features: { mcp: { servers: [{ serverId: "warehouse" }] } } } }],
  })).toEqual([]);
});

it("refuses a secret in a credential", () => {
  for (const field of ["secret", "secretFrom", "token"]) {
    const [problem] = templateContentProblems({ credentials: [{ credentialId: "tracker-token", [field]: "value" }] });
    expect(problem).toContain(`credentials[0] (tracker-token): \`${field}\` is not allowed`);
  }
});

it("refuses an expiry on a credential, which belongs to the value each universe sets", () => {
  expect(templateContentProblems({ credentials: [{ credentialId: "tracker-token", expiresAtMs: 1_900_000_000_000 }] }))
    .toEqual(["credentials[0] (tracker-token): `expiresAtMs` is not allowed; the expiry belongs to the value each universe sets."]);
  expect(templateContentProblems({ credentials: [{ credentialId: "tracker-token", expiresAtMs: null }] })).toEqual([]);
});

it("refuses unknown fields, missing ids and wrong types, naming the entry", () => {
  expect(templateContentProblems({ mcpServers: [{ ...server, color: "blue" }] })).toEqual(["mcpServers[0] (warehouse): has an unknown field `color`"]);
  expect(templateContentProblems({ mcpServers: [{ serverUrl: "https://x", defaultServerLabel: "x" }] })[0]).toMatch(/^mcpServers\[0\]: .*serverId/);
  expect(templateContentProblems({ profiles: [{ profileId: "p", retention: "forever" }] })[0]).toMatch(/^profiles\[0\] \(p\): retention/);
  expect(templateContentProblems({ profiles: [{ profileId: "p", instructions: { blobRef: "sha256:abc" } }] })[0]).toContain("instructions must be text");
});

it("refuses an id listed twice in a section, but not the same id in two sections", () => {
  expect(templateContentProblems({ mcpServers: [server, server] })).toEqual(["mcpServers[1] (warehouse): the id warehouse is listed more than once."]);
  expect(templateContentProblems({ mcpServers: [server], profiles: [{ profileId: "warehouse" }] })).toEqual([]);
});

it("refuses a template over its entry and size limits", () => {
  const credentials = Array.from({ length: MAX_TEMPLATE_ENTRIES }, (_, index) => ({ credentialId: `token-${index}` }));
  expect(templateContentProblems({ credentials })).toEqual([]);
  expect(templateContentProblems({ credentials, modelDefaults: { agentRun: { providerId: "p", apiKind: "k", model: "m" } } })).toEqual([`The template has ${MAX_TEMPLATE_ENTRIES + 1} entries; a template holds at most ${MAX_TEMPLATE_ENTRIES}.`]);
  const large = templateContentProblems({ profiles: [{ profileId: "long", instructions: { type: "text", text: "x".repeat(MAX_TEMPLATE_BYTES + 1) } }] });
  expect(large).toEqual([expect.stringMatching(new RegExp(`^The template is \\d+ bytes; a template is at most ${MAX_TEMPLATE_BYTES} bytes\\.$`))]);
  // Each workspace is one entry, whatever its files; a vault is not.
  const workspaces = [{ workspaceId: "docs", files: [{ path: "a.md", content: "a" }, { path: "b.md", content: "b" }] }];
  expect(templateContentProblems({ credentials: credentials.slice(1), workspaces, vaults: ["analyst-keys"] })).toEqual([]);
  expect(templateContentProblems({ credentials, workspaces })).toEqual([`The template has ${MAX_TEMPLATE_ENTRIES + 1} entries; a template holds at most ${MAX_TEMPLATE_ENTRIES}.`]);
});

it("refuses a profile that attaches a workspace the template manages with edit", () => {
  const attach = (workspaceId: string, access: string) => ({ profileId: "reviewer", config: { features: { vfs: { workspaces: [{ workspaceId, access, path: `/${workspaceId}` }] } } } });
  const workspaces = [{ workspaceId: "skills", contents: "managed" as const }, { workspaceId: "notes" }];
  expect(templateContentProblems({ workspaces, profiles: [attach("skills", "edit")] })).toEqual(["profiles[0] (reviewer): attaches the managed workspace skills with edit; managed workspaces are read-only."]);
  expect(templateContentProblems({ workspaces, profiles: [attach("skills", "read"), { ...attach("notes", "edit"), profileId: "writer" }] })).toEqual([]);
});

it("refuses workspaces and vaults the contract refuses, naming where", () => {
  const problems = (content: Record<string, unknown>) => templateContentProblems(content as never);
  expect(problems({ workspaces: [{ workspaceId: "docs", files: [{ path: "/a.md", content: "a" }] }] })[0]).toMatch(/^workspaces\[0\]\.files\[0\]\.path: /);
  expect(problems({ workspaces: [{ workspaceId: "docs", files: [{ path: "guides", content: "a" }, { path: "guides/b.md", content: "b" }] }] })[0]).toContain("overlap");
  expect(problems({ workspaces: [{ workspaceId: "docs", files: [{ path: "a.md", content: "a", contentBase64: "YQ==" }] }] })[0]).toContain("exactly one of");
  expect(problems({ workspaces: [{ workspaceId: "docs", files: [{ path: "big.bin", contentBase64: Buffer.alloc(MAX_TEMPLATE_FILE_BYTES + 1).toString("base64") }] }] })[0]).toContain(`at most ${MAX_TEMPLATE_FILE_BYTES} bytes`);
  expect(problems({ workspaces: [{ workspaceId: "docs" }, { workspaceId: "docs" }] })[0]).toContain("declared twice");
  expect(problems({ vaults: ["analyst-keys", "analyst-keys"] })[0]).toContain("listed once");
  expect(problems({ workspaces: [{ workspaceId: "docs", displayName: "Docs", files: [{ path: "guides", directory: [{ path: "style.md", content: "Plain." }, { path: "logo.png", contentBase64: "iVBORw0KGgo=", executable: false }] }] }], vaults: ["analyst-keys"] })).toEqual([]);
});

it("keeps a description as sent, so a document reads back what it wrote", () => {
  // A YAML block scalar ends in a newline; trimming it would show the
  // template as changed on every diff.
  const description = "Tools for analysts.\nTwo lines.\n";
  expect(templateContentSchema.parse({ description, tags: ["mcp"] })).toEqual({ description, tags: ["mcp"] });
  expect(templateContentSchema.safeParse({ description: " \n " }).success).toBe(false);
  expect(templateContentSchema.safeParse({ tags: [" mcp"] }).success).toBe(false);
});

it("refuses a literal secret under a credential-only header, and a reserved header, before the template is stored", () => {
  const withHeaders = (headers: Record<string, unknown>) => templateContentProblems({ mcpServers: [{ ...server, headers }] });
  for (const name of ["x-api-key", "API-Key"]) {
    const [problem] = withHeaders({ [name]: { type: "literal", value: "sk-live-123" } });
    expect(problem).toContain(`mcpServers[0] (warehouse): the header \`${name}\` carries a secret and takes only a credential reference`);
  }
  for (const name of ["authorization", "Proxy-Authorization", "mcp-session-id"]) {
    expect(withHeaders({ [name]: { type: "credential", credentialId: "token" } })).toEqual([`mcpServers[0] (warehouse): the header \`${name}\` is reserved and cannot be configured.`]);
  }
  expect(withHeaders({ "X-Lightspeed-Actor": { type: "literal", value: "someone" } })[0]).toContain("headers starting `x-lightspeed-` are reserved");
  // A credential reference under a secret header, and a literal under any other, are fine.
  expect(withHeaders({ "x-api-key": { type: "credential", credentialId: "warehouse-key", vault: "analyst-keys" }, "x-team": { type: "literal", value: "analysts" } })).toEqual([]);
});
