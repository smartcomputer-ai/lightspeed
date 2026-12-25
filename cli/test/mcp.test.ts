import { expect, it } from "vitest";
import { mcpCommand } from "../src/commands/mcp.js";
import { UsageError } from "../src/output.js";
import { commandRuntime, UNIVERSE } from "./command-runtime.js";

const REQUIRED = ["--label", "tracker", "--url", "https://tracker.example.com/mcp"];
const DEFAULTS = {
  serverId: "tracker", serverUrl: "https://tracker.example.com/mcp", defaultServerLabel: "tracker", execution: "runtime", exposure: "inject", approval: "never",
  authPolicy: { type: "none" }, headers: {}, status: "active",
};
const SERVER = { ...DEFAULTS, allowPrivateNetwork: false, revision: 7, createdAtMs: 1, updatedAtMs: 2 };

it("creates a server with its defaults and settings", async () => {
  const { calls, run } = await commandRuntime(mcpCommand, { "mcp/servers/put": () => ({ server: SERVER }) });
  const sent = async (...args: string[]) => { await run("mcp", "put", "tracker", ...REQUIRED, ...args); return calls.at(-1)!.params; };
  expect(await sent()).toEqual({ server: DEFAULTS });
  expect(calls[0]!.universe).toBe(UNIVERSE);
  expect(await sent("--expected-revision", "7", "--execution", "provider", "--exposure", "search", "--approval", "always", "--allowed-tool", "a", "--allowed-tool", "b", "--no-defer-loading",
    "--allow-private-network", "--status", "unverified", "--display-name", "Tracker", "--description", "Issues", "--header", "X-Upstream=https://a/?b=c", "--header-credential", "X-Token=token")).toEqual({
    expectedRevision: 7, server: {
      ...DEFAULTS, execution: "provider", exposure: "search", approval: "always", allowedTools: ["a", "b"], deferLoading: false, allowPrivateNetwork: true, status: "unverified",
      displayName: "Tracker", description: "Issues", headers: { "X-Upstream": { type: "literal", value: "https://a/?b=c" }, "X-Token": { type: "credential", credentialId: "token" } },
    },
  });
});

it("records what authentication a server takes, and whether it lacks its credential", async () => {
  const { calls, run } = await commandRuntime(mcpCommand, { "mcp/servers/put": () => ({ server: SERVER }) });
  const sent = async (...args: string[]) => { await run("mcp", "put", "tracker", ...REQUIRED, ...args); return calls.at(-1)!.params.server; };
  expect(await sent("--auth-policy", "optional-bearer")).toMatchObject({ authPolicy: { type: "optionalBearer" }, status: "active" });
  expect(await sent("--auth-policy", "required-bearer")).toMatchObject({ authPolicy: { type: "requiredBearer" }, status: "needsAuthConfig" });
  expect(await sent("--auth-policy", "required-bearer", "--status", "disabled")).toMatchObject({ status: "disabled" });
  expect(await sent("--auth-policy", "required-bearer", "--credential", "token", "--credential-vault", "research-shared"))
    .toMatchObject({ status: "active", credential: { type: "credential", credentialId: "token", vault: "research-shared" } });
  expect(await sent("--auth-policy", "optional-oauth")).toMatchObject({ authPolicy: { type: "optionalOAuth", resource: "https://tracker.example.com/mcp" }, status: "active" });
  expect(await sent("--auth-policy", "required-oauth", "--oauth-resource", "https://a", "--oauth-scope", "read", "--oauth-metadata-url", "https://b", "--oauth-authorization-server", "https://c")).toMatchObject({
    authPolicy: { type: "requiredOAuth", resource: "https://a", scopes_default: ["read"], protected_resource_metadata_url: "https://b", authorization_server: "https://c" }, status: "needsAuthConfig",
  });
});

it("refuses settings that do not go together before it sends anything", async () => {
  const { requests, run } = await commandRuntime(mcpCommand);
  await expect(run("mcp", "put", "tracker", ...REQUIRED, "--oauth-scope", "read")).rejects.toThrow("--auth-policy optional-oauth or required-oauth");
  await expect(run("mcp", "put", "tracker", ...REQUIRED, "--header", "X-Api-Key=plain")).rejects.toThrow("--header-credential X-Api-Key=CREDENTIAL_ID");
  await expect(run("mcp", "put", "tracker", ...REQUIRED, "--credential-vault", "shared")).rejects.toThrow(UsageError);
  await expect(run("mcp", "put", "tracker", ...REQUIRED, "--defer-loading", "--no-defer-loading")).rejects.toThrow(UsageError);
  await expect(run("mcp", "list", "--vault", "shared")).rejects.toMatchObject({ code: "commander.unknownOption" });
  expect(requests()).toBe(0);
});

it("changes only a server's credential and what follows from it", async () => {
  let server: Record<string, unknown> = { ...SERVER, authPolicy: { type: "requiredBearer" }, status: "needsAuthConfig", description: "Issues", headers: { "x-a": { type: "literal", value: "a" } } };
  const { calls, run, json } = await commandRuntime(mcpCommand, {
    "mcp/servers/read": () => ({ server }), "mcp/servers/put": params => ({ server: server = { ...params.server as object, revision: 8, createdAtMs: 1, updatedAtMs: 3 } }),
  });
  const { revision: _revision, createdAtMs: _created, updatedAtMs: _updated, ...settings } = server;
  await run("mcp", "credentials", "set", "tracker", "--credential", "token", "--credential-vault", "shared");
  expect(calls.at(-1)!.params).toEqual({ expectedRevision: 7, server: { ...settings, credential: { type: "credential", credentialId: "token", vault: "shared" }, status: "active" } });
  expect(await json("mcp", "credential", "clear", "tracker")).toEqual({ server });
  expect(calls.at(-1)!.params).toEqual({ expectedRevision: 8, server: { ...settings, status: "needsAuthConfig" } });
});

it("lists, reads and deletes servers", async () => {
  let servers = [SERVER];
  const { calls, run, json } = await commandRuntime(mcpCommand, { "mcp/servers/list": () => ({ servers }), "mcp/servers/read": () => ({ server: SERVER }), "mcp/servers/delete": () => ({ server: SERVER }) });
  expect(await run("mcps", "list", "--status", "needs-auth-config")).toBe("ID       NAME  STATUS  EXECUTION  URL\ntracker  —     active  runtime    https://tracker.example.com/mcp\n");
  expect(calls.at(-1)!.params).toEqual({ status: "needsAuthConfig" });
  servers = [];
  expect(await run("mcp", "list")).toBe("No MCP servers registered.\n");
  expect(await json("mcp", "read", "tracker")).toEqual({ server: SERVER });
  expect(await run("mcp", "delete", "tracker")).toBe("Deleted MCP server tracker.\n");
});

it("shows a server's tools, and fails when they cannot be read", async () => {
  let response: object = { status: "success", tools: [{ name: "search", description: "Find\nissues", inputSchema: {} }] };
  const { run, json } = await commandRuntime(mcpCommand, { "mcp/servers/tools/discover": () => response });
  expect(await run("mcp", "tools", "tracker")).toBe("NAME    DESCRIPTION\nsearch  Find\\nissues\n");
  expect(await json("mcp", "tools", "tracker")).toEqual(response);
  response = { status: "success", tools: [] };
  expect(await run("mcp", "tools", "tracker")).toBe("The server advertises no tools.\n");
  response = { status: "failure", code: "unauthorized", message: "refused" };
  await expect(run("mcp", "tools", "tracker")).rejects.toThrow("MCP tool discovery failed: refused");
  await expect(json("mcp", "tools", "tracker")).rejects.toThrow("MCP tool discovery failed: refused");
});

it("sends whoever wants to sign in to the Platform, without a request", async () => {
  const { requests, run } = await commandRuntime(mcpCommand);
  await expect(run("mcp", "login", "crm", "--scope", "read", "--json")).rejects.toThrow("Sign-in happens in the Platform: open the MCP server in the web app and choose Connect.");
  expect(requests()).toBe(0);
});
