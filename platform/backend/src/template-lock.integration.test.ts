import { createHash } from "node:crypto";
import { eq } from "drizzle-orm";
import { Hono } from "hono";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { CredentialView, McpServerView } from "@lightspeed-ai/sdk";
import { HTTP_CONTRACT_REVISION } from "@lightspeed-ai/sdk/server";
import { schema } from "@lightspeed-ai/platform-db";
import { universeActions } from "@lightspeed-ai/platform-shared";
import { decodeHttpRequest, problemResponse } from "../../test/http-fixture.js";
import { organizationFixture } from "../test/organization-fixture.js";
import type { AuthContext } from "./auth-context.js";
import type { ApiVariables } from "./context.js";
import { mcpServerInputWithOAuthCredential } from "./mcp-oauth.js";
import { gatewayRoutes } from "./routes/gateway.js";
import { TemplateLockRefusal, universeClient } from "./runtime-client.js";
import { VFS_SCHEMA_VERSION, type VfsEntry, type VfsManifest } from "./vfs.js";

/// The template lock against a real ownership record: writes through the
/// web gateway and the `/api/v1` proxy to what the template `tools` manages
/// are refused before they reach the runtime, while setting a credential's
/// value, an MCP sign-in, and file writes in an open workspace go through.

const UNIVERSE = "11111111-1111-4111-8111-111111111111";
const HEAD = "snapshot-head";

let fixture: Awaited<ReturnType<typeof organizationFixture>>;
let subject: AuthContext;
let templateId: string;
let writes: Array<{ operation: string; params: Record<string, any> }>;
let servers: Map<string, McpServerView>;
let credentials: Map<string, CredentialView>;
/// `team-docs` is managed by the template, `shared-notes` open, `scratch` nobody's.
let workspaces: Map<string, { revision: number; headSnapshotRef: string; displayName: string | null }>;
let snapshots: Map<string, VfsManifest>;

const READS = new Set(["initialize", "mcp/servers/read", "credentials/read", "vfs/workspaces/read", "vfs/snapshots/read"]);

function server(serverId: string, overrides: Partial<McpServerView> = {}): McpServerView {
  return {
    serverId, displayName: serverId, serverUrl: `https://${serverId}.example/mcp`, defaultServerLabel: serverId,
    description: null, allowedTools: null, execution: "runtime", exposure: "inject", approval: "never", allowPrivateNetwork: false,
    headers: {}, authPolicy: { type: "requiredOAuth", resource: `https://${serverId}.example/mcp` }, credential: null,
    status: "needsAuthConfig", revision: 3, createdAtMs: 1, updatedAtMs: 2, ...overrides,
  };
}
function credential(credentialId: string): CredentialView {
  return {
    credentialId, vault: UNIVERSE, providerId: "static", providerKind: "staticToken", exposure: "brokered", displayName: "Tracker",
    audience: "https://tracker.example.com", status: "active", hasSecret: false, hasRefreshToken: false, leaseCount: 0,
    createdAtMs: 1, updatedAtMs: 1, createdBy: { kind: "token", name: "platform" },
  };
}
const file = (text: string): VfsEntry => ({ kind: "file", blob_ref: `sha256:${createHash("sha256").update(text).digest("hex")}`, size_bytes: Buffer.byteLength(text), executable: false });
const dir = (entries: Record<string, VfsEntry>): VfsEntry => ({ kind: "directory", entries });
function manifest(entries: Record<string, VfsEntry>): VfsManifest {
  let files = 0; let bytes = 0;
  const walk = (current: Record<string, VfsEntry>) => { for (const entry of Object.values(current)) if (entry.kind === "file") { files++; bytes += entry.size_bytes; } else walk(entry.entries); };
  walk(entries);
  return { schema_version: VFS_SCHEMA_VERSION, root: { entries }, totals: { files, bytes } };
}
const headEntries = { ".agents": dir({ skills: dir({ review: dir({ "SKILL.md": file("review") }) }) }), notes: dir({ "todo.md": file("todo") }) };

function workspaceView(workspaceId: string) {
  return { workspaceId, ...workspaces.get(workspaceId)!, bytes: 0, files: 0, createdAtMs: 1, updatedAtMs: 1 };
}

/// The runtime: MCP servers, own-vault credentials and three workspaces, with
/// every write it receives recorded.
function runtime(operation: string, params: Record<string, any>): Response {
  if (!READS.has(operation)) writes.push({ operation, params });
  switch (operation) {
    case "initialize": return Response.json({ runtime: "runtime", contractRevision: HTTP_CONTRACT_REVISION, caller: { single: false }, serverInfo: { name: "Runtime", version: "1" } });
    case "mcp/servers/read": {
      const found = servers.get(params.serverId);
      return found ? Response.json({ server: found }) : problemResponse({ status: 404, kind: "notFound", detail: "not found" });
    }
    case "mcp/servers/put": {
      const stored = { ...server(params.server.serverId), ...params.server, revision: (servers.get(params.server.serverId)?.revision ?? 0) + 1 };
      servers.set(stored.serverId, stored);
      return Response.json({ server: stored });
    }
    case "credentials/read": {
      const found = credentials.get(params.credentialId);
      return found ? Response.json({ credential: found }) : problemResponse({ status: 404, kind: "notFound", detail: "not found" });
    }
    case "credentials/put": return Response.json({ credential: { ...credentials.get(params.credentialId), hasSecret: true }, created: false });
    case "vfs/workspaces/read": return workspaces.has(params.workspaceId) ? Response.json({ workspace: workspaceView(params.workspaceId) }) : problemResponse({ status: 404, kind: "notFound", detail: "not found" });
    case "vfs/snapshots/read": {
      const found = snapshots.get(params.snapshotRef);
      return found ? Response.json({ snapshotRef: params.snapshotRef, manifest: found, files: found.totals.files, bytes: found.totals.bytes }) : problemResponse({ status: 404, kind: "notFound", detail: "not found" });
    }
    case "blobs/put": return Response.json({ blobs: params.blobs.map((blob: { bytesBase64: string }) => {
      const bytes = Buffer.from(blob.bytesBase64, "base64");
      return { blobRef: `sha256:${createHash("sha256").update(bytes).digest("hex")}`, bytes: bytes.length };
    }) });
    case "vfs/snapshots/commit": {
      const snapshotRef = `snapshot-${snapshots.size}`;
      snapshots.set(snapshotRef, params.manifest);
      return Response.json({ snapshotRef, files: params.manifest.totals.files, bytes: params.manifest.totals.bytes });
    }
    case "vfs/workspaces/update": {
      const workspace = workspaces.get(params.workspaceId)!;
      if (params.expectedRevision != null && params.expectedRevision !== workspace.revision) return problemResponse({ status: 409, kind: "conflict", detail: "revision changed" });
      workspaces.set(params.workspaceId, { revision: workspace.revision + 1, headSnapshotRef: params.snapshotRef, displayName: params.displayName ?? workspace.displayName });
      return Response.json({ workspace: workspaceView(params.workspaceId) });
    }
    default: return Response.json({});
  }
}

beforeEach(async () => {
  fixture = await organizationFixture();
  subject = await fixture.asUser("owner");
  writes = [];
  servers = new Map([["warehouse", server("warehouse")], ["local", server("local")]]);
  credentials = new Map([["tracker-token", credential("tracker-token")]]);
  workspaces = new Map(["team-docs", "shared-notes", "scratch"].map(workspaceId => [workspaceId, { revision: 5, headSnapshotRef: HEAD, displayName: workspaceId }]));
  snapshots = new Map([[HEAD, manifest(headEntries)]]);
  const content = { workspaces: [{ workspaceId: "team-docs", contents: "managed" }, { workspaceId: "shared-notes" }] };
  const [template] = await fixture.db.insert(schema.templates).values({ handle: "tools", displayName: "Tools", content, contentHash: "hash" }).returning();
  templateId = template!.id;
  await fixture.db.insert(schema.universeTemplates).values({ universeId: fixture.universe.id, templateId, status: "applied", appliedHash: "hash" });
  const owned = (kind: typeof schema.universeTemplateResources.$inferInsert["kind"], resourceId: string, entryHash = "entry") => ({ universeId: fixture.universe.id, templateId, kind, resourceId, entryHash });
  await fixture.db.insert(schema.universeTemplateResources).values([
    owned("mcpServer", "warehouse"), owned("profile", "analyst"), owned("modelDefault", "agentRun"),
    owned("credential", "tracker-token"), owned("workspace", "team-docs", "managed:entry"), owned("workspace", "shared-notes", "open:entry"),
  ]);
  vi.stubGlobal("fetch", vi.fn(async (url: string | Request | URL, init?: RequestInit) => {
    // The proxy streams a body it does not inspect.
    const body = init?.body instanceof ReadableStream ? await new Response(init.body).text() : init?.body;
    const request = decodeHttpRequest(url, { ...init, body });
    return runtime(request.operation, request.params as Record<string, any>);
  }));
}, 30000);
afterEach(async () => { vi.unstubAllGlobals(); await fixture?.postgres.close(); });

const api = (path: string, method = "GET", body?: unknown) => fixture.request(`/api/v1${path}`, method, body);
function gateway(path: string, method = "GET", body?: unknown) {
  const app = new Hono<{ Variables: ApiVariables }>();
  app.use("*", async (c, next) => { c.set("auth", subject); c.set("session", { user: { id: "owner", role: "user" } } as ApiVariables["session"]); await next(); });
  app.route("/api/ui/universes", gatewayRoutes(fixture.context));
  return app.request(`/api/ui/universes/work${path}`, { method, headers: { "content-type": "application/json" }, ...(body === undefined ? {} : { body: JSON.stringify(body) }) });
}
const managedConflict = (detail: string) => ({ status: 409, kind: "conflict", detail, templateId, templateHandle: "tools", owner: "template" });

describe("/api/v1", () => {
  it("refuses writes to managed resources as a conflict naming the template, before the runtime", async () => {
    const vault = `/vaults/${UNIVERSE}/credentials`;
    for (const [path, method, body, detail] of [
      ["/universes/work/mcp/servers/warehouse", "DELETE", undefined, "MCP server warehouse is managed by the template tools; change it in the template."],
      ["/universes/work/profiles/analyst", "PUT", { profile: { displayName: "Mine" } }, "Profile analyst is managed by the template tools; change it in the template."],
      ["/universes/work/profiles/analyst", "DELETE", undefined, "Profile analyst is managed by the template tools; change it in the template."],
      ["/universes/work/profiles", "POST", { profile: { profileId: "analyst" } }, "Profile analyst is managed by the template tools; change it in the template."],
      ["/universes/work/model-defaults/agentRun", "PUT", { model: null }, "Model default agentRun is managed by the template tools; change it in the template."],
      [`${vault}/tracker-token/revoke`, "POST", {}, "Credential tracker-token is managed by the template tools; change it in the template."],
      [vault, "POST", { credentialId: "tracker-token", secret: "s" }, "Credential tracker-token is managed by the template tools; change it in the template."],
      [`${vault}/tracker-token`, "PUT", { secret: "s", displayName: "Renamed", audience: "https://tracker.example.com" }, "Credential tracker-token is managed by the template tools; change it in the template."],
      ["/universes/work/vfs/workspaces/team-docs", "DELETE", undefined, "Workspace team-docs belongs to the template tools; it cannot be deleted or renamed while the template is installed."],
      ["/universes/work/vfs/workspaces/shared-notes", "DELETE", undefined, "Workspace shared-notes belongs to the template tools; it cannot be deleted or renamed while the template is installed."],
      ["/universes/work/vfs/workspaces/shared-notes", "PATCH", { snapshotRef: HEAD, displayName: "Renamed" }, "Workspace shared-notes belongs to the template tools; it cannot be deleted or renamed while the template is installed."],
      ["/universes/work/vfs/workspaces/team-docs", "PATCH", { snapshotRef: "elsewhere" }, "Workspace team-docs is managed by the template tools; change it in the template."],
    ] as const) {
      const response = await api(path, method, body);
      expect(response.status, `${method} ${path}`).toBe(409);
      expect(response.headers.get("content-type")).toBe("application/problem+json");
      expect(await response.json(), `${method} ${path}`).toMatchObject(managedConflict(detail));
    }
    expect(writes).toEqual([]);
  });

  it("forwards writes to resources no template manages", async () => {
    expect((await api("/universes/work/mcp/servers/local", "DELETE")).status).toBe(200);
    expect((await api("/universes/work/model-defaults/speechToText", "PUT", { model: null })).status).toBe(200);
    expect(writes.map(write => write.operation)).toEqual(["mcp/servers/delete", "models/defaults/put"]);
  });

  it("sets a managed credential's value", async () => {
    const response = await api(`/vaults/${UNIVERSE}/credentials/tracker-token`, "PUT", { secret: "new-secret", displayName: "Tracker", audience: "https://tracker.example.com" });
    expect(response.status).toBe(200);
    expect(writes).toEqual([{ operation: "credentials/put", params: expect.objectContaining({ credentialId: "tracker-token", secret: "new-secret" }) }]);
    // A new secret with its own expiry, as the CLI's replace sends it.
    const expiring = await api(`/vaults/${UNIVERSE}/credentials/tracker-token`, "PUT", { secret: "newer-secret", expiresAtMs: 1_999_999_999_999, displayName: "Tracker", audience: "https://tracker.example.com" });
    expect(expiring.status).toBe(200);
    expect(writes.at(-1)).toEqual({ operation: "credentials/put", params: expect.objectContaining({ secret: "newer-secret", expiresAtMs: 1_999_999_999_999 }) });
  });

  it("admits a sign-in on a managed MCP server, pinned to the revision compared, and nothing more", async () => {
    const { serverId: _serverId, ...signedIn } = mcpServerInputWithOAuthCredential(servers.get("warehouse")!, "cred_new");
    const refused = await api("/universes/work/mcp/servers/warehouse", "PUT", { server: { ...signedIn, serverUrl: "https://elsewhere.example/mcp" } });
    expect(refused.status).toBe(409);
    expect(await refused.json()).toMatchObject(managedConflict("MCP server warehouse is managed by the template tools; change it in the template."));
    expect((await api("/universes/work/mcp/servers/warehouse", "PUT", { server: { ...signedIn, status: "disabled" } })).status).toBe(409);
    const stale = await api("/universes/work/mcp/servers/warehouse", "PUT", { server: signedIn, expectedRevision: 2 });
    expect(stale.status).toBe(409);
    expect(await stale.json()).toMatchObject({ kind: "conflict", detail: "the MCP server changed; reload it and try again" });
    expect(writes).toEqual([]);
    expect((await api("/universes/work/mcp/servers/warehouse", "PUT", { server: signedIn })).status).toBe(200);
    expect(writes).toEqual([{ operation: "mcp/servers/put", params: expect.objectContaining({ expectedRevision: 3, server: expect.objectContaining({ serverId: "warehouse", credential: { type: "credential", credentialId: "cred_new" }, status: "active" }) }) }]);
  });

  it("refuses re-enabling a managed server the template disabled", async () => {
    servers.set("warehouse", server("warehouse", { status: "disabled", credential: { type: "credential", credentialId: "cred_old" } }));
    const { serverId: _serverId, ...signedIn } = mcpServerInputWithOAuthCredential(servers.get("warehouse")!, "cred_new");
    const response = await api("/universes/work/mcp/servers/warehouse", "PUT", { server: { ...signedIn, status: "active" } });
    expect(response.status).toBe(409);
    expect(await response.json()).toMatchObject(managedConflict("MCP server warehouse is managed by the template tools; change it in the template."));
    expect(writes).toEqual([]);
    // Signing in keeps it disabled.
    expect((await api("/universes/work/mcp/servers/warehouse", "PUT", { server: signedIn })).status).toBe(200);
    expect(writes).toEqual([{ operation: "mcp/servers/put", params: expect.objectContaining({ server: expect.objectContaining({ status: "disabled" }) }) }]);
  });

  it("moves an open workspace's head, pinned to the head it compared, and only keeps a managed one's", async () => {
    snapshots.set("next", manifest({ ...headEntries, notes: dir({ "todo.md": file("done") }) }));
    expect((await api("/universes/work/vfs/workspaces/shared-notes", "PATCH", { snapshotRef: "next", expectedRevision: 4 })).status).toBe(409);
    expect(writes).toEqual([]);
    expect((await api("/universes/work/vfs/workspaces/shared-notes", "PATCH", { snapshotRef: "next" })).status).toBe(200);
    expect(writes).toEqual([{ operation: "vfs/workspaces/update", params: { workspaceId: "shared-notes", snapshotRef: "next", expectedRevision: 5 } }]);
    // An update that keeps a managed workspace's head and name changes nothing the template declares.
    expect((await api("/universes/work/vfs/workspaces/team-docs", "PATCH", { snapshotRef: HEAD, displayName: "team-docs" })).status).toBe(200);
    expect(writes.at(-1)).toEqual({ operation: "vfs/workspaces/update", params: { workspaceId: "team-docs", snapshotRef: HEAD, displayName: "team-docs", expectedRevision: 5 } });
    // A workspace no template owns is renamed and deleted freely.
    expect((await api("/universes/work/vfs/workspaces/scratch", "PATCH", { snapshotRef: "next", displayName: "Scratch" })).status).toBe(200);
    expect((await api("/universes/work/vfs/workspaces/scratch", "DELETE")).status).toBe(200);
  });

  it("refuses attaching a managed workspace with edit in a profile or a session, and admits read or an open one", async () => {
    const attach = (workspaceId: string, access: "read" | "edit") => ({ features: { vfs: { workspaces: [{ workspaceId, access, path: `/${workspaceId}` }] } } });
    const refusal = managedConflict("Workspace team-docs is managed by the template tools and read-only; attach it with read access.");
    for (const [path, method, body] of [
      ["/universes/work/profiles/local", "PUT", { profile: { config: attach("team-docs", "edit") } }],
      ["/universes/work/profiles", "POST", { profile: { profileId: "local", config: attach("team-docs", "edit") } }],
      ["/universes/work/sessions/session-1/config", "PUT", { config: attach("team-docs", "edit") }],
      ["/universes/work/sessions", "POST", { config: attach("team-docs", "edit") }],
      ["/universes/work/sessions", "POST", { profile: { kind: "inline", profile: { config: attach("team-docs", "edit") } } }],
    ] as const) {
      const response = await api(path, method, body);
      expect(response.status, `${method} ${path}`).toBe(409);
      expect(await response.json(), `${method} ${path}`).toMatchObject(refusal);
    }
    expect(writes).toEqual([]);
    expect((await api("/universes/work/profiles/local", "PUT", { profile: { config: attach("team-docs", "read") } })).status).toBe(200);
    expect((await api("/universes/work/profiles/local", "PUT", { profile: { config: attach("shared-notes", "edit") } })).status).toBe(200);
    expect((await api("/universes/work/sessions/session-1/config", "PUT", { config: attach("scratch", "edit") })).status).toBe(200);
    expect(writes.map(write => write.operation)).toEqual(["profiles/put", "profiles/put", "session/config/put"]);
  });
});

describe("web gateway", () => {
  it("refuses with the managedByTemplate code the web app recognizes", async () => {
    for (const [path, method, body, error] of [
      ["/models/defaults", "PUT", { slot: "agentRun", model: null, expectedRevision: 0 }, "Model default agentRun is managed by the template tools; change it in the template."],
      ["/mcp-servers/warehouse", "DELETE", undefined, "MCP server warehouse is managed by the template tools; change it in the template."],
      ["/secrets/credentials/tracker-token", "DELETE", undefined, "Credential tracker-token is managed by the template tools; change it in the template."],
      ["/workspaces/team-docs", "DELETE", undefined, "Workspace team-docs belongs to the template tools; it cannot be deleted or renamed while the template is installed."],
      ["/workspaces/shared-notes", "PATCH", { displayName: "Renamed", expectedRevision: 5 }, "Workspace shared-notes belongs to the template tools; it cannot be deleted or renamed while the template is installed."],
      ["/workspaces/team-docs/files/notes/new.md", "PUT", { contentText: "mine", expectedRevision: 5 }, "Workspace team-docs is managed by the template tools; change it in the template."],
      ["/workspaces/team-docs/files/notes/todo.md?expectedRevision=5", "DELETE", undefined, "Workspace team-docs is managed by the template tools; change it in the template."],
      ["/workspaces/team-docs/rename", "POST", { path: "notes", name: "todo", expectedRevision: 5 }, "Workspace team-docs is managed by the template tools; change it in the template."],
    ] as const) {
      const response = await gateway(path, method, body);
      expect(response.status, `${method} ${path}`).toBe(409);
      expect(await response.json(), `${method} ${path}`).toEqual({ error, code: "managedByTemplate", templateId, templateHandle: "tools", owner: "template" });
    }
    expect(writes.filter(write => write.operation !== "blobs/put" && write.operation !== "vfs/snapshots/commit")).toEqual([]);
  });

  it("replaces the value of a managed credential the template gives an expiry", async () => {
    credentials.set("tracker-token", { ...credential("tracker-token"), expiresAtMs: 1_999_999_999_999 });
    expect((await gateway("/secrets/credentials/tracker-token/replace", "POST", { secret: "new-secret" })).status).toBe(200);
    expect(writes).toEqual([{ operation: "credentials/put", params: expect.objectContaining({ credentialId: "tracker-token", secret: "new-secret" }) }]);
    expect(writes[0]!.params.expiresAtMs).toBeUndefined();
  });

  it("replaces a managed credential's value and writes files in an open workspace", async () => {
    expect((await gateway("/secrets/credentials/tracker-token/replace", "POST", { secret: "new-secret" })).status).toBe(200);
    expect((await gateway("/workspaces/shared-notes/files/notes/new.md", "PUT", { contentText: "mine", expectedRevision: 5 })).status).toBe(200);
    expect(writes.map(write => write.operation)).toEqual(["credentials/put", "blobs/put", "vfs/snapshots/commit", "vfs/workspaces/update"]);
  });
});

describe("universe client", () => {
  it("makes the lock part of every universe client", async () => {
    const caller = { actorId: "owner", actions: universeActions(["owner"]), mintsRegistrationKeys: true };
    const client = universeClient(fixture.context, fixture.universe, caller);
    const refusal = await client.call("profiles/delete", { profileId: "analyst" }).catch((error: unknown) => error);
    expect(refusal).toBeInstanceOf(TemplateLockRefusal);
    expect(refusal).toMatchObject({ status: 409, templateId, templateHandle: "tools" });
    // Another universe's ownership rows do not lock this one.
    const [lab] = await fixture.db.insert(schema.universes).values({ organizationId: "organization-a", name: "Lab", handle: "lab", lightspeedUniverseId: "11111111-1111-4111-8111-111111111112" }).returning();
    await universeClient(fixture.context, lab!, caller).call("profiles/delete", { profileId: "analyst" });
    expect(writes.map(write => write.operation)).toEqual(["profiles/delete"]);
  });
});

describe("universe document", () => {
  it("refuses writes to what the universe document manages, naming the document rather than its install", async () => {
    const [document] = await fixture.db.insert(schema.templates).values({ handle: `universe-document:${fixture.universe.id}`, universeId: fixture.universe.id, content: {}, contentHash: "hash" }).returning();
    await fixture.db.insert(schema.universeTemplates).values({ universeId: fixture.universe.id, templateId: document!.id, status: "applied", appliedHash: "hash" });
    await fixture.db.insert(schema.universeTemplateResources).values([
      { universeId: fixture.universe.id, templateId: document!.id, kind: "mcpServer", resourceId: "local", entryHash: "entry" },
      { universeId: fixture.universe.id, templateId: document!.id, kind: "workspace", resourceId: "scratch", entryHash: "open:entry" },
    ]);
    const conflict = (detail: string) => ({ status: 409, kind: "conflict", detail, templateId: document!.id, templateHandle: "the universe document", owner: "document" });
    const server = await api("/universes/work/mcp/servers/local", "DELETE");
    expect(server.status).toBe(409);
    expect(await server.json()).toMatchObject(conflict("MCP server local is managed by the universe document; change it in the document."));
    const workspace = await gateway("/workspaces/scratch", "DELETE");
    expect(await workspace.json()).toEqual({
      error: "Workspace scratch belongs to the universe document; it cannot be deleted or renamed while the document declares it.",
      code: "managedByTemplate", templateId: document!.id, templateHandle: "the universe document", owner: "document",
    });
    expect(writes).toEqual([]);
  });
});
